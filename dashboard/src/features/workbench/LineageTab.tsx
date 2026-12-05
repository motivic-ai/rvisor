import { useCallback, useEffect, useState } from 'react';
import type { JobDiffResponse } from '@rvisor/sdk';
import type { DashboardApi, LineageNode } from '../../api/types';
import { formatBytes } from '../../utils/format';

interface LineageTabProps {
  api: DashboardApi;
  jobId: string;
  onRefreshSandboxes: () => void;
  onSelectSandbox: (jobId: string) => void;
}

const NODE_COLORS: Record<LineageNode['kind'], string> = {
  image: '#8E8E9E',
  sandbox: '#67E8F9',
  snapshot: '#C4B5FD',
  clone: '#F472B6',
};

export function LineageTab({ api, jobId, onRefreshSandboxes, onSelectSandbox }: LineageTabProps) {
  const [nodes, setNodes] = useState<LineageNode[]>([]);
  const [snapName, setSnapName] = useState('');
  const [includeGpu, setIncludeGpu] = useState(false);
  const [diffResult, setDiffResult] = useState<JobDiffResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const loadLineage = useCallback(async () => {
    try {
      const items = await api.getLineage(jobId);
      setNodes(items);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to load lineage');
    }
  }, [api, jobId]);

  useEffect(() => {
    setMessage(null);
    setError(null);
    setDiffResult(null);
    void loadLineage();
  }, [jobId, loadLineage]);

  const handleSnapshot = async () => {
    setBusy(true);
    setError(null);
    try {
      const snap = await api.snapshotJob(jobId, {
        mode: 'fork',
        name: snapName.trim() || undefined,
        gpu: includeGpu,
      });
      setSnapName('');
      const gpuDetail = snap.gpu_meta ? ` (${snap.gpu_meta.gpu_class})` : '';
      setMessage(`Created snapshot ${snap.id} (gpu=${snap.gpu ? 'true' : 'false'}${gpuDetail})`);
      await loadLineage();
      onRefreshSandboxes();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Snapshot failed');
    } finally {
      setBusy(false);
    }
  };

  const handleClone = async (snapshotId: string) => {
    setBusy(true);
    setError(null);
    try {
      const cloned = await api.cloneSnapshot(snapshotId, { name: `clone-${snapshotId.slice(-4)}` });
      setMessage(`Cloned ${snapshotId} -> ${cloned.id}`);
      await loadLineage();
      onRefreshSandboxes();
      onSelectSandbox(cloned.id);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Clone failed');
    } finally {
      setBusy(false);
    }
  };

  const handleRollback = async (snapshotId: string) => {
    setBusy(true);
    setError(null);
    try {
      const rb = await api.rollbackJob(jobId, snapshotId);
      setMessage(`Rolled back ${rb.job_id} to ${rb.snapshot_id} (epoch ${rb.sandbox_epoch}, gpu=${rb.restored_gpu})`);
      onRefreshSandboxes();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Rollback failed');
    } finally {
      setBusy(false);
    }
  };

  const handleExportImage = async () => {
    setBusy(true);
    setError(null);
    try {
      const img = await api.exportJobImage(jobId, {
        name: snapName.trim() || `export-${jobId.slice(-6)}`,
      });
      setMessage(`Exported image ${img.name} (${img.image_id})`);
      onRefreshSandboxes();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Export image failed');
    } finally {
      setBusy(false);
    }
  };

  const handleDiff = async () => {
    setBusy(true);
    setError(null);
    try {
      const diff = await api.diffJob(jobId);
      setDiffResult(diff);
      setMessage(
        `Diff: +${diff.added.length} ~${diff.modified.length} -${diff.deleted.length} (${formatBytes(diff.total_delta_bytes)})`,
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Diff failed');
    } finally {
      setBusy(false);
    }
  };

  // Layout DAG nodes in columns by kind
  const colOrder: LineageNode['kind'][] = ['image', 'sandbox', 'snapshot', 'clone'];
  const positioned = nodes.map((node) => {
    const col = colOrder.indexOf(node.kind);
    const siblings = nodes.filter((n) => n.kind === node.kind);
    const row = siblings.findIndex((n) => n.id === node.id);
    return {
      node,
      x: 24 + col * 175,
      y: 26 + row * 72,
    };
  });
  const byId = new Map(positioned.map((p) => [p.node.id, p]));
  const svgHeight = Math.max(160, ...positioned.map((p) => p.y + 66));

  const snapshotNodes = nodes.filter((n) => n.kind === 'snapshot');

  return (
    <div className="flex-col" style={{ gap: 12 }}>
      <div className="card">
        <div className="flex-between" style={{ flexWrap: 'wrap', gap: 10 }}>
          <div className="flex-row" style={{ flex: 1, minWidth: 240 }}>
            <input
              className="input mono"
              style={{ flex: 1 }}
              value={snapName}
              onChange={(e) => setSnapName(e.target.value)}
              placeholder="Snapshot label (optional)"
              aria-label="Snapshot label"
            />
            <label className="flex-row" style={{ fontSize: 12, color: 'var(--ink-secondary)', cursor: 'pointer' }}>
              <input
                type="checkbox"
                checked={includeGpu}
                onChange={(e) => setIncludeGpu(e.target.checked)}
                aria-label="Include GPU checkpoint"
              />
              <span>GPU checkpoint (opt-in)</span>
            </label>
          </div>
          <div className="row-actions">
            <button type="button" className="btn" onClick={() => void handleDiff()} disabled={busy}>
              Diff FS
            </button>
            <button type="button" className="btn" onClick={() => void handleExportImage()} disabled={busy}>
              Export Image
            </button>
            <button type="button" className="btn btn-primary" onClick={handleSnapshot} disabled={busy}>
              Create Snapshot
            </button>
          </div>
        </div>

        {error && <div className="notice-bar error">{error}</div>}
        {message && !error && <div className="notice-bar">{message}</div>}
        {diffResult && (
          <div className="mono text-secondary" style={{ fontSize: 11, padding: '6px 8px', background: '#040406', borderRadius: 4 }}>
            {diffResult.added.map((e) => <div key={`a-${e.path}`}>+ {e.path} ({formatBytes(e.delta_bytes)})</div>)}
            {diffResult.modified.map((e) => <div key={`m-${e.path}`}>~ {e.path} ({formatBytes(e.delta_bytes)})</div>)}
            {diffResult.deleted.map((e) => <div key={`d-${e.path}`}>- {e.path}</div>)}
          </div>
        )}

        <svg
          viewBox={`0 0 720 ${svgHeight}`}
          width="100%"
          height={svgHeight}
          role="img"
          aria-label="Snapshot and clone lineage DAG"
          style={{ background: '#040406', borderRadius: 6, border: '1px solid var(--border-subtle)' }}
        >
          {positioned.map(({ node, x, y }) => {
            if (!node.parentId) return null;
            const parent = byId.get(node.parentId);
            if (!parent) return null;
            return (
              <path
                key={`edge-${parent.node.id}-${node.id}`}
                d={`M ${parent.x + 144} ${parent.y + 22} C ${parent.x + 162} ${parent.y + 22}, ${x - 18} ${y + 22}, ${x} ${y + 22}`}
                fill="none"
                stroke="rgba(255,255,255,0.22)"
                strokeWidth="1.25"
              />
            );
          })}

          {positioned.map(({ node, x, y }) => {
            const accent = NODE_COLORS[node.kind];
            return (
              <g key={node.id} transform={`translate(${x}, ${y})`}>
                <rect
                  width="144"
                  height="44"
                  rx="6"
                  fill="#0B0B10"
                  stroke={accent}
                  strokeOpacity="0.6"
                  strokeWidth="1"
                />
                <text x="10" y="17" fill={accent} fontSize="10" fontFamily="monospace">
                  {node.kind.toUpperCase()}
                  {node.gpu ? ` · GPU${node.gpuMeta ? ` (${node.gpuMeta.gpu_class.slice(0, 8)})` : ''}` : ''}
                </text>
                <text x="10" y="33" fill="#FAFAFC" fontSize="11" fontFamily="monospace">
                  {node.label.slice(0, 18)}
                </text>
              </g>
            );
          })}
        </svg>
      </div>

      <div className="data-table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              <th>Snapshot ID</th>
              <th>Label</th>
              <th>GPU</th>
              <th>Size</th>
              <th>Actions</th>
            </tr>
          </thead>
          <tbody>
            {snapshotNodes.length === 0 ? (
              <tr>
                <td colSpan={5} className="text-muted">No snapshots captured for this sandbox yet.</td>
              </tr>
            ) : (
              snapshotNodes.map((snap) => (
                <tr key={snap.id}>
                  <td className="mono">{snap.id}</td>
                  <td>{snap.label}</td>
                  <td className="mono">
                    {snap.gpu ? (
                      snap.gpuMeta
                        ? `${snap.gpuMeta.gpu_class} (${snap.gpuMeta.runtime_version})`
                        : 'true'
                    ) : (
                      'false'
                    )}
                  </td>
                  <td className="mono text-secondary">{snap.sizeBytes ? formatBytes(snap.sizeBytes) : '—'}</td>
                  <td>
                    <div className="row-actions">
                      <button
                        type="button"
                        className="btn btn-sm"
                        onClick={() => void handleClone(snap.id)}
                        disabled={busy}
                      >
                        Clone
                      </button>
                      <button
                        type="button"
                        className="btn btn-sm"
                        onClick={() => void handleRollback(snap.id)}
                        disabled={busy}
                      >
                        Rollback
                      </button>
                    </div>
                  </td>
                </tr>
              ))
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
}
