//! Terminal renderer for the `machine-panel` pattern: the recorded transitions, one hop per line.

use crate::PatternRenderer;
use orbital_core::client::helpers::*;
use orbital_core::Value;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

/// Renderer for the `machine-panel` pattern.
pub struct MachinePanelRenderer;

impl MachinePanelRenderer {
    const NAME: &str = "machine-panel";
}

impl PatternRenderer for MachinePanelRenderer {
    fn pattern_name(&self) -> &str {
        Self::NAME
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        _ctx: &mut RenderContext<'_>,
    ) {
        let lines: Vec<Line> = get_array(props, "transitions")
            .iter()
            .map(|hop| {
                let event = get_string_or(hop, "event", "tick");
                Line::from(format!(
                    "{}: {} -> {} on {}",
                    get_string_or(hop, "traitName", ""),
                    get_string_or(hop, "from", ""),
                    get_string_or(hop, "to", ""),
                    event
                ))
            })
            .collect();
        frame.render_widget(
            Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title("machine")),
            area,
        );
    }
}
