//! Table-backed TLS 1.3 connection store (`TlsConnTable`) with lazy AEAD side-table
//! expansion and transient/durable full (`RVTF`) & compact (`RVTC`) table snapshots.

use core::fmt;

use crate::tls::crypto::{Tls13CipherSuite, wipe_bytes};

use super::record::{
    AeadSideEntry, Tls13RecordLayer, encrypt_record_core, ensure_active_and_committed,
    initiate_key_update_core, try_decrypt_next_core,
};
use super::state::{
    COMPACT_ROW_BYTES, CONTENT_TYPE_ALERT, CONTENT_TYPE_APPLICATION_DATA, DecryptedRecord,
    FULL_ROW_BYTES, KeyUpdateRequest, MAX_TLS13_PLAINTEXT_LEN, RecordLayerError,
    SerializableTls13State, SnapshotKind, TlsConnStatus,
};

/// Upper bound on sparse slot index when decoding a [`TlsTableSnapshotFull`] / [`TlsTableSnapshotCompact`].
const MAX_RESTORE_SLOT_INDEX: usize = 1_048_576;

/// Slot identifier for a TLS 1.3 connection stored inside [`TlsConnTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TlsConnId(pub u32);

struct TableRow {
    state: SerializableTls13State,
    standby: bool,
    rx_deframer: Vec<u8>,
}

/// Serialized full-row table snapshot (`216` bytes/conn + optional partial RX ciphertext).
///
/// Wipes all serialized row buffers on [`Drop`].
#[derive(Clone)]
pub struct TlsTableSnapshotFull {
    /// Snapshot kind used to produce this export.
    pub kind: SnapshotKind,
    /// `(conn_id, full_row_216_bytes, leftover_rx_ciphertext)` entries.
    pub entries: Vec<(TlsConnId, [u8; FULL_ROW_BYTES], Vec<u8>)>,
}

impl Drop for TlsTableSnapshotFull {
    fn drop(&mut self) {
        for (_, row, _) in &mut self.entries {
            wipe_bytes(row);
        }
    }
}

impl fmt::Debug for TlsTableSnapshotFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTableSnapshotFull")
            .field("kind", &self.kind)
            .field("len", &self.entries.len())
            .field("rows", &"[REDACTED]")
            .finish()
    }
}

/// Binary magic header for serialized [`TlsTableSnapshotFull`] payloads (`"RVTF"`).
const TLS_TABLE_FULL_MAGIC: [u8; 4] = *b"RVTF";
/// Binary magic header for serialized [`TlsTableSnapshotCompact`] payloads (`"RVTC"`).
const TLS_TABLE_COMPACT_MAGIC: [u8; 4] = *b"RVTC";
/// Wire format version for serialized TLS table snapshots.
const TLS_TABLE_SNAPSHOT_VERSION: u16 = 1;

fn encode_tls_table_rows<const N: usize>(
    magic: [u8; 4],
    kind: SnapshotKind,
    entries: &[(TlsConnId, [u8; N], Vec<u8>)],
) -> Vec<u8> {
    let total_leftover: usize = entries.iter().map(|(_, _, l)| l.len()).sum();
    let mut out = Vec::with_capacity(11 + entries.len() * (8 + N) + total_leftover);
    out.extend_from_slice(&magic);
    out.extend_from_slice(&TLS_TABLE_SNAPSHOT_VERSION.to_le_bytes());
    out.push(match kind {
        SnapshotKind::Transient => 0,
        SnapshotKind::Durable => 1,
    });
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (id, row, leftover) in entries {
        out.extend_from_slice(&id.0.to_le_bytes());
        out.extend_from_slice(row);
        out.extend_from_slice(&(leftover.len() as u32).to_le_bytes());
        out.extend_from_slice(leftover);
    }
    out
}

/// RAII guard that wipes a temporary fixed-size secret row buffer on drop.
struct WipeRow<const N: usize>([u8; N]);

impl<const N: usize> Drop for WipeRow<N> {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

/// RAII guard that wipes all decoded secret rows if decoding fails before returning.
#[allow(clippy::type_complexity)]
struct WipeRows<const N: usize>(Vec<(TlsConnId, [u8; N], Vec<u8>)>);

impl<const N: usize> WipeRows<N> {
    fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }

    fn into_inner(mut self) -> Vec<(TlsConnId, [u8; N], Vec<u8>)> {
        core::mem::take(&mut self.0)
    }
}

impl<const N: usize> Drop for WipeRows<N> {
    fn drop(&mut self) {
        for (_, row, _) in &mut self.0 {
            wipe_bytes(row);
        }
    }
}

#[allow(clippy::type_complexity)]
fn decode_tls_table_rows<const N: usize>(
    bytes: &[u8],
    expected_magic: [u8; 4],
) -> Result<(SnapshotKind, Vec<(TlsConnId, [u8; N], Vec<u8>)>), RecordLayerError> {
    if bytes.len() < 11 {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    if bytes[0..4] != expected_magic {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != TLS_TABLE_SNAPSHOT_VERSION {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    let kind = match bytes[6] {
        0 => SnapshotKind::Transient,
        1 => SnapshotKind::Durable,
        _ => return Err(RecordLayerError::CorruptSnapshot),
    };
    let count = u32::from_le_bytes([bytes[7], bytes[8], bytes[9], bytes[10]]) as usize;
    if count > MAX_RESTORE_SLOT_INDEX {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    let mut pos = 11usize;
    let mut entries = WipeRows::<N>::with_capacity(count.min(1024));
    for _ in 0..count {
        let min_entry = 4 + N + 4;
        if bytes.len().saturating_sub(pos) < min_entry {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let id = TlsConnId(u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()));
        pos += 4;
        let mut row = WipeRow([0u8; N]);
        row.0.copy_from_slice(&bytes[pos..pos + N]);
        pos += N;
        let leftover_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if bytes.len().saturating_sub(pos) < leftover_len {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let leftover = bytes[pos..pos + leftover_len].to_vec();
        pos += leftover_len;
        entries.0.push((id, row.0, leftover));
    }
    if pos != bytes.len() {
        return Err(RecordLayerError::CorruptSnapshot);
    }
    Ok((kind, entries.into_inner()))
}

impl TlsTableSnapshotFull {
    /// Encode this full-row TLS table snapshot into a versioned binary payload.
    pub fn encode(&self) -> Vec<u8> {
        encode_tls_table_rows(TLS_TABLE_FULL_MAGIC, self.kind, &self.entries)
    }

    /// Decode a full-row TLS table snapshot from a versioned binary payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, RecordLayerError> {
        let (kind, entries) = decode_tls_table_rows::<FULL_ROW_BYTES>(bytes, TLS_TABLE_FULL_MAGIC)?;
        Ok(Self { kind, entries })
    }
}

/// Serialized compact-row table snapshot (`120` bytes/conn + optional partial RX ciphertext).
///
/// Wipes all serialized row buffers on [`Drop`].
#[derive(Clone)]
pub struct TlsTableSnapshotCompact {
    /// Snapshot kind used to produce this export.
    pub kind: SnapshotKind,
    /// `(conn_id, compact_row_120_bytes, leftover_rx_ciphertext)` entries.
    pub entries: Vec<(TlsConnId, [u8; COMPACT_ROW_BYTES], Vec<u8>)>,
}

impl Drop for TlsTableSnapshotCompact {
    fn drop(&mut self) {
        for (_, row, _) in &mut self.entries {
            wipe_bytes(row);
        }
    }
}

impl fmt::Debug for TlsTableSnapshotCompact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTableSnapshotCompact")
            .field("kind", &self.kind)
            .field("len", &self.entries.len())
            .field("rows", &"[REDACTED]")
            .finish()
    }
}

impl TlsTableSnapshotCompact {
    /// Encode this compact-row TLS table snapshot into a versioned binary payload.
    pub fn encode(&self) -> Vec<u8> {
        encode_tls_table_rows(TLS_TABLE_COMPACT_MAGIC, self.kind, &self.entries)
    }

    /// Decode a compact-row TLS table snapshot from a versioned binary payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, RecordLayerError> {
        let (kind, entries) =
            decode_tls_table_rows::<COMPACT_ROW_BYTES>(bytes, TLS_TABLE_COMPACT_MAGIC)?;
        Ok(Self { kind, entries })
    }
}

/// Warden TLS 1.3 connection table separating snapshotted plain-data rows from the
/// non-snapshotted `ring` AEAD key-schedule side table.
///
/// On restore via [`Self::restore_full_lazy`] or [`Self::restore_compact_lazy`], zero AEAD
/// key schedules are expanded up front; each slot populates its side-table entry lazily on
/// its first RX or TX packet, keeping 10,000-connection restore pauses sub-millisecond.
pub struct TlsConnTable {
    rows: Vec<Option<TableRow>>,
    side_table: Vec<Option<AeadSideEntry>>,
    free_list: Vec<u32>,
    active_count: usize,
}

impl Default for TlsConnTable {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TlsConnTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConnTable")
            .field("len", &self.active_count)
            .field("slots", &self.rows.len())
            .field("expanded_ciphers", &self.expanded_cipher_count())
            .finish()
    }
}

impl TlsConnTable {
    /// Creates an empty connection table.
    pub fn new() -> Self {
        Self {
            rows: Vec::new(),
            side_table: Vec::new(),
            free_list: Vec::new(),
            active_count: 0,
        }
    }

    /// Creates an empty connection table pre-sized for `capacity` connections.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            rows: Vec::with_capacity(capacity),
            side_table: Vec::with_capacity(capacity),
            free_list: Vec::new(),
            active_count: 0,
        }
    }

    /// Number of occupied connection slots in the table.
    pub fn len(&self) -> usize {
        self.active_count
    }

    /// Returns `true` if no connections are stored.
    pub fn is_empty(&self) -> bool {
        self.active_count == 0
    }

    /// Number of connections whose non-snapshotted AEAD side-table entry is currently expanded.
    pub fn expanded_cipher_count(&self) -> usize {
        self.side_table
            .iter()
            .filter(|e| e.as_ref().is_some_and(AeadSideEntry::is_expanded))
            .count()
    }

    /// Inserts an existing [`Tls13RecordLayer`] (moving its plain-data state, standby flag,
    /// leftover RX buffer, and any already-expanded AEAD ciphers into the table).
    pub fn insert_record_layer(&mut self, layer: Tls13RecordLayer) -> TlsConnId {
        let row = TableRow {
            state: layer.state,
            standby: layer.standby,
            rx_deframer: layer.rx_deframer,
        };
        let side = if layer.ciphers.is_expanded() {
            Some(layer.ciphers)
        } else {
            None
        };
        self.insert_slot(row, side)
    }

    /// Inserts a plain-data [`SerializableTls13State`] with lazy AEAD side-table initialization.
    pub fn insert_state(
        &mut self,
        state: SerializableTls13State,
        standby: bool,
    ) -> Result<TlsConnId, RecordLayerError> {
        let status =
            TlsConnStatus::from_u8(state.status).ok_or(RecordLayerError::CorruptSnapshot)?;
        if status == TlsConnStatus::Active
            && Tls13CipherSuite::from_wire_id(state.cipher_suite).is_none()
        {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        let row = TableRow {
            state,
            standby,
            rx_deframer: Vec::new(),
        };
        Ok(self.insert_slot(row, None))
    }

    fn insert_slot(&mut self, row: TableRow, side: Option<AeadSideEntry>) -> TlsConnId {
        self.active_count += 1;
        if let Some(slot) = self.free_list.pop() {
            let idx = slot as usize;
            self.rows[idx] = Some(row);
            self.side_table[idx] = side;
            TlsConnId(slot)
        } else {
            let slot = self.rows.len() as u32;
            self.rows.push(Some(row));
            self.side_table.push(side);
            TlsConnId(slot)
        }
    }

    /// Removes a connection and drops its AEAD side-table entry.
    pub fn remove(&mut self, id: TlsConnId) -> Option<SerializableTls13State> {
        let idx = id.0 as usize;
        let row = self.rows.get_mut(idx)?.take()?;
        self.side_table[idx] = None;
        self.free_list.push(id.0);
        self.active_count -= 1;
        Some(row.state)
    }

    /// Returns an immutable view of the plain-data state for `id`.
    pub fn get_state(&self, id: TlsConnId) -> Option<&SerializableTls13State> {
        self.rows
            .get(id.0 as usize)
            .and_then(|r| r.as_ref())
            .map(|r| &r.state)
    }

    /// Returns whether `id` is currently in blue-green standby mode.
    pub fn is_standby(&self, id: TlsConnId) -> Option<bool> {
        self.rows
            .get(id.0 as usize)
            .and_then(|r| r.as_ref())
            .map(|r| r.standby)
    }

    /// Commits a single blue-green standby connection (Hazard S:D11.1).
    pub fn commit_standby(&mut self, id: TlsConnId) -> Result<(), RecordLayerError> {
        let row = self
            .rows
            .get_mut(id.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        row.standby = false;
        Ok(())
    }

    /// Commits all blue-green standby connections in the table (called once the old warden is retired).
    pub fn commit_standby_all(&mut self) {
        for row in self.rows.iter_mut().flatten() {
            row.standby = false;
        }
    }

    /// Appends raw incoming ciphertext bytes to connection `id`'s RX deframer.
    pub fn push_rx_ciphertext(
        &mut self,
        id: TlsConnId,
        data: &[u8],
    ) -> Result<(), RecordLayerError> {
        let row = self
            .rows
            .get_mut(id.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        row.rx_deframer.extend_from_slice(data);
        Ok(())
    }

    /// Drains any unconsumed partial RX ciphertext buffered for connection `id`.
    pub fn take_buffered_rx_ciphertext(
        &mut self,
        id: TlsConnId,
    ) -> Result<Vec<u8>, RecordLayerError> {
        let row = self
            .rows
            .get_mut(id.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        Ok(core::mem::take(&mut row.rx_deframer))
    }

    fn slot_mut(
        &mut self,
        id: TlsConnId,
    ) -> Result<(&mut TableRow, &mut AeadSideEntry), RecordLayerError> {
        let idx = id.0 as usize;
        let row = self
            .rows
            .get_mut(idx)
            .and_then(Option::as_mut)
            .ok_or(RecordLayerError::UnknownConnection(id))?;
        let side = self.side_table[idx].get_or_insert_with(AeadSideEntry::default);
        Ok((row, side))
    }

    /// Encrypts application data for connection `id`, lazily expanding TX AEAD cipher if needed.
    pub fn encrypt_app_data(
        &mut self,
        id: TlsConnId,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        ensure_active_and_committed(&row.state, row.standby)?;
        let mut out = Vec::with_capacity(plaintext.len() + 32);
        if plaintext.is_empty() {
            encrypt_record_core(
                &mut row.state,
                side,
                row.standby,
                CONTENT_TYPE_APPLICATION_DATA,
                &[],
                &mut out,
            )?;
            return Ok(out);
        }
        for chunk in plaintext.chunks(MAX_TLS13_PLAINTEXT_LEN) {
            encrypt_record_core(
                &mut row.state,
                side,
                row.standby,
                CONTENT_TYPE_APPLICATION_DATA,
                chunk,
                &mut out,
            )?;
        }
        Ok(out)
    }

    /// Encrypts a `close_notify` alert for connection `id` and marks it `Closed`.
    pub fn encrypt_close_notify(&mut self, id: TlsConnId) -> Result<Vec<u8>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        let mut out = Vec::with_capacity(32);
        encrypt_record_core(
            &mut row.state,
            side,
            row.standby,
            CONTENT_TYPE_ALERT,
            &[1, 0],
            &mut out,
        )?;
        row.state.status = TlsConnStatus::Closed as u8;
        Ok(out)
    }

    /// Initiates an RFC 8446 §4.6.3 `KeyUpdate` for connection `id`.
    pub fn initiate_key_update(
        &mut self,
        id: TlsConnId,
        request: KeyUpdateRequest,
    ) -> Result<Vec<u8>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        initiate_key_update_core(&mut row.state, side, row.standby, request)
    }

    /// Deframes and decrypts the next TLS 1.3 record for connection `id`, lazily expanding
    /// RX AEAD cipher if needed.
    pub fn try_decrypt_next(
        &mut self,
        id: TlsConnId,
    ) -> Result<Option<DecryptedRecord>, RecordLayerError> {
        let (row, side) = self.slot_mut(id)?;
        try_decrypt_next_core(&mut row.state, side, &mut row.rx_deframer, row.standby)
    }

    /// Exports all connections as full 216-byte rows according to `kind`.
    ///
    /// For [`SnapshotKind::Durable`], every row is stripped/zeroed to `Reset` and leftover
    /// ciphertext is discarded.
    pub fn snapshot_full(&self, kind: SnapshotKind) -> TlsTableSnapshotFull {
        let mut entries = Vec::with_capacity(self.active_count);
        for (idx, row_opt) in self.rows.iter().enumerate() {
            let Some(row) = row_opt else {
                continue;
            };
            let encoded = row.state.encode_full(kind);
            let leftover = match kind {
                SnapshotKind::Transient => row.rx_deframer.clone(),
                SnapshotKind::Durable => Vec::new(),
            };
            entries.push((TlsConnId(idx as u32), encoded, leftover));
        }
        TlsTableSnapshotFull { kind, entries }
    }

    /// Exports all connections as compact 120-byte rows according to `kind`.
    pub fn snapshot_compact(&self, kind: SnapshotKind) -> TlsTableSnapshotCompact {
        let mut entries = Vec::with_capacity(self.active_count);
        for (idx, row_opt) in self.rows.iter().enumerate() {
            let Some(row) = row_opt else {
                continue;
            };
            let encoded = row.state.encode_compact(kind);
            let leftover = match kind {
                SnapshotKind::Transient => row.rx_deframer.clone(),
                SnapshotKind::Durable => Vec::new(),
            };
            entries.push((TlsConnId(idx as u32), encoded, leftover));
        }
        TlsTableSnapshotCompact { kind, entries }
    }

    /// Restores a table from a full 216-byte snapshot with **lazy** AEAD side-table expansion.
    ///
    /// Zero AEAD ciphers are expanded during restore; `expanded_cipher_count()` is `0` until
    /// packets arrive.
    pub fn restore_full_lazy(
        snap: &TlsTableSnapshotFull,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_full_inner(snap, standby, false)
    }

    /// Restores a table from a full 216-byte snapshot, **eagerly** expanding all AEAD ciphers.
    pub fn restore_full_eager(
        snap: &TlsTableSnapshotFull,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_full_inner(snap, standby, true)
    }

    fn restore_full_inner(
        snap: &TlsTableSnapshotFull,
        standby: bool,
        eager_aead: bool,
    ) -> Result<Self, RecordLayerError> {
        let slot_count = compute_slot_count(snap.entries.iter().map(|(id, _, _)| *id))?;
        let mut rows: Vec<Option<TableRow>> = (0..slot_count).map(|_| None).collect();
        let mut side_table: Vec<Option<AeadSideEntry>> = (0..slot_count).map(|_| None).collect();
        let mut active_count = 0usize;

        for (id, encoded, leftover) in &snap.entries {
            let idx = id.0 as usize;
            if rows[idx].is_some() {
                return Err(RecordLayerError::CorruptSnapshot);
            }
            let mut state = SerializableTls13State::decode_full(encoded)?;
            let side = if eager_aead && state.status == TlsConnStatus::Active as u8 {
                let mut entry = AeadSideEntry::default();
                entry.expand_both(&mut state)?;
                Some(entry)
            } else {
                None
            };
            rows[idx] = Some(TableRow {
                state,
                standby,
                rx_deframer: leftover.clone(),
            });
            side_table[idx] = side;
            active_count += 1;
        }

        let free_list = build_free_list(&rows);
        Ok(Self {
            rows,
            side_table,
            free_list,
            active_count,
        })
    }

    /// Restores a table from a compact 120-byte snapshot with **lazy** HKDF + AEAD expansion.
    ///
    /// Both HKDF `(key, iv)` derivation and `ring` AEAD key expansion are deferred until each
    /// connection's first RX or TX packet.
    pub fn restore_compact_lazy(
        snap: &TlsTableSnapshotCompact,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_compact_inner(snap, standby, false)
    }

    /// Restores a table from a compact 120-byte snapshot, **eagerly** running HKDF and
    /// expanding all `ring` AEAD ciphers.
    pub fn restore_compact_eager(
        snap: &TlsTableSnapshotCompact,
        standby: bool,
    ) -> Result<Self, RecordLayerError> {
        Self::restore_compact_inner(snap, standby, true)
    }

    fn restore_compact_inner(
        snap: &TlsTableSnapshotCompact,
        standby: bool,
        eager_aead: bool,
    ) -> Result<Self, RecordLayerError> {
        let slot_count = compute_slot_count(snap.entries.iter().map(|(id, _, _)| *id))?;
        let mut rows: Vec<Option<TableRow>> = (0..slot_count).map(|_| None).collect();
        let mut side_table: Vec<Option<AeadSideEntry>> = (0..slot_count).map(|_| None).collect();
        let mut active_count = 0usize;

        for (id, encoded, leftover) in &snap.entries {
            let idx = id.0 as usize;
            if rows[idx].is_some() {
                return Err(RecordLayerError::CorruptSnapshot);
            }
            let mut state = if eager_aead {
                SerializableTls13State::decode_compact(encoded)?
            } else {
                SerializableTls13State::decode_compact_deferred(encoded)?
            };
            let side = if eager_aead && state.status == TlsConnStatus::Active as u8 {
                let mut entry = AeadSideEntry::default();
                entry.expand_both(&mut state)?;
                Some(entry)
            } else {
                None
            };
            rows[idx] = Some(TableRow {
                state,
                standby,
                rx_deframer: leftover.clone(),
            });
            side_table[idx] = side;
            active_count += 1;
        }

        let free_list = build_free_list(&rows);
        Ok(Self {
            rows,
            side_table,
            free_list,
            active_count,
        })
    }
}

fn compute_slot_count(ids: impl Iterator<Item = TlsConnId>) -> Result<usize, RecordLayerError> {
    let mut max_plus_one = 0usize;
    for id in ids {
        let idx = id.0 as usize;
        if idx >= MAX_RESTORE_SLOT_INDEX {
            return Err(RecordLayerError::CorruptSnapshot);
        }
        max_plus_one = max_plus_one.max(idx + 1);
    }
    Ok(max_plus_one)
}

fn build_free_list(rows: &[Option<TableRow>]) -> Vec<u32> {
    let mut free = Vec::new();
    for (idx, r) in rows.iter().enumerate() {
        if r.is_none() {
            free.push(idx as u32);
        }
    }
    free
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::crypto::SecretBuf;

    #[test]
    fn conn_table_lazy_restore_expands_only_on_first_packet() {
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let mut table = TlsConnTable::with_capacity(8);
        let mut ids = Vec::new();
        for i in 0..8u8 {
            let sec = SecretBuf::from_slice(&[i + 1; 32]);
            let st = SerializableTls13State::from_traffic_secrets(suite, &sec, &sec, 0, 0);
            ids.push(table.insert_state(st, false).unwrap());
        }

        let snap = table.snapshot_full(SnapshotKind::Transient);
        let mut restored = TlsConnTable::restore_full_lazy(&snap, true).unwrap();
        assert_eq!(restored.len(), 8);
        assert_eq!(restored.expanded_cipher_count(), 0);
        assert_eq!(
            restored.encrypt_app_data(ids[0], b"nope"),
            Err(RecordLayerError::StandbyNotCommitted)
        );
        assert_eq!(restored.expanded_cipher_count(), 0);

        restored.commit_standby_all();
        let wire = restored.encrypt_app_data(ids[3], b"hello").unwrap();
        assert_eq!(restored.expanded_cipher_count(), 1);
        restored.push_rx_ciphertext(ids[3], &wire).unwrap();
        assert_eq!(
            restored.try_decrypt_next(ids[3]).unwrap(),
            Some(DecryptedRecord::ApplicationData(b"hello".to_vec()))
        );
        assert_eq!(restored.expanded_cipher_count(), 1);
    }

    fn build_two_conn_tls_table() -> (TlsConnTable, [TlsConnId; 2]) {
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let mut table = TlsConnTable::with_capacity(4);
        let s0 = SerializableTls13State::from_traffic_secrets(
            suite,
            &SecretBuf::from_slice(&[0x11; 32]),
            &SecretBuf::from_slice(&[0x22; 32]),
            3,
            7,
        );
        let s1 = SerializableTls13State::from_traffic_secrets(
            suite,
            &SecretBuf::from_slice(&[0x33; 32]),
            &SecretBuf::from_slice(&[0x44; 32]),
            11,
            19,
        );
        let id0 = table.insert_state(s0, false).unwrap();
        let id1 = table.insert_state(s1, false).unwrap();
        // Push a partial TLS record header as leftover RX ciphertext on id1.
        table.push_rx_ciphertext(id1, &[0x17, 0x03, 0x03]).unwrap();
        (table, [id0, id1])
    }

    #[test]
    fn tls_table_snapshot_full_and_compact_round_trip() {
        let (table, ids) = build_two_conn_tls_table();

        // Full ("RVTF") round-trip.
        let full = table.snapshot_full(SnapshotKind::Transient);
        let full_bytes = full.encode();
        assert_eq!(&full_bytes[0..4], &TLS_TABLE_FULL_MAGIC);
        let full_dec = TlsTableSnapshotFull::decode(&full_bytes).unwrap();
        assert_eq!(full_dec.kind, SnapshotKind::Transient);
        assert_eq!(full_dec.entries.len(), 2);
        assert_eq!(full_dec.entries[1].2, vec![0x17, 0x03, 0x03]);
        let restored_full = TlsConnTable::restore_full_lazy(&full_dec, false).unwrap();
        assert_eq!(restored_full.len(), 2);
        assert_eq!(restored_full.get_state(ids[0]).unwrap().write_seq, 7);
        assert_eq!(restored_full.get_state(ids[1]).unwrap().read_seq, 11);

        // Compact ("RVTC") round-trip.
        let compact = table.snapshot_compact(SnapshotKind::Transient);
        let compact_bytes = compact.encode();
        assert_eq!(&compact_bytes[0..4], &TLS_TABLE_COMPACT_MAGIC);
        let compact_dec = TlsTableSnapshotCompact::decode(&compact_bytes).unwrap();
        assert_eq!(compact_dec.kind, SnapshotKind::Transient);
        assert_eq!(compact_dec.entries.len(), 2);
        assert_eq!(compact_dec.entries[1].2, vec![0x17, 0x03, 0x03]);
        let restored_compact = TlsConnTable::restore_compact_lazy(&compact_dec, false).unwrap();
        assert_eq!(restored_compact.len(), 2);
        assert_eq!(restored_compact.get_state(ids[0]).unwrap().write_seq, 7);
        assert_eq!(restored_compact.get_state(ids[1]).unwrap().read_seq, 11);
    }

    fn assert_tls_table_malformed_rejected<const N: usize, T>(
        valid: &[u8],
        other_magic: [u8; 4],
        decode: fn(&[u8]) -> Result<T, RecordLayerError>,
    ) {
        // Empty & short header (< 11 bytes).
        assert_eq!(decode(&[]).err(), Some(RecordLayerError::CorruptSnapshot));
        assert_eq!(
            decode(&valid[..10]).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Bad magic & cross-magic ("RVTF" <-> "RVTC").
        let mut bad_magic = valid.to_vec();
        bad_magic[0..4].copy_from_slice(b"XXXX");
        assert_eq!(
            decode(&bad_magic).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );
        let mut cross_magic = valid.to_vec();
        cross_magic[0..4].copy_from_slice(&other_magic);
        assert_eq!(
            decode(&cross_magic).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Bad version (0 and 2).
        for bad_ver in [0u16, 2u16] {
            let mut buf = valid.to_vec();
            buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            assert_eq!(decode(&buf).err(), Some(RecordLayerError::CorruptSnapshot));
        }

        // Invalid SnapshotKind tag.
        let mut bad_kind = valid.to_vec();
        bad_kind[6] = 2;
        assert_eq!(
            decode(&bad_kind).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Excessive count (> MAX_RESTORE_SLOT_INDEX and u32::MAX).
        for bad_count in [(MAX_RESTORE_SLOT_INDEX + 1) as u32, u32::MAX] {
            let mut buf = valid.to_vec();
            buf[7..11].copy_from_slice(&bad_count.to_le_bytes());
            assert_eq!(decode(&buf).err(), Some(RecordLayerError::CorruptSnapshot));
        }

        // Mid-loop truncation: entry 0 decoded, entry 1 truncated before full row.
        let entry0_end = 11 + 4 + N + 4;
        assert_eq!(
            decode(&valid[..entry0_end + 8]).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Out-of-bounds leftover_len on entry 1 (after row bytes are copied into WipeRow).
        let mut bad_leftover = valid.to_vec();
        let entry1_leftover_len_off = entry0_end + 4 + N;
        bad_leftover[entry1_leftover_len_off..entry1_leftover_len_off + 4]
            .copy_from_slice(&1024u32.to_le_bytes());
        assert_eq!(
            decode(&bad_leftover).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );

        // Trailing bytes after valid payload.
        let mut trailing = valid.to_vec();
        trailing.push(0xFF);
        assert_eq!(
            decode(&trailing).err(),
            Some(RecordLayerError::CorruptSnapshot)
        );
    }

    #[test]
    fn rvtf_and_rvtc_decode_reject_malformed_payloads() {
        let (table, _) = build_two_conn_tls_table();
        let full_bytes = table.snapshot_full(SnapshotKind::Transient).encode();
        let compact_bytes = table.snapshot_compact(SnapshotKind::Transient).encode();

        assert_tls_table_malformed_rejected::<FULL_ROW_BYTES, _>(
            &full_bytes,
            TLS_TABLE_COMPACT_MAGIC,
            TlsTableSnapshotFull::decode,
        );
        assert_tls_table_malformed_rejected::<COMPACT_ROW_BYTES, _>(
            &compact_bytes,
            TLS_TABLE_FULL_MAGIC,
            TlsTableSnapshotCompact::decode,
        );
    }
}
