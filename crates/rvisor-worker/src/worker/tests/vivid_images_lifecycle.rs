use super::*;
use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_warden_control::RuntimeControlMessage;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const WAIT: Duration = Duration::from_secs(5);

pub(super) struct Worker {
    pub(super) shared: Arc<WorkerShared>,
    pub(super) store: LocalDirStore,
    pub(super) writer: Arc<FrameWriter>,
    replies: TcpStream,
    supervisors: Vec<JoinHandle<()>>,
}

/// The probe words of a monitor that runs image jobs.
pub(super) const IMAGES: &str = "overlay=1 agent=1";

pub(super) fn config(tmp: &TestTempDir) -> VividConfig {
    let initrd = tmp.0.join("initrd.cpio");
    fs::write(&initrd, b"test cpio").unwrap();
    VividConfig {
        monitor_bin: tmp.0.join("monitor"),
        monitor_args: vec!["--kernel=test".into()],
        initrd: Some(initrd),
        cache_dir: Some(tmp.0.join("cache")),
        upper_mib: 4,
    }
}

impl Worker {
    /// `probe` is what the monitor's probe line says after `kvm=1 userfaultfd=1`.
    pub(super) fn new(tmp: &TestTempDir, config: VividConfig, probe: &str) -> Self {
        let peer = tmp.0.join("peer");
        if !peer.exists() {
            std::os::unix::fs::symlink(env::current_exe().unwrap(), peer).unwrap();
        }
        let script = r#"if [ "$1" = --probe ]; then echo 'kvm=1 userfaultfd=1 PROBE'; exit; fi
touch "$2.started"
printf '%s\n' "$@" > "$2/argv"
export RVISOR_TEST_VIVID_SOCKET="$4" RVISOR_TEST_VIVID_DIR="$2"
exec "${0%/*}/peer" --exact worker::tests::vivid_images_lifecycle::vivid_image_monitor_peer"#;
        crate::vivid::write_script(&config.monitor_bin, &script.replace("PROBE", probe));
        for tool in ["mke2fs", "debugfs"] {
            crate::vivid::write_script(&tmp.0.join(tool), "exit 0");
        }
        let mut host = crate::probe::probe_host(&crate::probe::ProbeOptions {
            reclaimable: false,
            reclaim_notice_ms: 0,
            warden_bin: tmp.0.join("absent"),
        });
        host.has_kvm = true;
        let monitor =
            crate::vivid::advertise(Some(config), &mut host, std::slice::from_ref(&tmp.0)).unwrap();
        let (shared, writer, replies) = vivid_test_worker(tmp, Some(monitor), Vec::new());
        let store = LocalDirStore::open(&shared.blob_dir).unwrap();
        Self {
            shared,
            store,
            writer,
            replies,
            supervisors: Vec::new(),
        }
    }

    pub(super) fn image(&self, data: &[u8]) -> (BlobId, SpawnSource) {
        let image = rvisor_image::ingest_single_binary(
            &self.store,
            "/bin/app",
            data,
            Default::default(),
            &Default::default(),
        )
        .unwrap()
        .image_id;
        let spec = self
            .store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec![],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap()
            .0;
        (image, SpawnSource::ColdBoot { spec })
    }

    pub(super) fn reply(&mut self) -> WorkerMessage {
        read_worker_frame(&mut self.replies).unwrap().unwrap().1
    }

    pub(super) fn start(&mut self, item: SpawnItem) -> PathBuf {
        self.try_start(item).expect("admitted")
    }

    /// The job's directory, or `None` for an item the worker refused.
    pub(super) fn try_start(&mut self, item: SpawnItem) -> Option<PathBuf> {
        let job_id = item.job_id;
        let (_, journal) = self.shared.sandbox_paths(job_id, item.attempt, item.epoch);
        let thread = process_single_spawn_item(
            &self.shared,
            &self.writer,
            1,
            LeaderTerm(1),
            LeaseTerm(1),
            item,
        )
        .unwrap();
        assert!(
            matches!(self.reply(), WorkerMessage::SpawnAdmitReply(r) if r.job_id == job_id && (r.decision == AdmitDecision::Admitted) == thread.is_some())
        );
        self.supervisors.push(thread?);
        Some(bare::job_dir(&journal))
    }

    pub(super) fn ready(&mut self, items: &[SpawnItem]) {
        let mut pending: HashSet<_> = items.iter().map(|i| i.job_id).collect();
        while !pending.is_empty() {
            let reply = self.reply();
            assert!(
                matches!(&reply, WorkerMessage::SpawnReadyEvent(e) if matches!(e.outcome, ReadyOutcome::Ready { .. }) && pending.remove(&e.job_id)),
                "{reply:?}"
            );
        }
    }

    pub(super) fn failed(&mut self, dir: &Path, why: &str) -> String {
        let reply = self.reply();
        let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            outcome: ReadyOutcome::Failed { message, .. },
            ..
        }) = reply
        else {
            panic!("{reply:?}")
        };
        assert!(message.contains(why), "{message}");
        assert!(!dir.with_extension("d.started").exists(), "monitor started");
        assert!(!dir.exists(), "failed job directory survived");
        message
    }

    pub(super) fn terminate(&mut self, item: SpawnItem) {
        handle_terminate_request(
            &self.shared,
            &self.writer,
            1,
            TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: item.job_id,
                epoch: item.epoch,
                grace_ms: 0,
            },
            false,
        )
        .unwrap();
        assert!(
            matches!(self.reply(), WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
        );
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        for entry in self.shared.state.lock().unwrap().sandboxes.values() {
            entry.control.mark_force_fence_killed();
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        for handle in self.supervisors.drain(..) {
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else if !thread::panicking() {
                panic!("supervisor did not stop")
            }
        }
    }
}

pub(super) fn item(seq: u64, source: SpawnSource) -> SpawnItem {
    vivid_item(JobId::new(3, seq), source)
}

pub(super) fn cached(tmp: &TestTempDir, image: BlobId) -> PathBuf {
    tmp.0.join("cache").join(format!(
        "{}.erofs",
        hex_encode(&rvisor_image::root_lower_key(&image))
    ))
}

pub(super) fn assert_args(
    worker: &Worker,
    item: SpawnItem,
    dir: &Path,
    cpio: Option<&Path>,
    operator_args: &[&str],
) {
    let (socket, journal) = worker
        .shared
        .sandbox_paths(item.job_id, item.attempt, item.epoch);
    let mut want: Vec<PathBuf> = vec![
        "--job-dir".into(),
        dir.into(),
        "--control-socket".into(),
        socket,
        "--exit-journal".into(),
        journal,
    ];
    if !operator_args
        .iter()
        .any(|arg| *arg == "--blob-dir" || arg.starts_with("--blob-dir="))
    {
        want.extend(["--blob-dir".into(), worker.shared.blob_dir.clone()]);
    }
    if let Some(cpio) = cpio {
        want.extend([
            "--initrd".into(),
            cpio.into(),
            "--lower-disk".into(),
            dir.join("lower.erofs"),
            "--upper-disk".into(),
            dir.join("upper.ext4"),
            "--agent".into(),
        ]);
    }
    want.extend(operator_args.iter().map(PathBuf::from));
    assert_eq!(
        fs::read_to_string(dir.join("argv"))
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
        want
    );
}

pub(super) fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "wait expired");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn vivid_image_monitor_peer() {
    use std::os::unix::net::UnixListener;
    let Some(sock) = env::var_os("RVISOR_TEST_VIVID_SOCKET") else {
        return;
    };
    let dir = PathBuf::from(env::var_os("RVISOR_TEST_VIVID_DIR").unwrap());
    let lower = dir.join("lower.erofs");
    if lower.exists() {
        // Whether mode 0444 refuses this process a write is the host's to say: a file
        // of this process's own with that mode tells.
        let own = dir.join("mode-probe");
        let write = |path: &Path| fs::OpenOptions::new().write(true).open(path);
        fs::write(&own, b"").unwrap();
        fs::set_permissions(&own, fs::Permissions::from_mode(0o444)).unwrap();
        if write(&own).is_err() {
            assert_eq!(
                write(&lower).unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
        }
        fs::remove_file(own).unwrap();
    }
    let listener = UnixListener::bind(sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + WAIT;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2))
            }
            Err(e) => panic!("accept: {e}"),
        }
    };
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    let start = crate::wire::WardenFrameReader::new()
        .read_next(&mut stream)
        .unwrap();
    assert!(matches!(
        start,
        crate::wire::FrameRead::Frame(_, RuntimeControlMessage::StartColdBoot(_))
    ));
    crate::wire::write_warden_frame(&mut stream, &RuntimeControlMessage::Ready, 1).unwrap();
    let exit = dir.join("exit");
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        if exit.exists() {
            stream.write_all(&fs::read(exit).unwrap()).unwrap();
            return;
        }
        // An exec comes on a connection of its own; answer it as a monitor with an
        // agent would, with the command line for output.
        if let Ok((mut conn, _)) = listener.accept() {
            use crate::wire::{FrameRead, write_warden_frame_with_version as write};
            use rvisor_protocol::{PROTOCOL_VERSION, RuntimeExecResult};
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(WAIT)).unwrap();
            let mut reader = crate::wire::WardenFrameReader::new();
            let hello = reader.read_next(&mut conn).unwrap();
            assert!(matches!(
                hello,
                FrameRead::Frame(_, RuntimeControlMessage::Hello { .. })
            ));
            let ack = RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            };
            write(&mut conn, PROTOCOL_VERSION, &ack, 1).unwrap();
            let FrameRead::Frame(_, RuntimeControlMessage::Exec(exec)) =
                reader.read_next(&mut conn).unwrap()
            else {
                panic!("not an exec")
            };
            let result = RuntimeControlMessage::ExecResult(RuntimeExecResult::Exited {
                exit_code: 7,
                stdout: exec.argv.join(" ").into_bytes(),
                stderr: Vec::new(),
            });
            write(&mut conn, PROTOCOL_VERSION, &result, 2).unwrap();
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn vivid_image_jobs_share_only_the_lower_through_exit_and_terminate() {
    let tmp = TestTempDir::new("vi-share");
    let mut cfg = config(&tmp);
    let operator = [
        "--kernel=test",
        "--initrd=operator.cpio",
        "--lower-disk=operator",
    ];
    cfg.monitor_args = operator.map(String::from).to_vec();
    let mut w = Worker::new(&tmp, cfg.clone(), IMAGES);
    let (image, source) = w.image(b"first");
    let cache = cached(&tmp, image);
    let a = item(1, source);
    let ad = w.start(a.clone());
    w.ready(std::slice::from_ref(&a));
    let before = cache.metadata().unwrap();
    w.store.delete(&image, None).unwrap();
    let b = item(2, source);
    let bd = w.start(b.clone());
    w.ready(std::slice::from_ref(&b));
    for (job, dir) in [(a.clone(), &ad), (b.clone(), &bd)] {
        assert_args(&w, job, dir, cfg.initrd.as_deref(), &operator);
        let lower = dir.join("lower.erofs").metadata().unwrap();
        assert_eq!(lower.ino(), before.ino());
        assert_eq!(lower.permissions().mode() & 0o777, 0o444);
        assert_eq!(dir.join("upper.ext4").metadata().unwrap().len(), 4 << 20);
    }
    assert_eq!(
        before.modified().unwrap(),
        cache.metadata().unwrap().modified().unwrap()
    );
    assert_ne!(
        ad.join("upper.ext4").metadata().unwrap().ino(),
        bd.join("upper.ext4").metadata().unwrap().ino()
    );
    let rec = ExitRecord {
        record_version: rvisor_protocol::RECORD_VERSION,
        job_id: a.job_id,
        worker_id: 1,
        attempt: a.attempt,
        epoch: a.epoch,
        reason: ExitReason::Exited,
        exit_code: 42,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    fs::write(
        ad.join("exit.tmp"),
        RuntimeControlMessage::Exited(rec).encode_frame(2).unwrap(),
    )
    .unwrap();
    fs::rename(ad.join("exit.tmp"), ad.join("exit")).unwrap();
    wait_for(|| !ad.exists());
    assert!(bd.join("upper.ext4").is_file());
    w.terminate(b);
    wait_for(|| !bd.exists());
    assert_eq!(cache.metadata().unwrap().ino(), before.ino());
    assert_eq!(cache.metadata().unwrap().nlink(), 1);
}
