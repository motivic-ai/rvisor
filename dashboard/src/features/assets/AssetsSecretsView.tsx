import { useState } from 'react';
import type { NamedImage, NamedSnapshot, SecretMetadata } from '@rvisor/sdk';
import type { DashboardApi, VolumeRecord } from '../../api/types';
import { formatRelativeAge } from '../../utils/format';

interface AssetsSecretsViewProps {
  api: DashboardApi;
  images: NamedImage[];
  snapshots: NamedSnapshot[];
  volumes: VolumeRecord[];
  secrets: SecretMetadata[];
  onRefresh: () => void;
}

export function AssetsSecretsView({
  api,
  images,
  snapshots,
  volumes,
  secrets,
  onRefresh,
}: AssetsSecretsViewProps) {
  const [modalOpen, setModalOpen] = useState(false);
  const [secretName, setSecretName] = useState('');
  const [secretValue, setSecretValue] = useState('');
  const [secretDesc, setSecretDesc] = useState('');
  const [secretMode, setSecretMode] = useState<'egress' | 'env'>('egress');
  const [hostInput, setHostInput] = useState('');
  const [allowedHosts, setAllowedHosts] = useState<string[]>(['api.openai.com']);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);

  const closeModal = () => {
    setSecretValue('');
    setSecretName('');
    setSecretDesc('');
    setHostInput('');
    setModalOpen(false);
  };

  const handleAddHost = () => {
    const trimmed = hostInput.trim();
    if (!trimmed || allowedHosts.includes(trimmed)) return;
    setAllowedHosts((prev) => [...prev, trimmed]);
    setHostInput('');
  };

  const handleSaveSecret = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!secretName.trim() || !secretValue) return;
    setBusy(true);
    setNotice(null);
    try {
      await api.putSecret(secretName.trim(), {
        value: secretValue,
        description: secretDesc.trim() || `${secretMode} secret`,
        allowed_hosts: secretMode === 'egress' ? allowedHosts : undefined,
      });
      // Immediately clear secret value from React state (strictly write-only).
      closeModal();
      setNotice('Secret stored (write-only metadata updated).');
      onRefresh();
    } catch (err) {
      setNotice(err instanceof Error ? err.message : 'Failed to save secret');
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteSecret = async (name: string) => {
    setBusy(true);
    try {
      await api.deleteSecret(name);
      setNotice(`Deleted secret ${name}`);
      onRefresh();
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex-col" style={{ gap: 16 }}>
      {notice && <div className="notice-bar">{notice}</div>}

      <section className="flex-col" style={{ gap: 10 }}>
        <div className="flex-between">
          <div>
            <h2 className="card-title">Write-Only Secrets</h2>
            <p className="card-subtitle">
              Values are write-only and never returned by the API or stored in browser state after submission.
            </p>
          </div>
          <button type="button" className="btn btn-primary" onClick={() => setModalOpen(true)}>
            + Put Secret
          </button>
        </div>

        <div className="data-table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>Name</th>
                <th>Version</th>
                <th>MITM Allowed Hosts</th>
                <th>Description</th>
                <th>Updated</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {secrets.length === 0 ? (
                <tr>
                  <td colSpan={6} className="text-muted">No secrets stored.</td>
                </tr>
              ) : (
                secrets.map((sec) => (
                  <tr key={sec.name}>
                    <td className="mono">{sec.name}</td>
                    <td className="mono text-secondary">v{sec.version}</td>
                    <td>
                      <div className="chip-list">
                        {(sec.allowed_hosts ?? []).length > 0 ? (
                          sec.allowed_hosts!.map((h) => (
                            <span key={h} className="chip">{h}</span>
                          ))
                        ) : (
                          <span className="text-muted">env-only</span>
                        )}
                      </div>
                    </td>
                    <td className="text-secondary">{sec.description ?? '—'}</td>
                    <td className="mono text-muted">{formatRelativeAge(sec.updated_unix_ms)}</td>
                    <td style={{ textAlign: 'right' }}>
                      <button
                        type="button"
                        className="btn btn-danger btn-sm"
                        disabled={busy}
                        onClick={() => void handleDeleteSecret(sec.name)}
                      >
                        Delete
                      </button>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </section>

      <div className="grid-2">
        <section className="flex-col" style={{ gap: 8 }}>
          <div className="flex-between">
            <h2 className="card-title">Named Images</h2>
            <span className="badge mono">{images.length}</span>
          </div>
          <div className="data-table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>Name</th>
                  <th>Image ID</th>
                  <th>Description</th>
                </tr>
              </thead>
              <tbody>
                {images.map((img) => (
                  <tr key={img.name}>
                    <td className="mono">{img.name}</td>
                    <td className="mono text-secondary">{img.image_id}</td>
                    <td className="text-secondary">{img.description ?? '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>

        <section className="flex-col" style={{ gap: 8 }}>
          <div className="flex-between">
            <h2 className="card-title">Named Snapshots</h2>
            <span className="badge mono">{snapshots.length}</span>
          </div>
          <div className="data-table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>Name</th>
                  <th>Snapshot ID</th>
                  <th>Source Job</th>
                </tr>
              </thead>
              <tbody>
                {snapshots.map((snap) => (
                  <tr key={snap.snapshot_id}>
                    <td className="mono">{snap.name}</td>
                    <td className="mono text-secondary">{snap.snapshot_id}</td>
                    <td className="mono text-muted">{snap.source_job_id ?? '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      </div>

      <section className="flex-col" style={{ gap: 8 }}>
        <div className="flex-between">
          <h2 className="card-title">Volumes</h2>
          <span className="badge mono">{volumes.length}</span>
        </div>
        <div className="data-table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>Volume</th>
                <th>Region</th>
                <th>Usage</th>
                <th>Mode</th>
                <th>Attached Job</th>
              </tr>
            </thead>
            <tbody>
              {volumes.length === 0 ? (
                <tr>
                  <td colSpan={5} className="text-muted">No persistent volumes attached.</td>
                </tr>
              ) : (
                volumes.map((vol) => (
                  <tr key={vol.id}>
                    <td className="mono">{vol.name} <span className="text-muted">({vol.id})</span></td>
                    <td className="mono">{vol.region}</td>
                    <td className="mono">{vol.usedGib} / {vol.sizeGib} GiB</td>
                    <td className="mono">{vol.mode}</td>
                    <td className="mono text-secondary">{vol.attachedJobId ?? 'detached'}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </section>

      {modalOpen && (
        <div
          className="modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-label="Put Write-Only Secret"
          onClick={closeModal}
          onKeyDown={(e) => {
            if (e.key === 'Escape') closeModal();
          }}
        >
          <div className="modal-standard" onClick={(e) => e.stopPropagation()}>
            <form onSubmit={handleSaveSecret} className="flex-col" style={{ padding: 18, gap: 12 }}>
              <div className="flex-between">
                <h3 className="card-title" style={{ fontSize: 15 }}>Put Write-Only Secret</h3>
                <button type="button" className="btn btn-ghost btn-sm" onClick={closeModal}>Close</button>
              </div>

              <div className="form-field">
                <label className="form-label" htmlFor="sec-name">Secret Name</label>
                <input
                  id="sec-name"
                  className="input mono"
                  value={secretName}
                  onChange={(e) => setSecretName(e.target.value)}
                  placeholder="ANTHROPIC_API_KEY"
                  required
                />
              </div>

              <div className="form-field">
                <label className="form-label" htmlFor="sec-value">Secret Value (write-only)</label>
                <input
                  id="sec-value"
                  type="password"
                  className="input mono"
                  value={secretValue}
                  onChange={(e) => setSecretValue(e.target.value)}
                  placeholder="sk-ant-…"
                  required
                />
              </div>

              <div className="grid-2">
                <div className="form-field">
                  <label className="form-label" htmlFor="sec-mode">Injection Mode</label>
                  <select
                    id="sec-mode"
                    className="select"
                    value={secretMode}
                    onChange={(e) => setSecretMode(e.target.value as 'egress' | 'env')}
                  >
                    <option value="egress">egress (MITM header substitution)</option>
                    <option value="env">env (environment variable)</option>
                  </select>
                </div>
                <div className="form-field">
                  <label className="form-label" htmlFor="sec-desc">Description</label>
                  <input
                    id="sec-desc"
                    className="input"
                    value={secretDesc}
                    onChange={(e) => setSecretDesc(e.target.value)}
                    placeholder="Optional note"
                  />
                </div>
              </div>

              {secretMode === 'egress' && (
                <div className="form-field">
                  <label className="form-label" htmlFor="sec-host">MITM Allowed Hosts</label>
                  <div className="flex-row">
                    <input
                      id="sec-host"
                      className="input mono"
                      style={{ flex: 1 }}
                      value={hostInput}
                      onChange={(e) => setHostInput(e.target.value)}
                      placeholder="api.anthropic.com"
                    />
                    <button type="button" className="btn btn-sm" onClick={handleAddHost}>Add Host</button>
                  </div>
                  <div className="chip-list">
                    {allowedHosts.map((host) => (
                      <span key={host} className="chip">
                        {host}
                        <button
                          type="button"
                          className="btn-ghost"
                          style={{ border: 'none', cursor: 'pointer', padding: 0, color: 'var(--ink-muted)' }}
                          onClick={() => setAllowedHosts((prev) => prev.filter((h) => h !== host))}
                          aria-label={`Remove ${host}`}
                        >
                          ×
                        </button>
                      </span>
                    ))}
                  </div>
                </div>
              )}

              <div className="flex-between" style={{ marginTop: 6 }}>
                <span className="text-muted" style={{ fontSize: 11 }}>PUT /v1/secrets/{'{name}'}</span>
                <div className="row-actions">
                  <button type="button" className="btn" onClick={closeModal}>Cancel</button>
                  <button type="submit" className="btn btn-primary" disabled={busy}>Save Secret</button>
                </div>
              </div>
            </form>
          </div>
        </div>
      )}
    </div>
  );
}
