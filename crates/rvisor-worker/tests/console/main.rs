#![forbid(unsafe_code)]

//! Job consoles end to end: the real `rvisor-worker` binary with a stand-in warden whose
//! "guest" is a small loop over its stdin and stdout, driven over the worker's `--listen`
//! socket and through the real `rvisor-infra-api`.

mod api_console;
mod harness;
mod worker_console;

#[test]
fn console_warden_helper() {
    harness::console_warden_helper();
}
