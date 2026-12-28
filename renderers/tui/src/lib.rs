//! Terminal UI Rendering
//!
//! Standalone terminal application using ratatui + crossterm.

// Generated renderers: unused imports/params vary per pattern body.
#[allow(dead_code, unused_variables, unused_imports)]
pub mod components;

use crossterm::event::KeyCode;
use orbital_core::client::ClientIn;
use orbital_core::client::client_core::{host_ask_route, ClientCore, HostAskOutcome};
use orbital_core::client::helpers::*;
use orbital_core::Value;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use thiserror::Error;
use tracing::{debug, error};

/// Terminal rendering errors
#[derive(Debug, Error)]
pub enum TuiError {
    #[error("Failed to parse schema: {0}")]
    Schema(String),
    #[error("Failed to run application: {0}")]
    Runtime(String),
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

/// Trait for rendering a named UI pattern into a terminal area.
pub trait PatternRenderer: Send + Sync {
    /// The pattern this renderer handles (e.g. "page-header").
    fn pattern_name(&self) -> &str;

    /// Render the pattern into the given terminal area.
    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        entity: Option<&Value>,
        ctx: &mut RenderContext<'_>,
    );
}

/// The terminal a child renders into: the frame and the area its parent gave it.
/// Parents pass `&mut TuiChildTarget` type-erased through `RenderContext::render_one`.
pub struct TuiChildTarget<'f, 'a> {
    pub frame: &'f mut Frame<'a>,
    pub area: Rect,
}

/// Registry mapping pattern names to their terminal renderers.
pub struct PatternRegistry {
    renderers: HashMap<String, Box<dyn PatternRenderer>>,
    fallback: Box<dyn PatternRenderer>,
}

impl PatternRegistry {
    /// Create a registry pre-populated with the default terminal renderers.
    pub fn new() -> Self {
        let fallback = Box::new(UnsupportedPatternRenderer);
        let mut registry = Self {
            renderers: HashMap::new(),
            fallback,
        };
        registry.register_defaults();
        registry
    }

    fn register_defaults(&mut self) {
        crate::components::core::register::register_terminal(self);

        self.register(Box::new(PageHeaderRenderer));
        self.register(Box::new(EntityDetailRenderer));
        self.register(Box::new(FormSectionRenderer));
        self.register(Box::new(StatCardRenderer));
        self.register(Box::new(MessageRenderer));
        self.register(Box::new(LoadingStateRenderer));
        self.register(Box::new(EmptyStateRenderer));
        self.register(Box::new(ErrorStateRenderer));
        self.register(Box::new(ButtonRenderer));
    }

    /// Register a custom renderer, replacing any existing renderer for the same pattern.
    pub fn register(&mut self, renderer: Box<dyn PatternRenderer>) {
        let name = renderer.pattern_name().to_string();
        self.renderers.insert(name, renderer);
    }

    /// The patterns this target implements, sorted — its declared coverage list.
    pub fn coverage(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.renderers.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Whether `name` has a renderer here.
    pub fn supports(&self, name: &str) -> bool {
        self.renderers.contains_key(name)
    }

    /// Look up a renderer by pattern name, else the unsupported-pattern answer.
    pub fn get_renderer(&self, name: &str) -> &dyn PatternRenderer {
        self.renderers
            .get(name)
            .map(|r| r.as_ref())
            .unwrap_or_else(|| self.fallback.as_ref())
    }
}

impl Default for PatternRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Request log entry for debugging and tracking
#[derive(Debug, Clone)]
pub struct RequestLog {
    pub event: String,
    pub timestamp: i64,
    pub success: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[path = "../../../hosts/terminal/src/lib.rs"]
mod terminal_host;
pub use terminal_host::{run, run_with_renderers};

/// A terminal host over the shared client circuit ([`ClientCore`]).
pub struct TuiApp {
    core: ClientCore,
    request_history: Vec<RequestLog>,
    pattern_registry: PatternRegistry,
    /// The buffer-mode code-blocks of the last painted frame: where each sits, its props and its trait.
    painted_buffers: Vec<(Rect, Value, Option<String>)>,
    /// The `editorId` of the key-taking component holding focus; only a component declaring `focusOrder` can hold it.
    focused_editor: Option<String>,
    /// The rows of the main viewport each trait's content drew in the last frame, as `(trait, first row, past-the-last row)`.
    painted_rows: Vec<(String, u16, u16)>,
    /// The first drawn row the terminal shows: the main viewport's scroll offset.
    scroll_offset: u16,
    /// The boxes last reported to the core, so only a change posts.
    reported_presence: Vec<(String, bool)>,
    /// Set by the core's hook when an answer landed; the loop's next round drains it.
    landed: Arc<AtomicBool>,
}

/// Per drawn block of rows: its trait, and whether it falls inside the `height` terminal rows that start at `offset`.
pub fn boxes_of_rows(painted: &[(String, u16, u16)], offset: u16, height: u16) -> Vec<(&str, bool)> {
    let shown_end = u32::from(offset) + u32::from(height);
    painted
        .iter()
        .map(|(trait_name, start, end)| {
            let inside = u32::from(*start) < shown_end && u32::from(*end) > u32::from(offset) && end > start;
            (trait_name.as_str(), inside)
        })
        .collect()
}

impl TuiApp {
    /// Build the app over a circuit the caller already wired (its client kernel, seeded rows, viewer) and mount
    /// the first page.
    pub fn with_core(core: ClientCore, renderers: Vec<Box<dyn PatternRenderer>>) -> Self {
        let mut pattern_registry = PatternRegistry::new();
        for renderer in renderers {
            pattern_registry.register(renderer);
        }
        let landed = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&landed);
        core.on_landed(Arc::new(move || told.store(true, Ordering::Release)));
        let mut app = Self {
            landed,
            core,
            request_history: Vec::new(),
            pattern_registry,
            painted_buffers: Vec::new(),
            focused_editor: None,
            painted_rows: Vec::new(),
            scroll_offset: 0,
            reported_presence: Vec::new(),
        };
        app.mount();
        app
    }

    /// The shared circuit this app draws from.
    pub fn core(&self) -> &ClientCore {
        &self.core
    }

    /// The shared circuit, to drive headlessly.
    pub fn core_mut(&mut self) -> &mut ClientCore {
        &mut self.core
    }

    /// Where each buffer-mode code-block sat in the last painted frame.
    pub fn painted_buffer_areas(&self) -> Vec<Rect> {
        self.painted_buffers.iter().map(|(area, _, _)| *area).collect()
    }

    /// The renderer registry (its `supports`/`coverage` are this target's pattern list).
    pub fn registry(&self) -> &PatternRegistry {
        &self.pattern_registry
    }

    fn mount(&mut self) {
        if !self.core.is_online() {
            self.core.status_message = Some((
                "Offline mode: Connect to server for full functionality".to_string(),
                true,
            ));
            return;
        }
        self.timed("INIT", |core| {
            core.start(None);
            core.run_blocking();
        });
    }

    /// Run `drive` against the core, logging it like a request.
    fn timed(&mut self, event: &str, drive: impl FnOnce(&mut ClientCore)) {
        let start = web_time::Instant::now();
        let timestamp = chrono::Utc::now().timestamp_millis();
        self.core.status_message = None;
        drive(&mut self.core);
        self.refuse_host_asks();
        self.refuse_external_opens();
        let error = self
            .core
            .status_message
            .as_ref()
            .filter(|(_, is_error)| *is_error)
            .map(|(message, _)| message.clone());
        if let Some(e) = &error {
            error!(event = %event, error = %e, "Event failed");
        }
        self.request_history.push(RequestLog {
            event: event.to_string(),
            timestamp,
            success: error.is_none(),
            duration_ms: start.elapsed().as_millis() as u64,
            error,
        });
        if self.request_history.len() > 50 {
            self.request_history.remove(0);
        }
    }

    /// A terminal has no opener: an `external` navigate is refused on the status line, with the address to copy.
    fn refuse_external_opens(&mut self) {
        for address in std::mem::take(&mut self.core.pending_external_opens) {
            let message = format!("the terminal host cannot open {address}");
            error!(address = %address, "external navigate refused: the terminal host has no opener");
            self.core.status_message = Some((message, true));
        }
    }

    fn refuse_host_asks(&mut self) {
        for ask in std::mem::take(&mut self.core.pending_host_asks) {
            let message = format!(
                "host action `{}` is unavailable in the terminal host",
                ask.op
            );
            error!(op = %ask.op, source_trait = %ask.source_trait, "{message}");
            self.core.post(ClientIn::HostAsked { op: ask.op.clone(), succeeded: false });
            let Some(completion) = ask.completion else {
                self.core.status_message = Some((message, true));
                continue;
            };
            let refused = HostAskOutcome::for_unanswered(&ask.op);
            let Some((event, payload)) = host_ask_route(&completion, &refused) else {
                continue;
            };
            if self
                .core
                .post_host_completion(&completion, &event, payload)
                .is_some()
            {
                self.core.run_blocking();
            } else {
                self.core.status_message = Some((message, true));
            }
        }
    }

    /// Dispatch `event` as the active trait.
    pub fn send_event(&mut self, event: &str, payload: Value) {
        if !self.core.is_online() {
            self.core.status_message =
                Some((format!("Cannot execute '{}' in offline mode", event), true));
            return;
        }
        debug!(trait_name = %self.core.current_trait_name, event = %event, "Sending event through client core");
        self.timed(event, |core| core.drive_blocking(event, None, payload));
    }

    /// Drive one round of queued follow-up events (each as the trait that emitted it).
    pub fn settle_round(&mut self) {
        if self.landed.swap(false, Ordering::AcqRel) {
            self.core.run_blocking();
        }
        for (event, origin, payload) in std::mem::take(&mut self.core.pending_events) {
            self.timed(&event, |core| {
                core.drive_blocking(&event, origin.as_deref(), payload)
            });
        }
    }

    /// A key press. Keys go to the focused key-taking `code-block` (buffer mode declaring `onKey`); focus is declared by
    /// `focusOrder`, Tab and Shift-Tab walk the declared order, and a lone key-taking block with no order takes every key.
    /// Ctrl+C always quits; with no key-taking block painted the host's own shortcuts apply. Returns true to quit.
    pub fn handle_key_event(&mut self, key: crossterm::event::KeyEvent) -> bool {
        if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return true;
        }
        let takers: Vec<(Value, Option<String>)> = self
            .core
            .slot_contents("main")
            .into_iter()
            .filter(|content| {
                content.pattern == "code-block"
                    && components::core::molecules::code_block::is_buffer_mode(&content.props)
                    && get_string(&content.props, "onKey").is_some()
            })
            .map(|content| (content.props.clone(), content.source_trait.clone()))
            .collect();
        if takers.is_empty() {
            return self.handle_key(key.code);
        }
        let order_of = |props: &Value| props.get("focusOrder").and_then(Value::as_number);
        let mut ordered: Vec<(f64, String)> = takers
            .iter()
            .filter_map(|(props, _)| Some((order_of(props)?, get_string(props, "editorId")?)))
            .collect();
        ordered.sort_by(|a, b| a.0.total_cmp(&b.0));
        if ordered.is_empty() {
            if takers.len() > 1 {
                debug!("no focus is declared: {} key-taking components are painted and none declares focusOrder", takers.len());
                return false;
            }
            return self.queue_key(&takers[0].0, takers[0].1.clone(), &key);
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let backwards = key.code == KeyCode::BackTab || key.modifiers.contains(crossterm::event::KeyModifiers::SHIFT);
            let at = self.focused_editor.as_ref().and_then(|id| ordered.iter().position(|(_, e)| e == id));
            let next = match (at, backwards) {
                (None, false) => 0,
                (None, true) => ordered.len() - 1,
                (Some(i), false) => (i + 1) % ordered.len(),
                (Some(i), true) => (i + ordered.len() - 1) % ordered.len(),
            };
            self.focused_editor = Some(ordered[next].1.clone());
            return false;
        }
        let focused = self
            .focused_editor
            .as_ref()
            .and_then(|id| takers.iter().find(|(props, _)| order_of(props).is_some() && get_string(props, "editorId").as_deref() == Some(id.as_str())))
            .cloned();
        match focused {
            Some((props, source)) => self.queue_key(&props, source, &key),
            None => self.handle_key(key.code),
        }
    }

    fn queue_key(&mut self, props: &Value, source: Option<String>, key: &crossterm::event::KeyEvent) -> bool {
        match components::core::molecules::code_block::key_event(props, key) {
            Some((event, payload)) => {
                self.core.pending_events.push((event, source, payload));
                false
            }
            None => self.handle_key(key.code),
        }
    }

    /// A mouse event: a left press or a pointer move over a painted buffer-mode code-block queues its declared
    /// `onPointerDown` or `onHover` event with the text cell under the pointer.
    pub fn handle_mouse_event(&mut self, mouse: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        let prop = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => "onPointerDown",
            MouseEventKind::Moved => "onHover",
            _ => return,
        };
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            let hit = self.painted_buffers.iter().find_map(|(area, props, _)| {
                let inside = mouse.column >= area.x
                    && mouse.column < area.x + area.width
                    && mouse.row >= area.y
                    && mouse.row < area.y + area.height;
                if inside && props.get("focusOrder").and_then(Value::as_number).is_some() {
                    get_string(props, "editorId")
                } else {
                    None
                }
            });
            if hit.is_some() {
                self.focused_editor = hit;
            }
        }
        let taken = self.painted_buffers.iter().find_map(|(area, props, source_trait)| {
            let (event, payload) =
                components::core::molecules::code_block::pointer_event(props, *area, prop, mouse.column, mouse.row)?;
            Some((event, source_trait.clone(), payload))
        });
        if let Some(queued) = taken {
            self.core.pending_events.push(queued);
        }
    }

    /// Handle keyboard input. Returns true when the app should quit.
    fn handle_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char('r') if self.core.notice.is_some() => self.timed("RETRY", |core| {
                core.retry();
                core.run_blocking();
            }),
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            KeyCode::Char(c) if c.is_ascii_digit() => {
                let digit = c.to_digit(10).unwrap_or(0) as usize;
                if digit > 0 && digit <= self.core.schema.orbitals.len() {
                    self.switch_orbital(digit - 1);
                }
            }
            KeyCode::Esc => {
                self.core.form_data.clear();
                self.core.editing_entity = None;
                self.send_event("CANCEL", Value::Null);
            }
            _ => {}
        }
        false
    }

    fn switch_orbital(&mut self, idx: usize) {
        let Some(orbital) = self.core.schema.orbitals.get(idx).map(|o| o.name.clone()) else { return };
        self.core.form_data.clear();
        self.timed("INIT", |core| {
            core.post(ClientIn::OpenOrbital { orbital });
            core.run_blocking();
        });
    }

    /// Scroll the main viewport so it starts at drawn row `offset`; the next frame reports the traits that moved on or off screen.
    pub fn scroll_to(&mut self, offset: u16) {
        self.scroll_offset = offset;
    }

    fn report_presence(&mut self, viewport_height: u16) {
        let boxes = boxes_of_rows(&self.painted_rows, self.scroll_offset, viewport_height);
        let unchanged = boxes.iter().copied().eq(self.reported_presence.iter().map(|(name, visible)| (name.as_str(), *visible)));
        if unchanged || !self.core.is_online() {
            return;
        }
        self.core.report_presence(&boxes);
        self.core.run_blocking();
        self.reported_presence = boxes.into_iter().map(|(name, visible)| (name.to_string(), visible)).collect();
    }

    /// Draw one frame.
    pub fn draw(&mut self, frame: &mut Frame) {
        let main_layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(20), Constraint::Percentage(80)])
            .split(frame.area());

        let content_layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(main_layout[1]);

        self.render_sidebar(frame, main_layout[0]);
        self.render_main_content(frame, content_layout[0]);
        self.report_presence(content_layout[0].height);
        self.render_status_bar(frame, content_layout[1]);
    }

    fn render_sidebar(&self, frame: &mut Frame, area: Rect) {
        let current = self.core.current_orbital_idx;
        let orbital_items: Vec<ListItem> = self
            .core
            .schema
            .orbitals
            .iter()
            .enumerate()
            .map(|(idx, orbital)| {
                let prefix = if idx == current { "> " } else { "  " };
                let style = if idx == current {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                ListItem::new(Line::from(vec![
                    Span::raw(prefix),
                    Span::raw(format!("{}.", idx + 1)),
                    Span::raw(" "),
                    Span::raw(orbital.name.as_str()),
                ]))
                .style(style)
            })
            .collect();

        let connection = if self.core.is_online() {
            Span::styled("Connected", Style::default().fg(Color::Green))
        } else {
            Span::styled("Offline", Style::default().fg(Color::Red))
        };
        let footer = Line::from(vec![
            Span::raw("State: "),
            Span::raw(self.core.current_state.as_str()),
            Span::raw(" | "),
            connection,
        ]);

        let list = List::new(orbital_items)
            .block(Block::default().title("Orbitals").borders(Borders::ALL))
            .highlight_style(Style::default().add_modifier(Modifier::BOLD));
        frame.render_widget(list, area);
        frame.render_widget(
            Paragraph::new(footer),
            inner_rect(area, 0, area.height.saturating_sub(2), area.width, 1),
        );
    }

    fn render_main_content(&mut self, frame: &mut Frame, area: Rect) {
        let mut main_contents = self.core.slot_contents("main");
        main_contents.extend(self.core.circuit_fault_content());
        main_contents.extend(self.core.mount_fault_content());
        self.painted_rows.clear();
        if main_contents.is_empty() {
            let empty = Paragraph::new("No content to display")
                .alignment(Alignment::Center)
                .block(Block::default().borders(Borders::NONE));
            frame.render_widget(empty, area);
            return;
        }

        let orbital_name = self.core.orbital_name();
        let core = &mut self.core;
        let trait_content: orbital_core::ValueMap = core
            .trait_content
            .iter()
            .map(|(name, content)| {
                (
                    name.clone(),
                    resolve_row_set_markers(content, &|reference| core.resolve_rows(reference)),
                )
            })
            .collect();
        let areas: Vec<Rect> = Layout::default()
            .direction(Direction::Vertical)
            .constraints(
                std::iter::repeat_n(Constraint::Min(3), main_contents.len()).collect::<Vec<_>>(),
            )
            .split(area)
            .to_vec();

        let registry = &self.pattern_registry;
        let child_render = |target_ptr: *mut (), child: &Value, ctx: &mut RenderContext<'_>| {
            let target = unsafe { &mut *(target_ptr as *mut TuiChildTarget<'_, '_>) };
            let pattern = get_string_or(child, "type", "");
            registry
                .get_renderer(&pattern)
                .render(target.frame, target.area, child, None, ctx);
        };

        self.painted_buffers.clear();
        for (content, area) in main_contents.iter().zip(areas) {
            let renderer = self.pattern_registry.get_renderer(&content.pattern);
            if let Some(source) = &content.source_trait {
                self.painted_rows.push((source.clone(), area.y, area.y + area.height));
            }
            let painted =
                resolve_row_set_markers(&content.props, &|reference| core.resolve_rows(reference));
            if content.pattern == "code-block" && components::core::molecules::code_block::is_buffer_mode(&painted) {
                self.painted_buffers.push((area, painted.clone(), content.source_trait.clone()));
            }
            let mut ctx = RenderContext {
                trait_name: core.current_trait_name.as_str(),
                orbital_name: orbital_name.as_str(),
                current_state: core.current_state.as_str(),
                entities: &core.entities,
                form_data: &mut core.form_data,
                editing_entity: &core.editing_entity,
                pending_events: &mut core.pending_events,
                child_render: Some(&child_render),
                trait_content: &trait_content,
                source_trait: content.source_trait.clone(),
                canvas_theme: None,
            };
            renderer.render(frame, area, &painted, content.entity.as_ref(), &mut ctx);
        }
    }

    fn render_status_bar(&self, frame: &mut Frame, area: Rect) {
        let mut spans = vec![
            Span::raw("q:quit "),
            Span::raw("1-9:orbitals "),
            Span::raw("esc:cancel "),
        ];
        if let Some(notice) = self.core.notice {
            let text = |key| orbital_core::i18n::ui::ui_message("en", key);
            spans.push(Span::styled(format!(" | {} r: {}", text(notice.message_key), text("error.retry")), Style::default().fg(Color::Red)));
        }
        if let Some((message, is_error)) = &self.core.status_message {
            spans.push(Span::raw(" | "));
            let style = if *is_error {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            spans.push(Span::styled(message.clone(), style));
        }
        let total = self.request_history.len();
        let failed = self.request_history.iter().filter(|r| !r.success).count();
        let avg = if total > 0 {
            self.request_history
                .iter()
                .map(|r| r.duration_ms)
                .sum::<u64>()
                / total as u64
        } else {
            0
        };
        spans.push(Span::raw(format!(
            " | req:{} fail:{} avg:{}ms",
            total, failed, avg
        )));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    /// The frame as text, `width` × `height` cells: the terminal renderer's screenshot.
    pub fn render_to_text(&mut self, width: u16, height: u16) -> anyhow::Result<String> {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
        terminal.draw(|frame| self.draw(frame))?;
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            let line: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            out.push_str(line.trim_end());
            out.push('\n');
        }
        Ok(out)
    }
}

fn inner_rect(area: Rect, x: u16, y: u16, width: u16, height: u16) -> Rect {
    Rect {
        x: area.x + x,
        y: area.y + y,
        width: width.min(area.width.saturating_sub(x)),
        height: height.min(area.height.saturating_sub(y)),
    }
}

// =============================================================================
// Default pattern renderers
// =============================================================================

pub struct PageHeaderRenderer;

impl PatternRenderer for PageHeaderRenderer {
    fn pattern_name(&self) -> &str {
        "page-header"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let title = get_string_or(props, "title", "Untitled");
        let subtitle = get_string(props, "subtitle");
        let actions = get_actions(props, "actions");

        let mut text_lines = vec![Line::from(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))];

        if let Some(sub) = subtitle {
            text_lines.push(Line::from(Span::styled(
                sub,
                Style::default().fg(Color::Gray),
            )));
        }

        if !actions.is_empty() {
            let action_spans: Vec<Span> = actions
                .iter()
                .map(|a| {
                    Span::styled(
                        format!("[{}] ", a.label),
                        Style::default().fg(Color::Yellow),
                    )
                })
                .collect();
            text_lines.push(Line::from(action_spans));
        }

        let header =
            Paragraph::new(Text::from(text_lines)).block(Block::default().borders(Borders::BOTTOM));
        frame.render_widget(header, area);
    }
}

pub struct EntityDetailRenderer;

impl PatternRenderer for EntityDetailRenderer {
    fn pattern_name(&self) -> &str {
        "entity-detail"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        ctx: &mut RenderContext<'_>,
    ) {
        let entity = get_string_or(props, "entity", "Unknown");
        let entity_id = get_string_or(props, "entityId", "");
        let field_names = get_string_array(props, "fields");
        let items = ctx.entity_data(&entity).unwrap_or(&[]);

        let item = items.iter().find(|i| {
            get_entity_field(i, "id")
                .and_then(|v| v.as_str().map(|s| s == entity_id))
                .unwrap_or(false)
        });

        if let Some(data) = item {
            let lines: Vec<Line> = field_names
                .iter()
                .filter_map(|field| {
                    get_entity_field(data, field).map(|value| {
                        Line::from(vec![
                            Span::styled(
                                format!("{}: ", humanize_field_name(field)),
                                Style::default().add_modifier(Modifier::BOLD),
                            ),
                            Span::raw(format_value(&value)),
                        ])
                    })
                })
                .collect();

            let detail = Paragraph::new(Text::from(lines)).block(
                Block::default()
                    .title(format!("{} Detail", entity))
                    .borders(Borders::ALL),
            );
            frame.render_widget(detail, area);
        } else {
            frame.render_widget(
                Paragraph::new(format!("Entity not found: {}", entity_id)),
                area,
            );
        }
    }
}

pub struct FormSectionRenderer;

impl PatternRenderer for FormSectionRenderer {
    fn pattern_name(&self) -> &str {
        "form-section"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        ctx: &mut RenderContext<'_>,
    ) {
        let entity = get_string_or(props, "entity", "Unknown");
        let fields = get_fields(props, "fields");

        let mut lines = vec![Line::from(Span::styled(
            format!("{} Form", entity),
            Style::default().add_modifier(Modifier::BOLD),
        ))];

        for field in &fields {
            let value = ctx
                .form_data()
                .get(&field.name)
                .cloned()
                .unwrap_or_default();
            let label = if field.required {
                format!("{}*: ", field.label)
            } else {
                format!("{}: ", field.label)
            };
            lines.push(Line::from(vec![
                Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(value),
            ]));
        }

        let form = Paragraph::new(Text::from(lines)).block(Block::default().borders(Borders::ALL));
        frame.render_widget(form, area);
    }
}

pub struct StatCardRenderer;

impl PatternRenderer for StatCardRenderer {
    fn pattern_name(&self) -> &str {
        "stat-card"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let title = get_string_or(props, "title", "Stat");
        let value = get_string_or(props, "value", "-");
        let subtitle = get_string(props, "subtitle");

        let mut lines = vec![
            Line::from(Span::styled(title, Style::default().fg(Color::Gray))),
            Line::from(Span::styled(
                value,
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )),
        ];
        if let Some(sub) = subtitle {
            lines.push(Line::from(Span::styled(
                sub,
                Style::default().fg(Color::Gray),
            )));
        }

        let card = Paragraph::new(Text::from(lines)).block(Block::default().borders(Borders::ALL));
        frame.render_widget(card, area);
    }
}

pub struct MessageRenderer;

impl PatternRenderer for MessageRenderer {
    fn pattern_name(&self) -> &str {
        "message"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let message = get_string_or(props, "message", "");
        let style = if get_bool_or(props, "error", false) {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::Green)
        };
        let paragraph = Paragraph::new(message)
            .style(style)
            .wrap(Wrap { trim: true });
        frame.render_widget(paragraph, area);
    }
}

pub struct LoadingStateRenderer;

impl PatternRenderer for LoadingStateRenderer {
    fn pattern_name(&self) -> &str {
        "loading-state"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let message = get_string_or(props, "message", "Loading...");
        frame.render_widget(Paragraph::new(message).alignment(Alignment::Center), area);
    }
}

pub struct EmptyStateRenderer;

impl PatternRenderer for EmptyStateRenderer {
    fn pattern_name(&self) -> &str {
        "empty-state"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let title = get_string_or(props, "title", "Nothing here");
        let message = get_string_or(props, "message", "No data available.");
        let text = Text::from(vec![
            Line::from(Span::styled(
                title,
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(message),
        ]);
        frame.render_widget(Paragraph::new(text).alignment(Alignment::Center), area);
    }
}

pub struct ErrorStateRenderer;

impl PatternRenderer for ErrorStateRenderer {
    fn pattern_name(&self) -> &str {
        "error-state"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let title = get_string_or(props, "title", "Something went wrong");
        let message = get_string_or(props, "message", "An error occurred");
        let text = Text::from(vec![
            Line::from(Span::styled(
                title,
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(message, Style::default().fg(Color::Red))),
        ]);
        frame.render_widget(Paragraph::new(text).alignment(Alignment::Center), area);
    }
}

/// Renderer for the `button` pattern.
pub struct ButtonRenderer;

impl PatternRenderer for ButtonRenderer {
    fn pattern_name(&self) -> &str {
        "button"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let label = get_string_or(props, "label", "Button");
        let text = Text::from(Line::from(vec![
            Span::styled("[ ", Style::default().fg(Color::DarkGray)),
            Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(" ]", Style::default().fg(Color::DarkGray)),
        ]));
        frame.render_widget(
            Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
            ),
            area,
        );
    }
}

/// This renderer's id in the declared unsupported-pattern error.
pub const RENDERER_ID: &str = "rust-tui";

/// The answer for a pattern this target does not implement: the declared
/// unsupported-pattern error, never a placeholder or a substitute render.
pub struct UnsupportedPatternRenderer;

/// Logs the first occurrence per pattern: the renderer draws every frame, so
/// repeats leave the log, never the screen.
fn unsupported_pattern_message(pattern: &str) -> String {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let pattern = if pattern.is_empty() {
        "(no type)"
    } else {
        pattern
    };
    let message = format!(
        "pattern `{pattern}` is not supported by renderer {RENDERER_ID} {}",
        env!("CARGO_PKG_VERSION")
    );
    let first = SEEN
        .get_or_init(Default::default)
        .lock()
        .map(|mut seen| seen.insert(pattern.to_string()))
        .unwrap_or(true);
    if first {
        tracing::warn!(code = "ORB_PATTERN_UNSUPPORTED_BY_RENDERER", "{message}");
    }
    message
}

impl PatternRenderer for UnsupportedPatternRenderer {
    fn pattern_name(&self) -> &str {
        "*"
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let message = unsupported_pattern_message(&get_string_or(props, "type", ""));
        frame.render_widget(
            Paragraph::new(Text::from(Line::from(Span::styled(
                message,
                Style::default().fg(Color::Red),
            )))),
            area,
        );
    }
}

#[cfg(test)]
mod presence_tests {
    use super::boxes_of_rows;

    #[test]
    fn a_trait_is_on_screen_only_while_a_drawn_row_is_inside_the_visible_rows() {
        let painted = vec![("Top".to_string(), 0, 5), ("Bottom".to_string(), 5, 10), ("Split".to_string(), 3, 8)];
        assert_eq!(boxes_of_rows(&painted, 0, 5), vec![("Top", true), ("Bottom", false), ("Split", true)]);
        assert_eq!(boxes_of_rows(&painted, 5, 5), vec![("Top", false), ("Bottom", true), ("Split", true)]);
        assert_eq!(boxes_of_rows(&[("Empty".to_string(), 2, 2)], 0, 5), vec![("Empty", false)], "a trait that drew no rows shows nothing");
    }
}
