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
        "native_gpu_scrub_worker.sh",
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

const PARSE_WORKER_PYTHON: &str = r#"
import ast, sys
text = open(sys.argv[1]).read().split("<<'PY'\n", 1)[1].rsplit("\nPY\n", 1)[0]
compile(text, "controller", "exec")
inner = {node.targets[0].id: node.value.value for node in ast.parse(text).body
         if isinstance(node, ast.Assign) and getattr(node.targets[0], "id", "") in ("teardown", "term_worker")}
assert sorted(inner) == ["teardown", "term_worker"], sorted(inner)
for name, source in inner.items():
    compile(source, name, "exec")
"#;

#[test]
fn native_gpu_scrub_worker_python_compiles() {
    let script = format!(
        "{}/../rvisor-warden-gpu/tools/native_gpu_scrub_worker.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    let status = Command::new("python3")
        .args(["-I", "-c", PARSE_WORKER_PYTHON, &script])
        .status()
        .expect("spawn python3");
    assert!(status.success(), "the Python in {script}: {status}");
}

#[test]
fn native_gpu_scrub_worker_self_test_passes() {
    let script = format!(
        "{}/../rvisor-warden-gpu/tools/native_gpu_scrub_worker.sh",
        env!("CARGO_MANIFEST_DIR")
    );
    let output = Command::new("bash")
        .args([&script, "--self-test"])
        .stdin(Stdio::null())
        .output()
        .expect("run native_gpu_scrub_worker.sh --self-test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("self-test: PASS"),
        "native_gpu_scrub_worker.sh --self-test: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

const CARD: &str = "GPU-0123abcd-0123-abcd-0123-0123456789ab";
const OTHER_CARD: &str = "GPU-ffffffff-0123-abcd-0123-0123456789ab";
const SCRUB_LINE: &str = "SCRUB total_mib=45539 free_before_mib=45105 covered_mib=45104 pieces=46 \
    left_free_kib=1024 pattern_unset_pieces=0 init_ms=1 alloc_ms=1 pattern_ms=1 set_ms=1 \
    read_ms=1 total_ms=5";
const SCRUBBED_LINE: &str = "SCRUBBED mib=45104 words=5911871488 nonzero_words=0 marked_words=0 \
    marked_4k=0 first_nonzero_offset=-1";
const FAKE_NVIDIA_SMI: &str = r#"#!/usr/bin/env bash
after() { [ -e "$FAKE_DIR/scrubbed" ]; }
case "$#:$*" in
"4:-i $FAKE_CARD --query-gpu=uuid --format=csv,noheader,nounits")
    if after; then printf '%s\n' "${FAKE_UUID_AFTER-$FAKE_UUID}"; else printf '%s\n' "$FAKE_UUID"; fi ;;
"2:--query-compute-apps=gpu_uuid,pid --format=csv,noheader")
    if after; then printf '%s\n' "${FAKE_APPS_AFTER-$FAKE_APPS}"; else printf '%s\n' "$FAKE_APPS"; fi
    exit "$FAKE_APPS_RC" ;;
"4:-i $FAKE_CARD --query-gpu=memory.used --format=csv,noheader,nounits")
    if after; then printf '%s\n' "${FAKE_USED_AFTER-$FAKE_USED}"; else printf '%s\n' "$FAKE_USED"; fi
    exit "${FAKE_USED_RC-0}" ;;
"4:-i $FAKE_CARD --query-gpu=ecc.errors.uncorrected.volatile.total,retired_pages.pending --format=csv,noheader,nounits")
    printf '%s\n' "$FAKE_HEALTH"
    exit "${FAKE_HEALTH_RC-0}" ;;
*) exit 9 ;;
esac
"#;
const FAKE_CC: &str = r#"#!/usr/bin/env bash
src=no
lib=no
while [ $# -gt 0 ]; do
    case $1 in
    */tools/native_gpu_probe/residue.c) [ ! -f "$1" ] || src=yes ;;
    -lcuda) lib=yes ;;
    -o) cp "$FAKE_DIR/probe" "$2" || exit 1 ;;
    esac
    shift
done
[ "$src$lib" = yesyes ] || exit 1
printf '%s' "${FAKE_CC_SAYS-}"
exit "${FAKE_CC_RC-0}"
"#;
const FAKE_PROBE: &str = r#"#!/usr/bin/env bash
[ "$*" = scrub ] && [ "$RESIDUE_PARENT" = "$PPID" ] && [ "$CUDA_VISIBLE_DEVICES" = "$FAKE_CARD" ] || {
    echo "error=not run as the scrub of the card by its parent"
    exit 3
}
: >"$FAKE_DIR/scrubbed"
printf '%s' "$FAKE_REPORT"
exit "$FAKE_PROBE_RC"
"#;

type Answers<'a> = &'a [(&'a str, &'a str)];

struct FakeTools(PathBuf);

impl FakeTools {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-native-gpu-scrub-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).expect("create the fake tools directory");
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

    /// Runs the scrub command against the fake tools, whose answers are the usual ones of an
    /// idle card except for `answers`. Returns its exit status and what it printed.
    fn scrub(&self, card: &str, answers: Answers<'_>) -> (Option<i32>, String) {
        let _ = std::fs::remove_file(self.0.join("scrubbed"));
        let script = format!(
            "{}/../rvisor-warden-gpu/tools/native_gpu_scrub.sh",
            env!("CARGO_MANIFEST_DIR")
        );
        let path = std::env::var("PATH").unwrap_or_default();
        let report = format!("{SCRUB_LINE}\n{SCRUBBED_LINE}\n");
        let mut child = Reaped(
            Command::new("bash")
                .args([&script, card])
                .env("PATH", format!("{}:{path}", self.0.display()))
                .env("TMPDIR", &self.0)
                .env("FAKE_DIR", &self.0)
                .env_remove("FAKE_UUID_AFTER")
                .env_remove("FAKE_APPS_AFTER")
                .env_remove("FAKE_USED_AFTER")
                .env_remove("FAKE_CC_SAYS")
                .env_remove("FAKE_CC_RC")
                .env_remove("FAKE_USED_RC")
                .env_remove("FAKE_HEALTH_RC")
                .env_remove("SHELLOPTS")
                .envs([
                    ("FAKE_CARD", CARD),
                    ("FAKE_UUID", CARD),
                    ("FAKE_APPS", ""),
                    ("FAKE_APPS_RC", "0"),
                    ("FAKE_USED", "3"),
                    ("FAKE_HEALTH", "0, [N/A]"),
                    ("FAKE_REPORT", report.as_str()),
                    ("FAKE_PROBE_RC", "0"),
                ])
                .envs(answers.iter().copied())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn native_gpu_scrub.sh"),
        );
        let mut stdout = String::new();
        child
            .0
            .stdout
            .take()
            .expect("piped stdout")
            .read_to_string(&mut stdout)
            .expect("read the scrub command's output");
        let status = child.0.wait().expect("wait for native_gpu_scrub.sh");
        (status.code(), stdout)
    }
}

impl Drop for FakeTools {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn clean_line(covered: &str, total: &str, ecc: &str, retire: &str) -> String {
    format!(
        "scrub: clean card={CARD} covered_mib={covered} total_mib={total} ecc_uncorrected={ecc} \
         retirement_pending={retire} wall_ms="
    )
}

#[test]
fn native_gpu_scrub_says_clean_only_for_the_answers_it_names() {
    let tools = FakeTools::new();
    let report = format!("{SCRUB_LINE}\n{SCRUBBED_LINE}\n");
    let other_busy = format!("{OTHER_CARD}, 77");
    let smaller = report
        .replace(
            "total_mib=45539 free_before_mib=45105 covered_mib=45104 pieces=46",
            "total_mib=24000 free_before_mib=2100 covered_mib=2048 pieces=2",
        )
        .replace(
            "SCRUBBED mib=45104 words=5911871488",
            "SCRUBBED mib=2048 words=268435456",
        );
    assert!(smaller.contains("covered_mib=2048") && smaller.contains("words=268435456"));
    let unterminated = report.trim_end();
    let gap_64 = report.replace("free_before_mib=45105", "free_before_mib=45168");
    let no_gap = report.replace("free_before_mib=45105", "free_before_mib=45104");
    let more_pieces = report.replace("pieces=46", "pieces=47");
    let most_pieces = smaller
        .replace("covered_mib=2048 pieces=2", "covered_mib=8190 pieces=4095")
        .replace("free_before_mib=2100", "free_before_mib=8200")
        .replace(
            "SCRUBBED mib=2048 words=268435456",
            "SCRUBBED mib=8190 words=1073479680",
        );
    assert!(most_pieces.contains("pieces=4095") && most_pieces.contains("words=1073479680"));
    let most_left = report.replace("left_free_kib=1024", "left_free_kib=46632959");
    let usual = clean_line("45104", "45539", "0", "[N/A]");
    let clean: [(Answers<'_>, String); 14] = [
        (&[], usual.clone()),
        (
            &[("FAKE_HEALTH", "0, No")],
            clean_line("45104", "45539", "0", "No"),
        ),
        (
            &[("FAKE_HEALTH", "[N/A], [N/A]")],
            clean_line("45104", "45539", "[N/A]", "[N/A]"),
        ),
        (
            &[("FAKE_USED", "64"), ("FAKE_USED_AFTER", "64")],
            usual.clone(),
        ),
        (&[("FAKE_APPS", &other_busy)], usual.clone()),
        (
            &[("FAKE_REPORT", &smaller)],
            clean_line("2048", "24000", "0", "[N/A]"),
        ),
        (&[("FAKE_REPORT", unterminated)], usual.clone()),
        (
            &[("FAKE_HEALTH", "[N/A], No")],
            clean_line("45104", "45539", "[N/A]", "No"),
        ),
        (&[("FAKE_REPORT", &gap_64)], usual.clone()),
        (&[("FAKE_REPORT", &no_gap)], usual.clone()),
        (&[("FAKE_REPORT", &more_pieces)], usual.clone()),
        (
            &[("FAKE_REPORT", &most_pieces)],
            clean_line("8190", "24000", "0", "[N/A]"),
        ),
        (&[("FAKE_REPORT", &most_left)], usual.clone()),
        (&[("FAKE_CC_SAYS", "half a line")], usual),
    ];
    for (answers, want) in clean {
        let (code, out) = tools.scrub(CARD, answers);
        let shown = answers
            .iter()
            .find(|(name, _)| *name == "FAKE_REPORT")
            .map_or(report.as_str(), |(_, shown)| shown);
        let last = out.lines().last().unwrap_or_default();
        let wall_ms = last.strip_prefix(&want).unwrap_or("-");
        assert!(
            code == Some(0)
                && out.contains(shown.trim_end())
                && !wall_ms.is_empty()
                && wall_ms.bytes().all(|b| b.is_ascii_digit()),
            "{answers:?}: {code:?} {out}"
        );
    }

    let upper = CARD.to_uppercase();
    let busy = format!("{other_busy}\n{CARD}, 78");
    let no_comma = format!("{CARD} 78");
    let indented = format!(" {CARD}, 78");
    let no_scan = format!("{SCRUB_LINE}\n");
    let twice = format!("{report}{report}");
    let second_scan = format!("{report}SCRUBBED mib=1 nonzero_words=3 marked_words=0\n");
    let word_left = report.replace("nonzero_words=0", "nonzero_words=3");
    let cut_short = format!("{SCRUB_LINE}\nSCRUBBED mib=45104 words=5911871488 nonzero_words=0 ");
    let pattern_lost = report.replace("pattern_unset_pieces=0", "pattern_unset_pieces=1");
    let no_cover = report.replace("covered_mib=45104", "covered_mib=");
    let two_covers = report.replace("covered_mib=45104", "covered_mib=1 covered_mib=45104");
    let partly_read = report.replace("SCRUBBED mib=45104", "SCRUBBED mib=45040");
    let other_words = report.replace("words=5911871488", "words=0");
    let short_cover = report.replace("free_before_mib=45105", "free_before_mib=45200");
    let over_total = report.replace("total_mib=45539", "total_mib=45000");
    let no_pieces = report.replace("pieces=46", "pieces=0");
    let gap_65 = report.replace("free_before_mib=45105", "free_before_mib=45169");
    let over_free = report.replace("free_before_mib=45105", "free_before_mib=45103");
    let one_word_more = report.replace("words=5911871488", "words=5911871489");
    let one_word_less = report.replace("words=5911871488", "words=5911871487");
    let nothing_covered = report
        .replace(
            "free_before_mib=45105 covered_mib=45104 pieces=46",
            "free_before_mib=10 covered_mib=0 pieces=0",
        )
        .replace(
            "SCRUBBED mib=45104 words=5911871488",
            "SCRUBBED mib=0 words=0",
        );
    assert!(
        nothing_covered.contains("covered_mib=0 ") && nothing_covered.contains("mib=0 words=0 ")
    );
    let one_piece = report.replace("pieces=46", "pieces=1");
    let a_piece_short = report.replace("pieces=46", "pieces=45");
    let odd = report
        .replace("covered_mib=45104 pieces=46", "covered_mib=45103 pieces=48")
        .replace(
            "SCRUBBED mib=45104 words=5911871488",
            "SCRUBBED mib=45103 words=5911740416",
        );
    assert!(odd.contains("covered_mib=45103") && odd.contains("words=5911740416"));
    let small_pieces = smaller.replace("pieces=2", "pieces=1025");
    let too_many_pieces = most_pieces
        .replace(
            "covered_mib=8190 pieces=4095",
            "covered_mib=8192 pieces=4096",
        )
        .replace(
            "SCRUBBED mib=8190 words=1073479680",
            "SCRUBBED mib=8192 words=1073741824",
        );
    assert!(too_many_pieces.contains("pieces=4096") && too_many_pieces.contains("mib=8192 "));
    let left_over_total = report.replace("left_free_kib=1024", "left_free_kib=46632960");
    let blank_between = format!("{other_busy}\n\n{OTHER_CARD}, 79");
    let blank_first = format!("\n{other_busy}");
    let busy_here = format!("{CARD}, 78");
    let dirty: [(&str, Answers<'_>, &str); 55] = [
        ("0", &[], "usage"),
        (&upper, &[], "usage"),
        (OTHER_CARD, &[], "before: nvidia-smi could not look"),
        (CARD, &[("FAKE_UUID", "")], "before: nvidia-smi answered"),
        (
            CARD,
            &[("FAKE_UUID", OTHER_CARD)],
            "before: nvidia-smi answered",
        ),
        (
            CARD,
            &[("FAKE_APPS", &busy)],
            "before: compute processes on the card: 78 ",
        ),
        (
            CARD,
            &[("FAKE_APPS", &no_comma)],
            "before: the list of compute processes has the row",
        ),
        (
            CARD,
            &[("FAKE_APPS", &indented)],
            "before: the list of compute processes has the row",
        ),
        (
            CARD,
            &[("FAKE_APPS", "Unable to determine the device handle")],
            "before: the list of compute processes has the row",
        ),
        (
            CARD,
            &[("FAKE_APPS_RC", "1")],
            "before: nvidia-smi could not list",
        ),
        (CARD, &[("FAKE_USED", "65")], "before: 65 MiB in use"),
        (CARD, &[("FAKE_USED", "")], "before: memory.used reads"),
        (CARD, &[("FAKE_USED", "3\n3")], "before: memory.used reads"),
        (CARD, &[("FAKE_USED", "3 MiB")], "before: memory.used reads"),
        (CARD, &[("FAKE_USED_AFTER", "65")], "after: 65 MiB in use"),
        (
            CARD,
            &[("FAKE_CC_SAYS", "half a line"), ("FAKE_CC_RC", "1")],
            "the probe did not compile",
        ),
        (
            CARD,
            &[("FAKE_PROBE_RC", "1")],
            "the probe ended with status 1",
        ),
        (
            CARD,
            &[("FAKE_REPORT", "")],
            "the probe's report has 0 lines",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &no_scan)],
            "the probe's report has 1 lines",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &twice)],
            "the probe's report has 4 lines",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &second_scan)],
            "the probe's report has 3 lines",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &word_left)],
            "the probe's second line is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &cut_short)],
            "the probe's second line is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &pattern_lost)],
            "the probe's first line is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &no_cover)],
            "the probe's first line is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &two_covers)],
            "the probe's first line is not",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &partly_read)],
            "the probe read back 45040 MiB of the 45104 MiB it set",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &other_words)],
            "the probe read back 0 words, which is not 45104 MiB",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &short_cover)],
            "the probe's sizes do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &over_total)],
            "the probe's sizes do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &no_pieces)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &gap_65)],
            "the probe's sizes do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &over_free)],
            "the probe's sizes do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &one_word_more)],
            "the probe read back 5911871489 words, which is not 45104 MiB",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &one_word_less)],
            "the probe read back 5911871487 words, which is not 45104 MiB",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &nothing_covered)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_USED_RC", "1")],
            "before: nvidia-smi could not read memory.used",
        ),
        (
            CARD,
            &[("FAKE_HEALTH_RC", "1")],
            "nvidia-smi could not read the card's error counters",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &one_piece)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &a_piece_short)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &odd)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &small_pieces)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &too_many_pieces)],
            "the probe's pieces do not add up",
        ),
        (
            CARD,
            &[("FAKE_REPORT", &left_over_total)],
            "the probe left 46632960 KiB free",
        ),
        (
            CARD,
            &[("FAKE_APPS", &blank_between)],
            "before: the list of compute processes has the row ''",
        ),
        (
            CARD,
            &[("FAKE_APPS", &blank_first)],
            "before: the list of compute processes has the row ''",
        ),
        (
            CARD,
            &[("FAKE_APPS_AFTER", &busy_here)],
            "after: compute processes on the card: 78 ",
        ),
        (
            CARD,
            &[("FAKE_UUID_AFTER", OTHER_CARD)],
            "after: nvidia-smi answered",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "1, No")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0, Yes")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0, No,")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0, N o")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "[N /A], No")],
            "the card's error counters read",
        ),
        (
            CARD,
            &[("FAKE_HEALTH", "0, No\n0, No")],
            "the card's error counters read",
        ),
    ];
    for (card, answers, reason) in dirty {
        let (code, out) = tools.scrub(card, answers);
        let last = out.lines().last().unwrap_or_default();
        assert!(
            code == Some(1) && last.starts_with(&format!("scrub: dirty: {reason}")),
            "{card} {answers:?}: {code:?} {out}"
        );
    }

    let (_, out) = tools.scrub(CARD, &[("FAKE_PROBE_RC", "1")]);
    assert!(out.contains(report.trim_end()), "{out}");

    // Why a caller reads the verdict line and not the exit status alone.
    let (code, out) = tools.scrub(CARD, &[("SHELLOPTS", "noexec")]);
    assert!(code == Some(0) && out.is_empty(), "{code:?} {out}");
}
