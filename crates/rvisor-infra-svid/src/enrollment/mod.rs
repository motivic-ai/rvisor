//! Multi-locale worker fleet bootstrapping: join tokens, SVID enrollment,
//! authenticated mTLS renewal, and trust bundle export (`#2969`).

pub mod http;
pub mod service;
pub mod tokens;

#[cfg(test)]
mod tests;

pub use http::{EnrollmentHttpConfig, EnrollmentHttpServer, handle_http_request};
pub use service::{
    AttestationPayload, ControlPlaneEndpoints, ENROLLMENT_SCHEMA_VERSION, EnrollRequest,
    EnrollResponse, EnrollmentConfig, EnrollmentError, RenewResponse, WorkerEnrollmentService,
};
pub use tokens::{
    DEFAULT_JOIN_TOKEN_CAPACITY, DEFAULT_JOIN_TOKEN_TTL_SECS, IssuedJoinToken, JOIN_TOKEN_PREFIX,
    JoinTokenClaim, JoinTokenError, JoinTokenRecord, JoinTokenSpec, JoinTokenStore,
    MAX_JOIN_TOKEN_TTL_SECS, MIN_JOIN_TOKEN_TTL_SECS,
};
