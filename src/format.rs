//! `Display` and `Debug` for `Error` (PLAN 7.8): `{}` the outermost message,
//! `{:#}` the chain on one line, `{:?}` the report, `{:#?}` a structural view.
//! None of them allocates.

use core::fmt::{self, Debug, Display, Write};
use core::panic::Location;

use crate::chain::Link;
use crate::error::Error;
use crate::ext::ShowAttachment;
use crate::limits::MAX_DEPTH;
use crate::trace::StepKind;

/// How a rendering treats the user's `Display` impls and the terminal.
#[derive(Clone, Copy)]
pub(crate) struct Mode {
    /// Control characters escaped and continuation lines indented (T6).
    pub(crate) escape: bool,
    /// Control characters escaped, continuation lines as written (D-073).
    /// Implied by `escape`.
    pub(crate) controls: bool,
    /// Each `Display` guarded: a panic prints `<display panicked>` and a
    /// failure `<display failed>`, and the rendering goes on.
    pub(crate) guard: bool,
}

impl Mode {
    /// `{:#}`: as written, not guarded.
    pub(crate) const PLAIN: Mode = Mode {
        escape: false,
        controls: false,
        guard: false,
    };
    /// `{:?}`: not guarded; control characters in messages escaped.
    pub(crate) const DEBUG: Mode = Mode {
        escape: false,
        controls: true,
        guard: false,
    };
    /// `render`: guarded; control characters in messages escaped.
    pub(crate) const GUARDED: Mode = Mode {
        escape: false,
        controls: true,
        guard: true,
    };
    /// `ExitReport` and `report_unhandled`: guarded and escaped for a terminal.
    #[cfg_attr(not(feature = "std"), allow(dead_code))]
    pub(crate) const TERMINAL: Mode = Mode {
        escape: true,
        controls: true,
        guard: true,
    };
}

/// An error as a `Display`, without trait upcasting (not on 1.81).
pub(crate) struct ErrorText<'a>(pub(crate) &'a (dyn core::error::Error + 'static));

impl Display for ErrorText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(self.0, f)
    }
}

/// A user's `Display`, written as is or guarded (`Mode::guard`).
pub(crate) struct Shown<'a> {
    d: &'a dyn Display,
    guard: bool,
}

impl<'a> Shown<'a> {
    pub(crate) fn new(d: &'a dyn Display, guard: bool) -> Shown<'a> {
        Shown { d, guard }
    }

    pub(crate) fn guarded(d: &'a dyn Display) -> Shown<'a> {
        Shown { d, guard: true }
    }
}

impl Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.guard {
            return self.d.fmt(f);
        }
        let mut watch = Watch {
            inner: f,
            failed: false,
        };
        match guarded_write(&mut watch, self.d) {
            Some(Ok(())) => Ok(()),
            // The writer failed: pass it on.
            Some(Err(_)) if watch.failed => Err(fmt::Error),
            Some(Err(_)) => f.write_str("<display failed>"),
            None => f.write_str("<display panicked>"),
        }
    }
}

/// Writes `d`; `None` when its `Display` panicked (with `std`).
fn guarded_write(out: &mut dyn Write, d: &dyn Display) -> Option<fmt::Result> {
    #[cfg(feature = "std")]
    {
        let call = std::panic::AssertUnwindSafe(|| write!(out, "{d}"));
        std::panic::catch_unwind(call)
            .map_err(crate::panic::drop_payload)
            .ok()
    }
    #[cfg(not(feature = "std"))]
    {
        Some(write!(out, "{d}"))
    }
}

/// Remembers whether the writer itself failed, to tell that apart from a
/// `Display` that returned an error.
struct Watch<'a> {
    inner: &'a mut dyn Write,
    failed: bool,
}

impl Write for Watch<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let result = self.inner.write_str(s);
        self.failed |= result.is_err();
        result
    }
}

/// Bytes of a formatted link kept for the de-duplication check. A string the
/// error holds itself (a string context layer, a message root) is compared
/// in place, whatever its length.
const KEEP: usize = 256;

/// The last `KEEP` bytes written to it, and how many were written in all.
struct Tail {
    buf: [u8; KEEP],
    len: usize,
}

impl Tail {
    fn new() -> Tail {
        Tail {
            buf: [0; KEEP],
            len: 0,
        }
    }

    /// The whole text's bytes, when it fit: for comparing, which needs no
    /// UTF-8 check.
    fn bytes(&self) -> Option<&[u8]> {
        self.buf.get(..self.len)
    }

    /// The whole text, when it fit.
    fn whole(&self) -> Option<&str> {
        if self.len > KEEP {
            return None;
        }
        self.buf
            .get(..self.len)
            .and_then(|b| core::str::from_utf8(b).ok())
    }

    /// The byte `back` positions before the end (0 is the last byte).
    fn byte_from_end(&self, back: usize) -> Option<u8> {
        if back >= self.len || back >= KEEP {
            return None;
        }
        let at = (self.len - 1 - back) % KEEP;
        self.buf.get(at).copied()
    }

    /// Whether the text ends with `text`.
    fn ends_with(&self, text: &[u8]) -> bool {
        if text.len() > self.len || text.len() > KEEP {
            return false;
        }
        // The usual case: everything fit, so the bytes are in order.
        if let Some(kept) = self.buf.get(..self.len) {
            return kept.ends_with(text);
        }
        text.iter()
            .rev()
            .enumerate()
            .all(|(back, b)| self.byte_from_end(back) == Some(*b))
    }
}

impl Write for Tail {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // The usual case: it fits after what is there, in one copy.
        if let Some(dst) = self.buf.get_mut(self.len..self.len + s.len()) {
            dst.copy_from_slice(s.as_bytes());
            self.len += s.len();
            return Ok(());
        }
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            let at = self.len % KEEP;
            let room = KEEP - at;
            let (now, later) = rest.split_at(room.min(rest.len()));
            if let Some(dst) = self.buf.get_mut(at..at + now.len()) {
                dst.copy_from_slice(now);
            }
            self.len += now.len();
            rest = later;
        }
        Ok(())
    }
}

/// A `Tail` that fails every write once more than `max` bytes were written
/// to it, for guarded output only (D-063). A link longer than a whole report
/// is not compared, and a `Display` that writes until its writer fails stops
/// here (T4). Unguarded `{:#}` and `{:?}` write to the `Tail` directly, as
/// they write any `Display` without a guard.
struct Limited<'a> {
    tail: &'a mut Tail,
    max: usize,
}

impl Limited<'_> {
    fn over(&self) -> bool {
        self.tail.len > self.max
    }
}

impl Write for Limited<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.over() {
            return Err(fmt::Error);
        }
        self.tail.write_str(s)
    }
}

/// Formats `error` into `tail`, guarded and stopped past `max_render`;
/// `false` when it was stopped. Out of line, so the unguarded `capture`
/// keeps the small frame `{:#}` and `{:?}` need (D-063).
#[inline(never)]
fn capture_limited(
    tail: &mut Tail,
    error: &(dyn core::error::Error + 'static),
) -> Result<bool, fmt::Error> {
    let mut limited = Limited {
        tail,
        max: crate::limits::max_render(),
    };
    let written = write!(limited, "{}", Shown::guarded(&ErrorText(error)));
    if limited.over() {
        return Ok(false);
    }
    written.map(|()| true)
}

/// The text of one link, for the de-duplication check: borrowed when the
/// error holds it as a string, otherwise in one of the two buffers.
#[derive(Clone, Copy)]
enum Text<'a> {
    None,
    Str(&'a str),
    Buf(usize),
    /// The only link: nothing to compare it with, so it is not formatted
    /// until it is written.
    Alone,
}

/// Two buffers, made only when a link has to be formatted, and used in turn
/// so the previous link's text is never overwritten by the current one.
struct Buffers {
    tails: [Option<Tail>; 2],
    guard: bool,
}

impl Buffers {
    fn new(mode: Mode) -> Buffers {
        Buffers {
            tails: [None, None],
            guard: mode.guard,
        }
    }

    fn tail(&self, slot: usize) -> Option<&Tail> {
        self.tails.get(slot).and_then(Option::as_ref)
    }

    /// The text of `link`, formatted into the buffer `prev` does not use when
    /// the error does not hold it as a string. A link that is both the first
    /// and the last (`last`, with no `prev`) is not formatted here: nothing
    /// compares with it.
    fn capture<'a>(
        &mut self,
        link: &Link<'a>,
        prev: Text<'_>,
        last: bool,
    ) -> Result<Text<'a>, fmt::Error> {
        if let Some(text) = link.text {
            return Ok(Text::Str(text));
        }
        if last && matches!(prev, Text::None) {
            return Ok(Text::Alone);
        }
        let slot = usize::from(matches!(prev, Text::Buf(0)));
        let Some(entry) = self.tails.get_mut(slot) else {
            return Ok(Text::None);
        };
        let tail = entry.get_or_insert_with(Tail::new);
        tail.len = 0;
        if self.guard {
            if !capture_limited(tail, link.error)? {
                return Ok(Text::None);
            }
        } else {
            write!(tail, "{}", Shown::new(&ErrorText(link.error), false))?;
        }
        Ok(Text::Buf(slot))
    }

    /// Whether `cur` repeats what `prev` already said: `prev` is exactly
    /// `cur`, or ends with `": "` followed by exactly `cur`.
    fn repeats(&self, prev: Text<'_>, cur: Text<'_>) -> bool {
        let cur = match cur {
            Text::Str(text) => text.as_bytes(),
            Text::Buf(slot) => match self.tail(slot).and_then(Tail::bytes) {
                Some(bytes) => bytes,
                None => return false,
            },
            Text::None | Text::Alone => return false,
        };
        match prev {
            Text::Str(prev) => {
                let prev = prev.as_bytes();
                prev == cur
                    || prev
                        .strip_suffix(cur)
                        .is_some_and(|head| head.ends_with(b": "))
            }
            Text::Buf(slot) => self.tail(slot).is_some_and(|prev| {
                prev.ends_with(cur)
                    && (prev.len == cur.len()
                        || (prev.byte_from_end(cur.len()) == Some(b' ')
                            && prev.byte_from_end(cur.len() + 1) == Some(b':')))
            }),
            Text::None | Text::Alone => false,
        }
    }

    /// Writes the link's text, from the borrowed string or the buffer when
    /// it fit, else by formatting the link again.
    fn write(&self, out: &mut dyn Write, text: Text<'_>, link: &Link<'_>) -> fmt::Result {
        match text {
            Text::Str(text) => out.write_str(text),
            Text::Buf(slot) => match self.tail(slot).and_then(Tail::whole) {
                Some(text) => out.write_str(text),
                None => write!(out, "{}", Shown::new(&ErrorText(link.error), self.guard)),
            },
            Text::None | Text::Alone => {
                write!(out, "{}", Shown::new(&ErrorText(link.error), self.guard))
            }
        }
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            write_chain(self, f, Mode::PLAIN)
        } else {
            write!(f, "{}", &**self)
        }
    }
}

/// `{:#}`: every link on one line, joined by `": "`, repeats skipped.
pub(crate) fn write_chain(error: &Error, f: &mut dyn Write, mode: Mode) -> fmt::Result {
    let mut buffers = Buffers::new(mode);
    let mut prev = Text::None;
    let mut first = true;
    let mut chain = error.chain();
    while let Some(link) = chain.next_link() {
        let cur = buffers.capture(&link, prev, chain.at_end())?;
        if !first && buffers.repeats(prev, cur) {
            prev = cur;
            continue;
        }
        if !first {
            f.write_str(": ")?;
        }
        buffers.write(f, cur, &link)?;
        first = false;
        prev = cur;
    }
    if chain.truncated() {
        f.write_str(": (chain truncated)")?;
    }
    Ok(())
}

impl Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            write_structure(self, f)
        } else {
            write_report(self, f)
        }
    }
}

/// `{:?}`: the report (anyhow's layout first, then report-err's blocks), with
/// control characters other than newline and tab escaped (D-073).
fn write_report(error: &Error, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    report(error, f, Mode::DEBUG)
}

/// Links `report` keeps from its first pass.
const SEEN: usize = 8;

/// Cause `n` is skipped as a repeat (`n` below the 4,096 links `max_chain`
/// allows). The first 64 causes in one word; the table for the rest is
/// filled in only for a chain that long, so a report of a short chain does
/// not clear 512 bytes of stack first.
struct Skips {
    first: u64,
    rest: Option<[u64; 63]>,
}

impl Skips {
    fn new() -> Skips {
        Skips {
            first: 0,
            rest: None,
        }
    }

    fn set(&mut self, n: usize) {
        if n < 64 {
            self.first |= 1 << n;
        } else if let Some(word) = self.rest.get_or_insert([0; 63]).get_mut(n / 64 - 1) {
            *word |= 1 << (n % 64);
        }
    }

    fn get(&self, n: usize) -> bool {
        if n < 64 {
            return self.first & (1 << n) != 0;
        }
        self.rest
            .as_ref()
            .and_then(|rest| rest.get(n / 64 - 1))
            .is_some_and(|word| word & (1 << (n % 64)) != 0)
    }
}

/// Writes the report to `out`. With `mode.escape`, the form `ExitReport`
/// prints to a terminal: control characters in any message become `\u{..}`
/// text and a message's continuation lines are indented, so no message can
/// move the cursor or start a line that looks like a block of the report
/// (T6). With `mode.guard`, no `Display` can stop it (see `Shown`).
pub(crate) fn report(error: &Error, out: &mut dyn Write, mode: Mode) -> fmt::Result {
    // First pass: which causes repeat the link before them (cause n is the
    // link after the outermost one).
    let mut skip = Skips::new();
    let mut printed = 0usize;
    let mut buffers = Buffers::new(mode);
    let mut prev = Text::None;
    let mut links = 0usize;
    // The first links, kept so the second pass does not walk the chain
    // again (D-096); a longer chain is walked again.
    let mut seen: [Option<Link<'_>>; SEEN] = [None; SEEN];
    let truncated = {
        let mut chain = error.chain();
        while let Some(link) = chain.next_link() {
            let cur = buffers.capture(&link, prev, chain.at_end())?;
            if links > 0 {
                if buffers.repeats(prev, cur) {
                    skip.set(links - 1);
                } else {
                    printed += 1;
                }
            }
            if let Some(slot) = seen.get_mut(links) {
                *slot = Some(link);
            }
            prev = cur;
            links += 1;
        }
        chain.truncated()
    };
    // The innermost link's text is still in its buffer (usually the root,
    // the one link the error does not hold as a string), so it is written
    // from there, not formatted a second time.
    let kept = match prev {
        Text::Buf(slot) => buffers.tail(slot).and_then(Tail::whole),
        _ => None,
    };
    let last = links.saturating_sub(1);
    let show = |index: usize, link: &Link<'_>, out: &mut dyn Write, indent: &'static str| match kept
        .filter(|_| index == last)
        .or(link.text)
    {
        Some(text) => message_str(out, mode, indent, text),
        None => message(out, mode, indent, &LinkText(link)),
    };

    let mut again = (links > SEEN).then(|| error.chain());
    let mut at = 0usize;
    let mut next_link = || match again.as_mut() {
        Some(chain) => chain.next_link(),
        None => {
            let link = seen.get(at).copied().flatten();
            at += 1;
            link
        }
    };
    if let Some(outer) = next_link() {
        show(0, &outer, out, "    ")?;
    }
    if printed > 0 {
        out.write_str("\n\nCaused by:")?;
        let mut number = 0usize;
        let mut n = 0usize;
        while let Some(link) = next_link() {
            let skipped = skip.get(n);
            n += 1;
            if skipped {
                continue;
            }
            out.write_str("\n")?;
            let mut indented = Indented {
                inner: out,
                number: (printed > 1).then_some(number),
                started: false,
            };
            show(n, &link, &mut indented, "")?;
            number += 1;
        }
    }
    if truncated {
        out.write_str("\n    (chain truncated)")?;
    }

    write_causes(error, out, mode)?;

    let extras = error.raw.extras();
    if let Some(extras) = extras.filter(|e| !e.sections.is_empty()) {
        out.write_str("\n")?;
        for section in &extras.sections {
            write!(out, "\n{}: ", section.kind.label())?;
            message(out, mode, "    ", &section.text)?;
        }
    }

    let suppressed = error.suppressed();
    if !suppressed.is_empty() {
        out.write_str("\n\nSuppressed:")?;
        for other in suppressed {
            out.write_str("\n    ")?;
            one_line(out, mode, "    ", other)?;
        }
    }

    match error.code_line() {
        Some(line) => {
            write!(out, "\n\nCode: {line}")?;
            if let Some(help) = line.help {
                write!(out, "\nHelp: {help}")?;
            }
            out.write_str("\nLocation: ")?;
        }
        None => out.write_str("\n\nLocation: ")?,
    }
    write_location(out, error.location())?;

    let origin = error.location();
    if error.trail().any(|step| !same_place(step.location, origin)) {
        out.write_str("\nTrace:")?;
        for (n, step) in error.trail().enumerate() {
            let mut head = Short::new();
            head.push(b"\n");
            head.number(n, 5);
            head.push(b": ");
            out.write_str(head.text())?;
            write_location(out, step.location)?;
            out.write_str("  ")?;
            match (step.kind, step.context) {
                (StepKind::Origin, _) => out.write_str("(origin)")?,
                (StepKind::Context, Some(layer)) => match frame_text(layer) {
                    Some(text) => message_str(out, mode, "         ", text)?,
                    None => message(out, mode, "         ", &format_args!("{layer}"))?,
                },
                _ => out.write_str("(trace)")?,
            }
        }
    }

    if let Some(extras) = extras {
        let mut shown = extras
            .attachments
            .iter()
            .filter(|a| a.display.is_some())
            .peekable();
        if shown.peek().is_some() {
            out.write_str("\nAttachments:")?;
            for attachment in shown {
                out.write_str("\n    ")?;
                message(out, mode, "    ", &ShowAttachment(attachment))?;
            }
        }
    }
    if let Some(fields) = error.raw.fields().filter(|f| !f.is_empty()) {
        out.write_str("\nFields:")?;
        for (key, value) in fields.iter() {
            write!(out, "\n    {key} = ")?;
            message_str(out, mode, "    ", value)?;
        }
    }

    let omitted = Omitted::of(error);
    if omitted.any() {
        write!(out, "\nOmitted: {omitted}")?;
    }

    #[cfg(feature = "std")]
    if let Some(backtrace) = error.backtrace() {
        write!(out, "\n\nBacktrace:\n{backtrace}")?;
    }
    Ok(())
}

/// Whether two locations are the same place: the same `&'static` first,
/// which is the usual case (a layer added where the error was made), so the
/// file names are compared only when the pointers differ.
fn same_place(a: &Location<'_>, b: &Location<'_>) -> bool {
    core::ptr::eq(a, b) || a == b
}

/// `file:line:column`, as `Location`'s own `Display` writes it, in two
/// writes and with the numbers made by hand: the report prints one per
/// trace step, and the formatter's integer path was most of the report's
/// time (D-052).
fn write_location(out: &mut dyn Write, at: &Location<'_>) -> fmt::Result {
    out.write_str(at.file())?;
    // `:line:column`, filled from the end; two `u32`s take at most 22 bytes.
    let mut tail = [b':'; 22];
    let end = tail.len();
    let start = digits_before(&mut tail, end, at.column());
    let start = digits_before(&mut tail, start.saturating_sub(1), at.line());
    let tail = tail.get(start.saturating_sub(1)..).unwrap_or(&[]);
    // Only ASCII digits and colons, so this never fails.
    out.write_str(core::str::from_utf8(tail).unwrap_or(""))
}

/// Writes `n` in decimal so that it ends just before `end`; returns where it
/// starts.
fn digits_before(buf: &mut [u8], mut end: usize, mut n: u32) -> usize {
    loop {
        end = end.saturating_sub(1);
        if let Some(slot) = buf.get_mut(end) {
            // `n % 10` is below 10, so this is an ASCII digit.
            *slot = b'0' + (n % 10) as u8;
        }
        n /= 10;
        if n == 0 || end == 0 {
            return end;
        }
    }
}

/// A few ASCII bytes built on the stack and written at once.
struct Short {
    buf: [u8; 64],
    len: usize,
}

impl Short {
    fn new() -> Short {
        Short {
            buf: [0; 64],
            len: 0,
        }
    }

    /// Appends ASCII `bytes`; what does not fit is dropped.
    fn push(&mut self, bytes: &[u8]) {
        let end = (self.len + bytes.len()).min(self.buf.len());
        let src = bytes.get(..end - self.len).unwrap_or(&[]);
        if let Some(dst) = self.buf.get_mut(self.len..end) {
            dst.copy_from_slice(src);
        }
        self.len = end;
    }

    /// Appends `n` in decimal, right-aligned in `width` columns (at most 20).
    fn number(&mut self, mut n: usize, width: usize) {
        let mut digits = [b' '; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            if let Some(slot) = digits.get_mut(start) {
                // `n % 10` is below 10, so this is an ASCII digit.
                *slot = b'0' + (n % 10) as u8;
            }
            n /= 10;
            if n == 0 || start == 0 {
                break;
            }
        }
        let start = start.min(digits.len().saturating_sub(width));
        self.push(digits.get(start..).unwrap_or(&[]));
    }

    fn text(&self) -> &str {
        // Only ASCII is pushed, so this never fails.
        core::str::from_utf8(self.buf.get(..self.len).unwrap_or(&[])).unwrap_or("")
    }
}

/// Which form [`Error::render`] writes.
///
/// ```
/// use report_err::RenderStyle;
///
/// let error = report_err::err!("x").context("y");
/// let mut text = String::new();
/// error.render(&mut text, RenderStyle::Chain).unwrap();
/// assert_eq!(text, "y: x");
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum RenderStyle {
    /// The outermost message, as `{}`.
    Message,
    /// The chain on one line, as `{:#}`.
    Chain,
    /// The report, as `{:?}`.
    Report,
}

impl Error {
    /// Writes `{}`, `{:#}`, or `{:?}` in a form that cannot fail on the
    /// error's account, for code that must not fail while it prints an error
    /// (a panic hook, a crash path).
    ///
    /// Each `Display` is guarded: one that panics (with `std` and unwinding)
    /// prints `<display panicked>`, one that fails prints
    /// `<display failed>`, and the rest goes on. Output stops at
    /// `max_render` bytes with `(report truncated)`. Control characters
    /// other than newline and tab, and the bidirectional controls, are
    /// written as `\u{..}` text, as in `{:?}`.
    ///
    /// # Errors
    ///
    /// Only when `out` itself fails.
    ///
    /// ```
    /// use std::fmt;
    /// use report_err::{Error, RenderStyle};
    ///
    /// struct Broken;
    /// impl fmt::Display for Broken {
    ///     fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
    ///         Err(fmt::Error)
    ///     }
    /// }
    ///
    /// let error = report_err::err!("root").context(Broken);
    /// let mut text = String::new();
    /// error.render(&mut text, RenderStyle::Chain).unwrap();
    /// assert_eq!(text, "<display failed>: root");
    /// ```
    pub fn render(&self, out: &mut dyn Write, style: RenderStyle) -> fmt::Result {
        let mut capped = Capped {
            inner: out,
            written: 0,
            full: false,
        };
        let mode = Mode::GUARDED;
        // The report escapes each message where it writes it (`message`);
        // the one-line styles are all message text, so the whole output
        // goes through `Controls`.
        let result = match style {
            RenderStyle::Message => write!(
                Controls { inner: &mut capped },
                "{}",
                Shown::guarded(&ErrorText(&**self))
            ),
            RenderStyle::Chain => write_chain(self, &mut Controls { inner: &mut capped }, mode),
            RenderStyle::Report => report(self, &mut capped, mode),
        };
        if capped.full {
            return capped.inner.write_str("\n(report truncated)");
        }
        result
    }
}

/// Writes to a `fmt::Write` and stops at `max_render` bytes. Once full,
/// every write fails, so a `Display` that writes until its writer fails
/// stops too (T4); `render` then adds the truncation line.
struct Capped<'a> {
    inner: &'a mut dyn Write,
    written: usize,
    full: bool,
}

impl Write for Capped<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.full {
            return Err(fmt::Error);
        }
        let room = crate::limits::max_render().saturating_sub(self.written);
        let mut take = s.len().min(room);
        while take > 0 && !s.is_char_boundary(take) {
            take -= 1;
        }
        let part = s.get(..take).unwrap_or("");
        self.inner.write_str(part)?;
        self.written += part.len();
        if take < s.len() {
            self.full = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}

/// A link's text: the string the error holds, or the link's `Display`.
struct LinkText<'a, 'b>(&'a Link<'b>);

impl Display for LinkText<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.text {
            Some(text) => f.write_str(text),
            None => write!(f, "{}", self.0.error),
        }
    }
}

/// Writes one message, escaped when the report goes to a terminal (or its
/// control characters escaped, `mode.controls`) and guarded when the mode
/// says so. Every text of the report that does not come from the program
/// itself goes through here or `one_line`.
fn message(
    out: &mut dyn Write,
    mode: Mode,
    indent: &'static str,
    text: &dyn Display,
) -> fmt::Result {
    let text = Shown::new(text, mode.guard);
    if mode.escape {
        write!(Escaped { inner: out, indent }, "{text}")
    } else if mode.controls {
        write!(Controls { inner: out }, "{text}")
    } else {
        write!(out, "{text}")
    }
}

/// `message` for a string the error holds itself: no `Display` to guard, so
/// it is written (or scanned and written) directly, without a formatter.
fn message_str(out: &mut dyn Write, mode: Mode, indent: &'static str, text: &str) -> fmt::Result {
    if mode.escape {
        Escaped { inner: out, indent }.write_str(text)
    } else if mode.controls {
        Controls { inner: out }.write_str(text)
    } else {
        out.write_str(text)
    }
}

/// The text of a context layer that holds a string.
fn frame_text<'a>(layer: &'a (dyn core::error::Error + 'static)) -> Option<&'a str> {
    match &layer.downcast_ref::<crate::raw::Frame>()?.value {
        crate::frame::FrameValue::Static(text) => Some(text),
        crate::frame::FrameValue::Text(text) => Some(text.as_str()),
        crate::frame::FrameValue::Value(_) => None,
    }
}

/// Writes an error's chain on one line (`{:#}`), escaped and guarded as the
/// mode says.
fn one_line(out: &mut dyn Write, mode: Mode, indent: &'static str, error: &Error) -> fmt::Result {
    if mode.escape {
        write_chain(error, &mut Escaped { inner: out, indent }, mode)
    } else if mode.controls {
        write_chain(error, &mut Controls { inner: out }, mode)
    } else {
        write_chain(error, out, mode)
    }
}

/// `{:#}` for a terminal: guarded and escaped (`report_unhandled`).
#[cfg(feature = "std")]
pub(crate) fn write_chain_terminal(error: &Error, out: &mut dyn Write) -> fmt::Result {
    one_line(out, Mode::TERMINAL, "    ", error)
}

/// Indents for each level of `Causes`.
const LEVELS: &str = "                                                                                                                                                                                                                                                                    ";

/// `Causes (n):`, the children as a tree, each on one line. The walk keeps a
/// stack as deep as `max_depth` allows, never recursion.
fn write_causes(error: &Error, out: &mut dyn Write, mode: Mode) -> fmt::Result {
    let children = error.children();
    if children.is_empty() {
        return Ok(());
    }
    write!(out, "\n\nCauses ({}):", children.len())?;
    let mut stack: [(&[Error], usize); MAX_DEPTH + 1] = [(&[], 0); MAX_DEPTH + 1];
    let mut top = 0usize;
    if let Some(slot) = stack.get_mut(0) {
        *slot = (children, 0);
    }
    loop {
        let Some((level, number)) = stack.get_mut(top) else {
            return Ok(());
        };
        let Some((child, rest)) = level.split_first() else {
            match top.checked_sub(1) {
                Some(up) => top = up,
                None => return Ok(()),
            }
            continue;
        };
        *level = rest;
        let n = *number;
        *number += 1;
        let indent = LEVELS.get(..4 * (top + 1)).unwrap_or(LEVELS);
        write!(out, "\n{indent}{n}: ")?;
        one_line(out, mode, indent, child)?;
        let theirs = child.children();
        if !theirs.is_empty() {
            if let Some(slot) = stack.get_mut(top + 1) {
                *slot = (theirs, 0);
                top += 1;
            }
        }
    }
}

/// Escapes terminal control characters (C0 except newline and tab, DEL, C1)
/// and Unicode bidirectional controls as `\u{..}` text, and indents
/// each continuation line by `indent`.
struct Escaped<'a> {
    inner: &'a mut dyn Write,
    indent: &'static str,
}

impl Write for Escaped<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            match c {
                '\n' => {
                    self.inner.write_char('\n')?;
                    self.inner.write_str(self.indent)?;
                }
                '\t' => self.inner.write_char('\t')?,
                c if c.is_control() || is_bidi_control(c) => {
                    write!(self.inner, "\\u{{{:x}}}", u32::from(c))?
                }
                c => self.inner.write_char(c)?,
            }
        }
        Ok(())
    }
}

/// Escapes control characters other than newline and tab, and the
/// bidirectional controls, as `\u{..}` text, and passes the rest through
/// unchanged. `{:?}` and `render` write through it, so a message cannot move
/// the cursor, rewrite a line with a carriage return, or retitle a terminal
/// (T6, D-073). Newlines stay, so a multi-line message keeps its lines.
struct Controls<'a> {
    inner: &'a mut dyn Write,
}

/// Bytes `Controls` scans before it writes. A writer that fails (a full
/// `Capped`) then stops the scan, so a long message past `max_render` costs
/// one chunk more, not its whole length.
const CHUNK: usize = 4096;

impl Write for Controls<'_> {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() <= CHUNK {
            return self.write_chunk(s);
        }
        let mut rest = s;
        while !rest.is_empty() {
            let mut end = rest.len().min(CHUNK);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let (chunk, tail) = rest.split_at_checked(end).unwrap_or((rest, ""));
            self.write_chunk(chunk)?;
            rest = tail;
        }
        Ok(())
    }
}

/// Whether `bytes` holds a byte that can start a character `Controls`
/// escapes: a C0 control other than newline and tab, DEL, or 0xC2 and 0xE2,
/// the first bytes of the C1 and the bidirectional controls (and of other
/// characters, which the slow path then lets through). No early exit, so the
/// loop compiles to vector code (D-073).
#[inline]
fn may_need_escape(bytes: &[u8]) -> bool {
    if bytes.len() >= 64 {
        let mut found = false;
        for &b in bytes {
            found |= needs_escape(b);
        }
        return found;
    }
    // Shorter than a vector loop pays for (most messages): eight bytes at a
    // time, and byte by byte only for a word that has a candidate (D-096).
    let mut words = bytes.chunks_exact(8);
    for word in &mut words {
        let eight: [u8; 8] = word.try_into().unwrap_or_default();
        if word_has_candidate(u64::from_le_bytes(eight)) && word.iter().any(|&b| needs_escape(b)) {
            return true;
        }
    }
    words.remainder().iter().any(|&b| needs_escape(b))
}

/// The byte test of `may_need_escape`.
#[inline]
fn needs_escape(b: u8) -> bool {
    (b < 0x20) & (b != b'\n') & (b != b'\t') | (b == 0x7f) | (b == 0xc2) | (b == 0xe2)
}

const ONES: u64 = 0x0101_0101_0101_0101;
const HIGHS: u64 = 0x8080_8080_8080_8080;

/// Whether some byte of `w` is below 0x20 or is 0x7f, 0xc2, or 0xe2: a
/// superset of `needs_escape` (it also finds newline and tab). Exact for
/// "some byte", the standard zero-byte and less-than tests on a word.
#[inline]
fn word_has_candidate(w: u64) -> bool {
    let has_zero = |x: u64| x.wrapping_sub(ONES) & !x & HIGHS != 0;
    let below_space = w.wrapping_sub(ONES * 0x20) & !w & HIGHS != 0;
    below_space
        | has_zero(w ^ (ONES * 0x7f))
        | has_zero(w ^ (ONES * 0xc2))
        | has_zero(w ^ (ONES * 0xe2))
}

impl Controls<'_> {
    #[inline]
    fn write_chunk(&mut self, s: &str) -> fmt::Result {
        if !may_need_escape(s.as_bytes()) {
            return self.inner.write_str(s);
        }
        self.write_escaped(s)
    }

    #[cold]
    fn write_escaped(&mut self, s: &str) -> fmt::Result {
        let mut start = 0;
        for (i, c) in s.char_indices() {
            if c != '\n' && c != '\t' && (c.is_control() || is_bidi_control(c)) {
                self.inner.write_str(s.get(start..i).unwrap_or(""))?;
                write!(self.inner, "\\u{{{:x}}}", u32::from(c))?;
                start = i + c.len_utf8();
            }
        }
        self.inner.write_str(s.get(start..).unwrap_or(""))
    }
}

/// The bidirectional embedding, override, and isolate controls, which make a
/// terminal show the rest of a line in another order (PLAN 19, 0.4).
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// What the budgets dropped, for the `Omitted:` line.
struct Omitted {
    frames: u32,
    attachments: u32,
    sections: u32,
    points: u32,
    texts: u32,
    children: u32,
    suppressed: u32,
    fields: u32,
}

impl Omitted {
    fn of(error: &Error) -> Omitted {
        let extras = error.raw.extras();
        let fields = error.raw.fields();
        Omitted {
            frames: error.omitted_frames(),
            attachments: extras.map_or(0, |e| e.omitted.attachments),
            sections: extras.map_or(0, |e| e.omitted.sections),
            points: extras.map_or(0, |e| e.trace.dropped()),
            texts: extras
                .map_or(0, |e| e.omitted.truncated_text)
                .saturating_add(fields.map_or(0, |f| f.cut)),
            children: extras.map_or(0, |e| e.omitted.children),
            suppressed: extras.map_or(0, |e| e.omitted.suppressed),
            fields: fields.map_or(0, |f| f.omitted),
        }
    }

    fn any(&self) -> bool {
        self.frames > 0
            || self.attachments > 0
            || self.sections > 0
            || self.points > 0
            || self.texts > 0
            || self.children > 0
            || self.suppressed > 0
            || self.fields > 0
    }
}

impl Display for Omitted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = [
            (self.frames, "context layer", "context layers"),
            (self.attachments, "attachment", "attachments"),
            (self.sections, "section", "sections"),
            (self.points, "trace point", "trace points"),
            (self.texts, "text cut", "texts cut"),
            (self.children, "child", "children"),
            (self.suppressed, "suppressed error", "suppressed errors"),
            (self.fields, "field", "fields"),
        ];
        let mut first = true;
        for (count, one, many) in parts {
            if count == 0 {
                continue;
            }
            if !first {
                f.write_str(", ")?;
            }
            first = false;
            write!(f, "{count} {}", if count == 1 { one } else { many })?;
        }
        f.write_str(" (budget)")
    }
}

/// `{:#?}`: the parts of the error, for developers.
fn write_structure(error: &Error, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut s = f.debug_struct("Error");
    s.field("message", &Quoted(&**error));
    s.field("code", &CodeField(error.code()));
    s.field("location", &format_args!("{}", error.location()));
    s.field("layers", &Layers(error));
    s.field("root", &Root(error));
    s.field("children", &error.children().len());
    s.field("suppressed", &error.suppressed().len());
    s.field(
        "attachments",
        &error.raw.extras().map_or(0, |e| e.attachments.len()),
    );
    if error.omitted_frames() > 0 {
        s.field("omitted", &error.omitted_frames());
    }
    s.finish()
}

/// `None`, or the code as it displays (`DB-0042`).
struct CodeField(Option<define_err::Code>);

impl Debug for CodeField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(code) => write!(f, "{code}"),
            None => f.write_str("None"),
        }
    }
}

struct Layers<'a>(&'a Error);

impl Debug for Layers<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = &self.0.raw;
        f.debug_list()
            .entries(
                (0..raw.frames())
                    .rev()
                    .filter_map(|i| raw.frame(i))
                    .map(Quoted),
            )
            .finish()
    }
}

struct Root<'a>(&'a Error);

impl Debug for Root<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt(self.0.raw.root(), f)
    }
}

/// Writes a value's `Display` text as a quoted, escaped string.
pub(crate) struct Quoted<T>(pub(crate) T);

impl<T: Display> Debug for Quoted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('"')?;
        write!(Escape { inner: f }, "{}", self.0)?;
        f.write_char('"')
    }
}

struct Escape<'a, 'b> {
    inner: &'a mut fmt::Formatter<'b>,
}

impl Write for Escape<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            // As `str`'s `Debug`: a single quote is not escaped inside "...".
            if c == '\'' {
                self.inner.write_char(c)?;
                continue;
            }
            for e in c.escape_debug() {
                self.inner.write_char(e)?;
            }
        }
        Ok(())
    }
}

/// Indents every line of a cause under `Caused by:`, numbered when there is
/// more than one (anyhow's layout).
struct Indented<'a> {
    inner: &'a mut dyn Write,
    number: Option<usize>,
    started: bool,
}

impl Write for Indented<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if !self.started {
            self.started = true;
            match self.number {
                Some(number) => write_number(self.inner, number)?,
                None => self.inner.write_str("    ")?,
            }
        }
        // Most writes are one line: no split needed.
        if !s.as_bytes().contains(&b'\n') {
            return self.inner.write_str(s);
        }
        let mut lines = s.split('\n');
        if let Some(first) = lines.next() {
            self.inner.write_str(first)?;
        }
        let indent = if self.number.is_some() {
            "       "
        } else {
            "    "
        };
        for line in lines {
            self.inner.write_char('\n')?;
            self.inner.write_str(indent)?;
            self.inner.write_str(line)?;
        }
        Ok(())
    }
}

/// A cause's number as `{n: >5}: `, without the formatter's padding path.
fn write_number(out: &mut dyn Write, n: usize) -> fmt::Result {
    match u32::try_from(n) {
        Ok(small) if small < 100_000 => {
            let mut head = *b"     : ";
            digits_before(&mut head, 5, small);
            // Only ASCII, so this never fails.
            out.write_str(core::str::from_utf8(&head).unwrap_or(""))
        }
        _ => write!(out, "{n: >5}: "),
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    #[derive(Debug)]
    struct Io;
    impl Display for Io {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("No such file or directory (os error 2)")
        }
    }
    impl core::error::Error for Io {}

    #[derive(Debug)]
    struct Repeats(Io);
    impl Display for Repeats {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "io error: {}", self.0)
        }
    }
    impl core::error::Error for Repeats {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn test_format_display_outer_only_and_alternate_chain() {
        let error = Error::new(Io)
            .context("reading config")
            .context("starting server");
        assert_eq!(format!("{error}"), "starting server");
        assert_eq!(
            format!("{error:#}"),
            "starting server: reading config: No such file or directory (os error 2)"
        );
    }

    #[test]
    fn test_format_dedup_exact_suffix_and_identical() {
        let error = Error::new(Repeats(Io));
        assert_eq!(
            format!("{error:#}"),
            "io error: No such file or directory (os error 2)"
        );
        let error = Error::msg("same").context("same");
        assert_eq!(format!("{error:#}"), "same");
    }

    #[test]
    fn test_format_no_dedup_on_prefix_match() {
        let error = Error::msg("disk").context("disk full");
        assert_eq!(format!("{error:#}"), "disk full: disk");
        let error = Error::msg("full").context("disk full");
        assert_eq!(format!("{error:#}"), "disk full: full");
    }

    #[test]
    fn test_format_dedup_formatted_root_after_a_string_layer() {
        // The root is formatted into a buffer and compared with the layer:
        // all of it, or what follows any of its `": "`.
        let io = "No such file or directory (os error 2)";
        let error = Error::new(Io).context(format!("a: b: {io}"));
        assert_eq!(format!("{error:#}"), format!("a: b: {io}"));
        let error = Error::new(Io).context(io);
        assert_eq!(format!("{error:#}"), io);
        // A layer that matches the root's start only, or that the root
        // outruns, is not a repeat.
        let error = Error::new(Io).context("No such file");
        assert_eq!(format!("{error:#}"), format!("No such file: {io}"));
        let error = Error::new(Io).context(format!("x: {io} (again)"));
        assert_eq!(format!("{error:#}"), format!("x: {io} (again): {io}"));
        // A root alone is written as it is.
        assert_eq!(format!("{:#}", Error::new(Io)), io);
        // The report skips the same causes.
        let error = Error::new(Io).context(format!("a: {io}"));
        assert!(!format!("{error:?}").contains("Caused by"));
    }

    /// The report up to and including its `Location:` line.
    fn head(report: &str) -> &str {
        let at = report
            .find(
                "

Location: ",
            )
            .map_or(report.len(), |i| {
                i + report[i + 2..]
                    .find('\n')
                    .map_or(report.len() - i, |j| j + 2)
            });
        &report[..at]
    }

    #[test]
    fn test_format_report_layout() {
        let error = Error::new(Io)
            .context("reading config")
            .context("starting server");
        let report = format!("{error:?}");
        let want = format!(
            "starting server

Caused by:
    0: reading config
    1: No such file or directory (os error 2)

Location: {}",
            error.location()
        );
        assert_eq!(head(&report), want);
        // The layers were added at other columns than the origin, so the
        // trail is printed.
        assert!(
            report.contains(
                "
Trace:
    0: "
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "  (origin)
    1: "
            ),
            "{report}"
        );
        assert!(report.ends_with("  starting server"), "{report}");

        let error = Error::new(Io).context("reading config");
        let want = format!(
            "reading config

Caused by:
    No such file or directory (os error 2)

Location: {}",
            error.location()
        );
        assert_eq!(head(&format!("{error:?}")), want);

        let error = Error::msg("alone");
        assert_eq!(
            format!("{error:?}"),
            format!(
                "alone

Location: {}",
                error.location()
            )
        );
    }

    #[test]
    fn test_format_report_trace_only_when_the_error_travelled() {
        fn at_one_call() -> crate::Result<()> {
            let r: core::result::Result<(), Io> = Err(Io);
            crate::Context::context(r, "reading")
        }
        let error = at_one_call().unwrap_err();
        assert!(
            !format!("{error:?}").contains("Trace:"),
            "origin and layer share one location"
        );
    }

    #[test]
    fn test_format_report_skips_repeats_and_renumbers() {
        let error = Error::new(Repeats(Io)).context("loading");
        let want = format!(
            "loading

Caused by:
    io error: No such file or directory (os error 2)

Location: {}",
            error.location()
        );
        assert_eq!(head(&format!("{error:?}")), want);
    }

    /// A chain of `depth` links below this one: "level n" down to 69, then
    /// "deep" on every link after.
    #[derive(Debug)]
    struct Nested {
        level: usize,
        next: Option<Box<Nested>>,
    }

    impl Nested {
        fn chain(depth: usize) -> Nested {
            let mut node = Nested {
                level: depth,
                next: None,
            };
            for level in (0..depth).rev() {
                node = Nested {
                    level,
                    next: Some(Box::new(node)),
                };
            }
            node
        }
    }

    impl Display for Nested {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            if self.level < 70 {
                write!(f, "level {}", self.level)
            } else {
                f.write_str("deep")
            }
        }
    }

    impl core::error::Error for Nested {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            self.next.as_deref().map(|n| n as _)
        }
    }

    #[test]
    fn test_format_report_skips_repeats_past_64_causes() {
        // Links 71 to 99 repeat link 70: causes 70 to 98, past the first
        // word of `Skips`.
        let report = format!("{:?}", Error::new(Nested::chain(99)));
        assert!(
            report.contains("\n   68: level 69\n   69: deep\n\nLocation: "),
            "{report}"
        );
        assert!(!report.contains("   70: "), "{report}");
        assert_eq!(report.matches("deep").count(), 1, "{report}");
    }

    #[test]
    fn test_format_escape_scan_matches_the_byte_test() {
        // Every byte value at every position of every short length, on a
        // plain background and next to a newline, against the byte test.
        let values: Vec<u8> = if cfg!(miri) {
            vec![
                0, 9, 10, 0x1f, 0x20, 0x7e, 0x7f, 0x80, 0xc1, 0xc2, 0xc3, 0xe1, 0xe2, 0xff,
            ]
        } else {
            (0..=255).collect()
        };
        let longest = if cfg!(miri) { 18 } else { 72 };
        let mut bytes = Vec::with_capacity(longest);
        for len in 1..longest {
            for at in 0..len {
                for &b in &values {
                    for fill in *b"a\n" {
                        bytes.clear();
                        bytes.resize(len, fill);
                        bytes[at] = b;
                        let want = bytes.iter().any(|&b| needs_escape(b));
                        assert_eq!(may_need_escape(&bytes), want, "{len} {at} {b:#x} {fill}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_format_location_matches_its_display() {
        let at = Location::caller();
        let mut ours = String::new();
        write_location(&mut ours, at).unwrap();
        assert_eq!(ours, at.to_string());
        let mut shown = String::new();
        let mut tail = [b':'; 22];
        for (line, column) in [(0, 0), (1, 9), (10, 100), (u32::MAX, u32::MAX)] {
            let end = tail.len();
            let start = digits_before(&mut tail, end, column);
            let start = digits_before(&mut tail, start - 1, line);
            shown.clear();
            shown.push_str(core::str::from_utf8(&tail[start - 1..]).unwrap());
            assert_eq!(shown, format!(":{line}:{column}"));
        }
    }

    #[test]
    fn test_format_report_indents_multi_line_causes() {
        let error = Error::msg("line one\nline two").context("a").context("b");
        let report = format!("{error:?}");
        assert!(
            report.contains("    0: a\n    1: line one\n       line two"),
            "{report}"
        );
    }

    #[test]
    fn test_format_long_text_is_written_in_full() {
        let long: String = "x".repeat(3 * KEEP);
        let error = Error::msg(long.clone()).context("outer");
        assert_eq!(format!("{error:#}"), format!("outer: {long}"));
        // Strings the error holds are compared in place at any length.
        let error = Error::msg(long.clone()).context(long.clone());
        assert_eq!(format!("{error:#}"), long);
        // A formatted link longer than the buffer cannot be compared, so it is
        // written out in full, whether it is the last link or not.
        #[derive(Debug)]
        struct Long(String, Option<Box<Long>>);
        impl Display for Long {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl core::error::Error for Long {
            fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
                self.1.as_deref().map(|l| l as _)
            }
        }
        let error = Error::new(Long(long.clone(), None)).context(long.clone());
        assert_eq!(format!("{error:#}"), format!("{long}: {long}"));
        let inner = Long(long.clone(), None);
        let error = Error::new(Long(long.clone(), Some(Box::new(inner))));
        assert_eq!(format!("{error:#}"), format!("{long}: {long}"));
    }

    #[test]
    fn test_format_flags_are_ignored_except_alternate() {
        let error = Error::msg("x").context("ab");
        assert_eq!(format!("{error:>10}"), "ab");
        assert_eq!(format!("{error:>10.1}"), "ab");
    }

    #[test]
    fn test_format_structure() {
        let error = Error::msg("root \"q\"").context("a");
        let text = format!("{error:#?}");
        assert!(
            text.starts_with("Error {\n    message: \"a\",\n    code: None,\n    location: "),
            "{text}"
        );
        assert!(text.contains("layers: [\n        \"a\",\n    ],"), "{text}");
        assert!(
            text.contains("children: 0,\n    suppressed: 0,\n    attachments: 0,"),
            "{text}"
        );
        assert!(text.contains("root: \"root \\\"q\\\"\""), "{text}");
    }

    #[test]
    fn test_tail_keeps_last_bytes() {
        let mut tail = Tail::new();
        for _ in 0..3 {
            tail.write_str(&"a".repeat(KEEP - 3)).ok();
        }
        tail.write_str(": end").ok();
        assert!(tail.whole().is_none());
        assert!(tail.ends_with(b"end"));
        let mut buffers = Buffers::new(Mode::PLAIN);
        buffers.tails[0] = Some(tail);
        assert!(buffers.repeats(Text::Buf(0), Text::Str("end")));
        assert!(!buffers.repeats(Text::Buf(0), Text::Str("nd")));
        assert!(buffers.repeats(Text::Str("x: end"), Text::Str("end")));
        assert!(buffers.repeats(Text::Str("end"), Text::Str("end")));
        assert!(!buffers.repeats(Text::Str("xend"), Text::Str("end")));
    }
}
