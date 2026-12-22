//! Registry mapping pattern names to Dioxus renderers.
//!
//! Mirrors `orbital-client/src/rendering/desktop.rs:60-121`: replace-by-name on
//! register. A pattern with no renderer gets the declared unsupported-pattern
//! error, never a placeholder.

use crate::renderer::{DioxusPatternRenderer, DioxusView};
use dioxus::prelude::*;
use orbital_core::Value;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) fn entry_props(spec: &Value) -> Option<Value> {
    let fields = spec.as_object()?;
    if !fields.contains_key("enter") && !fields.contains_key("enterDelay") {
        return None;
    }
    let mut props = fields.clone();
    props.shift_remove("enter");
    props.shift_remove("enterDelay");
    if let Some(animation @ ("fade" | "rise" | "scale" | "slide")) =
        fields.get("enter").and_then(Value::as_str)
    {
        let mut class = fields
            .get("className")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !class.is_empty() {
            class.push(' ');
        }
        class.push_str("almadar-enter-");
        class.push_str(animation);
        if let Some(delay @ 1..=8) = fields.get("enterDelay").and_then(Value::as_int) {
            class.push_str(&format!(" almadar-enter-delay-{delay}"));
        }
        props.insert("className".into(), Value::String(class.into()));
    }
    Some(Value::Object(props.into()))
}

/// This renderer's id in the declared unsupported-pattern error.
pub const RENDERER_ID: &str = "rust-dioxus";

/// The error code a pattern this renderer lacks carries.
pub const CODE_PATTERN_UNSUPPORTED: &str = "ORB_PATTERN_UNSUPPORTED_BY_RENDERER";

/// Scene patterns whose full shared contract this renderer has not yet proven (G-ORB-238): they paint, and the
/// desktop's coverage answer reports them as incomplete.
pub const STUBBED_PATTERNS: &[&str] = &["pattern-tile", "svg-connection", "svg-flow", "svg-node", "svg-pulse"];

/// Logs the first occurrence per pattern: the client renders every frame, so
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
        tracing::warn!(code = CODE_PATTERN_UNSUPPORTED, "{message}");
    }
    message
}

/// The answer for a pattern this client does not implement.
struct UnsupportedDioxusRenderer;

impl DioxusPatternRenderer for UnsupportedDioxusRenderer {
    fn pattern_name(&self) -> &str {
        "*"
    }

    fn render(
        &self,
        props: &Value,
        _entity: Option<&Value>,
        _view: &DioxusView<'_>,
        _registry: &DioxusPatternRegistry,
    ) -> Element {
        let t = props
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let message = unsupported_pattern_message(t);
        rsx! {
            div {
                class: "almadar-unsupported-pattern",
                role: "alert",
                "data-code": CODE_PATTERN_UNSUPPORTED,
                "{message}"
            }
        }
    }
}

/// Registry mapping pattern names to their Dioxus renderers.
#[derive(Clone)]
pub struct DioxusPatternRegistry {
    renderers: Arc<HashMap<String, Arc<dyn DioxusPatternRenderer>>>,
    fallback: Arc<dyn DioxusPatternRenderer>,
}

impl PartialEq for DioxusPatternRegistry {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.renderers, &other.renderers)
            && Arc::ptr_eq(&self.fallback, &other.fallback)
    }
}

impl DioxusPatternRegistry {
    /// Create a registry. Phase 0: the unsupported-pattern answer only. Phase 1+ registers the
    /// generated `components::<target>::register::register_dioxus` sets and the
    /// hand-authored overrides (last, so they win by name).
    pub fn new() -> Self {
        Self {
            renderers: Arc::new(HashMap::new()),
            fallback: Arc::new(UnsupportedDioxusRenderer),
        }
    }

    /// Register a renderer, replacing any existing renderer for the same pattern.
    pub fn register(&mut self, renderer: Box<dyn DioxusPatternRenderer>) {
        let name = renderer.pattern_name().to_string();
        Arc::make_mut(&mut self.renderers).insert(name, Arc::from(renderer));
    }

    pub fn register_unique(&mut self, renderer: Box<dyn DioxusPatternRenderer>) {
        let name = renderer.pattern_name().to_string();
        assert!(
            !self.renderers.contains_key(&name),
            "duplicate Dioxus pattern renderer: {name}"
        );
        self.register(renderer);
    }

    /// Registered paint paths, sorted; this includes incomplete research bodies.
    pub fn coverage(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.renderers.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Whether `name` has a renderer here.
    pub fn supports(&self, name: &str) -> bool {
        self.renderers.contains_key(name)
    }

    /// Whether `name` has a renderer but has not proven its full contract.
    pub fn is_partial(&self, name: &str) -> bool {
        self.supports(name) && STUBBED_PATTERNS.contains(&name)
    }

    /// Whether `name` is complete enough for production render-probe coverage.
    pub fn is_complete(&self, name: &str) -> bool {
        self.supports(name) && !STUBBED_PATTERNS.contains(&name)
    }

    /// The complete patterns, sorted; partial paint paths are excluded.
    pub fn complete_coverage(&self) -> Vec<&str> {
        self.coverage()
            .into_iter()
            .filter(|name| self.is_complete(name))
            .collect()
    }

    /// Whether `name` is an incomplete contract reported by the render probe.
    pub fn is_stub(&self, name: &str) -> bool {
        STUBBED_PATTERNS.contains(&name)
    }

    /// Look up a renderer by pattern name, else the unsupported-pattern answer.
    pub fn get_renderer(&self, name: &str) -> &dyn DioxusPatternRenderer {
        self.renderers
            .get(name)
            .map(|r| r.as_ref())
            .unwrap_or_else(|| self.fallback.as_ref())
    }

    /// Render one pattern spec (a render-ui node: `{ "type": "<pattern>", … }`)
    /// to a Dioxus subtree. Container renderers call this to recurse into their
    /// `children`. Two shared borrows of `self` coexist (the map lookup and the
    /// `self` passed down), which is allowed and keeps the recursion lock-free.
    /// A spec that is an ARRAY of nodes (e.g. `@config.master` holding a node
    /// list) expands element-wise — the same contract the egui `render_child`
    /// hook follows, so a slot never falls back on a list.
    pub fn render_spec(
        &self,
        spec: &Value,
        entity: Option<&Value>,
        view: &DioxusView<'_>,
    ) -> Element {
        if let Some(items) = spec.as_list() {
            return rsx! {
                for item in items.iter() {
                    {self.render_spec(&item, entity, view)}
                }
            };
        }
        let name = spec
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let renderer = self
            .renderers
            .get(name)
            .map(|r| r.as_ref())
            .unwrap_or_else(|| self.fallback.as_ref());
        match entry_props(spec) {
            Some(props) => renderer.render(&props, entity, view, self),
            None => renderer.render(spec, entity, view, self),
        }
    }
}

/// The registry this client ships: the canvas wrapper only (owner ruling 2026-12-05). Rasm pages and every scene
/// pattern draw through orbital-canvas; any other pattern gets the fallback.
pub fn default_registry() -> DioxusPatternRegistry {
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    {
        let mut registry = DioxusPatternRegistry::new();
        crate::game::register_overrides(&mut registry);
        registry
    }
    #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
    {
        DioxusPatternRegistry::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{entry_props, DioxusPatternRegistry};
    use orbital_core::Value;

    #[test]
    fn entry_props_apply_the_shared_class_and_stagger_vocabulary() {
        let spec: Value = serde_json::from_str(
            r#"{"type":"score-display","className":"accent","enter":"rise","enterDelay":3}"#,
        )
        .unwrap();
        let rendered = entry_props(&spec).unwrap();
        assert_eq!(
            rendered.get("className").and_then(Value::as_str),
            Some("accent almadar-enter-rise almadar-enter-delay-3")
        );
        assert!(rendered.get("enter").is_none());
        assert!(rendered.get("enterDelay").is_none());
    }

    #[test]
    fn entry_none_and_unpaired_delay_add_no_class() {
        for spec in [
            r#"{"type":"score-display","enter":"none","enterDelay":3}"#,
            r#"{"type":"score-display","enterDelay":3}"#,
        ] {
            let rendered = entry_props(&serde_json::from_str(spec).unwrap()).unwrap();
            assert!(rendered.get("className").is_none());
            assert!(rendered.get("enter").is_none());
            assert!(rendered.get("enterDelay").is_none());
        }
    }

    struct Named;

    impl crate::renderer::DioxusPatternRenderer for Named {
        fn pattern_name(&self) -> &str {
            "probe"
        }

        fn render(
            &self,
            _props: &Value,
            _entity: Option<&Value>,
            _view: &crate::renderer::DioxusView<'_>,
            _registry: &DioxusPatternRegistry,
        ) -> dioxus::prelude::Element {
            dioxus::prelude::VNode::empty()
        }
    }

    #[test]
    #[should_panic(expected = "duplicate Dioxus pattern renderer: probe")]
    fn duplicate_pattern_renderer_is_rejected() {
        let mut registry = DioxusPatternRegistry::new();
        registry.register_unique(Box::new(Named));
        registry.register_unique(Box::new(Named));
    }
}

impl Default for DioxusPatternRegistry {
    fn default() -> Self {
        Self::new()
    }
}
