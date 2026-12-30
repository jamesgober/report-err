//! What an error carries besides its context layers: attachments, sections,
//! trace points, an explicit exit code, the backtrace, and the counters of
//! what a budget dropped. Kept in a block of their own (the extras), which
//! the extension block points to and an error allocates the first time it
//! needs any of it (PLAN 7.2, D-052).

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::{Any, TypeId};
use core::fmt::{self, Display, Write};
use core::panic::Location;

use crate::limits;

/// How a section reads in the report.
///
/// ```
/// use report_err::{Error, SectionKind};
///
/// let error = Error::msg("disk full").suggestion("free some space");
/// let kinds: Vec<SectionKind> = error.sections().map(|s| s.kind).collect();
/// assert_eq!(kinds, [SectionKind::Suggestion]);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[non_exhaustive]
pub enum SectionKind {
    /// A fact that helps explain the failure (`Note:`).
    Note,
    /// Something the reader should be careful about (`Warning:`).
    Warning,
    /// What to do about it (`Suggestion:`).
    Suggestion,
}

impl SectionKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            SectionKind::Note => "Note",
            SectionKind::Warning => "Warning",
            SectionKind::Suggestion => "Suggestion",
        }
    }
}

pub(crate) struct SectionData {
    pub(crate) kind: SectionKind,
    pub(crate) text: Cow<'static, str>,
}

type FmtFn = fn(&(dyn Any + Send + Sync), &mut fmt::Formatter<'_>) -> fmt::Result;

pub(crate) struct Attachment {
    pub(crate) value: Box<dyn Any + Send + Sync>,
    /// Set by `attach_display`: how to print the value under `Attachments:`.
    pub(crate) display: Option<FmtFn>,
}

impl Attachment {
    pub(crate) fn type_id(&self) -> TypeId {
        (*self.value).type_id()
    }
}

/// Prints an attachment added with `attach_display`.
pub(crate) struct ShowAttachment<'a>(pub(crate) &'a Attachment);

impl Display for ShowAttachment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.display {
            Some(show) => show(&*self.0.value, f),
            None => Ok(()),
        }
    }
}

pub(crate) fn show_as<A: Display + 'static>(
    value: &(dyn Any + Send + Sync),
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    match value.downcast_ref::<A>() {
        Some(value) => write!(f, "{value}"),
        None => Ok(()),
    }
}

/// One `.trace()` point: where, and how many context layers had been added
/// before it (counting layers a budget later dropped), which places it among
/// the layers in time.
#[derive(Clone, Copy)]
pub(crate) struct Point {
    pub(crate) location: &'static Location<'static>,
    pub(crate) after: u32,
}

/// Trace points: the first 4 and the latest 11.
pub(crate) const FIRST_POINTS: usize = 4;
pub(crate) const LATEST_POINTS: usize = 11;

#[derive(Default)]
pub(crate) struct Trace {
    first: [Option<Point>; FIRST_POINTS],
    latest: [Option<Point>; LATEST_POINTS],
    /// Points recorded in all.
    recorded: u32,
}

impl Trace {
    pub(crate) fn push(&mut self, point: Point) {
        let n = self.recorded as usize;
        if n < FIRST_POINTS {
            if let Some(slot) = self.first.get_mut(n) {
                *slot = Some(point);
            }
        } else if let Some(slot) = self.latest.get_mut((n - FIRST_POINTS) % LATEST_POINTS) {
            *slot = Some(point);
        }
        self.recorded = self.recorded.saturating_add(1);
    }

    /// Points dropped between the first 4 and the latest 11.
    pub(crate) fn dropped(&self) -> u32 {
        self.recorded
            .saturating_sub((FIRST_POINTS + LATEST_POINTS) as u32)
    }

    /// How many points are kept.
    pub(crate) fn kept(&self) -> usize {
        (self.recorded as usize).min(FIRST_POINTS + LATEST_POINTS)
    }

    /// Kept point `i`, oldest first.
    pub(crate) fn get(&self, i: usize) -> Option<Point> {
        let n = self.recorded as usize;
        if i < FIRST_POINTS {
            return if i < n {
                self.first.get(i).copied().flatten()
            } else {
                None
            };
        }
        if i >= self.kept() {
            return None;
        }
        // The oldest kept slot of the ring.
        let start = if n > FIRST_POINTS + LATEST_POINTS {
            (n - FIRST_POINTS) % LATEST_POINTS
        } else {
            0
        };
        self.latest
            .get((start + i - FIRST_POINTS) % LATEST_POINTS)
            .copied()
            .flatten()
    }

    #[cfg(test)]
    pub(crate) fn points(&self) -> impl Iterator<Item = Point> + '_ {
        (0..self.kept()).filter_map(|i| self.get(i))
    }
}

/// Counts of what a budget dropped.
#[derive(Default, Clone, Copy)]
pub(crate) struct Omitted {
    pub(crate) frames: u32,
    pub(crate) attachments: u32,
    pub(crate) sections: u32,
    pub(crate) truncated_text: u32,
    pub(crate) children: u32,
    pub(crate) suppressed: u32,
}

#[derive(Default)]
pub(crate) struct Extras {
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) sections: Vec<SectionData>,
    pub(crate) trace: Trace,
    #[cfg(feature = "std")]
    pub(crate) backtrace: Option<std::backtrace::Backtrace>,
    pub(crate) omitted: Omitted,
    /// Text and value bytes charged against `max_bytes`, the creation
    /// hook's fields included.
    pub(crate) bytes: usize,
    /// The failures this error is made of (several causes).
    pub(crate) children: Vec<crate::Error>,
    /// Failures that happened while handling this one; not causes.
    pub(crate) suppressed: Vec<crate::Error>,
    /// Errors below this one: children and suppressed errors, and theirs.
    pub(crate) below: u32,
    /// Levels of children and suppressed errors below this one.
    pub(crate) height: u32,
}

/// Fields kept per error, as in define-err's record.
pub(crate) const MAX_FIELDS: usize = 32;

/// Fields the extension block keeps in place before they move to the heap:
/// a hook that adds a request id, a node, and a shard costs no allocation of
/// its own (D-102).
const INLINE_FIELDS: usize = 4;
/// Value bytes kept in place, as for `INLINE_FIELDS`.
const INLINE_TEXT: usize = 64;

/// The creation hook's fields, kept in the extension block: up to
/// `INLINE_FIELDS` keys and `INLINE_TEXT` value bytes in place, then every
/// value in one string and each key with where its value ends (D-092,
/// D-102).
#[derive(Default)]
pub(crate) struct Fields {
    store: Store,
    /// Fields dropped at `MAX_FIELDS` or at the byte budget.
    pub(crate) omitted: u32,
    /// Values cut at the byte budget.
    pub(crate) cut: u32,
}

#[derive(Default)]
enum Store {
    /// No field yet: making the extension block writes only this tag.
    #[default]
    Empty,
    /// The values are whole `&str` pieces, so `text[..used]` is UTF-8; the
    /// bytes after the last end belong to a value being written.
    Inline {
        keys: [&'static str; INLINE_FIELDS],
        ends: [u8; INLINE_FIELDS],
        len: u8,
        used: u8,
        text: [u8; INLINE_TEXT],
    },
    Heap {
        text: String,
        ends: Vec<(&'static str, u32)>,
    },
}

impl Store {
    fn len(&self) -> usize {
        match self {
            Store::Empty => 0,
            Store::Inline { len, .. } => usize::from(*len),
            Store::Heap { ends, .. } => ends.len(),
        }
    }

    /// Value bytes written, a value being written included.
    fn text_len(&self) -> usize {
        match self {
            Store::Empty => 0,
            Store::Inline { used, .. } => usize::from(*used),
            Store::Heap { text, .. } => text.len(),
        }
    }

    fn text(&self) -> &str {
        match self {
            Store::Empty => "",
            Store::Inline { used, text, .. } => text
                .get(..usize::from(*used))
                .and_then(|bytes| core::str::from_utf8(bytes).ok())
                .unwrap_or(""),
            Store::Heap { text, .. } => text,
        }
    }

    /// Key `i` and where its value ends.
    fn entry(&self, i: usize) -> Option<(&'static str, usize)> {
        match self {
            Store::Empty => None,
            Store::Inline {
                keys, ends, len, ..
            } => {
                if i >= usize::from(*len) {
                    return None;
                }
                Some((*keys.get(i)?, usize::from(*ends.get(i)?)))
            }
            Store::Heap { ends, .. } => ends.get(i).map(|&(key, end)| (key, end as usize)),
        }
    }

    /// Moves the fields to the heap, keeping a value being written.
    fn spill(&mut self) {
        if matches!(self, Store::Heap { .. }) {
            return;
        }
        let mut text = String::with_capacity(2 * INLINE_TEXT);
        text.push_str(self.text());
        let mut ends = Vec::with_capacity(2 * INLINE_FIELDS);
        for i in 0..self.len() {
            if let Some((key, end)) = self.entry(i) {
                // `end` is at most `INLINE_TEXT`.
                ends.push((key, end as u32));
            }
        }
        *self = Store::Heap { text, ends };
    }

    fn push_str(&mut self, s: &str) {
        if let Store::Empty = self {
            *self = Store::Inline {
                keys: [""; INLINE_FIELDS],
                ends: [0; INLINE_FIELDS],
                len: 0,
                used: 0,
                text: [0; INLINE_TEXT],
            };
        }
        if let Store::Inline { used, text, .. } = self {
            let at = usize::from(*used);
            if let Some(slot) = text.get_mut(at..at + s.len()) {
                slot.copy_from_slice(s.as_bytes());
                // At most `INLINE_TEXT`, which fits a `u8`.
                *used = (at + s.len()) as u8;
                return;
            }
        }
        self.spill();
        if let Store::Heap { text, .. } = self {
            text.push_str(s);
        }
    }

    /// Ends the value being written with `key`.
    fn push_key(&mut self, key: &'static str) {
        if let Store::Empty = self {
            self.push_str("");
        }
        if let Store::Inline {
            keys,
            ends,
            len,
            used,
            ..
        } = self
        {
            let i = usize::from(*len);
            if let (Some(k), Some(e)) = (keys.get_mut(i), ends.get_mut(i)) {
                *k = key;
                *e = *used;
                *len += 1;
                return;
            }
        }
        self.spill();
        if let Store::Heap { text, ends } = self {
            // At most `MAX_FIELDS` values within the byte budget, so the end
            // fits in a `u32` whenever the budget does.
            ends.push((key, u32::try_from(text.len()).unwrap_or(u32::MAX)));
        }
    }
}

/// Writes a value into the store, up to `limit` value bytes in all. Moves
/// the store to the heap before it cuts, so a cut value is always cut in a
/// `String`; once cut it fails every write (D-059).
struct FieldWriter<'a> {
    store: &'a mut Store,
    limit: usize,
    cut: bool,
}

impl Write for FieldWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.cut {
            return Err(fmt::Error);
        }
        let room = self.limit.saturating_sub(self.store.text_len());
        if s.len() <= room {
            self.store.push_str(s);
            return Ok(());
        }
        let mut at = room;
        while at > 0 && !s.is_char_boundary(at) {
            at -= 1;
        }
        self.store.spill();
        self.store.push_str(s.get(..at).unwrap_or(""));
        self.cut = true;
        Err(fmt::Error)
    }
}

impl Fields {
    pub(crate) fn is_empty(&self) -> bool {
        self.store.len() == 0
    }

    /// Key and value bytes kept, as charged against `max_bytes`.
    pub(crate) fn bytes(&self) -> usize {
        let keys: usize = self.iter().map(|(key, _)| key.len()).sum();
        keys.saturating_add(self.store.text_len())
    }

    /// Each key with its value, in the order the hook added them.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> + '_ {
        let text = self.store.text();
        let mut start = 0;
        (0..self.store.len()).filter_map(move |i| {
            let (key, end) = self.store.entry(i)?;
            let value = text.get(start..end).unwrap_or("");
            start = end;
            Some((key, value))
        })
    }

    /// Adds a field within `MAX_FIELDS` and `room`, the bytes left in the
    /// error's budget, and returns the bytes it was charged. A value that
    /// does not fit is cut at a character boundary and ends with
    /// `...(truncated)`, and the whole still fits.
    pub(crate) fn add(&mut self, key: &'static str, value: &dyn Display, room: usize) -> usize {
        if self.store.len() >= MAX_FIELDS || key.len() >= room {
            self.omitted = self.omitted.saturating_add(1);
            return 0;
        }
        let room = room - key.len();
        let start = self.store.text_len();
        let mut out = FieldWriter {
            store: &mut self.store,
            limit: start.saturating_add(room),
            cut: false,
        };
        let _ = write!(out, "{value}");
        if out.cut {
            if let Store::Heap { text, .. } = &mut self.store {
                let mut at = start
                    .saturating_add(room.saturating_sub(TRUNCATED.len()))
                    .min(text.len());
                while at > 0 && !text.is_char_boundary(at) {
                    at -= 1;
                }
                text.truncate(at);
                if room >= TRUNCATED.len() {
                    text.push_str(TRUNCATED);
                }
            }
            self.cut = self.cut.saturating_add(1);
        }
        self.store.push_key(key);
        key.len() + (self.store.text_len() - start)
    }
}

impl Extras {
    fn room(&self) -> usize {
        limits::max_bytes().saturating_sub(self.bytes)
    }

    /// Adds a section whose owned text came from
    /// [`format_bounded`](Extras::format_bounded), so it already fits.
    pub(crate) fn add_section(&mut self, kind: SectionKind, text: Cow<'static, str>) {
        if self.sections.len() >= limits::max_sections() {
            self.omitted.sections = self.omitted.sections.saturating_add(1);
            return;
        }
        if let Cow::Owned(text) = &text {
            self.bytes = self.bytes.saturating_add(text.len());
        }
        self.sections.push(SectionData { kind, text });
    }

    /// Formats `value` once, within the bytes left: when it does not fit, it
    /// is cut at a character boundary and ends with `...(truncated)`, and the
    /// whole still fits.
    pub(crate) fn format_bounded(&mut self, value: &dyn Display) -> String {
        let room = self.room();
        let mut out = Bounded {
            text: String::new(),
            limit: room,
            cut: false,
        };
        let _ = write!(out, "{value}");
        if out.cut {
            let mut at = room.saturating_sub(TRUNCATED.len()).min(out.text.len());
            while at > 0 && !out.text.is_char_boundary(at) {
                at -= 1;
            }
            out.text.truncate(at);
            if room >= TRUNCATED.len() {
                out.text.push_str(TRUNCATED);
            }
            self.omitted.truncated_text = self.omitted.truncated_text.saturating_add(1);
        }
        out.text
    }

    pub(crate) fn add_attachment(&mut self, attachment: Attachment, size: usize) {
        if self.attachments.len() >= limits::max_attachments() || size > self.room() {
            self.omitted.attachments = self.omitted.attachments.saturating_add(1);
            return;
        }
        self.bytes = self.bytes.saturating_add(size);
        self.attachments.push(attachment);
    }
}

/// Appended where text was cut at the byte budget.
pub(crate) const TRUNCATED: &str = "...(truncated)";

/// A `String` writer that keeps at most `limit` bytes, cut at a character
/// boundary. Once cut it fails every write, so a `Display` that writes until
/// its writer fails stops there (D-059).
struct Bounded {
    text: String,
    limit: usize,
    cut: bool,
}

impl Write for Bounded {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.cut {
            return Err(fmt::Error);
        }
        let room = self.limit.saturating_sub(self.text.len());
        if s.len() <= room {
            self.text.push_str(s);
            return Ok(());
        }
        let mut at = room;
        while at > 0 && !s.is_char_boundary(at) {
            at -= 1;
        }
        self.text.push_str(s.get(..at).unwrap_or(""));
        self.cut = true;
        Err(fmt::Error)
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec::Vec;

    use super::*;

    fn at() -> &'static Location<'static> {
        Location::caller()
    }

    #[test]
    fn test_trace_keeps_first_four_and_latest_eleven() {
        for count in [0u32, 4, 5, 15, 16, 1000] {
            let mut trace = Trace::default();
            for i in 0..count {
                trace.push(Point {
                    location: at(),
                    after: i,
                });
            }
            let kept: Vec<u32> = trace.points().map(|p| p.after).collect();
            let want: Vec<u32> = if count <= 15 {
                (0..count).collect()
            } else {
                (0..4).chain(count - 11..count).collect()
            };
            assert_eq!(kept, want, "count = {count}");
            assert_eq!(trace.dropped(), count.saturating_sub(15));
        }
    }

    #[test]
    fn test_trace_recorded_counter_saturates() {
        let mut trace = Trace {
            recorded: u32::MAX - 1,
            ..Trace::default()
        };
        trace.push(Point {
            location: at(),
            after: 0,
        });
        trace.push(Point {
            location: at(),
            after: 0,
        });
        assert_eq!(trace.recorded, u32::MAX);
    }

    #[test]
    fn test_section_text_is_cut_at_a_character_boundary() {
        // 18 bytes left: "aé" (3) and the 14-byte marker fit; "€" would not.
        let mut extras = Extras {
            bytes: limits::max_bytes() - 18,
            ..Extras::default()
        };
        let text = extras.format_bounded(&"aé€bcdefghijklmnopqrstuvwxyz");
        assert_eq!(text, "aé...(truncated)", "{text}");
        assert!(text.len() <= 18);
        assert_eq!(extras.omitted.truncated_text, 1);
        let mut full = Extras {
            bytes: limits::max_bytes(),
            ..Extras::default()
        };
        assert_eq!(full.format_bounded(&"x"), "");
        extras.add_section(SectionKind::Note, Cow::Owned("ok".to_string()));
        assert_eq!(extras.sections.len(), 1);
    }

    #[test]
    fn test_fields_share_one_buffer_and_keep_their_bounds() {
        // D-092: values in one string; a cut value ends where it was cut,
        // and the next field starts after it.
        let room = limits::max_bytes();
        let mut fields = Fields::default();
        assert_eq!(fields.add("a", &"one", room), 4);
        assert_eq!(fields.add("b", &"", room), 1);
        assert_eq!(fields.add("c", &"tw\u{e9}", room), 5);
        let got: Vec<_> = fields.iter().collect();
        assert_eq!(got, [("a", "one"), ("b", ""), ("c", "tw\u{e9}")]);
        assert_eq!(fields.bytes(), "abc".len() + "one".len() + "tw\u{e9}".len());
        assert!(matches!(fields.store, Store::Inline { .. }));

        // 19 bytes left: the key (1), then "x\u{e9}" (3) and the marker fit.
        let mut cut = Fields::default();
        assert_eq!(
            cut.add("k", &"x\u{e9}\u{20ac}bcdefghijklmnopqrstuvwxyz", 19),
            18
        );
        assert_eq!(cut.cut, 1);
        let got: Vec<_> = cut.iter().collect();
        assert_eq!(got, [("k", "x\u{e9}...(truncated)")]);
        // Nothing left: the next field is counted as omitted, not added.
        assert_eq!(cut.add("m", &"y", 19 - 18), 0);
        assert_eq!(cut.iter().count(), 1);
        assert_eq!(cut.omitted, 1);

        let mut many = Fields::default();
        for i in 0..MAX_FIELDS + 3 {
            many.add("f", &i, room);
        }
        assert_eq!(many.iter().count(), MAX_FIELDS);
        assert_eq!(many.iter().last(), Some(("f", "31")));
        assert_eq!(many.omitted, 3);
    }

    #[test]
    fn test_fields_stay_in_place_then_move_whole() {
        // D-102: four short fields stay in the block; a fifth field, or a
        // value past the inline bytes, moves every field to the heap with
        // its value whole, even one written in several pieces.
        struct Pieces;
        impl Display for Pieces {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for _ in 0..10 {
                    f.write_str("0123456789")?;
                }
                Ok(())
            }
        }
        let room = limits::max_bytes();
        let mut fields = Fields::default();
        for (key, value) in [("request", 4021), ("node", 7), ("shard", 12), ("try", 3)] {
            fields.add(key, &value, room);
        }
        assert!(matches!(fields.store, Store::Inline { .. }));
        fields.add("fifth", &"v", room);
        assert!(matches!(fields.store, Store::Heap { .. }));
        let got: Vec<_> = fields.iter().collect();
        assert_eq!(
            got,
            [
                ("request", "4021"),
                ("node", "7"),
                ("shard", "12"),
                ("try", "3"),
                ("fifth", "v")
            ]
        );

        let mut long = Fields::default();
        long.add("a", &"short", room);
        long.add("b", &Pieces, room);
        long.add("c", &"after", room);
        assert!(matches!(long.store, Store::Heap { .. }));
        let got: Vec<_> = long.iter().collect();
        assert_eq!(
            got,
            [
                ("a", "short"),
                ("b", &"0123456789".repeat(10)[..]),
                ("c", "after")
            ]
        );
        assert_eq!(long.bytes(), 3 + 5 + 100 + 5);

        // Exactly the inline bytes stays in place.
        let mut full = Fields::default();
        full.add("k", &"x".repeat(INLINE_TEXT), room);
        assert!(matches!(full.store, Store::Inline { .. }));
        assert_eq!(full.iter().next().map(|(_, v)| v.len()), Some(INLINE_TEXT));
    }

    #[test]
    fn test_fields_cut_while_in_place_keeps_earlier_fields() {
        // A cut moves the fields to the heap first; the fields before it
        // keep their values and the cut one ends with the marker.
        let mut fields = Fields::default();
        fields.add("a", &"one", 64);
        let room = 64 - fields.bytes();
        fields.add("b", &"y".repeat(100), room);
        assert!(matches!(fields.store, Store::Heap { .. }));
        assert_eq!(fields.cut, 1);
        assert!(fields.bytes() <= 64, "{}", fields.bytes());
        let got: Vec<_> = fields.iter().collect();
        assert_eq!(got[0], ("a", "one"));
        assert!(got[1].1.ends_with(TRUNCATED), "{:?}", got[1]);
    }

    #[test]
    fn test_format_bounded_stops_a_display_that_never_ends() {
        // T4: writes until its writer fails.
        struct Forever;
        impl Display for Forever {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                loop {
                    f.write_str("x")?;
                }
            }
        }
        let mut extras = Extras::default();
        let text = extras.format_bounded(&Forever);
        assert!(text.len() <= limits::max_bytes(), "{}", text.len());
        assert!(text.ends_with(TRUNCATED));
    }

    #[test]
    fn test_section_and_attachment_budgets() {
        let mut extras = Extras::default();
        for _ in 0..limits::max_sections() + 2 {
            extras.add_section(SectionKind::Note, Cow::Borrowed("n"));
        }
        assert_eq!(extras.sections.len(), limits::max_sections());
        assert_eq!(extras.omitted.sections, 2);
        for i in 0..limits::max_attachments() + 3 {
            extras.add_attachment(
                Attachment {
                    value: Box::new(i),
                    display: None,
                },
                8,
            );
        }
        assert_eq!(extras.attachments.len(), limits::max_attachments());
        assert_eq!(extras.omitted.attachments, 3);
    }
}
