//! Native (Blitz) mount surface for the Dioxus backend — the pivot away from
//! DOM rendering. The SAME schema pipeline, kernel circuit (`KernelBridge` +
//! `ClientCore`), pattern registry, and root `App` component as the web
//! shell; only the paint layer differs: `dioxus-native` (Blitz: Stylo CSS +
//! Taffy layout + Parley text + wgpu/vello paint) instead of browser DOM.
//!
//! CSS arrives through `document::Style` head elements (see `app.rs`
//! `CSS_TEXT`) — Blitz resolves every `class:` attribute (including the
//! `merge_class_name` output) against them, so the Tailwind build from
//! `@almadar/ui-wasm` works unchanged.

#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use crate::app::{App, CSS_TEXT};
use crate::shell;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "native-http")]
use std::sync::Arc;

static REDUCED_MOTION: AtomicBool = AtomicBool::new(false);
static MOTION_CHANGED: AtomicBool = AtomicBool::new(false);

pub fn reduced_motion() -> bool {
    REDUCED_MOTION.load(Ordering::Relaxed)
}

pub fn set_reduced_motion(reduced: bool) {
    if REDUCED_MOTION.swap(reduced, Ordering::Relaxed) != reduced {
        MOTION_CHANGED.store(true, Ordering::Relaxed);
        dioxus_native::wake_layout();
    }
}

#[cfg(target_os = "macos")]
fn system_reduced_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(target_os = "windows")]
fn system_reduced_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION};
    let mut animations: i32 = 1;
    let read = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&mut animations as *mut i32).cast(), 0) };
    read != 0 && animations == 0
}

#[cfg(target_os = "linux")]
fn system_reduced_motion() -> bool {
    match std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "false",
        Ok(out) => {
            tracing::warn!(target: shell::NS, status = %out.status, stderr = %String::from_utf8_lossy(&out.stderr), "reduced motion unread");
            false
        }
        Err(error) => {
            tracing::warn!(target: shell::NS, %error, "reduced motion unread");
            false
        }
    }
}

#[cfg(target_os = "android")]
pub fn set_android_app(app: android_activity::AndroidApp) {
    blitz_shell::set_android_app(app);
}

/// Whether the window has presented its first frame (the platform splash lifts then, never over an empty surface).
#[cfg(target_os = "android")]
pub fn first_frame_presented() -> bool {
    blitz_shell::first_frame_presented()
}

#[cfg(target_os = "android")]
pub fn android_is_editable_at(x: f32, y: f32) -> bool {
    blitz_shell::android_is_editable_at(x, y)
}

/// Hand the canvas every file the app carries ([`orbital_core::native_bundle::BundledFiles`], `list` is its
/// `bundle-files.json`) under the URL the program names it by, so it is never downloaded; `read` opens a carried
/// file by its path in the app's bundle. Returns how many were registered.
pub fn register_bundled_files(list: &str, read: impl Fn(&str) -> Result<Vec<u8>, String>) -> Result<usize, String> {
    let bundled: orbital_core::native_bundle::BundledFiles =
        orbital_core::json_value::from_json_str(list).map_err(|e| format!("bundle-files.json: {e}"))?;
    for file in &bundled.files {
        let bytes = read(&file.path).map_err(|e| format!("bundled {}: {e}", file.path))?;
        orbital_canvas::asset::register_asset(&file.url, bytes.into(), None);
    }
    Ok(bundled.files.len())
}

static STATE_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Name the folder every program's kept state is under, before the mount; a host that names none uses
/// `<home>/.almadar/native`.
pub fn keep_state_under(root: std::path::PathBuf) {
    if STATE_ROOT.set(root).is_err() {
        tracing::error!(target: shell::NS, "the state folder is already named");
    }
}

/// The folder `program` keeps its state in: `kept.json` and its `kv/` stores.
fn state_folder(program: &str) -> Option<std::path::PathBuf> {
    let root = match STATE_ROOT.get() {
        Some(root) => root.clone(),
        None => std::path::Path::new(&std::env::var_os("HOME")?).join(".almadar").join("native"),
    };
    let folder: String = program
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    Some(root.join(folder))
}

fn keep_stores(folder: Option<std::path::PathBuf>) -> Result<(), String> {
    match folder {
        Some(folder) => shell::keep_stores_in(&folder),
        None => {
            tracing::warn!(target: shell::NS, "no state folder: this program's kv/ asks are refused");
            Ok(())
        }
    }
}

/// What a restarted app reads the viewer's identity and locale from. Where the OS keychain is built in (desktop with
/// `native-sign-in`) the identity lives there and `kept.json` in the [`state_folder`] holds only the locale;
/// elsewhere that file holds the locale too and no identity is kept, so the viewer signs in again after a restart.
fn kept_keeper(program: &str) -> Option<std::sync::Arc<dyn orbital_core::client::client_kernel::PortKeeper>> {
    let path = state_folder(program)?.join("kept.json");
    #[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))))]
    return Some(std::sync::Arc::new(crate::sign_in::desktop::KeychainKept::new(program, path)));
    #[cfg(not(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios")))))]
    Some(std::sync::Arc::new(orbital_core::client::client_kernel::FileKept::at(path)))
}

/// Mount a schema and open the native window. Blocks on the winit event loop
/// until the window closes. `css_texts` are stylesheet contents (already read
/// from disk by the caller — no path knowledge here); `title` labels the
/// window.
/// `lazy`: where the program's lazy pages are read from (EXEC-LOAD-2); `None` opens no lazy page.
pub fn start(
    schema: orbital_core::schema::OrbitalSchema,
    lazy: Option<std::sync::Arc<dyn orbital_core::runtime::LazySource>>,
    css_texts: Vec<String>,
    title: &str,
) -> Result<(), String> {
    let (keep, folder) = (kept_keeper(&schema.name), state_folder(&schema.name));
    let (orbitals, traits) = shell::mount_schema(schema, lazy, keep)?;
    keep_stores(folder)?;
    tracing::info!(target: shell::NS, orbitals, traits, "native mount");
    open_window(css_texts, title);
    Ok(())
}

/// Mount the same client circuit with a server bridge supplied by the host.
#[cfg(feature = "native-http")]
pub fn start_server(
    schema: orbital_core::schema::OrbitalSchema,
    server_url: &str,
    lazy: Option<std::sync::Arc<dyn orbital_core::runtime::LazySource>>,
    css_texts: Vec<String>,
    title: &str,
) -> Result<(), String> {
    start_on(schema, Arc::new(orbital_core::client::SyncServerBridge::new(server_url)), None, lazy, css_texts, title)
}

/// Mount the client half `schema` over `bridge`, the host of its server half, and open the window; `traced` as
/// [`trace_to`] takes it.
#[cfg(feature = "native-http")]
pub fn start_on(
    schema: orbital_core::schema::OrbitalSchema,
    bridge: Arc<dyn orbital_core::client::bridge::ServerBridge>,
    traced: Option<(TraceLine, bool)>,
    lazy: Option<std::sync::Arc<dyn orbital_core::runtime::LazySource>>,
    css_texts: Vec<String>,
    title: &str,
) -> Result<(), String> {
    let (keep, folder) = (kept_keeper(&schema.name), state_folder(&schema.name));
    let (orbitals, traits) = shell::mount_remote(schema, bridge, lazy, keep)?;
    keep_stores(folder)?;
    trace_to(traced)?;
    tracing::info!(target: shell::NS, orbitals, traits, "native server mount");
    open_window(css_texts, title);
    Ok(())
}

/// Writes one line of a window's trace.
pub type TraceLine = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// Write the hops the mounted app's kernel traces, a batch a line, and when asked for cost what each submission took on
/// the graphics card (EXEC-COST-1): the items a browser's trace carries.
pub fn trace_to(traced: Option<(TraceLine, bool)>) -> Result<(), String> {
    let cost = traced.as_ref().is_some_and(|(_, cost)| *cost);
    orbital_canvas::pass_times::measure(cost.then(|| std::sync::Arc::new(WindowClock) as _));
    crate::game::time_window_drawing(cost);
    let sink = traced.map(|(line, _)| -> orbital_core::client::client_core::TracedSink {
        std::sync::Arc::new(move |batch| {
            match serde_json::to_string(batch) {
                Ok(text) => line(&text),
                Err(error) => tracing::error!(target: shell::NS, %error, "trace batch not written"),
            }
            orbital_canvas::pass_times::take_items().iter().for_each(|item| line(&item.to_string()));
        })
    });
    shell::with_core(|core| core.on_traced = sink)
}

/// The process's monotonic clock, for the graphics card's times.
pub(crate) struct WindowClock;

impl orbital_core::cost::CostMeter for WindowClock {
    fn now_ns(&self) -> u64 {
        orbital_core::time_util::monotonic_ns()
    }
    fn allocations(&self) -> (u64, u64) {
        (0, 0)
    }
    fn counts_allocations(&self) -> bool {
        false
    }
}

/// Open the window over the already-mounted app ([`shell::mount`]); returns when it closes.
pub fn open_window(css_texts: Vec<String>, title: &str) {
    tracing::info!(target: shell::NS, css_sheets = css_texts.len(), "native window");
    CSS_TEXT.with(|c| *c.borrow_mut() = css_texts);
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    set_reduced_motion(system_reduced_motion());

    let attrs = dioxus_native::WindowAttributes::default().with_title(title.to_string());
    let cfg = dioxus_native::Config::new()
        .with_window_attributes(attrs)
        .with_font_context(crate::offscreen::embedded_font_context());
    // Before the program's first ask: what the `gpu/*` answerer computes and what the canvas draws share it (EXEC-GPU-7).
    dioxus_native::set_device_hook(Some(crate::game::share_window_device));
    dioxus_native::set_visibility_hook(Some(crate::visibility::sync_layout));
    // Game tick driver: the frame hook (vendored dioxus-native patch,
    // dioxus_application.rs) runs the kernel's tick clock through ClientCore on the vsync
    // cadence so `set`-effect loops advance without waiting on a user event.
    dioxus_native::set_frame_hook(Some(Box::new(|| {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        set_reduced_motion(system_reduced_motion());
        if MOTION_CHANGED.swap(false, Ordering::Relaxed) {
            crate::app::poke_rerender();
        }
        #[cfg(target_os = "android")]
        crate::game::screen::sync();
        #[cfg(feature = "native-http")]
        if crate::app::drive_remote_frame() {
            return;
        }
        if shell::drive_ticks() {
            crate::app::poke_rerender();
        }
    })));
    dioxus_native::launch_cfg(App, vec![], vec![Box::new(orbital_canvas::device::WANTED_FEATURES), Box::new(cfg)]);
    dioxus_native::set_frame_hook(None);
    dioxus_native::set_device_hook(None);
    dioxus_native::set_visibility_hook(None);
}

/// Drive one event from outside a render (used by the `--events` CLI flag and
/// the future headless harness). Mirrors `web::send_event`.
pub fn send_event(event: &str, payload_json: &str) -> Result<(), String> {
    shell::drive_event(event, payload_json)?;
    crate::app::poke_rerender();
    Ok(())
}

/// Snapshot current render state as JSON — same shape as `web::snapshot`.
pub fn snapshot() -> Result<String, String> {
    shell::snapshot_json()
}

/// Current active state-machine state.
pub fn current_state() -> Result<String, String> {
    shell::current_state_string()
}

#[cfg(test)]
mod bundled_tests {
    #[test]
    fn a_carried_file_is_ready_under_its_url_without_a_fetch_and_a_missing_one_fails_the_boot() {
        let url = "https://fonts.test/native-bundled-body.ttf";
        let list = format!(r#"{{"files":[{{"url":"{url}","path":"fonts/0"}}]}}"#);
        let carried = |path: &str| -> Result<Vec<u8>, String> {
            (path == "fonts/0").then(|| b"carried".to_vec()).ok_or_else(|| "no such file".to_string())
        };
        assert_eq!(super::register_bundled_files(&list, carried), Ok(1));
        assert_eq!(orbital_canvas::asset::asset_bytes(url).as_deref(), Some(&b"carried"[..]));
        assert!(!orbital_canvas::asset::faces_loading(), "a carried face is not downloading");
        let missing = |_: &str| -> Result<Vec<u8>, String> { Err("no such file".into()) };
        assert!(super::register_bundled_files(&list, missing).is_err());
        assert_eq!(super::register_bundled_files(r#"{"files":[]}"#, missing), Ok(0), "control: an empty list registers none");
    }
}
