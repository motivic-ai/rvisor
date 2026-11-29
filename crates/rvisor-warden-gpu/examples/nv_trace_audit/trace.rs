//! Parser for the text records `tools/native_gpu_trace/nvtrace.c` writes. A line that
//! does not parse is counted, never fatal.

/// A block of the traced process's memory before and after an ioctl.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Region {
    pub addr: u64,
    pub len: usize,
    pub pre: Vec<u8>,
    pub post: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The recorder loaded in a new process image.
    Start {
        parent: i32,
        profile: String,
    },
    /// First record of a forked child.
    Fork {
        parent: i32,
    },
    Open {
        fd: i32,
        errno: i32,
        path: String,
    },
    /// A descriptor the recorder did not see opened (inherited or received).
    Adopt {
        fd: i32,
        path: String,
    },
    Close {
        fd: i32,
    },
    Dup {
        old: i32,
        new: i32,
    },
    Ioctl {
        fd: i32,
        request: u64,
        ret: i64,
        errno: i32,
        /// `i` `_IOC_SIZE`, `t` layout table, `g` guessed; `s` appended for `syscall(2)`.
        how: String,
        regions: Vec<Region>,
    },
    Mmap {
        fd: i32,
        hint: u64,
        len: u64,
        prot: u64,
        flags: u64,
        offset: u64,
        errno: i32,
    },
    Munmap,
    Poll {
        ppoll: bool,
        timeout_ms: i64,
        ret: i64,
        /// Size of the whole poll set.
        nfds: usize,
        /// `(fd, events, revents)` of the recorded descriptors only.
        fds: Vec<(i32, u32, u32)>,
    },
    EpollCtl {
        fd: i32,
        op: i32,
        events: u32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub pid: i32,
    pub event: Event,
}

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s, 16).ok()
}

fn bytes(s: &str) -> Option<Vec<u8>> {
    if s == "-" {
        return Some(Vec::new());
    }
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn region(s: &str) -> Option<Region> {
    let mut it = s.split(':');
    let r = Region {
        addr: hex(it.next()?)?,
        len: it.next()?.parse().ok()?,
        pre: bytes(it.next()?)?,
        post: bytes(it.next()?)?,
    };
    it.next().is_none().then_some(r)
}

pub fn parse_line(line: &str) -> Option<Record> {
    // type pid tid seq t_ns, then the type's own fields.
    let mut it = line.splitn(6, ' ');
    let kind = it.next()?;
    let pid = it.next()?.parse().ok()?;
    let (_tid, _seq, _t) = (it.next()?, it.next()?, it.next()?);
    let rest = it.next()?;
    let f: Vec<&str> = rest.split(' ').collect();
    let num = |i: usize| -> Option<i64> { f.get(i)?.parse().ok() };
    let event = match kind {
        "X" => Event::Start {
            parent: num(0)? as i32,
            profile: f
                .iter()
                .find_map(|t| t.strip_prefix("profile="))
                .unwrap_or("none")
                .into(),
        },
        "F" => Event::Fork {
            parent: num(0)? as i32,
        },
        "O" => Event::Open {
            fd: num(0)? as i32,
            errno: num(2)? as i32,
            path: rest.splitn(4, ' ').nth(3)?.into(),
        },
        "A" => Event::Adopt {
            fd: num(0)? as i32,
            path: rest.split_once(' ')?.1.into(),
        },
        "C" => Event::Close { fd: num(0)? as i32 },
        "D" => Event::Dup {
            old: num(0)? as i32,
            new: num(1)? as i32,
        },
        "I" => Event::Ioctl {
            fd: num(0)? as i32,
            request: hex(f.get(1)?)?,
            ret: num(2)?,
            errno: num(3)? as i32,
            how: (*f.get(4)?).into(),
            regions: f[5..].iter().map(|s| region(s)).collect::<Option<_>>()?,
        },
        "M" => Event::Mmap {
            fd: num(0)? as i32,
            hint: hex(f.get(1)?)?,
            len: num(2)? as u64,
            prot: hex(f.get(3)?)?,
            flags: hex(f.get(4)?)?,
            offset: hex(f.get(5)?)?,
            errno: num(7)? as i32,
        },
        "U" => Event::Munmap,
        "P" | "Q" => Event::Poll {
            ppoll: kind == "Q",
            timeout_ms: num(0)?,
            ret: num(1)?,
            nfds: num(2)? as usize,
            fds: f[3..]
                .iter()
                .map(|s| {
                    let mut p = s.split(':');
                    Some((
                        p.next()?.parse().ok()?,
                        hex(p.next()?)? as u32,
                        hex(p.next()?)? as u32,
                    ))
                })
                .collect::<Option<_>>()?,
        },
        "E" => Event::EpollCtl {
            fd: num(0)? as i32,
            op: num(1)? as i32,
            events: hex(f.get(2)?)? as u32,
        },
        _ => return None,
    };
    Some(Record { pid, event })
}

/// Parsed records in file order and the number of lines that did not parse.
pub fn parse(text: &str) -> (Vec<Record>, usize) {
    let mut bad = 0;
    let records = text
        .lines()
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let r = parse_line(l);
            bad += usize::from(r.is_none());
            r
        })
        .collect();
    (records, bad)
}
