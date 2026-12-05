import { useCallback, useEffect, useState } from 'react';
import type { FsDirEntry } from '@rvisor/sdk';
import type { DashboardApi } from '../../api/types';
import { formatBytes } from '../../utils/format';

interface FilesystemTabProps {
  api: DashboardApi;
  jobId: string;
}

function joinPath(dir: string, name: string): string {
  return dir === '/' ? `/${name}` : `${dir}/${name}`;
}

export function FilesystemTab({ api, jobId }: FilesystemTabProps) {
  const [cwd, setCwd] = useState('/workspace');
  const [entries, setEntries] = useState<FsDirEntry[]>([]);
  const [selectedFile, setSelectedFile] = useState<string | null>(null);
  const [fileContent, setFileContent] = useState('');
  const [dirty, setDirty] = useState(false);
  const [newName, setNewName] = useState('');
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const loadDir = useCallback(
    async (targetPath: string) => {
      setError(null);
      try {
        const res = await api.fsLs(jobId, targetPath);
        setCwd(res.path);
        setEntries(res.entries);
      } catch (err) {
        if (targetPath !== '/') {
          try {
            const fallback = await api.fsLs(jobId, '/');
            setCwd(fallback.path);
            setEntries(fallback.entries);
            return;
          } catch {
            // fall through
          }
        }
        setError(err instanceof Error ? err.message : 'Failed to list directory');
      }
    },
    [api, jobId],
  );

  useEffect(() => {
    setSelectedFile(null);
    setFileContent('');
    setDirty(false);
    void loadDir('/workspace');
  }, [jobId, loadDir]);

  const handleOpenEntry = async (entry: FsDirEntry) => {
    const full = joinPath(cwd, entry.name);
    if (entry.kind === 'directory') {
      await loadDir(full);
    } else {
      setError(null);
      try {
        const text = await api.fsReadFile(jobId, full);
        setSelectedFile(full);
        setFileContent(text);
        setDirty(false);
      } catch (err) {
        setError(err instanceof Error ? err.message : 'Failed to read file');
      }
    }
  };

  const handleSaveFile = async () => {
    if (!selectedFile) return;
    setError(null);
    try {
      await api.fsWriteFile(jobId, selectedFile, fileContent);
      setDirty(false);
      setStatusMsg(`Saved ${selectedFile}`);
      await loadDir(cwd);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to save file');
    }
  };

  const handleMkdir = async () => {
    const trimmed = newName.trim();
    if (!trimmed) return;
    setError(null);
    try {
      const target = joinPath(cwd, trimmed);
      await api.fsMkdir(jobId, target);
      setNewName('');
      setStatusMsg(`Created directory ${target}`);
      await loadDir(cwd);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to create directory');
    }
  };

  const handleCreateFile = async () => {
    const trimmed = newName.trim();
    if (!trimmed) return;
    setError(null);
    try {
      const target = joinPath(cwd, trimmed);
      await api.fsWriteFile(jobId, target, '');
      setNewName('');
      setSelectedFile(target);
      setFileContent('');
      setDirty(false);
      setStatusMsg(`Created file ${target}`);
      await loadDir(cwd);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to create file');
    }
  };

  const handleDelete = async (entry: FsDirEntry) => {
    const target = joinPath(cwd, entry.name);
    setError(null);
    try {
      await api.fsRm(jobId, target, entry.kind === 'directory');
      if (selectedFile === target) {
        setSelectedFile(null);
        setFileContent('');
      }
      setStatusMsg(`Deleted ${target}`);
      await loadDir(cwd);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to delete');
    }
  };

  const crumbs = cwd === '/' ? ['/'] : ['/', ...cwd.split('/').filter(Boolean)];

  return (
    <div className="flex-col" style={{ gap: 12 }}>
      <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
        <div className="row-actions" aria-label="Filesystem breadcrumbs">
          {crumbs.map((seg, idx) => {
            const target = idx === 0 ? '/' : `/${crumbs.slice(1, idx + 1).join('/')}`;
            return (
              <button
                key={target}
                type="button"
                className="btn btn-sm mono"
                onClick={() => void loadDir(target)}
              >
                {seg}
              </button>
            );
          })}
        </div>
        <div className="row-actions">
          <input
            className="input mono"
            value={newName}
            onChange={(e) => setNewName(e.target.value)}
            placeholder="new-file.txt or dir"
            aria-label="New file or folder name"
          />
          <button type="button" className="btn btn-sm" onClick={handleCreateFile}>
            + File
          </button>
          <button type="button" className="btn btn-sm" onClick={handleMkdir}>
            + Dir
          </button>
        </div>
      </div>

      {error && <div className="notice-bar error">{error}</div>}
      {statusMsg && !error && <div className="notice-bar">{statusMsg}</div>}

      <div className="grid-2">
        <div className="data-table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>Name</th>
                <th>Kind</th>
                <th>Size</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {entries.length === 0 ? (
                <tr>
                  <td colSpan={4} className="text-muted">Empty directory</td>
                </tr>
              ) : (
                entries.map((entry) => (
                  <tr key={entry.name}>
                    <td>
                      <button
                        type="button"
                        className="btn btn-ghost btn-sm mono"
                        onClick={() => void handleOpenEntry(entry)}
                      >
                        {entry.kind === 'directory' ? `${entry.name}/` : entry.name}
                      </button>
                    </td>
                    <td className="mono text-secondary">{entry.kind}</td>
                    <td className="mono text-secondary">{formatBytes(entry.size)}</td>
                    <td style={{ textAlign: 'right' }}>
                      <button
                        type="button"
                        className="btn btn-danger btn-sm"
                        onClick={() => void handleDelete(entry)}
                        aria-label={`Delete ${entry.name}`}
                      >
                        Rm
                      </button>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>

        <div className="card">
          <div className="flex-between">
            <span className="mono" style={{ fontSize: 12 }}>
              {selectedFile ?? 'Select a file to inspect or edit'}
            </span>
            {selectedFile && (
              <button
                type="button"
                className="btn btn-primary btn-sm"
                onClick={handleSaveFile}
                disabled={!dirty}
              >
                Save File
              </button>
            )}
          </div>
          {selectedFile ? (
            <textarea
              className="textarea"
              style={{ minHeight: 240 }}
              value={fileContent}
              onChange={(e) => {
                setFileContent(e.target.value);
                setDirty(true);
              }}
              aria-label="File editor"
            />
          ) : (
            <div className="empty-state">
              Click any regular file on the left to read via <span className="mono">sb.fs.readBytes</span> and edit inline.
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
