//! btop-inspired ratatui front-end with mouse + keyboard inspection.

use std::io::Stdout;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Widget, Wrap};
use ratatui::{Frame, Terminal};

use crate::analyzer::{self, Cause, Diagnosis, Periodicity};
use crate::sampler::AppState;

type Term = Terminal<CrosstermBackend<Stdout>>;

const CYAN: Color = Color::Rgb(0, 229, 255);
const GREEN: Color = Color::Rgb(80, 250, 123);
const YELLOW: Color = Color::Rgb(241, 250, 140);
const RED: Color = Color::Rgb(255, 85, 85);
const ORANGE: Color = Color::Rgb(255, 184, 108);
const PINK: Color = Color::Rgb(255, 121, 198);
const PURPLE: Color = Color::Rgb(189, 147, 249);
const BLUE: Color = Color::Rgb(139, 233, 253);
const DIM: Color = Color::Rgb(120, 132, 156);
const GRID: Color = Color::Rgb(48, 56, 76);
const LOAD: Color = Color::Rgb(0, 110, 150);
const POLL_MS: u64 = 50;

#[derive(Default)]
struct View {
    tick_ids: Vec<u64>,
    totals: Vec<f64>,
    baselines: Vec<f64>,
    residuals: Vec<f64>,
    selected_idx: usize,
    selected_tick_id: u64,
    latest_tick: u64,
    periodicity: Periodicity,
    diag: Option<Diagnosis>,
    ncpu: usize,
    sample_errors: u64,
    last_error: Option<String>,
}

pub struct App {
    state: Arc<RwLock<AppState>>,
    live: bool,
    sel_tick: u64,
    view: View,
    timeline_inner: Rect,
    should_quit: bool,
    vim_cmd: Option<String>,
}

impl App {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        let ncpu = state.read().map(|s| s.ncpu).unwrap_or(0);
        Self {
            state,
            live: true,
            sel_tick: 0,
            view: View {
                ncpu,
                ..View::default()
            },
            timeline_inner: Rect::default(),
            should_quit: false,
            vim_cmd: None,
        }
    }

    pub fn run(&mut self, terminal: &mut Term) -> Result<()> {
        loop {
            self.refresh();
            terminal.draw(|frame| self.draw(frame))?;
            if event::poll(std::time::Duration::from_millis(POLL_MS))? {
                match event::read()? {
                    Event::Key(key) => self.handle_key(key),
                    Event::Mouse(mouse) => self.handle_mouse(mouse),
                    _ => {}
                }
            }
            if self.should_quit {
                return Ok(());
            }
        }
    }

    // -- state -------------------------------------------------------------

    fn refresh(&mut self) {
        let st = match self.state.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if st.ticks.is_empty() {
            self.view = View::default();
            return;
        }
        let Some(latest) = st.ticks.back() else {
            self.view = View::default();
            return;
        };
        if self.live {
            self.sel_tick = latest.tick;
        }
        // Heavy analysis only needs to run when a new tick arrives or the
        // inspection cursor moves; rendering still runs at the event-loop rate.
        if !self.view.totals.is_empty()
            && self.view.latest_tick == latest.tick
            && self.view.selected_tick_id == self.sel_tick
        {
            return;
        }

        let tick_ids: Vec<u64> = st.ticks.iter().map(|tick| tick.tick).collect();
        let totals: Vec<f64> = st.ticks.iter().map(|tick| tick.total_cpu).collect();
        let baselines = analyzer::baseline_series(&totals);
        let residuals: Vec<f64> = totals
            .iter()
            .zip(baselines.iter())
            .map(|(total, base)| (total - base).max(0.0))
            .collect();
        let periodicity = analyzer::detect_periodicity(&totals);

        let selected_idx = tick_ids
            .iter()
            .position(|&id| id == self.sel_tick)
            .unwrap_or_else(|| tick_ids.len() - 1);
        self.sel_tick = tick_ids[selected_idx];
        let diag = analyzer::analyze(&st.ticks, selected_idx, &periodicity);

        self.view = View {
            tick_ids,
            totals,
            baselines,
            residuals,
            selected_idx,
            selected_tick_id: self.sel_tick,
            latest_tick: latest.tick,
            periodicity,
            diag,
            ncpu: st.ncpu,
            sample_errors: st.sample_errors,
            last_error: st.last_error.clone(),
        };
    }

    fn toggle_live(&mut self) {
        self.live = !self.live;
        if self.live {
            if let Some(&tick) = self.view.tick_ids.last() {
                self.sel_tick = tick;
            }
        }
    }

    fn select_pos(&mut self, index: usize) {
        if let Some(&tick) = self.view.tick_ids.get(index) {
            self.sel_tick = tick;
            self.live = false;
        }
    }

    fn move_by(&mut self, delta: isize) {
        let len = self.view.tick_ids.len();
        if len == 0 {
            return;
        }
        let max = len as isize - 1;
        let target = (self.view.selected_idx as isize + delta).clamp(0, max) as usize;
        self.select_pos(target);
    }

    fn jump_peak(&mut self, direction: isize) {
        let len = self.view.residuals.len();
        if len == 0 {
            return;
        }
        let mut cursor = self.view.selected_idx as isize + direction;
        while cursor >= 0 && (cursor as usize) < len {
            if self.view.residuals[cursor as usize] > analyzer::SPIKE_THRESHOLD {
                self.select_pos(cursor as usize);
                return;
            }
            cursor += direction;
        }
    }

    // -- input -------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let shift = key
            .modifiers
            .contains(KeyModifiers::SHIFT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return;
        }
        if let Some(mut cmd) = self.vim_cmd.take() {
            match key.code {
                KeyCode::Enter => {
                    if matches!(cmd.as_str(), "q" | "q!" | "wq" | "wq!" | "x" | "quit" | "exit") {
                        self.should_quit = true;
                    }
                }
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    if cmd.pop().is_some() {
                        self.vim_cmd = Some(cmd);
                    }
                }
                KeyCode::Char(c) if !ctrl => {
                    cmd.push(c);
                    self.vim_cmd = Some(cmd);
                }
                _ => {}
            }
            return;
        }
        if key.code == KeyCode::Char(':') && !ctrl {
            self.vim_cmd = Some(String::new());
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('c') if ctrl => self.should_quit = true,
            KeyCode::Char(' ') => self.toggle_live(),
            KeyCode::Left if shift => self.move_by(-10),
            KeyCode::Right if shift => self.move_by(10),
            KeyCode::Char('H') => self.move_by(-10),
            KeyCode::Char('L') => self.move_by(10),
            KeyCode::Left | KeyCode::Char('h') => self.move_by(-1),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(';') => self.move_by(1),
            KeyCode::Char('p') => self.jump_peak(-1),
            KeyCode::Char('n') => self.jump_peak(1),
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let area = self.timeline_inner;
                let len = self.view.tick_ids.len();
                if len == 0 || area.width == 0 {
                    return;
                }
                let inside = mouse.column >= area.x
                    && mouse.column < area.right()
                    && mouse.row >= area.y
                    && mouse.row < area.bottom();
                if !inside {
                    return;
                }
                let relative = (mouse.column - area.x) as usize;
                let index = (relative * len / area.width as usize).min(len - 1);
                self.select_pos(index);
            }
            MouseEventKind::ScrollUp => self.move_by(-5),
            MouseEventKind::ScrollDown => self.move_by(5),
            _ => {}
        }
    }

    // -- drawing -----------------------------------------------------------

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let rows = Layout::vertical([
            Constraint::Length(2),
            Constraint::Percentage(36),
            Constraint::Min(10),
        ])
        .split(area);
        self.draw_header(frame, rows[0]);
        self.draw_timeline(frame, rows[1]);
        let lower =
            Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                .split(rows[2]);
        self.draw_diagnosis(frame, lower[0]);
        self.draw_processes(frame, lower[1]);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let (cpu, base) = self
            .view
            .diag
            .as_ref()
            .map(|d| (d.total_cpu, d.baseline))
            .unwrap_or((0.0, 0.0));

        let periodic = if self.view.periodicity.is_periodic {
            Span::styled(
                format!(
                    "PERIODIC: ~{:.1}s (R={:.2})",
                    self.view.periodicity.period_secs, self.view.periodicity.strength
                ),
                Style::default().fg(YELLOW).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("APERIODIC", Style::default().fg(DIM))
        };

        let mode = if self.live {
            Span::styled(
                "[LIVE]",
                Style::default()
                    .fg(Color::Black)
                    .bg(GREEN)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                "[INSPECTING - Space to resume]",
                Style::default()
                    .fg(Color::Black)
                    .bg(YELLOW)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let title = Line::from(vec![
            Span::styled(
                " whytop ",
                Style::default()
                    .fg(Color::Black)
                    .bg(CYAN)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                format!("CPU {cpu:5.1}%"),
                Style::default()
                    .fg(load_color(cpu))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  base {base:4.1}%"), Style::default().fg(DIM)),
            Span::raw("   "),
            periodic,
            Span::raw("   "),
            mode,
        ]);

        let mut hints = format!(
            " {} cores  ·  {} samples  ·  q quit  ·  ←/→ 1 tick  ·  H/L ±1s  ·  p/n peaks  ·  Space pause  ·  click timeline to inspect",
            self.view.ncpu,
            self.view.totals.len()
        );
        if self.view.sample_errors > 0 {
            hints.push_str(&format!("  ·  sampler errors {}", self.view.sample_errors));
            if let Some(err) = &self.view.last_error {
                hints.push_str(&format!(" ({err})"));
            }
        }

        let lines = vec![
            title,
            Line::from(Span::styled(hints, Style::default().fg(DIM))),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_timeline(&mut self, frame: &mut Frame, area: Rect) {
        // Auto-scale to the visible peak (minimum 20%) so smaller spikes stay
        // legible on many-core machines; the axis label states the range.
        let peak = self.view.totals.iter().cloned().fold(0.0, f64::max);
        let scale = ((peak * 1.15) / 10.0).ceil() * 10.0;
        let scale = scale.clamp(20.0, 100.0);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(DIM))
            .title(Line::from(vec![
                Span::styled(
                    " CPU Timeline ",
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("30s · 100ms/tick · 0-{scale:.0}% "),
                    Style::default().fg(DIM),
                ),
            ]))
            .title_bottom(
                Line::from(vec![
                    Span::styled("█", Style::default().fg(RED)),
                    Span::raw(" spike  "),
                    Span::styled("█", Style::default().fg(LOAD)),
                    Span::raw(" load  "),
                    Span::styled("·", Style::default().fg(Color::Gray)),
                    Span::raw(" baseline  "),
                    Span::styled("│", Style::default().fg(Color::White)),
                    Span::raw(" cursor "),
                ])
                .alignment(Alignment::Right),
            );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.timeline_inner = inner;

        if self.view.totals.is_empty() || inner.width == 0 || inner.height == 0 {
            return;
        }
        frame.render_widget(
            Timeline {
                totals: &self.view.totals,
                baselines: &self.view.baselines,
                selected: self.view.selected_idx,
                scale,
            },
            inner,
        );
    }

    fn draw_diagnosis(&self, frame: &mut Frame, area: Rect) {
        let Some(diag) = &self.view.diag else {
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(DIM))
                .title(" Why It Spiked ");
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Collecting 10 Hz telemetry…",
                    Style::default().fg(DIM),
                ))
                .block(block)
                .wrap(Wrap { trim: true }),
                area,
            );
            return;
        };

        let color = cause_color(diag.cause);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(color))
            .title(Line::from(vec![
                Span::styled(" Why It Spiked ", Style::default().fg(color).add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!("#{} ", diag.tick_id),
                    Style::default().fg(DIM),
                ),
            ]));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(vec![
            Span::styled(
                format_time(diag.timestamp_ms),
                Style::default().fg(DIM),
            ),
            Span::styled(" UTC", Style::default().fg(DIM)),
            Span::raw("   "),
            Span::styled(
                format!("CPU {:.1}%", diag.total_cpu),
                Style::default().fg(load_color(diag.total_cpu)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  base {:.1}%", diag.baseline),
                Style::default().fg(DIM),
            ),
            Span::styled(
                format!("  {:+.1}%", diag.jump),
                Style::default().fg(if diag.jump > 0.0 { RED } else { GREEN }),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            "ROOT CAUSE",
            Style::default().fg(DIM).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            diag.headline.clone(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::raw(diag.explanation.clone())));
        lines.push(Line::from(""));

        if diag.cause != Cause::NoSpike {
            if let Some(culprit) = &diag.culprit {
                lines.push(Line::from(vec![
                    Span::styled("Culprit  ", Style::default().fg(DIM)),
                    Span::styled(
                        format!("{} ", culprit.comm),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("(pid {})", culprit.pid), Style::default().fg(DIM)),
                    Span::styled(
                        format!("  share {:.0}%", culprit.share * 100.0),
                        Style::default().fg(color),
                    ),
                ]));
                let cmd = if culprit.cmdline.is_empty() {
                    culprit.comm.clone()
                } else {
                    culprit.cmdline.clone()
                };
                lines.push(Line::from(Span::styled(
                    format!("  {cmd}"),
                    Style::default().fg(Color::Rgb(190, 200, 220)),
                )));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("vol ctxt ", Style::default().fg(DIM)),
            Span::styled(
                format!("{:.0}/s", diag.vol_ctxt_rate),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!(" (base {:.0}/s)  ", diag.vol_ctxt_base),
                Style::default().fg(DIM),
            ),
            Span::styled("invol ", Style::default().fg(DIM)),
            Span::styled(format!("{:.0}/s", diag.invol_ctxt_rate), Style::default().fg(Color::White)),
            Span::styled("   forks ", Style::default().fg(DIM)),
            Span::styled(format!("{:.0}/s", diag.fork_rate), Style::default().fg(Color::White)),
            Span::styled(
                format!(" (base {:.0}/s)", diag.fork_base),
                Style::default().fg(DIM),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("pgpgout ", Style::default().fg(DIM)),
            Span::styled(format!("{:.0}/s", diag.pgpgout_rate), Style::default().fg(Color::White)),
            Span::styled(
                format!(" (base {:.0}/s)  ", diag.pgpgout_base),
                Style::default().fg(DIM),
            ),
            Span::styled("iowait ", Style::default().fg(DIM)),
            Span::styled(format!("{:.1}%", diag.iowait), Style::default().fg(Color::White)),
            Span::styled(format!(" (base {:.1}%)  ", diag.iowait_base), Style::default().fg(DIM)),
            Span::styled("softirq+irq ", Style::default().fg(DIM)),
            Span::styled(format!("{:.1}%", diag.softirq), Style::default().fg(Color::White)),
            Span::styled(
                format!(" (base {:.1}%)", diag.softirq_base),
                Style::default().fg(DIM),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("cpu split  ", Style::default().fg(DIM)),
            Span::styled(format!("usr {:.1}%", diag.user), Style::default().fg(Color::White)),
            Span::styled(format!("  nice {:.1}%", diag.nice), Style::default().fg(DIM)),
            Span::styled(format!("  sys {:.1}%", diag.system), Style::default().fg(Color::White)),
            Span::styled(format!("  idle {:.1}%", diag.idle), Style::default().fg(DIM)),
            Span::styled(format!("  steal {:.1}%", diag.steal), Style::default().fg(DIM)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("ctxt ", Style::default().fg(DIM)),
            Span::styled(format!("{:.0}/s", diag.ctxt_per_sec), Style::default().fg(Color::White)),
            Span::styled("   ACF ", Style::default().fg(DIM)),
            match (diag.acf_period, diag.culprit_acf) {
                (Some(period), Some(acf)) => Span::styled(
                    format!("{period:.1}s  R={:.2}  (culprit {acf:.2})", diag.acf_strength),
                    Style::default().fg(YELLOW),
                ),
                (Some(period), None) => Span::styled(
                    format!("{period:.1}s  R={:.2}", diag.acf_strength),
                    Style::default().fg(YELLOW),
                ),
                _ => Span::styled("no periodic peak", Style::default().fg(DIM)),
            },
            Span::styled(
                format!("   short-lived {}", diag.short_lived),
                Style::default().fg(DIM),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            "p/n: jump peaks  ·  ←/→: single tick  ·  H/L: 1s  ·  Space: live follow",
            Style::default().fg(DIM),
        )));

        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .style(Style::default().fg(Color::Rgb(200, 208, 224))),
            inner,
        );
    }

    fn draw_processes(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(DIM))
            .title(Line::from(vec![
                Span::styled(" Top Delta Processes ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
                Span::styled("at tick ", Style::default().fg(DIM)),
            ]));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width == 0 {
            return;
        }

        let header = Row::new(vec![
            "PID", "Name", "CPU%", "Base%", "Delta", "VolCtx", "Cmdline",
        ])
        .style(
            Style::default()
                .fg(CYAN)
                .add_modifier(Modifier::BOLD),
        );
        let widths = [
            Constraint::Length(6),
            Constraint::Length(12),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Min(10),
        ];

        let mut rows: Vec<Row> = Vec::new();
        if let Some(diag) = &self.view.diag {
            let limit = inner.height.saturating_sub(1) as usize;
            for (i, proc_delta) in diag.top.iter().take(limit).enumerate() {
                let base_style = if i == 0
                    && self.view.diag.as_ref().map(|d| d.cause) != Some(Cause::NoSpike)
                {
                    Style::default().fg(RED).add_modifier(Modifier::BOLD)
                } else if proc_delta.delta >= 5.0 {
                    Style::default().fg(ORANGE)
                } else {
                    Style::default().fg(Color::Rgb(200, 208, 224))
                };
                rows.push(
                    Row::new(vec![
                        Cell::from(proc_delta.pid.to_string()),
                        Cell::from(truncate(&proc_delta.comm, 14)),
                        Cell::from(format!("{:.1}", proc_delta.cpu_pct)),
                        Cell::from(format!("{:.1}", proc_delta.base_pct)),
                        Cell::from(format!("{:+.1}", proc_delta.delta)),
                        Cell::from(format!("{:.0}", proc_delta.vol_per_sec)),
                        Cell::from(truncate(&proc_delta.cmdline, 96)),
                    ])
                    .style(base_style),
                );
            }
        }

        let table = Table::new(rows, widths)
            .header(header)
            .column_spacing(1);
        frame.render_widget(table, inner);
    }
}

// ---------------------------------------------------------------------------
// Timeline widget
// ---------------------------------------------------------------------------

struct Timeline<'a> {
    totals: &'a [f64],
    baselines: &'a [f64],
    selected: usize,
    scale: f64,
}

impl Widget for Timeline<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 || self.totals.is_empty() {
            return;
        }
        let width = area.width as usize;
        let height = area.height as usize;
        let len = self.totals.len();
        let bottom = area.bottom() - 1;

        // Faint horizontal guide lines at 25/50/75% of the visible scale.
        for fraction in [0.25_f64, 0.50, 0.75] {
            let offset = (fraction * (height.saturating_sub(1)) as f64).round() as u16;
            let y = bottom.saturating_sub(offset);
            for x in area.left()..area.right() {
                let cell = &mut buf[(x, y)];
                cell.set_symbol("·").set_fg(GRID);
            }
        }

        for x in 0..width {
            let start = x * len / width;
            let end = (((x + 1) * len) / width).max(start + 1).min(len);
            if start >= len {
                break;
            }
            let cpu = self.totals[start..end]
                .iter()
                .cloned()
                .fold(0.0, f64::max)
                .clamp(0.0, self.scale);
            let base = self.baselines[start..end]
                .iter()
                .cloned()
                .fold(0.0, f64::max)
                .clamp(0.0, self.scale);
            let residual = (cpu - base).max(0.0);

            let cpu_rows = ((cpu / self.scale) * height as f64).ceil() as usize;
            let base_rows = ((base / self.scale) * height as f64).round() as usize;
            let x = area.left() + x as u16;

            for offset in 0..cpu_rows.min(height) {
                let y = bottom - offset as u16;
                let color = if offset < base_rows {
                    LOAD
                } else if residual > analyzer::SPIKE_THRESHOLD {
                    RED
                } else if residual > 3.0 {
                    YELLOW
                } else if residual > 1.0 {
                    GREEN
                } else {
                    CYAN
                };
                let cell = &mut buf[(x, y)];
                cell.set_symbol(" ").set_bg(color);
            }

            // Baseline envelope marker.
            if base_rows > 0 {
                let y = bottom - (base_rows.min(height) - 1) as u16;
                let cell = &mut buf[(x, y)];
                if cell.symbol() == " " {
                    cell.set_symbol("·").set_fg(Color::Rgb(150, 165, 190));
                }
            }
        }

        // Cursor line.
        if len > 0 {
            let cursor = (self.selected * width / len).min(width - 1);
            let x = area.left() + cursor as u16;
            for y in area.top()..area.bottom() {
                let cell = &mut buf[(x, y)];
                if y == area.top() {
                    cell.set_symbol("▼").set_fg(Color::White);
                } else {
                    cell.set_symbol("│").set_fg(Color::White);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn load_color(cpu: f64) -> Color {
    if cpu >= 80.0 {
        RED
    } else if cpu >= 50.0 {
        YELLOW
    } else if cpu >= 20.0 {
        GREEN
    } else {
        CYAN
    }
}

fn cause_color(cause: Cause) -> Color {
    match cause {
        Cause::DirtyPageWriteback => PINK,
        Cause::IoBottleneck => PURPLE,
        Cause::ForkStorm => ORANGE,
        Cause::SoftIrqBurst => RED,
        Cause::PeriodicTimer => YELLOW,
        Cause::ComputeBound => GREEN,
        Cause::MultiProcessContention => BLUE,
        Cause::NoSpike => DIM,
    }
}

fn truncate(value: &str, limit: usize) -> String {
    let mut out: String = value.chars().take(limit).collect();
    if value.chars().count() > limit {
        out.pop();
        out.push('…');
    }
    out
}

fn format_time(ms: u128) -> String {
    let secs = (ms / 1000) as u64;
    let hours = (secs / 3600) % 24;
    let minutes = (secs / 60) % 60;
    let seconds = secs % 60;
    let millis = ms % 1000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}
