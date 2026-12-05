use super::vivid_images_lifecycle::{IMAGES, Worker, assert_args, cached, config, item, wait_for};
use super::*;
use rvisor_blob::{BlobStore, hex_encode};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn hold_build(tmp: &TestTempDir, image: BlobId) -> File {
    let path = cached(tmp, image).with_extension("lock");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lock = File::create_new(path).unwrap();
    lock.try_lock().unwrap();
    lock
}

#[test]
fn vivid_image_builds_once_while_a_different_image_can_start() {
    let tmp = TestTempDir::new("vi-build");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let (image, source) = w.image(b"one");
    let (other, different) = w.image(b"two");
    let (a, b, c) = (item(1, source), item(2, source), item(3, different));
    let lock = hold_build(&tmp, image);
    let ad = w.start(a.clone());
    let bd = w.start(b.clone());
    let cd = w.start(c.clone());
    w.ready(std::slice::from_ref(&c));
    assert!(!cached(&tmp, image).exists());
    drop(lock);
    w.ready(&[a.clone(), b.clone()]);
    let inode = cached(&tmp, image).metadata().unwrap().ino();
    for dir in [ad, bd] {
        assert_eq!(dir.join("lower.erofs").metadata().unwrap().ino(), inode);
    }
    assert_eq!(
        cd.join("lower.erofs").metadata().unwrap().ino(),
        cached(&tmp, other).metadata().unwrap().ino()
    );
    assert_ne!(inode, cached(&tmp, other).metadata().unwrap().ino());
}

#[test]
fn vivid_job_directory_name_in_use_fails_the_start_and_is_left() {
    for link in [true, false] {
        let tmp = TestTempDir::new("vi-occupied");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (_, source) = w.image(b"app");
        let job = item(1, source);
        let (_, journal) = w.shared.sandbox_paths(job.job_id, job.attempt, job.epoch);
        let dir = bare::job_dir(&journal);
        let held = if link {
            tmp.0.join("elsewhere")
        } else {
            dir.clone()
        };
        fs::create_dir(&held).unwrap();
        fs::write(held.join("upper.ext4"), b"kept").unwrap();
        if link {
            std::os::unix::fs::symlink(&held, &dir).unwrap();
        }
        w.start(job.clone());
        let reply = w.reply();
        let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            outcome: ReadyOutcome::Failed { message, .. },
            ..
        }) = reply
        else {
            panic!("{reply:?}")
        };
        assert!(
            message.contains("job directory <redacted>: File exists"),
            "{message}"
        );
        assert!(
            !message.contains(&dir.display().to_string()),
            "host job directory leaked into SpawnReadyEvent: {message}"
        );
        assert_eq!(dir.symlink_metadata().unwrap().is_symlink(), link);
        assert_eq!(fs::read(held.join("upper.ext4")).unwrap(), b"kept");
        assert!(!held.join("lower.erofs").exists());
    }
}

#[test]
fn vivid_self_fence_before_the_launch_leaves_a_taken_name() {
    let tmp = TestTempDir::new("vi-fenced");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let admission = admit_fresh_item(
        &w.shared,
        &mut w.shared.state.lock().unwrap(),
        &w.writer,
        1,
        LeaderTerm(1),
        now_unix_ms(),
        Ok(()),
        item(1, VIVID_COLD_BOOT),
    )
    .unwrap();
    let ItemAdmission::Launch(spec) = admission else {
        panic!("not admitted")
    };
    let dir = bare::job_dir(&spec.exit_journal_path);
    fs::create_dir(&dir).unwrap();
    spec.control.mark_force_fence_killed();
    spawn_fresh_supervisor(Arc::clone(&w.shared), *spec)
        .unwrap()
        .join()
        .unwrap();
    let reply = w.reply();
    assert!(
        matches!(&reply, WorkerMessage::SpawnReadyEvent(e) if matches!(&e.outcome, ReadyOutcome::Failed { message, .. } if message.contains("self-fenced"))),
        "{reply:?}"
    );
    assert!(dir.is_dir());
}

#[test]
fn vivid_job_answers_an_exec_through_its_monitor() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult, WorkerExecRequest};
    let tmp = TestTempDir::new("vi-exec");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let (_, source) = w.image(b"app");
    let job = item(1, source);
    w.start(job.clone());
    w.ready(std::slice::from_ref(&job));
    let request = |id: u8| WorkerExecRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: job.job_id,
        epoch: job.epoch,
        request_id: [id; 16],
        issued_unix_ms: now_unix_ms(),
        exec: RuntimeExec {
            argv: vec!["/bin/echo".into(), "hi".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 1000,
        },
        auth: [0; 32],
    };
    assert_eq!(
        exec::run(&w.shared, request(1), true),
        RuntimeExecResult::Exited {
            exit_code: 7,
            stdout: b"/bin/echo hi".to_vec(),
            stderr: Vec::new(),
        }
    );
    // A self-supervised job has nothing to exec in.
    let mut state = w.shared.state.lock().unwrap();
    state.sandboxes.get_mut(&job.job_id).unwrap().record.runtime = JobRuntime::Bare;
    drop(state);
    assert!(matches!(
        exec::run(&w.shared, request(2), true),
        RuntimeExecResult::Failed { code: -95, .. }
    ));
    w.shared
        .state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(&job.job_id)
        .unwrap()
        .record
        .runtime = JobRuntime::Vivid;
}

#[test]
fn vivid_image_build_counts_against_start_deadline() {
    let tmp = TestTempDir::new("vi-deadline");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let (image, source) = w.image(b"slow");
    let lock = hold_build(&tmp, image);
    // An item this thread is kept from handing over for its 500 ms is refused as
    // expired: the next one is tried.
    let (job, dir) = (1..=20)
        .find_map(|seq| {
            let mut job = item(seq, source);
            job.deadline_unix_ms = now_unix_ms() + 500;
            w.try_start(job.clone()).map(|dir| (job, dir))
        })
        .expect("an item admitted before its deadline");
    // The supervisor has made the directory, so the build is what it does next.
    wait_for(|| dir.exists());
    wait_for(|| now_unix_ms() > job.deadline_unix_ms + 20);
    assert!(!cached(&tmp, image).exists());
    drop(lock);
    w.failed(&dir, "create deadline");
    assert!(cached(&tmp, image).is_file());
}

#[test]
fn vivid_image_requires_all_four_prerequisites_only_for_an_image() {
    for why in [
        "--vivid-cache-dir",
        "--vivid-initrd",
        "overlay=1",
        "agent=1",
    ] {
        let tmp = TestTempDir::new("vi-cap");
        let mut cfg = config(&tmp);
        let mut probe = IMAGES;
        match why {
            "--vivid-cache-dir" => cfg.cache_dir = None,
            "--vivid-initrd" => cfg.initrd = None,
            "overlay=1" => probe = "other_overlay=1 overlay=0 agent=1",
            _ => probe = "overlay=1 agent=0",
        }
        let mut w = Worker::new(&tmp, cfg, probe);
        let (image, source) = w.image(b"app");
        let dir = w.start(item(1, source));
        w.failed(&dir, why);
        assert!(!cached(&tmp, image).exists());
        let plain = item(2, VIVID_COLD_BOOT);
        let dir = w.start(plain.clone());
        w.ready(std::slice::from_ref(&plain));
        assert_args(&w, plain, &dir, None, &["--kernel=test"]);
        assert!(!dir.join("upper.ext4").exists());
        assert!(!dir.join("lower.erofs").exists());
    }
}

#[test]
fn vivid_image_missing_content_fails_before_monitor_start() {
    let tmp = TestTempDir::new("vi-missing");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let bytes = vec![42; 65536];
    let (image, source) = w.image(&bytes);
    let data = w.store.list(Some(BlobClass::Data)).unwrap()[0].0;
    assert!(w.store.delete(&data, None).unwrap());
    let dir = w.start(item(1, source));
    w.failed(&dir, &rvisor_blob::format_key(&data).unwrap());
    assert!(!cached(&tmp, image).exists());
}

#[test]
fn vivid_zero_spec_launch_forwards_operator_words() {
    use crate::cli::{CliAction, parse_args};
    for words in [
        &["--cmdline", "--lower-disk"][..],
        &[
            "--initrd",
            "operator.cpio",
            "--lower-disk",
            "lower",
            "--upper-disk",
            "upper",
        ],
        &["--initrd=operator.cpio"],
    ] {
        for worker_initrd in [false, true] {
            let tmp = TestTempDir::new("vi-argv");
            let cfg = config(&tmp);
            let mut argv = vec![
                "--control-plane=127.0.0.1:0".into(),
                "--listen=127.0.0.1:0".into(),
                "--blob-dir=blobs".into(),
                "--journal-dir=journal".into(),
                format!("--vivid-monitor-bin={}", cfg.monitor_bin.display()),
            ];
            if worker_initrd {
                argv.push(format!("--vivid-initrd={}", cfg.initrd.unwrap().display()));
            }
            argv.extend(
                words
                    .iter()
                    .map(|word| format!("--vivid-monitor-arg={word}")),
            );
            let CliAction::RunWorker(cfg) = parse_args("rvisor-worker", &argv).unwrap() else {
                panic!("expected worker");
            };
            let mut w = Worker::new(&tmp, cfg.vivid.unwrap(), IMAGES);
            let job = item(1, VIVID_COLD_BOOT);
            let dir = w.start(job.clone());
            w.ready(std::slice::from_ref(&job));
            assert_args(&w, job, &dir, None, words);
        }
    }
}

#[test]
fn vivid_image_missing_spec_fails_before_monitor_start() {
    let tmp = TestTempDir::new("vi-no-spec");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let (_, source) = w.image(b"app");
    let SpawnSource::ColdBoot { spec } = source else {
        unreachable!()
    };
    assert!(w.store.delete(&spec, None).unwrap());
    let dir = w.start(item(1, source));
    let msg = w.failed(&dir, &hex_encode(&spec.digest));
    assert!(
        msg.contains("cold-boot spec") && msg.contains("blob not found"),
        "{msg}"
    );
}

#[test]
fn vivid_image_wrong_spec_kind_fails_before_monitor_start() {
    let tmp = TestTempDir::new("vi-spec-kind");
    let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
    let (image, _) = w.image(b"app");
    let dir = w.start(item(1, SpawnSource::ColdBoot { spec: image }));
    let msg = w.failed(&dir, &hex_encode(&image.digest));
    assert!(msg.contains("expected IndexKind::Spec"), "{msg}");
}

#[test]
fn vivid_image_unusable_cache_fails_at_job_start() {
    let tmp = TestTempDir::new("vi-cache");
    let cfg = config(&tmp);
    let cache = cfg.cache_dir.clone().unwrap();
    let mut w = Worker::new(&tmp, cfg, IMAGES);
    assert!(!cache.exists());
    fs::write(&cache, b"occupied").unwrap();
    let (image, source) = w.image(b"app");
    let dir = w.start(item(1, source));
    let msg = w.failed(&dir, "Not a directory");
    assert!(
        !msg.contains(cache.to_str().unwrap()) && msg.contains(&hex_encode(&image.digest)),
        "{msg}"
    );
    fs::remove_file(cache).unwrap();
    let next = item(2, source);
    w.start(next.clone());
    w.ready(std::slice::from_ref(&next));
}

#[test]
fn vivid_image_restart_reuses_lower_and_restores_read_only_mode() {
    let tmp = TestTempDir::new("vi-hit");
    let cfg = config(&tmp);
    let mut w = Worker::new(&tmp, cfg.clone(), IMAGES);
    let (image, source) = w.image(b"app");
    let first = item(1, source);
    w.start(first.clone());
    w.ready(std::slice::from_ref(&first));
    let cache = cached(&tmp, image);
    let before = File::open(&cache).unwrap();
    assert!(w.store.delete(&image, None).unwrap());
    drop(w);
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o644)).unwrap();
    let mut w = Worker::new(&tmp, cfg, IMAGES);
    let job = item(2, source);
    let dir = w.start(job.clone());
    w.ready(std::slice::from_ref(&job));
    for path in [cache, dir.join("lower.erofs")] {
        let meta = path.symlink_metadata().unwrap();
        assert_eq!(meta.ino(), before.metadata().unwrap().ino());
        assert_eq!(meta.mode() & 0o7777, 0o444);
    }
}

#[test]
fn vivid_image_cache_symlink_is_rebuilt_without_touching_its_target() {
    for relative in [false, true] {
        let tmp = TestTempDir::new("vi-symlink");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (image, source) = w.image(b"app");
        let (other, _) = w.image(b"other app");
        let outside = tmp.0.join("other.erofs");
        rvisor_image::build_root_lower(&w.store, &other, &outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o640)).unwrap();
        let contents = fs::read(&outside).unwrap();
        let expected = tmp.0.join("expected.erofs");
        rvisor_image::build_root_lower(&w.store, &image, &expected).unwrap();
        let cache = cached(&tmp, image);
        fs::create_dir(cache.parent().unwrap()).unwrap();
        let target = if relative {
            Path::new("../other.erofs")
        } else {
            &outside
        };
        std::os::unix::fs::symlink(target, &cache).unwrap();
        let job = item(1, source);
        let dir = w.start(job.clone());
        w.ready(std::slice::from_ref(&job));
        let lower = dir.join("lower.erofs");
        assert!(lower.symlink_metadata().unwrap().is_file());
        assert_eq!(
            lower.metadata().unwrap().ino(),
            cache.metadata().unwrap().ino()
        );
        assert!(fs::read(lower).unwrap() == fs::read(expected).unwrap());
        assert!(fs::read(&outside).unwrap() == contents);
        assert_eq!(outside.metadata().unwrap().mode() & 0o7777, 0o640);
    }
}

#[test]
fn vivid_image_hard_link_failure_redacts_host_directories() {
    let tmp = TestTempDir::new("vi-link");
    let mut cfg = config(&tmp);
    // The cache on another file system, where this host has one that holds a lower.
    let skip = || eprintln!("skipped: no second file system that holds a lower");
    let path = Path::new("/dev/shm").join(tmp.0.file_name().unwrap());
    if fs::create_dir(&path).is_err() {
        return skip();
    }
    let cache = TestTempDir(path);
    if cache.0.metadata().unwrap().dev() == tmp.0.metadata().unwrap().dev() {
        return skip();
    }
    cfg.cache_dir = Some(cache.0.clone());
    let mut w = Worker::new(&tmp, cfg, IMAGES);
    let (image, source) = w.image(b"link");
    if rvisor_image::ensure_root_lower(&w.store, &image, &cache.0).is_err() {
        return skip();
    }
    let dir = w.start(item(1, source));
    let message = w.failed(&dir, "hard link");
    assert!(message.contains("<redacted>"), "{message}");
    for path in [&dir, &cache.0] {
        assert!(!message.contains(path.to_str().unwrap()), "{message}");
    }
}
