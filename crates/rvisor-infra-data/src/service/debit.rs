//! Service handler and WAL encode/decode helpers for `Opcode::DictDebit` (`0x030B`).

use super::*;
use crate::proto::{
    DictDebitItem, DictDebitResp, DictDebitStatus, MAX_DICT_DEBIT_BATCH,
    MIN_DICT_DEBIT_ITEM_WIRE_LEN, QuotaAccountValue,
};

/// Encode a `WAL_CMD_DICT_DEBIT` record payload.
pub(super) fn encode_dict_debit_wal(
    object_id: u64,
    now_ms: u64,
    items: &[DictDebitItem],
) -> BinWriter {
    let est_bytes: usize = items
        .iter()
        .map(|it| MIN_DICT_DEBIT_ITEM_WIRE_LEN + it.account_key.len())
        .sum();
    let mut w = BinWriter::with_capacity(21 + est_bytes);
    w.write_u8(WAL_CMD_DICT_DEBIT);
    w.write_u64(object_id);
    w.write_u64(now_ms);
    w.write_u32(items.len() as u32);
    for item in items {
        item.encode(&mut w);
    }
    w
}

/// Decode a `WAL_CMD_DICT_DEBIT` record body (after the leading command discriminant byte).
pub(super) fn decode_dict_debit_wal(
    r: &mut BinReader<'_>,
) -> Result<(u64, u64, Vec<DictDebitItem>), DataError> {
    let object_id = r.read_u64()?;
    let now_ms = r.read_u64()?;
    let count = r.read_checked_count(MIN_DICT_DEBIT_ITEM_WIRE_LEN)?;
    if count > MAX_DICT_DEBIT_BATCH {
        return Err(DataError::InvalidArgument(format!(
            "WAL DictDebit batch count {count} exceeds max {MAX_DICT_DEBIT_BATCH}"
        )));
    }
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let item = DictDebitItem::decode(r)?;
        item.validate()?;
        items.push(item);
    }
    Ok((object_id, now_ms, items))
}

impl DataService {
    pub(super) fn handle_dict_debit(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(MIN_DICT_DEBIT_ITEM_WIRE_LEN)?;
        if count > MAX_DICT_DEBIT_BATCH {
            return Err(DataError::InvalidArgument(format!(
                "DictDebit batch count {count} exceeds max {MAX_DICT_DEBIT_BATCH}"
            )));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let item = DictDebitItem::decode(&mut r)?;
            item.validate()?;
            items.push(item);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictDebit)?;
        if entry.meta.encrypted {
            return Err(DataError::InvalidArgument(
                "DictDebit is not supported on encrypted dicts".into(),
            ));
        }
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictDebit, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(decoded) = DictDebitResp::decode(&mut rr)
                && decoded.outcomes.len() == items.len()
            {
                for (item, outcome) in items.iter().zip(&decoded.outcomes) {
                    if outcome.status == DictDebitStatus::Applied && !outcome.deduplicated {
                        let encoded =
                            QuotaAccountValue::new(outcome.new_balance, outcome.total_debited)
                                .encode();
                        if let Ok(sv) = self.spiller.store_slice(&encoded) {
                            dict.apply_cache_put(item.account_key.clone(), sv, decoded.version);
                        }
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        if items.is_empty() {
            self.wait_replicated_read_applies(&entry, false)?;
            ctx.observed = true;
            let resp = DictDebitResp {
                version: dict.version(),
                outcomes: Vec::new(),
            };
            resp.encode(out);
            return Ok(());
        }

        let now_ms = self.clock.now_unix_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable {
            let mut gate = self.durable_gate(ctx, &entry)?;
            entry.pending_applies.wait_empty(self)?;
            dict.validate_debit_batch(&items, now_ms, &self.spiller)?;
            self.ensure_object_logged(ctx, &entry)?;
            let wal = encode_dict_debit_wal(object_id, now_ms, &items);
            let spiller = self.spiller.clone();
            self.commit_serial(ctx, &entry, &mut gate, wal.as_slice(), move |body| {
                let PrimitiveBody::Dict(d) = body else {
                    unreachable!();
                };
                d.debit_batch(&items, now_ms, &spiller)
            })??
        } else {
            self.wait_replicated_read_applies(&entry, false)?;
            dict.debit_batch_checked(self.mutation_check(caller), &items, now_ms, &self.spiller)?
        };

        if dict.has_expiring_entries() {
            self.reaper.register_local(&entry);
        }
        resp.encode(out);
        Ok(())
    }
}
