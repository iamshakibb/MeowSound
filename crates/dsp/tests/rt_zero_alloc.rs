//! Verifies strictly zero heap allocations on a brand-new OS thread during cold callback 0,
//! steady-state rendering, bypass, and re-enable of `VoiceDenoiser`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use meow_sound_dsp::{AtomicDenoiseParams, VoiceDenoiser};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to the system allocator and increments an atomic counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: Forwarded to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn voice_denoiser_makes_zero_allocations_on_fresh_rt_thread() {
    for sr in [48_000.0_f32, 16_000.0_f32, 96_000.0_f32] {
        // Construct off the simulated RT thread, just like `ProcessTapSession`.
        let mut denoiser = VoiceDenoiser::new(sr, true, 1.0, 512);
        let params = AtomicDenoiseParams::new(true, 1.0);
        let mut l = vec![0.15_f32; 512];
        let mut r = vec![-0.12_f32; 512];

        // Spawn a completely fresh OS thread (cold TLS!) to simulate a new Core Audio IOProc thread.
        let allocs = std::thread::spawn(move || {
            ALLOC_COUNT.store(0, Ordering::SeqCst);
            TRACKING.store(true, Ordering::SeqCst);

            // Cold callback 0..10 (active stereo).
            for _ in 0..10 {
                denoiser.process_stereo_planar(&mut l, &mut r, false, &params);
            }
            // Bypass -> reset -> re-enable on the RT thread.
            params.set(false, 1.0);
            denoiser.note_bypassed();
            params.set(true, 0.8);
            for _ in 0..10 {
                denoiser.process_stereo_planar(&mut l, &mut r, true, &params);
            }
            // Mono -> stereo switch on the RT thread.
            denoiser.process_stereo_planar(&mut l, &mut r, false, &params);

            TRACKING.store(false, Ordering::SeqCst);
            ALLOC_COUNT.load(Ordering::SeqCst)
        })
        .join()
        .expect("fresh RT thread must not panic");

        assert_eq!(
            allocs, 0,
            "VoiceDenoiser made {allocs} heap allocations on a fresh RT thread at {sr} Hz"
        );
    }
}
