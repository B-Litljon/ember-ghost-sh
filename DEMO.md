# ember-ghost-sh — 75-Second Hackathon Demo Guide

This guide opens a clean `120x36` camera stage where you start in **regular `bash`**, press **`Alt+E`** to wake `muse-ember-1.0` invisibly at your native prompt, and watch every token, cache hit, and safety decision tick live in `--monitor` below.

---

## 1. Quick Start Commands

```bash
# Free local rehearsal stage (requires local OpenAI-compatible server on :8015; zero Meta spend)
ember-demo --local --reset

# Live hackathon take (uses Meta muse-ember-1.0; ~0.4 cents per full walkthrough)
ember-demo --reset

# Optional: archive previous official telemetry into ~/.local/state/ember-ghost-sh/archive/ right before your final take
ember-demo --reset --archive-telemetry
```

### Low-Pressure 2-Pass Recording Workflow (Spectacle + `ffmpeg`)

Recording clean silent video first lets you focus on typing cleanly without rushing speech, then record your voiceover calmly afterward:

1. **Pass 1 (Video only):** Open Konsole / GNOME Terminal, maximize or size cleanly around `ember-demo --reset`, and record the screen with **Spectacle** (`Record Rectangular Region` around the terminal window at ~`120x36` or larger).
2. **Pass 2 (Voiceover):** Replay your clip, record narration on your mic as `voice.m4a` / `voice.wav`, and mux them cleanly:
   ```bash
   ffmpeg -i demo-screen.mp4 -i voice.m4a -c:v copy -c:a aac -shortest ember-ghost-sh-demo.mp4
   ```

---

## 2. Camera Privacy Pre-Flight

- `ember-demo` automatically sets a clean `ember:ember-ghost-sh$` prompt (and `HISTFILE=/dev/null`) both before and after pressing `Alt+E`, so your local username, hostname, and `~/.bash_history` stay private.
- Keep all commands inside `~/mystuf/development/ember-ghost-sh` (`src/`, `git`, `ss`, `cargo`) so personal home/storage folders do not scroll onto camera.
- Avoid opening `~/.config/ember-ghost-sh/` or printing raw env secrets (even though secret scrubbing catches `KEY=VAL` strings automatically).

---

## 3. Scene-by-Scene Script (~75 Seconds)

### Scene 1 — Invisible `Alt+E` Entry in Real Bash (~15s)

1. Run one normal command in stock `bash`:
   ```bash
   export DEMO=live && pwd
   ```
2. Start typing natural language, then press **`Alt+E`** mid-thought:
   ```text
   show listening tcp ports
   ```
   *(Press `Alt+E` -> Ember wakes silently in place and suggests `ss -tulnp`.)*
3. Press **`Right Arrow`** once to peel a token (optional), then **`Tab`** -> **`Enter`**.
4. Show a multi-folder **Auto Directory Scout** jump (privacy-safe):
   ```text
   cd ../..
   ```
   *(Press `Enter`, then type `cd to ember-ghost-sh` -> ghost suggests the exact path back into `ember-ghost-sh` with zero `find`/`fd` -> **`Tab`** -> **`Enter`**.)*
   - **Voiceover:** *"Most AI shells lock you inside a separate wrapper app. `ember-ghost-sh` sits quietly in regular bash until you tap `Alt+E`—preserving your exports, aliases, and subshells while scouting 5 directory levels deep for Meta `muse-ember-1.0`."*

---

### Scene 2 — Safe Read-Only Scout (`??`), Teach Me (`Alt+H`), and Conceptual Q&A (~20s)

1. Ask Scout to inspect the workspace:
   ```text
   ?? how many lines is src/wrap.rs
   ```
   *(Press `Enter` -> watch `↳ [1/2] $ wc -l src/wrap.rs` run cleanly under the allowlist and print the real line count.)*
2. Type a dense find command (or press `Alt+H` on any complex suggestion):
   ```text
   find . -maxdepth 2 -type f -size +10M
   ```
   *(Before hitting `Enter`, press **`Alt+H`** -> plain-English flag-by-flag card prints cleanly above your prompt while keeping the command on your line; press `Ctrl+U` to clear.)*
3. Ask one quick conceptual Linux safety question:
   ```text
   ?? is it safe to unplug a usb drive after umount -l
   ```
   *(Press `Enter` -> Scout skips unnecessary probes (`0` probes) and answers in plain English.)*
   - **Voiceover:** *"If you don't know which command you need, `??` runs strictly allowlisted read-only probes to investigate first, or answers conceptual Linux questions directly. And `Alt+H` breaks down any cryptic flags in plain English before you hit Enter."*

---

### Scene 3 — On-Demand Tool Grounding (`Ctrl+T`) & One-Key Repair (`Ctrl+F`) (~15s)

1. Ground a subcommand without bloating every prompt:
   ```text
   use git worktree to list current worktrees
   ```
   *(Press **`Ctrl+T`** -> probes `git worktree --help` locally in `<1.5s`, pins `[tool: git worktree]`, synthesizes `git worktree list` -> `Tab` -> `Enter`.)*
2. Trigger a realistic typo failure and auto-fix:
   ```bash
   cargo clippy --all-target
   ```
   *(Fails with stderr -> press **`Ctrl+F`** -> synthesizes `cargo clippy --all-targets` from real stderr -> `Tab` -> `Enter`.)*
   - **Voiceover:** *"Instead of stuffing megabytes of manpages into every request, `Ctrl+T` scrapes just that tool's `--help` on demand. And `Ctrl+F` turns stderr into a one-key fix."*

---

### Scene 4 — Deterministic Safety Guardrails (~15s)

1. Trigger the confirmation gate:
   ```bash
   rm -rf ./target
   ```
   *(Press `Enter` -> bottom overlay turns red: `! DESTRUCTIVE ... press 'y' to run, other key cancels`. Press **`n`** -> canceled safely and restored to your line; clear with `Ctrl+U`.)*
2. Show automatic secret scrubbing:
   ```bash
   echo MODEL_API_KEY=sk-proj-demo1234567890abcdef
   ```
   *(Toast flashes `scrubbed ... secret(s)`—nothing unredacted hits `[HIST]`, `trace.jsonl`, or disk history.)*
   - **Voiceover:** *"Even if a model mislabels risk, deterministic Rust rules upgrade destructive commands, demand an explicit `y`, and scrub credentials before telemetry or history ever see them."*

---

### Scene 5 — Live Telemetry, Prompt Caching & Closing Proof (~10s)

1. Point to the bottom **`--monitor`** pane (or after `Ctrl+D`, show `--bench --bench-out bench-muse.md` and `--export-trace`).
   - **Callout numbers (`bench-muse.md`):** **`14/14` (`100%`)** pass rate on `muse-ember-1.0`, **`963ms` median latency** (`539ms`–`555ms` on 5-deep Dir Scout navigation), up to **`99.6%` (`16,372 / 16,444`) prompt cache hits** (`15,860` tokens cached even across `cd`s), **`$0.002248` total** (`$0.1606` projected per 1,000 commands), and a persistent **`$9.50` fail-closed budget lock**.
   - **Closing line:** *"A real Linux shell that helps you learn while staying fast, cheap, and safe—just `Alt+E` away."*

---

## 4. Clean Up After Filming

```bash
# Close the detached/rehearsal session cleanly when finished
tmux kill-session -t ember-demo-local 2>/dev/null || true
tmux kill-session -t ember-demo 2>/dev/null || true
```
