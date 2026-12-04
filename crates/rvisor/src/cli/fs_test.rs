use super::*;

fn args(slice: &[&str]) -> Vec<String> {
    slice.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn fs_mode_parser_handles_octal_and_decimal() {
    assert_eq!(parse_mode("0755", "--mode").unwrap(), 0o755);
    assert_eq!(parse_mode("0o644", "--mode").unwrap(), 0o644);
    assert_eq!(parse_mode("420", "--mode").unwrap(), 420);
    assert!(parse_mode("", "--mode").is_err());
    assert!(parse_mode("0999", "--mode").is_err());
}

#[test]
fn fs_parsers_handle_flags_and_defaults() {
    let mut g = GlobalOpts::default();
    let st = parse_stat_args(
        &mut g,
        &args(&[
            "job-0000000000000001",
            "/tmp/a",
            "--follow-symlinks",
            "--as-root",
            "--json",
        ]),
    )
    .unwrap()
    .unwrap();
    assert!(g.json);
    assert_eq!(st.path, "/tmp/a");
    assert!(st.opts.follow_symlinks);
    assert!(st.opts.as_root);

    let mut g2 = GlobalOpts::default();
    let wr = parse_write_args(&mut g2, &args(&["job-0000000000000001", "/tmp/out"]))
        .unwrap()
        .unwrap();
    assert!(wr.opts.atomic);
    assert_eq!(wr.input, None);

    let wr2 = parse_write_args(
        &mut g2,
        &args(&[
            "job-0000000000000001",
            "/tmp/out",
            "--no-atomic",
            "--mode",
            "0o600",
            "--create-parents",
            "--input",
            "/local/in.bin",
        ]),
    )
    .unwrap()
    .unwrap();
    assert!(!wr2.opts.atomic);
    assert_eq!(wr2.opts.mode, Some(0o600));
    assert!(wr2.opts.create_parents);
    assert_eq!(wr2.input.as_deref(), Some("/local/in.bin"));

    let mut g3 = GlobalOpts::default();
    let rd = parse_read_args(
        &mut g3,
        &args(&[
            "job-0000000000000001",
            "/tmp/in.bin",
            "--offset",
            "16",
            "--max-bytes",
            "64",
            "--output",
            "/local/out.bin",
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(rd.opts.offset, Some(16));
    assert_eq!(rd.opts.max_bytes, Some(64));
    assert_eq!(rd.output.as_deref(), Some("/local/out.bin"));

    let mut g4 = GlobalOpts::default();
    let mk = parse_mkdir_args(
        &mut g4,
        &args(&[
            "job-0000000000000001",
            "/a/b",
            "--parents",
            "--mode",
            "0750",
        ]),
    )
    .unwrap()
    .unwrap();
    assert!(mk.req.parents);
    assert_eq!(mk.req.mode, Some(0o750));

    let mut g5 = GlobalOpts::default();
    let mv = parse_mv_args(
        &mut g5,
        &args(&["job-0000000000000001", "/a", "/b", "--replace"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(mv.req.src, "/a");
    assert_eq!(mv.req.dst, "/b");
    assert!(mv.req.replace);

    let mut g6 = GlobalOpts::default();
    let rm = parse_rm_args(
        &mut g6,
        &args(&["job-0000000000000001", "/a", "--recursive", "--force"]),
    )
    .unwrap()
    .unwrap();
    assert!(rm.opts.recursive);
    assert!(rm.opts.force);

    let mut g7 = GlobalOpts::default();
    let w = parse_watch_args(
        &mut g7,
        &args(&["job-0000000000000001", "/w", "--recursive"]),
    )
    .unwrap()
    .unwrap();
    assert!(w.opts.recursive);
}
