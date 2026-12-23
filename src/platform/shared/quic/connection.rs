use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

const MAX_DATAGRAM_SIZE: usize = 1200;

/// Upper bound for a control-stream frame. Control frames carry reliable
/// application packets (including clipboard text), so this is generous, but it
/// must be finite: the sender controls the length prefix and the reader would
/// otherwise allocate it eagerly. 16 MiB is far above any realistic packet.
const MAX_CONTROL_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

fn validate_control_message_len(len: usize) -> anyhow::Result<()> {
    if len > MAX_CONTROL_MESSAGE_SIZE {
        anyhow::bail!(
            "control message length {} exceeds maximum {}",
            len,
            MAX_CONTROL_MESSAGE_SIZE
        );
    }
    Ok(())
}

const CONTROL_SEND_TIMEOUT: Duration = Duration::from_millis(250);
const CONTROL_SEND_BLOCKING_TIMEOUT: Duration = Duration::from_millis(500);
const CONTROL_MIN_BYTES_PER_SEC: u64 = 1024 * 1024;

fn control_write_timeout(len: usize) -> Duration {
    CONTROL_SEND_TIMEOUT + Duration::from_millis(len as u64 * 1000 / CONTROL_MIN_BYTES_PER_SEC)
}

pub async fn write_control_stream(
    mut stream: quinn::SendStream,
    data: Vec<u8>,
) -> anyhow::Result<()> {
    let timeout = control_write_timeout(data.len());
    let len = (data.len() as u32).to_le_bytes();
    let mut frame = Vec::with_capacity(4 + data.len());
    frame.extend_from_slice(&len);
    frame.extend_from_slice(&data);

    let write = async move {
        tokio::io::AsyncWriteExt::write_all(&mut stream, &frame)
            .await
            .map_err(|e| anyhow::anyhow!("failed to write control data: {}", e))?;
        stream
            .finish()
            .map_err(|e| anyhow::anyhow!("failed to finish control stream: {}", e))
    };
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| anyhow::anyhow!("control write timed out after {:?}", timeout))?
}

pub struct TrackedConnection {
    conn: quinn::Connection,
    peer_id: Arc<std::sync::OnceLock<String>>,
    addr: SocketAddr,
    control_send_lock: Arc<Mutex<()>>,
    closed: Arc<AtomicBool>,
    readers_spawned: Arc<AtomicBool>,
}

impl TrackedConnection {
    pub fn new(conn: quinn::Connection) -> Self {
        let addr = conn.remote_address();
        Self {
            conn,
            peer_id: Arc::new(std::sync::OnceLock::new()),
            addr,
            control_send_lock: Arc::new(Mutex::new(())),
            closed: Arc::new(AtomicBool::new(false)),
            readers_spawned: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Readers start at most once per connection. The endpoint owns the
    /// inbound channel, so it performs the spawn when this returns `true`
    /// for the first time.
    pub fn mark_readers_started(&self) -> bool {
        self.readers_spawned.swap(true, Ordering::SeqCst)
    }

    pub fn peer_id(&self) -> String {
        self.peer_id.get().cloned().unwrap_or_default()
    }

    /// Write-once identification: an empty id is an error, a different id is
    /// an error, and re-assigning the same id is a no-op success.
    pub fn identify(&self, peer_id: &str) -> anyhow::Result<()> {
        if peer_id.is_empty() {
            anyhow::bail!("cannot identify connection with an empty peer_id");
        }
        if let Some(existing) = self.peer_id.get() {
            if existing == peer_id {
                return Ok(());
            }
            anyhow::bail!(
                "connection at {} is already identified as {}",
                self.addr,
                existing
            );
        }
        match self.peer_id.set(peer_id.to_string()) {
            Ok(()) => Ok(()),
            Err(_) if self.peer_id.get().is_some_and(|existing| existing == peer_id) => Ok(()),
            Err(_) => anyhow::bail!(
                "connection at {} is already identified as {}",
                self.addr,
                self.peer_id()
            ),
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn connection(&self) -> &quinn::Connection {
        &self.conn
    }

    /// Returns the end-entity certificate presented by the remote during the
    /// QUIC/TLS handshake. This is the only certificate that may be trusted for
    /// peer identity, since the remote proved possession of its private key.
    pub fn presented_certificate_der(&self) -> Option<Vec<u8>> {
        let identity = self.conn.peer_identity()?;
        let certificates = identity
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .ok()?;
        certificates.first().map(|cert| cert.as_ref().to_vec())
    }

    pub fn send_datagram(&self, data: Vec<u8>) -> anyhow::Result<()> {
        if data.len() > MAX_DATAGRAM_SIZE {
            anyhow::bail!(
                "datagram exceeds MTU: {} > {}",
                data.len(),
                MAX_DATAGRAM_SIZE
            );
        }
        self.conn
            .send_datagram(bytes::Bytes::from(data))
            .map_err(|e| anyhow::anyhow!("failed to send datagram: {}", e))?;
        Ok(())
    }

    pub async fn recv_datagram(&self) -> anyhow::Result<Vec<u8>> {
        let data = self
            .conn
            .read_datagram()
            .await
            .map_err(|e| anyhow::anyhow!("failed to receive datagram: {}", e))?;
        Ok(data.to_vec())
    }

    pub async fn try_recv_datagram(&self) -> anyhow::Result<Vec<u8>> {
        tokio::select! {
            result = self.conn.read_datagram() => result
                .map(|data| data.to_vec())
                .map_err(|e| anyhow::anyhow!("failed to receive datagram: {}", e)),
            _ = tokio::task::yield_now() => Err(anyhow::anyhow!("would block")),
        }
    }

    pub async fn send_control(&self, data: Vec<u8>) -> anyhow::Result<()> {
        let stream = self.open_control_stream(data.len()).await?;
        write_control_stream(stream, data).await
    }

    pub async fn open_control_stream(&self, len: usize) -> anyhow::Result<quinn::SendStream> {
        validate_control_message_len(len)?;
        let open = async {
            let _send_guard = self.control_send_lock.lock().await;
            self.conn
                .open_uni()
                .await
                .map_err(|e| anyhow::anyhow!("failed to open control stream: {}", e))
        };
        tokio::time::timeout(CONTROL_SEND_TIMEOUT, open)
            .await
            .map_err(|_| anyhow::anyhow!("control send timed out after {:?}", CONTROL_SEND_TIMEOUT))?
    }

    pub fn send_control_blocking(self: &Arc<Self>, data: Vec<u8>) -> anyhow::Result<()> {
        let connection = Arc::clone(self);
        let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
        crate::platform::shared::tokio_runtime::global_runtime_handle().spawn(async move {
            let result = connection.send_control(data).await;
            tokio::task::yield_now().await;
            let _ = result_tx.send(result);
        });
        result_rx
            .recv_timeout(CONTROL_SEND_BLOCKING_TIMEOUT)
            .map_err(|e| anyhow::anyhow!("control send task failed or timed out: {}", e))?
    }

    pub async fn recv_control(&self) -> anyhow::Result<Vec<u8>> {
        let mut stream = self
            .conn
            .accept_uni()
            .await
            .map_err(|e| anyhow::anyhow!("failed to accept control stream: {}", e))?;
        read_control_message(&mut stream).await
    }

    pub async fn try_recv_control(&self) -> anyhow::Result<Vec<u8>> {
        let mut stream = tokio::select! {
            result = self.conn.accept_uni() => result
                .map_err(|e| anyhow::anyhow!("failed to accept control stream: {}", e))?,
            _ = tokio::task::yield_now() => {
                return Err(anyhow::anyhow!("would block"));
            }
        };
        read_control_message(&mut stream).await
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed) || self.conn.close_reason().is_some()
    }

    pub(crate) fn closed_with_reason(&self, expected: &[u8]) -> bool {
        matches!(
            self.conn.close_reason(),
            Some(quinn::ConnectionError::ApplicationClosed(close)) if close.reason == expected
        )
    }

    pub fn close(&self, reason: &[u8]) {
        if !self.closed.swap(true, Ordering::Relaxed) {
            self.conn.close(0u32.into(), reason);
        }
    }

    pub fn stats(&self) -> quinn::ConnectionStats {
        self.conn.stats()
    }
}

async fn read_control_message(stream: &mut quinn::RecvStream) -> anyhow::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    tokio::io::AsyncReadExt::read_exact(stream, &mut len_buf)
        .await
        .map_err(|e| anyhow::anyhow!("failed to read length prefix: {}", e))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    validate_control_message_len(len)?;

    let mut data = vec![0u8; len];
    tokio::io::AsyncReadExt::read_exact(stream, &mut data)
        .await
        .map_err(|e| anyhow::anyhow!("failed to read control data: {}", e))?;

    Ok(data)
}

impl std::fmt::Debug for TrackedConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackedConnection")
            .field("peer_id", &self.peer_id())
            .field("addr", &self.addr)
            .field("closed", &self.is_closed())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_length_validation_rejects_oversized_prefixes() {
        assert!(validate_control_message_len(0).is_ok());
        assert!(validate_control_message_len(MAX_CONTROL_MESSAGE_SIZE).is_ok());
        assert!(validate_control_message_len(MAX_CONTROL_MESSAGE_SIZE + 1).is_err());
        // A hostile u32 length must be rejected before any allocation happens.
        assert!(validate_control_message_len(u32::MAX as usize).is_err());
    }

    #[test]
    fn control_write_timeout_grows_with_message_size() {
        assert_eq!(control_write_timeout(0), CONTROL_SEND_TIMEOUT);
        assert_eq!(
            control_write_timeout(MAX_CONTROL_MESSAGE_SIZE),
            CONTROL_SEND_TIMEOUT + Duration::from_secs(16)
        );
    }
}
