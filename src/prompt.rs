use std::collections::VecDeque;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::profiler::EnvProfile;

const MAX_HISTORY_TURNS: usize = 6;
const HEAD_LINES: usize = 8;
const TAIL_LINES: usize = 8;
const MAX_STREAM_CHARS: usize = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RiskLevel {
    #[serde(rename = "s", alias = "safe")]
    Safe,
    #[serde(rename = "m", alias = "moderate")]
    Moderate,
    #[serde(rename = "d", alias = "destructive")]
    Destructive,
}

impl RiskLevel {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Safe => "SAFE",
            Self::Moderate => "MOD",
            Self::Destructive => "DESTRUCTIVE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhostPrediction {
    #[serde(rename = "c", alias = "cmd")]
    pub cmd: String,
    #[serde(rename = "r", alias = "risk")]
    pub risk: RiskLevel,
    #[serde(rename = "w", alias = "why")]
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct CommandRecord {
    pub cmd: String,
    pub exit_code: i32,
    pub stdout_snippet: String,
    pub stderr_snippet: String,
}

#[derive(Debug, Default, Clone)]
pub struct RollingHistory {
    turns: VecDeque<CommandRecord>,
}

impl RollingHistory {
    pub fn push(&mut self, cmd: String, exit_code: i32, stdout: &str, stderr: &str) -> usize {
        if self.turns.len() >= MAX_HISTORY_TURNS {
            self.turns.pop_front();
        }
        let (clean_cmd, c1) = crate::safety::redact_secrets(&cmd);
        let (clean_out, c2) = crate::safety::redact_secrets(stdout);
        let (clean_err, c3) = crate::safety::redact_secrets(stderr);
        self.turns.push_back(CommandRecord {
            cmd: clean_cmd,
            exit_code,
            stdout_snippet: truncate_head_tail(&clean_out, HEAD_LINES, TAIL_LINES, MAX_STREAM_CHARS),
            stderr_snippet: truncate_head_tail(&clean_err, HEAD_LINES, TAIL_LINES, MAX_STREAM_CHARS),
        });
        c1 + c2 + c3
    }

    pub fn len(&self) -> usize {
        self.turns.len()
    }

    pub fn format_compact(&self) -> String {
        if self.turns.is_empty() {
            return "none".to_string();
        }
        let mut out = String::new();
        for (idx, turn) in self.turns.iter().enumerate() {
            out.push_str(&format!(
                "#{} $ {} -> exit={}\n",
                idx + 1,
                turn.cmd,
                turn.exit_code
            ));
            if !turn.stdout_snippet.is_empty() {
                out.push_str("  out: ");
                out.push_str(&turn.stdout_snippet.replace('\n', "\n       "));
                out.push('\n');
            }
            if !turn.stderr_snippet.is_empty() {
                out.push_str("  err: ");
                out.push_str(&turn.stderr_snippet.replace('\n', "\n       "));
                out.push('\n');
            }
        }
        out
    }
}

pub fn build_static_prefix(profile: &EnvProfile) -> String {
    format!(
        r#"ROLE: Ghost-Text Shell Synthesizer. Convert natural-language terminal intent into ONE executable Bash one-liner using ONLY tools present in INSTALLED_TOOLS or POSIX builtins.

OUTPUT CONTRACT (strict JSON only, no markdown):
{{"c":"<command>","r":"<s|m|d>","w":"<max 8 words>"}}

RISK RUBRIC:
- "s": read-only inspection, listing, searching, non-intrusive network queries.
- "m": creates/writes files, installs packages, restarts services, active port scans, git commits.
- "d": deletes/overwrites existing data, kills processes, resets git worktree, disk/partition ops.

RULES:
1. Prefer modern tools when listed in INSTALLED_TOOLS (e.g., `ip` over `ifconfig`, `ss` over `netstat`, `rg` over `grep`), and use exact syntax from [TOOL_DOCS] whenever provided.
2. Resolve pronouns and partial/fuzzy folder names using exact paths, units, and toolchains from [DIR_SCOUT], [HOME_SCOUT], [ANCESTOR_SCOUT], [DIR_MATCHES], [FILES], [PROJ], [SYS], and [HIST]. For cd/navigation, emit direct `cd <exact_path>` (shell-quoting spaces or special characters) from the scouted paths rather than guessing or running `find`/`fd` unless no matching directory is listed. Run Rust tasks via `cargo <subcmd>`; query [SYS] user_units via `systemctl --user <subcmd> <unit>`.
3. Single-line Bash syntax only; never wrap in backticks or add trailing newlines.
4. Keep "w" <= 8 words.

FEW-SHOT EXAMPLES:
[HOME_SCOUT root=~ depth=5 dirs=2]
~/mystuf/development/{{build-A-bot, ember-ghost-sh}}
[CWD] /home/demo/a/b/c/d/e
[HIST] none
[INTENT] cd to ember sh
{{"c":"cd ~/mystuf/development/ember-ghost-sh","r":"s","w":"jump to ember-ghost-sh directory"}}

[HIST] none
[INTENT] read networks available and list them back
{{"c":"nmcli device wifi list","r":"s","w":"scan and list visible Wi-Fi networks"}}

[HIST] #1 $ ip -4 -br addr show -> exit=0
  out: lo UNKNOWN 127.0.0.1/8
       wlan0 UP 192.168.1.42/24
[INTENT] now scan that subnet without ping and save live IPs to hosts.txt
{{"c":"nmap -sn -Pn 192.168.1.0/24 -oG - | awk '/Up$/{{print $2}}' > hosts.txt","r":"m","w":"no-ping host discovery saved to hosts.txt"}}

[HIST] none
[INTENT] show listening tcp and udp ports with process names
{{"c":"ss -tulnp","r":"s","w":"list listening TCP/UDP sockets and processes"}}

[HIST] none
[INTENT] find files over 100mb under current dir sorted by size
{{"c":"find . -type f -size +100M -exec du -h {{}} + | sort -hr","r":"s","w":"find and rank files exceeding 100MB"}}

[HIST] none
[INTENT] force delete build artifacts in target folder
{{"c":"rm -rf ./target","r":"d","w":"recursively remove ./target directory"}}

[ENV]
{manifest}"#,
        manifest = profile.to_static_manifest()
    )
}

fn format_cwd_files(files: &[String], max_chars: usize) -> String {
    if files.is_empty() {
        return "none".to_string();
    }
    let mut out = String::new();
    for (idx, item) in files.iter().enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        let extra = sep.len() + item.len();
        if !out.is_empty() && out.len() + extra > max_chars.saturating_sub(14) {
            let remaining = files.len() - idx;
            if remaining > 0 {
                out.push_str(&format!(", (+{remaining} more)"));
            }
            break;
        }
        out.push_str(sep);
        out.push_str(item);
    }
    if out.is_empty() {
        files[0].chars().take(max_chars).collect()
    } else {
        out
    }
}

fn format_tool_docs_block(tool_docs: &[crate::tools::ToolDoc]) -> String {
    if tool_docs.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n[TOOL_DOCS]");
    for doc in tool_docs {
        out.push_str(&format!("\n### {} ({})\n{}", doc.key, doc.source, doc.summary));
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn build_dynamic_user_turn_full(
    cwd: &Path,
    git_branch: Option<&str>,
    cwd_files: &[String],
    proj_line: Option<&str>,
    sys_block: Option<&str>,
    dir_scout_block: Option<&str>,
    home_scout_block: Option<&str>,
    dir_matches_line: Option<&str>,
    tool_docs: &[crate::tools::ToolDoc],
    history: &RollingHistory,
    intent: &str,
) -> String {
    let mut out = String::new();
    // Place stable [HOME_SCOUT]/[ANCESTOR_SCOUT] at byte 0 so prompt caching survives `cd` and [HIST] updates.
    if let Some(hs) = home_scout_block.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(hs);
        out.push('\n');
    }
    out.push_str(&format!(
        "[CWD] {}\n[GIT] {}",
        cwd.display(),
        git_branch.unwrap_or("none"),
    ));
    if let Some(ds) = dir_scout_block.map(str::trim).filter(|s| !s.is_empty()) {
        out.push('\n');
        out.push_str(ds);
    }
    out.push_str("\n[FILES] ");
    out.push_str(&format_cwd_files(cwd_files, 520));
    if let Some(proj) = proj_line.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n[PROJ] ");
        out.push_str(proj);
    }
    if let Some(sys) = sys_block.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n[SYS]\n");
        out.push_str(sys);
    }
    out.push_str(&format_tool_docs_block(tool_docs));
    out.push_str("\n[HIST]\n");
    out.push_str(&history.format_compact());
    if let Some(dm) = dir_matches_line.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n[DIR_MATCHES] ");
        out.push_str(dm);
    }
    out.push_str("\n[INTENT] ");
    out.push_str(intent.trim());
    out
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_dynamic_user_turn_with_radar(
    cwd: &Path,
    git_branch: Option<&str>,
    cwd_files: &[String],
    proj_line: Option<&str>,
    sys_block: Option<&str>,
    tool_docs: &[crate::tools::ToolDoc],
    history: &RollingHistory,
    intent: &str,
) -> String {
    build_dynamic_user_turn_full(
        cwd,
        git_branch,
        cwd_files,
        proj_line,
        sys_block,
        None,
        None,
        None,
        tool_docs,
        history,
        intent,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn build_dynamic_user_turn(
    cwd: &Path,
    git_branch: Option<&str>,
    cwd_files: &[String],
    tool_docs: &[crate::tools::ToolDoc],
    history: &RollingHistory,
    intent: &str,
) -> String {
    build_dynamic_user_turn_with_radar(
        cwd,
        git_branch,
        cwd_files,
        None,
        None,
        tool_docs,
        history,
        intent,
    )
}

pub fn ghost_response_format() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "ghost_cmd",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "c": { "type": "string" },
                    "r": { "type": "string", "enum": ["s", "m", "d"] },
                    "w": { "type": "string" }
                },
                "required": ["c", "r", "w"],
                "additionalProperties": false
            }
        }
    })
}

fn truncate_head_tail(raw: &str, head_n: usize, tail_n: usize, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let joined = if lines.len() <= head_n + tail_n {
        trimmed.to_string()
    } else {
        let head = lines[..head_n].join("\n");
        let tail = lines[lines.len() - tail_n..].join("\n");
        format!(
            "{}\n... [{} lines omitted] ...\n{}",
            head,
            lines.len() - (head_n + tail_n),
            tail
        )
    };

    if joined.chars().count() <= max_chars {
        joined
    } else {
        let clipped: String = joined.chars().take(max_chars).collect();
        format!("{}...[truncated]", clipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_long_multiline_output_cleanly() {
        let mut lines = Vec::new();
        for i in 1..=30 {
            lines.push(format!("line {}", i));
        }
        let raw = lines.join("\n");
        let mut hist = RollingHistory::default();
        hist.push("seq 1 30".into(), 0, &raw, "");
        let formatted = hist.format_compact();
        assert!(formatted.contains("line 1"));
        assert!(formatted.contains("14 lines omitted"));
        assert!(formatted.contains("line 30"));
    }

    #[test]
    fn redacts_secrets_in_rolling_history() {
        let mut hist = RollingHistory::default();
        let count = hist.push(
            "MODEL_API_KEY=secret_cmd_value_123 echo hi".into(),
            0,
            "HF_TOKEN=\"hf_1234567890abcdefghijklmnop\"",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjMifQ.abcdef1234567890",
        );
        assert!(count >= 3);
        let formatted = hist.format_compact();
        assert!(!formatted.contains("secret_cmd_value_123"));
        assert!(!formatted.contains("hf_1234567890abcdefghijklmnop"));
        assert!(!formatted.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"));
        assert!(formatted.contains("[REDACTED]"));
    }

    #[test]
    fn dynamic_user_turn_includes_bounded_files() {
        let hist = RollingHistory::default();
        let files: Vec<String> = (0..40).map(|i| format!("long_filename_entry_{i:02}.rs")).collect();
        let turn = build_dynamic_user_turn(
            Path::new("/tmp/proj"),
            Some("main"),
            &files,
            &[],
            &hist,
            "inspect files",
        );
        assert!(turn.contains("[FILES] long_filename_entry_00.rs"));
        assert!(!turn.contains("[TOOL_DOCS]"));
        assert!(turn.contains("more)"));
        let files_line = turn
            .lines()
            .find(|l| l.starts_with("[FILES] "))
            .expect("missing [FILES] line");
        assert!(files_line.len() <= 540);
        assert!(!turn.contains("[PROJ]"));
        assert!(!turn.contains("[SYS]"));

        let radar_turn = build_dynamic_user_turn_with_radar(
            Path::new("/tmp/proj"),
            Some("main"),
            &["mystuf/{development/}".into()],
            Some("rust(Cargo.toml -> cargo) | git:clean"),
            Some("user_units: llama-server.service(running)"),
            &[],
            &hist,
            "restart llama server",
        );
        assert!(radar_turn.contains("[PROJ] rust(Cargo.toml -> cargo) | git:clean"));
        assert!(radar_turn.contains("[SYS]\nuser_units: llama-server.service(running)"));

        let empty_turn = build_dynamic_user_turn(
            Path::new("/tmp/proj"),
            None,
            &[],
            &[],
            &hist,
            "ls",
        );
        assert!(empty_turn.contains("[FILES] none"));
    }

    #[test]
    fn dynamic_user_turn_omits_or_includes_tool_docs() {
        let hist = RollingHistory::default();
        let bare = build_dynamic_user_turn(Path::new("/tmp"), None, &[], &[], &hist, "run job");
        assert!(!bare.contains("[TOOL_DOCS]"));

        let docs = vec![crate::tools::ToolDoc {
            key: "agent-kb".into(),
            source: "--help",
            summary: "Usage: agent-kb query <text> --budget small|medium|deep".into(),
        }];
        let with_docs =
            build_dynamic_user_turn(Path::new("/tmp"), None, &[], &docs, &hist, "search kb");
        assert!(with_docs.contains("[TOOL_DOCS]\n### agent-kb (--help)\nUsage: agent-kb query"));
    }

    #[test]
    fn dynamic_user_turn_full_places_home_scout_first_for_prefix_caching() {
        let hist = RollingHistory::default();
        let turn = build_dynamic_user_turn_full(
            Path::new("/home/user/deep"),
            Some("main"),
            &["src/".into()],
            Some("rust(Cargo.toml -> cargo)"),
            None,
            Some("[DIR_SCOUT root=. depth=5 dirs=2]\n./{src, tests}"),
            Some("[HOME_SCOUT root=~ depth=5 dirs=3]\n~/mystuf/development"),
            Some("~/mystuf/development/ember-ghost-sh/"),
            &[],
            &hist,
            "cd to ember sh",
        );

        let home_pos = turn.find("[HOME_SCOUT").unwrap();
        let cwd_pos = turn.find("[CWD]").unwrap();
        let git_pos = turn.find("[GIT]").unwrap();
        let dir_pos = turn.find("[DIR_SCOUT").unwrap();
        let files_pos = turn.find("[FILES]").unwrap();
        let hist_pos = turn.find("[HIST]").unwrap();
        let match_pos = turn.find("[DIR_MATCHES]").unwrap();
        let intent_pos = turn.find("[INTENT]").unwrap();

        assert_eq!(home_pos, 0);
        assert!(home_pos < cwd_pos);
        assert!(cwd_pos < git_pos);
        assert!(git_pos < dir_pos);
        assert!(dir_pos < files_pos);
        assert!(files_pos < hist_pos);
        assert!(hist_pos < match_pos);
        assert!(match_pos < intent_pos);
    }
}
