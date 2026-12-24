# Working on Mac Monitor

A macOS menu bar app in Rust, using AppKit through `objc2`. No web view, no Swift in the app.

| File | Job |
| --- | --- |
| `src/sys.rs` | whole-machine metrics |
| `src/procs.rs` | per-process usage, and the only code that ends processes |
| `src/scan.rs` | folder sizes |
| `src/events.rs` | asks macOS which folders changed, for fast rescans |
| `src/state.rs` | what the panel shows; no AppKit |
| `src/panel.rs`, `src/draw.rs` | drawing and clicks |
| `src/app.rs` | menu bar item, sampling thread, debug commands |

## Checks

    cargo test
    cargo run -- --selftest                  # clicks through the real panel, ends a dummy process it started
    cargo run -- --snapshot <dir>            # renders every screen with sample data
    cargo run --profile measure -- --bench   # timings

The self-test needs a desktop session, and fails if another app takes focus while it runs.

## Rules that must hold

- Every signal goes through `verify` in `src/procs.rs`: same start time, same user, not part of macOS.
- Ending a process takes a second click, and Cancel sits where the ✕ was.
- No root helper, no network access, no shell.
- The scan never deletes or opens files, and never enters other apps' private data.
- With the panel closed, sample only CPU and memory.
- Screenshots use sample data, never someone's real processes.
