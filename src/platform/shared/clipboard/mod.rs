use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use crate::core::events::{ClipboardSequence, Event};
use crate::core::platform::traits::{
    ClipboardError as ManagerClipboardError, ClipboardManager, NetworkState,
};

const MAX_CLIPBOARD_TEXT_BYTES: usize = 15 * 1024 * 1024;
const MAX_BROADCAST_ATTEMPTS: u32 = 5;

// --- C3 traits and leaves ---

pub trait ClipboardBackend: Send + Sync {
    fn read_text(&self) -> Result<Option<String>, ClipboardError>;
    fn write_text(&self, text: &str) -> Result<(), ClipboardError>;
    fn clear(&self) -> Result<(), ClipboardError>;
}

#[derive(Debug)]
pub enum ClipboardError {
    Platform(String),
    Busy,
    Unsupported,
    Timeout,
}

pub trait ClipboardSender: Send + Sync {
    fn peer_count(&self) -> usize;
    fn broadcast_text(&self, message: &ClipboardTextMessage) -> Result<(), String>;
    fn broadcast_ack(&self, message: &ClipboardAckMessage) -> Result<(), String>;
}

pub trait SequenceSource: Send + Sync {
    fn next_sequence(&self) -> u64;
}

pub trait TimestampSource: Send + Sync {
    fn now_microseconds(&self) -> u64;
}

pub trait AckTimeoutTimer: Send + Sync {
    fn after(
        &self,
        delay: Duration,
        sequence: u64,
        on_timeout: Box<dyn FnOnce(u64) + Send>,
    );
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PeerIdentity {
    Known(String),
    Address(String),
}

#[derive(Debug, Clone)]
pub struct ClipboardTextMessage {
    pub content: String,
    pub sequence: u64,
    pub content_hash: u64,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct ClipboardAckMessage {
    pub sequence: u64,
    pub received_hash: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct PollTiming {
    pub(crate) poll_interval: Duration,
    pub(crate) ack_timeout: Duration,
}

impl PollTiming {
    pub fn new(poll_interval: Duration, ack_timeout: Duration) -> Self {
        Self {
            poll_interval,
            ack_timeout,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    #[default]
    Idle,
    Syncing,
    AwaitingAck(u64),
}

#[derive(Debug)]
pub(crate) struct PendingAck {
    pub(crate) sequence: u64,
    pub(crate) content_hash: u64,
    pub(crate) expected_acks: usize,
    pub(crate) acked_by: HashSet<PeerIdentity>,
}

#[derive(Debug, Default)]
pub(crate) struct RetryTracking {
    pub(crate) tracked_hash: Option<u64>,
    pub(crate) attempts: u32,
}

pub(crate) struct ClipboardSyncState {
    pub(crate) mode: SyncMode,
    pub(crate) last_hash: Option<u64>,
    pub(crate) suppress_next: bool,
    pub(crate) clock_timestamp: u64,
    pub(crate) clock_hash: Option<u64>,
    pub(crate) pending: Option<PendingAck>,
    pub(crate) retry: RetryTracking,
    pub(crate) stopped: bool,
    pub(crate) sharing_enabled: bool,
    pub(crate) generation: u64,
    pub(crate) applying_remote: bool,
}

// --- Providers already in the tree, adapted to the C3 seams ---

impl SequenceSource for ClipboardSequence {
    fn next_sequence(&self) -> u64 {
        self.next()
    }
}

impl TimestampSource for ClipboardSequence {
    fn now_microseconds(&self) -> u64 {
        self.timestamp()
    }
}

fn manager_error(error: ManagerClipboardError) -> ClipboardError {
    match error {
        ManagerClipboardError::PlatformError(msg) => ClipboardError::Platform(msg),
        ManagerClipboardError::Busy => ClipboardError::Busy,
        ManagerClipboardError::Unsupported => ClipboardError::Unsupported,
        ManagerClipboardError::Timeout => ClipboardError::Timeout,
    }
}

/// Host adapter: existing platform `ClipboardManager` behind `ClipboardBackend`.
pub struct ClipboardManagerBackend {
    manager: Arc<dyn ClipboardManager>,
}

impl ClipboardManagerBackend {
    pub fn new(manager: Arc<dyn ClipboardManager>) -> Self {
        Self { manager }
    }
}

impl ClipboardBackend for ClipboardManagerBackend {
    fn read_text(&self) -> Result<Option<String>, ClipboardError> {
        self.manager.get_clipboard_text().map_err(manager_error)
    }

    fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        self.manager.set_clipboard_text(text).map_err(manager_error)
    }

    fn clear(&self) -> Result<(), ClipboardError> {
        self.manager.clear_clipboard().map_err(manager_error)
    }
}

/// Host adapter: existing session `NetworkState` behind `ClipboardSender`.
pub struct NetworkClipboardSender {
    network: Arc<dyn NetworkState>,
}

impl NetworkClipboardSender {
    pub fn new(network: Arc<dyn NetworkState>) -> Self {
        Self { network }
    }
}

impl ClipboardSender for NetworkClipboardSender {
    fn peer_count(&self) -> usize {
        self.network.connected_peer_count()
    }

    fn broadcast_text(&self, message: &ClipboardTextMessage) -> Result<(), String> {
        self.network
            .broadcast_packet(vec![Event::ClipboardText {
                content: message.content.clone(),
                sequence: message.sequence,
                content_hash: message.content_hash,
                timestamp: message.timestamp,
            }])
            .map_err(|e| e.to_string())
    }

    fn broadcast_ack(&self, message: &ClipboardAckMessage) -> Result<(), String> {
        self.network
            .broadcast_packet(vec![Event::ClipboardAck {
                sequence: message.sequence,
                received_hash: message.received_hash,
            }])
            .map_err(|e| e.to_string())
    }
}

/// Host adapter: the global runtime handle behind `AckTimeoutTimer`.
pub struct HandleAckTimeoutTimer {
    handle: tokio::runtime::Handle,
}

impl HandleAckTimeoutTimer {
    pub fn new(handle: tokio::runtime::Handle) -> Self {
        Self { handle }
    }
}

impl AckTimeoutTimer for HandleAckTimeoutTimer {
    fn after(
        &self,
        delay: Duration,
        sequence: u64,
        on_timeout: Box<dyn FnOnce(u64) + Send>,
    ) {
        self.handle.spawn(async move {
            tokio::time::sleep(delay).await;
            on_timeout(sequence);
        });
    }
}

// --- ClipboardSync ---

pub struct ClipboardSync {
    state: Mutex<ClipboardSyncState>,
    backend: Arc<dyn ClipboardBackend>,
    sender: Arc<dyn ClipboardSender>,
    sequences: Arc<dyn SequenceSource>,
    timestamps: Arc<dyn TimestampSource>,
    timers: Arc<dyn AckTimeoutTimer>,
    timing: PollTiming,
    self_weak: OnceLock<Weak<Self>>,
}

fn compute_hash(content: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = siphasher::sip::SipHasher13::new_with_keys(0, 0);
    content.hash(&mut hasher);
    hasher.finish()
}

impl ClipboardSync {
    pub fn new(
        backend: Arc<dyn ClipboardBackend>,
        sender: Arc<dyn ClipboardSender>,
        sequences: Arc<dyn SequenceSource>,
        timestamps: Arc<dyn TimestampSource>,
        timers: Arc<dyn AckTimeoutTimer>,
        timing: PollTiming,
        sharing_enabled: bool,
    ) -> Arc<Self> {
        let sync = Arc::new(Self {
            state: Mutex::new(ClipboardSyncState {
                mode: SyncMode::Idle,
                last_hash: None,
                suppress_next: false,
                clock_timestamp: 0,
                clock_hash: None,
                pending: None,
                retry: RetryTracking::default(),
                stopped: false,
                sharing_enabled,
                generation: 0,
                applying_remote: false,
            }),
            backend,
            sender,
            sequences,
            timestamps,
            timers,
            timing,
            self_weak: OnceLock::new(),
        });
        let _ = sync.self_weak.set(Arc::downgrade(&sync));
        sync
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClipboardSyncState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn start(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let handle = tokio::runtime::Handle::try_current()
            .unwrap_or_else(|_| crate::platform::shared::tokio_runtime::global_runtime_handle());
        // The loop only ever touches `poll_tick`, which reads the stopped
        // flag itself; the host still aborts this handle after `stop()`.
        let sync = Arc::clone(self);
        handle.spawn(async move {
            let mut timer = tokio::time::interval(sync.timing.poll_interval);
            loop {
                timer.tick().await;
                if sync.is_stopped() {
                    return;
                }
                sync.poll_tick();
            }
        })
    }

    pub fn poll_tick(&self) {
        if self.is_stopped() {
            return;
        }
        if !self.lock().sharing_enabled {
            self.lock().mode = SyncMode::Idle;
            return;
        }
        if self.sender.peer_count() == 0 {
            self.lock().mode = SyncMode::Idle;
            return;
        }
        let generation = {
            let mut state = self.lock();
            if state.stopped || state.applying_remote {
                return;
            }
            if !state.sharing_enabled {
                state.mode = SyncMode::Idle;
                return;
            }
            if matches!(state.mode, SyncMode::Idle) {
                state.mode = SyncMode::Syncing;
            }
            if state.mode != SyncMode::Syncing {
                return;
            }
            state.generation
        };

        let content = match self.backend.read_text() {
            Ok(Some(text)) => text,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("Failed to read clipboard: {:?}", e);
                return;
            }
        };
        let hash = compute_hash(&content);
        let oversized = content.len() > MAX_CLIPBOARD_TEXT_BYTES;

        {
            let mut state = self.lock();
            if state.stopped || !state.sharing_enabled || state.mode != SyncMode::Syncing {
                return;
            }
            if state.generation != generation {
                return;
            }
            if state.suppress_next {
                state.suppress_next = false;
                if state.last_hash == Some(hash) {
                    tracing::debug!(
                        hash,
                        "clipboard unchanged after remote apply, suppressing echo"
                    );
                    return;
                }
            }
            if state.last_hash == Some(hash) {
                tracing::trace!(hash, "clipboard content unchanged, skipping broadcast");
                return;
            }
            if oversized {
                tracing::warn!(
                    content_len = content.len(),
                    max = MAX_CLIPBOARD_TEXT_BYTES,
                    "clipboard text too large to share"
                );
                state.last_hash = Some(hash);
                return;
            }
        }

        let sequence = self.sequences.next_sequence();
        let now = self.timestamps.now_microseconds();
        let expected_acks = self.sender.peer_count();
        let timestamp = {
            let mut state = self.lock();
            if state.stopped || !state.sharing_enabled || state.mode != SyncMode::Syncing {
                return;
            }
            if state.generation != generation {
                return;
            }
            let ts = std::cmp::max(now, state.clock_timestamp.saturating_add(1));
            state.clock_timestamp = ts;
            state.clock_hash = Some(hash);
            state.mode = SyncMode::AwaitingAck(sequence);
            state.pending = Some(PendingAck {
                sequence,
                content_hash: hash,
                expected_acks,
                acked_by: HashSet::new(),
            });
            ts
        };

        let message = ClipboardTextMessage {
            content,
            sequence,
            content_hash: hash,
            timestamp,
        };
        if let Err(e) = self.sender.broadcast_text(&message) {
            tracing::error!("Failed to send clipboard event: {:?}", e);
            let mut state = self.lock();
            if state.mode == SyncMode::AwaitingAck(sequence) {
                state.mode = SyncMode::Syncing;
                state.pending = None;
            }
            return;
        }

        if let Some(weak) = self.self_weak.get().cloned()
            && let Some(sync) = weak.upgrade()
        {
            let callback: Box<dyn FnOnce(u64) + Send> = Box::new(move |seq| {
                sync.on_ack_timeout(seq);
            });
            self.timers
                .after(self.timing.ack_timeout, sequence, callback);
        }
    }

    pub fn on_clipboard_text(&self, message: ClipboardTextMessage) {
        {
            let state = self.lock();
            if state.stopped {
                return;
            }
            if !state.sharing_enabled {
                drop(state);
                tracing::debug!("ignoring remote clipboard: clipboard sharing is disabled");
                self.send_ack(message.sequence, message.content_hash);
                return;
            }
        }

        if compute_hash(&message.content) != message.content_hash {
            tracing::warn!("Clipboard hash mismatch, ignoring");
            return;
        }

        let previous_hash = {
            let mut state = self.lock();
            let incoming = (message.timestamp, Some(message.content_hash));
            if incoming < (state.clock_timestamp, state.clock_hash) {
                tracing::debug!(
                    timestamp = message.timestamp,
                    hash = message.content_hash,
                    clock_timestamp = state.clock_timestamp,
                    "ignoring remote clipboard: superseded by newer or tie-winning content"
                );
                return;
            }
            state.clock_timestamp = message.timestamp;
            state.clock_hash = Some(message.content_hash);
            if state.last_hash == Some(message.content_hash) {
                drop(state);
                tracing::debug!(hash = message.content_hash, "remote clipboard already applied");
                self.send_ack(message.sequence, message.content_hash);
                return;
            }
            let previous = state.last_hash;
            state.last_hash = Some(message.content_hash);
            state.suppress_next = true;
            state.generation += 1;
            state.applying_remote = true;
            state.mode = SyncMode::Syncing;
            state.pending = None;
            previous
        };

        let written = self.backend.write_text(&message.content);
        self.lock().applying_remote = false;
        if let Err(e) = written {
            tracing::error!("Failed to set clipboard: {:?}", e);
            let mut state = self.lock();
            state.suppress_next = false;
            state.last_hash = previous_hash;
            return;
        }

        self.send_ack(message.sequence, message.content_hash);
    }

    pub fn on_clipboard_ack(&self, peer: PeerIdentity, message: ClipboardAckMessage) {
        let mut state = self.lock();
        if state.stopped || state.mode != SyncMode::AwaitingAck(message.sequence) {
            return;
        }
        let Some(pending) = state.pending.as_mut() else {
            return;
        };
        if pending.sequence != message.sequence || pending.content_hash != message.received_hash
        {
            return;
        }
        pending.acked_by.insert(peer);
        if pending.acked_by.len() < pending.expected_acks {
            return;
        }
        let hash = pending.content_hash;
        state.mode = SyncMode::Syncing;
        state.pending = None;
        state.last_hash = Some(hash);
        state.retry = RetryTracking::default();
    }

    pub fn on_ack_timeout(&self, sequence: u64) {
        let mut state = self.lock();
        if state.stopped || state.mode != SyncMode::AwaitingAck(sequence) {
            return;
        }
        let Some(pending) = state.pending.take() else {
            return;
        };
        state.mode = SyncMode::Syncing;
        if state.retry.tracked_hash == Some(pending.content_hash) {
            state.retry.attempts += 1;
        } else {
            state.retry.tracked_hash = Some(pending.content_hash);
            state.retry.attempts = 1;
        }
        if state.retry.attempts < MAX_BROADCAST_ATTEMPTS {
            state.last_hash = None;
            return;
        }
        tracing::info!(
            attempts = state.retry.attempts,
            acked = pending.acked_by.len(),
            expected = pending.expected_acks,
            "clipboard not acknowledged by every peer, giving up until it changes"
        );
        state.last_hash = Some(pending.content_hash);
        state.retry = RetryTracking::default();
    }

    pub fn on_peer_disconnect(&self) {
        let mut state = self.lock();
        state.mode = SyncMode::Idle;
        state.generation += 1;
        state.pending = None;
        state.last_hash = None;
        state.suppress_next = false;
        state.retry = RetryTracking::default();
    }

    pub fn set_sharing(&self, enabled: bool) {
        self.lock().sharing_enabled = enabled;
    }

    pub fn stop(&self) {
        self.lock().stopped = true;
    }

    pub fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    fn send_ack(&self, sequence: u64, hash: u64) {
        // A failed ack changes nothing: the sender's ack timeout retries.
        let _ = self.sender.broadcast_ack(&ClipboardAckMessage {
            sequence,
            received_hash: hash,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn test_hash(s: &str) -> u64 {
        let mut hasher = DefaultHasher::new();
        s.hash(&mut hasher);
        hasher.finish()
    }

    #[derive(Default)]
    struct MockBackend {
        text: Mutex<Option<String>>,
        fail: AtomicBool,
        set_calls: Mutex<Vec<String>>,
    }

    impl MockBackend {
        fn new(text: &str) -> Arc<Self> {
            Arc::new(Self {
                text: Mutex::new(Some(text.to_string())),
                fail: AtomicBool::new(false),
                set_calls: Mutex::new(Vec::new()),
            })
        }
        fn set_text(&self, text: &str) {
            *self.text.lock().unwrap() = Some(text.to_string());
        }
        fn current(&self) -> Option<String> {
            self.text.lock().unwrap().clone()
        }
    }

    impl ClipboardBackend for MockBackend {
        fn read_text(&self) -> Result<Option<String>, ClipboardError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(ClipboardError::Platform("mock error".into()));
            }
            Ok(self.text.lock().unwrap().clone())
        }
        fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(ClipboardError::Platform("mock error".into()));
            }
            self.set_calls.lock().unwrap().push(text.to_string());
            *self.text.lock().unwrap() = Some(text.to_string());
            Ok(())
        }
        fn clear(&self) -> Result<(), ClipboardError> {
            *self.text.lock().unwrap() = None;
            Ok(())
        }
    }

    #[derive(Default)]
    struct MockSender {
        texts: Mutex<Vec<ClipboardTextMessage>>,
        acks: Mutex<Vec<ClipboardAckMessage>>,
        peers: AtomicU64,
        block_send: AtomicBool,
    }

    impl MockSender {
        fn new(peers: u64) -> Arc<Self> {
            Arc::new(Self {
                peers: AtomicU64::new(peers),
                ..Default::default()
            })
        }
    }

    impl ClipboardSender for MockSender {
        fn peer_count(&self) -> usize {
            self.peers.load(Ordering::SeqCst) as usize
        }
        fn broadcast_text(&self, message: &ClipboardTextMessage) -> Result<(), String> {
            if self.block_send.load(Ordering::SeqCst) {
                return Err("send blocked".into());
            }
            self.texts.lock().unwrap().push(message.clone());
            Ok(())
        }
        fn broadcast_ack(&self, message: &ClipboardAckMessage) -> Result<(), String> {
            self.acks.lock().unwrap().push(*message);
            Ok(())
        }
    }

    struct FixedTimestamp(AtomicU64);

    impl TimestampSource for FixedTimestamp {
        fn now_microseconds(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct RecordingTimer {
        armed: Mutex<Vec<(Duration, u64)>>,
    }

    impl AckTimeoutTimer for RecordingTimer {
        fn after(&self, delay: Duration, sequence: u64, _cb: Box<dyn FnOnce(u64) + Send>) {
            self.armed.lock().unwrap().push((delay, sequence));
        }
    }

    struct Fixture {
        sync: Arc<ClipboardSync>,
        backend: Arc<MockBackend>,
        sender: Arc<MockSender>,
        timer: Arc<RecordingTimer>,
    }

    fn fixture(text: &str, peers: u64, now_us: u64) -> Fixture {
        let backend = MockBackend::new(text);
        let sender = MockSender::new(peers);
        let timer = Arc::new(RecordingTimer::default());
        let sync = ClipboardSync::new(
            backend.clone() as Arc<dyn ClipboardBackend>,
            sender.clone() as Arc<dyn ClipboardSender>,
            Arc::new(ClipboardSequence::new()) as Arc<dyn SequenceSource>,
            Arc::new(FixedTimestamp(AtomicU64::new(now_us))) as Arc<dyn TimestampSource>,
            timer.clone() as Arc<dyn AckTimeoutTimer>,
            PollTiming {
                poll_interval: Duration::from_millis(100),
                ack_timeout: Duration::from_secs(2),
            },
            true,
        );
        Fixture {
            sync,
            backend,
            sender,
            timer,
        }
    }

    fn set_awaiting(fx: &Fixture, sequence: u64, hash: u64, expected: usize) {
        let mut state = fx.sync.lock();
        state.mode = SyncMode::AwaitingAck(sequence);
        state.pending = Some(PendingAck {
            sequence,
            content_hash: hash,
            expected_acks: expected,
            acked_by: HashSet::new(),
        });
    }

    fn text_msg(content: &str, sequence: u64, timestamp: u64) -> ClipboardTextMessage {
        ClipboardTextMessage {
            content: content.to_string(),
            sequence,
            content_hash: test_hash(content),
            timestamp,
        }
    }

    #[test]
    fn initial_state_is_idle() {
        let fx = fixture("initial", 1, 1000);
        assert_eq!(fx.sync.lock().mode, SyncMode::Idle);
        assert_eq!(fx.sync.lock().clock_timestamp, 0);
    }

    #[test]
    fn hash_matches_std_default_hasher() {
        for text in ["", "hello", "café 世界\r\n"] {
            assert_eq!(compute_hash(text), test_hash(text));
        }
        assert_ne!(compute_hash("hello"), compute_hash("world"));
    }

    #[test]
    fn a_poll_overtaken_by_a_remote_copy_is_not_sent() {
        struct OvertakenBackend {
            sync: Mutex<std::sync::Weak<ClipboardSync>>,
            pending_remote: Mutex<Option<ClipboardTextMessage>>,
        }
        impl ClipboardBackend for OvertakenBackend {
            fn read_text(&self) -> Result<Option<String>, ClipboardError> {
                if let Some(message) = self.pending_remote.lock().unwrap().take()
                    && let Some(sync) = self.sync.lock().unwrap().upgrade()
                {
                    sync.on_clipboard_text(message);
                }
                Ok(Some("old local text".to_string()))
            }
            fn write_text(&self, _text: &str) -> Result<(), ClipboardError> {
                Ok(())
            }
            fn clear(&self) -> Result<(), ClipboardError> {
                Ok(())
            }
        }

        let backend = Arc::new(OvertakenBackend {
            sync: Mutex::new(std::sync::Weak::new()),
            pending_remote: Mutex::new(Some(text_msg("new remote text", 1, 5000))),
        });
        let sender = MockSender::new(1);
        let sync = ClipboardSync::new(
            backend.clone() as Arc<dyn ClipboardBackend>,
            sender.clone() as Arc<dyn ClipboardSender>,
            Arc::new(ClipboardSequence::new()) as Arc<dyn SequenceSource>,
            Arc::new(FixedTimestamp(AtomicU64::new(1000))) as Arc<dyn TimestampSource>,
            Arc::new(RecordingTimer::default()) as Arc<dyn AckTimeoutTimer>,
            PollTiming {
                poll_interval: Duration::from_millis(100),
                ack_timeout: Duration::from_secs(2),
            },
            true,
        );
        *backend.sync.lock().unwrap() = Arc::downgrade(&sync);
        sync.poll_tick();
        assert!(sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn suppress_flag_prevents_echo() {
        let fx = fixture("initial", 1, 1000);
        fx.sync.on_clipboard_text(text_msg("remote content", 1, 1000));
        assert!(fx.sync.lock().suppress_next);
        assert_eq!(fx.backend.current().as_deref(), Some("remote content"));

        fx.sync.poll_tick();
        assert!(fx.sender.texts.lock().unwrap().is_empty());
        assert!(!fx.sync.lock().suppress_next);
    }

    #[test]
    fn hash_tracking_prevents_duplicate_send() {
        let fx = fixture("stable content", 1, 1000);
        fx.sync.lock().last_hash = Some(test_hash("stable content"));
        fx.sync.poll_tick();
        assert!(fx.sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn hash_change_triggers_send() {
        let fx = fixture("old content", 1, 1000);
        fx.sync.poll_tick();
        let texts = fx.sender.texts.lock().unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].content, "old content");
        assert_eq!(texts[0].sequence, 0);
        assert_eq!(
            fx.sync.lock().mode,
            SyncMode::AwaitingAck(texts[0].sequence)
        );
        assert_eq!(fx.timer.armed.lock().unwrap().len(), 1);
    }

    #[test]
    fn ack_received_clears_pending() {
        let fx = fixture("content", 1, 1000);
        set_awaiting(&fx, 42, 123, 1);
        fx.sync.on_clipboard_ack(
            PeerIdentity::Known("peer-b".into()),
            ClipboardAckMessage {
                sequence: 42,
                received_hash: 123,
            },
        );
        let state = fx.sync.lock();
        assert_eq!(state.mode, SyncMode::Syncing);
        assert!(state.pending.is_none());
        assert_eq!(state.last_hash, Some(123));
    }

    #[test]
    fn stale_and_wrong_hash_acks_ignored_and_peers_must_be_distinct() {
        let fx = fixture("content", 2, 1000);
        set_awaiting(&fx, 7, 123, 2);
        let ack = |seq, hash| ClipboardAckMessage {
            sequence: seq,
            received_hash: hash,
        };
        fx.sync
            .on_clipboard_ack(PeerIdentity::Known("peer-b".into()), ack(999, 123));
        fx.sync
            .on_clipboard_ack(PeerIdentity::Known("peer-b".into()), ack(7, 999));
        fx.sync
            .on_clipboard_ack(PeerIdentity::Known("peer-b".into()), ack(7, 123));
        fx.sync
            .on_clipboard_ack(PeerIdentity::Known("peer-b".into()), ack(7, 123));
        assert_eq!(fx.sync.lock().mode, SyncMode::AwaitingAck(7));
        fx.sync
            .on_clipboard_ack(PeerIdentity::Address("10.0.0.2:9".into()), ack(7, 123));
        assert_eq!(fx.sync.lock().mode, SyncMode::Syncing);
        assert_eq!(fx.sync.lock().last_hash, Some(123));
    }

    #[test]
    fn ack_timeout_retries_then_gives_up_after_max_attempts() {
        let fx = fixture("content", 1, 1000);
        for sequence in 0..MAX_BROADCAST_ATTEMPTS - 1 {
            set_awaiting(&fx, u64::from(sequence), 123, 1);
            fx.sync.on_ack_timeout(u64::from(sequence));
            assert_eq!(fx.sync.lock().last_hash, None);
            assert_eq!(fx.sync.lock().mode, SyncMode::Syncing);
        }
        set_awaiting(&fx, 99, 123, 1);
        fx.sync.on_ack_timeout(999);
        assert_eq!(fx.sync.lock().mode, SyncMode::AwaitingAck(99));
        fx.sync.on_ack_timeout(99);
        assert_eq!(fx.sync.lock().last_hash, Some(123));
        assert_eq!(fx.sync.lock().retry.attempts, 0);
    }

    #[test]
    fn peer_disconnect_clears_state_but_keeps_clock() {
        let fx = fixture("content", 1, 1000);
        fx.sync.on_clipboard_text(text_msg("remote", 1, 2000));
        fx.sync.on_peer_disconnect();
        let state = fx.sync.lock();
        assert_eq!(state.mode, SyncMode::Idle);
        assert!(state.pending.is_none());
        assert_eq!(state.last_hash, None);
        assert_eq!(state.clock_timestamp, 2000);
        assert!(!state.suppress_next);
    }

    #[test]
    fn hash_integrity_check_drops_mismatch_without_ack() {
        let fx = fixture("content", 1, 1000);
        let mut msg = text_msg("content", 1, 1000);
        msg.content_hash = test_hash("different content");
        fx.sync.on_clipboard_text(msg);
        assert_eq!(fx.backend.current().as_deref(), Some("content"));
        assert!(fx.sender.acks.lock().unwrap().is_empty());
    }

    #[test]
    fn ordering_rejects_older_and_equal_lower_but_passes_equal_hash() {
        let fx = fixture("local", 1, 1000);
        fx.sync.on_clipboard_text(text_msg("newer", 1, 2000));
        assert_eq!(fx.backend.current().as_deref(), Some("newer"));
        fx.sender.acks.lock().unwrap().clear();

        fx.sync.on_clipboard_text(text_msg("older text", 2, 1000));
        assert_eq!(fx.backend.current().as_deref(), Some("newer"));
        assert!(fx.sender.acks.lock().unwrap().is_empty());

        // Equal timestamp, equal hash: already-known ack, no rewrite.
        fx.sync.on_clipboard_text(text_msg("newer", 3, 2000));
        assert_eq!(fx.backend.set_calls.lock().unwrap().len(), 1);
        assert_eq!(fx.sender.acks.lock().unwrap().len(), 1);
    }

    #[test]
    fn simultaneous_copies_with_equal_timestamps_converge() {
        let a = fixture("Alpha", 1, 1000);
        let b = fixture("Beta", 1, 1000);
        a.sync.poll_tick();
        b.sync.poll_tick();
        let from_a = a.sender.texts.lock().unwrap()[0].clone();
        let from_b = b.sender.texts.lock().unwrap()[0].clone();
        assert_eq!(from_a.timestamp, from_b.timestamp);

        for _ in 0..2 {
            a.sync.on_clipboard_text(from_b.clone());
            b.sync.on_clipboard_text(from_a.clone());
        }

        let winner = if from_a.content_hash > from_b.content_hash {
            &from_a
        } else {
            &from_b
        };
        assert_eq!(a.backend.current().as_ref(), Some(&winner.content));
        assert_eq!(b.backend.current().as_ref(), Some(&winner.content));
    }

    #[test]
    fn failed_write_rolls_back_hash_and_sends_no_ack() {
        let fx = fixture("local", 1, 1000);
        fx.backend.fail.store(true, Ordering::SeqCst);
        fx.sync.on_clipboard_text(text_msg("remote", 1, 1000));
        let state = fx.sync.lock();
        assert_eq!(state.last_hash, None);
        assert!(!state.suppress_next);
        assert!(fx.sender.acks.lock().unwrap().is_empty());
    }

    #[test]
    fn send_failure_reverts_to_syncing() {
        let fx = fixture("content", 1, 1000);
        fx.sender.block_send.store(true, Ordering::SeqCst);
        fx.sync.poll_tick();
        let state = fx.sync.lock();
        assert_eq!(state.mode, SyncMode::Syncing);
        assert!(state.pending.is_none());
    }

    #[test]
    fn disabled_sync_skips_poll_but_still_acks_receive() {
        let fx = fixture("local content", 1, 1000);
        fx.sync.set_sharing(false);
        fx.sync.poll_tick();
        assert!(fx.sender.texts.lock().unwrap().is_empty());
        assert_eq!(fx.sync.lock().mode, SyncMode::Idle);

        fx.sync.on_clipboard_text(text_msg("remote content", 1, 1000));
        assert_eq!(fx.backend.current().as_deref(), Some("local content"));
        assert_eq!(fx.sender.acks.lock().unwrap().len(), 1);

        fx.sync.set_sharing(true);
        fx.sync.on_clipboard_text(text_msg("remote content", 1, 1000));
        assert_eq!(fx.backend.current().as_deref(), Some("remote content"));
    }

    #[test]
    fn no_peer_forces_idle_and_sends_nothing() {
        let fx = fixture("content", 0, 1000);
        fx.sync.poll_tick();
        assert!(fx.sender.texts.lock().unwrap().is_empty());
        assert_eq!(fx.sync.lock().mode, SyncMode::Idle);
    }

    #[test]
    fn broadcast_timestamp_advances_past_skewed_remote() {
        let fx = fixture("initial", 1, 1000);
        let future = 1_000_000_000;
        fx.sync.on_clipboard_text(text_msg("mac remote text", 1, future));
        fx.backend.set_text("windows local text");
        fx.sync.poll_tick();
        let texts = fx.sender.texts.lock().unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].content, "windows local text");
        assert!(texts[0].timestamp > future);
    }

    #[test]
    fn empty_clipboard_is_silently_dropped() {
        let fx = fixture("initial", 1, 1000);
        *fx.backend.text.lock().unwrap() = None;
        fx.sync.poll_tick();
        assert!(fx.sender.texts.lock().unwrap().is_empty());
    }

    #[test]
    fn oversized_text_records_hash_and_sends_nothing() {
        let big = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        let fx = fixture(&big, 1, 1000);
        fx.sync.poll_tick();
        assert!(fx.sender.texts.lock().unwrap().is_empty());
        assert_eq!(fx.sync.lock().last_hash, Some(compute_hash(&big)));
    }

    #[test]
    fn remote_text_during_await_cancels_pending_wait() {
        let fx = fixture("local", 1, 1000);
        set_awaiting(&fx, 5, test_hash("local"), 1);
        fx.sync.on_clipboard_text(text_msg("remote", 6, 5000));
        let state = fx.sync.lock();
        assert_eq!(state.mode, SyncMode::Syncing);
        assert!(state.pending.is_none());
    }

    #[test]
    fn stopped_sync_ignores_poll_and_receive() {
        let fx = fixture("local", 1, 1000);
        fx.sync.stop();
        fx.sync.poll_tick();
        fx.sync.on_clipboard_text(text_msg("remote", 1, 1000));
        assert!(fx.sender.texts.lock().unwrap().is_empty());
        assert!(fx.sender.acks.lock().unwrap().is_empty());
        assert_eq!(fx.backend.current().as_deref(), Some("local"));
    }
}
