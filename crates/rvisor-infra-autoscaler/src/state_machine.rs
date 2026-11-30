//! Explicit validated lifecycle state machines for workers, jobs, console/attach sessions,
//! and regions (architecture issue #687, Section 2).
//!
//! Every state machine enforces exhaustive, explicit transitions via `try_transition`, rejecting
//! illegal jumps at runtime with a structured [`TransitionError`].

use std::fmt;

/// Error returned when an illegal lifecycle state transition is attempted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransitionError {
    /// Name of the state machine (e.g., `"WorkerLifecycleState"`).
    pub machine: &'static str,
    /// Human-readable representation of the current state.
    pub from: String,
    /// Human-readable representation of the attempted target state.
    pub to: String,
    /// Short explanation of why the transition is disallowed.
    pub reason: &'static str,
}

impl TransitionError {
    pub(crate) fn new(
        machine: &'static str,
        from: impl fmt::Debug,
        to: impl fmt::Debug,
        reason: &'static str,
    ) -> Self {
        Self {
            machine,
            from: format!("{from:?}"),
            to: format!("{to:?}"),
            reason,
        }
    }
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "illegal {} transition {} -> {}: {}",
            self.machine, self.from, self.to, self.reason
        )
    }
}

impl std::error::Error for TransitionError {}

/// Monotonic node image / binary version metadata (`vN`), kept local so this crate has no
/// dependency on unmerged AMI builder crates while remaining wire-compatible with `u64` versions.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct NodeBinaryVersion(pub u64);

impl NodeBinaryVersion {
    /// Construct a new [`NodeBinaryVersion`].
    pub const fn new(version: u64) -> Self {
        Self(version)
    }

    /// Underlying numeric version counter.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Return the next monotonic version (`self.0.saturating_add(1)`).
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for NodeBinaryVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// Reason a worker entered [`WorkerLifecycleState::Draining`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum DrainReason {
    /// Cloud provider emitted a spot interruption / reclaim notice with a hard deadline.
    SpotInterruption,
    /// Autoscaler selected an idle worker for scale-down.
    IdleScaleDown,
    /// Operator explicitly initiated evacuation.
    OpsRequested,
    /// Rolling upgrade / AMI replacement evacuation.
    Upgrade,
    /// Scheduled host or cloud maintenance.
    Maintenance,
    /// Worker health checks degraded beyond threshold.
    HealthDegraded,
}

/// Explicit worker lifecycle state machine (#687 Section 2).
///
/// Primary lifecycle path:
/// `Provisioning -> Attesting -> Joining -> Active <-> Upgrading -> {Cordoned, Draining} -> Drained -> Terminating -> Terminated | Lost`
///
/// Crucial invariant:
/// - [`WorkerLifecycleState::Cordoned`] is **ops-only**: no new placements are scheduled on the
///   worker, existing jobs remain undisturbed, and the autoscaler **never** auto-terminates it.
/// - [`WorkerLifecycleState::Draining`] actively evacuates running jobs with an explicit
///   `(reason, deadline_unix_ms)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WorkerLifecycleState {
    /// Cloud instance launched and booting.
    Provisioning,
    /// Worker is performing node attestation / identity verification.
    Attesting,
    /// Worker is joining regional membership and reporting capabilities.
    Joining,
    /// Worker is healthy and accepting new placements.
    Active,
    /// Worker is performing an in-place binary/runtime upgrade to `target_version`.
    Upgrading { target_version: NodeBinaryVersion },
    /// Ops-only cordon: no new placements, existing jobs undisturbed, never auto-terminated.
    Cordoned,
    /// Actively evacuating jobs before termination.
    Draining {
        reason: DrainReason,
        deadline_unix_ms: u64,
    },
    /// All jobs evacuated; ready for instance termination.
    Drained,
    /// Cloud termination has been requested and is in flight.
    Terminating,
    /// Cloud instance confirmed terminated (terminal).
    Terminated,
    /// Worker disappeared (heartbeat timeout or cloud disappearance) (terminal).
    Lost,
}

impl WorkerLifecycleState {
    /// Returns `true` if the scheduler may place new jobs on a worker in this state.
    pub const fn accepts_placements(&self) -> bool {
        matches!(self, Self::Active)
    }

    /// Returns `true` if the worker is ops-cordoned.
    pub const fn is_cordoned(&self) -> bool {
        matches!(self, Self::Cordoned)
    }

    /// Returns `true` if the autoscaler is permitted to manage/terminate this worker.
    ///
    /// [`WorkerLifecycleState::Cordoned`] and [`WorkerLifecycleState::Upgrading`] are protected
    /// from automatic autoscaler termination; terminal states cannot be terminated again.
    pub const fn allows_autoscaler_termination(&self) -> bool {
        match self {
            Self::Provisioning
            | Self::Attesting
            | Self::Joining
            | Self::Active
            | Self::Draining { .. }
            | Self::Drained
            | Self::Terminating => true,
            Self::Upgrading { .. } | Self::Cordoned | Self::Terminated | Self::Lost => false,
        }
    }

    /// Returns `true` if this state is terminal (`Terminated` or `Lost`).
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminated | Self::Lost)
    }

    /// Attempt to transition from `self` to `next`, returning an error on any illegal jump.
    pub fn try_transition(self, next: Self) -> Result<Self, TransitionError> {
        let allowed = match (self, next) {
            // Terminal states cannot transition anywhere.
            (Self::Terminated, _) => {
                return Err(TransitionError::new(
                    "WorkerLifecycleState",
                    self,
                    next,
                    "Terminated is a terminal state",
                ));
            }
            (Self::Lost, _) => {
                return Err(TransitionError::new(
                    "WorkerLifecycleState",
                    self,
                    next,
                    "Lost is a terminal state",
                ));
            }

            // Any non-terminal state may transition to Lost on heartbeat/cloud disappearance.
            (_, Self::Lost) => true,

            // Bootstrap stages.
            (Self::Provisioning, Self::Attesting | Self::Terminating) => true,
            (Self::Attesting, Self::Joining | Self::Terminating) => true,
            (Self::Joining, Self::Active | Self::Terminating) => true,

            // Active operation and upgrades.
            (Self::Active, Self::Upgrading { .. } | Self::Cordoned | Self::Draining { .. }) => true,
            (Self::Upgrading { .. }, Self::Active | Self::Cordoned | Self::Draining { .. }) => true,

            // Cordoned is ops-only: may only uncordon back to Active, or begin explicit Draining.
            (Self::Cordoned, Self::Active | Self::Draining { .. }) => true,

            // Draining -> Drained, or tightening an active drain on a spot interruption notice.
            (Self::Draining { .. }, Self::Drained) => true,
            (
                Self::Draining {
                    deadline_unix_ms: current_deadline,
                    ..
                },
                Self::Draining {
                    reason: DrainReason::SpotInterruption,
                    deadline_unix_ms: new_deadline,
                },
            ) if new_deadline <= current_deadline => true,

            // Drained -> Terminating -> Terminated.
            (Self::Drained, Self::Terminating) => true,
            (Self::Terminating, Self::Terminated) => true,

            // Exhaustively reject all other transitions.
            (
                Self::Provisioning
                | Self::Attesting
                | Self::Joining
                | Self::Active
                | Self::Upgrading { .. }
                | Self::Cordoned
                | Self::Draining { .. }
                | Self::Drained
                | Self::Terminating,
                _,
            ) => false,
        };

        if allowed {
            Ok(next)
        } else {
            Err(TransitionError::new(
                "WorkerLifecycleState",
                self,
                next,
                "transition violates worker lifecycle state machine",
            ))
        }
    }
}

/// Explicit job lifecycle state machine (#687 Section 2).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum JobLifecycleState {
    /// Accepted into the log and waiting for placement.
    Pending,
    /// Assigned to a worker, awaiting sandbox startup.
    Placed,
    /// Actively executing on a worker.
    Running,
    /// Graceful stop / checkpointing in progress.
    Stopping,
    /// Stopped cleanly; eligible to resume back to [`Self::Pending`].
    Stopped,
    /// Exited (terminal).
    Exited,
    /// Cancelled before completion (terminal).
    Cancelled,
    /// Region experienced a blackout while the job was active or queued.
    RegionBlackout,
    /// Hosting worker disappeared without a clean exit report.
    Missing,
}

impl JobLifecycleState {
    /// Returns `true` if this job state is terminal (`Exited` or `Cancelled`).
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Exited | Self::Cancelled)
    }

    /// Attempt to transition from `self` to `next`, returning an error on any illegal jump.
    pub fn try_transition(self, next: Self) -> Result<Self, TransitionError> {
        let allowed = match (self, next) {
            (Self::Exited, _) => {
                return Err(TransitionError::new(
                    "JobLifecycleState",
                    self,
                    next,
                    "Exited is a terminal state",
                ));
            }
            (Self::Cancelled, _) => {
                return Err(TransitionError::new(
                    "JobLifecycleState",
                    self,
                    next,
                    "Cancelled is a terminal state",
                ));
            }

            (Self::Pending, Self::Placed | Self::Cancelled | Self::RegionBlackout) => true,
            (
                Self::Placed,
                Self::Running
                | Self::Stopping
                | Self::Exited
                | Self::Cancelled
                | Self::RegionBlackout
                | Self::Missing,
            ) => true,
            (
                Self::Running,
                Self::Stopping | Self::Exited | Self::RegionBlackout | Self::Missing,
            ) => true,
            (Self::Stopping, Self::Stopped | Self::Exited | Self::Missing) => true,
            (Self::Stopped, Self::Pending | Self::Cancelled) => true,
            (
                Self::RegionBlackout,
                Self::Pending | Self::Stopped | Self::Missing | Self::Cancelled,
            ) => true,
            (Self::Missing, Self::Exited | Self::Pending | Self::Cancelled) => true,

            (
                Self::Pending
                | Self::Placed
                | Self::Running
                | Self::Stopping
                | Self::Stopped
                | Self::RegionBlackout
                | Self::Missing,
                _,
            ) => false,
        };

        if allowed {
            Ok(next)
        } else {
            Err(TransitionError::new(
                "JobLifecycleState",
                self,
                next,
                "transition violates job lifecycle state machine",
            ))
        }
    }
}

/// Explicit attach / interactive stream lifecycle state machine (#687 Section 2).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AttachLifecycleState {
    /// Short-lived attach ticket issued by the control plane.
    TicketIssued,
    /// Client/edge is connecting to the target worker stream.
    Connecting,
    /// Bidirectional console/attach stream is active.
    Streaming,
    /// Graceful close handshake in progress.
    Closing,
    /// Stream closed (terminal).
    Closed,
}

impl AttachLifecycleState {
    /// Returns `true` if this attach session is terminal (`Closed`).
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Closed)
    }

    /// Attempt to transition from `self` to `next`, returning an error on any illegal jump.
    pub fn try_transition(self, next: Self) -> Result<Self, TransitionError> {
        let allowed = match (self, next) {
            (Self::Closed, _) => {
                return Err(TransitionError::new(
                    "AttachLifecycleState",
                    self,
                    next,
                    "Closed is a terminal state",
                ));
            }
            (Self::TicketIssued, Self::Connecting | Self::Closed) => true,
            (Self::Connecting, Self::Streaming | Self::Closing | Self::Closed) => true,
            (Self::Streaming, Self::Closing | Self::Closed) => true,
            (Self::Closing, Self::Closed) => true,
            (Self::TicketIssued | Self::Connecting | Self::Streaming | Self::Closing, _) => false,
        };

        if allowed {
            Ok(next)
        } else {
            Err(TransitionError::new(
                "AttachLifecycleState",
                self,
                next,
                "transition violates attach lifecycle state machine",
            ))
        }
    }
}

/// Explicit regional health lifecycle state machine (#687 Section 2).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RegionLifecycleState {
    /// Region is healthy and operating normally.
    Active,
    /// Region has partial capacity or dependency degradation.
    Degraded,
    /// Region is unreachable or experiencing a full outage.
    Blackout,
    /// Region is reconciling state after a blackout before returning to service.
    Recovering,
}

impl RegionLifecycleState {
    /// Returns `true` if the region may accept new job placements.
    pub const fn accepts_new_placements(&self) -> bool {
        matches!(self, Self::Active | Self::Degraded)
    }

    /// Returns `true` if the region is currently in [`Self::Blackout`].
    pub const fn is_blackout(&self) -> bool {
        matches!(self, Self::Blackout)
    }

    /// Attempt to transition from `self` to `next`, returning an error on any illegal jump.
    pub fn try_transition(self, next: Self) -> Result<Self, TransitionError> {
        let allowed = match (self, next) {
            (Self::Active, Self::Degraded | Self::Blackout) => true,
            (Self::Degraded, Self::Active | Self::Blackout) => true,
            (Self::Blackout, Self::Recovering) => true,
            (Self::Recovering, Self::Active | Self::Degraded | Self::Blackout) => true,
            (Self::Active | Self::Degraded | Self::Blackout | Self::Recovering, _) => false,
        };

        if allowed {
            Ok(next)
        } else {
            Err(TransitionError::new(
                "RegionLifecycleState",
                self,
                next,
                "transition violates region lifecycle state machine",
            ))
        }
    }
}
