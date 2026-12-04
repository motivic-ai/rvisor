//! Schema upgrade registry, chain resolution, and migration planning.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rvisor_kernel_table::{AdditiveZeroUpgrade, TableSchemaDescriptor, TableSchemaUpgrade};

use crate::error::SnapshotError;

use super::activation::{
    SchemaActivationPlan, SchemaActivationState, SchemaActivationTransition, SchemaHopSummary,
    SchemaMigrationAudit, SchemaPhase,
};
use super::chain::ChainedTableUpgrade;
use super::step::{
    ArcTableUpgrade, MultiHopSchemaStep, RegisteredStep, RegisteredUpgradeKind, StepAsTableUpgrade,
};
use super::table_schema_digest;

/// Registry mapping `(table_name, from_schema_epoch)` to registered schema
/// upgrade steps (supporting single-hop S2 [`TableSchemaUpgrade`],
/// [`AdditiveZeroUpgrade`], and multi-hop chains `v1 -> v2 -> v3`),
/// add-then-switch feature activation states (M8 U4), and `min_build`
/// compatibility enforcement.
#[derive(Default)]
pub struct SchemaRegistry {
    steps: HashMap<(String, u32), RegisteredStep>,
    /// Validated add-then-switch activation lifecycles keyed by
    /// `(table_name, feature_name)`.
    activations: HashMap<(String, String), SchemaActivationState>,
    /// Optional fallback allowing automatic [`AdditiveZeroUpgrade`] when no
    /// explicit step is registered for `(table_name, from_epoch)`.
    fallback_additive_zero: bool,
}

impl SchemaRegistry {
    /// Create an empty [`SchemaRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable automatic [`AdditiveZeroUpgrade`] fallback for
    /// unregistered forward upgrades.
    pub fn with_fallback_additive_zero(mut self, enabled: bool) -> Self {
        self.fallback_additive_zero = enabled;
        self
    }

    /// Enforce `manifest.min_build <= current_build`.
    pub fn check_build_compat(min_build: u32, current_build: u32) -> Result<(), SnapshotError> {
        if min_build > current_build {
            return Err(SnapshotError::IncompatibleBuild {
                required: min_build,
                current: current_build,
            });
        }
        Ok(())
    }

    /// Register an S2 [`TableSchemaUpgrade`] stepping `(table_name, from_epoch)`
    /// directly to `from_epoch + 1`.
    pub fn register(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        upgrade: Box<dyn TableSchemaUpgrade + Send + Sync>,
    ) {
        self.register_step_with_schema(
            table_name,
            from_epoch,
            from_epoch.saturating_add(1),
            None,
            upgrade,
        );
    }

    /// Register an S2 [`TableSchemaUpgrade`] stepping `(table_name, from_epoch)`
    /// to `to_epoch`, with an optional intermediate `target_schema` for multi-hop
    /// chaining.
    pub fn register_step_with_schema(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        to_epoch: u32,
        target_schema: Option<TableSchemaDescriptor>,
        upgrade: Box<dyn TableSchemaUpgrade + Send + Sync>,
    ) {
        self.steps.insert(
            (table_name.into(), from_epoch),
            RegisteredStep {
                from_epoch,
                to_epoch,
                target_schema,
                kind: RegisteredUpgradeKind::Direct(Arc::from(upgrade)),
            },
        );
    }

    /// Register a composable [`MultiHopSchemaStep`] stepping
    /// `(table_name, from_epoch)` to `to_epoch`. Provide `target_schema` when
    /// this step sits before another hop in a multi-hop chain (`v1 -> v2 -> v3`).
    pub fn register_multi_hop_step(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        to_epoch: u32,
        target_schema: Option<TableSchemaDescriptor>,
        step: Box<dyn MultiHopSchemaStep>,
    ) {
        self.steps.insert(
            (table_name.into(), from_epoch),
            RegisteredStep {
                from_epoch,
                to_epoch,
                target_schema,
                kind: RegisteredUpgradeKind::MultiHop(Arc::from(step)),
            },
        );
    }

    /// Convenience helper registering S2's built-in [`AdditiveZeroUpgrade`] for
    /// `(table_name, from_epoch -> to_epoch)`.
    pub fn register_additive_zero(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        to_epoch: u32,
        target_schema: Option<TableSchemaDescriptor>,
        allow_drop_unknown_columns: bool,
    ) {
        let up = AdditiveZeroUpgrade::new().with_drop_unknown_columns(allow_drop_unknown_columns);
        self.register_step_with_schema(
            table_name,
            from_epoch,
            to_epoch,
            target_schema,
            Box::new(up),
        );
    }

    /// Resolve an upgrade plan for `table_name` from `from_epoch` to `to_epoch`.
    ///
    /// - Returns `Ok(None)` when `from_epoch == to_epoch` (exact match).
    /// - Returns `Ok(Some(upgrade))` for a single registered hop OR a composed
    ///   multi-hop chain (`v1 -> v2 -> ... -> to_epoch`).
    /// - Returns [`SnapshotError::SchemaUpgradeMissing`] if no path exists.
    pub fn resolve_upgrade(
        &self,
        table_name: &str,
        from_epoch: u32,
        to_epoch: u32,
    ) -> Result<Option<Box<dyn TableSchemaUpgrade + Send + Sync>>, SnapshotError> {
        if from_epoch == to_epoch {
            return Ok(None);
        }

        let mut chain: Vec<RegisteredStep> = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cursor = from_epoch;

        while cursor != to_epoch {
            if !visited.insert(cursor) {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch,
                    reason: format!("cycle detected at schema epoch {cursor}"),
                });
            }
            let Some(step) = self.steps.get(&(table_name.to_owned(), cursor)) else {
                if chain.is_empty() && self.fallback_additive_zero && from_epoch < to_epoch {
                    return Ok(Some(Box::new(AdditiveZeroUpgrade::new())));
                }
                return Err(SnapshotError::SchemaUpgradeMissing {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch,
                });
            };
            cursor = step.to_epoch;
            chain.push(step.clone());
        }

        if chain.len() == 1 {
            let single = chain.pop().unwrap();
            let boxed: Box<dyn TableSchemaUpgrade + Send + Sync> = match single.kind {
                RegisteredUpgradeKind::Direct(u) => Box::new(ArcTableUpgrade(u)),
                RegisteredUpgradeKind::MultiHop(s) => Box::new(StepAsTableUpgrade { step: s }),
            };
            return Ok(Some(boxed));
        }

        // Validate that every intermediate hop carries its `target_schema`.
        for hop in &chain[..chain.len() - 1] {
            if hop.target_schema.is_none() {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch,
                    reason: format!(
                        "intermediate upgrade step v{} -> v{} is missing target_schema",
                        hop.from_epoch, hop.to_epoch
                    ),
                });
            }
        }

        Ok(Some(Box::new(ChainedTableUpgrade::new(chain))))
    }

    // -----------------------------------------------------------------------
    // U4: Add-then-switch activation lifecycle & migration audit
    // -----------------------------------------------------------------------

    /// Enforce roll-forward-only schema compatibility (`contracts.md` §9):
    /// a build at `target_epoch` can load manifests from any `source_epoch <= target_epoch`
    /// via chained upgrade steps, and MUST reject `source_epoch > target_epoch`.
    pub fn check_epoch_roll_forward(
        table_name: &str,
        source_epoch: u32,
        target_epoch: u32,
    ) -> Result<(), SnapshotError> {
        if source_epoch > target_epoch {
            return Err(SnapshotError::SchemaUpgradeFailed {
                table_name: table_name.to_owned(),
                from_epoch: source_epoch,
                to_epoch: target_epoch,
                reason: format!(
                    "roll-forward-only violation: cannot downgrade schema epoch {source_epoch} -> {target_epoch}"
                ),
            });
        }
        Ok(())
    }

    /// Register or advance an add-then-switch lifecycle transition for
    /// `(table_name, feature_name)` at `epoch` (`M8 U4`).
    ///
    /// - The first transition for a `(table_name, feature_name)` MUST be
    ///   [`SchemaPhase::Added`].
    /// - Subsequent transitions MUST progress monotonically one step at a time
    ///   (`Added -> Switched -> Retired`) at strictly increasing `epoch`s.
    /// - Invalid skips (e.g. `Added -> Retired`), downgrades (`Switched -> Added`),
    ///   or non-increasing epochs return [`SnapshotError::SchemaUpgradeFailed`].
    pub fn register_activation(
        &mut self,
        table_name: impl Into<String>,
        feature_name: impl Into<String>,
        epoch: u32,
        phase: SchemaPhase,
    ) -> Result<&SchemaActivationState, SnapshotError> {
        let table = table_name.into();
        let feature = feature_name.into();
        let key = (table.clone(), feature.clone());

        if let Some(existing) = self.activations.get_mut(&key) {
            existing.advance(phase, epoch)?;
        } else {
            if phase != SchemaPhase::Added {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table,
                    from_epoch: epoch,
                    to_epoch: epoch,
                    reason: format!(
                        "initial add-then-switch activation for `{feature}` must start in \
                         SchemaPhase::Added (got {phase:?})"
                    ),
                });
            }
            self.activations.insert(
                key.clone(),
                SchemaActivationState::new(table, feature, epoch),
            );
        }

        Ok(self
            .activations
            .get(&key)
            .expect("activation just inserted or updated"))
    }

    /// Look up the registered add-then-switch activation state for
    /// `(table_name, feature_name)`.
    pub fn activation_state(
        &self,
        table_name: &str,
        feature_name: &str,
    ) -> Option<&SchemaActivationState> {
        self.activations
            .get(&(table_name.to_owned(), feature_name.to_owned()))
    }

    /// Return all registered add-then-switch activation states for `table_name`,
    /// sorted deterministically by `feature_name`.
    pub fn table_activations(&self, table_name: &str) -> Vec<&SchemaActivationState> {
        let mut out: Vec<&SchemaActivationState> = self
            .activations
            .values()
            .filter(|a| a.table_name == table_name)
            .collect();
        out.sort_by(|a, b| a.feature_name.cmp(&b.feature_name));
        out
    }

    /// Compute the exact ordered roll-forward upgrade plan and add-then-switch
    /// lifecycle report for `table_name` from `from_epoch` to `target_epoch`.
    ///
    /// Rejects:
    /// - downgrades (`from_epoch > target_epoch`),
    /// - cycles or non-forward hops (`step.to_epoch <= step.from_epoch`),
    /// - overshooting hops (`step.to_epoch > target_epoch`),
    /// - missing steps / gaps (`SnapshotError::SchemaUpgradeMissing`), and
    /// - intermediate multi-hop steps missing `target_schema`.
    pub fn plan_activation(
        &self,
        table_name: &str,
        from_epoch: u32,
        target_epoch: u32,
    ) -> Result<SchemaActivationPlan, SnapshotError> {
        let chain = self.resolve_roll_forward_chain(table_name, from_epoch, target_epoch)?;

        let hops: Vec<SchemaHopSummary> = chain
            .iter()
            .map(|step| SchemaHopSummary {
                from_epoch: step.from_epoch,
                to_epoch: step.to_epoch,
                has_target_schema: step.target_schema.is_some(),
                target_schema_digest: step.target_schema.as_ref().map(table_schema_digest),
            })
            .collect();

        let mut transitions_in_range = Vec::new();
        let mut dual_write_features = Vec::new();
        let mut active_features = Vec::new();
        let mut retired_features = Vec::new();

        for act in self.table_activations(table_name) {
            for &(t_epoch, phase) in &act.history {
                if t_epoch > from_epoch && t_epoch <= target_epoch {
                    transitions_in_range.push(SchemaActivationTransition {
                        table_name: act.table_name.clone(),
                        feature_name: act.feature_name.clone(),
                        epoch: t_epoch,
                        phase,
                    });
                }
            }
            if let Some(phase) = act.phase_at_epoch(target_epoch) {
                match phase {
                    SchemaPhase::Added => dual_write_features.push(act.feature_name.clone()),
                    SchemaPhase::Switched => active_features.push(act.feature_name.clone()),
                    SchemaPhase::Retired => retired_features.push(act.feature_name.clone()),
                }
            }
        }
        transitions_in_range.sort_by(|a, b| {
            a.epoch
                .cmp(&b.epoch)
                .then_with(|| a.feature_name.cmp(&b.feature_name))
        });

        Ok(SchemaActivationPlan {
            table_name: table_name.to_owned(),
            from_epoch,
            target_epoch,
            hops,
            transitions_in_range,
            dual_write_features,
            active_features,
            retired_features,
        })
    }

    /// Audit a multi-table schema migration targeting `target_epoch`, verifying
    /// roll-forward-only upgrade chains for every `(table_name, from_epoch)` pair.
    pub fn audit_migration(
        &self,
        table_epochs: &[(&str, u32)],
        target_epoch: u32,
    ) -> Result<SchemaMigrationAudit, SnapshotError> {
        let mut table_plans = Vec::with_capacity(table_epochs.len());
        let mut total_steps = 0usize;
        for &(table_name, from_epoch) in table_epochs {
            let plan = self.plan_activation(table_name, from_epoch, target_epoch)?;
            total_steps = total_steps.saturating_add(plan.step_count());
            table_plans.push(plan);
        }
        Ok(SchemaMigrationAudit {
            target_epoch,
            table_plans,
            total_steps,
        })
    }

    /// Resolve a strictly roll-forward upgrade chain (`from_epoch <= target_epoch`)
    /// for `table_name`, rejecting cycles, downgrades, overshoots, gaps, and
    /// intermediate steps missing `target_schema`.
    pub(crate) fn resolve_roll_forward_chain(
        &self,
        table_name: &str,
        from_epoch: u32,
        target_epoch: u32,
    ) -> Result<Vec<RegisteredStep>, SnapshotError> {
        Self::check_epoch_roll_forward(table_name, from_epoch, target_epoch)?;
        if from_epoch == target_epoch {
            return Ok(Vec::new());
        }

        let mut chain: Vec<RegisteredStep> = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cursor = from_epoch;

        while cursor != target_epoch {
            if !visited.insert(cursor) {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!("cycle detected at schema epoch {cursor}"),
                });
            }
            let Some(step) = self.steps.get(&(table_name.to_owned(), cursor)) else {
                if chain.is_empty() && self.fallback_additive_zero {
                    return Ok(vec![RegisteredStep {
                        from_epoch,
                        to_epoch: target_epoch,
                        target_schema: None,
                        kind: RegisteredUpgradeKind::Direct(Arc::new(AdditiveZeroUpgrade::new())),
                    }]);
                }
                return Err(SnapshotError::SchemaUpgradeMissing {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                });
            };
            if step.to_epoch <= step.from_epoch {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!(
                        "non-forward registered step v{} -> v{} violates roll-forward-only invariant",
                        step.from_epoch, step.to_epoch
                    ),
                });
            }
            if step.to_epoch > target_epoch {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!(
                        "registered step v{} -> v{} overshoots target epoch {target_epoch}",
                        step.from_epoch, step.to_epoch
                    ),
                });
            }
            cursor = step.to_epoch;
            chain.push(step.clone());
        }

        // Validate that every intermediate hop carries its `target_schema`.
        for hop in &chain[..chain.len().saturating_sub(1)] {
            if hop.target_schema.is_none() {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!(
                        "intermediate upgrade step v{} -> v{} is missing target_schema",
                        hop.from_epoch, hop.to_epoch
                    ),
                });
            }
        }

        Ok(chain)
    }
}
