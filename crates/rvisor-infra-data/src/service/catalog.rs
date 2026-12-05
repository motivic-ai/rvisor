use super::*;

impl DataService {
    pub(super) fn lookup_object_unchecked(
        &self,
        object_id: u64,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.by_id
            .get(&object_id)
            .cloned()
            .ok_or_else(|| DataError::NotFound(format!("object {object_id} not found")))
    }

    pub(super) fn lookup_object(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        object_id: u64,
        opcode: Opcode,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        if let Caller::Job(grant) = caller {
            self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
        }
        let entry = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = cat.by_id.get(&object_id) else {
                return Err(DataError::NotFound(format!("object {object_id} not found")));
            };
            Arc::clone(entry)
        };
        let waited_pending = if self.creation_pending(&entry) {
            self.resolve_pending_lookup(ctx, &entry, object_id, opcode)?;
            true
        } else {
            false
        };
        if let Err(unauth) = authorize_reserved_object(
            caller,
            entry.meta.reserved_namespace,
            &entry.meta.namespace,
            &entry.meta.name,
            entry.meta.kind,
            opcode,
        ) {
            if can_read_reserved(caller)
                || (caller == Caller::Role(SvidRoleKind::Scheduler)
                    && is_scheduler_billing_quota_target(
                        &entry.meta.namespace,
                        &entry.meta.name,
                        entry.meta.kind,
                    ))
            {
                return Err(unauth);
            }
            return Err(DataError::NotFound(format!("object {object_id} not found")));
        }
        if let Caller::Job(grant) = caller {
            grant.check_object_permission(
                opcode,
                entry.grant_object_id(),
                entry.meta.kind,
                &entry.meta.namespace,
            )?;
            let raised_at = grant.raised_at();
            if entry.settled_through.load(Ordering::Acquire) < raised_at {
                self.settle_before(ctx, &entry, raised_at)?;
                // The grant may have expired or been superseded while waiting for prior
                // writers to settle; re-check before handing the entry to the caller.
                self.recheck_grant(caller)?;
            } else if waited_pending {
                // The grant may have expired or been superseded while waiting in `settle_pending`.
                self.recheck_grant(caller)?;
            }
        }
        Ok(entry)
    }

    #[cold]
    fn resolve_pending_lookup(
        &self,
        ctx: &RequestCtx,
        entry: &Arc<ObjectEntry>,
        object_id: u64,
        opcode: Opcode,
    ) -> Result<(), DataError> {
        self.settle_pending(ctx, std::slice::from_ref(entry))?;
        if !self.creation_pending(entry) {
            return Ok(());
        }
        if opcode == Opcode::DeleteObject
            && self.log.is_replicated()
            && entry.create_append_timed_out.load(Ordering::Acquire)
        {
            return Ok(());
        }
        Err(DataError::NotFound(format!("object {object_id} not found")))
    }

    /// A placement that took a job over sees what was ordered on the object before its fence
    /// rose: a record the log took earlier may still be waiting to be applied, or an earlier
    /// delete / session close may still be unlinking the object or releasing its locks.
    #[cold]
    fn settle_before(
        &self,
        ctx: &RequestCtx,
        entry: &Arc<ObjectEntry>,
        raised_at: u64,
    ) -> Result<(), DataError> {
        drop(self.durable_gate(ctx, entry)?);
        entry
            .pending_applies
            .wait_in_flight(self.log.is_replicated().then_some(self.log.as_ref()))?;
        if self.pending_session_closes.load(Ordering::Acquire) != 0 {
            drop(
                self.session_close_gate
                    .write()
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
        {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if !cat
                .by_id
                .get(&entry.meta.object_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, entry))
            {
                return Err(DataError::NotFound(format!(
                    "object {} not found",
                    entry.meta.object_id
                )));
            }
        }
        entry
            .settled_through
            .fetch_max(raised_at, Ordering::Release);
        Ok(())
    }

    /// Whether the catalog still holds, under its number, the entry a by-name request resolved.
    /// A recovery can have dropped it and given the number to another object, which the
    /// request must neither log nor change.
    pub(super) fn confirm_opened(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        opened: &Arc<ObjectEntry>,
        opcode: Opcode,
    ) -> Result<(), DataError> {
        let current = self.lookup_object(ctx, caller, opened.meta.object_id, opcode)?;
        if !Arc::ptr_eq(&current, opened) {
            return Err(self.leadership_error("the object was replaced while it was opened"));
        }
        Ok(())
    }

    pub(super) fn lookup_object_kind(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        object_id: u64,
        expected: ObjectKind,
        opcode: Opcode,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        let entry = self.lookup_object(ctx, caller, object_id, opcode)?;
        if entry.meta.kind != expected {
            return Err(DataError::KindMismatch(format!(
                "object {object_id} is {:?}, expected {expected:?}",
                entry.meta.kind
            )));
        }
        Ok(entry)
    }

    pub(super) fn lookup_lock_object(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        object_id: u64,
        opcode: Opcode,
    ) -> Result<Arc<ObjectEntry>, DataError> {
        let entry = self.lookup_object(ctx, caller, object_id, opcode)?;
        if !entry.meta.kind.is_lock() {
            return Err(DataError::KindMismatch(format!(
                "object {object_id} is {:?}, expected Lock/RLock/RWLock",
                entry.meta.kind
            )));
        }
        Ok(entry)
    }

    pub(super) fn handle_create_or_open(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let req = CreateOrOpenReq::decode(&mut r)?;
        r.finish()?;
        authorize_reserved_object(
            caller,
            is_reserved_namespace(&req.namespace),
            &req.namespace,
            &req.name,
            req.kind,
            Opcode::CreateOrOpenObject,
        )?;
        if let Caller::Job(grant) = caller {
            // A job opens what its grant names and creates nothing.
            if req.name.is_empty() {
                return Err(DataError::Unauthorized(format!(
                    "the grant for {} does not allow creating an object",
                    grant.grant().job_id
                )));
            }
            ctx.observed = true;
            return self.open_named(ctx, caller, &req.namespace, &req.name, Some(req.kind), out);
        }
        let (_, resp) = self.create_or_open_entry(ctx, req)?;
        resp.encode(out);
        Ok(())
    }

    /// Whether the entry's creation has yet to reach the log. Its id is handed to nobody until
    /// it has: a later request carries the number alone, and the number of a creation that did
    /// not commit is given to the next one.
    pub(super) fn creation_pending(&self, entry: &ObjectEntry) -> bool {
        !entry.logged_in_wal_fast.load(Ordering::Acquire)
            && entry.needs_creation_record(self.log.is_replicated())
    }

    /// Waits, within one proposal timeout of the read's dispatch, for the publishers of the
    /// entries a by-name read met unlogged: a CREATE can be committed before its publisher has
    /// marked the entry. True if any is logged now.
    fn settle_pending(
        &self,
        ctx: &RequestCtx,
        pending: &[Arc<ObjectEntry>],
    ) -> Result<bool, DataError> {
        let started = ctx.read_started_or_now();
        let deadline = started + self.log.proposal_timeout();
        let mut published = false;
        for entry in pending {
            #[cfg(test)]
            let mut waiting = abandoned::ReadWaitTime::default();
            // Once the entry is marked, whoever holds its gate is a later writer of the object.
            while self.creation_pending(entry)
                && matches!(entry.durable_gate.try_lock(), Err(TryLockError::WouldBlock))
            {
                #[cfg(test)]
                waiting.contended(entry.meta.object_id);
                if Instant::now() >= deadline {
                    #[cfg(test)]
                    if let Some(hook) = abandoned::AT_READ_DEADLINE.take() {
                        hook();
                    }
                    // The publisher may have marked the entry since the loop read it.
                    if !self.creation_pending(entry) {
                        break;
                    }
                    return Err(DataError::Timeout(
                        "an object's creation is still being logged".into(),
                    ));
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            published |= !self.creation_pending(entry);
        }
        Ok(published)
    }

    pub(super) fn open_existing(
        &self,
        ctx: &RequestCtx,
        entry: &ObjectEntry,
    ) -> Result<CreateOrOpenResp, DataError> {
        if self.creation_pending(entry) {
            // The creation is its publisher's to log: wait for it at the gate.
            match self.durable_gate(ctx, entry).map(drop) {
                Ok(()) if !self.creation_pending(entry) => {}
                Err(err) if !matches!(err, DataError::NotFound(_)) || !self.log.is_replicated() => {
                    return Err(err);
                }
                _ => return Err(self.leadership_error("the object's creation is not confirmed")),
            }
        }
        let (read_token, write_token) = match &entry.body {
            PrimitiveBody::Future(f) => f.tokens(),
            _ => (0, 0),
        };
        Ok(CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created: false,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token,
            write_token,
        })
    }

    pub fn create_or_open_internal(
        &self,
        req: CreateOrOpenReq,
    ) -> Result<CreateOrOpenResp, DataError> {
        let mut ctx = RequestCtx::default();
        self.create_or_open_entry(&mut ctx, req)
            .map(|(_, resp)| resp)
    }

    /// Also answers the entry the request resolved: by the time a caller looks its number up
    /// again, a recovery can have given the number to another object.
    pub(super) fn create_or_open_entry(
        &self,
        ctx: &mut RequestCtx,
        mut req: CreateOrOpenReq,
    ) -> Result<(Arc<ObjectEntry>, CreateOrOpenResp), DataError> {
        // A caller outside dispatch has no final barrier behind it.
        let unconfirmed = ctx.admitted_term == 0 && self.log.is_replicated();
        let term = if unconfirmed {
            self.log.check_leader()?;
            self.ensure_leader_synced()?
        } else {
            ctx.admitted_term
        };
        ctx.with_scoped_admitted_term(term, |ctx| {
        let now_ms = self.clock.now_unix_ms();
        if let (Some(lo), Some(hi)) = (req.min_val, req.max_val)
            && lo > hi
        {
            return Err(DataError::InvalidArgument(format!(
                "min_val ({lo}) cannot exceed max_val ({hi})"
            )));
        }
        if req.kind == ObjectKind::Counter
            && req.consistency == Consistency::Regional
            && (req.min_val.is_some() || req.max_val.is_some())
        {
            return Err(DataError::InvalidArgument(
                "bounded counters (min_val / max_val) require Consistency::Global".into(),
            ));
        }
        if (req.obj_flags & !KNOWN_OBJ_FLAGS_MASK) != 0 {
            return Err(DataError::InvalidArgument(format!(
                "unknown obj_flags bits: {:#010x}",
                req.obj_flags & !KNOWN_OBJ_FLAGS_MASK
            )));
        }
        if (req.obj_flags & OBJ_FLAG_SINGLE_READER) != 0 && req.kind != ObjectKind::Queue {
            return Err(DataError::InvalidArgument(
                "OBJ_FLAG_SINGLE_READER is only valid for ObjectKind::Queue".into(),
            ));
        }
        let requested_encrypted = (req.obj_flags & OBJ_FLAG_ENCRYPTED) != 0;
        if requested_encrypted {
            if req.kind != ObjectKind::Dict {
                return Err(DataError::InvalidArgument(
                    "OBJ_FLAG_ENCRYPTED is only valid for ObjectKind::Dict".into(),
                ));
            }
            if self.cfg.encryption_key_ring.is_none() {
                return Err(DataError::InvalidArgument(
                    "OBJ_FLAG_ENCRYPTED requires server encryption key ring (--encryption-key-file)"
                        .into(),
                ));
            }
        }

        let ephemeral = req.name.is_empty();
        if ephemeral && is_reserved_namespace(&req.namespace) {
            return Err(DataError::InvalidArgument(
                "ephemeral objects are not permitted in reserved namespaces".into(),
            ));
        }
        if req.home_region.is_empty() {
            req.home_region = self.cfg.region_name.clone();
        }

        let confirm_observation = |ctx: &mut RequestCtx, home_answered| -> Result<(), DataError> {
            if unconfirmed {
                self.confirm_local_answer(term, &Ok(()), home_answered)?;
            } else {
                ctx.observed = true;
            }
            Ok(())
        };
        let open_existing = |ctx: &mut RequestCtx, entry: &Arc<ObjectEntry>, home_answered| {
            let resp = self.open_existing(ctx, entry).map_err(|err| {
                if home_answered {
                    DataError::Timeout(format!(
                        "home answered CREATE before the local open failed: {err}"
                    ))
                } else {
                    err
                }
            })?;
            confirm_observation(ctx, home_answered)?;
            if entry.meta.kind != req.kind {
                let err = DataError::KindMismatch(format!(
                    "object '{}/{}' already exists with kind {:?}, requested {:?}",
                    req.namespace, req.name, entry.meta.kind, req.kind
                ));
                return Err(if home_answered {
                    DataError::Timeout(format!(
                        "home answered CREATE before the local open failed: {err}"
                    ))
                } else {
                    err
                });
            }
            if entry.meta.encrypted != requested_encrypted {
                let err = if entry.meta.encrypted {
                    DataError::InvalidArgument(format!(
                        "cannot open encrypted dict '{}/{}' without OBJ_FLAG_ENCRYPTED",
                        req.namespace, req.name
                    ))
                } else {
                    DataError::InvalidArgument(format!(
                        "cannot open plaintext dict '{}/{}' with OBJ_FLAG_ENCRYPTED",
                        req.namespace, req.name
                    ))
                };
                return Err(if home_answered {
                    DataError::Timeout(format!(
                        "home answered CREATE before the local open failed: {err}"
                    ))
                } else {
                    err
                });
            }
            Ok((Arc::clone(entry), resp))
        };

        // Fast check for existing named object.
        if !ephemeral {
            let existing = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.get_by_name(&req.namespace, &req.name)
                    .and_then(|id| cat.by_id.get(&id).cloned())
            };
            if let Some(entry) = existing {
                return open_existing(ctx, &entry, false);
            }
        }

        // If this is a Global object homed in a remote region, forward CreateOrOpen to home first!
        let is_remote_global =
            req.consistency == Consistency::Global && req.home_region != self.cfg.region_name;
        let (remote_object_id, remote_tokens) = if is_remote_global {
            Self::check_region_forward(ctx, &req.home_region)?;
            if !self.remote_regions.has_region(&req.home_region) {
                return Err(DataError::InvalidArgument(format!(
                    "home_region '{}' is not configured on region '{}'",
                    req.home_region, self.cfg.region_name
                )));
            }
            if ephemeral && req.session_id != 0 {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .validate_active_session(req.session_id, now_ms)?;
            }
            let mut fw = BinWriter::with_capacity(128);
            req.encode(&mut fw);
            let (_hdr, resp_bytes) = self.remote_regions.forward_raw(
                &req.home_region,
                Opcode::CreateOrOpenObject,
                0,
                fw.as_slice(),
            )?;
            ctx.unlogged_effect = true;
            let mut rr = BinReader::new(&resp_bytes);
            let remote_resp = CreateOrOpenResp::decode(&mut rr).map_err(|err| {
                DataError::Timeout(format!(
                    "home answered CREATE with malformed response: {err}"
                ))
            })?;
            rr.finish().map_err(|err| {
                DataError::Timeout(format!(
                    "home answered CREATE with malformed response: {err}"
                ))
            })?;
            (
                Some(remote_resp.object_id),
                Some((remote_resp.read_token, remote_resp.write_token)),
            )
        } else {
            (None, None)
        };

        // Generate capability tokens for Futures (distinct non-zero 128-bit values), and a
        // replicated random epoch seed (`read_token`) for Dicts so leader and followers derive the
        // exact same deterministic non-zero `epoch` via `WAL_CMD_CREATE_OBJECT`.
        let (read_token, write_token) = if let Some(toks) = remote_tokens {
            toks
        } else if req.kind == ObjectKind::Future {
            let rt = generate_capability_token();
            let mut wt = generate_capability_token();
            while wt == rt {
                wt = generate_capability_token();
            }
            (rt, wt)
        } else if req.kind == ObjectKind::Dict {
            (u128::from((generate_capability_token() as u64) | 1), 0)
        } else {
            (0, 0)
        };

        let body = build_primitive_body(&req, self.cfg.region_id, read_token, write_token)
            .map_err(|err| {
                if is_remote_global {
                    DataError::Timeout(format!(
                        "home answered CREATE before local object construction failed: {err}"
                    ))
                } else {
                    err
                }
            })?;

        // Serialize session-bound ephemeral creation against concurrent session close, expiry,
        // and fenced-session supersession from attachment through WAL_CMD_CREATE_OBJECT commit.
        let _session_gate = (ephemeral && req.session_id != 0).then(|| {
            self.session_lifecycle_gate
                .read()
                .unwrap_or_else(|e| e.into_inner())
        });

        // Insert into catalog under write lock (re-checking named race).
        let (entry, created) = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if !ephemeral
                && let Some(existing_id) = cat.get_by_name(&req.namespace, &req.name)
                && let Some(existing) = cat.by_id.get(&existing_id).cloned()
            {
                drop(cat);
                return open_existing(ctx, &existing, is_remote_global);
            }

            // Publication must precede the settler's catalog walk or follow the replacement.
            if term != 0 && self.synced_leader_term.load(Ordering::Acquire) != term {
                let msg = "catalog changed while creating the object";
                return Err(if is_remote_global {
                    DataError::Timeout(msg.into())
                } else {
                    self.leadership_error(msg)
                });
            }
            let (object_id, next_local_object_id) = if is_remote_global {
                let id = self
                    .next_remote_alias_id
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        cur.checked_add(1)
                    })
                    .map_err(|_| {
                        DataError::Timeout(
                            "home answered CREATE before local alias allocation failed: remote alias object ID space exhausted"
                                .into(),
                        )
                    })?;
                (id, None)
            } else {
                let id = cat.next_object_id;
                if id >= REMOTE_ALIAS_ID_BASE {
                    return Err(DataError::InvalidArgument(
                        "object ID space exhausted".into(),
                    ));
                }
                let Some(next_id) = id.checked_add(1) else {
                    return Err(DataError::InvalidArgument(
                        "object ID space exhausted".into(),
                    ));
                };
                (id, Some(next_id))
            };
            if ephemeral && req.session_id != 0 {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .attach_ephemeral(req.session_id, object_id, now_ms)
                    .map_err(|err| {
                        if is_remote_global {
                            DataError::Timeout(format!(
                                "home answered CREATE before the local attachment failed: {err}"
                            ))
                        } else {
                            err
                        }
                    })?;
            }
            if let Some(next_object_id) = next_local_object_id {
                cat.next_object_id = next_object_id;
            }

            let standalone_expires_at_ms = if ephemeral && req.session_id == 0 {
                let ttl = if req.ttl_ms == 0 {
                    DEFAULT_EPHEMERAL_TTL_MS
                } else {
                    req.ttl_ms
                };
                Some(now_ms.saturating_add(ttl))
            } else {
                None
            };

            let durable_default = req.durable_default || req.kind.always_durable();
            if durable_default {
                self.any_durable_default.store(true, Ordering::Relaxed);
            }
            let meta = ObjectMeta {
                object_id,
                kind: req.kind,
                reserved_namespace: is_reserved_namespace(&req.namespace),
                namespace: req.namespace.clone(),
                name: req.name.clone(),
                ephemeral,
                session_id: if ephemeral { req.session_id } else { 0 },
                standalone_expires_at_ms,
                consistency: req.consistency,
                durable_default,
                encrypted: requested_encrypted,
                home_region: req.home_region.clone(),
                remote_object_id,
            };

            let entry =
                ObjectEntry::registered(&self.apply_queues, meta, req.clone(), false, term, body);
            cat.by_id.insert(object_id, Arc::clone(&entry));
            if !ephemeral {
                cat.insert_by_name(&req.namespace, req.name.clone(), object_id);
            }
            self.reaper.register_standalone(&entry);
            (entry, true)
        };

        #[cfg(test)]
        if let Some(after_insert) = abandoned::AFTER_CATALOG_INSERT.take() {
            after_insert();
        }

        // Persist named or always-durable objects to WAL + quorum immediately; roll back catalog
        // insertion if WAL/quorum persistence fails!
        if created
            && entry.needs_creation_record(self.log.is_replicated())
            && let Err(err) = self
                .durable_gate(ctx, &entry)
                .and_then(|_gate| self.ensure_object_logged(ctx, &entry))
        {
            #[cfg(test)]
            if let Some(before_rollback) = abandoned::BEFORE_CREATE_ROLLBACK.take() {
                before_rollback();
            }
            let err = {
                let _gate = entry.durable_gate.lock().unwrap_or_else(|e| e.into_inner());
                let logged = *entry
                    .wal_create_mu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let err = if (logged
                    || entry.create_append_timed_out.load(Ordering::Acquire)
                    || is_remote_global)
                    && !matches!(err, DataError::Timeout(_))
                {
                    let reason = if is_remote_global {
                        "home answered CREATE before local logging failed"
                    } else {
                        "object creation may already be logged"
                    };
                    DataError::Timeout(format!("{reason}: {err}"))
                } else {
                    err
                };
                if logged {
                    return Err(err);
                }
                entry.retire_if_live(if entry.create_append_timed_out.load(Ordering::Acquire) {
                    Retirement::Unconfirmed
                } else {
                    Retirement::Deleted
                });
                err
            };
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cat.by_id.get(&entry.meta.object_id)
                && Arc::ptr_eq(existing, &entry)
            {
                cat.by_id.remove(&entry.meta.object_id);
                if !entry.meta.ephemeral
                    && cat.get_by_name(&entry.meta.namespace, &entry.meta.name)
                        == Some(entry.meta.object_id)
                {
                    cat.remove_by_name(&entry.meta.namespace, &entry.meta.name);
                }
                if entry.meta.ephemeral && entry.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(entry.meta.session_id, entry.meta.object_id);
                }
                self.reaper.retire(&entry);
            }
            entry.close_and_wake();
            return Err(err);
        }

        if is_remote_global {
            confirm_observation(ctx, true)?;
        }
        let (resp_read_token, resp_write_token) = if entry.meta.kind == ObjectKind::Future {
            (read_token, write_token)
        } else {
            (0, 0)
        };
        let resp = CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token: resp_read_token,
            write_token: resp_write_token,
        };
        Ok((entry, resp))
        })
    }

    pub(super) fn handle_delete_object(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = match self.lookup_object(ctx, caller, object_id, Opcode::DeleteObject) {
            Err(DataError::NotFound(_)) => {
                ctx.observed = true;
                out.write_u8(0);
                return Ok(());
            }
            found => found?,
        };

        // Forward Global deletes to home_region FIRST and propagate errors (except NotFound)
        // BEFORE removing locally!
        let ordered = if entry.is_remote_global(&self.cfg.region_name) {
            match self.forward_object_op(ctx, &entry, Opcode::DeleteObject, 0, payload) {
                Ok(_) | Err(DataError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
            true
        } else {
            self.persist_delete_if_logged(ctx, &entry)?
        };

        let check = if ordered {
            MutationCheck::default()
        } else {
            self.mutation_check(caller)
        };
        let removed = self.unlink_object_checked(check, &entry)?;
        if !ordered {
            ctx.unlogged_effect = true;
        }
        out.write_u8(u8::from(removed));
        Ok(())
    }

    pub(super) fn unlink_object(&self, entry: &Arc<ObjectEntry>) -> bool {
        self.unlink_object_checked(MutationCheck::default(), entry)
            .expect("unrestricted mutation")
    }

    fn unlink_object_checked(
        &self,
        check: MutationCheck<'_>,
        entry: &Arc<ObjectEntry>,
    ) -> Result<bool, DataError> {
        let object_id = entry.meta.object_id;
        let removed = {
            let mut cat =
                check.locked(|| self.catalog.write().unwrap_or_else(|e| e.into_inner()))?;
            entry.retire_deleted();
            if let Some(cur) = cat.by_id.get(&object_id)
                && Arc::ptr_eq(cur, entry)
            {
                let e = cat.by_id.remove(&object_id).unwrap();
                if !e.meta.ephemeral {
                    cat.remove_by_name(&e.meta.namespace, &e.meta.name);
                } else if e.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(e.meta.session_id, object_id);
                }
                Some(e)
            } else {
                None
            }
        };

        if let Some(e) = removed {
            self.reaper.retire(&e);
            e.close_and_wake();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn handle_blob_roots(
        &self,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let after = r.read_blob_id()?;
        let limit = match r.read_u32()? as usize {
            0 => MAX_BLOB_ROOTS_PAGE,
            n => n.min(MAX_BLOB_ROOTS_PAGE),
        };
        r.finish()?;
        let (ids, done) = self.blob_roots_page(after, limit);
        out.write_u8(u8::from(done));
        out.write_u32(ids.len() as u32);
        for id in &ids {
            out.write_raw(&id.to_bytes());
        }
        Ok(())
    }

    pub(super) fn handle_list_objects(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let kind_filter = r.read_u8()?;
        r.finish()?;

        if !namespace.is_empty() {
            authorize(caller, namespace, Opcode::ListObjects)?;
        }

        let filter_kind = if kind_filter == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_filter).ok_or_else(|| {
                DataError::InvalidArgument(format!("invalid kind_filter {kind_filter}"))
            })?)
        };

        let allow_reserved = can_read_reserved(caller);
        let mut settled = false;
        let mut items: Vec<ObjectMeta> = loop {
            let mut pending = Vec::new();
            let items = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id
                    .values()
                    .filter(|e| {
                        (allow_reserved || !e.meta.reserved_namespace)
                            && (namespace.is_empty() || e.meta.namespace == namespace)
                            && filter_kind.is_none_or(|k| e.meta.kind == k)
                    })
                    .filter(|e| {
                        let unlogged = self.creation_pending(e);
                        if unlogged && !settled {
                            pending.push(Arc::clone(e));
                        }
                        !unlogged
                    })
                    .map(|e| e.meta.clone())
                    .collect()
            };
            if settled || !self.settle_pending(ctx, &pending)? {
                break items;
            }
            settled = true;
        };
        items.sort_unstable_by_key(|m| m.object_id);

        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let count_pos = out.len();
        out.write_u32(0);
        let mut wire_bytes = 4usize;
        let mut written = 0u32;
        for m in items {
            let item_wire = 19usize
                .saturating_add(m.namespace.len())
                .saturating_add(m.name.len());
            if wire_bytes.saturating_add(item_wire) > max_frame {
                break;
            }
            wire_bytes += item_wire;
            out.write_u64(m.object_id);
            out.write_u8(m.kind as u8);
            out.write_u8(u8::from(m.ephemeral));
            out.write_u8(m.consistency as u8);
            out.write_str(&m.namespace);
            out.write_str(&m.name);
            written += 1;
        }
        out.patch_u32(count_pos, written);
        Ok(())
    }

    pub(super) fn handle_open_object(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let name = r.read_str_slice()?;
        let kind_raw = r.read_u8()?;
        r.finish()?;

        authorize_open_object(caller, namespace, name, kind_raw)?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "object name must not be empty".into(),
            ));
        }
        let expected_kind = if kind_raw == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_raw).ok_or_else(|| {
                DataError::InvalidArgument(format!("unknown object kind {kind_raw}"))
            })?)
        };
        self.open_named(ctx, caller, namespace, name, expected_kind, out)
    }

    /// Answer the id of the object named `namespace/name`, never creating it. Under a job's
    /// grant an object the grant does not name answers as one that does not exist.
    fn open_named(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        namespace: &str,
        name: &str,
        expected_kind: Option<ObjectKind>,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        if let Caller::Job(grant) = caller {
            self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
        }
        let not_found = || DataError::NotFound(format!("object '{namespace}/{name}' not found"));
        let pending = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.get_by_name(namespace, name)
                .and_then(|object_id| cat.by_id.get(&object_id))
                .filter(|e| self.creation_pending(e))
                .filter(|e| match caller {
                    Caller::Job(grant) => {
                        grant.names_object(e.grant_object_id(), e.meta.kind, &e.meta.namespace)
                    }
                    Caller::Role(SvidRoleKind::Scheduler) if e.meta.reserved_namespace => {
                        is_scheduler_billing_quota_target(
                            &e.meta.namespace,
                            &e.meta.name,
                            e.meta.kind,
                        )
                    }
                    _ => true,
                })
                .cloned()
        };
        if let Some(entry) = pending {
            // A publisher that holds the gate may already have committed the CREATE.
            self.settle_pending(ctx, std::slice::from_ref(&entry))?;
            #[cfg(test)]
            if let Some(hook) = abandoned::AFTER_OPEN_SETTLED.take() {
                hook();
            }
        }
        let entry = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let entry = cat
                .get_by_name(namespace, name)
                .and_then(|object_id| cat.by_id.get(&object_id))
                .filter(|e| !self.creation_pending(e))
                .ok_or_else(not_found)?;
            if let Caller::Job(grant) = caller
                && !grant.names_object(
                    entry.grant_object_id(),
                    entry.meta.kind,
                    &entry.meta.namespace,
                )
            {
                return Err(not_found());
            }
            if caller == Caller::Role(SvidRoleKind::Scheduler)
                && entry.meta.reserved_namespace
                && !is_scheduler_billing_quota_target(
                    &entry.meta.namespace,
                    &entry.meta.name,
                    entry.meta.kind,
                )
            {
                return Err(not_found());
            }
            Arc::clone(entry)
        };
        if let Caller::Job(grant) = caller {
            let raised_at = grant.raised_at();
            if entry.settled_through.load(Ordering::Acquire) < raised_at {
                match self.settle_before(ctx, &entry, raised_at) {
                    Ok(()) => self.recheck_grant(caller)?,
                    Err(DataError::NotFound(_)) => return Err(not_found()),
                    Err(err) => return Err(err),
                }
            }
        }
        if let Some(expected) = expected_kind
            && entry.meta.kind != expected
        {
            return Err(DataError::KindMismatch(format!(
                "object '{namespace}/{name}' has kind {:?}, requested {expected:?}",
                entry.meta.kind
            )));
        }
        let (read_token, write_token) = match &entry.body {
            PrimitiveBody::Future(f) => {
                let (read_token, write_token) = f.tokens();
                let (may_read, grant_may_write) = match caller {
                    Caller::Job(grant) => {
                        let now_ms = self.clock.now_unix_ms();
                        let grant_id = entry.grant_object_id();
                        let may_read = grant
                            .check_object(
                                Opcode::FutureAwait,
                                grant_id,
                                entry.meta.kind,
                                &entry.meta.namespace,
                                now_ms,
                            )
                            .is_ok();
                        let may_write = grant
                            .check_object(
                                Opcode::FutureResolve,
                                grant_id,
                                entry.meta.kind,
                                &entry.meta.namespace,
                                now_ms,
                            )
                            .is_ok();
                        (may_read, may_write)
                    }
                    _ => (true, true),
                };
                let may_write = grant_may_write
                    && authorize_reserved_write(
                        caller,
                        entry.meta.reserved_namespace,
                        Opcode::OpenObject,
                    )
                    .is_ok();
                (
                    if may_read { read_token } else { 0 },
                    if may_write { write_token } else { 0 },
                )
            }
            _ => (0, 0),
        };
        CreateOrOpenResp {
            object_id: entry.meta.object_id,
            created: false,
            kind: entry.meta.kind,
            consistency: entry.meta.consistency,
            read_token,
            write_token,
        }
        .encode(out);
        Ok(())
    }

    pub(super) fn handle_object_scan(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        stale_ok: bool,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let namespace = r.read_str_slice()?;
        let kind_filter = r.read_u8()?;
        let name_prefix = r.read_str_slice()?;
        let after_name = r.read_opt_str_slice()?;
        let limit_raw = r.read_u32()?;
        r.finish()?;

        if namespace.is_empty() {
            return Err(DataError::InvalidArgument(
                "namespace must not be empty".into(),
            ));
        }
        authorize(caller, namespace, Opcode::ObjectScan)?;

        let filter_kind = if kind_filter == 0 {
            None
        } else {
            Some(ObjectKind::from_u8(kind_filter).ok_or_else(|| {
                DataError::InvalidArgument(format!("invalid kind_filter {kind_filter}"))
            })?)
        };
        let limit = if limit_raw == 0 {
            MAX_OBJECT_SCAN_LIMIT as usize
        } else {
            (limit_raw as usize).min(MAX_OBJECT_SCAN_LIMIT as usize)
        };
        let max_frame = MAX_DATA_FRAME_LEN as usize;

        let mut resume_after = None;
        let mut cursor = None;
        let mut selected = Vec::new();
        let mut pending = Vec::new();
        let mut settled = false;
        let done = loop {
            #[cfg(test)]
            if resume_after.is_some() && tests::CHECK_SCAN_HOLDS.get() {
                assert!(
                    self.catalog.try_write().is_ok(),
                    "catalog still locked between batches"
                );
            }
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let Some(ns_map) = cat.by_name.get(namespace) else {
                break true;
            };

            let start_bound: Bound<&str> = match resume_after.as_deref().or(after_name) {
                Some(after) if after >= name_prefix => Bound::Excluded(after),
                _ => Bound::Included(name_prefix),
            };

            selected.reserve(limit.min(ns_map.len()));
            let mut wire_rows_bytes = 0usize;
            let mut last_examined = cursor.as_deref();
            let mut done = true;

            let mut batch_end = None;
            let names = ns_map.range::<str, _>((start_bound, Bound::Unbounded));
            for (i, (name, &object_id)) in names.take(MAX_OBJECT_SCAN_EXAMINED).enumerate() {
                #[cfg(test)]
                assert!(
                    !tests::CHECK_SCAN_HOLDS.get() || i < MAX_OBJECT_SCAN_EXAMINED,
                    "{} names visited in one hold",
                    i + 1
                );
                if !name.starts_with(name_prefix) {
                    break;
                }
                if i + 1 == MAX_OBJECT_SCAN_EXAMINED {
                    batch_end = Some((name, object_id));
                }
                let Some(entry) = cat.by_id.get(&object_id) else {
                    continue;
                };
                if self.creation_pending(entry) {
                    if !settled {
                        pending.push(Arc::clone(entry));
                    }
                    continue;
                }
                if selected.len() >= limit {
                    done = false;
                    break;
                }
                let matches_kind = filter_kind.is_none_or(|k| entry.meta.kind == k);
                let next_rows_bytes = if matches_kind {
                    wire_rows_bytes.saturating_add(22usize.saturating_add(name.len()))
                } else {
                    wire_rows_bytes
                };
                let total_wire = 9usize
                    .saturating_add(name.len())
                    .saturating_add(next_rows_bytes);
                if total_wire > max_frame {
                    if last_examined.is_none() {
                        return Err(DataError::InvalidFrame(format!(
                            "object name ({} bytes) exceeds max frame size",
                            name.len()
                        )));
                    }
                    done = false;
                    break;
                }

                last_examined = Some(name.as_str());
                if matches_kind {
                    wire_rows_bytes = next_rows_bytes;
                    selected.push(Arc::clone(entry));
                }
            }

            cursor = last_examined.map(str::to_owned);
            if done && let Some((name, last_object_id)) = batch_end {
                if cursor.is_none() {
                    resume_after = Some(name.clone());
                    continue;
                }
                // Check the range endpoint without walking or testing another name.
                let end = name_prefix.char_indices().rev().find_map(|(pos, ch)| {
                    let next = (ch..=char::MAX).nth(1)?;
                    let mut end = name_prefix[..pos].to_owned();
                    end.push(next);
                    Some(end)
                });
                let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
                done = ns_map
                    .range::<str, _>((Bound::Unbounded, upper))
                    .next_back()
                    .is_some_and(|(_, &last_id)| last_id == last_object_id);
            }
            drop(cat);
            if settled || !self.settle_pending(ctx, &pending)? {
                break done;
            }
            // A name met unlogged is published now: read the page again, once.
            settled = true;
            pending.clear();
            resume_after = None;
            cursor = None;
            selected.clear();
        };

        let mut now_ms: Option<u64> = None;
        out.write_u8(u8::from(done));
        out.write_str(cursor.as_deref().unwrap_or(""));
        out.write_u32(selected.len() as u32);
        for entry in &selected {
            self.wait_replicated_read_applies(entry, stale_ok)?;
            let count = match &entry.body {
                PrimitiveBody::Dict(d) => {
                    let eval_clock = (!follower_read)
                        .then(|| *now_ms.get_or_insert_with(|| self.clock.now_unix_ms()));
                    d.len_at(eval_clock)
                }
                PrimitiveBody::Queue(q) => {
                    let eval_clock = (!follower_read)
                        .then(|| *now_ms.get_or_insert_with(|| self.clock.now_unix_ms()));
                    q.live_count_readonly(eval_clock)
                }
                PrimitiveBody::Ring(r) => r.stats().len,
                PrimitiveBody::Counter(_) | PrimitiveBody::Lock(_) | PrimitiveBody::Future(_) => 0,
            };
            out.write_u64(entry.meta.object_id);
            out.write_u8(entry.meta.kind as u8);
            out.write_u8(entry.meta.consistency as u8);
            out.write_str(&entry.meta.name);
            out.write_u64(count);
        }
        Ok(())
    }
}
