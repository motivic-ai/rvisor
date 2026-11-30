//! `sysfs` (`/sys`) virtual filesystem (Package W2), built on F1's [`AttrTree`].
//!
//! Exposes standard Linux CPU topology files (`/sys/devices/system/cpu/{online,possible,present}`
//! and `/sys/devices/system/cpu/cpu<N>/online`), transparent hugepage status
//! (`/sys/kernel/mm/transparent_hugepage/enabled`), and the `/sys/fs/cgroup` mountpoint
//! directory ready for mounting [`crate::cgroupfs::CgroupFs`].

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

use crate::attr::{AttrFileStore, AttrTree, ReadOnlyAttr};
use crate::fs::Filesystem;

/// Configuration for constructing a [`SysFs`] mount.
#[derive(Clone, Debug)]
pub struct SysFsConfig {
    /// Number of online/present vCPUs exposed under `/sys/devices/system/cpu/` (clamped `>= 1`).
    pub num_cpus: u32,
    /// Maximum possible vCPUs for `/sys/devices/system/cpu/possible` (defaults to `num_cpus`).
    pub max_cpus: Option<u32>,
    /// Value served by `/sys/kernel/mm/transparent_hugepage/enabled`.
    pub thp_enabled: String,
}

impl Default for SysFsConfig {
    fn default() -> Self {
        Self {
            num_cpus: 1,
            max_cpus: None,
            thp_enabled: "always [madvise] never\n".to_string(),
        }
    }
}

/// Format a Linux cpulist range string for `count` CPUs (`"0\n"` for 1 CPU, `"0-3\n"` for 4 CPUs).
pub fn format_cpu_list(count: u32) -> String {
    let n = count.max(1);
    if n == 1 {
        "0\n".to_string()
    } else {
        format!("0-{}\n", n - 1)
    }
}

/// Mountable `sysfs` (`/sys`) virtual filesystem backed by [`AttrTree`].
pub struct SysFs {
    tree: AttrTree,
    num_cpus: u32,
    max_cpus: u32,
}

impl SysFs {
    /// Construct a new [`SysFs`] populated with CPU topology, THP status, and `/sys/fs/cgroup`.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        store: Arc<AttrFileStore>,
        config: SysFsConfig,
    ) -> Result<Self, Errno> {
        let num_cpus = config.num_cpus.max(1);
        let max_cpus = config.max_cpus.unwrap_or(num_cpus).max(num_cpus);

        let tree = AttrTree::new(quiescence, thread, "sysfs", store)?;
        let fs = tree.filesystem();
        let _ = fs.update_inode_meta(fs.root_inode(), |m| m.mode = crate::abi::S_IFDIR | 0o555);

        let online_str: Arc<str> = Arc::from(format_cpu_list(num_cpus));
        let possible_str: Arc<str> = Arc::from(format_cpu_list(max_cpus));
        let present_str: Arc<str> = Arc::clone(&online_str);

        let s = Arc::clone(&online_str);
        tree.add_file(
            thread,
            b"devices/system/cpu/online",
            ReadOnlyAttr::new(move |_ctx, out| {
                out.extend_from_slice(s.as_bytes());
                Ok(())
            }),
        )?;

        let s = Arc::clone(&possible_str);
        tree.add_file(
            thread,
            b"devices/system/cpu/possible",
            ReadOnlyAttr::new(move |_ctx, out| {
                out.extend_from_slice(s.as_bytes());
                Ok(())
            }),
        )?;

        let s = Arc::clone(&present_str);
        tree.add_file(
            thread,
            b"devices/system/cpu/present",
            ReadOnlyAttr::new(move |_ctx, out| {
                out.extend_from_slice(s.as_bytes());
                Ok(())
            }),
        )?;

        for cpu_idx in 0..num_cpus {
            let path = format!("devices/system/cpu/cpu{cpu_idx}/online");
            tree.add_file(
                thread,
                path.as_bytes(),
                ReadOnlyAttr::new(|_ctx, out| {
                    out.extend_from_slice(b"1\n");
                    Ok(())
                }),
            )?;
        }

        let mut thp = config.thp_enabled;
        if !thp.ends_with('\n') {
            thp.push('\n');
        }
        let thp_arc: Arc<str> = Arc::from(thp);
        tree.add_file(
            thread,
            b"kernel/mm/transparent_hugepage/enabled",
            ReadOnlyAttr::new(move |_ctx, out| {
                out.extend_from_slice(thp_arc.as_bytes());
                Ok(())
            }),
        )?;

        // Prepare `/sys/fs/cgroup` mountpoint directory for mounting `CgroupFs`.
        let _ = tree.mkdir_p(thread, b"fs/cgroup")?;

        Ok(Self {
            tree,
            num_cpus,
            max_cpus,
        })
    }

    /// Underlying per-FS [`Filesystem`] to mount at `/sys` in [`crate::Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        self.tree.filesystem()
    }

    /// Underlying [`AttrTree`] (allows warden/extensions to add additional sysfs attributes).
    #[inline]
    pub fn tree(&self) -> &AttrTree {
        &self.tree
    }

    /// Configured online vCPU count.
    #[inline]
    pub fn num_cpus(&self) -> u32 {
        self.num_cpus
    }

    /// Configured maximum possible vCPU count.
    #[inline]
    pub fn max_cpus(&self) -> u32 {
        self.max_cpus
    }
}
