use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::process::Command;

use crate::profiler::EnvProfile;
use crate::safety::redact_secrets;

const MAX_TOOL_DOC_CHARS: usize = 1_400;
const HELP_TIMEOUT_MS: u64 = 1_500;
pub const MAX_PINNED_TOOLS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLookupTarget {
    pub tool: String,
    pub subcommand: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDoc {
    pub key: String,
    pub source: &'static str,
    pub summary: String,
}

const UNSAFE_HELP_TOOLS: &[&str] = &[
    "reboot", "shutdown", "poweroff", "halt", "init", "telinit", "su", "sudo", "doas", "pkexec",
    "passwd", "mkfs", "fdisk", "parted", "wipefs", "dd", "rm", "kill", "killall", "pkill",
    "yes", "sleep", "cat", "vim", "nvim", "vi", "nano", "emacs", "less", "more", "top", "htop",
    "btop", "ssh", "bash", "sh", "zsh", "fish", "python", "python3", "node",
];

// Common English words that also happen to exist as Unix binaries; ignored when scanning
// multi-word natural-language prompts (still allowed as sole 1-word lookups).
const AMBIGUOUS_ENGLISH_BINS: &[&str] = &[
    "in", "to", "by", "as", "at", "do", "if", "for", "find", "free", "kill", "sort", "cut",
    "head", "tail", "cat", "top", "who", "which", "test", "time", "read", "split", "join",
    "paste", "diff", "patch", "watch", "sleep", "clear", "reset", "true", "false", "yes", "make",
    "id", "wc", "du", "df", "ls", "cd", "cp", "mv", "rm", "env", "dir", "file", "host", "link",
    "look", "man", "more", "nice", "open", "rev", "seq", "set", "size", "stat", "sum", "sync",
    "tee", "tr", "type", "uniq", "wait", "write", "zip",
];

const PROSE_STOP_WORDS: &[&str] = &[
    "help", "all", "files", "file", "ports", "port", "memory", "ram", "disk", "now", "please",
    "info", "usage", "list", "show", "status", "version", "here", "today", "this", "that",
    "for", "the", "my", "with", "from", "into", "on", "in", "to",
];

pub fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

pub fn is_unsafe_help_tool(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.starts_with("mkfs.") || UNSAFE_HELP_TOOLS.contains(&low.as_str())
}

fn is_ambiguous_english_bin(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    AMBIGUOUS_ENGLISH_BINS.contains(&low.as_str())
}

fn is_valid_subcommand(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 40
        && !word.starts_with('-')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && !PROSE_STOP_WORDS.contains(&word.to_ascii_lowercase().as_str())
}

fn clean_token_for_lookup(raw: &str, profile: &EnvProfile) -> String {
    let base = raw.trim_matches(|c| {
        matches!(
            c,
            '\'' | '"' | '`' | ',' | ':' | ';' | '?' | '!' | '(' | ')'
        )
    });
    if !base.is_empty() && profile.all_executables.contains(base) {
        return base.to_string();
    }
    base.trim_end_matches('.').to_string()
}

pub fn detect_tool_in_input(
    input: &str,
    cursor: usize,
    profile: &EnvProfile,
) -> Option<ToolLookupTarget> {
    let mut spans: Vec<(String, usize, usize)> = Vec::new();
    let mut char_idx = 0usize;
    let mut in_tok = false;
    let mut tok_start_byte = 0usize;
    let mut tok_start_char = 0usize;

    for (b_idx, ch) in input.char_indices() {
        if ch.is_whitespace() {
            if in_tok {
                spans.push((
                    input[tok_start_byte..b_idx].to_string(),
                    tok_start_char,
                    char_idx,
                ));
                in_tok = false;
            }
        } else if !in_tok {
            in_tok = true;
            tok_start_byte = b_idx;
            tok_start_char = char_idx;
        }
        char_idx += 1;
    }
    if in_tok {
        spans.push((input[tok_start_byte..].to_string(), tok_start_char, char_idx));
    }

    if spans.is_empty() {
        return None;
    }

    if matches!(spans[0].0.as_str(), "#" | "?") {
        spans.remove(0);
    } else if spans[0].0.starts_with('#') || spans[0].0.starts_with('?') {
        spans[0].0 = spans[0].0[1..].to_string();
        spans[0].1 += 1;
        if spans[0].0.is_empty() {
            spans.remove(0);
        }
    }

    if spans.is_empty() {
        return None;
    }

    let cleaned: Vec<(String, usize, usize)> = spans
        .iter()
        .map(|(w, s, e)| (clean_token_for_lookup(w, profile), *s, *e))
        .filter(|(w, _, _)| !w.is_empty())
        .collect();

    if cleaned.is_empty() {
        return None;
    }

    // Priority 1: explicit 1-word (`ffmpeg`) or 2-word (`git worktree`) lookup.
    let w0 = &cleaned[0].0;
    if cleaned.len() == 1 {
        if is_valid_tool_name(w0)
            && profile.all_executables.contains(w0)
            && !is_unsafe_help_tool(w0)
        {
            return Some(ToolLookupTarget {
                tool: w0.clone(),
                subcommand: None,
            });
        }
        return None;
    }

    if cleaned.len() == 2
        && is_valid_tool_name(w0)
        && profile.all_executables.contains(w0)
        && !is_unsafe_help_tool(w0)
        && !is_ambiguous_english_bin(w0)
    {
        let w1 = &cleaned[1].0;
        let sub = is_valid_subcommand(w1).then(|| w1.clone());
        return Some(ToolLookupTarget {
            tool: w0.clone(),
            subcommand: sub,
        });
    }

    let is_candidate = |w: &str| {
        is_valid_tool_name(w)
            && profile.all_executables.contains(w)
            && !is_unsafe_help_tool(w)
            && !is_ambiguous_english_bin(w)
    };

    // Priority 2: token directly under/touching cursor.
    if let Some((w, _, _)) = cleaned
        .iter()
        .find(|(w, s, e)| cursor >= *s && cursor <= *e && is_candidate(w))
    {
        return Some(ToolLookupTarget {
            tool: w.clone(),
            subcommand: None,
        });
    }

    // Priority 3: non-stock PATH executable (not in curated_bins).
    if let Some((w, _, _)) = cleaned
        .iter()
        .find(|(w, _, _)| is_candidate(w) && !profile.curated_bins.iter().any(|c| c == w))
    {
        return Some(ToolLookupTarget {
            tool: w.clone(),
            subcommand: None,
        });
    }

    // Priority 4: curated executable in prompt.
    if let Some((w, _, _)) = cleaned.iter().find(|(w, _, _)| is_candidate(w)) {
        return Some(ToolLookupTarget {
            tool: w.clone(),
            subcommand: None,
        });
    }

    None
}

pub fn parse_learn_spec(raw: &str) -> Result<ToolLookupTarget> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.is_empty() {
        bail!("Flag --learn requires a tool name");
    }
    let tool = parts[0];
    if !is_valid_tool_name(tool) {
        bail!("Invalid tool name '{tool}' for --learn");
    }
    let subcommand = match parts.get(1) {
        Some(sub) => {
            if !is_valid_subcommand(sub) {
                bail!("Invalid subcommand '{sub}' for --learn '{tool}'");
            }
            Some((*sub).to_string())
        }
        None => None,
    };
    Ok(ToolLookupTarget {
        tool: tool.to_string(),
        subcommand,
    })
}

fn strip_man_overstrikes_and_ansi(raw: &str) -> String {
    let mut no_bs = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\x08' {
            no_bs.pop();
        } else if ch != '\r' {
            no_bs.push(ch);
        }
    }

    let mut out = String::with_capacity(no_bs.len());
    let mut chars = no_bs.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

pub fn clean_and_compact_help(raw: &str, max_chars: usize) -> Option<String> {
    let stripped = strip_man_overstrikes_and_ansi(raw);
    let (redacted, _) = redact_secrets(&stripped);

    let mut lines: Vec<String> = Vec::new();
    let mut last_blank = true;
    for line in redacted.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            if !last_blank {
                lines.push(String::new());
                last_blank = true;
            }
        } else {
            lines.push(trimmed_end.to_string());
            last_blank = false;
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }

    let non_ws_count: usize = lines
        .iter()
        .map(|l| l.chars().filter(|c| !c.is_whitespace()).count())
        .sum();
    if non_ws_count < 20 {
        return None;
    }

    if lines.len() <= 2 {
        let low = lines.join(" ").to_ascii_lowercase();
        if low.contains("unrecognized option")
            || low.contains("invalid option")
            || low.contains("unknown option")
            || low.contains("unknown flag")
            || low.contains("no manual entry")
        {
            return None;
        }
    }

    let suffix = "\n...[truncated]";
    let limit = max_chars.saturating_sub(suffix.len());
    let mut out = String::new();
    let mut truncated = false;

    for (idx, line) in lines.iter().enumerate() {
        let sep_len = usize::from(idx > 0);
        if out.chars().count() + sep_len + line.chars().count() > limit {
            if out.is_empty() {
                out = line.chars().take(limit).collect();
            }
            truncated = true;
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }

    if truncated {
        out.push_str(suffix);
    }
    Some(out)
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

async fn run_help_probe(bin: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("TERM", "dumb")
        .env("PAGER", "cat")
        .env("MANPAGER", "cat")
        .env("COLUMNS", "100");
    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd.spawn().ok()?;
    let child_pid = child.id();

    let output = match tokio::time::timeout(
        Duration::from_millis(HELP_TIMEOUT_MS),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return None,
        Err(_) => {
            #[cfg(unix)]
            kill_pgroup_force(child_pid);
            #[cfg(not(unix))]
            let _ = child_pid;
            return None;
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let chosen = if stdout.trim().len() >= 20 {
        stdout.as_ref()
    } else if stderr.trim().len() >= 20 {
        stderr.as_ref()
    } else {
        return None;
    };

    clean_and_compact_help(chosen, MAX_TOOL_DOC_CHARS)
}

pub async fn fetch_tool_help(target: &ToolLookupTarget) -> Result<ToolDoc> {
    if !is_valid_tool_name(&target.tool) {
        bail!("Invalid tool name '{}'", target.tool);
    }
    if is_unsafe_help_tool(&target.tool) {
        bail!(
            "Refusing to probe help for '{}' (denylisted/unsafe)",
            target.tool
        );
    }
    if which::which(&target.tool).is_err() {
        bail!("Tool '{}' not found on PATH", target.tool);
    }

    if let Some(sub) = &target.subcommand {
        let key = format!("{} {sub}", target.tool);
        if let Some(summary) = run_help_probe(&target.tool, &[sub.as_str(), "--help"]).await {
            return Ok(ToolDoc {
                key,
                source: "--help",
                summary,
            });
        }
        if let Some(summary) = run_help_probe(&target.tool, &[sub.as_str(), "-h"]).await {
            return Ok(ToolDoc {
                key,
                source: "-h",
                summary,
            });
        }
    }

    if let Some(summary) = run_help_probe(&target.tool, &["--help"]).await {
        return Ok(ToolDoc {
            key: target.tool.clone(),
            source: "--help",
            summary,
        });
    }

    if let Some(summary) = run_help_probe(&target.tool, &["-h"]).await {
        return Ok(ToolDoc {
            key: target.tool.clone(),
            source: "-h",
            summary,
        });
    }

    if which::which("man").is_ok() {
        if let Some(summary) = run_help_probe("man", &[target.tool.as_str()]).await {
            return Ok(ToolDoc {
                key: target.tool.clone(),
                source: "man",
                summary,
            });
        }
    }

    bail!("No usable --help/-h/man output found for '{}'", target.tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn mock_profile() -> EnvProfile {
        EnvProfile {
            os_pretty: "Fedora 44".into(),
            kernel: "Linux 6.12".into(),
            arch: "x86_64".into(),
            shell: "/bin/bash".into(),
            curated_bins: vec!["git".into(), "jq".into(), "rg".into()],
            all_executables: HashSet::from([
                "agent-kb".into(),
                "ffmpeg".into(),
                "git".into(),
                "jq".into(),
                "rg".into(),
                "find".into(),
                "rm".into(),
                "sudo".into(),
            ]),
        }
    }

    #[test]
    fn detects_non_stock_and_subcommand_tools_from_input() {
        let p = mock_profile();

        assert_eq!(
            detect_tool_in_input("use agent-kb to search my notes for bonsai", 42, &p),
            Some(ToolLookupTarget {
                tool: "agent-kb".into(),
                subcommand: None,
            })
        );

        assert_eq!(
            detect_tool_in_input("git worktree", 12, &p),
            Some(ToolLookupTarget {
                tool: "git".into(),
                subcommand: Some("worktree".into()),
            })
        );

        assert_eq!(
            detect_tool_in_input("ffmpeg", 6, &p),
            Some(ToolLookupTarget {
                tool: "ffmpeg".into(),
                subcommand: None,
            })
        );

        // `find` is ambiguous English in multi-word prose.
        assert_eq!(detect_tool_in_input("find big files", 14, &p), None);
        // `rm` is denylisted.
        assert_eq!(detect_tool_in_input("rm -rf /", 8, &p), None);
        // Cursor directly on `jq` selects `jq` over later tools.
        assert_eq!(
            detect_tool_in_input("# parse json with jq or rg", 20, &p),
            Some(ToolLookupTarget {
                tool: "jq".into(),
                subcommand: None,
            })
        );
    }

    #[test]
    fn compacts_ansi_and_man_overstrikes_within_limit() {
        let noisy = "\x1b[1mN\x08NA\x08AM\x08ME\x08E\x1b[0m\r\n\n\n  _\x08f_\x08o_\x08o --bar   \n";
        let extra: String = (0..120).map(|i| format!("option --opt-{i} description line\n")).collect();
        let raw = format!("{noisy}{extra}");

        let cleaned = clean_and_compact_help(&raw, 300).unwrap();
        assert!(cleaned.starts_with("NAME\n\n  foo --bar"));
        assert!(!cleaned.contains('\x1b'));
        assert!(!cleaned.contains('\x08'));
        assert!(cleaned.chars().count() <= 300);
        assert!(cleaned.ends_with("...[truncated]"));
    }

    #[tokio::test]
    async fn fetches_live_help_and_rejects_denylisted() {
        let blocked = fetch_tool_help(&ToolLookupTarget {
            tool: "sudo".into(),
            subcommand: None,
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(blocked.contains("denylisted"));

        let git_doc = fetch_tool_help(&ToolLookupTarget {
            tool: "git".into(),
            subcommand: Some("worktree".into()),
        })
        .await
        .unwrap();
        assert_eq!(git_doc.key, "git worktree");
        assert!(git_doc.summary.contains("worktree"));
        assert!(git_doc.summary.chars().count() <= MAX_TOOL_DOC_CHARS);
    }
}
