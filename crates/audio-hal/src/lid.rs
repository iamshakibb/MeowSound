//! MacBook lid state.

use std::ffi::{c_char, c_void};

use cidre::{arc, cf};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: &cf::String,
        allocator: *const c_void,
        options: u32,
    ) -> Option<arc::R<cf::Type>>;
    fn IOObjectRelease(object: u32) -> i32;
}

/// Whether the MacBook lid is closed, which cuts the built-in mic off in hardware while Core
/// Audio still lists it. `false` on Macs without a lid.
#[must_use]
pub fn is_lid_closed() -> bool {
    let key = cf::String::from_str("AppleClamshellState");
    // SAFETY: `IOServiceGetMatchingService` consumes the matching dictionary. The service is owned
    // here and released once; the property follows the Create rule, so `arc::R` releases it.
    let state = unsafe {
        let service = IOServiceGetMatchingService(0, IOServiceMatching(c"IOPMrootDomain".as_ptr()));
        if service == 0 {
            return false;
        }
        let state = IORegistryEntryCreateCFProperty(service, &key, std::ptr::null(), 0);
        IOObjectRelease(service);
        state
    };
    state.is_some_and(|s| s.equal(cf::Boolean::value_true()))
}
