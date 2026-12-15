//! Terminal renderer for the `guest-view` pattern: paints the guest program's `children` inside the opener's view.

use crate::{PatternRenderer, TuiChildTarget};
use orbital_core::client::helpers::*;
use orbital_core::client::recurse::child_patterns;
use orbital_core::Value;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::Frame;

/// Renderer for the `guest-view` pattern.
pub struct GuestViewRenderer;

impl GuestViewRenderer {
    const NAME: &str = "guest-view";
}

impl PatternRenderer for GuestViewRenderer {
    fn pattern_name(&self) -> &str {
        Self::NAME
    }

    fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        props: &Value,
        _entity: Option<&Value>,
        ctx: &mut RenderContext<'_>,
    ) {
        let children = child_patterns(props, ctx.trait_content);
        if children.is_empty() {
            return;
        }
        let rows = Layout::vertical(children.iter().map(|_| Constraint::Min(1))).split(area);
        for ((child, child_source), row) in children.iter().zip(rows.iter()) {
            let previous = ctx.source_trait.clone();
            if child_source.is_some() {
                ctx.source_trait = child_source.clone();
            }
            let mut target = TuiChildTarget { frame, area: *row };
            ctx.render_one(&mut target as *mut TuiChildTarget<'_, '_> as *mut (), child);
            ctx.source_trait = previous;
        }
    }
}
