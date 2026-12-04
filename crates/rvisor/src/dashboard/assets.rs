use std::fs;
use std::net::TcpStream;
use std::path::{Component, Path};

use super::contains_ascii_ci;
use super::server::{ParsedRequest, ServerState, send_response};

pub(super) const MISSING_DIST_MESSAGE: &[u8] = b"Dashboard build directory (dashboard/dist) is missing. Run `npm run build` in dashboard/ first.\n";

const DISALLOWED_FILENAMES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "tsconfig.json",
    "vite.config.ts",
    "dev_server.py",
    "test_dev_server.py",
];

pub(super) fn handle_static(
    stream: &TcpStream,
    state: &ServerState,
    decoded_path: &str,
    req: &ParsedRequest,
    head_only: bool,
) {
    if !state.dist_dir.is_dir() {
        let _ = send_response(
            stream,
            503,
            "text/plain; charset=utf-8",
            MISSING_DIST_MESSAGE,
            head_only,
            &[],
            true,
        );
        return;
    }

    if decoded_path.contains('\\') {
        let _ = send_response(
            stream,
            400,
            "text/plain; charset=utf-8",
            b"bad path",
            head_only,
            &[],
            true,
        );
        return;
    }

    let rel = if decoded_path.is_empty() || decoded_path == "/" {
        "index.html"
    } else {
        decoded_path.trim_start_matches('/')
    };

    // Validate segments before touching the filesystem.
    let mut rel_segments: Vec<&str> = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == ".." {
            let _ = send_response(
                stream,
                403,
                "text/plain; charset=utf-8",
                b"forbidden",
                head_only,
                &[],
                true,
            );
            return;
        }
        if seg.starts_with('.') {
            let _ = send_response(
                stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                head_only,
                &[],
                true,
            );
            return;
        }
        rel_segments.push(seg);
    }

    if let Some(&last) = rel_segments.last()
        && is_disallowed_filename(last)
    {
        let _ = send_response(
            stream,
            404,
            "text/plain; charset=utf-8",
            b"not found",
            head_only,
            &[],
            true,
        );
        return;
    }

    let Ok(canonical_dist) = fs::canonicalize(&state.dist_dir) else {
        let _ = send_response(
            stream,
            503,
            "text/plain; charset=utf-8",
            MISSING_DIST_MESSAGE,
            head_only,
            &[],
            true,
        );
        return;
    };

    let mut candidate = state.dist_dir.clone();
    for seg in &rel_segments {
        candidate.push(seg);
    }

    if fs::symlink_metadata(&candidate).is_ok() {
        let Ok(canonical_candidate) = fs::canonicalize(&candidate) else {
            let _ = send_response(
                stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                head_only,
                &[],
                true,
            );
            return;
        };
        let Ok(rel_resolved) = canonical_candidate.strip_prefix(&canonical_dist) else {
            let _ = send_response(
                stream,
                403,
                "text/plain; charset=utf-8",
                b"forbidden",
                head_only,
                &[],
                true,
            );
            return;
        };

        for comp in rel_resolved.components() {
            if let Component::Normal(os_str) = comp
                && let Some(s) = os_str.to_str()
                && s.starts_with('.')
            {
                let _ = send_response(
                    stream,
                    404,
                    "text/plain; charset=utf-8",
                    b"not found",
                    head_only,
                    &[],
                    true,
                );
                return;
            }
        }
        if let Some(name) = rel_resolved.file_name().and_then(|s| s.to_str())
            && is_disallowed_filename(name)
        {
            let _ = send_response(
                stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                head_only,
                &[],
                true,
            );
            return;
        }

        if canonical_candidate.is_file() {
            let Some(ctype) = static_mime_type(&canonical_candidate) else {
                let _ = send_response(
                    stream,
                    404,
                    "text/plain; charset=utf-8",
                    b"not found",
                    head_only,
                    &[],
                    true,
                );
                return;
            };
            match fs::read(&canonical_candidate) {
                Ok(data) => {
                    let _ = send_response(stream, 200, ctype, &data, head_only, &[], false);
                }
                Err(_) => {
                    let _ = send_response(
                        stream,
                        404,
                        "text/plain; charset=utf-8",
                        b"not found",
                        head_only,
                        &[],
                        true,
                    );
                }
            }
            return;
        }
    }

    let normalized_rel = rel_segments.join("/");
    if normalized_rel == "index.html" {
        let _ = send_response(
            stream,
            503,
            "text/plain; charset=utf-8",
            MISSING_DIST_MESSAGE,
            head_only,
            &[],
            true,
        );
        return;
    }

    if is_navigation_request(&normalized_rel, req) {
        let index_path = state.dist_dir.join("index.html");
        let Ok(canonical_index) = fs::canonicalize(&index_path) else {
            let _ = send_response(
                stream,
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only,
                &[],
                true,
            );
            return;
        };
        if !canonical_index.starts_with(&canonical_dist) || !canonical_index.is_file() {
            let _ = send_response(
                stream,
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only,
                &[],
                true,
            );
            return;
        }
        match fs::read(&canonical_index) {
            Ok(data) => {
                let _ = send_response(
                    stream,
                    200,
                    "text/html; charset=utf-8",
                    &data,
                    head_only,
                    &[],
                    false,
                );
            }
            Err(_) => {
                let _ = send_response(
                    stream,
                    503,
                    "text/plain; charset=utf-8",
                    MISSING_DIST_MESSAGE,
                    head_only,
                    &[],
                    true,
                );
            }
        }
        return;
    }

    let _ = send_response(
        stream,
        404,
        "text/plain; charset=utf-8",
        b"not found",
        head_only,
        &[],
        true,
    );
}

fn is_navigation_request(normalized_rel: &str, req: &ParsedRequest) -> bool {
    let normalized = normalized_rel.trim_start_matches('/');
    if normalized == "assets" || normalized.starts_with("assets/") {
        return false;
    }
    let leaf = normalized.rsplit('/').next().unwrap_or(normalized);
    if leaf.contains('.') {
        return false;
    }
    if let Some(sec_fetch_mode) = req.header("sec-fetch-mode") {
        let trimmed = sec_fetch_mode.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("navigate") {
            return false;
        }
    }
    let Some(accept) = req.header("accept") else {
        return false;
    };
    contains_ascii_ci(accept, "text/html")
}

fn is_disallowed_filename(name: &str) -> bool {
    DISALLOWED_FILENAMES
        .iter()
        .any(|&d| name.eq_ignore_ascii_case(d))
}

fn static_mime_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "html" => Some("text/html; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "js" | "mjs" => Some("application/javascript; charset=utf-8"),
        "json" => Some("application/json; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "ico" => Some("image/x-icon"),
        "woff2" => Some("font/woff2"),
        "txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}
