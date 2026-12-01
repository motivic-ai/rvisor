//! Replays a recorded trace through an ABI-wired [`NvidiaProxy`] over a broker that
//! answers with the recorded driver output, and reports what the proxy handled, denied
//! or changed. The report carries numbers, names, sizes and verdicts only: no payload
//! bytes, addresses, handles, descriptor numbers or paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::mem::offset_of;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    NvIoctlNvos02ParametersWithFd, NvIoctlNvos33ParametersWithFd, NvIoctlXfer, Nvos00Parameters,
    Nvos21Parameters, Nvos32Parameters, Nvos54Parameters, Nvos55Parameters, Nvos64Parameters,
    UvmRegisterGpuParams,
};
use rvisor_warden_gpu::abi::{ClassId, DriverAbi, IoctlKind};
use rvisor_warden_gpu::nvidia::{
    GpuUuid, HostGpuConfig, IoctlCaller, NvidiaProxy, VIRTUAL_GPU_ID_BASE,
};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityMask, GuestFd, GuestMemory, PassthroughError,
    TransientMapId, TransientMapping, staged_nested_offset,
};

use crate::gvisor::{Gvisor, Verdict, refusal};
use crate::trace::{Event, Region, parse};

pub struct Config {
    pub label: String,
    pub driver: String,
    pub abi: DriverAbi,
    pub how: String,
    /// `(recorded path prefix, NVIDIA path it stands for)`.
    pub aliases: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Ctl,
    Gpu(u32),
    Uvm,
    UvmTools,
    Caps(u32),
    Other,
}

impl Node {
    fn of(path: &str) -> Self {
        let Some(name) = path.strip_prefix("/dev/nvidia") else {
            return Self::Other;
        };
        match name {
            "ctl" => Self::Ctl,
            "-uvm" => Self::Uvm,
            "-uvm-tools" => Self::UvmTools,
            _ => {
                if let Ok(minor) = name.parse() {
                    Self::Gpu(minor)
                } else if let Some(Ok(n)) = name.strip_prefix("-caps/nvidia-cap").map(str::parse) {
                    Self::Caps(n)
                } else {
                    Self::Other
                }
            }
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Ctl => "nvidiactl".into(),
            Self::Gpu(m) => format!("nvidia{m}"),
            Self::Uvm => "nvidia-uvm".into(),
            Self::UvmTools => "nvidia-uvm-tools".into(),
            Self::Caps(_) => "nvidia-caps/*".into(),
            Self::Other => "other".into(),
        }
    }
}

#[derive(Clone)]
struct Fd {
    node: Node,
    guest: Option<GuestFd>,
}

#[derive(Default)]
struct Reply {
    xfer: bool,
    regions: Vec<Vec<u8>>,
    ret: i64,
    errno: i32,
    reached: bool,
}

/// Broker that answers the current ioctl with what the driver answered natively.
struct ReplayBroker {
    next_fd: AtomicU32,
    reply: Mutex<Reply>,
}

impl BrokerTransport for ReplayBroker {
    fn open_device(&self, _: &str, _: u32) -> Result<BrokerFdId, PassthroughError> {
        Ok(BrokerFdId(self.next_fd.fetch_add(1, Ordering::Relaxed)))
    }
    fn close_fd(&self, _: BrokerFdId) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn ioctl(
        &self,
        _: BrokerFdId,
        request: u64,
        _: u64,
        buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        let mut r = self.reply.lock().unwrap();
        r.reached = true;
        // An unwrapped NV_ESC_IOCTL_XFER_CMD arrives as its inner ioctl.
        let skip = usize::from(r.xfer && request & 0xff != u64::from(c::NV_ESC_IOCTL_XFER_CMD));
        let regions = r.regions.get(skip..).unwrap_or_default();
        if let Some(primary) = regions.first() {
            let n = primary.len().min(buf.len());
            buf[..n].copy_from_slice(&primary[..n]);
            let off = staged_nested_offset(primary.len());
            if let Some(nested) = regions.get(1)
                && let Some(dst) = buf.get_mut(off..off + nested.len())
            {
                dst.copy_from_slice(nested);
            }
        }
        if r.ret < 0 {
            return Err(PassthroughError::BrokerErrno {
                op: "ioctl",
                errno: r.errno,
            });
        }
        Ok(r.ret as i32)
    }
    fn import_fd(&self, _: u32) -> Result<BrokerFdId, PassthroughError> {
        Err(PassthroughError::InvalidArgument(REPLAY_NO_FDS.into()))
    }
    fn export_fd(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        Err(PassthroughError::InvalidArgument(REPLAY_NO_FDS.into()))
    }
    fn map_transient(&self, _: ExtentRun, _: Prot) -> Result<TransientMapping, PassthroughError> {
        Err(PassthroughError::InvalidArgument(REPLAY_NO_MAP.into()))
    }
    fn unmap_transient(&self, _: TransientMapId) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn arm_poll(&self, _: BrokerFdId, _: u32) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn take_poll_latch(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(0)
    }
    fn arena_base(&self) -> u64 {
        0x7f00_0000_0000
    }
    fn arena_capacity(&self) -> usize {
        4 << 20
    }
}

/// The traced process's memory as far as the recorder captured it.
#[derive(Default)]
struct ReplayMemory {
    regions: Mutex<Vec<(u64, Vec<u8>)>>,
    missed: AtomicBool,
}

impl ReplayMemory {
    fn with<R>(&self, addr: u64, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let mut regions = self.regions.lock().unwrap();
        let hit = regions.iter_mut().find_map(|(start, data)| {
            let off = usize::try_from(addr.checked_sub(*start)?).ok()?;
            data.get_mut(off..off.checked_add(len)?)
        });
        if hit.is_none() {
            self.missed.store(true, Ordering::Relaxed);
        }
        hit.map(f)
    }
}

impl GuestMemory for ReplayMemory {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
        let len = buf.len();
        self.with(addr, len, |src| buf.copy_from_slice(src))
            .ok_or(PassthroughError::GuestMemoryFault { addr, len })
    }
    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        let len = data.len();
        self.with(addr, len, |dst| dst.copy_from_slice(data))
            .ok_or(PassthroughError::GuestMemoryFault { addr, len })
    }
}

/// One line of the worklist: a distinct thing asked of the driver.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Escape(u32),
    Control(u32),
    Alloc(u32),
    AllocMemory(u32),
    VidHeap(u32),
    Uvm(u64),
    Foreign(String, u64),
}

impl Key {
    /// Table and value of this call in gVisor's nvproxy tables.
    fn gvisor(&self) -> Option<(&'static str, u64)> {
        Some(match self {
            Self::Escape(nr) => ("frontend", u64::from(*nr)),
            Self::Control(cmd) => ("control", u64::from(*cmd)),
            Self::Alloc(class) => ("alloc", u64::from(*class)),
            Self::AllocMemory(class) => ("alloc_memory", u64::from(*class)),
            Self::VidHeap(function) => ("vid_heap", u64::from(*function)),
            Self::Uvm(request) => ("uvm", *request),
            Self::Foreign(..) => return None,
        })
    }
}

#[derive(Default)]
struct Stat {
    count: usize,
    via_xfer: usize,
    sizes: BTreeSet<usize>,
    nested_sizes: BTreeSet<usize>,
    unknown_layout: usize,
    native_errno: usize,
    native_status: usize,
    verdicts: BTreeMap<String, usize>,
    diffs: BTreeMap<String, usize>,
}

struct Created {
    client: u32,
    parent: u32,
    object: u32,
    class: u32,
}

struct Decoded {
    key: Key,
    xfer: bool,
    unknown_layout: bool,
    status: Option<u32>,
    nested_len: Option<usize>,
    created: Option<Created>,
    freed: Option<(u32, u32)>,
    /// `(mapping fd, length)` of an `NV_ESC_RM_MAP_MEMORY`.
    map_memory: Option<(i32, u64)>,
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}

fn is_frontend(request: u64) -> bool {
    request > 0xff && (request >> 8) & 0xff == u64::from(c::NV_IOCTL_MAGIC)
}

fn decode(node: &Node, request: u64, regions: &[Region]) -> Decoded {
    let mut d = Decoded {
        key: Key::Foreign(node.label(), request),
        xfer: false,
        unknown_layout: false,
        status: None,
        nested_len: None,
        created: None,
        freed: None,
        map_memory: None,
    };
    match node {
        Node::Uvm => {
            d.key = Key::Uvm(request);
            return d;
        }
        Node::Ctl | Node::Gpu(_) if is_frontend(request) => {}
        _ => return d,
    }
    let mut nr = (request & 0xff) as u32;
    let mut block = regions.first();
    if nr == c::NV_ESC_IOCTL_XFER_CMD
        && let Some(x) = block.and_then(|b| NvIoctlXfer::from_bytes_exact(&b.pre).ok())
    {
        d.xfer = true;
        nr = x.cmd;
        block = regions.get(1);
    }
    d.key = Key::Escape(nr);
    let Some(block) = block else { return d };
    let (pre, post) = (&block.pre[..], &block.post[..]);
    let created = |client: u32, parent: u32, object: u32, class: u32| {
        Some(Created {
            client,
            parent,
            object,
            class,
        })
    };
    // Layouts are matched by exact size, as the proxy does; anything else stays opaque.
    match nr {
        c::NV_ESC_RM_CONTROL => {
            if let (Ok(p), Ok(q)) = (
                Nvos54Parameters::from_bytes_exact(pre),
                Nvos54Parameters::from_bytes_exact(post),
            ) {
                d.key = Key::Control(p.cmd);
                d.status = Some(q.status);
                d.nested_len = Some(p.params_size as usize);
                return d;
            }
        }
        c::NV_ESC_RM_ALLOC => {
            if let (Ok(p), Ok(q)) = (
                Nvos21Parameters::from_bytes_exact(pre),
                Nvos21Parameters::from_bytes_exact(post),
            ) {
                d.key = Key::Alloc(p.h_class);
                d.status = Some(q.status);
                d.nested_len = Some(p.params_size as usize);
                d.created = created(q.h_root.0, q.h_object_parent.0, q.h_object_new.0, p.h_class);
                return d;
            }
            if let (Ok(p), Ok(q)) = (
                Nvos64Parameters::from_bytes_exact(pre),
                Nvos64Parameters::from_bytes_exact(post),
            ) {
                d.key = Key::Alloc(p.h_class);
                d.status = Some(q.status);
                d.nested_len = Some(p.params_size as usize);
                d.created = created(q.h_root.0, q.h_object_parent.0, q.h_object_new.0, p.h_class);
                return d;
            }
        }
        c::NV_ESC_RM_ALLOC_MEMORY => {
            if let (Ok(p), Ok(q)) = (
                NvIoctlNvos02ParametersWithFd::from_bytes_exact(pre),
                NvIoctlNvos02ParametersWithFd::from_bytes_exact(post),
            ) {
                let q = q.params;
                d.key = Key::AllocMemory(p.params.h_class);
                d.status = Some(q.status);
                d.created = created(
                    q.h_root.0,
                    q.h_object_parent.0,
                    q.h_object_new.0,
                    p.params.h_class,
                );
                return d;
            }
        }
        c::NV_ESC_RM_DUP_OBJECT => {
            if let Ok(q) = Nvos55Parameters::from_bytes_exact(post) {
                d.status = Some(q.status);
                d.created = created(q.h_client.0, q.h_parent.0, q.h_object.0, u32::MAX);
                return d;
            }
        }
        c::NV_ESC_RM_VID_HEAP_CONTROL => {
            if let (Ok(p), Ok(q)) = (
                Nvos32Parameters::from_bytes_exact(pre),
                Nvos32Parameters::from_bytes_exact(post),
            ) {
                d.key = Key::VidHeap(p.function);
                d.status = Some(q.status);
                if p.function == c::NVOS32_FUNCTION_ALLOC_SIZE {
                    let h = u32_at(post, c::NVOS32_ALLOC_SIZE_HMEMORY_OFFSET as usize);
                    d.created = created(q.h_root.0, q.h_object_parent.0, h, u32::MAX);
                }
                return d;
            }
        }
        c::NV_ESC_RM_FREE => {
            if let Ok(q) = Nvos00Parameters::from_bytes_exact(post) {
                d.status = Some(q.status);
                d.freed = Some((q.h_root.0, q.h_object_old.0));
                return d;
            }
        }
        c::NV_ESC_RM_MAP_MEMORY => {
            if let Ok(q) = NvIoctlNvos33ParametersWithFd::from_bytes_exact(post) {
                d.status = Some(q.params.status);
                d.map_memory = Some((q.fd, q.params.length));
                return d;
            }
        }
        _ => return d,
    }
    d.unknown_layout = true;
    d
}

/// Replaces numbers in a proxy error message: they are handles, descriptors and sizes.
fn scrub(msg: &str) -> String {
    let mut out = String::new();
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        let number = token.starts_with("0x")
            || (!token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()));
        out.push_str(if number { "N" } else { token });
        token.clear();
    };
    for ch in msg.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else {
            flush(&mut token, &mut out);
            out.push(ch);
        }
    }
    flush(&mut token, &mut out);
    out
}

const REPLAY_NO_FDS: &str = "the replay passes no descriptors";
const REPLAY_NO_MAP: &str = "the replay maps no guest memory";

/// Errors the replay causes rather than the proxy's policy: what the replay broker and
/// memory cannot do (the last is `GuestMemory::backing`'s default answer).
const HARNESS: [&str; 3] = [
    REPLAY_NO_FDS,
    REPLAY_NO_MAP,
    "guest memory has no region backing",
];

fn verdict_of(err: &PassthroughError, reached: bool, missed: bool) -> String {
    let stage = if reached {
        "after the driver"
    } else {
        "before the driver"
    };
    match err {
        PassthroughError::BrokerErrno { .. } if reached => "handled (driver errno)".into(),
        PassthroughError::IoctlDenied { request, required } => {
            if required.is_empty() {
                format!("DENIED (no handler, id {request:#x})")
            } else {
                format!("DENIED (capability {:#x} not granted)", required.0)
            }
        }
        PassthroughError::GuestMemoryFault { .. } if missed => {
            format!("NOT CAPTURED (proxy read memory the recorder did not follow, {stage})")
        }
        PassthroughError::InvalidArgument(m) if HARNESS.iter().any(|h| m.starts_with(h)) => {
            format!("NOT JUDGED ({m}, {stage})")
        }
        PassthroughError::DeviceNotAssigned(_) => format!("REJECTED {stage}: DeviceNotAssigned"),
        PassthroughError::ValidationFailed(m) => {
            format!("REJECTED {stage}: ValidationFailed: {}", scrub(m))
        }
        PassthroughError::ParamTooLarge { len, max } => {
            format!("REJECTED {stage}: ParamTooLarge ({len} > {max})")
        }
        other => {
            let name = format!("{other:?}");
            let name = name.split([' ', '(', '{']).next().unwrap_or("error");
            format!("REJECTED {stage}: {name}")
        }
    }
}

/// Byte ranges where `got` differs from `want`, as `[a..b)` lists.
fn diff_ranges(want: &[u8], got: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut start = None;
    for i in 0..=want.len() {
        let differs = i < want.len() && got.get(i) != Some(&want[i]);
        match (start, differs) {
            (None, true) => start = Some(i),
            (Some(s), false) => {
                let _ = write!(out, "[{s}..{i})");
                start = None;
            }
            _ => {}
        }
    }
    (!out.is_empty()).then_some(out)
}

fn bump<K: Ord>(map: &mut BTreeMap<K, usize>, key: K) {
    *map.entry(key).or_default() += 1;
}

fn list<T: ToString>(items: impl IntoIterator<Item = T>) -> String {
    let v: Vec<String> = items.into_iter().map(|i| i.to_string()).collect();
    v.join(",")
}

fn counts(map: &BTreeMap<String, usize>) -> String {
    let v: Vec<String> = map.iter().map(|(k, n)| format!("{k} x{n}")).collect();
    v.join("; ")
}

fn kind_text(kind: IoctlKind) -> String {
    match kind {
        IoctlKind::Simple { size } => format!("simple, {size} B"),
        IoctlKind::Custom(h) => format!("custom {h:?}"),
    }
}

struct Audit<'a> {
    cfg: &'a Config,
    proxy: NvidiaProxy<ReplayBroker>,
    mem: ReplayMemory,
    minors: Vec<u32>,
    /// Host GPU ids as the driver reported them, in its order.
    host_ids: Vec<u32>,
    procs: BTreeMap<i32, BTreeMap<i32, Fd>>,
    parents: BTreeMap<i32, i32>,
    refs: BTreeMap<GuestFd, usize>,
    order: Vec<Key>,
    stats: BTreeMap<Key, Stat>,
    /// `label -> [native ok, native failed, adopted]`.
    opens: BTreeMap<String, [usize; 3]>,
    proxy_opens: BTreeMap<String, BTreeMap<String, usize>>,
    by_node: BTreeMap<String, usize>,
    by_how: BTreeMap<String, usize>,
    raw_syscalls: usize,
    orphans: usize,
    seeded: usize,
    /// `(client, object) -> class` as the driver created them, `u32::MAX` when not an allocation.
    classes: BTreeMap<(u32, u32), u32>,
    return_mismatch: usize,
    /// `(pid, mapping fd, length)` of `NV_ESC_RM_MAP_MEMORY` calls not yet matched to an mmap.
    pending_maps: Vec<(i32, i32, u64)>,
    mmaps: BTreeMap<String, usize>,
    polls: BTreeMap<String, usize>,
}

fn resolve(aliases: &[(String, String)], path: &str) -> Node {
    for (from, to) in aliases {
        if let Some(rest) = path.strip_prefix(from.as_str()) {
            return Node::of(&format!("{to}{rest}"));
        }
    }
    Node::of(path)
}

impl Audit<'_> {
    fn unref(&mut self, fd: Option<Fd>) {
        let Some(guest) = fd.and_then(|f| f.guest) else {
            return;
        };
        let n = self.refs.entry(guest).or_insert(1);
        *n -= 1;
        if *n == 0 {
            self.refs.remove(&guest);
            let _ = self.proxy.close_fd(guest);
        }
    }

    fn share(&mut self, pid: i32, fd: i32, entry: Fd) {
        if let Some(g) = entry.guest {
            bump(&mut self.refs, g);
        }
        let old = self.procs.entry(pid).or_default().insert(fd, entry);
        self.unref(old);
    }

    fn install(&mut self, pid: i32, fd: i32, node: Node) {
        let opened = match node {
            Node::Ctl => Some(self.proxy.open_ctl(0)),
            Node::Uvm => Some(self.proxy.open_uvm(0)),
            Node::Gpu(minor) => {
                let index = self.minors.iter().position(|m| *m == minor);
                Some(self.proxy.open_gpu(index.map_or(u32::MAX, |i| i as u32), 0))
            }
            Node::Caps(minor) => Some(self.proxy.open_mig_cap(minor, 0)),
            Node::UvmTools | Node::Other => None,
        };
        let (guest, verdict) = match opened {
            Some(Ok(f)) => (Some(f.guest_fd), "ok".to_string()),
            Some(Err(_)) if matches!(node, Node::Caps(_)) => {
                (None, "REJECTED: no MIG slice assigned".to_string())
            }
            Some(Err(e)) => (None, verdict_of(&e, false, false)),
            None => (None, "NO PROXY DEVICE".to_string()),
        };
        bump(self.proxy_opens.entry(node.label()).or_default(), verdict);
        self.share(pid, fd, Fd { node, guest });
    }

    fn ioctl(&mut self, pid: i32, fd: i32, request: u64, ret: i64, errno: i32, regions: &[Region]) {
        let Some(entry) = self.procs.get(&pid).and_then(|t| t.get(&fd)).cloned() else {
            self.orphans += 1;
            return;
        };
        let d = decode(&entry.node, request, regions);
        bump(&mut self.by_node, entry.node.label());
        let mut verdict = match entry.guest {
            Some(guest) => self.replay(pid, guest, &entry.node, request, ret, errno, regions, &d),
            None => ("NO PROXY DEVICE".to_string(), None),
        };
        if let Some(freed) = d.freed
            && !verdict.0.starts_with("handled")
        {
            verdict.0 = match self.classes.get(&freed) {
                // The replay could not seed what it never saw made: not the proxy's refusal.
                None => "NOT JUDGED (frees an object the trace never shows created)".to_string(),
                Some(&u32::MAX) => verdict.0 + " [object made by a dup or heap call]",
                Some(class) if freed.0 == freed.1 => {
                    format!("{} [client, class {class:#06x}]", verdict.0)
                }
                Some(class) => format!("{} [object of class {class:#06x}]", verdict.0),
            };
        }
        let native_ok = ret >= 0 && d.status.is_none_or(|s| s == 0);
        if native_ok {
            self.follow_driver(pid, &d);
        }
        if !self.stats.contains_key(&d.key) {
            self.order.push(d.key.clone());
        }
        let stat = self.stats.entry(d.key).or_default();
        stat.count += 1;
        stat.via_xfer += usize::from(d.xfer);
        stat.unknown_layout += usize::from(d.unknown_layout);
        stat.native_errno += usize::from(ret < 0);
        stat.native_status += usize::from(ret >= 0 && d.status.is_some_and(|s| s != 0));
        stat.sizes.extend(regions.first().map(|r| r.len));
        stat.nested_sizes.extend(d.nested_len);
        bump(&mut stat.verdicts, verdict.0);
        if let Some(diff) = verdict.1 {
            bump(&mut stat.diffs, diff);
        }
    }

    /// Runs one recorded ioctl through the proxy; returns the verdict and any copy-out difference.
    #[allow(clippy::too_many_arguments)]
    fn replay(
        &mut self,
        pid: i32,
        guest: GuestFd,
        node: &Node,
        request: u64,
        ret: i64,
        errno: i32,
        regions: &[Region],
        d: &Decoded,
    ) -> (String, Option<String>) {
        let recorded = regions.first().map_or(0, |r| r.len);
        let param_len = match node {
            Node::Uvm => u32::try_from(request)
                .ok()
                .and_then(|cmd| self.cfg.abi.uvm_ioctl(cmd))
                .map_or(recorded, |s| s.max_payload as usize),
            _ if is_frontend(request) => ((request >> 16) & 0x3fff) as usize,
            _ => recorded,
        };
        let mut input: Vec<(u64, Vec<u8>)> =
            regions.iter().map(|r| (r.addr, r.pre.clone())).collect();
        // The trace names GPUs by host id where a guest would use our virtual ids.
        if matches!(d.key, Key::Control(cmd) if cmd >> 16 == 0) {
            for (_, bytes) in input.iter_mut().skip(1 + usize::from(d.xfer)) {
                for word in bytes.as_chunks_mut::<4>().0 {
                    let id = u32::from_le_bytes(*word);
                    if let Some(i) = self.host_ids.iter().position(|&h| h == id) {
                        *word = (VIRTUAL_GPU_ID_BASE + i as u32).to_le_bytes();
                    }
                }
            }
        }
        *self.mem.regions.lock().unwrap() = input;
        self.mem.missed.store(false, Ordering::Relaxed);
        *self.proxy.passthrough().broker().reply.lock().unwrap() = Reply {
            xfer: d.xfer,
            regions: regions
                .iter()
                .map(|r| {
                    if r.post.len() == r.pre.len() {
                        &r.post
                    } else {
                        &r.pre
                    }
                })
                .cloned()
                .collect(),
            ret,
            errno,
            reached: false,
        };
        let table = self.procs.get(&pid);
        let fds = |raw: i32| table.and_then(|t| t.get(&raw)).and_then(|f| f.guest);
        let addr = regions.first().map_or(0, |r| r.addr);
        let result = self.proxy.ioctl_with_fds(
            IoctlCaller::Guest,
            guest,
            request,
            addr,
            param_len,
            &self.mem,
            &fds,
        );
        let reached = self
            .proxy
            .passthrough()
            .broker()
            .reply
            .lock()
            .unwrap()
            .reached;
        match result {
            Ok(r) => {
                self.return_mismatch += usize::from(i64::from(r) != ret);
                let mem = self.mem.regions.lock().unwrap();
                // A refusal by status: the proxy answered an RM call itself, with an error.
                let after: Vec<Region> = regions
                    .iter()
                    .zip(mem.iter())
                    .map(|(r, (_, got))| Region {
                        post: got.clone(),
                        ..r.clone()
                    })
                    .collect();
                if !reached
                    && let Some(status) = decode(node, request, &after).status.filter(|s| *s != 0)
                {
                    return (
                        format!("DENIED (status {status:#x}, without the driver)"),
                        None,
                    );
                }
                let diff: Vec<String> = regions
                    .iter()
                    .zip(mem.iter())
                    .enumerate()
                    .filter(|(_, (r, _))| r.post.len() == r.pre.len())
                    .filter_map(|(i, (r, (_, got)))| {
                        let what = if i == 0 { "block" } else { "nested" };
                        Some(format!(
                            "{what} {} of {} B",
                            diff_ranges(&r.post, got)?,
                            r.len
                        ))
                    })
                    .collect();
                (
                    "handled".into(),
                    (!diff.is_empty()).then(|| diff.join(", ")),
                )
            }
            Err(e) => (
                verdict_of(&e, reached, self.mem.missed.load(Ordering::Relaxed)),
                None,
            ),
        }
    }

    /// Keeps the proxy's object tree and the mmap bookkeeping in step with what the
    /// driver did, so a call is judged on its own and not on an earlier denial.
    fn follow_driver(&mut self, pid: i32, d: &Decoded) {
        if let Some(o) = &d.created {
            let client = RmClientHandle(o.client);
            let owner = if o.client == 0 { o.object } else { o.client };
            self.classes.insert((owner, o.object), o.class);
            let root = [
                c::NV01_ROOT.raw(),
                c::NV01_ROOT_NON_PRIV.raw(),
                c::NV01_ROOT_CLIENT.raw(),
            ]
            .contains(&o.class);
            let object = RmObjectHandle(o.object);
            let seeded = self.proxy.with_object_tree_mut(|t| {
                if root {
                    t.create_client(RmClientHandle(object.0)).is_ok()
                } else if t.get(client, object).is_some() {
                    false
                } else {
                    // One assigned GPU: whatever the trace attached is virtual GPU 0.
                    let kind = match ClassId::new(o.class) {
                        c::NV01_DEVICE_0 => RmObjectKind::Device {
                            virtual_gpu_index: 0,
                        },
                        c::NV20_SUBDEVICE_0 => RmObjectKind::SubDevice {
                            virtual_gpu_index: 0,
                        },
                        _ => RmObjectKind::MiscNonRestorable { class_id: o.class },
                    };
                    t.alloc_object(client, RmObjectHandle(o.parent), object, kind)
                        .is_ok()
                }
            });
            self.seeded += usize::from(seeded);
        }
        if let Some((client, object)) = d.freed {
            self.classes.remove(&(client, object));
            let client = RmClientHandle(client);
            self.proxy.with_object_tree_mut(|t| {
                if client.0 == object {
                    let _ = t.free_client(client);
                } else if t.get(client, RmObjectHandle(object)).is_some() {
                    let _ = t.free_object(client, RmObjectHandle(object));
                }
            });
        }
        if let Some((fd, length)) = d.map_memory {
            self.pending_maps.push((pid, fd, length));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mmap(
        &mut self,
        pid: i32,
        fd: i32,
        hint: u64,
        len: u64,
        prot: u64,
        flags: u64,
        offset: u64,
        errno: i32,
    ) {
        let label = self
            .procs
            .get(&pid)
            .and_then(|t| t.get(&fd))
            .map_or("unknown".into(), |f| f.node.label());
        let pending = self
            .pending_maps
            .iter()
            .rposition(|(p, f, _)| (*p, *f) == (pid, fd));
        let belongs = match pending.map(|i| self.pending_maps.remove(i)) {
            Some((_, _, l)) if l == len => "after RM_MAP_MEMORY on this fd (same length)",
            Some(_) => "after RM_MAP_MEMORY on this fd (length differs)",
            None => "no RM_MAP_MEMORY pending on this fd",
        };
        let prot_text: String = [(1, 'R'), (2, 'W'), (4, 'X')]
            .iter()
            .filter(|(bit, _)| prot & bit != 0)
            .map(|(_, ch)| *ch)
            .collect();
        let mut flag_text = Vec::new();
        let mut rest = flags;
        for (bit, name) in [(1, "MAP_SHARED"), (2, "MAP_PRIVATE"), (0x10, "MAP_FIXED")] {
            if flags & bit != 0 {
                flag_text.push(name.to_string());
                rest &= !bit;
            }
        }
        if rest != 0 {
            flag_text.push(format!("{rest:#x}"));
        }
        let place = match (hint, offset) {
            (0, 0) => "no address hint, offset 0",
            (0, _) => "no address hint, offset nonzero",
            (h, o) if h == o => "offset == address",
            _ => "address hint, offset != address",
        };
        let outcome = if errno == 0 {
            "ok".into()
        } else {
            format!("errno {errno}")
        };
        bump(
            &mut self.mmaps,
            format!(
                "{label} len={len} prot={prot_text} flags={} {place}; {belongs}; {outcome}",
                flag_text.join("|")
            ),
        );
    }

    fn poll(
        &mut self,
        pid: i32,
        ppoll: bool,
        timeout_ms: i64,
        ret: i64,
        nfds: usize,
        fds: &[(i32, u32, u32)],
    ) {
        let table = self.procs.get(&pid);
        let label = |fd: i32| {
            table
                .and_then(|t| t.get(&fd))
                .map_or("unknown".into(), |f| f.node.label())
        };
        let nodes: BTreeSet<String> = fds.iter().map(|f| label(f.0)).collect();
        let events = fds.iter().fold(0, |a, f| a | f.1);
        let wait = match timeout_ms {
            0 => "non-blocking (timeout 0)",
            t if t < 0 => "blocking (no timeout)",
            t if t <= 10 => "blocking (timeout 1..10 ms)",
            t if t <= 100 => "blocking (timeout 11..100 ms)",
            _ => "blocking (timeout over 100 ms)",
        };
        let others = if fds.len() < nfds {
            " with other descriptors"
        } else {
            ""
        };
        let outcome = match ret {
            r if r < 0 => "error",
            0 => "timed out",
            _ if fds.iter().any(|f| f.2 != 0) => "device ready",
            _ => "other descriptor ready",
        };
        bump(
            &mut self.polls,
            format!(
                "{} {}{others} events={events:#x} {wait}: {outcome}",
                if ppoll { "ppoll" } else { "poll" },
                list(nodes)
            ),
        );
    }

    fn in_abi(&self, key: &Key) -> bool {
        let abi = &self.cfg.abi;
        match key {
            Key::Escape(nr) => abi.frontend_ioctl(*nr).is_some(),
            Key::Control(cmd) => abi.rm_control(*cmd).is_some(),
            Key::Alloc(class) | Key::AllocMemory(class) => {
                abi.rm_alloc(ClassId::new(*class)).is_some()
            }
            Key::VidHeap(_) => abi.frontend_ioctl(c::NV_ESC_RM_VID_HEAP_CONTROL).is_some(),
            Key::Uvm(request) => u32::try_from(*request)
                .ok()
                .and_then(|cmd| abi.uvm_ioctl(cmd))
                .is_some(),
            Key::Foreign(..) => false,
        }
    }

    fn describe(&self, key: &Key) -> String {
        let abi = &self.cfg.abi;
        match key {
            Key::Escape(nr) => match abi.frontend_ioctl(*nr) {
                Some(s) => format!("{} ({nr:#x}) [{}]", s.name(), kind_text(s.kind)),
                None => format!("frontend escape {nr:#x} [not in ABI table]"),
            },
            Key::Control(cmd) => match abi.rm_control(*cmd) {
                Some(s) => format!(
                    "RM_CONTROL {cmd:#010x} {} [{}]",
                    s.name(),
                    kind_text(s.kind)
                ),
                None => format!("RM_CONTROL {cmd:#010x} [not in ABI table]"),
            },
            Key::Alloc(class) => match abi.rm_alloc(ClassId::new(*class)) {
                Some(s) => format!(
                    "RM_ALLOC class {class:#06x} {} [{}]",
                    s.name(),
                    kind_text(s.kind)
                ),
                None if *class == c::AMPERE_SMC_MONITOR_SESSION => {
                    format!("RM_ALLOC class {class:#06x} AMPERE_SMC_MONITOR_SESSION [denied]")
                }
                None => format!("RM_ALLOC class {class:#06x} [not in ABI table]"),
            },
            Key::AllocMemory(class) => match abi.rm_alloc(ClassId::new(*class)) {
                Some(s) => format!("RM_ALLOC_MEMORY class {class:#06x} {}", s.name()),
                None => format!("RM_ALLOC_MEMORY class {class:#06x}"),
            },
            Key::VidHeap(function) => format!("RM_VID_HEAP_CONTROL function {function:#x}"),
            Key::Uvm(request) => {
                match u32::try_from(*request)
                    .ok()
                    .and_then(|cmd| abi.uvm_ioctl(cmd))
                {
                    Some(s) => format!("UVM {request:#x} {} [{}]", s.name(), kind_text(s.kind)),
                    None => format!("UVM {request:#x} [not in ABI table]"),
                }
            }
            Key::Foreign(label, request) => format!("ioctl {request:#x} on {label}"),
        }
    }

    fn report(&self, records: usize, unparsed: usize, profiles: &BTreeSet<String>) -> String {
        let mut o = String::new();
        let cfg = self.cfg;
        let _ = writeln!(o, "==== nv_trace_audit: {} ====", cfg.label);
        let _ = writeln!(
            o,
            "driver {} -> ABI profile {:?} ({})",
            cfg.driver,
            cfg.abi.profile(),
            cfg.how
        );
        let _ = writeln!(o, "recorder layout tables: {}", list(profiles));
        let _ = writeln!(
            o,
            "records={records} unparsed_lines={unparsed} processes={} ioctls_on_unknown_fd={}",
            self.procs.len(),
            self.orphans
        );
        let _ = writeln!(
            o,
            "proxy: capabilities COMPUTE|UTILITY, {} assigned GPU(s), object tree seeded from {} native results",
            self.minors.len(),
            self.seeded
        );
        let _ = writeln!(o, "device nodes:");
        for (label, [ok, failed, adopted]) in &self.opens {
            let proxy = self.proxy_opens.get(label).map(counts).unwrap_or_default();
            let _ = writeln!(
                o,
                "  {label}: native open ok={ok} failed={failed} adopted={adopted}; proxy open: {proxy}"
            );
        }
        let total: usize = self.by_node.values().sum();
        let by_node: Vec<String> = self
            .by_node
            .iter()
            .map(|(k, n)| format!("{k}={n}"))
            .collect();
        let _ = writeln!(o, "ioctls: {total} ({})", by_node.join(" "));
        let by_how: Vec<String> = self
            .by_how
            .iter()
            .map(|(k, n)| format!("{k}={n}"))
            .collect();
        let _ = writeln!(
            o,
            "ioctl size source: {}; through the syscall(2) wrapper: {}; return value differs from native: {}",
            by_how.join(" "),
            self.raw_syscalls,
            self.return_mismatch
        );
        let mut tally: BTreeMap<String, usize> = BTreeMap::new();
        for stat in self.stats.values() {
            for (verdict, n) in &stat.verdicts {
                let class = verdict.split([' ', ':']).next().unwrap_or("?").to_string();
                *tally.entry(class).or_default() += n;
            }
        }
        let tally: Vec<String> = tally.iter().map(|(k, n)| format!("{k}={n}")).collect();
        let _ = writeln!(o, "verdicts: {}", tally.join(" "));
        let _ = writeln!(
            o,
            "worklist ({} distinct requests, first-seen order):",
            self.order.len()
        );
        for (i, key) in self.order.iter().enumerate() {
            let s = &self.stats[key];
            let mut line = format!("  {:>3}. {} n={}", i + 1, self.describe(key), s.count);
            if s.via_xfer > 0 {
                let _ = write!(line, " via_xfer={}", s.via_xfer);
            }
            let _ = write!(line, " size={}", list(&s.sizes));
            if !s.nested_sizes.is_empty() {
                let _ = write!(line, " params={}", list(&s.nested_sizes));
            }
            if s.unknown_layout > 0 {
                let _ = write!(line, " unknown_layout={}", s.unknown_layout);
            }
            if s.native_errno + s.native_status > 0 {
                let _ = write!(
                    line,
                    " native_errno={} native_status_nonzero={}",
                    s.native_errno, s.native_status
                );
            }
            let _ = writeln!(o, "{line} => {}", counts(&s.verdicts));
        }
        let _ = writeln!(
            o,
            "copy-out differences (proxy output vs driver output, handled calls):"
        );
        let mut any = false;
        for key in &self.order {
            for (diff, n) in &self.stats[key].diffs {
                any = true;
                let _ = writeln!(o, "  {}: {diff} x{n}", self.describe(key));
            }
        }
        if !any {
            let _ = writeln!(o, "  none");
        }
        for (title, map) in [
            ("mmap on device nodes:", &self.mmaps),
            ("poll on device nodes:", &self.polls),
        ] {
            let _ = writeln!(o, "{title}");
            for (line, n) in map {
                let _ = writeln!(o, "  {line} x{n}");
            }
            if map.is_empty() {
                let _ = writeln!(o, "  none");
            }
        }
        o
    }
}

/// One worklist line of one trace, for the table over all traces.
pub struct Row {
    pub call: String,
    pub count: usize,
    /// Calls the driver (or whatever answered natively) failed, by errno or by status.
    pub refused: usize,
    pub sizes: String,
    pub params: String,
    pub verdicts: String,
    gvisor: Option<(&'static str, u64)>,
    in_abi: bool,
}

pub fn audit(text: &str, cfg: &Config) -> (String, Vec<Row>) {
    let (records, unparsed) = parse(text);
    // GPUs the proxy assigns: the minors the trace opened, with the UUIDs it registered.
    let mut minors = BTreeSet::new();
    let mut uuids = Vec::new();
    let mut host_ids: Vec<u32> = Vec::new();
    let uuid_off = offset_of!(UvmRegisterGpuParams, gpu_uuid);
    for r in &records {
        match &r.event {
            Event::Open { path, errno: 0, .. } | Event::Adopt { path, .. } => {
                if let Node::Gpu(minor) = resolve(&cfg.aliases, path) {
                    minors.insert(minor);
                }
            }
            Event::Ioctl {
                request, regions, ..
            } if is_frontend(*request) => {
                // The GPU ids the driver reported, in its order: the trace's host ids.
                let d = decode(&Node::Ctl, *request, regions);
                let list = [
                    c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
                    c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
                ];
                if matches!(d.key, Key::Control(cmd) if list.contains(&cmd))
                    && let Some(nested) = regions.get(1 + usize::from(d.xfer))
                {
                    for id in nested
                        .post
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| u32::from_le_bytes(*b))
                    {
                        if id != 0 && id != u32::MAX && !host_ids.contains(&id) {
                            host_ids.push(id);
                        }
                    }
                }
            }
            Event::Ioctl {
                request, regions, ..
            } if *request == u64::from(c::UVM_REGISTER_GPU) => {
                if let Some(pre) = regions.first().map(|r| &r.pre)
                    && pre.len() == UvmRegisterGpuParams::SIZE
                    && let Ok(uuid) = pre[uuid_off..uuid_off + 16].try_into()
                    && !uuids.contains(&uuid)
                {
                    uuids.push(uuid);
                }
            }
            _ => {}
        }
    }
    if minors.is_empty() {
        minors.insert(0);
    }
    let minors: Vec<u32> = minors.into_iter().collect();
    let gpus = minors
        .iter()
        .enumerate()
        .map(|(i, &minor)| HostGpuConfig {
            host_minor: minor,
            host_gpu_id: host_ids.get(i).copied().unwrap_or(0x100 * (i as u32 + 1)),
            pci_domain: 0,
            pci_bus: 0,
            pci_slot: 0,
            pci_function: 0,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0,
            model_name: "traced".into(),
            driver_version: cfg.driver.clone(),
            uuid: GpuUuid(uuids.get(i).copied().unwrap_or([i as u8 + 1; 16])),
            total_vram_bytes: 1 << 35,
            mig_slice: None,
            guest_uuid: None,
            guest_pci: None,
        })
        .collect();
    let mut a = Audit {
        cfg,
        proxy: NvidiaProxy::with_driver_abi(
            ReplayBroker {
                next_fd: AtomicU32::new(1),
                reply: Mutex::default(),
            },
            gpus,
            CapabilityMask::DEFAULT_COMPUTE,
            cfg.abi,
        ),
        mem: ReplayMemory::default(),
        minors,
        host_ids,
        procs: BTreeMap::new(),
        parents: BTreeMap::new(),
        refs: BTreeMap::new(),
        order: Vec::new(),
        stats: BTreeMap::new(),
        opens: BTreeMap::new(),
        proxy_opens: BTreeMap::new(),
        by_node: BTreeMap::new(),
        by_how: BTreeMap::new(),
        raw_syscalls: 0,
        orphans: 0,
        seeded: 0,
        classes: BTreeMap::new(),
        return_mismatch: 0,
        pending_maps: Vec::new(),
        mmaps: BTreeMap::new(),
        polls: BTreeMap::new(),
    };

    let mut profiles = BTreeSet::new();
    for r in &records {
        let pid = r.pid;
        match &r.event {
            Event::Start { parent, profile } => {
                profiles.insert(profile.clone());
                a.parents.insert(pid, *parent);
                a.procs.entry(pid).or_default();
            }
            // A vfork child that ran a hook can make its parent look like its child.
            Event::Fork { parent } if a.parents.get(parent) == Some(&pid) => {}
            Event::Fork { parent } => {
                a.parents.insert(pid, *parent);
                let inherited = a.procs.get(parent).cloned().unwrap_or_default();
                for (fd, entry) in inherited {
                    a.share(pid, fd, entry);
                }
            }
            Event::Open { fd, errno, path } => {
                let node = resolve(&cfg.aliases, path);
                a.opens.entry(node.label()).or_default()[usize::from(*errno != 0)] += 1;
                if *errno == 0 {
                    a.install(pid, *fd, node);
                }
            }
            Event::Adopt { fd, path }
                if a.procs
                    .get(&pid)
                    .and_then(|t| t.get(fd))
                    .is_some_and(|f| f.node == resolve(&cfg.aliases, path)) => {}
            Event::Adopt { fd, path } => {
                let node = resolve(&cfg.aliases, path);
                a.opens.entry(node.label()).or_default()[2] += 1;
                let inherited = a
                    .parents
                    .get(&pid)
                    .and_then(|p| a.procs.get(p))
                    .and_then(|t| t.get(fd))
                    .filter(|f| f.node == node)
                    .cloned();
                match inherited {
                    Some(entry) => a.share(pid, *fd, entry),
                    None => a.install(pid, *fd, node),
                }
            }
            Event::Close { fd } => {
                let old = a.procs.get_mut(&pid).and_then(|t| t.remove(fd));
                a.unref(old);
            }
            Event::Dup { old, new } => {
                if let Some(entry) = a.procs.get(&pid).and_then(|t| t.get(old)).cloned() {
                    a.share(pid, *new, entry);
                }
            }
            Event::Ioctl {
                fd,
                request,
                ret,
                errno,
                how,
                regions,
            } => {
                let source = match how.as_bytes().first() {
                    Some(b'i') => "_IOC_SIZE",
                    Some(b't') => "layout_table",
                    _ => "guessed",
                };
                bump(&mut a.by_how, source.to_string());
                a.raw_syscalls += usize::from(how.ends_with('s'));
                a.ioctl(pid, *fd, *request, *ret, *errno, regions);
            }
            Event::Mmap {
                fd,
                hint,
                len,
                prot,
                flags,
                offset,
                errno,
            } => a.mmap(pid, *fd, *hint, *len, *prot, *flags, *offset, *errno),
            Event::Munmap => {}
            Event::Poll {
                ppoll,
                timeout_ms,
                ret,
                nfds,
                fds,
            } => a.poll(pid, *ppoll, *timeout_ms, *ret, *nfds, fds),
            Event::EpollCtl { fd, op, events } => {
                let label = a
                    .procs
                    .get(&pid)
                    .and_then(|t| t.get(fd))
                    .map_or("unknown".into(), |f| f.node.label());
                bump(
                    &mut a.polls,
                    format!("epoll_ctl op={op} {label} events={events:#x}"),
                );
            }
        }
    }
    let rows = a
        .order
        .iter()
        .map(|key| {
            let s = &a.stats[key];
            Row {
                call: a.describe(key),
                count: s.count,
                refused: s.native_errno + s.native_status,
                sizes: list(&s.sizes),
                params: list(&s.nested_sizes),
                verdicts: counts(&s.verdicts),
                gvisor: key.gvisor(),
                in_abi: a.in_abi(key),
            }
        })
        .collect();
    (a.report(records.len(), unparsed, &profiles), rows)
}

/// The worklist over all traces as one table, and the line the roadmap quotes.
pub fn combined(traces: &[(String, Vec<Row>)], gvisor: Option<&Gvisor>) -> String {
    let mut order: Vec<&str> = Vec::new();
    for (_, rows) in traces {
        for r in rows {
            if !order.contains(&r.call.as_str()) {
                order.push(&r.call);
            }
        }
    }
    let labels: Vec<&str> = traces.iter().map(|(l, _)| l.as_str()).collect();
    let mut o = format!(
        "==== worklist over {} trace(s): {} distinct calls, first-seen order ====\n",
        traces.len(),
        order.len()
    );
    match gvisor {
        Some(g) => {
            let _ = writeln!(
                o,
                "gVisor column: {}; (a) denied here, gVisor allows; (b) denied by both; \
                 (c) denied by both and in neither table",
                g.source
            );
        }
        None => {
            let _ = writeln!(o, "gVisor column: no gVisor table for this driver");
        }
    }
    let _ = writeln!(
        o,
        "| # | call | n: {l} | refused natively: {l} | block B | params B | proxy | gVisor |",
        l = labels.join(" / ")
    );
    let _ = writeln!(o, "|---|---|---|---|---|---|---|---|");
    let (mut denied, mut unjudged, mut split, mut looser) = (0, 0, [0; 3], 0);
    for (i, call) in order.iter().enumerate() {
        let hits: Vec<Option<&Row>> = traces
            .iter()
            .map(|(_, rows)| rows.iter().find(|r| r.call == *call))
            .collect();
        let merge = |f: fn(&Row) -> &str, sep: &str| {
            let mut parts: Vec<&str> = Vec::new();
            for r in hits.iter().flatten() {
                for part in f(r).split(sep).filter(|p| !p.is_empty()) {
                    if !parts.contains(&part) {
                        parts.push(part);
                    }
                }
            }
            parts.join(sep)
        };
        let per_trace = |f: fn(&Row) -> usize| {
            let v: Vec<String> = hits
                .iter()
                .map(|h| h.map_or("-".into(), |r| f(r).to_string()))
                .collect();
            v.join(" / ")
        };
        // Verdict counts differ per trace; the table keeps the verdict and drops the count.
        let mut verdicts: Vec<&str> = Vec::new();
        for r in hits.iter().flatten() {
            for v in r.verdicts.split("; ") {
                let v = v.rsplit_once(" x").map_or(v, |(v, _)| v);
                if !verdicts.contains(&v) {
                    verdicts.push(v);
                }
            }
        }
        let first = hits
            .iter()
            .flatten()
            .next()
            .expect("a call comes from some trace");
        // Not judged: the proxy read memory the recorder did not capture.
        // Not judged: the replay, not the proxy, could not answer (memory the recorder did
        // not capture, or what the replay broker cannot do). A refusal anywhere still counts.
        let not_judged = |v: &&str| v.starts_with("NOT CAPTURED") || v.starts_with("NOT JUDGED");
        let is_denied = verdicts
            .iter()
            .any(|v| !v.starts_with("handled") && !not_judged(v));
        let is_unjudged = !is_denied && verdicts.iter().any(not_judged);
        denied += usize::from(is_denied);
        unjudged += usize::from(is_unjudged);
        let gv = match (gvisor, first.gvisor) {
            (None, _) => "-".to_string(),
            (Some(_), None) => "not an NVIDIA call".to_string(),
            (Some(g), Some((table, value))) => {
                let verdict = g.verdict(table, value);
                let known = first.in_abi || !matches!(verdict, Verdict::Denies(None));
                let (allows, text) = match verdict {
                    Verdict::Allows(symbol) => (true, format!("allows {symbol}")),
                    Verdict::Denies(Some((symbol, caps))) => (
                        false,
                        format!(
                            "denies {symbol} ({} only): {}",
                            caps.replace('|', ", "),
                            refusal(table)
                        ),
                    ),
                    Verdict::Denies(None) => {
                        (false, format!("denies (not in table): {}", refusal(table)))
                    }
                };
                match (is_unjudged, is_denied, allows) {
                    (true, ..) | (_, false, true) => {}
                    (_, true, true) => split[0] += 1,
                    (_, true, false) => split[if known { 1 } else { 2 }] += 1,
                    (_, false, false) => looser += 1,
                }
                let tag = match (is_denied, allows, known) {
                    _ if is_unjudged => "(not judged) ",
                    (true, true, _) => "(a) ",
                    (true, false, true) => "(b) ",
                    (true, false, false) => "(c) ",
                    (false, false, _) => "HANDLED HERE ONLY: ",
                    (false, true, _) => "",
                };
                format!("{tag}{text}")
            }
        };
        let _ = writeln!(
            o,
            "| {} | {call} | {} | {} | {} | {} | {} | {gv} |",
            i + 1,
            per_trace(|r| r.count),
            per_trace(|r| r.refused),
            merge(|r| &r.sizes, ","),
            merge(|r| &r.params, ","),
            verdicts.join("; ")
        );
    }
    let _ = writeln!(
        o,
        "denied: {denied} of {} distinct calls; not judged (not captured): {unjudged}",
        order.len()
    );
    if gvisor.is_some() {
        let [a, b, c] = split;
        let _ = writeln!(
            o,
            "denied where gVisor allows: {a} of {denied}; gVisor denies too: {b}; \
             in neither table: {c}; handled here where gVisor denies: {looser}"
        );
    }
    o
}
