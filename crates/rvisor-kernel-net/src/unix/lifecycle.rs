use super::*;

impl UnixTable {
    /// Create an unbound Unix domain socket (`socket(AF_UNIX, sock_type, 0)`).
    pub fn socket(
        &self,
        sock_type: UnixSockType,
        creator_creds: PeerCredentials,
    ) -> Result<EndpointId, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let (idx, arc) = self.alloc_slot_index()?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let generation = guard.advance_generation_to_live();
        guard.endpoint = Some(UnixEndpoint::new(sock_type, creator_creds, 1));
        Ok(EndpointId::new(idx, generation))
    }

    /// Create a connected pair of unbound Unix sockets (`socketpair(AF_UNIX, sock_type, 0)`).
    pub fn socketpair(
        &self,
        sock_type: UnixSockType,
        creds: PeerCredentials,
    ) -> Result<(EndpointId, EndpointId), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let (idx_a, arc_a) = self.alloc_slot_index()?;
        let (idx_b, arc_b) = match self.alloc_slot_index() {
            Ok(pair) => pair,
            Err(e) => {
                self.return_unused_slot_index(idx_a);
                return Err(e);
            }
        };

        let mut pair = Self::lock_pair(idx_a, &arc_a, idx_b, &arc_b);
        let (slot_a, slot_b) = pair.get_both();
        let slot_b = slot_b.expect("socketpair allocates two distinct indices");

        let gen_a = slot_a.advance_generation_to_live();
        let gen_b = slot_b.advance_generation_to_live();
        let id_a = EndpointId::new(idx_a, gen_a);
        let id_b = EndpointId::new(idx_b, gen_b);

        let mut ep_a = UnixEndpoint::new(sock_type, creds, 1);
        ep_a.state = UnixConnState::Connected { peer: id_b };
        ep_a.peer_creds = Some(creds);

        let mut ep_b = UnixEndpoint::new(sock_type, creds, 1);
        ep_b.state = UnixConnState::Connected { peer: id_a };
        ep_b.peer_creds = Some(creds);

        slot_a.endpoint = Some(ep_a);
        slot_b.endpoint = Some(ep_b);

        Ok((id_a, id_b))
    }

    /// Duplicate an open file description reference (`fd_refs += 1`).
    pub fn dup_fd(&self, id: EndpointId) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        ep.refs.fd_refs = ep.refs.fd_refs.checked_add(1).ok_or(Errno::ETOOMANYREFS)?;
        Ok(())
    }

    /// Pin an endpoint for a task entering a blocking syscall (e.g. `recvmsg`, Hazard O:D11.4).
    ///
    /// Survives snapshot/restore when stored in a task row, and prevents GC collection
    /// even if all FD-table references (`fd_refs`) are closed while blocked.
    pub fn pin_blocker(&self, id: EndpointId) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        ep.refs.blocker_pins = ep
            .refs
            .blocker_pins
            .checked_add(1)
            .ok_or(Errno::ETOOMANYREFS)?;
        Ok(())
    }

    /// Acquire a scoped RAII [`UnixBlockerGuard`] for a blocking operation.
    pub fn pin_blocker_guard(&self, id: EndpointId) -> Result<UnixBlockerGuard<'_>, Errno> {
        self.pin_blocker(id)?;
        Ok(UnixBlockerGuard {
            table: self,
            endpoint: id,
            active: true,
        })
    }

    /// Release a blocker pin (`blocker_pins -= 1`), triggering teardown if all refs reach zero.
    pub fn unpin_blocker(
        &self,
        id: EndpointId,
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let teardown = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(id)?;
            if ep.refs.blocker_pins == 0 {
                return Err(Errno::EINVAL);
            }
            ep.refs.blocker_pins -= 1;
            if ep.refs.total() == 0 {
                Some(self.extract_dead_slot_locked(id, &mut guard))
            } else {
                None
            }
        };
        if let Some((item, recycled)) = teardown {
            if let Some(idx) = recycled {
                self.free_list.lock().expect("free_list poisoned").push(idx);
            }
            self.finish_teardown_cascade(item, deferred);
        }
        Ok(())
    }

    /// Close one FD-table reference (`fd_refs -= 1`).
    ///
    /// Returns `Ok(true)` if the endpoint reached zero total references and was destroyed,
    /// or `Ok(false)` if it remains alive via another FD, an in-flight `SCM_RIGHTS` reference,
    /// or an active `blocker_pins` pin.
    pub fn close(&self, id: EndpointId, deferred: &mut DeferredActions) -> Result<bool, Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let teardown = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(id)?;
            if ep.refs.fd_refs == 0 {
                return Err(Errno::EBADF);
            }
            ep.refs.fd_refs -= 1;
            if ep.refs.total() == 0 {
                Some(self.extract_dead_slot_locked(id, &mut guard))
            } else {
                None
            }
        };
        if let Some((item, recycled)) = teardown {
            if let Some(idx) = recycled {
                self.free_list.lock().expect("free_list poisoned").push(idx);
            }
            self.finish_teardown_cascade(item, deferred);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn extract_dead_slot_locked(
        &self,
        id: EndpointId,
        guard: &mut Slot,
    ) -> (ExtractedTeardown, Option<u32>) {
        let ep = guard.endpoint.take().expect("endpoint was live");
        let retired = guard.advance_generation_to_free();
        let recycled = if retired { None } else { Some(id.index) };
        let had_unread_data = ep.sock_type.is_connection_oriented() && ep.recv_bytes > 0;
        let peer = if ep.sock_type.is_connection_oriented() {
            ep.connected_peer()
        } else {
            None
        };
        let accept_queue = match ep.state {
            UnixConnState::Listening { accept_queue, .. } => accept_queue,
            _ => VecDeque::new(),
        };
        (
            ExtractedTeardown {
                id,
                local_addr: ep.local_addr,
                peer,
                had_unread_data,
                recv_queue: ep.recv_queue,
                accept_queue,
            },
            recycled,
        )
    }

    /// Iteratively tear down an endpoint and any cascading zero-ref in-flight Unix endpoints
    /// (O(1) stack depth, never holding more than one slot lock at a time, deferring all wakes
    /// and foreign FD releases into `deferred`).
    pub(super) fn finish_teardown_cascade(
        &self,
        initial: ExtractedTeardown,
        deferred: &mut DeferredActions,
    ) {
        let mut worklist = vec![initial];

        while let Some(item) = worklist.pop() {
            let closed_addr = item.local_addr;
            match &closed_addr {
                UnixAddr::Abstract(name) => {
                    let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                    if ns.get(name) == Some(&item.id) {
                        ns.remove(name);
                    }
                }
                UnixAddr::Pathname(path) => {
                    if let Some(hook) = &self.path_hook {
                        hook.unbind_path(path, item.id);
                    } else {
                        let mut ns = self.path_ns.lock().expect("path_ns poisoned");
                        if ns.get(path).map(|(id, _)| *id) == Some(item.id) {
                            ns.remove(path);
                        }
                    }
                }
                UnixAddr::Unbound => {}
            }

            if let Some(peer_id) = item.peer
                && let Ok(p_arc) = self.slot_arc(peer_id.index)
            {
                let mut p_guard = p_arc.lock().expect("peer slot lock poisoned");
                if p_guard.generation == peer_id.generation
                    && let Some(peer_ep) = &mut p_guard.endpoint
                    && peer_ep.connected_peer() == Some(item.id)
                {
                    if !closed_addr.is_unbound() {
                        for msg in &mut peer_ep.recv_queue {
                            if msg.sender_addr.is_unbound() {
                                msg.sender_addr = closed_addr.clone();
                            }
                        }
                    }
                    peer_ep.peer_closed = true;
                    peer_ep.peer_shut_wr = true;
                    let mut wake = Readiness::IN | Readiness::HUP | Readiness::RDHUP;
                    if item.had_unread_data {
                        peer_ep.peer_reset = true;
                        peer_ep.options.last_error = Errno::ECONNRESET.0;
                        wake |= Readiness::ERR;
                    }
                    deferred.push_wake(peer_id.wait_token(), wake);
                }
            }

            for child_id in item.accept_queue {
                if let Some(mut next) = self.dec_inflight_and_maybe_extract(child_id) {
                    // Linux `unix_release_sock`: closing a listener with unaccepted
                    // connections resets each pending client with `ECONNRESET`.
                    next.had_unread_data = true;
                    worklist.push(next);
                }
            }

            for msg in item.recv_queue {
                for fd in msg.rights {
                    if let Some(right_ep) = fd.unix_endpoint {
                        if let Some(next) = self.dec_inflight_and_maybe_extract(right_ep) {
                            worklist.push(next);
                        }
                    } else {
                        deferred.push_release_fd(fd);
                    }
                }
            }
        }
    }

    pub(super) fn dec_inflight_and_maybe_extract(
        &self,
        id: EndpointId,
    ) -> Option<ExtractedTeardown> {
        let arc = self.slot_arc(id.index).ok()?;
        let extracted = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            if guard.generation != id.generation {
                return None;
            }
            let ep = guard.endpoint.as_mut()?;
            ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
            if ep.refs.total() == 0 {
                Some(self.extract_dead_slot_locked(id, &mut guard))
            } else {
                None
            }
        };
        if let Some((item, recycled)) = extracted {
            if let Some(idx) = recycled {
                self.free_list.lock().expect("free_list poisoned").push(idx);
            }
            Some(item)
        } else {
            None
        }
    }

    /// Bind an unbound Unix socket to an abstract name or filesystem pathname.
    pub fn bind(&self, id: EndpointId, addr: UnixAddr) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;

        match addr {
            UnixAddr::Unbound => {
                // Linux `unix_autobind`: `bind(fd, &sa_family_only, sizeof(sa_family_t))`
                // assigns a free 5-lowercase-hex-digit abstract namespace name (`\0xxxxx`).
                // Strict lock order: abstract_ns -> Slot(id).
                let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                let mut guard = arc.lock().expect("slot lock poisoned");
                let ep = guard.live_mut(id)?;
                if !ep.local_addr.is_unbound() {
                    return Ok(());
                }
                const AUTOBIND_SPACE: u32 = 0x10_0000; // 5 hex digits (0x00000..=0xfffff)
                let start = self.autobind_next.fetch_add(1, Ordering::Relaxed) & 0x000f_ffff;
                for offset in 0..AUTOBIND_SPACE {
                    let candidate = start.wrapping_add(offset) & 0x000f_ffff;
                    let name = format!("{candidate:05x}").into_bytes();
                    if let std::collections::btree_map::Entry::Vacant(slot) = ns.entry(name) {
                        self.autobind_next
                            .store(candidate.wrapping_add(1) & 0x000f_ffff, Ordering::Relaxed);
                        ep.local_addr = UnixAddr::Abstract(slot.key().clone());
                        slot.insert(id);
                        return Ok(());
                    }
                }
                Err(Errno::ENOSPC)
            }
            UnixAddr::Abstract(name) => {
                if name.is_empty() || name.len() > types::UNIX_PATH_MAX - 1 {
                    return Err(Errno::EINVAL);
                }
                // Strict lock order: abstract_ns -> Slot(id).
                let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                if ns.contains_key(&name) {
                    return Err(Errno::EADDRINUSE);
                }
                let mut guard = arc.lock().expect("slot lock poisoned");
                let ep = guard.live_mut(id)?;
                if !ep.local_addr.is_unbound() {
                    return Err(Errno::EINVAL);
                }
                ep.local_addr = UnixAddr::Abstract(name.clone());
                ns.insert(name, id);
                Ok(())
            }
            UnixAddr::Pathname(path) => {
                if path.is_empty() || path.len() >= types::UNIX_PATH_MAX || path.contains(&0) {
                    return Err(Errno::EINVAL);
                }
                if let Some(hook) = &self.path_hook {
                    {
                        let guard = arc.lock().expect("slot lock poisoned");
                        let ep = guard.live_ref(id)?;
                        if !ep.local_addr.is_unbound() {
                            return Err(Errno::EINVAL);
                        }
                    }
                    // Invoke VFS hook with NO slot lock held.
                    hook.bind_path(&path, id)?;
                    let mut guard = arc.lock().expect("slot lock poisoned");
                    let res = match guard.live_mut(id) {
                        Ok(ep) if ep.local_addr.is_unbound() => {
                            ep.local_addr = UnixAddr::Pathname(path.clone());
                            Ok(())
                        }
                        Ok(_) => Err(Errno::EINVAL),
                        Err(e) => Err(e),
                    };
                    drop(guard);
                    if res.is_err() {
                        hook.unbind_path(&path, id);
                    }
                    res
                } else {
                    // Strict lock order: path_ns -> Slot(id).
                    let mut ns = self.path_ns.lock().expect("path_ns poisoned");
                    if ns.contains_key(&path) {
                        return Err(Errno::EADDRINUSE);
                    }
                    let mut guard = arc.lock().expect("slot lock poisoned");
                    let ep = guard.live_mut(id)?;
                    if !ep.local_addr.is_unbound() {
                        return Err(Errno::EINVAL);
                    }
                    ep.local_addr = UnixAddr::Pathname(path.clone());
                    ns.insert(path, (id, None));
                    Ok(())
                }
            }
        }
    }

    /// Pre-validate a pathname `bind(2)` before creating any VFS `S_IFSOCK` node.
    ///
    /// Verifies that `path` is non-empty, `< UNIX_PATH_MAX`, contains no embedded NULs,
    /// and that `id` is a live, currently unbound endpoint (`EINVAL` otherwise).
    pub fn validate_pathname_bind(&self, id: EndpointId, path: &[u8]) -> Result<(), Errno> {
        if path.is_empty() || path.len() >= types::UNIX_PATH_MAX || path.contains(&0) {
            return Err(Errno::EINVAL);
        }
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_ref(id)?;
        if !ep.local_addr.is_unbound() {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Bind an unbound Unix socket to a filesystem pathname whose VFS socket inode
    /// was just freshly created via `mknod(S_IFSOCK)`. Replaces any stale `path_ns`
    /// entry whose previous VFS node was unlinked while its socket remained open.
    pub fn bind_pathname_vfs(
        &self,
        id: EndpointId,
        path: Vec<u8>,
        vfs_ino: Option<u64>,
    ) -> Result<(), Errno> {
        if path.is_empty() || path.len() >= types::UNIX_PATH_MAX || path.contains(&0) {
            return Err(Errno::EINVAL);
        }
        if self.path_hook.is_some() {
            return self.bind(id, UnixAddr::Pathname(path));
        }
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut ns = self.path_ns.lock().expect("path_ns poisoned");
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        if !ep.local_addr.is_unbound() {
            return Err(Errno::EINVAL);
        }
        ep.local_addr = UnixAddr::Pathname(path.clone());
        ns.insert(path, (id, vfs_ino));
        Ok(())
    }

    /// Verify that a VFS-resolved socket inode `vfs_ino` matches the currently bound
    /// `path_ns` entry for `path`. Returns `Err(ECONNREFUSED)` if no socket is bound
    /// at `path` or if the bound entry recorded a different VFS inode number.
    pub fn verify_pathname_vfs_ino(&self, path: &[u8], vfs_ino: u64) -> Result<(), Errno> {
        if self.path_hook.is_some() {
            return Ok(());
        }
        let ns = self.path_ns.lock().expect("path_ns poisoned");
        match ns.get(path) {
            Some(&(_, Some(bound_ino))) if bound_ino != vfs_ino => Err(Errno::ECONNREFUSED),
            Some(_) => Ok(()),
            None => Err(Errno::ECONNREFUSED),
        }
    }

    /// Returns `true` if `id` is a live `SOCK_DGRAM` endpoint.
    pub fn is_dgram(&self, id: EndpointId) -> bool {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let Ok(arc) = self.slot_arc(id.index) else {
            return false;
        };
        let guard = arc.lock().expect("slot lock poisoned");
        guard
            .live_ref(id)
            .is_ok_and(|ep| ep.sock_type == UnixSockType::Dgram)
    }

    /// Put a bound `SOCK_STREAM` or `SOCK_SEQPACKET` socket into listening state.
    pub fn listen(
        &self,
        id: EndpointId,
        backlog: i32,
        listen_creds: PeerCredentials,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(id.index)?;
        let mut guard = arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;

        if !ep.sock_type.is_connection_oriented() {
            return Err(Errno::EOPNOTSUPP);
        }
        if ep.local_addr.is_unbound() {
            return Err(Errno::EINVAL);
        }

        let cap = if backlog <= 0 {
            1
        } else {
            (backlog as usize).min(UNIX_MAX_BACKLOG)
        };

        match &mut ep.state {
            UnixConnState::Unconnected => {
                ep.state = UnixConnState::Listening {
                    backlog: cap,
                    accept_queue: VecDeque::new(),
                };
                ep.listen_creds = Some(listen_creds);
                Ok(())
            }
            UnixConnState::Listening { backlog: b, .. } => {
                *b = cap;
                ep.listen_creds = Some(listen_creds);
                Ok(())
            }
            UnixConnState::Connected { .. } => Err(Errno::EINVAL),
        }
    }

    pub(super) fn resolve_addr(&self, addr: &UnixAddr) -> Result<EndpointId, Errno> {
        match addr {
            UnixAddr::Unbound => Err(Errno::EINVAL),
            UnixAddr::Abstract(name) => {
                let ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
                ns.get(name).copied().ok_or(Errno::ECONNREFUSED)
            }
            UnixAddr::Pathname(path) => {
                if let Some(hook) = &self.path_hook {
                    hook.lookup_path(path)
                } else {
                    let ns = self.path_ns.lock().expect("path_ns poisoned");
                    ns.get(path).map(|(id, _)| *id).ok_or(Errno::ENOENT)
                }
            }
        }
    }

    /// Connect a Unix socket to a bound address (or disconnect a `SOCK_DGRAM` socket with `UnixAddr::Unbound`).
    pub fn connect(
        &self,
        client_id: EndpointId,
        target_addr: &UnixAddr,
        caller_creds: PeerCredentials,
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let client_arc = self.slot_arc(client_id.index)?;

        let client_type = {
            let guard = client_arc.lock().expect("slot lock poisoned");
            guard.live_ref(client_id)?.sock_type
        };

        if client_type == UnixSockType::Dgram && target_addr.is_unbound() {
            let mut guard = client_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(client_id)?;
            ep.state = UnixConnState::Unconnected;
            ep.peer_creds = None;
            return Ok(());
        }

        // Resolve target outside all endpoint locks.
        let server_id = self.resolve_addr(target_addr)?;
        let server_arc = self.slot_arc(server_id.index)?;

        let is_abstract = matches!(target_addr, UnixAddr::Abstract(_));
        let wrong_type_err = if is_abstract {
            // Linux `unix_find_socket_byname` matches abstract sockets by (name, sk_type),
            // so a type mismatch appears as not-found (`ECONNREFUSED`).
            Errno::ECONNREFUSED
        } else {
            Errno::EPROTOTYPE
        };

        if client_type == UnixSockType::Dgram {
            // Lock (client, server) in strictly ascending index order; self-connect locks ONCE!
            let mut pair =
                Self::lock_pair(client_id.index, &client_arc, server_id.index, &server_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_mut(client_id)?;
                    if ep.sock_type != UnixSockType::Dgram {
                        return Err(wrong_type_err);
                    }
                    ep.state = UnixConnState::Connected { peer: client_id };
                    ep.peer_creds = Some(ep.creator_creds);
                }
                (client_slot, Some(server_slot)) => {
                    let server_ep = server_slot
                        .live_ref(server_id)
                        .map_err(|_| Errno::ECONNREFUSED)?;
                    if server_ep.sock_type != UnixSockType::Dgram {
                        return Err(wrong_type_err);
                    }
                    let server_creds = server_ep.creator_creds;
                    let client_ep = client_slot.live_mut(client_id)?;
                    client_ep.state = UnixConnState::Connected { peer: server_id };
                    client_ep.peer_creds = Some(server_creds);
                }
            }
            deferred.push_wake(client_id.wait_token(), Readiness::OUT);
            return Ok(());
        }

        // Connection-oriented (SOCK_STREAM / SOCK_SEQPACKET):
        // Pre-allocate the accepted server-side peer slot BEFORE locking (client, server).
        let (acc_idx, acc_arc) = self.alloc_slot_index()?;

        let mut order: Vec<(u32, Arc<Mutex<Slot>>)> = vec![
            (client_id.index, Arc::clone(&client_arc)),
            (server_id.index, Arc::clone(&server_arc)),
            (acc_idx, Arc::clone(&acc_arc)),
        ];
        order.sort_by_key(|(idx, _)| *idx);
        order.dedup_by_key(|(idx, _)| *idx);

        let mut guards: Vec<(u32, MutexGuard<'_, Slot>)> = order
            .iter()
            .map(|(idx, arc)| (*idx, arc.lock().expect("slot lock poisoned")))
            .collect();

        if client_id.index == server_id.index {
            drop(guards);
            self.return_unused_slot_index(acc_idx);
            return Err(Errno::EINVAL);
        }

        let validation: Result<(UnixSockType, UnixAddr, Option<PeerCredentials>, bool), Errno> =
            (|| {
                let client_slot = &guards
                    .iter()
                    .find(|(idx, _)| *idx == client_id.index)
                    .unwrap()
                    .1;
                let client_ep = client_slot.live_ref(client_id)?;
                match client_ep.state {
                    UnixConnState::Unconnected => {}
                    UnixConnState::Connected { .. } => return Err(Errno::EISCONN),
                    UnixConnState::Listening { .. } => return Err(Errno::EINVAL),
                }

                let server_slot = &guards
                    .iter()
                    .find(|(idx, _)| *idx == server_id.index)
                    .unwrap()
                    .1;
                let server_ep = server_slot
                    .live_ref(server_id)
                    .map_err(|_| Errno::ECONNREFUSED)?;
                if server_ep.sock_type != client_ep.sock_type {
                    return Err(wrong_type_err);
                }
                match &server_ep.state {
                    UnixConnState::Listening {
                        backlog,
                        accept_queue,
                    } => {
                        if accept_queue.len() >= *backlog {
                            return Err(Errno::EAGAIN);
                        }
                    }
                    _ => return Err(Errno::ECONNREFUSED),
                }
                Ok((
                    server_ep.sock_type,
                    server_ep.local_addr.clone(),
                    server_ep.listen_creds.or(Some(server_ep.creator_creds)),
                    server_ep.options.passcred,
                ))
            })();

        let (sock_type, server_addr, server_creds, inherit_passcred) = match validation {
            Ok(info) => info,
            Err(e) => {
                drop(guards);
                self.return_unused_slot_index(acc_idx);
                return Err(e);
            }
        };

        let accepted_id = {
            let acc_slot = &mut guards
                .iter_mut()
                .find(|(idx, _)| *idx == acc_idx)
                .unwrap()
                .1;
            let acc_gen = acc_slot.advance_generation_to_live();
            let id = EndpointId::new(acc_idx, acc_gen);
            let mut ep = UnixEndpoint::new(sock_type, server_creds.unwrap_or(caller_creds), 0);
            ep.refs.inflight_refs = 1;
            ep.local_addr = server_addr;
            ep.state = UnixConnState::Connected { peer: client_id };
            ep.peer_creds = Some(caller_creds);
            ep.options.passcred = inherit_passcred;
            acc_slot.endpoint = Some(ep);
            id
        };

        {
            let client_slot = &mut guards
                .iter_mut()
                .find(|(idx, _)| *idx == client_id.index)
                .unwrap()
                .1;
            let client_ep = client_slot.live_mut(client_id).expect("validated live");
            client_ep.state = UnixConnState::Connected { peer: accepted_id };
            client_ep.peer_creds = server_creds;
        }

        {
            let server_slot = &mut guards
                .iter_mut()
                .find(|(idx, _)| *idx == server_id.index)
                .unwrap()
                .1;
            let server_ep = server_slot.live_mut(server_id).expect("validated live");
            if let UnixConnState::Listening { accept_queue, .. } = &mut server_ep.state {
                accept_queue.push_back(accepted_id);
            }
        }

        drop(guards);

        deferred.push_wake(server_id.wait_token(), Readiness::IN);
        deferred.push_wake(client_id.wait_token(), Readiness::OUT);
        Ok(())
    }

    /// Accept the next pending connection from a listening Unix socket.
    pub fn accept(
        &self,
        listener_id: EndpointId,
        deferred: &mut DeferredActions,
    ) -> Result<(EndpointId, UnixAddr), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let listener_arc = self.slot_arc(listener_id.index)?;

        let accepted_id = {
            let mut guard = listener_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(listener_id)?;
            if !ep.sock_type.is_connection_oriented() {
                return Err(Errno::EOPNOTSUPP);
            }
            match &mut ep.state {
                UnixConnState::Listening { accept_queue, .. } => {
                    accept_queue.pop_front().ok_or(Errno::EAGAIN)?
                }
                _ => return Err(Errno::EINVAL),
            }
        };

        let acc_arc = self.slot_arc(accepted_id.index)?;
        let peer_id = {
            let mut guard = acc_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(accepted_id)?;
            ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
            ep.refs.fd_refs = ep.refs.fd_refs.checked_add(1).ok_or(Errno::ETOOMANYREFS)?;
            ep.connected_peer()
        };

        let peer_addr = if let Some(pid) = peer_id {
            if let Ok(p_arc) = self.slot_arc(pid.index) {
                let g = p_arc.lock().expect("slot lock poisoned");
                g.live_ref(pid)
                    .map(|p| p.local_addr.clone())
                    .unwrap_or(UnixAddr::Unbound)
            } else {
                UnixAddr::Unbound
            }
        } else {
            UnixAddr::Unbound
        };

        deferred.push_wake(listener_id.wait_token(), Readiness::OUT);
        Ok((accepted_id, peer_addr))
    }
}
