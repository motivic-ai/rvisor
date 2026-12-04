use super::*;

fn args(slice: &[&str]) -> Vec<String> {
    slice.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn is_exec_handle_subcommand_distinguishes_verbs_from_job_ids() {
    assert!(is_exec_handle_subcommand(&args(&[
        "start",
        "job-0000000000000001"
    ])));
    assert!(is_exec_handle_subcommand(&args(&[
        "--json",
        "--url",
        "http://127.0.0.1:8080",
        "poll",
        "job-0000000000000001",
        "exec-1",
    ])));
    assert!(is_exec_handle_subcommand(&args(&[
        "wait",
        "job-0000000000000001",
        "exec-1"
    ])));
    assert!(is_exec_handle_subcommand(&args(&[
        "output",
        "job-0000000000000001",
        "exec-1"
    ])));
    assert!(is_exec_handle_subcommand(&args(&[
        "kill",
        "job-0000000000000001",
        "exec-1"
    ])));
    assert!(is_exec_handle_subcommand(&args(&[
        "stream",
        "job-0000000000000001",
        "exec-1"
    ])));

    assert!(!is_exec_handle_subcommand(&args(&[
        "job-0000000000000001",
        "--",
        "echo",
        "hi"
    ])));
    assert!(!is_exec_handle_subcommand(&args(&["--help"])));
}

#[test]
fn exec_handle_parsers_handle_flags_and_validation() {
    let mut g = GlobalOpts::default();
    let started = parse_exec_start_args(
        &mut g,
        &args(&[
            "job-0000000000000001",
            "--detach",
            "--stream",
            "--workdir",
            "/app",
            "--env",
            "FOO=bar",
            "--timeout-ms",
            "15000",
            "--max-output-buffer-bytes",
            "65536",
            "--json",
            "--",
            "sh",
            "-c",
            "echo hi",
        ]),
    )
    .unwrap()
    .unwrap();
    assert!(g.json);
    assert!(started.req.detached);
    assert!(started.req.stream);
    assert_eq!(started.req.workdir.as_deref(), Some("/app"));
    assert_eq!(started.req.env.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(started.req.timeout_ms, Some(15_000));
    assert_eq!(started.req.max_output_buffer_bytes, Some(65_536));
    assert_eq!(started.req.command, vec!["sh", "-c", "echo hi"]);

    let mut g2 = GlobalOpts::default();
    let waited = parse_exec_wait_args(
        &mut g2,
        &args(&[
            "job-0000000000000001",
            "exec-9",
            "--poll-interval-ms",
            "25",
            "--timeout-ms",
            "5000",
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(waited.exec_id, "exec-9");
    assert_eq!(waited.poll_interval_ms, 25);
    assert_eq!(waited.timeout_ms, Some(5_000));

    let mut g3 = GlobalOpts::default();
    let out = parse_exec_output_args(
        &mut g3,
        &args(&[
            "job-0000000000000001",
            "exec-9",
            "--stdout-offset",
            "10",
            "--stderr-offset",
            "20",
            "--max-bytes",
            "4096",
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(out.req.stdout_offset, Some(10));
    assert_eq!(out.req.stderr_offset, Some(20));
    assert_eq!(out.req.max_bytes, Some(4096));

    let mut g4 = GlobalOpts::default();
    let killed = parse_exec_kill_args(
        &mut g4,
        &args(&["job-0000000000000001", "exec-9", "--signal", "9"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(killed.signal, Some(9));

    let mut g5 = GlobalOpts::default();
    assert!(
        parse_exec_kill_args(
            &mut g5,
            &args(&["job-0000000000000001", "exec-9", "--signal", "99"]),
        )
        .is_err()
    );
}
