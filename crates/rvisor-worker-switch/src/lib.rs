#![forbid(unsafe_code)]

//! Per-machine virtual switch (`rvisor-worker-switch`), virtual NIC packet-ring
//! wire protocol (T5), forwarding, UDP tunnels with inner TCP GSO/GRO, egress
//! source validation, egress policy + DNS proxy + split-segment SNI/Host
//! inspection, rate limits, inline lease fencing, and live-migration dataplane
//! cutover (L4).

pub mod address;
pub mod api_alias;
mod api_http;
pub mod api_location;
pub mod cli;
pub mod crypto;
pub mod dns;
pub mod egress_proxy;
pub mod egress_throttle;
pub mod gso;
mod hold;
pub mod location;
pub mod location_resolver;
pub mod nic;
pub mod policy;
pub mod policy_spec;
pub mod ratelimit;
mod resolver_cache;
pub mod shm_nic;
pub mod switch;
pub mod tunnel;
pub mod upgrade;
pub mod uplink;

pub use address::{
    AddressConfig, DEFAULT_EDGE_INGRESS_PREFIX, INTERNAL_DNS_SUFFIX, IPPROTO_ICMP, IPPROTO_ICMPV6,
    IPPROTO_TCP, IPPROTO_UDP, ParsedIpPacket, TransportMeta, build_ipv4_tcp_packet,
    build_ipv4_udp_packet, build_ipv6_tcp_packet, build_ipv6_udp_packet,
    format_sandbox_internal_name, internet_checksum, ipv4_header_checksum, parse_ip_packet,
    parse_ip_packet_with_gso, parse_ipv6_prefix48, parse_job_id_label, tcp_flags,
    transport_checksum_v4, transport_checksum_v6, verify_ipv4_header_checksum, verify_tcp_checksum,
};
pub use api_alias::{
    AliasAnswer, AliasFetch, AliasFetchError, AliasRecord, AliasResolverConfig, AliasResolverStats,
    ApiAliasClientConfig, ApiAliasFetch, DEFAULT_ALIAS_ERROR_BACKOFF, DEFAULT_ALIAS_MAX_ENTRIES,
    DEFAULT_ALIAS_MAX_PENDING, DEFAULT_ALIAS_MAX_PENDING_PER_REQUESTER, DEFAULT_ALIAS_MAX_STALE,
    DEFAULT_ALIAS_NEGATIVE_TTL, DEFAULT_ALIAS_REFRESH_AFTER, DEFAULT_ALIAS_WORKERS,
    DEFAULT_API_ALIAS_CONNECT_TIMEOUT, DEFAULT_API_ALIAS_IO_TIMEOUT,
    DEFAULT_API_ALIAS_MAX_RESPONSE_BYTES, ResolvingAliasDirectory,
};
pub use api_location::{
    ApiLocationClientConfig, ApiLocationFetch, DEFAULT_API_LOCATION_CONNECT_TIMEOUT,
    DEFAULT_API_LOCATION_IO_TIMEOUT, DEFAULT_API_LOCATION_MAX_RESPONSE_BYTES,
};
pub use cli::run_cli;
pub use crypto::{
    AEAD_KEY_LEN, AEAD_NONCE_LEN, AEAD_TAG_LEN, CryptoError, INTRA_REGION_MAC_LABEL, SHA256_LEN,
    Sha256, aead_open, aead_open_in_place, aead_seal, aead_seal_in_place, ct_eq, derive_subkey,
    hmac_sha256, hmac_sha256_parts, intra_region_mac_key, sha256, verify_hmac_sha256,
    verify_hmac_sha256_parts,
};
pub use dns::{
    AliasDirectory, DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_ANY, DNS_TYPE_CNAME,
    DNS_TYPE_DNAME, DNS_TYPE_HTTPS, DNS_TYPE_MX, DNS_TYPE_NS, DNS_TYPE_OPT, DNS_TYPE_PTR,
    DNS_TYPE_SOA, DNS_TYPE_SRV, DNS_TYPE_SVCB, DnsError, DnsMessage, DnsProxy, DnsProxyOutcome,
    DnsQuestion, DnsRecord, EDNS0_UDP_PAYLOAD_SIZE, InMemoryAliasDirectory, MockUpstreamResolver,
    RCODE_FORMERR, RCODE_NOERROR, RCODE_NOTIMP, RCODE_NXDOMAIN, RCODE_REFUSED, RCODE_SERVFAIL,
    SVC_PARAM_KEY_ECH, SystemUpstreamResolver, TcpDnsOutcome, TcpDnsTable, UdpUpstreamResolver,
    UpstreamResolver, build_dns_query, build_svcb_rdata, build_udp_dns_reply, encode_dns_name,
    parse_resolv_conf, strip_ech_from_svcb_rdata, svcb_rdata_has_ech,
};
pub use egress_proxy::{
    AdminHealth, AdminRegisteredSandbox, AdminRuleSpec, AllowHostPattern, DEFAULT_CA_BUNDLE_PATH,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_EGRESS_PROXY_GATEWAY_IP, DEFAULT_HANDSHAKE_TIMEOUT,
    DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_CONNECTIONS, DEFAULT_WORKER_THREADS,
    EgressProxyAdminClient, EgressProxyAdminError, EgressProxyAdminServer, EgressProxyConfig,
    EgressProxyError, EgressProxyServer, EgressProxyStats, EgressSecretRule, EphemeralCa,
    MIN_PLACEHOLDER_SUFFIX_LEN, MintedLeafCert, PLACEHOLDER_PREFIX, PROXY_AUTH_USERNAME,
    SandboxProxyHandle, SecretInjectionScope, SubstitutionError, egress_proxy_uplink_redirect,
    generate_placeholder, sandbox_proxy_gateway_addr, substitute_body, substitute_headers,
};
pub use egress_throttle::{
    EgressBandwidthBucket, EgressBandwidthHandle, EgressBandwidthLimit, EgressBandwidthStats,
};
pub use gso::{
    DEFAULT_IPV4_MSS, DEFAULT_IPV6_MSS, GroTable, MAX_GRO_IPV4_TOTAL, MAX_GRO_IPV6_PAYLOAD,
    segment_tcp_gso, segment_tcp_packet,
};
pub use location::{
    InMemoryLocationDirectory, LocationAnswer, LocationCache, LocationEntry, LocationLookup,
    MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, MeshMemberships, MeshNames, MeshSet, MeshSetError,
};
pub use location_resolver::{
    DEFAULT_ERROR_BACKOFF, DEFAULT_MAX_ENTRIES, DEFAULT_MAX_PENDING,
    DEFAULT_MAX_PENDING_PER_REQUESTER, DEFAULT_MAX_STALE, DEFAULT_NEGATIVE_TTL,
    DEFAULT_REFRESH_AFTER, DEFAULT_WORKERS, LocationFetch, LocationFetchError,
    LocationResolverConfig, LocationResolverStats, ResolvingLocationDirectory,
};
pub use nic::{
    DEFAULT_RING_CAPACITY, InMemoryNicPort, MAX_NIC_PAYLOAD_LEN, NIC_FRAME_MAGIC, NIC_HELLO_MAGIC,
    NIC_PROTOCOL_VERSION, NicError, NicFrame, NicFrameFlags, NicHello, NicPort, PacketRing, TxWake,
    UnixNicConnection, UnixNicListener, UnixNicPort, VirtNicFrameHeader, WardenNicHandle,
    is_supported_nic_version,
};
pub use policy::{
    CidrProto, CidrRule, DedicatedIngressIp, DeniedDestination, DomainPattern, DomainRule,
    EgressBlock, EgressDecision, EgressPolicy, ExportedFlowVerdict, ExportedSandboxState,
    ExportedVerdict, FlowKey, IpCidr, LearnedAllowance, MAX_FIRST_FLIGHT_BYTES,
    MAX_FIRST_FLIGHT_PACKETS, ParseOutcome, PolicyDropReason, PortRange, RuleAction,
    STATE_TOKEN_MAGIC, STATE_TOKEN_VERSION, SandboxPolicyEngine, StateTokenError,
    build_tls_client_hello, extract_http_host, extract_tls_sni, is_special_protected_ip,
    normalize_domain, seal_sandbox_state, unseal_sandbox_state, validate_egress_source,
};
pub use policy_spec::{
    MAX_NET_POLICY_CIDR_RULES, MAX_NET_POLICY_DOMAIN_LEN, MAX_NET_POLICY_DOMAIN_RULES,
    MAX_NET_POLICY_SPEC_BYTES, NET_POLICY_SPEC_MAGIC, NET_POLICY_SPEC_VERSION, NetPolicySpec,
    NetPolicySpecError, decode_and_compile,
};
pub use ratelimit::{RateLimits, SandboxRateLimiter};
pub use shm_nic::{
    SHM_NIC_DEFAULT_CAPACITY, SHM_NIC_MAX_MSG_LEN, SWITCH_SHM_HANDOVER_MAGIC,
    SWITCH_SHM_HANDOVER_VERSION, SharedMemNicPort, SharedMemNicStats, ShmNicError,
    StandbySwitchShmNicPort, StandbyWardenShmNic, SwitchShmHandoverFds, SwitchShmHandoverMeta,
    WardenNicDriver, WardenNicPumpConfig, WardenNicPumpStats, WardenShmHandoverFds,
    WardenShmNicHandle, WardenShmNicPump, WardenShmRx, WardenShmTx, decode_shm_frame,
    decode_shm_frame_ref, default_shm_nic_pair_config, default_shm_nic_ring_config,
    encode_shm_frame, encode_shm_frame_into, nic_frame_from_meta, nic_frame_meta_from_header,
    nic_frame_to_meta,
};
pub use switch::{
    CaptureEgressSink, DEFAULT_LOCATION_HOLD_BYTES_PER_SANDBOX, DEFAULT_LOCATION_HOLD_BYTES_TOTAL,
    DEFAULT_LOCATION_HOLD_FRAMES_PER_SANDBOX, DEFAULT_LOCATION_HOLD_FRAMES_TOTAL,
    DEFAULT_LOCATION_HOLD_MS, EgressPacket, EgressRefusal, EgressReturn, EgressSink, EgressUplink,
    ImportedSandboxState, MAX_EDGE_INGRESS_PEERS, ManualClock, MonotonicClock, MoveInSummary,
    MoveOutSummary, ReturnError, SandboxActivity, SandboxActivityHandle, SandboxRegistration,
    SandboxRollbackOptions, SandboxRollbackReport, Switch, SwitchConfig, SwitchError, SwitchStats,
    SystemMonotonicClock,
};
pub use tunnel::{
    AEAD_ENVELOPE_OVERHEAD, AEAD_ENVELOPE_PREFIX_LEN, AeadEnvelopePrefix,
    DEFAULT_UDP_SOCKET_BUF_BYTES, HMAC_TRAILER_LEN, MAX_GSO_BYTES, MAX_GSO_SEGMENTS,
    MAX_TUNNEL_PAYLOAD_LEN, MovedPayload, NonceGenerator, TUNNEL_MAGIC, TUNNEL_PROTOCOL_VERSION,
    TunnelCrypto, TunnelError, TunnelFlags, TunnelHeader, TunnelMessageType, TunnelTransport,
    UdpTunnelTransport, configure_udp_socket_buffers, decode_tunnel_datagram, encode_moved_frame,
    encode_tunnel_datagram, encode_unknown_sandbox_frame, is_supported_tunnel_version,
};
pub use upgrade::{
    ImportAnchor, ImportedSwitch, LeftOutJob, SWITCH_UPGRADE_MAGIC, SWITCH_UPGRADE_VERSION,
    StandbySwitch, SwitchUpgradeError, UpgradeCommitSummary, UpgradePeerPolicy,
    UpgradePrepareSummary, decode_egress_policy, encode_egress_policy,
};
pub use uplink::{HostSocketUplink, HostUplinkConfig, HostUplinkStats};
