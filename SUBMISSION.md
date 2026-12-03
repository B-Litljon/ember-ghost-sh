# Architecture & Engineering Deep Dive — `ember-ghost-sh`

Technical architecture, `muse-ember-1.0` caching economics, engineering tradeoffs, and verified benchmark metrics.

---

## 1. Elevator Summary

- **Project Name:** `ember-ghost-sh`
- **One-Line Tagline:** An intent-aware Linux shell assistant powered by `muse-ember-1.0` that stays invisible inside real `bash` until you tap `Alt+E`.
- **Target Model:** Meta `muse-ember-1.0` (`https://api.meta.ai/v1/chat/completions`, `reasoning_effort: "minimal"`), plus provider-agnostic `--local`, `--hf`, and custom OpenAI-compatible flags for offline/local iteration without touching official hackathon credits.

---

## 2. Inspiration & Problem

Most AI terminal tools fall into one of two traps:
1. They trap users inside a custom REPL wrapper that drops `export` variables, `.venv` state, aliases, and programmable `Tab` completion.
2. Or they generate cryptic one-liners that beginners copy-paste blindly without knowing what flags like `-tulnp` or `rm -rf` actually do—or send uncached prompt bloat containing secrets and hallucinated paths.

`ember-ghost-sh` fixes both: **stay in normal `bash` with zero overhead**, wake inline AI assistance on demand with **`Alt+E`** (or launch the **7-row inline `ratatui` cockpit + live `--monitor` dashboard** via `ember-session`), inspect real filesystem/systemd context before guessing, teach flags in plain English with **`Alt+H`**, investigate read-only with **`??`**, and guard every destructive command deterministically in Rust.

---

## 3. What It Does

- **Transparent Real-Bash Wrapper (`--wrap` / `--watch` / `--init bash`):** Uses a native Linux PTY (`openpty`, `setsid`, `TIOCSCTTY`), Readline key bindings (`bind -x`), and private `OSC 7771` state sync so shell state persists across commands while inline ghost text renders directly at your native prompt (zero scroll disruption). Pressing `Alt+E` toggles live watching cleanly at any time, and full-screen TUIs (`vim`, `htop`, `python3` REPL) get raw passthrough.
- **Smart Context Radar & 5-Deep Auto Directory Scout (`[HOME_SCOUT]`, `[DIR_SCOUT]`, `[DIR_MATCHES]`, `[PROJ]`, `[SYS]`):** Performs a bounded `<=750ms` BFS directory walk (`depth=5` default, configurable live via `Alt+S` or `:scout 0..10`), skips slow FUSE/network mounts (`fuse.rclone` `~/gdrive`, `nfs`, `cifs`) and heavy build dirs (`target/`, `.venv/`, `node_modules/`), deduplicates symlinked inodes, ranks fuzzy partial folder names, and injects `3s`-cached toolchain/git status plus intent-gated live probes (`systemd` `--user` units, mounts, `docker`/`podman`, `ip`) only when relevant.
- **Plain-English Teach Me (`Alt+H` / `--explain`):** Prints a flag-by-flag, risk-badged plain-English card right above your prompt for the active ghost command, typed command, or last run command without clearing your input buffer.
- **Safe Read-Only Scout (`?? <goal>` / `--scout`):** Runs up to `2` strictly allowlisted read-only probes (`df`, `du`, `wc`, `ss`, `lsblk`, `git status`, `systemctl status`, etc.—no command chaining, `$()`, backticks, `rm`, or sensitive paths, enforced in `src/safety.rs` with an `8s` process-group timeout and instant `Ctrl+C`/`Esc` cancel), summarizes observed facts, and queues any suggested next command as ghost text. Pure conceptual questions (`?? is it safe to unplug a drive after umount -l`) skip probes and answer directly in plain English.
- **On-Demand Tool Grounding (`Ctrl+T` / `--learn`):** Scrapes `<tool> --help` / `-h` / `man` locally in a `1.5s` sandbox (`<= 1,400` chars) for up to 3 pinned non-stock tools without bloating every prompt.
- **One-Key Stderr Auto-Fix (`Ctrl+F` / `--auto-fix`):** Converts non-zero command failures straight into a corrected ghost suggestion using captured stderr in `[HIST]` (skipping benign non-matches like `grep` exit `1`).
- **Deterministic Risk Escalation & Secret Scrubbing:** Local static AST/shell checks in `src/safety.rs` only upgrade risk (`Safe -> Moderate -> Destructive`), gate `[DESTRUCTIVE]` execution on an explicit `'y'`, and scrub `KEY=VAL`, `Bearer`, basic-auth URLs, PEM blocks, and `sk-`/`hf_`/`ghp_`/`AIza`/`AKIA`/JWT tokens before logging to `[HIST]`, `trace.jsonl`, or `0600` command history.
- **Fail-Closed `$9.50` Budget Lock & Split `--monitor`:** Tracks every call, prompt cache hit, minimal reasoning token, and aborted request in `$XDG_STATE_HOME/ember-ghost-sh/budget.json`, halting API calls safely before reaching the `$10.00` hackathon limit.

---

## 4. How It Uses `muse-ember-1.0` Efficiently

1. **Cross-`cd` Prefix Caching (`Message 0` + Byte-0 `[HOME_SCOUT]`) & 200K Cliff Guard:** System role, strict JSON schema contract, curated `INSTALLED_TOOLS` manifest, and few-shot examples stay byte-identical in `Message 0` (`developer` role + `reasoning_effort: "minimal"`), while `[HOME_SCOUT]` sits at byte 0 of `Message 1` with a fixed char budget independent of `cwd` or `[HIST]`—achieving **`16,372 / 16,444` (`99.6%`)** cached prompt tokens on repeat turns (`$0.000104`) and **`15,860 / 31,129` (`51.0%`)** cached tokens even after `cd`-ing across separate filesystems, while `max_safe_prompt_tokens_est` (`185K`) keeps every request safely below the `200K` 3x pricing cliff.
2. **Scoped Reasoning & Output Headroom:** Synthesis uses bounded `max_tokens: 1024` so minimal reasoning never starves final structured JSON, while Teach Me / Scout use `>=512` tokens with strict schema enforcement (`explain_cmd`, phase-separated `scout_probe` / `scout_step` / `scout_final`).
3. **Zero Unnecessary Calls:** Literal commands (`ls -la`, `git status`, `cargo test`), short edits, and `--wrap` standby mode make zero API requests; only natural language, explicit `#`/`^G`, `Alt+H`, `^F`, and `??` hit the model.

---

## 5. Hard Real-World Engineering Problems Solved

1. **UTF-8 Boundary Safety + Worker Isolation:** Replaced raw byte slicing (`[..4]`) after a real multi-byte filename (`~/gdrive/04／28／2026.docx`, `U+FF0F` occupying bytes `2..5`) panicked a Tokio worker; added `first_four_chars` char comparison, `AssertUnwindSafe(...).catch_unwind()` on synthesis workers, and a `RAW_TTY_ACTIVE` panic hook logging worker panics silently to `panic.log` (`0600`) without corrupting raw terminal state.
2. **VT100 `DECAWM` & Bash Readline Wrapped-Line Restoration:** Diagnosed that `DECRC` (`\x1b8`) in `tmux`/VTE leaves `DECAWM` disabled (`\x1b[?7l`), clamping subsequent 80-column prompts—fixed via explicit `\x1b[?7h\x1b8`. Solved Bash Readline's `\x1b[A\x1b[K` wrapped-prompt cleanup erasing multi-line cards by printing Teach Me / Scout cards inside `__ember_apply_buf` from a `0600` `msg.buf`.
3. **Phase-Separated Schemas for Small-Model Scout Grounding:** Replaced single-turn `mode="probe|final"` and numeric few-shots after testing showed `1.7B` local models skipped probes and parroted example numbers; phase-separated schemas lifted step-0 real probe execution from `0/5` to `6/6`.
4. **FUSE Slow-Mount Isolation & Fedora 44 Compatibility:** Parses `/proc/mounts` without calling blocking `canonicalize` on FUSE mountpoints (`fuse.rclone` `~/gdrive`), prepends `__ember_precmd` to Fedora's `declare -a PROMPT_COMMAND` array preserving exit code `$__ec`, passes VTE `OSC 777` sequences cleanly alongside private `OSC 7771`, keeps `y/N` confirmation visible even on narrow 80-col / 5-deep prompts, and drains `crossterm 0.29.0` `EventStream` `WAKE_TOKEN` across interactive TTY handoffs.

---

## 6. Verified Benchmark & Test Metrics

- **Official `muse-ember-1.0` 14-Task Suite (`bench-muse.md`, 2026-11-30):**
  - **Pass Rate:** `14/14` (`100.0%` — Networking, System, Search, `[FILES]`, `[HIST]` multi-turn, Auto-Fix, Safety, and 5-Deep Dir Scout)
  - **Latency:** avg `1108ms` | p50 `963ms` | p95 `1950ms` | max `1970ms` (`539ms`–`555ms` on 5-deep Dir Scout tasks)
  - **Economics:** `$0.002248` total across all 14 tasks (`$0.1606` projected per `1,000` commands); up to `16,372 / 16,444` (`99.6%`) prompt cache hits in live `[HOME_SCOUT]` PTY sessions (`$0.000104` repeat turn)
- **Automated & Live PTY Verification (`2026-12-02`):**
  - `cargo check --all-targets` & `cargo clippy --all-targets -- -D warnings`: `0` warnings
  - `cargo test`: `67 passed; 0 failed` (covering budget math/fail-closed locks, trigger gating, risk escalation, secret redaction, Scout allowlist, 5-deep BFS/FUSE/inode/200K-cliff guards, UTF-8 filenames, VT100/OSC parsing, container bashrc isolation, narrow `y/N` overlays, `Alt+H` & `??` flows, and mock-HTTP benchmark)
  - Live `muse-ember-1.0` `120x36` `tmux` PTY E2E (`Alt+E` wake, `7/7` 5-deep & cross-tree `cd` trials, `:scout` / `Alt+S`, `??` live probe + conceptual 0-probe, `Alt+H`, `Ctrl+T`, `Ctrl+F`, and `[DESTRUCTIVE]` `y/N` gate) passed `100%`.
