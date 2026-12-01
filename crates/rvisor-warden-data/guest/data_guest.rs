// Static musl x86-64 guest driving rvisor-infra-data over RVDT v1.
//
// argv: <unix|file> <path> <tag> <dict_iters> <ring_frames> <ring_batch> <ring_pipe>
//       <queue_rounds> <queue_batch> <msg_bytes>
//
// `unix` connects a Unix socket at <path>; `file` opens <path> (the rvisor data file).
// Every reply is checked; on success prints one key=value line per workload and DATA_GUEST_OK.
// `no_main`: musl's crt calls the C `main` below directly, skipping Rust's `lang_start` setup
// (stdio poll, SIGPIPE, stack-guard sigaltstack) as the kernel-sys socket guest does; the only
// unsafe is reading argv from that C entry.
#![no_main]

use std::ffi::{CStr, c_char, c_int};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

const HDR: usize = 24;
const FLAG_RESPONSE: u16 = 0x0001;
const OP_CREATE: u16 = 0x0006;
const OP_RING_APPEND: u16 = 0x0101;
const OP_RING_FETCH: u16 = 0x0102;
const OP_QUEUE_PUT: u16 = 0x0201;
const OP_QUEUE_GET: u16 = 0x0202;
const OP_DICT_GET: u16 = 0x0301;
const OP_DICT_PUT: u16 = 0x0302;
const KIND_RING: u8 = 1;
const KIND_QUEUE: u8 = 2;
const KIND_DICT: u8 = 3;
const OBJ_SINGLE_READER: u32 = 1;

type Res<T> = Result<T, String>;

struct Conn {
    f: File,
    tx: Vec<u8>,
    rx: Vec<u8>,
    start: usize,
    end: usize,
    next_id: u64,
}

fn put_u8(b: &mut Vec<u8>, v: u8) {
    b.push(v);
}
fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_bytes(b: &mut Vec<u8>, v: &[u8]) {
    put_u32(b, v.len() as u32);
    b.extend_from_slice(v);
}

struct Rd<'a> {
    b: &'a [u8],
    o: usize,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        if self.b.len() - self.o < n {
            return Err(format!("short reply payload at {} (+{n})", self.o));
        }
        let s = &self.b[self.o..self.o + n];
        self.o += n;
        Ok(s)
    }
    fn u8(&mut self) -> Res<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Res<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Res<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Res<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

impl Conn {
    fn open(transport: &str, path: &str) -> Res<Self> {
        let f = match transport {
            "unix" => File::from(OwnedFd::from(
                UnixStream::connect(path).map_err(|e| format!("connect {path}: {e}"))?,
            )),
            "file" => OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|e| format!("open {path}: {e}"))?,
            other => return Err(format!("unknown transport {other}")),
        };
        Ok(Self {
            f,
            tx: Vec::with_capacity(64 * 1024),
            rx: vec![0; 256 * 1024],
            start: 0,
            end: 0,
            next_id: 1,
        })
    }

    fn begin(&mut self, op: u16) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tx.clear();
        self.tx.extend_from_slice(b"RVDT");
        self.tx.extend_from_slice(&2u16.to_le_bytes());
        self.tx.extend_from_slice(&0u16.to_le_bytes());
        self.tx.extend_from_slice(&op.to_le_bytes());
        self.tx.extend_from_slice(&0u16.to_le_bytes());
        self.tx.extend_from_slice(&id.to_le_bytes());
        self.tx.extend_from_slice(&0u32.to_le_bytes());
        id
    }

    fn send(&mut self) -> Res<()> {
        let len = (self.tx.len() - HDR) as u32;
        self.tx[20..24].copy_from_slice(&len.to_le_bytes());
        self.f.write_all(&self.tx).map_err(|e| format!("write: {e}"))
    }

    fn fill(&mut self, need: usize) -> Res<()> {
        if self.rx.len() - self.start < need {
            self.rx.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
            if self.rx.len() < need {
                self.rx.resize(need, 0);
            }
        }
        while self.end - self.start < need {
            let n = self
                .f
                .read(&mut self.rx[self.end..])
                .map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                return Err("server closed connection".into());
            }
            self.end += n;
        }
        Ok(())
    }

    fn recv(&mut self, id: u64, op: u16) -> Res<&[u8]> {
        self.fill(HDR)?;
        let h = &self.rx[self.start..self.start + HDR];
        let flags = u16::from_le_bytes([h[6], h[7]]);
        let rop = u16::from_le_bytes([h[8], h[9]]);
        let status = u16::from_le_bytes([h[10], h[11]]);
        let sid = u64::from_le_bytes(h[12..20].try_into().unwrap());
        let len = u32::from_le_bytes(h[20..24].try_into().unwrap()) as usize;
        if &h[0..4] != b"RVDT" || flags & FLAG_RESPONSE == 0 {
            return Err("bad reply header".into());
        }
        if sid != id {
            return Err(format!("reply stream {sid} != {id}"));
        }
        if rop != op {
            return Err(format!("reply opcode {rop:#06x} != {op:#06x}"));
        }
        self.fill(HDR + len)?;
        let a = self.start + HDR;
        self.start = a + len;
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }
        let payload = &self.rx[a..a + len];
        if status != 0 {
            return Err(format!(
                "status {status}: {}",
                String::from_utf8_lossy(payload)
            ));
        }
        Ok(payload)
    }

    fn create(&mut self, kind: u8, name: &str, obj_flags: u32) -> Res<u64> {
        let id = self.begin(OP_CREATE);
        let t = &mut self.tx;
        put_u8(t, kind);
        put_bytes(t, b"guest-bench");
        put_bytes(t, name.as_bytes());
        put_u64(t, 0);
        put_u8(t, 0);
        put_u8(t, 0);
        put_u64(t, 0);
        put_u64(t, 0);
        put_u64(t, 0);
        put_u32(t, obj_flags);
        put_u8(t, 0);
        put_u8(t, 0);
        put_bytes(t, b"");
        self.send()?;
        let mut r = Rd {
            b: self.recv(id, OP_CREATE)?,
            o: 0,
        };
        let oid = r.u64()?;
        r.u8()?;
        if r.u8()? != kind {
            return Err(format!("created object {name} has wrong kind"));
        }
        Ok(oid)
    }
}

fn fill_msg(buf: &mut [u8], idx: u64) {
    let n = buf.len().min(8);
    buf[..n].copy_from_slice(&idx.to_le_bytes()[..n]);
    for (i, b) in buf.iter_mut().enumerate().skip(8) {
        *b = (idx as u8).wrapping_add(i as u8);
    }
}

fn pct(v: &mut [u64], p: usize) -> u64 {
    v.sort_unstable();
    v[(v.len() * p / 100).min(v.len() - 1)]
}

fn dict(c: &mut Conn, tag: &str, iters: usize, msg: usize) -> Res<()> {
    let oid = c.create(KIND_DICT, &format!("{tag}-dict"), 0)?;
    let warm = iters / 10;
    let mut puts = Vec::with_capacity(iters);
    let mut gets = Vec::with_capacity(iters);
    let mut val = vec![0u8; msg];
    let mut t0 = Instant::now();
    for i in 0..warm + iters {
        let key = format!("k{i:08}");
        fill_msg(&mut val, i as u64);

        let id = c.begin(OP_DICT_PUT);
        put_u64(&mut c.tx, oid);
        put_u32(&mut c.tx, 1);
        put_bytes(&mut c.tx, key.as_bytes());
        put_bytes(&mut c.tx, &val);
        c.send()?;
        let mut r = Rd {
            b: c.recv(id, OP_DICT_PUT)?,
            o: 0,
        };
        r.u64()?;
        if r.u32()? != 1 {
            return Err("DictPut wrote != 1".into());
        }
        let t1 = Instant::now();

        let id = c.begin(OP_DICT_GET);
        put_u64(&mut c.tx, oid);
        put_u32(&mut c.tx, 1);
        put_bytes(&mut c.tx, key.as_bytes());
        c.send()?;
        let mut r = Rd {
            b: c.recv(id, OP_DICT_GET)?,
            o: 0,
        };
        if r.u32()? != 1 || r.u8()? != 1 {
            return Err(format!("DictGet {key} missing"));
        }
        r.u64()?;
        if r.bytes()? != val.as_slice() {
            return Err(format!("DictGet {key} returned wrong value"));
        }
        let t2 = Instant::now();
        if i >= warm {
            puts.push((t1 - t0).as_nanos() as u64);
            gets.push((t2 - t1).as_nanos() as u64);
        }
        t0 = t2;
    }
    let key = format!("k{:08}", warm + iters - 1);
    let t0 = Instant::now();
    for _ in 0..iters {
        let id = c.begin(OP_DICT_GET);
        put_u64(&mut c.tx, oid);
        put_u32(&mut c.tx, 1);
        put_bytes(&mut c.tx, key.as_bytes());
        c.send()?;
        let mut r = Rd {
            b: c.recv(id, OP_DICT_GET)?,
            o: 0,
        };
        if r.u32()? != 1 || r.u8()? != 1 {
            return Err(format!("DictGet {key} missing"));
        }
        r.u64()?;
        if r.bytes()? != val.as_slice() {
            return Err(format!("DictGet {key} returned wrong value"));
        }
    }
    let mean = t0.elapsed().as_nanos() as u64 / iters as u64;
    println!("dict_get_loop n={iters} mean_ns={mean}");
    println!(
        "dict_put n={iters} p50_ns={} p99_ns={}",
        pct(&mut puts, 50),
        pct(&mut puts, 99)
    );
    println!(
        "dict_get n={iters} p50_ns={} p99_ns={}",
        pct(&mut gets, 50),
        pct(&mut gets, 99)
    );
    Ok(())
}

fn ring_frame(c: &mut Conn, oid: u64, frame: u64, batch: usize, msg: &mut [u8]) -> u64 {
    let id = c.begin(OP_RING_APPEND);
    put_u64(&mut c.tx, oid);
    put_u32(&mut c.tx, batch as u32);
    for j in 0..batch as u64 {
        fill_msg(msg, frame * batch as u64 + j);
        put_bytes(&mut c.tx, msg);
    }
    id
}

fn ring(c: &mut Conn, tag: &str, frames: usize, batch: usize, pipe: usize, msg: usize) -> Res<()> {
    let oid = c.create(KIND_RING, &format!("{tag}-ring"), 0)?;
    let mut m = vec![0u8; msg];
    let mut inflight = std::collections::VecDeque::with_capacity(pipe);
    let mut sent = 0u64;
    let mut next_first = None;
    let mut last_first = 0u64;
    let t0 = Instant::now();
    while (sent as usize) < frames || !inflight.is_empty() {
        while (sent as usize) < frames && inflight.len() < pipe {
            let id = ring_frame(c, oid, sent, batch, &mut m);
            c.send()?;
            inflight.push_back(id);
            sent += 1;
        }
        let id = inflight.pop_front().unwrap();
        let mut r = Rd {
            b: c.recv(id, OP_RING_APPEND)?,
            o: 0,
        };
        let first = r.u64()?;
        let last = r.u64()?;
        if last + 1 - first != batch as u64 || next_first.is_some_and(|n| n != first) {
            return Err(format!("RingAppend seqs {first}..{last} out of order"));
        }
        next_first = Some(last + 1);
        last_first = first;
    }
    let secs = t0.elapsed().as_secs_f64();

    let id = c.begin(OP_RING_FETCH);
    put_u64(&mut c.tx, oid);
    put_bytes(&mut c.tx, b"g");
    put_u64(&mut c.tx, last_first);
    put_u32(&mut c.tx, batch as u32);
    put_u32(&mut c.tx, 0);
    put_u32(&mut c.tx, 0);
    c.send()?;
    let mut r = Rd {
        b: c.recv(id, OP_RING_FETCH)?,
        o: 0,
    };
    r.u64()?;
    r.u64()?;
    if r.u32()? as usize != batch {
        return Err("RingFetch returned short batch".into());
    }
    let base = (frames as u64 - 1) * batch as u64;
    for j in 0..batch as u64 {
        if r.u64()? != last_first + j {
            return Err("RingFetch seq mismatch".into());
        }
        fill_msg(&mut m, base + j);
        if r.bytes()? != m.as_slice() {
            return Err("RingFetch payload mismatch".into());
        }
    }

    let msgs = (frames * batch) as f64;
    println!(
        "ring_append msgs={} batch={batch} pipe={pipe} secs={secs:.6} msgs_per_s={:.0} mib_per_s={:.2}",
        frames * batch,
        msgs / secs,
        msgs * msg as f64 / secs / (1024.0 * 1024.0)
    );
    Ok(())
}

fn queue(c: &mut Conn, tag: &str, rounds: usize, batch: usize, msg: usize) -> Res<()> {
    let oid = c.create(KIND_QUEUE, &format!("{tag}-queue"), OBJ_SINGLE_READER)?;
    let mut m = vec![0u8; msg];
    let t0 = Instant::now();
    for round in 0..rounds as u64 {
        let id = c.begin(OP_QUEUE_PUT);
        put_u64(&mut c.tx, oid);
        put_u64(&mut c.tx, 0); // max_wait_ms = 0
        put_u32(&mut c.tx, batch as u32);
        for j in 0..batch as u64 {
            fill_msg(&mut m, round * batch as u64 + j);
            put_bytes(&mut c.tx, &m);
        }
        c.send()?;
        let mut r = Rd {
            b: c.recv(id, OP_QUEUE_PUT)?,
            o: 0,
        };
        let first = r.u64()?;
        if r.u64()? + 1 - first != batch as u64 {
            return Err("QueuePut seq span != batch".into());
        }

        let id = c.begin(OP_QUEUE_GET);
        put_u64(&mut c.tx, oid);
        put_bytes(&mut c.tx, b"g");
        put_u32(&mut c.tx, batch as u32);
        put_u32(&mut c.tx, 0);
        put_u64(&mut c.tx, 0);
        put_u8(&mut c.tx, 1);
        c.send()?;
        let payload = c.recv(id, OP_QUEUE_GET)?;
        let mut r = Rd { b: payload, o: 0 };
        if r.u32()? as usize != batch {
            return Err("QueueGet returned short batch".into());
        }
        for j in 0..batch as u64 {
            r.u64()?;
            r.u64()?;
            r.u32()?;
            fill_msg(&mut m, round * batch as u64 + j);
            if r.bytes()? != m.as_slice() {
                return Err("QueueGet payload mismatch".into());
            }
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    let msgs = (rounds * batch) as f64;
    println!(
        "queue_put_get msgs={} batch={batch} secs={secs:.6} msgs_per_s={:.0} mib_per_s={:.2}",
        rounds * batch,
        msgs / secs,
        msgs * msg as f64 / secs / (1024.0 * 1024.0)
    );
    Ok(())
}

fn run(args: &[String]) -> Res<()> {
    if args.len() != 10 {
        return Err(format!("expected 10 args, got {}", args.len()));
    }
    let num = |i: usize| -> Res<usize> {
        args[i]
            .parse()
            .map_err(|_| format!("bad number {}", args[i]))
    };
    let (dict_iters, ring_frames, ring_batch, ring_pipe) = (num(3)?, num(4)?, num(5)?, num(6)?);
    let (queue_rounds, queue_batch, msg) = (num(7)?, num(8)?, num(9)?);
    if msg < 8 || ring_frames == 0 || ring_pipe == 0 || ring_batch == 0 {
        return Err("ring sizes must be nonzero and msg_bytes >= 8".into());
    }
    let t0 = Instant::now();
    let mut t1 = t0;
    for _ in 0..1000 {
        t1 = Instant::now();
    }
    println!("clock n=1000 ns_per_call={}", (t1 - t0).as_nanos() / 1000);

    let mut c = Conn::open(&args[0], &args[1])?;
    let tag = &args[2];
    if dict_iters > 0 {
        dict(&mut c, tag, dict_iters, msg)?;
    }
    ring(&mut c, tag, ring_frames, ring_batch, ring_pipe, msg)?;
    if queue_rounds > 0 {
        queue(&mut c, tag, queue_rounds, queue_batch, msg)?;
    }
    println!("DATA_GUEST_OK transport={}", args[0]);
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let args: Vec<String> = (1..argc as usize)
        .map(|i| {
            unsafe { CStr::from_ptr(*argv.add(i)) }
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    match run(&args) {
        Ok(()) => 0,
        Err(e) => {
            println!("DATA_GUEST_ERR {e}");
            1
        }
    }
}
