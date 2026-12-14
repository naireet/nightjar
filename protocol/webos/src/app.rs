//! The TV app around Nightjar's own interface: the desktop app's launcher
//! (`nightjar_desktop_ui::ui::Launcher`, its Home, PCs, game pages, Settings and dialogs) drawn
//! with egui, fed with the TV's PCs and covers, and the commands it returns carried out here with
//! the engine's host code and the TV's decoder. During a stream the window is transparent over the
//! video plane and shows the desktop's statistics capsule, toasts and Control Center.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use egui::{Align2, Key, Modifiers, PointerButton, Pos2, vec2};
use nightjar_core::hosts::manager::HostSnapshot;
use nightjar_core::control::ClientMessage;
use nightjar_core::session::Interrupt;
use nightjar_desktop_config::config::{ClassicApps, MouseMode, Settings, Store};
use nightjar_desktop_config::stream_types::Display;
use nightjar_core::http::NativeLibrary;
use nightjar_desktop_ui::hosts_model::{
    Apps, Art, Host as UiHost, Hosts as UiHosts, Reach, merge_native,
};
use nightjar_policy::http::Feature;
use nightjar_desktop_ui::input_source::InputSource;
use nightjar_desktop_ui::pads_view::PadsView;
use nightjar_desktop_ui::session_page::HostExit;
use nightjar_desktop_ui::stream_menu::{self, Chosen, Leave};
use nightjar_desktop_ui::ui::control_center as center;
use nightjar_desktop_ui::glyphs::Icon;
use nightjar_desktop_ui::menu_style;
use nightjar_desktop_ui::stream_overlay_widgets::bitrate_slider;
use nightjar_desktop_ui::ui::control_center_cards as cards;
use nightjar_desktop_ui::ui::stream_hud;
use nightjar_desktop_ui::ui::{Command, ConnectingView, Dialog, Launcher, Screen, View};
use nightjar_policy::control_center::{Gates, Module, Surface};
use nightjar_policy::stream_menu::Cell;
use nightjar_policy::hosts::HostReachState;
use nightjar_policy::http::{App as HostApp, ServerInfo};

use crate::hosts::Hosts;
use crate::input::{self, Nav};
use crate::keyboard::Keyboard;
use crate::pads::{Action as PadAction, Pads};
use crate::logf;
use crate::sdl::{self, Event as SdlEvent, Sdl};
use crate::settings::StreamOptions;
use crate::stream::{self, LaunchIntent, Running};

/// Maximum number of ready box-art GPU textures retained in VRAM on the TV before LRU eviction.
const MAX_COVER_TEXTURES: usize = 56;
/// Wait before retrying a cover whose fetch failed transiently (offline PC or network error).
const ART_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Keep the TV screen awake for 5 minutes after controller input or stream end (matching desktop).
const LAUNCHER_AWAKE: Duration = Duration::from_secs(5 * 60);

/// Sends a worker event to the main thread and wakes `SDL_WaitEventTimeout` if active.
pub fn send_event(tx: &Sender<Event>, event: Event) -> bool {
    let ok = tx.send(event).is_ok();
    if ok {
        crate::sdl::wake();
    }
    ok
}

/// What worker threads report to the main thread.
pub enum Event {
    HostsChanged,
    /// What the TV says of its panel, which "native" streams follow.
    Panel(Display),
    Added { result: Result<String, String> },
    Paired { uuid: String, result: Result<(), String> },
    /// The PC's games and its server info (boxed: the info is large beside the other events).
    Apps { uuid: String, result: Result<(Vec<HostApp>, Box<ServerInfo>), String> },
    Cover {
        uuid: String,
        app_id: i32,
        version: String,
        image: egui::ColorImage,
        ambient: egui::ColorImage,
        prepared: nightjar_desktop_ui::ambient::PreparedCover,
    },
    CoverMissing { uuid: String, app_id: i32, version: String },
    CoverFailed { uuid: String, app_id: i32, version: String },
    /// A host's native API read (Rubylight): its capabilities, library, session and more.
    Native { uuid: String, result: Result<Box<crate::hosts::NativeRead>, String> },
    Quit { uuid: String, result: Result<(), String> },
    Woke { result: Result<(), String> },
    Stage { session_id: u64, stage: String },
    StreamStarted { session_id: u64, running: Box<Running> },
    /// The PC asks to confirm closing the running game before starting this one.
    ConfirmReplace { session_id: u64 },
    StreamFailed { session_id: u64, message: String },
    StreamEnded { session_id: u64, message: String },
    Rumble { session_id: u64, controller: u16, low: u16, high: u16 },
    ConnectionPoor { session_id: u64, poor: bool },
    /// The PC's answer to a bitrate change: the rate it now streams at.
    Bitrate { session_id: u64, result: Result<u32, String> },
    /// The host's launch curtain state (control message 0x5548).
    Curtain { session_id: u64, state: rubylight_protocol::launch_curtain::CurtainState },
    /// A line to show from a worker.
    Toast(String),
    /// The PC asks for a controller's motion sensor at `rate_hz` (0 stops it).
    Motion { session_id: u64, controller: u16, kind: u8, rate_hz: u16 },
    /// The PC's guests on this game, read or changed.
    Guests { session_id: u64, answer: crate::guests::GuestsAnswer },
    /// The PC's night mode and headphone surround, read or changed.
    HostAudio { session_id: u64, answer: crate::extras::AudioAnswer },
    /// A sleep, restart, shut down or host update worker's answer.
    Power(crate::power::Answer),
    /// The PC's answer to approving or denying a device waiting to pair.
    PairingAnswer { uuid: String, request: String, name: String, denied: bool, result: Result<(), String> },
    /// Quick Suspend's state or refusal (0x554B).
    Suspend { session_id: u64, report: rubylight_protocol::quick_suspend::HostState },
    /// Instant Replay's state, and a clip the PC saved (0x554A).
    ReplayState { session_id: u64, report: rubylight_protocol::stream_dvr::HostState },
    ReplayClip { session_id: u64, clip: rubylight_protocol::stream_dvr::ClipResult },
}

impl Event {
    /// Session id for events belonging to an active or starting stream (excluding connect
    /// lifecycle events). Buffered while `Connecting` so early startup control events are
    /// replayed in order once `StreamStarted` transitions `running`.
    fn stream_session_id(&self) -> Option<u64> {
        match self {
            Event::StreamEnded { session_id, .. }
            | Event::Rumble { session_id, .. }
            | Event::Motion { session_id, .. }
            | Event::ConnectionPoor { session_id, .. }
            | Event::Bitrate { session_id, .. }
            | Event::Curtain { session_id, .. }
            | Event::Guests { session_id, .. }
            | Event::HostAudio { session_id, .. }
            | Event::Suspend { session_id, .. }
            | Event::ReplayState { session_id, .. }
            | Event::ReplayClip { session_id, .. } => Some(*session_id),
            _ => None,
        }
    }
}

/// Which host, game, and launch intent a connection attempt or active stream belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LaunchSpec {
    host: u64,
    app: i32,
    intent: LaunchIntent,
}

/// A start in progress: what the launcher's connecting scene shows, and how to stop it.
struct Connecting {
    session_id: u64,
    view: ConnectingView,
    interrupt: Interrupt,
    launch: LaunchSpec,
    /// Session-scoped events received while `Session::start` was finishing, replayed right after
    /// `Event::StreamStarted`.
    pending_events: Vec<Event>,
}

/// The Control Center's page during a stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuPage {
    Grid,
    Confirm(HostExit),
    /// The saved key shortcuts, to send one to the PC.
    Shortcuts,
    /// A shortcut being added or changed (`Overlay::draft`).
    Editor,
    /// The commands the PC offers, and one asked about before it runs.
    Commands,
    ConfirmCommand(usize),
    /// The Stream Doctor's card: why the stream stutters, and what to do.
    Doctor,
}

struct Overlay {
    open: bool,
    center: center::State,
    page: MenuPage,
    /// Focus the page's first control on the next frame (just opened or changed).
    focus_first: bool,
    /// Last focused widget in the Control Center scroll area, so scrolling follows remote/pad focus.
    menu_focus: Option<egui::Id>,
    /// LT/RT trigger hysteresis for stepping Control Center tabs.
    triggers: crate::input::Triggers,
    toast: Option<(String, Instant)>,
    stats: Vec<(String, String)>,
    sample: Option<(Instant, u64, u64)>,
    poor: bool,
    /// The bitrate the Picture card's slider shows, and a change on its way to the PC.
    bitrate_kbps: u32,
    bitrate_busy: bool,
    /// A sent shortcut's keys, let go of shortly after (with their modifier mask).
    shortcut_held: Option<(Vec<u16>, Instant)>,
    /// What the stream measured once a second, for the Stream Doctor.
    health: nightjar_policy::health::StreamHealth,
    started: Instant,
    /// Consecutive 1-second ticks after startup grace where the TV decoder fell behind.
    decoder_behind_ticks: u8,
    /// Once-per-stream guard for the live TV decoder warning toast (Rubylight #248).
    decoder_behind_warned: bool,
    /// The bitrate before the Doctor's step down, for its Undo.
    doctor_undo_kbps: Option<u32>,
    /// The shortcut the Editor page writes.
    draft: stream_menu::Draft,
    health_drops: u64,
    /// The launch curtain while it is down: the PC's desktop stays hidden until the game is in front.
    curtain: Option<nightjar_policy::launch_curtain::Curtain>,
    /// The host lifts its own curtain when told (`dismiss_launch_curtain`).
    curtain_native: bool,
    suspend: crate::extras::QuickSuspend,
    replay: crate::extras::InstantReplay,
    host_audio: crate::extras::HostAudio,
    /// Controller settings was chosen once: the page says the stream ends before it leaves for them.
    settings_asked: bool,
    guests: crate::guests::Guests,
    /// A join request came in: the Guests page opens on the next frame.
    select_guests: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            open: false,
            center: center::State::default(),
            page: MenuPage::Grid,
            focus_first: true,
            menu_focus: None,
            triggers: crate::input::Triggers::default(),
            toast: None,
            stats: Vec::new(),
            sample: None,
            poor: false,
            bitrate_kbps: 0,
            bitrate_busy: false,
            shortcut_held: None,
            health: nightjar_policy::health::StreamHealth::default(),
            started: Instant::now(),
            decoder_behind_ticks: 0,
            decoder_behind_warned: false,
            doctor_undo_kbps: None,
            draft: stream_menu::Draft::default(),
            health_drops: 0,
            curtain: None,
            curtain_native: false,
            suspend: crate::extras::QuickSuspend::default(),
            replay: crate::extras::InstantReplay::default(),
            host_audio: crate::extras::HostAudio::default(),
            settings_asked: false,
            guests: crate::guests::Guests::default(),
            select_guests: false,
        }
    }
}

pub struct App<'a> {
    sdl: &'a Sdl,
    egui: egui::Context,
    hosts: Hosts,
    store: Store,
    launcher: Launcher,
    model: UiHosts,
    /// The interface's PC ids, by the PC's unique id.
    ids: HashMap<String, u64>,
    /// Each sleep or PC power offer's token time, by its `ask`, with the wall clock the
    /// interface's copy drops.
    handed: HashMap<u64, nightjar_core::hosts::power::Handed>,
    next_id: u64,
    pads_view: PadsView,
    multichannel: bool,
    pads: Pads,
    /// The TV's on-screen keyboard for text fields.
    keyboard: Keyboard,
    /// The TV's keyboard is up during a stream, its text going to the PC (the Keyboard tile).
    stream_keyboard: bool,
    /// Mouse mode snapshotted for the active stream (honouring PC/game overrides).
    stream_mouse_mode: MouseMode,
    /// Send system keys snapshotted for the active stream (honouring PC/game overrides).
    stream_capture_system_keys: bool,
    /// Currently applied SDL pointer/relative/Meta-key state so transitions stay idempotent.
    applied_input_mode: StreamInputMode,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    /// Input for the next egui frame.
    input: Vec<egui::Event>,
    commands: Vec<Command>,
    next_session_id: u64,
    connecting: Option<Connecting>,
    failed: Option<LaunchSpec>,
    /// A launch waiting on `Dialog::ConfirmReplace` before replacing another running game.
    pending_replace: Option<LaunchSpec>,
    running: Option<Running>,
    /// The PC and game of the running stream, for Reconnect.
    running_launch: Option<LaunchSpec>,
    /// Windows virtual keys currently held down on the PC during a stream, released on menu/end.
    held_keys: BTreeSet<u16>,
    /// Mouse buttons currently held down on the PC during a stream, released on menu/end.
    held_mouse_buttons: BTreeSet<u8>,
    overlay: Overlay,
    /// The size the pointer's positions are measured against, as the PC is told.
    window: (i32, i32),
    /// Points per pixel of the last frame, to place the pointer.
    points_per_pixel: f32,
    input_source: InputSource,
    pub quit: bool,
    dirty: bool,
    /// Next egui repaint deadline (`None` when egui reported `Duration::MAX`).
    repaint_at: Option<Instant>,
    /// Short window after Guide/Back press during streaming where `guide_tick` needs timely wakes.
    guide_check_until: Option<Instant>,
    /// Monotonic launcher frame counter and per-texture last-used frame for VRAM cover LRU eviction.
    art_frame: u64,
    art_used: HashMap<egui::TextureId, u64>,
    art_landed: bool,
    /// Keeps the TV screen awake for 5 minutes after controller input or stream end (`nightjar#295`).
    launcher_awake_until: Option<Instant>,
    /// Tracks stream active transitions so ending a stream extends the launcher awake window.
    was_streaming: bool,
    /// Last applied screensaver-inhibit state so `SDL_DisableScreenSaver`/`Enable` stays idempotent.
    screen_awake_applied: Option<bool>,
}

impl<'a> App<'a> {
    pub fn new(sdl: &'a Sdl, multichannel: bool, egui: egui::Context) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let hosts = Hosts::open(tx.clone())?;
        // The panel's size and rate arrive from a thread (`Event::Panel`); 4K60 until then.
        let probe = sdl.panel_probe();
        let panel_tx = tx.clone();
        let _ = std::thread::Builder::new().name("panel".into()).spawn(move || {
            let (panel, refresh_hz) = probe();
            let display = crate::settings::tv_display(panel, refresh_hz);
            logf!(
                "panel {panel:?} at {refresh_hz:?} Hz: native streams {}x{}, automatic frame rate {}",
                display.width,
                display.height,
                display.refresh_hz
            );
            send_event(&panel_tx, Event::Panel(display));
        });
        let display = crate::settings::tv_display(None, None);
        let dir = crate::paths::data_dir();
        // The TV app's own settings before the shared catalog: cleared, not carried over.
        let _ = std::fs::remove_file(dir.join("webos_settings.json"));
        let first_start = !dir.join("settings.json").exists();
        let store = Store::at(dir).map_err(|e| format!("The settings folder could not open: {e}"))?;
        let mut settings: Settings = store.settings();
        if first_start {
            settings.ui_zoom = crate::settings::tv_zoom_percent();
            let _ = store.save_settings(&settings);
        }
        let mut launcher = Launcher::new(settings, store.profiles(), store.shortcuts(), display);
        // Settings leaves out what only the desktop app does with a stream.
        launcher.tv = true;
        // Favourite and hidden games, as the desktop keeps them (favourites.json, hidden_games.json).
        launcher.favourites = store.favourites();
        launcher.hidden_games = store.hidden_games();
        // Every webOS TV that runs Nightjar shows HDR10: HDR's Auto turns it on, as on an HDR
        // monitor.
        launcher.hdr_display = true;
        launcher.hdr_display_probe = Some(|| true);
        launcher.input_source = InputSource::Keyboard;
        egui.options_mut(|o| o.zoom_with_keyboard = false);
        let waker: nightjar_desktop_config::hosts_types::Waker = Arc::new(|| {});
        let mut app = Self {
            sdl,
            egui,
            hosts,
            store,
            launcher,
            model: UiHosts::without_discovery(Vec::new(), waker),
            ids: HashMap::new(),
            handed: HashMap::new(),
            next_id: 0,
            pads_view: PadsView::default(),
            multichannel,
            pads: Pads::default(),
            keyboard: Keyboard::default(),
            stream_keyboard: false,
            stream_mouse_mode: MouseMode::Capture,
            stream_capture_system_keys: true,
            applied_input_mode: StreamInputMode::default(),
            tx,
            rx,
            input: Vec::new(),
            commands: Vec::new(),
            next_session_id: 0,
            connecting: None,
            failed: None,
            pending_replace: None,
            running: None,
            running_launch: None,
            held_keys: BTreeSet::new(),
            held_mouse_buttons: BTreeSet::new(),
            overlay: Overlay::default(),
            window: (1920, 1080),
            points_per_pixel: 1.0,
            input_source: InputSource::Keyboard,
            quit: false,
            dirty: true,
            repaint_at: None,
            guide_check_until: None,
            art_frame: 0,
            art_used: HashMap::new(),
            art_landed: false,
            launcher_awake_until: None,
            was_streaming: false,
            screen_awake_applied: None,
        };
        app.pads.configure(&app.launcher.settings);
        app.pads.set_mappings(app.store.controller_mappings());
        app.model.discovering = true;
        app.model.has_identity = true;
        app.sync_model();
        Ok(app)
    }

    /// The size the pointer's positions are measured against ([`Gfx::pointer_area`]).
    ///
    /// [`Gfx::pointer_area`]: crate::gfx::Gfx::pointer_area
    pub fn set_window(&mut self, size: (i32, i32)) {
        self.window = size;
    }

    fn streaming(&self) -> bool {
        self.running.is_some()
    }

    fn is_connecting_session(&self, session_id: u64) -> bool {
        self.connecting.as_ref().is_some_and(|c| c.session_id == session_id)
    }

    fn is_running_session(&self, session_id: u64) -> bool {
        self.running.as_ref().is_some_and(|r| r.session_id == session_id)
    }

    /// Input goes to the game: a stream with its Control Center closed and no launch curtain.
    fn streaming_input(&self) -> bool {
        self.running.is_some() && !self.overlay.open && !self.curtain_down()
    }

    /// Synchronises SDL's pointer visibility, relative mouse mode, and webOS Meta-key policy
    /// with whether input is currently going to the streamed game (pausing cleanly while the
    /// Control Center, launch curtain, or on-screen keyboard is up, and restoring on stream end
    /// or exit).
    fn sync_stream_input_mode(&mut self) {
        let keyboard_up = self.stream_keyboard_up();
        let desired = StreamInputMode::for_state(
            self.streaming_input() && !keyboard_up,
            self.stream_mouse_mode,
            self.stream_capture_system_keys,
        );
        let current = self.applied_input_mode;
        if desired == current {
            return;
        }
        // Leave relative mode before restoring the cursor surface so SDL redraws the normal cursor.
        if !desired.relative_mouse && current.relative_mouse {
            let _ = self.sdl.set_relative_mouse_mode(false);
        }
        if !desired.cursor_hidden && current.cursor_hidden {
            self.sdl.show_cursor(true);
        }
        if desired.cursor_hidden && !current.cursor_hidden {
            self.sdl.show_cursor(false);
            self.sdl.hide_pointer();
        }
        if desired.relative_mouse && !current.relative_mouse
            && !self.sdl.set_relative_mouse_mode(true)
        {
            logf!("SDL_SetRelativeMouseMode(true) failed: {}", self.sdl.error());
        }
        if desired.capture_meta != current.capture_meta {
            self.sdl.hint(
                "SDL_WEBOS_ACCESS_POLICY_KEYS_META",
                if desired.capture_meta { "true" } else { "false" },
            );
        }
        self.applied_input_mode = desired;
    }

    fn curtain_down(&self) -> bool {
        self.overlay.curtain.as_ref().is_some_and(|c| c.down())
    }

    /// The curtain's Show PC screen: it lifts here, and a host that lifts its own is told.
    fn curtain_show_screen(&mut self) {
        let tell = self.overlay.curtain_native;
        let Some(c) = self.overlay.curtain.as_mut() else {
            return;
        };
        let tell = tell && c.host_dismissible();
        if c.dismiss().is_none() {
            return;
        }
        if tell && let Some(running) = &self.running {
            let client = running.client.detached();
            std::thread::spawn(move || {
                if let Err(e) = client.dismiss_launch_curtain() {
                    logf!("launch curtain: the PC did not take Show PC screen: {e}");
                }
            });
        }
        self.sync_stream_input_mode();
        self.dirty = true;
    }

    /// The curtain's Cancel: the start ends, the game keeps what the PC made of it.
    fn curtain_cancel(&mut self) {
        self.overlay.curtain = None;
        self.end_stream(false, None);
    }

    fn uuid_of(&self, id: u64) -> Option<String> {
        self.model.get(id).map(|h| h.record.unique_id.clone())
    }

    fn id_of(&self, uuid: &str) -> Option<u64> {
        self.ids.get(uuid).copied()
    }

    // ---------------------------------------------------------------- the interface's model

    /// Brings the interface's PCs in line with `hosts.json` and the engine's polling.
    fn sync_model(&mut self) {
        let records = self.store.hosts();
        let snapshots: HashMap<String, HostSnapshot> = self
            .hosts
            .snapshots()
            .into_iter()
            .map(|s| (s.entry.shared.unique_id.clone(), s))
            .collect();
        let mut keep = Vec::new();
        for record in records.into_iter().filter(|r| !r.unique_id.is_empty()) {
            let uuid = record.unique_id.clone();
            let id = match self.ids.get(&uuid) {
                Some(id) => *id,
                None => {
                    self.next_id += 1;
                    self.ids.insert(uuid.clone(), self.next_id);
                    self.next_id
                }
            };
            keep.push(id);
            if self.model.get(id).is_none() {
                let mut host = UiHost::new(id, record.clone());
                // The games Home showed last time, until the PC answers.
                host.set_classic_apps(self.store.classic_apps(&uuid));
                self.model.list.push(host);
            }
            let Some(host) = self.model.get_mut(id) else {
                continue;
            };
            host.record = record;
            if let Some(snapshot) = snapshots.get(&uuid) {
                let was_reach = host.reach;
                host.reach = match snapshot.state {
                    HostReachState::Online => Reach::Online,
                    HostReachState::Offline => Reach::Offline,
                    HostReachState::Unknown => Reach::Unknown,
                };
                if was_reach != Reach::Online && host.reach == Reach::Online && !host.art_retry.is_empty() {
                    let now = Instant::now();
                    for at in Arc::make_mut(&mut host.art_retry).values_mut() {
                        *at = now;
                    }
                }
                if let Some(info) = &snapshot.server_info {
                    let mut info = info.clone();
                    // What the native API added stays on the serverinfo the poll replaced.
                    merge_native(&mut info, host.native.capabilities.as_ref());
                    host.info = Some(info);
                }
                host.error = snapshot.unreachable.clone();
            }
            host.sync_classic();
        }
        let before = self.model.list.len();
        self.model.list.retain(|h| keep.contains(&h.id));
        if self.model.list.len() != before {
            self.art_landed = true;
        }
        // A paired PC that is online lists its games for Home at once, as on the desktop.
        let due: Vec<u64> = self
            .model
            .list
            .iter()
            .filter(|h| {
                h.reach == Reach::Online
                    && h.record.server_certificate.is_some()
                    && matches!(h.apps, Apps::NotLoaded)
            })
            .map(|h| h.id)
            .collect();
        for id in due {
            self.load_apps(id);
        }
        // A host with the native API (Rubylight) is read for its library, session and the rest,
        // at most every 30 seconds while it is online.
        let native_due: Vec<(u64, String)> = self
            .model
            .list
            .iter_mut()
            .filter(|h| {
                h.reach == Reach::Online
                    && h.record.server_certificate.is_some()
                    && h.info.as_ref().is_some_and(|i| i.capabilities.has(Feature::NativeApi))
                    && !h.native.loading
                    && h.native.full_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
            })
            .map(|h| {
                h.native.loading = true;
                h.native.full_at = Some(Instant::now());
                (h.id, h.record.unique_id.clone())
            })
            .collect();
        for (_, uuid) in native_due {
            self.hosts.load_native(&uuid);
        }
        self.dirty = true;
    }

    fn load_apps(&mut self, id: u64) {
        if let Some(uuid) = self.uuid_of(id) {
            if let Some(host) = self.model.get_mut(id)
                && !matches!(host.apps, Apps::Loaded(_))
            {
                host.apps = Apps::Loading;
            }
            self.hosts.load_apps(&uuid);
        }
    }

    // ---------------------------------------------------------------- input

    fn egui_key(&mut self, key: Key, pressed: bool, repeat: bool) {
        self.input.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers: Modifiers::NONE,
        });
        self.dirty = true;
    }

    fn set_input_source(&mut self, source: InputSource) {
        self.input_source = source;
        self.launcher.input_source = source;
    }

    fn pad_input_source(&self, instance_id: i32) -> InputSource {
        let style = self
            .pads
            .brand(instance_id)
            .map(|brand| nightjar_desktop_ui::glyphs::Style::of_brands([brand]))
            .unwrap_or_else(|| nightjar_desktop_ui::glyphs::Style::of(&self.pads_view));
        InputSource::Pad(style)
    }

    fn in_controller_test(&self) -> bool {
        !self.streaming()
            && self.launcher.screen == Screen::Controllers
            && self.launcher.controller_test
    }

    /// Restores the launcher's global controller settings (undoing any per-PC/per-game override
    /// applied while launching or streaming) and refreshes the UI's controller view.
    fn restore_pads(&mut self) {
        self.pads.configure(&self.launcher.settings);
        self.pads_view = self.pads.view();
    }

    /// Releases every held gamepad button/axis/touch, keyboard key, mouse button and rumble motor
    /// on the PC (when opening the Control Center, ending a stream, or shutting down).
    fn release_stream_inputs(&mut self) {
        self.release_shortcut();
        let keys = std::mem::take(&mut self.held_keys);
        let mouse = std::mem::take(&mut self.held_mouse_buttons);
        if let Some(running) = &self.running {
            let pads = &mut self.pads;
            running.session.input(|q| {
                pads.release(q);
                for vk in keys {
                    let _ = q.send_keyboard(0x8000 | vk, false, 0, 0);
                }
                for button in mouse {
                    let _ = q.send_mouse_button(button, false);
                }
            });
        }
        self.pads.stop_rumble(self.sdl);
    }

    /// A navigation press for the interface: through the launcher, which focuses a page's first
    /// item when nothing has focus, as the desktop does for a controller. While the Control Center
    /// is open and nothing holds focus (and no popup is open), recovers focus with Tab.
    fn nav_tap(&mut self, key: Key) {
        let events = if self.streaming() {
            let lost = self.overlay.open
                && matches!(
                    key,
                    Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight | Key::Enter
                )
                && self.egui.memory(|m| m.focused().is_none())
                && !egui::Popup::is_any_open(&self.egui);
            if lost {
                self.overlay.focus_first = true;
                self.egui.request_repaint();
                nightjar_desktop_ui::gui::tap(Key::Tab).to_vec()
            } else {
                nightjar_desktop_ui::gui::tap(key).to_vec()
            }
        } else {
            self.launcher.controller_key(&self.egui, key)
        };
        self.input.extend(events);
        self.dirty = true;
    }

    fn nav_key(nav: Nav) -> Option<Key> {
        Some(match nav {
            Nav::Up => Key::ArrowUp,
            Nav::Down => Key::ArrowDown,
            Nav::Left => Key::ArrowLeft,
            Nav::Right => Key::ArrowRight,
            Nav::Ok => Key::Enter,
            Nav::Back => Key::Escape,
            Nav::Menu => Key::F2,
            Nav::Delete => Key::Backspace,
            Nav::Digit(_) | Nav::Dot => return None,
        })
    }

    pub fn sdl_event(&mut self, e: &SdlEvent) {
        match e.kind() {
            sdl::USEREVENT => {}
            sdl::QUIT | sdl::APP_TERMINATING => self.quit = true,
            sdl::APP_WILL_ENTER_BACKGROUND => self.went_to_background(),
            sdl::APP_DID_ENTER_FOREGROUND => {
                self.dirty = true;
                for uuid in self.ids.keys() {
                    self.hosts.refresh(uuid);
                }
            }
            sdl::WINDOWEVENT => match e.window_event() {
                sdl::WINDOWEVENT_HIDDEN | sdl::WINDOWEVENT_MINIMIZED => self.went_to_background(),
                sdl::WINDOWEVENT_CLOSE => self.quit = true,
                sdl::WINDOWEVENT_SIZE_CHANGED => self.dirty = true,
                _ => self.dirty = true,
            },
            sdl::KEYDOWN => {
                self.keyboard.take_pending();
                self.key(true, e.key());
            }
            sdl::KEYUP => self.key(false, e.key()),
            sdl::TEXTINPUT => {
                let key_text = self.keyboard.take_pending();
                self.text_input(e.text(), key_text);
            }
            sdl::MOUSEMOTION => {
                let (x, y, xrel, yrel) = e.motion();
                if self.streaming_input() {
                    if self.stream_mouse_mode != MouseMode::Absolute {
                        let dx = xrel.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        let dy = yrel.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        if dx != 0 || dy != 0 {
                            self.with_input(|q| {
                                let _ = q.send_mouse_move(dx, dy);
                            });
                        }
                    } else {
                        let (w, h) = self.window;
                        self.with_input(|q| {
                            let _ = q.send_mouse_position(x as i16, y as i16, w as i16, h as i16);
                        });
                    }
                } else {
                    self.set_input_source(InputSource::None);
                    let at = self.point(x, y);
                    self.input.push(egui::Event::PointerMoved(at));
                    self.dirty = true;
                }
            }
            sdl::MOUSEBUTTONDOWN | sdl::MOUSEBUTTONUP => {
                let down = e.kind() == sdl::MOUSEBUTTONDOWN;
                let (b, x, y) = e.mouse_button();
                if self.streaming_input() {
                    let (w, h) = self.window;
                    if let Some(button) = input::mouse_button_for(b) {
                        if down {
                            self.held_mouse_buttons.insert(button);
                        } else {
                            self.held_mouse_buttons.remove(&button);
                        }
                        let send_abs = self.stream_mouse_mode == MouseMode::Absolute;
                        self.with_input(|q| {
                            if send_abs {
                                let _ = q.send_mouse_position(x as i16, y as i16, w as i16, h as i16);
                            }
                            let _ = q.send_mouse_button(button, down);
                        });
                    }
                } else {
                    let button = match b {
                        3 => PointerButton::Secondary,
                        2 => PointerButton::Middle,
                        _ => PointerButton::Primary,
                    };
                    let pos = self.point(x, y);
                    if !down {
                        self.keyboard.clicked(pos);
                    }
                    self.input.push(egui::Event::PointerButton {
                        pos,
                        button,
                        pressed: down,
                        modifiers: Modifiers::NONE,
                    });
                    self.dirty = true;
                }
            }
            sdl::MOUSEWHEEL => {
                let (x, y) = e.wheel();
                if self.streaming_input() {
                    self.with_input(|q| {
                        let _ = q.send_scroll(y.clamp(-127, 127) as i8);
                    });
                } else {
                    self.input.push(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: vec2(x as f32, y as f32),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: Modifiers::NONE,
                    });
                    self.dirty = true;
                }
            }
            sdl::CONTROLLERDEVICEADDED => {
                if let Some((name, instance_id)) = self.pads.added(self.sdl, e.controller_which()) {
                    self.pads_view = self.pads.view();
                    self.toast(format!("Controller connected: {name}"));
                    if let Some(running) = &self.running {
                        let pads = &mut self.pads;
                        running.session.input(|q| pads.announce(q, instance_id));
                    }
                }
            }
            sdl::CONTROLLERDEVICEREMOVED => {
                let which = e.controller_which();
                if let Some(running) = &self.running {
                    let pads = &mut self.pads;
                    running.session.input(|q| pads.release_mouse(q, which));
                }
                if let Some(number) = self.pads.removed(self.sdl, which) {
                    self.pads_view = self.pads.view();
                    self.toast("Controller disconnected".to_owned());
                    if let Some(running) = &self.running {
                        let pads = &self.pads;
                        running.session.input(|q| pads.send_removed(q, number));
                    }
                }
            }
            sdl::CONTROLLERBUTTONDOWN | sdl::CONTROLLERBUTTONUP => {
                let down = e.kind() == sdl::CONTROLLERBUTTONDOWN;
                if down {
                    self.launcher_awake_until = Some(Instant::now() + LAUNCHER_AWAKE);
                }
                let which = e.controller_which();
                let button = e.controller_button();
                if self.running.is_some() && !self.overlay.open && self.curtain_down() {
                    if down {
                        self.set_input_source(self.pad_input_source(which));
                        let swap = self.pads.swap_face_buttons();
                        let (ok, back) = if swap {
                            (sdl::pad::B, sdl::pad::A)
                        } else {
                            (sdl::pad::A, sdl::pad::B)
                        };
                        if button == ok {
                            self.curtain_show_screen();
                        } else if button == back || button == sdl::pad::BACK {
                            self.curtain_cancel();
                        }
                    }
                } else if self.streaming_input() {
                    if button == sdl::pad::GUIDE || button == sdl::pad::BACK {
                        self.guide_check_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                    let mut action = None;
                    if let Some(running) = &self.running {
                        let pads = &mut self.pads;
                        action = running.session.input(|q| pads.button(q, which, button, down));
                    }
                    self.pad_action(action);
                } else {
                    // The Controller test page shows what the controller sends.
                    self.pads.observe_button(which, button, down);
                    if down && !self.in_controller_test() {
                        self.set_input_source(self.pad_input_source(which));
                        if matches!(button, sdl::pad::LEFTSHOULDER | sdl::pad::RIGHTSHOULDER) {
                            let forward = button == sdl::pad::RIGHTSHOULDER;
                            if self.overlay.open {
                                if self.overlay.page == MenuPage::Grid {
                                    self.overlay.center.request_step(forward);
                                }
                            } else if !self.streaming() && self.connecting.is_none() {
                                let mut commands = Vec::new();
                                self.launcher
                                    .step_destination(&self.egui, forward, &mut commands);
                                for command in commands {
                                    self.command(command);
                                }
                            }
                        } else {
                            let swap = if self.streaming() {
                                self.pads.swap_face_buttons()
                            } else {
                                self.launcher.settings.swap_face_buttons
                            };
                            if let Some(key) =
                                input::nav_for_button(button, swap).and_then(Self::nav_key)
                            {
                                self.nav(key);
                            }
                        }
                    }
                    self.dirty = true;
                }
            }
            sdl::CONTROLLERAXISMOTION => {
                let which = e.controller_which();
                let (axis, value) = e.controller_axis();
                if self.streaming_input() {
                    if let Some(running) = &self.running {
                        let pads = &mut self.pads;
                        running.session.input(|q| pads.axis(q, which, axis, value));
                    }
                } else {
                    self.pads.observe_axis(which, axis, value);
                    if self.overlay.open
                        && matches!(axis, sdl::pad::AXIS_TRIGGERLEFT | sdl::pad::AXIS_TRIGGERRIGHT)
                    {
                        let right = axis == sdl::pad::AXIS_TRIGGERRIGHT;
                        if let Some(forward) = self.overlay.triggers.pull(right, value)
                            && self.overlay.page == MenuPage::Grid
                        {
                            self.set_input_source(self.pad_input_source(which));
                            self.overlay.center.request_step(forward);
                            self.dirty = true;
                        }
                    } else if !self.in_controller_test()
                        && let Some(key) =
                            self.pads.stick_nav(which, axis, value).and_then(Self::nav_key)
                    {
                        self.set_input_source(self.pad_input_source(which));
                        self.nav(key);
                    }
                    if self.launcher.screen == Screen::Controllers {
                        self.dirty = true;
                    }
                }
            }
            sdl::CONTROLLERTOUCHPADDOWN | sdl::CONTROLLERTOUCHPADMOTION | sdl::CONTROLLERTOUCHPADUP => {
                if self.streaming_input()
                    && let Some(running) = &self.running
                {
                    let pads = &mut self.pads;
                    running.session.input(|q| pads.touchpad(q, e));
                }
            }
            sdl::CONTROLLERSENSORUPDATE => {
                if self.streaming_input()
                    && let Some(running) = &self.running
                {
                    let pads = &mut self.pads;
                    running.session.input(|q| pads.sensor(q, e));
                }
            }
            _ => {}
        }
    }

    /// What a controller asked for in a stream.
    fn pad_action(&mut self, action: Option<PadAction>) {
        match action {
            Some(PadAction::Menu) => self.open_menu(),
            Some(PadAction::Quit) => self.end_stream(false, None),
            Some(PadAction::Mouse(on)) => {
                let text = self.pads.mouse_toast(on);
                self.toast(text);
            }
            None => {}
        }
    }

    /// A window position in the interface's points.
    fn point(&self, x: i32, y: i32) -> Pos2 {
        Pos2::new(x as f32 * self.points_per_pixel, y as f32 * self.points_per_pixel)
    }

    fn with_input(&self, f: impl FnOnce(&mut nightjar_core::input::InputQueue)) {
        if let Some(running) = &self.running {
            running.session.input(f);
        }
    }

    fn key(&mut self, down: bool, key: sdl::Key) {
        if self.running.is_some() && !self.overlay.open && self.curtain_down() {
            if down && !key.repeat {
                match input::nav_for_key(&key) {
                    Some(Nav::Back) => self.curtain_cancel(),
                    Some(Nav::Ok) => self.curtain_show_screen(),
                    _ => {}
                }
            }
            return;
        }
        if self.streaming_input() {
            if self.stream_keyboard_up() {
                // Back closes the keyboard, not the stream: the Control Center stays shut.
                if input::is_back_key(&key) {
                    if down && !key.repeat {
                        self.close_stream_keyboard();
                    }
                    return;
                }
                // Its text arrives as TEXTINPUT; Backspace, Enter and shortcuts stay keys.
                if input::types_text(&key) {
                    return;
                }
            }
            if input::is_exit_key(&key) || input::is_menu_chord(&key) {
                // Long-press Back (Exit) or Ctrl+Alt+Shift+Tab always opens the Control Center.
                if down && !key.repeat {
                    self.open_menu();
                }
                return;
            }
            if input::is_back_key(&key) {
                if self.stream_capture_system_keys {
                    // SDL-webOS delivers USB keyboard Esc and TV remote BACK identically as
                    // SCANCODE_WEBOS_BACK / SCANCODE_AC_BACK with no device id on SDL_KeyboardEvent.
                    // Forward as Esc when Send system keys is on; only send release if pressed
                    // while streaming so closing the on-screen keyboard never leaks a stray Esc up.
                    let send = if down {
                        self.held_keys.insert(input::VK_ESCAPE);
                        true
                    } else {
                        self.held_keys.remove(&input::VK_ESCAPE)
                    };
                    if send {
                        let modifiers = input::modifiers(key.modifiers);
                        self.with_input(|q| {
                            let _ = q.send_keyboard(0x8000 | input::VK_ESCAPE, down, modifiers, 0);
                        });
                    }
                } else if down && !key.repeat {
                    // A held Back repeats; only its first press opens the Control Center.
                    self.open_menu();
                }
                return;
            }
            if let Some(vk) = input::virtual_key_for(&key) {
                if down {
                    self.held_keys.insert(vk);
                } else {
                    self.held_keys.remove(&vk);
                }
                let modifiers = input::modifiers(key.modifiers);
                self.with_input(|q| {
                    let _ = q.send_keyboard(0x8000 | vk, down, modifiers, 0);
                });
            }
            return;
        }
        self.set_input_source(InputSource::Keyboard);
        let mut nav = input::nav_for_key(&key);
        // A held Back must not close what its first press opened.
        if key.repeat && matches!(nav, Some(Nav::Back)) {
            return;
        }
        // In a text field a keyboard's Space types a space rather than choosing.
        if nav == Some(Nav::Ok) && key.keycode == 0x20 && self.keyboard.typing() {
            nav = None;
        }
        match nav {
            Some(Nav::Digit(d)) => {
                if down {
                    self.key_text(char::from(b'0' + d).to_string());
                }
            }
            Some(Nav::Dot) => {
                if down {
                    self.key_text(".".into());
                }
            }
            Some(nav) => {
                let Some(k) = Self::nav_key(nav) else {
                    return;
                };
                if matches!(nav, Nav::Up | Nav::Down | Nav::Left | Nav::Right) {
                    self.sdl.hide_pointer();
                    self.keyboard.arrowed();
                }
                if nav == Nav::Ok {
                    // OK on a text field opens the TV's keyboard; its release stays here too.
                    if down && !key.repeat && self.keyboard.open_on_ok(self.sdl) {
                        self.dirty = true;
                        return;
                    }
                    if !down && self.keyboard.take_ok_release() {
                        return;
                    }
                }
                if down {
                    if self.overlay.open && nav == Nav::Back {
                        self.menu_back();
                        return;
                    }
                    if key.repeat {
                        self.egui_key(k, true, true);
                    } else {
                        self.nav(k);
                    }
                }
            }
            None => {
                // A USB keyboard's letters and signs, for the address and name fields.
                let k = key.keycode;
                if down && (0x20..0x7F).contains(&k) {
                    let mut c = (k as u8) as char;
                    if key.modifiers & sdl::KMOD_SHIFT != 0 {
                        c = c.to_ascii_uppercase();
                    }
                    self.key_text(c.to_string());
                }
            }
        }
        self.dirty = true;
    }

    /// Text a key press gives, until SDL's own text for the same press replaces it.
    fn key_text(&mut self, text: String) {
        self.keyboard.key_text(self.input.len());
        self.input.push(egui::Event::Text(text));
    }

    /// Text from the TV's keyboard, or SDL's text for the key press just handled (with the
    /// keyboard layout and Shift applied), which replaces that press's own.
    fn text_input(&mut self, text: String, key_text: Option<usize>) {
        if self.streaming_input() {
            if self.stream_keyboard_up() {
                let text: String = text.chars().filter(|c| !c.is_control()).collect();
                self.with_input(|q| {
                    let _ = q.send_text(&text);
                });
            }
            return;
        }
        if apply_text_input(&mut self.input, text, key_text) {
            self.dirty = true;
        }
    }

    /// Opens the TV's keyboard over the stream, its text typed on the PC.
    fn open_stream_keyboard(&mut self) {
        self.close_menu();
        if !self.sdl.has_screen_keyboard() {
            self.toast("This TV has no on-screen keyboard.".to_owned());
            return;
        }
        self.sdl.start_text();
        self.stream_keyboard = true;
        self.sync_stream_input_mode();
        self.toast("Type on the PC. BACK closes the keyboard.".to_owned());
    }

    fn close_stream_keyboard(&mut self) {
        if std::mem::take(&mut self.stream_keyboard) {
            self.sdl.stop_text();
            self.sync_stream_input_mode();
        }
    }

    /// Whether the stream's keyboard is still up: the TV can close it on its own (its close key).
    fn stream_keyboard_up(&mut self) -> bool {
        if self.stream_keyboard && !self.sdl.text_active() {
            self.stream_keyboard = false;
        }
        self.stream_keyboard
    }

    fn nav(&mut self, key: Key) {
        if matches!(key, Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight) {
            self.keyboard.arrowed();
        }
        if self.overlay.open && key == Key::Escape {
            self.menu_back();
            return;
        }
        self.nav_tap(key);
    }

    // ---------------------------------------------------------------- commands

    fn toast(&mut self, text: String) {
        if self.streaming() {
            self.overlay.toast = Some((text, Instant::now()));
        } else {
            self.launcher.toast(text);
        }
        self.dirty = true;
    }

    fn unavailable(&mut self) {
        self.toast("Not available on the TV.".to_owned());
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Launch { host, app, resume }
            | Command::LaunchUnasked { host, app, resume } => self.launch(
                host,
                app,
                LaunchIntent {
                    resume_only: resume,
                    ..Default::default()
                },
            ),
            Command::StreamHereToo { host, app, resume } => self.launch(
                host,
                app,
                LaunchIntent {
                    join_running: true,
                    resume_only: resume,
                    ..Default::default()
                },
            ),
            Command::QuitAndLaunch { host, app, .. } => self.launch(
                host,
                app,
                LaunchIntent {
                    confirm_replace: true,
                    ..Default::default()
                },
            ),
            Command::ContinueHere { host, app } => self.launch(
                host,
                app,
                LaunchIntent {
                    resume_only: true,
                    continue_here: true,
                    ..Default::default()
                },
            ),
            Command::StreamTooAfterFailedMove { host, app } => self.launch(
                host,
                app,
                LaunchIntent {
                    join_running: true,
                    resume_only: true,
                    ..Default::default()
                },
            ),
            Command::ConfirmReplace => {
                if let Some(mut spec) = self.pending_replace.take() {
                    spec.intent.confirm_replace = true;
                    self.launch(spec.host, spec.app, spec.intent);
                }
            }
            Command::RetryLaunch => {
                if let Some(spec) = self.failed.take() {
                    self.launch(spec.host, spec.app, spec.intent);
                }
            }
            Command::CancelConnect => {
                if let Some(connecting) = self.connecting.take() {
                    connecting.interrupt.interrupt();
                    self.restore_pads();
                }
            }
            Command::QuitApp { host, .. } | Command::CloseGame(host) => {
                if let Some(uuid) = self.uuid_of(host) {
                    self.hosts.quit_app(&uuid);
                }
            }
            Command::Pair(host) => {
                if let Some(uuid) = self.uuid_of(host) {
                    let pin = nightjar_core::hosts::pairing::random_pin();
                    self.launcher.dialog = Dialog::Pairing {
                        host,
                        pin: pin.clone(),
                    };
                    self.hosts.pair(&uuid, pin);
                }
            }
            Command::CancelPair => {}
            Command::SleepOffer { host, ask } => self.power(host, ask, None, None),
            Command::Sleep { host, ask, token, at } => {
                let at = self.handed_at(ask, at);
                self.power(host, ask, None, Some((token, at)));
            }
            Command::PcPowerOffer { host, ask, action } => self.power(host, ask, Some(action), None),
            Command::PcPower { host, ask, action, token, at } => {
                let at = self.handed_at(ask, at);
                self.power(host, ask, Some(action), Some((token, at)));
            }
            Command::InstallUpdate { host } => {
                if let Some(uuid) = self.uuid_of(host) {
                    let name = self.host_name(host);
                    let client = self.hosts.client(&uuid);
                    let send = crate::power::sender(self.tx.clone());
                    std::thread::spawn(move || {
                        crate::power::install_update(client, uuid, name, |answer| {
                            send(answer);
                            crate::sdl::wake();
                        });
                    });
                }
            }
            Command::ApprovePairing { host, request, name, pin } => {
                self.answer_pairing(host, request, name, Some(pin));
            }
            Command::DenyPairing { host, request, name } => {
                self.answer_pairing(host, request, name, None);
            }
            Command::Unpair(host) => {
                if let Some(uuid) = self.uuid_of(host) {
                    self.hosts.unpair(&uuid);
                }
            }
            Command::Remove(host) => {
                if let Some(uuid) = self.uuid_of(host) {
                    self.hosts.remove(&uuid);
                    self.ids.remove(&uuid);
                }
                self.sync_model();
            }
            Command::Rename { host, alias } => {
                if let Some(uuid) = self.uuid_of(host) {
                    self.hosts.rename(&uuid, &alias);
                }
            }
            Command::AddHost(text) => {
                let text = text.trim().to_owned();
                if !text.is_empty() {
                    self.launcher.dialog = Dialog::None;
                    self.hosts.add_manual(text.clone());
                    self.launcher.toast(format!("Looking for a PC at {text}…"));
                }
            }
            Command::Wake(host) => {
                if !self.launcher.settings.wake_on_lan {
                    self.launcher
                        .toast("Wake-on-LAN is turned off in Settings.".to_owned());
                    return;
                }
                if let Some(uuid) = self.uuid_of(host) {
                    self.hosts.wake(&uuid);
                    self.launcher
                        .toast("Wake-on-LAN sent. The PC can take a minute to come online.".to_owned());
                }
            }
            Command::CancelWake => {}
            Command::Refresh(host) | Command::ReadAppsAgain(host) => {
                if let Some(uuid) = self.uuid_of(host) {
                    self.hosts.refresh(&uuid);
                    self.hosts.load_apps(&uuid);
                }
            }
            Command::LoadApps(host) => {
                if matches!(self.model.get(host).map(|h| &h.apps), Some(Apps::NotLoaded)) {
                    self.load_apps(host);
                }
            }
            Command::OpenApps(host) => {
                if !matches!(self.model.get(host).map(|h| &h.apps), Some(Apps::Loaded(_))) {
                    self.load_apps(host);
                }
                self.launcher.open(Screen::Apps(host));
            }
            Command::RequestArt { host, app, version } => {
                let uuid = self.uuid_of(host);
                if let (Some(uuid), Some(h)) = (uuid, self.model.get_mut(host))
                    && let Some(version) = h.begin_art(app, &version)
                {
                    self.hosts.load_cover(&uuid, app, &version);
                }
            }
            Command::SaveSettings => {
                if let Err(e) = self.store.save_settings(&self.launcher.settings) {
                    logf!("saving settings failed: {e}");
                }
                self.pads.configure(&self.launcher.settings);
                self.pads_view = self.pads.view();
            }
            Command::ControllerSettings => {
                self.command(Command::SaveSettings);
                self.launcher.open(Screen::Controllers);
                if self.launcher.controller_key.is_empty()
                    && let Some(pad) = self.pads_view.pads.first()
                {
                    let (key, name) = (pad.key.clone(), pad.name.clone());
                    self.command(Command::EditController { key, name });
                }
            }
            Command::EditController { key, name } => {
                self.command(Command::SaveControllerMapping);
                self.launcher.controller_mapping = self.pads.mappings.get(&key).cloned().unwrap_or_default();
                self.launcher.controller_mapping.name = name;
                self.launcher.controller_key = key;
            }
            Command::SaveControllerMapping => {
                if !self.launcher.controller_key.is_empty() {
                    let mut mappings = self.pads.mappings.clone();
                    mappings.insert(self.launcher.controller_key.clone(), self.launcher.controller_mapping.clone());
                    if let Err(e) = self.store.save_controller_mappings(&mappings) {
                        self.launcher.message("Could not save controller mapping", e.to_string());
                    }
                    self.pads.set_mappings(mappings);
                    self.pads_view = self.pads.view();
                }
            }
            Command::HostSettings(host) => {
                if let Some(h) = self.model.get(host) {
                    self.launcher.open_host_settings(host, h);
                }
            }
            Command::AppSettings { host, app } => {
                if let Some(h) = self.model.get(host) {
                    self.launcher.open_app_settings(host, h, app);
                }
            }
            Command::SaveHostSettings(_)
            | Command::SaveAppSettings(_)
            | Command::SetQuitOnLeave { .. }
            | Command::PinAddress { .. }
            | Command::WakeAddresses { .. } => {
                self.apply_record_command(command);
            }
            // A profile's own settings page, as the desktop opens it (desktop/src/app/command.rs).
            Command::ProfileSettings(id) => {
                if let Some(profile) = self.launcher.profiles.entries.iter().find(|p| p.id == id) {
                    let name = profile.name.clone();
                    let overrides = profile.settings.clone();
                    self.launcher.inherited_settings = self.launcher.settings.clone();
                    self.launcher.edit_settings = overrides.apply(&self.launcher.inherited_settings);
                    self.launcher.edit_overrides = overrides;
                    self.launcher.inherited_from = Vec::new();
                    self.launcher.edit_name = format!("{name} settings");
                    self.launcher.go(Screen::ProfileSettings(id));
                }
            }
            Command::SaveProfile(id) => {
                // The page's changes go into the profile before it is written.
                let overrides = self.launcher.edit_overrides.clone();
                if let Some(profile) = self.launcher.profiles.entries.iter_mut().find(|p| p.id == id) {
                    profile.settings = overrides;
                }
                self.command(Command::SaveProfiles);
            }
            Command::SaveProfiles => {
                if let Err(e) = self.store.save_profiles(&self.launcher.profiles) {
                    logf!("saving profiles failed: {e}");
                    self.launcher.message("Could not save profiles", e.to_string());
                }
            }
            Command::ToggleFavourite(entry) => {
                nightjar_policy::console::toggle_favourite(&mut self.launcher.favourites, entry);
                if let Err(e) = self.store.save_favourites(&self.launcher.favourites) {
                    logf!("saving favourites failed: {e}");
                }
            }
            Command::SetHidden { games, hidden } => {
                if nightjar_policy::console::set_hidden(&mut self.launcher.hidden_games, games, hidden)
                    && let Err(e) = self.store.save_hidden_games(&self.launcher.hidden_games)
                {
                    logf!("saving hidden games failed: {e}");
                }
            }
            Command::Shortcuts => self.launcher.open(Screen::Shortcuts),
            Command::SaveShortcuts => {
                if let Err(e) = self.store.save_shortcuts(&self.launcher.shortcuts) {
                    logf!("saving shortcuts failed: {e}");
                }
            }
            Command::SearchAgain => {
                self.launcher
                    .toast("Nightjar keeps looking for PCs on this network.".to_owned());
            }
            Command::Quit => self.quit = true,
            // Game facts, sign-in and the start screen are the desktop's: nothing to do here.
            Command::OpenOnStart(_)
            | Command::SetSignIn(_)
            | Command::SetGameInfoKeys(_)
            | Command::WantFacts(_)
            | Command::PinPassed
            | Command::PinCancelled => {}
            Command::OpenWebUi(url) => self.launcher.message("Open on another device", url),
            Command::Neural { host, game, app } => {
                // The game page's frame generation row: its panel reads the PC from its own
                // worker and wakes the loop when an answer lands.
                let client = self.uuid_of(host).ok_or_else(|| "This PC is no longer known.".to_owned()).and_then(|uuid| self.hosts.client(&uuid));
                match client {
                    Ok(client) => self.launcher.neural.open(host, game, app, Arc::new(crate::hosts::NeuralClient(client)), Arc::new(crate::sdl::wake)),
                    Err(error) => self.launcher.neural.fail(host, game, error),
                }
            }
            _ => self.unavailable(),
        }
    }

    fn host_name(&self, id: u64) -> String {
        self.model
            .get(id)
            .map(|h| h.display_name().to_owned())
            .unwrap_or_default()
    }

    /// The token time an offer kept, or the interface's monotonic copy of it.
    fn handed_at(&mut self, ask: u64, at: nightjar_desktop_ui::hosts_model::Handed) -> nightjar_core::hosts::power::Handed {
        self.handed
            .remove(&ask)
            .unwrap_or_else(|| nightjar_core::hosts::power::Handed::from_instant(at.0))
    }

    /// Asks the PC for a sleep (`action: None`) or power token, or spends one, on a worker.
    fn power(
        &mut self,
        host: u64,
        ask: u64,
        action: Option<nightjar_core::http::PcPower>,
        token: Option<(String, nightjar_core::hosts::power::Handed)>,
    ) {
        let Some(uuid) = self.uuid_of(host) else {
            return;
        };
        let name = self.host_name(host);
        let client = self.hosts.client(&uuid);
        let send = crate::power::sender(self.tx.clone());
        std::thread::spawn(move || {
            crate::power::run(client, uuid, ask, name, action, token, |answer| {
                send(answer);
                crate::sdl::wake();
            });
        });
    }

    /// Approves (with the PIN the device shows) or denies a device waiting to pair with the PC.
    fn answer_pairing(&mut self, host: u64, request: String, name: String, pin: Option<String>) {
        let Some(uuid) = self.uuid_of(host) else {
            return;
        };
        let client = self.hosts.client(&uuid);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let denied = pin.is_none();
            let result = client.and_then(|c| {
                match &pin {
                    Some(pin) => c.approve_pairing(&request, pin).map(|_| ()),
                    None => c.deny_pairing(&request).map(|_| ()),
                }
                .map_err(|e| e.to_string())
            });
            send_event(&tx, Event::PairingAnswer { uuid, request, name, denied, result });
        });
    }

    /// A per-PC or per-game setting changed in the interface: written to `hosts.json`, which the
    /// engine's host manager then reads again.
    fn apply_record_command(&mut self, command: Command) {
        match command {
            // What the PC's or the game's settings page edited, into its record, as the desktop does.
            Command::SaveHostSettings(host) => {
                let overrides = &self.launcher.edit_overrides;
                if let Some(h) = self.model.get_mut(host) {
                    h.record.settings = (!overrides.is_empty()).then(|| overrides.clone());
                }
            }
            Command::SaveAppSettings(host) => {
                if let (Some(h), Some(app)) = (self.model.get_mut(host), self.launcher.editing_app.as_ref()) {
                    h.record
                        .save_app_settings(&app.uuid, app.id, self.launcher.edit_overrides.clone());
                }
            }
            Command::SetQuitOnLeave { host, uuid, id, enabled } => {
                if let Some(h) = self.model.get_mut(host) {
                    h.record.set_quit_on_leave(&uuid, id, enabled);
                }
            }
            Command::PinAddress { host, address } => {
                if let Some(h) = self.model.get_mut(host) {
                    h.record.pinned_address = address;
                }
            }
            Command::WakeAddresses { host, macs } => {
                if let Some(h) = self.model.get_mut(host) {
                    h.record.own_wake_macs = macs;
                }
            }
            _ => {}
        }
        let records: Vec<_> = self.model.list.iter().map(|h| h.record.clone()).collect();
        match self.store.save_hosts(&records) {
            Ok(()) => self.hosts.reload(),
            Err(e) => logf!("saving the PCs failed: {e}"),
        }
    }

    fn launch(&mut self, host: u64, app_id: i32, intent: LaunchIntent) {
        if self.connecting.is_some() || self.running.is_some() {
            return;
        }
        let Some(h) = self.model.get(host) else {
            return;
        };
        let Some(uuid) = self.uuid_of(host) else {
            return;
        };
        let app = match &h.apps {
            Apps::Loaded(apps) => apps.iter().find(|a| a.id == app_id).cloned(),
            _ => None,
        };
        let Some(app) = app else {
            self.launcher
                .message("Can’t start", "The game is not in the PC’s list. Load the games again.");
            return;
        };
        let Some(address) = self.hosts.address(&uuid) else {
            return;
        };
        // The PC's and the game's own settings over the shared ones, as the desktop starts them.
        let mut settings = h.record.settings(&self.launcher.settings);
        if let Some(overrides) = h.record.app_settings(&app.uuid, app.id) {
            settings = overrides.apply(&settings);
        }
        let options = StreamOptions::from_settings(&settings, self.launcher.display, self.multichannel);
        // Chosen on another device: the TV has no PyroWave decoder, and says so (below).
        let pyrowave = settings.codec.is_pyrowave();
        let (width, height, fps) = (options.width, options.height, options.fps);
        // The controllers and mouse/keyboard modes follow this PC's and game's own settings.
        self.pads.configure(&settings);
        self.stream_mouse_mode = settings.mouse_mode;
        self.stream_capture_system_keys = settings.capture_system_keys;
        logf!(
            "launch {} on {}: {}x{}@{} {} kbps {}",
            app.name,
            h.display_name(),
            options.width,
            options.height,
            options.fps,
            options.bitrate_kbps,
            options.codec_name()
        );
        self.next_session_id += 1;
        let session_id = self.next_session_id;
        let interrupt = Interrupt::default();
        self.connecting = Some(Connecting {
            session_id,
            view: ConnectingView {
                app: app.name.clone(),
                host: h.display_name().to_owned(),
                stage: "Connecting".to_owned(),
                host_id: host,
                app_id,
                notice: None,
            },
            interrupt: interrupt.clone(),
            launch: LaunchSpec {
                host,
                app: app_id,
                intent,
            },
            pending_events: Vec::new(),
        });
        let request = stream::Request {
            session_id,
            uuid: uuid.clone(),
            address,
            app,
            options,
            gamepad_mask: self.pads.launch_mask(),
            intent,
        };
        stream::start(self.hosts.client(&uuid), request, self.tx.clone(), interrupt);
        // One toast shows at a time, so what the start has to say goes in one.
        let mut notices = Vec::new();
        if pyrowave {
            logf!("codec: PyroWave needs a GPU decoder this TV lacks; this stream uses Automatic");
            notices.push("PyroWave isn’t available on a TV: this stream uses Automatic.");
        }
        // Above 4K60 the TV's decoder may fall behind: said at every start, as Settings says it.
        if nightjar_desktop_ui::ui::tv_stream::stream_may_fall_behind(width, height, fps) {
            logf!("stream {width}x{height}@{fps} is above 4K60: the decoder may fall behind");
            notices.push(nightjar_desktop_ui::ui::tv_stream::fall_behind_warning());
        }
        if !notices.is_empty() {
            self.toast(notices.join(" "));
        }
        self.dirty = true;
    }

    // ---------------------------------------------------------------- the stream

    fn open_menu(&mut self) {
        if self.running.is_none() {
            return;
        }
        // Prime trigger hysteresis before `release_stream_inputs` zeroes raw axes.
        self.overlay.triggers.prime(self.pads.triggers_held());
        self.release_stream_inputs();
        self.close_stream_keyboard();
        self.overlay.open = true;
        self.overlay.page = MenuPage::Grid;
        self.overlay.focus_first = true;
        self.sync_stream_input_mode();
        self.dirty = true;
        self.refresh_host_audio();
    }

    /// Whether this stream's PC answers the native API (night mode, headphone surround).
    fn stream_native(&self) -> Option<(u64, String)> {
        let running = self.running.as_ref()?;
        let id = self.id_of(&running.uuid)?;
        let host = self.model.get(id)?;
        host.info
            .as_ref()
            .is_some_and(|i| i.capabilities.has(Feature::NativeApi))
            .then(|| (running.session_id, running.uuid.clone()))
    }

    /// Reads the PC's sound switches as the stream controls open, on a worker.
    fn refresh_host_audio(&mut self) {
        if !self.overlay.host_audio.wants_read() {
            return;
        }
        let Some((session_id, uuid)) = self.stream_native() else {
            return;
        };
        let Ok(client) = self.hosts.client(&uuid) else {
            return;
        };
        let offered = self.overlay.host_audio.offered();
        self.overlay.host_audio.busy = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            send_event(
                &tx,
                Event::HostAudio {
                    session_id,
                    answer: crate::extras::read_host_audio(&client, offered),
                },
            );
        });
    }

    /// Reads who plays along when due, on a worker.
    fn poll_guests(&mut self) {
        let Some((session_id, uuid)) = self.stream_native() else {
            return;
        };
        if !self.overlay.guests.start_read(Instant::now()) {
            return;
        }
        let client = match self.hosts.client(&uuid) {
            Ok(client) => client,
            Err(_) => return self.overlay.guests.read_failed(),
        };
        let offered = self.overlay.guests.offered();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            crate::guests::read(&client, offered, |answer| {
                send_event(&tx, Event::Guests { session_id, answer });
            });
        });
    }

    /// Sends one guest action, or keeps it until the read or action out answers.
    fn guest_action(&mut self, action: nightjar_core::http::GuestAction) {
        let Some((session_id, uuid)) = self.stream_native() else {
            return;
        };
        let Some(action) = self.overlay.guests.queue(action) else {
            return;
        };
        let client = self.hosts.client(&uuid);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let answer = match client {
                Ok(client) => crate::guests::act(&client, &action),
                Err(e) => crate::guests::GuestsAnswer::Changed(Err(e)),
            };
            send_event(&tx, Event::Guests { session_id, answer });
        });
    }

    /// Makes an invite to play over the internet with the PC's default permission.
    fn create_invite(&mut self) {
        let Some((session_id, uuid)) = self.stream_native() else {
            return;
        };
        self.overlay.guests.invite = crate::guests::Invite::Making;
        let client = self.hosts.client(&uuid);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let answer = match client {
                Ok(client) => crate::guests::make_invite(&client),
                Err(e) => crate::guests::GuestsAnswer::Invite(Err(e)),
            };
            send_event(&tx, Event::Guests { session_id, answer });
        });
    }

    /// Turns one of the PC's sound switches on or off; its answer sets what the menu shows.
    fn set_host_audio(&mut self, id: &'static str, on: bool) {
        if self.overlay.host_audio.busy {
            return;
        }
        let Some((session_id, uuid)) = self.stream_native() else {
            return;
        };
        let client = match self.hosts.client(&uuid) {
            Ok(client) => client,
            Err(e) => return self.toast(format!("Could not change the PC’s audio: {e}")),
        };
        self.overlay.host_audio.busy = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            send_event(
                &tx,
                Event::HostAudio {
                    session_id,
                    answer: crate::extras::write_host_audio(&client, id, on),
                },
            );
        });
    }

    fn close_menu(&mut self) {
        self.overlay.open = false;
        self.overlay.center.closed();
        self.overlay.page = MenuPage::Grid;
        self.overlay.menu_focus = None;
        self.sync_stream_input_mode();
        self.dirty = true;
    }

    fn menu_back(&mut self) {
        if self.overlay.page == MenuPage::Grid {
            self.close_menu();
        } else if self.overlay.page == MenuPage::Editor {
            self.overlay.page = MenuPage::Shortcuts;
            self.overlay.focus_first = true;
        } else {
            self.overlay.page = MenuPage::Grid;
            self.overlay.focus_first = true;
        }
        self.dirty = true;
    }

    /// Ends the stream; `quit` also closes the game. `message` explains why, if it wasn't asked.
    fn end_stream(&mut self, quit: bool, message: Option<String>) {
        if self.running.is_none() {
            return;
        }
        self.release_stream_inputs();
        let Some(running) = self.running.take() else {
            return;
        };
        self.close_stream_keyboard();
        nightjar_desktop_ui::theme::set_over_video(&self.egui, false);
        self.guide_check_until = None;
        self.close_menu();
        self.sync_stream_input_mode();
        self.overlay.sample = None;
        self.overlay.poor = false;
        self.pads.stop_motion(self.sdl);
        self.restore_pads();
        let uuid = running.uuid.clone();
        let client = if quit { self.hosts.client(&uuid).ok() } else { None };
        stream::stop(running, client);
        if let Some(message) = message {
            self.launcher.message("Stream ended", message);
        }
        if let Some(id) = self.id_of(&uuid) {
            self.hosts.refresh(&uuid);
            self.load_apps(id);
        }
        self.dirty = true;
    }

    fn reconnect(&mut self) {
        let launch = self.running_launch;
        self.end_stream(false, None);
        if let Some(spec) = launch {
            self.launch(
                spec.host,
                spec.app,
                LaunchIntent {
                    resume_only: true,
                    ..Default::default()
                },
            );
        }
    }

    fn went_to_background(&mut self) {
        if self.launcher.settings_dirty {
            let _ = self.store.save_settings(&self.launcher.settings);
            self.launcher.settings_dirty = false;
        }
        if self.running.is_some() {
            logf!("went to the background: stopping the stream, the game keeps running");
            self.end_stream(
                false,
                Some("The stream stopped when Nightjar went to the background. The game is still running on the PC: choose it to continue.".into()),
            );
        }
        if let Some(connecting) = self.connecting.take() {
            connecting.interrupt.interrupt();
            self.restore_pads();
        }
    }

    fn menu_chosen(&mut self, chosen: Chosen) {
        match chosen {
            Chosen::Tile("keyboard") => self.open_stream_keyboard(),
            Chosen::Tile("overlay") => {
                self.launcher.settings.overlay = !self.launcher.settings.overlay;
                let _ = self.store.save_settings(&self.launcher.settings);
            }
            Chosen::Tile("reconnect") => self.reconnect(),
            Chosen::Tile(id) if crate::extras::QuickSuspend::is_tile(id) => {
                let op = crate::extras::QuickSuspend::op_for(id);
                let request = self.overlay.suspend.request(op);
                self.send_control(ClientMessage::QuickSuspend(request));
                self.close_menu();
            }
            Chosen::Tile("save_clip") => {
                let request = self.overlay.replay.request(rubylight_protocol::stream_dvr::Op::SaveClip);
                self.send_control(ClientMessage::StreamDvr(request));
                self.toast("Saving the last moments as a clip on the PC…".to_owned());
            }
            Chosen::Tile("record") => {
                let op = if self.overlay.replay.recording() {
                    rubylight_protocol::stream_dvr::Op::StopRecord
                } else {
                    rubylight_protocol::stream_dvr::Op::StartRecord
                };
                let request = self.overlay.replay.request(op);
                self.send_control(ClientMessage::StreamDvr(request));
            }
            Chosen::Tile("controller_mouse") => {
                let mut on = false;
                if let Some(running) = &self.running {
                    let pads = &mut self.pads;
                    running.session.input(|q| on = pads.toggle_mouse(q));
                }
                self.close_menu();
                let text = self.pads.mouse_toast(on);
                self.toast(text);
            }
            Chosen::Tile("shortcuts") => {
                self.overlay.page = MenuPage::Shortcuts;
                self.overlay.focus_first = true;
            }
            Chosen::Tile("server_commands") => {
                self.overlay.page = MenuPage::Commands;
                self.overlay.focus_first = true;
            }
            Chosen::Tile("disconnect") => self.end_stream(false, None),
            Chosen::Tile("picture") => {
                self.toast("Picture: the TV’s settings key opens its picture settings.".to_owned())
            }
            Chosen::Tile(id) => {
                if let Some(exit) = [HostExit::End, HostExit::CloseGame, HostExit::QuitApp]
                    .into_iter()
                    .find(|exit| stream_menu::exit_id(*exit) == id)
                {
                    self.overlay.page = MenuPage::Confirm(exit);
                    self.overlay.focus_first = true;
                } else {
                    self.unavailable();
                }
            }
            Chosen::Shortcut(index) => {
                if let Some(keys) = self.launcher.shortcuts.data.get(index).map(|s| s.keys.clone()) {
                    self.close_menu();
                    self.send_shortcut(&keys);
                }
            }
            Chosen::Add => {
                self.overlay.draft = stream_menu::Draft::default();
                self.overlay.page = MenuPage::Editor;
                self.overlay.focus_first = true;
            }
        }
    }

    fn menu_leave(&mut self, leave: Leave) {
        match leave {
            Leave::Close => self.close_menu(),
            Leave::Disconnect => self.end_stream(false, None),
            Leave::Exit(exit) => {
                self.overlay.page = MenuPage::Confirm(exit);
                self.overlay.focus_first = true;
            }
        }
    }

    fn menu_confirmed(&mut self, exit: HostExit, yes: bool) {
        if !yes {
            self.overlay.page = MenuPage::Grid;
            self.overlay.focus_first = true;
            return;
        }
        match exit {
            HostExit::End => self.session_action(rubylight_native_api::session::ActionId::End),
            HostExit::CloseGame => {
                self.session_action(rubylight_native_api::session::ActionId::CloseGame)
            }
            HostExit::QuitApp => self.end_stream(true, None),
        }
    }

    // ---------------------------------------------------------------- worker events

    pub fn pump(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            self.on_event(event);
        }
        if self
            .overlay
            .toast
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(4))
        {
            self.overlay.toast = None;
            self.dirty = true;
        }
        if self.guide_check_until.is_some_and(|until| Instant::now() >= until) {
            self.guide_check_until = None;
        }
        if self.running.is_some() {
            self.update_stats();
        }
        self.follow_curtain();
        // A held Guide opens the Control Center once held long enough; a short press goes to the PC.
        if self.streaming_input()
            && let Some(running) = &self.running
        {
            let pads = &mut self.pads;
            let now = Instant::now();
            let mut open = false;
            running.session.input(|q| open = pads.guide_tick(q, now));
            if open {
                self.open_menu();
            }
        }
        if self.running.is_some() && self.overlay.curtain.is_none() {
            self.poll_guests();
        }
        if self.streaming_input()
            && self.pads.mouse_active()
            && let Some(running) = &self.running
        {
            let pads = &mut self.pads;
            let now = Instant::now();
            running.session.input(|q| pads.mouse_tick(q, now));
        }
        if self
            .overlay
            .shortcut_held
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_millis(80))
        {
            self.release_shortcut();
        }
        self.sync_stream_input_mode();
        self.sync_screensaver();
    }

    fn sync_screensaver(&mut self) {
        let now = Instant::now();
        let streaming = self.streaming();
        if self.was_streaming && !streaming {
            self.launcher_awake_until = Some(now + LAUNCHER_AWAKE);
        }
        self.was_streaming = streaming;
        if self.launcher_awake_until.is_some_and(|until| now >= until) {
            self.launcher_awake_until = None;
        }
        let want_awake = streaming || self.launcher_awake_until.is_some();
        if self.screen_awake_applied != Some(want_awake) {
            self.sdl.keep_screen_awake(want_awake);
            self.screen_awake_applied = Some(want_awake);
        }
    }

    fn on_event(&mut self, event: Event) {
        if let Some(session_id) = event.stream_session_id()
            && self.is_connecting_session(session_id)
            && let Some(connecting) = self.connecting.as_mut()
        {
            if connecting.pending_events.len() < 256 || matches!(event, Event::StreamEnded { .. }) {
                connecting.pending_events.push(event);
            }
            return;
        }
        match event {
            Event::HostsChanged => self.sync_model(),
            Event::Panel(display) => self.launcher.display = display,
            Event::Added { result } => {
                self.sync_model();
                match result {
                    Ok(name) => self.launcher.toast(format!("Added {name}.")),
                    Err(e) => self.launcher.message("PC not found", e),
                }
                self.dirty = true;
            }
            Event::Paired { uuid, result } => {
                self.sync_model();
                if let Some(id) = self.id_of(&uuid)
                    && self.launcher.pairing_finished(id, result)
                {
                    self.load_apps(id);
                }
                self.dirty = true;
            }
            Event::Apps { uuid, result } => {
                if let Some(id) = self.id_of(&uuid)
                    && let Some(host) = self.model.get_mut(id)
                {
                    match result {
                        Ok((mut apps, info)) => {
                            apps.sort_by_key(|a| a.host_index.unwrap_or(u32::MAX));
                            let mut info = *info;
                            merge_native(&mut info, host.native.capabilities.as_ref());
                            host.info = Some(info);
                            // Home's games for a PC without the native library, kept for when it is off.
                            if host.native_api() {
                                host.set_classic_apps(None);
                            } else if host.record.server_certificate.is_some() {
                                let classic = ClassicApps::of(&apps);
                                if host.set_classic_apps(Some(classic.clone()))
                                    && let Err(e) = self.store.save_classic_apps(&uuid, &classic)
                                {
                                    logf!("saving the games of {uuid} failed: {e}");
                                }
                            }
                            host.apps = Apps::Loaded(Arc::new(apps));
                        }
                        Err(e) => host.apps = Apps::Failed(e),
                    }
                    self.dirty = true;
                }
            }
            Event::Cover {
                uuid,
                app_id,
                version,
                image,
                ambient,
                prepared,
            } => {
                let Some(id) = self.id_of(&uuid) else {
                    return;
                };
                let egui = self.egui.clone();
                if let Some(host) = self.model.get_mut(id)
                    && host.art_versions.get(&app_id) == Some(&version)
                {
                    let glow = nightjar_desktop_ui::ambient::glow_of(&ambient);
                    Arc::make_mut(&mut host.ambient_glow).insert(app_id, glow);
                    let ambient = egui.load_texture(
                        format!("ambient-{id}-{app_id}"),
                        ambient,
                        egui::TextureOptions::LINEAR,
                    );
                    let ambient_id = ambient.id();
                    Arc::make_mut(&mut host.ambient).insert(app_id, ambient);
                    let art = egui.load_texture(
                        format!("art-{id}-{app_id}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    nightjar_desktop_ui::ambient::register_prepared(
                        &egui,
                        Some(art.id()),
                        Some(ambient_id),
                        prepared,
                    );
                    Arc::make_mut(&mut host.art).insert(app_id, Art::Ready(art));
                    self.art_landed = true;
                    self.dirty = true;
                }
            }
            Event::Native { uuid, result } => {
                let Some(id) = self.id_of(&uuid) else {
                    return;
                };
                if let Some(host) = self.model.get_mut(id) {
                    host.native.loading = false;
                    match result {
                        Ok(read) => {
                            let read = *read;
                            host.native.error = None;
                            host.native.pairing_requests = read.pairing_requests;
                            host.native.update = read.update;
                            if let Some(info) = host.info.as_mut() {
                                merge_native(info, Some(&read.capabilities));
                            }
                            host.native.capabilities = Some(read.capabilities);
                            if let Some(NativeLibrary {
                                library,
                                last_played,
                                playtime_minutes,
                                collections,
                                ..
                            }) = read.library
                            {
                                host.native.library = Some(Arc::new(library));
                                host.native.last_played = Arc::new(last_played);
                                host.native.playtime_minutes = Arc::new(playtime_minutes);
                                host.native.collections = Arc::new(collections);
                                host.native.library_live = true;
                                host.set_classic_apps(None);
                            }
                            match read.session {
                                Ok(session) => host.native.session = Some(session),
                                Err(e) => host.native.error = Some(e),
                            }
                        }
                        Err(e) => {
                            host.native.pairing_requests.clear();
                            host.native.error = Some(e);
                        }
                    }
                    self.dirty = true;
                }
            }
            Event::CoverMissing { uuid, app_id, version } => {
                if let Some(id) = self.id_of(&uuid)
                    && let Some(host) = self.model.get_mut(id)
                    && host.art_versions.get(&app_id) == Some(&version)
                {
                    Arc::make_mut(&mut host.art).insert(app_id, Art::Missing);
                    Arc::make_mut(&mut host.art_retry).remove(&app_id);
                    self.dirty = true;
                }
            }
            Event::CoverFailed { uuid, app_id, version } => {
                if let Some(id) = self.id_of(&uuid)
                    && let Some(host) = self.model.get_mut(id)
                    && host.art_versions.get(&app_id) == Some(&version)
                    && matches!(host.art.get(&app_id), Some(Art::Loading))
                {
                    Arc::make_mut(&mut host.art).insert(app_id, Art::Missing);
                    Arc::make_mut(&mut host.art_retry)
                        .insert(app_id, Instant::now() + ART_RETRY_INTERVAL);
                    self.dirty = true;
                }
            }
            Event::Quit { uuid, result } => {
                if let Err(e) = result {
                    self.launcher.message("The game was not closed", e);
                }
                if let Some(id) = self.id_of(&uuid) {
                    self.hosts.refresh(&uuid);
                    self.load_apps(id);
                }
                self.dirty = true;
            }
            Event::Woke { result } => {
                if let Err(e) = result {
                    self.launcher.message("Wake-on-LAN failed", e);
                    self.dirty = true;
                }
            }
            Event::Stage { session_id, stage } => {
                if self.is_connecting_session(session_id)
                    && let Some(connecting) = self.connecting.as_mut()
                {
                    connecting.view.stage = stage;
                    self.dirty = true;
                }
            }
            Event::StreamStarted { session_id, running } => {
                if !self.is_connecting_session(session_id) {
                    // Cancelled or superseded while it started.
                    stream::stop(*running, None);
                    return;
                }
                let Some(connecting) = self.connecting.take() else {
                    stream::stop(*running, None);
                    return;
                };
                logf!("stream started: {} ({})", running.app_name, running.codec);
                let curtain_offered = running
                    .media
                    .offers(rubylight_protocol::launch_curtain::LAUNCH_CURTAIN_STATE_MESSAGE_TYPE);
                let curtain_native = self
                    .model
                    .get(connecting.launch.host)
                    .and_then(|h| h.native.capabilities.as_ref())
                    .is_some_and(|c| {
                        c.capabilities
                            .features
                            .iter()
                            .any(|f| f == nightjar_core::http::native_api::feature::LAUNCH_CURTAIN)
                    });
                let pads = &mut self.pads;
                running.session.input(|q| {
                    // Every stream starts with the controllers playing, not as a mouse.
                    pads.mouse_off(q);
                    pads.announce_all(q);
                });
                self.held_keys.clear();
                self.held_mouse_buttons.clear();
                self.running_launch = Some(connecting.launch);
                self.overlay = Overlay {
                    bitrate_kbps: running.bitrate_kbps,
                    curtain_native,
                    ..Overlay::default()
                };
                self.overlay.suspend.offered = running
                    .media
                    .offers(rubylight_protocol::quick_suspend::QUICK_SUSPEND_MESSAGE_TYPE);
                self.overlay.replay.offered = running
                    .media
                    .offers(rubylight_protocol::stream_dvr::DVR_STATE_MESSAGE_TYPE);
                if self.overlay.suspend.offered {
                    let request = self.overlay.suspend.request(rubylight_protocol::quick_suspend::Op::QueryState);
                    let _ = running.session.send(ClientMessage::QuickSuspend(request));
                }
                if self.overlay.replay.offered {
                    let request = self.overlay.replay.request(rubylight_protocol::stream_dvr::Op::QueryState);
                    let _ = running.session.send(ClientMessage::StreamDvr(request));
                }
                let mut curtain = nightjar_policy::launch_curtain::Curtain::new(Instant::now());
                if curtain.offered(curtain_offered).is_none() {
                    self.overlay.curtain = Some(curtain);
                }
                self.running = Some(*running);
                self.sync_stream_input_mode();
                nightjar_desktop_ui::theme::set_over_video(&self.egui, true);
                let hint = stream_controls_hint(self.pads.count(), self.stream_capture_system_keys);
                self.overlay.toast = Some((hint.to_owned(), Instant::now()));
                self.dirty = true;
                // Replay any control events that arrived before `StreamStarted` landed on the UI thread.
                for pending in connecting.pending_events {
                    self.on_event(pending);
                }
            }
            Event::ConfirmReplace { session_id } => {
                if self.is_connecting_session(session_id)
                    && let Some(connecting) = self.connecting.take()
                {
                    self.restore_pads();
                    let running = self
                        .model
                        .get(connecting.launch.host)
                        .map_or_else(
                            || "the running app".to_owned(),
                            nightjar_desktop_ui::ui::running_name,
                        );
                    self.pending_replace = Some(connecting.launch);
                    self.launcher.ask(Dialog::ConfirmReplace {
                        app: connecting.view.app,
                        running,
                    });
                    self.dirty = true;
                }
            }
            Event::StreamFailed { session_id, message } => {
                if self.is_connecting_session(session_id)
                    && let Some(connecting) = self.connecting.take()
                {
                    self.restore_pads();
                    self.failed = Some(connecting.launch);
                    self.launcher.start_failed(connecting.view, message, None);
                    self.dirty = true;
                }
            }
            Event::StreamEnded { session_id, message } => {
                if self.is_running_session(session_id) {
                    let graceful = message == stream::termination_text(0);
                    self.end_stream(false, (!graceful).then_some(message));
                }
            }
            Event::Rumble {
                session_id,
                controller,
                low,
                high,
            } => {
                if self.is_running_session(session_id) {
                    self.pads.rumble(self.sdl, controller, low, high);
                }
            }
            Event::Motion {
                session_id,
                controller,
                kind,
                rate_hz,
            } => {
                if self.is_running_session(session_id) {
                    self.pads.set_motion(self.sdl, controller, kind, rate_hz);
                }
            }
            Event::ConnectionPoor { session_id, poor } => {
                if self.is_running_session(session_id) && self.overlay.poor != poor {
                    self.overlay.poor = poor;
                    self.dirty = true;
                }
            }
            Event::Toast(text) => self.toast(text),
            Event::Guests { session_id, answer } => {
                if !self.is_running_session(session_id) {
                    return;
                }
                for line in self.overlay.guests.answered(answer, Instant::now()) {
                    self.toast(line);
                }
                if let Some(action) = self.overlay.guests.take_pending() {
                    self.guest_action(action);
                }
                if let Some(name) = self.overlay.guests.take_prompt() {
                    if !self.overlay.open {
                        self.open_menu();
                    }
                    if self.overlay.page == MenuPage::Grid {
                        self.overlay.select_guests = true;
                    } else {
                        self.toast(format!("{name} wants to join your game"));
                    }
                }
                if self.overlay.open {
                    self.dirty = true;
                }
            }
            Event::HostAudio { session_id, answer } => {
                if !self.is_running_session(session_id) {
                    return;
                }
                if let Err(text) = self.overlay.host_audio.answered(answer) {
                    self.toast(text);
                }
                if self.overlay.open {
                    self.dirty = true;
                }
            }
            Event::Power(crate::power::Answer::Power { uuid, ask, name, action, confirmed, result }) => {
                let Some(id) = self.id_of(&uuid) else {
                    return;
                };
                if let Some(at) = result.as_ref().ok().and_then(|step| step.handed()) {
                    self.handed.insert(ask, at);
                }
                match action {
                    None => self.launcher.sleep_answered(id, ask, &name, confirmed, result.map(|s| s.sleep())),
                    Some(action) => self.launcher.pc_power_answered(
                        id,
                        ask,
                        &name,
                        action,
                        confirmed,
                        result.map(|s| s.pc_power()),
                    ),
                }
                if confirmed {
                    // The PC goes away: read it again soon.
                    self.hosts.refresh(&uuid);
                }
                self.dirty = true;
            }
            Event::Power(crate::power::Answer::Update { uuid, name, result }) => {
                if let Some(id) = self.id_of(&uuid) {
                    let done = !matches!(
                        result,
                        Ok(nightjar_desktop_ui::hosts_model::UpdateStep::Started(_)
                            | nightjar_desktop_ui::hosts_model::UpdateStep::Waiting(_))
                    );
                    self.launcher.update_answered(id, &name, result);
                    if done {
                        if let Some(host) = self.model.get_mut(id) {
                            host.native.full_at = None;
                        }
                        self.hosts.refresh(&uuid);
                        self.sync_model();
                    }
                    self.dirty = true;
                }
            }
            Event::PairingAnswer { uuid, request, name, denied, result } => {
                if let Some(id) = self.id_of(&uuid) {
                    self.launcher.pairing_answered(id, &request, &name, denied, result);
                    // The list of devices waiting is read again with the host's other news.
                    if let Some(host) = self.model.get_mut(id) {
                        host.native.full_at = None;
                    }
                    self.sync_model();
                    self.dirty = true;
                }
            }
            Event::Suspend { session_id, report } => {
                if !self.is_running_session(session_id) {
                    return;
                }
                if let Some(line) = self.overlay.suspend.answered(report) {
                    self.toast(line.to_owned());
                } else if self.overlay.open {
                    self.dirty = true;
                }
            }
            Event::ReplayState { session_id, report } => {
                if self.is_running_session(session_id) {
                    self.overlay.replay.state(report);
                    if self.overlay.open {
                        self.dirty = true;
                    }
                }
            }
            Event::ReplayClip { session_id, clip } => {
                if self.is_running_session(session_id) {
                    let line = self.overlay.replay.clip(&clip);
                    self.toast(line);
                }
            }
            Event::Curtain { session_id, state } => {
                if self.is_running_session(session_id)
                    && let Some(c) = self.overlay.curtain.as_mut()
                {
                    c.heard(Instant::now(), state);
                    self.dirty = true;
                }
            }
            Event::Bitrate { session_id, result } => {
                if !self.is_running_session(session_id) {
                    return;
                }
                self.overlay.bitrate_busy = false;
                match result {
                    Ok(kbps) => {
                        self.overlay.bitrate_kbps = kbps;
                        if let Some(running) = self.running.as_mut() {
                            running.bitrate_kbps = kbps;
                        }
                        self.toast(format!("Bitrate {} Mbps", kbps / 1000));
                    }
                    Err(e) => self.toast(format!("The PC kept its bitrate: {e}")),
                }
            }
        }
    }

    /// The curtain lifts once the host says the game is in front, the picture came and its
    /// watch ran out, saying why where the game is not (yet) there.
    fn follow_curtain(&mut self) {
        let (Some(running), Some(c)) = (&self.running, self.overlay.curtain.as_mut()) else {
            return;
        };
        let now = Instant::now();
        let before = c.view();
        if running.media.frames.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            c.picture(now);
        }
        c.tick(now);
        let changed = c.view() != before;
        let lift = c.lifted().cloned();
        if changed {
            self.dirty = true;
        }
        let Some(lift) = lift else {
            return;
        };
        self.overlay.curtain = None;
        self.sync_stream_input_mode();
        if let Some(words) = lift.notice() {
            let text = match lift.reason() {
                Some(reason) => format!("{} {reason}", words.en),
                None => words.en.to_owned(),
            };
            self.toast(text);
        }
        self.dirty = true;
    }

    fn update_stats(&mut self) {
        let Some(running) = &self.running else {
            return;
        };
        let now = Instant::now();
        if self
            .overlay
            .sample
            .is_some_and(|(at, ..)| now.duration_since(at) < Duration::from_secs(1))
        {
            return;
        }
        let stats = running.session.stats();
        let decoded = running.media.frames.load(std::sync::atomic::Ordering::Relaxed);
        let received = stats.video.frames_completed;
        let (rx_fps, dec_fps) = match self.overlay.sample {
            Some((at, r, d)) => {
                let dt = now.duration_since(at).as_secs_f64().max(0.001);
                (
                    received.saturating_sub(r) as f64 / dt,
                    decoded.saturating_sub(d) as f64 / dt,
                )
            }
            None => (0.0, 0.0),
        };
        self.overlay.sample = Some((now, received, decoded));
        let drops = stats.video.frame_drops;
        let frames = (rx_fps + 0.5) as u64;
        // Pictures waiting inside the TV (NDL's render buffer), beside the ones in Nightjar's queue.
        let frame_ms = 1000.0 / running.fps.max(1) as f32;
        let tv_buffer = running.media.take_render_buffer();
        let waiting = stats.decode_queue_len as f32 + tv_buffer.map_or(0.0, |(_, most)| most as f32);
        // Each stage a frame passes that Nightjar can see, this second.
        let summary = running.media.take_timing().summary();
        let rtt_ms = stats.rtt.map(|(rtt, _)| rtt.as_secs_f32() * 1000.0);
        let sample = nightjar_policy::stats::Stats {
            now_ms: self.overlay.started.elapsed().as_millis() as u64,
            recent_video: rx_fps > 0.5,
            poor_connection: self.overlay.poor,
            fps: running.fps,
            loss_percent: Some(if frames > 0 {
                (drops.saturating_sub(self.overlay.health_drops) as f32 * 100.0 / frames as f32).min(100.0)
            } else {
                0.0
            }),
            jitter_ms: stats.rtt.map(|(_, var)| var.as_secs_f32() * 1000.0),
            queue_ms: Some(waiting * frame_ms),
            received_fps: Some(rx_fps as f32),
            released_fps: Some(dec_fps as f32),
            host_p95_ms: summary.as_ref().and_then(|t| t.host.map(|(_, p95)| p95)),
            ..Default::default()
        };
        self.overlay.health_drops = drops;
        self.overlay.health.add(&sample);
        let loss_percent = sample.loss_percent.unwrap_or(0.0);
        let queue_ms = sample.queue_ms.unwrap_or(0.0);
        let submit_avg_ms = summary.as_ref().map(|t| t.submit_avg_ms);
        if !self.overlay.decoder_behind_warned {
            if self.overlay.started.elapsed() >= Duration::from_secs(5)
                && tv_decoder_behind_tick(
                    rx_fps,
                    dec_fps,
                    frame_ms,
                    queue_ms,
                    loss_percent,
                    submit_avg_ms,
                )
            {
                self.overlay.decoder_behind_ticks =
                    self.overlay.decoder_behind_ticks.saturating_add(1);
                if self.overlay.decoder_behind_ticks >= 4 {
                    self.overlay.decoder_behind_warned = true;
                    logf!(
                        "decoder: TV decoder falling behind ({}x{}@{} rx={rx_fps:.1} dec={dec_fps:.1} queue={queue_ms:.0}ms submit={:.1}ms)",
                        running.width,
                        running.height,
                        running.fps,
                        submit_avg_ms.unwrap_or(0.0),
                    );
                    let warning = nightjar_desktop_ui::ui::tv_stream::decoder_falling_behind_warning().to_owned();
                    self.overlay.toast = Some((warning, Instant::now()));
                    self.dirty = true;
                }
            } else {
                self.overlay.decoder_behind_ticks = 0;
            }
        }
        if !self.launcher.settings.overlay && !self.overlay.open {
            return;
        }
        let rtt = stats.rtt.map_or_else(
            || "–".to_owned(),
            |(rtt, var)| format!("{} ms ± {}", rtt.as_millis(), var.as_millis()),
        );
        self.overlay.stats = vec![
            (
                "Video".into(),
                format!(
                    "{}×{} · {} fps · {}{}",
                    running.width,
                    running.height,
                    running.fps,
                    running.codec,
                    if running.media.hdr_active() { " HDR" } else { "" }
                ),
            ),
            ("Received".into(), format!("{rx_fps:.1} fps")),
            ("Decoded".into(), format!("{dec_fps:.1} fps")),
            (
                "TV buffer".into(),
                match tv_buffer {
                    Some((now, most)) => format!(
                        "{now} frames · ≈ {:.0} ms (most {most})",
                        now as f32 * frame_ms
                    ),
                    None => "–".to_owned(),
                },
            ),
            ("Round trip".into(), rtt),
        ];
        // The stages of the delay Nightjar can see; the TV's decoding and picture processing it
        // cannot, so they are not in the sum.
        if let Some(t) = &summary {
            if let Some((avg, p95)) = t.host {
                self.overlay.stats.push(("PC encode".into(), format!("{avg:.1} ms (p95 {p95:.1})")));
            }
            self.overlay.stats.push(("Frame transfer".into(), format!("{:.1} ms (most {:.1})", t.arrive.0, t.arrive.1)));
            self.overlay.stats.push(("Nightjar".into(), format!("{:.2} ms (most {:.1})", t.handoff.0, t.handoff.1)));
            self.overlay.stats.push(("Frame size".into(), format!("{:.0} KB (most {:.0})", t.kb.0, t.kb.1)));
            // Estimated from the decoder's root-only counters where Homebrew Channel can read them.
            let decode_ms = running.media.decode_estimate().map(|n| {
                let ms = n as f32 * frame_ms;
                let frames = if n == 1 { "frame" } else { "frames" };
                self.overlay.stats.push(("TV decode".into(), format!("≈ {ms:.0} ms ({n} {frames})")));
                ms
            });
            let tv_ms = tv_buffer.map_or(0.0, |(now, _)| now as f32 * frame_ms);
            let sum = rtt_ms.unwrap_or(0.0) / 2.0
                + t.host.map_or(0.0, |(avg, _)| avg)
                + t.arrive.0
                + t.handoff.0
                + tv_ms
                + decode_ms.unwrap_or(0.0);
            let rest = if decode_ms.is_some() { "TV picture" } else { "TV decoding and picture" };
            self.overlay.stats.push(("Measured delay".into(), format!("≈ {sum:.0} ms + {rest}")));
        }
        self.overlay.stats.extend([
            (
                "Frames lost".into(),
                format!("{} · recovered {}", stats.video.frame_drops, stats.video.packets_recovered),
            ),
        ]);
        self.dirty = true;
    }

    // ---------------------------------------------------------------- drawing

    /// How long the main loop may wait for an SDL event: computed from the nearest active
    /// deadline so idle launcher/streaming sleeps cleanly instead of polling at 250 Hz.
    pub fn wait_ms(&self) -> i32 {
        if self.dirty || !self.input.is_empty() {
            return 0;
        }
        let now = Instant::now();
        let mut wait = if crate::sdl::has_waker() {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(50)
        };
        let mut cap = |d: Duration| wait = wait.min(d);
        if let Some(at) = self.repaint_at {
            cap(at.saturating_duration_since(now));
        }
        if let Some((_, at)) = &self.overlay.toast {
            cap(Duration::from_secs(4).saturating_sub(now.saturating_duration_since(*at)));
        }
        if let Some((_, at)) = &self.overlay.shortcut_held {
            cap(Duration::from_millis(80).saturating_sub(now.saturating_duration_since(*at)));
        }
        if !self.streaming()
            && let Some(until) = self.launcher_awake_until
        {
            cap(until.saturating_duration_since(now));
        }
        if self.streaming() {
            if self.curtain_down() {
                cap(Duration::from_millis(50));
            }
            if self.streaming_input() {
                if self.pads.mouse_active() {
                    cap(Duration::from_millis(25));
                }
                if self.guide_check_until.is_some_and(|until| now < until) {
                    cap(Duration::from_millis(20));
                }
            }
            if self.launcher.settings.overlay || self.overlay.open {
                match self.overlay.sample {
                    Some((at, ..)) => {
                        cap(Duration::from_secs(1).saturating_sub(now.saturating_duration_since(at)));
                    }
                    None => cap(Duration::ZERO),
                }
            }
        }
        duration_to_wait_ms(wait)
    }

    /// Whether to draw this round: driven by dirty state, queued input, or egui's scheduled
    /// `repaint_at` deadline — never redrawing an idle launcher at 60 FPS or static overlays at 10 Hz.
    pub fn needs_frame(&mut self) -> bool {
        let repaint_due = self.repaint_at.is_some_and(|at| Instant::now() >= at);
        if self.dirty || !self.input.is_empty() || repaint_due {
            self.dirty = false;
            self.repaint_at = None;
            return true;
        }
        false
    }

    pub fn transparent(&self) -> bool {
        self.streaming()
    }

    /// The input gathered since the last frame.
    pub fn take_input(&mut self) -> Vec<egui::Event> {
        self.keyboard.take_pending();
        std::mem::take(&mut self.input)
    }

    pub fn draw(&mut self, ui: &mut egui::Ui) {
        nightjar_desktop_ui::theme::set_over_video(ui.ctx(), self.streaming());
        self.points_per_pixel = 1.0 / ui.ctx().pixels_per_point().max(0.01);
        if self.streaming() {
            self.draw_curtain(ui);
            self.draw_overlay(ui.ctx());
            return;
        }
        let view = View {
            hosts: &self.model,
            pads: &self.pads_view,
            connecting: self.connecting.as_ref().map(|c| c.view.clone()),
            waking: None,
        };
        let commands = self.launcher.ui(ui, view);
        self.commands.extend(commands);
    }

    /// Carries out what the last frame's interface asked for, updates egui's next repaint
    /// deadline, and enforces the TV's VRAM cover texture cap.
    pub fn after_frame(&mut self, outcome: crate::gfx::FrameOutcome) {
        self.repaint_at = if outcome.repaint_delay > Duration::from_secs(3600) {
            None
        } else {
            Instant::now().checked_add(outcome.repaint_delay)
        };
        self.keyboard.after_frame(self.sdl, outcome.text_field);
        if !self.streaming() {
            self.art_frame += 1;
            for texture in nightjar_desktop_ui::hosts_model::covers_noted(&self.egui) {
                self.art_used.insert(texture, self.art_frame);
            }
            if std::mem::take(&mut self.art_landed) {
                self.evict_covers();
            }
        }
        let commands = std::mem::take(&mut self.commands);
        if !commands.is_empty() {
            self.dirty = true;
            for command in commands {
                self.command(command);
            }
        }
        if self.pending_replace.is_some()
            && !matches!(self.launcher.dialog, Dialog::ConfirmReplace { .. })
        {
            self.pending_replace = None;
        }
    }

    /// Drops distant `Art::Ready` textures back to `Art::Dropped` when the TV holds more than
    /// [`MAX_COVER_TEXTURES`], and prunes unreferenced entries from `ambient`.
    fn evict_covers(&mut self) {
        let mut covers = Vec::new();
        for (at, host) in self.model.list.iter().enumerate() {
            for (&app, art) in host.art.iter() {
                if let Art::Ready(texture) = art {
                    let used = self.art_used.get(&texture.id()).copied().unwrap_or(0);
                    covers.push((used, at, app, texture.id()));
                }
            }
        }
        let live_art: std::collections::HashSet<egui::TextureId> = covers.iter().map(|c| c.3).collect();
        self.art_used.retain(|id, _| live_art.contains(id));
        if covers.len() > MAX_COVER_TEXTURES {
            covers.sort_unstable_by_key(|&(used, at, app, _)| (used, at, app));
            let mut count = covers.len();
            for (used, at, app, texture) in covers {
                if count <= MAX_COVER_TEXTURES || used >= self.art_frame {
                    break;
                }
                let host = &mut self.model.list[at];
                Arc::make_mut(&mut host.art).insert(app, Art::Dropped);
                Arc::make_mut(&mut host.ambient).remove(&app);
                Arc::make_mut(&mut host.ambient_glow).remove(&app);
                self.art_used.remove(&texture);
                count -= 1;
            }
        }
        let mut live = std::collections::HashSet::new();
        for host in &self.model.list {
            for handle in host.ambient.values() {
                live.insert(handle.id());
            }
            for art in host.art.values() {
                if let Art::Ready(texture) = art {
                    live.insert(texture.id());
                }
            }
        }
        nightjar_desktop_ui::ambient::retain_covers(&self.egui, |id| live.contains(&id));
    }

    /// The launch curtain over the PC's desktop while the game starts.
    fn draw_curtain(&mut self, ui: &mut egui::Ui) {
        let (Some(running), Some(c)) = (&self.running, self.overlay.curtain.as_ref()) else {
            return;
        };
        if !c.down() {
            return;
        }
        let (host_id, app_id) = self
            .running_launch
            .map_or((0, 0), |spec| (spec.host, spec.app));
        let host = self.model.get(host_id);
        let pc = host.map_or_else(String::new, |h| h.display_name().to_owned());
        let view = c.view();
        let swap = self.pads.swap_face_buttons();
        let go_hint = self.input_source.go(swap);
        let cancel_hint = self.input_source.back(swap);
        let pressed = nightjar_desktop_ui::ui::launch_curtain::show(
            ui,
            &nightjar_desktop_ui::ui::launch_curtain::Scene {
                game: &running.app_name,
                pc: &pc,
                host_id,
                app_id,
                art: host.and_then(|h| h.art.get(&app_id)),
                view: &view,
                go_hint: &go_hint,
                cancel_hint: &cancel_hint,
            },
        );
        match pressed {
            Some(nightjar_desktop_ui::ui::launch_curtain::Pressed::ShowScreen) => self.curtain_show_screen(),
            Some(nightjar_desktop_ui::ui::launch_curtain::Pressed::Cancel) => self.curtain_cancel(),
            None => {}
        }
    }

    fn draw_overlay(&mut self, ctx: &egui::Context) {
        let Some(running) = &self.running else {
            return;
        };
        let title = running.app_name.clone();
        let line = format!("{}×{} · {} fps · {}", running.width, running.height, running.fps, running.codec);
        let runtime_bitrate = running.runtime_bitrate;
        let commands: Vec<String> = running.server_commands.clone();
        if self.launcher.settings.overlay && !self.overlay.stats.is_empty() {
            stream_hud::stats(
                ctx,
                Align2::LEFT_TOP,
                vec2(24.0, 24.0),
                stream_hud::Stats::Lines {
                    title: &title,
                    lines: &self.overlay.stats,
                },
            );
        }
        if self.overlay.poor {
            stream_hud::toast(ctx, "Poor connection");
        } else if let Some((text, _)) = &self.overlay.toast {
            stream_hud::toast(ctx, text);
        }
        if !self.overlay.open {
            return;
        }
        let available = stream_menu::Available {
            keyboard: self.sdl.has_screen_keyboard(),
            mouse: (self.pads.count() > 0).then(|| self.pads.mouse_active()),
            overlay: self.launcher.settings.overlay,
            shortcuts: true,
            microphone: None,
            quality: runtime_bitrate,
            clipboard: false,
            image_clipboard: false,
            party_audio: false,
            commands: commands.iter().any(|c| !c.is_empty()),
            session: false,
            host_audio: self.overlay.host_audio.shown(),
            controller_audio: false,
            usb: false,
            controller_settings: true,
            guests: self.overlay.guests.shown(),
            suspend: self.overlay.suspend.tile(),
            dvr: self.overlay.replay.offer(),
            exits: self.exits(),
            ..Default::default()
        };
        let shortcuts = &self.launcher.shortcuts;
        // The editor works on a copy, kept when it saves or deletes.
        let mut edited_shortcuts = (self.overlay.page == MenuPage::Editor).then(|| shortcuts.clone());
        let mut draft = std::mem::take(&mut self.overlay.draft);
        let mut editor_done = None;
        let gates = Gates {
            stream_dvr: available.dvr.is_some(),
            ..Gates::default()
        };
        let dock = stream_menu::dock(&available, shortcuts.data.len(), &Default::default(), &gates);
        let page = self.overlay.page;
        let focus_first = std::mem::take(&mut self.overlay.focus_first);
        let heading = match page {
            MenuPage::Grid => title.clone(),
            MenuPage::Confirm(_) => "Quit the game?".to_owned(),
            MenuPage::Shortcuts => "Keyboard shortcuts".to_owned(),
            MenuPage::Editor if draft.id.is_some() => "Edit shortcut".to_owned(),
            MenuPage::Editor => "New shortcut".to_owned(),
            MenuPage::Commands | MenuPage::ConfirmCommand(_) => "PC commands".to_owned(),
            MenuPage::Doctor => "Stream Doctor".to_owned(),
        };
        // The Doctor's verdict, from what this stream measured.
        let (diagnosis, technical) = if page == MenuPage::Doctor {
            let report = self.overlay.health.report(self.overlay.started.elapsed().as_millis() as u64);
            let facts = nightjar_policy::doctor_v2::StreamFacts {
                width: running.width,
                height: running.height,
                fps: running.fps,
                hdr: running.media.hdr_active(),
                ten_bit: false,
                pyrowave: false,
                packed_from_memory: false,
                screen_width: self.launcher.display.width,
                screen_height: self.launcher.display.height,
            };
            let device = nightjar_policy::doctor_v2::DeviceFacts {
                platform: nightjar_policy::doctor_v2::Platform::Linux,
                constrained: true,
                metalfx: false,
                upscaler: nightjar_policy::doctor_v2::ActiveUpscaler::Off,
                receive_buffer: None,
            };
            let can = nightjar_policy::doctor_v2::Abilities {
                bitrate: runtime_bitrate,
                live_kbps: self.overlay.bitrate_kbps,
                resize: false,
            };
            let diagnosis = nightjar_policy::doctor_v2::diagnose(&report, None, &facts, &device, &can);
            let technical = self.overlay.stats.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n");
            (Some(diagnosis), technical)
        } else {
            (None, String::new())
        };
        let doctor_busy = self.overlay.bitrate_busy;
        let undo_bitrate = self.overlay.doctor_undo_kbps.is_some();
        let mut doctor_action = None;
        let frame = center::Frame {
            title: &heading,
            line: &line,
            telemetry_dot: None,
            surface: Surface::Baked,
            input: self.input_source,
            sub_page: page != MenuPage::Grid,
        };
        let (mut chosen, mut confirmed, mut leave) = (None, None, None);
        let (mut send, mut run, mut next) = (None, None, None);
        let mut kbps = self.overlay.bitrate_kbps;
        let slider_enabled = !self.overlay.bitrate_busy;
        let mut slid = false;
        let overlay_on = self.launcher.settings.overlay;
        let mut row_chosen: Option<&'static str> = None;
        let settings_asked = self.overlay.settings_asked;
        let audio_switches = self.overlay.host_audio.switches();
        let audio_problem = self.overlay.host_audio.problem();
        let mut audio_set: Option<(&'static str, bool)> = None;
        let mut guest_actions: Vec<nightjar_desktop_ui::stream_overlay_widgets::GuestUiAction> = Vec::new();
        if std::mem::take(&mut self.overlay.select_guests) && page == MenuPage::Grid {
            // Who waits to join is on the Control Center's Guests page.
            self.overlay.center.select(ctx, Module::Guests);
        }
        let guests_read = self.overlay.guests.read().cloned();
        let may_invite = self.overlay.guests.may_invite();
        let invite = &self.overlay.guests.invite;
        let invite_view = || match invite {
            crate::guests::Invite::None => nightjar_desktop_ui::stream_overlay_widgets::GuestsInviteView::None,
            crate::guests::Invite::Making => nightjar_desktop_ui::stream_overlay_widgets::GuestsInviteView::Making,
            crate::guests::Invite::Made(made) => nightjar_desktop_ui::stream_overlay_widgets::GuestsInviteView::Made(made),
        };
        let back_hint = match self.input_source {
            InputSource::Pad(_) => {
                let spoken = nightjar_desktop_ui::glyphs::spoken(
                    &self.input_source.back(self.pads.swap_face_buttons()),
                );
                if spoken.is_empty() {
                    "BACK".to_owned()
                } else {
                    spoken
                }
            }
            _ => "BACK".to_owned(),
        };
        let menu_focus = &mut self.overlay.menu_focus;
        let shown = center::show(
            ctx,
            &mut self.overlay.center,
            &dock,
            &frame,
            |ui, tab| {
                nightjar_desktop_ui::gui::follow_focus(ui, menu_focus);
                match page {
                    MenuPage::Grid => {
                        chosen = stream_menu::tab_cards(ui, &dock, tab, shortcuts, None, focus_first);
                        let pages = || tab.modules().iter().filter_map(|m| dock.page(*m));
                        let slider = pages().any(|p| {
                            p.cards.iter().any(|cell| {
                                matches!(cell, Cell::Tile { id, .. } if *id == stream_menu::SLIDER)
                            })
                        });
                        if slider && runtime_bitrate {
                            ui.add_space(cards::GAP);
                            cards::wide(ui, Icon::Gauge, "Quality", None, |ui| {
                                slid = bitrate_slider(ui, &mut kbps, slider_enabled);
                            });
                        }
                        // The page's rows, as the desktop draws them (app/control_center/pages.rs), for
                        // what a TV does: exporting statistics and Help are the desktop's.
                        let rows: Vec<&'static str> = pages()
                            .flat_map(|p| p.rows.iter().copied())
                            .filter(|id| matches!(*id, "picture" | "reconnect" | "night_mode" | "guests" | "controller_settings"))
                            .collect();
                        if tab == center::DrawerTab::Picture {
                            ui.add_space(cards::GAP);
                            if menu_style::action(ui, Icon::Gauge, "Why did my stream stutter?", None).clicked() {
                                next = Some(MenuPage::Doctor);
                            }
                        }
                        if !rows.is_empty() {
                            ui.add_space(cards::GAP);
                            menu_style::group(ui, |ui| {
                                for id in rows {
                                    if id == "guests" {
                                        match &guests_read {
                                            Some(read) => guest_actions.extend(
                                                nightjar_desktop_ui::stream_overlay_widgets::show_guests(
                                                    ui,
                                                    read,
                                                    may_invite,
                                                    invite_view(),
                                                ),
                                            ),
                                            None => {
                                                ui.weak("Waiting for the PC…");
                                            }
                                        }
                                        continue;
                                    }
                                    if id == "night_mode" {
                                        // The PC's night mode and headphone surround, as it answered
                                        // when the Control Center opened.
                                        for switch in &audio_switches {
                                            let mut on = switch.on;
                                            let label = crate::extras::audio_label(switch.id);
                                            let changed = ui
                                                .add_enabled_ui(switch.enabled, |ui| {
                                                    menu_style::switch(ui, Icon::Speaker, label, &mut on)
                                                })
                                                .inner
                                                .changed();
                                            if changed {
                                                audio_set = Some((switch.id, on));
                                            }
                                            if let Some(note) = &switch.note {
                                                menu_style::note(ui, note);
                                            }
                                        }
                                        if let Some(problem) = audio_problem {
                                            menu_style::note(ui, problem);
                                        }
                                        continue;
                                    }
                                    let clicked = match id {
                                        // The controller editor is Settings' Controller section, as on
                                        // the desktop: the first choice says that the stream ends and
                                        // the game keeps running, the second leaves for it.
                                        "controller_settings" if settings_asked => {
                                            menu_style::note(
                                                ui,
                                                "Opening controller settings leaves the stream; the game keeps running on the PC.",
                                            );
                                            menu_style::action(ui, Icon::Controller, "Leave and open controller settings", None)
                                                .clicked()
                                        }
                                        "controller_settings" => {
                                            menu_style::action(ui, Icon::Controller, "Controller settings", None).clicked()
                                        }
                                        "picture" => {
                                            let label = if overlay_on {
                                                "Performance overlay: On"
                                            } else {
                                                "Performance overlay: Off"
                                            };
                                            menu_style::action(ui, Icon::Overlay, label, None).clicked()
                                        }
                                        _ => menu_style::action(ui, Icon::Reconnect, "Reconnect", None).clicked(),
                                    };
                                    if clicked {
                                        row_chosen = Some(id);
                                    }
                                }
                            });
                        }
                    }
                    MenuPage::Confirm(exit) => {
                        confirmed = stream_menu::confirm(ui, exit, focus_first).map(|yes| (exit, yes));
                    }
                    MenuPage::Doctor => {
                        if let Some(diagnosis) = &diagnosis {
                            doctor_action = nightjar_desktop_ui::ui::doctor_card::show(
                                ui,
                                &nightjar_desktop_ui::ui::doctor_card::View {
                                    diagnosis,
                                    host: None,
                                    owner: true,
                                    upscaler: nightjar_policy::doctor_v2::ActiveUpscaler::Off,
                                    busy: doctor_busy,
                                    undo_bitrate,
                                    undo_resolution: false,
                                    replaced: false,
                                    technical: &technical,
                                    extra_advice: &[],
                                },
                            );
                        }
                        ui.add_space(nightjar_desktop_ui::theme::space::M);
                        let back = menu_style::action(ui, Icon::Back, "Back", None);
                        if focus_first {
                            back.request_focus();
                        }
                        if back.clicked() {
                            next = Some(MenuPage::Grid);
                        }
                    }
                    MenuPage::Shortcuts => match stream_menu::shortcuts_page(ui, shortcuts, focus_first) {
                        Some(stream_menu::ShortcutChoice::Send(shortcut)) => send = Some(shortcut.keys.clone()),
                        Some(stream_menu::ShortcutChoice::Edit(index)) => {
                            draft = stream_menu::Draft::edit(&shortcuts.data[index]);
                            next = Some(MenuPage::Editor);
                        }
                        Some(stream_menu::ShortcutChoice::Add) => {
                            draft = stream_menu::Draft::default();
                            next = Some(MenuPage::Editor);
                        }
                        None => {}
                    },
                    MenuPage::Editor => {
                        if let Some(saved) = edited_shortcuts.as_mut() {
                            match stream_menu::editor(ui, &mut draft, saved, focus_first) {
                                stream_menu::Edited::Stay => {}
                                done => editor_done = Some(done),
                            }
                        }
                    }
                    MenuPage::Commands => {
                        let mut focused_first = false;
                        for (index, name) in commands.iter().enumerate() {
                            if !name.is_empty() {
                                let resp = menu_style::action(ui, Icon::Terminal, name, None);
                                if focus_first && !focused_first {
                                    resp.request_focus();
                                    focused_first = true;
                                }
                                if resp.clicked() {
                                    next = Some(MenuPage::ConfirmCommand(index));
                                }
                            }
                        }
                        ui.add_space(nightjar_desktop_ui::theme::space::M);
                        let back = menu_style::action(ui, Icon::Back, "Back", None);
                        if focus_first && !focused_first {
                            back.request_focus();
                        }
                        if back.clicked() {
                            next = Some(MenuPage::Grid);
                        }
                    }
                    MenuPage::ConfirmCommand(index) => {
                        let name = commands.get(index).cloned().unwrap_or_default();
                        menu_style::text_block(ui, &format!("Run ‘{name}’ on the PC?"));
                        ui.horizontal(|ui| {
                            let yes = menu_style::button(ui, "Run command");
                            let no = menu_style::button(ui, "Cancel");
                            if focus_first {
                                no.request_focus();
                            }
                            if yes.clicked() {
                                run = Some(index);
                            }
                            if no.clicked() {
                                next = Some(MenuPage::Commands);
                            }
                        });
                    }
                }
            },
            |ui| {
                if page == MenuPage::Grid {
                    leave = stream_menu::dock_footer(ui, &dock, Some(back_hint.as_str()));
                }
            },
        );
        let acted = slid
            || kbps != self.overlay.bitrate_kbps
            || doctor_action.is_some()
            || audio_set.is_some()
            || !guest_actions.is_empty()
            || row_chosen.is_some()
            || shown.scrim_clicked
            || chosen.is_some()
            || confirmed.is_some()
            || leave.is_some()
            || send.is_some()
            || run.is_some()
            || next.is_some();
        self.overlay.bitrate_kbps = kbps;
        if slid {
            self.set_bitrate(kbps);
        }
        match doctor_action {
            Some(nightjar_desktop_ui::ui::doctor_card::Action::Apply(
                nightjar_policy::doctor_v2::Remedy::BitrateStepdown { target_kbps, .. },
            )) => {
                self.overlay.doctor_undo_kbps = Some(self.overlay.bitrate_kbps);
                self.set_bitrate(target_kbps);
            }
            Some(nightjar_desktop_ui::ui::doctor_card::Action::UndoBitrate) => {
                if let Some(kbps) = self.overlay.doctor_undo_kbps.take() {
                    self.set_bitrate(kbps);
                }
            }
            Some(_) => self.unavailable(),
            None => {}
        }
        if let Some((id, on)) = audio_set {
            self.set_host_audio(id, on);
        }
        for action in guest_actions {
            use nightjar_desktop_ui::stream_overlay_widgets::GuestUiAction;
            match action {
                GuestUiAction::Guest(action) => self.guest_action(action),
                GuestUiAction::CreateInvite => self.create_invite(),
                GuestUiAction::ResetInvite => self.overlay.guests.invite = crate::guests::Invite::None,
                GuestUiAction::Toast(text) => self.toast(text.to_owned()),
            }
        }
        match row_chosen {
            Some("controller_settings") if !self.overlay.settings_asked => self.overlay.settings_asked = true,
            Some("controller_settings") => {
                // Disconnect: the game keeps running on the PC.
                self.end_stream(false, None);
                self.launcher.open_settings_section("Controller");
            }
            Some("picture") => self.menu_chosen(Chosen::Tile("overlay")),
            Some("reconnect") => self.reconnect(),
            _ => {}
        }
        if shown.scrim_clicked {
            self.close_menu();
        }
        if let Some(Chosen::Tile("bitrate")) = chosen {
            self.overlay.center.select(ctx, Module::Picture);
        } else if let Some(chosen) = chosen {
            self.menu_chosen(chosen);
        }
        if let Some((exit, yes)) = confirmed {
            self.menu_confirmed(exit, yes);
        }
        if let Some(leave) = leave {
            self.menu_leave(leave);
        }
        self.overlay.draft = draft;
        match editor_done {
            Some(stream_menu::Edited::Changed) => {
                if let Some(saved) = edited_shortcuts {
                    self.launcher.shortcuts = saved;
                    if let Err(e) = self.store.save_shortcuts(&self.launcher.shortcuts) {
                        logf!("saving shortcuts failed: {e}");
                    }
                }
                next = Some(MenuPage::Shortcuts);
            }
            Some(_) => next = Some(MenuPage::Shortcuts),
            None => {}
        }
        if let Some(keys) = send {
            self.close_menu();
            self.send_shortcut(&keys);
        }
        if let Some(index) = run {
            self.run_command(index);
            self.overlay.page = MenuPage::Commands;
            self.overlay.focus_first = true;
        }
        if let Some(page) = next {
            self.overlay.page = page;
            self.overlay.focus_first = true;
        }
        if acted {
            self.dirty = true;
        }
    }

    /// Asks the PC for another bitrate mid-stream; its answer comes back as `Event::Bitrate`.
    fn set_bitrate(&mut self, kbps: u32) {
        let Some(running) = &self.running else {
            return;
        };
        let session_id = running.session_id;
        self.overlay.bitrate_busy = true;
        let client = running.client.detached();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = client.set_bitrate(kbps).map_err(|e| e.to_string());
            send_event(&tx, Event::Bitrate { session_id, result });
        });
    }

    /// Presses a saved shortcut's keys on the PC; they are let go of a moment later (`pump`).
    fn send_shortcut(&mut self, names: &[String]) {
        let Some(codes) = names
            .iter()
            .map(|name| nightjar_policy::shortcuts::key_code(name))
            .collect::<Option<Vec<u16>>>()
        else {
            self.toast("This shortcut has a key the TV cannot send.".to_owned());
            return;
        };
        let mut codes = codes;
        // Modifiers first, as a hand presses them.
        codes.sort_by_key(|code| key_modifier(*code) == 0);
        let mut held = 0u8;
        self.with_input(|q| {
            for code in &codes {
                held |= key_modifier(*code);
                let _ = q.send_keyboard(0x8000 | code, true, held, 0);
            }
        });
        self.overlay.shortcut_held = Some((codes, Instant::now()));
    }

    fn release_shortcut(&mut self) {
        let Some((codes, _)) = self.overlay.shortcut_held.take() else {
            return;
        };
        self.with_input(|q| {
            let mut held = codes.iter().fold(0, |m, c| m | key_modifier(*c));
            for code in codes.iter().rev() {
                held &= !key_modifier(*code);
                let _ = q.send_keyboard(0x8000 | code, false, held, 0);
            }
        });
    }

    /// The ways out that end the PC's session or game: a native host's End session and Close
    /// game as its session allows them (`session_page::actions`), else the classic Quit game.
    fn exits(&self) -> Vec<HostExit> {
        let host = self.running_launch.and_then(|spec| self.model.get(spec.host));
        match host {
            Some(h) if h.native_api() => {
                let hints = h.native.session_hints();
                let exits: Vec<HostExit> = nightjar_desktop_ui::session_page::actions(
                    hints.launch,
                    hints.host_control,
                    h.native.session.as_ref(),
                )
                .into_iter()
                .filter(|entry| entry.blocked.is_none())
                .map(|entry| entry.exit)
                .collect();
                if exits.is_empty() { vec![HostExit::QuitApp] } else { exits }
            }
            _ => vec![HostExit::QuitApp],
        }
    }

    /// A native session action (End session, Close game) on a worker, the stream ending after it.
    fn session_action(&mut self, action: rubylight_native_api::session::ActionId) {
        let Some(running) = &self.running else {
            return;
        };
        let client = running.client.detached();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = client.session_action(action) {
                logf!("session action {action:?}: {e}");
                send_event(&tx, Event::Toast(format!("The PC refused: {e}")));
            }
        });
        self.end_stream(false, None);
    }

    /// A control message to the PC, with a line on screen when it could not go.
    fn send_control(&mut self, message: ClientMessage) {
        let Some(running) = &self.running else {
            return;
        };
        if let Err(e) = running.session.send(message) {
            self.toast(format!("The PC could not be asked: {e}"));
        }
    }

    fn run_command(&mut self, index: usize) {
        let Some(running) = &self.running else {
            return;
        };
        let payload = if running.one_byte_commands {
            vec![index as u8]
        } else {
            vec![index as u8, 0, 0, 0]
        };
        let sent = running
            .session
            .send(nightjar_core::control::ClientMessage::ServerCommand(payload));
        let name = running.server_commands.get(index).cloned().unwrap_or_default();
        self.toast(match sent {
            Ok(()) => format!("Sent ‘{name}’ to the PC."),
            Err(e) => format!("Could not send the command: {e}"),
        });
    }

    pub fn shutdown(&mut self) {
        self.release_stream_inputs();
        if let Some(running) = self.running.take() {
            self.pads.stop_motion(self.sdl);
            running.session.stop();
            running.media.unload();
        }
        self.close_stream_keyboard();
        self.sync_stream_input_mode();
        if let Some(connecting) = self.connecting.take() {
            connecting.interrupt.interrupt();
        }
        if !stream::wait_for_stops(Duration::from_secs(3)) {
            logf!("shutdown: timed out waiting for stream teardown");
        }
        while let Ok(event) = self.rx.try_recv() {
            if let Event::StreamStarted { running, .. } = event {
                running.session.stop();
                running.media.unload();
            }
        }
        self.pads.stop_rumble(self.sdl);
        self.pads.close_all(self.sdl);
        let _ = self.store.save_settings(&self.launcher.settings);
        self.hosts.shutdown();
    }
}

/// SDL pointer, relative-mouse, and Meta-key state applied during streaming input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StreamInputMode {
    cursor_hidden: bool,
    relative_mouse: bool,
    capture_meta: bool,
}

impl StreamInputMode {
    /// Computes the desired SDL input mode for whether input is actively reaching the stream.
    fn for_state(active: bool, mouse_mode: MouseMode, capture_system_keys: bool) -> Self {
        if !active {
            return Self::default();
        }
        Self {
            cursor_hidden: true,
            relative_mouse: mouse_mode != MouseMode::Absolute,
            capture_meta: capture_system_keys,
        }
    }
}

/// Onboarding toast text when a stream starts, naming the real Control Center chord
/// (`Start + Back`, matching `shortcuts::stream_controls_mask()`) rather than the Quit chord.
fn stream_controls_hint(pad_count: usize, capture_system_keys: bool) -> &'static str {
    match (pad_count > 0, capture_system_keys) {
        (false, true) => "Hold BACK on the remote, or Ctrl+Alt+Shift+Tab, opens the Control Center.",
        (true, true) => {
            "Hold BACK on the remote, or Start + Back on the controller, opens the Control Center."
        }
        (false, false) => "BACK on the remote opens the Control Center.",
        (true, false) => {
            "BACK on the remote, or Start + Back on the controller, opens the Control Center."
        }
    }
}

/// Converts a sleep duration to milliseconds for `SDL_WaitEventTimeout`, rounding sub-millisecond
/// non-zero durations up to 1 ms so timers never busy-spin for their final fraction of a ms.
fn duration_to_wait_ms(d: Duration) -> i32 {
    if d.is_zero() {
        0
    } else {
        d.as_millis().clamp(1, i32::MAX as u128) as i32
    }
}

/// Applies an `SDL_TEXTINPUT` payload into `input`, replacing the pending `KEYDOWN` fallback slot
/// when present.
fn apply_text_input(input: &mut Vec<egui::Event>, text: String, key_text: Option<usize>) -> bool {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    if text.is_empty() {
        return false;
    }
    match key_text.and_then(|at| input.get_mut(at)) {
        Some(egui::Event::Text(own)) => *own = text,
        _ => input.push(egui::Event::Text(text)),
    }
    true
}

/// The modifier mask a Windows virtual key holds down (`modifier::*`), 0 for any other key.
fn key_modifier(code: u16) -> u8 {
    use nightjar_core::input::packets::modifier;
    match code {
        0x10 | 0xA0 | 0xA1 => modifier::SHIFT,
        0x11 | 0xA2 | 0xA3 => modifier::CTRL,
        0x12 | 0xA4 | 0xA5 => modifier::ALT,
        0x5B | 0x5C => modifier::META,
        _ => 0,
    }
}

/// Whether a 1-second webOS stats tick shows the TV's hardware decoder falling behind the
/// incoming stream (Rubylight #248): decoded FPS < 85% of received FPS, saturated decoder queue
/// without network loss, or `NDL_DirectVideoPlay` blocking >= 80% of a frame interval.
fn tv_decoder_behind_tick(
    rx_fps: f64,
    dec_fps: f64,
    frame_ms: f32,
    queue_ms: f32,
    loss_percent: f32,
    submit_avg_ms: Option<f32>,
) -> bool {
    if rx_fps < 15.0 {
        return false;
    }
    let throughput_behind = dec_fps < rx_fps * 0.85;
    let buffer_saturated = loss_percent < 2.0 && queue_ms >= (frame_ms * 4.0).max(50.0);
    let submit_stalled = submit_avg_ms.is_some_and(|avg| avg >= frame_ms * 0.8);
    throughput_behind || buffer_saturated || submit_stalled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_controls_hint_names_start_plus_back_not_quit_combo() {
        for capture in [false, true] {
            let with_pad = stream_controls_hint(1, capture);
            assert!(with_pad.contains("Start + Back"), "hint must name Start + Back: {with_pad}");
            assert!(
                !with_pad.contains("LB") && !with_pad.contains("RB"),
                "hint must never tell users to press the Quit combo: {with_pad}"
            );
            let remote_only = stream_controls_hint(0, capture);
            assert!(remote_only.contains("BACK"));
            assert!(!remote_only.contains("LB"));
        }
        assert!(stream_controls_hint(0, true).contains("Hold BACK"));
        assert!(stream_controls_hint(0, true).contains("Ctrl+Alt+Shift+Tab"));
        assert!(!stream_controls_hint(0, false).contains("Hold BACK"));
    }

    #[test]
    fn stream_input_mode_hides_cursor_and_tracks_mouse_and_meta_capture() {
        // Inactive (menu, Control Center, curtain, on-screen keyboard, or exit) restores all.
        assert_eq!(
            StreamInputMode::for_state(false, MouseMode::Capture, true),
            StreamInputMode::default()
        );
        // Active stream in Captured mode hides cursor, enables relative mode, and captures Meta.
        assert_eq!(
            StreamInputMode::for_state(true, MouseMode::Capture, true),
            StreamInputMode {
                cursor_hidden: true,
                relative_mouse: true,
                capture_meta: true,
            }
        );
        // Active stream in Desktop pointer (Absolute) mode still hides TV cursor without relative warp.
        assert_eq!(
            StreamInputMode::for_state(true, MouseMode::Absolute, false),
            StreamInputMode {
                cursor_hidden: true,
                relative_mouse: false,
                capture_meta: false,
            }
        );
        // Automatic mode (no host cursor-shape surface on webOS) falls back to Captured (relative).
        assert_eq!(
            StreamInputMode::for_state(true, MouseMode::Automatic, true),
            StreamInputMode {
                cursor_hidden: true,
                relative_mouse: true,
                capture_meta: true,
            }
        );
    }

    #[test]
    fn duration_to_wait_ms_avoids_sub_ms_busy_spin() {
        assert_eq!(duration_to_wait_ms(Duration::ZERO), 0);
        assert_eq!(duration_to_wait_ms(Duration::from_micros(250)), 1);
        assert_eq!(duration_to_wait_ms(Duration::from_millis(200)), 200);
    }

    #[test]
    fn key_text_pending_survives_unrelated_events_and_avoids_doubled_chars() {
        let mut kb = Keyboard::default();
        let mut input = Vec::new();

        // Simulate KEYDOWN('a') pushing fallback text and recording its slot.
        kb.take_pending();
        kb.key_text(input.len());
        input.push(egui::Event::Text("a".into()));

        // Simulate unrelated MOUSEMOTION arriving between KEYDOWN and TEXTINPUT.
        // Crucially, MOUSEMOTION must NOT call kb.take_pending().
        input.push(egui::Event::PointerMoved(Pos2::new(100.0, 200.0)));

        // Simulate TEXTINPUT("A") arriving with layout/Shift applied: replaces slot 0 in place.
        let slot = kb.take_pending();
        assert_eq!(slot, Some(0));
        assert!(apply_text_input(&mut input, "A".into(), slot));

        let texts: Vec<&str> = input
            .iter()
            .filter_map(|e| match e {
                egui::Event::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["A"], "character must be replaced once, not doubled");
    }

    #[test]
    fn early_stream_events_carry_session_id_for_buffering() {
        assert_eq!(
            Event::ConnectionPoor {
                session_id: 7,
                poor: true,
            }
            .stream_session_id(),
            Some(7)
        );
        assert_eq!(
            Event::StreamEnded {
                session_id: 7,
                message: "ended".into(),
            }
            .stream_session_id(),
            Some(7)
        );
        assert_eq!(
            Event::Motion {
                session_id: 7,
                controller: 0,
                kind: 1,
                rate_hz: 250,
            }
            .stream_session_id(),
            Some(7)
        );
        // Connect-lifecycle events must NOT be buffered as stream events.
        assert_eq!(
            Event::Stage {
                session_id: 7,
                stage: "Connecting".into(),
            }
            .stream_session_id(),
            None
        );
        assert_eq!(Event::ConfirmReplace { session_id: 7 }.stream_session_id(), None);
        assert_eq!(
            Event::StreamFailed {
                session_id: 7,
                message: "nope".into(),
            }
            .stream_session_id(),
            None
        );
    }

    #[test]
    fn tv_decoder_behind_tick_detects_throughput_buffer_and_submit_stalls() {
        let frame_60 = 1000.0 / 60.0;
        let frame_120 = 1000.0 / 120.0;
        // Healthy 60 fps and 120 fps streams do not trigger.
        assert!(!tv_decoder_behind_tick(60.0, 60.0, frame_60, 16.0, 0.0, Some(1.0)));
        assert!(!tv_decoder_behind_tick(120.0, 118.0, frame_120, 16.0, 0.0, Some(1.5)));
        // Low static desktop FPS (< 15 fps) does not trigger.
        assert!(!tv_decoder_behind_tick(10.0, 6.0, frame_60, 100.0, 0.0, Some(20.0)));
        // Decoded FPS falling behind received FPS triggers.
        assert!(tv_decoder_behind_tick(120.0, 90.0, frame_120, 16.0, 0.0, Some(1.0)));
        // Saturated TV buffer without network loss triggers; with network loss it does not.
        assert!(tv_decoder_behind_tick(60.0, 60.0, frame_60, 80.0, 0.0, Some(1.0)));
        assert!(!tv_decoder_behind_tick(60.0, 60.0, frame_60, 80.0, 5.0, Some(1.0)));
        // High NDL submit latency (>= 80% of frame interval) triggers.
        assert!(tv_decoder_behind_tick(120.0, 120.0, frame_120, 8.0, 0.0, Some(7.0)));
    }
}
