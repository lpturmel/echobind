use super::{
    ClientMetrics, DecodeQueue, DisplayFrame, DisplayFrameData, FrameNotifier, LatestFrame,
    SessionEvent,
};
use apple_cf::{
    cf::{CFDictionary, CFNumber, CFType},
    cm::{CMBlockBuffer, CMFormatDescription, CMSampleBuffer},
    raw,
};
use echobind_core::VideoCodec;
use std::{
    collections::BTreeMap,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use videotoolbox::{
    ffi::{kVTDecodeFrame_1xRealTimePlayback, kVTDecodeFrame_EnableAsynchronousDecompression},
    session::Codec,
    DecompressionSession,
};

const NAL_LENGTH_BYTES: usize = 4;

pub(super) fn supports_hardware_hevc() -> bool {
    DecompressionSession::is_hardware_decode_supported(Codec::HEVC)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_decoder(
    running: Arc<AtomicBool>,
    decode_queue: DecodeQueue,
    latest_frame: LatestFrame,
    metrics: Arc<ClientMetrics>,
    needs_keyframe: Arc<AtomicBool>,
    active_codec: Arc<AtomicU8>,
    events: mpsc::Sender<SessionEvent>,
    frame_notifier: FrameNotifier,
) -> Result<(), String> {
    if !DecompressionSession::is_hardware_decode_supported(Codec::H264)
        && !DecompressionSession::is_hardware_decode_supported(Codec::HEVC)
    {
        return Err("Apple hardware video decoding is not supported".to_owned());
    }

    let mut current_codec = super::codec_from_atomic(active_codec.load(Ordering::Acquire));
    let send_backend = |codec: VideoCodec| {
        let label = match codec {
            VideoCodec::H265 => "VideoToolbox hardware HEVC decoder · asynchronous",
            _ => "VideoToolbox hardware H.264 decoder · asynchronous",
        };
        let _ = events.send(SessionEvent::VideoBackend(label.to_owned()));
    };
    send_backend(current_codec);
    let mut decoder = None::<DecompressionSession>;
    let mut format_description = None::<CMFormatDescription>;
    let mut parameter_sets = None::<Vec<Vec<u8>>>;
    let decode_started = Arc::new(Mutex::new(BTreeMap::<i64, Instant>::new()));
    let mut decoder_generation = decode_queue.generation();

    while running.load(Ordering::Relaxed) {
        let Some((received, generation)) = decode_queue.pop_timeout(Duration::from_millis(20))
        else {
            continue;
        };
        let codec = super::codec_from_atomic(active_codec.load(Ordering::Acquire));
        // Use the generation popped with the frame (see DecodeQueue::pop_timeout).
        if generation != decoder_generation || codec != current_codec {
            decoder = None;
            format_description = None;
            parameter_sets = None;
            decode_started.lock().unwrap().clear();
            decoder_generation = generation;
            if codec != current_codec {
                current_codec = codec;
                send_backend(current_codec);
            }
        }
        // Reference-preserving catch-up: decode intact frames in order even
        // after a brief scheduling pause so we never destroy the reference
        // chain or trigger a blurry IDR recovery storm.
        let queue_elapsed = received.received_at.elapsed();
        metrics.decode_queue_us.fetch_add(
            queue_elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        metrics.decode_queue_samples.fetch_add(1, Ordering::Relaxed);
        let frame = received.frame;
        let nals = match annex_b_nals(&frame.payload) {
            Ok(nals) => nals,
            Err(error) => {
                mark_corrupt_frame(&metrics, &needs_keyframe, &error);
                continue;
            }
        };
        let extracted_ps = match current_codec {
            VideoCodec::H265 => hevc_parameter_sets(&nals),
            _ => h264_parameter_sets(&nals).map(|(sps, pps)| vec![sps, pps]),
        };
        if let Some(ps) = extracted_ps {
            let changed = parameter_sets.as_ref().is_none_or(|current| current != &ps);
            if changed {
                if !frame.is_keyframe {
                    needs_keyframe.store(true, Ordering::Release);
                    continue;
                }
                let description = match current_codec {
                    VideoCodec::H265 => create_hevc_format_description(&ps),
                    _ => create_format_description(&ps[0], &ps[1]),
                };
                let description = match description {
                    Ok(description) => description,
                    Err(error) => {
                        mark_corrupt_frame(&metrics, &needs_keyframe, &error);
                        continue;
                    }
                };
                let session = match create_decoder(
                    &description,
                    decode_queue.clone(),
                    decoder_generation,
                    latest_frame.clone(),
                    metrics.clone(),
                    needs_keyframe.clone(),
                    decode_started.clone(),
                    frame_notifier.clone(),
                ) {
                    Ok(session) => session,
                    Err(error) => {
                        mark_corrupt_frame(&metrics, &needs_keyframe, &error);
                        continue;
                    }
                };
                decoder = Some(session);
                format_description = Some(description);
                parameter_sets = Some(ps);
            }
        }

        let (Some(session), Some(description)) = (decoder.as_ref(), format_description.as_ref())
        else {
            needs_keyframe.store(true, Ordering::Release);
            continue;
        };
        let length_prefixed = match current_codec {
            VideoCodec::H265 => annex_b_to_hvcc(&nals),
            _ => annex_b_to_avcc(&nals),
        };
        let length_prefixed = match length_prefixed {
            Ok(data) => data,
            Err(error) => {
                mark_corrupt_frame(&metrics, &needs_keyframe, &error);
                continue;
            }
        };
        let sample = match create_sample_buffer(&length_prefixed, frame.timestamp_us, description) {
            Ok(sample) => sample,
            Err(error) => {
                mark_corrupt_frame(&metrics, &needs_keyframe, &error);
                continue;
            }
        };
        let timestamp_key = frame.timestamp_us.min(i64::MAX as u64) as i64;
        {
            let mut pending = decode_started.lock().unwrap();
            pending.insert(timestamp_key, Instant::now());
            while pending.len() > 16 {
                pending.pop_first();
            }
        }
        if let Err(error) = session.decode_with_options(
            &sample,
            kVTDecodeFrame_EnableAsynchronousDecompression | kVTDecodeFrame_1xRealTimePlayback,
            None,
        ) {
            decode_started.lock().unwrap().remove(&timestamp_key);
            metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
            needs_keyframe.store(true, Ordering::Release);
            decoder = None;
            format_description = None;
            parameter_sets = None;
            tracing::warn!("VideoToolbox rejected a video frame: {error}");
        }
    }

    if let Some(session) = decoder {
        let _ = session.wait_for_async_frames();
    }
    Ok(())
}

fn mark_corrupt_frame(metrics: &ClientMetrics, needs_keyframe: &AtomicBool, error: &str) {
    metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
    needs_keyframe.store(true, Ordering::Release);
    tracing::warn!("Discarding invalid H.264 frame: {error}");
}

#[allow(clippy::too_many_arguments)]
fn create_decoder(
    description: &CMFormatDescription,
    decode_queue: DecodeQueue,
    decoder_generation: u64,
    latest_frame: LatestFrame,
    metrics: Arc<ClientMetrics>,
    needs_keyframe: Arc<AtomicBool>,
    decode_started: Arc<Mutex<BTreeMap<i64, Instant>>>,
    frame_notifier: FrameNotifier,
) -> Result<DecompressionSession, String> {
    let pixel_format_key = unsafe {
        CFType::from_raw_retained(raw::kCVPixelBufferPixelFormatTypeKey.cast_mut().cast())
            .ok_or_else(|| "CoreVideo returned no pixel-format key".to_owned())?
    };
    let io_surface_key = unsafe {
        CFType::from_raw_retained(raw::kCVPixelBufferIOSurfacePropertiesKey.cast_mut().cast())
            .ok_or_else(|| "CoreVideo returned no IOSurface key".to_owned())?
    };
    let metal_compatibility_key = unsafe {
        CFType::from_raw_retained(raw::kCVPixelBufferMetalCompatibilityKey.cast_mut().cast())
            .ok_or_else(|| "CoreVideo returned no Metal-compatibility key".to_owned())?
    };
    let boolean_true = unsafe {
        CFType::from_raw_retained(raw::kCFBooleanTrue.cast_mut().cast())
            .ok_or_else(|| "CoreFoundation returned no true value".to_owned())?
    };
    let pixel_format = CFNumber::from_u64(u64::from(
        raw::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    ));
    let io_surface_properties = CFDictionary::from_pairs(&[]);
    let attributes = CFDictionary::from_pairs(&[
        (&pixel_format_key, &pixel_format),
        (&io_surface_key, &io_surface_properties),
        (&metal_compatibility_key, &boolean_true),
    ]);

    let decoder = DecompressionSession::new_with_image_buffer_attributes(
        description,
        Some(&attributes),
        move |decoded| {
            if decode_queue.generation() != decoder_generation {
                return;
            }
            let decode_elapsed = decode_started
                .lock()
                .unwrap()
                .remove(&decoded.presentation_time.0)
                .map(|started| started.elapsed());
            if decoded.status != 0 {
                tracing::warn!(
                    status = decoded.status,
                    flags = decoded.info_flags,
                    "VideoToolbox decode callback failed"
                );
                metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                needs_keyframe.store(true, Ordering::Release);
                return;
            }
            let Some(pixel_buffer) = decoded.image_buffer else {
                tracing::warn!(
                    flags = decoded.info_flags,
                    "VideoToolbox returned no pixel buffer"
                );
                metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let width = pixel_buffer.width();
            let height = pixel_buffer.height();
            if pixel_buffer.pixel_format() != raw::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                || pixel_buffer.plane_count() != 2
                || pixel_buffer.io_surface().is_none()
            {
                tracing::warn!(
                    format = pixel_buffer.pixel_format(),
                    planes = pixel_buffer.plane_count(),
                    "VideoToolbox returned an incompatible pixel buffer"
                );
                metrics.dropped_frames.fetch_add(1, Ordering::Relaxed);
                needs_keyframe.store(true, Ordering::Release);
                return;
            }
            *latest_frame.lock().unwrap() = Some(DisplayFrame {
                width,
                height,
                data: DisplayFrameData::Nv12(pixel_buffer),
                published_at: std::time::Instant::now(),
            });
            frame_notifier();
            metrics.decoded_frames.fetch_add(1, Ordering::Relaxed);
            if let Some(elapsed) = decode_elapsed {
                metrics.decode_us.fetch_add(
                    elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
                    Ordering::Relaxed,
                );
                metrics.decode_samples.fetch_add(1, Ordering::Relaxed);
            }
        },
    )
    .map_err(|error| format!("Unable to create VideoToolbox decoder: {error}"))?;
    decoder
        .set_real_time(true)
        .map_err(|error| format!("Unable to enable real-time VideoToolbox decode: {error}"))?;
    Ok(decoder)
}

fn create_hevc_format_description(sets: &[Vec<u8>]) -> Result<CMFormatDescription, String> {
    let pointers: Vec<*const u8> = sets.iter().map(|s| s.as_ptr()).collect();
    let sizes: Vec<usize> = sets.iter().map(Vec::len).collect();
    let mut description: raw::CMFormatDescriptionRef = ptr::null();
    let status = unsafe {
        raw::CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            raw::kCFAllocatorDefault,
            pointers.len(),
            pointers.as_ptr(),
            sizes.as_ptr(),
            NAL_LENGTH_BYTES as i32,
            ptr::null(),
            &mut description,
        )
    };
    if status != 0 || description.is_null() {
        return Err(format!(
            "Unable to create HEVC format description (status {status})"
        ));
    }
    CMFormatDescription::from_raw(description.cast_mut().cast())
        .ok_or_else(|| "CoreMedia returned no HEVC format description".to_owned())
}

fn create_format_description(sps: &[u8], pps: &[u8]) -> Result<CMFormatDescription, String> {
    let pointers = [sps.as_ptr(), pps.as_ptr()];
    let sizes = [sps.len(), pps.len()];
    let mut description: raw::CMFormatDescriptionRef = ptr::null();
    let status = unsafe {
        raw::CMVideoFormatDescriptionCreateFromH264ParameterSets(
            raw::kCFAllocatorDefault,
            pointers.len(),
            pointers.as_ptr(),
            sizes.as_ptr(),
            NAL_LENGTH_BYTES as i32,
            &mut description,
        )
    };
    if status != 0 || description.is_null() {
        return Err(format!(
            "Unable to create H.264 format description (status {status})"
        ));
    }
    CMFormatDescription::from_raw(description.cast_mut().cast())
        .ok_or_else(|| "CoreMedia returned no H.264 format description".to_owned())
}

fn create_sample_buffer(
    avcc: &[u8],
    timestamp_us: u64,
    description: &CMFormatDescription,
) -> Result<CMSampleBuffer, String> {
    let block = CMBlockBuffer::create(avcc)
        .ok_or_else(|| "Unable to allocate compressed H.264 buffer".to_owned())?;
    let timestamp_value = timestamp_us.min(i64::MAX as u64) as i64;
    let timing = raw::CMSampleTimingInfo {
        duration: unsafe { raw::kCMTimeInvalid },
        presentationTimeStamp: unsafe { raw::CMTimeMake(timestamp_value, 1_000_000) },
        decodeTimeStamp: unsafe { raw::kCMTimeInvalid },
    };
    let size = avcc.len();
    let mut sample: raw::CMSampleBufferRef = ptr::null_mut();
    let status = unsafe {
        raw::CMSampleBufferCreateReady(
            raw::kCFAllocatorDefault,
            block.as_ptr().cast(),
            description.as_ptr().cast(),
            1,
            1,
            &timing,
            1,
            &size,
            &mut sample,
        )
    };
    if status != 0 || sample.is_null() {
        return Err(format!(
            "Unable to create compressed H.264 sample (status {status})"
        ));
    }
    CMSampleBuffer::from_raw(sample.cast())
        .ok_or_else(|| "CoreMedia returned no H.264 sample buffer".to_owned())
}

fn hevc_parameter_sets(nals: &[&[u8]]) -> Option<Vec<Vec<u8>>> {
    let vps = nals
        .iter()
        .find(|nal| nal.first().is_some_and(|h| (h >> 1) & 0x3f == 32))?;
    let sps = nals
        .iter()
        .find(|nal| nal.first().is_some_and(|h| (h >> 1) & 0x3f == 33))?;
    let pps = nals
        .iter()
        .find(|nal| nal.first().is_some_and(|h| (h >> 1) & 0x3f == 34))?;
    Some(vec![vps.to_vec(), sps.to_vec(), pps.to_vec()])
}

fn annex_b_to_hvcc(nals: &[&[u8]]) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    for nal in nals {
        let nal_type = (nal[0] >> 1) & 0x3f;
        if matches!(nal_type, 32..=35) {
            continue;
        }
        let length = u32::try_from(nal.len())
            .map_err(|_| "HEVC NAL unit exceeds HVCC limits".to_owned())?;
        output.extend_from_slice(&length.to_be_bytes());
        output.extend_from_slice(nal);
    }
    if output.is_empty() {
        return Err("HEVC frame contains no decodable NAL units".to_owned());
    }
    Ok(output)
}

fn h264_parameter_sets(nals: &[&[u8]]) -> Option<(Vec<u8>, Vec<u8>)> {
    let sps = nals
        .iter()
        .find(|nal| nal.first().is_some_and(|header| header & 0x1f == 7))?;
    let pps = nals
        .iter()
        .find(|nal| nal.first().is_some_and(|header| header & 0x1f == 8))?;
    Some((sps.to_vec(), pps.to_vec()))
}

fn annex_b_to_avcc(nals: &[&[u8]]) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    for nal in nals {
        let nal_type = nal[0] & 0x1f;
        if matches!(nal_type, 7..=9) {
            continue;
        }
        let length = u32::try_from(nal.len())
            .map_err(|_| "H.264 NAL unit exceeds AVCC limits".to_owned())?;
        output.extend_from_slice(&length.to_be_bytes());
        output.extend_from_slice(nal);
    }
    if output.is_empty() {
        return Err("H.264 frame contains no decodable NAL units".to_owned());
    }
    Ok(output)
}

fn annex_b_nals(data: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut nals = Vec::new();
    let Some((mut position, mut prefix_len)) = find_start_code(data, 0) else {
        return Err("H.264 frame is not Annex B".to_owned());
    };
    loop {
        let nal_start = position + prefix_len;
        let next = find_start_code(data, nal_start);
        let nal_end = next.map_or(data.len(), |(next_position, _)| next_position);
        if nal_end > nal_start {
            nals.push(&data[nal_start..nal_end]);
        }
        let Some((next_position, next_prefix_len)) = next else {
            break;
        };
        position = next_position;
        prefix_len = next_prefix_len;
    }
    if nals.is_empty() {
        Err("H.264 frame contains no NAL units".to_owned())
    } else {
        Ok(nals)
    }
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut position = from;
    while position + 3 <= data.len() {
        if data[position..].starts_with(&[0, 0, 1]) {
            return Some((position, 3));
        }
        if position + 4 <= data.len() && data[position..].starts_with(&[0, 0, 0, 1]) {
            return Some((position, 4));
        }
        position += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_annex_b_and_builds_avcc() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        let nals = annex_b_nals(&data).unwrap();
        assert_eq!(nals.len(), 3);
        assert_eq!(
            h264_parameter_sets(&nals).unwrap(),
            (vec![0x67, 1, 2], vec![0x68, 3])
        );
        assert_eq!(
            annex_b_to_avcc(&nals).unwrap(),
            vec![0, 0, 0, 3, 0x65, 4, 5]
        );
    }

    fn expected_bench_luma_y(width: u32, height: u32, variant: u32, full_range: bool) -> Vec<u8> {
        let mut y_plane = vec![0u8; (width * height) as usize];
        let sx = variant.wrapping_mul(19);
        let sy = variant.wrapping_mul(13);
        for y in 0..height {
            let row = (y * width) as usize;
            let wy = y.wrapping_add(sy);
            let dark_grad = ((y * 72) / height) as u8;
            for x in 0..width {
                let wx = x.wrapping_add(sx);
                let mut h = wx.wrapping_mul(374761393) ^ wy.wrapping_mul(668265263);
                h = (h ^ (h >> 13)).wrapping_mul(1274126177);
                let grain = ((h >> 24) & 0x1F) as u8;
                let tile = if ((wx / 32) ^ (wy / 32)) & 1 == 0 { 16u8 } else { 0u8 };
                let mut r = dark_grad.saturating_add(tile).saturating_add(grain);
                let mut g = (dark_grad / 2).saturating_add(tile / 2).saturating_add(grain);
                let mut b = (dark_grad / 2 + 12).saturating_add(grain);

                let bx = (wx % 256) as i32;
                let by = (wy % 144) as i32;
                if (bx == 10 || bx == 12 || bx == 16 || by == 20) && bx < 120 && by < 48 {
                    r = 240;
                    g = 235;
                    b = 220;
                } else if (140..210).contains(&bx) && (40..110).contains(&by) {
                    if bx == 140 || bx == 209 || by == 40 || by == 109 {
                        r = 12;
                        g = 12;
                        b = 12;
                    } else if ((bx + by) / 4) % 2 == 0 {
                        r = 225;
                        g = 90;
                        b = 60;
                    } else {
                        r = 60;
                        g = 175;
                        b = 235;
                    }
                }
                // BT.709 luma
                let y_full = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
                let y_val = if full_range {
                    y_full.round().clamp(0.0, 255.0) as u8
                } else {
                    (16.0 + y_full * (219.0 / 255.0)).round().clamp(16.0, 235.0) as u8
                };
                y_plane[row + x as usize] = y_val;
            }
        }
        y_plane
    }

    #[test]
    #[ignore = "real Mac VideoToolbox 3440x1440@100fps LAN receiver + PSNR benchmark"]
    fn videotoolbox_3440x1440_100fps_lan_bench() {
        use echobind_core::{
            protocol::{Packet, MAX_DATAGRAM_SIZE},
            video::VideoReassembler,
        };
        use std::net::UdpSocket;
        use std::sync::atomic::AtomicU64;

        let port: u16 = std::env::var("ECHOBIND_BENCH_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30139);
        let full_range = std::env::var("ECHOBIND_BENCH_FULL_RANGE").as_deref() == Ok("1");
        let width = 3440u32;
        let height = 1440u32;

        // Precompute ground-truth Y planes for the 16 variants.
        let refs: Vec<Vec<u8>> = (0..16)
            .map(|v| expected_bench_luma_y(width, height, v, full_range))
            .collect();

        let socket = UdpSocket::bind(("0.0.0.0", port)).expect("bind bench receiver");
        let _ = super::super::configure_socket_buffers(&socket, 8 * 1024 * 1024);
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        eprintln!("MAC_BENCH_READY port={port}");

        let running = Arc::new(AtomicBool::new(true));
        let decode_queue = DecodeQueue::new();
        let latest_frame: LatestFrame = Arc::new(Mutex::new(None));
        let metrics = Arc::new(ClientMetrics::default());
        let needs_keyframe = Arc::new(AtomicBool::new(false));
        let (event_tx, _event_rx) = mpsc::channel();
        let decoded_samples: Arc<Mutex<Vec<(usize, f64)>>> = Arc::new(Mutex::new(Vec::new()));
        let decoded_count = Arc::new(AtomicU64::new(0));
        let last_decode_at = Arc::new(Mutex::new(None::<Instant>));
        let max_gap_us = Arc::new(AtomicU64::new(0));

        let lf = latest_frame.clone();
        let ds = decoded_samples.clone();
        let dc = decoded_count.clone();
        let lda = last_decode_at.clone();
        let mgu = max_gap_us.clone();
        let refs_arc = Arc::new(refs);
        let frame_notifier: FrameNotifier = Arc::new(move || {
            let now = Instant::now();
            {
                let mut prev = lda.lock().unwrap();
                if let Some(p) = *prev {
                    let gap = now.saturating_duration_since(p).as_micros() as u64;
                    mgu.fetch_max(gap, Ordering::Relaxed);
                }
                *prev = Some(now);
            }
            let idx = dc.fetch_add(1, Ordering::Relaxed) as usize;
            let Some(frame) = lf.lock().unwrap().take() else {
                return;
            };
            // Measure PSNR on startup IDR (0), steady motion (20, 60, 100), recovery IDR (150), and post-recovery (155, 220).
            if matches!(idx, 0 | 20 | 60 | 100 | 150 | 155 | 220) {
                if let DisplayFrameData::Nv12(pb) = frame.data {
                    let lock_status = unsafe {
                        apple_cf::raw::CVPixelBufferLockBaseAddress(pb.as_ptr().cast(), 1)
                    };
                    if lock_status == 0 {
                        let bpr = pb.bytes_per_row_of_plane(0);
                        let h = pb.height_of_plane(0);
                        let w = pb.width_of_plane(0);
                        let ptr = unsafe {
                            apple_cf::raw::CVPixelBufferGetBaseAddressOfPlane(
                                pb.as_ptr().cast(),
                                0,
                            )
                        } as *const u8;
                        if !ptr.is_null() && w == width as usize && h == height as usize {
                            let ref_y = &refs_arc[idx % 16];
                            let mut mse_sum = 0.0f64;
                            for row in 0..h {
                                let src_row = unsafe { std::slice::from_raw_parts(ptr.add(row * bpr), w) };
                                let ref_row = &ref_y[row * w..(row + 1) * w];
                                for (&a, &b) in src_row.iter().zip(ref_row.iter()) {
                                    let d = f64::from(a) - f64::from(b);
                                    mse_sum += d * d;
                                }
                            }
                            let mse = mse_sum / (w * h) as f64;
                            let psnr = if mse <= 1e-9 {
                                99.0
                            } else {
                                10.0 * (255.0f64 * 255.0 / mse).log10()
                            };
                            ds.lock().unwrap().push((idx, psnr));
                        }
                        unsafe {
                            apple_cf::raw::CVPixelBufferUnlockBaseAddress(pb.as_ptr().cast(), 1);
                        }
                    }
                }
            }
        });

        let codec = match std::env::var("ECHOBIND_BENCH_CODEC")
            .unwrap_or_else(|_| "h265".to_owned())
            .to_ascii_lowercase()
            .as_str()
        {
            "h264" => VideoCodec::H264,
            _ => VideoCodec::H265,
        };
        let active_codec = Arc::new(AtomicU8::new(super::super::codec_to_atomic(codec)));
        let dec_running = running.clone();
        let dec_queue = decode_queue.clone();
        let dec_latest = latest_frame.clone();
        let dec_metrics = metrics.clone();
        let dec_nk = needs_keyframe.clone();
        let dec_codec = active_codec.clone();
        let dec_handle = std::thread::spawn(move || {
            let _ = run_decoder(
                dec_running,
                dec_queue,
                dec_latest,
                dec_metrics,
                dec_nk,
                dec_codec,
                event_tx,
                frame_notifier,
            );
        });

        let mut reassembler = VideoReassembler::new(8, Duration::from_millis(100));
        let mut buf = [0u8; MAX_DATAGRAM_SIZE];
        let mut rx_frames = 0u64;
        let mut overflow_drops = 0u64;
        let mut expired_frames = 0u64;
        let mut first_rx = None::<Instant>;
        let mut last_rx = Instant::now();
        let start_wait = Instant::now();

        while start_wait.elapsed() < Duration::from_secs(20) {
            expired_frames += reassembler.expire_stale() as u64;
            match socket.recv(&mut buf) {
                Ok(n) => {
                    last_rx = Instant::now();
                    if first_rx.is_none() {
                        first_rx = Some(last_rx);
                    }
                    match Packet::try_from(&buf[..n]) {
                        Ok(Packet::Video(frag)) => {
                            if let Ok(Some(frame)) = reassembler.push(frag) {
                                rx_frames += 1;
                                let pushed = decode_queue.push(super::super::ReceivedVideoFrame {
                                    frame,
                                    received_at: Instant::now(),
                                });
                                if !matches!(pushed, super::super::DecodeQueuePush::Queued) {
                                    overflow_drops += 1;
                                }
                            }
                        }
                        Ok(Packet::Goodbye) => break,
                        _ => {}
                    }
                }
                Err(_) => {
                    if first_rx.is_some() && last_rx.elapsed() > Duration::from_secs(2) {
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
        running.store(false, Ordering::Release);
        let _ = dec_handle.join();

        let elapsed = first_rx.map_or(0.0, |t| last_rx.saturating_duration_since(t).as_secs_f64());
        let decoded = metrics.decoded_frames.load(Ordering::Relaxed);
        let decode_samples = metrics.decode_samples.load(Ordering::Relaxed);
        let decode_ms = if decode_samples > 0 {
            metrics.decode_us.load(Ordering::Relaxed) as f64 / decode_samples as f64 / 1000.0
        } else {
            0.0
        };
        let dq_samples = metrics.decode_queue_samples.load(Ordering::Relaxed);
        let dq_ms = if dq_samples > 0 {
            metrics.decode_queue_us.load(Ordering::Relaxed) as f64 / dq_samples as f64 / 1000.0
        } else {
            0.0
        };
        let psnrs = decoded_samples.lock().unwrap();
        eprintln!(
            "MAC_BENCH codec={:?} elapsed={:.3}s rx_frames={} decoded={} decoded_fps={:.2} expired={} overflow_drops={} decode_queue_ms={:.2} decode_ms={:.2} max_gap_ms={:.2} psnr_db={:?}",
            codec,
            elapsed,
            rx_frames,
            decoded,
            if elapsed > 0.0 { decoded as f64 / elapsed } else { 0.0 },
            expired_frames,
            overflow_drops,
            dq_ms,
            decode_ms,
            max_gap_us.load(Ordering::Relaxed) as f64 / 1000.0,
            *psnrs,
        );
    }

    #[test]
    fn extracts_hevc_parameter_sets_and_converts_annex_b_to_hvcc() {
        // NAL types: VPS=32 (0x40,0x01), SPS=33 (0x42,0x01), PPS=34 (0x44,0x01), IDR_W_RADL=19 (0x26,0x01)
        let vps: &[u8] = &[0x40, 0x01, 0x0c, 0x01];
        let sps: &[u8] = &[0x42, 0x01, 0x01, 0x60];
        let pps: &[u8] = &[0x44, 0x01, 0xc1, 0x72];
        let idr: &[u8] = &[0x26, 0x01, 0xaa, 0xbb, 0xcc];
        let mut annex_b = Vec::new();
        for nal in [vps, sps, pps, idr] {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        let nals = annex_b_nals(&annex_b).unwrap();
        let ps = hevc_parameter_sets(&nals).expect("must extract VPS+SPS+PPS");
        assert_eq!(ps, vec![vps.to_vec(), sps.to_vec(), pps.to_vec()]);
        let hvcc = annex_b_to_hvcc(&nals).expect("must emit VCL IDR length-prefixed");
        assert_eq!(hvcc[..4], (idr.len() as u32).to_be_bytes());
        assert_eq!(&hvcc[4..], idr);
    }
}
