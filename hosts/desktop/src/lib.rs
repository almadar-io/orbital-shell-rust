//! `orb-desktop`: the native GUI as a program (`orbital_core::desktop_protocol`).
//! It hosts this shell's renderers — Dioxus (the window, PNG screenshots) and
//! the terminal (text frames) — picked per request by name.

use orbital_client_dioxus::{offscreen, shell as dioxus};
use orbital_client_tui::TuiApp;
use orbital_core::client::bridge::ServerBridge;
use orbital_core::client::client_core::ClientCore;
use orbital_core::client::client_kernel::ClientIn;
use orbital_core::client::http::SyncServerBridge;
use orbital_core::client::render_probe::{GameCanvasOutcome, RenderTarget};
use orbital_core::desktop_protocol::{CaptureViewport, DesktopProgram, DesktopReply, DesktopRequest, RENDERERS};
use orbital_core::runtime::config::ProgramHalves;
use orbital_core::shell_protocol::{ShellFailure, CODE_BAD_REQUEST, CODE_GENERATE_FAILED};
use orbital_core::OrbitalSchema;
use crate::host::in_process::boot_in_process;
use crate::host::window_trace::{trace_window, WINDOW_TRACE_FILE};
use std::path::{Path, PathBuf};
use std::sync::Arc;


pub struct Desktop;

/// Screenshot size, the egui client's default window.
const DEFAULT_VIEWPORT: CaptureViewport = CaptureViewport { width: 1280, height: 900, scale: 1.0 };
const TEXT_COLUMNS: u16 = 160;
const TEXT_ROWS: u16 = 50;
/// A route capture runs at most this many host frames, `FRAME_MS` apart, before painting.
const FRAME_LIMIT: usize = 40;
const FRAME_MS: u64 = 50;
/// The name a program handed over the protocol is booted under: it has no file of its own.
const PROGRAM_FILE: &str = "program.orb";

fn failed(message: impl Into<String>) -> ShellFailure {
    ShellFailure::new(CODE_GENERATE_FAILED, message)
}

#[derive(Clone, Copy)]
enum Renderer {
    Dioxus,
    Tui,
}

impl Renderer {
    fn parse(name: &str) -> Result<Self, ShellFailure> {
        match name {
            "dioxus" => Ok(Renderer::Dioxus),
            "tui" => Ok(Renderer::Tui),
            other => Err(ShellFailure::new(CODE_BAD_REQUEST, format!("unknown renderer {other:?} (expected one of {})", RENDERERS.join(", ")))),
        }
    }
}

/// The program a client-role kernel runs against a server: the same projection the browser receives (EXEC-ENDPOINT-5),
/// so the server's boot and protocol orbitals stay on the server.
fn client_schema(schema: &OrbitalSchema) -> Result<OrbitalSchema, String> {
    let program = orbital_core::value_serialize::to_value(schema).map_err(|e| format!("client program: {e}"))?;
    let client = orbital_core::effects::runs_on::client_program(program).map_err(|e| format!("client program: {e}"))?;
    orbital_core::value_deserialize::from_value(&client).map_err(|e| format!("client program: {e}"))
}

/// The host that runs the program's server half: the one at `server`, else this process's own.
fn host(schema: &OrbitalSchema, schema_path: &Path, server: Option<&str>) -> Result<Arc<dyn ServerBridge>, String> {
    Ok(match server {
        Some(url) => Arc::new(SyncServerBridge::new(url)),
        None => Arc::new(boot_in_process(schema.clone(), schema_path, &std::env::vars().collect()).map_err(|e| format!("{e:#}"))?),
    })
}

/// One mounted app on one renderer: drive its circuit, capture what it shows.
enum Surface {
    Dioxus,
    Tui(Box<TuiApp>),
}

impl Surface {
    /// The program's client half over `host`; the core paints a program the kernel refuses as an error-state.
    fn mount(renderer: Renderer, schema: OrbitalSchema, host: Arc<dyn ServerBridge>, themes_css: Option<&str>) -> Result<Self, String> {
        let core = ClientCore::reading(schema, Some(host), None, ProgramHalves::Split, orbital_core::runtime::config::HostScheduler::CallingThread);
        Ok(match renderer {
            Renderer::Dioxus => {
                let themes = themes_css.ok_or("the dioxus renderer paints the program's compiled themes sheet: the request needs `themesCss` (themes.css, written by `orb compile`)")?;
                dioxus::mount_circuit(core);
                orbital_client_dioxus::app::CSS_TEXT.with(|c| *c.borrow_mut() = orbital_client_dioxus::styles::compiled_stylesheets(themes.to_string()));
                Surface::Dioxus
            }
            Renderer::Tui => Surface::Tui(Box::new(TuiApp::with_core(core, Vec::new()))),
        })
    }

    fn drive<R>(&mut self, f: impl FnOnce(&mut ClientCore) -> R) -> Result<R, String> {
        match self {
            Surface::Dioxus => dioxus::with_core(f),
            Surface::Tui(app) => Ok(f(app.core_mut())),
        }
    }

    /// Capture to `stem` + the renderer's extension (`.png` / `.txt`).
    fn capture(&mut self, stem: &Path, viewport: CaptureViewport) -> Result<PathBuf, String> {
        match self {
            Surface::Dioxus => {
                let path = PathBuf::from(format!("{}.png", stem.display()));
                offscreen::capture_gpu_png_scaled(&path, viewport.width, viewport.height, viewport.scale)?;
                Ok(path)
            }
            Surface::Tui(app) => {
                let path = PathBuf::from(format!("{}.txt", stem.display()));
                let text = app.render_to_text(TEXT_COLUMNS, TEXT_ROWS).map_err(|e| format!("{e:#}"))?;
                std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
                Ok(path)
            }
        }
    }
}

/// Every orbital, initialised, captured once.
fn screenshot(renderer: Renderer, item: &str, schema: &OrbitalSchema, out_dir: &Path, viewport: CaptureViewport, themes_css: Option<&str>) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let client = client_schema(schema)?;
    let orbitals = client.orbitals.len().max(1);
    let mut surface = Surface::mount(renderer, client, host(schema, Path::new(PROGRAM_FILE), None)?, themes_css)?;
    let mut written = Vec::new();
    for idx in 0..orbitals {
        surface.drive(|core| {
            core.set_orbital(idx);
            core.init_all_traits_blocking();
        })?;
        written.push(surface.capture(&out_dir.join(format!("{item}.orbital{idx}")), viewport)?);
    }
    Ok(written)
}

/// The app as a route mount opens `route` (its `$MOUNT` first, then the page's seeds), settled, captured once.
fn screenshot_route(
    renderer: Renderer,
    item: &str,
    schema: &OrbitalSchema,
    out_dir: &Path,
    route: &str,
    server: Option<&str>,
    viewport: CaptureViewport,
    themes_css: Option<&str>,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let mut surface = Surface::mount(renderer, client_schema(schema)?, host(schema, Path::new(PROGRAM_FILE), server)?, themes_css)?;
    let painted = surface.drive(|core| {
        // The window's first mount already opened the program's first page; another route is opened as navigation.
        if core.page_path.as_deref() != Some(route) {
            core.post(ClientIn::Location { path: route.to_string() });
            core.run_blocking();
        }
        // The window's frame loop: run frames until nothing ran and nothing awaits (bounded), as the app would paint.
        for _ in 0..FRAME_LIMIT {
            let ran = core.drive_ticks_blocking();
            if !ran && !core.has_awaiting() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(FRAME_MS));
        }
        painted_tree(core)
    })?;
    let tree = out_dir.join(format!("{item}.tree.json"));
    let text = serde_json::to_string_pretty(&painted).map_err(|e| e.to_string())?;
    std::fs::write(&tree, text).map_err(|e| format!("{}: {e}", tree.display()))?;
    surface.capture(&out_dir.join(item), viewport)
}

/// What the capture painted, beside the image: each slot's render tree (as the kernel handed it), the active trait's
/// state and any status message, so a parity review reads the desktop's input instead of guessing from pixels.
fn painted_tree(core: &ClientCore) -> serde_json::Value {
    let mut slots = serde_json::Map::new();
    let mut names: Vec<&String> = core.ui_slots.keys().collect();
    names.sort();
    for name in names {
        let items: Vec<serde_json::Value> = core.ui_slots[name]
            .iter()
            .map(|content| {
                serde_json::json!({
                    "pattern": content.pattern,
                    "sourceTrait": content.source_trait,
                    "props": orbital_core::client::helpers::to_json(&content.props),
                })
            })
            .collect();
        slots.insert(name.clone(), serde_json::Value::Array(items));
    }
    serde_json::json!({
        "trait": core.current_trait_name,
        "state": core.current_state,
        "status": core.status_message.as_ref().map(|(text, error)| serde_json::json!({ "text": text, "error": error })),
        "slots": slots,
    })
}

fn coverage(renderer: Renderer) -> DesktopReply {
    match renderer {
        Renderer::Dioxus => {
            let registry = orbital_client_dioxus::registry::default_registry();
            DesktopReply::Coverage {
                supported: registry.complete_coverage().into_iter().map(str::to_string).collect(),
                stubbed: orbital_client_dioxus::registry::STUBBED_PATTERNS.iter().map(|s| s.to_string()).collect(),
            }
        }
        Renderer::Tui => {
            let registry = orbital_client_tui::PatternRegistry::new();
            DesktopReply::Coverage { supported: registry.coverage().into_iter().map(str::to_string).collect(), stubbed: Vec::new() }
        }
    }
}

impl DesktopProgram for Desktop {
    fn handle(&self, request: DesktopRequest) -> Result<DesktopReply, ShellFailure> {
        match request {
            DesktopRequest::Coverage { renderer } => Ok(coverage(Renderer::parse(&renderer)?)),
            DesktopRequest::PaintCanvas { renderer, pattern, props } => Ok(DesktopReply::Canvas(match Renderer::parse(&renderer)? {
                Renderer::Dioxus => orbital_client_dioxus::probe_target::DioxusTarget::new().probe_game_canvas(&pattern, &props),
                Renderer::Tui => GameCanvasOutcome::Skip(format!("`{pattern}`: the terminal renderer paints no canvases")),
            })),
            DesktopRequest::Screenshot { renderer, item, schema, out_dir, route, server, viewport, themes_css } => match route {
                Some(route) => screenshot_route(
                    Renderer::parse(&renderer)?,
                    &item,
                    &schema,
                    &out_dir,
                    &route,
                    server.as_deref(),
                    viewport.unwrap_or(DEFAULT_VIEWPORT),
                    themes_css.as_deref(),
                )
                    .map(|file| DesktopReply::Files(vec![file]))
                    .map_err(failed),
                None => screenshot(Renderer::parse(&renderer)?, &item, &schema, &out_dir, viewport.unwrap_or(DEFAULT_VIEWPORT), themes_css.as_deref())
                    .map(DesktopReply::Files)
                    .map_err(failed),
            },
        }
    }

    fn open_window(&self, renderer: &str, schema_path: &Path, server: Option<&str>) -> Result<(), String> {
        match Renderer::parse(renderer).map_err(|f| f.to_string())? {
            Renderer::Tui => orbital_client_tui::run(schema_path, server).map_err(|e| format!("{e:#}")),
            Renderer::Dioxus => {
                let json = std::fs::read_to_string(schema_path).map_err(|e| format!("{}: {e}", schema_path.display()))?;
                let schema = orbital_core::schema::parse_schema(&json).map_err(|e| e.to_string())?;
                let title = schema.name.clone();
                let css = orbital_client_dioxus::styles::compiled_stylesheets_beside(schema_path)?;
                // Its asks are answered off the window's thread, whichever host answers them.
                let mut client = client_schema(&schema)?;
                let traced = match std::env::var_os(WINDOW_TRACE_FILE) {
                    Some(file) => Some(trace_window(&mut client, Path::new(&file)).map_err(|e| format!("{WINDOW_TRACE_FILE}: {e}"))?),
                    None => None,
                };
                dioxus::mount_remote(client, host(&schema, schema_path, server)?, None, None)?;
                dioxus::with_core(|core| core.on_traced = traced)?;
                orbital_client_dioxus::native::open_window(css, &title);
                Ok(())
            }
        }
    }
}
