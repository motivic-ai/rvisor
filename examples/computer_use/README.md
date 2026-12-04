# `computer_use` — Vivid `DesktopSandbox` & Vision Agent Loop

Zero-dependency computer-use agent example driving **`rvisor.DesktopSandbox`** over a Vivid microVM with Xvfb, openbox, `noVNC` (port `6080`), Chromium CDP (port `9222`), `xdotool`, and `scrot`.

## Prerequisites (Live Mode)

1. Build the Vivid guest kernel, base rootfs, and desktop rootfs fixture on Linux:

   ```bash
   # x86_64 Linux:
   cargo xtask fixtures --arch x86_64 --vivid --vivid-desktop

   # arm64 Linux:
   cargo xtask fixtures --arch arm64 --vivid --vivid-desktop
   ```

   This produces `target/fixtures/<arch>-vivid-desktop/rootfs-desktop.ext4` (see `fixtures/vivid/desktop/README.md`).

2. Start a local rvisor stack with Vivid enabled (and optionally `--edge` for live external tunnel routing):

   ```bash
   source /tmp/rvisor-demo/stack.env
   ```

## Run Offline Demo (`--demo`)

Runs the full `screenshot -> plan -> act` loop against `SimulatedDesktop` using `ScriptedPlanner` with zero network access or API keys:

```bash
PYTHONPATH=python/src python3 examples/computer_use/agent.py --demo

# Machine-readable JSON trace:
PYTHONPATH=python/src python3 examples/computer_use/agent.py --demo --json
```

## Run Live Against a Vivid `DesktopSandbox`

```bash
source /tmp/rvisor-demo/stack.env

# Deterministic scripted run (no LLM API key required):
PYTHONPATH=python/src python3 examples/computer_use/agent.py \
  --goal "Open example.com and inspect the page"

# Or with an OpenAI- / Anthropic-compatible vision model (stdlib urllib.request):
OPENAI_API_KEY=... PYTHONPATH=python/src python3 examples/computer_use/agent.py \
  --provider openai \
  --model gpt-4o-mini \
  --goal "Open example.com and click More information"
```

When running in live mode, the script boots a Vivid `DesktopSandbox`, prints:

- **`noVNC URL`** (`<tunnel>/vnc.html`) — open in a local browser to watch the agent live.
- **`Chromium CDP`** (`<tunnel>`, `/json/version`) — attach Playwright, Puppeteer, or DevTools over WebSocket.

The `with DesktopSandbox.create(...) as desktop:` context manager terminates the microVM cleanly on exit.
