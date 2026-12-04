use super::*;

// ============================================================================
// Ancillary Control Types for `sendmsg` / `recvmsg`
// ============================================================================

/// Ancillary control data input to [`NetSubsystem::sendmsg`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SendMsgControl {
    /// Guest file descriptors passed via `SCM_RIGHTS`.
    pub rights_fds: Vec<i32>,
    /// Optional explicit `SCM_CREDENTIALS` (`None` uses caller's credentials).
    pub creds: Option<PeerCredentials>,
    /// Optional per-packet `IP_TOS` override (`IPPROTO_IP`, type 1).
    pub ip_tos: Option<u8>,
    /// Optional per-packet `IP_TTL` override (`IPPROTO_IP`, type 2).
    pub ip_ttl: Option<u8>,
    /// Optional per-packet `IPV6_TCLASS` override (`IPPROTO_IPV6`, type 67).
    pub ipv6_tclass: Option<u8>,
    /// Optional per-packet `IPV6_HOPLIMIT` override (`IPPROTO_IPV6`, type 52).
    pub ipv6_hoplimit: Option<u8>,
    /// Optional per-packet `IP_PKTINFO` (`IPPROTO_IP`, type 8): `(ipi_ifindex, ipi_spec_dst, ipi_addr)`.
    pub ip_pktinfo: Option<(i32, [u8; 4], [u8; 4])>,
    /// Optional per-packet `IPV6_PKTINFO` (`IPPROTO_IPV6`, type 50): `(ipi6_addr, ipi6_ifindex)`.
    pub ipv6_pktinfo: Option<([u8; 16], u32)>,
}

impl SendMsgControl {
    /// Extract `SCM_RIGHTS`, `SCM_CREDENTIALS`, and IP/IPv6 per-packet control overrides
    /// from decoded [`LinuxCmsg`] entries.
    pub fn from_cmsgs(cmsgs: &[LinuxCmsg]) -> Result<Self, Errno> {
        let mut out = Self::default();
        for cmsg in cmsgs {
            match cmsg {
                LinuxCmsg::Rights(fds) => {
                    if out.rights_fds.len().saturating_add(fds.len()) > SCM_MAX_FD {
                        return Err(Errno::EINVAL);
                    }
                    out.rights_fds.extend_from_slice(fds);
                }
                LinuxCmsg::Credentials(c) => {
                    out.creds = Some(*c);
                }
                LinuxCmsg::Raw {
                    level: 0,     /* IPPROTO_IP */
                    cmsg_type: 1, /* IP_TOS */
                    data,
                } => {
                    if data.len() == 1 {
                        out.ip_tos = Some(data[0]);
                    } else if data.len() == 4 {
                        let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                        out.ip_tos = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw {
                    level: 0,     /* IPPROTO_IP */
                    cmsg_type: 2, /* IP_TTL */
                    data,
                } => {
                    if data.len() != 4 {
                        return Err(Errno::EINVAL);
                    }
                    let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                    if (1..=255).contains(&v) {
                        out.ip_ttl = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw {
                    level: 0,     /* IPPROTO_IP */
                    cmsg_type: 8, /* IP_PKTINFO */
                    data,
                } => {
                    if data.len() != 12 {
                        return Err(Errno::EINVAL);
                    }
                    let ifindex = i32::from_ne_bytes(data[0..4].try_into().unwrap());
                    if ifindex < 0 || (ifindex > 0 && ifindex != 1 && ifindex != 2) {
                        return Err(Errno::ENODEV);
                    }
                    let spec_dst = [data[4], data[5], data[6], data[7]];
                    let addr = [data[8], data[9], data[10], data[11]];
                    out.ip_pktinfo = Some((ifindex, spec_dst, addr));
                }
                LinuxCmsg::Raw {
                    level: 41,     /* IPPROTO_IPV6 */
                    cmsg_type: 50, /* IPV6_PKTINFO */
                    data,
                } => {
                    if data.len() != 20 {
                        return Err(Errno::EINVAL);
                    }
                    let mut addr = [0u8; 16];
                    addr.copy_from_slice(&data[0..16]);
                    let ifindex = u32::from_ne_bytes(data[16..20].try_into().unwrap());
                    if ifindex > 0 && ifindex != 1 && ifindex != 2 {
                        return Err(Errno::ENODEV);
                    }
                    out.ipv6_pktinfo = Some((addr, ifindex));
                }
                LinuxCmsg::Raw {
                    level: 41,     /* IPPROTO_IPV6 */
                    cmsg_type: 52, /* IPV6_HOPLIMIT */
                    data,
                } => {
                    if data.len() != 4 {
                        return Err(Errno::EINVAL);
                    }
                    let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                    if v == -1 {
                        out.ipv6_hoplimit = None;
                    } else if (0..=255).contains(&v) {
                        out.ipv6_hoplimit = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw {
                    level: 41,     /* IPPROTO_IPV6 */
                    cmsg_type: 67, /* IPV6_TCLASS */
                    data,
                } => {
                    if data.len() != 4 {
                        return Err(Errno::EINVAL);
                    }
                    let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                    if v == -1 {
                        out.ipv6_tclass = Some(0);
                    } else if (0..=255).contains(&v) {
                        out.ipv6_tclass = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw { .. } => {
                    return Err(Errno::EINVAL);
                }
            }
        }
        Ok(out)
    }

    pub fn has_ip_overrides(&self) -> bool {
        self.ip_tos.is_some()
            || self.ip_ttl.is_some()
            || self.ipv6_tclass.is_some()
            || self.ipv6_hoplimit.is_some()
            || self.ip_pktinfo.is_some()
            || self.ipv6_pktinfo.is_some()
    }
}

/// Output of [`NetSubsystem::recvmsg`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecvMsgOutput {
    pub bytes: usize,
    pub flags: MsgFlags,
    pub src_addr: Option<LinuxSockAddr>,
    /// Guest file descriptors newly installed into the receiver's `FdTable` via `SCM_RIGHTS`.
    pub rights_fds: Vec<i32>,
    /// Received `SCM_CREDENTIALS` (populated when `SO_PASSCRED` is enabled).
    pub creds: Option<PeerCredentials>,
    /// Additional socket-level ancillary control messages (e.g. `IPV6_PKTINFO`, `IPV6_ORIGDSTADDR`,
    /// `IP_ORIGDSTADDR`).
    pub extra_cmsgs: Vec<LinuxCmsg>,
}

impl RecvMsgOutput {
    /// Convert received ancillary data into [`LinuxCmsg`] entries ready for `sockabi::encode_cmsgs`.
    pub fn to_cmsgs(&self) -> Vec<LinuxCmsg> {
        let mut out = Vec::new();
        if let Some(creds) = self.creds {
            out.push(LinuxCmsg::Credentials(creds));
        }
        if !self.rights_fds.is_empty() {
            out.push(LinuxCmsg::Rights(self.rights_fds.clone()));
        }
        out.extend(self.extra_cmsgs.iter().cloned());
        out
    }
}
