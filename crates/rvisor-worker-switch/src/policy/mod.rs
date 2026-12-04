//! Egress source validation, CIDR and domain egress policies,
//! switch-side bounded first-flight TCP reassembly for TLS SNI / HTTP Host
//! inspection, per-flow remembered verdicts, and HMAC-SHA256
//! authenticated opaque state tokens.

mod engine;
mod inspect;
mod rules;
mod token;

#[cfg(test)]
mod tests;

pub use engine::{
    EgressDecision, ExportedFlowVerdict, ExportedVerdict, FlowKey, LearnedAllowance,
    MAX_FIRST_FLIGHT_BYTES, MAX_FIRST_FLIGHT_PACKETS, MAX_FIRST_FLIGHT_RAW_BYTES,
    MAX_LEARNED_ALLOWANCES, SandboxPolicyEngine,
};
pub use inspect::{ParseOutcome, build_tls_client_hello, extract_http_host, extract_tls_sni};
pub use rules::{
    CidrProto, CidrRule, DedicatedIngressIp, DeniedDestination, DomainPattern, DomainRule,
    EgressBlock, EgressPolicy, IpCidr, PolicyDropReason, PortRange, RuleAction, destination_key,
    is_ipv4_translation, is_special_protected_ip, normalize_domain, validate_egress_source,
};
pub use token::{
    ExportedSandboxState, STATE_TOKEN_MAGIC, STATE_TOKEN_VERSION, StateTokenError,
    seal_sandbox_state, unseal_sandbox_state,
};
