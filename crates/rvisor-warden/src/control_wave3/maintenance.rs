//! Maintenance and graceful-exit notice control-socket dispatch (`#2903`).

use rvisor_protocol::{WardenMaintenanceKind, WardenMaintenanceNotice};
use rvisor_warden_control::ControlHandle;
use rvisor_warden_guestfs::MaintenanceKind;

use crate::runtime::{RunningSandbox, monotonic_nanos};

use super::errno_code;

/// Map wire [`WardenMaintenanceKind`] to guestfs [`MaintenanceKind`].
#[inline]
pub(crate) const fn convert_maintenance_kind(kind: WardenMaintenanceKind) -> MaintenanceKind {
    match kind {
        WardenMaintenanceKind::Migrate => MaintenanceKind::Migrate,
        WardenMaintenanceKind::Pause => MaintenanceKind::Pause,
        WardenMaintenanceKind::Terminate => MaintenanceKind::Terminate,
        WardenMaintenanceKind::Renumber => MaintenanceKind::Renumber,
    }
}

/// Publish a maintenance notice into the running sandbox's `/run/rvisor/maintenance`
/// and acknowledge (or reply with a negative POSIX errno) on the requesting connection.
pub(crate) fn handle_notify_maintenance(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    notice: WardenMaintenanceNotice,
    client_id: u64,
    correlation_id: u64,
) {
    let kind = convert_maintenance_kind(notice.kind);
    let grace_ns = u64::from(notice.grace_ms).saturating_mul(1_000_000);
    let deadline_ns = monotonic_nanos().saturating_add(grace_ns);
    match sandbox.publish_maintenance_notice_with_reason(
        &notice.id,
        kind,
        deadline_ns,
        notice.reason,
    ) {
        Ok(_) => {
            let _ = server.notify_maintenance_ack(client_id, correlation_id);
        }
        Err(errno) => {
            let _ = server.reply_error(
                client_id,
                correlation_id,
                errno_code(errno),
                format!("maintenance notice: {errno:?}"),
            );
        }
    }
}
