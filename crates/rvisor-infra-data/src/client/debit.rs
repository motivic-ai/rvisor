//! `DataClient` helper for `Opcode::DictDebit` (`0x030B`).

use crate::error::DataError;
use crate::proto::{BinReader, DictDebitItem, DictDebitResp, FLAG_DURABLE, Opcode};

use super::DataClient;

impl DataClient {
    /// Atomically debit, credit, or query 1..N quota account balances in a single `DictDebit`
    /// (`0x030B`) RPC.
    pub fn dict_debit(
        &mut self,
        object_id: u64,
        items: &[DictDebitItem],
        durable: bool,
    ) -> Result<DictDebitResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            item.encode(&mut self.req_buf);
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictDebit, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = DictDebitResp::decode(&mut r)?;
        r.finish()?;
        Ok(resp)
    }
}
