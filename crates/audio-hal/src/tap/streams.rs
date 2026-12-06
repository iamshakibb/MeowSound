use std::ffi::c_void;

use cidre::core_audio as ca;

use crate::device::{AudioObjectGetPropertyData, stream_layout};
use crate::error::{HalError, Result};

use super::lifecycle::AudioObjectSetPropertyData;

/// `kAudioStreamTerminalTypeUnknown`: what a process tap's stream reports on the aggregate, while
/// the aggregate's hardware streams carry their sub-device stream's terminal type.
const STREAM_TERMINAL_UNKNOWN: u32 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InputStreamDesc {
    channels: u32,
    /// `kAudioStreamPropertyTerminalType`, or `None` when it could not be read.
    terminal: Option<u32>,
}

/// Input-scope `kAudioDevicePropertyStreams` object IDs of `dev`, in stream-configuration order.
fn input_stream_ids(dev: ca::Device) -> Option<Vec<u32>> {
    let addr = ca::PropSelector::DEVICE_STREAMS.addr(ca::PropScope::INPUT, ca::PropElement::MAIN);
    let size = dev.prop_size(&addr).ok()?;
    let mut ids = vec![0u32; size as usize / std::mem::size_of::<u32>()];
    if ids.is_empty() {
        return Some(ids);
    }
    let mut io_size = std::mem::size_of_val(ids.as_slice()) as u32;
    // SAFETY: `ids` provides `io_size` writable bytes of `AudioStreamID` (`u32`) storage, and Core
    // Audio reports the bytes actually written back through `io_size`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev.0.0,
            std::ptr::addr_of!(addr),
            0,
            std::ptr::null(),
            std::ptr::addr_of_mut!(io_size),
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return None;
    }
    ids.truncate(io_size as usize / std::mem::size_of::<u32>());
    Some(ids)
}

/// Channel count and terminal type of every input stream of `dev`, or `None` if the stream
/// configuration cannot be read. Terminal types are `None` when the stream objects cannot be
/// matched one-to-one with the configuration's buffers.
pub(super) fn input_stream_descs(dev: ca::Device) -> Option<Vec<InputStreamDesc>> {
    let channels = stream_layout(dev, ca::PropScope::INPUT)?;
    let ids = input_stream_ids(dev).filter(|ids| ids.len() == channels.len());
    Some(
        channels
            .iter()
            .enumerate()
            .map(|(idx, &ch)| InputStreamDesc {
                channels: ch,
                terminal: ids.as_ref().and_then(|ids| {
                    ca::Obj(ids[idx])
                        .prop::<u32>(&ca::PropSelector::STREAM_TERMINAL_TYPE.global_addr())
                        .ok()
                }),
            })
            .collect(),
    )
}

/// Concatenated input stream descriptions of the hardware sub-devices, in aggregate order, or
/// `None` if any member's input layout cannot be read.
pub(super) fn hardware_input_layout(devs: &[ca::Device]) -> Option<Vec<InputStreamDesc>> {
    let mut all = Vec::new();
    for &dev in devs {
        all.extend(input_stream_descs(dev)?);
    }
    Some(all)
}

/// Locates the tap's input streams only when the hardware input layout read right after aggregate
/// creation matches the snapshot taken before it, so a sub-device that gained or lost input
/// streams in between can never be mistaken for the tap.
pub(super) fn locate_tap_input_streams_if_stable(
    hw_before: Option<&[InputStreamDesc]>,
    hw_after: Option<&[InputStreamDesc]>,
    agg_inputs: Option<&[InputStreamDesc]>,
) -> Option<(usize, usize)> {
    if hw_before? != hw_after? {
        return None;
    }
    locate_tap_input_streams(hw_before, agg_inputs)
}

/// Locates the tap's input streams `(start, count)` inside the aggregate's input stream list.
///
/// The aggregate must expose exactly the hardware sub-devices' input streams (same order and
/// channel counts) followed by at least one tap stream, no trailing stream may report a known
/// (hardware) terminal type, and the split must be provable:
/// - if no trailing stream has a channel count found among the hardware streams, channel counts
///   alone tell tap and hardware streams apart;
/// - otherwise (e.g. a stereo microphone next to the stereo tap) every hardware stream must report
///   a known terminal type mirrored by its aggregate stream, and every trailing stream the
///   unknown terminal type a tap reports.
///
/// The aggregate republishes sub-device streams as its own stream objects, so object IDs cannot
/// prove provenance. Unknown layouts and anything unproven return `None` so the caller fails
/// closed instead of risking enabling a microphone.
fn locate_tap_input_streams(
    hw_inputs: Option<&[InputStreamDesc]>,
    agg_inputs: Option<&[InputStreamDesc]>,
) -> Option<(usize, usize)> {
    let (hw, agg) = (hw_inputs?, agg_inputs?);
    if agg.len() <= hw.len() {
        return None;
    }
    let (agg_hw, agg_tap) = agg.split_at(hw.len());
    if agg_tap
        .iter()
        .any(|s| s.channels == 0 || s.terminal.is_some_and(|t| t != STREAM_TERMINAL_UNKNOWN))
        || agg_hw.iter().zip(hw).any(|(a, h)| a.channels != h.channels)
    {
        return None;
    }
    let counts_ambiguous = agg_tap
        .iter()
        .any(|t| hw.iter().any(|h| h.channels == t.channels));
    let terminals_prove_split = || {
        agg_tap
            .iter()
            .all(|t| t.terminal == Some(STREAM_TERMINAL_UNKNOWN))
            && agg_hw.iter().zip(hw).all(|(a, h)| {
                h.terminal
                    .is_some_and(|ht| ht != STREAM_TERMINAL_UNKNOWN && a.terminal == Some(ht))
            })
    };
    (!counts_ambiguous || terminals_prove_split()).then_some((hw.len(), agg_tap.len()))
}

/// `kAudioDevicePropertyIOProcStreamUsage` flags enabling only `[tap_start, tap_start + tap_count)`.
pub(super) fn tap_only_stream_usage(
    total_streams: usize,
    tap_start: usize,
    tap_count: usize,
) -> Vec<u32> {
    (0..total_streams)
        .map(|idx| u32::from(idx >= tap_start && idx - tap_start < tap_count))
        .collect()
}

/// Disables all non-tap hardware input streams on the aggregate device via
/// `kAudioDevicePropertyIOProcStreamUsage` so duplex headsets/interfaces never open
/// their microphone or pollute the IOProc input buffer list.
pub(super) fn configure_tap_only_input_stream_usage(
    agg_device_id: u32,
    io_proc_id: *mut c_void,
    stream_enabled: &[u32],
) -> Result<()> {
    let total_input_streams = stream_enabled.len();
    if total_input_streams == 0 {
        return Ok(());
    }
    let ptr_size = std::mem::size_of::<*mut c_void>();
    let u32_size = std::mem::size_of::<u32>();
    let header_size = ptr_size + u32_size;
    let total_size = header_size + std::mem::size_of_val(stream_enabled);
    let mut storage = vec![0u64; total_size.div_ceil(std::mem::size_of::<u64>())];
    let base_ptr = storage.as_mut_ptr().cast::<u8>();

    // SAFETY: `storage` is 8-byte aligned and sized >= `total_size` for the flexible
    // C struct `AudioHardwareIOProcStreamUsage`; all writes stay within `total_size`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (io_proc_id as usize).to_ne_bytes().as_ptr(),
            base_ptr,
            ptr_size,
        );
        std::ptr::copy_nonoverlapping(
            (total_input_streams as u32).to_ne_bytes().as_ptr(),
            base_ptr.add(ptr_size),
            u32_size,
        );
        for (idx, &enabled) in stream_enabled.iter().enumerate() {
            std::ptr::copy_nonoverlapping(
                enabled.to_ne_bytes().as_ptr(),
                base_ptr.add(header_size + idx * u32_size),
                u32_size,
            );
        }
    }

    let addr = ca::PropAddr {
        selector: ca::PropSelector(u32::from_be_bytes(*b"suse")),
        scope: ca::PropScope::INPUT,
        element: ca::PropElement::MAIN,
    };
    // SAFETY: Passes properly constructed `AudioHardwareIOProcStreamUsage` buffer of `total_size`.
    let status = unsafe {
        AudioObjectSetPropertyData(
            agg_device_id,
            std::ptr::addr_of!(addr),
            0,
            std::ptr::null(),
            total_size as u32,
            base_ptr.cast(),
        )
    };
    if status != 0 {
        return Err(HalError::from_status(
            status,
            "AudioObjectSetPropertyData(IOProcStreamUsage)",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIC: u32 = 0x0201;

    fn streams(channels: &[u32]) -> Vec<InputStreamDesc> {
        channels
            .iter()
            .map(|&channels| InputStreamDesc {
                channels,
                terminal: None,
            })
            .collect()
    }

    fn typed(streams: &[(u32, u32)]) -> Vec<InputStreamDesc> {
        streams
            .iter()
            .map(|&(channels, terminal)| InputStreamDesc {
                channels,
                terminal: Some(terminal),
            })
            .collect()
    }

    fn locate(hw: Option<&[u32]>, agg: Option<&[u32]>) -> Option<(usize, usize)> {
        let hw = hw.map(streams);
        let agg = agg.map(streams);
        locate_tap_input_streams(hw.as_deref(), agg.as_deref())
    }

    #[test]
    fn tap_streams_located_only_when_channel_counts_prove_the_split() {
        // Duplex headset (1 mono mic stream) + stereo tap.
        assert_eq!(locate(Some(&[1]), Some(&[1, 2])), Some((1, 1)));
        // Output-only hardware reports an empty input layout.
        assert_eq!(locate(Some(&[]), Some(&[2])), Some((0, 1)));
        // MacBook microphone (3 channels) + stereo tap.
        assert_eq!(locate(Some(&[3]), Some(&[3, 2])), Some((1, 1)));
        assert_eq!(locate(Some(&[1]), None), None);
        assert_eq!(locate(Some(&[1]), Some(&[2, 1])), None);
        assert_eq!(locate(Some(&[1, 1]), Some(&[1, 1])), None);
        assert_eq!(locate(Some(&[1]), Some(&[1, 0])), None);
        assert_eq!(locate(Some(&[]), Some(&[])), None);
    }

    #[test]
    fn unknown_hardware_layout_fails_closed() {
        assert_eq!(locate(None, Some(&[2])), None);
        assert_eq!(locate(None, Some(&[1, 2])), None);
    }

    #[test]
    fn equal_channel_counts_fail_closed_without_terminal_proof() {
        // Stereo microphone + stereo tap: `[2, 2]` cannot tell which stream is the tap.
        assert_eq!(locate(Some(&[2]), Some(&[2, 2])), None);
        assert_eq!(locate(Some(&[2, 1]), Some(&[2, 1, 2])), None);
        let hw = typed(&[(2, MIC)]);
        let partially_read = [
            typed(&[(2, MIC)])[0],
            InputStreamDesc {
                channels: 2,
                terminal: None,
            },
        ];
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&partially_read)),
            None
        );
    }

    #[test]
    fn terminal_types_disambiguate_equal_channel_counts() {
        let hw = typed(&[(2, MIC)]);
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&typed(&[(2, MIC), (2, 0)]))),
            Some((1, 1))
        );
        // Tap placed first: the trailing stream carries the microphone terminal type.
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&typed(&[(2, 0), (2, MIC)]))),
            None
        );
        // A hardware stream of unknown terminal type is indistinguishable from the tap.
        let unknown_hw = typed(&[(2, 0)]);
        assert_eq!(
            locate_tap_input_streams(Some(&unknown_hw), Some(&typed(&[(2, 0), (2, 0)]))),
            None
        );
        // The aggregate must mirror the hardware stream's terminal type.
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&typed(&[(2, 0x0202), (2, 0)]))),
            None
        );
        let stacked = typed(&[(2, MIC), (1, 0x0402)]);
        assert_eq!(
            locate_tap_input_streams(
                Some(&stacked),
                Some(&typed(&[(2, MIC), (1, 0x0402), (2, 0)]))
            ),
            Some((2, 1))
        );
    }

    #[test]
    fn trailing_stream_with_a_hardware_terminal_type_is_never_classified_as_tap() {
        // Output device gained a stereo microphone after its input layout was sampled empty.
        let agg = typed(&[(2, MIC), (2, 0)]);
        assert_eq!(locate_tap_input_streams(Some(&[]), Some(&agg)), None);
        assert_eq!(
            locate_tap_input_streams(Some(&[]), Some(&typed(&[(1, MIC), (2, 0)]))),
            None
        );
        assert_eq!(
            locate_tap_input_streams(Some(&[]), Some(&typed(&[(2, 0)]))),
            Some((0, 1))
        );
    }

    #[test]
    fn hardware_input_layout_change_across_aggregate_creation_fails_closed() {
        let empty: [InputStreamDesc; 0] = [];
        let gained = typed(&[(2, MIC)]);
        let untyped_agg = streams(&[2, 2]);
        assert_eq!(locate(Some(&[]), Some(&[2, 2])), Some((0, 2)));
        assert_eq!(
            locate_tap_input_streams_if_stable(Some(&empty), Some(&gained), Some(&untyped_agg)),
            None
        );
        assert_eq!(
            locate_tap_input_streams_if_stable(Some(&empty), None, Some(&untyped_agg)),
            None
        );
        assert_eq!(
            locate_tap_input_streams_if_stable(None, None, Some(&streams(&[2]))),
            None
        );
        let headset = typed(&[(1, MIC)]);
        assert_eq!(
            locate_tap_input_streams_if_stable(
                Some(&headset),
                Some(&headset),
                Some(&typed(&[(1, MIC), (2, 0)]))
            ),
            Some((1, 1))
        );
        assert_eq!(
            locate_tap_input_streams_if_stable(Some(&empty), Some(&empty), Some(&streams(&[2]))),
            Some((0, 1))
        );
    }

    #[test]
    fn stream_usage_enables_only_the_tap_range() {
        assert_eq!(tap_only_stream_usage(3, 2, 1), vec![0, 0, 1]);
        assert_eq!(tap_only_stream_usage(4, 1, 2), vec![0, 1, 1, 0]);
        assert_eq!(tap_only_stream_usage(1, 0, 1), vec![1]);
    }
}
