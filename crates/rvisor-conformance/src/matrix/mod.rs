#![forbid(unsafe_code)]

//! Pass matrix serialization (JSON & Markdown) and baseline regression diffing.

mod comparison;
mod host;
mod pass_matrix;
mod render;

pub use self::comparison::{
    ComparisonDiff, ComparisonMatrix, LoadedMatrix, RunnerColumn, RvisorPlatformColumn,
};
pub use self::host::HostMetadata;
pub use self::pass_matrix::{MatrixDiff, MatrixSummary, PassMatrix};
