//! The offscreen capture paints the mounted app to a PNG with no window.
#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use orbital_client_dioxus::offscreen::{capture_gpu_png, capture_gpu_png_scaled, capture_png};
use orbital_client_dioxus::shell::mount_core;

fn program(main: serde_json::Value) -> String {
    serde_json::json!({
        "name": "t",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", main]] }]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }]
    })
    .to_string()
}

fn red_pixels(path: &std::path::Path) -> usize {
    let decoder = png::Decoder::new(std::fs::File::open(path).unwrap());
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    buf[..info.buffer_size()]
        .chunks_exact(4)
        .filter(|px| px[0] > 180 && px[1] < 90 && px[2] < 90 && px[3] > 0)
        .count()
}

fn blue_pixels(path: &std::path::Path) -> usize {
    let decoder = png::Decoder::new(std::fs::File::open(path).unwrap());
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    buf[..info.buffer_size()]
        .chunks_exact(4)
        .filter(|px| px[2] > 150 && px[0] < 100 && px[1] < 100 && px[3] > 0)
        .count()
}

fn capture_rgba(path: &std::path::Path) -> Vec<u8> {
    let decoder = png::Decoder::new(std::fs::File::open(path).unwrap());
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba);
    buf.truncate(info.buffer_size());
    buf
}

#[test]
fn hidden_flex_sibling_and_empty_dioxus_slots_do_not_widen_buttons() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        let empty = false;
        rsx! {
            div { class: "flex flex-col",
                div { class: "flex",
                    button { id: "direct-use", class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm", "Use" }
                }
                div { class: "flex gap-2", id: "plain-row",
                    button { id: "plain-use", class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm",
                        span { class: "inline-flex flex-1 min-w-0 items-center gap-2", span { "Use" } }
                    }
                    button { id: "plain-details", class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm", "Details" }
                }
                div { class: "flex gap-2", id: "conditional-row",
                    button { id: "conditional-use", class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm",
                        if empty { span { "busy" } }
                        span { class: "inline-flex flex-1 min-w-0 items-center gap-2",
                            if empty { span { "left" } }
                            span { "Use" }
                            if empty { span { "right" } }
                        }
                    }
                    div { id: "hidden-switch", class: "inline-flex hidden", "hidden switch" }
                    button { id: "conditional-details", class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm", "Details" }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(300, 100, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.create_head_element(
        "style",
        &[],
        &Some(include_str!("../assets/css/web-client.css").into()),
    );
    doc.resolve(0.0);
    let layout = |selector| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(id).unwrap().final_layout
    };
    let plain_use = layout("#plain-use");
    let direct_use = layout("#direct-use");
    let conditional_use = layout("#conditional-use");
    let plain_details = layout("#plain-details");
    let conditional_details = layout("#conditional-details");
    let hidden_switch = layout("#hidden-switch");
    assert!(
        (direct_use.size.width - plain_use.size.width).abs() < 1.0,
        "nested content inflated button: direct={} nested={}",
        direct_use.size.width,
        plain_use.size.width
    );
    assert!(
        (plain_use.size.width - conditional_use.size.width).abs() < 1.0,
        "empty Dioxus slots inflated button: plain={} conditional={}",
        plain_use.size.width,
        conditional_use.size.width
    );
    assert!(
        hidden_switch.size.width < 1.0,
        "hidden switch retained width {}",
        hidden_switch.size.width
    );
    assert!(
        (plain_details.location.x - conditional_details.location.x).abs() < 1.0,
        "second button shifted: plain={} conditional={}",
        plain_details.location.x,
        conditional_details.location.x
    );
}

#[test]
fn pointer_events_none_overlay_passes_touch_to_checkbox_button() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { style: "position:relative;width:80px;height:80px",
                button { id: "checkbox", role: "checkbox", style: "position:absolute;left:0;top:0;width:40px;height:40px" }
                input { id: "bubble", r#type: "checkbox", style: "position:absolute;left:0;top:0;width:40px;height:40px;pointer-events:none;opacity:0" }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(80, 80, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.resolve(0.0);
    let button = doc.query_selector("#checkbox").unwrap().unwrap();
    let bubble = doc.query_selector("#bubble").unwrap().unwrap();
    let hit = doc.hit(20.0, 20.0).unwrap().node_id;
    assert_eq!(
        hit, button,
        "hidden input {bubble} stole checkbox tap: hit {hit}"
    );
}

#[test]
fn touch_action_decides_which_axes_a_touch_may_pan() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { style: "width:80px",
                div { id: "auto", style: "height:20px" }
                div { id: "none", style: "height:20px;touch-action:none" }
                div { id: "pan-y", style: "height:20px;touch-action:pan-y" }
                div { style: "touch-action:none",
                    div { id: "under-none", style: "height:20px" }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig { viewport: Some(Viewport::new(80, 80, 1.0, ColorScheme::Light)), ..Default::default() },
    );
    doc.initial_build();
    doc.resolve(0.0);
    let axes = |id: &str| doc.touch_pan_axes(doc.query_selector(id).unwrap().unwrap());
    assert_eq!(axes("#auto"), (true, true), "control: touch-action auto pans both axes");
    assert_eq!(axes("#none"), (false, false), "touch-action none pans neither axis");
    assert_eq!(axes("#pan-y"), (false, true), "touch-action pan-y pans only vertically");
    assert_eq!(axes("#under-none"), (false, false), "an ancestor's touch-action none holds for its children");
}

#[test]
fn a_fill_container_canvas_takes_every_touch_like_the_web_canvas() {
    orbital_client_dioxus::app::CSS_TEXT.with(|css| *css.borrow_mut() = orbital_client_dioxus::styles::stylesheets());
    mount_core(&fill_canvas_then_sidebar(false)).unwrap();
    let on_canvas = orbital_client_dioxus::offscreen::touch_pan_axes_at(80, 400, 40.0, 200.0).unwrap();
    assert_eq!(on_canvas, (false, false), "a swipe on the canvas reaches the scene, as touch-action none on the web");
    mount_core(&program(serde_json::json!({ "type": "typography", "content": "a" }))).unwrap();
    let without_canvas = orbital_client_dioxus::offscreen::touch_pan_axes_at(80, 400, 40.0, 200.0).unwrap();
    assert_eq!(without_canvas, (true, true), "control: the same touch on a page with no canvas pans the page");
}

#[test]
fn gpu_paints_svg_ring_stroke_pixels() {
    let dir = std::env::temp_dir().join(format!("dioxus-svg-gpu-capture-{}", std::process::id()));
    mount_core(&program(serde_json::json!({
        "type": "svg-ring",
        "cx": 50,
        "cy": 50,
        "r": 36,
        "strokeWidth": 6,
        "color": "#ff0000",
        "width": 100,
        "height": 100
    })))
    .unwrap();
    let ring = dir.join("ring.png");
    capture_gpu_png(&ring, 400, 200).unwrap();
    mount_core(&program(serde_json::json!(null))).unwrap();
    let blank = dir.join("blank.png");
    capture_gpu_png(&blank, 400, 200).unwrap();
    let (painted, control) = (red_pixels(&ring), red_pixels(&blank));
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        painted > 100,
        "SVG ring GPU frame painted {painted} red pixels"
    );
    assert!(
        control < painted / 10,
        "blank GPU frame painted {control} red pixels"
    );
}

fn red_extent_x(path: &std::path::Path, width: usize) -> usize {
    capture_rgba(path)
        .chunks_exact(4)
        .enumerate()
        .filter(|(_, px)| px[0] > 180 && px[1] < 90 && px[2] < 90 && px[3] > 0)
        .map(|(i, _)| i % width + 1)
        .max()
        .unwrap_or(0)
}

#[test]
fn svg_ring_keeps_its_width_and_height_attributes_on_gpu() {
    let dir = std::env::temp_dir().join(format!("dioxus-svg-size-{}", std::process::id()));
    let ring = |size: u32| {
        // The shared web stylesheet makes every svg display:block (Tailwind preflight), as the host installs it.
        serde_json::json!({
            "type": "svg-ring", "cx": size / 2, "cy": size / 2, "r": size * 2 / 5, "strokeWidth": 6,
            "color": "#ff0000", "width": size, "height": size
        })
    };
    let sheets = orbital_client_dioxus::styles::stylesheets();
    mount_core(&program(ring(100))).unwrap();
    orbital_client_dioxus::app::CSS_TEXT.with(|c| *c.borrow_mut() = sheets.clone());
    let small = dir.join("small.png");
    capture_gpu_png(&small, 800, 400).unwrap();
    mount_core(&program(ring(300))).unwrap();
    orbital_client_dioxus::app::CSS_TEXT.with(|c| *c.borrow_mut() = sheets);
    let large = dir.join("large.png");
    capture_gpu_png(&large, 800, 400).unwrap();
    let (small_x, large_x) = (red_extent_x(&small, 800), red_extent_x(&large, 800));
    std::fs::remove_dir_all(&dir).ok();
    assert!(small_x > 0 && small_x <= 140, "100px ring reached x={small_x}");
    assert!(large_x > 200 && large_x <= 340, "300px ring reached x={large_x}");
}

#[test]
fn physics_canvas_paints_its_bodies_inside_the_card_on_gpu() {
    let dir = std::env::temp_dir().join(format!("dioxus-physics-gpu-{}", std::process::id()));
    orbital_client_dioxus::app::CSS_TEXT
        .with(|css| *css.borrow_mut() = orbital_client_dioxus::styles::stylesheets());
    let body = |id: &str, x: f64, y: f64| {
        serde_json::json!({
            "id": id, "x": x, "y": y, "radius": 30, "color": "#ff0000",
            "label": "", "vx": 0, "vy": 0, "fx": 0, "fy": 0
        })
    };
    let physics = |bodies: serde_json::Value| {
        serde_json::json!({
            "type": "physics-canvas", "title": "Physics", "width": 600, "height": 400,
            "bodies": bodies
        })
    };
    mount_core(&program(physics(serde_json::json!([
        body("a", 200.0, 200.0),
        body("b", 400.0, 200.0)
    ]))))
    .unwrap();
    let two = dir.join("two-bodies.png");
    capture_gpu_png(&two, 700, 500).unwrap();
    mount_core(&program(physics(serde_json::json!([])))).unwrap();
    let empty = dir.join("empty.png");
    capture_gpu_png(&empty, 700, 500).unwrap();
    let (painted, control) = (red_pixels(&two), red_pixels(&empty));
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        painted > 500,
        "physics-canvas painted {painted} red body pixels on the GPU frame"
    );
    assert_eq!(control, 0, "an empty scene painted red pixels");
}

#[test]
fn pattern_tile_canvas_mapper_paints_headless_gpu_pixels() {
    use orbital_canvas::mappers::scene;
    use orbital_canvas::Canvas;

    let registry = orbital_client_dioxus::registry::default_registry();
    assert!(registry.supports("pattern-tile"));
    assert!(registry.is_partial("pattern-tile"));
    assert_eq!(
        registry.get_renderer("pattern-tile").pattern_name(),
        "pattern-tile"
    );
    let star = scene::map_scene(
        &serde_json::json!({
            "type": "pattern-tile", "variant": "star8", "size": 120,
            "color": "#101010", "strokeWidth": 4
        }),
        None,
    )
    .unwrap()
    .packet;
    let knot = scene::map_scene(
        &serde_json::json!({
            "type": "pattern-tile", "variant": "celtic-knot", "size": 120,
            "color": "#101010", "strokeWidth": 4
        }),
        None,
    )
    .unwrap()
    .packet;
    assert!(!star.draw_commands.is_empty());
    assert!(!knot.draw_commands.is_empty());
    let mut canvas = Canvas::new_headless().expect("PatternTile GPU adapter");
    let painted = canvas
        .render_packet_to_rgba(&star)
        .expect("star8 GPU paint");
    let other = canvas
        .render_packet_to_rgba(&knot)
        .expect("celtic-knot GPU paint");
    assert_eq!(painted.len(), (star.width * star.height * 4.0) as usize);
    assert!(
        painted.chunks_exact(4).any(|pixel| pixel[3] != 0),
        "PatternTile GPU frame is blank"
    );
    assert_ne!(
        painted, other,
        "different shared variants painted identical GPU pixels"
    );
}

#[test]
fn positioned_drawer_paints_its_semantic_children_above_the_backdrop() {
    use anyrender::ImageRenderer;
    use blitz_dom::DocumentConfig;
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { style: "position:relative;display:flex;flex-direction:column;width:100%;height:100%;min-height:100vh;overflow:hidden",
                div { "Main view" }
                button { style: "position:absolute;inset:0;background:rgba(0,0,0,0.35)" }
                div { class: "drawer", style: "position:absolute;top:0;bottom:0;left:0;width:min(320px,85vw);overflow:auto;background:white",
                    button { "×" }
                    h2 { "Menu" }
                    button { "Assets" }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.resolve(0.0);
    let id = doc.query_selector(".drawer").unwrap().unwrap();
    let node = doc.get_node(id).unwrap();
    assert!(node.text_content().contains("Assets"));
    assert!(
        node.final_layout.size.width > 250.0,
        "drawer width: {}",
        node.final_layout.size.width
    );
    assert!(
        node.final_layout.size.height > 200.0,
        "drawer height: {}",
        node.final_layout.size.height
    );
    let mut renderer = anyrender_vello::VelloImageRenderer::new(400, 300);
    let mut pixels = vec![0u8; 400 * 300 * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 400, 300),
        &mut pixels,
    );
    let dark = pixels
        .chunks_exact(4)
        .enumerate()
        .filter(|(index, rgba)| {
            index % 400 < 320 && rgba[0] < 128 && rgba[1] < 128 && rgba[2] < 128
        })
        .count();
    assert!(
        dark > 100,
        "drawer semantic text failed to paint: {dark} dark pixels"
    );
}

#[test]
fn drawer_backdrop_uses_containing_block_only_when_contained() {
    use anyrender::ImageRenderer;
    use blitz_dom::DocumentConfig;
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { style: "position:relative;left:40px;top:30px;width:200px;height:160px;overflow:hidden",
                div { id: "contained-backdrop", class: "fixed inset-0 z-40 almadar-drawer-overlay-contained", style: "background:#ff0000" }
                div { id: "viewport-backdrop", class: "fixed inset-0 z-40 almadar-drawer-overlay-viewport", style: "background:#000000",
                    div { id: "nested-fixed", class: "fixed", style: "top:0;right:0;width:20px;height:20px;z-index:70;background:#0000ff" }
                }
            }
            div { style: "height:1000px" }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(500, 400, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    for stylesheet in orbital_client_dioxus::styles::stylesheets() {
        doc.add_user_agent_stylesheet(&stylesheet);
    }
    doc.initial_build();
    doc.resolve(0.0);
    let layout = |selector| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(id).unwrap().final_layout
    };
    let contained = layout("#contained-backdrop");
    let viewport = layout("#viewport-backdrop");
    assert!(
        (contained.size.width - 200.0).abs() < 1.0,
        "contained width: {}",
        contained.size.width
    );
    assert!(
        (contained.size.height - 160.0).abs() < 1.0,
        "contained height: {}",
        contained.size.height
    );
    assert!(
        (viewport.size.width - 500.0).abs() < 1.0,
        "viewport width: {}",
        viewport.size.width
    );
    assert!(
        (viewport.size.height - 400.0).abs() < 1.0,
        "viewport height: {}",
        viewport.size.height
    );
    assert!(
        viewport.location.x.abs() < 1.0,
        "viewport x: {}",
        viewport.location.x
    );
    assert!(
        viewport.location.y.abs() < 1.0,
        "viewport y: {}",
        viewport.location.y
    );
    let viewport_id = doc.query_selector("#viewport-backdrop").unwrap().unwrap();
    assert_eq!(doc.hit(450.0, 300.0).unwrap().node_id, viewport_id);
    let mut renderer = anyrender_vello_cpu::VelloCpuImageRenderer::new(500, 400);
    let mut pixels = vec![0u8; 500 * 400 * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 500, 400),
        &mut pixels,
    );
    let outside_parent = &pixels[(300 * 500 + 450) * 4..(300 * 500 + 451) * 4];
    assert!(
        outside_parent[0] < 32 && outside_parent[1] < 32 && outside_parent[2] < 32,
        "viewport backdrop was clipped by its ancestor: {outside_parent:?}"
    );
    let nested_id = doc.query_selector("#nested-fixed").unwrap().unwrap();
    assert_eq!(doc.hit(490.0, 10.0).unwrap().node_id, nested_id);
    doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y: 200.0 });
    assert_eq!(doc.hit(450.0, 500.0).unwrap().node_id, viewport_id);
    assert_eq!(doc.hit(490.0, 210.0).unwrap().node_id, nested_id);
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 500, 400),
        &mut pixels,
    );
    let scrolled_backdrop = &pixels[(300 * 500 + 450) * 4..(300 * 500 + 451) * 4];
    assert!(
        scrolled_backdrop[0] < 32 && scrolled_backdrop[1] < 32 && scrolled_backdrop[2] < 32,
        "viewport backdrop moved during scroll: {scrolled_backdrop:?}"
    );
    let scrolled_nested = &pixels[(10 * 500 + 490) * 4..(10 * 500 + 491) * 4];
    assert!(
        scrolled_nested[0] < 32 && scrolled_nested[1] < 32 && scrolled_nested[2] > 200,
        "nested fixed child moved or clipped during scroll: {scrolled_nested:?}"
    );
}

#[test]
fn live_document_replaces_text_after_signal_change() {
    use anyrender::ImageRenderer;
    use blitz_dom::{Document as _, DocumentConfig};
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    thread_local! {
        static TEXT: std::cell::RefCell<Option<Signal<String>>> = const { std::cell::RefCell::new(None) };
    }

    fn app() -> Element {
        let text = use_signal(|| "No tasks yet".to_string());
        TEXT.with(|cell| *cell.borrow_mut() = Some(text));
        let current = text.read().clone();
        rsx! { div { "{current}" } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(400, 100, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet("div { display: block; color: black; font-size: 20px; }");
    doc.initial_build();
    doc.resolve(0.0);
    let html_id = doc.root_node().children[0];
    assert!(doc
        .get_node(html_id)
        .unwrap()
        .text_content()
        .contains("No tasks yet"));
    let mut renderer = anyrender_vello_cpu::VelloCpuImageRenderer::new(400, 100);
    let mut before = vec![0u8; 400 * 100 * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 400, 100),
        &mut before,
    );
    assert!(before.iter().any(|v| *v != 0), "initial text did not paint");

    TEXT.with(|cell| cell.borrow_mut().as_mut().unwrap().set("Tasks".to_string()));
    assert!(doc.poll(None));
    doc.resolve(0.0);
    let text = doc.get_node(html_id).unwrap().text_content();
    assert!(text.contains("Tasks"), "{text}");
    assert!(!text.contains("No tasks yet"), "{text}");
    let mut after = vec![0u8; 400 * 100 * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 400, 100),
        &mut after,
    );
    assert!(before != after, "text changed in DOM but not in paint");
}

#[test]
fn native_css_keyframes_change_computed_opacity_over_time() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! { div { class: "animated", "Animated" } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(200, 100, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(
        ".animated { display: block; width: 100px; height: 80px; background: black; animation: entry-opacity 1s linear both; } \
         @keyframes entry-opacity { from { opacity: 0; } to { opacity: 1; } }",
    );
    doc.initial_build();
    let node_id = doc.query_selector(".animated").unwrap().unwrap();
    let opacity = |doc: &DioxusDocument| {
        doc.get_node(node_id)
            .unwrap()
            .primary_styles()
            .unwrap()
            .get_effects()
            .opacity
    };

    doc.resolve(0.0);
    let beginning = opacity(&doc);
    assert!(
        doc.is_animating(),
        "running CSS keyframes must request redraws"
    );
    doc.resolve(0.5);
    let middle = opacity(&doc);
    doc.resolve(1.0);
    let end = opacity(&doc);
    assert!(beginning < 0.1, "initial opacity: {beginning}");
    assert!(middle > 0.35 && middle < 0.65, "midpoint opacity: {middle}");
    assert!(end > 0.9, "final opacity: {end}");
}

#[test]
fn native_reduced_motion_root_collapses_html_keyframes() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! { div { "data-reduced-motion": "true", div { class: "animated", "Animated" } } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(200, 100, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(include_str!("../assets/css/almadar.css"));
    doc.add_user_agent_stylesheet(
        ".animated { animation: entry-opacity 1s linear both; } \
         @keyframes entry-opacity { from { opacity: 0; } to { opacity: 1; } }",
    );
    doc.initial_build();
    doc.resolve(0.0);
    doc.resolve(0.5);
    let node_id = doc.query_selector(".animated").unwrap().unwrap();
    let opacity = doc
        .get_node(node_id)
        .unwrap()
        .primary_styles()
        .unwrap()
        .get_effects()
        .opacity;
    assert!(opacity > 0.9, "reduced-motion opacity: {opacity}");
}

#[test]
fn native_css_keyframes_change_gpu_pixels_over_time() {
    use anyrender::ImageRenderer;
    use blitz_dom::DocumentConfig;
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! { div { class: "animated", span { class: "tile" } } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(160, 100, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(
        ".animated { display: block; width: 100px; height: 80px; animation: entry-opacity 1s linear both; } \
         .tile { display: block; width: 100px; height: 80px; background: black; } \
         @keyframes entry-opacity { from { opacity: 0; } to { opacity: 1; } }",
    );
    doc.initial_build();
    let mut renderer = anyrender_vello::VelloImageRenderer::new(160, 100);
    let mut alpha_at = |time| {
        doc.resolve(time);
        let mut pixels = vec![0u8; 160 * 100 * 4];
        renderer.render(
            |painter| paint_scene(painter, &doc, 1.0, 160, 100),
            &mut pixels,
        );
        pixels
            .chunks_exact(4)
            .map(|pixel| u64::from(pixel[3]))
            .sum::<u64>()
    };
    let beginning = alpha_at(0.0);
    let middle = alpha_at(0.5);
    let end = alpha_at(1.0);
    assert!(
        beginning < middle,
        "GPU opacity did not rise: {beginning}, {middle}, {end}"
    );
    assert!(
        middle < end,
        "GPU opacity did not finish: {beginning}, {middle}, {end}"
    );
}

#[test]
fn native_css_keyframes_fade_the_elements_own_background_on_gpu() {
    use anyrender::ImageRenderer;
    use blitz_dom::DocumentConfig;
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! { div { class: "animated" } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(160, 100, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(
        ".animated { display: block; width: 100px; height: 80px; background: black; animation: entry-opacity 1s linear both; } \
         @keyframes entry-opacity { from { opacity: 0; } to { opacity: 1; } }",
    );
    doc.initial_build();
    let mut renderer = anyrender_vello::VelloImageRenderer::new(160, 100);
    let mut alpha_at = |time| {
        doc.resolve(time);
        let mut pixels = vec![0u8; 160 * 100 * 4];
        renderer.render(
            |painter| paint_scene(painter, &doc, 1.0, 160, 100),
            &mut pixels,
        );
        pixels
            .chunks_exact(4)
            .map(|pixel| u64::from(pixel[3]))
            .sum::<u64>()
    };
    let beginning = alpha_at(0.0);
    let middle = alpha_at(0.5);
    let end = alpha_at(1.0);
    assert!(
        beginning < middle,
        "GPU background opacity did not rise: {beginning}, {middle}, {end}"
    );
    assert!(
        middle < end,
        "GPU background opacity did not finish: {beginning}, {middle}, {end}"
    );
}

#[test]
fn native_entry_delay_uses_the_shared_theme_stylesheet() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! { div { class: "almadar-enter-fade almadar-enter-delay-3" } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(160, 100, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(&orbital_client_dioxus::styles::stylesheets()[0]);
    doc.initial_build();
    let node_id = doc.query_selector(".almadar-enter-fade").unwrap().unwrap();
    let opacity = |doc: &DioxusDocument| {
        doc.get_node(node_id)
            .unwrap()
            .primary_styles()
            .unwrap()
            .get_effects()
            .opacity
    };

    doc.resolve(0.0);
    let beginning = opacity(&doc);
    doc.resolve(0.1);
    let delayed = opacity(&doc);
    doc.resolve(0.3);
    let active = opacity(&doc);
    doc.resolve(0.5);
    let end = opacity(&doc);
    assert!(beginning < 0.1, "entry initial opacity: {beginning}");
    assert!(delayed < 0.1, "entry stagger delay did not hold: {delayed}");
    assert!(
        active > delayed,
        "entry did not progress: {delayed}, {active}"
    );
    assert!(end > 0.9, "entry did not finish: {end}");
}

#[test]
fn graph_view_paints_its_surface_and_nodes_on_gpu() {
    let dir = std::env::temp_dir().join(format!("dioxus-graph-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ink = |path: &std::path::Path| {
        let px = capture_rgba(path);
        let bg = [px[0], px[1], px[2]];
        px.chunks_exact(4)
            .filter(|p| {
                (p[0] as i32 - bg[0] as i32).abs()
                    + (p[1] as i32 - bg[1] as i32).abs()
                    + (p[2] as i32 - bg[2] as i32).abs()
                    > 30
            })
            .count()
    };
    orbital_client_dioxus::app::CSS_TEXT
        .with(|css| *css.borrow_mut() = orbital_client_dioxus::styles::stylesheets());
    let graph = dir.join("graph.png");
    mount_core(&program(serde_json::json!({
        "type": "graph-view",
        "layout": "force",
        "showLabels": true,
        "zoomToFit": true,
        "nodes": [
            { "id": "a", "label": "Label", "color": "#000000", "group": "g" },
            { "id": "b", "label": "Label 2", "color": "#000000", "group": "g" }
        ],
        "edges": [{ "source": "a", "target": "b", "label": "Label", "color": "#000000" }]
    })))
    .unwrap();
    capture_gpu_png(&graph, 600, 500).unwrap();
    let empty = dir.join("empty.png");
    mount_core(&program(serde_json::Value::Null)).unwrap();
    capture_gpu_png(&empty, 600, 500).unwrap();
    let (painted, control) = (ink(&graph), ink(&empty));
    assert!(control == 0, "control: an empty page paints nothing, got {control}");
    assert!(painted > 200, "graph-view painted no nodes or labels: {painted} ink pixels");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn block_replaced_elements_keep_their_natural_size_behind_a_contents_wrapper() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { class: "flex min-h-full flex-col",
                div { class: "flex-1 min-w-0",
                    div { class: "contents",
                        svg { id: "wrapped", view_box: "0 0 100 100", width: "100", height: "100",
                            circle { cx: "50", cy: "50", r: "40" }
                        }
                    }
                    svg { id: "direct", view_box: "0 0 100 100", width: "100", height: "100",
                        circle { cx: "50", cy: "50", r: "40" }
                    }
                    div { class: "contents",
                        canvas { id: "canvas", width: "100", height: "100" }
                    }
                }
                div { class: "flex flex-1 min-w-0 flex-col",
                    div { class: "contents",
                        svg { id: "flexed", view_box: "0 0 100 100", width: "100", height: "100",
                            circle { cx: "50", cy: "50", r: "40" }
                        }
                    }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.initial_build();
    // The host adds its stylesheet after a first layout: the svg is laid out inline, then as a block.
    doc.resolve(0.0);
    doc.create_head_element(
        "style",
        &[],
        &Some(include_str!("../assets/css/web-client.css").into()),
    );
    doc.resolve(0.0);
    let size = |selector| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(id).unwrap().final_layout.size
    };
    let (direct, wrapped) = (size("#direct"), size("#wrapped"));
    assert_eq!((direct.width, direct.height), (100.0, 100.0), "control: a block svg in a block");
    assert_eq!((wrapped.width, wrapped.height), (100.0, 100.0), "a block svg behind display:contents");
    let canvas = size("#canvas");
    assert_eq!((canvas.width, canvas.height), (100.0, 100.0), "a block canvas keeps its natural size");
    let flexed = size("#flexed");
    assert_eq!((flexed.width, flexed.height), (100.0, 100.0), "a flex item svg behind display:contents");
}

#[test]
fn items_center_flex_column_behind_a_contents_wrapper_centres_its_children() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { class: "flex min-h-full flex-col",
                div { class: "contents",
                    div { class: "flex flex-col gap-4 items-center justify-center py-12 text-center",
                        div { id: "wrapped", class: "mb-4 rounded-full p-3", div { class: "w-8 h-8" } }
                    }
                }
                div { class: "flex flex-col gap-4 items-center justify-center py-12 text-center",
                    div { id: "direct", class: "mb-4 rounded-full p-3", div { class: "w-8 h-8" } }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(600, 900, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.create_head_element(
        "style",
        &[],
        &Some(include_str!("../assets/css/web-client.css").into()),
    );
    doc.resolve(0.0);
    let width = |selector| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(id).unwrap().final_layout.size.width
    };
    let direct = width("#direct");
    let wrapped = width("#wrapped");
    assert!(
        direct < 100.0,
        "control: centred pill shrinks to its content, got {direct}"
    );
    assert!(
        (wrapped - direct).abs() < 1.0,
        "display:contents wrapper stretched the centred pill: wrapped={wrapped} direct={direct}"
    );
}

#[test]
fn aspect_square_overflow_hidden_grid_items_give_their_rows_height_in_a_flex_column() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { class: "flex min-h-full flex-col",
                div { id: "clipped", class: "grid gap-3 grid-cols-3",
                    for i in 0..6 {
                        div { key: "{i}", class: "relative overflow-hidden aspect-square", div { class: "w-full h-full" } }
                    }
                }
                div { id: "visible", class: "grid gap-3 grid-cols-3",
                    for i in 0..6 {
                        div { key: "{i}", class: "relative aspect-square", div { class: "w-full h-full" } }
                    }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(312, 900, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.create_head_element(
        "style",
        &[],
        &Some(include_str!("../assets/css/web-client.css").into()),
    );
    doc.resolve(0.0);
    let height = |selector| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(id).unwrap().final_layout.size.height
    };
    let visible = height("#visible");
    let clipped = height("#clipped");
    assert!(
        visible > 190.0,
        "control: two rows of 96px squares plus a gap, got {visible}"
    );
    assert!(
        (clipped - visible).abs() <= 1.5,
        "overflow-hidden rows collapsed: clipped={clipped} visible={visible}"
    );
}

#[test]
fn tiled_hairline_grid_gradient_keeps_the_page_white_between_lines_on_gpu() {
    use anyrender::ImageRenderer;
    use blitz_dom::DocumentConfig;
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! { div { class: "grid-page" } }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(160, 160, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(
        ".grid-page { display: block; width: 160px; height: 900px; background-color: white; \
         background-image: linear-gradient(rgba(17,17,17,0.5) 1px, transparent 1px), \
         linear-gradient(90deg, rgba(17,17,17,0.5) 1px, transparent 1px); \
         background-size: 64px 64px; }",
    );
    doc.initial_build();
    doc.resolve(0.0);
    let mut renderer = anyrender_vello::VelloImageRenderer::new(160, 160);
    let mut pixels = vec![0u8; 160 * 160 * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 160, 160),
        &mut pixels,
    );
    let px = |x: usize, y: usize| pixels[(y * 160 + x) * 4];
    assert!(
        px(30, 30) > 250 && px(40, 100) > 250,
        "page between grid lines is not white: {}/{}",
        px(30, 30),
        px(40, 100)
    );
    assert!(
        px(30, 0) < 200 && px(0, 30) < 200,
        "control: the 1px grid lines must still paint: {}/{}",
        px(30, 0),
        px(0, 30)
    );
}

#[test]
fn card_title_beside_an_action_group_keeps_one_line_when_it_fits() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn row(prefix: &'static str, title: &'static str) -> Element {
        let title_id = format!("{prefix}-title");
        let row_id = format!("{prefix}-row");
        rsx! {
            div { class: "flex flex-row gap-2 justify-between items-start", id: "{row_id}", style: "width: 280px",
                div { class: "flex flex-col gap-1 items-stretch justify-start flex-1 min-w-0",
                    div { class: "flex flex-row gap-1 justify-start items-center min-w-0",
                        div { class: "min-w-0",
                            h4 { id: "{title_id}", class: "text-xl font-semibold min-w-0 line-clamp-2 break-words",
                                style: "font-weight: 800; letter-spacing: -0.03em", "{title}" }
                        }
                    }
                }
                div { class: "flex flex-row gap-1 items-stretch justify-start flex-shrink-0",
                    button { class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm", "Send" }
                    button { class: "inline-flex items-center justify-center gap-2 h-button-sm px-3 text-sm", "..." }
                }
            }
        }
    }

    fn app() -> Element {
        rsx! {
            div { class: "flex flex-col gap-4",
                {row("fits", "Glen Ridge")}
                {row("wraps", "Estuary Juniper Meridian")}
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(320, 200, 1.0, ColorScheme::Light)),
            font_ctx: Some(orbital_client_dioxus::offscreen::embedded_font_context()),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.create_head_element(
        "style",
        &[],
        &Some(include_str!("../assets/css/web-client.css").into()),
    );
    doc.resolve(0.0);
    let measure = |selector: &str| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        let node = doc.get_node(id).unwrap();
        let text = node
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();
        (
            node.final_layout.size,
            text.layout.len(),
            text.layout.width(),
        )
    };
    let (box_size, painted_lines, painted_width) = measure("#fits-title");
    let line_height = box_size.height / painted_lines.max(1) as f32;
    assert!(
        painted_lines == 1 && box_size.height < line_height * 1.5,
        "title that fits wrapped: lines={painted_lines} box={box_size:?} text_width={painted_width}"
    );
    let (wrapped_box, wrapped_lines, _) = measure("#wraps-title");
    assert!(
        wrapped_lines >= 2 && wrapped_box.height > box_size.height * 1.5,
        "control: a title that cannot fit must wrap and grow its box: lines={wrapped_lines} box={wrapped_box:?}"
    );
}

#[test]
fn mask_image_linear_gradient_fades_a_solid_fill_on_gpu() {
    use anyrender::ImageRenderer;
    use blitz_dom::DocumentConfig;
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div { class: "page",
                div { class: "swatch masked" }
                div { class: "swatch" }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(100, 200, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.add_user_agent_stylesheet(
        "html, body { margin: 0; padding: 0; background-color: white; } \
         .page { display: block; width: 100px; height: 200px; background-color: white; } \
         .swatch { display: block; width: 100px; height: 100px; background-color: rgb(255,0,0); } \
         .masked { -webkit-mask-image: linear-gradient(to right, black, transparent); \
         mask-image: linear-gradient(to right, black, transparent); }",
    );
    doc.initial_build();
    doc.resolve(0.0);
    let mut renderer = anyrender_vello::VelloImageRenderer::new(100, 200);
    let mut pixels = vec![0u8; 100 * 200 * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, 1.0, 100, 200),
        &mut pixels,
    );
    let px = |x: usize, y: usize| {
        let i = (y * 100 + x) * 4;
        (pixels[i], pixels[i + 1], pixels[i + 2])
    };
    let (left_r, left_g, _) = px(2, 50);
    assert!(
        left_r > 220 && left_g < 60,
        "masked left edge must stay red: {:?}",
        px(2, 50)
    );
    let (_, right_g, right_b) = px(97, 50);
    assert!(
        right_g > 200 && right_b > 200,
        "masked right edge must fade to the page background: {:?}",
        px(97, 50)
    );
    let (control_r, control_g, _) = px(97, 150);
    assert!(
        control_r > 220 && control_g < 60,
        "control: the unmasked swatch stays red at its right edge: {:?}",
        px(97, 150)
    );
}

#[test]
fn grid_item_percent_height_resolves_against_the_sized_row_not_the_grid() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div {
                div { id: "auto-grid", style: "display: grid; grid-template-columns: 1fr 1fr; width: 400px",
                    div { id: "auto-a", style: "height: 100%", div { style: "height: 40px" } }
                    div { id: "auto-b", style: "height: 100%", div { style: "height: 80px" } }
                }
                div { id: "tall-grid", style: "display: grid; grid-template-columns: 1fr 1fr; width: 400px; height: 300px; align-content: start",
                    div { id: "tall-a", style: "height: 100%", div { style: "height: 40px" } }
                    div { id: "tall-b", style: "height: 100%", div { style: "height: 80px" } }
                }
                div { id: "plain-grid", style: "display: grid; grid-template-columns: 1fr 1fr; width: 400px; height: 300px; align-content: start; align-items: start",
                    div { id: "plain-a", div { style: "height: 40px" } }
                    div { id: "plain-b", div { style: "height: 80px" } }
                }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(800, 900, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.resolve(0.0);
    let height = |selector: &str| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(id).unwrap().final_layout.size.height
    };
    for id in ["#auto-a", "#auto-b"] {
        let h = height(id);
        assert!(
            (h - 80.0).abs() < 0.5,
            "{id} in an auto-height grid must be the 80px row, got {h}"
        );
    }
    for id in ["#tall-a", "#tall-b"] {
        let h = height(id);
        assert!(
            (h - 80.0).abs() < 0.5,
            "{id} h-full must resolve against the 80px auto row, not the 300px grid, got {h}"
        );
    }
    let (plain_a, plain_b) = (height("#plain-a"), height("#plain-b"));
    assert!(
        (plain_a - 40.0).abs() < 0.5 && (plain_b - 80.0).abs() < 0.5,
        "control: items without a percent height keep their content height: {plain_a}/{plain_b}"
    );
}

const CLAMP_TEXT: &str = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau";

#[test]
fn line_clamp_limits_a_long_text_to_its_lines_and_records_the_ellipsis() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        let clamp = "width: 120px; font-size: 16px; line-height: 20px; overflow: hidden; display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2";
        rsx! {
            div {
                div { id: "clamped", style: "{clamp}", "{CLAMP_TEXT}" }
                div { id: "free", style: "width: 120px; font-size: 16px; line-height: 20px", "{CLAMP_TEXT}" }
                div { id: "short", style: "{clamp}", "hi" }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(800, 900, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.resolve(0.0);
    let measure = |selector: &str| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        let node = doc.get_node(id).unwrap();
        let text = node
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();
        (node.final_layout.size.height, text.layout.len(), text.clamp)
    };
    let (clamped_height, clamped_lines, clamped) = measure("#clamped");
    assert!(
        clamped_lines > 2 && (clamped_height - 40.0).abs() < 0.5,
        "line-clamp 2 must lay out more than 2 lines but be 2 lines tall: lines={clamped_lines} height={clamped_height}"
    );
    assert_eq!(clamped.and_then(|c| c.max_lines), Some(2));
    let (free_height, free_lines, free_clamp) = measure("#free");
    assert!(
        free_lines > 2 && free_height > clamped_height + 0.5 && free_clamp.is_none(),
        "control: without a clamp the box is taller and paints every line: lines={free_lines} height={free_height}"
    );
    let (short_height, short_lines, _) = measure("#short");
    assert!(
        short_lines == 1 && (short_height - 20.0).abs() < 0.5,
        "control: short text with line-clamp 2 stays one line: lines={short_lines} height={short_height}"
    );
}

#[test]
fn text_overflow_ellipsis_with_nowrap_keeps_one_line_and_marks_the_ellipsis() {
    use blitz_dom::DocumentConfig;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus::prelude::*;
    use dioxus_native::DioxusDocument;

    fn app() -> Element {
        rsx! {
            div {
                div { id: "truncated", style: "width: 120px; font-size: 16px; line-height: 20px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap", "{CLAMP_TEXT}" }
                div { id: "wrapping", style: "width: 120px; font-size: 16px; line-height: 20px", "{CLAMP_TEXT}" }
            }
        }
    }

    let mut doc = DioxusDocument::new(
        dioxus_core::VirtualDom::new(app),
        DocumentConfig {
            viewport: Some(Viewport::new(800, 900, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.initial_build();
    doc.resolve(0.0);
    let measure = |selector: &str| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        let node = doc.get_node(id).unwrap();
        let text = node
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();
        (
            node.final_layout.size,
            text.layout.len(),
            text.layout.width(),
            text.clamp,
        )
    };
    let (size, lines, text_width, clamp) = measure("#truncated");
    assert!(
        lines == 1 && (size.height - 20.0).abs() < 0.5 && (size.width - 120.0).abs() < 0.5 && text_width > 120.0,
        "nowrap text must stay on one line wider than its 120px box: lines={lines} size={size:?} text_width={text_width}"
    );
    assert!(clamp.is_some_and(|c| c.ellipsis_on_overflow && c.max_lines.is_none()));
    let (wrapped_size, wrapped_lines, _, wrapped_clamp) = measure("#wrapping");
    assert!(
        wrapped_lines > 1 && wrapped_size.height > size.height + 0.5 && wrapped_clamp.is_none(),
        "control: without nowrap/ellipsis the text wraps and carries no clamp: lines={wrapped_lines} size={wrapped_size:?}"
    );
}

fn red_canvas() -> serde_json::Value {
    serde_json::json!({
        "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital",
        "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 64, "worldHeight": 48,
        "drawables": [{ "type": "draw-shape", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 },
            "width": 64, "height": 48, "fill": "#ff0000" }]
    })
}

#[test]
fn a_capture_paints_a_canvas_whose_frame_loop_awaits_a_timer() {
    let path = std::env::temp_dir().join(format!("dioxus-canvas-timer-{}.png", std::process::id()));
    let node = orbital_canvas::mappers::scene::host_node("canvas", red_canvas(), None);
    orbital_canvas::mappers::scene::map_scene(&node, Some((64.0, 48.0))).expect("the scene itself maps");
    mount_core(&program(red_canvas())).unwrap();
    capture_gpu_png(&path, 96, 72).expect("the capture runs the canvas frame loop's timer");
    assert!(red_pixels(&path) > 0, "the canvas painted");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn edge_a_capture_inside_a_callers_tokio_runtime_paints_the_canvas_too() {
    let path = std::env::temp_dir().join(format!("dioxus-canvas-timer-in-rt-{}.png", std::process::id()));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_time().build().unwrap();
    let _inside = rt.enter();
    mount_core(&program(red_canvas())).unwrap();
    capture_gpu_png(&path, 96, 72).expect("a caller's runtime does not break the capture");
    assert!(red_pixels(&path) > 0);
    let _ = std::fs::remove_file(&path);
}

fn sized_canvas(fill: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital",
        "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 64, "worldHeight": 48, "resizeEvent": "SIZED",
        "drawables": [{ "type": "draw-shape", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 },
            "width": 64, "height": 48, "fill": fill }]
    })
}

#[test]
fn a_capture_delivers_the_canvas_reports_and_paints_what_the_program_answers() {
    let path = std::env::temp_dir().join(format!("dioxus-canvas-reports-{}.png", std::process::id()));
    let schema = serde_json::json!({
        "name": "t", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "sized" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", sized_canvas("#0000ff")]] },
                    { "from": "idle", "to": "sized", "event": "SIZED", "effects": [["render-ui", "main", sized_canvas("#ff0000")]] }
                ]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }]
    })
    .to_string();
    mount_core(&schema).unwrap();
    capture_gpu_png(&path, 96, 72).unwrap();
    assert!(red_pixels(&path) > 0, "the program heard the canvas size and repainted");
    assert_eq!(blue_pixels(&path), 0, "control: the first paint is not what the capture shows");
    let _ = std::fs::remove_file(&path);
}

fn red_rows(path: &std::path::Path, from_row: usize) -> usize {
    let decoder = png::Decoder::new(std::fs::File::open(path).unwrap());
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let row = info.width as usize * 4;
    buf[..info.buffer_size()]
        .chunks_exact(row)
        .skip(from_row)
        .filter(|r| r.chunks_exact(4).any(|px| px[0] > 180 && px[1] < 90 && px[2] < 90))
        .count()
}

#[test]
fn a_fill_container_canvas_takes_its_slots_height_not_a_square_in_a_tall_viewport() {
    let path = std::env::temp_dir().join(format!("dioxus-fill-tall-{}.png", std::process::id()));
    orbital_client_dioxus::app::CSS_TEXT.with(|css| *css.borrow_mut() = orbital_client_dioxus::styles::stylesheets());
    mount_core(&program(serde_json::json!({
        "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital", "fillContainer": true,
        "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 60, "worldHeight": 60,
        "drawables": [{ "type": "draw-shape", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 },
            "width": 4000, "height": 4000, "fill": "#ff0000" }]
    })))
    .unwrap();
    capture_gpu_png(&path, 80, 400).unwrap();
    assert!(red_rows(&path, 0) > 0, "the canvas painted");
    assert!(red_rows(&path, 200) > 0, "the canvas reaches the lower half of a tall viewport");
    let _ = std::fs::remove_file(&path);
}

fn red_columns(path: &std::path::Path) -> usize {
    let decoder = png::Decoder::new(std::fs::File::open(path).unwrap());
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let (w, row) = (info.width as usize, info.width as usize * 4);
    (0..w)
        .filter(|x| {
            buf[..info.buffer_size()].chunks_exact(row).any(|r| {
                let px = &r[x * 4..x * 4 + 4];
                px[0] > 180 && px[1] < 90 && px[2] < 90
            })
        })
        .count()
}

fn fill_canvas_then_sidebar(sidebar_on_sized: bool) -> String {
    let canvas = serde_json::json!({
        "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital", "fillContainer": true,
        "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 60, "worldHeight": 60, "resizeEvent": "SIZED",
        "drawables": [{ "type": "draw-shape", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 },
            "width": 4000, "height": 4000, "fill": "#ff0000" }]
    });
    let side = |size: u32| serde_json::json!(["render-ui", "sidebar", { "type": "svg-ring", "cx": size / 2, "cy": size / 2,
        "r": size * 2 / 5, "strokeWidth": 2, "color": "#0000ff", "width": size, "height": size }]);
    let init = vec![serde_json::json!(["render-ui", "main", canvas.clone()]), side(20)];
    let mut sized = vec![serde_json::json!(["render-ui", "main", canvas.clone()])];
    sized.push(side(if sidebar_on_sized { 24 } else { 20 }));
    serde_json::json!({
        "name": "t", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "sized" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": init },
                    { "from": "idle", "to": "sized", "event": "SIZED", "effects": sized }
                ]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }]
    })
    .to_string()
}

#[test]
fn a_fill_container_canvas_keeps_its_width_when_a_sibling_slot_changes_after_it_painted() {
    orbital_client_dioxus::app::CSS_TEXT.with(|css| *css.borrow_mut() = orbital_client_dioxus::styles::stylesheets());
    for (sidebar, what) in [(false, "control: the sidebar keeps its ring"), (true, "the sidebar ring changed after the canvas painted")] {
        let path = std::env::temp_dir().join(format!("dioxus-fill-sibling-{sidebar}-{}.png", std::process::id()));
        mount_core(&fill_canvas_then_sidebar(sidebar)).unwrap();
        capture_gpu_png(&path, 80, 400).unwrap();
        assert!(red_columns(&path) > 40, "{what}: the canvas keeps its slot's width, red in {} columns", red_columns(&path));
        let _ = std::fs::remove_file(&path);
    }
}

fn loader_over_canvas(ready: bool) -> String {
    let canvas = serde_json::json!({
        "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital", "fillContainer": true, "ready": ready,
        "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 60, "worldHeight": 60,
        "drawables": [{ "type": "draw-shape", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 },
            "width": 4000, "height": 4000, "fill": "#ff0000" }]
    });
    let loader = serde_json::json!({ "type": "loading-state", "untilReady": true, "messages": ["one", "two"], "messageMs": 4000,
        "background": "#0000ff", "foreground": "#ffffff", "message": "Loading" });
    serde_json::json!({
        "name": "t", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "center", loader], ["render-ui", "main", canvas]] }]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }]
    })
    .to_string()
}

/// A PNG of one colour, served `late` after it is asked for.
fn late_picture(late: std::time::Duration) -> String {
    use std::io::{Read, Write};
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.write_header().unwrap().write_image_data(&[255, 0, 0, 255]).unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/late.png", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0u8; 2048]);
            std::thread::sleep(late);
            let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", png.len());
            let _ = stream.write_all(&png);
        }
    });
    url
}

#[test]
fn a_capture_waits_for_a_late_picture_and_can_leave_the_ground_clear() {
    let dir = std::env::temp_dir().join(format!("dioxus-late-picture-{}", std::process::id()));
    let canvas = |url: &str| {
        program(serde_json::json!({
            "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital", "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 200, "worldHeight": 200, "backgroundColor": "transparent",
            "drawables": [{ "type": "draw-sprite", "id": "s", "position": { "x": 20, "y": 20 }, "width": 60, "height": 60, "asset": { "url": url } }]
        }))
    };
    mount_core(&canvas(&late_picture(std::time::Duration::from_millis(1500)))).unwrap();
    let clear = dir.join("clear.png");
    capture_gpu_png_scaled(&clear, 200, 200, 1.0, true).unwrap();
    assert!(red_pixels(&clear) > 2500, "the picture arrived after the first paint and is in the capture: {} red, not fetched: {:?}", red_pixels(&clear), orbital_canvas::asset::failed_assets());
    let corner = |path: &std::path::Path| capture_rgba(path)[(199 * 200 + 199) * 4 + 3];
    assert_eq!(corner(&clear), 0, "what nothing painted stays clear: {:?}", capture_rgba(&clear).chunks_exact(4).step_by(200 * 20 + 20).map(<[u8]>::to_vec).collect::<Vec<_>>());
    let white = dir.join("white.png");
    capture_gpu_png(&white, 200, 200).unwrap();
    assert_eq!(corner(&white), 255, "control: an opaque capture is on white");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_clear_capture_keeps_the_colour_of_a_half_clear_edge() {
    let dir = std::env::temp_dir().join(format!("dioxus-half-clear-{}", std::process::id()));
    mount_core(&program(serde_json::json!({
        "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital", "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 200, "worldHeight": 200, "backgroundColor": "transparent",
        "drawables": [{ "type": "draw-shape", "id": "s", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 }, "width": 200, "height": 200, "fill": "rgba(100,40,0,0.5)" }]
    })))
    .unwrap();
    let middle = |path: &std::path::Path| capture_rgba(path)[(100 * 200 + 100) * 4..][..4].to_vec();
    let near = |got: &[u8], want: [u8; 4]| got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 4);
    let clear = dir.join("clear.png");
    capture_gpu_png_scaled(&clear, 200, 200, 1.0, true).unwrap();
    assert!(near(&middle(&clear), [100, 40, 0, 128]), "the colour is the fill's own, half clear: {:?}", middle(&clear));
    let white = dir.join("white.png");
    capture_gpu_png(&white, 200, 200).unwrap();
    assert!(near(&middle(&white), [177, 147, 127, 255]), "the same fill over white: {:?}", middle(&white));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_capture_runs_the_programs_ticks() {
    let dir = std::env::temp_dir().join(format!("dioxus-ticked-{}", std::process::id()));
    let ground = |fill: &str| {
        serde_json::json!({
            "type": "canvas", "mode": "2d", "projection": "free", "painter": "orbital", "camera": { "mode": "top-down", "zoom": 1 }, "worldWidth": 200, "worldHeight": 200, "backgroundColor": "transparent",
            "drawables": [{ "type": "draw-shape", "id": "s", "shape": "rect", "anchor": "top-left", "position": { "x": 0, "y": 0 }, "width": 200, "height": 200, "fill": fill }]
        })
    };
    let mut ticked: serde_json::Value = serde_json::from_str(&program(ground("#0000ff"))).unwrap();
    ticked["orbitals"][0]["entity"]["fields"] = serde_json::json!([{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }]);
    ticked["orbitals"][0]["traits"][0]["ticks"] = serde_json::json!([{
        "name": "turn", "interval": 100, "guard": ["==", "@entity.n", 0],
        "effects": [["set", "@entity.n", 1], ["render-ui", "main", ground("#ff0000")]]
    }]);
    mount_core(&ticked.to_string()).unwrap();
    let path = dir.join("ticked.png");
    capture_gpu_png(&path, 200, 200).unwrap();
    assert!(red_pixels(&path) > 30000, "the tick's paint is in the capture: {} red, {} blue", red_pixels(&path), blue_pixels(&path));
    std::fs::remove_dir_all(&dir).ok();
}
