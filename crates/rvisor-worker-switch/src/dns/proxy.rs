use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_protocol::{JobId, ProjectId};

use crate::address::{AddressConfig, INTERNAL_DNS_SUFFIX, parse_job_id_label};
use crate::api_alias::AliasAnswer;
use crate::location::{MeshNames, MeshSet};
use crate::policy::{EgressPolicy, LearnedAllowance, normalize_domain};

use super::wire::decode_dns_name;
use super::{
    AliasDirectory, DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_ANY, DNS_TYPE_CNAME,
    DNS_TYPE_HTTPS, DNS_TYPE_OPT, DNS_TYPE_SVCB, DnsMessage, DnsQuestion, DnsRecord,
    EDNS0_UDP_PAYLOAD_SIZE, MAX_DNS_DOTTED_NAME_LEN, MAX_LEARNED_TTL_SECS, MIN_LEARNED_TTL_SECS,
    RCODE_FORMERR, RCODE_NOERROR, RCODE_NOTIMP, RCODE_NXDOMAIN, RCODE_REFUSED, RCODE_SERVFAIL,
    UpstreamResolver, strip_ech_from_svcb_rdata,
};

// ============================================================================
// Switch DNS Proxy Engine
// ============================================================================

/// Result of handling one sandbox DNS query through [`DnsProxy`].
#[derive(Clone, Debug)]
pub struct DnsProxyOutcome {
    /// Raw DNS response wire bytes to return to the sandbox.
    pub response_wire: Vec<u8>,
    /// Newly learned `(dst_ip, domain, expires_at_ms)` allowances to install in the sandbox.
    pub learned_allowances: Vec<LearnedAllowance>,
    /// `true` when an internal short alias (`<alias>.rvisor.internal`) matched different
    /// reachable jobs across the asker's home network and meshes and was therefore answered
    /// with `NXDOMAIN`.
    pub ambiguous_alias: bool,
}

enum InternalLookup {
    Resolved(JobId),
    NotFound,
    AmbiguousAlias,
}

/// Switch-side DNS proxy handling internal `.rvisor.internal` resolution,
/// external domain filtering, EDNS0 clamping, ECH stripping, and allowance learning.
pub struct DnsProxy<'a> {
    pub address_config: &'a AddressConfig,
    pub aliases: &'a dyn AliasDirectory,
    pub upstream: &'a dyn UpstreamResolver,
}

impl<'a> DnsProxy<'a> {
    /// Resolve an internal `.rvisor.internal` name (given the prefix before `.rvisor.internal`,
    /// already normalized to lowercase).
    #[allow(clippy::too_many_arguments)]
    fn resolve_internal<F, P>(
        &self,
        rest: &str,
        requester: Option<JobId>,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        allow_alias_pending: bool,
        resolve_sandbox_network: &F,
        on_alias_pending: &P,
    ) -> InternalLookup
    where
        F: Fn(JobId) -> Option<(ProjectId, u32, u64, MeshSet)>,
        P: Fn(u64, &str),
    {
        if rest.is_empty() {
            return InternalLookup::NotFound;
        }

        let lookup_alias = |net_id: u64, alias: &str| -> Option<JobId> {
            match requester {
                Some(req) => match self.aliases.resolve_alias_or_pending(
                    tenant_id,
                    environment_id,
                    net_id,
                    alias,
                    req,
                ) {
                    AliasAnswer::Found(id) => Some(id),
                    AliasAnswer::Pending => {
                        if allow_alias_pending {
                            on_alias_pending(net_id, alias);
                        }
                        None
                    }
                    AliasAnswer::Absent => None,
                },
                None => self
                    .aliases
                    .resolve_alias(tenant_id, environment_id, net_id, alias),
            }
        };

        // 1a. Qualified mesh name: `<alias>.<mesh>.mesh.rvisor.internal`.
        // Exactly two non-empty labels before `.mesh`, `<alias>` must not parse as a job-id
        // label or be the reserved label `mesh`, and `<mesh>` is looked up among the asker's
        // own membership names only.
        if let Some(prefix) = rest.strip_suffix(".mesh") {
            let mut parts = prefix.split('.');
            let (Some(alias), Some(mesh_name), None) = (parts.next(), parts.next(), parts.next())
            else {
                return InternalLookup::NotFound;
            };
            if alias.is_empty()
                || mesh_name.is_empty()
                || alias == "mesh"
                || parse_job_id_label(alias).is_some()
            {
                return InternalLookup::NotFound;
            }
            let Some(mesh_id) = mesh_names.find_mesh_id(mesh_ids, mesh_name) else {
                return InternalLookup::NotFound;
            };
            let target = lookup_alias(mesh_id, alias).filter(|&id| {
                matches!(
                    resolve_sandbox_network(id),
                    Some((dst_tenant, dst_env, _, dst_meshes))
                        if dst_tenant == tenant_id
                            && dst_env == environment_id
                            && dst_meshes.contains(mesh_id)
                )
            });
            return match target {
                Some(id) => InternalLookup::Resolved(id),
                None => InternalLookup::NotFound,
            };
        }

        // Reject multi-label internal names that are not `<alias>.<mesh>.mesh.rvisor.internal`.
        if rest.contains('.') {
            return InternalLookup::NotFound;
        }

        // 1b. Job-id label: `<shard>-<seq>.rvisor.internal`.
        if let Some(id) = parse_job_id_label(rest) {
            return match resolve_sandbox_network(id) {
                Some((dst_tenant, dst_env, dst_net, dst_meshes))
                    if dst_net == network_id
                        || (dst_tenant == tenant_id
                            && dst_env == environment_id
                            && mesh_ids.first_shared(&dst_meshes).is_some()) =>
                {
                    InternalLookup::Resolved(id)
                }
                _ => InternalLookup::NotFound,
            };
        }

        // 1c. Short alias: `<alias>.rvisor.internal`.
        // `mesh` is a reserved label and may not be used as an alias.
        if rest == "mesh" {
            return InternalLookup::NotFound;
        }
        // Collect candidates across the home network and every mesh the asker holds, each
        // filtered by its existing reachability rule. Answer only if all hits name one job;
        // if they name different jobs, answer NXDOMAIN and report ambiguity immediately.
        let mut candidate: Option<JobId> = lookup_alias(network_id, rest).filter(|&id| {
            matches!(
                resolve_sandbox_network(id),
                Some((dst_tenant, dst_env, dst_net, _))
                    if dst_tenant == tenant_id
                        && dst_env == environment_id
                        && dst_net == network_id
            )
        });

        for mesh_id in mesh_ids.iter() {
            let hit = lookup_alias(mesh_id, rest).filter(|&id| {
                matches!(
                    resolve_sandbox_network(id),
                    Some((dst_tenant, dst_env, _, dst_meshes))
                        if dst_tenant == tenant_id
                            && dst_env == environment_id
                            && dst_meshes.contains(mesh_id)
                )
            });
            if let Some(id) = hit {
                match candidate {
                    None => candidate = Some(id),
                    Some(prev) if prev == id => {}
                    Some(_) => return InternalLookup::AmbiguousAlias,
                }
            }
        }

        match candidate {
            Some(id) => InternalLookup::Resolved(id),
            None => InternalLookup::NotFound,
        }
    }

    /// Process a raw DNS query wire message on behalf of a sandbox.
    ///
    /// `resolve_sandbox_network` maps an internal `JobId` to its
    /// `(tenant_id, environment_id, network_id, mesh_ids)` so neither
    /// `<shard>-<seq>.rvisor.internal`, `<alias>.<mesh>.mesh.rvisor.internal`, nor
    /// `<alias>.rvisor.internal` resolves to a target the asker could not reach by the rule
    /// that granted the name.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_query<F>(
        &self,
        query_wire: &[u8],
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        resolve_sandbox_network: F,
    ) -> DnsProxyOutcome
    where
        F: Fn(JobId) -> Option<(ProjectId, u32, u64, MeshSet)>,
    {
        self.handle_query_with_pending(
            query_wire,
            None,
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            mesh_names,
            policy,
            now_ms,
            false,
            resolve_sandbox_network,
            |_, _| {},
        )
    }

    /// Like [`Self::handle_query`], calling [`AliasDirectory::resolve_alias_or_pending`] when
    /// `requester` is `Some` and invoking `on_alias_pending(network_id, alias)` whenever an
    /// internal alias lookup returns [`AliasAnswer::Pending`] and `allow_alias_pending` is `true`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_query_with_pending<F, P>(
        &self,
        query_wire: &[u8],
        requester: Option<JobId>,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        allow_alias_pending: bool,
        resolve_sandbox_network: F,
        on_alias_pending: P,
    ) -> DnsProxyOutcome
    where
        F: Fn(JobId) -> Option<(ProjectId, u32, u64, MeshSet)>,
        P: Fn(u64, &str),
    {
        let Ok(req) = DnsMessage::parse(query_wire) else {
            return DnsProxyOutcome {
                response_wire: build_error_response(0, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        };

        // Refusals before any lookup. A message with QR == 1 (a response) is malformed here.
        if (req.flags & 0x8000) != 0 {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // Only opcode QUERY (bits 14..11 zero).
        if (req.flags & 0x7800) != 0 {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_NOTIMP),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // Exactly one question.
        if req.questions.len() != 1 {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        let question = req.questions[0].clone();

        // The name: printable ASCII, labels of 1..=63 bytes, at most 253 bytes.
        let qname = normalize_domain(&question.name);
        if !is_valid_query_name(&question.name, &qname) {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // Only class IN. Checked after the name, so the echoed question is a valid one.
        if question.qclass != DNS_CLASS_IN {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_REFUSED),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // 1. Internal `.rvisor.internal` resolution.
        let suffix_dot = format!(".{INTERNAL_DNS_SUFFIX}");
        if let Some(rest) = qname.strip_suffix(&suffix_dot) {
            let lookup = self.resolve_internal(
                rest,
                requester,
                tenant_id,
                environment_id,
                network_id,
                mesh_ids,
                mesh_names,
                allow_alias_pending,
                &resolve_sandbox_network,
                &on_alias_pending,
            );

            return match lookup {
                InternalLookup::Resolved(id) => {
                    let ip6 = self.address_config.sandbox_ipv6(id);
                    let mut answers = Vec::new();
                    if question.qtype == DNS_TYPE_AAAA || question.qtype == DNS_TYPE_ANY {
                        answers.push(DnsRecord {
                            name: qname.clone(),
                            rtype: DNS_TYPE_AAAA,
                            rclass: DNS_CLASS_IN,
                            ttl: 60,
                            rdata: ip6.octets().to_vec(),
                        });
                    }
                    let resp = DnsMessage {
                        id: req.id,
                        flags: 0x8580 | RCODE_NOERROR, // QR=1, AA=1, RD=1, RA=1
                        questions: vec![question],
                        answers,
                        authorities: Vec::new(),
                        additional: Vec::new(),
                    };
                    DnsProxyOutcome {
                        response_wire: resp.encode(),
                        learned_allowances: Vec::new(),
                        ambiguous_alias: false,
                    }
                }
                InternalLookup::NotFound | InternalLookup::AmbiguousAlias => DnsProxyOutcome {
                    response_wire: build_error_response(req.id, Some(question), RCODE_NXDOMAIN),
                    learned_allowances: Vec::new(),
                    ambiguous_alias: matches!(lookup, InternalLookup::AmbiguousAlias),
                },
            };
        }

        // 2. External domain policy check.
        let has_domain_rules = !policy.domain_rules.is_empty();
        if has_domain_rules && !policy.is_domain_allowed(&qname) {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_REFUSED),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }
        if !has_domain_rules
            && policy.cidr_rules.is_empty()
            && policy.default_action == crate::policy::RuleAction::Deny
        {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_REFUSED),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // 3. Rebuild a fresh upstream query containing only the single checked question and a
        //    synthetic EDNS0 OPT record advertising small UDP payload size (1232 bytes).
        //    Everything else from the sandbox (extra flags other than RD, answers, authorities,
        //    and any sandbox additional records or OPT options) is dropped.
        let upstream_msg = DnsMessage {
            id: req.id,
            flags: req.flags & 0x0100, // QR=0, Opcode=0; preserve RD bit only
            questions: vec![DnsQuestion {
                name: qname.clone(),
                qtype: question.qtype,
                qclass: question.qclass,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additional: vec![DnsRecord {
                name: String::new(),
                rtype: DNS_TYPE_OPT,
                rclass: EDNS0_UDP_PAYLOAD_SIZE,
                ttl: 0,
                rdata: Vec::new(),
            }],
        };
        let upstream_query = upstream_msg.encode();

        // 4. Resolve via pluggable upstream.
        let raw_resp = match self
            .upstream
            .resolve(&upstream_query, &qname, question.qtype)
        {
            Ok(bytes) => bytes,
            Err(_) => {
                return DnsProxyOutcome {
                    response_wire: build_error_response(req.id, Some(question), RCODE_SERVFAIL),
                    learned_allowances: Vec::new(),
                    ambiguous_alias: false,
                };
            }
        };

        let Ok(mut resp) = DnsMessage::parse(&raw_resp) else {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_SERVFAIL),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        };

        // Refuse upstream answers whose id, QR bit, or question section do not match the one
        // query asked (id equal, QR == 1, name case-insensitively, type, and class) so nothing is
        // returned or learned from them.
        let echoed_matches = resp.id == req.id
            && (resp.flags & 0x8000) != 0
            && matches!(
                resp.questions.as_slice(),
                [echoed]
                    if echoed.name.eq_ignore_ascii_case(&qname)
                        && echoed.qtype == question.qtype
                        && echoed.qclass == question.qclass
            );
        if !echoed_matches {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_SERVFAIL),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // 5. Sanitize HTTPS (65) & SVCB (64) records by stripping ECH (SvcParamKey == 5).
        sanitize_rr_list(&mut resp.answers);
        sanitize_rr_list(&mut resp.authorities);
        sanitize_rr_list(&mut resp.additional);

        // Clamp any OPT record in the response to EDNS0_UDP_PAYLOAD_SIZE as well.
        for rr in &mut resp.additional {
            if rr.rtype == DNS_TYPE_OPT && rr.rclass > EDNS0_UDP_PAYLOAD_SIZE {
                rr.rclass = EDNS0_UDP_PAYLOAD_SIZE;
            }
        }

        // 6. Learn (dst_ip, domain, expiry) allowances from Answer A/AAAA records (following CNAMEs).
        let learned_allowances = extract_learned_allowances(&qname, &resp.answers, now_ms);

        DnsProxyOutcome {
            response_wire: resp.encode(),
            learned_allowances,
            ambiguous_alias: false,
        }
    }
}

/// Return `true` iff `decoded` (from [`decode_dns_name`]) equals `normalized`
/// (from [`normalize_domain`]), is at most 253 bytes (255 wire octets), and every label is
/// non-empty, at most 63 bytes, and consists solely of printable ASCII bytes (`0x21..=0x7e`).
///
/// Enforced in [`DnsProxy::handle_query`] (not [`decode_dns_name`]) so upstream responses such as
/// DNS-SD records with spaces in owner names continue to parse while every forwarded sandbox query
/// re-encodes to the exact wire labels that policy evaluated.
pub(super) fn is_valid_query_name(decoded: &str, normalized: &str) -> bool {
    if decoded != normalized || decoded.len() > MAX_DNS_DOTTED_NAME_LEN {
        return false;
    }
    if decoded.is_empty() {
        return true;
    }
    decoded.split('.').all(|label| {
        !label.is_empty() && label.len() <= 63 && label.bytes().all(|b| (0x21..=0x7e).contains(&b))
    })
}

pub(super) fn sanitize_rr_list(rrs: &mut Vec<DnsRecord>) {
    let mut out = Vec::with_capacity(rrs.len());
    for mut rr in rrs.drain(..) {
        if rr.rtype == DNS_TYPE_HTTPS || rr.rtype == DNS_TYPE_SVCB {
            if let Some(clean_rdata) = strip_ech_from_svcb_rdata(&rr.rdata) {
                rr.rdata = clean_rdata;
                out.push(rr);
            }
            // Malformed HTTPS/SVCB record is dropped (fail closed).
        } else {
            out.push(rr);
        }
    }
    *rrs = out;
}

pub(super) fn extract_learned_allowances(
    qname: &str,
    answers: &[DnsRecord],
    now_ms: u64,
) -> Vec<LearnedAllowance> {
    // Follow CNAME chain starting from qname. Answer owner names and CNAME targets are compared as
    // decoded by `decode_dns_name` (already ASCII-lowercased with the root label stripped), never
    // via `normalize_domain`, and only class IN records participate.
    let mut valid_owners: HashSet<String> = HashSet::new();
    valid_owners.insert(qname.to_owned());

    let mut changed = true;
    while changed {
        changed = false;
        for rr in answers {
            if rr.rclass == DNS_CLASS_IN
                && rr.rtype == DNS_TYPE_CNAME
                && valid_owners.contains(&rr.name)
            {
                let mut cur = 0usize;
                if let Ok(target) = decode_dns_name(&rr.rdata, &mut cur)
                    && valid_owners.insert(target)
                {
                    changed = true;
                }
            }
        }
    }

    let mut learned = Vec::new();
    for rr in answers {
        if rr.rclass != DNS_CLASS_IN || !valid_owners.contains(&rr.name) {
            continue;
        }
        let ip = match rr.rtype {
            DNS_TYPE_A if rr.rdata.len() == 4 => IpAddr::V4(Ipv4Addr::new(
                rr.rdata[0],
                rr.rdata[1],
                rr.rdata[2],
                rr.rdata[3],
            )),
            DNS_TYPE_AAAA if rr.rdata.len() == 16 => {
                let octets: [u8; 16] = rr.rdata.as_slice().try_into().unwrap();
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            _ => continue,
        };
        let ttl_secs = (rr.ttl as u64).clamp(MIN_LEARNED_TTL_SECS, MAX_LEARNED_TTL_SECS);
        learned.push(LearnedAllowance {
            dst_ip: ip,
            domain: qname.to_owned(),
            expires_at_ms: now_ms.saturating_add(ttl_secs * 1000),
        });
    }
    learned
}

pub(super) fn build_error_response(id: u16, question: Option<DnsQuestion>, rcode: u16) -> Vec<u8> {
    let msg = DnsMessage {
        id,
        flags: 0x8180 | (rcode & 0x000f),
        questions: question.into_iter().collect(),
        answers: Vec::new(),
        authorities: Vec::new(),
        additional: Vec::new(),
    };
    msg.encode()
}
