use super::*;
use std::env;
use std::sync::atomic::AtomicU64;

#[test]
fn write_manifest_atomic_merges_existing_targets_on_filtered_build() {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let dir = env::temp_dir().join(format!(
        "rvisor-manifest-merge-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("manifest.json");

    let make_report = |name: &str| BuildReport {
        arch: Arch::X86_64,
        compiler: "g++".into(),
        out_dir: dir.clone(),
        cache_dir: dir.clone(),
        deps_elapsed_ms: 0,
        util_elapsed_ms: 0,
        libs_elapsed_ms: 0,
        targets_elapsed_ms: 1,
        total_elapsed_ms: 1,
        outcomes: vec![TargetBuildOutcome {
            name: name.into(),
            is_helper: false,
            tier: Some(Tier::G1Adjacent),
            categories: Vec::new(),
            status: BuildStatus::Built,
            duration_ms: 1,
            binary_size_bytes: Some(1234),
            verified_static: true,
            error: None,
        }],
    };

    write_manifest_atomic(&manifest, &make_report("brk_test"), false).unwrap();
    write_manifest_atomic(&manifest, &make_report("mmap_test"), true).unwrap();

    let parsed = crate::json::parse(&fs::read_to_string(&manifest).unwrap()).unwrap();
    let names: Vec<&str> = parsed
        .get("targets")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|v| v.get("name").and_then(JsonValue::as_str))
        .collect();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(names, vec!["brk_test", "mmap_test"]);
}
