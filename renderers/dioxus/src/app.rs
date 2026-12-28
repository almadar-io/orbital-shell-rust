//! Root Dioxus component + shared-substrate link probe.
//!
//! The root [`App`] component reads the Orbital circuit (`ClientCore`) and the
//! pattern registry from a thread-local [`APP`] cell (wasm is single-threaded)
//! and paints the current `ui_slots` through the Dioxus renderers. User events
//! flow back through an [`EventSink`] (`Callback`) that drives `ClientCore`
//! synchronously and bumps a version signal so Dioxus re-renders — the same
//! closed circuit as the egui web shell, different paint layer.

use crate::client_core::ClientCore;
use crate::recurse;
use crate::registry::DioxusPatternRegistry;
use crate::renderer::{DioxusView, EventSink, NavigationSink};
use dioxus::prelude::*;
use orbital_core::client::client_kernel::ClientIn;
use orbital_core::client::helpers::{resolve_row_set_markers, SlotContent};
use orbital_core::runtime::theme::resolve_preset_key;
use orbital_core::{slot_role, SlotRole, ThemeMode, ThemePresets, Value, ValueMap};
use std::cell::RefCell;
#[cfg(any(
    test,
    all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))),
    all(any(target_os = "android", target_os = "ios"), feature = "native-http")
))]
use orbital_core::runtime::kernel::page_circuit::HostCredential;
#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn spawn_server_leg<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
    finish: impl FnOnce(T) + 'static,
) {
    let (tx, rx) = futures_channel::oneshot::channel();
    #[allow(clippy::disallowed_methods)] // a blocking server HTTP leg: host I/O, never a kernel step
    std::thread::spawn(move || {
        let _ = tx.send(job());
    });
    spawn(async move {
        match rx.await {
            Ok(result) => finish(result),
            Err(_) => tracing::error!(target: "almadar::client", "server worker stopped"),
        }
    });
}

#[cfg(all(
    any(feature = "native-http", feature = "native-audio"),
    not(target_arch = "wasm32")
))]
fn bump(mut version: Signal<u32>) {
    let next = version.peek().wrapping_add(1);
    version.set(next);
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn pump(version: Signal<u32>) {
    let (calls, bridge, painted, sign_in) = APP.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return (Vec::new(), None, false, None);
        };
        let calls = state.core.run();
        let sign_in = state.core.sign_in.take();
        (calls, state.core.bridge(), state.core.take_painted(), sign_in)
    });
    if painted {
        bump(version);
    }
    if let Some(return_to) = sign_in {
        tracing::info!(target: "almadar::client", ?return_to, "the program opened the host's sign-in screen");
        #[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))))]
        desktop_port_sign_in(version);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        mobile_port_sign_in();
        #[cfg(not(any(feature = "native-sign-in", target_os = "android", target_os = "ios")))]
        tracing::error!(target: "almadar::client", "this host has no sign-in");
    }
    if let Some(bridge) = bridge {
        for call in calls {
            let bridge = bridge.clone();
            spawn_server_leg(
                move || call.call(bridge.as_ref()),
                move |answer| {
                    APP.with(|cell| {
                        if let Some(state) = cell.borrow_mut().as_mut() {
                            state.core.answer(answer);
                        }
                    });
                    pump(version);
                },
            );
        }
    }
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn remote_mount(version: Signal<u32>) {
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.core.start(None);
        }
    });
    tracing::info!(target: "almadar::client", "remote mount begun");
    pump(version);
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn remote_control(event: String, source: Option<String>, payload: Value, version: Signal<u32>) {
    let posted = APP.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .and_then(|state| state.core.post_control(&event, source.as_deref(), payload))
    });
    if posted.is_none() {
        tracing::error!(target: "almadar::client", %event, "remote control refused: no circuit");
        return;
    }
    pump(version);
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
fn remote_frame(version: Signal<u32>) {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    mobile_identity_events(version);
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.core.wake_if_due();
        }
    });
    if APP.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|state| state.core.has_awaiting())
    }) {
        bump(version);
    }
    pump(version);
}

/// Everything a running Dioxus Orbital app needs: the shared circuit and the
/// pattern registry that paints its slots.
pub struct AppState {
    /// The ONE event circuit (shared with egui via `orbital-client`).
    pub core: ClientCore,
    /// Dioxus pattern registry (built once at mount from the generated sets).
    pub registry: DioxusPatternRegistry,
    /// Whether this mount delegates server legs over HTTP.
    pub remote: bool,
    /// What answers the kernel's `kv/` asks; unnamed (every ask refused) until the host says where they are kept.
    #[cfg(not(target_arch = "wasm32"))]
    pub kv: orbital_core::runtime::kv_host::KvStores,
}

std::thread_local! {
    /// Mounted app state. `None` before `web::start` mounts a schema.
    pub static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
    /// Re-render poke: the root component's version signal, registered so the
    /// external `web::send_event` (driven from JS, outside a Dioxus render) can
    /// invalidate the component exactly like an in-app click does.
    static VERSION: RefCell<Option<Signal<u32>>> = const { RefCell::new(None) };
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    static FRAME_CALLBACK: RefCell<Option<Callback<()>>> = const { RefCell::new(None) };
    /// Stylesheet texts injected into the document head at mount. Set by the
    /// native (Blitz) shell from `--css` files — Blitz resolves `class:`
    /// attributes against them (almadar.css base + Tailwind utilities). Empty
    /// on web, where CSS arrives via `<link>` in the preview HTML instead.
    pub static CSS_TEXT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Active design-system theme (`@almadar/ui` `[data-theme="…"]` blocks in
    /// the generated preset stylesheet). `None` paints the theme the kernel resolves.
    /// Read by the root `App`
    /// component into the `data-theme` attribute.
    pub static THEME: RefCell<Option<String>> = const { RefCell::new(None) };
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    static REMOTE_PUMPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Bump the root component's version signal (no-op if the app is not mounted).
/// Called by `web::send_event` after driving the circuit so Dioxus repaints.
pub fn poke_rerender() {
    VERSION.with(|v| {
        if let Some(signal) = v.borrow_mut().as_mut() {
            let next = signal.peek().wrapping_add(1);
            signal.set(next);
        }
    });
}

#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub fn drive_remote_frame() -> bool {
    let remote = APP.with(|cell| cell.borrow().as_ref().is_some_and(|state| state.remote));
    if !remote {
        return false;
    }
    FRAME_CALLBACK.with(|cell| {
        if let Some(callback) = cell.borrow().as_ref() {
            callback.call(());
        }
    });
    true
}

/// `slot`'s contents as painted: every row-set marker in a prop is replaced by the rows the kernel's one resolver
/// ([`ClientCore::resolve_rows`]) answers now, re-checked for the current viewer. A repaint of a slot holding a
/// reference (`repaint: "rows-changed"`) replaces its content, and this re-resolves it.
pub fn painted_slot_contents(core: &ClientCore, slot: &str) -> Vec<SlotContent> {
    painted_slot_contents_at(core, slot, web_time::Instant::now())
}

fn painted_slot_contents_at(
    core: &ClientCore,
    slot: &str,
    now: web_time::Instant,
) -> Vec<SlotContent> {
    let mut contents = core.slot_contents(slot);
    if slot == "main" {
        contents.extend(core.awaiting_main_contents(now));
    } else if contents.is_empty() {
        contents.extend(core.awaiting_slot_content(slot, now));
    }
    contents
        .into_iter()
        .map(|content| SlotContent {
            props: resolve_row_set_markers(&content.props, &|reference| {
                core.resolve_rows(reference)
            }),
            ..content
        })
        .collect()
}

/// The per-trait composed content (`@trait.X`) as painted, resolved like [`painted_slot_contents`].
pub fn painted_trait_content(core: &ClientCore) -> ValueMap {
    painted_trait_content_at(core, web_time::Instant::now())
}

fn painted_trait_content_at(core: &ClientCore, now: web_time::Instant) -> ValueMap {
    core.trait_content_with_awaiting(now)
        .iter()
        .map(|(name, content)| {
            (
                name.clone(),
                resolve_row_set_markers(content, &|reference| core.resolve_rows(reference)),
            )
        })
        .collect()
}

/// Why this host could not answer an ask, as the failure route's `kind` and `error` (EXEC-DIST-13).
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct HostAskFailure {
    pub kind: &'static str,
    pub error: String,
}

/// What a host answers an ask with: the value its raw I/O produced, or the refusal and why (EXEC-DIST-13).
#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
pub(crate) type HostAnswer = Result<Value, HostAskFailure>;

/// An ask waiting on this host's answer. A relayed one is a guest's ask arriving inside `program/host-ask`: it carries
/// the inner op and args, and its answer settles the outer ask as the relay's `{ answer }`.
#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
pub(crate) struct Reply {
    ask: orbital_core::client::client_core::PendingHostAsk,
    relayed_from: Option<String>,
}

#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
impl std::ops::Deref for Reply {
    type Target = orbital_core::client::client_core::PendingHostAsk;
    fn deref(&self) -> &Self::Target {
        &self.ask
    }
}

#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
impl From<orbital_core::client::client_core::PendingHostAsk> for Reply {
    fn from(ask: orbital_core::client::client_core::PendingHostAsk) -> Self {
        Self { ask, relayed_from: None }
    }
}

/// Tells the mounted client kernel a host ask finished (`ClientIn::HostAsked`); what it means is the kernel's call (EXEC-IDENTITY-4).
pub fn report_host_asked(op: &str, succeeded: bool) {
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.core.post(ClientIn::HostAsked { op: op.to_string(), succeeded });
        }
    });
}

/// Settle one of the kernel's asks with this host's answer: base's one route (`host_ask_route`) picks the event and
/// payload, and the return runs as an ordinary client dispatch.
#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
fn answer_host_ask(ask: impl Into<Reply>, answer: HostAnswer, version: Signal<u32>) {
    use orbital_core::client::client_core::{host_ask_route, HostAskOutcome};
    let Reply { mut ask, relayed_from } = ask.into();
    let answer = match relayed_from {
        Some(outer_op) => {
            let inner = match answer {
                Err(failure) if failure.kind == "unprovided" => None,
                other => Some(other),
            };
            let wrapped = relay_answer(&ask.op, inner);
            ask.op = outer_op;
            wrapped
        }
        None => answer,
    };
    if let Err(error) = &answer {
        tracing::error!(op = %ask.op, source_trait = %ask.source_trait, kind = error.kind, message = %error.error, "native host ask failed");
    }
    let succeeded = answer.is_ok();
    report_host_asked(&ask.op, succeeded);
    let Some(completion) = ask.completion else {
        APP.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.core.run_blocking();
            }
        });
        bump(version);
        return;
    };
    let outcome = match answer {
        Ok(ok) => HostAskOutcome::Ok { ok },
        Err(error) if error.kind == "unprovided" => HostAskOutcome::for_unanswered(&ask.op),
        Err(error) => HostAskOutcome::Refused { error: error.error, kind: error.kind.to_string() },
    };
    let Some((event, payload)) = host_ask_route(&completion, &outcome) else { return };
    let posted = APP.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        let number = state.core.post_host_completion(&completion, &event, payload)?;
        Some((number, state.remote))
    });
    let Some((_, remote)) = posted else {
        tracing::error!(op = %ask.op, "host-ask return refused: no circuit");
        return;
    };
    #[cfg(feature = "native-http")]
    if remote {
        pump(version);
        return;
    }
    #[cfg(not(feature = "native-http"))]
    let _ = remote;
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.core.run_blocking();
        }
    });
    bump(version);
}

#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn invalid(error: &str) -> HostAskFailure {
    HostAskFailure { kind: "invalid", error: error.to_string() }
}

/// The file types `browser/open-file-picker` knows by extension: the picked file's `type` and what an `accept` token
/// names. A file whose extension is not here has the browser's default type.
const FILE_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("wav", "audio/wav"),
    ("mp3", "audio/mpeg"),
    ("ogg", "audio/ogg"),
    ("flac", "audio/flac"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
    ("pdf", "application/pdf"),
    ("json", "application/json"),
    ("zip", "application/zip"),
    ("txt", "text/plain"),
    ("csv", "text/csv"),
    ("md", "text/markdown"),
    ("html", "text/html"),
];

/// What `browser/open-file-picker` asked for: more than one file, and the extensions its `accept` names.
#[derive(Debug)]
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
struct PickerRequest {
    multiple: bool,
    extensions: Vec<&'static str>,
}

/// One picked file as the dialog answered it.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
struct PickedBytes {
    name: String,
    size: u64,
    /// Absent when the file's metadata could not be read.
    last_modified: Option<u64>,
    bytes: Vec<u8>,
}

/// The options of `browser/open-file-picker`, checked as the web host checks them: at most one object of `multiple`
/// (true or false) and `accept` (one text of types). An `accept` token is an extension (`.png`), an exact type or a
/// `type/*` family; a token naming nothing this host knows adds no extension,
/// and an `accept` that names only such tokens is refused rather than widened to every file. `*/*` is every file.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn parse_picker_request(args: &[serde_json::Value]) -> Result<PickerRequest, String> {
    if args.len() > 1 {
        return Err("browser/open-file-picker takes at most one options object".to_string());
    }
    let options = match args.first() {
        None | Some(serde_json::Value::Null) => return Ok(PickerRequest { multiple: false, extensions: Vec::new() }),
        Some(serde_json::Value::Object(options)) => options,
        Some(_) => return Err("browser/open-file-picker: options is an object { multiple?, accept? }".to_string()),
    };
    let multiple = match options.get("multiple") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(multiple)) => *multiple,
        Some(_) => return Err("browser/open-file-picker: multiple is true or false".to_string()),
    };
    let accept = match options.get("accept") {
        None | Some(serde_json::Value::Null) => "",
        Some(serde_json::Value::String(accept)) => accept.as_str(),
        Some(_) => return Err("browser/open-file-picker: accept is one text of types, such as \"image/*\"".to_string()),
    };
    let mut extensions: Vec<&'static str> = Vec::new();
    for token in accept.split(',').map(str::trim).filter(|token| !token.is_empty()) {
        for (extension, kind) in FILE_TYPES {
            let named = match token.strip_prefix('.') {
                Some(wanted) => wanted.eq_ignore_ascii_case(extension),
                None => match token.strip_suffix("/*") {
                    Some(family) => kind.split('/').next() == Some(family),
                    None => token.eq_ignore_ascii_case(kind),
                },
            };
            if named && !extensions.contains(extension) {
                extensions.push(extension);
            }
        }
    }
    let tokens: Vec<&str> = accept.split(',').map(str::trim).filter(|token| !token.is_empty()).collect();
    if tokens.contains(&"*/*") {
        extensions.clear();
    } else if extensions.is_empty() && !tokens.is_empty() {
        return Err(format!("browser/open-file-picker: this host knows no file type that `{accept}` names"));
    }
    Ok(PickerRequest { multiple, extensions })
}

/// `browser/open-file-picker`'s answer, as the web host answers it: `{ result: { files } }`, each file with its name,
/// size, type (by extension), last-modified milliseconds and its bytes as a base64 data URL.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn picked_files_answer(files: &[PickedBytes]) -> Value {
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|file| {
            let extension = file.name.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase());
            let kind = FILE_TYPES
                .iter()
                .find(|(known, _)| Some(*known) == extension.as_deref())
                .map_or("application/octet-stream", |(_, kind)| kind);
            let mut picked = serde_json::json!({
                "name": file.name,
                "size": file.size,
                "type": kind,
                "content": format!("data:{kind};base64,{}", orbital_core::codec::base64_encode(&file.bytes)),
            });
            if let Some(last_modified) = file.last_modified {
                picked["lastModified"] = serde_json::json!(last_modified);
            }
            picked
        })
        .collect();
    orbital_core::client::helpers::from_json(serde_json::json!({ "result": { "files": files } }))
}

/// `browser/open-file-picker` on the desktop host: the OS file dialog; closing it answers `cancelled`, as the web does.
#[cfg(all(feature = "native-http", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
fn desktop_file_picker_ask(ask: Reply, version: Signal<u32>) {
    let args: Vec<serde_json::Value> = ask.args.iter().map(orbital_core::client::helpers::to_json).collect();
    let request = match parse_picker_request(&args) {
        Ok(request) => request,
        Err(error) => return answer_host_ask(ask, Err(invalid(&error)), version),
    };
    spawn(async move {
        let mut dialog = rfd::AsyncFileDialog::new();
        if !request.extensions.is_empty() {
            dialog = dialog.add_filter("accepted files", &request.extensions);
        }
        let handles = if request.multiple { dialog.pick_files().await } else { dialog.pick_file().await.map(|handle| vec![handle]) };
        let Some(handles) = handles.filter(|handles| !handles.is_empty()) else {
            let error = HostAskFailure { kind: "cancelled", error: "the file picker was closed".to_string() };
            return answer_host_ask(ask, Err(error), version);
        };
        let mut picked = Vec::with_capacity(handles.len());
        for handle in handles {
            let name = handle.file_name();
            let bytes = handle.read().await;
            let last_modified = std::fs::metadata(handle.path())
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|since| u64::try_from(since.as_millis()).ok());
            picked.push(PickedBytes { size: bytes.len() as u64, name, last_modified, bytes });
        }
        answer_host_ask(ask, Ok(picked_files_answer(&picked)), version);
    });
}

/// The inner ask of a `program/host-ask` relay: a guest's client ask, written as text by the guest's kernel.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn parse_relayed_ask(args: &[Value]) -> Result<(String, Vec<Value>), HostAskFailure> {
    let [text] = args else {
        return Err(invalid("program/host-ask takes the ask text a guest wrote"));
    };
    let Some(text) = text.as_str() else {
        return Err(invalid("program/host-ask takes the ask text a guest wrote"));
    };
    let not_a_guest_ask = || invalid("program/host-ask: the ask is not one a guest wrote");
    let ask: orbital_core::host_ask::RelayedAsk = orbital_core::json_value::from_json_str(text).map_err(|_| not_a_guest_ask())?;
    if ask.op == "program/host-ask" {
        return Err(not_a_guest_ask());
    }
    Ok((ask.op, ask.args))
}

/// The asks this host answers on the spot, the same answer whether a trait asked directly or a viewer relays a guest's
/// ask; `None` when the op needs the platform or is not this host's.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn answer_on_the_spot(op: &str, args: &[Value]) -> Option<Result<Value, HostAskFailure>> {
    if op == "host/ask" {
        return contract_answer(args);
    }
    (op == "browser/read-file").then(|| {
        orbital_core::host_ask::picked_file(args).map_err(|(kind, error)| HostAskFailure { kind: kind.as_str(), error: error.to_string() })
    })
}

/// The platform opener: the system browser on a desktop, `ACTION_VIEW` on Android, `openURL` on iOS.
#[cfg(all(any(feature = "native", feature = "native-sign-in"), not(target_arch = "wasm32")))]
fn open_external(address: &str) -> Result<(), String> {
    webbrowser::open(address).map_err(|error| error.to_string())
}

#[cfg(not(all(any(feature = "native", feature = "native-sign-in"), not(target_arch = "wasm32"))))]
fn open_external(_address: &str) -> Result<(), String> {
    Err("this build has no platform opener".to_string())
}

/// The text field a contract's payload must carry; a payload without it is `invalid`.
#[cfg_attr(not(any(feature = "native", feature = "native-sign-in", feature = "native-clipboard")), allow(dead_code))]
fn contract_text<'a>(args: &'a [Value], field: &str) -> Result<&'a str, HostAskFailure> {
    args.get(1)
        .and_then(Value::as_object)
        .and_then(|fields| fields.get(field))
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("host/ask: the payload carries no `{field}` text")))
}

/// The generic `host/ask` (EXEC-DIST-13b) answered by contract name with this host's raw I/O: `OpenExternalUrl` opens the
/// system browser. A contract this host has no I/O for is `None`, which the caller settles as `unprovided`.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn contract_answer(args: &[Value]) -> Option<Result<Value, HostAskFailure>> {
    #[cfg(all(any(feature = "native", feature = "native-sign-in"), not(target_arch = "wasm32")))]
    if args.first().and_then(Value::as_str) == Some("OpenExternalUrl") {
        return Some(contract_text(args, "url").and_then(|url| match open_external(url) {
            Ok(()) => Ok(orbital_core::client::helpers::from_json(serde_json::json!({ "opened": true }))),
            Err(error) => Err(HostAskFailure { kind: "unavailable", error }),
        }));
    }
    #[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
    if args.first().and_then(Value::as_str) == Some("ClipboardWrite") {
        return Some(contract_text(args, "text").and_then(clipboard_write).map(|()| orbital_core::client::helpers::from_json(serde_json::json!({ "written": true }))));
    }
    let _ = args;
    None
}

/// The text `browser/clipboard-write` carries: its one argument.
#[cfg_attr(not(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))), allow(dead_code))]
fn clipboard_write_text(args: &[Value]) -> Result<&str, HostAskFailure> {
    match args {
        [text] => text.as_str().ok_or_else(|| invalid("browser/clipboard-write takes the text to write")),
        _ => Err(invalid("browser/clipboard-write takes the text to write")),
    }
}

#[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
fn clipboard_failure(error: arboard::Error) -> HostAskFailure {
    HostAskFailure { kind: "unavailable", error: error.to_string() }
}

#[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
fn clipboard_write(text: &str) -> Result<(), HostAskFailure> {
    arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text.to_string())).map_err(clipboard_failure)
}

/// `browser/clipboard-read` answers `{ text }` from the system clipboard; `browser/clipboard-write` writes its text
/// there and answers `{ text }`.
#[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
fn clipboard_answer(op: &str, args: &[Value]) -> Result<Value, HostAskFailure> {
    let text = if op == "browser/clipboard-write" {
        let text = clipboard_write_text(args)?.to_string();
        clipboard_write(&text)?;
        text
    } else {
        arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()).map_err(clipboard_failure)?
    };
    Ok(orbital_core::client::helpers::from_json(serde_json::json!({ "text": text })))
}

/// Where this host answers an ask, by op name: the one table the host-ask loop reads.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostAskRoute {
    Relay,
    OnTheSpot,
    /// The kernel's own store answerer, over the folder this host keeps the program's state in.
    #[cfg(not(target_arch = "wasm32"))]
    Kv,
    #[cfg(feature = "native-audio")]
    Audio,
    #[cfg(all(feature = "native-http", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
    FilePicker,
    #[cfg(any(
        all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))),
        all(any(target_os = "android", target_os = "ios"), feature = "native-http")
    ))]
    Identity,
    /// A browser or device capability this host has no I/O for: refused as `unavailable`, with this reason.
    Refused(&'static str),
    #[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
    Clipboard,
    Unanswered,
}

#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn route_of(op: &str) -> HostAskRoute {
    match op {
        "program/host-ask" => HostAskRoute::Relay,
        "host/ask" | "browser/read-file" => HostAskRoute::OnTheSpot,
        #[cfg(not(target_arch = "wasm32"))]
        _ if op.starts_with("kv/") => HostAskRoute::Kv,
        #[cfg(feature = "native-audio")]
        _ if op.starts_with("audio/") => HostAskRoute::Audio,
        #[cfg(all(feature = "native-http", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
        "browser/open-file-picker" => HostAskRoute::FilePicker,
        #[cfg(any(
            all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))),
            all(any(target_os = "android", target_os = "ios"), feature = "native-http")
        ))]
        "auth/sign-in" | "auth/sign-out" => HostAskRoute::Identity,
        #[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
        "browser/clipboard-read" | "browser/clipboard-write" => HostAskRoute::Clipboard,
        #[cfg(not(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))))]
        "browser/clipboard-read" | "browser/clipboard-write" => {
            HostAskRoute::Refused("this desktop build links no clipboard: add `arboard` under a `native-clipboard` feature")
        }
        _ if op.starts_with("browser/tab-") => HostAskRoute::Refused("browser tabs belong to a browser host: the desktop host has none"),
        "browser/geolocation-current" => HostAskRoute::Refused("the desktop host has no location source"),
        "browser/camera-capture" => HostAskRoute::Refused("the desktop host has no camera capture"),
        "browser/push-subscribe" => HostAskRoute::Refused("the desktop host has no push service"),
        "browser/scan-code" => HostAskRoute::Refused("the desktop host has no code scanner"),
        "browser/beacon" => HostAskRoute::Refused("the desktop host has no page unload beacon"),
        "browser/embed" => HostAskRoute::Refused("the desktop host has no embedded browser frame"),
        "browser/page-facts" => HostAskRoute::Refused("the desktop host has no browser page to read facts from"),
        "browser/prompt" => HostAskRoute::Refused("the desktop host has no browser prompt dialog"),
        "auth/consent" => HostAskRoute::Refused("the desktop host has no consent surface: consent is a browser page"),
        "os/audio-in" => HostAskRoute::Refused("the desktop host has no audio input capture"),
        "os/video-decode" => HostAskRoute::Refused("the desktop host has no video decoder"),
        "os/video-feed" => HostAskRoute::Refused("the desktop host has no video feed"),
        _ => HostAskRoute::Unanswered,
    }
}

#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn unanswered(op: &str) -> HostAskFailure {
    HostAskFailure {
        kind: "unprovided",
        error: format!("native host has no action for host-ask `{op}`"),
    }
}

/// What `program/host-ask` answers: `{ answer }`, the inner ask's outcome written as text (`{ ok }`, `{ error, kind }`,
/// or `{ unprovided }` naming an op this host has no action for), which the guest's opener returns into the guest.
#[cfg_attr(not(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32"))), allow(dead_code))]
fn relay_answer(op: &str, inner: Option<Result<Value, HostAskFailure>>) -> Result<Value, HostAskFailure> {
    use orbital_core::client::client_core::HostAskOutcome;
    let outcome = match inner {
        Some(Ok(ok)) => HostAskOutcome::Ok { ok },
        Some(Err(failure)) => HostAskOutcome::Refused { error: failure.error, kind: failure.kind.to_string() },
        None => HostAskOutcome::for_unanswered(op),
    };
    let text = serde_json::to_string(&outcome).map_err(|e| invalid(&format!("program/host-ask: the answer is not JSON: {e}")))?;
    Ok(orbital_core::client::helpers::from_json(serde_json::json!({ "answer": text })))
}

#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
fn kv_answer(op: &str, args: &[Value]) -> HostAnswer {
    let asked = orbital_core::runtime::os::OsOp::from_name(op).ok_or_else(|| unanswered(op))?;
    APP.with(|cell| {
        let app = cell.borrow();
        let state = app.as_ref().ok_or_else(|| HostAskFailure { kind: "unavailable", error: format!("{op}: no program is mounted") })?;
        state.kv.answer_host_ask(asked, args).map_err(|e| HostAskFailure { kind: e.kind.failure().as_str(), error: e.message })
    })
}

/// `program/host-ask`: the inner ask goes through this host's own answer path, unchanged; its answer settles the outer
/// ask as `{ answer }`. An op this host has no route for is `unprovided`.
#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
fn relay_host_ask(ask: Reply, version: Signal<u32>) {
    let (op, args) = match parse_relayed_ask(&ask.args) {
        Ok(inner) => inner,
        Err(error) => return answer_host_ask(ask, Err(error), version),
    };
    // A relayed `kv/` ask has passed no kv grant of this program.
    if matches!(route_of(&op), HostAskRoute::Unanswered | HostAskRoute::Kv) {
        return answer_host_ask(ask, relay_answer(&op, None), version);
    }
    let Reply { ask, .. } = ask;
    let outer_op = ask.op.clone();
    let inner = orbital_core::client::client_core::PendingHostAsk { source_trait: ask.source_trait, op, args, completion: ask.completion };
    dispatch_host_ask(Reply { ask: inner, relayed_from: Some(outer_op) }, version);
}

/// Answer one ask by its route: the one table [`route_of`] names, whether a trait asked directly or a viewer relays.
#[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
fn dispatch_host_ask(ask: Reply, version: Signal<u32>) {
    match route_of(&ask.op) {
        HostAskRoute::Relay => relay_host_ask(ask, version),
        HostAskRoute::OnTheSpot => {
            let result = answer_on_the_spot(&ask.op, &ask.args).unwrap_or_else(|| Err(unanswered(&ask.op)));
            answer_host_ask(ask, result, version);
        }
        HostAskRoute::Kv => {
            let result = kv_answer(&ask.op, &ask.args);
            answer_host_ask(ask, result, version);
        }
        #[cfg(feature = "native-audio")]
        HostAskRoute::Audio => {
            let answer = crate::audio::host_ask(ask.op.clone(), ask.args.clone());
            spawn(async move {
                let result = answer.await.unwrap_or_else(|_| {
                    Err(crate::audio::AudioFailure {
                        kind: "unavailable",
                        error: "native audio worker stopped before answering".into(),
                    })
                });
                let result = result.map_err(|failure| HostAskFailure { kind: failure.kind, error: failure.error });
                answer_host_ask(ask, result, version);
            });
        }
        #[cfg(all(feature = "native-http", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
        HostAskRoute::FilePicker => desktop_file_picker_ask(ask, version),
        #[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))))]
        HostAskRoute::Identity => desktop_identity_ask(ask, version),
        #[cfg(all(any(target_os = "android", target_os = "ios"), feature = "native-http"))]
        HostAskRoute::Identity => mobile_identity_ask(ask, version),
        #[cfg(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))))]
        HostAskRoute::Clipboard => {
            let result = clipboard_answer(&ask.op, &ask.args);
            answer_host_ask(ask, result, version);
        }
        HostAskRoute::Refused(reason) => answer_host_ask(ask, Err(HostAskFailure { kind: "unavailable", error: reason.to_string() }), version),
        HostAskRoute::Unanswered => {
            let error = unanswered(&ask.op);
            answer_host_ask(ask, Err(error), version);
        }
    }
}

/// `auth/sign-in { method: google }` and `auth/sign-out` on the desktop host: the browser hand-off and the keychain
/// (`sign_in::desktop`); the token goes to the transport's bearer slot and never to the program.
#[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
fn desktop_identity_ask(ask: Reply, version: Signal<u32>) {
    use crate::sign_in::desktop;
    let Some(site) = desktop::site().map(str::to_string) else {
        let error = HostAskFailure { kind: "unavailable", error: "this desktop app was started with no --sign-in-site".into() };
        return answer_host_ask(ask, Err(error), version);
    };
    let Some(kernel) = APP.with(|cell| cell.borrow().as_ref().and_then(|state| state.core.bridge())) else {
        let error = HostAskFailure { kind: "unavailable", error: "no server bridge to sign in".into() };
        return answer_host_ask(ask, Err(error), version);
    };
    if ask.op == "auth/sign-out" {
        desktop::end(&site, kernel.as_ref());
        return answer_host_ask(ask, Ok(Value::Null), version);
    }
    let method = ask.args.first().and_then(Value::as_object).and_then(|request| request.get("method")).and_then(Value::as_str).map(str::to_string);
    if method.as_deref() != Some("google") {
        let error = HostAskFailure { kind: "invalid", error: format!("the desktop host signs in with method google, not {}", method.unwrap_or_default()) };
        return answer_host_ask(ask, Err(error), version);
    }
    spawn_server_leg(
        move || desktop::sign_in(&site).map(|signed| (site, signed)),
        move |result| match result {
            Ok((site, (viewer, tokens))) => {
                desktop_hold_tokens(site, kernel, tokens, version);
                answer_host_ask(ask, Ok(viewer.answer()), version);
                desktop_tell_credential(HostCredential::Held, Some(viewer.uid));
                pump(version);
            }
            Err(error) => answer_host_ask(ask, Err(HostAskFailure { kind: "cancelled", error }), version),
        },
    );
}

#[cfg(any(
    all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))),
    all(any(target_os = "android", target_os = "ios"), feature = "native-http")
))]
std::thread_local! {
    static PORT_SIGN_IN_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The kernel's port opened the host's own sign-in screen (`ClientCore.sign_in`): run the desktop browser sign-in once,
/// then tell the port the credential is held (it opens the page the viewer was sent from), and pump.
#[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
fn desktop_port_sign_in(version: Signal<u32>) {
    use crate::sign_in::desktop;
    if PORT_SIGN_IN_OPEN.with(|open| open.replace(true)) {
        return;
    }
    let Some(site) = desktop::site().map(str::to_string) else {
        PORT_SIGN_IN_OPEN.with(|open| open.set(false));
        tracing::error!(target: "almadar::client", "sign-in: this desktop app was started with no --sign-in-site");
        return;
    };
    let Some(kernel) = APP.with(|cell| cell.borrow().as_ref().and_then(|state| state.core.bridge())) else {
        PORT_SIGN_IN_OPEN.with(|open| open.set(false));
        tracing::error!(target: "almadar::client", "sign-in: no server bridge to sign in");
        return;
    };
    spawn_server_leg(
        move || desktop::sign_in(&site).map(|signed| (site, signed)),
        move |result| {
            PORT_SIGN_IN_OPEN.with(|open| open.set(false));
            match result {
                Ok((site, (viewer, tokens))) => {
                    desktop_hold_tokens(site, kernel, tokens, version);
                    desktop_tell_credential(HostCredential::Held, Some(viewer.uid));
                    pump(version);
                }
                Err(error) => tracing::error!(target: "almadar::client", %error, "sign-in: the viewer did not sign in"),
            }
        },
    );
}

/// A viewer the keychain remembers is signed in again at launch, before the first mount: one renewal, then the bearer
/// is held and kept fresh. With nothing remembered, or a renewal the provider refuses, the app starts signed out.
#[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
fn desktop_restore_sign_in(version: Signal<u32>) {
    use crate::sign_in::desktop;
    let Some(site) = desktop::site().map(str::to_string) else { return };
    let Some(refresh) = desktop::recall(&site) else { return };
    let Some(kernel) = APP.with(|cell| cell.borrow().as_ref().and_then(|state| state.core.bridge())) else { return };
    match desktop::renew(&site, &refresh) {
        Ok(renewed) => {
            let subject = crate::sign_in::viewer_of(&renewed.tokens.id_token).ok().map(|viewer| viewer.uid);
            desktop_hold_tokens(site, kernel, renewed.tokens, version);
            desktop_tell_credential(HostCredential::Held, subject);
        }
        Err(error) => {
            tracing::warn!(%error, "sign-in: the remembered viewer could not be renewed; starting signed out");
            desktop::forget(&site);
        }
    }
}

/// Hold a sign-in's tokens and renew them until it ends; a renewal that fails tells the kernel the credential is gone.
#[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
fn desktop_hold_tokens(
    site: String,
    kernel: std::sync::Arc<dyn orbital_core::client::bridge::ServerBridge>,
    tokens: crate::sign_in::DeviceTokens,
    version: Signal<u32>,
) {
    use crate::sign_in::desktop;
    let sign_in = desktop::begin(&site, kernel.as_ref(), &tokens);
    spawn_server_leg(
        move || desktop::keep_fresh(&site, kernel.as_ref(), tokens, sign_in),
        move |lost| {
            if lost && desktop::is_current(sign_in) {
                desktop_tell_credential(HostCredential::Absent, None);
                pump(version);
            }
        },
    );
}

#[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))))]
fn desktop_tell_credential(credential: HostCredential, subject: Option<String>) {
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            tell_credential(&mut state.core, credential, subject);
        }
    });
}

/// The one place a host tells the kernel whether it holds a credential (`ClientIn::Credential`).
#[cfg(any(
    test,
    all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))),
    all(any(target_os = "android", target_os = "ios"), feature = "native-http")
))]
fn tell_credential(core: &mut ClientCore, credential: HostCredential, subject: Option<String>) {
    core.post(ClientIn::Credential { credential, subject });
}

/// What the mobile platform side reported, told to the kernel as the desktop host tells it.
#[cfg(any(test, all(any(target_os = "android", target_os = "ios"), feature = "native-http")))]
fn tell_sign_in(core: &mut ClientCore, events: &[crate::mobile_sign_in::SignInEvent]) {
    for (credential, subject) in events.iter().filter_map(crate::mobile_sign_in::SignInEvent::credential) {
        tell_credential(core, credential, subject);
    }
}

#[cfg(all(any(target_os = "android", target_os = "ios"), feature = "native-http"))]
std::thread_local! {
    /// The `auth/sign-in` or `auth/sign-out` ask waiting on the platform side's answer.
    static MOBILE_IDENTITY_ASK: RefCell<Option<Reply>> = const { RefCell::new(None) };
}

/// `auth/sign-in { method: google }` and `auth/sign-out` on Android and iOS: the template's `OrbitalSignIn` answers through
/// [`mobile_identity_events`]; a second ask while one waits is refused.
#[cfg(all(any(target_os = "android", target_os = "ios"), feature = "native-http"))]
fn mobile_identity_ask(ask: Reply, version: Signal<u32>) {
    if MOBILE_IDENTITY_ASK.with(|cell| cell.borrow().is_some()) || (ask.op == "auth/sign-in" && PORT_SIGN_IN_OPEN.with(std::cell::Cell::get)) {
        let error = HostAskFailure { kind: "unavailable", error: "a sign-in is already in progress".into() };
        return answer_host_ask(ask, Err(error), version);
    }
    if ask.op == "auth/sign-in" {
        let method = ask.args.first().and_then(Value::as_object).and_then(|request| request.get("method")).and_then(Value::as_str).map(str::to_string);
        if method.as_deref() != Some("google") {
            let error = HostAskFailure { kind: "invalid", error: format!("the mobile host signs in with method google, not {}", method.unwrap_or_default()) };
            return answer_host_ask(ask, Err(error), version);
        }
    }
    let started = if ask.op == "auth/sign-in" { crate::mobile_sign_in::request_sign_in() } else { crate::mobile_sign_in::request_sign_out() };
    match started {
        Ok(()) => MOBILE_IDENTITY_ASK.with(|cell| *cell.borrow_mut() = Some(ask)),
        Err(error) => answer_host_ask(ask, Err(HostAskFailure { kind: "unavailable", error }), version),
    }
}

/// The kernel's port opened the host's own sign-in screen (`ClientCore.sign_in`): on a phone that is the platform's
/// sign-in sheet. Its report reaches the kernel through [`mobile_identity_events`].
#[cfg(all(any(target_os = "android", target_os = "ios"), feature = "native-http"))]
fn mobile_port_sign_in() {
    let asked = MOBILE_IDENTITY_ASK.with(|cell| cell.borrow().as_ref().is_some_and(|ask| ask.op == "auth/sign-in"));
    if asked || PORT_SIGN_IN_OPEN.with(|open| open.replace(true)) {
        return;
    }
    if let Err(error) = crate::mobile_sign_in::request_sign_in() {
        PORT_SIGN_IN_OPEN.with(|open| open.set(false));
        tracing::error!(target: "almadar::client", %error, "sign-in: the platform sign-in did not start");
    }
}

/// Apply what the platform side reported: the bearer follows every token, a waiting ask is answered, then the kernel is
/// told of the credential.
#[cfg(all(any(target_os = "android", target_os = "ios"), feature = "native-http"))]
fn mobile_identity_events(version: Signal<u32>) {
    use crate::mobile_sign_in::SignInEvent;
    let events = crate::mobile_sign_in::drain();
    if events.is_empty() {
        return;
    }
    let kernel = APP.with(|cell| cell.borrow().as_ref().and_then(|state| state.core.bridge()));
    for event in events.iter().cloned() {
        match event {
            SignInEvent::Token(token) => {
                if let Some(kernel) = &kernel {
                    kernel.set_bearer(token);
                }
            }
            SignInEvent::SignedIn { uid, email, display_name, id_token } => {
                if let Some(kernel) = &kernel {
                    kernel.set_bearer(Some(id_token));
                }
                let viewer = crate::sign_in::Viewer { uid, email, display_name, expires_at_secs: 0 };
                PORT_SIGN_IN_OPEN.with(|open| open.set(false));
                if let Some(ask) = MOBILE_IDENTITY_ASK.with(|cell| cell.borrow_mut().take()) {
                    answer_host_ask(ask, Ok(viewer.answer()), version);
                }
            }
            SignInEvent::Failed { kind, message } => {
                PORT_SIGN_IN_OPEN.with(|open| open.set(false));
                if let Some(ask) = MOBILE_IDENTITY_ASK.with(|cell| cell.borrow_mut().take()) {
                    answer_host_ask(ask, Err(HostAskFailure { kind: kind.as_str(), error: message }), version);
                } else {
                    tracing::error!(target: "almadar::client", kind = kind.as_str(), %message, "sign-in: the viewer did not sign in");
                }
            }
            SignInEvent::SignedOut => {
                if let Some(kernel) = &kernel {
                    kernel.set_bearer(None);
                }
                if let Some(ask) = MOBILE_IDENTITY_ASK.with(|cell| cell.borrow_mut().take()) {
                    answer_host_ask(ask, Ok(Value::Null), version);
                }
            }
        }
    }
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            tell_sign_in(&mut state.core, &events);
        }
    });
}

fn effective_theme(core: &ClientCore, host_theme: Option<&str>) -> (String, ThemeMode) {
    if let Some(key) = host_theme {
        return (
            key.to_string(),
            resolve_preset_key(ThemePresets::installed(), key).mode,
        );
    }
    if let Some(theme) = core.resolved_theme() {
        return (theme.key, theme.mode);
    }
    let mode = ThemeMode::default();
    (orbital_core::runtime::theme::resolve_theme_default_key(ThemePresets::installed(), mode), mode)
}

#[component]
pub fn App() -> Element {
    let mut version = use_signal(|| 0u32);
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    let viewport_width =
        try_use_context::<dioxus_native::NativeViewport>().map(|viewport| viewport.width() as f64);
    #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
    let viewport_width = None;
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use_effect(move || {
        let remote = APP.with(|cell| cell.borrow().as_ref().is_some_and(|state| state.remote));
        if remote {
            #[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))))]
            desktop_restore_sign_in(version);
            remote_mount(version);
        }
    });
    // Register the version signal for external pokes and subscribe to it.
    VERSION.with(|v| *v.borrow_mut() = Some(version));
    // A landed answer redraws the window; the frame hook `native::open_window` installs then runs the core
    // (`shell::drive_ticks`, or `remote_frame`), which drains it.
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    use_hook(|| {
        APP.with(|cell| {
            if let Some(state) = cell.borrow().as_ref() {
                state.core.on_landed(std::sync::Arc::new(dioxus_native::wake_layout));
            }
        })
    });
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    FRAME_CALLBACK
        .with(|cell| *cell.borrow_mut() = Some(use_callback(move |()| remote_frame(version))));
    // The page is gone before the window's last frame.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    use_drop(|| FRAME_CALLBACK.with(|cell| *cell.borrow_mut() = None));
    let _tick = *version.read();
    // an `external` navigate: the address opens in the system browser and the app page stays
    use_effect(move || {
        let _tick = *version.read();
        let opens = APP.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .map(|state| std::mem::take(&mut state.core.pending_external_opens))
                .unwrap_or_default()
        });
        for address in opens {
            if let Err(error) = open_external(&address) {
                tracing::error!(target: "almadar::client", address = %address, %error, "external navigate refused: the address did not open");
            }
        }
    });
    #[cfg(all(any(feature = "native-audio", feature = "native-http"), not(target_arch = "wasm32")))]
    use_effect(move || {
        let _tick = *version.read();
        let asks = APP.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .map(|state| std::mem::take(&mut state.core.pending_host_asks))
                .unwrap_or_default()
        });
        for ask in asks {
            dispatch_host_ask(ask.into(), version);
        }
    });

    // A control dispatches as the trait whose content rendered it (the egui shell's
    // `RenderContext::queue_event`), the active trait when the content carries no source.
    let routed = use_callback(
        move |(event, source, payload): (String, Option<String>, Value)| {
            #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
            if APP.with(|cell| cell.borrow().as_ref().is_some_and(|state| state.remote)) {
                remote_control(event, source, payload, version);
                return;
            }
            APP.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    state
                        .core
                        .dispatch_control(&event, source.as_deref(), payload);
                }
            });
            let next = version.peek().wrapping_add(1);
            version.set(next);
        },
    );
    let navigate: NavigationSink = use_callback(move |path: String| {
        let remote = APP.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(state) = borrow.as_mut() else {
                return false;
            };
            state.core.post(ClientIn::Navigate { path, params: None, crumb: None, replace: None });
            state.remote
        });
        #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
        if remote {
            pump(version);
            return;
        }
        #[cfg(not(all(feature = "native-http", not(target_arch = "wasm32"))))]
        let _ = remote;
        APP.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.core.run_blocking();
            }
        });
        let next = version.peek().wrapping_add(1);
        version.set(next);
    });
    let retry: Callback<()> = use_callback(move |()| {
        let remote = APP.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(state) = borrow.as_mut() else {
                return false;
            };
            state.core.retry();
            state.remote
        });
        #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
        if remote {
            pump(version);
            return;
        }
        #[cfg(not(all(feature = "native-http", not(target_arch = "wasm32"))))]
        let _ = remote;
        APP.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.core.run_blocking();
            }
        });
        let next = version.peek().wrapping_add(1);
        version.set(next);
    });
    let toggle_theme: Callback<()> = use_callback(move |()| {
        let changed = APP.with(|cell| {
            let borrow = cell.borrow();
            let Some(state) = borrow.as_ref() else {
                return false;
            };
            if state.core.kernel().is_none() {
                return false;
            }
            let host_theme = THEME.with(|theme| theme.borrow().clone());
            let (_, current_mode) = effective_theme(&state.core, host_theme.as_deref());
            let next_mode = match current_mode {
                ThemeMode::Light => ThemeMode::Dark,
                ThemeMode::Dark => ThemeMode::Light,
            };
            state.core.set_theme_mode(next_mode);
            if let Some(key) = host_theme {
                let base = resolve_preset_key(ThemePresets::installed(), &key).base;
                THEME.with(|theme| {
                    *theme.borrow_mut() = Some(format!("{base}-{}", next_mode.as_str()));
                });
            }
            true
        });
        if changed {
            let next = version.peek().wrapping_add(1);
            version.set(next);
        }
    });
    // One sink per source trait, made once: a callback made per render lives as long as this root scope.
    let bound = use_hook(|| {
        std::rc::Rc::new(RefCell::new(std::collections::HashMap::<
            Option<String>,
            EventSink,
        >::new()))
    });
    let source_sink = use_callback(move |source: Option<String>| -> EventSink {
        *bound.borrow_mut().entry(source.clone()).or_insert_with(|| {
            Callback::new(move |(event, payload): (String, Value)| {
                routed.call((event, source.clone(), payload))
            })
        })
    });
    let sink = source_sink.call(None);

    APP.with(|cell| {
        let borrow = cell.borrow();
        let Some(state) = borrow.as_ref() else {
            return rsx! {
                div { class: "almadar-orbital-dioxus",
                    p { "Orbital · Dioxus — no schema mounted" }
                }
            };
        };
        let core = &state.core;
        let registry = &state.registry;
        let orbital = core.orbital_name();
        let now = web_time::Instant::now();
        let mut slot_names: Vec<String> = core.ui_slots.keys().cloned().collect();
        slot_names.extend(core.awaiting_slot_contents(now).into_iter().map(|(slot, _)| slot));
        slot_names.push("sidebar".into());
        slot_names.push("main".into());
        slot_names.sort_by_cached_key(|name| slot_paint_rank(name));
        slot_names.dedup();
        let (layout_slots, overlay_slots): (Vec<String>, Vec<String>) = slot_names
            .into_iter()
            .partition(|name| in_layout_row(name));

        let trait_content = painted_trait_content_at(core, now);
        let host_theme = THEME.with(|theme| theme.borrow().clone());
        let (theme, theme_mode) = effective_theme(core, host_theme.as_deref());
        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        let reduced_motion = crate::native::reduced_motion();
        #[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
        let reduced_motion = false;
        let locale = core.locale();
        let messages = locale
            .as_ref()
            .and_then(|locale| core.schema.messages.as_ref()?.get(locale).cloned())
            .unwrap_or_default();
        crate::i18n::set_locale(locale, messages);
        let view = DioxusView {
            trait_name: &core.current_trait_name,
            orbital_name: &orbital,
            current_state: &core.current_state,
            entities: &core.entities,
            trait_content: &trait_content,
            source_trait: None,
            sink: Some(sink),
            source_sink,
            navigate: Some(navigate),
            dock: None,
            viewport_width,
            canvas_theme: core.canvas_theme(),
            theme_mode: Some(theme_mode),
            toggle_theme: core.kernel().map(|_| toggle_theme),
        };

        let css_texts = CSS_TEXT.with(|c| c.borrow().clone());
        rsx! {
            for (i, css) in css_texts.iter().enumerate() {
                document::Style { key: "almadar-css-{i}", href: "almadar-css-{i}", "{css}" }
            }
            // The web client's root scroll box (`OrbPreview height="100dvh"`): the page's `h-full` resolves against it.
            document::Style { href: "almadar-viewport-root", "html, body, #main {{ height: 100%; margin: 0; }}" }
            div { style: "height:100%",
            div { class: "almadar-orbital-dioxus h-full min-h-full bg-background surface-page text-foreground", "data-state": "{core.current_state}", "data-theme": "{theme}", "data-reduced-motion": "{reduced_motion}",
                div { class: "ui-slot-renderer relative flex h-full min-h-full flex-col",
                    div { class: "flex min-h-full flex-1 flex-col lg:flex-row",
                        for slot_name in layout_slots.iter() {
                            div { key: "{slot_name}", class: "{slot_wrapper_class(slot_name)}", "data-slot": "{slot_name}",
                                {keyed_slot_entries(slot_name, &painted_slot_contents_at(core, slot_name, now), |sc| in_trait_scope(sc.source_trait.as_deref(), paint_slot_content(registry, sc, &view.for_source(sc.source_trait.clone(), source_sink.call(sc.source_trait.clone())))))}
                                if slot_name == "main" {
                                    if let Some(refusal) = core.circuit_fault_content() {
                                        {paint_refusal(&refusal)}
                                    }
                                    if let Some(fault) = core.mount_fault_content() {
                                        {paint_refusal(&fault)}
                                    }
                                    if let Some(notice) = core.notice {
                                        div { class: "p-4 text-destructive", role: "alert",
                                            div { "{crate::i18n::t(notice.message_key)}" }
                                            button { onclick: move |_| retry.call(()), {crate::i18n::t("error.retry")} }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    for slot_name in overlay_slots.iter() {
                        div { key: "{slot_name}", class: "{slot_wrapper_class(slot_name)}", "data-slot": "{slot_name}",
                            {keyed_slot_entries(slot_name, &painted_slot_contents_at(core, slot_name, now), |sc| in_trait_scope(sc.source_trait.as_deref(), paint_slot_content(registry, sc, &view.for_source(sc.source_trait.clone(), source_sink.call(sc.source_trait.clone())))))}
                        }
                    }
                }
            }
            }
        }
    })
}

/// Each entry of `slot` under its own key ([`SlotContent::key`]): the same trait's repaint reconciles, another trait's
/// entry mounts afresh, so a page's canvas never inherits another page's reported size, text and origins.
fn keyed_slot_entries(slot: &str, contents: &[SlotContent], paint: impl Fn(&SlotContent) -> Element) -> Element {
    rsx! {
        for (index, sc) in contents.iter().enumerate() {
            Fragment { key: "{sc.key(slot)}-{index}", {paint(sc)} }
        }
    }
}

/// One slot entry: a bare `@trait.X` embed paints that trait's content, any other entry its pattern.
fn paint_slot_content(
    registry: &DioxusPatternRegistry,
    content: &SlotContent,
    view: &DioxusView<'_>,
) -> Element {
    match &content.props {
        Value::String(_) => view.render_node(registry, &content.props),
        props => registry.render_spec(props, content.entity.as_ref(), view),
    }
}

/// `content` inside its source trait's presence wrapper: the host reports the trait on or off screen from where the
/// wrapper's boxes lay out (the web's `TraitScopeProvider`).
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
fn in_trait_scope(source: Option<&str>, content: Element) -> Element {
    match source {
        Some(source) => rsx! { PresenceScope { source: source.to_string(), {content} } },
        None => content,
    }
}

#[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
fn in_trait_scope(_source: Option<&str>, content: Element) -> Element {
    content
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
std::thread_local! {
    static PRESENCE: RefCell<crate::visibility::PresenceBoxes> = RefCell::new(crate::visibility::PresenceBoxes::new());
}

/// Record one wrapper's visibility and post every trait whose on-screen state changed (`ClientCore::report_presence`).
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
fn report_presence(source: &str, id: usize, visible: Option<bool>) {
    PRESENCE.with(|presence| {
        let mut presence = presence.borrow_mut();
        let boxes = crate::visibility::note_presence(&mut presence, source, id, visible);
        APP.with(|cell| {
            if let Ok(mut borrow) = cell.try_borrow_mut() {
                if let Some(state) = borrow.as_mut() {
                    state.core.report_presence(&boxes);
                }
            }
        });
    });
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
#[component]
fn PresenceScope(source: String, children: Element) -> Element {
    let (id, snapshot) = crate::visibility::use_visibility();
    let watched = source.clone();
    use_effect(move || {
        let visible = crate::visibility::presence_of(*snapshot.read());
        report_presence(&watched, id, visible);
    });
    let dropped = source.clone();
    use_drop(move || report_presence(&dropped, id, None));
    rsx! { div { class: "contents", "data-orbital-visibility": "{id}", {children} } }
}

/// A refused circuit or mount as the host's own notice: the kernel's title and message, never a pattern component.
fn paint_refusal(content: &SlotContent) -> Element {
    let text = |key: &str| {
        content.props.as_object().and_then(|fields| fields.get(key)).and_then(Value::as_str).unwrap_or("").to_string()
    };
    let (title, message, test_id) = (text("title"), text("message"), text("data-testid"));
    rsx! {
        div { class: "p-4 text-destructive", role: "alert", "data-testid": "{test_id}",
            if !title.is_empty() {
                div { class: "font-semibold", "{title}" }
            }
            div { "{message}" }
        }
    }
}

/// Whether `slot` sits in the sidebar/main row (the web's `flex min-h-full flex-col lg:flex-row`).
fn in_layout_row(slot: &str) -> bool {
    matches!(slot_role(slot), SlotRole::Sidebar | SlotRole::Main)
}

/// Paint order of the web's `UISlotRenderer`: the sidebar/main row, then dock, modal, drawer, overlay, center,
/// toast, hud-top, hud-bottom, floating; any other slot follows by its role, then by name.
fn slot_paint_rank(slot: &str) -> (u8, u8, String) {
    let role = slot_role(slot);
    let group = match role {
        SlotRole::Sidebar => 0,
        SlotRole::Main => 1,
        _ => 2,
    };
    let within = match (role, slot) {
        (SlotRole::Sidebar | SlotRole::Main, "sidebar" | "main") => 0,
        (SlotRole::Sidebar | SlotRole::Main, _) => 1,
        (_, "dock") => 0,
        (_, "modal") => 1,
        (_, "drawer") => 2,
        (_, "overlay") => 3,
        (_, "center") => 4,
        (_, "toast") => 5,
        (_, "hud-top") => 6,
        (_, "hud-bottom") => 7,
        (_, "floating") => 8,
        (SlotRole::Modal, _) => 1,
        (SlotRole::Drawer, _) => 2,
        (SlotRole::Overlay, _) => 3,
        (SlotRole::Toast, _) => 5,
        (SlotRole::HudTop, _) => 6,
        (SlotRole::HudBottom, _) => 7,
        (SlotRole::Floating, _) => 8,
        _ => 9,
    };
    (group, within, slot.to_string())
}

/// The wrapper classes the web's `UISlotRenderer` gives `slot`, chosen by core's `slot_role`.
fn slot_wrapper_class(slot: &str) -> String {
    let region = match slot_role(slot) {
        SlotRole::Sidebar => "ui-slot-sidebar min-w-0 lg:shrink-0",
        SlotRole::Main => "ui-slot-main flex-1 min-w-0 min-h-[200px]",
        SlotRole::HudTop => "fixed top-0 inset-x-0 z-40",
        SlotRole::HudBottom => "fixed bottom-0 inset-x-0 z-40",
        SlotRole::Floating => "fixed z-50",
        _ => "",
    };
    format!("ui-slot ui-slot-{slot} {region}")
        .trim_end()
        .to_string()
}

/// Compile-time proof that the shared substrate links into this crate without
/// egui. Called nowhere at runtime; if it type-checks, the seam holds.
pub fn probe_shared_substrate() {
    let _circuit = std::any::type_name::<crate::client_core::ClientCore>();
    let _ctx = std::any::type_name::<crate::RenderContext<'_>>();
    let _peer = recurse::trait_ref_name("@trait.Search");
}

#[cfg(test)]
mod tests {
    use super::{
        answer_on_the_spot, clipboard_write_text, route_of, unanswered, HostAskRoute, in_layout_row, keyed_slot_entries, parse_relayed_ask, relay_answer, slot_paint_rank,
        slot_wrapper_class,
    };
    use orbital_core::client::helpers::{from_json, to_json};
    use serde_json::json;
    use dioxus::prelude::*;
    use dioxus_core::{Mutations, ScopeId, VirtualDom};
    use orbital_core::client::helpers::SlotContent;
    use orbital_core::Value;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static SOURCE: RefCell<String> = const { RefCell::new(String::new()) };
        static CREATED: Cell<u32> = const { Cell::new(0) };
    }

    #[component]
    fn Probe(label: String) -> Element {
        use_hook(|| CREATED.with(|c| c.set(c.get() + 1)));
        rsx! { "{label}" }
    }

    fn slot_app() -> Element {
        let source = SOURCE.with(|s| s.borrow().clone());
        let contents = vec![SlotContent { pattern: "canvas".into(), props: Value::Null, entity: None, source_trait: Some(source) }];
        keyed_slot_entries("main", &contents, |sc| rsx! { Probe { label: sc.source_trait.clone().unwrap_or_default() } })
    }

    fn created_after(sources: &[&str]) -> u32 {
        CREATED.with(|c| c.set(0));
        SOURCE.with(|s| *s.borrow_mut() = sources[0].to_string());
        let mut dom = VirtualDom::new(slot_app);
        dom.rebuild(&mut Mutations::default());
        for source in &sources[1..] {
            SOURCE.with(|s| *s.borrow_mut() = source.to_string());
            dom.mark_dirty(ScopeId::APP);
            dom.render_immediate(&mut Mutations::default());
        }
        CREATED.with(Cell::get)
    }

    /// G-ORBITAL-SHELL-RUST-069: another page's trait in the same slot gets a fresh subtree (its canvas reports its
    /// size, text and origins to the new page), as the web's keyed slot entries do.
    #[test]
    fn a_slot_entry_from_another_trait_mounts_afresh() {
        assert_eq!(created_after(&["LibraryPageSurface", "PrepPageSurface"]), 2);
    }

    #[test]
    fn control_the_same_trait_repainting_keeps_its_subtree() {
        assert_eq!(created_after(&["LibraryPageSurface", "LibraryPageSurface"]), 1);
    }

    fn picked() -> serde_json::Value {
        json!({ "name": "kick.wav", "size": 4, "type": "audio/wav", "content": "data:audio/wav;base64,AQIDBA==" })
    }

    fn outcome(result: Result<Value, super::HostAskFailure>) -> (Option<serde_json::Value>, Option<&'static str>) {
        match result {
            Ok(value) => (Some(to_json(&value)), None),
            Err(failure) => (None, Some(failure.kind)),
        }
    }

    fn relay_text(op: &str, args: serde_json::Value) -> Vec<Value> {
        vec![Value::string(json!({ "op": op, "args": args, "completion": { "trait": "Clock", "success": "TICKED" } }).to_string())]
    }

    fn picker_options(args: &[serde_json::Value]) -> Result<(bool, Vec<&'static str>), String> {
        super::parse_picker_request(args).map(|request| (request.multiple, request.extensions))
    }

    #[test]
    fn browser_open_file_picker_reads_multiple_and_accept_as_the_web_host_does() {
        assert_eq!(picker_options(&[]), Ok((false, vec![])));
        assert_eq!(picker_options(&[json!(null)]), Ok((false, vec![])));
        assert_eq!(picker_options(&[json!({})]), Ok((false, vec![])));
        assert_eq!(picker_options(&[json!({ "multiple": true, "accept": ".wav,.png" })]), Ok((true, vec!["wav", "png"])));
        assert_eq!(picker_options(&[json!({ "multiple": null, "accept": null })]), Ok((false, vec![])));
        assert_eq!(picker_options(&[json!({ "accept": "audio/wav, image/png" })]), Ok((false, vec!["wav", "png"])));
        assert_eq!(picker_options(&[json!({ "accept": "image/*" })]).map(|(_, kinds)| kinds.contains(&"png") && kinds.contains(&"jpg")), Ok(true));
    }

    #[test]
    fn control_browser_open_file_picker_refuses_a_malformed_request_as_the_web_host_does() {
        for args in [vec![json!({}), json!({})], vec![json!("image/*")], vec![json!({ "multiple": "yes" })], vec![json!({ "accept": 3 })]] {
            assert!(picker_options(&args).is_err());
        }
    }

    #[test]
    fn control_browser_open_file_picker_refuses_an_accept_of_only_unknown_types() {
        for accept in [".docx", "model/*", "application/x-thing"] {
            assert!(picker_options(&[json!({ "accept": accept })]).is_err(), "{accept}");
        }
        assert_eq!(picker_options(&[json!({ "accept": ".docx,.png" })]), Ok((false, vec!["png"])));
        assert_eq!(picker_options(&[json!({ "accept": "*/*" })]), Ok((false, vec![])));
        assert_eq!(picker_options(&[json!({ "accept": "" })]), Ok((false, vec![])));
    }

    #[test]
    fn a_picked_file_without_metadata_states_no_last_modified() {
        let file = super::PickedBytes { name: "a.txt".into(), size: 1, last_modified: None, bytes: vec![1] };
        let (ok, _) = outcome(Ok(super::picked_files_answer(&[file])));
        assert!(ok.is_some_and(|answer| answer["result"]["files"][0].get("lastModified").is_none()));
    }

    #[test]
    fn a_contract_payload_without_its_text_is_invalid() {
        for payload in [json!({}), json!({ "url": 3 })] {
            let args = [Value::string("OpenExternalUrl"), from_json(payload)];
            assert_eq!(super::contract_text(&args, "url").map_err(|failure| failure.kind), Err("invalid"));
        }
    }

    #[test]
    fn browser_open_file_picker_answers_the_files_with_base64_data_url_content() {
        let file = super::PickedBytes { name: "kick.wav".into(), size: 4, last_modified: Some(1700000000000), bytes: vec![1, 2, 3, 4] };
        let (ok, _) = outcome(Ok(super::picked_files_answer(&[file])));
        assert_eq!(
            ok,
            Some(json!({ "result": { "files": [{ "name": "kick.wav", "size": 4, "type": "audio/wav", "lastModified": 1700000000000u64, "content": "data:audio/wav;base64,AQIDBA==" }] } }))
        );
    }

    #[test]
    fn a_file_of_an_unknown_extension_has_the_browsers_default_type() {
        let file = super::PickedBytes { name: "blob.xyz".into(), size: 1, last_modified: None, bytes: vec![255] };
        let (ok, _) = outcome(Ok(super::picked_files_answer(&[file])));
        let content = ok.and_then(|answer| answer["result"]["files"][0]["content"].as_str().map(str::to_string));
        assert_eq!(content.as_deref(), Some("data:application/octet-stream;base64,/w=="));
    }

    #[test]
    fn a_relay_of_an_answered_ask_writes_the_inner_answer_as_text() {
        let (op, args) = parse_relayed_ask(&relay_text("browser/read-file", json!([picked()]))).expect("a guest ask");
        let answered = relay_answer(&op, answer_on_the_spot(&op, &args)).expect("a relayed answer");
        assert_eq!(
            to_json(&answered),
            json!({ "answer": json!({ "ok": { "data": "AQIDBA==", "name": "kick.wav", "size": 4, "type": "audio/wav" } }).to_string() })
        );
    }

    #[test]
    fn a_relay_of_an_inner_ask_this_host_has_no_action_for_writes_it_as_unprovided() {
        let (op, args) = parse_relayed_ask(&relay_text("audio/clock", json!([]))).expect("a guest ask");
        assert!(answer_on_the_spot(&op, &args).is_none());
        assert_eq!(to_json(&relay_answer(&op, None).expect("a relayed answer")), json!({ "answer": json!({ "unprovided": "audio/clock" }).to_string() }));
    }

    #[test]
    fn a_relay_writes_an_inner_refusal_as_text_so_the_guest_gets_its_failure_route() {
        let (op, args) = parse_relayed_ask(&relay_text("browser/read-file", json!([]))).expect("a guest ask");
        let answered = relay_answer(&op, answer_on_the_spot(&op, &args)).expect("a relayed answer");
        let text = to_json(&answered)["answer"].as_str().map(str::to_string).unwrap_or_default();
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("the answer is JSON text");
        assert_eq!(parsed["kind"], json!("invalid"));
        assert!(parsed.get("ok").is_none());
    }

    #[test]
    fn a_relayed_ask_with_non_array_args_is_refused() {
        let args = relay_text("audio/clock", json!({ "at": 1 }));
        assert_eq!(parse_relayed_ask(&args).err().map(|failure| failure.kind), Some("invalid"));
        let (op, inner) = parse_relayed_ask(&relay_text("audio/clock", json!([1]))).expect("control: array args are an ask");
        assert_eq!((op.as_str(), inner.len()), ("audio/clock", 1));
    }

    #[test]
    fn control_a_malformed_relay_is_invalid_and_a_nested_relay_too() {
        let nested = relay_text("program/host-ask", json!([]));
        for args in [vec![Value::string("not json")], nested, vec![], vec![Value::string("[]")], vec![Value::Int(3)], vec![Value::string("{}")]] {
            assert_eq!(parse_relayed_ask(&args).err().map(|failure| failure.kind), Some("invalid"));
        }
    }

    #[test]
    fn layout_slots_get_the_web_region_classes() {
        assert_eq!(
            slot_wrapper_class("main"),
            "ui-slot ui-slot-main ui-slot-main flex-1 min-w-0 min-h-[200px]"
        );
        assert_eq!(
            slot_wrapper_class("sidebar"),
            "ui-slot ui-slot-sidebar ui-slot-sidebar min-w-0 lg:shrink-0"
        );
        assert_eq!(
            slot_wrapper_class("hud-top"),
            "ui-slot ui-slot-hud-top fixed top-0 inset-x-0 z-40"
        );
        assert_eq!(
            slot_wrapper_class("hud.health"),
            "ui-slot ui-slot-hud.health fixed top-0 inset-x-0 z-40"
        );
        assert_eq!(
            slot_wrapper_class("hud-bottom"),
            "ui-slot ui-slot-hud-bottom fixed bottom-0 inset-x-0 z-40"
        );
        assert_eq!(
            slot_wrapper_class("floating"),
            "ui-slot ui-slot-floating fixed z-50"
        );
        // control: a portal slot carries only the base classes.
        assert_eq!(slot_wrapper_class("modal"), "ui-slot ui-slot-modal");
    }

    #[test]
    fn slots_paint_in_the_web_order_not_alphabetically() {
        let mut names: Vec<String> = [
            "floating",
            "modal",
            "hud-bottom",
            "main",
            "toast",
            "sidebar",
            "hud-top",
            "drawer",
            "content",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        names.sort_by_cached_key(|n| slot_paint_rank(n));
        assert_eq!(
            names,
            [
                "sidebar",
                "main",
                "content",
                "modal",
                "drawer",
                "toast",
                "hud-top",
                "hud-bottom",
                "floating"
            ]
        );
        assert!(in_layout_row("sidebar") && in_layout_row("main") && in_layout_row("content"));
        assert!(!in_layout_row("modal") && !in_layout_row("floating"));
    }

    #[test]
    fn a_non_audio_ask_is_routed_to_an_answer_and_an_unknown_one_is_refused() {
        assert_eq!(route_of("browser/read-file"), HostAskRoute::OnTheSpot);
        assert_eq!(route_of("host/ask"), HostAskRoute::OnTheSpot);
        assert_eq!(route_of("program/host-ask"), HostAskRoute::Relay);
        assert!(matches!(route_of("browser/tab-open"), HostAskRoute::Refused(_)));
        assert!(matches!(route_of("browser/tab-watch"), HostAskRoute::Refused(_)));
        for op in ["browser/clipboard-read", "browser/clipboard-write"] {
            if cfg!(all(feature = "native-clipboard", not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))) {
                assert_eq!(format!("{:?}", route_of(op)), "Clipboard", "{op} is answered from the system clipboard");
            } else {
                assert!(matches!(route_of(op), HostAskRoute::Refused(reason) if !reason.is_empty()), "{op} is refused with a reason");
            }
        }
        for op in ["browser/geolocation-current", "browser/camera-capture", "browser/push-subscribe", "browser/scan-code"] {
            assert!(matches!(route_of(op), HostAskRoute::Refused(reason) if !reason.is_empty()), "{op} is refused with a reason");
        }
        for op in ["browser/beacon", "browser/embed", "browser/page-facts", "browser/prompt", "auth/consent", "os/audio-in", "os/video-decode", "os/video-feed"] {
            assert!(matches!(route_of(op), HostAskRoute::Refused(reason) if !reason.is_empty()), "{op} is refused with a reason");
        }
        assert_eq!(route_of("browser/no-such-ask"), HostAskRoute::Unanswered);
        let args = [from_json(json!({ "name": "a.txt", "size": 1, "type": "text/plain", "content": "data:text/plain;base64,QQ==" }))];
        assert!(answer_on_the_spot("browser/read-file", &args).is_some_and(|answer| answer.is_ok()));
    }

    #[test]
    fn a_host_ask_contract_is_answered_by_name_and_an_unanswered_one_is_unprovided() {
        let unknown = [from_json(json!("NoSuchContract")), from_json(json!({}))];
        assert!(answer_on_the_spot("host/ask", &unknown).is_none(), "a contract this host has no I/O for is not answered");
        let unprovided = to_json(&relay_answer("host/ask", None).expect("a relayed answer"));
        assert_eq!(unprovided["answer"], json!(json!({ "unprovided": "host/ask" }).to_string()));
        let answered = to_json(&relay_answer("host/ask", Some(Ok(from_json(json!({ "opened": true }))))).expect("a relayed answer"));
        assert_eq!(answered["answer"], json!(json!({ "ok": { "opened": true } }).to_string()));
        assert_eq!(unanswered("host/ask").kind, "unprovided");
    }

    #[test]
    fn clipboard_write_takes_exactly_one_text_argument() {
        assert_eq!(clipboard_write_text(&[from_json(json!("hello"))]).unwrap(), "hello");
        assert_eq!(clipboard_write_text(&[]).unwrap_err().kind, "invalid");
        assert_eq!(clipboard_write_text(&[from_json(json!(3))]).unwrap_err().kind, "invalid");
        assert_eq!(clipboard_write_text(&[from_json(json!("a")), from_json(json!("b"))]).unwrap_err().kind, "invalid");
    }

    #[cfg(all(feature = "native-audio", feature = "native-http", feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))))]
    #[test]
    fn every_op_the_desktop_table_answers_has_a_route() {
        let table: serde_json::Value = serde_json::from_str(include_str!("../host-asks.json")).unwrap();
        for (op, answered) in table["answers"].as_object().unwrap() {
            if answered == &json!(true) {
                assert_ne!(route_of(op), HostAskRoute::Unanswered, "{op} is listed as answered but has no route");
            } else {
                assert_ne!(route_of(op), HostAskRoute::Unanswered, "{op} is listed as unanswered but is not refused with a reason");
            }
        }
    }

    /// A core over a program with one gated page, `/vault`, opened before the host has said anything.
    fn gated_core() -> crate::client_core::ClientCore {
        let shows = |title: &str| {
            json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": title }]] }
            ] })
        };
        let program = json!({
            "name": "App", "typeContractVersion": 1,
            "site": { "signIn": orbital_core::schema::types::HOST_SIGN_IN_ROUTE },
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Open", "dispatch": "client", "stateMachine": shows("open") },
                    { "name": "Gated", "dispatch": "client", "stateMachine": shows("gated") }
                ],
                "pages": [
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Open" }] },
                    { "name": "Vault", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "Gated" }] }
                ]
            }]
        });
        let schema = orbital_core::schema::parse_schema(&program.to_string()).expect("the program parses");
        let mut core = crate::client_core::ClientCore::new(schema, None, orbital_core::runtime::config::HostScheduler::CallingThread);
        core.start(Some("/vault"));
        core.run_blocking();
        core
    }

    fn told(core: &mut crate::client_core::ClientCore, event: crate::mobile_sign_in::SignInEvent) {
        super::tell_sign_in(core, &[event]);
        core.run_blocking();
    }

    #[test]
    fn a_mobile_token_opens_the_gated_page_waiting_on_the_credential() {
        use crate::mobile_sign_in::SignInEvent;
        let mut core = gated_core();
        assert!(core.page_main_contents().is_empty(), "control: with no word yet nothing mounts");
        told(&mut core, SignInEvent::Token(Some("id-token".into())));
        assert_eq!(core.current_page.as_deref(), Some("Vault"));
        assert!(!core.page_main_contents().is_empty());
    }

    #[test]
    fn a_mobile_report_of_nobody_signed_in_closes_the_gated_page() {
        use crate::mobile_sign_in::SignInEvent;
        for gone in [SignInEvent::SignedOut, SignInEvent::Token(None)] {
            let mut core = gated_core();
            told(&mut core, SignInEvent::Token(Some("id-token".into())));
            assert!(!core.page_main_contents().is_empty(), "control: held shows the gated page");
            assert_eq!(core.sign_in.take(), None);
            told(&mut core, gone);
            assert!(core.page_main_contents().is_empty(), "a signed-out viewer is shown the gated page");
            assert_eq!(core.sign_in.take(), Some(Some("/vault".to_string())));
        }
    }

    #[test]
    fn a_mobile_sign_in_names_its_subject_and_a_failure_says_nothing_of_the_credential() {
        use crate::mobile_sign_in::SignInEvent;
        use orbital_core::runtime::kernel::page_circuit::HostCredential;
        let signed = SignInEvent::SignedIn { uid: "u1".into(), email: None, display_name: None, id_token: "t".into() };
        assert_eq!(signed.credential(), Some((HostCredential::Held, Some("u1".to_string()))));
        assert_eq!(SignInEvent::Failed { kind: orbital_core::failure::FailureKind::Cancelled, message: "no".into() }.credential(), None);
    }

    #[test]
    fn a_platform_failure_keeps_the_kind_the_template_names() {
        use crate::mobile_sign_in::kind_of;
        for named in ["cancelled", "denied", "invalid", "io", "failed", "unavailable"] {
            assert_eq!(kind_of(named).as_str(), named);
        }
        assert_eq!(kind_of("no-such-kind").as_str(), "unavailable", "control");
    }
}
