//! Under load: creating, wrapping and reporting errors on 1 thread up to
//! every core, with a reporter installed, a flood of one code, and a slow
//! reporter. Its own process, since a reporter is installed once per
//! process and would change `extra`'s B15 rows.
//!
//! Each row is the time one operation takes while every thread does the
//! same: wall time over the operations each thread ran. Flat across thread
//! counts means the work scales; anything shared would show as growth.
//!
//! These rows are not in the base-against-head gate: thread scheduling on a
//! shared runner moves them more than the gate's 5%.

use std::cell::Cell;
use std::hint::black_box;
use std::io;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use define_err::{Event, Reporter, Severity};
use report_err::{Context, Error};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

define_err::define_errors! {
    namespace = "DB";
    pub enum DbError {
        #[code(1, name = TIMEOUT, help = "Raise the timeout.")]
        #[category(Unavailable)]
        Timeout => "query timed out",
    }
}

/// What the reporter does with an event: count it (fast), or spin for
/// about a microsecond first (slow). Read-only while a row runs.
static SINK: AtomicU8 = AtomicU8::new(FAST);
const FAST: u8 = 0;
const SLOW: u8 = 1;

thread_local! {
    static SEEN: Cell<u64> = const { Cell::new(0) };
}

/// Counts events per thread, so the sink itself shares nothing.
struct Counting;

impl Reporter for Counting {
    fn receive(&self, event: &Event<'_>) {
        black_box(event.code());
        if SINK.load(Ordering::Relaxed) == SLOW {
            spin(Duration::from_micros(1));
        }
        SEEN.with(|seen| seen.set(seen.get() + 1));
    }
}

static REPORTER: Counting = Counting;

fn spin(for_at_least: Duration) {
    let start = Instant::now();
    while start.elapsed() < for_at_least {
        std::hint::spin_loop();
    }
}

/// 1, 2, 4, ... and every core.
fn thread_counts() -> Vec<usize> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut counts: Vec<usize> = (0..).map(|i| 1 << i).take_while(|&n| n < cores).collect();
    counts.push(cores);
    counts
}

/// Runs `op` `per_thread` times on each of `threads` threads; the time from
/// the first start to the last finish.
fn contended<F: Fn() + Sync>(threads: usize, per_thread: u64, op: F) -> Duration {
    let start = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                for _ in 0..per_thread {
                    op();
                }
            });
        }
    });
    start.elapsed()
}

/// The group's name says which allocator ran it, as B18's does.
const GROUP: &str = if cfg!(feature = "mimalloc") {
    "load (mimalloc)"
} else {
    "load (system)"
};

fn not_found() -> io::Error {
    io::Error::from(io::ErrorKind::NotFound)
}

fn create_and_wrap(c: &mut Criterion) {
    let mut g = c.benchmark_group(GROUP);
    g.sample_size(20);
    for t in thread_counts() {
        g.bench_with_input(BenchmarkId::new("create/report-err", t), &t, |b, &t| {
            b.iter_custom(|n| contended(t, n, || drop(black_box(Error::new(not_found())))))
        });
        g.bench_with_input(BenchmarkId::new("create/anyhow", t), &t, |b, &t| {
            b.iter_custom(|n| contended(t, n, || drop(black_box(anyhow::Error::new(not_found())))))
        });
        g.bench_with_input(BenchmarkId::new("wrap 3/report-err", t), &t, |b, &t| {
            b.iter_custom(|n| {
                contended(t, n, || {
                    let e = Error::new(not_found())
                        .context("a")
                        .context("b")
                        .context("c");
                    drop(black_box(e))
                })
            })
        });
        g.bench_with_input(BenchmarkId::new("wrap 3/anyhow", t), &t, |b, &t| {
            b.iter_custom(|n| {
                contended(t, n, || {
                    let e = anyhow::Error::new(not_found())
                        .context("a")
                        .context("b")
                        .context("c");
                    drop(black_box(e))
                })
            })
        });
    }
    g.finish();
}

/// A coded error with one context layer, reported: what a service does
/// for each failed request.
fn report_one() {
    let e = Err::<(), _>(DbError::Timeout)
        .context("loading the user")
        .unwrap_err();
    black_box(e.report());
}

fn report(c: &mut Criterion) {
    define_err::set_reporter(&REPORTER).expect("the only reporter in this process");
    let cores = *thread_counts().last().unwrap_or(&1);
    let mut g = c.benchmark_group(GROUP);
    g.sample_size(20);
    SINK.store(FAST, Ordering::Relaxed);
    for t in thread_counts() {
        g.bench_with_input(BenchmarkId::new("report/report-err", t), &t, |b, &t| {
            b.iter_custom(|n| contended(t, n, report_one))
        });
    }
    // A flood: every core reporting the same code as fast as it can, and
    // the same flood below the reporter's minimum severity, which must cost
    // only the check (nothing is built for an event nobody takes).
    g.bench_function(
        BenchmarkId::new("flood, delivered/report-err", cores),
        |b| b.iter_custom(|n| contended(cores, n, report_one)),
    );
    define_err::set_min_severity(Some(Severity::FATAL));
    g.bench_function(
        BenchmarkId::new("flood, filtered out/report-err", cores),
        |b| b.iter_custom(|n| contended(cores, n, report_one)),
    );
    define_err::set_min_severity(None);
    // A reporter that takes a microsecond: `report()` waits for it on the
    // calling thread only, so the time stays the sink's at any thread count.
    SINK.store(SLOW, Ordering::Relaxed);
    for t in thread_counts() {
        g.bench_with_input(BenchmarkId::new("slow sink/report-err", t), &t, |b, &t| {
            b.iter_custom(|n| contended(t, n, report_one))
        });
    }
    SINK.store(FAST, Ordering::Relaxed);
    g.finish();
    // The reporter saw every delivered event on the calling threads; the
    // main thread ran none of them.
    assert_eq!(SEEN.with(Cell::get), 0);
}

criterion_group!(benches, create_and_wrap, report);
criterion_main!(benches);
