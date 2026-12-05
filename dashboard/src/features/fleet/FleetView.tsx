import { useMemo, useState } from 'react';
import type { DashboardApi, FleetSnapshot, WorkerNode } from '../../api/types';

interface FleetViewProps {
  api: DashboardApi;
  fleet: FleetSnapshot;
  onRefresh: () => void;
}

export function FleetView({ api, fleet, onRefresh }: FleetViewProps) {
  const [busyId, setBusyId] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const grouped = useMemo(() => {
    const map = new Map<string, WorkerNode[]>();
    for (const w of fleet.workers) {
      const list = map.get(w.region) ?? [];
      list.push(w);
      map.set(w.region, list);
    }
    return Array.from(map.entries());
  }, [fleet.workers]);

  const handleDrainToggle = async (worker: WorkerNode) => {
    setBusyId(worker.id);
    setNotice(null);
    try {
      if (worker.state === 'draining' || worker.state === 'cordoned') {
        await api.uncordonWorker(worker.id);
        setNotice(`Uncordoned worker ${worker.id}`);
      } else {
        await api.drainWorker(worker.id);
        setNotice(`Draining worker ${worker.id}`);
      }
      onRefresh();
    } catch (err) {
      setNotice(err instanceof Error ? err.message : 'Worker mutation failed');
    } finally {
      setBusyId(null);
    }
  };

  const upgradePct =
    fleet.upgrade.totalWorkers > 0
      ? Math.round((fleet.upgrade.completedWorkers / fleet.upgrade.totalWorkers) * 100)
      : 0;

  return (
    <div className="flex-col" style={{ gap: 16 }}>
      {fleet.upgrade.active && (
        <div className="card">
          <div className="flex-between">
            <div className="flex-row">
              <span className="status-dot live" />
              <h2 className="card-title">Rolling Fleet Upgrade</h2>
              <span className="badge mono">
                {fleet.upgrade.fromVersion} → {fleet.upgrade.toVersion}
              </span>
            </div>
            <span className="mono text-secondary" style={{ fontSize: 12 }}>
              {fleet.upgrade.completedWorkers}/{fleet.upgrade.totalWorkers} workers ({upgradePct}%) · ETA {fleet.upgrade.etaSec}s
            </span>
          </div>
          <div className="bar-track" style={{ height: 8 }}>
            <div className="bar-fill-opal" style={{ width: `${upgradePct}%` }} />
          </div>
        </div>
      )}

      {notice && <div className="notice-bar">{notice}</div>}

      {grouped.length === 0 ? (
        <div className="empty-state">No workers reported by control plane.</div>
      ) : (
        grouped.map(([region, workers]) => (
          <section key={region} className="flex-col" style={{ gap: 10 }}>
            <div className="flex-between">
              <h2 className="card-title mono">{region}</h2>
              <span className="badge mono">{workers.length} workers</span>
            </div>

            <div className="grid-2">
              {workers.map((w) => {
                const cpuPct = Math.min(100, Math.round((w.vcpusUsed / Math.max(1, w.vcpusTotal)) * 100));
                const ramPct = Math.min(100, Math.round((w.ramUsedGib / Math.max(1, w.ramTotalGib)) * 100));
                const isDraining = w.state === 'draining' || w.state === 'cordoned';

                return (
                  <div key={w.id} className="card">
                    <div className="flex-between">
                      <div>
                        <h3 className="card-title mono">{w.id}</h3>
                        <span className="mono text-muted" style={{ fontSize: 11 }}>
                          {w.az} · {w.arch} · {w.version}
                        </span>
                      </div>
                      <div className="row-actions">
                        {w.reclaimable && <span className="badge badge-gpu">spot/reclaim</span>}
                        <span
                          className={`badge ${
                            w.state === 'ready'
                              ? 'badge-running'
                              : isDraining
                                ? 'badge-error'
                                : 'badge-stopped'
                          }`}
                        >
                          {w.state}
                        </span>
                      </div>
                    </div>

                    <div className="chip-list">
                      <span className="chip">cpu={w.cpuTag}</span>
                      {w.vividView && <span className="chip">{w.vividView}</span>}
                      <span className="chip">{w.runningJobs} jobs</span>
                    </div>

                    <div className="grid-2">
                      <div>
                        <div className="flex-between mono text-secondary" style={{ fontSize: 11, marginBottom: 4 }}>
                          <span>CPU</span>
                          <span>{w.vcpusUsed}/{w.vcpusTotal} vCPU</span>
                        </div>
                        <div className="bar-track">
                          <div className="bar-fill-cyan" style={{ width: `${cpuPct}%` }} />
                        </div>
                      </div>
                      <div>
                        <div className="flex-between mono text-secondary" style={{ fontSize: 11, marginBottom: 4 }}>
                          <span>RAM</span>
                          <span>{w.ramUsedGib}/{w.ramTotalGib} GiB</span>
                        </div>
                        <div className="bar-track">
                          <div className="bar-fill-violet" style={{ width: `${ramPct}%` }} />
                        </div>
                      </div>
                    </div>

                    {w.gpus.length > 0 && (
                      <div className="flex-col" style={{ gap: 6 }}>
                        <span className="text-secondary" style={{ fontSize: 11 }}>
                          GPU / MIG Occupancy
                        </span>
                        {w.gpus.map((gpu) => (
                          <div key={gpu.index} className="flex-col" style={{ gap: 4 }}>
                            <div className="flex-between mono text-muted" style={{ fontSize: 11 }}>
                              <span>GPU#{gpu.index} {gpu.model}{gpu.migEnabled ? ' (MIG)' : ''}</span>
                              <span>{gpu.vramUsedGib}/{gpu.vramTotalGib} GiB</span>
                            </div>
                            <div className="gpu-blocks" aria-label={`GPU ${gpu.index} slots`}>
                              {gpu.slots.map((slot) => (
                                <div
                                  key={slot.id}
                                  className={`gpu-slot${slot.state === 'used' ? ' used' : slot.state === 'mig' ? ' mig' : ''}`}
                                  title={`${slot.label}: ${slot.state}${slot.jobId ? ` (${slot.jobId})` : ''}`}
                                />
                              ))}
                            </div>
                          </div>
                        ))}
                      </div>
                    )}

                    <div className="flex-between" style={{ marginTop: 4 }}>
                      <span className="text-muted mono" style={{ fontSize: 11 }}>
                        {isDraining ? 'Scheduling cordoned' : 'Accepting placements'}
                      </span>
                      <button
                        type="button"
                        className={`btn btn-sm ${isDraining ? '' : 'btn-danger'}`}
                        disabled={busyId === w.id}
                        onClick={() => void handleDrainToggle(w)}
                      >
                        {isDraining ? 'Uncordon' : 'Drain'}
                      </button>
                    </div>
                  </div>
                );
              })}
            </div>
          </section>
        ))
      )}
    </div>
  );
}
