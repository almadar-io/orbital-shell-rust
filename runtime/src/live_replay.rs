use orbital_core::runtime::kernel::RuntimeKernel;
use orbital_core::LiveBroadcastItem;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;

/// One client's receiver on the host's broadcast; its numbered frames are the kernel's, kept with the client's session.
struct Mailbox {
    receiver: broadcast::Receiver<LiveBroadcastItem>,
    streams: usize,
}

pub(super) struct LiveMailboxes {
    boxes: Mutex<HashMap<String, Arc<Mutex<Mailbox>>>>,
}

pub(super) enum MailPoll {
    Frame(String, Box<LiveBroadcastItem>),
    Idle,
    Ended,
}

pub(super) struct MailStream {
    mailbox: Arc<Mutex<Mailbox>>,
    client: String,
    cursor: u64,
}

impl LiveMailboxes {
    pub(super) fn new() -> Self {
        Self { boxes: Mutex::default() }
    }

    /// A stream of `client`'s frames, resumed after the frame `since` names; a mailbox with no stream whose session
    /// `ended` is dropped.
    pub(super) fn open(
        &self,
        kernel: &RuntimeKernel,
        client: &str,
        since: Option<&str>,
        subscribe: impl FnOnce() -> broadcast::Receiver<LiveBroadcastItem>,
        ended: impl Fn(&str) -> bool,
    ) -> MailStream {
        let mut boxes = self.boxes.lock();
        boxes.retain(|name, mailbox| name == client || mailbox.lock().streams > 0 || !ended(name));
        let mailbox = Arc::clone(boxes.entry(client.to_string()).or_insert_with(|| Arc::new(Mutex::new(Mailbox { receiver: subscribe(), streams: 0 }))));
        drop(boxes);
        mailbox.lock().streams += 1;
        let cursor = kernel.live_resume(client, since).unwrap_or(0);
        MailStream { mailbox, client: client.to_string(), cursor }
    }
}

impl MailStream {
    /// The next frame after this stream's last, numbering every item `admit` lets through as it arrives.
    pub(super) fn poll(&mut self, kernel: &RuntimeKernel, mut admit: impl FnMut(&LiveBroadcastItem) -> bool) -> MailPoll {
        let mut held = self.mailbox.lock();
        let mut closed = false;
        loop {
            match held.receiver.try_recv() {
                Ok(item) => {
                    if admit(&item) {
                        kernel.live_admit(&self.client, item);
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    tracing::error!(target: orbital_core::logging::ns::SERVER_DATA, skipped, session = self.client.as_str(), "session live stream lagged: items were dropped");
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    closed = true;
                    break;
                }
            }
        }
        match kernel.live_next(&self.client, self.cursor) {
            Some((n, id, item)) => {
                self.cursor = n;
                MailPoll::Frame(id, Box::new(item))
            }
            None if closed => MailPoll::Ended,
            None => MailPoll::Idle,
        }
    }
}

impl Drop for MailStream {
    fn drop(&mut self) {
        let mut held = self.mailbox.lock();
        held.streams = held.streams.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core::runtime::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core::Value;

    fn kernel() -> RuntimeKernel {
        RuntimeKernel::new(orbital_core::RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default())
    }

    fn item(event: &str) -> LiveBroadcastItem {
        LiveBroadcastItem::call_message(event.to_string(), Value::Null, "Feed".to_string(), Some("c1".to_string()))
    }

    fn frame(kernel: &RuntimeKernel, stream: &mut MailStream) -> Option<(String, String)> {
        match stream.poll(kernel, |_| true) {
            MailPoll::Frame(id, item) => Some((id, item.event)),
            _ => None,
        }
    }

    fn never(_: &str) -> bool {
        false
    }

    #[test]
    fn g_cross_853_a_frame_made_while_no_stream_is_open_is_sent_when_the_client_reopens() {
        let (tx, _) = broadcast::channel(16);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        let mut first = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        let _ = tx.send(item("ONE"));
        let (id, event) = frame(&kernel, &mut first).expect("the open stream carries it");
        assert_eq!(event, "ONE");
        drop(first);
        let _ = tx.send(item("TWO"));
        let mut again = mail.open(&kernel, "c1", Some(&id), || tx.subscribe(), never);
        assert_eq!(frame(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"), "the frame made while closed arrives after the reopen");
        assert!(frame(&kernel, &mut again).is_none(), "and the frame the client applied is not sent again");
    }

    #[test]
    fn a_frame_written_to_a_stream_that_was_gone_is_sent_again_after_the_frame_the_client_names() {
        let (tx, _) = broadcast::channel(16);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        let mut first = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        let _ = tx.send(item("ONE"));
        let _ = tx.send(item("TWO"));
        let (applied, _) = frame(&kernel, &mut first).expect("one");
        assert_eq!(frame(&kernel, &mut first).map(|f| f.1).as_deref(), Some("TWO"), "written, never applied by the client");
        drop(first);
        let mut again = mail.open(&kernel, "c1", Some(&applied), || tx.subscribe(), never);
        assert_eq!(frame(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn control_a_reopen_naming_no_frame_starts_after_the_last_frame_sent() {
        let (tx, _) = broadcast::channel(16);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        let mut first = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        let _ = tx.send(item("ONE"));
        assert!(frame(&kernel, &mut first).is_some());
        drop(first);
        let _ = tx.send(item("TWO"));
        let mut again = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        assert_eq!(frame(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
        assert!(frame(&kernel, &mut again).is_none());
    }

    #[test]
    fn edge_a_frame_id_of_another_boot_resumes_like_no_id() {
        let (tx, _) = broadcast::channel(16);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        let mut first = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        let _ = tx.send(item("ONE"));
        assert!(frame(&kernel, &mut first).is_some());
        drop(first);
        let _ = tx.send(item("TWO"));
        let mut again = mail.open(&kernel, "c1", Some("otherboot-7"), || tx.subscribe(), never);
        assert_eq!(frame(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_an_item_the_filter_refuses_takes_no_number() {
        let (tx, _) = broadcast::channel(16);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        let mut stream = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        let _ = tx.send(item("HIDDEN"));
        let _ = tx.send(item("SHOWN"));
        let MailPoll::Frame(id, shown) = stream.poll(&kernel, |item| item.event == "SHOWN") else { panic!("a frame") };
        assert_eq!(shown.event, "SHOWN");
        assert!(id.ends_with("-1"), "{id}");
    }

    #[test]
    fn edge_sent_frames_beyond_the_kept_window_are_dropped_and_unsent_ones_stay() {
        let (tx, _) = broadcast::channel(1024);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        let mut stream = mail.open(&kernel, "c1", None, || tx.subscribe(), never);
        for n in 0..(orbital_core::runtime::kernel::SENT_KEPT + 40) {
            let _ = tx.send(item(&format!("E{n}")));
            assert!(frame(&kernel, &mut stream).is_some());
        }
        assert_eq!(kernel.live_kept("c1") as u64, orbital_core::runtime::kernel::SENT_KEPT);
    }

    #[test]
    fn a_mailbox_with_no_stream_goes_once_its_session_ended_and_stays_while_it_lives() {
        let (tx, _) = broadcast::channel(16);
        let kernel = kernel();
        let mail = LiveMailboxes::new();
        drop(mail.open(&kernel, "gone", None, || tx.subscribe(), never));
        drop(mail.open(&kernel, "alive", None, || tx.subscribe(), never));
        let _open = mail.open(&kernel, "c1", None, || tx.subscribe(), |session| session == "gone");
        let boxes = mail.boxes.lock();
        assert!(!boxes.contains_key("gone"));
        assert!(boxes.contains_key("alive"), "control: a live session keeps its frames");
    }
}
