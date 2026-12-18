use anyhow::Result;
use zerog::core::events::{ClipboardSequence, Event};
use zerog::core::platform::traits::{ClipboardError, ClipboardManager, NetworkState};
use std::sync::Arc;
use std::time::Duration;

struct MockClipboard;
impl ClipboardManager for MockClipboard {
    fn get_clipboard_text(&self) -> Result<Option<String>, ClipboardError> {
        Ok(None)
    }
    fn set_clipboard_text(&self, _content: &str) -> Result<(), ClipboardError> {
        Ok(())
    }
    fn clear_clipboard(&self) -> Result<(), ClipboardError> {
        Ok(())
    }
}

struct MockNetwork;
impl NetworkState for MockNetwork {
    fn broadcast_packet(&self, _events: Vec<Event>) -> Result<()> {
        Ok(())
    }
    fn active_target(&self) -> Option<std::net::SocketAddr> {
        None
    }
    fn has_any_peer(&self) -> bool {
        false
    }
}

#[test]
fn test_clipboard_sync_start_panics_without_runtime() {
    // Attempting to access ClipboardSync which might be private
    use zerog::platform::shared::clipboard_sync::{
        ClipboardBackend, ClipboardManagerBackend, ClipboardSender, ClipboardSync,
        HandleAckTimeoutTimer, NetworkClipboardSender, PollTiming, SequenceSource,
        TimestampSource,
    };

    let clipboard = Arc::new(MockClipboard);
    let network = Arc::new(MockNetwork);
    let sequence = Arc::new(ClipboardSequence::default());

    let backend: Arc<dyn ClipboardBackend> = Arc::new(ClipboardManagerBackend::new(
        clipboard as Arc<dyn ClipboardManager>,
    ));
    let sender: Arc<dyn ClipboardSender> =
        Arc::new(NetworkClipboardSender::new(network as Arc<dyn NetworkState>));

    let sync = ClipboardSync::new(
        backend,
        sender,
        sequence.clone() as Arc<dyn SequenceSource>,
        sequence as Arc<dyn TimestampSource>,
        Arc::new(HandleAckTimeoutTimer::new(
            zerog::platform::shared::tokio_runtime::global_runtime_handle(),
        )),
        PollTiming::new(Duration::from_millis(100), Duration::from_secs(1)),
        true,
    );

    let handle = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            sync.start();
        }));
        result
    });

    let result = handle.join().unwrap();
    assert!(
        result.is_ok(),
        "Expected start() to succeed even when called outside of a Tokio runtime, thanks to global handle"
    );
}
