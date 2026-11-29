use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::process::Command;

use crate::safety::redact_secrets;
use crate::truncate_chars_ellipsis;

const MAX_TOP_SCAN: usize = 200;
const MAX_TOP_DIRS_TO_EXPAND: usize = 10;
const MAX_SUBDIR_SCAN: usize = 40;
const MAX_SUBDIR_CHILDREN: usize = 6;
const MAX_PROJ_CHARS: usize = 220;
const MAX_SYS_CHARS: usize = 550;
const CACHE_TTL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default)]
pub struct ContextSnapshot {
    pub files_entries: Vec<String>,
    pub project_summary: Option<String>,
    pub sys_probes: Option<String>,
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

    let mut out = Vec::with_capacity(dirs.len() + files.len());
    for (idx, (name, path)) in dirs.into_iter().enumerate() {
        let expand =
            !is_heavy_skip_dir(&name) && (dir_matches_intent(&name, intent) || idx < MAX_TOP_DIRS_TO_EXPAND);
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

pub async fn gather_context(cwd: &Path, intent: &str) -> ContextSnapshot {
    let cached = CWD_CACHE.lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .filter(|c| c.cwd == cwd && c.captured_at.elapsed() < CACHE_TTL)
            .cloned()
    });

    let files_entries = list_cwd_files_radar_for_intent(cwd, 25, intent);
    let (static_tags, git_summary, sys_probes) = if let Some(hit) = cached {
        let sys = collect_sys_probes(intent).await;
        (hit.static_proj_tags, hit.git_summary, sys)
    } else {
        let static_tags = detect_project_stack(cwd);
        let (git_summary, sys_probes) =
            tokio::join!(detect_git_summary(cwd), collect_sys_probes(intent));

        if let Ok(mut guard) = CWD_CACHE.lock() {
            *guard = Some(CachedCwd {
                cwd: cwd.to_path_buf(),
                captured_at: Instant::now(),
                static_proj_tags: static_tags.clone(),
                git_summary: git_summary.clone(),
            });
        }
        (static_tags, git_summary, sys_probes)
    };

    ContextSnapshot {
        files_entries,
        project_summary: format_project_summary(&static_tags, git_summary.as_deref()),
        sys_probes,
    }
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
}
