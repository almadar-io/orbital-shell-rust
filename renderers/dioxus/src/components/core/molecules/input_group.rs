use crate::registry::DioxusPatternRegistry;
use crate::renderer::{DioxusPatternRenderer, DioxusView};
use dioxus::prelude::*;
use crate::renderer::{emit_event, merge_class_name, object_value};
use orbital_core::Value;

/// One suggestion the box offers: (value, label, description, badge).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Suggestion {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub badge: Option<String>,
}

/// The suggestions the program handed, in its order; an entry without a value or a label is not offered.
pub(crate) fn suggestion_rows(props: &Value) -> Vec<Suggestion> {
    let text = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    props
        .get("suggestions")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some(Suggestion {
                        value: text(row, "value")?,
                        label: text(row, "label")?,
                        description: text(row, "description"),
                        badge: text(row, "badge"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub struct InputGroupRenderer;

fn addon(value: &Value, registry: &DioxusPatternRegistry, view: &DioxusView<'_>) -> Element {
    if let Some(text) = value.as_str() {
        let mut fields = orbital_core::ValueMap::new();
        fields.insert("type".into(), Value::string("typography"));
        fields.insert("variant".into(), Value::string("small"));
        fields.insert("content".into(), Value::string(text));
        return registry.render_spec(&Value::Object(fields.into()), None, view);
    }
    if value.get("type").and_then(Value::as_str).is_some() {
        return registry.render_spec(value, None, view);
    }
    rsx! {}
}

impl DioxusPatternRenderer for InputGroupRenderer {
    fn pattern_name(&self) -> &str {
        "input-group"
    }

    fn render(
        &self,
        props: &Value,
        _entity: Option<&Value>,
        view: &DioxusView<'_>,
        registry: &DioxusPatternRegistry,
    ) -> Element {
        let Some(fields) = props.as_object() else {
            return rsx! {};
        };
        let left = fields
            .get("leftAddon")
            .filter(|value| !matches!(value, Value::Null) && value.as_str() != Some(""));
        let right = fields
            .get("rightAddon")
            .filter(|value| !matches!(value, Value::Null) && value.as_str() != Some(""));
        let mut input_fields = fields.clone();
        input_fields.insert("type".into(), Value::string("input"));
        input_fields.shift_remove("leftAddon");
        input_fields.shift_remove("rightAddon");
        input_fields.shift_remove("suggestions");
        input_fields.shift_remove("suggestionEvent");
        input_fields.shift_remove("suggestionsPlacement");
        let suggestions = suggestion_rows(props);
        let pick_event = fields.get("suggestionEvent").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let on_top = fields.get("suggestionsPlacement").and_then(Value::as_str) == Some("top");
        let list_class = if on_top { "absolute inset-x-0 bottom-full mb-1 z-30 max-h-72 overflow-y-auto rounded-container border border-border bg-card shadow-elevation-popover py-1" } else { "absolute inset-x-0 top-full mt-1 z-30 max-h-72 overflow-y-auto rounded-container border border-border bg-card shadow-elevation-popover py-1" };
        let sink = view.sink;
        let input_class = format!(
            "{} {}",
            if left.is_some() { "rounded-l-none" } else { "" },
            if right.is_some() {
                "rounded-r-none"
            } else {
                ""
            }
        );
        input_fields.insert("className".into(), Value::string(input_class));
        let input = Value::Object(input_fields.into());
        let class = merge_class_name("relative flex items-stretch", props);
        rsx! { div { class: "{class}",
            if let Some(left) = left { div { class: "flex items-center justify-center px-3 bg-muted border border-border text-foreground rounded-l-interactive border-r-0", {addon(left, registry, view)} } }
            div { class: "flex-1", {registry.render_spec(&input, None, view)} }
            if let Some(right) = right { div { class: "flex items-center justify-center px-3 bg-muted border border-border text-foreground rounded-r-interactive border-l-0", {addon(right, registry, view)} } }
            if !suggestions.is_empty() {
                ul { class: "{list_class}", role: "listbox",
                    for suggestion in suggestions {
                        li { key: "{suggestion.value}", role: "option", class: "cursor-pointer px-3 py-2 hover:bg-muted",
                            onclick: {
                                let event = pick_event.clone();
                                let payload = object_value([("value", Value::string(suggestion.value.clone())), ("label", Value::string(suggestion.label.clone()))]);
                                move |_| emit_event(sink, &event, payload.clone())
                            },
                            div { class: "flex items-center justify-between gap-2",
                                span { class: "text-sm font-medium truncate", "{suggestion.label}" }
                                if let Some(badge) = suggestion.badge.clone() { span { class: "shrink-0 rounded-full bg-muted px-2 text-xs", "{badge}" } }
                            }
                            if let Some(description) = suggestion.description.clone() { div { class: "text-xs text-muted-foreground truncate", "{description}" } }
                        }
                    }
                }
            }
        } }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: &str, label: &str) -> Value {
        object_value([("value", Value::string(value)), ("label", Value::string(label)), ("badge", Value::string("Person"))])
    }

    #[test]
    fn suggestions_are_read_in_the_programs_order() {
        let props = object_value([("suggestions", Value::Array(vec![row("person:p1", "Ana Novak"), row("client:c1", "Aria Hotels")].into()))]);
        let rows = suggestion_rows(&props);
        assert_eq!(rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["Ana Novak", "Aria Hotels"]);
        assert_eq!(rows[0].badge.as_deref(), Some("Person"));
        assert_eq!(rows[0].description, None);
    }

    #[test]
    fn a_box_without_suggestions_offers_none() {
        assert!(suggestion_rows(&object_value::<&str>([])).is_empty());
        assert!(suggestion_rows(&object_value([("suggestions", Value::Array(vec![].into()))])).is_empty(), "control: an empty list");
    }

    #[test]
    fn an_entry_missing_its_value_or_label_is_not_offered() {
        let props = object_value([(
            "suggestions",
            Value::Array(vec![object_value([("label", Value::string("No value"))]), object_value([("value", Value::string("v"))]), row("ok", "Kept")].into()),
        )]);
        assert_eq!(suggestion_rows(&props).into_iter().map(|r| r.value).collect::<Vec<_>>(), ["ok"]);
    }
}
