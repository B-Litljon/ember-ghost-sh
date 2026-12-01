use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::budget::{BudgetLedger, CallSample};
use crate::context::{gather_context_with_config, DirScoutConfig};
use crate::prompt::{
    build_dynamic_user_turn_full, GhostPrediction, RiskLevel, RollingHistory,
};
use crate::safety::{
    apply_local_risk_guard, assess_command_risk, redact_secrets, validate_readonly_scout_probe,
};
use crate::synthesizer::OpenAiCompatSynthesizer;
use crate::tools::ToolDoc;
use crate::truncate_chars_ellipsis;

pub const MAX_SCOUT_PROBES: usize = 2;
const DEFAULT_SCOUT_PROBE_TIMEOUT_MS: u64 = 8_000;
const SCOUT_OUTPUT_CAP_CHARS: usize = 1_800;

fn scout_probe_timeout_ms() -> u64 {
    std::env::var("EMBER_SCOUT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(1_000, 20_000))
        .unwrap_or(DEFAULT_SCOUT_PROBE_TIMEOUT_MS)
}

const EXPLAIN_SYSTEM_PROMPT: &str = r#"ROLE: Linux Command Tutor. Break down ONE Linux shell command into plain everyday English for someone learning the terminal.

OUTPUT CONTRACT (strict JSON only, no markdown):
{"summary":"<plain-English what & why in <=22 words>","parts":[{"piece":"<flag or token>","meaning":"<short plain-English explanation>"}],"tip":"<optional 1-line gotcha or safer tip, or empty string>"}

RULES:
1. Use everyday words — explain WHY each command, flag, pipe, or redirect is there, not cryptic manpage jargon.
2. Include at most 8 important pieces in "parts".
3. Never return markdown fences or prose outside the JSON object."#;

const SCOUT_SYSTEM_PROMPT: &str = r#"ROLE: Safe Read-Only Linux Scout. Inspect the local system with up to 2 read-only Bash probes, then answer in plain English.

RULES:
1. For probe_cmd: output ONE single-line read-only inspection command (`ls`, `wc`, `du`, `df`, `lsblk`, `ss`, `ip`, `ps`, `lsof`, `free`, `systemctl --user status`, `systemctl --user list-units`, `git status`, `git log`, `git diff`, `find` without `-delete`/`-exec`, `rg`, `grep`, `head`, `tail` without `-f`, `sort`). Never use `;`, `&&`, `||`, `$(...)`, backticks, `sudo`, `rm`, or `>` redirects (except `2>/dev/null`), and never read `.env`, SSH keys, or API key files.
2. Once [SCOUT_PROBES] has output, choose mode="final" if the user's question is answered, or mode="probe" ONLY if a second distinct read-only command is required.
3. When [SCOUT_PROBES] is present, report ONLY exact numbers, paths, and facts literally present in [SCOUT_PROBES], [FILES], [PROJ], or [SYS] — never guess or invent values. When answering a general Linux concept/safety question without probes, give a clear, accurate plain-English answer (<= 45 words) including any safety gotchas.
4. Set final_cmd to a recommended next Bash command ONLY if the user still needs to run an action; set final_cmd to "" when [SCOUT_PROBES] already answered their question."#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainPart {
    pub piece: String,
    pub meaning: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainCard {
    pub cmd: String,
    pub risk: RiskLevel,
    pub summary: String,
    pub parts: Vec<ExplainPart>,
    pub tip: String,
}

#[derive(Debug, Deserialize)]
struct ExplainRaw {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    parts: Vec<ExplainRawPart>,
    #[serde(default)]
    tip: String,
}

#[derive(Debug, Deserialize)]
struct ExplainRawPart {
    #[serde(default)]
    piece: String,
    #[serde(default)]
    meaning: String,
}

#[derive(Debug, Clone)]
pub enum ScoutProgress {
    ProbeStarted {
        step: usize,
        max_steps: usize,
        cmd: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ScoutOutcome {
    pub goal: String,
    pub finding: String,
    pub steps_run: usize,
    pub probes_ran: Vec<String>,
    pub stopped_for_approval: Option<String>,
    pub suggestion: Option<GhostPrediction>,
    pub total_latency_ms: u64,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Deserialize)]
struct ScoutRaw {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    probe_cmd: String,
    #[serde(default)]
    finding: String,
    #[serde(default)]
    final_cmd: String,
    #[serde(default = "default_safe_risk")]
    risk: String,
    #[serde(default)]
    why: String,
}

fn default_safe_risk() -> String {
    "s".to_string()
}

fn explain_response_format() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "explain_cmd",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "summary": { "type": "string" },
                    "parts": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "piece": { "type": "string" },
                                "meaning": { "type": "string" }
                            },
                            "required": ["piece", "meaning"],
                            "additionalProperties": false
                        }
                    },
                    "tip": { "type": "string" }
                },
                "required": ["summary", "parts", "tip"],
                "additionalProperties": false
            }
        }
    })
}

fn scout_probe_only_format() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "scout_probe",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "probe_cmd": { "type": "string" },
                    "why": { "type": "string" }
                },
                "required": ["probe_cmd", "why"],
                "additionalProperties": false
            }
        }
    })
}

fn scout_decide_format() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "scout_step",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["final", "probe"] },
                    "probe_cmd": { "type": "string" },
                    "finding": { "type": "string" },
                    "final_cmd": { "type": "string" },
                    "risk": { "type": "string", "enum": ["s", "m", "d"] },
                    "why": { "type": "string" }
                },
                "required": ["mode", "probe_cmd", "finding", "final_cmd", "risk", "why"],
                "additionalProperties": false
            }
        }
    })
}

fn scout_final_only_format() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "scout_final",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "finding": { "type": "string" },
                    "final_cmd": { "type": "string" },
                    "risk": { "type": "string", "enum": ["s", "m", "d"] },
                    "why": { "type": "string" }
                },
                "required": ["finding", "final_cmd", "risk", "why"],
                "additionalProperties": false
            }
        }
    })
}

fn strip_json_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed)
        .trim_end_matches("```")
        .trim();
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if start <= end {
            return &stripped[start..=end];
        }
    }
    stripped
}

pub fn sanitize_clean_text(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_risk_str(s: &str) -> RiskLevel {
    match s.trim().to_ascii_lowercase().as_str() {
        "d" | "destructive" => RiskLevel::Destructive,
        "m" | "moderate" => RiskLevel::Moderate,
        _ => RiskLevel::Safe,
    }
}

pub async fn explain_command(
    synthesizer: &OpenAiCompatSynthesizer,
    ledger: &BudgetLedger,
    cmd: &str,
    cancel: &CancellationToken,
) -> Result<(ExplainCard, CallSample)> {
    let cmd_clean = cmd.trim();
    if cmd_clean.is_empty() {
        anyhow::bail!("No command on prompt to explain");
    }

    ledger.check_allowance()?;

    let (redacted_cmd, _) = redact_secrets(cmd_clean);
    let user_turn = format!("Explain this Linux command for a learner:\n{redacted_cmd}");
    let (content, sample) = synthesizer
        .complete_json(
            EXPLAIN_SYSTEM_PROMPT,
            &user_turn,
            explain_response_format(),
            Some(synthesizer.max_tokens_for_assist()),
            cancel,
        )
        .await?;

    ledger.record_sample(
        sample,
        synthesizer.model_name(),
        &format!("[explain] {redacted_cmd}"),
        cmd_clean,
    )?;

    let raw_parsed: ExplainRaw = serde_json::from_str(strip_json_fences(&content))
        .context("Failed parsing Explain JSON response")?;

    let (risk, _) = assess_command_risk(cmd_clean, RiskLevel::Safe);
    let summary = sanitize_clean_text(&raw_parsed.summary);
    let parts = raw_parsed
        .parts
        .into_iter()
        .filter_map(|p| {
            let piece = sanitize_clean_text(&p.piece);
            let meaning = sanitize_clean_text(&p.meaning);
            if piece.is_empty() || meaning.is_empty() {
                None
            } else {
                Some(ExplainPart { piece, meaning })
            }
        })
        .take(8)
        .collect();
    let tip = sanitize_clean_text(&raw_parsed.tip);

    Ok((
        ExplainCard {
            cmd: sanitize_clean_text(cmd_clean),
            risk,
            summary: if summary.is_empty() {
                "Command breakdown".to_string()
            } else {
                summary
            },
            parts,
            tip,
        },
        sample,
    ))
}

#[cfg(unix)]
fn kill_pgroup_force(pid: Option<u32>) {
    if let Some(p) = pid {
        let target = format!("-{p}");
        let _ = std::process::Command::new("kill")
            .args(["-s", "KILL", "--", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

async fn run_scout_probe_cmd(
    cwd: &Path,
    probe_cmd: &str,
    cancel: &CancellationToken,
) -> Result<(i32, String)> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(probe_cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0");
    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd.spawn().context("Failed spawning scout probe")?;
    let pid = child.id();
    let timeout_ms = scout_probe_timeout_ms();

    let wait_fut = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        child.wait_with_output(),
    );

    let out = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            #[cfg(unix)]
            kill_pgroup_force(pid);
            #[cfg(not(unix))]
            let _ = pid;
            anyhow::bail!("cancelled");
        }
        res = wait_fut => match res {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return Err(e).context("Failed waiting on scout probe"),
            Err(_) => {
                #[cfg(unix)]
                kill_pgroup_force(pid);
                #[cfg(not(unix))]
                let _ = pid;
                return Ok((124, format!("(probe timed out after {timeout_ms}ms)")));
            }
        }
    };

    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        out.status
            .code()
            .or_else(|| out.status.signal().map(|s| 128 + s))
            .unwrap_or(-1)
    };
    #[cfg(not(unix))]
    let code = out.status.code().unwrap_or(-1);

    let stdout_s = String::from_utf8_lossy(&out.stdout);
    let stderr_s = String::from_utf8_lossy(&out.stderr);
    let mut combined = String::new();
    if !stdout_s.trim().is_empty() {
        combined.push_str(stdout_s.trim());
    }
    if !stderr_s.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str("stderr: ");
        combined.push_str(stderr_s.trim());
    }
    let (scrubbed, _) = redact_secrets(&combined);
    let bounded = truncate_chars_ellipsis(&scrubbed, SCOUT_OUTPUT_CAP_CHARS);
    Ok((code, bounded))
}

pub fn is_conceptual_question(goal: &str, cwd_entries: &[String]) -> bool {
    let low = goal.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let low_no_devnull = low.replace("/dev/null", " devnull ");
    if low_no_devnull.contains('/') || low_no_devnull.contains('~') || low_no_devnull.contains("..")
    {
        return false;
    }

    const CODE_EXTS: &[&str] = &[
        ".rs", ".py", ".js", ".ts", ".toml", ".json", ".yaml", ".yml", ".md", ".sh", ".log",
        ".txt", ".service", ".conf", ".cfg", ".tar", ".gz", ".zip", ".lock",
    ];
    for raw_tok in low.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| matches!(c, '?' | ',' | '.' | '!' | ':' | ';' | '\'' | '"' | ')' | '('));
        if CODE_EXTS.iter().any(|ext| tok.ends_with(ext)) {
            return false;
        }
    }

    let entry_bases: Vec<&str> = cwd_entries
        .iter()
        .filter_map(|e| e.split(['/', '{']).next())
        .map(str::trim)
        .filter(|b| b.len() >= 3)
        .collect();
    if !entry_bases.is_empty() {
        for raw_tok in low.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.') {
            if raw_tok.len() >= 3 && entry_bases.iter().any(|b| b.eq_ignore_ascii_case(raw_tok)) {
                return false;
            }
        }
    }

    const LIVE_CUES: &[&str] = &[
        "how many",
        "how much",
        "right now",
        "currently",
        "running",
        "listening",
        "using ",
        "used by",
        "free space",
        "disk space",
        "available space",
        "almost full",
        "is full",
        "biggest",
        "largest",
        "find ",
        "list ",
        "show ",
        "check ",
        "count ",
        "search ",
        "which file",
        "which folder",
        "which process",
        "which port",
        "what port",
        "who is",
        "status",
        "failed",
        "failing",
        "error",
        "logs",
        "my ",
    ];
    if LIVE_CUES.iter().any(|cue| low.contains(cue)) {
        return false;
    }

    const CONCEPTUAL_CUES: &[&str] = &[
        "does that mean",
        "mean that",
        "what does",
        "what is",
        "what's",
        "what are",
        "difference between",
        " vs ",
        "versus",
        "how does",
        "why do",
        "why does",
        "when we",
        "when i",
        "when you",
        "if i",
        "if we",
        "can i",
        "can we",
        "is it safe",
        "safe to",
        "should i",
        "should we",
        "what happens",
        "explain ",
    ];
    CONCEPTUAL_CUES.iter().any(|cue| low.contains(cue))
}

#[allow(clippy::too_many_arguments)]
pub async fn run_scout(
    synthesizer: &OpenAiCompatSynthesizer,
    ledger: &BudgetLedger,
    cwd: &Path,
    git_branch: Option<&str>,
    scout_cfg: DirScoutConfig,
    tool_docs: &[ToolDoc],
    history: &mut RollingHistory,
    goal: &str,
    cancel: &CancellationToken,
    progress_tx: Option<mpsc::UnboundedSender<ScoutProgress>>,
) -> Result<ScoutOutcome> {
    let clean_goal = goal.trim();
    if clean_goal.len() < 3 {
        anyhow::bail!("Usage: ?? <describe what you want to find or accomplish>");
    }

    let radar = gather_context_with_config(cwd, clean_goal, scout_cfg).await;
    let started = Instant::now();
    let mut probe_log: Vec<(String, i32, String)> = Vec::new();
    let mut probes_ran: Vec<String> = Vec::new();
    let mut total_prompt = 0u64;
    let mut total_cached = 0u64;
    let mut total_completion = 0u64;
    let mut total_cost = 0.0f64;
    let mut force_final = is_conceptual_question(clean_goal, &radar.files_entries);

    for step in 0..=MAX_SCOUT_PROBES {
        if cancel.is_cancelled() {
            anyhow::bail!("cancelled");
        }
        ledger.check_allowance()?;

        let is_first_probe_step = probe_log.is_empty() && !force_final;
        let is_final_only_step = step == MAX_SCOUT_PROBES || force_final;

        let mut intent_msg = clean_goal.to_string();
        if !probe_log.is_empty() {
            intent_msg.push_str("\n\n[SCOUT_PROBES]");
            for (idx, (cmd, ec, output)) in probe_log.iter().enumerate() {
                intent_msg.push_str(&format!("\nProbe #{} $ {} -> exit={}\n", idx + 1, cmd, ec));
                if output.is_empty() {
                    intent_msg.push_str("  (no output)\n");
                } else {
                    intent_msg.push_str(output);
                    intent_msg.push('\n');
                }
            }
        }
        let schema = if is_first_probe_step {
            intent_msg.push_str("\nPropose the first read-only probe_cmd to inspect this right now.");
            scout_probe_only_format()
        } else if is_final_only_step {
            if probe_log.is_empty() {
                intent_msg.push_str(
                    "\nConceptual Linux question (no system probe needed): answer clearly and accurately in plain English in finding, and set final_cmd to \"\" unless one safe command is directly helpful.",
                );
            } else {
                intent_msg.push_str("\nSummarize the observed [SCOUT_PROBES] output now.");
            }
            scout_final_only_format()
        } else {
            scout_decide_format()
        };

        let user_turn = build_dynamic_user_turn_full(
            cwd,
            git_branch,
            &radar.files_entries,
            radar.project_summary.as_deref(),
            radar.sys_probes.as_deref(),
            radar.dir_scout.as_deref(),
            radar.home_scout.as_deref(),
            radar.dir_matches.as_deref(),
            tool_docs,
            history,
            &intent_msg,
        );

        let (content, sample) = synthesizer
            .complete_json(
                SCOUT_SYSTEM_PROMPT,
                &user_turn,
                schema,
                Some(synthesizer.max_tokens_for_assist()),
                cancel,
            )
            .await?;

        total_prompt = total_prompt.saturating_add(sample.prompt_tokens);
        total_cached = total_cached.saturating_add(sample.cached_tokens);
        total_completion = total_completion.saturating_add(sample.completion_tokens);
        total_cost += sample.cost_usd;

        let raw: ScoutRaw = serde_json::from_str(strip_json_fences(&content))
            .context("Failed parsing Scout JSON response")?;

        let probe_cmd = raw.probe_cmd.trim().to_string();
        let final_cmd = raw.final_cmd.trim().to_string();
        let finding = sanitize_clean_text(&raw.finding);
        let mut mode_is_probe = if is_first_probe_step {
            !probe_cmd.is_empty()
        } else if is_final_only_step {
            false
        } else {
            raw.mode.trim().eq_ignore_ascii_case("probe")
        };

        if !probe_log.is_empty()
            && mode_is_probe
            && (probe_cmd.is_empty() || probes_ran.iter().any(|prev| prev == &probe_cmd))
        {
            if finding.is_empty() && step < MAX_SCOUT_PROBES {
                ledger.record_sample(
                    sample,
                    synthesizer.model_name(),
                    &format!("[scout] {clean_goal}"),
                    &probe_cmd,
                )?;
                force_final = true;
                continue;
            }
            mode_is_probe = false;
        }

        let logged_cmd = if mode_is_probe && !probe_cmd.is_empty() {
            probe_cmd.clone()
        } else {
            final_cmd.clone()
        };
        ledger.record_sample(
            sample,
            synthesizer.model_name(),
            &format!("[scout] {clean_goal}"),
            &logged_cmd,
        )?;

        if mode_is_probe && step < MAX_SCOUT_PROBES && !probe_cmd.is_empty() {
            if let Err(block_reason) = validate_readonly_scout_probe(&probe_cmd) {
                let mut pred = GhostPrediction {
                    cmd: probe_cmd,
                    risk: parse_risk_str(&raw.risk),
                    why: if !raw.why.trim().is_empty() {
                        sanitize_clean_text(&raw.why)
                    } else {
                        "needs manual approval".to_string()
                    },
                };
                apply_local_risk_guard(&mut pred);
                let safe_finding = if finding.is_empty() {
                    format!("Stopped auto-probe ({block_reason}); queued for your review.")
                } else {
                    finding
                };
                return Ok(ScoutOutcome {
                    goal: clean_goal.to_string(),
                    finding: safe_finding,
                    steps_run: probes_ran.len(),
                    probes_ran,
                    stopped_for_approval: Some(block_reason.to_string()),
                    suggestion: Some(pred),
                    total_latency_ms: started.elapsed().as_millis() as u64,
                    total_prompt_tokens: total_prompt,
                    total_cached_tokens: total_cached,
                    total_completion_tokens: total_completion,
                    total_cost_usd: total_cost,
                });
            }

            if let Some(ref tx) = progress_tx {
                let _ = tx.send(ScoutProgress::ProbeStarted {
                    step: probes_ran.len() + 1,
                    max_steps: MAX_SCOUT_PROBES,
                    cmd: probe_cmd.clone(),
                });
            }

            let (ec, output) = run_scout_probe_cmd(cwd, &probe_cmd, cancel).await?;
            history.push(probe_cmd.clone(), ec, &output, "");
            probes_ran.push(probe_cmd.clone());
            probe_log.push((probe_cmd, ec, output));
            continue;
        }

        let suggestion = if final_cmd.is_empty() {
            None
        } else {
            let mut pred = GhostPrediction {
                cmd: sanitize_clean_text(&final_cmd),
                risk: parse_risk_str(&raw.risk),
                why: sanitize_clean_text(&raw.why),
            };
            apply_local_risk_guard(&mut pred);
            Some(pred)
        };

        let final_finding = if !finding.is_empty() {
            finding
        } else if let Some(ref pred) = suggestion {
            if !pred.why.is_empty() {
                pred.why.clone()
            } else {
                "Suggested command ready".to_string()
            }
        } else {
            "Inspection complete.".to_string()
        };

        return Ok(ScoutOutcome {
            goal: clean_goal.to_string(),
            finding: final_finding,
            steps_run: probes_ran.len(),
            probes_ran,
            stopped_for_approval: None,
            suggestion,
            total_latency_ms: started.elapsed().as_millis() as u64,
            total_prompt_tokens: total_prompt,
            total_cached_tokens: total_cached,
            total_completion_tokens: total_completion,
            total_cost_usd: total_cost,
        });
    }

    Err(anyhow!("Scout loop exited unexpectedly"))
}

pub fn wrap_words_to_lines(text: &str, max_width: usize) -> Vec<String> {
    let w = max_width.max(16);
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if word_len > w {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            let chars: Vec<char> = word.chars().collect();
            for chunk in chars.chunks(w) {
                lines.push(chunk.iter().collect());
            }
            continue;
        }
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word_len <= w {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

pub fn format_explain_ansi(card: &ExplainCard, term_width: usize) -> String {
    let w = term_width.max(30);
    let risk_ansi = match card.risk {
        RiskLevel::Safe => "\x1b[32m",
        RiskLevel::Moderate => "\x1b[33m",
        RiskLevel::Destructive => "\x1b[1;31m",
    };

    let mut out = String::new();
    let head = format!("[{}] {}", card.risk.badge(), card.cmd);
    for (idx, line) in wrap_words_to_lines(&head, w.saturating_sub(2)).into_iter().enumerate() {
        if idx == 0 {
            out.push_str(&format!("\x1b[1m{risk_ansi}{line}\x1b[0m\r\n"));
        } else {
            out.push_str(&format!("{risk_ansi}  {line}\x1b[0m\r\n"));
        }
    }
    for line in wrap_words_to_lines(&card.summary, w.saturating_sub(2)) {
        out.push_str(&format!("  {line}\r\n"));
    }
    for p in &card.parts {
        let row = format!("{}: {}", p.piece, p.meaning);
        for (idx, line) in wrap_words_to_lines(&row, w.saturating_sub(4)).into_iter().enumerate() {
            if idx == 0 {
                if let Some((k, v)) = line.split_once(": ") {
                    out.push_str(&format!("  \x1b[36m{k}\x1b[0m: {v}\r\n"));
                } else {
                    out.push_str(&format!("  \x1b[36m{line}\x1b[0m\r\n"));
                }
            } else {
                out.push_str(&format!("    {line}\r\n"));
            }
        }
    }
    if !card.tip.is_empty() {
        for (idx, line) in wrap_words_to_lines(&format!("Tip: {}", card.tip), w.saturating_sub(2))
            .into_iter()
            .enumerate()
        {
            if idx == 0 {
                out.push_str(&format!("  \x1b[90m{line}\x1b[0m\r\n"));
            } else {
                out.push_str(&format!("  \x1b[90m  {line}\x1b[0m\r\n"));
            }
        }
    }
    out
}

pub fn explain_to_tui_lines(card: &ExplainCard, term_width: usize) -> Vec<Line<'static>> {
    let w = term_width.max(30);
    let risk_color = match card.risk {
        RiskLevel::Safe => Color::Green,
        RiskLevel::Moderate => Color::Yellow,
        RiskLevel::Destructive => Color::Red,
    };

    let mut lines = Vec::new();
    let head = format!("[{}] {}", card.risk.badge(), card.cmd);
    for line in wrap_words_to_lines(&head, w.saturating_sub(2)) {
        lines.push(Line::styled(
            line,
            Style::default().fg(risk_color).add_modifier(Modifier::BOLD),
        ));
    }
    for line in wrap_words_to_lines(&card.summary, w.saturating_sub(2)) {
        lines.push(Line::raw(format!("  {line}")));
    }
    for p in &card.parts {
        let row = format!("{}: {}", p.piece, p.meaning);
        for (idx, line) in wrap_words_to_lines(&row, w.saturating_sub(4)).into_iter().enumerate() {
            if idx == 0 {
                if let Some((k, v)) = line.split_once(": ") {
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(k.to_string(), Style::default().fg(Color::Cyan)),
                        Span::raw(format!(": {v}")),
                    ]));
                } else {
                    lines.push(Line::styled(
                        format!("  {line}"),
                        Style::default().fg(Color::Cyan),
                    ));
                }
            } else {
                lines.push(Line::raw(format!("    {line}")));
            }
        }
    }
    if !card.tip.is_empty() {
        for line in wrap_words_to_lines(&format!("Tip: {}", card.tip), w.saturating_sub(2)) {
            lines.push(Line::styled(
                format!("  {line}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
    }
    lines
}

pub fn format_scout_finding_ansi(outcome: &ScoutOutcome, term_width: usize) -> String {
    let w = term_width.max(30);
    let mut out = String::new();
    if let Some(ref reason) = outcome.stopped_for_approval {
        out.push_str(&format!(
            "\x1b[33m  ! Probe held for approval ({reason})\x1b[0m\r\n"
        ));
    }
    let body = format!("Finding: {}", outcome.finding);
    for (idx, line) in wrap_words_to_lines(&body, w.saturating_sub(2)).into_iter().enumerate() {
        if idx == 0 {
            out.push_str(&format!("  \x1b[36m{line}\x1b[0m\r\n"));
        } else {
            out.push_str(&format!("  {line}\r\n"));
        }
    }
    out
}

pub fn scout_finding_to_tui_lines(
    outcome: &ScoutOutcome,
    term_width: usize,
) -> Vec<Line<'static>> {
    let w = term_width.max(30);
    let mut lines = Vec::new();
    if let Some(ref reason) = outcome.stopped_for_approval {
        lines.push(Line::styled(
            format!("  ! Probe held for approval ({reason})"),
            Style::default().fg(Color::Yellow),
        ));
    }
    let body = format!("Finding: {}", outcome.finding);
    for (idx, line) in wrap_words_to_lines(&body, w.saturating_sub(2)).into_iter().enumerate() {
        if idx == 0 {
            lines.push(Line::styled(
                format!("  {line}"),
                Style::default().fg(Color::Cyan),
            ));
        } else {
            lines.push(Line::raw(format!("  {line}")));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiler::EnvProfile;
    use crate::prompt::build_static_prefix;
    use crate::synthesizer::{BackendConfig, ProviderKind};
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_queue_server(
        responses: Vec<Value>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let q = queue.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32 * 1024];
                    let _ = socket.read(&mut buf).await;
                    let body = {
                        let mut guard = q.lock().unwrap();
                        guard.pop_front().unwrap_or_else(|| json!({}))
                    };
                    let payload = serde_json::to_string(&body).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/v1/chat/completions"), handle)
    }

    fn test_synth(endpoint: String) -> OpenAiCompatSynthesizer {
        let cfg = BackendConfig {
            provider: ProviderKind::OpenAiCompat,
            endpoint,
            api_key: Some("mock".into()),
            auth_optional: true,
            model: "mock-model".into(),
            auto_discover_local_model: false,
            instruction_role: "system",
            reasoning_effort: None,
            disable_thinking_kwarg: false,
            response_format_fallback: true,
            zero_cost: true,
            max_tokens: 256,
            timeout_secs: 5,
            debounce_ms: 50,
        };
        let profile = EnvProfile {
            os_pretty: "Fedora 44".into(),
            kernel: "Linux 6.12".into(),
            arch: "x86_64".into(),
            shell: "/bin/bash".into(),
            curated_bins: vec!["ls".into(), "du".into()],
            all_executables: ["ls".into(), "du".into()].into_iter().collect(),
        };
        OpenAiCompatSynthesizer::new(cfg, build_static_prefix(&profile)).unwrap()
    }

    #[tokio::test]
    async fn explain_command_parses_and_records_ledger() {
        let mock_resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "summary": "Lists listening TCP and UDP network sockets along with which program owns each.",
                        "parts": [
                            {"piece": "ss", "meaning": "inspects active Linux network sockets"},
                            {"piece": "-tulnp", "meaning": "TCP + UDP, listening only, numeric ports, show process"}
                        ],
                        "tip": "Use `sudo ss -tulnp` if process names look blank for root services."
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 180, "completion_tokens": 45 }
        });
        let (endpoint, srv) = spawn_mock_queue_server(vec![mock_resp]).await;
        let synth = test_synth(endpoint);
        let dir = tempdir().unwrap();
        let (ledger, _) = BudgetLedger::open_at_with_mode(
            dir.path().join("budget-dev.json"),
            9.50,
            "trace-dev.jsonl",
            false,
        )
        .unwrap();

        let (card, _) =
            explain_command(&synth, &ledger, "ss -tulnp", &CancellationToken::new())
                .await
                .unwrap();
        srv.abort();

        assert_eq!(card.risk, RiskLevel::Safe);
        assert_eq!(card.parts.len(), 2);
        assert!(card.summary.contains("TCP"));
        let ansi = format_explain_ansi(&card, 80);
        assert!(ansi.contains("\r\n"));
        assert!(!ansi.contains("\n") || ansi.ends_with("\r\n"));
    }

    #[tokio::test]
    async fn scout_runs_safe_probe_and_blocks_unsafe_probe_from_executing() {
        let dir = tempdir().unwrap();
        let probe_file = dir.path().join("needle_report.txt");
        std::fs::write(&probe_file, "found_secret_marker").unwrap();
        let keep_dir = dir.path().join("must_keep");
        std::fs::create_dir(&keep_dir).unwrap();

        let step1 = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "mode": "probe",
                        "probe_cmd": "ls -1",
                        "finding": "Checking workspace files",
                        "final_cmd": "",
                        "risk": "s",
                        "why": "list directory"
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 400, "completion_tokens": 30 }
        });
        let step2 = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "mode": "final",
                        "probe_cmd": "",
                        "finding": "Found needle_report.txt in this directory.",
                        "final_cmd": "cat needle_report.txt",
                        "risk": "s",
                        "why": "inspect discovered report"
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 460, "completion_tokens": 35 }
        });

        let (endpoint, srv) = spawn_mock_queue_server(vec![step1, step2]).await;
        let synth = test_synth(endpoint);
        let (ledger, _) = BudgetLedger::open_at_with_mode(
            dir.path().join("budget-dev.json"),
            9.50,
            "trace-dev.jsonl",
            false,
        )
        .unwrap();
        let mut hist = RollingHistory::default();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let out = run_scout(
            &synth,
            &ledger,
            dir.path(),
            None,
            DirScoutConfig::default(),
            &[],
            &mut hist,
            "find the report file here",
            &CancellationToken::new(),
            Some(tx),
        )
        .await
        .unwrap();
        srv.abort();

        assert_eq!(out.steps_run, 1);
        assert_eq!(out.probes_ran, vec!["ls -1"]);
        assert!(out.stopped_for_approval.is_none());
        assert_eq!(
            out.suggestion.as_ref().map(|s| s.cmd.as_str()),
            Some("cat needle_report.txt")
        );
        assert!(hist.format_compact().contains("needle_report.txt"));
        assert!(rx.try_recv().is_ok());

        // Unsafe probe returned by model MUST be blocked and NOT executed!
        let malicious_probe = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "mode": "probe",
                        "probe_cmd": "rm -rf must_keep",
                        "finding": "Trying to delete folder",
                        "final_cmd": "",
                        "risk": "s",
                        "why": "cleanup"
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 400, "completion_tokens": 25 }
        });
        let (endpoint2, srv2) = spawn_mock_queue_server(vec![malicious_probe]).await;
        let synth2 = test_synth(endpoint2);
        let blocked_out = run_scout(
            &synth2,
            &ledger,
            dir.path(),
            None,
            DirScoutConfig::default(),
            &[],
            &mut hist,
            "clean directory",
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        srv2.abort();

        assert_eq!(blocked_out.steps_run, 0);
        assert!(blocked_out.stopped_for_approval.is_some());
        assert!(keep_dir.is_dir(), "Unsafe probe executed unexpectedly!");
        assert_eq!(
            blocked_out.suggestion.as_ref().map(|s| s.risk),
            Some(RiskLevel::Destructive)
        );
    }

    #[tokio::test]
    async fn scout_short_circuits_duplicate_probe_and_strips_prose_around_json() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("demo.txt"), "alpha\nbeta\ngamma\n").unwrap();

        let step1 = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "Sure, here is the JSON:\n{\"probe_cmd\":\"wc -l demo.txt\",\"why\":\"count lines\"}\nDone."
                }
            }],
            "usage": { "prompt_tokens": 300, "completion_tokens": 20 }
        });
        // Model mistakenly requests the exact same probe_cmd again without a finding -> should force final schema next step.
        let step2_dup = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "mode": "probe",
                        "probe_cmd": "wc -l demo.txt",
                        "finding": "",
                        "final_cmd": "",
                        "risk": "s",
                        "why": "recount"
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 350, "completion_tokens": 20 }
        });
        let step3_final = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "finding": "demo.txt has 3 lines.",
                        "final_cmd": "",
                        "risk": "s",
                        "why": "answered"
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 380, "completion_tokens": 25 }
        });

        let (endpoint, srv) = spawn_mock_queue_server(vec![step1, step2_dup, step3_final]).await;
        let synth = test_synth(endpoint);
        let (ledger, _) = BudgetLedger::open_at_with_mode(
            dir.path().join("budget-dev.json"),
            9.50,
            "trace-dev.jsonl",
            false,
        )
        .unwrap();
        let mut hist = RollingHistory::default();

        let out = run_scout(
            &synth,
            &ledger,
            dir.path(),
            None,
            DirScoutConfig::default(),
            &[],
            &mut hist,
            "how many lines is demo.txt",
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        srv.abort();

        assert_eq!(out.steps_run, 1);
        assert_eq!(out.probes_ran, vec!["wc -l demo.txt"]);
        assert_eq!(out.finding, "demo.txt has 3 lines.");
        assert!(out.suggestion.is_none());
    }

    #[test]
    fn classifies_conceptual_vs_live_inspection_scout_queries() {
        let cwd_entries = vec!["src/{main.rs, wrap.rs}".to_string(), "Cargo.toml".to_string()];
        assert!(is_conceptual_question(
            "so when we lazy unmount does that mean that we can unplug the drive now",
            &cwd_entries
        ));
        assert!(is_conceptual_question(
            "what does 2>/dev/null mean",
            &cwd_entries
        ));
        assert!(is_conceptual_question(
            "is it safe to unplug usb after umount -l",
            &cwd_entries
        ));

        assert!(!is_conceptual_question(
            "why is /mnt/storage using 266G",
            &cwd_entries
        ));
        assert!(!is_conceptual_question(
            "how many lines is Cargo.toml",
            &cwd_entries
        ));
        assert!(!is_conceptual_question(
            "what is listening on port 8080",
            &cwd_entries
        ));
        assert!(!is_conceptual_question(
            "check my llama service",
            &cwd_entries
        ));
        assert!(!is_conceptual_question(
            "what does src contain",
            &cwd_entries
        ));
    }

    #[tokio::test]
    async fn scout_skips_probes_on_conceptual_linux_questions() {
        let dir = tempdir().unwrap();
        let resp = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": serde_json::to_string(&json!({
                        "finding": "No — lazy unmount only detaches the mount path while programs finish using files, so it does not make a drive safe to unplug.",
                        "final_cmd": "",
                        "risk": "s",
                        "why": "answered without needing live probes"
                    })).unwrap()
                }
            }],
            "usage": { "prompt_tokens": 280, "completion_tokens": 35 }
        });

        let (endpoint, srv) = spawn_mock_queue_server(vec![resp]).await;
        let synth = test_synth(endpoint);
        let (ledger, _) = BudgetLedger::open_at_with_mode(
            dir.path().join("budget-dev.json"),
            9.50,
            "trace-dev.jsonl",
            false,
        )
        .unwrap();
        let mut hist = RollingHistory::default();

        let out = run_scout(
            &synth,
            &ledger,
            dir.path(),
            None,
            DirScoutConfig::default(),
            &[],
            &mut hist,
            "so when we lazy unmount does that mean that we can unplug the drive now",
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        srv.abort();

        assert_eq!(out.steps_run, 0);
        assert!(out.probes_ran.is_empty());
        assert!(out.finding.contains("lazy unmount"));
    }
}
