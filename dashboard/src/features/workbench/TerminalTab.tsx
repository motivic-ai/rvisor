import { useEffect, useRef, useState } from 'react';
import { FitAddon } from '@xterm/addon-fit';
import { Terminal } from '@xterm/xterm';
import '@xterm/xterm/css/xterm.css';
import type { DashboardApi, ExecSessionInfo } from '../../api/types';

interface TerminalTabProps {
  api: DashboardApi;
  jobId: string;
}

export function TerminalTab({ api, jobId }: TerminalTabProps) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const [ptyStatus, setPtyStatus] = useState<'connecting' | 'connected' | 'demo' | 'fallback'>('connecting');
  const [xtermMounted, setXtermMounted] = useState(false);
  const [fallbackLines, setFallbackLines] = useState<string[]>([]);
  const [cmdInput, setCmdInput] = useState('uname -a');
  const [stdinInput, setStdinInput] = useState('');
  const [execSession, setExecSession] = useState<ExecSessionInfo | null>(null);
  const [execBusy, setExecBusy] = useState(false);
  const [execError, setExecError] = useState<string | null>(null);

  const wsUrl = api.getAttachWebSocketUrl(jobId);

  useEffect(() => {
    setExecSession(null);
    setExecError(null);
    setExecBusy(false);
    setStdinInput('');
  }, [jobId]);

  useEffect(() => {
    setFallbackLines([`[pty] attach target: ${wsUrl}`]);
    setXtermMounted(false);
    const el = containerRef.current;
    if (!el) return;

    let term: Terminal | null = null;
    let ws: WebSocket | null = null;

    const canMountXterm =
      typeof window !== 'undefined' &&
      typeof window.matchMedia === 'function' &&
      typeof HTMLCanvasElement !== 'undefined' &&
      !navigator.userAgent.toLowerCase().includes('jsdom');

    if (!canMountXterm) {
      setPtyStatus(api.mode === 'demo' ? 'demo' : 'fallback');
      return;
    }

    try {
      term = new Terminal({
        cursorBlink: true,
        fontSize: 12,
        fontFamily: "'JetBrains Mono', 'Geist Mono', ui-monospace, monospace",
        theme: {
          background: '#040406',
          foreground: '#FAFAFC',
          cursor: '#67E8F9',
          selectionBackground: 'rgba(103, 232, 249, 0.22)',
        },
      });
      const fit = new FitAddon();
      term.loadAddon(fit);
      term.open(el);
      fit.fit();
      setXtermMounted(true);

      if (api.mode === 'demo') {
        setPtyStatus('demo');
        term.writeln(`\x1b[36m[rvisor-pty]\x1b[0m Preview PTY attached to ${jobId}`);
        term.writeln('\x1b[90mType in the Exec Runner below or switch to Live API for live WebSocket PTY.\x1b[0m');
        term.write('\x1b[35mroot@sandbox\x1b[0m:\x1b[36m/workspace\x1b[0m# ');
        term.onData((data) => {
          term?.write(data === '\r' ? '\r\n\x1b[35mroot@sandbox\x1b[0m:\x1b[36m/workspace\x1b[0m# ' : data);
        });
      } else if (typeof WebSocket !== 'undefined') {
        setPtyStatus('connecting');
        ws = new WebSocket(wsUrl);
        ws.binaryType = 'arraybuffer';
        ws.onopen = () => {
          setPtyStatus('connected');
          term?.writeln(`\x1b[36m[rvisor-pty]\x1b[0m Connected to ${wsUrl}`);
        };
        ws.onmessage = (evt) => {
          if (typeof evt.data === 'string') {
            term?.write(evt.data);
          } else if (evt.data instanceof ArrayBuffer) {
            term?.write(new Uint8Array(evt.data));
          }
        };
        ws.onerror = () => {
          setPtyStatus('fallback');
          term?.writeln('\r\n\x1b[31m[rvisor-pty]\x1b[0m WebSocket attach error');
        };
        ws.onclose = () => {
          term?.writeln('\r\n\x1b[90m[rvisor-pty]\x1b[0m Session closed');
        };
        term.onData((data) => {
          if (ws && ws.readyState === WebSocket.OPEN) {
            ws.send(data);
          }
        });
      }
    } catch {
      setPtyStatus('fallback');
    }

    return () => {
      ws?.close();
      term?.dispose();
    };
  }, [api.mode, jobId, wsUrl]);

  const handleRunExec = async (e: React.FormEvent) => {
    e.preventDefault();
    const parts = cmdInput.trim().split(/\s+/).filter(Boolean);
    if (parts.length === 0) return;
    setExecBusy(true);
    setExecError(null);
    try {
      const started = await api.execStart(jobId, { command: parts, stream: true });
      const out = await api.execOutput(jobId, started.exec_id);
      setExecSession({
        execId: started.exec_id,
        command: parts,
        state: out.done ? 'exited' : started.state,
        pid: started.pid,
        stdout: out.stdout,
        stderr: out.stderr,
      });
    } catch (err) {
      setExecError(err instanceof Error ? err.message : 'Exec failed');
    } finally {
      setExecBusy(false);
    }
  };

  const handleSendStdin = async () => {
    if (!execSession || !stdinInput) return;
    setExecBusy(true);
    setExecError(null);
    try {
      await api.execStdin(jobId, execSession.execId, stdinInput, false);
      const out = await api.execOutput(jobId, execSession.execId);
      setExecSession((prev) =>
        prev
          ? { ...prev, stdout: out.stdout, stderr: out.stderr, state: out.done ? 'exited' : prev.state }
          : null,
      );
      setStdinInput('');
    } catch (err) {
      setExecError(err instanceof Error ? err.message : 'Failed to send stdin');
    } finally {
      setExecBusy(false);
    }
  };

  const handleKillExec = async () => {
    if (!execSession) return;
    setExecBusy(true);
    try {
      await api.execKill(jobId, execSession.execId, 15);
      const out = await api.execOutput(jobId, execSession.execId);
      setExecSession((prev) =>
        prev ? { ...prev, state: 'exited', stdout: out.stdout, stderr: out.stderr } : null,
      );
    } catch (err) {
      setExecError(err instanceof Error ? err.message : 'Failed to kill exec');
    } finally {
      setExecBusy(false);
    }
  };

  return (
    <div className="flex-col" style={{ gap: 14 }}>
      <div className="terminal-shell">
        <div className="flex-between" style={{ padding: '8px 12px', borderBottom: '1px solid var(--border-subtle)', background: 'var(--bg-panel)' }}>
          <div className="flex-row">
            <span className={`status-dot ${ptyStatus === 'connected' ? 'live' : ptyStatus === 'demo' ? 'stopped' : ''}`} />
            <span className="mono" style={{ fontSize: 11 }}>{wsUrl}</span>
          </div>
          <span className="badge">{ptyStatus === 'connected' ? 'PTY live' : ptyStatus === 'demo' ? 'PTY preview' : 'PTY fallback'}</span>
        </div>
        <div className="terminal-canvas" data-testid="pty-surface">
          <div ref={containerRef} style={{ display: xtermMounted ? 'block' : 'none', width: '100%', height: '100%' }} />
          {!xtermMounted && (ptyStatus === 'fallback' || ptyStatus === 'demo') && (
            <div className="mono text-secondary" style={{ fontSize: 12 }}>
              {fallbackLines.map((line, i) => (
                <div key={i}>{line}</div>
              ))}
              <div>root@{jobId}:/workspace# _</div>
            </div>
          )}
        </div>
      </div>

      <div className="card">
        <div className="card-header">
          <div>
            <h3 className="card-title">Exec Runner</h3>
            <p className="card-subtitle">Start a process handle, pipe stdin, inspect output, or send SIGTERM.</p>
          </div>
          {execSession && (
            <div className="row-actions">
              <span className="badge mono">{execSession.execId}</span>
              <span className={`badge ${execSession.state === 'running' ? 'badge-running' : ''}`}>
                {execSession.state}
              </span>
              {execSession.state === 'running' && (
                <button type="button" className="btn btn-danger btn-sm" onClick={handleKillExec} disabled={execBusy}>
                  Kill (SIGTERM)
                </button>
              )}
            </div>
          )}
        </div>

        <form onSubmit={handleRunExec} className="flex-row">
          <input
            className="input mono"
            style={{ flex: 1 }}
            value={cmdInput}
            onChange={(e) => setCmdInput(e.target.value)}
            placeholder="Command to run (e.g. python3 -c 'print(1)')"
            aria-label="Exec command"
          />
          <button type="submit" className="btn btn-primary" disabled={execBusy}>
            Run Exec
          </button>
        </form>

        {execError && <div className="notice-bar error">{execError}</div>}

        {execSession && (
          <div className="flex-col" style={{ gap: 8 }}>
            <div className="flex-row">
              <input
                className="input mono"
                style={{ flex: 1 }}
                value={stdinInput}
                onChange={(e) => setStdinInput(e.target.value)}
                placeholder="Write to process stdin…"
                aria-label="Exec stdin"
              />
              <button
                type="button"
                className="btn"
                onClick={handleSendStdin}
                disabled={execBusy || !stdinInput || execSession.state !== 'running'}
              >
                Send Stdin
              </button>
            </div>
            <pre
              className="mono"
              data-testid="exec-output"
              style={{
                margin: 0,
                padding: 10,
                borderRadius: 6,
                background: '#040406',
                border: '1px solid var(--border-subtle)',
                fontSize: 12,
                whiteSpace: 'pre-wrap',
                maxHeight: 200,
                overflow: 'auto',
              }}
            >
              {execSession.stdout}
              {execSession.stderr ? `\n${execSession.stderr}` : ''}
            </pre>
          </div>
        )}
      </div>
    </div>
  );
}
