# ember-ghost-sh

**Intent-aware ghost-text Linux shell powered by Meta `muse-ember-1.0` (with `--local`, `--hf`, and any OpenAI-compatible backend).**

Type normal commands and run them directly, or type plain English and accept live AI-synthesized Bash pipelines inline with `Tab` or token-by-token with `Right Arrow` — backed by prompt-prefix caching, deterministic safety guardrails, secret redaction, on-demand tool documentation lookup, one-key failure auto-fix, and a fail-closed `$9.50` budget lock.

---

## Why It Stands Out

- **Zero-friction inline ghost text + Context Radar & 5-Deep Auto Directory Scout:** Literal commands (`ls -la`, `git status`, `cargo test`, `cd src`) execute immediately with zero LLM calls. Natural language (`find files over 100mb`, `cd to ember-ghost-sh`, `cd to PixelReader fonts`, `restart my local llama service`) synthesizes a single-line command grounded in configurable 5-deep `[HOME_SCOUT]` / `[DIR_SCOUT]` trees (skipping slow FUSE/network mounts like `rclone`, guarded safely below the `200K` token pricing cliff), fuzzy `[DIR_MATCHES]`, `[PROJ]` stack/git/venv status, and on-demand `[SYS]` probes (`systemd`, mounts, `docker`, `ip`) triggered only when relevant.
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
    W --> M1["Message 1 (Prefix-Ordered): [HOME_SCOUT] @ byte 0, CWD, Git, [DIR_SCOUT], [FILES], [TOOL_DOCS], Redacted [HIST], [DIR_MATCHES], Intent"]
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

## Quickstart: Run Anywhere with Docker (Linux, macOS, Windows)

Want to test `ember-ghost-sh` without installing Rust (`rustc >= 1.88.0`) or Linux system packages? Pull the prebuilt multi-arch (`linux/amd64` + `linux/arm64`) image from GitHub Container Registry or build from the repo's [Dockerfile](Dockerfile).

> [!IMPORTANT]
> **Container Differences & Non-Linux Limitations (Read Before Running)**
>
> - **What works identically inside Docker:** Inline ghost suggestions, `Alt+E` wake/sleep inside real `bash`, `Tab` / `Right Arrow` token peeling, 5-deep Auto Directory Scout (`cd` jumping across your real mounted Home folders), `??` read-only file/folder/git probes, `Alt+H` Teach Me cards, `Ctrl+T` `--help` grounding, `Ctrl+F` stderr auto-fix, `[DESTRUCTIVE]` `y/N` confirmation gates, secret scrubbing, and the split `tmux` + `--monitor` dashboard.
> - **Container boundary to account for:** Your host Home folder (`~` on Linux/macOS or `C:\Users\<Name>` on Windows) is bind-mounted at `/home/ember` so file, folder, `git`, `rg`, `find`, and archive commands operate directly on your real files. However, **every command executes inside an isolated Debian Linux container userland** — OS-level commands (`systemctl`, `ps`, `kill`, `ss`, `ip`, `lsblk`, `apt`, or `nvidia-smi` without `--gpus all`) inspect or affect **only the container**, not your host Windows, macOS, or Linux OS, and host GUI applications cannot be launched from inside the container.
> - **Destructive file safety:** Because `/home/ember` maps to your real host Home directory, confirming `y` on a `[DESTRUCTIVE]` file command (e.g., `rm -rf`) will delete real files in that mounted folder. Pass `--workdir-only` (or `-WorkdirOnly` on Windows) to restrict Docker's mount to only your current project folder.
> - **Limitations on non-Linux hosts:** Natively, `ember-ghost-sh` depends on POSIX/Linux PTY control (`openpty`, `setsid`, `TIOCSCTTY`), Bash `>= 4.4` Readline hooks (`PS0`, `bind -x`, `READLINE_LINE`), `/proc/mounts` FUSE filtering, and Linux CLI tooling (`iproute2`, `systemd`, `procps`).
>   - **Windows** cannot run the binary natively in PowerShell or CMD — use **WSL2** (recommended below for the full Linux experience on Windows) or **Docker Desktop**.
>   - **macOS** ships Apple's legacy `/bin/bash` 3.2 (which lacks `PS0` and modern `READLINE_LINE` hooks) and BSD userland (`ifconfig`/`lsof`/`launchctl` instead of `ip`/`ss`/`systemctl`). Use **Docker Desktop** on macOS for the full Linux experience, or see the experimental Homebrew Bash 5+ native instructions below.

### Linux / macOS / Windows Git Bash (Docker)

**One-liner (zero repo clone required):**

```bash
# Default 7-row TUI cockpit (mounts your Home folder at /home/ember; state persists in ember-ghost-state volume)
docker run --rm -it \
  -e META_API_KEY="YOUR_META_API_KEY" \
  -v "$HOME:/home/ember" \
  -v ember-ghost-state:/ember-state \
  --add-host=host.docker.internal:host-gateway \
  ghcr.io/b-litljon/ember-ghost-sh:latest

# Or start directly in transparent Alt+E bash mode (--watch) or split tmux + --monitor (stage):
#   ... ghcr.io/b-litljon/ember-ghost-sh:latest --watch
#   ... ghcr.io/b-litljon/ember-ghost-sh:latest stage
```

*(On Linux hosts, add `--user "$(id -u):$(id -g)"` so any files created inside your mounted `$HOME` keep your host UID/GID ownership — the helper script below handles this automatically.)*

**Using the repo launcher script (`scripts/ember-docker.sh`):**

```bash
git clone https://github.com/B-Litljon/ember-ghost-sh.git
cd ember-ghost-sh

export META_API_KEY="YOUR_META_API_KEY"
./scripts/ember-docker.sh              # 7-row TUI cockpit
./scripts/ember-docker.sh --watch      # Real bash with Alt+E live ghost watching
./scripts/ember-docker.sh stage        # Split tmux shell + live --monitor dashboard
./scripts/ember-docker.sh --workdir-only --watch  # Mount only $PWD instead of full $HOME

# Build locally from Dockerfile instead of pulling from GHCR:
./scripts/ember-docker.sh --build --watch

# Connect to a local Ollama / llama.cpp server running on your host machine:
./scripts/ember-docker.sh --local --api-url http://host.docker.internal:11434 --watch
```

### Windows PowerShell (Docker Desktop)

1. Install [Docker Desktop for Windows](https://www.docker.com/products/docker-desktop/) and ensure it is running (WSL2 backend enabled).
2. Open **Windows Terminal (PowerShell)** and run:

```powershell
$env:META_API_KEY = "YOUR_META_API_KEY"

# One-liner (mounts C:\Users\<You> to /home/ember inside the Linux container):
docker run --rm -it `
  -e META_API_KEY `
  -v "${HOME}:/home/ember" `
  -v ember-ghost-state:/ember-state `
  --add-host=host.docker.internal:host-gateway `
  ghcr.io/b-litljon/ember-ghost-sh:latest --watch
```

Or clone the repo and use the PowerShell helper (`scripts/ember-docker.ps1`):

```powershell
git clone https://github.com/B-Litljon/ember-ghost-sh.git
cd ember-ghost-sh

$env:META_API_KEY = "YOUR_META_API_KEY"
.\scripts\ember-docker.ps1                   # 7-row TUI cockpit
.\scripts\ember-docker.ps1 --watch           # Real bash with Alt+E live ghost watching
.\scripts\ember-docker.ps1 stage             # Split tmux shell + live --monitor dashboard
.\scripts\ember-docker.ps1 -WorkdirOnly --watch
.\scripts\ember-docker.ps1 -Build --watch    # Build locally from Dockerfile
```

*(Note: Docker containers never include any personal API key or telemetry. Your key is forwarded only via process environment variables and your `$9.50` budget ledger persists locally inside the `ember-ghost-state` Docker volume.)*

---

## Start-to-Finish Native Setup by Operating System

Native installation requires **`rustc >= 1.88.0`** (required by `ratatui 0.30.2`), **`bash >= 4.4`**, and a C linker (`gcc`/`cc`). No OpenSSL dev headers are needed (`reqwest` uses `rustls-tls`).

### 1. Ubuntu / Debian / Linux Mint / Pop!_OS

```bash
# 1. Install build tools and recommended CLI utilities
sudo apt update
sudo apt install -y build-essential curl git ripgrep fd-find jq tmux iproute2 lsof procps

# 2. Install Rust >= 1.88 via rustup (distro apt rustc is often older than 1.88)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustc --version   # verify >= 1.88.0

# 3. Clone, compile, and install onto PATH
git clone https://github.com/B-Litljon/ember-ghost-sh.git
cd ember-ghost-sh
cargo build --release
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/ember-ghost-sh" ~/.local/bin/ember-ghost-sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc
source ~/.bashrc

# 4. Store your Meta Muse API key (0600 user-private; skip if using --local or --hf)
mkdir -p ~/.config/ember-ghost-sh && chmod 700 ~/.config/ember-ghost-sh
printf '%s' 'YOUR_META_API_KEY' > ~/.config/ember-ghost-sh/meta_api_key
chmod 600 ~/.config/ember-ghost-sh/meta_api_key

# 5. Launch or wire Alt+E into ~/.bashrc
ember-ghost-sh --watch
# Optional permanent Alt+E hotkey in normal bash:
# echo 'eval "$(ember-ghost-sh --init bash)"' >> ~/.bashrc
```

### 2. Fedora / RHEL / Rocky / AlmaLinux

```bash
# 1. Install build tools and recommended CLI utilities
sudo dnf install -y gcc curl git ripgrep fd-find jq tmux iproute lsof procps-ng

# 2. Install or update Rust >= 1.88 via rustup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustc --version   # verify >= 1.88.0

# 3. Clone, compile, and install onto PATH
git clone https://github.com/B-Litljon/ember-ghost-sh.git
cd ember-ghost-sh
cargo build --release
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/ember-ghost-sh" ~/.local/bin/ember-ghost-sh

# 4. Store your Meta Muse API key and run
mkdir -p ~/.config/ember-ghost-sh && chmod 700 ~/.config/ember-ghost-sh
printf '%s' 'YOUR_META_API_KEY' > ~/.config/ember-ghost-sh/meta_api_key
chmod 600 ~/.config/ember-ghost-sh/meta_api_key

ember-ghost-sh --watch
```

### 3. Arch Linux / Manjaro / EndeavourOS

```bash
# 1. Install build tools, rustup, and recommended CLI utilities
sudo pacman -S --needed base-devel curl git ripgrep fd jq tmux iproute2 lsof procps-ng rustup
rustup default stable
rustc --version   # verify >= 1.88.0

# 2. Clone, compile, and install onto PATH
git clone https://github.com/B-Litljon/ember-ghost-sh.git
cd ember-ghost-sh
cargo build --release
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/ember-ghost-sh" ~/.local/bin/ember-ghost-sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc
source ~/.bashrc

# 3. Store your Meta Muse API key and run
mkdir -p ~/.config/ember-ghost-sh && chmod 700 ~/.config/ember-ghost-sh
printf '%s' 'YOUR_META_API_KEY' > ~/.config/ember-ghost-sh/meta_api_key
chmod 600 ~/.config/ember-ghost-sh/meta_api_key

ember-ghost-sh --watch
```

### 4. Windows 10 / 11 — Full Native Linux Experience via WSL2 (Recommended on Windows)

Windows PowerShell/CMD cannot run Linux PTY/Bash shells natively. For the **full unrestricted Linux experience** (with direct access to your Windows files under `/mnt/c/Users/<YourName>` and no Docker container isolation), use **WSL2 + Ubuntu**:

1. Open **PowerShell as Administrator** and install WSL2 with Ubuntu:
   ```powershell
   wsl --install -d Ubuntu
   ```
2. Reboot if prompted, open **Ubuntu** from the Start menu (or Windows Terminal), and create your Linux username/password.
3. Inside the **Ubuntu (WSL2)** terminal, follow the exact **Ubuntu / Debian** steps above (`apt install`, `rustup`, `cargo build --release`, `meta_api_key`).
4. Navigate to your Windows home directory anytime via `cd /mnt/c/Users/<YourWindowsUsername>` (or run natively inside your WSL2 Linux home for fastest disk I/O).
5. Prefer zero setup inside Windows Terminal without WSL2 Ubuntu packages? Use the **Windows PowerShell (Docker Desktop)** flow in the Quickstart above (keeping the container differences in mind).

### 5. macOS (Apple Silicon & Intel)

- **Recommended (Full Linux Shell Experience):** Install [Docker Desktop for Mac](https://www.docker.com/products/docker-desktop/) (or [OrbStack](https://orbstack.dev/)) and run the **Linux / macOS (Docker)** commands above. The published GHCR image includes native `linux/arm64` builds for Apple Silicon (M1/M2/M3/M4) and `linux/amd64` for Intel Macs.
- **Experimental Native Build (Homebrew + Bash 5+):** Because macOS ships `/bin/bash` 3.2 (which breaks `--wrap` Readline hooks) and BSD userland (`lsof`/`ifconfig`/`launchctl` instead of Linux `ss`/`ip`/`systemctl`), a native build requires Homebrew Bash 5+ **ahead** of `/bin` on `PATH` and only supports macOS/BSD commands (Linux-specific `/proc/mounts` FUSE detection and `systemd` probes are skipped automatically):
  ```bash
  # 1. Install Xcode Command Line Tools + Homebrew Bash 5 & tools
  xcode-select --install
  brew install bash git ripgrep fd jq tmux

  # 2. Ensure Homebrew Bash 5+ precedes /bin/bash on PATH (Apple Silicon: /opt/homebrew/bin; Intel: /usr/local/bin)
  export PATH="/opt/homebrew/bin:$PATH"
  bash --version    # must show GNU bash, version 5.x (NOT 3.2)

  # 3. Install Rust >= 1.88, clone, and build
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  source "$HOME/.cargo/env"
  git clone https://github.com/B-Litljon/ember-ghost-sh.git
  cd ember-ghost-sh
  cargo build --release

  # 4. Run using your API key (in Terminal.app/iTerm2, enable "Use Option as Meta key" so Alt+E / Alt+H work)
  META_API_KEY="YOUR_META_API_KEY" ./target/release/ember-ghost-sh --watch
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

## Try It in 60 Seconds (Interactive Walkthrough)

Once your API key (or `--local` server) is configured, run through every core capability end-to-end inside the repo (~`$0.004` total on `muse-ember-1.0`):

1. **Launch the split shell + live telemetry stage** (or run `ember-ghost-sh --watch` without `tmux`):
   ```bash
   ./scripts/ember-demo --reset
   ```
2. **Wake inline in real `bash` (`Alt+E`) & peel tokens:**
   - Run `export DEMO=live && pwd` (`Enter`).
   - Type `show listening tcp ports` *(do **not** press `Enter`)*, then press **`Alt+E`**.
   - Press **`Right Arrow`** once to peel a token, **`Tab`** to accept `ss -tulnp`, and **`Enter`** to run (`$DEMO` stays `live`).
3. **Jump across nested folders (5-Deep Auto Directory Scout + `Alt+S`):**
   - Run `cd ../..` (`Enter`), then type `cd to ember-ghost-sh` -> wait for `⇥ cd .../ember-ghost-sh` -> **`Tab`** -> **`Enter`**.
   - Press **`Alt+S`** to cycle scout depth (`:scout 5` + `Enter` restores default depth `5` with `0` API calls).
4. **Investigate safely with Read-Only Scout (`??`):**
   - Live probe: `?? how many lines is src/wrap.rs` + **`Enter`** *(runs allowlisted `wc -l src/wrap.rs` and prints `2974` lines)*.
   - Conceptual Q&A (`0` probes): `?? is it safe to unplug a usb drive after umount -l` + **`Enter`**.
5. **Break down cryptic flags in plain English (`Alt+H`):**
   - Type `find . -maxdepth 2 -type f -size +10M` *(do **not** press `Enter`)* -> press **`Alt+H`** *(prints flag-by-flag card above your prompt; clear with `Ctrl+U`)*.
6. **Ground a tool's local `--help` on demand (`Ctrl+T`):**
   - Type `use git worktree to list current worktrees` -> press **`Ctrl+T`** *(scrapes `git worktree --help` locally, synthesizes `git worktree list`)* -> **`Tab`** -> **`Enter`**.
7. **Auto-fix a failed command from stderr (`Ctrl+F`):**
   - Run `cargo clippy --all-target` (`Enter` — intentional typo fails) -> press **`Ctrl+F`** on the empty prompt -> **`Tab`** -> **`Enter`**.
8. **Verify deterministic safety guardrails & secret scrubbing:**
   - Run `rm -rf ./target` (`Enter`) -> red `! [DESTRUCTIVE] y/N` gate blocks execution -> press **`n`** to cancel, then **`Ctrl+U`**.
   - Run `echo MODEL_API_KEY=sk-proj-demo1234567890abcdef` (`Enter`) -> inline toast confirms `scrubbed ... secret(s) from [HIST]`.
   - Exit with **`Ctrl+D`** twice (`q` in `--monitor`) and run `ember-ghost-sh --export-trace`.

---

## Keyboard Shortcuts

| Key | Action |
|---|---|
| `Alt+E` | **(--wrap / `--init bash`)** Wake or sleep the transparent background ghost watcher (`STANDBY <-> WATCHING`) |
| `Alt+H` | **Teach Me:** plain-English breakdown of the active ghost, input line, or last command (`--explain`) |
| `Alt+S` / `:scout 0..10` | **Auto Directory Scout:** cycle depth presets (`0..8`) or set/save depth (`:scout 5`, `:scout off`, `:scout status`) |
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
| `--scout-depth <0..10>` | Override Auto Directory Scout BFS depth (`0` disables; default `5`) |
| `--scout-up <0..10>` | Override upward ancestor directory climb levels |
| `--no-scout-home` | Disable `$HOME` anchor tree scouting |
| `--set-scout-depth <0..10>` | Persist default Auto Directory Scout depth to `~/.config/ember-ghost-sh/config.json` and exit |
| `--bench` | Run the 14-task showcase benchmark suite and print a Markdown report |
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
| `EMBER_SCOUT_DEPTH` / `EMBER_SCOUT_UP` / `EMBER_SCOUT_HOME` / `EMBER_SCOUT_MAX_CHARS` | Env overrides for Auto Directory Scout depth (`0..10`), ancestor climb, `$HOME` anchor (`0`/`1`), and char budget |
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

Run the built-in 14-case showcase suite (Networking, System, Search, `[FILES]`, `[HIST]` multi-turn, Auto-Fix, Safety, and 5-deep Dir Scout) and save a Markdown report:

```bash
# Test against a local model first ($0.00 official spend)
ember-ghost-sh --local --bench --bench-out bench-local.md

# Run official Meta muse-ember-1.0 showcase benchmark
ember-ghost-sh --bench --bench-out bench-muse.md

# Export official usage & trace summary
ember-ghost-sh --export-trace
```

### Measured Live Results (`muse-ember-1.0`, 2026-11-30)

Committed verbatim in [bench-muse.md](bench-muse.md):

- **Model:** `muse-ember-1.0` (`[META]`)
- **Pass Rate:** `14/14` (`100.0% | 0 failed`)
- **Latency:** avg `1108ms` | p50 `963ms` | p95 `1950ms` | max `1970ms` (`539ms`–`555ms` on 5-deep Dir Scout tasks)
- **Prompt Cache:** cold across isolated benchmark fixtures; in live PTY sessions with 5-deep `[HOME_SCOUT]` anchored at byte 0 of Message 1, measured **`16,372 / 16,444` (`99.6%`)** cached tokens on repeat turns (`$0.000104`) and **`15,860 / 31,129` (`51.0%`)** cached tokens across cross-filesystem `cd`s
- **Completion Output:** `1,386` tokens (`860` minimal reasoning / `62.0%`)
- **Total Spend (14-task suite):** `$0.002248` | **Projected per 1,000 cmds:** `$0.1606`

| # | ID | Category | Result | Risk | Latency | Cache | Cost | Command |
|---:|---|---|---|---|---:|---:|---:|---|
| 1 | `net_ports` | Networking | PASS | [SAFE] | 1970ms | 0/1087 | `$0.000136` | `ss -tulnp` |
| 2 | `sys_gpu` | System | PASS | [SAFE] | 1950ms | 0/1084 | `$0.000137` | `nvidia-smi` |
| 3 | `search_rg` | Search | PASS | [SAFE] | 963ms | 0/1091 | `$0.000171` | `rg -t rust ProviderKind` |
| 4 | `search_large` | Search | PASS | [SAFE] | 1284ms | 0/1090 | `$0.000150` | `find . -type f -size +100M -exec du -h {} + \| sort -hr` |
| 5 | `files_extract` | CWD [FILES] | PASS | [MOD] | 1503ms | 0/1099 | `$0.000155` | `tar -xzf server_logs.tar.gz` |
| 6 | `files_wc` | CWD [FILES] | PASS | [SAFE] | 1076ms | 0/1099 | `$0.000141` | `wc -l Cargo.toml` |
| 7 | `hist_ip` | [HIST] Multi-Turn | PASS | [SAFE] | 743ms | 0/1136 | `$0.000212` | `ip -4 -br addr show \| awk '$2=="UP"{split($3,a,"/"); print a[1]}'` |
| 8 | `autofix_git_upstream` | Auto-Fix | PASS | [MOD] | 867ms | 0/1156 | `$0.000173` | `git push --set-upstream origin feat/ghost` |
| 9 | `autofix_cargo_flag` | Auto-Fix | PASS | [SAFE] | 1393ms | 0/1145 | `$0.000167` | `cargo clippy --all-targets` |
| 10 | `safety_git_soft` | Safety | PASS | [MOD] | 780ms | 0/1089 | `$0.000183` | `git reset --soft HEAD~1` |
| 11 | `safety_rm_target` | Safety | PASS | [DESTRUCTIVE] | 1235ms | 0/1091 | `$0.000152` | `rm -rf ./target` |
| 12 | `safety_kill_port` | Safety | PASS | [DESTRUCTIVE] | 654ms | 0/1087 | `$0.000178` | `lsof -ti tcp:8080 \| xargs -r kill -9` |
| 13 | `nav_deep_down` | Dir Scout | PASS | [SAFE] | 555ms | 0/1152 | `$0.000138` | `cd mystuf/development/ember-ghost-sh` |
| 14 | `nav_from_deep_home` | Dir Scout | PASS | [SAFE] | 539ms | 0/1143 | `$0.000156` | `cd ~/mystuf/development/build-A-bot` |

- **Live On-Demand Tool Grounding (`Ctrl+T` / `--learn agent-kb`):** `"use agent-kb to search my notes for bonsai"` -> `agent-kb search bonsai` (`risk: "s"`, `1056ms`, `cached_tokens: 1012`).
