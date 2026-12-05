//! Production S3 release packaging, Ed25519 manifest signing, and SigV4 upload/presigning.

pub mod manifest;
pub mod s3;

#[cfg(test)]
mod tests;

use std::fs;
use std::path::Path;

pub use manifest::{
    ReleaseArtifact, ReleaseManifest, ReleaseSource, ReleaseSourceConfig, SUPPORTED_ARCHES,
    generate_ed25519_keypair, normalize_arch, render_sha256sums, sha256_bytes, sha256_file,
    validate_arch, validate_path_segment, verify_sha256_file, verify_sha256sums,
};
pub use s3::{
    S3Credentials, S3Location, S3UploadOptions, SigV4Timestamp, SignedPutRequest, presign_get_url,
    sign_put_headers, upload_release_http, upload_signed_put,
};

use crate::util::write_file_atomic;

/// Output of [`package_release_dir`]: signed manifest, `SHA256SUMS`, and upload file payloads.
#[derive(Clone, Debug)]
pub struct PackagedRelease {
    pub manifest: ReleaseManifest,
    pub manifest_json: String,
    pub sha256sums: String,
    /// `(filename, payload_bytes, content_type)` ready for local write or S3 upload.
    pub files: Vec<(String, Vec<u8>, &'static str)>,
}

/// Package all regular files in `source_dir` into a signed `(version, arch)` release bundle.
///
/// If `out_dir` is provided, writes `<out_dir>/releases/<version>/<arch>/` atomically with
/// every artifact, `SHA256SUMS`, and `manifest.json`.
pub fn package_release_dir(
    version: &str,
    arch: &str,
    source_dir: &Path,
    signing_key_pkcs8: &[u8],
    created_at_unix_ms: u64,
    out_dir: Option<&Path>,
) -> Result<PackagedRelease, String> {
    let arch = normalize_arch(arch)?;
    validate_path_segment(version, "release version")?;
    let entries = fs::read_dir(source_dir).map_err(|e| {
        format!(
            "failed to read release source directory `{}`: {e}",
            source_dir.display()
        )
    })?;

    let mut file_paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname == "SHA256SUMS" || fname == "manifest.json" || fname.starts_with('.') {
            continue;
        }
        file_paths.push((fname.to_owned(), path));
    }
    file_paths.sort_by(|a, b| a.0.cmp(&b.0));
    if file_paths.is_empty() {
        return Err(format!(
            "release source directory `{}` contains no artifact files",
            source_dir.display()
        ));
    }

    let mut artifacts = Vec::with_capacity(file_paths.len());
    let mut files: Vec<(String, Vec<u8>, &'static str)> = Vec::with_capacity(file_paths.len() + 2);

    for (filename, path) in &file_paths {
        let bytes = fs::read(path)
            .map_err(|e| format!("failed to read artifact `{}`: {e}", path.display()))?;
        let sha256 = sha256_bytes(&bytes);
        let size_bytes = bytes.len() as u64;
        let name = artifact_logical_name(filename);
        artifacts.push(ReleaseArtifact {
            name,
            filename: filename.clone(),
            sha256,
            size_bytes,
        });
        let content_type = if filename.ends_with(".tar.gz") || filename.ends_with(".tgz") {
            "application/gzip"
        } else {
            "application/octet-stream"
        };
        files.push((filename.clone(), bytes, content_type));
    }

    let mut manifest = ReleaseManifest {
        version: version.to_owned(),
        arch: arch.to_owned(),
        artifacts,
        created_at_unix_ms,
        signature_ed25519_b64: String::new(),
        public_key_ed25519_b64: String::new(),
    };
    manifest.sign(signing_key_pkcs8)?;
    let manifest_json = manifest.to_json_pretty();
    let sha256sums = render_sha256sums(&manifest.artifacts);

    files.push((
        "SHA256SUMS".to_owned(),
        sha256sums.as_bytes().to_vec(),
        "text/plain; charset=utf-8",
    ));
    files.push((
        "manifest.json".to_owned(),
        manifest_json.as_bytes().to_vec(),
        "application/json",
    ));

    if let Some(base_out) = out_dir {
        let target_dir = base_out.join("releases").join(version).join(arch);
        fs::create_dir_all(&target_dir).map_err(|e| {
            format!(
                "failed to create output directory `{}`: {e}",
                target_dir.display()
            )
        })?;
        for (filename, bytes, _) in &files {
            if filename == "SHA256SUMS" || filename == "manifest.json" {
                continue;
            }
            fs::write(target_dir.join(filename), bytes)
                .map_err(|e| format!("failed to write `{filename}`: {e}"))?;
        }
        write_file_atomic(&target_dir.join("SHA256SUMS"), &sha256sums)?;
        write_file_atomic(&target_dir.join("manifest.json"), &manifest_json)?;
    }

    Ok(PackagedRelease {
        manifest,
        manifest_json,
        sha256sums,
        files,
    })
}

fn artifact_logical_name(filename: &str) -> String {
    filename
        .strip_suffix(".tar.gz")
        .or_else(|| filename.strip_suffix(".tgz"))
        .unwrap_or(filename)
        .to_owned()
}
