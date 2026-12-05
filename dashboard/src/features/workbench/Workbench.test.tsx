import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { DemoDashboardApi } from '../../api/demoStore';
import type { WorkbenchTab } from '../../api/types';
import { WorkbenchView } from './WorkbenchView';

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let container: HTMLDivElement | null = null;
let root: Root | null = null;

afterEach(() => {
  if (root) {
    act(() => root!.unmount());
    root = null;
  }
  container?.remove();
  container = null;
});

function setInputValue(el: HTMLInputElement | HTMLTextAreaElement, value: string): void {
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
  setter?.call(el, value);
  el.dispatchEvent(new Event('input', { bubbles: true }));
}

async function flush(): Promise<void> {
  await act(async () => {
    await Promise.resolve();
    await new Promise((r) => setTimeout(r, 0));
  });
}

describe('Sandbox Workbench tabs', () => {
  it('runs Exec start/stdin/kill in TerminalTab, filters Logs safely, and shows Metrics peaks_sampled + empty states', async () => {
    const api = new DemoDashboardApi();
    const list = await api.listSandboxes();
    let activeTab: WorkbenchTab = 'terminal';
    let selectedId = list.items[0].id;

    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    const renderView = () => {
      act(() => {
        root!.render(
          <WorkbenchView
            api={api}
            sandboxes={list.items}
            selectedId={selectedId}
            activeTab={activeTab}
            onSelectSandbox={(id) => {
              selectedId = id;
              renderView();
            }}
            onSelectTab={(tab) => {
              activeTab = tab;
              renderView();
            }}
            onRefresh={vi.fn()}
          />,
        );
      });
    };

    renderView();
    await flush();

    // Terminal & Exec Runner
    expect(container.querySelector('[data-testid="pty-surface"]')).not.toBeNull();
    const runBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Run Exec')!;
    act(() => runBtn.click());
    await flush();

    expect(container.querySelector('[data-testid="exec-output"]')?.textContent).toContain('uname -a');
    const stdinEl = container.querySelector('input[aria-label="Exec stdin"]') as HTMLInputElement;
    act(() => setInputValue(stdinEl, 'hello-stdin'));
    const sendBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Send Stdin')!;
    act(() => sendBtn.click());
    await flush();
    expect(container.querySelector('[data-testid="exec-output"]')?.textContent).toContain('hello-stdin');

    const killBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent?.includes('Kill'))!;
    act(() => killBtn.click());
    await flush();
    expect(container.querySelector('[data-testid="exec-output"]')?.textContent).toContain('killed');

    // Switch to LogsTab and test invalid regex handling
    activeTab = 'logs';
    renderView();
    await flush();
    expect(container.textContent).toContain('vLLM engine ready');
    const regexInput = container.querySelector('input[aria-label="Log regex filter"]') as HTMLInputElement;
    act(() => setInputValue(regexInput, '[invalid('));
    expect(container.querySelector('[role="alert"]')?.textContent).toContain('Invalid regex');

    // Switch to MetricsTab -> peaks_sampled badge
    activeTab = 'metrics';
    renderView();
    await flush();
    expect(container.querySelector('[data-testid="peaks-sampled-badge"]')).not.toBeNull();

    // Select Vivid VM sandbox -> runtime_has_no_cgroup empty state
    selectedId = 'job-01j9k4-vivid-dev';
    renderView();
    await flush();
    expect(container.querySelector('[data-testid="metrics-empty-state"]')?.textContent).toContain('runtime_has_no_cgroup');
  });

  it('supports Filesystem CRUD, Desktop noVNC iframe, and Snapshot (gpu default false) / Clone / Rollback DAG', async () => {
    const api = new DemoDashboardApi();
    const list = await api.listSandboxes();
    let activeTab: WorkbenchTab = 'filesystem';
    let selectedId = list.items[0].id;

    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    const renderView = () => {
      act(() => {
        root!.render(
          <WorkbenchView
            api={api}
            sandboxes={list.items}
            selectedId={selectedId}
            activeTab={activeTab}
            onSelectSandbox={(id) => {
              selectedId = id;
              renderView();
            }}
            onSelectTab={(tab) => {
              activeTab = tab;
              renderView();
            }}
            onRefresh={vi.fn()}
          />,
        );
      });
    };

    renderView();
    await flush();

    // Open README.md and edit
    const readmeBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'README.md')!;
    act(() => readmeBtn.click());
    await flush();
    const editor = container.querySelector('textarea[aria-label="File editor"]') as HTMLTextAreaElement;
    expect(editor.value).toContain('rvisor sandbox workspace');
    act(() => setInputValue(editor, '# updated\n'));
    const saveBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Save File')!;
    act(() => saveBtn.click());
    await flush();
    expect(container.textContent).toContain('Saved /workspace/README.md');

    // Create a new directory
    const newInput = container.querySelector('input[aria-label="New file or folder name"]') as HTMLInputElement;
    act(() => setInputValue(newInput, 'artifacts'));
    const dirBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === '+ Dir')!;
    act(() => dirBtn.click());
    await flush();
    expect(container.textContent).toContain('artifacts/');

    // Desktop noVNC tab
    activeTab = 'desktop';
    renderView();
    await flush();
    const iframe = container.querySelector('iframe');
    expect(iframe).not.toBeNull();
    expect(iframe?.getAttribute('src')).toContain('/vnc.html?autoconnect=1&resize=scale');

    // Lineage & Snapshots tab (verify GPU checkbox defaults to false)
    activeTab = 'lineage';
    renderView();
    await flush();
    const gpuCheckbox = container.querySelector('input[aria-label="Include GPU checkpoint"]') as HTMLInputElement;
    expect(gpuCheckbox.checked).toBe(false);

    const snapBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Create Snapshot')!;
    act(() => snapBtn.click());
    await flush();
    expect(container.textContent).toContain('gpu=false');

    const rollbackBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Rollback')!;
    act(() => rollbackBtn.click());
    await flush();
    expect(container.textContent).toContain('Rolled back');
  });

  it('rejects non-http VNC URLs, sets referrerPolicy, resets exec state on sandbox switch, and clears dismissed secret value', async () => {
    const { DesktopTab } = await import('./DesktopTab');
    const { TerminalTab } = await import('./TerminalTab');
    const { AssetsSecretsView } = await import('../assets/AssetsSecretsView');

    const demoApi = new DemoDashboardApi();
    const unsafeApi = Object.assign(Object.create(Object.getPrototypeOf(demoApi)), demoApi, {
      listTunnels: vi.fn().mockResolvedValue({
        items: [{ id: 'tun-bad', port: 6080, url: 'javascript:alert(1)', auth: 'token' }],
      }),
    });

    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    // Blocker 1: DesktopTab must reject javascript: URLs and include referrerPolicy on safe URLs
    act(() => root!.render(<DesktopTab api={unsafeApi} jobId="job-unsafe" />));
    await flush();
    expect(container.querySelector('iframe')).toBeNull();
    expect(container.querySelector('a')).toBeNull();

    const safeApi = Object.assign(Object.create(Object.getPrototypeOf(demoApi)), demoApi, {
      listTunnels: vi.fn().mockResolvedValue({
        items: [{ id: 'tun-ok', port: 6080, url: 'https://vnc.example.test:6080', auth: 'token' }],
      }),
    });
    act(() => root!.render(<DesktopTab api={safeApi} jobId="job-safe" />));
    await flush();
    const safeIframe = container.querySelector('iframe');
    expect(safeIframe).not.toBeNull();
    expect(safeIframe?.getAttribute('referrerpolicy')).toBe('no-referrer');

    // Blocker 2: TerminalTab resets execSession when switching jobId
    act(() => root!.render(<TerminalTab api={demoApi} jobId="job-0000000000000001" />));
    await flush();
    const runBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Run Exec')!;
    act(() => runBtn.click());
    await flush();
    expect(container.querySelector('[data-testid="exec-output"]')).not.toBeNull();

    act(() => root!.render(<TerminalTab api={demoApi} jobId="job-0000000000000002" />));
    await flush();
    expect(container.querySelector('[data-testid="exec-output"]')).toBeNull();

    // Blocker 3: Dismissing Write-Only Secret modal clears secretValue from state
    act(() =>
      root!.render(
        <AssetsSecretsView
          api={demoApi}
          images={[]}
          snapshots={[]}
          volumes={[]}
          secrets={[]}
          onRefresh={vi.fn()}
        />,
      ),
    );
    await flush();
    const openBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent?.includes('+ Put Secret'))!;
    act(() => openBtn.click());
    await flush();
    const secretInput = container.querySelector('#sec-value') as HTMLInputElement;
    act(() => setInputValue(secretInput, 'super-secret-draft'));
    expect(secretInput.value).toBe('super-secret-draft');
    const cancelBtn = Array.from(container.querySelectorAll('button')).find((b) => b.textContent === 'Cancel')!;
    act(() => cancelBtn.click());
    await flush();
    act(() => openBtn.click());
    await flush();
    const reopenedInput = container.querySelector('#sec-value') as HTMLInputElement;
    expect(reopenedInput.value).toBe('');
  });
});
