use crate::core::config;
use crate::quic::resolve_certificate_locations;
use std::path::PathBuf;

/// A peer id in canonical form (trimmed, ASCII-lowercased).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerId(pub String);

pub fn canonical_peer_id(raw: &str) -> PeerId {
    PeerId(crate::core::peer_state::canonical_peer_id(raw))
}

/// Two ids are the same peer when their canonical forms agree.
pub fn same_peer_id(left: &PeerId, right: &PeerId) -> bool {
    canonical_peer_id(&left.0) == canonical_peer_id(&right.0)
}

/// The name shown for this installation: the hostname when readable and
/// non-blank, otherwise the peer id.
pub fn shown_name_for(hostname: Option<&str>, peer_id: &PeerId) -> String {
    hostname
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| peer_id.0.clone())
}

#[derive(Debug, Clone)]
pub(super) struct LocalIdentity {
    pub(super) peer_id: String,
    pub(super) name: String,
}

impl LocalIdentity {
    pub(super) fn load() -> Self {
        let peer_id = config::load_or_create_peer_id().unwrap_or_else(|_| {
            tracing::warn!("failed to load peer id, generating temporary one");
            uuid::Uuid::new_v4().to_string()
        });

        let hostname = hostname::get()
            .ok()
            .and_then(|hostname| hostname.into_string().ok());
        let name = shown_name_for(
            hostname.as_deref(),
            &canonical_peer_id(&peer_id),
        );

        Self { peer_id, name }
    }

    pub(super) fn peer_ref(&self) -> crate::core::api::PeerRefSnapshot {
        crate::core::api::PeerRefSnapshot {
            peer_id: self.peer_id.clone(),
            name: self.name.clone(),
            platform: Some(std::env::consts::OS.to_string()),
        }
    }

    pub(super) fn discovery_hostname(&self) -> String {
        hostname::get()
            .ok()
            .and_then(|hostname| hostname.into_string().ok())
            .filter(|hostname| !hostname.trim().is_empty())
            .unwrap_or_else(|| format!("zerog-{}", std::process::id()))
    }
}

pub(super) fn cert_path() -> PathBuf {
    resolve_certificate_locations().cert_dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_name_prefers_a_nonblank_hostname() {
        assert_eq!(
            shown_name_for(Some("my-laptop"), &PeerId("abc-123".to_string())),
            "my-laptop"
        );
    }

    #[test]
    fn shown_name_falls_back_to_the_peer_id() {
        let peer_id = PeerId("abc-123".to_string());
        assert_eq!(shown_name_for(None, &peer_id), "abc-123");
        assert_eq!(shown_name_for(Some("  "), &peer_id), "abc-123");
    }

    #[test]
    fn peer_id_canonicalisation_trims_and_lowercases() {
        assert_eq!(canonical_peer_id("  AbC-123 ").0, "abc-123");
        assert!(same_peer_id(
            &canonical_peer_id("ABC"),
            &PeerId("abc".to_string())
        ));
        assert!(!same_peer_id(
            &canonical_peer_id("abc"),
            &PeerId("abd".to_string())
        ));
    }
}
