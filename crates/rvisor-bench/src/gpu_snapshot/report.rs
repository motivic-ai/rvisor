use crate::drain::escape_json;
use crate::drain::write_atomic;
use crate::gpu::{
    json_as_f64, json_as_object, json_opt_f64, json_opt_str, json_opt_string, json_req_array,
    json_req_bool, json_req_f64, json_req_string, json_req_u64, json_req_usize, json_req_value,
    parse_json_root,
};
use crate::snapshot::format_byte_size;
use rvisor_common::json::{Map, Value};
use std::path::Path;

use super::*;

impl HostGpuProbe {
    /// Return a pair of identical GPUs (`same model name`, distinct UUIDs) if available.
    pub fn identical_gpu_pair(&self, override_uuids: &[String]) -> Option<(String, String)> {
        if override_uuids.len() >= 2 && override_uuids[0] != override_uuids[1] {
            return Some((override_uuids[0].clone(), override_uuids[1].clone()));
        }
        for i in 0..self.gpus.len() {
            for j in (i + 1)..self.gpus.len() {
                if self.gpus[i].name == self.gpus[j].name && self.gpus[i].uuid != self.gpus[j].uuid
                {
                    return Some((self.gpus[i].uuid.clone(), self.gpus[j].uuid.clone()));
                }
            }
        }
        None
    }

    /// Return the primary GPU UUID (or first explicit override UUID).
    pub fn primary_gpu_uuid(&self, override_uuids: &[String]) -> Option<String> {
        if let Some(first) = override_uuids.first() {
            return Some(first.clone());
        }
        self.gpus.first().map(|g| g.uuid.clone())
    }

    /// Look up a probed GPU by UUID.
    pub fn find_gpu_by_uuid(&self, uuid: &str) -> Option<&ProbedNvidiaGpu> {
        self.gpus.iter().find(|g| g.uuid == uuid)
    }

    /// Every requested UUID has to be one of the host's cards, when the host has any.
    pub fn check_requested(&self, uuids: &[String]) -> Result<(), String> {
        if self.gpus.is_empty() {
            return Ok(());
        }
        match uuids.iter().find(|u| self.find_gpu_by_uuid(u).is_none()) {
            None => Ok(()),
            Some(uuid) => {
                let found: Vec<&str> = self.gpus.iter().map(|g| g.uuid.as_str()).collect();
                Err(format!(
                    "requested GPU UUID `{uuid}` not found among host GPUs (found: {})",
                    found.join(", ")
                ))
            }
        }
    }

    /// Return the primary probed GPU (matching the first override UUID if provided).
    pub fn primary_gpu(&self, override_uuids: &[String]) -> Option<&ProbedNvidiaGpu> {
        if let Some(first) = override_uuids.first() {
            return self.find_gpu_by_uuid(first);
        }
        self.gpus.first()
    }

    /// Return a pair of probed GPUs for cross-GPU UUID-remap clone.
    pub fn identical_gpu_pair_probed(
        &self,
        override_uuids: &[String],
    ) -> Option<(&ProbedNvidiaGpu, &ProbedNvidiaGpu)> {
        let (src_uuid, dst_uuid) = self.identical_gpu_pair(override_uuids)?;
        let src = self.find_gpu_by_uuid(&src_uuid)?;
        let dst = self.find_gpu_by_uuid(&dst_uuid)?;
        Some((src, dst))
    }

    /// True if driver is R550+ and either `libcuda.so.1` or `cuda-checkpoint` is present.
    pub fn supports_cuda_checkpoint(&self) -> bool {
        self.driver_major
            .is_some_and(|m| m >= MIN_CHECKPOINT_DRIVER_MAJOR)
            && (self.libcuda_present || self.cuda_checkpoint_bin.is_some())
    }
}

impl GpuSnapshotReport {
    /// Check all Step 13 invariants across every measured (available) scenario.
    ///
    /// Any scenario with a runtime `error` ALWAYS fails invariants, even if
    /// `--allow-unavailable` is set.
    pub fn validate_invariants(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        for row in &self.live_snapshot_resume {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                errors.push(format!("live_snapshot_resume ({sz}): runtime error: {err}"));
                continue;
            }
            if row.unavailable_reason.is_some() {
                continue;
            }
            if row.snapshot_pause_ms.is_none() {
                errors.push(format!(
                    "live_snapshot_resume ({sz}): missing snapshot_pause_ms samples"
                ));
            }
            if !row.source_kept_running {
                errors.push(format!(
                    "live_snapshot_resume ({sz}): source_kept_running must be true"
                ));
            }
            if row.checkpoint_count == 0 {
                errors.push(format!(
                    "live_snapshot_resume ({sz}): checkpoint_count must be >= 1"
                ));
            }
        }

        for row in &self.stop_and_restore {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                errors.push(format!("stop_and_restore ({sz}): runtime error: {err}"));
                continue;
            }
            if row.unavailable_reason.is_some() {
                continue;
            }
            if row.stop_snapshot_ms.is_none() {
                errors.push(format!(
                    "stop_and_restore ({sz}): missing stop_snapshot_ms samples"
                ));
            }
            if row.restore_ms.is_none() {
                errors.push(format!(
                    "stop_and_restore ({sz}): missing restore_ms samples"
                ));
            }
            if row.helper_resume_ms.is_none() {
                errors.push(format!(
                    "stop_and_restore ({sz}): missing helper_resume_ms samples"
                ));
            }
            if let (Some(restore), Some(helper)) = (&row.restore_ms, &row.helper_resume_ms)
                && helper.p50 > restore.p50
            {
                errors.push(format!(
                    "stop_and_restore ({sz}): helper_resume_ms p50 ({:.3}) exceeds restore_ms p50 ({:.3})",
                    helper.p50, restore.p50
                ));
            }
            if !row.verified_mismatches_zero {
                errors.push(format!(
                    "stop_and_restore ({sz}): verified_mismatches_zero must be true"
                ));
            }
            if !row.ptx_kernel_verified {
                errors.push(format!(
                    "stop_and_restore ({sz}): ptx_kernel_verified must be true"
                ));
            }
        }

        for row in &self.uuid_remap_clone {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                errors.push(format!("uuid_remap_clone ({sz}): runtime error: {err}"));
                continue;
            }
            if row.unavailable_reason.is_some() {
                continue;
            }
            if row.clone_start_and_serve_ms.is_none() {
                errors.push(format!(
                    "uuid_remap_clone ({sz}): missing clone_start_and_serve_ms samples"
                ));
            }
            if !row.uuid_remapped {
                errors.push(format!(
                    "uuid_remap_clone ({sz}): uuid_remapped must be true"
                ));
            }
            match (&row.source_gpu_uuid, &row.target_gpu_uuid) {
                (Some(src), Some(dst)) if !src.is_empty() && !dst.is_empty() && src != dst => {}
                _ => {
                    errors.push(format!(
                        "uuid_remap_clone ({sz}): source_gpu_uuid and target_gpu_uuid must be distinct non-empty UUIDs"
                    ));
                }
            }
        }

        if let Some(ref err) = self.uvm_pre_lock_refusal.error {
            errors.push(format!("uvm_pre_lock_refusal: runtime error: {err}"));
        } else if self.uvm_pre_lock_refusal.unavailable_reason.is_none() {
            if !self.uvm_pre_lock_refusal.refused {
                errors.push("uvm_pre_lock_refusal: refused must be true".to_owned());
            }
            if !self.uvm_pre_lock_refusal.sandbox_unaffected {
                errors.push("uvm_pre_lock_refusal: sandbox_unaffected must be true".to_owned());
            }
            if self.uvm_pre_lock_refusal.refusal_reason.trim().is_empty() {
                errors.push("uvm_pre_lock_refusal: refusal_reason must be non-empty".to_owned());
            }
        }

        if let Some(ref err) = self.zero_checkpoint_handover.error {
            errors.push(format!("zero_checkpoint_handover: runtime error: {err}"));
        } else if self.zero_checkpoint_handover.unavailable_reason.is_none() {
            if self.zero_checkpoint_handover.handover_pause_ms.is_none() {
                errors
                    .push("zero_checkpoint_handover: missing handover_pause_ms samples".to_owned());
            }
            if self.zero_checkpoint_handover.checkpoint_count != 0 {
                errors.push(format!(
                    "zero_checkpoint_handover: checkpoint_count must be 0 (got {})",
                    self.zero_checkpoint_handover.checkpoint_count
                ));
            }
            if self.zero_checkpoint_handover.broker_epoch_after
                <= self.zero_checkpoint_handover.broker_epoch_before
            {
                errors.push(format!(
                    "zero_checkpoint_handover: broker_epoch_after ({}) must be > broker_epoch_before ({})",
                    self.zero_checkpoint_handover.broker_epoch_after,
                    self.zero_checkpoint_handover.broker_epoch_before
                ));
            }
            if !self.zero_checkpoint_handover.uvm_active {
                errors.push("zero_checkpoint_handover: uvm_active must be true".to_owned());
            }
            if !self.zero_checkpoint_handover.guest_kept_running {
                errors.push("zero_checkpoint_handover: guest_kept_running must be true".to_owned());
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// True if any scenario row or single-run scenario encountered a runtime error.
    pub fn has_errors(&self) -> bool {
        self.live_snapshot_resume.iter().any(|r| r.error.is_some())
            || self.stop_and_restore.iter().any(|r| r.error.is_some())
            || self.uuid_remap_clone.iter().any(|r| r.error.is_some())
            || self.uvm_pre_lock_refusal.error.is_some()
            || self.zero_checkpoint_handover.error.is_some()
    }

    /// True if any scenario row or single-run scenario was unavailable on this host.
    pub fn has_unavailable(&self) -> bool {
        self.live_snapshot_resume
            .iter()
            .any(|r| r.unavailable_reason.is_some())
            || self
                .stop_and_restore
                .iter()
                .any(|r| r.unavailable_reason.is_some())
            || self
                .uuid_remap_clone
                .iter()
                .any(|r| r.unavailable_reason.is_some())
            || self.uvm_pre_lock_refusal.unavailable_reason.is_some()
            || self.zero_checkpoint_handover.unavailable_reason.is_some()
    }

    /// Render a GitHub-style Markdown scoreboard table covering all 4 Step 13 scenarios.
    pub fn render_table(&self) -> String {
        let driver = self.driver_version.as_deref().unwrap_or("none");
        let mut out = String::new();
        out.push_str(
            "=== rvisor Step 13 GPU snapshot, UUID-remap clone, UVM refusal & handover scoreboard ===\n",
        );
        out.push_str(&format!(
            "mode: {} | host: {}/{} (kernel {}) | nvidia driver: {} | gpus: {} | runs: {}\n\n",
            self.mode, self.host_os, self.host_arch, self.kernel, driver, self.gpu_count, self.runs
        ));

        out.push_str("## 1. Live Snapshot & Resume (`live_snapshot_resume`)\n\n");
        out.push_str("`PASS`: the source kept running and the manifest carries a GPU image for the UUID this run's guest sees. A live snapshot is not restored here; only stop snapshots are.\n\n");
        out.push_str("| VRAM in use | snapshot_pause_ms (p50 / p95 / max) | source_kept_running | checkpoint_count | Status |\n");
        out.push_str("|---|---|---|---|---|\n");
        for row in &self.live_snapshot_resume {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                let lat = format_percentile_cell(row.snapshot_pause_ms.as_ref());
                out.push_str(&format!(
                    "| {sz} | {lat} | {} | {} | ERROR: {err} |\n",
                    row.source_kept_running, row.checkpoint_count
                ));
            } else if let Some(ref reason) = row.unavailable_reason {
                out.push_str(&format!(
                    "| {sz} | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
                ));
            } else {
                let lat = format_percentile_cell(row.snapshot_pause_ms.as_ref());
                let status = if row.source_kept_running && row.checkpoint_count >= 1 {
                    "PASS"
                } else {
                    "FAIL"
                };
                out.push_str(&format!(
                    "| {sz} | {lat} | {} | {} | {status} |\n",
                    row.source_kept_running, row.checkpoint_count
                ));
            }
        }

        out.push_str("\n## 1b. Stop Snapshot & Restore on Same Card (`stop_and_restore`)\n\n");
        out.push_str("| VRAM in use | stop_snapshot_ms (p50 / p95 / max) | restore_ms (p50 / p95 / max) | helper_resume_ms (p50 / p95 / max) | verified_mismatches_zero | ptx_kernel_verified | Status |\n");
        out.push_str("|---|---|---|---|---|---|---|\n");
        for row in &self.stop_and_restore {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                let stop_lat = format_percentile_cell(row.stop_snapshot_ms.as_ref());
                let res_lat = format_percentile_cell(row.restore_ms.as_ref());
                let helper_lat = format_percentile_cell(row.helper_resume_ms.as_ref());
                out.push_str(&format!(
                    "| {sz} | {stop_lat} | {res_lat} | {helper_lat} | {} | {} | ERROR: {err} |\n",
                    row.verified_mismatches_zero, row.ptx_kernel_verified
                ));
            } else if let Some(ref reason) = row.unavailable_reason {
                out.push_str(&format!(
                    "| {sz} | N/A | N/A | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
                ));
            } else {
                let stop_lat = format_percentile_cell(row.stop_snapshot_ms.as_ref());
                let res_lat = format_percentile_cell(row.restore_ms.as_ref());
                let helper_lat = format_percentile_cell(row.helper_resume_ms.as_ref());
                let helper_within_restore = match (&row.restore_ms, &row.helper_resume_ms) {
                    (Some(restore), Some(helper)) => helper.p50 <= restore.p50,
                    _ => false,
                };
                let status = if row.stop_snapshot_ms.is_some()
                    && helper_within_restore
                    && row.verified_mismatches_zero
                    && row.ptx_kernel_verified
                {
                    "PASS"
                } else {
                    "FAIL"
                };
                out.push_str(&format!(
                    "| {sz} | {stop_lat} | {res_lat} | {helper_lat} | {} | {} | {status} |\n",
                    row.verified_mismatches_zero, row.ptx_kernel_verified
                ));
            }
        }

        out.push_str("\n## 2. UUID-Remap Clone (`uuid_remap_clone`)\n\n");
        out.push_str("| VRAM in use | clone_start_and_serve_ms (p50 / p95 / max) | Source -> Target UUID | uuid_remapped | Status |\n");
        out.push_str("|---|---|---|---|---|\n");
        for row in &self.uuid_remap_clone {
            let sz = format_byte_size(row.vram_bytes);
            if let Some(ref err) = row.error {
                let lat = format_percentile_cell(row.clone_start_and_serve_ms.as_ref());
                let pair = format!(
                    "{} -> {}",
                    row.source_gpu_uuid.as_deref().unwrap_or("none"),
                    row.target_gpu_uuid.as_deref().unwrap_or("none")
                );
                out.push_str(&format!(
                    "| {sz} | {lat} | {pair} | {} | ERROR: {err} |\n",
                    row.uuid_remapped
                ));
            } else if let Some(ref reason) = row.unavailable_reason {
                out.push_str(&format!(
                    "| {sz} | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
                ));
            } else {
                let lat = format_percentile_cell(row.clone_start_and_serve_ms.as_ref());
                let pair = format!(
                    "{} -> {}",
                    row.source_gpu_uuid.as_deref().unwrap_or("none"),
                    row.target_gpu_uuid.as_deref().unwrap_or("none")
                );
                let status = if row.uuid_remapped { "PASS" } else { "FAIL" };
                out.push_str(&format!(
                    "| {sz} | {lat} | {pair} | {} | {status} |\n",
                    row.uuid_remapped
                ));
            }
        }

        out.push_str("\n## 3. UVM Pre-Lock Refusal (`uvm_pre_lock_refusal`)\n\n");
        out.push_str(
            "| refused | refusal_latency_ms | sandbox_unaffected | refusal_reason | Status |\n",
        );
        out.push_str("|---|---|---|---|---|\n");
        let uvm = &self.uvm_pre_lock_refusal;
        if let Some(ref err) = uvm.error {
            let lat = uvm
                .refusal_latency_ms
                .map(|v| format!("{v:.3} ms"))
                .unwrap_or_else(|| "N/A".to_owned());
            out.push_str(&format!(
                "| {} | {lat} | {} | {} | ERROR: {err} |\n",
                uvm.refused, uvm.sandbox_unaffected, uvm.refusal_reason
            ));
        } else if let Some(ref reason) = uvm.unavailable_reason {
            out.push_str(&format!(
                "| N/A | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
            ));
        } else {
            let lat = uvm
                .refusal_latency_ms
                .map(|v| format!("{v:.3} ms"))
                .unwrap_or_else(|| "N/A".to_owned());
            let status = if uvm.refused && uvm.sandbox_unaffected {
                "PASS"
            } else {
                "FAIL"
            };
            out.push_str(&format!(
                "| {} | {lat} | {} | {} | {status} |\n",
                uvm.refused, uvm.sandbox_unaffected, uvm.refusal_reason
            ));
        }

        out.push_str("\n## 4. Zero-Checkpoint Warden Handover (`zero_checkpoint_handover`)\n\n");
        out.push_str("| handover_pause_ms (p50 / p95 / max) | checkpoint_count | broker_epoch (before -> after) | uvm_active | guest_kept_running | Status |\n");
        out.push_str("|---|---|---|---|---|---|\n");
        let ho = &self.zero_checkpoint_handover;
        if let Some(ref err) = ho.error {
            let lat = format_percentile_cell(ho.handover_pause_ms.as_ref());
            out.push_str(&format!(
                "| {lat} | {} | {} -> {} | {} | {} | ERROR: {err} |\n",
                ho.checkpoint_count,
                ho.broker_epoch_before,
                ho.broker_epoch_after,
                ho.uvm_active,
                ho.guest_kept_running
            ));
        } else if let Some(ref reason) = ho.unavailable_reason {
            out.push_str(&format!(
                "| N/A | N/A | N/A | N/A | N/A | N/A (unavailable): {reason} |\n"
            ));
        } else {
            let lat = format_percentile_cell(ho.handover_pause_ms.as_ref());
            let status = if ho.checkpoint_count == 0
                && ho.broker_epoch_after > ho.broker_epoch_before
                && ho.uvm_active
                && ho.guest_kept_running
            {
                "PASS"
            } else {
                "FAIL"
            };
            out.push_str(&format!(
                "| {lat} | {} | {} -> {} | {} | {} | {status} |\n",
                ho.checkpoint_count,
                ho.broker_epoch_before,
                ho.broker_epoch_after,
                ho.uvm_active,
                ho.guest_kept_running
            ));
        }

        if !self.missing_prerequisites.is_empty() {
            out.push_str("\nMissing host prerequisites:\n");
            for item in &self.missing_prerequisites {
                out.push_str(&format!("  - {item}\n"));
            }
        }
        out.push_str(&format!(
            "\ninvariants_passed: {}\n",
            self.invariants_passed
        ));
        out
    }

    /// Alias for [`Self::render_table`].
    pub fn format_table(&self) -> String {
        self.render_table()
    }

    /// Serialize report to compact JSON without external dependencies.
    pub fn to_json(&self) -> String {
        let live_rows: Vec<String> = self
            .live_snapshot_resume
            .iter()
            .map(|r| {
                format!(
                    "{{\"vram_bytes\":{},\"snapshot_pause_ms\":{},\"source_kept_running\":{},\"checkpoint_count\":{},\"unavailable_reason\":{},\"error\":{}}}",
                    r.vram_bytes,
                    opt_percentile_to_json(r.snapshot_pause_ms.as_ref()),
                    r.source_kept_running,
                    r.checkpoint_count,
                    json_opt_str(r.unavailable_reason.as_deref()),
                    json_opt_str(r.error.as_deref()),
                )
            })
            .collect();

        let stop_rows: Vec<String> = self
            .stop_and_restore
            .iter()
            .map(|r| {
                format!(
                    "{{\"vram_bytes\":{},\"stop_snapshot_ms\":{},\"restore_ms\":{},\"helper_resume_ms\":{},\"verified_mismatches_zero\":{},\"ptx_kernel_verified\":{},\"unavailable_reason\":{},\"error\":{}}}",
                    r.vram_bytes,
                    opt_percentile_to_json(r.stop_snapshot_ms.as_ref()),
                    opt_percentile_to_json(r.restore_ms.as_ref()),
                    opt_percentile_to_json(r.helper_resume_ms.as_ref()),
                    r.verified_mismatches_zero,
                    r.ptx_kernel_verified,
                    json_opt_str(r.unavailable_reason.as_deref()),
                    json_opt_str(r.error.as_deref()),
                )
            })
            .collect();

        let clone_rows: Vec<String> = self
            .uuid_remap_clone
            .iter()
            .map(|r| {
                format!(
                    "{{\"vram_bytes\":{},\"clone_start_and_serve_ms\":{},\"source_gpu_uuid\":{},\"target_gpu_uuid\":{},\"uuid_remapped\":{},\"unavailable_reason\":{},\"error\":{}}}",
                    r.vram_bytes,
                    opt_percentile_to_json(r.clone_start_and_serve_ms.as_ref()),
                    json_opt_str(r.source_gpu_uuid.as_deref()),
                    json_opt_str(r.target_gpu_uuid.as_deref()),
                    r.uuid_remapped,
                    json_opt_str(r.unavailable_reason.as_deref()),
                    json_opt_str(r.error.as_deref()),
                )
            })
            .collect();

        let uvm = &self.uvm_pre_lock_refusal;
        let uvm_lat = uvm
            .refusal_latency_ms
            .map(|v| format!("{v:.3}"))
            .unwrap_or_else(|| "null".to_owned());
        let uvm_json = format!(
            "{{\"refused\":{},\"refusal_latency_ms\":{uvm_lat},\"sandbox_unaffected\":{},\"refusal_reason\":\"{}\",\"unavailable_reason\":{},\"error\":{}}}",
            uvm.refused,
            uvm.sandbox_unaffected,
            escape_json(&uvm.refusal_reason),
            json_opt_str(uvm.unavailable_reason.as_deref()),
            json_opt_str(uvm.error.as_deref()),
        );

        let ho = &self.zero_checkpoint_handover;
        let ho_json = format!(
            "{{\"handover_pause_ms\":{},\"checkpoint_count\":{},\"broker_epoch_before\":{},\"broker_epoch_after\":{},\"uvm_active\":{},\"guest_kept_running\":{},\"unavailable_reason\":{},\"error\":{}}}",
            opt_percentile_to_json(ho.handover_pause_ms.as_ref()),
            ho.checkpoint_count,
            ho.broker_epoch_before,
            ho.broker_epoch_after,
            ho.uvm_active,
            ho.guest_kept_running,
            json_opt_str(ho.unavailable_reason.as_deref()),
            json_opt_str(ho.error.as_deref()),
        );

        let missing_json: Vec<String> = self
            .missing_prerequisites
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect();

        format!(
            "{{\"scoreboard\":\"gpu-snapshot\",\"mode\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"kernel\":\"{}\",\"driver_version\":{},\"gpu_count\":{},\"runs\":{},\"invariants_passed\":{},\"missing_prerequisites\":[{}],\"live_snapshot_resume\":[{}],\"stop_and_restore\":[{}],\"uuid_remap_clone\":[{}],\"uvm_pre_lock_refusal\":{uvm_json},\"zero_checkpoint_handover\":{ho_json}}}",
            escape_json(&self.mode),
            escape_json(&self.host_os),
            escape_json(&self.host_arch),
            escape_json(&self.kernel),
            json_opt_str(self.driver_version.as_deref()),
            self.gpu_count,
            self.runs,
            self.invariants_passed,
            missing_json.join(","),
            live_rows.join(","),
            stop_rows.join(","),
            clone_rows.join(","),
        )
    }

    /// Alias for [`Self::to_json`].
    pub fn format_json(&self) -> String {
        self.to_json()
    }

    /// Parse a report from JSON produced by [`Self::to_json`].
    pub fn from_json(s: &str) -> Result<Self, String> {
        let root = parse_json_root(s)?;
        let obj = json_as_object(&root, "gpu-snapshot report")?;
        reject_unknown_fields(
            obj,
            "gpu-snapshot report",
            &[
                "scoreboard",
                "mode",
                "host_os",
                "host_arch",
                "kernel",
                "driver_version",
                "gpu_count",
                "runs",
                "invariants_passed",
                "missing_prerequisites",
                "live_snapshot_resume",
                "stop_and_restore",
                "uuid_remap_clone",
                "uvm_pre_lock_refusal",
                "zero_checkpoint_handover",
            ],
        )?;

        let mode = json_req_string(obj, "mode")?;
        let host_os = json_req_string(obj, "host_os")?;
        let host_arch = json_req_string(obj, "host_arch")?;
        let kernel = json_req_string(obj, "kernel")?;
        let driver_version = json_opt_string(obj, "driver_version")?;
        let gpu_count = json_req_usize(obj, "gpu_count")?;
        let runs = json_req_usize(obj, "runs")?;
        let invariants_passed = json_req_bool(obj, "invariants_passed")?;

        let mut missing_prerequisites = Vec::new();
        for item in json_req_array(obj, "missing_prerequisites")? {
            match item {
                Value::String(s) => missing_prerequisites.push(s.clone()),
                _ => return Err("expected string in `missing_prerequisites`".to_owned()),
            }
        }

        let mut live_snapshot_resume = Vec::new();
        for item in json_req_array(obj, "live_snapshot_resume")? {
            let row = json_as_object(item, "live_snapshot_resume row")?;
            reject_unknown_fields(
                row,
                "live_snapshot_resume row",
                &[
                    "vram_bytes",
                    "snapshot_pause_ms",
                    "source_kept_running",
                    "checkpoint_count",
                    "unavailable_reason",
                    "error",
                ],
            )?;
            live_snapshot_resume.push(LiveSnapshotResumeRow {
                vram_bytes: json_req_u64(row, "vram_bytes")?,
                snapshot_pause_ms: opt_percentile_from_json(json_req_value(
                    row,
                    "snapshot_pause_ms",
                )?)?,
                source_kept_running: json_req_bool(row, "source_kept_running")?,
                checkpoint_count: json_req_u64(row, "checkpoint_count")?,
                unavailable_reason: json_opt_string(row, "unavailable_reason")?,
                error: json_opt_string(row, "error")?,
            });
        }

        let mut stop_and_restore = Vec::new();
        for item in json_req_array(obj, "stop_and_restore")? {
            let row = json_as_object(item, "stop_and_restore row")?;
            reject_unknown_fields(
                row,
                "stop_and_restore row",
                &[
                    "vram_bytes",
                    "stop_snapshot_ms",
                    "restore_ms",
                    "helper_resume_ms",
                    "verified_mismatches_zero",
                    "ptx_kernel_verified",
                    "unavailable_reason",
                    "error",
                ],
            )?;
            stop_and_restore.push(StopRestoreRow {
                vram_bytes: json_req_u64(row, "vram_bytes")?,
                stop_snapshot_ms: opt_percentile_from_json(json_req_value(
                    row,
                    "stop_snapshot_ms",
                )?)?,
                restore_ms: opt_percentile_from_json(json_req_value(row, "restore_ms")?)?,
                helper_resume_ms: opt_percentile_from_json(json_req_value(
                    row,
                    "helper_resume_ms",
                )?)?,
                verified_mismatches_zero: json_req_bool(row, "verified_mismatches_zero")?,
                ptx_kernel_verified: json_req_bool(row, "ptx_kernel_verified")?,
                unavailable_reason: json_opt_string(row, "unavailable_reason")?,
                error: json_opt_string(row, "error")?,
            });
        }

        let mut uuid_remap_clone = Vec::new();
        for item in json_req_array(obj, "uuid_remap_clone")? {
            let row = json_as_object(item, "uuid_remap_clone row")?;
            reject_unknown_fields(
                row,
                "uuid_remap_clone row",
                &[
                    "vram_bytes",
                    "clone_start_and_serve_ms",
                    "source_gpu_uuid",
                    "target_gpu_uuid",
                    "uuid_remapped",
                    "unavailable_reason",
                    "error",
                ],
            )?;
            uuid_remap_clone.push(UuidRemapCloneRow {
                vram_bytes: json_req_u64(row, "vram_bytes")?,
                clone_start_and_serve_ms: opt_percentile_from_json(json_req_value(
                    row,
                    "clone_start_and_serve_ms",
                )?)?,
                source_gpu_uuid: json_opt_string(row, "source_gpu_uuid")?,
                target_gpu_uuid: json_opt_string(row, "target_gpu_uuid")?,
                uuid_remapped: json_req_bool(row, "uuid_remapped")?,
                unavailable_reason: json_opt_string(row, "unavailable_reason")?,
                error: json_opt_string(row, "error")?,
            });
        }

        let uvm_obj = json_as_object(
            json_req_value(obj, "uvm_pre_lock_refusal")?,
            "uvm_pre_lock_refusal",
        )?;
        reject_unknown_fields(
            uvm_obj,
            "uvm_pre_lock_refusal",
            &[
                "refused",
                "refusal_latency_ms",
                "sandbox_unaffected",
                "refusal_reason",
                "unavailable_reason",
                "error",
            ],
        )?;
        let uvm_pre_lock_refusal = UvmPreLockRefusalResult {
            refused: json_req_bool(uvm_obj, "refused")?,
            refusal_latency_ms: json_opt_f64(uvm_obj, "refusal_latency_ms")?,
            sandbox_unaffected: json_req_bool(uvm_obj, "sandbox_unaffected")?,
            refusal_reason: json_req_string(uvm_obj, "refusal_reason")?,
            unavailable_reason: json_opt_string(uvm_obj, "unavailable_reason")?,
            error: json_opt_string(uvm_obj, "error")?,
        };

        let ho_obj = json_as_object(
            json_req_value(obj, "zero_checkpoint_handover")?,
            "zero_checkpoint_handover",
        )?;
        reject_unknown_fields(
            ho_obj,
            "zero_checkpoint_handover",
            &[
                "handover_pause_ms",
                "checkpoint_count",
                "broker_epoch_before",
                "broker_epoch_after",
                "uvm_active",
                "guest_kept_running",
                "unavailable_reason",
                "error",
            ],
        )?;
        let zero_checkpoint_handover = ZeroCheckpointHandoverResult {
            handover_pause_ms: opt_percentile_from_json(json_req_value(
                ho_obj,
                "handover_pause_ms",
            )?)?,
            checkpoint_count: json_req_u64(ho_obj, "checkpoint_count")?,
            broker_epoch_before: json_req_u64(ho_obj, "broker_epoch_before")?,
            broker_epoch_after: json_req_u64(ho_obj, "broker_epoch_after")?,
            uvm_active: json_req_bool(ho_obj, "uvm_active")?,
            guest_kept_running: json_req_bool(ho_obj, "guest_kept_running")?,
            unavailable_reason: json_opt_string(ho_obj, "unavailable_reason")?,
            error: json_opt_string(ho_obj, "error")?,
        };

        Ok(Self {
            mode,
            host_os,
            host_arch,
            kernel,
            driver_version,
            gpu_count,
            runs,
            live_snapshot_resume,
            stop_and_restore,
            uuid_remap_clone,
            uvm_pre_lock_refusal,
            zero_checkpoint_handover,
            missing_prerequisites,
            invariants_passed,
        })
    }

    /// Atomically save this report as JSON to `path`.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.to_json() + "\n"))
    }
}

impl GpuSnapshotComparison {
    pub fn passed(&self) -> bool {
        self.regressions.is_empty()
    }
}

/// Compare `current` against `baseline`, flagging any p50 pause/clone-start regression
/// exceeding `max_regression_pct`, non-finite measurements, or regressions from a 0 ms baseline.
pub fn compare_gpu_snapshot_reports(
    current: &GpuSnapshotReport,
    baseline: &GpuSnapshotReport,
    max_regression_pct: f64,
) -> GpuSnapshotComparison {
    let mut out = format!(
        "--- GPU Snapshot Comparison vs Baseline (max_regression_pct={max_regression_pct:.1}%) ---\n"
    );
    let mut compared_metrics = 0usize;
    let mut regressions = Vec::new();

    if !max_regression_pct.is_finite() || max_regression_pct < 0.0 {
        let msg = format!(
            "invalid max_regression_pct ({max_regression_pct}): must be a finite number >= 0"
        );
        out.push_str(&format!("  [REGRESSION] {msg}\n"));
        regressions.push(msg);
        return GpuSnapshotComparison {
            compared_metrics,
            regressions,
            summary: out,
        };
    }

    let baseline_has_rows = !baseline.live_snapshot_resume.is_empty()
        || !baseline.stop_and_restore.is_empty()
        || !baseline.uuid_remap_clone.is_empty()
        || baseline
            .zero_checkpoint_handover
            .handover_pause_ms
            .is_some();

    let mut check_opt_metric = |label: &str,
                                cur: Option<&PercentileSummary>,
                                row_present: bool,
                                base: &PercentileSummary| {
        let Some(cur_lat) = cur else {
            let reason = if row_present {
                "not measured (N/A) in current report"
            } else {
                "missing in current report"
            };
            out.push_str(&format!(
                "  {label:<38} : N/A vs {:.3} ms ({reason}) [REGRESSION]\n",
                base.p50
            ));
            regressions.push(format!("{label}: {reason} (baseline {:.3} ms)", base.p50));
            return;
        };
        let cur_ms = cur_lat.p50;
        let base_ms = base.p50;
        compared_metrics += 1;
        if !cur_ms.is_finite() || !base_ms.is_finite() {
            out.push_str(&format!(
                "  {label:<38} : {cur_ms} vs {base_ms} ms (non-finite) [REGRESSION]\n"
            ));
            regressions.push(format!(
                "{label}: non-finite latency measurement (current={cur_ms}, baseline={base_ms})"
            ));
            return;
        }
        if cur_ms < 0.0 || base_ms < 0.0 {
            out.push_str(&format!(
                "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms (negative) [REGRESSION]\n"
            ));
            regressions.push(format!(
                "{label}: negative latency measurement (current={cur_ms:.3} ms, baseline={base_ms:.3} ms)"
            ));
            return;
        }
        let delta = cur_ms - base_ms;
        if base_ms == 0.0 {
            if cur_ms > 0.0 {
                out.push_str(&format!(
                    "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms ({delta:+.3} ms / +inf%) [REGRESSION]\n"
                ));
                regressions.push(format!(
                    "{label}: {cur_ms:.3} ms vs baseline 0.000 ms (+inf% > +{max_regression_pct:.1}%)"
                ));
            } else {
                out.push_str(&format!(
                    "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms (+0.000 ms / +0.0%)\n"
                ));
            }
            return;
        }
        let pct = (delta / base_ms) * 100.0;
        let regressed = !pct.is_finite() || pct > max_regression_pct;
        let tag = if regressed { " [REGRESSION]" } else { "" };
        out.push_str(&format!(
            "  {label:<38} : {cur_ms:.3} vs {base_ms:.3} ms ({delta:+.3} ms / {pct:+.1}%){tag}\n"
        ));
        if regressed {
            regressions.push(format!(
                "{label}: {cur_ms:.3} ms vs baseline {base_ms:.3} ms ({pct:+.1}% > +{max_regression_pct:.1}%)"
            ));
        }
    };

    for base_row in &baseline.live_snapshot_resume {
        let Some(base_lat) = &base_row.snapshot_pause_ms else {
            continue;
        };
        let label = format!(
            "live_snapshot_resume[{}].p50",
            format_byte_size(base_row.vram_bytes)
        );
        let cur_row = current
            .live_snapshot_resume
            .iter()
            .find(|c| c.vram_bytes == base_row.vram_bytes);
        check_opt_metric(
            &label,
            cur_row.and_then(|c| c.snapshot_pause_ms.as_ref()),
            cur_row.is_some(),
            base_lat,
        );
    }

    for base_row in &baseline.stop_and_restore {
        let sz = format_byte_size(base_row.vram_bytes);
        let cur_row = current
            .stop_and_restore
            .iter()
            .find(|c| c.vram_bytes == base_row.vram_bytes);
        if let Some(base_lat) = &base_row.stop_snapshot_ms {
            check_opt_metric(
                &format!("stop_and_restore[{sz}].stop.p50"),
                cur_row.and_then(|c| c.stop_snapshot_ms.as_ref()),
                cur_row.is_some(),
                base_lat,
            );
        }
        if let Some(base_lat) = &base_row.restore_ms {
            check_opt_metric(
                &format!("stop_and_restore[{sz}].restore.p50"),
                cur_row.and_then(|c| c.restore_ms.as_ref()),
                cur_row.is_some(),
                base_lat,
            );
        }
        if let Some(base_lat) = &base_row.helper_resume_ms {
            check_opt_metric(
                &format!("stop_and_restore[{sz}].helper_resume.p50"),
                cur_row.and_then(|c| c.helper_resume_ms.as_ref()),
                cur_row.is_some(),
                base_lat,
            );
        }
    }

    for base_row in &baseline.uuid_remap_clone {
        let Some(base_lat) = &base_row.clone_start_and_serve_ms else {
            continue;
        };
        let label = format!(
            "uuid_remap_clone[{}].p50",
            format_byte_size(base_row.vram_bytes)
        );
        let cur_row = current
            .uuid_remap_clone
            .iter()
            .find(|c| c.vram_bytes == base_row.vram_bytes);
        check_opt_metric(
            &label,
            cur_row.and_then(|c| c.clone_start_and_serve_ms.as_ref()),
            cur_row.is_some(),
            base_lat,
        );
    }

    if let Some(base_ho) = &baseline.zero_checkpoint_handover.handover_pause_ms {
        check_opt_metric(
            "zero_checkpoint_handover.p50",
            current.zero_checkpoint_handover.handover_pause_ms.as_ref(),
            true,
            base_ho,
        );
    }

    if compared_metrics == 0 {
        if baseline_has_rows {
            let msg =
                "no overlapping measured metrics between current report and non-empty baseline";
            out.push_str(&format!("  [REGRESSION] {msg}\n"));
            regressions.push(msg.to_owned());
        } else {
            out.push_str(
                "  (no overlapping measured metrics between current report and baseline)\n",
            );
        }
    }

    GpuSnapshotComparison {
        compared_metrics,
        regressions,
        summary: out,
    }
}

// ---------------------------------------------------------------------------
// Entry point: self-test & native execution
// ---------------------------------------------------------------------------

pub(super) fn format_percentile_cell(p: Option<&PercentileSummary>) -> String {
    match p {
        Some(s) => format!("{:.2} / {:.2} / {:.2} ms", s.p50, s.p95, s.max),
        None => "N/A".to_owned(),
    }
}

pub(super) fn opt_percentile_to_json(p: Option<&PercentileSummary>) -> String {
    match p {
        None => "null".to_owned(),
        Some(s) => {
            let samples: Vec<String> = s.samples.iter().map(|v| format!("{v:.3}")).collect();
            format!(
                "{{\"p50\":{:.3},\"p95\":{:.3},\"max\":{:.3},\"samples\":[{}]}}",
                s.p50,
                s.p95,
                s.max,
                samples.join(",")
            )
        }
    }
}

pub(super) fn reject_unknown_fields(
    obj: &Map<String, Value>,
    ctx: &str,
    allowed: &[&str],
) -> Result<(), String> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown JSON field `{key}` in {ctx}"));
        }
    }
    Ok(())
}

pub(super) fn opt_percentile_from_json(val: &Value) -> Result<Option<PercentileSummary>, String> {
    match val {
        Value::Null => Ok(None),
        v => {
            let obj = json_as_object(v, "percentile summary")?;
            reject_unknown_fields(obj, "percentile summary", &["p50", "p95", "max", "samples"])?;
            let p50 = json_req_f64(obj, "p50")?;
            let p95 = json_req_f64(obj, "p95")?;
            let max = json_req_f64(obj, "max")?;
            let mut samples = Vec::new();
            for item in json_req_array(obj, "samples")? {
                samples.push(json_as_f64(item, "sample")?);
            }
            Ok(Some(PercentileSummary {
                p50,
                p95,
                max,
                samples,
            }))
        }
    }
}
