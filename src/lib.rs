//! Fast enforcement of keyword arguments at call sites (no mypy/ty plugin required).

// `cargo llvm-cov` builds with `--cfg coverage`; under it we opt into the
// unstable `coverage(off)` attribute so a handful of genuinely unreachable
// arms can be excluded from the 100%-coverage gate. Gating on `coverage`
// (not `coverage_nightly`) keeps local (stable + `RUSTC_BOOTSTRAP=1`) and CI
// (nightly) coverage identical.
#![cfg_attr(coverage, feature(coverage_attribute))]

// The whole-project scan resolves call sites in parallel, allocating heavily
// (every dotted-name lookup builds owned `String`s). The system allocator
// serializes those allocations on a global lock, which both slows each worker
// and caps multi-core scaling; `mimalloc` removes that bottleneck (measured
// ~2x on a real CPython checkout). Declared in the library so every binary
// that links it — the CLI, the benchmarks, the test harness — shares the
// allocator.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod ast_util;
mod cache;
mod check;
mod config;
mod diagnostic;
mod error;
mod fix;
mod index;
mod limits;
mod noqa;
mod resolve;
mod signature;
mod source;
// The inference adapter depends on filesystem/Python environments and ty's
// signature displays. Its decoders and engine behavior are exercised by unit
// and integration tests. Preserve the existing coverage boundary: the 100%
// gate covers native analysis, indexing and rewriting; inference orchestration
// is also excluded at its call sites in `check`.
#[cfg_attr(coverage, coverage(off))]
mod ty_resolver;

pub use check::{check_paths, fix_paths, fix_paths_with_opt_ins, recover_fix_journals_for};
pub use config::{find_project_root, Config, OutputFormat, Rule, RuleSelector};
pub use diagnostic::{Diagnostic, DiagnosticKind};
pub use error::CheckError;
pub use fix::{
    unified_diff, write_all_preserving_encoding, DeclinedFixReason, DeclinedFixReasonCount,
    FileFix, FixOptIns, FixOutcome,
};
pub use resolve::is_python_environment;

/// Assertions for the separate cargo-fuzz targets.
#[cfg(fuzzing)]
pub mod fuzzing;
