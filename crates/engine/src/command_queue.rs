//! Non-blocking UI → engine command queue.
//!
//! Every command carries a sequence number. When the bounded channel is full, latest-value
//! setters (sliders, meter polls, config flushes) are coalesced per target into an overflow map
//! instead of being dropped; the engine replays them in sequence order relative to channel
//! commands, so the final value always lands and is never applied out of order. Updates are only
//! coalesced within one epoch (the span between two non-coalescable channel commands), so a
//! queued command always observes every update accepted before it.

use crossbeam_channel::{Receiver, Sender, TrySendError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use tracing::warn;

use crate::engine::EngineCommand;

pub(crate) type QueuedCommand = (u64, EngineCommand);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CoalesceKey {
    AppVolume(String),
    AppBalance(String),
    AppDenoiseStrength(String),
    DeviceVolume(String, bool),
    AlertVolume,
    DeviceEqBand(String, usize),
    AppEqBand(String, usize),
    AppAuParam(String, u64, u32),
    FlushConfig,
    PollMeters,
}

fn is_coalescable(cmd: &EngineCommand) -> bool {
    matches!(
        cmd,
        EngineCommand::SetAppVolume { .. }
            | EngineCommand::SetAppBalance { .. }
            | EngineCommand::SetAppDenoiseStrength { .. }
            | EngineCommand::SetDeviceVolume { .. }
            | EngineCommand::SetAlertVolume(_)
            | EngineCommand::SetDeviceEqBand { .. }
            | EngineCommand::SetAppEqBand { .. }
            | EngineCommand::SetAppAuEffectParam { .. }
            | EngineCommand::FlushConfig
            | EngineCommand::PollMeters
    )
}

fn coalesce_key(cmd: &EngineCommand) -> Option<CoalesceKey> {
    Some(match cmd {
        EngineCommand::SetAppVolume { app_key, .. } => CoalesceKey::AppVolume(app_key.clone()),
        EngineCommand::SetAppBalance { app_key, .. } => CoalesceKey::AppBalance(app_key.clone()),
        EngineCommand::SetAppDenoiseStrength { app_key, .. } => {
            CoalesceKey::AppDenoiseStrength(app_key.clone())
        }
        EngineCommand::SetDeviceVolume { uid, is_input, .. } => {
            CoalesceKey::DeviceVolume(uid.clone(), *is_input)
        }
        EngineCommand::SetAlertVolume(_) => CoalesceKey::AlertVolume,
        EngineCommand::SetDeviceEqBand { uid, band, .. } => {
            CoalesceKey::DeviceEqBand(uid.clone(), *band)
        }
        EngineCommand::SetAppEqBand { app_key, band, .. } => {
            CoalesceKey::AppEqBand(app_key.clone(), *band)
        }
        EngineCommand::SetAppAuEffectParam {
            app_key,
            instance_id,
            param_id,
            ..
        } => CoalesceKey::AppAuParam(app_key.clone(), *instance_id, *param_id),
        EngineCommand::FlushConfig => CoalesceKey::FlushConfig,
        EngineCommand::PollMeters => CoalesceKey::PollMeters,
        _ => return None,
    })
}

#[derive(Debug, Default)]
struct Overflow {
    /// Advances whenever a non-coalescable command enters the channel.
    epoch: u64,
    pending: HashMap<(u64, CoalesceKey), QueuedCommand>,
}

#[derive(Debug)]
pub(crate) struct CommandQueue {
    tx: Sender<QueuedCommand>,
    next_seq: AtomicU64,
    overflow: Mutex<Overflow>,
}

impl CommandQueue {
    pub fn new(tx: Sender<QueuedCommand>) -> Self {
        Self {
            tx,
            next_seq: AtomicU64::new(0),
            overflow: Mutex::new(Overflow::default()),
        }
    }

    fn seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Never blocks. Latest-value setters always succeed (coalesced when the channel is full);
    /// other commands are rejected when the channel is full or the engine has stopped.
    pub fn send(&self, cmd: EngineCommand) -> bool {
        let coalescable = is_coalescable(&cmd);
        let mut overflow = self.overflow.lock().unwrap_or_else(PoisonError::into_inner);
        let item = (self.seq(), cmd);
        match self.tx.try_send(item) {
            Ok(()) => {
                if !coalescable {
                    overflow.epoch += 1;
                }
                true
            }
            Err(TrySendError::Full(item)) => {
                if let Some(key) = coalesce_key(&item.1) {
                    let epoch = overflow.epoch;
                    overflow.pending.insert((epoch, key), item);
                    true
                } else {
                    warn!(cmd = ?item.1, "Engine command queue full; rejecting command");
                    false
                }
            }
            Err(TrySendError::Disconnected(item)) => {
                warn!(cmd = ?item.1, "Engine thread stopped; dropping command");
                false
            }
        }
    }

    /// Plain non-blocking enqueue that never uses the overflow map.
    pub fn try_send(&self, cmd: EngineCommand) -> bool {
        let coalescable = is_coalescable(&cmd);
        let mut overflow = self.overflow.lock().unwrap_or_else(PoisonError::into_inner);
        let sent = self.tx.try_send((self.seq(), cmd)).is_ok();
        if sent && !coalescable {
            overflow.epoch += 1;
        }
        sent
    }

    /// Removes overflow commands queued before `seq`, in sequence order.
    pub fn take_before(&self, seq: u64) -> Vec<EngineCommand> {
        let mut overflow = self.overflow.lock().unwrap_or_else(PoisonError::into_inner);
        if overflow.pending.is_empty() {
            return Vec::new();
        }
        let keys: Vec<(u64, CoalesceKey)> = overflow
            .pending
            .iter()
            .filter(|(_, (s, _))| *s < seq)
            .map(|(k, _)| k.clone())
            .collect();
        let mut taken: Vec<QueuedCommand> = keys
            .iter()
            .filter_map(|k| overflow.pending.remove(k))
            .collect();
        drop(overflow);
        taken.sort_by_key(|(s, _)| *s);
        taken.into_iter().map(|(_, cmd)| cmd).collect()
    }

    /// Removes every overflow command once the channel has been fully drained, in sequence order.
    pub fn take_if_drained(&self, rx: &Receiver<QueuedCommand>) -> Vec<EngineCommand> {
        let mut overflow = self.overflow.lock().unwrap_or_else(PoisonError::into_inner);
        if overflow.pending.is_empty() || !rx.is_empty() {
            return Vec::new();
        }
        let mut taken: Vec<QueuedCommand> =
            overflow.pending.drain().map(|(_, item)| item).collect();
        drop(overflow);
        taken.sort_by_key(|(s, _)| *s);
        taken.into_iter().map(|(_, cmd)| cmd).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn vol(app: &str, volume: f32, dragging: bool) -> EngineCommand {
        EngineCommand::SetAppVolume {
            app_key: app.into(),
            volume,
            dragging,
        }
    }

    fn volume_of(cmd: &EngineCommand) -> Option<(f32, bool)> {
        match cmd {
            EngineCommand::SetAppVolume {
                volume, dragging, ..
            } => Some((*volume, *dragging)),
            _ => None,
        }
    }

    /// Mirrors the engine loop: overflow before each channel item, then remaining overflow.
    fn engine_order(queue: &CommandQueue, rx: &Receiver<QueuedCommand>) -> Vec<EngineCommand> {
        let mut applied = Vec::new();
        while let Ok((seq, cmd)) = rx.try_recv() {
            applied.extend(queue.take_before(seq));
            applied.push(cmd);
            applied.extend(queue.take_if_drained(rx));
        }
        applied.extend(queue.take_if_drained(rx));
        applied
    }

    #[test]
    fn full_queue_coalesces_latest_values_and_never_blocks_or_loses_the_final_value() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        assert!(queue.send(EngineCommand::RefreshNow));

        let started = Instant::now();
        for i in 0..50u8 {
            assert!(queue.send(vol("com.a", f32::from(i) / 100.0, true)));
            assert!(queue.send(EngineCommand::SetAppEqBand {
                app_key: "com.a".into(),
                band: 2,
                gain_db: f32::from(i),
            }));
        }
        assert!(queue.send(vol("com.a", 0.77, false)));
        assert!(queue.send(EngineCommand::PollMeters));
        assert!(!queue.send(EngineCommand::RetryFailedTaps));
        assert!(started.elapsed() < Duration::from_millis(100));

        let applied = engine_order(&queue, &rx);
        assert!(matches!(applied[0], EngineCommand::RefreshNow));
        assert_eq!(applied.len(), 4, "{applied:?}");
        let volumes: Vec<(f32, bool)> = applied.iter().filter_map(volume_of).collect();
        assert_eq!(volumes, vec![(0.77, false)]);
        assert!(applied.iter().any(|c| matches!(
            c,
            EngineCommand::SetAppEqBand { gain_db, .. } if (*gain_db - 49.0).abs() < f32::EPSILON
        )));
    }

    #[test]
    fn overflowed_value_is_applied_before_newer_channel_commands_and_never_after() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        assert!(queue.send(EngineCommand::RefreshNow));
        assert!(queue.send(vol("com.a", 0.3, true)));

        let (seq, first) = rx.try_recv().unwrap();
        assert!(queue.take_before(seq).is_empty());
        assert!(matches!(first, EngineCommand::RefreshNow));

        assert!(queue.send(vol("com.a", 0.5, false)));
        let applied = engine_order(&queue, &rx);
        let volumes: Vec<(f32, bool)> = applied.iter().filter_map(volume_of).collect();
        assert_eq!(volumes, vec![(0.3, true), (0.5, false)]);
    }

    fn band(gain_db: f32) -> EngineCommand {
        EngineCommand::SetAppEqBand {
            app_key: "com.a".into(),
            band: 2,
            gain_db,
        }
    }

    #[test]
    fn overflow_update_accepted_before_a_queued_command_is_applied_before_it() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        assert!(queue.send(EngineCommand::RefreshNow));
        assert!(queue.send(band(3.0)));

        let (seq, first) = rx.try_recv().unwrap();
        let mut applied = queue.take_before(seq);
        applied.push(first);
        assert!(queue.send(EngineCommand::SaveCustomEqPreset {
            name: "Mine".into(),
            gains_db: [0.0; meow_sound_dsp::EQ_BAND_COUNT],
            apply_to_app: Some("com.a".into()),
        }));
        assert!(queue.send(band(6.0)));
        applied.extend(queue.take_if_drained(&rx));
        applied.extend(engine_order(&queue, &rx));

        let labels: Vec<String> = applied
            .iter()
            .map(|cmd| match cmd {
                EngineCommand::SetAppEqBand { gain_db, .. } => format!("band {gain_db}"),
                EngineCommand::SaveCustomEqPreset { .. } => "save".into(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(labels, vec!["RefreshNow", "band 3", "save", "band 6"]);
    }

    #[test]
    fn plain_try_send_also_separates_overflow_epochs() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let queue = CommandQueue::new(tx);
        assert!(queue.send(EngineCommand::RefreshNow));
        assert!(queue.send(band(3.0)));
        let (seq, _) = rx.try_recv().unwrap();
        assert!(queue.take_before(seq).is_empty());
        assert!(queue.try_send(EngineCommand::RetryFailedTaps));
        assert!(queue.send(band(6.0)));
        assert!(queue.send(band(9.0)));
        let gains: Vec<f32> = engine_order(&queue, &rx)
            .iter()
            .filter_map(|cmd| match cmd {
                EngineCommand::SetAppEqBand { gain_db, .. } => Some(*gain_db),
                _ => None,
            })
            .collect();
        assert_eq!(gains, vec![3.0, 9.0]);
    }

    #[test]
    fn stopped_engine_rejects_every_command() {
        let (tx, rx) = crossbeam_channel::bounded(4);
        let queue = CommandQueue::new(tx);
        assert!(queue.send(EngineCommand::RetryFailedTaps));
        drop(rx);
        assert!(!queue.send(EngineCommand::RetryFailedTaps));
        assert!(!queue.send(vol("com.a", 0.1, true)));
    }
}
