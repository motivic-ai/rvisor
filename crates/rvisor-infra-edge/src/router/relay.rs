//! L10 inter-region hairpin relay sender/receiver cryptographic state and anti-replay windows.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};

use crate::crypto::{RelaySubkey, ReplayWindow, derive_relay_subkey};
use crate::tunnel::{HairpinEnvelopeMeta, RelayEnvelopePrefix, open_relay_payload};

use super::{DropReason, RemoteRegionPeer};

pub(super) const RELAY_SEQ_LIMIT: u64 = u64::MAX - (1 << 32);

pub(super) fn relay_sequence_seed(clock_ns: u128) -> u64 {
    clock_ns.clamp(1, u128::from(RELAY_SEQ_LIMIT / 2)) as u64
}

pub(super) struct RelaySender {
    pub(super) sender: [u8; 16],
    pub(super) subkey: RelaySubkey,
    pub(super) seq: u64,
}

impl RelaySender {
    pub(super) fn new(local_region_id: u16, peer: &RemoteRegionPeer) -> Self {
        let mut sender = [0; 16];
        SystemRandom::new()
            .fill(&mut sender)
            .expect("system CSPRNG unavailable");
        let clock_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            sender,
            subkey: derive_relay_subkey(
                &peer.tx_key,
                local_region_id,
                peer.region_id,
                peer.key_id,
                &sender,
            ),
            seq: relay_sequence_seed(clock_ns),
        }
    }
}

/// Maximum live replay windows for one source region.
pub const MAX_RX_SENDERS_PER_REGION: usize = 64;

/// Maximum retired sender identities for one source region.
pub const MAX_RETIRED_SENDERS_PER_REGION: usize = 4096;

#[cfg_attr(test, derive(Clone, PartialEq))]
pub(super) struct SenderWindow {
    subkey: RelaySubkey,
    window: ReplayWindow,
    floor: u64,
    top: u64,
    last_accept: u64,
}

/// Replay state for one source region and receive key. The 64 live senders each have a
/// subkey and window. The least recently accepted sender retires with its highest delivered
/// sequence and can return only above it. Once 4,096 retired identities are remembered,
/// dropping one raises the floor for unknown senders to at least its top. Each live window
/// retains its admission floor, so eviction cannot admit a duplicate during the key's lifetime.
/// A restarted sender has a fresh identity, subkey and window. Old frames still face the old
/// identity's bounds. Rotating the key ID or receive key clears this state and retires the
/// previous key pair permanently for this router instance.
/// A receiver restart loses the windows, so a captured frame under a key still in use can be delivered again.
#[derive(Default)]
#[cfg_attr(test, derive(Clone, PartialEq))]
pub(super) struct RxWindows {
    pub(super) live: HashMap<[u8; 16], SenderWindow>,
    pub(super) retired: HashMap<[u8; 16], u64>,
    pub(super) floor: u64,
    pub(super) clock: u64,
}

impl RxWindows {
    pub(super) fn open(
        &mut self,
        frame: &[u8],
        meta: &HairpinEnvelopeMeta,
        regional_key: &[u8; 32],
    ) -> Result<Vec<u8>, DropReason> {
        let sender = meta.sender;
        let seq = meta.seq;
        let (live, plaintext) = if let Some(live) = self.live.get_mut(&sender) {
            if seq <= live.floor || !live.window.check(seq) {
                return Err(DropReason::HairpinReplayRejected);
            }
            let plaintext = open_relay_payload(frame, meta, &live.subkey)
                .map_err(|_| DropReason::HairpinAuthFailed)?;
            (live, plaintext)
        } else {
            let floor = self.retired.get(&sender).copied().unwrap_or(self.floor);
            if seq <= floor {
                return Err(DropReason::HairpinReplayRejected);
            }
            let subkey = derive_relay_subkey(
                regional_key,
                meta.header.src_region_id,
                meta.header.dst_region_id,
                meta.key_id,
                &sender,
            );
            let plaintext = open_relay_payload(frame, meta, &subkey)
                .map_err(|_| DropReason::HairpinAuthFailed)?;
            self.retired.remove(&sender);
            if self.live.len() >= MAX_RX_SENDERS_PER_REGION {
                self.retire_least_recent();
            }
            let live = self.live.entry(sender).or_insert(SenderWindow {
                subkey,
                window: ReplayWindow::new(),
                floor,
                top: floor,
                last_accept: 0,
            });
            (live, plaintext)
        };
        let accepted = live.window.accept(seq);
        debug_assert!(accepted);
        self.clock += 1;
        live.top = live.top.max(seq);
        live.last_accept = self.clock;
        Ok(plaintext)
    }

    fn retire_least_recent(&mut self) {
        let Some(&sender) = self
            .live
            .iter()
            .min_by_key(|(_, s)| s.last_accept)
            .map(|(k, _)| k)
        else {
            return;
        };
        let top = self.live.remove(&sender).unwrap().top;
        self.retired.insert(sender, top);
        if self.retired.len() > MAX_RETIRED_SENDERS_PER_REGION
            && let Some((&old, &old_top)) = self.retired.iter().min_by_key(|(_, t)| **t)
        {
            self.retired.remove(&old);
            self.floor = self.floor.max(old_top);
        }
    }
}

pub(super) struct PeerState {
    pub(super) peer: RemoteRegionPeer,
    pub(super) tx: RelaySender,
    pub(super) rx: RxWindows,
}

impl PeerState {
    pub(super) fn new(local_region_id: u16, peer: RemoteRegionPeer) -> Self {
        Self {
            tx: RelaySender::new(local_region_id, &peer),
            peer,
            rx: RxWindows::default(),
        }
    }

    pub(super) fn next_tx_prefix(&mut self, local_region_id: u16) -> RelayEnvelopePrefix {
        if self.tx.seq >= RELAY_SEQ_LIMIT {
            self.tx = RelaySender::new(local_region_id, &self.peer);
        }
        let seq = self.tx.seq;
        self.tx.seq += 1;
        RelayEnvelopePrefix {
            key_id: self.peer.key_id,
            sender: self.tx.sender,
            seq,
        }
    }
}
