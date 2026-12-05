//! Function pool CRUD, revisions, scale-from-zero admission, and autoscaler scale loop.

mod admission;
mod cas_loop;
mod handlers;
mod json_codec;
mod model;
mod scale;
mod store;
mod store_ops;

#[cfg(test)]
mod tests;

pub(crate) use handlers::{dispatch_functions, handle_internal_list_functions};
pub use model::{
    ADMISSION_HOLD, ADMISSION_SAMPLE_STALE, ADMISSION_VALID, FunctionPoolError, FunctionPoolRecord,
    FunctionPoolUpdate, FunctionRevision, MAX_ADMISSION_COUNT, MAX_FUNCTION_MAX_QUEUED,
    MAX_FUNCTION_NAME_LEN, MAX_FUNCTION_REVISIONS, MAX_SCALE_WINDOW_MS, QueueSample,
    validate_function_name,
};
pub(crate) use model::{DEFAULT_MAX_REPLICAS, DEFAULT_TARGET_CONCURRENCY};
pub(crate) use model::{
    FunctionPoolEntry, StoredRevision, TrackedReplica, validate_optional_snapshot_id,
};
pub(crate) use scale::{handle_internal_scale_function, scale_function_pool_for_wakeup};
pub use store::{FunctionPoolStore, function_id, function_queue_name};
