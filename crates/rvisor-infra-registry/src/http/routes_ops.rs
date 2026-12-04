//! HTTP route handlers for GC runs, replication status, and region evacuation/state control.

use std::sync::Arc;

use rvisor_blob::{EvacuationConfig, EvacuationReport};
use rvisor_common::json::Value as JsonValue;

use crate::family::{FamilyCollector, FamilyGcReport};
use crate::gc::GcReport;
use crate::region::{
    RegionHealthState, RegionReplicationController, RegionStateTransition, ReplicationStatus,
};

use super::wire::{
    format_string_array_json, is_valid_segment, json_escape, map_registry_error, parse_json_object,
    reject_unknown_json_keys,
};
use super::{HttpResponse, RegistryHttpHandler};

impl RegistryHttpHandler {
    pub(super) fn handle_gc_run(&self) -> HttpResponse {
        match self.gc.collect() {
            Ok(report) => HttpResponse::json(200, "OK", format_gc_report_json(&report)),
            Err(err) => map_registry_error(err),
        }
    }

    #[allow(clippy::result_large_err)]
    fn require_family_collector(&self) -> Result<&Arc<FamilyCollector>, HttpResponse> {
        self.family_collector.as_ref().ok_or_else(|| {
            HttpResponse::json_error(
                503,
                "Service Unavailable",
                "family collector not configured",
            )
        })
    }

    pub(super) fn handle_family_gc_run(&self) -> HttpResponse {
        let collector = match self.require_family_collector() {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        match collector.collect_direct() {
            Ok(report) if report.failed_families.is_empty() => {
                HttpResponse::json(200, "OK", format_family_gc_report_json(&report))
            }
            Ok(report) => HttpResponse::json(
                500,
                "Internal Server Error",
                format_family_gc_report_json(&report),
            ),
            Err(err) => map_registry_error(err),
        }
    }

    #[allow(clippy::result_large_err)]
    fn require_replication(&self) -> Result<&Arc<RegionReplicationController>, HttpResponse> {
        self.replication.as_ref().ok_or_else(|| {
            HttpResponse::json_error(
                501,
                "Not Implemented",
                "region replication controller not configured",
            )
        })
    }

    pub(super) fn handle_get_replication_status(&self) -> HttpResponse {
        let replication = match self.require_replication() {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let status = replication.status();
        HttpResponse::json(200, "OK", format_replication_status_json(&status))
    }

    pub(super) fn handle_region_subpath(
        &self,
        method: &str,
        rest: &str,
        body: &[u8],
    ) -> HttpResponse {
        let Some((region_id, action)) = rest.split_once('/') else {
            return HttpResponse::json_error(404, "Not Found", "unknown /v1/regions endpoint");
        };
        if !is_valid_segment(region_id) {
            return HttpResponse::json_error(400, "Bad Request", "invalid region id");
        }
        match action {
            "state" => match method {
                "POST" => self.handle_post_region_state(region_id, body),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/regions/<id>/state",
                ),
            },
            "evacuate" => match method {
                "POST" => self.handle_post_region_evacuate(region_id, body),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/regions/<id>/evacuate",
                ),
            },
            _ => HttpResponse::json_error(404, "Not Found", "unknown /v1/regions endpoint"),
        }
    }

    fn handle_post_region_state(&self, region_id: &str, body: &[u8]) -> HttpResponse {
        let replication = match self.require_replication() {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(&obj, &["state"]) {
            return resp;
        }
        let state_str = match obj.get("state") {
            Some(JsonValue::String(s)) => s.as_str(),
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'state' must be a string",
                );
            }
            None => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing required field 'state'",
                );
            }
        };
        let state = match RegionHealthState::parse(state_str) {
            Ok(s) => s,
            Err(err) => return map_registry_error(err),
        };
        match replication.set_region_state(region_id, state) {
            Ok(transition) => {
                HttpResponse::json(200, "OK", format_region_state_transition_json(&transition))
            }
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_post_region_evacuate(&self, region_id: &str, body: &[u8]) -> HttpResponse {
        let replication = match self.require_replication() {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &[
                "target_region",
                "max_passes",
                "max_blobs",
                "max_closure_depth",
            ],
        ) {
            return resp;
        }
        let target_region = match obj.get("target_region") {
            Some(JsonValue::String(s)) => s.as_str(),
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'target_region' must be a string",
                );
            }
            None => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing required field 'target_region'",
                );
            }
        };

        let mut cfg = EvacuationConfig::default();
        if let Some(val) = obj.get("max_passes") {
            match val {
                JsonValue::Number(n) => {
                    let Some(raw) = n.as_u64() else {
                        return HttpResponse::json_error(
                            400,
                            "Bad Request",
                            "field 'max_passes' must be an unsigned integer",
                        );
                    };
                    let passes = match u32::try_from(raw)
                        .ok()
                        .and_then(|v| usize::try_from(v).ok())
                    {
                        Some(v) => v,
                        None => {
                            return HttpResponse::json_error(
                                400,
                                "Bad Request",
                                "field 'max_passes' exceeds u32",
                            );
                        }
                    };
                    cfg.max_passes = passes;
                }
                JsonValue::Null => {}
                _ => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'max_passes' must be an unsigned integer",
                    );
                }
            }
        }
        if let Some(val) = obj.get("max_blobs") {
            match val {
                JsonValue::Number(n) => {
                    let Some(raw) = n.as_u64() else {
                        return HttpResponse::json_error(
                            400,
                            "Bad Request",
                            "field 'max_blobs' must be an unsigned integer",
                        );
                    };
                    let blobs = match usize::try_from(raw) {
                        Ok(v) => v,
                        Err(_) => {
                            return HttpResponse::json_error(
                                400,
                                "Bad Request",
                                "field 'max_blobs' exceeds usize",
                            );
                        }
                    };
                    cfg.max_closure_blobs = blobs;
                }
                JsonValue::Null => {}
                _ => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'max_blobs' must be an unsigned integer",
                    );
                }
            }
        }
        if let Some(val) = obj.get("max_closure_depth") {
            match val {
                JsonValue::Number(n) => {
                    let Some(raw) = n.as_u64() else {
                        return HttpResponse::json_error(
                            400,
                            "Bad Request",
                            "field 'max_closure_depth' must be an unsigned integer",
                        );
                    };
                    let depth = match usize::try_from(raw) {
                        Ok(v) => v,
                        Err(_) => {
                            return HttpResponse::json_error(
                                400,
                                "Bad Request",
                                "field 'max_closure_depth' exceeds usize",
                            );
                        }
                    };
                    cfg.max_closure_depth = depth;
                }
                JsonValue::Null => {}
                _ => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'max_closure_depth' must be an unsigned integer",
                    );
                }
            }
        }

        match replication.evacuate_region(region_id, target_region, &cfg) {
            Ok(report) => HttpResponse::json(200, "OK", format_evacuation_report_json(&report)),
            Err(err) => map_registry_error(err),
        }
    }
}

fn format_gc_report_json(report: &GcReport) -> String {
    format!(
        "{{\"mark_start_ms\":{},\"root_count\":{},\"marked_count\":{},\"scanned_count\":{},\"deleted_count\":{},\"deleted_bytes\":{},\"skipped_fresh_count\":{},\"skipped_reserved_count\":{},\"skipped_version_race_count\":{},\"dangling_ref_count\":{}}}\n",
        report.mark_start_unix_ms,
        report.root_count,
        report.marked_count,
        report.scanned_count,
        report.deleted_count,
        report.deleted_bytes,
        report.skipped_fresh_count,
        report.skipped_reserved_count,
        report.skipped_version_race_count,
        report.dangling_refs.len(),
    )
}

fn format_family_gc_report_json(report: &FamilyGcReport) -> String {
    let failed: Vec<String> = report
        .failed_families
        .iter()
        .map(|(fid, err)| {
            format!(
                "{{\"family_id\":{},\"error\":\"{}\"}}",
                fid.0,
                json_escape(err)
            )
        })
        .collect();
    format!(
        "{{\"dead_families_purged\":{},\"live_families_swept\":{},\"blobs_deleted\":{},\"bytes_deleted\":{},\"blobs_condemned_to_staging\":{},\"bytes_condemned_to_staging\":{},\"metadata_bytes_read\":{},\"index_blobs_read\":{},\"max_reclaim_lag_ms\":{},\"failed_families\":[{}]}}\n",
        report.dead_families_purged,
        report.live_families_swept,
        report.blobs_deleted,
        report.bytes_deleted,
        report.blobs_condemned_to_staging,
        report.bytes_condemned_to_staging,
        report.metadata_bytes_read,
        report.index_blobs_read,
        report.max_reclaim_lag_ms,
        failed.join(","),
    )
}

fn format_replication_status_json(status: &ReplicationStatus) -> String {
    let mut groups_json = String::from("{");
    for (idx, (group, members)) in status.groups.iter().enumerate() {
        if idx > 0 {
            groups_json.push(',');
        }
        groups_json.push('"');
        groups_json.push_str(&json_escape(group));
        groups_json.push_str("\":");
        groups_json.push_str(&format_string_array_json(members));
    }
    groups_json.push('}');

    let mut states_json = String::from("{");
    for (idx, (region, state)) in status.region_states.iter().enumerate() {
        if idx > 0 {
            states_json.push(',');
        }
        states_json.push('"');
        states_json.push_str(&json_escape(region));
        states_json.push_str("\":\"");
        states_json.push_str(state.as_str());
        states_json.push('"');
    }
    states_json.push('}');

    let pause_reason = match &status.sweep_pause_reason {
        Some(reason) => format!("\"{}\"", json_escape(reason)),
        None => "null".to_owned(),
    };

    let s = &status.stats;
    format!(
        "{{\"local_region\":\"{}\",\"groups\":{},\"same_group_peers\":{},\"region_states\":{},\"blackout_regions\":{},\"sweep_paused\":{},\"sweep_pause_reason\":{},\"stats\":{{\"enqueued\":{},\"replicated\":{},\"skipped_existing\":{},\"retried\":{},\"failed\":{},\"dropped_queue_full\":{},\"pending\":{},\"eager_fetches\":{},\"eager_fetch_hits\":{},\"blackout_skips\":{}}}}}\n",
        json_escape(&status.local_region),
        groups_json,
        format_string_array_json(&status.same_group_peers),
        states_json,
        format_string_array_json(&status.blackout_regions),
        status.sweep_paused,
        pause_reason,
        s.enqueued,
        s.replicated,
        s.skipped_existing,
        s.retried,
        s.failed,
        s.dropped_queue_full,
        s.pending,
        s.eager_fetches,
        s.eager_fetch_hits,
        s.blackout_skips,
    )
}

fn format_region_state_transition_json(transition: &RegionStateTransition) -> String {
    format!(
        "{{\"region\":\"{}\",\"previous_state\":\"{}\",\"state\":\"{}\",\"blackout\":{}}}\n",
        json_escape(&transition.region),
        transition.previous_state.as_str(),
        transition.state.as_str(),
        transition.blackout,
    )
}

fn format_evacuation_report_json(report: &EvacuationReport) -> String {
    format!(
        "{{\"passes\":{},\"roots_inspected\":{},\"blobs_inspected\":{},\"blobs_copied\":{},\"blobs_already_present\":{},\"bytes_copied\":{},\"converged\":{}}}\n",
        report.passes,
        report.roots_inspected,
        report.blobs_inspected,
        report.blobs_copied,
        report.blobs_already_present,
        report.bytes_copied,
        report.converged,
    )
}
