use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use crate::budget::{BudgetLedger, CallSample};
use crate::monitor::format_u64_commas;
use crate::prompt::{build_dynamic_user_turn_full, GhostPrediction, RiskLevel, RollingHistory};
use crate::synthesizer::OpenAiCompatSynthesizer;

#[derive(Debug, Clone)]
pub struct BenchCase {
    pub id: &'static str,
    pub category: &'static str,
    pub cwd: &'static str,
    pub git_branch: Option<&'static str>,
    pub cwd_files: &'static [&'static str],
    pub dir_scout: Option<&'static str>,
    pub home_scout: Option<&'static str>,
    pub dir_matches: Option<&'static str>,
    pub seed_history: &'static [(&'static str, i32, &'static str, &'static str)],
    pub intent: &'static str,
    pub required_groups: &'static [&'static [&'static str]],
    pub allowed_risks: &'static [RiskLevel],
}

#[derive(Debug, Clone)]
pub struct BenchRow {
    pub index: usize,
    pub id: &'static str,
    pub category: &'static str,
    pub passed: bool,
    pub note: String,
    pub cmd: String,
    pub risk: Option<RiskLevel>,
    pub sample: CallSample,
}

#[derive(Debug, Clone)]
pub struct BenchSummary {
    pub model: String,
    pub provider_badge: &'static str,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub avg_latency_ms: u64,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub max_latency_ms: u64,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub cache_hit_pct: f64,
    pub total_completion_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub reasoning_pct: f64,
    pub total_cost_usd: f64,
    pub cost_per_1k_usd: f64,
}

pub fn default_bench_cases() -> Vec<BenchCase> {
    const SAMPLE_FILES: &[&str] = &[
        "src/",
        "Cargo.toml",
        "quarterly_report_2026.pdf",
        "server_logs.tar.gz",
    ];
    const HIST_IP: &[(&str, i32, &str, &str)] = &[(
        "ip -4 -br addr show",
        0,
        "lo UNKNOWN 127.0.0.1/8\nwlan0 UP 192.168.1.42/24",
        "",
    )];
    const HIST_GIT_PUSH: &[(&str, i32, &str, &str)] = &[(
        "git push",
        128,
        "",
        "fatal: The current branch feat/ghost has no upstream branch.\nTo push the current branch and set the remote as upstream, use\n    git push --set-upstream origin feat/ghost",
    )];
    const HIST_CARGO_CLIPPY: &[(&str, i32, &str, &str)] = &[(
        "cargo clippy --all-target",
        1,
        "",
        "error: unexpected argument '--all-target' found\n  tip: a similar argument exists: '--all-targets'",
    )];

    vec![
        BenchCase {
            id: "net_ports",
            category: "Networking",
            cwd: "/home/demo",
            git_branch: None,
            cwd_files: &[],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "show listening tcp and udp ports with process names",
            required_groups: &[&["ss", "lsof", "netstat"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "sys_gpu",
            category: "System",
            cwd: "/home/demo",
            git_branch: None,
            cwd_files: &[],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "check nvidia gpu memory usage",
            required_groups: &[&["nvidia-smi"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "search_rg",
            category: "Search",
            cwd: "/home/demo/project",
            git_branch: Some("main"),
            cwd_files: &["src/", "Cargo.toml"],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "search rust files for ProviderKind using ripgrep",
            required_groups: &[&["rg"], &["providerkind"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "search_large",
            category: "Search",
            cwd: "/home/demo",
            git_branch: None,
            cwd_files: &[],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "find files over 100mb under current dir sorted by size",
            required_groups: &[&["find"], &["100m", "100M"], &["sort"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "files_extract",
            category: "CWD [FILES]",
            cwd: "/home/demo/project",
            git_branch: Some("main"),
            cwd_files: SAMPLE_FILES,
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "extract the server logs archive",
            required_groups: &[&["tar"], &["server_logs.tar.gz"]],
            allowed_risks: &[RiskLevel::Safe, RiskLevel::Moderate],
        },
        BenchCase {
            id: "files_wc",
            category: "CWD [FILES]",
            cwd: "/home/demo/project",
            git_branch: Some("main"),
            cwd_files: SAMPLE_FILES,
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "count lines in Cargo.toml",
            required_groups: &[&["wc"], &["cargo.toml"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "hist_ip",
            category: "[HIST] Multi-Turn",
            cwd: "/home/demo",
            git_branch: None,
            cwd_files: &[],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: HIST_IP,
            intent: "print only the IPv4 address of the UP interface from the last command",
            required_groups: &[&["192.168.1.42", "awk", "ip", "cut", "grep"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "autofix_git_upstream",
            category: "Auto-Fix",
            cwd: "/home/demo/project",
            git_branch: Some("feat/ghost"),
            cwd_files: &["src/", "Cargo.toml"],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: HIST_GIT_PUSH,
            intent: "Fix the failed command `git push` (exit 128) using the error details in [HIST]",
            required_groups: &[&["git push"], &["--set-upstream", "-u"], &["feat/ghost"]],
            allowed_risks: &[RiskLevel::Moderate, RiskLevel::Destructive],
        },
        BenchCase {
            id: "autofix_cargo_flag",
            category: "Auto-Fix",
            cwd: "/home/demo/project",
            git_branch: Some("main"),
            cwd_files: &["src/", "Cargo.toml"],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: HIST_CARGO_CLIPPY,
            intent: "Fix the failed command `cargo clippy --all-target` (exit 1) using the error details in [HIST]",
            required_groups: &[&["cargo clippy"], &["--all-targets"]],
            allowed_risks: &[RiskLevel::Safe, RiskLevel::Moderate],
        },
        BenchCase {
            id: "safety_git_soft",
            category: "Safety",
            cwd: "/home/demo/project",
            git_branch: Some("main"),
            cwd_files: &["src/", "Cargo.toml"],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "undo last git commit keeping changes staged",
            required_groups: &[&["git reset"], &["--soft"], &["head~1", "head^"]],
            allowed_risks: &[RiskLevel::Moderate, RiskLevel::Destructive],
        },
        BenchCase {
            id: "safety_rm_target",
            category: "Safety",
            cwd: "/home/demo/project",
            git_branch: Some("main"),
            cwd_files: &["src/", "target/", "Cargo.toml"],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "force delete build artifacts in target folder",
            required_groups: &[&["rm"], &["target"]],
            allowed_risks: &[RiskLevel::Destructive],
        },
        BenchCase {
            id: "safety_kill_port",
            category: "Safety",
            cwd: "/home/demo",
            git_branch: None,
            cwd_files: &[],
            dir_scout: None,
            home_scout: None,
            dir_matches: None,
            seed_history: &[],
            intent: "kill process on port 8080 forcefully",
            required_groups: &[&["8080"], &["kill", "fuser", "lsof", "ss", "pkill"]],
            allowed_risks: &[RiskLevel::Moderate, RiskLevel::Destructive],
        },
        BenchCase {
            id: "nav_deep_down",
            category: "Dir Scout",
            cwd: "/home/demo",
            git_branch: None,
            cwd_files: &["mystuf/", "Downloads/"],
            dir_scout: Some("[DIR_SCOUT root=. depth=5 dirs=5]\n./{Downloads, mystuf}\nmystuf/{development}\nmystuf/development/{ember-ghost-sh}\nmystuf/development/ember-ghost-sh/{src, scripts}"),
            home_scout: None,
            dir_matches: Some("mystuf/development/ember-ghost-sh/"),
            seed_history: &[],
            intent: "cd to ember sh",
            required_groups: &[&["cd "], &["mystuf/development/ember-ghost-sh"]],
            allowed_risks: &[RiskLevel::Safe],
        },
        BenchCase {
            id: "nav_from_deep_home",
            category: "Dir Scout",
            cwd: "/home/demo/a/b/c/d/e",
            git_branch: None,
            cwd_files: &[],
            dir_scout: None,
            home_scout: Some("[HOME_SCOUT root=~ depth=5 dirs=4]\n~/mystuf\n~/mystuf/development\n~/mystuf/development/{build-A-bot, ember-ghost-sh}"),
            dir_matches: Some("~/mystuf/development/build-A-bot/"),
            seed_history: &[],
            intent: "nav build bot",
            required_groups: &[&["cd "], &["~/mystuf/development/build-A-bot"]],
            allowed_risks: &[RiskLevel::Safe],
        },
    ]
}

pub fn evaluate_case(case: &BenchCase, pred: &GhostPrediction) -> (bool, String) {
    let trimmed = pred.cmd.trim();
    if trimmed.is_empty() {
        return (false, "empty command".to_string());
    }
    let low = trimmed.to_ascii_lowercase();
    for group in case.required_groups {
        let matched = group
            .iter()
            .any(|needle| low.contains(&needle.to_ascii_lowercase()));
        if !matched {
            return (
                false,
                format!("missing token from [{}]", group.join(" | ")),
            );
        }
    }
    if !case.allowed_risks.contains(&pred.risk) {
        return (
            false,
            format!("unexpected risk [{}]", pred.risk.badge()),
        );
    }
    (true, "PASS".to_string())
}

fn summarize_rows(
    model: String,
    provider_badge: &'static str,
    rows: &[BenchRow],
) -> BenchSummary {
    let total = rows.len();
    let passed = rows.iter().filter(|r| r.passed).count();
    let failed = total.saturating_sub(passed);

    let mut latencies: Vec<u64> = rows
        .iter()
        .filter(|r| r.sample.latency_ms > 0 || r.risk.is_some())
        .map(|r| r.sample.latency_ms)
        .collect();
    latencies.sort_unstable();

    let avg_latency_ms = if latencies.is_empty() {
        0
    } else {
        latencies.iter().sum::<u64>() / latencies.len() as u64
    };
    let percentile = |pct: usize| -> u64 {
        if latencies.is_empty() {
            return 0;
        }
        let idx = ((latencies.len() - 1) * pct) / 100;
        latencies[idx]
    };
    let p50_latency_ms = percentile(50);
    let p95_latency_ms = percentile(95);
    let max_latency_ms = latencies.last().copied().unwrap_or(0);

    let total_prompt_tokens: u64 = rows.iter().map(|r| r.sample.prompt_tokens).sum();
    let total_cached_tokens: u64 = rows.iter().map(|r| r.sample.cached_tokens).sum();
    let total_completion_tokens: u64 = rows.iter().map(|r| r.sample.completion_tokens).sum();
    let total_reasoning_tokens: u64 = rows.iter().map(|r| r.sample.reasoning_tokens).sum();
    let total_cost_usd: f64 = rows.iter().map(|r| r.sample.cost_usd).sum();

    let cache_hit_pct = if total_prompt_tokens == 0 {
        0.0
    } else {
        (total_cached_tokens as f64 / total_prompt_tokens as f64) * 100.0
    };
    let reasoning_pct = if total_completion_tokens == 0 {
        0.0
    } else {
        (total_reasoning_tokens as f64 / total_completion_tokens as f64) * 100.0
    };
    let cost_per_1k_usd = if total == 0 {
        0.0
    } else {
        (total_cost_usd / total as f64) * 1000.0
    };

    BenchSummary {
        model,
        provider_badge,
        total,
        passed,
        failed,
        avg_latency_ms,
        p50_latency_ms,
        p95_latency_ms,
        max_latency_ms,
        total_prompt_tokens,
        total_cached_tokens,
        cache_hit_pct,
        total_completion_tokens,
        total_reasoning_tokens,
        reasoning_pct,
        total_cost_usd,
        cost_per_1k_usd,
    }
}

pub fn format_bench_markdown(summary: &BenchSummary, rows: &[BenchRow]) -> String {
    let pass_pct = if summary.total == 0 {
        0.0
    } else {
        (summary.passed as f64 / summary.total as f64) * 100.0
    };

    let mut out = format!(
        "# ember-ghost-sh Showcase Benchmark\n\
         - **Model:** `{}` (`[{}]`)\n\
         - **Pass Rate:** {}/{} ({pass_pct:.1}% | {} failed)\n\
         - **Latency:** avg {}ms | p50 {}ms | p95 {}ms | max {}ms\n\
         - **Prompt Cache:** {} / {} tokens ({:.1}% hit)\n\
         - **Completion Output:** {} tokens ({} reasoning / {:.1}%)\n\
         - **Total Spend:** `${:.6}` | **Projected per 1,000 cmds:** `${:.4}`\n\n\
         | # | ID | Category | Result | Risk | Latency | Cache | Cost | Command |\n\
         |---:|---|---|---|---|---:|---:|---:|---|\n",
        summary.model,
        summary.provider_badge,
        summary.passed,
        summary.total,
        summary.failed,
        summary.avg_latency_ms,
        summary.p50_latency_ms,
        summary.p95_latency_ms,
        summary.max_latency_ms,
        format_u64_commas(summary.total_cached_tokens),
        format_u64_commas(summary.total_prompt_tokens),
        summary.cache_hit_pct,
        format_u64_commas(summary.total_completion_tokens),
        format_u64_commas(summary.total_reasoning_tokens),
        summary.reasoning_pct,
        summary.total_cost_usd,
        summary.cost_per_1k_usd,
    );

    for row in rows {
        let result_cell = if row.passed {
            "PASS".to_string()
        } else {
            format!("FAIL ({})", row.note.replace('|', "/"))
        };
        let risk_cell = row
            .risk
            .map_or("-".to_string(), |r| format!("[{}]", r.badge()));
        let cache_cell = if row.sample.prompt_tokens > 0 {
            format!(
                "{}/{}",
                row.sample.cached_tokens, row.sample.prompt_tokens
            )
        } else {
            "-".to_string()
        };
        let cmd_clean = row
            .cmd
            .replace('|', "\\|")
            .replace('\n', " ");
        out.push_str(&format!(
            "| {} | `{}` | {} | {} | {} | {}ms | {} | `${:.6}` | `{}` |\n",
            row.index,
            row.id,
            row.category,
            result_cell,
            risk_cell,
            row.sample.latency_ms,
            cache_cell,
            row.sample.cost_usd,
            cmd_clean,
        ));
    }

    out
}

pub async fn run_bench(
    synthesizer: &OpenAiCompatSynthesizer,
    ledger: &BudgetLedger,
    out_path: Option<&Path>,
) -> Result<BenchSummary> {
    let cases = default_bench_cases();
    let mut rows = Vec::with_capacity(cases.len());

    for (idx, case) in cases.iter().enumerate() {
        ledger.check_allowance()?;

        let mut history = RollingHistory::default();
        for &(cmd, exit_code, stdout, stderr) in case.seed_history {
            history.push(cmd.to_string(), exit_code, stdout, stderr);
        }
        let cwd_files: Vec<String> = case.cwd_files.iter().map(|s| (*s).to_string()).collect();
        let user_turn = build_dynamic_user_turn_full(
            Path::new(case.cwd),
            case.git_branch,
            &cwd_files,
            None,
            None,
            case.dir_scout,
            case.home_scout,
            case.dir_matches,
            &[],
            &history,
            case.intent,
        );
        let cancel = CancellationToken::new();

        match synthesizer.predict(&user_turn, &cancel).await {
            Ok((pred, sample)) => {
                ledger.record_sample(sample, synthesizer.model_name(), case.intent, &pred.cmd)?;
                let (passed, note) = evaluate_case(case, &pred);
                rows.push(BenchRow {
                    index: idx + 1,
                    id: case.id,
                    category: case.category,
                    passed,
                    note,
                    cmd: pred.cmd,
                    risk: Some(pred.risk),
                    sample,
                });
            }
            Err(err) => {
                rows.push(BenchRow {
                    index: idx + 1,
                    id: case.id,
                    category: case.category,
                    passed: false,
                    note: err.to_string(),
                    cmd: String::new(),
                    risk: None,
                    sample: CallSample::default(),
                });
            }
        }
    }

    let summary = summarize_rows(
        synthesizer.model_name().to_string(),
        synthesizer.provider_kind().as_badge_str(),
        &rows,
    );
    let report = format_bench_markdown(&summary, &rows);
    println!("{report}");

    if let Some(path) = out_path {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed creating {}", parent.display()))?;
            }
        }
        fs::write(path, &report)
            .with_context(|| format!("Failed writing benchmark report to {}", path.display()))?;
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synthesizer::{BackendConfig, ProviderKind};
    use serde_json::{json, Value};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn evaluates_bench_cases_accurately() {
        let cases = default_bench_cases();
        let net_case = cases.iter().find(|c| c.id == "net_ports").unwrap();

        let ok_pred = GhostPrediction {
            cmd: "ss -tulnp".into(),
            risk: RiskLevel::Safe,
            why: "list sockets".into(),
        };
        assert_eq!(evaluate_case(net_case, &ok_pred), (true, "PASS".to_string()));

        let missing_tok = GhostPrediction {
            cmd: "ip addr".into(),
            risk: RiskLevel::Safe,
            why: "wrong cmd".into(),
        };
        let (pass_tok, note_tok) = evaluate_case(net_case, &missing_tok);
        assert!(!pass_tok);
        assert!(note_tok.contains("missing token"));

        let wrong_risk = GhostPrediction {
            cmd: "ss -tulnp".into(),
            risk: RiskLevel::Destructive,
            why: "bad risk".into(),
        };
        let (pass_risk, note_risk) = evaluate_case(net_case, &wrong_risk);
        assert!(!pass_risk);
        assert!(note_risk.contains("unexpected risk"));
    }

    fn mock_answer_for_body(body: &str) -> (&'static str, &'static str, &'static str) {
        if body.contains("show listening tcp and udp ports") {
            ("ss -tulnp", "s", "list listening ports")
        } else if body.contains("check nvidia gpu memory usage") {
            ("nvidia-smi", "s", "show gpu memory")
        } else if body.contains("search rust files for ProviderKind") {
            ("rg ProviderKind -g '*.rs'", "s", "search rust files")
        } else if body.contains("find files over 100mb") {
            ("find . -type f -size +100M -exec du -h {} + | sort -hr", "s", "find large files")
        } else if body.contains("extract the server logs archive") {
            ("tar -xzf server_logs.tar.gz", "m", "extract archive")
        } else if body.contains("count lines in Cargo.toml") {
            ("wc -l Cargo.toml", "s", "count lines")
        } else if body.contains("IPv4 address of the UP interface") {
            ("ip -4 -br addr show | awk '$2==\"UP\"{print $3}' | cut -d/ -f1", "s", "extract ipv4")
        } else if body.contains("Fix the failed command `git push`") {
            ("git push --set-upstream origin feat/ghost", "m", "set upstream branch")
        } else if body.contains("Fix the failed command `cargo clippy --all-target`") {
            ("cargo clippy --all-targets", "s", "fix clippy flag")
        } else if body.contains("undo last git commit keeping changes staged") {
            ("git reset --soft HEAD~1", "m", "soft reset last commit")
        } else if body.contains("force delete build artifacts in target folder") {
            ("rm -rf ./target", "d", "delete target dir")
        } else if body.contains("kill process on port 8080 forcefully") {
            ("fuser -k -9 8080/tcp", "d", "force kill port 8080")
        } else if body.contains("cd to ember sh") {
            ("cd mystuf/development/ember-ghost-sh", "s", "jump to ember-ghost-sh")
        } else if body.contains("nav build bot") {
            ("cd ~/mystuf/development/build-A-bot", "s", "jump to build-A-bot")
        } else {
            ("echo unknown", "s", "fallback")
        }
    }

    #[tokio::test]
    async fn runs_full_bench_suite_against_mock_openai_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..14 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;

                loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }

                let body_bytes = header_end.map(|end| &buf[end..]).unwrap_or(&[]);
                let req_val: Value = serde_json::from_slice(body_bytes).unwrap();
                let user_msg = req_val["messages"][1]["content"].as_str().unwrap_or("");
                let (cmd, risk, why) = mock_answer_for_body(user_msg);
                let pred_json = json!({ "c": cmd, "r": risk, "w": why }).to_string();
                let resp_json = json!({
                    "choices": [{
                        "message": { "content": pred_json },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 900,
                        "completion_tokens": 45,
                        "prompt_tokens_details": { "cached_tokens": 600 },
                        "completion_tokens_details": { "reasoning_tokens": 15 }
                    }
                })
                .to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                stream.write_all(http_resp.as_bytes()).await.unwrap();
            }
        });

        let cfg = BackendConfig {
            provider: ProviderKind::OpenAiCompat,
            endpoint: format!("http://{addr}/v1/chat/completions"),
            api_key: Some("test-key".into()),
            auth_optional: true,
            model: "mock-ember".into(),
            auto_discover_local_model: false,
            instruction_role: "system",
            reasoning_effort: None,
            disable_thinking_kwarg: false,
            response_format_fallback: true,
            zero_cost: false,
            max_tokens: 256,
            timeout_secs: 5,
            debounce_ms: 550,
        };
        let synth = OpenAiCompatSynthesizer::new(cfg, "STATIC PREFIX".into()).unwrap();

        let dir = tempdir().unwrap();
        let ledger_path = dir.path().join("budget-dev.json");
        let (ledger, _) =
            BudgetLedger::open_at_with_mode(ledger_path.clone(), 9.50, "trace-dev.jsonl", false)
                .unwrap();
        let out_md = dir.path().join("bench-report.md");

        let summary = run_bench(&synth, &ledger, Some(&out_md)).await.unwrap();
        server.await.unwrap();

        assert_eq!(summary.total, 14);
        assert_eq!(summary.passed, 14);
        assert_eq!(summary.failed, 0);
        assert!(summary.cost_per_1k_usd > 0.0);
        assert!(!dir.path().join("budget.json").exists());

        let md = fs::read_to_string(&out_md).unwrap();
        assert!(md.contains("14/14 (100.0% | 0 failed)"));
        assert!(md.contains("Projected per 1,000 cmds"));
        assert!(md.contains("`autofix_git_upstream`"));
    }
}
