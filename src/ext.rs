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
    pub(crate) fields: u32,
}

#[derive(Default)]
pub(crate) struct Extras {
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) sections: Vec<SectionData>,
    pub(crate) trace: Trace,
    /// Kinds added with `with_kind`.
    pub(crate) kinds: define_err::Kinds,
    #[cfg(feature = "std")]
    pub(crate) backtrace: Option<std::backtrace::Backtrace>,
    pub(crate) omitted: Omitted,
    /// Text and value bytes charged against `max_bytes`.
    pub(crate) bytes: usize,
    /// The failures this error is made of (several causes).
    pub(crate) children: Vec<crate::Error>,
    /// Failures that happened while handling this one; not causes.
    pub(crate) suppressed: Vec<crate::Error>,
    /// Fields the creation hook added.
    pub(crate) fields: Fields,
    /// Errors below this one: children and suppressed errors, and theirs.
    pub(crate) below: u32,
    /// Levels of children and suppressed errors below this one.
    pub(crate) height: u32,
}

/// Fields kept per error, as in define-err's record.
pub(crate) const MAX_FIELDS: usize = 32;

/// The creation hook's fields: every value in one string, and each key with
/// where its value ends. Two allocations for any number of fields, not one
/// per field (D-092).
#[derive(Default)]
pub(crate) struct Fields {
    text: String,
    ends: Vec<(&'static str, u32)>,
}

impl Fields {
    pub(crate) fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// Each key with its value, in the order the hook added them.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> + '_ {
        let mut start = 0;
        self.ends.iter().map(move |&(key, end)| {
            let end = end as usize;
            let value = self.text.get(start..end).unwrap_or("");
            start = end;
            (key, value)
        })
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
        self.format_bounded_onto(String::new(), value)
    }

    /// `format_bounded`, appending to `text`: the budget counts only what is
    /// appended.
    fn format_bounded_onto(&mut self, text: String, value: &dyn Display) -> String {
        let room = self.room();
        let start = text.len();
        let mut out = Bounded {
            text,
            limit: start.saturating_add(room),
            cut: false,
        };
        let _ = write!(out, "{value}");
        if out.cut {
            let mut at = start
                .saturating_add(room.saturating_sub(TRUNCATED.len()))
                .min(out.text.len());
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

    /// Adds a field from the creation hook, within `MAX_FIELDS` and the byte
    /// budget.
    pub(crate) fn add_field(&mut self, key: &'static str, value: &dyn Display) {
        if self.fields.ends.len() >= MAX_FIELDS || key.len() >= self.room() {
            self.omitted.fields = self.omitted.fields.saturating_add(1);
            return;
        }
        self.bytes = self.bytes.saturating_add(key.len());
        if self.fields.ends.is_empty() {
            // Room for a few short fields, so a hook that adds three or four
            // does not grow either buffer.
            self.fields.ends.reserve(4);
            self.fields.text.reserve(64);
        }
        let text = core::mem::take(&mut self.fields.text);
        let start = text.len();
        let text = self.format_bounded_onto(text, value);
        self.bytes = self.bytes.saturating_add(text.len() - start);
        // At most `MAX_FIELDS` values within the byte budget, so the end
        // fits in a `u32` whenever the budget does.
        let end = u32::try_from(text.len()).unwrap_or(u32::MAX);
        self.fields.text = text;
        self.fields.ends.push((key, end));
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
        let mut extras = Extras::default();
        extras.add_field("a", &"one");
        extras.add_field("b", &"");
        extras.add_field("c", &"tw\u{e9}");
        let got: Vec<_> = extras.fields.iter().collect();
        assert_eq!(got, [("a", "one"), ("b", ""), ("c", "tw\u{e9}")]);
        assert_eq!(extras.bytes, "abc".len() + "one".len() + "tw\u{e9}".len());

        // 19 bytes left: the key (1), then "x\u{e9}" (3) and the marker fit.
        let mut cut = Extras {
            bytes: limits::max_bytes() - 19,
            ..Extras::default()
        };
        cut.add_field("k", &"x\u{e9}\u{20ac}bcdefghijklmnopqrstuvwxyz");
        assert_eq!(cut.omitted.truncated_text, 1);
        let got: Vec<_> = cut.fields.iter().collect();
        assert_eq!(got, [("k", "x\u{e9}...(truncated)")]);
        // Nothing left: the next field is counted as omitted, not added.
        cut.add_field("m", &"y");
        assert_eq!(cut.fields.iter().count(), 1);
        assert_eq!(cut.omitted.fields, 1);

        let mut many = Extras::default();
        for i in 0..MAX_FIELDS + 3 {
            many.add_field("f", &i);
        }
        assert_eq!(many.fields.iter().count(), MAX_FIELDS);
        assert_eq!(many.fields.iter().last(), Some(("f", "31")));
        assert_eq!(many.omitted.fields, 3);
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
