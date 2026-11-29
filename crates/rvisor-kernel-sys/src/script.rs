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
mod tests {
    use super::*;

    type Parsed = Option<Result<(Vec<u8>, Option<Vec<u8>>), Errno>>;

    fn line(text: &[u8]) -> Parsed {
        let mut buf = [0u8; BINPRM_BUF_SIZE];
        let n = text.len().min(BINPRM_BUF_SIZE);
        buf[..n].copy_from_slice(&text[..n]);
        parse(&buf).map(|r| r.map(|s| (s.interp.to_vec(), s.arg.map(<[u8]>::to_vec))))
    }

    fn ok(interp: &[u8], arg: Option<&[u8]>) -> Parsed {
        Some(Ok((interp.to_vec(), arg.map(<[u8]>::to_vec))))
    }

    #[test]
    fn not_a_script() {
        assert_eq!(line(b""), None);
        assert_eq!(line(b"#"), None);
        assert_eq!(line(b"\x7fELF"), None);
        assert_eq!(line(b" #!/bin/sh\n"), None);
    }

    #[test]
    fn interpreter_and_one_argument() {
        assert_eq!(line(b"#!/bin/sh\n"), ok(b"/bin/sh", None));
        assert_eq!(line(b"#!/bin/sh"), ok(b"/bin/sh", None));
        assert_eq!(line(b"#! \t/bin/sh  \t\nrest"), ok(b"/bin/sh", None));
        assert_eq!(line(b"#!/bin/sh -e\n"), ok(b"/bin/sh", Some(b"-e")));
        assert_eq!(
            line(b"#!/usr/bin/env  python3 -u \n"),
            ok(b"/usr/bin/env", Some(b"python3 -u")),
            "everything after the path is one argument"
        );
        assert_eq!(line(b"#!/i foo\0bar"), ok(b"/i", Some(b"foo")));
        assert_eq!(line(b"#!/i\0junk\n"), ok(b"/i", None));
        assert_eq!(line(b"#!/i  foo"), ok(b"/i", Some(b"foo")));
    }

    #[test]
    fn no_interpreter_is_enoexec() {
        for text in [&b"#!\n\n"[..], b"#!   \n", b"#! \t\n"] {
            assert_eq!(line(text), Some(Err(Errno::ENOEXEC)), "{text:?}");
        }
    }

    /// Without a newline Linux finds an empty name, which it then fails to open.
    #[test]
    fn empty_interpreter_name_without_newline() {
        for text in [&b"#!"[..], b"#! \t", b"#!\0/bin/sh\n"] {
            assert_eq!(line(text), ok(b"", None), "{text:?}");
        }
    }

    /// Linux quirk: with no newline, a trailing blank yields an empty argument.
    #[test]
    fn trailing_blank_without_newline_is_an_empty_argument() {
        assert_eq!(line(b"#!/bin/echo "), ok(b"/bin/echo", Some(b"")));
        assert_eq!(line(b"#!/bin/echo \n"), ok(b"/bin/echo", None));
    }

    #[test]
    fn line_longer_than_the_buffer() {
        let path = [&b"/"[..], &[b'p'; 300]].concat();
        let text = [b"#!", &path[..], b"\n"].concat();
        assert_eq!(
            line(&text),
            Some(Err(Errno::ENOEXEC)),
            "a path cut off by the buffer is never run"
        );

        let text = [b"#!/bin/sh ", &[b'A'; 300][..], b"\n"].concat();
        assert_eq!(
            line(&text),
            ok(b"/bin/sh", Some(&[b'A'; 245])),
            "the argument is cut at byte 255"
        );

        let text = [b"#!/bin/sh", &[b' '; 300][..], b"x\n"].concat();
        assert_eq!(line(&text), ok(b"/bin/sh", None));

        let mut text = [b"#!", &[b'p'; 253][..]].concat();
        assert_eq!(line(&text), ok(&[b'p'; 253], None), "NUL padded at 255");
        text.push(b'p');
        assert_eq!(line(&text), Some(Err(Errno::ENOEXEC)));
    }
}
