use rvisor_blob::BlobId;
use rvisor_protocol::JobId;

use crate::error::DataError;
use crate::proto::{
    BinReader, Consistency, CreateOrOpenReq, CreateOrOpenResp, DATA_PROTO_VERSION, HelloResp,
    MAX_BLOB_ROOTS_PAGE, MIN_DATA_PROTO_VERSION, ObjectKind, ObjectScanEntry, ObjectScanResp,
    ObjectSummary, Opcode,
};

use super::DataClient;

impl DataClient {
    // -----------------------------------------------------------------------
    // Control / Session / Catalog
    // -----------------------------------------------------------------------

    pub fn hello(&mut self, client_name: &str) -> Result<HelloResp, DataError> {
        self.hello_range(MIN_DATA_PROTO_VERSION, DATA_PROTO_VERSION, client_name)
    }

    pub fn hello_range(
        &mut self,
        min_ver: u16,
        max_ver: u16,
        client_name: &str,
    ) -> Result<HelloResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u16(min_ver);
        self.req_buf.write_u16(max_ver);
        self.req_buf.write_str(client_name);
        self.call_unary(Opcode::Hello, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = HelloResp {
            negotiated_ver: r.read_u16()?,
            region_id: r.read_u32()?,
            region_name: r.read_string()?,
            server_id: r.read_u64()?,
            max_frame_bytes: r.read_u32()?,
        };
        r.finish()?;
        Ok(resp)
    }

    /// Present a job's signed grant and answer the handle the server gives it on this
    /// connection. A worker presents; see [`Self::act_under_grant`] for using the handle.
    pub fn present_grant(&mut self, signed_grant: &[u8]) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_raw(signed_grant);
        self.call_unary(Opcode::GrantPresent, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let handle = r.read_u32()?;
        r.finish()?;
        Ok(handle)
    }

    /// Send every later unary request under `handle` (`None` goes back to the peer's own
    /// identity). Pipelined sends carry no grant.
    pub fn act_under_grant(&mut self, handle: Option<u32>) {
        self.grant_handle = handle;
    }

    pub fn ping(&mut self, nonce: u64) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(nonce);
        self.call_unary(Opcode::Ping, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let echo = r.read_u64()?;
        let server_time_ms = r.read_u64()?;
        r.finish()?;
        Ok((echo, server_time_ms))
    }

    pub fn open_session(&mut self, ttl_ms: u64, label: &str) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(ttl_ms);
        self.req_buf.write_str(label);
        self.call_unary(Opcode::OpenSession, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let sid = r.read_u64()?;
        let exp = r.read_u64()?;
        r.finish()?;
        Ok((sid, exp))
    }

    /// Open a session fenced by the job's `(incarnation, placement_epoch)`
    /// (`Opcode::SessionOpenFenced`).
    ///
    /// Rejects with [`DataError::FencingTokenStale`] if the pair is below the highest already
    /// recorded for `job_id`. If it is above, all active sessions for `job_id` below it are
    /// revoked at once (releasing their session-bound locks and deleting their ephemeral
    /// objects).
    pub fn session_open_fenced(
        &mut self,
        ttl_ms: u64,
        job_id: JobId,
        incarnation: u64,
        placement_epoch: u64,
    ) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(ttl_ms);
        self.req_buf.write_u32(u32::from(job_id.shard));
        self.req_buf.write_u64(job_id.sequence);
        self.req_buf.write_u64(incarnation);
        self.req_buf.write_u64(placement_epoch);
        self.call_unary(Opcode::SessionOpenFenced, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let sid = r.read_u64()?;
        let exp = r.read_u64()?;
        r.finish()?;
        Ok((sid, exp))
    }

    pub fn heartbeat_session(&mut self, session_id: u64, ttl_ms: u64) -> Result<u64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(session_id);
        self.req_buf.write_u64(ttl_ms);
        self.call_unary(Opcode::HeartbeatSession, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let exp = r.read_u64()?;
        r.finish()?;
        Ok(exp)
    }

    pub fn close_session(&mut self, session_id: u64) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(session_id);
        self.call_unary(Opcode::CloseSession, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let reaped = r.read_u32()?;
        r.finish()?;
        Ok(reaped)
    }

    pub fn create_or_open(&mut self, req: &CreateOrOpenReq) -> Result<CreateOrOpenResp, DataError> {
        self.req_buf.clear();
        req.encode(&mut self.req_buf);
        self.call_unary(Opcode::CreateOrOpenObject, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = CreateOrOpenResp::decode(&mut r)?;
        r.finish()?;
        Ok(resp)
    }

    pub fn open_object(
        &mut self,
        namespace: &str,
        name: &str,
        kind: Option<ObjectKind>,
    ) -> Result<CreateOrOpenResp, DataError> {
        self.open_object_with_flags(namespace, name, kind, 0)
    }

    pub fn open_object_with_flags(
        &mut self,
        namespace: &str,
        name: &str,
        kind: Option<ObjectKind>,
        flags: u16,
    ) -> Result<CreateOrOpenResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_str(name);
        self.req_buf.write_u8(kind.map_or(0, |k| k as u8));
        self.call_unary(Opcode::OpenObject, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = CreateOrOpenResp::decode(&mut r)?;
        r.finish()?;
        Ok(resp)
    }

    pub fn object_scan(
        &mut self,
        namespace: &str,
        kind_filter: Option<ObjectKind>,
        name_prefix: &str,
        after_name: Option<&str>,
        limit: u32,
    ) -> Result<ObjectScanResp, DataError> {
        self.object_scan_with_flags(namespace, kind_filter, name_prefix, after_name, limit, 0)
    }

    pub fn object_scan_with_flags(
        &mut self,
        namespace: &str,
        kind_filter: Option<ObjectKind>,
        name_prefix: &str,
        after_name: Option<&str>,
        limit: u32,
        flags: u16,
    ) -> Result<ObjectScanResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_u8(kind_filter.map_or(0, |k| k as u8));
        self.req_buf.write_str(name_prefix);
        self.req_buf.write_opt_str(after_name);
        self.req_buf.write_u32(limit);
        self.call_unary(Opcode::ObjectScan, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let cursor = r.read_string()?;
        let count = r.read_checked_count(22)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let object_id = r.read_u64()?;
            let kind_raw = r.read_u8()?;
            let kind = ObjectKind::from_u8(kind_raw)
                .ok_or_else(|| DataError::InvalidFrame(format!("unknown kind {kind_raw}")))?;
            let cons_raw = r.read_u8()?;
            let consistency = Consistency::from_u8(cons_raw).ok_or_else(|| {
                DataError::InvalidFrame(format!("unknown consistency {cons_raw}"))
            })?;
            let name = r.read_string()?;
            let entry_count = r.read_u64()?;
            entries.push(ObjectScanEntry {
                object_id,
                kind,
                consistency,
                name,
                count: entry_count,
            });
        }
        r.finish()?;
        Ok(ObjectScanResp {
            done,
            cursor,
            entries,
        })
    }

    pub fn delete_object(&mut self, object_id: u64) -> Result<bool, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.call_unary(Opcode::DeleteObject, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let deleted = r.read_bool_u8("deleted")?;
        r.finish()?;
        Ok(deleted)
    }

    pub fn list_objects(
        &mut self,
        namespace: &str,
        kind_filter: Option<ObjectKind>,
    ) -> Result<Vec<ObjectSummary>, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_u8(kind_filter.map_or(0, |k| k as u8));
        self.call_unary(Opcode::ListObjects, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r.read_checked_count(19)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let object_id = r.read_u64()?;
            let kind_raw = r.read_u8()?;
            let kind = ObjectKind::from_u8(kind_raw)
                .ok_or_else(|| DataError::InvalidFrame(format!("unknown kind {kind_raw}")))?;
            let ephemeral = r.read_bool_u8("ephemeral")?;
            let cons_raw = r.read_u8()?;
            let consistency = Consistency::from_u8(cons_raw).ok_or_else(|| {
                DataError::InvalidFrame(format!("unknown consistency {cons_raw}"))
            })?;
            let namespace = r.read_string()?;
            let name = r.read_string()?;
            items.push(ObjectSummary {
                object_id,
                kind,
                ephemeral,
                consistency,
                namespace,
                name,
            });
        }
        r.finish()?;
        Ok(items)
    }

    /// One `BlobRoots` page: the server's live spilled blob ids above `after`, ascending, and
    /// whether none remain past them. `limit == 0` asks for the server maximum.
    pub fn blob_roots_page(
        &mut self,
        after: BlobId,
        limit: u32,
    ) -> Result<(Vec<BlobId>, bool), DataError> {
        self.req_buf.clear();
        self.req_buf.write_raw(&after.to_bytes());
        self.req_buf.write_u32(limit);
        self.call_unary(Opcode::BlobRoots, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let count = r.read_checked_count(BlobId::WIRE_LEN)?;
        let max = match limit as usize {
            0 => MAX_BLOB_ROOTS_PAGE,
            n => n.min(MAX_BLOB_ROOTS_PAGE),
        };
        if count > max {
            return Err(DataError::InvalidFrame(format!(
                "BlobRoots page of {count} ids exceeds {max}"
            )));
        }
        let mut ids = Vec::with_capacity(count);
        let mut prev = after;
        for _ in 0..count {
            let id = r.read_blob_id()?;
            if id <= prev {
                return Err(DataError::InvalidFrame(
                    "BlobRoots page is not strictly ascending above the cursor".into(),
                ));
            }
            ids.push(id);
            prev = id;
        }
        r.finish()?;
        Ok((ids, done))
    }

    /// Every spilled blob id the server's state references, read page by page on this connection.
    /// Fails with `InvalidFrame` past `max_total` ids (see
    /// [`crate::proto::DEFAULT_MAX_BLOB_ROOTS_TOTAL`]).
    pub fn blob_roots(&mut self, max_total: usize) -> Result<Vec<BlobId>, DataError> {
        let mut all = Vec::new();
        let mut after = BlobId::ZERO;
        loop {
            let (ids, done) = self.blob_roots_page(after, 0)?;
            if all.len() + ids.len() > max_total {
                return Err(DataError::InvalidFrame(format!(
                    "BlobRoots walk exceeds {max_total} ids"
                )));
            }
            if done {
                all.extend(ids);
                return Ok(all);
            }
            let Some(&last) = ids.last() else {
                return Err(DataError::InvalidFrame(
                    "BlobRoots page is empty but not done".into(),
                ));
            };
            after = last;
            all.extend(ids);
        }
    }

    pub fn cancel_stream(&mut self, target_stream_id: u64) -> Result<bool, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(target_stream_id);
        self.call_unary(Opcode::CancelStream, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let cancelled = r.read_bool_u8("cancelled")?;
        r.finish()?;
        Ok(cancelled)
    }
}
