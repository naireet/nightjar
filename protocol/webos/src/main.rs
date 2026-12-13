//! Nightjar for LG webOS TVs: a native app (installed in Developer Mode as an .ipk) that finds,
//! pairs with and streams from PCs running Sunshine or another Moonlight host, on the shared
//! `nightjar-core` engine. The TV's SDL2 gives the window and input, NDL DirectMedia decodes.

// The TV runs Linux. Elsewhere (a workspace build on macOS or Windows) the crate is an empty
// program: the TV's libraries and the Linux calls it makes are not there.
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod extras;
#[cfg(target_os = "linux")]
mod gfx;
#[cfg(target_os = "linux")]
mod guests;
#[cfg(target_os = "linux")]
mod hosts;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod keyboard;
#[cfg(target_os = "linux")]
mod log;
#[cfg(target_os = "linux")]
mod media;
#[cfg(target_os = "linux")]
mod ndl;
#[cfg(target_os = "linux")]
mod opus;
#[cfg(target_os = "linux")]
mod pads;
#[cfg(target_os = "linux")]
mod paths;
#[cfg(target_os = "linux")]
mod power;
#[cfg(target_os = "linux")]
mod sdl;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
mod start_check;
#[cfg(target_os = "linux")]
mod stream;

/// The app id in `appinfo.json`; webOS also passes it to the process as `APPID`.
#[cfg(target_os = "linux")]
pub const APP_ID: &str = "com.butterpollo.nightjar";

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(run());
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn local_day(secs: u64) -> i64 {
    if let Ok(t) = libc::time_t::try_from(secs) {
        // SAFETY: zeroed `libc::tm` written by thread-safe POSIX `localtime_r`.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let out = unsafe { libc::localtime_r(&t, &mut tm) };
        if !out.is_null() {
            return nightjar_desktop_ui::platform_hooks::days_from_civil(
                i64::from(tm.tm_year) + 1900,
                (tm.tm_mon + 1).max(1) as u32,
                tm.tm_mday.max(1) as u32,
            );
        }
    }
    (secs / 86_400) as i64
}

#[cfg(target_os = "linux")]
fn register_platform_hooks() {
    nightjar_desktop_config::register_internet_hook(nightjar_core::internet::set_enabled);
    nightjar_desktop_ui::platform_hooks::register(
        nightjar_desktop_ui::platform_hooks::PlatformHooks {
            pyrowave_probe: |_, _, _| {
                Some(Err("PyroWave is not supported on webOS TV".to_owned()))
            },
            local_day,
            copy_text: |_| false,
            font_loader: Some((gfx::webos_system_fonts, gfx::is_usable_outline_face)),
            ..nightjar_desktop_ui::platform_hooks::PlatformHooks::default()
        },
    );
}

#[cfg(target_os = "linux")]
fn run() -> i32 {
    register_platform_hooks();
    logf!(
        "Nightjar {} for webOS starting, data in {}{}",
        nightjar_desktop_config::VERSION,
        paths::data_dir().display(),
        if paths::data_dir_persistent() { "" } else { " (lost when the TV restarts)" }
    );
    for refused in paths::data_dir_refused() {
        logf!("data folder not writable: {refused}");
    }
    let sdl = match sdl::Sdl::load() {
        Ok(sdl) => sdl,
        Err(e) => {
            logf!("{e}");
            return 1;
        }
    };
    // SDL-webOS hints: Nightjar handles Back and Exit itself, and the pointer hides after five
    // idle seconds. Keys that open another app stay with webOS (SDL_WEBOS_ACCESS_POLICY_
    // KEYACTION_LAUNCH_APP is left alone), so the remote's settings key shows the TV's settings
    // over a game too; on webOS 26 a controller's View button may then open LG's Gaming Portal.
    for (name, value) in [
        ("SDL_WEBOS_ACCESS_POLICY_KEYS_BACK", "true"),
        ("SDL_WEBOS_ACCESS_POLICY_KEYS_EXIT", "true"),
        ("SDL_WEBOS_CURSOR_SLEEP_TIME", "5000"),
        ("SDL_WEBOS_CURSOR_FREQUENCY", "120"),
        ("SDL_WEBOS_CURSOR_CALIBRATION_DISABLE", "true"),
        ("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1"),
        ("SDL_VIDEO_ALLOW_SCREENSAVER", "1"),
        ("SDL_VIDEO_EGL_ALLOW_TRANSPARENCY", "1"),
    ] {
        sdl.hint(name, value);
    }
    // SAFETY: SDL_Init on the main thread before any other SDL call.
    let rc = unsafe {
        (sdl.init)(sdl::INIT_VIDEO | sdl::INIT_EVENTS | sdl::INIT_JOYSTICK | sdl::INIT_GAMECONTROLLER)
    };
    if rc != 0 {
        logf!("SDL_Init failed: {}", sdl.error());
        log::flush();
        return 1;
    }
    sdl.enable_wake();
    // NDL starts once SDL's video is up and before the window, in moonlight-tv's order with this
    // same SDL-webOS: NDL drives the video plane through the SDL it links, and started before
    // SDL_Init it refuses every load later ("player is not loaded").
    let multichannel = match ndl::ndl().and_then(|n| n.init(APP_ID).map(|()| n)) {
        Ok(n) => {
            start_check::prewarm();
            n.multichannel()
        }
        Err(e) => {
            logf!("{e}");
            false
        }
    };
    let mut gfx = match gfx::Gfx::new(&sdl) {
        Ok(gfx) => gfx,
        Err(e) => {
            logf!("{e}");
            logf!(
                "On webOS 24 and later a failed window usually means Developer Mode's jail lost its settings after a firmware update: turn Developer Mode off, restart the TV and turn it on again."
            );
            ndl::shutdown();
            sdl.disable_wake();
            // SAFETY: SDL was initialised above.
            unsafe { (sdl.quit)() };
            log::flush();
            return 1;
        }
    };
    let mut app = match app::App::new(&sdl, multichannel, gfx.egui.clone()) {
        Ok(app) => app,
        Err(e) => {
            logf!("the PC list could not open: {e}");
            ndl::shutdown();
            gfx.destroy(&sdl);
            sdl.disable_wake();
            // SAFETY: as above.
            unsafe { (sdl.quit)() };
            log::flush();
            return 1;
        }
    };
    while !app.quit {
        let wait = app.wait_ms();
        let first = if wait == 0 { sdl.poll() } else { sdl.wait(wait) };
        if let Some(event) = first {
            app.sdl_event(&event);
            while let Some(event) = sdl.poll() {
                app.sdl_event(&event);
            }
        }
        app.pump();
        if app.quit {
            break;
        }
        app.set_window(gfx.pointer_area(&sdl));
        if app.needs_frame() {
            let transparent = app.transparent();
            let events = app.take_input();
            let outcome = gfx.frame(&sdl, transparent, events, |ui| app.draw(ui));
            app.after_frame(outcome);
        }
    }
    logf!("exiting");
    app.shutdown();
    ndl::shutdown();
    gfx.destroy(&sdl);
    sdl.disable_wake();
    // SAFETY: last SDL call.
    unsafe { (sdl.quit)() };
    log::flush();
    0
}
