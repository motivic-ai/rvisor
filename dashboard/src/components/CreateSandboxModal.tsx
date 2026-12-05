import { useState } from 'react';
import type { CreateSandboxRequest, JobRuntime, JobTier } from '@rvisor/sdk';

interface CreateSandboxModalProps {
  open: boolean;
  onClose: () => void;
  onCreate: (req: CreateSandboxRequest) => Promise<void>;
}

export function CreateSandboxModal({ open, onClose, onCreate }: CreateSandboxModalProps) {
  const [name, setName] = useState('');
  const [image, setImage] = useState('ghcr.io/rvisor/python-dev:3.12');
  const [vcpus, setVcpus] = useState(2);
  const [ramMib, setRamMib] = useState(2048);
  const [tier, setTier] = useState<JobTier>('on-demand');
  const [runtime, setRuntime] = useState<JobRuntime>('warden');
  const [region, setRegion] = useState('us-east-1');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  if (!open) return null;

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!image.trim()) {
      setError('Image is required.');
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      await onCreate({
        name: name.trim() || undefined,
        image: image.trim(),
        vcpus,
        ram_mib: ramMib,
        tier,
        runtime,
        regions: region.trim() ? [region.trim()] : undefined,
      });
      setName('');
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to create sandbox');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-label="Create Sandbox" onClick={onClose}>
      <div className="modal-standard" onClick={(e) => e.stopPropagation()}>
        <form onSubmit={handleSubmit} className="flex-col" style={{ padding: 18, gap: 14 }}>
          <div className="flex-between">
            <h2 className="card-title" style={{ fontSize: 15 }}>Create Sandbox</h2>
            <button type="button" className="btn btn-ghost btn-sm" onClick={onClose}>Close</button>
          </div>

          {error && <div className="notice-bar error">{error}</div>}

          <div className="form-field">
            <label className="form-label" htmlFor="sb-create-name">Name (optional)</label>
            <input
              id="sb-create-name"
              className="input"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="e.g. eval-runner-01"
            />
          </div>

          <div className="form-field">
            <label className="form-label" htmlFor="sb-create-image">Container / Rootfs Image</label>
            <input
              id="sb-create-image"
              className="input mono"
              value={image}
              onChange={(e) => setImage(e.target.value)}
              required
            />
          </div>

          <div className="grid-2">
            <div className="form-field">
              <label className="form-label" htmlFor="sb-create-vcpus">vCPUs</label>
              <input
                id="sb-create-vcpus"
                type="number"
                min={1}
                max={128}
                className="input mono"
                value={vcpus}
                onChange={(e) => setVcpus(Number(e.target.value) || 1)}
              />
            </div>
            <div className="form-field">
              <label className="form-label" htmlFor="sb-create-ram">RAM (MiB)</label>
              <input
                id="sb-create-ram"
                type="number"
                min={256}
                step={256}
                className="input mono"
                value={ramMib}
                onChange={(e) => setRamMib(Number(e.target.value) || 512)}
              />
            </div>
          </div>

          <div className="grid-3">
            <div className="form-field">
              <label className="form-label" htmlFor="sb-create-tier">Tier</label>
              <select
                id="sb-create-tier"
                className="select"
                value={tier}
                onChange={(e) => setTier(e.target.value as JobTier)}
              >
                <option value="on-demand">on-demand</option>
                <option value="spot">spot</option>
                <option value="batch">batch</option>
              </select>
            </div>
            <div className="form-field">
              <label className="form-label" htmlFor="sb-create-runtime">Runtime</label>
              <select
                id="sb-create-runtime"
                className="select"
                value={runtime}
                onChange={(e) => setRuntime(e.target.value as JobRuntime)}
              >
                <option value="warden">warden</option>
                <option value="vivid">vivid</option>
                <option value="bare">bare</option>
              </select>
            </div>
            <div className="form-field">
              <label className="form-label" htmlFor="sb-create-region">Region</label>
              <input
                id="sb-create-region"
                className="input mono"
                value={region}
                onChange={(e) => setRegion(e.target.value)}
              />
            </div>
          </div>

          <div className="flex-between" style={{ marginTop: 4 }}>
            <span className="text-muted" style={{ fontSize: 11 }}>
              Dispatches POST /v1/sandboxes via @rvisor/sdk
            </span>
            <div className="row-actions">
              <button type="button" className="btn" onClick={onClose}>Cancel</button>
              <button type="submit" className="btn btn-primary" disabled={submitting}>
                {submitting ? 'Creating…' : 'Create Sandbox'}
              </button>
            </div>
          </div>
        </form>
      </div>
    </div>
  );
}
