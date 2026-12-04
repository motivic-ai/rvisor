use rvisor_protocol::{JobId, PlacementEpoch};

use super::{
    MigrationCrashInjector, MigrationCrashPoint, MigrationError, MigrationFenceAuthority,
    MigrationMessage, MigrationPhase, MigrationTransport, PeerResidueTracker,
    TransientMigrationManifest,
};
use crate::cpu_compat::GuestCpuFeatures;
use crate::error::SnapshotError;

/// Source-side callbacks invoked by [`SourceMigrationDriver`].
pub trait SourceMigrationCallbacks {
    /// Freeze the guest (STW) and produce the [`TransientMigrationManifest`].
    fn freeze_and_build_manifest(&mut self) -> Result<TransientMigrationManifest, MigrationError>;

    /// Thaw and resume the guest on Source after a pre-commit abort/crash while the
    /// lease is still valid. NEVER called after `CommitReceived` or when fenced.
    fn thaw_on_abort(&mut self);

    /// Tear down or fence Source without thawing/resuming the guest.
    fn exit_without_thaw(&mut self);
}

/// Target-side callbacks invoked by [`TargetMigrationDriver`].
pub trait TargetMigrationCallbacks {
    /// Stage the transferred transient manifest (without resuming the guest yet).
    fn stage_manifest(
        &mut self,
        manifest: &TransientMigrationManifest,
    ) -> Result<(), MigrationError>;

    /// Resume the sandbox on Target after `CommitReceived` has been sent and residue
    /// has been installed into `residue_tracker`.
    fn resume_guest(
        &mut self,
        manifest: &TransientMigrationManifest,
        residue_tracker: &PeerResidueTracker,
    ) -> Result<(), MigrationError>;

    /// Discard any staged state if migration aborts before commit.
    fn abort_staged(&mut self);
}

/// Outcome summary returned by [`SourceMigrationDriver::run`].
#[derive(Debug)]
pub struct SourceMigrationOutcome {
    pub final_phase: MigrationPhase,
    /// `true` iff Source still owns the running sandbox (never thawed after commit or fence).
    pub guest_owned_by_source: bool,
    /// `true` iff Source observed `CommitReceived` from Target.
    pub commit_confirmed: bool,
    /// `true` iff Source received the best-effort `CommitAck`.
    pub ack_received: bool,
    /// `true` iff Source thawed the frozen guest on a pre-commit abort.
    pub rolled_back: bool,
    /// `true` iff Source was fenced due to expired lease or leader change mid-move.
    pub fenced: bool,
    /// `true` iff Source tore down without thawing.
    pub exited_without_thaw: bool,
    pub error: Option<MigrationError>,
}

/// Outcome summary returned by [`TargetMigrationDriver::run`].
#[derive(Debug)]
pub struct TargetMigrationOutcome {
    pub final_phase: MigrationPhase,
    /// `true` iff Target owns the running sandbox (`resumed == true`).
    pub guest_owned_by_target: bool,
    /// `true` iff Target resumed the sandbox after sending `CommitReceived`.
    pub resumed: bool,
    /// `true` iff Target sent `CommitAck`.
    pub ack_sent: bool,
    /// `true` iff Target aborted before commit (e.g. CPU mismatch, stale epoch, fence).
    pub aborted: bool,
    /// Installed [`PeerResidueTracker`] populated on commit (empty if aborted).
    pub residue_tracker: PeerResidueTracker,
    pub error: Option<MigrationError>,
}

/// Configuration and driver for the source side of an L1 live migration.
#[derive(Clone, Debug)]
pub struct SourceMigrationDriver {
    pub move_id: u64,
    pub job_id: JobId,
    pub from_epoch: PlacementEpoch,
    pub to_epoch: PlacementEpoch,
    pub cpu_fingerprint: GuestCpuFeatures,
}

impl SourceMigrationDriver {
    /// Construct a new [`SourceMigrationDriver`] targeting `from_epoch + 1`.
    pub fn new(
        move_id: u64,
        job_id: JobId,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        cpu_fingerprint: GuestCpuFeatures,
    ) -> Self {
        Self {
            move_id,
            job_id,
            from_epoch,
            to_epoch,
            cpu_fingerprint,
        }
    }

    /// Execute the source side of the L1 live-migration protocol.
    pub fn run<T: MigrationTransport>(
        &self,
        transport: &mut T,
        fence_authority: &MigrationFenceAuthority,
        injector: &MigrationCrashInjector,
        callbacks: &mut dyn SourceMigrationCallbacks,
    ) -> SourceMigrationOutcome {
        // Pre-prepare crash point (guest has not been frozen yet).
        if let Err(err) = injector.check(MigrationCrashPoint::SourceBeforePrepare) {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        if self.move_id == 0 {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(MigrationError::Protocol("move_id must be non-zero".into())),
            };
        }

        // Validate monotonic epoch transition before sending intent.
        if let Err(err) = fence_authority.verify_epoch_transition(self.from_epoch, self.to_epoch) {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        // Capture the move's initial lease/leader fence so mid-move leader changes are detected.
        let move_fence = fence_authority.current_fence();
        if let Err(err) = fence_authority.verify_fence(&move_fence) {
            transport.close();
            callbacks.exit_without_thaw();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Fenced,
                guest_owned_by_source: false,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: true,
                exited_without_thaw: true,
                error: Some(err),
            };
        }

        // 1. Send `PrepareIntent`.
        let intent = MigrationMessage::PrepareIntent {
            move_id: self.move_id,
            job_id: self.job_id,
            from_epoch: self.from_epoch,
            to_epoch: self.to_epoch,
            cpu_fingerprint: self.cpu_fingerprint,
        };
        if let Err(err) = transport.send_message(&intent) {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        // 2. Await `PrepareAck` (or `Abort`).
        match transport.recv_message() {
            Ok(MigrationMessage::PrepareAck { move_id, to_epoch }) => {
                if move_id != self.move_id {
                    let _ = transport.send_message(&MigrationMessage::Abort {
                        move_id: self.move_id,
                        reason: "move_id mismatch in PrepareAck".into(),
                    });
                    transport.close();
                    return SourceMigrationOutcome {
                        final_phase: MigrationPhase::Aborted,
                        guest_owned_by_source: true,
                        commit_confirmed: false,
                        ack_received: false,
                        rolled_back: false,
                        fenced: false,
                        exited_without_thaw: false,
                        error: Some(MigrationError::MoveIdMismatch {
                            expected: self.move_id,
                            actual: move_id,
                        }),
                    };
                }
                if to_epoch != self.to_epoch {
                    let _ = transport.send_message(&MigrationMessage::Abort {
                        move_id: self.move_id,
                        reason: "to_epoch mismatch in PrepareAck".into(),
                    });
                    transport.close();
                    return SourceMigrationOutcome {
                        final_phase: MigrationPhase::Aborted,
                        guest_owned_by_source: true,
                        commit_confirmed: false,
                        ack_received: false,
                        rolled_back: false,
                        fenced: false,
                        exited_without_thaw: false,
                        error: Some(MigrationError::StalePlacementEpoch {
                            expected_min: self.to_epoch,
                            actual: to_epoch,
                        }),
                    };
                }
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                transport.close();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Aborted,
                    guest_owned_by_source: true,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: false,
                    exited_without_thaw: false,
                    error: Some(MigrationError::AbortedByPeer(reason)),
                };
            }
            Ok(other) => {
                transport.close();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Aborted,
                    guest_owned_by_source: true,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: false,
                    exited_without_thaw: false,
                    error: Some(MigrationError::Protocol(format!(
                        "expected PrepareAck or Abort, got {other:?}"
                    ))),
                };
            }
            Err(err) => {
                transport.close();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Aborted,
                    guest_owned_by_source: true,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: false,
                    exited_without_thaw: false,
                    error: Some(err),
                };
            }
        }

        // Crash point before STW freeze (guest still running on Source).
        if let Err(err) = injector.check(MigrationCrashPoint::SourceBeforeFreeze) {
            let _ = transport.send_message(&MigrationMessage::Abort {
                move_id: self.move_id,
                reason: err.to_string(),
            });
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        // Helper for pre-commit rollback once guest is frozen.
        // Re-checks the lease/leader fence before thawing so a fenced worker NEVER thaws.
        let abort_frozen = |transport: &mut T,
                            callbacks: &mut dyn SourceMigrationCallbacks,
                            send_abort: bool,
                            err: MigrationError|
         -> SourceMigrationOutcome {
            if send_abort {
                let _ = transport.send_message(&MigrationMessage::Abort {
                    move_id: self.move_id,
                    reason: err.to_string(),
                });
            }
            transport.close();
            if let Err(fence_err) = fence_authority.verify_fence(&move_fence) {
                callbacks.exit_without_thaw();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Fenced,
                    guest_owned_by_source: false,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: true,
                    exited_without_thaw: true,
                    error: Some(fence_err),
                };
            }
            callbacks.thaw_on_abort();
            SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: true,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            }
        };

        // Helper for fencing when lease expired or leader changed mid-move.
        let fence_frozen = |transport: &mut T,
                            callbacks: &mut dyn SourceMigrationCallbacks,
                            err: MigrationError|
         -> SourceMigrationOutcome {
            let _ = transport.send_message(&MigrationMessage::Abort {
                move_id: self.move_id,
                reason: err.to_string(),
            });
            transport.close();
            callbacks.exit_without_thaw();
            SourceMigrationOutcome {
                final_phase: MigrationPhase::Fenced,
                guest_owned_by_source: false,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: true,
                exited_without_thaw: true,
                error: Some(err),
            }
        };

        // 3. Freeze guest (STW) and build transient manifest.
        let manifest = match callbacks.freeze_and_build_manifest() {
            Ok(m) => m,
            Err(err) => return abort_frozen(transport, callbacks, true, err),
        };
        if let Err(err) = manifest.validate() {
            return abort_frozen(transport, callbacks, true, err.into());
        }
        if manifest.move_id != self.move_id {
            return abort_frozen(
                transport,
                callbacks,
                true,
                MigrationError::MoveIdMismatch {
                    expected: self.move_id,
                    actual: manifest.move_id,
                },
            );
        }
        if manifest.job_id != self.job_id {
            return abort_frozen(
                transport,
                callbacks,
                true,
                MigrationError::JobIdMismatch {
                    expected: self.job_id,
                    actual: manifest.job_id,
                },
            );
        }
        if manifest.placement_epoch != self.to_epoch {
            return abort_frozen(
                transport,
                callbacks,
                true,
                MigrationError::StalePlacementEpoch {
                    expected_min: self.to_epoch,
                    actual: manifest.placement_epoch,
                },
            );
        }

        // Inject mid-move leader change if armed.
        if injector.trigger_if_armed(MigrationCrashPoint::LeaderChangedMidMove) {
            let _ = fence_authority.advance_leader_term();
        }
        if let Err(err) = fence_authority.verify_fence(&move_fence) {
            return fence_frozen(transport, callbacks, err);
        }

        // 4. Send `FreezeAndManifest`.
        let freeze_msg = MigrationMessage::FreezeAndManifest {
            transient_manifest: manifest,
            lease_fence: move_fence,
        };
        if let Err(err) = transport.send_message(&freeze_msg) {
            return abort_frozen(transport, callbacks, false, err);
        }

        // 5. Await `TargetReady` (or `Abort`).
        match transport.recv_message() {
            Ok(MigrationMessage::TargetReady { move_id, to_epoch }) => {
                if move_id != self.move_id {
                    return abort_frozen(
                        transport,
                        callbacks,
                        true,
                        MigrationError::MoveIdMismatch {
                            expected: self.move_id,
                            actual: move_id,
                        },
                    );
                }
                if to_epoch != self.to_epoch {
                    return abort_frozen(
                        transport,
                        callbacks,
                        true,
                        MigrationError::StalePlacementEpoch {
                            expected_min: self.to_epoch,
                            actual: to_epoch,
                        },
                    );
                }
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    false,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    true,
                    MigrationError::Protocol(format!(
                        "expected TargetReady or Abort, got {other:?}"
                    )),
                );
            }
            Err(err) => {
                return abort_frozen(transport, callbacks, false, err);
            }
        }

        // 6. Final pre-commit lease & leader fence check.
        if injector.trigger_if_armed(MigrationCrashPoint::LeaseExpiredBeforeCommit) {
            fence_authority.expire_lease();
        }
        if let Err(err) = fence_authority.verify_fence(&move_fence) {
            return fence_frozen(transport, callbacks, err);
        }

        // 7. THE SINGLE ATOMIC COMMIT POINT:
        //    Send `Commit` and await `CommitReceived`.
        //    Target sends `CommitReceived` strictly BEFORE resuming the guest, so:
        //    - EOF/Abort before `CommitReceived` guarantees Target never resumed -> safe to thaw.
        //    - Observing `CommitReceived` guarantees Target is resuming -> Source MUST NEVER thaw!
        let commit_msg = MigrationMessage::Commit {
            move_id: self.move_id,
            to_epoch: self.to_epoch,
            lease_fence: move_fence,
        };
        if let Err(err) = transport.send_message(&commit_msg) {
            return abort_frozen(transport, callbacks, false, err);
        }

        match transport.recv_message() {
            Ok(MigrationMessage::CommitReceived { move_id, to_epoch })
                if move_id == self.move_id && to_epoch == self.to_epoch => {}
            Ok(MigrationMessage::CommitReceived { move_id, to_epoch }) => {
                let err = if move_id != self.move_id {
                    MigrationError::MoveIdMismatch {
                        expected: self.move_id,
                        actual: move_id,
                    }
                } else {
                    MigrationError::StalePlacementEpoch {
                        expected_min: self.to_epoch,
                        actual: to_epoch,
                    }
                };
                return abort_frozen(transport, callbacks, false, err);
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    false,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    false,
                    MigrationError::Protocol(format!(
                        "expected CommitReceived after Commit, got {other:?}"
                    )),
                );
            }
            Err(err) => {
                // Target died before sending `CommitReceived` (e.g. `TargetAfterReadyBeforeCommit`):
                // Target NEVER resumed -> Source safely rolls back and thaws (zero orphan).
                return abort_frozen(transport, callbacks, false, err);
            }
        }

        // Commit is confirmed! Advance epoch and NEVER thaw Source from here onward.
        fence_authority.advance_epoch(self.to_epoch);

        if let Err(err) = injector.check(MigrationCrashPoint::SourceAfterSendCommitBeforeAck) {
            transport.close();
            callbacks.exit_without_thaw();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::SourceExited,
                guest_owned_by_source: false,
                commit_confirmed: true,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: true,
                error: Some(err),
            };
        }

        // 8. Best-effort wait for `CommitAck`. Loss of `CommitAck` MUST NOT thaw Source.
        let (ack_received, ack_err) = match transport.recv_message() {
            Ok(MigrationMessage::CommitAck { move_id, to_epoch })
                if move_id == self.move_id && to_epoch == self.to_epoch =>
            {
                (true, None)
            }
            Ok(MigrationMessage::CommitAck { move_id, to_epoch }) => {
                let err = if move_id != self.move_id {
                    MigrationError::MoveIdMismatch {
                        expected: self.move_id,
                        actual: move_id,
                    }
                } else {
                    MigrationError::StalePlacementEpoch {
                        expected_min: self.to_epoch,
                        actual: to_epoch,
                    }
                };
                (false, Some(err))
            }
            Ok(other) => (
                false,
                Some(MigrationError::Protocol(format!(
                    "expected CommitAck after CommitReceived, got {other:?}"
                ))),
            ),
            Err(err) => (false, Some(err)),
        };

        callbacks.exit_without_thaw();
        SourceMigrationOutcome {
            final_phase: MigrationPhase::SourceExited,
            guest_owned_by_source: false,
            commit_confirmed: true,
            ack_received,
            rolled_back: false,
            fenced: false,
            exited_without_thaw: true,
            error: ack_err,
        }
    }
}

/// Configuration and driver for the target side of an L1 live migration.
#[derive(Clone, Debug)]
pub struct TargetMigrationDriver {
    /// Target host's CPU feature view used to validate `PrepareIntent::cpu_fingerprint`.
    pub host_cpu: GuestCpuFeatures,
}

impl TargetMigrationDriver {
    /// Construct a new [`TargetMigrationDriver`] with the target host's CPU features.
    pub const fn new(host_cpu: GuestCpuFeatures) -> Self {
        Self { host_cpu }
    }

    /// Execute the target side of the L1 live-migration protocol.
    pub fn run<T: MigrationTransport>(
        &self,
        transport: &mut T,
        fence_authority: &MigrationFenceAuthority,
        injector: &MigrationCrashInjector,
        callbacks: &mut dyn TargetMigrationCallbacks,
    ) -> TargetMigrationOutcome {
        let residue_tracker = PeerResidueTracker::new();

        let abort_target = |transport: &mut T,
                            callbacks: &mut dyn TargetMigrationCallbacks,
                            residue_tracker: PeerResidueTracker,
                            move_id: Option<u64>,
                            err: MigrationError|
         -> TargetMigrationOutcome {
            if let Some(id) = move_id {
                let _ = transport.send_message(&MigrationMessage::Abort {
                    move_id: id,
                    reason: err.to_string(),
                });
            }
            transport.close();
            callbacks.abort_staged();
            TargetMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_target: false,
                resumed: false,
                ack_sent: false,
                aborted: true,
                residue_tracker,
                error: Some(err),
            }
        };

        // 1. Receive `PrepareIntent`.
        let (move_id, job_id, from_epoch, to_epoch, cpu_fingerprint) =
            match transport.recv_message() {
                Ok(MigrationMessage::PrepareIntent {
                    move_id,
                    job_id,
                    from_epoch,
                    to_epoch,
                    cpu_fingerprint,
                }) => (move_id, job_id, from_epoch, to_epoch, cpu_fingerprint),
                Ok(MigrationMessage::Abort { reason, .. }) => {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        None,
                        MigrationError::AbortedByPeer(reason),
                    );
                }
                Ok(other) => {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        None,
                        MigrationError::Protocol(format!("expected PrepareIntent, got {other:?}")),
                    );
                }
                Err(err) => {
                    return abort_target(transport, callbacks, residue_tracker, None, err);
                }
            };

        if move_id == 0 {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::Protocol("move_id must be non-zero".into()),
            );
        }

        // Validate monotonic epoch transition (`to_epoch == from_epoch + 1`) and epoch floor.
        if let Err(err) = fence_authority.verify_epoch_transition(from_epoch, to_epoch) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Fail-closed on incompatible CPU fingerprint (or any CPU validation error)!
        if let Err(err) = cpu_fingerprint.is_compatible_with_host(&self.host_cpu) {
            let mig_err = match err {
                SnapshotError::IncompatibleGuestCpu(reason) => {
                    MigrationError::IncompatibleCpu(reason)
                }
                other => MigrationError::Snapshot(other),
            };
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                mig_err,
            );
        }

        // Crash point before sending `PrepareAck`.
        if let Err(err) = injector.check(MigrationCrashPoint::TargetBeforePrepareAck) {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 2. Send `PrepareAck`.
        if let Err(err) =
            transport.send_message(&MigrationMessage::PrepareAck { move_id, to_epoch })
        {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 3. Receive `FreezeAndManifest`.
        let (manifest, freeze_fence) = match transport.recv_message() {
            Ok(MigrationMessage::FreezeAndManifest {
                transient_manifest,
                lease_fence,
            }) => (transient_manifest, lease_fence),
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    None,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    Some(move_id),
                    MigrationError::Protocol(format!(
                        "expected FreezeAndManifest or Abort, got {other:?}"
                    )),
                );
            }
            Err(err) => {
                return abort_target(transport, callbacks, residue_tracker, None, err);
            }
        };

        if let Err(err) = manifest.validate() {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                err.into(),
            );
        }
        if manifest.move_id != move_id {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::MoveIdMismatch {
                    expected: move_id,
                    actual: manifest.move_id,
                },
            );
        }
        if manifest.job_id != job_id {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::JobIdMismatch {
                    expected: job_id,
                    actual: manifest.job_id,
                },
            );
        }
        if manifest.placement_epoch != to_epoch {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::StalePlacementEpoch {
                    expected_min: to_epoch,
                    actual: manifest.placement_epoch,
                },
            );
        }
        if let Err(err) = fence_authority.verify_fence(&freeze_fence) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Stage manifest (guest NOT resumed yet).
        if let Err(err) = callbacks.stage_manifest(&manifest) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Crash point before sending `TargetReady`.
        if let Err(err) = injector.check(MigrationCrashPoint::TargetBeforeReady) {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 4. Send `TargetReady`.
        if let Err(err) =
            transport.send_message(&MigrationMessage::TargetReady { move_id, to_epoch })
        {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // Crash point after sending `TargetReady` and strictly BEFORE reading `Commit`.
        if let Err(err) = injector.check(MigrationCrashPoint::TargetAfterReadyBeforeCommit) {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 5. Await `Commit` (or `Abort` / EOF). Target NEVER resumes without `Commit`!
        let commit_fence = match transport.recv_message() {
            Ok(MigrationMessage::Commit {
                move_id: rx_move_id,
                to_epoch: rx_epoch,
                lease_fence,
            }) => {
                if rx_move_id != move_id {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        Some(move_id),
                        MigrationError::MoveIdMismatch {
                            expected: move_id,
                            actual: rx_move_id,
                        },
                    );
                }
                if rx_epoch != to_epoch {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        Some(move_id),
                        MigrationError::StalePlacementEpoch {
                            expected_min: to_epoch,
                            actual: rx_epoch,
                        },
                    );
                }
                lease_fence
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    None,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    Some(move_id),
                    MigrationError::Protocol(format!("expected Commit or Abort, got {other:?}")),
                );
            }
            Err(err) => {
                return abort_target(transport, callbacks, residue_tracker, None, err);
            }
        };

        // Re-verify lease, leader fence, and monotonic epoch transition on `Commit`
        // before registering residue.
        if let Err(err) = fence_authority.verify_fence(&commit_fence) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }
        if let Err(err) = fence_authority.verify_epoch_transition(from_epoch, to_epoch) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Register unpulled peer ranges into `residue_tracker` before sending `CommitReceived`
        // so any registration error aborts cleanly before ownership transfers.
        if let Err(err) = residue_tracker.register_manifest(&manifest) {
            return abort_target(
                transport,
                callbacks,
                PeerResidueTracker::new(),
                Some(move_id),
                err.into(),
            );
        }

        // Atomically re-check fence + epoch and reserve the in-flight commit slot right before
        // sending `CommitReceived` so concurrent duplicate moves sharing `fence_authority`
        // are fenced cleanly without advancing `min_placement_epoch` prematurely.
        let commit_guard =
            match fence_authority.try_begin_commit_epoch(from_epoch, to_epoch, &commit_fence) {
                Ok(guard) => guard,
                Err(err) => {
                    return abort_target(
                        transport,
                        callbacks,
                        PeerResidueTracker::new(),
                        Some(move_id),
                        err,
                    );
                }
            };

        // 6. Send `CommitReceived` strictly BEFORE resuming the sandbox!
        //    If sending fails, Source will not observe `CommitReceived` and will roll back,
        //    so Target drops `commit_guard` (leaving `min_placement_epoch == from_epoch`),
        //    MUST NOT resume, and aborted outcomes return an empty `residue_tracker`.
        if let Err(err) =
            transport.send_message(&MigrationMessage::CommitReceived { move_id, to_epoch })
        {
            drop(commit_guard);
            return abort_target(transport, callbacks, PeerResidueTracker::new(), None, err);
        }

        // `CommitReceived` succeeded: finalize the epoch advancement immediately before
        // resuming the guest.
        commit_guard.commit();

        // 7. Resume the sandbox on Target!
        if let Err(err) = callbacks.resume_guest(&manifest, &residue_tracker) {
            transport.close();
            return TargetMigrationOutcome {
                final_phase: MigrationPhase::Committed,
                guest_owned_by_target: false,
                resumed: false,
                ack_sent: false,
                aborted: false,
                residue_tracker,
                error: Some(err),
            };
        }

        // Post-commit crash point before sending `CommitAck`. Guest IS running on Target!
        if let Err(err) = injector.check(MigrationCrashPoint::TargetAfterCommitBeforeAck) {
            transport.close();
            return TargetMigrationOutcome {
                final_phase: MigrationPhase::Committed,
                guest_owned_by_target: true,
                resumed: true,
                ack_sent: false,
                aborted: false,
                residue_tracker,
                error: Some(err),
            };
        }

        // 8. Best-effort `CommitAck`.
        let ack_sent = transport
            .send_message(&MigrationMessage::CommitAck { move_id, to_epoch })
            .is_ok();

        TargetMigrationOutcome {
            final_phase: MigrationPhase::Committed,
            guest_owned_by_target: true,
            resumed: true,
            ack_sent,
            aborted: false,
            residue_tracker,
            error: None,
        }
    }
}
