//! The trace of a window's own half: the hops its client kernel traced (EXEC-TRACE), the batches a browser hands the
//! launchpad, one JSON line each. Tracing is an operator's choice, and the trace holds program data.

use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use orbital_core::client::client_core::TracedSink;
use orbital_core::schema::types::ProgramTrace;
use orbital_core::OrbitalSchema;

/// The file the operator asks the window's trace in.
pub const WINDOW_TRACE_FILE: &str = "ORBITAL_WINDOW_TRACE_FILE";

/// What a window traces at when its program states no `trace`; a full queue says how many hops it dropped.
const CAPACITY: NonZeroUsize = NonZeroUsize::new(16_384).unwrap();
const EVERY_MS: u64 = 250;

/// The trace `env` asks of `client`'s window; `None` when it asks for none.
pub fn asked_trace(client: &mut OrbitalSchema, env: &super::boot::BootEnv) -> Result<Option<TracedSink>, String> {
    let Some(file) = env.get(WINDOW_TRACE_FILE).filter(|file| !file.is_empty()) else { return Ok(None) };
    trace_window(client, Path::new(file)).map(Some).map_err(|e| format!("{WINDOW_TRACE_FILE} {file}: {e}"))
}

/// Ask `client` for its trace and append each batch to `file`; the sink goes to the window's core.
fn trace_window(client: &mut OrbitalSchema, file: &Path) -> std::io::Result<TracedSink> {
    let out = parking_lot::Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(file)?);
    client.trace.get_or_insert(ProgramTrace { capacity: CAPACITY, every_ms: EVERY_MS });
    Ok(Arc::new(move |batch| {
        let written = serde_json::to_string(batch).map_err(std::io::Error::other).and_then(|line| writeln!(out.lock(), "{line}"));
        if let Err(error) = written {
            tracing::error!(target: "almadar::client", %error, "window trace not written");
        }
    }))
}
