use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use tokio::process::Command;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::assist::{
    explain_command, format_explain_ansi, format_scout_finding_ansi, run_scout, sanitize_clean_text,
    ScoutProgress, MAX_SCOUT_PROBES,
};
use crate::budget::{self, BudgetLedger, PersistedBudget, DEFAULT_HARD_CAP_USD};
use crate::context::{
    cmd_may_mutate_dirs, invalidate_context_cache, invalidate_dir_scout_cache,
    logical_current_dir, DirScoutConfig,
};
use crate::profiler::{current_git_branch, EnvProfile};
use crate::prompt::{GhostPrediction, RiskLevel, RollingHistory};
use crate::safety::assess_command_risk;
use crate::synthesizer::{
    spawn_debounce_worker, BackendConfig, CliOverrides, DebounceJob, OpenAiCompatSynthesizer,
    ProviderKind, SynthEvent,
};
use crate::tools::{detect_tool_in_input, fetch_tool_help, ToolDoc, MAX_PINNED_TOOLS};
use crate::{
    apply_inline_scout_command, build_autofix_intent, byte_idx, cycle_scout_depth_and_save,
    delete_prev_word, is_actionable_failure, sanitize_stream_line, truncate_chars_ellipsis,
    BoundedStreamCapture, FailedCommand, PendingConfirm, RAW_TTY_ACTIVE,
};

const APPLY_BUF_SEQ: &[u8] = b"\x1b[29;9~";
const EXPORT_BUF_SEQ: &[u8] = b"\x1b[29;8~";
const OSC_TAG: &str = "7771";
const MAX_OSC_LEN: usize = 4096;
const DIRTY_SYNC_DELAY_MS: u64 = 200;
const REDRAW_SETTLE_MS: u64 = 15;

pub fn print_init_script(
    shell: &str,
    overrides: &CliOverrides,
    auto_fix: bool,
    learn_tools: &[String],
    scout_depth: Option<usize>,
    scout_up: Option<usize>,
    no_scout_home: bool,
) -> Result<()> {
    if !shell.eq_ignore_ascii_case("bash") {
        bail!("Unsupported shell '{shell}' for --init (supported: bash)");
    }
    let exe = env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ember-ghost-sh".to_string());
    let script = render_bash_init_script(
        &exe,
        overrides,
        auto_fix,
        learn_tools,
        scout_depth,
        scout_up,
        no_scout_home,
    );
    print!("{script}");
    io::stdout().flush()?;
    Ok(())
}

pub fn render_bash_init_script(
    exe_path: &str,
    overrides: &CliOverrides,
    auto_fix: bool,
    learn_tools: &[String],
    scout_depth: Option<usize>,
    scout_up: Option<usize>,
    no_scout_home: bool,
) -> String {
    let mut flags: Vec<String> = Vec::new();
    if let Some(p) = overrides.provider.as_deref() {
        if p.eq_ignore_ascii_case("local") {
            flags.push("--local".to_string());
        } else {
            flags.push("--provider".to_string());
            flags.push(shell_single_quote(p));
        }
    }
    if let Some(m) = overrides.model.as_deref() {
        flags.push("--model".to_string());
        flags.push(shell_single_quote(m));
    }
    if let Some(u) = overrides.api_url.as_deref() {
        flags.push("--api-url".to_string());
        flags.push(shell_single_quote(u));
    }
    if auto_fix {
        flags.push("--auto-fix".to_string());
    }
    for tool in learn_tools {
        flags.push("--learn".to_string());
        flags.push(shell_single_quote(tool));
    }
    if let Some(d) = scout_depth {
        flags.push("--scout-depth".to_string());
        flags.push(d.to_string());
    }
    if let Some(u) = scout_up {
        flags.push("--scout-up".to_string());
        flags.push(u.to_string());
    }
    if no_scout_home {
        flags.push("--no-scout-home".to_string());
    }
    let extra = if flags.is_empty() {
        String::new()
    } else {
        format!(" {}", flags.join(" "))
    };
    let exe_q = shell_single_quote(exe_path);

    format!(
        r#"if [[ $- == *i* && -z "${{EMBER_WRAP_ACTIVE:-}}" ]]; then
    __ember_activate_wrap() {{
        local __seed="$READLINE_LINE"
        READLINE_LINE=""
        READLINE_POINT=0
        EMBER_SEED_LINE="$__seed" {exe_q} --wrap --watch{extra}
    }}
    builtin bind -x '"\ee": __ember_activate_wrap' 2>/dev/null || true
    builtin bind -x '"\eE": __ember_activate_wrap' 2>/dev/null || true
    builtin bind -m emacs-standard -x '"\ee": __ember_activate_wrap' 2>/dev/null || true
    builtin bind -m emacs-standard -x '"\eE": __ember_activate_wrap' 2>/dev/null || true
    builtin bind -m vi-insert -x '"\ee": __ember_activate_wrap' 2>/dev/null || true
    builtin bind -m vi-insert -x '"\eE": __ember_activate_wrap' 2>/dev/null || true
fi
"#
    )
}

fn shell_single_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

struct FdGuard {
    fd: Option<RawFd>,
}

impl FdGuard {
    fn new(fd: RawFd) -> Self {
        Self { fd: Some(fd) }
    }

    fn raw(&self) -> RawFd {
        self.fd.expect("fd already closed")
    }

    fn close_now(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl Drop for FdGuard {
    fn drop(&mut self) {
        self.close_now();
    }
}

struct RawTerminalGuard {
    fd: RawFd,
    orig: Option<libc::termios>,
}

impl RawTerminalGuard {
    fn enter_if_tty(fd: RawFd) -> Result<Self> {
        if unsafe { libc::isatty(fd) } != 1 {
            return Ok(Self { fd, orig: None });
        }
        let mut orig = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(io::Error::last_os_error()).context("tcgetattr failed");
        }
        let mut raw = orig;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error()).context("tcsetattr raw failed");
        }
        RAW_TTY_ACTIVE.store(true, Ordering::Relaxed);
        Ok(Self {
            fd,
            orig: Some(orig),
        })
    }

    fn restore(&mut self) {
        if let Some(orig) = self.orig.take() {
            RAW_TTY_ACTIVE.store(false, Ordering::Relaxed);
            let _ = io::stdout().write_all(b"\x1b[?7h");
            let _ = io::stdout().flush();
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &orig);
            }
        }
    }
}

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

struct SessionRuntime {
    dir: PathBuf,
    rc_path: PathBuf,
    line_file: PathBuf,
    state_file: PathBuf,
    msg_file: PathBuf,
    nonce: String,
}

impl SessionRuntime {
    fn create() -> Result<Self> {
        let base_root = env::var("XDG_RUNTIME_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|r| PathBuf::from(r).join("ember-ghost-sh"))
            .unwrap_or_else(|| {
                let uid = unsafe { libc::getuid() };
                env::temp_dir().join(format!("ember-ghost-wrap-{uid}"))
            });

        ensure_dir_0700(&base_root)?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = base_root.join(format!("wrap-{}-{nanos}", std::process::id()));
        ensure_dir_0700(&dir)?;

        let nonce = random_hex_nonce();
        let line_file = dir.join("line.buf");
        let state_file = dir.join("state.buf");
        let msg_file = dir.join("msg.buf");
        let rc_path = dir.join("rc.bash");

        write_file_0600(&line_file, b"")?;
        write_file_0600(&state_file, b"0\n")?;
        write_file_0600(&msg_file, b"")?;

        let rc_content = render_wrapper_rc(
            &nonce,
            &line_file.to_string_lossy(),
            &state_file.to_string_lossy(),
            &msg_file.to_string_lossy(),
        );
        write_file_0600(&rc_path, rc_content.as_bytes())?;

        Ok(Self {
            dir,
            rc_path,
            line_file,
            state_file,
            msg_file,
            nonce,
        })
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.line_file);
        let _ = fs::remove_file(&self.state_file);
        let _ = fs::remove_file(&self.msg_file);
        let _ = fs::remove_file(&self.rc_path);
        let _ = fs::remove_dir(&self.dir);
    }
}

fn ensure_dir_0700(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("Failed creating runtime dir {}", dir.display()))?;
    } else {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Failed writing {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

fn random_hex_nonce() -> String {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return format!(
                "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7]
            );
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{:016x}", nanos ^ (std::process::id() as u128))
}

fn render_wrapper_rc(nonce: &str, line_file: &str, state_file: &str, msg_file: &str) -> String {
    let nonce_q = shell_single_quote(nonce);
    let line_q = shell_single_quote(line_file);
    let state_q = shell_single_quote(state_file);
    let msg_q = shell_single_quote(msg_file);

    format!(
        r#"if shopt -q login_shell 2>/dev/null; then
    [[ -f /etc/profile ]] && source /etc/profile
fi
if [[ "${{EMBER_SKIP_USER_BASHRC:-0}}" == "1" ]]; then
    [[ -f /etc/ember.bashrc ]] && source /etc/ember.bashrc
elif [[ -f ~/.bashrc ]]; then
    source ~/.bashrc
elif [[ -f /etc/bashrc ]]; then
    source /etc/bashrc
fi

__EMBER_NONCE={nonce_q}
__EMBER_LINE_FILE={line_q}
__EMBER_STATE_FILE={state_q}
__EMBER_MSG_FILE={msg_q}

__ember_precmd() {{
    local __ec=$?
    builtin printf '\e]{OSC_TAG};%s;PRECMD;%d;%s\a' "$__EMBER_NONCE" "$__ec" "$PWD"
    return "$__ec"
}}

if [[ "$(builtin declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a "* ]]; then
    PROMPT_COMMAND=("__ember_precmd" "${{PROMPT_COMMAND[@]}}")
elif [[ -n "${{PROMPT_COMMAND:-}}" ]]; then
    PROMPT_COMMAND="__ember_precmd;${{PROMPT_COMMAND}}"
else
    PROMPT_COMMAND="__ember_precmd"
fi

if [[ -n "${{PS0:-}}" ]]; then
    PS0="${{PS0}}"$'\e]{OSC_TAG};'"${{__EMBER_NONCE}}"$';PREEXEC\a'
else
    PS0=$'\e]{OSC_TAG};'"${{__EMBER_NONCE}}"$';PREEXEC\a'
fi

__ember_apply_buf() {{
    if [[ -s "$__EMBER_MSG_FILE" ]]; then
        builtin printf '%s\n' "$(<"$__EMBER_MSG_FILE")"
        : > "$__EMBER_MSG_FILE"
    fi
    if [[ -r "$__EMBER_LINE_FILE" ]]; then
        IFS= builtin read -r -d '' READLINE_LINE < "$__EMBER_LINE_FILE" || true
        READLINE_POINT=${{#READLINE_LINE}}
    fi
}}

__ember_export_buf() {{
    builtin printf '%s\n%s' "$READLINE_POINT" "$READLINE_LINE" > "$__EMBER_STATE_FILE"
    builtin printf '\e]{OSC_TAG};%s;RLSYNC\a' "$__EMBER_NONCE"
}}

builtin bind -x '"\e[29;9~": __ember_apply_buf' 2>/dev/null || true
builtin bind -x '"\e[29;8~": __ember_export_buf' 2>/dev/null || true
builtin bind -m emacs-standard -x '"\e[29;9~": __ember_apply_buf' 2>/dev/null || true
builtin bind -m emacs-standard -x '"\e[29;8~": __ember_export_buf' 2>/dev/null || true
builtin bind -m vi-insert -x '"\e[29;9~": __ember_apply_buf' 2>/dev/null || true
builtin bind -m vi-insert -x '"\e[29;8~": __ember_export_buf' 2>/dev/null || true
"#
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OscEvent {
    PreExec,
    PreCmd { exit_code: i32, pwd: String },
    ReadlineSync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscMatchState {
    Normal,
    MatchingPrefix,
    ReadingPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TrackState {
    Text,
    Esc,
    Csi(Vec<u8>),
    Osc(bool),
    SkipOne,
}

#[derive(Debug, Clone)]
pub(crate) struct PtyOutputParser {
    expected_prefix: Vec<u8>,
    osc_state: OscMatchState,
    osc_buf: Vec<u8>,
    track_state: TrackState,
    utf8_buf: Vec<u8>,
    pub(crate) est_col: usize,
    saved_col: usize,
    pub(crate) term_cols: usize,
    pub(crate) in_alt_screen: bool,
    pub(crate) saw_visible_output_since_clear: bool,
    pub(crate) capturing_cmd: bool,
    cmd_line_buf: Vec<u8>,
    cmd_capture: Option<BoundedStreamCapture>,
}

impl PtyOutputParser {
    pub(crate) fn new(nonce: &str, term_cols: usize) -> Self {
        let expected_prefix = format!("\x1b]{OSC_TAG};{nonce};").into_bytes();
        Self {
            expected_prefix,
            osc_state: OscMatchState::Normal,
            osc_buf: Vec::with_capacity(64),
            track_state: TrackState::Text,
            utf8_buf: Vec::with_capacity(4),
            est_col: 0,
            saved_col: 0,
            term_cols: term_cols.max(20),
            in_alt_screen: false,
            saw_visible_output_since_clear: false,
            capturing_cmd: false,
            cmd_line_buf: Vec::new(),
            cmd_capture: None,
        }
    }

    pub(crate) fn begin_cmd_capture(&mut self) {
        self.capturing_cmd = true;
        self.cmd_line_buf.clear();
        self.cmd_capture = Some(BoundedStreamCapture::new());
    }

    pub(crate) fn finish_cmd_capture(&mut self) -> String {
        self.capturing_cmd = false;
        if let Some(ref mut cap) = self.cmd_capture {
            if !self.cmd_line_buf.is_empty() {
                let clean = sanitize_stream_line(&self.cmd_line_buf);
                if !clean.is_empty() {
                    cap.push_line(&clean);
                }
            }
        }
        self.cmd_line_buf.clear();
        self.cmd_capture
            .take()
            .map(BoundedStreamCapture::into_string)
            .unwrap_or_default()
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) -> (Vec<u8>, Vec<OscEvent>) {
        let mut out = Vec::with_capacity(chunk.len());
        let mut events = Vec::new();
        for &b in chunk {
            self.step_byte(b, &mut out, &mut events);
        }
        (out, events)
    }

    fn step_byte(&mut self, b: u8, out: &mut Vec<u8>, events: &mut Vec<OscEvent>) {
        match self.osc_state {
            OscMatchState::Normal => {
                if b == 0x1b {
                    self.osc_buf.clear();
                    self.osc_buf.push(b);
                    self.osc_state = OscMatchState::MatchingPrefix;
                } else {
                    self.push_passthrough(b, out);
                }
            }
            OscMatchState::MatchingPrefix => {
                let idx = self.osc_buf.len();
                if idx < self.expected_prefix.len() && b == self.expected_prefix[idx] {
                    self.osc_buf.push(b);
                    if self.osc_buf.len() == self.expected_prefix.len() {
                        self.osc_state = OscMatchState::ReadingPayload;
                        self.osc_buf.clear();
                    }
                } else {
                    let buffered = std::mem::take(&mut self.osc_buf);
                    for prev in buffered {
                        self.push_passthrough(prev, out);
                    }
                    self.osc_state = OscMatchState::Normal;
                    if b == 0x1b {
                        self.osc_buf.push(b);
                        self.osc_state = OscMatchState::MatchingPrefix;
                    } else {
                        self.push_passthrough(b, out);
                    }
                }
            }
            OscMatchState::ReadingPayload => {
                if b == 0x07 {
                    let payload = String::from_utf8_lossy(&self.osc_buf).into_owned();
                    self.osc_buf.clear();
                    self.osc_state = OscMatchState::Normal;
                    if let Some(ev) = parse_osc_payload(&payload) {
                        events.push(ev);
                    }
                } else if self.osc_buf.len() >= MAX_OSC_LEN {
                    let mut flush = self.expected_prefix.clone();
                    flush.extend_from_slice(&self.osc_buf);
                    flush.push(b);
                    self.osc_buf.clear();
                    self.osc_state = OscMatchState::Normal;
                    for prev in flush {
                        self.push_passthrough(prev, out);
                    }
                } else {
                    self.osc_buf.push(b);
                }
            }
        }
    }

    fn push_passthrough(&mut self, b: u8, out: &mut Vec<u8>) {
        out.push(b);
        self.track_byte(b);
    }

    fn track_byte(&mut self, b: u8) {
        if self.capturing_cmd && !self.in_alt_screen && self.track_state == TrackState::Text {
            if b == b'\n' {
                let clean = sanitize_stream_line(&self.cmd_line_buf);
                self.cmd_line_buf.clear();
                if let Some(ref mut cap) = self.cmd_capture {
                    cap.push_line(&clean);
                }
            } else if b != b'\r' && b != 0x1b {
                self.cmd_line_buf.push(b);
            }
        }

        let state = std::mem::replace(&mut self.track_state, TrackState::Text);
        match state {
            TrackState::Text => {
                if b == 0x1b {
                    self.utf8_buf.clear();
                    self.track_state = TrackState::Esc;
                    return;
                }
                match b {
                    b'\r' | b'\n' => {
                        self.utf8_buf.clear();
                        self.est_col = 0;
                    }
                    0x08 => {
                        self.utf8_buf.clear();
                        self.est_col = self.est_col.saturating_sub(1);
                    }
                    b'\t' => {
                        self.utf8_buf.clear();
                        self.est_col = ((self.est_col / 8) + 1) * 8;
                        if self.est_col >= self.term_cols {
                            self.est_col %= self.term_cols;
                        }
                        self.saw_visible_output_since_clear = true;
                    }
                    0x00..=0x1f | 0x7f => {
                        self.utf8_buf.clear();
                    }
                    0x20..=0x7e => {
                        self.utf8_buf.clear();
                        self.advance_col(1);
                        self.saw_visible_output_since_clear = true;
                    }
                    _ => {
                        self.utf8_buf.push(b);
                        if let Ok(s) = std::str::from_utf8(&self.utf8_buf) {
                            if let Some(ch) = s.chars().next() {
                                self.advance_col(char_display_width(ch));
                                self.saw_visible_output_since_clear = true;
                            }
                            self.utf8_buf.clear();
                        } else if self.utf8_buf.len() >= 4 {
                            self.utf8_buf.clear();
                        }
                    }
                }
            }
            TrackState::Esc => match b {
                b'[' => self.track_state = TrackState::Csi(Vec::with_capacity(16)),
                b']' => self.track_state = TrackState::Osc(false),
                b'(' | b')' | b'*' | b'+' => self.track_state = TrackState::SkipOne,
                b'7' => {
                    self.saved_col = self.est_col;
                }
                b'8' => {
                    self.est_col = self.saved_col;
                }
                _ => {}
            },
            TrackState::SkipOne => {}
            TrackState::Osc(saw_esc) => {
                if b == 0x07 || (saw_esc && b == b'\\') {
                    // OSC complete
                } else {
                    self.track_state = TrackState::Osc(b == 0x1b);
                }
            }
            TrackState::Csi(mut params) => {
                if (0x40..=0x7e).contains(&b) {
                    self.handle_csi(&params, b);
                } else {
                    if params.len() < 64 {
                        params.push(b);
                    }
                    self.track_state = TrackState::Csi(params);
                }
            }
        }
    }

    fn advance_col(&mut self, w: usize) {
        if w == 0 || self.in_alt_screen {
            return;
        }
        self.est_col += w;
        if self.est_col >= self.term_cols {
            self.est_col %= self.term_cols;
        }
    }

    fn handle_csi(&mut self, params: &[u8], final_byte: u8) {
        let p_str = String::from_utf8_lossy(params);
        if let Some(private_nums) = p_str.strip_prefix('?') {
            if matches!(final_byte, b'h' | b'l') {
                let enable = final_byte == b'h';
                for num in private_nums.split(';') {
                    if matches!(num, "1049" | "1047" | "47") {
                        self.in_alt_screen = enable;
                        if !enable {
                            self.est_col = 0;
                        }
                    }
                }
            }
            return;
        }

        if self.in_alt_screen {
            return;
        }

        match final_byte {
            b'C' => {
                let n = parse_csi_param(&p_str, 0, 1);
                self.est_col = (self.est_col + n).min(self.term_cols.saturating_sub(1));
            }
            b'D' => {
                let n = parse_csi_param(&p_str, 0, 1);
                self.est_col = self.est_col.saturating_sub(n);
            }
            b'G' | b'`' => {
                let col = parse_csi_param(&p_str, 0, 1);
                self.est_col = col.saturating_sub(1).min(self.term_cols.saturating_sub(1));
            }
            b'H' | b'f' => {
                let col = parse_csi_param(&p_str, 1, 1);
                self.est_col = col.saturating_sub(1).min(self.term_cols.saturating_sub(1));
            }
            b's' => {
                self.saved_col = self.est_col;
            }
            b'u' => {
                self.est_col = self.saved_col;
            }
            _ => {}
        }
    }
}

fn parse_csi_param(params: &str, idx: usize, default_val: usize) -> usize {
    params
        .split(';')
        .nth(idx)
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default_val)
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch.is_control()
        || (0x0300..=0x036F).contains(&cp)
        || (0x1AB0..=0x1AFF).contains(&cp)
        || (0x1DC0..=0x1DFF).contains(&cp)
        || (0x20D0..=0x20FF).contains(&cp)
        || (0xFE00..=0xFE0F).contains(&cp)
        || (0xFE20..=0xFE2F).contains(&cp)
    {
        return 0;
    }
    if (0x1100..=0x115F).contains(&cp)
        || (0x2E80..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
    {
        return 2;
    }
    1
}

fn parse_osc_payload(payload: &str) -> Option<OscEvent> {
    if payload == "PREEXEC" {
        return Some(OscEvent::PreExec);
    }
    if payload == "RLSYNC" {
        return Some(OscEvent::ReadlineSync);
    }
    if let Some(rest) = payload.strip_prefix("PRECMD;") {
        let (ec_str, pwd) = rest.split_once(';')?;
        let exit_code = ec_str.parse::<i32>().ok()?;
        return Some(OscEvent::PreCmd {
            exit_code,
            pwd: pwd.to_string(),
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Dim,
    Info,
    Warn,
    Err,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostSyncAction {
    DebounceAfterEdit,
    WakeAndSynth,
    ForceSynthesize,
    LearnTool,
    ExplainCommand,
    SubmitEnter,
}

struct WrapSession {
    profile: EnvProfile,
    cwd: PathBuf,
    git_branch: Option<String>,
    scout_cfg: DirScoutConfig,
    provider: ProviderKind,
    model_name: String,
    offline_mode: bool,
    circuit_lock_reason: Option<String>,
    watching: bool,
    at_prompt: bool,
    in_command: bool,
    auto_fix_on_error: bool,
    input: String,
    cursor: usize,
    cursor_at_end: bool,
    shadow_dirty: bool,
    edited_since_dirty: bool,
    seq: u64,
    in_flight: bool,
    suppress_auto_synth: bool,
    peeling_tokens: bool,
    allow_empty_input_ghost: bool,
    ghost: Option<GhostPrediction>,
    pending_confirm: Option<PendingConfirm>,
    accepted_ghost_risk: Option<(String, RiskLevel)>,
    last_failed: Option<FailedCommand>,
    last_submitted_cmd: Option<String>,
    last_intent: Option<String>,
    status_toast: Option<(String, ToastKind)>,
    pending_seed: Option<String>,
    pending_sync_action: Option<PostSyncAction>,
    pending_explain: bool,
    pending_scout_goal: Option<String>,
    redraw_settle_until: Option<Instant>,
    dirty_sync_until: Option<Instant>,
    overlay_visible: bool,
    last_rendered_overlay: String,
    history: RollingHistory,
    history_path: Option<PathBuf>,
    pinned_tools: VecDeque<ToolDoc>,
    tool_doc_cache: HashMap<String, ToolDoc>,
    line_file: PathBuf,
    state_file: PathBuf,
    msg_file: PathBuf,
    job_tx: Option<watch::Sender<Option<DebounceJob>>>,
    synthesizer: OpenAiCompatSynthesizer,
    ledger: Option<BudgetLedger>,
}

impl WrapSession {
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

    fn clear_overlay(&mut self, stdout: &mut impl Write) -> Result<()> {
        if self.overlay_visible {
            stdout.write_all(b"\x1b[K")?;
            stdout.flush()?;
            self.overlay_visible = false;
            self.last_rendered_overlay.clear();
        }
        Ok(())
    }

    fn clear_overlay_deferred(&mut self, out_buf: &mut Vec<u8>) {
        if self.overlay_visible {
            out_buf.extend_from_slice(b"\x1b[K");
            self.overlay_visible = false;
            self.last_rendered_overlay.clear();
        }
    }

    fn on_input_mutated(&mut self, immediate: bool) {
        self.accepted_ghost_risk = None;
        self.allow_empty_input_ghost = false;

        let next_intent = if self.watching && self.can_dispatch_ai() {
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
        self.in_flight = false;
        self.suppress_auto_synth = false;
        self.peeling_tokens = false;
        self.last_intent = next_intent.clone();

        if !self.watching || !self.can_dispatch_ai() {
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
        if !self.can_dispatch_ai() {
            self.status_toast = Some((
                "Offline/budget-locked: cannot synthesize".to_string(),
                ToastKind::Warn,
            ));
            return;
        }
        if self.input.trim().is_empty() {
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
        self.status_toast = None;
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
            self.status_toast = Some((
                "Auto-fix unavailable in offline/locked mode".to_string(),
                ToastKind::Err,
            ));
            return false;
        }
        let Some(failed) = self.last_failed.clone() else {
            self.status_toast = Some(("No failed command to fix".to_string(), ToastKind::Dim));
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
        self.status_toast = Some((
            format!("Auto-fixing exit {}...", failed.exit_code),
            ToastKind::Info,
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

    fn apply_buf_to_bash(&mut self, master_fd: RawFd, new_line: &str) -> Result<()> {
        write_file_0600(&self.msg_file, b"")?;
        write_file_0600(&self.line_file, new_line.as_bytes())?;
        self.redraw_settle_until = Some(Instant::now() + Duration::from_millis(REDRAW_SETTLE_MS));
        write_all_fd(master_fd, APPLY_BUF_SEQ)
    }

    fn apply_buf_with_msg(
        &mut self,
        master_fd: RawFd,
        msg_block: &str,
        new_line: &str,
    ) -> Result<()> {
        let norm = msg_block.replace("\r\n", "\n");
        write_file_0600(&self.msg_file, norm.as_bytes())?;
        write_file_0600(&self.line_file, new_line.as_bytes())?;
        self.redraw_settle_until = Some(Instant::now() + Duration::from_millis(REDRAW_SETTLE_MS));
        write_all_fd(master_fd, APPLY_BUF_SEQ)
    }

    fn request_rlsync(&mut self, master_fd: RawFd, action: PostSyncAction) -> Result<()> {
        self.pending_sync_action = Some(action);
        self.dirty_sync_until = None;
        self.redraw_settle_until = Some(Instant::now() + Duration::from_millis(REDRAW_SETTLE_MS));
        write_all_fd(master_fd, EXPORT_BUF_SEQ)
    }

    fn accept_full_ghost(&mut self, master_fd: RawFd) -> Result<bool> {
        let Some(ghost) = self.ghost.take() else {
            return Ok(false);
        };
        if ghost.cmd.is_empty() {
            return Ok(false);
        }
        let risk = ghost.risk;
        self.cancel_inflight();
        if self.peeling_tokens && !self.input.is_empty() {
            if !self.input.ends_with(' ') {
                self.input.push(' ');
            }
            self.input.push_str(ghost.cmd.trim_start());
        } else {
            self.input = ghost.cmd;
        }
        self.cursor = self.input.chars().count();
        self.cursor_at_end = true;
        self.shadow_dirty = false;
        self.edited_since_dirty = false;
        self.suppress_auto_synth = true;
        self.peeling_tokens = false;
        self.allow_empty_input_ghost = false;
        self.status_toast = None;
        self.accepted_ghost_risk = Some((self.input.clone(), risk));

        let line = self.input.clone();
        self.apply_buf_to_bash(master_fd, &line)?;
        Ok(true)
    }

    fn accept_next_ghost_token(&mut self, master_fd: RawFd) -> Result<bool> {
        let Some(mut ghost) = self.ghost.take() else {
            return Ok(false);
        };
        let trimmed = ghost.cmd.trim_start();
        if trimmed.is_empty() {
            return Ok(false);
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
            if !self.input.is_empty() && !self.input.ends_with(' ') {
                self.input.push(' ');
            }
            self.input.push_str(tok);
        }
        if !rest.is_empty() {
            self.input.push(' ');
        }

        self.cursor = self.input.chars().count();
        self.cursor_at_end = true;
        self.shadow_dirty = false;
        self.edited_since_dirty = false;
        self.suppress_auto_synth = true;
        self.allow_empty_input_ghost = false;
        self.status_toast = None;

        if !rest.is_empty() {
            ghost.cmd = rest.to_string();
            self.ghost = Some(ghost);
        } else {
            self.peeling_tokens = false;
            self.accepted_ghost_risk = Some((self.input.clone(), risk));
        }

        let line = self.input.clone();
        self.apply_buf_to_bash(master_fd, &line)?;
        Ok(true)
    }

    async fn learn_tool_now(&mut self, stdout: &mut io::Stdout, parser: &PtyOutputParser) {
        let Some(target) = detect_tool_in_input(&self.input, self.cursor, &self.profile) else {
            self.status_toast = Some((
                "Type a tool name (e.g. `ffmpeg` or `agent-kb`) then press ^T / Alt+L".to_string(),
                ToastKind::Dim,
            ));
            return;
        };
        let cache_key = match &target.subcommand {
            Some(sub) => format!("{} {sub}", target.tool),
            None => target.tool.clone(),
        };
        let doc_res = if let Some(cached) = self.tool_doc_cache.get(&cache_key).cloned() {
            Ok(cached)
        } else {
            self.status_toast = Some((
                format!("Inspecting '{cache_key}' help..."),
                ToastKind::Info,
            ));
            let _ = self.refresh_overlay(stdout, parser);
            fetch_tool_help(&target).await
        };
        match doc_res {
            Ok(doc) => {
                let key = doc.key.clone();
                let len = doc.summary.len();
                let source = doc.source;
                self.pin_tool_doc(doc);
                if self.input.split_whitespace().count() >= 3 && self.can_dispatch_ai() {
                    self.force_synthesize_now();
                }
                self.status_toast = Some((
                    format!("Learned '{key}' ({len}ch via {source}) — Alt+X clears"),
                    ToastKind::Info,
                ));
            }
            Err(err) => {
                self.status_toast = Some((err.to_string(), ToastKind::Err));
            }
        }
    }

    fn submit_enter(&mut self, master_fd: RawFd) -> Result<()> {
        let line = self.input.trim().to_string();
        if line.is_empty() {
            self.cancel_inflight();
            self.ghost = None;
            self.peeling_tokens = false;
            self.status_toast = None;
            self.at_prompt = false;
            return write_all_fd(master_fd, b"\r");
        }

        if line == ":scout" || line.starts_with(":scout ") {
            self.cancel_inflight();
            self.ghost = None;
            self.peeling_tokens = false;
            self.input.clear();
            self.cursor = 0;
            self.cursor_at_end = true;
            self.shadow_dirty = false;
            self.edited_since_dirty = false;
            self.apply_buf_to_bash(master_fd, "")?;
            match apply_inline_scout_command(&line, &mut self.scout_cfg) {
                Ok(msg) => self.status_toast = Some((msg, ToastKind::Info)),
                Err(msg) => self.status_toast = Some((msg, ToastKind::Err)),
            }
            return Ok(());
        }

        if let Some(rest) = line.strip_prefix("??") {
            let goal = rest.trim().to_string();
            if goal.len() < 3 {
                self.status_toast = Some((
                    "Usage: ?? <what you want to find or do>".to_string(),
                    ToastKind::Info,
                ));
                return Ok(());
            }
            self.cancel_inflight();
            self.ghost = None;
            self.peeling_tokens = false;
            self.status_toast = None;
            if let Some(ref path) = self.history_path {
                let _ = budget::append_cmd_history(path, &line);
            }
            self.pending_scout_goal = Some(goal);
            return Ok(());
        }

        if line.starts_with('#') || line.starts_with('?') {
            if !self.accept_full_ghost(master_fd)? {
                self.force_synthesize_now();
            }
            return Ok(());
        }

        let model_risk = match &self.accepted_ghost_risk {
            Some((accepted, risk)) if accepted.trim() == line => *risk,
            _ => RiskLevel::Safe,
        };
        let (risk, local_reason) = assess_command_risk(&line, model_risk);
        if risk == RiskLevel::Destructive {
            self.cancel_inflight();
            self.ghost = None;
            self.peeling_tokens = false;
            self.status_toast = None;
            self.pending_confirm = Some(PendingConfirm {
                cmd: line,
                reason: local_reason.unwrap_or("flagged destructive").to_string(),
            });
            return Ok(());
        }

        self.execute_confirmed_enter(master_fd, line)
    }

    fn execute_confirmed_enter(&mut self, master_fd: RawFd, line: String) -> Result<()> {
        self.cancel_inflight();
        self.ghost = None;
        self.peeling_tokens = false;
        self.status_toast = None;
        self.pending_confirm = None;
        self.last_submitted_cmd = Some(line.clone());
        if let Some(ref path) = self.history_path {
            let _ = budget::append_cmd_history(path, &line);
        }
        self.at_prompt = false;
        self.redraw_settle_until = None;
        self.input.clear();
        self.cursor = 0;
        self.cursor_at_end = true;
        self.shadow_dirty = false;
        self.edited_since_dirty = false;
        write_all_fd(master_fd, b"\r")
    }

    fn sync_from_state_file(&mut self) {
        if let Ok(raw) = fs::read_to_string(&self.state_file) {
            let (pt_str, line_raw) = raw.split_once('\n').unwrap_or(("0", raw.as_str()));
            let line = line_raw.to_string();
            let char_len = line.chars().count();
            let point = pt_str.trim().parse::<usize>().unwrap_or(char_len).min(char_len);
            self.input = line;
            self.cursor = point;
            self.cursor_at_end = self.cursor == char_len;
            self.shadow_dirty = false;
            self.edited_since_dirty = false;
            self.dirty_sync_until = None;
        }
    }

    fn build_overlay_ansi(&self, avail_cols: usize) -> Option<String> {
        if avail_cols < 4 {
            return None;
        }

        if let Some(ref confirm) = self.pending_confirm {
            let shown = format_destructive_confirm_overlay(&confirm.reason, avail_cols);
            return Some(wrap_overlay_seq(&format!("\x1b[1;31m{shown}")));
        }

        if !self.watching && self.status_toast.is_none() {
            return None;
        }

        if let Some(ref g) = self.ghost {
            let (badge, badge_ansi, cmd_ansi) = match g.risk {
                RiskLevel::Safe => ("", "\x1b[32m", "\x1b[90m"),
                RiskLevel::Moderate => ("[MOD] ", "\x1b[33m", "\x1b[90m"),
                RiskLevel::Destructive => ("[DESTRUCTIVE] ", "\x1b[1;31m", "\x1b[31m"),
            };
            let prefix = format!("  \u{21e5} {badge}");
            let prefix_w = string_display_width(&prefix);
            if prefix_w >= avail_cols {
                let compact = truncate_chars_cols("  \u{21e5} ...", avail_cols);
                return Some(wrap_overlay_seq(&format!("{badge_ansi}{compact}")));
            }

            let mut rem = avail_cols - prefix_w;
            let cmd_shown = truncate_chars_cols(&g.cmd, rem);
            rem = rem.saturating_sub(string_display_width(&cmd_shown));

            let mut why_part = String::new();
            if rem > 6 && !g.why.is_empty() {
                let candidate_why = format!("  \u{2014} {}", g.why);
                why_part = truncate_chars_cols(&candidate_why, rem);
            }

            return Some(wrap_overlay_seq(&format!(
                "{badge_ansi}{prefix}\x1b[0m{cmd_ansi}{cmd_shown}\x1b[0m\x1b[2;37m{why_part}"
            )));
        }

        if self.in_flight && self.watching {
            let shown = truncate_chars_cols("  \u{22ef}", avail_cols);
            return Some(wrap_overlay_seq(&format!("\x1b[90m{shown}")));
        }

        if let Some((ref msg, kind)) = self.status_toast {
            let ansi = match kind {
                ToastKind::Dim => "\x1b[90m",
                ToastKind::Info => "\x1b[36m",
                ToastKind::Warn => "\x1b[33m",
                ToastKind::Err => "\x1b[31m",
            };
            let shown = truncate_chars_cols(&format!("  {msg}"), avail_cols);
            return Some(wrap_overlay_seq(&format!("{ansi}{shown}")));
        }

        None
    }

    fn refresh_overlay(&mut self, stdout: &mut io::Stdout, parser: &PtyOutputParser) -> Result<()> {
        if self.redraw_settle_until.is_some() {
            return Ok(());
        }
        let eligible = self.at_prompt
            && !parser.in_alt_screen
            && self.cursor_at_end
            && (self.watching || self.status_toast.is_some() || self.pending_confirm.is_some());

        if !eligible {
            return self.clear_overlay(stdout);
        }

        let avail = parser
            .term_cols
            .saturating_sub(parser.est_col)
            .saturating_sub(1);
        let desired = self.build_overlay_ansi(avail);

        match desired {
            None => self.clear_overlay(stdout),
            Some(seq) => {
                if self.overlay_visible && self.last_rendered_overlay == seq {
                    return Ok(());
                }
                if self.overlay_visible {
                    stdout.write_all(b"\x1b[K")?;
                }
                stdout.write_all(seq.as_bytes())?;
                stdout.flush()?;
                self.overlay_visible = true;
                self.last_rendered_overlay = seq;
                Ok(())
            }
        }
    }
}

fn wrap_overlay_seq(inner: &str) -> String {
    // Re-enable DECAWM (`?7h`) before DECRC (`\x1b8`), because DECRC does not restore `?7` in tmux/VTE.
    format!("\x1b7\x1b[?7l{inner}\x1b[0m\x1b[?7h\x1b8")
}

fn string_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn truncate_chars_cols(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if string_display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "\u{2026}".to_string();
    }
    let limit = max_cols - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = char_display_width(ch);
        if used + w > limit {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('\u{2026}');
    out
}

enum PtyRead {
    Chunk(Vec<u8>),
    Eof,
}

#[derive(Debug)]
enum StdinTok<'a> {
    AltE,
    AltH,
    AltL,
    AltS,
    AltX,
    CtrlC,
    CtrlF,
    CtrlG,
    CtrlT,
    CtrlU,
    CtrlW,
    Tab,
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    LoneEsc,
    HistoryNav(&'a [u8]),
    OtherEsc(&'a [u8]),
    Char(char, &'a [u8]),
    OtherByte(&'a [u8]),
}

fn next_stdin_token<'a>(bytes: &'a [u8], pos: &mut usize) -> StdinTok<'a> {
    let start = *pos;
    let b = bytes[start];
    if b == 0x1b {
        if start + 1 >= bytes.len() {
            *pos += 1;
            return StdinTok::LoneEsc;
        }
        let b1 = bytes[start + 1];
        if b1 == b'e' || b1 == b'E' {
            *pos += 2;
            return StdinTok::AltE;
        }
        if b1 == b'h' || b1 == b'H' {
            *pos += 2;
            return StdinTok::AltH;
        }
        if b1 == b'l' || b1 == b'L' {
            *pos += 2;
            return StdinTok::AltL;
        }
        if b1 == b's' || b1 == b'S' {
            *pos += 2;
            return StdinTok::AltS;
        }
        if b1 == b'x' || b1 == b'X' {
            *pos += 2;
            return StdinTok::AltX;
        }
        if b1 == b'[' {
            let mut end = start + 2;
            while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() {
                end += 1;
            }
            *pos = end;
            let seq = &bytes[start..end];
            return match seq {
                b"\x1b[C" => StdinTok::Right,
                b"\x1b[D" => StdinTok::Left,
                b"\x1b[H" | b"\x1b[1~" => StdinTok::Home,
                b"\x1b[F" | b"\x1b[4~" => StdinTok::End,
                b"\x1b[3~" => StdinTok::Delete,
                b"\x1b[A" | b"\x1b[B" => StdinTok::HistoryNav(seq),
                _ => StdinTok::OtherEsc(seq),
            };
        }
        if b1 == b'O' {
            if start + 2 < bytes.len() {
                let seq = &bytes[start..start + 3];
                *pos += 3;
                return match seq {
                    b"\x1bOC" => StdinTok::Right,
                    b"\x1bOD" => StdinTok::Left,
                    b"\x1bOH" => StdinTok::Home,
                    b"\x1bOF" => StdinTok::End,
                    b"\x1bOA" | b"\x1bOB" => StdinTok::HistoryNav(seq),
                    _ => StdinTok::OtherEsc(seq),
                };
            }
            *pos = bytes.len();
            return StdinTok::OtherEsc(&bytes[start..]);
        }
        *pos += 2;
        return StdinTok::OtherEsc(&bytes[start..start + 2]);
    }

    if b < 0x80 {
        *pos += 1;
        let raw = &bytes[start..start + 1];
        return match b {
            0x01 => StdinTok::Home,
            0x03 => StdinTok::CtrlC,
            0x05 => StdinTok::End,
            0x06 => StdinTok::CtrlF,
            0x07 => StdinTok::CtrlG,
            0x09 => StdinTok::Tab,
            0x0a | 0x0d => StdinTok::Enter,
            0x0e | 0x10 | 0x12 => StdinTok::HistoryNav(raw),
            0x14 => StdinTok::CtrlT,
            0x15 => StdinTok::CtrlU,
            0x17 => StdinTok::CtrlW,
            0x08 | 0x7f => StdinTok::Backspace,
            0x20..=0x7e => StdinTok::Char(b as char, raw),
            _ => StdinTok::OtherByte(raw),
        };
    }

    let max_len = (bytes.len() - start).min(4);
    for len in 1..=max_len {
        if let Ok(s) = std::str::from_utf8(&bytes[start..start + len]) {
            if let Some(ch) = s.chars().next() {
                *pos += len;
                return StdinTok::Char(ch, &bytes[start..start + len]);
            }
        }
    }
    *pos += 1;
    StdinTok::OtherByte(&bytes[start..start + 1])
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

fn query_winsize(fd: RawFd) -> libc::winsize {
    let mut ws = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0
    {
        ws
    } else {
        libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

fn is_bash_foreground(master_fd: RawFd, bash_pgid: libc::pid_t) -> bool {
    let fg = unsafe { libc::tcgetpgrp(master_fd) };
    fg == bash_pgid
}

fn write_all_fd(fd: RawFd, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("Failed writing to PTY master");
        }
        data = &data[n as usize..];
    }
    Ok(())
}

fn spawn_fd_reader_thread(
    read_fd: RawFd,
    shutdown_fd: RawFd,
    stop_flag: Arc<AtomicBool>,
    on_bytes: impl Fn(Vec<u8>) -> bool + Send + 'static,
    on_eof: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let mut fds = [
                libc::pollfd {
                    fd: read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: shutdown_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let pr = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if pr < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
                || stop_flag.load(Ordering::Relaxed)
            {
                break;
            }
            if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    if !on_bytes(buf[..n as usize].to_vec()) {
                        break;
                    }
                } else if n == 0 {
                    on_eof();
                    break;
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.raw_os_error() == Some(libc::EIO) {
                        on_eof();
                    }
                    break;
                }
            }
        }
    })
}

fn render_wrap_banner(
    start_watching: bool,
    provider: ProviderKind,
    model_name: &str,
    scout_depth: usize,
) -> String {
    let badge = provider.as_badge_str();
    let depth_tag = if scout_depth == 0 {
        "off".to_string()
    } else {
        format!("d{scout_depth}")
    };
    if start_watching {
        format!(
            "\x1b[1;36m\u{25cf} ember-ghost\x1b[0m \x1b[90m[{badge} {model_name}]\x1b[0m\r\n\
             \x1b[90m  \x1b[36mAlt+E \x1b[90m  sleep / wake ghost\r\n\
             \x1b[90m  \x1b[36mTab   \x1b[90m  accept command\r\n\
             \x1b[90m  \x1b[36mRight \x1b[90m  accept next word\r\n\
             \x1b[90m  \x1b[36mAlt+H \x1b[90m  explain command\r\n\
             \x1b[90m  \x1b[36mAlt+S \x1b[90m  cycle scout depth ({depth_tag})\r\n\
             \x1b[90m  \x1b[36m??    \x1b[90m  read-only scout\r\n\
             \x1b[90m  \x1b[36m^T    \x1b[90m  learn tool docs\r\n\
             \x1b[90m  \x1b[36m^F    \x1b[90m  auto-fix failed cmd\r\n\
             \x1b[90m  \x1b[36m:scout\x1b[90m  set depth (:scout 0..10)\x1b[0m\r\n"
        )
    } else {
        format!(
            "\x1b[90m\u{25cb} ember-ghost standby [{badge} {model_name}]\r\n\
             \x1b[90m  \x1b[36mAlt+E \x1b[90m  wake live ghost\x1b[0m\r\n"
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_wrap(
    cfg: BackendConfig,
    profile: EnvProfile,
    static_prefix: String,
    scout_cfg: DirScoutConfig,
    initial_docs: VecDeque<ToolDoc>,
    initial_cache: HashMap<String, ToolDoc>,
    start_watching: bool,
    auto_fix_on_error: bool,
) -> Result<()> {
    if env::var("EMBER_WRAP_ACTIVE").as_deref() == Ok("1") {
        bail!("Already inside an ember-ghost-sh --wrap session (press Alt+E to toggle live ghost watching)");
    }

    let provider = cfg.provider;
    let synthesizer = OpenAiCompatSynthesizer::new(cfg, static_prefix)?;
    let offline_mode = !synthesizer.is_configured();
    let model_name = synthesizer.model_name().to_string();

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SynthEvent>();
    let (_budget, circuit_lock_reason, job_tx, wrap_ledger) =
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
                (initial, lock_reason, Some(tx), Some(ledger))
            }
            Err(err) => (
                PersistedBudget::fresh(DEFAULT_HARD_CAP_USD),
                Some(err.to_string()),
                None,
                None,
            ),
        };

    let runtime = SessionRuntime::create()?;
    let pending_seed = env::var("EMBER_SEED_LINE")
        .ok()
        .map(|s| s.trim_matches(['\r', '\n']).to_string())
        .filter(|s| !s.trim().is_empty());

    let ws = query_winsize(libc::STDOUT_FILENO);
    let term_cols = (ws.ws_col as usize).max(20);

    let mut master_fd: RawFd = -1;
    let mut slave_fd: RawFd = -1;
    if unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            &ws,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("openpty failed");
    }
    set_cloexec(master_fd);
    set_cloexec(slave_fd);
    let mut master_guard = FdGuard::new(master_fd);
    let mut slave_guard = FdGuard::new(slave_fd);

    let mut pipe_fds = [0 as RawFd; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("pipe failed");
    }
    set_cloexec(pipe_fds[0]);
    set_cloexec(pipe_fds[1]);
    let mut shutdown_r = FdGuard::new(pipe_fds[0]);
    let mut shutdown_w = FdGuard::new(pipe_fds[1]);

    let cwd = logical_current_dir()?;
    let git_branch = current_git_branch(&cwd);

    let raw_bash_fd = slave_guard.raw();
    let raw_master_fd = master_guard.raw();
    let mut cmd = Command::new("bash");
    cmd.arg("--rcfile")
        .arg(&runtime.rc_path)
        .arg("-i")
        .current_dir(&cwd)
        .env("EMBER_WRAP_ACTIVE", "1")
        .env_remove("EMBER_SEED_LINE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(raw_bash_fd, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(raw_bash_fd, libc::STDIN_FILENO) == -1
                || libc::dup2(raw_bash_fd, libc::STDOUT_FILENO) == -1
                || libc::dup2(raw_bash_fd, libc::STDERR_FILENO) == -1
            {
                return Err(io::Error::last_os_error());
            }
            if raw_bash_fd > libc::STDERR_FILENO {
                libc::close(raw_bash_fd);
            }
            libc::close(raw_master_fd);
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("Failed spawning wrapped bash session")?;
    let bash_pid = child
        .id()
        .map(|id| id as libc::pid_t)
        .context("Spawned bash missing PID")?;
    slave_guard.close_now();

    let mut raw_tty = RawTerminalGuard::enter_if_tty(libc::STDIN_FILENO)?;

    let mut stdout = io::stdout();
    let banner = render_wrap_banner(start_watching, provider, &model_name, scout_cfg.depth);
    stdout.write_all(banner.as_bytes())?;
    stdout.flush()?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let (pty_tx, mut pty_rx) = mpsc::unbounded_channel::<PtyRead>();
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let pty_eof_tx = pty_tx.clone();
    let pty_thread = spawn_fd_reader_thread(
        master_guard.raw(),
        shutdown_r.raw(),
        stop_flag.clone(),
        move |chunk| pty_tx.send(PtyRead::Chunk(chunk)).is_ok(),
        move || {
            let _ = pty_eof_tx.send(PtyRead::Eof);
        },
    );

    let stdin_thread = spawn_fd_reader_thread(
        libc::STDIN_FILENO,
        shutdown_r.raw(),
        stop_flag.clone(),
        move |chunk| stdin_tx.send(chunk).is_ok(),
        || {},
    );

    let mut session = WrapSession {
        profile,
        cwd,
        git_branch,
        scout_cfg,
        provider,
        model_name,
        offline_mode,
        circuit_lock_reason,
        watching: start_watching,
        at_prompt: false,
        in_command: false,
        auto_fix_on_error,
        input: String::new(),
        cursor: 0,
        cursor_at_end: true,
        shadow_dirty: false,
        edited_since_dirty: false,
        seq: 0,
        in_flight: false,
        suppress_auto_synth: false,
        peeling_tokens: false,
        allow_empty_input_ghost: false,
        ghost: None,
        pending_confirm: None,
        accepted_ghost_risk: None,
        last_failed: None,
        last_submitted_cmd: None,
        last_intent: None,
        status_toast: None,
        pending_seed,
        pending_sync_action: None,
        pending_explain: false,
        pending_scout_goal: None,
        redraw_settle_until: None,
        dirty_sync_until: None,
        overlay_visible: false,
        last_rendered_overlay: String::new(),
        history: RollingHistory::default(),
        history_path: budget::history_file_path().ok(),
        pinned_tools: initial_docs,
        tool_doc_cache: initial_cache,
        line_file: runtime.line_file.clone(),
        state_file: runtime.state_file.clone(),
        msg_file: runtime.msg_file.clone(),
        job_tx,
        synthesizer,
        ledger: wrap_ledger,
    };

    let mut parser = PtyOutputParser::new(&runtime.nonce, term_cols);
    let mut winch = signal(SignalKind::window_change())?;

    let loop_res: Result<()> = loop {
        let dirty_deadline = session.dirty_sync_until;
        let redraw_deadline = session.redraw_settle_until;

        tokio::select! {
            _ = winch.recv() => {
                let _ = session.clear_overlay(&mut stdout);
                let new_ws = query_winsize(libc::STDOUT_FILENO);
                parser.term_cols = (new_ws.ws_col as usize).max(20);
                unsafe {
                    libc::ioctl(master_guard.raw(), libc::TIOCSWINSZ, &new_ws);
                }
                let _ = session.refresh_overlay(&mut stdout, &parser);
            }

            _ = async {
                if let Some(dl) = dirty_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if dirty_deadline.is_some() => {
                session.dirty_sync_until = None;
                if session.watching && session.at_prompt && !parser.in_alt_screen && session.shadow_dirty {
                    let _ = session.request_rlsync(master_guard.raw(), PostSyncAction::DebounceAfterEdit);
                }
            }

            _ = async {
                if let Some(dl) = redraw_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if redraw_deadline.is_some() => {
                session.redraw_settle_until = None;
                let _ = session.refresh_overlay(&mut stdout, &parser);
            }

            maybe_pty = pty_rx.recv() => {
                let Some(first) = maybe_pty else { break Ok(()); };
                let mut chunks = vec![first];
                while let Ok(more) = pty_rx.try_recv() {
                    chunks.push(more);
                    if chunks.len() >= 32 {
                        break;
                    }
                }

                let mut got_eof = false;
                let mut combined_out = Vec::new();
                let mut osc_events = Vec::new();
                session.clear_overlay_deferred(&mut combined_out);
                parser.saw_visible_output_since_clear = false;

                for item in chunks {
                    match item {
                        PtyRead::Eof => {
                            got_eof = true;
                        }
                        PtyRead::Chunk(bytes) => {
                            let (clean_bytes, mut evs) = parser.feed(&bytes);
                            combined_out.extend_from_slice(&clean_bytes);
                            osc_events.append(&mut evs);
                        }
                    }
                }

                if !combined_out.is_empty() {
                    stdout.write_all(&combined_out)?;
                    stdout.flush()?;
                }

                if session.redraw_settle_until.is_some() && (parser.est_col > 0 || parser.saw_visible_output_since_clear) {
                    session.redraw_settle_until = None;
                }

                for ev in osc_events {
                    match ev {
                        OscEvent::PreExec => {
                            session.at_prompt = false;
                            session.in_command = true;
                            session.pending_confirm = None;
                            session.ghost = None;
                            session.dirty_sync_until = None;
                            session.redraw_settle_until = None;
                            parser.begin_cmd_capture();
                        }
                        OscEvent::PreCmd { exit_code, pwd } => {
                            let was_in_cmd = session.in_command;
                            let captured = if was_in_cmd {
                                parser.finish_cmd_capture()
                            } else {
                                String::new()
                            };
                            let executed_cmd = session.last_submitted_cmd.take();

                            if !pwd.is_empty() {
                                let p = PathBuf::from(&pwd);
                                if p.is_dir() && p != session.cwd {
                                    session.cwd = p;
                                    session.git_branch = current_git_branch(&session.cwd);
                                }
                            }

                            session.in_command = false;
                            session.at_prompt = true;
                            parser.in_alt_screen = false;
                            session.input.clear();
                            session.cursor = 0;
                            session.cursor_at_end = true;
                            session.shadow_dirty = false;
                            session.edited_since_dirty = false;
                            session.dirty_sync_until = None;
                            session.ghost = None;
                            session.peeling_tokens = false;
                            session.pending_confirm = None;
                            session.accepted_ghost_risk = None;

                            if was_in_cmd {
                                invalidate_context_cache();
                                let cmd_label = executed_cmd
                                    .unwrap_or_else(|| "(shell command)".to_string());
                                if cmd_may_mutate_dirs(&cmd_label) {
                                    invalidate_dir_scout_cache();
                                }
                                let scrubbed = session.history.push(
                                    cmd_label.clone(),
                                    exit_code,
                                    &captured,
                                    "",
                                );
                                let actionable = if cmd_label == "(shell command)" && exit_code == 1 && captured.trim().is_empty() {
                                    false
                                } else {
                                    is_actionable_failure(
                                        &cmd_label,
                                        exit_code,
                                        matches!(exit_code, 130 | 137),
                                        &captured,
                                    )
                                };
                                if actionable {
                                    session.last_failed = Some(FailedCommand {
                                        cmd: cmd_label,
                                        exit_code,
                                    });
                                    if session.auto_fix_on_error && session.watching && session.can_dispatch_ai() {
                                        session.trigger_autofix();
                                    } else if session.watching {
                                        let note = if scrubbed > 0 {
                                            format!("scrubbed {scrubbed} secret(s) \u{2022} exit {exit_code} (^F to auto-fix)")
                                        } else {
                                            format!("exit {exit_code} \u{2014} ^F to auto-fix")
                                        };
                                        session.status_toast = Some((note, ToastKind::Dim));
                                    }
                                } else {
                                    session.last_failed = None;
                                    if scrubbed > 0 && session.watching {
                                        session.status_toast = Some((
                                            format!("scrubbed {scrubbed} secret(s) from [HIST]"),
                                            ToastKind::Dim,
                                        ));
                                    }
                                }
                            }

                            if let Some(seed) = session.pending_seed.take() {
                                session.watching = true;
                                session.input = seed.clone();
                                session.cursor = seed.chars().count();
                                session.cursor_at_end = true;
                                session.shadow_dirty = false;
                                session.apply_buf_to_bash(master_guard.raw(), &seed)?;
                                session.on_input_mutated(true);
                            }
                        }
                        OscEvent::ReadlineSync => {
                            session.sync_from_state_file();
                            if let Some(action) = session.pending_sync_action.take() {
                                match action {
                                    PostSyncAction::DebounceAfterEdit => {
                                        session.on_input_mutated(false);
                                    }
                                    PostSyncAction::WakeAndSynth => {
                                        session.on_input_mutated(true);
                                    }
                                    PostSyncAction::ForceSynthesize => {
                                        session.force_synthesize_now();
                                    }
                                    PostSyncAction::LearnTool => {
                                        session.learn_tool_now(&mut stdout, &parser).await;
                                    }
                                    PostSyncAction::ExplainCommand => {
                                        session.pending_explain = true;
                                    }
                                    PostSyncAction::SubmitEnter => {
                                        session.submit_enter(master_guard.raw())?;
                                    }
                                }
                            }
                        }
                    }
                }

                if got_eof {
                    break Ok(());
                }

                if session.pending_explain {
                    session.pending_explain = false;
                    run_wrap_explain(
                        &mut session,
                        &mut stdout,
                        &parser,
                        master_guard.raw(),
                        &mut pty_rx,
                        &mut stdin_rx,
                    )
                    .await?;
                } else if let Some(goal) = session.pending_scout_goal.take() {
                    run_wrap_scout(
                        &mut session,
                        &mut stdout,
                        &parser,
                        master_guard.raw(),
                        &mut pty_rx,
                        &mut stdin_rx,
                        &goal,
                    )
                    .await?;
                }

                session.refresh_overlay(&mut stdout, &parser)?;
            }

            Some(synth_ev) = event_rx.recv() => {
                match synth_ev {
                    SynthEvent::Started { seq } if seq == session.seq => {
                        session.in_flight = true;
                    }
                    SynthEvent::CircuitTripped { message } => {
                        session.in_flight = false;
                        session.ghost = None;
                        session.circuit_lock_reason = Some(message.clone());
                        session.status_toast = Some((message, ToastKind::Err));
                    }
                    SynthEvent::Ready { seq, prediction, .. } => {
                        if seq == session.seq
                            && session.watching
                            && session.at_prompt
                            && !parser.in_alt_screen
                            && !session.suppress_auto_synth
                            && (!session.input.is_empty() || session.allow_empty_input_ghost)
                        {
                            session.in_flight = false;
                            if session.allow_empty_input_ghost {
                                session.status_toast = None;
                            }
                            if !prediction.cmd.is_empty() {
                                session.ghost = Some(prediction);
                            }
                        }
                    }
                    SynthEvent::Error { seq, message } if seq == session.seq => {
                        session.in_flight = false;
                        session.status_toast = Some((message, ToastKind::Err));
                    }
                    _ => {}
                }
                session.refresh_overlay(&mut stdout, &parser)?;
            }

            maybe_in = stdin_rx.recv() => {
                let Some(raw_bytes) = maybe_in else { break Ok(()); };
                if raw_bytes.is_empty() {
                    continue;
                }

                let bash_fg = session.at_prompt
                    && !parser.in_alt_screen
                    && is_bash_foreground(master_guard.raw(), bash_pid);

                if !bash_fg {
                    session.clear_overlay(&mut stdout)?;
                    write_all_fd(master_guard.raw(), &raw_bytes)?;
                    continue;
                }

                if session.pending_confirm.is_some() {
                    session.clear_overlay(&mut stdout)?;
                    if let Some(pending) = session.pending_confirm.take() {
                        if raw_bytes == b"y" || raw_bytes == b"Y" {
                            session.execute_confirmed_enter(master_guard.raw(), pending.cmd)?;
                        } else {
                            session.status_toast = Some((
                                "Cancelled destructive command \u{2014} edit or ^C".to_string(),
                                ToastKind::Warn,
                            ));
                            session.refresh_overlay(&mut stdout, &parser)?;
                        }
                    }
                    continue;
                }

                if !session.watching {
                    if raw_bytes == b"\x1be" || raw_bytes == b"\x1bE" {
                        session.clear_overlay(&mut stdout)?;
                        session.watching = true;
                        session.status_toast = Some((
                            format!(
                                "\u{25cf} ghost ON [{} {}] (Alt+E: sleep)",
                                session.provider.as_badge_str(),
                                session.model_name
                            ),
                            ToastKind::Info,
                        ));
                        if session.shadow_dirty {
                            session.request_rlsync(
                                master_guard.raw(),
                                PostSyncAction::WakeAndSynth,
                            )?;
                        } else if !session.input.is_empty() {
                            session.on_input_mutated(true);
                        }
                        session.refresh_overlay(&mut stdout, &parser)?;
                        continue;
                    }

                    session.clear_overlay(&mut stdout)?;
                    session.status_toast = None;
                    if raw_bytes.contains(&b'\r') || raw_bytes.contains(&b'\n') || raw_bytes.contains(&0x03) {
                        session.at_prompt = false;
                        session.input.clear();
                        session.cursor = 0;
                        session.shadow_dirty = false;
                    } else {
                        session.shadow_dirty = true;
                    }
                    write_all_fd(master_guard.raw(), &raw_bytes)?;
                    continue;
                }

                session.clear_overlay(&mut stdout)?;

                // Preserve bracketed paste chunks verbatim.
                if contains_subslice(&raw_bytes, b"\x1b[200~") {
                    session.cancel_inflight();
                    session.ghost = None;
                    session.peeling_tokens = false;
                    session.status_toast = None;
                    session.shadow_dirty = true;
                    session.edited_since_dirty = true;
                    session.cursor_at_end = true;
                    session.dirty_sync_until =
                        Some(Instant::now() + Duration::from_millis(DIRTY_SYNC_DELAY_MS));
                    write_all_fd(master_guard.raw(), &raw_bytes)?;
                    session.refresh_overlay(&mut stdout, &parser)?;
                    continue;
                }

                let mut pos = 0usize;
                while pos < raw_bytes.len() {
                    let tok = next_stdin_token(&raw_bytes, &mut pos);
                    match tok {
                        StdinTok::AltE => {
                            session.watching = false;
                            session.cancel_inflight();
                            session.ghost = None;
                            session.peeling_tokens = false;
                            session.dirty_sync_until = None;
                            session.status_toast = Some((
                                "\u{25cb} ghost OFF (Alt+E to wake)".to_string(),
                                ToastKind::Dim,
                            ));
                        }
                        StdinTok::AltH => {
                            session.status_toast = None;
                            if session.shadow_dirty {
                                session.request_rlsync(
                                    master_guard.raw(),
                                    PostSyncAction::ExplainCommand,
                                )?;
                            } else {
                                session.pending_explain = true;
                            }
                        }
                        StdinTok::Tab => {
                            if !session.shadow_dirty && session.ghost.is_some() {
                                session.accept_full_ghost(master_guard.raw())?;
                            } else {
                                session.cancel_inflight();
                                session.ghost = None;
                                session.peeling_tokens = false;
                                session.status_toast = None;
                                session.shadow_dirty = true;
                                session.edited_since_dirty = false;
                                session.cursor_at_end = false;
                                write_all_fd(master_guard.raw(), b"\t")?;
                            }
                        }
                        StdinTok::Right => {
                            if !session.shadow_dirty
                                && session.cursor_at_end
                                && session.ghost.is_some()
                            {
                                session.accept_next_ghost_token(master_guard.raw())?;
                            } else {
                                if !session.shadow_dirty {
                                    let len = session.input.chars().count();
                                    if session.cursor < len {
                                        session.cursor += 1;
                                    }
                                    session.cursor_at_end = session.cursor == len;
                                }
                                write_all_fd(master_guard.raw(), b"\x1b[C")?;
                            }
                        }
                        StdinTok::Left => {
                            if !session.shadow_dirty {
                                session.cursor = session.cursor.saturating_sub(1);
                                session.cursor_at_end =
                                    session.cursor == session.input.chars().count();
                            } else {
                                session.cursor_at_end = false;
                            }
                            write_all_fd(master_guard.raw(), b"\x1b[D")?;
                        }
                        StdinTok::Home => {
                            if !session.shadow_dirty {
                                session.cursor = 0;
                                session.cursor_at_end = session.input.is_empty();
                            } else {
                                session.cursor_at_end = false;
                            }
                            write_all_fd(master_guard.raw(), b"\x01")?;
                        }
                        StdinTok::End => {
                            if !session.shadow_dirty {
                                session.cursor = session.input.chars().count();
                                session.cursor_at_end = true;
                            } else {
                                session.cursor_at_end = true;
                            }
                            write_all_fd(master_guard.raw(), b"\x05")?;
                        }
                        StdinTok::LoneEsc => {
                            if session.ghost.is_some()
                                || session.in_flight
                                || session.status_toast.is_some()
                            {
                                session.cancel_inflight();
                                session.ghost = None;
                                session.peeling_tokens = false;
                                session.status_toast = None;
                            } else {
                                write_all_fd(master_guard.raw(), b"\x1b")?;
                            }
                        }
                        StdinTok::CtrlC => {
                            session.cancel_inflight();
                            session.ghost = None;
                            session.peeling_tokens = false;
                            session.status_toast = None;
                            session.pending_confirm = None;
                            session.dirty_sync_until = None;
                            session.input.clear();
                            session.cursor = 0;
                            session.cursor_at_end = true;
                            session.shadow_dirty = false;
                            session.edited_since_dirty = false;
                            session.at_prompt = false;
                            write_all_fd(master_guard.raw(), b"\x03")?;
                        }
                        StdinTok::CtrlG => {
                            session.status_toast = None;
                            if session.shadow_dirty {
                                session.request_rlsync(
                                    master_guard.raw(),
                                    PostSyncAction::ForceSynthesize,
                                )?;
                            } else {
                                session.force_synthesize_now();
                            }
                        }
                        StdinTok::CtrlT | StdinTok::AltL => {
                            session.status_toast = None;
                            if session.shadow_dirty {
                                session.request_rlsync(
                                    master_guard.raw(),
                                    PostSyncAction::LearnTool,
                                )?;
                            } else {
                                session.learn_tool_now(&mut stdout, &parser).await;
                            }
                        }
                        StdinTok::AltX => {
                            session.pinned_tools.clear();
                            session.status_toast = Some((
                                "Cleared pinned tool docs".to_string(),
                                ToastKind::Dim,
                            ));
                        }
                        StdinTok::AltS => {
                            let msg = cycle_scout_depth_and_save(&mut session.scout_cfg);
                            session.status_toast = Some((msg, ToastKind::Info));
                        }
                        StdinTok::CtrlF => {
                            if !session.shadow_dirty && session.input.is_empty() {
                                session.trigger_autofix();
                            } else {
                                write_all_fd(master_guard.raw(), b"\x06")?;
                            }
                        }
                        StdinTok::Enter => {
                            session.status_toast = None;
                            if session.shadow_dirty {
                                session.request_rlsync(
                                    master_guard.raw(),
                                    PostSyncAction::SubmitEnter,
                                )?;
                            } else {
                                session.submit_enter(master_guard.raw())?;
                            }
                        }
                        StdinTok::Backspace => {
                            session.status_toast = None;
                            if !session.shadow_dirty {
                                if session.cursor > 0 {
                                    let end_b = byte_idx(&session.input, session.cursor);
                                    let start_b = byte_idx(&session.input, session.cursor - 1);
                                    session.input.replace_range(start_b..end_b, "");
                                    session.cursor -= 1;
                                    session.cursor_at_end =
                                        session.cursor == session.input.chars().count();
                                    session.on_input_mutated(false);
                                }
                            } else {
                                session.ghost = None;
                                session.edited_since_dirty = true;
                                session.dirty_sync_until = Some(
                                    Instant::now() + Duration::from_millis(DIRTY_SYNC_DELAY_MS),
                                );
                            }
                            write_all_fd(master_guard.raw(), b"\x7f")?;
                        }
                        StdinTok::Delete => {
                            session.status_toast = None;
                            if !session.shadow_dirty {
                                let len = session.input.chars().count();
                                if session.cursor < len {
                                    let start_b = byte_idx(&session.input, session.cursor);
                                    let end_b = byte_idx(&session.input, session.cursor + 1);
                                    session.input.replace_range(start_b..end_b, "");
                                    session.cursor_at_end =
                                        session.cursor == session.input.chars().count();
                                    session.on_input_mutated(false);
                                }
                            } else {
                                session.ghost = None;
                                session.edited_since_dirty = true;
                                session.dirty_sync_until = Some(
                                    Instant::now() + Duration::from_millis(DIRTY_SYNC_DELAY_MS),
                                );
                            }
                            write_all_fd(master_guard.raw(), b"\x1b[3~")?;
                        }
                        StdinTok::CtrlU => {
                            session.status_toast = None;
                            if !session.shadow_dirty {
                                let end_b = byte_idx(&session.input, session.cursor);
                                session.input.replace_range(..end_b, "");
                                session.cursor = 0;
                                session.cursor_at_end = session.input.is_empty();
                                session.on_input_mutated(false);
                            } else {
                                session.ghost = None;
                                session.edited_since_dirty = true;
                                session.dirty_sync_until = Some(
                                    Instant::now() + Duration::from_millis(DIRTY_SYNC_DELAY_MS),
                                );
                            }
                            write_all_fd(master_guard.raw(), b"\x15")?;
                        }
                        StdinTok::CtrlW => {
                            session.status_toast = None;
                            if !session.shadow_dirty {
                                delete_prev_word(&mut session.input, &mut session.cursor);
                                session.cursor_at_end =
                                    session.cursor == session.input.chars().count();
                                session.on_input_mutated(false);
                            } else {
                                session.ghost = None;
                                session.edited_since_dirty = true;
                                session.dirty_sync_until = Some(
                                    Instant::now() + Duration::from_millis(DIRTY_SYNC_DELAY_MS),
                                );
                            }
                            write_all_fd(master_guard.raw(), b"\x17")?;
                        }
                        StdinTok::HistoryNav(raw) => {
                            session.cancel_inflight();
                            session.ghost = None;
                            session.peeling_tokens = false;
                            session.status_toast = None;
                            session.shadow_dirty = true;
                            session.edited_since_dirty = false;
                            session.cursor_at_end = false;
                            session.dirty_sync_until = None;
                            write_all_fd(master_guard.raw(), raw)?;
                        }
                        StdinTok::Char(ch, raw) => {
                            session.status_toast = None;
                            if !session.shadow_dirty {
                                let b = byte_idx(&session.input, session.cursor);
                                session.input.insert(b, ch);
                                session.cursor += 1;
                                session.cursor_at_end =
                                    session.cursor == session.input.chars().count();
                                session.on_input_mutated(false);
                            } else {
                                session.ghost = None;
                                session.edited_since_dirty = true;
                                session.dirty_sync_until = Some(
                                    Instant::now() + Duration::from_millis(DIRTY_SYNC_DELAY_MS),
                                );
                            }
                            write_all_fd(master_guard.raw(), raw)?;
                        }
                        StdinTok::OtherEsc(raw) | StdinTok::OtherByte(raw) => {
                            session.cancel_inflight();
                            session.ghost = None;
                            session.peeling_tokens = false;
                            session.status_toast = None;
                            session.shadow_dirty = true;
                            session.edited_since_dirty = false;
                            session.cursor_at_end = false;
                            write_all_fd(master_guard.raw(), raw)?;
                        }
                    }
                }

                session.refresh_overlay(&mut stdout, &parser)?;
                if session.pending_explain {
                    session.pending_explain = false;
                    run_wrap_explain(
                        &mut session,
                        &mut stdout,
                        &parser,
                        master_guard.raw(),
                        &mut pty_rx,
                        &mut stdin_rx,
                    )
                    .await?;
                    session.refresh_overlay(&mut stdout, &parser)?;
                } else if let Some(goal) = session.pending_scout_goal.take() {
                    run_wrap_scout(
                        &mut session,
                        &mut stdout,
                        &parser,
                        master_guard.raw(),
                        &mut pty_rx,
                        &mut stdin_rx,
                        &goal,
                    )
                    .await?;
                    session.refresh_overlay(&mut stdout, &parser)?;
                }
            }
        }
    };

    let _ = session.clear_overlay(&mut stdout);
    stop_flag.store(true, Ordering::Release);
    shutdown_w.close_now();
    let _ = pty_thread.join();
    let _ = stdin_thread.join();
    shutdown_r.close_now();
    master_guard.close_now();
    raw_tty.restore();
    let _ = child.wait().await;

    loop_res
}

async fn run_wrap_explain(
    session: &mut WrapSession,
    stdout: &mut io::Stdout,
    parser: &PtyOutputParser,
    master_fd: RawFd,
    pty_rx: &mut mpsc::UnboundedReceiver<PtyRead>,
    stdin_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
) -> Result<()> {
    let target = if let Some(g) = &session.ghost {
        g.cmd.clone()
    } else if !session.input.trim().is_empty()
        && !session.input.trim_start().starts_with('#')
        && !session.input.trim_start().starts_with('?')
    {
        session.input.trim().to_string()
    } else if let Some(prev) = &session.last_submitted_cmd {
        prev.clone()
    } else {
        session.status_toast = Some((
            "Type or generate a command first, then press Alt+H".to_string(),
            ToastKind::Dim,
        ));
        return Ok(());
    };

    if !session.can_dispatch_ai() {
        session.status_toast = Some((
            "Teach Me unavailable in offline/locked mode".to_string(),
            ToastKind::Warn,
        ));
        return Ok(());
    }
    let Some(ledger) = session.ledger.clone() else {
        session.status_toast = Some(("Ledger unavailable".to_string(), ToastKind::Err));
        return Ok(());
    };

    session.status_toast = Some(("explaining command...".to_string(), ToastKind::Info));
    session.refresh_overlay(stdout, parser)?;

    let synth = session.synthesizer.clone();
    let cancel = CancellationToken::new();
    let explain_fut = explain_command(&synth, &ledger, &target, &cancel);
    tokio::pin!(explain_fut);

    let res = loop {
        tokio::select! {
            r = &mut explain_fut => break r,
            maybe_in = stdin_rx.recv() => {
                if let Some(bytes) = maybe_in {
                    if bytes.contains(&0x03) || bytes == b"\x1b" {
                        cancel.cancel();
                    }
                }
            }
            maybe_pty = pty_rx.recv() => {
                if let Some(PtyRead::Chunk(bytes)) = maybe_pty {
                    if !bytes.is_empty() {
                        session.clear_overlay(stdout)?;
                        stdout.write_all(&bytes)?;
                        stdout.flush()?;
                    }
                }
            }
        }
    };

    session.clear_overlay(stdout)?;
    match res {
        Ok((card, _)) => {
            let ansi = format_explain_ansi(&card, parser.term_cols);
            let restore = session.input.clone();
            session.cursor = restore.chars().count();
            session.cursor_at_end = true;
            session.shadow_dirty = false;
            session.edited_since_dirty = false;
            session.status_toast = None;
            session.apply_buf_with_msg(master_fd, &ansi, &restore)?;
        }
        Err(err) => {
            let msg = err.to_string();
            if msg == "cancelled" {
                session.status_toast = Some(("Cancelled Teach Me".to_string(), ToastKind::Dim));
            } else {
                session.status_toast = Some((msg, ToastKind::Err));
            }
        }
    }
    Ok(())
}

async fn run_wrap_scout(
    session: &mut WrapSession,
    stdout: &mut io::Stdout,
    parser: &PtyOutputParser,
    master_fd: RawFd,
    pty_rx: &mut mpsc::UnboundedReceiver<PtyRead>,
    stdin_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    goal: &str,
) -> Result<()> {
    if !session.can_dispatch_ai() {
        session.status_toast = Some((
            "Scout unavailable in offline/locked mode".to_string(),
            ToastKind::Warn,
        ));
        return Ok(());
    }
    let Some(ledger) = session.ledger.clone() else {
        session.status_toast = Some(("Ledger unavailable".to_string(), ToastKind::Err));
        return Ok(());
    };

    session.status_toast = Some((format!("scouting: {goal}"), ToastKind::Info));
    session.refresh_overlay(stdout, parser)?;

    let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<ScoutProgress>();
    let cancel = CancellationToken::new();
    let synth = session.synthesizer.clone();
    let cwd = session.cwd.clone();
    let git_branch = session.git_branch.clone();
    let scout_cfg = session.scout_cfg;
    let pinned = session.pinned_tools_vec();
    let mut scout_history = session.history.clone();

    let res = {
        let scout_fut = run_scout(
            &synth,
            &ledger,
            &cwd,
            git_branch.as_deref(),
            scout_cfg,
            &pinned,
            &mut scout_history,
            goal,
            &cancel,
            Some(prog_tx),
        );
        tokio::pin!(scout_fut);

        loop {
            tokio::select! {
                r = &mut scout_fut => break r,
                Some(prog) = prog_rx.recv() => {
                    match prog {
                        ScoutProgress::ProbeStarted { step, max_steps, cmd } => {
                            session.status_toast = Some((format!("[{step}/{max_steps}] {cmd}"), ToastKind::Info));
                            session.refresh_overlay(stdout, parser)?;
                        }
                    }
                }
                maybe_in = stdin_rx.recv() => {
                    if let Some(bytes) = maybe_in {
                        if bytes.contains(&0x03) || bytes == b"\x1b" {
                            cancel.cancel();
                        }
                    }
                }
                maybe_pty = pty_rx.recv() => {
                    if let Some(PtyRead::Chunk(bytes)) = maybe_pty {
                        if !bytes.is_empty() {
                            session.clear_overlay(stdout)?;
                            stdout.write_all(&bytes)?;
                            stdout.flush()?;
                        }
                    }
                }
            }
        }
    };
    session.history = scout_history;

    session.clear_overlay(stdout)?;
    match res {
        Ok(outcome) => {
            let mut block = format!("\x1b[1;36m\u{276f} ?? {}\x1b[0m\n", sanitize_clean_text(goal));
            for (idx, p_cmd) in outcome.probes_ran.iter().enumerate() {
                block.push_str(&format!(
                    "  \x1b[33m\u{21b3} [{}/{}] $\x1b[0m \x1b[90m{}\x1b[0m\n",
                    idx + 1,
                    MAX_SCOUT_PROBES,
                    p_cmd
                ));
            }
            block.push_str(&format_scout_finding_ansi(&outcome, parser.term_cols));

            session.cancel_inflight();
            session.input.clear();
            session.cursor = 0;
            session.cursor_at_end = true;
            session.shadow_dirty = false;
            session.edited_since_dirty = false;
            session.status_toast = None;
            session.apply_buf_with_msg(master_fd, &block, "")?;
            if let Some(pred) = outcome.suggestion {
                session.ghost = Some(pred);
                session.suppress_auto_synth = false;
                session.allow_empty_input_ghost = true;
            }
        }
        Err(err) => {
            let msg = err.to_string();
            if msg == "cancelled" {
                session.status_toast = Some(("Cancelled Scout".to_string(), ToastKind::Dim));
            } else {
                session.status_toast = Some((msg, ToastKind::Err));
            }
        }
    }
    Ok(())
}

fn format_destructive_confirm_overlay(reason: &str, avail_cols: usize) -> String {
    let full = format!(
        "  ! DESTRUCTIVE — press 'y' to run, other key cancels ({reason})"
    );
    if full.chars().count() <= avail_cols {
        full
    } else if avail_cols >= 22 {
        truncate_chars_ellipsis(&format!("  ! [DESTRUCTIVE] y/N ({reason})"), avail_cols)
    } else {
        truncate_chars_ellipsis("  ! y/N [DESTRUCTIVE]", avail_cols)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_extracts_split_osc7771_and_passes_vte_through() {
        let mut p = PtyOutputParser::new("deadbeef12345678", 80);
        let input = concat!(
            "\x1b]777;notify;Command completed\x07",
            "\x1b]7771;deadbeef12345678;PRECMD;2;/tmp/a;b\x07",
            "\x1b[32mP>\x1b[0m ls",
            "\x1b]7771;deadbeef12345678;RLSYNC\x07",
            "\x1b]7771;deadbeef12345678;PREEXEC\x07",
        )
        .as_bytes();

        let mut all_out = Vec::new();
        let mut all_evs = Vec::new();
        // Feed 1 byte at a time to stress chunk boundaries!
        for &b in input {
            let (out, evs) = p.feed(&[b]);
            all_out.extend_from_slice(&out);
            all_evs.extend(evs);
        }

        let out_str = String::from_utf8(all_out).unwrap();
        assert!(out_str.contains("\x1b]777;notify;Command completed\x07"));
        assert!(!out_str.contains("7771;deadbeef12345678"));
        assert!(out_str.contains("\x1b[32mP>\x1b[0m ls"));
        assert_eq!(p.est_col, 5); // "P> ls" = 5 visible cols

        assert_eq!(
            all_evs,
            vec![
                OscEvent::PreCmd {
                    exit_code: 2,
                    pwd: "/tmp/a;b".to_string(),
                },
                OscEvent::ReadlineSync,
                OscEvent::PreExec,
            ]
        );
    }

    #[test]
    fn parser_tracks_cursor_moves_and_alt_screen() {
        let mut p = PtyOutputParser::new("0123456789abcdef", 80);
        let (out1, _) = p.feed(b"\x1b[1;34m~/dev\x1b[0m $ hello\x08\x08");
        assert!(!out1.is_empty());
        assert_eq!(p.est_col, 11); // "~/dev $ hel"
        assert!(!p.in_alt_screen);

        let _ = p.feed(b"\x1b[?1049h\x1b[2Jinside vim");
        assert!(p.in_alt_screen);
        assert_eq!(p.est_col, 11); // alt screen edits do not shift main est_col

        let _ = p.feed(b"\x1b[?1049l");
        assert!(!p.in_alt_screen);
        assert_eq!(p.est_col, 0);

        let _ = p.feed(b"$ ");
        assert_eq!(p.est_col, 2);
        let _ = p.feed(b"\x1b[5C");
        assert_eq!(p.est_col, 7);
        let _ = p.feed(b"\x1b[3D");
        assert_eq!(p.est_col, 4);
    }

    #[test]
    fn renders_bash_init_script_with_forwarded_flags() {
        let overrides = CliOverrides {
            provider: Some("local".into()),
            model: None,
            api_url: Some("http://127.0.0.1:8015".into()),
            api_key: None,
        };
        let script = render_bash_init_script(
            "/home/user/.local/bin/ember-ghost-sh",
            &overrides,
            true,
            &["agent-kb".into(), "git worktree".into()],
            Some(4),
            Some(2),
            true,
        );
        assert!(script.contains("EMBER_WRAP_ACTIVE"));
        assert!(script.contains("EMBER_SEED_LINE=\"$__seed\""));
        assert!(script.contains("'/home/user/.local/bin/ember-ghost-sh' --wrap --watch --local --api-url 'http://127.0.0.1:8015' --auto-fix --learn 'agent-kb' --learn 'git worktree' --scout-depth 4 --scout-up 2 --no-scout-home"));
        assert!(script.contains(r#""\ee": __ember_activate_wrap"#));
    }

    #[test]
    fn decodes_alt_h_and_alt_e_tokens() {
        let mut p1 = 0;
        assert!(matches!(next_stdin_token(b"\x1bh", &mut p1), StdinTok::AltH));
        assert_eq!(p1, 2);

        let mut p2 = 0;
        assert!(matches!(next_stdin_token(b"\x1bE", &mut p2), StdinTok::AltE));
        assert_eq!(p2, 2);

        let mut p3 = 0;
        assert!(matches!(next_stdin_token(b"\x1bs", &mut p3), StdinTok::AltS));
        assert_eq!(p3, 2);
    }

    #[test]
    fn overlay_sequences_restore_decawm() {
        let seq = wrap_overlay_seq("\x1b[32m  \u{21e5} ls -la");
        assert!(seq.starts_with("\x1b7\x1b[?7l"));
        assert!(seq.ends_with("\x1b[0m\x1b[?7h\x1b8"));
    }

    #[test]
    fn wrap_banner_prints_one_shortcut_per_line_within_portrait_width() {
        fn strip_ansi(s: &str) -> String {
            let mut out = String::new();
            let mut chars = s.chars();
            while let Some(c) = chars.next() {
                if c == '\x1b' && chars.next() == Some('[') {
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                } else {
                    out.push(c);
                }
            }
            out
        }

        let banner = render_wrap_banner(true, ProviderKind::MetaMuse, "muse-ember-1.0", 5);
        let plain = strip_ansi(&banner);
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines.len(), 10, "expected header + 9 shortcut lines:\n{plain}");
        for line in &lines {
            assert!(
                string_display_width(line) <= 38,
                "banner line exceeds 38 cols (portrait phone width): {line:?}"
            );
        }
        assert!(lines[0].contains("ember-ghost [META muse-ember-1.0]"));
        assert!(lines[1].contains("Alt+E"));
        assert!(lines[2].contains("Tab"));
        assert!(lines[3].contains("Right"));
        assert!(lines[4].contains("Alt+H"));
        assert!(lines[5].contains("Alt+S") && lines[5].contains("(d5)"));
        assert!(lines[6].contains("??"));
        assert!(lines[7].contains("^T"));
        assert!(lines[8].contains("^F"));
        assert!(lines[9].contains(":scout"));

        let off_banner = strip_ansi(&render_wrap_banner(true, ProviderKind::Local, "lfm3-vl-2b", 0));
        assert!(off_banner.contains("(off)"));

        let standby = strip_ansi(&render_wrap_banner(false, ProviderKind::MetaMuse, "muse-ember-1.0", 5));
        assert_eq!(standby.lines().count(), 2);
        assert!(standby.contains("Alt+E"));
    }

    #[test]
    fn destructive_confirm_overlay_keeps_yn_visible_when_narrow() {
        let wide = format_destructive_confirm_overlay("recursive/force delete", 90);
        assert!(wide.contains("press 'y' to run"));
        assert!(wide.contains("recursive/force delete"));

        let medium = format_destructive_confirm_overlay("recursive/force delete", 43);
        assert!(medium.chars().count() <= 43);
        assert!(
            medium.contains("y/N"),
            "43-col overlay truncated y/N off the right edge: {medium:?}"
        );

        let narrow = format_destructive_confirm_overlay("recursive/force delete", 12);
        assert!(narrow.chars().count() <= 12);
        assert!(narrow.contains("y/N"), "12-col overlay lost y/N: {narrow:?}");
    }

    #[test]
    fn wrapper_rc_supports_container_bashrc_isolation() {
        let rc = render_wrapper_rc("nonce123", "/tmp/line", "/tmp/state", "/tmp/msg");
        assert!(rc.contains("EMBER_SKIP_USER_BASHRC"));
        assert!(rc.contains("/etc/ember.bashrc"));
    }
}
