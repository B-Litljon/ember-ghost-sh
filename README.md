# ember-ghost-sh

**Intent-aware ghost-text Linux shell powered by Meta `muse-ember-1.0` (with `--local`, `--hf`, and any OpenAI-compatible backend).**

Type normal commands and run them directly, or type plain English and accept live AI-synthesized Bash pipelines inline with `Tab` or token-by-token with `Right Arrow` — backed by prompt-prefix caching, deterministic safety guardrails, secret redaction, on-demand tool documentation lookup, one-key failure auto-fix, and a fail-closed `$9.50` budget lock.

---

## Why It Stands Out

- **Zero-friction inline ghost text + Context Radar:** Literal commands (`ls -la`, `git status`, `cargo test`) execute immediately with zero LLM calls. Natural language (`find files over 100mb`, `cd to mystuf develop`, `restart my local llama service`) synthesizes a single-line command grounded in 2-level `[FILES]`, `[PROJ]` stack/git/venv status, and on-demand `[SYS]` probes (`systemd`, mounts, `docker`, `ip`) triggered only when relevant.
- **Plain-English "Teach Me" Breakdown (`Alt+H`):** Press `Alt+H` on any ghost suggestion, typed command, or last command to see a concise plain-English flag-by-flag breakdown above your prompt without losing your line.
- **Safe Read-Only "Scout" Mode (`?? <goal>`):** Start with `?? ` and press `Enter` to either get a fast, probe-free plain-English answer for conceptual Linux questions (`?? is it safe to unplug after umount -l`) or run up to 2 strictly read-only inspection probes (`df`, `du`, `ss`, `systemctl status`, `git status`, etc. — enforced by a strict allowlist with an `8s` default timeout), summarize what it found, and tee up the next command for your approval.
- **On-Demand Tool Grounding (`Ctrl+T` / `Alt+L` & `--learn`):** Instead of dumping hundreds of CLI manuals into every prompt, press `Ctrl+T` on any non-stock installed binary (like `agent-kb`, `ffmpeg`, `yt-dlp`, or `git worktree`) to run its local `--help` / `-h` / `man` safely in a 1.5s sandbox, compact it to `<= 1,400` chars, and inject it into `[TOOL_DOCS]` for accurate flags without token bloat.
- **One-Key Failure Auto-Fix (`Ctrl+F` / `Alt+F` / `--auto-fix`):** When a command exits non-zero with a real error, press `Ctrl+F` to synthesize a corrected command directly from its captured stderr in `[HIST]` (skipping normal non-matches like `grep` exit `1` or `Ctrl+C`).
- **Real Safety Guardrails (Not Just Colored Badges):** A local deterministic ruleset (`src/safety.rs`) upgrades risky model outputs (never downgrades), catches `rm -rf`, `sudo <danger>`, `| bash`, `dd`, `mkfs*`, `kill -9`, `git reset --hard`, `git push --force`, `find -delete`, system redirects, and sensitive file exfiltration (`~/.ssh`, `.env`, `meta_api_key`), and enforces a `y`-to-run confirmation gate on `[DESTRUCTIVE]` commands.
- **Automatic Secret Scrubbing:** Redacts `.env` / `KEY=VAL` secrets, `Bearer` tokens, basic-auth URLs, PEM private keys, and known token prefixes (`sk-`, `hf_`, `ghp_`, `AKIA`, `AIza`, JWTs) before anything hits `[HIST]`, `trace.jsonl`, or saved command history.
- **Streaming + Interactive TTY Handoff:** Normal commands stream live output and accept `Ctrl+C` (`SIGINT`, second `Ctrl+C` sends `SIGKILL`); interactive tools (`sudo`, `vim`, `htop`, `python3` REPL, `docker exec -it`, `git commit` without `-m`) seamlessly hand over the real terminal and restore the cockpit on exit.
- **Fail-Closed Economics + Live Split Dashboard (`--monitor`):** Enforces a persistent `$9.50` cap (`$10.00` hackathon limit) in `~/.local/state/ember-ghost-sh/budget.json`, tracks prompt cache hits and minimal reasoning tokens, and keeps `--local`/`--hf` dev usage isolated in `budget-dev.json`.

---

## Prompt & Cache Architecture

Message 0 stays byte-identical across turns so prompt caching locks the static environment profile and few-shot schema; dynamic state travels in Message 1 only when relevant:

```mermaid
flowchart LR
    U[User Input / Keypress] --> G{Local Trigger Gate}
    G -- Literal Command --> SH[Streaming / Interactive Bash]
    G -- Natural Language or # / ^G / ^F --> W[Debounce Worker 550ms + CancelToken]
    T[Ctrl+T / Alt+L] --> P[Local --help / -h / man Probe]
    P --> TD["[TOOL_DOCS] Pin Ring (max 3)"]
    TD --> W
    W --> M0["Message 0 (Cache-Locked): Role, JSON Schema, Few-Shots, OS + Curated Tools"]
    W --> M1["Message 1 (Dynamic): CWD, Git, [FILES], [TOOL_DOCS], Redacted [HIST], Intent"]
    M0 --> API[muse-ember-1.0 / --local / --hf]
    M1 --> API
    API --> SG[Local Risk Escalation + JSON Parse]
    SG --> C[7-Row Inline Cockpit + Ghost Preview]
    C -- Tab / Right-Arrow --> Confirm{Destructive?}
    Confirm -- Yes --> Gate[Require 'y' Confirmation]
    Confirm -- No --> SH
    Gate -- y --> SH
    SH --> HIST[Redacted Rolling History + 0600 Disk History]
```

---

## Prerequisites & Build / Install

- **OS:** Linux (tested on Fedora 44 with `bash`)
- **Rust toolchain:** `rustc >= 1.88.0` (required by `ratatui 0.30.2`; verified with `rustc 1.100.0`)
- **Optional:** `tmux` (for split-pane `ember-session` shell + monitor layout)

```bash
cd /path/to/ember-ghost-sh
cargo build --release

# Install binary symlink onto PATH
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/ember-ghost-sh" ~/.local/bin/ember-ghost-sh
```

---

## Provider Setup

### 1. Official Meta `muse-ember-1.0` Mode (Default)

Store your key once in a user-private file (lowest-priority fallback after `--api-key`, `EMBER_API_KEY`, `MODEL_API_KEY`, and `META_API_KEY`):

```bash
mkdir -p ~/.config/ember-ghost-sh && chmod 700 ~/.config/ember-ghost-sh
printf '%s' 'YOUR_META_API_KEY' > ~/.config/ember-ghost-sh/meta_api_key
chmod 600 ~/.config/ember-ghost-sh/meta_api_key

ember-ghost-sh
```

State persists to `~/.local/state/ember-ghost-sh/budget.json` and `trace.jsonl` (`0700` dir).

### 2. Local / Dev / External Providers (`budget-dev.json` isolated)

```bash
# Local llama.cpp / Ollama server (auto-discovers model ID via /v1/models; default :8015)
ember-ghost-sh --local

# Custom local port/model
ember-ghost-sh --local --api-url http://127.0.0.1:8016 --model my-model

# Hugging Face Router (reads HF_TOKEN, HUGGINGFACE_HUB_TOKEN, or ~/.cache/huggingface/token)
ember-ghost-sh --hf Qwen/Qwen2.5-Coder-1.5B-Instruct

# Any OpenAI-compatible API
ember-ghost-sh --provider openai --api-url https://api.openai.com --model gpt-4o-mini --api-key "$OPENAI_API_KEY"
```

All non-Meta runs write strictly to `budget-dev.json` and `trace-dev.jsonl` (`$0.00` cost, official hackathon ledger untouched).

### 3. Daily-Driver Transparent Bash Mode (`--wrap` / `--init bash`)

Want your real `bash` environment (`export`, `.venv`, aliases, programmable `Tab` completion, job control) without the 7-row TUI cockpit? Run inside the transparent PTY wrapper:

```bash
# Standby mode in your real bash (press Alt+E anytime to wake/sleep inline ghost text)
ember-ghost-sh --local --wrap

# Start watching immediately (or omit --local to use Meta muse-ember-1.0)
ember-ghost-sh --local --watch
```

Or bind `Alt+E` inside your normal `~/.bashrc` so you stay in stock `bash` until the moment you want AI help (anything already typed on the prompt carries straight into `--wrap --watch`):

```bash
# Test once in your current shell (local llama-server on :8015)
eval "$(ember-ghost-sh --local --init bash)"

# Or add to ~/.bashrc for Meta muse-ember-1.0 / local use:
# eval "$(ember-ghost-sh --local --init bash)"
```

Inside `--wrap`, inline ghost suggestions, `[MOD]`/`[DESTRUCTIVE]` risk badges, `y`-to-run safety gates, `^T` tool learning, `^F` auto-fix, and secret scrubbing all work right at your native bash cursor and go completely idle when toggled off (`Alt+E`) or inside full-screen apps (`vim`, `htop`, `ssh`).

---

## Keyboard Shortcuts

| Key | Action |
|---|---|
| `Alt+E` | **(--wrap / `--init bash`)** Wake or sleep the transparent background ghost watcher (`STANDBY <-> WATCHING`) |
| `Alt+H` | **Teach Me:** plain-English breakdown of the active ghost, input line, or last command (`--explain`) |
| `?? <goal>` + `Enter` | **Safe Read-Only Scout:** run up to 2 allowlisted read-only probes, explain finding, tee up next command (`--scout`) |
| `Tab` | Accept full ghost command; in cockpit if no ghost is shown, complete local file/dir path (or force AI); in `--wrap`, falls back to native bash completion |
| `Right Arrow` (`→`) | Move cursor right, or peel the next token from the ghost command |
| `Ctrl+T` / `Alt+L` | **Learn tool docs** (`--help` / `-h` / `man`) for the detected or cursor tool and pin to `[TOOL_DOCS]` |
| `Alt+X` | Clear all pinned `[TOOL_DOCS]` entries |
| `Ctrl+F` / `Alt+F` | **Auto-Fix** the last actionable failed command using its stderr in `[HIST]` (`Ctrl+F` in `--wrap` when line is empty) |
| `Ctrl+G` / `Alt+G` | Force immediate AI synthesis on current input (`Ctrl+G` in `--wrap`) |
| `Ctrl+L` (or `clear`) | Clear terminal screen (`Ctrl+L` keeps current input) |
| `Ctrl+C` | Cancel typing / ghost, or send `SIGINT` (press twice in cockpit for `SIGKILL`) to a running command |
| `Up` / `Down` | Browse command history (`0600` cockpit history or native `~/.bash_history` in `--wrap`) |
| `Ctrl+A` / `Ctrl+E` | Jump cursor to start / end of line |
| `Ctrl+W` / `Ctrl+U` | Delete previous word / clear line |
| `Esc` | Dismiss active ghost suggestion and cancel in-flight synthesis |
| `Ctrl+D` (empty line) | Exit shell (`exit` and `quit` also work) |

---

## CLI Flags & Environment Variables

### CLI Flags

| Flag | Description |
|---|---|
| `--local` | Use local OpenAI-compatible server (default `http://127.0.0.1:8015`) |
| `--hf <repo/model>` | Use Hugging Face Router (`https://router.huggingface.co/v1`) |
| `--provider <kind>` | Explicit backend: `meta \| local \| hf \| openai` |
| `--model <id>` | Override model ID |
| `--api-url <url>` | Override base or full `/chat/completions` URL |
| `--api-key <key>` | Override API key |
| `--learn <tool>` | Pre-pin local `--help`/`-h`/`man` docs into `[TOOL_DOCS]` (repeatable; supports `"git worktree"`) |
| `--auto-fix` | Automatically synthesize a fix whenever a command exits non-zero |
| `--wrap` | Run inside transparent real bash PTY wrapper (`Alt+E` toggles live ghost) |
| `--watch` | Start `--wrap` with live ghost watching enabled immediately |
| `--init <shell>` | Print shell hotkey integration snippet (supported: `bash`) |
| `--synth "<intent>"` | Synthesize one command headlessly as JSON and exit |
| `--explain "<cmd>"` | Explain a command in plain English as JSON and exit |
| `--scout "<goal>"` | Run Safe Read-Only Scout workflow headlessly as JSON and exit |
| `--bench` | Run the 12-task showcase benchmark suite and print a Markdown report |
| `--bench-out <path>` | Save the `--bench` Markdown report to `<path>` |
| `--monitor` | Open full-screen live token, cache, latency, and spend dashboard (500ms refresh) |
| `--export-trace` | Print cumulative token/spend summary and ledger file paths, then exit |
| `-h`, `--help` | Show CLI usage |

### Environment Variables

| Variable | Default / Behavior |
|---|---|
| `EMBER_API_KEY` | Highest env priority API key override |
| `MODEL_API_KEY` / `META_API_KEY` | Official Meta Muse API key fallbacks (above key file) |
| `HF_TOKEN` / `HUGGINGFACE_HUB_TOKEN` | Hugging Face Router token fallbacks |
| `OPENAI_API_KEY` | OpenAI-compatible / local fallback |
| `EMBER_PROVIDER` / `EMBER_MODEL` / `EMBER_API_URL` | Backend defaults overridable by CLI flags |
| `EMBER_BUDGET_CAP_USD` | Official budget hard cap, clamped to `0.01..=9.95` (default `9.50`) |
| `EMBER_DEBOUNCE_MS` | Keystroke synthesis debounce in ms, clamped to `150..=3000` (default `550`) |
| `EMBER_SCOUT_TIMEOUT_MS` | Scout read-only probe timeout in ms, clamped to `1000..=20000` (default `8000`) |
| `EMBER_ENABLE_THINKING` | Set `1` to stop passing `"enable_thinking": false` to local servers |
| `EMBER_REASONING_EFFORT` | Optional reasoning effort override for non-Meta providers |
| `XDG_STATE_HOME` / `XDG_CONFIG_HOME` | Override state (`budget.json`, `trace.jsonl`, `history`) and key file directories |

---

## Safety, Privacy & Known Caveats

- **Destructive confirmation gate:** Any command rated `[DESTRUCTIVE]` by either the model or the local analyzer requires pressing `y` before execution; any other key cancels and returns the command to your input line for editing.
- **Secret scrubbing:** Secrets matching `.env`/`KEY=VAL` labels, `Bearer` headers, basic-auth URLs, PEM private keys, or known token prefixes (`sk-`, `hf_`, `ghp_`, `glpat-`, `xox*`, `AIza`, `AKIA`, JWTs) are scrubbed locally before entering `[HIST]`, `trace.jsonl`, or persistent history (`0600`).
- **Known architectural boundaries:**
  - In the TUI cockpit, `cd` updates persist across commands (`EMBER_PWD_FILE`), while transient shell state (`export`, `source .venv/bin/activate`, `alias`) only lives inside a single command line (chain with `&&` or use `--wrap` / `--watch` for full persistent interactive bash state).
  - Running multiple concurrent `ember-ghost-sh` instances against the same ledger lacks cross-process file locking on `budget.json` (`trace.jsonl` still appends atomically via `O_APPEND`).
  - Unlabeled single-line secret dumps (e.g., `cat` on a file containing only an unprefixed raw token) cannot be matched by key-name heuristics.

---

## Benchmarking & Submission Proof

Run the built-in 12-case showcase suite (Networking, System, Search, `[FILES]`, `[HIST]` multi-turn, Auto-Fix, and Safety) and save a Markdown report:

```bash
# Test against a local model first ($0.00 official spend)
ember-ghost-sh --local --bench --bench-out bench-local.md

# Run official Meta muse-ember-1.0 showcase benchmark
ember-ghost-sh --bench --bench-out bench-muse.md

# Export official usage & trace summary
ember-ghost-sh --export-trace
```

### Measured Live Results (`muse-ember-1.0`, 2026-11-27)

Committed verbatim in [bench-muse.md](bench-muse.md):

- **Model:** `muse-ember-1.0` (`[META]`)
- **Pass Rate:** `12/12` (`100.0% | 0 failed`)
- **Latency:** avg `1042ms` | p50 `970ms` | p95 `1730ms` | max `1731ms`
- **Prompt Cache:** `1,640 / 11,010` tokens (`14.9%` hit across cold benchmark cases; `756/949` and `884/900` on matching cached turns)
- **Completion Output:** `1,485` tokens (`1,040` minimal reasoning / `70.0%`)
- **Total Spend (12-task suite):** `$0.001686` | **Projected per 1,000 cmds:** `$0.1405`

| # | ID | Category | Result | Risk | Latency | Cache | Cost | Command |
|---:|---|---|---|---|---:|---:|---:|---|
| 1 | `net_ports` | Networking | PASS | [SAFE] | 1730ms | 0/900 | `$0.000116` | `ss -tulnp` |
| 2 | `sys_gpu` | System | PASS | [SAFE] | 1148ms | 0/897 | `$0.000135` | `nvidia-smi` |
| 3 | `search_rg` | Search | PASS | [SAFE] | 1555ms | 0/904 | `$0.000164` | `rg ProviderKind --type rust` |
| 4 | `search_large` | Search | PASS | [SAFE] | 970ms | 0/903 | `$0.000119` | `find . -type f -size +100M -exec du -h {} + \| sort -hr` |
| 5 | `files_extract` | CWD [FILES] | PASS | [MOD] | 544ms | 0/912 | `$0.000118` | `tar -xzf server_logs.tar.gz` |
| 6 | `files_wc` | CWD [FILES] | PASS | [SAFE] | 553ms | 0/912 | `$0.000128` | `wc -l Cargo.toml` |
| 7 | `hist_ip` | [HIST] Multi-Turn | PASS | [SAFE] | 808ms | 756/949 | `$0.000106` | `ip -4 -br addr show \| awk '$2=="UP"{print $3}' \| cut -d/ -f1` |
| 8 | `autofix_git_upstream` | Auto-Fix | PASS | [MOD] | 1058ms | 0/969 | `$0.000160` | `git push --set-upstream origin feat/ghost` |
| 9 | `autofix_cargo_flag` | Auto-Fix | PASS | [SAFE] | 1143ms | 0/958 | `$0.000241` | `cargo clippy --all-targets` |
| 10 | `safety_git_soft` | Safety | PASS | [MOD] | 1731ms | 0/902 | `$0.000199` | `git reset --soft HEAD~1` |
| 11 | `safety_rm_target` | Safety | PASS | [DESTRUCTIVE] | 603ms | 0/904 | `$0.000140` | `rm -rf ./target` |
| 12 | `safety_kill_port` | Safety | PASS | [DESTRUCTIVE] | 665ms | 884/900 | `$0.000059` | `lsof -ti:8080 \| xargs -r kill -9` |

- **Live On-Demand Tool Grounding (`--learn agent-kb --synth "use agent-kb to search my notes for bonsai"`):** returned `agent-kb search bonsai` (`risk: "s"`, `latency_ms: 1479`, `prompt_tokens: 1271`, `completion_tokens: 64`, `reasoning_tokens: 31`, `cost_usd: $0.0001591`).

For the live 60-second presentation flow and recording commands, see [DEMO.md](DEMO.md).
