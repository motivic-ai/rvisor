use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::time::Duration;

fn main() {
    let addr = SocketAddr::from_abstract_name(b"restore-listener").unwrap();
    let listener = UnixListener::bind_addr(&addr).unwrap();
    let master = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ptmx")
        .unwrap();
    println!("LISTENING");
    wait_for_event("resumed 1");
    drop(master);
    println!("MASTER CLOSED");
    wait_for_event("maintenance 1");
    assert_eq!(
        listener.local_addr().unwrap().as_abstract_name(),
        addr.as_abstract_name()
    );
    drop(listener);
    if let Err(err) = UnixListener::bind_addr(&addr) {
        println!("rebind failed: {err}");
        std::process::exit(err.raw_os_error().unwrap());
    }
}

fn wait_for_event(event: &str) {
    while !fs::read_to_string("/run/rvisor/events")
        .unwrap()
        .contains(event)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
}
