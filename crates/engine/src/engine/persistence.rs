use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use meow_sound_hal::GroupOwnerLock;
use meow_sound_hal::group::GroupOwnerAcquire;
use tracing::{error, warn};

use crate::config::MeowSoundConfig;

use super::EngineRunner;
use super::hal::AudioHal;

/// Config ownership resolved before the config is loaded.
pub(super) struct ConfigOwnership {
    pub(super) lock: Option<GroupOwnerLock>,
    /// Set when another live MeowSound instance owns the config.
    pub(super) writes_blocked: bool,
}

pub(super) fn owner_lock_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("groups.lock")
}

/// How often a launch re-checks the owner lock while waiting for a quitting peer to release it.
const CLAIM_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Config ownership claimed by a launch before its engine starts, held until the engine takes it
/// so two overlapping launches can never both act as the primary instance.
pub struct InstanceClaim {
    pub(super) config_path: PathBuf,
    pub(super) ownership: ConfigOwnership,
}

impl std::fmt::Debug for InstanceClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceClaim")
            .field("config_path", &self.config_path)
            .finish_non_exhaustive()
    }
}

impl InstanceClaim {
    /// Claims `config_path`'s owner lock. When a live peer holds it, calls `on_peer` once and
    /// keeps polling for up to `wait` in case that peer is quitting; `None` if it never frees.
    pub(super) fn acquire(
        config_path: PathBuf,
        wait: Duration,
        on_peer: impl FnOnce(),
    ) -> Option<Self> {
        let lock_path = owner_lock_path(&config_path);
        let mut on_peer = Some(on_peer);
        let deadline = Instant::now() + wait;
        loop {
            match GroupOwnerLock::try_acquire(&lock_path) {
                GroupOwnerAcquire::HeldByPeer => {}
                acquired => {
                    return Some(Self {
                        config_path,
                        ownership: ConfigOwnership::from_acquire(acquired),
                    });
                }
            }
            if let Some(on_peer) = on_peer.take() {
                on_peer();
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            std::thread::sleep(CLAIM_POLL_INTERVAL.min(deadline - now));
        }
    }
}

impl ConfigOwnership {
    pub(super) fn acquire(config_path: &Path) -> Self {
        Self::from_acquire(GroupOwnerLock::try_acquire(&owner_lock_path(config_path)))
    }

    fn from_acquire(acquired: GroupOwnerAcquire) -> Self {
        match acquired {
            GroupOwnerAcquire::Acquired(lock) => Self {
                lock: Some(lock),
                writes_blocked: false,
            },
            GroupOwnerAcquire::HeldByPeer => {
                warn!(
                    "Another MeowSound instance owns the config; config changes will not be saved"
                );
                Self {
                    lock: None,
                    writes_blocked: true,
                }
            }
            GroupOwnerAcquire::Io(err) => {
                warn!(error = %err, "Config ownership is unknown; continuing to save config changes");
                Self {
                    lock: None,
                    writes_blocked: false,
                }
            }
        }
    }

    /// Loads the config; blocks config writes for the session when the owned load could not
    /// preserve an unusable or newer on-disk file.
    pub(super) fn load_config(&mut self, config_path: &Path) -> MeowSoundConfig {
        if self.writes_blocked {
            return MeowSoundConfig::load_from(config_path);
        }
        let loaded = MeowSoundConfig::load_owned(config_path);
        if !loaded.preserved {
            error!(
                path = %config_path.display(),
                "Could not back up the existing config; config changes will not be saved this session"
            );
            self.writes_blocked = true;
        }
        loaded.config
    }
}

impl<H: AudioHal> EngineRunner<H> {
    pub(super) fn mark_config_dirty(&mut self) {
        if self.config_dirty_since.is_none() {
            self.config_dirty_since = Some(Instant::now());
        }
    }

    pub(super) fn flush_config(&mut self) {
        if self.config_dirty_since.is_some() {
            self.save_config_now();
        }
    }

    pub(super) fn save_config_now(&mut self) {
        if self.config_writes_blocked {
            self.config_dirty_since = None;
            return;
        }
        if let Err(err) = self.config.save_to(&self.config_path) {
            warn!(path = %self.config_path.display(), error = %err, "Failed to persist config; will retry");
            // Keep dirty state armed for bounded retry instead of dropping the pending change.
            self.config_dirty_since = Some(Instant::now() + Duration::from_secs(2));
        } else {
            self.config_dirty_since = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::engine::tests::engine_scratch_dir;

    #[test]
    fn ownership_is_resolved_before_load_and_only_the_owner_backs_up_bad_config() {
        let dir = engine_scratch_dir("ownership");
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "volume = = 1\n").unwrap();
        let backups = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".corrupt-")
                })
                .count()
        };

        let GroupOwnerAcquire::Acquired(peer) =
            GroupOwnerLock::try_acquire(&config_path.with_extension("groups.lock"))
        else {
            panic!("peer lock must be acquired");
        };
        let mut secondary = ConfigOwnership::acquire(&config_path);
        assert!(secondary.writes_blocked && secondary.lock.is_none());
        assert_eq!(
            secondary.load_config(&config_path),
            MeowSoundConfig::default()
        );
        assert_eq!(backups(&dir), 0);
        drop(secondary);
        drop(peer);

        let mut owner = ConfigOwnership::acquire(&config_path);
        assert!(!owner.writes_blocked && owner.lock.is_some());
        assert_eq!(owner.load_config(&config_path), MeowSoundConfig::default());
        assert!(!owner.writes_blocked);
        assert_eq!(backups(&dir), 1);
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "volume = = 1\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instance_claim_holds_the_owner_lock_until_handed_to_the_engine() {
        let dir = engine_scratch_dir("claim");
        let config_path = dir.join("config.toml");
        let mut peer_calls = 0;
        let claim = InstanceClaim::acquire(config_path.clone(), Duration::ZERO, || {
            peer_calls += 1;
        })
        .expect("free lock must be claimed");
        assert!(claim.ownership.lock.is_some() && !claim.ownership.writes_blocked);
        assert_eq!(peer_calls, 0);
        // A launch overlapping the claimed-but-not-yet-started engine is refused and hands off.
        assert!(
            InstanceClaim::acquire(config_path.clone(), Duration::ZERO, || peer_calls += 1)
                .is_none()
        );
        assert_eq!(peer_calls, 1);
        drop(claim);
        assert!(InstanceClaim::acquire(config_path, Duration::ZERO, || peer_calls += 1).is_some());
        assert_eq!(peer_calls, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instance_claim_waits_for_a_quitting_peer_to_release_the_lock() {
        let dir = engine_scratch_dir("claim-wait");
        let config_path = dir.join("config.toml");
        let GroupOwnerAcquire::Acquired(peer) =
            GroupOwnerLock::try_acquire(&owner_lock_path(&config_path))
        else {
            panic!("peer lock must be acquired");
        };
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(peer);
        });
        let mut peer_calls = 0;
        let claim = InstanceClaim::acquire(config_path, Duration::from_secs(5), || {
            peer_calls += 1;
        });
        releaser.join().unwrap();
        assert_eq!(peer_calls, 1);
        assert!(
            claim
                .expect("lock freed by the peer")
                .ownership
                .lock
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_blocks_config_writes_when_the_bad_config_cannot_be_backed_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = engine_scratch_dir("unpreserved");
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "volume = = 1\n").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut owner = ConfigOwnership {
            lock: None,
            writes_blocked: false,
        };
        let loaded = owner.load_config(&config_path);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(loaded, MeowSoundConfig::default());
        assert!(owner.writes_blocked);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
