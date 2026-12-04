//! Repository policy verification: Rules 1/4/5, Rule H1 kernel DAG, toolchain and version alignment.

use std::fs;
use std::path::{Path, PathBuf};

use crate::gpu_checkpoint;
use crate::util::{BINARY_VERSION_TAG, DEV_DOCKERFILE};

/// Crates permitted to contain `unsafe` code (repo rule 4).
const UNSAFE_ALLOWLIST: &[&str] = &[
    "rvisor-kernel-table",
    "rvisor-kernel-frames",
    "rvisor-kernel-platform",
    "rvisor-ring",
    "rvisor-warden-gpuio",
];

/// Kernel crates subject to Rule H1 (must not depend on `rvisor-kernel-platform`).
const KERNEL_H1_CRATES: &[&str] = &[
    "rvisor-kernel-abi",
    "rvisor-kernel-arch",
    "rvisor-kernel-core",
    "rvisor-kernel-table",
    "rvisor-kernel-frames",
    "rvisor-kernel-task",
    "rvisor-kernel-mm",
    "rvisor-kernel-fs",
    "rvisor-kernel-net",
    "rvisor-kernel-sys",
];

/// Verify repository policies:
/// - Rule 1 & Rule H1: strict kernel tier DAG (`abi..sys`) and no dep on `rvisor-kernel-platform`
/// - Rule 4: `#![forbid(unsafe_code)]` across every crate root outside the allowlist
/// - Rule 5: dependencies in crate manifests reference `[workspace.dependencies]` via `workspace = true`
/// - Toolchain consistency: `docker/dev.Dockerfile` and `docker/gpu-checkpoint.Dockerfile` match
///   `rust-toolchain.toml` when present
pub(crate) fn verify_repo_policies(root: &Path) -> Result<(), String> {
    let crates_dir = root.join("crates");
    let mut entries: Vec<PathBuf> = fs::read_dir(&crates_dir)
        .map_err(|e| format!("failed to read {}: {e}", crates_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    entries.sort();

    for crate_dir in entries {
        let Some(name) = crate_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };

        // Rule 4: check `#![forbid(unsafe_code)]` in every crate root outside allowlist.
        if !UNSAFE_ALLOWLIST.contains(&name) {
            for path in collect_crate_roots(&crate_dir)? {
                let text = fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                if !has_forbid_unsafe_attr(&text) {
                    return Err(format!(
                        "repo rule 4 violation: {} must contain `#![forbid(unsafe_code)]`",
                        path.display()
                    ));
                }
            }
        }

        let cargo_toml = crate_dir.join("Cargo.toml");
        if cargo_toml.is_file() {
            let text = fs::read_to_string(&cargo_toml)
                .map_err(|e| format!("failed to read {}: {e}", cargo_toml.display()))?;

            // Rule 5: crate dependencies must be declared via `[workspace.dependencies]`.
            check_workspace_deps_toml(&cargo_toml, &text)?;

            // Rule 1 & Rule H1: kernel crates abi..sys must follow strict top-down DAG order
            // and must never depend on rvisor-kernel-platform.
            if let Some(pos) = KERNEL_H1_CRATES.iter().position(|&k| k == name) {
                check_kernel_dag_toml(&cargo_toml, pos, &text)?;
            }
        }
    }

    verify_toolchain_alignment(root)?;
    verify_binary_version_alignment(root)?;

    Ok(())
}

/// Collect every Rust crate root file inside `crate_dir`:
/// `src/lib.rs`, `src/main.rs`, `build.rs`, top-level `*.rs` files under
/// `src/bin/`, `tests/`, `benches/`, and `examples/`, and Cargo's multi-file
/// crate roots `<subdir>/<name>/main.rs` (excluding helper modules like `tests/common/mod.rs`).
pub(crate) fn collect_crate_roots(crate_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut roots = Vec::new();
    for rel in ["src/lib.rs", "src/main.rs", "build.rs"] {
        let path = crate_dir.join(rel);
        if path.is_file() {
            roots.push(path);
        }
    }
    for subdir in ["src/bin", "tests", "benches", "examples"] {
        let dir = crate_dir.join(subdir);
        if !dir.is_dir() {
            continue;
        }
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .map_err(|e| format!("failed to read {}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter_map(|p| {
                if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("rs") {
                    Some(p)
                } else if p.is_dir() {
                    let main_rs = p.join("main.rs");
                    main_rs.is_file().then_some(main_rs)
                } else {
                    None
                }
            })
            .collect();
        files.sort();
        roots.extend(files);
    }
    Ok(roots)
}

pub(crate) fn verify_toolchain_alignment(root: &Path) -> Result<(), String> {
    let toolchain_toml = root.join("rust-toolchain.toml");
    if !toolchain_toml.is_file() {
        return Ok(());
    }
    let tc_text = fs::read_to_string(&toolchain_toml)
        .map_err(|e| format!("failed to read {}: {e}", toolchain_toml.display()))?;

    let dev_dockerfile = root.join(DEV_DOCKERFILE);
    if dev_dockerfile.is_file() {
        let df_text = fs::read_to_string(&dev_dockerfile)
            .map_err(|e| format!("failed to read {}: {e}", dev_dockerfile.display()))?;
        check_toolchain_dockerfile_match(&tc_text, &df_text)?;
    }

    let gpu_dockerfile = root.join(gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE);
    if gpu_dockerfile.is_file() {
        let df_text = fs::read_to_string(&gpu_dockerfile)
            .map_err(|e| format!("failed to read {}: {e}", gpu_dockerfile.display()))?;
        check_toolchain_arg_dockerfile_match(
            &tc_text,
            &df_text,
            gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE,
        )?;
    }

    Ok(())
}

fn parse_toolchain_channel(toolchain_toml: &str) -> Result<String, String> {
    let channel = toolchain_toml.lines().find_map(|raw| {
        let line = strip_toml_comment(raw).trim();
        let (k, v) = line.split_once('=')?;
        let val = unquote_toml_str(v);
        (k.trim() == "channel" && !val.is_empty()).then(|| val.to_owned())
    });
    channel.ok_or_else(|| "rust-toolchain.toml is missing non-empty `channel = \"...\"`".into())
}

pub(crate) fn check_toolchain_dockerfile_match(
    toolchain_toml: &str,
    dockerfile: &str,
) -> Result<(), String> {
    let channel = parse_toolchain_channel(toolchain_toml)?;
    let expected_prefix = format!("rust:{channel}-");
    let exact_match = format!("rust:{channel}");
    let matched = dockerfile.lines().any(|raw| {
        let mut tokens = raw.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        if !first.eq_ignore_ascii_case("FROM") {
            return false;
        }
        let Some(image) = tokens.find(|tok| !tok.starts_with("--")) else {
            return false;
        };
        image.starts_with(&expected_prefix) || image == exact_match
    });
    if !matched {
        return Err(format!(
            "toolchain drift: {DEV_DOCKERFILE} `FROM rust:...` does not match rust-toolchain.toml channel `{channel}`"
        ));
    }
    Ok(())
}

pub(crate) fn check_toolchain_arg_dockerfile_match(
    toolchain_toml: &str,
    dockerfile: &str,
    dockerfile_path: &str,
) -> Result<(), String> {
    let channel = parse_toolchain_channel(toolchain_toml)?;
    let matched = dockerfile.lines().any(|raw| {
        let mut tokens = raw.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        if !first.eq_ignore_ascii_case("ARG") {
            return false;
        }
        let Some(binding) = tokens.next() else {
            return false;
        };
        let Some(val) = binding.strip_prefix("RUST_TOOLCHAIN=") else {
            return false;
        };
        unquote_toml_str(val) == channel
    });
    if !matched {
        return Err(format!(
            "toolchain drift: {dockerfile_path} `ARG RUST_TOOLCHAIN=...` does not match rust-toolchain.toml channel `{channel}`"
        ));
    }
    Ok(())
}

pub(crate) fn verify_binary_version_alignment(root: &Path) -> Result<(), String> {
    let protocol_lib = root.join("crates/rvisor-protocol/src/lib.rs");
    let text = fs::read_to_string(&protocol_lib)
        .map_err(|e| format!("failed to read {}: {e}", protocol_lib.display()))?;
    check_binary_version_tag_match(&text, BINARY_VERSION_TAG)
}

pub(crate) fn check_binary_version_tag_match(
    protocol_lib_rs: &str,
    xtask_tag: &str,
) -> Result<(), String> {
    let protocol_tag = protocol_lib_rs.lines().find_map(|raw| {
        let line = raw.trim();
        let rhs = line.strip_prefix("pub const BINARY_VERSION_TAG: &str =")?;
        let val = rhs.trim().trim_end_matches(';').trim();
        let unquoted = val.strip_prefix('"')?.strip_suffix('"')?;
        (!unquoted.is_empty()).then_some(unquoted)
    });
    let Some(protocol_tag) = protocol_tag else {
        return Err(
            "crates/rvisor-protocol/src/lib.rs is missing `pub const BINARY_VERSION_TAG: &str = \"...\";`"
                .into(),
        );
    };
    if protocol_tag != xtask_tag {
        return Err(format!(
            "binary version drift: xtask BINARY_VERSION_TAG (`{xtask_tag}`) does not match rvisor-protocol (`{protocol_tag}`)"
        ));
    }
    Ok(())
}

/// Rule 5: ensure every dependency in a workspace crate's `Cargo.toml` references
/// `[workspace.dependencies]` (`workspace = true`) rather than specifying an inline
/// `version`, `git`, or `path`.
pub(crate) fn check_workspace_deps_toml(cargo_toml: &Path, text: &str) -> Result<(), String> {
    let mut section = DepSection::None;
    let mut bracket_depth: i32 = 0;
    let mut pending_inline: Option<(String, String)> = None;

    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        if let Some((dep_key, mut acc)) = pending_inline.take() {
            acc.push(' ');
            acc.push_str(line);
            update_bracket_depth(line, &mut bracket_depth);
            if bracket_depth == 0 {
                if !inline_table_has_workspace_true(&acc) {
                    return Err(format!(
                        "repo rule 5 violation: {} declares `{dep_key}` without `workspace = true`",
                        cargo_toml.display()
                    ));
                }
            } else {
                pending_inline = Some((dep_key, acc));
            }
            continue;
        }

        if bracket_depth == 0 && line.starts_with('[') && line.ends_with(']') {
            if line.starts_with("[[") {
                section = DepSection::None;
                continue;
            }
            let header = &line[1..line.len() - 1];
            section = classify_any_dep_header(header);
            continue;
        }

        if section != DepSection::None
            && bracket_depth == 0
            && let Some((lhs, rhs)) = line.split_once('=')
        {
            let key_parts = split_toml_path(lhs);
            let rhs_trim = rhs.trim();
            match section {
                DepSection::DepTable => {
                    if let Some(dep_key) = key_parts.first() {
                        // Direct string version: `foo = "1.0"` or `foo.version = "1.0"`
                        if rhs_trim.starts_with('"') || rhs_trim.starts_with('\'') {
                            if key_parts.len() == 1
                                || matches!(
                                    key_parts.get(1).map(String::as_str),
                                    Some("version" | "git" | "path")
                                )
                            {
                                return Err(format!(
                                    "repo rule 5 violation: {} declares `{dep_key}` inline instead of `{{ workspace = true }}`",
                                    cargo_toml.display()
                                ));
                            }
                        } else if rhs_trim.starts_with('{') {
                            update_bracket_depth(line, &mut bracket_depth);
                            if bracket_depth == 0 {
                                if !inline_table_has_workspace_true(rhs_trim) {
                                    return Err(format!(
                                        "repo rule 5 violation: {} declares `{dep_key}` without `workspace = true`",
                                        cargo_toml.display()
                                    ));
                                }
                            } else {
                                pending_inline = Some((dep_key.clone(), rhs_trim.to_owned()));
                            }
                            continue;
                        }
                    }
                }
                DepSection::DepSubtable => {
                    if matches!(
                        key_parts.as_slice(),
                        [k] if matches!(k.as_str(), "version" | "git" | "path")
                    ) {
                        return Err(format!(
                            "repo rule 5 violation: {} declares `{}` in a dependency subtable instead of `workspace = true`",
                            cargo_toml.display(),
                            key_parts[0]
                        ));
                    }
                }
                DepSection::None => {}
            }
        }

        update_bracket_depth(line, &mut bracket_depth);
    }

    if let Some((dep_key, acc)) = pending_inline
        && !inline_table_has_workspace_true(&acc)
    {
        return Err(format!(
            "repo rule 5 violation: {} declares `{dep_key}` without `workspace = true`",
            cargo_toml.display()
        ));
    }

    Ok(())
}

/// Split top-level comma-separated entries inside a `{ ... }` inline table while
/// respecting single/double quotes and nested `[...]` / `{...}` delimiters.
fn split_top_level_inline_entries(inner: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut depth = 0usize;

    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                entries.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= inner.len() {
        entries.push(&inner[start..]);
    }
    entries
}

fn classify_any_dep_header(header: &str) -> DepSection {
    let segments = split_toml_path(header);
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    match slices.as_slice() {
        ["dependencies"]
        | ["dev-dependencies"]
        | ["build-dependencies"]
        | ["target", _, "dependencies"]
        | ["target", _, "dev-dependencies"]
        | ["target", _, "build-dependencies"] => DepSection::DepTable,
        ["dependencies", _]
        | ["dev-dependencies", _]
        | ["build-dependencies", _]
        | ["target", _, "dependencies", _]
        | ["target", _, "dev-dependencies", _]
        | ["target", _, "build-dependencies", _] => DepSection::DepSubtable,
        _ => DepSection::None,
    }
}

fn inline_table_has_workspace_true(rhs: &str) -> bool {
    let Some(start) = rhs.find('{') else {
        return false;
    };
    let Some(end) = rhs.rfind('}') else {
        return false;
    };
    if end <= start {
        return false;
    }
    for entry in split_top_level_inline_entries(&rhs[start + 1..end]) {
        if let Some((k, v)) = entry.split_once('=')
            && unquote_toml_str(k) == "workspace"
            && v.trim() == "true"
        {
            return true;
        }
    }
    false
}

fn update_bracket_depth(line: &str, bracket_depth: &mut i32) {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '[' | '{' => *bracket_depth += 1,
            ']' | '}' => *bracket_depth = (*bracket_depth - 1).max(0),
            _ => {}
        }
    }
}

pub(crate) fn check_kernel_dag_toml(
    cargo_toml: &Path,
    pos: usize,
    text: &str,
) -> Result<(), String> {
    if depends_on_crate(text, "rvisor-kernel-platform") {
        return Err(format!(
            "Rule H1 violation: {} must not depend on `rvisor-kernel-platform`",
            cargo_toml.display()
        ));
    }
    for &later in &KERNEL_H1_CRATES[pos..] {
        if depends_on_crate(text, later) {
            return Err(format!(
                "Rule 1 kernel DAG violation: {} (`{}`) must not depend on lower/same-tier crate `{later}`",
                cargo_toml.display(),
                KERNEL_H1_CRATES[pos]
            ));
        }
    }
    Ok(())
}

/// Skip a nested Rust block comment (`/* ... */`) starting at `bytes[*i] == b'/' && bytes[*i + 1] == b'*'`.
/// Returns `false` if the block comment is unclosed before EOF.
fn skip_rust_block_comment(bytes: &[u8], i: &mut usize) -> bool {
    let mut depth = 1usize;
    *i += 2;
    while *i + 1 < bytes.len() && depth > 0 {
        if bytes[*i..].starts_with(b"/*") {
            depth += 1;
            *i += 2;
        } else if bytes[*i..].starts_with(b"*/") {
            depth -= 1;
            *i += 2;
        } else {
            *i += 1;
        }
    }
    depth == 0
}

/// Skip a Rust normal string (`"..."`) starting at `bytes[*i] == b'"'`.
fn skip_rust_string(bytes: &[u8], i: &mut usize) -> bool {
    *i += 1;
    while *i < bytes.len() {
        if bytes[*i] == b'\\' {
            *i += 2;
            continue;
        }
        if bytes[*i] == b'"' {
            *i += 1;
            return true;
        }
        *i += 1;
    }
    false
}

/// Try to skip a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) at `*i`.
/// Returns `Some(true)` if consumed cleanly, `Some(false)` if unclosed, or `None` if not a raw string.
fn try_skip_rust_raw_string(bytes: &[u8], i: &mut usize) -> Option<bool> {
    let mut j = *i;
    if bytes[j] == b'b' || bytes[j] == b'c' {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'r' {
        return None;
    }
    j += 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"' {
            let mut k = j + 1;
            let mut matched = 0usize;
            while k < bytes.len() && matched < hashes && bytes[k] == b'#' {
                matched += 1;
                k += 1;
            }
            if matched == hashes {
                *i = k;
                return Some(true);
            }
        }
        j += 1;
    }
    *i = bytes.len();
    Some(false)
}

/// Scan crate-level inner attributes at the top of a Rust source file (skipping
/// arbitrarily long license/doc headers, nested block comments, and literals inside
/// attributes) for `#![forbid(unsafe_code)]` (or `#![forbid(..., unsafe_code, ...)]`).
pub(crate) fn has_forbid_unsafe_attr(source: &str) -> bool {
    let bytes = source.as_bytes();
    let mut i = 0;

    // Skip UTF-8 BOM if present.
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        i = 3;
    }

    while i < bytes.len() {
        // Skip whitespace.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        // Skip line comments (`//`, `//!`, `///`).
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip nested block comments (`/* ... */`, `/*! ... */`).
        if bytes[i..].starts_with(b"/*") {
            if !skip_rust_block_comment(bytes, &mut i) {
                return false;
            }
            continue;
        }
        // Parse an inner crate attribute `#![ ... ]` while respecting strings, chars, and comments.
        if bytes[i..].starts_with(b"#![") {
            let start = i;
            i += 2; // point at '['
            let mut depth = 0usize;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"//") {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                if bytes[i..].starts_with(b"/*") {
                    if !skip_rust_block_comment(bytes, &mut i) {
                        return false;
                    }
                    continue;
                }
                if let Some(ok) = try_skip_rust_raw_string(bytes, &mut i) {
                    if !ok {
                        return false;
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    if !skip_rust_string(bytes, &mut i) {
                        return false;
                    }
                    continue;
                }
                if bytes[i] == b'\'' {
                    // Character literal (`'x'`, `'\''`, `'\u{...}'`) vs lifetime (`'a`).
                    if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                        // Escaped char literal ends at the next `'`.
                        let mut k = i + 3;
                        while k < bytes.len() && bytes[k] != b'\'' && bytes[k] != b'\n' {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'\'' {
                            i = k + 1;
                            continue;
                        }
                    } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                        i += 3;
                        continue;
                    }
                }
                if bytes[i] == b'[' {
                    depth += 1;
                } else if bytes[i] == b']' {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                i += 1;
            }
            if depth != 0 {
                return false;
            }
            if attr_forbids_unsafe_code(&source[start..i]) {
                return true;
            }
            continue;
        }
        // First non-comment, non-inner-attribute token: crate-level attributes are done.
        break;
    }
    false
}

fn attr_forbids_unsafe_code(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(inner) = compact
        .strip_prefix("#![forbid(")
        .and_then(|s| s.strip_suffix(")]"))
    else {
        return false;
    };
    inner.split(',').any(|lint| lint == "unsafe_code")
}

/// Strip an inline TOML `#` comment outside single or double quotes.
fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Split a TOML dotted key/header path into segments while respecting quotes.
fn split_toml_path(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '.' => {
                let seg = current.trim().to_owned();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let seg = current.trim().to_owned();
    if !seg.is_empty() {
        parts.push(seg);
    }
    parts
}

fn unquote_toml_str(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DepSection {
    None,
    /// `[dependencies]`, `[build-dependencies]`, or `[target.<cfg>.(build-)?dependencies]`.
    DepTable,
    /// `[dependencies.<alias>]`, `[build-dependencies.<alias>]`, or `[target.<cfg>.(build-)?dependencies.<alias>]`.
    DepSubtable,
}

fn classify_toml_header(header: &str) -> (DepSection, Option<String>) {
    let segments = split_toml_path(header);
    let slices: Vec<&str> = segments.iter().map(String::as_str).collect();
    match slices.as_slice() {
        ["dependencies"] | ["build-dependencies"] => (DepSection::DepTable, None),
        ["dependencies", alias] | ["build-dependencies", alias] => {
            (DepSection::DepSubtable, Some((*alias).to_owned()))
        }
        ["target", _, "dependencies"] | ["target", _, "build-dependencies"] => {
            (DepSection::DepTable, None)
        }
        ["target", _, "dependencies", alias] | ["target", _, "build-dependencies", alias] => {
            (DepSection::DepSubtable, Some((*alias).to_owned()))
        }
        _ => (DepSection::None, None),
    }
}

fn inline_table_package_equals(rhs: &str, dep_name: &str) -> bool {
    let Some(start) = rhs.find('{') else {
        return false;
    };
    let Some(end) = rhs.rfind('}') else {
        return false;
    };
    if end <= start {
        return false;
    }
    for entry in rhs[start + 1..end].split(',') {
        if let Some((k, v)) = entry.split_once('=')
            && unquote_toml_str(k) == "package"
            && unquote_toml_str(v) == dep_name
        {
            return true;
        }
    }
    false
}

pub(crate) fn depends_on_crate(cargo_toml: &str, dep_name: &str) -> bool {
    let mut section = DepSection::None;
    let mut bracket_depth: i32 = 0;

    for raw in cargo_toml.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        // Only treat `[...]` as a table header when not inside a multi-line value.
        if bracket_depth == 0 && line.starts_with('[') && line.ends_with(']') {
            if line.starts_with("[[") {
                section = DepSection::None;
                continue;
            }
            let header = &line[1..line.len() - 1];
            let (new_section, subtable_alias) = classify_toml_header(header);
            if subtable_alias.as_deref() == Some(dep_name) {
                return true;
            }
            section = new_section;
            continue;
        }

        if section != DepSection::None
            && let Some((lhs, rhs)) = line.split_once('=')
        {
            let key_parts = split_toml_path(lhs);
            match section {
                DepSection::DepTable => {
                    if key_parts.first().map(String::as_str) == Some(dep_name) {
                        return true;
                    }
                    if key_parts.len() == 2
                        && key_parts[1] == "package"
                        && unquote_toml_str(rhs) == dep_name
                    {
                        return true;
                    }
                    if inline_table_package_equals(rhs, dep_name) {
                        return true;
                    }
                }
                DepSection::DepSubtable => {
                    if key_parts.as_slice() == ["package"] && unquote_toml_str(rhs) == dep_name {
                        return true;
                    }
                }
                DepSection::None => {}
            }
        }

        update_bracket_depth(line, &mut bracket_depth);
    }
    false
}
