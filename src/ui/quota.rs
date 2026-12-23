use crate::app::App;
use crate::locale::t;
use crate::model::RateLimitInfo;
use crate::theme::Theme;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{btop_block_active, fmt_tokens, grad_at, make_gradient, remaining_bar, styled_label};

/// Data considered "stale" when its updated_at is older than this many seconds.
const STALE_SECS: u64 = 600;

/// Base sources always rendered so columns stay stable across runs.
const BASE_SOURCES: &[&str] = &["claude", "codex"];

/// Minimum column width needed to render a source in full side-by-side mode.
const MIN_COLUMN_WIDTH: u16 = 14;

pub(crate) fn draw_quota_panel(f: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    draw_quota_panel_active(f, app, area, theme, false);
}

pub(crate) fn draw_quota_panel_active(
    f: &mut Frame,
    app: &App,
    area: Rect,
    theme: &Theme,
    active: bool,
) {
    let cpu_grad = make_gradient(theme.cpu_grad.start, theme.cpu_grad.mid, theme.cpu_grad.end);

    let block = btop_block_active("quota", "²", theme.cpu_box, theme, active);
    f.render_widget(block, area);

    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };

    // Bottom summary: total tokens + rate
    let total_tokens: u64 = app.sessions.iter().map(|s| s.total_tokens()).sum();
    let rates = &app.token_rates;
    let ticks_per_min = 30usize;
    let tokens_per_min: f64 = rates.iter().rev().take(ticks_per_min).sum();

    // Build ordered list of sources: always keep CLAUDE + CODEX stable,
    // and dynamically append AGY / AGY-3P when detected.
    let mut sources: Vec<&str> = BASE_SOURCES.to_vec();
    let has_agy = app
        .rate_limits
        .iter()
        .any(|r| r.source.eq_ignore_ascii_case("agy"))
        || app.sessions.iter().any(|s| s.agent_cli == "agy");
    if has_agy {
        sources.push("agy");
    }
    if app
        .rate_limits
        .iter()
        .any(|r| r.source.eq_ignore_ascii_case("agy-3p"))
    {
        sources.push("agy-3p");
    }

    let content_h = inner.height.saturating_sub(1); // reserve last row for totals
    let num_sources = sources.len() as u16;
    let fits_columns = num_sources <= 2 || inner.width >= num_sources * MIN_COLUMN_WIDTH;

    if fits_columns {
        let col_w = inner.width / num_sources;
        for (i, source) in sources.iter().enumerate() {
            let col_x = inner.x + (i as u16) * col_w;
            let this_w = if i as u16 == num_sources - 1 {
                inner.width - (i as u16) * col_w
            } else {
                col_w
            };
            let col_area = Rect {
                x: col_x,
                y: inner.y,
                width: this_w,
                height: content_h,
            };

            let rl = app
                .rate_limits
                .iter()
                .find(|r| r.source.eq_ignore_ascii_case(source));
            draw_source_column(f, col_area, source, rl, &cpu_grad, theme, false);
        }
    } else if content_h >= 6 && inner.width >= 2 * MIN_COLUMN_WIDTH {
        // 2x2 compact grid when there is vertical room for 2 rows of 3 lines each.
        let top_h = content_h / 2;
        let bot_h = content_h - top_h;
        let left_w = inner.width / 2;
        let right_w = inner.width - left_w;
        for (i, source) in sources.iter().take(4).enumerate() {
            let row = (i / 2) as u16;
            let col = (i % 2) as u16;
            let cell = Rect {
                x: inner.x + col * left_w,
                y: inner.y + row * top_h,
                width: if col == 0 { left_w } else { right_w },
                height: if row == 0 { top_h } else { bot_h },
            };
            let rl = app
                .rate_limits
                .iter()
                .find(|r| r.source.eq_ignore_ascii_case(source));
            draw_source_column(f, cell, source, rl, &cpu_grad, theme, true);
        }
    } else {
        // Compact single-row-per-source layout for narrow/short desktop boxes.
        let compact_area = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: content_h,
        };
        draw_compact_rows(f, compact_area, app, &sources, &cpu_grad, theme);
    }

    // Total tokens summary on last row (full width)
    let bottom_area = Rect {
        x: inner.x,
        y: inner.y + content_h,
        width: inner.width,
        height: 1,
    };
    let total_label = t("quota.total");
    f.render_widget(
        Paragraph::new(vec![Line::from(vec![
            Span::styled(
                format!(" {} {}", total_label, fmt_tokens(total_tokens)),
                Style::default().fg(theme.main_fg),
            ),
            Span::styled(
                format!(" {}/min", fmt_tokens(tokens_per_min as u64)),
                Style::default().fg(theme.graph_text),
            ),
        ])]),
        bottom_area,
    );
}

fn draw_compact_rows(
    f: &mut Frame,
    area: Rect,
    app: &App,
    sources: &[&str],
    cpu_grad: &[ratatui::style::Color; 101],
    theme: &Theme,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let show_bars = area.width >= 34;
    let bar_w = if area.width >= 42 { 4 } else { 2 };

    let mut lines: Vec<Line> = Vec::new();
    for source in sources.iter().take(area.height as usize) {
        let rl = app
            .rate_limits
            .iter()
            .find(|r| r.source.eq_ignore_ascii_case(source));
        let label = format!(" {:<6}", source.to_uppercase());
        let Some(rl) = rl else {
            lines.push(Line::from(vec![
                Span::styled(
                    label,
                    Style::default()
                        .fg(theme.title)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" —", Style::default().fg(theme.inactive_fg)),
            ]));
            continue;
        };

        let is_stale = rl
            .updated_at
            .is_some_and(|ts| now.saturating_sub(ts) > STALE_SECS);
        let source_color = if is_stale {
            theme.inactive_fg
        } else {
            theme.title
        };

        let mut spans = vec![Span::styled(
            label,
            Style::default()
                .fg(source_color)
                .add_modifier(Modifier::BOLD),
        )];

        if let Some(used_pct) = rl.five_hour_pct {
            let remaining = (100.0 - used_pct).clamp(0.0, 100.0);
            let c = grad_at(cpu_grad, used_pct);
            let wlbl = format_window_label(rl.five_hour_window_minutes, t("quota.5h"));
            spans.push(Span::styled(
                format!(" {}", wlbl),
                Style::default().fg(theme.graph_text),
            ));
            if show_bars {
                spans.push(Span::raw(" "));
                spans.extend(remaining_bar(remaining, bar_w, cpu_grad, theme.meter_bg));
            }
            spans.push(Span::styled(
                format!(" {:>3.0}%", remaining),
                Style::default().fg(c),
            ));
        }
        if let Some(used_pct) = rl.seven_day_pct {
            let remaining = (100.0 - used_pct).clamp(0.0, 100.0);
            let c = grad_at(cpu_grad, used_pct);
            let wlbl = format_window_label(rl.seven_day_window_minutes, t("quota.7d"));
            spans.push(Span::styled(
                format!(" {}", wlbl),
                Style::default().fg(theme.graph_text),
            ));
            if show_bars {
                spans.push(Span::raw(" "));
                spans.extend(remaining_bar(remaining, bar_w, cpu_grad, theme.meter_bg));
            }
            spans.push(Span::styled(
                format!(" {:>3.0}%", remaining),
                Style::default().fg(c),
            ));
        }

        lines.push(Line::from(spans));
    }

    f.render_widget(Paragraph::new(lines), area);
}

fn draw_source_column(
    f: &mut Frame,
    area: Rect,
    source: &str,
    rl: Option<&RateLimitInfo>,
    cpu_grad: &[ratatui::style::Color; 101],
    theme: &Theme,
    compact: bool,
) {
    let col_w_usize = area.width as usize;
    let bar_w = col_w_usize.saturating_sub(10).clamp(2, 8);

    let Some(rl) = rl else {
        let hint = if source.eq_ignore_ascii_case("claude") {
            t("quota.abtop_setup")
        } else if source.eq_ignore_ascii_case("agy") || source.eq_ignore_ascii_case("agy-3p") {
            t("quota.run_agy")
        } else {
            t("quota.run_codex")
        };
        let no_data = t("quota.no_data");
        let lines = vec![
            Line::from(Span::styled(
                format!(" {}", source.to_uppercase()),
                Style::default()
                    .fg(theme.title)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("  — {}", no_data),
                Style::default().fg(theme.inactive_fg),
            )),
            Line::from(Span::styled(
                format!(" {}", hint),
                Style::default().fg(theme.graph_text),
            )),
        ];
        f.render_widget(Paragraph::new(lines), area);
        return;
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let is_stale = rl
        .updated_at
        .is_some_and(|ts| now.saturating_sub(ts) > STALE_SECS);

    // Stale data → dim the source name. Drops the unlabeled "Xs ago" row
    // we used to render here; keeping a distinct freshness color but no
    // explicit number is enough to signal "values may be out of date"
    // without competing with the reset countdown for the user's attention.
    let source_color = if is_stale {
        theme.inactive_fg
    } else {
        theme.title
    };

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!(" {}", rl.source.to_uppercase()),
        Style::default()
            .fg(source_color)
            .add_modifier(Modifier::BOLD),
    )));

    // Reset countdown is only meaningful when the data is fresh enough
    // that the reported `resets_at` is still in the future. Stale sources
    // get the bar (the % is approximately correct) but no countdown row.
    let show_reset = !is_stale;

    if let Some(used_pct) = rl.five_hour_pct {
        let remaining = (100.0 - used_pct).clamp(0.0, 100.0);
        let reset = if show_reset {
            rl.five_hour_resets_at
                .map(format_reset_time)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let c = grad_at(cpu_grad, used_pct);
        let label_5h = format_window_label(rl.five_hour_window_minutes, t("quota.5h"));
        let mut s = vec![styled_label(
            format!(" {}", label_5h).as_str(),
            theme.graph_text,
        )];
        s.extend(remaining_bar(remaining, bar_w, cpu_grad, theme.meter_bg));
        s.push(Span::styled(
            format!(" {:>3.0}%", remaining),
            Style::default().fg(c),
        ));
        lines.push(Line::from(s));
        if !compact {
            // Always reserve the row so both columns line up vertically;
            // when there's nothing meaningful to show (stale source or the
            // cached reset moment is past), render it blank.
            lines.push(Line::from(Span::styled(
                if reset.is_empty() {
                    String::new()
                } else {
                    format!("  {}", reset)
                },
                Style::default().fg(theme.graph_text),
            )));
        }
    }
    if let Some(used_pct) = rl.seven_day_pct {
        let remaining = (100.0 - used_pct).clamp(0.0, 100.0);
        let reset = if show_reset {
            rl.seven_day_resets_at
                .map(format_reset_time)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let c = grad_at(cpu_grad, used_pct);
        let label_7d = format_window_label(rl.seven_day_window_minutes, t("quota.7d"));
        let mut s = vec![styled_label(
            format!(" {}", label_7d).as_str(),
            theme.graph_text,
        )];
        s.extend(remaining_bar(remaining, bar_w, cpu_grad, theme.meter_bg));
        s.push(Span::styled(
            format!(" {:>3.0}%", remaining),
            Style::default().fg(c),
        ));
        lines.push(Line::from(s));
        if !compact {
            // Always reserve the row so both columns line up vertically;
            // when there's nothing meaningful to show (stale source or the
            // cached reset moment is past), render it blank.
            lines.push(Line::from(Span::styled(
                if reset.is_empty() {
                    String::new()
                } else {
                    format!("  {}", reset)
                },
                Style::default().fg(theme.graph_text),
            )));
        }
    }

    f.render_widget(Paragraph::new(lines), area);
}

fn format_window_label(window_minutes: Option<u64>, fallback: String) -> String {
    let Some(minutes) = window_minutes else {
        return fallback;
    };

    if minutes == 0 {
        fallback
    } else if minutes % (24 * 60) == 0 {
        format!("{}{}", minutes / (24 * 60), t("time.d"))
    } else if minutes % 60 == 0 {
        format!("{}{}", minutes / 60, t("time.h"))
    } else {
        format!("{}{}", minutes, t("time.m"))
    }
}

/// Format a reset timestamp as a human countdown labeled "in X" so the
/// row reads as a time-until-reset. Returns an empty string when the
/// reset is already in the past — the actual next reset depends on the
/// window length which the caller doesn't track, and showing a "now"
/// sentinel was misleading on stale sources where the window had
/// already rolled over multiple times. Callers skip the row when this
/// returns empty.
pub(crate) fn format_reset_time(reset_ts: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if reset_ts <= now {
        return String::new();
    }
    let diff = reset_ts - now;
    let prefix = t("quota.in");
    if diff < 60 {
        format!("{} {}{}", prefix, diff, t("time.s"))
    } else if diff < 3600 {
        format!("{} {}{}", prefix, diff / 60, t("time.m"))
    } else if diff < 86400 {
        let h = diff / 3600;
        let m = (diff % 3600) / 60;
        format!("{} {}{} {}{}", prefix, h, t("time.h"), m, t("time.m"))
    } else {
        let d = diff / 86400;
        let h = (diff % 86400) / 3600;
        format!("{} {}{} {}{}", prefix, d, t("time.d"), h, t("time.h"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PanelVisibility;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn app_with_agy_limits() -> App {
        let mut app = App::new_with_config(Theme::default(), &[], PanelVisibility::default());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        app.rate_limits = vec![
            RateLimitInfo {
                source: "agy".to_string(),
                five_hour_pct: Some(19.0),
                five_hour_resets_at: Some(now + 7200),
                five_hour_window_minutes: Some(300),
                seven_day_pct: Some(72.0),
                seven_day_resets_at: Some(now + 172_800),
                seven_day_window_minutes: Some(10_080),
                updated_at: Some(now),
            },
            RateLimitInfo {
                source: "agy-3p".to_string(),
                five_hour_pct: Some(0.0),
                five_hour_resets_at: None,
                five_hour_window_minutes: Some(300),
                seven_day_pct: Some(81.0),
                seven_day_resets_at: Some(now + 172_800),
                seven_day_window_minutes: Some(10_080),
                updated_at: Some(now),
            },
        ];
        app
    }

    #[test]
    fn quota_panel_renders_agy_compact_and_wide() {
        let app = app_with_agy_limits();
        let theme = Theme::default();

        // Compact desktop panel width (30x8 -> single-row-per-source)
        let backend = TestBackend::new(30, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_quota_panel(f, &app, f.area(), &theme))
            .unwrap();
        let compact = format!("{}", terminal.backend());
        assert!(compact.contains("AGY"), "missing AGY:\n{compact}");
        assert!(compact.contains("AGY-3P"), "missing AGY-3P:\n{compact}");
        assert!(compact.contains("81%"), "missing 5h remaining:\n{compact}");
        assert!(compact.contains("28%"), "missing 7d remaining:\n{compact}");

        // Wide panel (64x8 -> 4 side-by-side columns)
        let backend = TestBackend::new(64, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_quota_panel(f, &app, f.area(), &theme))
            .unwrap();
        let wide = format!("{}", terminal.backend());
        assert!(wide.contains("AGY"), "missing AGY:\n{wide}");
        assert!(wide.contains("AGY-3P"), "missing AGY-3P:\n{wide}");
        assert!(wide.contains("81%"), "missing 5h remaining:\n{wide}");
    }
}
