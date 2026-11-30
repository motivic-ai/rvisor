#![forbid(unsafe_code)]

//! Signed `vN` warden build fetcher and atomic executable installer (`M8 U5`).
//!
//! Fetches and verifies `RVWB` signed warden build manifests stored in any [`BlobStore`]
//! (`LocalDirStore`, `PagerClientBlobStore`, `PagerCacheBlobStore`, `S3Store`, etc.), enforces
//! Ed25519 signature verification via [`WardenBuildTrustStore`], canonical `IndexEnvelope::refs`
//! closure, target architecture, binary size cap, and monotonic `vN` anti-downgrade policy
//! **before** downloading or reassembling any data chunks.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_blob::split::{
    WardenBuildManifest, WardenBuildTrustStore, fetch_and_verify_warden_build,
    verify_warden_build_manifest,
};
use rvisor_blob::{BlobId, BlobStore};

use crate::error::PagerError;

/// Default maximum permitted reassembled warden binary size (512 MiB).
pub const DEFAULT_MAX_WARDEN_BINARY_BYTES: u64 = 512 * 1024 * 1024;

/// Verification and anti-downgrade policy applied by [`WardenBuildFetcher`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BuildFetchPolicy<'a> {
    /// Currently installed warden build version (e.g. `"v1"` or `"v1.2.0"`).
    ///
    /// When set and `allow_rollback` is `false`, any candidate manifest whose parsed version is
    /// strictly lower than `current_version` is rejected before fetching chunks.
    pub current_version: Option<&'a str>,
    /// Permit installing a build older than `current_version` (default `false`).
    pub allow_rollback: bool,
    /// Optional required `target_arch` (e.g. `"x86_64"` or `"aarch64"`).
    pub expected_arch: Option<&'a str>,
    /// Optional override for the maximum binary size cap in bytes.
    pub max_binary_bytes: Option<u64>,
}

impl<'a> BuildFetchPolicy<'a> {
    /// Create a default policy with no version/arch restrictions.
    pub const fn new() -> Self {
        Self {
            current_version: None,
            allow_rollback: false,
            expected_arch: None,
            max_binary_bytes: None,
        }
    }

    /// Require candidate builds to be >= `current_version` unless `allow_rollback` is enabled.
    pub const fn with_current_version(mut self, version: &'a str) -> Self {
        self.current_version = Some(version);
        self
    }

    /// Explicitly allow (or disallow) downgrading below `current_version`.
    pub const fn with_allow_rollback(mut self, allow: bool) -> Self {
        self.allow_rollback = allow;
        self
    }

    /// Require the signed manifest's `target_arch` to equal `arch`.
    pub const fn with_expected_arch(mut self, arch: &'a str) -> Self {
        self.expected_arch = Some(arch);
        self
    }

    /// Override the maximum binary size cap in bytes.
    pub const fn with_max_binary_bytes(mut self, max_bytes: u64) -> Self {
        self.max_binary_bytes = Some(max_bytes);
        self
    }
}

/// Verified warden build manifest and reassembled, SHA-256-checked binary bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedWardenBuild {
    pub manifest_id: BlobId,
    pub manifest: WardenBuildManifest,
    pub binary: Vec<u8>,
}

/// Generic signed warden build fetcher and atomic executable installer.
///
/// Works over any [`BlobStore`] implementation (`LocalDirStore`, `PagerClientBlobStore`,
/// `PagerCacheBlobStore`, `S3Store`, etc.) and supports live [`WardenBuildTrustStore`] key
/// rotation via [`Self::rotate_trust_store`].
pub struct WardenBuildFetcher<B: BlobStore> {
    store: B,
    trust_store: RwLock<Arc<WardenBuildTrustStore>>,
    max_binary_bytes: u64,
}

impl<B: BlobStore> std::fmt::Debug for WardenBuildFetcher<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WardenBuildFetcher")
            .field("max_binary_bytes", &self.max_binary_bytes)
            .finish_non_exhaustive()
    }
}

impl<B: BlobStore> WardenBuildFetcher<B> {
    /// Construct a new [`WardenBuildFetcher`] backed by `store` and `trust_store`.
    pub fn new(store: B, trust_store: Arc<WardenBuildTrustStore>) -> Self {
        Self {
            store,
            trust_store: RwLock::new(trust_store),
            max_binary_bytes: DEFAULT_MAX_WARDEN_BINARY_BYTES,
        }
    }

    /// Override the default maximum binary size cap (bytes).
    pub const fn with_max_binary_bytes(mut self, max_binary_bytes: u64) -> Self {
        self.max_binary_bytes = max_binary_bytes;
        self
    }

    /// Atomically swap the active [`WardenBuildTrustStore`] (supporting live key rotation and
    /// key revocation).
    pub fn rotate_trust_store(&self, trust_store: Arc<WardenBuildTrustStore>) {
        let mut guard = self.trust_store.write().unwrap_or_else(|e| e.into_inner());
        *guard = trust_store;
    }

    /// Borrow the underlying [`BlobStore`].
    pub const fn store(&self) -> &B {
        &self.store
    }

    /// Fetch and cryptographically verify the `RVWB` manifest at `manifest_id` against the
    /// active trust store and `policy` **without** fetching any binary data chunks.
    pub fn verify_manifest(
        &self,
        manifest_id: BlobId,
        policy: &BuildFetchPolicy<'_>,
    ) -> Result<WardenBuildManifest, PagerError> {
        let trust = self
            .trust_store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.verify_manifest_with_trust(manifest_id, policy, &trust)
    }

    /// Verify the signed `RVWB` manifest and policy, then fetch, chunk-verify, reassemble, and
    /// SHA-256-verify the warden binary bytes.
    ///
    /// Never fetches chunks if the manifest signature, canonical refs, architecture, size cap, or
    /// monotonic version check fails.
    pub fn fetch_verified_bytes(
        &self,
        manifest_id: BlobId,
        policy: &BuildFetchPolicy<'_>,
    ) -> Result<VerifiedWardenBuild, PagerError> {
        let trust = self
            .trust_store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        // Enforce signature, canonical refs, arch, size, and anti-downgrade policy BEFORE
        // downloading any binary chunks.
        let _checked = self.verify_manifest_with_trust(manifest_id, policy, &trust)?;

        let max_bytes = policy.max_binary_bytes.unwrap_or(self.max_binary_bytes);
        let (manifest, binary) =
            fetch_and_verify_warden_build(&self.store, &manifest_id, &trust, max_bytes)?;

        Ok(VerifiedWardenBuild {
            manifest_id,
            manifest,
            binary,
        })
    }

    /// Fetch, verify, and atomically install the signed warden binary to `dest_path`.
    ///
    /// Writes to a unique sibling temporary file in `dest_path.parent()`, `fsync`s the file, sets
    /// executable permissions (`0o755` on Unix), and atomically renames it into `dest_path`. On
    /// any verification or I/O error, the temporary file is removed and `dest_path` is untouched.
    pub fn install_verified_binary(
        &self,
        manifest_id: BlobId,
        dest_path: &Path,
        policy: &BuildFetchPolicy<'_>,
    ) -> Result<WardenBuildManifest, PagerError> {
        let verified = self.fetch_verified_bytes(manifest_id, policy)?;
        write_atomic_executable(dest_path, &verified.binary)?;
        Ok(verified.manifest)
    }

    fn verify_manifest_with_trust(
        &self,
        manifest_id: BlobId,
        policy: &BuildFetchPolicy<'_>,
        trust: &WardenBuildTrustStore,
    ) -> Result<WardenBuildManifest, PagerError> {
        let manifest = verify_warden_build_manifest(&self.store, &manifest_id, trust)?;

        if let Some(expected_arch) = policy.expected_arch
            && manifest.target_arch != expected_arch
        {
            return Err(PagerError::VerificationFailed(format!(
                "warden build target_arch '{}' does not match expected '{expected_arch}'",
                manifest.target_arch
            )));
        }

        let max_bytes = policy.max_binary_bytes.unwrap_or(self.max_binary_bytes);
        if manifest.binary_len > max_bytes {
            return Err(PagerError::OutOfBounds {
                offset: 0,
                len: manifest.binary_len,
                total: max_bytes,
            });
        }

        if !policy.allow_rollback
            && let Some(current_version) = policy.current_version
        {
            let cur = parse_build_version(current_version).ok_or_else(|| {
                PagerError::InvalidRequest(format!(
                    "cannot enforce monotonic build upgrade: unparseable current_version '{current_version}'"
                ))
            })?;
            let cand = parse_build_version(&manifest.build_version).ok_or_else(|| {
                PagerError::VerificationFailed(format!(
                    "cannot enforce monotonic build upgrade: unparseable candidate build_version '{}'",
                    manifest.build_version
                ))
            })?;
            if cand < cur {
                return Err(PagerError::VerificationFailed(format!(
                    "warden build downgrade rejected: candidate '{}' is older than current '{current_version}'",
                    manifest.build_version
                )));
            }
        }

        Ok(manifest)
    }
}

/// Parse a strict canonical `v<major>[.<minor>[.<patch>]]` build version into a comparable tuple.
///
/// Requires a lowercase `'v'` prefix and rejects leading zeros on multi-digit numeric components
/// (e.g. `"v0"`, `"v1"`, `"v10"`, `"v1.2.3"`, `"v2.0.0"` are accepted; `"v02"`, `"V2"`, `"2"`,
/// `"v1.02"`, `"v2.00"`, and `"v1-rc1"` are rejected).
pub fn parse_build_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.strip_prefix('v')?;
    let mut parts = trimmed.split('.');
    let major = parse_u64_digits(parts.next()?)?;
    let minor = match parts.next() {
        Some(p) => parse_u64_digits(p)?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(p) => parse_u64_digits(p)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_u64_digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse().ok()
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = fs::remove_file(p);
        }
    }
}

fn write_atomic_executable(dest_path: &Path, bytes: &[u8]) -> Result<(), PagerError> {
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = dest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".warden-install.tmp-{pid}-{n}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(PagerError::Io(e)),
        }
    };

    let mut guard = TempFileGuard::new(tmp_path.clone());
    file.write_all(bytes)?;
    #[cfg(unix)]
    {
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp_path, dest_path)?;
    guard.defuse();

    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_build_version;

    #[test]
    fn parse_build_version_enforces_strict_canonical_format() {
        assert_eq!(parse_build_version("v0"), Some((0, 0, 0)));
        assert_eq!(parse_build_version("v1"), Some((1, 0, 0)));
        assert_eq!(parse_build_version("v2"), Some((2, 0, 0)));
        assert_eq!(parse_build_version("v10"), Some((10, 0, 0)));
        assert_eq!(parse_build_version("v1.0"), Some((1, 0, 0)));
        assert_eq!(parse_build_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_build_version("v2.0.0"), Some((2, 0, 0)));

        for invalid in [
            "",
            "v",
            "2",
            "1.2.3",
            "V2",
            "V1.2.3",
            "v02",
            "v00",
            "v1.02",
            "v2.00",
            "v1.2.03",
            "v1-rc1",
            "v1.0.0-alpha",
            "custom",
            "v1.",
            "v1..2",
            "v1.2.3.4",
        ] {
            assert_eq!(
                parse_build_version(invalid),
                None,
                "expected '{invalid}' to be rejected"
            );
        }
    }
}
