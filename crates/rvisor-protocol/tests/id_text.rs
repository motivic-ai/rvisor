#![forbid(unsafe_code)]

use rvisor_protocol::{
    IdTextError, JobId, WORKER_ID_TEXT_LEN, WORKER_ID_TEXT_PREFIX, WorkerId, WorkerIdText,
    format_worker_id, pack_shard_id, parse_worker_id,
};

const VECTORS: &str = include_str!("data/id_text_vectors.txt");

#[test]
fn vector_file_roundtrips_and_rejects_every_case() {
    let mut job_count = 0usize;
    let mut worker_count = 0usize;
    let mut bad_job_count = 0usize;
    let mut bad_worker_count = 0usize;
    let mut saw_leading_space_job = false;
    let mut saw_trailing_space_job = false;
    let mut saw_leading_space_worker = false;
    let mut saw_trailing_space_worker = false;

    for (line_no, raw_line) in VECTORS.lines().enumerate() {
        let line_no = line_no + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (tag, rest) = line
            .split_once(' ')
            .unwrap_or_else(|| panic!("line {line_no}: missing space after tag: {line:?}"));
        match tag {
            "job" => {
                let parts: Vec<&str> = rest.split(' ').collect();
                assert_eq!(
                    parts.len(),
                    3,
                    "line {line_no}: expected `job <shard> <sequence> <text>`"
                );
                let shard: u16 = parts[0]
                    .parse()
                    .unwrap_or_else(|e| panic!("line {line_no}: bad shard: {e}"));
                let sequence: u64 = parts[1]
                    .parse()
                    .unwrap_or_else(|e| panic!("line {line_no}: bad sequence: {e}"));
                let text = parts[2];
                let id = JobId::new(shard, sequence);
                assert_eq!(text.len(), JobId::TEXT_LEN, "line {line_no}");
                assert_eq!(format!("{id}"), text, "line {line_no}: format mismatch");
                assert_eq!(
                    text.parse::<JobId>(),
                    Ok(id),
                    "line {line_no}: parse mismatch"
                );
                job_count += 1;
            }
            "worker" => {
                let parts: Vec<&str> = rest.split(' ').collect();
                assert_eq!(
                    parts.len(),
                    2,
                    "line {line_no}: expected `worker <id> <text>`"
                );
                let worker_id: WorkerId = parts[0]
                    .parse()
                    .unwrap_or_else(|e| panic!("line {line_no}: bad worker id: {e}"));
                let text = parts[1];
                let formatted = format_worker_id(worker_id);
                assert_eq!(text.len(), WORKER_ID_TEXT_LEN, "line {line_no}");
                assert_eq!(formatted.as_str(), text, "line {line_no}: as_str mismatch");
                assert_eq!(
                    format!("{formatted}"),
                    text,
                    "line {line_no}: Display mismatch"
                );
                assert_eq!(
                    parse_worker_id(text),
                    Ok(worker_id),
                    "line {line_no}: parse mismatch"
                );
                worker_count += 1;
            }
            "bad-job" => {
                if rest.starts_with(' ') {
                    saw_leading_space_job = true;
                }
                if rest.ends_with(' ') {
                    saw_trailing_space_job = true;
                }
                assert!(
                    rest.parse::<JobId>().is_err(),
                    "line {line_no}: expected bad-job {rest:?} to be refused"
                );
                bad_job_count += 1;
            }
            "bad-worker" => {
                if rest.starts_with(' ') {
                    saw_leading_space_worker = true;
                }
                if rest.ends_with(' ') {
                    saw_trailing_space_worker = true;
                }
                assert!(
                    parse_worker_id(rest).is_err(),
                    "line {line_no}: expected bad-worker {rest:?} to be refused"
                );
                bad_worker_count += 1;
            }
            other => panic!("line {line_no}: unknown vector tag {other:?}"),
        }
    }

    assert!(
        job_count >= 16,
        "expected at least 16 job vectors, got {job_count}"
    );
    assert!(
        worker_count >= 6,
        "expected at least 6 worker vectors, got {worker_count}"
    );
    assert!(
        bad_job_count >= 15,
        "expected at least 15 bad-job vectors, got {bad_job_count}"
    );
    assert!(
        bad_worker_count >= 14,
        "expected at least 14 bad-worker vectors, got {bad_worker_count}"
    );
    assert!(
        saw_leading_space_job,
        "vector file must include leading-space bad-job"
    );
    assert!(
        saw_trailing_space_job,
        "vector file must include trailing-space bad-job"
    );
    assert!(
        saw_leading_space_worker,
        "vector file must include leading-space bad-worker"
    );
    assert!(
        saw_trailing_space_worker,
        "vector file must include trailing-space bad-worker"
    );
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[test]
fn pseudorandom_full_width_job_and_worker_ids_roundtrip() {
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
    for _ in 0..4096 {
        let shard = (rng.next_u64() >> 48) as u16;
        let sequence = rng.next_u64();
        let job = JobId::new(shard, sequence);
        let text = format!("{job}");
        assert_eq!(text.len(), JobId::TEXT_LEN);
        assert!(text.starts_with(JobId::TEXT_PREFIX));
        assert_eq!(text.parse::<JobId>(), Ok(job));

        let worker: WorkerId = rng.next_u64();
        let wtext = format_worker_id(worker);
        assert_eq!(wtext.as_str().len(), WORKER_ID_TEXT_LEN);
        assert!(wtext.as_str().starts_with(WORKER_ID_TEXT_PREFIX));
        let first_body = wtext.as_str().as_bytes()[WORKER_ID_TEXT_PREFIX.len()];
        assert!(
            matches!(first_body, b'0'..=b'9' | b'a'..=b'f'),
            "worker first base32 char must be in 0..=f, got {:?}",
            first_body as char
        );
        assert_eq!(parse_worker_id(wtext.as_str()), Ok(worker));
    }
}

#[test]
fn text_sort_order_matches_numeric_order() {
    let mut jobs = vec![
        JobId::ZERO,
        JobId::new(0, 1),
        JobId::new(0, 31),
        JobId::new(0, 32),
        JobId::new(0, 400),
        JobId::new(0, u64::MAX),
        JobId::new(1, 0),
        JobId::new(pack_shard_id(1, 0).unwrap(), 0),
        JobId::new(pack_shard_id(5, 17).unwrap(), 123_456_789),
        JobId::new(pack_shard_id(63, 1023).unwrap(), u64::MAX - 1),
        JobId::new(u16::MAX, u64::MAX),
    ];
    let mut rng = XorShift64(0xD1B5_4A32_D192_ED03);
    for _ in 0..512 {
        jobs.push(JobId::new((rng.next_u64() >> 48) as u16, rng.next_u64()));
    }
    jobs.sort();
    jobs.dedup();
    let job_texts: Vec<String> = jobs.iter().map(|id| format!("{id}")).collect();
    for pair in job_texts.windows(2) {
        assert!(
            pair[0] < pair[1],
            "expected text order {} < {}",
            pair[0],
            pair[1]
        );
    }

    let mut workers = vec![
        0u64,
        1,
        31,
        32,
        400,
        (1u64 << 60) - 1,
        1u64 << 60,
        (1u64 << 63) - 1,
        1u64 << 63,
        u64::MAX - 1,
        u64::MAX,
    ];
    for _ in 0..512 {
        workers.push(rng.next_u64());
    }
    workers.sort_unstable();
    workers.dedup();
    let worker_texts: Vec<WorkerIdText> = workers.iter().copied().map(format_worker_id).collect();
    for pair in worker_texts.windows(2) {
        assert!(
            pair[0].as_str() < pair[1].as_str(),
            "expected worker text order {} < {}",
            pair[0],
            pair[1]
        );
        assert!(pair[0] < pair[1]);
    }
}

#[test]
fn wrong_kind_and_error_variants_match_contract_without_echoing_input() {
    let err = "worker-0000000000000".parse::<JobId>().unwrap_err();
    assert_eq!(
        err,
        IdTextError::WrongKind {
            expected: "job",
            found: "worker",
        }
    );
    assert_eq!(
        err.to_string(),
        "expected a job id (job-\u{2026}), got a worker id"
    );

    let err = parse_worker_id("job-00000000000000cg").unwrap_err();
    assert_eq!(
        err,
        IdTextError::WrongKind {
            expected: "worker",
            found: "job",
        }
    );
    assert_eq!(
        err.to_string(),
        "expected a worker id (worker-\u{2026}), got a job id"
    );

    // Wrong kind is reported even when the rest of the string has the wrong length.
    assert_eq!(
        "worker-short".parse::<JobId>(),
        Err(IdTextError::WrongKind {
            expected: "job",
            found: "worker",
        })
    );
    assert_eq!(
        parse_worker_id("job-short"),
        Err(IdTextError::WrongKind {
            expected: "worker",
            found: "job",
        })
    );

    // Missing prefix
    assert_eq!(
        "".parse::<JobId>(),
        Err(IdTextError::MissingPrefix { expected: "job-" })
    );
    assert_eq!(
        "0:400".parse::<JobId>(),
        Err(IdTextError::MissingPrefix { expected: "job-" })
    );
    assert_eq!(
        parse_worker_id("42"),
        Err(IdTextError::MissingPrefix {
            expected: "worker-",
        })
    );

    // Length
    assert_eq!(
        "job-00000000000000c".parse::<JobId>(),
        Err(IdTextError::Length {
            expected: JobId::TEXT_LEN,
            found: 19,
        })
    );
    assert_eq!(
        "job-00000000000000cg0".parse::<JobId>(),
        Err(IdTextError::Length {
            expected: JobId::TEXT_LEN,
            found: 21,
        })
    );
    assert_eq!(
        parse_worker_id("worker-000000000000"),
        Err(IdTextError::Length {
            expected: WORKER_ID_TEXT_LEN,
            found: 19,
        })
    );
    assert_eq!(
        parse_worker_id("worker-00000000000000"),
        Err(IdTextError::Length {
            expected: WORKER_ID_TEXT_LEN,
            found: 21,
        })
    );

    // Character index (0-based byte offset in the full input string)
    assert_eq!(
        "job-00000000000000cG".parse::<JobId>(),
        Err(IdTextError::Character { index: 19 })
    );
    assert_eq!(
        "job-i000000000000000".parse::<JobId>(),
        Err(IdTextError::Character { index: 4 })
    );
    assert_eq!(
        parse_worker_id("worker-G000000000000"),
        Err(IdTextError::Character { index: 7 })
    );
    assert_eq!(
        parse_worker_id("worker-000000000000u"),
        Err(IdTextError::Character { index: 19 })
    );
    // Multi-byte UTF-8 that happens to be 20 bytes total fails cleanly at its first non-ASCII byte.
    assert_eq!(
        "job-00000000000000\u{00e9}".parse::<JobId>(),
        Err(IdTextError::Character { index: 18 })
    );

    // Worker overflow: first char '0'..='f' succeeds, 'g'..='z' returns Overflow.
    for ch in "0123456789abcdef".chars() {
        let candidate = format!("worker-{ch}000000000000");
        assert!(
            parse_worker_id(&candidate).is_ok(),
            "expected {candidate} to succeed"
        );
    }
    for ch in "ghjkmnpqrstvwxyz".chars() {
        let candidate = format!("worker-{ch}000000000000");
        assert_eq!(
            parse_worker_id(&candidate),
            Err(IdTextError::Overflow),
            "expected {candidate} to overflow"
        );
    }

    // Error messages never echo rejected input bytes.
    let marker = "SECRET_TOKEN_XYZ";
    for bad in [
        marker.to_owned(),
        format!("job-{marker}"),
        format!("worker-{marker}"),
        format!("job-0000{marker}"),
    ] {
        let job_msg = bad.parse::<JobId>().unwrap_err().to_string();
        assert!(
            !job_msg.contains("SECRET") && !job_msg.contains("XYZ"),
            "job error echoed input: {job_msg}"
        );
        let worker_msg = parse_worker_id(&bad).unwrap_err().to_string();
        assert!(
            !worker_msg.contains("SECRET") && !worker_msg.contains("XYZ"),
            "worker error echoed input: {worker_msg}"
        );
    }
}

#[test]
fn display_length_padding_zero_debug_and_wire_order_are_distinct() {
    assert_eq!(JobId::TEXT_LEN, 20);
    assert_eq!(JobId::TEXT_PREFIX, "job-");
    assert_eq!(WORKER_ID_TEXT_LEN, 20);
    assert_eq!(WORKER_ID_TEXT_PREFIX, "worker-");
    assert_eq!(WorkerIdText::LEN, 20);
    assert_eq!(WorkerIdText::PREFIX, "worker-");

    // ZERO formats and parses like any other id.
    let zero_text = format!("{}", JobId::ZERO);
    assert_eq!(zero_text, "job-0000000000000000");
    assert_eq!(zero_text.len(), JobId::TEXT_LEN);
    assert_eq!(zero_text.parse::<JobId>(), Ok(JobId::ZERO));

    // Debug format is unchanged.
    let id = JobId::new(0, 400);
    assert_eq!(format!("{id:?}"), "JobId { shard: 0, sequence: 400 }");

    // Display delegates to Formatter::pad on the finished 20-byte ASCII buffer,
    // so width/alignment padding behaves identically to `&str`.
    assert_eq!(format!("{id}"), "job-00000000000000cg");
    assert_eq!(format!("{id}").len(), JobId::TEXT_LEN);
    assert_eq!(
        format!("{id:>24}"),
        format!("{:>24}", "job-00000000000000cg")
    );
    assert_eq!(
        format!("{id:<24}"),
        format!("{:<24}", "job-00000000000000cg")
    );

    let worker = format_worker_id(400);
    assert_eq!(worker.as_ref(), "worker-00000000000cg");
    assert_eq!(format!("{worker}").len(), WORKER_ID_TEXT_LEN);
    assert_eq!(
        format!("{worker:>24}"),
        format!("{:>24}", "worker-00000000000cg")
    );
    assert_eq!(
        format!("{worker:<24}"),
        format!("{:<24}", "worker-00000000000cg")
    );

    // Binary wire order remains little-endian and unchanged.
    let sample = JobId::new(0x0123, 0x4567_89ab_cdef_1032);
    assert_eq!(
        sample.to_le_bytes(),
        [0x23, 0x01, 0x32, 0x10, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45]
    );
    assert_eq!(format!("{sample}"), "job-04hmasw9nf6yy41j");
}
