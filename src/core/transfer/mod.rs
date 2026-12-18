pub mod book;
pub mod link;
pub mod loops;
pub mod manifest;
pub mod sync;

pub use book::{CHUNK_SIZE, DEFAULT_CHUNK_SIZE, IncomingWrite, OutgoingSend, TransferBook, TransferEvent};
pub use link::{ChunkQueueRx, ChunkQueueTx, Clock, IdSource, ManualClock, NetworkLink, SessionLink, SystemClock, UuidIds, WireEvent};
pub use loops::{ReceiveLoop, SendLoop};
pub use manifest::{Chunk, Completion, FileChunkPayload, FileItem, FileManifest, Manifest, ManifestFile, TransferProgress};
pub use sync::TransferSync;

// §C4 DownloadFolder leaf: default download dir + "mouse-thing", falling
// back to the OS temp dir + "mouse-thing".
pub struct DownloadFolder;

impl DownloadFolder {
    pub fn resolve() -> std::path::PathBuf {
        default_download_dir()
    }
}

pub fn default_download_dir() -> std::path::PathBuf {
    dirs::download_dir()
        .unwrap_or_else(std::env::temp_dir)
        // Legacy directory name kept so existing downloads stay in place.
        .join("mouse-thing")
}
