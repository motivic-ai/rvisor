use std::sync::Once;

use rustix::process::{Resource, getrlimit, setrlimit};

/// Raise this process's open-file soft limit to its hard limit, once. A sandbox's shared-memory
/// NIC and pump hold about 14 descriptors, so a test binary that runs many of them needs more
/// than a shell's usual 1,024.
pub fn raise_open_file_limit() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut limit = getrlimit(Resource::Nofile);
        limit.current = limit.maximum;
        let _ = setrlimit(Resource::Nofile, limit);
    });
}
