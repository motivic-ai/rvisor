//! Per-client non-blocking reply lanes for the Vivid monitor supervisor.
//!
//! A control write waits up to the server's write timeout on a client that has stopped reading,
//! so a thread for each client with answers pending writes them in order without holding up the
//! supervisor loop, the lease fence, or healthy clients.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    WardenControlMessage as Msg, WardenExecResult, WardenSnapshotCommitted,
};
use rvisor_warden_control::{ControlHandle, WardenControlServer};

use crate::output::lock_unpoison;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Destination {
    pub client_id: u64,
    pub correlation_id: u64,
}

type Answer = Box<dyn FnOnce(&ControlHandle) + Send>;
type Lanes = (Mutex<HashMap<u64, VecDeque<Answer>>>, Condvar);

/// Answers on their way to control clients, one ordered writer lane per active client.
pub(super) struct Answers<'scope, 'env> {
    scope: &'scope thread::Scope<'scope, 'env>,
    control: ControlHandle,
    lanes: Arc<Lanes>,
    disconnected_tx: Sender<u64>,
    disconnected_rx: Receiver<u64>,
}

impl<'scope, 'env> Answers<'scope, 'env> {
    pub fn new(scope: &'scope thread::Scope<'scope, 'env>, server: &WardenControlServer) -> Self {
        let (disconnected_tx, disconnected_rx) = mpsc::channel();
        Self {
            scope,
            control: server.handle(),
            lanes: Arc::default(),
            disconnected_tx,
            disconnected_rx,
        }
    }

    pub fn send(&self, client_id: u64, answer: impl FnOnce(&ControlHandle) + Send + 'static) {
        let mut lanes = lock_unpoison(&self.lanes.0);
        let writing = lanes.contains_key(&client_id);
        lanes
            .entry(client_id)
            .or_default()
            .push_back(Box::new(answer));
        drop(lanes);
        if writing {
            return;
        }
        let (control, lanes) = (self.control.clone(), self.lanes.clone());
        let spawned = thread::Builder::new()
            .name("vivid-ctrl-answer".into())
            .spawn_scoped(self.scope, move || write_lane(&control, &lanes, client_id));
        if spawned.is_err() {
            // Without a thread the answer is lost: a control write never runs on the supervisor.
            lock_unpoison(&self.lanes.0).remove(&client_id);
        }
    }

    /// Forward an arbitrary [`WardenControlMessage`] to `dest`, reporting client disconnects
    /// via [`Self::try_recv_disconnected`] so streaming/watch routes can be torn down.
    pub fn send_msg(&self, dest: Destination, msg: Msg) {
        let disconnected_tx = self.disconnected_tx.clone();
        self.send(dest.client_id, move |control| {
            if matches!(
                control.send_client_message(dest.client_id, dest.correlation_id, &msg),
                Ok(false)
            ) {
                let _ = disconnected_tx.send(dest.client_id);
            }
        });
    }

    /// Send a structured [`Msg::Error`] reply to `dest`.
    pub fn reply_error(&self, dest: Destination, code: i32, message: impl Into<String>) {
        self.send_msg(
            dest,
            Msg::Error {
                code,
                message: message.into(),
            },
        );
    }

    pub fn exec(&self, dest: Destination, result: WardenExecResult) {
        self.send(dest.client_id, move |control| {
            let _ = control.notify_exec_result(dest.client_id, dest.correlation_id, result);
        });
    }

    pub fn fail_exec(&self, dest: Destination, message: &str) {
        self.exec(
            dest,
            WardenExecResult::Failed {
                code: -5,
                message: message.into(),
            },
        );
    }

    pub fn refuse_exec(&self, dest: Destination) {
        self.send(dest.client_id, move |control| {
            super::refuse_exec(control, dest.client_id, dest.correlation_id)
        });
    }

    pub fn snapshot(
        &self,
        dest: Destination,
        result: Result<WardenSnapshotCommitted, (i32, String)>,
    ) {
        self.send(dest.client_id, move |control| {
            let _ = control.notify_snapshot_result(dest.client_id, dest.correlation_id, result);
        });
    }

    pub fn refuse_guest_command(&self, dest: Destination) {
        self.send(dest.client_id, move |control| {
            super::refuse_guest_command(control, dest.client_id, dest.correlation_id)
        });
    }

    /// Non-blockingly poll the next `client_id` whose write returned `Ok(false)` (disconnected).
    pub fn try_recv_disconnected(&self) -> Option<u64> {
        self.disconnected_rx.try_recv().ok()
    }

    /// Returns once every answer sent so far is written, or after `wait`: a client that does
    /// not read cannot hold what follows for the server's write timeout.
    pub fn flush(&self, wait: Duration) {
        let lanes = lock_unpoison(&self.lanes.0);
        let idle = &self.lanes.1;
        drop(idle.wait_timeout_while(lanes, wait, |lanes| !lanes.is_empty()));
    }
}

fn write_lane(control: &ControlHandle, lanes: &Lanes, client_id: u64) {
    loop {
        let answer = {
            let mut pending = lock_unpoison(&lanes.0);
            let Some(next) = pending.get_mut(&client_id).and_then(VecDeque::pop_front) else {
                pending.remove(&client_id);
                lanes.1.notify_all();
                return;
            };
            next
        };
        answer(control);
    }
}

#[cfg(test)]
#[path = "answers_test.rs"]
mod tests;
