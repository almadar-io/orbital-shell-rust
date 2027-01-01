//! The parts of painting a Dioxus document that need no window: the head
//! sink that turns `document::Style` into stylesheets, the embedded fonts,
//! and (native) a one-shot offscreen render to PNG.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

/// A `<head>` element the VDOM emitted, applied to the document on the next frame.
pub struct HeadOp {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub contents: Option<String>,
}

/// `dioxus_document::Document` provided to the VDOM root: queues head elements
/// (`document::Style` → CSS for Stylo) for the host to apply.
pub struct HeadSink {
    pub ops: Rc<RefCell<VecDeque<HeadOp>>>,
}

impl dioxus_document::Document for HeadSink {
    fn eval(&self, js: String) -> dioxus_document::Eval {
        dioxus_document::NoOpDocument.eval(js)
    }

    fn create_head_element(
        &self,
        name: &str,
        attributes: &[(&str, String)],
        contents: Option<String>,
    ) {
        self.ops.borrow_mut().push_back(HeadOp {
            name: name.to_string(),
            attributes: attributes
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            contents,
        });
    }
}

/// Inter (OFL) — the sans typeface for `ui-sans-serif`/`sans-serif`.
const INTER_TTF: &[u8] = include_bytes!("../../../../renderers/dioxus/assets/fonts/Inter.ttf");
/// Roboto Mono (OFL) — the mono typeface for `ui-monospace`/`monospace`.
const ROBOTO_MONO_TTF: &[u8] =
    include_bytes!("../../../../renderers/dioxus/assets/fonts/RobotoMono.ttf");

/// The Parley font context with the embedded typefaces, every CSS generic
/// family almadar.css resolves to mapped onto them (`--almadar-font:
/// ui-sans-serif, system-ui, …, sans-serif`). Cached per thread, cloned per
/// document: rebuilding means re-registering and cold-shaping every run.
pub fn embedded_font_context() -> parley::FontContext {
    use fontique::{Blob, GenericFamily};
    use std::sync::Arc;

    std::thread_local! {
        static FONT_CTX: std::cell::OnceCell<parley::FontContext> = const { std::cell::OnceCell::new() };
    }
    FONT_CTX.with(|cell| {
        cell.get_or_init(|| {
            let mut font_ctx = parley::FontContext::default();
            let sans = font_ctx.collection.register_fonts(Blob::new(Arc::new(INTER_TTF) as _), None);
            let mono = font_ctx.collection.register_fonts(Blob::new(Arc::new(ROBOTO_MONO_TTF) as _), None);
            let sans_ids = sans.iter().map(|(id, _)| *id);
            let mono_ids = mono.iter().map(|(id, _)| *id);
            for generic in [GenericFamily::SansSerif, GenericFamily::SystemUi, GenericFamily::UiSansSerif, GenericFamily::UiRounded] {
                font_ctx.collection.set_generic_families(generic, sans_ids.clone());
            }
            for generic in [GenericFamily::Monospace, GenericFamily::UiMonospace] {
                font_ctx.collection.set_generic_families(generic, mono_ids.clone());
            }
            tracing::info!(target: crate::shell::NS, sans = sans.len(), mono = mono.len(), "fonts embedded (cached per thread)");
            font_ctx
        })
        .clone()
    })
}

/// Paint the mounted app (`crate::shell::mount`) once, `width` × `height`
/// pixels on white, with the stylesheets in `crate::app::CSS_TEXT`, and write
/// it to `path` as a PNG.
#[cfg(not(target_arch = "wasm32"))]
pub fn capture_png(path: &std::path::Path, width: u32, height: u32) -> Result<(), String> {
    settle_with::<anyrender_vello_cpu::VelloCpuImageRenderer, _>(width, height, 1.0, |_, buffer| {
        on_white(buffer);
        write_png(path, width, height, buffer)
    })
}

/// The axes a touch at CSS point (`x`, `y`) of the settled `width` × `height` app may pan (`touch-action`); `None`
/// when the point hits nothing.
#[cfg(not(target_arch = "wasm32"))]
pub fn touch_pan_axes_at(width: u32, height: u32, x: f32, y: f32) -> Option<(bool, bool)> {
    settle_with::<anyrender_vello_cpu::VelloCpuImageRenderer, _>(width, height, 1.0, |doc, _| {
        Ok(doc.hit(x, y).map(|hit| doc.touch_pan_axes(hit.node_id)))
    })
    .expect("offscreen settle")
}

#[cfg(not(target_arch = "wasm32"))]
pub fn capture_gpu_png(path: &std::path::Path, width: u32, height: u32) -> Result<(), String> {
    capture_gpu_png_scaled(path, width, height, 1.0, false)
}

/// `width`×`height` physical pixels at device pixel ratio `scale` (CSS size = physical / `scale`); `transparent`
/// leaves what nothing painted clear instead of white.
#[cfg(not(target_arch = "wasm32"))]
pub fn capture_gpu_png_scaled(path: &std::path::Path, width: u32, height: u32, scale: f32, transparent: bool) -> Result<(), String> {
    settle_with::<anyrender_vello::VelloImageRenderer, _>(width, height, scale, |_, buffer| {
        if !transparent {
            straight_on_white(buffer);
        }
        write_png(path, width, height, buffer)
    })
}

/// The rasterizer leaves unpainted pixels transparent (premultiplied); composite onto white.
#[cfg(not(target_arch = "wasm32"))]
fn on_white(buffer: &mut [u8]) {
    for px in buffer.chunks_exact_mut(4) {
        let blank = 255 - px[3];
        for channel in &mut px[..3] {
            *channel = channel.saturating_add(blank);
        }
        px[3] = 255;
    }
}

/// The GPU rasterizer writes straight alpha, as a PNG carries it; composite onto white.
#[cfg(not(target_arch = "wasm32"))]
fn straight_on_white(buffer: &mut [u8]) {
    for px in buffer.chunks_exact_mut(4) {
        let alpha = u32::from(px[3]);
        for channel in &mut px[..3] {
            *channel = ((u32::from(*channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        }
        px[3] = 255;
    }
}

#[cfg(not(target_arch = "wasm32"))]
trait OffscreenPaintRegistry: anyrender::ImageRenderer {
    fn paint_source_registry(&self) -> anyrender_vello::PaintSourceRegistry;
}

#[cfg(not(target_arch = "wasm32"))]
impl OffscreenPaintRegistry for anyrender_vello::VelloImageRenderer {
    fn paint_source_registry(&self) -> anyrender_vello::PaintSourceRegistry {
        anyrender_vello::VelloImageRenderer::paint_source_registry(self)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl OffscreenPaintRegistry for anyrender_vello_cpu::VelloCpuImageRenderer {
    fn paint_source_registry(&self) -> anyrender_vello::PaintSourceRegistry {
        anyrender_vello::PaintSourceRegistry::default()
    }
}

/// Net provider for the offscreen document: http(s) stylesheets, `@import`s and fonts are
/// fetched on worker threads and parked in `loaded` until the capture loop feeds them to the
/// document; `pending` counts fetches whose handler has not finished.
#[cfg(not(target_arch = "wasm32"))]
struct CaptureNet {
    loaded: std::sync::Arc<std::sync::Mutex<Vec<blitz_dom::net::Resource>>>,
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(not(target_arch = "wasm32"))]
impl blitz_traits::net::NetProvider<blitz_dom::net::Resource> for CaptureNet {
    fn fetch(
        &self,
        doc_id: usize,
        request: blitz_traits::net::Request,
        handler: blitz_traits::net::BoxedHandler<blitz_dom::net::Resource>,
    ) {
        use std::sync::atomic::Ordering;
        if !matches!(request.url.scheme(), "http" | "https") {
            return;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        let loaded = self.loaded.clone();
        let pending = self.pending.clone();
        let callback: blitz_traits::net::SharedCallback<blitz_dom::net::Resource> = std::sync::Arc::new(
            move |_doc_id: usize, result: Result<blitz_dom::net::Resource, Option<String>>| match result {
                Ok(resource) => loaded.lock().unwrap().push(resource),
                Err(message) => tracing::warn!(target: crate::shell::NS, ?message, "offscreen fetch failed"),
            },
        );
        dioxus_native::http::spawn_fetch(doc_id, request, handler, callback, move || {
            pending.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn settle_with<R: OffscreenPaintRegistry, T>(
    width: u32,
    height: u32,
    scale: f32,
    finish: impl FnOnce(&dioxus_native::DioxusDocument, &mut [u8]) -> Result<T, String>,
) -> Result<T, String> {
    use blitz_dom::{Document as _, DocumentConfig};
    use blitz_paint::paint_scene;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use dioxus_core::{provide_context, ScopeId, VirtualDom};
    use dioxus_native::DioxusDocument;

    // The window's launcher (vendored dioxus-native `launch`) enters this runtime; the app's timers sleep on it.
    let own = match tokio::runtime::Handle::try_current() {
        Ok(_) => None,
        Err(_) => Some(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("capture runtime: {e}"))?,
        ),
    };
    let _inside = own.as_ref().map(tokio::runtime::Runtime::enter);

    let mut renderer = R::new(width, height);
    let paint_sources = renderer.paint_source_registry();
    let ops: Rc<RefCell<VecDeque<HeadOp>>> = Rc::new(RefCell::new(VecDeque::new()));
    let vdom = VirtualDom::new(crate::app::App);
    let sink = HeadSink { ops: ops.clone() };
    vdom.in_scope(ScopeId::ROOT, || {
        provide_context(Rc::new(sink) as Rc<dyn dioxus_document::Document>);
        provide_context(paint_sources);
    });
    let net = CaptureNet {
        loaded: Default::default(),
        pending: Default::default(),
    };
    let loaded = net.loaded.clone();
    let pending = net.pending.clone();
    let mut doc = DioxusDocument::new(
        vdom,
        DocumentConfig {
            viewport: Some(Viewport::new(width, height, scale, ColorScheme::Light)),
            font_ctx: Some(embedded_font_context()),
            net_provider: Some(std::sync::Arc::new(net)),
            ..Default::default()
        },
    );
    doc.initial_build();
    // Head elements land after a render; remote stylesheets, `@import`s and fonts land after
    // their fetch. Poll until the document is quiet and no fetch is in flight, bounded.
    const NET_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
    let started = std::time::Instant::now();
    let mut quiet_rounds = 0;
    loop {
        // Read before draining: a fetch that finishes after this read is seen next round.
        let in_flight = pending.load(std::sync::atomic::Ordering::SeqCst) > 0;
        let mut changed = false;
        while let Some(op) = ops.borrow_mut().pop_front() {
            doc.create_head_element(&op.name, &op.attributes, &op.contents);
            changed = true;
        }
        let arrived: Vec<_> = loaded.lock().unwrap().drain(..).collect();
        for resource in arrived {
            doc.load_resource(resource);
            changed = true;
        }
        changed |= doc.poll(None);
        if started.elapsed() >= NET_DEADLINE {
            tracing::warn!(target: crate::shell::NS, in_flight, "offscreen resource wait hit its deadline");
            break;
        }
        if in_flight {
            if !changed {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            continue;
        }
        quiet_rounds += 1;
        if !changed || quiet_rounds >= 8 {
            break;
        }
    }
    // Stylo starts CSS animations/transitions on the first resolve (clock 0.0) and evaluates them
    // at the clock passed to each later resolve. The web capture settles for 1.5 s before
    // shooting, so the document is advanced to the same instant: finite animations paint at
    // their end state (`animation-fill-mode` honoured by Stylo), infinite ones at t = 1.5 s.
    const ANIMATION_SETTLE_SECS: f64 = 1.5;
    doc.resolve(0.0);
    doc.resolve(ANIMATION_SETTLE_SECS);
    let mut buffer = vec![0u8; width as usize * height as usize * 4];
    renderer.render(
        |painter| paint_scene(painter, &doc, scale as f64, width, height),
        &mut buffer,
    );
    // A paint makes canvases report back (size, measured text); the window's frame loop delivers those reports and
    // repaints what the program answers, so the capture does too until a few frames pass with nothing new.
    const REPORT_FRAME: std::time::Duration = std::time::Duration::from_millis(20);
    const REPORT_FRAMES_MAX: usize = 250;
    // A picture or model the first paint asked for is fetched on worker threads: waiting for it does not use up the
    // report frames, and its arrival (a new generation) paints again.
    const ASSET_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
    let assets_asked = std::time::Instant::now();
    let mut painted_generation = None;
    const QUIET_FRAMES: usize = 25;
    let mut quiet = 0;
    let mut frames = 0;
    while frames < REPORT_FRAMES_MAX {
        std::thread::sleep(REPORT_FRAME);
        let fetching = orbital_canvas::asset::pending();
        if fetching == 0 {
            frames += 1;
        } else if assets_asked.elapsed() >= ASSET_DEADLINE {
            return Err(format!("{fetching} asset(s) still loading after {} s", ASSET_DEADLINE.as_secs()));
        }
        let generation = orbital_canvas::asset::generation();
        if crate::shell::drive_ticks() {
            crate::app::poke_rerender();
        }
        let mut changed = doc.poll(None) | (painted_generation != Some(generation));
        painted_generation = Some(generation);
        while let Some(op) = ops.borrow_mut().pop_front() {
            doc.create_head_element(&op.name, &op.attributes, &op.contents);
            changed = true;
        }
        if !changed {
            quiet = if fetching == 0 { quiet + 1 } else { 0 };
            if quiet >= QUIET_FRAMES {
                break;
            }
            continue;
        }
        quiet = 0;
        doc.resolve(ANIMATION_SETTLE_SECS);
        buffer.fill(0);
        renderer.render(
            |painter| paint_scene(painter, &doc, scale as f64, width, height),
            &mut buffer,
        );
    }
    finish(&doc, &mut buffer)
}

#[cfg(not(target_arch = "wasm32"))]
fn write_png(path: &std::path::Path, width: u32, height: u32, buffer: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(buffer).map_err(|e| e.to_string())
}
