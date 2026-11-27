//! Core Audio system-level and per-object property listeners
//! (hot-plug, default switch, process churn, sample-rate/liveness, volume/mute, call activity).

use std::ffi::c_void;

use cidre::{core_audio as ca, os};
use crossbeam_channel::Sender;
use tracing::debug;

use crate::error::{HalError, Result};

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
const SEL_VIRTUAL_MAIN_VOLUME: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"vmvc"));
const SEL_VOLUME_SCALAR: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"volm"));
const SEL_MUTE: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"mute"));
const SEL_PROCESS_RUNNING_INPUT: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"piri"));
const SEL_PROCESS_RUNNING_OUTPUT: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"piro"));

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectAddPropertyListener(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_listener: unsafe extern "C" fn(u32, u32, *const ca::PropAddr, *mut c_void) -> os::Status,
        in_client_data: *mut c_void,
    ) -> i32;

    fn AudioObjectRemovePropertyListener(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_listener: unsafe extern "C" fn(u32, u32, *const ca::PropAddr, *mut c_void) -> os::Status,
        in_client_data: *mut c_void,
    ) -> i32;
}

unsafe extern "C" fn property_listener_cb(
    _obj_id: u32,
    number_addresses: u32,
    addresses: *const ca::PropAddr,
    client_data: *mut c_void,
) -> os::Status {
    if client_data.is_null() || addresses.is_null() || number_addresses == 0 {
        return os::Status::NO_ERR;
    }
    // SAFETY: `client_data` points to `Box<Sender<HalEvent>>` kept alive until
    // the owning guard unregisters all listeners before freeing it.
    let tx = unsafe { &*client_data.cast::<Sender<HalEvent>>() };
    // SAFETY: Core Audio passes `number_addresses` valid `PropAddr` elements.
    let addrs = unsafe { std::slice::from_raw_parts(addresses, number_addresses as usize) };

    for a in addrs {
        let ev = match a.selector {
            ca::PropSelector::HW_DEVICES => Some(HalEvent::DevicesChanged),
            ca::PropSelector::HW_DEFAULT_OUTPUT_DEVICE => Some(HalEvent::DefaultOutputChanged),
            ca::PropSelector::HW_DEFAULT_INPUT_DEVICE => Some(HalEvent::DefaultInputChanged),
            ca::PropSelector::HW_DEFAULT_SYS_OUTPUT_DEVICE => Some(HalEvent::DefaultSystemChanged),
            ca::PropSelector::HW_PROCESS_OBJ_LIST => Some(HalEvent::ProcessesChanged),
            SEL_DEVICE_IS_ALIVE | SEL_NOMINAL_SAMPLE_RATE => {
                Some(HalEvent::DeviceFormatOrAliveChanged)
            }
            SEL_VIRTUAL_MAIN_VOLUME | SEL_VOLUME_SCALAR | SEL_MUTE => {
                Some(HalEvent::DeviceControlChanged)
            }
            SEL_PROCESS_RUNNING_INPUT | SEL_PROCESS_RUNNING_OUTPUT => {
                Some(HalEvent::ProcessActivityChanged)
            }
            _ => None,
        };
        if let Some(ev) = ev {
            // Non-blocking `try_send` so we never stall Core Audio's internal dispatch queue.
            let _ = tx.try_send(ev);
        }
    }
    os::Status::NO_ERR
}

/// RAII guard owning system-wide Core Audio HAL listeners plus dynamically synced
/// per-device (sample rate / liveness / volume / mute) and per-process (running in/out) listeners.
pub struct HalListenerGuard {
    tx_ptr: *mut Sender<HalEvent>,
    system_registered: Vec<ca::PropAddr>,
    object_registered: Vec<(u32, ca::PropAddr)>,
    watched_devices: Vec<u32>,
    watched_processes: Vec<u32>,
    had_partial_failure: bool,
}

// SAFETY: `tx_ptr` is an owned heap `Sender<HalEvent>` (`Send + Sync`) freed only after
// every registered Core Audio listener has been synchronously removed in `Drop`.
unsafe impl Send for HalListenerGuard {}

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
        let tx_ptr = Box::into_raw(Box::new(tx));
        let mut system_registered = Vec::with_capacity(MONITORED_SYSTEM_SELECTORS.len());

        for &sel in MONITORED_SYSTEM_SELECTORS {
            let addr = sel.global_addr();
            // SAFETY: `tx_ptr` remains valid until `Drop` removes all listeners.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    ca::System::OBJ.0,
                    std::ptr::addr_of!(addr),
                    property_listener_cb,
                    tx_ptr.cast(),
                )
            };
            if status != 0 {
                for prev in &system_registered {
                    // SAFETY: `prev` was registered with the exact same listener and `tx_ptr`.
                    unsafe {
                        let _ = AudioObjectRemovePropertyListener(
                            ca::System::OBJ.0,
                            std::ptr::addr_of!(*prev),
                            property_listener_cb,
                            tx_ptr.cast(),
                        );
                    }
                }
                // SAFETY: All listeners removed; exclusive reclaim of `tx_ptr`.
                unsafe { drop(Box::from_raw(tx_ptr)) };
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
            tx_ptr,
            system_registered,
            object_registered: Vec::new(),
            watched_devices: Vec::new(),
            watched_processes: Vec::new(),
            had_partial_failure: false,
        })
    }

    /// Re-syncs per-device (sample rate, liveness, volume, mute) and per-process
    /// (running input/output) listeners to match currently active Core Audio objects.
    ///
    /// If any supported listener failed to register previously, forces a retry on the next sync.
    pub fn sync_watched_objects(&mut self, mut device_ids: Vec<u32>, mut process_ids: Vec<u32>) {
        device_ids.sort_unstable();
        device_ids.dedup();
        process_ids.sort_unstable();
        process_ids.dedup();

        if device_ids == self.watched_devices
            && process_ids == self.watched_processes
            && !self.had_partial_failure
        {
            return;
        }

        self.clear_object_listeners();
        let mut any_failed = false;

        for &dev_id in &device_ids {
            let addrs = [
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
            ];
            for addr in addrs {
                if !self.try_add_object_listener(dev_id, addr) {
                    any_failed = true;
                }
            }
        }

        for &proc_id in &process_ids {
            let addrs = [
                SEL_PROCESS_RUNNING_INPUT.global_addr(),
                SEL_PROCESS_RUNNING_OUTPUT.global_addr(),
            ];
            for addr in addrs {
                if !self.try_add_object_listener(proc_id, addr) {
                    any_failed = true;
                }
            }
        }

        self.watched_devices = device_ids;
        self.watched_processes = process_ids;
        self.had_partial_failure = any_failed;
    }

    fn try_add_object_listener(&mut self, obj_id: u32, addr: ca::PropAddr) -> bool {
        // SAFETY: `self.tx_ptr` outlives every registered listener removed before Drop.
        let status = unsafe {
            AudioObjectAddPropertyListener(
                obj_id,
                std::ptr::addr_of!(addr),
                property_listener_cb,
                self.tx_ptr.cast(),
            )
        };
        if status == 0 {
            self.object_registered.push((obj_id, addr));
            true
        } else {
            false
        }
    }

    fn clear_object_listeners(&mut self) {
        for (obj_id, addr) in self.object_registered.drain(..) {
            // SAFETY: Matching remove for previously added object listener.
            unsafe {
                let _ = AudioObjectRemovePropertyListener(
                    obj_id,
                    std::ptr::addr_of!(addr),
                    property_listener_cb,
                    self.tx_ptr.cast(),
                );
            }
        }
        self.watched_devices.clear();
        self.watched_processes.clear();
    }
}

impl Drop for HalListenerGuard {
    fn drop(&mut self) {
        self.clear_object_listeners();
        for addr in &self.system_registered {
            // SAFETY: Matching remove call for each registered system address.
            unsafe {
                let _ = AudioObjectRemovePropertyListener(
                    ca::System::OBJ.0,
                    std::ptr::addr_of!(*addr),
                    property_listener_cb,
                    self.tx_ptr.cast(),
                );
            }
        }
        if !self.tx_ptr.is_null() {
            // SAFETY: All listeners removed; safe to reclaim `Box<Sender<HalEvent>>`.
            unsafe { drop(Box::from_raw(self.tx_ptr)) };
            self.tx_ptr = std::ptr::null_mut();
        }
    }
}
