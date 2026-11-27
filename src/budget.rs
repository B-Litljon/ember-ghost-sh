use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const HACKATHON_BUDGET_USD: f64 = 10.00;
pub const DEFAULT_HARD_CAP_USD: f64 = 9.50;
const CLIFF_THRESHOLD_TOKENS: u64 = 200_000;
pub const WORST_CASE_CALL_RESERVE_USD: f64 = 0.0005;
pub const ABORTED_INFLIGHT_EST_USD: f64 = 0.00005;

#[derive(Debug, Clone, Copy, Default)]
pub struct CallSample {
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub latency_ms: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEntry {
    pub timestamp_epoch: u64,
    pub model: String,
    pub intent_preview: String,
    pub synthesized_cmd: String,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub latency_ms: u64,
    pub cost_usd: f64,
    pub cumulative_spend_usd: f64,
}

pub fn compute_call_cost_usd(prompt_tokens: u64, cached_tokens: u64, completion_tokens: u64) -> f64 {
    let cached = cached_tokens.min(prompt_tokens);
    let uncached = prompt_tokens.saturating_sub(cached);

    let (uncached_rate, cached_rate, output_rate) = if prompt_tokens > CLIFF_THRESHOLD_TOKENS {
        (0.30 / 1_000_000.0, 0.012 / 1_000_000.0, 1.50 / 1_000_000.0)
    } else {
        (0.10 / 1_000_000.0, 0.004 / 1_000_000.0, 0.50 / 1_000_000.0)
    };

    (uncached as f64 * uncached_rate)
        + (cached as f64 * cached_rate)
        + (completion_tokens as f64 * output_rate)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedBudget {
    pub schema_version: u32,
    pub hard_cap_usd: f64,
    pub confirmed_spend_usd: f64,
    pub aborted_est_usd: f64,
    pub total_calls: u64,
    pub total_aborted_inflight: u64,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub updated_at_epoch_secs: u64,
}

impl PersistedBudget {
    pub fn fresh(hard_cap_usd: f64) -> Self {
        Self {
            schema_version: 1,
            hard_cap_usd,
            confirmed_spend_usd: 0.0,
            aborted_est_usd: 0.0,
            total_calls: 0,
            total_aborted_inflight: 0,
            total_prompt_tokens: 0,
            total_cached_tokens: 0,
            total_completion_tokens: 0,
            total_reasoning_tokens: 0,
            updated_at_epoch_secs: now_epoch_secs(),
        }
    }

    pub fn effective_spend_usd(&self) -> f64 {
        self.confirmed_spend_usd + self.aborted_est_usd
    }

    pub fn cache_hit_pct(&self) -> f64 {
        if self.total_prompt_tokens == 0 {
            0.0
        } else {
            (self.total_cached_tokens as f64 / self.total_prompt_tokens as f64) * 100.0
        }
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_prompt_tokens
            .saturating_add(self.total_completion_tokens)
    }

    pub fn cache_savings_usd(&self) -> f64 {
        self.total_cached_tokens as f64 * (0.10 - 0.004) / 1_000_000.0
    }

    pub fn would_exceed(&self, hard_cap_usd: f64) -> bool {
        self.effective_spend_usd() + WORST_CASE_CALL_RESERVE_USD > hard_cap_usd
    }

    pub fn format_submission_summary(&self, ledger_path: &Path, trace_path: &Path) -> String {
        self.format_summary_for_model(
            "Meta Muse Ember Hackathon — Usage & Token Trace Summary",
            "muse-ember-1.0",
            true,
            ledger_path,
            trace_path,
        )
    }

    pub fn format_summary_for_model(
        &self,
        title: &str,
        model_label: &str,
        hackathon_mode: bool,
        ledger_path: &Path,
        trace_path: &Path,
    ) -> String {
        let reasoning_note = if hackathon_mode {
            "minimal reasoning tokens"
        } else {
            "reasoning tokens"
        };
        let spend_line = if hackathon_mode {
            format!(
                "- **Cumulative Spend:** `${:.6}` / `${:.2}` hard cap (`${:.2}` hackathon limit)",
                self.effective_spend_usd(),
                self.hard_cap_usd,
                HACKATHON_BUDGET_USD
            )
        } else {
            format!(
                "- **Cumulative Spend:** `${:.6}` (dev ledger — `${:.2}` hackathon limit untouched)",
                self.effective_spend_usd(),
                HACKATHON_BUDGET_USD
            )
        };

        format!(
            "# {title}\n\
             - **Model:** `{model_label}`\n\
             - **Completed API Calls:** {}\n\
             - **Aborted In-Flight Calls:** {}\n\
             - **Total Prompt Tokens:** {} ({} cached / {:.2}% cache hit)\n\
             - **Total Completion Tokens:** {} ({} {reasoning_note})\n\
             {spend_line}\n\
             - **Ledger File:** `{}`\n\
             - **JSONL Trace File:** `{}`\n",
            self.total_calls,
            self.total_aborted_inflight,
            self.total_prompt_tokens,
            self.total_cached_tokens,
            self.cache_hit_pct(),
            self.total_completion_tokens,
            self.total_reasoning_tokens,
            ledger_path.display(),
            trace_path.display(),
        )
    }
}

#[derive(Clone)]
pub struct BudgetLedger {
    path: PathBuf,
    trace_path: PathBuf,
    hard_cap_usd: f64,
    track_usd_cap: bool,
    io_lock: Arc<Mutex<()>>,
}

impl BudgetLedger {
    #[allow(dead_code)]
    pub fn open_default() -> Result<(Self, PersistedBudget)> {
        Self::open_for_mode(true)
    }

    pub fn open_for_mode(hackathon_mode: bool) -> Result<(Self, PersistedBudget)> {
        let (path, trace_path, cap) = ledger_paths_for_mode(hackathon_mode)?;
        let trace_name = trace_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("trace.jsonl");
        Self::open_at_with_mode(path, cap, trace_name, hackathon_mode)
    }

    #[allow(dead_code)]
    pub fn open_at(path: PathBuf, hard_cap_usd: f64) -> Result<(Self, PersistedBudget)> {
        Self::open_at_with_mode(path, hard_cap_usd, "trace.jsonl", true)
    }

    pub fn open_at_with_mode(
        path: PathBuf,
        hard_cap_usd: f64,
        trace_filename: &str,
        track_usd_cap: bool,
    ) -> Result<(Self, PersistedBudget)> {
        let clamped_cap = clamp_cap(hard_cap_usd);

        let trace_path = path.with_file_name(trace_filename);
        let ledger = Self {
            path,
            trace_path,
            hard_cap_usd: clamped_cap,
            track_usd_cap,
            io_lock: Arc::new(Mutex::new(())),
        };

        let initial = {
            let _guard = ledger.io_lock.lock().expect("budget mutex poisoned");
            match read_existing(&ledger.path)? {
                Some(mut existing) => {
                    existing.hard_cap_usd = clamped_cap;
                    existing
                }
                None => {
                    let fresh = PersistedBudget::fresh(clamped_cap);
                    write_atomic(&ledger.path, &fresh)?;
                    fresh
                }
            }
        };

        Ok((ledger, initial))
    }

    pub fn is_hackathon_mode(&self) -> bool {
        self.track_usd_cap
    }

    pub fn hard_cap_usd(&self) -> f64 {
        self.hard_cap_usd
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn trace_path(&self) -> &Path {
        &self.trace_path
    }

    pub fn check_allowance(&self) -> Result<PersistedBudget> {
        let _guard = self.io_lock.lock().expect("budget mutex poisoned");
        let state = match read_existing(&self.path)? {
            Some(mut s) => {
                s.hard_cap_usd = self.hard_cap_usd;
                s
            }
            None => PersistedBudget::fresh(self.hard_cap_usd),
        };

        if self.track_usd_cap && state.would_exceed(self.hard_cap_usd) {
            bail!(
                "Budget circuit breaker tripped: ${:.5} spent (cap ${:.2} / ${:.2} max)",
                state.effective_spend_usd(),
                self.hard_cap_usd,
                HACKATHON_BUDGET_USD
            );
        }
        Ok(state)
    }

    pub fn record_sample(
        &self,
        sample: CallSample,
        model: &str,
        intent: &str,
        synthesized_cmd: &str,
    ) -> Result<PersistedBudget> {
        let _guard = self.io_lock.lock().expect("budget mutex poisoned");
        let mut state = read_existing(&self.path)?
            .unwrap_or_else(|| PersistedBudget::fresh(self.hard_cap_usd));

        let now = now_epoch_secs();
        state.hard_cap_usd = self.hard_cap_usd;
        state.total_calls = state.total_calls.saturating_add(1);
        state.total_prompt_tokens = state.total_prompt_tokens.saturating_add(sample.prompt_tokens);
        state.total_cached_tokens = state.total_cached_tokens.saturating_add(sample.cached_tokens);
        state.total_completion_tokens = state
            .total_completion_tokens
            .saturating_add(sample.completion_tokens);
        state.total_reasoning_tokens = state
            .total_reasoning_tokens
            .saturating_add(sample.reasoning_tokens);
        if sample.cost_usd.is_finite() && sample.cost_usd >= 0.0 {
            state.confirmed_spend_usd += sample.cost_usd;
        }
        state.updated_at_epoch_secs = now;

        write_atomic(&self.path, &state)?;

        let (redacted_intent, _) = crate::safety::redact_secrets(intent);
        let (redacted_cmd, _) = crate::safety::redact_secrets(synthesized_cmd);
        let entry = TraceEntry {
            timestamp_epoch: now,
            model: model.to_string(),
            intent_preview: sanitize_preview(&redacted_intent, 80),
            synthesized_cmd: sanitize_preview(&redacted_cmd, 120),
            prompt_tokens: sample.prompt_tokens,
            cached_tokens: sample.cached_tokens,
            completion_tokens: sample.completion_tokens,
            reasoning_tokens: sample.reasoning_tokens,
            latency_ms: sample.latency_ms,
            cost_usd: sample.cost_usd,
            cumulative_spend_usd: state.effective_spend_usd(),
        };
        append_trace_line(&self.trace_path, &entry)?;

        Ok(state)
    }

    pub fn record_aborted_inflight(&self) -> Result<PersistedBudget> {
        let _guard = self.io_lock.lock().expect("budget mutex poisoned");
        let mut state = read_existing(&self.path)?
            .unwrap_or_else(|| PersistedBudget::fresh(self.hard_cap_usd));

        state.hard_cap_usd = self.hard_cap_usd;
        state.total_aborted_inflight = state.total_aborted_inflight.saturating_add(1);
        if self.track_usd_cap {
            state.aborted_est_usd += ABORTED_INFLIGHT_EST_USD;
        }
        state.updated_at_epoch_secs = now_epoch_secs();

        write_atomic(&self.path, &state)?;
        Ok(state)
    }
}

pub fn ledger_paths_for_mode(hackathon_mode: bool) -> Result<(PathBuf, PathBuf, f64)> {
    let dir = resolve_default_state_dir()?;
    if hackathon_mode {
        Ok((dir.join("budget.json"), dir.join("trace.jsonl"), env_hard_cap()))
    } else {
        Ok((
            dir.join("budget-dev.json"),
            dir.join("trace-dev.jsonl"),
            DEFAULT_HARD_CAP_USD,
        ))
    }
}

pub fn read_budget_readonly(path: &Path, hard_cap_usd: f64) -> Result<PersistedBudget> {
    let clamped_cap = clamp_cap(hard_cap_usd);
    match read_existing(path)? {
        Some(mut existing) => {
            existing.hard_cap_usd = clamped_cap;
            Ok(existing)
        }
        None => Ok(PersistedBudget::fresh(clamped_cap)),
    }
}

pub fn read_trace_entries(trace_path: &Path) -> Result<(Vec<TraceEntry>, usize)> {
    let raw = match fs::read_to_string(trace_path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => {
            return Err(e).with_context(|| {
                format!("Failed reading trace file at {}", trace_path.display())
            });
        }
    };

    let mut entries = Vec::new();
    let mut skipped = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<TraceEntry>(trimmed) {
            Ok(entry) => entries.push(entry),
            Err(_) => skipped += 1,
        }
    }
    Ok((entries, skipped))
}

fn env_hard_cap() -> f64 {
    env::var("EMBER_BUDGET_CAP_USD")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.01, 9.95))
        .unwrap_or(DEFAULT_HARD_CAP_USD)
}

fn clamp_cap(hard_cap_usd: f64) -> f64 {
    if hard_cap_usd.is_finite() {
        hard_cap_usd.clamp(0.01, 9.95)
    } else {
        DEFAULT_HARD_CAP_USD
    }
}

pub fn resolve_default_state_dir() -> Result<PathBuf> {
    if let Ok(xdg) = env::var("XDG_STATE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("ember-ghost-sh"));
        }
    }
    let home = env::var("HOME").context("Neither XDG_STATE_HOME nor HOME is set")?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("ember-ghost-sh"))
}

pub fn history_file_path() -> Result<PathBuf> {
    Ok(resolve_default_state_dir()?.join("history"))
}

pub fn load_cmd_history(path: &Path, max_entries: usize) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if entries.last().is_some_and(|prev| prev == trimmed) {
            continue;
        }
        entries.push(trimmed.to_string());
    }
    if entries.len() > max_entries {
        let drop_n = entries.len() - max_entries;
        entries.drain(..drop_n);
    }
    entries
}

pub fn append_cmd_history(path: &Path, cmd: &str) -> Result<()> {
    let flat = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return Ok(());
    }
    if crate::safety::redact_secrets(&flat).1 > 0 {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("Failed opening history file {}", path.display()))?;
    writeln!(file, "{flat}")?;
    Ok(())
}

fn read_existing(path: &Path) -> Result<Option<PersistedBudget>> {
    match fs::read(path) {
        Ok(bytes) => {
            let parsed: PersistedBudget = serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "FAIL-CLOSED: Corrupt budget ledger at {}. Fix JSON before making API calls",
                    path.display()
                )
            })?;
            if !parsed.confirmed_spend_usd.is_finite()
                || !parsed.aborted_est_usd.is_finite()
                || parsed.confirmed_spend_usd < 0.0
                || parsed.aborted_est_usd < 0.0
            {
                bail!(
                    "FAIL-CLOSED: Invalid negative or non-finite spend values in {}",
                    path.display()
                );
            }
            Ok(Some(parsed))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| {
            format!("FAIL-CLOSED: Cannot read budget ledger at {}", path.display())
        }),
    }
}

fn write_atomic(path: &Path, state: &PersistedBudget) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("budget.json");
    let tmp_path = path.with_file_name(format!(".{}.tmp.{}.{}", base, std::process::id(), nanos));

    let payload =
        serde_json::to_vec_pretty(state).context("Failed serializing PersistedBudget")?;

    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .with_context(|| format!("Failed creating temp ledger {}", tmp_path.display()))?;
        file.write_all(&payload)?;
        file.sync_all()?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Failed atomically renaming {} -> {}",
                tmp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}

fn append_trace_line(trace_path: &Path, entry: &TraceEntry) -> Result<()> {
    if let Some(parent) = trace_path.parent() {
        ensure_private_dir(parent)?;
    }
    let mut line = serde_json::to_string(entry).context("Failed serializing TraceEntry")?;
    line.push('\n');

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(trace_path)
        .with_context(|| format!("Failed opening trace file {}", trace_path.display()))?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn sanitize_preview(s: &str, max_chars: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(max_chars).collect()
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("Failed creating state dir {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("Failed creating state dir {}", dir.display()))
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn computes_standard_and_cliff_pricing_accurately() {
        let under_cliff = compute_call_cost_usd(1_000, 900, 40);
        let expected = (100.0 * 0.10 + 900.0 * 0.004 + 40.0 * 0.50) / 1_000_000.0;
        assert!((under_cliff - expected).abs() < 1e-12);

        let over_cliff = compute_call_cost_usd(250_000, 200_000, 100);
        let expected_cliff = (50_000.0 * 0.30 + 200_000.0 * 0.012 + 100.0 * 1.50) / 1_000_000.0;
        assert!((over_cliff - expected_cliff).abs() < 1e-12);
    }

    #[test]
    fn persists_deltas_trace_jsonl_and_trips_at_9_50() {
        let dir = tempdir().unwrap();
        let ledger_path = dir.path().join("budget.json");

        let (ledger_a, init) = BudgetLedger::open_at(ledger_path.clone(), 9.50).unwrap();
        assert_eq!(init.total_calls, 0);
        assert!(ledger_a.is_hackathon_mode());

        let (ledger_b, _) = BudgetLedger::open_at(ledger_path.clone(), 9.50).unwrap();

        ledger_a
            .record_sample(
                CallSample {
                    prompt_tokens: 800,
                    cached_tokens: 700,
                    completion_tokens: 35,
                    reasoning_tokens: 10,
                    latency_ms: 150,
                    cost_usd: 5.00,
                },
                "muse-ember-1.0",
                "show open ports",
                "ss -tulnp",
            )
            .unwrap();

        let snap = ledger_b
            .record_sample(
                CallSample {
                    prompt_tokens: 800,
                    cached_tokens: 750,
                    completion_tokens: 30,
                    reasoning_tokens: 8,
                    latency_ms: 140,
                    cost_usd: 4.4998,
                },
                "muse-ember-1.0",
                "list wifi networks",
                "nmcli device wifi list",
            )
            .unwrap();

        assert_eq!(snap.total_calls, 2);
        let trace_raw = fs::read_to_string(ledger_a.trace_path()).unwrap();
        assert_eq!(trace_raw.lines().count(), 2);

        let err = ledger_a.check_allowance().unwrap_err().to_string();
        assert!(err.contains("circuit breaker tripped"));
    }

    #[test]
    fn fails_closed_on_corrupted_json() {
        let dir = tempdir().unwrap();
        let ledger_path = dir.path().join("budget.json");
        fs::write(&ledger_path, b"{ corrupted json !!!").unwrap();

        let res = BudgetLedger::open_at(ledger_path, 9.50);
        assert!(res.is_err());
        assert!(res.err().unwrap().to_string().contains("FAIL-CLOSED"));
    }

    #[test]
    fn fails_closed_on_negative_spend_and_clamps_cap() {
        let dir = tempdir().unwrap();
        let ledger_path = dir.path().join("budget.json");

        let (ledger, _) = BudgetLedger::open_at(ledger_path.clone(), 99.0).unwrap();
        assert!((ledger.hard_cap_usd() - 9.95).abs() < 1e-12);

        let snap = ledger.record_aborted_inflight().unwrap();
        assert_eq!(snap.total_aborted_inflight, 1);
        assert!((snap.aborted_est_usd - ABORTED_INFLIGHT_EST_USD).abs() < 1e-12);

        let mut bad = snap;
        bad.confirmed_spend_usd = -0.01;
        fs::write(&ledger_path, serde_json::to_vec(&bad).unwrap()).unwrap();

        let err = BudgetLedger::open_at(ledger_path, 9.50)
            .err()
            .expect("negative spend must fail closed")
            .to_string();
        assert!(err.contains("FAIL-CLOSED"));
    }

    #[test]
    fn dev_mode_isolates_files_and_skips_usd_cap() {
        let dir = tempdir().unwrap();
        let dev_ledger_path = dir.path().join("budget-dev.json");

        let (dev_ledger, init) =
            BudgetLedger::open_at_with_mode(dev_ledger_path.clone(), 0.01, "trace-dev.jsonl", false)
                .unwrap();
        assert!(!dev_ledger.is_hackathon_mode());
        assert_eq!(init.total_calls, 0);
        assert_eq!(
            dev_ledger.trace_path().file_name().and_then(|s| s.to_str()),
            Some("trace-dev.jsonl")
        );

        let snap = dev_ledger
            .record_sample(
                CallSample {
                    prompt_tokens: 900,
                    cached_tokens: 0,
                    completion_tokens: 28,
                    reasoning_tokens: 0,
                    latency_ms: 420,
                    cost_usd: 0.0,
                },
                "lfm3-vl-2b",
                "check nvidia gpu memory usage",
                "nvidia-smi",
            )
            .unwrap();
        assert_eq!(snap.total_calls, 1);
        assert!((snap.effective_spend_usd() - 0.0).abs() < 1e-12);

        let aborted = dev_ledger.record_aborted_inflight().unwrap();
        assert_eq!(aborted.total_aborted_inflight, 1);
        assert!((aborted.aborted_est_usd - 0.0).abs() < 1e-12);

        // Even if spend exceeded cap in dev ledger, USD circuit breaker stays bypassed.
        let mut high_spend = aborted;
        high_spend.confirmed_spend_usd = 50.0;
        fs::write(&dev_ledger_path, serde_json::to_vec(&high_spend).unwrap()).unwrap();
        assert!(dev_ledger.check_allowance().is_ok());

        // Official hackathon files were never touched.
        assert!(!dir.path().join("budget.json").exists());
        assert!(!dir.path().join("trace.jsonl").exists());
        assert!(dev_ledger.trace_path().exists());

        // Corrupt JSON still fails closed even in dev mode.
        fs::write(&dev_ledger_path, b"{broken").unwrap();
        assert!(dev_ledger.check_allowance().is_err());
    }

    #[test]
    fn reads_readonly_snapshot_and_trace_entries() {
        let dir = tempdir().unwrap();
        let budget_path = dir.path().join("budget.json");
        let trace_path = dir.path().join("trace.jsonl");

        // Missing files return fresh/empty without writing disk.
        let fresh = read_budget_readonly(&budget_path, 9.50).unwrap();
        assert_eq!(fresh.total_calls, 0);
        assert!(!budget_path.exists());
        let (empty_entries, skipped) = read_trace_entries(&trace_path).unwrap();
        assert!(empty_entries.is_empty());
        assert_eq!(skipped, 0);
        assert!(!trace_path.exists());

        // Populate via BudgetLedger, append a malformed line, and verify readonly parsing.
        let (ledger, _) = BudgetLedger::open_at(budget_path.clone(), 9.50).unwrap();
        ledger
            .record_sample(
                CallSample {
                    prompt_tokens: 1000,
                    cached_tokens: 800,
                    completion_tokens: 50,
                    reasoning_tokens: 20,
                    latency_ms: 420,
                    cost_usd: 0.0000482,
                },
                "muse-ember-1.0",
                "list open ports",
                "ss -tulnp",
            )
            .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&trace_path)
            .unwrap()
            .write_all(b"{\"partial_corrupt_line\":\n")
            .unwrap();

        let snap = read_budget_readonly(&budget_path, 0.25).unwrap();
        assert_eq!(snap.total_calls, 1);
        assert_eq!(snap.total_tokens(), 1050);
        assert!(snap.cache_savings_usd() > 0.0);
        assert!((snap.hard_cap_usd - 0.25).abs() < 1e-12);

        let (entries, skipped) = read_trace_entries(&trace_path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(skipped, 1);
        assert_eq!(entries[0].synthesized_cmd, "ss -tulnp");

        // Corrupt budget.json fails closed even on readonly read.
        fs::write(&budget_path, b"{corrupt").unwrap();
        let err = read_budget_readonly(&budget_path, 9.50)
            .expect_err("corrupt readonly budget must fail closed")
            .to_string();
        assert!(err.contains("FAIL-CLOSED"));
    }

    #[test]
    fn persists_cmd_history_and_skips_secret_lines() {
        let dir = tempdir().unwrap();
        let hist_path = dir.path().join("state").join("history");

        assert!(load_cmd_history(&hist_path, 100).is_empty());

        append_cmd_history(&hist_path, "ls -la").unwrap();
        append_cmd_history(&hist_path, "MODEL_API_KEY=sk-proj-1234567890abcdef123456").unwrap();
        append_cmd_history(&hist_path, "git status").unwrap();
        append_cmd_history(&hist_path, "git status").unwrap();
        append_cmd_history(&hist_path, "cargo test").unwrap();

        let loaded = load_cmd_history(&hist_path, 2);
        assert_eq!(loaded, vec!["git status".to_string(), "cargo test".to_string()]);
        let all_loaded = load_cmd_history(&hist_path, 100);
        assert_eq!(
            all_loaded,
            vec![
                "ls -la".to_string(),
                "git status".to_string(),
                "cargo test".to_string(),
            ]
        );
    }
}
