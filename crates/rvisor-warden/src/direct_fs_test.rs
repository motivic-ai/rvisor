use super::*;

#[test]
fn closed_teardown_gate_returns_esrch() {
    let fs = SandboxDirectFs::new(
        Weak::new(),
        QuiescenceDomain::new(),
        Arc::new(RwLock::new(false)),
        DacCred::ROOT,
    );
    assert_eq!(fs.stat("/", DirectFsOptions::default()), Err(Errno::ESRCH));
    assert_eq!(fs.ls("/", DirectFsOptions::default()), Err(Errno::ESRCH));
    assert_eq!(
        fs.read_all("/etc/hosts", 64, DirectFsOptions::default()),
        Err(Errno::ESRCH)
    );
    assert_eq!(
        fs.watch("/", DirectWatchOptions::default()).err(),
        Some(Errno::ESRCH)
    );
}

#[test]
fn dropped_kernel_returns_esrch() {
    let fs = SandboxDirectFs::new(
        Weak::new(),
        QuiescenceDomain::new(),
        Arc::new(RwLock::new(true)),
        DacCred::ROOT,
    );
    assert_eq!(fs.stat("/", DirectFsOptions::default()), Err(Errno::ESRCH));
}

#[test]
fn write_locked_teardown_gate_returns_ebusy() {
    let gate = Arc::new(RwLock::new(true));
    let _write = gate.write().unwrap();
    let fs = SandboxDirectFs::new(
        Weak::new(),
        QuiescenceDomain::new(),
        Arc::clone(&gate),
        DacCred::ROOT,
    );
    assert_eq!(fs.stat("/", DirectFsOptions::default()), Err(Errno::EBUSY));
}
