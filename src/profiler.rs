use std::collections::{BTreeSet, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

const CURATED_TOOLS: &[&str] = &[
    // Networking & discovery
    "ip", "ss", "nmcli", "nmap", "ping", "dig", "curl", "wget", "nc", "tcpdump", "traceroute",
    "tailscale", "ssh", "scp", "rsync", "ufw", "firewall-cmd",
    // Search, text & structured data
    "rg", "fd", "fzf", "jq", "yq", "sed", "awk", "grep", "find", "xargs", "sort", "uniq", "cut",
    "tr", "head", "tail", "wc", "tee", "bat",
    // System, processes & storage
    "ps", "pgrep", "pkill", "kill", "lsof", "htop", "btop", "free", "df", "du", "lsblk",
    "findmnt", "uname", "systemctl", "journalctl", "dmesg", "lsusb", "lspci", "nvidia-smi", "tar", "zstd",
    "gzip", "unzip",
    // Git, containers & dev toolchains
    "git", "gh", "docker", "podman", "kubectl", "tmux", "cargo", "rustc", "python3", "uv",
    "pip", "node", "npm", "pnpm", "sqlite3", "psql", "make", "cmake", "gcc",
    // Package managers
    "dnf", "rpm", "flatpak", "apt", "pacman", "brew",
];

const SHELL_BUILTINS: &[&str] = &[
    "cd", "pwd", "echo", "printf", "export", "unset", "alias", "unalias", "source", ".",
    "history", "jobs", "fg", "bg", "exit", "clear", "true", "false", "test", "[", "type",
    "which", "ulimit", "umask", "wait", "read", "eval", "exec", "set",
];

// Natural-language prose cue words; omits shell subcommands like "commit" so `git commit` stays literal.
const NL_CUE_WORDS: &[&str] = &[
    "the", "a", "an", "all", "my", "this", "that", "these", "those", "from", "into", "with",
    "without", "for", "of", "on", "in", "to", "by", "over", "under", "larger", "bigger",
    "smaller", "older", "newer", "than", "last", "recent", "running", "open", "listening",
    "using", "port", "ports", "process", "processes", "files", "file", "folder", "folders",
    "directory", "directories", "memory", "ram", "disk", "space", "network", "wifi", "changes",
    "staged", "commits", "containers", "container", "times", "every", "only", "how", "what",
    "where", "which", "why", "me", "it", "them", "keep", "keeping", "undo", "delete", "remove",
    "show", "list", "print", "check", "count", "sort", "sorted", "size", "sizes", "name",
    "names", "today", "ago", "compress", "extract", "search", "replace", "big", "large",
    "empty", "duplicate", "modified", "nav", "navigate", "goto", "jump",
];

fn is_nl_cue(token: &str) -> bool {
    let norm = token
        .trim_end_matches(['?', ',', '.', '!'])
        .to_ascii_lowercase();
    !norm.is_empty() && NL_CUE_WORDS.contains(&norm.as_str())
}

fn is_file_or_lookup_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "cd" | "mkdir"
            | "rmdir"
            | "touch"
            | "rm"
            | "mv"
            | "cp"
            | "cat"
            | "less"
            | "more"
            | "vim"
            | "nvim"
            | "vi"
            | "nano"
            | "man"
            | "which"
            | "type"
            | "export"
            | "alias"
            | "unset"
            | "source"
            | "."
            | "ls"
    )
}

fn is_known_subcmd_pair(cmd: &str, sub: &str) -> bool {
    match cmd {
        "git" => matches!(
            sub,
            "status"
                | "diff"
                | "log"
                | "add"
                | "commit"
                | "push"
                | "pull"
                | "fetch"
                | "checkout"
                | "switch"
                | "branch"
                | "merge"
                | "rebase"
                | "stash"
                | "reset"
                | "restore"
                | "tag"
                | "clone"
                | "init"
                | "show"
                | "remote"
                | "blame"
                | "clean"
                | "mv"
                | "rm"
                | "config"
                | "worktree"
        ),
        "docker" | "podman" => matches!(
            sub,
            "ps" | "images"
                | "logs"
                | "exec"
                | "run"
                | "build"
                | "up"
                | "down"
                | "compose"
                | "start"
                | "stop"
                | "restart"
                | "rm"
                | "rmi"
                | "pull"
                | "push"
                | "inspect"
                | "stats"
        ),
        "cargo" => matches!(
            sub,
            "build"
                | "run"
                | "test"
                | "check"
                | "clippy"
                | "fmt"
                | "clean"
                | "update"
                | "add"
                | "doc"
                | "bench"
                | "install"
                | "tree"
        ),
        "systemctl" => matches!(
            sub,
            "status"
                | "start"
                | "stop"
                | "restart"
                | "reload"
                | "enable"
                | "disable"
                | "cat"
                | "is-active"
                | "list-units"
        ),
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct EnvProfile {
    pub os_pretty: String,
    pub kernel: String,
    pub arch: String,
    pub shell: String,
    pub curated_bins: Vec<String>,
    pub all_executables: HashSet<String>,
}

impl EnvProfile {
    pub fn gather() -> Self {
        let os_pretty = read_os_release().unwrap_or_else(|| env::consts::OS.to_string());
        let kernel = run_trimmed("uname", &["-sr"]).unwrap_or_else(|| "Linux".to_string());
        let arch = env::consts::ARCH.to_string();
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());

        let mut curated_set = BTreeSet::new();
        for &tool in CURATED_TOOLS {
            if which::which(tool).is_ok() {
                curated_set.insert(tool.to_string());
            }
        }

        let mut all_executables: HashSet<String> =
            SHELL_BUILTINS.iter().map(|s| (*s).to_string()).collect();

        if let Some(path_os) = env::var_os("PATH") {
            for dir in env::split_paths(&path_os) {
                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        if let Ok(ft) = entry.file_type() {
                            if ft.is_file() || ft.is_symlink() {
                                if let Some(name) = entry.file_name().to_str() {
                                    all_executables.insert(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        Self {
            os_pretty,
            kernel,
            arch,
            shell,
            curated_bins: curated_set.into_iter().collect(),
            all_executables,
        }
    }

    pub fn to_static_manifest(&self) -> String {
        format!(
            "OS: {} | KERNEL: {} | ARCH: {} | SHELL: {}\nINSTALLED_TOOLS: {}",
            self.os_pretty,
            self.kernel,
            self.arch,
            self.shell,
            self.curated_bins.join(",")
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn should_synthesize(&self, raw_input: &str) -> Option<String> {
        self.should_synthesize_in(raw_input, Path::new("."))
    }

    pub fn should_synthesize_in(&self, raw_input: &str, cwd: &Path) -> Option<String> {
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            return None;
        }

        if trimmed.starts_with("??") || trimmed == ":scout" || trimmed.starts_with(":scout ") {
            return None;
        }

        if let Some(stripped) = trimmed
            .strip_prefix('#')
            .or_else(|| trimmed.strip_prefix('?'))
        {
            let intent = stripped.trim();
            return (intent.len() >= 3).then(|| intent.to_string());
        }

        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let first = tokens[0];

        if first.starts_with("./")
            || first.starts_with("../")
            || first.starts_with('/')
            || first.starts_with("~/")
            || first.contains('=')
            || trimmed.contains('|')
            || trimmed.contains("&&")
            || trimmed.contains("||")
            || trimmed.contains(';')
            || trimmed.contains('>')
            || trimmed.contains('<')
            || trimmed.contains('`')
            || trimmed.contains("$(")
        {
            return None;
        }

        let first_is_cmd = self.all_executables.contains(first);

        if !first_is_cmd {
            if tokens.len() >= 2 && trimmed.len() >= 6 {
                return Some(trimmed.to_string());
            }
            return None;
        }

        if tokens.len() < 2 || matches!(first, "echo" | "printf") {
            return None;
        }

        if first == "cd" {
            if tokens[1..].iter().any(|t| t.starts_with('-')) {
                return None;
            }
            if tokens.len() == 2 {
                let target = tokens[1];
                if target.len() < 3
                    || matches!(target, "~" | "." | ".." | "-")
                    || target.starts_with('/')
                    || target.starts_with("./")
                    || target.starts_with("../")
                    || target.starts_with("~/")
                    || target.contains(['$', '*', '?', '['])
                {
                    return None;
                }
                if cwd.join(target).is_dir() {
                    return None;
                }
                if let Some((parent_rel, leaf)) = target.rsplit_once('/') {
                    let parent_dir = cwd.join(parent_rel);
                    if parent_dir.is_dir()
                        && (leaf.is_empty() || has_immediate_dir_prefix(&parent_dir, leaf))
                    {
                        return None;
                    }
                    return Some(trimmed.to_string());
                }
                if has_immediate_dir_prefix(cwd, target) {
                    return None;
                }
                return Some(trimmed.to_string());
            }
            return Some(trimmed.to_string());
        }

        if tokens[1..]
            .iter()
            .any(|t| t.starts_with('-') || t.contains('/') || t.starts_with("~/"))
        {
            return None;
        }

        let cue_count = tokens[1..].iter().filter(|t| is_nl_cue(t)).count();

        if is_file_or_lookup_cmd(first) {
            return (tokens.len() >= 3 && cue_count >= 2).then(|| trimmed.to_string());
        }

        if is_known_subcmd_pair(first, tokens[1]) {
            let trigger = match tokens.len() {
                2 => false,
                3 => is_nl_cue(tokens[2]),
                _ => cue_count >= 2,
            };
            return trigger.then(|| trimmed.to_string());
        }

        let alpha_words = tokens[1..]
            .iter()
            .filter(|t| {
                let clean = t.trim_end_matches(['?', ',', '.', '!']);
                !clean.is_empty()
                    && !clean.contains('.')
                    && !clean.contains(':')
                    && clean
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '\'')
            })
            .count();

        if cue_count >= 1 || (tokens.len() >= 5 && alpha_words >= 4) {
            Some(trimmed.to_string())
        } else {
            None
        }
    }
}

fn has_immediate_dir_prefix(dir: &Path, prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let want = prefix.to_ascii_lowercase();
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten().take(200) {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.to_ascii_lowercase().starts_with(&want) {
            continue;
        }
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
            Ok(ft) => ft.is_dir(),
            Err(_) => false,
        };
        if is_dir {
            return true;
        }
    }
    false
}

const MAX_CWD_SCAN_ENTRIES: usize = 200;

#[cfg_attr(not(test), allow(dead_code))]
pub fn list_cwd_files(cwd: &Path, max_entries: usize) -> Vec<String> {
    let Ok(entries) = fs::read_dir(cwd) else {
        return Vec::new();
    };

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut scanned = 0usize;
    let mut hit_scan_cap = false;

    for entry in entries.flatten() {
        scanned += 1;
        if scanned > MAX_CWD_SCAN_ENTRIES {
            hit_scan_cap = true;
            break;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == ".git" {
            continue;
        }
        if name.starts_with('.') && !matches!(name.as_str(), ".gitignore" | ".env.example") {
            continue;
        }
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
            Ok(ft) => ft.is_dir(),
            Err(_) => false,
        };
        if is_dir {
            dirs.push(format!("{name}/"));
        } else {
            files.push(name);
        }
    }

    dirs.sort();
    files.sort();
    dirs.extend(files);

    if max_entries > 0 && dirs.len() > max_entries {
        let overflow = dirs.len() - max_entries;
        dirs.truncate(max_entries);
        if hit_scan_cap {
            dirs.push(format!("(+{overflow}+ more)"));
        } else {
            dirs.push(format!("(+{overflow} more)"));
        }
    } else if hit_scan_cap {
        dirs.push("(+more)".to_string());
    }
    dirs
}

pub fn current_git_branch(cwd: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

fn read_os_release() -> Option<String> {
    let content = fs::read_to_string("/etc/os-release").ok()?;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("PRETTY_NAME=") {
            return Some(val.trim_matches('"').to_string());
        }
    }
    None
}

fn run_trimmed(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_profile() -> EnvProfile {
        let mut execs = HashSet::new();
        for cmd in [
            "ls", "git", "ip", "ss", "docker", "cd", "find", "kill", "free", "zip", "tar", "ping",
            "rm", "which", "cat", "echo", "cargo", "mkdir",
        ] {
            execs.insert(cmd.to_string());
        }
        EnvProfile {
            os_pretty: "Fedora Linux".to_string(),
            kernel: "Linux 6.12".to_string(),
            arch: "x86_64".to_string(),
            shell: "/bin/bash".to_string(),
            curated_bins: vec!["docker".into(), "git".into(), "ip".into(), "ss".into()],
            all_executables: execs,
        }
    }

    #[test]
    fn skips_literal_commands_and_pipes() {
        let p = mock_profile();
        for literal in [
            "ls -la /tmp",
            "git status",
            "git status -sb",
            "git commit",
            "git checkout main",
            "git push origin main",
            "docker ps",
            "docker stop mybox",
            "cargo test",
            "kill 12345",
            "free",
            "free -h",
            "find . -name '*.rs'",
            "echo hello world",
            "cd src",
            "cat Cargo.toml",
            "which cargo",
            "mkdir test",
            "rm file",
            "ping 1.1.1.1",
            "tar foo",
            "./build.sh --release",
            "../run.sh",
            "FOO=1 cargo test",
            "ip addr | grep inet",
        ] {
            assert_eq!(p.should_synthesize(literal), None, "false trigger on '{literal}'");
        }
    }

    #[test]
    fn triggers_on_natural_language_and_explicit_prefix() {
        let p = mock_profile();
        for intent in [
            "show open tcp ports",
            "find big files",
            "find files larger than 100mb",
            "kill port 8080",
            "git undo last commit",
            "git reset last commit keeping changes",
            "docker stop all",
            "docker stop all running containers",
            "free memory",
            "ping google 5 times",
            "zip this folder",
            "rm all log files",
            "which process is using port 8080",
            "cat the last error file",
        ] {
            assert_eq!(
                p.should_synthesize(intent),
                Some(intent.to_string()),
                "missed trigger on '{intent}'"
            );
        }
        assert_eq!(
            p.should_synthesize("# git status"),
            Some("git status".to_string())
        );
        assert_eq!(
            p.should_synthesize("? list containers"),
            Some("list containers".to_string())
        );
        assert_eq!(p.should_synthesize("?? why is disk almost full"), None);
        assert_eq!(
            p.should_synthesize("cd to mystuf develop"),
            Some("cd to mystuf develop".to_string())
        );
        assert_eq!(p.should_synthesize("cd src"), None);
    }

    #[test]
    fn cd_synthesizes_when_target_is_not_immediate_subdir() {
        let p = mock_profile();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::create_dir(dir.path().join("Documents")).unwrap();

        // Immediate child dir, Tab-completable prefix, short token, or special targets stay literal.
        assert_eq!(p.should_synthesize_in("cd src", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd Doc", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd sr", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd ..", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd ~", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd -", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd ./src", dir.path()), None);
        assert_eq!(p.should_synthesize_in("cd /tmp", dir.path()), None);
        assert_eq!(p.should_synthesize_in(":scout", dir.path()), None);
        assert_eq!(p.should_synthesize_in(":scout 2", dir.path()), None);

        // Non-immediate partial dir or uncompletable partial subpath triggers synthesis.
        assert_eq!(
            p.should_synthesize_in("cd ember", dir.path()),
            Some("cd ember".to_string())
        );
        assert_eq!(
            p.should_synthesize_in("cd mystuf/dev/emb", dir.path()),
            Some("cd mystuf/dev/emb".to_string())
        );
        assert_eq!(
            p.should_synthesize_in("cd to mystuf/dev", dir.path()),
            Some("cd to mystuf/dev".to_string())
        );
        assert_eq!(
            p.should_synthesize_in("nav ember sh", dir.path()),
            Some("nav ember sh".to_string())
        );
    }

    #[test]
    fn lists_cwd_files_sorted_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join(".env"), "SECRET=123456").unwrap();
        fs::write(dir.path().join(".gitignore"), "target\n").unwrap();
        fs::write(dir.path().join("z.txt"), "").unwrap();
        fs::write(dir.path().join("a.txt"), "").unwrap();
        fs::write(dir.path().join("b.txt"), "").unwrap();

        let listed = list_cwd_files(dir.path(), 3);
        assert_eq!(listed, vec!["src/", ".gitignore", "a.txt", "(+2 more)"]);
    }
}
