use anyhow::{Context, Result as AnyResult, bail};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, create_dir_all};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::broadcast;

use crate::core::events::Event;

use super::link::{ChunkQueueTx, Clock, IdSource, SessionLink};
use super::loops::SendLoop;
use super::manifest::{Chunk, Completion, Manifest, ManifestFile, TransferProgress};

pub const CHUNK_SIZE: usize = 65536;
pub const DEFAULT_CHUNK_SIZE: usize = CHUNK_SIZE;

// §C3 outgoing record inside TransferBook; read cursor driven by SendLoop.
pub struct OutgoingSend {
    pub manifest: Manifest,
    pub source_paths: Vec<PathBuf>,
    pub target_peer_id: Option<String>,
    pub started: bool,
    pub file_index: usize,
    pub offset: u64,
    pub handle: Option<File>,
    pub bytes_sent: u64,
    pub last_emit: Instant,
}

// §C3 incoming record inside TransferBook; driven by ReceiveLoop.
pub struct IncomingWrite {
    pub manifest: Manifest,
    pub target_dir: PathBuf,
    pub file_index: usize,
    pub handle: Option<File>,
    pub bytes_received: u64,
    pub last_activity: Instant,
    pub completed: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum TransferEvent {
    Offer(Manifest),
    Progress(TransferProgress),
    Complete(Completion),
}

// All mutable transfer tables live behind this one lock (single state owner,
// spec §C2). `last_receive_emit` is the receiver's global throttle clock.
struct Tables {
    pending_offers: HashMap<String, Manifest>,
    outgoing: HashMap<String, OutgoingSend>,
    incoming: HashMap<String, IncomingWrite>,
    last_receive_emit: Instant,
}

pub struct TransferBook {
    tables: Mutex<Tables>,
    link: Arc<dyn SessionLink>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdSource>,
    chunk_tx: ChunkQueueTx,
    events_tx: broadcast::Sender<TransferEvent>,
    send_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    receive_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    // Adapted member (refactor doc SG1/SG2): the spawn site provider is the
    // session's global runtime handle, handed in by the facade at assembly.
    runtime: Mutex<Option<Handle>>,
}

impl TransferBook {
    pub fn new(
        link: Arc<dyn SessionLink>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdSource>,
        chunk_tx: ChunkQueueTx,
    ) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(128);
        Arc::new(Self {
            tables: Mutex::new(Tables {
                pending_offers: HashMap::new(),
                outgoing: HashMap::new(),
                incoming: HashMap::new(),
                last_receive_emit: clock.now() - Duration::from_secs(1),
            }),
            link,
            clock,
            ids,
            chunk_tx,
            events_tx,
            send_tasks: Mutex::new(Vec::new()),
            receive_task: Mutex::new(None),
            runtime: Mutex::new(None),
        })
    }

    pub fn attach_runtime(&self, handle: Handle) {
        *self.runtime.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }

    pub fn set_receive_task(&self, task: tokio::task::JoinHandle<()>) {
        *self.receive_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TransferEvent> {
        self.events_tx.subscribe()
    }

    fn runtime_handle(&self) -> Handle {
        if let Some(handle) = self.runtime.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return handle;
        }
        Handle::try_current().expect("transfer book has no runtime handle attached")
    }

    fn emit(&self, event: TransferEvent) {
        let _ = self.events_tx.send(event);
    }

    fn lock_tables(&self) -> std::sync::MutexGuard<'_, Tables> {
        self.tables.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn start(
        self: &Arc<Self>,
        paths: Vec<PathBuf>,
        target_peer_id: Option<String>,
    ) -> Result<Manifest, String> {
        let sender_peer_id = self.link.local_peer_id();
        let sender_name = self.link.local_name();
        self.start_as(&sender_peer_id, &sender_name, target_peer_id, paths)
    }

    // Seam used by the facade: old callers pass identity per call (refactor
    // doc SG2), so the book takes it as data here instead of racing the link.
    pub(crate) fn start_as(
        self: &Arc<Self>,
        sender_peer_id: &str,
        sender_name: &str,
        target_peer_id: Option<String>,
        paths: Vec<PathBuf>,
    ) -> Result<Manifest, String> {
        let manifest = build_offer(
            &*self.ids,
            sender_peer_id,
            sender_name,
            target_peer_id.clone(),
            &paths,
        )
        .map_err(|e| e.to_string())?;
        self.lock_tables().outgoing.insert(
            manifest.transfer_id.clone(),
            OutgoingSend {
                manifest: manifest.clone(),
                source_paths: paths,
                target_peer_id,
                started: false,
                file_index: 0,
                offset: 0,
                handle: None,
                bytes_sent: 0,
                last_emit: self.clock.now() - Duration::from_secs(1),
            },
        );
        self.link
            .broadcast(Event::FileOffer { manifest: manifest.clone() })?;
        Ok(manifest)
    }

    pub fn on_offer(self: &Arc<Self>, manifest: Manifest) -> bool {
        let is_new = {
            let mut tables = self.lock_tables();
            if tables.pending_offers.contains_key(&manifest.transfer_id)
                || tables.incoming.contains_key(&manifest.transfer_id)
            {
                return false;
            }
            tables
                .pending_offers
                .insert(manifest.transfer_id.clone(), manifest.clone());
            true
        };
        if is_new {
            self.emit(TransferEvent::Offer(manifest));
        }
        is_new
    }

    pub fn accept(
        self: &Arc<Self>,
        transfer_id: &str,
        target_dir: PathBuf,
    ) -> Result<(), String> {
        // Shipped order (spec §B6): the pending entry is removed first, so a
        // directory-creation failure loses the offer and inserts nothing.
        let manifest = {
            let mut tables = self.lock_tables();
            tables
                .pending_offers
                .remove(transfer_id)
                .ok_or_else(|| format!("transfer {transfer_id} not found in pending offers"))?
        };
        create_dir_all(&target_dir)
            .with_context(|| format!("failed to create target directory {}", target_dir.display()))
            .map_err(|e| e.to_string())?;
        self.lock_tables().incoming.insert(
            transfer_id.to_string(),
            IncomingWrite {
                manifest,
                target_dir,
                file_index: 0,
                handle: None,
                bytes_received: 0,
                last_activity: self.clock.now(),
                completed: false,
            },
        );
        // Broadcast only after incoming record + directory exist (§B10 inv. 5).
        self.link.broadcast(Event::FileAccept {
            transfer_id: transfer_id.to_string(),
        })
    }

    pub fn reject(self: &Arc<Self>, transfer_id: &str, reason: String) -> Result<(), String> {
        {
            let mut tables = self.lock_tables();
            tables.pending_offers.remove(transfer_id);
        }
        self.link.broadcast(Event::FileReject {
            transfer_id: transfer_id.to_string(),
            reason,
        })
    }

    pub fn on_accept(self: &Arc<Self>, transfer_id: &str) {
        {
            let mut tables = self.lock_tables();
            let Some(outgoing) = tables.outgoing.get_mut(transfer_id) else {
                return;
            };
            if outgoing.started {
                return;
            }
            outgoing.started = true;
            outgoing.last_emit = self.clock.now() - Duration::from_secs(1);
        }
        let handle = self.runtime_handle();
        let send_loop = SendLoop::new(
            Arc::clone(self),
            transfer_id.to_string(),
            Arc::clone(&self.link),
            Arc::clone(&self.clock),
        );
        let task = handle.spawn(send_loop.run());
        self.send_tasks.lock().unwrap_or_else(|e| e.into_inner()).push(task);
    }

    pub fn on_reject(self: &Arc<Self>, transfer_id: &str, reason: String) {
        if self.cancel_entry(transfer_id) {
            self.emit(TransferEvent::Complete(Completion::failed(
                transfer_id,
                reason,
            )));
        }
    }

    pub fn on_cancel(self: &Arc<Self>, transfer_id: &str) {
        if self.cancel_entry(transfer_id) {
            self.emit(TransferEvent::Complete(Completion::failed(
                transfer_id,
                "cancelled by remote peer",
            )));
        }
    }

    pub fn enqueue_chunk(self: &Arc<Self>, chunk: Chunk) {
        let _ = self.chunk_tx.send(chunk);
    }

    pub fn abort_peer(self: &Arc<Self>, peer_id: Option<String>) {
        if peer_id.is_none() && self.link.has_any_peer() {
            return;
        }
        let aborted = abort_for_peer(&mut self.lock_tables(), peer_id.as_deref());
        for (transfer_id, is_incoming) in aborted {
            let error = if is_incoming {
                "transfer failed: sender disconnected"
            } else {
                "transfer failed: receiver disconnected"
            };
            self.emit(TransferEvent::Complete(Completion::failed(
                &transfer_id,
                error,
            )));
        }
    }

    pub fn stop(self: &Arc<Self>) {
        self.abort_receive_task();
        let mut tasks = self.send_tasks.lock().unwrap_or_else(|e| e.into_inner());
        for task in tasks.drain(..) {
            task.abort();
        }
    }

    fn abort_receive_task(&self) {
        if let Some(task) = self.receive_task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            task.abort();
        }
    }

    pub fn get_pending_offer(&self, transfer_id: &str) -> Option<Manifest> {
        self.lock_tables().pending_offers.get(transfer_id).cloned()
    }

    // ---- seams consumed by ReceiveLoop (spec §C4 FileStore/incoming rules)

    pub(crate) fn receive_chunk(&self, chunk: Chunk) {
        let transfer_id = chunk.transfer_id.clone();
        let outcome = {
            let mut tables = self.lock_tables();
            if !tables.incoming.contains_key(&transfer_id) {
                return; // stray chunk: silently dropped (spec §A)
            }
            write_chunk(&mut tables, &chunk, self.clock.now())
        };
        match outcome {
            Ok((progress, just_completed, saved_path)) => {
                let now = self.clock.now();
                let should_emit = {
                    let mut tables = self.lock_tables();
                    if just_completed
                        || now.duration_since(tables.last_receive_emit) >= Duration::from_millis(50)
                    {
                        tables.last_receive_emit = now;
                        true
                    } else {
                        false
                    }
                };
                if should_emit {
                    self.emit(TransferEvent::Progress(progress));
                }
                if just_completed {
                    self.emit(TransferEvent::Complete(Completion {
                        transfer_id,
                        success: true,
                        error: None,
                        saved_path: saved_path.map(|p| p.to_string_lossy().to_string()),
                    }));
                }
            }
            Err(e) => {
                self.abort_incoming(&transfer_id);
                let _ = self.link.broadcast(Event::FileCancel {
                    transfer_id: transfer_id.clone(),
                });
                self.emit(TransferEvent::Complete(Completion::failed(
                    &transfer_id,
                    format!("write error: {e}"),
                )));
            }
        }
    }

    pub(crate) fn sweep_timeouts(&self) {
        let timed_out = timed_out_incoming(&mut self.lock_tables(), self.clock.now());
        for transfer_id in timed_out {
            let _ = self.link.broadcast(Event::FileCancel {
                transfer_id: transfer_id.clone(),
            });
            self.emit(TransferEvent::Complete(Completion::failed(
                &transfer_id,
                "transfer timed out: sender stopped responding",
            )));
        }
    }

    // ---- seams consumed by SendLoop

    pub(crate) fn next_chunk(
        &self,
        transfer_id: &str,
    ) -> Result<Option<(Chunk, TransferProgress, bool)>, String> {
        read_next_chunk(&mut self.lock_tables(), transfer_id, CHUNK_SIZE).map_err(|e| e.to_string())
    }

    pub(crate) fn progress_due(&self, transfer_id: &str, is_done: bool) -> bool {
        let mut tables = self.lock_tables();
        let Some(outgoing) = tables.outgoing.get_mut(transfer_id) else {
            return false;
        };
        let now = self.clock.now();
        if is_done || now.duration_since(outgoing.last_emit) >= Duration::from_millis(50) {
            outgoing.last_emit = now;
            return true;
        }
        false
    }

    pub(crate) fn complete_outgoing(&self, transfer_id: &str) {
        if self.cancel_entry(transfer_id) {
            self.emit(TransferEvent::Complete(Completion {
                transfer_id: transfer_id.to_string(),
                success: true,
                error: None,
                saved_path: None,
            }));
        }
    }

    pub(crate) fn emit_progress(&self, progress: TransferProgress) {
        self.emit(TransferEvent::Progress(progress));
    }

    pub(crate) fn emit_failure(&self, transfer_id: &str, error: String) {
        self.emit(TransferEvent::Complete(Completion::failed(
            transfer_id,
            error,
        )));
    }

    fn cancel_entry(&self, transfer_id: &str) -> bool {
        cancel_entry(&mut self.lock_tables(), transfer_id)
    }

    fn abort_incoming(&self, transfer_id: &str) {
        abort_incoming(&mut self.lock_tables(), transfer_id);
    }
}

impl Drop for TransferBook {
    fn drop(&mut self) {
        // Dropping the book aborts the receive worker (spec §C2 refinement).
        self.abort_receive_task();
    }
}

fn build_offer(
    ids: &dyn IdSource,
    sender_peer_id: &str,
    sender_name: &str,
    target_peer_id: Option<String>,
    paths: &[PathBuf],
) -> AnyResult<Manifest> {
    if paths.is_empty() {
        bail!("cannot create file transfer offer with empty path list");
    }
    let mut files = Vec::new();
    let mut total_size = 0u64;
    for path in paths {
        let metadata = std::fs::metadata(path)
            .with_context(|| format!("failed to read metadata for {}", path.display()))?;
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "unnamed_file".to_string());
        total_size += metadata.len();
        files.push(ManifestFile {
            id: ids.next_uuid(),
            name,
            size: metadata.len(),
        });
    }
    Ok(Manifest {
        transfer_id: ids.next_uuid(),
        sender_peer_id: sender_peer_id.to_string(),
        sender_name: sender_name.to_string(),
        target_peer_id,
        files,
        total_size,
    })
}

fn read_next_chunk(
    tables: &mut Tables,
    transfer_id: &str,
    chunk_size: usize,
) -> AnyResult<Option<(Chunk, TransferProgress, bool)>> {
    let outgoing = match tables.outgoing.get_mut(transfer_id) {
        Some(t) => t,
        None => return Ok(None),
    };
    if outgoing.file_index >= outgoing.source_paths.len() {
        return Ok(None);
    }
    if outgoing.handle.is_none() {
        let path = &outgoing.source_paths[outgoing.file_index];
        let file = File::open(path)
            .with_context(|| format!("failed to open file {} for reading", path.display()))?;
        outgoing.handle = Some(file);
    }
    let file = outgoing.handle.as_mut().expect("file handle initialized above");
    let file_meta = &outgoing.manifest.files[outgoing.file_index];
    file.seek(SeekFrom::Start(outgoing.offset))?;
    let mut buffer = vec![0u8; chunk_size];
    let bytes_read = file.read(&mut buffer)?;
    buffer.truncate(bytes_read);
    let offset = outgoing.offset;
    outgoing.offset += bytes_read as u64;
    outgoing.bytes_sent += bytes_read as u64;
    let is_last = outgoing.offset >= file_meta.size || bytes_read == 0;
    let payload = Chunk {
        transfer_id: transfer_id.to_string(),
        file_id: file_meta.id.clone(),
        offset,
        data: buffer,
        is_last,
    };
    if is_last {
        outgoing.handle = None;
        outgoing.file_index += 1;
        outgoing.offset = 0;
    }
    let is_transfer_done = outgoing.file_index >= outgoing.source_paths.len();
    let total = outgoing.manifest.total_size;
    let percent = percent_of(outgoing.bytes_sent, total);
    let progress = TransferProgress {
        transfer_id: transfer_id.to_string(),
        bytes_transferred: outgoing.bytes_sent,
        total_bytes: total,
        percent,
        is_outgoing: true,
    };
    Ok(Some((payload, progress, is_transfer_done)))
}

fn percent_of(bytes: u64, total: u64) -> f32 {
    if total > 0 {
        (bytes as f32 / total as f32).min(1.0)
    } else {
        1.0
    }
}

fn safe_name(name: &str, fallback: String) -> String {
    Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or(fallback)
}

fn saved_path_for(incoming: &IncomingWrite) -> Option<PathBuf> {
    if incoming.manifest.files.len() == 1 {
        let name = safe_name(&incoming.manifest.files[0].name, "file_0".to_string());
        Some(incoming.target_dir.join(name))
    } else {
        Some(incoming.target_dir.clone())
    }
}

fn write_chunk(
    tables: &mut Tables,
    chunk: &Chunk,
    now: Instant,
) -> AnyResult<(TransferProgress, bool, Option<PathBuf>)> {
    let incoming = tables
        .incoming
        .get_mut(&chunk.transfer_id)
        .ok_or_else(|| anyhow::anyhow!("unknown incoming transfer {}", chunk.transfer_id))?;
    incoming.last_activity = now;

    if incoming.file_index >= incoming.manifest.files.len() {
        let total = incoming.manifest.total_size;
        let saved_path = saved_path_for(incoming);
        return Ok((
            TransferProgress {
                transfer_id: chunk.transfer_id.clone(),
                bytes_transferred: total,
                total_bytes: total,
                percent: 1.0,
                is_outgoing: false,
            },
            false,
            saved_path,
        ));
    }

    let file_meta = &incoming.manifest.files[incoming.file_index];
    if file_meta.id != chunk.file_id {
        bail!(
            "chunk file id {} does not match expected {}",
            chunk.file_id,
            file_meta.id
        );
    }
    if incoming.handle.is_none() {
        let name = safe_name(&file_meta.name, format!("file_{}", incoming.file_index));
        let dest_path = incoming.target_dir.join(name);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(chunk.offset == 0)
            .open(&dest_path)
            .with_context(|| format!("failed to open destination file {}", dest_path.display()))?;
        incoming.handle = Some(file);
    }
    let file = incoming.handle.as_mut().expect("file handle initialized above");
    file.seek(SeekFrom::Start(chunk.offset))?;
    file.write_all(&chunk.data)?;
    incoming.bytes_received += chunk.data.len() as u64;
    if chunk.is_last {
        file.flush()?;
        incoming.handle = None;
        incoming.file_index += 1;
    }
    let is_complete = incoming.file_index >= incoming.manifest.files.len();
    let just_completed = if is_complete && !incoming.completed {
        incoming.completed = true;
        true
    } else {
        false
    };
    let total = incoming.manifest.total_size;
    let percent = percent_of(incoming.bytes_received, total);
    let saved_path = if is_complete {
        saved_path_for(incoming)
    } else {
        None
    };
    Ok((
        TransferProgress {
            transfer_id: chunk.transfer_id.clone(),
            bytes_transferred: incoming.bytes_received,
            total_bytes: total,
            percent,
            is_outgoing: false,
        },
        just_completed,
        saved_path,
    ))
}

fn abort_incoming(tables: &mut Tables, transfer_id: &str) -> Option<PathBuf> {
    let mut incoming = tables.incoming.remove(transfer_id)?;
    if incoming.completed {
        return None;
    }
    incoming.handle = None;
    let mut last_path = None;
    for (idx, file_meta) in incoming.manifest.files.iter().enumerate() {
        if idx <= incoming.file_index {
            let name = safe_name(&file_meta.name, format!("file_{idx}"));
            let partial_path = incoming.target_dir.join(name);
            let _ = std::fs::remove_file(&partial_path);
            last_path = Some(partial_path);
        }
    }
    last_path
}

fn abort_for_peer(tables: &mut Tables, peer_id: Option<&str>) -> Vec<(String, bool)> {
    let mut aborted = Vec::new();
    let incoming_ids: Vec<String> = tables
        .incoming
        .iter()
        .filter(|(_, inc)| {
            !inc.completed
                && match peer_id {
                    Some(id) => inc.manifest.sender_peer_id == id,
                    None => true,
                }
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in incoming_ids {
        abort_incoming(tables, &id);
        aborted.push((id, true));
    }
    let outgoing_ids: Vec<String> = tables
        .outgoing
        .iter()
        .filter(|(_, out)| match peer_id {
            Some(id) => out.target_peer_id.as_deref() == Some(id),
            None => true,
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in outgoing_ids {
        tables.outgoing.remove(&id);
        aborted.push((id, false));
    }
    let offer_ids: Vec<String> = tables
        .pending_offers
        .iter()
        .filter(|(_, off)| match peer_id {
            Some(id) => off.sender_peer_id == id,
            None => true,
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in offer_ids {
        tables.pending_offers.remove(&id);
        aborted.push((id, true));
    }
    aborted
}

fn timed_out_incoming(tables: &mut Tables, now: Instant) -> Vec<String> {
    let timed_out: Vec<String> = tables
        .incoming
        .iter()
        .filter(|(_, inc)| !inc.completed && now.duration_since(inc.last_activity) >= Duration::from_secs(10))
        .map(|(id, _)| id.clone())
        .collect();
    for id in &timed_out {
        abort_incoming(tables, id);
    }
    timed_out
}

fn cancel_entry(tables: &mut Tables, transfer_id: &str) -> bool {
    let o = tables.outgoing.remove(transfer_id).is_some();
    let i = tables.incoming.contains_key(transfer_id);
    if i {
        abort_incoming(tables, transfer_id);
    }
    let p = tables.pending_offers.remove(transfer_id).is_some();
    o || i || p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::transfer::link::NetworkLink;
    use crate::core::platform::traits::NetworkState;
    use std::net::SocketAddr;

    struct NullNetwork;
    impl NetworkState for NullNetwork {
        fn broadcast_packet(&self, _events: Vec<Event>) -> AnyResult<()> {
            Ok(())
        }
        fn active_target(&self) -> Option<SocketAddr> {
            None
        }
        fn has_any_peer(&self) -> bool {
            true
        }
    }

    fn test_book() -> Arc<TransferBook> {
        let (chunk_tx, _chunk_rx) = tokio::sync::mpsc::unbounded_channel();
        let link: Arc<dyn SessionLink> = Arc::new(NetworkLink::new(Arc::new(NullNetwork)));
        TransferBook::new(
            link,
            Arc::new(super::super::link::SystemClock),
            Arc::new(super::super::link::UuidIds),
            chunk_tx,
        )
    }

    #[test]
    fn transfer_book_round_trip() {
        let temp_dir = std::env::temp_dir().join(format!("zerog_book_test_{}", uuid::Uuid::new_v4()));
        create_dir_all(&temp_dir).unwrap();
        let src_file = temp_dir.join("source.txt");
        {
            let mut f = File::create(&src_file).unwrap();
            f.write_all(b"Hello ZeroG File Transfer!").unwrap();
        }
        let sender = test_book();
        let manifest = sender
            .start_as("sender_1", "Host", None, vec![src_file.clone()])
            .unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].name, "source.txt");
        assert_eq!(manifest.total_size, 26);

        let receiver = test_book();
        assert!(receiver.on_offer(manifest.clone()));
        assert!(!receiver.on_offer(manifest.clone()));
        let dest_dir = temp_dir.join("dest");
        receiver.accept(&manifest.transfer_id, dest_dir.clone()).unwrap();

        // Drive the sender record with 8-byte chunks like the old engine test.
        let mut sender_tables = sender.lock_tables();
        let mut chunks = Vec::new();
        while let Some((chunk, _p, _d)) =
            read_next_chunk(&mut sender_tables, &manifest.transfer_id, 8).unwrap()
        {
            chunks.push(chunk);
        }
        drop(sender_tables);
        assert_eq!(chunks.len(), 4);
        for chunk in &chunks {
            receiver.receive_chunk(chunk.clone());
        }
        let content = std::fs::read_to_string(dest_dir.join("source.txt")).unwrap();
        assert_eq!(content, "Hello ZeroG File Transfer!");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
