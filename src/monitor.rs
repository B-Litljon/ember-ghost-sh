use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Gauge, Paragraph, Row, Table},
    Frame,
};

use crate::budget::{
    ledger_paths_for_mode, read_budget_readonly, read_trace_entries, PersistedBudget, TraceEntry,
    HACKATHON_BUDGET_USD,
};

pub struct MonitorSnapshot {
    pub hackathon_mode: bool,
    pub model_label: String,
    pub budget_path: PathBuf,
    pub trace_path: PathBuf,
    pub hard_cap_usd: f64,
    pub budget: std::result::Result<PersistedBudget, String>,
    pub entries: Vec<TraceEntry>,
    pub skipped_lines: usize,
    pub scroll: usize,
}

impl MonitorSnapshot {
    pub fn load(
        hackathon_mode: bool,
        model_label: String,
        budget_path: PathBuf,
        trace_path: PathBuf,
        hard_cap_usd: f64,
        scroll: usize,
    ) -> Self {
        let budget = read_budget_readonly(&budget_path, hard_cap_usd).map_err(|e| e.to_string());
        let (mut entries, skipped_lines) = read_trace_entries(&trace_path).unwrap_or_default();
        entries.reverse();
        let max_scroll = entries.len().saturating_sub(1);
        Self {
            hackathon_mode,
            model_label,
            budget_path,
            trace_path,
            hard_cap_usd,
            budget,
            entries,
            skipped_lines,
            scroll: scroll.min(max_scroll),
        }
    }

    fn reload(&mut self) {
        let fresh = Self::load(
            self.hackathon_mode,
            self.model_label.clone(),
            self.budget_path.clone(),
            self.trace_path.clone(),
            self.hard_cap_usd,
            self.scroll,
        );
        *self = fresh;
    }
}

pub async fn run_monitor(hackathon_mode: bool, model_label: String) -> Result<()> {
    let (budget_path, trace_path, hard_cap_usd) = ledger_paths_for_mode(hackathon_mode)?;
    let mut snap = MonitorSnapshot::load(
        hackathon_mode,
        model_label,
        budget_path,
        trace_path,
        hard_cap_usd,
        0,
    );

    let mut terminal = ratatui::try_init()?;
    let run_res = monitor_loop(&mut terminal, &mut snap).await;
    let _ = ratatui::try_restore();
    run_res
}

async fn monitor_loop(
    terminal: &mut ratatui::DefaultTerminal,
    snap: &mut MonitorSnapshot,
) -> Result<()> {
    let mut reader = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal.draw(|frame| render_monitor(frame, snap))?;

        tokio::select! {
            _ = ticker.tick() => {
                snap.reload();
            }
            Some(Ok(ev)) = reader.next() => {
                if let Event::Key(key) = ev {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Char('c') | KeyCode::Char('d') if ctrl => break,
                        KeyCode::Char('r') => snap.reload(),
                        KeyCode::Down | KeyCode::Char('j') => {
                            let max_scroll = snap.entries.len().saturating_sub(1);
                            snap.scroll = (snap.scroll + 1).min(max_scroll);
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            snap.scroll = snap.scroll.saturating_sub(1);
                        }
                        KeyCode::Home | KeyCode::Char('g') => {
                            snap.scroll = 0;
                        }
                        KeyCode::End | KeyCode::Char('G') => {
                            snap.scroll = snap.entries.len().saturating_sub(1);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn render_monitor(frame: &mut Frame, snap: &MonitorSnapshot) {
    let area = frame.area();
    let stats_height = if area.width >= 76 { 6 } else { 12 };

    let [header_area, gauge_area, stats_area, table_area] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(3),
        Constraint::Length(stats_height),
        Constraint::Min(5),
    ])
    .areas(area);

    render_header(frame, header_area, snap);
    render_budget_gauge(frame, gauge_area, snap);
    render_stats_row(frame, stats_area, snap);
    render_calls_table(frame, table_area, snap);
}

fn render_header(frame: &mut Frame, area: Rect, snap: &MonitorSnapshot) {
    let (badge, badge_style) = if snap.hackathon_mode {
        (
            " [META] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            " [DEV LEDGER] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    };

    let title_text = if area.width >= 88 {
        "ember-ghost-sh — Token & Budget Monitor "
    } else {
        "Token & Budget Monitor "
    };

    let line1 = Line::from(vec![
        Span::styled(
            title_text,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(badge, badge_style),
        Span::styled(
            format!(" ({})", snap.model_label),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            "  r:refresh  ↑↓:scroll  q:quit",
            Style::default().fg(Color::DarkGray),
        ),
    ]);

    let mut path_str = format!("  Ledger: {}", shorten_home(&snap.budget_path));
    if snap.skipped_lines > 0 {
        path_str.push_str(&format!("  (skipped {} malformed trace lines)", snap.skipped_lines));
    }
    let line2 = Line::styled(path_str, Style::default().fg(Color::DarkGray));

    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}

fn render_budget_gauge(frame: &mut Frame, area: Rect, snap: &MonitorSnapshot) {
    let block = Block::bordered().title(" Budget Cap ");
    match &snap.budget {
        Err(err) => {
            let alert = Paragraph::new(Line::styled(
                format!("FAIL-CLOSED: {err}"),
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ))
            .block(block);
            frame.render_widget(alert, area);
        }
        Ok(b) if !snap.hackathon_mode => {
            let gauge = Gauge::default()
                .block(block)
                .gauge_style(Style::default().fg(Color::Yellow))
                .ratio(0.0)
                .label(format!(
                    "$0.00 dev-ledger (${:.0} hackathon limit untouched)",
                    HACKATHON_BUDGET_USD
                ));
            frame.render_widget(gauge, area);
        }
        Ok(b) => {
            let spend = b.effective_spend_usd();
            let cap = b.hard_cap_usd.max(0.01);
            let ratio = (spend / cap).clamp(0.0, 1.0);
            let left = (cap - spend).max(0.0);
            let pct = ratio * 100.0;
            let color = if b.would_exceed(cap) || ratio >= 0.85 {
                Color::Red
            } else if ratio >= 0.60 {
                Color::Yellow
            } else {
                Color::Green
            };
            let label = format!(
                "${:.6} / ${:.2} cap (${:.0} max) — {:.2}% | ${:.4} left",
                spend, cap, HACKATHON_BUDGET_USD, pct, left
            );
            let gauge = Gauge::default()
                .block(block)
                .gauge_style(Style::default().fg(color))
                .ratio(ratio)
                .label(label);
            frame.render_widget(gauge, area);
        }
    }
}

fn render_stats_row(frame: &mut Frame, area: Rect, snap: &MonitorSnapshot) {
    let [left_area, right_area] = if area.width >= 76 {
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area)
    } else {
        Layout::vertical([Constraint::Length(6), Constraint::Length(6)]).areas(area)
    };

    let left_block = Block::bordered().title(" Token Usage ");
    let left_inner_w = left_area.width.saturating_sub(2) as usize;
    let left_lines = match &snap.budget {
        Ok(b) => {
            let uncached = b.total_prompt_tokens.saturating_sub(b.total_cached_tokens);
            let json_tokens = b
                .total_completion_tokens
                .saturating_sub(b.total_reasoning_tokens);
            let hit = b.cache_hit_pct();
            let saved = b.cache_savings_usd();

            if left_inner_w >= 46 {
                vec![
                    Line::from(format!(
                        "Prompt: {} ({} uncached + {} cached)",
                        format_u64_commas(b.total_prompt_tokens),
                        format_u64_commas(uncached),
                        format_u64_commas(b.total_cached_tokens),
                    )),
                    Line::styled(
                        format!("Cache:  {hit:.2}% hit (~${saved:.6} saved)"),
                        Style::default().fg(Color::Green),
                    ),
                    Line::from(format!(
                        "Output: {} ({} reasoning + {} JSON)",
                        format_u64_commas(b.total_completion_tokens),
                        format_u64_commas(b.total_reasoning_tokens),
                        format_u64_commas(json_tokens),
                    )),
                    Line::styled(
                        format!(
                            "Total:  {} tokens │ Calls: {} (Abort: {})",
                            format_u64_commas(b.total_tokens()),
                            b.total_calls,
                            b.total_aborted_inflight,
                        ),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                ]
            } else {
                vec![
                    Line::from(format!(
                        "Prompt: {} ({} + {} cache)",
                        format_u64_commas(b.total_prompt_tokens),
                        format_u64_commas(uncached),
                        format_u64_commas(b.total_cached_tokens),
                    )),
                    Line::styled(
                        format!("Cache: {hit:.2}% (~${saved:.6} saved)"),
                        Style::default().fg(Color::Green),
                    ),
                    Line::from(format!(
                        "Output: {} ({} reas + {} JSON)",
                        format_u64_commas(b.total_completion_tokens),
                        format_u64_commas(b.total_reasoning_tokens),
                        format_u64_commas(json_tokens),
                    )),
                    Line::styled(
                        format!(
                            "Total: {} tok │ Calls: {} (Ab:{})",
                            format_u64_commas(b.total_tokens()),
                            b.total_calls,
                            b.total_aborted_inflight,
                        ),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                ]
            }
        }
        Err(_) => vec![Line::styled(
            "Ledger unreadable — check error above",
            Style::default().fg(Color::LightRed),
        )],
    };
    frame.render_widget(Paragraph::new(left_lines).block(left_block), left_area);

    let right_block = Block::bordered().title(" Latency & Burn Rate ");
    let right_inner_w = right_area.width.saturating_sub(2) as usize;
    let right_lines = build_burn_lines(snap, right_inner_w);
    frame.render_widget(Paragraph::new(right_lines).block(right_block), right_area);
}

fn build_burn_lines(snap: &MonitorSnapshot, inner_w: usize) -> Vec<Line<'static>> {
    let last_entry = snap.entries.first();
    let (last_ms, avg_ms, max_ms) = if snap.entries.is_empty() {
        (0, 0, 0)
    } else {
        let mut sum: u64 = 0;
        let mut max: u64 = 0;
        for e in &snap.entries {
            sum = sum.saturating_add(e.latency_ms);
            max = max.max(e.latency_ms);
        }
        (
            last_entry.map_or(0, |e| e.latency_ms),
            sum / snap.entries.len() as u64,
            max,
        )
    };

    let lat_line = if inner_w >= 42 {
        Line::styled(
            format!("Last: {last_ms}ms │ Avg: {avg_ms}ms │ Max: {max_ms}ms"),
            Style::default().fg(Color::Yellow),
        )
    } else {
        Line::styled(
            format!("Lat: {last_ms}ms│Avg: {avg_ms}ms│Max: {max_ms}ms"),
            Style::default().fg(Color::Yellow),
        )
    };

    let burn_line = match &snap.budget {
        Ok(b) if snap.hackathon_mode && b.total_calls > 0 && b.effective_spend_usd() > 0.0 => {
            let avg_cost = b.effective_spend_usd() / b.total_calls as f64;
            let left_usd = (b.hard_cap_usd - b.effective_spend_usd()).max(0.0);
            let est_calls = (left_usd / avg_cost).floor() as u64;
            if inner_w >= 42 {
                Line::from(format!(
                    "Avg/call: ${avg_cost:.6} │ Est left: ~{} calls",
                    format_u64_commas(est_calls)
                ))
            } else {
                Line::from(format!(
                    "Avg: ${avg_cost:.6} │ ~{} left",
                    format_u64_commas(est_calls)
                ))
            }
        }
        Ok(_) if !snap.hackathon_mode => {
            Line::from("Avg/call: $0.000000 │ Dev mode (uncapped)")
        }
        _ => Line::from("Avg/call: n/a │ Est left: n/a"),
    };

    let last_tok_line = match last_entry {
        Some(e) if inner_w >= 44 => Line::from(format!(
            "Last call: +{}in ({}c) / +{}out ({}r)",
            format_u64_commas(e.prompt_tokens),
            format_u64_commas(e.cached_tokens),
            format_u64_commas(e.completion_tokens),
            format_u64_commas(e.reasoning_tokens),
        )),
        Some(e) => Line::from(format!(
            "Last: +{}i({}c) +{}o({}r)",
            format_u64_commas(e.prompt_tokens),
            format_u64_commas(e.cached_tokens),
            format_u64_commas(e.completion_tokens),
            format_u64_commas(e.reasoning_tokens),
        )),
        None => Line::styled("Last call: none", Style::default().fg(Color::DarkGray)),
    };

    let rates_line = if inner_w >= 48 {
        Line::styled(
            "Rates: $0.10/$0.004/$0.50 per 1M (<=200K, 3x >200K)",
            Style::default().fg(Color::DarkGray),
        )
    } else {
        Line::styled(
            "Rates: $0.10/$0.004/$0.50 /1M (<=200K)",
            Style::default().fg(Color::DarkGray),
        )
    };

    vec![lat_line, burn_line, last_tok_line, rates_line]
}

fn render_calls_table(frame: &mut Frame, area: Rect, snap: &MonitorSnapshot) {
    let title = if snap.entries.is_empty() {
        " Recent Calls (newest first) ".to_string()
    } else {
        format!(
            " Recent Calls (newest first — {}/{}) ",
            snap.scroll + 1,
            snap.entries.len()
        )
    };
    let block = Block::bordered().title(title);

    if snap.entries.is_empty() {
        let empty = Paragraph::new(Line::styled(
            "No API calls recorded yet.",
            Style::default().fg(Color::DarkGray),
        ))
        .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let header = Row::new(["#", "Time", "In(Cache)", "Out(R)", "Lat", "Cost", "Command"])
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );

    let total = snap.entries.len();
    let visible_rows = area.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = snap
        .entries
        .iter()
        .enumerate()
        .skip(snap.scroll)
        .take(visible_rows.max(1))
        .map(|(idx, e)| {
            let call_num = total - idx;
            let in_cell = format!(
                "{}({})",
                format_u64_commas(e.prompt_tokens),
                format_u64_commas(e.cached_tokens)
            );
            let out_cell = format!(
                "{}({})",
                format_u64_commas(e.completion_tokens),
                format_u64_commas(e.reasoning_tokens)
            );
            let cost_cell = if snap.hackathon_mode {
                format!("${:.6}", e.cost_usd)
            } else {
                "$0.000000".to_string()
            };
            Row::new([
                Cell::from(format!("{call_num}")),
                Cell::from(format_epoch_hms(e.timestamp_epoch)),
                Cell::from(in_cell),
                Cell::from(out_cell),
                Cell::from(format!("{}ms", e.latency_ms)),
                Cell::from(cost_cell),
                Cell::from(e.synthesized_cmd.clone()),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(9),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Min(16),
        ],
    )
    .header(header)
    .column_spacing(1)
    .block(block);

    frame.render_widget(table, area);
}

pub fn format_u64_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_epoch_hms(epoch: u64) -> String {
    let secs_of_day = epoch % 86_400;
    let h = secs_of_day / 3_600;
    let m = (secs_of_day % 3_600) / 60;
    let s = secs_of_day % 60;
    format!("{h:02}:{m:02}:{s:02}Z")
}

fn shorten_home(path: &Path) -> String {
    if let Ok(home) = env::var("HOME") {
        if let Ok(rel) = path.strip_prefix(Path::new(&home)) {
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn formats_commas_and_utc_hms() {
        assert_eq!(format_u64_commas(0), "0");
        assert_eq!(format_u64_commas(824), "824");
        assert_eq!(format_u64_commas(5519), "5,519");
        assert_eq!(format_u64_commas(1_234_567), "1,234,567");
        assert_eq!(format_epoch_hms(3661), "01:01:01Z");
    }

    #[test]
    fn monitor_dashboard_renders_metrics_and_recent_calls_at_80x24() {
        let budget = PersistedBudget {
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
        };
        let entries = vec![
            TraceEntry {
                timestamp_epoch: 1_795_572_909,
                model: "muse-ember-1.0".into(),
                intent_preview: "print ip".into(),
                synthesized_cmd: "ip -4 -br addr show".into(),
                prompt_tokens: 1058,
                cached_tokens: 756,
                completion_tokens: 272,
                reasoning_tokens: 217,
                latency_ms: 845,
                cost_usd: 0.000169224,
                cumulative_spend_usd: 0.00080646,
            },
            TraceEntry {
                timestamp_epoch: 1_795_572_826,
                model: "muse-ember-1.0".into(),
                intent_preview: "list ports".into(),
                synthesized_cmd: "ss -tulnp".into(),
                prompt_tokens: 894,
                cached_tokens: 0,
                completion_tokens: 65,
                reasoning_tokens: 27,
                latency_ms: 1692,
                cost_usd: 0.0001219,
                cumulative_spend_usd: 0.0001219,
            },
        ];
        let snap = MonitorSnapshot {
            hackathon_mode: true,
            model_label: "muse-ember-1.0".into(),
            budget_path: PathBuf::from("/tmp/budget.json"),
            trace_path: PathBuf::from("/tmp/trace.jsonl"),
            hard_cap_usd: 9.50,
            budget: Ok(budget),
            entries,
            skipped_lines: 0,
            scroll: 0,
        };

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render_monitor(f, &snap)).unwrap();

        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..24 {
            for x in 0..80 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }

        for needle in [
            "Token & Budget Monitor",
            "$0.000806",
            "5,519",
            "1,640",
            "824",
            "600",
            "6,343",
            "ss -tulnp",
            "845ms",
        ] {
            assert!(
                screen.contains(needle),
                "Missing '{needle}' in 80x24 monitor output:\n{screen}"
            );
        }
    }
}
