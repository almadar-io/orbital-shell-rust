//! Dioxus pattern-renderer contract.
//!
//! Mirrors `orbital-client/src/rendering/desktop.rs:42-54` (`PatternRenderer`)
//! but returns a Dioxus [`Element`] (RSX, retained VDOM) instead of painting
//! into `&mut egui::Ui` (immediate-mode).
//!
//! This contract is intentionally *separate* from the shared [`RenderContext`]
//! (which is `&mut`-heavy and egui-shaped). Dioxus renderers are pure functions
//! `props → Element`: they read entity/trait data from a read-only [`DioxusView`],
//! emit user events through an [`EventSink`] (a `Callback` the root `App` wires
//! into `ClientCore::post_control`), and recurse into children through the
//! [`DioxusPatternRegistry`] (no `ui_ptr`, no `&mut`). Nothing here touches the
//! egui substrate — the shared `RenderContext` is left byte-identical.

use crate::registry::DioxusPatternRegistry;
use dioxus::prelude::*;
use orbital_core::client::recurse::trait_ref_name;
use orbital_core::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// Event sink a Dioxus control calls to dispatch a user event back into the
/// Orbital circuit. `(event_name, payload)` — `Callback` is `Copy`, so controls
/// capture it inside `onclick: move |_| …` without cloning.
pub type EventSink = Callback<(String, Value)>;
pub type SourceSinkFactory = Callback<Option<String>, EventSink>;

/// Joins the non-empty class fragments, as the web's `cn(...)`.
/// A body's base classes merged with its `className` prop the way the web's `cn` does (tailwind-merge: a later
/// conflicting utility replaces the earlier one).
pub fn merge_class_name(base: &str, props: &Value) -> String {
    let extra = orbital_core::client::helpers::get_string_or(props, "className", "");
    cn(&[base, extra.trim()])
}

pub(crate) fn cn(parts: &[&str]) -> String {
    let joined = parts.iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(" ");
    crate::tw_merge::tw_merge(&joined)
}

pub type NavigationSink = Callback<String>;

#[derive(Clone, Copy, PartialEq)]
pub enum DockCommand {
    ShowPanel,
    CloseMenu,
}

#[derive(Clone, PartialEq)]
pub struct DockContext {
    pub compact: bool,
    pub command: Callback<DockCommand>,
}

/// Read-only view handed to a Dioxus renderer. Carries the immutable subset of
/// the shared `RenderContext` renderers actually need (entity cache, `@trait`
/// content, current state) plus the [`EventSink`] for dispatch. `source_trait`
/// mirrors `RenderContext::source_trait` so a button nested under `@trait.X`
/// emits with source `X`.
pub struct DioxusView<'a> {
    /// Name of the currently active trait.
    pub trait_name: &'a str,
    /// Name of the currently active orbital.
    pub orbital_name: &'a str,
    /// Name of the current state machine state.
    pub current_state: &'a str,
    /// Cached entity data returned by the server.
    pub entities: &'a HashMap<String, Vec<Arc<Value>>>,
    /// Per-trait current render output, keyed by trait name (for `@trait.X`).
    pub trait_content: &'a orbital_core::ValueMap,
    /// The trait that authored the content currently being rendered — the source
    /// of any event a control here dispatches.
    pub source_trait: Option<String>,
    /// Event sink wired by the root `App` into `ClientCore::post_control`, which posts the control to the kernel's port.
    pub sink: Option<EventSink>,
    pub source_sink: SourceSinkFactory,
    pub navigate: Option<NavigationSink>,
    pub dock: Option<DockContext>,
    pub viewport_width: Option<f64>,
    /// The kernel's `canvasTheme`, handed to every Rust-drawn scene (`None` without a kernel).
    pub canvas_theme: Option<serde_json::Value>,
    pub theme_mode: Option<orbital_core::ThemeMode>,
    pub toggle_theme: Option<Callback<()>>,
}

/// A named UI pattern rendered to a Dioxus subtree.
impl<'a> DioxusView<'a> {
    /// This view for content `source` rendered, dispatching through `sink` (bound to it).
    pub fn for_source(&self, source: Option<String>, sink: EventSink) -> DioxusView<'a> {
        DioxusView {
            trait_name: self.trait_name,
            orbital_name: self.orbital_name,
            current_state: self.current_state,
            entities: self.entities,
            trait_content: self.trait_content,
            source_trait: source,
            sink: Some(sink),
            source_sink: self.source_sink,
            navigate: self.navigate,
            dock: self.dock.clone(),
            viewport_width: self.viewport_width,
            canvas_theme: self.canvas_theme.clone(),
            theme_mode: self.theme_mode,
            toggle_theme: self.toggle_theme,
        }
    }

    pub fn for_trait_source(&self, source: String) -> DioxusView<'a> {
        let sink = self.source_sink.call(Some(source.clone()));
        self.for_source(Some(source), sink)
    }

    pub fn render_child(
        &self,
        registry: &DioxusPatternRegistry,
        child: &Value,
        source: Option<&str>,
    ) -> Element {
        if orbital_core::client::helpers::is_empty_layout_node(child) {
            return rsx! {};
        }
        match source {
            Some(source) => {
                registry.render_spec(child, None, &self.for_trait_source(source.to_string()))
            }
            None => registry.render_spec(child, None, self),
        }
    }

    pub fn render_node(&self, registry: &DioxusPatternRegistry, node: &Value) -> Element {
        if let Some(items) = node.as_list() {
            return rsx! {
                for item in items.iter() {
                    {self.render_node(registry, &item)}
                }
            };
        }
        match node {
            Value::String(text) => {
                if let Some(source) = trait_ref_name(text) {
                    if let Some(content) = self.trait_content.get(&source) {
                        // Keyed by the trait (the web's `TraitFrame` key): another trait's embed mounts afresh.
                        rsx! {
                            for source in std::iter::once(source) {
                                Fragment { key: "{source}", {registry.render_spec(content, None, &self.for_trait_source(source.clone()))} }
                            }
                        }
                    } else {
                        rsx! {}
                    }
                } else {
                    rsx! { "{text}" }
                }
            }
            Value::Object(_) if orbital_core::client::helpers::is_empty_layout_node(node) => rsx! {},
            Value::Object(_) => registry.render_spec(node, None, self),
            _ => rsx! {},
        }
    }

    pub fn to_owned(&self) -> OwnedDioxusView {
        OwnedDioxusView {
            trait_name: self.trait_name.to_string(),
            orbital_name: self.orbital_name.to_string(),
            current_state: self.current_state.to_string(),
            entities: self.entities.clone(),
            trait_content: self.trait_content.clone(),
            source_trait: self.source_trait.clone(),
            sink: self.sink,
            source_sink: self.source_sink,
            navigate: self.navigate,
            dock: self.dock.clone(),
            viewport_width: self.viewport_width,
            canvas_theme: self.canvas_theme.clone(),
            theme_mode: self.theme_mode,
            toggle_theme: self.toggle_theme,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct OwnedDioxusView {
    pub trait_name: String,
    pub orbital_name: String,
    pub current_state: String,
    pub entities: HashMap<String, Vec<Arc<Value>>>,
    pub trait_content: orbital_core::ValueMap,
    pub source_trait: Option<String>,
    pub sink: Option<EventSink>,
    pub source_sink: SourceSinkFactory,
    pub navigate: Option<NavigationSink>,
    pub dock: Option<DockContext>,
    pub viewport_width: Option<f64>,
    pub canvas_theme: Option<serde_json::Value>,
    pub theme_mode: Option<orbital_core::ThemeMode>,
    pub toggle_theme: Option<Callback<()>>,
}

impl OwnedDioxusView {
    pub fn as_view(&self) -> DioxusView<'_> {
        DioxusView {
            trait_name: &self.trait_name,
            orbital_name: &self.orbital_name,
            current_state: &self.current_state,
            entities: &self.entities,
            trait_content: &self.trait_content,
            source_trait: self.source_trait.clone(),
            sink: self.sink,
            source_sink: self.source_sink,
            navigate: self.navigate,
            dock: self.dock.clone(),
            viewport_width: self.viewport_width,
            canvas_theme: self.canvas_theme.clone(),
            theme_mode: self.theme_mode,
            toggle_theme: self.toggle_theme,
        }
    }
}

pub trait DioxusPatternRenderer: Send + Sync {
    /// The pattern this renderer handles (e.g. "button").
    fn pattern_name(&self) -> &str;

    /// Render the pattern to a Dioxus subtree. `registry` is passed so container
    /// renderers (`stack`, grids) can recurse into their `children` by calling
    /// [`DioxusPatternRegistry::render_spec`]; leaf renderers ignore it.
    fn render(
        &self,
        props: &Value,
        entity: Option<&Value>,
        view: &DioxusView<'_>,
        registry: &DioxusPatternRegistry,
    ) -> Element;
}

#[cfg(test)]
mod tests {
    use super::{DioxusPatternRenderer, DioxusView};
    use crate::registry::DioxusPatternRegistry;
    use dioxus::prelude::*;
    use dioxus_core::{Mutations, ScopeId, VirtualDom};
    use orbital_core::{Value, ValueMap};
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    thread_local! {
        static EMBEDDED: RefCell<String> = const { RefCell::new(String::new()) };
        static CREATED: Cell<u32> = const { Cell::new(0) };
    }

    #[component]
    fn Probe() -> Element {
        use_hook(|| CREATED.with(|c| c.set(c.get() + 1)));
        rsx! { "probe" }
    }

    struct ProbeRenderer;
    impl DioxusPatternRenderer for ProbeRenderer {
        fn pattern_name(&self) -> &str {
            "probe"
        }
        fn render(&self, _: &Value, _: Option<&Value>, _: &DioxusView<'_>, _: &DioxusPatternRegistry) -> Element {
            rsx! { Probe {} }
        }
    }

    fn embed_app() -> Element {
        let embedded = EMBEDDED.with(|e| e.borrow().clone());
        let entities = HashMap::new();
        let mut trait_content = ValueMap::new();
        for name in ["LibraryPageSurface", "PrepPageSurface"] {
            trait_content.insert(name.into(), orbital_core::json_value::from_json_value(&serde_json::json!({ "type": "probe" })).unwrap());
        }
        let sink = Callback::new(|_| {});
        let view = DioxusView {
            trait_name: "Page",
            orbital_name: "Page",
            current_state: "idle",
            entities: &entities,
            trait_content: &trait_content,
            source_trait: None,
            sink: Some(sink),
            source_sink: Callback::new(move |_| sink),
            navigate: None,
            dock: None,
            viewport_width: None,
            canvas_theme: None,
            theme_mode: None,
            toggle_theme: None,
        };
        let mut registry = DioxusPatternRegistry::new();
        registry.register(Box::new(ProbeRenderer));
        view.render_node(&registry, &Value::String(format!("@trait.{embedded}").into()))
    }

    fn created_after(embeds: &[&str]) -> u32 {
        CREATED.with(|c| c.set(0));
        EMBEDDED.with(|e| *e.borrow_mut() = embeds[0].to_string());
        let mut dom = VirtualDom::new(embed_app);
        dom.rebuild(&mut Mutations::default());
        for embed in &embeds[1..] {
            EMBEDDED.with(|e| *e.borrow_mut() = embed.to_string());
            dom.mark_dirty(ScopeId::APP);
            dom.render_immediate(&mut Mutations::default());
        }
        CREATED.with(Cell::get)
    }

    /// G-ORBITAL-SHELL-RUST-069: an `@trait.X` embed of another trait mounts afresh (the web's `TraitFrame` key).
    #[test]
    fn an_embed_of_another_trait_mounts_afresh() {
        assert_eq!(created_after(&["LibraryPageSurface", "PrepPageSurface"]), 2);
    }

    #[test]
    fn control_an_embed_of_the_same_trait_keeps_its_subtree() {
        assert_eq!(created_after(&["LibraryPageSurface", "LibraryPageSurface"]), 1);
    }
}
