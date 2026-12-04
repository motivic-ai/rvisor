#![forbid(unsafe_code)]

//! Automatic cataloging, progressive tiering, and category tagging of gVisor
//! Linux syscall tests from `test/syscalls/linux/BUILD` and test sources.

mod classify;
mod presets;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::Path;

use crate::build_parser::LinuxSyscallBuild;
use crate::elf::Arch;
use crate::json::JsonValue;

pub use self::presets::{Category, Preset, Tier};

use self::classify::{classify_target, load_combined_source};

/// One classified gVisor syscall test binary target.
#[derive(Clone, Debug)]
pub struct TestEntry {
    pub name: String,
    pub tier: Tier,
    pub categories: Vec<Category>,
    pub srcs: Vec<String>,
    pub local_libs: Vec<String>,
    pub data_deps: Vec<String>,
    pub arch_specific: bool,
    pub supported_arches: Vec<Arch>,
    pub uses_threads: bool,
    pub uses_test_main: bool,
    pub uses_errno_safe_allocator: bool,
    pub size: Option<String>,
    pub allow_native: Option<bool>,
}

impl TestEntry {
    pub fn supports_arch(&self, arch: Arch) -> bool {
        self.supported_arches.contains(&arch)
    }

    pub fn has_category(&self, cat: Category) -> bool {
        self.categories.contains(&cat)
    }

    pub fn to_json(&self) -> JsonValue {
        let mut obj = BTreeMap::new();
        obj.insert("name".into(), JsonValue::Str(self.name.clone()));
        obj.insert("tier".into(), JsonValue::Str(self.tier.as_str().into()));
        obj.insert(
            "categories".into(),
            JsonValue::Array(
                self.categories
                    .iter()
                    .map(|c| JsonValue::Str(c.as_str().into()))
                    .collect(),
            ),
        );
        obj.insert(
            "srcs".into(),
            JsonValue::Array(self.srcs.iter().cloned().map(JsonValue::Str).collect()),
        );
        obj.insert(
            "local_libs".into(),
            JsonValue::Array(
                self.local_libs
                    .iter()
                    .cloned()
                    .map(JsonValue::Str)
                    .collect(),
            ),
        );
        obj.insert(
            "data_deps".into(),
            JsonValue::Array(self.data_deps.iter().cloned().map(JsonValue::Str).collect()),
        );
        obj.insert("arch_specific".into(), JsonValue::Bool(self.arch_specific));
        obj.insert(
            "supported_arches".into(),
            JsonValue::Array(
                self.supported_arches
                    .iter()
                    .map(|a| JsonValue::Str(a.as_str().into()))
                    .collect(),
            ),
        );
        obj.insert("uses_threads".into(), JsonValue::Bool(self.uses_threads));
        if let Some(size) = &self.size {
            obj.insert("size".into(), JsonValue::Str(size.clone()));
        }
        if let Some(allow_native) = self.allow_native {
            obj.insert("allow_native".into(), JsonValue::Bool(allow_native));
        }
        JsonValue::Object(obj)
    }
}

/// Complete catalog derived automatically from a gVisor checkout.
#[derive(Clone, Debug)]
pub struct Catalog {
    pub arch: Arch,
    pub tests: Vec<TestEntry>,
    pub helper_binaries: Vec<String>,
}

impl Catalog {
    /// Load and classify all syscall test targets from `gvisor_dir`.
    pub fn from_gvisor_dir(gvisor_dir: &Path, arch: Arch) -> Result<Self, String> {
        let build = LinuxSyscallBuild::load(gvisor_dir, arch)?;
        Ok(Self::from_build(
            &build,
            Some(&gvisor_dir.join("test/syscalls/linux")),
            arch,
        ))
    }

    /// Classify targets from an already-parsed [`LinuxSyscallBuild`].
    /// If `src_dir` is provided, test `.cc` sources are also inspected for
    /// threading and capability/privilege markers.
    pub fn from_build(build: &LinuxSyscallBuild, src_dir: Option<&Path>, arch: Arch) -> Self {
        let mut tests = Vec::new();
        let mut helper_binaries = Vec::new();

        for bin in &build.binaries {
            if !bin.name.ends_with("_test") {
                helper_binaries.push(bin.name.clone());
                continue;
            }
            let (local_libs, all_deps) = build.resolve_transitive_deps(&bin.deps);
            let meta = build.syscall_meta.get(&bin.name);
            let source_text = load_combined_source(bin, &local_libs, build, src_dir);
            let entry = classify_target(bin, local_libs, &all_deps, meta, &source_text);
            tests.push(entry);
        }

        tests.sort_by(|a, b| a.name.cmp(&b.name));
        helper_binaries.sort();

        Self {
            arch,
            tests,
            helper_binaries,
        }
    }

    /// Filter catalog entries by optional tier, category, and substring.
    pub fn filter(
        &self,
        tier: Option<Tier>,
        category: Option<Category>,
        substring: Option<&str>,
    ) -> Vec<&TestEntry> {
        self.filter_with_preset(tier, None, category, substring)
    }

    /// Filter catalog entries by optional tier, curated preset, category, and substring.
    pub fn filter_with_preset(
        &self,
        tier: Option<Tier>,
        preset: Option<Preset>,
        category: Option<Category>,
        substring: Option<&str>,
    ) -> Vec<&TestEntry> {
        self.tests
            .iter()
            .filter(|t| tier.is_none_or(|want| t.tier == want))
            .filter(|t| preset.is_none_or(|want| want.matches_binary(&t.name)))
            .filter(|t| category.is_none_or(|want| t.has_category(want)))
            .filter(|t| substring.is_none_or(|sub| t.name.contains(sub)))
            .collect()
    }

    pub fn tier_counts(&self) -> BTreeMap<Tier, usize> {
        let mut counts = BTreeMap::new();
        for tier in Tier::ALL {
            counts.insert(tier, 0);
        }
        for t in &self.tests {
            *counts.entry(t.tier).or_default() += 1;
        }
        counts
    }

    pub fn category_counts(&self) -> BTreeMap<Category, usize> {
        let mut counts = BTreeMap::new();
        for t in &self.tests {
            for &cat in &t.categories {
                *counts.entry(cat).or_default() += 1;
            }
        }
        counts
    }

    pub fn to_json(&self, entries: &[&TestEntry]) -> JsonValue {
        let mut tier_summary = BTreeMap::new();
        for tier in Tier::ALL {
            let n = entries.iter().filter(|e| e.tier == tier).count();
            tier_summary.insert(tier.as_str().into(), JsonValue::Int(n as i64));
        }
        let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();
        for e in entries {
            for c in &e.categories {
                *cat_counts.entry(c.as_str().into()).or_default() += 1;
            }
        }
        let cat_summary: BTreeMap<String, JsonValue> = cat_counts
            .into_iter()
            .map(|(k, v)| (k, JsonValue::Int(v as i64)))
            .collect();

        let mut root = BTreeMap::new();
        root.insert("arch".into(), JsonValue::Str(self.arch.as_str().into()));
        root.insert("total_tests".into(), JsonValue::Int(entries.len() as i64));
        root.insert("tier_counts".into(), JsonValue::Object(tier_summary));
        root.insert("category_counts".into(), JsonValue::Object(cat_summary));
        root.insert(
            "helper_binaries".into(),
            JsonValue::Array(
                self.helper_binaries
                    .iter()
                    .cloned()
                    .map(JsonValue::Str)
                    .collect(),
            ),
        );
        root.insert(
            "tests".into(),
            JsonValue::Array(entries.iter().map(|e| e.to_json()).collect()),
        );
        JsonValue::Object(root)
    }

    pub fn format_table(&self, entries: &[&TestEntry]) -> String {
        let mut out = String::new();
        let g1 = entries
            .iter()
            .filter(|e| e.tier == Tier::G1Adjacent)
            .count();
        let st = entries
            .iter()
            .filter(|e| e.tier == Tier::SingleThread)
            .count();
        let th = entries.iter().filter(|e| e.tier == Tier::Threaded).count();
        out.push_str(&format!(
            "gVisor Syscall Test Catalog (arch={}): {} tests ({} g1-adjacent, {} single-thread, {} threaded; {} helper binaries)\n\n",
            self.arch,
            entries.len(),
            g1,
            st,
            th,
            self.helper_binaries.len()
        ));
        out.push_str(&format!(
            "{:<48} {:<15} {:<32} {}\n",
            "TARGET", "TIER", "CATEGORIES", "ARCHES"
        ));
        out.push_str(&"-".repeat(110));
        out.push('\n');
        for e in entries {
            let cats: Vec<&str> = e.categories.iter().map(|c| c.as_str()).collect();
            let arches: Vec<&str> = e.supported_arches.iter().map(|a| a.as_str()).collect();
            out.push_str(&format!(
                "{:<48} {:<15} {:<32} {}\n",
                e.name,
                e.tier.as_str(),
                if cats.is_empty() {
                    "-".to_string()
                } else {
                    cats.join(",")
                },
                arches.join(","),
            ));
        }
        out
    }
}
