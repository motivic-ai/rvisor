use super::*;
use crate::abi::makedev;
use rvisor_kernel_core::Prot;
use rvisor_kernel_mm::{MappingFlags, MappingKind, NamedVmaInfo, VmaInfo, VmaOrigin};

fn vma(
    start: u64,
    end: u64,
    prot: Prot,
    flags: MappingFlags,
    kind: MappingKind,
    file_offset: u64,
) -> VmaInfo {
    VmaInfo {
        start,
        end,
        prot,
        flags,
        kind,
        file_offset,
        file_content: Handle::INVALID,
    }
}

fn format_one(named: &NamedVmaInfo, deleted: bool) -> String {
    let info = ProcVmaInfo::from_named_vma_info(named, deleted);
    let mut out = Vec::new();
    format_maps_line(&info, &mut out);
    String::from_utf8(out).unwrap()
}

#[test]
fn maps_line_shapes_match_linux() {
    let ro_priv = Prot::READ;
    let rx_priv = Prot::READ.union(Prot::EXEC);
    let rw_priv = Prot::READ.union(Prot::WRITE);
    let rw_shared = MappingFlags::SHARED;
    let priv_flags = MappingFlags::PRIVATE;

    // Regular file with non-zero offset, major:minor, inode.
    let file_orig = Arc::new(VmaOrigin::new(
        "/usr/lib/libfoo.so.1",
        makedev(0x103, 1),
        67965,
        Handle::INVALID,
        Handle::INVALID,
        false,
    ));
    let line = format_one(
        &NamedVmaInfo {
            vma: vma(
                0x7aa926935000,
                0x7aa926936000,
                rx_priv,
                priv_flags,
                MappingKind::File,
                0x1000,
            ),
            origin: Some(Arc::clone(&file_orig)),
        },
        false,
    );
    assert_eq!(
        line,
        "7aa926935000-7aa926936000 r-xp 00001000 103:01 67965                     /usr/lib/libfoo.so.1\n"
    );
    assert_eq!(line.find("/usr/lib/libfoo.so.1"), Some(73));

    // Same file after unlink: appends " (deleted)" without duplicating it.
    let del_line = format_one(
        &NamedVmaInfo {
            vma: vma(
                0x7aa926935000,
                0x7aa926936000,
                ro_priv,
                priv_flags,
                MappingKind::File,
                0,
            ),
            origin: Some(file_orig),
        },
        true,
    );
    assert_eq!(
        del_line,
        "7aa926935000-7aa926936000 r--p 00000000 103:01 67965                     /usr/lib/libfoo.so.1 (deleted)\n"
    );

    // Device node mapping (e.g. /dev/nvidia-uvm) with offset.
    let dev_orig = Arc::new(VmaOrigin::new(
        "/dev/nvidia-uvm",
        makedev(0, 5),
        42,
        Handle::INVALID,
        Handle::INVALID,
        false,
    ));
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7f0000000000,
                    0x7f0000200000,
                    rw_priv,
                    rw_shared,
                    MappingKind::Device,
                    0x20000
                ),
                origin: Some(dev_orig),
            },
            false,
        ),
        "7f0000000000-7f0000200000 rw-s 00020000 00:05 42                         /dev/nvidia-uvm\n"
    );

    // /dev/zero private vs shared.
    let dz_priv = Arc::new(VmaOrigin::new(
        "/dev/zero",
        makedev(0, 5),
        6,
        Handle::INVALID,
        Handle::INVALID,
        false,
    ));
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x10000000,
                    0x10002000,
                    rw_priv,
                    priv_flags,
                    MappingKind::Anonymous,
                    0
                ),
                origin: Some(dz_priv),
            },
            false,
        ),
        "10000000-10002000 rw-p 00000000 00:05 6                                  /dev/zero\n"
    );
    let dz_shared = Arc::new(VmaOrigin::new(
        "/dev/zero",
        makedev(0, 5),
        6,
        Handle::INVALID,
        Handle::INVALID,
        true,
    ));
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x10002000,
                    0x10004000,
                    rw_priv,
                    rw_shared,
                    MappingKind::Anonymous,
                    0
                ),
                origin: Some(dz_shared),
            },
            false,
        ),
        "10002000-10004000 rw-s 00000000 00:05 6                                  /dev/zero (deleted)\n"
    );

    // /dev/shm and memfd.
    let shm = Arc::new(VmaOrigin::new(
        "/dev/shm/ring",
        makedev(0, 26),
        11,
        Handle::INVALID,
        Handle::INVALID,
        false,
    ));
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x20000000,
                    0x20001000,
                    rw_priv,
                    rw_shared,
                    MappingKind::File,
                    0
                ),
                origin: Some(shm),
            },
            false,
        ),
        "20000000-20001000 rw-s 00000000 00:1a 11                                 /dev/shm/ring\n"
    );
    let memfd = Arc::new(VmaOrigin::new(
        "/memfd:jit",
        makedev(0, 1),
        99,
        Handle::INVALID,
        Handle::INVALID,
        true,
    ));
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x20001000,
                    0x20002000,
                    rw_priv,
                    rw_shared,
                    MappingKind::File,
                    0
                ),
                origin: Some(memfd),
            },
            true,
        ),
        "20001000-20002000 rw-s 00000000 00:01 99                                 /memfd:jit (deleted)\n"
    );

    // Pseudo-names: [heap], [stack], [vvar], [vdso].
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x00600000,
                    0x00621000,
                    rw_priv,
                    priv_flags,
                    MappingKind::Brk,
                    0
                ),
                origin: None,
            },
            false,
        ),
        "00600000-00621000 rw-p 00000000 00:00 0                                  [heap]\n"
    );
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7ffffffde000,
                    0x7ffffffff000,
                    rw_priv,
                    priv_flags,
                    MappingKind::Anonymous,
                    0
                ),
                origin: Some(VmaOrigin::stack()),
            },
            false,
        ),
        "7ffffffde000-7ffffffff000 rw-p 00000000 00:00 0                          [stack]\n"
    );
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7ffff7fc0000,
                    0x7ffff7fc4000,
                    ro_priv,
                    priv_flags,
                    MappingKind::Vvar,
                    0
                ),
                origin: None,
            },
            false,
        ),
        "7ffff7fc0000-7ffff7fc4000 r--p 00000000 00:00 0                          [vvar]\n"
    );
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7ffff7fc4000,
                    0x7ffff7fc6000,
                    rx_priv,
                    priv_flags,
                    MappingKind::Vdso,
                    0
                ),
                origin: None,
            },
            false,
        ),
        "7ffff7fc4000-7ffff7fc6000 r-xp 00000000 00:00 0                          [vdso]\n"
    );

    // Trampoline and anonymous mappings have empty names and no trailing spaces.
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7fffff000000,
                    0x7fffff001000,
                    rx_priv,
                    priv_flags,
                    MappingKind::Trampoline,
                    0
                ),
                origin: None,
            },
            false,
        ),
        "7fffff000000-7fffff001000 r-xp 00000000 00:00 0\n"
    );
    assert_eq!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x7f1234000000,
                    0x7f1234010000,
                    rw_priv,
                    priv_flags,
                    MappingKind::Anonymous,
                    0
                ),
                origin: None,
            },
            false,
        ),
        "7f1234000000-7f1234010000 rw-p 00000000 00:00 0\n"
    );

    // Newline in filename is escaped as \012.
    let nl = Arc::new(VmaOrigin::new(
        "/tmp/a\nb",
        makedev(0, 2),
        7,
        Handle::INVALID,
        Handle::INVALID,
        false,
    ));
    assert!(
        format_one(
            &NamedVmaInfo {
                vma: vma(
                    0x30000000,
                    0x30001000,
                    ro_priv,
                    priv_flags,
                    MappingKind::File,
                    0
                ),
                origin: Some(nl),
            },
            false,
        )
        .ends_with(" /tmp/a\\012b\n")
    );
}
