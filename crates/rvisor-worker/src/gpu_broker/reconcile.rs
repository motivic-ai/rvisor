use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::JobId;

use super::GpuBrokerManager;
use super::types::{
    AdoptedGpuBroker, BrokerAdoptionReport, GpuBrokerError, OrphanCleanupOutcome,
    PersistedGpuBrokerRecord,
};

const BROKER_RECORD_HEADER: &str = "rvisor-gpu-broker-v1";
static TMP_RECORD_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Verify whether the broker described by `rec` is currently alive and reachable.
///
/// Requires a recorded nonzero PID and `rec.socket_path.exists()`. On Linux, also reads
/// `/proc/<pid>/stat` and returns `false` if the process is gone or in zombie
/// (`Z`) / dead (`X`/`x`) state.
pub fn is_broker_alive(rec: &PersistedGpuBrokerRecord) -> bool {
    let Some(pid) = rec.pid else {
        return false;
    };
    if pid == 0 || !rec.socket_path.exists() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(stat) = fs::read_to_string(&stat_path) else {
            return false;
        };
        // In `/proc/<pid>/stat`, field 2 `(comm)` can contain spaces or `)`,
        // so locate the last `')'` and inspect the immediately following state char.
        let Some(rparen) = stat.rfind(')') else {
            return false;
        };
        let Some(state) = stat[rparen + 1..].trim_start().chars().next() else {
            return false;
        };
        !matches!(state, 'Z' | 'X' | 'x')
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

impl GpuBrokerManager {
    /// Tear down the broker and device cgroup for `job_id` (`adopt -> kill -> reap -> remove`)
    /// and remove its socket and persisted record.
    ///
    /// Returns `Ok(true)` if a broker record or active child existed and was cleaned up,
    /// `Ok(false)` if no broker was tracked for `job_id`.
    pub fn cleanup_job(&self, job_id: JobId) -> Result<bool, GpuBrokerError> {
        let path = self.config.cgroup_parent.join(cgroup_name_for_job(job_id));
        let child = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
        let record = match self.load_record(job_id) {
            Ok(rec) => rec,
            Err(err) => {
                // Corrupt broker record (#2480 item 6): still revoke what the canonical
                // `gpuio-<shard>-<sequence>` cgroup name identifies, while keeping the
                // corrupt record file, the error, and the slot hold intact.
                if child.is_some() || path.try_exists().unwrap_or(false) {
                    let _ = self.revoke_cgroup_and_child(&path, child);
                    let _ = ignore_missing(fs::remove_file(self.socket_path(job_id)));
                }
                return Err(GpuBrokerError::StatePersistence(err));
            }
        };
        let group_present = path
            .try_exists()
            .map_err(GpuBrokerError::StatePersistence)?;
        if child.is_none() && record.is_none() && !group_present {
            return Ok(false);
        }
        self.teardown(
            job_id,
            record.as_ref().map_or(path, |r| r.cgroup_path.clone()),
            record
                .as_ref()
                .map_or_else(|| self.socket_path(job_id), |r| r.socket_path.clone()),
            child,
        )
        .map(|()| true)
    }

    /// Detach tracked [`Child`] handles for `handed_over_jobs` without killing
    /// the broker processes, removing their device cgroups, removing their
    /// sockets, or deleting their persisted records.
    ///
    /// Called by the outgoing (blue) worker after live-upgrade handover commits
    /// (`HandedOff`) so the running `gpuio` brokers stay alive inside their
    /// device cgroups while ownership passes to the standby (green) worker.
    ///
    /// Returns the number of tracked active children detached.
    pub fn release_handover_ownership(&self, handed_over_jobs: &HashSet<JobId>) -> usize {
        let mut guard = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut detached = 0usize;
        for job_id in handed_over_jobs {
            if let Some(child) = guard.remove(job_id) {
                // Dropping `std::process::Child` in Rust detaches the handle without
                // signalling or terminating the running broker process.
                drop(child);
                detached += 1;
            }
        }
        detached
    }

    /// Adopt live handed-over GPU brokers on the standby (green) worker and
    /// clean up any dead handed-over brokers or unreferenced orphans.
    ///
    /// Uses [`is_broker_alive`] for liveness verification.
    pub fn adopt_handover_brokers(
        &self,
        handed_over_jobs: &HashSet<JobId>,
    ) -> BrokerAdoptionReport {
        self.adopt_handover_brokers_with_probe(handed_over_jobs, is_broker_alive)
    }

    /// Variant of [`Self::adopt_handover_brokers`] accepting a custom liveness probe.
    pub fn adopt_handover_brokers_with_probe<F>(
        &self,
        handed_over_jobs: &HashSet<JobId>,
        is_alive: F,
    ) -> BrokerAdoptionReport
    where
        F: Fn(&PersistedGpuBrokerRecord) -> bool,
    {
        let records = match self.list_persisted_records() {
            Ok(records) => records,
            Err(err) => {
                eprintln!(
                    "rvisor-worker: failed to scan persisted gpuio brokers in {} during handover adoption: {err}",
                    self.config.state_dir.display()
                );
                return BrokerAdoptionReport::default();
            }
        };

        let mut report = BrokerAdoptionReport::default();
        for rec in records {
            if handed_over_jobs.contains(&rec.job_id) {
                if let Some(pid) = rec.pid
                    && is_alive(&rec)
                {
                    report.adopted.push(AdoptedGpuBroker {
                        job_id: rec.job_id,
                        pid,
                        cgroup_path: rec.cgroup_path,
                        socket_path: rec.socket_path,
                    });
                } else {
                    report.dead_cleaned.push(self.cleanup_persisted_record(rec));
                }
            } else {
                report
                    .orphans_cleaned
                    .push(self.cleanup_persisted_record(rec));
            }
        }
        report.adopted.sort_by_key(|a| a.job_id);
        report.dead_cleaned.sort_by_key(|o| o.job_id);
        report.orphans_cleaned.sort_by_key(|o| o.job_id);
        report
    }

    /// Revoke orphan access and return the reattached jobs with broker evidence.
    pub fn reconcile_orphaned_brokers(
        &self,
        reattached_jobs: &HashSet<JobId>,
    ) -> io::Result<HashSet<JobId>> {
        let mut recovered = HashSet::new();
        self.reconcile_into(reattached_jobs, &mut recovered)?;
        Ok(recovered)
    }

    pub(crate) fn reconcile_into(
        &self,
        reattached_jobs: &HashSet<JobId>,
        recovered: &mut HashSet<JobId>,
    ) -> io::Result<()> {
        let mut errors = Vec::new();
        let mut jobs = HashSet::new();
        collect_scan_errors(self.record_paths(), &mut errors, |path| {
            let name = path.file_name().and_then(|n| n.to_str());
            let job = name
                .and_then(|n| job_for_name(n.strip_suffix(".state")?, "broker-"))
                .ok_or_else(|| {
                    io::Error::other(format!("invalid broker record {}", path.display()))
                })?;
            jobs.insert(job);
            // A canonical filename is still GPU evidence when its record cannot be read.
            if reattached_jobs.contains(&job) {
                self.load_record(job)?;
            }
            Ok(())
        });
        collect_scan_errors(
            fs::read_dir(&self.config.cgroup_parent),
            &mut errors,
            |entry| {
                let name = entry.file_name();
                if name.as_encoded_bytes().starts_with(b"gpuio-") && entry.file_type()?.is_dir() {
                    let job = name
                        .to_str()
                        .and_then(|n| job_for_name(n, "gpuio-"))
                        .ok_or_else(|| {
                            io::Error::other(format!("invalid broker cgroup {name:?}"))
                        })?;
                    jobs.insert(job);
                }
                Ok(())
            },
        );
        for job in jobs {
            if reattached_jobs.contains(&job) {
                recovered.insert(job);
            } else if let Err(err) = self.cleanup_job(job) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }

    fn cleanup_persisted_record(&self, rec: PersistedGpuBrokerRecord) -> OrphanCleanupOutcome {
        let child = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rec.job_id);
        let error = self
            .teardown(
                rec.job_id,
                rec.cgroup_path.clone(),
                rec.socket_path.clone(),
                child,
            )
            .err()
            .map(|e| e.to_string());
        OrphanCleanupOutcome {
            job_id: rec.job_id,
            cgroup_path: rec.cgroup_path,
            socket_path: rec.socket_path,
            error,
        }
    }

    fn revoke_cgroup_and_child(&self, path: &Path, child: Option<Child>) -> io::Result<()> {
        let cg = self.cgroup_factory.adopt(path.to_owned());
        let kill = cg.kill();
        if let Some(mut child) = child {
            let _ = child.kill();
            child.wait()?;
        }
        if let Err(err) = kill
            && (err.kind() != io::ErrorKind::NotFound || path.try_exists()?)
        {
            // Drop can remove the cgroup. Keep its name visible to recovery on failure.
            cg.into_path();
            return Err(io::Error::new(
                err.kind(),
                format!("cgroup.kill {}: {err}", path.display()),
            ));
        }
        ignore_missing(cg.remove())
            .map_err(|e| io::Error::new(e.kind(), format!("cgroup.remove {}: {e}", path.display())))
    }

    pub(super) fn teardown(
        &self,
        job_id: JobId,
        path: PathBuf,
        socket: PathBuf,
        child: Option<Child>,
    ) -> Result<(), GpuBrokerError> {
        let cleanup = || -> io::Result<()> {
            self.revoke_cgroup_and_child(&path, child)?;
            let named = self.config.cgroup_parent.join(cgroup_name_for_job(job_id));
            if named != path && named.try_exists()? {
                self.revoke_cgroup_and_child(&named, None)?;
            }
            ignore_missing(fs::remove_file(socket))?;
            ignore_missing(self.remove_record_file(job_id))
        };
        cleanup().map_err(|e| GpuBrokerError::CleanupFailed {
            job_id,
            detail: e.to_string(),
        })
    }

    /// Read all currently persisted broker records under `state_dir`.
    pub fn list_persisted_records(&self) -> io::Result<Vec<PersistedGpuBrokerRecord>> {
        let mut records = Vec::new();
        for path in self.record_paths()? {
            let path = path?;
            let text = fs::read_to_string(&path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("read broker record {}: {e}", path.display()),
                )
            })?;
            records.push(self.decode_record(&path, &text)?);
        }
        records.sort_by_key(|r| r.job_id);
        Ok(records)
    }

    fn record_paths(&self) -> io::Result<impl Iterator<Item = io::Result<PathBuf>>> {
        let entries = match fs::read_dir(&self.config.state_dir) {
            Ok(entries) => Some(entries),
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&self.config.state_dir)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(err) => return Err(err),
        };
        Ok(entries.into_iter().flatten().filter_map(|entry| {
            entry
                .map(|entry| {
                    let name = entry.file_name();
                    let name = name.as_encoded_bytes();
                    (name.starts_with(b"broker-") && name.ends_with(b".state"))
                        .then(|| entry.path())
                })
                .transpose()
        }))
    }

    /// Load a single persisted broker record for `job_id`, if present.
    pub fn load_record(&self, job_id: JobId) -> io::Result<Option<PersistedGpuBrokerRecord>> {
        let path = self.record_path(job_id);
        match fs::read_to_string(&path) {
            Ok(text) => self.decode_record(&path, &text).map(Some),
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn decode_record(&self, path: &Path, text: &str) -> io::Result<PersistedGpuBrokerRecord> {
        parse_broker_record(text)
            .filter(|r| {
                self.record_path(r.job_id) == path
                    && !r.cgroup_path.as_os_str().is_empty()
                    && !r.socket_path.as_os_str().is_empty()
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid broker record {}", path.display()),
                )
            })
    }

    pub(super) fn socket_path(&self, job_id: JobId) -> PathBuf {
        self.config
            .state_dir
            .join(format!("gpuio-{}-{}.sock", job_id.shard, job_id.sequence))
    }

    pub(super) fn record_path(&self, job_id: JobId) -> PathBuf {
        self.config
            .state_dir
            .join(format!("broker-{}-{}.state", job_id.shard, job_id.sequence))
    }

    pub(super) fn remove_record_file(&self, job_id: JobId) -> io::Result<()> {
        fs::remove_file(self.record_path(job_id))
    }

    pub(super) fn persist_record(&self, record: &PersistedGpuBrokerRecord) -> io::Result<()> {
        fs::create_dir_all(&self.config.state_dir)?;
        let cgroup_str = record.cgroup_path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cgroup_path is not valid UTF-8",
            )
        })?;
        let socket_str = record.socket_path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket_path is not valid UTF-8",
            )
        })?;
        if cgroup_str.contains('\n') || socket_str.contains('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "persisted broker path must not contain newlines",
            ));
        }

        let pid = record
            .pid
            .map(|pid| format!("pid={pid}\n"))
            .unwrap_or_default();
        let payload = format!(
            "{BROKER_RECORD_HEADER}\njob_id={}\n{pid}cgroup_path={cgroup_str}\nsocket_path={socket_str}\n",
            record.job_id
        );

        let final_path = self.record_path(record.job_id);
        let seq = TMP_RECORD_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.config.state_dir.join(format!(
            ".broker-{}-{}.state.tmp.{}.{}",
            record.job_id.shard,
            record.job_id.sequence,
            std::process::id(),
            seq
        ));

        let mut file = File::create(&tmp_path)?;
        if let Err(err) = file
            .write_all(payload.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

impl crate::hooks::GpuBrokerCleaner for GpuBrokerManager {
    fn cleanup_job_broker(&self, job_id: JobId) -> Result<bool, String> {
        self.cleanup_job(job_id).map_err(|e| e.to_string())
    }
}

fn collect_scan_errors<T>(
    entries: io::Result<impl Iterator<Item = io::Result<T>>>,
    errors: &mut Vec<String>,
    mut visit: impl FnMut(T) -> io::Result<()>,
) {
    match entries {
        Ok(entries) => {
            for entry in entries {
                if let Err(err) = entry.and_then(&mut visit) {
                    errors.push(err.to_string());
                }
            }
        }
        Err(err) => errors.push(err.to_string()),
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub(super) fn cgroup_name_for_job(job_id: JobId) -> String {
    format!("gpuio-{}-{}", job_id.shard, job_id.sequence)
}

fn job_for_name(name: &str, prefix: &str) -> Option<JobId> {
    let (shard, sequence) = name.strip_prefix(prefix)?.split_once('-')?;
    let job = JobId::new(shard.parse().ok()?, sequence.parse().ok()?);
    (name == format!("{prefix}{}-{}", job.shard, job.sequence)).then_some(job)
}

fn parse_broker_record(text: &str) -> Option<PersistedGpuBrokerRecord> {
    let mut lines = text.lines();
    if lines.next()?.trim() != BROKER_RECORD_HEADER {
        return None;
    }
    let job_raw = lines.next()?.strip_prefix("job_id=")?;
    let job_id = job_raw.parse::<JobId>().ok()?;
    let mut line = lines.next()?;
    let pid = if let Some(raw) = line.strip_prefix("pid=") {
        line = lines.next()?;
        Some(raw.parse().ok()?)
    } else {
        None
    };
    let cgroup_path = PathBuf::from(line.strip_prefix("cgroup_path=")?);
    let socket_path = PathBuf::from(lines.next()?.strip_prefix("socket_path=")?);
    if lines.next().is_some() {
        return None;
    }
    Some(PersistedGpuBrokerRecord {
        job_id,
        cgroup_path,
        socket_path,
        pid,
    })
}
