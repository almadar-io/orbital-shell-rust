//! The native program host: one `orbital_core::RuntimeKernel` with the native ports a program asks for, the host every
//! native consumer boots a program on (`orb run`, `cli-*` programs, `orb mcp --program`, the add-ons, the generated Rust app).

#[path = "trace.rs"]
mod trace;
use trace::TraceJournal;

/// Answers the completion sink's asks with the program's current native host, recording each in the trace.
struct HostAnswerer {
    host: std::sync::Weak<RwLock<Arc<NativeHost>>>,
    trace: Arc<TraceJournal>,
}

impl CompletionAnswerer for HostAnswerer {
    fn answer(&self, ask: &orbital_core::runtime::kernel::Answering, request: &IoRequest) -> IoAnswer {
        let Some(host) = self.host.upgrade() else {
            return IoAnswer::Unprovided;
        };
        let current = host.read().clone();
        let answer = current.answer(ask, request);
        self.trace.record_ask(ask.dispatch_id(), request, &answer);
        answer
    }

    fn start_later(&self, kernel: &RuntimeKernel, ask: &orbital_core::runtime::kernel::Answering, request: &IoRequest, done: LaterDone) {
        let Some(host) = self.host.upgrade() else {
            return done(IoAnswer::Unprovided);
        };
        let current = host.read().clone();
        let dispatch = ask.dispatch_id();
        let traced = self.trace.wanted().then(|| (self.trace.clone(), request.clone()));
        CompletionAnswerer::start_later(&*current, kernel, ask, request, Box::new(move |answer| {
            if let Some((trace, asked)) = &traced {
                trace.record_ask(dispatch, asked, &answer);
            }
            done(answer);
        }));
    }
}

/// A step whose event payload holds this many bytes (a file read into the program) gives the allocator's freed pages back.
const MEMORY_SETTLE_PAYLOAD_BYTES: u64 = 1 << 20;
pub use orbital_core::runtime::dispatch_trace::{TraceEffect, TraceEmit, TraceTransition};

use orbital_core::effects::{DeliveryRecord, DispatchLog};
use orbital_core::runtime::credentials::{credentials_with_rows, declared_credential_names, Credentials};
use orbital_core::runtime::kernel::guest_hosting::GuestIntegrations;
use orbital_core::runtime::kernel::inbound::{deliver_inbound_waiting, inbound_answer_value, inbound_dispatch_failed, post_inbound, InboundDelivery, InboundPost};
use orbital_core::runtime::native_host::NativeHost;
use orbital_core::runtime::os_host::completion::{
    CompletionAnswerer, CompletionDone, KernelCompletionSink, TakenRun,
};
use orbital_core::runtime::os_host::OsHandles;
use orbital_core::runtime::resumable::{
    CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest, LaterDone,
};
use orbital_core::runtime::entity_source::QueryAnswer;
use orbital_core::runtime::row_query::{
    RowIdPage, RowPage, RowQuery, RowSetRef, RowWriteBatch, RowWriteOp, RowWriteOutcome,
};
pub use orbital_core::runtime::{
    EntitySummary, OrbitalDetail, OrbitalInfo, ProcessEventResult, RuntimeStats,
};
use orbital_core::ValueMap;
use orbital_core::{
    runtime::{config::KernelRole, config::ProgramHalves, EntitySource,KernelConfig, KernelError, RuntimeKernel},
    LiveBroadcastItem, RuntimeEnvironment, SharedEventBus, TraitState, Value,
};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::broadcast;

/// Ring buffer size for the `/api/events` live-broadcast channel. A lagging
/// subscriber drops the oldest items rather than blocking dispatch (`broadcast_live`
/// never awaits a slow reader).
// A streamed lesson pushes thousands of items in seconds while each one is stepped as its own delivery: the buffer holds a
// whole burst so a session stream that falls behind catches up instead of skipping items.
const LIVE_BROADCAST_CAPACITY: usize = 4096;

use super::error::HostError;
use orbital_core::failure::Refusal;
use super::store::PersistenceAdapter;

/// Host configuration
#[derive(Clone)]
pub struct HostConfig {
    /// The rows of `[runtime]` entities live in the kernel and are never an adapter call (EXEC-TICK-5, D-5).
    pub runtime_rows_in_kernel: bool,
    /// The host of the substrate operators (`program/*`, `behavior/*`): `orb` installs its own; without one they fail.
    pub substrate: Option<SubstratePort>,
    /// The dispatch stamp source every `@now` reads (`KernelConfig::clock`); `None` is the wall clock.
    pub clock: Option<orbital_core::runtime::DispatchClock>,
    /// Where the program's `cwd`/`home`/`exe-dir`/`env` grants and paths are anchored; `None` is this process's.
    pub anchors: Option<orbital_core::runtime::os_host::OsAnchors>,
    /// How long a session whose live stream never opened may stay quiet before the kernel frees it (EXEC-DIST-9);
    /// `None` never frees one. The guests this host opens get the same.
    pub unconnected_session_expiry: Option<std::time::Duration>,
    /// The role this host runs the kernel as; the kernel derives its unit budget from it (`KernelConfig::for_role`).
    /// The guests this host opens take the same role.
    pub role: KernelRole,
    /// The directory the compiled islands of each trait that runs are kept in: `Some` makes this process compile them
    /// in the background (EXEC-EVAL-14); `None` compiles nothing.
    pub compile_islands: Option<std::path::PathBuf>,
    /// Whether another kernel runs the other half of the programs this host boots (`KernelConfig::halves`, EXEC-TICK-3).
    pub halves: ProgramHalves,
    /// Where the files this program reads are recorded, when its host reuses what rests on them; `None` records nothing.
    pub reads: Option<orbital_core::read_set::ReadRecorder>,
    /// What the program's pure callbacks made in its last run, for a host that keeps it (EXEC-EVAL-15).
    pub kept_results: Option<Arc<orbital_core::evaluator::kept_results::KeptResults>>,
}

impl std::fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostConfig")
            .field("runtime_rows_in_kernel", &self.runtime_rows_in_kernel)
            .field("substrate", &self.substrate)
            .field("clock", &self.clock.as_ref().map(|_| "pinned"))
            .field("anchors", &self.anchors)
            .field("unconnected_session_expiry", &self.unconnected_session_expiry)
            .field("role", &self.role)
            .field("compile_islands", &self.compile_islands)
            .field("halves", &self.halves)
            .field("reads", &self.reads)
            .field("kept_results", &self.kept_results.is_some())
            .finish()
    }
}

/// A substrate handler a host installs (`orbital_core` `SubstrateHandler`).
#[derive(Clone)]
pub struct SubstratePort(pub Arc<dyn orbital_core::effects::executor::SubstrateHandler>);

impl std::fmt::Debug for SubstratePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubstratePort")
    }
}

/// The server's substrate host: it answers the event-request form of `program/dispatch` itself
/// (EXEC-AGENT-1), in the session of the dispatch that asked, on the asking thread, and hands every other
/// op to the host `orb` installs ([`HostConfig::substrate`]).
struct SelfSubstrate {
    runtime: std::sync::OnceLock<std::sync::Weak<Host>>,
    host: Option<Arc<dyn orbital_core::effects::executor::SubstrateHandler>>,
}

impl SelfSubstrate {
    fn shared(&self) -> Option<Arc<Host>> {
        self.runtime.get().and_then(std::sync::Weak::upgrade)
    }

    /// The work of a deferred keyed op (EXEC-QUEUE-13), built on the asking thread: it runs in the session that thread
    /// entered, so a deferred `program/dispatch` keeps the asking session's identity (EXEC-AGENT-1), and for the tab that
    /// thread served, so what that dispatch defers in turn completes on the asking tab (EXEC-QUEUE-10).
    fn later(self: &Arc<Self>, op: &str, args: &[Value], asker: &orbital_core::runtime::resumable::Asker) -> orbital_core::runtime::native_host::SubstrateWork {
        let (this, op, args) = (Arc::clone(self), op.to_string(), args.to_vec());
        // In a program step the asking session is the step's asker (EXEC-FIELD-3), not the program session.
        let session = asker.session().map(str::to_string);
        let posted = Posted::asked(asker);
        Box::new(move || {
            let runtime = this.shared();
            let _turn = runtime.as_ref().zip(session.as_deref()).map(|(runtime, session)| runtime.kernel.host_turn(Some(session)));
            this.run_for(&posted, &op, &args)
        })
    }

    /// A keyed event request its client numbered (EXEC-CONC-8): it may wait for one its client made earlier, so it is
    /// answered once it lands and no thread is held for it. `None` for every other op.
    fn numbered_request(&self, op: &str, args: &[Value], asker: &orbital_core::runtime::resumable::Asker) -> Option<orbital_core::runtime::native_host::SubstrateStart> {
        let [_, payload, Value::Object(options)] = args else { return None };
        if op != "program/dispatch" || !is_numbered(options) || options.contains_key("reply") {
            return None;
        }
        let runtime = self.shared()?;
        let (payload, options, posted) = (payload.clone(), options.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<ValueMap>(), Posted::asked(asker));
        Some(Box::new(move |done| runtime.request_answer_later(&payload, &options, posted, Box::new(move |answered| done(answered.map_err(leg_refused))))))
    }

    /// `program/live { clientId?, guest? }`: this host's live broadcast for the connection `clientId` ([`host_live_stream`]),
    /// or, naming a hosted `guest`, that guest's host's.
    fn live_source(&self, op: &str, args: &[Value], asker: &orbital_core::runtime::resumable::Asker) -> Option<orbital_core::runtime::native_host::SubstrateSource> {
        use orbital_core::runtime::os_host::completion::StreamPoll;
        if op != "program/live" {
            return None;
        }
        let runtime = self.shared()?;
        let options = match orbital_core::runtime::kernel::request::live_ask_options(args) {
            Ok(options) => options,
            Err(refused) => return Some(Box::new(move || StreamPoll::Failed(refused.clone()))),
        };
        if options.get("kind").and_then(Value::as_str) == Some("trace") {
            return Some(match options.get("guest") {
                Some(guest) => guest_trace_stream(&runtime, asker, guest, &options),
                None => runtime.trace.source(&options),
            });
        }
        if options.get("kind").and_then(Value::as_str) == Some("guest") {
            let Some(guest) = options.get("guest").and_then(Value::as_str).map(str::to_string) else {
                return Some(Box::new(|| StreamPoll::Failed("program/live kind guest needs a guest".to_string())));
            };
            if let Err(refused) = runtime.kernel.asked_turn(asker).follow_guest(&guest) {
                return Some(Box::new(move || StreamPoll::Failed(refused.clone())));
            }
            let host = Arc::downgrade(&runtime);
            return Some(Box::new(move || {
                let Some(runtime) = host.upgrade() else { return StreamPoll::Ended };
                match runtime.kernel.guest_live_pass(&guest) {
                    Ok(orbital_core::runtime::kernel::GuestTicks::Painted(answer)) => StreamPoll::Item(answer),
                    Ok(orbital_core::runtime::kernel::GuestTicks::Idle) => StreamPoll::Waiting,
                    Ok(orbital_core::runtime::kernel::GuestTicks::Closed) => StreamPoll::Ended,
                    Err(error) => StreamPoll::Failed(error),
                }
            }));
        }
        let client_id = options.get("clientId").and_then(Value::as_str).map(str::to_string);
        // A hosted guest runs on a host of its own: its viewer's items are on that host's stream, never on this one (EXEC-CONC-7).
        if let Some(guest) = options.get("guest").and_then(Value::as_str) {
            let unknown = format!("no hosted guest {guest}");
            return Some(match runtime.kernel.asked_turn(asker).guest_live_source(guest, &options) {
                Ok(Some(source)) => source,
                Ok(None) => Box::new(move || StreamPoll::Failed(unknown.clone())),
                Err(refused) => Box::new(move || StreamPoll::Failed(refused.clone())),
            });
        }
        let since = options.get("since").and_then(Value::as_str).map(str::to_string);
        Some(host_live_stream(&runtime, client_id, since))
    }
}

/// A guest's hop batch as its opener reads it: the kernel's batch naming the guest.
#[derive(serde::Serialize)]
struct GuestHopBatch<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    guest: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped: Option<orbital_core::runtime::kernel::HopDropped>,
    hops: Vec<orbital_core::runtime::kernel::TraceHop>,
}

/// `program/live { kind: "trace", guest, hops: true }`: the hops of a guest this asker opened with `trace`, each batch
/// naming the guest.
fn guest_trace_stream(
    runtime: &Arc<Host>,
    asker: &orbital_core::runtime::resumable::Asker,
    guest: &Value,
    options: &ValueMap,
) -> orbital_core::runtime::native_host::SubstrateSource {
    use orbital_core::runtime::os_host::completion::StreamPoll;
    let failed = |reason: String| -> orbital_core::runtime::native_host::SubstrateSource { Box::new(move || StreamPoll::Failed(reason.clone())) };
    let Some(guest) = guest.as_str().map(str::to_string) else {
        return failed("program/live: a trace `guest` is a guest handle".to_string());
    };
    let hops = options.get("hops").and_then(Value::as_bool) == Some(true);
    let selects = ["traits", "seedEntityId", "instance", "cost", "steps", "capacity"].iter().any(|name| options.contains_key(*name));
    if !hops || selects {
        return failed("program/live: a guest trace gives every hop of the guest: it takes `hops: true` and selects nothing; its capacity is stated at `program/open { trace: { capacity } }`".to_string());
    }
    let subscription = match runtime.kernel.asked_turn(asker).guest_trace_source(&guest) {
        Ok(subscription) => subscription,
        Err(refused) => return failed(refused),
    };
    let host = Arc::downgrade(runtime);
    Box::new(move || {
        let Some(runtime) = host.upgrade() else { return StreamPoll::Ended };
        // Read before the queue, so hops written before the close are still delivered.
        let closed = runtime.kernel.guest_kernel(&guest).is_none();
        match subscription.take_all() {
            Some(batch) => {
                let item = GuestHopBatch { kind: "trace", guest: &guest, dropped: batch.dropped, hops: batch.hops };
                let item = serde_json::to_value(&item).expect("a hop batch serializes");
                StreamPoll::Item(serde_json::from_value(item).expect("a hop batch holds JSON values"))
            }
            None if closed => StreamPoll::Ended,
            None => StreamPoll::Waiting,
        }
    })
}

/// `host`'s live broadcast for the connection `client_id`, as `orb serve`'s `/api/events` carries it: an item goes to the
/// stream when it is addressed to that connection (`LiveBroadcastItem::addressed_to`), with only the rows the identity bound to
/// the `client_id` session (the anonymous viewer when none is) may read.
fn host_live_stream(runtime: &Arc<Host>, client_id: Option<String>, since: Option<String>) -> orbital_core::runtime::native_host::SubstrateSource {
    use orbital_core::runtime::os_host::completion::StreamPoll;
    if let Some(client) = client_id {
        return client_live_stream(runtime, client, since);
    }
    let mut stream = runtime.kernel.open_anonymous_live_stream();
    let host = Arc::downgrade(runtime);
    Box::new(move || {
        let Some(runtime) = host.upgrade() else { return StreamPoll::Ended };
        match stream.next(&runtime.kernel) {
            Ok(Some(value)) => StreamPoll::Item(value),
            Ok(None) => StreamPoll::Waiting,
            Err(error) => StreamPoll::Failed(error.to_string()),
        }
    })
}

/// [`host_live_stream`] for a named client, the kernel's live stream of it: every frame carries its `id`
/// (`<boot>-<n>`), and a stream opened with `since` resumes after that frame, so what was made while the client had no
/// stream is not lost.
fn client_live_stream(runtime: &Arc<Host>, client: String, since: Option<String>) -> orbital_core::runtime::native_host::SubstrateSource {
    use orbital_core::runtime::os_host::completion::StreamPoll;
    let mut stream = match runtime.kernel.open_live_stream(&client, since.as_deref()) {
        Ok(stream) => stream,
        Err(refused) => {
            let mut refused = Some(refused);
            return Box::new(move || refused.take().map_or(StreamPoll::Ended, StreamPoll::Failed));
        }
    };
    let host = Arc::downgrade(runtime);
    Box::new(move || {
        let Some(runtime) = host.upgrade() else { return StreamPoll::Ended };
        match stream.next(&runtime.kernel) {
            Ok(Some(frame)) => StreamPoll::Item(frame.value(stream.client(), runtime.kernel.clock_now())),
            Ok(None) => StreamPoll::Waiting,
            Err(error) => StreamPoll::Failed(error.to_string()),
        }
    })
}

impl orbital_core::effects::executor::SubstrateHandler for SelfSubstrate {
    fn held_bytes(&self) -> u64 {
        self.host.as_ref().map_or(0, |host| host.held_bytes())
    }

    fn run(&self, op: &str, args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
        self.run_for(&Posted::default(), op, args)
    }

    /// The ops this host answers itself rest on its kernel and are followed by nobody.
    fn follows_reads(&self, op: &str) -> bool {
        !matches!(op, "program/live" | "program/dispatch" | "program/inputs" | "program/resolve-rows") && self.host.as_ref().is_some_and(|host| host.follows_reads(op))
    }

    /// The op for the asking dispatch's tab, in its route mount (the kernel's sink names both on the asker).
    fn run_as(&self, asker: &orbital_core::runtime::resumable::Asker, op: &str, args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
        self.run_for(&Posted::asked(asker), op, args)
    }
}

impl SelfSubstrate {
    fn run_for(&self, posted: &Posted, op: &str, args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
        use orbital_core::effects::executor::SubstrateFailure;
        let failure = |message: String| SubstrateFailure { message, errors: Vec::new() };
        if op == "program/live" {
            return Err(failure("program/live streams to its onMessage route: give it a key and an onMessage route".to_string()));
        }
        if !matches!(op, "program/dispatch" | "program/inputs" | "program/resolve-rows") {
            return match &self.host {
                Some(host) => host.run(op, args),
                None => Err(failure(format!("no substrate host configured for {op}"))),
            };
        }
        let runtime = self
            .runtime
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| failure(format!("{op}: this host is not shared (Host::shared)")))?;
        match op {
            "program/resolve-rows" => {
                return runtime.resolve_rows_answer(posted, args).map_err(|(message, status)| SubstrateFailure {
                    errors: status
                        .map(|(code, status)| vec![Value::object(ValueMap::from_iter([("code".into(), Value::from(code)), ("message".into(), Value::from(message.clone())), ("status".into(), Value::from(i64::from(status)))]))])
                        .unwrap_or_default(),
                    message,
                })
            }
            "program/inputs" => return runtime.inputs_answer(args).map_err(failure),
            _ => {}
        }
        // A keyed call's `reply` wait is the kernel's: it asks this host for the dispatch alone.
        if matches!(args, [_, _, Value::Object(options)] if options.contains_key("reply")) {
            return Err(failure("program/dispatch: a reply is waited for only on a call the kernel's completion sink holds".to_string()));
        }
        let request: Option<ValueMap> = match args {
            [_, _, Value::Object(options)] => Some(options.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            _ => None,
        };
        if let (Some(options), [_, payload, _]) = (request.filter(|options| !options.is_empty()), args) {
            let answer = runtime.request_answer_for(posted, payload, &options).map_err(|(message, code, status)| SubstrateFailure {
                errors: vec![Value::object(ValueMap::from_iter([("code".into(), Value::from(code)), ("message".into(), Value::from(message.clone())), ("status".into(), Value::from(i64::from(status)))]))],
                message,
            })?;
            return Ok(answer);
        }
        Err(failure("program/dispatch: the host is asked for an event request".to_string()))
    }
}

/// Hosts every guest this host's kernel opens as a host of its own over in-memory rows (EXEC-CONC-7), so a guest's self
/// `program/dispatch`, keyed asks and route mounts are answered as a served program's are, under the grants it was passed.
/// A guest opened with `program: true` is answered by `substrate`, this host's own program port.
struct HostGuests {
    substrate: Option<SubstratePort>,
    unconnected_session_expiry: Option<std::time::Duration>,
    role: KernelRole,
    /// The opening host's anchors: a guest's commands are looked up on their `PATH`.
    anchors: orbital_core::runtime::os_host::OsAnchors,
}

impl orbital_core::runtime::kernel::guest_hosting::GuestHosting for HostGuests {
    fn open(&self, integrations: GuestIntegrations, cwd: Option<&str>, env: &[(String, Option<String>)], program: bool) -> Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost> {
        let mut config = HostConfig::default();
        if program {
            config.substrate = self.substrate.clone();
        }
        config.unconnected_session_expiry = self.unconnected_session_expiry;
        config.role = self.role;
        config.halves = ProgramHalves::Split;
        let host = Host::build(Arc::new(super::store::DriverAdapter::memory()), config, OperatorStore::Withheld(guest_anchors(&self.anchors, cwd, env)));
        let host = match integrations {
            GuestIntegrations::Live => host,
            GuestIntegrations::Mock => host.holding_no_credentials(),
        };
        for (name, value) in env {
            host.handles.set_env(name, value.clone());
        }
        let host = host.shared();
        let live = Mutex::new(host.subscribe_live());
        Arc::new(GuestOf { host, live })
    }

    /// Answered by this host's program port (`SubstrateHandler::resolved_program`): the resolved program, and each lazy
    /// program it resolved under the file (`orbRef`) its lazy page names, typed from the file with no value between.
    fn read_program(&self, path: &str) -> Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>), orbital_core::effects::executor::SubstrateFailure> {
        let Some(SubstratePort(port)) = &self.substrate else {
            return Err(orbital_core::runtime::agent_ports::guest_failure(
                orbital_core::runtime::os::OsErrorKind::Unsupported,
                format!("program/open: this host has no program port to read {path}"),
            ));
        };
        port.resolved_program(path)
    }

    /// Answered by this host's program port (`behavior/resolve <behavior> { lazy: <file> }`), which resolves the one page.
    fn lazy_program(&self, behavior: &str, file: &str, split_pages: bool) -> Result<orbital_core::OrbitalSchema, orbital_core::effects::executor::SubstrateFailure> {
        let failure = |message: String| orbital_core::effects::executor::SubstrateFailure { message, errors: Vec::new() };
        let Some(SubstratePort(port)) = &self.substrate else {
            return Err(orbital_core::runtime::agent_ports::guest_failure(
                orbital_core::runtime::os::OsErrorKind::Unsupported,
                format!("program/open: this host has no program port to resolve the lazy pages of `{behavior}`"),
            ));
        };
        let named: Value = Value::object(ValueMap::from_iter([("behavior".into(), Value::from(behavior))]));
        let mut options = ValueMap::from_iter([("lazy".into(), Value::from(file))]);
        if split_pages {
            options.insert("splitPages".into(), Value::Bool(true));
        }
        let options: Value = Value::object(options);
        let answer = port.run("behavior/resolve", &[named, options])?;
        orbital_core::value_deserialize::from_value(&answer)
            .map_err(|e| failure(format!("behavior/resolve: the lazy program `{file}` of `{behavior}` is not a resolved program: {e}")))
    }
}

/// A guest's anchors (EXEC-CONC-7): this process's directories, `cwd` as its start directory, an environment that
/// holds `env` alone, the kernel's account of what the opener passed and granted by name, and commands looked up on
/// the `opener`'s boot `PATH`.
fn guest_anchors(opener: &orbital_core::runtime::os_host::OsAnchors, cwd: Option<&str>, env: &[(String, Option<String>)]) -> orbital_core::runtime::os_host::OsAnchors {
    let mut anchors = orbital_core::runtime::os_host::OsAnchors::of_process();
    if let Some(dir) = cwd {
        anchors.start = Some(std::path::PathBuf::from(dir));
    }
    anchors.tools = opener.guest_tools();
    anchors.env = Default::default();
    anchors.env = anchors.env.overlaid(env);
    anchors
}

/// Whether a host's credentials read the operator's store: a guest's never do.
/// A guest's host is built from its own anchors, so the process environment is never its credential source.
enum OperatorStore {
    Layered,
    Withheld(orbital_core::runtime::os_host::OsAnchors),
}

/// A guest's host, and its live stream: the dispatches it ran on its own for a viewer wait there for the next tick pass.
/// What its opener asks of it naming no session (dispatches, steps, tick passes) is the guest program's own step
/// (EXEC-DIST-9): the opener's session is the opener's, never one of the guest's.
struct GuestOf {
    host: Arc<Host>,
    live: Mutex<broadcast::Receiver<LiveBroadcastItem>>,
}

impl GuestOf {
    /// Work this guest's host begins for its opener: the guest program's own.
    fn posted(&self) -> Posted {
        Posted::default()
    }
}

/// A guest ends with its host's handles (EXEC-CONC-7): its files and sockets close and its children, detached ones
/// included, are killed, so a closed release leaves no browser or server process behind.
impl Drop for GuestOf {
    fn drop(&mut self) {
        self.host.handles.close_all();
    }
}

impl orbital_core::runtime::kernel::guest_hosting::GuestHost for GuestOf {
    fn kernel(&self) -> Arc<RuntimeKernel> {
        Arc::clone(&self.host.kernel)
    }

    fn environment_of(&self, name: &str) -> Option<String> {
        self.host.handles.env_value(name)
    }

    fn credential_of(&self, name: &str) -> Result<Option<String>, String> {
        use orbital_core::runtime::secret_source::SecretSource as _;
        self.host.secrets.secret(name).map_err(|error| error.to_string())
    }

    fn deferred_denials(&self) -> Vec<(String, u64)> {
        self.host.handles.completions.denials()
    }

    fn register(&self, schema: orbital_core::OrbitalSchema) -> Result<(), String> {
        self.host.register_schema(schema).map_err(|e| e.to_string())
    }

    fn mount_later(&self, ask: orbital_core::runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core::runtime::kernel::guest_hosting::MountDone) {
        let orbital_core::runtime::kernel::guest_hosting::GuestMount { route, crumb, seeds, payload, viewer, op } = ask;
        let host = &self.host;
        let mut mount = route_mount(route, crumb, seeds, None, payload, None);
        mount.viewer = viewer.cloned();
        let turn = host.kernel.program_turn();
        let _op = op.map(|op| turn.enter_op(op));
        host.kernel
            .post_route_mount(&turn, mount, None, None, host.guest_post())
            .when_ready(move |landed| done(landed.map_err(|e| e.to_string())));
    }

    fn step_later(&self, ask: orbital_core::runtime::kernel::guest_hosting::GuestStepLater<'_>) {
        let host = &self.host;
        let posted = match ask.leg {
            Some(leg) => match host.leg_posted(leg, ask.held) {
                Ok(posted) => posted,
                Err(error) => return (ask.done)(Err(error)),
            },
            None => self.posted(),
        };
        // Weak: the reply slot holds this callback, and a parked commit must not keep its host alive.
        let joins = ask.leg.map(|leg| (Arc::downgrade(host), leg.to_string()));
        let (start, done) = ask.into_start();
        host.post_sent_by(start, &posted, None, host.guest_post()).when_ready(move |landed| {
            done(landed.map_err(|e| dispatch_host_error(e).to_string()).and_then(|outcomes| {
                if let Some((host, leg)) = joins {
                    host.upgrade().ok_or_else(|| format!("no open leg {leg}"))?.join_leg(&leg, &outcomes)?;
                }
                Ok(outcomes)
            }))
        });
    }

    fn drive_by_lolo(&self) -> Result<(), String> {
        self.host.sink.park_completions();
        let _replaced = self.host.lolo_ticks.lock().replace(DispatchOutcomes::new());
        Ok(())
    }

    fn take_parked_runs(&self) -> Vec<Value> {
        let runs = self.host.sink.offered_runs();
        drop_ended_legs_of(&self.host);
        runs
    }

    fn begin_leg_later(&self, payload: &Value, options: &ValueMap, op: Option<orbital_core::runtime::kernel::OpId>, done: orbital_core::runtime::kernel::guest_hosting::GuestLegDone) {
        if let Some(run) = options.get("run").and_then(Value::as_str) {
            return done(begin_held_run(&self.host, run));
        }
        self.host.begin_leg_once_ended(payload, options, Posted { op, ..Default::default() }, true, Box::new(move |host, started| {
            done(started.map_err(leg_refused).and_then(|started| open_request_leg(&host, started)))
        }));
    }

    fn begin_plain(&self, targets: &[String], event: &str, payload: Value, entity_id: &str, op: Option<orbital_core::runtime::kernel::OpId>) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
        let host = &self.host;
        let mut traits = Vec::new();
        for name in targets {
            traits.extend(host.traits_beside(name).map_err(leg_refused)?);
        }
        let states = host.held_states(None, &traits, entity_id);
        let leg = format!("leg-{}", host.leg_count.fetch_add(1, Ordering::SeqCst));
        let run = Value::record([
            ("kind", Value::from("discover")),
            ("traits", Value::from(targets.to_vec())),
            ("event", Value::from(event)),
            ("payload", payload),
            ("entityId", Value::from(entity_id)),
        ]);
        host.legs.lock().insert(leg.clone(), OpenLeg::new(LegOf::Plain { targets: targets.to_vec(), event: event.to_string(), op }));
        Ok(Value::record([("leg", Value::from(leg)), ("run", run), ("states", strings_record(states))]))
    }

    fn finish_plain(&self, leg: &str) -> Result<(DispatchOutcomes, Vec<String>, String), String> {
        let removed = {
            let mut legs = self.host.legs.lock();
            match legs.remove(leg) {
                Some(open) if !matches!(open.begun, LegOf::Plain { .. }) => {
                    legs.insert(leg.to_string(), open);
                    return Err(format!("leg {leg} is not a plain dispatch"));
                }
                removed => removed,
            }
        };
        match removed {
            Some(OpenLeg { begun: LegOf::Plain { targets, event, .. }, outcomes, .. }) => Ok((outcomes, targets, event)),
            _ => Err(format!("no open leg {leg}")),
        }
    }

    fn in_leg(&self, leg: &str, run: Box<dyn FnOnce() -> Result<(), String> + '_>) -> Result<(), String> {
        let asked = {
            let legs = self.host.legs.lock();
            let open = legs.get(leg).ok_or_else(|| format!("no open leg {leg}"))?;
            open.begun.locale_entry()
        };
        let scope = self.host.enter_locale_entry(asked).map_err(|(message, _, _)| message)?;
        let ran = run();
        drop(scope);
        ran
    }

    fn in_leg_run(&self, leg: &str, run: &str, step: Box<dyn FnOnce() -> Result<(), String> + '_>) -> Result<(), String> {
        {
            let legs = self.host.legs.lock();
            let open = legs.get(leg).ok_or_else(|| format!("no open leg {leg}"))?;
            open.adopted.get(run).ok_or_else(|| format!("leg {leg} holds no completion {run}"))?;
        }
        step()
    }

    fn settle_leg_later(&self, leg: &str, done: orbital_core::runtime::kernel::guest_hosting::SettleDone) {
        let host = &self.host;
        let found = host.legs.lock().get(leg).map(|open| (Arc::clone(&open.lineage), open.begun.op()));
        let Some((lineage, op)) = found else { return done(Err(format!("no open leg {leg}"))) };
        let (weak_host, settled, leg) = (Arc::downgrade(host), Arc::downgrade(&lineage), leg.to_string());
        lineage.when(
            orbital_core::runtime::kernel::mount_barrier::Until::OpenAtMostHeld,
            // Posted: the last ticket may close under a lock the hand-over takes.
            Box::new(move || {
                let (Some(host), Some(lineage)) = (weak_host.upgrade(), settled.upgrade()) else { return };
                let kernel = Arc::clone(&host.kernel);
                kernel.post_host_run(None, false, Box::new(move |turn| {
                    let _op = op.map(|op| turn.enter_op(op));
                    done(host.settled_runs(&leg, &lineage))
                }));
            }),
        );
    }

    fn finish_leg(&self, leg: &str) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
        let failure = |(message, code, status): LegFailure| orbital_core::effects::executor::SubstrateFailure {
            errors: vec![Value::record([("code", Value::from(code)), ("message", Value::from(message.clone())), ("status", Value::from(i64::from(status)))])],
            message,
        };
        let open = self.host.legs.lock().remove(leg).ok_or_else(|| failure(leg_failure(format!("program/dispatch: no open leg {leg}"), Refusal::INVALID_REQUEST)))?;
        let _scope = self.host.enter_locale_entry(open.begun.locale_entry()).map_err(failure)?;
        match &open.begun {
            LegOf::Request(begun) => self.host.finish_leg(begun, open.outcomes).map_err(failure),
            LegOf::Completion(parked) => {
                self.host.sink.finish_parked(parked, Ok(open.outcomes));
                Ok(Value::record([("completed", Value::from(true))]))
            }
            LegOf::Tick { trait_name, tick, .. } => {
                let host = &self.host;
                let response = orbital_core::EventResponse::from_process_results(&open.outcomes, "", &orbital_core::tick_event_key(tick));
                host.broadcast_persisted(&response, None);
                host.kernel.tick_handed_back(trait_name, tick);
                if let Some(ran) = host.lolo_ticks.lock().as_mut() {
                    ran.extend(open.outcomes);
                }
                Ok(Value::record([("completed", Value::from(true))]))
            }
            LegOf::Plain { .. } => Err(failure(leg_failure(format!("program/dispatch: leg {leg} is a plain dispatch; finish it with plain: true"), Refusal::INVALID_REQUEST))),
        }
    }

    fn abandon_leg(&self, leg: &str, error: &str) -> Result<(), String> {
        let host = &self.host;
        let open = host.legs.lock().remove(leg).ok_or_else(|| format!("no open leg {leg}"))?;
        match &open.begun {
            LegOf::Completion(parked) => {
                let failed = DispatchError::Kernel(KernelError::Internal(format!("the .lolo kernel failed: {error}")));
                host.sink.finish_parked(parked, Err(failed));
            }
            LegOf::Tick { trait_name, tick, .. } => {
                tracing::error!(target: orbital_core::logging::ns::SERVER_DATA, trait_name = %trait_name, tick = %tick, %error, "tick failed");
                host.kernel.tick_handed_back(trait_name, tick);
            }
            LegOf::Request(_) | LegOf::Plain { .. } => {}
        }
        Ok(())
    }

    fn dispatch_later(&self, ask: orbital_core::runtime::kernel::guest_hosting::GuestDispatch<'_>) {
        let orbital_core::runtime::kernel::guest_hosting::GuestDispatch { trait_name, row, event, payload, viewer, cost, program, op, done } = ask;
        let host = &self.host;
        let target = row.map(|row| (trait_name, row));
        let start = orbital_core::runtime::kernel::viewer_dispatch::event_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, None, None, viewer.cloned());
        let start = orbital_core::runtime::kernel::guest_hosting::under_authority(start, program);
        let start = if cost { orbital_core::runtime::kernel::viewer_dispatch::measured_start(start) } else { start };
        host.post_sent_by(start, &Posted { op, ..self.posted() }, target, host.guest_post())
            .when_ready(move |landed| done(landed.map_err(|e| dispatch_host_error(e).to_string())));
    }

    fn request_later(&self, payload: &Value, options: &ValueMap, op: Option<orbital_core::runtime::kernel::OpId>, done: orbital_core::runtime::kernel::guest_hosting::GuestLegDone) {
        let logged = tracing::enabled!(target: orbital_core::logging::ns::SERVER_DATA, tracing::Level::DEBUG).then(|| options.clone());
        self.host.request_answer_later(payload, options, Posted { op, ..Default::default() }, Box::new(move |answered| done(leg_answered(logged.as_ref(), answered))));
    }

    fn inbound_later(&self, ask: &ValueMap, op: Option<orbital_core::runtime::kernel::OpId>, done: orbital_core::runtime::kernel::guest_hosting::GuestLegDone) {
        let failure = |message: String| orbital_core::effects::executor::SubstrateFailure { message, errors: Vec::new() };
        let asked = match InboundAsk::read(ask) {
            Ok(asked) => asked,
            Err(message) => return done(Err(failure(message))),
        };
        self.host.deliver_inbound_later(&Posted { op, ..self.posted() }, asked, Box::new(move |answer| done(Ok(inbound_answer_value(answer)))));
    }

    fn live_source(&self, options: &ValueMap) -> Option<orbital_core::runtime::native_host::SubstrateSource> {
        let client_id = options.get("clientId").and_then(Value::as_str).map(str::to_string);
        let since = options.get("since").and_then(Value::as_str).map(str::to_string);
        Some(host_live_stream(&self.host, client_id, since))
    }

    fn take_host_dispatches(&self) -> Vec<Option<LiveBroadcastItem>> {
        let mut live = self.live.lock();
        let mut dispatches = Vec::new();
        loop {
            match live.try_recv() {
                Ok(item) => dispatches.push(Some(item)),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    *live = live.resubscribe();
                    dispatches.push(None);
                }
                Err(_) => break,
            }
        }
        dispatches
    }

    fn report_completions(&self) {
        self.host.tap_completions();
    }

    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        let host = &self.host;
        let mut completions = host.drain_completions();
        let failed = completions.iter().enumerate().find_map(|(at, completion)| completion.outcomes.as_ref().err().map(|error| (at, format!("the completion {} failed: {error}", completion.event))));
        if let Some((at, failure)) = failed {
            completions.remove(at);
            // The rest stay for the next pass.
            if let Some(tap) = host.completion_tap.lock().as_mut() {
                drop(tap.splice(0..0, completions));
            }
            return Err(failure);
        }
        let mut outcomes = DispatchOutcomes::new();
        if let Some(ran) = host.lolo_ticks.lock().as_mut() {
            outcomes.extend(std::mem::take(ran));
        }
        outcomes.extend(completions.into_iter().filter_map(|completion| completion.outcomes.ok()).flatten());
        Ok(outcomes)
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            runtime_rows_in_kernel: true,
            substrate: None,
            clock: None,
            anchors: None,
            unconnected_session_expiry: None,
            role: KernelRole::CommandLine,
            compile_islands: None,
            halves: ProgramHalves::Whole,
            reads: None,
            kept_results: None,
        }
    }
}

impl From<HostConfig> for KernelConfig {
    fn from(config: HostConfig) -> Self {
        let mut kernel = KernelConfig::for_role(config.role, orbital_core::runtime::config::HostScheduler::Threads);
        kernel.environment = RuntimeEnvironment::Server;
        // A Server-env kernel never delegates (persist/fetch/call-service
        // execute locally) — only a client-role kernel is configured with
        // `runtime::server_leg::ServerLegCollector` (orbital-core B3/B4).
        kernel.delegate = None;
        kernel.clock = config.clock;
        kernel.runtime_rows_in_kernel = config.runtime_rows_in_kernel;
        kernel.halves = config.halves;
        kernel.kept_results = config.kept_results;
        kernel
    }
}

/// Forgets the tab a request thread served.
/// A leg's failure: its message, code and HTTP status.
pub type LegFailure = (String, &'static str, u16);

fn leg_failure(message: String, refusal: Refusal) -> LegFailure {
    (message, refusal.code, refusal.status)
}

fn unknown_orbital(named: &str) -> LegFailure {
    (format!("program/dispatch: no orbital declares {named}"), "ORBITAL_NOT_FOUND", 404)
}

fn strings_record(held: impl IntoIterator<Item = (String, String)>) -> Value {
    Value::object(ValueMap::from_iter(held.into_iter().map(|(key, state)| (key.into(), Value::from(state)))))
}

/// A guest leg's answer as its opener hears it, logged at debug with the request's `options` when they are given.
fn leg_answered(options: Option<&ValueMap>, answered: Result<Value, LegFailure>) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
    if let Some(options) = options {
        let option = |key: &str| options.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let outcome = match &answered {
            Ok(value) => {
                let json = orbital_core::json_value::value_to_json(value);
                format!("success={} transitioned={} error={} rejections={}", json["success"], json["transitioned"], json["error"], json["rejections"])
            }
            Err((message, code, status)) => format!("refused {code} {status}: {message}"),
        };
        tracing::debug!(target: orbital_core::logging::ns::SERVER_DATA, orbital = %option("orbital"), target_trait = %option("targetTrait"), event = %option("event"), client = %option("clientId"), %outcome, "guest leg request answered");
    }
    answered.map_err(leg_refused)
}

fn leg_refused((message, code, status): LegFailure) -> orbital_core::effects::executor::SubstrateFailure {
    orbital_core::effects::executor::SubstrateFailure {
        errors: vec![Value::record([("code", Value::from(code)), ("message", Value::from(message.clone())), ("status", Value::from(i64::from(status)))])],
        message,
    }
}

/// A host error as the leg answer that reports it.
fn host_leg_failure(error: HostError) -> LegFailure {
    let refusal = error.refusal();
    (error.to_string(), refusal.code, refusal.status)
}

/// A begun leg's dispatch: answered with no dispatch to run, or posted and landing on its reply.
enum LegPost {
    Ran(Vec<(String, ProcessEventResult)>),
    Posted(orbital_core::runtime::kernel::viewer_dispatch::ViewerReply),
}

/// How a leg's answer is shaped: the browser's view, stream items, framed bytes.
#[derive(Clone, Copy, Debug)]
pub struct LegFlags {
    caller: RequestCaller,
    stream: bool,
    framed: bool,
}

/// Whether an events request's options give it a place among its client's requests.
fn is_numbered(options: &ValueMap) -> bool {
    options.get("order").is_some_and(|order| *order != Value::Null)
}

/// An events request as `program/dispatch`'s payload and options name it.
struct LegAsk {
    orbital: String,
    request: orbital_core::EventRequest,
    caller: RequestCaller,
    flags: LegFlags,
}

impl LegAsk {
    fn read(payload: &Value, options: &ValueMap) -> Result<Self, LegFailure> {
        let RequestAsk { orbital, request, caller, stream, framed } =
            RequestAsk::read(payload, options).map_err(|message| leg_failure(message, Refusal::INVALID_REQUEST))?;
        Ok(Self { orbital, request, caller, flags: LegFlags { caller, stream, framed } })
    }
}

use orbital_core::runtime::kernel::request::{LegRecord, LegSource, Opened, RequestAsk, RequestCaller, RequestDoor, RequestFailure, RequestPlan, RequestRun, RowSetAsk, RowSetRefused};

/// A leg begun: the kernel's opened request (what its dispatch runs: [`Host::run_leg`] runs it natively, a `.lolo`
/// kernel may step the guest instead, and [`Host::finish_leg`] answers it) and how the answer is shaped.
pub struct LegBegun {
    open: RequestRun,
    flags: LegFlags,
}

impl std::ops::Deref for LegBegun {
    type Target = RequestRun;

    fn deref(&self) -> &RequestRun {
        &self.open
    }
}

/// An events request answered before any dispatch, or begun.
pub enum LegStart {
    Answered(Value),
    Begun(Box<LegBegun>),
}

/// The locale a begun leg runs in, held while it runs.
pub struct LegScope {
    _locale: Option<orbital_core::runtime::kernel::LocaleGuard>,
}

/// The session and locale a begun leg's answer enters, owned so the legs lock is released before the kernel is asked.
struct LocaleEntry {
    session: Option<String>,
    locale: Option<String>,
}

impl LegBegun {
    fn locale_entry(&self) -> LocaleEntry {
        LocaleEntry { session: self.runs_in().map(str::to_string), locale: self.locale().map(str::to_string) }
    }
}

impl LegOf {
    fn locale_entry(&self) -> Option<LocaleEntry> {
        match self {
            LegOf::Request(begun) => Some(begun.locale_entry()),
            LegOf::Completion(_) | LegOf::Plain { .. } | LegOf::Tick { .. } => None,
        }
    }

    fn op(&self) -> Option<orbital_core::runtime::kernel::OpId> {
        match self {
            LegOf::Request(begun) => begun.open.op(),
            LegOf::Plain { op, .. } | LegOf::Tick { op, .. } => *op,
            LegOf::Completion(_) => None,
        }
    }
}

/// Who a dispatch this host posts runs for, carried from where it began (P-058 step 11 W9): the tab it serves, where
/// its deferred work completes, and the route mount whose work it is (EXEC-SEED-7).
#[derive(Clone, Default)]
struct Posted {
    origin: Option<String>,
    mount: Option<Arc<orbital_core::runtime::kernel::mount_barrier::MountLineage>>,
    /// Who the work steps for, carried from where it began; `None` is the program's own work.
    of: Option<PostedFor>,
    /// The locale the request that began the work entered in: its dispatch runs in it on every turn, resumes included (EXEC-SEED-1).
    locale: Option<String>,
    /// The kernel's record of the outside request the work serves (`RequestRun::posted_to`), handed back to it unread.
    posted_to: Option<Arc<[String]>>,
    op: Option<orbital_core::runtime::kernel::OpId>,
}

/// Who posted work steps for (P-058 step 11 B3): a request's session, the run that asked, or the run whose deferred ask a
/// held completion answers. The host names it by value, never by its thread.
#[derive(Clone)]
enum PostedFor {
    Session(Arc<str>),
    Asked(orbital_core::runtime::resumable::Asker),
    Parked(Arc<orbital_core::runtime::os_host::completion::Requester>),
}

impl Posted {
    /// The work a run's ask begins: its tab is the one the asking dispatch serves, never one named after its session.
    fn asked(asker: &orbital_core::runtime::resumable::Asker) -> Self {
        Posted { origin: asker.client().map(str::to_string), mount: asker.lineage().cloned(), of: Some(PostedFor::Asked(asker.clone())), locale: asker.locale().map(str::to_string), posted_to: None, op: None }
    }

    /// The turn the work steps in.
    fn turn<'k>(&self, kernel: &'k RuntimeKernel) -> orbital_core::runtime::kernel::Turn<'k> {
        let turn = match &self.of {
            None => kernel.program_turn(),
            Some(PostedFor::Session(session)) => kernel.host_turn(Some(session)),
            Some(PostedFor::Asked(asker)) => kernel.asked_turn(asker),
            Some(PostedFor::Parked(requester)) => kernel.requester_turn(requester),
        };
        turn.posted_to(self.posted_to.clone())
    }

    /// Step `turn` as the work's operation until the guard drops.
    fn enter<'t>(&self, turn: &'t orbital_core::runtime::kernel::Turn<'_>) -> Option<orbital_core::runtime::kernel::TurnFrame<'t>> {
        self.op.map(|op| turn.enter_op(op))
    }

    /// The same work stepping for `session` when it names one: a request's own session over where it began.
    fn in_session(&self, session: Option<&str>) -> Self {
        match session {
            Some(session) => Posted { of: Some(PostedFor::Session(Arc::from(session))), ..self.clone() },
            None => self.clone(),
        }
    }
}

/// A dispatch's failure as this host reports it.
fn dispatch_host_error(error: DispatchError) -> HostError {
    match error {
        DispatchError::Kernel(e) => host_error(e),
        other => HostError::Refused { message: other.to_string(), refusal: other.refusal(), kind: other.failure_kind() },
    }
}

fn route_mount(route: Option<&str>, crumb: Option<&str>, seeds: &[orbital_core::effects::MountSeed], entity_id: Option<&str>, payload: Value, locale: Option<&str>) -> orbital_core::runtime::kernel::viewer_dispatch::RouteMount {
    orbital_core::runtime::kernel::viewer_dispatch::RouteMount {
        locale: locale.map(str::to_string),
        route: route.map(str::to_string),
        crumb: crumb.map(str::to_string),
        seeds: seeds.to_vec(),
        owed: Default::default(),
        entity_id: entity_id.map(str::to_string),
        payload,
        viewer: None,
    }
}

/// The `{ inbound, body, headers, clientId? }` ask of a `program/dispatch`, read from its record.
struct InboundAsk {
    name: String,
    headers: Vec<(String, String)>,
    body: String,
    session: Option<String>,
}

impl InboundAsk {
    fn read(ask: &ValueMap) -> Result<Self, String> {
        let shape = "program/dispatch: the host is asked for { inbound, body, headers }";
        let (Some(Value::String(name)), Some(Value::String(body)), Some(Value::Object(headers))) =
            (ask.get("inbound"), ask.get("body"), ask.get("headers"))
        else {
            return Err(shape.to_string());
        };
        let headers = headers
            .iter()
            .map(|(k, v)| v.as_str().map(|v| (k.to_string(), v.to_string())).ok_or_else(|| format!("program/dispatch: the inbound header {k} is not a string")))
            .collect::<Result<_, _>>()?;
        let session = match ask.get("clientId") {
            None => None,
            Some(Value::String(client)) if !client.is_empty() => Some(client.to_string()),
            Some(_) => return Err(shape.to_string()),
        };
        Ok(Self { name: name.to_string(), headers, body: body.to_string(), session })
    }
}

/// The most dispatches the trace keeps; the oldest drop first.
const TRACE_CAPACITY: usize = 200;

/// One dispatch as the kernel ran it: each trait's transition with its guards and effects, and every ask the host answered.
/// Asks and answers are the kernel's own `Debug` forms, which show no credential, random byte or `os/` payload.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceEntry {
    pub seq: u64,
    pub dispatch_id: u64,
    pub at_ms: i64,
    pub seed: String,
    pub seed_entity_id: String,
    pub seed_traits: Vec<String>,
    pub instance: String,
    pub program_version: u64,
    pub outcomes: Vec<TraceTransition>,
    pub asks: Vec<TraceAsk>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceAsk {
    pub request: String,
    pub answer: String,
}

/// What a reader that fell behind the live broadcast receives in place of the items it missed: it reseeds, then reads on from the newest.
/// The live broadcast: items go out in the order the kernel's `live_release` hands them.
#[derive(Clone)]
struct LiveSink {
    tx: broadcast::Sender<LiveBroadcastItem>,
}

impl LiveSink {
    fn new() -> Self {
        Self { tx: broadcast::channel(LIVE_BROADCAST_CAPACITY).0 }
    }

    fn subscribe(&self) -> broadcast::Receiver<LiveBroadcastItem> {
        self.tx.subscribe()
    }

    fn send_all(&self, items: Vec<LiveBroadcastItem>) {
        for item in items {
            let _ = self.tx.send(item);
        }
        orbital_core::runtime::os_host::stream_pump::wake_streams();
    }
}

/// Tells a waiting reader that live items were made.
pub(crate) struct LiveMade(broadcast::Receiver<LiveBroadcastItem>);

impl LiveMade {
    /// Wait for the next item; `false` once the host is gone.
    pub(crate) fn wait(&mut self) -> bool {
        !matches!(self.0.blocking_recv(), Err(broadcast::error::RecvError::Closed))
    }
}

/// Hand `item` to the kernel, which publishes to the client live windows and answers the items now released in frame-version
/// order; send exactly those on the live broadcast, and wake the streams waiting on it (their sources answer `Waiting`).
fn live_send(kernel: &RuntimeKernel, sink: &LiveSink, item: LiveBroadcastItem) {
    sink.send_all(kernel.live_release(item));
}

fn host_of(
    kernel: &RuntimeKernel,
    source: &Arc<dyn EntitySource>,
    secrets: &Arc<Credentials>,
    handles: &Arc<OsHandles>,
    substrate: &Arc<SelfSubstrate>,
) -> NativeHost {
    kernel.set_os_anchors(handles.anchors.clone());
    NativeHost::new(
        source.clone(),
        secrets.clone(),
        kernel.os_grant_table(),
        handles.clone(),
    )
    .with_substrate(Some(Arc::clone(substrate) as Arc<dyn orbital_core::effects::executor::SubstrateHandler>))
    .with_substrate_later(Some({
        let substrate = Arc::clone(substrate);
        Arc::new(move |op: &str, args: &[Value], asker: &orbital_core::runtime::resumable::Asker| substrate.later(op, args, asker)) as Arc<orbital_core::runtime::native_host::SubstrateLater>
    }))
    .with_substrate_answers(Some({
        let substrate = Arc::clone(substrate);
        Arc::new(move |op: &str, args: &[Value], asker: &orbital_core::runtime::resumable::Asker| substrate.numbered_request(op, args, asker)) as Arc<orbital_core::runtime::native_host::SubstrateAnswers>
    }))
    .with_substrate_streams(Some({
        let substrate = Arc::clone(substrate);
        Arc::new(move |op: &str, args: &[Value], asker: &orbital_core::runtime::resumable::Asker| substrate.live_source(op, args, asker)) as Arc<orbital_core::runtime::native_host::SubstrateStreams>
    }))
}

/// Adapter that exposes a `PersistenceAdapter` as an `EntitySource` for the kernel.
struct PersistenceEntitySource {
    adapter: Arc<dyn PersistenceAdapter>,
}

impl PersistenceEntitySource {
    fn new(adapter: Arc<dyn PersistenceAdapter>) -> Self {
        Self { adapter }
    }
}

impl EntitySource for PersistenceEntitySource {
    fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
        self.adapter.read(entity_type, id).map(Arc::new)
    }

    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
        self.adapter
            .find(entity_type, id)
            .map(|row| row.map(Arc::new))
    }

    fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
        let update = RowWriteOp::Update {
            entity_type: entity_type.to_string(),
            id: id.to_string(),
            data: data.clone(),
            guard: None,
        };
        match self.adapter.write_where(&update) {
            Some(Ok(RowWriteOutcome::Updated { row, .. })) => Ok(row),
            Some(Ok(RowWriteOutcome::NotFound)) => Err(format!("Entity not found: {entity_type}:{id}")),
            Some(Ok(RowWriteOutcome::Failed { message })) => Err(message),
            Some(Ok(other)) => Err(format!("update of {entity_type}:{id} answered {other:?}")),
            Some(Err(e)) => Err(e),
            None => Err(format!("the store has no conditional write: {entity_type}:{id} was not updated")),
        }
    }

    fn query_page(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowPage> {
        self.adapter.query_page(entity_type, query)
    }

    fn query_ids(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowIdPage> {
        self.adapter.query_ids(entity_type, query)
    }

    fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
        self.adapter.write_where(op)
    }

    fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        self.adapter.write_batch(batch)
    }

    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
        self.adapter.create(entity_type, data)
    }

    fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
        self.adapter
            .list(entity_type)
            .map(|rows| rows.into_iter().map(Arc::new).collect())
    }

    fn list_limited(&self, entity_type: &str, limit: usize) -> Result<Vec<Arc<Value>>, String> {
        self.adapter
            .sample(entity_type, limit)
            .map(|rows| rows.into_iter().map(Arc::new).collect())
    }

    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
        self.adapter.delete(entity_type, id)
    }

    fn bind_collection(&self, entity_type: &str, collection: &str) {
        self.adapter.bind_collection(entity_type, collection);
    }

    fn clear(&self) -> Result<(), String> {
        for entity_type in self.adapter.entity_types() {
            self.adapter.delete_all(&entity_type).map_err(|error| format!("clear {entity_type}: {error}"))?;
        }
        Ok(())
    }

    fn held(&self, held: &mut orbital_core::held::HeldBytes) {
        self.adapter.held(held);
    }

    fn count(&self) -> Result<usize, String> {
        self.adapter.entity_types().iter().map(|t| self.adapter.count(t)).sum()
    }
}


/// One event addressed to a trait's row, with a client-begun dispatch's `delivery` / `log` when it continues one.
pub struct DispatchAsk<'a> {
    pub trait_name: &'a str,
    pub entity_id: &'a str,
    pub event_name: &'a str,
    pub payload: Value,
    pub delivery: Option<&'a DeliveryRecord>,
    pub log: Option<&'a DispatchLog>,
}

/// The native program host.
///
/// Manages schema registration, state machine execution, and effect handling by
/// delegating to `orbital_core::RuntimeKernel`.
pub struct Host {
    config: HostConfig,
    kernel: Arc<RuntimeKernel>,
    /// The one native host every dispatch's asks go to; rebuilt when a program registers, since its egress and grants change.
    host: Arc<RwLock<Arc<NativeHost>>>,
    secrets: Arc<Credentials>,
    /// `false` for a guest opened with mocked integrations: no program it registers is handed a credential.
    takes_env_credentials: bool,
    handles: Arc<OsHandles>,
    /// Orders a deferred completion after the dispatch that deferred its key, and after no other.
    sink: Arc<KernelCompletionSink>,
    trace: Arc<TraceJournal>,
    _trace_lifetime: Arc<trace::TraceLifetime>,
    persistence: Arc<dyn PersistenceAdapter>,
    /// The same `EntitySource` the kernel reads through.
    entity_source: Arc<dyn EntitySource>,
    /// The `/api/events` live-broadcast channel (`routes::live_events`). One sender
    /// shared by every subscriber connection; dropped receivers are pruned by `tokio`
    /// on the next send.
    live_tx: LiveSink,
    substrate: Arc<SelfSubstrate>,
    /// Why the encrypted credential store a master key asks for could not be opened: no program registers.
    credential_store_failure: Option<String>,
    /// The completions delivered since [`Self::tap_completions`], for a host that reports them (`program/step` live).
    completion_tap: Arc<Mutex<Option<Vec<orbital_core::step_replay::StepCompletion>>>>,
    /// Server legs a `.lolo` kernel is running (`program/dispatch { lolo: "begin" }`), with the outcomes its steps made.
    legs: Mutex<std::collections::HashMap<String, OpenLeg>>,
    leg_count: std::sync::atomic::AtomicU64,
    /// What finished `.lolo` tick legs moved, reported by the next tick pass; `Some` while a `.lolo` kernel runs this
    /// host's ticks (`drive_by_lolo`).
    lolo_ticks: Mutex<Option<DispatchOutcomes>>,
}

/// A server leg open for a `.lolo` kernel's steps.
struct OpenLeg {
    begun: LegOf,
    outcomes: Vec<(String, ProcessEventResult)>,
    /// The lineage its steps run in (EXEC-SEED-7): a held completion's own, else the leg's.
    lineage: Arc<orbital_core::runtime::kernel::mount_barrier::MountLineage>,
    /// Who each held completion settle handed the leg was asked by, by run handle, until the leg ends.
    adopted: std::collections::HashMap<String, Arc<orbital_core::runtime::os_host::completion::Requester>>,
    /// The session whose request or completion the leg serves; the leg is closed when it ends.
    owner: Option<String>,
}

impl OpenLeg {
    fn new(begun: LegOf) -> Self {
        let lineage = match &begun {
            LegOf::Completion(parked) => parked.requester.lineage.clone(),
            _ => None,
        };
        let owner = match &begun {
            LegOf::Request(begun) => begun.session().map(str::to_string),
            LegOf::Completion(parked) => parked.requester.session().map(str::to_string),
            LegOf::Plain { .. } | LegOf::Tick { .. } => None,
        };
        Self { begun, outcomes: Vec::new(), lineage: lineage.unwrap_or_default(), adopted: std::collections::HashMap::new(), owner }
    }
}

impl Host {
    /// The traits of the orbital that declares `trait_name`: the states a plain leg is handed.
    fn traits_beside(&self, trait_name: &str) -> Result<Vec<String>, LegFailure> {
        let orbital = self.kernel.orbital_of_trait(trait_name).ok_or_else(|| unknown_orbital(trait_name))?;
        self.kernel.get_orbital(&orbital).map(|detail| detail.traits).ok_or_else(|| unknown_orbital(&orbital))
    }

    /// The outcomes of a step committed in the open leg `leg`, for its finish to answer.
    fn join_leg(&self, leg: &str, outcomes: &DispatchOutcomes) -> Result<(), String> {
        let mut legs = self.legs.lock();
        let open = legs.get_mut(leg).ok_or_else(|| format!("no open leg {leg}"))?;
        open.outcomes.extend(outcomes.iter().cloned());
        Ok(())
    }

    /// Hand the completions `lineage` holds to the open leg `leg`, as `{ runs }`.
    fn settled_runs(&self, leg: &str, lineage: &Arc<orbital_core::runtime::kernel::mount_barrier::MountLineage>) -> Result<Value, String> {
        let taken = self.sink.take_parked_in(lineage);
        let mut tickets = Vec::with_capacity(taken.len());
        let mut legs = self.legs.lock();
        let open = legs.get_mut(leg).ok_or_else(|| format!("no open leg {leg}"))?;
        let mut runs = Vec::with_capacity(taken.len());
        for (run, mut parked) in taken {
            runs.push(Value::record([
                ("run", Value::from(run.clone())),
                ("trait", Value::from(parked.site.trait_name.clone())),
                ("event", Value::from(parked.event.clone())),
                ("payload", parked.payload.clone()),
                ("entityId", Value::from(parked.site.entity_id.clone())),
            ]));
            tickets.push(parked.ticket.take());
            open.adopted.insert(run, Arc::clone(&parked.requester));
        }
        drop(legs);
        drop(tickets);
        Ok(Value::record([("runs", Value::from(runs))]))
    }
}

/// Close the legs whose owning session has ended: its client is gone, so no driver will finish them. A completion such
/// a leg holds is released unreported, as the sink releases an ended session's held runs (EXEC-DIST-9).
fn drop_ended_legs_of(host: &Host) {
    let owned: Vec<(String, String)> = host.legs.lock().iter().filter_map(|(id, leg)| leg.owner.clone().map(|session| (id.clone(), session))).collect();
    let gone: Vec<String> = owned.into_iter().filter(|(_, session)| host.kernel.session_ended(session)).map(|(id, _)| id).collect();
    let ended: Vec<OpenLeg> = {
        let mut legs = host.legs.lock();
        gone.iter().filter_map(|id| legs.remove(id)).collect()
    };
    // Outside the lock: a dropped completion closes its lineage ticket, which runs that lineage's waiters (EXEC-CONC-15).
    drop(ended);
}

/// The `.lolo` leg of a run this host holds under the handle `run`: a tick handed out, or a held completion.
fn begin_held_run(host: &Arc<Host>, run: &str) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
    let failure = leg_refused;
    let taken = host.sink.take_held(run).ok_or_else(|| failure(leg_failure(format!("program/dispatch: no held completion {run}"), Refusal::INVALID_REQUEST)))?;
    let (record, begun) = match taken {
        TakenRun::Completion(parked) => match host.kernel.leg_record(LegSource::Completion(&parked)) {
            Ok(record) => (record, LegOf::Completion(parked)),
            Err(refused) => {
                host.sink.finish_parked(&parked, Err(DispatchError::Kernel(KernelError::Internal(refused.message.clone()))));
                return Err(failure(refused.into_parts()));
            }
        },
        TakenRun::Tick { trait_name, tick, op } => {
            let listed = host.tick_rows_listed(&trait_name);
            let record = host.kernel.leg_record(LegSource::Tick { trait_name: &trait_name, tick: &tick, listed }).map_err(|e| failure(e.into_parts()))?;
            (record, LegOf::Tick { trait_name, tick, op })
        }
    };
    Ok(open_leg(host, record, begun))
}

fn open_leg(host: &Host, record: LegRecord, begun: LegOf) -> Value {
    let leg = format!("leg-{}", host.leg_count.fetch_add(1, Ordering::SeqCst));
    host.legs.lock().insert(leg.clone(), OpenLeg::new(begun));
    Value::record([("leg", Value::from(leg)), ("run", record.run), ("states", record.states)])
}

/// The `.lolo` leg of an opened events request, or its answer when nothing is left to run.
fn open_request_leg(host: &Arc<Host>, started: LegStart) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
    let failure = leg_refused;
    let begun = match started {
        LegStart::Answered(answered) => return Ok(Value::record([("answered", answered)])),
        LegStart::Begun(begun) => begun,
    };
    let record = {
        let _scope = host.enter_leg(&begun).map_err(failure)?;
        host.kernel.leg_record(LegSource::Request(&begun)).map_err(|e| failure(e.into_parts()))?
    };
    Ok(open_leg(host, record, LegOf::Request(begun)))
}

/// What a `.lolo` leg answers: a viewer's events request, or a completion the guest's sink held for the kernel.
enum LegOf {
    Request(Box<LegBegun>),
    Completion(Box<orbital_core::runtime::os_host::completion::ParkedCompletion>),
    /// A plain guest dispatch of `event` to each of `targets`, in the guest's program session.
    Plain { targets: Vec<String>, event: String, op: Option<orbital_core::runtime::kernel::OpId> },
    /// One firing of a held tick, in the guest's program session.
    Tick { trait_name: String, tick: String, op: Option<orbital_core::runtime::kernel::OpId> },
}

/// Hands the store what this program instance's environment holds for the credential names `schema` declares.
fn hand_in_credentials(secrets: &Credentials, handles: &OsHandles, schema: &orbital_core::OrbitalSchema) {
    secrets.hand_in(
        declared_credential_names(schema)
            .into_iter()
            .filter_map(|name| handles.env_value(&name).map(|value| (name, value))),
    );
}

fn declare_persistence_capabilities(
    kernel: &RuntimeKernel,
    persistence: &dyn PersistenceAdapter,
    schema: &orbital_core::OrbitalSchema,
) {
    let query = persistence.query_capabilities();
    let write = persistence.write_capabilities();
    if query.is_none() && write.is_none() {
        return;
    }
    for orbital in &schema.orbitals {
        for entity in orbital.entity_refs() {
            let orbital_core::EntityRef::Inline(def) = entity else {
                continue;
            };
            if let Some(c) = &query {
                kernel.set_query_capabilities(&def.name, c.clone());
            }
            if let Some(c) = &write {
                kernel.set_write_capabilities(&def.name, c.clone());
            }
        }
    }
}

/// Handed the host and the leg's start once [`Host::begin_leg_once_ended`] has it.
type LegThen = Box<dyn FnOnce(Arc<Host>, Result<LegStart, LegFailure>) + Send>;

/// Handed a leg's answer once it is judged.
type LegDone = Box<dyn FnOnce(Result<Value, LegFailure>) + Send>;

/// A refused `program/resolve-rows`: the message, and the refusal code and status when one applies.
type ResolveRowsRefusal = (String, Option<(&'static str, u16)>);

/// The host's error for a kernel refusal.
fn host_error(e: KernelError) -> HostError {
    HostError::Refused { message: e.to_string(), refusal: e.refusal(), kind: e.failure() }
}

impl Host {
    /// Create a new runtime with the given persistence adapter
    pub fn new<T>(adapter: Arc<T>) -> Self
    where
        T: PersistenceAdapter + 'static,
    {
        Self::with_config(adapter, HostConfig::default())
    }

    /// Create a new runtime with custom configuration
    pub fn with_config<T>(adapter: Arc<T>, config: HostConfig) -> Self
    where
        T: PersistenceAdapter + 'static,
    {
        Self::with_persistence(adapter, config)
    }

    /// Create a runtime over a store chosen at run time.
    pub fn with_persistence(
        persistence: Arc<dyn PersistenceAdapter>,
        config: HostConfig,
    ) -> Self {
        Self::build(persistence, config, OperatorStore::Layered)
    }

    fn build(persistence: Arc<dyn PersistenceAdapter>, mut config: HostConfig, operator_store: OperatorStore) -> Self {
        let layered = match operator_store {
            OperatorStore::Layered => true,
            OperatorStore::Withheld(anchors) => {
                config.anchors = Some(anchors);
                false
            }
        };
        if let Some(cache) = &config.compile_islands {
            static COMPILER: std::sync::Once = std::sync::Once::new();
            COMPILER.call_once(|| {
                let compiler = Arc::new(orbital_core_tier::IslandCompiler::new(Some(cache.clone())));
                orbital_core::evaluator::islands::install_compiler(Arc::new(orbital_core::runtime::kernel::trait_compiler::PooledTraitCompiler::new(compiler)));
            });
        }
        let entity_source: Arc<dyn EntitySource> =
            Arc::new(PersistenceEntitySource::new(persistence.clone()));
        let substrate = Arc::new(SelfSubstrate {
            runtime: std::sync::OnceLock::new(),
            host: config.substrate.clone().map(|port| port.0),
        });
        let mut kernel_config: KernelConfig = config.clone().into();
        kernel_config.substrate_handler =
            Some(Arc::clone(&substrate) as Arc<dyn orbital_core::effects::executor::SubstrateHandler>);

        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            entity_source.clone(),
            kernel_config,
        );
        kernel.set_stateful(true);
        kernel.set_guest_hosting(Arc::new(HostGuests {
            substrate: config.substrate.clone(),
            unconnected_session_expiry: config.unconnected_session_expiry,
            role: config.role,
            anchors: config.anchors.clone().unwrap_or_else(orbital_core::runtime::os_host::OsAnchors::of_process),
        }));
        kernel.set_unconnected_session_expiry(config.unconnected_session_expiry);
        kernel.set_memory_settler(Arc::new(|| {
            orbital_core::runtime::memory_release::release_freed_memory();
        }));
        kernel.set_memory_settle_threshold(MEMORY_SETTLE_PAYLOAD_BYTES);
        let live_tx = LiveSink::new();
        let rows = persistence.durable().then(|| {
            Arc::new(orbital_core::runtime::credential_store::StoreCredentialRows(persistence.clone()))
                as Arc<dyn orbital_core::runtime::credential_store::CredentialRows>
        });
        let environment = match &config.anchors {
            Some(anchors) => Credentials::from_env(anchors.env.pairs().map(|(name, value)| (name.to_string(), value.to_string())).collect()),
            None => Credentials::from_process_env(),
        };
        let opened = if layered { credentials_with_rows(environment, rows) } else { Ok(environment) };
        let (secrets, credential_store_failure) = match opened {
            Ok(secrets) => (secrets, None),
            Err(error) => (Credentials::default(), Some(error)),
        };
        let egress_of = Arc::clone(&kernel);
        let clock_of = Arc::clone(&kernel);
        let secrets = Arc::new(secrets.with_grant_transport(Arc::new(
            orbital_core::runtime::credential_transport::TlsFormTransport::new(
                Arc::new(move || egress_of.egress()),
                Arc::new(move || clock_of.clock_now() as i64),
            ),
        )));
        let mut os_handles = OsHandles::default();
        if let Some(anchors) = config.anchors.clone() {
            os_handles.anchors = anchors;
        }
        if let Some(reads) = config.reads.clone() {
            let _ = os_handles.reads.set(reads);
        }
        #[cfg(feature = "gpu")]
        os_handles.install_gpu(Arc::new(orbital_canvas::GpuHost::new()));
        let handles = Arc::new(os_handles);
        let host = Arc::new(RwLock::new(Arc::new(host_of(
            &kernel,
            &entity_source,
            &secrets,
            &handles,
            &substrate,
        ))));
        let trace_lifetime = Arc::new(trace::TraceLifetime);
        let trace = Arc::new(TraceJournal::new(Arc::downgrade(&trace_lifetime)));
        trace.connect_hops(Arc::clone(kernel.hop_feed()));
        let enabled_trace = Arc::downgrade(&trace);
        let observed_trace = Arc::downgrade(&trace);
        let cost_trace = Arc::downgrade(&trace);
        let steps_trace = Arc::downgrade(&trace);
        let switched_trace = Arc::downgrade(&trace);
        kernel.set_dispatch_observer(Some(Arc::new(orbital_core::runtime::dispatch_trace::DispatchObserver {
            connect: Box::new(move |switch| {
                if let Some(trace) = switched_trace.upgrade() {
                    trace.connect(switch);
                }
            }),
            enabled: Box::new(move || enabled_trace.upgrade().is_some_and(|trace| trace.needs_completion())),
            cost: Box::new(move || cost_trace.upgrade().is_some_and(|trace| trace.wants_cost())),
            steps: Box::new(move || steps_trace.upgrade().is_some_and(|trace| trace.wants_steps())),
            completed: Box::new(move |observed| {
                if let Some(trace) = observed_trace.upgrade() {
                    trace.record(observed);
                }
            }),
        })));
        kernel.set_cost_meter(orbital_core::alloc_meter::native_meter());
        let answer: Arc<dyn CompletionAnswerer> = Arc::new(HostAnswerer { host: Arc::downgrade(&host), trace: trace.clone() });
        let completion_tap: Arc<Mutex<Option<Vec<orbital_core::step_replay::StepCompletion>>>> = Arc::default();
        let done: Arc<CompletionDone> = {
            let tx = live_tx.clone();
            let stamping = Arc::downgrade(&kernel);
            let tap = completion_tap.clone();
            Arc::new(
                move |site: &CallSite,
                      event: &str,
                      payload: &Value,
                      client_id: Option<&str>,
                      result: Result<DispatchOutcomes, DispatchError>| {
                    let tapped = tap.lock().as_mut().map(|taken| {
                        taken.push(orbital_core::step_replay::StepCompletion {
                            event: event.to_string(),
                            payload: payload.clone(),
                            failed: site.emit.failure.as_deref() == Some(event),
                            outcomes: result.as_ref().map(Clone::clone).map_err(|e| e.to_string()),
                        });
                    });
                    if tapped.is_some() {
                        orbital_core::runtime::os_host::stream_pump::wake_streams();
                    }
                    match result
                {
                    Ok(outcomes) => {
                        if let Some(kernel) = stamping.upgrade() {
                            let ran = orbital_core::HostRan { orbital: site.orbital.clone(), trait_name: &site.trait_name, event, payload, entity_id: Some(&site.entity_id) };
                            for item in kernel.completion_publish(&ran, &outcomes, client_id) {
                                live_send(&kernel, &tx, item);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: orbital_core::logging::ns::SERVER_DATA,
                            trait_name = %site.trait_name,
                            event,
                            %error,
                            "deferred completion dispatch failed",
                        );
                        if let Some(kernel) = stamping.upgrade() {
                            kernel.note_inbound_failure(&format!("{} {event}: {error}", site.trait_name));
                        }
                    }
                }
                },
            )
        };
        let published = live_tx.clone();
        let releasing = Arc::downgrade(&kernel);
        let publish = move |items: Vec<LiveBroadcastItem>| {
            let Some(kernel) = releasing.upgrade() else { return };
            for item in items {
                live_send(&kernel, &published, item);
            }
        };
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done).publishing_live(publish));
        handles.completions.set_sink(sink.clone());
        kernel.set_session_pending(Arc::new(orbital_core::runtime::os_host::completion::OsSessionPending::new(
            handles.completions.clone(),
            sink.clone(),
        )));

        Self {
            config,
            kernel,
            host,
            secrets,
            takes_env_credentials: true,
            handles,
            sink,
            trace,
            _trace_lifetime: trace_lifetime,
            persistence,
            entity_source,
            live_tx,
            substrate,
            credential_store_failure,
            completion_tap,
            legs: Mutex::default(),
            leg_count: std::sync::atomic::AtomicU64::new(0),
            lolo_ticks: Mutex::default(),
        }
    }

    /// This runtime behind the `Arc` every host serves it from. A `program/dispatch` reaches the server's input channel
    /// only through a shared runtime.
    pub fn shared(self) -> Arc<Self> {
        let shared = Arc::new(self);
        let _ = shared.substrate.runtime.set(Arc::downgrade(&shared));
        shared
    }

    /// The raw live items, no viewer's rows judged: the guest host's feed, which the kernel judges.
    fn subscribe_live(&self) -> broadcast::Receiver<LiveBroadcastItem> {
        self.live_tx.subscribe()
    }

    /// What wakes a reader of [`Self::live_stream`]: every item made from now on.
    pub(crate) fn live_made(&self) -> LiveMade {
        LiveMade(self.subscribe_live())
    }

    /// The live stream of `client`, as `/api/events` carries it.
    pub(crate) fn live_stream(self: &Arc<Self>, client: String, since: Option<String>) -> orbital_core::runtime::native_host::SubstrateSource {
        client_live_stream(self, client, since)
    }

    /// Fan an emitted event out to every OTHER connected `/api/events` client. A
    /// no-op when nobody is subscribed (`send` errors only on zero receivers, which
    /// this ignores).
    pub fn broadcast_live(&self, item: LiveBroadcastItem) {
        live_send(&self.kernel, &self.live_tx, item);
    }

    /// `reference` resolved against the store as it is now, for the identity bound to `session` (the anonymous viewer
    /// when none is; `None`: the program): the one resolver every renderer reaches, `@read` applied inside it.
    pub fn resolve_rows(&self, session: Option<&str>, reference: &RowSetRef) -> Result<RowPage, String> {
        let turn = self.kernel.host_turn(session);
        turn.resolve_rows(reference)
    }

    /// Evaluate the request's dispatches in `session` as the viewer's `locale` until the guard drops.
    pub fn enter_locale(
        &self,
        session: Option<&str>,
        locale: Option<&str>,
    ) -> Result<orbital_core::runtime::kernel::LocaleGuard, HostError> {
        self.kernel
            .host_turn(session)
            .enter_locale(locale)
            .map_err(host_error)
    }

    /// Register a schema with the runtime
    /// The program registered under `name`, shared with the kernel rather than copied.
    pub fn registered_schema(&self, name: &str) -> Option<Arc<orbital_core::OrbitalSchema>> {
        self.kernel.registered_schema(name)
    }

    /// This host answers every credential ask as not held: a guest opened with mocked integrations.
    fn holding_no_credentials(mut self) -> Self {
        self.secrets = Arc::new(Credentials::default());
        self.takes_env_credentials = false;
        self.rebuild_native_host();
        self
    }

    pub fn register_schema(&self, schema: orbital_core::OrbitalSchema) -> Result<(), HostError> {
        if let Some(error) = &self.credential_store_failure {
            return Err(host_error(KernelError::Internal(format!("the credential store could not be opened: {error}"))));
        }
        self.declare_capabilities(&schema);
        self.handles.kv.name_program(&schema);
        self.kernel.set_os_anchors(self.handles.anchors.clone());
        let name = schema.name.clone();
        self.kernel
            .register_schema(schema)
            .map_err(host_error)?;
        if let (true, Some(registered)) = (self.takes_env_credentials, self.kernel.registered_schema(&name)) {
            hand_in_credentials(&self.secrets, &self.handles, &registered);
        }
        self.trace.version.fetch_add(1, Ordering::SeqCst);
        self.rebuild_native_host();
        Ok(())
    }

    /// The replaced native host is dropped after the lock.
    fn rebuild_native_host(&self) {
        let next = Arc::new(host_of(&self.kernel, &self.entity_source, &self.secrets, &self.handles, &self.substrate));
        let _replaced = std::mem::replace(&mut *self.host.write(), next);
    }

    /// Fan the `persist` success emits of `response` out to every other `/api/events` client (see [`Self::broadcast_live`]).
    pub fn broadcast_persisted(
        &self,
        response: &orbital_core::EventResponse,
        client_id: Option<&str>,
    ) {
        for item in self.kernel.live_items_of(response, client_id) {
            live_send(&self.kernel, &self.live_tx, item);
        }
    }

    /// Why the credential store `ALMADAR_CREDENTIAL_MASTER_KEY` asks for could not be opened, when it could not.
    pub fn credential_store_failure(&self) -> Option<&str> {
        self.credential_store_failure.as_deref()
    }

    /// The kernel's monotonic clock ([`RuntimeKernel::monotonic_ms`]).
    pub fn monotonic_ms(&self) -> u64 {
        self.kernel.monotonic_ms()
    }

    /// A `program/inputs` asked of this host. The kernel's own `{ trace: n }` ask answers the last `n` traced dispatch
    /// steps, oldest first. Any other ask (a kernel that does not answer the agent ports itself) answers the reflection
    /// the kernel answers: the declared inputs, the readable entities and the `select`ed inputs, plus `trace` when
    /// asked. `state` and `stats` are read by the kernel only.
    fn inputs_answer(&self, args: &[Value]) -> Result<Value, String> {
        use orbital_core::runtime::agent_ports::{inputs_reads, plan_inputs};
        let reads = inputs_reads(args)?;
        let trace = || -> Result<Value, String> {
            let trace = self.trace();
            let skip = trace.len().saturating_sub(reads.trace.unwrap_or(0));
            serde_json::to_value(&trace[skip..]).and_then(serde_json::from_value).map_err(|e| e.to_string())
        };
        if matches!(args, [Value::Object(ask)] if ask.len() == 1 && ask.contains_key("trace")) {
            return trace();
        }
        if reads.state.is_some() || reads.stats {
            return Err("program/inputs: state and stats are read by the kernel, not asked of the host".to_string());
        }
        let reflection = plan_inputs(args, &self.external_inputs(), &self.kernel.readable_entities(), None, "")
            .map_err(|failure| failure.error)?;
        match (reflection, reads.trace) {
            (Value::Object(mut answer), Some(_)) => {
                answer.insert("trace".to_string().into(), trace()?);
                Ok(Value::Object(answer))
            }
            (reflection, _) => Ok(reflection),
        }
    }

    /// A `program/dispatch` event request (owner, 2026-10-21): each option goes onto the seam the events and inputs
    /// routes used. `clientId` names the session (so `@user` is its bound identity) and its origin, `locale` its locale; `input: true` admits
    /// only a declared external input; `mount` runs the lifecycle seeds, no `targetTrait`
    /// discovers the handlers; the host holds the circuit state, so the kernel refuses carried `traits` outside a delegated leg (EXEC-DIST-11); `delivery`/`dispatchLog` continue a client-begun dispatch. The host answers the raw
    /// `EventResponse` (plus `items` for `stream`); the kernel shapes what a model is told. An empty text, record or mount list is absent.
    #[cfg(test)]
    fn request_answer(&self, payload: &Value, options: &ValueMap) -> Result<Value, LegFailure> {
        self.request_answer_for(&Posted::default(), payload, options)
    }

    /// An events request answered in place, asked inside the work of `posted`.
    fn request_answer_for(&self, posted: &Posted, payload: &Value, options: &ValueMap) -> Result<Value, LegFailure> {
        match self.begin_leg_for(posted, payload, options)? {
            LegStart::Answered(answer) => Ok(answer),
            LegStart::Begun(begun) => {
                let _scope = self.enter_leg(&begun)?;
                let outcomes = self.run_leg_for(posted, &begun)?;
                self.finish_leg_for(posted, &begun, outcomes)
            }
        }
    }

    /// An events request up to its dispatch: parsed, refused or released, its session admitted and its carried states
    /// and rows seeded, and what its dispatch runs (EXEC-DIST); a request answered before any dispatch is `Answered`.
    pub fn begin_leg(&self, payload: &Value, options: &ValueMap) -> Result<LegStart, LegFailure> {
        self.begin_leg_for(&Posted::default(), payload, options)
    }

    /// [`Self::begin_leg`] asked inside the work of `posted`.
    fn begin_leg_for(&self, posted: &Posted, payload: &Value, options: &ValueMap) -> Result<LegStart, LegFailure> {
        let LegAsk { orbital, request, caller, flags } = LegAsk::read(payload, options)?;
        if request.order.is_some() {
            return Err(leg_failure("program/dispatch: a request with an `order` may wait for an earlier one, so it is answered only on a keyed call".to_string(), Refusal::INVALID_REQUEST));
        }
        let turn = posted.turn(&self.kernel);
        let _op = posted.enter(&turn);
        let opened = turn.open_request(&orbital, &request, caller);
        self.waited(|then| self.started_leg(opened, flags, request.client_id.clone(), then))?
    }

    /// [`Self::begin_leg`] asked inside the work of `posted`, once every request its client made before it is opened and no
    /// end of the session it mounts is pending, handed to `then` with no thread waiting. `leg`: a `.lolo` kernel steps it.
    fn begin_leg_once_ended(self: &Arc<Self>, payload: &Value, options: &ValueMap, posted: Posted, leg: bool, then: LegThen) {
        let host = Arc::clone(self);
        let LegAsk { orbital, request, caller, flags } = match LegAsk::read(payload, options) {
            Ok(asked) => asked,
            Err(refused) => {
                let place = orbital_core::RequestPlace::stated(|key| options.get(key).map(orbital_core::json_value::value_to_json));
                if let Some((client, place)) = place {
                    self.kernel.answered_at_the_door(&client, &place);
                }
                return then(host, Err(refused));
            }
        };
        let client = request.client_id.clone();
        let door = RequestDoor { op: posted.op, turn: Box::new(move |kernel| posted.turn(kernel)), leg };
        self.kernel.open_request_later(orbital, request, caller, door, Box::new(move |opened| {
            let started = Arc::clone(&host);
            host.started_leg(opened, flags, client, Box::new(move |leg| then(started, leg)));
        }));
    }

    fn started_leg(&self, opened: Result<Opened, RequestFailure>, flags: LegFlags, client: Option<String>, then: Box<dyn FnOnce(Result<LegStart, LegFailure>) + Send>) {
        match opened.map_err(RequestFailure::into_parts) {
            Ok(Opened::Answered(answer)) => self.respond_leg(Vec::new(), *answer, flags, client, Box::new(move |answered| then(answered.map(LegStart::Answered)))),
            Ok(Opened::Run(open)) => then(Ok(LegStart::Begun(Box::new(LegBegun { open: *open, flags })))),
            Err(refused) => then(Err(refused)),
        }
    }

    /// What `start` answers, waited for by a host thread outside any turn.
    fn waited<T: Send + 'static>(&self, start: impl FnOnce(Box<dyn FnOnce(T) + Send>)) -> Result<T, LegFailure> {
        self.kernel.told_to_host(start).map_err(|e| leg_failure(e.to_string(), e.refusal()))
    }

    /// The locale a begun leg's dispatch and answer run in; its session rides the leg's own `Posted`.
    pub fn enter_leg(&self, begun: &LegBegun) -> Result<LegScope, LegFailure> {
        self.enter_locale_entry(Some(begun.locale_entry()))
    }

    fn enter_locale_entry(&self, entry: Option<LocaleEntry>) -> Result<LegScope, LegFailure> {
        let locale = match entry {
            None => None,
            Some(LocaleEntry { session, locale }) => Some(self.enter_locale(session.as_deref(), locale.as_deref()).map_err(|e| leg_failure(e.to_string(), e.refusal()))?),
        };
        Ok(LegScope { _locale: locale })
    }

    /// Who a step of the open leg `leg` runs for (EXEC-SEED-7): the held completion `held`'s tab, else the leg's own
    /// request's or completion's, in the leg's lineage.
    fn leg_posted(&self, leg: &str, held: Option<&str>) -> Result<Posted, String> {
        let legs = self.legs.lock();
        let open = legs.get(leg).ok_or_else(|| format!("no open leg {leg}"))?;
        let (origin, of, locale) = match (held, &open.begun) {
            (Some(run), _) => {
                let requester = open.adopted.get(run).ok_or_else(|| format!("leg {leg} holds no completion {run}"))?;
                (requester.client_id.clone(), Some(PostedFor::Parked(Arc::clone(requester))), None)
            }
            (None, LegOf::Request(begun)) => (begun.request.client_id.clone(), begun.runs_in().map(|session| PostedFor::Session(Arc::from(session))), begun.locale().map(str::to_string)),
            (None, LegOf::Completion(parked)) => (parked.requester.client_id.clone(), Some(PostedFor::Parked(Arc::clone(&parked.requester))), None),
            (None, LegOf::Plain { .. } | LegOf::Tick { .. }) => (None, None, None),
        };
        let (posted_to, op) = match (held, &open.begun) {
            (None, LegOf::Request(begun)) => (begun.open.posted_to(), begun.open.op()),
            (None, LegOf::Plain { op, .. } | LegOf::Tick { op, .. }) => (None, *op),
            _ => (None, None),
        };
        Ok(Posted { origin, mount: Some(open.lineage.clone()), of, locale, posted_to, op })
    }

    /// The rows one firing of a tick of `trait_name` covers, listed through this host as a tick's run lists them.
    fn tick_rows_listed(&self, trait_name: &str) -> Result<Vec<Arc<Value>>, String> {
        let host = self.host.read().clone();
        let scope = self.sink.begin_dispatch_for(None);
        let request = self.kernel.tick_rows_ask(trait_name);
        match scope.answer(&|request| host.answer(&orbital_core::runtime::kernel::Answering::outside(), request), &request) {
            IoAnswer::Rows(rows) => rows,
            other => Err(format!("listing the rows a tick of {trait_name} covers was answered {other:?}")),
        }
    }

    /// A begun leg's dispatch, run natively.
    pub fn run_leg(&self, begun: &LegBegun) -> Result<Vec<(String, ProcessEventResult)>, LegFailure> {
        self.run_leg_for(&Posted::default(), begun)
    }

    /// [`Self::run_leg`] begun inside the work of `outer`: the request's tab, else `outer`'s, in `outer`'s route mount.
    fn run_leg_for(&self, outer: &Posted, begun: &LegBegun) -> Result<Vec<(String, ProcessEventResult)>, LegFailure> {
        match self.post_leg_for(outer, begun) {
            LegPost::Ran(outcomes) => Ok(outcomes),
            LegPost::Posted(reply) => reply.wait().map_err(dispatch_host_error).map_err(host_leg_failure),
        }
    }

    /// [`Self::run_leg_for`] up to its dispatch: posted, not waited for.
    fn post_leg_for(&self, outer: &Posted, begun: &LegBegun) -> LegPost {
        let RequestRun { request, entity_id, payload, plan, .. } = &begun.open;
        let posted = &Posted { origin: request.client_id.clone().or_else(|| outer.origin.clone()), locale: begun.locale().map(str::to_string).or_else(|| outer.locale.clone()), posted_to: begun.open.posted_to().or_else(|| outer.posted_to.clone()), op: begun.open.op().or(outer.op), ..outer.in_session(begun.runs_in()) };
        match plan {
            RequestPlan::Input { trait_name } => LegPost::Posted(self.post_continuing_for(posted, DispatchAsk { trait_name, entity_id, event_name: &request.event, payload: payload.clone(), delivery: None, log: None })),
            RequestPlan::Targeted { trait_name, delivery } => {
                LegPost::Posted(self.post_continuing_for(posted, DispatchAsk { trait_name, entity_id, event_name: &request.event, payload: payload.clone(), delivery: delivery.as_ref(), log: request.dispatch_log.as_ref() }))
            }
            RequestPlan::Mount { seeds, .. } if seeds.is_empty() && request.route.is_some() => LegPost::Posted(self.post_mount_for(posted, request.route.as_deref(), request.crumb.as_deref(), (&[], &Default::default()), entity_id, payload.clone())),
            RequestPlan::Mount { unseeded, .. } if unseeded.is_empty() => LegPost::Ran(Vec::new()),
            RequestPlan::Mount { unseeded, owed, .. } => LegPost::Posted(self.post_mount_for(posted, request.route.as_deref(), request.crumb.as_deref(), (unseeded, owed), entity_id, payload.clone())),
            RequestPlan::Discover { handlers, .. } if handlers.is_empty() => LegPost::Ran(Vec::new()),
            RequestPlan::Discover { handlers, .. } => LegPost::Posted(self.post_each_for(posted, handlers, entity_id, &request.event, payload.clone())),
        }
    }

    /// [`Self::request_answer_for`] answered through `done` once its dispatch lands, holding no thread meanwhile
    /// (EXEC-CONC-3, G-ORBITAL-CORE-366): the leg is begun and its dispatch posted, and finished as a message of its session.
    fn request_answer_later(self: &Arc<Self>, payload: &Value, options: &ValueMap, posted: Posted, done: Box<dyn FnOnce(Result<Value, LegFailure>) + Send>) {
        // The run keeps its own operation; what it is posted under names who asked.
        let asked = Posted { op: None, ..posted.clone() };
        self.begin_leg_once_ended(payload, options, posted, false, Box::new(move |host, started| host.request_answer_started(asked, started, done)));
    }

    /// A client's events request, answered as `program/dispatch` answers the events route: the calling thread waits.
    pub fn answer_request(self: &Arc<Self>, payload: &Value, options: &ValueMap) -> Result<Value, LegFailure> {
        self.waited(|done| self.request_answer_later(payload, options, Posted::default(), done))?
    }

    fn request_answer_started(self: &Arc<Self>, posted: Posted, started: Result<LegStart, LegFailure>, done: Box<dyn FnOnce(Result<Value, LegFailure>) + Send>) {
        let begun = match started {
            Err(refused) => return done(Err(refused)),
            Ok(LegStart::Answered(answer)) => return done(Ok(answer)),
            Ok(LegStart::Begun(begun)) => begun,
        };
        let post = match self.enter_leg(&begun) {
            Ok(_scope) => self.post_leg_for(&posted, &begun),
            Err(refused) => return done(Err(refused)),
        };
        let reply = match post {
            LegPost::Ran(outcomes) => return self.finish_entered(&posted, begun, outcomes, done),
            LegPost::Posted(reply) => reply,
        };
        let host = Arc::clone(self);
        let session = begun.runs_in().map(str::to_string);
        reply.then_posted(Arc::clone(&self.kernel), session, Box::new(move |landed| {
            match landed.map_err(DispatchError::Down).and_then(|(_, reply)| reply) {
                Ok(outcomes) => host.finish_entered(&posted, begun, outcomes, done),
                Err(error) => done(Err(host_leg_failure(dispatch_host_error(error)))),
            }
        }));
    }

    /// A begun leg finished in its scope and answered through `done`; the leg holds its session until its answer is out.
    fn finish_entered(&self, posted: &Posted, begun: Box<LegBegun>, outcomes: Vec<(String, ProcessEventResult)>, done: LegDone) {
        let _scope = match self.enter_leg(&begun) {
            Ok(scope) => scope,
            Err(refused) => return done(Err(refused)),
        };
        let response = self.finished_leg(posted, &begun, &outcomes);
        let (flags, client) = (begun.flags, begun.request.client_id.clone());
        self.respond_leg(outcomes, response, flags, client, Box::new(move |answered| {
            let _begun = begun;
            done(answered);
        }));
    }

    /// A begun leg's answer, from the outcomes its dispatch made (run natively or stepped by a `.lolo` kernel).
    pub fn finish_leg(&self, begun: &LegBegun, outcomes: Vec<(String, ProcessEventResult)>) -> Result<Value, LegFailure> {
        self.finish_leg_for(&Posted::default(), begun, outcomes)
    }

    /// [`Self::finish_leg`] for a leg begun inside the work of `posted`.
    fn finish_leg_for(&self, posted: &Posted, begun: &LegBegun, outcomes: Vec<(String, ProcessEventResult)>) -> Result<Value, LegFailure> {
        let response = self.finished_leg(posted, begun, &outcomes);
        self.waited(|done| self.respond_leg(outcomes, response, begun.flags, begun.request.client_id.clone(), done))?
    }

    /// The whole answer of a finished leg, its persisted emits sent to the other clients.
    fn finished_leg(&self, posted: &Posted, begun: &LegBegun, outcomes: &[(String, ProcessEventResult)]) -> orbital_core::EventResponse {
        let turn = posted.in_session(begun.runs_in()).turn(&self.kernel);
        let _op = begun.open.op().map(|op| turn.enter_op(op));
        let response = turn.finish_request(&begun.open, outcomes);
        self.broadcast_persisted(&response, begun.request.client_id.as_deref());
        response
    }

    /// A leg's response as its options ask for it, told to `done` once the kernel has judged it for its receiver
    /// ([`orbital_core::runtime::kernel::Turn::answer_then`]).
    fn respond_leg(&self, outcomes: Vec<(String, ProcessEventResult)>, response: orbital_core::EventResponse, flags: LegFlags, client: Option<String>, done: LegDone) {
        let answered = response.frames.as_ref().map(orbital_core::effects::FrameDelta::versions);
        // A judgement may wait on a driver of this kernel, which must not hold the kernel that holds it.
        let (kernel, live_tx) = (Arc::downgrade(&self.kernel), self.live_tx.clone());
        self.kernel.program_turn().answer_then(outcomes, response, client, flags.caller, flags.stream, move |judged| {
            let Some(kernel) = kernel.upgrade() else {
                return done(Err(leg_failure("the server stopped before the answer was judged".to_string(), Refusal::EVENT_PROCESSING_ERROR)));
            };
            let told = judged.map_err(|e| leg_failure(e.to_string(), e.refusal()));
            done(told.and_then(|(response, items)| {
                kernel.shaped_answer(response, flags.stream.then_some(items), flags.framed).map_err(|e| leg_failure(e, Refusal::EVENT_PROCESSING_ERROR))
            }));
            // What waits behind this answer's frames follows it; behind a refused one the tab sees the gap and asks again.
            if let Some(versions) = answered {
                live_tx.send_all(kernel.live_direct_answered(&versions));
            }
        });
    }

    /// `program/resolve-rows`: a row-set reference resolved for the identity bound to the asking session, `@read`
    /// applied inside the kernel's one resolver; answered `{ rows, total }`.
    fn resolve_rows_answer(&self, posted: &Posted, args: &[Value]) -> Result<Value, ResolveRowsRefusal> {
        let turn = posted.turn(&self.kernel);
        let _op = posted.enter(&turn);
        let refused = |(message, refusal): RowSetRefused| (message, refusal.map(|refusal| (refusal.code, refusal.status)));
        let asked = RowSetAsk::read(args).map_err(refused)?;
        let client = asked.client.clone();
        let _admitted = match client.as_deref() {
            Some(id) => Some(turn.admit_or_refuse(Some(id), false, false).map_err(|failure| (failure.message, Some((failure.code, failure.status))))?),
            None => None,
        };
        let turn = match _admitted.as_ref() {
            Some(orbital_core::runtime::kernel::RequestSession::Client { active, .. }) => self.kernel.host_turn(Some(active.session())),
            // No clientId: the session of the step that asked, carried on the ask.
            _ => posted.turn(&self.kernel),
        };
        let _turn_op = posted.enter(&turn);
        let reference = asked.reference().map_err(refused)?;
        let page = turn.resolve_rows(&reference).map_err(|e| (e, None))?;
        serde_json::to_value(page).and_then(serde_json::from_value).map_err(|e| (e.to_string(), None))
    }

    /// The process credentials: the TTL cache the token verifiers keep their key sets in.
    pub fn credentials(&self) -> Arc<Credentials> {
        Arc::clone(&self.secrets)
    }

    /// Record every dispatch's transitions, guards, effects and asks with their answers (`GET /api/trace`).
    pub fn set_trace(&self, on: bool) {
        self.trace.set_on(on);
    }

    /// Trace every dispatch and also append each entry to `path` as one JSON line: the history a restart keeps,
    /// beyond the last dispatches the memory trace holds.
    pub fn set_trace_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        *self.trace.file.lock() = Some((path.to_path_buf(), file));
        self.set_trace(true);
        Ok(())
    }

    /// Whether dispatches are traced.
    pub fn tracing(&self) -> bool {
        self.trace.enabled()
    }

    /// The file traced dispatches are appended to, when one is set.
    pub fn trace_file_path(&self) -> Option<std::path::PathBuf> {
        self.trace.file
            .lock()
            .as_ref()
            .map(|(path, _)| path.clone())
    }

    /// The recorded dispatches, oldest first.
    pub fn trace(&self) -> Vec<TraceEntry> {
        self.trace.log.lock().iter().cloned().collect()
    }

    /// Post a start that owns what it reads (P-058 P5-3, step 11 W9): a viewer's dispatch is a message to its session's
    /// owner, run for `posted`'s tab and route mount; one begun by a thread with no viewer is a message to the program's
    /// mailbox the same way (P-058 L8).
    /// Posted where `to` names (`RuntimeKernel::post_dispatch`) and not waited for, addressed to the keyed row `target`
    /// `(trait, row)` when it names one: with no viewer it is that row's owner's message (P-058 L8b).
    fn post_sent_by(
        &self,
        start: orbital_core::runtime::kernel::viewer_dispatch::DispatchStart,
        posted: &Posted,
        target: Option<(&str, &str)>,
        to: orbital_core::runtime::kernel::viewer_dispatch::PostTo,
    ) -> orbital_core::runtime::kernel::viewer_dispatch::ViewerReply {
        let dispatch = orbital_core::runtime::kernel::viewer_dispatch::ViewerDispatch::new(posted.origin.clone(), posted.mount.clone(), start);
        let dispatch = match target {
            Some((trait_name, row)) => dispatch.addressed_to(trait_name, row),
            None => dispatch,
        };
        let dispatch = dispatch.in_locale(posted.locale.as_deref());
        let turn = posted.turn(&self.kernel);
        let _op = posted.enter(&turn);
        turn.post_dispatch(dispatch, to)
    }

    /// Where this guest's host posts: judged by the guest's own owners, calling back into its opener when it has one.
    fn guest_post(&self) -> orbital_core::runtime::kernel::viewer_dispatch::PostTo {
        orbital_core::runtime::kernel::viewer_dispatch::PostTo::Guest { calls_back: self.substrate.host.is_some() }
    }

    /// Tell the kernel what the adapter's push-down honours, for each inline entity the schema declares.
    fn declare_capabilities(&self, schema: &orbital_core::OrbitalSchema) {
        declare_persistence_capabilities(&self.kernel, self.persistence.as_ref(), schema);
    }

    /// Load this program's lazy orbitals through `source` (EXEC-LOAD-2): install it before the program is registered. A lazy
    /// orbital the kernel registers later gets the persistence capabilities the booted program's entities got.
    pub fn set_lazy_source(&self, source: Arc<dyn orbital_core::runtime::LazySource>) {
        self.kernel.set_lazy_source(source);
        let persistence = self.persistence.clone();
        // Weak: the credentials' token transport holds the kernel that holds this observer.
        let secrets = self.takes_env_credentials.then(|| (Arc::downgrade(&self.secrets), Arc::downgrade(&self.handles)));
        self.kernel.on_lazy_loaded(Arc::new(move |kernel, schema| {
            declare_persistence_capabilities(kernel, persistence.as_ref(), schema);
            if let Some((Some(secrets), Some(handles))) = secrets.as_ref().map(|(secrets, handles)| (secrets.upgrade(), handles.upgrade())) {
                hand_in_credentials(&secrets, &handles, schema);
            }
        }));
    }

    /// Where an outside call steps: the session it names; naming none, the scratch session the kernel admits the signed-out
    /// visitor to, held for as long as the returned hold (EXEC-DIST-19).
    fn outside_call(&self, session: Option<&str>) -> Result<(Posted, Option<orbital_core::runtime::kernel::RequestSession>), HostError> {
        if session.is_some() {
            return Ok((Posted::default().in_session(session), None));
        }
        let admitted = self.kernel.program_turn().admit_or_refuse(None, false, true).map_err(|failure| HostError::Configuration(failure.into_parts().0))?;
        let orbital_core::runtime::kernel::RequestSession::Scratch(entry) = &admitted else {
            return Err(HostError::Configuration("an outside call naming no session was admitted outside a scratch session".to_string()));
        };
        let posted = Posted::default().in_session(entry.scratch_id());
        Ok((posted, Some(admitted)))
    }

    /// Process an event for a specific entity, in `session` (`None`: a signed-out visitor).
    pub fn process_event(
        &self,
        session: Option<&str>,
        trait_name: &str,
        entity_id: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<ProcessEventResult, HostError> {
        let outcomes = self.dispatch_continuing(session, DispatchAsk { trait_name, entity_id, event_name, payload, delivery: None, log: None })?;
        outcomes
            .into_iter()
            .next()
            .map(|(_, result)| result)
            .ok_or_else(|| HostError::Configuration(format!("dispatching {event_name} to {trait_name} answered no outcome")))
    }

    /// An inbound delivery (`/api/hooks/<name>`): the kernel decides whether the name is served, runs
    /// the handler and answers; this host only carries the bytes (EXEC-INBOUND-1).
    pub fn deliver_inbound<'a>(
        &self,
        name: &str,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
    ) -> orbital_core::runtime::inbound::InboundAnswer {
        let route = match self.kernel.inbound_route(name) {
            Ok(route) => route,
            Err(refused) => return refused,
        };
        let credential = match RuntimeKernel::inbound_credential(&route, self.secrets.as_ref()) {
            Ok(credential) => credential,
            Err(failed) => return failed,
        };
        let posted = Posted { mount: Some(Default::default()), ..Posted::default() };
        match self.post_sent_by(self.inbound_start(&route, headers, raw_body, credential), &posted, None, orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer).wait() {
            Ok(outcomes) => RuntimeKernel::inbound_answer(&route, &outcomes),
            Err(error) => inbound_dispatch_failed(&error),
        }
    }

    /// The start of an inbound delivery, owning what it reads (P-058 L8): sent to the program's mailbox from a host's
    /// thread, run in place anywhere else.
    fn inbound_start<'a>(
        &self,
        route: &orbital_core::runtime::inbound::InboundRoute,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
        credential: Option<String>,
    ) -> orbital_core::runtime::kernel::viewer_dispatch::DispatchStart {
        let headers: Vec<(String, String)> = headers.into_iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        orbital_core::runtime::kernel::inbound::inbound_start(Arc::clone(&self.kernel), route.clone(), headers, raw_body.to_string(), credential, None)
    }

    /// [`Self::deliver_inbound`] for a host that serves one caller at a time (the `orb` command runner): a delivery
    /// whose handler asked for keyed I/O and did not answer in the delivering dispatch waits for the answer a later
    /// dispatch of the handler carries, as its completions arrive, up to `timeout` (`None` waits as long as work the delivery caused is open;
    /// the kernel keeps the program's clock while it waits; with none left, and no `[background]` tick waiting in a state it names, the delivery is `inbound-unanswered`, `InboundWait::answer`).
    pub fn deliver_inbound_awaiting<'a>(
        &self,
        name: &str,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
        timeout: Option<std::time::Duration>,
    ) -> orbital_core::runtime::inbound::InboundAnswer {
        let route = match self.kernel.inbound_route(name) {
            Ok(route) => route,
            Err(refused) => return refused,
        };
        let credential = match RuntimeKernel::inbound_credential(&route, self.secrets.as_ref()) {
            Ok(credential) => credential,
            Err(failed) => return failed,
        };
        let headers = headers.into_iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        deliver_inbound_waiting(&self.kernel, InboundDelivery { route, headers, body: raw_body.to_string(), credential, session: None }, timeout)
    }

    /// A guest's inbound delivery, which the kernel runs and answers through `done` with no wait.
    fn deliver_inbound_later(&self, posted: &Posted, asked: InboundAsk, done: Box<dyn FnOnce(orbital_core::runtime::inbound::InboundAnswer) + Send>) {
        let InboundAsk { name, headers, body, session } = asked;
        let route = match self.kernel.inbound_route(&name) {
            Ok(route) => route,
            Err(refused) => return done(refused),
        };
        let credential = match RuntimeKernel::inbound_credential(&route, self.secrets.as_ref()) {
            Ok(credential) => credential,
            Err(failed) => return done(failed),
        };
        post_inbound(
            Arc::clone(&self.kernel),
            posted.turn(&self.kernel),
            InboundDelivery { route, headers, body, credential, session },
            InboundPost { client: posted.origin.clone(), locale: posted.locale.clone(), to: orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer, op: posted.op },
            done,
        );
    }

    /// The trait that handles `event` as an inbound hook in `orbital`, when a client route's request names
    /// it: such a request is refused, only the hook intake delivers it.
    pub fn inbound_only_trait(
        &self,
        orbital: &str,
        trait_name: Option<&str>,
        event: &str,
    ) -> Option<String> {
        self.kernel.inbound_only_trait(orbital, trait_name, event)
    }

    /// Dispatch an event with full cross-trait listener fan-out (the canonical
    /// `RuntimeKernel::dispatch`): the target trait plus every trait that listens for
    /// the event (and any it emits). Returns one outcome per processed trait so the
    /// route merges them into a single response — so a button's `CREATE` reaches the
    /// modal trait that listens for it. The dispatch steps in `session` (`None`: a signed-out visitor).
    pub fn dispatch(
        &self,
        session: Option<&str>,
        trait_name: &str,
        entity_id: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        self.dispatch_continuing(session, DispatchAsk { trait_name, entity_id, event_name, payload, delivery: None, log: None })
    }

    /// [`Self::dispatch`] for a request carrying a client-begun dispatch's `delivery` / `dispatch_log`.
    pub fn dispatch_continuing(&self, session: Option<&str>, ask: DispatchAsk<'_>) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        let (posted, _visitor) = self.outside_call(session)?;
        self.dispatch_continuing_for(&posted, ask)
    }

    /// [`Self::dispatch_continuing`] for `posted`'s tab and route mount.
    fn dispatch_continuing_for(&self, posted: &Posted, ask: DispatchAsk<'_>) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        self.post_continuing_for(posted, ask).wait().map_err(dispatch_host_error)
    }

    /// [`Self::dispatch_continuing_for`] posted, not waited for.
    fn post_continuing_for(&self, posted: &Posted, ask: DispatchAsk<'_>) -> orbital_core::runtime::kernel::viewer_dispatch::ViewerReply {
        let DispatchAsk { trait_name, entity_id, event_name, payload, delivery, log } = ask;
        self.post_sent_by(
            orbital_core::runtime::kernel::viewer_dispatch::event_start(trait_name.to_string(), Some(entity_id.to_string()), event_name.to_string(), payload, delivery.cloned(), log.cloned(), None),
            posted,
            None,
            orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer,
        )
    }

    /// The traits of `candidates` whose held state in `session` (`None`: the program) handles `event` (`RuntimeKernel::discover_handlers`).
    pub fn discover_handlers(
        &self,
        session: Option<&str>,
        candidates: &[String],
        entity_id: &str,
        event_name: &str,
    ) -> Vec<String> {
        let turn = self.kernel.host_turn(session);
        turn
            .discover_handlers(candidates, Some(entity_id), event_name)
    }

    /// The held state of each of `traits` in `session` (`None`: the program) (`RuntimeKernel::held_states`).
    pub fn held_states(
        &self,
        session: Option<&str>,
        traits: &[String],
        entity_id: &str,
    ) -> std::collections::HashMap<String, String> {
        self.held_states_for(&Posted::default().in_session(session), traits, entity_id)
    }

    /// [`Self::held_states`] as the work of `posted` sees them.
    fn held_states_for(&self, posted: &Posted, traits: &[String], entity_id: &str) -> std::collections::HashMap<String, String> {
        let turn = posted.turn(&self.kernel);
        let _op = posted.enter(&turn);
        turn.held_states(traits, Some(entity_id))
    }

    /// [`Self::dispatch`] to each of `traits` as its own seed — see `RuntimeKernel::dispatch_each`.
    pub fn dispatch_each(
        &self,
        session: Option<&str>,
        traits: &[String],
        entity_id: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        let (posted, _visitor) = self.outside_call(session)?;
        self.dispatch_each_for(&posted, traits, entity_id, event_name, payload)
    }

    /// [`Self::dispatch_each`] for `posted`'s tab and route mount.
    fn dispatch_each_for(&self, posted: &Posted, traits: &[String], entity_id: &str, event_name: &str, payload: Value) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        self.post_each_for(posted, traits, entity_id, event_name, payload).wait().map_err(dispatch_host_error)
    }

    /// [`Self::dispatch_each_for`] posted, not waited for.
    fn post_each_for(&self, posted: &Posted, traits: &[String], entity_id: &str, event_name: &str, payload: Value) -> orbital_core::runtime::kernel::viewer_dispatch::ViewerReply {
        self.post_sent_by(
            orbital_core::runtime::kernel::viewer_dispatch::each_event_start(traits.to_vec(), Some(entity_id.to_string()), event_name.to_string(), payload),
            posted,
            None,
            orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer,
        )
    }

    /// What mounts when this host starts on `side` (EXEC-ENDPOINT-3); the host dispatches the list and computes none.
    pub fn boot_mounts(&self, side: orbital_core::protocols::ProtocolSide) -> Vec<orbital_core::effects::MountSeed> {
        let turn = self.kernel.program_turn();
        turn.boot_mounts(side)
    }

    /// A mount batch (`EventRequest.mount`) opening `route` when it names one: the route's `$MOUNT` listeners run
    /// first (EXEC-SEED-7) — see `RuntimeKernel::dispatch_route_mount`. The mount steps in `session` (`None`: the program).
    pub fn dispatch_mount(
        &self,
        session: Option<&str>,
        route: Option<&str>,
        seeds: &[orbital_core::effects::MountSeed],
        entity_id: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        self.dispatch_mount_crumbed(session, route, None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_mount`] for a route a `(navigate path payload { crumb })` opened: `$MOUNT` carries `crumb`.
    pub fn dispatch_mount_crumbed(
        &self,
        session: Option<&str>,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[orbital_core::effects::MountSeed],
        entity_id: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        self.dispatch_mount_for(&Posted::default().in_session(session), route, crumb, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_mount_crumbed`] for `posted`'s tab; each dispatch of the mount is its lineage's work.
    fn dispatch_mount_for(
        &self,
        posted: &Posted,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[orbital_core::effects::MountSeed],
        entity_id: &str,
        payload: Value,
    ) -> Result<Vec<(String, ProcessEventResult)>, HostError> {
        self.post_mount_for(posted, route, crumb, (seeds, &Default::default()), entity_id, payload).wait().map_err(dispatch_host_error)
    }

    /// [`Self::dispatch_mount_for`] posted, not waited for.
    fn post_mount_for(
        &self,
        posted: &Posted,
        route: Option<&str>,
        crumb: Option<&str>,
        (seeds, owed): (&[orbital_core::effects::MountSeed], &std::collections::HashSet<String>),
        entity_id: &str,
        payload: Value,
    ) -> orbital_core::runtime::kernel::viewer_dispatch::ViewerReply {
        let mut mount = route_mount(route, crumb, seeds, Some(entity_id), payload, posted.locale.as_deref());
        mount.owed = owed.clone();
        let to = orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer;
        let turn = posted.turn(&self.kernel);
        let _op = posted.enter(&turn);
        self.kernel.post_route_mount(&turn, mount, posted.origin.clone(), posted.mount.clone(), to)
    }

    /// The keyed calls whose completion is still wanted: open streams (a listener, a watch) and deferred answers.
    pub fn open_calls(&self) -> Vec<String> {
        self.handles.completions.live_keys()
    }

    /// Start recording the completions this host delivers; [`Self::take_completions`] returns and stops the record.
    pub fn tap_completions(&self) {
        let _replaced = self.completion_tap.lock().replace(Vec::new());
    }

    /// The completions delivered since the last drain, in delivery order, recording on.
    pub fn drain_completions(&self) -> Vec<orbital_core::step_replay::StepCompletion> {
        self.completion_tap.lock().as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// The completions delivered since [`Self::tap_completions`], in delivery order.
    pub fn take_completions(&self) -> Vec<orbital_core::step_replay::StepCompletion> {
        self.completion_tap.lock().take().unwrap_or_default()
    }

    /// Cancel every open call as `cancel-call` of its key does; a cancelled stream stops delivering.
    pub fn cancel_open_calls(&self) {
        for key in self.open_calls() {
            self.handles.cancel_completion(&key);
        }
    }

    /// Get the current state for an entity in `session` (`None`: the program)
    pub fn get_state(&self, session: Option<&str>, trait_name: &str, entity_id: &str) -> Option<TraitState> {
        let turn = self.kernel.host_turn(session);
        turn.get_state(trait_name, Some(entity_id))
    }

    /// Get all registered orbitals
    pub fn list_orbitals(&self) -> Vec<OrbitalInfo> {
        self.kernel.list_orbitals()
    }

    /// Get orbital details
    pub fn get_orbital(&self, orbital_name: &str) -> Option<OrbitalDetail> {
        self.kernel.get_orbital(orbital_name)
    }

    /// Declared external inputs of every registered orbital.
    pub fn external_inputs(&self) -> Vec<orbital_core::runtime::external_inputs::ExternalInput> {
        self.kernel.external_inputs()
    }

    /// The kernel this host runs its program on.
    pub fn kernel(&self) -> &Arc<RuntimeKernel> {
        &self.kernel
    }

    /// Get the persistence adapter
    pub fn persistence(&self) -> &Arc<dyn PersistenceAdapter> {
        &self.persistence
    }

    /// Get the event bus
    pub fn event_bus(&self) -> &SharedEventBus {
        self.kernel.event_bus()
    }

    /// Get state manager stats
    pub fn stats(&self) -> RuntimeStats {
        self.kernel.stats()
    }

    /// Get the initial state for a trait
    pub fn get_initial_state(&self, trait_name: &str) -> Option<String> {
        self.kernel.get_initial_state(trait_name)
    }

    /// Reset state for an entity in `session` (`None`: the program) to initial state
    pub fn reset_state(&self, session: Option<&str>, trait_name: &str, entity_id: &str) -> Result<(), KernelError> {
        let turn = self.kernel.host_turn(session);
        turn.reset_state(trait_name, Some(entity_id))
    }
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("config", &self.config)
            .field("kernel", &self.kernel)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    trait BeginLeg {
        fn begin_leg(&self, payload: &Value, options: &ValueMap) -> Result<Value, orbital_core::effects::executor::SubstrateFailure>;
    }

    impl BeginLeg for GuestOf {
        fn begin_leg(&self, payload: &Value, options: &ValueMap) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
            let (tx, rx) = std::sync::mpsc::channel();
            orbital_core::runtime::kernel::guest_hosting::GuestHost::begin_leg_later(self, payload, options, None, Box::new(move |begun| {
                let _ = tx.send(begun);
            }));
            rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the leg begins or is refused")
        }
    }

    /// What the opener does once it has presented.
    enum Then {
        Nothing,
        Finish(i64),
        Close,
    }

    fn freeable_guest_schema() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Freeable", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Freeable",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Holder", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Holder" }] }]
            }]
        }))
        .expect("schema")
    }

    #[test]
    fn a_hosted_guest_holds_its_circuit_state() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let hosting = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        let guest = hosting.open(GuestIntegrations::Mock, None, &[], false);
        guest.register(freeable_guest_schema()).expect("registers");
        let refused = |request: serde_json::Value| {
            let request: orbital_core::EventRequest = serde_json::from_value(request).expect("a request");
            guest.kernel().refusal("Freeable", &request, orbital_core::effects::response::RequestChannel::Program).is_some()
        };
        let carried = serde_json::json!([{ "trait": "Holder", "from": "idle" }]);
        assert!(refused(serde_json::json!({ "event": "INIT", "traits": carried })));
        assert!(!refused(serde_json::json!({ "event": "INIT", "targetTrait": "Holder", "traits": carried })), "control: a delegated leg");
    }

    #[test]
    fn a_closed_hosted_guest_frees_its_host_and_kernel() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let hosting = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        let guest = hosting.open(GuestIntegrations::Live, None, &[], false);
        guest.register(freeable_guest_schema()).expect("registers");
        let kernel = Arc::downgrade(&guest.kernel());
        drop(guest);
        assert!(kernel.upgrade().is_none(), "a dropped guest host must free its kernel; strong refs left: {}", kernel.strong_count());
    }

    /// What `ask` hands its `done`, within a bound.
    fn landed<T: Send + 'static>(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, ask: impl FnOnce(Box<dyn FnOnce(T) + Send>)) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        ask(Box::new(move |answered| {
            let _ = tx.send(answered);
        }));
        guest.kernel().settle_host_work();
        rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the guest answered")
    }

    fn dispatched(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, trait_name: &str, row: Option<&str>, event: &str, payload: Value) -> Result<DispatchOutcomes, String> {
        landed(guest, |done| guest.dispatch_later(orbital_core::runtime::kernel::guest_hosting::GuestDispatch { trait_name, row, event, payload, viewer: None, cost: false, program: false, op: None, done }))
    }

    /// Whether a guest dispatch holding program authority, or none, created a row only the program may create.
    fn program_only_create_refused(program: bool) -> bool {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let hosting = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        let guest = hosting.open(GuestIntegrations::Live, None, &[], false);
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Kept", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Kept",
                "entity": { "name": "Doc", "persistence": "persistent", "collection": "docs", "read_policy": true, "create_policy": ["=", "@user.program", true], "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Keeper", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "KEEP", "name": "Keep" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "KEEP", "effects": [["persist", "create", "Doc", {}]] }]
                    }
                }]
            }]
        }))
        .expect("schema");
        guest.register(schema).expect("registers");
        let outcomes = landed(guest.as_ref(), |done| {
            guest.dispatch_later(orbital_core::runtime::kernel::guest_hosting::GuestDispatch { trait_name: "Keeper", row: None, event: "KEEP", payload: Value::Null, viewer: None, cost: false, program, op: None, done })
        })
        .expect("the dispatch lands");
        assert!(!outcomes.is_empty(), "the dispatch stepped");
        outcomes.iter().any(|(_, step)| step.effect_results.iter().any(|result| result.error.is_some()))
    }

    #[test]
    fn a_guest_dispatch_holding_program_authority_steps_as_the_program() {
        assert!(!program_only_create_refused(true));
    }

    #[test]
    fn control_a_guest_dispatch_without_program_authority_is_refused() {
        assert!(program_only_create_refused(false));
    }

    #[test]
    fn c55_a_failed_completion_reaches_the_guests_opener() {
        let (guest, failure) = guest_with_completions(vec![Err("the trait is gone".to_string()), Ok(DispatchOutcomes::new())]);
        let refused = orbital_core::runtime::kernel::guest_hosting::GuestHost::tick_pass(&guest).expect_err("the failure is reported");
        assert!(refused.contains("DONE") && refused.contains(&failure), "{refused}");
        assert_eq!(guest.host.drain_completions().len(), 1, "the other completion stays for the next pass");
    }

    #[test]
    fn control_c55_successful_completions_are_returned() {
        let (guest, _) = guest_with_completions(vec![Ok(DispatchOutcomes::new())]);
        assert!(orbital_core::runtime::kernel::guest_hosting::GuestHost::tick_pass(&guest).is_ok());
    }

    /// A guest whose host holds one delivered completion per entry, and the first failure's text.
    fn guest_with_completions(results: Vec<Result<DispatchOutcomes, String>>) -> (GuestOf, String) {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.tap_completions();
        let failure = results.iter().find_map(|result| result.as_ref().err().cloned()).unwrap_or_default();
        if let Some(tap) = host.completion_tap.lock().as_mut() {
            tap.extend(results.into_iter().map(|outcomes| orbital_core::step_replay::StepCompletion { event: "DONE".to_string(), payload: Value::Null, failed: outcomes.is_err(), outcomes }));
        }
        let live = Mutex::new(host.subscribe_live());
        (GuestOf { host, live }, failure)
    }

    /// One step outside a tick, a held completion and a frame: in `leg`, or in no leg.
    fn stepped(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, trait_name: &str, row: Option<&str>, event: &str, payload: Value, leg: Option<&str>) -> Result<DispatchOutcomes, String> {
        stepped_answered(guest, |done| guest.step_later(orbital_core::runtime::kernel::guest_hosting::GuestStepLater { trait_name, row, event, payload, tick: None, leg, held: None, frame: None, op: None, asker: orbital_core::runtime::kernel::guest_hosting::StepAsker::Leg, done }))
    }

    /// The step `ask` posts, its answer within a bound.
    fn stepped_answered(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, ask: impl FnOnce(orbital_core::runtime::kernel::guest_hosting::StepDone)) -> Result<DispatchOutcomes, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        ask(Box::new(move |outcomes| {
            let _ = tx.send(outcomes);
        }));
        guest.kernel().settle_host_work();
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the step answers")
    }

    /// `run` inside the open leg `leg`, and what it answered.
    fn within<T>(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, leg: &str, run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let mut ran = None;
        guest.in_leg(leg, Box::new(|| {
            ran = Some(run());
            Ok(())
        }))?;
        ran.ok_or_else(|| format!("leg {leg} ran nothing"))?
    }

    /// [`within`] as the held completion `held` of the leg.
    fn within_run<T>(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, leg: &str, held: &str, run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let mut ran = None;
        guest.in_leg_run(leg, held, Box::new(|| {
            ran = Some(run());
            Ok(())
        }))?;
        ran.ok_or_else(|| format!("leg {leg} ran nothing"))?
    }

    /// `WALK` to the walking guest's `Walker`, committed later in `leg` when one is named.
    fn walked_later(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, leg: Option<&str>) -> Result<DispatchOutcomes, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        guest.step_later(orbital_core::runtime::kernel::guest_hosting::GuestStepLater { trait_name: "Walker", row: None, event: "WALK", payload: Value::Null, tick: None, leg, held: None, frame: None, op: None, asker: orbital_core::runtime::kernel::guest_hosting::StepAsker::Leg, done: Box::new(move |outcomes| {
            let _ = tx.send(outcomes);
        }) });
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the step answers")
    }

    fn walk_leg(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost) -> String {
        let begun = guest.begin_plain(&["Walker".to_string()], "WALK", Value::Null, orbital_core::RUNTIME_SINGLETON, None).map_err(|f| f.message).expect("the leg begins");
        orbital_core::json_value::value_to_json(&begun)["leg"].as_str().expect("a leg handle").to_string()
    }

    #[test]
    fn a_step_committed_later_in_a_leg_joins_the_legs_outcomes() {
        let guest = walking_guest();
        let leg = walk_leg(guest.as_ref());
        let stepped = walked_later(guest.as_ref(), Some(&leg)).expect("the step commits");
        let (joined, _, _) = guest.finish_plain(&leg).expect("the leg finishes");
        assert!(!stepped.is_empty(), "the step ran");
        assert_eq!(joined.len(), stepped.len(), "the finish answers what the parked commit made");
        assert!(walked_later(guest.as_ref(), Some("leg-none")).is_err(), "a step naming no open leg is refused");
    }

    #[test]
    fn control_a_step_committed_later_outside_a_leg_joins_none() {
        let guest = walking_guest();
        let leg = walk_leg(guest.as_ref());
        walked_later(guest.as_ref(), None).expect("the step runs");
        let (joined, _, _) = guest.finish_plain(&leg).expect("the leg finishes");
        assert!(joined.is_empty(), "no leg named, nothing joins it");
    }

    fn step_answered_later(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, trait_name: &str, event: &str, done: orbital_core::runtime::kernel::guest_hosting::StepDone) {
        guest.step_later(orbital_core::runtime::kernel::guest_hosting::GuestStepLater { trait_name, row: None, event, payload: Value::Null, tick: None, leg: None, held: None, frame: None, op: None, asker: orbital_core::runtime::kernel::guest_hosting::StepAsker::Program, done });
    }

    #[test]
    fn an_inbound_header_that_is_not_a_string_refuses_the_ask() {
        let ask = |header: Value| {
            ValueMap::from_iter([
                ("inbound".into(), Value::from("hook")),
                ("body".into(), Value::from("")),
                ("headers".into(), Value::record([("x-signature", header)])),
            ])
        };
        let Err(refused) = InboundAsk::read(&ask(Value::from(7_i64))) else { panic!("a non-string header was dropped, not refused") };
        assert!(refused.contains("x-signature"), "{refused}");
        let read = InboundAsk::read(&ask(Value::from("abc"))).expect("a string header is read");
        assert_eq!(read.headers, vec![("x-signature".to_string(), "abc".to_string())]);
    }

    // Pillar 3: a plain leg naming an undeclared trait is refused with the kernel's own code and status.
    #[test]
    fn an_undeclared_plain_leg_answers_orbital_not_found() {
        let guest = walking_guest();
        let refused = guest.begin_plain(&["Nobody".to_string()], "WALK", Value::Null, orbital_core::RUNTIME_SINGLETON, None).expect_err("refused");
        let first = refused.errors.first().expect("a coded error");
        assert_eq!(first.get("code").and_then(Value::as_str), Some("ORBITAL_NOT_FOUND"));
        assert_eq!(first.get("status"), Some(&Value::from(404_i64)));
    }

    fn mounted(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, route: Option<&str>, crumb: Option<&str>, seeds: &[orbital_core::effects::MountSeed]) -> Result<DispatchOutcomes, String> {
        landed(guest, |done| guest.mount_later(orbital_core::runtime::kernel::guest_hosting::GuestMount { route, crumb, seeds, payload: Value::Null, viewer: None, op: None }, done))
    }

    fn settled(guest: &dyn orbital_core::runtime::kernel::guest_hosting::GuestHost, leg: &str) -> Result<Value, String> {
        landed(guest, |done| guest.settle_leg_later(leg, done))
    }

    fn walking_guest() -> Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost> {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let hosting = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        let guest = hosting.open(GuestIntegrations::Live, None, &[], false);
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "walking", "typeContractVersion": 1,
            "orbitals": [{ "name": "Back",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Walker", "linkedEntity": "Job", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "touched" }],
                    "transitions": [{ "from": "idle", "to": "touched", "event": "WALK" }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Walker" }] }] }]
        }))
        .expect("schema");
        guest.register(schema).expect("registers");
        mounted(guest.as_ref(), None, None, &[]).expect("mounts");
        guest
    }

    struct RecordingGuests {
        inner: HostGuests,
        opened: Mutex<Vec<std::sync::Weak<RuntimeKernel>>>,
        hosts: Mutex<Vec<std::sync::Weak<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost>>>,
    }

    impl orbital_core::runtime::kernel::guest_hosting::GuestHosting for RecordingGuests {
        fn open(&self, integrations: GuestIntegrations, cwd: Option<&str>, env: &[(String, Option<String>)], program: bool) -> Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost> {
            let host = self.inner.open(integrations, cwd, env, program);
            self.opened.lock().push(Arc::downgrade(&host.kernel()));
            self.hosts.lock().push(Arc::downgrade(&host));
            host
        }

        fn read_program(&self, path: &str) -> Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>), orbital_core::effects::executor::SubstrateFailure> {
            self.inner.read_program(path)
        }
    }

    fn replying_host(options: &serde_json::Value) -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let program: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [
                { "name": "WorkOrbital", "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [{ "name": "Work", "linkedEntity": "Job", "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [
                          { "key": "START", "name": "Start", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }] },
                          { "key": "FINISH", "name": "Finish", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }] }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "START", "effects": [["emit", "FORWARD", { "key": "@payload.key" }]] },
                          { "from": "idle", "to": "idle", "event": "FINISH", "effects": [["emit", "ANSWERED", { "key": "@payload.key", "done": true }]] }] } }] },
                { "name": "HelperOrbital", "entity": { "name": "Help", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [{ "name": "Helper", "linkedEntity": "Help", "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "FORWARD", "name": "Forward", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }] }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "FORWARD", "effects": [] }] } }] },
                { "name": "AskOrbital", "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "event", "type": "string" }, { "name": "done", "type": "boolean", "default": false }, { "name": "failed", "type": "string" }] },
                  "traits": [{ "name": "Asker", "linkedEntity": "Ask", "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "GO", "name": "Go" }, { "key": "ANSWERED_OK", "name": "AnsweredOk" }, { "key": "FAILED", "name": "Failed" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", "WorkOrbital.Work.START", { "key": "k1" }, options, { "key": "wait", "emit": { "success": "ANSWERED_OK", "failure": "FAILED" } }]] },
                          { "from": "idle", "to": "idle", "event": "ANSWERED_OK", "effects": [
                              ["set", "@entity.done", ["object/get", "@payload.value.reply.payload", "done", false]],
                              ["set", "@entity.event", ["object/get", "@payload.value.reply", "event", "none"]]] },
                          { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failed", "@payload.error"]] }] } }] }
            ]
        }))
        .unwrap();
        runtime.register_schema(program).unwrap();
        runtime
    }

    fn args_of(items: &[serde_json::Value]) -> Vec<Value> {
        items.iter().map(|a| serde_json::from_value(a.clone()).unwrap()).collect()
    }

    /// Makes the waiting call, then answers it with FINISH when asked; the `reply` the call's route read, or its failure.
    fn wait_then_finish(reply: serde_json::Value, finish: bool) -> Result<serde_json::Value, String> {
        wait_then_finish_with(serde_json::json!({ "reply": reply }), finish)
    }

    fn wait_then_finish_with(options: serde_json::Value, finish: bool) -> Result<serde_json::Value, String> {
        let runtime = replying_host(&options);
        mount_session(&runtime, "tab");
        runtime.dispatch(Some("tab"), "Asker", "default", "GO", Value::Null).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        if finish {
            let payload = args_of(&[serde_json::json!({ "key": "k1" })]).remove(0);
            runtime.dispatch(Some("tab"), "Work", "default", "FINISH", payload).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab")).snapshot_trait("Asker", Some("default")).entity).unwrap();
            if let Some(failed) = entity["failed"].as_str().filter(|f| !f.is_empty()) {
                return Err(failed.to_string());
            }
            if let Some(event) = entity["event"].as_str().filter(|e| !e.is_empty()) {
                return Ok(serde_json::json!({ "reply": { "event": event, "payload": { "done": entity["done"] } } }));
            }
            assert!(std::time::Instant::now() < deadline, "the waiting call never settled: {entity}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_keyed_call_into_a_declared_input_is_answered_by_its_later_answer_never_by_a_request_it_forwards() {
        let answer = wait_then_finish(serde_json::json!({ "match": "key", "timeoutMs": 3000, "events": ["ANSWERED"] }), true).unwrap();
        assert_eq!(answer["reply"]["event"], "ANSWERED", "{answer}");
        assert_eq!(answer["reply"]["payload"]["done"], true, "{answer}");
    }

    #[test]
    fn an_event_request_into_an_input_is_answered_by_its_later_answer_too() {
        let options = serde_json::json!({ "orbital": "WorkOrbital", "targetTrait": "Work", "event": "START", "input": true, "reply": { "match": "key", "timeoutMs": 3000, "events": ["ANSWERED"] } });
        let answer = wait_then_finish_with(options, true).unwrap();
        assert_eq!(answer["reply"]["event"], "ANSWERED", "{answer}");
    }

    #[test]
    fn control_a_reply_that_names_its_events_is_answered_by_the_named_one() {
        let answer = wait_then_finish(serde_json::json!({ "match": "key", "timeoutMs": 3000, "events": ["FORWARD"] }), false).unwrap();
        assert_eq!(answer["reply"]["event"], "FORWARD", "{answer}");
    }

    #[test]
    fn edge_a_call_whose_answer_never_comes_fails_when_its_wait_ends() {
        let failed = wait_then_finish(serde_json::json!({ "match": "key", "timeoutMs": 400, "events": ["ANSWERED"] }), false).unwrap_err();
        assert!(failed.contains("no ANSWERED for key k1 within 400 ms"), "{failed}");
    }

    /// Opens `program` through the served host's `program/open` with `open` options, closes it with `program/close`, and
    /// answers the weak handles of every guest kernel opened, after the close settled.
    fn open_then_close(program: serde_json::Value, open: serde_json::Value) -> Vec<std::sync::Weak<RuntimeKernel>> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let recording = Arc::new(RecordingGuests { inner: HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }, opened: Mutex::default(), hosts: Mutex::default() });
        runtime.kernel.set_guest_hosting(recording.clone());
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "closed", "type": "boolean", "default": false }, { "name": "failures", "type": "array", "items": { "type": "string" }, "default": [] }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared", "program"] }], "fs": [{ "glob": "/**", "modes": ["read"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object" }] },
                        { "key": "OPENED", "name": "Opened" }, { "key": "CLOSE", "name": "Close" }, { "key": "CLOSED", "name": "Closed" }, { "key": "FAILED", "name": "Failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                        { "from": "idle", "to": "idle", "event": "CLOSE", "effects": [["program/close", "@entity.guest", { "emit": { "success": "CLOSED", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "CLOSED", "effects": [["set", "@entity.closed", true]] },
                        { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failures", ["array/concat", "@entity.failures", [["json/stringify", "@payload"]]]]] }]
                } }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let send = |event: &str, payload: serde_json::Value| {
            let args: Vec<Value> = [
                serde_json::json!(format!("Opener.Opener.{event}")),
                payload,
                serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": event, "clientId": "tab-g" }),
            ]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
            orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message).unwrap();
        };
        let wait_for = |field: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap();
                assert!(entity["failures"].as_array().is_none_or(|f| f.is_empty()), "{entity}");
                let done = match &entity[field] { serde_json::Value::String(s) => !s.is_empty(), serde_json::Value::Bool(b) => *b, _ => false };
                if done {
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "{field} never arrived: {entity}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        send("OPEN", serde_json::json!({ "program": program }));
        wait_for("guest");
        send("CLOSE", serde_json::json!({}));
        wait_for("closed");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let opened = recording.opened.lock().clone();
        opened
    }

    /// Opens a guest, has it ask one keyed file read, lets the answer land with nobody following the guest, and answers how many outcomes the guest's host holds for its opener.
    fn held_for_the_opener_after_a_late_answer(open: serde_json::Value) -> usize {
        let guest = serde_json::json!({
            "name": "Late", "typeContractVersion": 1, "osGrants": { "anchored": { "fs": [{ "anchor": "cwd", "glob": "Cargo.toml", "modes": ["read"] }] } },
            "orbitals": [{ "name": "Late",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "boolean", "default": false }] },
                "traits": [{ "name": "Asker", "linkedEntity": "Doc", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "ASK", "name": "Ask" }, { "key": "GOT", "name": "Got" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [["os/read-file", { "anchor": "cwd", "path": "Cargo.toml" }, { "key": "late", "emit": { "success": "GOT", "failure": "GOT" } }]] },
                        { "from": "idle", "to": "idle", "event": "GOT", "effects": [["set", "@entity.seen", true]] }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }] }] }]
        });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let recording = Arc::new(RecordingGuests { inner: HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }, opened: Mutex::default(), hosts: Mutex::default() });
        runtime.kernel.set_guest_hosting(recording.clone());
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{ "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "failed", "type": "string", "default": "" }, { "name": "open", "type": "boolean", "default": false }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "anchored": { "fs": [{ "anchor": "cwd", "glob": "Cargo.toml", "modes": ["read"] }] } },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "OPEN", "name": "Open" }, { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.open", true]] },
                        { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failed", "@payload.error"]] }] } }] }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut asked = false;
        loop {
            let opener = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
            assert!(opener["failed"].as_str().is_none_or(str::is_empty), "the open was refused: {opener}");
            let host = recording.hosts.lock().first().and_then(std::sync::Weak::upgrade);
            if let Some(host) = host {
                let kernel = host.kernel();
                if !asked && opener["open"] == true {
                    asked = true;
                    assert_eq!(host.tick_pass().unwrap().len(), 0, "the open leaves nothing for a later pass");
                    step_answered_later(host.as_ref(), "Asker", "ASK", Box::new(|stepped| assert!(stepped.is_ok(), "the ask ran")));
                }
                let row = serde_json::to_value(&kernel.program_turn().snapshot_trait("Asker", None).entity).unwrap();
                if row["seen"] == true && !kernel.owner_work_in_flight() {
                    return host.tick_pass().unwrap().len();
                }
            }
            assert!(std::time::Instant::now() < deadline, "the late answer never landed: {opener}, asked {asked}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    // G-CROSS-632: `client: false` says the guest's viewers follow its own stream, so its opener never reads what its
    // late answers moved and the host keeps none of it (EXEC-CONC-16).
    #[test]
    fn g_cross_632_a_guest_whose_viewers_are_its_own_holds_no_late_answer_for_its_opener() {
        assert_eq!(held_for_the_opener_after_a_late_answer(serde_json::json!({ "integrations": "live","split": true, "client": false, "declared": true })), 0);
    }

    #[test]
    fn control_a_guest_its_opener_paints_holds_a_late_answer_until_the_opener_reads_it() {
        assert_eq!(held_for_the_opener_after_a_late_answer(serde_json::json!({ "integrations": "live","declared": true })), 1, "one level, no split");
        assert_eq!(held_for_the_opener_after_a_late_answer(serde_json::json!({ "integrations": "live","split": true, "declared": true })), 1, "split, its client program handed to the opener");
    }

    /// A guest opened with `open`: `Wait`, a server session trait no page lists, arms a deadline when the page's request
    /// asks it, and tells `Box` once it passed. Answers the items that say so on the asker's stream and on that of another
    /// client on the same page.
    fn told_after_a_wait(open: serde_json::Value) -> (Vec<String>, Vec<String>) {
        let trait_of = |name: &str, extra: serde_json::Value, states: serde_json::Value, events: serde_json::Value, transitions: serde_json::Value| {
            let mut t = serde_json::json!({ "name": name, "linkedEntity": "Turn", "stateMachine": { "states": states, "events": events, "transitions": transitions } });
            t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            t
        };
        let guest = serde_json::json!({
            "name": "Waiting", "typeContractVersion": 1,
            "orbitals": [{ "name": "Chat",
                "entity": { "name": "Turn", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "deadline", "type": "instant", "nullable": true }] },
                "traits": [
                    trait_of("Box", serde_json::json!({ "dispatch": "client", "listens": [{ "event": "FAILED_AT_LAST", "triggers": "SHOW", "source": { "kind": "any" } }] }),
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "INIT", "name": "INIT" }, { "key": "SHOW", "name": "SHOW" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }, { "from": "idle", "to": "idle", "event": "SHOW", "effects": [] }])),
                    trait_of("Wait", serde_json::json!({ "emits": [{ "event": "FAILED_AT_LAST", "scope": "external" }],
                            "ticks": [{ "name": "check", "at": "@entity.deadline", "appliesTo": ["waiting"], "runsInBackground": true, "effects": [["emit", "DUE", {}]] }] }),
                        serde_json::json!([{ "name": "idle", "isInitial": true }, { "name": "waiting" }]),
                        serde_json::json!([{ "key": "INIT", "name": "INIT" }, { "key": "ASK", "name": "ASK", "input": true }, { "key": "DUE", "name": "DUE" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "waiting", "event": "ASK", "effects": [["set", "@entity.deadline", ["time/add", "@now", 60, "ms"]]] },
                            { "from": "waiting", "to": "idle", "event": "DUE", "effects": [["set", "@entity.deadline", null], ["emit", "FAILED_AT_LAST", {}]] }]))
                ],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Box" }] }, { "name": "Other", "path": "/other", "traits": [{ "ref": "Wait" }] }] }]
        });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let recording = Arc::new(RecordingGuests { inner: HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }, opened: Mutex::default(), hosts: Mutex::default() });
        runtime.kernel.set_guest_hosting(recording.clone());
        let request = |options: serde_json::Value, next: &str| {
            let mut all = serde_json::json!({ "guest": "@entity.guest", "wire": true, "client": true, "orbital": "Chat", "clientId": "tab-g", "emit": { "success": next, "failure": "FAILED" } });
            all.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            serde_json::json!(["program/dispatch", "", {}, all])
        };
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{ "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "failed", "type": "string", "default": "" }, { "name": "stage", "type": "string", "default": "" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "OPEN", "name": "Open" }, { "key": "OPENED", "name": "Opened" }, { "key": "OTHER", "name": "Other" }, { "key": "MOUNTED", "name": "Mounted" }, { "key": "ASK", "name": "Ask" }, { "key": "ASKED", "name": "Asked" }, { "key": "FAILED", "name": "Failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], request(serde_json::json!({ "guest": "@payload.value.guest", "event": "INIT", "route": "/", "mount": [{ "trait": "Box", "event": "INIT" }] }), "OTHER")] },
                        { "from": "idle", "to": "idle", "event": "OTHER", "effects": [request(serde_json::json!({ "clientId": "tab-other", "event": "INIT", "route": "/", "mount": [{ "trait": "Box", "event": "INIT" }] }), "MOUNTED")] },
                        { "from": "idle", "to": "idle", "event": "MOUNTED", "effects": [["set", "@entity.stage", "mounted"]] },
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [request(serde_json::json!({ "targetTrait": "Wait", "event": "ASK" }), "ASKED")] },
                        { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["set", "@entity.stage", "asked"]] },
                        { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failed", ["json/stringify", "@payload"]]] }] } }] }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let reach = |stage: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let opener = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
                assert!(opener["failed"].as_str().is_none_or(str::is_empty), "refused before {stage}: {opener}");
                if opener["stage"] == stage {
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "never {stage}: {opener}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        reach("mounted");
        let hosted = recording.opened.lock().first().and_then(std::sync::Weak::upgrade).expect("the guest is hosted");
        let mut streams = ["tab-g", "tab-other"].map(|client| (hosted.open_live_stream(client, None).expect("the guest's own stream opens"), Vec::new()));
        runtime.dispatch(Some("tab-g"), "Opener", "default", "ASK", serde_json::from_value(serde_json::json!({})).unwrap()).unwrap();
        reach("asked");
        let started = std::time::Instant::now();
        let mut stepped = None;
        // Read on for a while after the step: a second copy would come right behind the first.
        while stepped.is_none_or(|at: std::time::Instant| at.elapsed() < std::time::Duration::from_millis(300)) {
            assert!(started.elapsed() < std::time::Duration::from_secs(10), "the wait never passed");
            for (stream, told) in &mut streams {
                while let Some(frame) = stream.next(&hosted).expect("the items are judged") {
                    told.extend(Some(serde_json::to_string(&frame.item).unwrap()).filter(|item| item.contains("FAILED_AT_LAST")));
                }
            }
            if stepped.is_none() && hosted.host_turn(Some("tab-g")).snapshot_trait("Wait", None).state == "idle" {
                stepped = Some(std::time::Instant::now());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let [(_, asker), (_, other)] = streams;
        (asker, other)
    }

    #[test]
    fn a_hosted_apps_step_after_a_wait_reaches_the_page_that_asked() {
        let (asker, other) = told_after_a_wait(serde_json::json!({ "integrations": "live", "split": true, "client": false, "declared": true }));
        assert_eq!(asker.len(), 1, "the asker's page is told once: {asker:?}");
        assert!(other.is_empty(), "another client heard an answer that is not its own: {other:?}");
    }

    fn freeable_guest_program() -> serde_json::Value {
        serde_json::to_value(freeable_guest_schema()).unwrap()
    }

    #[test]
    fn a_split_guest_closed_through_program_close_frees_its_kernel() {
        let opened = open_then_close(freeable_guest_program(), serde_json::json!({ "split": true, "declared": true, "integrations": "live" }));
        assert_eq!(opened.len(), 1, "one guest was hosted");
        assert!(opened.iter().all(|k| k.upgrade().is_none()), "a closed guest's kernel must be freed; strong refs left: {:?}", opened.iter().map(std::sync::Weak::strong_count).collect::<Vec<_>>());
    }

    #[test]
    fn a_guest_host_still_held_keeps_its_kernel() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let hosting = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        let guest = hosting.open(GuestIntegrations::Live, None, &[], false);
        guest.register(freeable_guest_schema()).expect("registers");
        let kernel = Arc::downgrade(&guest.kernel());
        assert!(kernel.upgrade().is_some(), "control: a guest host still held keeps its kernel");
        drop(guest);
    }

    /// A hosted guest whose `PRESENT` starts nothing and whose later `FINISH` emits `BOUND { requestId }`; the opener presents
    /// with `present_options` (the dispatch options besides `guest`), then finishes, closes the guest or does nothing, and
    /// answers its row.
    fn reply_guest(present_payload: serde_json::Value, present_options: serde_json::Value, then: Then) -> serde_json::Value {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = serde_json::json!({
            "name": "BindGuest", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Binds",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Binder", "linkedEntity": "Doc",
                    "emits": [{ "event": "BOUND", "payloadSchema": [{ "name": "requestId", "type": "number", "required": true }] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "PRESENT", "name": "Present" }, { "key": "FINISH", "name": "Finish", "payloadSchema": [{ "name": "requestId", "type": "number", "required": true }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "PRESENT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "FINISH", "effects": [["emit", "BOUND", { "requestId": "@payload.requestId" }]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Binder" }] }]
            }]
        });
        let mut options = serde_json::json!({ "guest": "@payload.value.guest" });
        if let (Some(into), Some(extra)) = (options.as_object_mut(), present_options.as_object()) {
            into.extend(extra.clone());
        }
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "reply", "type": "string" }, { "name": "failed", "type": "string" }, { "name": "closed", "type": "string" }, { "name": "closeFailed", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] },
                            { "key": "OPENED", "name": "Opened" }, { "key": "ANSWERED", "name": "Answered" }, { "key": "FAILED", "name": "Failed" },
                            { "key": "FIN", "name": "Fin", "payloadSchema": [{ "name": "n", "type": "number", "required": true }] }, { "key": "FINISHED", "name": "Finished" },
                            { "key": "CLOSE", "name": "Close" }, { "key": "CLOSED", "name": "Closed" }, { "key": "CLOSE_FAILED", "name": "CloseFailed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [
                                ["set", "@entity.guest", "@payload.value.guest"],
                                ["program/dispatch", "Binds.Binder.PRESENT", present_payload, options, { "key": "present", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "FIN", "effects": [["program/dispatch", "Binds.Binder.FINISH", { "requestId": "@payload.n" }, { "guest": "@entity.guest" }, { "key": "finish", "emit": { "success": "FINISHED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "FINISHED", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "CLOSE", "effects": [["program/close", "@entity.guest", { "emit": { "success": "CLOSED", "failure": "CLOSE_FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "CLOSED", "effects": [["set", "@entity.closed", "yes"]] },
                            { "from": "idle", "to": "idle", "event": "CLOSE_FAILED", "effects": [["set", "@entity.closeFailed", ["json/stringify", "@payload"]]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "guard": ["!=", ["object/get", "@payload.value", "reply", null], null], "effects": [["set", "@entity.reply", ["object/get", "@payload.value.reply", "event", "none"]]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "guard": ["=", ["object/get", "@payload.value", "reply", null], null], "effects": [["set", "@entity.reply", "unawaited"]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failed", ["json/stringify", "@payload"]]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let snapshot = || serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        let settled = |e: &serde_json::Value| e["reply"].is_string() || e["failed"].as_str().is_some_and(|f| !f.is_empty());
        std::thread::sleep(std::time::Duration::from_millis(200));
        match then {
            Then::Nothing => {}
            Then::Finish(n) => {
                runtime.dispatch(Some("tab-g"), "Opener", "default", "FIN", serde_json::from_value(serde_json::json!({ "n": n })).unwrap()).unwrap();
            }
            Then::Close => {
                runtime.dispatch(Some("tab-g"), "Opener", "default", "CLOSE", Value::Null).unwrap();
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let entity = snapshot();
            if settled(&entity) || std::time::Instant::now() > deadline {
                return entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn expiring_guest(expiry: Option<std::time::Duration>) -> Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost> {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let guest = HostGuests { substrate: None, unconnected_session_expiry: expiry, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }.open(GuestIntegrations::Live, None, &[], false);
        // The guest's kernel keeps its own clock, which wakes at the quiet session's expiry (EXEC-DIST-9).
        guest.kernel().keep_guest_clock(Arc::new(|_due: Vec<orbital_core::TickRef>| {}));
        drop(guest.kernel().program_turn().admit_request(Some("tab-a"), true, false).expect("a mount sets a fresh session up"));
        std::thread::sleep(std::time::Duration::from_millis(60));
        guest
    }

    /// A guest this host opens frees its stream-less sessions on the expiry its opener declared (EXEC-DIST-9).
    #[test]
    fn a_guest_frees_a_stream_less_session_past_its_openers_declared_expiry() {
        let guest = expiring_guest(Some(std::time::Duration::from_millis(30)));
        assert!(guest.kernel().program_turn().admit_request(Some("tab-a"), false, false).is_err(), "the expired session still admits a request");
    }

    #[test]
    fn control_a_guest_whose_opener_declared_no_expiry_keeps_the_session() {
        let guest = expiring_guest(None);
        assert!(guest.kernel().program_turn().admit_request(Some("tab-a"), false, false).is_ok());
    }

    /// A guest whose program declares the credentials `HOME` and `ORB_GUEST_ONLY_CREDENTIAL`.
    fn guest_opened_with_env(env: &[(String, Option<String>)]) -> Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost> {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let guest = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }.open(GuestIntegrations::Live, None, env, false);
        let asks = |name: &str| serde_json::json!(["credential-status", { "credential": name, "scope": "app" }, { "emit": { "success": "DONE", "failure": "DONE" } }]);
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Declaring", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Declaring",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Asks", "linkedEntity": "Doc", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "ASK", "name": "Ask" }, { "key": "DONE", "name": "Done" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [asks("HOME"), asks("ORB_GUEST_ONLY_CREDENTIAL")] },
                        { "from": "idle", "to": "idle", "event": "DONE" }
                    ]
                } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Asks" }] }]
            }]
        }))
        .unwrap();
        guest.register(schema).unwrap();
        guest
    }

    #[test]
    fn a_guest_is_never_handed_an_environment_name_its_program_does_not_declare() {
        let guest = guest_opened_with_env(&[("ORB_UNDECLARED_CREDENTIAL".to_string(), Some("leak".to_string()))]);
        assert_eq!(guest.environment_of("ORB_UNDECLARED_CREDENTIAL").as_deref(), Some("leak"));
        assert_eq!(guest.credential_of("ORB_UNDECLARED_CREDENTIAL").unwrap(), None);
    }

    fn guest_budget(role: KernelRole) -> u64 {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let config = HostConfig { role, ..HostConfig::default() };
        let host = Host::with_config(Arc::new(super::super::store::DriverAdapter::memory()), config);
        assert_eq!(host.kernel().config().step_budget(), role.step_budget(), "the host's kernel runs under its role's budget");
        let guests = HostGuests { substrate: None, unconnected_session_expiry: None, role, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        guests.open(GuestIntegrations::Live, None, &[], false).kernel().config().step_budget()
    }

    #[test]
    fn a_guest_of_a_served_host_runs_under_the_served_budget() {
        let served = orbital_core::runtime::config::SERVED_STEP_BUDGET;
        assert_eq!(guest_budget(KernelRole::Served), served);
    }

    #[test]
    fn control_a_guest_of_a_command_line_host_runs_under_the_command_line_budget() {
        let command_line = orbital_core::runtime::config::COMMAND_LINE_STEP_BUDGET;
        assert_eq!(HostConfig::default().role, KernelRole::CommandLine);
        assert_eq!(guest_budget(KernelRole::CommandLine), command_line);
    }

    #[test]
    fn the_rust_server_states_the_scheduler_threads_it_runs_on() {
        let host = Host::with_config(Arc::new(super::super::store::DriverAdapter::memory()), HostConfig::default());
        assert_eq!(host.kernel().config().scheduler, orbital_core::runtime::config::HostScheduler::Threads);
    }

    #[test]
    fn a_split_hosts_kernel_is_told_the_other_half_runs_elsewhere() {
        let config = HostConfig { halves: ProgramHalves::Split, ..HostConfig::default() };
        let host = Host::with_config(Arc::new(super::super::store::DriverAdapter::memory()), config);
        assert_eq!(host.kernel().config().halves, ProgramHalves::Split);
    }

    /// A guest's credentials are the env it was opened with over the host's, the one environment its `os/getenv` reads
    /// (EXEC-CONC-7): a name the host also holds answers the guest's value, so an app never signs with its host's secret.
    #[test]
    fn a_guest_credential_reads_the_env_it_was_opened_with_over_the_hosts() {
        let host_home = std::env::var("HOME").expect("the test process holds HOME");
        let guest = guest_opened_with_env(&[
            ("HOME".to_string(), Some("guest-home".to_string())),
            ("ORB_GUEST_ONLY_CREDENTIAL".to_string(), Some("guest-only".to_string())),
        ]);
        assert_ne!(host_home, "guest-home");
        assert_eq!(guest.credential_of("HOME").unwrap().as_deref(), Some("guest-home"), "the host's HOME shadowed the guest's");
        assert_eq!(guest.credential_of("ORB_GUEST_ONLY_CREDENTIAL").unwrap().as_deref(), Some("guest-only"));
        assert_eq!(guest.credential_of("HOME").unwrap(), guest.environment_of("HOME"));
    }

    #[test]
    fn edge_a_guest_opened_with_a_name_unset_holds_no_credential_by_it() {
        let guest = guest_opened_with_env(&[("HOME".to_string(), None)]);
        assert_eq!(guest.credential_of("HOME").unwrap(), None);
        assert_eq!(guest.environment_of("HOME"), None);
    }

    #[test]
    fn c64_a_guest_reads_no_process_env_credential() {
        assert!(std::env::var("HOME").is_ok(), "the test process holds HOME");
        let guest = guest_opened_with_env(&[]);
        assert_eq!(guest.credential_of("HOME").unwrap(), None);
        assert_eq!(guest.environment_of("HOME"), None);
    }

    /// A guest opened by a program holding the env grant `PATH`, passing it `grants`: whether it declares and holds `PATH`.
    fn guest_declared_path(grants: serde_json::Value) -> serde_json::Value {
        let open = serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "grants": grants });
        guest_read_opened(guest_with_secrets_and_a_refused_read(), serde_json::json!(["spawn", "declared"]), serde_json::json!(["PATH"]), open, serde_json::json!({ "credentials": "PATH" }))
    }

    #[test]
    fn a_guest_declaring_a_name_its_opener_did_not_grant_is_given_no_value() {
        let seen = guest_declared_path(serde_json::json!({}));
        assert_eq!(seen["credentials"]["name"], "PATH", "{seen}");
        assert_eq!(seen["credentials"]["value"], serde_json::Value::Null, "{seen}");
    }

    #[test]
    fn control_a_guest_is_given_the_value_of_a_name_its_opener_grants() {
        let seen = guest_declared_path(serde_json::json!({ "env": ["PATH"] }));
        assert_eq!(seen["credentials"]["value"], std::env::var("PATH").unwrap().as_str(), "{seen}");
    }

    #[test]
    fn control_a_host_program_is_handed_its_declared_names_from_its_environment() {
        use orbital_core::runtime::secret_source::SecretSource;
        let host = Host::new(Arc::new(DriverAdapter::memory()));
        host.register_schema(serde_json::from_value(guest_with_secrets_and_a_refused_read()).unwrap()).unwrap();
        assert_eq!(host.credentials().secret_of("PATH", None).unwrap(), std::env::var("PATH").ok());
    }

    const OPERATOR_STORE_CHILD: &str = "ORB_T_OPERATOR_STORE_CHILD";

    /// The master key and store file are process settings, so the body runs in a process of its own.
    #[test]
    fn a_guest_never_reads_the_operators_credential_store() {
        if std::env::var(OPERATOR_STORE_CHILD).is_err() {
            let file = std::env::temp_dir().join(format!("orb-t-operator-store-{}.json", std::process::id()));
            let name = std::thread::current().name().unwrap().to_string();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact"])
                .env(OPERATOR_STORE_CHILD, "1")
                .env("ALMADAR_CREDENTIAL_MASTER_KEY", "11".repeat(32))
                .env("ALMADAR_CREDENTIALS_FILE", &file)
                .status()
                .unwrap();
            let _ = std::fs::remove_file(&file);
            assert!(status.success(), "the child process failed");
            return;
        }
        use orbital_core::runtime::credential_store::{EncryptedCredentialStore, FileCredentialRows};
        use orbital_core::runtime::secret_source::SecretSource;
        EncryptedCredentialStore::from_env(Arc::new(FileCredentialRows::from_env()))
            .unwrap()
            .set("orb-test", "ORB_GUEST_ONLY_CREDENTIAL", "operator-secret", None)
            .unwrap();
        let host = Host::new(Arc::new(DriverAdapter::memory()));
        assert_eq!(host.credentials().secret_of("ORB_GUEST_ONLY_CREDENTIAL", None).unwrap().as_deref(), Some("operator-secret"), "control: the host reads its store");
        let guest = guest_opened_with_env(&[]);
        assert_eq!(guest.credential_of("ORB_GUEST_ONLY_CREDENTIAL").unwrap(), None);
    }

    const BROKEN_STORE_CHILD: &str = "ORB_T_BROKEN_STORE_CHILD";

    /// The master key and store file are process settings, so the body runs in a process of its own. The store file is
    /// a directory: it cannot be read.
    #[test]
    fn c64_a_store_that_cannot_open_answers_no_env_value() {
        if std::env::var(BROKEN_STORE_CHILD).is_err() {
            let name = std::thread::current().name().unwrap().to_string();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact"])
                .env(BROKEN_STORE_CHILD, "1")
                .env("ALMADAR_CREDENTIAL_MASTER_KEY", "11".repeat(32))
                .env("ALMADAR_CREDENTIALS_FILE", std::env::temp_dir())
                .status()
                .unwrap();
            assert!(status.success(), "the child process failed");
            return;
        }
        use orbital_core::runtime::secret_source::SecretSource;
        let host = Host::new(Arc::new(DriverAdapter::memory()));
        let refused = host.register_schema(serde_json::from_value(guest_with_secrets_and_a_refused_read()).unwrap());
        assert!(refused.is_err_and(|error| error.to_string().contains("credential store")), "a host whose store cannot open boots no program");
        assert_eq!(host.credentials().secret_of("PATH", None).unwrap(), None);
    }

    fn guest_with_a_detached_child() -> (Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost>, i32) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let guest = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }.open(GuestIntegrations::Live, None, &[], false);
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Spawner", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Spawner",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "pid", "type": "number" }, { "name": "failed", "type": "string" }] },
                "osGrants": { "exec": ["/bin/sleep"] },
                "traits": [{
                    "name": "Spawn", "linkedEntity": "Job",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "GO", "name": "Go" }, { "key": "SPAWNED", "name": "Spawned" }, { "key": "BAD", "name": "Bad" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["os/spawn", "/bin/sleep", ["30"], { "stdin": "null", "stdout": "null", "stderr": "null", "detached": true }, { "emit": { "success": "SPAWNED", "failure": "BAD" } }]] },
                            { "from": "idle", "to": "idle", "event": "SPAWNED", "effects": [["set", "@entity.pid", "@payload.value.pid"]] },
                            { "from": "idle", "to": "idle", "event": "BAD", "effects": [["set", "@entity.failed", "@payload.error"]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        guest.register(schema).unwrap();
        dispatched(guest.as_ref(), "Spawn", None, "GO", Value::Null).unwrap();
        let entity = serde_json::to_value(&guest.kernel().program_turn().snapshot_trait("Spawn", None).entity).unwrap();
        let pid = entity["pid"].as_f64().unwrap_or_else(|| panic!("the guest spawned no child: {entity}")) as i32;
        (guest, pid)
    }

    #[cfg(unix)]
    fn process_runs(pid: i32) -> bool {
        std::process::Command::new("/bin/kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_guest_kills_the_detached_child_it_spawned() {
        let (guest, pid) = guest_with_a_detached_child();
        drop(guest);
        assert!(!process_runs(pid), "the detached child {pid} outlived its closed guest");
    }

    #[cfg(unix)]
    #[test]
    fn control_an_open_guests_detached_child_keeps_running() {
        let (guest, pid) = guest_with_a_detached_child();
        assert!(process_runs(pid), "the detached child {pid} is not running while its guest is open");
        drop(guest);
    }

    #[test]
    fn a_guest_dispatch_waiting_on_a_reply_answers_when_a_later_dispatch_emits_it_for_the_same_request() {
        let entity = reply_guest(serde_json::json!({ "requestId": 7 }), serde_json::json!({ "reply": { "events": ["BOUND"], "match": "requestId", "timeoutMs": 3000 } }), Then::Finish(7));
        assert_eq!(entity["reply"], "BOUND", "the later BOUND for request 7 answered the presentation: {entity}");
    }

    #[test]
    fn control_a_reply_for_another_request_does_not_answer_and_the_wait_fails_at_its_timeout() {
        let entity = reply_guest(serde_json::json!({ "requestId": 7 }), serde_json::json!({ "reply": { "events": ["BOUND"], "match": "requestId", "timeoutMs": 600 } }), Then::Finish(8));
        assert!(entity["reply"].is_null(), "BOUND for request 8 is not the reply to request 7: {entity}");
        assert!(entity["failed"].as_str().unwrap_or_default().contains("no BOUND"), "the wait ends at its timeout and says so: {entity}");
    }

    #[test]
    fn edge_a_reply_wait_whose_payload_lacks_the_match_field_is_refused() {
        let entity = reply_guest(serde_json::json!({}), serde_json::json!({ "reply": { "events": ["BOUND"], "match": "requestId", "timeoutMs": 3000 } }), Then::Nothing);
        assert!(entity["failed"].as_str().unwrap_or_default().contains("requestId"), "{entity}");
    }

    /// EXEC-CONC-7 (waits survey D8): a dispatch awaiting a guest's reply fails naming the guest's end once the guest is
    /// closed, within `reply_guest`'s 5 s bound and long before its 30 s `timeoutMs`.
    #[test]
    fn a_reply_wait_on_a_guest_closed_meanwhile_fails_naming_the_guests_end() {
        let entity = reply_guest(serde_json::json!({ "requestId": 7 }), serde_json::json!({ "reply": { "events": ["BOUND"], "match": "requestId", "timeoutMs": 30000 } }), Then::Close);
        assert_eq!(entity["closed"], "yes", "the guest did not close: {entity}");
        let failed = entity["failed"].as_str().unwrap_or_default();
        assert!(failed.contains("closed") && !failed.contains("no BOUND"), "the wait did not fail naming the guest's end: {entity}");
    }

    /// Control: the same guest closed with no reply awaited closes, and the presentation was answered.
    #[test]
    fn control_a_guest_with_no_reply_awaited_closes() {
        let entity = reply_guest(serde_json::json!({ "requestId": 7 }), serde_json::json!({}), Then::Close);
        assert_eq!(entity["closed"], "yes", "{entity}");
        assert_eq!(entity["reply"], "unawaited", "{entity}");
    }

    /// A guest program whose `boot` singleton `Sender` sends `TOUCH` per key to the keyed row `Line`; a row touched again
    /// goes on to `again`.
    fn keyed_guest_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({ "name": "guest-dispatches", "typeContractVersion": 1, "orbitals": [
            { "name": "Back",
              "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [
                  { "name": "Sender", "linkedEntity": "Job",
                    "emits": [{ "event": "TOUCH", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "SEND_TOUCH", "effects": [["emit", "TOUCH", { "key": "@payload.key" }]] }] } },
                  { "name": "Line", "linkedEntity": "Job",
                    "listens": [{ "event": "TOUCH", "triggers": "TOUCH", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "touched" }, { "name": "again" }], "transitions": [
                        { "from": "idle", "to": "touched", "event": "TOUCH" },
                        { "from": "touched", "to": "again", "event": "TOUCH" }] } }],
              "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Sender" }, { "ref": "Line" }] }] }
        ] }))
        .unwrap()
    }

    fn key_payload(key: &str) -> Value {
        serde_json::from_value(serde_json::json!({ "key": key })).unwrap()
    }

    fn executed_steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
        outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
    }

    /// `event` to `trait_name` on `row` of `guest`, handed to its host by a thread of its own as `run_session` hands a keyed
    /// `program/dispatch { guest }` on the host's worker.
    fn guest_dispatch_on_a_worker(guest: &Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost>, trait_name: &str, row: Option<&str>, event: &str, key: &str) -> DispatchOutcomes {
        let (guest, trait_name, row, event, payload) = (Arc::clone(guest), trait_name.to_string(), row.map(str::to_string), event.to_string(), key_payload(key));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(dispatched(guest.as_ref(), &trait_name, row.as_deref(), &event, payload));
        });
        rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the guest's dispatch ended").expect("the guest's dispatch succeeded")
    }

    /// `event` posted through the kernel's door and waited for.
    fn posted(kernel: &RuntimeKernel, trait_name: &str, row: Option<&str>, event: &str, payload: Value) -> DispatchOutcomes {
        let start = orbital_core::runtime::kernel::viewer_dispatch::event_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, None, None, None);
        let dispatch = orbital_core::runtime::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start);
        let dispatch = match row {
            Some(row) => dispatch.addressed_to(trait_name, row),
            None => dispatch,
        };
        kernel.program_turn().post_dispatch(dispatch, orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer).wait().unwrap()
    }

    struct RowAnswers(Arc<orbital_core::runtime::entity_source::InMemoryEntityCache>);

    impl orbital_core::runtime::os_host::completion::CompletionAnswerer for RowAnswers {
        fn answer(&self, _: &orbital_core::runtime::kernel::Answering, request: &IoRequest) -> orbital_core::runtime::resumable::IoAnswer {
            orbital_core::runtime::resumable::BlockingHost { source: self.0.as_ref(), service: None, substrate: None }.answer(request)
        }

        fn start_later(&self, _: &RuntimeKernel, ask: &orbital_core::runtime::kernel::Answering, request: &IoRequest, done: orbital_core::runtime::resumable::LaterDone) {
            done(self.answer(ask, request));
        }
    }

    /// The same two dispatches on a kernel no host serves owners for: each run in place.
    fn keyed_guest_unserved() -> Vec<Vec<(String, String, String)>> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(orbital_core::runtime::entity_source::InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(orbital_core::runtime::config::HostScheduler::CallingThread));
        kernel.register_schema(keyed_guest_program()).unwrap();
        vec![
            executed_steps(&posted(&kernel, "Sender", None, "SEND_TOUCH", key_payload("g1"))),
            executed_steps(&posted(&kernel, "Line", Some("g1"), "TOUCH", key_payload("g1"))),
        ]
    }

    fn opened_keyed_guest() -> (Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost>, Arc<RuntimeKernel>) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let guest = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() }.open(GuestIntegrations::Live, None, &[], false);
        guest.register(keyed_guest_program()).unwrap();
        let kernel = guest.kernel();
        let _ = kernel.start_owners();
        (guest, kernel)
    }

    // P-058 L8b, the box's shape (project-friday-m1-2, a guest the central host opens): the opener's keyed
    // `program/dispatch { guest }` runs on the host's worker (`run_session`), which hands it to the guest's host. It is a
    // message to the guest's program mailbox: the singleton's step calls the keyed row's kernel and parks, a direct
    // delivery to a keyed row is that row's call, no worker thread steps a row in place, and
    // both end as the same dispatches on a kernel with no owners, in order.
    #[test]
    fn a_keyed_guest_dispatch_from_the_hosts_worker_is_a_message_to_the_guests_program_mailbox() {
        let (guest, kernel) = opened_keyed_guest();
        let first = guest_dispatch_on_a_worker(&guest, "Sender", None, "SEND_TOUCH", "g1");
        let second = guest_dispatch_on_a_worker(&guest, "Line", Some("g1"), "TOUCH", "g1");
        assert_eq!(kernel.program_turn().get_state("Line", Some("g1")).map(|s| s.current_state).unwrap_or_default(), "again");
        assert_eq!(vec![executed_steps(&first), executed_steps(&second)], keyed_guest_unserved(), "the guest's messages differ from the same dispatches in place");
    }

    /// `kernel/step`'s isolated step of `trait_name` on `row` of `guest`, taken by a thread of its own.
    fn guest_step_on_a_worker(guest: &Arc<dyn orbital_core::runtime::kernel::guest_hosting::GuestHost>, trait_name: &str, row: Option<&str>, event: &str, key: &str) -> DispatchOutcomes {
        let (guest, trait_name, row, event, payload) = (Arc::clone(guest), trait_name.to_string(), row.map(str::to_string), event.to_string(), key_payload(key));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(stepped(guest.as_ref(), &trait_name, row.as_deref(), &event, payload, None));
        });
        rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the guest's step ended").expect("the guest's step succeeded")
    }

    /// The same isolated steps on a kernel no host serves owners for.
    fn keyed_guest_steps_unserved() -> Vec<Vec<(String, String, String)>> {
        use orbital_core::runtime::os_host::completion::OsCompletionSink as _;
        let rows = Arc::new(orbital_core::runtime::entity_source::InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::clone(&rows) as Arc<dyn EntitySource>, KernelConfig::new(orbital_core::runtime::config::HostScheduler::CallingThread));
        kernel.register_schema(keyed_guest_program()).unwrap();
        // A bare kernel asks its host for the rows its steps read: answered from the same store on the calling thread.
        let done = Arc::new(|_: &_, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, orbital_core::runtime::resumable::DispatchError>| {});
        let sink = Arc::new(orbital_core::runtime::os_host::completion::KernelCompletionSink::new(Arc::clone(&kernel), Arc::new(RowAnswers(Arc::clone(&rows))), done));
        Arc::clone(&sink).attached();
        let step = |trait_name: &str, row: Option<&str>, event: &str| {
            let start = orbital_core::runtime::kernel::viewer_dispatch::isolated_step_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), key_payload("g1"), None, None);
            let dispatch = orbital_core::runtime::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start);
            executed_steps(&kernel.program_turn().post_dispatch(dispatch, orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer).wait().unwrap())
        };
        vec![step("Sender", None, "SEND_TOUCH"), step("Line", Some("g1"), "TOUCH")]
    }

    // P-058: a guest's isolated step (`kernel/step`) taken by its host's worker is the guest's program mailbox's message,
    // as its dispatch is: its step of a keyed row is a call, no worker steps its state in place,
    // and both steps end as on a kernel with no owners.
    #[test]
    fn a_guest_step_from_the_hosts_worker_is_a_message_to_the_guests_program_mailbox() {
        let (guest, _kernel) = opened_keyed_guest();
        let first = guest_step_on_a_worker(&guest, "Sender", None, "SEND_TOUCH", "g1");
        let second = guest_step_on_a_worker(&guest, "Line", Some("g1"), "TOUCH", "g1");
        assert_eq!(vec![executed_steps(&first), executed_steps(&second)], keyed_guest_steps_unserved());
    }


    fn live_options(pairs: serde_json::Value) -> Value {
        serde_json::from_value(pairs).unwrap()
    }

    fn poll_item(source: &mut orbital_core::runtime::native_host::SubstrateSource) -> Option<serde_json::Value> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match source() {
                orbital_core::runtime::os_host::completion::StreamPoll::Item(item) => return Some(serde_json::to_value(item).unwrap()),
                orbital_core::runtime::os_host::completion::StreamPoll::Waiting if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(10)),
                _ => return None,
            }
        }
    }

    /// A host whose program declares the traits the live call messages are stamped with.
    fn talking_host() -> Arc<Host> {
        let talker = |name: &str| serde_json::json!({ "name": name, "linkedEntity": "Talk", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } });
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema = serde_json::from_value(serde_json::json!({
            "name": "Talking",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Talking",
                "entity": { "name": "Talk", "persistence": "runtime", "read_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [talker("Conversation"), talker("Opener")],
                "pages": []
            }]
        }))
        .expect("the program parses");
        host.register_schema(schema).unwrap();
        host
    }

    #[test]
    fn a_guest_hosts_live_stream_for_a_viewer_carries_that_viewers_items_and_not_another_viewers() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = talking_host();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let Value::Object(options) = live_options(serde_json::json!({ "clientId": "c1" })) else { panic!("options") };
        let mut source = guest.live_source(&options).expect("a guest host streams its viewers' items");
        host.broadcast_live(LiveBroadcastItem::call_message("OTHER_TAB".to_string(), Value::Null, "Conversation".to_string(), Some("c2".to_string())));
        host.broadcast_live(LiveBroadcastItem::call_message("REPLIED".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        let item = poll_item(&mut source).expect("the viewer's item arrives");
        assert_eq!(item["event"], "REPLIED", "control: another viewer's item is not this viewer's: {item}");
    }

    #[test]
    fn g_cross_853_an_item_made_while_a_viewers_stream_is_closed_arrives_on_the_stream_reopened_after_its_last_frame() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = talking_host();
        let _session_lives = host.kernel.open_session_stream("c1");
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let Value::Object(options) = live_options(serde_json::json!({ "clientId": "c1" })) else { panic!("options") };
        let mut source = guest.live_source(&options).expect("a stream");
        host.broadcast_live(LiveBroadcastItem::call_message("FIRST".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        let first = poll_item(&mut source).expect("the open stream carries it");
        let id = first["id"].as_str().expect("a frame carries its id").to_string();
        drop(source);
        host.broadcast_live(LiveBroadcastItem::call_message("MISSED".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        host.broadcast_live(LiveBroadcastItem::call_message("OTHER_TAB".to_string(), Value::Null, "Conversation".to_string(), Some("c2".to_string())));
        let Value::Object(resumed) = live_options(serde_json::json!({ "clientId": "c1", "since": id })) else { panic!("options") };
        let mut again = guest.live_source(&resumed).expect("a stream");
        let missed = poll_item(&mut again).expect("the item made while the stream was closed arrives");
        assert_eq!(missed["event"], "MISSED", "{missed}");
        assert_ne!(missed["id"], first["id"]);
        host.broadcast_live(LiveBroadcastItem::call_message("LATER".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        assert_eq!(poll_item(&mut again).map(|i| i["event"].clone()), Some(serde_json::json!("LATER")), "control: the first frame is not sent again and another viewer's item never is");
    }

    /// EXEC-DIST-9: a viewer's frames are its session's; once the session ended with its last stream, an item made in the
    /// gap is not held for it by the host, and the stream reopened after the session's last frame starts empty.
    #[test]
    fn control_an_item_made_after_a_viewers_session_ended_is_not_held_for_the_reopened_stream() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = talking_host();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let Value::Object(options) = live_options(serde_json::json!({ "clientId": "c1" })) else { panic!("options") };
        let mut source = guest.live_source(&options).expect("a stream");
        host.broadcast_live(LiveBroadcastItem::call_message("FIRST".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        let id = poll_item(&mut source).expect("the open stream carries it")["id"].as_str().expect("an id").to_string();
        drop(source);
        owner_work_drained(&host);
        assert!(host.kernel.session_ended("c1"));
        host.broadcast_live(LiveBroadcastItem::call_message("MISSED".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        let Value::Object(resumed) = live_options(serde_json::json!({ "clientId": "c1", "since": id })) else { panic!("options") };
        let mut again = guest.live_source(&resumed).expect("a stream");
        host.broadcast_live(LiveBroadcastItem::call_message("LATER".to_string(), Value::Null, "Conversation".to_string(), Some("c1".to_string())));
        assert_eq!(poll_item(&mut again).map(|i| i["event"].clone()), Some(serde_json::json!("LATER")));
    }

    #[test]
    fn a_live_stream_whose_options_are_no_record_is_refused() {
        use orbital_core::runtime::os_host::completion::StreamPoll;
        let runtime = talking_host();
        let mut source = runtime.substrate.live_source("program/live", &[Value::from("c1")], &Default::default()).expect("program/live has a source");
        assert!(matches!(source(), StreamPoll::Failed(_)), "a string is not read as no options");
        let mut own = runtime.substrate.live_source("program/live", &[], &Default::default()).expect("program/live has a source");
        assert!(!matches!(own(), StreamPoll::Failed(_)), "control: no options is the anonymous stream");
    }

    #[test]
    fn a_live_stream_naming_a_guest_follows_the_guest_not_the_openers_own_broadcast() {
        let runtime = talking_host();
        let options = live_options(serde_json::json!({ "clientId": "c1", "guest": "no-such-guest" }));
        let mut source = runtime.substrate.live_source("program/live", &[options], &Default::default()).expect("program/live has a source");
        runtime.broadcast_live(LiveBroadcastItem::call_message("OPENER_ITEM".to_string(), Value::Null, "Opener".to_string(), Some("c1".to_string())));
        assert!(poll_item(&mut source).is_none(), "the opener's own item never reaches a stream that names a guest");
        let Value::Object(plain) = live_options(serde_json::json!({ "clientId": "c1" })) else { panic!("options") };
        let mut own = runtime.substrate.live_source("program/live", &[Value::Object(plain)], &Default::default()).expect("program/live has a source");
        runtime.broadcast_live(LiveBroadcastItem::call_message("OPENER_ITEM".to_string(), Value::Null, "Opener".to_string(), Some("c1".to_string())));
        assert_eq!(poll_item(&mut own).map(|i| i["event"].clone()), Some(serde_json::json!("OPENER_ITEM")), "control: with no guest the opener's stream carries it");
    }
    use super::super::store::DriverAdapter;
    use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
    use orbital_core::{PersistenceHandler as _, Value};

    const UNSIGNED_ISSUER: &str = "unsigned-issuer@example.com";

    /// A program with a `[runtime]` `[identity]` entity and a trait whose `SIGN_IN` runs `jws/verify` over an unsigned
    /// emulator token (EXEC-IDENTITY-5) into `identity/sign-in`.
    fn signing_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "TestIdentity",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "TestIdentityOrbital",
                "entity": { "name": "TestPrincipal", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "TestSigner", "linkedEntity": "TestPrincipal",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN_IN", "effects": [
                            ["let", [["v", ["jws/verify", "@payload.token", [], { "issuer": UNSIGNED_ISSUER, "audience": "test", "allowUnsigned": true }]]],
                                ["identity/sign-in", "@v"]]] }] }
                }]
            }]
        }))
        .expect("the signing program parses")
    }

    /// Set `client`'s session up as a client's first mount does, before a request that is no mount (EXEC-DIST-19,
    /// G-CROSS-706).
    fn mount_session(runtime: &Host, client: &str) {
        drop(runtime.kernel.program_turn().admit_request(Some(client), true, false).expect("a mount sets the session up"));
    }

    /// Sign the session `client` of `runtime` in as `subject`, once a mount set it up.
    fn sign_in(runtime: &Host, client: &str, subject: &str) {
        if runtime.kernel.trait_dispatch_mode("TestSigner").is_none() {
            runtime.register_schema(signing_program()).unwrap();
        }
        mount_session(runtime, client);
        let header = orbital_core::codec::base64url_encode(br#"{"alg":"none","typ":"JWT"}"#);
        let claims = serde_json::json!({ "iss": UNSIGNED_ISSUER, "aud": "test", "sub": subject, "exp": 4_000_000_000u64 });
        let token = format!("{header}.{}.", orbital_core::codec::base64url_encode(claims.to_string().as_bytes()));
        let payload: Value = serde_json::from_value(serde_json::json!({ "token": token })).unwrap();
        let turn = runtime.kernel.host_turn(Some(client));
        let start = orbital_core::runtime::kernel::viewer_dispatch::event_start("TestSigner".to_string(), None, "SIGN_IN".to_string(), payload, None, None, None);
        let dispatch = orbital_core::runtime::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start);
        turn.post_dispatch(dispatch, orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer).wait().expect("the sign-in dispatches");
    }

    /// `options` with its `viewer` replaced by what now makes one: the session `clientId` names (else `viewer-<id>`) is
    /// signed in as the viewer.
    fn as_signed_in(runtime: &Host, mut options: serde_json::Value) -> serde_json::Value {
        let Some(viewer) = options.as_object_mut().and_then(|fields| fields.remove("viewer")) else {
            return options;
        };
        let Some(id) = viewer["id"].as_str() else {
            return options;
        };
        let client = options["clientId"].as_str().map_or_else(|| format!("viewer-{id}"), str::to_string);
        sign_in(runtime, &client, id);
        options["clientId"] = serde_json::json!(client);
        options
    }

    fn create_test_schema() -> orbital_core::OrbitalSchema {
        serde_json::from_str(
            r#"{
            "name": "TestApp",
            "version": "1.0.0",
            "typeContractVersion": 1,
            "orbitals": [
                {
                    "name": "User Onboarding",
                    "entity": {
                        "name": "User",
                        "collection": "users",
                        "read_policy": true,
                        "create_policy": true,
                        "fields": [
                            { "name": "id", "type": "string", "primaryKey": true },
                            { "name": "email", "type": "string", "required": true },
                            { "name": "name", "type": "string" },
                            { "name": "status", "type": "enum", "values": ["pending", "active"], "default": "pending" }
                        ]
                    },
                    "traits": [
                        {
                            "name": "UserManagement",
                            "linkedEntity": "User",
                            "stateMachine": {
                                "states": [
                                    { "name": "browsing", "isInitial": true },
                                    { "name": "registering" },
                                    { "name": "viewing" }
                                ],
                                "transitions": [
                                    {
                                        "from": "browsing",
                                        "to": "registering",
                                        "event": "REGISTER",
                                        "effects": []
                                    },
                                    {
                                        "from": "registering",
                                        "to": "viewing",
                                        "event": "SAVE",
                                        "guard": ["and", ["validate/required", "@payload.data.email"], ["validate/required", "@payload.data.name"]],
                                        "effects": [
                                            ["persist", "create", "User", "@payload.data"],
                                            ["emit", "USER_REGISTERED", { "userId": "@payload.data.id" }]
                                        ]
                                    },
                                    {
                                        "from": "registering",
                                        "to": "browsing",
                                        "event": "CANCEL",
                                        "effects": []
                                    }
                                ]
                            }
                        }
                    ]
                }
            ]
        }"#,
        )
        .unwrap()
    }

    #[test]
    fn test_runtime_creation() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let stats = runtime.stats();
        assert_eq!(stats.registered_traits, 0);
        assert_eq!(stats.active_instances, 0);
    }

    #[test]
    fn test_schema_registration() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let schema = create_test_schema();
        runtime.register_schema(schema).unwrap();

        let orbitals = runtime.list_orbitals();
        assert_eq!(orbitals.len(), 1);
        assert_eq!(orbitals[0].name, "User Onboarding");
        assert_eq!(orbitals[0].entity_name, "User");

        let stats = runtime.stats();
        assert_eq!(stats.registered_traits, 1);
    }

    #[test]
    fn test_process_event() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let schema = create_test_schema();
        runtime.register_schema(schema).unwrap();

        let result = runtime
            .process_event(None, "UserManagement", "user-1", "REGISTER", Value::Null)
            .unwrap();

        assert!(result.executed);
        assert_eq!(result.previous_state, "browsing");
        assert_eq!(result.new_state, "registering");
    }

    #[test]
    fn test_guard_blocks_transition() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let schema = create_test_schema();
        runtime.register_schema(schema).unwrap();

        mount_session(&runtime, "tab");
        runtime
            .process_event(Some("tab"), "UserManagement", "user-1", "REGISTER", Value::Null)
            .unwrap();

        let result = runtime
            .process_event(
                Some("tab"),
                "UserManagement",
                "user-1",
                "SAVE",
                Value::Object(Default::default()),
            )
            .unwrap();

        assert!(!result.executed);
        assert_eq!(result.new_state, "registering");
    }

    #[test]
    fn test_guard_allows_transition() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let schema = create_test_schema();
        runtime.register_schema(schema).unwrap();

        mount_session(&runtime, "tab");
        runtime
            .process_event(Some("tab"), "UserManagement", "user-1", "REGISTER", Value::Null)
            .unwrap();

        let mut inner_data = ValueMap::new();
        inner_data.insert("id".to_string().into(), Value::String(("user-1".to_string()).into()));
        inner_data.insert(
            "email".to_string().into(),
            Value::String(("test@example.com".to_string()).into()),
        );
        inner_data.insert("name".to_string().into(), Value::String(("Test User".to_string()).into()));

        let mut payload = ValueMap::new();
        payload.insert("data".to_string().into(), Value::Object(inner_data.into()));

        let result = runtime
            .process_event(Some("tab"), "UserManagement", "user-1", "SAVE", Value::Object(payload.into()))
            .unwrap();

        assert!(result.executed);
        assert_eq!(result.new_state, "viewing");
        assert!(result.effects_executed > 0);
    }

    #[test]
    fn test_get_state() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let schema = create_test_schema();
        runtime.register_schema(schema).unwrap();

        mount_session(&runtime, "tab");
        runtime
            .process_event(Some("tab"), "UserManagement", "user-1", "REGISTER", Value::Null)
            .unwrap();

        let state = runtime.get_state(Some("tab"), "UserManagement", "user-1");
        assert!(state.is_some());
        assert_eq!(state.unwrap().current_state, "registering");
    }

    #[test]
    fn an_orbital_detail_carries_the_entity_fields_and_none_of_its_rows() {
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Row", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "rows",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }],
                    "instances": [{ "id": "r1", "title": "ROW-MARKER-ONE" }, { "id": "r2", "title": "ROW-MARKER-TWO" }] },
                "traits": []
            }]
        }))
        .unwrap();
        let runtime = Host::new(Arc::new(DriverAdapter::memory()));
        runtime.register_schema(schema).unwrap();
        let detail = runtime.get_orbital("Main").unwrap();
        assert_eq!(detail.entity.name, "Row");
        assert_eq!(detail.entity.fields.len(), 2);
        let shown = format!("{detail:?}");
        assert!(
            !shown.contains("ROW-MARKER"),
            "the detail copied the entity's authored rows: {shown}"
        );
    }

    #[test]
    fn test_get_orbital() {
        let persistence = Arc::new(DriverAdapter::memory());
        let runtime = Host::new(persistence);

        let schema = create_test_schema();
        runtime.register_schema(schema).unwrap();

        let orbital = runtime.get_orbital("User Onboarding");
        assert!(orbital.is_some());

        let orbital = orbital.unwrap();
        let entity_name = orbital.entity.name.as_str();
        assert_eq!(entity_name, "User");
        assert_eq!(orbital.traits.len(), 1);
        assert_eq!(orbital.traits[0], "UserManagement");
    }

    fn dispatching_program() -> orbital_core::OrbitalSchema {
        program_whose_go_runs(serde_json::json!(["program/dispatch", "Notes.ADD_NOTE", { "title": "from the agent" }, { "emit": { "success": "DONE", "failure": "FAILED" } }]))
    }

    fn program_whose_go_runs(first: serde_json::Value) -> orbital_core::OrbitalSchema {
        let machine = |events: serde_json::Value, transitions: serde_json::Value| {
            serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }], "events": events, "transitions": transitions })
        };
        serde_json::from_value(serde_json::json!({
            "name": "Desk",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "persistent", "access_waivers": { "read": "test" }, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [
                    { "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "got", "type": "string" }] },
                "traits": [{
                    "name": "Agent", "linkedEntity": "Note",
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "GO", "name": "Go" }, { "key": "DONE", "name": "Done" }, { "key": "FAILED", "name": "Failed" }, { "key": "POSTED", "name": "Posted" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                                first,
                                ["program/dispatch", "Notes.ADD_NOTE", { "title": "second" }, { "emit": { "success": "POSTED", "failure": "POSTED" } }]] },
                            { "from": "idle", "to": "idle", "event": "POSTED", "effects": [["set", "@entity.title", "@payload.value"]] },
                            { "from": "done", "to": "done", "event": "POSTED", "effects": [["set", "@entity.title", "@payload.value"]] },
                            { "from": "failed", "to": "failed", "event": "POSTED", "effects": [["set", "@entity.title", "@payload.value"]] },
                            { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", "@payload.value"]] },
                            { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload.error"]] }]))
                }, {
                    "name": "Notes", "linkedEntity": "Note",
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "ADD_NOTE", "name": "Add note", "input": true,
                            "payloadSchema": [{ "name": "title", "type": "string", "required": true }] }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "ADD_NOTE", "guard": ["=", "@user.id", "u1"],
                            "effects": [["persist", "create", "Note", { "title": "@payload.title" }], ["emit", "NOTED", {}]] }]))
                }]
            }]
        }))
        .expect("the program parses")
    }

    /// `GO` as `viewer`, on a thread the test abandons after 20 s so a nested dispatch that deadlocks fails instead of hanging.
    fn go_as(viewer: &str) -> (Arc<Host>, String, String) {
        let (runtime, state, got, _) = go_as_with_title(viewer);
        (runtime, state, got)
    }

    fn go_as_with_title(viewer: &str) -> (Arc<Host>, String, String, String) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(dispatching_program()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (inner, id) = (Arc::clone(&runtime), viewer.to_string());
        std::thread::spawn(move || {
            sign_in(&inner, &id, &id);
            let ran = inner.dispatch(Some(&id), "Agent", "default", "GO", Value::Null).map(|_| ());
            let _ = tx.send(ran.map(|()| inner.kernel.host_turn(Some(&id)).snapshot_trait("Agent", Some("default"))));
        });
        let snapshot = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the nested dispatch returns").unwrap();
        let entity = serde_json::to_value(&snapshot.entity).unwrap();
        let text = |field: &str| match &entity[field] {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Null => String::new(),
            answer => answer.to_string(),
        };
        (runtime, snapshot.state, text("got"), text("title"))
    }

    #[test]
    fn c38_a_dispatch_a_session_starts_is_addressed_to_that_session_alone() {
        let dir = scratch_dir();
        let mut program = serde_json::to_value(deferred_reader(&dir)).unwrap();
        let traits = program["orbitals"][0]["traits"].as_array_mut().unwrap();
        traits[0]["stateMachine"]["events"][0] = serde_json::json!({ "key": "READ", "name": "Read", "input": true });
        traits.push(serde_json::json!({
            "name": "Caller", "linkedEntity": "Doc",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "GO", "name": "Go" }, { "key": "ASKED", "name": "Asked" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", "Reader.Files.READ", {}, { "key": "k1", "emit": { "success": "ASKED", "failure": "ASKED" } }]] },
                    { "from": "idle", "to": "idle", "event": "ASKED" }]
            }
        }));
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        mount_session(&runtime, "s-a");
        mount_session(&runtime, "s-b");
        let mut live = runtime.subscribe_live();
        runtime.dispatch(Some("s-a"), "Caller", "default", "GO", Value::object(ValueMap::default())).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut sent = Vec::new();
        while std::time::Instant::now() < deadline {
            match live.try_recv() {
                Ok(item) => sent.push(item),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        for event in ["READ_DONE", "ASKED"] {
            assert!(sent.iter().any(|item| item.event == event), "{event} is sent: {sent:?}");
        }
        assert!(sent.iter().all(|item| item.origin_client_id.as_deref() == Some("s-a")), "the session is its client id (EXEC-DIST-19), never another's: {sent:?}");
    }

    #[test]
    fn control_c38_two_openers_read_their_own_user() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(dispatching_program()).unwrap();
        for (session, admitted) in [("u1", true), ("u2", false)] {
            sign_in(&runtime, session, session);
            runtime.dispatch(Some(session), "Agent", "default", "GO", Value::Null).unwrap();
            let snapshot = runtime.kernel.host_turn(Some(session)).snapshot_trait("Agent", Some("default"));
            let entity = serde_json::to_value(&snapshot.entity).unwrap();
            let got = entity["got"].as_str().map_or_else(|| entity["got"].to_string(), str::to_string);
            let answer: serde_json::Value = serde_json::from_str(&got).unwrap();
            assert_eq!(answer["ok"], admitted, "{session}: {answer}");
        }
    }

    #[test]
    fn a_second_dispatch_in_the_same_step_keeps_its_own_route_after_the_first_nested_one() {
        let (runtime, state, got, title) = go_as_with_title("u1");
        assert_eq!(state, "done", "{got}");
        let second: serde_json::Value = serde_json::from_str(&title).unwrap_or_default();
        assert_eq!(second["ok"], true, "the second dispatch answered its own route: {title}");
        let titles: Vec<serde_json::Value> =
            runtime.persistence.list("Note").unwrap().iter().map(|row| serde_json::to_value(row).unwrap()["title"].clone()).collect();
        assert!(titles.contains(&"from the agent".into()) && titles.contains(&"second".into()), "both inputs ran once: {titles:?}");
        assert_eq!(titles.iter().filter(|t| *t == "from the agent").count(), 1, "the first dispatch is not replayed when the step resumes");
    }

    #[test]
    fn a_program_dispatch_runs_the_declared_input_through_the_server_as_the_asking_viewer() {
        let (runtime, state, got) = go_as("u1");
        assert_eq!(state, "done", "{got}");
        let answer: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        let rows = runtime.persistence.list("Note").unwrap();
        assert!(rows.iter().any(|row| serde_json::to_value(row).unwrap()["title"] == "from the agent"), "the input persisted its row");
    }

    #[test]
    fn control_the_nested_dispatch_keeps_the_asking_viewer_so_the_inputs_guard_refuses_another() {
        let (runtime, state, got) = go_as("u2");
        assert_eq!(state, "done", "a refused dispatch is still an answer a model can be told");
        let answer: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(answer["error"], "guard-rejected", "{answer}");
        assert!(runtime.persistence.list("Note").unwrap().iter().all(|row| serde_json::to_value(row).unwrap()["title"] != "from the agent"));
    }

    fn live_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Live",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Live",
                "entity": { "name": "Feed", "persistence": "runtime", "read_policy": true, "fields": [
                    { "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }, { "name": "error", "type": "string" }] },
                "osGrants": { "proc": [{ "target": "introspect", "kinds": ["read"] }] },
                "pages": [{ "name": "Screen", "path": "/", "traits": [{ "ref": "Screen" }] }],
                "traits": [{
                    "name": "Watch", "linkedEntity": "Feed",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open" }, { "key": "OPEN_UNKEYED", "name": "Open unkeyed" }, { "key": "STOP", "name": "Stop" },
                            { "key": "ITEM", "name": "Item" }, { "key": "LIVE_FAILED", "name": "Live failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/live", { "clientId": "tab-live" }, { "key": "feed", "emit": { "onMessage": "ITEM", "failure": "LIVE_FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPEN_UNKEYED", "effects": [["program/live", {}, { "emit": { "onMessage": "ITEM", "failure": "LIVE_FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "STOP", "effects": [["cancel-call", "feed"]] },
                            { "from": "idle", "to": "idle", "event": "ITEM", "effects": [["set", "@entity.seen", ["str/concat", "@entity.seen", "@payload.value.event"]]] },
                            { "from": "idle", "to": "idle", "event": "LIVE_FAILED", "effects": [["set", "@entity.error", "@payload.error"]] }
                        ]
                    }
                }, {
                    "name": "Screen", "linkedEntity": "Feed", "dispatch": "client",
                    "listens": [
                        { "event": "E1", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Watch" } },
                        { "event": "E2", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Watch" } },
                        { "event": "E3", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Watch" } },
                        { "event": "DELTA", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Watch" } }
                    ],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "HEARD", "name": "Heard" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "feed" }]] },
                            { "from": "idle", "to": "idle", "event": "HEARD" }
                        ]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    /// The page of `client` mounts `trait_name`: its `listens` lines are what a pushed emit reaches that client by.
    fn mount_trait(runtime: &Host, orbital: &str, trait_name: &str, client: &str) {
        leg_answer(runtime, serde_json::json!({ "wire": true, "client": false, "orbital": orbital, "event": "INIT", "clientId": client, "mount": [{ "trait": trait_name, "event": "INIT" }] })).expect("the page mounts");
    }

    fn open_feed(runtime: &Host, event: &str) {
        mount_trait(runtime, "Live", "Screen", "tab-live");
        runtime.dispatch(Some("tab-live"), "Watch", "default", event, Value::Null).unwrap();
    }

    fn feed_entity(runtime: &Host) -> serde_json::Value {
        serde_json::to_value(&runtime.kernel.host_turn(Some("tab-live")).snapshot_trait("Watch", Some("default")).entity).unwrap()
    }

    fn broadcast(runtime: &Host, event: &str) {
        runtime.broadcast_live(LiveBroadcastItem {
            event: event.to_string(),
            payload: None,
            source: watch_source(),
            origin_client_id: None,
            target: orbital_core::effects::LiveTarget::Peers,
            dispatch: None,
            ran_as_ref: None,
            op: None,
        });
    }

    /// The source the kernel stamps on an emit of `Live.Watch`.
    fn watch_source() -> orbital_core::effects::BusEventSource {
        orbital_core::effects::BusEventSource { orbital: Some("Live".to_string()), ..orbital_core::effects::BusEventSource::from_trait("Watch".to_string()) }
    }

    fn feed(runtime: &Host, until: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let entity = feed_entity(runtime);
            if until(&entity) || std::time::Instant::now() > deadline {
                return entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_keyed_live_subscribe_receives_each_broadcast_in_order_until_cancelled() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        open_feed(&runtime, "OPEN");
        // The tab's own connection: cancelling the feed must not be the session's last stream, which ends it (EXEC-DIST-9).
        let _connection = host_live_stream(&runtime, Some("tab-live".to_string()), None);
        broadcast(&runtime, "E1");
        broadcast(&runtime, "E2");
        let entity = feed(&runtime, |e| e["seen"] == "E1E2");
        assert_eq!(entity["seen"], "E1E2", "both broadcasts arrived, in order: {entity}");
        runtime.dispatch(Some("tab-live"), "Watch", "default", "STOP", Value::Null).unwrap();
        broadcast(&runtime, "E3");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(feed(&runtime, |_| true)["seen"], "E1E2", "cancel-call stopped the stream");
    }

    fn idle_feed() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        open_feed(&runtime, "OPEN");
        std::thread::sleep(std::time::Duration::from_millis(200));
        runtime
    }

    fn seen_within(runtime: &Host, wanted: &str, wait: std::time::Duration) -> serde_json::Value {
        let deadline = std::time::Instant::now() + wait;
        loop {
            let entity = feed_entity(runtime);
            if entity["seen"] == wanted || std::time::Instant::now() > deadline {
                return entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn delta_item() -> LiveBroadcastItem {
        let source = Some(watch_source());
        LiveBroadcastItem::program_wide_completion(vec![orbital_core::EmittedEvent { external: None, event: "DELTA".to_string(), payload: None, source }], None).remove(0)
    }

    #[test]
    fn a_live_send_wakes_a_waiting_stream_so_its_item_arrives_at_once() {
        let runtime = idle_feed();
        let item = delta_item();
        live_send(&runtime.kernel, &runtime.live_tx, item);
        let entity = seen_within(&runtime, "DELTA", std::time::Duration::from_secs(1));
        assert_eq!(entity["seen"], "DELTA", "a completion's program-wide emit reached the waiting stream well inside the pump's 5 s fallback: {entity}");
    }

    #[test]
    fn a_reader_that_lagged_receives_a_resync_item_and_no_error() {
        use orbital_core::runtime::os_host::completion::StreamPoll;
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut source = host_live_stream(&runtime, None, None);
        for _ in 0..(LIVE_BROADCAST_CAPACITY + 8) {
            let item = delta_item();
            live_send(&runtime.kernel, &runtime.live_tx, item);
        }
        let StreamPoll::Item(first) = source() else { panic!("the lagged reader yields an item") };
        assert_eq!(orbital_core::json_value::value_to_json(&first)["type"], "resync", "the reader is told to reseed");
        assert!(matches!(source(), StreamPoll::Waiting), "after the resync the reader reads on from the newest, with nothing skipped-over left to replay");
    }

    #[test]
    fn control_a_reader_that_kept_up_receives_its_items_and_no_resync() {
        use orbital_core::runtime::os_host::completion::StreamPoll;
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        mount_trait(&runtime, "Live", "Screen", "tab-live");
        let mut source = host_live_stream(&runtime, Some("tab-live".to_string()), None);
        let mut anonymous = host_live_stream(&runtime, None, None);
        let item = delta_item();
        live_send(&runtime.kernel, &runtime.live_tx, item);
        let StreamPoll::Item(first) = source() else { panic!("the reader gets the item") };
        assert_ne!(orbital_core::json_value::value_to_json(&first)["type"], "resync");
        assert!(matches!(source(), StreamPoll::Waiting));
        assert!(matches!(anonymous(), StreamPoll::Waiting), "a stream naming no client is pushed no item (EXEC-DIST-9)");
    }

    #[test]
    fn control_a_waiting_stream_with_nothing_sent_stays_empty() {
        let runtime = idle_feed();
        let entity = seen_within(&runtime, "DELTA", std::time::Duration::from_secs(1));
        assert!(entity.get("seen").and_then(serde_json::Value::as_str).unwrap_or_default().is_empty(), "no item arrived: {entity}");
    }

    fn trace_poll(source: &mut orbital_core::runtime::native_host::SubstrateSource) -> serde_json::Value {
        match source() {
            orbital_core::runtime::os_host::completion::StreamPoll::Item(item) => serde_json::to_value(item).unwrap(),
            _ => panic!("expected trace item"),
        }
    }

    fn trace_source(runtime: &Host, options: serde_json::Value) -> orbital_core::runtime::native_host::SubstrateSource {
        let Value::Object(mut options) = serde_json::from_value(options).unwrap() else { panic!("options") };
        options.insert("kind".into(), Value::string("trace"));
        runtime.substrate.live_source("program/live", &[Value::Object(options)], &Default::default()).expect("shared trace source")
    }

    #[test]
    fn trace_stream_selects_the_instance_traits_and_seed_frame_without_losing_history() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"], "seedEntityId": "selected" }));
        let attached = trace_poll(&mut source);
        assert_eq!(attached["type"], "trace-attached");
        assert_eq!(attached["programVersion"].as_f64(), Some(1.0));
        runtime.dispatch(None, "Watch", "other", "STOP", Value::Null).unwrap();
        assert!(matches!(source(), orbital_core::runtime::os_host::completion::StreamPoll::Waiting));
        for _ in 0..205 {
            runtime.dispatch(None, "Watch", "selected", "STOP", Value::Null).unwrap();
        }
        for expected in 1..206 {
            let item = trace_poll(&mut source);
            assert_eq!(item["type"], "trace");
            assert_eq!(item["instance"], attached["instance"]);
            assert_eq!(item["dispatch"]["seq"].as_f64(), Some(f64::from(expected)));
            assert_eq!(item["dispatch"]["seedEntityId"], "selected");
            assert_eq!(item["dispatch"]["outcomes"][0]["trait"], "Watch");
        }
        assert_eq!(runtime.trace().len(), TRACE_CAPACITY, "snapshot retention does not truncate the transport");
        let other = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut wrong = trace_source(&other, serde_json::json!({ "traits": ["Watch"], "instance": attached["instance"] }));
        assert_eq!(trace_poll(&mut wrong)["type"], "trace-disconnected");
        drop(source);
        assert!(!runtime.trace.enabled(), "disconnect removes subscriber and ends its recording lease");
    }

    #[test]
    fn trace_switch_stays_while_one_of_two_consumers_remains_and_clears_with_the_last() {
        let journal = Arc::new(TraceJournal::new(std::sync::Weak::new()));
        let switch = Arc::new(orbital_core::runtime::dispatch_trace::TraceSwitch::default());
        journal.connect(Arc::clone(&switch));
        assert!(!switch.wanted());
        let Value::Object(options) = serde_json::from_value(serde_json::json!({ "traits": ["Watch"] })).unwrap() else { panic!("options") };
        let first = journal.source(&options);
        journal.set_on(true);
        drop(first);
        assert!(switch.wanted(), "trace on remains");
        let second = journal.source(&options);
        journal.set_on(false);
        assert!(switch.wanted(), "a subscription remains");
        drop(second);
        assert!(!switch.wanted());
    }

    struct StepMeter(std::sync::atomic::AtomicU64);

    impl orbital_core::cost::CostMeter for StepMeter {
        fn now_ns(&self) -> u64 {
            self.0.fetch_add(100, std::sync::atomic::Ordering::SeqCst)
        }
        fn allocations(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[test]
    fn trace_stream_carries_cost_only_to_the_subscriber_that_asked_for_it() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        runtime.kernel.set_cost_meter(Some(Arc::new(StepMeter(std::sync::atomic::AtomicU64::new(0)))));
        let mut plain = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        let mut costed = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"], "cost": true }));
        assert!(orbital_core::alloc_meter::metering(), "a cost subscriber switches allocation counting on");
        trace_poll(&mut plain);
        trace_poll(&mut costed);
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        let plain_item = trace_poll(&mut plain);
        let costed_item = trace_poll(&mut costed);
        assert!(plain_item["dispatch"]["outcomes"][0].get("cost").is_none(), "{plain_item}");
        assert!(costed_item["dispatch"]["outcomes"][0]["cost"]["ns"].as_f64().is_some_and(|ns| ns > 0.0), "{costed_item}");
        assert_eq!(costed_item["dispatch"]["seq"], plain_item["dispatch"]["seq"], "one dispatch, two views");
        assert!(runtime.trace().iter().all(|entry| entry.outcomes.iter().all(|o| o.cost.is_none())), "the journal keeps no cost");
    }

    #[test]
    fn control_a_trace_stream_without_a_cost_subscriber_measures_nothing() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        runtime.kernel.set_cost_meter(Some(Arc::new(StepMeter(std::sync::atomic::AtomicU64::new(0)))));
        let mut plain = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        trace_poll(&mut plain);
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        assert!(trace_poll(&mut plain)["dispatch"]["outcomes"][0].get("cost").is_none());
    }

    #[test]
    fn a_trace_cost_option_that_is_not_a_boolean_is_refused_by_name() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"], "cost": "yes" }));
        let refused = trace_poll(&mut source);
        assert_eq!(refused["type"], "trace-disconnected");
        assert_eq!(refused["reason"], "trace cost must be a boolean when supplied");
    }

    #[test]
    fn trace_stream_carries_steps_only_to_the_subscriber_that_asked_for_them() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut plain = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        let mut stepped = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"], "steps": true }));
        trace_poll(&mut plain);
        trace_poll(&mut stepped);
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        let plain_item = trace_poll(&mut plain);
        let stepped_item = trace_poll(&mut stepped);
        assert!(plain_item["dispatch"].get("steps").is_none(), "{plain_item}");
        let step = &stepped_item["dispatch"]["steps"][0];
        assert_eq!(step["entityId"], "default", "{stepped_item}");
        assert_eq!(step["request"]["trait"], "Watch");
        assert_eq!(step["request"]["from"], "idle");
        assert_eq!(step["request"]["event"], "STOP");
        assert!(step["request"]["now"].as_f64().is_some(), "{stepped_item}");
        assert_eq!(stepped_item["dispatch"]["seq"], plain_item["dispatch"]["seq"], "one dispatch, two views");
        assert!(runtime.trace().iter().all(|entry| serde_json::to_value(entry).unwrap().get("steps").is_none()), "the journal keeps no steps");
    }

    #[test]
    fn control_a_trace_stream_without_a_steps_subscriber_records_no_steps() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut plain = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        trace_poll(&mut plain);
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        assert!(trace_poll(&mut plain)["dispatch"].get("steps").is_none());
        assert!(!runtime.trace.wants_steps());
    }

    #[test]
    fn a_trace_steps_option_that_is_not_a_boolean_is_refused_by_name() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"], "steps": "yes" }));
        let refused = trace_poll(&mut source);
        assert_eq!(refused["type"], "trace-disconnected");
        assert_eq!(refused["reason"], "trace steps must be a boolean when supplied");
    }

    #[test]
    fn trace_stream_records_actual_completion_hops_and_ends_when_the_host_stops() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        trace_poll(&mut source);
        mount_trait(&runtime, "Live", "Screen", "tab-live");
        runtime.dispatch(Some("tab-live"), "Watch", "default", "OPEN", Value::Null).unwrap();
        let open = trace_poll(&mut source);
        assert_eq!(open["dispatch"]["outcomes"][0]["event"], "OPEN");
        assert_eq!(open["dispatch"]["asks"].as_array().unwrap().len(), 1, "the opening dispatch keeps its own I/O ask");
        broadcast(&runtime, "E1");
        assert_eq!(feed(&runtime, |e| e["seen"] == "E1")["seen"], "E1");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let completion = loop {
            if let orbital_core::runtime::os_host::completion::StreamPoll::Item(item) = source() {
                break serde_json::to_value(item).unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "completion trace was not recorded");
            std::thread::yield_now();
        };
        assert_eq!(completion["dispatch"]["outcomes"][0]["event"], "ITEM");
        assert_eq!(completion["dispatch"]["outcomes"][0]["executed"], true);
        assert_eq!(completion["dispatch"]["outcomes"][0]["effects"][0]["status"], "Executed");
        runtime.cancel_open_calls();
        drop(runtime);
        assert_eq!(trace_poll(&mut source)["type"], "trace-disconnected");
        assert!(matches!(source(), orbital_core::runtime::os_host::completion::StreamPoll::Ended));
    }

    #[test]
    fn trace_stream_preserves_guard_refusals_and_effect_failures() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut schema = serde_json::to_value(live_program()).unwrap();
        let machine = &mut schema["orbitals"][0]["traits"][0]["stateMachine"];
        machine["events"].as_array_mut().unwrap().extend([
            serde_json::json!({ "key": "REFUSED", "name": "Refused" }),
            serde_json::json!({ "key": "FAIL", "name": "Fail" }),
        ]);
        machine["transitions"].as_array_mut().unwrap().extend([
            serde_json::json!({ "from": "idle", "to": "idle", "event": "REFUSED", "guard": ["=", 1, 2] }),
            serde_json::json!({ "from": "idle", "to": "idle", "event": "FAIL", "effects": [["set", "@entity.seen", ["array/append", null, 1]], ["set", "@entity.seen", "never"]] }),
        ]);
        runtime.register_schema(serde_json::from_value(schema).unwrap()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        trace_poll(&mut source);
        runtime.dispatch(None, "Watch", "default", "REFUSED", Value::Null).unwrap();
        let refused = trace_poll(&mut source);
        assert_eq!(refused["dispatch"]["outcomes"][0]["executed"], false);
        assert_eq!(refused["dispatch"]["outcomes"][0]["firedArm"], serde_json::Value::Null);
        assert_eq!(refused["dispatch"]["outcomes"][0]["guardResults"][0]["passed"], false);
        runtime.dispatch(None, "Watch", "default", "FAIL", Value::Null).unwrap();
        let failed = trace_poll(&mut source);
        let outcome = &failed["dispatch"]["outcomes"][0];
        assert_eq!(outcome["executed"], true, "transition commit survives failed effects");
        assert!(outcome["failure"].is_string(), "{outcome}");
        assert_eq!(outcome["effects"][0]["status"], "Failed");
        assert_eq!(outcome["effects"][1]["status"], "Skipped");
    }

    #[test]
    fn trace_stream_records_before_a_delayed_host_finish() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut schema = serde_json::to_value(live_program()).unwrap();
        schema["orbitals"][0]["id"] = serde_json::json!("orb_trace");
        schema["orbitals"][0]["traits"][0]["id"] = serde_json::json!("trt_watch");
        schema["orbitals"][0]["traits"][0]["sourceDeclaration"] = serde_json::json!({ "traitId": "t-generic", "fingerprint": "original-fingerprint" });
        schema["orbitals"][0]["traits"][0]["stateMachine"]["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "NOOP", "name": "Noop" }));
        schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "NOOP" }));
        runtime.register_schema(serde_json::from_value(schema).unwrap()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        trace_poll(&mut source);
        let (stepped, has_stepped) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let start = orbital_core::runtime::kernel::viewer_dispatch::event_start("Watch".to_string(), Some("A".to_string()), "NOOP".to_string(), Value::Null, None, None, None);
        let host = Arc::clone(&runtime);
        let delayed = std::thread::spawn(move || {
            let held = start.around(move |turn, run| {
                let progress = run(turn);
                stepped.send(matches!(&progress, Ok(orbital_core::runtime::resumable::Progress::Done(_)))).unwrap();
                released.recv_timeout(std::time::Duration::from_secs(30)).expect("the finish is released");
                progress
            });
            host.post_sent_by(held, &Posted::default(), None, orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer).wait().map(|_| ()).map_err(|e| dispatch_host_error(e).to_string())
        });
        assert!(has_stepped.recv_timeout(std::time::Duration::from_secs(30)).unwrap(), "NOOP must complete before its finish");
        let first = trace_poll(&mut source);
        release.send(()).unwrap();
        delayed.join().unwrap().unwrap();
        runtime.dispatch(None, "Watch", "B", "NOOP", Value::Null).unwrap();
        let second = trace_poll(&mut source);
        assert_eq!(first["dispatch"]["seq"].as_f64(), Some(0.0));
        assert_eq!(second["dispatch"]["seq"].as_f64(), Some(1.0));
        assert_eq!(first["dispatch"]["outcomes"][0]["entityId"], "A");
        assert_eq!(second["dispatch"]["outcomes"][0]["stateEntityId"], "B");
        let outcome = &first["dispatch"]["outcomes"][0];
        assert_eq!(outcome["traitId"], "trt_watch");
        assert_eq!(outcome["orbitalId"], "orb_trace");
        assert_eq!(outcome["sourceTraitId"], "t-generic");
        assert!(outcome["sourcePath"].is_null());
        assert_eq!(outcome["sourceDeclarationFingerprint"], "original-fingerprint");
        assert!(outcome["definitionFingerprint"].as_str().is_some_and(|s| s.len() == 64));
        assert_eq!(outcome["observedState"], "idle");
        assert_eq!(outcome["transitionIndex"].as_f64(), Some(5.0));
        assert!(matches!(source(), orbital_core::runtime::os_host::completion::StreamPoll::Waiting), "finishing the host does not record a dispatch twice");
    }

    #[test]
    fn trace_stream_observes_held_state_after_cascade_instead_of_parent_destination() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut schema = serde_json::to_value(live_program()).unwrap();
        schema["orbitals"][0]["traits"][0]["stateMachine"] = serde_json::json!({
            "states": [{ "name": "idle", "isInitial": true }, { "name": "working" }, { "name": "done" }],
            "events": [{ "key": "GO", "name": "Go" }, { "key": "ADVANCE", "name": "Advance", "input": true }],
            "transitions": [
                { "from": "idle", "to": "working", "event": "GO", "effects": [["emit", "ADVANCE", {}]] },
                { "from": "working", "to": "done", "event": "ADVANCE" }
            ]
        });
        runtime.register_schema(serde_json::from_value(schema).unwrap()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        trace_poll(&mut source);
        let (tx, rx) = std::sync::mpsc::channel();
        let inner = Arc::clone(&runtime);
        std::thread::spawn(move || { let _ = tx.send(inner.dispatch(None, "Watch", "default", "GO", Value::Null)); });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("cascaded dispatch must finish without deadlocking").unwrap();
        let trace = trace_poll(&mut source);
        let outcomes = trace["dispatch"]["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["to"], "working");
        assert_eq!(outcomes[1]["to"], "done");
        assert_eq!(outcomes[0]["observedState"], "done");
        assert_eq!(outcomes[0]["stateEntityId"], "default");
    }

    #[test]
    fn trace_stream_requires_explicit_selection_and_ignores_unselected_traits() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut invalid = trace_source(&runtime, serde_json::json!({}));
        assert_eq!(trace_poll(&mut invalid)["type"], "trace-disconnected");
        let mut source = trace_source(&runtime, serde_json::json!({ "traits": ["Other"] }));
        trace_poll(&mut source);
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        assert!(matches!(source(), orbital_core::runtime::os_host::completion::StreamPoll::Waiting));
    }

    #[test]
    fn a_hops_subscription_receives_a_batch_for_a_dispatch() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "hops": true, "capacity": 64 }));
        assert_eq!(trace_poll(&mut source)["type"], "trace-attached");
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        let batch = trace_poll(&mut source);
        assert_eq!(batch["type"], "trace");
        assert!(batch["hops"].as_array().is_some_and(|hops| !hops.is_empty()), "{batch}");
    }

    #[test]
    fn a_hops_subscription_without_capacity_is_refused_by_name() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut source = trace_source(&runtime, serde_json::json!({ "hops": true }));
        let refused = trace_poll(&mut source);
        assert_eq!(refused["type"], "trace-disconnected");
        assert_eq!(refused["reason"], "trace hops requires a positive integer capacity");
    }

    #[test]
    fn control_a_plain_trace_subscription_receives_no_hop_item() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        let mut plain = trace_source(&runtime, serde_json::json!({ "traits": ["Watch"] }));
        let _hops = trace_source(&runtime, serde_json::json!({ "hops": true, "capacity": 64 }));
        trace_poll(&mut plain);
        runtime.dispatch(None, "Watch", "default", "STOP", Value::Null).unwrap();
        assert!(trace_poll(&mut plain).get("hops").is_none());
        assert!(matches!(plain(), orbital_core::runtime::os_host::completion::StreamPoll::Waiting));
    }

    #[test]
    fn control_an_unkeyed_live_subscribe_is_refused() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(live_program()).unwrap();
        open_feed(&runtime, "OPEN_UNKEYED");
        broadcast(&runtime, "E1");
        let entity = feed(&runtime, |e| e["error"].is_string());
        assert!(entity["error"].as_str().unwrap_or_default().contains("give it a key"), "{entity}");
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(feed(&runtime, |_| true)["seen"].as_str().unwrap_or_default(), "", "no stream was opened");
    }

    #[test]
    fn edge_a_runtime_that_is_not_shared_names_why_it_cannot_dispatch() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory()));
        let failure = orbital_core::effects::executor::SubstrateHandler::run(
            runtime.substrate.as_ref(),
            "program/dispatch",
            &[Value::string("Desk.Notes.ADD_NOTE"), Value::Null],
        )
        .unwrap_err();
        assert!(failure.message.contains("not shared"), "{}", failure.message);
        let other = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/read", &[]).unwrap_err();
        assert_eq!(other.message, "no substrate host configured for program/read", "control: other ops keep the kernel's message");
    }

    fn ticking_program() -> orbital_core::OrbitalSchema {
        ticking_program_every(1000)
    }

    fn ticking_program_every(interval: u64) -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Clock",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Clock",
                "entity": { "name": "Beat", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "beats", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": [{
                    "name": "Pulse", "linkedEntity": "Beat",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] },
                    "ticks": [
                        { "name": "beat", "interval": interval, "runsInBackground": true, "effects": [["persist", "create", "Beat", { "n": 1 }]] },
                        { "name": "screen", "interval": interval, "effects": [["persist", "create", "Beat", { "n": 2 }]] }
                    ]
                }]
            }]
        }))
        .expect("the program parses")
    }

    fn noon() -> orbital_core::Calendar {
        orbital_core::Calendar { minute: 0, hour: 12, day: 1, month: 1, weekday: 1, minute_key: 1 }
    }

    /// The ticks the kernel's clock has due at `now`, each fired as the program's message and waited for: the pairs that ran.
    fn fired_at(host: &Host, now: u64) -> Vec<(String, String)> {
        let posted: Vec<_> = host
            .kernel()
            .due_ticks_at(now, noon)
            .into_iter()
            .filter_map(|orbital_core::TickRef { trait_name, tick }| host.kernel().post_fired_tick(&trait_name, &tick, None).1.map(|reply| (trait_name.to_string(), tick.to_string(), reply)))
            .collect();
        posted
            .into_iter()
            .map(|(trait_name, tick, reply)| {
                reply.wait().expect("the due tick runs");
                (trait_name, tick)
            })
            .collect()
    }

    /// The due ticks sent as the kernel's kept clock sends them, so each is reported and published as the program's message.
    fn sent_at(host: &Host, now: u64) {
        for orbital_core::TickRef { trait_name, tick } in host.kernel().due_ticks_at(now, noon) {
            host.kernel().send_due_tick(&trait_name, &tick);
        }
    }

    // A tick reaches a peer only through what it emits.
    #[test]
    fn c50_a_background_tick_with_no_emit_reaches_no_peer() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Clock",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Clock",
                "entity": { "name": "Note", "persistence": "runtime", "read_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Pulse", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                    "ticks": [{ "name": "beat", "interval": 3600000, "runsInBackground": true, "effects": [["log", "beat"]] }]
                }]
            }]
        }))
        .expect("the program parses");
        runtime.register_schema(schema).unwrap();
        assert!(runtime.kernel.keep_clock(), "the kernel's clock runs");
        mount_session(&runtime, "tab-peer");
        let mut peer = runtime.kernel.open_live_stream("tab-peer", None).expect("the peer's stream opens");
        let mut live = runtime.subscribe_live();
        runtime.kernel.send_due_tick("Pulse", "beat");
        runtime.kernel.settle_host_work();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(live.try_recv().is_err(), "nothing is released to the broadcast");
        let event = orbital_core::tick_event_key("beat");
        assert!(std::iter::from_fn(|| peer.next(&runtime.kernel).expect("the viewer is judged")).all(|frame| frame.item.event != event), "the peer's window holds no firing");
    }

    #[test]
    fn control_c50_a_background_ticks_emit_is_released() {
        assert_eq!(peer_item_of_a_saving_tick("string").event, "NOTE_SAVED");
    }

    /// The peers' `NOTE_SAVED` item of a background tick's persist, whose contract declares `title` as `title_type`.
    fn peer_item_of_a_saving_tick(title_type: &str) -> LiveBroadcastItem {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Clock",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Clock",
                "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{
                    "name": "Pulse", "linkedEntity": "Note",
                    "emits": [{ "event": "NOTE_SAVED", "payloadSchema": [{ "name": "title", "type": title_type }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] },
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["persist", "create", "Note", { "title": "the-claims" }, { "emit": { "success": "NOTE_SAVED" } }]] }]
                }]
            }]
        }))
        .expect("the program parses");
        runtime.register_schema(schema).unwrap();
        runtime.persistence.create("Note", &serde_json::from_value(serde_json::json!({ "title": "seed" })).unwrap()).unwrap();
        let mut live = runtime.subscribe_live();
        sent_at(&runtime, 0);
        sent_at(&runtime, 1000);
        items_of(&mut live, "NOTE_SAVED").into_iter().next().expect("the persisted push")
    }

    // G-ORBITAL-CORE-544: a peer is sent the persisted row's item, never a row its `@read` refuses.
    #[test]
    fn a_peers_live_item_loses_the_persisted_row_it_may_not_read_and_the_owners_keeps_it() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Clock",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Clock",
                "entity": { "name": "Note", "persistence": "persistent", "read_policy": ["=", "@entity.ownerId", "@user.id"], "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }] },
                "pages": [{ "name": "Notes", "path": "/", "traits": [{ "ref": "Screen" }] }],
                "traits": [{
                    "name": "Pulse", "linkedEntity": "Note",
                    "emits": [{ "event": "NOTE_SAVED", "payloadSchema": [{ "name": "ownerId", "type": "string" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] },
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["persist", "create", "Note", { "ownerId": "u1" }, { "emit": { "success": "NOTE_SAVED" } }]] }]
                }, {
                    "name": "Screen", "linkedEntity": "Note", "dispatch": "client",
                    "listens": [{ "event": "NOTE_SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Pulse" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }, { "key": "HEARD", "name": "Heard" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "notes" }]] },
                            { "from": "idle", "to": "idle", "event": "HEARD" }] }
                }]
            }]
        }))
        .expect("the program parses");
        runtime.register_schema(schema).unwrap();
        // EXEC-TICK-5: a tick of a persistent entity runs once per row, so it needs one to run over.
        runtime.persistence.create("Note", &serde_json::from_value(serde_json::json!({ "ownerId": "seed" })).unwrap()).unwrap();
        sign_in(&runtime, "tab-own", "u1");
        sign_in(&runtime, "tab-peer", "u2");
        mount_trait(&runtime, "Clock", "Screen", "tab-own");
        mount_trait(&runtime, "Clock", "Screen", "tab-peer");
        let mut owner =runtime.kernel.open_live_stream("tab-own", None).expect("the owner's stream opens");
        let mut peer = runtime.kernel.open_live_stream("tab-peer", None).expect("the peer's stream opens");
        let mut live = runtime.subscribe_live();
        sent_at(&runtime, 0);
        sent_at(&runtime, 1000);
        // The kernel fills the clients' windows before it releases an item to the broadcast.
        assert!(!items_of(&mut live, "NOTE_SAVED").is_empty(), "the persisted push is released");
        let saved = |stream: &mut orbital_core::runtime::kernel::LiveStream| loop {
            let frame = stream.next(&runtime.kernel).expect("the viewer is judged").expect("the persisted item arrives");
            if frame.item.event == "NOTE_SAVED" {
                break frame.item;
            }
        };
        let owner_of = |item: LiveBroadcastItem| item.payload.as_ref().and_then(|payload| payload.get("ownerId")).and_then(Value::as_str).map(str::to_string);
        assert_eq!(owner_of(saved(&mut peer)), None);
        assert_eq!(owner_of(saved(&mut owner)).as_deref(), Some("u1"), "control: the owner's tab is sent the row");
    }

    #[test]
    fn a_background_ticks_persisted_push_reaches_a_peer_as_written() {
        let item = peer_item_of_a_saving_tick("string");
        let title = item.payload.as_ref().and_then(|payload| payload.get("title")).and_then(Value::as_str);
        assert_eq!(title, Some("the-claims"), "{item:?}");
    }

    // P-058 L4: the timer's pass only finds the due ticks; each runs as the program's own message and is reported as an
    // owner's message is.
    #[test]
    fn the_timers_pass_sends_each_due_tick_as_the_programs_message() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(ticking_program()).unwrap();
        runtime.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 0 })).unwrap()).unwrap();
        runtime.tap_completions();
        sent_at(&runtime, 0);
        sent_at(&runtime, 1000);
        let beats = || -> Vec<f64> {
            runtime.persistence.list("Beat").unwrap().iter().filter_map(|r| serde_json::to_value(r).unwrap()["n"].as_f64()).collect()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !beats().contains(&1.0) || runtime.kernel.owner_work_in_flight() {
            assert!(std::time::Instant::now() < deadline, "the due tick never ran: {:?}", beats());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let ns = beats();
        assert_eq!(ns.iter().filter(|n| **n == 1.0).count(), 1, "{ns:?}");
        assert!(!ns.contains(&2.0), "control: `screen` is a client's tick: {ns:?}");
        let reported: Vec<String> = runtime.take_completions().into_iter().map(|completion| completion.event).collect();
        assert_eq!(reported, [orbital_core::tick_event_key("beat")], "the tick was not run and reported as the program's message");
    }

    #[test]
    fn the_embedded_servers_tick_pass_selects_what_the_native_hosts_does() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(ticking_program()).unwrap();
        let server = orbital_core::embed::EmbeddedServer::new(ticking_program(), orbital_core::runtime::config::HostScheduler::CallingThread).unwrap();
        let due = |now: u64| -> Vec<(String, String)> { server.tick_pass(now).into_iter().flat_map(|(_, fired)| fired).map(|f| (f.trait_name, f.tick)).collect() };
        for now in [0, 400] {
            assert!(fired_at(&host, now).is_empty() && due(now).is_empty(), "now {now}");
        }
        assert_eq!(
            due(1000),
            fired_at(&host, 1000),
            "with no mount the same background tick fires on both, and `screen` (a client's tick) on neither"
        );
        server.mount_client("tab-1", "Clock", vec!["Pulse".to_string()]);
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Clock", "event": "INIT", "clientId": "tab-1", "mount": [{ "trait": "Pulse", "event": "INIT" }] })).unwrap() else { panic!() };
        host.begin_leg(&serde_json::from_value(serde_json::json!({})).unwrap(), &options).unwrap_or_else(|f| panic!("the mount leg begins: {}", f.0));
        assert_eq!(due(2000), fired_at(&host, 2000), "the first pass after a mount only captures the client's tick");
        assert_eq!(
            due(3000),
            [("Pulse".to_string(), "beat".to_string()), ("Pulse".to_string(), "screen".to_string())],
            "control: a mounted trait's client tick is the server's too"
        );
        assert_eq!(fired_at(&host, 3000), [("Pulse".to_string(), "beat".to_string()), ("Pulse".to_string(), "screen".to_string())], "the native host records the client's mount as the embedded server does (EXEC-TICK-6)");
        server.tick_pause();
        assert!(server.tick_paused() && due(9000).is_empty());
        server.tick_resume();
        assert!(!server.tick_paused());
    }

    /// A store whose updates fail with the disk's error when `fail_update`, with a conditional write only when
    /// `conditional`, and whose creates are counted.
    struct DiskFailsOnUpdate {
        rows: DriverAdapter,
        creates: std::sync::atomic::AtomicUsize,
        fail_update: bool,
        conditional: bool,
    }

    impl orbital_core::effects::executor::PersistenceHandler for DiskFailsOnUpdate {
        fn bind_held_read<'a>(&self, directives: &[&Value], ctx: &'a orbital_core::BindingContext) -> Result<std::borrow::Cow<'a, orbital_core::BindingContext>, orbital_core::runtime::entity_access::ReadFault> {
            Ok(orbital_core::runtime::entity_access::without_memberships(directives, ctx))
        }

        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.creates.fetch_add(1, Ordering::SeqCst);
            self.rows.create(entity_type, data)
        }
        fn read(&self, entity_type: &str, id: &str) -> Result<Value, String> {
            self.rows.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Value>, String> {
            self.rows.find(entity_type, id)
        }
        fn update(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            if self.fail_update {
                return Err("I/O error: disk full".to_string());
            }
            self.rows.update(entity_type, id, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.rows.delete(entity_type, id)
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Value>, String> {
            self.rows.list(entity_type)
        }
        fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
            if !self.conditional {
                return None;
            }
            if self.fail_update {
                return Some(Err("I/O error: disk full".to_string()));
            }
            self.rows.write_where(op)
        }
    }

    impl PersistenceAdapter for DiskFailsOnUpdate {
        fn count(&self, entity_type: &str) -> Result<usize, String> {
            self.rows.count(entity_type)
        }
        fn exists(&self, entity_type: &str, id: &str) -> Result<bool, String> {
            self.rows.exists(entity_type, id)
        }
        fn get_many(&self, entity_type: &str, ids: &[&str]) -> Result<Vec<Value>, String> {
            self.rows.get_many(entity_type, ids)
        }
        fn delete_all(&self, entity_type: &str) -> Result<usize, String> {
            if self.fail_update {
                return Err("I/O error: disk full".to_string());
            }
            self.rows.delete_all(entity_type)
        }
        fn entity_types(&self) -> Vec<String> {
            self.rows.entity_types()
        }
    }

    #[test]
    fn a_failed_clear_is_its_callers_error() {
        use orbital_core::runtime::entity_source::EntitySource as _;
        use orbital_core::effects::executor::PersistenceHandler as _;
        let row: Value = serde_json::from_value(serde_json::json!({ "id": "r1" })).unwrap();
        for fail in [true, false] {
            let store = Arc::new(DiskFailsOnUpdate { rows: DriverAdapter::memory(), creates: Default::default(), fail_update: fail, conditional: true });
            store.rows.create("Beat", &row).unwrap();
            let cleared = PersistenceEntitySource::new(store).clear();
            assert_eq!(cleared.is_err(), fail, "{cleared:?}");
        }
    }

    #[test]
    fn a_failed_update_is_the_writes_error_never_a_create() {
        use orbital_core::runtime::entity_source::EntitySource as _;
        use orbital_core::effects::executor::PersistenceHandler as _;
        let row = |n: f64| -> Value { serde_json::from_value(serde_json::json!({ "id": "r1", "n": n })).unwrap() };
        let store = Arc::new(DiskFailsOnUpdate { rows: DriverAdapter::memory(), creates: Default::default(), fail_update: true, conditional: true });
        store.rows.create("Beat", &row(1.0)).unwrap();
        let source = PersistenceEntitySource::new(store.clone());
        let failed = source.write("Beat", "r1", &row(2.0)).expect_err("the disk's error is the write's");
        assert!(failed.contains("disk full"), "{failed}");
        assert_eq!(store.creates.load(Ordering::SeqCst), 0, "a failed update must not become a create");
        let control = Arc::new(DiskFailsOnUpdate { rows: DriverAdapter::memory(), creates: Default::default(), fail_update: false, conditional: true });
        let source = PersistenceEntitySource::new(control.clone());
        control.rows.create("Beat", &row(1.0)).unwrap();
        source.write("Beat", "r1", &row(4.0)).expect("control: a write to a present row updates it");
        assert_eq!(control.creates.load(Ordering::SeqCst), 0, "control: an update of a present row writes it in place");
    }

    #[test]
    fn an_update_of_a_row_that_does_not_exist_answers_not_found_and_creates_nothing() {
        use orbital_core::runtime::entity_source::EntitySource as _;
        use orbital_core::effects::executor::PersistenceHandler as _;
        let row = |n: f64| -> Value { serde_json::from_value(serde_json::json!({ "id": "fresh", "n": n })).unwrap() };
        let store = Arc::new(DiskFailsOnUpdate { rows: DriverAdapter::memory(), creates: Default::default(), fail_update: false, conditional: true });
        let source = PersistenceEntitySource::new(store.clone());
        let missing = source.write("Beat", "fresh", &row(3.0)).expect_err("an absent row is not updated");
        assert_eq!(missing, "Entity not found: Beat:fresh");
        assert_eq!(store.creates.load(Ordering::SeqCst), 0, "the host never turns an update into a create");
        assert!(store.rows.list("Beat").unwrap().is_empty(), "nothing was created");
    }

    #[test]
    fn control_an_update_of_an_existing_row_writes_it() {
        use orbital_core::runtime::entity_source::EntitySource as _;
        use orbital_core::effects::executor::PersistenceHandler as _;
        let row = |n: f64| -> Value { serde_json::from_value(serde_json::json!({ "id": "r1", "n": n })).unwrap() };
        let store = Arc::new(DiskFailsOnUpdate { rows: DriverAdapter::memory(), creates: Default::default(), fail_update: false, conditional: true });
        store.rows.create("Beat", &row(1.0)).unwrap();
        let source = PersistenceEntitySource::new(store.clone());
        let written = source.write("Beat", "r1", &row(5.0)).expect("a present row updates");
        assert_eq!(serde_json::to_value(&written).unwrap()["n"], 5.0);
        assert_eq!(store.creates.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_update_on_a_store_with_no_conditional_write_fails_and_leaves_the_row() {
        use orbital_core::runtime::entity_source::EntitySource as _;
        use orbital_core::effects::executor::PersistenceHandler as _;
        let row = |n: f64| -> Value { serde_json::from_value(serde_json::json!({ "id": "r1", "n": n })).unwrap() };
        let store = Arc::new(DiskFailsOnUpdate { rows: DriverAdapter::memory(), creates: Default::default(), fail_update: false, conditional: false });
        store.rows.create("Beat", &row(1.0)).unwrap();
        let source = PersistenceEntitySource::new(store.clone());
        let failed = source.write("Beat", "r1", &row(2.0)).expect_err("no second, non-atomic write path");
        assert!(failed.contains("no conditional write"), "{failed}");
        let kept = store.rows.find("Beat", "r1").unwrap().unwrap();
        assert_eq!(serde_json::to_value(&kept).unwrap()["n"], 1.0);
        assert_eq!(store.creates.load(Ordering::SeqCst), 0);
    }

    fn ask(runtime: &Host, op: &str, args: &[serde_json::Value]) -> Result<serde_json::Value, String> {
        let args: Vec<Value> = args.iter().map(|a| serde_json::from_value(a.clone()).unwrap()).collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), op, &args)
            .map(|v| orbital_core::json_value::value_to_json(&v))
            .map_err(|f| f.message)
    }

    /// `program` with a trait that asks `program/tick` with `args` when it hears `GO`.
    fn asking_ticks(program: orbital_core::OrbitalSchema, args: &[serde_json::Value]) -> orbital_core::OrbitalSchema {
        let mut effect = vec![serde_json::json!("program/tick")];
        effect.extend_from_slice(args);
        effect.push(serde_json::json!({ "emit": { "success": "TICKED", "failure": "REFUSED" } }));
        let mut program = serde_json::to_value(program).unwrap();
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "Asker", "linkedEntity": "Beat",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                { "from": "idle", "to": "idle", "event": "TICKED" },
                { "from": "idle", "to": "idle", "event": "REFUSED" }] }
        }));
        serde_json::from_value(program).unwrap()
    }

    /// Dispatch `GO` and answer what `program/tick` came back with: the success value, or the failure's payload.
    fn tick_asked(runtime: &Host) -> Result<serde_json::Value, String> {
        let outcomes = runtime.dispatch(None, "Asker", orbital_core::RUNTIME_SINGLETON, "GO", Value::Null).map_err(|e| e.to_string())?;
        let (_, heard) = outcomes.iter().find(|(_, r)| matches!(r.event.as_deref(), Some("TICKED" | "REFUSED"))).expect("the ask is answered");
        let payload = orbital_core::json_value::value_to_json(&heard.payload);
        match heard.event.as_deref() {
            Some("TICKED") => Ok(payload["value"].clone()),
            _ => Err(payload.to_string()),
        }
    }

    #[test]
    fn a_program_tick_runs_one_pass_and_answers_the_background_ticks_that_ran() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(asking_ticks(ticking_program_every(10), &[])).unwrap();
        runtime.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 0 })).unwrap()).unwrap();
        assert_eq!(tick_asked(&runtime).unwrap(), serde_json::json!({ "ran": [] }), "the first pass only captures the clock");
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert_eq!(
            tick_asked(&runtime).unwrap(),
            serde_json::json!({ "ran": [{ "trait": "Pulse", "tick": "beat" }] }),
            "control: `screen` is a client's tick and never runs on a pass"
        );
        let ns: Vec<f64> =
            runtime.persistence.list("Beat").unwrap().iter().filter_map(|r| serde_json::to_value(r).unwrap()["n"].as_f64()).collect();
        assert_eq!(ns.iter().filter(|n| **n == 1.0).count(), 1, "the pass ran the background tick once over its row: {ns:?}");
        assert!(!ns.contains(&2.0), "{ns:?}");
        let stray = Host::new(Arc::new(DriverAdapter::memory())).shared();
        stray.register_schema(asking_ticks(ticking_program_every(10), &[serde_json::json!(5)])).unwrap();
        assert!(tick_asked(&stray).unwrap_err().contains("takes no arguments"), "edge: a stray argument");
    }

    #[test]
    fn a_guest_tick_pass_still_answers_every_due_tick_in_due_order() {
        let mut program = serde_json::to_value(ticking_program_every(10)).unwrap();
        program["orbitals"][0]["traits"][0]["ticks"] = serde_json::json!([
            { "name": "beat", "interval": 10, "runsInBackground": true, "effects": [["persist", "create", "Beat", { "n": 1 }]] },
            { "name": "bell", "interval": 10, "runsInBackground": true, "effects": [["persist", "create", "Beat", { "n": 3 }]] }
        ]);
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(asking_ticks(serde_json::from_value(program).unwrap(), &[])).unwrap();
        runtime.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 0 })).unwrap()).unwrap();
        assert_eq!(tick_asked(&runtime).unwrap(), serde_json::json!({ "ran": [] }), "control: the first pass only captures the clock");
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert_eq!(
            tick_asked(&runtime).unwrap(),
            serde_json::json!({ "ran": [{ "trait": "Pulse", "tick": "beat" }, { "trait": "Pulse", "tick": "bell" }] })
        );
        let ns: Vec<f64> = runtime.persistence.list("Beat").unwrap().iter().filter_map(|r| serde_json::to_value(r).unwrap()["n"].as_f64()).collect();
        // `bell` is sent once `beat` has ended, so it runs once per row then held: the seeded one and `beat`'s (EXEC-TICK-5).
        let ran = |n: f64| ns.iter().filter(|held| **held == n).count();
        assert_eq!((ran(1.0), ran(3.0)), (1, 2), "{ns:?}");
    }

    fn owned_notes(runtime: &Host) {
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "ResolveApp",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Notes",
                "entity": { "name": "Note", "persistence": "persistent", "create_policy": true, "update_policy": true, "delete_policy": true, "read_policy": ["=", ["object/get", "@entity", "ownerId"], "@user.id"],
                    "fields": [{ "name": "id", "type": "string", "primaryKey": true }, { "name": "ownerId", "type": "string" }] },
                "traits": [{ "name": "NoteBrowse", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "LIST" }] } }],
                "pages": []
            }]
        }))
        .unwrap();
        runtime.register_schema(schema).unwrap();
        for (id, owner) in [("a1", "alice"), ("a2", "alice"), ("b1", "bob")] {
            runtime.persistence.create("Note", &serde_json::from_value(serde_json::json!({ "id": id, "ownerId": owner })).unwrap()).unwrap();
        }
    }

    #[test]
    fn a_program_resolve_rows_answers_only_the_rows_the_named_sessions_identity_may_read() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        owned_notes(&runtime);
        sign_in(&runtime, "s-alice", "alice");
        sign_in(&runtime, "s-bob", "bob");
        let reference = serde_json::json!({ "entityType": "Note", "ids": ["a1", "b1", "a2"], "total": 3, "query": {} });
        let ids = |page: serde_json::Value| -> Vec<String> {
            page["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect()
        };
        let alice = ask(&runtime, "program/resolve-rows", &[reference.clone(), serde_json::json!({ "clientId": "s-alice" })]).unwrap();
        assert_eq!(ids(alice.clone()), ["a1", "a2"], "the named session's identity: {alice}");
        assert_eq!(alice["total"], 2);
        let bob = {
            let _held = runtime.kernel.host_turn(Some("s-alice"));
            ask(&runtime, "program/resolve-rows", &[reference.clone(), serde_json::json!({ "clientId": "s-bob" })]).unwrap()
        };
        assert_eq!(ids(bob), ["b1"], "control: another session reads its own rows, whatever session the thread entered");
        let anonymous = {
            let _held = runtime.kernel.host_turn(Some("s-alice"));
            ask(&runtime, "program/resolve-rows", &[reference.clone()]).unwrap()
        };
        assert_eq!(ids(anonymous), Vec::<String>::new(), "control: an ask naming no session is the program's, the anonymous viewer, even on a thread that entered one");
        assert!(ask(&runtime, "program/resolve-rows", &[serde_json::json!({ "entityType": "Note" })]).unwrap_err().contains("reference"), "edge: a malformed reference");
        let malformed: Vec<Value> = [serde_json::json!({ "entityType": "Note" })].iter().map(|a| serde_json::from_value(a.clone()).unwrap()).collect();
        let refused = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/resolve-rows", &malformed).unwrap_err();
        let error = orbital_core::json_value::value_to_json(&refused.errors[0]);
        assert_eq!((error["code"].as_str(), error["status"].as_u64()), (Some("INVALID_REQUEST"), Some(400)), "a malformed reference is the caller's 400: {error}");
        let unasked: Vec<Value> = [serde_json::json!({ "entityType": "Nothing", "ids": [], "total": 0, "query": {} })].iter().map(|a| serde_json::from_value(a.clone()).unwrap()).collect();
        if let Err(failure) = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/resolve-rows", &unasked) {
            assert!(failure.errors.is_empty(), "control: a failure that is not the reference's shape names no status: {:?}", failure.errors);
        }
        let named = |client: serde_json::Value| ask(&runtime, "program/resolve-rows", &[reference.clone(), serde_json::json!({ "clientId": client })]);
        assert_eq!(ids(named(serde_json::json!("s-alice")).unwrap()), ["a1", "a2"], "clientId names the session whose identity resolves, from any thread");
        assert_eq!(ids(named(serde_json::json!("s-bob")).unwrap()), ["b1"], "control: another clientId reads its own rows");
        {
            let _held = runtime.kernel.host_turn(Some("s-bob"));
            assert_eq!(ids(named(serde_json::json!("s-alice")).unwrap()), ["a1", "a2"], "control: clientId wins over the asking thread's session");
        }
        assert!(named(serde_json::json!(7)).unwrap_err().contains("clientId"), "edge: clientId is text");
        assert!(ask(&runtime, "program/resolve-rows", &[reference.clone(), serde_json::json!({ "viewer": { "id": "alice" } })]).unwrap_err().contains("clientId"), "edge: a viewer option is refused");
        assert!(ask(&runtime, "program/resolve-rows", &[reference, serde_json::json!({ "id": "alice" })]).unwrap_err().contains("clientId"), "edge: a viewer argument is no longer taken");
    }

    fn hooked_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Hooked",
            "inbound": ["hook"],
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Hooked",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "status", "type": "number" }, { "name": "body", "type": "string" }, { "name": "got", "type": "string" }, { "name": "location", "type": "string" }] },
                "traits": [{
                    "name": "Caller", "linkedEntity": "Run",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                        "events": [{ "key": "GO", "name": "Go" }, { "key": "DONE", "name": "Done" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", { "inbound": "@payload.hook", "body": "{}", "headers": {} }, { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.status", "@payload.value.status"], ["set", "@entity.body", "@payload.value.body"], ["set", "@entity.location", ["object/get", ["default", "@payload.value.headers", {}], "location", ""]]] },
                            { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload.error"]] }]
                    }
                }, {
                    "name": "Hook", "linkedEntity": "Run",
                    "emits": [{ "event": "PING_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PING", "inbound": { "name": "hook", "answers": "PING_ANSWERED" } }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [["emit", "PING_ANSWERED", { "status": 201, "body": "pong", "headers": { "location": "/runs/1" } }]] }]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    /// What `Caller` recorded: the delivery's `{ status, body }` (the completion's `result`) once done, else the failure.
    fn answered(snapshot: &orbital_core::TraitSnapshot) -> serde_json::Value {
        let row = serde_json::to_value(&snapshot.entity).unwrap();
        if snapshot.state == "done" {
            serde_json::json!({ "status": row["status"], "body": row["body"] })
        } else {
            row["got"].clone()
        }
    }

    /// A `Caller` that delivers `{ inbound: "who", clientId? }` and a `who` hook answering `@user.id` as its body.
    /// [`who_hook_program`] shaped as an MCP server is: the hook trait and the trait that reads `@user` both sit on a
    /// boot page, and the identity travels from one to the other and back before the hook answers.
    fn who_hook_boot_program(client: Option<&str>) -> orbital_core::OrbitalSchema {
        let mut program = serde_json::to_value(who_hook_program(client)).unwrap();
        let orbital = &mut program["orbitals"][0];
        let traits = orbital["traits"].as_array_mut().unwrap();
        traits[1] = serde_json::json!({
            "name": "Who", "linkedEntity": "WhoRun",
            "emits": [{ "event": "WHO_ANSWERED" }, { "event": "ASK" }],
            "listens": [{ "event": "BACK", "triggers": "REPLY", "source": { "kind": "trait", "trait": "Tools" } }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "WHO", "inbound": { "name": "who", "answers": "WHO_ANSWERED" } }, { "key": "REPLY", "name": "Reply" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "WHO", "effects": [["emit", "ASK", {}]] },
                    { "from": "idle", "to": "idle", "event": "REPLY", "effects": [["emit", "WHO_ANSWERED", { "status": 200, "body": "@payload.id" }]] }]
            }
        });
        traits.push(serde_json::json!({
            "name": "Tools", "linkedEntity": "WhoRun",
            "emits": [{ "event": "BACK" }],
            "listens": [{ "event": "ASK", "triggers": "TOOL", "source": { "kind": "trait", "trait": "Who" } }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "TOOL", "name": "Tool" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "TOOL", "effects": [["emit", "BACK", { "id": "@user.id" }]] }]
            }
        }));
        orbital["pages"] = serde_json::json!([
            { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Who" }, { "ref": "Tools" }] },
            { "name": "Home", "path": "/", "traits": [{ "ref": "Caller" }] }]);
        serde_json::from_value(program).expect("the program parses")
    }

    fn who_hook_program(client: Option<&str>) -> orbital_core::OrbitalSchema {
        let mut delivery = serde_json::json!({ "inbound": "who", "body": "{}", "headers": {} });
        if let Some(client) = client {
            delivery["clientId"] = serde_json::json!(client);
        }
        serde_json::from_value(serde_json::json!({
            "name": "WhoHooked",
            "inbound": ["who"],
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "WhoHooked",
                "entity": { "name": "WhoRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "status", "type": "number" }, { "name": "body", "type": "string" }, { "name": "got", "type": "string" }] },
                "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{
                    "name": "Caller", "linkedEntity": "WhoRun",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                        "events": [{ "key": "GO", "name": "Go" }, { "key": "DONE", "name": "Done" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", delivery, { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.status", "@payload.value.status"], ["set", "@entity.body", "@payload.value.body"]] },
                            { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload.error"]] }]
                    }
                }, {
                    "name": "Who", "linkedEntity": "WhoRun",
                    "emits": [{ "event": "WHO_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "WHO", "inbound": { "name": "who", "answers": "WHO_ANSWERED" } }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "WHO", "effects": [["emit", "WHO_ANSWERED", { "status": 200, "body": "@user.id" }]] }]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    /// Run `Caller.GO` of [`who_hook_program`] in `asker`'s mounted session (else a signed-out `s-caller`), after
    /// signing `s-alice` in as alice.
    fn go_who(client: Option<&str>, asker: Option<&str>) -> (String, serde_json::Value) {
        go_who_in(who_hook_program(client), asker)
    }

    fn go_who_in(program: orbital_core::OrbitalSchema, asker: Option<&str>) -> (String, serde_json::Value) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(program).unwrap();
        sign_in(&runtime, "s-alice", "alice");
        let asker = asker.unwrap_or("s-caller");
        mount_session(&runtime, asker);
        let (tx, rx) = std::sync::mpsc::channel();
        let (inner, thread_asker) = (Arc::clone(&runtime), asker.to_string());
        std::thread::spawn(move || {
            let _ = tx.send(inner.dispatch(Some(&thread_asker), "Caller", "default", "GO", Value::object(ValueMap::default())).map(|_| ()));
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the nested delivery returns").unwrap();
        let snapshot = runtime.kernel.host_turn(Some(asker)).snapshot_trait("Caller", Some("default"));
        (snapshot.state.clone(), answered(&snapshot))
    }

    #[test]
    fn q1_a_hook_with_no_client_is_judged_signed_out() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(who_hook_program(None)).unwrap();
        sign_in(&runtime, "s-alice", "alice");
        let answer = runtime.deliver_inbound("who", [], "{}");
        assert_eq!((answer.status, answer.body.as_str()), (200, "anonymous"));
    }

    /// `Notes.SAVE`, an input of `tab-1` that persists a note: the pushed `NOTE_SAVED` item.
    fn pushed_item_of_an_input() -> LiveBroadcastItem {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Desk",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{
                    "name": "Notes", "linkedEntity": "Note",
                    "emits": [{ "event": "NOTE_SAVED", "payloadSchema": [{ "name": "title", "type": "string" }] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "SAVE", "name": "Save", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Note", { "title": "t" }, { "emit": { "success": "NOTE_SAVED" } }]] }]
                    }
                }]
            }]
        }))
        .expect("the program parses");
        runtime.register_schema(schema).unwrap();
        mount_session(&runtime, "tab-1");
        let mut live = runtime.subscribe_live();
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Desk", "targetTrait": "Notes", "event": "SAVE", "input": true, "clientId": "tab-1" })).unwrap();
        items_of(&mut live, "NOTE_SAVED").into_iter().next().expect("the input's write is pushed")
    }

    #[test]
    fn q14_an_input_dispatch_is_attributed_to_its_client() {
        let item = pushed_item_of_an_input();
        assert_eq!(item.origin_client_id.as_deref(), Some("tab-1"), "{item:?}");
    }

    #[test]
    fn control_c18_an_inputs_row_writes_reach_other_clients() {
        assert!(pushed_item_of_an_input().addressed_to(Some("tab-2")));
    }

    #[test]
    fn an_inbound_delivery_naming_a_session_runs_as_that_sessions_identity() {
        let (state, answer) = go_who(Some("s-alice"), None);
        assert_eq!(state, "done", "{answer}");
        assert_eq!(answer["body"], "alice", "the hook reads the named session's identity: {answer}");
        let (state, answer) = go_who(None, None);
        assert_eq!(state, "done", "{answer}");
        assert_eq!(answer["body"], "anonymous", "control: a delivery naming no session runs as no one: {answer}");
        let (state, answer) = go_who(Some("s-unknown"), None);
        assert_eq!(state, "done", "{answer}");
        assert_eq!(answer["body"], "anonymous", "edge: a session nobody signed in to is the anonymous viewer: {answer}");
        let mut ungranted = serde_json::to_value(who_hook_program(Some("s-alice"))).unwrap();
        ungranted["orbitals"][0].as_object_mut().unwrap().remove("osGrants");
        let (state, refused) = go_who_in(serde_json::from_value(ungranted).unwrap(), Some("s-mallory"));
        assert_eq!(state, "failed", "edge: a step without the grant may not name another session: {refused}");
        assert!(refused.as_str().is_some_and(|e| e.contains("needs the grant")), "{refused}");
    }

    #[test]
    fn an_inbound_delivery_naming_a_session_keeps_its_identity_across_boot_traits() {
        let (state, answer) = go_who_in(who_hook_boot_program(Some("s-alice")), None);
        assert_eq!(state, "done", "{answer}");
        assert_eq!(answer["body"], "alice", "a boot trait the hook asks reads the named session's identity: {answer}");
        let (state, answer) = go_who_in(who_hook_boot_program(None), None);
        assert_eq!(state, "done", "{answer}");
        assert_eq!(answer["body"], "anonymous", "control: a delivery naming no session is anonymous: {answer}");
    }

    fn store_sample_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Sample", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Notes",
                "entity": { "name": "Note", "persistence": "persistent", "read_policy": ["or", ["=", "@user.program", true], ["!=", "@user.id", ""]],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }] },
                "traits": [{ "name": "NoteList", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
            }, {
                "name": "Probe",
                "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Sampler", "linkedEntity": "Run",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "SAMPLE", "name": "Sample" }, { "key": "SAMPLED", "name": "Sampled" }, { "key": "REFUSED", "name": "Refused" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [["store/sample", { "entity": "Note", "fields": ["due"], "limit": 2 }, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]] },
                            { "from": "idle", "to": "idle", "event": "SAMPLED", "effects": [["set", "@entity.got", "@payload.value"]] },
                            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload.error"]] }]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    fn sample_as(asker: Option<&str>) -> serde_json::Value {
        let persistence = Arc::new(DriverAdapter::memory());
        for (id, due) in [("n1", serde_json::json!("2026-12-01")), ("n2", serde_json::json!(7)), ("n3", serde_json::json!("later"))] {
            let row: Value = serde_json::from_value(serde_json::json!({ "id": id, "due": due })).unwrap();
            persistence.create("Note", &row).unwrap();
        }
        let runtime = Host::new(persistence).shared();
        let mut program = serde_json::to_value(store_sample_program()).unwrap();
        if asker.is_none() {
            let probe = &mut program["orbitals"][1];
            probe["pages"] = serde_json::json!([{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Sampler" }] }]);
            probe["traits"][0]["config"] = serde_json::json!({ "stepOwner": { "type": "string", "default": "program" } });
            probe["traits"][0]["listens"] = serde_json::json!([{ "event": "ASKED", "triggers": "SAMPLE", "source": { "kind": "trait", "trait": "Entry" } }]);
            probe["traits"].as_array_mut().unwrap().push(serde_json::json!({
                "name": "Entry", "linkedEntity": "Run", "emits": [{ "event": "ASKED", "scope": "external" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO", "name": "Go" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ASKED", {}]] }] }
            }));
        }
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        if let Some(asker) = asker {
            mount_session(&runtime, asker);
        }
        let (target, event) = if asker.is_none() { ("Entry", "GO") } else { ("Sampler", "SAMPLE") };
        runtime.dispatch(asker, target, "default", event, Value::object(ValueMap::default())).unwrap();
        // A delivery that names no row steps the program-wide instance's singleton row.
        let (turn, row) = match asker {
            Some(asker) => (runtime.kernel.host_turn(Some(asker)), Some("default")),
            None => (runtime.kernel.program_turn(), None),
        };
        serde_json::to_value(&turn.snapshot_trait("Sampler", row).entity).unwrap()
    }

    #[test]
    fn a_program_step_samples_the_native_store_raw_and_bounded_and_a_client_is_refused() {
        let state = sample_as(None);
        let cells = state["got"]["cells"].as_array().cloned().unwrap_or_default();
        assert_eq!(cells.len(), 2, "the limit bounds the rows read: {state}");
        assert!(cells.iter().all(|cell| cell["entity"] == "Note" && cell["field"] == "due"), "{state}");
        let state = sample_as(Some("tab-1"));
        assert!(state["refused"].as_str().is_some_and(|e| e.contains("not-program-session")), "{state}");
        assert!(state.get("got").is_none_or(serde_json::Value::is_null), "control: a refused client reads no cell: {state}");
    }

    fn go_hook(hook: &str) -> (String, serde_json::Value) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(hooked_program()).unwrap();
        mount_session(&runtime, "tab");
        let (tx, rx) = std::sync::mpsc::channel();
        let (inner, hook) = (Arc::clone(&runtime), hook.to_string());
        std::thread::spawn(move || {
            let payload: Value = serde_json::from_value(serde_json::json!({ "hook": hook })).unwrap();
            let _ = tx.send(inner.dispatch(Some("tab"), "Caller", "default", "GO", payload).map(|_| ()));
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the nested delivery returns").unwrap();
        let snapshot = runtime.kernel.host_turn(Some("tab")).snapshot_trait("Caller", Some("default"));
        (snapshot.state.clone(), answered(&snapshot))
    }

    #[test]
    fn an_inbound_program_dispatch_answers_the_handlers_headers() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(hooked_program()).unwrap();
        mount_session(&runtime, "tab");
        let (tx, rx) = std::sync::mpsc::channel();
        let inner = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let payload: Value = serde_json::from_value(serde_json::json!({ "hook": "hook" })).unwrap();
            let _ = tx.send(inner.dispatch(Some("tab"), "Caller", "default", "GO", payload).map(|_| ()));
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the nested delivery returns").unwrap();
        let snapshot = runtime.kernel.host_turn(Some("tab")).snapshot_trait("Caller", Some("default"));
        let row = serde_json::to_value(&snapshot.entity).unwrap();
        assert_eq!(snapshot.state, "done", "{row}");
        assert_eq!(row["location"], "/runs/1", "the handler's headers reach the caller: {row}");
        let (_, refused) = go_hook("nope");
        assert_eq!(refused["status"], 404, "control: a refusal still answers without headers: {refused}");
    }

    #[test]
    fn an_inbound_program_dispatch_delivers_to_the_handler_and_answers_its_status_and_body() {
        let (state, answer) = go_hook("hook");
        assert_eq!(state, "done", "{answer}");
        assert_eq!(answer, serde_json::json!({ "status": 201, "body": "pong" }));
        let (state, refused) = go_hook("nope");
        assert_eq!(state, "done", "control: an undeclared hook is the kernel's refusal, answered: {refused}");
        assert_eq!(refused["status"], 404, "{refused}");
    }

    /// [`hooked_program`] asking with a `key`, plus a `silent` hook whose handler answers nothing.
    fn keyed_hooked_program() -> orbital_core::OrbitalSchema {
        let mut program = serde_json::to_value(hooked_program()).unwrap();
        program["inbound"] = serde_json::json!(["hook", "silent"]);
        program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"][0][2]["key"] = serde_json::json!("hook-1");
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "Silent", "linkedEntity": "Run",
            "emits": [{ "event": "HUSH_ANSWERED" }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "HUSH", "inbound": { "name": "silent", "answers": "HUSH_ANSWERED" } }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "HUSH", "effects": [] }]
            }
        }));
        serde_json::from_value(program).expect("the keyed program parses")
    }

    /// `GO` asks `program/dispatch { inbound: hook }` with a key: the delivery runs after `GO` commits, as a dispatch
    /// of its own, and its answer arrives as `DONE` (the std HTTP server's `POST /api/hooks/:name`).
    fn go_keyed_hook(hook: &str) -> (String, serde_json::Value) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(keyed_hooked_program()).unwrap();
        mount_session(&runtime, "tab");
        let payload: Value = serde_json::from_value(serde_json::json!({ "hook": hook })).unwrap();
        runtime.dispatch(Some("tab"), "Caller", "default", "GO", payload).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let snapshot = runtime.kernel.host_turn(Some("tab")).snapshot_trait("Caller", Some("default"));
            let answer = answered(&snapshot);
            let recorded = if snapshot.state == "done" { !answer["status"].is_null() } else { !answer.is_null() };
            if snapshot.state != "idle" && recorded {
                return (snapshot.state.clone(), answer);
            }
            assert!(std::time::Instant::now() < deadline, "the keyed delivery never completed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_keyed_inbound_program_dispatch_answers_the_handlers_status_and_body() {
        let (state, answer) = go_keyed_hook("hook");
        assert_eq!((state.as_str(), answer), ("done", serde_json::json!({ "status": 201, "body": "pong" })));
    }

    #[test]
    fn control_a_keyed_inbound_dispatch_to_an_undeclared_hook_answers_404() {
        let (state, refused) = go_keyed_hook("nope");
        assert_eq!(state, "done", "the refusal is an answer, not a failure: {refused}");
        assert_eq!(refused, serde_json::json!({ "status": 404, "body": "{\"error\":\"Unknown hook provider: nope\"}" }));
    }

    #[test]
    fn control_a_keyed_inbound_dispatch_whose_handler_never_answers_is_500_inbound_unanswered() {
        let (state, unanswered) = go_keyed_hook("silent");
        assert_eq!(state, "done", "{unanswered}");
        assert_eq!(unanswered["status"], 500, "{unanswered}");
        let body: serde_json::Value = serde_json::from_str(unanswered["body"].as_str().expect("the body is text")).expect("the body is JSON");
        assert_eq!((body["code"].as_str(), body["trait"].as_str()), (Some("inbound-unanswered"), Some("Silent")), "{body}");
    }

    /// EXEC-CALL-1, EXEC-DIST-9: the same kernel failure is the same `(code, status)` on every host; the node host's twin is
    /// `hosts/node/test/kernel-refusal.test.ts`.
    #[test]
    fn a_kernel_failure_answers_its_own_code_and_status_and_an_internal_fault_the_generic_one() {
        let control = host_error(KernelError::Internal("boom".to_string())).refusal();
        assert_eq!((control.code, control.status), ("EVENT_PROCESSING_ERROR", 500), "control: an internal fault keeps the generic code");
        let ended = dispatch_host_error(DispatchError::Down(orbital_core::runtime::resumable::Down::Crashed("the dispatch panicked".to_string())));
        assert_eq!((ended.refusal().code, ended.kind()), ("DISPATCH_CRASHED", orbital_core::failure::FailureKind::Crashed), "a crash is told as a crash");
    }

    #[test]
    fn every_kernel_failure_answers_the_code_and_status_the_kernels_table_names() {
        for failure in [
            KernelError::TraitNotFound("Ghost".to_string()),
            KernelError::PayloadInvalid("bad".to_string()),
            KernelError::Internal("boom".to_string()),
        ] {
            let table = failure.refusal();
            let error = host_error(failure);
            assert_eq!(error.refusal(), table, "{error}");
        }
        assert_eq!(host_error(KernelError::TraitNotFound("Ghost".to_string())).refusal(), Refusal::TRAIT_NOT_FOUND);
        assert_eq!((Refusal::TRAIT_NOT_FOUND.code, Refusal::TRAIT_NOT_FOUND.status), ("TRAIT_NOT_FOUND", 404));
        assert_eq!(host_error(KernelError::PayloadInvalid("bad".to_string())).refusal().status, 400);
    }

    /// A hook whose handler asks a keyed `program/dispatch` of a sibling's input: the handler answers either inside that
    /// dispatch's cascade (it listens for what the sibling emits) or from the call's own completion.
    fn relay_program(answer_in_cascade: bool) -> orbital_core::OrbitalSchema {
        let answer = |body: &str| serde_json::json!([["emit", "ASK_ANSWERED", { "status": 200, "body": body }]]);
        let (on_seen, on_worked) = if answer_in_cascade { (answer("cascade"), serde_json::json!([])) } else { (serde_json::json!([]), answer("completion")) };
        serde_json::from_value(serde_json::json!({
            "name": "Relay",
            "inbound": ["ask"],
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Relay",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Agent", "linkedEntity": "Run",
                    "emits": [{ "event": "ASK_ANSWERED" }],
                    "listens": [{ "event": "WORK_DONE", "triggers": "WORK_SEEN", "source": { "kind": "trait", "trait": "Worker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }],
                        "events": [{ "key": "ASK", "inbound": { "name": "ask", "answers": "ASK_ANSWERED" } }, { "key": "WORK_SEEN" }, { "key": "WORKED" }, { "key": "WORK_FAILED" }],
                        "transitions": [
                            { "from": "idle", "to": "waiting", "event": "ASK", "effects": [["program/dispatch", "Relay.Worker.WORK", {}, { "key": "work-1", "emit": { "success": "WORKED", "failure": "WORK_FAILED" } }]] },
                            { "from": "waiting", "to": "waiting", "event": "WORK_SEEN", "effects": on_seen },
                            { "from": "waiting", "to": "idle", "event": "WORKED", "effects": on_worked },
                            { "from": "waiting", "to": "idle", "event": "WORK_FAILED", "effects": [["emit", "ASK_ANSWERED", { "status": 500, "body": "@payload.error" }]] }]
                    }
                }, {
                    "name": "Worker", "linkedEntity": "Run",
                    "emits": [{ "event": "WORK_DONE" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "WORK", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "WORK", "effects": [["emit", "WORK_DONE", {}]] }]
                    }
                }]
            }]
        }))
        .expect("the relay program parses")
    }

    fn await_relay(answer_in_cascade: bool) -> (u16, String) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(relay_program(answer_in_cascade)).unwrap();
        let answer = runtime.deliver_inbound_awaiting("ask", [], "{}", Some(std::time::Duration::from_secs(10)));
        (answer.status, answer.body)
    }

    #[test]
    fn an_awaited_hook_answered_inside_a_keyed_program_dispatchs_cascade_reaches_its_caller() {
        assert_eq!(await_relay(true), (200, "cascade".to_string()));
    }

    #[test]
    fn control_an_awaited_hook_answered_by_its_keyed_program_dispatchs_completion_reaches_its_caller() {
        assert_eq!(await_relay(false), (200, "completion".to_string()));
    }

    /// G-ORBITAL-CORE-330: the awaited delivery of `relay_program(false)` with every turn of the program's mailbox held at
    /// its pick, so the instants between the keyed ask's booking and its completion's run are stopped on, not raced to.
    /// At each held turn the delivery's lineage holds an open ticket and no answer has landed. With `withdraw` the booked
    /// ask is cancelled while the work dispatch is held (its completion is never delivered). The answer the wait gave.
    fn relay_held_at_every_turn(withdraw: bool) -> orbital_core::runtime::inbound::InboundAnswer {
        use orbital_core::runtime::kernel::schedule::Schedule;
        use std::sync::mpsc;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut program = serde_json::to_value(relay_program(false)).unwrap();
        // The turns held below are the program's: a `page boot` trait is what states that (EXEC-DIST-9).
        program["orbitals"][0]["pages"] = serde_json::json!([{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Agent" }, { "ref": "Worker" }] }]);
        host.register_schema(serde_json::from_value(program).expect("the program parses")).unwrap();
        let schedule = Schedule::new();
        schedule.pick_runnables();
        host.kernel.follow_schedule(schedule.clone(), "relay");
        schedule.let_pass("relay");
        let (lineage_tx, lineage_rx) = mpsc::channel();
        let (sent_tx, sent_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let delivering = Arc::clone(&host);
        let delivery = std::thread::spawn(move || {
            let route = delivering.kernel.inbound_route("ask").unwrap_or_else(|refused| panic!("no route: {}", refused.body));
            let credential = RuntimeKernel::inbound_credential(&route, delivering.secrets.as_ref()).unwrap_or_else(|failed| panic!("no credential: {}", failed.body));
            let wait = delivering.kernel.await_inbound(&route);
            let lineage = wait.lineage();
            lineage_tx.send(lineage.clone()).unwrap();
            let posted = Posted { mount: Some(lineage), ..Posted::default() };
            let outcomes = match delivering.post_sent_by(delivering.inbound_start(&route, [], "{}", credential), &posted, None, orbital_core::runtime::kernel::viewer_dispatch::PostTo::Viewer).wait() {
                Ok(outcomes) => outcomes,
                Err(error) => panic!("the delivering dispatch failed: {}", inbound_dispatch_failed(&error).body),
            };
            assert!(!RuntimeKernel::inbound_answered(&route, &outcomes), "the delivering dispatch answered itself, so no later answer is under test");
            sent_tx.send(()).unwrap();
            done_tx.send(wait.answer(&outcomes, || false, None)).unwrap();
        });
        let lineage = lineage_rx.recv().expect("the delivery began its lineage");
        let holding = |when: &str| {
            assert!(lineage.open_tickets() > 0, "{when}: the lineage holds no open ticket while the answer is still coming");
            assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)), "{when}: the wait ended before the answer could have come");
        };
        // Whichever mailbox the turn is for: the delivery's visitor asks the later ones, so not all are the program's.
        let held = || schedule.await_parked(1).remove(0);
        // An allowed turn stays listed as parked until its scheduler thread takes it up.
        let release = |point: String| {
            let picked = || schedule.passed().iter().filter(|passed| passed.starts_with("pick:")).count();
            let before = picked();
            schedule.allow(&point);
            while picked() == before {
                std::thread::yield_now();
            }
        };
        let delivering_turn = held();
        holding("the delivering dispatch's turn, held at its pick");
        release(delivering_turn);
        sent_rx.recv().expect("the delivering dispatch's reply was sent");
        holding("after the delivering dispatch's reply, before the work dispatch runs");
        let work_turn = held();
        holding("the keyed work dispatch's turn, held at its pick");
        if withdraw {
            let keys = host.open_calls();
            assert_eq!(keys.len(), 1, "the keyed ask is the one open call: {keys:?}");
            assert!(host.handles.completions.cancel(&keys[0]), "the booked ask was still pending");
            schedule.allow(&work_turn);
            schedule.run_free();
        } else {
            release(work_turn);
            let completion_turn = held();
            holding("the work dispatch's reply sent, the completion mailed and not yet run");
            schedule.allow(&completion_turn);
            schedule.run_free();
        }
        let answer = done_rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the wait gave an answer");
        delivery.join().expect("the delivering thread ended cleanly");
        let (settled_tx, settled_rx) = mpsc::channel();
        lineage.when_settled(Box::new(move || {
            let _ = settled_tx.send(());
        }));
        settled_rx.recv_timeout(std::time::Duration::from_secs(30)).expect("every ticket of the lineage was given back");
        answer
    }

    // G-ORBITAL-CORE-330: held at each turn between the keyed ask's booking and its completion's run, the lineage is never empty.
    #[test]
    fn an_awaited_hook_answered_by_a_keyed_dispatchs_completion_keeps_its_lineage_open_at_every_turn() {
        let answer = relay_held_at_every_turn(false);
        assert_eq!((answer.status, answer.body.as_str()), (200, "completion"));
    }

    // Control: the same schedule with the booked ask cancelled leaves the lineage empty with no answer coming, and the
    // wait says so (`inbound-unanswered`), so the open tickets the test above reads are what keeps the wait alive.
    #[test]
    fn control_a_cancelled_keyed_ask_empties_the_lineage_and_the_wait_ends_unanswered() {
        let answer = relay_held_at_every_turn(true);
        assert_eq!(answer.status, 500, "{}", answer.body);
        assert!(answer.body.contains("inbound-unanswered"), "{}", answer.body);
    }

    fn deferred_answer_program() -> orbital_core::OrbitalSchema {
        deferred_answer_program_with(serde_json::json!({ "reply": { "match": "key", "timeoutMs": 5000 } }))
    }

    fn deferred_answer_program_with(options: serde_json::Value) -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Relay",
            "inbound": ["ask"],
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Relay",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{
                    "name": "Agent", "linkedEntity": "Run",
                    "emits": [{ "event": "ASK_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "ASK", "inbound": { "name": "ask", "answers": "ASK_ANSWERED" } }, { "key": "ACTED" }, { "key": "ACT_FAILED" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "Relay.Worker.START", { "key": "k1" }, options,{ "key": "act-1", "emit": { "success": "ACTED", "failure": "ACT_FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ACTED", "effects": [["emit", "ASK_ANSWERED", { "status": 200, "body": "@payload.value.reply.event" }]] },
                            { "from": "idle", "to": "idle", "event": "ACT_FAILED", "effects": [["emit", "ASK_ANSWERED", { "status": 500, "body": "@payload.error" }]] }]
                    }
                }, {
                    "name": "Worker", "linkedEntity": "Run",
                    "emits": [{ "event": "ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "START", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }] }, { "key": "PINGED" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "START", "effects": [["program/dispatch", "Relay.Helper.PING", {}, { "key": "ping-1", "emit": { "success": "PINGED", "failure": "PINGED" } }]] },
                            { "from": "idle", "to": "idle", "event": "PINGED", "effects": [["emit", "ANSWERED", { "key": "k1" }]] }]
                    }
                }, {
                    "name": "Helper", "linkedEntity": "Run",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PING", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [] }]
                    }
                }]
            }]
        }))
        .expect("the deferred-answer program parses")
    }

    #[test]
    fn a_waiting_keyed_call_is_answered_by_an_answer_its_input_emits_after_its_own_deferred_call_completes() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_answer_program()).unwrap();
        let answer = runtime.deliver_inbound_awaiting("ask", [], "{}", Some(std::time::Duration::from_secs(10)));
        assert_eq!((answer.status, answer.body.as_str()), (200, "ANSWERED"));
    }

    #[test]
    fn an_agent_event_request_waits_for_the_answer_its_input_emits_after_its_own_deferred_call() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let options = serde_json::json!({ "orbital": "Relay", "targetTrait": "Worker", "event": "START", "clientId": "agent-test", "input": true, "reply": { "match": "key", "timeoutMs": 5000 } });
        runtime.register_schema(deferred_answer_program_with(options)).unwrap();
        mount_session(&runtime, "agent-test");
        let answer = runtime.deliver_inbound_awaiting("ask", [], "{}", Some(std::time::Duration::from_secs(10)));
        assert_eq!((answer.status, answer.body.as_str()), (200, "ANSWERED"));
    }

    fn keyed_answer_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Relay",
            "inbound": ["ask"],
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Relay",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{
                    "name": "Agent", "linkedEntity": "Run",
                    "emits": [{ "event": "ASK_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "ASK", "inbound": { "name": "ask", "answers": "ASK_ANSWERED" } }, { "key": "ACTED" }, { "key": "ACT_FAILED" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "Relay.Worker.START", { "key": "k1" },
                                { "orbital": "Relay", "targetTrait": "Worker", "event": "START", "clientId": "agent-test", "input": true, "reply": { "match": "key", "timeoutMs": 5000 } },
                                { "key": "act-1", "emit": { "success": "ACTED", "failure": "ACT_FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ACTED", "effects": [["emit", "ASK_ANSWERED", { "status": 200, "body": "@payload.value.reply.event" }]] },
                            { "from": "idle", "to": "idle", "event": "ACT_FAILED", "effects": [["emit", "ASK_ANSWERED", { "status": 500, "body": "@payload.error" }]] }]
                    }
                }, {
                    "name": "Worker", "linkedEntity": "Job",
                    "emits": [{ "event": "HELP" }, { "event": "ANSWERED" }],
                    "listens": [
                        { "event": "START", "triggers": "START", "source": { "kind": "trait", "trait": "Agent" }, "key": "@payload.key" },
                        { "event": "HELPED", "triggers": "HELPED", "source": { "kind": "trait", "trait": "Helper" }, "key": "@payload.job" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }],
                        "events": [{ "key": "START", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }] }, { "key": "HELPED" }],
                        "transitions": [
                            { "from": "idle", "to": "waiting", "event": "START", "effects": [["set", "@entity.callKey", "@payload.key"], ["emit", "HELP", { "job": "@payload.key" }]] },
                            { "from": "waiting", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "waiting", "to": "idle", "event": "HELPED", "effects": [["emit", "ANSWERED", { "key": "@entity.callKey" }]] }]
                    }
                }, {
                    "name": "Helper", "linkedEntity": "Run",
                    "emits": [{ "event": "HELPED" }],
                    "listens": [{ "event": "HELP", "triggers": "HELP", "source": { "kind": "trait", "trait": "Worker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HELP" }, { "key": "PINGED" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "HELP", "effects": [["program/dispatch", "Relay.Pinger.PING", { "job": "@payload.job" }, { "key": "ping-1", "emit": { "success": "PINGED", "failure": "PINGED" } }]] },
                            { "from": "idle", "to": "idle", "event": "PINGED", "effects": [["emit", "HELPED", { "job": "k1" }]] }]
                    }
                }, {
                    "name": "Pinger", "linkedEntity": "Run",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PING", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [] }]
                    }
                }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }, { "ref": "Helper" }, { "ref": "Pinger" }] }]
            }, {
                "name": "Jobs",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "callKey", "type": "string" }] },
                "traits": []
            }]
        }))
        .expect("the keyed-answer program parses")
    }

    #[test]
    fn an_agent_request_to_a_keyed_program_wide_input_is_answered_after_a_reply_its_row_hears_through_a_listen() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(keyed_answer_program()).unwrap();
        mount_session(&runtime, "agent-test");
        let answer = runtime.deliver_inbound_awaiting("ask", [], "{}", Some(std::time::Duration::from_secs(10)));
        assert_eq!((answer.status, answer.body.as_str()), (200, "ANSWERED"));
    }

    fn hosted_relay(answer_in_cascade: bool) -> serde_json::Value {
        use orbital_core::runtime::kernel::guest_hosting::GuestHosting as _;
        let hosting = HostGuests { substrate: None, unconnected_session_expiry: None, role: KernelRole::CommandLine, anchors: orbital_core::runtime::os_host::OsAnchors::of_process() };
        let guest = hosting.open(GuestIntegrations::Live, None, &[], false);
        guest.register(relay_program(answer_in_cascade)).expect("registers");
        let asked: Value = serde_json::from_value(serde_json::json!({ "inbound": "ask", "body": "{}", "headers": {} })).unwrap();
        let Value::Object(asked) = asked else { panic!("the delivery is an object: {asked:?}") };
        let (tx, rx) = std::sync::mpsc::channel();
        guest.inbound_later(&asked, None, Box::new(move |answer| {
            let _ = tx.send(answer.map_err(|failure| failure.message));
        }));
        let answer = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the hosted delivery is answered").expect("the delivery is made");
        serde_json::to_value(answer).unwrap()
    }

    #[test]
    fn a_hosted_hook_answered_by_a_later_completion_reaches_its_host() {
        // G-ORBITAL-SHELL-RUST-076: a guest's hook whose answer comes after deferred I/O.
        assert_eq!(hosted_relay(false), serde_json::json!({ "status": 200, "body": "completion" }));
    }

    #[test]
    fn control_a_hosted_hook_answered_inside_its_delivering_cascade_reaches_its_host() {
        assert_eq!(hosted_relay(true), serde_json::json!({ "status": 200, "body": "cascade" }));
    }

    #[test]
    fn a_program_inputs_trace_ask_answers_the_last_steps_this_host_traced() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(ticking_program()).unwrap();
        runtime.set_trace(true);
        runtime.dispatch(None, "Pulse", "default", "INIT", Value::Null).unwrap();
        runtime.dispatch(None, "Pulse", "default", "INIT", Value::Null).unwrap();
        let last = ask(&runtime, "program/inputs", &[serde_json::json!({ "trace": 1 })]).unwrap();
        assert_eq!(last.as_array().map(Vec::len), Some(1), "{last}");
        let newest = serde_json::to_value(&runtime.trace()[1]).unwrap();
        assert_eq!(last[0]["seq"].as_f64(), newest["seq"].as_f64(), "the newest step: {last}");
        assert_eq!(ask(&runtime, "program/inputs", &[serde_json::json!({ "trace": 0 })]).unwrap(), serde_json::json!([]), "control");
        assert!(ask(&runtime, "program/inputs", &[serde_json::json!({ "stats": true })]).unwrap_err().contains("read by the kernel"), "edge");
    }

    #[test]
    fn a_program_inputs_ask_answers_the_declared_inputs_the_dispatch_route_lists() {
        let runtime = desk();
        let answer = ask(&runtime, "program/inputs", &[serde_json::json!({})]).unwrap();
        let addresses: Vec<&str> = answer["inputs"].as_array().unwrap().iter().filter_map(|i| i["address"].as_str()).collect();
        assert_eq!(addresses, ["Desk.Notes.ADD_NOTE"], "{answer}");
        assert_eq!(answer["entities"], serde_json::json!(["Note"]));
        assert!(answer.get("trace").is_none(), "control: no trace unless asked");
        let bare = ask(&runtime, "program/inputs", &[]).unwrap();
        assert_eq!(bare["inputs"], answer["inputs"], "control: no options is the same reflection");
    }

    /// `desk()` plus a `[client]` trait that listens to `Notes.NOTED`, so the client view keeps the emit (EXEC-DIST-8).
    fn desk_with_a_client_listener() -> Arc<Host> {
        let mut program = serde_json::to_value(dispatching_program()).unwrap();
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "Wall", "linkedEntity": "Note", "dispatch": "client",
            "listens": [{ "event": "NOTED", "triggers": "SEEN_NOTE", "source": { "kind": "trait", "trait": "Notes" } }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "SEEN_NOTE", "name": "Seen note" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SEEN_NOTE", "effects": [] }]
            }
        }));
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        runtime
    }

    fn desk() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(dispatching_program()).unwrap();
        runtime
    }

    #[test]
    fn dropping_the_host_frees_its_kernel_and_everything_the_kernel_holds() {
        let runtime = desk();
        let kernel = Arc::downgrade(&runtime.kernel);
        drop(runtime);
        assert!(kernel.upgrade().is_none(), "the completion sink must not keep the kernel alive");
    }

    #[test]
    fn control_a_kernel_still_referenced_outlives_its_host() {
        let runtime = desk();
        let kernel = Arc::clone(&runtime.kernel);
        drop(runtime);
        assert_eq!(Arc::strong_count(&kernel), 1);
    }

    fn dispatch_request(runtime: &Host, options: serde_json::Value) -> Result<serde_json::Value, (String, serde_json::Value)> {
        let address = format!(
            "{}.{}.{}",
            options["orbital"].as_str().unwrap_or_default(),
            options["targetTrait"].as_str().unwrap_or_default(),
            options["event"].as_str().unwrap_or_default()
        );
        let options = as_signed_in(runtime, options);
        let args: Vec<Value> = [serde_json::json!(address), serde_json::json!({ "title": "via request" }), options]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args)
            .map(|v| orbital_core::json_value::value_to_json(&v))
            .map_err(|f| (f.message, serde_json::Value::Array(f.errors.iter().map(orbital_core::json_value::value_to_json).collect())))
    }

    fn note_titles(runtime: &Host) -> Vec<String> {
        runtime.persistence.list("Note").unwrap().iter().filter_map(|r| serde_json::to_value(r).unwrap()["title"].as_str().map(str::to_string)).collect()
    }

    // EXEC-TICK-6 twin of `exec_tick::server_tick`: `$UNMOUNT` releases the traits it names and dispatches nothing.
    #[test]
    fn an_unmount_request_releases_the_traits_it_names_and_dispatches_nothing() {
        let runtime = desk();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "$UNMOUNT", "unmount": ["Notes"], "clientId": "tab-1" })).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["transitioned"], false);
        assert!(answer.get("rejections").is_none_or(serde_json::Value::is_null), "nothing was dispatched: {answer}");
        assert_eq!(answer["states"], serde_json::json!({}), "nothing was dispatched: {answer}");
    }

    #[test]
    fn control_an_unmount_naming_its_trait_as_the_target_is_refused_by_name() {
        let runtime = desk();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "$UNMOUNT", "clientId": "tab-1" })).unwrap();
        assert_eq!(answer["success"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap_or("").contains("`unmount`"), "{answer}");
    }

    // EXEC-DIST-16b: a framed request answers its head, and the framed body a browser host reads.
    #[test]
    fn a_framed_wire_request_answers_its_head_and_the_framed_body() {
        let runtime = desk();
        let mut answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "framed": true, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        let body = orbital_core::codec::base64_decode(answer["framed"].as_str().expect("framed bytes")).unwrap();
        let (head, blobs) = orbital_core::blobs::unframe(&body).unwrap();
        assert!(blobs.is_empty(), "ADD_NOTE emits no SExpr-typed value");
        let head: serde_json::Value = serde_json::from_slice(head).unwrap();
        assert_eq!(head["success"], true, "{head}");
        answer.as_object_mut().unwrap().remove("framed");
        assert!(answer.as_object().unwrap().keys().all(|key| key == "rejections"), "G-ORBITAL-SHELL-RUST-093: the head is not written a second time beside the body: {answer}");
        assert_eq!(answer.get("rejections"), head.get("rejections"), "{answer}");
        let plain = dispatch_request(&desk(), serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        assert!(plain.get("framed").is_none(), "control: an unframed request answers no body: {plain}");
    }

    #[test]
    fn a_wire_request_runs_as_its_viewer_and_answers_the_event_response() {
        let runtime = desk();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        assert!(answer.get("emittedEvents").is_some() && answer.get("states").is_some(), "the whole EventResponse: {answer}");
        assert_eq!(note_titles(&runtime), ["via request"]);
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u2" } })).unwrap();
        assert_eq!(refused["guardFailed"], "Notes.ADD_NOTE", "control: another viewer meets the guard: {refused}");
        assert_eq!(note_titles(&runtime).len(), 1);
        let outcome = dispatch_request(&runtime, serde_json::json!({ "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        assert_eq!(outcome["success"], true, "without wire the host still answers the raw EventResponse; the kernel shapes the model's outcome: {outcome}");
        assert!(outcome.get("ok").is_none(), "control: the host shapes nothing: {outcome}");
    }

    // Host twin of the embedded server's `dispatch_wire` (embed.rs): the answer lists the steps the host ran.
    #[test]
    fn a_wire_answer_lists_the_hops_the_host_ran_as_the_embedded_hosts_do() {
        let runtime = desk();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        let hops = answer["transitions"].as_array().unwrap_or_else(|| panic!("no transitions: {answer}"));
        assert!(hops.iter().any(|hop| hop["trait"] == "Notes" && hop["event"] == "ADD_NOTE"), "{answer}");
    }

    // EXEC-DIST-7: a client declares frame protocol 2 on its requests, and the frames the native host answers name their epoch.
    #[test]
    fn a_request_declaring_frames_protocol_2_is_answered_frames_that_name_their_epoch() {
        let runtime = desk();
        let mount = serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-1", "framesProtocol": 2, "mount": [{ "trait": "Notes", "event": "INIT" }] });
        dispatch_request(&runtime, mount).unwrap();
        let since = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "SYNC", "clientId": "tab-1", "framesProtocol": 2, "framesSince": 0 })).unwrap();
        assert!(since["frames"]["epoch"].is_object(), "{since}");
    }

    #[test]
    fn control_a_request_declaring_no_frames_protocol_is_answered_frames_without_an_epoch() {
        let runtime = desk();
        let mount = serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-1", "mount": [{ "trait": "Notes", "event": "INIT" }] });
        dispatch_request(&runtime, mount).unwrap();
        let since = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "SYNC", "clientId": "tab-1", "framesSince": 0 })).unwrap();
        assert!(since["frames"].is_object() && since["frames"].get("epoch").is_none(), "{since}");
    }

    #[test]
    fn a_wire_answer_lists_its_hops_without_their_effects_by_default() {
        let runtime = desk();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        let hop = answer["transitions"].as_array().and_then(|hops| hops.iter().find(|hop| hop["trait"] == "Notes")).cloned().unwrap_or_else(|| panic!("no Notes hop: {answer}"));
        assert_eq!(hop["effects"], serde_json::json!([]), "{hop}");
    }

    #[test]
    fn control_a_wire_answer_carries_hop_effects_when_the_kernel_asks_for_them() {
        let runtime = desk();
        runtime.kernel.set_hop_effects(true);
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        let hop = answer["transitions"].as_array().and_then(|hops| hops.iter().find(|hop| hop["trait"] == "Notes")).cloned().unwrap_or_else(|| panic!("no Notes hop: {answer}"));
        assert!(hop["effects"].as_array().is_some_and(|effects| !effects.is_empty()), "{hop}");
    }

    // G-ORBITAL-SHELL-RUST-093: a refused framed input still answers its rejections beside the body, for the 403.
    #[test]
    fn a_refused_framed_input_answers_its_rejections_beside_the_body() {
        let runtime = desk();
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "framed": true, "input": true, "orbital": "Desk", "targetTrait": "Agent", "event": "GO" })).unwrap();
        assert_eq!(refused["rejections"][0]["code"], "not-an-external-input", "{refused}");
        let body = orbital_core::codec::base64_decode(refused["framed"].as_str().expect("framed bytes")).unwrap();
        let (head, _) = orbital_core::blobs::unframe(&body).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(head).unwrap()["rejections"], refused["rejections"]);
    }

    #[test]
    fn control_a_wire_answer_whose_guard_refused_lists_no_hop() {
        let runtime = desk();
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u2" } })).unwrap();
        assert!(refused.get("transitions").is_none(), "{refused}");
    }

    #[test]
    fn a_wire_answer_stamps_each_emit_with_the_orbital_that_emitted_it() {
        let runtime = desk_with_a_client_listener();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        let noted = answer["emittedEvents"].as_array().unwrap().iter().find(|e| e["event"] == "NOTED").cloned().expect("NOTED is answered");
        assert_eq!(noted["source"]["trait"], "Notes", "{noted}");
        assert_eq!(noted["source"]["orbital"], "Desk", "a client hears a name-only `Notes.NOTED` listen only from its own orbital (EXEC-QUEUE-6): {noted}");
    }

    /// Twin of the node host's `a browser-asked input no route page places is refused` (G-CROSS-959).
    #[test]
    fn a_browser_asked_input_that_no_route_page_places_is_refused() {
        let runtime = desk();
        let ask = |client: bool| dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": client, "input": true, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        let refused = ask(true);
        assert_eq!(refused["rejections"][0]["code"], "not-client-sendable", "{refused}");
        assert!(note_titles(&runtime).is_empty(), "nothing was run");
        let admitted = ask(false);
        assert_eq!(admitted["success"], true, "control, a server-asked input: {admitted}");
    }

    #[test]
    fn an_input_request_admits_only_a_declared_external_input() {
        let runtime = desk();
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "input": true, "orbital": "Desk", "targetTrait": "Agent", "event": "GO" })).unwrap();
        assert_eq!(refused["rejections"][0]["code"], "not-an-external-input", "{refused}");
        let admitted = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "input": true, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        assert_eq!(admitted["success"], true, "control: {admitted}");
    }

    /// `Watcher`'s `GO` runs and `Shut`'s is guarded out; `SAY` is an input wording the locale; `Teller` tells two
    /// `Secret` rows, `ana`'s and `bo`'s.
    fn relaying_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "relaying", "typeContractVersion": 1, "locales": ["en", "ar"],
            "messages": { "en": { "App:hello": "Hello" }, "ar": { "App:hello": "Marhaba" } },
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Watcher", "linkedEntity": "Board", "emits": [{ "event": "GO" }, { "event": "SAID", "payloadSchema": [{ "name": "text", "type": "string" }] }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO", "name": "Go" }, { "key": "SAY", "name": "Say", "input": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "guard": ["=", 1, 1] },
                            { "from": "idle", "to": "idle", "event": "SAY", "effects": [["emit", "SAID", { "text": ["i18n/t", "App:hello"] }]] }] } },
                    { "name": "Shut", "linkedEntity": "Board", "emits": [{ "event": "GO" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO", "name": "Go" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "guard": ["=", 1, 2] }] } }]
            }, {
                "name": "Vault",
                "entity": { "name": "Secret", "persistence": "runtime", "read_policy": ["=", "@entity.owner", "@user.id"], "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
                "traits": [{ "name": "Teller", "linkedEntity": "Secret",
                    "emits": [{ "event": "TOLD", "payloadSchema": [{ "name": "one", "type": "object", "entity": "Secret" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "TELL", "name": "Tell" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "TELL", "effects": [
                            ["emit", "TOLD", { "one": { "id": "row-bo", "owner": "bo" } }],
                            ["emit", "TOLD", { "one": { "id": "row-ana", "owner": "ana" } }]] }] } }]
            }]
        }))
        .expect("the program parses")
    }

    fn leg_answer(host: &Host, request: serde_json::Value) -> Result<serde_json::Value, String> {
        let Value::Object(options) = serde_json::from_value::<Value>(request).unwrap() else { panic!("an options object") };
        host.request_answer(&Value::Null, &options)
            .map(|answer| orbital_core::json_value::value_to_json(&answer))
            .map_err(|(message, _, _)| message)
    }

    #[test]
    fn c50_a_tick_stamped_post_reaches_no_peer_unless_an_emit_does() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(relaying_program()).unwrap();
        assert!(host.kernel.keep_clock(), "the kernel's clock runs");
        mount_session(&host, "tab-ran");
        let mut live = host.subscribe_live();
        leg_answer(&host, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Watcher", "event": "GO", "tick": "beat", "clientId": "tab-ran", "locale": "en" })).expect("control: the step runs");
        host.kernel.settle_host_work();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(std::iter::from_fn(|| live.try_recv().ok()).all(|item| item.event != "GO"), "the post itself is not relayed");
    }

    #[test]
    fn a_non_wire_stream_withholds_a_row_the_asker_may_not_read() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(relaying_program()).unwrap();
        sign_in(&host, "tab-ana", "ana");
        let answer = leg_answer(&host, serde_json::json!({ "client": false, "stream": true, "orbital": "Vault", "targetTrait": "Teller", "event": "TELL", "clientId": "tab-ana" })).expect("the leg answers");
        let (complete, items): (Vec<&serde_json::Value>, Vec<&serde_json::Value>) = answer["items"].as_array().expect("a stream").iter().partition(|item| item["type"] == "complete");
        assert_eq!(complete.len(), 1, "{answer}");
        for told in [serde_json::to_string(&items).unwrap(), serde_json::to_string(&complete).unwrap()] {
            assert!(told.contains("row-ana"), "control: a row the asker may read: {told}");
            assert!(!told.contains("row-bo"), "{told}");
        }
    }

    #[test]
    fn a_non_wire_answer_naming_a_client_withholds_a_row_it_may_not_read() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(relaying_program()).unwrap();
        sign_in(&host, "tab-ana", "ana");
        let answer = leg_answer(&host, serde_json::json!({ "client": false, "stream": false, "orbital": "Vault", "targetTrait": "Teller", "event": "TELL", "clientId": "tab-ana" })).expect("the leg answers");
        let told = serde_json::to_string(&answer).unwrap();
        assert!(told.contains("row-ana"), "control: a row the asker may read: {told}");
        assert!(!told.contains("row-bo"), "{told}");
    }

    #[test]
    fn a_non_wire_request_naming_no_client_is_answered_as_the_signed_out_visitor() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(relaying_program()).unwrap();
        let answer = leg_answer(&host, serde_json::json!({ "client": false, "stream": true, "orbital": "Vault", "targetTrait": "Teller", "event": "TELL" })).expect("the leg answers");
        let complete: Vec<&serde_json::Value> = answer["items"].as_array().expect("a stream").iter().filter(|item| item["type"] == "complete").collect();
        let told = serde_json::to_string(&complete).unwrap();
        assert!(told.contains("TOLD"), "control: the step ran and its emits are answered: {told}");
        assert!(!told.contains("row-ana") && !told.contains("row-bo"), "no row's `@read` admits the visitor: {told}");
    }

    #[test]
    fn an_input_request_runs_in_the_locale_it_names() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(relaying_program()).unwrap();
        let said = |locale: &str| {
            let answer = leg_answer(&host, serde_json::json!({ "input": true, "client": false, "orbital": "Desk", "targetTrait": "Watcher", "event": "SAY", "locale": locale })).expect("the input runs");
            answer["emittedEvents"].as_array().and_then(|emitted| emitted.iter().find(|e| e["event"] == "SAID")).map(|e| e["payload"]["text"].clone())
        };
        assert_eq!(said("ar"), Some(serde_json::json!("Marhaba")));
        assert_eq!(said("en"), Some(serde_json::json!("Hello")), "control");
    }

    #[test]
    fn a_request_fails_with_the_routes_code_for_an_unknown_orbital_or_locale() {
        let runtime = desk();
        let (message, errors) = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Nowhere", "targetTrait": "Notes", "event": "ADD_NOTE" })).unwrap_err();
        assert_eq!((message.as_str(), errors.clone()), ("Orbital not found: Nowhere", serde_json::json!([{ "code": "ORBITAL_NOT_FOUND", "message": "Orbital not found: Nowhere", "status": 404 }])));
        let mut declaring = dispatching_program();
        declaring.name = "DeskLocales".to_string();
        declaring.orbitals.clear();
        declaring.locales = Some(vec![orbital_core::schema::NonEmptyText::lit("en")]);
        runtime.register_schema(declaring).unwrap();
        let (_, errors) = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "locale": "xx" })).unwrap_err();
        assert!(dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "locale": "en" })).is_ok(), "control: a declared locale");
        assert_eq!(errors[0]["code"], "LOCALE_NOT_DECLARED", "{errors}");
        assert!(dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "locale": "" })).is_ok(), "control: an empty locale is absent");
    }

    #[test]
    fn a_native_host_refuses_carried_circuit_state_outside_a_delegated_leg() {
        let runtime = desk();
        let carried = serde_json::json!([{ "trait": "Notes", "from": "idle" }]);
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "ADD_NOTE", "traits": carried })).unwrap();
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(refused["rejections"][0]["code"], "client-circuit-state-refused", "{refused}");
        assert!(note_titles(&runtime).is_empty(), "nothing was run");
        let leg = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "traits": carried })).unwrap();
        assert_eq!(leg["success"], true, "control: a targeted leg is the delegated leg: {leg}");
        let plain = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "ADD_NOTE" })).unwrap();
        assert_ne!(plain["rejections"][0]["code"], "client-circuit-state-refused", "control: a request carrying nothing is admitted: {plain}");
    }

    fn reach() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema = serde_json::from_value(serde_json::json!({
            "name": "Reach", "typeContractVersion": 1,
            "orbitals": [{ "name": "Bucket",
                "entity": { "name": "Obj", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "signed", "type": "string" }] },
                "traits": [
                    { "name": "Uploader", "linkedEntity": "Obj",
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": "Upload", "action": "UPLOAD" }]] },
                          { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [["emit", "SIGN_ASK", {}]] }] } },
                    { "name": "Signer", "linkedEntity": "Obj",
                      "listens": [{ "event": "SIGN_ASK", "triggers": "SIGN", "source": { "kind": "trait", "trait": "Uploader" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "SIGN", "effects": [["set", "@entity.signed", "yes"]] }] } },
                    { "name": "Meter", "linkedEntity": "Obj",
                      "ticks": [{ "name": "due", "interval": 1000, "effects": [["emit", "SAMPLE", {}]] },
                                { "name": "late", "interval": 1000, "runsInBackground": true, "effects": [["emit", "LATE", {}]] }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [["set", "@entity.signed", "sampled"]] },
                          { "from": "idle", "to": "idle", "event": "LATE", "effects": [["set", "@entity.signed", "late"]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Meter" }] }] }]
        }))
        .unwrap();
        runtime.register_schema(schema).unwrap();
        runtime
    }

    /// G-CROSS-979, twin of `exec_dist::server_client_reach` `control_a_server_awaited_traits_own_tick_emit_is_admitted`:
    /// the browser fires a routed trait's tick that is not `[background]` and posts its emit, which the trait's own arm
    /// takes; a `[background]` tick's emit is the host's only.
    #[test]
    fn a_native_host_admits_a_routed_traits_own_tick_emit_and_refuses_a_background_ones() {
        let runtime = reach();
        mount_session(&runtime, "c1");
        let sampled =dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "orbital": "Bucket", "targetTrait": "Meter", "event": "SAMPLE", "clientId": "c1" })).unwrap();
        assert_eq!(sampled["success"], true, "{sampled}");
        let late = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "orbital": "Bucket", "targetTrait": "Meter", "event": "LATE", "clientId": "c1" })).unwrap();
        assert_eq!(late["rejections"][0]["code"], "not-client-sendable", "{late}");
    }

    /// G-CROSS-959, twin of `exec_dist::server_client_reach`: a request its door marks `client` naming an event no client
    /// can produce (EXEC-DIST-8) is refused before admission, on a native leg and on a `.lolo` leg's begin alike; the
    /// program's own dispatch, with no `wire` or with a door stating `client: false` (std-mock-seed), still runs.
    #[test]
    fn a_native_host_refuses_an_event_no_client_can_send() {
        let runtime = reach();
        mount_session(&runtime, "c1");
        mount_session(&runtime, "seed-1");
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "orbital": "Bucket", "targetTrait": "Signer", "event": "SIGN", "clientId": "c1" })).unwrap();
        assert_eq!(refused["rejections"][0]["code"], "not-client-sendable", "{refused}");
        assert!(refused.get("transitions").is_none(), "nothing ran: {refused}");
        let lolo = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "lolo": "begin", "orbital": "Bucket", "targetTrait": "Signer", "event": "SIGN", "clientId": "c1" })).unwrap();
        assert_eq!(lolo["rejections"][0]["code"], "not-client-sendable", "a .lolo leg begins through the same refusal: {lolo}");
        let ui = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "orbital": "Bucket", "targetTrait": "Uploader", "event": "UPLOAD", "clientId": "c1" })).unwrap();
        assert_eq!(ui["success"], true, "control: an event a rendered control names: {ui}");
        let program = dispatch_request(&runtime, serde_json::json!({ "orbital": "Bucket", "targetTrait": "Signer", "event": "SIGN" })).unwrap();
        assert_eq!(program["success"], true, "control: an in-program dispatch is the program's own step: {program}");
        let wired = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Bucket", "targetTrait": "Signer", "event": "SIGN", "clientId": "seed-1" })).unwrap();
        assert_eq!(wired["success"], true, "control: a `wire` dispatch whose door states `client: false` is the program's own: {wired}");
    }

    /// G-ORBITAL-CORE-351, twin of `exec_dist::server_page_access_reach`: a client's mount of a trait no route page binds
    /// (`Signer` here) is refused before anything runs; a route page's trait (`Meter`) mounts, and the program's own mount runs.
    #[test]
    fn a_native_host_refuses_a_client_mount_of_a_trait_no_page_it_may_open_binds() {
        let runtime = reach();
        mount_session(&runtime, "c1");
        let gated = |response: &serde_json::Value| response["rejections"][0]["code"] == "not-client-sendable";
        let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "orbital": "Bucket", "event": "INIT", "mount": [{ "trait": "Signer", "event": "INIT" }], "clientId": "c1" })).unwrap();
        assert!(gated(&refused), "{refused}");
        let page = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": true, "orbital": "Bucket", "event": "INIT", "mount": [{ "trait": "Meter", "event": "INIT" }], "clientId": "c1" })).unwrap();
        assert!(!gated(&page), "control: a route page's trait mounts: {page}");
        let program = dispatch_request(&runtime, serde_json::json!({ "orbital": "Bucket", "event": "INIT", "mount": [{ "trait": "Signer", "event": "INIT" }] })).unwrap();
        assert!(!gated(&program), "control: the program's own mount: {program}");
    }

    /// G-CROSS-959 deny by default, twin of `request_tests::a_wire_request_with_no_client_option_is_on_the_client_channel`:
    /// a `wire` dispatch whose door states no `client` option is a client's, so an internal step is refused; a
    /// `client` option that is not a boolean refuses the request.
    #[test]
    fn a_native_host_refuses_a_wire_request_whose_door_states_no_client_option() {
        let runtime = reach();
        mount_session(&runtime, "c1");
        let unstated = dispatch_request(&runtime, serde_json::json!({ "wire": true, "orbital": "Bucket", "targetTrait": "Signer", "event": "SIGN", "clientId": "c1" })).unwrap();
        assert_eq!(unstated["rejections"][0]["code"], "not-client-sendable", "{unstated}");
        let ui = dispatch_request(&runtime, serde_json::json!({ "wire": true, "orbital": "Bucket", "targetTrait": "Uploader", "event": "UPLOAD", "clientId": "c1" })).unwrap();
        assert_eq!(ui["success"], true, "control: an event a rendered control names: {ui}");
        let shaped = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": "yes", "orbital": "Bucket", "targetTrait": "Uploader", "event": "UPLOAD", "clientId": "c1" }));
        assert!(shaped.is_err_and(|(message, _)| message.contains("client option is a boolean")), "a non-boolean client option is refused");
    }

    fn gate() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema = serde_json::from_value(serde_json::json!({
            "name": "Gates", "typeContractVersion": 1,
            "orbitals": [{ "name": "Gates",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "queued", "type": "number" }] },
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Gate" }] }],
                "traits": [{ "name": "Gate", "linkedEntity": "Run", "dispatch": "client",
                    "stateMachine": { "states": [{ "name": "busy", "isInitial": true }, { "name": "open" }],
                        "transitions": [{ "from": "open", "to": "open", "event": "TYPE", "effects": [["set", "@entity.queued", 2]] },
                            { "from": "open", "to": "busy", "event": "NEXT", "guard": ["=", "@entity.queued", 2] }] } }] }]
        }))
        .unwrap();
        runtime.register_schema(schema).unwrap();
        runtime
    }

    /// EXEC-DIST-11, twin of `exec_dist::server_leg_seed::a_carried_from_state_replaces_the_servers_held_state`: a delegated
    /// leg replays from the client's state and row, so a `[client]` front the host last saw `busy` runs the step the client
    /// took from `open`.
    #[test]
    fn a_native_delegated_leg_replays_from_the_carried_state_and_row() {
        let runtime = gate();
        mount_session(&runtime, "c1");
        let leg = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Gates", "targetTrait": "Gate", "event": "NEXT", "clientId": "c1",
            "traits": [{ "trait": "Gate", "from": "open", "event": "NEXT" }], "entityByTrait": { "Gate": { "queued": 2 } } })).unwrap();
        assert_eq!(leg["transitioned"], true, "{leg}");
    }

    /// A split guest's viewer folds the dispatches the guest's host ran on its own for it (EXEC-DIST-8): the guest host
    /// hands each host-run dispatch on its live stream to the next tick pass, and nothing else from that stream.
    #[test]
    fn a_guest_host_hands_its_host_run_dispatches_and_pushed_emits_to_the_tick_feed() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = GuestOf { host: host.clone(), live: Mutex::new(host.subscribe_live()) };
        assert!(guest.take_host_dispatches().is_empty(), "nothing yet");
        let response = orbital_core::EventResponse { success: true, ..Default::default() };
        live_send(&host.kernel, &host.live_tx, LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "ARTIFACT_OPENED", &Value::Null, "", response, "viewer-1"));
        live_send(&host.kernel, &host.live_tx, LiveBroadcastItem::call_message("ITEM".to_string(), Value::Null, "Feed".to_string(), Some("viewer-1".to_string())));
        let taken = guest.take_host_dispatches();
        assert_eq!(taken.len(), 2, "the host-run dispatch and the pushed emit: {taken:?}");
        let written: Vec<Value> = taken.iter().flatten().filter_map(LiveBroadcastItem::host_item_value).collect();
        let json = orbital_core::json_value::value_to_json(&written[0]);
        assert_eq!(json["kind"], "dispatch");
        let pushed = orbital_core::json_value::value_to_json(&written[1]);
        assert_eq!((pushed["kind"].as_str(), pushed["target"].as_str(), pushed["clientId"].as_str(), pushed["emitted"]["event"].as_str()), (Some("push"), Some("origin"), Some("viewer-1"), Some("ITEM")));
        assert_eq!((json["clientId"].as_str(), json["orbitalName"].as_str()), (Some("viewer-1"), Some("Desk")));
        assert_eq!(json["request"]["targetTrait"], "Stage");
        assert_eq!(json["request"]["event"], "ARTIFACT_OPENED");
        assert!(guest.take_host_dispatches().is_empty(), "each is handed once");
    }

    #[test]
    fn a_guest_feed_that_fell_behind_hands_a_gap_and_then_the_items_made_after_it() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = GuestOf { host: host.clone(), live: Mutex::new(host.subscribe_live()) };
        let item = || LiveBroadcastItem::call_message("ITEM".to_string(), Value::Null, "Feed".to_string(), Some("viewer-1".to_string()));
        host.live_tx.send_all((0..LIVE_BROADCAST_CAPACITY + 8).map(|_| item()).collect());
        assert!(matches!(guest.take_host_dispatches().as_slice(), [None]), "the backlog is a gap, never a partial feed");
        host.live_tx.send_all(vec![item()]);
        assert!(matches!(guest.take_host_dispatches().as_slice(), [Some(_)]), "control: a reader that keeps up is handed the item");
    }

    /// A keyed `call-service` to a service no provider answers fails on its failure route; it never leaves the asking
    /// trait waiting (the Studio team page waited forever on `registry handles`).
    #[test]
    fn a_keyed_call_to_a_service_with_no_provider_answers_its_failure_route() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema = serde_json::from_value(serde_json::json!({
            "name": "Calls", "typeContractVersion": 1,
            "orbitals": [{ "name": "Ui",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
                "traits": [{ "name": "Panel", "linkedEntity": "Run",
                    "stateMachine": { "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }], "transitions": [
                        { "from": "loading", "to": "loading", "event": "GO", "effects": [["call-service", "registry", "handles", {}, { "key": "k1", "emit": { "success": "LOADED", "failure": "FAILED" } }]] },
                        { "from": "loading", "to": "ready", "event": "LOADED", "effects": [["set", "@entity.seen", "loaded"]] },
                        { "from": "loading", "to": "ready", "event": "FAILED", "effects": [["set", "@entity.seen", "failed"]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Panel" }] }] }]
        }))
        .unwrap();
        runtime.register_schema(schema).unwrap();
        mount_session(&runtime, "c1");
        let answered = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Ui", "targetTrait": "Panel", "event": "GO", "clientId": "c1" })).unwrap();
        let mut state = String::new();
        for _ in 0..50 {
            state = {
                let turn = runtime.kernel.host_turn(Some("c1"));
                turn.snapshot_trait("Panel", None).state
            };
            if state == "ready" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(state, "ready", "the failure route ran: {answered}");
    }

    /// A client's wire request that targets a trait mounted only on a `boot` page runs that trait's step (the guest
    /// persona sign-in is one: std-guest-session sends PERSONA_ACT_AS for the viewer's `clientId`).
    #[test]
    fn a_wire_request_from_a_client_session_to_a_boot_only_trait_runs_its_step() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema = serde_json::from_value(serde_json::json!({
            "name": "Boots", "typeContractVersion": 1,
            "orbitals": [{ "name": "Ui",
                "entity": { "name": "Seen", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Front", "linkedEntity": "Seen",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Front" }] }] },
              { "name": "Personas",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": [{ "name": "P", "linkedEntity": "Run",
                    "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                        "events": [{ "key": "ACT", "name": "Act", "input": true }],
                        "transitions": [{ "from": "ready", "to": "ready", "event": "ACT", "effects": [["set", "@entity.n", 1]] }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "P" }] }] }]
        }))
        .unwrap();
        runtime.register_schema(schema).unwrap();
        mount_session(&runtime, "c1");
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Ui", "targetTrait": "P", "event": "ACT", "clientId": "c1" })).unwrap();
        assert_eq!(answer["transitioned"], true, "{answer}");
    }

    /// Twin of `exec_dist::client_wildcard_server_listen::a_leg_replays_its_target_from_the_entry_of_the_replayed_event`.
    #[test]
    fn a_native_leg_replays_its_target_from_the_entry_of_the_replayed_event() {
        let runtime = gate();
        mount_session(&runtime, "c1");
        let leg = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Gates", "targetTrait": "Gate", "event": "NEXT", "clientId": "c1",
            "traits": [{ "trait": "Gate", "from": "open", "event": "NEXT" }, { "trait": "Gate", "from": "busy", "event": "LATER" }],
            "entityByTrait": { "Gate": { "queued": 2 } } })).unwrap();
        assert_eq!(leg["transitioned"], true, "{leg}");
    }

    #[test]
    fn control_a_leg_carrying_no_state_runs_from_the_held_state() {
        let runtime = gate();
        mount_session(&runtime, "c1");
        let plain = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Gates", "targetTrait": "Gate", "event": "NEXT", "clientId": "c1" })).unwrap();
        assert_ne!(plain["transitioned"], true, "{plain}");
    }

    struct OneLazy(std::sync::atomic::AtomicUsize);

    impl orbital_core::runtime::LazySource for OneLazy {
        fn read(&self, file: &str) -> Result<orbital_core::runtime::LazyProgram, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            assert_eq!(file, "lazy/Late.orb");
            let schema = serde_json::from_value(serde_json::json!({
                "name": "Late", "typeContractVersion": 1,
                "orbitals": [{ "name": "Late",
                    "entity": { "name": "Memo", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "Hear", "linkedEntity": "Memo",
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                            "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD" }] } }] }]
            }))
            .unwrap();
            Ok(orbital_core::runtime::LazyProgram { schema })
        }
    }

    #[test]
    fn the_first_request_naming_a_lazy_orbital_loads_it_and_a_name_no_page_declares_stays_not_found() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let source = Arc::new(OneLazy(Default::default()));
        runtime.set_lazy_source(source.clone());
        let mut program = serde_json::to_value(dispatching_program()).unwrap();
        program["lazyPages"] = serde_json::json!([{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb", "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "embeds": [] }] }]);
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        let (message, _) = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Nowhere", "targetTrait": "Hear", "event": "HEARD" })).unwrap_err();
        assert_eq!(message, "Orbital not found: Nowhere");
        assert_eq!(source.0.load(Ordering::SeqCst), 0, "control: an unknown name reads no lazy file");
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Late", "targetTrait": "Hear", "event": "HEARD" })).unwrap();
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["states"]["Hear"], "heard", "{answer}");
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_request_without_a_trait_discovers_its_handlers_and_never_takes_carried_traits() {
        let runtime = desk();
        let discovered = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "ADD_NOTE", "viewer": { "id": "u1" } })).unwrap();
        assert_eq!(discovered["success"], true, "{discovered}");
        assert_eq!(note_titles(&runtime), ["via request"], "discovery found Notes");
        for traits in [serde_json::json!([]), serde_json::json!([{ "trait": "Notes", "from": "idle" }])] {
            let refused = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "ADD_NOTE", "traits": traits, "viewer": { "id": "u1" } })).unwrap();
            assert_eq!(refused["rejections"][0]["code"], "client-circuit-state-refused", "{refused}");
        }
        assert_eq!(note_titles(&runtime).len(), 1, "nothing carried was run");
    }

    /// `dispatching_program` with its traits on the route page `/desk` and a `Seeder` that hears the route mount's `$MOUNT`.
    fn desk_with_a_mount_listener() -> Arc<Host> {
        desk_hearing_mount("route")
    }

    /// The desk whose `Seeder` writes the `$MOUNT` payload's `field` to `got`.
    fn desk_hearing_mount(field: &str) -> Arc<Host> {
        let mut program = serde_json::to_value(dispatching_program()).unwrap();
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "Seeder", "linkedEntity": "Note",
            "listens": [{ "event": "$MOUNT", "triggers": "SEED_PAGE" }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "SEED_PAGE", "name": "Seed page", "payloadSchema": [{ "name": "route", "type": "string", "required": true }, { "name": "crumb", "type": "string" }] }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": [["set", "@entity.got", format!("@payload.{field}")]] }]
            }
        }));
        program["orbitals"][0]["pages"] = serde_json::json!([{ "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Agent" }, { "ref": "Notes" }] }]);
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        runtime
    }

    #[test]
    fn a_mount_request_naming_its_route_announces_mount_before_its_seeds() {
        let runtime = desk_with_a_mount_listener();
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-m", "mount": [{ "trait": "Agent", "event": "INIT" }], "route": "/desk" })).unwrap();
        let turn = runtime.kernel.host_turn(Some("tab-m"));
        let got = serde_json::to_value(&turn.snapshot_trait("Seeder", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["got"].clone();
        assert_eq!(got, "/desk", "the $MOUNT listener heard the route (EXEC-SEED-7, twin of the embedded server host)");
    }

    #[test]
    fn a_mount_request_carries_its_crumb_to_the_mount_listener() {
        let runtime = desk_hearing_mount("crumb");
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-c", "mount": [{ "trait": "Agent", "event": "INIT" }], "route": "/desk", "crumb": "Desk home" })).unwrap();
        let turn = runtime.kernel.host_turn(Some("tab-c"));
        let got = serde_json::to_value(&turn.snapshot_trait("Seeder", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["got"].clone();
        assert_eq!(got, "Desk home", "the $MOUNT listener heard the request's crumb (G-ORB-646)");

        let plain = desk_hearing_mount("crumb");
        dispatch_request(&plain, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-d", "mount": [{ "trait": "Agent", "event": "INIT" }], "route": "/desk" })).unwrap();
        let turn_a = plain.kernel.host_turn(Some("tab-d"));
        let got = serde_json::to_value(&turn_a.snapshot_trait("Seeder", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["got"].clone();
        assert_ne!(got, "Desk home", "control: a request with no crumb delivers none");
    }

    fn seeder_heard(runtime: &Host) -> serde_json::Value {
        let turn = runtime.kernel.program_turn();
        serde_json::to_value(&turn.snapshot_trait("Seeder", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["got"].clone()
    }

    #[test]
    fn a_guest_mount_carries_the_navigates_crumb_to_the_mount_listener() {
        let runtime = desk_hearing_mount("crumb");
        let guest = GuestOf { host: Arc::clone(&runtime), live: Mutex::new(runtime.subscribe_live()) };
        let seeds = [orbital_core::effects::MountSeed { r#trait: "Agent".to_string(), event: orbital_core::effects::LifecycleEvent::Init }];
        mounted(&guest, Some("/desk"), Some("Desk home"), &seeds).expect("the guest mount runs");
        assert_eq!(seeder_heard(&runtime), serde_json::json!("Desk home"),"the $MOUNT listener heard the crumb the navigate carried (G-ORB-646)");
    }

    #[test]
    fn control_a_guest_mount_with_no_crumb_delivers_none() {
        let runtime = desk_hearing_mount("crumb");
        let guest = GuestOf { host: Arc::clone(&runtime), live: Mutex::new(runtime.subscribe_live()) };
        let seeds = [orbital_core::effects::MountSeed { r#trait: "Agent".to_string(), event: orbital_core::effects::LifecycleEvent::Init }];
        mounted(&guest, Some("/desk"), None, &seeds).expect("the guest mount runs");
        assert_ne!(seeder_heard(&runtime), serde_json::json!("Desk home"),"control: no crumb in, none heard");
    }

    /// A `Seeder` whose `$MOUNT` listener writes a `Card` through a keyed self `program/dispatch` (a deferred ask whose
    /// work is a dispatch of its own), and a `/shelf` page whose `Shelf` lists the cards on `INIT`.
    fn shelf_seeded_by_a_deferred_write() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(shelf_program(true)).unwrap()).unwrap();
        runtime
    }

    /// The `Shelf` program; `listening` decides whether its `Seeder` hears `$MOUNT`. `Shelf` emits the cards it listed as `SEEN`.
    fn shelf_program(listening: bool) -> serde_json::Value {
        let machine = |events: serde_json::Value, transitions: serde_json::Value| {
            serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions })
        };
        serde_json::json!({
            "name": "Shelf",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Shelf",
                "entity": { "name": "Card", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }, { "name": "label", "type": "string" }] },
                "traits": [{
                    "name": "Seeder", "linkedEntity": "Card",
                    "listens": if listening { serde_json::json!([{ "event": "$MOUNT", "triggers": "SEED_PAGE" }]) } else { serde_json::json!([]) },
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "SEED_PAGE", "name": "Seed page" }, { "key": "SEEDED", "name": "Seeded" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": [["program/dispatch", "Shelf.Writer.WRITE", {},
                                { "orbital": "Shelf", "targetTrait": "Writer", "event": "WRITE", "wire": true, "client": false },
                                { "key": "seed-write", "emit": { "success": "SEEDED", "failure": "SEEDED" } }]] },
                            { "from": "idle", "to": "idle", "event": "SEEDED", "effects": [] }]))
                }, {
                    "name": "Writer", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "WRITE", "name": "Write" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "WRITE", "effects": [["persist", "create", "Card", { "id": "c1", "label": "seeded" }]] }]))
                }, {
                    "name": "Shelf", "linkedEntity": "Card",
                    "emits": [{ "event": "SEEN" }],
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "L", "name": "Listed" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Card", { "emit": { "success": "L" } }]] },
                            { "from": "idle", "to": "idle", "event": "L", "effects": [["emit", "SEEN", { "listed": "@payload" }]] }]))
                }],
                "pages": [{ "name": "ShelfPage", "path": "/shelf", "traits": [{ "ref": "Shelf" }] }]
            }]
        })
    }

    /// `shelf_program(true)` whose `Seeder` first dispatches, keyed, into a `Signer` in a `seed-x` session (`input` as given)
    /// and only on its answer dispatches the write, as std-mock-seed signs a writer in before its chunk.
    fn chained_shelf_program(input: bool) -> serde_json::Value {
        let mut program = shelf_program(true);
        let traits = program["orbitals"][0]["traits"].as_array_mut().unwrap();
        let transitions = serde_json::json!([
                { "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": [["program/dispatch", "Shelf..$MOUNT", {},
                    { "orbital": "Shelf", "event": "$MOUNT", "mount": [], "clientId": "seed-x", "wire": true, "client": false },
                    { "key": "seed-mount", "emit": { "success": "SEED_MOUNTED", "failure": "SEEDED" } }]] },
                { "from": "idle", "to": "idle", "event": "SEED_MOUNTED", "effects": [["program/dispatch", "Shelf.Signer.ACT", {},
                    { "orbital": "Shelf", "targetTrait": "Signer", "event": "ACT", "clientId": "seed-x", "input": input, "wire": true, "client": false },
                    { "key": "seed-signin", "emit": { "success": "SIGNED", "failure": "SEEDED" } }]] },
                { "from": "idle", "to": "idle", "event": "SIGNED", "effects": [["program/dispatch", "Shelf.Writer.WRITE", {},
                    { "orbital": "Shelf", "targetTrait": "Writer", "event": "WRITE", "clientId": "seed-x", "wire": true, "client": false },
                    { "key": "seed-write", "emit": { "success": "SEEDED", "failure": "SEEDED" } }]] },
                { "from": "idle", "to": "idle", "event": "SEEDED", "effects": [] }]);
        traits[0]["stateMachine"] = serde_json::json!({
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "SEED_PAGE", "name": "Seed page" }, { "key": "SEED_MOUNTED", "name": "Seed mounted" }, { "key": "SIGNED", "name": "Signed" }, { "key": "SEEDED", "name": "Seeded" }],
            "transitions": transitions
        });
        traits.push(serde_json::json!({
            "name": "Signer", "linkedEntity": "Card",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "ACT", "name": "Act", "input": input }], "transitions": [{ "from": "idle", "to": "idle", "event": "ACT", "effects": [] }] }
        }));
        program["orbitals"][0]["osGrants"] = serde_json::json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] });
        program
    }

    /// `guest_open_answer` for a program whose `Seeder` names the `seed-x` session: the guest keeps the `proc` grant it
    /// declares, which its opener holds.
    fn naming_guest_open_answer(program: serde_json::Value) -> String {
        guest_open_answer_with(
            program,
            serde_json::json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] }),
            serde_json::json!({ "route": "/shelf", "declared": true, "integrations": "live" }),
        )
    }

    /// `chained_shelf_program(true)` whose `Signer` answers only after a keyed `os/getenv` of its own, as std-dev-personas
    /// reads the emulator host before it signs a seed session in; the guest is granted that variable.
    fn env_chained_shelf_program() -> serde_json::Value {
        let mut program = chained_shelf_program(true);
        let signer = &mut program["orbitals"][0]["traits"].as_array_mut().unwrap()[3];
        signer["stateMachine"] = serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "ACT", "name": "Act", "input": true }, { "key": "GOT", "name": "Got" }, { "key": "SIGNED_IN", "name": "Signed in" }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "ACT", "effects": [["os/getenv", "HOME", { "key": "who", "emit": { "success": "GOT", "failure": "GOT" } }]] },
                { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "SIGNED_IN", {}]] },
                { "from": "idle", "to": "idle", "event": "SIGNED_IN", "effects": [] }] });
        signer["emits"] = serde_json::json!([{ "event": "SIGNED_IN" }]);
        program["orbitals"][0]["osGrants"]["env"] = serde_json::json!(["HOME"]);
        program
    }

    /// `chained_shelf_program(false)` whose `Seeder` is a page trait with an `INIT` of its own, as a catalog guest composes
    /// a page trait that is a seed of the mount and its `$MOUNT` listener at once.
    fn page_seeder_shelf_program() -> serde_json::Value {
        let mut program = chained_shelf_program(false);
        let seeder = &mut program["orbitals"][0]["traits"][0]["stateMachine"];
        seeder["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "INIT", "name": "Init" }));
        seeder["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }));
        program["orbitals"][0]["pages"][0]["traits"] = serde_json::json!([{ "ref": "Seeder" }, { "ref": "Shelf" }]);
        program
    }

    #[test]
    fn a_hosted_guest_runs_the_mount_listener_it_also_seeds_before_any_seed_lifecycle() {
        let answer = naming_guest_open_answer(page_seeder_shelf_program());
        assert!(answer.contains("SEEN") && answer.contains("c1"), "the Seeder's $MOUNT work is not held for its own INIT (EXEC-SEED-7 precedes EXEC-SEED-2): {answer}");
    }

    #[test]
    fn a_hosted_guest_mounts_its_page_after_a_chain_whose_step_waits_on_a_keyed_os_ask() {
        let answer = guest_open_answer_with(
            env_chained_shelf_program(),
            serde_json::json!({ "env": ["HOME"], "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] }),
            serde_json::json!({ "route": "/shelf", "declared": true, "integrations": "live", "grants": { "env": ["HOME"] } }),
        );
        assert!(answer.contains("SEEN") && answer.contains("c1"), "the sign-in step's keyed os/getenv is part of the listener's lineage (EXEC-SEED-7): {answer}");
    }

    /// The `Shelf` program opened as a guest at `/shelf` by an `Opener` program served here; the open's answer as text.
    fn guest_shelf_open_answer(listening: bool) -> String {
        guest_open_answer(shelf_program(listening))
    }

    fn guest_open_answer(program: serde_json::Value) -> String {
        guest_open_answer_with(program, serde_json::json!({}), serde_json::json!({ "route": "/shelf", "integrations": "live" }))
    }

    #[test]
    fn a_hosted_guest_mounts_its_page_after_a_chain_of_deferred_dispatches_its_mount_listener_made() {
        let answer = naming_guest_open_answer(chained_shelf_program(false));
        assert!(answer.contains("SEEN") && answer.contains("c1"), "the page listed the row written after the listener's keyed sign-in step settled (EXEC-SEED-7): {answer}");
    }

    #[test]
    fn a_hosted_guest_mounts_its_page_after_a_chain_through_an_input_dispatch() {
        let answer = naming_guest_open_answer(chained_shelf_program(true));
        assert!(answer.contains("SEEN") && answer.contains("c1"), "an input: true step is part of the listener's lineage too (EXEC-SEED-7): {answer}");
    }

    // The box's shape (project-friday-m1-2 on the launchpad): a viewer's opener asks its hosted guest for a step naming no
    // session; that step is the guest program's own (EXEC-DIST-9), and it signs out the session it names under
    // the `proc` mailbox post grant its opener passed it (EXEC-BOUND-7).
    #[test]
    fn a_viewer_openers_dispatch_into_its_hosted_guest_is_the_guests_program_step() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = serde_json::json!({
            "name": "Signer", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Signer", "linkedEntity": "Person", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "out" }, { "name": "refused" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "OUT", "effects": [["identity/sign-out", "tab-9", { "emit": { "success": "OUT_OK", "failure": "OUT_FAIL" } }]] },
                        { "from": "idle", "to": "out", "event": "OUT_OK" },
                        { "from": "idle", "to": "refused", "event": "OUT_FAIL" }
                    ] } }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Signer" }] }]
            }]
        });
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] },
                            { "key": "ASK", "name": "Ask" }, { "key": "OPENED", "name": "Opened" }, { "key": "ANSWERED", "name": "Answered" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live", "grants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] } }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "Main.Signer.OUT", {}, { "guest": "@entity.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "failed: ", ["json/stringify", "@payload"]]]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let (tx, rx) = std::sync::mpsc::channel();
        let host = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let send = |event: &str, payload: serde_json::Value| {
                let args: Vec<Value> = [
                    serde_json::json!(format!("Opener.Opener.{event}")),
                    payload,
                    serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": event, "clientId": "tab-g" }),
                ]
                .iter()
                .map(|a| serde_json::from_value(a.clone()).unwrap())
                .collect();
                orbital_core::effects::executor::SubstrateHandler::run(host.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message)
            };
            let answered = send("OPEN", serde_json::json!({ "program": guest })).and_then(|_| {
                let parked = parks_on_host_asks(&host);
                send("ASK", serde_json::json!({})).map(|_| {
                    let turn = host.kernel.host_turn(Some("tab-g"));
                    let answer = serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["answer"].to_string();
                    (answer, parks_on_host_asks(&host) > parked)
                })
            });
            let _ = tx.send(answered);
        });
        let (answer, parked) = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the ask settles").unwrap();
        assert!(answer.contains(r#"\"Signer\":\"out\""#), "{answer}");
        assert!(parked, "the opener's turn waited on its hosted guest's dispatch in place (G-ORBITAL-CORE-369): {answer}");
    }

    fn parks_on_host_asks(runtime: &Host) -> u64 {
        let tables = orbital_core::json_value::value_to_json(&runtime.kernel.tables_fact());
        tables.as_array().unwrap().iter().find(|t| t["table"] == "parksOnHostAsks").expect("the park table")["entries"].as_f64().unwrap() as u64
    }

    // G-ORBITAL-SHELL-RUST-090: a `.lolo` kernel's dry `kernel/step` into its hosted guest, from a turn that parks, is a
    // host ask the turn parks on, so the host's wait on the guest's reply holds an I/O-pool thread, never a scheduler thread.
    #[test]
    fn a_dry_kernel_step_into_a_hosted_guest_from_a_parking_turn_parks_on_a_host_ask() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = serde_json::json!({
            "name": "Counted", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
                "traits": [{ "name": "Counter", "linkedEntity": "Tally", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "bumped" }],
                    "events": [{ "key": "BUMP", "name": "Bump" }],
                    "transitions": [{ "from": "idle", "to": "bumped", "event": "BUMP", "effects": [["set", "@entity.count", 1]] }] } }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Counter" }] }]
            }]
        });
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] },
                            { "key": "STEP", "name": "Step" }, { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                            { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.answer", ["json/stringify", ["kernel/step", "@entity.guest", { "trait": "Counter", "from": "idle", "event": "BUMP" }]]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "failed: ", ["json/stringify", "@payload"]]]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let (tx, rx) = std::sync::mpsc::channel();
        let host = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let send = |event: &str, payload: serde_json::Value| {
                let args: Vec<Value> = [
                    serde_json::json!(format!("Opener.Opener.{event}")),
                    payload,
                    serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": event, "clientId": "tab-g" }),
                ]
                .iter()
                .map(|a| serde_json::from_value(a.clone()).unwrap())
                .collect();
                orbital_core::effects::executor::SubstrateHandler::run(host.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message)
            };
            let answered = send("OPEN", serde_json::json!({ "program": guest })).and_then(|_| {
                let parked = parks_on_host_asks(&host);
                send("STEP", serde_json::json!({})).map(|_| {
                    let turn = host.kernel.host_turn(Some("tab-g"));
                    let answer = serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["answer"].to_string();
                    (answer, parks_on_host_asks(&host) > parked)
                })
            });
            let _ = tx.send(answered);
        });
        let (answer, parked) = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the step settles").unwrap();
        assert!(answer.contains(r#"\"fired\":true"#) && answer.contains(r#"\"to\":\"bumped\""#), "the guest's step answered: {answer}");
        assert!(parked, "the opener's turn took the hosted guest's step in place on its scheduler thread: {answer}");
    }

    fn guest_open_answer_with(program: serde_json::Value, opener_grants: serde_json::Value, open: serde_json::Value) -> String {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": opener_grants,
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] },
                            { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "failed: ", ["json/stringify", "@payload"]]]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let (tx, rx) = std::sync::mpsc::channel();
        let host = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let args: Vec<Value> = [
                serde_json::json!("Opener.Opener.OPEN"),
                serde_json::json!({ "program": program }),
                serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": "OPEN", "clientId": "tab-g" }),
            ]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
            let answered = orbital_core::effects::executor::SubstrateHandler::run(host.substrate.as_ref(), "program/dispatch", &args)
                .map_err(|f| f.message)
                .map(|_| {
                    let turn = host.kernel.host_turn(Some("tab-g"));
                    serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["answer"].to_string()
                });
            let _ = tx.send(answered);
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the open settles").unwrap()
    }

    /// A program whose page holds a `[client]` trait painting `face` and a server trait painting `back` on INIT, which
    /// counts on STORE.
    fn split_program() -> serde_json::Value {
        let machine = |events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions });
        serde_json::json!({
            "name": "Split", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Split",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
                "traits": [
                    { "name": "Face", "linkedEntity": "Cell", "dispatch": "client", "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "face" }]] }])) },
                    { "name": "Back", "linkedEntity": "Cell", "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "STORE", "name": "Store" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "aside", { "type": "typography", "content": "back" }]] },
                            { "from": "idle", "to": "idle", "event": "STORE", "effects": [["set", "@entity.n", ["+", "@entity.n", 1]], ["render-ui", "aside", { "type": "typography", "content": ["str/concat", "back ", "@entity.n"] }]] }])) }
                ],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Face" }, { "ref": "Back" }] }]
            }]
        })
    }

    /// A program declaring `en` and `ar` whose `Greeter` asks a fetch on `GO` and, when the fetch's `L` arrives, keeps the
    /// greeting it reads in the locale it runs in.
    fn greeting_program() -> serde_json::Value {
        serde_json::json!({
            "name": "App", "typeContractVersion": 1, "locales": ["en", "ar"],
            "messages": { "en": { "App:hello": "Hello" }, "ar": { "App:hello": "Marhaba" } },
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Pick", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
                "traits": [{
                    "name": "Greeter", "linkedEntity": "Pick",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO", "name": "Go" }, { "key": "L", "name": "Listed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["fetch", "Card", { "emit": { "success": "L" } }]] },
                            { "from": "idle", "to": "idle", "event": "L", "effects": [["set", "@entity.seen", ["i18n/t", "App:hello"]]] }] }
                }]
            }, {
                "name": "Cards",
                "entity": { "name": "Card", "persistence": "persistent", "collection": "cards", "read_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": []
            }]
        })
    }

    /// What `Greeter` kept after a `GO` leg entered in `locale`: answered natively, or by a `.lolo` leg whose fetch's `L`
    /// arrives on a later step of the leg (a turn after the one that asked).
    fn greeting_after_a_leg(locale: Option<&str>, lolo: bool, later: bool) -> String {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(greeting_program()).unwrap()).unwrap();
        mount_session(&host, "tab-1");
        let mut request = serde_json::json!({ "orbital": "Main", "targetTrait": "Greeter", "event": "GO", "clientId": "tab-1", "wire": true, "client": false });
        if let Some(locale) = locale {
            request["locale"] = serde_json::json!(locale);
        }
        let Value::Object(options) = serde_json::from_value::<Value>(request).unwrap() else { panic!() };
        let payload = Value::Null;
        if !lolo {
            host.request_answer(&payload, &options).expect("the native leg answers");
        } else {
            let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
            guest.drive_by_lolo().unwrap();
            let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&payload, &options).map_err(|f| f.message).expect("the leg begins"));
            let id = begun["leg"].as_str().unwrap().to_string();
            for event in ["GO", "L"] {
                if !later {
                    within(&guest, &id, || stepped(&guest, "Greeter", None, event, Value::Null, Some(&id))).unwrap();
                    continue;
                }
                let (tx, rx) = std::sync::mpsc::channel();
                within(&guest, &id, || {
                    guest.step_later(orbital_core::runtime::kernel::guest_hosting::GuestStepLater { trait_name: "Greeter", row: None, event, payload: Value::Null, tick: None, leg: Some(&id), held: None, frame: None, op: None, asker: orbital_core::runtime::kernel::guest_hosting::StepAsker::Leg, done: Box::new(move |outcomes| {
                        let _ = tx.send(outcomes);
                    }) });
                    Ok(())
                })
                .unwrap();
                rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the step answers").expect("the step commits");
            }
            guest.finish_leg(&id).map_err(|f| f.message).unwrap();
        }
        let turn = host.kernel.host_turn(Some("tab-1"));
        serde_json::to_value(&turn.snapshot_trait("Greeter", None).entity).unwrap()["seen"].as_str().unwrap_or_default().to_string()
    }

    // G-CROSS-992 (EXEC-SEED-1): the locale a request entered with is the locale its dispatch runs in on every turn.
    #[test]
    fn a_native_leg_with_a_suspending_ask_answered_later_runs_its_trait_in_the_requests_locale() {
        assert_eq!(greeting_after_a_leg(Some("ar"), false, false), "Marhaba");
    }

    #[test]
    fn a_lolo_leg_whose_ask_is_answered_on_a_later_step_runs_that_step_in_the_requests_locale() {
        assert_eq!(greeting_after_a_leg(Some("ar"), true, false), "Marhaba");
    }

    #[test]
    fn control_a_leg_naming_no_locale_runs_its_trait_in_the_first_declared_locale_natively_and_through_lolo() {
        assert_eq!(greeting_after_a_leg(None, false, false), "Hello");
        assert_eq!(greeting_after_a_leg(None, true, false), "Hello");
    }

    #[test]
    fn a_lolo_leg_commit_posted_in_the_leg_runs_in_the_requests_locale() {
        assert_eq!(greeting_after_a_leg(Some("ar"), true, true), "Marhaba");
    }

    #[test]
    fn control_a_posted_leg_commit_naming_no_locale_runs_in_the_first_declared_one() {
        assert_eq!(greeting_after_a_leg(None, true, true), "Hello");
    }

    /// Each of `legs` answered by a fresh host running `program`: natively, or through a `.lolo` leg (`begin_leg`, one
    /// committed step per trait the run names, inside the leg, then `finish_leg`).
    fn leg_answers(program: &serde_json::Value, legs: &[serde_json::Value], lolo: bool) -> Vec<serde_json::Value> {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(program.clone()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let value = |json: serde_json::Value| -> Value { serde_json::from_value(json).unwrap() };
        legs.iter()
            .map(|leg| {
                let Value::Object(options) = value(leg.clone()) else { panic!("a leg's options are a record") };
                let payload = value(serde_json::json!({}));
                let answer = if !lolo {
                    host.request_answer(&payload, &options).expect("the native leg answers")
                } else {
                    let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&payload, &options).map_err(|f| f.message).expect("the leg begins"));
                    let id = begun["leg"].as_str().expect("a leg handle").to_string();
                    let run = &begun["run"];
                    let steps: Vec<(String, String)> = match run["kind"].as_str() {
                        Some("mount") => run["seeds"].as_array().unwrap().iter().map(|s| (s["trait"].as_str().unwrap().to_string(), s["event"].as_str().unwrap().to_string())).collect(),
                        Some("targeted") => vec![(run["trait"].as_str().unwrap().to_string(), run["event"].as_str().unwrap().to_string())],
                        other => panic!("run kind {other:?}"),
                    };
                    let row = run["entityId"].as_str().map(str::to_string);
                    if let Some(mount) = leg["mount"].as_array() {
                        let asked: Vec<(String, String)> = mount.iter().map(|s| (s["trait"].as_str().unwrap().to_string(), s["event"].as_str().unwrap().to_string())).collect();
                        assert!(steps.iter().all(|step| asked.contains(step)), "the leg names only seeds the mount asks: {begun}");
                    }
                    for (trait_name, event) in steps {
                        let payload = value(run["payload"].clone());
                        let outcomes = within(&guest, &id, || stepped(&guest, &trait_name, row.as_deref(), &event, payload, Some(&id))).expect("the step commits");
                        let answered: Vec<&str> = outcomes.iter().map(|(name, _)| name.as_str()).collect();
                        assert!(answered.contains(&trait_name.as_str()), "the {trait_name} {event} step answered no outcome of its trait: {answered:?}");
                    }
                    guest.finish_leg(&id).map_err(|f| f.message).expect("the leg finishes")
                };
                orbital_core::json_value::value_to_json(&answer)
            })
            .collect()
    }

    // G-ORBITAL-CORE-366: a leg answered once its dispatch lands, holding no thread while it runs, answers what the
    // leg that waits answers.
    #[test]
    fn a_leg_answered_when_its_dispatch_lands_answers_what_the_waiting_leg_answers() {
        let answers = |later: bool| -> Vec<serde_json::Value> {
            let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
            host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
            split_legs()
                .iter()
                .map(|leg| {
                    let Value::Object(options) = serde_json::from_value::<Value>(leg.clone()).unwrap() else { panic!("a leg's options are a record") };
                    let payload: Value = serde_json::from_value(serde_json::json!({})).unwrap();
                    let answer = if later {
                        let (tx, rx) = std::sync::mpsc::channel();
                        host.request_answer_later(&payload, &options, Posted::default(), Box::new(move |answered| tx.send(answered).unwrap()));
                        rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the leg answers once its dispatch lands")
                    } else {
                        host.request_answer(&payload, &options)
                    };
                    orbital_core::json_value::value_to_json(&answer.expect("the leg answers"))
                })
                .collect()
        };
        let (waited, landed) = (answers(false), answers(true));
        assert_eq!(waited.len(), 2);
        assert_eq!(waited, landed);
    }

    /// `Log` keeps the words its session's `SAY` requests bring, in the order they ran. `Door` answers a request of the
    /// program's own HTTP door by a keyed dispatch into the program itself, as `std-http-dispatch` does.
    fn saying_program() -> serde_json::Value {
        let routes = serde_json::json!({ "success": "ANSWERED", "failure": "REFUSED" });
        let glance = serde_json::json!({ "wire": true, "client": true, "orbital": "Desk", "targetTrait": "", "entityId": "", "route": "", "traits": null, "mount": [], "unmount": [], "framesSince": null, "clientId": "ana", "sight": "@payload.sight", "order": "@payload.order", "key": "@payload.sight", "emit": routes });
        serde_json::json!({
            "name": "Say", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Said", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "string", "default": "" }] },
                "traits": [{ "name": "Log", "linkedEntity": "Said", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "SAY", "name": "Say", "input": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "SAY", "effects": [["set", "@entity.words", ["str/concat", "@entity.words", "@payload.word"]]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Log" }] }]
            }, {
                "name": "Http", "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "entity": { "name": "Answers", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answered", "type": "number", "default": 0 }, { "name": "refused", "type": "string", "default": "" }] },
                "traits": [{ "name": "Door", "linkedEntity": "Answers", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "ASKED", "name": "Asked" }, { "key": "GLANCED", "name": "Glanced" }, { "key": "ANSWERED", "name": "Answered" }, { "key": "REFUSED", "name": "Refused" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GLANCED", "effects": [["program/dispatch", "Desk..", {},
                            glance]] },
                        { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["program/dispatch", "Desk.Log.SAY", { "word": "@payload.word" },
                            { "wire": true, "client": true, "orbital": "Desk", "event": "SAY", "targetTrait": "Log", "clientId": "ana", "order": "@payload.order", "key": "@payload.word", "emit": routes }]] },
                        { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.answered", ["+", "@entity.answered", 1]]] },
                        { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload.error"]] }] } }]
            }]
        })
    }

    fn saying_host() -> Arc<Host> {
        saying_host_as(HostConfig::default())
    }

    fn saying_host_as(config: HostConfig) -> Arc<Host> {
        let host = Host::with_config(Arc::new(DriverAdapter::memory()), config).shared();
        host.register_schema(serde_json::from_value(saying_program()).unwrap()).unwrap();
        host
    }

    type Answered = std::sync::mpsc::Receiver<Result<Value, LegFailure>>;

    fn ask_numbered(host: &Arc<Host>, word: &str, options: serde_json::Value) -> Answered {
        let Value::Object(options) = serde_json::from_value::<Value>(options).unwrap() else { panic!("a leg's options are a record") };
        let (tx, rx) = std::sync::mpsc::channel();
        let payload = Value::record([("word", Value::from(word))]);
        host.request_answer_later(&payload, &options, Posted::default(), Box::new(move |answered| { let _ = tx.send(answered); }));
        rx
    }

    /// Request `number` of `client`'s kernel `by`: a click that says its own number.
    fn say(host: &Arc<Host>, client: &str, by: &str, number: u64, floor: u64) -> Answered {
        ask_numbered(host, &number.to_string(), serde_json::json!({ "orbital": "Desk", "event": "SAY", "targetTrait": "Log", "clientId": client, "order": { "by": by, "number": number, "floor": floor } }))
    }

    fn mount_numbered(host: &Arc<Host>, client: &str, by: &str, number: u64, floor: u64) -> Answered {
        ask_numbered(host, "", serde_json::json!({ "orbital": "Desk", "event": "INIT", "mount": [{ "trait": "Log", "event": "INIT" }], "route": "/", "clientId": client, "order": { "by": by, "number": number, "floor": floor } }))
    }

    /// The code an answer was refused with; `None` for one that ran.
    fn told(answered: &Answered) -> Option<&'static str> {
        answered.recv_timeout(std::time::Duration::from_secs(10)).expect("every request is answered").err().map(|(_, code, _)| code)
    }

    fn said(host: &Host, client: &str) -> String {
        let entity = serde_json::to_value(&host.kernel.host_turn(Some(client)).snapshot_trait("Log", None).entity).unwrap();
        entity["words"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a_numbered_request_that_overtakes_its_mount_and_an_earlier_one_runs_in_its_place() {
        let host = saying_host();
        let (third, second) = (say(&host, "ana", "k", 3, 1), say(&host, "ana", "k", 2, 1));
        assert!(third.recv_timeout(std::time::Duration::from_millis(50)).is_err(), "it waits for the mount");
        let mount = mount_numbered(&host, "ana", "k", 1, 1);
        assert_eq!([told(&mount), told(&second), told(&third)], [None; 3]);
        assert_eq!(said(&host, "ana"), "23");
    }

    #[test]
    fn control_requests_with_no_order_run_as_they_arrive_on_the_native_host() {
        let host = saying_host();
        mount_session(&host, "ana");
        for word in ["3", "2"] {
            assert_eq!(told(&ask_numbered(&host, word, serde_json::json!({ "orbital": "Desk", "event": "SAY", "targetTrait": "Log", "clientId": "ana" }))), None);
        }
        assert_eq!(said(&host, "ana"), "32");
    }

    #[test]
    fn a_numbered_request_sent_twice_runs_once_on_the_native_host() {
        let host = saying_host();
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
        assert_eq!(told(&say(&host, "ana", "k", 2, 2)), None);
        assert_eq!(told(&say(&host, "ana", "k", 2, 2)), Some("REQUEST_STALE"));
        assert_eq!(said(&host, "ana"), "2");
    }

    #[test]
    fn a_floor_past_a_lost_request_runs_what_waited_for_it_on_the_native_host() {
        let host = saying_host();
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
        let (third, fourth) = (say(&host, "ana", "k", 3, 2), say(&host, "ana", "k", 4, 3));
        assert_eq!([told(&third), told(&fourth)], [None; 2]);
        assert_eq!(said(&host, "ana"), "34");
    }

    #[test]
    fn a_native_host_that_knows_no_client_takes_up_at_its_floor() {
        let host = saying_host();
        let ninth = say(&host, "ana", "k", 9, 8);
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 8, 8)), None);
        assert_eq!(told(&ninth), None);
        assert_eq!(said(&host, "ana"), "9");
    }

    fn session_lives(host: &Host) -> serde_json::Value {
        let tables = serde_json::to_value(host.kernel.tables_fact()).unwrap();
        tables.as_array().unwrap().iter().find(|table| table["table"] == "sessionLives").unwrap()["entries"].clone()
    }

    #[test]
    fn a_mount_sent_while_a_request_of_an_unknown_session_was_out_runs_after_its_refusal_on_the_native_host() {
        let host = saying_host();
        assert_eq!(told(&say(&host, "ana", "k", 5, 5)), Some("SESSION_ENDED"));
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 6, 5)), None);
        assert_eq!(told(&say(&host, "ana", "k", 7, 7)), None);
        assert_eq!(said(&host, "ana"), "7");
    }

    /// A page load of `ana` under client kernel `by`: its first request, made before its mount, then the mount, then six more
    /// after `gap`, each sent while the mount has no answer yet; `mounts` of the six are mounts of their own.
    fn reloaded(host: &Arc<Host>, by: &str, gap: std::time::Duration, mounts: u64) -> Vec<Option<&'static str>> {
        let first = say(host, "ana", by, 1, 1);
        let mount = mount_numbered(host, "ana", by, 2, 1);
        std::thread::sleep(gap);
        let rest: Vec<Answered> = (3..=8).map(|number| if number - 3 < mounts { mount_numbered(host, "ana", by, number, 2) } else { say(host, "ana", by, number, 2) }).collect();
        [first, mount].iter().chain(&rest).map(told).collect()
    }

    #[test]
    fn requests_sent_while_a_reloaded_pages_mount_runs_are_answered_on_the_native_host() {
        for mounts in [0, 1, 6] {
            for streamed in [false, true] {
                let host = saying_host();
                assert!(host.kernel.keep_clock(), "a served host's kernel keeps its clock");
                let mut stream = None;
                for load in 0..60u64 {
                    let answers = reloaded(&host, &load.to_string(), std::time::Duration::from_micros(load * 20), mounts);
                    assert_eq!(answers[1..], vec![None; 7][..], "load {load}, {mounts} mounts, streamed {streamed}");
                    if streamed {
                        // The page before this one lets its stream go when the next one is loaded.
                        let _before = std::mem::replace(&mut stream, Some(host.kernel.open_session_stream("ana")));
                        stream = None;
                    }
                }
                drop(stream);
            }
        }
    }

    #[test]
    fn control_a_refused_request_with_no_order_leaves_nothing_on_the_native_host() {
        let host = saying_host();
        let asked = ask_numbered(&host, "5", serde_json::json!({ "orbital": "Desk", "event": "SAY", "targetTrait": "Log", "clientId": "ana" }));
        assert_eq!(told(&asked), Some("SESSION_ENDED"));
        assert_eq!(session_lives(&host).as_f64(), Some(0.0));
    }

    #[test]
    fn a_session_with_no_room_to_keep_a_request_refuses_it_by_name_on_the_native_host() {
        let host = saying_host();
        // As many as a mailbox holds.
        let held: Vec<Answered> = (2..=65_537u64).map(|number| say(&host, "ana", "k", number, 1)).collect();
        assert_eq!(told(&say(&host, "ana", "k", 65_538, 1)), Some("DISPATCH_REFUSED"));
        assert!(held.iter().all(|answered| answered.try_recv().is_err()), "control: those under the bound are kept");
    }

    #[test]
    fn a_request_that_cannot_be_read_holds_nothing_behind_it_on_the_native_host() {
        let host = saying_host();
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
        let held = say(&host, "ana", "k", 3, 2);
        let unread = ask_numbered(&host, "2", serde_json::json!({ "orbital": "Desk", "event": 7, "clientId": "ana", "order": { "by": "k", "number": 2, "floor": 2 } }));
        assert_eq!(told(&unread), Some("INVALID_REQUEST"));
        assert_eq!(told(&held), None);
        assert_eq!(said(&host, "ana"), "3");
    }

    #[test]
    fn a_mount_after_a_session_ended_with_requests_waiting_waits_for_none_of_them_on_the_native_host() {
        let host = saying_host();
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
        let (third, fourth) = (say(&host, "ana", "k", 3, 2), say(&host, "ana", "k", 4, 2));
        host.kernel.free_session("ana");
        assert_eq!([told(&third), told(&fourth)], [Some("SESSION_ENDED"); 2]);
        let mount = mount_numbered(&host, "ana", "k", 5, 2);
        assert_eq!(told(&say(&host, "ana", "k", 2, 2)), Some("SESSION_ENDED"));
        assert_eq!(told(&mount), None);
        assert_eq!(told(&say(&host, "ana", "k", 6, 6)), None);
        assert_eq!(said(&host, "ana"), "6");
    }

    #[test]
    fn a_gap_of_one_client_kernel_or_session_holds_no_other_on_the_native_host() {
        let host = saying_host();
        for client in ["ana", "bea"] {
            assert_eq!(told(&mount_numbered(&host, client, "k", 1, 1)), None);
        }
        let held = say(&host, "ana", "k", 3, 2);
        assert_eq!(told(&say(&host, "ana", "reloaded", 5, 5)), None);
        assert_eq!(told(&say(&host, "bea", "k", 2, 2)), None);
        assert!(held.try_recv().is_err());
        assert_eq!((said(&host, "ana"), said(&host, "bea")), ("5".to_string(), "2".to_string()));
    }

    #[test]
    fn a_session_that_ends_answers_the_requests_it_held_on_the_native_host() {
        let host = saying_host();
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
        let held = say(&host, "ana", "k", 3, 2);
        host.kernel.free_session("ana");
        assert_eq!(told(&held), Some("SESSION_ENDED"));
    }

    #[test]
    fn numbers_that_never_come_due_are_answered_at_the_hosts_session_expiry() {
        let host = saying_host_as(HostConfig { unconnected_session_expiry: Some(std::time::Duration::from_millis(50)), ..Default::default() });
        assert!(host.kernel.keep_clock(), "a served host's kernel keeps its clock");
        assert_eq!(told(&say(&host, "nobody", "k", 2, 1)), Some("SESSION_ENDED"));
    }

    #[test]
    fn numbered_requests_arriving_on_many_threads_run_in_the_order_they_were_made() {
        let host = saying_host();
        let last = 48u64;
        let answers: Vec<Option<&'static str>> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8u64)
                .map(|thread| {
                    let host = &host;
                    scope.spawn(move || {
                        // Each thread sends its share newest first.
                        let asked: Vec<Answered> = (1..=last).rev().filter(|number| number % 8 == thread).map(|number| match number {
                            1 => mount_numbered(host, "ana", "k", 1, 1),
                            _ => say(host, "ana", "k", number, 1),
                        }).collect();
                        asked.iter().map(told).collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
        });
        assert_eq!(answers, vec![None; last as usize]);
        assert_eq!(said(&host, "ana"), (2..=last).map(|number| number.to_string()).collect::<String>());
    }

    #[test]
    fn a_programs_own_http_door_runs_numbered_requests_in_order_holding_no_thread() {
        let host = saying_host();
        assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
        mount_session(&host, "door");
        // More held requests than the waiting lane has threads.
        let last = 200u64;
        for number in (2..=last).rev() {
            let payload: Value = serde_json::from_value(serde_json::json!({ "word": number.to_string(), "order": { "by": "k", "number": number, "floor": 2 } })).unwrap();
            host.dispatch(Some("door"), "Door", "default", "ASKED", payload).expect("the door asks");
        }
        let answers = || serde_json::to_value(&host.kernel.host_turn(Some("door")).snapshot_trait("Door", Some("default")).entity).unwrap();
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while answers()["answered"] != serde_json::json!(last - 1) {
            assert!(std::time::Instant::now() < give_up && answers()["refused"].as_str().unwrap_or_default().is_empty(), "{}", answers());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(said(&host, "ana"), (2..=last).map(|number| number.to_string()).collect::<String>());
    }

    /// `ana`'s page says `sight` through the program's own HTTP door, as `std-http-dispatch` passes it on.
    fn page_says_through_the_door(host: &Arc<Host>, sight: &str, number: u64) {
        let answers = || serde_json::to_value(&host.kernel.host_turn(Some("door")).snapshot_trait("Door", Some("default")).entity).unwrap();
        let before = answers()["answered"].as_u64().unwrap_or_default();
        let payload: Value = serde_json::from_value(serde_json::json!({ "sight": sight, "order": { "by": "k", "number": number, "floor": number } })).unwrap();
        host.dispatch(Some("door"), "Door", "default", "GLANCED", payload).expect("the door asks");
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while answers()["answered"].as_u64().unwrap_or_default() == before {
            assert!(std::time::Instant::now() < give_up && answers()["refused"].as_str().unwrap_or_default().is_empty(), "{}", answers());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_pages_word_reaches_its_session_through_the_programs_own_http_door() {
        for (last_word, kept) in [("hidden", true), ("visible", true), ("closing", false)] {
            let host = saying_host();
            host.kernel.set_unconnected_session_expiry(Some(std::time::Duration::from_secs(3600)));
            mount_session(&host, "door");
            assert_eq!(told(&mount_numbered(&host, "ana", "k", 1, 1)), None);
            assert_eq!(told(&say(&host, "ana", "k", 2, 2)), None);
            let stream = open_client_stream(&host, "ana");
            page_says_through_the_door(&host, "hidden", 3);
            drop(stream);
            if last_word != "hidden" {
                page_says_through_the_door(&host, last_word, 4);
            }
            owner_work_drained(&host);
            assert_eq!(host.kernel.frame_sessions().contains(&"ana".to_string()), kept, "{last_word}");
        }
    }

    #[test]
    fn a_numbered_request_answered_in_place_is_refused_by_name() {
        let host = saying_host();
        mount_session(&host, "ana");
        let options: Value = serde_json::from_value(serde_json::json!({ "orbital": "Desk", "event": "SAY", "targetTrait": "Log", "clientId": "ana", "order": { "by": "k", "number": 1, "floor": 1 } })).unwrap();
        let Value::Object(options) = options else { panic!("a leg's options are a record") };
        let refused = host.request_answer(&Value::Null, &options).expect_err("it may wait, so it is not answered in place");
        assert_eq!(refused.1, "INVALID_REQUEST");
        assert_eq!(said(&host, "ana"), "");
    }

    #[test]
    fn a_lolo_leg_answers_the_same_wire_value_as_the_native_leg() {
        let native = leg_answers(&split_program(), &split_legs(), false);
        let lolo = leg_answers(&split_program(), &split_legs(), true);
        assert_eq!(native.len(), 2);
        assert!(native[1]["success"] == true, "control: the native STORE leg succeeds: {}", native[1]);
        for (n, l) in native.iter().zip(&lolo) {
            assert_eq!(n, l, "a .lolo leg answers what the native leg answers");
        }
    }

    /// The Back trait's row and every live item after a STORE completion reaches a fresh split host: run by its sink,
    /// or held, handed out on a tick pass, and run by a `.lolo` leg (begin { run }, one committed step, finish).
    fn completion_answers(lolo: bool) -> (serde_json::Value, String, Vec<String>) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        use orbital_core::runtime::os_host::completion::OsCompletionSink as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let mut live = host.subscribe_live();
        let site = orbital_core::runtime::resumable::CallSite {
            orbital: Some("Split".to_string()),
            trait_name: "Back".to_string(),
            follow_on: false,
            entity_id: orbital_core::RUNTIME_SINGLETON.to_string(),
            emit: orbital_core::runtime::resumable::CallRoutes { success: Some("STORE".to_string()), ..Default::default() },
        };
        if lolo {
            guest.drive_by_lolo().unwrap();
        }
        let call = orbital_core::runtime::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some("k1".into()), caller: None, record: None, site: Some(site.clone()) };
        let _ = host.sink.begin_dispatch().answer(&|_: &orbital_core::runtime::resumable::IoRequest| orbital_core::runtime::resumable::IoAnswer::ServiceDeferred, &call);
        host.sink.complete(&site, "k1", Ok(Value::Null));
        // A completion is a message to its owner on either kernel (P-058 W19b A3): read what it did once that work drained.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while host.kernel.owner_work_in_flight() {
            assert!(std::time::Instant::now() < deadline, "the completion's owner work never drained");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if lolo {
            let runs: Vec<serde_json::Value> = guest.take_parked_runs().iter().map(orbital_core::json_value::value_to_json).collect();
            assert_eq!(runs.len(), 1, "the held completion is handed out");
            assert_eq!(runs[0]["event"], "STORE");
            let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "run": runs[0]["run"] })).unwrap() else { panic!() };
            let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&Value::Null, &options).map_err(|f| f.message).unwrap());
            assert_eq!(begun["run"]["kind"], "completion");
            let id = begun["leg"].as_str().unwrap().to_string();
            let row = begun["run"]["entityId"].as_str().map(str::to_string);
            within(&guest, &id, || stepped(&guest, "Back", row.as_deref(), "STORE", Value::Null, Some(&id))).unwrap();
            guest.finish_leg(&id).map_err(|f| f.message).unwrap();
        }
        let snapshot = host.kernel.program_turn().snapshot_trait("Back", None);
        let mut items = Vec::new();
        while let Ok(item) = live.try_recv() {
            items.push(format!("{:?}", item.event));
        }
        (serde_json::to_value(&snapshot.entity).unwrap(), snapshot.state, items)
    }

    /// A completion `session` asked for, held by the sink for a `.lolo` kernel: its run handle.
    fn hold_completion_for(host: &Arc<Host>, session: &str, lineage: Option<Arc<orbital_core::runtime::kernel::mount_barrier::MountLineage>>) -> String {
        use orbital_core::runtime::os_host::completion::OsCompletionSink as _;
        host.sink.park_completions();
        let site = orbital_core::runtime::resumable::CallSite {
            orbital: None,
            trait_name: "Back".to_string(),
            follow_on: false,
            entity_id: orbital_core::RUNTIME_SINGLETON.to_string(),
            emit: orbital_core::runtime::resumable::CallRoutes { success: Some("DONE".to_string()), ..Default::default() },
        };
        let key = format!("k-{}", host.leg_count.fetch_add(1, Ordering::SeqCst));
        let call = orbital_core::runtime::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some(key.clone()), caller: None, record: None, site: Some(site.clone()) };
        let _ = host.sink.begin_dispatch_as(Some(session), lineage, Some(Arc::from(session))).answer(&|_: &orbital_core::runtime::resumable::IoRequest| orbital_core::runtime::resumable::IoAnswer::ServiceDeferred, &call);
        host.sink.complete(&site, &key, Ok(Value::Null));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while host.kernel.owner_work_in_flight() {
            assert!(std::time::Instant::now() < deadline, "the completion's owner work never drained");
            std::thread::yield_now();
        }
        run_handles(host.sink.offered_runs()).pop().expect("the sink holds the completion")
    }

    fn run_handles(runs: Vec<Value>) -> Vec<String> {
        runs.iter().map(|run| orbital_core::json_value::value_to_json(run)["run"].as_str().expect("a run handle").to_string()).collect()
    }

    fn held_completion_for(host: &Arc<Host>, session: &str) -> orbital_core::runtime::os_host::completion::ParkedCompletion {
        let run = hold_completion_for(host, session, None);
        match host.sink.take_held(&run) {
            Some(orbital_core::runtime::os_host::completion::TakenRun::Completion(parked)) => *parked,
            _ => panic!("the run is a held completion"),
        }
    }

    fn options_of(json: serde_json::Value) -> ValueMap {
        let Value::Object(options) = serde_json::from_value::<Value>(json).unwrap() else { panic!("a leg's options are a record") };
        (*options).clone()
    }

    fn begun_later(guest: &GuestOf, options: &ValueMap) -> std::sync::mpsc::Receiver<Result<Value, orbital_core::effects::executor::SubstrateFailure>> {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let (tx, rx) = std::sync::mpsc::channel();
        guest.begin_leg_later(&Value::Null, options, None, Box::new(move |begun| {
            let _ = tx.send(begun);
        }));
        rx
    }

    fn split_guest() -> (Arc<Host>, Arc<GuestOf>) {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = Arc::new(GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) });
        (host, guest)
    }

    #[test]
    fn a_mounting_leg_to_a_session_with_an_end_pending_is_admitted_after_the_end() {
        let bound = std::time::Duration::from_secs(5);
        let (host, guest) = split_guest();
        let mount = options_of(split_legs()[0].clone());
        begun_later(&guest, &mount).recv_timeout(bound).expect("the first mount answers").expect("the first mount begins");
        let (holding, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        host.kernel.post_host_run(Some("tab-split"), false, Box::new(move |_| {
            let _ = holding.send(());
            let _ = released.recv_timeout(std::time::Duration::from_secs(10));
        }));
        held.recv_timeout(bound).expect("the session's process is held");
        host.kernel.free_session("tab-split");
        let (asked, returned) = std::sync::mpsc::channel();
        let asking = Arc::clone(&guest);
        std::thread::spawn(move || {
            let _ = asked.send(begun_later(&asking, &mount));
        });
        let answer = returned.recv_timeout(bound).expect("the leg waited for the pending end");
        assert!(answer.try_recv().is_err(), "admitted while the end was pending");
        release.send(()).unwrap();
        answer.recv_timeout(bound).expect("the leg is answered once the end ran").expect("the mount after the end is admitted");
    }

    #[test]
    fn control_a_mounting_leg_to_a_session_with_no_end_pending_is_answered_at_once() {
        let (_host, guest) = split_guest();
        let answer = begun_later(&guest, &options_of(split_legs()[0].clone()));
        answer.try_recv().expect("answered before the call returned").expect("the mount begins");
    }

    #[test]
    fn an_unknown_orbital_begins_no_leg() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let run = hold_completion_for(&host, "ana", None);
        let refused = begun_later(&guest, &options_of(serde_json::json!({ "run": run })))
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("answered")
            .expect_err("a trait no orbital declares begins no leg");
        assert!(refused.message.contains("no orbital declares Back"), "{}", refused.message);
        assert!(host.legs.lock().is_empty());
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let run = hold_completion_for(&host, "ana", None);
        let begun = begun_later(&guest, &options_of(serde_json::json!({ "run": run }))).recv_timeout(std::time::Duration::from_secs(5)).expect("answered");
        assert!(begun.is_ok(), "control: a declared trait begins its leg");
    }

    #[test]
    fn an_ended_sessions_held_run_is_released_by_the_kernel_once_and_only_there() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = Arc::new(GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) });
        let lineage = Arc::new(orbital_core::runtime::kernel::mount_barrier::MountLineage::default());
        let ended = hold_completion_for(&host, "ana", Some(Arc::clone(&lineage)));
        let kept = hold_completion_for(&host, "ben", None);
        assert_eq!(lineage.open_tickets(), 1, "control: the held completion holds its lineage's ticket");
        host.tap_completions();
        let (reentered, heard) = std::sync::mpsc::channel();
        let again = Arc::clone(&guest);
        // Reenters the sink: it hangs if the release runs under the sink's lock.
        lineage.when_settled(Box::new(move || {
            let _ = reentered.send(run_handles(again.take_parked_runs()));
        }));
        let kernel = Arc::clone(&host.kernel);
        std::thread::spawn(move || kernel.free_session("ana"));
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(vec![kept.clone()]), "control: the live session keeps its run");
        assert!(host.sink.take_held(&ended).is_none(), "the ended session's run is released");
        assert!(host.drain_completions().is_empty(), "a released run is not reported");
        assert!(host.sink.take_held(&kept).is_some());
    }

    #[test]
    fn ticks_and_completions_are_handed_in_the_kernels_order() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(row_ticking_program(stored_beats(), false)).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        guest.drive_by_lolo().unwrap();
        let first = hold_completion_for(&host, "ana", None);
        let second = hold_completion_for(&host, "ben", None);
        assert_eq!(run_handles(guest.take_parked_runs()), vec![first.clone(), second.clone()], "control: completions keep the order they were held in");
        host.sink.hold_due_tick("Pulse", "beat");
        let runs = run_handles(guest.take_parked_runs());
        assert_eq!(runs.len(), 3, "{runs:?}");
        assert_eq!(runs[..2], [first, second], "the tick held last is offered last: runs keep their arrival order (EXEC-CONC-2)");
    }

    #[test]
    fn a_tick_offered_and_not_answered_is_offered_again_by_the_kernel() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(row_ticking_program(stored_beats(), false)).unwrap()).unwrap();
        host.sink.park_completions();
        host.sink.hold_due_tick("Pulse", "beat");
        host.sink.hold_due_tick("Pulse", "beat");
        let first = run_handles(host.sink.offered_runs());
        assert_eq!(first.len(), 1, "a tick is held once: {first:?}");
        assert_eq!(run_handles(host.sink.offered_runs()), first);
        assert!(host.sink.take_held(&first[0]).is_some());
        assert!(host.sink.offered_runs().is_empty(), "control: a begun tick is not offered again");
    }

    #[test]
    fn a_plain_leg_naming_an_undeclared_target_is_refused() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let (_host, guest) = split_guest();
        let refused = guest.begin_plain(&["Back".to_string(), "Nobody".to_string()], "STORE", Value::Null, orbital_core::RUNTIME_SINGLETON, None);
        assert!(refused.as_ref().is_err_and(|failure| failure.message.contains("no orbital declares Nobody")), "{refused:?}");
        assert!(guest.begin_plain(&["Back".to_string()], "STORE", Value::Null, orbital_core::RUNTIME_SINGLETON, None).is_ok(), "control: a declared target begins");
    }

    #[test]
    fn a_stopped_host_answers_an_ask_as_unprovided() {
        let trace = Arc::new(TraceJournal::new(std::sync::Weak::new()));
        let answerer = HostAnswerer { host: std::sync::Weak::new(), trace };
        let outside = orbital_core::runtime::kernel::Answering::outside();
        assert_eq!(answerer.answer(&outside, &IoRequest::Clock), IoAnswer::Unprovided);
        let host = Host::new(Arc::new(DriverAdapter::memory()));
        let live = HostAnswerer { host: Arc::downgrade(&host.host), trace: Arc::clone(&host.trace) };
        assert!(matches!(live.answer(&outside, &IoRequest::Clock), IoAnswer::Clock(Ok(_))), "control: a live host answers");
    }

    // An open leg of a session that ended is dropped, so a client that never returns leaves nothing behind.
    #[test]
    fn a_leg_of_an_ended_session_is_closed_and_a_live_ones_stays() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        host.legs.lock().insert("leg-1".to_string(), OpenLeg::new(LegOf::Completion(Box::new(held_completion_for(&host, "ana")))));
        host.legs.lock().insert("leg-2".to_string(), OpenLeg::new(LegOf::Completion(Box::new(held_completion_for(&host, "ben")))));
        host.tap_completions();
        host.legs.lock().insert("leg-3".to_string(), OpenLeg::new(LegOf::Plain { targets: Vec::new(), event: "GO".to_string(), op: None }));
        host.kernel.free_session("ana");
        guest.take_parked_runs();
        assert!(host.drain_completions().is_empty(), "an ended session's leg is released unreported");
        let open: std::collections::BTreeSet<String> = host.legs.lock().keys().cloned().collect();
        assert_eq!(open, ["leg-2".to_string(), "leg-3".to_string()].into_iter().collect(), "the ended session's leg is gone; a live session's and a program-session leg stay");
    }

    #[test]
    fn g_orbital_shell_rust_094_an_ownerless_leg_is_freed_with_its_guest() {
        let plain = || OpenLeg::new(LegOf::Plain { targets: Vec::new(), event: "GO".to_string(), op: None });
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        host.legs.lock().insert("leg-1".to_string(), plain());
        guest.take_parked_runs();
        assert!(host.legs.lock().contains_key("leg-1"), "control: a live guest keeps its plain leg");
        let closed = Arc::downgrade(&host);
        drop(guest);
        drop(host);
        assert!(closed.upgrade().is_none(), "a closed guest's host, and the plain leg it held, must be freed; strong refs left: {}", closed.strong_count());
    }

    // EXEC-COST-2: the rows a native host keeps in its in-memory adapter are counted, and the entity source passes them on.
    #[test]
    fn the_memory_adapters_rows_are_counted_in_held_bytes() {
        let adapter = Arc::new(DriverAdapter::memory());
        let source = PersistenceEntitySource::new(adapter.clone());
        let count = |source: &PersistenceEntitySource| {
            let mut held = orbital_core::held::HeldBytes::default();
            EntitySource::held(source, &mut held);
            held.bytes()
        };
        let empty = count(&source);
        adapter.create("Note", &serde_json::from_value(serde_json::json!({ "id": "n1", "text": "a note long enough to be counted" })).unwrap()).unwrap();
        let with_note = count(&source);
        assert!(with_note > empty, "a stored row is held: {empty} -> {with_note}");
        let mut direct = orbital_core::held::HeldBytes::default();
        PersistenceAdapter::held(&*adapter, &mut direct);
        assert_eq!(direct.bytes(), with_note, "the entity source reports what the adapter holds");
    }

    /// A background tick of `Pulse` that stores one Beat per row it covers, `n` read from that row. `keyed` makes Pulse
    /// keyed (a listen with a `key`), so its state is held per row.
    fn row_ticking_program(entity: serde_json::Value, keyed: bool) -> serde_json::Value {
        let mut pulse = serde_json::json!({
            "name": "Pulse", "linkedEntity": "Beat",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] },
            "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["persist", "create", "Log", { "n": ["+", ["default", "@entity.n", 0], 10] }]] }]
        });
        if keyed {
            pulse["listens"] = serde_json::json!([{ "event": "BEAT_SEEN", "triggers": "INIT", "key": "@payload.key" }]);
        }
        serde_json::json!({ "name": "Clock", "typeContractVersion": 1, "orbitals": [{ "name": "Clock", "entity": entity, "traits": [pulse] }, { "name": "Logs", "entity": { "name": "Log", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "logs", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] }, "traits": [] }] })
    }

    /// One wake of a hosted guest's clock at `now`, through the guest's own door: a `.lolo` kernel holds what it runs.
    fn guest_woke(guest: &GuestOf, now: u64) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        guest.due(guest.host.kernel.due_ticks_at(now, noon));
    }

    /// The sorted `n` of every Beat row, and what the guest's next pass reports, after one due tick of `Pulse` over the
    /// `stored` rows: run by the host, or held, handed out on a pass and run by a `.lolo` leg (begin { run } answers the
    /// rows; one committed tick step per row; finish).
    fn tick_answers(program: serde_json::Value, stored: &[f64], lolo: bool) -> (Vec<f64>, usize) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        for n in stored {
            host.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": n })).unwrap()).unwrap();
        }
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        if lolo {
            guest.drive_by_lolo().unwrap();
        }
        // The passes are on the process's monotonic clock, which the guest's own pass below reads.
        let base = host.monotonic_ms();
        guest_woke(&guest, base);
        guest_woke(&guest, base + 1000);
        owner_work_drained(&host);
        let mut reported = 0;
        if lolo {
            assert!(host.persistence.list("Log").unwrap().is_empty(), "a .lolo-driven host runs no tick itself");
            guest_woke(&guest, base + 2000);
            let runs: Vec<serde_json::Value> = guest.take_parked_runs().iter().map(orbital_core::json_value::value_to_json).collect();
            assert_eq!(runs.len(), 1, "the due tick is handed out once: {runs:?}");
            assert_eq!((runs[0]["kind"].as_str(), runs[0]["trait"].as_str(), runs[0]["tick"].as_str()), (Some("tick"), Some("Pulse"), Some("beat")));
            let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "run": runs[0]["run"] })).unwrap() else { panic!() };
            let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&Value::Null, &options).map_err(|f| f.message).unwrap());
            assert_eq!(begun["run"]["kind"], "tick", "{begun}");
            let id = begun["leg"].as_str().unwrap().to_string();
            let rows: Vec<String> = begun["run"]["rows"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect();
            for row in &rows {
                let row = (!row.is_empty()).then_some(row.as_str());
                within(&guest, &id, || stepped_answered(&guest, |done| guest.step_later(orbital_core::runtime::kernel::guest_hosting::GuestStepLater { trait_name: "Pulse", row, event: "", payload: Value::Null, tick: Some("beat"), leg: Some(&id), held: None, frame: None, op: None, asker: orbital_core::runtime::kernel::guest_hosting::StepAsker::Leg, done }))).unwrap();
            }
            guest.finish_leg(&id).map_err(|f| f.message).unwrap();
            reported = guest.tick_pass().unwrap().len();
            assert!(guest.take_parked_runs().is_empty(), "control: nothing more is held");
        }
        let mut ns: Vec<f64> = host.persistence.list("Log").unwrap().iter().filter_map(|r| serde_json::to_value(r).unwrap()["n"].as_f64()).collect();
        ns.sort_by(f64::total_cmp);
        (ns, reported)
    }

    fn stored_beats() -> serde_json::Value {
        serde_json::json!({ "name": "Beat", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "beats", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] })
    }

    // P-058 L4, G-ORBITAL-CORE-371: a guest's kernel keeps its own clock (loose5/9): each due tick goes to the guest
    // kernel's mailbox as a message of its own, which parks on a call it must wait for.
    #[test]
    fn an_unwatched_guests_due_tick_is_a_message_of_the_guests_kernel() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost;
        use orbital_core::runtime::kernel::schedule::Schedule;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(row_ticking_program(stored_beats(), false)).unwrap()).unwrap();
        host.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 1 })).unwrap()).unwrap();
        let schedule = Schedule::new();
        schedule.run_free();
        host.kernel.follow_schedule(schedule.clone(), "guest");
        let guest: Arc<dyn GuestHost> = Arc::new(GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) });
        let hooked = Arc::clone(&guest);
        host.kernel.keep_guest_clock(Arc::new(move |due| hooked.due(due)));
        let logs = || host.persistence.list("Log").unwrap().len();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !(schedule.passed().iter().any(|point| point == "guest:message:due-tick:Pulse:beat") && logs() == 1 && !host.kernel.owner_work_in_flight()) {
            assert!(std::time::Instant::now() < deadline, "the due tick never ran as the guest kernel's message");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        host.kernel.stop_clock();
    }

    // A `.lolo`-driven guest's `due` holds each tick for its kernel to run and sends none: a tick is held once while its leg is open.
    #[test]
    fn a_lolo_driven_guests_due_holds_the_tick_and_sends_none() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(row_ticking_program(stored_beats(), false)).unwrap()).unwrap();
        host.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 1 })).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        guest.drive_by_lolo().unwrap();
        let due = vec![orbital_core::TickRef { trait_name: "Pulse".into(), tick: "beat".into() }];
        guest.due(due.clone());
        guest.due(due);
        assert!(!host.kernel.owner_work_in_flight(), "nothing was sent to the guest kernel");
        assert!(host.persistence.list("Log").unwrap().is_empty(), "a held tick ran nothing");
        assert_eq!(guest.take_parked_runs().len(), 1, "the tick is handed out once");
    }

    #[test]
    fn a_tick_run_by_a_lolo_leg_covers_the_rows_its_native_run_covers() {
        let native = tick_answers(row_ticking_program(stored_beats(), false), &[1.0, 2.0], false);
        assert_eq!(native.0, vec![11.0, 12.0], "control: the native tick ran once per stored row");
        let lolo = tick_answers(row_ticking_program(stored_beats(), false), &[1.0, 2.0], true);
        assert_eq!(lolo.0, native.0);
        assert_eq!(lolo.1, 2, "the next pass reports what the leg moved, one step per row");
    }

    #[test]
    fn a_keyed_tick_run_by_a_lolo_leg_covers_the_rows_its_native_run_covers() {
        let native = tick_answers(row_ticking_program(stored_beats(), true), &[1.0, 2.0], false);
        assert_eq!(native.0, vec![11.0, 12.0], "control: the native keyed tick ran once per stored row");
        let lolo = tick_answers(row_ticking_program(stored_beats(), true), &[1.0, 2.0], true);
        assert_eq!(lolo.0, native.0);
        assert_eq!(lolo.1, 2, "the next pass reports what the leg moved, one step per row");
    }

    #[test]
    fn edge_a_lolo_tick_on_an_empty_runtime_entity_runs_once_as_the_native_one_does() {
        let runtime = serde_json::json!({ "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] });
        let native = tick_answers(row_ticking_program(runtime.clone(), false), &[], false);
        assert_eq!(native.0, vec![10.0], "control: the native tick ran once on the singleton");
        assert_eq!(tick_answers(row_ticking_program(runtime, false), &[], true).0, native.0);
    }

    #[test]
    fn edge_a_lolo_tick_on_an_empty_stored_entity_covers_no_row_as_the_native_one_does() {
        let native = tick_answers(row_ticking_program(stored_beats(), false), &[], false);
        assert!(native.0.is_empty(), "control: no row, no run");
        assert_eq!(tick_answers(row_ticking_program(stored_beats(), false), &[], true).0, native.0);
    }

    /// The `/shelf` mount leg of `chained_shelf_program(false)`, whose `$MOUNT` listener writes card `c1` only after two keyed
    /// self dispatches: answered natively, or by a `.lolo` leg that steps the listener, settles the leg's lineage (each
    /// reply it hands back stepped inside the leg) when `settle`, then steps the seed. The answer as text.
    fn chained_mount_answer(lolo: bool, settle: bool) -> String {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut program = chained_shelf_program(false);
        let chain = program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
        let mut sign_in = chain.remove(1);
        sign_in["event"] = serde_json::json!("SEED_PAGE");
        chain[0] = sign_in;
        program["orbitals"][0]["traits"][2]["stateMachine"] = serde_json::json!({
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "INIT", "name": "Init" }, { "key": "L", "name": "Listed" }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Card", { "emit": { "success": "L" } }]] },
                { "from": "idle", "to": "idle", "event": "L", "effects": [["set", "@entity.label", ["json/stringify", "@payload"]]] }] });
        host.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        mount_session(&host, "seed-x");
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({
            "orbital": "Shelf", "event": "INIT", "route": "/shelf", "clientId": "tab-1", "wire": true, "client": false,
            "mount": [{ "trait": "Shelf", "event": "INIT" }] })).unwrap() else { panic!() };
        let payload = Value::Null;
        let answer = if !lolo {
            host.request_answer(&payload, &options).expect("the native leg answers")
        } else {
            guest.drive_by_lolo().unwrap();
            let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&payload, &options).map_err(|f| f.message).unwrap());
            assert_eq!((begun["run"]["kind"].as_str(), begun["run"]["route"].as_str()), (Some("mount"), Some("/shelf")), "{begun}");
            let id = begun["leg"].as_str().unwrap().to_string();
            within(&guest, &id, || stepped(&guest, "Seeder", None, "SEED_PAGE", Value::Null, Some(&id))).unwrap();
            let mut rounds = 0;
            if settle {
                loop {
                    let settled = orbital_core::json_value::value_to_json(&settled(&guest, &id).unwrap());
                    let runs = settled["runs"].as_array().cloned().unwrap_or_default();
                    if runs.is_empty() {
                        break;
                    }
                    rounds += 1;
                    assert!(rounds < 10, "the lineage settles");
                    for run in runs {
                        let (handle, trait_name, event) = (run["run"].as_str().unwrap().to_string(), run["trait"].as_str().unwrap().to_string(), run["event"].as_str().unwrap().to_string());
                        let row = run["entityId"].as_str().map(str::to_string);
                        let payload: Value = serde_json::from_value(run["payload"].clone()).unwrap();
                        within_run(&guest, &id, &handle, || stepped_answered(&guest, |done| guest.step_later(orbital_core::runtime::kernel::guest_hosting::GuestStepLater { trait_name: &trait_name, row: row.as_deref(), event: &event, payload, tick: None, leg: Some(&id), held: Some(&handle), frame: None, op: None, asker: orbital_core::runtime::kernel::guest_hosting::StepAsker::Leg, done }))).unwrap();
                    }
                }
            }
            if settle {
                assert_eq!(rounds, 2, "two keyed replies, each asked by the one before");
            }
            let listed = std::cell::RefCell::new(Value::Null);
            within(&guest, &id, || stepped(&guest, "Shelf", None, "INIT", Value::Null, Some(&id)).map(|outcomes| {
                for (_, result) in &outcomes {
                    for ran in &result.effect_results {
                        if let orbital_core::Effect::Emit { event, payload } = &ran.effect {
                            if event.as_str() == "L" {
                                *listed.borrow_mut() = payload.clone();
                            }
                        }
                    }
                }
            })).unwrap();
            let listed = listed.into_inner();
            within(&guest, &id, || stepped(&guest, "Shelf", None, "L", listed, Some(&id))).unwrap();
            guest.finish_leg(&id).map_err(|f| f.message).unwrap()
        };
        let turn = host.kernel.host_turn(Some("tab-1"));
        let listed = serde_json::to_value(&turn.snapshot_trait("Shelf", None).entity).unwrap()["label"].to_string();
        format!("listed={listed} answer={}", orbital_core::json_value::value_to_json(&answer))
    }

    #[test]
    fn a_lolo_mount_leg_that_settles_its_mount_listeners_work_lists_what_the_native_leg_lists() {
        let listed = |answer: &str| answer.split(" answer=").next().unwrap_or_default().contains("c1");
        let native = chained_mount_answer(false, false);
        assert!(listed(&native), "control: the native leg's seed listed the card the listener wrote (EXEC-SEED-7): {native}");
        let lolo = chained_mount_answer(true, true);
        assert!(listed(&lolo), "the settled lolo leg's seed listed it too: {lolo}");
    }

    #[test]
    fn control_a_lolo_mount_leg_that_does_not_settle_lists_no_card() {
        let unsettled = chained_mount_answer(true, false);
        assert!(unsettled.starts_with("listed=") && !unsettled.split(" answer=").next().unwrap_or_default().contains("c1"), "the seed ran before the listener's replies: {unsettled}");
    }

    #[test]
    fn edge_settling_a_leg_whose_steps_asked_nothing_answers_no_runs_at_once() {
        let (guest, _host, id) = begun_tick_leg();
        let answered = orbital_core::json_value::value_to_json(&settled(&guest, &id).unwrap());
        assert_eq!(answered["runs"], serde_json::json!([]), "{answered}");
        assert!(settled(&guest, "leg-none").is_err(), "control: no open leg, no settle");
    }

    /// A lolo-driven host with one tick of `Pulse` handed out and its leg begun: the guest, the host and the leg handle.
    fn begun_tick_leg() -> (GuestOf, Arc<Host>, String) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(row_ticking_program(stored_beats(), false)).unwrap()).unwrap();
        host.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 1 })).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        guest.drive_by_lolo().unwrap();
        guest_woke(&guest, 0);
        guest_woke(&guest, 1000);
        let runs: Vec<serde_json::Value> = guest.take_parked_runs().iter().map(orbital_core::json_value::value_to_json).collect();
        assert_eq!(runs.len(), 1, "control: the due tick is handed out");
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "run": runs[0]["run"] })).unwrap() else { panic!() };
        let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&Value::Null, &options).map_err(|f| f.message).unwrap());
        let id = begun["leg"].as_str().unwrap().to_string();
        (guest, host, id)
    }

    #[test]
    fn a_held_run_not_yet_begun_is_offered_again_on_the_next_pass() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        use orbital_core::runtime::os_host::completion::OsCompletionSink as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(row_ticking_program(stored_beats(), false)).unwrap()).unwrap();
        host.persistence.create("Beat", &serde_json::from_value(serde_json::json!({ "n": 1 })).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        guest.drive_by_lolo().unwrap();
        guest_woke(&guest, 0);
        guest_woke(&guest, 1000);
        let site = orbital_core::runtime::resumable::CallSite {
            orbital: Some("Clock".to_string()),
            trait_name: "Pulse".to_string(),
            follow_on: false,
            entity_id: orbital_core::RUNTIME_SINGLETON.to_string(),
            emit: orbital_core::runtime::resumable::CallRoutes { success: Some("INIT".to_string()), ..Default::default() },
        };
        let call = orbital_core::runtime::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some("k1".into()), caller: None, record: None, site: Some(site.clone()) };
        let _ = host.sink.begin_dispatch().answer(&|_: &orbital_core::runtime::resumable::IoRequest| orbital_core::runtime::resumable::IoAnswer::ServiceDeferred, &call);
        host.sink.complete(&site, "k1", Ok(Value::Null));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while host.kernel.owner_work_in_flight() {
            assert!(std::time::Instant::now() < deadline, "the completion's owner work never drained");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let handles = |runs: Vec<Value>| runs.iter().map(|r| orbital_core::json_value::value_to_json(r)["run"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let first = handles(guest.take_parked_runs());
        assert_eq!(first.len(), 2, "the due tick and the held completion: {first:?}");
        assert_eq!(handles(guest.take_parked_runs()), first, "a pass whose runs were never begun (its opener refused it) offers them again, in order");
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "run": first[0] })).unwrap() else { panic!() };
        guest.begin_leg(&Value::Null, &options).map_err(|f| f.message).unwrap();
        assert_eq!(handles(guest.take_parked_runs()), vec![first[1].clone()], "control: a begun run is not offered again");
    }

    #[test]
    fn a_lolo_tick_leg_abandoned_comes_due_again_as_a_failed_native_tick_does() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let (guest, host, id) = begun_tick_leg();
        guest_woke(&guest, 2000);
        assert!(guest.take_parked_runs().is_empty(), "control: an open tick leg holds its tick");
        guest.abandon_leg(&id, "the .lolo kernel failed").unwrap();
        guest_woke(&guest, 3000);
        let runs: Vec<serde_json::Value> = guest.take_parked_runs().iter().map(orbital_core::json_value::value_to_json).collect();
        assert_eq!(runs.len(), 1, "the abandoned tick is due again: {runs:?}");
        assert_eq!(runs[0]["tick"], "beat");
        assert!(host.persistence.list("Log").unwrap().is_empty(), "an abandoned tick that stepped nothing stored nothing");
        assert_eq!(guest.tick_pass().unwrap().len(), 0, "an abandoned tick reports no moves");
    }

    #[test]
    fn edge_an_abandoned_lolo_leg_is_closed() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let (guest, _host, id) = begun_tick_leg();
        guest.abandon_leg(&id, "the .lolo kernel failed").unwrap();
        let finished = guest.finish_leg(&id).map_err(|f| f.message);
        assert!(finished.as_ref().is_err_and(|m| m.contains("no open leg")), "{finished:?}");
        let again = guest.abandon_leg(&id, "twice");
        assert!(again.as_ref().is_err_and(|m| m.contains("no open leg")), "{again:?}");
    }

    #[test]
    fn a_lolo_completion_leg_abandoned_runs_nothing_and_closes() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        use orbital_core::runtime::os_host::completion::OsCompletionSink as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let site = orbital_core::runtime::resumable::CallSite {
            orbital: Some("Split".to_string()),
            trait_name: "Back".to_string(),
            follow_on: false,
            entity_id: orbital_core::RUNTIME_SINGLETON.to_string(),
            emit: orbital_core::runtime::resumable::CallRoutes { success: Some("STORE".to_string()), ..Default::default() },
        };
        guest.drive_by_lolo().unwrap();
        let call = orbital_core::runtime::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some("k1".into()), caller: None, record: None, site: Some(site.clone()) };
        let _ = host.sink.begin_dispatch().answer(&|_: &orbital_core::runtime::resumable::IoRequest| orbital_core::runtime::resumable::IoAnswer::ServiceDeferred, &call);
        host.sink.complete(&site, "k1", Ok(Value::Null));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while host.kernel.owner_work_in_flight() {
            assert!(std::time::Instant::now() < deadline, "the completion's owner work never drained");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let runs: Vec<serde_json::Value> = guest.take_parked_runs().iter().map(orbital_core::json_value::value_to_json).collect();
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "run": runs[0]["run"] })).unwrap() else { panic!() };
        let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&Value::Null, &options).map_err(|f| f.message).unwrap());
        let id = begun["leg"].as_str().unwrap().to_string();
        guest.abandon_leg(&id, "the .lolo kernel failed").unwrap();
        let snapshot = host.kernel.program_turn().snapshot_trait("Back", None);
        assert_ne!(serde_json::to_value(&snapshot.entity).unwrap()["n"], serde_json::json!(1.0), "an abandoned completion did not run STORE");
        assert!(guest.finish_leg(&id).is_err(), "the leg is closed");
        assert!(guest.take_parked_runs().is_empty(), "an abandoned completion is not handed out again");
    }

    #[test]
    fn a_completion_run_by_a_lolo_leg_leaves_what_its_native_run_leaves() {
        let native = completion_answers(false);
        assert_eq!(native.0["n"], serde_json::json!(1), "control: the native completion ran STORE");
        assert_eq!(completion_answers(true), native);
    }

    /// A plain STORE dispatch into a fresh split guest: its outcomes (trait, from, to, fired) and the Back row, run by
    /// the host, or as a plain `.lolo` leg (begin_plain, one committed step per target, finish_plain).
    fn plain_answers(lolo: bool) -> (Vec<(String, String, String, bool)>, serde_json::Value) {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let outcomes = if lolo {
            let begun = orbital_core::json_value::value_to_json(&guest.begin_plain(&["Back".to_string()], "STORE", Value::Null, orbital_core::RUNTIME_SINGLETON, None).unwrap());
            assert_eq!(begun["run"]["kind"], "discover");
            assert_eq!(begun["states"]["Back"], "idle", "the leg names the held states: {begun}");
            let id = begun["leg"].as_str().unwrap().to_string();
            within(&guest, &id, || stepped(&guest, "Back", Some(orbital_core::RUNTIME_SINGLETON), "STORE", Value::Null, Some(&id))).unwrap();
            let (outcomes, seed, event) = guest.finish_plain(&id).unwrap();
            assert_eq!((seed, event.as_str()), (vec!["Back".to_string()], "STORE"));
            assert!(guest.finish_plain(&id).is_err(), "a finished plain leg is closed");
            outcomes
        } else {
            dispatched(&guest, "Back", None, "STORE", Value::Null).unwrap()
        };
        let moved = outcomes.iter().map(|(t, r)| (t.clone(), r.previous_state.clone(), r.new_state.clone(), r.executed)).collect();
        (moved, serde_json::to_value(&host.kernel.program_turn().snapshot_trait("Back", None).entity).unwrap())
    }

    #[test]
    fn a_plain_dispatch_run_by_a_lolo_leg_moves_and_writes_what_the_native_one_does() {
        let native = plain_answers(false);
        assert_eq!(native.1["n"], serde_json::json!(1), "control: the native STORE ran");
        assert_eq!(plain_answers(true), native);
    }

    #[test]
    fn a_hosted_guest_dispatch_that_names_a_row_steps_that_row_and_a_plain_leg_names_it_too() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        dispatched(&guest, "Back", Some("row-7"), "STORE", Value::Null).unwrap();
        let row = |id: Option<&str>| serde_json::to_value(&host.kernel.program_turn().snapshot_trait("Back", id).entity).unwrap();
        assert_eq!(row(Some("row-7"))["n"], serde_json::json!(1), "STORE ran on row-7");
        assert_ne!(row(None)["n"], serde_json::json!(1), "control: the default row was not stepped");
        let begun = orbital_core::json_value::value_to_json(&guest.begin_plain(&["Back".to_string()], "STORE", Value::Null, "row-7", None).unwrap());
        assert_eq!(begun["run"]["entityId"], "row-7", "{begun}");
    }

    fn keeper_program() -> serde_json::Value {
        serde_json::json!({
            "name": "Keep", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Keep",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "number", "default": 0 }] },
                "traits": [{ "name": "Keeper", "linkedEntity": "Cell", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "READ", "name": "Read" }, { "key": "ASKED", "name": "Asked" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.words", 3]] },
                        { "from": "idle", "to": "idle", "event": "READ", "effects": [["when", ["=", "@entity.words", 0], ["emit", "ASKED", {}]]] },
                        { "from": "idle", "to": "idle", "event": "ASKED" }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Keeper" }] }]
            }]
        })
    }

    /// The events a viewer's READ leg emits after the guest's INIT ran in its program session: natively (dispatched
    /// by the host), or as a `.lolo` kernel runs them (INIT stepped with no leg, READ as a leg).
    fn keeper_leg_emits(lolo: bool) -> Vec<String> {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(keeper_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        mount_session(&host, "tab-k");
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Keep", "targetTrait": "Keeper", "event": "READ", "clientId": "tab-k" })).unwrap() else { panic!() };
        let payload: Value = serde_json::from_value(serde_json::json!({})).unwrap();
        let answer = if lolo {
            stepped(&guest, "Keeper", None, "INIT", Value::Null, None).unwrap();
            let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&payload, &options).map_err(|f| f.message).unwrap());
            let id = begun["leg"].as_str().unwrap().to_string();
            let row = begun["run"]["entityId"].as_str().map(str::to_string);
            within(&guest, &id, || stepped(&guest, "Keeper", row.as_deref(), "READ", Value::Null, Some(&id))).unwrap();
            guest.finish_leg(&id).map_err(|f| f.message).unwrap()
        } else {
            dispatched(&guest, "Keeper", None, "INIT", Value::Null).unwrap();
            host.request_answer(&payload, &options).unwrap()
        };
        let answer = orbital_core::json_value::value_to_json(&answer);
        answer["emittedEvents"].as_array().cloned().unwrap_or_default().iter().filter_map(|e| e["event"].as_str().map(str::to_string)).collect()
    }

    #[test]
    fn a_leg_in_a_viewer_session_reads_what_the_programs_boot_wrote_on_both_kernels() {
        let native = keeper_leg_emits(false);
        assert!(!native.contains(&"ASKED".to_string()), "control: natively the leg sees the boot's words: {native:?}");
        assert_eq!(keeper_leg_emits(true), native);
    }

    /// `steps`, each a `(guest, request)`, committed into a guest one after another as a `.lolo` kernel commits them: each
    /// keyed and routed, so the opener's turn never waits on the guest in place (G-ORBITAL-CORE-371), the next run on
    /// the success of the one before and `then` on the last's. The first step's effect, and the events and transitions
    /// that carry the rest.
    fn committed_chain(name: &str, steps: &[(&str, serde_json::Value)], then: serde_json::Value) -> (serde_json::Value, Vec<serde_json::Value>, Vec<serde_json::Value>) {
        let event = |at: usize| format!("{}_{at}", name.to_uppercase());
        let commit = |at: usize| {
            let (guest, request) = &steps[at];
            serde_json::json!(["kernel/submit", guest, [{ "commit": request }], { "key": format!("{name}-{at}"), "emit": { "success": event(at), "failure": "FAILED" } }])
        };
        let events = (0..steps.len()).map(|at| serde_json::json!({ "key": event(at), "name": event(at) })).collect();
        let transitions = (0..steps.len())
            .map(|at| {
                let next = if at + 1 < steps.len() { commit(at + 1) } else { then.clone() };
                serde_json::json!({ "from": "idle", "to": "idle", "event": event(at), "effects": [next] })
            })
            .collect();
        (commit(0), events, transitions)
    }

    /// The keeper program opened as a `.lolo`-kernel split guest by an opener that runs it through the operators a
    /// `.lolo` kernel uses: INIT kept with a `kernel/submit` commit (the boot), then a viewer's READ leg (begin, one step in the leg,
    /// finish). The events the leg answers.
    fn keeper_through_the_operators() -> Vec<String> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let (boot, boot_events, boot_transitions) = committed_chain(
            "boot",
            &[("@payload.value.guest", serde_json::json!({ "trait": "Keeper", "from": "idle", "event": "INIT", "payload": {} }))],
            serde_json::json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "wire": true, "client": false, "orbital": "Keep", "event": "$MOUNT", "mount": [], "clientId": "tab-k", "lolo": "begin", "emit": { "success": "MOUNT_BEGUN", "failure": "FAILED" } }]),
        );
        let (read, read_events, read_transitions) = committed_chain(
            "read",
            &[("@entity.guest", serde_json::json!({ "trait": "Keeper", "from": "idle", "event": "READ", "payload": {}, "leg": "@payload.value.leg", "entityId": "@payload.value.run.entityId" }))],
            serde_json::json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "lolo": "finish", "leg": "@entity.leg", "emit": { "success": "FINISHED", "failure": "FAILED" } }]),
        );
        let mut transitions = vec![
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "split": true, "mount": false, "kernel": "lolo", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], boot] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "MOUNT_BEGUN", "effects": [
                            ["program/dispatch", "", {}, { "guest": "@entity.guest", "lolo": "finish", "leg": "@payload.value.leg", "emit": { "success": "MOUNTED", "failure": "FAILED" } }]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "MOUNTED", "effects": [
                            ["program/dispatch", "", {}, { "guest": "@entity.guest", "wire": true, "client": false, "orbital": "Keep", "targetTrait": "Keeper", "event": "READ", "clientId": "tab-k", "lolo": "begin", "emit": { "success": "BEGUN", "failure": "FAILED" } }]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "BEGUN", "effects": [["set", "@entity.leg", "@payload.value.leg"], read] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "FINISHED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value"]]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failures", ["array/concat", "@entity.failures", [["json/stringify", "@payload"]]]]] })];
        transitions.extend(boot_transitions);
        transitions.extend(read_transitions);
        let mut events = vec![serde_json::json!({ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }),
                        serde_json::json!({ "key": "OPENED", "name": "Opened" }), serde_json::json!({ "key": "MOUNT_BEGUN", "name": "Mount begun" }), serde_json::json!({ "key": "MOUNTED", "name": "Mounted" }), serde_json::json!({ "key": "BEGUN", "name": "Begun" }), serde_json::json!({ "key": "FINISHED", "name": "Finished" }), serde_json::json!({ "key": "FAILED", "name": "Failed" })];
        events.extend(boot_events);
        events.extend(read_events);
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "leg", "type": "string" }, { "name": "answer", "type": "string" }, { "name": "boot", "type": "string" }, { "name": "stepped", "type": "string" }, { "name": "failures", "type": "array", "items": { "type": "string" }, "default": [] }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": events,
                    "transitions": transitions
                } }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let args: Vec<Value> = [
            serde_json::json!("Opener.Opener.OPEN"),
            serde_json::json!({ "program": keeper_program() }),
            serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": "OPEN", "clientId": "tab-g" }),
        ]
        .iter()
        .map(|a| serde_json::from_value(a.clone()).unwrap())
        .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let entity = loop {
            let entity = {
                let turn = runtime.kernel.host_turn(Some("tab-g"));
                serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()
            };
            let done = entity["answer"].as_str().is_some_and(|a| !a.is_empty()) || entity["failures"].as_array().is_some_and(|f| !f.is_empty());
            if done || std::time::Instant::now() > deadline {
                break entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(entity["failures"].as_array().is_none_or(|f| f.is_empty()), "{entity}");
        let answer: serde_json::Value = serde_json::from_str(entity["answer"].as_str().unwrap_or_else(|| panic!("the leg answered: {entity}"))).unwrap();
        answer["emittedEvents"].as_array().cloned().unwrap_or_default().iter().filter_map(|e| e["event"].as_str().map(str::to_string)).collect()
    }

    #[test]
    fn a_lolo_kernels_leg_reads_what_its_committed_boot_wrote() {
        assert_eq!(keeper_through_the_operators(), keeper_leg_emits(false), "the .lolo path through the operators answers as native");
    }

    /// A boot trait that emits `ana`'s private note, then creates one, which the anonymous viewer may not.
    fn gated_writer_program() -> serde_json::Value {
        serde_json::json!({
            "name": "Gate", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Gate",
                "entity": { "name": "Note", "persistence": "runtime",
                    "read_policy": ["or", ["=", "@entity.ownerId", "@user.id"], ["=", "@entity.open", true]],
                    "create_policy": ["!=", "@user.id", "anonymous"],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }, { "name": "open", "type": "boolean" }] },
                "auxiliaryEntities": [{ "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
                "traits": [{ "name": "Writer", "linkedEntity": "Note",
                    "emits": [{ "event": "TOLD", "scope": "external", "payloadSchema": [{ "name": "row", "type": "Note" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "WRITE", "effects": [
                            ["emit", "TOLD", { "row": { "id": "a", "ownerId": "ana", "open": false } }],
                            ["persist", "create", "Note", { "id": "w", "ownerId": "@user.id", "open": true }, { "emit": { "success": "WROTE", "failure": "DENIED" } }]] },
                        { "from": "idle", "to": "idle", "event": "WROTE", "effects": [] },
                        { "from": "idle", "to": "idle", "event": "DENIED", "effects": [] }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }]
            }]
        })
    }

    /// A plain leg of `WRITE` as a `.lolo` kernel runs it, asked by the session `tab-g` signed in as `viewer`: begin, one
    /// committed step, finish. The events the finish answers.
    fn plain_write_through_the_operators(viewer: Option<&str>) -> Vec<serde_json::Value> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let (write, write_events, write_transitions) = committed_chain(
            "write",
            &[("@entity.guest", serde_json::json!({ "trait": "Writer", "from": "idle", "event": "WRITE", "payload": {}, "leg": "@payload.value.leg", "entityId": "@payload.value.run.entityId" }))],
            serde_json::json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "lolo": "finish", "plain": true, "leg": "@entity.leg", "emit": { "success": "FINISHED", "failure": "FAILED" } }]),
        );
        let mut transitions = vec![
            serde_json::json!({ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "split": true, "mount": false, "kernel": "lolo", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] }),
            serde_json::json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"],
                ["program/dispatch", "Gate.Writer.WRITE", {}, { "guest": "@entity.guest", "lolo": "begin", "plain": true, "emit": { "success": "BEGUN", "failure": "FAILED" } }]] }),
            serde_json::json!({ "from": "idle", "to": "idle", "event": "BEGUN", "effects": [["set", "@entity.leg", "@payload.value.leg"], write] }),
            serde_json::json!({ "from": "idle", "to": "idle", "event": "FINISHED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value"]]] }),
            serde_json::json!({ "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failures", ["array/concat", "@entity.failures", [["json/stringify", "@payload"]]]]] })];
        transitions.extend(write_transitions);
        let mut events = vec![serde_json::json!({ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }),
            serde_json::json!({ "key": "OPENED", "name": "Opened" }), serde_json::json!({ "key": "BEGUN", "name": "Begun" }), serde_json::json!({ "key": "FINISHED", "name": "Finished" }), serde_json::json!({ "key": "FAILED", "name": "Failed" })];
        events.extend(write_events);
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "leg", "type": "string" }, { "name": "answer", "type": "string" }, { "name": "failures", "type": "array", "items": { "type": "string" }, "default": [] }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": events,
                    "transitions": transitions
                } }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        match viewer {
            Some(viewer) => sign_in(&runtime, "tab-g", viewer),
            None => mount_session(&runtime, "tab-g"),
        }
        let args: Vec<Value> = [
            serde_json::json!("Opener.Opener.OPEN"),
            serde_json::json!({ "program": gated_writer_program() }),
            serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": "OPEN", "clientId": "tab-g" }),
        ]
        .iter()
        .map(|a| serde_json::from_value(a.clone()).unwrap())
        .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let entity = loop {
            let entity = {
                let turn = runtime.kernel.host_turn(Some("tab-g"));
                serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()
            };
            let done = entity["answer"].as_str().is_some_and(|a| !a.is_empty()) || entity["failures"].as_array().is_some_and(|f| !f.is_empty());
            if done || std::time::Instant::now() > deadline {
                break entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(entity["failures"].as_array().is_none_or(|f| f.is_empty()), "{entity}");
        let answer: serde_json::Value = serde_json::from_str(entity["answer"].as_str().unwrap_or_else(|| panic!("the leg answered: {entity}"))).unwrap();
        answer["emitted"].as_array().cloned().unwrap_or_else(|| panic!("the finish answers events: {answer}"))
    }

    fn emitted_names(emitted: &[serde_json::Value]) -> Vec<&str> {
        emitted.iter().filter_map(|e| e["event"].as_str()).collect()
    }

    fn told_owner(emitted: &[serde_json::Value]) -> Option<&str> {
        emitted.iter().find(|e| e["event"] == "TOLD").and_then(|e| e["payload"]["row"]["ownerId"].as_str())
    }

    #[test]
    fn a_signed_out_visitors_plain_leg_is_refused_the_write_and_is_not_answered_the_private_row() {
        let emitted = plain_write_through_the_operators(None);
        let names = emitted_names(&emitted);
        assert!(names.contains(&"DENIED") && !names.contains(&"WROTE"), "{emitted:?}");
        assert!(names.contains(&"TOLD") && told_owner(&emitted).is_none(), "{emitted:?}");
    }

    #[test]
    fn control_a_signed_in_visitors_plain_leg_writes_and_is_answered_its_own_row() {
        let emitted = plain_write_through_the_operators(Some("ana"));
        let names = emitted_names(&emitted);
        assert!(names.contains(&"WROTE") && !names.contains(&"DENIED"), "{emitted:?}");
        assert_eq!(told_owner(&emitted), Some("ana"), "{emitted:?}");
    }

    /// The keeper with its words written by BOOT, and READ heard on every route mount (`$MOUNT`).
    fn mount_keeper_program() -> serde_json::Value {
        serde_json::json!({
            "name": "Keep", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Keep",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "number", "default": 0 }] },
                "traits": [{ "name": "Keeper", "linkedEntity": "Cell",
                    "listens": [{ "event": "$MOUNT", "triggers": "READ" }],
                    "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "READ", "name": "Read" }, { "key": "ASKED", "name": "Asked" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.words", 3]] },
                        { "from": "idle", "to": "idle", "event": "READ", "effects": [["when", ["=", "@entity.words", 0], ["emit", "ASKED", {}]]] },
                        { "from": "idle", "to": "idle", "event": "ASKED" }] } },
                    { "name": "Viewer", "linkedEntity": "Cell", "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Keeper" }] }, { "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
            }]
        })
    }

    /// The `(trait, event)` steps of a viewer's mount leg of `/` after BOOT ran in the guest's program session: natively,
    /// or through the operators a `.lolo` kernel uses (BOOT kept with a `kernel/submit` commit; in the leg, the `$MOUNT` delivery
    /// and then the INIT seed, each one committed step).
    fn mount_keeper_steps(lolo: bool) -> Vec<(String, String)> {
        mount_keeper_steps_of(mount_keeper_program(), lolo)
    }

    fn mount_keeper_steps_of(program: serde_json::Value, lolo: bool) -> Vec<(String, String)> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let (boot, boot_events, boot_transitions) = committed_chain(
            "boot",
            &[("@payload.value.guest", serde_json::json!({ "trait": "Keeper", "from": "idle", "event": "INIT", "payload": {} }))],
            serde_json::json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "wire": true, "client": false, "orbital": "Keep", "event": "INIT", "route": "/", "mount": [{ "trait": "Viewer", "event": "INIT" }], "clientId": "tab-k", "lolo": "begin", "key": "begin", "emit": { "success": "BEGUN", "failure": "FAILED" } }]),
        );
        let (leg, leg_events, leg_transitions) = committed_chain(
            "leg",
            &[
                ("@entity.guest", serde_json::json!({ "trait": "Keeper", "from": "idle", "delivery": { "at": 0 }, "mount": { "route": "/" }, "leg": "@payload.value.leg", "entityId": "@payload.value.run.entityId" })),
                ("@entity.guest", serde_json::json!({ "trait": "Viewer", "from": "idle", "event": "INIT", "payload": {}, "leg": "@entity.leg", "entityId": "@entity.legRow" })),
            ],
            serde_json::json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "lolo": "finish", "leg": "@entity.leg", "emit": { "success": "FINISHED", "failure": "FAILED" } }]),
        );
        let effects = if lolo {
            serde_json::json!([["set", "@entity.guest", "@payload.value.guest"], boot])
        } else {
            serde_json::json!([
                ["set", "@entity.guest", "@payload.value.guest"],
                ["program/dispatch", "", {}, { "guest": "@payload.value.guest", "wire": true, "client": false, "orbital": "Keep", "event": "INIT", "route": "/", "mount": [{ "trait": "Viewer", "event": "INIT" }], "clientId": "tab-k", "key": "native", "emit": { "success": "FINISHED", "failure": "FAILED" } }]])
        };
        let mut transitions = vec![
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", if lolo { serde_json::json!({ "split": true, "mount": false, "kernel": "lolo", "integrations": "live" }) } else { serde_json::json!({ "split": true, "integrations": "live" }) }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": effects }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "BOOTED", "effects": [
                            ["program/dispatch", "", {}, { "guest": "@entity.guest", "wire": true, "client": false, "orbital": "Keep", "event": "INIT", "route": "/", "mount": [{ "trait": "Keeper", "event": "INIT" }], "clientId": "tab-k", "emit": { "success": "FINISHED", "failure": "FAILED" } }]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "BEGUN", "effects": [["set", "@entity.leg", "@payload.value.leg"], ["set", "@entity.legRow", "@payload.value.run.entityId"], leg] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "FINISHED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value"]]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failures", ["array/concat", "@entity.failures", [["json/stringify", "@payload"]]]]] })];
        transitions.extend(boot_transitions);
        transitions.extend(leg_transitions);
        let mut events = vec![serde_json::json!({ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }),
                        serde_json::json!({ "key": "OPENED", "name": "Opened" }), serde_json::json!({ "key": "BOOTED", "name": "Booted" }), serde_json::json!({ "key": "BEGUN", "name": "Begun" }), serde_json::json!({ "key": "FINISHED", "name": "Finished" }), serde_json::json!({ "key": "FAILED", "name": "Failed" })];
        events.extend(boot_events);
        events.extend(leg_events);
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "leg", "type": "string" }, { "name": "legRow", "type": "string" }, { "name": "answer", "type": "string" }, { "name": "boot", "type": "string" }, { "name": "failures", "type": "array", "items": { "type": "string" }, "default": [] }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": events,
                    "transitions": transitions
                } }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let args: Vec<Value> = [
            serde_json::json!("Opener.Opener.OPEN"),
            serde_json::json!({ "program": program }),
            serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": "OPEN", "clientId": "tab-g" }),
        ]
        .iter()
        .map(|a| serde_json::from_value(a.clone()).unwrap())
        .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let entity = loop {
            let entity = {
                let turn = runtime.kernel.host_turn(Some("tab-g"));
                serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()
            };
            let done = entity["answer"].as_str().is_some_and(|a| !a.is_empty()) || entity["failures"].as_array().is_some_and(|f| !f.is_empty());
            if done || std::time::Instant::now() > deadline {
                break entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(entity["failures"].as_array().is_none_or(|f| f.is_empty()), "{entity}");
        let answer: serde_json::Value = serde_json::from_str(entity["answer"].as_str().unwrap_or_else(|| panic!("the leg answered: {entity}"))).unwrap();
        answer["transitions"].as_array().cloned().unwrap_or_default().iter().map(|t| (t["trait"].as_str().unwrap_or_default().to_string(), t["event"].as_str().unwrap_or_default().to_string())).collect()
    }

    #[test]
    fn a_lolo_kernels_mount_leg_reads_what_its_committed_boot_wrote() {
        let native = mount_keeper_steps(false);
        assert!(native.iter().any(|(t, e)| t == "Keeper" && e == "READ"), "control: natively the route mount reaches the listener: {native:?}");
        assert!(!native.iter().any(|(_, e)| e == "ASKED"), "control: natively the mount sees the boot's words: {native:?}");
        assert_eq!(mount_keeper_steps(true), native);
    }

    /// A boot-only Keeper (as std-mock-seed's MockSeed) whose words its INIT writes, and a page's Viewer whose INIT emits
    /// PAGE, which the Keeper hears as READ: READ moves it to `asked` when it reads no words.
    fn page_heard_keeper_program() -> serde_json::Value {
        let machine = |states: serde_json::Value, events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": states, "events": events, "transitions": transitions });
        serde_json::json!({
            "name": "Keep", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Keep",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "number", "default": 0 }, { "name": "reads", "type": "number", "default": 0 }] },
                "auxiliaryEntities": [{ "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
                "traits": [
                    { "name": "Keeper", "linkedEntity": "Cell",
                      "listens": [{ "event": "PAGE", "triggers": "READ", "source": { "kind": "trait", "trait": "Viewer" } }],
                      "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }, { "name": "asked" }]),
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "READ", "name": "Read" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.words", 3]] },
                            { "from": "idle", "to": "asked", "event": "READ", "guard": ["=", "@entity.words", 0], "effects": [["set", "@entity.reads", 1]] },
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["set", "@entity.reads", 1]] }])) },
                    { "name": "Viewer", "linkedEntity": "View",
                      "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "PAGE", "name": "Page" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "PAGE", {}]] }])) }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Keeper" }] }, { "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
            }]
        })
    }

    /// The Keeper's state after a viewer's mount leg of `/`, its words written by INIT in the program session first:
    /// natively, or as a `.lolo` kernel runs it (INIT stepped with no leg; in the leg, Viewer's INIT then the Keeper's READ
    /// its PAGE reached, each one committed step).
    fn page_heard_keeper_state(lolo: bool) -> String {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(page_heard_keeper_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Keep", "event": "INIT", "route": "/", "mount": [{ "trait": "Viewer", "event": "INIT" }], "clientId": "tab-k" })).unwrap() else { panic!() };
        let payload: Value = serde_json::from_value(serde_json::json!({})).unwrap();
        let answer = if lolo {
            stepped(&guest, "Keeper", None, "INIT", Value::Null, None).unwrap();
            let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&payload, &options).map_err(|f| f.message).unwrap());
            let id = begun["leg"].as_str().unwrap().to_string();
            within(&guest, &id, || {
                stepped(&guest, "Viewer", None, "INIT", Value::Null, Some(&id))?;
                stepped(&guest, "Keeper", None, "READ", Value::Null, Some(&id))
            })
            .unwrap();
            guest.finish_leg(&id).map_err(|f| f.message).unwrap()
        } else {
            dispatched(&guest, "Keeper", None, "INIT", Value::Null).unwrap();
            host.request_answer(&payload, &options).unwrap()
        };
        let answer = orbital_core::json_value::value_to_json(&answer);
        let read = answer["transitions"].as_array().cloned().unwrap_or_default().into_iter().find(|t| t["trait"] == "Keeper" && t["event"] == "READ");
        read.and_then(|t| t["to"].as_str().map(str::to_string)).unwrap_or_else(|| panic!("the leg stepped the Keeper's READ: {answer}"))
    }

    #[test]
    fn a_lolo_kernels_leg_step_of_a_boot_only_trait_runs_in_the_program_session() {
        let native = page_heard_keeper_state(false);
        assert_eq!(native, "idle", "control: natively the boot-only Keeper steps in the program session and reads its words");
        assert_eq!(page_heard_keeper_state(true), native, "EXEC-DIST-9: a committed step of a boot-only trait from a viewer's leg runs in the program session");
    }

    /// A browser-run Asker on the page whose INIT asks a boot trait of another orbital.
    fn browser_asker_program() -> serde_json::Value {
        let machine = |events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }], "events": events, "transitions": transitions });
        serde_json::json!({
            "name": "Front", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Ui",
                "entity": { "name": "UiState", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Asker", "linkedEntity": "UiState", "dispatch": "client", "stateMachine": machine(
                    serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "ASK", "name": "Ask" }]),
                    serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "ASK", {}]] }])) }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Asker" }] }]
            }, {
                "name": "Desk",
                "entity": { "name": "DeskState", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Answerer", "linkedEntity": "DeskState",
                    "listens": [{ "event": "ASK", "triggers": "HEAR", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Asker" } }],
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "HEAR", "name": "Hear" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }, { "from": "idle", "to": "heard", "event": "HEAR" }])) }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Answerer" }] }]
            }]
        })
    }

    /// Whether the boot Answerer heard the Asker, from a page mount the browser posts with `carried`.
    fn answerer_heard(carried: serde_json::Value) -> bool {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(browser_asker_program()).unwrap()).unwrap();
        let mut request = serde_json::json!({ "wire": true, "client": true, "orbital": "Ui", "event": "INIT", "route": "/", "mount": [{ "trait": "Asker", "event": "INIT" }], "clientId": "tab-b" });
        if !carried.is_null() {
            request["traits"] = carried;
        }
        let Value::Object(options) = serde_json::from_value::<Value>(request).unwrap() else { panic!() };
        let answer = orbital_core::json_value::value_to_json(&host.request_answer(&Value::Null, &options).expect("the mount answers"));
        answer["transitions"].as_array().cloned().unwrap_or_default().iter().any(|t| t["trait"] == "Answerer" && t["event"] == "HEAR")
    }

    #[test]
    fn a_browser_run_seed_posted_because_it_owes_the_host_runs_on_the_served_host() {
        assert!(answerer_heard(serde_json::json!([{ "trait": "Asker", "from": "idle", "event": "INIT" }])), "EXEC-DIST-2 (G-CROSS-1316): the browser posted the seed with its state, so the host replays it");
    }

    #[test]
    fn control_a_browser_run_seed_that_owes_nothing_is_left_to_the_browser() {
        assert!(!answerer_heard(serde_json::Value::Null), "EXEC-ENDPOINT-3a: a seed posted with no state of its own stays the browser's");
    }

    /// A boot-mounted Asker whose words arrive by a listener delivery: its INIT asks, the Answerer answers, its WORDS
    /// (heard from the answer) writes them; a route mount's `$MOUNT` reaches its READ.
    fn delivered_keeper_program() -> serde_json::Value {
        let machine = |events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions });
        serde_json::json!({
            "name": "Keep", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Keep",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "number", "default": 0 }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Cell",
                      "listens": [{ "event": "$MOUNT", "triggers": "READ" }, { "event": "ANSWER", "triggers": "WORDS", "source": { "kind": "trait", "trait": "Answerer" } }],
                      "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "READ", "name": "Read" }, { "key": "WORDS", "name": "Words" }, { "key": "ASK", "name": "Ask" }, { "key": "ASKED", "name": "Asked" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "ASK", {}]] },
                            { "from": "idle", "to": "idle", "event": "WORDS", "effects": [["set", "@entity.words", 3]] },
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["when", ["=", "@entity.words", 0], ["emit", "ASKED", {}]]] },
                            { "from": "idle", "to": "idle", "event": "ASKED" }])) },
                    { "name": "Answerer", "linkedEntity": "Cell",
                      "listens": [{ "event": "ASK", "triggers": "ANSWER_ASK", "source": { "kind": "trait", "trait": "Asker" } }],
                      "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "ANSWER_ASK", "name": "Answer ask" }, { "key": "ANSWER", "name": "Answer" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "ANSWER_ASK", "effects": [["emit", "ANSWER", {}]] }])) },
                    { "name": "Viewer", "linkedEntity": "Cell", "stateMachine": machine(serde_json::json!([{ "key": "INIT", "name": "Init" }]), serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])) }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Answerer" }] }, { "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
            }]
        })
    }

    /// The delivered keeper's mount leg steps after its boot: native, or the boot and the leg through the operators.
    fn delivered_keeper_steps(lolo: bool) -> Vec<(String, String)> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let leg = serde_json::json!({ "guest": "@payload.value.guest", "wire": true, "client": false, "orbital": "Keep", "event": "INIT", "route": "/", "mount": [{ "trait": "Viewer", "event": "INIT" }], "clientId": "tab-k" });
        let mut begin = leg.clone();
        begin["guest"] = serde_json::json!("@entity.guest");
        begin["lolo"] = serde_json::json!("begin");
        begin["key"] = serde_json::json!("begin");
        begin["emit"] = serde_json::json!({ "success": "BEGUN", "failure": "FAILED" });
        let (boot, boot_events, boot_transitions) = committed_chain(
            "boot",
            &[
                ("@payload.value.guest", serde_json::json!({ "trait": "Asker", "from": "idle", "event": "INIT", "payload": {} })),
                ("@entity.guest", serde_json::json!({ "trait": "Answerer", "from": "idle", "event": "INIT", "payload": {} })),
                ("@entity.guest", serde_json::json!({ "trait": "Answerer", "from": "idle", "delivery": { "at": 0 }, "emitter": "Asker", "payload": {} })),
                ("@entity.guest", serde_json::json!({ "trait": "Asker", "from": "idle", "delivery": { "at": 1 }, "emitter": "Answerer", "payload": {} })),
            ],
            serde_json::json!(["program/dispatch", "", {}, begin]),
        );
        let (leg_step, leg_events, leg_transitions) = committed_chain(
            "leg",
            &[
                ("@entity.guest", serde_json::json!({ "trait": "Asker", "from": "idle", "delivery": { "at": 0 }, "mount": { "route": "/" }, "leg": "@payload.value.leg", "entityId": "@payload.value.run.entityId" })),
                ("@entity.guest", serde_json::json!({ "trait": "Viewer", "from": "idle", "event": "INIT", "payload": {}, "leg": "@entity.leg", "entityId": "@entity.legRow" })),
            ],
            serde_json::json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "lolo": "finish", "leg": "@entity.leg", "emit": { "success": "FINISHED", "failure": "FAILED" } }]),
        );
        let opened = if lolo {
            serde_json::json!([["set", "@entity.guest", "@payload.value.guest"], boot])
        } else {
            let mut native = leg.clone();
            native["key"] = serde_json::json!("native");
            native["emit"] = serde_json::json!({ "success": "FINISHED", "failure": "FAILED" });
            serde_json::json!([["set", "@entity.guest", "@payload.value.guest"], ["program/dispatch", "", {}, native]])
        };
        let mut transitions = vec![
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", if lolo { serde_json::json!({ "split": true, "mount": false, "kernel": "lolo", "integrations": "live" }) } else { serde_json::json!({ "split": true, "integrations": "live" }) }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": opened }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "BEGUN", "effects": [["set", "@entity.leg", "@payload.value.leg"], ["set", "@entity.legRow", "@payload.value.run.entityId"], leg_step] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "FINISHED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value"]]] }),
                        serde_json::json!({ "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failures", ["array/concat", "@entity.failures", [["json/stringify", "@payload"]]]]] })];
        transitions.extend(boot_transitions);
        transitions.extend(leg_transitions);
        let mut events = vec![serde_json::json!({ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }),
                        serde_json::json!({ "key": "OPENED", "name": "Opened" }), serde_json::json!({ "key": "BEGUN", "name": "Begun" }), serde_json::json!({ "key": "FINISHED", "name": "Finished" }), serde_json::json!({ "key": "FAILED", "name": "Failed" })];
        events.extend(boot_events);
        events.extend(leg_events);
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "leg", "type": "string" }, { "name": "legRow", "type": "string" }, { "name": "answer", "type": "string" }, { "name": "boot", "type": "string" }, { "name": "failures", "type": "array", "items": { "type": "string" }, "default": [] }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": events,
                    "transitions": transitions
                } }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let args: Vec<Value> = [
            serde_json::json!("Opener.Opener.OPEN"),
            serde_json::json!({ "program": delivered_keeper_program() }),
            serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": "OPEN", "clientId": "tab-g" }),
        ]
        .iter()
        .map(|a| serde_json::from_value(a.clone()).unwrap())
        .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let entity = loop {
            let entity = {
                let turn = runtime.kernel.host_turn(Some("tab-g"));
                serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()
            };
            let done = entity["answer"].as_str().is_some_and(|a| !a.is_empty()) || entity["failures"].as_array().is_some_and(|f| !f.is_empty());
            if done || std::time::Instant::now() > deadline {
                break entity;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(entity["failures"].as_array().is_none_or(|f| f.is_empty()), "{entity}");
        let answer: serde_json::Value = serde_json::from_str(entity["answer"].as_str().unwrap_or_else(|| panic!("the leg answered: {entity}"))).unwrap();
        answer["transitions"].as_array().cloned().unwrap_or_default().iter().map(|t| (t["trait"].as_str().unwrap_or_default().to_string(), t["event"].as_str().unwrap_or_default().to_string())).collect()
    }

    #[test]
    fn a_lolo_kernels_mount_leg_reads_what_its_boot_wrote_through_a_delivery() {
        let native = delivered_keeper_steps(false);
        assert!(native.iter().any(|(t, e)| t == "Asker" && e == "READ"), "control: the route mount reaches the listener: {native:?}");
        assert!(!native.iter().any(|(_, e)| e == "ASKED"), "control: natively the mount sees the boot's words: {native:?}");
        assert_eq!(delivered_keeper_steps(true), native);
    }

    #[test]
    fn a_lolo_leg_naming_no_client_is_refused() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Split", "targetTrait": "Back", "event": "STORE" })).unwrap() else { panic!() };
        let refused = guest.begin_leg(&serde_json::from_value(serde_json::json!({})).unwrap(), &options).expect_err("a leg with no client is refused");
        assert!(refused.message.contains("clientId"), "{}", refused.message);
        mount_session(&host, "t");
        let Value::Object(control) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Split", "targetTrait": "Back", "event": "STORE", "clientId": "t" })).unwrap() else { panic!() };
        assert!(guest.begin_leg(&serde_json::from_value(serde_json::json!({})).unwrap(), &control).is_ok(), "control: with its client the leg begins");
    }

    #[test]
    fn a_leg_flag_that_is_not_a_boolean_is_refused_by_name() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        mount_session(&host, "t");
        for flag in ["wire", "stream", "framed", "input"] {
            let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Split", "targetTrait": "Back", "event": "STORE", "clientId": "t", flag: "yes" })).unwrap() else { panic!() };
            let refused = guest.begin_leg(&serde_json::from_value(serde_json::json!({})).unwrap(), &options).expect_err("a mistyped flag is refused");
            assert!(refused.message.contains(&format!("the {flag} option is a boolean")), "{}", refused.message);
        }
        let Value::Object(control) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "stream": false, "framed": null, "client": false, "orbital": "Split", "targetTrait": "Back", "event": "STORE", "clientId": "t" })).unwrap() else { panic!() };
        assert!(guest.begin_leg(&serde_json::from_value(serde_json::json!({})).unwrap(), &control).is_ok(), "control: booleans and null begin the leg");
    }

    #[test]
    fn finishing_a_leg_twice_is_refused() {
        use orbital_core::runtime::kernel::guest_hosting::GuestHost as _;
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        let guest = GuestOf { host: Arc::clone(&host), live: Mutex::new(host.subscribe_live()) };
        mount_session(&host, "t");
        let Value::Object(options) = serde_json::from_value::<Value>(serde_json::json!({ "wire": true, "client": false, "orbital": "Split", "targetTrait": "Back", "event": "STORE", "clientId": "t" })).unwrap() else { panic!() };
        let begun = orbital_core::json_value::value_to_json(&guest.begin_leg(&serde_json::from_value(serde_json::json!({})).unwrap(), &options).unwrap());
        let id = begun["leg"].as_str().unwrap();
        assert!(guest.finish_leg(id).is_ok(), "control: the first finish answers");
        assert!(guest.finish_leg(id).is_err(), "a closed leg is not finished again");
    }

    /// The two legs a browser kernel posts for the split program: the page mount, then a STORE to the server trait.
    fn split_legs() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({ "wire": true, "client": false, "orbital": "Split", "event": "INIT", "clientId": "tab-split", "route": "/", "mount": [{ "trait": "Face", "event": "INIT" }, { "trait": "Back", "event": "INIT" }] }),
            serde_json::json!({ "wire": true, "client": false, "orbital": "Split", "targetTrait": "Back", "event": "STORE", "clientId": "tab-split" }),
        ]
    }

    /// The open answer and each leg's answer of the split program opened as a hosted guest with `open`, every leg posted
    /// into it as `program/dispatch address {} { guest, ...leg }`.
    fn split_guest_answers(open: serde_json::Value) -> (serde_json::Value, Vec<serde_json::Value>, Vec<String>) {
        split_guest_answers_with(open, split_legs())
    }

    fn split_guest_answers_with(open: serde_json::Value, legs: Vec<serde_json::Value>) -> (serde_json::Value, Vec<serde_json::Value>, Vec<String>) {
        split_guest_answers_of(split_program(), open, legs)
    }

    fn split_guest_answers_of(program: serde_json::Value, open: serde_json::Value, legs: Vec<serde_json::Value>) -> (serde_json::Value, Vec<serde_json::Value>, Vec<String>) {
        split_guest_answers_hosted(program, open, legs, None)
    }

    /// [`split_guest_answers_of`] under a host whose program port is `substrate`.
    fn split_guest_answers_hosted(program: serde_json::Value, open: serde_json::Value, legs: Vec<serde_json::Value>, substrate: Option<SubstratePort>) -> (serde_json::Value, Vec<serde_json::Value>, Vec<String>) {
        let runtime = Host::with_config(Arc::new(DriverAdapter::memory()), HostConfig { substrate, ..HostConfig::default() }).shared();
        let legs = legs
            .into_iter()
            .map(|leg| {
                if let Some(file) = leg.get("lazyFile") {
                    return serde_json::json!(["program/lazy", { "guest": "@payload.value.guest", "file": file }, { "emit": { "success": "LEGGED", "failure": "FAILED" } }]);
                }
                if leg.get("inbound").is_some() {
                    return serde_json::json!(["program/dispatch", leg, {}, { "guest": "@payload.value.guest" }, { "emit": { "success": "LEGGED", "failure": "FAILED" } }]);
                }
                let mut options = leg.clone();
                options["guest"] = serde_json::json!("@payload.value.guest");
                let address = format!("Split.{}.{}", leg["targetTrait"].as_str().unwrap_or("Back"), leg["event"].as_str().unwrap_or_default());
                serde_json::json!(["program/dispatch", address, {}, options, { "emit": { "success": "LEGGED", "failure": "FAILED" } }])
            })
            .collect::<Vec<serde_json::Value>>();
        let posted = legs.len();
        let opened_effects: Vec<serde_json::Value> = std::iter::once(serde_json::json!(["set", "@entity.opened", ["json/stringify", "@payload"]])).chain(legs).collect();
        let opened_program = if program.is_null() { serde_json::Value::Null } else { serde_json::json!("@payload.program") };
        let open_routes = match open.get("key").cloned() {
            Some(key) => serde_json::json!({ "key": key, "emit": { "success": "OPENED", "failure": "FAILED" } }),
            None => serde_json::json!({ "emit": { "success": "OPENED", "failure": "FAILED" } }),
        };
        let mut open = open;
        if let Some(options) = open.as_object_mut() {
            options.remove("key");
        }
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "opened", "type": "string" }, { "name": "legs", "type": "array", "items": { "type": "string" }, "default": [] }, { "name": "failures", "type": "array", "items": { "type": "string" }, "default": [] }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] },
                            { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }, { "key": "LEGGED", "name": "Legged" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", opened_program, open, open_routes]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": opened_effects },
                            { "from": "idle", "to": "idle", "event": "LEGGED", "effects": [["set", "@entity.legs", ["array/concat", "@entity.legs", [["json/stringify", "@payload.value"]]]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failures", ["array/concat", "@entity.failures", [["json/stringify", "@payload"]]]]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        let (tx, rx) = std::sync::mpsc::channel();
        let host = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let args: Vec<Value> = [
                serde_json::json!("Opener.Opener.OPEN"),
                serde_json::json!({ "program": if program.is_null() { serde_json::json!({}) } else { program } }),
                serde_json::json!({ "wire": true, "client": false, "orbital": "Opener", "targetTrait": "Opener", "event": "OPEN", "clientId": "tab-g" }),
            ]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
            let answered = orbital_core::effects::executor::SubstrateHandler::run(host.substrate.as_ref(), "program/dispatch", &args).map_err(|f| f.message).map(|_| {
                let settled = || {
                    let turn = host.kernel.host_turn(Some("tab-g"));
                    serde_json::to_value(&turn.snapshot_trait("Opener", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()
                };
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let entity = settled();
                    // A keyed open commits `opened` before its legs answer.
                    let answered_legs = entity["legs"].as_array().map_or(0, Vec::len);
                    let failed = entity["failures"].as_array().map_or(0, Vec::len);
                    let done = match entity["opened"].as_str().is_some_and(|o| !o.is_empty()) {
                        true => answered_legs + failed >= posted,
                        false => failed > 0,
                    };
                    if done || std::time::Instant::now() > deadline {
                        break entity;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            });
            let _ = tx.send(answered);
        });
        let entity = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the open settles").unwrap();
        let failures: Vec<String> = entity["failures"].as_array().cloned().unwrap_or_default().iter().map(|f| f.as_str().unwrap_or_default().to_string()).collect();
        let opened = entity["opened"].as_str().unwrap_or_default().to_string();
        assert!(!opened.is_empty(), "the open answered: {failures:?}");
        let opened: serde_json::Value = serde_json::from_str(&opened).unwrap();
        let legs = entity["legs"].as_array().cloned().unwrap_or_default().iter().map(|leg| serde_json::from_str(leg.as_str().unwrap()).unwrap()).collect();
        (opened["value"].clone(), legs, failures)
    }

    /// Each leg's answer of the split program served by a host of its own.
    fn split_served_answers() -> Vec<serde_json::Value> {
        split_served_answers_with(split_legs())
    }

    fn split_served_answers_with(legs: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(split_program()).unwrap()).unwrap();
        legs
            .into_iter()
            .map(|leg| {
                let address = format!("Split.{}.{}", leg["targetTrait"].as_str().unwrap_or("Back"), leg["event"].as_str().unwrap_or_default());
                let args: Vec<Value> = [serde_json::json!(address), serde_json::json!({}), leg].iter().map(|a| serde_json::from_value(a.clone()).unwrap()).collect();
                orbital_core::json_value::value_to_json(&orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).unwrap())
            })
            .collect()
    }

    #[test]
    fn a_guest_opened_with_env_has_it_in_the_anchors_its_env_anchored_grants_resolve_from() {
        let opener = orbital_core::runtime::os_host::OsAnchors::of_process();
        let anchors = super::guest_anchors(&opener, None, &[("ORB_T_GUEST_HOST".to_string(), Some("store.local".to_string())), ("HOME".to_string(), None)]);
        assert_eq!(anchors.env.get("ORB_T_GUEST_HOST"), Some("store.local"));
        assert_eq!(anchors.env.get("HOME"), None, "a null value unsets the variable");
    }

    #[test]
    fn a_guests_commands_are_looked_up_on_its_openers_path_not_this_process() {
        let exe = std::env::current_exe().expect("this test's executable");
        let dir = exe.parent().and_then(std::path::Path::to_str).expect("a UTF-8 directory").to_string();
        let name = exe.file_name().and_then(std::ffi::OsStr::to_str).expect("a UTF-8 name");
        let process = orbital_core::runtime::os_host::OsAnchors::of_process();
        let opener = orbital_core::runtime::os_host::OsAnchors { env: process.env.overlaid(&[("PATH".to_string(), Some(dir))]), ..process };
        let anchors = super::guest_anchors(&opener, None, &[]);
        assert_eq!(anchors.resolve_tool(name), Ok(exe.clone()));
        assert_eq!(anchors.env.get("PATH"), None, "the guest reads no PATH");
    }

    #[test]
    fn a_refused_live_stream_fails_with_the_kernels_refusal() {
        use orbital_core::runtime::os_host::completion::StreamPoll;
        let host = super::Host::new(std::sync::Arc::new(super::super::store::DriverAdapter::memory())).shared();
        let mut refused = super::host_live_stream(&host, Some("$program".to_string()), None);
        assert!(matches!(refused(), StreamPoll::Failed(why) if why.contains("$program")));
        assert!(matches!(refused(), StreamPoll::Ended), "it is said once");
        let mut opened = super::host_live_stream(&host, Some("tab-1".to_string()), None);
        assert!(matches!(opened(), StreamPoll::Waiting), "control: a viewer's id opens");
    }

    #[test]
    fn a_guest_opened_without_cwd_or_env_starts_with_an_empty_environment() {
        let anchors = super::guest_anchors(&orbital_core::runtime::os_host::OsAnchors::of_process(), None, &[]);
        assert_eq!(anchors.env.pairs().count(), 0);
        assert_eq!(anchors.start, std::env::current_dir().ok());
    }

    /// The split program declaring the inbound hook `ping`, answered by Back with `{ status: 200, body: "pong" }`.
    fn split_program_with_hook() -> serde_json::Value {
        let mut program = split_program();
        program["inbound"] = serde_json::json!(["ping"]);
        let back = &mut program["orbitals"][0]["traits"][1];
        back["emits"] = serde_json::json!([{ "event": "PING_ANSWERED" }]);
        back["stateMachine"]["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "PINGED", "inbound": { "name": "ping", "answers": "PING_ANSWERED" } }));
        back["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!(
            { "from": "idle", "to": "idle", "event": "PINGED", "effects": [["emit", "PING_ANSWERED", { "status": 200, "body": "pong" }]] }
        ));
        program
    }

    fn hook_answer(open: serde_json::Value, name: &str) -> (serde_json::Value, Vec<String>) {
        let (_, legs, failures) = split_guest_answers_of(split_program_with_hook(), open, vec![serde_json::json!({ "inbound": name, "body": "{}" })]);
        (legs.first().cloned().unwrap_or(serde_json::Value::Null), failures)
    }

    #[test]
    fn a_hook_posted_into_a_hosted_guest_reaches_its_inbound_route_and_answers_its_status_and_body() {
        let (answer, failures) = hook_answer(serde_json::json!({ "integrations": "live", "split": true }), "ping");
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!((answer["status"].as_i64(), answer["body"].as_str()), (Some(200), Some("pong")), "{answer}");
    }

    #[test]
    fn a_hook_posted_into_a_guest_holding_its_declared_grants_is_delivered_the_same() {
        let (answer, failures) = hook_answer(serde_json::json!({ "integrations": "live", "split": true, "declared": true }), "ping");
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!((answer["status"].as_i64(), answer["body"].as_str()), (Some(200), Some("pong")), "{answer}");
    }

    #[test]
    fn control_a_hook_the_guest_does_not_declare_answers_the_kernels_not_found() {
        let (answer, failures) = hook_answer(serde_json::json!({ "integrations": "live", "split": true }), "nope");
        assert!(failures.is_empty(), "an undeclared name is the kernel's answer, not a failure: {failures:?}");
        assert_eq!(answer["status"].as_i64(), Some(404), "{answer}");
    }

    fn client_program(opened: &serde_json::Value) -> serde_json::Value {
        orbital_core::blobs::blob_json(opened["client"].as_str().unwrap_or_else(|| panic!("the client program is text: {opened}")).as_bytes()).unwrap_or_else(|e| panic!("{e}: {opened}"))
    }

    #[test]
    fn a_split_guest_answers_its_client_program_and_leaves_the_page_mount_to_its_viewer() {
        let (opened, _, failures) = split_guest_answers(serde_json::json!({ "route": "/", "split": true, "integrations": "live" }));
        assert!(failures.is_empty(), "{failures:?}");
        let client = client_program(&opened)["orbitals"][0]["traits"].as_array().cloned().unwrap_or_default();
        assert!(client.iter().any(|t| t["name"] == "Face"), "the viewer's kernel is handed the client program: {opened}");
        assert_eq!(opened["page"], serde_json::json!(["Face", "Back"]), "{opened}");
        assert!(!opened["rendered"].to_string().contains("face") && !opened["rendered"].to_string().contains("back"), "the page is the viewer's to mount: {opened}");
    }

    // G-ORBITAL-CORE-083: the open names the client program it hands over by its content.
    #[test]
    fn a_split_open_names_the_client_program_it_hands_over_by_its_content() {
        let digest_of = |program: serde_json::Value| {
            let (opened, _, failures) = split_guest_answers_of(program, serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), split_legs());
            assert!(failures.is_empty(), "{failures:?}");
            serde_json::from_value::<orbital_core::OrbitalSchema>(client_program(&opened)).unwrap_or_else(|e| panic!("{e}: {opened}"));
            let text = opened["client"].as_str().expect("the client text");
            assert_eq!(opened["clientDigest"], orbital_core::program_ref::ProgramDigest::of_text(text).to_hex(), "G-ORBITAL-CORE-083: the name is the hash of the text handed over");
            opened["clientDigest"].as_str().expect("a digest").to_string()
        };
        let first = digest_of(split_program());
        assert!(orbital_core::program_ref::ProgramDigest::from_hex(&first).is_some(), "{first}");
        assert_eq!(digest_of(split_program()), first, "the same program is named the same");
        assert_ne!(digest_of(split_program_with_lazy_child()), first, "control: another client program is named otherwise");
    }

    /// The split program with one `uses lazy` child at `/late` carried in `lazyPrograms` by its file.
    fn split_program_with_lazy_child() -> serde_json::Value {
        let machine = |content: &str| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": content }]] }] });
        let mut program = split_program();
        program["lazyPages"] = serde_json::json!([{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb", "traits": [{ "name": "LateFace", "dispatchMode": "hybridClientOnly", "embeds": [] }, { "name": "LateBack", "dispatchMode": "persistedAwaited", "embeds": [] }] }]);
        program["lazyPrograms"] = serde_json::json!({ "lazy/Late.orb": {
            "name": "Late", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Late",
                "entity": { "name": "LateCell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "LateFace", "linkedEntity": "LateCell", "dispatch": "client", "stateMachine": machine("late face") },
                    { "name": "LateBack", "linkedEntity": "LateCell", "stateMachine": machine("late back") }
                ],
                "pages": [{ "name": "LatePage", "path": "/late", "traits": [{ "ref": "LateFace" }, { "ref": "LateBack" }] }]
            }]
        } });
        program
    }

    #[test]
    fn a_split_guest_hands_its_viewer_no_lazy_program_when_it_opens() {
        let (opened, _, failures) = split_guest_answers_of(split_program_with_lazy_child(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), split_legs());
        assert!(failures.is_empty(), "{failures:?}");
        assert!(client_program(&opened).get("lazyPrograms").is_none(), "a lazy page loads when the viewer needs it, not at open: {opened}");
        assert_eq!(client_program(&opened)["lazyPages"][0]["orbRef"], "lazy/Late.orb", "the viewer's program still declares the lazy page: {opened}");
    }

    #[test]
    fn a_split_guests_viewer_loads_one_lazy_page_by_its_file() {
        let (_, answers, failures) = split_guest_answers_of(split_program_with_lazy_child(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), vec![serde_json::json!({ "lazyFile": "lazy/Late.orb" })]);
        assert!(failures.is_empty(), "{failures:?}");
        let answer = &answers[0];
        assert_eq!(answer["file"], "lazy/Late.orb", "{answer}");
        let traits = answer["program"]["orbitals"][0]["traits"].as_array().cloned().unwrap_or_default();
        assert!(traits.iter().any(|t| t["name"] == "LateFace"), "the viewer gets the lazy page's client program: {answer}");
    }

    #[test]
    fn edge_a_split_guest_refuses_a_lazy_file_it_does_not_carry_naming_it() {
        let (_, answers, failures) = split_guest_answers_of(split_program_with_lazy_child(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), vec![serde_json::json!({ "lazyFile": "lazy/Nowhere.orb" })]);
        assert!(answers.is_empty(), "{answers:?}");
        assert!(failures.iter().any(|f| f.contains("lazy/Nowhere.orb") && f.contains("not-found")), "{failures:?}");
    }

    /// A program port that resolves the lazy page `lazy/Late.orb` of the installed behavior `pkg/site`, recording each ask.
    struct ResolvesLate(Arc<Mutex<Vec<(String, String)>>>);

    impl orbital_core::effects::executor::SubstrateHandler for ResolvesLate {
        fn run(&self, op: &str, args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
            // The real port reads the behavior a value names (`{ behavior }`), never a bare string.
            let behavior = args.first().and_then(|v| v.get("behavior")).and_then(Value::as_str).unwrap_or_default().to_string();
            let file = args.get(1).and_then(|o| o.get("lazy")).and_then(Value::as_str).unwrap_or_default().to_string();
            self.0.lock().push((behavior.clone(), file.clone()));
            match (op, behavior.as_str(), file.as_str()) {
                ("behavior/resolve", "pkg/site", "lazy/Late.orb") => Ok(serde_json::from_value(split_program_with_lazy_child()["lazyPrograms"]["lazy/Late.orb"].clone()).unwrap()),
                _ => Err(orbital_core::runtime::agent_ports::guest_failure(orbital_core::runtime::os::OsErrorKind::NotFound, format!("behavior/resolve: pkg/site has no lazy page whose file is `{file}`"))),
            }
        }
    }

    /// The split program with one lazy page, naming the installed behavior its lazy programs are read from.
    fn split_program_with_lazy_source() -> serde_json::Value {
        let mut program = split_program_with_lazy_child();
        program.as_object_mut().unwrap().remove("lazyPrograms");
        program["lazySource"] = serde_json::json!({ "behavior": "pkg/site" });
        program
    }

    fn resolving_late() -> (SubstratePort, Arc<Mutex<Vec<(String, String)>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        (SubstratePort(Arc::new(ResolvesLate(Arc::clone(&asked)))), asked)
    }

    /// A program port that reads the split program at `apps/split/app.orb` (`resolved_program`) and answers no op.
    struct ReadsSplit(Arc<Mutex<Vec<String>>>);

    impl orbital_core::effects::executor::SubstrateHandler for ReadsSplit {
        fn run(&self, op: &str, args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
            let path = args.get(1).and_then(|o| o.get("path")).and_then(Value::as_str).unwrap_or_default().to_string();
            self.0.lock().push(format!("{op} {path}"));
            Err(orbital_core::runtime::agent_ports::guest_failure(orbital_core::runtime::os::OsErrorKind::NotFound, format!("{op}: no program at {path}")))
        }

        fn resolved_program(&self, path: &str) -> Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>), orbital_core::effects::executor::SubstrateFailure> {
            self.0.lock().push(format!("program/read {path}"));
            match path {
                "apps/split/app.orb" => Ok((serde_json::from_value(split_program()).unwrap(), std::collections::HashMap::new())),
                _ => Err(orbital_core::runtime::agent_ports::guest_failure(orbital_core::runtime::os::OsErrorKind::NotFound, format!("program/read: no program at {path}"))),
            }
        }
    }

    /// A program port that reads a deployed split program at `apps/split/app.orb` naming the lazy page `lazy/Late.orb`,
    /// and that page's file beside it, recording each read.
    struct ReadsSplitBeside(Arc<Mutex<Vec<String>>>);

    impl orbital_core::effects::executor::SubstrateHandler for ReadsSplitBeside {
        fn run(&self, op: &str, _args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
            Err(orbital_core::runtime::agent_ports::guest_failure(orbital_core::runtime::os::OsErrorKind::NotFound, format!("{op}: not asked")))
        }

        fn resolved_program(&self, path: &str) -> Result<(orbital_core::OrbitalSchema, std::collections::HashMap<String, orbital_core::OrbitalSchema>), orbital_core::effects::executor::SubstrateFailure> {
            self.0.lock().push(format!("program/read {path}"));
            let mut program = split_program_with_lazy_child();
            let child = program["lazyPrograms"]["lazy/Late.orb"].clone();
            program.as_object_mut().unwrap().remove("lazyPrograms");
            match path {
                "apps/split/app.orb" => Ok((serde_json::from_value(program).unwrap(), std::collections::HashMap::new())),
                "apps/split/lazy/Late.orb" => Ok((serde_json::from_value(child).unwrap(), std::collections::HashMap::new())),
                _ => Err(orbital_core::runtime::agent_ports::guest_failure(orbital_core::runtime::os::OsErrorKind::NotFound, format!("program/read: no program at {path}"))),
            }
        }
    }

    #[test]
    fn g_cross_732_a_guest_opened_by_path_reads_a_lazy_page_beside_its_program_when_first_needed() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let port = SubstratePort(Arc::new(ReadsSplitBeside(Arc::clone(&asked))));
        let (_, answers, failures) = split_guest_answers_hosted(serde_json::Value::Null, serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "route": "/", "split": true }), vec![serde_json::json!({ "lazyFile": "lazy/Late.orb" })], Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        let traits = answers[0]["program"]["orbitals"][0]["traits"].as_array().cloned().unwrap_or_default();
        assert!(traits.iter().any(|t| t["name"] == "LateFace"), "the viewer gets the lazy page read beside the program: {:?}", answers[0]);
        assert_eq!(*asked.lock(), vec!["program/read apps/split/app.orb".to_string(), "program/read apps/split/lazy/Late.orb".to_string()], "the page is read once, after the open");
    }

    #[test]
    fn control_a_guest_opened_by_path_reads_no_lazy_page_before_one_is_needed() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let port = SubstratePort(Arc::new(ReadsSplitBeside(Arc::clone(&asked))));
        let (_, _, failures) = split_guest_answers_hosted(serde_json::Value::Null, serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "route": "/", "split": true }), vec![], Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(*asked.lock(), vec!["program/read apps/split/app.orb".to_string()]);
    }

    fn reading_split() -> (SubstratePort, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        (SubstratePort(Arc::new(ReadsSplit(Arc::clone(&asked)))), asked)
    }

    fn open_failure(program: serde_json::Value, open: serde_json::Value, port: SubstratePort) -> String {
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| split_guest_answers_hosted(program, open, vec![], Some(port))));
        match failed {
            Ok((opened, _, failures)) => format!("opened {opened} failures {failures:?}"),
            Err(panic) => panic.downcast_ref::<String>().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn a_split_guest_opened_by_path_off_the_dispatch_answers_its_legs_as_one_opened_by_value() {
        let (port, asked) = reading_split();
        let (_, legs, failures) = split_guest_answers_hosted(serde_json::Value::Null, serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "route": "/", "split": true, "key": "open" }), split_legs(), Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(*asked.lock(), vec!["program/read apps/split/app.orb".to_string()], "the host read the program once");
        let (_, by_value, _) = split_guest_answers(serde_json::json!({ "route": "/", "split": true, "integrations": "live" }));
        assert_eq!(legs.len(), by_value.len(), "{legs:?}");
        for (path, value) in legs.iter().zip(&by_value) {
            for field in ["success", "transitioned", "states", "clientEffectsByTrait"] {
                assert_eq!(path.get(field), value.get(field), "{field}: path {path} value {value}");
            }
        }
    }

    #[test]
    fn control_an_unkeyed_open_by_path_answers_in_place_as_one_by_value() {
        let (port, _) = reading_split();
        let (_, legs, failures) = split_guest_answers_hosted(serde_json::Value::Null, serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "route": "/", "split": true }), split_legs(), Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(legs.len(), split_legs().len(), "{legs:?}");
    }

    /// A program port that answers `program/read` with the split program and counts every other op it is asked.
    #[test]
    fn a_path_open_with_program_declared_gives_no_program_port_to_a_guest_that_declares_none() {
        let (port, asked) = reading_split();
        let (_, legs, failures) = split_guest_answers_hosted(serde_json::Value::Null, serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "route": "/", "split": true, "key": "open", "program": "declared" }), split_legs(), Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(legs.len(), split_legs().len(), "{legs:?}");
        assert_eq!(*asked.lock(), vec!["program/read apps/split/app.orb".to_string()], "only the open read the program: the guest got no program port");
    }

    #[test]
    fn edge_program_is_true_false_or_declared() {
        let (port, _) = reading_split();
        let message = open_failure(serde_json::Value::Null, serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "split": true, "program": "yes" }), port);
        assert!(message.contains("`program` is true, false or"), "{message}");
    }

    #[test]
    fn edge_a_path_the_host_cannot_read_fails_the_open_naming_it() {
        let (port, _) = reading_split();
        let message = open_failure(serde_json::Value::Null, serde_json::json!({ "path": "apps/none/app.orb", "integrations": "live", "split": true, "key": "open" }), port);
        assert!(message.contains("apps/none/app.orb"), "{message}");
    }

    #[test]
    fn edge_a_program_value_and_a_path_together_are_refused() {
        let (port, asked) = reading_split();
        let message = open_failure(split_program(), serde_json::json!({ "path": "apps/split/app.orb", "integrations": "live", "split": true }), port);
        assert!(message.contains("not both"), "{message}");
        assert!(asked.lock().is_empty(), "nothing was read");
    }

    #[test]
    fn a_split_guest_naming_its_lazy_source_reads_a_lazy_page_from_its_host_only_when_asked() {
        let (port, asked) = resolving_late();
        let (opened, answers, failures) = split_guest_answers_hosted(split_program_with_lazy_source(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), vec![serde_json::json!({ "lazyFile": "lazy/Late.orb" })], Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        let traits = answers[0]["program"]["orbitals"][0]["traits"].as_array().cloned().unwrap_or_default();
        assert!(traits.iter().any(|t| t["name"] == "LateFace"), "{}", answers[0]);
        assert_eq!(*asked.lock(), vec![("pkg/site".to_string(), "lazy/Late.orb".to_string())], "the host resolved that one page, once");
        assert!(client_program(&opened).get("lazySource").is_none() && client_program(&opened).get("lazyPrograms").is_none(), "{opened}");
    }

    #[test]
    fn control_a_split_guest_naming_its_lazy_source_asks_its_host_for_nothing_when_it_opens() {
        let (port, asked) = resolving_late();
        let (_, _, failures) = split_guest_answers_hosted(split_program_with_lazy_source(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), vec![], Some(port));
        assert!(failures.is_empty(), "{failures:?}");
        assert!(asked.lock().is_empty(), "no lazy page is read until one is needed: {:?}", asked.lock());
    }

    #[test]
    fn edge_a_lazy_file_its_host_has_no_page_for_is_refused_naming_it() {
        let (port, _) = resolving_late();
        let (_, answers, failures) = split_guest_answers_hosted(split_program_with_lazy_source(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), vec![serde_json::json!({ "lazyFile": "lazy/Nowhere.orb" })], Some(port));
        assert!(answers.is_empty(), "{answers:?}");
        assert!(failures.iter().any(|f| f.contains("lazy/Nowhere.orb") && f.contains("not-found")), "{failures:?}");
    }

    #[test]
    fn edge_a_host_without_a_program_port_cannot_read_a_named_lazy_source() {
        let (_, answers, failures) = split_guest_answers_hosted(split_program_with_lazy_source(), serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), vec![serde_json::json!({ "lazyFile": "lazy/Late.orb" })], None);
        assert!(answers.is_empty(), "{answers:?}");
        assert!(failures.iter().any(|f| f.contains("pkg/site") && f.contains("unsupported")), "{failures:?}");
    }

    #[test]
    fn control_a_guest_that_is_not_split_refuses_a_lazy_page_ask() {
        let (_, answers, failures) = split_guest_answers_of(split_program_with_lazy_child(), serde_json::json!({ "route": "/", "integrations": "live" }), vec![serde_json::json!({ "lazyFile": "lazy/Late.orb" })]);
        assert!(answers.is_empty(), "{answers:?}");
        assert!(failures.iter().any(|f| f.contains("program/lazy") && f.contains("invalid")), "its viewer runs nothing, so it loads nothing: {failures:?}");
    }

    #[test]
    fn control_a_split_guest_without_lazy_programs_hands_no_lazy_client_programs() {
        let (opened, _, failures) = split_guest_answers(serde_json::json!({ "route": "/", "split": true, "integrations": "live" }));
        assert!(failures.is_empty(), "{failures:?}");
        assert!(client_program(&opened).get("lazyPrograms").is_none(), "{opened}");
    }

    #[test]
    fn a_split_guests_leg_without_wire_answers_the_whole_response_as_a_served_request_does() {
        let mut legs = split_legs();
        legs[1]["wire"] = serde_json::json!(false);
        let (_, guest, failures) = split_guest_answers_with(serde_json::json!({ "route": "/", "split": true, "integrations": "live" }), legs.clone());
        assert!(failures.is_empty(), "{failures:?}");
        let served = split_served_answers_with(legs);
        assert_eq!(guest[1].get("states"), served[1].get("states"), "guest {} served {}", guest[1], served[1]);
        assert!(guest[1]["clientEffectsByTrait"].to_string().contains("back 1"), "the raw answer keeps the server trait's paint: {}", guest[1]);
    }

    #[test]
    fn control_a_guest_that_is_not_split_mounts_and_paints_its_page_itself() {
        let (opened, legs, failures) = split_guest_answers(serde_json::json!({ "route": "/", "integrations": "live" }));
        assert!(opened.get("client").is_none(), "{opened}");
        assert!(opened["rendered"].to_string().contains("face"), "the guest runs its [client] traits when no viewer does: {opened}");
        assert!(legs.is_empty() && failures.len() == 2 && failures.iter().all(|f| f.contains("split: true")), "a wire leg is refused by a guest that is not split: {failures:?}");
    }

    /// The Behavior playground's open on the erlang launchpad (2026-12-04): a split guest's mount leg whose `$MOUNT`
    /// listener is a program-session trait that makes a keyed ask (std-mock-seed under std-app-layout).
    fn shelf_mount_leg_answers(listening: bool) -> (Vec<serde_json::Value>, Vec<String>) {
        let leg = serde_json::json!({ "wire": true, "client": true, "orbital": "Shelf", "event": "INIT", "clientId": "tab-shelf", "route": "/shelf", "mount": [{ "trait": "Shelf", "event": "INIT" }] });
        let (_, legs, failures) = split_guest_answers_of(shelf_program(listening), serde_json::json!({ "integrations": "live", "route": "/shelf", "split": true }), vec![leg]);
        (legs, failures)
    }

    #[test]
    fn a_split_guests_mount_leg_whose_mount_listener_asks_a_keyed_call_is_answered() {
        let (legs, failures) = shelf_mount_leg_answers(true);
        assert!(failures.is_empty(), "the leg's children park, never refused as a held scheduler thread: {failures:?}");
        assert_eq!(legs.len(), 1, "{legs:?}");
        assert_eq!(legs[0]["success"], true, "{}", legs[0]);
    }

    #[test]
    fn control_a_split_guests_mount_leg_with_no_mount_listener_is_answered() {
        let (legs, failures) = shelf_mount_leg_answers(false);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(legs.len(), 1, "{legs:?}");
    }

    /// [`shelf_mount_leg_answers`] as std-guest-session sends a native guest's leg on the launchpad: opened with grants,
    /// the leg carrying `lolo: null`.
    fn launchpad_shelf_mount_leg_answers(listening: bool) -> (Vec<serde_json::Value>, Vec<String>) {
        let leg = serde_json::json!({ "wire": true, "client": true, "lolo": null, "orbital": "Shelf", "event": "INIT", "clientId": "tab-shelf", "route": "/shelf", "mount": [{ "trait": "Shelf", "event": "INIT" }] });
        let (_, legs, failures) = split_guest_answers_of(shelf_program(listening), serde_json::json!({ "integrations": "live", "route": "/shelf", "split": true, "grants": {} }), vec![leg]);
        (legs, failures)
    }

    #[test]
    fn a_launchpad_mount_leg_with_lolo_null_whose_mount_listener_asks_a_keyed_call_is_answered() {
        let (legs, failures) = launchpad_shelf_mount_leg_answers(true);
        assert!(failures.is_empty(), "the leg's children park, never refused as a held scheduler thread: {failures:?}");
        assert_eq!(legs.len(), 1, "{legs:?}");
        assert_eq!(legs[0]["success"], true, "{}", legs[0]);
    }

    #[test]
    fn control_a_launchpad_mount_leg_with_lolo_null_and_no_mount_listener_is_answered() {
        let (legs, failures) = launchpad_shelf_mount_leg_answers(false);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(legs.len(), 1, "{legs:?}");
    }

    #[test]
    fn a_split_guests_wire_legs_answer_as_the_served_program_answers_them() {
        let (_, legs, failures) = split_guest_answers(serde_json::json!({ "route": "/", "split": true, "integrations": "live" }));
        assert!(failures.is_empty(), "{failures:?}");
        let served = split_served_answers();
        assert_eq!(legs.len(), served.len(), "every leg answered: {legs:?}");
        for (guest, served) in legs.iter().zip(&served) {
            for field in ["success", "transitioned", "states", "clientEffectsByTrait", "guardFailed", "rejections"] {
                assert_eq!(guest.get(field), served.get(field), "{field}: guest {guest} served {served}");
            }
            let events = |r: &serde_json::Value| r["emittedEvents"].as_array().cloned().unwrap_or_default().iter().map(|e| (e["event"].clone(), e["payload"].clone())).collect::<Vec<_>>();
            assert_eq!(events(guest), events(served), "emitted: guest {guest} served {served}");
        }
        assert!(served[1].to_string().contains("back 1"), "control: the served STORE leg paints the count: {}", served[1]);
    }

    /// A guest whose page shows a `[client]` trait ticking every 20 ms, and a `[client]` trait on another page ticking too.
    fn ticking_guest_program() -> serde_json::Value {
        let ticker = |name: &str, label: &str| serde_json::json!({
            "name": name, "linkedEntity": format!("{name}Count"), "dispatch": "client",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "Init" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", label, " ", "@entity.n"] }]] }]
            },
            "ticks": [{ "name": "beat", "interval": 20, "effects": [["set", "@entity.n", ["+", "@entity.n", 1]], ["render-ui", "main", { "type": "typography", "content": ["str/concat", label, " ", "@entity.n"] }]] }]
        });
        let silent = |name: &str| serde_json::json!({
            "name": format!("{name}Silent"), "linkedEntity": format!("{name}Count"), "dispatch": "client",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] },
            "ticks": [{ "name": "count", "interval": 5, "effects": [["set", "@entity.n", "@entity.n"]] }]
        });
        let orbital = |name: &str, label: &str, route: &str| serde_json::json!({
            "name": format!("{name}Orbital"),
            "entity": { "name": format!("{name}Count"), "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [ticker(name, label), silent(name)],
            "pages": [{ "name": format!("{name}Page"), "path": route, "traits": [{ "ref": name }, { "ref": format!("{name}Silent") }] }]
        });
        serde_json::json!({ "name": "TickingGuest", "typeContractVersion": 1, "orbitals": [orbital("Shown", "shown", "/"), orbital("Hidden", "hidden", "/other")] })
    }

    /// Opens `program` as a hosted guest at `/`, subscribes to its ticks with `program/live { kind: "guest" }` and answers
    /// the `onMessage` payloads (each stringified) that arrived within `wait`.
    fn guest_tick_items(program: serde_json::Value, wait: std::time::Duration) -> Vec<String> {
        guest_tick_items_after(program, None, wait)
    }

    /// [`guest_tick_items`], and once the guest is open, `then` (an event address in the guest) is dispatched into it, as the
    /// catalog's stage dispatches a viewer's press (`program/dispatch address payload { guest }`).
    fn guest_tick_items_after(program: serde_json::Value, then: Option<&str>, wait: std::time::Duration) -> Vec<String> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut opened_effects = vec![serde_json::json!(["program/live", { "kind": "guest", "guest": "@payload.value.guest" }, { "key": "guest-ticks", "emit": { "onMessage": "TICKED", "failure": "FAILED" } }])];
        if let Some(address) = then {
            opened_effects.push(serde_json::json!(["program/dispatch", address, {}, { "guest": "@payload.value.guest", "emit": { "success": "DISPATCHED", "failure": "FAILED" } }]));
        }
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "items", "type": "array", "items": { "type": "string" }, "default": [] }, { "name": "failed", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] },
                            { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }, { "key": "TICKED", "name": "Ticked" }, { "key": "DISPATCHED", "name": "Dispatched" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": opened_effects },
                            { "from": "idle", "to": "idle", "event": "TICKED", "effects": [["set", "@entity.items", ["array/concat", "@entity.items", [["json/stringify", "@payload.value.rendered"]]]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failed", ["json/stringify", "@payload"]]] },
                            { "from": "idle", "to": "idle", "event": "DISPATCHED", "effects": [] }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        // A browser tab's session subscribes, as the catalog's does: every item must come back into that session.
        {
            runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": program })).unwrap()).unwrap();
        }
        std::thread::sleep(wait);
        let turn = runtime.kernel.host_turn(Some("tab-t"));
        let entity = serde_json::to_value(&turn.snapshot_trait("Opener", Some("default")).entity).unwrap();
        assert!(entity["failed"].is_null() || entity["failed"] == "", "the open and the subscription succeed: {}", entity["failed"]);
        entity["items"].as_array().into_iter().flatten().filter_map(|i| i.as_str().map(str::to_string)).collect()
    }

    /// Opens a guest that reads `data/x.txt` under its working directory as it mounts, and answers what it painted (or why the open was refused).
    fn open_file_reading_guest(kernel_kinds: serde_json::Value, opener_fs: serde_json::Value, options: serde_json::Value) -> String {
        let guest = serde_json::json!({
            "name": "FileGuest", "typeContractVersion": 1,
            "osGrants": { "anchored": { "fs": [{ "anchor": "cwd", "glob": "data/**", "modes": ["read"] }] } },
            "orbitals": [{
                "name": "Files",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Reader", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "READ_OK", "name": "Ok" }, { "key": "READ_NO", "name": "No" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["os/read-file", { "anchor": "cwd", "path": "data/x.txt" }, { "emit": { "success": "READ_OK", "failure": "READ_NO" } }]] },
                            { "from": "idle", "to": "idle", "event": "READ_OK", "effects": [["render-ui", "main", { "type": "typography", "content": "read ok" }]] },
                            { "from": "idle", "to": "idle", "event": "READ_NO", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "read failed: ", "@payload.error"] }]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Reader" }] }]
            }]
        });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": kernel_kinds }], "fs": opener_fs },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value.rendered"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-t")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        entity["answer"].as_str().unwrap_or_default().to_string()
    }

    fn guest_reading_env(opener_env: serde_json::Value, env: serde_json::Value) -> String {
        guest_getenv("ORB_GUEST_ENV_PROBE", opener_env, serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "env": env }))
    }

    /// What a guest declaring the variable `name` renders for its `os/getenv`, opened with `open`.
    fn guest_getenv(name: &str, opener_env: serde_json::Value, open: serde_json::Value) -> String {
        let guest = serde_json::json!({
            "name": "EnvGuest", "typeContractVersion": 1,
            "osGrants": { "env": [name] },
            "orbitals": [{
                "name": "Envs",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Reader", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "READ_OK", "name": "Ok", "payloadSchema": [{ "name": "value", "type": "object", "properties": [{ "name": "value", "type": "string" }] }] }, { "key": "READ_NO", "name": "No", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["os/getenv", name, { "emit": { "success": "READ_OK", "failure": "READ_NO" } }]] },
                            { "from": "idle", "to": "idle", "event": "READ_OK", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "env=", ["default", "@payload.value.value", "unset"]] }]] },
                            { "from": "idle", "to": "idle", "event": "READ_NO", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "no ", "@payload.error"] }]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Reader" }] }]
            }]
        });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "env": opener_env },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value.rendered"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-t")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        entity["answer"].as_str().unwrap_or_default().to_string()
    }

    fn guest_getenv_path(grants: serde_json::Value) -> String {
        guest_getenv("PATH", serde_json::json!(["PATH"]), serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "grants": grants }))
    }

    /// What a guest declaring `env: [HOME, PATH]` and `exec` renders: both variables, and whether spawning `command` was
    /// answered. Its opener holds `kernel: { guest: kinds }`, the command `sleep` and the variable `HOME`, and grants `HOME`.
    fn guest_runs(kinds: serde_json::Value, exec: serde_json::Value, command: &str) -> String {
        let read = |name: &str, ok: &str| serde_json::json!(["os/getenv", name, { "emit": { "success": ok, "failure": "FAILED" } }]);
        let value = serde_json::json!([{ "name": "value", "type": "object", "properties": [{ "name": "value", "type": "string" }] }]);
        let spawn = serde_json::json!(["os/spawn", command, ["0"], { "stdin": "null", "stdout": "null", "stderr": "null" }, { "emit": { "success": "RAN", "failure": "FAILED" } }]);
        let shown = |result: serde_json::Value| serde_json::json!(["render-ui", "main", { "type": "typography", "content": ["str/concat", "home=", "@entity.home", " path=", "@entity.path", " command=", result] }]);
        let guest = serde_json::json!({
            "name": "CommandGuest", "typeContractVersion": 1,
            "osGrants": { "env": ["HOME", "PATH"], "exec": exec },
            "orbitals": [{
                "name": "Commands",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "home", "type": "string" }, { "name": "path", "type": "string" }] },
                "traits": [{
                    "name": "Runner", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "HOME_READ", "name": "Home", "payloadSchema": value.clone() }, { "key": "PATH_READ", "name": "Path", "payloadSchema": value }, { "key": "PATH_DENIED", "name": "Denied", "payloadSchema": [{ "name": "error", "type": "string" }] }, { "key": "RAN", "name": "Ran" }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [read("HOME", "HOME_READ")] },
                            { "from": "idle", "to": "idle", "event": "HOME_READ", "effects": [["set", "@entity.home", ["default", "@payload.value.value", "unset"]], ["os/getenv", "PATH", { "emit": { "success": "PATH_READ", "failure": "PATH_DENIED" } }]] },
                            { "from": "idle", "to": "idle", "event": "PATH_READ", "effects": [["set", "@entity.path", ["default", "@payload.value.value", "unset"]], spawn.clone()] },
                            { "from": "idle", "to": "idle", "event": "PATH_DENIED", "effects": [["set", "@entity.path", "denied"], spawn] },
                            { "from": "idle", "to": "idle", "event": "RAN", "effects": [shown(serde_json::json!("ran"))] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [shown(serde_json::json!(["str/concat", "refused: ", "@payload.error"]))] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Runner" }] }]
            }]
        });
        let open = serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "grants": { "env": ["HOME"] } });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": kinds }], "env": ["HOME"], "exec": ["sleep"] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value.rendered"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-t")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        entity["answer"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a_guest_runs_a_granted_command_without_being_granted_path() {
        let answer = guest_runs(serde_json::json!(["spawn", "declared"]), serde_json::json!(["sleep"]), "sleep");
        let home = std::env::var("HOME").unwrap();
        assert!(answer.contains(&format!("home={home} path=unset command=ran")), "{answer}");
    }

    #[test]
    fn a_guest_cannot_run_a_command_its_opener_does_not_hold() {
        let answer = guest_runs(serde_json::json!(["spawn"]), serde_json::json!(["sleep", "ls"]), "ls");
        assert!(answer.contains("command=refused: "), "{answer}");
    }

    #[test]
    fn a_guest_declaring_a_variable_its_opener_did_not_grant_reads_it_as_unset() {
        let answer = guest_getenv_path(serde_json::json!({}));
        assert!(answer.contains("env=unset"), "{answer}");
    }

    #[test]
    fn control_a_guest_reads_a_variable_its_opener_grants() {
        let answer = guest_getenv_path(serde_json::json!({ "env": ["PATH"] }));
        assert!(answer.contains(&format!("env={}", std::env::var("PATH").unwrap())), "{answer}");
    }

    #[test]
    fn a_guest_reads_the_value_program_open_set_for_it() {
        let answer = guest_reading_env(serde_json::json!(["ORB_GUEST_ENV_PROBE"]), serde_json::json!({ "ORB_GUEST_ENV_PROBE": "demo" }));
        assert!(answer.contains("env=demo"), "{answer}");
    }

    #[test]
    fn control_a_guest_opened_with_a_null_entry_reads_the_variable_as_unset() {
        let answer = guest_reading_env(serde_json::json!(["ORB_GUEST_ENV_PROBE"]), serde_json::json!({ "ORB_GUEST_ENV_PROBE": null }));
        assert!(answer.contains("env=unset"), "{answer}");
    }

    #[test]
    fn edge_an_opener_without_the_grant_cannot_set_a_guests_variable() {
        let answer = guest_reading_env(serde_json::json!([]), serde_json::json!({ "ORB_GUEST_ENV_PROBE": "demo" }));
        assert!(answer.starts_with("refused:") && answer.contains("ORB_GUEST_ENV_PROBE"), "{answer}");
    }

    fn guest_dispatch_emits(keyed: bool) -> String {
        guest_dispatch_emits_held(keyed, false)
    }

    /// `dispatch_keyed`: the opener's `program/dispatch` carries a `key` of its own, and the run is held as `orb run`
    /// holds it before the answer is read (G-ORB-638).
    fn guest_dispatch_emits_held(keyed: bool, dispatch_keyed: bool) -> String {
        let ask_options = if keyed {
            serde_json::json!({ "key": "probe", "emit": { "success": "GOT", "failure": "GOT" } })
        } else {
            serde_json::json!({ "emit": { "success": "GOT", "failure": "GOT" } })
        };
        let guest = serde_json::json!({
            "name": "BindGuest", "typeContractVersion": 1,
            "osGrants": { "env": ["ORB_GUEST_ENV_PROBE"] },
            "orbitals": [{
                "name": "Binds",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Binder", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "PRESENT", "name": "Present" }, { "key": "GOT", "name": "Got", "payloadSchema": [{ "name": "value", "type": "object", "properties": [{ "name": "value", "type": "string" }] }] }, { "key": "BOUND", "name": "Bound" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "ready" }]] },
                            { "from": "idle", "to": "idle", "event": "PRESENT", "effects": [["os/getenv", "ORB_GUEST_ENV_PROBE", ask_options]] },
                            { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "BOUND", {}]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Binder" }] }]
            }]
        });
        let dispatch_options = if dispatch_keyed {
            serde_json::json!({ "guest": "@payload.value.guest", "key": "ask-guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } })
        } else {
            serde_json::json!({ "guest": "@payload.value.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } })
        };
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "env": ["ORB_GUEST_ENV_PROBE"] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "ANSWERED", "name": "Answered", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live", "env": { "ORB_GUEST_ENV_PROBE": "demo" } }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["program/dispatch", "PRESENT", {}, dispatch_options]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value.emitted"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        if dispatch_keyed {
            assert_eq!(super::super::run::hold(&runtime, &super::super::run::Stop::default()), super::super::run::RunEnd::Idle);
        }
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        entity["answer"].as_str().unwrap_or_default().to_string()
    }

    /// A `persist` on a store-bound entity whose driver answers after a deferred file read. `reply` is the payload the
    /// driver's `ROWS_WRITTEN` carries; its declared contract takes `outcomes` as a list. What the asker heard, or
    /// `None` when its dispatch had not ended after ten seconds.
    fn deferred_driver_write(label: &str, reply: serde_json::Value) -> Option<String> {
        deferred_driver_write_heard_as(label, reply, serde_json::json!([]))
    }

    /// [`deferred_driver_write`] where the asker declares `saved` as the payload contract of its success event.
    fn deferred_driver_write_heard_as(label: &str, reply: serde_json::Value, saved: serde_json::Value) -> Option<String> {
        let dir = std::env::temp_dir().join(format!("orb-driver-reply-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("k.txt"), "k").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let file = dir.join("k.txt");
        let program: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "DriverReply", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": format!("{}/**", dir.to_str().unwrap()), "modes": ["read"] }] },
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "auxiliaryEntities": [{ "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "tickets", "store": "Rows", "fields": [{ "name": "id", "type": "string" }] }],
                "traits": [{ "name": "Desk", "linkedEntity": "Box", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "SAVE", "name": "Save" }, { "key": "SAVED", "name": "Saved", "payloadSchema": saved }, { "key": "SAVE_FAILED", "name": "SaveFailed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Ticket", { "id": "t1" }, { "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "SAVED", "effects": [["set", "@entity.answer", "saved"]] },
                        { "from": "idle", "to": "idle", "event": "SAVE_FAILED", "effects": [["set", "@entity.answer", "failed"]] }
                    ] } }]
            }, {
                "name": "Rows", "pages": [],
                "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                    "emits": [{ "event": "ROWS_WRITTEN", "payloadSchema": [{ "name": "key", "type": "string", "required": true }, { "name": "outcomes", "type": "array", "required": true, "items": { "type": "object" } }] }],
                    "stateMachine": {
                        "states": [{ "name": "ready", "isInitial": true }],
                        "events": [{ "key": "ROWS_WRITE", "name": "ROWS_WRITE" }, { "key": "FILE_READ", "name": "FILE_READ" }],
                        "transitions": [
                            { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "effects": [["os/read-file", file.to_str().unwrap(), { "key": "@payload.key", "emit": { "success": "FILE_READ", "failure": "FILE_READ" } }]] },
                            { "from": "ready", "to": "ready", "event": "FILE_READ", "effects": [["emit", "ROWS_WRITTEN", reply]] }
                        ] } }]
            }]
        }))
        .unwrap();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(program).unwrap();
        let (done, ended) = std::sync::mpsc::channel();
        let asker = runtime.clone();
        std::thread::spawn(move || {
            mount_session(&asker, "tab-d");
            let _ = asker.dispatch(Some("tab-d"), "Desk", "default", "SAVE", serde_json::from_value(serde_json::json!({})).unwrap());
            let entity = serde_json::to_value(&asker.kernel.host_turn(Some("tab-d")).snapshot_trait("Desk", Some("default")).entity).unwrap();
            let _ = done.send(entity["answer"].as_str().unwrap_or_default().to_string());
        });
        ended.recv_timeout(std::time::Duration::from_secs(10)).ok()
    }

    // G-CROSS-581
    #[test]
    fn a_store_drivers_deferred_reply_that_breaks_its_contract_fails_the_asking_persist() {
        let broken = deferred_driver_write("broken", serde_json::json!({ "key": "@payload.key", "outcomes": "not a list" }));
        assert_eq!(broken.as_deref(), Some("failed"), "the persist ends on its failure route, it does not wait forever");
    }

    #[test]
    fn a_store_drivers_deferred_outcome_that_is_no_write_outcome_or_misfits_its_entity_fails_the_persist() {
        let bogus = deferred_driver_write("bogus", serde_json::json!({ "key": "@payload.key", "outcomes": [{ "kind": "bogus" }] }));
        assert_eq!(bogus.as_deref(), Some("failed"), "an outcome that is no RowWriteOutcome");
        let misfit = deferred_driver_write("misfit", serde_json::json!({ "key": "@payload.key", "outcomes": [{ "kind": "created", "row": { "id": 7 } }] }));
        assert_eq!(misfit.as_deref(), Some("failed"), "a written row that does not fit its entity");
        let none = deferred_driver_write("none", serde_json::json!({ "key": "another-ask", "outcomes": [] }));
        assert_eq!(none.as_deref(), Some("failed"), "edge: the driver's work settles with no reply to this ask");
    }

    #[test]
    fn control_a_store_drivers_deferred_reply_that_fits_its_contract_completes_the_persist() {
        let fits = deferred_driver_write("fits", serde_json::json!({ "key": "@payload.key", "outcomes": [{ "kind": "created", "row": { "id": "t1" } }] }));
        assert_eq!(fits.as_deref(), Some("saved"));
    }

    fn guest_signed_in_access(verify: &str) -> String {
        let dir = std::env::temp_dir().join(format!("orb-guest-sign-{verify}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keys.txt"), "k").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let keys = dir.join("keys.txt");
        let fs_grant = serde_json::json!([{ "glob": format!("{}/**", dir.to_str().unwrap()), "modes": ["read"] }]);
        let header = orbital_core::codec::base64url_encode(br#"{"alg":"none","typ":"JWT"}"#);
        let claims = serde_json::json!({ "iss": "unsigned-issuer@example.com", "aud": "test", "sub": "u1", "exp": 4_000_000_000u64 });
        let token = format!("{header}.{}.", orbital_core::codec::base64url_encode(claims.to_string().as_bytes()));
        let sign_in = serde_json::json!(["let", [["v", ["jws/verify", "@entity.token", [], { "issuer": "unsigned-issuer@example.com", "audience": "test", "allowUnsigned": true }]]], ["identity/sign-in", "@v"]]);
        let presented = match verify {
            "keyed" => serde_json::json!([["set", "@entity.token", "@payload.token"], ["os/getenv", "ORB_GUEST_ENV_PROBE", { "key": "verify", "emit": { "success": "VERIFIED", "failure": "VERIFIED" } }]]),
            "late" | "store-late" | "deferred-store-late" => serde_json::json!([["set", "@entity.token", "@payload.token"], ["os/read-file", keys.to_str().unwrap(), { "key": "verify", "emit": { "success": "VERIFIED", "failure": "VERIFIED" } }]]),
            _ => serde_json::json!([["set", "@entity.token", "@payload.token"], sign_in.clone()]),
        };
        let stored = verify.contains("store");
        let driver = if verify.starts_with("deferred") {
            serde_json::json!([
                { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["os/read-file", keys.to_str().unwrap(), { "key": "@payload.key", "emit": { "success": "FILE_READ", "failure": "FILE_READ" } }]] },
                { "from": "ready", "to": "ready", "event": "FILE_READ", "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "u1" } }]] }
            ])
        } else {
            serde_json::json!([
                { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "u1" } }]] }
            ])
        };
        let principal = if stored {
            serde_json::json!({ "name": "Principal", "identity": true, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "principals", "store": "Rows", "fields": [{ "name": "id", "type": "string" }] })
        } else {
            serde_json::json!({ "name": "Principal", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] })
        };
        let mut guest = serde_json::json!({
            "name": "GatedGuest", "typeContractVersion": 1,
            "site": { "signIn": "/" },
            "osGrants": { "env": ["ORB_GUEST_ENV_PROBE"], "fs": fs_grant.clone() },
            "orbitals": [{
                "name": "Gated",
                "entity": principal,
                "traits": [
                    { "name": "Home", "linkedEntity": "Principal", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "home" }]] }] } },
                    { "name": "Me", "linkedEntity": "Principal", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "me" }]] }] } }
                ],
                "pages": [
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Home" }] },
                    { "name": "Me", "path": "/me", "access": "authenticated", "traits": [{ "ref": "Me" }] }
                ]
            }, {
                "name": "Signing",
                "entity": { "name": "SignBox", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "token", "type": "string" }] },
                "traits": [{
                    "name": "Signer", "linkedEntity": "SignBox",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PRESENTED", "name": "Presented", "payloadSchema": [{ "name": "token", "type": "string", "required": true }] }, { "key": "VERIFIED", "name": "Verified" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "PRESENTED", "effects": presented },
                            { "from": "idle", "to": "idle", "event": "VERIFIED", "effects": [sign_in] }
                        ]
                    }
                }],
                "pages": [{ "name": "SignerBg", "path": "", "protocol": "boot", "traits": [{ "ref": "Signer" }] }]
            }]
        });
        if stored {
            guest["orbitals"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Rows", "pages": [],
                "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror", "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "FILE_READ", "name": "FILE_READ" }],
                    "emits": [{ "event": "ROW_FOUND" }],
                    "transitions": driver } }] }));
        }
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "env": ["ORB_GUEST_ENV_PROBE"], "fs": fs_grant },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "NAV", "name": "Nav" }, { "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }, { "name": "token", "type": "string", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "ANSWERED", "name": "Answered", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "NAVIGATED", "name": "Navigated", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["set", "@entity.answer", "@payload.token"], ["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live", "env": { "ORB_GUEST_ENV_PROBE": "demo" } }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], ["program/dispatch", "Signer.PRESENTED", { "token": "@entity.answer" }, { "guest": "@payload.value.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "NAV", "effects": [["program/navigate", { "guest": "@entity.guest", "route": "/me", "remount": true }, { "emit": { "success": "NAVIGATED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "NAVIGATED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value.access"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-o");
        runtime.dispatch(Some("tab-o"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest, "token": token })).unwrap()).unwrap();
        let handle = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-o")).snapshot_trait("Opener", Some("default")).entity).unwrap()["guest"].as_str().unwrap_or_default().to_string();
        for _ in 0..25 {
            let _ = runtime.kernel.guest_live_pass(&handle);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        runtime.dispatch(Some("tab-o"), "Opener", "default", "NAV", serde_json::from_value(serde_json::json!({})).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-o")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        entity["answer"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a_guest_signed_in_from_a_completion_is_admitted_to_its_authenticated_page() {
        let answer = guest_signed_in_access("keyed");
        assert!(answer.contains("admitted") && answer.contains("u1"), "a sign-in run after a keyed ask completes binds the guest's viewer: {answer}");
    }

    #[test]
    fn a_guest_signed_in_from_a_completion_relayed_on_a_live_pass_is_admitted_to_its_authenticated_page() {
        let answer = guest_signed_in_access("late");
        assert!(answer.contains("admitted") && answer.contains("u1"), "a sign-in run on a later live pass binds the guest's viewer, not a viewerless session: {answer}");
    }

    #[test]
    fn a_guest_signed_in_against_a_store_driven_identity_row_is_admitted_to_its_authenticated_page() {
        let answer = guest_signed_in_access("store");
        assert!(answer.contains("admitted") && answer.contains("u1"), "a sign-in that reads its identity row through the store driver binds the guest's viewer: {answer}");
    }

    #[test]
    fn a_guest_signed_in_on_a_live_pass_against_a_store_driven_identity_row_is_admitted() {
        let answer = guest_signed_in_access("store-late");
        assert!(answer.contains("admitted") && answer.contains("u1"), "{answer}");
    }

    #[test]
    fn a_guest_signed_in_against_an_identity_row_its_driver_answers_later_is_admitted() {
        let answer = guest_signed_in_access("deferred-store");
        assert!(answer.contains("admitted") && answer.contains("u1"), "a sign-in parked on the driver's deferred reply binds the guest's viewer when it resumes: {answer}");
    }

    #[test]
    fn a_guest_signed_in_on_a_live_pass_against_an_identity_row_its_driver_answers_later_is_admitted() {
        let answer = guest_signed_in_access("deferred-store-late");
        assert!(answer.contains("admitted") && answer.contains("u1"), "{answer}");
    }

    #[test]
    fn control_a_guest_signed_in_directly_is_admitted_to_its_authenticated_page() {
        let answer = guest_signed_in_access("direct");
        assert!(answer.contains("admitted") && answer.contains("u1"), "{answer}");
    }

    fn guest_late_emits(deferred: bool) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("orb-guest-late-{deferred}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token.txt");
        std::fs::write(&file, "t").unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let file = dir.join("token.txt");
        let read = if deferred {
            serde_json::json!(["os/read-file", file.to_str().unwrap(), { "key": "late", "emit": { "success": "DONE", "failure": "DONE" } }])
        } else {
            serde_json::json!(["emit", "DONE", {}])
        };
        let guest = serde_json::json!({
            "name": "LateGuest", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": format!("{}/**", dir.to_str().unwrap()), "modes": ["read"] }] },
            "orbitals": [{
                "name": "Lates",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Late", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "PRESENT", "name": "Present" }, { "key": "DONE", "name": "Done" }, { "key": "BOUND", "name": "Bound" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "ready" }]] },
                            { "from": "idle", "to": "idle", "event": "PRESENT", "effects": [read] },
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "BOUND", {}]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Late" }] }]
            }]
        });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "fs": [{ "glob": format!("{}/**", dir.to_str().unwrap()), "modes": ["read"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "ANSWERED", "name": "Answered", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], ["program/dispatch", "PRESENT", {}, { "guest": "@payload.value.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        let handle = entity["guest"].as_str().unwrap_or_default().to_string();
        let mut seen = Vec::new();
        for _ in 0..100 {
            if let Ok(orbital_core::runtime::kernel::GuestTicks::Painted(answer)) = runtime.kernel.guest_live_pass(&handle) {
                let answer = serde_json::to_value(&answer).unwrap();
                for emitted in answer["emitted"].as_array().cloned().unwrap_or_default() {
                    seen.push(emitted["event"].as_str().unwrap_or_default().to_string());
                }
            }
            if seen.iter().any(|e| e == "BOUND") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        seen
    }

    struct PortEcho;

    impl orbital_core::effects::executor::SubstrateHandler for PortEcho {
        fn run(&self, op: &str, _args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
            Ok(Value::string(format!("ran {op}")))
        }
    }

    /// What a guest's `program/read` did, as the opener's dispatch into it reports: the events the guest emitted, or
    /// `OPEN_REFUSED` when `program/open` failed. `held` is whether the opener holds `guest: [program]`, `asked`
    /// whether its `program/open` asks for the port.
    fn guest_program_port(held: bool, asked: bool) -> Vec<String> {
        let guest = serde_json::json!({
            "name": "PortGuest", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Ports",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Port", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "ASK", "name": "Ask" }, { "key": "GOT", "name": "Got" }, { "key": "REFUSED", "name": "Refused" }, { "key": "HAD_PORT", "name": "Had" }, { "key": "NO_PORT", "name": "No" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "ready" }]] },
                            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/read", "app x [ version: \"1.0.0\" ]", {}, { "emit": { "success": "GOT", "failure": "REFUSED" } }]] },
                            { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "HAD_PORT", {}]] },
                            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["emit", "NO_PORT", {}]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Port" }] }]
            }]
        });
        let config = HostConfig { substrate: Some(SubstratePort(Arc::new(PortEcho))), ..HostConfig::default() };
        let runtime = Host::with_config(Arc::new(DriverAdapter::memory()), config).shared();
        let kinds = if held { serde_json::json!(["spawn", "program"]) } else { serde_json::json!(["spawn"]) };
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "object", "properties": { "emitted": { "type": "array", "items": { "type": "object", "properties": { "event": { "type": "string" } } } } } }, { "name": "refused", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": kinds }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "ANSWERED", "name": "Answered", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "integrations": "live", "grants": {}, "program": asked }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["program/dispatch", "ASK", {}, { "guest": "@payload.value.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.seen", "@payload.value"]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.refused", "@payload.error"]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-t")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        if entity["refused"].as_str().is_some_and(|text| !text.is_empty()) {
            return vec!["OPEN_REFUSED".to_string(), entity["refused"].as_str().unwrap_or_default().to_string()];
        }
        entity["seen"]["emitted"].as_array().cloned().unwrap_or_default().iter().map(|e| e["event"].as_str().unwrap_or_default().to_string()).collect()
    }

    #[test]
    fn g_orbital_shell_rust_037_a_guest_reads_a_program_only_with_the_program_grant_asked_and_held() {
        let granted = guest_program_port(true, true);
        assert!(granted.iter().any(|e| e == "HAD_PORT"), "held and asked: the guest's program/read is answered by the opener's port: {granted:?}");
        let unasked = guest_program_port(true, false);
        assert!(unasked.iter().any(|e| e == "NO_PORT"), "control: held but not asked, the guest has no program port: {unasked:?}");
        let unheld = guest_program_port(false, true);
        assert_eq!(unheld.first().map(String::as_str), Some("OPEN_REFUSED"), "asked without the grant: program/open refuses: {unheld:?}");
        assert!(unheld.get(1).is_some_and(|reason| reason.contains("program")), "the refusal names the grant: {unheld:?}");
    }

    #[test]
    fn a_guests_late_completion_emits_reach_the_opener_on_its_live_pass() {
        let seen = guest_late_emits(true);
        assert!(seen.iter().any(|e| e == "BOUND"), "the BOUND a deferred completion emitted arrives on the guest's live pass: {seen:?}");
    }

    #[test]
    fn control_what_a_guest_dispatch_already_answered_is_not_relayed_again() {
        let seen = guest_late_emits(false);
        assert!(!seen.iter().any(|e| e == "BOUND"), "a BOUND emitted inside the dispatch was answered there, not on the live pass: {seen:?}");
    }

    fn guest_said(arguments: serde_json::Value) -> String {
        let guest = serde_json::json!({
            "name": "SayGuest", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Says",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Sayer", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "SAY", "name": "Say", "payloadSchema": [{ "name": "word", "type": "string", "required": true }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "ready" }]] },
                            { "from": "idle", "to": "idle", "event": "SAY", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "said ", "@payload.word"] }]] }
                        ]
                    }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Sayer" }] }]
            }]
        });
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "ANSWERED", "name": "Answered", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["program/dispatch", "Sayer.SAY", arguments, { "guest": "@payload.value.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value.rendered"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-t")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        entity["answer"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a_guest_dispatch_takes_its_payload_as_json_text() {
        let answer = guest_said(serde_json::json!("{\"word\":\"hi\"}"));
        assert!(answer.contains("said hi"), "{answer}");
    }

    #[test]
    fn control_a_guest_dispatch_takes_its_payload_as_an_object() {
        let answer = guest_said(serde_json::json!({ "word": "hi" }));
        assert!(answer.contains("said hi"), "{answer}");
    }

    #[test]
    fn edge_a_guest_dispatch_refuses_text_that_is_not_a_json_object() {
        let answer = guest_said(serde_json::json!("[1, 2]"));
        assert!(answer.starts_with("refused:") && answer.contains("JSON object"), "{answer}");
    }

    #[test]
    fn a_guest_dispatch_answers_what_its_keyed_completions_emit() {
        let answer = guest_dispatch_emits(true);
        assert!(answer.contains("BOUND"), "the guest's BOUND, emitted once its keyed ask completes, is in the dispatch answer: {answer}");
    }

    #[test]
    fn a_held_run_waits_for_a_keyed_guest_dispatch_to_complete() {
        let answer = guest_dispatch_emits_held(true, true);
        assert!(answer.contains("BOUND"), "the keyed dispatch's completion lands before the run ends: {answer:?}");
        let unkeyed_ask = guest_dispatch_emits_held(false, true);
        assert!(unkeyed_ask.contains("BOUND"), "edge: a keyed dispatch of an event whose ask is unkeyed: {unkeyed_ask:?}");
    }

    #[test]
    fn control_a_guest_dispatch_answers_what_an_unkeyed_ask_emits() {
        let answer = guest_dispatch_emits(false);
        assert!(answer.contains("BOUND"), "{answer}");
    }

    fn guest_root_with_file(label: &str) -> String {
        let root = std::env::temp_dir().join(format!("orb-guest-root-{label}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("data/x.txt"), "x").unwrap();
        std::fs::canonicalize(root).unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn a_live_guest_of_an_opener_holding_guest_declared_keeps_its_declared_grants_in_its_own_working_directory() {
        let root = guest_root_with_file("live");
        let answer = open_file_reading_guest(
            serde_json::json!(["spawn", "declared"]),
            serde_json::json!([{ "glob": format!("{root}/**"), "modes": ["read", "write", "create", "remove"] }]),
            serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "cwd": root }),
        );
        assert!(answer.contains("read ok"), "the guest reads data/x.txt under its own working directory: {answer}");
    }

    #[test]
    fn control_a_mocked_guest_stays_narrowed_even_when_the_opener_holds_guest_declared() {
        let answer = open_file_reading_guest(serde_json::json!(["spawn", "declared"]), serde_json::json!([]), serde_json::json!({ "route": "/", "declared": true, "integrations": "mock" }));
        assert!(answer.contains("read failed"), "mock mode narrows the declared fs grant away: {answer}");
    }

    #[test]
    fn control_a_live_guest_without_the_guest_declared_grant_stays_narrowed() {
        let answer = open_file_reading_guest(serde_json::json!(["spawn"]), serde_json::json!([]), serde_json::json!({ "route": "/", "declared": true, "integrations": "live" }));
        assert!(answer.contains("read failed"), "without the explicit grant the 11-07 narrowing still applies: {answer}");
    }

    #[test]
    fn edge_a_guest_working_directory_the_opener_cannot_reach_refuses_the_open() {
        let root = guest_root_with_file("unreachable");
        let answer = open_file_reading_guest(serde_json::json!(["spawn", "declared"]), serde_json::json!([]), serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "cwd": root }));
        assert!(answer.starts_with("refused:") && answer.contains("does not hold"), "{answer}");
    }

    #[test]
    fn edge_a_mocked_guest_takes_no_working_directory() {
        let root = guest_root_with_file("mock");
        let answer = open_file_reading_guest(
            serde_json::json!(["spawn", "declared"]),
            serde_json::json!([{ "glob": format!("{root}/**"), "modes": ["read", "write", "create", "remove"] }]),
            serde_json::json!({ "route": "/", "declared": true, "integrations": "mock", "cwd": root }),
        );
        assert!(answer.starts_with("refused:") && answer.contains("`cwd`"), "{answer}");
    }

    /// Opens a guest declaring env `PATH` and `ORB_SURELY_UNSET`, then answers `program/inputs { guest, environment }`.
    fn guest_environment(kernel_kinds: serde_json::Value, environment: serde_json::Value) -> serde_json::Value {
        let guest = serde_json::json!({
            "name": "EnvGuest", "typeContractVersion": 1,
            "osGrants": { "env": ["PATH", "ORB_SURELY_UNSET"], "net": [{ "target": "api.example.com:443", "kinds": ["tcp"] }] },
            "orbitals": [{
                "name": "Envs",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Shown", "linkedEntity": "Doc", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "up" }]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }] }]
            }]
        });
        guest_read(guest, kernel_kinds, serde_json::json!({ "environment": environment }))
    }

    /// A guest whose traits name the credentials `PATH` (held in the process environment) and `ORB_SURELY_UNSET`, and whose
    /// `INIT` asks for a file its grants do not cover.
    fn guest_with_secrets_and_a_refused_read() -> serde_json::Value {
        serde_json::json!({
            "name": "SecretGuest", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": "/orb-granted-elsewhere/**", "modes": ["read"] }] },
            "orbitals": [{
                "name": "Secrets",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Shown", "linkedEntity": "Doc", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "A", "name": "A" }, { "key": "B", "name": "B" }, { "key": "READ_DONE", "name": "Done" }, { "key": "READ_FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "kind", "type": "string" }] }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["os/read-file", "/orb-never-granted/a.txt", { "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "A", "effects": [["credential-status", { "credential": "PATH", "scope": "app" }, { "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "B", "effects": [["credential-status", { "credential": "ORB_SURELY_UNSET", "scope": "app" }, { "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "READ_DONE" },
                        { "from": "idle", "to": "idle", "event": "READ_FAILED" }
                    ]
                } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }] }]
            }]
        })
    }

    /// Opens `guest` live under an opener holding `kernel: { guest: kernel_kinds }`, then answers `program/inputs { guest, ..read }`.
    fn guest_read(guest: serde_json::Value, kernel_kinds: serde_json::Value, read: serde_json::Value) -> serde_json::Value {
        let env = serde_json::json!(["PATH", "ORB_SURELY_UNSET"]);
        let open = serde_json::json!({ "route": "/", "declared": true, "integrations": "live", "grants": { "env": env.clone() } });
        guest_read_opened(guest, kernel_kinds, env, open, read)
    }

    /// [`guest_read`] under an opener holding the env grant `held`, opening with `open`.
    fn guest_read_opened(guest: serde_json::Value, kernel_kinds: serde_json::Value, held: serde_json::Value, open: serde_json::Value, read: serde_json::Value) -> serde_json::Value {
        let mut ask = read;
        ask["guest"] = serde_json::json!("@entity.guest");
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }, { "name": "answer", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": kernel_kinds }], "env": held },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened" }, { "key": "FAILED", "name": "Failed" }, { "key": "INSPECT", "name": "Inspect" }, { "key": "SEEN", "name": "Seen" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", open, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                            { "from": "idle", "to": "idle", "event": "INSPECT", "effects": [["program/inputs", ask, { "emit": { "success": "SEEN", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["set", "@entity.answer", ["json/stringify", "@payload.value"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.answer", ["str/concat", "refused: ", "@payload.error"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        runtime.dispatch(Some("tab-t"), "Opener", "default", "INSPECT", serde_json::from_value(serde_json::json!({})).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-t")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        let answer = entity["answer"].as_str().unwrap_or_default();
        serde_json::from_str(answer).unwrap_or(serde_json::Value::String(answer.to_string()))
    }

    /// A program whose `Ticket` rows a driver answers after a keyed `os/read-file` settles in a later dispatch: with `replies`
    /// the deferred success replies, without it the driver stays silent.
    fn deferred_store_driver(replies: bool) -> orbital_core::OrbitalSchema {
        let settled: serde_json::Value = if replies {
            serde_json::json!([["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]])
        } else {
            serde_json::json!([])
        };
        serde_json::from_value(serde_json::json!({
            "name": "deferred-store", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": "/etc/hosts", "modes": ["read"] }] },
            "orbitals": [
                { "name": "Tickets", "pages": [],
                  "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "tickets", "store": "Rows",
                      "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                  "traits": [{ "name": "Desk", "linkedEntity": "Ticket", "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "LOOK", "name": "LOOK" }, { "key": "SEEN", "name": "SEEN" }, { "key": "UNSEEN", "name": "UNSEEN" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                          { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["set", "@entity.title", "seen"]] },
                          { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["set", "@entity.title", ["str/concat", "unseen: ", "@payload.error"]]] }
                      ] } }] },
                { "name": "Rows", "pages": [],
                  "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror", "stateMachine": {
                      "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "FILE_READ", "name": "FILE_READ" }, { "key": "FILE_FAILED", "name": "FILE_FAILED" }],
                      "emits": [{ "event": "ROW_FOUND" }],
                      "transitions": [
                          { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["os/read-file", "/etc/hosts", { "key": "@payload.key", "emit": { "success": "FILE_READ", "failure": "FILE_FAILED" } }]] },
                          { "from": "ready", "to": "ready", "event": "FILE_READ", "effects": settled },
                          { "from": "ready", "to": "ready", "event": "FILE_FAILED", "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }
                      ] } }] }
            ]
        }))
        .unwrap()
    }

    /// A program whose `Ticket` row a driver answers at once, read by id only after a keyed `os/read-file` completes:
    /// the read runs in the completion's dispatch, as identity/sign-in does after a bearer's key fetch.
    fn read_after_a_completion() -> serde_json::Value {
        serde_json::json!({
            "name": "late-read", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": "/etc/hosts", "modes": ["read"] }] },
            "orbitals": [
                { "name": "Tickets",
                  "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "tickets", "store": "Rows",
                      "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                  "traits": [{ "name": "Desk", "linkedEntity": "Ticket", "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "INIT", "name": "INIT" }, { "key": "LOOK", "name": "LOOK" }, { "key": "READY", "name": "READY" }, { "key": "SEEN", "name": "SEEN" }, { "key": "UNSEEN", "name": "UNSEEN" }, { "key": "FOUND", "name": "FOUND" }, { "key": "MISSING", "name": "MISSING" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "desk" }]] },
                          { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["os/read-file", "/etc/hosts", { "key": "late", "emit": { "success": "READY", "failure": "READY" } }]] },
                          { "from": "idle", "to": "idle", "event": "READY", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                          { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "FOUND", { "title": ["default", "@payload.data.title", "none"] }]] },
                          { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "MISSING", { "error": "@payload.error" }]] }
                      ] } }],
                  "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }] },
                { "name": "Rows", "pages": [],
                  "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror", "stateMachine": {
                      "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                      "emits": [{ "event": "ROW_FOUND" }],
                      "transitions": [
                          { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] }
                      ] } }] }
            ]
        })
    }

    #[test]
    fn a_read_in_a_completions_dispatch_reaches_the_store_driver() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(read_after_a_completion()).unwrap()).unwrap();
        runtime.tap_completions();
        runtime.dispatch(None, "Desk", "default", "LOOK", serde_json::from_value(serde_json::json!({})).unwrap()).unwrap();
        let mut events = Vec::new();
        for _ in 0..100 {
            for completion in runtime.drain_completions() {
                let response = orbital_core::EventResponse::from_process_results(&completion.outcomes.unwrap_or_default(), "Desk", &completion.event);
                events.extend(response.emitted_events.iter().map(|e| serde_json::json!({ "event": e.event, "payload": serde_json::to_value(&e.payload).unwrap_or_default() })));
            }
            if !events.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let text = serde_json::to_string(&events).unwrap();
        assert!(text.contains("from the driver"), "a served host's completion read is answered by the driver: {text}");
    }

    #[test]
    fn a_guests_read_in_a_completions_dispatch_reaches_its_store_driver() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "fs": [{ "glob": "/etc/hosts", "modes": ["read"] }] },
                "traits": [{
                    "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "ANSWERED", "name": "Answered", "payloadSchema": [{ "name": "value", "type": "object" }] }, { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "declared": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], ["program/dispatch", "LOOK", {}, { "guest": "@payload.value.guest", "emit": { "success": "ANSWERED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": read_after_a_completion() })).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        let handle = entity["guest"].as_str().unwrap_or_default().to_string();
        let mut seen = Vec::new();
        for _ in 0..100 {
            if let Ok(orbital_core::runtime::kernel::GuestTicks::Painted(answer)) = runtime.kernel.guest_live_pass(&handle) {
                seen.extend(serde_json::to_value(&answer).unwrap()["emitted"].as_array().cloned().unwrap_or_default());
            }
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let text = serde_json::to_string(&seen).unwrap();
        assert!(text.contains("from the driver"), "a live guest's completion read is answered by its driver: {text}");
    }

    /// `LOOK`'s result as the asking trait recorded it, failing rather than hanging when the dispatch never ends.
    fn look_through_a_deferred_driver(replies: bool) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
            runtime.register_schema(deferred_store_driver(replies)).unwrap();
            mount_session(&runtime, "tab-d");
            let outcome = runtime.dispatch(Some("tab-d"), "Desk", "default", "LOOK", serde_json::from_value(serde_json::json!({})).unwrap());
            let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-d")).snapshot_trait("Desk", Some("default")).entity).unwrap();
            tx.send(format!("{:?} {}", outcome.err().map(|e| e.to_string()), entity["title"])).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the dispatch parked on the driver's reply must end")
    }

    #[test]
    fn a_store_ask_parks_until_a_driver_replies_from_deferred_work() {
        let seen = look_through_a_deferred_driver(true);
        assert!(seen.contains("seen") && !seen.contains("unseen"), "{seen}");
    }

    #[test]
    fn control_a_driver_whose_deferred_work_ends_without_a_reply_fails_the_ask() {
        let seen = look_through_a_deferred_driver(false);
        assert!(seen.contains("sent no reply"), "{seen}");
    }

    #[test]
    fn a_guests_credentials_list_each_name_its_program_declares_masked_and_held_or_not() {
        let seen = guest_read(guest_with_secrets_and_a_refused_read(), serde_json::json!(["spawn", "declared"]), serde_json::json!({ "credentials": true }));
        let entries = seen["credentials"].as_array().unwrap_or_else(|| panic!("{seen}"));
        let of = |name: &str| entries.iter().find(|e| e["name"] == name).unwrap_or_else(|| panic!("{name} in {seen}"));
        assert_eq!(of("PATH")["set"], true, "{seen}");
        assert_eq!(of("ORB_SURELY_UNSET")["set"], false, "{seen}");
        assert_eq!(of("ORB_SURELY_UNSET")["tail"], "", "{seen}");
        assert!(of("PATH").get("value").is_none(), "a listing carries no value: {seen}");
    }

    #[test]
    fn a_guests_credential_value_is_revealed_only_by_name_and_only_when_declared() {
        let guest = guest_with_secrets_and_a_refused_read;
        let kinds = || serde_json::json!(["spawn", "declared"]);
        let seen = guest_read(guest(), kinds(), serde_json::json!({ "credentials": "PATH" }));
        assert_eq!(seen["credentials"]["value"], std::env::var("PATH").unwrap().as_str(), "{seen}");
        let refused = guest_read(guest(), kinds(), serde_json::json!({ "credentials": "HOME" }));
        assert!(refused.as_str().is_some_and(|text| text.starts_with("refused: ")), "{refused}");
    }

    #[test]
    fn control_an_opener_without_guest_declared_reads_no_credentials_or_denials() {
        for read in [serde_json::json!({ "credentials": true }), serde_json::json!({ "denials": true })] {
            let seen = guest_read(guest_with_secrets_and_a_refused_read(), serde_json::json!(["spawn"]), read);
            assert!(seen.as_str().is_some_and(|text| text.starts_with("refused: ")), "{seen}");
        }
    }

    #[test]
    fn a_guests_denied_operation_is_listed_even_when_its_program_handled_the_failure() {
        let seen = guest_read(guest_with_secrets_and_a_refused_read(), serde_json::json!(["spawn", "declared"]), serde_json::json!({ "denials": true }));
        let entries = seen["denials"].as_array().unwrap_or_else(|| panic!("{seen}"));
        assert_eq!(entries.len(), 1, "{seen}");
        assert!(entries[0]["message"].as_str().is_some_and(|m| m.contains("/orb-never-granted/a.txt")), "{seen}");
        assert!(entries[0]["count"].as_f64().is_some_and(|n| n >= 1.0), "{seen}");
    }

    #[test]
    fn control_a_guest_nothing_was_refused_lists_no_denials() {
        let guest = serde_json::json!({
            "name": "QuietGuest", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Quiet",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Shown", "linkedEntity": "Doc", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }] }]
            }]
        });
        let seen = guest_read(guest, serde_json::json!(["spawn", "declared"]), serde_json::json!({ "denials": true }));
        assert_eq!(seen["denials"], serde_json::json!([]), "{seen}");
    }

    #[test]
    fn a_guests_environment_lists_each_declared_name_masked_with_its_effective_grants() {
        let path = std::env::var("PATH").unwrap();
        let tail: String = path.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
        let seen = guest_environment(serde_json::json!(["spawn", "declared"]), serde_json::json!(true));
        let entries = seen["environment"].as_array().unwrap_or_else(|| panic!("{seen}"));
        let of = |name: &str| entries.iter().find(|e| e["name"] == name).cloned().unwrap_or_else(|| panic!("{name}: {seen}"));
        assert_eq!(of("PATH")["set"], true);
        assert_eq!(of("PATH")["tail"], tail.as_str());
        assert!(of("PATH").get("value").is_none(), "the list never carries a value: {seen}");
        assert_eq!(of("ORB_SURELY_UNSET")["set"], false, "edge: a declared variable the host does not have is listed unset");
        assert_eq!(seen["grants"]["net"][0]["target"], "api.example.com:443", "the grants the guest really holds: {seen}");
    }

    #[test]
    fn asking_for_one_declared_name_reveals_its_value() {
        let seen = guest_environment(serde_json::json!(["spawn", "declared"]), serde_json::json!("PATH"));
        assert_eq!(seen["environment"]["value"], std::env::var("PATH").unwrap().as_str(), "{seen}");
    }

    #[test]
    fn edge_a_name_the_guest_does_not_declare_is_refused() {
        let seen = guest_environment(serde_json::json!(["spawn", "declared"]), serde_json::json!("HOME"));
        assert!(seen.as_str().is_some_and(|e| e.starts_with("refused:") && e.contains("does not declare")), "{seen}");
    }

    #[test]
    fn control_an_opener_without_guest_declared_cannot_read_a_guests_environment() {
        let seen = guest_environment(serde_json::json!(["spawn"]), serde_json::json!(true));
        assert!(seen.as_str().is_some_and(|e| e.starts_with("refused:") && e.contains("guest") && e.contains("declared")), "{seen}");
    }

    #[test]
    fn a_guest_host_with_mocked_integrations_holds_no_credential_the_process_environment_names() {
        use orbital_core::runtime::secret_source::SecretSource;
        let mocked = Host::new(Arc::new(DriverAdapter::memory())).holding_no_credentials();
        assert_eq!(mocked.credentials().secret_of("PATH", None).ok().flatten(), None);
        let live = Host::new(Arc::new(DriverAdapter::memory()));
        live.register_schema(serde_json::from_value(guest_with_secrets_and_a_refused_read()).unwrap()).unwrap();
        assert!(
            live.credentials().secret_of("PATH", None).ok().flatten().is_some(),
            "control: a live guest host is handed the names its program declares"
        );
    }

    #[test]
    fn a_hosted_guest_streams_the_paints_its_page_traits_client_ticks_make() {
        let items = guest_tick_items(ticking_guest_program(), std::time::Duration::from_millis(400));
        assert!(items.len() >= 2, "the guest's [client] tick fires on the guest's own clock and each pass that moved arrives (EXEC-ENDPOINT-3a, EXEC-DIST-14): {items:?}");
        assert!(items.iter().any(|i| i.contains("shown 2")), "each paint carries the ticked count: {items:?}");
        assert!(items.iter().all(|i| !i.contains("hidden")), "control: a [client] trait on a page the guest does not show never ticks (EXEC-TICK-6): {items:?}");
        assert!(items.iter().all(|i| i != "[]"), "edge: a pass whose ticks painted nothing (ShownSilent, every 5 ms) is no item: {items:?}");
        assert!(items.len() < 40, "edge: items come at the painting tick's pace (20 ms), not the silent one's: {}", items.len());
    }

    /// A guest whose page lists only `Shell`, which embeds `Clock` (`@trait.Clock`); `Clock` is a `[client]` trait ticking every 20 ms.
    fn embedded_ticking_guest_program() -> serde_json::Value {
        serde_json::json!({ "name": "EmbeddedTicker", "typeContractVersion": 1, "orbitals": [{
            "name": "ShellOrbital",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [
                { "name": "Shell", "linkedEntity": "Count", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Clock"] }]] }] } },
                { "name": "Clock", "linkedEntity": "Count", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "clock ", "@entity.n"] }]] }] },
                  "ticks": [{ "name": "beat", "interval": 20, "effects": [["set", "@entity.n", ["+", "@entity.n", 1]], ["render-ui", "main", { "type": "typography", "content": ["str/concat", "clock ", "@entity.n"] }]] }] }
            ],
            "pages": [{ "name": "ShellPage", "path": "/", "traits": [{ "ref": "Shell" }] }]
        }] })
    }

    #[test]
    fn a_hosted_guest_ticks_a_client_trait_its_page_trait_embeds() {
        let items = guest_tick_items(embedded_ticking_guest_program(), std::time::Duration::from_millis(400));
        assert!(items.iter().any(|i| i.contains("clock 2")), "a trait the page embeds paints on the page, so its [client] tick runs on the guest's clock (EXEC-TICK-6): {items:?}");
    }

    /// As [`embedded_ticking_guest_program`], but `Clock`'s tick paints nothing: it emits `STEPPED`, which `Shell` hears and paints,
    /// the shape of `std-learn-transport` (the clock) under a sim trait (the painter).
    fn embedded_emitting_clock_guest_program() -> serde_json::Value {
        serde_json::json!({ "name": "EmbeddedClock", "typeContractVersion": 1, "orbitals": [{
            "name": "ShellOrbital",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [
                { "name": "Shell", "linkedEntity": "Count", "dispatch": "client",
                  "listens": [{ "event": "STEPPED", "triggers": "STEP", "source": { "kind": "trait", "trait": "Clock" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }, { "key": "STEP", "name": "Step" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Clock"] }]] },
                        { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.n", ["+", "@entity.n", 1]], ["render-ui", "main", { "type": "stack", "children": [{ "type": "typography", "content": ["str/concat", "steps ", "@entity.n"] }, "@trait.Clock"] }]] }] } },
                { "name": "Clock", "linkedEntity": "Count", "dispatch": "client",
                  "emits": [{ "event": "STEPPED" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "clock" }]] }] },
                  "ticks": [{ "name": "beat", "interval": 20, "effects": [["emit", "STEPPED", {}]] }] }
            ],
            "pages": [{ "name": "ShellPage", "path": "/", "traits": [{ "ref": "Shell" }] }]
        }] })
    }

    /// A guest whose `[client]` Clock ticks `WORK { key: "a" }` to `Line`, a keyed trait on the guest's boot page (a row a
    /// scheduler owns, EXEC-CONC-10); each step of the row emits `DONE` back, which the page trait `Shell` paints.
    fn clock_feeding_a_row_guest_program() -> serde_json::Value {
        serde_json::json!({ "name": "ClockRow", "typeContractVersion": 1, "orbitals": [{
            "name": "ShellOrbital",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [
                { "name": "Shell", "linkedEntity": "Count", "dispatch": "client",
                  "listens": [{ "event": "DONE", "triggers": "SHOW", "source": { "kind": "orbital", "orbital": "LineOrbital", "trait": "Line" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }, { "key": "SHOW", "name": "Show", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Clock"] }]] },
                        { "from": "idle", "to": "idle", "event": "SHOW", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "row ", "@payload.n"] }]] }] } },
                { "name": "Clock", "linkedEntity": "Count", "dispatch": "client",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "clock" }]] }] },
                  "ticks": [{ "name": "beat", "interval": 20, "effects": [["emit", "WORK", { "key": "a" }]] }] }
            ],
            "pages": [{ "name": "ShellPage", "path": "/", "traits": [{ "ref": "Shell" }] }]
        }, {
            "name": "LineOrbital",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{ "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "ShellOrbital", "trait": "Clock" } }],
                "emits": [{ "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "WORK", "name": "Work", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.n", ["+", "@entity.n", 1]], ["emit", "DONE", { "n": "@entity.n" }]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
        }] })
    }

    #[test]
    fn a_hosted_guests_client_tick_steps_a_row_its_scheduler_owns_and_paints_what_the_row_answers() {
        let items = guest_tick_items(clock_feeding_a_row_guest_program(), std::time::Duration::from_millis(400));
        assert!(items.iter().any(|i| i.contains("row 2")), "the [client] tick's delivery to the keyed row steps it on its owner (EXEC-CONC-10) and the row's DONE comes back to the page trait in the same pass: {items:?}");
        let counts: Vec<i64> = items.iter().flat_map(|i| i.match_indices("row ").map(move |(at, _)| i[at + 4..].chars().take_while(char::is_ascii_digit).collect::<String>())).filter_map(|n| n.parse().ok()).collect();
        assert!(counts.windows(2).all(|w| w[0] < w[1]), "edge: each pass steps the one row once, in order, so the painted counts only rise: {counts:?}");
    }

    #[test]
    fn a_hosted_guest_paints_what_an_embedded_clock_tick_emits_to_its_page_trait() {
        let items = guest_tick_items(embedded_emitting_clock_guest_program(), std::time::Duration::from_millis(400));
        assert!(items.iter().any(|i| i.contains("steps 2")), "the embedded clock's tick emits, the page trait hears it and repaints, and the pass carries that paint: {items:?}");
    }

    /// [`embedded_emitting_clock_guest_program`] with the clock paused: its tick is guarded on `running`, which only
    /// `Clock.RUN` sets, the shape of `std-learn-transport`'s Play.
    fn paused_clock_guest_program() -> serde_json::Value {
        let mut program = embedded_emitting_clock_guest_program();
        let orbital = &mut program["orbitals"][0];
        orbital["entity"]["fields"].as_array_mut().unwrap().push(serde_json::json!({ "name": "running", "type": "boolean", "default": false }));
        let clock = &mut orbital["traits"][1];
        clock["ticks"][0]["guard"] = serde_json::json!(["==", "@entity.running", true]);
        clock["stateMachine"]["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "RUN", "name": "Run" }));
        clock["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "RUN", "effects": [["set", "@entity.running", true], ["render-ui", "main", { "type": "typography", "content": "clock running" }]] }));
        program
    }

    #[test]
    fn a_hosted_guest_runs_an_embedded_clock_that_a_dispatched_input_starts() {
        let items = guest_tick_items_after(paused_clock_guest_program(), Some("Clock.RUN"), std::time::Duration::from_millis(400));
        assert!(items.iter().any(|i| i.contains("steps 2")), "the input sets running, the guarded tick then fires and the page trait repaints each step: {items:?}");
    }

    #[test]
    fn control_a_hosted_guest_never_ticks_an_embedded_clock_nothing_started() {
        let items = guest_tick_items_after(paused_clock_guest_program(), None, std::time::Duration::from_millis(300));
        assert!(items.iter().all(|i| !i.contains("steps")), "control: the guard holds the clock while running is false: {items:?}");
    }

    /// Opens a guest whose `[client]` Clock asks `audio/clock` at INIT, reads that ask from the open's `hostAsks`, then
    /// returns `form` (`{ answer }` or `{ refuse }`) with `program/dispatch { ask, .. } { guest }`: answers the ask text and
    /// what the guest painted in answer.
    fn guest_ask_returned(form: serde_json::Value) -> (String, String) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let guest = serde_json::json!({ "name": "AskingGuest", "typeContractVersion": 1, "orbitals": [{
            "name": "ClockOrbital",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Clock", "linkedEntity": "Count", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "CLOCK", "name": "Clock" }, { "key": "CLOCK_FAILED", "name": "Clock failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["audio/clock", { "emit": { "success": "CLOCK", "failure": "CLOCK_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "CLOCK", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "audio ", "@payload.audio"] }]] },
                        { "from": "idle", "to": "idle", "event": "CLOCK_FAILED", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "failed ", "@payload.kind"] }]] }] } }],
            "pages": [{ "name": "ClockPage", "path": "/", "traits": [{ "ref": "Clock" }] }]
        }] });
        let mut returned = serde_json::json!({ "ask": "@entity.ask" });
        for (k, v) in form.as_object().unwrap() {
            returned[k] = serde_json::json!(format!("@payload.{k}"));
            let _ = v;
        }
        let opener: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Opener", "typeContractVersion": 1,
            "orbitals": [{ "name": "Opener",
                "entity": { "name": "Box", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string", "default": "" }, { "name": "ask", "type": "string", "default": "" }, { "name": "painted", "type": "string", "default": "" }, { "name": "failed", "type": "string", "default": "" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Box",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN", "name": "Open", "payloadSchema": [{ "name": "program", "type": "object", "required": true }] }, { "key": "OPENED", "name": "Opened" }, { "key": "RETURN", "name": "Return" }, { "key": "RETURNED", "name": "Returned" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "route": "/", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], ["set", "@entity.ask", ["object/get", ["array/first", "@payload.value.hostAsks"], "ask", ""]]] },
                            { "from": "idle", "to": "idle", "event": "RETURN", "effects": [["program/dispatch", returned, {}, { "guest": "@entity.guest", "emit": { "success": "RETURNED", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "RETURNED", "effects": [["set", "@entity.painted", ["json/stringify", "@payload.value.rendered"]]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.failed", ["json/stringify", "@payload"]]] }]
                    } }] }]
        })).unwrap();
        runtime.register_schema(opener).unwrap();
        mount_session(&runtime, "tab-g");
        runtime.dispatch(Some("tab-g"), "Opener", "default", "OPEN", serde_json::from_value(serde_json::json!({ "program": guest })).unwrap()).unwrap();
        runtime.dispatch(Some("tab-g"), "Opener", "default", "RETURN", serde_json::from_value(form).unwrap()).unwrap();
        let entity = serde_json::to_value(&runtime.kernel.host_turn(Some("tab-g")).snapshot_trait("Opener", Some("default")).entity).unwrap();
        assert!(entity["failed"].is_null() || entity["failed"] == "", "the open and the return succeed: {}", entity["failed"]);
        (entity["ask"].as_str().unwrap_or_default().to_string(), entity["painted"].as_str().unwrap_or_default().to_string())
    }

    #[test]
    fn a_guest_lists_its_client_ask_and_paints_the_answer_its_viewer_returns() {
        let (ask, painted) = guest_ask_returned(serde_json::json!({ "answer": "{\"ok\":{\"audio\":5,\"wall\":9}}" }));
        assert!(ask.contains("audio/clock") && ask.contains("CLOCK"), "the open lists the guest's client ask with its route (EXEC-ENDPOINT-3a): {ask}");
        assert!(painted.contains("audio 5"), "the returned answer fires the ask's success route in the guest (EXEC-DIST-13): {painted}");
    }

    #[test]
    fn control_an_opener_with_no_viewer_refuses_the_guests_ask_as_unavailable() {
        let (_, painted) = guest_ask_returned(serde_json::json!({ "refuse": "no viewer is watching this guest" }));
        assert!(painted.contains("failed unavailable"), "the failure route fires with kind unavailable: {painted}");
    }

    #[test]
    fn a_hosted_guest_mounts_its_page_after_the_deferred_write_its_mount_listener_made() {
        let answer = guest_shelf_open_answer(true);
        assert!(answer.contains("SEEN") && answer.contains("c1"), "the guest page listed the row its $MOUNT listener's self program/dispatch wrote (EXEC-CONC-7, EXEC-SEED-7): {answer}");
    }

    #[test]
    fn control_a_hosted_guest_with_no_mount_listener_lists_nothing() {
        let answer = guest_shelf_open_answer(false);
        assert!(answer.contains("SEEN") && !answer.contains("c1"), "the guest page mounted and listed nothing: {answer}");
    }

    /// The mount's answer, on a thread the test abandons after 20 s so a barrier that never settles fails instead of hanging.
    /// The rows the mount's fetch listed, read from the in-process answer: a wire answer keeps only the rows a browser
    /// can use (EXEC-DIST-8), and `Shelf` is server-run.
    fn mounted_cards(runtime: &Arc<Host>, request: serde_json::Value) -> Vec<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let host = Arc::clone(runtime);
        std::thread::spawn(move || {
            let _ = tx.send(dispatch_request(&host, request));
        });
        let answer = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the mount settles").unwrap();
        let rows = answer["data"]["Card"].as_array().cloned().unwrap_or_default();
        rows.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect()
    }

    #[test]
    fn a_route_mount_runs_its_seeds_after_the_deferred_asks_its_mount_listener_made() {
        let runtime = shelf_seeded_by_a_deferred_write();
        let cards = mounted_cards(&runtime, serde_json::json!({ "orbital": "Shelf", "event": "INIT", "clientId": "tab-s", "mount": [{ "trait": "Shelf", "event": "INIT" }], "route": "/shelf" }));
        assert_eq!(cards, ["c1"], "the page's INIT fetch sees the row the $MOUNT listener's deferred dispatch wrote (EXEC-SEED-7)");
    }

    #[test]
    fn a_route_mount_runs_its_seeds_after_a_chain_of_deferred_dispatches_its_mount_listener_made() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(chained_shelf_program(false)).unwrap()).unwrap();
        let cards = mounted_cards(&runtime, serde_json::json!({ "orbital": "Shelf", "event": "INIT", "clientId": "tab-c", "mount": [{ "trait": "Shelf", "event": "INIT" }], "route": "/shelf" }));
        assert_eq!(cards, ["c1"], "the write the listener dispatched only after its sign-in answered is in before the page's INIT fetch (EXEC-SEED-7)");
    }

    #[test]
    fn control_a_route_less_mount_lists_before_any_seed() {
        let runtime = shelf_seeded_by_a_deferred_write();
        let cards = mounted_cards(&runtime, serde_json::json!({ "orbital": "Shelf", "event": "INIT", "clientId": "tab-t", "mount": [{ "trait": "Shelf", "event": "INIT" }] }));
        assert!(cards.is_empty(), "no route, no $MOUNT, nothing seeded: {cards:?}");
    }

    #[test]
    fn control_a_mount_request_naming_no_route_announces_nothing() {
        let runtime = desk_with_a_mount_listener();
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-n", "mount": [{ "trait": "Agent", "event": "INIT" }] })).unwrap();
        let turn = runtime.kernel.host_turn(Some("tab-n"));
        let got = serde_json::to_value(&turn.snapshot_trait("Seeder", Some(orbital_core::RUNTIME_SINGLETON)).entity).unwrap()["got"].clone();
        assert!(got.is_null() || got == "", "{got}");
    }

    #[test]
    fn a_request_addresses_its_entity_and_runs_a_mount_batch() {
        let runtime = desk();
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "entityId": "n9", "viewer": { "id": "u1" }, "clientId": "tab-a" })).unwrap();
        {
            let turn = runtime.kernel.host_turn(Some("tab-a"));
            assert_eq!(turn.snapshot_trait("Notes", Some("n9")).state, "idle");
            assert_eq!(turn.snapshot_trait("Notes", Some("n8")).state, "", "control: another entity was never addressed");
        }
        let mounted = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "mount": [{ "trait": "Agent", "event": "INIT" }] })).unwrap();
        assert!(mounted.get("success").is_some(), "a mount batch answers one EventResponse: {mounted}");
    }

    #[test]
    fn a_nested_request_in_its_own_session_leaves_the_askers_session_intact() {
        let runtime = desk();
        {
            let asker = runtime.kernel.host_turn(Some("s-u1"));
            dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Notes", "event": "ADD_NOTE", "viewer": { "id": "u2" }, "clientId": "tab-b" })).unwrap();
            assert_eq!(asker.thread_session().as_deref(), Some("s-u1"), "the asker's session is its own turn's");
        }
        assert_eq!(runtime.kernel.host_turn(None).thread_session(), None, "control: a turn with no asker reads no session");
    }

    #[test]
    fn a_wire_stream_request_answers_its_items_in_execution_order() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let schema: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Board",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Board",
                "entity": { "name": "Tile", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Tiles", "linkedEntity": "Tile",
                    "emits": [{ "event": "PONG", "scope": "external" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PING", "name": "Ping" }, { "key": "PONG", "name": "Pong" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "PING", "effects": [
                                ["render-ui", "main", { "type": "stack", "children": [] }],
                                ["emit", "PONG", { "n": 1 }]] },
                            { "from": "idle", "to": "idle", "event": "PONG" }]
                    }
                }]
            }]
        }))
        .unwrap();
        runtime.register_schema(schema).unwrap();
        let base = serde_json::json!({ "wire": true, "client": false, "orbital": "Board", "targetTrait": "Tiles", "event": "PING" });
        let mut streamed = base.clone();
        streamed["stream"] = serde_json::json!(true);
        let answer = dispatch_request(&runtime, streamed).unwrap();
        let kinds: Vec<&str> = answer["items"].as_array().unwrap().iter().filter_map(|i| i["type"].as_str()).collect();
        assert_eq!(kinds, ["effect", "event", "complete"], "declaration order, then the response: {answer}");
        assert_eq!(answer["items"][1]["data"]["event"], "PONG");
        assert_eq!(answer["items"][2]["data"]["success"], answer["success"], "complete carries the response");
        assert!(dispatch_request(&runtime, base).unwrap().get("items").is_none(), "control: no items without stream");
    }

    fn scratch_dir() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("orbital-deferred-reader-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn deferred_reader(dir: &std::path::Path) -> orbital_core::OrbitalSchema {
        let path = dir.join("note.txt");
        std::fs::write(&path, "hello").unwrap();
        serde_json::from_value(serde_json::json!({
            "name": "Reader",
            "osGrants": { "fs": [{ "glob": format!("{}/**", dir.display()), "modes": ["read"] }] },
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Reader",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Files", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "READ", "name": "Read" }, { "key": "READ_DONE", "name": "Read done" },
                            { "key": "READ_FAILED", "name": "Read failed" }, { "key": "SEEN", "name": "Seen" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["os/read-file", path.to_str().unwrap(), { "key": "r1", "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "READ_DONE", "effects": [["emit", "SEEN", { "text": "@payload.text" }]] },
                            { "from": "idle", "to": "idle", "event": "READ_FAILED", "effects": [["emit", "SEEN", { "text": "@payload.error" }]] }
                        ]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    /// A page trait `Panel` forwards `GO` to the boot-only `Bg`, which reads a file under a key; the read's completion makes
    /// `Bg` emit `UPLOADED`, which `Panel` hears and answers with `SHOWN`, an emit the browser-run `Viewer` listens to.
    fn boot_upload_to_a_page_trait(dir: &std::path::Path) -> orbital_core::OrbitalSchema {
        let path = dir.join("photo.bin");
        std::fs::write(&path, "bytes").unwrap();
        serde_json::from_value(serde_json::json!({
            "name": "Upload",
            "osGrants": { "fs": [{ "glob": format!("{}/**", dir.display()), "modes": ["read"] }] },
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Panel", "linkedEntity": "View",
                    "listens": [{ "event": "UPLOADED", "triggers": "GOT", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Bg" } }],
                    "emits": [{ "event": "FWD", "scope": "external" }, { "event": "SHOWN", "scope": "external" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "FWD", {}]] },
                        { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "SHOWN", {}]] }] }
                }, {
                    "name": "Viewer", "linkedEntity": "View", "dispatch": "client",
                    "listens": [{ "event": "SHOWN", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Panel" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SHOW" }] }
                }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Panel" }, { "ref": "Viewer" }] }]
            }, {
                "name": "Jobs",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Bg", "linkedEntity": "Job",
                    "listens": [{ "event": "FWD", "triggers": "WORK", "source": { "kind": "orbital", "orbital": "Main", "trait": "Panel" } }],
                    "emits": [{ "event": "UPLOADED", "scope": "external" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "WORK", "effects": [["os/read-file", path.to_str().unwrap(), { "key": "up-1", "emit": { "success": "DONE" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "UPLOADED", {}]] }] }
                }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Bg" }] }]
            }]
        }))
        .expect("the program parses")
    }

    // G-ORBITAL-CORE-240, EXEC-DIST-9 (owner ruling 2026-11-25): a boot trait's completion that a tab asked for steps that
    // tab's page trait, and the tab is sent that step, so its browser-run listener hears the page trait's emit.
    #[test]
    fn a_boot_traits_completion_pushes_the_askers_page_trait_step_to_the_asking_tab() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(boot_upload_to_a_page_trait(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Main", "targetTrait": "Panel", "event": "GO", "clientId": "tab-1" })).unwrap();
        let pushed = items_of(&mut live, "DONE");
        assert_eq!(pushed.len(), 1, "the asking tab is sent the completion: {pushed:?}");
        let frame = serde_json::to_value(pushed[0].frame_value().unwrap()).unwrap();
        let emitted: Vec<&str> = frame["response"]["emittedEvents"].as_array().map(|e| e.iter().filter_map(|e| e["event"].as_str()).collect()).unwrap_or_default();
        assert!(emitted.contains(&"SHOWN"), "the page trait's emit for the browser rides the push: {frame}");
    }

    /// A request naming no session is a visitor's throwaway one (EXEC-SEED-5): what it is pushed reaches no tab.
    fn reaches_no_tab(items: &[LiveBroadcastItem]) -> bool {
        items.iter().filter(|item| item.dispatch.is_some()).all(|item| !item.addressed_to(None) && !item.addressed_to(Some("tab-1")))
    }

    #[test]
    fn control_a_boot_traits_completion_no_tab_asked_for_pushes_no_tab_a_dispatch() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(boot_upload_to_a_page_trait(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Main", "targetTrait": "Panel", "event": "GO" })).unwrap();
        let pushed = items_of(&mut live, "DONE");
        assert!(reaches_no_tab(&pushed), "no tab asked: no tab is sent the dispatch: {pushed:?}");
    }

    // G-CROSS-855: the host sends the items the kernel function makes, numbered by the kernel's frames, so the node host
    // (which calls the same two) sends the same numbered frames for the same response.
    #[test]
    fn the_host_sends_the_items_the_kernel_makes_numbered_as_the_kernels_frames_number_them() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let response: orbital_core::EventResponse = serde_json::from_value(serde_json::json!({
            "success": true,
            "emittedEvents": [
                { "event": "SAVED", "payload": { "id": "1" }, "source": { "trait": "Notes", "persistSuccess": true } },
                { "event": "SAVED", "payload": { "id": "2" }, "source": { "trait": "Notes", "persistSuccess": true } }
            ]
        }))
        .unwrap();
        let made = runtime.kernel.live_items_of(&response, Some("tab-1"));
        assert_eq!(made.len(), 2);
        let mut kernel_frames = orbital_core::runtime::kernel::LiveFrames::new("twin", 16);
        for item in made.iter().cloned() {
            kernel_frames.admit(item);
        }
        let mut live = runtime.subscribe_live();
        runtime.broadcast_persisted(&response, Some("tab-1"));
        let sent = vec![live.try_recv().unwrap(), live.try_recv().unwrap()];
        assert_eq!(sent, made);
        let mut cursor = 0;
        for (index, item) in sent.iter().enumerate() {
            let (n, id, framed) = kernel_frames.next_after("tab-2", cursor).unwrap();
            cursor = n;
            assert_eq!(id, format!("twin-{}", index + 1));
            assert_eq!(framed.frame_value().unwrap(), item.frame_value().unwrap());
        }
    }

    #[test]
    fn control_a_response_with_no_persisted_or_program_wide_emit_sends_nothing() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let response: orbital_core::EventResponse = serde_json::from_value(serde_json::json!({
            "success": true,
            "emittedEvents": [{ "event": "NOISE", "source": { "trait": "Notes" } }]
        }))
        .unwrap();
        let mut live = runtime.subscribe_live();
        runtime.broadcast_persisted(&response, Some("tab-1"));
        assert!(live.try_recv().is_err());
    }

    // G-ORBITAL-SHELL-RUST-052: the host sends the items the kernel releases, in the order it releases them; the kernel owns the frame-version order of a session's windows (exec_dist::live_session_order).
    #[test]
    fn pushes_are_sent_in_the_order_the_kernel_releases_them() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut live = runtime.subscribe_live();
        let push = |from: u64, to: u64| {
            let response: orbital_core::EventResponse = serde_json::from_value(serde_json::json!({
                "success": true,
                "frames": { "session": "tab-1", "epoch": { "boot": 1, "life": 1 }, "from": from, "to": to, "ops": [] }
            }))
            .unwrap();
            LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "DONE", &Value::Null, "", response, "tab-1")
        };
        live_send(&runtime.kernel, &runtime.live_tx, push(0, 1));
        live_send(&runtime.kernel, &runtime.live_tx, push(2, 3));
        live_send(&runtime.kernel, &runtime.live_tx, push(1, 2));
        let arrived: Vec<(u64, u64)> = std::iter::from_fn(|| live.try_recv().ok())
            .map(|item| {
                let delta = item.dispatch.unwrap().response.frames.unwrap();
                (delta.from, delta.to)
            })
            .collect();
        assert_eq!(arrived, vec![(0, 1), (1, 2), (2, 3)]);
    }

    #[test]
    fn the_publish_port_releases_then_sends_each_item_in_order() {
        use orbital_core::runtime::kernel::owners::OwnerRunner as _;
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut live = runtime.subscribe_live();
        let push = |from: u64, to: u64| {
            let response: orbital_core::EventResponse = serde_json::from_value(serde_json::json!({
                "success": true,
                "frames": { "session": "tab-1", "epoch": { "boot": 1, "life": 1 }, "from": from, "to": to, "ops": [] }
            }))
            .unwrap();
            LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "DONE", &Value::Null, "", response, "tab-1")
        };
        runtime.sink.publish_live(vec![push(0, 1), push(2, 3), push(1, 2)]);
        let arrived: Vec<(u64, u64)> = std::iter::from_fn(|| live.try_recv().ok())
            .map(|item| {
                let delta = item.dispatch.unwrap().response.frames.unwrap();
                (delta.from, delta.to)
            })
            .collect();
        assert_eq!(arrived, vec![(0, 1), (1, 2), (2, 3)]);
    }

    fn items_of(live: &mut broadcast::Receiver<LiveBroadcastItem>, event: &str) -> Vec<LiveBroadcastItem> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            match live.try_recv() {
                Ok(item) if item.event == event => seen.push(item),
                Ok(_) => {}
                Err(_) if !seen.is_empty() => break,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        seen
    }

    /// A server `Llm` asks a keyed `os/getenv`; `Loop` hears its `CALLED` and emits `REPLIED`, which only the browser-run
    /// `Model` listens to. `SAY` is the same chain with no deferred ask.
    fn replying_program() -> orbital_core::OrbitalSchema {
        let machine = |events: serde_json::Value, transitions: serde_json::Value| {
            serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions })
        };
        serde_json::from_value(serde_json::json!({
            "name": "Desk",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Turn", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "osGrants": { "env": ["HOME"] },
                "traits": [{
                    "name": "Llm", "linkedEntity": "Turn",
                    "emits": [{ "event": "CALLED" }],
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "GO", "name": "Go" }, { "key": "SAY", "name": "Say" }, { "key": "GOT", "name": "Got" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["os/getenv", "HOME", { "key": "llm", "emit": { "success": "GOT", "failure": "GOT" } }]] },
                            { "from": "idle", "to": "idle", "event": "SAY", "effects": [["emit", "CALLED", {}]] },
                            { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "CALLED", {}]] }]))
                }, {
                    "name": "Loop", "linkedEntity": "Turn",
                    "emits": [{ "event": "REPLIED", "scope": "external" }],
                    "listens": [{ "event": "CALLED", "triggers": "TOOLS_REPLIED", "source": { "kind": "trait", "trait": "Llm" } }],
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "TOOLS_REPLIED", "name": "Tools replied" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "TOOLS_REPLIED", "effects": [["emit", "REPLIED", {}]] }]))
                }, {
                    "name": "Model", "linkedEntity": "Turn", "dispatch": "client",
                    "listens": [{ "event": "REPLIED", "triggers": "SEEN", "source": { "kind": "any" } }],
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }, { "key": "SEEN", "name": "Seen" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "SEEN", "effects": [] }]))
                }, {
                    "name": "Deaf", "linkedEntity": "Turn", "dispatch": "client",
                    "stateMachine": machine(
                        serde_json::json!([{ "key": "INIT", "name": "Init" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]))
                }],
                "pages": [{ "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Llm" }, { "ref": "Loop" }, { "ref": "Model" }, { "ref": "Deaf" }] }]
            }]
        }))
        .expect("the replying program parses")
    }

    fn replying_tab(mounted: &[&str]) -> (Arc<Host>, broadcast::Receiver<LiveBroadcastItem>) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(replying_program()).unwrap();
        sign_in(&runtime, "tab-1", "u1");
        let live = runtime.subscribe_live();
        let seeds: Vec<serde_json::Value> = mounted.iter().map(|t| serde_json::json!({ "trait": t, "event": "INIT" })).collect();
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-1", "mount": seeds })).unwrap();
        (runtime, live)
    }

    /// Whether `tab-1`'s stream is handed an item that carries `Loop`'s `REPLIED`; the items sent, for the failure.
    fn asking_tab_hears_replied(runtime: &Host, live: &mut broadcast::Receiver<LiveBroadcastItem>) -> (bool, Vec<LiveBroadcastItem>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut sent = Vec::new();
        while std::time::Instant::now() < deadline {
            let Ok(item) = live.try_recv() else {
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            };
            sent.push(item.clone());
            if !runtime.kernel.live_item_reaches(&item, "tab-1") {
                continue;
            }
            let Some(cut) = runtime.kernel.live_item_for(&item, "tab-1") else { continue };
            if cut.event == "REPLIED" || cut.dispatch.as_ref().is_some_and(|d| d.response.emitted_events.iter().any(|e| e.event == "REPLIED")) {
                return (true, sent);
            }
        }
        (false, sent)
    }

    #[test]
    fn a_completions_emit_for_a_client_trait_reaches_the_asking_tab() {
        let (runtime, mut live) = replying_tab(&["Llm", "Loop", "Model"]);
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": "GO", "clientId": "tab-1" })).unwrap();
        let answered = answers_replied(&answer);
        let (heard, sent) = if answered { (true, Vec::new()) } else { asking_tab_hears_replied(&runtime, &mut live) };
        assert!(heard, "tab-1's Model is never sent Loop's REPLIED; answer: {answer}; sent: {sent:?}");
    }

    /// The same chain where the tab mounted the listener and not the emitting server traits.
    #[test]
    fn a_completions_emit_from_a_trait_the_page_did_not_mount_reaches_the_asking_tab() {
        let (runtime, mut live) = replying_tab(&["Model"]);
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": "GO", "clientId": "tab-1" })).unwrap();
        let answered = answers_replied(&answer);
        let (heard, sent) = if answered { (true, Vec::new()) } else { asking_tab_hears_replied(&runtime, &mut live) };
        assert!(heard, "tab-1's Model is never sent the unmounted Loop's REPLIED; answer: {answer}; sent: {sent:?}");
    }

    /// `tab-1` (`u1`) and `tab-2` (`u2`), each its own session mounting `Model` on `program`, `tab-2`'s live stream open.
    fn two_replying_tabs(program: orbital_core::OrbitalSchema) -> (Arc<Host>, broadcast::Receiver<LiveBroadcastItem>, orbital_core::runtime::kernel::LiveStream) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(program).unwrap();
        let live = runtime.subscribe_live();
        for (tab, subject) in [("tab-1", "u1"), ("tab-2", "u2")] {
            sign_in(&runtime, tab, subject);
            dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": tab, "mount": [{ "trait": "Model", "event": "INIT" }] })).unwrap();
        }
        let other = runtime.kernel.open_live_stream("tab-2", None).expect("tab-2 opens its live stream");
        (runtime, live, other)
    }

    /// Whether `stream` has been sent `REPLIED`, once the host's work has settled.
    fn stream_hears_replied(runtime: &Host, stream: &mut orbital_core::runtime::kernel::LiveStream) -> bool {
        runtime.kernel.settle_host_work();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let frames: Vec<_> = std::iter::from_fn(|| stream.next(&runtime.kernel).expect("the viewer is judged")).collect();
        frames.iter().any(|frame| frame.item.event == "REPLIED" || frame.item.dispatch.as_ref().is_some_and(|d| d.response.emitted_events.iter().any(|e| e.event == "REPLIED")))
    }

    fn say_from_tab_1(runtime: &Host, event: &str) -> serde_json::Value {
        dispatch_request(runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": event, "clientId": "tab-1" })).unwrap()
    }

    // EXEC-DIST-9: a session trait's row-less emit is its own session's, in the answer and in a completion.
    #[test]
    fn a_session_traits_server_emit_does_not_reach_another_tab() {
        for event in ["SAY", "GO"] {
            let (runtime, mut live, mut other) = two_replying_tabs(replying_program());
            let answer = say_from_tab_1(&runtime, event);
            let (heard, sent) = if answers_replied(&answer) { (true, Vec::new()) } else { asking_tab_hears_replied(&runtime, &mut live) };
            assert!(heard, "{event}: tab-1 is sent its own REPLIED; answer: {answer}; sent: {sent:?}");
            assert!(!stream_hears_replied(&runtime, &mut other), "{event}: tab-2 is sent tab-1's REPLIED");
        }
    }

    /// `program` with a boot trait `Pulse` whose tick emits `CALLED`, heard by `Loop` as `Llm`'s is: a step nobody asked for.
    fn with_boot_beat(mut program: serde_json::Value) -> serde_json::Value {
        let orbital = &mut program["orbitals"][0];
        let traits = orbital["traits"].as_array_mut().unwrap();
        let mut listen = traits[1]["listens"][0].clone();
        listen["source"]["trait"] = serde_json::json!("Pulse");
        traits[1]["listens"].as_array_mut().unwrap().push(listen);
        let emit = traits[0]["stateMachine"]["transitions"][2]["effects"][0].clone();
        let emits = traits[0]["emits"].clone();
        traits.push(serde_json::json!({
            "name": "Pulse", "linkedEntity": "Turn",
            "emits": emits,
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
            "ticks": [{ "name": "beat", "interval": 3600000, "runsInBackground": true, "effects": [emit] }]
        }));
        let boot = orbital["pages"].as_array_mut().unwrap().iter_mut().find(|page| page["protocol"] == "boot").expect("the program has a boot page");
        boot["traits"].as_array_mut().unwrap().push(serde_json::json!({ "ref": "Pulse" }));
        program
    }

    /// Both tabs' streams are sent the `REPLIED` of a beat nobody asked for.
    fn a_beat_reaches_both_tabs(program: serde_json::Value) {
        let (runtime, _live, mut other) = two_replying_tabs(serde_json::from_value(program).unwrap());
        let mut own = runtime.kernel.open_live_stream("tab-1", None).expect("tab-1 opens its live stream");
        assert!(runtime.kernel.keep_clock(), "the kernel's clock runs");
        runtime.kernel.send_due_tick("Pulse", "beat");
        assert!(stream_hears_replied(&runtime, &mut own), "tab-1's Model listens to the program's REPLIED");
        assert!(stream_hears_replied(&runtime, &mut other), "tab-2's Model listens to the program's REPLIED");
    }

    /// [`replying_program`] with `Llm` and `Loop` on the boot page.
    fn boot_replying_program() -> serde_json::Value {
        let mut program = serde_json::to_value(replying_program()).unwrap();
        program["orbitals"][0]["pages"] = serde_json::json!([
            { "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Model" }, { "ref": "Deaf" }] },
            { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Llm" }, { "ref": "Loop" }] }
        ]);
        program
    }

    // EXEC-DIST-8: a request's row-less emit answers whoever asked, whichever process stepped it.
    #[test]
    fn a_boot_page_traits_answer_reaches_the_asking_tab_alone() {
        let (runtime, mut live, mut other) = two_replying_tabs(serde_json::from_value(boot_replying_program()).unwrap());
        let answer = say_from_tab_1(&runtime, "SAY");
        let (heard, sent) = if answers_replied(&answer) { (true, Vec::new()) } else { asking_tab_hears_replied(&runtime, &mut live) };
        assert!(heard, "tab-1 is sent REPLIED; answer: {answer}; sent: {sent:?}");
        assert!(!stream_hears_replied(&runtime, &mut other), "tab-2 is sent the answer to tab-1's ask");
    }

    #[test]
    fn control_a_boot_page_traits_step_nobody_asked_for_reaches_both_tabs() {
        a_beat_reaches_both_tabs(with_boot_beat(boot_replying_program()));
    }

    /// [`replying_program`] with `Loop` on the boot page, one row per `key` of the `CALLED` it hears (`per`); `Llm` stays
    /// each viewer's own and names the row `k1`.
    fn keyed_replying_program() -> serde_json::Value {
        let mut program = serde_json::to_value(replying_program()).unwrap();
        let orbital = &mut program["orbitals"][0];
        orbital["pages"] = serde_json::json!([
            { "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Llm" }, { "ref": "Model" }, { "ref": "Deaf" }] },
            { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Loop" }] }
        ]);
        let keyed = serde_json::json!([{ "name": "key", "type": "string" }]);
        let llm = &mut orbital["traits"][0];
        llm["emits"] = serde_json::json!([{ "event": "CALLED", "payloadSchema": keyed.clone() }]);
        llm["stateMachine"]["transitions"][2]["effects"] = serde_json::json!([["emit", "CALLED", { "key": "k1" }]]);
        let repeater = &mut orbital["traits"][1];
        repeater["emits"] = serde_json::json!([{ "event": "REPLIED", "scope": "external", "payloadSchema": keyed }]);
        repeater["listens"][0]["key"] = serde_json::json!("@payload.key");
        repeater["stateMachine"]["transitions"][1]["effects"] = serde_json::json!([["emit", "REPLIED", { "key": "@payload.key" }]]);
        program
    }

    // `u1` and `u2` are two signed-in people; both have asked of the row `k1`, and only the one asking now is answered.
    #[test]
    fn a_keyed_boot_traits_answer_reaches_the_asking_person_alone() {
        let (runtime, mut live, mut other) = two_replying_tabs(serde_json::from_value(keyed_replying_program()).unwrap());
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": "SAY", "clientId": "tab-2" })).unwrap();
        // What `u2`'s own ask sent is read before `u1` asks.
        stream_hears_replied(&runtime, &mut other);
        while live.try_recv().is_ok() {}
        let answer = say_from_tab_1(&runtime, "SAY");
        let (heard, sent) = if answers_replied(&answer) { (true, Vec::new()) } else { asking_tab_hears_replied(&runtime, &mut live) };
        assert!(heard, "tab-1 is sent REPLIED; answer: {answer}; sent: {sent:?}");
        assert!(!stream_hears_replied(&runtime, &mut other), "u2's tab is sent the answer to u1's ask");
    }

    #[test]
    fn control_a_keyed_boot_traits_step_nobody_asked_for_reaches_both_people() {
        a_beat_reaches_both_tabs(with_boot_beat(keyed_replying_program()));
    }

    #[test]
    fn control_the_same_emit_in_the_requests_own_answer_reaches_the_tab() {
        let (runtime, _live) = replying_tab(&["Llm", "Loop", "Model"]);
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": "SAY", "clientId": "tab-1" })).unwrap();
        assert!(answers_replied(&answer), "{answer}");
    }

    fn answers_replied(answer: &serde_json::Value) -> bool {
        answer["emittedEvents"].as_array().is_some_and(|emits| emits.iter().any(|e| e["event"] == "REPLIED"))
    }

    #[test]
    fn control_an_emit_no_mounted_trait_listens_to_is_not_sent() {
        let (runtime, mut live) = replying_tab(&["Deaf"]);
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": "GO", "clientId": "tab-1" })).unwrap();
        assert!(!answers_replied(&answer), "{answer}");
        let (heard, sent) = asking_tab_hears_replied(&runtime, &mut live);
        assert!(!heard, "tab-1 mounts no listener of REPLIED; sent: {sent:?}");
    }

    struct Describes;

    impl orbital_core::effects::executor::SubstrateHandler for Describes {
        fn run(&self, _op: &str, _args: &[Value]) -> Result<Value, orbital_core::effects::executor::SubstrateFailure> {
            Ok(serde_json::from_value(serde_json::json!({ "name": "Door" })).unwrap())
        }
    }

    /// A browser-run `Inspect` asks the session's `Describer`, whose own keyed `behavior/describe` completion emits the
    /// external `REPLIED` that `Inspect` listens to by name (G-BEHAVIORS-423's shape). Whether the tab's kernel live
    /// window, or the request's answer, carries it.
    fn described_to_tab(mounted: &[&str]) -> (bool, Vec<String>) {
        let program: orbital_core::OrbitalSchema = serde_json::from_value(serde_json::json!({
            "name": "Desk", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Turn", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "asked", "type": "string" }] },
                "traits": [{
                    "name": "Describer", "linkedEntity": "Turn",
                    "emits": [{ "event": "REPLIED", "scope": "external" }],
                    "listens": [{ "event": "DESCRIBE", "triggers": "DESCRIBE", "source": { "kind": "trait", "trait": "Inspect" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "DESCRIBE", "name": "Describe" }, { "key": "ANSWER", "name": "Answer" }, { "key": "FAILED", "name": "Failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "DESCRIBE", "effects": [["set", "@entity.asked", "Door"], ["behavior/describe", { "behavior": "std/std-door", "trait": "@entity.asked" }, { "key": "subject-1", "emit": { "success": "ANSWER", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ANSWER", "effects": [["emit", "REPLIED", { "name": "@entity.asked", "value": "@payload.value" }]] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [] }]
                    }
                }, {
                    "name": "Inspect", "linkedEntity": "Turn", "dispatch": "client",
                    "emits": [{ "event": "DESCRIBE", "scope": "external" }],
                    "listens": [{ "event": "REPLIED", "triggers": "DESCRIBED", "source": { "kind": "trait", "trait": "Describer" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "DESCRIBED", "name": "Described" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }, { "from": "idle", "to": "idle", "event": "DESCRIBED", "effects": [] }]
                    }
                }, {
                    "name": "Deaf", "linkedEntity": "Turn", "dispatch": "client",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "Init" }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] }
                }],
                "pages": [{ "name": "Play", "path": "/play", "traits": [{ "ref": "Describer" }, { "ref": "Inspect" }, { "ref": "Deaf" }] }]
            }]
        }))
        .expect("the describing program parses");
        let config = HostConfig { substrate: Some(SubstratePort(Arc::new(Describes))), ..HostConfig::default() };
        let runtime = Host::with_config(Arc::new(DriverAdapter::memory()), config).shared();
        runtime.register_schema(program).unwrap();
        sign_in(&runtime, "tab-1", "u1");
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-1", "mount": mounted.iter().map(|t| serde_json::json!({ "trait": t, "event": "INIT" })).collect::<Vec<_>>() })).unwrap();
        let mut stream = runtime.kernel.open_live_stream("tab-1", None).expect("tab-1 opens its live stream");
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Describer", "event": "DESCRIBE", "clientId": "tab-1" })).unwrap();
        let mut sent = vec![answer.to_string()];
        assert!(!answers_replied(&answer), "the describe is deferred, as in the reported POST reply: {answer}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let Some(frame) = stream.next(&runtime.kernel).expect("the viewer is judged") else {
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            };
            sent.push(frame.item.event.to_string());
            if frame.item.event == "REPLIED" || frame.item.dispatch.as_ref().is_some_and(|d| d.response.emitted_events.iter().any(|e| e.event == "REPLIED")) {
                return (true, sent);
            }
        }
        (false, sent)
    }

    #[test]
    fn a_session_traits_own_substrate_completion_emit_reaches_the_asking_tab() {
        let (heard, sent) = described_to_tab(&["Describer", "Inspect"]);
        assert!(heard, "tab-1's Inspect is never sent Describer's REPLIED; sent: {sent:?}");
    }

    #[test]
    fn control_a_substrate_completion_emit_with_no_mounted_listener_is_not_sent() {
        let (heard, sent) = described_to_tab(&["Deaf"]);
        assert!(!heard, "tab-1 mounts no listener of REPLIED; sent: {sent:?}");
    }

    /// [`replying_program`] with `Llm`'s `GO` reading a file, which is answered after the request.
    #[test]
    fn a_deferred_completions_emit_reaches_the_asking_tab_on_its_stream() {
        let dir = scratch_dir();
        let path = dir.join("reply.txt");
        std::fs::write(&path, "hello").unwrap();
        let mut program = serde_json::to_value(replying_program()).unwrap();
        program["orbitals"][0].as_object_mut().unwrap().remove("osGrants");
        program["osGrants"] = serde_json::json!({ "fs": [{ "glob": format!("{}/**", dir.display()), "modes": ["read"] }] });
        program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][1]["effects"] =
            serde_json::json!([["os/read-file", path.to_str().unwrap(), { "key": "llm", "emit": { "success": "GOT", "failure": "GOT" } }]]);
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        sign_in(&runtime, "tab-1", "u1");
        let mut live = runtime.subscribe_live();
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "event": "INIT", "clientId": "tab-1", "mount": [{ "trait": "Model", "event": "INIT" }] })).unwrap();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Desk", "targetTrait": "Llm", "event": "GO", "clientId": "tab-1" })).unwrap();
        assert!(!answers_replied(&answer), "the read is deferred: {answer}");
        let (heard, sent) = asking_tab_hears_replied(&runtime, &mut live);
        assert!(heard, "tab-1's stream never carries Loop's REPLIED; sent: {sent:?}");
    }

    #[test]
    fn a_deferred_read_completion_goes_to_the_tab_that_deferred_it_as_a_dispatch_it_folds() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        let answer = dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        assert!(answer["emittedEvents"].as_array().is_none_or(|e| e.iter().all(|e| e["event"] != "SEEN")), "the read is deferred: {answer}");
        let items = items_of(&mut live, "READ_DONE");
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].addressed_to(Some("tab-1")));
        assert!(!items[0].addressed_to(Some("tab-2")), "control: another tab does not get it");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        assert_eq!(frame["type"], "dispatch");
        assert_eq!(frame["orbitalName"], "Reader");
        assert_eq!(frame["request"]["targetTrait"], "Files");
        assert_eq!(frame["request"]["event"], "READ_DONE");
        assert_eq!(frame["response"]["states"]["Files"], "idle", "the completion's states fold on the tab: {frame}");
    }

    /// The frames `client`'s kernel live window (the one an SSE stream reads) carries within five seconds.
    fn window_frames(runtime: &Host, stream: &mut orbital_core::runtime::kernel::LiveStream) -> Vec<serde_json::Value> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            match stream.next(&runtime.kernel).expect("the viewer is read") {
                Some(frame) => seen.push(serde_json::to_value(frame.value(stream.client(), 0.0)).unwrap()),
                None if seen.iter().any(|f| f["data"]["type"] == "dispatch" || f["type"] == "dispatch") => break,
                None => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        seen
    }

    /// The launchpad's e2e (2026-12-04): a viewer's deferred ask completed on the server, but its dispatch never reached
    /// the tab's kernel live window, the one its SSE stream reads (EXEC-QUEUE-10, EXEC-DIST-9).
    #[test]
    fn a_viewers_deferred_completion_reaches_its_tabs_kernel_live_window() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        mount_session(&runtime, "tab-1");
        let mut stream = runtime.kernel.open_live_stream("tab-1", None).expect("tab-1 opens its live stream");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        let frames = window_frames(&runtime, &mut stream);
        let text = serde_json::to_string(&frames).unwrap();
        assert!(text.contains("READ_DONE"), "the completion's dispatch is in tab-1's window: {text}");
    }

    /// The same, when the read is made by a mount seed's `INIT` (how a page opens on the launchpad).
    #[test]
    fn a_mount_seeds_deferred_completion_reaches_its_tabs_kernel_live_window() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        let mut program = serde_json::to_value(deferred_reader(&dir)).unwrap();
        let machine = &mut program["orbitals"][0]["traits"][0]["stateMachine"];
        let read = machine["transitions"][0]["effects"].clone();
        machine["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "INIT", "name": "Init" }));
        machine["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": read }));
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        mount_session(&runtime, "tab-1");
        let mut stream = runtime.kernel.open_live_stream("tab-1", None).expect("tab-1 opens its live stream");
        dispatch_request(&runtime, serde_json::json!({ "wire": true, "client": false, "orbital": "Reader", "event": "INIT", "clientId": "tab-1", "mount": [{ "trait": "Files", "event": "INIT" }] })).unwrap();
        let frames = window_frames(&runtime, &mut stream);
        let text = serde_json::to_string(&frames).unwrap();
        assert!(text.contains("READ_DONE"), "the seed's completion is in tab-1's window: {text}");
    }

    /// The launchpad's e2e (2026-12-04), root cause: a tab's INIT made a deferred ask whose completion landed before the
    /// tab opened its first live stream, and the kernel kept no window for it yet, so the dispatch was dropped. The
    /// window belongs to the session (EXEC-DIST-9), so the frame waits there for the stream.
    #[test]
    fn a_completion_made_before_the_tab_opens_its_first_stream_is_sent_when_it_opens() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        let mut broadcast = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        assert_eq!(items_of(&mut broadcast, "READ_DONE").len(), 1, "the completion ran before any stream opened");
        let mut stream = runtime.kernel.open_live_stream("tab-1", None).expect("tab-1 opens its live stream");
        let text = serde_json::to_string(&window_frames(&runtime, &mut stream)).unwrap();
        assert!(text.contains("READ_DONE"), "the frame waited in tab-1's window: {text}");
    }

    /// Control: a program-session read's completion is no tab's.
    #[test]
    fn control_a_program_sessions_deferred_completion_reaches_no_tabs_window() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        mount_session(&runtime, "tab-1");
        let mut stream = runtime.kernel.open_live_stream("tab-1", None).expect("tab-1 opens its live stream");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ" })).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let frames = window_frames(&runtime, &mut stream);
        assert!(!serde_json::to_string(&frames).unwrap().contains("READ_DONE"), "{frames:?}");
    }

    #[test]
    fn a_deferred_completion_pushed_to_its_tab_lists_the_steps_the_host_ran() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        let answer = dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        let ran = |response: &serde_json::Value| -> Vec<(String, String, String)> {
            response["transitions"].as_array().into_iter().flatten()
                .map(|hop| (hop["trait"].as_str().unwrap_or_default().to_string(), hop["from"].as_str().unwrap_or_default().to_string(), hop["event"].as_str().unwrap_or_default().to_string()))
                .collect()
        };
        assert_eq!(ran(&answer), vec![("Files".to_string(), "idle".to_string(), "READ".to_string())], "control: the request's own answer lists its step: {answer}");
        let items = items_of(&mut live, "READ_DONE");
        assert_eq!(items.len(), 1, "{items:?}");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        assert_eq!(ran(&frame["response"]), vec![("Files".to_string(), "idle".to_string(), "READ_DONE".to_string())], "a deferred completion's push lists the steps the host ran: {frame}");
    }

    #[test]
    fn control_a_deferred_completions_emits_are_not_pushed_to_be_run_again() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        mount_session(&runtime, "tab-2");
        let seen = items_of(&mut live, "SEEN");
        assert!(seen.iter().all(|item| !item.addressed_to(Some("tab-1"))), "SEEN already ran on the server; it is inside the dispatch item: {seen:?}");
        assert!(seen.iter().all(|item| runtime.kernel.live_item_for(item, "tab-2").is_none()), "no page listens to SEEN, so no other client is sent it: {seen:?}");
    }

    #[test]
    fn control_a_deferred_read_with_no_requesting_tab_pushes_to_no_one() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ" })).unwrap();
        let pushed = items_of(&mut live, "READ_DONE");
        assert!(reaches_no_tab(&pushed), "{pushed:?}");
    }
    fn deferred_counter_reader(dir: &std::path::Path, done_rewrites_list: bool) -> orbital_core::OrbitalSchema {
        let mut program = serde_json::to_value(deferred_reader(dir)).unwrap();
        let items: Vec<serde_json::Value> = (0..50).map(|i| serde_json::json!({ "k": format!("item-{i}") })).collect();
        let mut done = vec![serde_json::json!(["set", "@entity.count", ["+", "@entity.count", 1]]), serde_json::json!(["emit", "SEEN", { "text": "@payload.text" }])];
        if done_rewrites_list {
            done.insert(0, serde_json::json!(["set", "@entity.items", "@entity.items"]));
        }
        let orbital = &mut program["orbitals"][0];
        orbital["entity"]["fields"] = serde_json::json!([
            { "name": "id", "type": "string" },
            { "name": "count", "type": "number", "default": 0 },
            { "name": "items", "type": "array", "items": { "type": "object", "properties": { "k": { "type": "string" } } }, "default": items }
        ]);
        orbital["traits"][0]["stateMachine"]["transitions"][1]["effects"] = serde_json::Value::Array(done);
        // The page shows both fields, so a frame carries them (EXEC-DIST-7: a frame ships only what the browser reads).
        orbital["traits"][0]["stateMachine"]["transitions"][0]["effects"].as_array_mut().unwrap().insert(0, serde_json::json!(["render-ui", "main", { "type": "stack", "children": [
            { "type": "typography", "content": "@entity.count" }, { "type": "data-list", "items": "@entity.items" }] }]));
        serde_json::from_value(program).expect("the program parses")
    }

    fn tool_painter() -> orbital_core::OrbitalSchema {
        let machine = |states: serde_json::Value, events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": states, "events": events, "transitions": transitions });
        serde_json::from_value(serde_json::json!({
            "name": "Desk",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
                "traits": [{
                    "name": "Agent", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "GO", "name": "Go" }, { "key": "DONE", "name": "Done" }, { "key": "FAILED", "name": "Failed" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                                ["program/dispatch", "Panel.SHOW", { "text": "asked by the tool" }, { "key": "t1", "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [] }]))
                }, {
                    "name": "Panel", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "hidden", "isInitial": true }, { "name": "shown" }]),
                        serde_json::json!([{ "key": "SHOW", "name": "Show", "input": true, "payloadSchema": [{ "name": "text", "type": "string", "required": true }] }]),
                        serde_json::json!([{ "from": "hidden", "to": "shown", "event": "SHOW",
                            "effects": [["set", "@entity.text", "@payload.text"], ["render-ui", "main", { "type": "typography", "content": "@payload.text" }]] }]))
                }]
            }]
        }))
        .expect("the program parses")
    }

    fn tool_painter_asked_by(client: Option<&str>) -> (Arc<Host>, broadcast::Receiver<LiveBroadcastItem>) {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(tool_painter()).unwrap();
        let live = runtime.subscribe_live();
        let mut request = serde_json::json!({ "orbital": "Desk", "targetTrait": "Agent", "event": "GO" });
        if let Some(client) = client {
            mount_session(&runtime, client);
            request["clientId"] = serde_json::json!(client);
        }
        dispatch_request(&runtime, request).unwrap();
        (runtime, live)
    }

    #[test]
    fn a_tool_dispatch_goes_to_the_asking_tab_as_a_dispatch_it_folds() {
        let (_runtime, mut live) = tool_painter_asked_by(Some("tab-1"));
        let items = items_of(&mut live, "SHOW");
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].addressed_to(Some("tab-1")));
        assert!(!items[0].addressed_to(Some("tab-2")), "control: another tab does not get it");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        assert_eq!(frame["type"], "dispatch");
        assert_eq!(frame["orbitalName"], "Desk");
        assert_eq!(frame["request"]["targetTrait"], "Panel");
        assert_eq!(frame["request"]["event"], "SHOW");
        assert_eq!(frame["response"]["states"]["Panel"], "shown", "{frame}");
        assert!(frame["response"]["clientEffectsByTrait"].to_string().contains("asked by the tool"), "the tab is sent what the tool painted: {frame}");
    }

    fn tool_into_store_driver() -> orbital_core::OrbitalSchema {
        let mut program = serde_json::to_value(tool_painter()).unwrap();
        let panel = program["orbitals"][0]["traits"].as_array_mut().unwrap().remove(1);
        program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"][0][1] = serde_json::json!("Rows.Panel.SHOW");
        program["orbitals"][0]["entity"]["persistence"] = serde_json::json!("persistent");
        program["orbitals"][0]["entity"]["read_policy"] = serde_json::json!(true); program["orbitals"][0]["entity"]["create_policy"] = serde_json::json!(true); program["orbitals"][0]["entity"]["update_policy"] = serde_json::json!(true); program["orbitals"][0]["entity"]["delete_policy"] = serde_json::json!(true);
        program["orbitals"][0]["entity"]["store"] = serde_json::json!("Rows");
        program["orbitals"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "Rows",
            "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
            "traits": [panel]
        }));
        serde_json::from_value(program).expect("the program parses")
    }

    #[test]
    fn a_store_drivers_dispatch_is_never_pushed_to_the_asking_tab() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(tool_into_store_driver()).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        let went = dispatch_request(&runtime, serde_json::json!({ "orbital": "Desk", "targetTrait": "Agent", "event": "GO", "clientId": "tab-1" })).unwrap();
        // Wait for the asker's completion (it lands on the owner's thread), then take what else arrived with it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut events = Vec::new();
        while std::time::Instant::now() < deadline && !events.contains(&"DONE".to_string()) {
            match live.try_recv() {
                Ok(item) => events.push(item.event),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        while let Ok(item) = live.try_recv() {
            events.push(item.event);
        }
        assert!(!events.contains(&"SHOW".to_string()), "{events:?}");
        assert!(events.contains(&"DONE".to_string()), "control: the asker's own completion is still pushed: {events:?} after {went:?}");
    }

    #[test]
    fn control_a_tool_dispatch_with_no_asking_tab_pushes_to_no_one() {
        let (_runtime, mut live) = tool_painter_asked_by(None);
        let pushed = items_of(&mut live, "SHOW");
        assert!(reaches_no_tab(&pushed), "{pushed:?}");
    }

    #[test]
    fn control_the_askers_own_completion_is_still_pushed_once_beside_the_tool_dispatch() {
        let (_runtime, mut live) = tool_painter_asked_by(Some("tab-1"));
        assert_eq!(items_of(&mut live, "DONE").len(), 1);
    }

    /// A boot trait whose completion step (a program step, as std-mock-seed's chunks are) defers a keyed `program/dispatch`
    /// that writes a row only a signed-in viewer may create (G-CROSS-966): it runs as whoever asked (EXEC-FIELD-3).
    fn deferred_guarded_writer() -> orbital_core::OrbitalSchema {
        deferred_guarded_writer_with(None)
    }

    /// [`deferred_guarded_writer`] whose write names its request `options`, as std-mock-seed's chunk does.
    fn deferred_guarded_writer_with(options: Option<serde_json::Value>) -> orbital_core::OrbitalSchema {
        let write = match options {
            Some(options) => serde_json::json!(["program/dispatch", "Store.Writer.WRITE", {}, options, { "key": "w1", "emit": { "success": "WROTE", "failure": "REFUSED" } }]),
            None => serde_json::json!(["program/dispatch", "Store.Writer.WRITE", {}, { "key": "w1", "emit": { "success": "WROTE", "failure": "REFUSED" } }]),
        };
        let machine = |states: serde_json::Value, events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": states, "events": events, "transitions": transitions });
        serde_json::from_value(serde_json::json!({
            "name": "Seeding",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Seed",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Seeder", "linkedEntity": "Run",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "GO", "name": "Go", "input": true }, { "key": "NEXT", "name": "Next" }, { "key": "WROTE", "name": "Wrote" }, { "key": "REFUSED", "name": "Refused" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                                ["program/dispatch", "Store.Writer.PING", {}, { "key": "p1", "emit": { "success": "NEXT", "failure": "REFUSED" } }]] },
                            { "from": "idle", "to": "idle", "event": "NEXT", "effects": [write] },
                            { "from": "idle", "to": "idle", "event": "WROTE", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [] }]))
                }],
                "pages": [{ "name": "Seed", "path": "", "protocol": "boot", "traits": [{ "ref": "Seeder" }] }]
            }, {
                "name": "Store",
                "entity": { "name": "Kind", "persistence": "persistent", "read_policy": true, "update_policy": true, "delete_policy": true, "create_policy": ["!=", "@user.role", "anonymous"],
                    "fields": [{ "name": "id", "type": "string", "primaryKey": true }] },
                "traits": [{
                    "name": "Writer", "linkedEntity": "Kind",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "PING", "name": "Ping", "input": true }, { "key": "WRITE", "name": "Write", "input": true }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "PING", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "WRITE", "effects": [["persist", "create", "Kind", { "id": "k1" }]] }]))
                }],
                "pages": []
            }]
        }))
        .expect("the program parses")
    }

    /// The `Kind` rows once the deferred write asked by `client` (signed in as `subject` when one is given) has settled.
    fn kinds_written_for(client: Option<&str>, subject: Option<&str>) -> Vec<String> {
        kinds_written_with(deferred_guarded_writer(), client, subject)
    }

    fn kinds_written_with(program: orbital_core::OrbitalSchema, client: Option<&str>, subject: Option<&str>) -> Vec<String> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(program).unwrap();
        match (client, subject) {
            (Some(client), Some(subject)) => sign_in(&runtime, client, subject),
            (Some(client), None) => mount_session(&runtime, client),
            _ => {}
        }
        let mut live = runtime.subscribe_live();
        let mut request = serde_json::json!({ "orbital": "Seed", "targetTrait": "Seeder", "event": "GO" });
        if let Some(client) = client {
            request["clientId"] = serde_json::json!(client);
        }
        dispatch_request(&runtime, request).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match live.try_recv() {
                Ok(item) if item.event == "WROTE" || item.event == "REFUSED" => break,
                Ok(_) => {}
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        runtime.persistence.list("Kind").unwrap().iter().filter_map(|r| serde_json::to_value(r).unwrap()["id"].as_str().map(str::to_string)).collect()
    }

    #[test]
    fn a_boot_steps_deferred_event_request_naming_no_session_writes_as_the_signed_in_viewer_who_asked() {
        let program = deferred_guarded_writer_with(Some(serde_json::json!({ "orbital": "Store", "targetTrait": "Writer", "event": "WRITE" })));
        assert_eq!(kinds_written_with(program, Some("s-alice"), Some("alice")), ["k1"]);
    }

    #[test]
    fn control_a_boot_steps_deferred_event_request_into_an_unbound_session_writes_as_no_one() {
        let program = deferred_guarded_writer_with(Some(serde_json::json!({ "orbital": "Store", "targetTrait": "Writer", "event": "WRITE", "clientId": "seed-anonymous", "wire": true, "client": false })));
        assert!(kinds_written_with(program, Some("s-alice"), Some("alice")).is_empty());
    }

    #[test]
    fn a_boot_steps_deferred_dispatch_writes_as_the_signed_in_viewer_who_asked() {
        assert_eq!(kinds_written_for(Some("s-alice"), Some("alice")), ["k1"]);
    }

    #[test]
    fn control_a_boot_steps_deferred_dispatch_asked_by_an_anonymous_viewer_is_refused() {
        assert!(kinds_written_for(Some("tab-anon"), None).is_empty());
    }

    #[test]
    fn control_a_boot_step_no_viewer_asked_for_defers_its_dispatch_as_no_one() {
        assert!(kinds_written_for(None, None).is_empty());
    }

    /// A viewer's `Front` reaches boot `Seeder`, which defers `program/dispatch` to boot `Tool`; `Tool` hands a keyed read to boot
    /// `Runner` and waits for its `FINISHED`: the shape of a chat starting a tool loop that runs a command through another trait.
    fn tool_waiting_on_a_runner(dir: &std::path::Path) -> orbital_core::OrbitalSchema {
        let path = dir.join("out.txt");
        std::fs::write(&path, "ok").unwrap();
        let machine = |states: serde_json::Value, events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": states, "events": events, "transitions": transitions });
        serde_json::from_value(serde_json::json!({
            "name": "Desk",
            "osGrants": { "fs": [{ "glob": format!("{}/**", dir.display()), "modes": ["read"] }] },
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Front", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "GO", "name": "Go", "input": true }, { "key": "KICK", "name": "Kick" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "KICK", {}]] }]))
                }, {
                    "name": "Seeder", "linkedEntity": "Card",
                    "listens": [{ "event": "KICK", "triggers": "KICK", "source": { "kind": "trait", "trait": "Front" } }],
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "KICK", "name": "Kick" }, { "key": "ASKED", "name": "Asked" }, { "key": "REFUSED", "name": "Refused" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "KICK", "effects": [
                                ["program/dispatch", "Desk.Tool.RUN", {}, { "key": "t1", "emit": { "success": "ASKED", "failure": "REFUSED" } }]] },
                            { "from": "idle", "to": "idle", "event": "ASKED", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [] }]))
                }, {
                    "name": "Tool", "linkedEntity": "Card",
                    "listens": [{ "event": "FINISHED", "triggers": "FINISHED", "source": { "kind": "trait", "trait": "Runner" } }],
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "ready", "isInitial": true }, { "name": "running" }, { "name": "done" }]),
                        serde_json::json!([{ "key": "RUN", "name": "Run", "input": true }, { "key": "START", "name": "Start" }, { "key": "FINISHED", "name": "Finished" }]),
                        serde_json::json!([
                            { "from": "ready", "to": "running", "event": "RUN", "effects": [["emit", "START", {}]] },
                            { "from": "running", "to": "done", "event": "FINISHED", "effects": [] }]))
                }, {
                    "name": "Runner", "linkedEntity": "Card",
                    "listens": [{ "event": "START", "triggers": "READ", "source": { "kind": "trait", "trait": "Tool" } }],
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }, { "name": "reading" }]),
                        serde_json::json!([{ "key": "READ", "name": "Read" }, { "key": "READ_DONE", "name": "Read done" }, { "key": "READ_FAILED", "name": "Read failed" }, { "key": "FINISHED", "name": "Finished" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "reading", "event": "READ", "effects": [["os/read-file", path.to_str().unwrap(), { "key": "r1", "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                            { "from": "reading", "to": "idle", "event": "READ_DONE", "effects": [["emit", "FINISHED", {}]] },
                            { "from": "reading", "to": "idle", "event": "READ_FAILED", "effects": [["emit", "FINISHED", {}]] }]))
                }],
                "pages": [{ "name": "Desk", "path": "/desk", "traits": [{ "ref": "Front" }] },
                    { "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "Seeder" }, { "ref": "Tool" }, { "ref": "Runner" }] }]
            }]
        }))
        .expect("the program parses")
    }

    /// `Tool`'s held state in the program session, and in `client`'s session, once the run settles or 5 s pass, with every
    /// trait's state in both for the failure message.
    fn tool_states_asked_by(client: Option<&str>, subject: Option<&str>) -> (String, Option<String>, String) {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(tool_waiting_on_a_runner(&dir)).unwrap();
        if let (Some(client), Some(subject)) = (client, subject) {
            sign_in(&runtime, client, subject);
        }
        let mut request = serde_json::json!({ "orbital": "Desk", "targetTrait": "Front", "event": "GO" });
        if let Some(client) = client {
            request["clientId"] = serde_json::json!(client);
        }
        dispatch_request(&runtime, request).unwrap();
        let tool = vec!["Tool".to_string()];
        let program_state = || runtime.held_states(None, &tool, orbital_core::RUNTIME_SINGLETON)["Tool"].clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while program_state() != "done" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let all: Vec<String> = ["Front", "Seeder", "Tool", "Runner"].iter().map(|t| t.to_string()).collect();
        let program_all = runtime.held_states(None, &all, orbital_core::RUNTIME_SINGLETON);
        let (viewer_state, viewer_all) = match client {
            Some(client) => (
                Some(runtime.held_states(Some(client), &tool, orbital_core::RUNTIME_SINGLETON)["Tool"].clone()),
                Some(runtime.held_states(Some(client), &all, orbital_core::RUNTIME_SINGLETON)),
            ),
            None => (None, None),
        };
        (program_state(), viewer_state, format!("program {program_all:?}, viewer {viewer_all:?}"))
    }

    /// EXEC-DIST-9: the dispatch a boot step defers for a signed-in viewer steps the program-wide `Tool`, so the `FINISHED`
    /// another boot trait sends back reaches the instance that is waiting for it.
    #[test]
    fn a_boot_steps_deferred_dispatch_asked_by_a_viewer_steps_the_program_wide_instance() {
        let (program, viewer, states) = tool_states_asked_by(Some("s-alice"), Some("alice"));
        assert_eq!(program, "done", "the program-wide Tool heard its runner's FINISHED: {states}");
        assert_eq!(viewer.as_deref(), Some("done"), "whichever session asks, the boot Tool is the one instance: {states}");
    }

    #[test]
    fn control_a_boot_steps_deferred_dispatch_no_viewer_asked_for_steps_the_program_wide_instance() {
        let (program, _, states) = tool_states_asked_by(None, None);
        assert_eq!(program, "done", "{states}");
    }

    fn tool_that_reads_later(dir: &std::path::Path) -> orbital_core::OrbitalSchema {
        let path = dir.join("note.txt");
        std::fs::write(&path, "hello").unwrap();
        let machine = |states: serde_json::Value, events: serde_json::Value, transitions: serde_json::Value| serde_json::json!({ "states": states, "events": events, "transitions": transitions });
        serde_json::from_value(serde_json::json!({
            "name": "Desk",
            "osGrants": { "fs": [{ "glob": format!("{}/**", dir.display()), "modes": ["read"] }] },
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
                "traits": [{
                    "name": "Agent", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }]),
                        serde_json::json!([{ "key": "GO", "name": "Go" }, { "key": "DONE", "name": "Done" }, { "key": "FAILED", "name": "Failed" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                                ["program/dispatch", "Panel.SHOW", {}, { "key": "t1", "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "FAILED", "effects": [] }]))
                }, {
                    "name": "Panel", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "hidden", "isInitial": true }, { "name": "reading" }, { "name": "shown" }]),
                        serde_json::json!([{ "key": "SHOW", "name": "Show", "input": true }, { "key": "READ_DONE", "name": "Read done" }, { "key": "READ_FAILED", "name": "Read failed" },
                            { "key": "PAINT_ASKED", "name": "Paint asked" }, { "key": "PAINT_REFUSED", "name": "Paint refused" }]),
                        serde_json::json!([
                            { "from": "hidden", "to": "reading", "event": "SHOW", "effects": [["os/read-file", path.to_str().unwrap(), { "key": "r1", "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                            { "from": "reading", "to": "shown", "event": "READ_DONE", "effects": [["render-ui", "main", { "type": "typography", "content": "read after the tool" }],
                                ["program/dispatch", "Late.PAINT", {}, { "key": "t2", "emit": { "success": "PAINT_ASKED", "failure": "PAINT_REFUSED" } }]] },
                            { "from": "shown", "to": "shown", "event": "PAINT_ASKED", "effects": [] },
                            { "from": "shown", "to": "shown", "event": "PAINT_REFUSED", "effects": [] },
                            { "from": "reading", "to": "hidden", "event": "READ_FAILED", "effects": [] }]))
                }, {
                    "name": "Late", "linkedEntity": "Card",
                    "stateMachine": machine(
                        serde_json::json!([{ "name": "idle", "isInitial": true }, { "name": "reading" }, { "name": "painted" }]),
                        serde_json::json!([{ "key": "PAINT", "name": "Paint", "input": true }, { "key": "LATE_DONE", "name": "Late done" }, { "key": "LATE_FAILED", "name": "Late failed" }]),
                        serde_json::json!([
                            { "from": "idle", "to": "reading", "event": "PAINT", "effects": [["os/read-file", path.to_str().unwrap(), { "key": "r2", "emit": { "success": "LATE_DONE", "failure": "LATE_FAILED" } }]] },
                            { "from": "reading", "to": "painted", "event": "LATE_DONE", "effects": [["render-ui", "main", { "type": "typography", "content": "painted two hops later" }]] },
                            { "from": "reading", "to": "idle", "event": "LATE_FAILED", "effects": [] }]))
                }]
            }]
        }))
        .expect("the program parses")
    }

    fn later_read_asked_by(client: Option<&str>) -> Vec<LiveBroadcastItem> {
        later_event_asked_by(client, "READ_DONE")
    }

    fn later_event_asked_by(client: Option<&str>, event: &str) -> Vec<LiveBroadcastItem> {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(tool_that_reads_later(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        let mut request = serde_json::json!({ "orbital": "Desk", "targetTrait": "Agent", "event": "GO" });
        if let Some(client) = client {
            mount_session(&runtime, client);
            request["clientId"] = serde_json::json!(client);
        }
        dispatch_request(&runtime, request).unwrap();
        items_of(&mut live, event)
    }

    #[test]
    fn a_tool_dispatched_from_a_completion_still_completes_on_the_asking_tab() {
        let items = later_event_asked_by(Some("tab-1"), "LATE_DONE");
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].addressed_to(Some("tab-1")));
        assert!(!items[0].addressed_to(Some("tab-2")), "control: another tab does not get it");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        assert!(frame["response"]["clientEffectsByTrait"].to_string().contains("painted two hops later"), "{frame}");
    }

    #[test]
    fn control_a_tool_dispatched_from_a_completion_with_no_asking_tab_pushes_to_no_one() {
        let pushed = later_event_asked_by(None, "LATE_DONE");
        assert!(reaches_no_tab(&pushed), "{pushed:?}");
    }

    #[test]
    fn what_a_tool_dispatch_defers_completes_on_the_asking_tab() {
        let items = later_read_asked_by(Some("tab-1"));
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].addressed_to(Some("tab-1")));
        assert!(!items[0].addressed_to(Some("tab-2")), "control: another tab does not get it");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        assert_eq!(frame["response"]["states"]["Panel"], "shown", "{frame}");
        assert!(frame["response"]["clientEffectsByTrait"].to_string().contains("read after the tool"), "the tab is sent what the completion painted: {frame}");
    }

    #[test]
    fn control_what_a_tool_dispatch_defers_with_no_asking_tab_pushes_to_no_one() {
        let pushed = later_read_asked_by(None);
        assert!(reaches_no_tab(&pushed), "{pushed:?}");
    }

    fn completion_row(done_rewrites_list: bool) -> serde_json::Value {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_counter_reader(&dir, done_rewrites_list)).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        let items = items_of(&mut live, "READ_DONE");
        assert_eq!(items.len(), 1, "{items:?}");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        frames_in(&frame["response"])["Files"].clone()
    }

    /// The frames a response's delta leaves a client that held none: its ops folded.
    fn frames_in(response: &serde_json::Value) -> serde_json::Value {
        let mut frames = serde_json::Map::new();
        for op in response["frames"]["ops"].as_array().into_iter().flatten() {
            let (name, frame) = (op[0].as_str().unwrap(), op[1].as_str().unwrap_or_default());
            match name {
                "clear" => frames.clear(),
                "del" => {
                    frames.remove(frame);
                }
                "put" => {
                    frames.insert(frame.to_string(), op[2].clone());
                }
                "set" => {
                    for (name, fields) in op[1].as_object().unwrap() {
                        let held = frames.entry(name.clone()).or_insert_with(|| serde_json::json!({}));
                        for (field, value) in fields.as_object().unwrap() {
                            held[field] = value.clone();
                        }
                    }
                }
                other => panic!("unknown frame op {other}"),
            }
        }
        serde_json::Value::Object(frames)
    }

    /// The snapshot the host answers a client that asks for its session's frames from nothing.
    fn view_of(runtime: &Host, orbital: &str, trait_name: &str, tab: &str) -> serde_json::Value {
        let options = serde_json::json!({ "orbital": orbital, "targetTrait": trait_name, "event": "VIEW", "clientId": tab, "framesSince": 0 });
        let args: Vec<Value> = [serde_json::json!(format!("{orbital}.{trait_name}.VIEW")), serde_json::json!({}), options]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        let answer = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).expect("the host answers a frames request");
        frames_in(&orbital_core::json_value::value_to_json(&answer))
    }

    #[test]
    fn a_deferred_completion_that_only_writes_a_counter_pushes_a_row_without_the_held_list() {
        let row = completion_row(false);
        assert!(row.get("count").is_some(), "{row}");
        assert!(row.get("items").is_none(), "the unchanged list rode the pushed dispatch: {row}");
    }

    #[test]
    fn control_a_deferred_completion_that_rewrites_the_list_pushes_it_to_a_client_never_sent_it() {
        let row = completion_row(true);
        assert_eq!(row["items"].as_array().map(Vec::len), Some(50), "{row}");
    }
    fn topic_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Topics",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Topics",
                "entity": { "name": "Topic", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string" }, { "name": "topic", "type": "string" }, { "name": "seen", "type": "string" }] },
                "traits": [{
                    "name": "Viewer", "linkedEntity": "Topic",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "SET_TOPIC", "name": "Set topic", "payloadSchema": [{ "name": "topic", "type": "string", "required": true }] },
                            { "key": "READ_BACK", "name": "Read back" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SET_TOPIC", "effects": [["set", "@entity.topic", "@payload.topic"]] },
                            { "from": "idle", "to": "idle", "event": "READ_BACK", "effects": [["set", "@entity.seen", "@entity.topic"]] }
                        ]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    fn topic_dispatch(runtime: &Host, event: &str, topic: Option<&str>, tab: &str) -> serde_json::Value {
        let options = as_signed_in(runtime, serde_json::json!({ "orbital": "Topics", "targetTrait": "Viewer", "event": event, "clientId": tab, "viewer": { "id": tab } }));
        let args: Vec<Value> = [serde_json::json!(format!("Topics.Viewer.{event}")), serde_json::json!(topic.map_or(serde_json::json!({}), |t| serde_json::json!({ "topic": t }))), options]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        let answer = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).expect("the dispatch runs");
        orbital_core::json_value::value_to_json(&answer)
    }

    fn store_bound_program() -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({ "name": "store-seam", "typeContractVersion": 1, "orbitals": [
            { "name": "Tickets", "pages": [],
              "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows", "fields": [{ "name": "id", "type": "string" }, { "name": "used", "type": "boolean" }] },
              "traits": [{ "name": "Desk", "linkedEntity": "Ticket",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "LOOK", "name": "LOOK" }, { "key": "ADD", "name": "ADD" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket", { "id": "@payload.id" }]] },
                        { "from": "idle", "to": "idle", "event": "ADD", "effects": [["persist", "create", "Ticket", { "id": "@payload.id", "used": false }]] }] } }] },
            { "name": "Rows", "pages": [],
              "entity": { "name": "Mirror", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "ROWS_WRITE", "name": "ROWS_WRITE" }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "ROWS_WRITE",
                        "effects": [["persist", "create", "Mirror", { "id": "@payload.key" }], ["emit", "ROWS_WRITTEN", { "key": "@payload.key", "outcomes": [{ "kind": "created", "row": { "id": "t2", "used": false } }] }]] },
                        { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["persist", "create", "Mirror", { "id": "@payload.key" }], ["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "used": false } }]] }] } }] }
        ] })).expect("the program parses")
    }

    fn store_event(runtime: &Host, event: &str, id: &str) -> serde_json::Value {
        mount_session(runtime, "tab-1");
        let options = serde_json::json!({ "orbital": "Tickets", "targetTrait": "Desk", "event": event, "clientId": "tab-1" });
        let args: Vec<Value> = [serde_json::json!(format!("Tickets.Desk.{event}")), serde_json::json!({ "id": id }), options]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        let answer = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).expect("the dispatch runs");
        orbital_core::json_value::value_to_json(&answer)
    }

    #[test]
    fn a_served_dispatch_reads_a_store_bound_row_through_its_driver() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(store_bound_program()).unwrap();
        let read = store_event(&runtime, "LOOK", "t1");
        let results = read["effectResults"].as_array().cloned().unwrap_or_default();
        let fetch = results.iter().find(|r| r["effect"] == "fetch").unwrap_or_else(|| panic!("no fetch result: {read}"));
        assert_eq!(fetch["success"], true, "{read}");
        assert_eq!(fetch["data"][0]["id"], "t1", "{read}");
    }

    #[test]
    fn a_served_dispatch_creates_a_store_bound_row_through_its_driver() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(store_bound_program()).unwrap();
        let wrote = store_event(&runtime, "ADD", "t2");
        let persist = wrote["effectResults"].as_array().and_then(|r| r.iter().find(|e| e["effect"] == "persist")).unwrap_or_else(|| panic!("no persist result: {wrote}"));
        assert_eq!(persist["success"], true, "{wrote}");
    }

    fn keyed_store_look() -> (String, serde_json::Value) {
        let mut program = serde_json::to_value(store_bound_program()).unwrap();
        program["orbitals"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "Caller", "pages": [],
            "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "string" }] },
            "traits": [{ "name": "Route", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "events": [{ "key": "GO", "name": "GO" }, { "key": "DONE", "name": "DONE" }, { "key": "FAILED", "name": "FAILED" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", "Tickets.Desk.LOOK", { "id": "t1" },
                            { "orbital": "Tickets", "targetTrait": "Desk", "event": "LOOK", "clientId": "tab-1", "wire": true, "client": false },
                            { "key": "look-1", "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", ["json/stringify", "@payload.value"]]] },
                        { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload.error"]] }] } }]
        }));
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        mount_session(&runtime, "tab-1");
        mount_session(&runtime, "tab-r");
        runtime.dispatch(Some("tab-r"), "Route", "default", "GO", Value::Null).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let snapshot = runtime.kernel.host_turn(Some("tab-r")).snapshot_trait("Route", Some("default"));
            if snapshot.state != "idle" {
                let got = serde_json::to_value(&snapshot.entity).unwrap()["got"].as_str().unwrap_or_default().to_string();
                return (snapshot.state, serde_json::from_str(&got).unwrap_or(serde_json::Value::String(got)));
            }
            assert!(std::time::Instant::now() < deadline, "the keyed dispatch never completed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_keyed_served_dispatch_reads_a_store_bound_row_through_its_driver() {
        let (state, answer) = keyed_store_look();
        assert_eq!(state, "done", "{answer}");
        let fetch = answer["effectResults"].as_array().and_then(|r| r.iter().find(|e| e["effect"] == "fetch")).unwrap_or_else(|| panic!("no fetch result: {answer}"));
        assert_eq!(fetch["success"], true, "{answer}");
        let put = serde_json::json!(["put", "Desk", { "id": "t1" }]);
        assert!(answer["frames"]["ops"].as_array().is_some_and(|ops| ops.contains(&put)), "a wire answer carries the row in its frames: {answer}");
    }

    /// Chat's shape on this host: rows are read through `@held` memberships, and a store driver answers every read only
    /// once a file it reads has landed. `c1` holds one saved message; `ann` is its member, `bob` is not.
    fn chat_host() -> Arc<Host> {
        chat_host_on(true)
    }

    /// [`chat_host`], its rows in the driver, or (`driven` false) in this host's own store.
    fn chat_host_on(driven: bool) -> Arc<Host> {
        let held = |field: &str| serde_json::json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", field]]);
        let fields = |names: &[&str]| names.iter().map(|name| serde_json::json!({ "name": name, "type": "string" })).collect::<Vec<_>>();
        let mut member = fields(&["id", "channel"]);
        member.push(serde_json::json!({ "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }));
        let message = serde_json::json!({ "id": "x0", "channel": "c1", "sender": "ann", "content": "earlier" });
        let rows = serde_json::json!(["if", ["=", "@entity.collection", "channelmembers"],
            ["list", { "id": "m1", "channel": "c1", "member": "ann" }],
            ["list", message]]);
        let read = |event: &str| serde_json::json!({ "from": "ready", "to": "ready", "event": event, "effects": [
            ["set", "@entity.collection", "@payload.collection"],
            ["os/read-file", "/etc/hosts", { "key": "@payload.key", "emit": { "success": "FILE_READ", "failure": "FILE_READ" } }]] });
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(signing_program()).unwrap();
        let mut program = serde_json::json!({
            "name": "chat", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": "/etc/hosts", "modes": ["read"] }] },
            "orbitals": [
                { "name": "Main",
                  "entity": { "name": "ChatMessage", "persistence": "persistent", "store": "Rows", "collection": "chatmessages", "read_policy": held("channel"), "create_policy": false, "update_policy": false, "delete_policy": false, "fields": fields(&["id", "channel", "sender", "content"]) },
                  "auxiliaryEntities": [{ "name": "ChannelMember", "persistence": "persistent", "store": "Rows", "collection": "channelmembers", "read_policy": true, "create_policy": false, "update_policy": false, "delete_policy": false, "fields": member }],
                  "traits": [{ "name": "Thread", "linkedEntity": "ChatMessage",
                      "emits": [{ "event": "LOADED", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "ChatMessage" }] }, { "event": "FAILED" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                          "events": [{ "key": "INIT", "name": "INIT" }, { "key": "LOADED", "name": "LOADED" }, { "key": "FAILED", "name": "FAILED" }],
                          "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "ChatMessage", { "emit": { "success": "LOADED", "failure": "FAILED" } }]] }] } },
                    { "name": "List", "linkedEntity": "ChatMessage", "dispatch": "client",
                      "listens": [{ "event": "LOADED", "triggers": "LOADED", "source": { "kind": "trait", "trait": "Thread" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "LOADED", "name": "LOADED" }], "transitions": [{ "from": "idle", "to": "idle", "event": "LOADED" }] } }],
                  "pages": [{ "name": "Chat", "path": "/chat", "traits": [{ "ref": "Thread" }, { "ref": "List" }] }] },
                { "name": "Rows", "pages": [],
                  "entity": { "name": "Flight", "persistence": "runtime", "fields": fields(&["id", "collection"]) },
                  "traits": [{ "name": "RowsDriver", "linkedEntity": "Flight", "stateMachine": {
                      "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "ROWS_QUERY", "name": "ROWS_QUERY" }, { "key": "FILE_READ", "name": "FILE_READ" }],
                      "emits": [{ "event": "ROWS_LISTED" }, { "event": "STORE_UNSUPPORTED" }],
                      "transitions": [read("ROW_LIST"),
                          { "from": "ready", "to": "ready", "event": "ROWS_QUERY", "effects": [["emit", "STORE_UNSUPPORTED", { "key": "@payload.key", "reason": "lists only" }]] },
                          { "from": "ready", "to": "ready", "event": "FILE_READ", "effects": [["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": rows }]] }] } }] }
            ]
        });
        if !driven {
            for entity in ["/orbitals/0/entity", "/orbitals/0/auxiliaryEntities/0"] {
                program.pointer_mut(entity).and_then(serde_json::Value::as_object_mut).expect("an entity").remove("store");
            }
        }
        host.register_schema(serde_json::from_value(program).expect("the program parses")).unwrap();
        if !driven {
            let row = |row: serde_json::Value| serde_json::from_value::<Value>(row).unwrap();
            host.persistence.create("ChatMessage", &row(serde_json::json!({ "id": "x0", "channel": "c1", "sender": "ann", "content": "earlier" }))).unwrap();
            host.persistence.create("ChannelMember", &row(serde_json::json!({ "id": "m1", "channel": "c1", "member": "ann" }))).unwrap();
        }
        for who in ["ann", "bob"] {
            sign_in(&host, who, who);
        }
        host
    }

    /// What `who`'s browser is told when it opens `/chat`, as text; the refusal when there is one.
    fn chat_opened(host: &Arc<Host>, who: &str, later: bool, stream: bool) -> Result<String, LegFailure> {
        let options = serde_json::json!({ "orbital": "Main", "event": "INIT", "route": "/chat", "mount": [{ "trait": "Thread", "event": "INIT" }], "clientId": who, "client": true, "wire": true, "stream": stream });
        let Value::Object(options) = serde_json::from_value::<Value>(options).unwrap() else { panic!("a leg's options are a record") };
        let payload = Value::Object(Default::default());
        let answered = if later {
            let (tx, rx) = std::sync::mpsc::channel();
            host.request_answer_later(&payload, &options, Posted::default(), Box::new(move |answered| { let _ = tx.send(answered); }));
            rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the opening is answered")
        } else {
            host.request_answer(&payload, &options)
        };
        answered.map(|answer| orbital_core::json_value::value_to_json(&answer).to_string())
    }

    #[test]
    fn a_page_opened_on_rows_judged_by_membership_is_answered_with_them() {
        let host = chat_host();
        for (later, stream) in [(true, false), (true, true), (false, false)] {
            let told = chat_opened(&host, "ann", later, stream).unwrap_or_else(|(message, code, _)| panic!("refused with {code}: {message}"));
            assert!(told.contains("earlier"), "later {later}, stream {stream}: {told}");
        }
    }

    #[test]
    fn a_page_opened_on_rows_of_the_hosts_own_store_judged_by_membership_is_answered_with_them() {
        let host = chat_host_on(false);
        for later in [true, false] {
            let told = chat_opened(&host, "ann", later, false).unwrap_or_else(|(message, code, _)| panic!("refused with {code}: {message}"));
            assert!(told.contains("earlier"), "later {later}: {told}");
            let told = chat_opened(&host, "bob", later, false).unwrap_or_else(|(message, code, _)| panic!("refused with {code}: {message}"));
            assert!(!told.contains("earlier"), "control, later {later}: {told}");
        }
    }

    /// What `who`'s open stream reads of a saved message pushed to every client.
    fn chat_pushed(host: &Arc<Host>, who: &str) -> String {
        chat_opened(host, who, true, false).unwrap_or_else(|(message, code, _)| panic!("refused with {code}: {message}"));
        let mut stream = host.kernel.open_live_stream(who, None).expect("the stream opens");
        let source = serde_json::json!({ "orbital": "Main", "trait": "Thread" });
        let row = serde_json::json!({ "id": "x1", "channel": "c1", "sender": "ann", "content": "pushed", "$rowOf": "ChatMessage" });
        for payload in [serde_json::json!({ "data": [row] }), serde_json::json!({ "note": "last" })] {
            let item = serde_json::json!({ "event": "LOADED", "source": source, "payload": payload, "target": "peers", "originClientId": "someone-else" });
            host.broadcast_live(serde_json::from_value(item).expect("a live item"));
        }
        let (mut read, deadline) = (String::new(), std::time::Instant::now() + std::time::Duration::from_secs(10));
        while !read.contains("last") {
            assert!(std::time::Instant::now() < deadline, "the stream never read the last item: {read}");
            match stream.next(&host.kernel).expect("the items are judged") {
                Some(frame) => read.push_str(&serde_json::to_string(&frame.item).unwrap()),
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        read
    }

    #[test]
    fn a_pushed_message_reaches_a_member_and_no_one_else() {
        for driven in [true, false] {
            let host = chat_host_on(driven);
            assert!(chat_pushed(&host, "ann").contains("pushed"), "driven {driven}: a member reads it");
            assert!(!chat_pushed(&host, "bob").contains("pushed"), "driven {driven}: control, a non-member does not");
        }
    }

    #[test]
    fn control_a_page_opened_by_a_non_member_is_answered_without_the_rows() {
        let host = chat_host();
        for (later, stream) in [(true, false), (true, true), (false, false)] {
            let told = chat_opened(&host, "bob", later, stream).unwrap_or_else(|(message, code, _)| panic!("refused with {code}: {message}"));
            assert!(!told.contains("earlier"), "later {later}, stream {stream}: {told}");
        }
    }

    /// `held` keeps the store driver's read waiting, `tick` the read `Clock`'s step completes on.
    #[cfg(unix)]
    struct ReadGate {
        held: Arc<std::sync::atomic::AtomicBool>,
        tick: Arc<std::sync::atomic::AtomicBool>,
        verdict: std::path::PathBuf,
    }

    /// A named pipe made at `pipe`: a read of it waits while the answered flag is set.
    #[cfg(unix)]
    fn gated_pipe(pipe: &std::path::Path) -> Arc<std::sync::atomic::AtomicBool> {
        assert!(std::process::Command::new("mkfifo").arg(pipe).status().expect("mkfifo runs").success(), "mkfifo failed at {pipe:?}");
        let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (feeding, fed) = (Arc::clone(&held), pipe.to_path_buf());
        // Opening for write waits for a reader; the reader's read ends only when this end closes.
        std::thread::spawn(move || {
            while let Ok(end) = std::fs::OpenOptions::new().write(true).open(&fed) {
                while feeding.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                drop(end);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        held
    }

    /// `ann`'s chat where only the memberships are the driver's. `SAVE` writes a
    /// message in the host's own store, answers it as a row judged by `@held`, and has `Clock` complete a keyed read
    /// later, which pushes a frame to the asking session.
    #[cfg(unix)]
    fn gated_chat_host() -> (Arc<Host>, ReadGate) {
        let dir = scratch_dir();
        let (pipe, verdict, tick) = (dir.join("gate"), dir.join("verdict"), dir.join("tick"));
        std::fs::write(&verdict, "ok").unwrap();
        let (held, tick_held) = (gated_pipe(&pipe), gated_pipe(&tick));

        let fields = |names: &[&str]| names.iter().map(|name| serde_json::json!({ "name": name, "type": "string" })).collect::<Vec<_>>();
        let mut member = fields(&["id", "channel"]);
        member.push(serde_json::json!({ "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }));
        let arm = |from: &str, to: &str, event: &str, effects: serde_json::Value| serde_json::json!({ "from": from, "to": to, "event": event, "effects": effects });
        let read = |path: &std::path::Path, ok: &str, failed: &str| serde_json::json!(["os/read-file", path.to_str().unwrap(), { "key": "@payload.key", "emit": { "success": ok, "failure": failed } }]);
        let list = serde_json::json!([["set", "@entity.collection", "@payload.collection"], read(&pipe, "GATE_OPEN", "FILE_FAILED")]);
        let held_read = serde_json::json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]]);
        let saved = serde_json::json!({ "id": "x2", "channel": "c1", "sender": "ann", "content": "saved" });
        let program = serde_json::json!({
            "name": "chat", "typeContractVersion": 1,
            "osGrants": { "fs": [{ "glob": pipe.to_str().unwrap(), "modes": ["read"] }, { "glob": verdict.to_str().unwrap(), "modes": ["read"] }, { "glob": tick.to_str().unwrap(), "modes": ["read"] }] },
            "orbitals": [
                { "name": "Main",
                  "entity": { "name": "ChatMessage", "persistence": "persistent", "collection": "chatmessages", "read_policy": held_read, "create_policy": true, "update_policy": false, "delete_policy": false, "fields": fields(&["id", "channel", "sender", "content"]) },
                  "auxiliaryEntities": [
                      { "name": "ChannelMember", "persistence": "persistent", "store": "Rows", "collection": "channelmembers", "read_policy": true, "create_policy": false, "update_policy": false, "delete_policy": false, "fields": member },
                      { "name": "Tick", "persistence": "runtime", "fields": fields(&["id", "seen"]) }],
                  "traits": [
                      { "name": "Thread", "linkedEntity": "ChatMessage",
                        "emits": [{ "event": "LOADED", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "ChatMessage" }] }, { "event": "FAILED" }, { "event": "SAVED" }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                            "events": [{ "key": "INIT", "name": "INIT" }, { "key": "SAVE", "name": "SAVE", "input": true }, { "key": "LOADED", "name": "LOADED" }, { "key": "FAILED", "name": "FAILED" }],
                            "transitions": [arm("idle", "idle", "INIT", serde_json::json!([])),
                                arm("idle", "idle", "SAVE", serde_json::json!([["persist", "create", "ChatMessage", saved], ["emit", "LOADED", { "data": [saved] }], ["emit", "SAVED", {}]]))] } },
                      { "name": "List", "linkedEntity": "ChatMessage", "dispatch": "client",
                        "listens": [{ "event": "LOADED", "triggers": "LOADED", "source": { "kind": "trait", "trait": "Thread" } }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "LOADED", "name": "LOADED" }], "transitions": [{ "from": "idle", "to": "idle", "event": "LOADED" }] } },
                      { "name": "Clock", "linkedEntity": "Tick",
                        "listens": [{ "event": "SAVED", "triggers": "TICK", "source": { "kind": "trait", "trait": "Thread" } }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ticked" }],
                            "events": [{ "key": "TICK", "name": "TICK" }, { "key": "TICKED", "name": "TICKED" }],
                            "transitions": [
                                arm("idle", "idle", "TICK", serde_json::json!([["os/read-file", tick.to_str().unwrap(), { "key": "tick", "emit": { "success": "TICKED", "failure": "TICKED" } }]])),
                                arm("idle", "ticked", "TICKED", serde_json::json!([["set", "@entity.seen", "ticked"]]))] } }],
                  "pages": [{ "name": "Chat", "path": "/chat", "traits": [{ "ref": "Thread" }, { "ref": "List" }, { "ref": "Clock" }] }] },
                { "name": "Rows", "pages": [],
                  "entity": { "name": "Flight", "persistence": "runtime", "fields": fields(&["id", "collection"]) },
                  "traits": [{ "name": "RowsDriver", "linkedEntity": "Flight", "stateMachine": {
                      "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "ROWS_QUERY", "name": "ROWS_QUERY" }, { "key": "GATE_OPEN", "name": "GATE_OPEN" }, { "key": "FILE_READ", "name": "FILE_READ" }, { "key": "FILE_FAILED", "name": "FILE_FAILED" }],
                      "emits": [{ "event": "ROWS_LISTED" }, { "event": "STORE_UNSUPPORTED" }, { "event": "STORE_FAILED" }],
                      "transitions": [
                          arm("ready", "ready", "ROW_LIST", list),
                          arm("ready", "ready", "ROWS_QUERY", serde_json::json!([["emit", "STORE_UNSUPPORTED", { "key": "@payload.key", "reason": "lists only" }]])),
                          arm("ready", "ready", "GATE_OPEN", serde_json::json!([read(&verdict, "FILE_READ", "FILE_FAILED")])),
                          arm("ready", "ready", "FILE_READ", serde_json::json!([["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": ["list", { "id": "m1", "channel": "c1", "member": "ann" }] }]])),
                          arm("ready", "ready", "FILE_FAILED", serde_json::json!([["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]]))] } }] }
            ]
        });
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(signing_program()).unwrap();
        host.register_schema(serde_json::from_value(program).expect("the program parses")).unwrap();
        sign_in(&host, "ann", "ann");
        (host, ReadGate { held, tick: tick_held, verdict })
    }

    type ToldAnswer = std::sync::mpsc::Receiver<Result<Value, LegFailure>>;

    fn ask_save(host: &Arc<Host>) -> ToldAnswer {
        let options = serde_json::json!({ "orbital": "Main", "targetTrait": "Thread", "event": "SAVE", "clientId": "ann", "client": true, "wire": true });
        let Value::Object(options) = serde_json::from_value::<Value>(options).unwrap() else { panic!("a leg's options are a record") };
        let (tx, rx) = std::sync::mpsc::channel();
        host.request_answer_later(&Value::Object(Default::default()), &options, Posted::default(), Box::new(move |answered| { let _ = tx.send(answered); }));
        rx
    }

    /// Each item's frame versions `(from, to)` (`None`: no frames) and its text.
    type StreamRead = Vec<(Option<(u64, u64)>, String)>;

    /// Reads the stream for `window`, or until it sent a frame-carrying push when `until_push`.
    fn read_stream(host: &Host, stream: &mut orbital_core::runtime::kernel::LiveStream, window: std::time::Duration, until_push: bool) -> StreamRead {
        let (mut read, deadline) = (Vec::new(), std::time::Instant::now() + window);
        while std::time::Instant::now() < deadline {
            match stream.next(&host.kernel).expect("the items are judged") {
                Some(frame) => {
                    let span = frame.item.dispatch.as_ref().and_then(|d| d.response.frames.as_ref()).map(|f| (f.from, f.to));
                    read.push((span, serde_json::to_string(&frame.item).unwrap()));
                    if until_push && span.is_some() {
                        break;
                    }
                }
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        read
    }

    fn wait_until(never: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{never}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn wait_for_tick(host: &Host) {
        wait_until("the step after the request never ran, so no push was made", || host.kernel.host_turn(Some("ann")).snapshot_trait("Clock", None).state == "ticked");
    }

    /// `ann` saves with her page and stream open; `hold` keeps the answer's membership read waiting until the step
    /// after it has committed; `refuse` has the driver fail that read. That step completes only once the answer is
    /// sealed (`hold`) or told, so its push is always the one sealed after.
    #[cfg(unix)]
    fn save_then_push(hold: bool, refuse: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        let (host, gate) = gated_chat_host();
        let opened = chat_opened(&host, "ann", true, false).unwrap_or_else(|(message, code, _)| panic!("the page was refused with {code}: {message}"));
        let opened: serde_json::Value = serde_json::from_str(&opened).unwrap();
        let mounted = opened["frames"]["to"].as_u64().unwrap_or_else(|| panic!("the opening carries no frame versions: {opened}"));
        let mut stream = host.kernel.open_live_stream("ann", None).expect("the stream opens");
        read_stream(&host, &mut stream, std::time::Duration::from_millis(200), false);
        gate.held.store(hold, SeqCst);
        gate.tick.store(true, SeqCst);
        if refuse {
            std::fs::remove_file(&gate.verdict).unwrap();
        }
        let answer = ask_save(&host);
        let mut early = Vec::new();
        if hold {
            wait_until("the answer was not sealed while its membership read was held", || host.kernel.host_turn(Some("ann")).frames_since(0).is_some_and(|delta| delta.to > mounted));
            gate.tick.store(false, SeqCst);
            wait_for_tick(&host);
            early = read_stream(&host, &mut stream, std::time::Duration::from_millis(500), false);
            let told = answer.try_recv();
            assert!(told.is_err(), "the answer was told while its membership read was held: {:?}", told.map(|t| t.map(|v| orbital_core::json_value::value_to_json(&v).to_string()).map_err(|e| e.0)));
            gate.held.store(false, SeqCst);
        }
        let told = answer.recv_timeout(std::time::Duration::from_secs(10)).expect("the request is answered");
        gate.tick.store(false, SeqCst);
        let answered = match told {
            Ok(value) => {
                let value = orbital_core::json_value::value_to_json(&value);
                assert!(!refuse, "the failed membership read was answered: {value}");
                assert!(value.to_string().contains("saved"), "a member is answered the saved row: {value}");
                let versions = value["frames"]["from"].as_u64().zip(value["frames"]["to"].as_u64());
                Some(versions.unwrap_or_else(|| panic!("the answer carries no frame versions: {value}")))
            }
            Err((message, code, _)) => {
                assert!(refuse, "refused with {code}: {message}");
                None
            }
        };
        // Versions order the stream: what left before the answer was told ends at or before the answer's frames. A refusal
        // names no versions, and nothing sealed after it may leave before it.
        match answered {
            Some((from, _)) => assert!(early.iter().filter_map(|(span, _)| *span).all(|(_, to)| to <= from), "a push sealed after the answer left before it (its frames start at {from}): {early:?}"),
            None => assert!(early.iter().all(|(span, _)| span.is_none()), "a push sealed after the refused answer left before the refusal: {early:?}"),
        }
        let mut read = early;
        read.extend(read_stream(&host, &mut stream, std::time::Duration::from_secs(10), true));
        assert!(read.iter().all(|(_, text)| !text.contains("resync")), "the stream asked for a resync: {read:?}");
        assert!(read.iter().any(|(span, _)| span.is_some_and(|(from, _)| answered.is_none_or(|(_, end)| from >= end))), "no push followed the answer (its frames are {answered:?}): {read:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_push_sealed_after_an_answer_waiting_on_its_judgement_follows_the_answer() {
        save_then_push(true, false);
    }

    #[cfg(unix)]
    #[test]
    fn a_push_sealed_after_an_answer_whose_judgement_is_refused_follows_the_refusal() {
        save_then_push(true, true);
    }

    #[cfg(unix)]
    #[test]
    fn control_a_push_follows_an_answer_judged_at_once() {
        save_then_push(false, false);
    }

    #[cfg(unix)]
    #[test]
    fn a_judgement_waiting_on_a_silent_driver_does_not_keep_the_kernel_alive() {
        let (host, gate) = gated_chat_host();
        gate.held.store(true, std::sync::atomic::Ordering::SeqCst);
        let answer = ask_save(&host);
        let early = answer.recv_timeout(std::time::Duration::from_millis(500));
        assert!(matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)), "the answer did not wait for the driver: {:?}", early.map(|told| told.map(|value| orbital_core::json_value::value_to_json(&value).to_string()).map_err(|(message, code, _)| format!("{code}: {message}"))));
        let kernel = Arc::downgrade(&host.kernel);
        drop(host);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while kernel.upgrade().is_some() {
            assert!(std::time::Instant::now() < deadline, "the kernel still has {} holders 5 s after its host was dropped", kernel.strong_count());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        match answer.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Err(_)) => {}
            Ok(Ok(value)) => panic!("answered although no membership was read: {}", orbital_core::json_value::value_to_json(&value)),
            Err(lost) => panic!("the pending answer was never told: {lost:?}"),
        }
    }

    fn topic_host() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(topic_program()).unwrap();
        runtime
    }

    #[test]
    fn a_tabs_server_trait_frame_is_not_overwritten_by_another_tabs_dispatch() {
        let runtime = topic_host();
        topic_dispatch(&runtime, "SET_TOPIC", Some("app"), "tab-a");
        topic_dispatch(&runtime, "SET_TOPIC", Some("cli"), "tab-b");
        topic_dispatch(&runtime, "READ_BACK", None, "tab-a");
        let read = view_of(&runtime, "Topics", "Viewer", "tab-a");
        assert_eq!(read["Viewer"]["seen"], "app", "tab-b's write reached tab-a's frame: {read}");
    }

    #[test]
    fn control_one_tab_reads_back_its_own_last_write() {
        let runtime = topic_host();
        topic_dispatch(&runtime, "SET_TOPIC", Some("app"), "tab-a");
        topic_dispatch(&runtime, "READ_BACK", None, "tab-a");
        let read = view_of(&runtime, "Topics", "Viewer", "tab-a");
        assert_eq!(read["Viewer"]["seen"], "app", "{read}");
    }
    fn handoff_program() -> orbital_core::OrbitalSchema {
        let machine = |events: serde_json::Value, arms: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": arms });
        serde_json::from_value(serde_json::json!({
            "name": "Handoff",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Handoff",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Source", "linkedEntity": "Job", "stateMachine": machine(
                        serde_json::json!([{ "key": "GO", "name": "Go" }]),
                        serde_json::json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                            ["emit", "HANDOFF", { "blob": "server-only-payload" }], ["emit", "PAINT", { "label": "for-the-client" }]] }])) },
                    { "name": "Sink", "linkedEntity": "Job",
                      "listens": [{ "event": "HANDOFF", "triggers": "TAKE", "source": { "kind": "trait", "trait": "Source" } }],
                      "stateMachine": machine(serde_json::json!([{ "key": "TAKE", "name": "Take" }]), serde_json::json!([{ "from": "idle", "to": "idle", "event": "TAKE", "effects": [] }])) },
                    { "name": "Painter", "linkedEntity": "Job", "dispatch": "client",
                      "listens": [{ "event": "PAINT", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Source" } }],
                      "stateMachine": machine(serde_json::json!([{ "key": "SHOW", "name": "Show" }]), serde_json::json!([{ "from": "idle", "to": "idle", "event": "SHOW", "effects": [] }])) }
                ]
            }]
        }))
        .expect("the program parses")
    }

    fn handoff_answer(wire: bool) -> Vec<String> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(handoff_program()).unwrap();
        let answer = dispatch_request(&runtime, serde_json::json!({ "wire": wire, "client": false, "orbital": "Handoff", "targetTrait": "Source", "event": "GO" })).unwrap();
        answer["emittedEvents"].as_array().unwrap().iter().map(|e| e["event"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_wire_answer_drops_an_emit_only_server_traits_listen_to() {
        let emitted = handoff_answer(true);
        assert!(!emitted.contains(&"HANDOFF".to_string()), "{emitted:?}");
    }

    #[test]
    fn control_a_wire_answer_keeps_an_emit_a_client_trait_listens_to() {
        assert!(handoff_answer(true).contains(&"PAINT".to_string()));
    }

    #[test]
    fn control_a_request_that_is_not_for_a_browser_keeps_every_emit() {
        let emitted = handoff_answer(false);
        assert!(emitted.contains(&"HANDOFF".to_string()) && emitted.contains(&"PAINT".to_string()), "{emitted:?}");
    }

    #[test]
    fn a_pushed_server_trait_completion_drops_its_server_only_emits_and_its_payload() {
        let dir = scratch_dir();
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(deferred_reader(&dir)).unwrap();
        let mut live = runtime.subscribe_live();
        mount_session(&runtime, "tab-1");
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Reader", "targetTrait": "Files", "event": "READ", "clientId": "tab-1" })).unwrap();
        let items = items_of(&mut live, "READ_DONE");
        assert_eq!(items.len(), 1, "{items:?}");
        let frame = serde_json::to_value(items[0].frame_value().unwrap()).unwrap();
        assert!(frame["request"].get("payload").is_none(), "the completion payload rode the push: {frame}");
        assert!(frame["response"]["emittedEvents"].as_array().is_none_or(|e| e.iter().all(|e| e["event"] != "SEEN")), "SEEN has no client listener: {frame}");
    }
    fn card_program(persistence: &str) -> orbital_core::OrbitalSchema {
        serde_json::from_value(serde_json::json!({
            "name": "Cards",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Cards",
                "entity": { "name": "Card", "persistence": persistence, "read_policy": if persistence == "persistent" { serde_json::json!(true) } else { serde_json::Value::Null }, "create_policy": if persistence == "persistent" { serde_json::json!(true) } else { serde_json::Value::Null }, "update_policy": if persistence == "persistent" { serde_json::json!(true) } else { serde_json::Value::Null }, "delete_policy": if persistence == "persistent" { serde_json::json!(true) } else { serde_json::Value::Null }, "fields": [{ "name": "id", "type": "string" }, { "name": "label", "type": "string" }] },
                "traits": [{
                    "name": "Deck", "linkedEntity": "Card",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "SAVE", "name": "Save" }, { "key": "LIST", "name": "List" }, { "key": "L", "name": "Listed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Card", { "id": "c1", "label": "x" }]] },
                            { "from": "idle", "to": "idle", "event": "LIST", "effects": [["fetch", "Card", { "emit": { "success": "L" } }]] }
                        ]
                    }
                }]
            }]
        }))
        .expect("the program parses")
    }

    fn listed_card_ids(persistence: &str) -> Vec<String> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(card_program(persistence)).unwrap();
        dispatch_request(&runtime, serde_json::json!({ "orbital": "Cards", "targetTrait": "Deck", "event": "SAVE" })).unwrap();
        let listed = dispatch_request(&runtime, serde_json::json!({ "orbital": "Cards", "targetTrait": "Deck", "event": "LIST" })).unwrap();
        let rows = listed["data"]["Card"].as_array().cloned().unwrap_or_default();
        rows.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect()
    }

    #[test]
    fn a_runtime_entity_created_by_one_dispatch_is_listed_by_the_next() {
        assert_eq!(listed_card_ids("runtime"), ["c1"]);
    }

    #[test]
    fn control_a_persistent_entity_created_by_one_dispatch_is_listed_by_the_next() {
        assert_eq!(listed_card_ids("persistent"), ["c1"]);
    }

    fn session_program(shared: bool) -> orbital_core::OrbitalSchema {
        let machine = |events: serde_json::Value, arms: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": arms });
        let arm = |event: &str, effects: serde_json::Value| serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
        serde_json::from_value(serde_json::json!({
            "name": "Sessions",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Sessions",
                "entity": { "name": "Topic", "persistence": "runtime", "shared": shared, "fields": [
                    { "name": "id", "type": "string" }, { "name": "topic", "type": "string", "default": "" }, { "name": "seen", "type": "string", "default": "" }] },
                "traits": [
                    { "name": "Viewer", "linkedEntity": "Topic", "stateMachine": machine(
                        serde_json::json!([{ "key": "SET_TOPIC", "name": "Set", "payloadSchema": [{ "name": "topic", "type": "string", "required": true }] },
                            { "key": "READ_BACK", "name": "Read" }, { "key": "OPEN", "name": "Open" }, { "key": "CLOSE_FEED", "name": "Close feed" }, { "key": "ITEM", "name": "Item" }, { "key": "LIVE_FAILED", "name": "Failed" }]),
                        serde_json::json!([
                            arm("SET_TOPIC", serde_json::json!([["set", "@entity.topic", "@payload.topic"]])),
                            arm("READ_BACK", serde_json::json!([["set", "@entity.seen", "@entity.topic"]])),
                            arm("OPEN", serde_json::json!([["program/live", {}, { "key": "feed", "emit": { "onMessage": "ITEM", "failure": "LIVE_FAILED" } }]])),
                            arm("CLOSE_FEED", serde_json::json!([["cancel-call", "feed"]])),
                            arm("ITEM", serde_json::json!([])),
                            arm("LIVE_FAILED", serde_json::json!([]))])) },
                    { "name": "Sibling", "linkedEntity": "Topic", "stateMachine": machine(
                        serde_json::json!([{ "key": "PEEK", "name": "Peek" }]),
                        serde_json::json!([arm("PEEK", serde_json::json!([["set", "@entity.seen", "@entity.topic"]]))])) }
                ]
            }]
        }))
        .expect("the program parses")
    }

    fn session_host(shared: bool) -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(session_program(shared)).unwrap();
        runtime
    }

    fn session_dispatch(runtime: &Host, trait_name: &str, event: &str, topic: Option<&str>, extra: serde_json::Value) -> Result<serde_json::Value, (String, serde_json::Value)> {
        let mut options = serde_json::json!({ "orbital": "Sessions", "targetTrait": trait_name, "event": event });
        if let (serde_json::Value::Object(options), serde_json::Value::Object(extra)) = (&mut options, extra) {
            options.extend(extra);
        }
        let payload = topic.map_or(serde_json::json!({}), |t| serde_json::json!({ "topic": t }));
        let args: Vec<Value> = [serde_json::json!(format!("Sessions.{trait_name}.{event}")), payload, options]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args)
            .map(|v| orbital_core::json_value::value_to_json(&v))
            .map_err(|f| (f.message, serde_json::Value::Array(f.errors.iter().map(orbital_core::json_value::value_to_json).collect())))
    }

    fn as_tab(tab: &str) -> serde_json::Value {
        serde_json::json!({ "clientId": tab })
    }

    fn seen_by(runtime: &Host, trait_name: &str, event: &str, tab: &str) -> serde_json::Value {
        let answer = session_dispatch(runtime, trait_name, event, None, as_tab(tab)).expect("the dispatch runs");
        let _ = answer;
        let view = view_of(runtime, "Sessions", "Viewer", tab);
        view.get(trait_name).or_else(|| view.get("$shared::Topic")).map_or(serde_json::Value::Null, |frame| frame["seen"].clone())
    }

    fn open_client_stream(runtime: &Host, tab: &str) -> orbital_core::runtime::native_host::SubstrateSource {
        let Value::Object(options) = serde_json::from_value(serde_json::json!({ "clientId": tab })).unwrap() else { panic!("options") };
        runtime.substrate.live_source("program/live", &[Value::Object(options)], &Default::default()).expect("the client's live stream")
    }

    #[test]
    fn control_a_sessions_frame_is_kept_while_its_live_stream_is_open() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        let _stream = open_client_stream(&runtime, "tab-a");
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "app");
    }

    #[test]
    fn control_a_client_whose_stream_never_opened_keeps_its_frame() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "app");
    }

    #[test]
    fn a_request_naming_no_client_is_its_own_scratch_session() {
        let runtime = session_host(false);
        let wire = serde_json::json!({ "wire": true });
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), wire.clone()).unwrap();
        let read = session_dispatch(&runtime, "Viewer", "READ_BACK", None, wire).unwrap();
        assert_ne!(frames_in(&read)["Viewer"]["seen"], "app", "a clientId-less request left a frame behind");
        owner_work_drained(&runtime);
        assert!(runtime.kernel.frame_sessions().is_empty(), "a scratch session outlived its dispatch: {:?}", runtime.kernel.frame_sessions());
    }

    #[test]
    fn an_outside_ask_naming_no_client_and_no_wire_is_its_own_scratch_session() {
        let runtime = session_host(false);
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), serde_json::json!({})).unwrap();
        let read = session_dispatch(&runtime, "Viewer", "READ_BACK", None, serde_json::json!({})).unwrap();
        assert_ne!(frames_in(&read)["Viewer"]["seen"], "app", "an ask naming no client left a frame behind");
        owner_work_drained(&runtime);
        assert!(runtime.kernel.frame_sessions().is_empty(), "a scratch session outlived its dispatch: {:?}", runtime.kernel.frame_sessions());
    }

    #[test]
    fn control_a_request_naming_a_client_keeps_its_frame_across_requests() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "app");
    }

    #[test]
    fn a_shared_entitys_frame_is_one_per_session_across_its_bound_traits() {
        let runtime = session_host(true);
        mount_session(&runtime, "tab-a");
        mount_session(&runtime, "tab-b");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        assert_eq!(seen_by(&runtime, "Sibling", "PEEK", "tab-a"), "app", "a sibling in the same session reads the shared frame");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("cli"), as_tab("tab-b")).unwrap();
        assert_eq!(seen_by(&runtime, "Sibling", "PEEK", "tab-a"), "app", "another session's write reached this session's shared frame");
        assert_eq!(seen_by(&runtime, "Sibling", "PEEK", "tab-b"), "cli");
    }

    #[test]
    fn a_mount_seeds_the_frames_of_the_session_that_mounted() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        let mounted = session_dispatch(&runtime, "Viewer", "INIT", None, serde_json::json!({ "clientId": "tab-b", "mount": [{ "trait": "Viewer", "event": "INIT" }] })).unwrap();
        assert_eq!(frames_in(&mounted)["Viewer"]["topic"], "", "tab-b's mount was seeded from tab-a's frame: {mounted}");
    }

    fn stepper_host() -> Arc<Host> {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(serde_json::json!({
            "name": "Steps",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Steps",
                "entity": { "name": "Step", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Stepper", "linkedEntity": "Step",
                    "stateMachine": {
                        "states": [{ "name": "a", "isInitial": true }, { "name": "b" }],
                        "events": [{ "key": "ADVANCE", "name": "Advance" }, { "key": "INIT", "name": "Init" }, { "key": "PING", "name": "Ping" }],
                        "transitions": [
                            { "from": "a", "to": "b", "event": "ADVANCE", "effects": [] },
                            { "from": "a", "to": "a", "event": "INIT", "effects": [] }
                        ]
                    }
                }]
            }]
        })).expect("the program parses")).unwrap();
        runtime
    }

    fn step(runtime: &Host, event: &str, tab: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut options = serde_json::json!({ "orbital": "Steps", "targetTrait": "Stepper", "event": event, "clientId": tab });
        if let (serde_json::Value::Object(options), serde_json::Value::Object(extra)) = (&mut options, extra) {
            options.extend(extra);
        }
        let args: Vec<Value> = [serde_json::json!(format!("Steps.Stepper.{event}")), serde_json::json!({}), options]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        let answer = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).expect("the dispatch runs");
        orbital_core::json_value::value_to_json(&answer)
    }

    #[test]
    fn a_tabs_trait_state_is_not_moved_by_another_tabs_transition() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-b");
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-b", serde_json::json!({}));
        let own = step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        assert_eq!(own["transitioned"], true, "tab-a was moved by tab-b's transition: {own}");
        assert_eq!(own["states"]["Stepper"], "b");
    }

    #[test]
    fn control_the_same_tab_sees_its_own_transition() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        let again = step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        assert_eq!(again["transitioned"], false, "{again}");
        assert_eq!(again["states"]["Stepper"], "b");
    }

    #[test]
    fn a_held_state_echo_names_the_requesting_tabs_state() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-b");
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-b", serde_json::json!({}));
        let quiet = step(&runtime, "PING", "tab-a", serde_json::json!({}));
        assert_eq!(quiet["states"]["Stepper"], "a", "{quiet}");
        let own = step(&runtime, "PING", "tab-b", serde_json::json!({}));
        assert_eq!(own["states"]["Stepper"], "b", "control: tab-b holds its own state: {own}");
    }

    #[test]
    fn a_mount_runs_from_the_state_of_the_session_that_mounts() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        let mounted = step(&runtime, "INIT", "tab-b", serde_json::json!({ "mount": [{ "trait": "Stepper", "event": "INIT" }] }));
        assert_eq!(mounted["transitioned"], true, "tab-b's mount saw tab-a's state: {mounted}");
    }

    #[test]
    fn a_scratch_request_leaves_no_trait_state_behind() {
        let runtime = stepper_host();
        let before = runtime.kernel.stats().active_instances;
        let wire = serde_json::json!({ "wire": true });
        let args: Vec<Value> = [serde_json::json!("Steps.Stepper.ADVANCE"), serde_json::json!({}), serde_json::json!({ "orbital": "Steps", "targetTrait": "Stepper", "event": "ADVANCE", "wire": wire["wire"] })]
            .iter()
            .map(|a| serde_json::from_value(a.clone()).unwrap())
            .collect();
        orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/dispatch", &args).expect("the dispatch runs");
        assert_eq!(runtime.kernel.stats().active_instances, before, "a scratch session's trait instance outlived its dispatch");
    }

    fn revive_host() -> Arc<Host> {
        revive_host_painting(true)
    }

    fn revive_host_painting(topic_painted: bool) -> Arc<Host> {
        let mut program = serde_json::to_value(session_program(false)).unwrap();
        let viewer = &mut program["orbitals"][0]["traits"][0]["stateMachine"];
        viewer["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "INIT", "name": "Init" }));
        viewer["transitions"].as_array_mut().unwrap().push(serde_json::json!(
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.topic", "from-init"]] }));
        // The browser paints `topic`, so its copy of the field is one a stateful host folds (EXEC-DIST-11).
        if topic_painted {
            viewer["transitions"][0]["effects"].as_array_mut().unwrap().push(serde_json::json!(["render-ui", "main", { "type": "typography", "content": "@entity.topic" }]));
        }
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        runtime
    }

    fn reconnect_mount(runtime: &Host, tab: &str, carried: Option<serde_json::Value>) -> Result<serde_json::Value, (String, serde_json::Value)> {
        let mut extra = serde_json::json!({ "clientId": tab, "mount": [{ "trait": "Viewer", "event": "INIT" }] });
        if let (Some(carried), serde_json::Value::Object(extra)) = (carried, &mut extra) {
            extra.insert("traits".to_string(), serde_json::json!([{ "trait": "Viewer", "from": "idle" }]));
            extra.insert("entityByTrait".to_string(), serde_json::json!({ "Viewer": carried }));
        }
        session_dispatch(runtime, "Viewer", "INIT", None, extra)
    }

    /// A served session's end is a message to its owner (EXEC-DIST-9): wait for the owners' work to drain.
    fn owner_work_drained(runtime: &Host) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while runtime.kernel.owner_work_in_flight() {
            assert!(std::time::Instant::now() < deadline, "the owners' work never drained");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn a_sessions_frame_is_freed_once_its_live_stream_drops_and_it_is_quiet() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        let stream = open_client_stream(&runtime, "tab-a");
        assert!(runtime.kernel.frame_sessions().contains(&"tab-a".to_string()), "control: the frame exists while the stream is open");
        drop(stream);
        owner_work_drained(&runtime);
        assert!(!runtime.kernel.frame_sessions().contains(&"tab-a".to_string()), "the ended quiet session's frame was kept");
    }

    #[test]
    fn a_sessions_trait_state_is_freed_with_its_frames() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        let held = runtime.kernel.stats().active_instances;
        let Value::Object(options) = serde_json::from_value(serde_json::json!({ "clientId": "tab-a" })).unwrap() else { panic!("options") };
        let stream = runtime.substrate.live_source("program/live", &[Value::Object(options)], &Default::default()).expect("the client's live stream");
        drop(stream);
        owner_work_drained(&runtime);
        assert!(runtime.kernel.stats().active_instances < held, "the ended session's trait instance was kept");
    }

    /// A watch on the program is no work owed to the session that opened it (EXEC-DIST-9).
    #[test]
    fn a_session_whose_stream_closed_ends_while_its_watch_on_the_program_is_open() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        session_dispatch(&runtime, "Viewer", "OPEN", None, as_tab("tab-a")).unwrap();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        assert!(!runtime.kernel.frame_sessions().contains(&"tab-a".to_string()), "an open watch kept the session");
    }

    #[test]
    fn a_session_is_freed_once_the_subscription_it_held_has_been_cancelled() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        session_dispatch(&runtime, "Viewer", "OPEN", None, as_tab("tab-a")).unwrap();
        session_dispatch(&runtime, "Viewer", "CLOSE_FEED", None, as_tab("tab-a")).unwrap();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        assert!(!runtime.kernel.frame_sessions().contains(&"tab-a".to_string()), "a quiet session stayed");
    }

    #[test]
    fn a_request_to_a_freed_session_is_refused_with_a_named_error_and_never_rebuilt_from_defaults() {
        let runtime = session_host(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        let (_, errors) = session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("tab-a")).unwrap_err();
        assert_eq!(errors[0]["code"], "SESSION_ENDED", "{errors}");
        assert_eq!(errors[0]["status"], 409, "{errors}");
    }

    #[test]
    fn a_request_naming_a_reserved_session_is_refused_400_not_session_ended() {
        let runtime = session_host(false);
        let (_, errors) = session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("$program")).unwrap_err();
        assert_eq!((errors[0]["code"].as_str(), errors[0]["status"].as_u64()), (Some("INVALID_REQUEST"), Some(400)), "{errors}");
    }

    fn expiring_session_host(expiry: Option<std::time::Duration>) -> Arc<Host> {
        let config = HostConfig { unconnected_session_expiry: expiry, ..HostConfig::default() };
        let runtime = Host::with_config(Arc::new(DriverAdapter::memory()), config).shared();
        runtime.register_schema(session_program(false)).unwrap();
        runtime
    }

    /// The native twin of `exec_dist_9_a_session_whose_stream_never_opened_is_freed_once_quiet_past_the_hosts_expiry`
    /// (G-CROSS-590): the host's declared expiry frees a stream-less session on its tick pass.
    #[test]
    fn a_session_whose_stream_never_opened_is_freed_on_the_tick_pass_past_the_declared_expiry() {
        let runtime = expiring_session_host(Some(std::time::Duration::from_millis(30)));
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        assert!(runtime.kernel.frame_sessions().contains(&"tab-a".to_string()), "kept inside the expiry");
        std::thread::sleep(std::time::Duration::from_millis(60));
        runtime.kernel().due_ticks_at(1000, || orbital_core::Calendar::at(runtime.kernel().clock_now() as i64));
        owner_work_drained(&runtime);
        let (_, errors) = session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("tab-a")).unwrap_err();
        assert_eq!(errors[0]["code"], "SESSION_ENDED", "{errors}");
    }

    #[test]
    fn control_without_a_declared_expiry_a_stream_less_session_is_kept() {
        let runtime = expiring_session_host(None);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        runtime.kernel().due_ticks_at(1000, || orbital_core::Calendar::at(runtime.kernel().clock_now() as i64));
        assert!(runtime.kernel.frame_sessions().contains(&"tab-a".to_string()));
    }

    /// The native twin of `exec_dist_20_a_sessions_end_tells_a_listening_program_trait_the_client_id` (EXEC-DIST-20).
    #[test]
    fn a_sessions_end_tells_a_listening_program_trait_the_client_id() {
        let mut program = serde_json::to_value(session_program(false)).unwrap();
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Presence", "linkedEntity": "Topic",
            "listens": [{ "event": "$SESSION_FREED", "triggers": "GONE" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GONE", "effects": [["set", "@entity.seen", "@payload.clientId"]] }] } }));
        program["orbitals"][0]["pages"] = serde_json::json!([{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Presence" }] }]);
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        runtime.register_schema(serde_json::from_value(program).unwrap()).unwrap();
        mount_session(&runtime, "tab-a");
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        let seen = serde_json::to_value(&runtime.kernel.program_turn().snapshot_trait("Presence", None).entity).unwrap()["seen"].clone();
        assert_eq!(seen, serde_json::json!("tab-a"));
    }

    /// G-CROSS-706 (owner 2026-12-01): a request that is no mount, from a client this host never set a session up for,
    /// is refused as an ended session's is and makes nothing; a mount sets the session up.
    #[test]
    fn g_cross_706_a_never_seen_client_is_refused_until_a_mount_sets_its_session_up() {
        let runtime = session_host(false);
        let (_, errors) = session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("tab-new")).unwrap_err();
        assert_eq!(errors[0]["code"], "SESSION_ENDED", "{errors}");
        assert_eq!(errors[0]["status"], 409, "{errors}");
        assert!(!runtime.kernel.frame_sessions().contains(&"tab-new".to_string()), "the refused request made a frame");
        mount_session(&runtime, "tab-new");
        assert!(session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("tab-new")).is_ok(), "control: once mounted the request runs");
    }

    /// G-CROSS-706: a lone lifecycle event is a mount (EXEC-TICK-6), so it sets a fresh session up.
    #[test]
    fn g_cross_706_a_lone_lifecycle_event_sets_a_fresh_session_up() {
        let runtime = revive_host();
        session_dispatch(&runtime, "Viewer", "INIT", None, as_tab("tab-new")).expect("a lone INIT is a mount");
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-new"), "from-init");
    }

    /// G-CROSS-706: an empty `mount: []` is kept as a mount, not read as absent: it sets the session up and runs nothing.
    #[test]
    fn g_cross_706_an_empty_mount_batch_sets_a_fresh_session_up_and_runs_nothing() {
        let runtime = revive_host();
        let mounted = session_dispatch(&runtime, "Viewer", "$MOUNT", None, serde_json::json!({ "clientId": "tab-e", "mount": [] })).expect("an empty mount is a mount");
        assert!(mounted["transitions"].as_array().is_none_or(Vec::is_empty), "the empty mount ran a step: {mounted}");
        assert_ne!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-e"), "from-init", "control: the session is set up and its INIT never ran");
    }

    /// G-CROSS-706: `program/resolve-rows` naming a session that does not exist is a read for no one: refused as a request
    /// to it is, 409.
    #[test]
    fn g_cross_706_resolve_rows_for_a_never_seen_session_is_refused() {
        let runtime = Host::new(Arc::new(DriverAdapter::memory())).shared();
        owned_notes(&runtime);
        let reference = serde_json::json!({ "entityType": "Note", "ids": ["a1"], "total": 1, "query": {} });
        let args: Vec<Value> = [reference.clone(), serde_json::json!({ "clientId": "s-new" })].iter().map(|a| serde_json::from_value(a.clone()).unwrap()).collect();
        let refused = orbital_core::effects::executor::SubstrateHandler::run(runtime.substrate.as_ref(), "program/resolve-rows", &args).unwrap_err();
        let error = orbital_core::json_value::value_to_json(&refused.errors[0]);
        assert_eq!((error["code"].as_str(), error["status"].as_u64()), (Some("SESSION_ENDED"), Some(409)), "{error}");
        mount_session(&runtime, "s-new");
        assert!(ask(&runtime, "program/resolve-rows", &[reference, serde_json::json!({ "clientId": "s-new" })]).is_ok(), "control: once mounted the read answers");
    }

    #[test]
    fn a_reconnect_mount_on_a_host_that_holds_state_starts_fresh_whatever_it_carries() {
        let runtime = revive_host();
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        let mounted = reconnect_mount(&runtime, "tab-a", Some(serde_json::json!({ "topic": "app" }))).unwrap();
        assert_eq!(frames_in(&mounted)["Viewer"]["topic"], "from-init", "the client's copy was restored: {mounted}");
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init");
    }

    #[test]
    fn control_a_reconnect_mount_folds_no_field_the_browser_never_reads() {
        let runtime = revive_host_painting(false);
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        reconnect_mount(&runtime, "tab-a", Some(serde_json::json!({ "topic": "client-made" }))).unwrap();
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init", "a field the browser was never sent came from its copy");
    }

    #[test]
    fn a_reconnect_mount_without_a_carried_frame_starts_from_init_as_a_fresh_tab_does() {
        let runtime = revive_host();
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        reconnect_mount(&runtime, "tab-a", None).unwrap();
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init");
    }

    /// G-CROSS-357 twin of the embedded server's: a session whose only stream dropped before any request held no state, so
    /// a carried frame is the client's own step and INIT runs here.
    #[test]
    fn a_reconnect_mount_into_a_session_that_held_no_state_runs_init_over_the_carried_frame() {
        let runtime = revive_host();
        drop(open_client_stream(&runtime, "tab-a"));
        owner_work_drained(&runtime);
        reconnect_mount(&runtime, "tab-a", Some(serde_json::json!({ "topic": "client-made" }))).unwrap();
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init");
    }

    #[test]
    fn control_a_mount_into_a_live_session_ignores_a_carried_frame_and_runs_init() {
        let runtime = revive_host();
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        let _stream = open_client_stream(&runtime, "tab-a");
        reconnect_mount(&runtime, "tab-a", Some(serde_json::json!({ "topic": "stale" }))).unwrap();
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init");
    }

    /// G-CROSS-686: each routine way a session ends on the native host.
    #[derive(Clone, Copy, Debug)]
    enum Ending {
        HostFree,
        StreamDropped,
        UnconnectedExpiry,
    }

    /// `ask` run on a thread of its own: `None` when it has not returned within the bound, a request left hanging.
    fn returns<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(ask());
        });
        rx.recv_timeout(std::time::Duration::from_secs(30)).ok()
    }

    /// tab-b mounted on its open stream with `cli` set, then tab-a mounted with `app` set (on a stream of its own unless it
    /// is to expire unconnected), ended by `ending` and its end run. Answers the streams still open, which the caller keeps.
    fn tab_a_ended_beside_tab_b(runtime: &Arc<Host>, ending: Option<Ending>) -> Vec<orbital_core::runtime::native_host::SubstrateSource> {
        let b_stream = open_client_stream(runtime, "tab-b");
        mount_session(runtime, "tab-b");
        session_dispatch(runtime, "Viewer", "SET_TOPIC", Some("cli"), as_tab("tab-b")).unwrap();
        let mut a_stream = (!matches!(ending, Some(Ending::UnconnectedExpiry))).then(|| open_client_stream(runtime, "tab-a"));
        mount_session(runtime, "tab-a");
        session_dispatch(runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        match ending {
            None => {}
            Some(Ending::HostFree) => runtime.kernel.free_session("tab-a"),
            Some(Ending::StreamDropped) => drop(a_stream.take()),
            Some(Ending::UnconnectedExpiry) => {
                runtime.kernel.set_unconnected_session_expiry(Some(std::time::Duration::ZERO));
                runtime.kernel().due_ticks_at(1000, || orbital_core::Calendar::at(runtime.kernel().clock_now() as i64));
            }
        }
        owner_work_drained(runtime);
        if let Some(ending) = ending {
            assert!(runtime.kernel.session_ended("tab-a"), "{ending:?} did not end tab-a");
            assert!(!runtime.kernel.frame_sessions().contains(&"tab-a".to_string()), "{ending:?} left tab-a's frame");
        }
        std::iter::once(b_stream).chain(a_stream).collect()
    }

    /// The native twin of the embedded server's `g_cross_686_*`: after `ending`, tab-a's request is refused 409 and
    /// returns, its reconnecting mount runs INIT and is answered with its frame, and both tabs are served after it.
    fn tab_a_reconnects_and_tab_b_is_served(ending: Option<Ending>) {
        let runtime = revive_host();
        let _streams = tab_a_ended_beside_tab_b(&runtime, ending);
        let first = {
            let runtime = Arc::clone(&runtime);
            returns(move || session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("tab-a")).map_err(|(_, errors)| errors))
        };
        let first = first.unwrap_or_else(|| panic!("{ending:?}: tab-a's request was left hanging"));
        match ending {
            Some(ending) => {
                let errors = first.expect_err("a request to the ended tab-a is refused");
                assert_eq!((errors[0]["code"].as_str(), errors[0]["status"].as_u64()), (Some("SESSION_ENDED"), Some(409)), "{ending:?}: {errors}");
            }
            None => assert!(first.is_ok(), "{first:?}"),
        }
        let _a_stream = open_client_stream(&runtime, "tab-a");
        let mounted = {
            let runtime = Arc::clone(&runtime);
            returns(move || reconnect_mount(&runtime, "tab-a", None).map_err(|(message, _)| message))
        };
        let mounted = mounted.unwrap_or_else(|| panic!("{ending:?}: tab-a's reconnecting mount was left hanging")).unwrap_or_else(|error| panic!("{ending:?}: {error}"));
        assert_eq!(frames_in(&mounted)["Viewer"]["topic"], "from-init", "{ending:?}: the reconnecting mount's INIT did not run or its frame was not answered: {mounted}");
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init", "{ending:?}");
        let b_seen = {
            let runtime = Arc::clone(&runtime);
            returns(move || seen_by(&runtime, "Viewer", "READ_BACK", "tab-b"))
        };
        assert_eq!(b_seen.unwrap_or_else(|| panic!("{ending:?}: tab-b's request was left hanging")), "cli", "{ending:?}");
    }

    #[test]
    fn g_cross_686_a_tab_its_host_freed_reconnects_and_another_tab_is_still_served() {
        tab_a_reconnects_and_tab_b_is_served(Some(Ending::HostFree));
    }

    #[test]
    fn g_cross_686_a_tab_whose_stream_dropped_reconnects_and_another_tab_is_still_served() {
        tab_a_reconnects_and_tab_b_is_served(Some(Ending::StreamDropped));
    }

    #[test]
    fn g_cross_686_a_tab_expired_unconnected_reconnects_and_another_tab_is_still_served() {
        tab_a_reconnects_and_tab_b_is_served(Some(Ending::UnconnectedExpiry));
    }

    #[test]
    fn g_cross_686_control_a_tab_never_freed_is_served_mounts_again_and_another_tab_is_served() {
        tab_a_reconnects_and_tab_b_is_served(None);
    }

    /// G-CROSS-686: the tab comes back at once after its stream dropped. The session decides its own end in its own turn
    /// (EXEC-DIST-9): a request admitted before that keeps it and is served from its state, a later one is refused. Either
    /// way the mount is never left hanging and the other tab is served. Each order is pinned under a controlled schedule
    /// by `exec_conc::session_ends`.
    #[test]
    fn g_cross_686_a_tab_reconnecting_at_once_after_its_stream_dropped_is_mounted_again_and_another_tab_is_served() {
        let runtime = revive_host();
        let _b_stream = open_client_stream(&runtime, "tab-b");
        mount_session(&runtime, "tab-b");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("cli"), as_tab("tab-b")).unwrap();
        let a_stream = open_client_stream(&runtime, "tab-a");
        mount_session(&runtime, "tab-a");
        session_dispatch(&runtime, "Viewer", "SET_TOPIC", Some("app"), as_tab("tab-a")).unwrap();
        drop(a_stream);
        match session_dispatch(&runtime, "Viewer", "READ_BACK", None, as_tab("tab-a")) {
            Err((_, errors)) => assert_eq!(errors[0]["code"], "SESSION_ENDED", "{errors}"),
            Ok(kept) => assert_eq!(frames_in(&kept)["Viewer"]["seen"], "app", "{kept}"),
        }
        let _a_stream = open_client_stream(&runtime, "tab-a");
        let mounted = {
            let runtime = Arc::clone(&runtime);
            returns(move || reconnect_mount(&runtime, "tab-a", None).map_err(|(message, _)| message))
        };
        let mounted = mounted.expect("the reconnecting mount was left hanging behind the session's end").expect("the reconnecting mount runs");
        assert_eq!(frames_in(&mounted)["Viewer"]["topic"], "from-init", "{mounted}");
        owner_work_drained(&runtime);
        assert!(!runtime.kernel.session_ended("tab-a"), "the end ran after the reviving mount");
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-a"), "from-init");
        assert_eq!(seen_by(&runtime, "Viewer", "READ_BACK", "tab-b"), "cli");
    }

    #[test]
    fn a_row_literally_named_singleton_keeps_its_own_state_beside_the_unaddressed_instance() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        let row = step(&runtime, "ADVANCE", "tab-a", serde_json::json!({ "entityId": "singleton" }));
        assert_eq!(row["transitioned"], true, "the row named singleton shared the unaddressed instance's state: {row}");
    }

    #[test]
    fn control_the_unaddressed_instance_keeps_its_state_across_requests() {
        let runtime = stepper_host();
        mount_session(&runtime, "tab-a");
        step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        let again = step(&runtime, "ADVANCE", "tab-a", serde_json::json!({}));
        assert_eq!(again["transitioned"], false, "{again}");
    }


    fn locale_program(name: &str, locales: Option<&[&str]>) -> orbital_core::OrbitalSchema {
        let mut program = serde_json::json!({
            "name": name, "typeContractVersion": 1,
            "orbitals": [{ "name": "Notes", "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": format!("Noter_{}", name.replace('-', "_")), "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }], "pages": [] }]
        });
        if let Some(locales) = locales {
            program["locales"] = serde_json::json!(locales);
        }
        serde_json::from_value(program).unwrap()
    }

    #[test]
    fn a_registered_program_names_the_hosts_kv_by_its_name_and_first_declared_locale() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        assert_eq!(host.handles.kv.namespace(), None, "control: a host with no program answers no kv");
        host.register_schema(locale_program("kv-notes", Some(&["ar", "en"]))).unwrap();
        assert_eq!(host.handles.kv.namespace(), Some(("kv-notes".to_string(), "ar".to_string())));
        host.register_schema(locale_program("kv-other", Some(&["en"]))).unwrap();
        assert_eq!(host.handles.kv.namespace(), Some(("kv-notes".to_string(), "ar".to_string())), "the first program's name stands");
    }

    #[test]
    fn control_a_program_declaring_no_locale_leaves_kv_unnamed() {
        let host = Host::new(Arc::new(DriverAdapter::memory())).shared();
        host.register_schema(locale_program("kv-plain", None)).unwrap();
        assert_eq!(host.handles.kv.namespace(), None);
    }
}
