#![forbid(unsafe_code)]

//! Same-run benchmark comparing `WorkerRelayDataFile` (`RingPair` shared memory to
//! `WorkerDataDaemon`) vs `DataFile` (Unix socket to `rvisor-infra-data` `DataServer`).
//!
//! Run in release mode on Linux:
//! ```sh
//! cargo bench -p rvisor-warden-data --bench shm_vs_unix
//! ```

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("shm_vs_unix requires Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    bench::bench_shm_vs_unix_same_run();
}

#[cfg(target_os = "linux")]
mod bench {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_infra_data::{
        BinReader, BinWriter, CreateOrOpenReq, CreateOrOpenResp, DataServer, DataService,
        FLAG_RESPONSE, FLAG_STREAM_END, FRAME_HEADER_LEN, ListenEndpoint, ObjectKind, Opcode,
        QueueDelivery, RawFrameHeader, RingFetchItem, RingFetchResp,
    };
    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_core::init_host;
    use rvisor_kernel_core::kind::FsContext;
    use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, Vfs};
    use rvisor_kernel_platform::LinuxHost;
    use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
    use rvisor_kernel_task::TaskTables;
    use rvisor_protocol::JobId;
    use rvisor_warden_data::{DATA_FILE_DIR, DATA_FILE_PATH, DataFile, WorkerRelayDataFile};
    use rvisor_worker_data::{WorkerDataConfig, WorkerDataDaemon};

    const WAIT: Duration = Duration::from_secs(10);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-wdata-shm-bench-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ensure_host() {
        static HOST: std::sync::OnceLock<LinuxHost> = std::sync::OnceLock::new();
        let _ = init_host(HOST.get_or_init(LinuxHost::new));
    }

    struct RelaySandbox {
        _domain: Arc<QuiescenceDomain>,
        thread: RegisteredThread,
        vfs: Arc<Vfs>,
        _root: MemFs,
        ctx: Handle<FsContext>,
        fds: Arc<FdTable>,
        _file: Arc<WorkerRelayDataFile>,
    }

    impl RelaySandbox {
        fn new(relay_sock: &Path, job_id: JobId, namespace: Option<&str>) -> Self {
            ensure_host();
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
            let vfs = Vfs::with_tasks(tasks).expect("vfs");
            let root =
                MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
            vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
                .unwrap();
            let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
            let fds = FdTable::with_default_limit();
            let file = WorkerRelayDataFile::install(
                &vfs,
                &thread,
                ctx,
                DATA_FILE_DIR,
                relay_sock,
                job_id,
                namespace.map(str::to_owned),
            )
            .expect("install WorkerRelayDataFile");
            Self {
                _domain: domain,
                thread,
                vfs,
                _root: root,
                ctx,
                fds,
                _file: file,
            }
        }

        fn open(&self) -> u32 {
            self.vfs
                .open(
                    &self.thread,
                    self.ctx,
                    &self.fds,
                    DATA_FILE_PATH,
                    OpenFlags::RDWR | OpenFlags::NONBLOCK,
                    0,
                )
                .expect("open /run/rvisor/data")
        }

        fn write_all(&self, fd: u32, mut bytes: &[u8]) {
            let deadline = Instant::now() + WAIT;
            let mut spins = 0u32;
            while !bytes.is_empty() {
                match self.vfs.write(&self.thread, &self.fds, fd, bytes) {
                    Ok(n) => {
                        bytes = &bytes[n..];
                        spins = 0;
                    }
                    Err(Errno::EAGAIN) => {
                        assert!(Instant::now() < deadline, "write_all timed out");
                        spins += 1;
                        if spins < 64 {
                            std::hint::spin_loop();
                        } else {
                            thread::yield_now();
                        }
                    }
                    Err(e) => panic!("write_all failed: {e:?}"),
                }
            }
        }

        fn read_exact(&self, fd: u32, out: &mut [u8]) {
            let deadline = Instant::now() + WAIT;
            let mut off = 0;
            let mut spins = 0u32;
            while off < out.len() {
                match self.vfs.read(&self.thread, &self.fds, fd, &mut out[off..]) {
                    Ok(0) => panic!("unexpected EOF after {off}/{} bytes", out.len()),
                    Ok(n) => {
                        off += n;
                        spins = 0;
                    }
                    Err(Errno::EAGAIN) => {
                        assert!(Instant::now() < deadline, "read_exact timed out");
                        spins += 1;
                        if spins < 64 {
                            std::hint::spin_loop();
                        } else {
                            thread::yield_now();
                        }
                    }
                    Err(e) => panic!("read_exact failed: {e:?}"),
                }
            }
        }

        fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
            let mut raw = [0u8; FRAME_HEADER_LEN];
            self.read_exact(fd, &mut raw);
            let hdr = RawFrameHeader::decode(&raw);
            assert_eq!(hdr.magic, *b"RVDT", "bad response magic: {hdr:?}");
            assert_ne!(hdr.flags & FLAG_RESPONSE, 0, "missing FLAG_RESPONSE");
            assert_ne!(hdr.flags & FLAG_STREAM_END, 0, "missing FLAG_STREAM_END");
            let mut body = vec![0u8; hdr.payload_len as usize];
            if !body.is_empty() {
                self.read_exact(fd, &mut body);
            }
            (hdr, body)
        }
    }

    impl Drop for RelaySandbox {
        fn drop(&mut self) {
            self.vfs.close_all_fds(&self.thread, &self.fds);
            self.vfs.unpin_fs_context(&self.thread, self.ctx);
        }
    }

    struct UnixSandbox {
        _domain: Arc<QuiescenceDomain>,
        thread: RegisteredThread,
        vfs: Arc<Vfs>,
        _root: MemFs,
        ctx: Handle<FsContext>,
        fds: Arc<FdTable>,
        _file: Arc<DataFile>,
    }

    impl UnixSandbox {
        fn new(sock: &Path) -> Self {
            ensure_host();
            let domain = QuiescenceDomain::new();
            let thread = domain.register();
            let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
            let vfs = Vfs::with_tasks(tasks).expect("vfs");
            let root =
                MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
            vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
                .unwrap();
            let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
            let fds = FdTable::with_default_limit();
            let file = DataFile::install(&vfs, &thread, ctx, DATA_FILE_DIR, sock)
                .expect("install DataFile");
            Self {
                _domain: domain,
                thread,
                vfs,
                _root: root,
                ctx,
                fds,
                _file: file,
            }
        }

        fn open(&self) -> u32 {
            self.vfs
                .open(
                    &self.thread,
                    self.ctx,
                    &self.fds,
                    DATA_FILE_PATH,
                    OpenFlags::RDWR | OpenFlags::NONBLOCK,
                    0,
                )
                .expect("open /run/rvisor/data")
        }

        fn write_all(&self, fd: u32, mut bytes: &[u8]) {
            let deadline = Instant::now() + WAIT;
            let mut spins = 0u32;
            while !bytes.is_empty() {
                match self.vfs.write(&self.thread, &self.fds, fd, bytes) {
                    Ok(n) => {
                        bytes = &bytes[n..];
                        spins = 0;
                    }
                    Err(Errno::EAGAIN) => {
                        assert!(Instant::now() < deadline, "write_all timed out");
                        spins += 1;
                        if spins < 64 {
                            std::hint::spin_loop();
                        } else {
                            thread::yield_now();
                        }
                    }
                    Err(e) => panic!("write_all failed: {e:?}"),
                }
            }
        }

        fn read_exact(&self, fd: u32, out: &mut [u8]) {
            let deadline = Instant::now() + WAIT;
            let mut off = 0;
            let mut spins = 0u32;
            while off < out.len() {
                match self.vfs.read(&self.thread, &self.fds, fd, &mut out[off..]) {
                    Ok(0) => panic!("unexpected EOF after {off}/{} bytes", out.len()),
                    Ok(n) => {
                        off += n;
                        spins = 0;
                    }
                    Err(Errno::EAGAIN) => {
                        assert!(Instant::now() < deadline, "read_exact timed out");
                        spins += 1;
                        if spins < 64 {
                            std::hint::spin_loop();
                        } else {
                            thread::yield_now();
                        }
                    }
                    Err(e) => panic!("read_exact failed: {e:?}"),
                }
            }
        }

        fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
            let mut raw = [0u8; FRAME_HEADER_LEN];
            self.read_exact(fd, &mut raw);
            let hdr = RawFrameHeader::decode(&raw);
            let mut body = vec![0u8; hdr.payload_len as usize];
            if !body.is_empty() {
                self.read_exact(fd, &mut body);
            }
            (hdr, body)
        }
    }

    impl Drop for UnixSandbox {
        fn drop(&mut self) {
            self.vfs.close_all_fds(&self.thread, &self.fds);
            self.vfs.unpin_fs_context(&self.thread, self.ctx);
        }
    }

    fn encode_raw_frame(opcode: u16, flags: u16, stream_id: u64, payload: &[u8]) -> Vec<u8> {
        let hdr = RawFrameHeader {
            magic: *b"RVDT",
            version: 2,
            flags,
            opcode,
            status: 0,
            stream_id,
            payload_len: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        out.extend_from_slice(&hdr.encode());
        out.extend_from_slice(payload);
        out
    }

    fn encode_ping_payload(nonce: u64) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.write_u64(nonce);
        w.into_vec()
    }

    fn encode_create_payload(req: &CreateOrOpenReq) -> Vec<u8> {
        let mut w = BinWriter::new();
        req.encode(&mut w);
        w.into_vec()
    }

    fn decode_create_resp(body: &[u8]) -> CreateOrOpenResp {
        let mut r = BinReader::new(body);
        let resp = CreateOrOpenResp::decode(&mut r).unwrap();
        r.finish().unwrap();
        resp
    }

    fn encode_ring_append_payload(object_id: u64, items: &[&[u8]]) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_u32(items.len() as u32);
        for item in items {
            w.write_bytes(item);
        }
        w.into_vec()
    }

    fn encode_ring_fetch_payload(
        object_id: u64,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
    ) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_str(reader_id);
        w.write_u64(from_seq);
        w.write_u32(max_items);
        w.write_u32(max_bytes);
        w.write_u32(wait_ms);
        w.into_vec()
    }

    fn decode_ring_fetch_resp(body: &[u8]) -> RingFetchResp {
        let mut r = BinReader::new(body);
        let next_seq = r.read_u64().unwrap();
        let tail_seq = r.read_u64().unwrap();
        let count = r.read_checked_count(12).unwrap();
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64().unwrap();
            let payload = r.read_bytes_vec().unwrap();
            items.push(RingFetchItem { seq, payload });
        }
        r.finish().unwrap();
        RingFetchResp {
            next_seq,
            tail_seq,
            items,
        }
    }

    fn encode_queue_put_payload(object_id: u64, items: &[&[u8]]) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_u64(0);
        w.write_u32(items.len() as u32);
        for item in items {
            w.write_bytes(item);
        }
        w.into_vec()
    }

    fn encode_queue_get_payload(
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
    ) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_str(consumer_id);
        w.write_u32(max_items);
        w.write_u32(wait_ms);
        w.write_u64(visibility_timeout_ms);
        w.write_u8(u8::from(auto_ack));
        w.into_vec()
    }

    fn decode_queue_get_resp(body: &[u8]) -> Vec<QueueDelivery> {
        let mut r = BinReader::new(body);
        let count = r.read_checked_count(24).unwrap();
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let delivery_id = r.read_u64().unwrap();
            let seq = r.read_u64().unwrap();
            let attempts = r.read_u32().unwrap();
            let payload = r.read_bytes_vec().unwrap();
            out.push(QueueDelivery {
                delivery_id,
                seq,
                attempts,
                payload,
            });
        }
        r.finish().unwrap();
        out
    }

    fn encode_queue_ids_payload(object_id: u64, ids: &[u64]) -> Vec<u8> {
        let mut w = BinWriter::new();
        w.write_u64(object_id);
        w.write_u32(ids.len() as u32);
        for &id in ids {
            w.write_u64(id);
        }
        w.into_vec()
    }

    #[derive(Clone, Debug)]
    struct BenchSample {
        ping_p50_us: f64,
        ping_p99_us: f64,
        ping_mean_us: f64,
        ring_b64_mmsgs_s: f64,
        ring_b64_mib_s: f64,
        ring_b256_mmsgs_s: f64,
        ring_b256_mib_s: f64,
        queue_b64_mmsgs_s: f64,
        queue_b64_mib_s: f64,
    }

    trait BenchDriver {
        fn write_all(&self, fd: u32, bytes: &[u8]);
        fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>);
    }

    impl BenchDriver for RelaySandbox {
        fn write_all(&self, fd: u32, bytes: &[u8]) {
            RelaySandbox::write_all(self, fd, bytes);
        }
        fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
            RelaySandbox::read_frame(self, fd)
        }
    }

    impl BenchDriver for UnixSandbox {
        fn write_all(&self, fd: u32, bytes: &[u8]) {
            UnixSandbox::write_all(self, fd, bytes);
        }
        fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
            UnixSandbox::read_frame(self, fd)
        }
    }

    fn run_bench_workload<D: BenchDriver>(drv: &D, fd: u32, trial: usize) -> BenchSample {
        let mut sid = 1u64;
        let mut next_sid = || {
            let s = sid;
            sid += 1;
            s
        };

        // 1. Ping 1c (200 warmup + 2000 measured)
        let ping_body = encode_ping_payload(0x1234_5678);
        for _ in 0..200 {
            let wire = encode_raw_frame(Opcode::Ping as u16, 0, next_sid(), &ping_body);
            drv.write_all(fd, &wire);
            let (h, _) = drv.read_frame(fd);
            assert_eq!(h.status, 0);
        }
        let ping_iters = 2000usize;
        let mut lats_ns = Vec::with_capacity(ping_iters);
        let t_ping_all = Instant::now();
        for _ in 0..ping_iters {
            let wire = encode_raw_frame(Opcode::Ping as u16, 0, next_sid(), &ping_body);
            let t0 = Instant::now();
            drv.write_all(fd, &wire);
            let (h, _) = drv.read_frame(fd);
            let dt = t0.elapsed().as_nanos() as u64;
            assert_eq!(h.status, 0);
            lats_ns.push(dt);
        }
        let ping_total_us = t_ping_all.elapsed().as_secs_f64() * 1e6;
        lats_ns.sort_unstable();
        let ping_p50_us = lats_ns[ping_iters / 2] as f64 / 1000.0;
        let ping_p99_us = lats_ns[(ping_iters * 99) / 100] as f64 / 1000.0;
        let ping_mean_us = ping_total_us / ping_iters as f64;

        // 2. RingAppend + RingFetch 64 B, B=64 and B=256
        let msg64 = [0xABu8; 64];
        let run_ring = |batch_size: usize,
                        rounds: usize,
                        tag: &str,
                        sid_fn: &mut dyn FnMut() -> u64| {
            let mut req =
                CreateOrOpenReq::named(ObjectKind::Ring, "bench", format!("ring-{tag}-{trial}"));
            req.capacity = 65_536;
            let wire = encode_raw_frame(
                Opcode::CreateOrOpenObject as u16,
                0,
                sid_fn(),
                &encode_create_payload(&req),
            );
            drv.write_all(fd, &wire);
            let (h, b) = drv.read_frame(fd);
            assert_eq!(h.status, 0);
            let ring_id = decode_create_resp(&b).object_id;

            let items: Vec<&[u8]> = vec![&msg64[..]; batch_size];
            let app_payload = encode_ring_append_payload(ring_id, &items);
            let fetch_payload =
                encode_ring_fetch_payload(ring_id, "r0", u64::MAX, batch_size as u32, 0, 0);

            // Warmup
            for _ in 0..10 {
                let w1 = encode_raw_frame(Opcode::RingAppend as u16, 0, sid_fn(), &app_payload);
                drv.write_all(fd, &w1);
                let (h1, _) = drv.read_frame(fd);
                assert_eq!(h1.status, 0);
                let w2 = encode_raw_frame(Opcode::RingFetch as u16, 0, sid_fn(), &fetch_payload);
                drv.write_all(fd, &w2);
                let (h2, _) = drv.read_frame(fd);
                assert_eq!(h2.status, 0);
            }

            let t0 = Instant::now();
            for _ in 0..rounds {
                let w1 = encode_raw_frame(Opcode::RingAppend as u16, 0, sid_fn(), &app_payload);
                drv.write_all(fd, &w1);
                let (h1, _) = drv.read_frame(fd);
                assert_eq!(h1.status, 0);
                let w2 = encode_raw_frame(Opcode::RingFetch as u16, 0, sid_fn(), &fetch_payload);
                drv.write_all(fd, &w2);
                let (h2, b2) = drv.read_frame(fd);
                assert_eq!(h2.status, 0);
                let resp = decode_ring_fetch_resp(&b2);
                assert_eq!(resp.items.len(), batch_size);
            }
            let secs = t0.elapsed().as_secs_f64();
            let total_msgs = (rounds * batch_size) as f64;
            let mmsgs_s = (total_msgs / secs) / 1e6;
            let mib_s = (total_msgs * 64.0 / secs) / (1024.0 * 1024.0);
            (mmsgs_s, mib_s)
        };

        let (ring_b64_mmsgs_s, ring_b64_mib_s) = run_ring(64, 500, "b64", &mut next_sid);
        let (ring_b256_mmsgs_s, ring_b256_mib_s) = run_ring(256, 250, "b256", &mut next_sid);

        // 3. QueuePut + QueueGet + QueueAck 64 B, B=64
        let mut q_req =
            CreateOrOpenReq::named(ObjectKind::Queue, "bench", format!("queue-b64-{trial}"));
        q_req.capacity = 65_536;
        let wire = encode_raw_frame(
            Opcode::CreateOrOpenObject as u16,
            0,
            next_sid(),
            &encode_create_payload(&q_req),
        );
        drv.write_all(fd, &wire);
        let (h, b) = drv.read_frame(fd);
        assert_eq!(h.status, 0);
        let queue_id = decode_create_resp(&b).object_id;

        let q_batch = 64usize;
        let q_rounds = 400usize;
        let q_items: Vec<&[u8]> = vec![&msg64[..]; q_batch];
        let put_payload = encode_queue_put_payload(queue_id, &q_items);
        let get_payload =
            encode_queue_get_payload(queue_id, "c0", q_batch as u32, 0, 30_000, false);

        // Warmup
        for _ in 0..10 {
            let w1 = encode_raw_frame(Opcode::QueuePut as u16, 0, next_sid(), &put_payload);
            drv.write_all(fd, &w1);
            assert_eq!(drv.read_frame(fd).0.status, 0);
            let w2 = encode_raw_frame(Opcode::QueueGet as u16, 0, next_sid(), &get_payload);
            drv.write_all(fd, &w2);
            let (h2, b2) = drv.read_frame(fd);
            assert_eq!(h2.status, 0);
            let ids: Vec<u64> = decode_queue_get_resp(&b2)
                .into_iter()
                .map(|d| d.delivery_id)
                .collect();
            let ack_payload = encode_queue_ids_payload(queue_id, &ids);
            let w3 = encode_raw_frame(Opcode::QueueAck as u16, 0, next_sid(), &ack_payload);
            drv.write_all(fd, &w3);
            assert_eq!(drv.read_frame(fd).0.status, 0);
        }

        let t0 = Instant::now();
        for _ in 0..q_rounds {
            let w1 = encode_raw_frame(Opcode::QueuePut as u16, 0, next_sid(), &put_payload);
            drv.write_all(fd, &w1);
            assert_eq!(drv.read_frame(fd).0.status, 0);
            let w2 = encode_raw_frame(Opcode::QueueGet as u16, 0, next_sid(), &get_payload);
            drv.write_all(fd, &w2);
            let (h2, b2) = drv.read_frame(fd);
            assert_eq!(h2.status, 0);
            let dels = decode_queue_get_resp(&b2);
            assert_eq!(dels.len(), q_batch);
            let ids: Vec<u64> = dels.into_iter().map(|d| d.delivery_id).collect();
            let ack_payload = encode_queue_ids_payload(queue_id, &ids);
            let w3 = encode_raw_frame(Opcode::QueueAck as u16, 0, next_sid(), &ack_payload);
            drv.write_all(fd, &w3);
            assert_eq!(drv.read_frame(fd).0.status, 0);
        }
        let q_secs = t0.elapsed().as_secs_f64();
        let q_msgs = (q_rounds * q_batch) as f64;
        let queue_b64_mmsgs_s = (q_msgs / q_secs) / 1e6;
        let queue_b64_mib_s = (q_msgs * 64.0 / q_secs) / (1024.0 * 1024.0);

        BenchSample {
            ping_p50_us,
            ping_p99_us,
            ping_mean_us,
            ring_b64_mmsgs_s,
            ring_b64_mib_s,
            ring_b256_mmsgs_s,
            ring_b256_mib_s,
            queue_b64_mmsgs_s,
            queue_b64_mib_s,
        }
    }

    fn summarize(vals: &[f64]) -> (f64, f64, f64) {
        let mut s = vals.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        (s[s.len() / 2], s[0], s[s.len() - 1])
    }

    pub(crate) fn bench_shm_vs_unix_same_run() {
        let dir = TempDir::new("bench");
        let shm_sock = dir.0.join("worker-data.sock");
        let unix_sock = dir.0.join("infra-data.sock");

        let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
        let _daemon_handle = daemon.start_unix(&shm_sock).expect("start worker daemon");

        let svc = Arc::new(DataService::in_memory());
        let _infra_server = DataServer::bind(ListenEndpoint::Unix(unix_sock.clone()), svc)
            .expect("start infra-data server")
            .spawn();

        let shm_sbx = RelaySandbox::new(&shm_sock, JobId::new(0, 1), Some("bench"));
        let unix_sbx = UnixSandbox::new(&unix_sock);
        let shm_fd = shm_sbx.open();
        let unix_fd = unix_sbx.open();

        let trials = 3usize;
        let mut shm_samples = Vec::with_capacity(trials);
        let mut unix_samples = Vec::with_capacity(trials);

        for t in 0..trials {
            if t % 2 == 0 {
                let s_shm = run_bench_workload(&shm_sbx, shm_fd, t);
                let s_unix = run_bench_workload(&unix_sbx, unix_fd, t);
                println!("trial {t} (shm first)  shm={s_shm:?}");
                println!("trial {t} (shm first)  unix={s_unix:?}");
                shm_samples.push(s_shm);
                unix_samples.push(s_unix);
            } else {
                let s_unix = run_bench_workload(&unix_sbx, unix_fd, t);
                let s_shm = run_bench_workload(&shm_sbx, shm_fd, t);
                println!("trial {t} (unix first) unix={s_unix:?}");
                println!("trial {t} (unix first) shm={s_shm:?}");
                shm_samples.push(s_shm);
                unix_samples.push(s_unix);
            }
        }

        let print_row = |name: &str, f: fn(&BenchSample) -> f64, unit: &str| {
            let (sm, slo, shi) = summarize(&shm_samples.iter().map(f).collect::<Vec<_>>());
            let (um, ulo, uhi) = summarize(&unix_samples.iter().map(f).collect::<Vec<_>>());
            println!(
                "| {name:<34} | {sm:7.2} [{slo:.2}-{shi:.2}] {unit:<8} | {um:7.2} [{ulo:.2}-{uhi:.2}] {unit:<8} |"
            );
        };

        println!("\n=== Same-Run Summary (3 trials, median [min-max]) ===");
        println!(
            "| {:<34} | {:<29} | {:<29} |",
            "Workload", "WorkerRelayDataFile (RingPair)", "DataFile (Unix -> infra-data)"
        );
        println!("|{}|{}|{}|", "-".repeat(36), "-".repeat(31), "-".repeat(31));
        print_row("Ping 1c p50", |s| s.ping_p50_us, "us");
        print_row("Ping 1c p99", |s| s.ping_p99_us, "us");
        print_row("Ping 1c mean", |s| s.ping_mean_us, "us");
        print_row(
            "RingAppend+Fetch 64B B=64",
            |s| s.ring_b64_mmsgs_s,
            "M msgs/s",
        );
        print_row(
            "RingAppend+Fetch 64B B=64 (BW)",
            |s| s.ring_b64_mib_s,
            "MiB/s",
        );
        print_row(
            "RingAppend+Fetch 64B B=256",
            |s| s.ring_b256_mmsgs_s,
            "M msgs/s",
        );
        print_row(
            "RingAppend+Fetch 64B B=256 (BW)",
            |s| s.ring_b256_mib_s,
            "MiB/s",
        );
        print_row(
            "QueuePut+Get+Ack 64B B=64",
            |s| s.queue_b64_mmsgs_s,
            "M msgs/s",
        );
        print_row(
            "QueuePut+Get+Ack 64B B=64 (BW)",
            |s| s.queue_b64_mib_s,
            "MiB/s",
        );
    }
}
