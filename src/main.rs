mod assist;
mod bench;
mod budget;
mod context;
mod monitor;
mod profiler;
mod prompt;
mod safety;
mod synthesizer;
mod tools;
mod wrap;

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use crossterm::cursor::{MoveTo, Show};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, Clear, ClearType};
use futures::StreamExt;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
    DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport,
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::budget::{
    read_budget_readonly, BudgetLedger, CallSample, PersistedBudget, DEFAULT_HARD_CAP_USD,
    HACKATHON_BUDGET_USD,
};
use crate::context::{
    cmd_may_mutate_dirs, gather_context_with_config, invalidate_context_cache,
    invalidate_dir_scout_cache, load_persisted_scout_config, logical_current_dir,
    next_scout_depth_preset, resolve_dir_scout_config, save_persisted_scout_config,
    DirScoutConfig, PersistedScoutConfig, DEFAULT_SCOUT_DEPTH, MAX_SCOUT_DEPTH,
};
use crate::monitor::format_u64_commas;
use crate::profiler::{current_git_branch, EnvProfile};
use crate::prompt::{
    build_dynamic_user_turn_full, build_static_prefix, GhostPrediction, RiskLevel, RollingHistory,
};
use crate::safety::{assess_command_risk, is_env_assign, split_shell_segments};
use crate::synthesizer::{
    spawn_debounce_worker, BackendConfig, CliOverrides, DebounceJob, OpenAiCompatSynthesizer,
    ProviderKind, SynthEvent,
};
use crate::tools::{
    detect_tool_in_input, fetch_tool_help, parse_learn_spec, ToolDoc, MAX_PINNED_TOOLS,
};

const COCKPIT_ROWS: u16 = 7;

#[derive(Debug, Default)]
struct ParsedCli {
    help: bool,
    export_trace: bool,
    monitor: bool,
    auto_fix: bool,
    bench: bool,
    bench_out: Option<PathBuf>,
    wrap: bool,
    watch: bool,
    init_shell: Option<String>,
    learn_tools: Vec<String>,
    oneshot_intent: Option<String>,
    explain_cmd: Option<String>,
    scout_goal: Option<String>,
    scout_depth: Option<usize>,
    scout_up: Option<usize>,
    no_scout_home: bool,
    set_scout_depth: Option<usize>,
    overrides: CliOverrides,
}

fn take_arg_value(
    flag: &str,
    inline: Option<&str>,
    iter: &mut impl Iterator<Item = String>,
) -> Result<String> {
    if let Some(val) = inline {
        if val.is_empty() {
            bail!("Flag {flag} requires a non-empty value (see --help)");
        }
        return Ok(val.to_string());
    }
    let val = iter
        .next()
        .ok_or_else(|| anyhow::anyhow!("Missing value after {flag} (see --help)"))?;
    if val.is_empty() {
        bail!("Flag {flag} requires a non-empty value (see --help)");
    }
    Ok(val)
}

fn parse_cli_args(args: impl Iterator<Item = String>) -> Result<ParsedCli> {
    let mut parsed = ParsedCli::default();
    let mut iter = args;

    while let Some(arg) = iter.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };

        match flag {
            "-h" | "--help" => parsed.help = true,
            "--export-trace" => parsed.export_trace = true,
            "--monitor" => parsed.monitor = true,
            "--auto-fix" => parsed.auto_fix = true,
            "--bench" => parsed.bench = true,
            "--wrap" => parsed.wrap = true,
            "--watch" => {
                parsed.watch = true;
                parsed.wrap = true;
            }
            "--init" => {
                parsed.init_shell = Some(take_arg_value("--init", inline, &mut iter)?);
            }
            "--bench-out" => {
                parsed.bench_out = Some(PathBuf::from(take_arg_value(
                    "--bench-out",
                    inline,
                    &mut iter,
                )?));
            }
            "--learn" => {
                parsed
                    .learn_tools
                    .push(take_arg_value("--learn", inline, &mut iter)?);
            }
            "--local" => parsed.overrides.provider = Some("local".to_string()),
            "--hf" => {
                parsed.overrides.provider = Some("hf".to_string());
                parsed.overrides.model = Some(take_arg_value("--hf", inline, &mut iter)?);
            }
            "--provider" => {
                parsed.overrides.provider = Some(take_arg_value("--provider", inline, &mut iter)?);
            }
            "--model" => {
                parsed.overrides.model = Some(take_arg_value("--model", inline, &mut iter)?);
            }
            "--api-url" => {
                parsed.overrides.api_url = Some(take_arg_value("--api-url", inline, &mut iter)?);
            }
            "--api-key" => {
                parsed.overrides.api_key = Some(take_arg_value("--api-key", inline, &mut iter)?);
            }
            "--synth" => {
                parsed.oneshot_intent = Some(take_arg_value("--synth", inline, &mut iter)?);
            }
            "--explain" => {
                parsed.explain_cmd = Some(take_arg_value("--explain", inline, &mut iter)?);
            }
            "--scout" => {
                parsed.scout_goal = Some(take_arg_value("--scout", inline, &mut iter)?);
            }
            "--scout-depth" => {
                let raw = take_arg_value("--scout-depth", inline, &mut iter)?;
                let val: usize = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid --scout-depth '{raw}' (expected 0..={MAX_SCOUT_DEPTH})"))?;
                parsed.scout_depth = Some(val.min(MAX_SCOUT_DEPTH));
            }
            "--scout-up" => {
                let raw = take_arg_value("--scout-up", inline, &mut iter)?;
                let val: usize = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid --scout-up '{raw}' (expected 0..={MAX_SCOUT_DEPTH})"))?;
                parsed.scout_up = Some(val.min(MAX_SCOUT_DEPTH));
            }
            "--no-scout-home" => parsed.no_scout_home = true,
            "--set-scout-depth" => {
                let raw = take_arg_value("--set-scout-depth", inline, &mut iter)?;
                let val: usize = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Invalid --set-scout-depth '{raw}' (expected 0..={MAX_SCOUT_DEPTH})"))?;
                parsed.set_scout_depth = Some(val.min(MAX_SCOUT_DEPTH));
            }
            other => bail!("Unknown argument '{other}'. Run with --help for usage."),
        }
    }

    Ok(parsed)
}

fn print_help() {
    println!(
        "ember-ghost-sh — Intent-aware ghost-text shell\n\n\
         USAGE:\n\
           ember-ghost-sh [OPTIONS]\n\n\
         OPTIONS:\n\
           --local                 Use local OpenAI-compatible server (default http://127.0.0.1:8015)\n\
           --hf <repo/model>       Use Hugging Face Router (https://router.huggingface.co/v1)\n\
           --provider <kind>       Explicit provider: meta | local | hf | openai\n\
           --model <id>            Override model ID (e.g., lfm3-vl-2b, Qwen/Qwen2.5-Coder-1.5B-Instruct)\n\
           --api-url <url>         Override base or full /chat/completions endpoint URL\n\
           --api-key <key>         Override API key (prefer MODEL_API_KEY or ~/.config/ember-ghost-sh/meta_api_key)\n\
           --synth \"<intent>\"      Synthesize one command headlessly as JSON and exit\n\
           --explain \"<cmd>\"       Explain a command in plain English as JSON and exit\n\
           --scout \"<goal>\"        Run safe read-only Scout workflow headlessly as JSON and exit\n\
           --scout-depth <N>       Auto directory scout search depth (0..=10, default 5; 0=off)\n\
           --scout-up <N>          Auto directory scout ancestor climb range (0..=10, default=depth)\n\
           --no-scout-home         Disable $HOME anchor directory scouting for navigation\n\
           --set-scout-depth <N>   Save default auto-scout depth to config.json and exit\n\
           --learn <tool>          Pre-pin local --help/-h/man docs for <tool> (repeatable)\n\
           --auto-fix              Automatically synthesize a fix when a command exits non-zero (also ^F / Alt+F)\n\
           --wrap                  Run inside transparent real bash PTY wrapper (Alt+E toggles live ghost)\n\
           --watch                 Start --wrap with live ghost watching enabled immediately\n\
           --init <shell>          Print shell hotkey integration snippet (supported: bash)\n\
           --bench                 Run 14-task showcase benchmark suite and print Markdown report\n\
           --bench-out <path>      Save Markdown benchmark report to <path> when running --bench\n\
           --monitor               Open live full-screen token & budget usage monitor\n\
           --export-trace          Print cumulative token/spend summary and exit\n\
           -h, --help              Show this help message"
    );
}

#[derive(Debug, Clone)]
pub(crate) struct PendingConfirm {
    pub cmd: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub(crate) struct FailedCommand {
    pub cmd: String,
    pub exit_code: i32,
}

struct App {
    profile: EnvProfile,
    cwd: PathBuf,
    git_branch: Option<String>,
    scout_cfg: DirScoutConfig,
    input: String,
    cursor: usize,
    seq: u64,
    in_flight: bool,
    offline_mode: bool,
    provider: ProviderKind,
    circuit_lock_reason: Option<String>,
    suppress_auto_synth: bool,
    peeling_tokens: bool,
    ghost: Option<GhostPrediction>,
    pending_confirm: Option<PendingConfirm>,
    accepted_ghost_risk: Option<(String, RiskLevel)>,
    last_failed: Option<FailedCommand>,
    auto_fix_on_error: bool,
    allow_empty_input_ghost: bool,
    status_note: Option<(String, bool)>,
    running_cmd: Option<String>,
    explaining: bool,
    scouting: bool,
    last_intent: Option<String>,
    history: RollingHistory,
    cmd_history: Vec<String>,
    history_path: Option<PathBuf>,
    history_idx: Option<usize>,
    history_draft: Option<String>,
    pinned_tools: VecDeque<ToolDoc>,
    tool_doc_cache: HashMap<String, ToolDoc>,
    budget: PersistedBudget,
    debounced_skips: u64,
    last_sample: Option<CallSample>,
    model_name: String,
    job_tx: Option<watch::Sender<Option<DebounceJob>>>,
    synthesizer: Option<OpenAiCompatSynthesizer>,
    ledger: Option<BudgetLedger>,
}

impl App {
    fn can_dispatch_ai(&self) -> bool {
        !self.offline_mode && self.circuit_lock_reason.is_none() && self.job_tx.is_some()
    }

    fn pinned_tools_vec(&self) -> Vec<ToolDoc> {
        self.pinned_tools.iter().cloned().collect()
    }

    fn pin_tool_doc(&mut self, doc: ToolDoc) {
        self.tool_doc_cache.insert(doc.key.clone(), doc.clone());
        self.pinned_tools.retain(|d| d.key != doc.key);
        self.pinned_tools.push_back(doc);
        while self.pinned_tools.len() > MAX_PINNED_TOOLS {
            self.pinned_tools.pop_front();
        }
    }

    fn push_cmd_history(&mut self, line: String) {
        if self.cmd_history.last().is_some_and(|prev| prev == &line) {
            return;
        }
        self.cmd_history.push(line.clone());
        if let Some(path) = &self.history_path {
            let _ = budget::append_cmd_history(path, &line);
        }
    }

    fn on_input_mutated(&mut self, immediate: bool) {
        self.accepted_ghost_risk = None;
        self.allow_empty_input_ghost = false;
        let next_intent = if self.can_dispatch_ai() {
            self.profile.should_synthesize_in(&self.input, &self.cwd)
        } else {
            None
        };

        if !immediate
            && next_intent.is_some()
            && next_intent == self.last_intent
            && (self.in_flight || self.ghost.is_some())
        {
            return;
        }

        self.seq = self.seq.wrapping_add(1);
        self.ghost = None;
        self.status_note = None;
        self.in_flight = false;
        self.suppress_auto_synth = false;
        self.peeling_tokens = false;
        self.last_intent = next_intent.clone();

        if !self.can_dispatch_ai() {
            return;
        }

        if let Some(tx) = &self.job_tx {
            if let Some(intent) = next_intent {
                let _ = tx.send(Some(DebounceJob {
                    seq: self.seq,
                    immediate,
                    cwd: self.cwd.clone(),
                    git_branch: self.git_branch.clone(),
                    scout_cfg: self.scout_cfg,
                    tool_docs: self.pinned_tools_vec(),
                    history: self.history.clone(),
                    intent,
                }));
            } else {
                let _ = tx.send(None);
            }
        }
    }

    fn force_synthesize_now(&mut self) {
        self.accepted_ghost_risk = None;
        self.allow_empty_input_ghost = false;
        if self.input.trim().is_empty() || !self.can_dispatch_ai() {
            return;
        }
        let intent = self
            .input
            .trim()
            .trim_start_matches(['#', '?'])
            .trim()
            .to_string();
        if intent.len() < 3 {
            return;
        }

        self.seq = self.seq.wrapping_add(1);
        self.ghost = None;
        self.status_note = None;
        self.in_flight = false;
        self.suppress_auto_synth = false;
        self.peeling_tokens = false;
        self.last_intent = Some(intent.clone());

        if let Some(tx) = &self.job_tx {
            let _ = tx.send(Some(DebounceJob {
                seq: self.seq,
                immediate: true,
                cwd: self.cwd.clone(),
                git_branch: self.git_branch.clone(),
                scout_cfg: self.scout_cfg,
                tool_docs: self.pinned_tools_vec(),
                history: self.history.clone(),
                intent,
            }));
        }
    }

    fn trigger_autofix(&mut self) -> bool {
        if !self.can_dispatch_ai() {
            self.status_note = Some((
                "Auto-fix unavailable in offline/locked mode".to_string(),
                true,
            ));
            return false;
        }
        let Some(failed) = self.last_failed.clone() else {
            self.status_note = Some(("No failed command to fix".to_string(), false));
            return false;
        };

        let intent = build_autofix_intent(&failed);
        self.seq = self.seq.wrapping_add(1);
        self.ghost = None;
        self.in_flight = false;
        self.peeling_tokens = false;
        self.accepted_ghost_risk = None;
        self.suppress_auto_synth = false;
        self.allow_empty_input_ghost = true;
        self.last_intent = Some(intent.clone());
        self.status_note = Some((
            format!("Synthesizing fix for failed command (exit {})...", failed.exit_code),
            false,
        ));

        if let Some(tx) = &self.job_tx {
            let _ = tx.send(Some(DebounceJob {
                seq: self.seq,
                immediate: true,
                cwd: self.cwd.clone(),
                git_branch: self.git_branch.clone(),
                scout_cfg: self.scout_cfg,
                tool_docs: self.pinned_tools_vec(),
                history: self.history.clone(),
                intent,
            }));
        }
        true
    }

    fn cancel_inflight(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.in_flight = false;
        self.last_intent = None;
        self.accepted_ghost_risk = None;
        self.allow_empty_input_ghost = false;
        if let Some(tx) = &self.job_tx {
            let _ = tx.send(None);
        }
    }

    fn accept_full_ghost(&mut self) -> bool {
        let Some(ghost) = self.ghost.take() else {
            return false;
        };
        if ghost.cmd.is_empty() {
            return false;
        }
        let risk = ghost.risk;
        self.cancel_inflight();
        if self.peeling_tokens && !self.input.is_empty() {
            self.input.push(' ');
            self.input.push_str(ghost.cmd.trim_start());
        } else {
            self.input = ghost.cmd;
        }
        self.cursor = self.input.chars().count();
        self.suppress_auto_synth = true;
        self.peeling_tokens = false;
        self.allow_empty_input_ghost = false;
        self.accepted_ghost_risk = Some((self.input.clone(), risk));
        true
    }

    fn accept_next_ghost_token(&mut self) -> bool {
        let Some(mut ghost) = self.ghost.take() else {
            return false;
        };
        let trimmed = ghost.cmd.trim_start();
        if trimmed.is_empty() {
            return false;
        }

        let (tok, rest) = match trimmed.find(char::is_whitespace) {
            Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
            None => (trimmed, ""),
        };

        let risk = ghost.risk;
        self.cancel_inflight();
        if !self.peeling_tokens {
            self.input = tok.to_string();
            self.peeling_tokens = true;
        } else {
            if !self.input.ends_with(' ') {
                self.input.push(' ');
            }
            self.input.push_str(tok);
        }
        self.cursor = self.input.chars().count();
        self.suppress_auto_synth = true;
        self.allow_empty_input_ghost = false;

        if !rest.is_empty() {
            ghost.cmd = rest.to_string();
            self.ghost = Some(ghost);
        } else {
            self.peeling_tokens = false;
            self.accepted_ghost_risk = Some((self.input.clone(), risk));
        }
        true
    }
}

pub(crate) fn is_actionable_failure(cmd: &str, exit_code: i32, interrupted: bool, stderr: &str) -> bool {
    if exit_code == 0 || interrupted || matches!(exit_code, 130 | 137) {
        return false;
    }
    if exit_code == 1 && stderr.trim().is_empty() {
        if let Some(seg) = split_shell_segments(cmd).first() {
            if let Some(first_word) = seg.iter().find(|w| !is_env_assign(w)) {
                let base = Path::new(first_word)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(first_word);
                if matches!(
                    base,
                    "grep" | "rg" | "diff" | "cmp" | "test" | "[" | "pgrep" | "false"
                ) {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn build_autofix_intent(failed: &FailedCommand) -> String {
    let flat = failed.cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let cmd_short = truncate_chars_ellipsis(&flat, 120);
    format!(
        "Fix the failed command `{cmd_short}` (exit {}) using the error details in [HIST]",
        failed.exit_code
    )
}

fn persist_scout_cfg(cfg: DirScoutConfig) -> Result<PathBuf> {
    let existing = load_persisted_scout_config().ok().flatten();
    let persisted = PersistedScoutConfig {
        dir_scout_depth: cfg.depth,
        dir_scout_up: Some(cfg.up),
        dir_scout_home: cfg.include_home,
        dir_scout_max_chars: existing.and_then(|e| e.dir_scout_max_chars),
    };
    save_persisted_scout_config(&persisted)
}

pub(crate) fn cycle_scout_depth_and_save(cfg: &mut DirScoutConfig) -> String {
    let next = next_scout_depth_preset(cfg.depth);
    cfg.depth = next;
    cfg.up = next;
    invalidate_dir_scout_cache();
    let home_lbl = if cfg.include_home { "on" } else { "off" };
    match persist_scout_cfg(*cfg) {
        Ok(_) if next == 0 => "scout OFF (Alt+S to re-enable) — saved".to_string(),
        Ok(_) => format!("scout d{next} (up{next}, home={home_lbl}) — saved"),
        Err(_) => format!("scout d{next} (up{next}, home={home_lbl})"),
    }
}

pub(crate) fn apply_inline_scout_command(
    line: &str,
    cfg: &mut DirScoutConfig,
) -> std::result::Result<String, String> {
    apply_inline_scout_command_with(line, cfg, |c| persist_scout_cfg(c).is_ok())
}

fn apply_inline_scout_command_with(
    line: &str,
    cfg: &mut DirScoutConfig,
    save_fn: impl FnOnce(DirScoutConfig) -> bool,
) -> std::result::Result<String, String> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let usage = || {
        format!(
            "Usage: :scout [0..={MAX_SCOUT_DEPTH}|on|off] [up] | :scout home on|off"
        )
    };
    if tokens.len() > 3 {
        return Err(usage());
    }
    if tokens.len() == 1 || (tokens.len() == 2 && tokens[1].eq_ignore_ascii_case("status")) {
        let est_tok = cfg.max_chars / 3;
        let home_lbl = if cfg.include_home { "on" } else { "off" };
        return Ok(format!(
            "scout d{} (up{}, home={home_lbl}, ~{}k tok cap) | :scout <0..{MAX_SCOUT_DEPTH}>",
            cfg.depth,
            cfg.up,
            est_tok / 1000
        ));
    }

    if tokens.len() == 3 && tokens[1].eq_ignore_ascii_case("home") {
        let val = match tokens[2].to_ascii_lowercase().as_str() {
            "on" | "1" | "true" | "yes" => true,
            "off" | "0" | "false" | "no" => false,
            _ => return Err("Usage: :scout home on|off".to_string()),
        };
        cfg.include_home = val;
        invalidate_dir_scout_cache();
        let home_lbl = if val { "on" } else { "off" };
        let suffix = if save_fn(*cfg) { " — saved" } else { "" };
        return Ok(format!(
            "scout d{} (up{}, home={home_lbl}){suffix}",
            cfg.depth, cfg.up
        ));
    }

    if tokens.len() == 2 && tokens[1].eq_ignore_ascii_case("off") {
        cfg.depth = 0;
        cfg.up = 0;
        invalidate_dir_scout_cache();
        let suffix = if save_fn(*cfg) { " — saved" } else { "" };
        return Ok(format!("scout OFF{suffix}"));
    }

    if tokens.len() == 2 && tokens[1].eq_ignore_ascii_case("on") {
        if cfg.depth == 0 {
            cfg.depth = DEFAULT_SCOUT_DEPTH;
            cfg.up = DEFAULT_SCOUT_DEPTH;
        }
        invalidate_dir_scout_cache();
        let home_lbl = if cfg.include_home { "on" } else { "off" };
        let suffix = if save_fn(*cfg) { " — saved" } else { "" };
        return Ok(format!(
            "scout d{} (up{}, home={home_lbl}){suffix}",
            cfg.depth, cfg.up
        ));
    }

    let down: usize = tokens[1].parse().map_err(|_| usage())?;
    if down > MAX_SCOUT_DEPTH {
        return Err(format!("Scout depth must be 0..={MAX_SCOUT_DEPTH}"));
    }
    let up = if let Some(raw_up) = tokens.get(2) {
        let parsed: usize = raw_up
            .parse()
            .map_err(|_| format!("Scout up must be 0..={MAX_SCOUT_DEPTH}"))?;
        if parsed > MAX_SCOUT_DEPTH {
            return Err(format!("Scout up must be 0..={MAX_SCOUT_DEPTH}"));
        }
        parsed
    } else {
        down
    };

    cfg.depth = down;
    cfg.up = up;
    invalidate_dir_scout_cache();
    let home_lbl = if cfg.include_home { "on" } else { "off" };
    let suffix = if save_fn(*cfg) { " — saved" } else { "" };
    if down == 0 {
        Ok(format!("scout OFF{suffix}"))
    } else {
        Ok(format!(
            "scout d{down} (up{up}, home={home_lbl}){suffix}"
        ))
    }
}

pub(crate) static RAW_TTY_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_ONCE: Once = Once::new();

fn panic_log_state_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("state"))
        })?;
    Some(base.join("ember-ghost-sh").join("panic.log"))
}

fn append_worker_panic_log(info: &std::panic::PanicHookInfo<'_>) {
    let Some(path) = panic_log_state_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let loc = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "unknown".to_string());
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(path) {
        let _ = writeln!(f, "[{secs}] worker panic at {loc}");
    }
}

fn install_raw_tty_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !RAW_TTY_ACTIVE.load(Ordering::Relaxed) {
                prev(info);
                return;
            }
            if std::thread::current()
                .name()
                .is_some_and(|n| n.starts_with("tokio-rt-worker"))
            {
                append_worker_panic_log(info);
                return;
            }
            let _ = disable_raw_mode();
            let _ = io::stderr().write_all(b"\x1b[?7h\x1b[0m\r\n");
            let _ = io::stderr().flush();
            RAW_TTY_ACTIVE.store(false, Ordering::Relaxed);
            prev(info);
        }));
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    install_raw_tty_panic_hook();
    let cli = parse_cli_args(env::args().skip(1))?;
    if cli.help {
        print_help();
        return Ok(());
    }

    if let Some(shell) = cli.init_shell.as_deref() {
        if cli.overrides.api_key.is_some() {
            bail!(
                "Do not pass --api-key with --init; store keys in ~/.config/ember-ghost-sh/meta_api_key or environment variables"
            );
        }
        wrap::print_init_script(
            shell,
            &cli.overrides,
            cli.auto_fix,
            &cli.learn_tools,
            cli.scout_depth,
            cli.scout_up,
            cli.no_scout_home,
        )?;
        return Ok(());
    }

    if let Some(depth) = cli.set_scout_depth {
        let clamped = depth.min(MAX_SCOUT_DEPTH);
        let existing = load_persisted_scout_config().ok().flatten();
        let persisted = PersistedScoutConfig {
            dir_scout_depth: clamped,
            dir_scout_up: Some(cli.scout_up.unwrap_or(clamped).min(MAX_SCOUT_DEPTH)),
            dir_scout_home: existing.as_ref().map_or(!cli.no_scout_home, |e| {
                if cli.no_scout_home {
                    false
                } else {
                    e.dir_scout_home
                }
            }),
            dir_scout_max_chars: existing.and_then(|e| e.dir_scout_max_chars),
        };
        let path = save_persisted_scout_config(&persisted)?;
        println!(
            "Saved auto-scout config to {}: depth={}, up={}, home={}",
            path.display(),
            persisted.dir_scout_depth,
            persisted.dir_scout_up.unwrap_or(persisted.dir_scout_depth),
            persisted.dir_scout_home
        );
        return Ok(());
    }

    let mut cfg = BackendConfig::from_cli_and_env(&cli.overrides)?;
    let (scout_cfg, scout_warn) = resolve_dir_scout_config(
        cli.scout_depth,
        cli.scout_up,
        cli.no_scout_home,
        cfg.provider,
    );
    if let Some(ref w) = scout_warn {
        eprintln!("Warning: {w}");
    }

    if cli.export_trace {
        let (ledger, state) = BudgetLedger::open_for_mode(cfg.provider.is_hackathon_muse())?;
        if ledger.is_hackathon_mode() {
            println!(
                "{}",
                state.format_submission_summary(ledger.path(), ledger.trace_path())
            );
        } else {
            println!(
                "{}",
                state.format_summary_for_model(
                    "ember-ghost-sh — Local / External Usage Trace",
                    &cfg.model,
                    false,
                    ledger.path(),
                    ledger.trace_path()
                )
            );
        }
        return Ok(());
    }

    if cli.monitor {
        return monitor::run_monitor(cfg.provider.is_hackathon_muse(), cfg.model).await;
    }

    cfg.discover_model_if_needed().await;

    let profile = EnvProfile::gather();
    let static_prefix = build_static_prefix(&profile);

    let mut initial_docs: VecDeque<ToolDoc> = VecDeque::new();
    let mut initial_cache: HashMap<String, ToolDoc> = HashMap::new();
    for raw_tool in &cli.learn_tools {
        let target = parse_learn_spec(raw_tool)?;
        let doc = fetch_tool_help(&target).await?;
        initial_cache.insert(doc.key.clone(), doc.clone());
        initial_docs.retain(|d| d.key != doc.key);
        initial_docs.push_back(doc);
        while initial_docs.len() > MAX_PINNED_TOOLS {
            initial_docs.pop_front();
        }
    }

    if let Some(intent) = cli.oneshot_intent {
        let endpoint = cfg.endpoint.clone();
        let synthesizer = OpenAiCompatSynthesizer::new(cfg, static_prefix)?;
        let (ledger, _) =
            BudgetLedger::open_for_mode(synthesizer.provider_kind().is_hackathon_muse())?;
        ledger.check_allowance()?;

        let cwd = logical_current_dir()?;
        let git_branch = current_git_branch(&cwd);
        let radar = gather_context_with_config(&cwd, &intent, scout_cfg).await;
        let pinned_slice: Vec<ToolDoc> = initial_docs.iter().cloned().collect();
        let history = RollingHistory::default();
        let user_turn = build_dynamic_user_turn_full(
            &cwd,
            git_branch.as_deref(),
            &radar.files_entries,
            radar.project_summary.as_deref(),
            radar.sys_probes.as_deref(),
            radar.dir_scout.as_deref(),
            radar.home_scout.as_deref(),
            radar.dir_matches.as_deref(),
            &pinned_slice,
            &history,
            &intent,
        );
        let cancel = CancellationToken::new();
        let (prediction, sample) = synthesizer.predict(&user_turn, &cancel).await?;

        ledger.record_sample(sample, synthesizer.model_name(), &intent, &prediction.cmd)?;

        let learned: Vec<&str> = pinned_slice.iter().map(|d| d.key.as_str()).collect();
        let mut out = json!({
            "provider": synthesizer.provider_kind().as_badge_str(),
            "model": synthesizer.model_name(),
            "endpoint": endpoint,
            "cmd": prediction.cmd,
            "risk": prediction.risk,
            "why": prediction.why,
            "latency_ms": sample.latency_ms,
            "prompt_tokens": sample.prompt_tokens,
            "cached_tokens": sample.cached_tokens,
            "completion_tokens": sample.completion_tokens,
            "reasoning_tokens": sample.reasoning_tokens,
            "cost_usd": sample.cost_usd,
            "ledger_path": ledger.path().display().to_string(),
        });
        if !learned.is_empty() {
            out["learned_tools"] = json!(learned);
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if let Some(cmd_to_explain) = cli.explain_cmd {
        let endpoint = cfg.endpoint.clone();
        let synthesizer = OpenAiCompatSynthesizer::new(cfg, static_prefix)?;
        let (ledger, _) =
            BudgetLedger::open_for_mode(synthesizer.provider_kind().is_hackathon_muse())?;
        let cancel = CancellationToken::new();
        let (card, sample) =
            assist::explain_command(&synthesizer, &ledger, &cmd_to_explain, &cancel).await?;
        let out = json!({
            "provider": synthesizer.provider_kind().as_badge_str(),
            "model": synthesizer.model_name(),
            "endpoint": endpoint,
            "cmd": card.cmd,
            "risk": card.risk,
            "summary": card.summary,
            "parts": card.parts,
            "tip": card.tip,
            "latency_ms": sample.latency_ms,
            "prompt_tokens": sample.prompt_tokens,
            "cached_tokens": sample.cached_tokens,
            "completion_tokens": sample.completion_tokens,
            "reasoning_tokens": sample.reasoning_tokens,
            "cost_usd": sample.cost_usd,
            "ledger_path": ledger.path().display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if let Some(goal) = cli.scout_goal {
        let endpoint = cfg.endpoint.clone();
        let synthesizer = OpenAiCompatSynthesizer::new(cfg, static_prefix)?;
        let (ledger, _) =
            BudgetLedger::open_for_mode(synthesizer.provider_kind().is_hackathon_muse())?;
        let cwd = logical_current_dir()?;
        let git_branch = current_git_branch(&cwd);
        let pinned_slice: Vec<ToolDoc> = initial_docs.iter().cloned().collect();
        let mut history = RollingHistory::default();
        let cancel = CancellationToken::new();
        let outcome = assist::run_scout(
            &synthesizer,
            &ledger,
            &cwd,
            git_branch.as_deref(),
            scout_cfg,
            &pinned_slice,
            &mut history,
            &goal,
            &cancel,
            None,
        )
        .await?;
        let out = json!({
            "provider": synthesizer.provider_kind().as_badge_str(),
            "model": synthesizer.model_name(),
            "endpoint": endpoint,
            "goal": outcome.goal,
            "finding": outcome.finding,
            "steps_run": outcome.steps_run,
            "probes_ran": outcome.probes_ran,
            "stopped_for_approval": outcome.stopped_for_approval,
            "suggestion": outcome.suggestion,
            "total_latency_ms": outcome.total_latency_ms,
            "total_prompt_tokens": outcome.total_prompt_tokens,
            "total_cached_tokens": outcome.total_cached_tokens,
            "total_completion_tokens": outcome.total_completion_tokens,
            "total_cost_usd": outcome.total_cost_usd,
            "ledger_path": ledger.path().display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if cli.bench {
        let synthesizer = OpenAiCompatSynthesizer::new(cfg, static_prefix)?;
        let (ledger, _) =
            BudgetLedger::open_for_mode(synthesizer.provider_kind().is_hackathon_muse())?;
        bench::run_bench(&synthesizer, &ledger, cli.bench_out.as_deref()).await?;
        return Ok(());
    }

    if cli.wrap {
        return wrap::run_wrap(
            cfg,
            profile,
            static_prefix,
            scout_cfg,
            initial_docs,
            initial_cache,
            cli.watch,
            cli.auto_fix,
        )
        .await;
    }

    let provider = cfg.provider;
    let synthesizer = OpenAiCompatSynthesizer::new(cfg, static_prefix)?;
    let offline_mode = !synthesizer.is_configured();
    let model_name = synthesizer.model_name().to_string();

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SynthEvent>();

    let (budget, circuit_lock_reason, job_tx, app_synth, app_ledger) =
        match BudgetLedger::open_for_mode(provider.is_hackathon_muse()) {
            Ok((ledger, initial)) => {
                let mut lock_reason = None;
                if ledger.is_hackathon_mode() && initial.would_exceed(ledger.hard_cap_usd()) {
                    lock_reason = Some(format!(
                        "Budget cap reached (${:.5} / ${:.2})",
                        initial.effective_spend_usd(),
                        ledger.hard_cap_usd()
                    ));
                }
                let (tx, rx) = watch::channel::<Option<DebounceJob>>(None);
                spawn_debounce_worker(synthesizer.clone(), ledger.clone(), rx, event_tx);
                (
                    initial,
                    lock_reason,
                    Some(tx),
                    Some(synthesizer),
                    Some(ledger),
                )
            }
            Err(err) => (
                PersistedBudget::fresh(DEFAULT_HARD_CAP_USD),
                Some(err.to_string()),
                None,
                None,
                None,
            ),
        };

    let cwd = logical_current_dir()?;
    let git_branch = current_git_branch(&cwd);
    let history_path = budget::history_file_path().ok();
    let cmd_history = history_path
        .as_deref()
        .map(|p| budget::load_cmd_history(p, 1000))
        .unwrap_or_default();

    let mut app = App {
        profile,
        cwd,
        git_branch,
        scout_cfg,
        input: String::new(),
        cursor: 0,
        seq: 0,
        in_flight: false,
        offline_mode,
        provider,
        circuit_lock_reason,
        suppress_auto_synth: false,
        peeling_tokens: false,
        ghost: None,
        pending_confirm: None,
        accepted_ghost_risk: None,
        last_failed: None,
        auto_fix_on_error: cli.auto_fix,
        allow_empty_input_ghost: false,
        status_note: None,
        running_cmd: None,
        explaining: false,
        scouting: false,
        last_intent: None,
        history: RollingHistory::default(),
        cmd_history,
        history_path,
        history_idx: None,
        history_draft: None,
        pinned_tools: initial_docs,
        tool_doc_cache: initial_cache,
        budget,
        debounced_skips: 0,
        last_sample: None,
        model_name,
        job_tx,
        synthesizer: app_synth,
        ledger: app_ledger,
    };

    let mut terminal = ratatui::try_init_with_options(TerminalOptions {
        viewport: Viewport::Inline(COCKPIT_ROWS),
    })?;
    RAW_TTY_ACTIVE.store(true, Ordering::Relaxed);

    let run_res = event_loop(&mut terminal, &mut app, &mut event_rx).await;
    let _ = ratatui::try_restore();
    RAW_TTY_ACTIVE.store(false, Ordering::Relaxed);
    run_res
}

enum KeyAction {
    Continue,
    Quit,
    ClearScreen,
    LearnTool,
    ExplainCommand,
    RunScout(String),
    RunCommand(String),
}

async fn next_terminal_event(reader: &mut Option<EventStream>) -> Option<io::Result<Event>> {
    match reader.as_mut() {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    event_rx: &mut mpsc::UnboundedReceiver<SynthEvent>,
) -> Result<()> {
    let mut reader: Option<EventStream> = Some(EventStream::new());

    loop {
        terminal.draw(|frame| render_cockpit(frame, app))?;

        tokio::select! {
            Some(synth_ev) = event_rx.recv() => {
                match synth_ev {
                    SynthEvent::Started { seq } if seq == app.seq => {
                        app.in_flight = true;
                    }
                    SynthEvent::DebouncedSkip => {
                        app.debounced_skips += 1;
                    }
                    SynthEvent::AbortedInFlight { budget } => {
                        app.in_flight = false;
                        app.budget = budget;
                    }
                    SynthEvent::BudgetUpdated { budget, sample } => {
                        app.last_sample = Some(sample);
                        app.budget = budget;
                    }
                    SynthEvent::CircuitTripped { message } => {
                        app.in_flight = false;
                        app.ghost = None;
                        app.circuit_lock_reason = Some(message);
                    }
                    SynthEvent::Ready { seq, prediction, sample, budget } => {
                        app.last_sample = Some(sample);
                        app.budget = budget;
                        if seq == app.seq
                            && !app.suppress_auto_synth
                            && (!app.input.is_empty() || app.allow_empty_input_ghost)
                        {
                            app.in_flight = false;
                            if app.allow_empty_input_ghost {
                                app.status_note = None;
                            }
                            if !prediction.cmd.is_empty() {
                                app.ghost = Some(prediction);
                            }
                        }
                    }
                    SynthEvent::Error { seq, message } if seq == app.seq => {
                        app.in_flight = false;
                        app.status_note = Some((message, true));
                    }
                    _ => {}
                }
            }

            Some(Ok(ev)) = next_terminal_event(&mut reader) => {
                match ev {
                    Event::Resize(_, _) => {}
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        match handle_key(app, key) {
                            KeyAction::Continue => {}
                            KeyAction::Quit => break,
                            KeyAction::ClearScreen => {
                                drop(reader.take());
                                tokio::time::sleep(Duration::from_millis(5)).await;
                                let _ = crossterm::event::poll(Duration::ZERO);
                                execute!(io::stdout(), Clear(ClearType::All), MoveTo(0, 0))?;
                                let _ = io::stdout().flush();
                                *terminal = Terminal::with_options(
                                    CrosstermBackend::new(io::stdout()),
                                    TerminalOptions {
                                        viewport: Viewport::Inline(COCKPIT_ROWS),
                                    },
                                )?;
                                reader = Some(EventStream::new());
                            }
                            KeyAction::LearnTool => {
                                match detect_tool_in_input(&app.input, app.cursor, &app.profile) {
                                    None => {
                                        app.status_note = Some((
                                            "Type a tool name (e.g. `ffmpeg` or `use agent-kb ...`) then press ^T / Alt+L"
                                                .to_string(),
                                            false,
                                        ));
                                    }
                                    Some(target) => {
                                        let cache_key = match &target.subcommand {
                                            Some(sub) => format!("{} {sub}", target.tool),
                                            None => target.tool.clone(),
                                        };
                                        let doc_res = if let Some(cached) =
                                            app.tool_doc_cache.get(&cache_key).cloned()
                                        {
                                            Ok(cached)
                                        } else {
                                            app.status_note = Some((
                                                format!("Inspecting '{cache_key}' help..."),
                                                false,
                                            ));
                                            terminal.draw(|frame| render_cockpit(frame, app))?;
                                            fetch_tool_help(&target).await
                                        };
                                        match doc_res {
                                            Ok(doc) => {
                                                let key = doc.key.clone();
                                                let len = doc.summary.len();
                                                let source = doc.source;
                                                app.pin_tool_doc(doc);
                                                if app.input.split_whitespace().count() >= 3
                                                    && app.can_dispatch_ai()
                                                {
                                                    app.force_synthesize_now();
                                                }
                                                app.status_note = Some((
                                                    format!(
                                                        "Learned '{key}' ({len} chars via {source}) — Alt+X clears"
                                                    ),
                                                    false,
                                                ));
                                            }
                                            Err(err) => {
                                                app.status_note = Some((err.to_string(), true));
                                            }
                                        }
                                    }
                                }
                            }
                            KeyAction::ExplainCommand => {
                                handle_explain_action(terminal, app, &mut reader).await?;
                            }
                            KeyAction::RunScout(goal) => {
                                handle_scout_action(terminal, app, &mut reader, &goal).await?;
                            }
                            KeyAction::RunCommand(cmd_line) => {
                                if needs_interactive_tty(&cmd_line) {
                                    execute_interactive(terminal, app, &mut reader, &cmd_line)
                                        .await?;
                                } else {
                                    execute_streaming(terminal, app, &mut reader, &cmd_line)
                                        .await?;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) -> KeyAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if let Some(pending) = app.pending_confirm.take() {
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) && !ctrl && !alt {
            app.cancel_inflight();
            app.ghost = None;
            app.peeling_tokens = false;
            app.status_note = None;
            app.input.clear();
            app.cursor = 0;
            app.history_idx = None;
            app.history_draft = None;
            app.push_cmd_history(pending.cmd.clone());
            return KeyAction::RunCommand(pending.cmd);
        }
        app.input = pending.cmd;
        app.cursor = app.input.chars().count();
        app.status_note = Some((
            "Cancelled destructive command — edit or Esc".to_string(),
            false,
        ));
        return KeyAction::Continue;
    }

    match key.code {
        KeyCode::Char('d') if ctrl && app.input.is_empty() => return KeyAction::Quit,
        KeyCode::Char('c') if ctrl => {
            app.cancel_inflight();
            app.input.clear();
            app.cursor = 0;
            app.ghost = None;
            app.peeling_tokens = false;
            app.allow_empty_input_ghost = false;
            app.history_idx = None;
            app.history_draft = None;
            app.status_note = Some(("^C".to_string(), false));
        }
        KeyCode::Char('u') if ctrl => {
            app.input.clear();
            app.cursor = 0;
            app.on_input_mutated(false);
        }
        KeyCode::Char('a') if ctrl => {
            app.cursor = 0;
        }
        KeyCode::Char('e') if ctrl => {
            app.cursor = app.input.chars().count();
        }
        KeyCode::Char('w') if ctrl => {
            delete_prev_word(&mut app.input, &mut app.cursor);
            app.on_input_mutated(false);
        }
        KeyCode::Char('g') if ctrl || alt => {
            app.force_synthesize_now();
        }
        KeyCode::Char('f') if ctrl || alt => {
            app.trigger_autofix();
        }
        KeyCode::Char('t') if ctrl => return KeyAction::LearnTool,
        KeyCode::Char('l') if alt => return KeyAction::LearnTool,
        KeyCode::Char('h') | KeyCode::Char('H') if alt => return KeyAction::ExplainCommand,
        KeyCode::Char('l') if ctrl => return KeyAction::ClearScreen,
        KeyCode::Char('x') if alt => {
            app.pinned_tools.clear();
            app.status_note = Some(("Cleared pinned tool docs".to_string(), false));
        }
        KeyCode::Char('s') | KeyCode::Char('S') if alt => {
            let msg = cycle_scout_depth_and_save(&mut app.scout_cfg);
            app.status_note = Some((msg, false));
        }
        KeyCode::Esc => {
            app.cancel_inflight();
            app.ghost = None;
            app.peeling_tokens = false;
            app.allow_empty_input_ghost = false;
        }
        KeyCode::Tab => {
            if app.accept_full_ghost() {
                return KeyAction::Continue;
            }
            let trimmed_start = app.input.trim_start();
            if !trimmed_start.starts_with('#') && !trimmed_start.starts_with('?') {
                match complete_local_path(&app.input, app.cursor, &app.cwd) {
                    PathCompletion::Single {
                        new_input,
                        new_cursor,
                    } => {
                        app.input = new_input;
                        app.cursor = new_cursor;
                        app.on_input_mutated(false);
                        return KeyAction::Continue;
                    }
                    PathCompletion::Multiple {
                        new_input,
                        new_cursor,
                        candidates,
                    } => {
                        let changed = new_input != app.input;
                        app.input = new_input;
                        app.cursor = new_cursor;
                        if changed {
                            app.on_input_mutated(false);
                        }
                        let preview: Vec<&str> =
                            candidates.iter().take(8).map(String::as_str).collect();
                        let extra = if candidates.len() > 8 {
                            format!(" (+{} more)", candidates.len() - 8)
                        } else {
                            String::new()
                        };
                        app.status_note = Some((
                            format!("Matches: {}{}", preview.join("  "), extra),
                            false,
                        ));
                        return KeyAction::Continue;
                    }
                    PathCompletion::None => {}
                }
            }
            app.force_synthesize_now();
        }
        KeyCode::Right => {
            let len = app.input.chars().count();
            if app.cursor < len {
                app.cursor += 1;
            } else {
                app.accept_next_ghost_token();
            }
        }
        KeyCode::Left => {
            app.cursor = app.cursor.saturating_sub(1);
        }
        KeyCode::Up => {
            if !app.cmd_history.is_empty() {
                let next_idx = match app.history_idx {
                    Some(0) => 0,
                    Some(i) => i - 1,
                    None => {
                        app.history_draft = Some(app.input.clone());
                        app.cmd_history.len() - 1
                    }
                };
                app.history_idx = Some(next_idx);
                app.input = app.cmd_history[next_idx].clone();
                app.cursor = app.input.chars().count();
                app.cancel_inflight();
                app.ghost = None;
                app.peeling_tokens = false;
                app.status_note = None;
            }
        }
        KeyCode::Down => {
            if let Some(i) = app.history_idx {
                if i + 1 < app.cmd_history.len() {
                    app.history_idx = Some(i + 1);
                    app.input = app.cmd_history[i + 1].clone();
                } else {
                    app.history_idx = None;
                    app.input = app.history_draft.take().unwrap_or_default();
                }
                app.cursor = app.input.chars().count();
                app.cancel_inflight();
                app.ghost = None;
                app.peeling_tokens = false;
                app.status_note = None;
            }
        }
        KeyCode::Backspace => {
            if app.cursor > 0 {
                let byte_end = byte_idx(&app.input, app.cursor);
                let byte_start = byte_idx(&app.input, app.cursor - 1);
                app.input.replace_range(byte_start..byte_end, "");
                app.cursor -= 1;
                app.on_input_mutated(false);
            }
        }
        KeyCode::Delete => {
            let len = app.input.chars().count();
            if app.cursor < len {
                let byte_start = byte_idx(&app.input, app.cursor);
                let byte_end = byte_idx(&app.input, app.cursor + 1);
                app.input.replace_range(byte_start..byte_end, "");
                app.on_input_mutated(false);
            }
        }
        KeyCode::Enter => {
            let line = app.input.trim().to_string();
            if line.is_empty() {
                return KeyAction::Continue;
            }
            if line == "exit" || line == "quit" {
                return KeyAction::Quit;
            }
            if line == "clear" {
                app.cancel_inflight();
                app.ghost = None;
                app.peeling_tokens = false;
                app.status_note = None;
                app.input.clear();
                app.cursor = 0;
                app.history_idx = None;
                app.history_draft = None;
                app.push_cmd_history(line);
                return KeyAction::ClearScreen;
            }

            if line == ":scout" || line.starts_with(":scout ") {
                app.cancel_inflight();
                app.ghost = None;
                app.peeling_tokens = false;
                app.input.clear();
                app.cursor = 0;
                app.history_idx = None;
                app.history_draft = None;
                match apply_inline_scout_command(&line, &mut app.scout_cfg) {
                    Ok(msg) => app.status_note = Some((msg, false)),
                    Err(msg) => app.status_note = Some((msg, true)),
                }
                return KeyAction::Continue;
            }

            if let Some(rest) = line.strip_prefix("??") {
                let goal = rest.trim().to_string();
                if goal.len() < 3 {
                    app.status_note = Some((
                        "Usage: ?? <describe what you want to find or do>".to_string(),
                        false,
                    ));
                    return KeyAction::Continue;
                }
                app.cancel_inflight();
                app.ghost = None;
                app.peeling_tokens = false;
                app.status_note = None;
                app.input.clear();
                app.cursor = 0;
                app.history_idx = None;
                app.history_draft = None;
                app.push_cmd_history(line);
                return KeyAction::RunScout(goal);
            }

            if line.starts_with('#') || line.starts_with('?') {
                if !app.accept_full_ghost() {
                    app.on_input_mutated(true);
                }
                return KeyAction::Continue;
            }

            let model_risk = match &app.accepted_ghost_risk {
                Some((accepted, risk)) if accepted.trim() == line => *risk,
                _ => RiskLevel::Safe,
            };
            let (risk, local_reason) = assess_command_risk(&line, model_risk);
            if risk == RiskLevel::Destructive {
                app.cancel_inflight();
                app.ghost = None;
                app.peeling_tokens = false;
                app.pending_confirm = Some(PendingConfirm {
                    cmd: line,
                    reason: local_reason.unwrap_or("flagged destructive").to_string(),
                });
                return KeyAction::Continue;
            }

            app.cancel_inflight();
            app.ghost = None;
            app.peeling_tokens = false;
            app.status_note = None;
            app.input.clear();
            app.cursor = 0;
            app.history_idx = None;
            app.history_draft = None;
            app.push_cmd_history(line.clone());

            return KeyAction::RunCommand(line);
        }
        KeyCode::Char(c) => {
            let b = byte_idx(&app.input, app.cursor);
            app.input.insert(b, c);
            app.cursor += 1;
            app.on_input_mutated(false);
        }
        _ => {}
    }

    KeyAction::Continue
}

enum StreamMsg {
    Stdout(String),
    Stderr(String),
}

#[derive(Debug, Clone)]
pub(crate) struct BoundedStreamCapture {
    head: Vec<String>,
    tail: VecDeque<String>,
    total_lines: usize,
}

impl BoundedStreamCapture {
    const HEAD_CAP: usize = 16;
    const TAIL_CAP: usize = 16;

    pub(crate) fn new() -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            total_lines: 0,
        }
    }

    pub(crate) fn push_line(&mut self, line: &str) {
        self.total_lines += 1;
        if self.head.len() < Self::HEAD_CAP {
            self.head.push(line.to_string());
        } else {
            if self.tail.len() >= Self::TAIL_CAP {
                self.tail.pop_front();
            }
            self.tail.push_back(line.to_string());
        }
    }

    pub(crate) fn into_string(self) -> String {
        if self.total_lines <= Self::HEAD_CAP + Self::TAIL_CAP {
            let mut all = self.head;
            all.extend(self.tail);
            return all.join("\n");
        }
        let omitted = self.total_lines - (self.head.len() + self.tail.len());
        let mut out = self.head.join("\n");
        out.push_str(&format!("\n... [{omitted} lines omitted] ...\n"));
        let tail_vec: Vec<String> = self.tail.into_iter().collect();
        out.push_str(&tail_vec.join("\n"));
        out
    }
}

fn make_pwd_file_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    env::temp_dir().join(format!("ember-pwd-{}-{}.tmp", std::process::id(), nanos))
}

fn read_and_update_pwd(app: &mut App, pwd_file: &Path) {
    invalidate_context_cache();
    if let Ok(raw) = fs::read_to_string(pwd_file) {
        let dir = raw.trim();
        if !dir.is_empty() {
            let candidate = PathBuf::from(dir);
            if candidate.is_dir() {
                app.cwd = candidate;
                app.git_branch = current_git_branch(&app.cwd);
            }
        }
    }
    let _ = fs::remove_file(pwd_file);
}

fn exit_status_code(status: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(-1)
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(-1)
    }
}

#[cfg(unix)]
fn send_pgroup_signal(pid: Option<u32>, sig: &str) {
    if let Some(p) = pid {
        let target = format!("-{p}");
        let _ = std::process::Command::new("kill")
            .args(["-s", sig, "--", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub(crate) fn sanitize_stream_line(raw: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(raw);
    let trimmed = lossy.trim_end_matches(['\r', '\n']);
    let segment = if trimmed.contains('\r') {
        trimmed
            .rsplit('\r')
            .find(|s| !s.is_empty())
            .unwrap_or("")
    } else {
        trimmed
    };
    let mut out = String::with_capacity(segment.len());
    for ch in segment.chars() {
        if ch == '\t' {
            out.push_str("    ");
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn wrap_chars(s: &str, max_w: usize) -> Vec<String> {
    if max_w == 0 || s.is_empty() {
        return vec![s.to_string()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        if count >= max_w {
            lines.push(cur);
            cur = String::new();
            count = 0;
        }
        cur.push(ch);
        count += 1;
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

fn spawn_pipe_reader<R>(
    reader: R,
    is_stderr: bool,
    tx: mpsc::UnboundedSender<StreamMsg>,
    cancel: CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf_reader = BufReader::new(reader);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            let read_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = buf_reader.read_until(b'\n', &mut raw) => res,
            };
            match read_res {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let clean = sanitize_stream_line(&raw);
                    let msg = if is_stderr {
                        StreamMsg::Stderr(clean)
                    } else {
                        StreamMsg::Stdout(clean)
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

async fn execute_interactive(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    reader: &mut Option<EventStream>,
    cmd_line: &str,
) -> Result<()> {
    *reader = None;
    // Allow EventStream's background thread to exit and consume its one-shot mio::Waker token
    // so crossterm::cursor::position() inside terminal.clear() does not see a spurious EINTR.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let _ = crossterm::event::poll(Duration::ZERO);
    terminal.clear()?;
    disable_raw_mode()?;
    RAW_TTY_ACTIVE.store(false, Ordering::Relaxed);
    execute!(io::stdout(), Show)?;

    println!("\r❯ {cmd_line}  [interactive]");
    let _ = io::stdout().flush();

    let pwd_file = make_pwd_file_path();
    let wrapped = format!(
        "{cmd_line}\n__ec=$?\nprintf '%s' \"$PWD\" > \"$EMBER_PWD_FILE\"\nexit $__ec"
    );

    let status = Command::new("bash")
        .arg("-c")
        .arg(&wrapped)
        .env("EMBER_PWD_FILE", &pwd_file)
        .current_dir(&app.cwd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;

    read_and_update_pwd(app, &pwd_file);
    if cmd_may_mutate_dirs(cmd_line) {
        invalidate_dir_scout_cache();
    }
    let exit_code = exit_status_code(&status);
    println!("  [exit {exit_code}]");
    let _ = io::stdout().flush();

    let scrubbed =
        app.history
            .push(cmd_line.to_string(), exit_code, "(interactive session)", "");
    if is_actionable_failure(cmd_line, exit_code, false, "") {
        app.last_failed = Some(FailedCommand {
            cmd: cmd_line.to_string(),
            exit_code,
        });
        if app.auto_fix_on_error && app.can_dispatch_ai() {
            app.trigger_autofix();
            if scrubbed > 0 {
                app.status_note = Some((
                    format!("Scrubbed {scrubbed} secret(s) • synthesizing fix (exit {exit_code})..."),
                    false,
                ));
            }
        } else if scrubbed > 0 {
            app.status_note = Some((
                format!("Scrubbed {scrubbed} secret(s) • exit {exit_code} (^F to fix)"),
                false,
            ));
        } else {
            app.status_note = Some((
                format!("Command failed (exit {exit_code}) — press ^F or Alt+F to fix"),
                false,
            ));
        }
    } else {
        app.last_failed = None;
        if scrubbed > 0 {
            app.status_note = Some((
                format!("Scrubbed {scrubbed} secret(s) from [HIST] context"),
                false,
            ));
        }
    }

    enable_raw_mode()?;
    RAW_TTY_ACTIVE.store(true, Ordering::Relaxed);
    *terminal = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(COCKPIT_ROWS),
        },
    )?;
    *reader = Some(EventStream::new());
    Ok(())
}

async fn execute_streaming(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    reader: &mut Option<EventStream>,
    cmd_line: &str,
) -> Result<()> {
    let term_w = terminal.size().map(|s| s.width as usize).unwrap_or(80).max(20);
    let header_parts = wrap_chars(&format!("❯ {cmd_line}"), term_w);
    let header_lines: Vec<Line<'static>> = header_parts
        .into_iter()
        .enumerate()
        .map(|(idx, part)| {
            if idx == 0 {
                let rest = part.strip_prefix("❯ ").unwrap_or(&part).to_string();
                Line::from(vec![
                    Span::styled(
                        "❯ ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(rest, Style::default().add_modifier(Modifier::BOLD)),
                ])
            } else {
                Line::styled(part, Style::default().add_modifier(Modifier::BOLD))
            }
        })
        .collect();
    terminal.insert_before(header_lines.len() as u16, |buf| {
        Paragraph::new(header_lines).render(buf.area, buf);
    })?;

    app.running_cmd = Some(cmd_line.to_string());
    app.status_note = None;
    terminal.draw(|frame| render_cockpit(frame, app))?;

    let pwd_file = make_pwd_file_path();
    let wrapped = format!(
        "{cmd_line}\n__ec=$?\nprintf '%s' \"$PWD\" > \"$EMBER_PWD_FILE\"\nexit $__ec"
    );

    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(&wrapped)
        .env("EMBER_PWD_FILE", &pwd_file)
        .current_dir(&app.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<StreamMsg>();
    let pipe_cancel = CancellationToken::new();
    if let Some(out) = stdout {
        spawn_pipe_reader(out, false, line_tx.clone(), pipe_cancel.clone());
    }
    if let Some(err) = stderr {
        spawn_pipe_reader(err, true, line_tx.clone(), pipe_cancel.clone());
    }
    drop(line_tx);

    let (exit_tx, mut exit_rx) =
        tokio::sync::oneshot::channel::<io::Result<std::process::ExitStatus>>();
    tokio::spawn(async move {
        let res = child.wait().await;
        let _ = exit_tx.send(res);
    });

    let started = Instant::now();
    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut drain_deadline: Option<tokio::time::Instant> = None;
    let mut pipes_closed = false;
    let mut sigint_sent = false;
    let mut interrupted = false;
    let mut stdout_cap = BoundedStreamCapture::new();
    let mut stderr_cap = BoundedStreamCapture::new();

    loop {
        tokio::select! {
            biased;

            maybe_msg = line_rx.recv(), if !pipes_closed => {
                match maybe_msg {
                    Some(first_msg) => {
                        let mut batch = vec![first_msg];
                        while batch.len() < 40 {
                            match line_rx.try_recv() {
                                Ok(m) => batch.push(m),
                                Err(_) => break,
                            }
                        }
                        let w = terminal.size().map(|s| s.width as usize).unwrap_or(80).max(20);
                        let mut lines: Vec<Line<'static>> = Vec::new();
                        for msg in batch {
                            match msg {
                                StreamMsg::Stdout(s) => {
                                    stdout_cap.push_line(&s);
                                    for part in wrap_chars(&s, w) {
                                        lines.push(Line::raw(part));
                                    }
                                }
                                StreamMsg::Stderr(s) => {
                                    stderr_cap.push_line(&s);
                                    for part in wrap_chars(&s, w) {
                                        lines.push(Line::styled(
                                            part,
                                            Style::default().fg(Color::LightRed),
                                        ));
                                    }
                                }
                            }
                        }
                        if !lines.is_empty() {
                            for chunk in lines.chunks(40) {
                                let owned = chunk.to_vec();
                                terminal.insert_before(owned.len() as u16, |buf| {
                                    Paragraph::new(owned).render(buf.area, buf);
                                })?;
                            }
                        }
                    }
                    None => {
                        pipes_closed = true;
                        if exit_status.is_some() {
                            break;
                        }
                    }
                }
            }

            res = &mut exit_rx, if exit_status.is_none() => {
                let status = res.unwrap_or_else(|_| Err(io::Error::other("wait task dropped")))?;
                exit_status = Some(status);
                if pipes_closed {
                    break;
                }
                drain_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(50));
            }

            _ = async {
                if let Some(dl) = drain_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if drain_deadline.is_some() => {
                break;
            }

            Some(Ok(ev)) = next_terminal_event(reader) => {
                match ev {
                    Event::Resize(_, _) => {
                        terminal.draw(|frame| render_cockpit(frame, app))?;
                    }
                    Event::Key(key)
                        if key.kind == KeyEventKind::Press
                            && key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        #[cfg(unix)]
                        {
                            if !sigint_sent {
                                sigint_sent = true;
                                interrupted = true;
                                send_pgroup_signal(child_pid, "INT");
                                app.status_note = Some((
                                    "^C sent — press ^C again to force kill".to_string(),
                                    false,
                                ));
                            } else {
                                interrupted = true;
                                send_pgroup_signal(child_pid, "KILL");
                                app.status_note =
                                    Some(("Force kill (SIGKILL) sent".to_string(), true));
                            }
                            terminal.draw(|frame| render_cockpit(frame, app))?;
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = (child_pid, &mut sigint_sent);
                            interrupted = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pipe_cancel.cancel();
    let status = match exit_status {
        Some(s) => s,
        None => exit_rx
            .await
            .unwrap_or_else(|_| Err(io::Error::other("wait task dropped")))?,
    };

    read_and_update_pwd(app, &pwd_file);
    if cmd_may_mutate_dirs(cmd_line) {
        invalidate_dir_scout_cache();
    }
    let exit_code = exit_status_code(&status);
    let elapsed_ms = started.elapsed().as_millis();
    let timing_suffix = if elapsed_ms >= 1000 {
        format!(" • {:.1}s", elapsed_ms as f64 / 1000.0)
    } else {
        String::new()
    };

    let (summary_text, summary_color) = if interrupted {
        (format!("  [interrupted ^C]{timing_suffix}"), Color::Yellow)
    } else if exit_code == 0 {
        (format!("  [exit 0]{timing_suffix}"), Color::Green)
    } else {
        (format!("  [exit {exit_code}]{timing_suffix}"), Color::Red)
    };

    terminal.insert_before(1, |buf| {
        Paragraph::new(Line::styled(
            summary_text,
            Style::default().fg(summary_color),
        ))
        .render(buf.area, buf);
    })?;

    let out_str = stdout_cap.into_string();
    let err_str = stderr_cap.into_string();
    let scrubbed = app
        .history
        .push(cmd_line.to_string(), exit_code, &out_str, &err_str);

    app.running_cmd = None;
    app.status_note = None;

    if is_actionable_failure(cmd_line, exit_code, interrupted, &err_str) {
        app.last_failed = Some(FailedCommand {
            cmd: cmd_line.to_string(),
            exit_code,
        });
        if app.auto_fix_on_error && app.can_dispatch_ai() {
            app.trigger_autofix();
            if scrubbed > 0 {
                app.status_note = Some((
                    format!("Scrubbed {scrubbed} secret(s) • synthesizing fix (exit {exit_code})..."),
                    false,
                ));
            }
        } else if scrubbed > 0 {
            app.status_note = Some((
                format!("Scrubbed {scrubbed} secret(s) • exit {exit_code} (^F to fix)"),
                false,
            ));
        } else {
            app.status_note = Some((
                format!("Command failed (exit {exit_code}) — press ^F or Alt+F to fix"),
                false,
            ));
        }
    } else {
        app.last_failed = None;
        if scrubbed > 0 {
            app.status_note = Some((
                format!("Scrubbed {scrubbed} secret(s) from [HIST] context"),
                false,
            ));
        }
    }
    Ok(())
}

async fn handle_explain_action(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    reader: &mut Option<EventStream>,
) -> Result<()> {
    let target = if let Some(g) = &app.ghost {
        g.cmd.clone()
    } else if !app.input.trim().is_empty()
        && !app.input.trim_start().starts_with('#')
        && !app.input.trim_start().starts_with('?')
    {
        app.input.trim().to_string()
    } else if let Some(prev) = app.cmd_history.last() {
        prev.clone()
    } else {
        app.status_note = Some((
            "Type or generate a command first, then press Alt+H".to_string(),
            false,
        ));
        return Ok(());
    };

    if !app.can_dispatch_ai() {
        app.status_note = Some((
            "Teach Me unavailable in offline/locked mode".to_string(),
            true,
        ));
        return Ok(());
    }
    let (Some(synth), Some(ledger)) = (app.synthesizer.clone(), app.ledger.clone()) else {
        app.status_note = Some(("Synthesizer unavailable".to_string(), true));
        return Ok(());
    };

    app.explaining = true;
    app.status_note = None;
    terminal.draw(|frame| render_cockpit(frame, app))?;

    let cancel = CancellationToken::new();
    let explain_fut = assist::explain_command(&synth, &ledger, &target, &cancel);
    tokio::pin!(explain_fut);

    let outcome = loop {
        tokio::select! {
            res = &mut explain_fut => break res,
            Some(Ok(ev)) = next_terminal_event(reader) => {
                if let Event::Key(key) = ev {
                    if key.kind == KeyEventKind::Press
                        && ((key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
                            || key.code == KeyCode::Esc)
                    {
                        cancel.cancel();
                    }
                }
            }
        }
    };

    app.explaining = false;
    match outcome {
        Ok((card, sample)) => {
            app.last_sample = Some(sample);
            if let Ok(snap) = read_budget_readonly(ledger.path(), ledger.hard_cap_usd()) {
                app.budget = snap;
                if ledger.is_hackathon_mode() && app.budget.would_exceed(ledger.hard_cap_usd()) {
                    app.circuit_lock_reason = Some(format!(
                        "Budget cap reached (${:.5} / ${:.2})",
                        app.budget.effective_spend_usd(),
                        ledger.hard_cap_usd()
                    ));
                }
            }
            let term_w = terminal.size().map(|s| s.width as usize).unwrap_or(80).max(30);
            let lines = assist::explain_to_tui_lines(&card, term_w);
            if !lines.is_empty() {
                terminal.insert_before(lines.len() as u16, |buf| {
                    Paragraph::new(lines).render(buf.area, buf);
                })?;
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if msg == "cancelled" {
                app.status_note = Some(("Cancelled Teach Me".to_string(), false));
            } else {
                app.status_note = Some((msg, true));
            }
        }
    }
    Ok(())
}

async fn handle_scout_action(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    reader: &mut Option<EventStream>,
    goal: &str,
) -> Result<()> {
    if !app.can_dispatch_ai() {
        app.status_note = Some(("Scout unavailable in offline/locked mode".to_string(), true));
        return Ok(());
    }
    let (Some(synth), Some(ledger)) = (app.synthesizer.clone(), app.ledger.clone()) else {
        app.status_note = Some(("Synthesizer unavailable".to_string(), true));
        return Ok(());
    };

    let term_w = terminal.size().map(|s| s.width as usize).unwrap_or(80).max(30);
    let header_line = Line::from(vec![
        Span::styled(
            "❯ ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("?? {goal}"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]);
    terminal.insert_before(1, |buf| {
        Paragraph::new(header_line).render(buf.area, buf);
    })?;

    app.scouting = true;
    app.status_note = Some(("Running read-only Scout probes...".to_string(), false));
    terminal.draw(|frame| render_cockpit(frame, app))?;

    let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<assist::ScoutProgress>();
    let cancel = CancellationToken::new();
    let pinned = app.pinned_tools_vec();
    let mut scout_history = app.history.clone();
    let outcome = {
        let scout_fut = assist::run_scout(
            &synth,
            &ledger,
            &app.cwd,
            app.git_branch.as_deref(),
            app.scout_cfg,
            &pinned,
            &mut scout_history,
            goal,
            &cancel,
            Some(prog_tx),
        );
        tokio::pin!(scout_fut);

        loop {
            tokio::select! {
                res = &mut scout_fut => break res,
                Some(prog) = prog_rx.recv() => {
                    match prog {
                        assist::ScoutProgress::ProbeStarted { step, max_steps, cmd } => {
                            let line = Line::from(vec![
                                Span::styled(
                                    format!("  \u{21b3} [{step}/{max_steps}] $ "),
                                    Style::default().fg(Color::Yellow),
                                ),
                                Span::styled(cmd, Style::default().fg(Color::DarkGray)),
                            ]);
                            terminal.insert_before(1, |buf| {
                                Paragraph::new(line).render(buf.area, buf);
                            })?;
                        }
                    }
                }
                Some(Ok(ev)) = next_terminal_event(reader) => {
                    if let Event::Key(key) = ev {
                        if key.kind == KeyEventKind::Press
                            && ((key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
                                || key.code == KeyCode::Esc)
                        {
                            cancel.cancel();
                        }
                    }
                }
            }
        }
    };
    app.history = scout_history;

    app.scouting = false;
    app.status_note = None;
    if let Ok(snap) = read_budget_readonly(ledger.path(), ledger.hard_cap_usd()) {
        app.budget = snap;
        if ledger.is_hackathon_mode() && app.budget.would_exceed(ledger.hard_cap_usd()) {
            app.circuit_lock_reason = Some(format!(
                "Budget cap reached (${:.5} / ${:.2})",
                app.budget.effective_spend_usd(),
                ledger.hard_cap_usd()
            ));
        }
    }

    match outcome {
        Ok(res) => {
            let lines = assist::scout_finding_to_tui_lines(&res, term_w);
            if !lines.is_empty() {
                terminal.insert_before(lines.len() as u16, |buf| {
                    Paragraph::new(lines).render(buf.area, buf);
                })?;
            }
            if let Some(pred) = res.suggestion {
                app.cancel_inflight();
                app.ghost = Some(pred);
                app.suppress_auto_synth = false;
                app.allow_empty_input_ghost = true;
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if msg == "cancelled" {
                app.status_note = Some(("Cancelled Scout".to_string(), false));
            } else {
                app.status_note = Some((msg, true));
            }
        }
    }
    Ok(())
}

fn render_cockpit(frame: &mut Frame, app: &App) {
    let [header_area, input_area, ghost_area, ctx_area, tokens_area, telem_area] =
        Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

    let synth_state = if app.running_cmd.is_some() {
        Span::styled(
            " ● RUNNING (^C to stop) ",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )
    } else if app.scouting {
        Span::styled(
            " ● SCOUTING (^C to cancel) ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )
    } else if app.explaining {
        Span::styled(
            " ● EXPLAINING (^C to cancel) ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )
    } else if app.pending_confirm.is_some() {
        Span::styled(
            " ! CONFIRM DESTRUCTIVE ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )
    } else if app.circuit_lock_reason.is_some() {
        Span::styled(
            " ■ BUDGET LOCKED ",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    } else if app.offline_mode {
        let offline_msg = match app.provider {
            ProviderKind::MetaMuse => " ○ OFFLINE (export MODEL_API_KEY or run --local) ",
            ProviderKind::HuggingFace => " ○ OFFLINE (export HF_TOKEN) ",
            ProviderKind::Local | ProviderKind::OpenAiCompat => " ○ OFFLINE (set EMBER_API_KEY) ",
        };
        Span::styled(offline_msg, Style::default().fg(Color::Yellow))
    } else if app.in_flight {
        Span::styled(
            " ● SYNTHESIZING ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" ○ READY ", Style::default().fg(Color::DarkGray))
    };

    let mut header_spans = vec![Span::styled(
        shorten_cwd(&app.cwd),
        Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
    )];
    if let Some(branch) = &app.git_branch {
        header_spans.push(Span::styled(
            format!(" ({})", branch),
            Style::default().fg(Color::Magenta),
        ));
    }
    header_spans.push(Span::raw(" "));
    header_spans.push(synth_state);
    let scout_badge = if app.scout_cfg.depth == 0 {
        " [Scout: off]".to_string()
    } else {
        format!(" [Scout: d{}]", app.scout_cfg.depth)
    };
    header_spans.push(Span::styled(
        scout_badge,
        Style::default().fg(Color::DarkGray),
    ));
    if !app.pinned_tools.is_empty() {
        let names: Vec<&str> = app.pinned_tools.iter().map(|d| d.key.as_str()).collect();
        header_spans.push(Span::styled(
            format!(" [Docs: {}]", names.join(", ")),
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(header_spans)), header_area);

    let avail = input_area.width.saturating_sub(2) as usize;
    let scroll_offset = if avail > 1 && app.cursor >= avail {
        app.cursor - (avail - 1)
    } else {
        0
    };
    let visible_input: String = app.input.chars().skip(scroll_offset).take(avail).collect();
    let input_line = Line::from(vec![
        Span::styled(
            "❯ ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(visible_input),
    ]);
    frame.render_widget(Paragraph::new(input_line), input_area);

    let rel_cursor = app.cursor.saturating_sub(scroll_offset);
    let cursor_x = (input_area.x + 2 + rel_cursor as u16)
        .min(input_area.x + input_area.width.saturating_sub(1));
    frame.set_cursor_position((cursor_x, input_area.y));

    if let Some(g) = &app.ghost {
        let (risk_color, cmd_style) = match g.risk {
            RiskLevel::Safe => (Color::Green, Style::default().fg(Color::Green)),
            RiskLevel::Moderate => (Color::Yellow, Style::default().fg(Color::Yellow)),
            RiskLevel::Destructive => (
                Color::Red,
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
        };
        let badge = format!("[{}] ", g.risk.badge());
        let ghost_w = ghost_area.width as usize;
        let cmd_line_len = 4 + badge.chars().count() + g.cmd.chars().count();
        if cmd_line_len <= ghost_w {
            let line1 = Line::from(vec![
                Span::styled("  ⇥ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    badge,
                    Style::default().fg(risk_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(&g.cmd, cmd_style),
            ]);
            let max_why = ghost_w.saturating_sub(6);
            let why_str = truncate_chars_ellipsis(&g.why, max_why);
            let line2 = Line::from(vec![
                Span::styled("    ↳ ", Style::default().fg(Color::DarkGray)),
                Span::styled(why_str, Style::default().fg(Color::DarkGray)),
            ]);
            frame.render_widget(Paragraph::new(vec![line1, line2]), ghost_area);
        } else {
            let combined = Line::from(vec![
                Span::styled("  ⇥ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    badge,
                    Style::default().fg(risk_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(&g.cmd, cmd_style),
                Span::styled(
                    format!("  — {}", g.why),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            frame.render_widget(
                Paragraph::new(combined).wrap(Wrap { trim: false }),
                ghost_area,
            );
        }
    } else if let Some(failed) = app.last_failed.as_ref().filter(|_| app.input.is_empty()) {
        let fix_tip = format!(
            "  Tip: last command failed (exit {}) — press ^F / Alt+F to synthesize fix • Tab: accept",
            failed.exit_code
        );
        frame.render_widget(
            Paragraph::new(Line::styled(fix_tip, Style::default().fg(Color::Yellow))),
            ghost_area,
        );
    } else {
        let tip = if ghost_area.width >= 96 {
            "  Tip: English / `??` scout • Tab: accept • Alt+H: explain • ^T: tool • ^G: AI • ^D: quit"
        } else {
            "  Tip: English/`??` • Tab: accept • Alt+H: explain • ^T: doc • ^G: AI • ^D: quit"
        };
        frame.render_widget(
            Paragraph::new(Line::styled(tip, Style::default().fg(Color::DarkGray))),
            ghost_area,
        );
    }

    let ctx_w = ctx_area.width as usize;
    let ctx_line = if let Some(lock_msg) = &app.circuit_lock_reason {
        Line::styled(
            format!("  ! {}", lock_msg),
            Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD),
        )
    } else if let Some(confirm) = &app.pending_confirm {
        let full = format!(
            "  ! DESTRUCTIVE ({}): press 'y' to run, any other key to cancel",
            confirm.reason
        );
        let msg = if full.chars().count() <= ctx_w {
            full
        } else {
            "  ! DESTRUCTIVE: press 'y' to run, other key cancels".to_string()
        };
        Line::styled(
            msg,
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        )
    } else if let Some((note, is_err)) = &app.status_note {
        let color = if *is_err {
            Color::LightRed
        } else {
            Color::Cyan
        };
        Line::styled(format!("  ! {}", note), Style::default().fg(color))
    } else if let Some(s) = &app.last_sample {
        let full = format!(
            "  Last: {}ms (+{}in/{}c +{}out/{}r ${:.5}) │ Ctx: {}/6 │ Skip: {}",
            s.latency_ms,
            s.prompt_tokens,
            s.cached_tokens,
            s.completion_tokens,
            s.reasoning_tokens,
            s.cost_usd,
            app.history.len(),
            app.debounced_skips
        );
        let text = if full.chars().count() <= ctx_w {
            full
        } else {
            format!(
                "  Last: {}ms (+{}i/{}c +{}o/{}r ${:.5})",
                s.latency_ms,
                s.prompt_tokens,
                s.cached_tokens,
                s.completion_tokens,
                s.reasoning_tokens,
                s.cost_usd
            )
        };
        Line::styled(text, Style::default().fg(Color::DarkGray))
    } else {
        let wide = format!(
            "  Ctx: {}/6 turns │ Tools: {} curated / {} PATH │ --monitor for dashboard",
            app.history.len(),
            app.profile.curated_bins.len(),
            app.profile.all_executables.len(),
        );
        let text = if wide.chars().count() <= ctx_w {
            wide
        } else {
            format!(
                "  Ctx: {}/6 │ Tools: {}/{} │ --monitor for dashboard",
                app.history.len(),
                app.profile.curated_bins.len(),
                app.profile.all_executables.len(),
            )
        };
        Line::styled(text, Style::default().fg(Color::DarkGray))
    };
    frame.render_widget(Paragraph::new(ctx_line), ctx_area);

    let b = &app.budget;
    let tok_w = tokens_area.width as usize;
    let wide_tokens = format!(
        "  Tokens: In {} (Cache {} / {:.1}%) │ Out {} (Reas {}) │ Tot {}",
        format_u64_commas(b.total_prompt_tokens),
        format_u64_commas(b.total_cached_tokens),
        b.cache_hit_pct(),
        format_u64_commas(b.total_completion_tokens),
        format_u64_commas(b.total_reasoning_tokens),
        format_u64_commas(b.total_tokens()),
    );
    let tokens_line = if tok_w >= 76 && wide_tokens.chars().count() <= tok_w {
        Line::from(vec![
            Span::styled("  Tokens: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "In {} (Cache {} / {:.1}%)",
                    format_u64_commas(b.total_prompt_tokens),
                    format_u64_commas(b.total_cached_tokens),
                    b.cache_hit_pct(),
                ),
                Style::default().fg(Color::Green),
            ),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "Out {} (Reas {})",
                    format_u64_commas(b.total_completion_tokens),
                    format_u64_commas(b.total_reasoning_tokens),
                ),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("Tot {}", format_u64_commas(b.total_tokens())),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            ),
        ])
    } else {
        Line::styled(
            format!(
                "  Tok: I:{} C:{}({:.0}%) O:{}(R:{}) T:{}",
                format_u64_commas(b.total_prompt_tokens),
                format_u64_commas(b.total_cached_tokens),
                b.cache_hit_pct(),
                format_u64_commas(b.total_completion_tokens),
                format_u64_commas(b.total_reasoning_tokens),
                format_u64_commas(b.total_tokens()),
            ),
            Style::default().fg(Color::Green),
        )
    };
    frame.render_widget(Paragraph::new(tokens_line), tokens_area);

    let badge_style = if app.circuit_lock_reason.is_some() {
        Style::default()
            .fg(Color::White)
            .bg(Color::Red)
            .add_modifier(Modifier::BOLD)
    } else if app.offline_mode {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    };

    let telem_w = telem_area.width;
    let last_ms = app.last_sample.map_or(0, |s| s.latency_ms);
    let mut telem_spans = vec![Span::styled(format!(" {} ", app.model_name), badge_style)];

    if app.provider.is_hackathon_muse() {
        let spend = b.effective_spend_usd();
        let cap = b.hard_cap_usd.max(0.01);
        let pct = (spend / cap) * 100.0;
        let spend_color = if app.circuit_lock_reason.is_some()
            || b.would_exceed(cap)
            || pct >= 85.0
        {
            Color::LightRed
        } else if pct >= 60.0 {
            Color::Yellow
        } else {
            Color::LightCyan
        };
        telem_spans.push(Span::styled(
            format!(
                " Spend: ${:.5} / ${:.2} (${:.0} max) ",
                spend, b.hard_cap_usd, HACKATHON_BUDGET_USD
            ),
            Style::default()
                .fg(spend_color)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        let dev_text = if telem_w >= 84 {
            format!(
                " [{}] $0.00 dev-ledger ($10 cap untouched) ",
                app.provider.as_badge_str()
            )
        } else {
            format!(" [{}] $0.00 dev ($10 safe) ", app.provider.as_badge_str())
        };
        telem_spans.push(Span::styled(
            dev_text,
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        ));
    }

    telem_spans.push(Span::styled("│", Style::default().fg(Color::DarkGray)));
    telem_spans.push(Span::styled(
        format!(" {}ms ", last_ms),
        Style::default().fg(Color::Yellow),
    ));
    telem_spans.push(Span::styled("│", Style::default().fg(Color::DarkGray)));
    telem_spans.push(Span::styled(
        format!(" {} calls ", b.total_calls),
        Style::default().fg(Color::White),
    ));
    if telem_w >= 96 {
        telem_spans.push(Span::styled("│", Style::default().fg(Color::DarkGray)));
        telem_spans.push(Span::styled(
            format!(" Skip:{} Abort:{} ", app.debounced_skips, b.total_aborted_inflight),
            Style::default().fg(Color::DarkGray),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(telem_spans)), telem_area);
}

pub(crate) fn truncate_chars_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        s.chars().take(max_chars).collect()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PathCompletion {
    None,
    Single {
        new_input: String,
        new_cursor: usize,
    },
    Multiple {
        new_input: String,
        new_cursor: usize,
        candidates: Vec<String>,
    },
}

fn longest_common_char_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut prefix_len = first.chars().count();
    for item in &items[1..] {
        let mut common = 0usize;
        for (a, b) in first.chars().zip(item.chars()) {
            if a == b {
                common += 1;
            } else {
                break;
            }
        }
        prefix_len = prefix_len.min(common);
    }
    first.chars().take(prefix_len).collect()
}

fn complete_local_path(input: &str, cursor: usize, cwd: &Path) -> PathCompletion {
    let cursor_byte = byte_idx(input, cursor);
    if cursor_byte < input.len() && !input[cursor_byte..].starts_with(char::is_whitespace) {
        return PathCompletion::None;
    }

    let before = &input[..cursor_byte];
    let tok_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let token = &before[tok_start..];
    if token.is_empty() {
        return PathCompletion::None;
    }

    let (dir_prefix, name_prefix) = match token.rfind('/') {
        Some(idx) => (&token[..=idx], &token[idx + 1..]),
        None => ("", token),
    };

    let search_dir = if dir_prefix.is_empty() {
        cwd.to_path_buf()
    } else if let Some(rest) = dir_prefix.strip_prefix("~/") {
        let Ok(home) = env::var("HOME") else {
            return PathCompletion::None;
        };
        PathBuf::from(home).join(rest)
    } else if dir_prefix.starts_with('/') {
        PathBuf::from(dir_prefix)
    } else {
        cwd.join(dir_prefix)
    };

    let Ok(entries) = fs::read_dir(&search_dir) else {
        return PathCompletion::None;
    };

    let show_hidden = name_prefix.starts_with('.');
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !name.starts_with(name_prefix) {
            continue;
        }
        let is_dir = entry.path().is_dir();
        let display = if is_dir { format!("{name}/") } else { name };
        matches.push(display);
    }

    matches.sort();
    if matches.is_empty() {
        return PathCompletion::None;
    }

    let before_tok = &input[..tok_start];
    let after_cur = &input[cursor_byte..];

    if matches.len() == 1 {
        let matched = &matches[0];
        let trailing = if matched.ends_with('/') || cursor_byte < input.len() {
            ""
        } else {
            " "
        };
        let replacement = format!("{dir_prefix}{matched}{trailing}");
        let new_input = format!("{before_tok}{replacement}{after_cur}");
        let new_cursor = before_tok.chars().count() + replacement.chars().count();
        return PathCompletion::Single {
            new_input,
            new_cursor,
        };
    }

    let lcp = longest_common_char_prefix(&matches);
    let chosen = if lcp.len() > name_prefix.len() {
        lcp
    } else {
        name_prefix.to_string()
    };
    let replacement = format!("{dir_prefix}{chosen}");
    let new_input = format!("{before_tok}{replacement}{after_cur}");
    let new_cursor = before_tok.chars().count() + replacement.chars().count();
    PathCompletion::Multiple {
        new_input,
        new_cursor,
        candidates: matches,
    }
}

fn has_short_flag(args: &[String], flag_ch: char) -> bool {
    args.iter().any(|a| {
        a.starts_with('-') && !a.starts_with("--") && a[1..].contains(flag_ch)
    })
}

fn has_non_flag_arg(args: &[String]) -> bool {
    args.iter().any(|a| !a.starts_with('-'))
}

fn segment_needs_interactive_tty(words: &[String]) -> bool {
    let mut i = 0usize;
    while i < words.len() {
        if is_env_assign(&words[i]) {
            i += 1;
            continue;
        }
        let base = Path::new(&words[i])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&words[i]);
        match base {
            "env" => {
                i += 1;
                while i < words.len() {
                    if is_env_assign(&words[i]) {
                        i += 1;
                    } else if words[i] == "-u" || words[i] == "-C" || words[i] == "-S" {
                        i += 2;
                    } else if words[i].starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                i += 1;
                if i < words.len() && words[i] == "-n" {
                    i += 2;
                } else if i < words.len() && words[i].starts_with('-') {
                    i += 1;
                }
            }
            "time" | "command" | "nohup" => {
                i += 1;
                while i < words.len() && words[i].starts_with('-') {
                    i += 1;
                }
            }
            _ => break,
        }
    }

    if i >= words.len() {
        return false;
    }

    let cmd = Path::new(&words[i])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&words[i]);
    let args = &words[i + 1..];

    if matches!(
        cmd,
        "sudo"
            | "su"
            | "doas"
            | "pkexec"
            | "vim"
            | "nvim"
            | "vi"
            | "nano"
            | "emacs"
            | "hx"
            | "helix"
            | "micro"
            | "less"
            | "more"
            | "man"
            | "top"
            | "htop"
            | "btop"
            | "nvtop"
            | "iotop"
            | "glances"
            | "ncdu"
            | "ranger"
            | "yazi"
            | "lf"
            | "mc"
            | "tmux"
            | "screen"
            | "fzf"
            | "watch"
            | "tig"
            | "lazygit"
            | "gitui"
            | "k9s"
            | "alsamixer"
            | "nmtui"
            | "passwd"
            | "ssh"
            | "mosh"
            | "telnet"
            | "sftp"
            | "ftp"
            | "gdb"
            | "lldb"
            | "ssh-keygen"
    ) {
        return true;
    }

    if matches!(cmd, "docker" | "podman" | "kubectl") {
        let has_tty_sub = args
            .iter()
            .any(|a| matches!(a.as_str(), "exec" | "run" | "attach"));
        let has_tty_flag = args.iter().any(|a| {
            a == "--tty"
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('t'))
        });
        return has_tty_sub && has_tty_flag;
    }

    match cmd {
        "bash" | "zsh" | "fish" | "sh" => {
            !has_short_flag(args, 'c') && !has_non_flag_arg(args)
        }
        "python" | "python3" | "ipython" => {
            has_short_flag(args, 'i')
                || (!has_short_flag(args, 'c')
                    && !has_short_flag(args, 'm')
                    && !has_non_flag_arg(args))
        }
        "node" => {
            let has_eval = args
                .iter()
                .any(|a| matches!(a.as_str(), "-e" | "--eval" | "-p" | "--print"));
            !has_eval && !has_non_flag_arg(args)
        }
        "sqlite3" => args.iter().filter(|a| !a.starts_with('-')).count() < 2,
        "psql" | "mysql" | "redis-cli" => !args.iter().any(|a| {
            matches!(a.as_str(), "-c" | "-f" | "-e")
                || a.starts_with("-c")
                || a.starts_with("-f")
                || a.starts_with("-e")
        }),
        "git" => {
            let mut j = 0usize;
            while j < args.len() {
                if matches!(
                    args[j].as_str(),
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
                ) {
                    j += 2;
                } else if args[j].starts_with('-') {
                    j += 1;
                } else {
                    break;
                }
            }
            let Some(sub) = args.get(j).map(String::as_str) else {
                return false;
            };
            let sub_args = &args[j + 1..];
            match sub {
                "commit" => !sub_args.iter().any(|a| {
                    matches!(a.as_str(), "-m" | "--message" | "-F" | "--file" | "--no-edit")
                        || a.starts_with("--message=")
                        || a.starts_with("-m")
                        || a.starts_with("--file=")
                }),
                "rebase" => sub_args
                    .iter()
                    .any(|a| a == "--interactive" || has_short_flag(std::slice::from_ref(a), 'i')),
                "add" => sub_args.iter().any(|a| {
                    a == "--patch"
                        || a == "--interactive"
                        || has_short_flag(std::slice::from_ref(a), 'p')
                        || has_short_flag(std::slice::from_ref(a), 'i')
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

fn needs_interactive_tty(cmd_line: &str) -> bool {
    split_shell_segments(cmd_line)
        .iter()
        .any(|seg| segment_needs_interactive_tty(seg))
}

fn shorten_cwd(cwd: &Path) -> String {
    if let Ok(home) = env::var("HOME") {
        let home_path = Path::new(&home);
        if let Ok(rel) = cwd.strip_prefix(home_path) {
            return if rel.as_os_str().is_empty() {
                "~".to_string()
            } else {
                format!("~/{}", rel.display())
            };
        }
    }
    cwd.display().to_string()
}

pub(crate) fn byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

pub(crate) fn delete_prev_word(s: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = *cursor;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    let start_b = byte_idx(s, i);
    let end_b = byte_idx(s, *cursor);
    s.replace_range(start_b..end_b, "");
    *cursor = i;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_provider_and_hf_flags() {
        let args = vec![
            "--hf",
            "Qwen/Qwen2.5-Coder-1.5B-Instruct",
            "--synth=list open ports",
        ]
        .into_iter()
        .map(str::to_string);
        let parsed = parse_cli_args(args).unwrap();
        assert_eq!(parsed.overrides.provider.as_deref(), Some("hf"));
        assert_eq!(
            parsed.overrides.model.as_deref(),
            Some("Qwen/Qwen2.5-Coder-1.5B-Instruct")
        );
        assert_eq!(parsed.oneshot_intent.as_deref(), Some("list open ports"));
    }

    #[test]
    fn parses_monitor_flag_with_and_without_local() {
        let m1 = parse_cli_args(["--monitor".to_string()].into_iter()).unwrap();
        assert!(m1.monitor);
        assert_eq!(m1.overrides.provider, None);

        let m2 = parse_cli_args(["--local".to_string(), "--monitor".to_string()].into_iter())
            .unwrap();
        assert!(m2.monitor);
        assert_eq!(m2.overrides.provider.as_deref(), Some("local"));
    }

    #[test]
    fn cockpit_renders_tokens_and_spend_without_clipping_at_80_cols() {
        use ratatui::{backend::TestBackend, Terminal};
        use std::collections::HashSet;

        let app = App {
            profile: EnvProfile {
                os_pretty: "Fedora 44".into(),
                kernel: "Linux 6.12".into(),
                arch: "x86_64".into(),
                shell: "/bin/bash".into(),
                curated_bins: vec!["ss".into(), "ip".into()],
                all_executables: HashSet::from(["ss".into(), "ip".into()]),
            },
            cwd: PathBuf::from("/tmp"),
            git_branch: None,
            scout_cfg: DirScoutConfig::default(),
            input: String::new(),
            cursor: 0,
            seq: 0,
            in_flight: false,
            offline_mode: false,
            provider: ProviderKind::MetaMuse,
            circuit_lock_reason: None,
            suppress_auto_synth: false,
            peeling_tokens: false,
            ghost: None,
            pending_confirm: None,
            accepted_ghost_risk: None,
            last_failed: None,
            auto_fix_on_error: false,
            allow_empty_input_ghost: false,
            pinned_tools: VecDeque::new(),
            tool_doc_cache: HashMap::new(),
            status_note: None,
            running_cmd: None,
            last_intent: None,
            history: RollingHistory::default(),
            cmd_history: Vec::new(),
            history_path: None,
            history_idx: None,
            history_draft: None,
            budget: PersistedBudget {
                schema_version: 1,
                hard_cap_usd: 9.50,
                confirmed_spend_usd: 0.00080646,
                aborted_est_usd: 0.0,
                total_calls: 6,
                total_aborted_inflight: 0,
                total_prompt_tokens: 5519,
                total_cached_tokens: 1640,
                total_completion_tokens: 824,
                total_reasoning_tokens: 600,
                updated_at_epoch_secs: 1_795_572_909,
            },
            debounced_skips: 0,
            last_sample: Some(CallSample {
                prompt_tokens: 1058,
                cached_tokens: 756,
                completion_tokens: 272,
                reasoning_tokens: 217,
                latency_ms: 845,
                cost_usd: 0.000169224,
            }),
            model_name: "muse-ember-1.0".into(),
            job_tx: None,
            explaining: false,
            scouting: false,
            synthesizer: None,
            ledger: None,
        };

        let backend = TestBackend::new(80, COCKPIT_ROWS);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render_cockpit(f, &app)).unwrap();

        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..COCKPIT_ROWS {
            for x in 0..80 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }

        for needle in [
            "muse-ember-1.0",
            "Spend: $0.00081 / $9.50",
            "In 5,519",
            "1,640",
            "Out 824",
            "Reas 600",
            "Tot 6,343",
            "845ms",
        ] {
            assert!(
                screen.contains(needle),
                "Missing '{needle}' in 80-col cockpit:\n{screen}"
            );
        }
    }

    #[test]
    fn long_ghost_command_wraps_without_clipping_at_80_cols() {
        use ratatui::{backend::TestBackend, Terminal};
        use std::collections::HashSet;

        let long_cmd = "sudo tcpdump -i wlan0 -nn -s 0 -w capture_wlan0_full.pcap 'tcp port 443 or udp port 53' | tee -a pkt.log";
        assert!(long_cmd.len() > 100);

        let app = App {
            profile: EnvProfile {
                os_pretty: "Fedora 44".into(),
                kernel: "Linux 6.12".into(),
                arch: "x86_64".into(),
                shell: "/bin/bash".into(),
                curated_bins: vec!["tcpdump".into()],
                all_executables: HashSet::from(["tcpdump".into()]),
            },
            cwd: PathBuf::from("/tmp"),
            git_branch: None,
            scout_cfg: DirScoutConfig::default(),
            input: "capture packets".into(),
            cursor: 15,
            seq: 1,
            in_flight: false,
            offline_mode: false,
            provider: ProviderKind::MetaMuse,
            circuit_lock_reason: None,
            suppress_auto_synth: false,
            peeling_tokens: false,
            ghost: Some(GhostPrediction {
                cmd: long_cmd.to_string(),
                risk: RiskLevel::Moderate,
                why: "capture tls and dns".to_string(),
            }),
            pending_confirm: None,
            accepted_ghost_risk: None,
            last_failed: None,
            auto_fix_on_error: false,
            allow_empty_input_ghost: false,
            pinned_tools: VecDeque::new(),
            tool_doc_cache: HashMap::new(),
            status_note: None,
            running_cmd: None,
            explaining: false,
            scouting: false,
            last_intent: None,
            history: RollingHistory::default(),
            cmd_history: Vec::new(),
            history_path: None,
            history_idx: None,
            history_draft: None,
            budget: PersistedBudget::fresh(9.50),
            debounced_skips: 0,
            last_sample: None,
            model_name: "muse-ember-1.0".into(),
            job_tx: None,
            synthesizer: None,
            ledger: None,
        };

        let backend = TestBackend::new(80, COCKPIT_ROWS);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render_cockpit(f, &app)).unwrap();

        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..COCKPIT_ROWS {
            for x in 0..80 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }

        assert!(screen.contains("sudo tcpdump"), "Missing start in:\n{screen}");
        assert!(screen.contains("pkt.log"), "Missing wrapped tail in:\n{screen}");
    }

    #[test]
    fn classifies_interactive_vs_streaming_commands() {
        for cmd in [
            "sudo tcpdump -i wlan0 -n",
            "vim src/main.rs",
            "htop",
            "docker exec -it mybox bash",
            "python3",
            "python3 -i script.py",
            "sqlite3 app.db",
            "psql -d mydb",
            "git commit",
            "git rebase -i HEAD~3",
            "git add -p",
            "ls -la | less",
        ] {
            assert!(
                needs_interactive_tty(cmd),
                "Expected interactive for '{cmd}'"
            );
        }

        for cmd in [
            "ls -la",
            "for i in 1 2 3; do echo $i; sleep 0.1; done",
            "docker ps",
            "docker logs -f api",
            "python3 -c 'print(123)'",
            "python3 script.py",
            "sqlite3 app.db 'SELECT 1'",
            "psql -c 'SELECT 1'",
            "git commit -m 'init'",
            "git commit --amend --no-edit",
            "bash -c 'echo ok'",
        ] {
            assert!(
                !needs_interactive_tty(cmd),
                "Expected streaming for '{cmd}'"
            );
        }
    }

    #[test]
    fn completes_local_paths_single_dir_and_multiple() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("Cargo.lock"), "").unwrap();
        fs::create_dir(dir.path().join("subdir")).unwrap();
        fs::write(dir.path().join("subdir").join("unique.rs"), "").unwrap();

        // Single directory match appends '/' without trailing space.
        assert_eq!(
            complete_local_path("cd sub", 6, dir.path()),
            PathCompletion::Single {
                new_input: "cd subdir/".to_string(),
                new_cursor: 10,
            }
        );

        // Single file match appends trailing space.
        assert_eq!(
            complete_local_path("cat subdir/uni", 14, dir.path()),
            PathCompletion::Single {
                new_input: "cat subdir/unique.rs ".to_string(),
                new_cursor: 21,
            }
        );

        // Multiple matches extend to longest common prefix and report candidates.
        assert_eq!(
            complete_local_path("cat Car", 7, dir.path()),
            PathCompletion::Multiple {
                new_input: "cat Cargo.".to_string(),
                new_cursor: 10,
                candidates: vec!["Cargo.lock".to_string(), "Cargo.toml".to_string()],
            }
        );

        // No match yields None.
        assert_eq!(
            complete_local_path("cat nonexistent", 15, dir.path()),
            PathCompletion::None
        );
    }

    fn make_test_app() -> App {
        use std::collections::HashSet;
        App {
            profile: EnvProfile {
                os_pretty: "Fedora 44".into(),
                kernel: "Linux 6.12".into(),
                arch: "x86_64".into(),
                shell: "/bin/bash".into(),
                curated_bins: vec!["rm".into(), "ls".into()],
                all_executables: HashSet::from(["rm".into(), "ls".into()]),
            },
            cwd: PathBuf::from("/tmp"),
            git_branch: None,
            scout_cfg: DirScoutConfig::default(),
            input: String::new(),
            cursor: 0,
            seq: 0,
            in_flight: false,
            offline_mode: true,
            provider: ProviderKind::Local,
            circuit_lock_reason: None,
            suppress_auto_synth: false,
            peeling_tokens: false,
            ghost: None,
            pending_confirm: None,
            accepted_ghost_risk: None,
            last_failed: None,
            auto_fix_on_error: false,
            allow_empty_input_ghost: false,
            pinned_tools: VecDeque::new(),
            tool_doc_cache: HashMap::new(),
            status_note: None,
            running_cmd: None,
            explaining: false,
            scouting: false,
            last_intent: None,
            history: RollingHistory::default(),
            cmd_history: Vec::new(),
            history_path: None,
            history_idx: None,
            history_draft: None,
            budget: PersistedBudget::fresh(9.50),
            debounced_skips: 0,
            last_sample: None,
            model_name: "lfm3-vl-2b".into(),
            job_tx: None,
            synthesizer: None,
            ledger: None,
        }
    }

    #[test]
    fn destructive_confirm_gate_blocks_until_y_and_cancels_on_other_key() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = make_test_app();
        app.input = "rm -rf ./tmp".to_string();
        app.cursor = app.input.chars().count();

        let action = handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(matches!(action, KeyAction::Continue));
        assert!(app.pending_confirm.is_some());

        // Render confirm banner at 80 cols.
        let backend = TestBackend::new(80, COCKPIT_ROWS);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render_cockpit(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..COCKPIT_ROWS {
            for x in 0..80 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("CONFIRM DESTRUCTIVE"),
            "Missing header badge:\n{screen}"
        );
        assert!(
            screen.contains("DESTRUCTIVE"),
            "Missing confirm prompt:\n{screen}"
        );

        // Any key other than y/Y cancels and restores input.
        let cancel_action = handle_key(&mut app, KeyEvent::from(KeyCode::Char('n')));
        assert!(matches!(cancel_action, KeyAction::Continue));
        assert!(app.pending_confirm.is_none());
        assert_eq!(app.input, "rm -rf ./tmp");
        assert!(app
            .status_note
            .as_ref()
            .is_some_and(|(m, _)| m.contains("Cancelled")));

        // Pressing Enter then 'y' dispatches RunCommand.
        assert!(matches!(
            handle_key(&mut app, KeyEvent::from(KeyCode::Enter)),
            KeyAction::Continue
        ));
        let confirm_action = handle_key(&mut app, KeyEvent::from(KeyCode::Char('y')));
        match confirm_action {
            KeyAction::RunCommand(cmd) => assert_eq!(cmd, "rm -rf ./tmp"),
            _ => panic!("Expected RunCommand after 'y' confirmation"),
        }
        assert!(app.pending_confirm.is_none());
        assert!(app.input.is_empty());
    }

    #[test]
    fn history_navigation_preserves_draft_on_up_down() {
        let mut app = make_test_app();
        app.cmd_history = vec!["git status".to_string(), "cargo test".to_string()];
        app.input = "my draft".to_string();
        app.cursor = app.input.chars().count();

        handle_key(&mut app, KeyEvent::from(KeyCode::Up));
        assert_eq!(app.input, "cargo test");

        handle_key(&mut app, KeyEvent::from(KeyCode::Up));
        assert_eq!(app.input, "git status");

        handle_key(&mut app, KeyEvent::from(KeyCode::Down));
        assert_eq!(app.input, "cargo test");

        handle_key(&mut app, KeyEvent::from(KeyCode::Down));
        assert_eq!(app.input, "my draft");
        assert_eq!(app.history_idx, None);
    }

    #[test]
    fn actionable_failure_skips_grep_no_match_and_sigint() {
        assert!(!is_actionable_failure("ls", 0, false, ""));
        assert!(!is_actionable_failure("sleep 10", 130, true, ""));
        assert!(!is_actionable_failure("sleep 10", 137, false, ""));
        assert!(!is_actionable_failure("grep nope Cargo.toml", 1, false, ""));
        assert!(!is_actionable_failure("rg nope src/", 1, false, ""));
        assert!(is_actionable_failure("grep -z bad Cargo.toml", 2, false, "grep: invalid option"));
        assert!(is_actionable_failure("ls /nope", 2, false, "No such file or directory"));
    }

    #[test]
    fn ctrl_f_triggers_autofix_job_and_accepts_empty_input_ghost() {
        let mut app = make_test_app();
        app.offline_mode = false;
        let (tx, mut rx) = watch::channel(None);
        app.job_tx = Some(tx);
        app.last_failed = Some(FailedCommand {
            cmd: "git push".to_string(),
            exit_code: 128,
        });

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        );
        assert!(app.allow_empty_input_ghost);
        let job = rx.borrow_and_update().clone().expect("expected autofix job");
        assert!(job.immediate);
        assert!(job.intent.contains("git push"));
        assert!(job.intent.contains("exit 128"));

        // Ready event with empty input should populate ghost when allow_empty_input_ghost is true.
        if job.seq == app.seq && !app.suppress_auto_synth && (!app.input.is_empty() || app.allow_empty_input_ghost) {
            app.ghost = Some(GhostPrediction {
                cmd: "git push --set-upstream origin main".into(),
                risk: RiskLevel::Moderate,
                why: "set upstream".into(),
            });
        }
        assert!(app.accept_full_ghost());
        assert_eq!(app.input, "git push --set-upstream origin main");
        assert!(!app.allow_empty_input_ghost);
    }

    #[test]
    fn parses_bench_and_autofix_flags() {
        let args = vec![
            "--auto-fix",
            "--bench",
            "--bench-out",
            "/tmp/bench.md",
            "--local",
        ]
        .into_iter()
        .map(str::to_string);
        let parsed = parse_cli_args(args).unwrap();
        assert!(parsed.auto_fix);
        assert!(parsed.bench);
        assert_eq!(parsed.bench_out.as_deref(), Some(Path::new("/tmp/bench.md")));
        assert_eq!(parsed.overrides.provider.as_deref(), Some("local"));
    }

    #[test]
    fn parses_learn_flag_and_renders_pinned_tool_badge() {
        use ratatui::{backend::TestBackend, Terminal};

        let parsed = parse_cli_args(
            ["--learn", "agent-kb", "--learn=jq", "--local"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap();
        assert_eq!(
            parsed.learn_tools,
            vec!["agent-kb".to_string(), "jq".to_string()]
        );

        let mut app = make_test_app();
        app.cwd = PathBuf::from("/tmp");
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)
            ),
            KeyAction::LearnTool
        ));

        app.pin_tool_doc(ToolDoc {
            key: "agent-kb".into(),
            source: "--help",
            summary: "Usage: agent-kb query <text>".into(),
        });

        let backend = TestBackend::new(80, COCKPIT_ROWS);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render_cockpit(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..COCKPIT_ROWS {
            for x in 0..80 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("[Docs: agent-kb]"),
            "Missing pinned docs badge:\n{screen}"
        );

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        );
        assert!(app.pinned_tools.is_empty());
    }

    #[test]
    fn parses_wrap_watch_and_init_flags() {
        let wrap_only = parse_cli_args(["--local", "--wrap"].into_iter().map(str::to_string))
            .unwrap();
        assert!(wrap_only.wrap);
        assert!(!wrap_only.watch);
        assert_eq!(wrap_only.init_shell, None);
        assert_eq!(wrap_only.overrides.provider.as_deref(), Some("local"));

        let watch_implied_wrap =
            parse_cli_args(["--watch"].into_iter().map(str::to_string)).unwrap();
        assert!(watch_implied_wrap.wrap);
        assert!(watch_implied_wrap.watch);

        let init_bash = parse_cli_args(
            ["--local", "--init", "bash", "--learn=agent-kb", "--auto-fix"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap();
        assert_eq!(init_bash.init_shell.as_deref(), Some("bash"));
        assert!(init_bash.auto_fix);
        assert_eq!(init_bash.learn_tools, vec!["agent-kb".to_string()]);

        let assist_cli = parse_cli_args(
            ["--local", "--explain", "ss -tulnp", "--scout=check disk space"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap();
        assert_eq!(assist_cli.explain_cmd.as_deref(), Some("ss -tulnp"));
        assert_eq!(assist_cli.scout_goal.as_deref(), Some("check disk space"));

        let mut app = make_test_app();
        app.input = "?? why is my disk full".to_string();
        app.cursor = app.input.chars().count();
        match handle_key(&mut app, KeyEvent::from(KeyCode::Enter)) {
            KeyAction::RunScout(g) => assert_eq!(g, "why is my disk full"),
            _ => panic!("Expected RunScout for `??` prompt"),
        }
        assert!(matches!(
            handle_key(&mut app, KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT)),
            KeyAction::ExplainCommand
        ));
    }

    #[test]
    fn parses_scout_cli_flags_and_handles_inline_scout_commands() {
        let cli = parse_cli_args(
            [
                "--scout-depth",
                "7",
                "--scout-up=4",
                "--no-scout-home",
                "--set-scout-depth",
                "3",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .unwrap();
        assert_eq!(cli.scout_depth, Some(7));
        assert_eq!(cli.scout_up, Some(4));
        assert!(cli.no_scout_home);
        assert_eq!(cli.set_scout_depth, Some(3));

        let mut cfg = DirScoutConfig::default();
        let st = apply_inline_scout_command_with(":scout", &mut cfg, |_| true).unwrap();
        assert!(st.contains("scout d5 (up5, home=on"), "status: {st}");

        let set2 = apply_inline_scout_command_with(":scout 2 6", &mut cfg, |_| true).unwrap();
        assert_eq!(cfg.depth, 2);
        assert_eq!(cfg.up, 6);
        assert!(set2.contains("scout d2 (up6"), "set2: {set2}");

        let home_off = apply_inline_scout_command_with(":scout home off", &mut cfg, |_| true).unwrap();
        assert!(!cfg.include_home);
        assert!(home_off.contains("home=off"), "home_off: {home_off}");

        let off = apply_inline_scout_command_with(":scout off", &mut cfg, |_| true).unwrap();
        assert_eq!(cfg.depth, 0);
        assert!(off.contains("OFF"), "off: {off}");

        let on = apply_inline_scout_command_with(":scout on", &mut cfg, |_| true).unwrap();
        assert_eq!(cfg.depth, DEFAULT_SCOUT_DEPTH);
        assert!(on.contains("d5"), "on: {on}");

        assert!(apply_inline_scout_command_with(":scout 2 3 4", &mut cfg, |_| true).is_err());
        assert!(apply_inline_scout_command_with(":scout 99", &mut cfg, |_| true).is_err());
    }
}
