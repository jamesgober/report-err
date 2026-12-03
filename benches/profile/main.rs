//! One operation run `n` times, for instruction counts under callgrind
//! (`.github/workflows/profile.yml`). Timings on shared runners move by more
//! than the differences the tuning pass looks for; instruction counts do not.
//!
//! Usage: `profile <report-err|anyhow> <operation> <n>`. The count per
//! operation is the run with `n` less the run with 0, over `n`.

use std::fmt::{self, Write};
use std::hint::black_box;
use std::io;

/// A writer that keeps nothing.
struct Sink(usize);

impl Write for Sink {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

fn io_error() -> io::Error {
    io::Error::from(io::ErrorKind::NotFound)
}

const LAYER: &str = "while doing a thing";

const OPERATIONS: &[&str] = &[
    "question-mark",
    "literal",
    "formatted",
    "context",
    "layers-3",
    "display",
    "alternate",
    "report",
    "report-1",
    "chain-1",
];

macro_rules! library {
    ($name:ident, $krate:ident, $adhoc:ident) => {
        mod $name {
            use super::*;
            use ::$krate::{Context, Result};

            #[inline(never)]
            fn question_mark() -> Result<()> {
                Err(io_error())?;
                Ok(())
            }

            #[inline(never)]
            fn layers(n: usize) -> ::$krate::Error {
                let mut error = ::$krate::Error::new(io_error());
                for _ in 0..n {
                    error = error.context(LAYER);
                }
                error
            }

            pub fn run(operation: &str, n: u64) -> bool {
                let three = layers(3);
                let one = Err::<(), _>(io_error()).context(LAYER).unwrap_err();
                let mut sink = Sink(0);
                for i in 0..n {
                    match operation {
                        "question-mark" => drop(black_box(question_mark())),
                        "literal" => drop(black_box(::$krate::$adhoc!("no input files"))),
                        "formatted" => {
                            let x = black_box(i as u32);
                            drop(black_box(::$krate::$adhoc!("value {x} is out of range")))
                        }
                        "context" => drop(black_box(
                            Err::<(), _>(io_error()).context("reading the config"),
                        )),
                        "layers-3" => drop(black_box(layers(black_box(3)))),
                        "display" => {
                            let _ = write!(sink, "{}", black_box(&three));
                        }
                        "alternate" => {
                            let _ = write!(sink, "{:#}", black_box(&three));
                        }
                        "report" => {
                            let _ = write!(sink, "{:?}", black_box(&three));
                        }
                        "report-1" => {
                            let _ = write!(sink, "{:?}", black_box(&one));
                        }
                        "chain-1" => drop(black_box(black_box(&one).chain().count())),
                        _ => return false,
                    }
                }
                black_box(sink.0);
                true
            }
        }
    };
}

library!(ours, report_err, err);
library!(theirs, anyhow, anyhow);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(lib), Some(operation), Some(n)) = (args.get(1), args.get(2), args.get(3)) else {
        eprintln!("usage: profile <report-err|anyhow> <operation> <n>; operations: {OPERATIONS:?}");
        std::process::exit(2);
    };
    let n: u64 = n.parse().unwrap_or(0);
    let known = match lib.as_str() {
        "report-err" => ours::run(operation, n),
        "anyhow" => theirs::run(operation, n),
        _ => false,
    };
    if !known {
        eprintln!("unknown library or operation: {lib} {operation}");
        std::process::exit(2);
    }
}
