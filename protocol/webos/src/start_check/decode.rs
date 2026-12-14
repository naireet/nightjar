//! TV decode estimate: pictures handed to NDL that the TV's decoder has not finished yet, times
//! the frame interval. The decoder's root-only `/proc/lxvdec/<instance>/status` counts decoded
//! pictures (`frame_decoded`) but keeps no timings. Its read is timestamped by the root shell
//! (CLOCK_MONOTONIC from `/proc/timer_list`, else `/proc/uptime`) with shell builtins only, so
//! Nightjar can count its own submissions at that instant rather than after the read's ~100 ms
//! round trip (13 pictures at 120 fps). Once a second, on the check's thread; never `/proc/lxvo`.

use std::time::Duration;

use super::{INSTANCE, READ_TIMEOUT_MS, TAG, exec, field};
use crate::logf;
use crate::media::MediaShared;
use crate::ndl;

/// More pictures than this inside the decoder means the counters don't line up.
const MAX_IN_DECODER: usize = 60;
/// A read whose two timestamps are further apart than this is too uncertain to place.
const MAX_BRACKET_NS: u64 = 30_000_000;
const EVERY: Duration = Duration::from_secs(1);
/// Consecutive failed reads before the estimate gives up for the stream.
const MAX_FAILURES: u32 = 3;

fn read_command() -> String {
    format!(
        "cd /proc/lxvdec || exit 1; set --; for d in *_*; do [ -d \"$d\" ] && [ ! -L \"$d\" ] && case \"$d\" in {INSTANCE}) set -- \"$@\" \"$d\";; esac; done; \
         echo \"@@count $#\"; [ $# -eq 1 ] || exit 0; \
         now() {{ c=; i=0; if [ -r /proc/timer_list ]; then while [ $i -lt 6 ] && read -r a b n r; do i=$((i+1)); if [ \"$a $b\" = \"now at\" ]; then c=\"mono $n\"; break; fi; done < /proc/timer_list; fi; \
         if [ -z \"$c\" ]; then read -r u r < /proc/uptime; c=\"boot $u\"; fi; echo \"@@clock $c\"; }}; \
         now; exec 3< \"/proc/lxvdec/$1/status\"; IFS= read -r l <&3; now; \
         echo \"@@status $1\"; printf '%s\\n' \"$l\"; head -c 16384 <&3; echo; exec 3<&-"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    /// CLOCK_MONOTONIC, nanoseconds.
    Mono(u64),
    /// CLOCK_BOOTTIME, hundredths of a second.
    Boot(u64),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DecoderRead {
    instances: Option<u32>,
    instance: String,
    clocks: Vec<Clock>,
    frame_decoded: Option<u64>,
}

fn parse(text: &str) -> DecoderRead {
    let mut read = DecoderRead::default();
    let mut block = "";
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("@@") {
            let mut words = rest.split_whitespace();
            block = words.next().unwrap_or("");
            match block {
                "count" => read.instances = words.next().and_then(|n| n.parse().ok()),
                "status" => read.instance = words.next().unwrap_or("").to_owned(),
                "clock" => {
                    let clock = match (words.next(), words.next()) {
                        (Some("mono"), Some(ns)) => ns.parse().ok().map(Clock::Mono),
                        (Some("boot"), Some(secs)) => centiseconds(secs).map(Clock::Boot),
                        _ => None,
                    };
                    read.clocks.extend(clock);
                }
                _ => {}
            }
            continue;
        }
        if block == "status"
            && let Some(("frame_decoded", value)) = field(line)
            && let Ok(n) = value.parse()
        {
            read.frame_decoded.get_or_insert(n);
        }
    }
    read
}

/// `/proc/uptime`'s "12345.67" in hundredths of a second.
fn centiseconds(secs: &str) -> Option<u64> {
    let (whole, frac) = secs.split_once('.')?;
    let frac = format!("{frac:0<2}");
    Some(whole.parse::<u64>().ok()? * 100 + frac.get(..2)?.parse::<u64>().ok()?)
}

/// The read's instant on CLOCK_MONOTONIC (midpoint of its two timestamps) and its uncertainty.
fn placed(clocks: &[Clock]) -> Option<(u64, u64)> {
    let [first, second] = clocks else {
        return None;
    };
    let mono = |clock: &Clock| -> Option<u64> {
        match *clock {
            Clock::Mono(ns) => Some(ns),
            // The middle of uptime's 10 ms step, moved onto the monotonic clock.
            Clock::Boot(cs) => {
                let boot = cs * 10_000_000 + 5_000_000;
                let offset = ndl::boot_ns().checked_sub(ndl::mono_ns())?;
                boot.checked_sub(offset)
            }
        }
    };
    let (a, b) = (mono(first)?, mono(second)?);
    let step = if matches!(first, Clock::Boot(_)) {
        10_000_000
    } else {
        0
    };
    let width = b.checked_sub(a)? + step;
    Some((a + (b - a) / 2, width))
}

/// Pictures inside the decoder from Nightjar's submissions and the decoder's count, or `None`
/// when they can't describe the same load.
fn in_decoder(submitted: u64, decoded: u64) -> Option<u32> {
    // A picture finishing at the read's instant may land on either side of it.
    if decoded > submitted + 1 {
        return None;
    }
    let n = submitted.saturating_sub(decoded) as usize;
    (n <= MAX_IN_DECODER).then_some(n as u32)
}

/// The value at `percent` of the readings in `counts` (a histogram by pictures).
fn percentile(counts: &[u32], percent: u32) -> u32 {
    let total: u32 = counts.iter().sum();
    let rank = (total * percent).div_ceil(100).max(1);
    let mut seen = 0;
    for (n, &count) in counts.iter().enumerate() {
        seen += count;
        if seen >= rank {
            return n as u32;
        }
    }
    0
}

/// Waits `EVERY`, or less if the stream ends; whether it is still loaded.
fn wait(ndl: &ndl::Ndl, generation: u64) -> bool {
    for _ in 0..10 {
        std::thread::sleep(EVERY / 10);
        if ndl.revision(generation).is_none() {
            return false;
        }
    }
    true
}

pub(super) fn run(shared: &MediaShared, generation: u64, fps: i32) {
    let Ok(ndl) = ndl::ndl() else {
        return;
    };
    let frame_ms = 1000.0 / fps.max(1) as f32;
    let mut counts = [0u32; MAX_IN_DECODER + 1];
    let (mut skipped, mut failures) = (0u32, 0u32);
    let mut last_skip = String::new();
    let mut first = true;
    while wait(ndl, generation) {
        let Some(revision) = ndl.revision(generation) else {
            break;
        };
        let text = match exec(&read_command(), READ_TIMEOUT_MS) {
            Ok(text) => {
                failures = 0;
                text
            }
            Err(e) => {
                failures += 1;
                if failures >= MAX_FAILURES {
                    logf!("{TAG} decode estimate unavailable: {e}");
                    break;
                }
                continue;
            }
        };
        let read = parse(&text);
        let at = placed(&read.clocks);
        let submitted = at.and_then(|(at, _)| ndl.submitted_at(revision, at));
        if first {
            first = false;
            logf!(
                "{TAG} decode first read: decoders={:?} {} frame_decoded={:?} submitted={submitted:?} clocks={:?} bracket={:?} us",
                read.instances,
                read.instance,
                read.frame_decoded,
                read.clocks,
                at.map(|(_, width)| width / 1000),
            );
        }
        let estimate = if ndl.revision(generation) != Some(revision) {
            Err("the load changed during the read".to_owned())
        } else if read.instances != Some(1) {
            Err(format!("{:?} decoders", read.instances))
        } else if at.is_none_or(|(_, width)| width > MAX_BRACKET_NS) {
            Err(format!("no exact time for the read ({:?})", read.clocks))
        } else {
            match (submitted, read.frame_decoded) {
                (Some(submitted), Some(decoded)) => in_decoder(submitted, decoded)
                    .ok_or(format!("submitted {submitted} vs frame_decoded {decoded}")),
                (None, _) => Err("the submit log does not reach the read".to_owned()),
                (_, None) => Err("no frame_decoded".to_owned()),
            }
        };
        match estimate {
            Ok(n) => {
                counts[n as usize] += 1;
                shared.set_decode_estimate(n);
            }
            Err(why) => {
                skipped += 1;
                last_skip = why;
            }
        }
    }
    let taken: u32 = counts.iter().sum();
    if taken == 0 {
        logf!("{TAG} decode estimate: no readings ({skipped} skipped: {last_skip})");
        return;
    }
    let (median, p95) = (percentile(&counts, 50), percentile(&counts, 95));
    let last = if last_skip.is_empty() {
        String::new()
    } else {
        format!(" (last: {last_skip})")
    };
    logf!(
        "{TAG} decode estimate: {taken} readings, median ≈ {:.1} ms ({median} frames), p95 ≈ {:.1} ms ({p95} frames), {skipped} skipped{last}",
        median as f32 * frame_ms,
        p95 as f32 * frame_ms,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_gives_its_decoder_count_and_both_timestamps() {
        let read = parse(
            "@@count 1\n@@clock mono 84278123456789\n@@clock mono 84278123756789\n@@status 00000212_ffffffc0884c2c00\nframe_decoded : 1203\nframe_decoded_all : 1300\n",
        );
        assert_eq!(read.instances, Some(1));
        assert_eq!(read.frame_decoded, Some(1203));
        assert_eq!(placed(&read.clocks), Some((84278123606789, 300_000)));
        assert_eq!(centiseconds("84278.7"), Some(8427870));
    }

    #[test]
    fn pictures_in_the_decoder_and_their_spread() {
        assert_eq!(in_decoder(1205, 1203), Some(2));
        assert_eq!(in_decoder(1203, 1204), Some(0));
        assert_eq!(in_decoder(10, 500), None);
        let mut counts = [0u32; MAX_IN_DECODER + 1];
        counts[1] = 90;
        counts[3] = 10;
        assert_eq!((percentile(&counts, 50), percentile(&counts, 95)), (1, 3));
    }
}
