//! Backend-neutral mount/drive/snapshot core shared by the web (wasm) and
//! native (Blitz) shells. ONE schema pipeline, ONE event circuit
//! (`KernelBridge` + `ClientCore`), ONE pattern registry — the shells only
//! differ in how the Dioxus vdom is painted (DOM vs wgpu) and how user
//! events arrive (JS bridge vs winit). Extracted from `web.rs` so neither
//! shell carries a copy.

use std::sync::Arc;

use orbital_core::client::bridge::{KernelBridge, ServerBridge};
use orbital_core::client::client_kernel::PortKeeper;
use orbital_core::runtime::config::ProgramHalves;
use orbital_core::runtime::LazySource;
use orbital_core::{OrbitalSchema, Value};

use crate::app::{AppState, APP};
use crate::client_core::ClientCore;

/// Log namespace — mirrors `@almadar/logger`'s `almadar:ui-wasm`
/// (Rust `tracing` targets use `::`).
pub const NS: &str = "almadar::ui_wasm_dioxus";

/// Register a program `orb` resolved (`orb resolve`), build the circuit and
/// registry, and store them in the shared [`APP`] cell. Returns
/// `(orbital_count, trait_count)` for the caller's log line. Backend-neutral:
/// no DOM, no window.
pub fn mount_core(schema_json: &str) -> Result<(usize, usize), String> {
    let schema = orbital_core::schema::parse_schema(schema_json)
        .map_err(|e| format!("parse schema: {e}"))?;
    mount_schema(schema, None, None)
}

/// [`mount_core`] of a program the host already parsed.
/// `lazy` is where the program's lazy pages are read from (EXEC-LOAD-2); `keep` remembers the viewer's identity and
/// locale across restarts (native desktop only).
pub fn mount_schema(
    schema: OrbitalSchema,
    lazy: Option<Arc<dyn LazySource>>,
    keep: Option<Arc<dyn PortKeeper>>,
) -> Result<(usize, usize), String> {
    let server = KernelBridge::new(schema.clone(), orbital_core::runtime::config::HostScheduler::CallingThread).map_err(|e| format!("server bridge: {e}"))?;
    Ok(mount_circuit(client_circuit(schema, Arc::new(server), lazy, keep, ProgramHalves::Whole)))
}

/// [`mount_core`] over a caller's bridge (a live server, or a seeded kernel): the circuit is a client-role kernel
/// whose server legs go to `bridge`, so its ticks run through the kernel's frame loop. `halves` is `Split` for a
/// bridge to a server that runs the other half (EXEC-TICK-3).
pub fn mount(
    schema: OrbitalSchema,
    bridge: Arc<dyn ServerBridge>,
    lazy: Option<Arc<dyn LazySource>>,
    halves: ProgramHalves,
) -> Result<(usize, usize), String> {
    Ok(mount_circuit(client_circuit(schema, bridge, lazy, None, halves)))
}

fn client_circuit(
    schema: OrbitalSchema,
    bridge: Arc<dyn ServerBridge>,
    lazy: Option<Arc<dyn LazySource>>,
    keep: Option<Arc<dyn PortKeeper>>,
    halves: ProgramHalves,
) -> ClientCore {
    let core = ClientCore::reading(schema, Some(bridge), lazy, halves, orbital_core::runtime::config::HostScheduler::CallingThread);
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    let core = core.answering_gpu(Arc::new(|| Arc::new(orbital_canvas::GpuHost::new())));
    match keep {
        Some(keeper) => core.keeping(keeper),
        None => core,
    }
}

/// Install a server-backed circuit before its first INIT. The native root starts
/// that mount after opening the window so HTTP cannot hold the first frame.
#[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
pub fn mount_remote(
    schema: OrbitalSchema,
    bridge: Arc<dyn ServerBridge>,
    lazy: Option<Arc<dyn LazySource>>,
    keep: Option<Arc<dyn PortKeeper>>,
) -> Result<(usize, usize), String> {
    let core = client_circuit(schema, bridge, lazy, keep, ProgramHalves::Split);
    let trait_count = core.schema.orbitals.iter().map(|o| o.traits.len()).sum();
    let orbital_count = core.schema.orbitals.len();
    let registry = crate::registry::default_registry();
    APP.with(|cell| {
        *cell.borrow_mut() = Some(AppState {
            core,
            registry,
            remote: true,
            #[cfg(not(target_arch = "wasm32"))]
            kv: Default::default(),
        })
    });
    Ok((orbital_count, trait_count))
}

/// Keep the mounted program's `kv/` stores under `folder`.
#[cfg(not(target_arch = "wasm32"))]
pub fn keep_stores_in(folder: &std::path::Path) -> Result<(), String> {
    APP.with(|cell| {
        let mut app = cell.borrow_mut();
        let state = app.as_mut().ok_or("app not mounted")?;
        state.kv = orbital_core::runtime::kv_host::KvStores::of_program(folder, &state.core.schema);
        Ok(())
    })
}

/// Mount a circuit the caller already wired. A core built with a client-role kernel
/// ([`ClientCore::reading`]) is the one that resolves row-set markers at paint.
pub fn mount_circuit(mut core: ClientCore) -> (usize, usize) {
    let trait_count: usize = core.schema.orbitals.iter().map(|o| o.traits.len()).sum();
    let orbital_count = core.schema.orbitals.len();

    core.start(None);
    core.run_blocking();
    tracing::info!(
        target: NS,
        state = %core.current_state,
        ui_slots = ?core.ui_slots.keys().collect::<Vec<_>>(),
        trait_content = ?core.trait_content.keys().collect::<Vec<_>>(),
        "init done"
    );

    let registry = crate::registry::default_registry();

    APP.with(|cell| {
        *cell.borrow_mut() = Some(AppState {
            core,
            registry,
            remote: false,
            #[cfg(not(target_arch = "wasm32"))]
            kv: Default::default(),
        });
    });
    (orbital_count, trait_count)
}

/// Run `f` against the mounted circuit.
pub fn with_core<R>(f: impl FnOnce(&mut ClientCore) -> R) -> Result<R, String> {
    APP.with(|cell| cell.borrow_mut().as_mut().map(|state| f(&mut state.core)))
        .ok_or_else(|| "the app is not mounted".to_string())
}

/// Drive one event synchronously through the circuit. Empty / `null` payload
/// is allowed. The caller pokes the paint layer to re-render afterwards
/// (`poke_rerender` on web; Blitz invalidates through the same signal).
pub fn drive_event(event: &str, payload_json: &str) -> Result<(), String> {
    let payload: Value = if payload_json.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(payload_json).map_err(|e| e.to_string())?
    };
    let mut drove = false;
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.core.drive_blocking(event, None, payload);
            drove = true;
        }
    });
    if !drove {
        return Err(format!(
            "send_event('{event}') before start — app not mounted"
        ));
    }
    tracing::info!(target: NS, event, "event dispatched");
    Ok(())
}

/// Snapshot current render state as JSON (`current_state`, `slots`,
/// `trait_content`) — the same shape the TS bridge consumes on web.
pub fn snapshot_json() -> Result<String, String> {
    let mut out: Option<String> = None;
    APP.with(|cell| {
        if let Some(state) = cell.borrow().as_ref() {
            let core = &state.core;
            let slots: Vec<&String> = core.ui_slots.keys().collect();
            let snap = serde_json::json!({
                "current_state": core.current_state,
                "slots": slots,
                "trait_content": core.trait_content,
            });
            out = serde_json::to_string(&snap).ok();
        }
    });
    out.ok_or_else(|| "app not mounted".to_string())
}

/// Current active state-machine state.
pub fn current_state_string() -> Result<String, String> {
    let mut state: Option<String> = None;
    APP.with(|cell| {
        if let Some(s) = cell.borrow().as_ref() {
            state = Some(s.core.current_state.clone());
        }
    });
    state.ok_or_else(|| "app not mounted".to_string())
}

/// Unmount: drop the app state (the vdom renders the empty branch).
pub fn unmount() {
    APP.with(|cell| *cell.borrow_mut() = None);
}

/// Fire every due scheduled tick through the circuit — the native frame-hook
/// driver (vendored `dioxus-native` patch invokes this on `RedrawRequested`,
/// the vsync cadence). Returns true when any tick fired, so the caller pokes a
/// re-render only when state actually advanced.
pub fn drive_ticks() -> bool {
    let mut fired = false;
    APP.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            fired = state.core.drive_ticks_blocking();
        }
    });
    fired
}

/// `orb resolve <path>`: a `.lolo` or `.orb` program as the resolved `.orb`
/// JSON [`mount_core`] takes. `ORB_BIN` names the binary, else `orb` on PATH.
#[cfg(not(target_arch = "wasm32"))]
pub fn orb_resolve(path: &std::path::Path) -> Result<String, String> {
    let out = run_orb_resolve(path, None)?;
    String::from_utf8(out).map_err(|e| format!("orb resolve printed non-UTF-8: {e}"))
}

/// [`orb_resolve`] written to `output` with the program's lazy pages beside it (EXEC-LOAD-1), for a host that opens
/// them through [`orbital_core::runtime::FileLazySource`].
#[cfg(not(target_arch = "wasm32"))]
pub fn orb_resolve_to(path: &std::path::Path, output: &std::path::Path) -> Result<String, String> {
    run_orb_resolve(path, Some(output))?;
    std::fs::read_to_string(output).map_err(|e| format!("{}: {e}", output.display()))
}

#[cfg(not(target_arch = "wasm32"))]
fn run_orb_resolve(path: &std::path::Path, output: Option<&std::path::Path>) -> Result<Vec<u8>, String> {
    let orb = std::env::var("ORB_BIN").unwrap_or_else(|_| "orb".to_string());
    let mut command = std::process::Command::new(&orb);
    command.arg("resolve").arg(path);
    if let Some(output) = output {
        command.arg("-o").arg(output);
    }
    let out = command.output().map_err(|e| format!("{orb} resolve {}: {e}", path.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{orb} resolve {} exited {}: {}",
            path.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out.stdout)
}
