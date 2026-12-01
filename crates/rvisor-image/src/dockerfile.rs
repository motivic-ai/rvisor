//! Pure-Rust Dockerfile parser, POSIX/Dockerfile variable expansion, and `.dockerignore` matcher.
//!
//! Follows Docker / BuildKit frontend syntax rules:
//! - Leading parser directives (`# syntax=...`, `# escape=\` or `` # escape=` ``, `# check=...`)
//! - Line continuations honoring the configured escape character, skipping blank and `#` comment
//!   lines inside continuations
//! - Multi-stage builds (`FROM [--platform=...] <image> [AS <name>]`, `FROM scratch`, stage
//!   references, and global pre-`FROM` `ARG` expansion)
//! - All standard Dockerfile instructions including BuildKit heredocs (`<<EOF`, `<<-EOF`,
//!   `<<"EOF"`, `<<'EOF'`) and both modern (`ENV k=v ...`) and legacy (`ENV k v`) forms
//! - POSIX/Dockerfile variable expansion (`$VAR`, `${VAR}`, `${VAR:-def}`, `${VAR-def}`,
//!   `${VAR:+alt}`, `${VAR+alt}`, single/double quoting, and escape handling)
//! - `.dockerignore` pattern matching (`#` comments, `!` negations, `**`, `*`, `?`, `[...]`)

use std::collections::{BTreeMap, HashMap};

use crate::build::{MAX_STAGE_ARG_BYTES, MAX_STAGE_ARGS};
use crate::error::ImageError;
use crate::json::JsonValue;

/// Maximum recursion depth for variable expansion (`${A:-${B:-...}}`).
const MAX_EXPAND_DEPTH: usize = 32;

/// Maximum expanded output length (1 MiB) to prevent exponential variable-expansion blowups.
const MAX_EXPANDED_LEN: usize = 1024 * 1024;

/// Parsed top-of-file Dockerfile parser directives.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParserDirectives {
    /// Configured line-continuation / escape character (`'\\'` by default, or `` '`' ``).
    pub escape: char,
    /// Optional `# syntax=...` frontend image reference.
    pub syntax: Option<String>,
    /// Optional `# check=...` BuildKit linter configuration.
    pub check: Option<String>,
}

impl Default for ParserDirectives {
    fn default() -> Self {
        Self {
            escape: '\\',
            syntax: None,
            check: None,
        }
    }
}

/// A parsed multi-stage Dockerfile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dockerfile {
    /// Leading parser directives (`syntax`, `escape`, `check`).
    pub directives: ParserDirectives,
    /// Global `ARG` declarations appearing before the first `FROM`.
    pub global_args: Vec<ArgDecl>,
    /// Ordered build stages (`stages.len() >= 1` for every valid Dockerfile).
    pub stages: Vec<Stage>,
}

impl Dockerfile {
    /// Parse a Dockerfile from UTF-8 text.
    pub fn parse(input: &str) -> Result<Self, ImageError> {
        parse_dockerfile(input)
    }

    /// Look up a stage by its `AS <name>` alias (ASCII case-insensitive, matching Docker).
    pub fn stage_by_name(&self, name: &str) -> Option<&Stage> {
        self.stages.iter().find(|s| {
            s.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
    }

    /// Build a map of sequentially expanded global `ARG` defaults matching `FROM` evaluation.
    pub fn global_arg_defaults(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for arg in &self.global_args {
            if let Some(raw_def) = &arg.raw_default {
                let expanded = expand_word(raw_def, &map, self.directives.escape)
                    .unwrap_or_else(|_| arg.default.clone().unwrap_or_default());
                map.insert(arg.name.clone(), expanded);
            } else if let Some(def) = &arg.default {
                map.insert(arg.name.clone(), def.clone());
            }
        }
        map
    }
}

/// Base image source of a `FROM` stage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StageBase {
    /// `FROM scratch` (empty rootfs).
    Scratch,
    /// Reference to an earlier build stage by 0-based stage index.
    Stage(usize),
    /// External OCI image reference string (after expanding global `ARG` defaults).
    Image(String),
}

/// A single build stage starting with `FROM`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stage {
    /// 0-based stage index within [`Dockerfile::stages`].
    pub index: usize,
    /// 1-based line number of the `FROM` instruction.
    pub line: usize,
    /// Raw `--platform=<expr>` value from `FROM`, if specified (may contain `$ARG`).
    pub platform_raw: Option<String>,
    /// Expanded `--platform` value using global `ARG` defaults, if specified.
    pub platform: Option<String>,
    /// Raw base image token from `FROM` before variable expansion.
    pub base_raw: String,
    /// Resolved base image using global `ARG` defaults.
    pub base: StageBase,
    /// Optional `AS <name>` stage alias.
    pub name: Option<String>,
    /// Ordered instructions inside this stage.
    pub instructions: Vec<Instruction>,
}

/// A single Dockerfile instruction with its 1-based source line number.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Instruction {
    pub line: usize,
    pub kind: InstructionKind,
}

/// Shell form vs JSON exec form for `RUN`, `ENTRYPOINT`, `CMD`, and `HEALTHCHECK CMD`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandForm {
    /// Shell string executed through the active `SHELL` (default `["/bin/sh", "-c"]`).
    Shell(String),
    /// JSON exec array executed directly without a shell.
    Exec(Vec<String>),
}

/// A single `ARG <name>[=<default>]` declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArgDecl {
    pub line: usize,
    pub name: String,
    /// Unquoted default value, if `=` was present.
    pub default: Option<String>,
    /// Raw default token before quote stripping (used for quote-aware expansion in build plans).
    pub raw_default: Option<String>,
}

/// A key-value pair from `ENV` or `LABEL`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyValue {
    pub key: String,
    /// Unquoted value (quotes stripped, variables not yet expanded).
    pub value: String,
    /// Raw value token before quote stripping (preserves single vs double quotes for expansion).
    pub raw_value: String,
}

/// A BuildKit heredoc attached to `RUN`, `COPY`, or `ADD`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Heredoc {
    /// Closing delimiter token (also the default filename for `COPY <<file /dir/`).
    pub name: String,
    /// Heredoc payload body (with leading tabs stripped when `chomp` is `true`).
    pub content: String,
    /// `true` when opened with `<<-` (strip leading tabs on every line).
    pub chomp: bool,
    /// `true` when delimiter was unquoted (`<<EOF`), `false` when quoted (`<<'EOF'` / `<<"EOF"`).
    pub expand: bool,
}

/// Parsed `RUN` instruction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunInstruction {
    pub command: CommandForm,
    /// Raw `--mount=...` specs in declaration order.
    pub mounts: Vec<String>,
    /// Optional `--network=...` flag (`default`, `none`, `host`).
    pub network: Option<String>,
    /// Optional `--security=...` flag (`sandbox`, `insecure`).
    pub security: Option<String>,
    /// Attached BuildKit heredocs in left-to-right order.
    pub heredocs: Vec<Heredoc>,
}

/// One source operand of `COPY` or `ADD`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopySource {
    /// Context/stage path, glob pattern, or URL (for `ADD`).
    Path(String),
    /// Inline BuildKit heredoc file source.
    Heredoc(Heredoc),
}

/// Parsed `COPY` instruction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyInstruction {
    /// Optional `--from=<stage|index|image>` source stage or external image.
    pub from: Option<String>,
    pub chown: Option<String>,
    pub chmod: Option<String>,
    pub link: bool,
    pub parents: bool,
    pub exclude: Vec<String>,
    pub sources: Vec<CopySource>,
    pub dest: String,
}

/// Parsed `ADD` instruction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddInstruction {
    pub chown: Option<String>,
    pub chmod: Option<String>,
    pub link: bool,
    pub keep_git_dir: bool,
    pub checksum: Option<String>,
    pub unpack: Option<bool>,
    pub exclude: Vec<String>,
    pub sources: Vec<CopySource>,
    pub dest: String,
}

/// Parsed `HEALTHCHECK` instruction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Healthcheck {
    None,
    Cmd {
        interval: Option<String>,
        timeout: Option<String>,
        start_period: Option<String>,
        start_interval: Option<String>,
        retries: Option<u32>,
        command: CommandForm,
    },
}

/// All supported Dockerfile instruction kinds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstructionKind {
    Arg(Vec<ArgDecl>),
    Env(Vec<KeyValue>),
    Run(RunInstruction),
    Copy(CopyInstruction),
    Add(AddInstruction),
    Workdir(String),
    User(String),
    Entrypoint(CommandForm),
    Cmd(CommandForm),
    Expose(Vec<String>),
    Label(Vec<KeyValue>),
    Volume(Vec<String>),
    Stopsignal(String),
    Shell(Vec<String>),
    Healthcheck(Healthcheck),
    Onbuild(Box<Instruction>),
    Maintainer(String),
}

// ---------------------------------------------------------------------------
// Variable Expansion (POSIX / Dockerfile rules)
// ---------------------------------------------------------------------------

/// Expand Dockerfile/POSIX variables (`$VAR`, `${VAR}`, `${VAR:-def}`, `${VAR-def}`,
/// `${VAR:+alt}`, `${VAR+alt}`) inside a raw word token, honoring single quotes (no expansion),
/// double quotes (expansion enabled), and the configured Dockerfile `escape` character.
///
/// Quote delimiters outside escaped sequences are stripped, matching BuildKit `shell.ProcessWord`.
pub fn expand_word(
    input: &str,
    vars: &BTreeMap<String, String>,
    escape: char,
) -> Result<String, ImageError> {
    expand_internal(input, vars, escape, true, 0)
}

/// Expand Dockerfile/POSIX variables without stripping surrounding quotes (useful for raw strings
/// like `WORKDIR`, `FROM`, `USER`, or unquoted heredoc bodies where quotes are literal).
pub fn expand_vars(
    input: &str,
    vars: &BTreeMap<String, String>,
    escape: char,
) -> Result<String, ImageError> {
    expand_internal(input, vars, escape, false, 0)
}

fn push_char_bounded(out: &mut String, ch: char) -> Result<(), ImageError> {
    if out.len().saturating_add(ch.len_utf8()) > MAX_EXPANDED_LEN {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!(
                "variable expansion exceeded maximum length ({MAX_EXPANDED_LEN} bytes)"
            ),
        });
    }
    out.push(ch);
    Ok(())
}

fn push_str_bounded(out: &mut String, s: &str) -> Result<(), ImageError> {
    if out.len().saturating_add(s.len()) > MAX_EXPANDED_LEN {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!(
                "variable expansion exceeded maximum length ({MAX_EXPANDED_LEN} bytes)"
            ),
        });
    }
    out.push_str(s);
    Ok(())
}

fn expand_internal(
    input: &str,
    vars: &BTreeMap<String, String>,
    escape: char,
    process_quotes: bool,
    depth: usize,
) -> Result<String, ImageError> {
    if depth > MAX_EXPAND_DEPTH {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: "variable expansion nesting depth exceeded".into(),
        });
    }
    if input.len() > MAX_EXPANDED_LEN {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!(
                "variable expansion exceeded maximum length ({MAX_EXPANDED_LEN} bytes)"
            ),
        });
    }

    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len().min(MAX_EXPANDED_LEN));
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];

        if process_quotes && in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                push_char_bounded(&mut out, ch)?;
            }
            i += 1;
            continue;
        }

        if ch == escape {
            if i + 1 < chars.len() {
                let next = chars[i + 1];
                if process_quotes && in_double {
                    // Inside double quotes, escape only quotes, `$`, or escape itself.
                    if next == '"' || next == '$' || next == escape {
                        push_char_bounded(&mut out, next)?;
                        i += 2;
                        continue;
                    }
                    push_char_bounded(&mut out, ch)?;
                    i += 1;
                    continue;
                }
                if !process_quotes {
                    // Without quote processing, only escape `$` or `escape`.
                    if next == '$' || next == escape {
                        push_char_bounded(&mut out, next)?;
                        i += 2;
                        continue;
                    }
                    push_char_bounded(&mut out, ch)?;
                    i += 1;
                    continue;
                }
                // Unquoted with quote processing: escape applies to any following char.
                push_char_bounded(&mut out, next)?;
                i += 2;
                continue;
            }
            push_char_bounded(&mut out, ch)?;
            i += 1;
            continue;
        }

        if process_quotes {
            if ch == '\'' && !in_double {
                in_single = true;
                i += 1;
                continue;
            }
            if ch == '"' {
                in_double = !in_double;
                i += 1;
                continue;
            }
        }

        if ch == '$' {
            if i + 1 >= chars.len() {
                push_char_bounded(&mut out, '$')?;
                i += 1;
                continue;
            }
            let next = chars[i + 1];
            if next == '{' {
                let (expanded, next_idx) = expand_braced(
                    &chars,
                    i + 2,
                    vars,
                    escape,
                    process_quotes,
                    in_double,
                    depth + 1,
                )?;
                push_str_bounded(&mut out, &expanded)?;
                i = next_idx;
                continue;
            }
            if is_var_start(next) {
                let start = i + 1;
                let mut end = start + 1;
                while end < chars.len() && is_var_continue(chars[end]) {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                if let Some(val) = vars.get(&name) {
                    push_str_bounded(&mut out, val)?;
                }
                i = end;
                continue;
            }
            push_char_bounded(&mut out, '$')?;
            i += 1;
            continue;
        }

        push_char_bounded(&mut out, ch)?;
        i += 1;
    }

    if process_quotes && (in_single || in_double) {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!("unterminated quote in {input:?}"),
        });
    }

    Ok(out)
}

fn expand_braced(
    chars: &[char],
    start: usize,
    vars: &BTreeMap<String, String>,
    escape: char,
    process_quotes: bool,
    outer_in_double: bool,
    depth: usize,
) -> Result<(String, usize), ImageError> {
    // Honor quotes inside `${...}` only when quote processing is active and we are NOT already
    // inside double quotes (so apostrophes in `expand_vars("${X:-don't}")` and
    // `ENV MSG="${X:-don't}"` are literal rather than opening single quotes).
    let inner_quotes = process_quotes && !outer_in_double;

    let mut brace_depth = 1usize;
    let mut j = start;
    let mut in_single = false;
    let mut in_double = false;
    while j < chars.len() {
        let c = chars[j];
        if inner_quotes && in_single {
            if c == '\'' {
                in_single = false;
            }
            j += 1;
            continue;
        }
        if c == escape && j + 1 < chars.len() {
            j += 2;
            continue;
        }
        if inner_quotes {
            if c == '\'' && !in_double {
                in_single = true;
                j += 1;
                continue;
            }
            if c == '"' {
                in_double = !in_double;
                j += 1;
                continue;
            }
        }
        if c == '$' && j + 1 < chars.len() && chars[j + 1] == '{' {
            brace_depth += 1;
            j += 2;
            continue;
        }
        if c == '}' {
            brace_depth -= 1;
            if brace_depth == 0 {
                break;
            }
        }
        j += 1;
    }

    if brace_depth != 0 {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: "unterminated `${...}` variable expansion".into(),
        });
    }

    let inner: String = chars[start..j].iter().collect();
    let end_idx = j + 1;

    if inner.is_empty() {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: "empty variable name in `${}`".into(),
        });
    }

    // Parse variable name prefix.
    let inner_chars: Vec<char> = inner.chars().collect();
    if !is_var_start(inner_chars[0]) {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!("invalid variable name in `${{{inner}}}`"),
        });
    }
    let mut name_end = 1usize;
    while name_end < inner_chars.len() && is_var_continue(inner_chars[name_end]) {
        name_end += 1;
    }
    let name: String = inner_chars[..name_end].iter().collect();
    let rest: String = inner_chars[name_end..].iter().collect();

    if rest.is_empty() {
        return Ok((vars.get(&name).cloned().unwrap_or_default(), end_idx));
    }

    let val = vars.get(&name);
    let expanded = if let Some(word) = rest.strip_prefix(":-") {
        match val {
            Some(v) if !v.is_empty() => v.clone(),
            _ => expand_internal(word, vars, escape, inner_quotes, depth)?,
        }
    } else if let Some(word) = rest.strip_prefix('-') {
        match val {
            Some(v) => v.clone(),
            None => expand_internal(word, vars, escape, inner_quotes, depth)?,
        }
    } else if let Some(word) = rest.strip_prefix(":+") {
        match val {
            Some(v) if !v.is_empty() => expand_internal(word, vars, escape, inner_quotes, depth)?,
            _ => String::new(),
        }
    } else if let Some(word) = rest.strip_prefix('+') {
        match val {
            Some(_) => expand_internal(word, vars, escape, inner_quotes, depth)?,
            None => String::new(),
        }
    } else {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!("unsupported parameter expansion modifier in `${{{inner}}}`"),
        });
    };

    Ok((expanded, end_idx))
}

fn is_var_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_var_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Strip quotes and unescape characters without expanding `$VAR` references.
fn unquote_word(input: &str, escape: char) -> Result<String, ImageError> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if ch == escape && i + 1 < chars.len() {
            let next = chars[i + 1];
            if in_double {
                if next == '"' || next == escape {
                    out.push(next);
                    i += 2;
                    continue;
                }
                out.push(ch);
                i += 1;
                continue;
            }
            out.push(next);
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }

    if in_single || in_double {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!("unterminated quote in {input:?}"),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Dockerfile Lexer (Directives, Logical Lines, Continuations, Heredocs)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct LogicalStatement {
    line: usize,
    text: String,
    heredocs: Vec<Heredoc>,
}

#[derive(Clone, Debug)]
struct PendingHeredoc {
    name: String,
    chomp: bool,
    expand: bool,
}

fn parse_dockerfile(input: &str) -> Result<Dockerfile, ImageError> {
    // Strip UTF-8 BOM and normalize CRLF to LF.
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let normalized = stripped.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized.split('\n').collect();

    // Phase 1: Parse leading parser directives.
    let mut directives = ParserDirectives::default();
    let mut seen_escape = false;
    let mut seen_syntax = false;
    let mut seen_check = false;
    let mut idx = 0usize;

    while idx < raw_lines.len() {
        let line_no = idx + 1;
        let line = raw_lines[idx];
        let trimmed = line.trim_start_matches([' ', '\t']);
        let Some(after_hash) = trimmed.strip_prefix('#') else {
            break;
        };
        let Some((raw_key, raw_val)) = after_hash.split_once('=') else {
            break;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if key.eq_ignore_ascii_case("escape") {
            if seen_escape {
                return Err(ImageError::DockerfileParse {
                    line: line_no,
                    message: "duplicate `escape` parser directive".into(),
                });
            }
            seen_escape = true;
            match val {
                "\\" => directives.escape = '\\',
                "`" => directives.escape = '`',
                other => {
                    return Err(ImageError::DockerfileParse {
                        line: line_no,
                        message: format!(
                            "invalid `escape` parser directive {other:?}: must be `\\` or `` ` ``"
                        ),
                    });
                }
            }
            idx += 1;
        } else if key.eq_ignore_ascii_case("syntax") {
            if seen_syntax {
                return Err(ImageError::DockerfileParse {
                    line: line_no,
                    message: "duplicate `syntax` parser directive".into(),
                });
            }
            if val.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line: line_no,
                    message: "empty `syntax` parser directive".into(),
                });
            }
            seen_syntax = true;
            directives.syntax = Some(val.to_owned());
            idx += 1;
        } else if key.eq_ignore_ascii_case("check") {
            if seen_check {
                return Err(ImageError::DockerfileParse {
                    line: line_no,
                    message: "duplicate `check` parser directive".into(),
                });
            }
            seen_check = true;
            directives.check = Some(val.to_owned());
            idx += 1;
        } else {
            // Unrecognized `# key=value` is a normal comment and terminates directive scanning.
            break;
        }
    }

    // Phase 2: Assemble logical statements (handling continuations, inline comments, heredocs).
    let statements = collect_logical_statements(&raw_lines, idx, directives.escape)?;

    // Phase 3: Parse instructions into global ARGs + stages.
    let mut global_args: Vec<ArgDecl> = Vec::new();
    let mut global_arg_values: BTreeMap<String, String> = BTreeMap::new();
    let mut global_arg_bytes = 0usize;
    let mut stages: Vec<Stage> = Vec::new();
    let mut stage_name_to_idx: HashMap<String, usize> = HashMap::new();

    for stmt in statements {
        let (kw, rest) = split_keyword(&stmt.text);
        let kw_upper = kw.to_ascii_uppercase();

        if kw_upper == "FROM" {
            let stage_idx = stages.len();
            let stage = parse_from(
                stmt.line,
                stage_idx,
                rest,
                directives.escape,
                &global_arg_values,
                &stage_name_to_idx,
            )?;
            if let Some(name) = &stage.name {
                let lower = name.to_ascii_lowercase();
                if stage_name_to_idx.contains_key(&lower) {
                    return Err(ImageError::DockerfileParse {
                        line: stmt.line,
                        message: format!("duplicate build stage name {name:?}"),
                    });
                }
                stage_name_to_idx.insert(lower, stage_idx);
            }
            stages.push(stage);
            continue;
        }

        if stages.is_empty() {
            if kw_upper == "ARG" {
                let decls = parse_arg(stmt.line, rest, directives.escape)?;
                for decl in decls {
                    if let Some(raw_def) = &decl.raw_default {
                        let expanded = expand_word(raw_def, &global_arg_values, directives.escape)
                            .map_err(|e| with_line(e, stmt.line))?;
                        let (next_count, next_bytes) = match global_arg_values.get(&decl.name) {
                            Some(old) => (
                                global_arg_values.len(),
                                (global_arg_bytes - old.len()).saturating_add(expanded.len()),
                            ),
                            None => (
                                global_arg_values.len().saturating_add(1),
                                global_arg_bytes
                                    .saturating_add(decl.name.len())
                                    .saturating_add(expanded.len()),
                            ),
                        };
                        if next_count > MAX_STAGE_ARGS {
                            return Err(ImageError::DockerfileParse {
                                line: stmt.line,
                                message: format!(
                                    "global ARG count {next_count} exceeds MAX_STAGE_ARGS ({MAX_STAGE_ARGS})"
                                ),
                            });
                        }
                        if next_bytes > MAX_STAGE_ARG_BYTES {
                            return Err(ImageError::DockerfileParse {
                                line: stmt.line,
                                message: format!(
                                    "global ARG total size {next_bytes} bytes exceeds MAX_STAGE_ARG_BYTES ({MAX_STAGE_ARG_BYTES} bytes)"
                                ),
                            });
                        }
                        global_arg_bytes = next_bytes;
                        global_arg_values.insert(decl.name.clone(), expanded);
                    }
                    global_args.push(decl);
                }
                continue;
            }
            return Err(ImageError::DockerfileParse {
                line: stmt.line,
                message: format!("instruction `{kw}` cannot appear before first `FROM`"),
            });
        }

        let instr = parse_stage_instruction(
            stmt.line,
            &kw_upper,
            rest,
            directives.escape,
            stmt.heredocs,
            false,
        )?;
        stages
            .last_mut()
            .expect("stages non-empty")
            .instructions
            .push(instr);
    }

    if stages.is_empty() {
        return Err(ImageError::DockerfileParse {
            line: 1,
            message: "Dockerfile contains no `FROM` instruction".into(),
        });
    }

    Ok(Dockerfile {
        directives,
        global_args,
        stages,
    })
}

fn collect_logical_statements(
    lines: &[&str],
    mut idx: usize,
    escape: char,
) -> Result<Vec<LogicalStatement>, ImageError> {
    let mut out = Vec::new();

    while idx < lines.len() {
        let trimmed = lines[idx].trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }

        let start_line = idx + 1;
        let mut acc = String::new();
        let mut first = true;

        loop {
            if idx >= lines.len() {
                break;
            }
            let raw = lines[idx];
            idx += 1;

            if !first {
                let t = raw.trim_start_matches([' ', '\t']);
                if t.is_empty() || t.starts_with('#') {
                    // BuildKit/Docker skips blank and comment lines inside continuations.
                    continue;
                }
            }
            first = false;

            let without_trailing_ws = raw.trim_end_matches([' ', '\t']);
            if let Some(prefix) = without_trailing_ws.strip_suffix(escape) {
                acc.push_str(prefix);
                // Continue reading next logical segment.
                continue;
            }

            acc.push_str(raw);
            break;
        }

        let trimmed_stmt = acc.trim();
        if trimmed_stmt.is_empty() {
            continue;
        }

        // Detect BuildKit heredoc markers on RUN / COPY / ADD (including `ONBUILD RUN|COPY|ADD`).
        let (kw, rest) = split_keyword(trimmed_stmt);
        let kw_upper = kw.to_ascii_uppercase();
        let pending = detect_statement_heredocs(&kw_upper, rest, escape);

        let mut heredocs = Vec::with_capacity(pending.len());
        for spec in pending {
            let mut body = String::new();
            let mut closed = false;
            while idx < lines.len() {
                let raw_line = lines[idx];
                idx += 1;
                let effective = if spec.chomp {
                    raw_line.trim_start_matches('\t')
                } else {
                    raw_line
                };
                if effective == spec.name {
                    closed = true;
                    break;
                }
                body.push_str(effective);
                body.push('\n');
            }
            if !closed {
                return Err(ImageError::DockerfileParse {
                    line: start_line,
                    message: format!("unterminated heredoc delimiter {:?}", spec.name),
                });
            }
            heredocs.push(Heredoc {
                name: spec.name,
                content: body,
                chomp: spec.chomp,
                expand: spec.expand,
            });
        }

        out.push(LogicalStatement {
            line: start_line,
            text: trimmed_stmt.to_owned(),
            heredocs,
        });
    }

    Ok(out)
}

fn split_keyword(stmt: &str) -> (&str, &str) {
    let s = stmt.trim_start_matches([' ', '\t']);
    match s.find([' ', '\t']) {
        Some(pos) => (&s[..pos], s[pos..].trim_start_matches([' ', '\t'])),
        None => (s, ""),
    }
}

/// Detect heredoc specifiers on a `COPY` or `ADD` instruction (standalone words starting with `<<`).
fn detect_copy_heredocs(rest: &str, escape: char) -> Vec<PendingHeredoc> {
    let (_, remainder) = split_leading_flags(rest, escape);
    if remainder.trim_start().starts_with('[') && try_parse_json_string_array(remainder).is_some() {
        return Vec::new();
    }
    let Ok(tokens) = split_shell_tokens(remainder, escape) else {
        return Vec::new();
    };
    if tokens.len() < 2 {
        return Vec::new();
    }
    let mut specs = Vec::new();
    // Only source operands (all tokens except final destination) can be heredocs.
    for tok in &tokens[..tokens.len() - 1] {
        if let Some(spec) = parse_heredoc_token(tok, true) {
            specs.push(spec);
        }
    }
    specs
}

fn detect_statement_heredocs(kw_upper: &str, rest: &str, escape: char) -> Vec<PendingHeredoc> {
    match kw_upper {
        "RUN" => detect_run_heredocs(rest, escape),
        "COPY" | "ADD" => detect_copy_heredocs(rest, escape),
        "ONBUILD" => {
            let (inner_kw, inner_rest) = split_keyword(rest.trim());
            match inner_kw.to_ascii_uppercase().as_str() {
                "RUN" => detect_run_heredocs(inner_rest, escape),
                "COPY" | "ADD" => detect_copy_heredocs(inner_rest, escape),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// Detect heredoc specifiers inside a `RUN` instruction (ignoring quoted strings, `$((...))`
/// arithmetic expansions, and trailing unquoted `#` shell comments).
fn detect_run_heredocs(rest: &str, escape: char) -> Vec<PendingHeredoc> {
    let (_, remainder) = split_leading_flags(rest, escape);
    let trimmed = remainder.trim();
    if trimmed.starts_with('[') && try_parse_json_string_array(trimmed).is_some() {
        return Vec::new();
    }

    let bytes = trimmed.as_bytes();
    let escape_byte = escape as u8;
    let mut specs = Vec::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    // Stack of nested `(` counts for active `$(( ... ))` arithmetic expansions.
    let mut arith_stack: Vec<usize> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == escape_byte && i + 1 < bytes.len() {
            // `b == escape_byte` is ASCII (< 0x80), so `i + 1` is guaranteed a UTF-8 char boundary.
            let next_char_len = trimmed[i + 1..].chars().next().map_or(0, char::len_utf8);
            i += 1 + next_char_len;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }

        if !in_double {
            // Stop at unquoted `#` shell comments at a word boundary.
            if arith_stack.is_empty()
                && b == b'#'
                && (i == 0
                    || matches!(
                        bytes[i - 1],
                        b' ' | b'\t' | b';' | b'|' | b'&' | b'(' | b')'
                    ))
            {
                break;
            }
            if bytes[i..].starts_with(b"$((") {
                arith_stack.push(0);
                i += 3;
                continue;
            }
            if let Some(paren_depth) = arith_stack.last_mut() {
                if b == b'(' {
                    *paren_depth += 1;
                    i += 1;
                    continue;
                }
                if *paren_depth > 0 && b == b')' {
                    *paren_depth -= 1;
                    i += 1;
                    continue;
                }
                if *paren_depth == 0 && bytes[i..].starts_with(b"))") {
                    arith_stack.pop();
                    i += 2;
                    continue;
                }
            }
        }

        if !in_double && arith_stack.is_empty() && bytes[i..].starts_with(b"<<") {
            // Skip `<<<` here-strings.
            if bytes.get(i + 2) == Some(&b'<') {
                i += 3;
                continue;
            }
            // Must not be preceded by `<` or an alphanumeric/underscore char (avoids `1<<2` or `a<<b`).
            let prev_ok = i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b';' | b'|' | b'&' | b'(' | b')'
                );
            if prev_ok {
                let mut end = i + 2;
                if bytes.get(end) == Some(&b'-') {
                    end += 1;
                }
                if let Some(&q) = bytes.get(end)
                    && (q == b'\'' || q == b'"')
                {
                    end += 1;
                    while end < bytes.len() && bytes[end] != q {
                        end += 1;
                    }
                    if end < bytes.len() {
                        end += 1;
                    }
                } else {
                    if bytes.get(end) == Some(&b'\\') {
                        end += 1;
                    }
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                    {
                        end += 1;
                    }
                }
                // Both `i` (ASCII `<`) and `end` (ASCII quote/ident end or `bytes.len()`) are
                // guaranteed UTF-8 character boundaries.
                let candidate = &trimmed[i..end];
                if let Some(spec) = parse_heredoc_token(candidate, false) {
                    specs.push(spec);
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }

    specs
}

/// Parse a single `<<[-]?["']?NAME["']?` heredoc token.
fn parse_heredoc_token(tok: &str, allow_filename_chars: bool) -> Option<PendingHeredoc> {
    let after = tok.strip_prefix("<<")?;
    if after.starts_with('<') {
        return None;
    }
    let (chomp, after_dash) = match after.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, after),
    };
    if after_dash.is_empty() {
        return None;
    }

    let (expand, name) = if let Some(inner) = after_dash
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        (false, inner)
    } else if let Some(inner) = after_dash
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
    {
        (false, inner)
    } else if let Some(inner) = after_dash.strip_prefix('\\') {
        (false, inner)
    } else {
        (true, after_dash)
    };

    if name.is_empty() {
        return None;
    }

    if allow_filename_chars {
        // The name becomes a file name under the COPY destination, so `.` / `..` would escape it.
        if matches!(name, "." | "..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return None;
        }
    } else {
        let first = name.as_bytes()[0];
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
    }

    Some(PendingHeredoc {
        name: name.to_owned(),
        chomp,
        expand,
    })
}

// ---------------------------------------------------------------------------
// Instruction Parsers
// ---------------------------------------------------------------------------

fn parse_from(
    line: usize,
    stage_index: usize,
    rest: &str,
    escape: char,
    global_args: &BTreeMap<String, String>,
    prior_stages: &HashMap<String, usize>,
) -> Result<Stage, ImageError> {
    let (flags, remainder) = split_leading_flags(rest, escape);
    let mut platform_raw: Option<String> = None;

    for flag in flags {
        if let Some(val) = flag.strip_prefix("--platform=") {
            if val.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`FROM --platform=` requires a non-empty platform".into(),
                });
            }
            platform_raw = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("unknown flag {flag:?} on `FROM`"),
            });
        }
    }

    let parts: Vec<&str> = remainder.split_whitespace().collect();
    if parts.is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: "`FROM` requires a base image".into(),
        });
    }

    let base_raw = parts[0].to_owned();
    let name = match parts.len() {
        1 => None,
        3 if parts[1].eq_ignore_ascii_case("AS") => {
            let stage_name = parts[2];
            if !is_valid_stage_name(stage_name) {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: format!("invalid stage name {stage_name:?}"),
                });
            }
            Some(stage_name.to_owned())
        }
        _ => {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("malformed `FROM` arguments: {remainder:?}"),
            });
        }
    };

    let platform = match &platform_raw {
        Some(raw) => Some(expand_vars(raw, global_args, escape).map_err(|e| with_line(e, line))?),
        None => None,
    };

    let expanded_base =
        expand_vars(&base_raw, global_args, escape).map_err(|e| with_line(e, line))?;
    let base = resolve_stage_base(&expanded_base, prior_stages);

    Ok(Stage {
        index: stage_index,
        line,
        platform_raw,
        platform,
        base_raw,
        base,
        name,
        instructions: Vec::new(),
    })
}

pub(crate) fn resolve_stage_base(
    expanded_base: &str,
    prior_stages: &HashMap<String, usize>,
) -> StageBase {
    if expanded_base.eq_ignore_ascii_case("scratch") {
        return StageBase::Scratch;
    }
    if let Some(&idx) = prior_stages.get(&expanded_base.to_ascii_lowercase()) {
        return StageBase::Stage(idx);
    }
    StageBase::Image(expanded_base.to_owned())
}

fn is_valid_stage_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn parse_stage_instruction(
    line: usize,
    kw_upper: &str,
    rest: &str,
    escape: char,
    heredocs: Vec<Heredoc>,
    inside_onbuild: bool,
) -> Result<Instruction, ImageError> {
    let kind = match kw_upper {
        "ARG" => InstructionKind::Arg(parse_arg(line, rest, escape)?),
        "ENV" => InstructionKind::Env(parse_key_values(line, "ENV", rest, escape)?),
        "LABEL" => InstructionKind::Label(parse_key_values(line, "LABEL", rest, escape)?),
        "RUN" => InstructionKind::Run(parse_run(line, rest, escape, heredocs)?),
        "COPY" => InstructionKind::Copy(parse_copy(line, rest, escape, heredocs)?),
        "ADD" => InstructionKind::Add(parse_add(line, rest, escape, heredocs)?),
        "WORKDIR" => {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`WORKDIR` requires a path".into(),
                });
            }
            InstructionKind::Workdir(trimmed.to_owned())
        }
        "USER" => {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`USER` requires a user specification".into(),
                });
            }
            InstructionKind::User(trimmed.to_owned())
        }
        "ENTRYPOINT" => InstructionKind::Entrypoint(parse_command_form(rest)),
        "CMD" => InstructionKind::Cmd(parse_command_form(rest)),
        "EXPOSE" => {
            let ports: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
            if ports.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`EXPOSE` requires at least one port".into(),
                });
            }
            InstructionKind::Expose(ports)
        }
        "VOLUME" => InstructionKind::Volume(parse_volume(line, rest, escape)?),
        "STOPSIGNAL" => {
            let sig = rest.trim();
            if sig.is_empty() || sig.contains(char::is_whitespace) {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`STOPSIGNAL` requires a single signal argument".into(),
                });
            }
            InstructionKind::Stopsignal(sig.to_owned())
        }
        "SHELL" => {
            let Some(arr) = try_parse_json_string_array(rest.trim()) else {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`SHELL` requires a JSON array of strings".into(),
                });
            };
            if arr.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`SHELL` array cannot be empty".into(),
                });
            }
            InstructionKind::Shell(arr)
        }
        "HEALTHCHECK" => InstructionKind::Healthcheck(parse_healthcheck(line, rest, escape)?),
        "ONBUILD" => {
            if inside_onbuild {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "chaining `ONBUILD` inside `ONBUILD` is not allowed".into(),
                });
            }
            let inner_trimmed = rest.trim();
            if inner_trimmed.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`ONBUILD` requires an inner instruction".into(),
                });
            }
            let (inner_kw, inner_rest) = split_keyword(inner_trimmed);
            let inner_upper = inner_kw.to_ascii_uppercase();
            if matches!(inner_upper.as_str(), "FROM" | "ONBUILD" | "MAINTAINER") {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: format!("`{inner_upper}` is not allowed as an `ONBUILD` trigger"),
                });
            }
            let inner =
                parse_stage_instruction(line, &inner_upper, inner_rest, escape, heredocs, true)?;
            InstructionKind::Onbuild(Box::new(inner))
        }
        "MAINTAINER" => {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`MAINTAINER` requires a non-empty argument".into(),
                });
            }
            InstructionKind::Maintainer(trimmed.to_owned())
        }
        other => {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("unknown Dockerfile instruction `{other}`"),
            });
        }
    };

    Ok(Instruction { line, kind })
}

fn parse_arg(line: usize, rest: &str, escape: char) -> Result<Vec<ArgDecl>, ImageError> {
    let tokens = split_shell_tokens(rest, escape).map_err(|e| with_line(e, line))?;
    if tokens.is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: "`ARG` requires at least one argument name".into(),
        });
    }

    let mut decls = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if let Some((name, raw_def)) = tok.split_once('=') {
            if name.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: "`ARG` has empty variable name before `=`".into(),
                });
            }
            let default = unquote_word(raw_def, escape).map_err(|e| with_line(e, line))?;
            decls.push(ArgDecl {
                line,
                name: name.to_owned(),
                default: Some(default),
                raw_default: Some(raw_def.to_owned()),
            });
        } else {
            decls.push(ArgDecl {
                line,
                name: tok,
                default: None,
                raw_default: None,
            });
        }
    }
    Ok(decls)
}

/// Parse `ENV` or `LABEL` in either modern (`K1=V1 K2="V 2"`) or legacy (`K V with spaces`) form.
fn parse_key_values(
    line: usize,
    instr_name: &str,
    rest: &str,
    escape: char,
) -> Result<Vec<KeyValue>, ImageError> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: format!("`{instr_name}` requires at least one key-value pair"),
        });
    }

    // Inspect ONLY the first shell word before tokenizing the rest of the line so legacy
    // space-delimited values containing apostrophes (e.g. `ENV MSG don't panic`) are not
    // rejected as unterminated quotes!
    let (first_word, after_first) =
        split_first_shell_word(trimmed, escape).map_err(|e| with_line(e, line))?;

    if has_unquoted_eq(first_word, escape) {
        let tokens = split_shell_tokens(trimmed, escape).map_err(|e| with_line(e, line))?;
        let mut pairs = Vec::with_capacity(tokens.len());
        for tok in tokens {
            let Some(eq_pos) = find_unquoted_eq(&tok, escape) else {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: format!("`{instr_name}` token {tok:?} missing `=` in multi-pair form"),
                });
            };
            let raw_key = &tok[..eq_pos];
            let raw_val = &tok[eq_pos + 1..];
            let key = unquote_word(raw_key, escape).map_err(|e| with_line(e, line))?;
            if key.is_empty() {
                return Err(ImageError::DockerfileParse {
                    line,
                    message: format!("`{instr_name}` contains empty key before `=`"),
                });
            }
            let value = unquote_word(raw_val, escape).map_err(|e| with_line(e, line))?;
            pairs.push(KeyValue {
                key,
                value,
                raw_value: raw_val.to_owned(),
            });
        }
        Ok(pairs)
    } else {
        // Legacy space-delimited single-pair form: `ENV <key> <value>` / `LABEL <key> <value>`.
        let raw_val = after_first.trim_start_matches([' ', '\t']);
        if raw_val.is_empty() {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!(
                    "`{instr_name}` legacy form requires a value after key {first_word:?}"
                ),
            });
        }
        let key = unquote_word(first_word, escape).map_err(|e| with_line(e, line))?;
        if key.is_empty() {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("`{instr_name}` contains empty key"),
            });
        }
        // In legacy `ENV KEY value with spaces`, preserve spaces as a single value; unquote if
        // quoted/escaped cleanly, otherwise keep raw string verbatim.
        let value = unquote_word(raw_val, escape).unwrap_or_else(|_| raw_val.to_owned());
        Ok(vec![KeyValue {
            key,
            value,
            raw_value: raw_val.to_owned(),
        }])
    }
}

/// Extract the first shell word (respecting quotes and escapes) without parsing the remaining tail.
fn split_first_shell_word(input: &str, escape: char) -> Result<(&str, &str), ImageError> {
    let mut in_single = false;
    let mut in_double = false;
    let mut iter = input.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if ch == escape {
            let _ = iter.next();
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = true;
            continue;
        }
        if ch == '"' {
            in_double = !in_double;
            continue;
        }
        if !in_double && matches!(ch, ' ' | '\t') {
            return Ok((&input[..idx], &input[idx..]));
        }
    }
    if in_single || in_double {
        return Err(ImageError::DockerfileParse {
            line: 0,
            message: format!("unterminated quote in {input:?}"),
        });
    }
    Ok((input, ""))
}

fn parse_run(
    line: usize,
    rest: &str,
    escape: char,
    heredocs: Vec<Heredoc>,
) -> Result<RunInstruction, ImageError> {
    let (flags, remainder) = split_leading_flags(rest, escape);
    let mut mounts = Vec::new();
    let mut network = None;
    let mut security = None;

    for flag in flags {
        if let Some(val) = flag.strip_prefix("--mount=") {
            mounts.push(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(val) = flag.strip_prefix("--network=") {
            network = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(val) = flag.strip_prefix("--security=") {
            security = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("unknown flag {flag:?} on `RUN`"),
            });
        }
    }

    let trimmed = remainder.trim();
    if trimmed.is_empty() && heredocs.is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: "`RUN` requires a command".into(),
        });
    }

    let command = parse_command_form(trimmed);
    Ok(RunInstruction {
        command,
        mounts,
        network,
        security,
        heredocs,
    })
}

fn parse_copy(
    line: usize,
    rest: &str,
    escape: char,
    heredocs: Vec<Heredoc>,
) -> Result<CopyInstruction, ImageError> {
    let (flags, remainder) = split_leading_flags(rest, escape);
    let mut from = None;
    let mut chown = None;
    let mut chmod = None;
    let mut link = false;
    let mut parents = false;
    let mut exclude = Vec::new();

    for flag in flags {
        if let Some(val) = flag.strip_prefix("--from=") {
            from = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(val) = flag.strip_prefix("--chown=") {
            chown = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(val) = flag.strip_prefix("--chmod=") {
            chmod = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(b) = parse_bool_flag(&flag, "--link", line)? {
            link = b;
        } else if let Some(b) = parse_bool_flag(&flag, "--parents", line)? {
            parents = b;
        } else if let Some(val) = flag.strip_prefix("--exclude=") {
            exclude.push(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("unknown flag {flag:?} on `COPY`"),
            });
        }
    }

    let (sources, dest) = parse_copy_or_add_operands(line, "COPY", remainder, escape, heredocs)?;
    Ok(CopyInstruction {
        from,
        chown,
        chmod,
        link,
        parents,
        exclude,
        sources,
        dest,
    })
}

fn parse_add(
    line: usize,
    rest: &str,
    escape: char,
    heredocs: Vec<Heredoc>,
) -> Result<AddInstruction, ImageError> {
    let (flags, remainder) = split_leading_flags(rest, escape);
    let mut chown = None;
    let mut chmod = None;
    let mut link = false;
    let mut keep_git_dir = false;
    let mut checksum = None;
    let mut unpack = None;
    let mut exclude = Vec::new();

    for flag in flags {
        if let Some(val) = flag.strip_prefix("--chown=") {
            chown = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(val) = flag.strip_prefix("--chmod=") {
            chmod = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(b) = parse_bool_flag(&flag, "--link", line)? {
            link = b;
        } else if let Some(b) = parse_bool_flag(&flag, "--keep-git-dir", line)? {
            keep_git_dir = b;
        } else if let Some(val) = flag.strip_prefix("--checksum=") {
            checksum = Some(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(b) = parse_bool_flag(&flag, "--unpack", line)? {
            unpack = Some(b);
        } else if let Some(val) = flag.strip_prefix("--exclude=") {
            exclude.push(unquote_word(val, escape).map_err(|e| with_line(e, line))?);
        } else {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("unknown flag {flag:?} on `ADD`"),
            });
        }
    }

    let (sources, dest) = parse_copy_or_add_operands(line, "ADD", remainder, escape, heredocs)?;
    Ok(AddInstruction {
        chown,
        chmod,
        link,
        keep_git_dir,
        checksum,
        unpack,
        exclude,
        sources,
        dest,
    })
}

fn parse_copy_or_add_operands(
    line: usize,
    instr_name: &str,
    remainder: &str,
    escape: char,
    heredocs: Vec<Heredoc>,
) -> Result<(Vec<CopySource>, String), ImageError> {
    let trimmed = remainder.trim();
    if let Some(arr) = try_parse_json_string_array(trimmed) {
        if arr.len() < 2 {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("`{instr_name}` requires at least one source and a destination"),
            });
        }
        let mut items = arr;
        let dest = items.pop().expect("len >= 2");
        let sources = items.into_iter().map(CopySource::Path).collect();
        return Ok((sources, dest));
    }

    let raw_tokens = split_shell_tokens(trimmed, escape).map_err(|e| with_line(e, line))?;
    if raw_tokens.len() < 2 {
        return Err(ImageError::DockerfileParse {
            line,
            message: format!("`{instr_name}` requires at least one source and a destination"),
        });
    }

    let mut raw_tokens = raw_tokens;
    let raw_dest = raw_tokens.pop().expect("len >= 2");
    let dest = unquote_word(&raw_dest, escape).map_err(|e| with_line(e, line))?;

    let mut heredoc_iter = heredocs.into_iter();
    let mut sources = Vec::with_capacity(raw_tokens.len());
    for tok in raw_tokens {
        if parse_heredoc_token(&tok, true).is_some() {
            let doc = heredoc_iter
                .next()
                .ok_or_else(|| ImageError::DockerfileParse {
                    line,
                    message: format!("missing heredoc body for `{instr_name}` operand {tok:?}"),
                })?;
            sources.push(CopySource::Heredoc(doc));
        } else {
            let path = unquote_word(&tok, escape).map_err(|e| with_line(e, line))?;
            sources.push(CopySource::Path(path));
        }
    }

    Ok((sources, dest))
}

fn parse_volume(line: usize, rest: &str, escape: char) -> Result<Vec<String>, ImageError> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: "`VOLUME` requires at least one mount point".into(),
        });
    }
    if let Some(arr) = try_parse_json_string_array(trimmed) {
        if arr.is_empty() {
            return Err(ImageError::DockerfileParse {
                line,
                message: "`VOLUME` array cannot be empty".into(),
            });
        }
        return Ok(arr);
    }
    let tokens = split_shell_tokens(trimmed, escape).map_err(|e| with_line(e, line))?;
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        out.push(unquote_word(&tok, escape).map_err(|e| with_line(e, line))?);
    }
    if out.is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: "`VOLUME` requires at least one mount point".into(),
        });
    }
    Ok(out)
}

fn parse_healthcheck(line: usize, rest: &str, escape: char) -> Result<Healthcheck, ImageError> {
    let trimmed = rest.trim();
    if trimmed.eq_ignore_ascii_case("NONE") {
        return Ok(Healthcheck::None);
    }

    let (flags, remainder) = split_leading_flags(trimmed, escape);
    let mut interval = None;
    let mut timeout = None;
    let mut start_period = None;
    let mut start_interval = None;
    let mut retries = None;

    for flag in flags {
        if let Some(v) = flag.strip_prefix("--interval=") {
            interval = Some(unquote_word(v, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(v) = flag.strip_prefix("--timeout=") {
            timeout = Some(unquote_word(v, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(v) = flag.strip_prefix("--start-period=") {
            start_period = Some(unquote_word(v, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(v) = flag.strip_prefix("--start-interval=") {
            start_interval = Some(unquote_word(v, escape).map_err(|e| with_line(e, line))?);
        } else if let Some(v) = flag.strip_prefix("--retries=") {
            let n: u32 = v.parse().map_err(|_| ImageError::DockerfileParse {
                line,
                message: format!("invalid `HEALTHCHECK --retries={v}`: expected integer"),
            })?;
            retries = Some(n);
        } else {
            return Err(ImageError::DockerfileParse {
                line,
                message: format!("unknown flag {flag:?} on `HEALTHCHECK`"),
            });
        }
    }

    let (subcmd, cmd_rest) = split_keyword(remainder);
    if !subcmd.eq_ignore_ascii_case("CMD") || cmd_rest.trim().is_empty() {
        return Err(ImageError::DockerfileParse {
            line,
            message: "`HEALTHCHECK` must be `NONE` or `[OPTIONS] CMD <command>`".into(),
        });
    }

    Ok(Healthcheck::Cmd {
        interval,
        timeout,
        start_period,
        start_interval,
        retries,
        command: parse_command_form(cmd_rest.trim()),
    })
}

fn parse_command_form(raw: &str) -> CommandForm {
    let trimmed = raw.trim();
    if trimmed.starts_with('[')
        && let Some(exec_args) = try_parse_json_string_array(trimmed)
    {
        return CommandForm::Exec(exec_args);
    }
    CommandForm::Shell(trimmed.to_owned())
}

fn try_parse_json_string_array(raw: &str) -> Option<Vec<String>> {
    let val = JsonValue::parse(raw).ok()?;
    let arr = val.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?.to_owned());
    }
    Some(out)
}

fn parse_bool_flag(flag: &str, name: &str, line: usize) -> Result<Option<bool>, ImageError> {
    if flag == name {
        return Ok(Some(true));
    }
    if let Some(rest) = flag.strip_prefix(name).and_then(|s| s.strip_prefix('=')) {
        return match rest.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Some(true)),
            "false" | "0" => Ok(Some(false)),
            _ => Err(ImageError::DockerfileParse {
                line,
                message: format!("invalid boolean value {rest:?} for flag `{name}`"),
            }),
        };
    }
    Ok(None)
}

/// Consume leading `--flag[=value]` tokens (respecting quotes inside `--flag="a b"`), returning
/// `(flags, remaining_slice)`. Stops on `--` (consuming `--`) or the first non-flag token.
fn split_leading_flags(input: &str, escape: char) -> (Vec<String>, &str) {
    let mut flags = Vec::new();
    let mut pos = 0usize;
    let bytes = input.as_bytes();

    loop {
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if !bytes[pos..].starts_with(b"--") {
            break;
        }
        // Scan one token respecting quotes & escapes.
        let tok_start = pos;
        let mut in_single = false;
        let mut in_double = false;
        while pos < bytes.len() {
            let b = bytes[pos];
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                pos += 1;
                continue;
            }
            if b == escape as u8 && pos + 1 < bytes.len() {
                let next_char_len = input[pos + 1..].chars().next().map_or(0, char::len_utf8);
                pos += 1 + next_char_len;
                continue;
            }
            if b == b'\'' && !in_double {
                in_single = true;
                pos += 1;
                continue;
            }
            if b == b'"' {
                in_double = !in_double;
                pos += 1;
                continue;
            }
            if !in_double && matches!(b, b' ' | b'\t') {
                break;
            }
            pos += 1;
        }
        let tok = &input[tok_start..pos];
        if tok == "--" {
            while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                pos += 1;
            }
            break;
        }
        flags.push(tok.to_owned());
    }

    (flags, &input[pos..])
}

/// Split whitespace-separated tokens while preserving quotes and escapes inside each token.
fn split_shell_tokens(input: &str, escape: char) -> Result<Vec<String>, ImageError> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < chars.len() {
        while i < chars.len() && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        let mut tok = String::new();
        let mut in_single = false;
        let mut in_double = false;

        while i < chars.len() {
            let ch = chars[i];
            if in_single {
                tok.push(ch);
                if ch == '\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if ch == escape {
                tok.push(ch);
                if i + 1 < chars.len() {
                    tok.push(chars[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if ch == '\'' && !in_double {
                in_single = true;
                tok.push(ch);
                i += 1;
                continue;
            }
            if ch == '"' {
                in_double = !in_double;
                tok.push(ch);
                i += 1;
                continue;
            }
            if !in_double && matches!(ch, ' ' | '\t') {
                break;
            }
            tok.push(ch);
            i += 1;
        }

        if in_single || in_double {
            return Err(ImageError::DockerfileParse {
                line: 0,
                message: format!("unterminated quote in token {tok:?}"),
            });
        }
        tokens.push(tok);
    }

    Ok(tokens)
}

fn find_unquoted_eq(tok: &str, escape: char) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut iter = tok.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if ch == escape {
            let _ = iter.next();
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = true;
            continue;
        }
        if ch == '"' {
            in_double = !in_double;
            continue;
        }
        if !in_double && ch == '=' {
            return Some(idx);
        }
    }
    None
}

fn has_unquoted_eq(tok: &str, escape: char) -> bool {
    find_unquoted_eq(tok, escape).is_some()
}

fn with_line(err: ImageError, line: usize) -> ImageError {
    match err {
        ImageError::DockerfileParse { line: 0, message } => {
            ImageError::DockerfileParse { line, message }
        }
        other => other,
    }
}

// ---------------------------------------------------------------------------
// `.dockerignore` Parser & Matcher
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
struct IgnoreRule {
    negated: bool,
    segments: Vec<GlobSegment>,
    raw: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum GlobSegment {
    /// Recursive wildcard `**` matching zero or more path segments.
    DoubleStar,
    /// Single path segment glob pattern (supporting `*`, `?`, `[...]`, `\x`).
    Pattern(String),
}

/// Parsed `.dockerignore` rule set matching Docker / BuildKit `patternmatcher` semantics.
///
/// Rules are evaluated in declaration order (last matching rule wins):
/// - Lines starting with `#` at column 0 are comments
/// - Blank / whitespace-only lines are ignored
/// - Leading `!` negates a rule (re-including matched paths)
/// - Patterns are rooted at the build context root (use `**/` to match at any depth)
/// - Ignoring a directory ignores all descendants unless a later `!` rule matches them
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DockerIgnore {
    rules: Vec<IgnoreRule>,
    has_negations: bool,
}

impl DockerIgnore {
    /// Construct an empty `.dockerignore` matcher (ignores nothing).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse a `.dockerignore` file from UTF-8 text.
    pub fn parse(input: &str) -> Result<Self, ImageError> {
        let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
        let mut rules = Vec::new();
        let mut has_negations = false;

        for raw_line in stripped.lines() {
            // Comments in `.dockerignore` start at column 0.
            if raw_line.starts_with('#') {
                continue;
            }
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let (negated, after_bang) = match trimmed.strip_prefix('!') {
                Some(rest) => (true, rest.trim_start()),
                None => (false, trimmed),
            };
            if after_bang.is_empty() {
                continue;
            }

            let cleaned = clean_ignore_pattern(after_bang)?;
            if cleaned.is_empty() {
                continue;
            }

            let segments = compile_glob_segments(&cleaned)?;
            if negated {
                has_negations = true;
            }
            rules.push(IgnoreRule {
                negated,
                segments,
                raw: trimmed.to_owned(),
            });
        }

        Ok(Self {
            rules,
            has_negations,
        })
    }

    /// Return the number of active rules.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Return `true` if there are no active ignore rules.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Return `true` if any rule uses `!` negation.
    pub fn has_negations(&self) -> bool {
        self.has_negations
    }

    /// Return `true` if the context-relative path `rel_path` should be excluded from the build
    /// context.
    ///
    /// Leading `/` and `./` prefixes and trailing `/` are normalized automatically.
    pub fn is_ignored(&self, rel_path: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let path_segs = split_clean_rel_path(rel_path);
        if path_segs.is_empty() {
            return false;
        }

        let mut ignored = false;
        for rule in &self.rules {
            if rule_matches_path_or_ancestor(&rule.segments, &path_segs) {
                ignored = !rule.negated;
            }
        }
        ignored
    }

    /// Return `true` if directory `rel_dir` is ignored AND no later negation rule can possibly
    /// re-include any file underneath `rel_dir`, allowing a directory walk to prune it early.
    pub fn can_prune_dir(&self, rel_dir: &str) -> bool {
        if !self.is_ignored(rel_dir) {
            return false;
        }
        if !self.has_negations {
            return true;
        }
        let dir_segs = split_clean_rel_path(rel_dir);
        if dir_segs.is_empty() {
            return false;
        }

        // Check if any negation rule appearing AFTER the last matching ignore rule could match a
        // descendant of `dir_segs`.
        let mut last_ignore_idx = None;
        for (idx, rule) in self.rules.iter().enumerate() {
            if !rule.negated && rule_matches_path_or_ancestor(&rule.segments, &dir_segs) {
                last_ignore_idx = Some(idx);
            }
        }
        let start = last_ignore_idx.map_or(0, |i| i + 1);
        for rule in &self.rules[start..] {
            if rule.negated && pattern_could_match_descendant(&rule.segments, &dir_segs) {
                return false;
            }
        }
        true
    }
}

/// Match a single path (context-relative) against a Docker-style glob pattern (supporting `**`,
/// `*`, `?`, `[...]`). Used both by `.dockerignore` and `COPY`/`ADD` source globbing.
pub(crate) fn match_glob_path(pattern: &str, rel_path: &str) -> Result<bool, ImageError> {
    let cleaned = clean_ignore_pattern(pattern)?;
    if cleaned.is_empty() {
        return Ok(false);
    }
    let pat_segs = compile_glob_segments(&cleaned)?;
    let path_segs = split_clean_rel_path(rel_path);
    Ok(match_segments(&pat_segs, &path_segs))
}

fn clean_ignore_pattern(raw: &str) -> Result<String, ImageError> {
    // Normalize separators and remove leading `/` or `./` and trailing `/`, collapsing `//`.
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.pop().is_none() {
                return Err(ImageError::DockerIgnore(format!(
                    "pattern {raw:?} escapes build context root"
                )));
            }
            continue;
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn split_clean_rel_path(rel_path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            let _ = parts.pop();
            continue;
        }
        parts.push(seg);
    }
    parts
}

fn compile_glob_segments(cleaned: &str) -> Result<Vec<GlobSegment>, ImageError> {
    let mut segs = Vec::new();
    for part in cleaned.split('/') {
        if part == "**" {
            if !matches!(segs.last(), Some(GlobSegment::DoubleStar)) {
                segs.push(GlobSegment::DoubleStar);
            }
        } else {
            validate_segment_glob(part)?;
            segs.push(GlobSegment::Pattern(part.to_owned()));
        }
    }
    Ok(segs)
}

fn validate_segment_glob(pat: &str) -> Result<(), ImageError> {
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                i += 2;
            }
            '[' => {
                i += 1;
                if i < chars.len() && (chars[i] == '!' || chars[i] == '^') {
                    i += 1;
                }
                if i < chars.len() && chars[i] == ']' {
                    i += 1;
                }
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '\\' {
                        i += 2;
                        continue;
                    }
                    if chars[i] == ']' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(ImageError::DockerIgnore(format!(
                        "unclosed character class `[` in pattern {pat:?}"
                    )));
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

fn rule_matches_path_or_ancestor(rule: &[GlobSegment], path: &[&str]) -> bool {
    for prefix_len in 1..=path.len() {
        if match_segments(rule, &path[..prefix_len]) {
            return true;
        }
    }
    false
}

/// Conservative prefix check: can `rule` match some descendant `dir + extra` (with `extra.len() >= 1`)?
fn pattern_could_match_descendant(rule: &[GlobSegment], dir: &[&str]) -> bool {
    // Check if any prefix of `rule` matches `dir` (so remaining segments could match descendants),
    // or if `rule` already matches `dir` or an ancestor of `dir`.
    if rule_matches_path_or_ancestor(rule, dir) {
        return true;
    }
    for rule_prefix_len in 1..=rule.len() {
        if match_segments(&rule[..rule_prefix_len], dir) {
            return true;
        }
    }
    false
}

fn match_segments(pat: &[GlobSegment], path: &[&str]) -> bool {
    // DP/iterative matching over segment slices (small, bounded, zero exponential blowup).
    let m = pat.len();
    let n = path.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;

    for i in 1..=m {
        if matches!(pat[i - 1], GlobSegment::DoubleStar) {
            dp[i][0] = dp[i - 1][0];
        }
    }

    for i in 1..=m {
        match &pat[i - 1] {
            GlobSegment::DoubleStar => {
                for j in 1..=n {
                    // `**` matches 0 segments (dp[i-1][j]) or consumes path[j-1] (dp[i][j-1]).
                    dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
                }
            }
            GlobSegment::Pattern(seg_pat) => {
                for j in 1..=n {
                    if dp[i - 1][j - 1] && match_segment_glob(seg_pat, path[j - 1]) {
                        dp[i][j] = true;
                    }
                }
            }
        }
    }

    dp[m][n]
}

fn match_segment_glob(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    match_segment_chars(&p, &t)
}

fn match_segment_chars(p: &[char], t: &[char]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '\\' if pi + 1 < p.len() => {
                    if p[pi + 1] == t[ti] {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_char_class(p, pi, t[ti])
                        && matched
                    {
                        pi = next_pi;
                        ti += 1;
                        continue;
                    }
                }
                literal => {
                    if literal == t[ti] {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
            }
        }

        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(p: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    debug_assert_eq!(p[start], '[');
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negated = if p[i] == '!' || p[i] == '^' {
        i += 1;
        true
    } else {
        false
    };

    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            let final_match = if negated { !matched } else { matched };
            return Some((final_match, i + 1));
        }
        first = false;

        let lo = if p[i] == '\\' && i + 1 < p.len() {
            i += 2;
            p[i - 1]
        } else {
            let c = p[i];
            i += 1;
            c
        };

        if i + 1 < p.len() && p[i] == '-' && p[i + 1] != ']' {
            i += 1; // '-'
            let hi = if p[i] == '\\' && i + 1 < p.len() {
                i += 2;
                p[i - 1]
            } else {
                let c = p[i];
                i += 1;
                c
            };
            if lo <= ch && ch <= hi {
                matched = true;
            }
        } else if ch == lo {
            matched = true;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variable_expansion_posix_forms() {
        let mut vars = BTreeMap::new();
        vars.insert("SET".into(), "val".into());
        vars.insert("EMPTY".into(), String::new());
        vars.insert("ALT".into(), "fallback".into());

        assert_eq!(expand_word("$SET", &vars, '\\').unwrap(), "val");
        assert_eq!(expand_word("${SET}", &vars, '\\').unwrap(), "val");
        assert_eq!(expand_word("${UNSET}", &vars, '\\').unwrap(), "");
        assert_eq!(expand_word("${SET:-def}", &vars, '\\').unwrap(), "val");
        assert_eq!(expand_word("${EMPTY:-def}", &vars, '\\').unwrap(), "def");
        assert_eq!(expand_word("${UNSET:-def}", &vars, '\\').unwrap(), "def");
        assert_eq!(expand_word("${EMPTY-def}", &vars, '\\').unwrap(), "");
        assert_eq!(expand_word("${UNSET-def}", &vars, '\\').unwrap(), "def");
        assert_eq!(expand_word("${SET:+yes}", &vars, '\\').unwrap(), "yes");
        assert_eq!(expand_word("${EMPTY:+yes}", &vars, '\\').unwrap(), "");
        assert_eq!(expand_word("${UNSET:+yes}", &vars, '\\').unwrap(), "");
        assert_eq!(expand_word("${EMPTY+yes}", &vars, '\\').unwrap(), "yes");
        assert_eq!(expand_word("${UNSET+yes}", &vars, '\\').unwrap(), "");
        assert_eq!(
            expand_word("${UNSET:-${ALT}}", &vars, '\\').unwrap(),
            "fallback"
        );
        // Single vs double quotes and escapes
        assert_eq!(expand_word("'$SET'", &vars, '\\').unwrap(), "$SET");
        assert_eq!(expand_word("\"$SET\"", &vars, '\\').unwrap(), "val");
        assert_eq!(expand_word("\\$SET", &vars, '\\').unwrap(), "$SET");
        assert_eq!(expand_word("`$SET", &vars, '`').unwrap(), "$SET");
        assert!(expand_word("${UNCLOSED", &vars, '\\').is_err());
    }

    #[test]
    fn dockerignore_semantics_match_buildkit() {
        let ignore = DockerIgnore::parse(
            r#"
# comment at col 0
*.log
!important.log
build/
!build/keep.txt
**/tmp/**
**/*.bak
secret/[a-c]?.txt
"#,
        )
        .unwrap();

        assert!(ignore.is_ignored("app.log"));
        assert!(!ignore.is_ignored("sub/app.log")); // rooted, not recursive!
        assert!(!ignore.is_ignored("important.log"));
        assert!(ignore.is_ignored("build"));
        assert!(ignore.is_ignored("build/out.o"));
        assert!(!ignore.is_ignored("build/keep.txt"));
        assert!(!ignore.can_prune_dir("build")); // negation beneath build!
        assert!(ignore.is_ignored("a/tmp/foo/bar"));
        assert!(ignore.is_ignored("tmp/x"));
        assert!(ignore.is_ignored("foo.bak"));
        assert!(ignore.is_ignored("a/b/foo.bak"));
        assert!(ignore.is_ignored("secret/a1.txt"));
        assert!(!ignore.is_ignored("secret/d1.txt"));
        assert!(!ignore.is_ignored("src/main.rs"));
    }

    #[test]
    fn dockerignore_star_with_negations() {
        let ignore = DockerIgnore::parse(
            r#"
*
!src/
!src/**
src/local.env
"#,
        )
        .unwrap();

        assert!(ignore.is_ignored("README.md"));
        assert!(!ignore.is_ignored("src"));
        assert!(!ignore.is_ignored("src/lib.rs"));
        assert!(!ignore.is_ignored("src/sub/mod.rs"));
        assert!(ignore.is_ignored("src/local.env"));
    }

    #[test]
    fn rejects_invalid_dockerfiles() {
        // Empty / comments only
        assert!(Dockerfile::parse("# just a comment\n").is_err());
        // Instruction before FROM (other than ARG)
        assert!(Dockerfile::parse("ENV A=1\nFROM alpine\n").is_err());
        // Invalid escape directive
        assert!(Dockerfile::parse("# escape=!\nFROM alpine\n").is_err());
        // Duplicate stage name (case-insensitive)
        assert!(Dockerfile::parse("FROM alpine AS Build\nFROM alpine AS build\n").is_err());
        // Unterminated heredoc
        assert!(Dockerfile::parse("FROM alpine\nRUN <<EOF\necho hi\n").is_err());
        // ONBUILD FROM disallowed
        assert!(Dockerfile::parse("FROM alpine\nONBUILD FROM scratch\n").is_err());
        // ONBUILD ONBUILD disallowed
        assert!(Dockerfile::parse("FROM alpine\nONBUILD ONBUILD RUN true\n").is_err());
        // SHELL must be JSON array
        assert!(Dockerfile::parse("FROM alpine\nSHELL /bin/bash -c\n").is_err());
    }
}
