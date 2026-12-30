# report-err - 1.0 readiness

> Where the crate stands against the definition of done (`PLAN.md` section 16), and everything accepted, deferred, or missed in the 0.x series that is still open. Nothing listed here becomes final silently. Last updated 2026-12-03, at 0.9.4.

## Decisions for James

| # | Decision | Recommendation |
|---|---|---|
| J-1 | The two real migrations (ROADMAP 0.10): the compiler on a branch you review, and a database admin tool using codes, `ExitReport`, and `report()`. Both are changes in other repositories. | Go. Both were rehearsed on 2026-11-08 against 0.7 (the compiler: 2,803 tests passed and the same 4 native-linking tests failed as with anyhow; the admin tool: exit codes 64, 65, 70, 73 as designed). Run them on 0.9 with define-err 0.10, together with the crates that move to define-err 0.10 at the same time. |
| J-2 | The pre-1.0 review of the API (ROADMAP 0.11). | Review `docs/API.md` as it stands at the last 0.x release candidate. The 0.8 simplicity audit (`dev/SIMPLICITY-AUDIT.md`) left nothing open; the pairs it kept are the anyhow surface or do different things, each with its reason there. |
| J-3 | The go for 1.0.0. | Only after define-err 1.0 (report-err re-exports its types, so it cannot be stable first), and after every line below is done or carries a reason you accept. |
| J-4 | The support window in `docs/STABILITY-1.0.md`. It is a public commitment. | The same as define-err's: security and soundness fixes for 1.x for 12 months after 2.0.0, on the 1.x minimum Rust version. |
| J-5 | Yank 0.8.0. It has the `DerefMut` soundness bug fixed in 0.8.1 (`docs/SECURITY.md` already marks it unsupported). | Yank it. 0.8.1 is a drop-in replacement. |
| J-6 | `REPS.md` is a byte-identical copy of the portfolio standard, and two of its lines do not follow the wording rule for public files. | Change it in the portfolio's copy, then copy it here again. |

## Definition of done, line by line

| Line (`PLAN.md` 16) | State |
|---|---|
| 1. P0 to P2 items implemented, documented, tested on Linux, macOS, Windows, stable and 1.81 | Done at 0.5; re-checked in the 0.8 simplicity pass. |
| 2. Every FR and NFR has a named test | Open: the tests exist, but no requirement-to-test map is written. It goes in `docs/STABILITY-1.0.md`. |
| 3. E-1 to E-107 pass | Done for the tests; E-50 to E-56, E-66 to E-107 carry their ids in the tests, E-1 to E-49 and E-57 to E-65 are tested by name only. The map in line 2 lists them. |
| 4. T1 to T16 attack tests, costs stated | Done at 0.7; T6 and T12 extended in 0.8.1 (control characters in `{:?}` and `render`, public text never from a probe). |
| 5. Fuzz, 24 hours per target, no open finding | Done at 0.7. Since then the fuzz invariant checks that `{:?}` holds no control character (0.8.1), with short runs per change; a fresh 24-hour run belongs to the 0.11 polish pass. |
| 6. Counting-allocator proofs; 8-hour soak without growth | Done at 0.7 (D-061); re-run with the 0.11 polish pass. |
| 7. `docs/PERFORMANCE.md`; each target met or a reviewed reason | Partly: the misses below are open for the tuning pass. |
| 8. Zero third-party runtime dependencies; deny and audit clean | Done; checked by CI on every push. |
| 9. `unsafe` only in `src/raw.rs`, invariants tested, Miri and ASan clean | Done: I-1 to I-15 (I-15 added in 0.8.1 for the boxed root's `DerefMut`); Miri under both models and ASan run on every push. A line-by-line pass over `src/raw.rs` is on the 0.11 list. |
| 10. `Result<(), Error>` is one word | Done; asserted at compile time. |
| 11. `no_std` + `alloc` on `thumbv7em-none-eabihf` | Done; built in CI on stable and 1.81. |
| 12. The compiler migrated and green; anyhow parity suite green | Parity suite green. The migration waits on J-1. |
| 13. CI green on every platform and mode | Done for every release so far. The benchmark gate builds base and head from one path since 2026-11-12 (D-086). |
| 14. Documents complete, no banned words or private paths | Done at 0.9.0, except J-6. `docs/STABILITY-1.0.md` is not written yet. |
| 15. Simplicity at the 1.0 audit | Passed at 0.8 (`dev/SIMPLICITY-AUDIT.md`); repeated at the 1.0 audit after J-2. |
| 16. Release routine for 1.0.0 | After J-3. |

## Open items from the 0.x series

| Item | Source | State |
|---|---|---|
| `Help:` line under `Code:` when the catalog entry is known | ROADMAP 0.10, D-088 | Done in 0.9.1. |
| The `Code:` line names the severity (`warning`), not its number | ROADMAP 0.10, D-088 | Done in 0.9.1. |
| Exit 74 (I/O) at normal severity: only `DataLoss` maps to 74 | ROADMAP 0.10, D-087 | Closed: define-err keeps exit codes a function of the category; the caller picks the code with `with_exit_code`. |
| `category()` reading an `io::Error` below a coded wrapper, not only an `io::Error` root | ROADMAP 0.10, D-089 | Closed: only an `io::Error` root gives a category; a wrapper's code decides, and a test pins it. |
| Facts computed once per record (five chain walks more than needed) | ROADMAP 0.10, D-079, D-091 | Done in 0.9.2: one `summary()` per report and per `Code:` line. |
| A creation hook turns 1 allocation into 5 | ROADMAP 0.10, D-092, D-102 | Done: a hook that adds up to four short fields costs 2 allocations (the node and the extension block, which keeps them in place); more fields, or longer values, add the two field buffers. |
| A code or severity read from a probed error, about 10 to 15 ns slower | D-082 | Kept: define-err's `Display` check is what refuses forged probes on Rust 1.81 to 1.89. A set code is unchanged. |
| B12 `{:#}` 1.33 to 1.55 times anyhow (target at least 20% faster) | `docs/PERFORMANCE.md`, D-022, D-094, D-096, D-097, D-103 | Accepted exception (D-103): the target is now within 2 times anyhow. At 0.9.3: 1.34, 1.50, 1.91 times anyhow (Linux x86_64, Windows, aarch64); 1,003 instructions against anyhow's 670. The whole gap is the repeat check, which keeps a wrapper that prints its source from showing the same text twice; the output is kept over tens of nanoseconds per line. Look at it again at 1.0. |
| B13 `{:?}` 1.30 times anyhow (allowance 20%) | `docs/PERFORMANCE.md`, D-096, D-104 | Met at 0.9.3: 0.97, 1.15, 1.13 times anyhow. The one-layer report is 3.3 to 3.5 times anyhow's time (1,722 instructions against 540): accepted (D-104), since the difference is the `Location:` line, the repeat check, and the control-character scan, each output or a defence anyhow does not have. |
| B3 to B6 on aarch64, 8% to 26% slower than anyhow | `docs/PERFORMANCE.md`, D-099 | Met at 0.9.4: 1.00, 0.96, 0.94, 0.93 times anyhow on aarch64 and 0.96, 0.99, 0.96, 0.95 on Windows; already met on Linux x86_64. Fewer instructions than anyhow on both Linux architectures. |
| B18 under contention, 9% to 13% slower on two platforms | `docs/PERFORMANCE.md`, D-099 | Met at 0.9.4, in both benchmark runs of pull requests 21 and 25: Linux x86_64 0.66 to 0.77 times anyhow (system and mimalloc), Windows 0.91 to 0.96, Linux aarch64 0.88 to 1.03 with the system allocator and 0.83 to 0.84 with mimalloc. The creation work of D-099 removed the per-error calls that showed under contention. |
| One-layer `source()` walk and `chain()`, 2 to 3 ns slower than anyhow | `docs/PERFORMANCE.md` | Open; faster from three layers on. |
| A boxed root answers `downcast_ref` only as `Box<dyn Error>` | D-026 | Open; revisit once the API is otherwise frozen (J-2). |
| A slow reporter slows the thread that reports | D-093 | Kept: `report()` calls the reporter on the calling thread, with no queue or lock. Backpressure (a queue, a drop policy, spooling) belongs to the reporter. |
| No repeat check in the chain, only the 128-link budget | D-020 | Kept unless a deterministic early stop is found. |
| What Miri does not run (doc tests, the allocation-count binary, file-reading tests, two multi-megabyte render tests) | D-024, D-073 | Each covered natively and under ASan; listed in `docs/UNSAFE.md`. |
| Without `std`, a creation hook that creates an error recurses | `docs/API.md` (the creation hook) | Documented; a process-wide reentrancy flag would skip the hook for other threads. Kept. |
| A define-err value given to `.context(..)` keeps no code | `docs/API.md` | Documented: `ok_or` keeps it. |
| define-err 1.0 and the semver trick | D-076, D-078 | report-err follows: one define-err per build, enforced by define-err's `links` and report-err's CI check. |

## Under load

From the `Benchmarks` run of 2026-12-03 on pull request 16 (0.9.2): GitHub's hosted runners with 4 logical CPUs each, rustc 1.100.1. Each cell is the time one operation takes while every thread does the same: wall time over the operations each thread ran, so flat across a row means the work scales. anyhow's time, where it has the same operation, is in brackets. `benches/benches/load.rs` has the code (D-093).

System allocator:

| Operation | Threads | Linux x86_64 | Windows x86_64 | Linux aarch64 |
|---|---|---|---|---|
| create | 1 / 2 / 4 | 16.0 / 16.0 / 29.5 ns (anyhow 24.7 / 24.9 / 35.1) | 37.6 / 43.1 / 72.8 ns (anyhow 39.6 / 41.4 / 72.5) | 19.7 / 19.6 / 19.7 ns (anyhow 19.7 / 19.6 / 19.7) |
| wrap in 3 contexts | 1 / 2 / 4 | 60.4 / 60.9 / 90.7 ns (anyhow 83.6 / 84.0 / 111.4) | 95.0 / 106.5 / 174.9 ns (anyhow 148.9 / 162.5 / 270.5) | 52.5 / 52.5 / 52.7 ns (anyhow 71.0 / 71.0 / 71.2) |
| report, reporter installed | 1 / 2 / 4 | 290 / 292 / 525 ns | 428 / 441 / 757 ns | 306 / 307 / 308 ns |
| flood of one code, delivered | 4 | 538 ns | 754 ns | 308 ns |
| flood of one code, filtered out by severity | 4 | 127 ns | 153 ns | 73 ns |
| reporter taking 1 us per event | 1 / 2 / 4 | 1.38 / 1.38 / 1.59 us | 1.44 / 1.46 / 1.71 us | 1.37 / 1.37 / 1.41 us |

mimalloc (Linux only):

| Operation | Threads | Linux x86_64 | Linux aarch64 |
|---|---|---|---|
| create | 1 / 2 / 4 | 18.8 / 17.0 / 31.7 ns (anyhow 24.7 / 24.2 / 31.2) | 17.8 / 17.9 / 18.1 ns (anyhow 15.5 / 15.6 / 15.8) |
| wrap in 3 contexts | 1 / 2 / 4 | 63.9 / 64.5 / 109.0 ns (anyhow 85.5 / 86.7 / 138.9) | 55.9 / 56.1 / 56.3 ns (anyhow 69.6 / 70.1 / 70.3) |
| report, reporter installed | 1 / 2 / 4 | 329 / 330 / 578 ns | 281 / 287 / 292 ns |
| flood of one code, delivered | 4 | 577 ns | 293 ns |
| flood of one code, filtered out by severity | 4 | 146 ns | 76 ns |
| reporter taking 1 us per event | 1 / 2 / 4 | 1.39 / 1.40 / 1.64 us | 1.35 / 1.35 / 1.36 us |

What the numbers say:

- **No shared state on the hot paths.** On aarch64, whose 4 CPUs are 4 cores, every row is flat from 1 thread to 4, within 3%. On the two x86_64 runners the 4 logical CPUs share cores, and every row grows at 4 threads, anyhow's by the same factor, so the growth is the hardware, not report-err.
- **Filtering is cheap.** A flood the reporter's minimum severity drops costs a quarter of one it receives: the record is never built (D-080, D-091).
- **A slow reporter costs its own time and nothing more.** 1 us of reporter work shows up as about 1.1 us over a fast reporter, on every thread count.
- **Create on aarch64 with mimalloc** is 15% slower than anyhow (17.8 against 15.5 ns), with the system allocator level. On the 0.11 tuning list with the other aarch64 rows.

