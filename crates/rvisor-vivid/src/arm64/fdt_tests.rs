use super::*;
use test_reader::parse_fdt;

#[test]
fn round_trip_all_property_kinds_nesting_padding_and_dedup() {
    let mut w = FdtWriter::new(4096);
    w.begin_node("").expect("root");
    w.prop_u32("#address-cells", 2).expect("address-cells");
    w.prop_u64("u64-prop", 0x0102_0304_0506_0708)
        .expect("u64-prop");
    w.prop_cells("cells-prop", &[1, 0xdead_beef, 3])
        .expect("cells-prop");
    w.prop_str("str-prop", "abc").expect("str-prop (0 pad)");
    w.prop_str("str-pad1", "ab").expect("str-pad1 (1 pad)");
    w.prop_str("str-pad2", "a").expect("str-pad2 (2 pad)");
    w.prop_str("str-pad3", "").expect("str-pad3 (3 pad)");
    w.prop_str_list("compatible", &["first,one", "second,two"])
        .expect("compatible");
    w.prop_empty("flag").expect("flag");
    w.prop_bytes("raw-1", &[0xaa]).expect("raw-1");
    w.prop_bytes("raw-2", &[0xbb, 0xcc]).expect("raw-2");
    w.prop_bytes("raw-3", &[0xdd, 0xee, 0xff]).expect("raw-3");
    w.prop_bytes("raw-4", &[1, 2, 3, 4]).expect("raw-4");

    // Nested child reusing property names ("compatible", "flag") to exercise string dedup,
    // plus node names of lengths 1, 2, 3, 4 to exercise all 4 padding alignments.
    w.begin_node("a").expect("child a");
    w.prop_str("compatible", "child,a").expect("child compat");
    w.prop_empty("flag").expect("child flag");
    w.begin_node("ab").expect("grandchild ab");
    w.prop_u32("val", 42).expect("val");
    w.end_node().expect("end ab");
    w.begin_node("abc").expect("grandchild abc");
    w.end_node().expect("end abc");
    w.begin_node("abcd").expect("grandchild abcd");
    w.end_node().expect("end abcd");
    w.end_node().expect("end a");

    w.end_node().expect("end root");
    let blob = w.finish(0x102).expect("finish");

    let parsed = parse_fdt(&blob);
    assert_eq!(parsed.header.magic, 0xd00d_feed);
    assert_eq!(parsed.header.version, 17);
    assert_eq!(parsed.header.last_comp_version, 16);
    assert_eq!(parsed.header.boot_cpuid_phys, 0x102);
    assert_eq!(parsed.header.off_mem_rsvmap, 40);
    assert_eq!(parsed.header.off_dt_struct, 56);
    assert_eq!(
        parsed.header.off_dt_strings,
        parsed.header.off_dt_struct + parsed.header.size_dt_struct
    );
    assert_eq!(
        parsed.header.totalsize,
        parsed.header.off_dt_strings + parsed.header.size_dt_strings
    );
    assert!(parsed.rsvmap.is_empty());

    let root = &parsed.root;
    assert_eq!(root.name, "");
    assert_eq!(root.prop_u32("#address-cells"), Some(2));
    assert_eq!(root.prop_u64("u64-prop"), Some(0x0102_0304_0506_0708));
    assert_eq!(root.prop_cells("cells-prop"), Some(vec![1, 0xdead_beef, 3]));
    assert_eq!(root.prop_str("str-prop"), Some("abc"));
    assert_eq!(root.prop_str("str-pad1"), Some("ab"));
    assert_eq!(root.prop_str("str-pad2"), Some("a"));
    assert_eq!(root.prop_str("str-pad3"), Some(""));
    assert_eq!(
        root.prop_str_list("compatible"),
        Some(vec!["first,one", "second,two"])
    );
    assert!(root.has_empty_prop("flag"));
    assert_eq!(root.prop("raw-1"), Some(&[0xaa][..]));
    assert_eq!(root.prop("raw-2"), Some(&[0xbb, 0xcc][..]));
    assert_eq!(root.prop("raw-3"), Some(&[0xdd, 0xee, 0xff][..]));
    assert_eq!(root.prop("raw-4"), Some(&[1, 2, 3, 4][..]));

    let a = root.child("a").expect("child a");
    assert_eq!(a.prop_str("compatible"), Some("child,a"));
    assert!(a.has_empty_prop("flag"));
    assert_eq!(a.child_names(), vec!["ab", "abc", "abcd"]);
    assert_eq!(a.child("ab").expect("ab").prop_u32("val"), Some(42));

    // Verify property names are deduplicated in the strings block.
    let strings: Vec<&str> = parsed
        .strings_block
        .strip_suffix(&[0])
        .expect("trailing nul")
        .split(|&b| b == 0)
        .map(|s| core::str::from_utf8(s).expect("utf8"))
        .collect();
    assert_eq!(strings.iter().filter(|&&s| s == "compatible").count(), 1);
    assert_eq!(strings.iter().filter(|&&s| s == "flag").count(), 1);
}

#[test]
fn misuses_return_errors_without_panicking() {
    // finish without root.
    assert_eq!(FdtWriter::new(1024).finish(0), Err(Error::FdtMissingRoot));

    // end_node without an open node.
    assert_eq!(FdtWriter::new(1024).end_node(), Err(Error::FdtNoOpenNode));

    // property without an open node.
    assert_eq!(
        FdtWriter::new(1024).prop_empty("flag"),
        Err(Error::FdtNoOpenNode)
    );

    // non-empty root name.
    assert_eq!(
        FdtWriter::new(1024).begin_node("root"),
        Err(Error::FdtInvalidName)
    );

    // invalid child node names: empty, NUL, slash.
    let mut w = FdtWriter::new(1024);
    w.begin_node("").expect("root");
    assert_eq!(w.begin_node(""), Err(Error::FdtInvalidName));
    assert_eq!(w.begin_node("bad\0name"), Err(Error::FdtInvalidName));
    assert_eq!(w.begin_node("bad/name"), Err(Error::FdtInvalidName));

    // invalid property names: empty, NUL, slash.
    assert_eq!(w.prop_empty(""), Err(Error::FdtInvalidName));
    assert_eq!(w.prop_empty("bad\0prop"), Err(Error::FdtInvalidName));
    assert_eq!(w.prop_empty("bad/prop"), Err(Error::FdtInvalidName));

    // interior NUL in string property values.
    assert_eq!(
        w.prop_str("bootargs", "a\0b"),
        Err(Error::FdtStringContainsNul)
    );
    assert_eq!(
        w.prop_str_list("compatible", &["ok", "bad\0val"]),
        Err(Error::FdtStringContainsNul)
    );

    // property after a child node of the same parent.
    w.begin_node("child").expect("child");
    w.end_node().expect("end child");
    assert_eq!(w.prop_u32("late", 1), Err(Error::FdtPropertyAfterChild));

    // finish with unclosed node.
    assert_eq!(w.finish(0), Err(Error::FdtUnclosedNode));

    // second root node and extra end_node after root is closed.
    let mut closed = FdtWriter::new(1024);
    closed.begin_node("").expect("root");
    closed.end_node().expect("end root");
    assert_eq!(closed.begin_node(""), Err(Error::FdtMultipleRoots));
    assert_eq!(closed.end_node(), Err(Error::FdtNoOpenNode));
    assert_eq!(closed.prop_empty("after"), Err(Error::FdtNoOpenNode));
}

#[test]
fn enforces_max_size_cap() {
    // Minimal valid FDT is 40 (hdr) + 16 (rsvmap) + 16 (BEGIN "" + END_NODE + END) = 72 bytes.
    let mut exact = FdtWriter::new(72);
    exact.begin_node("").expect("root");
    exact.end_node().expect("end root");
    let blob = exact.finish(0).expect("exact fit");
    assert_eq!(blob.len(), 72);

    let mut too_small = FdtWriter::new(71);
    too_small.begin_node("").expect("root fits before end_node");
    assert_eq!(
        too_small.end_node(),
        Err(Error::FdtTooLarge { size: 72, max: 71 })
    );

    // Property pushing over cap fails cleanly without corrupting writer state.
    let mut prop_cap = FdtWriter::new(80);
    prop_cap.begin_node("").expect("root");
    assert!(matches!(
        prop_cap.prop_bytes("big", &[0u8; 32]),
        Err(Error::FdtTooLarge { max: 80, .. })
    ));
    prop_cap.end_node().expect("end root still works");
    let blob = prop_cap.finish(0).expect("finish after rejected prop");
    assert_eq!(blob.len(), 72);

    // A rejected child leaves the parent able to take properties.
    let mut child_cap = FdtWriter::new(100);
    child_cap.begin_node("").expect("root");
    assert!(matches!(
        child_cap.begin_node("a-child-name-too-long-for-the-cap"),
        Err(Error::FdtTooLarge { max: 100, .. })
    ));
    child_cap
        .prop_empty("p")
        .expect("property after rejected child");
    child_cap.end_node().expect("end root");
    let blob = child_cap.finish(0).expect("finish after rejected child");
    assert_eq!(blob.len(), 86);
}

pub(crate) mod test_reader {
    //! Independent DTB v17 reader used by `fdt` and `boot` unit tests.

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) struct FdtHeader {
        pub magic: u32,
        pub totalsize: u32,
        pub off_dt_struct: u32,
        pub off_dt_strings: u32,
        pub off_mem_rsvmap: u32,
        pub version: u32,
        pub last_comp_version: u32,
        pub boot_cpuid_phys: u32,
        pub size_dt_strings: u32,
        pub size_dt_struct: u32,
    }

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) struct ParsedNode {
        pub name: String,
        pub props: Vec<(String, Vec<u8>)>,
        pub children: Vec<ParsedNode>,
    }

    impl ParsedNode {
        pub(crate) fn child(&self, name: &str) -> Option<&ParsedNode> {
            self.children.iter().find(|c| c.name == name)
        }

        pub(crate) fn child_names(&self) -> Vec<&str> {
            self.children.iter().map(|c| c.name.as_str()).collect()
        }

        pub(crate) fn prop(&self, name: &str) -> Option<&[u8]> {
            self.props
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_slice())
        }

        pub(crate) fn has_empty_prop(&self, name: &str) -> bool {
            self.prop(name).is_some_and(|v| v.is_empty())
        }

        pub(crate) fn prop_u32(&self, name: &str) -> Option<u32> {
            let bytes = self.prop(name)?;
            let arr: [u8; 4] = bytes.try_into().ok()?;
            Some(u32::from_be_bytes(arr))
        }

        pub(crate) fn prop_u64(&self, name: &str) -> Option<u64> {
            let bytes = self.prop(name)?;
            let arr: [u8; 8] = bytes.try_into().ok()?;
            Some(u64::from_be_bytes(arr))
        }

        pub(crate) fn prop_cells(&self, name: &str) -> Option<Vec<u32>> {
            let bytes = self.prop(name)?;
            let (chunks, remainder) = bytes.as_chunks::<4>();
            if !remainder.is_empty() {
                return None;
            }
            Some(chunks.iter().map(|&c| u32::from_be_bytes(c)).collect())
        }

        pub(crate) fn prop_str(&self, name: &str) -> Option<&str> {
            let bytes = self.prop(name)?;
            let body = bytes.strip_suffix(&[0])?;
            assert!(!body.contains(&0), "unexpected interior NUL in {name}");
            core::str::from_utf8(body).ok()
        }

        pub(crate) fn prop_str_list(&self, name: &str) -> Option<Vec<&str>> {
            let bytes = self.prop(name)?;
            if bytes.is_empty() {
                return Some(Vec::new());
            }
            let body = bytes.strip_suffix(&[0])?;
            body.split(|&b| b == 0)
                .map(|s| core::str::from_utf8(s).ok())
                .collect()
        }
    }

    #[derive(Debug)]
    pub(crate) struct ParsedFdt {
        pub header: FdtHeader,
        pub rsvmap: Vec<(u64, u64)>,
        pub root: ParsedNode,
        pub strings_block: Vec<u8>,
    }

    fn read_u32_be(buf: &[u8], off: usize) -> u32 {
        u32::from_be_bytes(buf[off..off + 4].try_into().expect("u32 bounds"))
    }

    fn read_u64_be(buf: &[u8], off: usize) -> u64 {
        u64::from_be_bytes(buf[off..off + 8].try_into().expect("u64 bounds"))
    }

    fn read_cstr(buf: &[u8], off: usize) -> (&str, usize) {
        let rest = &buf[off..];
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .expect("missing NUL terminator");
        let s = core::str::from_utf8(&rest[..nul]).expect("utf8 string");
        (s, nul + 1)
    }

    pub(crate) fn parse_fdt(blob: &[u8]) -> ParsedFdt {
        assert!(blob.len() >= 40, "DTB shorter than 40-byte header");
        let header = FdtHeader {
            magic: read_u32_be(blob, 0),
            totalsize: read_u32_be(blob, 4),
            off_dt_struct: read_u32_be(blob, 8),
            off_dt_strings: read_u32_be(blob, 12),
            off_mem_rsvmap: read_u32_be(blob, 16),
            version: read_u32_be(blob, 20),
            last_comp_version: read_u32_be(blob, 24),
            boot_cpuid_phys: read_u32_be(blob, 28),
            size_dt_strings: read_u32_be(blob, 32),
            size_dt_struct: read_u32_be(blob, 36),
        };

        assert_eq!(header.magic, 0xd00d_feed);
        assert_eq!(header.version, 17);
        assert_eq!(header.last_comp_version, 16);
        assert_eq!(header.totalsize as usize, blob.len());
        assert_eq!(header.off_mem_rsvmap % 8, 0);
        assert_eq!(header.off_dt_struct % 4, 0);
        assert_eq!(header.size_dt_struct % 4, 0);

        let mut rsvmap = Vec::new();
        let mut rsv_off = header.off_mem_rsvmap as usize;
        loop {
            let addr = read_u64_be(blob, rsv_off);
            let size = read_u64_be(blob, rsv_off + 8);
            rsv_off += 16;
            if addr == 0 && size == 0 {
                break;
            }
            rsvmap.push((addr, size));
        }

        let struct_start = header.off_dt_struct as usize;
        let struct_end = struct_start + header.size_dt_struct as usize;
        let struct_block = &blob[struct_start..struct_end];

        let strings_start = header.off_dt_strings as usize;
        let strings_end = strings_start + header.size_dt_strings as usize;
        let strings_block = &blob[strings_start..strings_end];

        let mut cursor = 0usize;
        let mut stack: Vec<ParsedNode> = Vec::new();
        let mut root: Option<ParsedNode> = None;

        loop {
            assert_eq!(cursor % 4, 0, "unaligned token offset {cursor}");
            let token = read_u32_be(struct_block, cursor);
            cursor += 4;
            match token {
                1 => {
                    // FDT_BEGIN_NODE
                    let (name, len_with_nul) = read_cstr(struct_block, cursor);
                    let pad = (4 - (len_with_nul % 4)) % 4;
                    assert!(
                        struct_block[cursor + len_with_nul..cursor + len_with_nul + pad]
                            .iter()
                            .all(|&b| b == 0),
                        "non-zero node name padding"
                    );
                    cursor += len_with_nul + pad;
                    stack.push(ParsedNode {
                        name: name.to_owned(),
                        props: Vec::new(),
                        children: Vec::new(),
                    });
                }
                2 => {
                    // FDT_END_NODE
                    let node = stack.pop().expect("FDT_END_NODE with empty stack");
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        assert!(root.is_none(), "multiple root nodes");
                        root = Some(node);
                    }
                }
                3 => {
                    // FDT_PROP
                    let val_len = read_u32_be(struct_block, cursor) as usize;
                    let nameoff = read_u32_be(struct_block, cursor + 4) as usize;
                    cursor += 8;
                    let val = struct_block[cursor..cursor + val_len].to_vec();
                    let pad = (4 - (val_len % 4)) % 4;
                    assert!(
                        struct_block[cursor + val_len..cursor + val_len + pad]
                            .iter()
                            .all(|&b| b == 0),
                        "non-zero property value padding"
                    );
                    cursor += val_len + pad;
                    let (prop_name, _) = read_cstr(strings_block, nameoff);
                    let cur = stack.last_mut().expect("FDT_PROP outside node");
                    assert!(
                        cur.children.is_empty(),
                        "FDT_PROP appeared after child node"
                    );
                    cur.props.push((prop_name.to_owned(), val));
                }
                4 => {
                    // FDT_NOP
                }
                9 => {
                    // FDT_END
                    assert!(stack.is_empty(), "unclosed nodes at FDT_END");
                    assert_eq!(cursor, struct_block.len(), "trailing bytes after FDT_END");
                    break;
                }
                other => panic!("unknown FDT token {other}"),
            }
        }

        ParsedFdt {
            header,
            rsvmap,
            root: root.expect("missing root node"),
            strings_block: strings_block.to_vec(),
        }
    }
}
