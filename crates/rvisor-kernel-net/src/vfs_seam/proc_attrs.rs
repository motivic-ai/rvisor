use super::*;

// ============================================================================
// `/proc/net/*` and `/proc/sys/net/*` `AttrOps` Integration
// ============================================================================

/// Collection of `rvisor-kernel-fs` [`AttrOps`] nodes exposing `/proc/net/*` and
/// `/proc/sys/net/*` directly over a [`NetSubsystem`].
pub struct ProcNetAttrs {
    /// Relative path under `/proc/net` (e.g. `"tcp"`, `"unix"`) -> read-only [`AttrOps`].
    pub proc_net: Vec<(&'static str, Arc<dyn AttrOps>)>,
    /// Relative path under `/proc/sys/net` (e.g. `"core/somaxconn"`, `"ipv4/tcp_rmem"`) -> [`AttrOps`].
    pub proc_sys_net: Vec<(&'static str, Arc<dyn AttrOps>)>,
}

impl ProcNetAttrs {
    /// Build all `/proc/net/*` and `/proc/sys/net/*` [`AttrOps`] nodes backed by `net`
    /// using [`AttrReadMode::FreshOnOffsetZero`].
    pub fn build(net: &Arc<NetSubsystem>) -> Self {
        let ro_net = |f: fn(&NetSubsystem) -> String| -> Arc<dyn AttrOps> {
            let n = Arc::clone(net);
            ReadOnlyAttr::with_mode(0o444, AttrReadMode::FreshOnOffsetZero, move |_ctx, out| {
                out.extend_from_slice(f(&n).as_bytes());
                Ok(())
            })
        };

        let proc_net: Vec<(&'static str, Arc<dyn AttrOps>)> = vec![
            ("tcp", ro_net(|n| n.stack.proc_net_tcp())),
            ("tcp6", ro_net(|n| n.stack.proc_net_tcp6())),
            ("udp", ro_net(|n| n.stack.proc_net_udp())),
            ("udp6", ro_net(|n| n.stack.proc_net_udp6())),
            ("unix", ro_net(|n| n.unix.proc_net_unix())),
            ("dev", ro_net(|n| n.stack.proc_net_dev())),
            ("route", ro_net(|n| n.stack.proc_net_route())),
        ];

        let rw_sysctl =
            |rel_path: &'static str, key: &'static str| -> (&'static str, Arc<dyn AttrOps>) {
                let n_show = Arc::clone(net);
                let n_store = Arc::clone(net);
                let attr: Arc<dyn AttrOps> = ReadWriteAttr::new(
                    0o644,
                    move |_ctx, out| {
                        let s = n_show.stack.get_sysctl(key).ok_or(Errno::ENOENT)?;
                        out.extend_from_slice(s.as_bytes());
                        Ok(())
                    },
                    move |_ctx, data| {
                        let s = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
                        n_store.stack.set_sysctl(key, s)?;
                        Ok(data.len())
                    },
                );
                (rel_path, attr)
            };

        let ro_sysctl =
            |rel_path: &'static str, key: &'static str| -> (&'static str, Arc<dyn AttrOps>) {
                let n_show = Arc::clone(net);
                let attr: Arc<dyn AttrOps> = ReadOnlyAttr::with_mode(
                    0o444,
                    AttrReadMode::FreshOnOffsetZero,
                    move |_ctx, out| {
                        let s = n_show.stack.get_sysctl(key).ok_or(Errno::ENOENT)?;
                        out.extend_from_slice(s.as_bytes());
                        Ok(())
                    },
                );
                (rel_path, attr)
            };

        let proc_sys_net: Vec<(&'static str, Arc<dyn AttrOps>)> = vec![
            rw_sysctl("core/rmem_max", "net/core/rmem_max"),
            rw_sysctl("core/wmem_max", "net/core/wmem_max"),
            rw_sysctl("core/somaxconn", "net/core/somaxconn"),
            rw_sysctl("ipv4/ip_local_port_range", "net/ipv4/ip_local_port_range"),
            rw_sysctl(
                "ipv4/tcp_congestion_control",
                "net/ipv4/tcp_congestion_control",
            ),
            ro_sysctl(
                "ipv4/tcp_available_congestion_control",
                "net/ipv4/tcp_available_congestion_control",
            ),
            rw_sysctl("ipv4/tcp_rmem", "net/ipv4/tcp_rmem"),
            rw_sysctl("ipv4/tcp_wmem", "net/ipv4/tcp_wmem"),
            rw_sysctl("ipv4/tcp_timestamps", "net/ipv4/tcp_timestamps"),
            rw_sysctl("ipv4/tcp_sack", "net/ipv4/tcp_sack"),
            rw_sysctl("ipv4/tcp_window_scaling", "net/ipv4/tcp_window_scaling"),
            rw_sysctl("ipv4/tcp_syncookies", "net/ipv4/tcp_syncookies"),
            rw_sysctl("ipv4/tcp_ecn", "net/ipv4/tcp_ecn"),
        ];

        Self {
            proc_net,
            proc_sys_net,
        }
    }
}

/// Register all `/proc/net/*` and `/proc/sys/net/*` attribute files onto two dedicated
/// [`AttrTree`] filesystems (`proc_net_tree` mounted at `/proc/net`, `proc_sys_net_tree`
/// mounted at `/proc/sys/net`).
pub fn register_proc_net_attrs(
    net: &Arc<NetSubsystem>,
    thread: &RegisteredThread,
    proc_net_tree: &AttrTree,
    proc_sys_net_tree: &AttrTree,
) -> Result<(), Errno> {
    let attrs = ProcNetAttrs::build(net);
    for (path, attr) in attrs.proc_net {
        let _ = proc_net_tree.add_file(thread, path.as_bytes(), attr)?;
    }
    for (path, attr) in attrs.proc_sys_net {
        let _ = proc_sys_net_tree.add_file(thread, path.as_bytes(), attr)?;
    }
    Ok(())
}

/// Register all `/proc/net/*` and `/proc/sys/net/*` attribute files into a single unified
/// `procfs` [`AttrTree`] mounted at `/proc`.
pub fn register_proc_net_into_procfs(
    net: &Arc<NetSubsystem>,
    thread: &RegisteredThread,
    proc_tree: &AttrTree,
) -> Result<(), Errno> {
    let attrs = ProcNetAttrs::build(net);
    for (path, attr) in attrs.proc_net {
        let full = format!("net/{path}");
        let _ = proc_tree.add_file(thread, full.as_bytes(), attr)?;
    }
    for (path, attr) in attrs.proc_sys_net {
        let full = format!("sys/net/{path}");
        let _ = proc_tree.add_file(thread, full.as_bytes(), attr)?;
    }
    Ok(())
}
