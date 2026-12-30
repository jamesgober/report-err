//! The creation hook, reporting, and records (PLAN 7.16).

use alloc::borrow::Cow;
use core::fmt::Display;
use core::panic::Location;

use define_err::{Annotate, CreationInfo, ErrorRecord, Kinds, TrailEntry, TrailStep};

use crate::codes::Summary;
use crate::error::Error;
use crate::format::{ErrorText, Shown};
use crate::raw::REPORTED;
use crate::trace::StepKind;

#[cfg(feature = "std")]
std::thread_local! {
    /// Set while this thread runs the creation hook, so an error the hook
    /// makes does not call it again.
    static IN_HOOK: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// What the hook writes to: the new error's fields and kinds. The extension
/// block is made only if the hook adds something.
struct Annotator<'a> {
    error: &'a mut Error,
}

impl Annotate for Annotator<'_> {
    fn field(&mut self, key: &'static str, value: &dyn Display) {
        self.error.add_field(key, value);
    }

    fn kind(&mut self, kinds: Kinds) {
        self.error.raw.add_kinds(kinds);
    }
}

impl Error {
    /// Adds a field from the creation hook within the byte budget, which
    /// the fields share with the extras when there are any (D-102).
    fn add_field(&mut self, key: &'static str, value: &dyn Display) {
        let (fields, extras) = self.raw.fields_mut();
        let used = extras.as_ref().map_or_else(|| fields.bytes(), |e| e.bytes);
        let charged = fields.add(key, value, crate::limits::max_bytes().saturating_sub(used));
        if let Some(extras) = extras {
            extras.bytes = extras.bytes.saturating_add(charged);
        }
    }

    /// What every new error gets: a backtrace when std's rules turn them
    /// on, then the creation hook. Context layers never come through here.
    /// Inlined, so an error made with no hook installed pays one load and a
    /// branch here, not a call (D-099).
    #[inline]
    pub(crate) fn created(self) -> Error {
        let error = self.capture_backtrace();
        match define_err::creation_hook() {
            None => error,
            Some(hook) => error.run_hook(hook),
        }
    }

    #[cold]
    #[inline(never)]
    fn run_hook(mut self, hook: &'static dyn define_err::CreationHook) -> Error {
        #[cfg(feature = "std")]
        {
            if IN_HOOK.with(core::cell::Cell::get) {
                return self;
            }
            IN_HOOK.with(|flag| flag.set(true));
        }
        let info = CreationInfo::new(self.raw.origin(), self.raw.code(), self.raw.type_name());
        #[cfg(feature = "std")]
        {
            let mut out = Annotator { error: &mut self };
            let call = std::panic::AssertUnwindSafe(|| hook.on_create(&info, &mut out));
            if let Err(payload) = std::panic::catch_unwind(call) {
                crate::panic::drop_payload(payload);
                self.add_field("creation_hook", &"panicked");
            }
            IN_HOOK.with(|flag| flag.set(false));
        }
        #[cfg(not(feature = "std"))]
        hook.on_create(&info, &mut Annotator { error: &mut self });
        self
    }

    /// Hands the error to define-err's reporting facade, once.
    ///
    /// With a reporter installed, the first call, from any thread, sets a
    /// flag and returns `true`, and the reporter receives the error's
    /// [`record`](Error::record), with every message already written through
    /// the guarded renderer; later calls return `false` and do nothing, so
    /// outer layers never report twice. When define-err's minimum severity or
    /// kinds mask would drop the event, the record is not built
    /// (`define_err::would_deliver`), and the call still counts.
    ///
    /// With no reporter installed it returns `false` and leaves the flag
    /// unset, so nothing is marked reported that nobody received: an error
    /// reported before `set_reporter` (at start-up, say) can be reported
    /// again once one is installed. The cost is one load (D-080).
    ///
    /// ```
    /// let error = report_err::err!("request failed");
    /// // No reporter is installed here: nothing received it.
    /// assert!(!error.report());
    /// assert!(!error.is_reported());
    /// ```
    #[track_caller]
    pub fn report(&self) -> bool {
        if !define_err::is_installed() {
            return false;
        }
        if self.raw.set_flags(REPORTED) & REPORTED != 0 {
            return false;
        }
        let summary = self.summary();
        if define_err::would_deliver(summary.severity, summary.kinds) {
            let record = self.record_with(true, Some(Location::caller()), &summary);
            define_err::report_record(&record);
        }
        true
    }

    /// Whether [`report`](Error::report) has run.
    #[must_use]
    pub fn is_reported(&self) -> bool {
        self.raw.flags() & REPORTED != 0
    }

    /// An owned, size-capped snapshot of the error, for anything that
    /// outlives it: a queue, a crash ring, another process.
    ///
    /// The chain (every context layer, the root, its sources) with each
    /// message written through the guarded renderer; the resolved code,
    /// severity, category, kinds, and public message; the sections, the
    /// hook's fields, the counts of children and suppressed errors; the
    /// trail; and the backtrace text when one was captured. Within
    /// define-err's `RecordLimits`.
    ///
    /// ```
    /// use report_err::Context;
    ///
    /// let error = std::fs::read("no/such/file").context("loading").unwrap_err();
    /// let record = error.record();
    /// assert_eq!(record.chain.len(), 2);
    /// assert_eq!(record.chain[0].message, "loading");
    /// assert!(record.handled);
    /// ```
    #[must_use]
    pub fn record(&self) -> ErrorRecord {
        self.record_with(true, None, &self.summary())
    }

    pub(crate) fn record_with(
        &self,
        handled: bool,
        reported_at: Option<&'static Location<'static>>,
        summary: &Summary,
    ) -> ErrorRecord {
        let mut record = ErrorRecord::new(
            summary.code,
            summary.severity,
            summary.category,
            summary.kinds,
        );
        // Public text only from a catalog entry, a `from_info` root, or the
        // category, never from an identity probe found on a link: any
        // `description()` can carry a probe (D-075).
        if let Some(text) = summary.public {
            record.public = Cow::Borrowed(text);
        }
        let frames = self.raw.frames();
        for (index, link) in self.chain().enumerate() {
            let text = ErrorText(link);
            let shown = Shown::guarded(&text);
            if index < frames {
                record.push_chain(&shown, None, "context");
            } else if let Some(id) = define_err::identify(link) {
                record.push_chain(&shown, id.code, id.type_name);
            } else if index == frames {
                record.push_chain(&shown, None, self.raw.type_name());
            } else {
                record.push_chain(&shown, None, "unknown");
            }
        }
        for section in self.sections() {
            let key = match section.kind {
                crate::SectionKind::Note => "note",
                crate::SectionKind::Warning => "warning",
                _ => "suggestion",
            };
            record.push_field(key, &section.text);
        }
        if let Some(fields) = self.raw.fields() {
            for (key, value) in fields.iter() {
                record.push_field(key, &value);
            }
        }
        if !self.children().is_empty() {
            record.push_field("children", &self.children().len());
        }
        if !self.suppressed().is_empty() {
            record.push_field("suppressed", &self.suppressed().len());
        }
        for step in self.trail() {
            let kind = match step.kind {
                StepKind::Origin => TrailStep::Created,
                StepKind::Context => TrailStep::Context,
                _ => TrailStep::Converted,
            };
            record.push_trail(TrailEntry::new(step.location, kind));
        }
        if let Some(location) = reported_at {
            record.push_trail(TrailEntry::new(location, TrailStep::Reported));
        }
        #[cfg(feature = "std")]
        if let Some(backtrace) = self.backtrace() {
            record.set_backtrace(backtrace);
        }
        record.set_handled(handled);
        record
    }
}

/// Reports an error that has nowhere to go (in `Drop`, in a thread nobody
/// joins) through define-err's facade, as unhandled. Returns `true` when a
/// reporter is installed to receive it.
///
/// With no reporter installed and `std` on, it writes one guarded, escaped
/// line to standard error instead, so the error is never lost silently.
///
/// ```
/// struct Segment;
///
/// impl Drop for Segment {
///     fn drop(&mut self) {
///         let flushed: Result<(), report_err::Error> = Err(report_err::err!("disk full"));
///         if let Err(error) = flushed {
///             report_err::report_unhandled(error.context("flushing a segment on drop"));
///         }
///     }
/// }
///
/// drop(Segment);
/// ```
#[track_caller]
pub fn report_unhandled(error: Error) -> bool {
    if define_err::is_installed() {
        error.raw.set_flags(REPORTED);
        let summary = error.summary();
        if define_err::would_deliver(summary.severity, summary.kinds) {
            let record = error.record_with(false, Some(Location::caller()), &summary);
            define_err::report_record(&record);
        }
        return true;
    }
    #[cfg(feature = "std")]
    crate::exit::unhandled_line(&error);
    false
}
