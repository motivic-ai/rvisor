import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, describe, expect, it } from 'vitest';
import { App } from './App';
import { DemoDashboardApi } from './api/demoStore';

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

function setInputValue(el: HTMLInputElement, value: string): void {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
  setter?.call(el, value);
  el.dispatchEvent(new Event('input', { bubbles: true }));
}

async function flush(): Promise<void> {
  await act(async () => {
    await Promise.resolve();
    await new Promise((r) => setTimeout(r, 0));
  });
}

function clickButton(rootEl: HTMLElement, textMatch: string): void {
  const btn = Array.from(rootEl.querySelectorAll('button')).find((b) =>
    b.textContent?.includes(textMatch),
  );
  if (!btn) {
    throw new Error(`Button containing "${textMatch}" not found`);
  }
  act(() => btn.click());
}

describe('App end-to-end console navigation & workflows', () => {
  it('navigates all 6 views, enforces write-only secrets, refuses rvisor.* namespaces, and drains workers', async () => {
    const api = new DemoDashboardApi();
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    act(() => {
      root!.render(<App initialMode="demo" apiOverride={api} />);
    });
    await flush();

    // 1. Sandboxes view loaded
    expect(container.textContent).toContain('vllm-qwen-72b');

    // Open Cmd+K via keyboard shortcut
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', metaKey: true, bubbles: true }));
    });
    expect(container.querySelector('[aria-label="Command palette"]')).not.toBeNull();
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', metaKey: true, bubbles: true }));
    });

    // 2. Apps & Pools view + inline scale
    clickButton(container, 'Apps & Pools');
    await flush();
    expect(container.textContent).toContain('embed-batch-v2');
    expect(container.textContent).toContain('variant_routing split');
    const scaleUp = container.querySelector('button[aria-label="Scale up embed-batch-v2"]') as HTMLButtonElement;
    act(() => scaleUp.click());
    await flush();
    expect(container.textContent).toContain('min_replicas=4');

    // 3. Data Inspector (#1580) + reserved rvisor.* refusal
    clickButton(container, 'Data Inspector');
    await flush();
    expect(container.textContent).toContain('session-cache');
    expect(container.textContent).toContain('live_len 3');

    const nsInput = container.querySelector('input[aria-label="Data namespace"]') as HTMLInputElement;
    act(() => setInputValue(nsInput, 'rvisor.sys'));
    await flush();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain('reserved');

    // 4. Assets & Write-Only Secrets (secret value must NEVER appear in DOM after save)
    clickButton(container, 'Assets & Secrets');
    await flush();
    expect(container.textContent).toContain('OPENAI_API_KEY');
    clickButton(container, '+ Put Secret');
    const secretVal = 'sk-ultra-secret-never-echo-9999';
    act(() => setInputValue(container!.querySelector('#sec-name') as HTMLInputElement, 'STRIPE_KEY'));
    act(() => setInputValue(container!.querySelector('#sec-value') as HTMLInputElement, secretVal));
    clickButton(container, 'Save Secret');
    await flush();

    expect(container.textContent).toContain('STRIPE_KEY');
    expect(container.textContent).not.toContain(secretVal);

    // 5. Fleet & Workers (Drain -> Uncordon)
    clickButton(container, 'Fleet & Workers');
    await flush();
    expect(container.textContent).toContain('wrk-use1-h100-01');
    expect(container.textContent).toContain('Rolling Fleet Upgrade');
    clickButton(container, 'Drain');
    await flush();
    expect(container.textContent).toContain('Draining worker');
    clickButton(container, 'Uncordon');
    await flush();
    expect(container.textContent).toContain('Uncordoned worker');

    // 6. Billing & Usage
    clickButton(container, 'Billing & Usage');
    await flush();
    expect(container.textContent).toContain('DictDebit Credit Balance');
    expect(container.textContent).toContain('deb-9041');
  });
});
