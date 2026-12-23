use crate::core::api::ConfigSnapshot;
use crate::core::config;
use crate::core::error::{CoreError, CoreResult};
use crate::core::events::LayoutUpdateEvent;
use crate::core::layout::PeerEdgeChoice;
use crate::core::platform::types::PeerEdge;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(super) struct ConfigStore {
    snapshot: Arc<Mutex<ConfigSnapshot>>,
}

impl Default for ConfigStore {
    fn default() -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(ConfigSnapshot::default())),
        }
    }
}

impl ConfigStore {
    pub(super) fn load() -> Self {
        let snapshot = match config::load_or_default() {
            Ok(config) => ConfigSnapshot::from(config),
            Err(error) => {
                tracing::error!(error = ?error, "failed to load config; using defaults without overwriting the file");
                ConfigSnapshot::default()
            }
        };
        Self {
            snapshot: Arc::new(Mutex::new(snapshot)),
        }
    }

    pub(super) fn snapshot(&self) -> ConfigSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(super) fn replace(&self, snapshot: ConfigSnapshot) {
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    pub(super) fn replace_user_settings(&self, mut next: ConfigSnapshot) -> ConfigSnapshot {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        next.paired_peers = snapshot.paired_peers.clone();
        next.manual_disconnect_peers = snapshot.manual_disconnect_peers.clone();
        *snapshot = next.clone();
        next
    }

    fn update(
        &self,
        apply: impl FnOnce(&mut ConfigSnapshot),
    ) -> CoreResult<ConfigSnapshot> {
        let (snapshot, changed) = {
            let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            let paired = snapshot.paired_peers.clone();
            let paused = snapshot.manual_disconnect_peers.clone();
            apply(&mut snapshot);
            let changed =
                snapshot.paired_peers != paired || snapshot.manual_disconnect_peers != paused;
            (snapshot.clone(), changed)
        };
        if changed {
            self.persist()?;
        }
        Ok(snapshot)
    }

    pub(super) fn persist(&self) -> CoreResult<()> {
        let snapshot = self.snapshot();
        let app_config = config::AppConfig::from(&snapshot);
        config::save(&app_config).map_err(|e| CoreError::Config(e.to_string()))?;
        Ok(())
    }

    pub(super) fn pair_peer(&self, peer_id: &str) -> CoreResult<ConfigSnapshot> {
        self.update(|snapshot| {
            snapshot.pair_peer(peer_id);
            snapshot.resume_peer(peer_id);
        })
    }

    pub(super) fn unpair_peer(&self, peer_id: &str) -> CoreResult<ConfigSnapshot> {
        self.update(|snapshot| snapshot.unpair_peer(peer_id))
    }

    pub(super) fn pause_peer(&self, peer_id: &str) -> CoreResult<ConfigSnapshot> {
        self.update(|snapshot| snapshot.pause_peer(peer_id))
    }

    pub(super) fn resume_peer(&self, peer_id: &str) -> CoreResult<ConfigSnapshot> {
        self.update(|snapshot| snapshot.resume_peer(peer_id))
    }

    pub(super) fn apply_layout_update(
        &self,
        update: LayoutUpdateEvent,
    ) -> CoreResult<Option<ConfigSnapshot>> {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let Some(placements) = update.merged_onto(&snapshot.placements) else {
            return Ok(None);
        };

        snapshot.placements = placements;
        drop(snapshot);
        self.persist()?;
        Ok(Some(self.snapshot()))
    }
}

pub(super) fn primary_peer_edge(config: &ConfigSnapshot) -> PeerEdge {
    let is_set = |peer: &Option<String>| peer.as_deref().is_some_and(|id| !id.trim().is_empty());
    if is_set(&config.left) {
        PeerEdge::Left
    } else if is_set(&config.right) {
        PeerEdge::Right
    } else if is_set(&config.top) {
        PeerEdge::Top
    } else if is_set(&config.bottom) {
        PeerEdge::Bottom
    } else {
        PeerEdgeChoice::bootstrap_edges(config)
            .first()
            .map(|choice| choice.edge)
            .unwrap_or(PeerEdge::Right)
    }
}

#[cfg(test)]
mod tests {
    use super::ConfigStore;
    use crate::core::api::ConfigSnapshot;
    use crate::platform::shared::test_support::with_temp_home;

    #[test]
    #[serial_test::serial]
    fn saving_settings_keeps_pairings_made_since_the_settings_were_loaded() {
        with_temp_home(|| {
            let store = ConfigStore::load();
            let stale_settings = store.snapshot();
            store.pair_peer("peer-a").unwrap();
            let saved = store.replace_user_settings(ConfigSnapshot {
                share_clipboard: !stale_settings.share_clipboard,
                ..stale_settings
            });
            assert!(saved.is_peer_paired("peer-a"));
            assert!(store.snapshot().is_peer_paired("peer-a"));
        });
    }
}
