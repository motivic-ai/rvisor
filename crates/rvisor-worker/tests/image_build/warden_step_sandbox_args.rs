use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rvisor_blob::{hash_index, hex_encode};
use rvisor_worker::{
    StepNetwork, StepSandbox, StepSandboxError, StepSandboxRequest, WardenStepSandbox,
};

use crate::harness::{TempDir, dir_entries, write_script};

#[test]
fn warden_step_sandbox_argv_with_and_without_export_blob_dir_and_export_ok() {
    let tmp = TempDir::new("wsb-argv");
    let blob_dir = tmp.path().join("shared-blobs");
    let step_dir = tmp.path().join("step-blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&step_dir).expect("mkdir step_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let base_id = hash_index(b"base-image-for-argv-test");
    let exported_id = hash_index(b"exported-image-for-argv-test");
    let base_hex = hex_encode(&base_id.to_bytes());
    let exported_hex = hex_encode(&exported_id.to_bytes());

    let args_file = tmp.path().join("recorded-args.txt");
    let script = write_script(
        tmp.path(),
        "fake-warden.sh",
        &format!(
            r#"#!/bin/sh
PATH=/usr/bin:/bin
set -eu
: > "{args}"
export_file=""
prev=""
for a in "$@"; do
    printf '%s\n' "$a" >> "{args}"
    if [ "$prev" = "--export-root" ]; then
        export_file="$a"
    fi
    prev="$a"
done
printf '%s\n' "{exported_hex}" > "$export_file"
"#,
            args = args_file.display(),
        ),
    );

    let sandbox = WardenStepSandbox::new(&script, &blob_dir, &scratch_dir);
    let cancel = AtomicBool::new(false);

    // 1. Without export_blob_dir.
    let req_no_step = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/prog".into(), "--flag".into(), "arg1".into()],
        env: vec!["A=1".into(), "B=two=three".into()],
        cwd: "/work/sub",
        network: StepNetwork::Default,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };
    let exit1 = sandbox
        .run(&req_no_step)
        .expect("run without export_blob_dir");
    assert_eq!(exit1.status, 0);
    assert_eq!(exit1.image, Some(exported_id));
    assert!(exit1.output_tail.is_empty());
    assert!(
        dir_entries(&scratch_dir).is_empty(),
        "per-call scratch dir must be removed after success"
    );

    let recorded1: Vec<String> = fs::read_to_string(&args_file)
        .expect("read args1")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(recorded1.len(), 16, "recorded1={recorded1:?}");
    let export_path_1 = PathBuf::from(&recorded1[5]);
    assert!(
        export_path_1.starts_with(&scratch_dir),
        "export file {} must live under scratch dir {}",
        export_path_1.display(),
        scratch_dir.display()
    );
    assert_eq!(
        recorded1,
        vec![
            "--image",
            &base_hex,
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--export-root",
            export_path_1.to_str().unwrap(),
            "--cwd",
            "/work/sub",
            "--env",
            "A=1",
            "--env",
            "B=two=three",
            "--",
            "/bin/prog",
            "--flag",
            "arg1",
        ]
    );

    // 2. With export_blob_dir.
    let req_with_step = StepSandboxRequest {
        image: base_id,
        export_blob_dir: Some(&step_dir),
        argv: vec!["/bin/prog".into()],
        env: vec!["K=V".into()],
        cwd: "/app",
        network: StepNetwork::None,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };
    let exit2 = sandbox
        .run(&req_with_step)
        .expect("run with export_blob_dir");
    assert_eq!(exit2.status, 0);
    assert_eq!(exit2.image, Some(exported_id));
    assert!(dir_entries(&scratch_dir).is_empty());

    let recorded2: Vec<String> = fs::read_to_string(&args_file)
        .expect("read args2")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(recorded2.len(), 14, "recorded2={recorded2:?}");
    let export_path_2 = PathBuf::from(&recorded2[7]);
    assert!(export_path_2.starts_with(&scratch_dir));
    assert_eq!(
        recorded2,
        vec![
            "--image",
            &base_hex,
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--export-blob-dir",
            step_dir.to_str().unwrap(),
            "--export-root",
            export_path_2.to_str().unwrap(),
            "--cwd",
            "/app",
            "--env",
            "K=V",
            "--",
            "/bin/prog",
        ]
    );

    // 3. Empty `cwd` normalizes to `--cwd /`, and an env entry starting with `-` is forwarded verbatim.
    let req_edge = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/prog".into()],
        env: vec!["-FLAG=1".into(), "NORMAL=ok".into()],
        cwd: "",
        network: StepNetwork::None,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };
    let exit3 = sandbox
        .run(&req_edge)
        .expect("run with empty cwd and -FLAG env");
    assert_eq!(exit3.status, 0);
    assert_eq!(exit3.image, Some(exported_id));
    assert!(dir_entries(&scratch_dir).is_empty());

    let recorded3: Vec<String> = fs::read_to_string(&args_file)
        .expect("read args3")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(recorded3.len(), 14, "recorded3={recorded3:?}");
    let export_path_3 = PathBuf::from(&recorded3[5]);
    assert!(export_path_3.starts_with(&scratch_dir));
    assert_eq!(
        recorded3,
        vec![
            "--image",
            &base_hex,
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--export-root",
            export_path_3.to_str().unwrap(),
            "--cwd",
            "/",
            "--env",
            "-FLAG=1",
            "--env",
            "NORMAL=ok",
            "--",
            "/bin/prog",
        ]
    );
}

#[test]
fn warden_step_sandbox_clears_environment_except_allowlist() {
    const ALLOWLIST: &[&str] = &["RVISOR_PLATFORM", "RVISOR_SYSTRAP_PATCH"];
    const SHELL_ADDED: &[&str] = &["PWD", "SHLVL", "_", "OLDPWD"];

    let tmp = TempDir::new("wsb-env-clear");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    // Find a non-allowlisted variable known to be set in the test process.
    let inherited_var = ["PATH", "HOME"]
        .into_iter()
        .find(|k| std::env::var_os(k).is_some())
        .map(str::to_owned)
        .or_else(|| {
            std::env::vars()
                .map(|(k, _)| k)
                .find(|k| !ALLOWLIST.contains(&k.as_str()) && !SHELL_ADDED.contains(&k.as_str()))
        })
        .expect("test process must have at least one non-allowlisted environment variable");

    let base_id = hash_index(b"base-image-env-clear");
    let exported_id = hash_index(b"exported-image-env-clear");
    let exported_hex = hex_encode(&exported_id.to_bytes());
    let env_dump = tmp.path().join("child-env.txt");

    // Do not set PATH in this script; invoke /usr/bin/env directly so the dump
    // reflects the exact environment passed to the child.
    let script = write_script(
        tmp.path(),
        "dump-env.sh",
        &format!(
            r#"#!/bin/sh
/usr/bin/env > "{env_dump}"
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf '%s\n' "{exported_hex}" > "$a"
    fi
    prev="$a"
done
"#,
            env_dump = env_dump.display(),
        ),
    );

    let sandbox = WardenStepSandbox::new(&script, &blob_dir, &scratch_dir);
    let cancel = AtomicBool::new(false);
    let req = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/true".into()],
        env: vec![],
        cwd: "/",
        network: StepNetwork::None,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };
    let exit = sandbox.run(&req).expect("env-dump run must succeed");
    assert_eq!(exit.status, 0);
    assert_eq!(exit.image, Some(exported_id));
    assert!(dir_entries(&scratch_dir).is_empty());

    let dump = fs::read_to_string(&env_dump).expect("read child env dump");
    let mut child_env = std::collections::BTreeMap::new();
    for line in dump.lines() {
        if let Some((k, v)) = line.split_once('=') {
            child_env.insert(k.to_owned(), v.to_owned());
        }
    }

    assert!(
        !child_env.contains_key(&inherited_var),
        "non-allowlisted parent env var {inherited_var:?} leaked into child: {child_env:?}"
    );
    for key in child_env.keys() {
        assert!(
            ALLOWLIST.contains(&key.as_str()) || SHELL_ADDED.contains(&key.as_str()),
            "unexpected env var {key:?} in child environment: {child_env:?}"
        );
    }
    for &var in ALLOWLIST {
        match std::env::var(var) {
            Ok(expected) => assert_eq!(
                child_env.get(var).map(String::as_str),
                Some(expected.as_str()),
                "allowlisted env var {var} was not forwarded with matching value"
            ),
            Err(_) => assert!(
                !child_env.contains_key(var),
                "unset allowlisted env var {var} appeared in child: {child_env:?}"
            ),
        }
    }
}

#[test]
fn warden_step_sandbox_rejects_empty_argv_and_relative_cwd() {
    let tmp = TempDir::new("wsb-validate");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let started_marker = tmp.path().join("started.marker");
    let script = write_script(
        tmp.path(),
        "should-not-run.sh",
        &format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf 'started\\n' > \"{}\"\nexit 0\n",
            started_marker.display()
        ),
    );

    let sandbox = WardenStepSandbox::new(&script, &blob_dir, &scratch_dir);
    let base_id = hash_index(b"base-image-validate");
    let cancel = AtomicBool::new(false);

    // 1. Empty argv must fail before creating scratch dir or spawning.
    let req_empty_argv = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec![],
        env: vec![],
        cwd: "/",
        network: StepNetwork::Default,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };
    match sandbox
        .run(&req_empty_argv)
        .expect_err("empty argv must be rejected")
    {
        StepSandboxError::Failed(msg) => {
            assert!(
                msg.contains("argv") && msg.contains("empty"),
                "expected error naming empty argv, got {msg:?}"
            );
        }
        other => panic!("expected Failed for empty argv, got {other:?}"),
    }
    assert!(
        !started_marker.exists(),
        "stand-in must not be started for empty argv"
    );
    assert!(dir_entries(&scratch_dir).is_empty());

    // 2. Relative cwd must fail before creating scratch dir or spawning.
    for bad_cwd in ["work/sub", "./rel", "app"] {
        let req_rel_cwd = StepSandboxRequest {
            image: base_id,
            export_blob_dir: None,
            argv: vec!["/bin/true".into()],
            env: vec![],
            cwd: bad_cwd,
            network: StepNetwork::Default,
            mounts: Vec::new(),
            cancel: &cancel,
            deadline: None,
        };
        match sandbox
            .run(&req_rel_cwd)
            .expect_err("relative cwd must be rejected")
        {
            StepSandboxError::Failed(msg) => {
                assert!(
                    msg.contains("cwd") && msg.contains("absolute"),
                    "expected error naming non-absolute cwd for {bad_cwd:?}, got {msg:?}"
                );
            }
            other => panic!("expected Failed for cwd {bad_cwd:?}, got {other:?}"),
        }
        assert!(
            !started_marker.exists(),
            "stand-in must not be started for relative cwd {bad_cwd:?}"
        );
        assert!(dir_entries(&scratch_dir).is_empty());
    }
}

#[test]
fn warden_step_sandbox_skips_preexisting_scratch_dir_and_leaves_it_untouched() {
    let tmp = TempDir::new("wsb-stale-scratch");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let base_id = hash_index(b"base-image-stale-scratch");
    let probe_id = hash_index(b"probe-export-id");
    let probe_hex = hex_encode(&probe_id.to_bytes());
    let stale_id = hash_index(b"stale-exported-root-id");
    let stale_contents = format!("{}\n", hex_encode(&stale_id.to_bytes()));
    let cancel = AtomicBool::new(false);

    // Probe the current sequence number used by `ScratchCallDir`.
    let probe_export_path_file = tmp.path().join("probe-export-path.txt");
    let probe_script = write_script(
        tmp.path(),
        "probe.sh",
        &format!(
            r#"#!/bin/sh
PATH=/usr/bin:/bin
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf '%s\n' "$a" > "{out}"
        printf '%s\n' "{probe_hex}" > "$a"
    fi
    prev="$a"
done
"#,
            out = probe_export_path_file.display(),
        ),
    );
    let probe_sb = WardenStepSandbox::new(&probe_script, &blob_dir, &scratch_dir);
    let req = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/true".into()],
        env: vec![],
        cwd: "/",
        network: StepNetwork::None,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };
    probe_sb.run(&req).expect("probe call must succeed");

    let pid = std::process::id();
    let prefix = format!("step-p{pid}-");
    let parse_seq = |export_root_path: &str| -> u64 {
        let parent_name = Path::new(export_root_path.trim())
            .parent()
            .expect("export-root parent")
            .file_name()
            .expect("call dir name")
            .to_str()
            .expect("utf8 call dir name");
        parent_name
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("unexpected call dir name {parent_name:?}"))
            .parse()
            .expect("parse seq")
    };
    let probe_seq = parse_seq(&fs::read_to_string(&probe_export_path_file).expect("read probe"));

    // Pre-create a contiguous range of scratch directories starting at `probe_seq + 1`
    // (wide enough to cover any parallel tests advancing the process-wide sequence counter)
    // with a valid-looking stale `exported-root.id` inside each.
    const STALE_COUNT: u64 = 64;
    let stale_range = (probe_seq + 1)..=(probe_seq + STALE_COUNT);
    for seq in stale_range.clone() {
        let stale_dir = scratch_dir.join(format!("{prefix}{seq}"));
        fs::create_dir(&stale_dir).expect("pre-create stale dir");
        fs::write(stale_dir.join("exported-root.id"), &stale_contents)
            .expect("write stale exported-root.id");
    }

    // Run a stand-in that exits 0 without writing its export file.
    let actual_export_path_file = tmp.path().join("actual-export-path.txt");
    let no_write_script = write_script(
        tmp.path(),
        "exit0-no-export.sh",
        &format!(
            r#"#!/bin/sh
PATH=/usr/bin:/bin
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf '%s\n' "$a" > "{out}"
    fi
    prev="$a"
done
exit 0
"#,
            out = actual_export_path_file.display(),
        ),
    );
    let sb = WardenStepSandbox::new(&no_write_script, &blob_dir, &scratch_dir);
    match sb
        .run(&req)
        .expect_err("exit 0 without writing export file must fail despite stale dirs")
    {
        StepSandboxError::Failed(msg) => {
            assert!(
                msg.contains("without writing export file"),
                "expected missing export file error, got {msg:?}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }

    let actual_seq = parse_seq(&fs::read_to_string(&actual_export_path_file).expect("read actual"));
    assert!(
        actual_seq > probe_seq + STALE_COUNT,
        "expected call to skip past stale range ..={}, used seq={actual_seq}",
        probe_seq + STALE_COUNT
    );

    // Every pre-created stale directory and its `exported-root.id` must remain untouched,
    // and the new call's own directory must have been cleaned up.
    for seq in stale_range {
        let stale_dir = scratch_dir.join(format!("{prefix}{seq}"));
        assert!(
            stale_dir.is_dir(),
            "stale dir {} was removed",
            stale_dir.display()
        );
        assert_eq!(
            fs::read_to_string(stale_dir.join("exported-root.id"))
                .expect("stale exported-root.id intact"),
            stale_contents
        );
    }
    assert_eq!(
        dir_entries(&scratch_dir).len(),
        STALE_COUNT as usize,
        "only the untouched pre-created stale directories should remain"
    );
}
