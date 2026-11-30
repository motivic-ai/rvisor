//! OCI Distribution v1.1 registry pull client (`OciRegistryClient`, `ImageRef`, `TargetPlatform`,
//! `PullOptions`, `PullResult`, `pull_oci_image`).
//!
//! Fetches manifests (resolving multi-platform OCI Image Indexes / Docker Manifest Lists),
//! authenticates via `WWW-Authenticate: Bearer` (with per-scope token caching) or Basic / static
//! bearer auth, follows redirects while stripping `Authorization` across origin boundaries,
//! verifies SHA-256 digests of manifests, configs, and layer streams before applying them, and
//! ingests layers into a [`BlobStore`] as a content-addressed `RVIM` [`ImageIndex`](crate::ImageIndex)
//! with both per-blob (`store.head` before `store.put`) and per-layer deduplication.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, hex_encode};
use sha2::{Digest as _, Sha256};

use crate::error::ImageError;
use crate::format::ImageConfig;
use crate::ingest::{
    DEFAULT_MAX_LAYER_ENTRIES, DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES, IngestBudget, IngestOptions,
    IngestStats, LayerDelta, LayerExtractLimits, StoreRef, TreeState, extract_layer_delta,
    parse_image_config_json,
};
use crate::json::JsonValue;

const DEFAULT_DOCKER_REGISTRY: &str = "registry-1.docker.io";
const MANIFEST_ACCEPT_HEADER: &str = concat!(
    "application/vnd.oci.image.index.v1+json, ",
    "application/vnd.docker.distribution.manifest.list.v2+json, ",
    "application/vnd.oci.image.manifest.v1+json, ",
    "application/vnd.docker.distribution.manifest.v2+json"
);

const MAX_HEADER_LINES: usize = 256;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONFIG_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 1024 * 1024;
const MAX_OCI_INDEX_DEPTH: usize = 4;
const MAX_CACHED_TOKENS: usize = 256;
const MAX_CACHED_LAYERS: usize = 256;
const DEFAULT_MAX_REDIRECTS: usize = 10;
const DEFAULT_MAX_LAYER_COMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_TOKEN_TTL_SECS: u64 = 60;
const TOKEN_EXPIRY_SAFETY_MARGIN: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Image Reference Parsing (`ImageRef`)
// ---------------------------------------------------------------------------

/// Tag and/or digest selector on a parsed [`ImageRef`].
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ImageReference {
    Tag(String),
    Digest(String),
    TagAndDigest { tag: String, digest: String },
}

/// Canonical OCI image reference (`registry`, `repository`, and tag/digest selector).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ImageRef {
    /// Registry authority (`"registry-1.docker.io"`, `"ghcr.io"`, `"localhost:5000"`, ...).
    pub registry: String,
    /// Repository path (`"library/ubuntu"`, `"org/app"`, `"myrepo"`, ...).
    pub repository: String,
    /// Tag, digest, or tag+digest reference.
    pub reference: ImageReference,
}

impl ImageRef {
    /// Parse an OCI / Docker image reference string with standard Docker Hub normalization.
    ///
    /// Examples:
    /// - `"ubuntu:24.04"` -> `registry-1.docker.io/library/ubuntu:24.04`
    /// - `"alpine"` -> `registry-1.docker.io/library/alpine:latest`
    /// - `"ubuntu@sha256:..."` -> `registry-1.docker.io/library/ubuntu@sha256:...`
    /// - `"ghcr.io/org/app:v1@sha256:..."` -> `ghcr.io/org/app:v1@sha256:...`
    /// - `"localhost:5000/myrepo:dev"` -> `localhost:5000/myrepo:dev`
    pub fn parse(raw: &str) -> Result<Self, ImageError> {
        if raw.is_empty()
            || raw
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(ImageError::InvalidImageRef(format!(
                "image reference {raw:?} is empty or contains whitespace/control characters"
            )));
        }

        // Split off optional `@digest` first because digests contain `:`.
        let (before_digest, digest_opt) = match raw.split_once('@') {
            Some((left, digest)) => {
                validate_oci_digest(digest)?;
                (left, Some(digest.to_owned()))
            }
            None => (raw, None),
        };

        if before_digest.is_empty() {
            return Err(ImageError::InvalidImageRef(format!(
                "image reference {raw:?} missing repository name"
            )));
        }

        // Split off optional `:tag`, searching only AFTER the last `/` so registry ports like
        // `localhost:5000/repo` are not mistaken for tags.
        let last_slash = before_digest.rfind('/');
        let tag_search_start = last_slash.map_or(0, |i| i + 1);
        let (name_part, tag_opt) = match before_digest[tag_search_start..].find(':') {
            Some(rel_colon) => {
                let colon = tag_search_start + rel_colon;
                let tag = &before_digest[colon + 1..];
                validate_oci_tag(tag)?;
                (&before_digest[..colon], Some(tag.to_owned()))
            }
            None => (before_digest, None),
        };

        if name_part.is_empty() {
            return Err(ImageError::InvalidImageRef(format!(
                "image reference {raw:?} missing repository name"
            )));
        }

        // Split into `(registry, repository)` following Docker distribution/reference rules.
        let (mut registry, mut repository) = match name_part.split_once('/') {
            None => (
                DEFAULT_DOCKER_REGISTRY.to_owned(),
                format!("library/{name_part}"),
            ),
            Some((first, rest)) => {
                let is_registry = first.eq_ignore_ascii_case("localhost")
                    || first.contains('.')
                    || first.contains(':');
                if is_registry {
                    validate_registry_authority(first)?;
                    let norm_reg = if first.eq_ignore_ascii_case("docker.io")
                        || first.eq_ignore_ascii_case("index.docker.io")
                    {
                        DEFAULT_DOCKER_REGISTRY.to_owned()
                    } else {
                        first.to_ascii_lowercase()
                    };
                    (norm_reg, rest.to_owned())
                } else {
                    (DEFAULT_DOCKER_REGISTRY.to_owned(), name_part.to_owned())
                }
            }
        };

        if registry == DEFAULT_DOCKER_REGISTRY && !repository.contains('/') {
            repository = format!("library/{repository}");
        }
        registry = registry.to_ascii_lowercase();
        validate_repository_path(&repository)?;

        let reference = match (tag_opt, digest_opt) {
            (Some(tag), Some(digest)) => ImageReference::TagAndDigest { tag, digest },
            (Some(tag), None) => ImageReference::Tag(tag),
            (None, Some(digest)) => ImageReference::Digest(digest),
            (None, None) => ImageReference::Tag("latest".to_owned()),
        };

        Ok(Self {
            registry,
            repository,
            reference,
        })
    }

    /// Return the reference segment to request from `/v2/<repo>/manifests/<ref>`
    /// (prefers digest when present).
    pub fn manifest_reference(&self) -> &str {
        match &self.reference {
            ImageReference::Tag(t) => t,
            ImageReference::Digest(d) => d,
            ImageReference::TagAndDigest { digest, .. } => digest,
        }
    }

    /// Return the expected digest if this reference pins an explicit `@sha256:...` digest.
    pub fn expected_digest(&self) -> Option<&str> {
        match &self.reference {
            ImageReference::Tag(_) => None,
            ImageReference::Digest(d) => Some(d),
            ImageReference::TagAndDigest { digest, .. } => Some(digest),
        }
    }
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        match &self.reference {
            ImageReference::Tag(t) => write!(f, ":{t}"),
            ImageReference::Digest(d) => write!(f, "@{d}"),
            ImageReference::TagAndDigest { tag, digest } => write!(f, ":{tag}@{digest}"),
        }
    }
}

fn validate_registry_authority(authority: &str) -> Result<(), ImageError> {
    if authority.is_empty()
        || authority.starts_with(':')
        || authority.ends_with(':')
        || authority.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(b, b'?' | b'#' | b'@' | b'/')
        })
    {
        return Err(ImageError::InvalidImageRef(format!(
            "invalid registry host {authority:?}"
        )));
    }
    if let Some((host, port_str)) = split_authority_host_port(authority) {
        if !is_valid_host(host) {
            return Err(ImageError::InvalidImageRef(format!(
                "invalid registry host {host:?} in {authority:?}"
            )));
        }
        if let Some(port) = port_str {
            let parsed: u16 = port.parse().map_err(|_| {
                ImageError::InvalidImageRef(format!("invalid registry port in {authority:?}"))
            })?;
            if parsed == 0 {
                return Err(ImageError::InvalidImageRef(format!(
                    "registry port cannot be 0 in {authority:?}"
                )));
            }
        }
    } else {
        return Err(ImageError::InvalidImageRef(format!(
            "malformed registry authority {authority:?}"
        )));
    }
    Ok(())
}

fn is_valid_host(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'));
    }
    if host.contains('[') || host.contains(']') || host.contains(':') {
        return false;
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn split_authority_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = &authority[..close + 2];
        let rest = &after_open[close + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port = rest.strip_prefix(':')?;
        return Some((host, Some(port)));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h, Some(p))),
        None => Some((authority, None)),
    }
}

fn validate_repository_path(repo: &str) -> Result<(), ImageError> {
    if repo.is_empty() || repo.starts_with('/') || repo.ends_with('/') {
        return Err(ImageError::InvalidImageRef(format!(
            "invalid repository path {repo:?}"
        )));
    }
    for seg in repo.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ImageError::InvalidImageRef(format!(
                "invalid repository segment {seg:?} in {repo:?}"
            )));
        }
        let bytes = seg.as_bytes();
        if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
            return Err(ImageError::InvalidImageRef(format!(
                "repository segment {seg:?} must start with lowercase ASCII alphanumeric"
            )));
        }
        if !bytes.last().unwrap().is_ascii_lowercase() && !bytes.last().unwrap().is_ascii_digit() {
            return Err(ImageError::InvalidImageRef(format!(
                "repository segment {seg:?} must end with lowercase ASCII alphanumeric"
            )));
        }
        if !bytes.iter().all(|&b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        }) {
            return Err(ImageError::InvalidImageRef(format!(
                "repository segment {seg:?} contains invalid characters (must be lowercase OCI name)"
            )));
        }
    }
    Ok(())
}

fn validate_oci_tag(tag: &str) -> Result<(), ImageError> {
    if tag.is_empty() || tag.len() > 128 {
        return Err(ImageError::InvalidImageRef(format!(
            "invalid OCI tag {tag:?}"
        )));
    }
    let bytes = tag.as_bytes();
    if !(bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_') {
        return Err(ImageError::InvalidImageRef(format!(
            "OCI tag {tag:?} must start with alphanumeric or '_'"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(ImageError::InvalidImageRef(format!(
            "OCI tag {tag:?} contains invalid characters"
        )));
    }
    Ok(())
}

pub(crate) fn validate_oci_digest(digest: &str) -> Result<(&str, &str), ImageError> {
    let Some((alg, hex)) = digest.split_once(':') else {
        return Err(ImageError::InvalidImageRef(format!(
            "invalid OCI digest {digest:?}: missing ':'"
        )));
    };
    let valid_hex = !hex.is_empty()
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let expected_len = match alg {
        "sha256" => Some(64),
        "sha512" => Some(128),
        _ => None,
    };
    if !valid_hex || expected_len != Some(hex.len()) {
        return Err(ImageError::InvalidImageRef(format!(
            "invalid OCI digest {digest:?}: expected sha256 (64 lowercase hex) or sha512 (128 lowercase hex)"
        )));
    }
    Ok((alg, hex))
}

// ---------------------------------------------------------------------------
// Target Platform Selection (`TargetPlatform`)
// ---------------------------------------------------------------------------

/// OCI target platform (`os/arch[/variant]`) used for multi-platform index selection and build
/// step cache keys.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TargetPlatform {
    pub os: String,
    pub arch: String,
    pub variant: Option<String>,
}

impl Default for TargetPlatform {
    fn default() -> Self {
        Self::host_linux()
    }
}

impl TargetPlatform {
    /// Construct a [`TargetPlatform`], normalizing architecture aliases and empty variants.
    pub fn new(os: impl Into<String>, arch: impl Into<String>, variant: Option<String>) -> Self {
        Self {
            os: os.into().to_ascii_lowercase(),
            arch: normalize_oci_arch(&arch.into()),
            variant: variant
                .filter(|v| !v.is_empty())
                .map(|v| v.to_ascii_lowercase()),
        }
    }

    /// Return the default Linux target platform matching the host CPU architecture
    /// (`linux/amd64` on x86_64, `linux/arm64` on aarch64).
    pub fn host_linux() -> Self {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            "x86" => "386",
            "arm" => "arm",
            "riscv64" => "riscv64",
            "s390x" => "s390x",
            "powerpc64" => "ppc64le",
            other => other,
        };
        Self {
            os: "linux".to_owned(),
            arch: arch.to_owned(),
            variant: None,
        }
    }

    /// Parse a platform string of the form `<os>/<arch>` or `<os>/<arch>/<variant>`.
    pub fn parse(spec: &str) -> Result<Self, ImageError> {
        let trimmed = spec.trim();
        let parts: Vec<&str> = trimmed.split('/').collect();
        match parts.as_slice() {
            [os, arch] if !os.is_empty() && !arch.is_empty() => Ok(Self {
                os: os.to_ascii_lowercase(),
                arch: normalize_oci_arch(arch),
                variant: None,
            }),
            [os, arch, variant] if !os.is_empty() && !arch.is_empty() && !variant.is_empty() => {
                Ok(Self {
                    os: os.to_ascii_lowercase(),
                    arch: normalize_oci_arch(arch),
                    variant: Some(variant.to_ascii_lowercase()),
                })
            }
            _ => Err(ImageError::InvalidImageRef(format!(
                "invalid target platform {spec:?}: expected <os>/<arch>[/<variant>]"
            ))),
        }
    }

    /// Check whether an OCI descriptor platform matches this target, returning match quality
    /// (`Some(2)` for exact variant match, `Some(1)` for normalized arm64/v8 match, `None` for
    /// no match).
    pub(crate) fn match_score(
        &self,
        desc_os: &str,
        desc_arch: &str,
        desc_variant: Option<&str>,
    ) -> Option<u8> {
        if !self.os.eq_ignore_ascii_case(desc_os) {
            return None;
        }
        let norm_arch = normalize_oci_arch(desc_arch);
        if !self.arch.eq_ignore_ascii_case(&norm_arch) {
            return None;
        }

        let target_v = self.variant.as_deref().filter(|v| !v.is_empty());
        let desc_v = desc_variant.filter(|v| !v.is_empty());

        match (target_v, desc_v) {
            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => Some(2),
            (None, None) => Some(2),
            // OCI arm64 commonly writes either no variant or variant "v8".
            (None, Some(v)) | (Some(v), None)
                if self.arch == "arm64" && v.eq_ignore_ascii_case("v8") =>
            {
                Some(1)
            }
            (None, Some(v)) | (Some(v), None)
                if self.arch == "arm" && v.eq_ignore_ascii_case("v7") =>
            {
                Some(1)
            }
            _ => None,
        }
    }
}

impl fmt::Display for TargetPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.variant {
            Some(v) if !v.is_empty() => write!(f, "{}/{}/{}", self.os, self.arch, v),
            _ => write!(f, "{}/{}", self.os, self.arch),
        }
    }
}

fn normalize_oci_arch(arch: &str) -> String {
    match arch.to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "amd64".to_owned(),
        "aarch64" | "arm64" => "arm64".to_owned(),
        "i386" | "386" => "386".to_owned(),
        other => other.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Pluggable HTTP/HTTPS Registry Transport (`RegistryHttpTransport`)
// ---------------------------------------------------------------------------

/// Outgoing HTTP/HTTPS request sent through a [`RegistryHttpTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// Incoming HTTP/HTTPS streaming response returned by a [`RegistryHttpTransport`].
pub struct RegistryResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

impl RegistryResponse {
    /// Look up the first response header matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Read the complete body up to `max_bytes`, returning an error if the limit is exceeded.
    pub fn read_body_limited(&mut self, max_bytes: usize) -> Result<Vec<u8>, ImageError> {
        let mut out = Vec::new();
        let mut limited = (&mut self.body).take((max_bytes as u64) + 1);
        limited.read_to_end(&mut out)?;
        if out.len() > max_bytes {
            return Err(ImageError::Registry {
                status: Some(self.status),
                message: format!("response body exceeded safety limit of {max_bytes} bytes"),
            });
        }
        Ok(out)
    }
}

/// Pluggable synchronous HTTP/HTTPS transport for [`OciRegistryClient`].
pub trait RegistryHttpTransport: Send + Sync {
    /// Send a single HTTP/HTTPS request without automatic redirect following (redirect handling
    /// and cross-origin `Authorization` stripping are enforced by [`OciRegistryClient`]).
    fn send(&self, req: RegistryRequest) -> Result<RegistryResponse, ImageError>;
}

/// Pure-Rust synchronous HTTP/1.1 + HTTPS (`rustls` + `webpki-roots` + `ring`) transport.
///
/// Supports `Content-Length`, streaming `Transfer-Encoding: chunked`, and configurable connect
/// and I/O timeouts.
#[derive(Clone)]
pub struct HttpRegistryTransport {
    connect_timeout: Duration,
    io_timeout: Duration,
    tls_config: Arc<rustls::ClientConfig>,
}

impl fmt::Debug for HttpRegistryTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRegistryTransport")
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .finish()
    }
}

impl Default for HttpRegistryTransport {
    fn default() -> Self {
        Self::new(DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT)
    }
}

impl HttpRegistryTransport {
    /// Construct a transport using Mozilla's WebPKI root certificates (`webpki-roots`) and
    /// `rustls`'s `ring` crypto provider.
    pub fn new(connect_timeout: Duration, io_timeout: Duration) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();

        Self {
            connect_timeout,
            io_timeout,
            tls_config: Arc::new(tls_config),
        }
    }

    /// Construct a transport with a custom [`rustls::ClientConfig`] (for example, private CAs).
    pub fn with_tls_config(
        connect_timeout: Duration,
        io_timeout: Duration,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> Self {
        Self {
            connect_timeout,
            io_timeout,
            tls_config,
        }
    }
}

enum TransportStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for TransportStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for TransportStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

impl RegistryHttpTransport for HttpRegistryTransport {
    fn send(&self, req: RegistryRequest) -> Result<RegistryResponse, ImageError> {
        validate_http_token("method", &req.method)?;
        for (k, v) in &req.headers {
            validate_http_token("header name", k)?;
            validate_header_value(v)?;
        }

        let parsed = ParsedUrl::parse(&req.url)?;
        validate_request_field("target", &parsed.target)?;
        validate_request_field("host", &parsed.host_header)?;

        let tcp = connect_tcp(&parsed.connect_addr, self.connect_timeout, self.io_timeout)?;

        let mut stream = if parsed.scheme == "https" {
            let server_name = ServerName::try_from(parsed.sni_host.clone()).map_err(|e| {
                ImageError::Registry {
                    status: None,
                    message: format!("invalid TLS server name {:?}: {e}", parsed.sni_host),
                }
            })?;
            let conn = rustls::ClientConnection::new(Arc::clone(&self.tls_config), server_name)
                .map_err(|e| ImageError::Registry {
                    status: None,
                    message: format!("TLS connection setup failed: {e}"),
                })?;
            TransportStream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            TransportStream::Plain(tcp)
        };

        // Write HTTP/1.1 request head.
        let mut head = Vec::with_capacity(512);
        write!(head, "{} {} HTTP/1.1\r\n", req.method, parsed.target)?;
        write!(head, "Host: {}\r\n", parsed.host_header)?;
        head.extend_from_slice(b"Connection: close\r\n");
        let mut has_ua = false;
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("connection") {
                continue;
            }
            if k.eq_ignore_ascii_case("user-agent") {
                has_ua = true;
            }
            write!(head, "{k}: {v}\r\n")?;
        }
        if !has_ua {
            head.extend_from_slice(b"User-Agent: rvisor-image/0.1\r\n");
        }
        head.extend_from_slice(b"\r\n");
        stream.write_all(&head)?;
        stream.flush()?;

        // Read response status line and headers (skipping up to MAX_INTERIM_RESPONSES 1xx blocks).
        let mut reader = BufReader::new(stream);
        let mut interim_count = 0usize;
        let (status, headers) = loop {
            let status_line = read_http_line(&mut reader, MAX_HEADER_BYTES)?;
            let status = parse_status_code(&status_line)?;
            let mut headers = Vec::new();
            let mut total_bytes = status_line.len();
            loop {
                let line = read_http_line(&mut reader, MAX_HEADER_BYTES)?;
                if line.is_empty() {
                    break;
                }
                total_bytes = total_bytes.saturating_add(line.len());
                if headers.len() >= MAX_HEADER_LINES || total_bytes > MAX_HEADER_BYTES {
                    return Err(ImageError::Registry {
                        status: Some(status),
                        message: "HTTP response headers exceeded safety limit".into(),
                    });
                }
                let (name, val) = line.split_once(':').ok_or_else(|| ImageError::Registry {
                    status: Some(status),
                    message: format!("malformed HTTP header line: {line:?}"),
                })?;
                headers.push((name.trim().to_ascii_lowercase(), val.trim().to_owned()));
            }
            if (100..200).contains(&status) && status != 101 {
                interim_count += 1;
                if interim_count > MAX_INTERIM_RESPONSES {
                    return Err(ImageError::Registry {
                        status: Some(status),
                        message: format!(
                            "exceeded maximum HTTP 1xx interim responses ({MAX_INTERIM_RESPONSES})"
                        ),
                    });
                }
                continue;
            }
            break (status, headers);
        };

        let no_body = req.method.eq_ignore_ascii_case("HEAD")
            || status == 204
            || status == 304
            || (100..200).contains(&status);

        let body: Box<dyn Read + Send> = if no_body {
            Box::new(io::empty())
        } else if is_chunked(&headers) {
            Box::new(ChunkedBodyReader::new(reader))
        } else if let Some(cl) = parse_content_length(&headers, status)? {
            Box::new(ContentLengthReader {
                inner: reader,
                remaining: cl,
            })
        } else {
            Box::new(UntilEofReader { inner: reader })
        };

        Ok(RegistryResponse {
            status,
            headers,
            body,
        })
    }
}

fn connect_tcp(
    addr_str: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<TcpStream, ImageError> {
    let mut addrs = addr_str.to_socket_addrs()?;
    let mut last_err = None;
    for addr in addrs.by_ref() {
        match TcpStream::connect_timeout(&addr, connect_timeout) {
            Ok(stream) => {
                stream.set_read_timeout(Some(io_timeout))?;
                stream.set_write_timeout(Some(io_timeout))?;
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(ImageError::Io(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("could not resolve host {addr_str:?}"),
        )
    })))
}

struct ContentLengthReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for ContentLengthReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let max = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "HTTP response body truncated with {} bytes remaining",
                    self.remaining
                ),
            ));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

struct UntilEofReader<R> {
    inner: R,
}

impl<R: Read> Read for UntilEofReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            // Some HTTP/1.1 TLS servers close TCP without TLS close_notify when framing via EOF.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
            Err(e) => Err(e),
        }
    }
}

enum ChunkState {
    ReadSize,
    ReadData(u64),
    ReadDataCrlf,
    Done,
}

struct ChunkedBodyReader<R> {
    inner: R,
    state: ChunkState,
}

impl<R: BufRead> ChunkedBodyReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            state: ChunkState::ReadSize,
        }
    }
}

impl<R: BufRead> Read for ChunkedBodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            match self.state {
                ChunkState::Done => return Ok(0),
                ChunkState::ReadSize => {
                    let line = read_http_line_io(&mut self.inner, 1024)?;
                    let size_hex = line.split(';').next().unwrap_or("").trim();
                    let chunk_len = u64::from_str_radix(size_hex, 16).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size {size_hex:?}: {e}"),
                        )
                    })?;
                    if chunk_len == 0 {
                        // Drain optional trailer lines until empty line, enforcing header limits.
                        let mut trailer_lines = 0usize;
                        let mut trailer_bytes = 0usize;
                        loop {
                            let trailer = read_http_line_io(&mut self.inner, MAX_HEADER_BYTES)?;
                            if trailer.is_empty() {
                                break;
                            }
                            trailer_lines += 1;
                            trailer_bytes = trailer_bytes.saturating_add(trailer.len());
                            if trailer_lines > MAX_HEADER_LINES || trailer_bytes > MAX_HEADER_BYTES
                            {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "HTTP chunked trailers exceeded safety limit",
                                ));
                            }
                        }
                        self.state = ChunkState::Done;
                        return Ok(0);
                    }
                    self.state = ChunkState::ReadData(chunk_len);
                }
                ChunkState::ReadData(rem) => {
                    let max = (buf.len() as u64).min(rem) as usize;
                    let n = self.inner.read(&mut buf[..max])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF inside HTTP chunk",
                        ));
                    }
                    let next_rem = rem - n as u64;
                    if next_rem == 0 {
                        self.state = ChunkState::ReadDataCrlf;
                    } else {
                        self.state = ChunkState::ReadData(next_rem);
                    }
                    return Ok(n);
                }
                ChunkState::ReadDataCrlf => {
                    let mut crlf = [0u8; 2];
                    self.inner.read_exact(&mut crlf)?;
                    if crlf != *b"\r\n" {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "missing CRLF after HTTP chunk payload",
                        ));
                    }
                    self.state = ChunkState::ReadSize;
                }
            }
        }
    }
}

fn validate_http_token(field: &str, value: &str) -> Result<(), ImageError> {
    if value.is_empty()
        || !value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(ImageError::Registry {
            status: None,
            message: format!("HTTP {field} contains invalid token character: {value:?}"),
        });
    }
    Ok(())
}

fn validate_header_value(value: &str) -> Result<(), ImageError> {
    if value
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
    {
        return Err(ImageError::Registry {
            status: None,
            message: "HTTP header value contains forbidden control character".into(),
        });
    }
    Ok(())
}

fn validate_request_field(field: &str, value: &str) -> Result<(), ImageError> {
    if value.is_empty() || value.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ImageError::Registry {
            status: None,
            message: format!("HTTP {field} contains whitespace or control character"),
        });
    }
    Ok(())
}

fn parse_content_length(
    headers: &[(String, String)],
    status: u16,
) -> Result<Option<u64>, ImageError> {
    let mut parsed: Option<u64> = None;
    for (k, v) in headers {
        if !k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        for part in v.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ImageError::Registry {
                    status: Some(status),
                    message: format!("invalid Content-Length {v:?}"),
                });
            }
            let val: u64 = trimmed.parse().map_err(|e| ImageError::Registry {
                status: Some(status),
                message: format!("invalid Content-Length {v:?}: {e}"),
            })?;
            if let Some(prev) = parsed
                && prev != val
            {
                return Err(ImageError::Registry {
                    status: Some(status),
                    message: format!(
                        "conflicting duplicate Content-Length headers ({prev} vs {val})"
                    ),
                });
            }
            parsed = Some(val);
        }
    }
    Ok(parsed)
}

fn read_http_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, ImageError> {
    read_http_line_io(reader, max_len).map_err(ImageError::Io)
}

fn read_http_line_io<R: BufRead>(reader: &mut R, max_len: usize) -> io::Result<String> {
    let mut raw = Vec::new();
    let mut total = 0usize;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if raw.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading HTTP header line",
                ));
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            total = total.saturating_add(pos + 1);
            if total > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP line exceeded maximum length",
                ));
            }
            raw.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = buf.len();
        total = total.saturating_add(len);
        if total > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP line exceeded maximum length",
            ));
        }
        raw.extend_from_slice(buf);
        reader.consume(len);
    }
    if raw.ends_with(b"\r") {
        raw.pop();
    }
    String::from_utf8(raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HTTP line is not valid UTF-8: {e}"),
        )
    })
}

fn parse_status_code(line: &str) -> Result<u16, ImageError> {
    let mut parts = line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(ImageError::Registry {
            status: None,
            message: format!("unsupported HTTP response status line: {line:?}"),
        });
    }
    let code_str = parts.next().ok_or_else(|| ImageError::Registry {
        status: None,
        message: format!("missing HTTP status code in {line:?}"),
    })?;
    code_str.parse::<u16>().map_err(|e| ImageError::Registry {
        status: None,
        message: format!("invalid HTTP status code {code_str:?}: {e}"),
    })
}

fn is_chunked(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding")
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
    })
}

// ---------------------------------------------------------------------------
// URL Parsing & Redirect Origin Comparison
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedUrl {
    scheme: String,
    host_lower: String,
    sni_host: String,
    port: u16,
    connect_addr: String,
    host_header: String,
    target: String,
}

impl ParsedUrl {
    fn parse(url: &str) -> Result<Self, ImageError> {
        let (scheme_raw, rest) = url.split_once("://").ok_or_else(|| ImageError::Registry {
            status: None,
            message: format!("invalid URL {url:?}: missing scheme"),
        })?;
        let scheme = scheme_raw.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => 80u16,
            "https" => 443u16,
            other => {
                return Err(ImageError::Registry {
                    status: None,
                    message: format!("unsupported URL scheme {other:?} in {url:?}"),
                });
            }
        };

        let (authority, target) = match rest.find(['/', '?']) {
            Some(pos) => {
                let auth = &rest[..pos];
                let tail = &rest[pos..];
                let without_frag = tail.split('#').next().unwrap_or("");
                let tgt = if without_frag.is_empty() {
                    "/".to_owned()
                } else if without_frag.starts_with('?') {
                    format!("/{without_frag}")
                } else {
                    without_frag.to_owned()
                };
                (auth, tgt)
            }
            None => (rest, "/".to_owned()),
        };

        if authority.contains('@')
            || authority.contains('#')
            || authority
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(ImageError::Registry {
                status: None,
                message: format!("malformed authority {authority:?} in URL {url:?}"),
            });
        }

        let (host_raw, port_opt) =
            split_authority_host_port(authority).ok_or_else(|| ImageError::Registry {
                status: None,
                message: format!("malformed authority {authority:?} in URL {url:?}"),
            })?;
        if !is_valid_host(host_raw) {
            return Err(ImageError::Registry {
                status: None,
                message: format!("invalid host {host_raw:?} in URL {url:?}"),
            });
        }
        let port = match port_opt {
            Some(p) => {
                let parsed: u16 = p.parse().map_err(|_| ImageError::Registry {
                    status: None,
                    message: format!("invalid port {p:?} in URL {url:?}"),
                })?;
                if parsed == 0 {
                    return Err(ImageError::Registry {
                        status: None,
                        message: format!("port cannot be 0 in URL {url:?}"),
                    });
                }
                parsed
            }
            None => default_port,
        };

        let host_lower = host_raw.to_ascii_lowercase();
        let sni_host = host_lower
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host_lower)
            .to_owned();

        let connect_addr = format!("{host_lower}:{port}");
        let host_header = if port == default_port {
            host_lower.clone()
        } else {
            format!("{host_lower}:{port}")
        };

        Ok(Self {
            scheme,
            host_lower,
            sni_host,
            port,
            connect_addr,
            host_header,
            target,
        })
    }

    fn origin(&self) -> (&str, &str, u16) {
        (&self.scheme, &self.host_lower, self.port)
    }

    fn resolve_location(&self, location: &str) -> Result<String, ImageError> {
        let loc = location.trim();
        if strip_ascii_prefix_ci(loc, "http://").is_some()
            || strip_ascii_prefix_ci(loc, "https://").is_some()
        {
            return Ok(loc.to_owned());
        }
        if let Some(after_slashes) = loc.strip_prefix("//") {
            return Ok(format!("{}://{after_slashes}", self.scheme));
        }
        if loc.starts_with('/') {
            return Ok(format!("{}://{}{loc}", self.scheme, self.host_header));
        }
        // Relative path against current target directory.
        let path_only = self.target.split('?').next().unwrap_or("/");
        let base_dir = match path_only.rfind('/') {
            Some(i) => &path_only[..=i],
            None => "/",
        };
        Ok(format!(
            "{}://{}{base_dir}{loc}",
            self.scheme, self.host_header
        ))
    }
}

// ---------------------------------------------------------------------------
// Authentication (`RegistryAuth`, `WWW-Authenticate` Bearer Challenge)
// ---------------------------------------------------------------------------

/// Credentials used when talking to an OCI registry or its token server.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum RegistryAuth {
    /// Anonymous pull (still performs anonymous `Bearer` token exchange when challenged).
    #[default]
    Anonymous,
    /// HTTP Basic credentials (sent to Bearer token servers or Basic-challenged registries).
    Basic { username: String, password: String },
    /// Static Bearer access token sent directly on registry requests.
    BearerToken(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BearerChallenge {
    pub realm: String,
    pub service: Option<String>,
    pub scope: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AuthChallenge {
    Bearer(BearerChallenge),
    Basic,
}

/// Parse an RFC 7235 `WWW-Authenticate` header (supporting `Bearer realm=...,service=...,scope=...`
/// and `Basic realm=...`).
fn parse_www_authenticate(header: &str) -> Option<AuthChallenge> {
    let trimmed = header.trim();
    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "Bearer")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        let params = parse_auth_params(rest.trim());
        let realm = params.get("realm")?.clone();
        return Some(AuthChallenge::Bearer(BearerChallenge {
            realm,
            service: params.get("service").cloned(),
            scope: params.get("scope").cloned(),
        }));
    }
    if let Some(rest) = strip_ascii_prefix_ci(trimmed, "Basic")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return Some(AuthChallenge::Basic);
    }
    None
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    debug_assert!(prefix.is_ascii());
    let head = s.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix.as_bytes()) {
        // Every matched byte is ASCII (< 0x80), so `prefix.len()` is a guaranteed char boundary.
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_auth_params(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() && chars[i] != ',' {
            i += 1;
        }
        let key: String = chars[key_start..i].iter().collect();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            // Skip past malformed token / next challenge name.
            while i < chars.len() && chars[i] != ',' {
                i += 1;
            }
            continue;
        }
        i += 1; // '='
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }

        let value = if i < chars.len() && chars[i] == '"' {
            i += 1;
            let mut val = String::new();
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    val.push(chars[i + 1]);
                    i += 2;
                } else if chars[i] == '"' {
                    i += 1;
                    break;
                } else {
                    val.push(chars[i]);
                    i += 1;
                }
            }
            val
        } else {
            let val_start = i;
            while i < chars.len() && chars[i] != ',' && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[val_start..i].iter().collect()
        };

        if !key.is_empty() {
            map.insert(key.to_ascii_lowercase(), value);
        }
    }

    map
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Pull Options, Stats, and Result
// ---------------------------------------------------------------------------

/// Options controlling an OCI registry pull.
#[derive(Clone, Debug)]
pub struct PullOptions {
    /// Target platform to select when resolving multi-platform OCI indexes.
    pub platform: TargetPlatform,
    /// Registry credentials (defaults to [`RegistryAuth::Anonymous`]).
    pub auth: RegistryAuth,
    /// Underlying `RVIM` image ingestion options (`blob_cap`, small-file packing).
    pub ingest: IngestOptions,
    /// Use plain `http://` instead of `https://` for the registry endpoint, Bearer token realms,
    /// and redirects (e.g. local test registries). Defaults to `false` (strict HTTPS-only).
    pub insecure_http: bool,
    /// Maximum number of HTTP redirects followed per request (defaults to 10).
    pub max_redirects: usize,
    /// Maximum compressed bytes permitted for any single layer download (defaults to 512 MiB).
    pub max_layer_compressed_bytes: u64,
    /// Maximum decompressed tar bytes permitted for any single layer (defaults to 2 GiB).
    pub max_layer_uncompressed_bytes: u64,
    /// Maximum tar entries permitted inside any single layer (defaults to 200,000).
    pub max_layer_entries: u64,
}

impl Default for PullOptions {
    fn default() -> Self {
        Self {
            platform: TargetPlatform::host_linux(),
            auth: RegistryAuth::Anonymous,
            ingest: IngestOptions::default(),
            insecure_http: false,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_layer_compressed_bytes: DEFAULT_MAX_LAYER_COMPRESSED_BYTES,
            max_layer_uncompressed_bytes: DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES,
            max_layer_entries: DEFAULT_MAX_LAYER_ENTRIES,
        }
    }
}

impl PullOptions {
    /// Set the target platform for multi-platform index selection.
    pub fn with_platform(mut self, platform: TargetPlatform) -> Self {
        self.platform = platform;
        self
    }

    /// Set registry authentication credentials.
    pub fn with_auth(mut self, auth: RegistryAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Override image ingestion options.
    pub fn with_ingest(mut self, ingest: IngestOptions) -> Self {
        self.ingest = ingest;
        self
    }

    /// Enable plain `http://` registry access.
    pub const fn with_insecure_http(mut self, insecure: bool) -> Self {
        self.insecure_http = insecure;
        self
    }

    /// Override the maximum compressed byte size per layer download.
    pub const fn with_max_layer_compressed_bytes(mut self, max_bytes: u64) -> Self {
        self.max_layer_compressed_bytes = max_bytes;
        self
    }

    /// Override the maximum decompressed byte size per layer (gzip zip-bomb defense).
    ///
    /// When only one of [`PullOptions::max_layer_uncompressed_bytes`] or
    /// [`IngestOptions::max_layer_uncompressed_bytes`] differs from the default, that
    /// customized value is used (so raising either field works without being clamped by the
    /// untouched default); when both are customized, the stricter (`min`) limit applies.
    pub const fn with_max_layer_uncompressed_bytes(mut self, max_bytes: u64) -> Self {
        self.max_layer_uncompressed_bytes = max_bytes;
        self
    }

    /// Override the maximum number of tar entries allowed inside a single layer.
    ///
    /// Uses the same single-override / dual-override `min` rule as
    /// [`Self::with_max_layer_uncompressed_bytes`].
    pub const fn with_max_layer_entries(mut self, max_entries: u64) -> Self {
        self.max_layer_entries = max_entries;
        self
    }
}

fn effective_layer_limit(pull_val: u64, ingest_val: u64, default_val: u64) -> u64 {
    match (pull_val != default_val, ingest_val != default_val) {
        (true, false) => pull_val,
        (false, true) => ingest_val,
        _ => pull_val.min(ingest_val),
    }
}

/// Statistics describing network transfer and deduplication during an OCI image pull.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PullStats {
    /// Canonical `sha256:...` digest of the resolved platform image manifest.
    pub manifest_digest: String,
    /// Total number of layers declared in the resolved image manifest.
    pub layers_total: u32,
    /// Number of layers satisfied directly from the client layer cache without re-downloading.
    pub layers_cached: u32,
    /// Total raw network bytes downloaded for manifests, config, and uncached layers.
    pub bytes_downloaded: u64,
    /// Number of data blobs already present in `BlobStore` and reused without writing.
    pub blobs_reused: u64,
    /// Number of new data blobs written to `BlobStore`.
    pub blobs_written: u64,
}

/// Result of pulling an OCI image into a [`BlobStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PullResult {
    /// Content-addressed [`BlobId`] of the ingested `IndexKind::ImageIndex` blob.
    pub image_id: BlobId,
    /// Canonical `sha256:...` digest of the resolved platform image manifest.
    pub manifest_digest: String,
    /// Optional `sha256:...` digest of the parent multi-platform OCI Image Index, if resolved
    /// through an index.
    pub index_digest: Option<String>,
    /// Parsed OCI image runtime configuration (`entrypoint`, `cmd`, `env`, `working_dir`, `user`).
    pub config: ImageConfig,
    /// Resulting `RVIM` image filesystem statistics.
    pub ingest_stats: IngestStats,
    /// Registry transfer and deduplication statistics.
    pub pull_stats: PullStats,
}

// ---------------------------------------------------------------------------
// Dedupe-Counting BlobStore Wrapper & Temp Layer File Guard
// ---------------------------------------------------------------------------

struct DedupeCountingStore<'a, S: BlobStore + ?Sized> {
    inner: &'a S,
    blobs_reused: AtomicU64,
    blobs_written: AtomicU64,
}

impl<'a, S: BlobStore + ?Sized> DedupeCountingStore<'a, S> {
    fn new(inner: &'a S) -> Self {
        Self {
            inner,
            blobs_reused: AtomicU64::new(0),
            blobs_written: AtomicU64::new(0),
        }
    }

    fn reused(&self) -> u64 {
        self.blobs_reused.load(Ordering::Relaxed)
    }

    fn written(&self) -> u64 {
        self.blobs_written.load(Ordering::Relaxed)
    }
}

impl<S: BlobStore + ?Sized> BlobStore for DedupeCountingStore<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if id.tag.class() == BlobClass::Data
            && let Some(meta) = self.inner.head(id)?
        {
            self.blobs_reused.fetch_add(1, Ordering::Relaxed);
            return Ok(meta);
        }
        let meta = self.inner.put(id, data)?;
        if id.tag.class() == BlobClass::Data {
            self.blobs_written.fetch_add(1, Ordering::Relaxed);
        }
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

struct TempLayerFile {
    path: PathBuf,
    file: File,
}

impl TempLayerFile {
    fn create() -> Result<Self, ImageError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let tmp_dir = std::env::temp_dir();
        loop {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = tmp_dir.join(format!("rvisor-oci-layer-{pid}-{seq}.tmp"));
            let mut open_opts = OpenOptions::new();
            open_opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open_opts.mode(0o600);
            }
            match open_opts.open(&path) {
                Ok(file) => return Ok(Self { path, file }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(ImageError::Io(e)),
            }
        }
    }
}

impl Drop for TempLayerFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// OCI Distribution v1.1 Pull Client (`OciRegistryClient`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CachedToken {
    token: String,
    expires_at: Instant,
    seq: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct TokenCacheKey {
    registry: String,
    scope: String,
    auth_fingerprint: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct LayerCacheKey {
    digest: String,
    blob_cap: usize,
    pack_small_files: bool,
    small_file_threshold: usize,
}

struct CachedLayerEntry {
    delta: Arc<LayerDelta>,
    seq: u64,
}

/// OCI Distribution v1.1 registry pull client with credential-isolated token caching and bounded
/// layer deduplication.
pub struct OciRegistryClient {
    transport: Arc<dyn RegistryHttpTransport>,
    tokens: Mutex<HashMap<TokenCacheKey, CachedToken>>,
    layer_cache: Mutex<HashMap<LayerCacheKey, CachedLayerEntry>>,
    cache_seq: AtomicU64,
}

impl fmt::Debug for OciRegistryClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OciRegistryClient").finish()
    }
}

impl Default for OciRegistryClient {
    fn default() -> Self {
        Self::new()
    }
}

impl OciRegistryClient {
    /// Construct a client using the built-in pure-Rust HTTP/HTTPS [`HttpRegistryTransport`].
    pub fn new() -> Self {
        Self::with_transport(Arc::new(HttpRegistryTransport::default()))
    }

    /// Construct a client backed by a custom [`RegistryHttpTransport`].
    pub fn with_transport(transport: Arc<dyn RegistryHttpTransport>) -> Self {
        Self {
            transport,
            tokens: Mutex::new(HashMap::new()),
            layer_cache: Mutex::new(HashMap::new()),
            cache_seq: AtomicU64::new(0),
        }
    }

    /// Pull an OCI image referenced by `image_ref` into `store`.
    pub fn pull_image<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        image_ref: &ImageRef,
        opts: &PullOptions,
    ) -> Result<PullResult, ImageError> {
        opts.ingest.validate()?;
        if opts.max_layer_uncompressed_bytes == 0 {
            return Err(ImageError::InvalidArchive(
                "max_layer_uncompressed_bytes must be greater than 0".into(),
            ));
        }
        if opts.max_layer_entries == 0 {
            return Err(ImageError::InvalidArchive(
                "max_layer_entries must be greater than 0".into(),
            ));
        }
        if let Some(exp) = image_ref.expected_digest() {
            require_sha256_digest(exp)?;
        }

        let scheme = if opts.insecure_http { "http" } else { "https" };
        let scope_hint = format!("repository:{}:pull", image_ref.repository);
        let mut bytes_downloaded = 0u64;

        // 1. Fetch manifest or multi-platform image index.
        let (manifest_json, manifest_digest, index_digest) = self.fetch_and_resolve_manifest(
            scheme,
            image_ref,
            &scope_hint,
            opts,
            &mut bytes_downloaded,
        )?;

        // 2. Fetch and SHA-256 verify config blob.
        let config = match manifest_json.get("config") {
            Some(cfg_desc) if !cfg_desc.is_null() => {
                let cfg_digest =
                    cfg_desc
                        .get_str("digest")
                        .ok_or_else(|| ImageError::Registry {
                            status: None,
                            message: "OCI image manifest config missing digest".into(),
                        })?;
                require_sha256_digest(cfg_digest)?;
                let cfg_url = format!(
                    "{scheme}://{}/v2/{}/blobs/{cfg_digest}",
                    image_ref.registry, image_ref.repository
                );
                let mut resp = self.send_authenticated(
                    "GET",
                    &cfg_url,
                    vec![],
                    &image_ref.registry,
                    &scope_hint,
                    opts,
                )?;
                if resp.status != 200 {
                    return Err(ImageError::Registry {
                        status: Some(resp.status),
                        message: format!("failed to fetch config blob {cfg_digest}"),
                    });
                }
                let cfg_bytes = resp.read_body_limited(MAX_CONFIG_BYTES)?;
                bytes_downloaded = bytes_downloaded.saturating_add(cfg_bytes.len() as u64);
                verify_sha256_digest(cfg_digest, &cfg_bytes)?;
                parse_image_config_json(&cfg_bytes)?
            }
            _ => ImageConfig::default(),
        };

        // 3. Download/verify or reuse each layer in exact order.
        let layers = manifest_json
            .get_array("layers")
            .ok_or_else(|| ImageError::Registry {
                status: None,
                message: "OCI image manifest missing layers array".into(),
            })?;
        let layers_total = u32::try_from(layers.len()).map_err(|_| ImageError::Registry {
            status: None,
            message: "manifest layer count exceeds u32".into(),
        })?;

        let dedupe_store = DedupeCountingStore::new(store);
        let budget = IngestBudget::new(&opts.ingest);
        let mut tree = TreeState::new(opts.ingest.max_total_inodes);
        let max_layer_uncompressed_bytes = effective_layer_limit(
            opts.max_layer_uncompressed_bytes,
            opts.ingest.max_layer_uncompressed_bytes,
            DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES,
        );
        let max_layer_entries = effective_layer_limit(
            opts.max_layer_entries,
            opts.ingest.max_layer_entries,
            DEFAULT_MAX_LAYER_ENTRIES,
        );
        let mut layers_cached = 0u32;
        let mut cached_reused_blobs: BTreeSet<BlobId> = BTreeSet::new();

        for (idx, layer_desc) in layers.iter().enumerate() {
            let layer_digest =
                layer_desc
                    .get_str("digest")
                    .ok_or_else(|| ImageError::Registry {
                        status: None,
                        message: format!("OCI manifest layers[{idx}] missing digest"),
                    })?;
            require_sha256_digest(layer_digest)?;

            let declared_size = layer_desc.get("size").and_then(JsonValue::as_u64);
            if let Some(sz) = declared_size
                && sz > opts.max_layer_compressed_bytes
            {
                return Err(ImageError::Registry {
                    status: None,
                    message: format!(
                        "layer {layer_digest} declared size ({sz} bytes) exceeds limit ({} bytes)",
                        opts.max_layer_compressed_bytes
                    ),
                });
            }

            let cache_key = LayerCacheKey {
                digest: layer_digest.to_owned(),
                blob_cap: opts.ingest.blob_cap,
                pack_small_files: opts.ingest.pack_small_files,
                small_file_threshold: opts.ingest.small_file_threshold,
            };

            let cached_hit = {
                let mut guard = self.layer_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get_mut(&cache_key) {
                    entry.seq = self.cache_seq.fetch_add(1, Ordering::Relaxed);
                    Some(Arc::clone(&entry.delta))
                } else {
                    None
                }
            };

            let delta = if let Some(cached) = cached_hit
                && all_blobs_exist(store, &cached.blob_ids)?
            {
                if cached.uncompressed_bytes > max_layer_uncompressed_bytes {
                    return Err(ImageError::InvalidArchive(format!(
                        "a decompressed layer is larger than the max_layer_uncompressed_bytes budget of {max_layer_uncompressed_bytes} bytes"
                    )));
                }
                if cached.entry_count > max_layer_entries {
                    return Err(ImageError::InvalidArchive(format!(
                        "tar layer has more entries than the max_layer_entries budget of {max_layer_entries}"
                    )));
                }
                budget.charge(cached.uncompressed_bytes)?;
                layers_cached += 1;
                for &id in &cached.blob_ids {
                    cached_reused_blobs.insert(id);
                }
                cached
            } else {
                let layer_url = format!(
                    "{scheme}://{}/v2/{}/blobs/{layer_digest}",
                    image_ref.registry, image_ref.repository
                );
                let mut resp = self.send_authenticated(
                    "GET",
                    &layer_url,
                    vec![],
                    &image_ref.registry,
                    &scope_hint,
                    opts,
                )?;
                if resp.status != 200 {
                    return Err(ImageError::Registry {
                        status: Some(resp.status),
                        message: format!("failed to fetch layer blob {layer_digest}"),
                    });
                }

                // Stream layer into temp file while enforcing compressed size cap + SHA-256
                // verification BEFORE unpacking into the filesystem tree!
                let mut tmp = TempLayerFile::create()?;
                let (actual_digest, nbytes, magic) = stream_and_hash_to_file(
                    &mut resp.body,
                    &mut tmp.file,
                    declared_size.filter(|&sz| sz > 0),
                    opts.max_layer_compressed_bytes,
                )?;
                bytes_downloaded = bytes_downloaded.saturating_add(nbytes);

                if let Some(sz) = declared_size
                    && sz > 0
                    && nbytes != sz
                {
                    return Err(ImageError::Registry {
                        status: None,
                        message: format!(
                            "layer {layer_digest} byte length mismatch: manifest declared {sz}, downloaded {nbytes}"
                        ),
                    });
                }

                if actual_digest != layer_digest {
                    return Err(ImageError::DigestMismatch {
                        expected: layer_digest.to_owned(),
                        actual: actual_digest,
                    });
                }

                // Reject zstd layers explicitly with a clear diagnostic until zstd is enabled.
                if magic == [0x28, 0xb5, 0x2f, 0xfd] {
                    return Err(ImageError::InvalidArchive(format!(
                        "layer {layer_digest} uses zstd compression, which is not yet supported"
                    )));
                }

                tmp.file.seek(SeekFrom::Start(0))?;
                let extract_limits = LayerExtractLimits {
                    max_uncompressed_bytes: max_layer_uncompressed_bytes,
                    max_entries: max_layer_entries,
                };
                let extracted = Arc::new(extract_layer_delta(
                    &dedupe_store,
                    &tmp.file,
                    &opts.ingest,
                    extract_limits,
                    &budget,
                )?);
                self.insert_cached_layer(cache_key, Arc::clone(&extracted));
                extracted
            };

            tree.apply_layer_delta(&delta, (idx + 1) as u32)?;
        }

        // 4. Finalize `RVIM` ImageIndex and store in `BlobStore`.
        let store_ref = StoreRef(store);
        let ingest_res = tree.finalize(&store_ref, config.clone(), layers_total, &opts.ingest)?;

        let blobs_reused = dedupe_store
            .reused()
            .saturating_add(cached_reused_blobs.len() as u64);
        let blobs_written = dedupe_store.written();

        let pull_stats = PullStats {
            manifest_digest: manifest_digest.clone(),
            layers_total,
            layers_cached,
            bytes_downloaded,
            blobs_reused,
            blobs_written,
        };

        Ok(PullResult {
            image_id: ingest_res.image_id,
            manifest_digest,
            index_digest,
            config,
            ingest_stats: ingest_res.stats,
            pull_stats,
        })
    }

    fn insert_cached_layer(&self, key: LayerCacheKey, delta: Arc<LayerDelta>) {
        let seq = self.cache_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.layer_cache.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&key)
            && guard.len() >= MAX_CACHED_LAYERS
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.seq)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(key, CachedLayerEntry { delta, seq });
    }

    fn fetch_and_resolve_manifest(
        &self,
        scheme: &str,
        image_ref: &ImageRef,
        scope_hint: &str,
        opts: &PullOptions,
        bytes_downloaded: &mut u64,
    ) -> Result<(JsonValue, String, Option<String>), ImageError> {
        let mut current_ref = image_ref.manifest_reference().to_owned();
        let mut expected_digest = image_ref.expected_digest().map(str::to_owned);
        let mut index_digest: Option<String> = None;

        for depth in 0..=MAX_OCI_INDEX_DEPTH {
            if let Some(exp) = &expected_digest {
                require_sha256_digest(exp)?;
            }
            let url = format!(
                "{scheme}://{}/v2/{}/manifests/{current_ref}",
                image_ref.registry, image_ref.repository
            );
            let headers = vec![("Accept".to_owned(), MANIFEST_ACCEPT_HEADER.to_owned())];
            let mut resp = self.send_authenticated(
                "GET",
                &url,
                headers,
                &image_ref.registry,
                scope_hint,
                opts,
            )?;
            if resp.status != 200 {
                return Err(ImageError::Registry {
                    status: Some(resp.status),
                    message: format!(
                        "failed to fetch manifest {}/{} ({current_ref})",
                        image_ref.registry, image_ref.repository
                    ),
                });
            }
            let raw_bytes = resp.read_body_limited(MAX_MANIFEST_BYTES)?;
            *bytes_downloaded = bytes_downloaded.saturating_add(raw_bytes.len() as u64);

            let actual_digest = sha256_digest_string(&raw_bytes);
            if let Some(exp) = &expected_digest
                && exp != &actual_digest
            {
                return Err(ImageError::DigestMismatch {
                    expected: exp.clone(),
                    actual: actual_digest,
                });
            }

            let doc = JsonValue::parse_bytes(&raw_bytes)?;
            let is_index =
                doc.get_array("manifests").is_some() && doc.get_array("layers").is_none();
            if !is_index {
                return Ok((doc, actual_digest, index_digest));
            }

            if depth == MAX_OCI_INDEX_DEPTH {
                return Err(ImageError::Registry {
                    status: None,
                    message: "OCI image index nesting depth exceeded".into(),
                });
            }

            if index_digest.is_none() {
                index_digest = Some(actual_digest);
            }

            let child_digest = select_platform_manifest(&doc, &opts.platform)?;
            require_sha256_digest(&child_digest)?;
            current_ref = child_digest.clone();
            expected_digest = Some(child_digest);
        }

        unreachable!("loop terminates at MAX_OCI_INDEX_DEPTH")
    }

    /// Execute a registry HTTP request with credential-isolated token lookup, 401 challenge
    /// handling, and redirect following (stripping `Authorization` on cross-origin redirects and
    /// enforcing HTTPS when `!opts.insecure_http`).
    fn send_authenticated(
        &self,
        method: &str,
        url: &str,
        base_headers: Vec<(String, String)>,
        registry: &str,
        scope_hint: &str,
        opts: &PullOptions,
    ) -> Result<RegistryResponse, ImageError> {
        let initial_auth = self.initial_auth_header(registry, scope_hint, &opts.auth);
        let resp = self.send_following_redirects(
            method,
            url,
            &base_headers,
            initial_auth.as_deref(),
            opts.max_redirects,
            opts.insecure_http,
        )?;

        if resp.status != 401 {
            return Ok(resp);
        }

        let Some(www_auth) = resp.header("www-authenticate").map(str::to_owned) else {
            return Ok(resp);
        };
        drop(resp);

        let Some(challenge) = parse_www_authenticate(&www_auth) else {
            return Err(ImageError::Registry {
                status: Some(401),
                message: format!("unsupported WWW-Authenticate challenge: {www_auth:?}"),
            });
        };

        let retry_auth = match challenge {
            AuthChallenge::Basic => match &opts.auth {
                RegistryAuth::Basic { username, password } => {
                    let encoded = base64_encode(format!("{username}:{password}").as_bytes());
                    format!("Basic {encoded}")
                }
                _ => {
                    return Err(ImageError::Registry {
                        status: Some(401),
                        message: "registry requires Basic authentication".into(),
                    });
                }
            },
            AuthChallenge::Bearer(bearer) => {
                let token = self.fetch_bearer_token(registry, &bearer, opts)?;
                format!("Bearer {token}")
            }
        };

        self.send_following_redirects(
            method,
            url,
            &base_headers,
            Some(&retry_auth),
            opts.max_redirects,
            opts.insecure_http,
        )
    }

    fn initial_auth_header(
        &self,
        registry: &str,
        scope_hint: &str,
        auth: &RegistryAuth,
    ) -> Option<String> {
        // Explicit static `BearerToken` always takes precedence and bypasses cached tokens.
        if let RegistryAuth::BearerToken(t) = auth {
            return Some(format!("Bearer {t}"));
        }
        let fp = auth_fingerprint(auth);
        self.get_cached_token(registry, scope_hint, fp)
            .map(|tok| format!("Bearer {tok}"))
    }

    fn get_cached_token(&self, registry: &str, scope: &str, auth_fp: [u8; 32]) -> Option<String> {
        let mut guard = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let key = TokenCacheKey {
            registry: registry.to_owned(),
            scope: scope.to_owned(),
            auth_fingerprint: auth_fp,
        };
        let entry = guard.get_mut(&key)?;
        if Instant::now() + TOKEN_EXPIRY_SAFETY_MARGIN < entry.expires_at {
            entry.seq = self.cache_seq.fetch_add(1, Ordering::Relaxed);
            Some(entry.token.clone())
        } else {
            guard.remove(&key);
            None
        }
    }

    fn cache_token(
        &self,
        registry: &str,
        scope: &str,
        auth_fp: [u8; 32],
        token: String,
        ttl_secs: u64,
    ) {
        let now = Instant::now();
        let seq = self.cache_seq.fetch_add(1, Ordering::Relaxed);
        let key = TokenCacheKey {
            registry: registry.to_owned(),
            scope: scope.to_owned(),
            auth_fingerprint: auth_fp,
        };
        let mut guard = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&key) && guard.len() >= MAX_CACHED_TOKENS {
            // First purge expired tokens, then evict the oldest entry if still full.
            guard.retain(|_, v| now + TOKEN_EXPIRY_SAFETY_MARGIN < v.expires_at);
            if guard.len() >= MAX_CACHED_TOKENS
                && let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.seq)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(
            key,
            CachedToken {
                token,
                expires_at: now + Duration::from_secs(ttl_secs),
                seq,
            },
        );
    }

    fn fetch_bearer_token(
        &self,
        registry: &str,
        challenge: &BearerChallenge,
        opts: &PullOptions,
    ) -> Result<String, ImageError> {
        let parsed_realm = ParsedUrl::parse(&challenge.realm)?;
        if !opts.insecure_http && parsed_realm.scheme != "https" {
            return Err(ImageError::Registry {
                status: Some(401),
                message: format!(
                    "refusing non-HTTPS Bearer token realm {:?} when insecure_http is false",
                    challenge.realm
                ),
            });
        }

        let mut token_url = challenge.realm.clone();
        let mut has_query = token_url.contains('?');
        if let Some(service) = &challenge.service {
            token_url.push(if has_query { '&' } else { '?' });
            has_query = true;
            token_url.push_str("service=");
            token_url.push_str(&percent_encode_query(service));
        }
        if let Some(scope) = &challenge.scope {
            token_url.push(if has_query { '&' } else { '?' });
            token_url.push_str("scope=");
            token_url.push_str(&percent_encode_query(scope));
        }

        let token_auth = match &opts.auth {
            RegistryAuth::Basic { username, password } => {
                let encoded = base64_encode(format!("{username}:{password}").as_bytes());
                Some(format!("Basic {encoded}"))
            }
            RegistryAuth::BearerToken(t) => Some(format!("Bearer {t}")),
            RegistryAuth::Anonymous => None,
        };

        let mut resp = self.send_following_redirects(
            "GET",
            &token_url,
            &[],
            token_auth.as_deref(),
            opts.max_redirects,
            opts.insecure_http,
        )?;
        if resp.status != 200 {
            return Err(ImageError::Registry {
                status: Some(resp.status),
                message: format!(
                    "token server {} returned HTTP {}",
                    challenge.realm, resp.status
                ),
            });
        }
        let body = resp.read_body_limited(MAX_TOKEN_BYTES)?;
        let doc = JsonValue::parse_bytes(&body)?;
        let token = doc
            .get_str("token")
            .or_else(|| doc.get_str("access_token"))
            .ok_or_else(|| ImageError::Registry {
                status: Some(200),
                message: "token response missing `token` / `access_token` field".into(),
            })?
            .to_owned();
        let ttl = doc
            .get("expires_in")
            .and_then(JsonValue::as_u64)
            .unwrap_or(DEFAULT_TOKEN_TTL_SECS);

        // Cache exchanged Bearer tokens isolated by credential fingerprint (skipping explicit
        // static BearerToken overrides).
        if !matches!(opts.auth, RegistryAuth::BearerToken(_))
            && let Some(scope) = &challenge.scope
        {
            self.cache_token(
                registry,
                scope,
                auth_fingerprint(&opts.auth),
                token.clone(),
                ttl,
            );
        }
        Ok(token)
    }

    fn send_following_redirects(
        &self,
        method: &str,
        initial_url: &str,
        base_headers: &[(String, String)],
        auth_header: Option<&str>,
        max_redirects: usize,
        allow_insecure_http: bool,
    ) -> Result<RegistryResponse, ImageError> {
        let mut current_method = method.to_owned();
        let mut current_url = initial_url.to_owned();
        let mut current_auth: Option<String> = auth_header.map(str::to_owned);

        for hop in 0..=max_redirects {
            let parsed_cur = ParsedUrl::parse(&current_url)?;
            if !allow_insecure_http && parsed_cur.scheme != "https" {
                return Err(ImageError::Registry {
                    status: None,
                    message: format!(
                        "refusing non-HTTPS URL {:?} when insecure_http is false",
                        current_url
                    ),
                });
            }

            let mut headers = base_headers.to_vec();
            if let Some(auth) = &current_auth {
                headers.push(("Authorization".to_owned(), auth.clone()));
            }

            let resp = self.transport.send(RegistryRequest {
                method: current_method.clone(),
                url: current_url.clone(),
                headers,
            })?;

            if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(resp);
            }

            if hop == max_redirects {
                return Err(ImageError::Registry {
                    status: Some(resp.status),
                    message: format!("exceeded maximum redirect limit ({max_redirects})"),
                });
            }

            let location = resp
                .header("location")
                .ok_or_else(|| ImageError::Registry {
                    status: Some(resp.status),
                    message: "redirect response missing Location header".into(),
                })?
                .to_owned();

            if resp.status == 303 && !current_method.eq_ignore_ascii_case("HEAD") {
                current_method = "GET".to_owned();
            }

            let next_url = parsed_cur.resolve_location(&location)?;
            let parsed_next = ParsedUrl::parse(&next_url)?;

            if !allow_insecure_http && parsed_next.scheme != "https" {
                return Err(ImageError::Registry {
                    status: Some(resp.status),
                    message: format!(
                        "refusing HTTPS-to-HTTP redirect downgrade to {:?} when insecure_http is false",
                        next_url
                    ),
                });
            }

            // CRITICAL SECURITY RULE: strip `Authorization` whenever redirecting to a different
            // origin (scheme, host, or port), e.g. Docker Hub -> Cloudflare/S3 signed blob URLs.
            if parsed_next.origin() != parsed_cur.origin() {
                current_auth = None;
            }

            current_url = next_url;
        }

        unreachable!("redirect loop terminates at max_redirects")
    }
}

fn auth_fingerprint(auth: &RegistryAuth) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"rvisor-oci-auth-v1\0");
    match auth {
        RegistryAuth::Anonymous => h.update([0u8]),
        RegistryAuth::Basic { username, password } => {
            h.update([1u8]);
            h.update((username.len() as u64).to_le_bytes());
            h.update(username.as_bytes());
            h.update((password.len() as u64).to_le_bytes());
            h.update(password.as_bytes());
        }
        RegistryAuth::BearerToken(tok) => {
            h.update([2u8]);
            h.update((tok.len() as u64).to_le_bytes());
            h.update(tok.as_bytes());
        }
    }
    h.finalize().into()
}

/// Convenience one-shot OCI image pull using a fresh [`OciRegistryClient`].
pub fn pull_oci_image<S: BlobStore + ?Sized>(
    store: &S,
    image_ref: &str,
    opts: &PullOptions,
) -> Result<PullResult, ImageError> {
    let parsed = ImageRef::parse(image_ref)?;
    let client = OciRegistryClient::new();
    client.pull_image(store, &parsed, opts)
}

// ---------------------------------------------------------------------------
// Manifest Selection & Digest Helpers
// ---------------------------------------------------------------------------

fn select_platform_manifest(
    index_doc: &JsonValue,
    target: &TargetPlatform,
) -> Result<String, ImageError> {
    let manifests = index_doc
        .get_array("manifests")
        .ok_or_else(|| ImageError::Registry {
            status: None,
            message: "OCI image index missing manifests array".into(),
        })?;

    let mut best: Option<(u8, String)> = None;
    let mut available: Vec<String> = Vec::new();

    for desc in manifests {
        let is_attestation = desc
            .get_object("annotations")
            .and_then(|a| a.get("vnd.docker.reference.type"))
            .and_then(JsonValue::as_str)
            == Some("attestation-manifest");
        if is_attestation {
            continue;
        }
        let Some(plat) = desc.get("platform") else {
            continue;
        };
        let Some(os) = plat.get_str("os") else {
            continue;
        };
        let Some(arch) = plat.get_str("architecture") else {
            continue;
        };
        if os == "unknown" || arch == "unknown" {
            continue;
        }
        let variant = plat.get_str("variant").filter(|v| !v.is_empty());
        let label = match variant {
            Some(v) => format!("{os}/{arch}/{v}"),
            None => format!("{os}/{arch}"),
        };
        available.push(label);

        if let Some(score) = target.match_score(os, arch, variant) {
            let digest = desc
                .get_str("digest")
                .ok_or_else(|| ImageError::Registry {
                    status: None,
                    message: "matching OCI index descriptor missing digest".into(),
                })?
                .to_owned();
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, digest));
            }
        }
    }

    match best {
        Some((_, digest)) => Ok(digest),
        None => Err(ImageError::PlatformNotFound {
            platform: target.to_string(),
            available,
        }),
    }
}

fn sha256_digest_string(bytes: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    format!("sha256:{}", hex_encode(&digest))
}

fn require_sha256_digest(digest: &str) -> Result<(), ImageError> {
    let (alg, _) = validate_oci_digest(digest)?;
    if alg != "sha256" {
        return Err(ImageError::Registry {
            status: None,
            message: format!("unsupported OCI digest algorithm {alg:?} (only sha256 is supported)"),
        });
    }
    Ok(())
}

fn verify_sha256_digest(expected: &str, bytes: &[u8]) -> Result<(), ImageError> {
    require_sha256_digest(expected)?;
    let actual = sha256_digest_string(bytes);
    if actual != expected {
        return Err(ImageError::DigestMismatch {
            expected: expected.to_owned(),
            actual,
        });
    }
    Ok(())
}

fn stream_and_hash_to_file(
    reader: &mut dyn Read,
    file: &mut File,
    declared_size: Option<u64>,
    max_bytes: u64,
) -> Result<(String, u64, [u8; 4]), ImageError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let mut magic = [0u8; 4];
    let mut magic_len = 0usize;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ImageError::Io(e)),
        };
        let next_total = total.saturating_add(n as u64);
        if next_total > max_bytes {
            return Err(ImageError::Registry {
                status: None,
                message: format!(
                    "compressed layer stream exceeded safety limit of {max_bytes} bytes"
                ),
            });
        }
        if let Some(sz) = declared_size
            && next_total > sz
        {
            return Err(ImageError::Registry {
                status: None,
                message: format!(
                    "compressed layer stream exceeded manifest declared size of {sz} bytes"
                ),
            });
        }
        if magic_len < 4 {
            let take = (4 - magic_len).min(n);
            magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
            magic_len += take;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        total = next_total;
    }
    file.flush()?;
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((format!("sha256:{}", hex_encode(&digest)), total, magic))
}

fn all_blobs_exist<S: BlobStore + ?Sized>(store: &S, ids: &[BlobId]) -> Result<bool, ImageError> {
    for id in ids {
        if store.head(id)?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_normalizes_image_refs() {
        let r1 = ImageRef::parse("ubuntu:24.04").unwrap();
        assert_eq!(r1.registry, "registry-1.docker.io");
        assert_eq!(r1.repository, "library/ubuntu");
        assert_eq!(r1.reference, ImageReference::Tag("24.04".into()));
        assert_eq!(r1.manifest_reference(), "24.04");
        assert_eq!(r1.expected_digest(), None);

        let r2 = ImageRef::parse("alpine").unwrap();
        assert_eq!(r2.registry, "registry-1.docker.io");
        assert_eq!(r2.repository, "library/alpine");
        assert_eq!(r2.reference, ImageReference::Tag("latest".into()));

        let digest = format!("sha256:{}", "a".repeat(64));
        let r3 = ImageRef::parse(&format!("ubuntu@{digest}")).unwrap();
        assert_eq!(r3.registry, "registry-1.docker.io");
        assert_eq!(r3.repository, "library/ubuntu");
        assert_eq!(r3.reference, ImageReference::Digest(digest.clone()));
        assert_eq!(r3.expected_digest(), Some(digest.as_str()));

        let r4 = ImageRef::parse(&format!("ghcr.io/org/app:v1@{digest}")).unwrap();
        assert_eq!(r4.registry, "ghcr.io");
        assert_eq!(r4.repository, "org/app");
        assert_eq!(
            r4.reference,
            ImageReference::TagAndDigest {
                tag: "v1".into(),
                digest: digest.clone(),
            }
        );
        assert_eq!(r4.manifest_reference(), digest);

        let r5 = ImageRef::parse("localhost:5000/myrepo:dev").unwrap();
        assert_eq!(r5.registry, "localhost:5000");
        assert_eq!(r5.repository, "myrepo");
        assert_eq!(r5.reference, ImageReference::Tag("dev".into()));

        let r6 = ImageRef::parse("localhost:5000/myrepo").unwrap();
        assert_eq!(r6.registry, "localhost:5000");
        assert_eq!(r6.repository, "myrepo");
        assert_eq!(r6.reference, ImageReference::Tag("latest".into()));

        let r7 = ImageRef::parse("docker.io/busybox:1.36").unwrap();
        assert_eq!(r7.registry, "registry-1.docker.io");
        assert_eq!(r7.repository, "library/busybox");

        // Nit #5: case-insensitive localhost authority.
        let r8 = ImageRef::parse("LOCALHOST/myrepo:dev").unwrap();
        assert_eq!(r8.registry, "localhost");
        assert_eq!(r8.repository, "myrepo");

        // Reject invalid refs (including Minor #5 host/authority validation)
        assert!(ImageRef::parse("").is_err());
        assert!(ImageRef::parse("ubuntu:24.04 extra").is_err());
        assert!(ImageRef::parse("UPPERCASE/repo:v1").is_err());
        assert!(ImageRef::parse("ubuntu:").is_err());
        assert!(ImageRef::parse("ubuntu@sha256:short").is_err());
        assert!(ImageRef::parse("ubuntu@md5:0123456789abcdef").is_err());
        assert!(ImageRef::parse("localhost:0/repo").is_err());
        assert!(ImageRef::parse("ghcr.io/org//app").is_err());
        assert!(ImageRef::parse("example.com?q=1/repo").is_err());
        assert!(ImageRef::parse("example.com#frag/repo").is_err());
        assert!(ImageRef::parse("user@example.com/repo").is_err());
    }

    #[test]
    fn parses_www_authenticate_bearer_challenges() {
        let hdr = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/ubuntu:pull""#;
        let parsed = parse_www_authenticate(hdr).expect("parse bearer");
        assert_eq!(
            parsed,
            AuthChallenge::Bearer(BearerChallenge {
                realm: "https://auth.docker.io/token".into(),
                service: Some("registry.docker.io".into()),
                scope: Some("repository:library/ubuntu:pull".into()),
            })
        );

        let basic = parse_www_authenticate(r#"Basic realm="private""#).expect("parse basic");
        assert_eq!(basic, AuthChallenge::Basic);

        // Blocking #2: non-ASCII WWW-Authenticate headers MUST NOT panic on UTF-8 char boundaries!
        assert_eq!(parse_www_authenticate("a€€"), None);
        assert_eq!(parse_www_authenticate("€Bearer realm=\"https://x\""), None);
        assert_eq!(parse_www_authenticate("éééé"), None);
    }

    #[test]
    fn platform_matching_handles_arm64_variant_normalization() {
        let arm64 = TargetPlatform::parse("linux/arm64").unwrap();
        assert_eq!(arm64.match_score("linux", "arm64", None), Some(2));
        assert_eq!(arm64.match_score("linux", "arm64", Some("v8")), Some(1));
        assert_eq!(arm64.match_score("linux", "amd64", None), None);

        let arm64v8 = TargetPlatform::parse("linux/arm64/v8").unwrap();
        assert_eq!(arm64v8.match_score("linux", "arm64", Some("v8")), Some(2));
        assert_eq!(arm64v8.match_score("linux", "arm64", None), Some(1));

        // Minor #6: TargetPlatform::new normalizes arch aliases and empty variant.
        let norm = TargetPlatform::new("Linux", "x86_64", Some(String::new()));
        assert_eq!(norm.os, "linux");
        assert_eq!(norm.arch, "amd64");
        assert_eq!(norm.variant, None);
    }

    #[test]
    fn base64_and_url_origin_helpers() {
        assert_eq!(base64_encode(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"abc"), "YWJj");

        let u1 = ParsedUrl::parse("https://registry-1.docker.io/v2/library/ubuntu/blobs/sha256:x")
            .unwrap();
        let u2 = ParsedUrl::parse("https://production.cloudflare.docker.com/blob?sig=1").unwrap();
        assert_ne!(u1.origin(), u2.origin());

        let rel = u1.resolve_location("/v2/other/path").unwrap();
        assert_eq!(rel, "https://registry-1.docker.io/v2/other/path");
        let parsed_rel = ParsedUrl::parse(&rel).unwrap();
        assert_eq!(u1.origin(), parsed_rel.origin());

        // Minor #5: uppercase scheme in Location, port 0, `#`/`@` in authority, conflicting CL.
        assert_eq!(
            u1.resolve_location("HTTPS://cdn.example/blob").unwrap(),
            "HTTPS://cdn.example/blob"
        );
        assert!(ParsedUrl::parse("https://example.com:0/v2/").is_err());
        assert!(ParsedUrl::parse("https://user@example.com/v2/").is_err());
        assert!(ParsedUrl::parse("https://example.com#evil/v2/").is_err());
        assert!(ParsedUrl::parse("https://example.com#evil").is_err());
        assert!(validate_http_token("method", "GET /").is_err());
        assert!(validate_http_token("header name", "Bad:Name").is_err());
        assert!(
            parse_content_length(
                &[
                    ("content-length".into(), "5".into()),
                    ("content-length".into(), "10".into()),
                ],
                200
            )
            .is_err()
        );
        assert_eq!(
            parse_content_length(
                &[
                    ("content-length".into(), "5".into()),
                    ("content-length".into(), "5".into()),
                ],
                200
            )
            .unwrap(),
            Some(5)
        );
    }

    #[test]
    fn effective_layer_limit_honors_single_side_raise_and_dual_override_min() {
        let def = DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES;
        // Unchanged defaults stay at default.
        assert_eq!(effective_layer_limit(def, def, def), def);
        // Raising via PullOptions alone is not clamped by untouched IngestOptions default.
        assert_eq!(effective_layer_limit(def * 2, def, def), def * 2);
        // Raising via IngestOptions alone is not clamped by untouched PullOptions default.
        assert_eq!(effective_layer_limit(def, def * 3, def), def * 3);
        // Lowering via either side alone applies that limit.
        assert_eq!(effective_layer_limit(1024, def, def), 1024);
        assert_eq!(effective_layer_limit(def, 2048, def), 2048);
        // Customizing both sides takes the stricter (min) value.
        assert_eq!(effective_layer_limit(def * 2, def * 4, def), def * 2);
        assert_eq!(effective_layer_limit(4096, 1024, def), 1024);
    }

    #[test]
    fn pull_image_rejects_zero_pull_layer_limits() {
        struct PanicTransport;
        impl RegistryHttpTransport for PanicTransport {
            fn send(&self, _req: RegistryRequest) -> Result<RegistryResponse, ImageError> {
                panic!("zero-limit validation must fail before network I/O")
            }
        }

        let client = OciRegistryClient::with_transport(Arc::new(PanicTransport));
        let store = rvisor_blob::MemoryStore::new();
        let img_ref = ImageRef::parse("registry.example/app:v1").unwrap();

        let err = client
            .pull_image(
                &store,
                &img_ref,
                &PullOptions::default().with_max_layer_uncompressed_bytes(0),
            )
            .unwrap_err();
        assert!(
            matches!(err, ImageError::InvalidArchive(ref msg) if msg.contains("max_layer_uncompressed_bytes")),
            "expected InvalidArchive for zero max_layer_uncompressed_bytes, got {err:?}"
        );

        let err = client
            .pull_image(
                &store,
                &img_ref,
                &PullOptions::default().with_max_layer_entries(0),
            )
            .unwrap_err();
        assert!(
            matches!(err, ImageError::InvalidArchive(ref msg) if msg.contains("max_layer_entries")),
            "expected InvalidArchive for zero max_layer_entries, got {err:?}"
        );
    }
}
