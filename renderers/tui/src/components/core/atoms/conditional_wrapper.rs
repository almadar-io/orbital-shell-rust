//! Terminal renderer for the `conditional-wrapper` pattern: the kernel answers its condition (EXEC-RENDER-10).

use crate::{PatternRenderer, TuiChildTarget};
use orbital_core::client::helpers::*;
use orbital_core::client::recurse::child_patterns;
use orbital_core::evaluator::form_outcomes::form_outcomes;
use orbital_core::{Value, ValueMap};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::Frame;

/// Renderer for the `conditional-wrapper` pattern.
pub struct ConditionalWrapperRenderer;

impl ConditionalWrapperRenderer {
    const NAME: &str = "conditional-wrapper";
}

fn condition_holds(condition: &Value, context: Option<&Value>) -> Result<bool, String> {
    let context = context.ok_or("no `context` is declared")?;
    let condition = serde_json::to_value(condition).map_err(|e| e.to_string())?;
    let rules = serde_json::from_value(serde_json::json!({ "conditions": { "it": condition } }))
        .map_err(|e| e.to_string())?;
    let values = serde_json::to_value(context)
        .and_then(serde_json::from_value)
        .map_err(|e| e.to_string())?;
    let outcomes = form_outcomes(&rules, &values).map_err(|e| e.to_string())?;
    Ok(!outcomes.unmet.iter().any(|name| name == "it"))
}

fn nodes_of(node: &Value, trait_content: &ValueMap) -> Vec<(Value, Option<String>)> {
    let list = if node.as_boxed_list().is_some() {
        node.clone()
    } else {
        Value::array(vec![node.clone()])
    };
    let mut wrapped = ValueMap::default();
    wrapped.insert("children".into(), list);
    child_patterns(&Value::object(wrapped), trait_content)
}

impl PatternRenderer for ConditionalWrapperRenderer {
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
        use ratatui::style::{Color, Style};
        use ratatui::widgets::{Paragraph, Wrap};

        let fields = props.as_object();
        let prop = |key: &str| fields.and_then(|o| o.get(key)).filter(|v| !v.is_null());
        let holds = match prop("condition") {
            None => Ok(true),
            Some(condition) => condition_holds(condition, prop("context")),
        };
        let shown = match holds {
            Ok(true) => prop("children"),
            Ok(false) => prop("fallback"),
            Err(error) => {
                tracing::error!(%error, "conditional-wrapper: the condition has no verdict");
                frame.render_widget(
                    Paragraph::new(format!("conditional-wrapper: {error}"))
                        .style(Style::default().fg(Color::Red))
                        .wrap(Wrap { trim: false }),
                    area,
                );
                return;
            }
        };
        let Some(shown) = shown else {
            return;
        };
        let children = nodes_of(shown, ctx.trait_content);
        if children.is_empty() {
            return;
        }
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints(vec![Constraint::Min(1); children.len()])
            .split(area);
        for ((child, child_source), child_area) in children.iter().zip(rows.iter()) {
            let previous = ctx.source_trait.clone();
            if child_source.is_some() {
                ctx.source_trait = child_source.clone();
            }
            let mut target = TuiChildTarget {
                frame: &mut *frame,
                area: *child_area,
            };
            ctx.render_one(&mut target as *mut TuiChildTarget<'_, '_> as *mut (), child);
            ctx.source_trait = previous;
        }
    }
}
