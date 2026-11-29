//! NVIDIA RM and UVM ioctl sequences, built from the `rvisor-warden-gpu` ABI tables.
//!
//! The sequences follow what gVisor's nvproxy forwards and what tinygrad's NV backend
//! issues against `/dev/nvidiactl`, `/dev/nvidia#` and `/dev/nvidia-uvm`.

use std::mem::offset_of;

use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs as s;
use rvisor_warden_gpu::abi::{ClassId, DriverAbi, DriverVersion, IoctlKind, NvHandle, NvP64};

use crate::issuer::{Direct, Issuer, Nested};
use crate::share::{MapChild, MapReq, share_mapping};
use crate::sys::Mapping;

pub const CTL: &str = "/dev/nvidiactl";
pub const UVM: &str = "/dev/nvidia-uvm";
const MAP_LEN: u64 = 2 * 1024 * 1024;
pub const UVM_VA: u64 = 0x0000_3b00_0000_0000;

const NVOS32_TYPE_IMAGE: u32 = 0;
const NVOS32_TYPE_NOTIFIER: u32 = 13;
const ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS: u32 = 3 << 27;
const ATTR_LOCATION_PCI: u32 = 1 << 25;
const ATTR2_ZBC_PREFER_NO_ZBC: u32 = 1;
const ATTR2_GPU_CACHEABLE_YES: u32 = 1 << 2;
const ATTR2_GPU_CACHEABLE_NO: u32 = 2 << 2;
const ALLOC_FLAGS: u32 = 0x0000_0001 | 0x0000_0100 | 0x0000_4000 | 0x0000_8000;
const ALLOC_FLAGS_PERSISTENT_VIDMEM: u32 = 0x0001_0000;

/// `_IOWR('F', nr, size)`, the encoding of every frontend escape.
pub const fn nv_iowr(nr: u32, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | ((c::NV_IOCTL_MAGIC as u64) << 8) | nr as u64
}

pub fn status_name(st: u32) -> String {
    let name = match st {
        0x0 => "NV_OK",
        0x3 => "NV_ERR_BUSY_RETRY",
        0x17 => "NV_ERR_IN_USE",
        0x1b => "NV_ERR_INSUFFICIENT_PERMISSIONS",
        0x1e => "NV_ERR_INVALID_ADDRESS",
        0x1f => "NV_ERR_INVALID_ARGUMENT",
        0x22 => "NV_ERR_INVALID_CLASS",
        0x23 => "NV_ERR_INVALID_CLIENT",
        0x26 => "NV_ERR_INVALID_DEVICE",
        0x29 => "NV_ERR_INVALID_FLAGS",
        0x33 => "NV_ERR_INVALID_OBJECT_HANDLE",
        0x36 => "NV_ERR_INVALID_OBJECT_PARENT",
        0x3a => "NV_ERR_INVALID_PARAM_STRUCT",
        0x40 => "NV_ERR_INVALID_STATE",
        0x51 => "NV_ERR_NO_MEMORY",
        0x56 => "NV_ERR_NOT_SUPPORTED",
        0x57 => "NV_ERR_OBJECT_NOT_FOUND",
        0x59 => "NV_ERR_OPERATING_SYSTEM",
        0x5d => "NV_ERR_PAGE_TABLE_NOT_AVAIL",
        0x63 => "NV_ERR_STATE_IN_USE",
        0xffff => "NV_ERR_GENERIC",
        0x10006 => "NV_WARN_NOTHING_TO_DO",
        _ => "?",
    };
    format!("{st:#x}({name})")
}

/// The first `major.minor.patch` token of `/proc/driver/nvidia/version`.
pub fn parse_proc_version(text: &str) -> Option<DriverVersion> {
    text.lines()
        .next()?
        .split_whitespace()
        .find(|t| t.split('.').count() == 3)
        .and_then(|t| DriverVersion::parse(t).ok())
}

/// Oldest branch whose probe layouts all match the newer extracted profiles: from R570
/// on, every struct and control size this probe uses is identical across 570..620.
const NEAREST_LOWER_FLOOR: u32 = 570;

/// Exact version-tree match; else the newest profile of the same branch; else (R570+)
/// the nearest older profile; else fail closed. `profile_override` names a tree version
/// to use regardless of the running driver.
pub fn resolve_abi(
    v: DriverVersion,
    profile_override: Option<DriverVersion>,
) -> Result<(DriverAbi, String), String> {
    let pick = |p: DriverVersion| DriverAbi::for_version(p, true).map_err(|e| e.to_string());
    if let Some(p) = profile_override {
        return Ok((
            pick(p)?,
            format!("--abi-profile override {p} (unqualified)"),
        ));
    }
    if let Ok(abi) = DriverAbi::for_version(v, true) {
        return Ok((abi, format!("{:?} in version tree", abi.status())));
    }
    let nodes = || DriverAbi::version_nodes().iter().map(|n| n.version);
    if let Some(b) = nodes().filter(|n| n.major == v.major).max() {
        return Ok((
            pick(b)?,
            format!("same-branch fallback to {b} (unqualified)"),
        ));
    }
    if v.major >= NEAREST_LOWER_FLOOR
        && let Some(b) = nodes().filter(|n| *n < v).max()
    {
        return Ok((
            pick(b)?,
            format!("unqualified, nearest-lower fallback to {b}"),
        ));
    }
    let known: Vec<String> = nodes().map(|n| n.to_string()).collect();
    Err(format!(
        "driver {v}: no profile for branch R{} and below the R{NEAREST_LOWER_FLOOR} \
         nearest-lower floor (tree: {}); RM/UVM probes skipped (override with --abi-profile)",
        v.major,
        known.join(", ")
    ))
}

fn control_size(abi: &DriverAbi, cmd: u32) -> Result<usize, String> {
    match abi.rm_control(cmd).map(|spec| spec.kind) {
        Some(IoctlKind::Simple { size }) => Ok(size as usize),
        other => Err(format!(
            "control {cmd:#x}: not a flat control in profile {:?}: {other:?}",
            abi.profile()
        )),
    }
}

fn call(
    io: &dyn Issuer,
    op: &str,
    fd: i32,
    request: u64,
    arg: &mut [u8],
    nested: Option<Nested<'_>>,
) -> Result<(), String> {
    io.ioctl(fd, request, arg, nested)
        .map(|_| ())
        .map_err(|e| format!("{op}: ioctl errno={} ({e})", e.raw_os_error().unwrap_or(0)))
}

fn check(op: &str, st: u32) -> Result<(), String> {
    if st == 0 {
        Ok(())
    } else {
        Err(format!("{op}: status {}", status_name(st)))
    }
}

pub fn rm_alloc(
    io: &dyn Issuer,
    ctl: i32,
    root: u32,
    parent: u32,
    class: ClassId,
    params: Option<&mut [u8]>,
) -> Result<u32, String> {
    let p = s::Nvos21Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(parent),
        h_object_new: NvHandle::NULL,
        h_class: class.raw(),
        p_alloc_parms: NvP64::NULL,
        params_size: params.as_ref().map_or(0, |b| b.len() as u32),
        status: 0,
    };
    let mut b = p.to_bytes();
    let nested = params.map(|buf| Nested {
        ptr_at: offset_of!(s::Nvos21Parameters, p_alloc_parms),
        buf,
    });
    let op = format!("RM_ALLOC class={:#x}", class.raw());
    let req = nv_iowr(c::NV_ESC_RM_ALLOC, s::Nvos21Parameters::SIZE);
    call(io, &op, ctl, req, &mut b, nested)?;
    let out = s::Nvos21Parameters::from_bytes(&b).map_err(|e| e.to_string())?;
    check(&op, out.status)?;
    Ok(out.h_object_new.0)
}

pub fn rm_control_bytes(client: u32, object: u32, cmd: u32, size: usize) -> Vec<u8> {
    s::Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(object),
        cmd,
        flags: 0,
        params: NvP64::NULL,
        params_size: size as u32,
        status: 0,
    }
    .to_bytes()
}

pub const RM_CONTROL_REQUEST: u64 = nv_iowr(c::NV_ESC_RM_CONTROL, s::Nvos54Parameters::SIZE);
pub const NVOS54_PARAMS_AT: usize = offset_of!(s::Nvos54Parameters, params);
pub const NVOS54_STATUS_AT: usize = offset_of!(s::Nvos54Parameters, status);

pub fn rm_control(
    io: &dyn Issuer,
    ctl: i32,
    client: u32,
    object: u32,
    cmd: u32,
    params: &mut [u8],
) -> Result<(), String> {
    let mut b = rm_control_bytes(client, object, cmd, params.len());
    let op = format!("RM_CONTROL cmd={cmd:#x}");
    let req = RM_CONTROL_REQUEST;
    let nested = Nested {
        ptr_at: NVOS54_PARAMS_AT,
        buf: params,
    };
    call(io, &op, ctl, req, &mut b, Some(nested))?;
    let st = u32::from_le_bytes(
        b[NVOS54_STATUS_AT..NVOS54_STATUS_AT + 4]
            .try_into()
            .unwrap(),
    );
    check(&op, st)
}

fn rm_free_client(io: &dyn Issuer, ctl: i32, root: u32) -> Result<(), String> {
    let mut b = s::Nvos00Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(root),
        h_object_old: NvHandle(root),
        status: 0,
    }
    .to_bytes();
    let req = nv_iowr(c::NV_ESC_RM_FREE, s::Nvos00Parameters::SIZE);
    call(io, "RM_FREE", ctl, req, &mut b, None)?;
    check(
        "RM_FREE",
        s::Nvos00Parameters::from_bytes(&b)
            .map_err(|e| e.to_string())?
            .status,
    )
}

pub fn root_client(io: &dyn Issuer, ctl: i32) -> Result<u32, String> {
    rm_alloc(io, ctl, 0, 0, c::NV01_ROOT_CLIENT, None)
}

/// `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2`'s `driverVersionBuffer`.
pub fn rm_build_version(
    io: &dyn Issuer,
    abi: &DriverAbi,
    ctl: i32,
    root: u32,
) -> Result<String, String> {
    let cmd = c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2;
    let mut p = vec![0u8; control_size(abi, cmd)?];
    rm_control(io, ctl, root, root, cmd, &mut p)?;
    let end = p[..256].iter().position(|&b| b == 0).unwrap_or(256);
    Ok(String::from_utf8_lossy(&p[..end]).into_owned())
}

pub fn card_info(io: &dyn Issuer, ctl: i32) -> Result<Vec<s::NvIoctlCardInfo>, String> {
    let n = c::NV_MAX_DEVICES as usize;
    let mut b = vec![0u8; n * s::NvIoctlCardInfo::SIZE];
    let req = nv_iowr(c::NV_ESC_CARD_INFO, b.len());
    call(io, "CARD_INFO", ctl, req, &mut b, None)?;
    let cards = b
        .as_chunks::<{ s::NvIoctlCardInfo::SIZE }>()
        .0
        .iter()
        .map(|chunk| s::NvIoctlCardInfo::from_bytes(chunk).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(cards.into_iter().filter(|ci| ci.valid != 0).collect())
}

fn register_fd(io: &dyn Issuer, dev: i32, ctl: i32) -> Result<(), String> {
    let mut b = s::NvIoctlRegisterFd { ctl_fd: ctl }.to_bytes();
    let req = nv_iowr(c::NV_ESC_REGISTER_FD, s::NvIoctlRegisterFd::SIZE);
    call(io, "REGISTER_FD", dev, req, &mut b, None)
}

/// A root client with one device and subdevice, as tinygrad and CUDA set up.
pub struct Session {
    pub ctl: i32,
    pub root: u32,
    pub device: u32,
    pub minor: u32,
}

pub fn open_session(io: &mut dyn Issuer, abi: &DriverAbi) -> Result<Session, String> {
    let ctl = io.open(CTL).map_err(|e| format!("open {CTL}: {e}"))?;
    let root = root_client(io, ctl)?;
    let cards = card_info(io, ctl)?;
    let card = cards.first().ok_or("CARD_INFO: no valid GPU")?;
    let minor = card.minor_number;
    let dev_path = format!("/dev/nvidia{minor}");
    let dev = io
        .open(&dev_path)
        .map_err(|e| format!("open {dev_path}: {e}"))?;
    register_fd(io, dev, ctl)?;
    let cmd = c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2;
    let mut id = vec![0u8; control_size(abi, cmd)?];
    id[0..4].copy_from_slice(&card.gpu_id.to_le_bytes());
    rm_control(io, ctl, root, root, cmd, &mut id)?;
    let device_instance = u32::from_le_bytes(id[8..12].try_into().unwrap());
    let mut dp = s::Nv0080AllocParameters {
        device_id: device_instance,
        h_client_share: NvHandle(root),
        h_target_client: NvHandle::NULL,
        h_target_device: NvHandle::NULL,
        flags: 0,
        va_space_size: 0,
        va_start_internal: 0,
        va_limit_internal: 0,
        va_mode: 0,
    }
    .to_bytes();
    let device = rm_alloc(io, ctl, root, root, c::NV01_DEVICE_0, Some(&mut dp))?;
    let mut sp = s::Nv2080AllocParameters { sub_device_id: 0 }.to_bytes();
    rm_alloc(io, ctl, root, device, c::NV20_SUBDEVICE_0, Some(&mut sp))?;
    println!(
        "    session: minor={minor} gpu_id={:#x} device_instance={device_instance} vendor={:#06x} device={:#06x}",
        card.gpu_id, card.pci_info.vendor_id, card.pci_info.device_id
    );
    Ok(Session {
        ctl,
        root,
        device,
        minor,
    })
}

fn alloc_memory(io: &dyn Issuer, s: &Session, vidmem: bool) -> Result<u32, String> {
    let (class, ty, attr, attr2, flags) = if vidmem {
        (
            c::NV01_MEMORY_LOCAL_USER,
            NVOS32_TYPE_IMAGE,
            ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS,
            ATTR2_GPU_CACHEABLE_YES | ATTR2_ZBC_PREFER_NO_ZBC,
            ALLOC_FLAGS | ALLOC_FLAGS_PERSISTENT_VIDMEM,
        )
    } else {
        (
            c::NV01_MEMORY_SYSTEM,
            NVOS32_TYPE_NOTIFIER,
            ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS | ATTR_LOCATION_PCI,
            ATTR2_GPU_CACHEABLE_NO | ATTR2_ZBC_PREFER_NO_ZBC,
            ALLOC_FLAGS,
        )
    };
    let mut p = s::NvMemoryAllocationParams {
        owner: s.root,
        type_: ty,
        flags,
        attr,
        attr2,
        format: 6,
        size: MAP_LEN,
        alignment: 4096,
        limit: MAP_LEN - 1,
        ..Default::default()
    }
    .to_bytes();
    rm_alloc(io, s.ctl, s.root, s.device, class, Some(&mut p))
}

fn map_memory(io: &dyn Issuer, s: &Session, memory: u32, mapfd: i32) -> Result<u64, String> {
    let mut b = s::NvIoctlNvos33ParametersWithFd {
        params: s::Nvos33Parameters {
            h_client: NvHandle(s.root),
            h_device: NvHandle(s.device),
            h_memory: NvHandle(memory),
            offset: 0,
            length: MAP_LEN,
            p_linear_address: NvP64::NULL,
            status: 0,
            flags: 0,
        },
        fd: mapfd,
    }
    .to_bytes();
    let req = nv_iowr(
        c::NV_ESC_RM_MAP_MEMORY,
        s::NvIoctlNvos33ParametersWithFd::SIZE,
    );
    call(io, "RM_MAP_MEMORY", s.ctl, req, &mut b, None)?;
    let out = s::NvIoctlNvos33ParametersWithFd::from_bytes(&b).map_err(|e| e.to_string())?;
    check("RM_MAP_MEMORY", out.params.status)?;
    Ok(out.params.p_linear_address.0)
}

/// Q3: allocate, `NV_ESC_RM_MAP_MEMORY` with a mapping fd, then `mmap` that fd in the
/// issuing process and in a second process that received it over `SCM_RIGHTS`.
pub fn probe_mapping(io: &mut dyn Issuer, abi: &DriverAbi, vidmem: bool) -> Result<(), String> {
    let s = open_session(io, abi)?;
    let memory = alloc_memory(io, &s, vidmem)?;
    let mapfd = if vidmem {
        let path = format!("/dev/nvidia{}", s.minor);
        let fd = io.open(&path).map_err(|e| format!("open {path}: {e}"))?;
        register_fd(io, fd, s.ctl)?;
        fd
    } else {
        io.open(CTL).map_err(|e| format!("open {CTL}: {e}"))?
    };
    let linear = map_memory(io, &s, memory, mapfd)?;
    println!("    RM_MAP_MEMORY: ok len={MAP_LEN} pLinearAddress={linear:#x} mapfd={mapfd}");
    let issuer_first = io.name() == "direct";
    let res = share_mapping(io, mapfd, MAP_LEN as usize, issuer_first);
    let freed = rm_free_client(io, s.ctl, s.root);
    res?.verdict()?;
    freed
}

fn uvm_call(io: &dyn Issuer, op: &str, fd: i32, cmd: u32, b: &mut [u8]) -> Result<(), String> {
    call(io, op, fd, u64::from(cmd), b, None)
}

fn uvm_initialize(io: &dyn Issuer, fd: i32, flags: u64) -> String {
    let mut b = s::UvmInitializeParams {
        flags,
        rm_status: 0,
    }
    .to_bytes();
    match uvm_call(io, "UVM_INITIALIZE", fd, c::UVM_INITIALIZE, &mut b) {
        Ok(()) => {
            status_name(s::UvmInitializeParams::from_bytes(&b).map_or(u32::MAX, |p| p.rm_status))
        }
        Err(e) => e,
    }
}

fn uvm_mm_initialize(io: &dyn Issuer, mm_fd: i32, uvm_fd: i32) -> String {
    let mut b = s::UvmMmInitializeParams {
        uvm_fd,
        rm_status: 0,
    }
    .to_bytes();
    match uvm_call(io, "UVM_MM_INITIALIZE", mm_fd, c::UVM_MM_INITIALIZE, &mut b) {
        Ok(()) => {
            status_name(s::UvmMmInitializeParams::from_bytes(&b).map_or(u32::MAX, |p| p.rm_status))
        }
        Err(e) => e,
    }
}

pub fn uvm_validate(io: &dyn Issuer, fd: i32, base: u64, length: u64) -> String {
    let mut b = s::UvmValidateVaRangeParams {
        base,
        length,
        rm_status: 0,
    }
    .to_bytes();
    match uvm_call(
        io,
        "UVM_VALIDATE_VA_RANGE",
        fd,
        c::UVM_VALIDATE_VA_RANGE,
        &mut b,
    ) {
        Ok(()) => status_name(
            s::UvmValidateVaRangeParams::from_bytes(&b).map_or(u32::MAX, |p| p.rm_status),
        ),
        Err(e) => e,
    }
}

/// `UVM_MM_INITIALIZE` from the calling process on a freshly opened UVM fd.
pub fn uvm_mm_initialize_fresh(uvm_fd: i32) -> String {
    let mut direct = Direct::default();
    match direct.open(UVM) {
        Ok(mm) => uvm_mm_initialize(&direct, mm, uvm_fd),
        Err(e) => format!("open {UVM}: {e}"),
    }
}

/// Q4: `UVM_INITIALIZE` / `UVM_MM_INITIALIZE` in the issuer, `mmap` in a second process.
pub fn probe_uvm(io: &mut dyn Issuer, flags: u64) -> Result<(), String> {
    let uvm = io.open(UVM).map_err(|e| format!("open {UVM}: {e}"))?;
    let init = uvm_initialize(io, uvm, flags);
    println!("    issuer UVM_INITIALIZE flags={flags:#x}: {init}");
    let mm = io.open(UVM).map_err(|e| format!("open {UVM}: {e}"))?;
    println!(
        "    issuer UVM_MM_INITIALIZE(uvmFd=issuer fd): {}",
        uvm_mm_initialize(io, mm, uvm)
    );
    let exported = io.export(uvm).map_err(|e| format!("export uvm fd: {e}"))?;
    let child = MapChild::spawn().map_err(|e| format!("spawn second process: {e}"))?;
    let req = MapReq {
        len: MAP_LEN as usize,
        addr: UVM_VA,
        expect_a: false,
        expect_b: false,
        uvm: true,
    };
    let reply = child
        .request(&exported, &req)
        .unwrap_or_else(|e| format!("error: {e}"));
    println!("    second process mmap(addr=offset={UVM_VA:#x}): {reply}");
    println!(
        "    issuer UVM_VALIDATE_VA_RANGE(second-process range): {}",
        uvm_validate(io, uvm, UVM_VA, MAP_LEN)
    );
    if io.name() == "direct" {
        let own = match Mapping::shared(uvm, MAP_LEN as usize, UVM_VA, UVM_VA) {
            Ok(_) => "ok".to_owned(),
            Err(e) => format!("err errno={} ({e})", e.raw_os_error().unwrap_or(0)),
        };
        println!("    issuer mmap of the same range: {own}");
    }
    println!("    second process exit: {}", child.finish());
    println!(
        "    issuer UVM_VALIDATE_VA_RANGE after second process exit: {}",
        uvm_validate(io, uvm, UVM_VA, MAP_LEN)
    );
    // A refused mmap (EOPNOTSUPP from another mm) is an answer; no answer is a failure.
    if !init.starts_with("0x0(") {
        return Err(format!("UVM_INITIALIZE: {init}"));
    }
    if !reply.starts_with("mmap=") {
        return Err(format!("second process: {reply}"));
    }
    Ok(())
}
