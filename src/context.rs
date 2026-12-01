use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::safety::{redact_secrets, split_shell_segments};
use crate::synthesizer::ProviderKind;
use crate::truncate_chars_ellipsis;

const MAX_TOP_SCAN: usize = 200;
const MAX_TOP_DIRS_TO_EXPAND: usize = 10;
const MAX_SUBDIR_SCAN: usize = 40;
const MAX_SUBDIR_CHILDREN: usize = 6;
const MAX_PROJ_CHARS: usize = 220;
const MAX_SYS_CHARS: usize = 550;
const CACHE_TTL: Duration = Duration::from_secs(3);

pub const DEFAULT_SCOUT_DEPTH: usize = 5;
pub const MAX_SCOUT_DEPTH: usize = 10;
pub const META_SCOUT_MAX_CHARS: usize = 360_000;
pub const OPENAI_SCOUT_MAX_CHARS: usize = 120_000;
pub const HF_SCOUT_MAX_CHARS: usize = 32_000;
pub const LOCAL_SCOUT_MAX_CHARS: usize = 8_000;

const MAX_SCOUT_NODES: usize = 20_000;
const MAX_SCOUT_WALK_MS: u64 = 750;
const DIR_SCOUT_CACHE_TTL: Duration = Duration::from_secs(60);
const DIR_SCOUT_CACHE_MAX_ENTRIES: usize = 8;
const SLOW_MOUNT_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_DIR_MATCHES: usize = 20;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirScoutConfig {
    pub depth: usize,
    pub up: usize,
    pub include_home: bool,
    pub max_chars: usize,
}

impl Default for DirScoutConfig {
    fn default() -> Self {
        Self {
            depth: DEFAULT_SCOUT_DEPTH,
            up: DEFAULT_SCOUT_DEPTH,
            include_home: true,
            max_chars: META_SCOUT_MAX_CHARS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedScoutConfig {
    pub dir_scout_depth: usize,
    #[serde(default)]
    pub dir_scout_up: Option<usize>,
    #[serde(default = "default_true")]
    pub dir_scout_home: bool,
    #[serde(default)]
    pub dir_scout_max_chars: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct ContextSnapshot {
    pub files_entries: Vec<String>,
    pub project_summary: Option<String>,
    pub sys_probes: Option<String>,
    pub dir_scout: Option<String>,
    pub home_scout: Option<String>,
    pub dir_matches: Option<String>,
    #[allow(dead_code)]
    pub dir_scout_dirs: usize,
}

#[derive(Debug, Clone)]
struct CachedCwd {
    cwd: PathBuf,
    captured_at: Instant,
    static_proj_tags: Vec<String>,
    git_summary: Option<String>,
}

static CWD_CACHE: Mutex<Option<CachedCwd>> = Mutex::new(None);

pub fn invalidate_context_cache() {
    if let Ok(mut guard) = CWD_CACHE.lock() {
        *guard = None;
    }
}

fn is_heavy_skip_dir(name: &str) -> bool {
    matches!(
        name,
        "target"
            | "node_modules"
            | "__pycache__"
            | ".venv"
            | "venv"
            | "dist"
            | "build"
            | ".cache"
            | ".cargo"
            | ".rustup"
            | ".local"
            | "vendor"
    )
}

fn entry_is_dir(entry: &fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
        Ok(ft) => ft.is_dir(),
        Err(_) => false,
    }
}

fn peek_subdir(dir: &Path, max_scan: usize, max_show: usize, intent: &str) -> (Vec<String>, usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return (Vec::new(), 0);
    };
    let mut subdirs: Vec<(bool, String)> = Vec::new();
    let mut subfiles: Vec<(bool, String)> = Vec::new();
    let mut scanned = 0usize;
    let mut capped = false;

    for entry in entries.flatten() {
        scanned += 1;
        if scanned > max_scan {
            capped = true;
            break;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == ".git" || (name.starts_with('.') && name != ".gitignore") {
            continue;
        }
        let matched = dir_matches_intent(&name, intent);
        if entry_is_dir(&entry) {
            subdirs.push((matched, format!("{name}/")));
        } else {
            subfiles.push((matched, name));
        }
    }

    subdirs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    subfiles.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut combined: Vec<(bool, String)> = subdirs;
    combined.extend(subfiles);
    // Keep intent-matching child files/dirs visible even if > max_show directories exist.
    combined.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut shown: Vec<String> = combined.into_iter().map(|(_, s)| s).collect();

    if shown.len() > max_show {
        let extra = shown.len() - max_show;
        shown.truncate(max_show);
        (shown, extra)
    } else if capped {
        (shown, 1)
    } else {
        (shown, 0)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn list_cwd_files_radar(cwd: &Path, max_entries: usize) -> Vec<String> {
    list_cwd_files_radar_for_intent(cwd, max_entries, "")
}

fn first_four_chars(s: &str) -> Option<(char, char, char, char)> {
    let mut it = s.chars();
    Some((it.next()?, it.next()?, it.next()?, it.next()?))
}

fn dir_matches_intent(dir_name: &str, intent: &str) -> bool {
    if intent.trim().is_empty() {
        return false;
    }
    let dir_low = dir_name.to_ascii_lowercase();
    for raw_tok in intent.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        if raw_tok.len() < 3 {
            continue;
        }
        let tok = raw_tok.to_ascii_lowercase();
        if dir_low == tok || dir_low.contains(&tok) || tok.starts_with(&dir_low) {
            return true;
        }
        if let (Some(d4), Some(t4)) = (first_four_chars(&dir_low), first_four_chars(&tok)) {
            if d4 == t4 {
                return true;
            }
        }
    }
    false
}

pub fn list_cwd_files_radar_for_intent(
    cwd: &Path,
    max_entries: usize,
    intent: &str,
) -> Vec<String> {
    let Ok(entries) = fs::read_dir(cwd) else {
        return Vec::new();
    };

    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut hit_scan_cap = false;

    for entry in entries.flatten() {
        scanned += 1;
        if scanned > MAX_TOP_SCAN {
            hit_scan_cap = true;
            break;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == ".git" {
            continue;
        }
        if name.starts_with('.')
            && !matches!(name.as_str(), ".gitignore" | ".env.example" | ".venv")
        {
            continue;
        }
        if entry_is_dir(&entry) {
            dirs.push((name, entry.path()));
        } else {
            files.push(name);
        }
    }

    dirs.sort_by(|a, b| {
        let ma = dir_matches_intent(&a.0, intent);
        let mb = dir_matches_intent(&b.0, intent);
        mb.cmp(&ma).then_with(|| a.0.cmp(&b.0))
    });
    files.sort();

    let slow_mounts = slow_mount_roots();
    let mut out = Vec::with_capacity(dirs.len() + files.len());
    for (idx, (name, path)) in dirs.into_iter().enumerate() {
        let is_slow_mount = slow_mounts.contains(&path);
        let expand = !is_heavy_skip_dir(&name)
            && !is_slow_mount
            && (dir_matches_intent(&name, intent) || idx < MAX_TOP_DIRS_TO_EXPAND);
        if expand {
            let (children, extra) = peek_subdir(&path, MAX_SUBDIR_SCAN, MAX_SUBDIR_CHILDREN, intent);
            if children.is_empty() {
                out.push(format!("{name}/"));
            } else {
                let mut inner = children.join(", ");
                if extra > 0 {
                    inner.push_str(&format!(", +{extra}"));
                }
                out.push(format!("{name}/{{{inner}}}"));
            }
        } else {
            out.push(format!("{name}/"));
        }
    }
    out.extend(files);

    if max_entries > 0 && out.len() > max_entries {
        let overflow = out.len() - max_entries;
        out.truncate(max_entries);
        if hit_scan_cap {
            out.push(format!("(+{overflow}+ more)"));
        } else {
            out.push(format!("(+{overflow} more)"));
        }
    } else if hit_scan_cap {
        out.push("(+more)".to_string());
    }
    out
}

fn detect_project_stack(cwd: &Path) -> Vec<String> {
    let mut tags = Vec::new();
    if cwd.join("Cargo.toml").is_file() {
        tags.push("rust(Cargo.toml -> cargo)".to_string());
    }
    if cwd.join("pyproject.toml").is_file() || cwd.join("requirements.txt").is_file() {
        tags.push("python".to_string());
    }
    if cwd.join("package.json").is_file() {
        tags.push("node".to_string());
    }
    if cwd.join("Dockerfile").is_file()
        || cwd.join("compose.yml").is_file()
        || cwd.join("compose.yaml").is_file()
        || cwd.join("docker-compose.yml").is_file()
    {
        tags.push("docker".to_string());
    }
    if cwd.join("Makefile").is_file() {
        tags.push("make".to_string());
    }

    if let Some(venv_raw) = env::var_os("VIRTUAL_ENV").filter(|v| !v.is_empty()) {
        let venv_name = Path::new(&venv_raw)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("venv");
        tags.push(format!("venv:active({venv_name})"));
    } else if cwd.join(".venv").join("bin").join("activate").is_file() {
        tags.push("venv:.venv(inactive)".to_string());
    }

    tags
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

async fn run_timed_stdout(
    bin: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout_ms: u64,
) -> Option<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd.spawn().ok()?;
    let pid = child.id();
    let out = match tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(_)) => return None,
        Err(_) => {
            #[cfg(unix)]
            kill_pgroup_force(pid);
            #[cfg(not(unix))]
            let _ = pid;
            return None;
        }
    };
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn detect_git_summary(cwd: &Path) -> Option<String> {
    let raw = run_timed_stdout("git", &["status", "--porcelain", "-uno"], Some(cwd), 200).await?;
    let mut paths: Vec<String> = Vec::new();
    let mut total = 0usize;
    for line in raw.lines() {
        let Some(path_part) = line.get(3..).map(str::trim) else {
            continue;
        };
        let display = path_part
            .rsplit_once(" -> ")
            .map(|(_, new_p)| new_p)
            .unwrap_or(path_part);
        total += 1;
        if paths.len() < 3 {
            paths.push(display.to_string());
        }
    }
    if total == 0 {
        Some("git:clean".to_string())
    } else {
        let mut inner = paths.join(", ");
        if total > paths.len() {
            inner.push_str(&format!(" +{}", total - paths.len()));
        }
        Some(format!("git:dirty({inner})"))
    }
}

fn format_project_summary(static_tags: &[String], git_summary: Option<&str>) -> Option<String> {
    let mut parts = Vec::with_capacity(static_tags.len() + 1);
    parts.extend(static_tags.iter().cloned());
    if let Some(git) = git_summary {
        parts.push(git.to_string());
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" | ");
    let (clean, _) = redact_secrets(&joined);
    Some(truncate_chars_ellipsis(&clean, MAX_PROJ_CHARS))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProbeTriggers {
    pub services: bool,
    pub mounts: bool,
    pub containers: bool,
    pub network: bool,
}

pub fn detect_probe_triggers(intent: &str) -> ProbeTriggers {
    let mut triggers = ProbeTriggers::default();
    for raw_tok in intent.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        if raw_tok.is_empty() {
            continue;
        }
        let w = raw_tok.to_ascii_lowercase();
        if matches!(
            w.as_str(),
            "service"
                | "services"
                | "systemd"
                | "systemctl"
                | "journal"
                | "journalctl"
                | "daemon"
                | "daemons"
                | "unit"
                | "units"
                | "llama"
                | "llama-server"
                | "llm"
                | "ollama"
                | "bonsai"
                | "server"
        ) {
            triggers.services = true;
        }
        if matches!(
            w.as_str(),
            "disk"
                | "disks"
                | "drive"
                | "drives"
                | "mount"
                | "mounted"
                | "mounts"
                | "usb"
                | "sdcard"
                | "ssd"
                | "hdd"
                | "partition"
                | "partitions"
                | "storage"
                | "space"
                | "lsblk"
                | "exfat"
                | "ext4"
                | "media"
        ) {
            triggers.mounts = true;
        }
        if matches!(
            w.as_str(),
            "docker" | "podman" | "container" | "containers" | "compose"
        ) {
            triggers.containers = true;
        }
        if matches!(
            w.as_str(),
            "port"
                | "ports"
                | "listening"
                | "subnet"
                | "interface"
                | "interfaces"
                | "wifi"
                | "wlan"
                | "ip"
                | "ethernet"
        ) {
            triggers.network = true;
        }
    }
    triggers
}

fn unit_is_desktop_plumbing(unit: &str) -> bool {
    unit.starts_with("app-")
        || unit.starts_with("at-spi-")
        || unit.starts_with("dbus-")
        || unit.starts_with("xdg-")
        || unit.starts_with("gvfs-")
        || unit.starts_with("evolution-")
        || unit.starts_with("gnome-")
        || unit.starts_with("systemd-")
}

async fn probe_user_services(intent: &str) -> Option<String> {
    let raw = run_timed_stdout(
        "systemctl",
        &[
            "--user",
            "list-units",
            "--type=service",
            "--all",
            "--no-legend",
            "--no-pager",
        ],
        None,
        300,
    )
    .await?;

    let intent_words: Vec<String> = intent
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|w| w.len() >= 3)
        .map(|w| w.to_ascii_lowercase())
        .filter(|w| {
            !matches!(
                w.as_str(),
                "the"
                    | "and"
                    | "for"
                    | "check"
                    | "status"
                    | "show"
                    | "service"
                    | "services"
                    | "local"
                    | "my"
                    | "user"
                    | "unit"
                    | "units"
                    | "systemd"
                    | "systemctl"
                    | "system"
                    | "daemon"
                    | "daemons"
                    | "start"
                    | "stop"
                    | "restart"
                    | "logs"
                    | "running"
            )
        })
        .collect();

    let mut ranked: Vec<(u8, String)> = Vec::new();
    for line in raw.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let offset = usize::from(cols[0] == "●" || cols[0] == "*");
        if cols.len() < offset + 4 {
            continue;
        }
        let unit = cols[offset];
        let sub_state = cols[offset + 3];
        let unit_low = unit.to_ascii_lowercase();
        let keyword_hit = intent_words.iter().any(|kw| unit_low.contains(kw));
        let active_hit = matches!(sub_state, "running" | "failed" | "exited");
        let plumbing = unit_is_desktop_plumbing(unit);
        if plumbing && !keyword_hit {
            continue;
        }

        let prio = if keyword_hit && !plumbing && active_hit {
            0
        } else if keyword_hit && !plumbing {
            1
        } else if !plumbing && active_hit {
            2
        } else if keyword_hit && plumbing {
            3
        } else {
            4
        };
        ranked.push((prio, format!("{unit}({sub_state})")));
    }

    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let chosen: Vec<String> = ranked.into_iter().take(8).map(|(_, u)| u).collect();
    (!chosen.is_empty()).then(|| format!("user_units: {}", chosen.join(", ")))
}

fn probe_mounts() -> Option<String> {
    let mut items = Vec::new();
    if let Ok(raw) = fs::read_to_string("/proc/mounts") {
        for line in raw.lines() {
            let mut cols = line.split_whitespace();
            let (Some(dev), Some(mnt), Some(fstype)) = (cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            let interesting = dev.starts_with("/dev/sd")
                || dev.starts_with("/dev/nvme")
                || dev.starts_with("/dev/mmcblk")
                || mnt.starts_with("/mnt/")
                || mnt.starts_with("/run/media/");
            if interesting && items.len() < 8 {
                items.push(format!("{mnt}[{fstype}]"));
            }
        }
    }
    if let Ok(user) = env::var("USER") {
        let media_dir = PathBuf::from("/run/media").join(user);
        if let Ok(entries) = fs::read_dir(&media_dir) {
            for entry in entries.flatten().take(6) {
                if let Some(name) = entry.file_name().to_str() {
                    let entry_label = format!("/run/media/$USER/{name}");
                    if !items.iter().any(|existing| existing.contains(name)) {
                        items.push(entry_label);
                    }
                }
            }
        }
    }
    (!items.is_empty()).then(|| format!("mounts: {}", items.join(", ")))
}

async fn probe_containers() -> Option<String> {
    let bin = if which::which("docker").is_ok() {
        "docker"
    } else if which::which("podman").is_ok() {
        "podman"
    } else {
        return None;
    };
    let raw = run_timed_stdout(
        bin,
        &["ps", "-a", "--format", "{{.Names}}({{.Status}})"],
        None,
        300,
    )
    .await?;
    let rows: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).take(8).collect();
    (!rows.is_empty()).then(|| format!("{bin}: {}", rows.join(", ")))
}

async fn probe_network() -> Option<String> {
    let raw = run_timed_stdout("ip", &["-4", "-br", "addr", "show"], None, 150).await?;
    let rows: Vec<String> = raw
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .take(5)
        .collect();
    (!rows.is_empty()).then(|| format!("net: {}", rows.join("; ")))
}

pub async fn collect_sys_probes(intent: &str) -> Option<String> {
    let triggers = detect_probe_triggers(intent);
    if !triggers.services && !triggers.mounts && !triggers.containers && !triggers.network {
        return None;
    }

    let (svc, ctr, net) = tokio::join!(
        async {
            if triggers.services {
                probe_user_services(intent).await
            } else {
                None
            }
        },
        async {
            if triggers.containers {
                probe_containers().await
            } else {
                None
            }
        },
        async {
            if triggers.network {
                probe_network().await
            } else {
                None
            }
        },
    );
    let mnt = if triggers.mounts { probe_mounts() } else { None };

    let mut lines = Vec::new();
    for item in [svc, mnt, ctr, net].into_iter().flatten() {
        lines.push(item);
    }
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join("\n");
    let (clean, _) = redact_secrets(&joined);
    Some(truncate_chars_ellipsis(&clean, MAX_SYS_CHARS))
}

pub fn scout_config_path() -> Result<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .context("Neither XDG_CONFIG_HOME nor HOME is set")?;
    Ok(base.join("ember-ghost-sh").join("config.json"))
}

pub fn load_persisted_scout_config_from(path: &Path) -> Result<Option<PersistedScoutConfig>> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let parsed: PersistedScoutConfig = serde_json::from_str(&raw)
                .with_context(|| format!("Invalid JSON in {}", path.display()))?;
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Failed reading {}", path.display())),
    }
}

pub fn load_persisted_scout_config() -> Result<Option<PersistedScoutConfig>> {
    let path = scout_config_path()?;
    load_persisted_scout_config_from(&path)
}

pub fn save_persisted_scout_config_to(path: &Path, cfg: &PersistedScoutConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            if !parent.exists() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .with_context(|| format!("Failed creating {}", parent.display()))?;
            }
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed creating {}", parent.display()))?;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let tmp_path = path.with_file_name(format!(".{base}.tmp.{}.{nanos}", std::process::id()));
    let payload = serde_json::to_vec_pretty(cfg).context("Failed serializing PersistedScoutConfig")?;

    {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("Failed creating temp config {}", tmp_path.display()))?;
        file.write_all(&payload)?;
        file.write_all(b"\n")?;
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

pub fn save_persisted_scout_config(cfg: &PersistedScoutConfig) -> Result<PathBuf> {
    let path = scout_config_path()?;
    save_persisted_scout_config_to(&path, cfg)?;
    Ok(path)
}

pub fn default_scout_max_chars(provider: ProviderKind) -> usize {
    match provider {
        ProviderKind::MetaMuse => META_SCOUT_MAX_CHARS,
        ProviderKind::OpenAiCompat => OPENAI_SCOUT_MAX_CHARS,
        ProviderKind::HuggingFace => HF_SCOUT_MAX_CHARS,
        ProviderKind::Local => LOCAL_SCOUT_MAX_CHARS,
    }
}

pub fn max_allowed_scout_chars(provider: ProviderKind) -> usize {
    match provider {
        ProviderKind::MetaMuse => 450_000,
        ProviderKind::OpenAiCompat => 250_000,
        ProviderKind::HuggingFace => 64_000,
        ProviderKind::Local => 48_000,
    }
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn resolve_dir_scout_config_with<F>(
    cli_depth: Option<usize>,
    cli_up: Option<usize>,
    cli_no_home: bool,
    provider: ProviderKind,
    persisted: Option<&PersistedScoutConfig>,
    env_fn: F,
) -> DirScoutConfig
where
    F: Fn(&str) -> Option<String>,
{
    let env_depth = env_fn("EMBER_SCOUT_DEPTH")
        .and_then(|v| v.trim().parse::<usize>().ok());
    let env_up = env_fn("EMBER_SCOUT_UP")
        .and_then(|v| v.trim().parse::<usize>().ok());
    let env_home = env_fn("EMBER_SCOUT_HOME").and_then(|v| parse_env_bool(&v));
    let env_max_chars = env_fn("EMBER_SCOUT_MAX_CHARS")
        .and_then(|v| v.trim().parse::<usize>().ok());

    let depth = cli_depth
        .or(env_depth)
        .or_else(|| persisted.map(|p| p.dir_scout_depth))
        .unwrap_or(DEFAULT_SCOUT_DEPTH)
        .min(MAX_SCOUT_DEPTH);

    let up = cli_up
        .or(env_up)
        .or_else(|| persisted.and_then(|p| p.dir_scout_up))
        .unwrap_or(depth)
        .min(MAX_SCOUT_DEPTH);

    let include_home = if cli_no_home {
        false
    } else {
        env_home
            .or_else(|| persisted.map(|p| p.dir_scout_home))
            .unwrap_or(true)
    };

    let max_chars = env_max_chars
        .or_else(|| persisted.and_then(|p| p.dir_scout_max_chars))
        .unwrap_or_else(|| default_scout_max_chars(provider))
        .clamp(1_000, max_allowed_scout_chars(provider));

    DirScoutConfig {
        depth,
        up,
        include_home,
        max_chars,
    }
}

pub fn resolve_dir_scout_config(
    cli_depth: Option<usize>,
    cli_up: Option<usize>,
    cli_no_home: bool,
    provider: ProviderKind,
) -> (DirScoutConfig, Option<String>) {
    let (persisted, warn) = match load_persisted_scout_config() {
        Ok(cfg) => (cfg, None),
        Err(err) => (None, Some(format!("Scout config warning: {err}"))),
    };
    let resolved = resolve_dir_scout_config_with(
        cli_depth,
        cli_up,
        cli_no_home,
        provider,
        persisted.as_ref(),
        |k| env::var(k).ok(),
    );
    (resolved, warn)
}

pub fn next_scout_depth_preset(current: usize) -> usize {
    match current {
        0 => 1,
        1 => 2,
        2 => 3,
        3 => 4,
        4 => 5,
        5 => 6,
        6 | 7 => 8,
        _ => 0,
    }
}

pub fn logical_current_dir() -> Result<PathBuf> {
    let physical = env::current_dir()?;
    if let Some(pwd_os) = env::var_os("PWD").filter(|v| !v.is_empty()) {
        let pwd_path = PathBuf::from(&pwd_os);
        if pwd_path.is_dir() {
            if let (Ok(canon_pwd), Ok(canon_phys)) =
                (fs::canonicalize(&pwd_path), fs::canonicalize(&physical))
            {
                if canon_pwd == canon_phys {
                    return Ok(pwd_path);
                }
            }
        }
    }
    Ok(physical)
}

fn unescape_proc_mount_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &raw[i + 1..i + 4];
            if oct.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
                if let Ok(val) = u8::from_str_radix(oct, 8) {
                    out.push(val as char);
                    i += 4;
                    continue;
                }
            }
        }
        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_slow_or_virtual_fstype(fstype: &str) -> bool {
    const SLOW_PREFIXES: &[&str] = &[
        "nfs",
        "cifs",
        "smb",
        "davfs",
        "9p",
        "autofs",
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "cgroup",
        "debugfs",
        "tracefs",
        "securityfs",
        "fusectl",
        "pstore",
    ];
    let low = fstype.to_ascii_lowercase();
    (low.starts_with("fuse.") && low != "fuseblk")
        || low == "fuse"
        || SLOW_PREFIXES.iter().any(|p| low.starts_with(p))
}

static SLOW_MOUNT_CACHE: Mutex<Option<(Instant, HashSet<PathBuf>)>> = Mutex::new(None);

fn slow_mount_roots() -> HashSet<PathBuf> {
    if let Ok(guard) = SLOW_MOUNT_CACHE.lock() {
        if let Some((ts, ref roots)) = *guard {
            if ts.elapsed() < SLOW_MOUNT_CACHE_TTL {
                return roots.clone();
            }
        }
    }

    let mut roots = HashSet::new();
    if let Ok(raw) = fs::read_to_string("/proc/mounts") {
        for line in raw.lines() {
            let mut cols = line.split_whitespace();
            let (Some(_dev), Some(mnt_raw), Some(fstype)) =
                (cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            if is_slow_or_virtual_fstype(fstype) {
                let mnt = unescape_proc_mount_path(mnt_raw);
                let path = PathBuf::from(&mnt);
                // Avoid calling canonicalize() directly on the FUSE/network mountpoint itself
                // (which can stall if the remote mount is disconnected). Canonicalize only its
                // local parent directory when present.
                if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                    if let Ok(canon_parent) = fs::canonicalize(parent) {
                        roots.insert(canon_parent.join(name));
                    }
                }
                roots.insert(path);
            }
        }
    }

    if let Ok(mut guard) = SLOW_MOUNT_CACHE.lock() {
        *guard = Some((Instant::now(), roots.clone()));
    }
    roots
}

fn is_scout_skip_dir(name: &str) -> bool {
    if name.starts_with(".Trash") {
        return true;
    }
    matches!(
        name,
        ".git"
            | ".hg"
            | ".svn"
            | "target"
            | "node_modules"
            | "__pycache__"
            | ".venv"
            | "venv"
            | "dist"
            | "build"
            | ".cache"
            | ".cargo"
            | ".rustup"
            | ".local"
            | "vendor"
            | ".mozilla"
            | ".var"
            | ".steam"
            | ".flatpak"
            | ".npm"
            | ".bun"
            | ".nv"
            | ".conda"
            | ".pyenv"
            | ".nvm"
            | ".gradle"
            | ".m2"
            | ".docker"
            | ".gnupg"
            | ".ssh"
            | ".private"
            | ".tox"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | ".ipynb_checkpoints"
            | "site-packages"
            | "CMakeFiles"
            | "lost+found"
    )
}

fn is_system_shallow_root(root: &Path) -> bool {
    matches!(
        root.to_str(),
        Some("/" | "/proc" | "/sys" | "/dev" | "/run")
    )
}

#[derive(Debug, Clone)]
struct DirIndex {
    grouped_lines: Vec<String>,
    all_rel_paths: Vec<String>,
    total_dirs: usize,
    effective_depth: usize,
    truncated: bool,
}

#[derive(Debug, Clone)]
struct CachedDirIndex {
    root: PathBuf,
    max_depth: usize,
    captured_at: Instant,
    index: DirIndex,
}

static DIR_SCOUT_CACHE: Mutex<Vec<CachedDirIndex>> = Mutex::new(Vec::new());

pub fn invalidate_dir_scout_cache() {
    if let Ok(mut guard) = DIR_SCOUT_CACHE.lock() {
        guard.clear();
    }
}

pub fn cmd_may_mutate_dirs(cmd: &str) -> bool {
    for seg in split_shell_segments(cmd) {
        let Some(first) = seg.iter().find(|w| !crate::safety::is_env_assign(w)) else {
            continue;
        };
        let base = Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first.as_str());
        match base {
            "mkdir" | "rmdir" | "rm" | "mv" | "cp" | "ln" | "tar" | "unzip" | "rsync" => {
                return true;
            }
            "git" => {
                if seg.iter().skip(1).any(|a| {
                    matches!(
                        a.as_str(),
                        "clone" | "checkout" | "switch" | "worktree" | "clean" | "init"
                    )
                }) {
                    return true;
                }
            }
            "cargo"
                if seg
                    .iter()
                    .skip(1)
                    .any(|a| matches!(a.as_str(), "new" | "init")) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

#[cfg(unix)]
fn dir_inode_key(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn dir_inode_key(path: &Path) -> Option<(u64, u64)> {
    let _ = path;
    None
}

fn scan_dir_index(root: &Path, max_depth: usize, slow_mounts: &HashSet<PathBuf>) -> DirIndex {
    if max_depth == 0 || !root.is_dir() {
        return DirIndex {
            grouped_lines: Vec::new(),
            all_rel_paths: Vec::new(),
            total_dirs: 0,
            effective_depth: 0,
            truncated: false,
        };
    }

    let effective_depth = if is_system_shallow_root(root) {
        max_depth.min(1)
    } else {
        max_depth
    };

    let started = Instant::now();
    let walk_budget = Duration::from_millis(MAX_SCOUT_WALK_MS);
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    if let Some(root_key) = dir_inode_key(root) {
        visited.insert(root_key);
    }

    let mut children_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut all_rel_paths: Vec<String> = Vec::new();
    let mut queue: VecDeque<(PathBuf, String, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), String::new(), 0));
    let mut truncated = false;

    while let Some((cur_abs, rel_cur, depth)) = queue.pop_front() {
        if depth >= effective_depth {
            continue;
        }
        if all_rel_paths.len() >= MAX_SCOUT_NODES || started.elapsed() >= walk_budget {
            truncated = true;
            break;
        }

        let Ok(entries) = fs::read_dir(&cur_abs) else {
            continue;
        };

        let mut child_dirs: Vec<(String, PathBuf, bool, bool)> = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if is_scout_skip_dir(&name) {
                continue;
            }
            let is_dot = name.starts_with('.');
            if is_dot && depth > 0 {
                continue;
            }
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            let is_symlink = ft.is_symlink();
            let child_path = entry.path();
            let is_dir = if is_symlink {
                !slow_mounts.contains(&child_path) && child_path.is_dir()
            } else {
                ft.is_dir()
            };
            if !is_dir {
                continue;
            }
            child_dirs.push((name, child_path, is_dot, is_symlink));
        }

        child_dirs.sort_by(|a, b| {
            a.0.to_ascii_lowercase()
                .cmp(&b.0.to_ascii_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        });

        for (name, child_path, is_dot, is_symlink) in child_dirs {
            if all_rel_paths.len() >= MAX_SCOUT_NODES || started.elapsed() >= walk_budget {
                truncated = true;
                break;
            }

            let rel_child = if rel_cur.is_empty() {
                name.clone()
            } else {
                format!("{rel_cur}/{name}")
            };

            let is_slow = slow_mounts.contains(&child_path)
                || (is_symlink
                    && fs::read_link(&child_path)
                        .ok()
                        .map(|target| {
                            let resolved = if target.is_absolute() {
                                target
                            } else {
                                cur_abs.join(target)
                            };
                            slow_mounts.contains(&resolved)
                        })
                        .unwrap_or(false));

            children_map
                .entry(rel_cur.clone())
                .or_default()
                .push(name);
            all_rel_paths.push(rel_child.clone());

            if is_slow || is_dot || depth + 1 >= effective_depth {
                continue;
            }

            let should_enqueue = match dir_inode_key(&child_path) {
                Some(key) => visited.insert(key),
                None => true,
            };
            if should_enqueue {
                queue.push_back((child_path, rel_child, depth + 1));
            }
        }
    }

    let grouped_lines = children_map
        .into_iter()
        .map(|(parent, kids)| {
            if kids.len() == 1 {
                let only = &kids[0];
                if parent.is_empty() {
                    format!("./{only}")
                } else {
                    format!("{parent}/{only}")
                }
            } else {
                let joined = kids.join(", ");
                if parent.is_empty() {
                    format!("./{{{joined}}}")
                } else {
                    format!("{parent}/{{{joined}}}")
                }
            }
        })
        .collect();

    let total_dirs = all_rel_paths.len();
    DirIndex {
        grouped_lines,
        all_rel_paths,
        total_dirs,
        effective_depth,
        truncated,
    }
}

fn get_or_scan_dir_index(root: &Path, max_depth: usize, slow_mounts: &HashSet<PathBuf>) -> DirIndex {
    if let Ok(mut guard) = DIR_SCOUT_CACHE.lock() {
        guard.retain(|entry| entry.captured_at.elapsed() < DIR_SCOUT_CACHE_TTL);
        if let Some(hit) = guard
            .iter()
            .find(|entry| entry.root == root && entry.max_depth == max_depth)
        {
            return hit.index.clone();
        }
    }

    let index = scan_dir_index(root, max_depth, slow_mounts);

    if let Ok(mut guard) = DIR_SCOUT_CACHE.lock() {
        guard.retain(|entry| {
            entry.captured_at.elapsed() < DIR_SCOUT_CACHE_TTL
                && !(entry.root == root && entry.max_depth == max_depth)
        });
        while guard.len() >= DIR_SCOUT_CACHE_MAX_ENTRIES {
            guard.remove(0);
        }
        guard.push(CachedDirIndex {
            root: root.to_path_buf(),
            max_depth,
            captured_at: Instant::now(),
            index: index.clone(),
        });
    }

    index
}

pub fn is_nav_intent(intent: &str) -> bool {
    let low = intent.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    for tok in low.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        if matches!(
            tok,
            "cd" | "nav"
                | "navigate"
                | "navigation"
                | "goto"
                | "jump"
                | "hop"
                | "switch"
                | "enter"
                | "visit"
                | "folder"
                | "folders"
                | "dir"
                | "dirs"
                | "directory"
                | "directories"
                | "repo"
                | "project"
                | "workspace"
        ) {
            return true;
        }
    }
    const NAV_PHRASES: &[&str] = &[
        "go to",
        "go into",
        "go back",
        "go up",
        "go down",
        "move to",
        "get to",
        "get into",
        "step into",
        "pop into",
        "drop into",
        "jump into",
        "switch to",
        "change to",
        "change dir",
        "take me",
        "bring me",
        "back to",
        "head to",
        "where is",
    ];
    NAV_PHRASES.iter().any(|p| low.contains(p))
}

fn is_forbidden_climb_target(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some(
            "/" | "/home"
                | "/mnt"
                | "/media"
                | "/run"
                | "/run/media"
                | "/usr"
                | "/var"
                | "/etc"
                | "/opt"
                | "/tmp"
                | "/proc"
                | "/sys"
                | "/dev"
        )
    )
}

fn is_mount_root_boundary(path: &Path) -> bool {
    let comps: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    // /mnt/<name> => ["/", "mnt", "<name>"]
    if comps.len() == 3 && comps[0] == "/" && (comps[1] == "mnt" || comps[1] == "media") {
        return true;
    }
    // /run/media/<user>/<name> => ["/", "run", "media", "<user>", "<name>"]
    if comps.len() == 5 && comps[0] == "/" && comps[1] == "run" && comps[2] == "media" {
        return true;
    }
    false
}

pub fn compute_ancestor_scout_root(cwd: &Path, up: usize, home: Option<&Path>) -> Option<PathBuf> {
    if up == 0 {
        return None;
    }
    let started_under_home = home.is_some_and(|h| cwd.starts_with(h));
    let mut cur = cwd.to_path_buf();
    for _ in 0..up {
        if started_under_home && home.is_some_and(|h| cur == h) {
            break;
        }
        if is_mount_root_boundary(&cur) {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if is_forbidden_climb_target(parent) {
            break;
        }
        cur = parent.to_path_buf();
    }
    (cur != cwd).then_some(cur)
}

fn format_dir_scout_block(label: &str, root_label: &str, index: &DirIndex, max_chars: usize) -> Option<String> {
    if index.grouped_lines.is_empty() || max_chars < 64 {
        return None;
    }
    let trunc_tag = if index.truncated { "+" } else { "" };
    let header = format!(
        "[{label} root={root_label} depth={} dirs={}{trunc_tag}]\n",
        index.effective_depth, index.total_dirs
    );
    if header.len() >= max_chars {
        return None;
    }

    let mut out = String::with_capacity(max_chars.min(index.grouped_lines.len() * 48 + header.len()));
    out.push_str(&header);
    let total_lines = index.grouped_lines.len();
    let root_prefix = root_label.trim_end_matches('/');
    for (idx, line) in index.grouped_lines.iter().enumerate() {
        let rendered = if root_label != "." {
            let body = line.strip_prefix("./").unwrap_or(line.as_str());
            std::borrow::Cow::Owned(format!("{root_prefix}/{body}"))
        } else {
            std::borrow::Cow::Borrowed(line.as_str())
        };
        let sep = if idx == 0 { "" } else { "\n" };
        let needed = sep.len() + rendered.len();
        if out.len() + needed + 28 > max_chars {
            let remaining = total_lines - idx;
            if remaining > 0 {
                out.push_str(&format!("\n(+{remaining} more dir groups)"));
            }
            break;
        }
        out.push_str(sep);
        out.push_str(&rendered);
    }
    Some(out)
}

struct DirMatchSource<'a> {
    prefix: String,
    abs_root: Option<&'a Path>,
    rel_paths: &'a [String],
    cwd_bonus: i32,
    exclude_cwd_inode: bool,
}

fn is_nav_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "cd" | "to"
            | "the"
            | "into"
            | "go"
            | "nav"
            | "navigate"
            | "navigation"
            | "goto"
            | "jump"
            | "hop"
            | "switch"
            | "take"
            | "bring"
            | "me"
            | "my"
            | "dir"
            | "dirs"
            | "folder"
            | "folders"
            | "directory"
            | "directories"
            | "in"
            | "at"
            | "of"
            | "for"
            | "a"
            | "an"
            | "from"
            | "over"
            | "up"
            | "back"
            | "open"
            | "find"
            | "show"
            | "where"
            | "is"
            | "head"
            | "repo"
            | "project"
            | "workspace"
    )
}

fn extract_nav_query_tokens(intent: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in intent.split(|c: char| c.is_whitespace() || matches!(c, '/' | '\\' | ',' | ';' | ':' | '"' | '\'' | '?' | '!')) {
        let low = raw.trim().to_ascii_lowercase();
        if low.is_empty() || is_nav_stopword(&low) {
            continue;
        }
        if low.chars().count() >= 2 && !tokens.contains(&low) {
            tokens.push(low.clone());
        }
        if raw.contains('-') || raw.contains('_') {
            for sub in low.split(['-', '_']) {
                if sub.chars().count() >= 2 && !is_nav_stopword(sub) && !tokens.contains(&sub.to_string()) {
                    tokens.push(sub.to_string());
                }
            }
        }
    }
    tokens
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut n_it = needle.chars();
    let Some(mut cur) = n_it.next() else {
        return true;
    };
    for h in haystack.chars() {
        if h == cur {
            if let Some(next_c) = n_it.next() {
                cur = next_c;
            } else {
                return true;
            }
        }
    }
    false
}

fn score_path_against_tokens(rel_path: &str, query_tokens: &[String]) -> i32 {
    if query_tokens.is_empty() {
        return 0;
    }
    let segs: Vec<String> = rel_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if segs.is_empty() {
        return 0;
    }
    let last_idx = segs.len() - 1;
    let base = &segs[last_idx];
    let base_parts: Vec<&str> = base
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let base_alnum: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();

    let mut total_score = 0i32;
    let mut matched_tokens = 0usize;
    let mut prev_best_seg: Option<usize> = None;

    for q in query_tokens {
        let mut best_for_q = 0i32;
        let mut best_seg_idx: Option<usize> = None;
        let q_alnum: String = q.chars().filter(|c| c.is_ascii_alphanumeric()).collect();

        if base == q {
            best_for_q = 120;
            best_seg_idx = Some(last_idx);
        } else if !q_alnum.is_empty() && base_alnum == q_alnum {
            best_for_q = 100;
            best_seg_idx = Some(last_idx);
        } else if base_parts.contains(&q.as_str()) {
            best_for_q = 80;
            best_seg_idx = Some(last_idx);
        } else if base.starts_with(q)
            || base_parts.iter().any(|p| p.starts_with(q))
            || (q_alnum.len() >= 3 && base_alnum.starts_with(&q_alnum))
        {
            best_for_q = 60;
            best_seg_idx = Some(last_idx);
        } else if base.contains(q) || (q_alnum.len() >= 3 && base_alnum.contains(&q_alnum)) {
            best_for_q = 45;
            best_seg_idx = Some(last_idx);
        } else {
            for (idx, seg) in segs[..last_idx].iter().enumerate() {
                let seg_score = if seg == q {
                    45
                } else if seg.starts_with(q) {
                    30
                } else if seg.contains(q) {
                    20
                } else {
                    0
                };
                if seg_score > best_for_q {
                    best_for_q = seg_score;
                    best_seg_idx = Some(idx);
                }
            }
            if best_for_q == 0 && q.chars().count() >= 2 && is_subsequence(q, base) {
                best_for_q = 18;
                best_seg_idx = Some(last_idx);
            }
        }

        if best_for_q > 0 {
            matched_tokens += 1;
            total_score += best_for_q;
            if let (Some(prev), Some(cur)) = (prev_best_seg, best_seg_idx) {
                if cur >= prev {
                    total_score += 15;
                }
            }
            if best_seg_idx.is_some() {
                prev_best_seg = best_seg_idx;
            }
        }
    }

    if matched_tokens == 0 {
        return 0;
    }
    if matched_tokens == query_tokens.len() && query_tokens.len() > 1 {
        total_score += 50;
    }
    total_score - (segs.len() as i32)
}

fn rank_fuzzy_dir_matches(
    sources: &[DirMatchSource<'_>],
    intent: &str,
    max_results: usize,
    cwd_inode: Option<(u64, u64)>,
) -> Vec<String> {
    let query_tokens = extract_nav_query_tokens(intent);
    if query_tokens.is_empty() {
        return Vec::new();
    }

    struct ScoredCandidate<'a> {
        score: i32,
        display: String,
        abs_root: Option<&'a Path>,
        rel: &'a str,
        exclude_cwd_inode: bool,
    }

    let mut best_by_display: HashMap<String, ScoredCandidate<'_>> = HashMap::new();
    for src in sources {
        for rel in src.rel_paths {
            let base_score = score_path_against_tokens(rel, &query_tokens);
            if base_score <= 0 {
                continue;
            }
            let total = base_score + src.cwd_bonus;
            let display = format!("{}{}/", src.prefix, rel);
            match best_by_display.get_mut(&display) {
                Some(prev) if total > prev.score => {
                    prev.score = total;
                    prev.abs_root = src.abs_root;
                    prev.rel = rel.as_str();
                    prev.exclude_cwd_inode = src.exclude_cwd_inode;
                }
                None => {
                    best_by_display.insert(
                        display.clone(),
                        ScoredCandidate {
                            score: total,
                            display,
                            abs_root: src.abs_root,
                            rel: rel.as_str(),
                            exclude_cwd_inode: src.exclude_cwd_inode,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    let mut ranked: Vec<ScoredCandidate<'_>> = best_by_display.into_values().collect();
    ranked.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.display.cmp(&b.display)));

    let mut out = Vec::with_capacity(max_results);
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    for cand in ranked.into_iter().take(max_results.saturating_mul(4).max(40)) {
        if let Some(root) = cand.abs_root {
            if let Some(ino) = dir_inode_key(&root.join(cand.rel)) {
                if cand.exclude_cwd_inode && cwd_inode == Some(ino) {
                    continue;
                }
                if !seen_inodes.insert(ino) {
                    continue;
                }
            }
        }
        out.push(cand.display);
        if out.len() >= max_results {
            break;
        }
    }
    out
}

fn same_canonical_or_eq(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn display_path_with_tilde(path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home {
        if let Ok(rel) = path.strip_prefix(h) {
            if rel.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

fn gather_dir_scout_sync(
    cwd: &Path,
    intent: &str,
    scout_cfg: DirScoutConfig,
    home: Option<&Path>,
) -> (Option<String>, Option<String>, Option<String>, usize) {
    if scout_cfg.depth == 0 {
        return (None, None, None, 0);
    }

    let slow_mounts = slow_mount_roots();
    let nav = is_nav_intent(intent);
    let large_context = scout_cfg.max_chars > 16_000;
    let cwd_is_home = home.is_some_and(|h| same_canonical_or_eq(cwd, h));
    let include_surrounding = large_context || nav;

    let mut home_pair: Option<(PathBuf, DirIndex)> = None;
    let mut ancestor_pair: Option<(PathBuf, DirIndex)> = None;

    if include_surrounding {
        if scout_cfg.include_home {
            if let Some(h) = home {
                // On large-context providers, always emit [HOME_SCOUT] even when cwd == HOME
                // so the prefix at byte 0 stays byte-for-byte identical across `cd`s (96% cache hit).
                if large_context || !cwd_is_home {
                    let home_idx = get_or_scan_dir_index(h, scout_cfg.depth, &slow_mounts);
                    home_pair = Some((h.to_path_buf(), home_idx));
                }
            }
        }
        if let Some(anc) = compute_ancestor_scout_root(cwd, scout_cfg.up, home) {
            let anc_is_home = home.is_some_and(|h| same_canonical_or_eq(&anc, h));
            if !anc_is_home {
                let anc_idx = get_or_scan_dir_index(&anc, scout_cfg.depth, &slow_mounts);
                ancestor_pair = Some((anc, anc_idx));
            }
        }
    }

    // Avoid scanning or duplicating CWD when it is identical to the already-scanned HOME tree.
    let cwd_covered_by_home = cwd_is_home && home_pair.is_some();
    let cwd_index = if cwd_covered_by_home {
        home_pair
            .as_ref()
            .map(|(_, idx)| idx.clone())
            .unwrap_or_else(|| get_or_scan_dir_index(cwd, scout_cfg.depth, &slow_mounts))
    } else {
        get_or_scan_dir_index(cwd, scout_cfg.depth, &slow_mounts)
    };

    // Fixed deterministic HOME_SCOUT budget (independent of cwd/intent) for cross-`cd` prompt caching.
    let mut surrounding_blocks = Vec::new();
    let mut used_by_home = 0usize;
    if let Some((ref _home_path, ref home_idx)) = home_pair {
        let home_budget = if large_context {
            ((scout_cfg.max_chars * 2) / 3).max(1_000)
        } else {
            (scout_cfg.max_chars / 2).max(1_000)
        };
        if let Some(block) = format_dir_scout_block("HOME_SCOUT", "~", home_idx, home_budget) {
            used_by_home = block.len() + 1;
            surrounding_blocks.push(block);
        }
    }

    let mut remaining_budget = scout_cfg.max_chars.saturating_sub(used_by_home);

    if let Some((ref anc_path, ref anc_idx)) = ancestor_pair {
        let anc_budget = if !cwd_covered_by_home && !cwd_index.grouped_lines.is_empty() {
            (remaining_budget / 2).max(1_000)
        } else {
            remaining_budget
        };
        let anc_label = display_path_with_tilde(anc_path, home);
        if let Some(block) = format_dir_scout_block(
            "ANCESTOR_SCOUT",
            &anc_label,
            anc_idx,
            anc_budget,
        ) {
            remaining_budget = remaining_budget.saturating_sub(block.len() + 1);
            surrounding_blocks.push(block);
        }
    }

    let dir_scout = if cwd_covered_by_home {
        None
    } else {
        format_dir_scout_block("DIR_SCOUT", ".", &cwd_index, remaining_budget)
    };

    let home_scout = (!surrounding_blocks.is_empty()).then(|| surrounding_blocks.join("\n"));

    let dir_matches = if nav {
        let cwd_inode = dir_inode_key(cwd);
        let mut sources = vec![DirMatchSource {
            prefix: String::new(),
            abs_root: Some(cwd),
            rel_paths: &cwd_index.all_rel_paths,
            cwd_bonus: 12,
            exclude_cwd_inode: false,
        }];
        if let Some((ref h_path, ref home_idx)) = home_pair {
            if !cwd_covered_by_home {
                sources.push(DirMatchSource {
                    prefix: "~/".to_string(),
                    abs_root: Some(h_path.as_path()),
                    rel_paths: &home_idx.all_rel_paths,
                    cwd_bonus: 4,
                    exclude_cwd_inode: true,
                });
            }
        }
        if let Some((ref anc_path, ref anc_idx)) = ancestor_pair {
            let anc_label = display_path_with_tilde(anc_path, home);
            let prefix = format!("{}/", anc_label.trim_end_matches('/'));
            sources.push(DirMatchSource {
                prefix,
                abs_root: Some(anc_path.as_path()),
                rel_paths: &anc_idx.all_rel_paths,
                cwd_bonus: 2,
                exclude_cwd_inode: true,
            });
        }
        let matches = rank_fuzzy_dir_matches(&sources, intent, MAX_DIR_MATCHES, cwd_inode);
        (!matches.is_empty()).then(|| matches.join(", "))
    } else {
        None
    };

    let total_dirs = if cwd_covered_by_home {
        home_pair.as_ref().map_or(0, |(_, idx)| idx.total_dirs)
            .saturating_add(ancestor_pair.as_ref().map_or(0, |(_, idx)| idx.total_dirs))
    } else {
        cwd_index
            .total_dirs
            .saturating_add(ancestor_pair.as_ref().map_or(0, |(_, idx)| idx.total_dirs))
            .saturating_add(home_pair.as_ref().map_or(0, |(_, idx)| idx.total_dirs))
    };
    (dir_scout, home_scout, dir_matches, total_dirs)
}

pub async fn gather_context_with_home(
    cwd: &Path,
    intent: &str,
    scout_cfg: DirScoutConfig,
    home: Option<PathBuf>,
) -> ContextSnapshot {
    let cached = CWD_CACHE.lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .filter(|c| c.cwd == cwd && c.captured_at.elapsed() < CACHE_TTL)
            .cloned()
    });

    let cwd_for_files = cwd.to_path_buf();
    let intent_for_files = intent.to_string();
    let scout_fut = tokio::task::spawn_blocking(move || {
        let files_entries = list_cwd_files_radar_for_intent(&cwd_for_files, 25, &intent_for_files);
        let (dir_scout, home_scout, dir_matches, dir_scout_dirs) = gather_dir_scout_sync(
            &cwd_for_files,
            &intent_for_files,
            scout_cfg,
            home.as_deref(),
        );
        (files_entries, dir_scout, home_scout, dir_matches, dir_scout_dirs)
    });

    let (static_tags, git_summary, sys_probes, scout_res) = if let Some(hit) = cached {
        let (sys, scout_res) = tokio::join!(collect_sys_probes(intent), scout_fut);
        (hit.static_proj_tags, hit.git_summary, sys, scout_res)
    } else {
        let static_tags = detect_project_stack(cwd);
        let (git_summary, sys_probes, scout_res) = tokio::join!(
            detect_git_summary(cwd),
            collect_sys_probes(intent),
            scout_fut
        );

        if let Ok(mut guard) = CWD_CACHE.lock() {
            *guard = Some(CachedCwd {
                cwd: cwd.to_path_buf(),
                captured_at: Instant::now(),
                static_proj_tags: static_tags.clone(),
                git_summary: git_summary.clone(),
            });
        }
        (static_tags, git_summary, sys_probes, scout_res)
    };

    let (files_entries, dir_scout, home_scout, dir_matches, dir_scout_dirs) =
        scout_res.unwrap_or_else(|_| {
            (
                list_cwd_files_radar_for_intent(cwd, 25, intent),
                None,
                None,
                None,
                0,
            )
        });

    ContextSnapshot {
        files_entries,
        project_summary: format_project_summary(&static_tags, git_summary.as_deref()),
        sys_probes,
        dir_scout,
        home_scout,
        dir_matches,
        dir_scout_dirs,
    }
}

pub async fn gather_context_with_config(
    cwd: &Path,
    intent: &str,
    scout_cfg: DirScoutConfig,
) -> ContextSnapshot {
    let home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    gather_context_with_home(cwd, intent, scout_cfg, home).await
}

#[allow(dead_code)]
pub async fn gather_context(cwd: &Path, intent: &str) -> ContextSnapshot {
    gather_context_with_config(cwd, intent, DirScoutConfig::default()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn expands_two_level_directories_and_symlinks_while_skipping_target() {
        let root = tempdir().unwrap();
        let external = tempdir().unwrap();

        fs::create_dir(external.path().join("development")).unwrap();
        fs::create_dir(external.path().join("archive")).unwrap();
        symlink(external.path(), root.path().join("mystuf")).unwrap();

        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.path().join("src/wrap.rs"), "").unwrap();

        // Noisy build directory must stay compact without depth-2 expansion.
        fs::create_dir(root.path().join("target")).unwrap();
        fs::write(root.path().join("target/debug_blob"), "").unwrap();

        fs::create_dir(root.path().join(".git")).unwrap();
        fs::write(root.path().join(".git/HEAD"), "").unwrap();

        let entries = list_cwd_files_radar(root.path(), 25);
        assert!(entries.contains(&"mystuf/{archive/, development/}".to_string()), "entries: {entries:?}");
        assert!(entries.contains(&"src/{main.rs, wrap.rs}".to_string()), "entries: {entries:?}");
        assert!(entries.contains(&"target/".to_string()), "entries: {entries:?}");
        assert!(!entries.iter().any(|e| e.contains("debug_blob")), "target leaked children: {entries:?}");
        assert!(!entries.iter().any(|e| e.contains(".git")), ".git should be hidden: {entries:?}");

        // Even when >10 dirs sort alphabetically ahead of `mystuf`, an intent mentioning `mystuff` must expand `mystuf`.
        for i in 0..12 {
            let d = root.path().join(format!("aaa_{i:02}"));
            fs::create_dir(&d).unwrap();
            fs::write(d.join("noise.txt"), "").unwrap();
        }
        // Also when >6 subdirs exist inside `external` ahead of `webdev`, an intent mentioning `webdev` must surface `webdev/`.
        for i in 0..7 {
            fs::create_dir(external.path().join(format!("sub_{i:02}"))).unwrap();
        }
        fs::create_dir(external.path().join("webdev")).unwrap();

        let targeted = list_cwd_files_radar_for_intent(root.path(), 25, "cd to mystuff develop");
        assert!(
            targeted.iter().any(|e| e.starts_with("mystuf/{") && e.contains("development/")),
            "Expected mystuf expanded with development/: {targeted:?}"
        );

        let deep_target = list_cwd_files_radar_for_intent(root.path(), 25, "cd to mystuf webdev");
        assert!(
            deep_target.iter().any(|e| e.starts_with("mystuf/{") && e.contains("webdev/")),
            "Expected 2nd-level child webdev/ prioritized in {deep_target:?}"
        );
    }

    #[test]
    fn detects_project_stack_and_probe_keyword_triggers() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        fs::create_dir_all(dir.path().join(".venv/bin")).unwrap();
        fs::write(dir.path().join(".venv/bin/activate"), "#").unwrap();

        let tags = detect_project_stack(dir.path());
        assert!(tags.contains(&"rust(Cargo.toml -> cargo)".to_string()), "tags: {tags:?}");
        assert!(
            tags.iter().any(|t| t.contains("venv:")),
            "expected venv tag in {tags:?}"
        );

        let proj = format_project_summary(&tags, Some("git:dirty(src/main.rs)")).unwrap();
        assert!(proj.contains("rust(Cargo.toml -> cargo)"));
        assert!(proj.contains("git:dirty(src/main.rs)"));

        assert_eq!(detect_probe_triggers("count lines in Cargo.toml"), ProbeTriggers::default());
        assert_eq!(detect_probe_triggers("go into src folder"), ProbeTriggers::default());
        assert!(detect_probe_triggers("restart my local llama service?").services);
        assert!(detect_probe_triggers("how much space on external usb drive").mounts);
        assert!(detect_probe_triggers("list docker containers").containers);
        assert!(detect_probe_triggers("show open ports on wifi").network);
    }

    #[test]
    fn handles_multibyte_unicode_filenames_without_panicking() {
        let root = tempdir().unwrap();
        // Fraction slash U+2044 and Fullwidth Solidus U+FF0F both occupy bytes 2..5 in UTF-8.
        fs::create_dir(root.path().join("10\u{2044}28_notes")).unwrap();
        fs::create_dir(root.path().join("ab\u{2044}cd")).unwrap();
        fs::write(root.path().join("caf\u{00e9}_docs.txt"), "hi").unwrap();
        fs::create_dir(root.path().join("\u{1f525}_bench")).unwrap();
        fs::create_dir(root.path().join("ab\u{2044}cd/inner\u{2044}dir")).unwrap();
        fs::create_dir(root.path().join("gdrive")).unwrap();
        fs::write(
            root.path().join("gdrive/04\u{ff0f}28\u{ff0f}2026.docx"),
            "doc",
        )
        .unwrap();

        let entries = list_cwd_files_radar_for_intent(
            root.path(),
            25,
            "-h so when we lazy unmount does that mean that we can unplug the drive now",
        );
        assert!(entries.iter().any(|e| e.contains("caf\u{00e9}_docs.txt")));
        assert!(entries.iter().any(|e| e.contains("ab\u{2044}cd")));
        assert!(
            entries.iter().any(|e| e.contains("04\u{ff0f}28\u{ff0f}2026.docx")),
            "expected U+FF0F gdrive child in {entries:?}"
        );
    }

    #[test]
    fn scans_five_deep_respecting_depth_skip_dirs_and_symlink_cycles() {
        let root = tempdir().unwrap();
        let deep = root.path().join("a/b/c/d/e/f_too_deep");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(root.path().join("mystuf/development/ember-ghost-sh")).unwrap();
        fs::create_dir_all(root.path().join("target/debug/deps")).unwrap();
        // Symlink cycle back to root.
        symlink(root.path(), root.path().join("a/b/loop_back")).unwrap();

        let empty_slow = HashSet::new();
        let idx_0 = scan_dir_index(root.path(), 0, &empty_slow);
        assert_eq!(idx_0.total_dirs, 0);
        assert!(idx_0.grouped_lines.is_empty());

        let idx_2 = scan_dir_index(root.path(), 2, &empty_slow);
        assert!(idx_2.all_rel_paths.contains(&"a/b".to_string()));
        assert!(!idx_2.all_rel_paths.contains(&"a/b/c".to_string()));

        let idx_5 = scan_dir_index(root.path(), 5, &empty_slow);
        assert!(idx_5.all_rel_paths.contains(&"a/b/c/d/e".to_string()));
        assert!(!idx_5.all_rel_paths.contains(&"a/b/c/d/e/f_too_deep".to_string()));
        assert!(idx_5.all_rel_paths.contains(&"mystuf/development/ember-ghost-sh".to_string()));
        assert!(!idx_5.all_rel_paths.iter().any(|p| p.contains("target")));
        // Cycle symlink appears as entry without infinite recursion.
        assert!(idx_5.all_rel_paths.contains(&"a/b/loop_back".to_string()));
    }

    #[tokio::test]
    async fn scouts_upward_and_home_from_five_dirs_deep() {
        let home = tempdir().unwrap();
        let deep_cwd = home.path().join("mystuf/development/build-A-bot/src/models/v4");
        fs::create_dir_all(&deep_cwd).unwrap();
        fs::create_dir_all(home.path().join("mystuf/development/ember-ghost-sh")).unwrap();
        fs::create_dir_all(home.path().join("lead-leak-engine")).unwrap();

        let cfg = DirScoutConfig {
            depth: 5,
            up: 5,
            include_home: true,
            max_chars: META_SCOUT_MAX_CHARS,
        };
        let snap = gather_context_with_home(
            &deep_cwd,
            "cd to ember sh",
            cfg,
            Some(home.path().to_path_buf()),
        )
        .await;

        let home_scout = snap.home_scout.expect("expected surrounding scout");
        assert!(home_scout.contains("~/mystuf/development/"), "expected full ~/ prefix on depth>=2 lines: {home_scout}");
        assert!(home_scout.contains("ember-ghost-sh"), "home_scout: {home_scout}");
        assert!(home_scout.contains("lead-leak-engine"), "home_scout: {home_scout}");
        let matches = snap.dir_matches.expect("expected dir_matches");
        assert!(matches.contains("ember-ghost-sh/"), "matches: {matches}");

        // Large-context HOME_SCOUT prefix must stay byte-for-byte identical across cd (prompt cache stability!).
        let snap_from_home = gather_context_with_home(
            home.path(),
            "cd to ember sh",
            cfg,
            Some(home.path().to_path_buf()),
        )
        .await;
        let from_home_scout = snap_from_home.home_scout.as_deref().unwrap();
        assert!(
            home_scout.starts_with(from_home_scout),
            "HOME_SCOUT prefix must stay byte-for-byte identical across cd:\nfrom_home={from_home_scout}\ndeep={home_scout}"
        );
        assert!(
            home_scout.contains("[ANCESTOR_SCOUT root=~/mystuf "),
            "expected tilde-shortened ancestor scout for 6-deep cwd: {home_scout}"
        );
        assert!(
            snap_from_home.dir_scout.is_none(),
            "DIR_SCOUT should be omitted when cwd == HOME and HOME_SCOUT already covers it"
        );

        // From 5 dirs deep (`models`), up=5 reaches HOME directly, so home_scout matches 100% verbatim.
        let five_deep = home.path().join("mystuf/development/build-A-bot/src/models");
        let snap_five = gather_context_with_home(
            &five_deep,
            "cd to ember sh",
            cfg,
            Some(home.path().to_path_buf()),
        )
        .await;
        assert_eq!(snap_five.home_scout.as_deref(), Some(from_home_scout));
    }

    #[test]
    fn fuzzy_matcher_ranks_partial_multi_segment_and_subsequence_names() {
        let paths = vec![
            "mystuf/development/ember-ghost-sh".to_string(),
            "mystuf/development/build-A-bot".to_string(),
            "Downloads/Firmware/TG3040_Brick_firmware_v1.1.1".to_string(),
            "Documents/krogerPayslip/Payslips(year->month)".to_string(),
        ];
        let src = [DirMatchSource {
            prefix: String::new(),
            abs_root: None,
            rel_paths: &paths,
            cwd_bonus: 10,
            exclude_cwd_inode: false,
        }];

        let m1 = rank_fuzzy_dir_matches(&src, "cd to ember sh", 5, None);
        assert_eq!(m1.first().map(String::as_str), Some("mystuf/development/ember-ghost-sh/"));

        let m2 = rank_fuzzy_dir_matches(&src, "cd mystuf dev ember", 5, None);
        assert_eq!(m2.first().map(String::as_str), Some("mystuf/development/ember-ghost-sh/"));

        let m3 = rank_fuzzy_dir_matches(&src, "cd brick fw", 5, None);
        assert_eq!(
            m3.first().map(String::as_str),
            Some("Downloads/Firmware/TG3040_Brick_firmware_v1.1.1/")
        );

        let m4 = rank_fuzzy_dir_matches(&src, "cd payslip", 5, None);
        assert_eq!(
            m4.first().map(String::as_str),
            Some("Documents/krogerPayslip/Payslips(year->month)/")
        );

        // Hyphen/punctuation-insensitive alphanumeric matching.
        let m5 = rank_fuzzy_dir_matches(&src, "cd buildabot", 5, None);
        assert_eq!(m5.first().map(String::as_str), Some("mystuf/development/build-A-bot/"));

        let m6 = rank_fuzzy_dir_matches(&src, "cd emberghost", 5, None);
        assert_eq!(m6.first().map(String::as_str), Some("mystuf/development/ember-ghost-sh/"));
    }

    #[test]
    fn fuzzy_matcher_deduplicates_symlinked_inodes_and_skips_current_cwd() {
        let storage = tempdir().unwrap();
        let home = tempdir().unwrap();
        let target = storage.path().join("mystuf/development/ember-ghost-sh");
        let current = storage.path().join("mystuf/development/build-A-bot");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&current).unwrap();
        symlink(storage.path().join("mystuf"), home.path().join("mystuf")).unwrap();

        let paths = vec![
            "mystuf/development/ember-ghost-sh".to_string(),
            "mystuf/development/build-A-bot".to_string(),
        ];
        let sources = [
            DirMatchSource {
                prefix: "~/".to_string(),
                abs_root: Some(home.path()),
                rel_paths: &paths,
                cwd_bonus: 4,
                exclude_cwd_inode: true,
            },
            DirMatchSource {
                prefix: format!("{}/", storage.path().display()),
                abs_root: Some(storage.path()),
                rel_paths: &paths,
                cwd_bonus: 2,
                exclude_cwd_inode: true,
            },
        ];

        let cwd_ino = dir_inode_key(&current);
        let m = rank_fuzzy_dir_matches(&sources, "cd ember", 5, cwd_ino);
        assert_eq!(m, vec!["~/mystuf/development/ember-ghost-sh/".to_string()]);

        // Current CWD inode is excluded from surrounding matches so we don't suggest no-op cd.
        let self_m = rank_fuzzy_dir_matches(&sources, "cd buildabot", 5, cwd_ino);
        assert!(self_m.is_empty(), "expected current cwd excluded: {self_m:?}");
    }

    #[test]
    fn resolves_config_precedence_and_roundtrips_json() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let saved = PersistedScoutConfig {
            dir_scout_depth: 3,
            dir_scout_up: Some(4),
            dir_scout_home: false,
            dir_scout_max_chars: Some(120_000),
        };
        save_persisted_scout_config_to(&cfg_path, &saved).unwrap();
        let loaded = load_persisted_scout_config_from(&cfg_path).unwrap().unwrap();
        assert_eq!(loaded, saved);

        // Precedence: CLI > Env > Persisted > Default
        let env_cfg = resolve_dir_scout_config_with(
            None,
            None,
            false,
            ProviderKind::MetaMuse,
            Some(&loaded),
            |k| match k {
                "EMBER_SCOUT_DEPTH" => Some("6".into()),
                "EMBER_SCOUT_HOME" => Some("1".into()),
                _ => None,
            },
        );
        assert_eq!(env_cfg.depth, 6);
        assert_eq!(env_cfg.up, 4);
        assert!(env_cfg.include_home);
        assert_eq!(env_cfg.max_chars, 120_000);

        let cli_cfg = resolve_dir_scout_config_with(
            Some(2),
            Some(1),
            true,
            ProviderKind::Local,
            Some(&loaded),
            |k| (k == "EMBER_SCOUT_DEPTH").then(|| "6".into()),
        );
        assert_eq!(cli_cfg.depth, 2);
        assert_eq!(cli_cfg.up, 1);
        assert!(!cli_cfg.include_home);
        // Local provider clamps max_chars to 48_000.
        assert_eq!(cli_cfg.max_chars, 48_000);
    }

    #[test]
    fn ancestor_root_never_climbs_to_system_roots() {
        assert_eq!(
            compute_ancestor_scout_root(Path::new("/home/user"), 5, Some(Path::new("/home/user"))),
            None
        );
        assert_eq!(
            compute_ancestor_scout_root(Path::new("/mnt/storage/a/b"), 5, Some(Path::new("/home/user"))),
            Some(PathBuf::from("/mnt/storage"))
        );
        assert_eq!(
            compute_ancestor_scout_root(Path::new("/run/media/u/usb/roms/ps1"), 5, None),
            Some(PathBuf::from("/run/media/u/usb"))
        );
    }
}
