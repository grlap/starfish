//! Shared operation streams and worker coordination for the standalone
//! benchmarks, profilers and contract tests. Criterion stays in the benchmark
//! targets so the profiling binaries use only normal dependencies.

pub mod hash_ops;
pub mod plan;
pub mod seed;
pub mod sets;
pub mod timing;
pub mod trace;
