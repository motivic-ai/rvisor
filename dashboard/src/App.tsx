import { useCallback, useEffect, useMemo, useState } from 'react';
import type {
  BillingLedgerResponse,
  BillingUsageSummary,
  CreateSandboxRequest,
  FunctionPool,
  NamedImage,
  NamedSnapshot,
  SandboxRecord,
  SecretMetadata,
  ServerTemplate,
  UsageQueryResponse,
} from '@rvisor/sdk';
import { createDashboardApi } from './api/client';
import type {
  ConsoleMode,
  DashboardApi,
  FleetSnapshot,
  NavView,
  VolumeRecord,
  WorkbenchTab,
} from './api/types';
import { CommandPalette, type CommandItem } from './components/CommandPalette';
import { CreateSandboxModal } from './components/CreateSandboxModal';
import { Sidebar } from './components/Sidebar';
import { TopBar } from './components/TopBar';
import { AppsView } from './features/apps/AppsView';
import { AssetsSecretsView } from './features/assets/AssetsSecretsView';
import { BillingView } from './features/billing/BillingView';
import { DataInspectorView } from './features/data/DataInspectorView';
import { FleetView } from './features/fleet/FleetView';
import { WorkbenchView } from './features/workbench/WorkbenchView';

const EMPTY_FLEET: FleetSnapshot = {
  workers: [],
  upgrade: {
    active: false,
    fromVersion: '',
    toVersion: '',
    completedWorkers: 0,
    totalWorkers: 0,
    etaSec: 0,
  },
};

export interface AppProps {
  initialMode?: ConsoleMode;
  apiOverride?: DashboardApi;
}

export function App({ initialMode = 'live', apiOverride }: AppProps) {
  const [mode, setMode] = useState<ConsoleMode>(apiOverride?.mode ?? initialMode);
  const [apiHealthy, setApiHealthy] = useState(mode === 'demo');
  const [activeView, setActiveView] = useState<NavView>('sandboxes');
  const [selectedSandboxId, setSelectedSandboxId] = useState<string | null>(null);
  const [workbenchTab, setWorkbenchTab] = useState<WorkbenchTab>('terminal');
  const [cmdkOpen, setCmdkOpen] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);

  const [sandboxes, setSandboxes] = useState<SandboxRecord[]>([]);
  const [functions, setFunctions] = useState<FunctionPool[]>([]);
  const [templates, setTemplates] = useState<ServerTemplate[]>([]);
  const [images, setImages] = useState<NamedImage[]>([]);
  const [snapshots, setSnapshots] = useState<NamedSnapshot[]>([]);
  const [volumes, setVolumes] = useState<VolumeRecord[]>([]);
  const [secrets, setSecrets] = useState<SecretMetadata[]>([]);
  const [fleet, setFleet] = useState<FleetSnapshot>(EMPTY_FLEET);
  const [billingUsage, setBillingUsage] = useState<BillingUsageSummary | null>(null);
  const [ledger, setLedger] = useState<BillingLedgerResponse | null>(null);
  const [usage, setUsage] = useState<UsageQueryResponse | null>(null);

  const api = useMemo<DashboardApi>(
    () => (apiOverride && apiOverride.mode === mode ? apiOverride : createDashboardApi(mode)),
    [apiOverride, mode],
  );

  const refreshAll = useCallback(async () => {
    try {
      const health = await api.healthz();
      setApiHealthy(health.status === 'ok');
    } catch {
      setApiHealthy(false);
      if (mode === 'live' && !apiOverride) {
        setMode('demo');
        return;
      }
    }

    const [
      sbRes,
      fnRes,
      tplRes,
      imgRes,
      snapRes,
      volRes,
      secRes,
      fleetRes,
      billRes,
      ledgerRes,
      usageRes,
    ] = await Promise.all([
      api.listSandboxes().catch(() => ({ items: [], summary: { total: 0, pending: 0, running: 0, stopped: 0, exited: 0 } })),
      api.listFunctions().catch(() => ({ items: [] })),
      api.listServerTemplates().catch(() => ({ items: [] })),
      api.listNamedImages().catch(() => ({ items: [] })),
      api.listNamedSnapshots().catch(() => ({ items: [] })),
      api.listVolumes().catch(() => []),
      api.listSecrets().catch(() => ({ items: [] })),
      api.listWorkers().catch(() => EMPTY_FLEET),
      api.getBillingUsage().catch(() => null),
      api.listBillingLedger().catch(() => null),
      api.getUsage().catch(() => null),
    ]);

    setSandboxes(sbRes.items);
    setSelectedSandboxId((prev) =>
      prev && sbRes.items.some((s) => s.id === prev) ? prev : sbRes.items[0]?.id ?? null,
    );
    setFunctions(fnRes.items);
    setTemplates(tplRes.items);
    setImages(imgRes.items);
    setSnapshots(snapRes.items);
    setVolumes(volRes);
    setSecrets(secRes.items);
    setFleet(fleetRes);
    setBillingUsage(billRes);
    setLedger(ledgerRes);
    setUsage(usageRes);
  }, [api, apiOverride, mode]);

  useEffect(() => {
    void refreshAll();
  }, [refreshAll]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setCmdkOpen((open) => !open);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  const handleCreateSandbox = async (req: CreateSandboxRequest) => {
    const created = await api.createSandbox(req);
    setActiveView('sandboxes');
    setSelectedSandboxId(created.id);
    setWorkbenchTab('terminal');
    await refreshAll();
  };

  const toggleMode = useCallback(() => {
    setMode((prev) => (prev === 'live' ? 'demo' : 'live'));
  }, []);

  const commandItems = useMemo<CommandItem[]>(() => {
    const list: CommandItem[] = [
      {
        id: 'action-create-sandbox',
        group: 'Action',
        label: 'Create Sandbox',
        subtitle: 'POST /v1/sandboxes',
        keywords: 'new launch run container',
        onSelect: () => setCreateOpen(true),
      },
      {
        id: 'action-toggle-mode',
        group: 'Action',
        label: mode === 'live' ? 'Switch to Preview Mode' : 'Switch to Live API Mode',
        subtitle: 'Toggle data source',
        onSelect: toggleMode,
      },
      {
        id: 'nav-sandboxes',
        group: 'View',
        label: 'Jump to Sandbox Workbench',
        onSelect: () => setActiveView('sandboxes'),
      },
      {
        id: 'nav-apps',
        group: 'View',
        label: 'Jump to Apps & Warm Pools',
        onSelect: () => setActiveView('apps'),
      },
      {
        id: 'nav-data',
        group: 'View',
        label: 'Jump to Data Inspector',
        onSelect: () => setActiveView('data'),
      },
      {
        id: 'nav-assets',
        group: 'View',
        label: 'Jump to Assets & Secrets',
        onSelect: () => setActiveView('assets'),
      },
      {
        id: 'nav-fleet',
        group: 'View',
        label: 'Jump to Fleet & Workers',
        onSelect: () => setActiveView('fleet'),
      },
      {
        id: 'nav-billing',
        group: 'View',
        label: 'Jump to Billing & Usage',
        onSelect: () => setActiveView('billing'),
      },
    ];

    for (const sb of sandboxes) {
      list.push({
        id: `sb-${sb.id}`,
        group: 'Sandbox',
        label: sb.name || sb.id,
        subtitle: `${sb.id} · ${sb.state} · ${sb.image}`,
        onSelect: () => {
          setActiveView('sandboxes');
          setSelectedSandboxId(sb.id);
        },
      });
    }

    for (const fn of functions) {
      list.push({
        id: `fn-${fn.name}`,
        group: 'App',
        label: fn.name,
        subtitle: `rev ${fn.revision} · ${fn.active_replicas}/${fn.max_replicas} replicas`,
        onSelect: () => setActiveView('apps'),
      });
    }

    for (const snap of snapshots) {
      list.push({
        id: `snap-${snap.snapshot_id}`,
        group: 'Snapshot',
        label: snap.name,
        subtitle: snap.snapshot_id,
        onSelect: () => setActiveView('assets'),
      });
    }

    for (const img of images) {
      list.push({
        id: `img-${img.name}`,
        group: 'Image',
        label: img.name,
        subtitle: img.image_id,
        onSelect: () => setActiveView('assets'),
      });
    }

    for (const vol of volumes) {
      list.push({
        id: `vol-${vol.id}`,
        group: 'Volume',
        label: vol.name,
        subtitle: `${vol.id} · ${vol.region}`,
        onSelect: () => setActiveView('assets'),
      });
    }

    for (const sec of secrets) {
      list.push({
        id: `sec-${sec.name}`,
        group: 'Secret',
        label: sec.name,
        subtitle: `v${sec.version} · write-only`,
        onSelect: () => setActiveView('assets'),
      });
    }

    for (const w of fleet.workers) {
      list.push({
        id: `wrk-${w.id}`,
        group: 'Worker',
        label: w.id,
        subtitle: `${w.region} · ${w.state} · ${w.cpuTag}`,
        onSelect: () => setActiveView('fleet'),
      });
      if (w.state === 'ready') {
        list.push({
          id: `drain-${w.id}`,
          group: 'Action',
          label: `Drain Worker ${w.id}`,
          subtitle: `${w.region} · cordon scheduling`,
          onSelect: () => {
            setActiveView('fleet');
            void api.drainWorker(w.id).then(() => refreshAll());
          },
        });
      }
    }

    return list;
  }, [api, fleet.workers, functions, images, mode, refreshAll, sandboxes, secrets, snapshots, toggleMode, volumes]);

  return (
    <div className="app-shell">
      <Sidebar
        activeView={activeView}
        onSelectView={setActiveView}
        mode={mode}
        apiHealthy={apiHealthy}
        counts={{
          sandboxes: sandboxes.length,
          apps: functions.length + templates.length,
          assets: images.length + snapshots.length + volumes.length + secrets.length,
          workers: fleet.workers.length,
        }}
      />

      <TopBar
        activeView={activeView}
        mode={mode}
        apiHealthy={apiHealthy}
        onToggleMode={toggleMode}
        onOpenCommandPalette={() => setCmdkOpen(true)}
        onOpenCreateSandbox={() => setCreateOpen(true)}
        onRefresh={() => void refreshAll()}
      />

      <main className={`main-content${activeView === 'sandboxes' ? ' flush' : ''}`}>
        {activeView === 'sandboxes' && (
          <WorkbenchView
            api={api}
            sandboxes={sandboxes}
            selectedId={selectedSandboxId}
            activeTab={workbenchTab}
            onSelectSandbox={setSelectedSandboxId}
            onSelectTab={setWorkbenchTab}
            onRefresh={() => void refreshAll()}
          />
        )}

        {activeView === 'apps' && (
          <AppsView
            api={api}
            functions={functions}
            templates={templates}
            onRefresh={() => void refreshAll()}
          />
        )}

        {activeView === 'data' && <DataInspectorView api={api} />}

        {activeView === 'assets' && (
          <AssetsSecretsView
            api={api}
            images={images}
            snapshots={snapshots}
            volumes={volumes}
            secrets={secrets}
            onRefresh={() => void refreshAll()}
          />
        )}

        {activeView === 'fleet' && (
          <FleetView api={api} fleet={fleet} onRefresh={() => void refreshAll()} />
        )}

        {activeView === 'billing' && (
          <BillingView billingUsage={billingUsage} ledger={ledger} usage={usage} />
        )}
      </main>

      <CommandPalette open={cmdkOpen} items={commandItems} onClose={() => setCmdkOpen(false)} />
      <CreateSandboxModal
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        onCreate={handleCreateSandbox}
      />
    </div>
  );
}
