use super::{TraceAsk, TraceEntry, TRACE_CAPACITY};
use orbital_core::runtime::dispatch_trace::{DispatchTraceRecord, TraceSwitch};
use orbital_core::runtime::kernel::HopFeed;
use orbital_core::runtime::native_host::SubstrateSource;
use orbital_core::runtime::os_host::completion::StreamPoll;
use orbital_core::runtime::resumable::{IoAnswer, IoRequest};
use orbital_core::{Value, ValueMap};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Held by the host for as long as it runs; its end wakes the trace streams so each tells its reader the host stopped.
pub struct TraceLifetime;

impl Drop for TraceLifetime {
    fn drop(&mut self) {
        orbital_core::runtime::os_host::stream_pump::wake_streams();
    }
}

struct Subscription {
    id: u64,
    traits: Vec<String>,
    cost: bool,
    steps: bool,
    entity: Option<String>,
    sender: mpsc::Sender<Value>,
}

pub(super) struct TraceJournal {
    pub log: Mutex<VecDeque<TraceEntry>>,
    pub on: AtomicBool,
    pub file: Mutex<Option<(std::path::PathBuf, std::fs::File)>>,
    pub version: AtomicU64,
    pending_asks: Mutex<std::collections::HashMap<u64, Vec<TraceAsk>>>,
    alive: std::sync::Weak<TraceLifetime>,
    instance: String,
    seq: AtomicU64,
    next_subscriber: AtomicU64,
    subscribers: Mutex<Vec<Subscription>>,
    switch: OnceLock<Arc<TraceSwitch>>,
    hop_feed: OnceLock<Arc<HopFeed>>,
    /// Held across reading the consumers and setting the switch, never taken under `subscribers` or `pending_asks`.
    switching: Mutex<()>,
}

struct TraceConnection {
    id: u64,
    journal: std::sync::Weak<TraceJournal>,
}

impl Drop for TraceConnection {
    fn drop(&mut self) {
        if let Some(journal) = self.journal.upgrade() {
            journal.subscribers.lock().retain(|s| s.id != self.id);
            journal.refresh();
        }
    }
}

impl TraceJournal {
    pub fn new(alive: std::sync::Weak<TraceLifetime>) -> Self {
        Self {
            alive,
            log: Mutex::new(VecDeque::new()),
            on: AtomicBool::new(false),
            file: Mutex::new(None),
            version: AtomicU64::new(0),
            pending_asks: Mutex::default(),
            instance: format!(
                "{}-{}-{}",
                std::process::id(),
                orbital_core::time_util::now_millis(),
                INSTANCE_SEQ.fetch_add(1, Ordering::SeqCst)
            ),
            seq: AtomicU64::new(0),
            next_subscriber: AtomicU64::new(0),
            subscribers: Mutex::default(),
            switch: OnceLock::new(),
            hop_feed: OnceLock::new(),
            switching: Mutex::default(),
        }
    }

    pub fn connect(&self, switch: Arc<TraceSwitch>) {
        // The kernel installs this journal's observer once; a second switch is never handed.
        let _ = self.switch.set(switch);
        self.refresh();
    }

    pub fn connect_hops(&self, feed: Arc<HopFeed>) {
        let _ = self.hop_feed.set(feed);
    }

    /// Whether any consumer records dispatches now.
    pub fn wanted(&self) -> bool {
        self.switch.get().is_some_and(|switch| switch.wanted())
    }

    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::SeqCst);
        self.refresh();
    }

    fn refresh(&self) {
        let Some(switch) = self.switch.get() else {
            return;
        };
        let _switching = self.switching.lock();
        switch.want(self.needs_completion());
    }

    pub fn enabled(&self) -> bool {
        self.on.load(Ordering::SeqCst) || !self.subscribers.lock().is_empty()
    }

    /// Whether a subscriber asked for each dispatch's cost (EXEC-COST-1).
    pub fn wants_cost(&self) -> bool {
        self.subscribers.lock().iter().any(|s| s.cost)
    }

    /// Whether a subscriber asked for each dispatch's seeds as replay steps (EXEC-DIST-14).
    pub fn wants_steps(&self) -> bool {
        self.subscribers.lock().iter().any(|s| s.steps)
    }

    pub fn needs_completion(&self) -> bool {
        self.enabled() || !self.pending_asks.lock().is_empty()
    }

    pub fn record_ask(&self, dispatch_id: Option<u64>, request: &IoRequest, answer: &IoAnswer) {
        let Some(dispatch_id) = dispatch_id else {
            return;
        };
        if !self.wanted() {
            return;
        }
        if self.enabled() {
            self.pending_asks
                .lock()
                .entry(dispatch_id)
                .or_default()
                .push(TraceAsk {
                    request: format!("{request:?}"),
                    answer: format!("{answer:?}"),
                });
            self.refresh();
        }
    }

    pub fn take_asks(&self, dispatch_id: u64) -> Vec<TraceAsk> {
        let asks = self
            .pending_asks
            .lock()
            .remove(&dispatch_id)
            .unwrap_or_default();
        self.refresh();
        asks
    }

    pub fn source(self: &Arc<Self>, options: &ValueMap) -> SubstrateSource {
        let traits: Vec<String> = match options.get("traits") {
            Some(Value::Array(items))
                if items
                    .as_boxed()
                    .is_some_and(|items| items.iter().all(|item| item.as_str().is_some_and(|s| !s.is_empty()))) =>
            {
                items
                    .as_boxed()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            }
            _ => Vec::new(),
        };
        let instance = options.get("instance").and_then(Value::as_str);
        let hops = options.get("hops").and_then(Value::as_bool).unwrap_or(false);
        let capacity = options
            .get("capacity")
            .and_then(Value::as_int)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(NonZeroUsize::new);
        let hops_only = hops && !options.contains_key("traits");
        let reason = if options
            .get("instance")
            .is_some_and(|v| v.as_str().is_none())
            || options
                .get("seedEntityId")
                .is_some_and(|v| v.as_str().is_none())
        {
            Some("trace instance and seedEntityId must be strings when supplied")
        } else if options.get("cost").is_some_and(|v| v.as_bool().is_none()) {
            Some("trace cost must be a boolean when supplied")
        } else if options.get("steps").is_some_and(|v| v.as_bool().is_none()) {
            Some("trace steps must be a boolean when supplied")
        } else if options.get("hops").is_some_and(|v| v.as_bool().is_none()) {
            Some("trace hops must be a boolean when supplied")
        } else if hops && capacity.is_none() {
            Some("trace hops requires a positive integer capacity")
        } else if traits.is_empty() && !hops_only {
            Some("trace subscription requires explicit traits")
        } else if instance.is_some_and(|i| i != self.instance) {
            Some("selected instance is no longer running")
        } else {
            None
        };
        let (sender, receiver) = mpsc::channel();
        if let Some(reason) = reason {
            let _ = sender.send(wire(serde_json::json!({ "type": "trace-disconnected", "instance": self.instance, "reason": reason })));
            return Box::new(move || match receiver.try_recv() {
                Ok(item) => StreamPoll::Item(item),
                Err(_) => StreamPoll::Ended,
            });
        }
        let id = self.next_subscriber.fetch_add(1, Ordering::SeqCst);
        let cost = options.get("cost").and_then(Value::as_bool).unwrap_or(false);
        if cost {
            orbital_core::alloc_meter::set_metering(true);
        }
        let attached = || wire(serde_json::json!({ "type": "trace-attached", "instance": self.instance, "programVersion": self.version.load(Ordering::SeqCst), "nextSeq": self.seq.load(Ordering::SeqCst) }));
        let hop_stream = capacity.filter(|_| hops).map(|capacity| {
            let feed = self.hop_feed.get().expect("the hop feed is connected when the host is built");
            feed.subscribe(capacity, Box::new(orbital_core::runtime::os_host::stream_pump::wake_streams))
        });
        // A hops-only stream is in no dispatch list; its sender is held here so the channel stays open.
        let held = if hops_only {
            let _ = sender.send(attached());
            Some(sender)
        } else {
            let mut subscribers = self.subscribers.lock();
            let _ = sender.send(attached());
            subscribers.push(Subscription {
                id,
                traits,
                cost,
                steps: options.get("steps").and_then(Value::as_bool).unwrap_or(false),
                entity: options
                    .get("seedEntityId")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                sender,
            });
            None
        };
        self.refresh();
        let connection = TraceConnection {
            id,
            journal: Arc::downgrade(self),
        };
        let host = self.alive.clone();
        let instance = self.instance.clone();
        let mut disconnected = false;
        // Records and hop batches take turns, so neither starves the other.
        let mut hops_turn = false;
        Box::new(move || {
            let _connection = (&connection, &held);
            let batch = || {
                let batch = hop_stream.as_ref().and_then(|hops| hops.take_all())?;
                Some(StreamPoll::Item(wire(serde_json::to_value(&batch).expect("a hop batch serializes"))))
            };
            if std::mem::take(&mut hops_turn) {
                if let Some(item) = batch() {
                    return item;
                }
            }
            let error = match receiver.try_recv() {
                Ok(item) => {
                    hops_turn = true;
                    return StreamPoll::Item(item);
                }
                Err(error) => error,
            };
            if let Some(item) = batch() {
                return item;
            }
            match error {
                mpsc::TryRecvError::Empty if host.upgrade().is_some() => StreamPoll::Waiting,
                _ if !disconnected => {
                    disconnected = true;
                    StreamPoll::Item(wire(
                        serde_json::json!({ "type": "trace-disconnected", "instance": instance, "reason": "host stopped" }),
                    ))
                }
                _ => StreamPoll::Ended,
            }
        })
    }

    pub fn record(&self, observed: DispatchTraceRecord) {
        let asks = self.take_asks(observed.dispatch_id);
        let mut subscribers = self.subscribers.lock();
        if !self.on.load(Ordering::SeqCst) && subscribers.is_empty() {
            return;
        }
        let (seed, seed_entity_id, seed_traits) = observed.seed_summary();
        let steps = observed.steps_value();
        let costed = observed.outcomes.iter().any(|o| o.cost.is_some());
        let plain_outcomes: Vec<_> = observed.outcomes.iter().map(|o| o.without_cost()).collect();
        let entry = TraceEntry {
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
            dispatch_id: observed.dispatch_id,
            at_ms: orbital_core::time_util::now_millis(),
            instance: self.instance.clone(),
            program_version: self.version.load(Ordering::SeqCst),
            seed,
            seed_entity_id,
            seed_traits,
            outcomes: plain_outcomes,
            asks,
            error: observed.error,
        };
        let envelope = wire(
            serde_json::json!({ "type": "trace", "instance": self.instance, "programVersion": entry.program_version, "dispatch": entry }),
        );
        let cost_envelope = costed.then(|| {
            let mut dispatch = serde_json::to_value(&entry).expect("trace entry serializes");
            dispatch["outcomes"] = serde_json::to_value(&observed.outcomes).expect("trace outcomes serialize");
            wire(serde_json::json!({ "type": "trace", "instance": self.instance, "programVersion": entry.program_version, "dispatch": dispatch }))
        });
        subscribers.retain(|subscriber| {
            let selected = subscriber
                .entity
                .as_ref()
                .is_none_or(|id| id == &entry.seed_entity_id)
                && (entry
                    .outcomes
                    .iter()
                    .any(|outcome| subscriber.traits.contains(&outcome.trait_name))
                    || (entry.error.is_some()
                        && entry
                            .seed_traits
                            .iter()
                            .any(|t| subscriber.traits.contains(t))));
            let item = match (&cost_envelope, subscriber.cost) {
                (Some(costed), true) => costed.clone(),
                _ => envelope.clone(),
            };
            let item = match (&steps, subscriber.steps) {
                (Some(steps), true) => with_steps(item, steps),
                _ => item,
            };
            !selected || subscriber.sender.send(item).is_ok()
        });
        orbital_core::runtime::os_host::stream_pump::wake_streams();
        if let Some((path, file)) = self.file.lock().as_mut() {
            use std::io::Write;
            let written = serde_json::to_string(&entry)
                .map_err(std::io::Error::other)
                .and_then(|line| writeln!(file, "{line}"));
            if let Err(error) = written {
                tracing::error!(path = %path.display(), %error, "trace file write failed");
            }
        }
        let mut log = self.log.lock();
        if log.len() == TRACE_CAPACITY {
            log.pop_front();
        }
        log.push_back(entry);
        drop(log);
        drop(subscribers);
        self.refresh();
    }
}

/// A trace item with its dispatch's replay steps, for the subscriber that asked for them (EXEC-DIST-14).
fn with_steps(item: Value, steps: &serde_json::Value) -> Value {
    let mut json = serde_json::to_value(&item).expect("trace wire serializes");
    json["dispatch"]["steps"] = steps.clone();
    wire(json)
}

fn wire(json: serde_json::Value) -> Value {
    serde_json::from_value(json).expect("trace wire contains JSON values")
}
