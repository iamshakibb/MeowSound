//! Core Audio system-level and per-object property listeners
//! (hot-plug, default switch, process churn, sample-rate/liveness, volume/mute, call activity).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cidre::{arc, blocks, core_audio as ca, dispatch};
use crossbeam_channel::Sender;
use tracing::{debug, warn};

use crate::device::{SEL_MUTE, SEL_VIRTUAL_MAIN_VOLUME, SEL_VOLUME_SCALAR};
use crate::error::{HalError, K_AUDIO_HARDWARE_BAD_OBJECT_ERROR, Result};
use crate::process::SEL_PROCESS_DEVICES;

/// Hardware / process / control events pushed from Core Audio's listener queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HalEvent {
    DevicesChanged,
    DefaultOutputChanged,
    DefaultInputChanged,
    DefaultSystemChanged,
    ProcessesChanged,
    DeviceFormatOrAliveChanged,
    DeviceControlChanged,
    ProcessActivityChanged,
}

const MONITORED_SYSTEM_SELECTORS: &[ca::PropSelector] = &[
    ca::PropSelector::HW_DEVICES,
    ca::PropSelector::HW_DEFAULT_OUTPUT_DEVICE,
    ca::PropSelector::HW_DEFAULT_INPUT_DEVICE,
    ca::PropSelector::HW_DEFAULT_SYS_OUTPUT_DEVICE,
    ca::PropSelector::HW_PROCESS_OBJ_LIST,
];

const SEL_DEVICE_IS_ALIVE: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"livn"));
const SEL_NOMINAL_SAMPLE_RATE: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"nsrt"));
const SEL_PROCESS_IS_RUNNING: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"pir?"));
const SEL_PROCESS_RUNNING_INPUT: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"piri"));
const SEL_PROCESS_RUNNING_OUTPUT: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"piro"));

/// `kAudioHardwareUnknownPropertyError` (`'who?'`) — selector/scope unsupported on this object.
const K_AUDIO_HARDWARE_UNKNOWN_PROPERTY_ERROR: i32 = u32::from_be_bytes(*b"who?") as i32;
/// Bounded retries for transient registration failures on a single `(object, address)` entry.
const MAX_LISTENER_ADD_RETRIES: u8 = 5;
/// Bounded retries for transient unregister failures on a single `(object, address)` entry (and per
/// orphaned batch); exhausted entries are retried once more on `Drop` and otherwise left attached.
const MAX_LISTENER_REMOVE_RETRIES: u8 = 5;

const COV_GLOBAL: u8 = 1 << 0;
const COV_OUTPUT: u8 = 1 << 1;
const COV_INPUT: u8 = 1 << 2;

/// `AudioObjectAddPropertyListenerBlock` / `AudioObjectRemovePropertyListenerBlock`, injectable
/// for tests. Returns the raw `OSStatus`.
type ListenerOpFn = fn(u32, &ca::PropAddr, &dispatch::Queue, &mut ca::PropListenerBlock) -> i32;

type ListenerBlock = blocks::SendBlock<fn(u32, *const ca::PropAddr)>;

struct ListenerCallbackContext {
    tx: Sender<HalEvent>,
    disarmed: AtomicBool,
}

/// A guard's listener block plus the private serial queue Core Audio runs it on.
///
/// The block owns the callback context, and Core Audio keeps its own reference to the block while
/// it is registered and while a notification for it is queued or executing. The context is
/// therefore freed by the final block release, after every in-flight notification has returned,
/// with no timing assumption about when Core Audio stops calling it.
struct ListenerRegistration {
    ctx: Arc<ListenerCallbackContext>,
    block: arc::R<ListenerBlock>,
    queue: arc::R<dispatch::Queue>,
}

// SAFETY: `SendBlock` requires a `Send` closure, block and dispatch object reference counts are
// atomic, and dispatch queues are safe to use from any thread.
unsafe impl Send for ListenerRegistration {}

impl ListenerRegistration {
    fn new(tx: Sender<HalEvent>) -> Self {
        let ctx = Arc::new(ListenerCallbackContext {
            tx,
            disarmed: AtomicBool::new(false),
        });
        let cb_ctx = Arc::clone(&ctx);
        let block = ListenerBlock::new2(move |number_addresses: u32, addresses| {
            forward_notification(&cb_ctx, number_addresses, addresses);
        });
        Self {
            ctx,
            block,
            queue: dispatch::Queue::new(),
        }
    }

    fn retained(&self) -> Self {
        Self {
            ctx: Arc::clone(&self.ctx),
            block: self.block.retained(),
            queue: self.queue.retained(),
        }
    }

    fn disarm(&self) {
        self.ctx.disarmed.store(true, Ordering::Release);
    }

    fn apply(&mut self, op: ListenerOpFn, obj_id: u32, addr: &ca::PropAddr) -> i32 {
        op(obj_id, addr, &self.queue, self.block.as_esc_mut())
    }

    /// Waits for every notification already queued on this registration's queue to finish.
    /// Must not be called from that queue.
    fn drain_queue(&self) {
        self.queue.sync_mut(|| {});
    }
}

/// Disarmed registration whose Core Audio unregister failed transiently during rollback or `Drop`,
/// retained so subsequent registrations/syncs retry removal.
struct OrphanedListenerBatch {
    registration: ListenerRegistration,
    pending: Vec<ListenerKey>,
    remove_fn: ListenerOpFn,
    attempts: u8,
}

static ORPHANED_LISTENERS: Mutex<Vec<OrphanedListenerBatch>> = Mutex::new(Vec::new());

fn stash_orphaned_listeners(
    registration: ListenerRegistration,
    pending: Vec<ListenerKey>,
    remove_fn: ListenerOpFn,
) {
    if pending.is_empty() {
        return;
    }
    if let Ok(mut guard) = ORPHANED_LISTENERS.lock() {
        guard.push(OrphanedListenerBatch {
            registration,
            pending,
            remove_fn,
            attempts: 1,
        });
    }
}

/// Retries removal on any previously unconfirmed rollback/`Drop` listeners and releases each
/// disarmed registration once every listener in its batch confirms detachment (or retries run out,
/// leaving the disarmed block to Core Audio).
fn drain_orphaned_listeners() {
    if let Ok(mut guard) = ORPHANED_LISTENERS.lock() {
        guard.retain_mut(|batch| {
            let OrphanedListenerBatch {
                registration,
                pending,
                remove_fn,
                attempts,
            } = batch;
            pending.retain(|key| {
                let status = registration.apply(*remove_fn, key.obj_id, &key.to_prop_addr());
                !is_listener_detached(status)
            });
            *attempts = attempts.saturating_add(1);
            if pending.is_empty() {
                false
            } else if *attempts >= MAX_LISTENER_REMOVE_RETRIES {
                warn!(
                    pending = pending.len(),
                    "Giving up on unregistering orphaned Core Audio listeners; they stay attached but disarmed"
                );
                false
            } else {
                true
            }
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ListenerKey {
    obj_id: u32,
    selector: u32,
    scope: u32,
    element: u32,
}

impl ListenerKey {
    const fn from_obj_addr(obj_id: u32, addr: &ca::PropAddr) -> Self {
        Self {
            obj_id,
            selector: addr.selector.0,
            scope: addr.scope.0,
            element: addr.element.0,
        }
    }

    const fn to_prop_addr(self) -> ca::PropAddr {
        ca::PropAddr {
            selector: ca::PropSelector(self.selector),
            scope: ca::PropScope(self.scope),
            element: ca::PropElement(self.element),
        }
    }
}

/// Returns true only when `AudioObjectRemovePropertyListener` guarantees the callback is no longer
/// attached (`kAudioHardwareNoError` or `kAudioHardwareBadObjectError` `'!obj'`).
const fn is_listener_detached(status: i32) -> bool {
    status == 0 || status == K_AUDIO_HARDWARE_BAD_OBJECT_ERROR
}

fn status_of(res: cidre::os::Result) -> i32 {
    res.map_or_else(|e| e.0.get(), |()| 0)
}

fn system_add_listener(
    obj_id: u32,
    addr: &ca::PropAddr,
    queue: &dispatch::Queue,
    block: &mut ca::PropListenerBlock,
) -> i32 {
    status_of(ca::Obj(obj_id).add_prop_listener_block(addr, Some(queue), block))
}

fn system_remove_listener(
    obj_id: u32,
    addr: &ca::PropAddr,
    queue: &dispatch::Queue,
    block: &mut ca::PropListenerBlock,
) -> i32 {
    status_of(ca::Obj(obj_id).remove_prop_listener_block(addr, Some(queue), block))
}

#[must_use]
pub(crate) fn event_for_selector(selector: ca::PropSelector) -> Option<HalEvent> {
    match selector {
        ca::PropSelector::HW_DEVICES => Some(HalEvent::DevicesChanged),
        ca::PropSelector::HW_DEFAULT_OUTPUT_DEVICE => Some(HalEvent::DefaultOutputChanged),
        ca::PropSelector::HW_DEFAULT_INPUT_DEVICE => Some(HalEvent::DefaultInputChanged),
        ca::PropSelector::HW_DEFAULT_SYS_OUTPUT_DEVICE => Some(HalEvent::DefaultSystemChanged),
        ca::PropSelector::HW_PROCESS_OBJ_LIST => Some(HalEvent::ProcessesChanged),
        SEL_DEVICE_IS_ALIVE | SEL_NOMINAL_SAMPLE_RATE => Some(HalEvent::DeviceFormatOrAliveChanged),
        SEL_VIRTUAL_MAIN_VOLUME | SEL_VOLUME_SCALAR | SEL_MUTE => {
            Some(HalEvent::DeviceControlChanged)
        }
        SEL_PROCESS_IS_RUNNING
        | SEL_PROCESS_DEVICES
        | SEL_PROCESS_RUNNING_INPUT
        | SEL_PROCESS_RUNNING_OUTPUT => Some(HalEvent::ProcessActivityChanged),
        _ => None,
    }
}

fn device_listener_addrs() -> [ca::PropAddr; 8] {
    [
        ca::PropAddr {
            selector: SEL_DEVICE_IS_ALIVE,
            scope: ca::PropScope::GLOBAL,
            element: ca::PropElement::MAIN,
        },
        ca::PropAddr {
            selector: SEL_NOMINAL_SAMPLE_RATE,
            scope: ca::PropScope::GLOBAL,
            element: ca::PropElement::MAIN,
        },
        ca::PropAddr {
            selector: SEL_VIRTUAL_MAIN_VOLUME,
            scope: ca::PropScope::OUTPUT,
            element: ca::PropElement::MAIN,
        },
        ca::PropAddr {
            selector: SEL_VOLUME_SCALAR,
            scope: ca::PropScope::OUTPUT,
            element: ca::PropElement::WILDCARD,
        },
        ca::PropAddr {
            selector: SEL_MUTE,
            scope: ca::PropScope::OUTPUT,
            element: ca::PropElement::WILDCARD,
        },
        ca::PropAddr {
            selector: SEL_VIRTUAL_MAIN_VOLUME,
            scope: ca::PropScope::INPUT,
            element: ca::PropElement::MAIN,
        },
        ca::PropAddr {
            selector: SEL_VOLUME_SCALAR,
            scope: ca::PropScope::INPUT,
            element: ca::PropElement::WILDCARD,
        },
        ca::PropAddr {
            selector: SEL_MUTE,
            scope: ca::PropScope::INPUT,
            element: ca::PropElement::WILDCARD,
        },
    ]
}

fn process_listener_addrs() -> [ca::PropAddr; 5] {
    // Core Audio does not emit notifications for `piro`/`piri` on current macOS builds,
    // while `pir?` (`kAudioProcessPropertyIsRunning`) and `pdv#` (`kAudioProcessPropertyDevices`,
    // OUTPUT + INPUT) fire within 1-2 ms on start, pause, duplex transitions, and device switches.
    [
        SEL_PROCESS_IS_RUNNING.global_addr(),
        ca::PropAddr {
            selector: SEL_PROCESS_DEVICES,
            scope: ca::PropScope::OUTPUT,
            element: ca::PropElement::MAIN,
        },
        ca::PropAddr {
            selector: SEL_PROCESS_DEVICES,
            scope: ca::PropScope::INPUT,
            element: ca::PropElement::MAIN,
        },
        SEL_PROCESS_RUNNING_INPUT.global_addr(),
        SEL_PROCESS_RUNNING_OUTPUT.global_addr(),
    ]
}

const fn process_activity_coverage_bit(key: ListenerKey) -> u8 {
    if key.selector == SEL_PROCESS_IS_RUNNING.0 {
        COV_GLOBAL
    } else if key.selector == SEL_PROCESS_DEVICES.0 && key.scope == ca::PropScope::OUTPUT.0 {
        COV_OUTPUT
    } else if key.selector == SEL_PROCESS_DEVICES.0 && key.scope == ca::PropScope::INPUT.0 {
        COV_INPUT
    } else {
        0
    }
}

fn process_coverage_masks(registered: &HashSet<ListenerKey>) -> HashMap<u32, u8> {
    let mut masks: HashMap<u32, u8> = HashMap::new();
    for &key in registered {
        let bit = process_activity_coverage_bit(key);
        if bit != 0 {
            *masks.entry(key.obj_id).or_insert(0) |= bit;
        }
    }
    masks
}

/// Runs on the registration's private serial queue; never blocks, allocates, or panics.
fn forward_notification(
    ctx: &ListenerCallbackContext,
    number_addresses: u32,
    addresses: *const ca::PropAddr,
) {
    if addresses.is_null() || number_addresses == 0 || ctx.disarmed.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: Core Audio passes `number_addresses` valid `PropAddr` elements.
    let addrs = unsafe { std::slice::from_raw_parts(addresses, number_addresses as usize) };
    for a in addrs {
        if let Some(ev) = event_for_selector(a.selector) {
            let _ = ctx.tx.try_send(ev);
        }
    }
}

/// RAII guard owning system-wide Core Audio HAL listeners plus dynamically synced
/// per-device (sample rate / liveness / volume / mute) and per-process (activity / devices) listeners.
pub struct HalListenerGuard {
    registration: ListenerRegistration,
    system_registered: Vec<ca::PropAddr>,
    object_registered: HashSet<ListenerKey>,
    /// Failure counts per `(object, address)`; `u8::MAX` marks permanently unsupported (`'who?'`).
    failed_attempts: HashMap<ListenerKey, u8>,
    /// Unregister failure counts for obsolete entries still attached to the registration.
    failed_removals: HashMap<ListenerKey, u8>,
    add_fn: ListenerOpFn,
    remove_fn: ListenerOpFn,
}

impl std::fmt::Debug for HalListenerGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HalListenerGuard")
            .field("system_count", &self.system_registered.len())
            .field("object_count", &self.object_registered.len())
            .finish_non_exhaustive()
    }
}

impl HalListenerGuard {
    /// Registers system-wide Core Audio listeners pushing into `tx`.
    pub fn register(tx: Sender<HalEvent>) -> Result<Self> {
        Self::register_with_ops(tx, system_add_listener, system_remove_listener)
    }

    fn register_with_ops(
        tx: Sender<HalEvent>,
        add_fn: ListenerOpFn,
        remove_fn: ListenerOpFn,
    ) -> Result<Self> {
        drain_orphaned_listeners();
        let mut registration = ListenerRegistration::new(tx);
        let mut system_registered = Vec::with_capacity(MONITORED_SYSTEM_SELECTORS.len());

        for &sel in MONITORED_SYSTEM_SELECTORS {
            let addr = sel.global_addr();
            let status = registration.apply(add_fn, ca::System::OBJ.0, &addr);
            if status != 0 {
                registration.disarm();
                let mut undetached = Vec::new();
                for prev in &system_registered {
                    let rem_status = registration.apply(remove_fn, ca::System::OBJ.0, prev);
                    if !is_listener_detached(rem_status) {
                        warn!(
                            status = rem_status,
                            "AudioObjectRemovePropertyListener failed during register rollback; retaining disarmed context for retry"
                        );
                        undetached.push(ListenerKey::from_obj_addr(ca::System::OBJ.0, prev));
                    }
                }
                stash_orphaned_listeners(registration, undetached, remove_fn);
                return Err(HalError::from_status(
                    status,
                    "AudioObjectAddPropertyListener",
                ));
            }
            system_registered.push(addr);
        }

        debug!(
            count = system_registered.len(),
            "Registered Core Audio system HAL listeners"
        );
        Ok(Self {
            registration,
            system_registered,
            object_registered: HashSet::new(),
            failed_attempts: HashMap::new(),
            failed_removals: HashMap::new(),
            add_fn,
            remove_fn,
        })
    }

    /// Incrementally diffs per-device and per-process Core Audio listeners against the desired
    /// active object sets without tearing down surviving listeners.
    ///
    /// Returns process object IDs that newly gained coverage on at least one effective activity
    /// direction (`pir?` global, `pdv#` output, or `pdv#` input), so the engine can run one fast
    /// follow-up reconcile to catch transitions that occurred before registration completed.
    pub fn sync_watched_objects(
        &mut self,
        mut device_ids: Vec<u32>,
        mut process_ids: Vec<u32>,
    ) -> Vec<u32> {
        drain_orphaned_listeners();
        device_ids.sort_unstable();
        device_ids.dedup();
        process_ids.sort_unstable();
        process_ids.dedup();

        let dev_addrs = device_listener_addrs();
        let proc_addrs = process_listener_addrs();
        let mut desired = HashSet::with_capacity(
            device_ids.len() * dev_addrs.len() + process_ids.len() * proc_addrs.len(),
        );
        for &dev_id in &device_ids {
            for addr in &dev_addrs {
                desired.insert(ListenerKey::from_obj_addr(dev_id, addr));
            }
        }
        for &proc_id in &process_ids {
            for addr in &proc_addrs {
                desired.insert(ListenerKey::from_obj_addr(proc_id, addr));
            }
        }

        let prev_masks = process_coverage_masks(&self.object_registered);

        // Add new entries before removing obsolete ones so surviving listeners never experience a gap.
        for &key in &desired {
            if self.object_registered.contains(&key) {
                continue;
            }
            let prev_failures = self.failed_attempts.get(&key).copied().unwrap_or(0);
            if prev_failures >= MAX_LISTENER_ADD_RETRIES {
                continue;
            }
            let addr = key.to_prop_addr();
            let status = self.registration.apply(self.add_fn, key.obj_id, &addr);
            if status == 0 {
                self.object_registered.insert(key);
                self.failed_attempts.remove(&key);
            } else if status == K_AUDIO_HARDWARE_UNKNOWN_PROPERTY_ERROR {
                self.failed_attempts.insert(key, u8::MAX);
            } else {
                self.failed_attempts
                    .insert(key, prev_failures.saturating_add(1));
            }
        }

        let to_remove: Vec<ListenerKey> = self
            .object_registered
            .iter()
            .copied()
            .filter(|k| !desired.contains(k))
            .collect();
        for key in to_remove {
            let prev_failures = self.failed_removals.get(&key).copied().unwrap_or(0);
            if prev_failures >= MAX_LISTENER_REMOVE_RETRIES {
                continue;
            }
            let addr = key.to_prop_addr();
            let status = self.registration.apply(self.remove_fn, key.obj_id, &addr);
            if is_listener_detached(status) {
                self.object_registered.remove(&key);
                self.failed_removals.remove(&key);
            } else {
                debug!(
                    obj_id = key.obj_id,
                    selector = key.selector,
                    status,
                    "AudioObjectRemovePropertyListener failed; keeping tracked for retry"
                );
                self.failed_removals
                    .insert(key, prev_failures.saturating_add(1));
            }
        }

        self.failed_attempts.retain(|k, _| desired.contains(k));
        self.failed_removals
            .retain(|k, _| !desired.contains(k) && self.object_registered.contains(k));

        let now_masks = process_coverage_masks(&self.object_registered);
        let mut added_process_objs = Vec::new();
        for &proc_id in &process_ids {
            let prev = prev_masks.get(&proc_id).copied().unwrap_or(0);
            let now = now_masks.get(&proc_id).copied().unwrap_or(0);
            if (now & !prev) != 0 {
                added_process_objs.push(proc_id);
            }
        }
        added_process_objs
    }
}

impl Drop for HalListenerGuard {
    fn drop(&mut self) {
        self.registration.disarm();
        let mut undetached = Vec::new();
        for key in self.object_registered.drain() {
            let addr = key.to_prop_addr();
            let status = self.registration.apply(self.remove_fn, key.obj_id, &addr);
            if !is_listener_detached(status) {
                warn!(
                    obj_id = key.obj_id,
                    selector = key.selector,
                    status,
                    "AudioObjectRemovePropertyListenerBlock failed on Drop; retaining disarmed registration for retry"
                );
                undetached.push(key);
            }
        }
        for addr in &self.system_registered {
            let status = self
                .registration
                .apply(self.remove_fn, ca::System::OBJ.0, addr);
            if !is_listener_detached(status) {
                warn!(
                    selector = addr.selector.0,
                    status,
                    "System AudioObjectRemovePropertyListenerBlock failed on Drop; retaining disarmed registration for retry"
                );
                undetached.push(ListenerKey::from_obj_addr(ca::System::OBJ.0, addr));
            }
        }
        self.registration.drain_queue();
        stash_orphaned_listeners(self.registration.retained(), undetached, self.remove_fn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy)]
    struct MockOp {
        op: &'static str,
        obj_id: u32,
        selector: u32,
        element: u32,
    }

    #[derive(Debug, Clone, Copy)]
    struct MockFailRule {
        op: &'static str,
        obj_id: u32,
        selector: u32,
        scope: u32,
        status: i32,
        remaining: usize,
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    thread_local! {
        /// Block references a mock "Core Audio" still holds (registered or mid-notification).
        static HAL_HELD_BLOCKS: RefCell<Vec<arc::R<ca::PropListenerBlock>>> =
            const { RefCell::new(Vec::new()) };
    }
    static OPS_LOG: Mutex<Vec<MockOp>> = Mutex::new(Vec::new());
    static FAIL_RULE: Mutex<Option<MockFailRule>> = Mutex::new(None);

    fn mock_add(
        obj_id: u32,
        addr: &ca::PropAddr,
        _queue: &dispatch::Queue,
        _block: &mut ca::PropListenerBlock,
    ) -> i32 {
        OPS_LOG.lock().unwrap().push(MockOp {
            op: "add",
            obj_id,
            selector: addr.selector.0,
            element: addr.element.0,
        });
        let mut rule = FAIL_RULE.lock().unwrap();
        if let Some(r) = rule.as_mut()
            && r.op == "add"
            && r.obj_id == obj_id
            && (r.selector == 0 || r.selector == addr.selector.0)
            && (r.scope == 0 || r.scope == addr.scope.0)
            && r.remaining > 0
        {
            r.remaining -= 1;
            return r.status;
        }
        0
    }

    fn mock_remove(
        obj_id: u32,
        addr: &ca::PropAddr,
        _queue: &dispatch::Queue,
        _block: &mut ca::PropListenerBlock,
    ) -> i32 {
        OPS_LOG.lock().unwrap().push(MockOp {
            op: "rem",
            obj_id,
            selector: addr.selector.0,
            element: addr.element.0,
        });
        let mut rule = FAIL_RULE.lock().unwrap();
        if let Some(r) = rule.as_mut()
            && r.op == "rem"
            && r.obj_id == obj_id
            && (r.selector == 0 || r.selector == addr.selector.0)
            && (r.scope == 0 || r.scope == addr.scope.0)
            && r.remaining > 0
        {
            r.remaining -= 1;
            return r.status;
        }
        0
    }

    fn mock_add_holding_block(
        obj_id: u32,
        addr: &ca::PropAddr,
        queue: &dispatch::Queue,
        block: &mut ca::PropListenerBlock,
    ) -> i32 {
        HAL_HELD_BLOCKS.with(|held| held.borrow_mut().push(arc::Retain::retained(block)));
        mock_add(obj_id, addr, queue, block)
    }

    fn call_held_blocks(addr: &ca::PropAddr) {
        HAL_HELD_BLOCKS.with(|held| {
            for block in held.borrow_mut().iter_mut() {
                block.call(1, std::ptr::addr_of!(*addr));
            }
        });
    }

    fn mock_remove_fail_hw_devices_once(
        obj_id: u32,
        addr: &ca::PropAddr,
        queue: &dispatch::Queue,
        block: &mut ca::PropListenerBlock,
    ) -> i32 {
        static ONCE: AtomicBool = AtomicBool::new(true);
        if obj_id == ca::System::OBJ.0
            && addr.selector == ca::PropSelector::HW_DEVICES
            && ONCE.swap(false, Ordering::SeqCst)
        {
            return u32::from_be_bytes(*b"stop") as i32;
        }
        mock_remove(obj_id, addr, queue, block)
    }

    #[test]
    fn selector_mapping_covers_process_activity_and_existing_events() {
        assert_eq!(
            event_for_selector(SEL_PROCESS_IS_RUNNING),
            Some(HalEvent::ProcessActivityChanged)
        );
        assert_eq!(
            event_for_selector(SEL_PROCESS_DEVICES),
            Some(HalEvent::ProcessActivityChanged)
        );
        assert_eq!(
            event_for_selector(SEL_PROCESS_RUNNING_INPUT),
            Some(HalEvent::ProcessActivityChanged)
        );
        assert_eq!(
            event_for_selector(SEL_PROCESS_RUNNING_OUTPUT),
            Some(HalEvent::ProcessActivityChanged)
        );
        assert_eq!(
            event_for_selector(ca::PropSelector::HW_DEVICES),
            Some(HalEvent::DevicesChanged)
        );
        assert_eq!(
            event_for_selector(SEL_NOMINAL_SAMPLE_RATE),
            Some(HalEvent::DeviceFormatOrAliveChanged)
        );
        assert_eq!(
            event_for_selector(SEL_VOLUME_SCALAR),
            Some(HalEvent::DeviceControlChanged)
        );
        assert_eq!(
            event_for_selector(ca::PropSelector(u32::from_be_bytes(*b"zzzz"))),
            None
        );
    }

    #[test]
    fn diff_sync_is_incremental_caps_retries_skips_unknown_and_cleans_up_on_drop() {
        let _serial = TEST_LOCK.lock().unwrap();
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = None;

        let (tx, _rx) = crossbeam_channel::bounded(8);
        let mut guard = HalListenerGuard::register_with_ops(tx, mock_add, mock_remove).unwrap();
        OPS_LOG.lock().unwrap().clear();

        // Initial add: 1 device (8 addrs, including WILDCARD element on volm/mute) + 1 process (5 addrs).
        let added = guard.sync_watched_objects(vec![100], vec![200]);
        assert_eq!(added, vec![200]);
        {
            let log = OPS_LOG.lock().unwrap();
            assert_eq!(log.len(), 13);
            assert!(log.iter().all(|e| e.op == "add"));
            let wildcard_count = log
                .iter()
                .filter(|e| e.obj_id == 100 && e.element == ca::PropElement::WILDCARD.0)
                .count();
            assert_eq!(wildcard_count, 4);
        }

        // Identical sync is a strict no-op (0 adds, 0 removes, no newly added processes).
        OPS_LOG.lock().unwrap().clear();
        let added = guard.sync_watched_objects(vec![100], vec![200]);
        assert_eq!(added, Vec::<u32>::new());
        assert!(OPS_LOG.lock().unwrap().is_empty());

        // Adding process 201 only adds its 5 listeners; existing 100 & 200 are untouched.
        let added = guard.sync_watched_objects(vec![100], vec![200, 201]);
        assert_eq!(added, vec![201]);
        {
            let log = OPS_LOG.lock().unwrap();
            assert_eq!(log.len(), 5);
            assert!(log.iter().all(|e| e.op == "add" && e.obj_id == 201));
        }

        // Transient failure on process 202 (all selectors fail once, then succeed on next sync).
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "add",
            obj_id: 202,
            selector: 0,
            scope: 0,
            status: -50,
            remaining: 5,
        });
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202]);
        assert_eq!(added, Vec::<u32>::new());
        // No existing listeners were removed despite the failure on 202.
        assert!(
            OPS_LOG
                .lock()
                .unwrap()
                .iter()
                .all(|e| e.op == "add" && e.obj_id == 202)
        );

        // Next sync retries only 202 and succeeds -> reports 202 as newly covered.
        OPS_LOG.lock().unwrap().clear();
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202]);
        assert_eq!(added, vec![202]);
        assert_eq!(OPS_LOG.lock().unwrap().len(), 5);

        // Partial directional coverage: output pdv# fails transiently on 205 while input/global succeed.
        // Pass 1 reports 205 (input/global gained); Pass 2 retries output pdv# and ALSO reports 205
        // because output coverage was newly established; Pass 3 settles cleanly.
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "add",
            obj_id: 205,
            selector: SEL_PROCESS_DEVICES.0,
            scope: ca::PropScope::OUTPUT.0,
            status: -50,
            remaining: 1,
        });
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202, 205]);
        assert_eq!(added, vec![205]);
        OPS_LOG.lock().unwrap().clear();
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202, 205]);
        assert_eq!(added, vec![205]);
        assert_eq!(OPS_LOG.lock().unwrap().len(), 1);
        OPS_LOG.lock().unwrap().clear();
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202, 205]);
        assert_eq!(added, Vec::<u32>::new());
        assert!(OPS_LOG.lock().unwrap().is_empty());

        // Unknown property error ('who?') on process 203's piro is permanently skipped (no retry).
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "add",
            obj_id: 203,
            selector: SEL_PROCESS_RUNNING_OUTPUT.0,
            scope: 0,
            status: K_AUDIO_HARDWARE_UNKNOWN_PROPERTY_ERROR,
            remaining: 10,
        });
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202, 205, 203]);
        assert_eq!(added, vec![203]);
        OPS_LOG.lock().unwrap().clear();
        let added = guard.sync_watched_objects(vec![100], vec![200, 201, 202, 205, 203]);
        assert_eq!(added, Vec::<u32>::new());
        assert!(OPS_LOG.lock().unwrap().is_empty());

        // Persistent transient error on process 204's piro stops after MAX_LISTENER_ADD_RETRIES.
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "add",
            obj_id: 204,
            selector: SEL_PROCESS_RUNNING_OUTPUT.0,
            scope: 0,
            status: -50,
            remaining: 99,
        });
        for _ in 0..(usize::from(MAX_LISTENER_ADD_RETRIES) + 2) {
            let _ = guard.sync_watched_objects(vec![100], vec![200, 201, 202, 205, 203, 204]);
        }
        let piro_attempts = OPS_LOG
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.op == "add" && e.obj_id == 204 && e.selector == SEL_PROCESS_RUNNING_OUTPUT.0
            })
            .count();
        assert_eq!(piro_attempts, usize::from(MAX_LISTENER_ADD_RETRIES));

        // Removing process 201 when one removal transiently fails keeps that entry tracked and retries
        // it on the next sync until confirmed detached.
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "rem",
            obj_id: 201,
            selector: SEL_PROCESS_IS_RUNNING.0,
            scope: 0,
            status: -50,
            remaining: 1,
        });
        let _ = guard.sync_watched_objects(vec![100], vec![200, 202, 205, 203, 204]);
        assert_eq!(OPS_LOG.lock().unwrap().len(), 5);
        assert!(
            guard
                .object_registered
                .iter()
                .any(|k| k.obj_id == 201 && k.selector == SEL_PROCESS_IS_RUNNING.0)
        );
        OPS_LOG.lock().unwrap().clear();
        let _ = guard.sync_watched_objects(vec![100], vec![200, 202, 205, 203, 204]);
        {
            let log = OPS_LOG.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0].op, "rem");
            assert_eq!(log[0].obj_id, 201);
            assert_eq!(log[0].selector, SEL_PROCESS_IS_RUNNING.0);
        }
        assert!(!guard.object_registered.iter().any(|k| k.obj_id == 201));

        // Drop removes every remaining object listener + all 5 system listeners.
        let expected_removals = guard.object_registered.len() + guard.system_registered.len();
        OPS_LOG.lock().unwrap().clear();
        drop(guard);
        let log = OPS_LOG.lock().unwrap();
        assert_eq!(log.len(), expected_removals);
        assert!(log.iter().all(|e| e.op == "rem"));
    }

    #[test]
    fn drop_and_rollback_retain_disarmed_context_until_removal_recovers() {
        let _serial = TEST_LOCK.lock().unwrap();
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = None;
        drain_orphaned_listeners();

        // Non-zero error codes like 'stop' and 'who?' do NOT prove detachment; only 0 and '!obj' do.
        let not_running = u32::from_be_bytes(*b"stop") as i32;
        assert!(is_listener_detached(0));
        assert!(is_listener_detached(K_AUDIO_HARDWARE_BAD_OBJECT_ERROR));
        assert!(!is_listener_detached(not_running));
        assert!(!is_listener_detached(
            K_AUDIO_HARDWARE_UNKNOWN_PROPERTY_ERROR
        ));

        // 1. Drop with 'stop' failure keeps the registration alive & disarmed, then the next
        //    registration's orphan drain confirms removal and releases it.
        let (tx, rx) = crossbeam_channel::bounded(8);
        let mut guard = HalListenerGuard::register_with_ops(tx, mock_add, mock_remove).unwrap();
        let _ = guard.sync_watched_objects(vec![100], vec![]);
        let mut late_block = guard.registration.block.retained();

        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "rem",
            obj_id: 100,
            selector: SEL_DEVICE_IS_ALIVE.0,
            scope: 0,
            status: not_running,
            remaining: 1,
        });
        drop(guard);

        assert_eq!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));
        let addr = SEL_DEVICE_IS_ALIVE.global_addr();
        late_block.call(1, std::ptr::addr_of!(addr));
        assert_eq!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));
        drop(late_block);
        assert_eq!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));

        let (tx2, _rx2) = crossbeam_channel::bounded(8);
        let guard2 = HalListenerGuard::register_with_ops(tx2, mock_add, mock_remove).unwrap();
        assert_eq!(
            rx.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        );
        drop(guard2);

        // 2. Partial registration rollback failure also retains the disarmed context and reclaims
        //    it on the next successful registration.
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "add",
            obj_id: ca::System::OBJ.0,
            selector: ca::PropSelector::HW_DEFAULT_OUTPUT_DEVICE.0,
            scope: 0,
            status: -50,
            remaining: 1,
        });
        let (tx3, rx3) = crossbeam_channel::bounded(8);
        assert!(
            HalListenerGuard::register_with_ops(tx3, mock_add, mock_remove_fail_hw_devices_once)
                .is_err()
        );
        assert_eq!(rx3.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));

        let (tx4, _rx4) = crossbeam_channel::bounded(8);
        let guard4 = HalListenerGuard::register_with_ops(tx4, mock_add, mock_remove).unwrap();
        assert_eq!(
            rx3.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        );
        drop(guard4);
    }

    #[test]
    fn context_outlives_detach_while_core_audio_still_holds_the_block() {
        let _serial = TEST_LOCK.lock().unwrap();
        *FAIL_RULE.lock().unwrap() = None;
        drain_orphaned_listeners();
        HAL_HELD_BLOCKS.with(|held| held.borrow_mut().clear());

        let (tx, rx) = crossbeam_channel::bounded(64);
        let mut guard =
            HalListenerGuard::register_with_ops(tx, mock_add_holding_block, mock_remove).unwrap();
        let _ = guard.sync_watched_objects(vec![100], vec![]);
        let addr = SEL_DEVICE_IS_ALIVE.global_addr();
        call_held_blocks(&addr);
        assert_eq!(rx.try_recv(), Ok(HalEvent::DeviceFormatOrAliveChanged));
        while rx.try_recv().is_ok() {}

        // Every removal succeeded, but "Core Audio" still holds the block for an in-flight
        // notification: the context must stay alive, and the late notification is a no-op.
        drop(guard);
        assert_eq!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));
        call_held_blocks(&addr);
        assert_eq!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));

        // Only the final block release frees the context (and its Sender).
        HAL_HELD_BLOCKS.with(|held| held.borrow_mut().clear());
        assert_eq!(
            rx.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        );
    }

    #[test]
    fn notifications_forward_mapped_events_until_disarmed() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let mut registration = ListenerRegistration::new(tx);
        let addrs = [
            ca::PropSelector::HW_DEVICES.global_addr(),
            ca::PropAddr {
                selector: ca::PropSelector(u32::from_be_bytes(*b"zzzz")),
                scope: ca::PropScope::GLOBAL,
                element: ca::PropElement::MAIN,
            },
            SEL_PROCESS_IS_RUNNING.global_addr(),
        ];
        registration.block.call(3, addrs.as_ptr());
        registration.block.call(0, addrs.as_ptr());
        registration.block.call(1, std::ptr::null());
        assert_eq!(rx.try_recv(), Ok(HalEvent::DevicesChanged));
        assert_eq!(rx.try_recv(), Ok(HalEvent::ProcessActivityChanged));
        assert!(rx.try_recv().is_err());
        registration.disarm();
        registration.block.call(3, addrs.as_ptr());
        assert!(rx.try_recv().is_err());
        registration.drain_queue();
    }

    #[test]
    fn persistent_removal_failure_stops_retrying_but_stays_tracked_for_drop() {
        let _serial = TEST_LOCK.lock().unwrap();
        OPS_LOG.lock().unwrap().clear();
        *FAIL_RULE.lock().unwrap() = None;

        let (tx, _rx) = crossbeam_channel::bounded(8);
        let mut guard = HalListenerGuard::register_with_ops(tx, mock_add, mock_remove).unwrap();
        let _ = guard.sync_watched_objects(vec![], vec![300]);
        *FAIL_RULE.lock().unwrap() = Some(MockFailRule {
            op: "rem",
            obj_id: 300,
            selector: SEL_PROCESS_IS_RUNNING.0,
            scope: 0,
            status: -50,
            remaining: 99,
        });
        OPS_LOG.lock().unwrap().clear();
        for _ in 0..(usize::from(MAX_LISTENER_REMOVE_RETRIES) + 3) {
            let _ = guard.sync_watched_objects(vec![], vec![]);
        }
        let attempts = OPS_LOG
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.op == "rem" && e.obj_id == 300 && e.selector == SEL_PROCESS_IS_RUNNING.0)
            .count();
        assert_eq!(attempts, usize::from(MAX_LISTENER_REMOVE_RETRIES));
        assert!(
            guard
                .object_registered
                .iter()
                .any(|k| k.obj_id == 300 && k.selector == SEL_PROCESS_IS_RUNNING.0)
        );

        *FAIL_RULE.lock().unwrap() = None;
        OPS_LOG.lock().unwrap().clear();
        drop(guard);
        assert!(
            OPS_LOG.lock().unwrap().iter().any(|e| e.op == "rem"
                && e.obj_id == 300
                && e.selector == SEL_PROCESS_IS_RUNNING.0)
        );
    }
}
