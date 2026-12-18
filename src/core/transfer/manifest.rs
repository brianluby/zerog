use serde::{Deserialize, Serialize};

// Field order in Manifest/ManifestFile/Chunk is the bincode wire contract
// (spec §B2, PROTOCOL_VERSION = 14). Renames only; never reorder or rename fields.

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub id: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub transfer_id: String,
    pub sender_peer_id: String,
    pub sender_name: String,
    pub target_peer_id: Option<String>,
    pub files: Vec<ManifestFile>,
    pub total_size: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransferProgress {
    pub transfer_id: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub percent: f32,
    pub is_outgoing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub transfer_id: String,
    pub file_id: String,
    pub offset: u64,
    pub data: Vec<u8>,
    pub is_last: bool,
}

// GUI-event only (spec §B2): never a wire event. Serde field names are the
// `file-transfer-complete` payload the GUI parses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub transfer_id: String,
    pub success: bool,
    pub error: Option<String>,
    pub saved_path: Option<String>,
}

impl Completion {
    pub fn failed(transfer_id: &str, error: impl Into<String>) -> Self {
        Self {
            transfer_id: transfer_id.to_string(),
            success: false,
            error: Some(error.into()),
            saved_path: None,
        }
    }
}

// Old names, kept for out-of-scope callers (session/packet-handler files).
// Removal condition: spec SG1 migration in docs/file-transfer-refactor.md.
pub type FileManifest = Manifest;
pub type FileItem = ManifestFile;
pub type FileChunkPayload = Chunk;
