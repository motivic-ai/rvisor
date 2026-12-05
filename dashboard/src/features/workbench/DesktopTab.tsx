import { useEffect, useState } from 'react';
import type { Tunnel } from '@rvisor/sdk';
import type { DashboardApi } from '../../api/types';

interface DesktopTabProps {
  api: DashboardApi;
  jobId: string;
}

function buildSafeVncUrl(tunnel: Tunnel | undefined): string | null {
  if (!tunnel) return null;
  let parsed: URL;
  try {
    parsed = new URL(tunnel.url);
  } catch {
    return null;
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    return null;
  }
  const base = parsed.toString().replace(/\/$/, '');
  const tokenQuery = tunnel.token ? `&token=${encodeURIComponent(tunnel.token)}` : '';
  return `${base}/vnc.html?autoconnect=1&resize=scale${tokenQuery}`;
}

export function DesktopTab({ api, jobId }: DesktopTabProps) {
  const [tunnels, setTunnels] = useState<Tunnel[]>([]);
  const [reconnectSeq, setReconnectSeq] = useState(0);
  const [resolution, setResolution] = useState('1280x800');
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    api
      .listTunnels(jobId)
      .then((res) => {
        if (!cancelled) {
          setTunnels(res.items);
          setLoading(false);
        }
      })
      .catch(() => {
        if (!cancelled) {
          setTunnels([]);
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [api, jobId]);

  const vncTunnel =
    tunnels.find((t) => t.port === 6080 || t.port === 5900 || t.port === 5901) ?? tunnels[0];

  const vncUrl = buildSafeVncUrl(vncTunnel);

  if (loading) {
    return <div className="empty-state">Probing VNC desktop tunnels…</div>;
  }

  return (
    <div className="flex-col" style={{ gap: 12 }}>
      <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
        <div className="row-actions">
          <span className="badge mono">noVNC</span>
          <span className="badge mono">{resolution}</span>
          {vncTunnel && <span className="badge badge-running mono">port :{vncTunnel.port}</span>}
        </div>
        <div className="row-actions">
          <select
            className="select mono"
            value={resolution}
            onChange={(e) => setResolution(e.target.value)}
            aria-label="Desktop resolution"
          >
            <option value="1280x800">1280×800</option>
            <option value="1440x900">1440×900</option>
            <option value="1920x1080">1920×1080</option>
          </select>
          <button
            type="button"
            className="btn btn-sm"
            onClick={() => setReconnectSeq((n) => n + 1)}
            disabled={!vncUrl}
          >
            Reconnect
          </button>
          {vncUrl && (
            <a
              className="btn btn-sm"
              href={vncUrl}
              target="_blank"
              rel="noopener noreferrer"
              style={{ textDecoration: 'none' }}
            >
              Open in New Tab
            </a>
          )}
        </div>
      </div>

      {vncUrl ? (
        <div className="card" style={{ padding: 0, overflow: 'hidden' }}>
          <div
            className="flex-between mono text-muted"
            style={{ padding: '6px 12px', fontSize: 11, borderBottom: '1px solid var(--border-subtle)' }}
          >
            <span>{vncUrl}</span>
            <span>session #{reconnectSeq + 1}</span>
          </div>
          <iframe
            key={`${jobId}-${reconnectSeq}`}
            title={`noVNC Desktop for ${jobId}`}
            src={vncUrl}
            referrerPolicy="no-referrer"
            sandbox="allow-scripts allow-same-origin allow-forms"
            style={{
              width: '100%',
              height: 360,
              border: 'none',
              background: '#040406',
              display: 'block',
            }}
          />
        </div>
      ) : (
        <div className="empty-state">
          No VNC tunnel (port 6080) is active on <span className="mono">{jobId}</span>. Expose a tunnel on port 6080 to launch the embedded noVNC desktop.
        </div>
      )}
    </div>
  );
}
