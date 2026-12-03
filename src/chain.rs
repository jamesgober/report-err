//! The cause chain of an error, outermost first.

use core::error::Error as StdError;
use core::iter::FusedIterator;

use crate::frame::FrameValue;
use crate::limits;
use crate::raw::RawError;

/// One link of the chain, with its text when it is a string the error holds
/// (a string context layer, or a message root), so formatting can compare
/// and print it without formatting it.
#[derive(Clone, Copy)]
pub(crate) struct Link<'a> {
    pub(crate) error: &'a (dyn StdError + 'static),
    pub(crate) text: Option<&'a str>,
}

/// The links of an error's cause chain, outermost first: every context
/// layer, newest to oldest, then the root error and its own `source()`
/// chain. Made by [`Error::chain`](crate::Error::chain).
///
/// The context layers are read from the error's own store. The walk is
/// bounded to 128 links, so a `source()` that returns itself or never ends
/// cannot loop; `len()` is exact.
///
/// ```
/// use report_err::Context;
///
/// let error = std::fs::read("no/such/file").context("loading").unwrap_err();
/// let mut chain = error.chain();
/// assert_eq!(chain.len(), 2);
/// assert_eq!(chain.next().map(|l| l.to_string()).as_deref(), Some("loading"));
/// ```
#[derive(Clone)]
#[must_use = "iterators do nothing unless consumed"]
pub struct Chain<'a> {
    raw: &'a RawError,
    /// Context layers not yet yielded; the next one is `frames - 1`.
    frames: usize,
    /// The next link after the context layers.
    next: Option<&'a (dyn StdError + 'static)>,
    /// Links yielded so far.
    yielded: usize,
    /// Whether the next link after the layers is the root.
    at_root: bool,
    truncated: bool,
    /// Links already taken from the back.
    back: usize,
    /// `max_chain`, read once.
    budget: usize,
}

impl<'a> Chain<'a> {
    pub(crate) fn new(raw: &'a RawError) -> Chain<'a> {
        let root: &'a (dyn StdError + 'static) = raw.root();
        Chain {
            raw,
            frames: raw.frames(),
            next: Some(root),
            at_root: true,
            yielded: 0,
            truncated: false,
            back: 0,
            budget: limits::max_chain(),
        }
    }

    /// Whether the walk stopped at the link budget with links left.
    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }

    fn remaining(&self) -> usize {
        let budget = self.budget.saturating_sub(self.yielded);
        let mut count = self.frames.min(budget);
        let mut cur = self.next;
        while let Some(link) = cur {
            if count >= budget {
                break;
            }
            count += 1;
            cur = link.source();
        }
        count
    }
}

impl<'a> Chain<'a> {
    /// Whether no link is left (the walk from the front only).
    pub(crate) fn at_end(&self) -> bool {
        self.frames == 0 && self.next.is_none()
    }

    /// The next link, with its text when the error holds it as a string.
    pub(crate) fn next_link(&mut self) -> Option<Link<'a>> {
        self.step::<true>()
    }

    /// One step of the walk. With `TEXT` false the link's text is not looked
    /// up, so `Iterator::next`, which drops it, does not pay for it whatever
    /// the optimiser inlines (D-070).
    #[inline(always)]
    fn step<const TEXT: bool>(&mut self) -> Option<Link<'a>> {
        if self.back > 0 && self.remaining() <= self.back {
            return None;
        }
        if self.yielded >= self.budget {
            if self.frames > 0 || self.next.is_some() {
                self.truncated = true;
            }
            self.frames = 0;
            self.next = None;
            return None;
        }
        if self.frames > 0 {
            self.frames -= 1;
            let frame = self.raw.frame(self.frames)?;
            self.yielded += 1;
            if !TEXT {
                return Some(Link {
                    error: frame,
                    text: None,
                });
            }
            let text = match &frame.value {
                FrameValue::Static(text) => Some(*text),
                FrameValue::Text(text) => Some(text.as_str()),
                FrameValue::Value(_) => None,
            };
            return Some(Link { error: frame, text });
        }
        let link = self.next.take()?;
        self.yielded += 1;
        self.next = link.source();
        let text = if core::mem::take(&mut self.at_root) && TEXT {
            let raw = self.raw;
            raw.payload_ref::<&'static str>().copied().or_else(|| {
                raw.payload_ref::<alloc::string::String>()
                    .map(alloc::string::String::as_str)
            })
        } else {
            None
        };
        Some(Link { error: link, text })
    }
}

impl<'a> Iterator for Chain<'a> {
    type Item = &'a (dyn StdError + 'static);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.step::<false>().map(|link| link.error)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.remaining().saturating_sub(self.back);
        (n, Some(n))
    }
}

/// `rev()` walks from the front to the link it returns, so each step costs
/// the links before it; a chain is at most `max_chain` links. No allocation.
impl DoubleEndedIterator for Chain<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let left = self.remaining().saturating_sub(self.back);
        let last = left.checked_sub(1)?;
        let mut walk = self.clone();
        walk.back = 0;
        let link = walk.nth(last)?;
        self.back += 1;
        Some(link)
    }
}

impl ExactSizeIterator for Chain<'_> {}
impl FusedIterator for Chain<'_> {}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec::Vec;
    use core::fmt;

    use crate::Error;

    #[derive(Debug)]
    struct Looping;
    impl fmt::Display for Looping {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("looping")
        }
    }
    impl core::error::Error for Looping {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            Some(self)
        }
    }

    /// A chain of `depth` links, generated without storage: each link is a
    /// distinct static.
    #[derive(Debug)]
    struct Deep(usize);
    static DEEP: [Deep; 200] = {
        let mut out = [const { Deep(0) }; 200];
        let mut i = 0;
        while i < 200 {
            out[i] = Deep(i);
            i += 1;
        }
        out
    };
    impl fmt::Display for Deep {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "deep {}", self.0)
        }
    }
    impl core::error::Error for Deep {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            DEEP.get(self.0 + 1)
                .map(|d| d as &(dyn core::error::Error + 'static))
        }
    }

    #[test]
    fn test_chain_self_source_stops_at_the_budget() {
        let error = Error::new(Looping).context("ctx");
        let mut chain = error.chain();
        let texts: Vec<_> = chain.by_ref().map(|l| l.to_string()).collect();
        assert_eq!(texts.len(), crate::limits::max_chain());
        assert_eq!(texts[0], "ctx");
        assert!(texts[1..].iter().all(|t| t == "looping"));
        assert!(chain.truncated());
        assert_eq!(error.chain().len(), texts.len());
        assert_eq!(error.root_cause().to_string(), "looping");
    }

    #[test]
    fn test_chain_longer_than_budget_is_bounded() {
        let error = Error::new(Deep(0));
        let mut chain = error.chain();
        assert_eq!(chain.len(), crate::limits::max_chain());
        assert_eq!(chain.by_ref().count(), crate::limits::max_chain());
        assert!(chain.truncated());
        assert!(chain.next().is_none());
    }

    #[test]
    fn test_chain_no_layers_is_root_then_sources() {
        let error = Error::new(Deep(198));
        let texts: Vec<_> = error.chain().map(|l| l.to_string()).collect();
        assert_eq!(texts, ["deep 198", "deep 199"]);
        assert_eq!(error.root_cause().to_string(), "deep 199");
    }

    #[derive(Debug)]
    struct Outer(Inner);
    #[derive(Debug)]
    struct Inner;
    impl fmt::Display for Outer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("outer")
        }
    }
    impl fmt::Display for Inner {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("inner")
        }
    }
    impl core::error::Error for Inner {}
    impl core::error::Error for Outer {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn test_chain_source_at_same_address_is_not_a_repeat() {
        let error = Error::new(Outer(Inner));
        let mut chain = error.chain();
        let texts: Vec<_> = chain.by_ref().map(|l| l.to_string()).collect();
        assert_eq!(texts, ["outer", "inner"]);
        assert!(!chain.truncated());
    }

    #[test]
    fn test_chain_clone_and_exact_size() {
        let error = Error::msg("root").context("a").context("b");
        let chain = error.chain();
        let copy = chain.clone();
        assert_eq!(chain.len(), 3);
        assert_eq!(copy.count(), 3);
    }
}
