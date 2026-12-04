//! `#!` interpreter lines, read the way Linux `fs/binfmt_script.c` reads them.

use rvisor_kernel_abi::errno::Errno;

/// Linux `BINPRM_BUF_SIZE`: the line is parsed from this many leading bytes of the file.
pub const BINPRM_BUF_SIZE: usize = 256;

/// Interpreter path and its optional single argument.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Shebang<'a> {
    pub interp: &'a [u8],
    pub arg: Option<&'a [u8]>,
}

/// Parse the first bytes of a file, zero padded to [`BINPRM_BUF_SIZE`].
///
/// `None` if it is not a script. `ENOEXEC` if the line names no interpreter, or
/// has no newline in the buffer and the interpreter path may be cut off.
pub fn parse(buf: &[u8; BINPRM_BUF_SIZE]) -> Option<Result<Shebang<'_>, Errno>> {
    buf.starts_with(b"#!")
        .then(|| parse_line(buf).ok_or(Errno::ENOEXEC))
}

fn spacetab(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

fn c_str(s: &[u8]) -> &[u8] {
    &s[..s.iter().position(|&b| b == 0).unwrap_or(s.len())]
}

fn parse_line(buf: &[u8; BINPRM_BUF_SIZE]) -> Option<Shebang<'_>> {
    let last = BINPRM_BUF_SIZE - 1;
    let mut end = match c_str(buf).iter().position(|&b| b == b'\n') {
        Some(newline) => newline,
        None => {
            let name = (2..=last).find(|&i| !spacetab(buf[i]))?;
            (name..=last).find(|&i| spacetab(buf[i]) || buf[i] == 0)?;
            last
        }
    };
    while spacetab(buf[end - 1]) {
        end -= 1;
    }
    let name = (2..=end)
        .find(|&i| !spacetab(buf[i]))
        .filter(|&i| i != end)?;
    let sep = (name..=end).find(|&i| spacetab(buf[i]) || buf[i] == 0);
    // An argument that starts at a NUL is the empty string, as on Linux.
    let arg = sep
        .filter(|&s| buf[s] != 0)
        .and_then(|s| (s..=end).find(|&i| !spacetab(buf[i])));
    let name_end = if arg.is_some() { sep? } else { end };
    Some(Shebang {
        interp: c_str(&buf[name..name_end]),
        arg: arg.map(|a| c_str(&buf[a..end])),
    })
}

#[cfg(test)]
#[path = "script_tests.rs"]
mod tests;
