//! The `unsafe` core: one thin pointer to a header followed by the root
//! error, with a hand-built vtable (anyhow's technique), and the flat store of
//! context layers whose `source()` links make a real cause chain.
//!
//! Nothing outside this module touches a raw pointer. Every `unsafe` block
//! names the invariant it relies on (`docs/UNSAFE.md`, I-1 to I-16). The
//! rules that keep the context store sound under both of Miri's aliasing
//! models:
//!
//! - every pointer that is kept (the node pointer, the extension pointer, a
//!   frame's link) is derived from the pointer its allocation was made with,
//!   by raw projection only, never from a reference;
//! - code reachable from `outermost`, `outermost_mut`, and a frame's
//!   `source()` creates a reference only to the one field or frame it
//!   returns, never to a whole header, node, or extension block (I-13).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::TypeId;
use core::error::Error as StdError;
use core::fmt::{self, Debug, Display};
use core::mem::{ManuallyDrop, MaybeUninit};
use core::panic::Location;
use core::ptr::{self, addr_of, addr_of_mut, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

use define_err::{Code, ErrorInfo, Severity};

use crate::ext::Extras;
use crate::frame::FrameValue;

/// The trait object every layer of an error is seen as.
pub(crate) type DynError = dyn StdError + Send + Sync + 'static;

/// Context layers stored in the extension block before the spill vector.
const INLINE: usize = 4;

/// Context layers kept at the inner end when `max_frames` is reached.
const KEEP_INNER: usize = 8;

/// Turns a node into its payload as `ErrorInfo`.
type InfoFn = unsafe fn(NonNull<Header>) -> NonNull<dyn ErrorInfo>;

/// The functions that know the concrete payload type of one node.
struct VTable {
    /// Frees the whole node, payload included.
    drop: unsafe fn(NonNull<Header>),
    /// The payload as a trait object (for a boxed root, the boxed error).
    payload: unsafe fn(NonNull<Header>) -> NonNull<DynError>,
    /// Moves the payload to `out` and frees the rest of the node.
    take: unsafe fn(NonNull<Header>, NonNull<u8>),
    /// The type a caller downcasts to: `E`, or `M` for a message wrapper.
    type_id: fn() -> TypeId,
    /// The payload as `ErrorInfo`, for an error built with `from_info`.
    info: Option<InfoFn>,
    /// The name of the type a caller downcasts to, for the creation hook and
    /// the record.
    type_name: fn() -> &'static str,
}

/// Header flag: the error was made from a panic.
pub(crate) const PANIC: u8 = 1;
/// Header flag: `report` has run.
pub(crate) const REPORTED: u8 = 2;

/// The fixed part of every node; the first field of `Node<P>` (I-1).
#[repr(C)]
pub(crate) struct Header {
    vtable: &'static VTable,
    origin: &'static Location<'static>,
    /// The code set with `coded`; a found code is read from the chain.
    code: Option<Code>,
    /// The extension block, made with `Box::leak` and freed in `release`.
    ext: Option<NonNull<Ext>>,
    /// Context layers stored: `first`, then `Ext::inline`, then `Ext::spill`.
    /// At most `max_frames`, which is below 65,536.
    frames: u16,
    /// Of those, the layers holding a value other than a string, so a
    /// downcast to any other type can skip the layers when there are none.
    values: u16,
    /// The severity set with `with_severity`.
    severity: Option<Severity>,
    /// The exit code set with `with_exit_code`; 0 means none.
    exit: u8,
    /// `PANIC` and `REPORTED`; atomic so `report(&self)` can set one from any
    /// thread.
    flags: AtomicU8,
    /// The innermost context layer; initialised when `frames >= 1`.
    first: MaybeUninit<Frame>,
}

#[repr(C)]
struct Node<P> {
    header: Header,
    payload: P,
}

/// Context layers 2 and up.
struct Ext {
    /// Layers 2 to 5; slot `i` is initialised when `frames >= i + 2`.
    inline: [MaybeUninit<Frame>; INLINE],
    /// Layers 6 and up, innermost first.
    spill: Vec<Frame>,
    /// Attachments, sections, trace points, and the rest (safe data; reached
    /// by projection to this field only, I-13). Boxed apart and made on first
    /// use, so an error with only context layers allocates 192 bytes here,
    /// not 656, and the header stays 80 bytes (D-052).
    extras: Option<Box<Extras>>,
}

/// One context layer.
pub(crate) struct Frame {
    pub(crate) location: &'static Location<'static>,
    pub(crate) value: FrameValue,
    /// The next layer inward, or, with bit 0 set, the node, whose payload is
    /// the next link (I-12).
    link: NonNull<Frame>,
}

// SAFETY: I-12. The link is only read, and it points into the node that owns
// this frame; everything reachable through it is `Send + Sync` (I-7).
unsafe impl Send for Frame {}
// SAFETY: as for `Send`: shared access through the link only reads.
unsafe impl Sync for Frame {}

/// The owner of one node: the whole of `report_err::Error`.
pub(crate) struct RawError {
    node: NonNull<Header>,
}

// SAFETY: I-7. Every constructor requires a `Send + Sync + 'static` payload,
// context values are `Send + Sync`, and every header field is `Send + Sync`.
unsafe impl Send for RawError {}
// SAFETY: I-7, and every `&self` method only reads.
unsafe impl Sync for RawError {}

/// The payload of `Error::msg`: a message with `Display` and `Debug`.
#[repr(transparent)]
pub(crate) struct MessageError<M>(M);

/// The payload of a context on `None`: a message with `Display` only.
#[repr(transparent)]
pub(crate) struct DisplayError<M>(M);

/// The payload of `Error::from_boxed`.
#[repr(transparent)]
pub(crate) struct BoxedError(Box<DynError>);

impl<M: Display> Display for MessageError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<M: Debug> Debug for MessageError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

impl<M: Display + Debug> StdError for MessageError<M> {}

impl<M: Display> Display for DisplayError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<M: Display> Debug for DisplayError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl<M: Display> StdError for DisplayError<M> {}

impl Display for BoxedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Debug for BoxedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.0, f)
    }
}

impl StdError for BoxedError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.source()
    }
}

/// # Safety
///
/// `node` is a live node made by `RawError::make::<P, _>` (I-2), not used again.
unsafe fn drop_node<P>(node: NonNull<Header>) {
    // SAFETY: I-3, I-4: the pointer came from `Box::leak` of this `Node<P>`.
    let mut node = unsafe { Box::from_raw(node.cast::<Node<P>>().as_ptr()) };
    node.header.release();
    drop(node);
}

/// # Safety
///
/// `node` is a live node made by `RawError::make::<P, _>` (I-2).
unsafe fn info_of<E: ErrorInfo + 'static>(node: NonNull<Header>) -> NonNull<dyn ErrorInfo> {
    // SAFETY: I-3, I-13: a projection to the payload field; no reference is made.
    let payload: *mut E = unsafe { addr_of_mut!((*node.cast::<Node<E>>().as_ptr()).payload) };
    let payload: *mut dyn ErrorInfo = payload;
    // SAFETY: a projection from the non-null node pointer is not null.
    unsafe { NonNull::new_unchecked(payload) }
}

/// # Safety
///
/// `node` is a live node made by `RawError::make::<P, _>` (I-2).
unsafe fn payload_of<P: StdError + Send + Sync + 'static>(
    node: NonNull<Header>,
) -> NonNull<DynError> {
    // SAFETY: I-3, I-13: a projection to the payload field; no reference is made.
    let payload: *mut P = unsafe { addr_of_mut!((*node.cast::<Node<P>>().as_ptr()).payload) };
    let payload: *mut DynError = payload;
    NonNull::new(payload).unwrap_or_else(|| NonNull::<BoxedError>::dangling())
}

/// # Safety
///
/// `node` is a live node whose payload is a `BoxedError` (I-2).
unsafe fn payload_of_boxed(node: NonNull<Header>) -> NonNull<DynError> {
    // SAFETY: I-3: a projection to the payload field of a live node.
    let payload: *mut BoxedError =
        unsafe { addr_of_mut!((*node.cast::<Node<BoxedError>>().as_ptr()).payload) };
    // SAFETY: I-3, I-13: a projection to the box field; no reference is made.
    let boxed: *mut Box<DynError> = unsafe { addr_of_mut!((*payload).0) };
    // SAFETY: I-13: the box is initialised; this reads its pointer and projects to
    // the object it owns without making a reference, so the result keeps write
    // permission for `root_mut` (a pointer made from `&` would be read-only).
    let inner: *mut DynError = unsafe { addr_of_mut!(**boxed) };
    // SAFETY: a box never holds a null pointer.
    unsafe { NonNull::new_unchecked(inner) }
}

/// # Safety
///
/// `node` is a live node made by `RawError::make::<P, _>`, not used again, and
/// `out` is valid for a write of a `P`.
unsafe fn take_node<P>(node: NonNull<Header>, out: NonNull<u8>) {
    let node = node.cast::<Node<P>>().as_ptr();
    // SAFETY: I-3: a projection to the payload field of a live node.
    let field = unsafe { addr_of!((*node).payload) };
    // SAFETY: I-5: the payload is initialised and read exactly once; the node
    // is freed below without dropping it again.
    let payload = unsafe { ptr::read(field) };
    // SAFETY: I-4, I-5: `ManuallyDrop<P>` has the layout of `P`, so the node is
    // freed with its own layout while the payload, already moved, is not dropped.
    let mut node = unsafe { Box::from_raw(node.cast::<Node<ManuallyDrop<P>>>()) };
    // The layers go first: if one panics in `Drop`, unwinding still drops
    // `payload` and frees the node (I-16).
    node.header.release();
    drop(node);
    // SAFETY: the caller guarantees `out` is valid for a write of a `P`.
    unsafe { out.cast::<P>().as_ptr().write(payload) };
}

/// The vtable of a node with payload `P` that downcasts as `U` (I-2, I-6).
fn vtable<P: StdError + Send + Sync + 'static, U: 'static>() -> &'static VTable {
    &VTable {
        drop: drop_node::<P>,
        payload: payload_of::<P>,
        take: take_node::<P>,
        type_id: TypeId::of::<U>,
        info: None,
        type_name: core::any::type_name::<U>,
    }
}

/// The vtable of a node whose payload `E` also answers as `ErrorInfo`.
fn vtable_info<E: ErrorInfo + Send + Sync + 'static>() -> &'static VTable {
    &VTable {
        drop: drop_node::<E>,
        payload: payload_of::<E>,
        take: take_node::<E>,
        type_id: TypeId::of::<E>,
        info: Some(info_of::<E>),
        type_name: core::any::type_name::<E>,
    }
}

fn vtable_boxed() -> &'static VTable {
    &VTable {
        drop: drop_node::<BoxedError>,
        payload: payload_of_boxed,
        take: take_node::<BoxedError>,
        type_id: TypeId::of::<Box<DynError>>,
        info: None,
        type_name: core::any::type_name::<Box<DynError>>,
    }
}

/// The link of the innermost layer: the node pointer with bit 0 set. Headers
/// are aligned to at least 2, so the bit is free; `wrapping_byte_add` keeps
/// the node pointer's provenance.
fn node_link(node: NonNull<Header>) -> NonNull<Frame> {
    let tagged = node.as_ptr().cast::<Frame>().wrapping_byte_add(1);
    NonNull::new(tagged).unwrap_or(node.cast())
}

impl RawError {
    /// Builds a node. `U` is the type `payload_ref` answers to: `P` itself, or
    /// the type a `#[repr(transparent)]` wrapper `P` holds (I-6).
    fn make<P: StdError + Send + Sync + 'static>(
        payload: P,
        vtable: &'static VTable,
        origin: &'static Location<'static>,
    ) -> RawError {
        const { assert!(core::mem::offset_of!(Node<P>, header) == 0) };
        let header = Header {
            vtable,
            origin,
            code: None,
            ext: None,
            frames: 0,
            values: 0,
            severity: None,
            exit: 0,
            flags: AtomicU8::new(0),
            first: MaybeUninit::uninit(),
        };
        let node: &mut Node<P> = Box::leak(Box::new(Node { header, payload }));
        RawError {
            node: NonNull::from(node).cast(),
        }
    }

    pub(crate) fn from_error<E>(error: E, origin: &'static Location<'static>) -> RawError
    where
        E: StdError + Send + Sync + 'static,
    {
        RawError::make(error, vtable::<E, E>(), origin)
    }

    pub(crate) fn from_message<M>(message: M, origin: &'static Location<'static>) -> RawError
    where
        M: Display + Debug + Send + Sync + 'static,
    {
        RawError::make(
            MessageError(message),
            vtable::<MessageError<M>, M>(),
            origin,
        )
    }

    pub(crate) fn from_display<M>(message: M, origin: &'static Location<'static>) -> RawError
    where
        M: Display + Send + Sync + 'static,
    {
        RawError::make(
            DisplayError(message),
            vtable::<DisplayError<M>, M>(),
            origin,
        )
    }

    pub(crate) fn from_info<E>(error: E, origin: &'static Location<'static>) -> RawError
    where
        E: ErrorInfo + Send + Sync + 'static,
    {
        RawError::make(error, vtable_info::<E>(), origin)
    }

    pub(crate) fn from_boxed(error: Box<DynError>, origin: &'static Location<'static>) -> RawError {
        RawError::make(BoxedError(error), vtable_boxed(), origin)
    }

    fn header(&self) -> &Header {
        // SAFETY: I-3, I-8: the node is live while `self` is; shared access.
        unsafe { self.node.as_ref() }
    }

    fn vtable(&self) -> &'static VTable {
        self.header().vtable
    }

    pub(crate) fn origin(&self) -> &'static Location<'static> {
        self.header().origin
    }

    pub(crate) fn frames(&self) -> usize {
        self.header().frames as usize
    }

    /// Context layers added in all, including those a budget dropped.
    pub(crate) fn pushed(&self) -> u32 {
        u32::from(self.header().frames).saturating_add(self.omitted())
    }

    pub(crate) fn code(&self) -> Option<Code> {
        self.header().code
    }

    pub(crate) fn set_code(&mut self, code: Code) {
        self.header_mut().code = Some(code);
    }

    pub(crate) fn severity(&self) -> Option<Severity> {
        self.header().severity
    }

    pub(crate) fn set_severity(&mut self, severity: Severity) {
        self.header_mut().severity = Some(severity);
    }

    /// The explicit exit code, if one was set.
    pub(crate) fn exit(&self) -> Option<u8> {
        Some(self.header().exit).filter(|code| *code != 0)
    }

    pub(crate) fn set_exit(&mut self, code: u8) {
        self.header_mut().exit = code;
    }

    /// The header flags (`PANIC`, `REPORTED`).
    pub(crate) fn flags(&self) -> u8 {
        self.header().flags.load(Ordering::Acquire)
    }

    /// Sets `bits` and returns the flags as they were, in one atomic step.
    pub(crate) fn set_flags(&self, bits: u8) -> u8 {
        self.header().flags.fetch_or(bits, Ordering::AcqRel)
    }

    /// The name of the type the root downcasts to.
    pub(crate) fn type_name(&self) -> &'static str {
        (self.vtable().type_name)()
    }

    /// The root as `ErrorInfo`, for an error built with `from_info`.
    pub(crate) fn info(&self) -> Option<&dyn ErrorInfo> {
        let info = self.vtable().info?;
        // SAFETY: I-2: the vtable belongs to this node.
        let payload = unsafe { info(self.node) };
        // SAFETY: I-3: the payload is live and shared for as long as `self` is.
        Some(unsafe { payload.as_ref() })
    }

    /// The extras, if any were added.
    pub(crate) fn extras(&self) -> Option<&Extras> {
        let ext = self.header().ext?;
        // SAFETY: I-3, I-13: a projection to the `extras` field of a live block.
        let field = unsafe { addr_of!((*ext.as_ptr()).extras) };
        // SAFETY: the field is initialised; the reference covers it only and
        // lives as long as `&self`.
        unsafe { &*field }.as_deref()
    }

    /// The extras, allocating the extension block and the extras on first
    /// use.
    pub(crate) fn extras_mut(&mut self) -> &mut Extras {
        let ext = self.ext_or_alloc();
        // SAFETY: I-3, I-13: a projection to the `extras` field of a live block.
        let field = unsafe { addr_of_mut!((*ext.as_ptr()).extras) };
        // SAFETY: I-8: unique access through `&mut self`; the reference covers
        // the field only.
        unsafe { &mut *field }.get_or_insert_with(Box::default)
    }

    /// Whether any layer holds a value other than a string.
    pub(crate) fn has_value_frames(&self) -> bool {
        self.header().values > 0
    }

    /// Context layers dropped at `max_frames`.
    pub(crate) fn omitted(&self) -> u32 {
        self.extras().map_or(0, |e| e.omitted.frames)
    }

    /// The type `payload_ref` answers to.
    pub(crate) fn root_type_id(&self) -> TypeId {
        (self.vtable().type_id)()
    }

    /// The root error, as the next link after the innermost layer.
    pub(crate) fn root(&self) -> &DynError {
        // SAFETY: I-2: the vtable belongs to this node.
        let payload = unsafe { (self.vtable().payload)(self.node) };
        // SAFETY: I-3: the payload is live and shared for as long as `self` is.
        unsafe { payload.as_ref() }
    }

    fn root_mut(&mut self) -> &mut DynError {
        // SAFETY: I-2: the vtable belongs to this node.
        let mut payload = unsafe { (self.vtable().payload)(self.node) };
        // SAFETY: I-3, I-8: unique access through `&mut self`.
        unsafe { payload.as_mut() }
    }

    pub(crate) fn payload_ref<T: 'static>(&self) -> Option<&T> {
        if self.root_type_id() != TypeId::of::<T>() {
            return None;
        }
        let node = self.node.as_ptr().cast::<Node<T>>();
        // SAFETY: I-3: a projection to the payload field of a live node; `Node`
        // is `repr(C)`, so the payload sits where it does in `Node<P>` when `P`
        // is a transparent wrapper of `T` (I-6).
        let field = unsafe { addr_of!((*node).payload) };
        // SAFETY: I-6: the payload is a `T` or a transparent wrapper of one.
        Some(unsafe { &*field })
    }

    pub(crate) fn payload_mut<T: 'static>(&mut self) -> Option<&mut T> {
        if self.root_type_id() != TypeId::of::<T>() {
            return None;
        }
        let node = self.node.as_ptr().cast::<Node<T>>();
        // SAFETY: I-3, I-6: as in `payload_ref`.
        let field = unsafe { addr_of_mut!((*node).payload) };
        // SAFETY: I-6, I-8: as in `payload_ref`, with unique access.
        Some(unsafe { &mut *field })
    }

    /// Moves the root out when it is a `T`; otherwise gives the error back.
    pub(crate) fn take<T: 'static>(self) -> Result<T, RawError> {
        if self.root_type_id() != TypeId::of::<T>() {
            return Err(self);
        }
        let this = ManuallyDrop::new(self);
        let mut out = MaybeUninit::<T>::uninit();
        let out_ptr = NonNull::from(&mut out).cast::<u8>();
        // SAFETY: I-5, I-6: the payload is a `T` (or a transparent wrapper of
        // one), `out` has room for it, and `this` is never dropped or used again.
        unsafe { (this.vtable().take)(this.node, out_ptr) };
        // SAFETY: `take` wrote a `T` to `out`.
        Ok(unsafe { out.assume_init() })
    }

    /// Context layer `index` (0 is the innermost), if it exists.
    pub(crate) fn frame(&self, index: usize) -> Option<&Frame> {
        if index >= self.frames() {
            return None;
        }
        let frame = frame_ptr(self.node, index);
        // SAFETY: I-12, I-13: `index` is below `frames`, so the slot is
        // initialised; the reference covers that frame only.
        NonNull::new(frame).map(|f| unsafe { &*f.as_ptr() })
    }

    pub(crate) fn frame_mut(&mut self, index: usize) -> Option<&mut Frame> {
        if index >= self.frames() {
            return None;
        }
        let frame = frame_ptr(self.node, index);
        // SAFETY: as in `frame`, with unique access through `&mut self`.
        NonNull::new(frame).map(|f| unsafe { &mut *f.as_ptr() })
    }

    /// The outermost layer: the newest context, or the root.
    pub(crate) fn outermost(&self) -> &DynError {
        match self.frames().checked_sub(1).and_then(|i| self.frame(i)) {
            Some(frame) => frame,
            None => self.root(),
        }
    }

    pub(crate) fn outermost_mut(&mut self) -> &mut DynError {
        if let Some(index) = self.frames().checked_sub(1) {
            if let Some(frame) = NonNull::new(frame_ptr(self.node, index)) {
                // SAFETY: I-12, I-13: the outermost frame is initialised; the
                // reference covers that frame only, with unique access.
                return unsafe { &mut *frame.as_ptr() };
            }
        }
        self.root_mut()
    }

    /// Adds `value` as the new outermost layer, as `push_frame` does, and
    /// calls `max_frames` only when a layer is already there: the first
    /// layer goes in the node's own slot, which any budget leaves room for.
    /// Inlined, so `result.context(..)` on a fresh error does no more than
    /// fill that slot (D-099).
    #[inline]
    pub(crate) fn push_layer(
        &mut self,
        location: &'static Location<'static>,
        value: FrameValue,
        max_frames: impl FnOnce() -> usize,
    ) {
        if self.frames() == 0 {
            self.push_first(location, value);
        } else {
            self.push_frame(location, value, max_frames());
        }
    }

    /// Stores the innermost layer. Only for a node with no layer yet.
    #[inline]
    fn push_first(&mut self, location: &'static Location<'static>, value: FrameValue) {
        debug_assert_eq!(self.frames(), 0);
        let is_value = matches!(value, FrameValue::Value(_));
        let frame = Frame {
            location,
            value,
            link: node_link(self.node),
        };
        // SAFETY: I-3: a projection to the `first` slot, which is not
        // initialised (`frames` is 0).
        let slot = unsafe { addr_of_mut!((*self.node.as_ptr()).first) };
        // SAFETY: the slot is valid for writes and holds no value to drop.
        unsafe { slot.write(MaybeUninit::new(frame)) };
        let header = self.header_mut();
        header.frames = 1;
        header.values = u16::from(is_value);
    }

    /// Adds `value` as the new outermost layer. At `max_frames`, the oldest
    /// layer above the innermost `KEEP_INNER` is dropped first and counted.
    pub(crate) fn push_frame(
        &mut self,
        location: &'static Location<'static>,
        value: FrameValue,
        max_frames: usize,
    ) {
        if self.frames() == 0 {
            // Any budget is at least 2, so the first layer always fits.
            self.push_first(location, value);
            return;
        }
        let max_frames = max_frames.clamp(2, usize::from(u16::MAX));
        let is_value = matches!(value, FrameValue::Value(_));
        if self.frames() >= max_frames {
            let index = KEEP_INNER.min(self.frames() - 1);
            self.remove_frame(index);
            let omitted = &mut self.extras_mut().omitted;
            omitted.frames = omitted.frames.saturating_add(1);
        }
        // At least one layer is left: a removal needs 2 or more.
        let index = self.frames();
        let frame = Frame {
            location,
            value,
            link: frame_link(self.node, index - 1),
        };
        let ext = self.ext_or_alloc();
        if index - 1 < INLINE {
            // SAFETY: I-3: a projection to the inline slots of a live block.
            let inline = unsafe { addr_of_mut!((*ext.as_ptr()).inline) };
            let slot = inline.cast::<MaybeUninit<Frame>>().wrapping_add(index - 1);
            // SAFETY: the slot is inside the array and not initialised.
            unsafe { slot.write(MaybeUninit::new(frame)) };
        } else {
            let spill = spill_mut(ext.as_ptr());
            let before = spill.as_ptr();
            spill.push(frame);
            let moved = spill.as_ptr() != before;
            let header = self.header_mut();
            header.frames = header.frames.saturating_add(1);
            header.values = header.values.saturating_add(u16::from(is_value));
            if moved {
                // The vector reallocated: every spilled layer moved,
                // including the one just pushed, whose link pointed into
                // the old buffer.
                self.relink_from(1 + INLINE);
            }
            return;
        }
        let header = self.header_mut();
        header.frames = header.frames.saturating_add(1);
        header.values = header.values.saturating_add(u16::from(is_value));
    }

    fn header_mut(&mut self) -> &mut Header {
        // SAFETY: I-8: unique access through `&mut self`.
        unsafe { self.node.as_mut() }
    }

    fn ext_or_alloc(&mut self) -> NonNull<Ext> {
        if let Some(ext) = self.header().ext {
            return ext;
        }
        let block = Ext {
            inline: [
                MaybeUninit::uninit(),
                MaybeUninit::uninit(),
                MaybeUninit::uninit(),
                MaybeUninit::uninit(),
            ],
            spill: Vec::new(),
            extras: None,
        };
        let ext = NonNull::from(Box::leak(Box::new(block)));
        self.header_mut().ext = Some(ext);
        ext
    }

    /// Removes layer `index` (never the innermost), keeps the rest in order,
    /// and rewrites the links that moved.
    fn remove_frame(&mut self, index: usize) {
        let count = self.frames();
        if index == 0 || index >= count {
            return;
        }
        let Some(ext) = self.header().ext else { return };
        let ext = ext.as_ptr();
        // The removed frame is moved out and dropped last, once the counts
        // and links are right again: its value's `Drop` is user code (I-16).
        let removed = if index - 1 < INLINE {
            // SAFETY: I-3: a projection to the inline slots.
            let inline = unsafe { addr_of_mut!((*ext).inline) }.cast::<MaybeUninit<Frame>>();
            let slot = inline.wrapping_add(index - 1);
            // SAFETY: the slot is initialised (`index < frames`); its frame is
            // moved out once and the slot refilled below.
            let removed = unsafe { ptr::read(slot.cast::<Frame>()) };
            let used = (count - 1).min(INLINE);
            let after = used - index;
            // SAFETY: shifts the initialised slots after `slot` down by one,
            // inside the array.
            unsafe { ptr::copy(slot.wrapping_add(1), slot, after) };
            let spill = spill_mut(ext);
            if !spill.is_empty() {
                let moved = spill.remove(0);
                // SAFETY: the last inline slot was vacated by the shift.
                unsafe {
                    inline
                        .wrapping_add(INLINE - 1)
                        .write(MaybeUninit::new(moved))
                };
            }
            removed
        } else {
            let spill = spill_mut(ext);
            let at = index - 1 - INLINE;
            if at >= spill.len() {
                return;
            }
            spill.remove(at)
        };
        let was_value = matches!(removed.value, FrameValue::Value(_));
        let header = self.header_mut();
        header.frames = header.frames.saturating_sub(1);
        header.values = header.values.saturating_sub(u16::from(was_value));
        self.relink_from(index);
        drop(removed);
    }

    /// Rewrites the link of every layer from `start` outward.
    fn relink_from(&mut self, start: usize) {
        for index in start.max(1)..self.frames() {
            let link = frame_link(self.node, index - 1);
            let frame = frame_ptr(self.node, index);
            if frame.is_null() {
                return;
            }
            // SAFETY: I-3: a projection to the link field of an initialised frame.
            let field = unsafe { addr_of_mut!((*frame).link) };
            // SAFETY: I-12: `index < frames`, so the frame is initialised; only
            // its link is written.
            unsafe { field.write(link) };
        }
    }
}

/// A pointer to layer `index`, derived from the node pointer by projection
/// only (I-3, I-13), or null when the layer's block is missing. The caller
/// checks `index < frames`.
fn frame_ptr(node: NonNull<Header>, index: usize) -> *mut Frame {
    let node = node.as_ptr();
    if index == 0 {
        // SAFETY: I-3: a projection to the `first` slot of a live node.
        return unsafe { addr_of_mut!((*node).first) }.cast();
    }
    // SAFETY: I-3: a projection to the `ext` field of a live node.
    let field = unsafe { addr_of!((*node).ext) };
    // SAFETY: the field is initialised; it is read by value (a copy).
    let Some(ext) = (unsafe { *field }) else {
        return ptr::null_mut();
    };
    let ext = ext.as_ptr();
    if index - 1 < INLINE {
        // SAFETY: I-3: a projection to the inline slots of a live block.
        let inline = unsafe { addr_of_mut!((*ext).inline) };
        return inline.cast::<Frame>().wrapping_add(index - 1);
    }
    // SAFETY: I-3: a projection to the `spill` field of a live block.
    let field = unsafe { addr_of!((*ext).spill) };
    // SAFETY: I-13: a shared reference to the vector itself, not its
    // elements; `as_ptr` makes no reference to the elements.
    let spill = unsafe { &*field };
    spill.as_ptr().cast_mut().wrapping_add(index - 1 - INLINE)
}

/// The spill vector of a live block, for a caller that holds the node
/// uniquely (`&mut RawError`).
fn spill_mut<'a>(ext: *mut Ext) -> &'a mut Vec<Frame> {
    // SAFETY: I-3: a projection to the `spill` field of a live block.
    let field = unsafe { addr_of_mut!((*ext).spill) };
    // SAFETY: I-8, I-13: the caller has unique access to the node; the
    // reference covers the vector itself, not its elements, and ends before
    // the caller's borrow does.
    unsafe { &mut *field }
}

fn frame_link(node: NonNull<Header>, index: usize) -> NonNull<Frame> {
    NonNull::new(frame_ptr(node, index)).unwrap_or_else(|| node_link(node))
}

impl Drop for RawError {
    fn drop(&mut self) {
        let drop_fn = self.vtable().drop;
        // SAFETY: I-2, I-4: the vtable belongs to this node, which is freed once.
        unsafe { drop_fn(self.node) }
    }
}

impl Header {
    /// Drops the context layers and frees the extension block, leaving no
    /// layer. `Header` has no `Drop`: the two places that free a node,
    /// `drop_node` and `take_node`, call this first. A `Drop` impl gave every
    /// node's drop an out-of-line call even with nothing to free; this is
    /// inlined, so a node with at most one layer frees nothing out of line
    /// (D-099). A second call finds nothing to drop.
    // Always inlined: with the guard's cleanup path LLVM keeps it out of
    // line otherwise, an extra call on every drop (measured: 8 instructions).
    #[inline(always)]
    fn release(&mut self) {
        let count = self.frames as usize;
        self.frames = 0;
        self.values = 0;
        match self.ext.take() {
            None => {
                if count >= 1 {
                    // SAFETY: `frames` was at least 1, so `first` is
                    // initialised; it is dropped once, since `frames` is now 0.
                    unsafe { self.first.assume_init_drop() };
                }
            }
            Some(ext) => {
                // The guard frees the block when it goes out of scope, also
                // when the first layer panics in `Drop`, so nothing is leaked
                // (I-16). The first layer is dropped in place, before the
                // block's layers, as before.
                let _block = BlockGuard { ext, count };
                if count >= 1 {
                    // SAFETY: as above.
                    unsafe { self.first.assume_init_drop() };
                }
            }
        }
    }
}

/// Frees an extension block taken out of its header when it goes out of
/// scope, whether `release` returns or unwinds.
struct BlockGuard {
    ext: NonNull<Ext>,
    count: usize,
}

impl Drop for BlockGuard {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: I-4: the block came from `Box::leak` in `ext_or_alloc` and
        // was taken out of the header by `release`, so it is freed once, here.
        unsafe { drop_ext(self.ext, self.count) };
    }
}

/// Frees the extension block of a node that held `count` layers.
///
/// # Safety
///
/// `ext` came from `Box::leak` in `ext_or_alloc`, no header points to it any
/// more, and its first `count - 1` inline slots (at most `INLINE`) are
/// initialised (I-4).
#[inline(never)]
unsafe fn drop_ext(ext: NonNull<Ext>, count: usize) {
    // SAFETY: the caller's contract: a leaked block, freed once.
    let mut block = unsafe { Box::from_raw(ext.as_ptr()) };
    let mut rest = InlineRest {
        slots: block.inline.as_mut_ptr().cast::<Frame>(),
        next: 0,
        used: count.saturating_sub(1).min(INLINE),
    };
    rest.drop_each();
    // `rest` has nothing left to drop; the box then frees the block, and the
    // spill vector drops its own frames, going on past a panicking one.
}

/// The inline layers of a block being freed that are not dropped yet. If one
/// panics in `Drop`, unwinding drops this guard, which drops the rest, so
/// none is leaked (I-16); the box is freed after it.
struct InlineRest {
    slots: *mut Frame,
    next: usize,
    used: usize,
}

impl InlineRest {
    #[inline(always)]
    fn drop_each(&mut self) {
        while self.next < self.used {
            let slot = self.slots.wrapping_add(self.next);
            self.next += 1;
            // SAFETY: slots below `used` are initialised; `next` moves past
            // this one before its drop runs, so it is dropped once.
            unsafe { ptr::drop_in_place(slot) };
        }
    }
}

impl Drop for InlineRest {
    fn drop(&mut self) {
        self.drop_each();
    }
}

impl StdError for Frame {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        let link = self.link.as_ptr();
        if (link as usize) & 1 == 1 {
            let node = link.wrapping_byte_sub(1).cast::<Header>();
            let node = NonNull::new(node)?;
            // SAFETY: I-12: the link of the innermost layer is its own node,
            // live while this frame is; a projection to the vtable field.
            let field = unsafe { addr_of!((*node.as_ptr()).vtable) };
            // SAFETY: the field is initialised; it is read by value (a copy).
            let vtable = unsafe { *field };
            // SAFETY: I-2: the vtable belongs to this node.
            let payload = unsafe { (vtable.payload)(node) };
            // SAFETY: I-13: a reference to the payload only, live as `self` is.
            return Some(unsafe { payload.as_ref() });
        }
        // SAFETY: I-12, I-13: the link is the next frame inward, initialised and
        // owned by the same node; the reference covers that frame only.
        Some(unsafe { &*link })
    }
}

/// A value set once, at the start of a process, and read with one acquire
/// load after that (I-14). A second set gives the value back.
pub(crate) struct WriteOnce<T: 'static> {
    slot: AtomicPtr<T>,
}

impl<T: Send + Sync + 'static> WriteOnce<T> {
    pub(crate) const fn new() -> WriteOnce<T> {
        WriteOnce {
            slot: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Stores `value` if nothing is stored yet.
    pub(crate) fn set(&self, value: T) -> Result<(), T> {
        let raw = Box::into_raw(Box::new(value));
        match self
            .slot
            .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(()),
            Err(_) => {
                // SAFETY: I-14: `raw` lost the race, so nothing else holds it;
                // this is the box made above.
                Err(*unsafe { Box::from_raw(raw) })
            }
        }
    }

    pub(crate) fn get(&self) -> Option<&'static T> {
        let value = NonNull::new(self.slot.load(Ordering::Acquire))?;
        // SAFETY: I-14: a stored pointer came from a box that is never freed
        // or written again, and the acquire load pairs with the release in `set`.
        Some(unsafe { value.as_ref() })
    }
}

// The layout the design depends on (PLAN 7.2, 7.6.1).
const _: () = assert!(core::mem::size_of::<Frame>() == 5 * core::mem::size_of::<usize>());
const _: () = assert!(core::mem::align_of::<Header>() >= 2);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<Header>() == 80);

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug)]
    struct Root(&'static str);
    impl Display for Root {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }
    impl StdError for Root {}

    fn here() -> &'static Location<'static> {
        Location::caller()
    }

    fn build(layers: usize, max: usize) -> RawError {
        let mut raw = RawError::from_error(Root("root"), here());
        for i in 0..layers {
            raw.push_frame(here(), FrameValue::new(format!("layer {i}")), max);
        }
        raw
    }

    fn walk(raw: &RawError) -> vec::Vec<String> {
        let mut out = vec![raw.outermost().to_string()];
        let mut cur = raw.outermost().source();
        while let Some(link) = cur {
            out.push(link.to_string());
            cur = link.source();
        }
        out
    }

    fn expected(layers: impl Iterator<Item = usize>) -> vec::Vec<String> {
        let mut v: vec::Vec<String> = layers.map(|i| format!("layer {i}")).collect();
        v.push("root".to_string());
        v
    }

    #[test]
    fn test_raw_header_offset_is_zero() {
        assert_eq!(core::mem::offset_of!(Node<Root>, header), 0);
        assert_eq!(core::mem::offset_of!(Node<[u8; 3]>, header), 0);
    }

    #[test]
    fn test_raw_frame_source_walks_every_layer() {
        for layers in [0, 1, 2, 4, 5, 6, 9, 20] {
            let raw = build(layers, 64);
            assert_eq!(walk(&raw), expected((0..layers).rev()), "layers = {layers}");
        }
    }

    #[test]
    fn test_raw_max_frames_drops_oldest_middle_layer() {
        let raw = build(12, 10);
        assert_eq!(raw.frames(), 10);
        assert_eq!(raw.omitted(), 2);
        // Kept: the innermost 8 (0 to 7) and the two newest (10, 11).
        let mut want: vec::Vec<usize> = (0..8).collect();
        want.extend([10, 11]);
        want.reverse();
        assert_eq!(walk(&raw), expected(want.into_iter()));
    }

    #[test]
    fn test_raw_max_frames_keeps_the_order_of_the_newest_layers() {
        // Budgets with two or more layers above the removed one.
        for max in [11, 12, 16, 64] {
            let raw = build(max + 10, max);
            assert_eq!((raw.frames(), raw.omitted()), (max, 10));
            let kept = (0..KEEP_INNER).chain(KEEP_INNER + 10..max + 10);
            assert_eq!(walk(&raw), expected(kept.rev()), "max = {max}");
        }
    }

    #[test]
    fn test_raw_remove_inline_layer_pulls_spill_frame_in() {
        let mut raw = build(8, 64);
        raw.remove_frame(2);
        let want = [7, 6, 5, 4, 3, 1, 0];
        assert_eq!(walk(&raw), expected(want.into_iter()));
        raw.remove_frame(1);
        assert_eq!(walk(&raw), expected([7, 6, 5, 4, 3, 0].into_iter()));
    }

    #[test]
    fn test_raw_spill_growth_keeps_links() {
        let raw = build(100, 128);
        assert_eq!(walk(&raw), expected((0..100).rev()));
    }

    #[test]
    fn test_raw_deref_mut_then_source_then_reuse() {
        for layers in [1, 3, 5, 9] {
            let mut raw = build(layers, 64);
            let top: &mut DynError = raw.outermost_mut();
            let below = top.source().map(|s| s.to_string());
            assert!(below.is_some());
            assert!(top.downcast_mut::<Root>().is_none());
            assert_eq!(top.to_string(), format!("layer {}", layers - 1));
        }
        let mut raw = build(0, 64);
        assert!(raw.outermost_mut().downcast_mut::<Root>().is_some());
    }

    #[test]
    fn test_raw_payload_ref_wrong_type_is_none() {
        let raw = RawError::from_message("text", here());
        assert_eq!(raw.payload_ref::<&str>(), Some(&"text"));
        assert!(raw.payload_ref::<String>().is_none());
        assert!(raw.payload_ref::<MessageError<&str>>().is_none());
        let raw = RawError::from_display(7u8, here());
        assert_eq!(raw.payload_ref::<u8>(), Some(&7));
        let raw = RawError::from_error(Root("r"), here());
        assert!(raw.payload_ref::<Root>().is_some());
        assert!(raw.payload_ref::<u8>().is_none());
    }

    static DROPS: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug)]
    struct Counted(u32);
    impl Display for Counted {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "counted {}", self.0)
        }
    }
    impl StdError for Counted {}
    impl Drop for Counted {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn test_raw_drop_runs_payload_drop_once_and_take_moves_payload() {
        DROPS.store(0, Ordering::SeqCst);
        let mut raw = RawError::from_error(Counted(1), here());
        raw.push_frame(here(), FrameValue::new("a"), 64);
        raw.push_frame(here(), FrameValue::new(String::from("b")), 64);
        drop(raw);
        assert_eq!(DROPS.load(Ordering::SeqCst), 1);

        let mut raw = RawError::from_error(Counted(2), here());
        raw.push_frame(here(), FrameValue::new("a"), 64);
        let raw = match raw.take::<u8>() {
            Ok(_) => panic!("wrong type taken"),
            Err(raw) => raw,
        };
        let taken = raw.take::<Counted>().ok().map(|c| c.0);
        assert_eq!(taken, Some(2));
        assert_eq!(DROPS.load(Ordering::SeqCst), 2);
    }

    #[derive(Debug)]
    struct Zst;
    impl Display for Zst {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("zst")
        }
    }
    impl StdError for Zst {}

    #[test]
    fn test_raw_zero_sized_payload() {
        let mut raw = RawError::from_error(Zst, here());
        raw.push_frame(here(), FrameValue::new("ctx"), 64);
        assert_eq!(walk(&raw), ["ctx", "zst"]);
        assert!(raw.take::<Zst>().is_ok());
    }

    #[derive(Debug)]
    #[repr(align(64))]
    struct Align64(u8);
    impl Display for Align64 {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a64 {}", self.0)
        }
    }
    impl StdError for Align64 {}

    #[derive(Debug)]
    #[repr(align(4096))]
    struct Align4096(u8);
    impl Display for Align4096 {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a4096 {}", self.0)
        }
    }
    impl StdError for Align4096 {}

    #[test]
    fn test_raw_over_aligned_payload_64() {
        let raw = RawError::from_error(Align64(9), here());
        let p = raw
            .payload_ref::<Align64>()
            .map(|p| core::ptr::from_ref(p) as usize);
        assert_eq!(p.map(|p| p % 64), Some(0));
        assert_eq!(raw.root().to_string(), "a64 9");
    }

    #[test]
    fn test_raw_over_aligned_payload_4096() {
        let mut raw = RawError::from_error(Align4096(3), here());
        raw.push_frame(here(), FrameValue::new("ctx"), 64);
        let p = raw
            .payload_ref::<Align4096>()
            .map(|p| core::ptr::from_ref(p) as usize);
        assert_eq!(p.map(|p| p % 4096), Some(0));
        assert_eq!(walk(&raw), ["ctx", "a4096 3"]);
    }

    #[cfg(feature = "std")]
    #[derive(Debug)]
    struct PanicsOnDrop;
    #[cfg(feature = "std")]
    impl Display for PanicsOnDrop {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("panics on drop")
        }
    }
    #[cfg(feature = "std")]
    impl StdError for PanicsOnDrop {}
    #[cfg(feature = "std")]
    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            panic!("payload drop");
        }
    }

    /// I-11: a payload whose `Drop` panics. The panic leaves `drop(error)`
    /// like any value's; the context layers (dropped first, with the header)
    /// are freed, and nothing is used after it is freed.
    #[cfg(feature = "std")]
    #[test]
    fn test_raw_payload_drop_panics() {
        extern crate std;
        let mut raw = RawError::from_error(PanicsOnDrop, here());
        raw.push_frame(here(), FrameValue::new(String::from("heap text")), 64);
        raw.push_frame(here(), FrameValue::new("b"), 64);
        let result = std::panic::catch_unwind(core::panic::AssertUnwindSafe(move || drop(raw)));
        assert!(result.is_err());
    }

    /// A context value whose first drop panics; every drop is counted.
    #[cfg(feature = "std")]
    struct PanicsOnFirstDrop(&'static AtomicUsize);

    #[cfg(feature = "std")]
    impl Display for PanicsOnFirstDrop {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("panics on drop")
        }
    }

    #[cfg(feature = "std")]
    impl Drop for PanicsOnFirstDrop {
        fn drop(&mut self) {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("context drop");
            }
        }
    }

    /// Builds an error under `budget` with `pushes` layers, the one at
    /// `position` holding a value that panics in `Drop`, then frees it with
    /// `finish`; the value must be dropped exactly once, whichever step
    /// (a budget removal or the free) runs its `Drop`.
    #[cfg(feature = "std")]
    fn panicking_layer(
        drops: &'static AtomicUsize,
        budget: usize,
        pushes: usize,
        position: usize,
        finish: fn(RawError),
    ) {
        extern crate std;
        drops.store(0, Ordering::SeqCst);
        let result = std::panic::catch_unwind(core::panic::AssertUnwindSafe(move || {
            // A root on the heap, so a leaked payload shows under Miri.
            let mut raw = RawError::from_message(String::from("root"), here());
            for i in 0..pushes {
                if i == position {
                    raw.push_frame(here(), FrameValue::new(PanicsOnFirstDrop(drops)), budget);
                } else {
                    raw.push_frame(here(), FrameValue::new(format!("layer {i}")), budget);
                }
            }
            finish(raw);
        }));
        assert!(result.is_err(), "budget {budget}, position {position}");
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "budget {budget}, position {position}"
        );
    }

    /// I-16 at every budget from 2 to 8 and every position, for both ways
    /// an error is freed: `drop` and `take`.
    #[cfg(feature = "std")]
    #[test]
    fn test_raw_budget_value_drop_at_every_position() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        for budget in 2..=8 {
            let pushes = budget + 3;
            for position in 0..pushes {
                panicking_layer(&DROPS, budget, pushes, position, drop);
                panicking_layer(&DROPS, budget, pushes, position, |raw| {
                    let _ = raw.take::<String>();
                });
            }
        }
    }

    /// The same for the default budget and a spilled layer: no removal, so
    /// the value is dropped when the error is freed, from any slot.
    #[cfg(feature = "std")]
    #[test]
    fn test_raw_value_drop_in_every_slot() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        for position in 0..12 {
            panicking_layer(&DROPS, 64, 12, position, drop);
        }
        // Budget 12: layer 8, the first above the kept inner eight, is
        // removed from the spill vector.
        panicking_layer(&DROPS, 12, 13, 8, drop);
    }

    /// Counts the drops of each layer by number; the one named panics.
    #[cfg(feature = "std")]
    struct CountedLayer {
        id: usize,
        counts: alloc::sync::Arc<[AtomicUsize]>,
        panics: bool,
    }

    #[cfg(feature = "std")]
    impl Display for CountedLayer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "layer {}", self.id)
        }
    }

    #[cfg(feature = "std")]
    impl Drop for CountedLayer {
        fn drop(&mut self) {
            if let Some(count) = self.counts.get(self.id) {
                count.fetch_add(1, Ordering::SeqCst);
            }
            if self.panics {
                panic!("layer drop");
            }
        }
    }

    /// Every layer, not only the panicking one, is dropped exactly once, over
    /// a plain, a zero-sized, and an over-aligned root, inline and spilled.
    #[cfg(feature = "std")]
    #[test]
    fn test_raw_every_layer_is_dropped_once_when_one_panics() {
        extern crate std;

        fn run<E: StdError + Send + Sync + 'static>(
            root: fn() -> E,
            budget: usize,
            pushes: usize,
            position: usize,
            take: bool,
        ) {
            let counts: alloc::sync::Arc<[AtomicUsize]> =
                (0..pushes).map(|_| AtomicUsize::new(0)).collect();
            let given = counts.clone();
            let result = std::panic::catch_unwind(core::panic::AssertUnwindSafe(move || {
                let mut raw = RawError::from_error(root(), here());
                for id in 0..pushes {
                    let layer = CountedLayer {
                        id,
                        counts: given.clone(),
                        panics: id == position,
                    };
                    raw.push_frame(here(), FrameValue::new(layer), budget);
                }
                if take {
                    drop(raw.take::<E>());
                } else {
                    drop(raw);
                }
            }));
            assert!(result.is_err());
            let counts: vec::Vec<usize> = counts.iter().map(|c| c.load(Ordering::SeqCst)).collect();
            let made = counts.iter().rposition(|c| *c > 0).unwrap_or(0);
            assert!(
                made >= position && counts.iter().take(made + 1).all(|c| *c == 1),
                "budget {budget}, position {position}, take {take}: {counts:?}"
            );
        }

        for (budget, pushes) in [(2, 4), (4, 6), (5, 7), (6, 8), (9, 11), (12, 14), (64, 11)] {
            for position in 0..pushes {
                for take in [false, true] {
                    run(|| Root("root"), budget, pushes, position, take);
                }
            }
        }
        for position in 0..7 {
            for take in [false, true] {
                run(|| Zst, 64, 7, position, take);
                run(|| Align64(1), 5, 7, position, take);
            }
        }
    }

    #[test]
    fn test_raw_write_once_keeps_the_first_value() {
        static SLOT: WriteOnce<u32> = WriteOnce::new();
        assert_eq!(SLOT.get(), None);
        assert_eq!(SLOT.set(7), Ok(()));
        assert_eq!(SLOT.set(8), Err(8));
        assert_eq!(SLOT.get(), Some(&7));
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_raw_write_once_one_thread_wins() {
        static SLOT: WriteOnce<u32> = WriteOnce::new();
        let wins: u32 = std::thread::scope(|s| {
            let racers: Vec<_> = (1..=4u32)
                .map(|n| s.spawn(move || u32::from(SLOT.set(n).is_ok())))
                .collect();
            racers.into_iter().map(|r| r.join().unwrap_or(0)).sum()
        });
        assert_eq!(wins, 1);
        assert!(SLOT.get().is_some_and(|n| (1..=4).contains(n)));
    }

    #[test]
    fn test_raw_flags_are_set_once_and_kept() {
        let raw = RawError::from_error(Root("r"), here());
        assert_eq!(raw.flags(), 0);
        assert_eq!(raw.set_flags(REPORTED), 0);
        assert_eq!(raw.set_flags(REPORTED), REPORTED);
        assert_eq!(raw.set_flags(PANIC), REPORTED);
        assert_eq!(raw.flags(), PANIC | REPORTED);
        assert!(raw.type_name().ends_with("Root"));
    }

    #[test]
    fn test_raw_header_fields_are_independent() {
        let mut raw = RawError::from_error(Root("r"), here());
        assert!(raw.code().is_none() && raw.severity().is_none() && raw.exit().is_none());
        raw.set_severity(Severity::CRITICAL);
        raw.set_exit(64);
        assert_eq!(raw.severity(), Some(Severity::CRITICAL));
        assert_eq!(raw.exit(), Some(64));
        assert!(raw.info().is_none());
    }

    #[test]
    fn test_raw_boxed_root_is_the_inner_error() {
        let inner: Box<DynError> = Box::new(Root("boxed"));
        let raw = RawError::from_boxed(inner, here());
        assert!(raw.root().downcast_ref::<Root>().is_some());
        assert!(raw.payload_ref::<Box<DynError>>().is_some());
        let b = raw.take::<Box<DynError>>().ok();
        assert!(b.is_some_and(|b| b.downcast_ref::<Root>().is_some()));
    }

    /// I-13 for a boxed root with no context layer: `outermost_mut` reaches the
    /// boxed error through `root_mut`, and the write must be allowed (D-072).
    #[test]
    fn test_raw_deref_mut_boxed_root() {
        #[derive(Debug)]
        struct Counter(u32);
        impl Display for Counter {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
        impl StdError for Counter {}

        let inner: Box<DynError> = Box::new(Counter(1));
        let mut raw = RawError::from_boxed(inner, here());
        if let Some(c) = raw.outermost_mut().downcast_mut::<Counter>() {
            c.0 = 2;
        }
        assert_eq!(raw.root().to_string(), "2");
        if let Some(c) = raw.outermost_mut().downcast_mut::<Counter>() {
            c.0 += 1;
        }
        assert_eq!(raw.outermost().to_string(), "3");
        let b = raw.take::<Box<DynError>>().ok();
        assert!(b.is_some_and(|b| b.to_string() == "3"));
    }
}
