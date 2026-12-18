use std::sync::Arc;
use std::time::Duration;

use crate::core::events::Event;

use super::book::TransferBook;
use super::link::{ChunkQueueRx, Clock, SessionLink};

// §C3 ReceiveLoop: one background task per book — queue drain + 2 s tick
// timeout sweep. All table mutation goes through the book (§C2 G1/G2).
pub struct ReceiveLoop {
    book: Arc<TransferBook>,
    queue_rx: ChunkQueueRx,
    #[allow(dead_code)]
    link: Arc<dyn SessionLink>,
    #[allow(dead_code)]
    clock: Arc<dyn Clock>,
}

impl ReceiveLoop {
    pub fn new(
        book: Arc<TransferBook>,
        queue_rx: ChunkQueueRx,
        link: Arc<dyn SessionLink>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            book,
            queue_rx,
            link,
            clock,
        }
    }

    pub async fn run(mut self) {
        let mut check_interval = tokio::time::interval(Duration::from_secs(2));
        check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                chunk_opt = self.queue_rx.recv() => {
                    let Some(chunk) = chunk_opt else { break; };
                    self.book.receive_chunk(chunk);
                }
                _ = check_interval.tick() => {
                    self.book.sweep_timeouts();
                }
            }
        }
    }
}

// §C3 SendLoop: stateless driver over the book's OutgoingSend record.
// One task per accepted outgoing transfer; no second cursor (§C2 G3).
pub struct SendLoop {
    pub book: Arc<TransferBook>,
    pub transfer_id: String,
    pub link: Arc<dyn SessionLink>,
    pub clock: Arc<dyn Clock>,
}

impl SendLoop {
    pub fn new(
        book: Arc<TransferBook>,
        transfer_id: String,
        link: Arc<dyn SessionLink>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            book,
            transfer_id,
            link,
            clock,
        }
    }

    pub async fn run(self) {
        loop {
            if !self.link.has_any_peer() {
                self.book.emit_failure(
                    &self.transfer_id,
                    "transfer failed: peer disconnected".to_string(),
                );
                break;
            }
            match self.book.next_chunk(&self.transfer_id) {
                Ok(Some((payload, progress, is_transfer_done))) => {
                    let event = Event::FileChunk { chunk: payload };
                    if let Err(e) = self.link.broadcast(event) {
                        self.book.emit_failure(
                            &self.transfer_id,
                            format!("failed to send chunk: {e}"),
                        );
                        break;
                    }
                    if self.book.progress_due(&self.transfer_id, is_transfer_done) {
                        self.book.emit_progress(progress);
                    }
                    if is_transfer_done {
                        self.book.complete_outgoing(&self.transfer_id);
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = self.link.broadcast(Event::FileCancel {
                        transfer_id: self.transfer_id.clone(),
                    });
                    self.book
                        .emit_failure(&self.transfer_id, format!("read error: {e}"));
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}
