# ember-ghost-sh — 60-Second Hackathon Demo Script

A tight 5-scene walkthrough showing why `ember-ghost-sh` beats generic AI command wrappers: zero-friction inline UX, on-demand tool grounding without prompt bloat, one-key stderr auto-fix, deterministic safety guardrails, and transparent `muse-ember-1.0` cache/cost telemetry.

---

## Pre-Demo Setup

1. **Archive any scratch telemetry before recording** so `--export-trace` and `--monitor` reflect a clean official run:
   ```bash
   mkdir -p ~/.local/state/ember-ghost-sh/archive
   mv ~/.local/state/ember-ghost-sh/budget.json ~/.local/state/ember-ghost-sh/archive/budget-pre-demo.json 2>/dev/null || true
   mv ~/.local/state/ember-ghost-sh/trace.jsonl ~/.local/state/ember-ghost-sh/archive/trace-pre-demo.jsonl 2>/dev/null || true
   ```
2. **Recommended terminal size:** `120x34` (keeps both panes crisp and readable on video).
3. **Launch the split shell + live monitor layout** (top pane: `ember-ghost-sh`, bottom pane: `--monitor`):
   ```bash
   ember-session
   ```
   *(Practice the full walkthrough once with `ember-session --local` first if testing offline.)*

---

## Scene-by-Scene Script (~60 Seconds)

### Scene 1 — Natural Intent, Token Peeling & `[HIST]` Chaining (~12s)

1. Type:
   ```text
   show my ipv4 addresses briefly
   ```
   - **Visual beat:** Ghost appears with `[SAFE]` badge (`ip -4 -br addr show`).
   - Press `Right Arrow` twice to show token-by-token peeling, then `Tab` to accept the rest, then `Enter` to execute.
2. Immediately type:
   ```text
   print only the IPv4 address of the UP interface from the last command
   ```
   - **Visual beat:** Prompt cache hit % jumps in the bottom `--monitor` pane while `[HIST]` resolves the interface/subnet from turn 1 (`Tab` -> `Enter`).
   - **Voiceover:** *"Normal commands run straight through bash; English triggers inline ghost completions with prompt-cached context across turns."*

---

### Scene 2 — On-Demand Tool Grounding (`Ctrl+T`) (~15s)

1. Type a non-stock tool name or prompt using a custom local CLI (for example `agent-kb` or `ffmpeg`):
   ```text
   use agent-kb to search my notes for bonsai
   ```
2. Press `Ctrl+T` (or `Alt+L`).
   - **Visual beat:** Cockpit probes `agent-kb --help` locally in `<1.5s`, pins `[Docs: agent-kb]` in the header bar, and immediately re-synthesizes using the exact real flags (`agent-kb query "bonsai" ...`).
   - Press `Tab` -> `Enter` to run it (or `Alt+X` afterward to unpin).
   - **Voiceover:** *"Instead of burning tokens stuffing every installed manpage into the prompt, one keypress inspects that exact tool's `--help` on demand and keeps your prompt lean."*

---

### Scene 3 — One-Key Auto-Fix on Failure (`Ctrl+F`) (~12s)

1. Intentionally run a broken command with a flag typo:
   ```text
   cargo clippy --all-target
   ```
   - **Visual beat:** Command fails `[exit 101]` with stderr hint; cockpit tip highlights `press ^F or Alt+F to fix`.
2. Press `Ctrl+F`.
   - **Visual beat:** Ghost suggests `cargo clippy --all-targets` on an empty prompt; press `Tab` -> `Enter` to watch it pass.
   - **Voiceover:** *"When a command fails, Ctrl+F turns its stderr into an instant one-key fix."*

---

### Scene 4 — Real Safety Engineering: Confirm Gate & Secret Scrubbing (~12s)

1. Type and submit a destructive command:
   ```text
   rm -rf ./target
   ```
   - **Visual beat:** Header flips to red `! CONFIRM DESTRUCTIVE`; cockpit prompts `press 'y' to run, any other key to cancel`.
   - Press `n` -> command cancels safely and returns to your input line intact (`Ctrl+U` to clear).
2. Run a simulated secret dump:
   ```text
   echo MODEL_API_KEY=sk-proj-demo1234567890abcdef
   ```
   - **Visual beat:** Cockpit flashes `Scrubbed ... secret(s) from [HIST] context` so credentials never leak to the API or `0600` disk history.
   - **Voiceover:** *"Local deterministic rules block accidental `rm -rf` or secret exfiltration even if a model gets the risk label wrong, and secrets are scrubbed before leaving your terminal."*

---

### Scene 5 — Live Telemetry, `--bench` & `--export-trace` (~10s)

1. Glance down at the live `--monitor` pane showing the `$9.50` fail-closed `Budget Cap` gauge, cache savings, reasoning token split, and latency per call.
2. In a second terminal (or after `Ctrl+D`), show repeatable proof:
   ```bash
   ember-ghost-sh --bench --bench-out bench-muse.md
   ember-ghost-sh --export-trace
   ```

---

## Recording Commands

- **Terminal cast (asciinema):**
  ```bash
  asciinema rec -c "ember-session" ember-demo.cast
  ```
- **MP4/GIF (GNOME Screen Recorder / `agg`):**
  ```bash
  # Convert asciinema cast to crisp GIF if `agg` is installed
  agg --cols 120 --rows 34 ember-demo.cast ember-demo.gif
  ```
