//! A program whose client and server halves both run in this process: the host `orb serve` runs, reached by a call
//! instead of a socket (G-ORBITAL-CORE-782). A client here is a client of that host like any browser tab.

use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use orbital_core::client::bridge::{HostTopology, ServerBridge};
use orbital_core::client::http::{BridgeError, FeedEvent, HostFeed};
use orbital_core::client::refusal::answer_of_leg;
use orbital_core::effects::response::{EventRequest, EventResponse};
use orbital_core::protocols::ProtocolSide;
use orbital_core::runtime::config::ProgramHalves;
use orbital_core::runtime::native_host::SubstrateSource;
use orbital_core::runtime::os_host::completion::StreamPoll;
use orbital_core::runtime::row_query::{RowPage, RowSetRef};
use orbital_core::runtime::LazySource;
use orbital_core::{OrbitalSchema, Value, ValueMap};
use parking_lot::Mutex;

use super::boot::{boot, release_boot_memory, BootEnv};
use super::runtime::{Host, HostConfig, LegFailure};
use super::store::DriverAdapter;

type Told = Arc<dyn Fn() + Send + Sync>;

/// The client's way to the host of its own process.
pub struct InProcessHost {
    host: Arc<Host>,
    /// The client this host answers, named by its requests; its rows are resolved as that session's viewer.
    client: Mutex<Option<String>>,
    told: Arc<Mutex<Option<Told>>>,
}

/// The program a client-role kernel runs against a server: the same projection the browser receives (EXEC-ENDPOINT-5),
/// so the server's boot and protocol orbitals stay on the server.
pub fn client_half(schema: &OrbitalSchema) -> Result<OrbitalSchema, String> {
    let program = orbital_core::value_serialize::to_value(schema).map_err(|e| format!("client program: {e}"))?;
    let client = orbital_core::effects::runs_on::client_program(program).map_err(|e| format!("client program: {e}"))?;
    orbital_core::value_deserialize::from_value(&client).map_err(|e| format!("client program: {e}"))
}

/// Both halves of `schema` in this process: the client's program, and the host that runs the server's.
pub fn both_halves(
    schema: OrbitalSchema,
    schema_path: &Path,
    lazy: Option<Arc<dyn LazySource>>,
    env: &BootEnv,
) -> Result<(OrbitalSchema, Arc<dyn ServerBridge>), String> {
    let client = client_half(&schema)?;
    let host = boot_in_process(schema, schema_path, lazy, env).map_err(|e| format!("{e:#}"))?;
    Ok((client, Arc::new(host)))
}

/// Boot the server half of `schema` on an in-memory store. Its lazy pages come from `lazy`, else from the files beside
/// `schema_path`.
pub fn boot_in_process(schema: OrbitalSchema, schema_path: &Path, lazy: Option<Arc<dyn LazySource>>, env: &BootEnv) -> anyhow::Result<InProcessHost> {
    let config = HostConfig { halves: ProgramHalves::Split, ..HostConfig::default() };
    let host = boot(schema, schema_path, Arc::new(DriverAdapter::memory()), env, false, config)?;
    if let Some(lazy) = lazy {
        host.kernel().set_lazy_source(lazy);
    }
    release_boot_memory();
    host.kernel().keep_clock();
    super::run::mount_init(&host, ProtocolSide::Server)?;
    Ok(InProcessHost { host, client: Mutex::default(), told: Arc::default() })
}

fn refused((message, code, status): LegFailure) -> BridgeError {
    let body = serde_json::json!({ "success": false, "error": message, "code": code }).to_string();
    match answer_of_leg(status, &body) {
        Err(error) => error,
        Ok(_) => BridgeError::Refused { status, body },
    }
}

/// `request` as the events route hands it to `program/dispatch`: its payload, and the rest as options.
fn dispatch_ask(orbital: &str, request: &EventRequest) -> Result<(Value, ValueMap), BridgeError> {
    let invalid = |e: String| BridgeError::InvalidRequest(e);
    let Value::Object(fields) = orbital_core::value_serialize::to_value(request).map_err(|e| invalid(e.to_string()))? else {
        return Err(invalid("an event request is a record".to_string()));
    };
    let mut options = ValueMap::clone(&fields);
    let payload = request.payload.clone().unwrap_or_else(|| Value::object(ValueMap::default()));
    options.insert("orbital".to_string().into(), Value::string(orbital.to_string()));
    options.insert("wire".to_string().into(), Value::Bool(true));
    options.insert("client".to_string().into(), Value::Bool(true));
    Ok((payload, options))
}

impl ServerBridge for InProcessHost {
    fn register(&self, _: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        Ok(HostTopology::HoldsCircuitState)
    }

    fn send_event_with_options(&self, orbital: &str, event: &str, entity_id: Option<&str>, trait_name: Option<&str>, payload: Value) -> Result<EventResponse, BridgeError> {
        let request = EventRequest {
            event: event.to_string(),
            entity_id: entity_id.map(str::to_string),
            target_trait: trait_name.map(str::to_string),
            payload: Some(payload),
            client_id: self.client.lock().clone(),
            ..Default::default()
        };
        self.send_request(orbital, &request)
    }

    fn send_request(&self, orbital: &str, request: &EventRequest) -> Result<EventResponse, BridgeError> {
        if let Some(client) = &request.client_id {
            *self.client.lock() = Some(client.clone());
        }
        let (payload, options) = dispatch_ask(orbital, request)?;
        let answer = self.host.answer_request(&payload, &options).map_err(refused)?;
        orbital_core::value_deserialize::from_value(&answer).map_err(|e| BridgeError::Parse(e.to_string()))
    }

    fn resolve_rows(&self, reference: &RowSetRef) -> Result<RowPage, BridgeError> {
        let client = self.client.lock().clone();
        // With no session named the host would resolve as the program itself.
        let Some(client) = client else {
            return Err(BridgeError::InvalidRequest("no client has opened a page, so a row set has no viewer".to_string()));
        };
        self.host.resolve_rows(Some(&client), reference).map_err(BridgeError::Server)
    }

    fn open_feed(&self, client_id: &str, since: Option<&str>) -> Option<Box<dyn HostFeed>> {
        Some(Box::new(InProcessFeed::open(&self.host, client_id, since, Arc::clone(&self.told))))
    }

    fn on_landed(&self, told: Told) {
        *self.told.lock() = Some(told);
    }
}

/// One client's live stream, read on its own thread as the socket's reader is. Dropping it ends the thread at its next item.
struct InProcessFeed {
    events: Mutex<Receiver<FeedEvent>>,
    /// Dropped with the feed, so the host frees the client's session at once and not at the next item.
    source: Arc<Mutex<Option<SubstrateSource>>>,
}

impl InProcessFeed {
    fn open(host: &Arc<Host>, client: &str, since: Option<&str>, told: Arc<Mutex<Option<Told>>>) -> Self {
        let (tx, events) = channel();
        // Subscribed before the stream opens, so no item is made between the two unheard.
        let (mut made, source) = (host.live_made(), host.live_stream(client.to_string(), since.map(str::to_string)));
        let source = Arc::new(Mutex::new(Some(source)));
        let read = Arc::clone(&source);
        #[allow(clippy::disallowed_methods)] // the live stream's reader: it waits for items, never a kernel step
        std::thread::spawn(move || {
            let tell = || {
                let told = told.lock().clone();
                if let Some(told) = told {
                    told();
                }
            };
            let mut open = tx.send(FeedEvent::Opened).is_ok();
            while open {
                open = read.lock().as_mut().is_some_and(|source| pass(source, &tx));
                tell();
                open = open && made.wait();
            }
        });
        Self { events: Mutex::new(events), source }
    }
}

/// Hand on what `source` holds now; `false` once the stream is over.
fn pass(source: &mut SubstrateSource, tx: &Sender<FeedEvent>) -> bool {
    loop {
        let event = match source() {
            StreamPoll::Item(item) => {
                let text = |key: &str| match &item {
                    Value::Object(fields) => fields.get(key).and_then(Value::as_str).map(str::to_string),
                    _ => None,
                };
                let Some(data) = text("text") else { continue };
                FeedEvent::Frame { id: text("id"), data }
            }
            StreamPoll::Waiting => return true,
            StreamPoll::Ended => FeedEvent::Closed { refused: false },
            StreamPoll::Failed(error) => {
                tracing::error!(target: orbital_core::logging::ns::SERVER_DATA, %error, "the in-process live stream failed");
                FeedEvent::Closed { refused: true }
            }
        };
        let over = matches!(event, FeedEvent::Closed { .. });
        if tx.send(event).is_err() || over {
            return false;
        }
    }
}

impl HostFeed for InProcessFeed {
    fn drain(&self) -> Vec<FeedEvent> {
        self.events.lock().try_iter().collect()
    }
}

impl Drop for InProcessFeed {
    fn drop(&mut self) {
        let _closed = self.source.lock().take();
    }
}

#[cfg(test)]
#[path = "in_process_tests.rs"]
mod tests;
