import { useCallback, useEffect, useState } from 'react';
import type {
  DataDictScanResponse,
  DataObjectSummary,
  DataQueuePeekResponse,
} from '@rvisor/sdk';
import type { DashboardApi } from '../../api/types';
import { formatDurationMs, isReservedNamespace } from '../../utils/format';

interface DataInspectorViewProps {
  api: DashboardApi;
}

export function DataInspectorView({ api }: DataInspectorViewProps) {
  const [namespace, setNamespace] = useState('default');
  const [objects, setObjects] = useState<DataObjectSummary[]>([]);
  const [selected, setSelected] = useState<DataObjectSummary | null>(null);
  const [dictPrefix, setDictPrefix] = useState('');
  const [dictData, setDictData] = useState<DataDictScanResponse | null>(null);
  const [queueData, setQueueData] = useState<DataQueuePeekResponse | null>(null);
  const [showBase64, setShowBase64] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const loadObjects = useCallback(
    async (ns: string) => {
      if (isReservedNamespace(ns)) {
        setError(`Namespace "${ns}" is reserved: rvisor.* namespaces are refused by the inspector.`);
        setObjects([]);
        setSelected(null);
        setDictData(null);
        setQueueData(null);
        return;
      }
      setError(null);
      try {
        const res = await api.listDataObjects(ns);
        setObjects(res.items);
        if (res.items.length > 0) {
          setSelected((prev) => res.items.find((o) => o.name === prev?.name) ?? res.items[0]);
        } else {
          setSelected(null);
          setDictData(null);
          setQueueData(null);
        }
      } catch (err) {
        setError(err instanceof Error ? err.message : 'Failed to list data objects');
      }
    },
    [api],
  );

  useEffect(() => {
    void loadObjects(namespace);
  }, [loadObjects, namespace]);

  useEffect(() => {
    if (!selected || isReservedNamespace(namespace)) return;
    let cancelled = false;
    setError(null);

    if (selected.kind === 'dict') {
      setQueueData(null);
      api
        .scanDataDict(namespace, selected.name, { prefix: dictPrefix || undefined, limit: 50 })
        .then((res) => {
          if (!cancelled) setDictData(res);
        })
        .catch((err) => {
          if (!cancelled) setError(err instanceof Error ? err.message : 'Failed to scan dict');
        });
    } else if (selected.kind === 'queue') {
      setDictData(null);
      api
        .peekDataQueue(namespace, selected.name, { limit: 50 })
        .then((res) => {
          if (!cancelled) setQueueData(res);
        })
        .catch((err) => {
          if (!cancelled) setError(err instanceof Error ? err.message : 'Failed to peek queue');
        });
    } else {
      setDictData(null);
      setQueueData(null);
    }

    return () => {
      cancelled = true;
    };
  }, [api, namespace, selected, dictPrefix]);

  return (
    <div className="flex-col" style={{ gap: 14 }}>
      <div className="card">
        <div className="flex-between" style={{ flexWrap: 'wrap', gap: 10 }}>
          <div className="flex-row" style={{ flex: 1, minWidth: 260 }}>
            <label className="form-label" htmlFor="data-ns-input">Namespace</label>
            <input
              id="data-ns-input"
              className="input mono"
              value={namespace}
              onChange={(e) => setNamespace(e.target.value)}
              placeholder="default"
              aria-label="Data namespace"
            />
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => void loadObjects(namespace)}
            >
              Load
            </button>
          </div>

          <label className="flex-row" style={{ fontSize: 12, color: 'var(--ink-secondary)', cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={showBase64}
              onChange={(e) => setShowBase64(e.target.checked)}
            />
            <span>Show base64 raw</span>
          </label>
        </div>

        {error && (
          <div className="notice-bar error" role="alert">
            {error}
          </div>
        )}
      </div>

      <div className="grid-2" style={{ gridTemplateColumns: '280px 1fr' }}>
        <div className="card" style={{ padding: 10 }}>
          <div className="flex-between" style={{ padding: '2px 4px 6px' }}>
            <span className="card-title">Objects</span>
            <span className="badge mono">{objects.length}</span>
          </div>
          {objects.length === 0 ? (
            <div className="empty-state">No inspectable objects in namespace.</div>
          ) : (
            <div className="flex-col" style={{ gap: 4 }}>
              {objects.map((obj) => (
                <button
                  key={obj.object_id}
                  type="button"
                  className={`sb-row${selected?.object_id === obj.object_id ? ' selected' : ''}`}
                  onClick={() => setSelected(obj)}
                >
                  <div className="sb-row-top">
                    <span className="mono">{obj.name}</span>
                    <span className="badge">{obj.kind}</span>
                  </div>
                  <div className="sb-row-meta">
                    <span>#{obj.object_id}</span>
                    <span>{obj.consistency}</span>
                    <span>{obj.count} items</span>
                  </div>
                </button>
              ))}
            </div>
          )}
        </div>

        <div className="flex-col" style={{ gap: 12 }}>
          {selected?.kind === 'dict' && dictData && (
            <div className="card">
              <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                <div className="row-actions">
                  <h3 className="card-title mono">dict: {dictData.namespace}/{dictData.name}</h3>
                  <span className="badge mono">v{dictData.dict_version}</span>
                  <span className="badge badge-running mono">live_len {dictData.live_len}</span>
                </div>
                <input
                  className="input mono"
                  value={dictPrefix}
                  onChange={(e) => setDictPrefix(e.target.value)}
                  placeholder="Prefix filter (e.g. user:42)"
                  aria-label="Dict prefix filter"
                />
              </div>

              <div className="data-table-wrap">
                <table className="data-table">
                  <thead>
                    <tr>
                      <th>Key</th>
                      <th>Ver</th>
                      <th>Bytes</th>
                      <th>Value Preview</th>
                    </tr>
                  </thead>
                  <tbody>
                    {dictData.items.map((item) => (
                      <tr key={item.key_b64}>
                        <td className="mono">{showBase64 ? item.key_b64 : item.key ?? item.key_b64}</td>
                        <td className="mono text-secondary">{item.version}</td>
                        <td className="mono text-secondary">{item.value_len}</td>
                        <td className="mono text-secondary">
                          {showBase64 ? item.preview_b64 : item.preview_utf8 ?? item.preview_b64}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          )}

          {selected?.kind === 'queue' && queueData && (
            <div className="card">
              <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                <h3 className="card-title mono">queue: {queueData.namespace}/{queueData.name}</h3>
                <div className="row-actions">
                  <span className="badge badge-running mono">queued {queueData.queued}</span>
                  <span className="badge badge-stopped mono">in_flight {queueData.in_flight}</span>
                </div>
              </div>

              <div className="data-table-wrap">
                <table className="data-table">
                  <thead>
                    <tr>
                      <th>Seq</th>
                      <th>State</th>
                      <th>Attempts</th>
                      <th>Age</th>
                      <th>Payload Preview</th>
                    </tr>
                  </thead>
                  <tbody>
                    {queueData.items.map((msg) => (
                      <tr key={msg.seq}>
                        <td className="mono">{msg.seq}</td>
                        <td>
                          <span className={`badge ${msg.state === 'in_flight' ? 'badge-stopped' : 'badge-running'}`}>
                            {msg.state}
                          </span>
                        </td>
                        <td className="mono">{msg.attempts}</td>
                        <td className="mono text-secondary">
                          {msg.age_ms !== undefined ? formatDurationMs(msg.age_ms) : '—'}
                        </td>
                        <td className="mono text-secondary">
                          {showBase64 ? msg.preview_b64 : msg.preview_utf8 ?? msg.preview_b64}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          )}

          {selected && selected.kind !== 'dict' && selected.kind !== 'queue' && (
            <div className="empty-state">
              Object <span className="mono">{selected.name}</span> ({selected.kind}) metadata loaded (#{selected.object_id}). Select a dict or queue to scan entries.
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
