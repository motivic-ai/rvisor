//! Direct `libcuda.so.1` `cuCheckpointProcess*` FFI bindings.
//!
//! Provides zero-subprocess access to the CUDA 570+ / 13.0 driver checkpoint
//! API (`cuCheckpointProcessGetState`, `cuCheckpointProcessGetRestoreThreadId`,
//! `cuCheckpointProcessLock`, `cuCheckpointProcessCheckpoint`,
//! `cuCheckpointProcessRestore`, `cuCheckpointProcessUnlock`).
//!
//! ## Safety & Process Lifetime
//!
//! NVIDIA's `libcuda.so.1` registers internal driver state during `cuInit(0)`
//! and crashes if unloaded via `dlclose`. [`LibcudaCheckpoint::open`] therefore
//! loads `libcuda.so.1` with `RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE`, calls
//! `cuInit(0)` once, and caches the resolved symbols in a process-global
//! `OnceLock` so the library is never closed.

use std::fmt;
use std::mem::{offset_of, size_of};
use std::ptr;

/// `CUresult` success code (`CUDA_SUCCESS` in `cuda.h`).
pub const CUDA_SUCCESS: i32 = 0;
/// `CUresult` invalid argument (`CUDA_ERROR_INVALID_VALUE` in `cuda.h`).
pub const CUDA_ERROR_INVALID_VALUE: i32 = 1;
/// `CUresult` out of memory (`CUDA_ERROR_OUT_OF_MEMORY` in `cuda.h`).
pub const CUDA_ERROR_OUT_OF_MEMORY: i32 = 2;
/// `CUresult` driver not initialized (`CUDA_ERROR_NOT_INITIALIZED` in `cuda.h`).
pub const CUDA_ERROR_NOT_INITIALIZED: i32 = 3;
/// `CUresult` invalid context (`CUDA_ERROR_INVALID_CONTEXT` in `cuda.h`).
pub const CUDA_ERROR_INVALID_CONTEXT: i32 = 201;
/// `CUresult` OS error (`CUDA_ERROR_OPERATING_SYSTEM` in `cuda.h`).
pub const CUDA_ERROR_OPERATING_SYSTEM: i32 = 304;
/// `CUresult` illegal state transition (`CUDA_ERROR_ILLEGAL_STATE` in `cuda.h`).
pub const CUDA_ERROR_ILLEGAL_STATE: i32 = 401;
/// `CUresult` lock timeout / operation not ready (`CUDA_ERROR_NOT_READY` in `cuda.h`).
pub const CUDA_ERROR_NOT_READY: i32 = 600;
/// `CUresult` unsupported operation (`CUDA_ERROR_NOT_SUPPORTED` in `cuda.h`).
pub const CUDA_ERROR_NOT_SUPPORTED: i32 = 801;
/// `CUresult` system not ready (`CUDA_ERROR_SYSTEM_NOT_READY` in `cuda.h`).
pub const CUDA_ERROR_SYSTEM_NOT_READY: i32 = 802;
/// `CUresult` system driver mismatch (`CUDA_ERROR_SYSTEM_DRIVER_MISMATCH` in `cuda.h`).
pub const CUDA_ERROR_SYSTEM_DRIVER_MISMATCH: i32 = 803;
/// `CUresult` timeout (`CUDA_ERROR_TIMEOUT` in `cuda.h`).
pub const CUDA_ERROR_TIMEOUT: i32 = 909;
/// `CUresult` unknown driver error (`CUDA_ERROR_UNKNOWN` in `cuda.h`).
pub const CUDA_ERROR_UNKNOWN: i32 = 999;

/// CUDA process checkpoint state (`CUprocessState` in CUDA 13.0 `cuda.h`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum CuCheckpointState {
    /// Default running state (`CU_PROCESS_STATE_RUNNING = 0`).
    Running = 0,
    /// CUDA API calls are locked (`CU_PROCESS_STATE_LOCKED = 1`).
    Locked = 1,
    /// GPU memory has been checkpointed and device handles released
    /// (`CU_PROCESS_STATE_CHECKPOINTED = 2`).
    Checkpointed = 2,
    /// Unrecoverable error during checkpoint or restore (`CU_PROCESS_STATE_FAILED = 3`).
    Failed = 3,
}

impl CuCheckpointState {
    /// Convert a raw `CUprocessState` integer into [`CuCheckpointState`].
    pub const fn try_from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Running),
            1 => Some(Self::Locked),
            2 => Some(Self::Checkpointed),
            3 => Some(Self::Failed),
            _ => None,
        }
    }
}

impl fmt::Display for CuCheckpointState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => write!(f, "running"),
            Self::Locked => write!(f, "locked"),
            Self::Checkpointed => write!(f, "checkpointed"),
            Self::Failed => write!(f, "failed"),
        }
    }
}

/// Errors returned by [`LibcudaCheckpoint`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CudaCheckpointError {
    /// `libcuda.so.1` could not be loaded via `dlopen`.
    LibraryUnavailable(String),
    /// A required `cuCheckpointProcess*` or `cuInit` symbol was missing.
    SymbolMissing(&'static str),
    /// Supplied PID was non-positive (`<= 0`).
    InvalidPid,
    /// Lock timed out waiting for in-flight CUDA work (`CUDA_ERROR_NOT_READY` / `CUDA_ERROR_TIMEOUT`).
    Timeout,
    /// Driver reported out-of-memory (`CUDA_ERROR_OUT_OF_MEMORY`).
    OutOfMemory,
    /// Operation or platform is not supported (`CUDA_ERROR_NOT_SUPPORTED` or non-Linux).
    NotSupported,
    /// Process was not in the required `CUprocessState` (`CUDA_ERROR_ILLEGAL_STATE`).
    InvalidState,
    /// Any other `CUresult` error returned by the CUDA driver.
    DriverError { code: i32, op: &'static str },
}

impl fmt::Display for CudaCheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryUnavailable(msg) => write!(f, "libcuda unavailable: {msg}"),
            Self::SymbolMissing(sym) => write!(f, "libcuda missing required symbol `{sym}`"),
            Self::InvalidPid => write!(f, "invalid CUDA target PID (must be > 0)"),
            Self::Timeout => write!(f, "CUDA checkpoint lock timed out"),
            Self::OutOfMemory => write!(f, "CUDA checkpoint out of memory"),
            Self::NotSupported => write!(f, "CUDA checkpoint API not supported"),
            Self::InvalidState => write!(f, "CUDA process is in an invalid checkpoint state"),
            Self::DriverError { code, op } => {
                write!(f, "CUDA driver error {code} during `{op}`")
            }
        }
    }
}

impl std::error::Error for CudaCheckpointError {}

/// Validate that a target PID is strictly positive (`> 0`).
pub const fn validate_pid(pid: i32) -> Result<i32, CudaCheckpointError> {
    if pid <= 0 {
        Err(CudaCheckpointError::InvalidPid)
    } else {
        Ok(pid)
    }
}

/// Map a raw `CUresult` integer into `Result<(), CudaCheckpointError>`.
///
/// Maps `CUDA_ERROR_NOT_READY` / `CUDA_ERROR_TIMEOUT` to [`CudaCheckpointError::Timeout`]
/// only for `cuCheckpointProcessLock`; other operations report [`CudaCheckpointError::DriverError`].
pub const fn map_cu_result(code: i32, op: &'static str) -> Result<(), CudaCheckpointError> {
    match code {
        CUDA_SUCCESS => Ok(()),
        CUDA_ERROR_OUT_OF_MEMORY => Err(CudaCheckpointError::OutOfMemory),
        CUDA_ERROR_ILLEGAL_STATE => Err(CudaCheckpointError::InvalidState),
        CUDA_ERROR_NOT_SUPPORTED => Err(CudaCheckpointError::NotSupported),
        other => Err(CudaCheckpointError::DriverError { code: other, op }),
    }
}

/// Map a raw `CUresult` from `cuCheckpointProcessLock`, mapping `CUDA_ERROR_TIMEOUT`
/// and `CUDA_ERROR_NOT_READY` to [`CudaCheckpointError::Timeout`].
pub const fn map_cu_lock_result(code: i32, op: &'static str) -> Result<(), CudaCheckpointError> {
    match code {
        CUDA_ERROR_NOT_READY | CUDA_ERROR_TIMEOUT => Err(CudaCheckpointError::Timeout),
        other => map_cu_result(other, op),
    }
}

// ---------------------------------------------------------------------------
// CUDA 13.0 `cuda.h` C ABI Argument Layouts
// ---------------------------------------------------------------------------

/// `CUcheckpointLockArgs` from CUDA 13.0 `cuda.h` (64 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CuCheckpointLockArgs {
    /// Timeout in milliseconds to lock the process (`0` means no timeout).
    pub timeout_ms: u32,
    /// Reserved for future use; must be zero.
    pub reserved0: u32,
    /// Reserved for future use; must be zeroed.
    pub reserved1: [u64; 7],
}

/// `CUcheckpointCheckpointArgs` from CUDA 13.0 `cuda.h` (64 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CuCheckpointCheckpointArgs {
    /// Reserved for future use; must be zeroed.
    pub reserved: [u64; 8],
}

/// `CUcheckpointGpuPair` from CUDA 13.0 `cuda.h` (32 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CuCheckpointGpuPair {
    /// UUID of the GPU that was checkpointed (`CUuuid`).
    pub old_uuid: [u8; 16],
    /// UUID of the GPU to restore onto (`CUuuid`).
    pub new_uuid: [u8; 16],
}

/// `CUcheckpointRestoreArgs` from CUDA 13.0 `cuda.h` (64 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct CuCheckpointRestoreArgs {
    /// Pointer to array of GPU UUID pairs for remapping during restore (or null).
    pub gpu_pairs: *const CuCheckpointGpuPair,
    /// Number of entries in `gpu_pairs`.
    pub gpu_pairs_count: u32,
    /// Reserved trailing bytes; must be zeroed.
    pub reserved: [u8; 52 - size_of::<*const CuCheckpointGpuPair>()],
    /// Final 8-byte aligned reserved slot; must be zeroed.
    pub reserved1: u64,
}

impl Default for CuCheckpointRestoreArgs {
    fn default() -> Self {
        Self {
            gpu_pairs: ptr::null(),
            gpu_pairs_count: 0,
            reserved: [0; 52 - size_of::<*const CuCheckpointGpuPair>()],
            reserved1: 0,
        }
    }
}

/// `CUcheckpointUnlockArgs` from CUDA 13.0 `cuda.h` (64 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CuCheckpointUnlockArgs {
    /// Reserved for future use; must be zeroed.
    pub reserved: [u64; 8],
}

const _: () = {
    assert!(size_of::<CuCheckpointLockArgs>() == 64);
    assert!(offset_of!(CuCheckpointLockArgs, timeout_ms) == 0);
    assert!(offset_of!(CuCheckpointLockArgs, reserved0) == 4);
    assert!(offset_of!(CuCheckpointLockArgs, reserved1) == 8);

    assert!(size_of::<CuCheckpointCheckpointArgs>() == 64);
    assert!(offset_of!(CuCheckpointCheckpointArgs, reserved) == 0);

    assert!(size_of::<CuCheckpointGpuPair>() == 32);
    assert!(offset_of!(CuCheckpointGpuPair, old_uuid) == 0);
    assert!(offset_of!(CuCheckpointGpuPair, new_uuid) == 16);

    assert!(size_of::<CuCheckpointRestoreArgs>() == 64);
    assert!(offset_of!(CuCheckpointRestoreArgs, gpu_pairs) == 0);
    assert!(
        offset_of!(CuCheckpointRestoreArgs, gpu_pairs_count)
            == size_of::<*const CuCheckpointGpuPair>()
    );
    assert!(offset_of!(CuCheckpointRestoreArgs, reserved1) == 56);

    assert!(size_of::<CuCheckpointUnlockArgs>() == 64);
    assert!(offset_of!(CuCheckpointUnlockArgs, reserved) == 0);
};

// ---------------------------------------------------------------------------
// Linux Dynamic Loader Implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::{CStr, c_int, c_void};
    use std::ptr;
    use std::sync::Mutex;

    use super::{
        CUDA_ERROR_INVALID_VALUE, CuCheckpointCheckpointArgs, CuCheckpointGpuPair,
        CuCheckpointLockArgs, CuCheckpointRestoreArgs, CuCheckpointState, CuCheckpointUnlockArgs,
        CudaCheckpointError, map_cu_lock_result, map_cu_result,
    };

    type CuInitFn = unsafe extern "C" fn(u32) -> i32;
    type CuGetStateFn = unsafe extern "C" fn(c_int, *mut u32) -> i32;
    type CuGetRestoreTidFn = unsafe extern "C" fn(c_int, *mut c_int) -> i32;
    type CuLockFn = unsafe extern "C" fn(c_int, *mut CuCheckpointLockArgs) -> i32;
    type CuCheckpointFn = unsafe extern "C" fn(c_int, *mut CuCheckpointCheckpointArgs) -> i32;
    type CuRestoreFn = unsafe extern "C" fn(c_int, *mut CuCheckpointRestoreArgs) -> i32;
    type CuUnlockFn = unsafe extern "C" fn(c_int, *mut CuCheckpointUnlockArgs) -> i32;

    #[derive(Copy, Clone)]
    struct LibcudaSymbols {
        _handle: *mut c_void,
        _cu_init: CuInitFn,
        get_state: CuGetStateFn,
        get_restore_tid: CuGetRestoreTidFn,
        lock: CuLockFn,
        checkpoint: CuCheckpointFn,
        restore: CuRestoreFn,
        unlock: CuUnlockFn,
    }

    // SAFETY: The `dlopen` handle is opened with `RTLD_NODELETE` and never closed,
    // and all resolved function pointers are immutable process-wide addresses.
    unsafe impl Send for LibcudaSymbols {}
    // SAFETY: Same as `Send` — read-only function pointers into a permanently loaded DSO.
    unsafe impl Sync for LibcudaSymbols {}

    impl std::fmt::Debug for LibcudaSymbols {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("LibcudaSymbols").finish_non_exhaustive()
        }
    }

    static DEFAULT_LIBCUDA: Mutex<Option<LibcudaSymbols>> = Mutex::new(None);

    unsafe fn resolve_symbol(
        handle: *mut c_void,
        name: &'static CStr,
        display_name: &'static str,
    ) -> Result<*mut c_void, CudaCheckpointError> {
        // SAFETY: `handle` is a valid non-null handle returned by `dlopen` and `name` is NUL-terminated.
        let sym = unsafe { libc::dlsym(handle, name.as_ptr()) };
        if sym.is_null() {
            return Err(CudaCheckpointError::SymbolMissing(display_name));
        }
        Ok(sym)
    }

    fn load_symbols(lib_name: &CStr) -> Result<LibcudaSymbols, CudaCheckpointError> {
        // SAFETY: `lib_name` is a valid NUL-terminated C string. `RTLD_NODELETE` ensures
        // `libcuda.so.1` is never unloaded after `cuInit`.
        let handle = unsafe {
            libc::dlopen(
                lib_name.as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
            )
        };
        if handle.is_null() {
            // SAFETY: `dlerror` returns either NULL or a valid NUL-terminated C string.
            let err_ptr = unsafe { libc::dlerror() };
            let msg = if err_ptr.is_null() {
                format!("dlopen({}) failed", lib_name.to_string_lossy())
            } else {
                // SAFETY: `err_ptr` is non-null and NUL-terminated per POSIX `dlerror`.
                unsafe { CStr::from_ptr(err_ptr) }
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(CudaCheckpointError::LibraryUnavailable(msg));
        }

        // SAFETY: Each symbol is resolved from `handle` and transmuted to its exact
        // CUDA 13.0 `cuda.h` `extern "C"` function pointer signature.
        let (cu_init, get_state, get_restore_tid, lock, checkpoint, restore, unlock) = unsafe {
            let cu_init: CuInitFn =
                std::mem::transmute(resolve_symbol(handle, c"cuInit", "cuInit")?);
            let get_state: CuGetStateFn = std::mem::transmute(resolve_symbol(
                handle,
                c"cuCheckpointProcessGetState",
                "cuCheckpointProcessGetState",
            )?);
            let get_restore_tid: CuGetRestoreTidFn = std::mem::transmute(resolve_symbol(
                handle,
                c"cuCheckpointProcessGetRestoreThreadId",
                "cuCheckpointProcessGetRestoreThreadId",
            )?);
            let lock: CuLockFn = std::mem::transmute(resolve_symbol(
                handle,
                c"cuCheckpointProcessLock",
                "cuCheckpointProcessLock",
            )?);
            let checkpoint: CuCheckpointFn = std::mem::transmute(resolve_symbol(
                handle,
                c"cuCheckpointProcessCheckpoint",
                "cuCheckpointProcessCheckpoint",
            )?);
            let restore: CuRestoreFn = std::mem::transmute(resolve_symbol(
                handle,
                c"cuCheckpointProcessRestore",
                "cuCheckpointProcessRestore",
            )?);
            let unlock: CuUnlockFn = std::mem::transmute(resolve_symbol(
                handle,
                c"cuCheckpointProcessUnlock",
                "cuCheckpointProcessUnlock",
            )?);
            (
                cu_init,
                get_state,
                get_restore_tid,
                lock,
                checkpoint,
                restore,
                unlock,
            )
        };

        // Initialize the CUDA driver once on first open so `cuCheckpointProcessRestore`
        // works even when persistence mode is disabled.
        // SAFETY: `cuInit(0)` takes flags `0` and has no pointer arguments.
        let init_rc = unsafe { cu_init(0) };
        map_cu_result(init_rc, "cuInit")?;

        Ok(LibcudaSymbols {
            _handle: handle,
            _cu_init: cu_init,
            get_state,
            get_restore_tid,
            lock,
            checkpoint,
            restore,
            unlock,
        })
    }

    /// Safe wrapper around dynamically loaded `libcuda.so.1` `cuCheckpointProcess*` APIs.
    #[derive(Copy, Clone, Debug)]
    pub struct LibcudaCheckpoint {
        symbols: LibcudaSymbols,
    }

    impl LibcudaCheckpoint {
        /// Open `libcuda.so.1`, caching only successful initialization process-globally
        /// (transient `cuInit` failures are not permanently cached) and never unloading it.
        pub fn open() -> Result<Self, CudaCheckpointError> {
            let mut slot = DEFAULT_LIBCUDA.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(symbols) = *slot {
                return Ok(Self { symbols });
            }
            let symbols = load_symbols(c"libcuda.so.1")?;
            *slot = Some(symbols);
            Ok(Self { symbols })
        }

        /// Load a specific library name without touching the default process-global cache.
        ///
        /// Useful for testing missing-library error handling or alternate driver paths.
        ///
        /// # Safety
        ///
        /// If `lib_name` resolves to a loadable shared library that exports `cuInit` and
        /// the `cuCheckpointProcess*` symbols, those symbols MUST match the CUDA 13.0
        /// `extern "C"` ABI signatures expected by this crate.
        pub unsafe fn open_with_library_name(lib_name: &CStr) -> Result<Self, CudaCheckpointError> {
            let symbols = load_symbols(lib_name)?;
            Ok(Self { symbols })
        }

        /// Query the current [`CuCheckpointState`] of CUDA process `pid`.
        pub fn get_state(&self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            let mut raw_state: u32 = 0;
            // SAFETY: `raw_state` is a valid writable `u32` matching `CUprocessState *`.
            let rc = unsafe { (self.symbols.get_state)(pid as c_int, &mut raw_state) };
            map_cu_result(rc, "cuCheckpointProcessGetState")?;
            CuCheckpointState::try_from_u32(raw_state).ok_or(CudaCheckpointError::DriverError {
                code: raw_state as i32,
                op: "cuCheckpointProcessGetState(unknown_state)",
            })
        }

        /// Query the CUDA restore thread TID for process `pid`.
        pub fn get_restore_tid(&self, pid: i32) -> Result<u32, CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            let mut tid: c_int = 0;
            // SAFETY: `tid` is a valid writable `c_int` matching `int *`.
            let rc = unsafe { (self.symbols.get_restore_tid)(pid as c_int, &mut tid) };
            map_cu_result(rc, "cuCheckpointProcessGetRestoreThreadId")?;
            if tid <= 0 {
                return Err(CudaCheckpointError::DriverError {
                    code: tid,
                    op: "cuCheckpointProcessGetRestoreThreadId(invalid_tid)",
                });
            }
            Ok(tid as u32)
        }

        /// Lock CUDA API calls on process `pid` with `timeout_ms` (`0` = no timeout).
        pub fn lock(&self, pid: i32, timeout_ms: u32) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            let mut args = CuCheckpointLockArgs {
                timeout_ms,
                ..CuCheckpointLockArgs::default()
            };
            // SAFETY: `args` is a properly aligned, zero-initialized 64-byte `CUcheckpointLockArgs`.
            let rc = unsafe { (self.symbols.lock)(pid as c_int, &mut args) };
            map_cu_lock_result(rc, "cuCheckpointProcessLock")
        }

        /// Checkpoint GPU memory of a locked process `pid` into host RAM.
        pub fn checkpoint(&self, pid: i32) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            let mut args = CuCheckpointCheckpointArgs::default();
            // SAFETY: `args` is a properly aligned, zero-initialized 64-byte `CUcheckpointCheckpointArgs`.
            let rc = unsafe { (self.symbols.checkpoint)(pid as c_int, &mut args) };
            map_cu_result(rc, "cuCheckpointProcessCheckpoint")
        }

        /// Restore GPU memory of a checkpointed process `pid`, optionally remapping GPU UUIDs.
        ///
        /// Passing an empty `uuid_pairs` slice passes `gpuPairs = NULL, gpuPairsCount = 0`
        /// (identity restore onto the same GPU).
        pub fn restore(
            &self,
            pid: i32,
            uuid_pairs: &[([u8; 16], [u8; 16])],
        ) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            let count =
                u32::try_from(uuid_pairs.len()).map_err(|_| CudaCheckpointError::DriverError {
                    code: CUDA_ERROR_INVALID_VALUE,
                    op: "cuCheckpointProcessRestore",
                })?;

            let pairs: Vec<CuCheckpointGpuPair> = uuid_pairs
                .iter()
                .map(|&(old_uuid, new_uuid)| CuCheckpointGpuPair { old_uuid, new_uuid })
                .collect();

            let mut args = CuCheckpointRestoreArgs {
                gpu_pairs: if pairs.is_empty() {
                    ptr::null()
                } else {
                    pairs.as_ptr()
                },
                gpu_pairs_count: count,
                ..CuCheckpointRestoreArgs::default()
            };

            // SAFETY: `pairs` lives across the entire FFI call, `args.gpu_pairs` is either
            // null (when count == 0) or points to `count` contiguous `CuCheckpointGpuPair`s,
            // and all reserved bytes in `args` are zeroed.
            let rc = unsafe { (self.symbols.restore)(pid as c_int, &mut args) };
            map_cu_result(rc, "cuCheckpointProcessRestore")
        }

        /// Unlock a locked process `pid` so CUDA API calls resume.
        pub fn unlock(&self, pid: i32) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            let mut args = CuCheckpointUnlockArgs::default();
            // SAFETY: `args` is a properly aligned, zero-initialized 64-byte `CUcheckpointUnlockArgs`.
            let rc = unsafe { (self.symbols.unlock)(pid as c_int, &mut args) };
            map_cu_result(rc, "cuCheckpointProcessUnlock")
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use std::ffi::CStr;

    use super::{CuCheckpointState, CudaCheckpointError};

    /// Portable non-Linux stub for [`LibcudaCheckpoint`].
    #[derive(Copy, Clone, Debug)]
    pub struct LibcudaCheckpoint;

    impl LibcudaCheckpoint {
        /// Always returns [`CudaCheckpointError::NotSupported`] on non-Linux hosts.
        pub fn open() -> Result<Self, CudaCheckpointError> {
            Err(CudaCheckpointError::NotSupported)
        }

        /// Always returns [`CudaCheckpointError::NotSupported`] on non-Linux hosts.
        ///
        /// # Safety
        ///
        /// Matches the Linux `unsafe fn` contract: on Linux `lib_name` must only name a
        /// library exporting CUDA 13.0 ABI-compatible `cuInit` / `cuCheckpointProcess*` symbols.
        pub unsafe fn open_with_library_name(
            _lib_name: &CStr,
        ) -> Result<Self, CudaCheckpointError> {
            Err(CudaCheckpointError::NotSupported)
        }

        pub fn get_state(&self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            Err(CudaCheckpointError::NotSupported)
        }

        pub fn get_restore_tid(&self, pid: i32) -> Result<u32, CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            Err(CudaCheckpointError::NotSupported)
        }

        pub fn lock(&self, pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            Err(CudaCheckpointError::NotSupported)
        }

        pub fn checkpoint(&self, pid: i32) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            Err(CudaCheckpointError::NotSupported)
        }

        pub fn restore(
            &self,
            pid: i32,
            _uuid_pairs: &[([u8; 16], [u8; 16])],
        ) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            Err(CudaCheckpointError::NotSupported)
        }

        pub fn unlock(&self, pid: i32) -> Result<(), CudaCheckpointError> {
            if pid <= 0 {
                return Err(CudaCheckpointError::InvalidPid);
            }
            Err(CudaCheckpointError::NotSupported)
        }
    }
}

pub use platform::LibcudaCheckpoint;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuda_checkpoint_struct_layouts_match_cuda_13_header() {
        assert_eq!(size_of::<CuCheckpointLockArgs>(), 64);
        assert_eq!(offset_of!(CuCheckpointLockArgs, timeout_ms), 0);
        assert_eq!(offset_of!(CuCheckpointLockArgs, reserved0), 4);
        assert_eq!(offset_of!(CuCheckpointLockArgs, reserved1), 8);

        assert_eq!(size_of::<CuCheckpointCheckpointArgs>(), 64);
        assert_eq!(offset_of!(CuCheckpointCheckpointArgs, reserved), 0);

        assert_eq!(size_of::<CuCheckpointGpuPair>(), 32);
        assert_eq!(offset_of!(CuCheckpointGpuPair, old_uuid), 0);
        assert_eq!(offset_of!(CuCheckpointGpuPair, new_uuid), 16);

        assert_eq!(size_of::<CuCheckpointRestoreArgs>(), 64);
        assert_eq!(offset_of!(CuCheckpointRestoreArgs, gpu_pairs), 0);
        assert_eq!(
            offset_of!(CuCheckpointRestoreArgs, gpu_pairs_count),
            size_of::<*const CuCheckpointGpuPair>()
        );
        assert_eq!(offset_of!(CuCheckpointRestoreArgs, reserved1), 56);

        assert_eq!(size_of::<CuCheckpointUnlockArgs>(), 64);
        assert_eq!(offset_of!(CuCheckpointUnlockArgs, reserved), 0);

        let restore_default = CuCheckpointRestoreArgs::default();
        assert!(restore_default.gpu_pairs.is_null());
        assert_eq!(restore_default.gpu_pairs_count, 0);
        assert!(restore_default.reserved.iter().all(|&b| b == 0));
        assert_eq!(restore_default.reserved1, 0);
    }

    #[test]
    fn cu_result_mapping_covers_known_and_unknown_codes() {
        assert_eq!(map_cu_result(CUDA_SUCCESS, "op"), Ok(()));
        assert_eq!(
            map_cu_result(CUDA_ERROR_OUT_OF_MEMORY, "op"),
            Err(CudaCheckpointError::OutOfMemory)
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_ILLEGAL_STATE, "op"),
            Err(CudaCheckpointError::InvalidState)
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_NOT_READY, "checkpoint"),
            Err(CudaCheckpointError::DriverError {
                code: CUDA_ERROR_NOT_READY,
                op: "checkpoint",
            })
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_TIMEOUT, "restore"),
            Err(CudaCheckpointError::DriverError {
                code: CUDA_ERROR_TIMEOUT,
                op: "restore",
            })
        );
        assert_eq!(
            map_cu_lock_result(CUDA_ERROR_NOT_READY, "lock"),
            Err(CudaCheckpointError::Timeout)
        );
        assert_eq!(
            map_cu_lock_result(CUDA_ERROR_TIMEOUT, "lock"),
            Err(CudaCheckpointError::Timeout)
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_NOT_SUPPORTED, "op"),
            Err(CudaCheckpointError::NotSupported)
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_INVALID_VALUE, "lock"),
            Err(CudaCheckpointError::DriverError {
                code: CUDA_ERROR_INVALID_VALUE,
                op: "lock",
            })
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_INVALID_CONTEXT, "checkpoint"),
            Err(CudaCheckpointError::DriverError {
                code: CUDA_ERROR_INVALID_CONTEXT,
                op: "checkpoint",
            })
        );
        assert_eq!(
            map_cu_result(CUDA_ERROR_UNKNOWN, "unlock"),
            Err(CudaCheckpointError::DriverError {
                code: CUDA_ERROR_UNKNOWN,
                op: "unlock",
            })
        );
    }

    #[test]
    fn state_enum_roundtrips() {
        assert_eq!(
            CuCheckpointState::try_from_u32(0),
            Some(CuCheckpointState::Running)
        );
        assert_eq!(
            CuCheckpointState::try_from_u32(1),
            Some(CuCheckpointState::Locked)
        );
        assert_eq!(
            CuCheckpointState::try_from_u32(2),
            Some(CuCheckpointState::Checkpointed)
        );
        assert_eq!(
            CuCheckpointState::try_from_u32(3),
            Some(CuCheckpointState::Failed)
        );
        assert_eq!(CuCheckpointState::try_from_u32(4), None);
        assert_eq!(CuCheckpointState::Running.to_string(), "running");
        assert_eq!(CuCheckpointState::Locked.to_string(), "locked");
        assert_eq!(CuCheckpointState::Checkpointed.to_string(), "checkpointed");
        assert_eq!(CuCheckpointState::Failed.to_string(), "failed");
    }

    #[test]
    fn validate_pid_rejects_zero_and_negative() {
        assert_eq!(validate_pid(0), Err(CudaCheckpointError::InvalidPid));
        assert_eq!(validate_pid(-1), Err(CudaCheckpointError::InvalidPid));
        assert_eq!(validate_pid(i32::MIN), Err(CudaCheckpointError::InvalidPid));
        assert_eq!(validate_pid(1), Ok(1));
        assert_eq!(validate_pid(4242), Ok(4242));
    }

    #[test]
    fn missing_library_returns_unavailable_or_not_supported() {
        // SAFETY: `libcuda_nonexistent_rvisor_test.so` does not exist so `dlopen` fails before
        // any symbol resolution or FFI call.
        let err = unsafe {
            LibcudaCheckpoint::open_with_library_name(c"libcuda_nonexistent_rvisor_test.so")
        }
        .unwrap_err();
        #[cfg(target_os = "linux")]
        assert!(
            matches!(err, CudaCheckpointError::LibraryUnavailable(_)),
            "expected LibraryUnavailable, got {err:?}"
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(err, CudaCheckpointError::NotSupported);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn invalid_pid_is_rejected_before_ffi_when_libcuda_loads() {
        // Only runs the PID checks against a real handle if libcuda.so.1 is present
        // on the host; otherwise verifies `open()` fails cleanly without panicking.
        match LibcudaCheckpoint::open() {
            Ok(lib) => {
                for bad_pid in [0, -1, i32::MIN] {
                    assert_eq!(lib.get_state(bad_pid), Err(CudaCheckpointError::InvalidPid));
                    assert_eq!(
                        lib.get_restore_tid(bad_pid),
                        Err(CudaCheckpointError::InvalidPid)
                    );
                    assert_eq!(lib.lock(bad_pid, 100), Err(CudaCheckpointError::InvalidPid));
                    assert_eq!(
                        lib.checkpoint(bad_pid),
                        Err(CudaCheckpointError::InvalidPid)
                    );
                    assert_eq!(
                        lib.restore(bad_pid, &[]),
                        Err(CudaCheckpointError::InvalidPid)
                    );
                    assert_eq!(lib.unlock(bad_pid), Err(CudaCheckpointError::InvalidPid));
                }
            }
            Err(
                CudaCheckpointError::LibraryUnavailable(_)
                | CudaCheckpointError::SymbolMissing(_)
                | CudaCheckpointError::NotSupported
                | CudaCheckpointError::DriverError { .. },
            ) => {}
            Err(other) => panic!("unexpected error opening libcuda.so.1: {other:?}"),
        }
    }
}
