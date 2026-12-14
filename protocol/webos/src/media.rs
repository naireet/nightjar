//! The stream's decoder and audio output on the TV: video frames go to NDL as they are, Opus is
//! decoded to PCM and fed to the same NDL load, so both play on one clock.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use nightjar_core::control::HdrMetadata;
use nightjar_core::sdp::{
    AudioConfiguration, VIDEO_FORMAT_MASK_AV1, VIDEO_FORMAT_MASK_H264, VIDEO_FORMAT_MASK_H265,
};
use nightjar_core::session::{
    AudioRenderer, AudioSetup, DecodeStatus, VideoDecoder, VideoSetup,
};
use nightjar_core::video::{Frame, FrameType};

use crate::logf;
use crate::ndl::{self, HdrInfo};
use crate::opus;
use crate::start_check;

/// What a stretch of frames took on their way to the TV, for the statistics: each stage Nightjar
/// can see, from the host's own report to NDL taking the frame.
#[derive(Default)]
pub struct Timing {
    pub frames: u32,
    /// The host's capture to send of each frame that reports it, in 1/10 ms.
    pub host: Vec<u16>,
    /// The frame's first packet to its last: its transfer over the network.
    pub arrive_us: u64,
    pub arrive_max_us: u64,
    /// The frame complete to its hand-off: Nightjar's queue.
    pub queue_us: u64,
    pub queue_max_us: u64,
    /// The hand-off itself (`NDL_DirectVideoPlay`), which blocks while NDL is full.
    pub submit_us: u64,
    pub submit_max_us: u64,
    pub bytes: u64,
    pub bytes_max: u64,
}

/// A stretch of [`Timing`] in milliseconds and kilobytes.
pub struct Summary {
    /// The host's capture to send: average and 95th percentile, where the host reports it.
    pub host: Option<(f32, f32)>,
    /// A frame's transfer, first packet to last: average and most.
    pub arrive: (f32, f32),
    /// Nightjar's queue and the hand-off to NDL together: average and most.
    pub handoff: (f32, f32),
    /// Average time `NDL_DirectVideoPlay` blocked accepting a frame, in milliseconds.
    pub submit_avg_ms: f32,
    /// The frames' size: average and most.
    pub kb: (f32, f32),
}

impl Timing {
    pub fn summary(&self) -> Option<Summary> {
        if self.frames == 0 {
            return None;
        }
        let n = self.frames as f32;
        let ms = |us: u64| us as f32 / 1000.0;
        let host = (!self.host.is_empty()).then(|| {
            let mut sorted = self.host.clone();
            sorted.sort_unstable();
            let avg = sorted.iter().map(|&v| f32::from(v)).sum::<f32>() / sorted.len() as f32 / 10.0;
            let p95 = f32::from(sorted[(sorted.len() * 95 / 100).min(sorted.len() - 1)]) / 10.0;
            (avg, p95)
        });
        Some(Summary {
            host,
            arrive: (ms(self.arrive_us) / n, ms(self.arrive_max_us)),
            handoff: (
                ms(self.queue_us + self.submit_us) / n,
                ms(self.queue_max_us.max(self.submit_max_us)),
            ),
            submit_avg_ms: ms(self.submit_us) / n,
            kb: (self.bytes as f32 / 1024.0 / n, self.bytes_max as f32 / 1024.0),
        })
    }
}

/// What the decoder, the audio output and the stream's listener share.
pub struct MediaShared {
    channels: u8,
    hdr_asked: bool,
    load_gen: AtomicU64,
    error: Mutex<String>,
    codec: Mutex<&'static str>,
    hdr_active: AtomicBool,
    pending_hdr: Mutex<Option<HdrInfo>>,
    need_idr: AtomicBool,
    pub frames: AtomicU64,
    /// The control messages the host announced for this stream (launch curtain, Quick Suspend,
    /// Instant Replay …).
    pub control_messages: Mutex<Vec<u16>>,
    pub video_errors: AtomicU64,
    pub audio_errors: AtomicU64,
    /// NDL's render buffer after the last frame, and the most since the statistics last read it;
    /// -1 while unknown.
    render_now: AtomicI32,
    render_max: AtomicI32,
    timing: Mutex<Timing>,
    /// Ends the running stream with a message (set by `stream.rs`).
    on_fatal: OnceLock<Box<dyn Fn(String) + Send + Sync>>,
    decode_estimate: Mutex<Option<(u32, std::time::Instant)>>,
}

impl MediaShared {
    pub fn new(audio: AudioConfiguration, hdr_asked: bool) -> Arc<Self> {
        Arc::new(Self {
            channels: audio.channel_count,
            hdr_asked,
            load_gen: AtomicU64::new(0),
            error: Mutex::new(String::new()),
            codec: Mutex::new("?"),
            hdr_active: AtomicBool::new(false),
            pending_hdr: Mutex::new(None),
            need_idr: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            control_messages: Mutex::new(Vec::new()),
            video_errors: AtomicU64::new(0),
            audio_errors: AtomicU64::new(0),
            render_now: AtomicI32::new(-1),
            render_max: AtomicI32::new(-1),
            timing: Mutex::new(Timing::default()),
            on_fatal: OnceLock::new(),
            decode_estimate: Mutex::new(None),
        })
    }

    fn fail(&self, message: String) {
        logf!("media: {message}");
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = message;
    }

    /// How a decoder failure outside the decoder ends the running stream.
    pub fn set_on_fatal(&self, end: impl Fn(String) + Send + Sync + 'static) {
        let _ = self.on_fatal.set(Box::new(end));
    }

    /// Ends the running stream after a decoder failure outside the decoder (the C1 start check's
    /// reload left NDL unloaded).
    pub fn fail_stream(&self, message: String) {
        self.fail(message.clone());
        if let Some(end) = self.on_fatal.get() {
            end(message);
        }
    }

    /// The latest TV decode estimate: pictures inside the TV's decoder, from the root reads.
    pub fn set_decode_estimate(&self, in_decoder: u32) {
        *self.decode_estimate.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((in_decoder, std::time::Instant::now()));
    }

    /// The TV decode estimate if one was read in the last three seconds.
    pub fn decode_estimate(&self) -> Option<u32> {
        let estimate = *self.decode_estimate.lock().unwrap_or_else(|p| p.into_inner());
        estimate
            .filter(|(_, at)| at.elapsed() < std::time::Duration::from_secs(3))
            .map(|(n, _)| n)
    }

    /// Makes the decoder drop frames until a key frame, which it asks the PC for.
    pub fn arm_need_idr(&self) {
        self.need_idr.store(true, Ordering::Release);
    }

    /// The pictures waiting in the TV's render buffer: (after the last frame, the most since the
    /// last call). None where NDL doesn't tell.
    pub fn take_render_buffer(&self) -> Option<(i32, i32)> {
        let now = self.render_now.load(Ordering::Relaxed);
        let most = self.render_max.swap(now, Ordering::Relaxed);
        (now >= 0).then_some((now, most.max(now)))
    }

    /// The frames' timings since the last call.
    pub fn take_timing(&self) -> Timing {
        std::mem::take(&mut *self.timing.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub fn take_error(&self) -> String {
        std::mem::take(&mut *self.error.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub fn codec_name(&self) -> &'static str {
        *self.codec.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn offers(&self, message: u16) -> bool {
        self.control_messages
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&message)
    }

    pub fn hdr_active(&self) -> bool {
        self.hdr_active.load(Ordering::Relaxed)
    }

    /// The host turned HDR on or off; its metadata (Sunshine sends it) goes to the decoder.
    /// Persists the requested HDR state even if `NdlVideo::setup()` has not loaded NDL yet so it
    /// is applied immediately once `ndl.load()` completes (and after any channel reload).
    pub fn set_hdr(&self, enabled: bool, metadata: Option<HdrMetadata>) {
        self.set_hdr_with(ndl::ndl().ok(), enabled, metadata);
    }

    fn set_hdr_with(&self, ndl: Option<&ndl::Ndl>, enabled: bool, metadata: Option<HdrMetadata>) {
        let active = enabled && self.hdr_asked;
        let next = active.then(|| hdr_info(metadata.as_ref()));
        let (was, generation) = {
            let mut pending = self.pending_hdr.lock().unwrap_or_else(|p| p.into_inner());
            *pending = next;
            let was = self.hdr_active.swap(active, Ordering::Relaxed);
            let generation = self.load_gen.load(Ordering::Acquire);
            (was, generation)
        };
        let Some(ndl) = ndl else {
            return;
        };
        if generation == 0 {
            return;
        }
        if let Some(info) = next {
            ndl.set_hdr_generation(generation, Some(info));
        } else if was {
            // Leaving HDR reloads the decoder: publish `need_idr` before releasing NDL's write
            // lock so `NdlVideo::submit` cannot feed a P-frame ahead of the recovery IDR.
            ndl.set_hdr_generation_then(generation, None, || {
                self.need_idr.store(true, Ordering::Release);
            });
        }
    }

    /// Publishes `generation` after `ndl.load()` succeeds and applies any HDR metadata that
    /// arrived earlier on the control stream.
    fn on_ndl_loaded(&self, ndl: &ndl::Ndl, generation: u64) {
        let pending = {
            let pending = self.pending_hdr.lock().unwrap_or_else(|p| p.into_inner());
            self.load_gen.store(generation, Ordering::Release);
            *pending
        };
        if let Some(info) = pending {
            ndl.set_hdr_generation(generation, Some(info));
        }
    }

    /// Re-applies persisted HDR metadata after an NDL reload (such as `ensure_channels`).
    fn reapply_pending_hdr(&self, ndl: &ndl::Ndl, generation: u64) {
        let pending = *self.pending_hdr.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(info) = pending {
            ndl.set_hdr_generation(generation, Some(info));
        }
    }

    pub fn unload(&self) {
        let generation = self.load_gen.load(Ordering::Acquire);
        if generation != 0 && let Ok(ndl) = ndl::ndl() {
            ndl.unload_generation(generation);
        }
    }
}

/// HDR10 for NDL from the host's mastering metadata (red, green, blue in 1/50000), or
/// moonlight-tv's defaults for a host that sends none.
fn hdr_info(meta: Option<&HdrMetadata>) -> HdrInfo {
    const LUMINANCE_SCALE: u32 = 10_000;
    let mut info = match meta.filter(|m| m.max_display_luminance > 0) {
        Some(m) => {
            let [r, g, b] = m.display_primaries;
            HdrInfo {
                display_primaries_x0: u32::from(g.0),
                display_primaries_y0: u32::from(g.1),
                display_primaries_x1: u32::from(b.0),
                display_primaries_y1: u32::from(b.1),
                display_primaries_x2: u32::from(r.0),
                display_primaries_y2: u32::from(r.1),
                white_point_x: u32::from(m.white_point.0),
                white_point_y: u32::from(m.white_point.1),
                max_display_mastering_luminance: u32::from(m.max_display_luminance)
                    * LUMINANCE_SCALE,
                min_display_mastering_luminance: u32::from(m.min_display_luminance),
                max_content_light_level: u32::from(m.max_content_light_level),
                max_pic_average_light_level: u32::from(m.max_frame_average_light_level),
                ..Default::default()
            }
        }
        None => HdrInfo {
            display_primaries_x0: 13250,
            display_primaries_y0: 34500,
            display_primaries_x1: 7500,
            display_primaries_y1: 3000,
            display_primaries_x2: 34000,
            display_primaries_y2: 16000,
            white_point_x: 15635,
            white_point_y: 16450,
            max_display_mastering_luminance: 1000 * LUMINANCE_SCALE,
            min_display_mastering_luminance: 50,
            max_content_light_level: 1000,
            max_pic_average_light_level: 400,
            ..Default::default()
        },
    };
    // SMPTE ST 2084, BT.2020, BT.2020 non-constant luminance.
    info.transfer_characteristics = 16;
    info.color_primaries = 9;
    info.matrix_coeffs = 9;
    info
}

struct NdlVideo {
    shared: Arc<MediaShared>,
}

impl VideoDecoder for NdlVideo {
    fn setup(&mut self, setup: &VideoSetup) -> Result<(), i32> {
        let (codec, name) = if setup.format & VIDEO_FORMAT_MASK_H265 != 0 {
            (ndl::VIDEO_H265, "HEVC")
        } else if setup.format & VIDEO_FORMAT_MASK_AV1 != 0 {
            (ndl::VIDEO_AV1, "AV1")
        } else if setup.format & VIDEO_FORMAT_MASK_H264 != 0 {
            (ndl::VIDEO_H264, "H.264")
        } else {
            self.shared
                .fail(format!("the PC chose a format the TV cannot decode (0x{:x})", setup.format));
            return Err(-1);
        };
        *self.shared.codec.lock().unwrap_or_else(|p| p.into_inner()) = name;
        let ndl = ndl::ndl().map_err(|e| {
            self.shared.fail(e);
            -1
        })?;
        let generation = ndl
            .load(setup.width, setup.height, codec, self.shared.channels)
            .map_err(|e| {
                self.shared.fail(e);
                -1
            })?;
        self.shared.on_ndl_loaded(ndl, generation);
        logf!(
            "video: {}x{} @ {} {name}, format 0x{:x}",
            setup.width,
            setup.height,
            setup.fps,
            setup.format
        );
        logf!(
            "{} load gen {generation}: {}x{} codec {name} ({codec}), stream {} fps, audio {:?}; video.unknown1=0 (NDL has no frame-rate input: Load reads only width, height and codec)",
            start_check::TAG,
            setup.width,
            setup.height,
            setup.fps,
            ndl.audio_mode()
        );
        start_check::spawn(self.shared.clone(), generation, setup.fps);
        Ok(())
    }

    fn submit(&mut self, frame: &Frame) -> DecodeStatus {
        let Ok(ndl) = ndl::ndl() else {
            return DecodeStatus::NeedIdr;
        };
        self.submit_with(ndl, frame)
    }

    /// A lost frame is recovered with reference frame invalidation (HEVC and AV1, announced in
    /// `stream.rs`), as Aurora does on the same decoder: the PC sends a frame from an older
    /// reference instead of a full key frame, 4 to 8 times larger, that stalls the stream.
    fn recovers_with_rfi(&self) -> bool {
        true
    }

    fn cleanup(&mut self) {
        self.shared.unload();
    }
}

impl NdlVideo {
    fn submit_with(&self, ndl: &ndl::Ndl, frame: &Frame) -> DecodeStatus {
        let is_idr = frame.frame_type == FrameType::Idr;
        if !is_idr && self.shared.need_idr.load(Ordering::Acquire) {
            return DecodeStatus::NeedIdr;
        }
        let data = frame.data();
        let start = nightjar_core::session::now_us();
        let mut cleared_idr = false;
        match ndl.play_video_checked(data, || {
            if self.shared.need_idr.load(Ordering::Acquire) {
                if !is_idr {
                    return false;
                }
                cleared_idr = self
                    .shared
                    .need_idr
                    .compare_exchange(true, false, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok();
            }
            true
        }) {
            Ok(false) => DecodeStatus::NeedIdr,
            Ok(true) => {
                let end = nightjar_core::session::now_us();
                let frame_count = self.shared.frames.fetch_add(1, Ordering::Relaxed) + 1;
                {
                    let mut t = self.shared.timing.lock().unwrap_or_else(|p| p.into_inner());
                    t.frames += 1;
                    if frame.host_processing_latency > 0 {
                        t.host.push(frame.host_processing_latency);
                    }
                    let arrive = frame.enqueue_time_us.saturating_sub(frame.receive_time_us);
                    let queue = start.saturating_sub(frame.enqueue_time_us);
                    let submit = end.saturating_sub(start);
                    let bytes = data.len() as u64;
                    t.arrive_us += arrive;
                    t.arrive_max_us = t.arrive_max_us.max(arrive);
                    t.queue_us += queue;
                    t.queue_max_us = t.queue_max_us.max(queue);
                    t.submit_us += submit;
                    t.submit_max_us = t.submit_max_us.max(submit);
                    t.bytes += bytes;
                    t.bytes_max = t.bytes_max.max(bytes);
                }
                // Poll NDL render-buffer depth at ~4 Hz (every 30 frames) instead of every frame
                // to avoid per-frame uMediaServer IPC overhead on the video decode thread.
                if frame_count.is_multiple_of(30)
                    && let Some(length) = ndl.render_buffer()
                {
                    self.shared.render_now.store(length, Ordering::Relaxed);
                    self.shared.render_max.fetch_max(length, Ordering::Relaxed);
                }
                DecodeStatus::Ok
            }
            Err(e) => {
                if cleared_idr {
                    self.shared.need_idr.store(true, Ordering::Release);
                }
                if self.shared.video_errors.fetch_add(1, Ordering::Relaxed) < 10 {
                    logf!("video: NDL refused frame {}: {e}", frame.number);
                }
                DecodeStatus::NeedIdr
            }
        }
    }
}

enum AudioPath {
    /// Direct hardware Opus passthrough to NDL (standard 5.1 layout: 4 streams, 2 coupled).
    OpusPassthrough,
    /// Repacks a non-standard 5.1 Opus layout into NDL's standard 4/2 coupled layout.
    OpusRepack(opus::Repacker),
    /// Software libopus decode to interleaved s16le PCM (stereo, mono, or Opus fallback).
    Pcm { decoder: opus::Decoder, target_channels: u8 },
}

struct NdlAudio {
    shared: Arc<MediaShared>,
    path: Option<AudioPath>,
    pcm: Vec<i16>,
    stereo_mix: Vec<i16>,
}

/// Folds 6-channel `[FL, FR, C, LFE, RL, RR]` s16le PCM to 2-channel stereo when a firmware
/// refuses both 5.1 Opus and 6-channel PCM.
fn fold_51_to_stereo(src: &[i16], dst: &mut Vec<i16>) {
    dst.clear();
    let frames = src.len() / 6;
    dst.reserve(frames * 2);
    for frame in src.as_chunks::<6>().0 {
        let fl = i32::from(frame[0]);
        let fr = i32::from(frame[1]);
        let c = i32::from(frame[2]);
        let rl = i32::from(frame[4]);
        let rr = i32::from(frame[5]);
        let l = (fl + ((c * 707) / 1000) + ((rl * 707) / 1000)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let r = (fr + ((c * 707) / 1000) + ((rr * 707) / 1000)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        dst.push(l);
        dst.push(r);
    }
}

impl AudioRenderer for NdlAudio {
    fn init(&mut self, setup: &AudioSetup) -> Result<(), i32> {
        let channels = setup.opus.channel_count;
        let mut active_mode = ndl::AudioMode::Pcm { channels };
        if let Ok(ndl) = ndl::ndl() {
            let generation = self.shared.load_gen.load(Ordering::Acquire);
            match ndl.ensure_channels_then(generation, channels, || {
                // Set `need_idr` before dropping NDL's write lock so `NdlVideo::submit` cannot
                // feed a P-frame into the freshly reloaded decoder before the recovery IDR.
                self.shared.need_idr.store(true, Ordering::Release);
            }) {
                Ok(true) => {
                    logf!("audio: reloaded for {channels} channels ({:?})", ndl.audio_mode());
                    self.shared.reapply_pending_hdr(ndl, generation);
                }
                Ok(false) => {}
                Err(e) => {
                    self.shared.fail(e);
                    return Err(-1);
                }
            }
            active_mode = ndl.audio_mode();
        }
        let path = match active_mode {
            ndl::AudioMode::Opus { channels: 6 } => {
                if opus::is_ndl_51_passthrough(&setup.opus) {
                    logf!(
                        "audio: 5.1 NDL hardware Opus passthrough ({} streams, {} coupled, {} samples/packet)",
                        setup.opus.streams,
                        setup.opus.coupled_streams,
                        setup.samples_per_frame
                    );
                    AudioPath::OpusPassthrough
                } else {
                    match opus::Repacker::new(&setup.opus, setup.samples_per_frame as usize) {
                        Ok(repacker) => {
                            logf!(
                                "audio: 5.1 NDL hardware Opus via repacker (source {} streams/{} coupled -> 4/2)",
                                setup.opus.streams,
                                setup.opus.coupled_streams
                            );
                            AudioPath::OpusRepack(repacker)
                        }
                        Err(e) => {
                            logf!("audio: 5.1 Opus repacker unavailable ({e}); switching NDL to PCM");
                            let mut target_channels = 2;
                            if let Ok(ndl) = ndl::ndl() {
                                let generation = self.shared.load_gen.load(Ordering::Acquire);
                                let pcm_ch = if ndl.supports_pcm_6ch() { channels } else { 2 };
                                match ndl.ensure_audio_mode_then(
                                    generation,
                                    ndl::AudioMode::Pcm { channels: pcm_ch },
                                    || self.shared.need_idr.store(true, Ordering::Release),
                                ) {
                                    Ok(true) => self.shared.reapply_pending_hdr(ndl, generation),
                                    Ok(false) => {}
                                    Err(reload_err) => {
                                        self.shared.fail(reload_err);
                                        return Err(-1);
                                    }
                                }
                                match ndl.audio_mode() {
                                    ndl::AudioMode::Pcm { channels: active_ch } => {
                                        target_channels = active_ch;
                                    }
                                    other => {
                                        self.shared.fail(format!(
                                            "NDL stayed in {other:?} after requesting PCM fallback"
                                        ));
                                        return Err(-1);
                                    }
                                }
                            }
                            let decoder = opus::Decoder::new(&setup.opus, setup.samples_per_frame as usize)
                                .map_err(|err| {
                                    self.shared.fail(err);
                                    -1
                                })?;
                            AudioPath::Pcm { decoder, target_channels }
                        }
                    }
                }
            }
            ndl::AudioMode::Pcm { channels: target_channels }
            | ndl::AudioMode::Opus { channels: target_channels } => {
                let decoder = opus::Decoder::new(&setup.opus, setup.samples_per_frame as usize)
                    .map_err(|e| {
                        self.shared.fail(e);
                        -1
                    })?;
                logf!(
                    "audio: opus {} channels ({} streams, {} samples/packet) -> {}ch PCM",
                    channels,
                    setup.opus.streams,
                    setup.samples_per_frame,
                    target_channels
                );
                AudioPath::Pcm { decoder, target_channels }
            }
        };
        self.path = Some(path);
        Ok(())
    }

    fn play(&mut self, packet: Option<&[u8]>) {
        let Some(path) = self.path.as_mut() else {
            return;
        };
        let Ok(ndl) = ndl::ndl() else {
            return;
        };
        let result = match path {
            AudioPath::OpusPassthrough => {
                let bytes = packet.filter(|p| !p.is_empty()).unwrap_or(&ndl::OPUS_EMPTY_642);
                ndl.play_audio_bytes(bytes)
            }
            AudioPath::OpusRepack(repacker) => {
                let bytes = repacker.repack(packet).unwrap_or(&ndl::OPUS_EMPTY_642);
                ndl.play_audio_bytes(bytes)
            }
            AudioPath::Pcm { decoder, target_channels } => {
                decoder.decode(packet, &mut self.pcm);
                if decoder.channels == 6 && *target_channels == 2 {
                    fold_51_to_stereo(&self.pcm, &mut self.stereo_mix);
                    ndl.play_audio(&self.stereo_mix)
                } else {
                    ndl.play_audio(&self.pcm)
                }
            }
        };
        if let Err(e) = result
            && self.shared.audio_errors.fetch_add(1, Ordering::Relaxed) < 10
        {
            logf!("audio: NDL refused a packet: {e}");
        }
    }

    fn cleanup(&mut self) {
        self.path = None;
    }
}

pub fn video_decoder(shared: Arc<MediaShared>) -> Box<dyn VideoDecoder> {
    Box::new(NdlVideo { shared })
}

pub fn audio_renderer(shared: Arc<MediaShared>) -> Box<dyn AudioRenderer> {
    Box::new(NdlAudio {
        shared,
        path: None,
        pcm: Vec::new(),
        stereo_mix: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ndl::test_support::*;

    #[test]
    fn early_hdr_mode_before_ndl_load_is_persisted_and_applied_on_load_and_channel_reload() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let ndl = fake_ndl();
        let shared = MediaShared::new(AudioConfiguration::STEREO, true);

        // HdrMode arrives on the control stream before NdlVideo::setup() has loaded NDL.
        shared.set_hdr_with(Some(&ndl), true, None);
        assert!(shared.hdr_active());
        assert_eq!(HDR_CALLS.load(Ordering::SeqCst), 0, "NDL is not loaded yet");

        // NdlVideo::setup() loads NDL -> persisted HDR must be applied immediately.
        let generation = ndl.load(3840, 2160, ndl::VIDEO_H265, 2).expect("load");
        shared.on_ndl_loaded(&ndl, generation);
        assert_eq!(HDR_CALLS.load(Ordering::SeqCst), 1, "early HDR must be applied right after load");

        // Reloading NDL for 6-channel audio preserves HDR and reapplies cleanly without losing it.
        assert_eq!(ndl.ensure_channels(generation, 6), Ok(true));
        shared.reapply_pending_hdr(&ndl, generation);
        assert_eq!(HDR_CALLS.load(Ordering::SeqCst), 2, "HDR must be re-applied across channel reload");
    }

    #[test]
    fn need_idr_drops_p_frames_and_decodes_first_idr() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let ndl = fake_ndl();
        let shared = MediaShared::new(AudioConfiguration::STEREO, true);
        let generation = ndl.load(1920, 1080, ndl::VIDEO_H265, 2).expect("load");
        shared.on_ndl_loaded(&ndl, generation);
        shared.need_idr.store(true, Ordering::Release);

        let video = NdlVideo { shared: Arc::clone(&shared) };
        let mut p_frame = Frame::default();
        p_frame.number = 1;
        p_frame.frame_type = FrameType::P;
        let mut idr_frame = Frame::default();
        idr_frame.number = 2;
        idr_frame.frame_type = FrameType::Idr;

        // Two consecutive P-frames must be dropped while keeping need_idr armed.
        assert_eq!(video.submit_with(&ndl, &p_frame), DecodeStatus::NeedIdr);
        assert_eq!(video.submit_with(&ndl, &p_frame), DecodeStatus::NeedIdr);
        assert!(shared.need_idr.load(Ordering::Acquire));
        assert_eq!(VIDEO_PLAY_CALLS.load(Ordering::SeqCst), 0);

        // If NDL refuses the IDR, need_idr stays armed.
        VIDEO_FAIL.store(true, Ordering::SeqCst);
        assert_eq!(video.submit_with(&ndl, &idr_frame), DecodeStatus::NeedIdr);
        assert!(shared.need_idr.load(Ordering::Acquire));
        assert_eq!(VIDEO_PLAY_CALLS.load(Ordering::SeqCst), 1);

        // Next valid IDR is decoded and clears need_idr.
        VIDEO_FAIL.store(false, Ordering::SeqCst);
        assert_eq!(video.submit_with(&ndl, &idr_frame), DecodeStatus::Ok);
        assert!(!shared.need_idr.load(Ordering::Acquire));
        assert_eq!(VIDEO_PLAY_CALLS.load(Ordering::SeqCst), 2);

        // Subsequent P-frame decodes normally.
        assert_eq!(video.submit_with(&ndl, &p_frame), DecodeStatus::Ok);
        assert_eq!(VIDEO_PLAY_CALLS.load(Ordering::SeqCst), 3);

        // Channel reload sets `need_idr` atomically before releasing NDL's write lock.
        assert_eq!(
            ndl.ensure_channels_then(generation, 6, || {
                shared.need_idr.store(true, Ordering::Release);
            }),
            Ok(true)
        );
        assert_eq!(video.submit_with(&ndl, &p_frame), DecodeStatus::NeedIdr);
        assert_eq!(VIDEO_PLAY_CALLS.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn timing_summary_exposes_submit_avg_ms() {
        let timing = Timing {
            frames: 4,
            queue_us: 2_000,
            submit_us: 60_000,
            submit_max_us: 20_000,
            ..Timing::default()
        };
        let summary = timing.summary().expect("non-empty timing");
        assert!((summary.submit_avg_ms - 15.0).abs() < 0.01);
        assert!((summary.handoff.0 - 15.5).abs() < 0.01);
    }

    #[test]
    fn fold_51_to_stereo_mixes_center_and_surrounds_with_clamping() {
        let mut out = Vec::new();
        // Frame 0: pure FL/FR; Frame 1: loud C + surrounds that must clamp cleanly.
        let src: [i16; 12] = [1000, -1000, 0, 500, 0, 0, 25_000, -25_000, 20_000, 0, 10_000, -10_000];
        fold_51_to_stereo(&src, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], 1000);
        assert_eq!(out[1], -1000);
        assert_eq!(out[2], i16::MAX);
        assert!(out[3] < 0);
    }
}
