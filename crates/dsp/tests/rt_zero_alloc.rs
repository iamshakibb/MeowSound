//! Verifies strictly zero heap allocations and frees on a brand-new OS thread (cold TLS, like a
//! fresh Core Audio `IOProc` thread) for every RT entry point: `VoiceDenoiser`'s production
//! staged path and planar path (cold start, steady state, bypass, re-enable, mono -> stereo) and
//! `TapDspProcessor` (interleaved, planar, surround, per-frame calls, EQ re-sync and ramps,
//! boost release).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use meow_sound_dsp::{
    AtomicDenoiseParams, AtomicEqParams, AtomicGainParams, AtomicVuMeter, EQ_BAND_COUNT, GraphicEq,
    TapDspProcessor, VoiceDenoiser,
};

struct CountingAlloc;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static HEAP_OPS: Cell<usize> = const { Cell::new(0) };
}

fn note_heap_op() {
    if TRACKING.try_with(Cell::get).unwrap_or(false) {
        let _ = HEAP_OPS.try_with(|n| n.set(n.get() + 1));
    }
}

// SAFETY: Delegates directly to the system allocator and bumps a thread-local counter, which
// never allocates (const-initialized `Cell`s without destructors).
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_heap_op();
        // SAFETY: Forwarded to `System` with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_heap_op();
        // SAFETY: Forwarded to `System` with the caller's layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_heap_op();
        // SAFETY: Forwarded to `System`; the caller upholds `realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note_heap_op();
        // SAFETY: Forwarded to `System`; `ptr` came from this allocator with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Moves `state` (built off-RT) to a fresh OS thread, runs `f` on it with tracking enabled, and
/// returns `f`'s result plus the allocations/frees `f` made. `state` is dropped untracked.
fn heap_ops_on_fresh_thread<S, R>(
    state: S,
    f: impl FnOnce(&mut S) -> R + Send + 'static,
) -> (R, usize)
where
    S: Send + 'static,
    R: Send + 'static,
{
    std::thread::spawn(move || {
        let mut state = state;
        HEAP_OPS.with(|n| n.set(0));
        TRACKING.with(|t| t.set(true));
        let out = f(&mut state);
        TRACKING.with(|t| t.set(false));
        drop(state);
        (out, HEAP_OPS.with(Cell::get))
    })
    .join()
    .expect("fresh RT thread must not panic")
}

/// Pauses tracking around control-thread work (parameter writes) performed mid-scenario.
fn untracked<R>(f: impl FnOnce() -> R) -> R {
    TRACKING.with(|t| t.set(false));
    let out = f();
    TRACKING.with(|t| t.set(true));
    out
}

/// Voiced harmonics plus broadband noise so RNNoise runs its full GRU path (not the silence path).
fn voice_with_noise(len: usize, sample_rate: f32, phase: usize) -> Vec<f32> {
    let mut seed = 0x9E37_79B9_u32.wrapping_add(phase as u32);
    (0..len)
        .map(|i| {
            let t = ((i + phase) as f32) / sample_rate;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (((seed >> 8) as f32) / 16_777_216.0 - 0.5) * 0.04;
            let tone = 0.12 * (2.0 * std::f32::consts::PI * 180.0 * t).sin()
                + 0.06 * (2.0 * std::f32::consts::PI * 720.0 * t).sin();
            tone + noise
        })
        .collect()
}

#[test]
fn voice_denoiser_production_paths_make_zero_heap_ops_on_fresh_rt_thread() {
    const FRAMES: usize = 512;
    for sr in [48_000.0_f32, 44_100.0, 16_000.0, 96_000.0] {
        let state = (
            VoiceDenoiser::new(sr, true, 1.0, FRAMES),
            AtomicDenoiseParams::new(true, 1.0),
            voice_with_noise(FRAMES * 40, sr, 0),
            vec![0.0_f32; FRAMES],
            vec![0.0_f32; FRAMES],
        );

        let (changed_by_rnnoise, ops) = heap_ops_on_fresh_thread(state, |state| {
            let (denoiser, params, signal, l, r) = state;
            let params = &*params;
            let mut changed = false;
            let mut chunks = signal.as_chunks::<FRAMES>().0.iter();
            let staged = |denoiser: &mut VoiceDenoiser, mono: bool, chunk: &[f32; FRAMES]| {
                let (sl, sr_) = denoiser.staging_buffers_mut();
                sl[..FRAMES].copy_from_slice(chunk);
                sr_[..FRAMES].copy_from_slice(chunk);
                denoiser.process_staged_in_place(FRAMES, mono, params);
                let (sl, _) = denoiser.staging_buffers_mut();
                sl[..FRAMES] != chunk[..]
            };

            for chunk in chunks.by_ref().take(10) {
                changed |= staged(denoiser, false, chunk);
            }
            untracked(|| params.set(false, 1.0));
            denoiser.note_bypassed();
            untracked(|| params.set(true, 0.8));
            for chunk in chunks.by_ref().take(10) {
                changed |= staged(denoiser, true, chunk);
            }
            for chunk in chunks.by_ref().take(5) {
                changed |= staged(denoiser, false, chunk);
            }
            for chunk in chunks.by_ref().take(5) {
                l.copy_from_slice(chunk);
                r.copy_from_slice(chunk);
                denoiser.process_stereo_planar(l, r, false, params);
            }
            changed
        });

        assert!(
            changed_by_rnnoise,
            "RNNoise never altered the signal at {sr} Hz"
        );
        assert_eq!(
            ops, 0,
            "VoiceDenoiser made {ops} heap allocations/frees on a fresh RT thread at {sr} Hz"
        );
    }
}

struct Scenario {
    proc: TapDspProcessor,
    eq_only: GraphicEq,
    eq: AtomicEqParams,
    params: AtomicGainParams,
    meter: AtomicVuMeter,
    mono: Vec<f32>,
    stereo: Vec<f32>,
    surround: Vec<f32>,
    out_stereo: Vec<f32>,
    out_surround: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
}

#[test]
fn tap_dsp_processor_makes_zero_heap_ops_on_fresh_rt_thread() {
    const FRAMES: usize = 512;
    for sr in [48_000.0_f32, 44_100.0] {
        let mut gains = [0.0_f32; EQ_BAND_COUNT];
        gains[2] = 6.0;
        gains[7] = -4.0;
        let mono = voice_with_noise(FRAMES, sr, 7);
        let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s * 4.0, -s * 4.0]).collect();
        let surround: Vec<f32> = mono.iter().flat_map(|&s| [s * 4.0; 6]).collect();
        let state = Scenario {
            proc: TapDspProcessor::with_stereo(2.0, 0.3, false, sr),
            eq_only: GraphicEq::new(sr),
            eq: AtomicEqParams::new(true, &gains),
            params: AtomicGainParams::with_stereo(2.0, false, 0.3, false),
            meter: AtomicVuMeter::new(),
            mono,
            stereo,
            surround,
            out_stereo: vec![0.0_f32; FRAMES * 2],
            out_surround: vec![0.0_f32; FRAMES * 6],
            out_l: vec![0.0_f32; FRAMES],
            out_r: vec![0.0_f32; FRAMES],
        };

        let ((), ops) = heap_ops_on_fresh_thread(state, |st| {
            let Scenario {
                proc,
                eq_only,
                eq,
                params,
                meter,
                mono,
                stereo,
                surround,
                out_stereo,
                out_surround,
                out_l,
                out_r,
            } = st;
            for round in 0..6 {
                if round == 3 {
                    untracked(|| {
                        eq.set_band_db(2, -3.0);
                        eq.set_band_db(9, 9.0);
                        params.set_gain(0.8);
                    });
                }
                eq_only.sync_params(eq);
                for &s in mono.iter() {
                    let _ = eq_only.process_sample(0, s);
                }
                proc.process_interleaved(stereo, out_stereo, 2, params, eq, meter);
                proc.process_interleaved(surround, out_surround, 6, params, eq, meter);
                proc.process_planar(
                    &[&mono[..], &mono[..]],
                    &mut [&mut out_l[..], &mut out_r[..]],
                    params,
                    eq,
                    meter,
                );
                proc.process_planar(
                    &[&mono[..]],
                    &mut [&mut out_l[..], &mut out_r[..]],
                    params,
                    eq,
                    meter,
                );
                proc.sync_eq(eq);
                let mut peak = 0.0_f32;
                for &s in mono.iter() {
                    let gain = proc.next_gain(params.effective_target());
                    let (_, a, b) =
                        proc.process_stereo_frame(s, -s, gain, 0.8, 1.0, round % 2 == 0);
                    let (_, c) = proc.process_sample(0, s, gain);
                    peak = peak.max(a.abs()).max(b.abs()).max(c.abs());
                }
                let _ = proc.finish_buffer(peak, peak, peak, meter);
            }
        });

        assert_eq!(
            ops, 0,
            "TapDspProcessor made {ops} heap allocations/frees on a fresh RT thread at {sr} Hz"
        );
    }
}
