#![forbid(unsafe_code)]

fn main() {
    std::process::exit(rvisor_worker::main_entry());
}
