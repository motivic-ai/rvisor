//! Serialized, change-aware atomic PEM hot-reloader and Unix `SIGHUP` + interval watcher.

use std::fmt;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

use crate::ca::{LeafSvid, TrustBundle, TrustBundleStore, now_unix_secs};
use crate::identity::{SvidId, SvidRoleKind};
use crate::tls::RotatingSvidStore;

use super::{
    LoadedSvidPem, PemSvidError, SvidPemPaths, digest_pem_files, read_pem_files,
    validate_paths_and_timestamp, validate_pem_buffers,
};

/// Outcome of a successful PEM SVID reload attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PemReloadOutcome {
    /// PEM files were loaded, validated, and swapped into both active stores.
    Swapped(SvidId),
    /// All three PEM files matched the last successful load; neither store was touched.
    Unchanged,
}

/// Trigger that initiated a background PEM SVID reload attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PemReloadTrigger {
    /// Process received `SIGHUP` (always attempts an unconditional reload).
    Sighup,
    /// Polling interval elapsed (reloads only when on-disk PEM files changed).
    Interval,
}

#[derive(Debug)]
struct ReloaderState {
    last_digest: Option<[u8; 32]>,
}

type ReloadValidator = Arc<dyn Fn(&LeafSvid, &TrustBundle) -> Result<(), String> + Send + Sync>;

#[cfg(test)]
type StoreUpdateHook = Arc<dyn Fn() + Send + Sync>;

/// Serialized, change-aware atomic hot-reloader for on-disk PEM X.509-SVID files and trust
/// bundles.
///
/// Re-reads and fully validates the certificate chain, private key, and trust bundle under a
/// single mutex BEFORE mutating either store. On any validation failure, both the active
/// [`TrustBundleStore`] and [`RotatingSvidStore`] and the remembered file digest remain untouched.
#[derive(Clone)]
pub struct PemSvidReloader {
    paths: SvidPemPaths,
    resolver: Arc<RotatingSvidStore>,
    trust_bundle: TrustBundleStore,
    expected_role: Option<SvidRoleKind>,
    validator: Option<ReloadValidator>,
    #[cfg(test)]
    after_trust_bundle_update: Option<StoreUpdateHook>,
    state: Arc<Mutex<ReloaderState>>,
    reloads_succeeded: Arc<AtomicU64>,
    reloads_failed: Arc<AtomicU64>,
}

impl fmt::Debug for PemSvidReloader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PemSvidReloader")
            .field("paths", &self.paths)
            .field("resolver", &self.resolver)
            .field("trust_bundle", &self.trust_bundle)
            .field("expected_role", &self.expected_role)
            .field("has_validator", &self.validator.is_some())
            .field("reloads_succeeded", &self.reloads_succeeded())
            .field("reloads_failed", &self.reloads_failed())
            .finish()
    }
}

impl PemSvidReloader {
    /// Creates a new reloader bound to `paths` and the stores returned by
    /// [`super::load_svid_from_pem_files`].
    pub fn from_loaded(paths: SvidPemPaths, loaded: &LoadedSvidPem) -> Self {
        Self {
            paths,
            resolver: Arc::clone(&loaded.resolver),
            trust_bundle: loaded.trust_bundle.clone(),
            expected_role: None,
            validator: None,
            #[cfg(test)]
            after_trust_bundle_update: None,
            state: Arc::new(Mutex::new(ReloaderState {
                last_digest: Some(loaded.source_digest),
            })),
            reloads_succeeded: Arc::new(AtomicU64::new(0)),
            reloads_failed: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Requires every reloaded leaf certificate to carry a canonical SPIFFE identity with
    /// [`SvidRoleKind`] equal to `role`.
    pub fn with_expected_role(mut self, role: SvidRoleKind) -> Self {
        self.expected_role = Some(role);
        self
    }

    /// Installs a caller-supplied validation check invoked with the freshly loaded and
    /// crate-validated [`LeafSvid`] and [`TrustBundle`] before either store is touched.
    ///
    /// Runs after [`Self::with_expected_role`]. Returning `Err(message)` rejects the reload with
    /// [`PemSvidError::ReloadFailed`], increments [`Self::reloads_failed`], and leaves both stores
    /// and the remembered file digest untouched.
    pub fn with_validator<F>(mut self, validator: F) -> Self
    where
        F: Fn(&LeafSvid, &TrustBundle) -> Result<(), String> + Send + Sync + 'static,
    {
        self.validator = Some(Arc::new(validator));
        self
    }

    #[cfg(test)]
    pub(super) fn with_after_trust_bundle_update_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.after_trust_bundle_update = Some(Arc::new(hook));
        self
    }

    /// Unconditionally reloads the PEM files from disk at the current wall-clock time.
    pub fn reload_now(&self) -> Result<SvidId, PemSvidError> {
        let now = u64::try_from(now_unix_secs()).unwrap_or(0);
        self.reload_now_at(now)
    }

    /// Unconditionally reloads the PEM files from disk, validating chain signatures and validity
    /// windows at `now_unix_secs`.
    ///
    /// Serialized across concurrent callers. On failure, increments [`Self::reloads_failed`] and
    /// leaves both [`TrustBundleStore`], [`RotatingSvidStore`], and the remembered file digest
    /// untouched. On success, updates [`TrustBundleStore`] first (so newly added roots are trusted
    /// before the new leaf is presented), then swaps [`RotatingSvidStore`], records the new file
    /// digest, increments [`Self::reloads_succeeded`], and returns the new [`SvidId`].
    pub fn reload_now_at(&self, now_unix_secs: u64) -> Result<SvidId, PemSvidError> {
        match self.reload_inner(now_unix_secs, false)? {
            PemReloadOutcome::Swapped(svid_id) => Ok(svid_id),
            PemReloadOutcome::Unchanged => unreachable!("unconditional reload always swaps"),
        }
    }

    /// Reloads the PEM files from disk at the current wall-clock time only if at least one of the
    /// three files differs from the last successful load.
    pub fn reload_if_changed(&self) -> Result<PemReloadOutcome, PemSvidError> {
        let now = u64::try_from(now_unix_secs()).unwrap_or(0);
        self.reload_if_changed_at(now)
    }

    /// Reloads the PEM files from disk, validating at `now_unix_secs`, only if at least one of the
    /// three files differs from the last successful load.
    ///
    /// Returns [`PemReloadOutcome::Unchanged`] without touching either store or the reload
    /// counters when all three files match the last successful load.
    pub fn reload_if_changed_at(
        &self,
        now_unix_secs: u64,
    ) -> Result<PemReloadOutcome, PemSvidError> {
        self.reload_inner(now_unix_secs, true)
    }

    fn reload_inner(
        &self,
        now_unix_secs: u64,
        only_if_changed: bool,
    ) -> Result<PemReloadOutcome, PemSvidError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let now_i64 = match validate_paths_and_timestamp(&self.paths, now_unix_secs) {
            Ok(ts) => ts,
            Err(err) => {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        let raw = match read_pem_files(&self.paths) {
            Ok(v) => v,
            Err(err) => {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        let digest = digest_pem_files(&raw);
        if only_if_changed && state.last_digest == Some(digest) {
            return Ok(PemReloadOutcome::Unchanged);
        }

        let (leaf, bundle) = match validate_pem_buffers(&self.paths, &raw, now_i64) {
            Ok(v) => v,
            Err(err) => {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        if let Some(expected_role) = self.expected_role {
            let role_check = leaf
                .svid_id
                .role()
                .map_err(|e| {
                    PemSvidError::ReloadFailed(format!(
                        "reloaded leaf {} does not match expected role {expected_role:?}: {e}",
                        leaf.svid_id
                    ))
                })
                .and_then(|role| {
                    if role.kind() == expected_role {
                        Ok(())
                    } else {
                        Err(PemSvidError::ReloadFailed(format!(
                            "reloaded leaf {} has role {:?}, expected {expected_role:?}",
                            leaf.svid_id,
                            role.kind()
                        )))
                    }
                });
            if let Err(err) = role_check {
                self.reloads_failed.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        }

        if let Some(ref validator) = self.validator
            && let Err(msg) = validator(&leaf, &bundle)
        {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(PemSvidError::ReloadFailed(msg));
        }

        // Update trust anchors first so peers presenting leaves under a newly added root are
        // accepted before we begin presenting our own new leaf.
        self.trust_bundle.update(bundle);
        #[cfg(test)]
        if let Some(ref hook) = self.after_trust_bundle_update {
            hook();
        }
        if let Err(err) = self.resolver.update(&leaf) {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(PemSvidError::ReloadFailed(format!(
                "failed to swap active leaf SVID: {err}"
            )));
        }

        state.last_digest = Some(digest);
        self.reloads_succeeded.fetch_add(1, Ordering::Relaxed);
        Ok(PemReloadOutcome::Swapped(leaf.svid_id))
    }

    /// Returns the shared hot-swappable leaf SVID resolver.
    pub fn resolver(&self) -> &Arc<RotatingSvidStore> {
        &self.resolver
    }

    /// Returns the shared hot-swappable SPIFFE trust-bundle store.
    pub fn trust_bundle(&self) -> &TrustBundleStore {
        &self.trust_bundle
    }

    /// Returns the configured on-disk PEM paths and trust domain.
    pub fn paths(&self) -> &SvidPemPaths {
        &self.paths
    }

    /// Returns the number of successful reloads performed by this reloader (and its clones).
    pub fn reloads_succeeded(&self) -> u64 {
        self.reloads_succeeded.load(Ordering::Relaxed)
    }

    /// Returns the number of failed reload attempts performed by this reloader (and its clones).
    pub fn reloads_failed(&self) -> u64 {
        self.reloads_failed.load(Ordering::Relaxed)
    }
}

/// RAII handle for a background PEM SVID hot-reloader thread.
///
/// Dropping this handle unregisters the `SIGHUP` handler, wakes the watcher thread immediately
/// (even when waiting on a long polling interval), and joins it with zero leaks.
#[cfg(unix)]
pub struct PemSvidReloadHandle {
    stop: Arc<AtomicBool>,
    sig_id: Option<signal_hook::SigId>,
    wake_tx: Option<std::os::unix::net::UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl fmt::Debug for PemSvidReloadHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PemSvidReloadHandle")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

#[cfg(unix)]
impl PemSvidReloadHandle {
    /// Explicitly stops the background reloader thread and waits for it to exit.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(sig_id) = self.sig_id.take() {
            signal_hook::low_level::unregister(sig_id);
        }
        if let Some(mut wake_tx) = self.wake_tx.take() {
            use std::io::Write;
            let _ = wake_tx.write(&[0u8]);
            drop(wake_tx);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for PemSvidReloadHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Registers a Unix `SIGHUP` handler and spawns a single background thread that drives `reloader`
/// on both `SIGHUP` (unconditional reload) and an optional periodic `interval` (change-aware
/// reload), invoking `on_event` after each attempt until the returned [`PemSvidReloadHandle`] is
/// dropped or stopped.
#[cfg(unix)]
pub fn spawn_pem_reloader<F>(
    reloader: PemSvidReloader,
    interval: Option<Duration>,
    mut on_event: F,
) -> Result<PemSvidReloadHandle, PemSvidError>
where
    F: FnMut(PemReloadTrigger, Result<&PemReloadOutcome, &PemSvidError>) + Send + 'static,
{
    if let Some(iv) = interval
        && iv.is_zero()
    {
        return Err(PemSvidError::InvalidConfig(
            "PEM reload interval must be greater than zero".into(),
        ));
    }

    let (mut wake_rx, wake_tx) = std::os::unix::net::UnixStream::pair().map_err(|e| {
        PemSvidError::SignalRegistration(format!("failed to create reloader wake pipe: {e}"))
    })?;
    wake_tx.set_nonblocking(true).map_err(|e| {
        PemSvidError::SignalRegistration(format!("failed to configure reloader wake pipe: {e}"))
    })?;
    let sig_tx = wake_tx.try_clone().map_err(|e| {
        PemSvidError::SignalRegistration(format!("failed to clone reloader wake pipe: {e}"))
    })?;
    let sig_id = signal_hook::low_level::pipe::register(signal_hook::consts::SIGHUP, sig_tx)
        .map_err(|e| PemSvidError::SignalRegistration(e.to_string()))?;

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);

    let thread = std::thread::Builder::new()
        .name("svid-pem-reloader".to_owned())
        .spawn(move || {
            use std::io::Read;

            const MAX_WAIT_SLICE: Duration = Duration::from_secs(3600);
            let mut buf = [0u8; 64];
            let mut next_tick = interval.and_then(|iv| Instant::now().checked_add(iv));
            let mut nonblocking = false;

            loop {
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }

                if let Some(deadline) = next_tick {
                    let now = Instant::now();
                    if now >= deadline {
                        if !nonblocking && wake_rx.set_nonblocking(true).is_ok() {
                            nonblocking = true;
                        }
                    } else {
                        if nonblocking && wake_rx.set_nonblocking(false).is_ok() {
                            nonblocking = false;
                        }
                        let wait = (deadline - now).clamp(Duration::from_micros(1), MAX_WAIT_SLICE);
                        let _ = wake_rx.set_read_timeout(Some(wait));
                    }
                }

                match wake_rx.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let res = reloader.reload_now().map(PemReloadOutcome::Swapped);
                        on_event(PemReloadTrigger::Sighup, res.as_ref());
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        if let (Some(iv), Some(deadline)) = (interval, next_tick)
                            && Instant::now() >= deadline
                        {
                            let res = reloader.reload_if_changed();
                            on_event(PemReloadTrigger::Interval, res.as_ref());
                            next_tick = Instant::now().checked_add(iv);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        continue;
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| {
            signal_hook::low_level::unregister(sig_id);
            PemSvidError::SignalRegistration(format!("failed to spawn PEM reloader thread: {e}"))
        })?;

    Ok(PemSvidReloadHandle {
        stop,
        sig_id: Some(sig_id),
        wake_tx: Some(wake_tx),
        thread: Some(thread),
    })
}

/// Registers a Unix `SIGHUP` handler and spawns a background thread that reloads PEM SVID files
/// via `reloader` on every `SIGHUP` until the returned [`PemSvidReloadHandle`] is dropped.
#[cfg(unix)]
pub fn spawn_sighup_reloader(
    reloader: PemSvidReloader,
) -> Result<PemSvidReloadHandle, PemSvidError> {
    spawn_sighup_reloader_with_hook(reloader, |_| {})
}

/// Like [`spawn_sighup_reloader`], invoking `on_event` after each `SIGHUP`-triggered reload
/// attempt so callers can log successes or failures.
#[cfg(unix)]
pub fn spawn_sighup_reloader_with_hook<F>(
    reloader: PemSvidReloader,
    mut on_event: F,
) -> Result<PemSvidReloadHandle, PemSvidError>
where
    F: FnMut(Result<&SvidId, &PemSvidError>) + Send + 'static,
{
    spawn_pem_reloader(reloader, None, move |_trigger, res| match res {
        Ok(PemReloadOutcome::Swapped(svid_id)) => on_event(Ok(svid_id)),
        Ok(PemReloadOutcome::Unchanged) => {}
        Err(err) => on_event(Err(err)),
    })
}
