//! Function replica-pool actuation loop and HTTP client for `rvisor-infra-api`.
//!
//! Each round discovers retained function revisions via `GET /internal/v1/functions`,
//! reads authoritative replica counts via `GET /internal/v1/functions/<name>/status`, polls queue
//! statistics via [`FunctionQueueSource`], computes desired counts with [`PoolAutoscaler`],
//! posts changes/refreshes to `POST /internal/v1/functions/scale`, and retires drained
//! non-current revisions via `DELETE /internal/v1/functions/<name>/revisions/<rev>`.

mod actuator;
mod api_client;
#[cfg(test)]
mod tests;

pub use actuator::{
    FunctionPoolActuator, FunctionPoolStatusEntry, FunctionPoolsStatusSnapshot,
    FunctionRoundReport, PoolApiStatus,
};
pub use api_client::{
    DEFAULT_FUNCTION_API_TIMEOUT, DEFAULT_FUNCTION_INTERVAL_MS, DEFAULT_FUNCTION_REFRESH_INTERVAL,
    FUNCTIONS_SCALE_PATH, FunctionApiClient, FunctionApiError, HttpFunctionApiClient,
    RevisionReplicaStatus, ScaleFunctionRequest, ScaleQueueSample,
};
