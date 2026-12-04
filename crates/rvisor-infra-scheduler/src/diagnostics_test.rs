use super::*;
use std::io::Write;

#[test]
fn renewal_stall_failed_write_preserves_drops_for_next_line() {
    let (diagnostics, rx) = Diagnostics::channel();
    diagnostics.dropped.store(2, Ordering::Relaxed);
    for line in ["first", "next", "last"] {
        diagnostics.send(line.into());
    }
    diagnostics.stop();
    let mut attempts = Vec::new();
    write_lines(rx, &diagnostics.dropped, |line| {
        attempts.push(line.to_string());
        if attempts.len() == 1 {
            Err(io::Error::other("sink failed"))
        } else {
            Ok(())
        }
    });
    assert_eq!(
        attempts,
        [
            "[2 diagnostic lines dropped] first\n",
            "[2 diagnostic lines dropped] next\n",
            "last\n",
        ]
    );
}

#[test]
fn renewal_stall_drops_reported_once() {
    let (diagnostics, rx) = Diagnostics::channel();
    for _ in 0..CAPACITY {
        diagnostics.send("queued".into());
    }
    diagnostics.send("lost".into());
    diagnostics.send("lost".into());
    for _ in 0..CAPACITY {
        assert_eq!(rx.try_recv().unwrap().as_deref(), Some("queued"));
    }
    diagnostics.send("next".into());
    diagnostics.send("last".into());
    drop(diagnostics.tx);
    let mut output = Vec::new();
    write_lines(rx, &diagnostics.dropped, |line| output.write_fmt(line));
    let text = String::from_utf8(output).unwrap();
    assert_eq!(text, "[2 diagnostic lines dropped] next\nlast\n");
}
