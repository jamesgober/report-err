//! Context values and roots whose `Drop` panics or makes new errors, through
//! the public API, with the smallest frame budget. `configure` sets process
//! state once, so this binary uses one budget.

use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};

use report_err::{configure, Error, Limits};

fn small_budget() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut limits = Limits::DEFAULT;
        limits.max_frames = 4;
        configure(limits).unwrap();
    });
}

/// How many times each value was dropped.
type Drops = Arc<[AtomicUsize; 16]>;

fn drops() -> Drops {
    Arc::new([const { AtomicUsize::new(0) }; 16])
}

macro_rules! tracked {
    ($name:ident) => {
        #[derive(Debug)]
        struct $name {
            id: usize,
            drops: Drops,
            panics: bool,
            nests: bool,
            // On the heap, so Miri tracks each value's memory.
            heap: Box<usize>,
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "value {}", self.heap)
            }
        }
        impl Drop for $name {
            fn drop(&mut self) {
                assert_eq!(*self.heap, self.id);
                self.drops[self.id].fetch_add(1, Ordering::SeqCst);
                if self.nests {
                    let inner = (0..7).fold(report_err::err!("inner"), |e, i| e.context(i));
                    assert_eq!(inner.chain().count(), 5);
                }
                if self.panics {
                    panic!("drop of {}", self.id);
                }
            }
        }
    };
}
tracked!(Layer);
tracked!(Wanted);
tracked!(Root);
impl std::error::Error for Root {}

#[derive(Clone, Copy, Debug)]
enum Finish {
    Drop,
    TakeRoot,
    Miss,
}

/// `layers` layers over a root; the value `bad` (0 is the root) panics in
/// `Drop`, the value `wanted` has its own type.
fn run(layers: usize, bad: usize, wanted: usize, finish: Finish, nests: bool) {
    let drops = drops();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let panics = |id| id == bad;
        let mut error = Error::new(Root {
            id: 0,
            drops: drops.clone(),
            panics: panics(0),
            nests,
            heap: Box::new(0),
        });
        for id in 1..=layers {
            error = if id == wanted {
                error.context(Wanted {
                    id,
                    drops: drops.clone(),
                    panics: panics(id),
                    nests,
                    heap: Box::new(id),
                })
            } else {
                error.context(Layer {
                    id,
                    drops: drops.clone(),
                    panics: panics(id),
                    nests,
                    heap: Box::new(id),
                })
            };
        }
        match finish {
            Finish::Drop => drop(error),
            Finish::TakeRoot => assert_eq!(error.downcast::<Root>().ok().map(|r| *r.heap), Some(0)),
            Finish::Miss => drop(error.downcast::<u8>()),
        }
    }));
    let what = format!("layers {layers}, bad {bad}, wanted {wanted}, {finish:?}, nests {nests}");
    assert!(result.is_err(), "{what}");
    // A panic while layers are added ends the run early, so a later value may
    // never be made; a value that was made is dropped once.
    let counts: Vec<usize> = drops.iter().map(|d| d.load(Ordering::SeqCst)).collect();
    let made = counts.iter().rposition(|c| *c > 0).unwrap_or(0);
    assert!(
        counts[..=made].iter().all(|c| *c == 1),
        "{what}: {counts:?}"
    );
    assert!(made >= bad, "{what}: {counts:?}");
}

#[test]
fn test_every_value_is_dropped_once_at_a_small_budget() {
    small_budget();
    for layers in 0..=if cfg!(miri) { 6 } else { 12 } {
        for bad in 0..=layers {
            for finish in [Finish::Drop, Finish::TakeRoot, Finish::Miss] {
                run(layers, bad, 0, finish, false);
            }
        }
    }
}

#[test]
fn test_drop_that_makes_and_drops_errors() {
    small_budget();
    for layers in [1, 4, 6] {
        for bad in 0..=layers {
            run(layers, bad, 0, Finish::Drop, true);
            run(layers, bad, 0, Finish::TakeRoot, true);
        }
    }
}
