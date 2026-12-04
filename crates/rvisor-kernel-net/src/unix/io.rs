use super::*;

impl UnixTable {
    /// Convenience wrapper over [`Self::sendmsg`] with no destination address and no control data.
    pub fn send(
        &self,
        sender_id: EndpointId,
        data: &[u8],
        flags: MsgFlags,
        caller_creds: PeerCredentials,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        self.sendmsg(
            sender_id,
            data,
            None,
            SendControl::default(),
            flags,
            caller_creds,
            deferred,
        )
    }

    /// Send data and optional ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) on a Unix socket.
    ///
    /// When `Err(Errno::EPIPE)` is returned, callers should check [`should_raise_sigpipe`]
    /// (`!flags.contains(MsgFlags::NOSIGNAL)`) to determine whether to deliver `SIGPIPE`.
    #[allow(clippy::too_many_arguments)]
    pub fn sendmsg(
        &self,
        sender_id: EndpointId,
        data: &[u8],
        dest_addr: Option<&UnixAddr>,
        control: SendControl,
        _flags: MsgFlags,
        caller_creds: PeerCredentials,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        if control.rights.len() > SCM_MAX_FD {
            return Err(Errno::EINVAL);
        }

        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let sender_arc = self.slot_arc(sender_id.index)?;

        // Phase 1: Inspect sender and determine target endpoint without nesting namespace & slot locks.
        let (sender_type, maybe_peer, sender_addr) = {
            let guard = sender_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(sender_id)?;
            if ep.shut_wr {
                return Err(Errno::EPIPE);
            }
            match ep.sock_type {
                UnixSockType::Stream => {
                    if dest_addr.is_some() {
                        return match ep.state {
                            UnixConnState::Connected { .. } => Err(Errno::EISCONN),
                            _ => Err(Errno::EOPNOTSUPP),
                        };
                    }
                    let peer = match ep.state {
                        UnixConnState::Connected { peer } => peer,
                        _ => return Err(Errno::ENOTCONN),
                    };
                    (ep.sock_type, Some(peer), ep.local_addr.clone())
                }
                UnixSockType::SeqPacket => {
                    // Linux `unix_seqpacket_sendmsg` requires `TCP_ESTABLISHED` (`ENOTCONN`
                    // regardless of whether `dest_addr` was provided) and ignores any
                    // destination address once connected.
                    let peer = match ep.state {
                        UnixConnState::Connected { peer } => peer,
                        _ => return Err(Errno::ENOTCONN),
                    };
                    (ep.sock_type, Some(peer), ep.local_addr.clone())
                }
                UnixSockType::Dgram => {
                    let peer = match ep.state {
                        UnixConnState::Connected { peer } => Some(peer),
                        _ => None,
                    };
                    (ep.sock_type, peer, ep.local_addr.clone())
                }
            }
        };

        let target_id = if sender_type == UnixSockType::Dgram
            && let Some(addr) = dest_addr
        {
            self.resolve_addr(addr)?
        } else {
            maybe_peer.ok_or(Errno::EDESTADDRREQ)?
        };
        let target_arc = self.slot_arc(target_id.index).map_err(|_| {
            if sender_type.is_connection_oriented() {
                Errno::EPIPE
            } else {
                Errno::ECONNREFUSED
            }
        })?;

        // Linux `unix_stream_sendmsg`: a 0-length send on `SOCK_STREAM` never allocates
        // an skb, so any attached `SCM_RIGHTS` FDs are discarded after validating peer state.
        let discard_zero_stream = sender_type == UnixSockType::Stream && data.is_empty();
        let had_rights = !control.rights.is_empty();
        let wrong_type_err = if matches!(dest_addr, Some(UnixAddr::Abstract(_))) {
            Errno::ECONNREFUSED
        } else {
            Errno::EPROTOTYPE
        };

        // Phase 2: Pre-increment `inflight_refs` for any Unix sockets inside `SCM_RIGHTS`
        // (one slot at a time so we never nest arbitrary rights locks with sender/target).
        let mut incremented_rights: Vec<EndpointId> = Vec::new();
        if !discard_zero_stream {
            for fd in &control.rights {
                if let Some(r_ep) = fd.unix_endpoint {
                    let res = (|| -> Result<(), Errno> {
                        let r_arc = self.slot_arc(r_ep.index)?;
                        let mut r_guard = r_arc.lock().expect("right slot lock poisoned");
                        let ep = r_guard.live_mut(r_ep)?;
                        ep.refs.inflight_refs = ep
                            .refs
                            .inflight_refs
                            .checked_add(1)
                            .ok_or(Errno::ETOOMANYREFS)?;
                        Ok(())
                    })();
                    if let Err(e) = res {
                        self.rollback_inflight_increments(&incremented_rights, deferred);
                        return Err(e);
                    }
                    incremented_rights.push(r_ep);
                }
            }
        }

        // Phase 3: Lock (sender, target) in strictly ascending index order (self-send locks ONCE).
        let mut discarded_rights: Vec<crate::abi::FdHandle> = Vec::new();
        let send_result: Result<usize, Errno> = {
            let mut pair =
                Self::lock_pair(sender_id.index, &sender_arc, target_id.index, &target_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_mut(sender_id)?;
                    if ep.shut_wr || ep.shut_rd {
                        Err(Errno::EPIPE)
                    } else if ep.sock_type != sender_type {
                        Err(wrong_type_err)
                    } else if discard_zero_stream {
                        discarded_rights = control.rights;
                        Ok(0)
                    } else {
                        let sender_passcred = ep.options.passcred;
                        let sender_sndbuf = ep.options.sndbuf as usize;
                        let sender_sndbuf_locked = ep.options.sndbuf_locked;
                        let effective_creds = if caller_creds.pid == 0 && ep.creator_creds.pid != 0
                        {
                            ep.creator_creds
                        } else {
                            caller_creds
                        };
                        enqueue_into_target(
                            ep,
                            sender_type,
                            sender_sndbuf,
                            sender_sndbuf_locked,
                            sender_passcred,
                            sender_addr,
                            data,
                            control,
                            effective_creds,
                        )
                    }
                }
                (sender_slot, Some(target_slot)) => {
                    let sender_info =
                        (|| -> Result<(usize, bool, bool, PeerCredentials), Errno> {
                            let s_ep = sender_slot.live_ref(sender_id)?;
                            if s_ep.shut_wr {
                                return Err(Errno::EPIPE);
                            }
                            if s_ep.sock_type.is_connection_oriented() && s_ep.peer_closed {
                                return Err(Errno::EPIPE);
                            }
                            let effective_creds =
                                if caller_creds.pid == 0 && s_ep.creator_creds.pid != 0 {
                                    s_ep.creator_creds
                                } else {
                                    caller_creds
                                };
                            Ok((
                                s_ep.options.sndbuf as usize,
                                s_ep.options.sndbuf_locked,
                                s_ep.options.passcred,
                                effective_creds,
                            ))
                        })();

                    match sender_info {
                        Err(e) => Err(e),
                        Ok((
                            sender_sndbuf,
                            sender_sndbuf_locked,
                            sender_passcred,
                            effective_creds,
                        )) => {
                            let target_res = target_slot.live_mut(target_id).map_err(|_| {
                                if sender_type.is_connection_oriented() {
                                    Errno::EPIPE
                                } else {
                                    Errno::ECONNREFUSED
                                }
                            });
                            match target_res {
                                Err(e) => Err(e),
                                Ok(t_ep) => {
                                    if t_ep.sock_type != sender_type {
                                        Err(wrong_type_err)
                                    } else if t_ep.shut_rd {
                                        Err(Errno::EPIPE)
                                    } else if discard_zero_stream {
                                        discarded_rights = control.rights;
                                        Ok(0)
                                    } else {
                                        enqueue_into_target(
                                            t_ep,
                                            sender_type,
                                            sender_sndbuf,
                                            sender_sndbuf_locked,
                                            sender_passcred,
                                            sender_addr,
                                            data,
                                            control,
                                            effective_creds,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        match send_result {
            Ok(n) => {
                if discard_zero_stream {
                    for fd in discarded_rights {
                        if fd.unix_endpoint.is_none() {
                            deferred.push_release_fd(fd);
                        }
                    }
                } else {
                    if had_rights {
                        self.bump_gc_graph_gen();
                    }
                    deferred.push_wake(target_id.wait_token(), Readiness::IN);
                }
                Ok(n)
            }
            Err(e) => {
                self.rollback_inflight_increments(&incremented_rights, deferred);
                Err(e)
            }
        }
    }

    pub(super) fn rollback_inflight_increments(
        &self,
        ids: &[EndpointId],
        deferred: &mut DeferredActions,
    ) {
        for &id in ids {
            if let Some(item) = self.dec_inflight_and_maybe_extract(id) {
                self.finish_teardown_cascade(item, deferred);
            }
        }
    }

    /// Convenience wrapper over [`Self::recvmsg`] using default control limits.
    pub fn recv(
        &self,
        ep_id: EndpointId,
        out: &mut [u8],
        flags: MsgFlags,
        deferred: &mut DeferredActions,
    ) -> Result<RecvOutput, Errno> {
        self.recvmsg(ep_id, out, flags, RecvControlLimit::default(), deferred)
    }

    /// Receive data and ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) from a Unix socket.
    ///
    /// Supports `MSG_PEEK`, `MSG_TRUNC`, `MSG_DONTWAIT`, `MSG_EOR` (`SOCK_SEQPACKET`),
    /// and `MSG_CTRUNC` (truncating excess `SCM_RIGHTS` and releasing them outside locks).
    pub fn recvmsg(
        &self,
        ep_id: EndpointId,
        out: &mut [u8],
        flags: MsgFlags,
        limit: RecvControlLimit,
        deferred: &mut DeferredActions,
    ) -> Result<RecvOutput, Errno> {
        self.recvmsg_taking_rights(ep_id, out, flags, limit, deferred, |_, _| true)
    }

    /// Receive data and ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) from a Unix socket,
    /// calling `take_right(right, peek)` for each right about to be returned, while
    /// `gc_lock.read()` is still held.
    ///
    /// The callback takes the receiver's reference: for `MSG_PEEK` it pins the description,
    /// for a real receive it moves the in-flight reference to an external pin. Doing both
    /// under the lock means a collection never runs between the queue being read and the
    /// reference being taken, so it never sees a right that is in no queue and not yet held.
    ///
    /// For `MSG_PEEK` it runs with the receiver's `Slot` lock held, so no other receive can
    /// take the message and drop the right first: it must not block or take a kernel lock.
    /// For a real receive no `Slot` lock is held.
    ///
    /// A right for which the callback returns `false` is left out of `output.rights` and sets
    /// `MsgFlags::CTRUNC`; a received one is then released as a truncated right is.
    pub fn recvmsg_taking_rights<P>(
        &self,
        ep_id: EndpointId,
        out: &mut [u8],
        flags: MsgFlags,
        limit: RecvControlLimit,
        deferred: &mut DeferredActions,
        mut take_right: P,
    ) -> Result<RecvOutput, Errno>
    where
        P: FnMut(crate::abi::FdHandle, bool) -> bool,
    {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self.slot_arc(ep_id.index)?;
        let peek = flags.contains(MsgFlags::PEEK);

        let mut transferred_unix: Vec<EndpointId> = Vec::new();
        let mut peeked_unix: Vec<EndpointId> = Vec::new();
        let mut dropped_unix: Vec<EndpointId> = Vec::new();
        let mut removed_rights = false;
        let mut wake_peer: Option<EndpointId> = None;
        let mut lookup_peer_addr: Option<EndpointId> = None;

        let mut output: RecvOutput = {
            let mut guard = arc.lock().expect("slot lock poisoned");
            let ep = guard.live_mut(ep_id)?;

            if ep.is_listening() {
                return Err(Errno::EINVAL);
            }

            if ep.recv_queue.is_empty() {
                if ep.shut_rd {
                    return Ok(RecvOutput::default());
                }
                if ep.sock_type.is_connection_oriented() {
                    if ep.peer_reset {
                        if !peek {
                            ep.peer_reset = false;
                            if ep.options.last_error == Errno::ECONNRESET.0 {
                                ep.options.last_error = 0;
                            }
                        }
                        return Err(Errno::ECONNRESET);
                    }
                    if ep.peer_closed || ep.peer_shut_wr {
                        return Ok(RecvOutput::default());
                    }
                    if matches!(ep.state, UnixConnState::Unconnected) {
                        return Err(Errno::ENOTCONN);
                    }
                }
                return Err(Errno::EAGAIN);
            }

            if ep.sock_type.preserves_boundaries() {
                let mut out_flags = MsgFlags::empty();
                let mut rights = Vec::new();
                let (orig_len, copy_len, src_addr, msg_creds) = if peek {
                    let front = ep.recv_queue.front().expect("checked non-empty");
                    let orig = front.unread_len();
                    let copy = out.len().min(orig);
                    out[..copy].copy_from_slice(&front.unread_slice()[..copy]);
                    if front.rights.len() > limit.max_rights {
                        out_flags |= MsgFlags::CTRUNC;
                    }
                    for &fd in front.rights.iter().take(limit.max_rights) {
                        if take_right(fd, true) {
                            rights.push(fd);
                        } else {
                            out_flags |= MsgFlags::CTRUNC;
                        }
                    }
                    (orig, copy, front.sender_addr.clone(), front.creds)
                } else {
                    let mut msg = ep.recv_queue.pop_front().expect("checked non-empty");
                    let orig = msg.unread_len();
                    let copy = out.len().min(orig);
                    out[..copy].copy_from_slice(&msg.unread_slice()[..copy]);
                    ep.recv_bytes -= orig;

                    if !msg.rights.is_empty() {
                        removed_rights = true;
                    }
                    if msg.rights.len() > limit.max_rights {
                        out_flags |= MsgFlags::CTRUNC;
                    }
                    for (i, fd) in msg.rights.drain(..).enumerate() {
                        if i < limit.max_rights {
                            rights.push(fd);
                        } else if let Some(u) = fd.unix_endpoint {
                            dropped_unix.push(u);
                        } else {
                            deferred.push_release_fd(fd);
                        }
                    }
                    let sa = core::mem::take(&mut msg.sender_addr);
                    let creds = msg.creds;
                    ep.recycle_buf(msg.data);
                    if ep.sock_type.is_connection_oriented() {
                        wake_peer = ep.connected_peer();
                    }
                    (orig, copy, sa, creds)
                };

                if copy_len < orig_len {
                    out_flags |= MsgFlags::TRUNC;
                } else if ep.sock_type == UnixSockType::SeqPacket {
                    out_flags |= MsgFlags::EOR;
                }

                let creds = if ep.options.passcred {
                    Some(msg_creds.unwrap_or_else(PeerCredentials::nobody))
                } else {
                    None
                };
                let bytes = if flags.contains(MsgFlags::TRUNC) {
                    orig_len
                } else {
                    copy_len
                };

                RecvOutput {
                    bytes,
                    flags: out_flags,
                    src_addr,
                    rights,
                    creds,
                }
            } else {
                // SOCK_STREAM: coalesce chunks without crossing SCM_RIGHTS or credential boundaries.
                let mut out_flags = MsgFlags::empty();
                let mut total_copied = 0usize;
                let mut rights = Vec::new();
                let mut first_creds: Option<PeerCredentials> = None;
                let mut src_addr = UnixAddr::Unbound;
                let mut saw_first = false;
                let passcred = ep.options.passcred;

                if peek {
                    for msg in &ep.recv_queue {
                        if saw_first
                            && (!msg.rights.is_empty() || (passcred && msg.creds != first_creds))
                        {
                            break;
                        }
                        let mut had_rights = false;
                        if !saw_first {
                            saw_first = true;
                            first_creds = msg.creds;
                            src_addr = msg.sender_addr.clone();
                            if !msg.rights.is_empty() {
                                had_rights = true;
                                if msg.rights.len() > limit.max_rights {
                                    out_flags |= MsgFlags::CTRUNC;
                                }
                                for &fd in msg.rights.iter().take(limit.max_rights) {
                                    if take_right(fd, true) {
                                        rights.push(fd);
                                    } else {
                                        out_flags |= MsgFlags::CTRUNC;
                                    }
                                }
                            }
                        }
                        let avail = msg.unread_len();
                        let take = (out.len() - total_copied).min(avail);
                        out[total_copied..total_copied + take]
                            .copy_from_slice(&msg.unread_slice()[..take]);
                        total_copied += take;
                        if had_rights || avail == 0 || total_copied == out.len() {
                            break;
                        }
                    }
                } else {
                    while let Some(front) = ep.recv_queue.front_mut() {
                        if saw_first
                            && (!front.rights.is_empty()
                                || (passcred && front.creds != first_creds))
                        {
                            break;
                        }
                        let mut had_rights = false;
                        if !saw_first {
                            saw_first = true;
                            first_creds = front.creds;
                            src_addr = front.sender_addr.clone();
                            if !front.rights.is_empty() {
                                had_rights = true;
                                removed_rights = true;
                                if front.rights.len() > limit.max_rights {
                                    out_flags |= MsgFlags::CTRUNC;
                                }
                                for (i, fd) in front.rights.drain(..).enumerate() {
                                    if i < limit.max_rights {
                                        rights.push(fd);
                                    } else if let Some(u) = fd.unix_endpoint {
                                        dropped_unix.push(u);
                                    } else {
                                        deferred.push_release_fd(fd);
                                    }
                                }
                            }
                        }

                        let avail = front.unread_len();
                        let take = (out.len() - total_copied).min(avail);
                        out[total_copied..total_copied + take]
                            .copy_from_slice(&front.unread_slice()[..take]);
                        front.offset += take;
                        total_copied += take;
                        ep.recv_bytes -= take;

                        let exhausted = front.unread_len() == 0;
                        if exhausted {
                            let popped = ep.recv_queue.pop_front().expect("front existed");
                            ep.recycle_buf(popped.data);
                        }
                        if had_rights || total_copied == out.len() {
                            break;
                        }
                    }

                    if total_copied > 0 || !rights.is_empty() {
                        wake_peer = ep.connected_peer();
                    }
                }

                if src_addr.is_unbound() && (total_copied > 0 || !rights.is_empty()) {
                    lookup_peer_addr = ep.connected_peer();
                }

                let creds = if passcred {
                    Some(first_creds.unwrap_or_else(PeerCredentials::nobody))
                } else {
                    None
                };

                RecvOutput {
                    bytes: total_copied,
                    flags: out_flags,
                    src_addr,
                    rights,
                    creds,
                }
            }
        };

        if peek {
            peeked_unix.extend(output.rights.iter().filter_map(|fd| fd.unix_endpoint));
        } else if !output.rights.is_empty() {
            // Take the receiver's reference to each received right under `gc_lock.read()`,
            // with no `Slot` lock held. The message is gone, so a refused right is dropped
            // as a truncated one is.
            let mut taken = Vec::with_capacity(output.rights.len());
            for fd in output.rights.drain(..) {
                if take_right(fd, false) {
                    if let Some(u) = fd.unix_endpoint {
                        transferred_unix.push(u);
                    }
                    taken.push(fd);
                } else {
                    output.flags |= MsgFlags::CTRUNC;
                    match fd.unix_endpoint {
                        Some(u) => dropped_unix.push(u),
                        None => deferred.push_release_fd(fd),
                    }
                }
            }
            output.rights = taken;
        }
        if !peek && removed_rights {
            // An edge left a queue: any rescue stamp that depended on it is stale. The
            // references were taken above, still under the lock, so no collection can have
            // stamped with this generation while a received right was in neither state.
            self.bump_gc_graph_gen();
        }

        if let Some(peer_id) = lookup_peer_addr
            && let Ok(p_arc) = self.slot_arc(peer_id.index)
        {
            let p_guard = p_arc.lock().expect("peer slot lock poisoned");
            if let Ok(peer_ep) = p_guard.live_ref(peer_id)
                && !peer_ep.local_addr.is_unbound()
            {
                output.src_addr = peer_ep.local_addr.clone();
            }
        }

        // Apply refcount transfers outside `ep`'s slot lock (still under `gc_lock.read()`).
        for u in transferred_unix {
            if let Ok(r_arc) = self.slot_arc(u.index) {
                let mut g = r_arc.lock().expect("right slot lock poisoned");
                if g.generation == u.generation
                    && let Some(ep) = &mut g.endpoint
                {
                    ep.refs.inflight_refs = ep.refs.inflight_refs.saturating_sub(1);
                    ep.refs.fd_refs = ep.refs.fd_refs.saturating_add(1);
                }
            }
        }
        for u in peeked_unix {
            if let Ok(r_arc) = self.slot_arc(u.index) {
                let mut g = r_arc.lock().expect("right slot lock poisoned");
                if g.generation == u.generation
                    && let Some(ep) = &mut g.endpoint
                {
                    ep.refs.fd_refs = ep.refs.fd_refs.saturating_add(1);
                }
            }
        }
        for u in dropped_unix {
            if let Some(item) = self.dec_inflight_and_maybe_extract(u) {
                self.finish_teardown_cascade(item, deferred);
            }
        }

        if let Some(peer_id) = wake_peer {
            deferred.push_wake(peer_id.wait_token(), Readiness::OUT);
        }

        Ok(output)
    }

    /// Shut down read, write, or both directions on a Unix socket (`SHUT_RD` / `SHUT_WR` / `SHUT_RDWR`).
    pub fn shutdown(
        &self,
        id: EndpointId,
        how: ShutdownHow,
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let ep_arc = self.slot_arc(id.index)?;

        let peer_opt = {
            let guard = ep_arc.lock().expect("slot lock poisoned");
            let ep = guard.live_ref(id)?;
            if ep.sock_type.is_connection_oriented() {
                ep.connected_peer()
            } else {
                None
            }
        };

        if let Some(peer_id) = peer_opt
            && let Ok(peer_arc) = self.slot_arc(peer_id.index)
        {
            let mut pair = Self::lock_pair(id.index, &ep_arc, peer_id.index, &peer_arc);
            match pair.get_both() {
                (same_slot, None) => {
                    let ep = same_slot.live_mut(id)?;
                    apply_local_shutdown(ep, id, how, deferred);
                }
                (ep_slot, Some(peer_slot)) => {
                    let ep = ep_slot.live_mut(id)?;
                    apply_local_shutdown(ep, id, how, deferred);
                    let local_both_shut = ep.shut_rd && ep.shut_wr;
                    if peer_slot.generation == peer_id.generation
                        && let Some(peer_ep) = &mut peer_slot.endpoint
                        && peer_ep.connected_peer() == Some(id)
                    {
                        let peer_conn = peer_ep.sock_type.is_connection_oriented();
                        let mut wake = Readiness::EMPTY;
                        if how.shuts_write() {
                            peer_ep.peer_shut_wr = true;
                            wake |= Readiness::IN | Readiness::RDHUP;
                            if peer_ep.shut_wr || (peer_conn && local_both_shut) {
                                wake |= Readiness::HUP;
                            }
                        }
                        if how.shuts_read() {
                            wake |= Readiness::OUT;
                            if peer_conn && local_both_shut {
                                wake |= Readiness::HUP;
                            }
                        }
                        if !wake.is_empty() {
                            deferred.push_wake(peer_id.wait_token(), wake);
                        }
                    }
                }
            }
            return Ok(());
        }

        let mut guard = ep_arc.lock().expect("slot lock poisoned");
        let ep = guard.live_mut(id)?;
        apply_local_shutdown(ep, id, how, deferred);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn enqueue_into_target(
    target: &mut UnixEndpoint,
    sock_type: UnixSockType,
    sender_sndbuf: usize,
    sender_sndbuf_locked: bool,
    sender_passcred: bool,
    sender_addr: UnixAddr,
    data: &[u8],
    control: SendControl,
    caller_creds: PeerCredentials,
) -> Result<usize, Errno> {
    let attach_creds = if sender_passcred || target.options.passcred || control.creds.is_some() {
        Some(control.creds.unwrap_or(caller_creds))
    } else {
        None
    };

    if sock_type == UnixSockType::Stream {
        if data.is_empty() && control.rights.is_empty() && control.creds.is_none() {
            return Ok(0);
        }
        // Linux `unix_stream_sendmsg` enforces the sender's `SO_SNDBUF` when set;
        // if the sender left `SO_SNDBUF` at default, fall back to the receiver's `SO_RCVBUF`.
        let limit = if sender_sndbuf_locked {
            sender_sndbuf
        } else {
            target.recv_buf_limit()
        };
        let avail = limit.saturating_sub(target.recv_bytes);
        if (!data.is_empty() && avail == 0)
            || (data.is_empty() && target.recv_queue.len() >= UNIX_MAX_DGRAM_QLEN)
        {
            return Err(Errno::EAGAIN);
        }
        let to_write = data.len().min(avail);

        // Fast path: coalesce consecutive plain stream chunks to minimize allocations.
        if control.rights.is_empty()
            && to_write > 0
            && let Some(back) = target.recv_queue.back_mut()
            && back.rights.is_empty()
            && back.creds == attach_creds
            && back.data.len() + to_write <= STREAM_COALESCE_MAX
        {
            if back.sender_addr.is_unbound() && !sender_addr.is_unbound() {
                back.sender_addr = sender_addr;
            }
            back.data.extend_from_slice(&data[..to_write]);
            target.recv_bytes += to_write;
            return Ok(to_write);
        }

        let mut buf = target.take_reusable_buf(to_write);
        buf.extend_from_slice(&data[..to_write]);
        target.recv_queue.push_back(UnixMessage {
            data: buf,
            offset: 0,
            rights: control.rights,
            creds: attach_creds,
            sender_addr,
        });
        target.recv_bytes += to_write;
        Ok(to_write)
    } else {
        // SOCK_DGRAM or SOCK_SEQPACKET: atomic message-boundary delivery.
        // Linux checks datagram size against the sender's `SO_SNDBUF` and allows
        // queueing up to `max(target.rcvbuf, sender.sndbuf)` so increasing `SO_SNDBUF`
        // on the sender unblocks writes and permits large datagrams.
        if data.len() > sender_sndbuf {
            return Err(Errno::EMSGSIZE);
        }
        let limit = target.recv_buf_limit().max(sender_sndbuf);
        if matches!(sock_type, UnixSockType::Dgram | UnixSockType::SeqPacket)
            && target.recv_queue.len() >= UNIX_MAX_DGRAM_QLEN
        {
            return Err(Errno::EAGAIN);
        }
        if !target.recv_queue.is_empty() && target.recv_bytes.saturating_add(data.len()) > limit {
            return Err(Errno::EAGAIN);
        }
        let mut buf = target.take_reusable_buf(data.len());
        buf.extend_from_slice(data);
        target.recv_queue.push_back(UnixMessage {
            data: buf,
            offset: 0,
            rights: control.rights,
            creds: attach_creds,
            sender_addr,
        });
        target.recv_bytes += data.len();
        Ok(data.len())
    }
}
