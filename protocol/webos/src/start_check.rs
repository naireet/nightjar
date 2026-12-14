//! LG C1 "bad start" check. A stream whose video output was first configured at 60 Hz, before
//! the stream's 120 fps was known, keeps a broken presentation cadence for the whole session
//! although the TV decodes every frame. The output's `frames_matched` counter is above zero from
//! the first frames on such a start and stays at zero on a good one, so the check reads it once
//! some frames have been shown and reloads NDL once when it is set.
//!
//! The output's state lives in root-only `/proc/lxvo` nodes, which the jailed app reads through
//! Homebrew Channel's root `exec` service. Only the status, rate and vsync files are read (as the
//! TV's pacing observer does), never a video-sink getter or the output queue. Every read runs on
//! the check's own thread with a timeout. A failed read means "unavailable" and never reloads.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::logf;
use crate::media::MediaShared;
use crate::ndl;

mod decode;

/// Log prefix for everything about this check.
pub const TAG: &str = "[c1-ndl]";
/// The fork build's tag (`c1fix.N`), set by its CI workflow.
const BUILD: &str = match option_env!("NIGHTJAR_BUILD_TAG") {
    Some(tag) => tag,
    None => "local build",
};

const SERVICE: &str = "luna://org.webosbrew.hbchannel.service/exec";
/// The service answers in ~110 ms once running; a cold start takes seconds.
const READ_TIMEOUT_MS: u32 = 2000;
const WARM_TIMEOUT_MS: u32 = 15000;
/// Frames shown before the verdict (~0.5 s at 120 fps): `frames_matched` is set by then.
const VERDICT_FRAMES: u64 = 60;
/// How long to wait for those frames before giving up.
const FRAME_WAIT: Duration = Duration::from_secs(8);
/// A native instance directory, as the observer accepts it: 8 hex digits, `_`, 16 hex digits.
const INSTANCE: &str = "[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]_[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]";

fn read_command() -> String {
    format!(
        "cd /proc/lxvo || exit 1; set --; for d in *_*; do [ -d \"$d\" ] && [ ! -L \"$d\" ] && case \"$d\" in {INSTANCE}) set -- \"$@\" \"$d\";; esac; done; \
         echo \"@@count $#\"; [ $# -eq 1 ] || exit 0; \
         echo \"@@status $1\"; head -c 16384 \"/proc/lxvo/$1/status\"; echo; \
         echo @@rate; head -c 16384 /proc/lxvo/vdisp/rate; echo; \
         echo @@vsync; head -c 16384 /proc/lxvo/vdisp/vsync"
    )
}

/// What the output's nodes said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputState {
    pub instances: Option<u32>,
    pub frames_matched: Option<u64>,
    pub frames_written: Option<u64>,
    pub rate_res: Option<u64>,
    pub duration_90k: Option<u64>,
    pub vsync_residual: Option<u64>,
    pub cur_intv_27m: Option<u64>,
}

impl std::fmt::Display for OutputState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let v = |x: Option<u64>| x.map_or_else(|| "-".to_owned(), |x| x.to_string());
        write!(
            f,
            "outputs={} frames_matched={} frames_written={} rate.FrameRateRes={} rate.FrameDuration90K={} vsync.ui32FrameResidual={} vsync.cur_intv27M={}",
            v(self.instances.map(u64::from)),
            v(self.frames_matched),
            v(self.frames_written),
            v(self.rate_res),
            v(self.duration_90k),
            v(self.vsync_residual),
            v(self.cur_intv_27m),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Good,
    Bad(String),
    /// Not enough to decide: never reloads.
    Unknown(String),
}

/// Whether this start is bad: the output matched frames before the stream's rate was known.
pub fn verdict(state: &OutputState) -> Verdict {
    match state.instances {
        Some(1) => {}
        Some(n) => return Verdict::Unknown(format!("{n} output instances")),
        None => return Verdict::Unknown("no output listing".into()),
    }
    let Some(matched) = state.frames_matched else {
        return Verdict::Unknown("no frames_matched".into());
    };
    if state.frames_written.unwrap_or(0) == 0 {
        return Verdict::Unknown("the output has written no frame yet".into());
    }
    if matched == 0 {
        return Verdict::Good;
    }
    // Validated on the C1 (webOS 6) only, whose output reports its rate and vsync. Other TVs
    // (the C6H on webOS 26 shows neither) may keep frames_matched at 1 on good starts.
    if state.rate_res.is_none() || state.vsync_residual.is_none() {
        return Verdict::Unknown(format!(
            "frames_matched={matched}, but no C1 rate/vsync output state: logged only"
        ));
    }
    Verdict::Bad(format!("frames_matched={matched}"))
}

/// `key = value` or `key: value`, as the observer reads these nodes.
fn field(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(['=', ':'])?;
    let key = key.trim();
    (!key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.'))
    .then(|| (key, value.trim()))
}

/// A `- Section -` banner in the rate node.
fn section(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix('-')?.strip_suffix('-')?.trim();
    (!inner.is_empty() && inner.bytes().all(|b| b.is_ascii_alphabetic())).then_some(inner)
}

/// Parses the read's output: an `@@count` line, then `@@status <instance>`, `@@rate` and
/// `@@vsync` blocks.
pub fn parse(text: &str) -> OutputState {
    let mut state = OutputState::default();
    let mut block = "";
    // The rate node repeats candidate rates per section; when sectioned, its status is the live one.
    let rate_sectioned = {
        let mut in_rate = false;
        text.lines().any(|line| {
            if let Some(rest) = line.strip_prefix("@@") {
                in_rate = rest.trim() == "rate";
                return false;
            }
            in_rate && section(line).is_some()
        })
    };
    let mut rate_section = "header";
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("@@") {
            let mut words = rest.split_whitespace();
            block = words.next().unwrap_or("");
            if block == "count" {
                state.instances = words.next().and_then(|n| n.parse().ok());
            }
            continue;
        }
        if block == "rate"
            && let Some(name) = section(line)
        {
            rate_section = name;
            continue;
        }
        let Some((key, value)) = field(line) else {
            continue;
        };
        let Ok(number) = value.parse::<u64>() else {
            continue;
        };
        let live_rate = !rate_sectioned || rate_section == "Status";
        let slot = match (block, key) {
            ("status", "frames_matched") => &mut state.frames_matched,
            ("status", "frames_written") => &mut state.frames_written,
            ("rate", "FrameRateRes") if live_rate => &mut state.rate_res,
            ("rate", "FrameDuration90K") if live_rate => &mut state.duration_90k,
            ("vsync", "ui32FrameResidual") => &mut state.vsync_residual,
            ("vsync", "cur_intv27M") => &mut state.cur_intv_27m,
            _ => continue,
        };
        slot.get_or_insert(number);
    }
    state
}

/// Runs `command` as root through Homebrew Channel; its stdout, or why not.
fn exec(command: &str, timeout_ms: u32) -> Result<String, String> {
    let payload = serde_json::json!({ "command": command }).to_string();
    let output = Command::new("/usr/bin/luna-send-pub")
        .args(["-n", "1", "-w", &timeout_ms.to_string(), SERVICE, &payload])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("luna-send-pub: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let reply: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|_| format!("no reply in {timeout_ms} ms"))?;
    if reply["returnValue"] != serde_json::Value::Bool(true) {
        return Err(format!(
            "refused: {}",
            text.trim().chars().take(160).collect::<String>()
        ));
    }
    Ok(reply["stdoutString"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// One read of the output's state.
fn sample() -> Result<OutputState, String> {
    let text = exec(&read_command(), READ_TIMEOUT_MS)?;
    let state = parse(&text);
    if state.instances.is_none() || (state.instances == Some(1) && state.frames_matched.is_none()) {
        return Err(format!(
            "unparsed: {:?}",
            text.chars().take(300).collect::<String>()
        ));
    }
    Ok(state)
}

/// Starts Homebrew Channel's service at app launch so a stream's reads skip its cold start.
pub fn prewarm() {
    let spawned = std::thread::Builder::new()
        .name("c1-ndl-warm".into())
        .spawn(|| match exec("true", WARM_TIMEOUT_MS) {
            Ok(_) => logf!("{TAG} {BUILD}: root reads available"),
            Err(e) => logf!("{TAG} {BUILD}: root reads unavailable: {e}"),
        });
    if let Err(e) = spawned {
        logf!("{TAG} no prewarm thread: {e}");
    }
}

/// Checks the stream that `generation` loaded, then estimates its TV decode time, on its own
/// thread. Only streams above 60 fps can start bad this way.
pub fn spawn(shared: Arc<MediaShared>, generation: u64, fps: i32) {
    let spawned = std::thread::Builder::new()
        .name("c1-ndl".into())
        .spawn(move || {
            if fps > 60 {
                run(&shared, generation);
            } else {
                logf!("{TAG} check skipped: a {fps} fps stream");
            }
            decode::run(&shared, generation, fps);
        });
    if let Err(e) = spawned {
        logf!("{TAG} check skipped: no thread: {e}");
    }
}

/// Waits until at least `target` frames went to the decoder, while `generation` (and the load
/// `revision`, when given) stays loaded; the count, or why not.
fn wait_frames(
    shared: &MediaShared,
    ndl: &ndl::Ndl,
    generation: u64,
    revision: Option<u64>,
    target: u64,
) -> Result<u64, &'static str> {
    let start = Instant::now();
    loop {
        match ndl.revision(generation) {
            None => return Err("the stream ended"),
            Some(now) if revision.is_some_and(|r| r != now) => {
                return Err("the load changed");
            }
            Some(_) => {}
        }
        let frames = shared.frames.load(std::sync::atomic::Ordering::Relaxed);
        if frames >= target {
            return Ok(frames);
        }
        if start.elapsed() > FRAME_WAIT {
            return Err("no frames in time");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run(shared: &MediaShared, generation: u64) {
    let Ok(ndl) = ndl::ndl() else {
        return;
    };
    if let Err(why) = wait_frames(shared, ndl, generation, None, 1) {
        logf!("{TAG} check stopped before the first frame: {why}");
        return;
    }
    // Evidence only: a bad start may still show its first 60 Hz configuration here.
    match sample() {
        Ok(state) => logf!("{TAG} at the first frame: {state}"),
        Err(e) => logf!("{TAG} at the first frame: read unavailable ({e})"),
    }
    let frames = match wait_frames(shared, ndl, generation, None, VERDICT_FRAMES) {
        Ok(frames) => frames,
        Err(why) => {
            logf!("{TAG} no verdict: {why}");
            return;
        }
    };
    let Some(revision) = ndl.revision(generation) else {
        return;
    };
    let state = match sample() {
        Ok(state) => state,
        Err(e) => {
            logf!("{TAG} verdict: unavailable ({e}); no reload");
            return;
        }
    };
    logf!("{TAG} after {frames} frames: {state}");
    let reason = match verdict(&state) {
        Verdict::Good => {
            logf!("{TAG} verdict: good");
            return;
        }
        Verdict::Unknown(why) => {
            logf!("{TAG} verdict: unknown ({why}); no reload");
            return;
        }
        Verdict::Bad(reason) => reason,
    };
    logf!("{TAG} verdict: bad ({reason}); reloading NDL once");
    let started = Instant::now();
    let repaired = match ndl.reload_same_then(generation, revision, || shared.arm_need_idr()) {
        Ok(Some(repaired)) => {
            logf!(
                "{TAG} reloaded in {} ms; waiting for a key frame from the PC",
                started.elapsed().as_millis()
            );
            repaired
        }
        Ok(None) => {
            logf!("{TAG} reload skipped: the load changed since the read");
            return;
        }
        Err(e) => {
            logf!("{TAG} reload failed: {e}");
            shared.fail_stream(format!("The TV's decoder could not restart: {e}"));
            return;
        }
    };
    let reloaded_at = shared.frames.load(std::sync::atomic::Ordering::Relaxed);
    let target = reloaded_at + VERDICT_FRAMES;
    let frames = match wait_frames(shared, ndl, generation, Some(repaired), target) {
        Ok(frames) => frames,
        Err(why) => {
            logf!("{TAG} after reload: no read ({why})");
            return;
        }
    };
    let state = sample();
    if ndl.revision(generation) != Some(repaired) {
        logf!("{TAG} after reload: the load changed during the read");
        return;
    }
    match state {
        Ok(state) => {
            let after = match verdict(&state) {
                Verdict::Good => "good".to_owned(),
                Verdict::Bad(why) => format!("still bad ({why})"),
                Verdict::Unknown(why) => format!("unknown ({why})"),
            };
            logf!(
                "{TAG} after reload, {} frames: {state}; {after}",
                frames - reloaded_at
            );
        }
        Err(e) => logf!("{TAG} after reload: read unavailable ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(status: &str, rate: &str) -> String {
        format!(
            "@@count 1\n@@status 00000214_ffffffc0884c2400\n{status}\n@@rate\n{rate}\n@@vsync\nui32FrameResidual = 120\ncur_intv27M = 225000\n"
        )
    }

    #[test]
    fn matched_frames_are_a_bad_start() {
        let state = parse(&read(
            "frames_written : 61\nframes_matched : 2\nframes_dropped : 0",
            "FrameRateRes = 120\nFrameDuration90K = 750",
        ));
        assert_eq!(state.frames_matched, Some(2));
        assert_eq!(state.rate_res, Some(120));
        assert_eq!(state.vsync_residual, Some(120));
        assert_eq!(verdict(&state), Verdict::Bad("frames_matched=2".into()));
    }

    #[test]
    fn no_matched_frames_are_a_good_start() {
        let state = parse(&read("frames_written = 60\nframes_matched = 0", ""));
        assert_eq!(verdict(&state), Verdict::Good);
    }

    #[test]
    fn unclear_state_never_reloads() {
        let idle = parse(&read("frames_written = 0\nframes_matched = 0", ""));
        assert!(matches!(verdict(&idle), Verdict::Unknown(_)));
        let two = parse("@@count 2\n");
        assert!(matches!(verdict(&two), Verdict::Unknown(_)));
        assert!(matches!(verdict(&parse("")), Verdict::Unknown(_)));
        // A TV without the C1's rate and vsync state never reloads on frames_matched alone.
        let other_tv = parse(
            "@@count 1\n@@status 00000214_ffffffc0884c2400\nframes_written = 61\nframes_matched = 1\n@@rate\n@@vsync\n",
        );
        assert!(matches!(verdict(&other_tv), Verdict::Unknown(_)));
    }

    #[test]
    fn a_sectioned_rate_node_reads_its_status_section() {
        let state = parse(&read(
            "frames_written = 60\nframes_matched = 0",
            "FrameRateLimit = 120\n- Config -\nFrameRateRes = 60\n- Status -\nFrameRateRes = 120\nFrameDuration90K = 750",
        ));
        assert_eq!(state.rate_res, Some(120));
        assert_eq!(state.duration_90k, Some(750));
    }
}
