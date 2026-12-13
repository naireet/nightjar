//! Starting a stream: the shared launch flow (`nightjar_core::connect::launch`) on a worker
//! thread, then [`Session::start`] with the TV's decoder and audio output. Stages, the end of the
//! stream and what the host asks of controllers reach the UI thread as [`Event`]s.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use nightjar_core::connect::launch::{
    ConfirmChoice, ConfirmReplace, HostClientLaunch, LaunchFlowError, LaunchFlowOptions,
    LaunchOutcome, LaunchTarget, execute_launch_or_resume,
};
use nightjar_core::control::{ConnectionStatus, ControlEvent};
use nightjar_core::http::{HostClient, LaunchRequest};
use nightjar_core::sdp::*;
use nightjar_core::session::{
    HostInfo, Interrupt, Listener, Location, Session, SessionConfig, Stage,
};
use nightjar_policy::http::{App, AppControl, AppRole, Feature, ServerInfo};

use crate::app::{Event, send_event};
use crate::logf;
use crate::media::{self, MediaShared};
use crate::settings::{Codec, StreamOptions};

/// Serialises detached [`stop`] media teardowns against a subsequent [`start`], so a reconnecting
/// stream never calls `NDL_DirectMediaLoad` while the previous stream is still stopping/unloading.
#[derive(Default)]
struct StopGate {
    pending: Mutex<usize>,
    idle: Condvar,
}

struct StopGuard {
    gate: &'static StopGate,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        let mut pending = self.gate.pending.lock().unwrap_or_else(|p| p.into_inner());
        *pending = pending.saturating_sub(1);
        if *pending == 0 {
            self.gate.idle.notify_all();
        }
    }
}

impl StopGate {
    fn begin_stop(&'static self) -> StopGuard {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        *pending += 1;
        StopGuard { gate: self }
    }

    fn wait_until_idle(&self, interrupt: &Interrupt) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        while *pending > 0 {
            if interrupt.is_interrupted() {
                return false;
            }
            let (guard, _) = self
                .idle
                .wait_timeout(pending, Duration::from_millis(25))
                .unwrap_or_else(|p| p.into_inner());
            pending = guard;
        }
        !interrupt.is_interrupted()
    }

    fn wait_until_idle_until(&self, deadline: Instant) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        while *pending > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = self
                .idle
                .wait_timeout(pending, remaining)
                .unwrap_or_else(|p| p.into_inner());
            pending = guard;
        }
        true
    }
}

fn stop_gate() -> &'static StopGate {
    static GATE: OnceLock<StopGate> = OnceLock::new();
    GATE.get_or_init(StopGate::default)
}

fn connect_gate() -> &'static StopGate {
    static GATE: OnceLock<StopGate> = OnceLock::new();
    GATE.get_or_init(StopGate::default)
}

/// Waits up to `timeout` for detached [`stop`] teardowns and in-flight [`start`] connect attempts
/// to finish before NDL and SDL tear down on process exit.
pub fn wait_for_stops(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let connects_idle = connect_gate().wait_until_idle_until(deadline);
    let stops_idle = stop_gate().wait_until_idle_until(deadline);
    connects_idle && stops_idle
}

/// How this launch should treat a session already running on the PC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchIntent {
    /// Join the already-running session (`StreamHereToo` / `StreamTooAfterFailedMove`).
    pub join_running: bool,
    /// Only resume an existing session; never launch or replace another game.
    pub resume_only: bool,
    /// User explicitly confirmed replacing the running game (`QuitAndLaunch` or `ConfirmReplace`).
    pub confirm_replace: bool,
    /// Move another device's active stream to this TV via `continue_here()` before resuming.
    pub continue_here: bool,
}

/// What a stream needs to start.
pub struct Request {
    pub session_id: u64,
    pub uuid: String,
    pub address: String,
    pub app: App,
    pub options: StreamOptions,
    pub gamepad_mask: u16,
    pub intent: LaunchIntent,
}

/// A running stream, owned by the UI thread.
pub struct Running {
    pub session_id: u64,
    pub session: Session,
    pub uuid: String,
    pub app_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: &'static str,
    pub media: Arc<MediaShared>,
    /// The PC's HTTP client for requests during the stream (bitrate).
    pub client: HostClient,
    /// The PC changes the bitrate during a stream (`Feature::RuntimeBitrate`).
    pub runtime_bitrate: bool,
    pub bitrate_kbps: u32,
    /// The commands the PC offers to run (`Feature::ServerCommands`), and whether it takes their
    /// index as one byte (Rubylight) or four.
    pub server_commands: Vec<String>,
    pub one_byte_commands: bool,
}

struct ReplacePolicy {
    allow: bool,
}

impl ConfirmReplace for ReplacePolicy {
    fn confirm_replace(&self, _terminate_only: bool) -> ConfirmChoice {
        if self.allow {
            ConfirmChoice::Confirmed
        } else {
            ConfirmChoice::Rejected
        }
    }
}

fn launch_flow_options(intent: LaunchIntent, hdr: bool) -> LaunchFlowOptions {
    LaunchFlowOptions {
        join_running: intent.join_running,
        resume_only: intent.resume_only,
        allow_idle_session_end: false,
        never_replace: !intent.confirm_replace,
        hdr,
    }
}

enum ConnectError {
    Message(String),
    ConfirmReplace,
}

impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

struct EventListener {
    session_id: u64,
    events: Sender<Event>,
    media: Arc<MediaShared>,
}

impl Listener for EventListener {
    fn stage_starting(&self, stage: Stage) {
        send_event(
            &self.events,
            Event::Stage {
                session_id: self.session_id,
                stage: stage_words(stage),
            },
        );
    }

    fn host_control_messages(&self, messages: &[u16]) {
        *self.media.control_messages.lock().unwrap_or_else(|p| p.into_inner()) = messages.to_vec();
    }

    fn stage_failed(&self, stage: Stage, error: i32) {
        logf!("stage {} failed: {error}", stage.name());
    }

    fn connection_terminated(&self, error: i32) {
        send_event(
            &self.events,
            Event::StreamEnded {
                session_id: self.session_id,
                message: termination_text(error),
            },
        );
    }

    fn control_event(&self, event: ControlEvent) {
        match event {
            ControlEvent::Rumble {
                controller,
                low_frequency,
                high_frequency,
            } => {
                send_event(
                    &self.events,
                    Event::Rumble {
                        session_id: self.session_id,
                        controller,
                        low: low_frequency,
                        high: high_frequency,
                    },
                );
            }
            ControlEvent::SetMotionEventState {
                controller,
                motion_type,
                report_rate_hz,
            } => {
                send_event(
                    &self.events,
                    Event::Motion {
                        session_id: self.session_id,
                        controller,
                        kind: motion_type,
                        rate_hz: report_rate_hz,
                    },
                );
            }
            ControlEvent::HdrMode { enabled, metadata } => {
                logf!("host HDR mode: {enabled}");
                self.media.set_hdr(enabled, metadata);
            }
            ControlEvent::LaunchCurtain(state) => {
                send_event(
                    &self.events,
                    Event::Curtain {
                        session_id: self.session_id,
                        state,
                    },
                );
            }
            ControlEvent::QuickSuspend(report) => {
                send_event(
                    &self.events,
                    Event::Suspend {
                        session_id: self.session_id,
                        report,
                    },
                );
            }
            ControlEvent::StreamDvrState(report) => {
                send_event(
                    &self.events,
                    Event::ReplayState {
                        session_id: self.session_id,
                        report,
                    },
                );
            }
            ControlEvent::StreamDvrClip(clip) => {
                send_event(
                    &self.events,
                    Event::ReplayClip {
                        session_id: self.session_id,
                        clip,
                    },
                );
            }
            ControlEvent::ConnectionStatus(status) => {
                send_event(
                    &self.events,
                    Event::ConnectionPoor {
                        session_id: self.session_id,
                        poor: status == ConnectionStatus::Poor,
                    },
                );
            }
            _ => {}
        }
    }

    fn log(&self, message: &str) {
        logf!("{message}");
    }
}

fn stage_words(stage: Stage) -> String {
    match stage {
        Stage::RtspHandshake => "Negotiating the stream…",
        Stage::ControlStreamInit | Stage::ControlStreamStart => "Connecting to the PC…",
        Stage::VideoStreamInit | Stage::VideoStreamStart => "Starting video…",
        Stage::AudioStreamInit | Stage::AudioStreamStart => "Starting audio…",
        Stage::InputStreamInit | Stage::InputStreamStart => "Starting input…",
        _ => "Connecting…",
    }
    .to_owned()
}

pub fn termination_text(code: i32) -> String {
    use nightjar_core::session::error::*;
    match code {
        GRACEFUL => "The stream ended.".into(),
        HOST_GONE => "The PC went away: it shut down, or its host stopped.".into(),
        NO_VIDEO_TRAFFIC => "No video arrived from the PC. Check that the PC's firewall lets the stream's UDP ports (47998–48010) through.".into(),
        NO_VIDEO_FRAME => "Video arrived, but no complete picture. Try a lower bitrate or H.264.".into(),
        UNEXPECTED_EARLY => "The stream ended right after it started. The PC may not be able to encode this size or codec.".into(),
        PROTECTED_CONTENT => "The PC is showing protected content that cannot be streamed.".into(),
        other => format!("The connection to the PC was lost ({other})."),
    }
}

fn flow_error_text(e: LaunchFlowError) -> String {
    match e {
        LaunchFlowError::HostStatus { code, message } => {
            if message.is_empty() {
                format!("The PC refused to start the game ({code}).")
            } else {
                format!("The PC refused to start the game: {message} ({code})")
            }
        }
        LaunchFlowError::Http(e) => format!("The PC could not be reached: {e}"),
        LaunchFlowError::Declined { .. } => "The PC declined to start the game.".into(),
        LaunchFlowError::QuitFailed => "The running game could not be closed.".into(),
        LaunchFlowError::SessionOwnerDenied => {
            "Another device's session is running on the PC and only it can end it.".into()
        }
        LaunchFlowError::AppMinimized => "The game is minimized on the PC.".into(),
        LaunchFlowError::Local(kind) => kind.message().to_owned(),
        other => format!("The stream could not start ({other:?})."),
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    use std::io::Read;
    let mut out = [0u8; N];
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("Could not read random bytes for stream encryption: {e}"))?;
    f.read_exact(&mut out)
        .map_err(|e| format!("Could not read random bytes for stream encryption: {e}"))?;
    Ok(out)
}

/// The `VIDEO_FORMAT_*` this TV decodes for `codec` and the negotiated `hdr` mode, before the
/// host's offer narrows them.
fn offered_formats(codec: Codec, hdr: bool) -> u32 {
    match codec {
        Codec::H264 => VIDEO_FORMAT_H264,
        Codec::Hevc => VIDEO_FORMAT_H265 | if hdr { VIDEO_FORMAT_H265_MAIN10 } else { 0 },
        Codec::Av1 => VIDEO_FORMAT_AV1_MAIN8 | if hdr { VIDEO_FORMAT_AV1_MAIN10 } else { 0 },
        Codec::Auto => {
            VIDEO_FORMAT_H264 | VIDEO_FORMAT_H265 | if hdr { VIDEO_FORMAT_H265_MAIN10 } else { 0 }
        }
    }
}

/// Starts `request` on a worker thread; the result arrives as `Event::StreamStarted`,
/// `Event::ConfirmReplace`, or `Event::StreamFailed`.
pub fn start(client: Result<HostClient, String>, request: Request, events: Sender<Event>, interrupt: Interrupt) {
    let session_id = request.session_id;
    let connect_guard = connect_gate().begin_stop();
    std::thread::Builder::new()
        .name("connect".into())
        .spawn(move || {
            let _connect_guard = connect_guard;
            let result = connect(client, request, &events, &interrupt);
            match result {
                Ok(running) => {
                    if interrupt.is_interrupted() {
                        running.session.stop();
                        running.media.unload();
                    } else {
                        match events.send(Event::StreamStarted {
                            session_id,
                            running: Box::new(running),
                        }) {
                            Ok(()) => crate::sdl::wake(),
                            Err(std::sync::mpsc::SendError(Event::StreamStarted {
                                running,
                                ..
                            })) => {
                                running.session.stop();
                                running.media.unload();
                            }
                            Err(_) => {}
                        }
                    }
                }
                Err(ConnectError::ConfirmReplace) => {
                    send_event(&events, Event::ConfirmReplace { session_id });
                }
                Err(ConnectError::Message(message)) => {
                    send_event(&events, Event::StreamFailed { session_id, message });
                }
            }
        })
        .expect("connect thread");
}

fn connect(
    client: Result<HostClient, String>,
    request: Request,
    events: &Sender<Event>,
    interrupt: &Interrupt,
) -> Result<Running, ConnectError> {
    let session_id = request.session_id;
    let client = client?;
    let settings = &request.options;
    // Wait for any previous detached `stop()` to finish tearing down its session and unloading NDL
    // before launching/loading the new stream.
    if !stop_gate().wait_until_idle(interrupt) {
        return Err("Cancelled.".to_owned().into());
    }
    send_event(
        events,
        Event::Stage {
            session_id,
            stage: "Contacting the PC…".into(),
        },
    );
    let info: ServerInfo = client
        .server_info_https()
        .map_err(|e| format!("The PC could not be reached: {e}"))?;
    if !info.paired {
        return Err("This TV is no longer paired with the PC. Pair it again.".to_owned().into());
    }
    if request.intent.continue_here {
        send_event(
            events,
            Event::Stage {
                session_id,
                stage: "Moving the stream here…".into(),
            },
        );
        client
            .continue_here()
            .map_err(|e| format!("Could not continue here: {e}"))?;
        if interrupt.is_interrupted() {
            return Err("Cancelled.".to_owned().into());
        }
    }
    let scm = info
        .capabilities
        .trusted_codec_mode_support(info.server_codec_mode_support);
    let hdr = settings.hdr
        && match settings.codec {
            Codec::H264 => false,
            Codec::Av1 => scm & SCM_AV1_MAIN10 != 0,
            Codec::Auto | Codec::Hevc => scm & SCM_HEVC_MAIN10 != 0,
        };
    if settings.hdr && !hdr {
        logf!("HDR is off for this stream: the PC does not offer a 10-bit format of this codec");
    }
    let (width, height, fps) = (settings.width, settings.height, settings.fps);
    let audio = if settings.surround {
        AudioConfiguration::SURROUND_51
    } else {
        AudioConfiguration::STEREO
    };
    let ri_key: [u8; 16] = random_bytes()?;
    let ri_key_id = i32::from_be_bytes(random_bytes()?) & 0x7FFF_FFFF;
    let launch = LaunchRequest {
        app_id: request.app.id,
        app_uuid: request.app.uuid.clone(),
        role: AppRole::Stream,
        width,
        height,
        fps,
        client_refresh_rate_x100: fps * 100,
        hdr,
        audio,
        ri_key,
        ri_key_id,
        sops: settings.sops,
        play_local_audio: settings.play_audio_on_host,
        gamepad_mask: u32::from(request.gamepad_mask),
        persist_gamepads: false,
        virtual_display: settings.virtual_display,
        virtual_display_scale: settings.virtual_display_scale,
        virtual_display_dpi: settings.virtual_display_dpi,
        host_display: settings.host_display.into(),
        // A host that follows a game's start keeps its desktop behind the curtain until then.
        launch_curtain: true,
        ..Default::default()
    };
    let target = LaunchTarget {
        app_id: request.app.id,
        app_uuid: request.app.uuid.clone(),
        app_name: request.app.name.clone(),
        control: AppControl::None,
        role: AppRole::Stream,
        monitor_resume: false,
        small_stream_input_only: false,
        mic_only: false,
    };
    let opts = launch_flow_options(request.intent, hdr);
    let confirm = ReplacePolicy {
        allow: request.intent.confirm_replace,
    };
    send_event(
        events,
        Event::Stage {
            session_id,
            stage: "Starting the game…".into(),
        },
    );
    let transport = HostClientLaunch {
        client: &client,
        request: launch,
        info: &info,
    };
    let launched = match execute_launch_or_resume(&transport, &info, &target, opts, &confirm)
        .map_err(flow_error_text)?
    {
        LaunchOutcome::Started { launched, .. } => launched,
        LaunchOutcome::ActionCompleted(message) => {
            return Err(if message.is_empty() {
                "The PC finished that action.".to_owned()
            } else {
                message
            }
            .into());
        }
        LaunchOutcome::StoppedAutomaticStart => return Err(ConnectError::ConfirmReplace),
    };
    if !stop_gate().wait_until_idle(interrupt) {
        return Err("Cancelled.".to_owned().into());
    }

    let formats = offered_formats(settings.codec, hdr);
    let mut iv = [0u8; 16];
    iv[..4].copy_from_slice(&ri_key_id.to_be_bytes());
    let stream = StreamConfig {
        width: width as i32,
        height: height as i32,
        fps: fps as i32,
        bitrate_kbps: settings.bitrate_kbps as i32,
        packet_size: 1392,
        audio,
        supported_video_formats: formats,
        client_refresh_rate_x100: (fps * 100) as i32,
        color_space: if hdr { COLORSPACE_REC_2020 } else { COLORSPACE_REC_709 },
        color_range: COLOR_RANGE_LIMITED,
        // Remote input is always encrypted; video stays in the clear as Moonlight's default, which
        // spares the TV's CPU from decrypting tens of megabits a second.
        encryption_flags: ENCFLG_AUDIO,
        remote_input_aes_key: ri_key,
        remote_input_aes_iv: iv,
        // HEVC and AV1 recover a lost frame with reference frame invalidation, not a key frame
        // (as Aurora does on the same NDL decoder); H.264 keeps key frames, as on the desktop.
        video_capabilities: CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC
            | CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1,
        audio_capabilities: 0,
        ..Default::default()
    };
    let config = SessionConfig {
        stream,
        location: Location::Auto,
        network_grace: std::time::Duration::from_millis(3000),
        receive_coalescing: true,
        network_priority: true,
        receive_decode_priority: true,
        unbatched_input: true,
        decode_queue_bound: 2,
        ..Default::default()
    };
    let host = HostInfo {
        address: request.address.clone(),
        app_version: info
            .app_version
            .clone()
            .unwrap_or_else(|| "7.1.431.-1".into()),
        rtsp_session_url: launched.rtsp_session_url,
        server_codec_mode_support: if scm != 0 { scm } else { SCM_H264 },
    };
    let shared = MediaShared::new(audio, hdr);
    {
        let events = events.clone();
        shared.set_on_fatal(move |message| {
            send_event(&events, Event::StreamEnded { session_id, message });
        });
    }
    let listener = Arc::new(EventListener {
        session_id,
        events: events.clone(),
        media: shared.clone(),
    });
    logf!(
        "starting {}x{}@{} at {} kbps, formats 0x{formats:x}, hdr {hdr}, scm 0x{scm:x}",
        width,
        height,
        fps,
        settings.bitrate_kbps
    );
    let session = Session::start(
        &host,
        config,
        media::video_decoder(shared.clone()),
        media::audio_renderer(shared.clone()),
        listener,
        interrupt,
    )
    .map_err(|e| {
        let detail = shared.take_error();
        if detail.is_empty() {
            format!("The stream could not start: {e}")
        } else {
            format!("The stream could not start: {detail}")
        }
    })?;
    let codec = shared.codec_name();
    let server_commands = if info.capabilities.has(Feature::ServerCommands) {
        info.server_commands.clone()
    } else {
        Vec::new()
    };
    let runtime_bitrate = info.capabilities.has(Feature::RuntimeBitrate);
    let one_byte_commands = info.capabilities.one_byte_server_commands();
    Ok(Running {
        session_id,
        session,
        uuid: request.uuid,
        app_name: request.app.name,
        width,
        height,
        fps,
        codec,
        media: shared,
        client,
        runtime_bitrate,
        bitrate_kbps: settings.bitrate_kbps,
        server_commands,
        one_byte_commands,
    })
}

/// Ends a stream; with `quit`, also closes the game on the PC. Registers with [`stop_gate`]
/// before returning so an immediate reconnect waits for NDL teardown before loading again.
pub fn stop(running: Running, quit: Option<HostClient>) {
    let guard = stop_gate().begin_stop();
    std::thread::spawn(move || {
        {
            let _guard = guard;
            running.session.stop();
            running.media.unload();
        }
        if let Some(client) = quit
            && let Err(e) = client.cancel()
        {
            logf!("quit after stream: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn offered_formats_respects_negotiated_hdr_false() {
        assert_eq!(offered_formats(Codec::Hevc, false), VIDEO_FORMAT_H265);
        assert_eq!(
            offered_formats(Codec::Hevc, true),
            VIDEO_FORMAT_H265 | VIDEO_FORMAT_H265_MAIN10
        );
        assert_eq!(offered_formats(Codec::Av1, false), VIDEO_FORMAT_AV1_MAIN8);
        assert_eq!(
            offered_formats(Codec::Av1, true),
            VIDEO_FORMAT_AV1_MAIN8 | VIDEO_FORMAT_AV1_MAIN10
        );
        assert_eq!(
            offered_formats(Codec::Auto, false),
            VIDEO_FORMAT_H264 | VIDEO_FORMAT_H265
        );
        assert_eq!(
            offered_formats(Codec::Auto, true),
            VIDEO_FORMAT_H264 | VIDEO_FORMAT_H265 | VIDEO_FORMAT_H265_MAIN10
        );
        assert_eq!(offered_formats(Codec::H264, true), VIDEO_FORMAT_H264);
    }

    #[test]
    fn random_bytes_produces_non_zero_keys() {
        let key: [u8; 16] = random_bytes().expect("urandom readable");
        assert_ne!(key, [0u8; 16], "CSPRNG key must not be all-zero");
        let key2: [u8; 16] = random_bytes().expect("urandom readable twice");
        assert_ne!(key, key2);
    }

    #[test]
    fn stop_gate_serializes_reconnect_until_stop_completes() {
        let gate: &'static StopGate = Box::leak(Box::new(StopGate::default()));
        let guard = gate.begin_stop();
        let released = Arc::new(AtomicBool::new(false));
        let released_waiter = Arc::clone(&released);
        let interrupt = Interrupt::default();
        let waiter = std::thread::spawn(move || {
            let ok = gate.wait_until_idle(&interrupt);
            assert!(ok);
            assert!(released_waiter.load(Ordering::SeqCst));
        });

        std::thread::sleep(Duration::from_millis(20));
        released.store(true, Ordering::SeqCst);
        drop(guard);
        waiter.join().expect("waiter join");
    }

    #[test]
    fn stop_gate_returns_false_when_interrupted() {
        let gate: &'static StopGate = Box::leak(Box::new(StopGate::default()));
        let _guard = gate.begin_stop();
        let interrupt = Interrupt::default();
        let intr_clone = interrupt.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            intr_clone.interrupt();
        });
        assert!(!gate.wait_until_idle(&interrupt));
    }

    #[test]
    fn stop_gate_bounded_wait_times_out_then_succeeds_after_drop() {
        let gate: &'static StopGate = Box::leak(Box::new(StopGate::default()));
        let guard = gate.begin_stop();
        assert!(!gate.wait_until_idle_until(Instant::now() + Duration::from_millis(20)));
        drop(guard);
        assert!(gate.wait_until_idle_until(Instant::now() + Duration::from_millis(50)));
    }

    #[test]
    fn launch_intent_maps_options_and_replace_policy_safely() {
        // Default Launch never replaces silently.
        let default_intent = LaunchIntent::default();
        let default_opts = launch_flow_options(default_intent, false);
        assert!(!default_opts.join_running);
        assert!(!default_opts.resume_only);
        assert!(default_opts.never_replace);
        assert_eq!(
            ReplacePolicy { allow: default_intent.confirm_replace }.confirm_replace(false),
            ConfirmChoice::Rejected
        );

        // StreamHereToo sets join_running and never_replace.
        let join_intent = LaunchIntent {
            join_running: true,
            resume_only: true,
            ..Default::default()
        };
        let join_opts = launch_flow_options(join_intent, true);
        assert!(join_opts.join_running);
        assert!(join_opts.resume_only);
        assert!(join_opts.never_replace);
        assert!(join_opts.hdr);

        // Only QuitAndLaunch / ConfirmReplace sets confirm_replace and allows replacement.
        let replace_intent = LaunchIntent {
            confirm_replace: true,
            ..Default::default()
        };
        let replace_opts = launch_flow_options(replace_intent, false);
        assert!(!replace_opts.never_replace);
        assert_eq!(
            ReplacePolicy { allow: replace_intent.confirm_replace }.confirm_replace(false),
            ConfirmChoice::Confirmed
        );
    }
}

