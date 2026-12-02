#![cfg(target_os = "linux")]

//! Keeps the native NVIDIA confirmation probe runnable from a clean checkout: builds the
//! `native_gpu_probe` example and runs its `--self-test`, which needs no NVIDIA device.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn native_gpu_probe_self_test_passes() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["run", "--quiet", "-p", "rvisor-warden-gpuio"])
        .args(["--example", "native_gpu_probe", "--", "--self-test"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = Reaped(cmd.spawn().expect("spawn cargo run native_gpu_probe"));
    let mut stdout = child.0.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("wait for native_gpu_probe") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "native_gpu_probe --self-test timed out"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = reader.join().expect("stdout reader");
    assert!(
        status.success() && out.contains("self-test: PASS"),
        "native_gpu_probe --self-test: {status}\n{out}"
    );
}

#[test]
fn native_gpu_probe_script_parses() {
    for name in [
        "native_gpu_probe.sh",
        "native_gpu_residue.sh",
        "native_gpu_scrub.sh",
        "native_gpu_scrub_check.sh",
    ] {
        let script = format!(
            "{}/../rvisor-warden-gpu/tools/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let status = Command::new("bash")
            .args(["-n", &script])
            .status()
            .expect("spawn bash -n");
        assert!(status.success(), "bash -n {script}: {status}");
    }
}

const CARD: &str = "GPU-0123abcd-0123-abcd-0123-0123456789ab";
const OTHER_CARD: &str = "GPU-ffffffff-0123-abcd-0123-0123456789ab";
const REPORT: &str = "SCRUB total_mib=45539 free_before_mib=45105 covered_mib=45104 pieces=46 \
    left_free_kib=1024 pattern_unset_pieces=0 init_ms=1 alloc_ms=1 pattern_ms=1 set_ms=1 \
    read_ms=1 total_ms=5\n\
    SCRUBBED mib=45104 words=5911871488 nonzero_words=0 marked_words=0 marked_4k=0 \
    first_nonzero_offset=-1";
const FAKE_NVIDIA_SMI: &str = r#"#!/usr/bin/env bash
for a in "$@"; do
    case $a in
    --query-gpu=uuid) printf '%s\n' "$FAKE_UUID"; exit 0 ;;
    --query-gpu=memory.used) printf '%s\n' "$FAKE_USED"; exit 0 ;;
    --query-gpu=ecc*) printf '%s\n' "$FAKE_HEALTH"; exit 0 ;;
    --query-compute-apps=*) printf '%s\n' "$FAKE_APPS"; exit "$FAKE_APPS_RC" ;;
    esac
done
exit 9
"#;
const FAKE_CC: &str = r#"#!/usr/bin/env bash
while [ $# -gt 1 ]; do
    [ "$1" != -o ] || cp "$FAKE_DIR/probe" "$2" || exit 1
    shift
done
"#;
const FAKE_PROBE: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$FAKE_REPORT"
exit "$FAKE_PROBE_RC"
"#;

struct FakeTools(PathBuf);

impl FakeTools {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-native-gpu-scrub-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create the fake tools directory");
        let tools = Self(dir);
        for (name, body) in [
            ("nvidia-smi", FAKE_NVIDIA_SMI),
            ("cc", FAKE_CC),
            ("probe", FAKE_PROBE),
        ] {
            let path = tools.0.join(name);
            std::fs::write(&path, body).expect("write a fake tool");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make a fake tool executable");
        }
        tools
    }

    fn scrub(&self, card: &str, answers: &[(&str, &str)]) -> (Option<i32>, String) {
        let script = format!(
            "{}/../rvisor-warden-gpu/tools/native_gpu_scrub.sh",
            env!("CARGO_MANIFEST_DIR")
        );
        let path = std::env::var("PATH").unwrap_or_default();
        let out = Command::new("bash")
            .args([&script, card])
            .env("PATH", format!("{}:{path}", self.0.display()))
            .env("TMPDIR", &self.0)
            .env("FAKE_DIR", &self.0)
            .envs([
                ("FAKE_UUID", CARD),
                ("FAKE_APPS", ""),
                ("FAKE_APPS_RC", "0"),
                ("FAKE_USED", "3"),
                ("FAKE_HEALTH", "0, [N/A]"),
                ("FAKE_REPORT", REPORT),
                ("FAKE_PROBE_RC", "0"),
            ])
            .envs(answers.iter().copied())
            .stdin(Stdio::null())
            .output()
            .expect("run native_gpu_scrub.sh");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let last = stdout.lines().last().unwrap_or_default().to_string();
        (out.status.code(), last)
    }
}

impl Drop for FakeTools {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_gpu_scrub_says_clean_only_for_the_answers_it_names() {
    let tools = FakeTools::new();
    let other_busy = format!("{OTHER_CARD}, 77");
    let clean: [&[(&str, &str)]; 4] = [
        &[],
        &[("FAKE_HEALTH", "0, No")],
        &[("FAKE_USED", "64")],
        &[("FAKE_APPS", &other_busy)],
    ];
    for answers in clean {
        let (code, last) = tools.scrub(CARD, answers);
        let want = format!("scrub: clean card={CARD} covered_mib=45104 total_mib=45539 ");
        assert!(
            code == Some(0) && last.starts_with(&want),
            "{answers:?}: {code:?} {last}"
        );
    }

    let busy = format!("{other_busy}\n{CARD}, 78");
    let no_scan = REPORT.lines().next().expect("the SCRUB line");
    let twice = format!("{REPORT}\n{REPORT}");
    let word_left = REPORT.replace("nonzero_words=0", "nonzero_words=3");
    let no_cover = REPORT.replace("covered_mib=45104", "covered_mib=");
    let dirty: [(&str, &[(&str, &str)], &str); 19] = [
        ("0", &[], "usage"),
        (OTHER_CARD, &[], "before: nvidia-smi answered"),
        (CARD, &[("FAKE_UUID", "")], "before: nvidia-smi answered"),
        (
            CARD,
            &[("FAKE_APPS", &busy)],
            "before: compute processes on the card: 78",
        ),
        (
            CARD,
            &[("FAKE_APPS_RC", "1")],
            "before: nvidia-smi could not list",
        ),
        (CARD, &[("FAKE_USED", "65")], "before: 65 MiB in use"),
        (CARD, &[("FAKE_USED", "")], "before: memory.used reads"),
        (CARD, &[("FAKE_USED", "3\n3")], "before: memory.used reads"),
        (
            CARD,
            &[("FAKE_PROBE_RC", "1")],
            "the probe ended with status 1",
        ),
        (
            CARD,
            &[("FAKE_REPORT", no_scan)],
            "the probe's report is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &twice)],
            "the probe's report is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &word_left)],
            "the probe's report is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &no_cover)],
            "the probe's report has no",
        ),
        (CARD, &[("FAKE_HEALTH", "")], "uncorrected ECC errors read"),
        (
            CARD,
            &[("FAKE_HEALTH", "1, No")],
            "uncorrected ECC errors read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0,Yes")],
            "pending page retirement reads",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0")],
            "pending page retirement reads",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0, No, 0")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0, No\n0, No")],
            "the card's error counters read more than one row",
        ),
    ];
    for (card, answers, reason) in dirty {
        let (code, last) = tools.scrub(card, answers);
        assert!(
            code == Some(1) && last.starts_with(&format!("scrub: dirty: {reason}")),
            "{card} {answers:?}: {code:?} {last}"
        );
    }
}
