//! PEM encoding and atomic file writer helpers.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_common::base64::encode_std;

use crate::ca::{LeafSvid, TrustBundle};

use super::{PemSvidError, SvidPemPaths};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Encodes `der` as an RFC 7468 PEM block with 64-character base64 lines and a trailing newline.
pub fn encode_pem_block(label: &str, der: &[u8]) -> String {
    let b64 = encode_std(der);
    let lines = b64.len().div_ceil(64);
    let mut out = String::with_capacity(label.len() * 2 + 32 + b64.len() + lines);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

impl LeafSvid {
    /// Serializes this leaf SVID's certificate chain (`[leaf, intermediate, ...]`) as PEM
    /// `CERTIFICATE` blocks.
    pub fn cert_chain_pem(&self) -> String {
        let mut out = String::new();
        for cert in &self.cert_chain_der {
            out.push_str(&encode_pem_block("CERTIFICATE", cert.as_ref()));
        }
        out
    }

    /// Serializes this leaf SVID's PKCS#8 Ed25519 private key as a PEM `PRIVATE KEY` block.
    pub fn private_key_pem(&self) -> String {
        encode_pem_block("PRIVATE KEY", &self.private_key_pkcs8_der)
    }
}

impl TrustBundle {
    /// Serializes all trust anchor certificates in this bundle as PEM `CERTIFICATE` blocks.
    pub fn to_pem(&self) -> String {
        let mut out = String::new();
        for anchor in self.anchors() {
            out.push_str(&encode_pem_block("CERTIFICATE", &anchor.raw_der));
        }
        out
    }
}

/// Atomically writes `bundle` and `leaf` (certificate chain + PKCS#8 private key) to `paths`
/// using temp-file + rename in each destination directory.
///
/// On Unix, the private key file is written with mode `0o600`.
pub fn write_svid_pem_files(
    paths: &SvidPemPaths,
    leaf: &LeafSvid,
    bundle: &TrustBundle,
) -> Result<(), PemSvidError> {
    paths.validate()?;
    write_file_atomic(&paths.trust_bundle, bundle.to_pem().as_bytes(), false)?;
    write_file_atomic(&paths.private_key, leaf.private_key_pem().as_bytes(), true)?;
    write_file_atomic(&paths.cert_chain, leaf.cert_chain_pem().as_bytes(), false)?;
    Ok(())
}

fn write_file_atomic(path: &Path, contents: &[u8], secret: bool) -> Result<(), PemSvidError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("svid.pem");
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        if secret {
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|source| PemSvidError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        if let Err(source) = file.write_all(contents).and_then(|()| file.sync_all()) {
            let _ = fs::remove_file(&tmp_path);
            return Err(PemSvidError::Io {
                path: tmp_path,
                source,
            });
        }
    }

    #[cfg(not(unix))]
    {
        let _ = secret;
        if let Err(source) = fs::write(&tmp_path, contents) {
            let _ = fs::remove_file(&tmp_path);
            return Err(PemSvidError::Io {
                path: tmp_path,
                source,
            });
        }
    }

    if let Err(source) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(PemSvidError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}
