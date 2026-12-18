use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc};

use crate::core::platform::traits::NetworkState;

use super::book::{TransferBook, TransferEvent};
use super::link::{NetworkLink, SystemClock, UuidIds};
use super::loops::ReceiveLoop;
use super::manifest::{Chunk, Manifest};

// Compatibility facade over TransferBook (docs/file-transfer-refactor.md
// SG1): session_manager, packet_handler, controller and the Tauri commands
// still consume this surface. Removal condition: SG1 migration.
pub struct TransferSync {
    book: Arc<TransferBook>,
}

impl TransferSync {
    pub fn new(network: Arc<dyn NetworkState>, handle: Handle) -> Self {
        let link = Arc::new(NetworkLink::new(network));
        let clock = Arc::new(SystemClock);
        let (chunk_tx, chunk_rx) = mpsc::unbounded_channel::<Chunk>();
        let book = TransferBook::new(
            Arc::clone(&link) as Arc<dyn super::link::SessionLink>,
            Arc::clone(&clock) as Arc<dyn super::link::Clock>,
            Arc::new(UuidIds),
            chunk_tx,
        );
        book.attach_runtime(handle.clone());
        let receive_loop = ReceiveLoop::new(
            Arc::clone(&book),
            chunk_rx,
            Arc::clone(&link) as Arc<dyn super::link::SessionLink>,
            Arc::clone(&clock) as Arc<dyn super::link::Clock>,
        );
        let task = handle.spawn(receive_loop.run());
        book.set_receive_task(task);
        Self { book }
    }

    pub fn stop(&self) {
        self.book.stop();
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TransferEvent> {
        self.book.subscribe()
    }

    pub fn start_transfer(
        &self,
        paths: Vec<PathBuf>,
        sender_peer_id: &str,
        sender_name: &str,
        target_peer_id: Option<String>,
    ) -> Result<Manifest> {
        self.book
            .start_as(sender_peer_id, sender_name, target_peer_id, paths)
            .map_err(|e| anyhow::anyhow!(e))
    }

    pub fn accept_transfer(&self, transfer_id: &str, target_dir: PathBuf) -> Result<()> {
        self.book
            .accept(transfer_id, target_dir)
            .map_err(|e| anyhow::anyhow!(e))
    }

    pub fn reject_transfer(&self, transfer_id: &str, reason: &str) -> Result<()> {
        self.book
            .reject(transfer_id, reason.to_string())
            .map_err(|e| anyhow::anyhow!(e))
    }

    pub fn handle_received_offer(&self, manifest: Manifest) {
        self.book.on_offer(manifest);
    }

    pub fn handle_received_accept(&self, transfer_id: String) {
        self.book.on_accept(&transfer_id);
    }

    pub fn handle_received_chunk(&self, chunk: Chunk) {
        self.book.enqueue_chunk(chunk);
    }

    pub fn handle_received_reject(&self, transfer_id: &str, reason: &str) {
        self.book.on_reject(transfer_id, reason.to_string());
    }

    pub fn handle_received_cancel(&self, transfer_id: &str) {
        self.book.on_cancel(transfer_id);
    }

    pub fn notify_peer_disconnected(&self, peer_id: Option<&str>) {
        self.book.abort_peer(peer_id.map(str::to_string));
    }

    pub fn get_pending_offer(&self, transfer_id: &str) -> Option<Manifest> {
        self.book.get_pending_offer(transfer_id)
    }
}

impl Drop for TransferSync {
    fn drop(&mut self) {
        // ReceiveLoop/SendLoop tasks hold the book; aborting them here is
        // what releases it (the old worker-abort-on-drop behaviour).
        self.book.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::events::Event;
    use std::fs::File;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    struct TestNetwork {
        sent: Mutex<Vec<Event>>,
    }

    impl NetworkState for TestNetwork {
        fn broadcast_packet(&self, events: Vec<Event>) -> anyhow::Result<()> {
            self.sent.lock().unwrap().extend(events);
            Ok(())
        }

        fn active_target(&self) -> Option<SocketAddr> {
            None
        }

        fn has_any_peer(&self) -> bool {
            true
        }
    }

    async fn wait_for_completion(
        rx: &mut broadcast::Receiver<TransferEvent>,
        want_success: bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(event) = rx.try_recv() {
                if let TransferEvent::Complete(completion) = event {
                    assert_eq!(completion.success, want_success);
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn transfer_sync_async_worker_delivers_file() {
        let temp_dir = std::env::temp_dir().join(format!("zerog_sync_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let src_file = temp_dir.join("payload.bin");
        {
            let mut f = File::create(&src_file).unwrap();
            f.write_all(b"async worker payload test").unwrap();
        }
        let network = Arc::new(TestNetwork {
            sent: Mutex::new(Vec::new()),
        });
        let sync = TransferSync::new(network, Handle::current());
        let manifest = sync
            .start_transfer(vec![src_file], "peer_a", "Sender", None)
            .unwrap();
        sync.handle_received_offer(manifest.clone());
        let dest_dir = temp_dir.join("dest");
        sync.accept_transfer(&manifest.transfer_id, dest_dir.clone())
            .unwrap();
        let mut rx = sync.subscribe();
        let chunk = Chunk {
            transfer_id: manifest.transfer_id.clone(),
            file_id: manifest.files[0].id.clone(),
            offset: 0,
            data: b"async worker payload test".to_vec(),
            is_last: true,
        };
        sync.handle_received_chunk(chunk);
        assert!(wait_for_completion(&mut rx, true).await);
        let content = std::fs::read(dest_dir.join("payload.bin")).unwrap();
        assert_eq!(content, b"async worker payload test");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn transfer_sync_disconnect_aborts_incoming_and_cleans_file() {
        let temp_dir = std::env::temp_dir().join(format!("zerog_sync_abort_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let src_file = temp_dir.join("partial.bin");
        {
            let mut f = File::create(&src_file).unwrap();
            f.write_all(b"partial content before disconnect").unwrap();
        }
        let network = Arc::new(TestNetwork {
            sent: Mutex::new(Vec::new()),
        });
        let sync = TransferSync::new(network, Handle::current());
        let manifest = sync
            .start_transfer(vec![src_file], "peer_a", "Sender", None)
            .unwrap();
        sync.handle_received_offer(manifest.clone());
        let dest_dir = temp_dir.join("dest");
        sync.accept_transfer(&manifest.transfer_id, dest_dir.clone())
            .unwrap();
        let mut rx = sync.subscribe();
        let chunk = Chunk {
            transfer_id: manifest.transfer_id.clone(),
            file_id: manifest.files[0].id.clone(),
            offset: 0,
            data: b"partial content".to_vec(),
            is_last: false,
        };
        sync.handle_received_chunk(chunk);
        let dest_file = dest_dir.join("partial.bin");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if dest_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(dest_file.exists());
        sync.notify_peer_disconnected(Some("peer_a"));
        assert!(wait_for_completion(&mut rx, false).await);
        assert!(!dest_file.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn transfer_sync_disconnect_aborts_outgoing() {
        let temp_dir = std::env::temp_dir().join(format!("zerog_out_abort_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let src_file = temp_dir.join("outgoing.bin");
        {
            let mut f = File::create(&src_file).unwrap();
            f.write_all(b"outgoing data").unwrap();
        }
        let network = Arc::new(TestNetwork {
            sent: Mutex::new(Vec::new()),
        });
        let sync = TransferSync::new(network, Handle::current());
        let manifest = sync
            .start_transfer(vec![src_file], "peer_local", "Sender", Some("peer_b".to_string()))
            .unwrap();
        let mut rx = sync.subscribe();
        sync.notify_peer_disconnected(Some("peer_b"));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut failed = false;
        while Instant::now() < deadline {
            if let Ok(event) = rx.try_recv() {
                if let TransferEvent::Complete(c) = event {
                    if c.transfer_id == manifest.transfer_id {
                        assert!(!c.success);
                        failed = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(failed);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
