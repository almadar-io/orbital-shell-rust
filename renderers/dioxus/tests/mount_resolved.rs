//! The renderer mounts a program `orb` already resolved; it never resolves one.

use orbital_client_dioxus::shell::{mount_core, snapshot_json};

fn program(traits: serde_json::Value) -> String {
    serde_json::json!({
        "name": "counter",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Counter", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits,
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Show" }] }]
        }]
    })
    .to_string()
}

#[test]
fn a_resolved_program_mounts_and_renders_its_main_slot() {
    let resolved = program(serde_json::json!([{
        "name": "Show", "linkedEntity": "Counter",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", { "type": "typography", "content": "hello" }]] }]
        }
    }]));
    let (orbitals, traits) = mount_core(&resolved).expect("mount");
    assert_eq!((orbitals, traits), (1, 1));
    assert!(snapshot_json().unwrap().contains("hello"));
}

#[test]
fn control_malformed_json_is_refused_not_resolved() {
    assert!(mount_core("{ not json").is_err());
}

#[test]
fn persistent_entity_without_instances_does_not_get_a_synthetic_row() {
    let resolved = serde_json::json!({
        "name": "todos",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Todo", "persistence": "persistent", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "title", "type": "string", "required": true }
            ] },
            "traits": [{ "name": "Show", "linkedEntity": "Todo", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                    "effects": [["render-ui", "main", { "type": "typography", "content": "Tasks" }]] }]
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Show" }] }]
        }]
    }).to_string();
    mount_core(&resolved).expect("persistent row is created only by an authored effect");
    assert!(snapshot_json().unwrap().contains("Tasks"));
}

struct RecordingKeeper(std::sync::Mutex<Vec<bool>>);

impl orbital_core::client::client_kernel::PortKeeper for RecordingKeeper {
    fn kept(&self) -> orbital_core::client::client_kernel::ClientIn {
        orbital_core::client::client_kernel::ClientIn::Kept {
            identity: Some(serde_json::from_value(serde_json::json!({ "user": { "id": "u1", "name": "Ada" } })).unwrap()),
            locale: None,
            trails: None,
            unread: None,
        }
    }
    fn keep_identity(&self, identity: Option<orbital_core::effects::frame_delta::FrameIdentity>) {
        self.0.lock().unwrap().push(identity.is_some());
    }
    fn keep_locale(&self, _locale: Option<String>) {}
}

fn mount_keeping_ada() -> std::sync::Arc<RecordingKeeper> {
    let schema = orbital_core::schema::parse_schema(
        &serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Ui",
                "entity": { "name": "Chrome", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Header", "linkedEntity": "Chrome", "dispatch": "client",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT",
                          "effects": [["render-ui", "main", { "type": "typography", "content": "hi" }]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Header" }] }]
            }, {
                "name": "People",
                "entity": { "name": "Person", "identity": true, "persistence": "runtime",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
                "traits": []
            }]
        })
        .to_string(),
    )
    .expect("schema");
    let keeper = std::sync::Arc::new(RecordingKeeper(std::sync::Mutex::new(Vec::new())));
    orbital_client_dioxus::shell::mount_schema(schema, None, Some(keeper.clone())).expect("mount");
    keeper
}

fn settle() {
    orbital_client_dioxus::app::APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.core.run_blocking();
        }
    });
}

#[test]
fn a_completed_sign_out_ask_is_reported_so_the_client_kernel_drops_the_kept_identity() {
    let keeper = mount_keeping_ada();
    settle();
    assert_eq!(*keeper.0.lock().unwrap(), vec![true], "the identity is kept before the sign-out");
    orbital_client_dioxus::app::report_host_asked("auth/sign-out", true);
    settle();
    assert_eq!(*keeper.0.lock().unwrap(), vec![true, false], "the completed sign-out dropped it");
}

#[test]
fn control_a_failed_sign_out_or_another_ask_keeps_the_identity() {
    let keeper = mount_keeping_ada();
    settle();
    orbital_client_dioxus::app::report_host_asked("auth/sign-out", false);
    orbital_client_dioxus::app::report_host_asked("audio/play-sound", true);
    settle();
    assert_eq!(*keeper.0.lock().unwrap(), vec![true]);
}
