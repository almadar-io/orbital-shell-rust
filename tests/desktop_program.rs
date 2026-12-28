//! The built `orb-desktop` speaks the desktop protocol across a real process boundary.
#![cfg(feature = "desktop")]

use orbital_core::client::render_probe::GameCanvasOutcome;
use orbital_core::desktop_protocol::{request, DesktopReply, DesktopRequest};
use orbital_core::OrbitalSchema;
use std::path::Path;

const BINARY: &str = env!("CARGO_BIN_EXE_orb-desktop");

fn program() -> OrbitalSchema {
    serde_json::from_value(serde_json::json!({
        "name": "t",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "Hello frames" }]] },
                    { "from": "idle", "to": "open", "event": "OPEN", "effects": [["render-ui", "main", { "type": "typography", "content": "Opened" }]] }
                ]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }, {
            "name": "Second",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "OtherView", "linkedEntity": "Note", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "Other page" }]] }
                ]
            } }],
            "pages": [{ "name": "Other", "path": "/other", "traits": [{ "ref": "OtherView" }] }]
        }]
    }))
    .unwrap()
}

fn files(reply: DesktopReply) -> Vec<std::path::PathBuf> {
    match reply {
        DesktopReply::Files(paths) => paths,
        other => panic!("expected files, got {other:?}"),
    }
}

#[test]
fn dioxus_coverage_lists_the_scene_patterns_and_the_declared_stubs() {
    let DesktopReply::Coverage { supported, stubbed } = request(Path::new(BINARY), DesktopRequest::Coverage { renderer: "dioxus".into() }).unwrap() else { panic!() };
    assert!(supported.iter().any(|p| p == "canvas"), "the canvas wrapper draws scenes");
    assert!(!supported.iter().any(|p| p == "typography"), "control: no component library since 2026-12-05");
    assert_eq!(stubbed.len(), orbital_client_dioxus::registry::STUBBED_PATTERNS.len());
}

#[test]
fn control_the_terminal_renderer_declares_no_stubs() {
    let DesktopReply::Coverage { supported, stubbed } = request(Path::new(BINARY), DesktopRequest::Coverage { renderer: "tui".into() }).unwrap() else { panic!() };
    assert!(supported.len() > 200 && stubbed.is_empty());
}

#[test]
fn edge_an_unknown_renderer_is_refused_by_name() {
    let err = request(Path::new(BINARY), DesktopRequest::Coverage { renderer: "egui".into() }).unwrap_err();
    assert!(err.message.contains("unknown renderer \"egui\""), "{}", err.message);
}

#[test]
fn the_terminal_cannot_paint_a_canvas_and_says_so() {
    let reply = request(Path::new(BINARY), DesktopRequest::PaintCanvas { renderer: "tui".into(), pattern: "mini-map".into(), props: orbital_core::Value::Null }).unwrap();
    assert!(matches!(reply, DesktopReply::Canvas(GameCanvasOutcome::Skip(_))));
}

#[test]
fn screenshots_write_one_png_per_orbital_and_text_for_the_terminal() {
    let out = std::env::temp_dir().join(format!("orb-desktop-shots-{}", std::process::id()));
    let png = files(request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "dioxus".into(), item: "t".into(), schema: Box::new(program()), out_dir: out.clone(), route: None, server: None, viewport: None, themes_css: Some("/* test sheet */".into()) }).unwrap());
    let txt = files(request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "tui".into(), item: "t".into(), schema: Box::new(program()), out_dir: out.clone(), route: None, server: None, viewport: None, themes_css: None }).unwrap());
    assert_eq!(png, vec![out.join("t.orbital0.png"), out.join("t.orbital1.png")]);
    assert!(std::fs::read_to_string(&txt[0]).unwrap().contains("Hello frames"));
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn edge_a_dioxus_screenshot_without_the_compiled_themes_sheet_is_refused() {
    let out = std::env::temp_dir().join(format!("orb-desktop-nosheet-{}", std::process::id()));
    let err = request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "dioxus".into(), item: "n".into(), schema: Box::new(program()), out_dir: out, route: None, server: None, viewport: None, themes_css: None }).unwrap_err();
    assert!(err.message.contains("themesCss"), "{}", err.message);
}

fn png_size(path: &Path) -> (u32, u32) {
    let bytes = std::fs::read(path).unwrap();
    let at = |i: usize| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
    (at(16), at(20))
}

#[test]
fn a_screenshot_without_a_route_is_captured_at_the_asked_viewport() {
    let out = std::env::temp_dir().join(format!("orb-desktop-viewport-{}", std::process::id()));
    let viewport = orbital_core::desktop_protocol::CaptureViewport { width: 320, height: 200, scale: 2.0 };
    let asked = files(request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "dioxus".into(), item: "v".into(), schema: Box::new(program()), out_dir: out.clone(), route: None, server: None, viewport: Some(viewport), themes_css: Some("/* test sheet */".into()) }).unwrap());
    assert_eq!(png_size(&asked[0]), (320, 200));
    let default = files(request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "dioxus".into(), item: "d".into(), schema: Box::new(program()), out_dir: out.clone(), route: None, server: None, viewport: None, themes_css: Some("/* test sheet */".into()) }).unwrap());
    assert_eq!(png_size(&default[0]), (1280, 900), "control: no viewport is the program's default window");
    std::fs::remove_dir_all(&out).unwrap();
}

/// The picture of the program's first page with `css` added to colours that tell the page from what surrounds it.
fn coloured_shot(item: &str, css: &str, out: &Path) -> Vec<u8> {
    let sheet = format!(".almadar-orbital-dioxus {{ background: #00ff00; height: 100%; }} .ui-slot-renderer {{ background: #ff0000; height: 100%; }} {css}");
    let viewport = orbital_core::desktop_protocol::CaptureViewport { width: 320, height: 200, scale: 1.0 };
    let shot = files(request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "dioxus".into(), item: item.into(), schema: Box::new(program()), out_dir: out.to_path_buf(), route: None, server: None, viewport: Some(viewport), themes_css: Some(sheet) }).unwrap());
    std::fs::read(&shot[0]).unwrap()
}

#[test]
fn a_page_reaches_the_edges_of_its_window_as_on_the_web() {
    let out = std::env::temp_dir().join(format!("orb-desktop-edges-{}", std::process::id()));
    let edge_to_edge = coloured_shot("bare", "", &out);
    assert!(edge_to_edge == coloured_shot("flush", ".almadar-orbital-dioxus { padding: 0 !important; }", &out), "the window pads the page");
    let padded = coloured_shot("padded", ".almadar-orbital-dioxus { padding: 16px; }", &out);
    assert!(edge_to_edge != padded, "control: padding around the page shows in the picture");
    std::fs::remove_dir_all(&out).unwrap();
}

fn route_shot(route: &str, out: &Path) -> String {
    let txt = files(request(Path::new(BINARY), DesktopRequest::Screenshot { renderer: "tui".into(), item: "r".into(), schema: Box::new(program()), out_dir: out.to_path_buf(), route: Some(route.into()), server: None, viewport: None, themes_css: None }).unwrap());
    assert_eq!(txt, vec![out.join("r.txt")]);
    std::fs::read_to_string(&txt[0]).unwrap()
}

#[test]
fn a_route_screenshot_captures_the_page_that_route_mount_opens() {
    let out = std::env::temp_dir().join(format!("orb-desktop-route-{}", std::process::id()));
    let other = route_shot("/other", &out);
    assert!(other.contains("Other page") && !other.contains("Hello frames"), "{other}");
    let home = route_shot("/", &out);
    assert!(home.contains("Hello frames") && !home.contains("Other page"), "{home}");
    std::fs::remove_dir_all(&out).unwrap();
}

fn boot_only_program() -> OrbitalSchema {
    serde_json::from_value(serde_json::json!({
        "name": "b",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Boot",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Work", "linkedEntity": "Run", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
            } }],
            "pages": [{ "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "Work" }] }]
        }]
    }))
    .unwrap()
}

fn served_shot(schema: OrbitalSchema, server: Option<&str>, out: &Path) -> Result<String, String> {
    let shot = DesktopRequest::Screenshot { renderer: "tui".into(), item: "s".into(), schema: Box::new(schema), out_dir: out.to_path_buf(), route: Some("/".into()), server: server.map(str::to_string), viewport: None, themes_css: None };
    request(Path::new(BINARY), shot).map(|reply| std::fs::read_to_string(&files(reply)[0]).unwrap()).map_err(|e| e.message)
}

#[test]
fn a_route_capture_of_a_boot_only_program_against_a_server_paints_the_kernel_refusal_as_the_web_does() {
    let out = std::env::temp_dir().join(format!("orb-desktop-boot-{}", std::process::id()));
    let painted = served_shot(boot_only_program(), Some("http://127.0.0.1:9"), &out).unwrap();
    assert!(painted.contains("Something went wrong") && painted.contains("resolved schema declares no orbitals"), "{painted}");
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn control_a_program_with_a_route_page_says_an_unreachable_server_gave_no_answer() {
    let out = std::env::temp_dir().join(format!("orb-desktop-boot-control-{}", std::process::id()));
    let painted = served_shot(program(), Some("http://127.0.0.1:9"), &out).unwrap();
    // EXEC-DIST-22.
    assert!(painted.contains("We did not get an answer") && painted.contains("Try again") && !painted.contains("declares no orbitals"), "{painted}");
    std::fs::remove_dir_all(&out).unwrap();
}

/// A window's page, rendered once, over a server nobody answers at.
fn rendered_page() -> dioxus_core::VirtualDom {
    let bridge = std::sync::Arc::new(orbital_core::client::SyncServerBridge::new("http://127.0.0.1:9"));
    orbital_client_dioxus::shell::mount_remote(program(), bridge, None, None).unwrap();
    let mut page = dioxus_core::VirtualDom::new(orbital_client_dioxus::app::App);
    page.rebuild_in_place();
    page
}

#[test]
fn a_frame_after_the_windows_page_is_gone_runs_nothing() {
    drop(rendered_page());
    assert!(orbital_client_dioxus::app::drive_remote_frame());
}

#[test]
fn control_a_frame_while_the_page_is_open_runs() {
    let page = rendered_page();
    assert!(page.in_runtime(orbital_client_dioxus::app::drive_remote_frame));
}

/// A mounted canvas that declares W (press and release) and Space, and how often it woke its page.
fn keyed_canvas(id: u64) -> (std::sync::Arc<std::sync::Mutex<orbital_canvas::SceneHost>>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let mut scene = orbital_canvas::SceneHost::new();
    scene
        .set_scene(serde_json::json!({
            "type": "canvas", "mode": "2d", "projection": "free", "camera": {"zoom": 1}, "drawables": [],
            "keyMap": {"KeyW": "WALK", "Space": "CUT"}, "keyUpMap": {"KeyW": "STAND"}
        }))
        .unwrap();
    scene.take_scene_events();
    let scene = std::sync::Arc::new(std::sync::Mutex::new(scene));
    let woken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = woken.clone();
    let access = orbital_client_dioxus::canvas_access::SceneAccess::new(scene.clone(), move || {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    blitz_traits::canvas_access::register_canvas_access(id, std::sync::Arc::new(access));
    (scene, woken)
}

fn key(code: keyboard_types::Code, state: blitz_traits::events::KeyState) -> blitz_traits::events::BlitzKeyEvent {
    blitz_traits::events::BlitzKeyEvent {
        key: keyboard_types::Key::Unidentified,
        code,
        modifiers: keyboard_types::Modifiers::empty(),
        location: keyboard_types::Location::Standard,
        is_auto_repeating: false,
        is_composing: false,
        state,
        text: None,
    }
}

/// One test: the canvases of a process share one registry.
#[test]
fn the_windows_keys_reach_the_canvas_that_declares_them() {
    use blitz_traits::canvas_access::{release_canvas_keys, route_canvas_key, unregister_canvas_access};
    use blitz_traits::events::KeyState::{Pressed, Released};
    use keyboard_types::Code;
    let (scene, woken) = keyed_canvas(9_200_001);
    let sent = || scene.lock().unwrap().take_scene_events().into_iter().map(|emit| emit.event).collect::<Vec<_>>();

    assert!(route_canvas_key(&key(Code::KeyW, Pressed), false));
    assert_eq!(sent(), ["WALK"]);
    assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 1, "the page is woken to send it");
    route_canvas_key(&key(Code::KeyW, Released), true);
    assert_eq!(sent(), ["STAND"], "a release arrives although a text field took the focus since");

    route_canvas_key(&key(Code::KeyW, Pressed), false);
    release_canvas_keys();
    assert_eq!(sent(), ["WALK", "STAND"], "a window that loses the keyboard lets go");

    assert!(!route_canvas_key(&key(Code::Space, Pressed), true), "control: typed into a text field");
    assert!(!route_canvas_key(&key(Code::KeyQ, Pressed), false), "control: not declared");
    unregister_canvas_access(9_200_001);
    assert!(!route_canvas_key(&key(Code::Space, Pressed), false), "control: the canvas is gone");
    assert!(sent().is_empty());
}

/// A client trait's page that shows what it kept: SAVE keeps "loud"; `granted` is its `kv` grant.
fn keeper_program(granted: bool) -> OrbitalSchema {
    let shows = |text: &str| serde_json::json!(["render-ui", "main", { "type": "typography", "content": text }]);
    let get = serde_json::json!(["kv/get", "settings", "sound", { "emit": { "success": "READ", "failure": "LOST" } }]);
    let put = serde_json::json!(["kv/put", "settings", "sound", "loud", { "emit": { "success": "KEPT", "failure": "LOST" } }]);
    let event = |key: &str| serde_json::json!({ "key": key, "name": key, "payloadSchema": [{ "name": "value", "type": "object" }, { "name": "key", "type": "string" }] });
    let arm = |on: &str, effects: serde_json::Value| serde_json::json!({ "from": "idle", "to": "idle", "event": on, "effects": effects });
    let grants = if granted { serde_json::json!({ "kv": { "settings": ["read", "write"] } }) } else { serde_json::json!({}) };
    serde_json::from_value(serde_json::json!({
        "name": "keeper",
        "typeContractVersion": 1,
        "locales": ["en"],
        "orbitals": [{
            "name": "Main",
            "osGrants": grants,
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Row", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "Init" }, { "key": "SAVE", "name": "Save" }, event("READ"), event("KEPT"),
                    { "key": "LOST", "name": "Lost", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                "transitions": [
                    arm("INIT", serde_json::json!([shows("asking"), get])),
                    arm("SAVE", serde_json::json!([put])),
                    arm("READ", serde_json::json!([["if", "@payload.value.found", shows("found it"), shows("nothing kept")]])),
                    arm("KEPT", serde_json::json!([shows("kept it")])),
                    arm("LOST", serde_json::json!([["render-ui", "main", { "type": "typography", "content": ["str/concat", "refused: ", "@payload.error"] }]]))
                ]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }]
    }))
    .unwrap()
}

/// One start of the keeper's window over `folder`, both its halves in this process as `orb-desktop` runs them: the page
/// once it shows `first`, and after SAVE once it shows `saved`.
fn started(granted: bool, folder: Option<&Path>, first: &str, saved: Option<&str>) {
    use orbital_client_dioxus::{app, shell};
    let env = std::env::vars().collect();
    let (client, host) = orbital_shell_rust::host::in_process::both_halves(keeper_program(granted), Path::new("keeper.orb"), None, &env).unwrap();
    shell::mount_remote(client, host, None, None).unwrap();
    if let Some(folder) = folder {
        shell::keep_stores_in(folder).unwrap();
    }
    let mut page = dioxus_core::VirtualDom::new(app::App);
    page.rebuild_in_place();
    let shows = |page: &mut dioxus_core::VirtualDom, text: &str| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            page.in_runtime(app::drive_remote_frame);
            page.process_events();
            page.render_immediate_to_vec();
            let shown = shell::snapshot_json().unwrap();
            if shown.contains(text) {
                return;
            }
            assert!(std::time::Instant::now() < until, "{text:?} never showed: {shown}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    shows(&mut page, first);
    if let Some(saved) = saved {
        let pressed = shell::with_core(|core| {
            let posted = core.post_control("SAVE", Some("View"), orbital_core::Value::Null);
            core.run_blocking();
            posted.is_some()
        });
        assert_eq!(pressed, Ok(true));
        page.in_runtime(app::poke_rerender);
        shows(&mut page, saved);
    }
    shell::unmount();
}

fn state_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("orb-desktop-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn a_window_finds_at_its_next_start_what_the_program_kept() {
    let dir = state_dir("kept");
    started(true, Some(&dir), "nothing kept", Some("kept it"));
    started(true, Some(&dir), "found it", None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn control_a_store_the_program_is_not_granted_is_refused_and_writes_nothing() {
    let dir = state_dir("ungranted");
    started(false, Some(&dir), "no kv grant covers read", Some("no kv grant covers write"));
    assert!(!dir.exists());
}

#[test]
fn control_a_window_with_no_state_folder_refuses_aloud() {
    started(true, None, "no kv namespace is configured", None);
}
