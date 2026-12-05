import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { CommandPalette, type CommandItem } from './CommandPalette';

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

function setNativeInputValue(input: HTMLInputElement, value: string): void {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
  setter?.call(input, value);
  input.dispatchEvent(new Event('input', { bubbles: true }));
}

describe('CommandPalette', () => {
  it('filters items fuzzily, navigates with ArrowDown/ArrowUp, and dispatches on Enter', () => {
    const onCreate = vi.fn();
    const onFleet = vi.fn();
    const onClose = vi.fn();

    const items: CommandItem[] = [
      { id: '1', group: 'Action', label: 'Create Sandbox', onSelect: onCreate },
      { id: '2', group: 'View', label: 'Jump to Fleet & Workers', onSelect: onFleet },
      { id: '3', group: 'Sandbox', label: 'vllm-qwen-72b', subtitle: 'job-01j9k1', onSelect: vi.fn() },
    ];

    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    act(() => {
      root!.render(<CommandPalette open items={items} onClose={onClose} />);
    });

    const input = container.querySelector('input[aria-label="Command search"]') as HTMLInputElement;
    expect(input).not.toBeNull();

    act(() => {
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    });
    act(() => {
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    });

    expect(onFleet).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);

    // Fuzzy search for "cr sb" -> Create Sandbox
    onClose.mockClear();
    act(() => {
      setNativeInputValue(input, 'cr sb');
    });
    const options = container.querySelectorAll('[role="option"]');
    expect(options.length).toBe(1);
    expect(options[0].textContent).toContain('Create Sandbox');

    act(() => {
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    });
    expect(onCreate).toHaveBeenCalledTimes(1);
  });

  it('closes on Escape key', () => {
    const onClose = vi.fn();
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);

    act(() => {
      root!.render(
        <CommandPalette
          open
          items={[{ id: '1', group: 'Action', label: 'Create Sandbox', onSelect: vi.fn() }]}
          onClose={onClose}
        />,
      );
    });

    const input = container.querySelector('input[aria-label="Command search"]') as HTMLInputElement;
    act(() => {
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
