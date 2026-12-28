//! The trace of a window's own half: the hops its client kernel traced (EXEC-TRACE), the batches a browser hands the
//! launchpad, one JSON line each. Tracing is an operator's choice, and the trace holds program data.

use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use orbital_core::schema::types::ProgramTrace;
use orbital_core::OrbitalSchema;

/// The file the operator asks the window's trace in.
pub const WINDOW_TRACE_FILE: &str = "ORBITAL_WINDOW_TRACE_FILE";
/// Set beside it, the trace also times each pass of the graphics card (EXEC-COST-1), which slows what it times.
pub const WINDOW_TRACE_COST: &str = "ORBITAL_WINDOW_TRACE_COST";

/// Writes one line of the trace.
pub type TraceLine = Arc<dyn Fn(&str) + Send + Sync>;

/// What a window traces at when its program states no `trace`; a full queue says how many hops it dropped.
const CAPACITY: NonZeroUsize = NonZeroUsize::new(16_384).unwrap();
const EVERY_MS: u64 = 250;

/// Where the trace `env` asks of `client`'s window goes, and whether it times the graphics card; `None` when it asks for
/// none.
pub fn asked_trace(client: &mut OrbitalSchema, env: &super::boot::BootEnv) -> Result<Option<(TraceLine, bool)>, String> {
    let Some(file) = env.get(WINDOW_TRACE_FILE).filter(|file| !file.is_empty()) else { return Ok(None) };
    let cost = env.get(WINDOW_TRACE_COST).is_some_and(|asked| !asked.is_empty());
    trace_window(client, Path::new(file)).map(|line| Some((line, cost))).map_err(|e| format!("{WINDOW_TRACE_FILE} {file}: {e}"))
}

/// Ask `client` for its trace and append each line to `file`.
fn trace_window(client: &mut OrbitalSchema, file: &Path) -> std::io::Result<TraceLine> {
    let out = parking_lot::Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(file)?);
    client.trace.get_or_insert(ProgramTrace { capacity: CAPACITY, every_ms: EVERY_MS });
    Ok(Arc::new(move |line| {
        if let Err(error) = writeln!(out.lock(), "{line}") {
            tracing::error!(target: "almadar::client", %error, "window trace not written");
        }
    }))
}
