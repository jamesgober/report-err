//! Allocation counts with a creation hook installed (D-092). Its own binary:
//! the hook is process-wide and would change every count in `alloc.rs`.
//!
//! Not run under Miri, for the reason given in `alloc.rs`.
#![cfg(not(miri))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use define_err::{Annotate, CreationHook, CreationInfo};
use report_err::err;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards every call to the system allocator unchanged; the counter
// is a thread-local cell with a constant initialiser, which never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Adds `FIELDS` short fields to every new error, as a request-scope hook
/// would (request id, node, shard, ...).
struct Scope;

static FIELDS: &[(&str, u32)] = &[("request", 4021), ("node", 7), ("shard", 12)];

impl CreationHook for Scope {
    fn on_create(&self, _info: &CreationInfo<'_>, out: &mut dyn Annotate) {
        for &(key, value) in FIELDS {
            out.field(key, &value);
        }
    }
}

static SCOPE: Scope = Scope;

fn allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let backtrace = std::backtrace::Backtrace::capture();
    assert_ne!(
        backtrace.status(),
        std::backtrace::BacktraceStatus::Captured,
        "unset RUST_BACKTRACE (or set RUST_LIB_BACKTRACE=0) to run the allocation tests"
    );
    drop(backtrace);
    let before = ALLOCS.with(Cell::get);
    let r = f();
    (r, ALLOCS.with(Cell::get) - before)
}

#[test]
fn test_hook_fields_cost_the_same_for_one_or_several() {
    // Before the hook: one allocation, the node.
    let (plain, n) = allocs(|| err!("no reply"));
    assert_eq!(n, 1);
    drop(plain);

    define_err::set_creation_hook(&SCOPE).unwrap();
    // The node and the extension block, which keeps the first four short
    // fields in place (D-102): two, where the extras and two field buffers
    // made five and one string per field made seven.
    let (error, n) = allocs(|| err!("no reply"));
    assert_eq!(n, 2);
    let report = format!("{error:?}");
    for (key, value) in FIELDS {
        assert!(report.contains(&format!("{key} = {value}")), "{report}");
    }
    let record = error.record();
    let fields: Vec<String> = record
        .fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    assert_eq!(fields, ["request=4021", "node=7", "shard=12"]);
}
