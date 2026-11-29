#![forbid(unsafe_code)]

//! Starlark/Bazel `BUILD` parser tailored to gVisor's `test/syscalls/linux/BUILD`
//! and `test/syscalls/BUILD`.
//!
//! Handles top-level rule calls (`cc_binary`, `cc_library`, `sh_binary`,
//! `syscall_test`), keyword arguments, string/bool/int literals, list literals,
//! `+` list concatenation, `select_gtest()`, `select_system()`, and
//! `select_arch(amd64 = [...], arm64 = [...], default = [...])`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::elf::Arch;

/// Parsed Bazel expression subset needed for gVisor BUILD files.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Str(String),
    Int(i64),
    Bool(bool),
    Ident(String),
    List(Vec<Expr>),
    Dict(Vec<(Expr, Expr)>),
    Call {
        func: String,
        pos_args: Vec<Expr>,
        kw_args: BTreeMap<String, Expr>,
    },
    Add(Box<Expr>, Box<Expr>),
}

/// A parsed top-level rule call (e.g., `cc_binary(...)`, `syscall_test(...)`).
#[derive(Clone, Debug)]
pub struct RuleCall {
    pub kind: String,
    pub kw_args: BTreeMap<String, Expr>,
}

impl RuleCall {
    pub fn get_str(&self, key: &str) -> Option<String> {
        match self.kw_args.get(key) {
            Some(Expr::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn get_bool(&self, key: &str) -> bool {
        match self.kw_args.get(key) {
            Some(Expr::Bool(b)) => *b,
            Some(Expr::Int(n)) => *n != 0,
            _ => false,
        }
    }

    pub fn has_select_arch(&self, key: &str) -> bool {
        self.kw_args.get(key).is_some_and(expr_has_select_arch)
    }

    /// Evaluate a list-valued attribute (such as `srcs`, `deps`, `data`, `copts`, `linkopts`)
    /// for a target architecture.
    pub fn eval_string_list(&self, key: &str, arch: Arch) -> Vec<String> {
        match self.kw_args.get(key) {
            Some(expr) => eval_string_list(expr, arch),
            None => Vec::new(),
        }
    }

    /// Return all architectures explicitly named in a `select_arch` inside `key`,
    /// or `None` if `key` does not use `select_arch` or has a non-empty `default`.
    pub fn supported_arches(&self, key: &str) -> Option<Vec<Arch>> {
        let expr = self.kw_args.get(key)?;
        extract_select_arch_support(expr)
    }
}

fn expr_has_select_arch(expr: &Expr) -> bool {
    match expr {
        Expr::Call { func, .. } if func == "select_arch" => true,
        Expr::Add(a, b) => expr_has_select_arch(a) || expr_has_select_arch(b),
        Expr::List(items) => items.iter().any(expr_has_select_arch),
        _ => false,
    }
}

fn extract_select_arch_support(expr: &Expr) -> Option<Vec<Arch>> {
    match expr {
        Expr::Call { func, kw_args, .. } if func == "select_arch" => {
            let mut supported = Vec::new();
            for arch in [Arch::X86_64, Arch::Aarch64] {
                let list = kw_args
                    .get(arch.gvisor_select_key())
                    .or_else(|| kw_args.get("default"))
                    .map(|e| eval_string_list(e, arch))
                    .unwrap_or_default();
                if !list.is_empty() {
                    supported.push(arch);
                }
            }
            Some(supported)
        }
        Expr::Add(a, b) => {
            extract_select_arch_support(a).or_else(|| extract_select_arch_support(b))
        }
        _ => None,
    }
}

fn eval_string_list(expr: &Expr, arch: Arch) -> Vec<String> {
    match expr {
        Expr::Str(s) => vec![s.clone()],
        Expr::Ident(name) => match name.as_str() {
            "gbenchmark" | "gbenchmark_internal" => {
                vec!["@com_google_benchmark//:benchmark".into()]
            }
            "gtest" => vec!["@com_google_googletest//:gtest".into()],
            _ => Vec::new(),
        },
        Expr::List(items) => items
            .iter()
            .flat_map(|item| eval_string_list(item, arch))
            .collect(),
        Expr::Add(lhs, rhs) => {
            let mut out = eval_string_list(lhs, arch);
            out.extend(eval_string_list(rhs, arch));
            out
        }
        Expr::Call { func, kw_args, .. } => match func.as_str() {
            "select_gtest" => vec!["@com_google_googletest//:gtest".into()],
            "select_system" => kw_args.get("linux").map_or_else(
                || vec!["__linux__".into()],
                |linux| eval_string_list(linux, arch),
            ),
            "select_arch" => {
                let key = arch.gvisor_select_key();
                if let Some(branch) = kw_args.get(key).or_else(|| kw_args.get("default")) {
                    eval_string_list(branch, arch)
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Parsed representation of a `cc_binary` target in `test/syscalls/linux/BUILD`.
#[derive(Clone, Debug)]
pub struct CcBinaryTarget {
    pub name: String,
    pub srcs: Vec<String>,
    pub hdrs: Vec<String>,
    pub deps: Vec<String>,
    pub data: Vec<String>,
    pub copts: Vec<String>,
    pub linkopts: Vec<String>,
    pub defines: Vec<String>,
    pub malloc: Option<String>,
    pub linkstatic: bool,
    pub arch_specific: bool,
    pub supported_arches: Vec<Arch>,
}

/// Parsed representation of a `cc_library` target in `test/syscalls/linux/BUILD`.
#[derive(Clone, Debug)]
pub struct CcLibraryTarget {
    pub name: String,
    pub srcs: Vec<String>,
    pub hdrs: Vec<String>,
    pub deps: Vec<String>,
    pub copts: Vec<String>,
    pub defines: Vec<String>,
}

/// Parsed representation of a `sh_binary` target in `test/syscalls/linux/BUILD`.
#[derive(Clone, Debug)]
pub struct ShBinaryTarget {
    pub name: String,
    pub srcs: Vec<String>,
}

/// Parsed metadata from a `syscall_test(...)` stanza in `test/syscalls/BUILD`.
#[derive(Clone, Debug, Default)]
pub struct SyscallTestMeta {
    pub target_name: String,
    pub size: Option<String>,
    pub add_hostinet: bool,
    pub add_fusefs: bool,
    pub add_overlay: bool,
    pub use_tmpfs: bool,
    pub in_sandbox_cgroup: Option<String>,
    pub iouring: bool,
    pub nftables: bool,
    pub add_host_connector: bool,
    pub add_host_uds: bool,
    pub add_host_fifo: bool,
    pub add_host_tty: bool,
    pub add_host_random: bool,
    pub requires_atime: bool,
    pub flaky: bool,
    pub allow_native: Option<bool>,
    pub args: Vec<String>,
    pub tags: Vec<String>,
}

/// Complete parsed contents of `test/syscalls/linux/BUILD` (plus optional `test/syscalls/BUILD`).
#[derive(Clone, Debug)]
pub struct LinuxSyscallBuild {
    pub binaries: Vec<CcBinaryTarget>,
    pub libraries: BTreeMap<String, CcLibraryTarget>,
    pub sh_binaries: Vec<ShBinaryTarget>,
    pub syscall_meta: BTreeMap<String, SyscallTestMeta>,
}

impl LinuxSyscallBuild {
    /// Parse `<gvisor_dir>/test/syscalls/linux/BUILD` and (if present) `<gvisor_dir>/test/syscalls/BUILD`.
    pub fn load(gvisor_dir: &Path, arch: Arch) -> Result<Self, String> {
        let linux_build_path = gvisor_dir.join("test/syscalls/linux/BUILD");
        let linux_text = fs::read_to_string(&linux_build_path)
            .map_err(|e| format!("failed to read {}: {e}", linux_build_path.display()))?;
        let mut parsed = Self::parse_linux_build(&linux_text, arch)?;

        let syscalls_build_path = gvisor_dir.join("test/syscalls/BUILD");
        if syscalls_build_path.is_file() {
            let meta_text = fs::read_to_string(&syscalls_build_path)
                .map_err(|e| format!("failed to read {}: {e}", syscalls_build_path.display()))?;
            parsed.syscall_meta = parse_syscalls_meta(&meta_text, arch)?;
        }
        Ok(parsed)
    }

    /// Parse raw `test/syscalls/linux/BUILD` contents.
    pub fn parse_linux_build(text: &str, arch: Arch) -> Result<Self, String> {
        let rules = parse_top_level_rules(text)?;
        let mut binaries = Vec::new();
        let mut libraries = BTreeMap::new();
        let mut sh_binaries = Vec::new();

        for rule in rules {
            match rule.kind.as_str() {
                "cc_binary" => {
                    let Some(name) = rule.get_str("name") else {
                        continue;
                    };
                    let arch_specific = rule.has_select_arch("srcs");
                    let supported_arches = rule
                        .supported_arches("srcs")
                        .unwrap_or_else(|| vec![Arch::X86_64, Arch::Aarch64]);
                    binaries.push(CcBinaryTarget {
                        name,
                        srcs: rule.eval_string_list("srcs", arch),
                        hdrs: rule.eval_string_list("hdrs", arch),
                        deps: rule.eval_string_list("deps", arch),
                        data: rule.eval_string_list("data", arch),
                        copts: rule.eval_string_list("copts", arch),
                        linkopts: rule.eval_string_list("linkopts", arch),
                        defines: rule.eval_string_list("defines", arch),
                        malloc: rule.get_str("malloc"),
                        linkstatic: rule.get_bool("linkstatic"),
                        arch_specific,
                        supported_arches,
                    });
                }
                "cc_library" => {
                    let Some(name) = rule.get_str("name") else {
                        continue;
                    };
                    libraries.insert(
                        name.clone(),
                        CcLibraryTarget {
                            name,
                            srcs: rule.eval_string_list("srcs", arch),
                            hdrs: rule.eval_string_list("hdrs", arch),
                            deps: rule.eval_string_list("deps", arch),
                            copts: rule.eval_string_list("copts", arch),
                            defines: rule.eval_string_list("defines", arch),
                        },
                    );
                }
                "sh_binary" => {
                    let Some(name) = rule.get_str("name") else {
                        continue;
                    };
                    sh_binaries.push(ShBinaryTarget {
                        name,
                        srcs: rule.eval_string_list("srcs", arch),
                    });
                }
                _ => {}
            }
        }

        Ok(Self {
            binaries,
            libraries,
            sh_binaries,
            syscall_meta: BTreeMap::new(),
        })
    }

    /// Resolve all transitive local `:cc_library` dependencies of a target, in
    /// deterministic sorted order, plus the union of all direct and transitive
    /// external/util `deps`.
    pub fn resolve_transitive_deps(&self, initial_deps: &[String]) -> (Vec<String>, Vec<String>) {
        let mut visited_libs = Vec::new();
        let mut all_deps = Vec::new();
        let mut stack: Vec<String> = initial_deps.to_vec();

        // Collect all_deps and recursively traverse `:lib` names.
        let mut seen_deps = std::collections::BTreeSet::new();
        while let Some(dep) = stack.pop() {
            if !seen_deps.insert(dep.clone()) {
                continue;
            }
            all_deps.push(dep.clone());
            if let Some(local) = dep.strip_prefix(':')
                && let Some(lib) = self.libraries.get(local)
            {
                visited_libs.push(local.to_string());
                for sub in &lib.deps {
                    stack.push(sub.clone());
                }
            }
        }
        visited_libs.sort();
        visited_libs.dedup();
        all_deps.sort();
        all_deps.dedup();
        (visited_libs, all_deps)
    }
}

/// Parse `test/syscalls/BUILD` metadata (`syscall_test(...)` invocations).
pub fn parse_syscalls_meta(
    text: &str,
    arch: Arch,
) -> Result<BTreeMap<String, SyscallTestMeta>, String> {
    let rules = parse_top_level_rules(text)?;
    let mut out = BTreeMap::new();
    for rule in rules {
        if rule.kind != "syscall_test" {
            continue;
        }
        let Some(test_label) = rule.get_str("test") else {
            continue;
        };
        let target_name = test_label
            .rsplit_once(':')
            .map(|(_, n)| n.to_string())
            .unwrap_or(test_label);
        let allow_native = match rule.kw_args.get("allow_native") {
            Some(Expr::Bool(b)) => Some(*b),
            _ => None,
        };
        out.insert(
            target_name.clone(),
            SyscallTestMeta {
                target_name,
                size: rule.get_str("size"),
                add_hostinet: rule.get_bool("add_hostinet"),
                add_fusefs: rule.get_bool("add_fusefs"),
                add_overlay: rule.get_bool("add_overlay"),
                use_tmpfs: rule.get_bool("use_tmpfs"),
                in_sandbox_cgroup: rule.get_str("in_sandbox_cgroup"),
                iouring: rule.get_bool("iouring"),
                nftables: rule.get_bool("nftables"),
                add_host_connector: rule.get_bool("add_host_connector"),
                add_host_uds: rule.get_bool("add_host_uds"),
                add_host_fifo: rule.get_bool("add_host_fifo"),
                add_host_tty: rule.get_bool("add_host_tty"),
                add_host_random: rule.get_bool("add_host_random"),
                requires_atime: rule.get_bool("requires_atime"),
                flaky: rule.get_bool("flaky"),
                allow_native,
                args: rule.eval_string_list("args", arch),
                tags: rule.eval_string_list("tags", arch),
            },
        );
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    Int(i64),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Equals,
    Plus,
    Other(char),
}

fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            b'{' => {
                tokens.push(Token::LBrace);
                i += 1;
            }
            b'}' => {
                tokens.push(Token::RBrace);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b':' => {
                tokens.push(Token::Colon);
                i += 1;
            }
            b'=' => {
                tokens.push(Token::Equals);
                i += 1;
            }
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'"' | b'\'' => {
                let quote = b;
                // Handle triple-quoted strings (""" or ''') as well as regular strings.
                let triple = i + 2 < bytes.len() && bytes[i + 1] == quote && bytes[i + 2] == quote;
                i += if triple { 3 } else { 1 };
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if triple {
                        if i + 2 < bytes.len()
                            && bytes[i] == quote
                            && bytes[i + 1] == quote
                            && bytes[i + 2] == quote
                        {
                            i += 3;
                            closed = true;
                            break;
                        }
                    } else if bytes[i] == quote {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        let ch = src[i..].chars().next().unwrap();
                        match ch {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            'r' => s.push('\r'),
                            '\\' => s.push('\\'),
                            '"' => s.push('"'),
                            '\'' => s.push('\''),
                            other => s.push(other),
                        }
                        i += ch.len_utf8();
                    } else {
                        let ch = src[i..].chars().next().unwrap();
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("unterminated string literal in BUILD file".into());
                }
                // Starlark allows implicit adjacent string concatenation.
                if let Some(Token::Str(prev)) = tokens.last_mut() {
                    prev.push_str(&s);
                } else {
                    tokens.push(Token::Str(s));
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                if b == b'-' {
                    if i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_digit() {
                        tokens.push(Token::Other('-'));
                        i += 1;
                        continue;
                    }
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let raw = &src[start..i];
                let val = raw
                    .parse::<i64>()
                    .map_err(|_| format!("invalid integer literal `{raw}` in BUILD"))?;
                tokens.push(Token::Int(val));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                // Handle raw strings r"..." / r'...'
                if (b == b'r' || b == b'R')
                    && i + 1 < bytes.len()
                    && (bytes[i + 1] == b'"' || bytes[i + 1] == b'\'')
                {
                    let quote = bytes[i + 1];
                    i += 2;
                    let start = i;
                    while i < bytes.len() && bytes[i] != quote {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err("unterminated raw string in BUILD".into());
                    }
                    let s = src[start..i].to_string();
                    i += 1;
                    tokens.push(Token::Str(s));
                    continue;
                }
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token::Ident(src[start..i].to_string()));
            }
            other => {
                tokens.push(Token::Other(other as char));
                i += 1;
            }
        }
    }
    Ok(tokens)
}

/// Parse all top-level rule calls in a Bazel BUILD file.
pub fn parse_top_level_rules(text: &str) -> Result<Vec<RuleCall>, String> {
    let tokens = tokenize(text)?;
    let mut p = StarlarkParser {
        tokens: &tokens,
        pos: 0,
    };
    let mut rules = Vec::new();
    while p.pos < p.tokens.len() {
        // Skip top-level variable assignments like `FOO = [...]` or unexpected tokens.
        if let Some(Token::Ident(name)) = p.peek().cloned() {
            if p.peek_at(1) == Some(&Token::LParen) {
                let expr = p.parse_expr()?;
                if let Expr::Call { func, kw_args, .. } = expr {
                    rules.push(RuleCall {
                        kind: func,
                        kw_args,
                    });
                }
                continue;
            }
            if p.peek_at(1) == Some(&Token::Equals) {
                p.pos += 2;
                let _ = p.parse_expr()?;
                continue;
            }
            let _ = name;
        }
        p.pos += 1;
    }
    Ok(rules)
}

struct StarlarkParser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> StarlarkParser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos)?.clone();
        self.pos += 1;
        Some(tok)
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_primary()?;
        while self.peek() == Some(&Token::Plus) {
            self.pos += 1;
            let rhs = self.parse_primary()?;
            lhs = Expr::Add(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Token::Str(s)) => Ok(Expr::Str(s)),
            Some(Token::Int(n)) => Ok(Expr::Int(n)),
            Some(Token::Ident(name)) => {
                if self.peek() == Some(&Token::LParen) {
                    self.parse_call(name)
                } else {
                    match name.as_str() {
                        "True" => Ok(Expr::Bool(true)),
                        "False" => Ok(Expr::Bool(false)),
                        _ => Ok(Expr::Ident(name)),
                    }
                }
            }
            Some(Token::LBracket) => {
                let mut items = Vec::new();
                while self.peek() != Some(&Token::RBracket) {
                    if self.peek().is_none() {
                        return Err("unterminated `[` in BUILD file".into());
                    }
                    items.push(self.parse_expr()?);
                    if self.peek() == Some(&Token::Comma) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.next() != Some(Token::RBracket) {
                    return Err("expected `]` in BUILD file".into());
                }
                Ok(Expr::List(items))
            }
            Some(Token::LBrace) => {
                let mut pairs = Vec::new();
                while self.peek() != Some(&Token::RBrace) {
                    if self.peek().is_none() {
                        return Err("unterminated `{` in BUILD file".into());
                    }
                    let k = self.parse_expr()?;
                    if self.next() != Some(Token::Colon) {
                        return Err("expected `:` in dict literal".into());
                    }
                    let v = self.parse_expr()?;
                    pairs.push((k, v));
                    if self.peek() == Some(&Token::Comma) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.next() != Some(Token::RBrace) {
                    return Err("expected `}` in BUILD file".into());
                }
                Ok(Expr::Dict(pairs))
            }
            Some(Token::LParen) => {
                let mut items = Vec::new();
                while self.peek() != Some(&Token::RParen) {
                    if self.peek().is_none() {
                        return Err("unterminated `(` in BUILD file".into());
                    }
                    items.push(self.parse_expr()?);
                    if self.peek() == Some(&Token::Comma) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.next() != Some(Token::RParen) {
                    return Err("expected `)` in BUILD file".into());
                }
                if items.len() == 1 {
                    Ok(items.into_iter().next().unwrap())
                } else {
                    Ok(Expr::List(items))
                }
            }
            other => Err(format!("unexpected token in BUILD file: {other:?}")),
        }
    }

    fn parse_call(&mut self, func: String) -> Result<Expr, String> {
        self.pos += 1; // '('
        let mut pos_args = Vec::new();
        let mut kw_args = BTreeMap::new();
        while self.peek() != Some(&Token::RParen) {
            if self.peek().is_none() {
                return Err(format!("unterminated call to `{func}` in BUILD file"));
            }
            if let Some(Token::Ident(key)) = self.peek().cloned()
                && self.peek_at(1) == Some(&Token::Equals)
            {
                self.pos += 2;
                let val = self.parse_expr()?;
                kw_args.insert(key, val);
            } else {
                pos_args.push(self.parse_expr()?);
            }
            if self.peek() == Some(&Token::Comma) {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.next() != Some(Token::RParen) {
            return Err(format!("expected `)` closing call to `{func}`"));
        }
        Ok(Expr::Call {
            func,
            pos_args,
            kw_args,
        })
    }
}
