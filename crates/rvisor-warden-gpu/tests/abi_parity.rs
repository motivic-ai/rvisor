#![forbid(unsafe_code)]

//! Offline and optional live-header NVIDIA driver ABI parity tests.
//!
//! Offline tests parse the Clang-extracted ground-truth manifest
//! (`src/abi/spec_snapshot.json`) with a zero-dependency pure-Rust JSON parser
//! and assert byte-for-byte parity across all 7 extracted releases
//! (`550.54.15`, `570.133.07`, `580.178.04`, `580.196.11`, `595.112.13`, `615.78.08`, `620.70.10`):
//!   - Exact Rust `size_of` / `align_of` / `offset_of!` vs Clang `sizeof`/`alignof`/`offsetof`
//!   - Exact frontend escape, RM alloc class, RM control cmd, and UVM ioctl numbers
//!   - Simple-ioctl recursive `NvP64` / pointer / `*fd` field audit
//!   - Capability segmentation (`COMPUTE`, `UTILITY`, `GRAPHICS`, `VIDEO`, `PROFILING`, `FABRIC_IMEX`, `MIG`, `RDMA`)
//!   - Sparse version inheritance tree (`Supported` vs `Unqualified` vs `Unknown`)
//!   - Strict <= 1 MiB payload cap and explicit rejection of unbounded debug controls
//!   - Safe little-endian `from_bytes` / `write_bytes` / `to_bytes` roundtrips & padding zeroing
//!
//! When `RVISOR_NVIDIA_HEADERS_DIR` is set, `live_nvidia_headers_verify_when_env_set`
//! additionally runs `tools/extract_nvidia_abi.py --verify` against those live C headers.

use std::collections::{BTreeMap, HashMap};
use std::mem::{align_of, offset_of, size_of};
use std::path::PathBuf;
use std::process::Command;

use rvisor_warden_gpu::abi::constants::*;
use rvisor_warden_gpu::abi::structs::*;
use rvisor_warden_gpu::abi::versions::{
    bench_lookup_frontend_match_latest, bench_lookup_rm_alloc_match_latest,
    bench_lookup_rm_control_match_latest, bench_lookup_uvm_match_latest,
};
use rvisor_warden_gpu::abi::{
    AbiError, AbiProfile, ClassId, DriverAbi, DriverCapabilities, DriverSupportStatus,
    DriverVersion, HandlerKind, IoctlKind, MAX_IOCTL_PAYLOAD_SIZE, NvHandle, NvP64, NvUuid,
};

// ---------------------------------------------------------------------------
// Minimal Zero-Dependency RFC-8259 JSON Parser (strictly safe Rust)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    fn as_obj(&self) -> &BTreeMap<String, Json> {
        match self {
            Json::Obj(m) => m,
            other => panic!("expected JSON object, got {other:?}"),
        }
    }

    fn as_arr(&self) -> &[Json] {
        match self {
            Json::Arr(v) => v,
            other => panic!("expected JSON array, got {other:?}"),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Json::Str(s) => s,
            other => panic!("expected JSON string, got {other:?}"),
        }
    }

    fn as_opt_str(&self) -> Option<&str> {
        match self {
            Json::Null => None,
            Json::Str(s) => Some(s),
            other => panic!("expected JSON string or null, got {other:?}"),
        }
    }

    fn as_u64(&self) -> u64 {
        match self {
            Json::Int(i) if *i >= 0 => *i as u64,
            other => panic!("expected non-negative JSON int, got {other:?}"),
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Json::Bool(b) => *b,
            other => panic!("expected JSON bool, got {other:?}"),
        }
    }

    fn get(&self, key: &str) -> &Json {
        self.as_obj()
            .get(key)
            .unwrap_or_else(|| panic!("missing JSON key `{key}`"))
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(input: &'a str) -> Json {
        let mut p = Self {
            bytes: input.as_bytes(),
            pos: 0,
        };
        let val = p.parse_value();
        p.skip_ws();
        assert_eq!(p.pos, p.bytes.len(), "trailing bytes after JSON document");
        val
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\n' | b'\r' | b'\t' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> u8 {
        self.skip_ws();
        self.bytes[self.pos]
    }

    fn expect(&mut self, b: u8) {
        let got = self.peek();
        assert_eq!(
            got, b,
            "JSON parse error at offset {}: expected {:?}, got {:?}",
            self.pos, b as char, got as char
        );
        self.pos += 1;
    }

    fn parse_value(&mut self) -> Json {
        match self.peek() {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => Json::Str(self.parse_str()),
            b't' => {
                assert_eq!(&self.bytes[self.pos..self.pos + 4], b"true");
                self.pos += 4;
                Json::Bool(true)
            }
            b'f' => {
                assert_eq!(&self.bytes[self.pos..self.pos + 5], b"false");
                self.pos += 5;
                Json::Bool(false)
            }
            b'n' => {
                assert_eq!(&self.bytes[self.pos..self.pos + 4], b"null");
                self.pos += 4;
                Json::Null
            }
            b'-' | b'0'..=b'9' => self.parse_int(),
            other => panic!(
                "unexpected JSON byte {:?} at offset {}",
                other as char, self.pos
            ),
        }
    }

    fn parse_obj(&mut self) -> Json {
        self.expect(b'{');
        let mut map = BTreeMap::new();
        if self.peek() == b'}' {
            self.pos += 1;
            return Json::Obj(map);
        }
        loop {
            let key = self.parse_str();
            self.expect(b':');
            let val = self.parse_value();
            map.insert(key, val);
            match self.peek() {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    break;
                }
                other => panic!(
                    "expected ',' or '}}' in JSON object, got {:?} at {}",
                    other as char, self.pos
                ),
            }
        }
        Json::Obj(map)
    }

    fn parse_arr(&mut self) -> Json {
        self.expect(b'[');
        let mut items = Vec::new();
        if self.peek() == b']' {
            self.pos += 1;
            return Json::Arr(items);
        }
        loop {
            items.push(self.parse_value());
            match self.peek() {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    break;
                }
                other => panic!(
                    "expected ',' or ']' in JSON array, got {:?} at {}",
                    other as char, self.pos
                ),
            }
        }
        Json::Arr(items)
    }

    fn parse_str(&mut self) -> String {
        self.expect(b'"');
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return out,
                b'\\' => {
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .expect("valid utf8 hex");
                            let cp = u32::from_str_radix(hex, 16).expect("valid unicode escape");
                            out.push(char::from_u32(cp).expect("valid char"));
                            self.pos += 4;
                        }
                        other => panic!("unsupported JSON escape \\{}", other as char),
                    }
                }
                _ => {
                    // Snapshot strings are ASCII, handle UTF-8 cleanly via chunk scan
                    if b < 0x80 {
                        out.push(b as char);
                    } else {
                        let start = self.pos - 1;
                        while self.pos < self.bytes.len() && self.bytes[self.pos] >= 0x80 {
                            self.pos += 1;
                        }
                        out.push_str(
                            std::str::from_utf8(&self.bytes[start..self.pos]).expect("utf8"),
                        );
                    }
                }
            }
        }
        panic!("unterminated JSON string");
    }

    fn parse_int(&mut self) -> Json {
        self.skip_ws();
        let start = self.pos;
        if self.bytes[self.pos] == b'-' {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).expect("utf8 number");
        Json::Int(s.parse::<i64>().expect("valid i64"))
    }
}

fn load_snapshot() -> Json {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/abi/spec_snapshot.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    JsonParser::parse(&text)
}

const EXPECTED_TAGS: &[&str] = &[
    "550.54.15",
    "570.133.07",
    "580.178.04",
    "580.196.11",
    "595.112.13",
    "615.78.08",
    "620.70.10",
];

const EXPECTED_SUPPORTED_VERSIONS: &[&str] = &[
    "550.54.15",
    "570.133.07",
    "580.196.11",
    "580.178.04",
    "595.112.13",
    "615.78.08",
    "615.71.09",
    "620.70.10",
];

// ---------------------------------------------------------------------------
// 1. Struct Layout Parity (size_of / align_of / offset_of! across all 6 tags)
// ---------------------------------------------------------------------------

#[test]
fn parity_generated_struct_layouts_match_clang_snapshot() {
    let snap = load_snapshot();
    assert_eq!(snap.get("schema_version").as_u64(), 1);
    assert_eq!(
        snap.get("max_ioctl_payload_size").as_u64(),
        u64::from(MAX_IOCTL_PAYLOAD_SIZE)
    );

    let targets: Vec<&str> = snap
        .get("targets_verified")
        .as_arr()
        .iter()
        .map(Json::as_str)
        .collect();
    assert_eq!(
        targets,
        vec!["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
    );

    // Index GENERATED_STRUCT_LAYOUTS by (c_name, tag)
    let mut rust_by_c_tag: HashMap<(&str, &str), &StructLayoutMeta> = HashMap::new();
    for meta in GENERATED_STRUCT_LAYOUTS {
        for &tag in meta.tags {
            let prev = rust_by_c_tag.insert((meta.c_name, tag), meta);
            assert!(
                prev.is_none(),
                "duplicate generated struct variant for ({}, {})",
                meta.c_name,
                tag
            );
        }
    }

    let releases = snap.get("releases").as_obj();
    let mut total_structs_checked = 0usize;
    let mut total_fields_checked = 0usize;

    for &tag in EXPECTED_TAGS {
        let rel = releases
            .get(tag)
            .unwrap_or_else(|| panic!("missing release `{tag}` in spec_snapshot.json"));
        let structs = rel.get("structs").as_obj();

        for (c_name, sdef) in structs {
            if !sdef.get("codegen").as_bool() {
                continue;
            }
            let meta = rust_by_c_tag.get(&(c_name.as_str(), tag)).unwrap_or_else(|| {
                panic!("codegen struct `{c_name}` in tag `{tag}` missing from GENERATED_STRUCT_LAYOUTS")
            });

            let clang_size = sdef.get("size").as_u64() as usize;
            let clang_align = sdef.get("align").as_u64() as usize;
            assert_eq!(
                meta.size, clang_size,
                "[{tag}] size_of::<{}>() != Clang sizeof({c_name})",
                meta.rust_name
            );
            assert_eq!(
                meta.align, clang_align,
                "[{tag}] align_of::<{}>() != Clang alignof({c_name})",
                meta.rust_name
            );

            let clang_fields = sdef.get("fields").as_arr();
            assert_eq!(
                meta.fields.len(),
                clang_fields.len(),
                "[{tag}] field count mismatch for `{c_name}` ({})",
                meta.rust_name
            );

            for (rf, cf) in meta.fields.iter().zip(clang_fields.iter()) {
                let cf_name = cf.get("name").as_str();
                let cf_off = cf.get("offset").as_u64() as usize;
                assert_eq!(
                    rf.c_name, cf_name,
                    "[{tag}] field order/name mismatch in `{c_name}`"
                );
                assert_eq!(
                    rf.offset, cf_off,
                    "[{tag}] offset_of!({}, {}) != Clang offsetof({c_name}, {cf_name})",
                    meta.rust_name, rf.rust_name
                );
                total_fields_checked += 1;
            }
            total_structs_checked += 1;
        }
    }

    assert!(
        total_structs_checked >= 600,
        "expected >= 600 (struct x tag) checks, got {total_structs_checked}"
    );
    assert!(
        total_fields_checked >= 3000,
        "expected >= 3000 (field x tag) checks, got {total_fields_checked}"
    );
}

#[test]
fn parity_direct_offset_of_drifted_structs() {
    // Explicit Rust offset_of! / size_of / align_of spot checks for key real ABI drifts across 550..620

    // 1. NV_CHANNEL_ALLOC_PARAMS: 360 (550) -> 368 (570..595) -> 376 (615..620, mid-struct insert!)
    assert_eq!(size_of::<NvChannelAllocParams>(), 360);
    assert_eq!(size_of::<NvChannelAllocParamsV570>(), 368);
    assert_eq!(size_of::<NvChannelAllocParamsV615>(), 376);
    assert_eq!(offset_of!(NvChannelAllocParams, h_userd_memory), 32);
    assert_eq!(offset_of!(NvChannelAllocParamsV570, tpc_config_id), 360);
    assert_eq!(offset_of!(NvChannelAllocParamsV615, h_handle_va_space), 32);
    assert_eq!(offset_of!(NvChannelAllocParamsV615, h_userd_memory), 36);
    assert_eq!(offset_of!(NvChannelAllocParamsV615, userd_offset), 72);
    assert_eq!(offset_of!(NvChannelAllocParamsV615, tpc_config_id), 368);

    // 2. NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS: 20 (550..595) -> 28 (615) -> 32 (620)
    assert_eq!(size_of::<NvChannelGroupAllocationParameters>(), 20);
    assert_eq!(size_of::<NvChannelGroupAllocationParametersV615>(), 28);
    assert_eq!(size_of::<NvChannelGroupAllocationParametersV620>(), 32);
    assert_eq!(
        offset_of!(NvChannelGroupAllocationParametersV615, internal_flags),
        24
    );
    assert_eq!(
        offset_of!(NvChannelGroupAllocationParametersV620, internal_flags),
        28
    );

    // 3. NV_CTXSHARE_ALLOCATION_PARAMETERS: 12 (550..615) -> 16 (620)
    assert_eq!(size_of::<NvCtxshareAllocationParameters>(), 12);
    assert_eq!(size_of::<NvCtxshareAllocationParametersV620>(), 16);

    // 4. NVOS46_PARAMETERS: 56 (550..570) -> 64 (580..620)
    assert_eq!(size_of::<Nvos46Parameters>(), 56);
    assert_eq!(size_of::<Nvos46ParametersV580>(), 64);
    assert_eq!(offset_of!(Nvos46Parameters, dma_offset), 40);
    assert_eq!(offset_of!(Nvos46ParametersV580, flags2), 36);
    assert_eq!(offset_of!(Nvos46ParametersV580, kind_override), 40);
    assert_eq!(offset_of!(Nvos46ParametersV580, dma_offset), 48);

    // 5. NV_VASPACE_ALLOCATION_PARAMETERS: 48 (550..570) -> 56 (580..620)
    assert_eq!(size_of::<NvVaspaceAllocationParameters>(), 48);
    assert_eq!(size_of::<NvVaspaceAllocationParametersV580>(), 56);
    assert_eq!(offset_of!(NvVaspaceAllocationParametersV580, pasid), 48);

    // 6. NV00FD_ALLOCATION_PARAMETERS: size 80 across all tags, but page_size u32->u64 in 595+!
    assert_eq!(size_of::<Nv00fdAllocationParameters>(), 80);
    assert_eq!(size_of::<Nv00fdAllocationParametersV595>(), 80);
    assert_eq!(offset_of!(Nv00fdAllocationParameters, alloc_flags), 60);
    assert_eq!(offset_of!(Nv00fdAllocationParametersV595, alloc_flags), 64);
    assert_eq!(offset_of!(Nv00fdAllocationParametersV595, p_os_event), 72);

    // 7. NV503B_ALLOC_PARAMETERS: 72 (550..580) -> 88 (595..620)
    assert_eq!(size_of::<Nv503bAllocParameters>(), 72);
    assert_eq!(size_of::<Nv503bAllocParametersV595>(), 88);

    // 8. nv_ioctl_export_to_dma_buf_fd_t: 2600 (550) -> 2608 (570) -> 2608 (580+, bAllowMmap at 33)
    assert_eq!(size_of::<NvIoctlExportToDmaBufFd>(), 2600);
    assert_eq!(size_of::<NvIoctlExportToDmaBufFdV570>(), 2608);
    assert_eq!(size_of::<NvIoctlExportToDmaBufFdV580>(), 2608);
    assert_eq!(offset_of!(NvIoctlExportToDmaBufFd, handles), 32);
    assert_eq!(offset_of!(NvIoctlExportToDmaBufFdV570, mapping_type), 32);
    assert_eq!(offset_of!(NvIoctlExportToDmaBufFdV580, b_allow_mmap), 33);
    assert_eq!(offset_of!(NvIoctlExportToDmaBufFdV580, handles), 36);

    // 9. UVM shrinks in 595+: UVM_UNREGISTER_CHANNEL (28->12) and UVM_FREE (24->16)
    assert_eq!(size_of::<UvmUnregisterChannelParams>(), 28);
    assert_eq!(size_of::<UvmUnregisterChannelParamsV595>(), 12);
    assert_eq!(size_of::<UvmFreeParams>(), 24);
    assert_eq!(size_of::<UvmFreeParamsV595>(), 16);

    // 10. NV2080_CTRL_GPU_GET_INFO_V2_PARAMS: 4 distinct sizes across 550->620!
    assert_eq!(size_of::<Nv2080CtrlGpuGetInfoV2Params>(), 524);
    assert_eq!(size_of::<Nv2080CtrlGpuGetInfoV2ParamsV580>(), 564);
    assert_eq!(size_of::<Nv2080CtrlGpuGetInfoV2ParamsV615>(), 580);
    assert_eq!(size_of::<Nv2080CtrlGpuGetInfoV2ParamsV620>(), 588);

    // 11. NV2080_CTRL_GPU_GET_NAME_STRING_PARAMS: 132 (550..580) -> 68 (595..620)
    assert_eq!(size_of::<Nv2080CtrlGpuGetNameStringParams>(), 132);
    assert_eq!(size_of::<Nv2080CtrlGpuGetNameStringParamsV595>(), 68);

    // 12. MIG GI/CI allocation structs
    assert_eq!(size_of::<Nvc637AllocationParameters>(), 16);
    assert_eq!(align_of::<Nvc637AllocationParameters>(), 8);
    assert_eq!(offset_of!(Nvc637AllocationParameters, cap_descriptor), 0);
    assert_eq!(offset_of!(Nvc637AllocationParameters, swizz_id), 8);
    assert_eq!(size_of::<Nvc638AllocationParameters>(), 16);
    assert_eq!(align_of::<Nvc638AllocationParameters>(), 8);
    assert_eq!(offset_of!(Nvc638AllocationParameters, exec_partition_id), 8);
}

// ---------------------------------------------------------------------------
// 2. Command Number, Caps, HandlerKind & Table Parity across all 6 Releases
// ---------------------------------------------------------------------------

fn parse_caps_expr(expr: &str) -> DriverCapabilities {
    let mut caps = DriverCapabilities::NONE;
    for part in expr.split('|') {
        caps |= match part.trim() {
            "COMPUTE" => DriverCapabilities::COMPUTE,
            "UTILITY" => DriverCapabilities::UTILITY,
            "GRAPHICS" => DriverCapabilities::GRAPHICS,
            "VIDEO" => DriverCapabilities::VIDEO,
            "PROFILING" => DriverCapabilities::PROFILING,
            "FABRIC_IMEX" => DriverCapabilities::FABRIC_IMEX,
            "MIG" => DriverCapabilities::MIG,
            "RDMA" => DriverCapabilities::RDMA,
            "ALL" => DriverCapabilities::ALL,
            other => panic!("unexpected capability token `{other}` in snapshot"),
        };
    }
    caps
}

fn parse_handler_kind(name: &str) -> HandlerKind {
    match name {
        "FrontendBytes" => HandlerKind::FrontendBytes,
        "FrontendXfer" => HandlerKind::FrontendXfer,
        "FrontendRegisterFd" => HandlerKind::FrontendRegisterFd,
        "FrontendHasFd" => HandlerKind::FrontendHasFd,
        "FrontendExportDmaBuf" => HandlerKind::FrontendExportDmaBuf,
        "FrontendNumaInfo" => HandlerKind::FrontendNumaInfo,
        "RmAlloc" => HandlerKind::RmAlloc,
        "RmAllocMemory" => HandlerKind::RmAllocMemory,
        "RmAllocContextDma2" => HandlerKind::RmAllocContextDma2,
        "RmFree" => HandlerKind::RmFree,
        "RmControl" => HandlerKind::RmControl,
        "RmDupObject" => HandlerKind::RmDupObject,
        "RmIdleChannels" => HandlerKind::RmIdleChannels,
        "RmVidHeapControl" => HandlerKind::RmVidHeapControl,
        "RmMapMemory" => HandlerKind::RmMapMemory,
        "RmUnmapMemory" => HandlerKind::RmUnmapMemory,
        "RmUpdateDeviceMappingInfo" => HandlerKind::RmUpdateDeviceMappingInfo,
        "RmGetEventData" => HandlerKind::RmGetEventData,
        "RmAllocRootClient" => HandlerKind::RmAllocRootClient,
        "RmAllocDevice" => HandlerKind::RmAllocDevice,
        "RmAllocSubdevice" => HandlerKind::RmAllocSubdevice,
        "RmAllocMemoryParams" => HandlerKind::RmAllocMemoryParams,
        "RmAllocEventOsEvent" => HandlerKind::RmAllocEventOsEvent,
        "RmAllocEventBuffer" => HandlerKind::RmAllocEventBuffer,
        "RmAllocChannelGpfifo" => HandlerKind::RmAllocChannelGpfifo,
        "RmAllocChannelGroup" => HandlerKind::RmAllocChannelGroup,
        "RmAllocContextShare" => HandlerKind::RmAllocContextShare,
        "RmAllocVaspace" => HandlerKind::RmAllocVaspace,
        "RmAllocImexSession" => HandlerKind::RmAllocImexSession,
        "RmAllocMulticastFabric" => HandlerKind::RmAllocMulticastFabric,
        "RmAllocMigPartition" => HandlerKind::RmAllocMigPartition,
        "RmAllocMigExecPartition" => HandlerKind::RmAllocMigExecPartition,
        "RmControlHasEmbeddedPtr" => HandlerKind::RmControlHasEmbeddedPtr,
        "RmControlHasInfoList" => HandlerKind::RmControlHasInfoList,
        "RmControlHasFrontendFd" => HandlerKind::RmControlHasFrontendFd,
        "RmControlGetBuildVersion" => HandlerKind::RmControlGetBuildVersion,
        "RmControlGetP2pCaps" => HandlerKind::RmControlGetP2pCaps,
        "RmControlFifoDisableChannels" => HandlerKind::RmControlFifoDisableChannels,
        "RmControlExecRegOps" => HandlerKind::RmControlExecRegOps,
        "RmControlMemacctGetLimits" => HandlerKind::RmControlMemacctGetLimits,
        "UvmInitialize" => HandlerKind::UvmInitialize,
        "UvmNoParams" => HandlerKind::UvmNoParams,
        "UvmHasFrontendFd" => HandlerKind::UvmHasFrontendFd,
        "UvmHasUuid" => HandlerKind::UvmHasUuid,
        "UvmMmInitialize" => HandlerKind::UvmMmInitialize,
        other => panic!("unexpected handler `{other}` in snapshot"),
    }
}

fn assert_kind_matches_snapshot(actual: IoctlKind, item: &Json) {
    if item.get("kind").as_str() == "Simple" {
        assert_eq!(
            actual,
            IoctlKind::Simple {
                size: item.get("size").as_u64() as u32
            }
        );
    } else {
        let hname = item
            .get("handler")
            .as_opt_str()
            .expect("Custom command must record handler name");
        assert_eq!(actual, IoctlKind::Custom(parse_handler_kind(hname)));
    }
}

#[test]
fn parity_all_command_numbers_and_tables_match_clang_snapshot() {
    let snap = load_snapshot();
    let releases = snap.get("releases").as_obj();

    // Verify SUPPORTED_VERSIONS matches expected profiles + zero-drift verified aliases
    let supported_strs: Vec<String> = DriverAbi::supported_versions()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(supported_strs, EXPECTED_SUPPORTED_VERSIONS);

    // Every Supported version-tree alias must carry a zero-drift proof in spec_snapshot.json
    let verified_aliases = snap.get("verified_aliases").as_obj();
    for node in snap.get("version_tree").as_arr() {
        let ver = node.get("version").as_str();
        let profile_tag = node.get("profile_tag").as_str();
        if node.get("status").as_str() == "Supported" && ver != profile_tag {
            let proof = verified_aliases
                .get(ver)
                .unwrap_or_else(|| panic!("Supported alias `{ver}` missing from verified_aliases"));
            assert_eq!(proof.get("profile_tag").as_str(), profile_tag);
            assert_eq!(proof.get("drifted_structs").as_u64(), 0);
            assert_eq!(proof.get("drifted_constants").as_u64(), 0);
            assert!(proof.get("exact_release_match").as_bool());
            let alias_targets: Vec<&str> = proof
                .get("targets_verified")
                .as_arr()
                .iter()
                .map(Json::as_str)
                .collect();
            assert_eq!(
                alias_targets,
                vec!["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
            );
        }
    }

    for &tag in EXPECTED_TAGS {
        let ver = DriverVersion::parse(tag).expect("valid version tag");
        let abi = DriverAbi::for_version(ver, false).expect("supported version must resolve");
        let rel = releases.get(tag).expect("release in snapshot");
        let tables = rel.get("tables");

        // Frontend escapes
        let snap_fe = tables.get("frontend").as_arr();
        assert_eq!(abi.all_frontend_ioctls().len(), snap_fe.len());
        for (idx, item) in snap_fe.iter().enumerate() {
            let nr = item.get("number").as_u64() as u32;
            let spec = abi
                .frontend_ioctl(nr)
                .unwrap_or_else(|| panic!("[{tag}] missing frontend ioctl 0x{nr:x}"));
            assert_eq!(spec, &abi.all_frontend_ioctls()[idx]);
            assert_eq!(spec.name(), item.get("name").as_str());
            assert_eq!(spec.struct_name(), item.get("struct_name").as_opt_str());
            assert_eq!(spec.max_payload, item.get("max_payload").as_u64() as u32);
            assert_eq!(
                spec.required_caps,
                parse_caps_expr(item.get("caps").as_str())
            );
            assert_kind_matches_snapshot(spec.kind, item);
        }

        // RM allocation classes
        let snap_alloc = tables.get("rm_alloc").as_arr();
        assert_eq!(abi.all_rm_allocs().len(), snap_alloc.len());
        for (idx, item) in snap_alloc.iter().enumerate() {
            let cid = ClassId::new(item.get("number").as_u64() as u32);
            let spec = abi
                .rm_alloc(cid)
                .unwrap_or_else(|| panic!("[{tag}] missing rm_alloc class {cid}"));
            assert_eq!(spec, &abi.all_rm_allocs()[idx]);
            assert_eq!(spec.name(), item.get("name").as_str());
            assert_eq!(spec.struct_name(), item.get("struct_name").as_opt_str());
            assert_eq!(spec.max_payload, item.get("max_payload").as_u64() as u32);
            assert_eq!(
                spec.required_caps,
                parse_caps_expr(item.get("caps").as_str())
            );
            assert_kind_matches_snapshot(spec.kind, item);
        }

        // RM control commands
        let snap_ctrl = tables.get("rm_control").as_arr();
        assert_eq!(abi.all_rm_controls().len(), snap_ctrl.len());
        for (idx, item) in snap_ctrl.iter().enumerate() {
            let cmd = item.get("number").as_u64() as u32;
            let spec = abi
                .rm_control(cmd)
                .unwrap_or_else(|| panic!("[{tag}] missing rm_control cmd 0x{cmd:x}"));
            assert_eq!(spec, &abi.all_rm_controls()[idx]);
            assert_eq!(spec.name(), item.get("name").as_str());
            assert_eq!(spec.struct_name(), item.get("struct_name").as_opt_str());
            assert_eq!(spec.max_payload, item.get("max_payload").as_u64() as u32);
            assert_eq!(
                spec.required_caps,
                parse_caps_expr(item.get("caps").as_str())
            );
            assert_kind_matches_snapshot(spec.kind, item);
        }

        // UVM ioctls
        let snap_uvm = tables.get("uvm").as_arr();
        assert_eq!(abi.all_uvm_ioctls().len(), snap_uvm.len());
        for (idx, item) in snap_uvm.iter().enumerate() {
            let cmd = item.get("number").as_u64() as u32;
            let spec = abi
                .uvm_ioctl(cmd)
                .unwrap_or_else(|| panic!("[{tag}] missing uvm_ioctl cmd 0x{cmd:x}"));
            assert_eq!(spec, &abi.all_uvm_ioctls()[idx]);
            assert_eq!(spec.name(), item.get("name").as_str());
            assert_eq!(spec.struct_name(), item.get("struct_name").as_opt_str());
            assert_eq!(spec.max_payload, item.get("max_payload").as_u64() as u32);
            assert_eq!(
                spec.required_caps,
                parse_caps_expr(item.get("caps").as_str())
            );
            assert_kind_matches_snapshot(spec.kind, item);
        }
    }

    // Spot-check key constants against 620.70.10 snapshot
    let c620 = releases.get("620.70.10").unwrap().get("constants");
    assert_eq!(NV_IOCTL_MAGIC, c620.get("NV_IOCTL_MAGIC").as_u64() as u32);
    assert_eq!(
        NV_ESC_RM_CONTROL,
        c620.get("NV_ESC_RM_CONTROL").as_u64() as u32
    );
    assert_eq!(NV_ESC_RM_ALLOC, c620.get("NV_ESC_RM_ALLOC").as_u64() as u32);
    assert_eq!(
        AMPERE_SMC_PARTITION_REF.raw(),
        c620.get("AMPERE_SMC_PARTITION_REF").as_u64() as u32
    );
    assert_eq!(
        AMPERE_SMC_EXEC_PARTITION_REF.raw(),
        c620.get("AMPERE_SMC_EXEC_PARTITION_REF").as_u64() as u32
    );
    assert_eq!(UVM_INITIALIZE, c620.get("UVM_INITIALIZE").as_u64() as u32);
    assert_eq!(
        UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE,
        c620.get("UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE")
            .as_u64()
    );
    // Versioned control command number shift verified directly against 570 vs 580 headers
    let c570 = releases.get("570.133.07").unwrap().get("constants");
    let c580 = releases.get("580.196.11").unwrap().get("constants");
    assert_eq!(
        NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V570,
        c570.get("NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS")
            .as_u64() as u32
    );
    assert_eq!(
        NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V580,
        c580.get("NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS")
            .as_u64() as u32
    );
    assert_ne!(
        NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V570,
        NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V580
    );
}

// ---------------------------------------------------------------------------
// 3. Simple-Ioctl Pointer / NvP64 / FD Audit (Zero Violations + Positive Proof)
// ---------------------------------------------------------------------------

#[test]
fn audit_simple_ioctls_contain_no_pointers_or_fds() {
    let snap = load_snapshot();
    let releases = snap.get("releases").as_obj();
    let mut simple_checked = 0usize;

    for &tag in EXPECTED_TAGS {
        let ver = DriverVersion::parse(tag).unwrap();
        let abi = DriverAbi::for_version(ver, false).unwrap();
        let structs = releases.get(tag).unwrap().get("structs").as_obj();

        let mut verify_simple = |name: &str, struct_name: Option<&str>, kind: IoctlKind| {
            if let IoctlKind::Simple { size } = kind {
                if let Some(sname) = struct_name {
                    let sdef = structs
                        .get(sname)
                        .unwrap_or_else(|| panic!("[{tag}] missing struct `{sname}` for `{name}`"));
                    let audit = sdef.get("audit");
                    assert!(
                        !audit.get("has_nvp64").as_bool(),
                        "[{tag}] Simple command `{name}` ({sname}) contains NvP64!"
                    );
                    assert!(
                        !audit.get("has_pointer").as_bool(),
                        "[{tag}] Simple command `{name}` ({sname}) contains C pointer!"
                    );
                    assert!(
                        !audit.get("has_fd_field").as_bool(),
                        "[{tag}] Simple command `{name}` ({sname}) contains *fd field!"
                    );
                    assert!(
                        !audit.get("has_flexible_array").as_bool(),
                        "[{tag}] Simple command `{name}` ({sname}) contains flexible array!"
                    );
                    assert!(
                        !audit.get("has_unresolved_record").as_bool(),
                        "[{tag}] Simple command `{name}` ({sname}) contains unresolved record!"
                    );
                    assert!(
                        audit.get("is_simple_safe").as_bool(),
                        "[{tag}] Simple command `{name}` ({sname}) failed audit: {:?}",
                        audit.get("flagged_fields")
                    );
                    assert_eq!(size as u64, sdef.get("size").as_u64());
                } else {
                    assert_eq!(size, 0);
                }
                simple_checked += 1;
            }
        };

        for spec in abi.all_frontend_ioctls() {
            verify_simple(spec.name(), spec.struct_name(), spec.kind);
        }
        for spec in abi.all_rm_allocs() {
            verify_simple(spec.name(), spec.struct_name(), spec.kind);
        }
        for spec in abi.all_rm_controls() {
            verify_simple(spec.name(), spec.struct_name(), spec.kind);
        }
        for spec in abi.all_uvm_ioctls() {
            verify_simple(spec.name(), spec.struct_name(), spec.kind);
        }

        // Positive audit proof: verify structs containing NvP64 or *fd ARE caught by the extractor
        for &(c_struct, expected_flag) in &[
            ("NVOS54_PARAMETERS", "has_nvp64"),
            ("NVOS64_PARAMETERS", "has_nvp64"),
            ("NVOS34_PARAMETERS", "has_nvp64"),
            ("NVOS56_PARAMETERS", "has_nvp64"),
            ("NV_MEMORY_ALLOCATION_PARAMS", "has_nvp64"),
            ("NV0005_ALLOC_PARAMETERS", "has_nvp64"),
            ("NV00FD_ALLOCATION_PARAMETERS", "has_nvp64"),
            ("nv_ioctl_register_fd_t", "has_fd_field"),
            ("nv_ioctl_export_to_dma_buf_fd_t", "has_fd_field"),
            ("UVM_REGISTER_GPU_PARAMS", "has_fd_field"),
            ("UVM_MAP_EXTERNAL_ALLOCATION_PARAMS", "has_fd_field"),
            ("UVM_MM_INITIALIZE_PARAMS", "has_fd_field"),
        ] {
            let audit = structs.get(c_struct).unwrap().get("audit");
            assert!(
                audit.get(expected_flag).as_bool(),
                "[{tag}] audit failed to detect {expected_flag} on `{c_struct}`"
            );
            assert!(
                !audit.get("is_simple_safe").as_bool(),
                "[{tag}] `{c_struct}` must not be marked is_simple_safe"
            );
        }
    }

    assert!(
        simple_checked >= 1200,
        "expected >= 1200 Simple specs audited across 6 versions, got {simple_checked}"
    );
}

// ---------------------------------------------------------------------------
// 4. Capability Segmentation
// ---------------------------------------------------------------------------

#[test]
fn capability_segmentation_enforced() {
    let abi = DriverAbi::for_version(DriverVersion::new(620, 70, 10), false).unwrap();
    let default_caps = DriverCapabilities::DEFAULT; // COMPUTE | UTILITY

    // Allowed under COMPUTE | UTILITY
    assert!(
        abi.check_frontend_ioctl(
            NV_ESC_RM_CONTROL,
            default_caps,
            Nvos54Parameters::SIZE as u32
        )
        .is_ok()
    );
    assert!(
        abi.check_rm_alloc(
            BLACKWELL_COMPUTE_A,
            default_caps,
            NvGrAllocationParameters::SIZE as u32,
        )
        .is_ok()
    );
    assert!(
        abi.check_rm_control(
            NV2080_CTRL_CMD_GPU_GET_INFO_V2,
            default_caps,
            Nv2080CtrlGpuGetInfoV2ParamsV620::SIZE as u32,
        )
        .is_ok()
    );
    assert!(
        abi.check_uvm_ioctl(
            UVM_INITIALIZE,
            default_caps,
            UvmInitializeParams::SIZE as u32
        )
        .is_ok()
    );

    // Graphics-only commands denied under COMPUTE | UTILITY, allowed with GRAPHICS
    assert!(matches!(
        abi.check_frontend_ioctl(
            NV_ESC_RM_IDLE_CHANNELS,
            default_caps,
            Nvos30Parameters::SIZE as u32,
        ),
        Err(AbiError::CapabilityDenied {
            required,
            ..
        }) if required == DriverCapabilities::GRAPHICS
    ));
    assert!(
        abi.check_frontend_ioctl(
            NV_ESC_RM_IDLE_CHANNELS,
            default_caps | DriverCapabilities::GRAPHICS,
            Nvos30Parameters::SIZE as u32,
        )
        .is_ok()
    );
    assert!(matches!(
        abi.check_rm_alloc(
            AMPERE_A,
            default_caps,
            NvGrAllocationParameters::SIZE as u32
        ),
        Err(AbiError::CapabilityDenied { .. })
    ));

    // Graphics | Video commands denied under DEFAULT, allowed with either GRAPHICS or VIDEO
    assert!(matches!(
        abi.check_frontend_ioctl(
            NV_ESC_RM_MAP_MEMORY_DMA,
            default_caps,
            Nvos46ParametersV580::SIZE as u32,
        ),
        Err(AbiError::CapabilityDenied { .. })
    ));
    assert!(
        abi.check_frontend_ioctl(
            NV_ESC_RM_MAP_MEMORY_DMA,
            DriverCapabilities::VIDEO,
            Nvos46ParametersV580::SIZE as u32,
        )
        .is_ok()
    );

    // Video-only commands denied under DEFAULT + GRAPHICS, allowed with VIDEO
    assert!(matches!(
        abi.check_rm_alloc(
            NVC9B0_VIDEO_DECODER,
            default_caps | DriverCapabilities::GRAPHICS,
            12
        ),
        Err(AbiError::CapabilityDenied { .. })
    ));
    assert!(
        abi.check_rm_alloc(NVC9B0_VIDEO_DECODER, DriverCapabilities::VIDEO, 12)
            .is_ok()
    );
    assert!(matches!(
        abi.check_uvm_ioctl(UVM_PAGEABLE_MEM_ACCESS_ON_GPU, default_caps, 24),
        Err(AbiError::CapabilityDenied { .. })
    ));
    assert!(
        abi.check_uvm_ioctl(
            UVM_PAGEABLE_MEM_ACCESS_ON_GPU,
            DriverCapabilities::VIDEO,
            24
        )
        .is_ok()
    );

    // MIG alloc classes & controls require MIG explicitly (denied even under ALL_UNPRIVILEGED)
    for mig_class in [AMPERE_SMC_PARTITION_REF, AMPERE_SMC_EXEC_PARTITION_REF] {
        assert!(matches!(
            abi.check_rm_alloc(mig_class, DriverCapabilities::ALL_UNPRIVILEGED, 16),
            Err(AbiError::CapabilityDenied { required, .. }) if required == DriverCapabilities::MIG
        ));
        let spec = abi
            .check_rm_alloc(mig_class, default_caps | DriverCapabilities::MIG, 16)
            .expect("MIG class allowed when MIG cap enabled");
        assert!(matches!(
            spec.kind,
            IoctlKind::Custom(
                HandlerKind::RmAllocMigPartition | HandlerKind::RmAllocMigExecPartition
            )
        ));
    }
    assert!(matches!(
        abi.check_rm_control(
            NVC637_CTRL_CMD_EXEC_PARTITIONS_GET,
            DriverCapabilities::ALL_UNPRIVILEGED,
            484,
        ),
        Err(AbiError::CapabilityDenied { required, .. }) if required == DriverCapabilities::MIG
    ));
    assert!(
        abi.check_rm_control(
            NVC637_CTRL_CMD_EXEC_PARTITIONS_GET,
            DriverCapabilities::MIG,
            484,
        )
        .is_ok()
    );

    // Profiling, Fabric IMEX, and RDMA require their explicit privileged flags
    assert!(matches!(
        abi.check_rm_control(NV2080_CTRL_CMD_GPU_EXEC_REG_OPS, DriverCapabilities::ALL_UNPRIVILEGED, 48),
        Err(AbiError::CapabilityDenied { required, .. }) if required == DriverCapabilities::PROFILING
    ));
    assert!(matches!(
        abi.check_rm_alloc(NV_IMEX_SESSION, DriverCapabilities::ALL_UNPRIVILEGED, 32),
        Err(AbiError::CapabilityDenied { required, .. }) if required == DriverCapabilities::FABRIC_IMEX
    ));
    assert!(matches!(
        abi.check_frontend_ioctl(
            NV_ESC_EXPORT_TO_DMABUF_FD,
            DriverCapabilities::ALL_UNPRIVILEGED,
            NvIoctlExportToDmaBufFdV580::SIZE as u32,
        ),
        Err(AbiError::CapabilityDenied { required, .. }) if required == DriverCapabilities::RDMA
    ));
}

// ---------------------------------------------------------------------------
// 5. Version-Tree Inheritance, Real Deltas & Qualification Policy
// ---------------------------------------------------------------------------

#[test]
fn version_tree_inheritance_and_qualification_policy() {
    let v550 = DriverVersion::new(550, 54, 15);
    let v570 = DriverVersion::new(570, 133, 7);
    let v570_unqual = DriverVersion::new(570, 172, 8);
    let v580_178 = DriverVersion::new(580, 178, 4);
    let v580 = DriverVersion::new(580, 196, 11);
    let v595 = DriverVersion::new(595, 112, 13);
    let v615 = DriverVersion::new(615, 78, 8);
    let v615_71 = DriverVersion::new(615, 71, 9);
    let v620_unqual = DriverVersion::new(620, 51, 0);
    let v620 = DriverVersion::new(620, 70, 10);
    let unknown = DriverVersion::new(535, 104, 5);

    // Qualification statuses
    assert_eq!(
        DriverAbi::support_status(v550),
        DriverSupportStatus::Supported
    );
    assert_eq!(
        DriverAbi::support_status(v580_178),
        DriverSupportStatus::Supported
    );
    assert_eq!(
        DriverAbi::support_status(v615_71),
        DriverSupportStatus::Supported
    );
    assert_eq!(
        DriverAbi::support_status(v620),
        DriverSupportStatus::Supported
    );
    assert_eq!(
        DriverAbi::support_status(v570_unqual),
        DriverSupportStatus::Unqualified
    );
    assert_eq!(
        DriverAbi::support_status(v620_unqual),
        DriverSupportStatus::Unqualified
    );
    assert_eq!(
        DriverAbi::support_status(unknown),
        DriverSupportStatus::Unknown
    );

    // Unknown drivers ALWAYS rejected (even with allow_unqualified=true)
    assert_eq!(
        DriverAbi::for_version(unknown, false),
        Err(AbiError::UnsupportedDriver(unknown))
    );
    assert_eq!(
        DriverAbi::for_version(unknown, true),
        Err(AbiError::UnsupportedDriver(unknown))
    );

    // Unqualified drivers rejected unless opted in, and inherit parent ABI identically
    assert_eq!(
        DriverAbi::for_version(v570_unqual, false),
        Err(AbiError::UnqualifiedDriver(v570_unqual))
    );
    let abi_570 = DriverAbi::for_version(v570, false).unwrap();
    let abi_570_u = DriverAbi::for_version(v570_unqual, true).unwrap();
    assert_eq!(abi_570_u.parent_version(), Some(v570));
    assert_eq!(abi_570_u.all_rm_controls(), abi_570.all_rm_controls());
    assert_eq!(abi_570_u.all_rm_allocs(), abi_570.all_rm_allocs());

    assert_eq!(
        DriverAbi::for_version(v620_unqual, false),
        Err(AbiError::UnqualifiedDriver(v620_unqual))
    );
    let abi_615 = DriverAbi::for_version(v615, false).unwrap();
    let abi_615_71 = DriverAbi::for_version(v615_71, false).unwrap();
    assert_eq!(abi_615_71.status(), DriverSupportStatus::Supported);
    assert_eq!(abi_615_71.profile(), AbiProfile::R615);
    assert_eq!(abi_615_71.parent_version(), Some(v615));
    assert_eq!(
        abi_615_71.all_frontend_ioctls(),
        abi_615.all_frontend_ioctls()
    );
    assert_eq!(abi_615_71.all_rm_allocs(), abi_615.all_rm_allocs());
    assert_eq!(abi_615_71.all_rm_controls(), abi_615.all_rm_controls());
    assert_eq!(abi_615_71.all_uvm_ioctls(), abi_615.all_uvm_ioctls());

    let abi_620_u = DriverAbi::for_version(v620_unqual, true).unwrap();
    assert_eq!(abi_620_u.parent_version(), Some(v615));
    assert_eq!(abi_620_u.all_rm_allocs(), abi_615.all_rm_allocs());

    // Verify full ancestry walk up to R550 root
    assert_eq!(
        DriverAbi::version_ancestry(v620),
        Some(vec![v620, v615, v595, v580, v570, v550])
    );
    assert_eq!(
        DriverAbi::version_ancestry(v615_71),
        Some(vec![v615_71, v615, v595, v580, v570, v550])
    );
    assert_eq!(
        DriverAbi::version_ancestry(v580_178),
        Some(vec![v580_178, v580, v570, v550])
    );
    assert_eq!(
        DriverAbi::version_ancestry(v570_unqual),
        Some(vec![v570_unqual, v570, v550])
    );
    assert_eq!(DriverAbi::version_ancestry(unknown), None);

    // Same-major fallback in callers (e.g. rvisor-worker) picks the first Supported
    // version for a major branch; 580.196.11 stays primary ahead of 580.178.04.
    assert_eq!(
        DriverAbi::supported_versions()
            .iter()
            .find(|v| v.major == 580)
            .copied(),
        Some(v580)
    );

    // Verify real cross-release ABI deltas across 550 -> 570 -> 580.178 / 580.196 -> 595 -> 615 -> 620
    let abi_550 = DriverAbi::for_version(v550, false).unwrap();
    let abi_580_178 = DriverAbi::for_version(v580_178, false).unwrap();
    let abi_580 = DriverAbi::for_version(v580, false).unwrap();
    let abi_595 = DriverAbi::for_version(v595, false).unwrap();
    let abi_620 = DriverAbi::for_version(v620, false).unwrap();

    assert_eq!(abi_580_178.profile(), AbiProfile::R580Dot178);
    assert_eq!(abi_580_178.parent_version(), Some(v580));
    assert_eq!(abi_580.profile(), AbiProfile::R580);
    assert_eq!(abi_580.parent_version(), Some(v570));

    // 550 -> 570: Blackwell classes appear; ECC_GET_ECI_COUNTERS replaced by ECC_GET_VOLATILE_COUNTS at 0x20803401
    assert!(abi_550.rm_alloc(BLACKWELL_COMPUTE_A).is_none());
    assert!(abi_570.rm_alloc(BLACKWELL_COMPUTE_A).is_some());
    assert_eq!(
        abi_550.rm_control(0x2080_3401).unwrap().name(),
        "NV2080_CTRL_CMD_ECC_GET_ECI_COUNTERS"
    );
    assert_eq!(
        abi_570.rm_control(0x2080_3401).unwrap().name(),
        "NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS"
    );

    // 570 -> 580.178 -> 580.196: NVOS46 grows 56 -> 64 in 580.178; BUS_GET_PCI_INFO_V2 added in 580.196
    assert_eq!(
        abi_570
            .frontend_ioctl(NV_ESC_RM_MAP_MEMORY_DMA)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 56 }
    );
    assert_eq!(
        abi_580_178
            .frontend_ioctl(NV_ESC_RM_MAP_MEMORY_DMA)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 64 }
    );
    assert_eq!(
        abi_580
            .frontend_ioctl(NV_ESC_RM_MAP_MEMORY_DMA)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 64 }
    );
    assert!(
        abi_570
            .rm_control(NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2)
            .is_none()
    );
    assert!(
        abi_580_178
            .rm_control(NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2)
            .is_none()
    );
    assert!(
        abi_580
            .rm_control(NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2)
            .is_some()
    );

    // 580 -> 595: UVM_FREE shrinks 24 -> 16; UVM_UNREGISTER_CHANNEL shrinks 28 -> 12; NAME_STRING 132 -> 68
    assert_eq!(
        abi_580.uvm_ioctl(UVM_FREE).unwrap().kind,
        IoctlKind::Simple { size: 24 }
    );
    assert_eq!(
        abi_595.uvm_ioctl(UVM_FREE).unwrap().kind,
        IoctlKind::Simple { size: 16 }
    );
    // 28 B carries the GPU UUID (checked by the proxy); 12 B does not.
    let unreg_580 = abi_580.uvm_ioctl(UVM_UNREGISTER_CHANNEL).unwrap();
    assert_eq!(
        (unreg_580.kind, unreg_580.max_payload),
        (IoctlKind::Custom(HandlerKind::UvmHasUuid), 28)
    );
    assert_eq!(
        abi_595.uvm_ioctl(UVM_UNREGISTER_CHANNEL).unwrap().kind,
        IoctlKind::Simple { size: 12 }
    );
    assert_eq!(
        abi_580
            .rm_control(NV2080_CTRL_CMD_GPU_GET_NAME_STRING)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 132 }
    );
    assert_eq!(
        abi_595
            .rm_control(NV2080_CTRL_CMD_GPU_GET_NAME_STRING)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 68 }
    );

    // 595 -> 615: UVM range group ioctls removed; channel alloc grows 368 -> 376
    assert!(abi_595.uvm_ioctl(UVM_CREATE_RANGE_GROUP).is_some());
    assert!(abi_615.uvm_ioctl(UVM_CREATE_RANGE_GROUP).is_none());
    assert!(abi_615.uvm_ioctl(UVM_DESTROY_RANGE_GROUP).is_none());
    assert!(abi_615.uvm_ioctl(UVM_SET_RANGE_GROUP).is_none());
    assert!(abi_615.uvm_ioctl(UVM_MIGRATE_RANGE_GROUP).is_none());
    assert_eq!(
        abi_595
            .rm_alloc(HOPPER_CHANNEL_GPFIFO_A)
            .unwrap()
            .max_payload,
        368
    );
    assert_eq!(
        abi_615
            .rm_alloc(HOPPER_CHANNEL_GPFIFO_A)
            .unwrap()
            .max_payload,
        376
    );

    // 615 -> 620: GPU_GET_INFO_V2 grows 580 -> 588; CTXSHARE grows 12 -> 16; CHANNEL_GROUP grows 28 -> 32
    assert_eq!(
        abi_615
            .rm_control(NV2080_CTRL_CMD_GPU_GET_INFO_V2)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 580 }
    );
    assert_eq!(
        abi_620
            .rm_control(NV2080_CTRL_CMD_GPU_GET_INFO_V2)
            .unwrap()
            .kind,
        IoctlKind::Simple { size: 588 }
    );
    assert_eq!(
        abi_615.rm_alloc(FERMI_CONTEXT_SHARE_A).unwrap().max_payload,
        12
    );
    assert_eq!(
        abi_620.rm_alloc(FERMI_CONTEXT_SHARE_A).unwrap().max_payload,
        16
    );
    assert_eq!(
        abi_615
            .rm_alloc(KEPLER_CHANNEL_GROUP_A)
            .unwrap()
            .max_payload,
        28
    );
    assert_eq!(
        abi_620
            .rm_alloc(KEPLER_CHANNEL_GROUP_A)
            .unwrap()
            .max_payload,
        32
    );
}

// ---------------------------------------------------------------------------
// 6. Strict 1 MiB Payload Cap & Unbounded Debug Control Rejection
// ---------------------------------------------------------------------------

#[test]
fn payload_cap_1mib_and_unbounded_debug_controls_denied() {
    for &ver in DriverAbi::supported_versions() {
        let abi = DriverAbi::for_version(ver, false).unwrap();

        for s in abi.all_frontend_ioctls() {
            assert!(
                s.max_payload <= MAX_IOCTL_PAYLOAD_SIZE,
                "[{ver}] frontend `{}` max_payload {} > 1 MiB",
                s.name(),
                s.max_payload
            );
            if let IoctlKind::Simple { size } = s.kind {
                assert!(size <= s.max_payload);
            }
        }
        for s in abi.all_rm_allocs() {
            assert!(
                s.max_payload <= MAX_IOCTL_PAYLOAD_SIZE,
                "[{ver}] rm_alloc `{}` max_payload {} > 1 MiB",
                s.name(),
                s.max_payload
            );
            if let IoctlKind::Simple { size } = s.kind {
                assert!(size <= s.max_payload);
            }
        }
        for s in abi.all_rm_controls() {
            assert!(
                s.max_payload <= MAX_IOCTL_PAYLOAD_SIZE,
                "[{ver}] rm_control `{}` max_payload {} > 1 MiB",
                s.name(),
                s.max_payload
            );
            if let IoctlKind::Simple { size } = s.kind {
                assert!(size <= s.max_payload);
            }
        }
        for s in abi.all_uvm_ioctls() {
            assert!(
                s.max_payload <= MAX_IOCTL_PAYLOAD_SIZE,
                "[{ver}] uvm `{}` max_payload {} > 1 MiB",
                s.name(),
                s.max_payload
            );
            if let IoctlKind::Simple { size } = s.kind {
                assert!(size <= s.max_payload);
            }
        }

        // Unbounded debug controls must be absent from allowlist AND explicitly rejected
        for &cmd in &[
            NV83DE_CTRL_CMD_DEBUG_READ_MEMORY,
            NV83DE_CTRL_CMD_DEBUG_WRITE_MEMORY,
        ] {
            assert!(abi.rm_control(cmd).is_none());
            assert!(matches!(
                abi.check_rm_control(cmd, DriverCapabilities::ALL, 64),
                Err(AbiError::UnboundedControlDenied { cmd: c, .. }) if c == cmd
            ));
        }

        // Attempting a 1 GiB payload on any valid command must fail with PayloadTooLarge
        let one_gib: u32 = 1024 * 1024 * 1024;
        assert!(matches!(
            abi.check_rm_control(
                NV2080_CTRL_CMD_GPU_EXEC_REG_OPS,
                DriverCapabilities::ALL,
                one_gib,
            ),
            Err(AbiError::PayloadTooLarge { size, max, .. }) if size == one_gib && max <= MAX_IOCTL_PAYLOAD_SIZE
        ));

        // NV_ESC_CARD_INFO takes up to NV_MAX_DEVICES (32) * sizeof(nv_ioctl_card_info_t) (72) = 2304 bytes
        let expected_card_info_max = NV_MAX_DEVICES * (NvIoctlCardInfo::SIZE as u32);
        assert_eq!(expected_card_info_max, 2304);
        let card_spec = abi
            .check_frontend_ioctl(
                NV_ESC_CARD_INFO,
                DriverCapabilities::DEFAULT,
                expected_card_info_max,
            )
            .expect("NV_ESC_CARD_INFO must accept 32 * 72 = 2304 bytes");
        assert_eq!(card_spec.max_payload, 2304);
        assert!(matches!(
            abi.check_frontend_ioctl(
                NV_ESC_CARD_INFO,
                DriverCapabilities::DEFAULT,
                expected_card_info_max + 1,
            ),
            Err(AbiError::PayloadTooLarge {
                size: 2305,
                max: 2304,
                ..
            })
        ));

        // NV_ESC_ATTACH_GPUS_TO_FD takes up to NV_MAX_DEVICES (32) * 4 = 128 bytes
        let expected_attach_max = NV_MAX_DEVICES * 4;
        assert_eq!(expected_attach_max, 128);
        assert!(
            abi.check_frontend_ioctl(
                NV_ESC_ATTACH_GPUS_TO_FD,
                DriverCapabilities::DEFAULT,
                expected_attach_max,
            )
            .is_ok()
        );
        assert!(matches!(
            abi.check_frontend_ioctl(
                NV_ESC_ATTACH_GPUS_TO_FD,
                DriverCapabilities::DEFAULT,
                expected_attach_max + 1,
            ),
            Err(AbiError::PayloadTooLarge {
                size: 129,
                max: 128,
                ..
            })
        ));
    }
}

#[test]
fn static_index_dispatch_matches_match_reference_and_handles_misses() {
    // 1. Verify miss paths across all 6 supported versions and all 4 lookup tables
    for &ver in DriverAbi::supported_versions() {
        let abi = DriverAbi::for_version(ver, false).unwrap();
        assert!(abi.frontend_ioctl(0).is_none());
        assert!(abi.frontend_ioctl(u32::MAX).is_none());
        assert!(abi.frontend_ioctl(0xDEAD_BEEF).is_none());

        // NV01_ROOT has ClassId 0; u32::MAX and 0xDEAD_BEEF must miss
        assert_eq!(abi.rm_alloc(ClassId::new(0)).unwrap().name(), "NV01_ROOT");
        assert!(abi.rm_alloc(ClassId::new(u32::MAX)).is_none());
        assert!(abi.rm_alloc(ClassId::new(0xDEAD_BEEF)).is_none());

        assert!(abi.rm_control(0).is_none());
        assert!(abi.rm_control(u32::MAX).is_none());
        assert!(abi.rm_control(0xDEAD_BEEF).is_none());

        assert!(abi.uvm_ioctl(0).is_none());
        assert!(abi.uvm_ioctl(u32::MAX).is_none());
        assert!(abi.uvm_ioctl(0xDEAD_BEEF).is_none());
    }

    // 2. Verify exact agreement between R620 DriverAbi (StaticIndex) and bench_lookup_*_match_latest
    let abi_620 = DriverAbi::for_version(DriverVersion::new(620, 70, 10), false).unwrap();

    for spec in abi_620.all_frontend_ioctls() {
        for probe in [spec.nr, spec.nr.wrapping_sub(1), spec.nr.wrapping_add(1)] {
            assert_eq!(
                abi_620.frontend_ioctl(probe),
                bench_lookup_frontend_match_latest(probe)
            );
        }
    }
    for spec in abi_620.all_rm_allocs() {
        let k = spec.class_id.raw();
        for probe in [k, k.wrapping_sub(1), k.wrapping_add(1)] {
            assert_eq!(
                abi_620.rm_alloc(ClassId::new(probe)),
                bench_lookup_rm_alloc_match_latest(probe)
            );
        }
    }
    for spec in abi_620.all_rm_controls() {
        for probe in [spec.cmd, spec.cmd.wrapping_sub(1), spec.cmd.wrapping_add(1)] {
            assert_eq!(
                abi_620.rm_control(probe),
                bench_lookup_rm_control_match_latest(probe)
            );
        }
    }
    for spec in abi_620.all_uvm_ioctls() {
        for probe in [spec.cmd, spec.cmd.wrapping_sub(1), spec.cmd.wrapping_add(1)] {
            assert_eq!(
                abi_620.uvm_ioctl(probe),
                bench_lookup_uvm_match_latest(probe)
            );
        }
    }
    for miss in [0u32, 1, 0xFFFF, 0x2080_FFFF, 0xDEAD_BEEF, u32::MAX] {
        assert_eq!(
            abi_620.frontend_ioctl(miss),
            bench_lookup_frontend_match_latest(miss)
        );
        assert_eq!(
            abi_620.rm_alloc(ClassId::new(miss)),
            bench_lookup_rm_alloc_match_latest(miss)
        );
        assert_eq!(
            abi_620.rm_control(miss),
            bench_lookup_rm_control_match_latest(miss)
        );
        assert_eq!(abi_620.uvm_ioctl(miss), bench_lookup_uvm_match_latest(miss));
    }
}

// ---------------------------------------------------------------------------
// 7. Safe Little-Endian Codec Roundtrips & Deterministic Padding Zeroing
// ---------------------------------------------------------------------------

#[test]
fn safe_codec_roundtrip_and_padding_zeroing() {
    // NVOS64_PARAMETERS has trailing 4-byte padding at bytes 44..48
    let orig = Nvos64Parameters {
        h_root: NvHandle(0xc1d0_0001),
        h_object_parent: NvHandle(0xc1d0_0002),
        h_object_new: NvHandle(0xc1d0_0003),
        h_class: BLACKWELL_COMPUTE_A.raw(),
        p_alloc_parms: NvP64(0x0000_7fff_1234_5678),
        p_rights_requested: NvP64(0),
        params_size: 16,
        flags: 0x5a5a_0001,
        status: 0,
    };

    // Pre-fill buffer with 0xFF to verify write_bytes deterministically zeroes trailing padding
    let mut wire = vec![0xFFu8; Nvos64Parameters::SIZE];
    orig.write_bytes(&mut wire).unwrap();
    assert_eq!(
        &wire[44..48],
        &[0, 0, 0, 0],
        "trailing padding must be zeroed"
    );
    assert_eq!(
        u32::from_le_bytes(wire[0..4].try_into().unwrap()),
        0xc1d0_0001
    );
    assert_eq!(
        u64::from_le_bytes(wire[16..24].try_into().unwrap()),
        0x0000_7fff_1234_5678
    );

    let decoded = Nvos64Parameters::from_bytes_exact(&wire).unwrap();
    assert_eq!(decoded, orig);
    assert_eq!(orig.to_bytes(), wire);

    // Short / mismatched buffers rejected cleanly
    assert_eq!(
        Nvos64Parameters::from_bytes(&wire[..Nvos64Parameters::SIZE - 1]),
        Err(AbiError::BufferTooShort {
            expected: Nvos64Parameters::SIZE,
            actual: Nvos64Parameters::SIZE - 1,
        })
    );
    let mut oversized = wire.clone();
    oversized.push(0);
    assert_eq!(
        Nvos64Parameters::from_bytes_exact(&oversized),
        Err(AbiError::BufferSizeMismatch {
            expected: Nvos64Parameters::SIZE,
            actual: Nvos64Parameters::SIZE + 1,
        })
    );

    // UVM_REGISTER_GPU_PARAMS (contains NvUuid, u8 + 3-byte padding, i32, NvHandle)
    let uvm_reg = UvmRegisterGpuParams {
        gpu_uuid: NvUuid {
            uuid: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        },
        numa_enabled: 1,
        numa_node_id: -1,
        rm_ctrl_fd: 42,
        h_client: NvHandle(0x1111_2222),
        h_smc_part_ref: NvHandle(0x3333_4444),
        rm_status: 0,
    };
    let mut uvm_buf = [0xAAu8; UvmRegisterGpuParams::SIZE];
    uvm_reg.write_bytes(&mut uvm_buf).unwrap();
    assert_eq!(
        &uvm_buf[17..20],
        &[0, 0, 0],
        "inter-field padding after numa_enabled must be zeroed"
    );
    assert_eq!(
        UvmRegisterGpuParams::from_bytes_exact(&uvm_buf).unwrap(),
        uvm_reg
    );

    // MIG GI allocation params (aligned 8, trailing 4-byte padding)
    let mig_gi = Nvc637AllocationParameters {
        cap_descriptor: 0x0000_0000_0000_0007,
        swizz_id: 3,
    };
    let mut mig_buf = [0xEEu8; Nvc637AllocationParameters::SIZE];
    mig_gi.write_bytes(&mut mig_buf).unwrap();
    assert_eq!(&mig_buf[12..16], &[0, 0, 0, 0]);
    assert_eq!(
        Nvc637AllocationParameters::from_bytes_exact(&mig_buf).unwrap(),
        mig_gi
    );
}

// ---------------------------------------------------------------------------
// 8. Optional Live-Header Verification (`RVISOR_NVIDIA_HEADERS_DIR`)
// ---------------------------------------------------------------------------

#[test]
fn live_nvidia_headers_verify_when_env_set() {
    let Ok(headers_dir) = std::env::var("RVISOR_NVIDIA_HEADERS_DIR") else {
        return;
    };
    let headers_path = PathBuf::from(&headers_dir);
    assert!(
        headers_path.is_dir(),
        "RVISOR_NVIDIA_HEADERS_DIR `{headers_dir}` does not exist"
    );

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/extract_nvidia_abi.py");
    let mut cmd = Command::new("python3");
    cmd.arg(&script)
        .arg("--verify")
        .arg("--headers-dir")
        .arg(&headers_path);

    // If only a subset of release/alias tag directories are present locally, verify that subset.
    let present_tags: Vec<&str> = EXPECTED_SUPPORTED_VERSIONS
        .iter()
        .copied()
        .filter(|t| headers_path.join(t).is_dir())
        .collect();
    if !present_tags.is_empty() && present_tags.len() < EXPECTED_SUPPORTED_VERSIONS.len() {
        cmd.arg("--tags").arg(present_tags.join(","));
    }

    let output = cmd
        .output()
        .expect("failed to execute tools/extract_nvidia_abi.py");
    assert!(
        output.status.success(),
        "live NVIDIA header parity verification failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
