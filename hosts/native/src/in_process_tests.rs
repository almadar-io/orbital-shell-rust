//! A client whose server half runs in its own process sees what a browser tab of `orb serve` sees: the answers of its
//! asks, those that land later included. Controls: what the program's grants refuse stays refused.

use crate::host::window_trace::{asked_trace, WINDOW_TRACE_COST, WINDOW_TRACE_FILE};
use super::*;
use orbital_core::client::client_core::ClientCore;
use orbital_core::client::client_kernel::ClientIn;
use serde_json::json;
use std::net::TcpListener;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);

fn arm(event: &str, effects: serde_json::Value) -> serde_json::Value {
    json!({ "from": "idle", "to": "idle", "event": event, "effects": effects })
}

fn shows(text: &str) -> serde_json::Value {
    json!(["render-ui", "main", { "type": "typography", "content": text }])
}

/// A window sends only what its page can produce (EXEC-FIELD-3), so the page carries the button.
fn asks() -> serde_json::Value {
    json!(["render-ui", "main", { "type": "button", "label": "ready", "action": "GO" }])
}

fn window(grants: serde_json::Value, transitions: serde_json::Value) -> ClientCore {
    traced_window(grants, transitions, None)
}

fn traced_window(grants: serde_json::Value, transitions: serde_json::Value, trace: Option<&Path>) -> ClientCore {
    let program = json!({
        "name": "InProcess", "osGrants": grants, "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Ask", "linkedEntity": "Doc",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT" }, { "key": "GO" }, { "key": "OK" }, { "key": "OK_AGAIN" }, { "key": "FAILED" }],
                    "transitions": transitions
                }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Ask" }] }]
        }]
    });
    let schema: OrbitalSchema = orbital_core::json_value::from_json_value(&program).unwrap();
    let (mut client, bridge) = both_halves(schema, Path::new("program.orb"), None, &BootEnv::default()).unwrap();
    let env: BootEnv = trace.map(|file| (WINDOW_TRACE_FILE.to_string(), file.to_str().unwrap().to_string())).into_iter().collect();
    let told = asked_trace(&mut client, &env).unwrap();
    let mut core = ClientCore::reading(client, Some(bridge), None, ProgramHalves::Split, orbital_core::runtime::config::HostScheduler::CallingThread);
    core.on_traced = told.map(|(line, _)| -> orbital_core::client::client_core::TracedSink {
        Arc::new(move |batch| line(&serde_json::to_string(batch).unwrap()))
    });
    core.post(ClientIn::Location { path: "/".to_string() });
    core.run_blocking();
    core
}

fn in_process(schema: &OrbitalSchema) -> Arc<dyn ServerBridge> {
    Arc::new(boot_in_process(schema.clone(), Path::new("program.orb"), None, &BootEnv::default()).unwrap())
}

fn painted(core: &ClientCore) -> String {
    format!("{:?} status {:?} fault {:?} {:?}", core.ui_slots, core.status_message, core.mount_fault, core.circuit_fault)
}

/// Run the window's frames after `GO` until it shows one of `texts`.
fn after_go(core: &mut ClientCore, texts: &[&str], within: Duration) -> String {
    core.post(ClientIn::Dispatch { trait_name: "Ask".into(), entity_id: None, event: "GO".into(), payload: None });
    let until = Instant::now() + within;
    loop {
        core.wake_if_due();
        core.run_blocking();
        let shown = painted(core);
        if texts.iter().any(|text| shown.contains(text)) || Instant::now() > until {
            return shown;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reads(granted: &Path, path: &Path) -> ClientCore {
    let (granted, path) = (granted.canonicalize().unwrap(), path.canonicalize().unwrap());
    window(
        json!({ "fs": [{ "glob": format!("{}/**", granted.display()), "modes": ["read"] }] }),
        json!([
            arm("INIT", json!([asks()])),
            arm("GO", json!([["os/read-file", path.display().to_string(), { "emit": { "success": "OK", "failure": "FAILED" } }]])),
            arm("OK", json!([shows("file arrived")])),
            arm("FAILED", json!([shows("file refused")]))
        ]),
    )
}

/// `GO` connects to `first`; its success connects to `second`.
fn connects(ports: &[u16], first: u16, second: u16) -> ClientCore {
    let net: Vec<_> = ports.iter().map(|port| json!({ "target": format!("127.0.0.1:{port}"), "kinds": ["tcp"] })).collect();
    let connect = |port: u16, success: &str| json!(["os/tcp-connect", "127.0.0.1", port, { "key": success, "emit": { "success": success, "failure": "FAILED" } }]);
    window(
        json!({ "net": net }),
        json!([
            arm("INIT", json!([asks()])),
            arm("GO", json!([connect(first, "OK")])),
            arm("OK", json!([connect(second, "OK_AGAIN")])),
            arm("OK_AGAIN", json!([shows("both connected")])),
            arm("FAILED", json!([shows("socket refused")]))
        ]),
    )
}

fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

#[test]
fn control_the_page_opens() {
    let dir = tempfile_dir("opens");
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello").unwrap();
    assert!(painted(&reads(&dir, &file)).contains("ready"));
}

#[test]
fn a_window_shows_the_file_its_server_half_read() {
    let dir = tempfile_dir("reads");
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello from disk").unwrap();
    let shown = after_go(&mut reads(&dir, &file), &["file arrived", "file refused"], WAIT);
    assert!(shown.contains("file arrived"), "{shown}");
}

#[test]
fn control_a_file_the_program_is_not_granted_is_refused_aloud() {
    let (dir, other) = (tempfile_dir("granted"), tempfile_dir("other"));
    let file = other.join("secret.txt");
    std::fs::write(&file, "do not read").unwrap();
    let shown = after_go(&mut reads(&dir, &file), &["file arrived", "file refused"], WAIT);
    assert!(shown.contains("file refused"), "{shown}");
}

#[test]
fn a_window_shows_what_a_later_completion_painted() {
    let ((_first, a), (_second, b)) = (listener(), listener());
    let shown = after_go(&mut connects(&[a, b], a, b), &["both connected", "socket refused"], WAIT);
    assert!(shown.contains("both connected"), "{shown}");
}

#[test]
fn control_a_socket_the_program_is_not_granted_never_opens() {
    let ((first, a), (_second, b)) = (listener(), listener());
    let shown = after_go(&mut connects(&[b], a, b), &["both connected", "socket refused"], WAIT);
    assert!(!shown.contains("both connected") && first.accept().is_err(), "{shown}");
}

#[test]
fn a_row_set_asked_before_any_page_opened_is_refused_and_never_read_as_the_program() {
    let schema: OrbitalSchema = orbital_core::json_value::from_json_value(&json!({ "name": "Empty", "typeContractVersion": 1, "orbitals": [] })).unwrap();
    let bridge = in_process(&schema);
    let reference = RowSetRef { entity_type: "Doc".into(), ids: Vec::new(), total: 0, query: serde_json::from_value(json!({})).unwrap() };
    assert!(matches!(bridge.resolve_rows(&reference), Err(BridgeError::InvalidRequest(_))));
}

/// Press `GO` and run the window's frames until its trace is due.
fn trace_of_go(trace: Option<&Path>) {
    let mut core = traced_window(
        json!({}),
        json!([arm("INIT", json!([asks()])), arm("GO", json!([["emit", "OK"]])), arm("OK", json!([shows("done")]))]),
        trace,
    );
    let shown = after_go(&mut core, &["done"], WAIT);
    assert!(shown.contains("done"), "{shown}");
    let until = Instant::now() + Duration::from_millis(700);
    while Instant::now() < until {
        core.wake_if_due();
        core.run_blocking();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_traced_window_writes_the_hops_of_a_press_to_its_file() {
    let file = tempfile_dir("traced").join("window.jsonl");
    let _ = std::fs::remove_file(&file);
    trace_of_go(Some(&file));
    let text = std::fs::read_to_string(&file).unwrap();
    let batches: Vec<serde_json::Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(!batches.is_empty() && batches.iter().all(|batch| batch["type"] == "trace"), "{text}");
    assert!(batches.iter().any(|batch| batch["hops"].as_array().is_some_and(|hops| hops.iter().any(|hop| hop.to_string().contains("GO")))), "{text}");
}

#[test]
fn control_a_window_not_asked_for_a_trace_writes_none() {
    let file = tempfile_dir("untraced").join("window.jsonl");
    trace_of_go(None);
    assert!(!file.exists());
}

#[test]
fn a_window_trace_times_the_graphics_card_only_when_asked() {
    let file = tempfile_dir("cost").join("window.jsonl").to_str().unwrap().to_string();
    let mut client = orbital_core::schema::parse_schema(r#"{"name":"T","orbitals":[]}"#).unwrap();
    let mut asked = |env: &[(&str, &str)]| {
        let env = env.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        asked_trace(&mut client, &env).unwrap().map(|(_, cost)| cost)
    };
    assert_eq!(asked(&[(WINDOW_TRACE_FILE, &file)]), Some(false));
    assert_eq!(asked(&[(WINDOW_TRACE_FILE, &file), (WINDOW_TRACE_COST, "1")]), Some(true));
    assert_eq!(asked(&[(WINDOW_TRACE_COST, "1")]), None, "control: no file, no trace");
}

fn tempfile_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("orb-in-process-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Lazy files a host carries inside itself, as a phone app does.
struct Carried(OrbitalSchema);

impl LazySource for Carried {
    fn read(&self, file: &str) -> Result<orbital_core::runtime::LazyProgram, String> {
        assert_eq!(file, "lazy/Late.orb");
        Ok(orbital_core::runtime::LazyProgram { schema: self.0.clone() })
    }
}

fn after_a_ping(lazy: impl FnOnce(OrbitalSchema) -> Option<Arc<dyn LazySource>>) -> (InProcessHost, Result<(), String>) {
    let parse = |program: serde_json::Value| orbital_core::schema::parse_schema(&program.to_string()).unwrap();
    let orbital = |name: &str, entity: &str, asks: serde_json::Value| json!({
        "name": name, "entity": { "name": entity, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [asks]
    });
    let listens = json!([{ "event": "PING", "triggers": "HEARD", "source": { "kind": "orbital", "orbital": "Main", "trait": "Emitter" } }]);
    let late = parse(json!({ "name": "Late", "typeContractVersion": 1, "orbitals": [orbital("Late", "Memo", json!({
        "name": "Hear", "linkedEntity": "Memo", "listens": listens.clone(),
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
            "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD" }] } }))] }));
    let app = parse(json!({ "name": "app", "typeContractVersion": 1,
        "orbitals": [orbital("Main", "Note", json!({
            "name": "Emitter", "linkedEntity": "Note", "emits": [{ "event": "PING", "scope": "external" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", {}]] }] } }))],
        "lazyPages": [{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb",
            "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "embeds": [], "listens": listens }] }] }));
    let nowhere = tempfile_dir("no-lazy-files").join("app.orb");
    let host = boot_in_process(app, &nowhere, lazy(late), &BootEnv::default()).unwrap();
    let posted = crate::host::boot::composed_tests::post(&host.host, "Emitter", "GO");
    (host, posted.map(|_| ()).map_err(|e| e.to_string()))
}

#[test]
fn a_host_with_no_folder_reads_its_lazy_pages_from_what_it_carries() {
    let (host, posted) = after_a_ping(|late| Some(Arc::new(Carried(late))));
    posted.unwrap();
    assert!(host.host.kernel().lazy_pending().is_empty(), "{:?}", host.host.kernel().lazy_pending());
}

#[test]
fn control_without_carried_files_the_lazy_page_stays_unread() {
    let (host, posted) = after_a_ping(|_| None);
    let refused = posted.unwrap_err();
    assert!(refused.contains("Late.orb"), "{refused}");
    assert_eq!(host.host.kernel().lazy_pending(), ["Late"]);
}
