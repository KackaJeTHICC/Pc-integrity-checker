//! What a recording of the graphics system says: who handed over pictures, how
//! often, and who paused when. Only facts, because the cause is a judgement.

use chrono::{DateTime, Local};

/// Everything of one kind from one source, such as presents of one program.
#[derive(Clone, Debug, PartialEq)]
pub struct Stream {
    /// Program name, or "Graphics driver" with its screen.
    pub who: String,
    /// The event's own name, as Windows calls it.
    pub what: String,
    /// Seconds since the start of the recording, in order.
    pub times: Vec<f64>,
}

/// Shorter pauses are normal.
const PAUSE: f64 = 2.0;
const MOST: usize = 40;

/// Usual events per second and the longest pause with its start. A pause also
/// counts if it lasts until the end of the recording.
fn rhythm(times: &[f64], length: f64) -> Option<(f64, f64, f64)> {
    let gaps: Vec<(f64, f64)> = times.windows(2).map(|w| (w[1] - w[0], w[0])).collect();
    let mut sizes: Vec<f64> = gaps.iter().map(|g| g.0).collect();
    sizes.sort_by(f64::total_cmp);
    // Without the pauses, so one long freeze does not lower the usual rate.
    let busy: f64 = sizes.iter().filter(|s| **s < PAUSE).sum();
    let count = sizes.iter().filter(|s| **s < PAUSE).count();
    let last = *times.last()?;
    let longest = gaps.into_iter().chain([(length - last, last)]).max_by(|a, b| a.0.total_cmp(&b.0))?;
    (count > 0).then(|| (count as f64 / busy.max(0.001), longest.0, longest.1))
}

/// The step that took longest from its start to its end, if that is a pause. A
/// step that never ended counts until the end of the recording.
fn stuck(starts: &[f64], stops: &[f64], length: f64) -> Option<(f64, f64, bool)> {
    let steps = starts.iter().enumerate().filter_map(|(n, s)| {
        let stop = stops.get(stops.partition_point(|e| e < s));
        let time = stop.unwrap_or(&length) - s;
        // The step began again in between, so only its end is missing in the
        // recording. Starts of the same moment belong together.
        let again = starts.get(n + 1).is_some_and(|next| *next > s + 0.5 && *next < s + time - 0.5);
        (!again).then_some((time, *s, stop.is_some()))
    });
    steps.max_by(|a, b| a.0.total_cmp(&b.0)).filter(|s| s.0 >= PAUSE)
}

/// Start of the sentence that names a screen, for counting it over incidents.
pub const STALLED: &str = "The output to ";

/// A screen whose refresh signal stopped while a picture waited for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stall {
    pub who: String,
    /// The last refresh signal before.
    pub from: f64,
    /// When the desktop got stuck over it.
    pub asked: f64,
    pub to: Option<f64>,
}

/// An order from Windows to the driver about the refresh signal of a screen.
#[derive(Clone, Debug)]
pub struct Switch {
    pub time: f64,
    pub on: bool,
    pub by: String,
}

/// Start of the sentence that says whose part was missing.
pub const BROKE: &str = "Where it broke: ";

/// Whose part was missing during a stall: Windows' order or the driver's signal.
/// `raw` are the signals as they came from the driver.
/// `complete` says that the recording of the orders reaches back far enough.
pub fn cause(s: &Stall, length: f64, switches: &[Switch], complete: bool, raw: &[f64], clock: &dyn Fn(f64) -> String) -> String {
    let end = s.to.unwrap_or(length);
    let last = switches.iter().filter(|w| w.time < end - 0.05).max_by(|a, b| a.time.total_cmp(&b.time));
    let arrived = raw.iter().filter(|t| (s.from + 0.005..end - 0.05).contains(*t)).count();
    // Only counts as silence if signals from this output are recorded at all.
    let heard = raw.iter().any(|t| (s.from - 5.0..s.from + 0.005).contains(t));
    let verdict = if arrived > 3 {
        format!("the driver sent {arrived} refresh signals for this screen during the stall, but Windows did not act on them. That points to Windows")
    } else {
        match last {
            Some(w) if !w.on => format!("Windows turned the refresh signal of this screen off at {} (by {}) and did not turn it on again although a picture waited. That points to Windows, not to the driver", clock(w.time), w.by),
            Some(_) if !heard => "Windows had the refresh signal turned on, but the raw signals of this screen are not in the recording, so it stays open whether they came".into(),
            Some(w) if w.time > s.from => format!("Windows turned the refresh signal of this screen on at {} (by {}), but none came. That points to the graphics driver or the card", clock(w.time), w.by),
            Some(w) => format!("Windows had left the refresh signal of this screen on since {}, but it stopped coming. That points to the graphics driver or the card", clock(w.time)),
            // A screen where something always waits for the signal gets no orders.
            None if complete && heard => "Windows gave no order to turn the refresh signal of this screen off, but it stopped coming. That points to the graphics driver or the card".into(),
            None => "the recording holds no order about the refresh signal of this screen before it came back, so it stays open who stopped it".into(),
        }
    };
    let woke = s.to.and_then(|t| switches.iter().find(|w| w.on && (t - 1.0..t + 0.02).contains(&w.time) && w.time >= end - 0.05));
    let woke = woke.map_or(String::new(), |w| format!(". Right before it came back, Windows turned the signal on at {} (by {})", clock(w.time), w.by));
    format!("{BROKE}{verdict}{woke}")
}

/// Steps of the desktop that took far too long: name, start, length, whether it
/// ended.
fn jams(streams: &[Stream], length: f64) -> Vec<(String, f64, f64, bool)> {
    let mut out = vec![];
    for s in streams.iter().filter(|s| s.who.eq_ignore_ascii_case("dwm.exe")) {
        let Some(step) = s.what.strip_suffix(" Start") else { continue };
        let ends = streams.iter().find(|e| e.who == s.who && e.what.strip_suffix(" Stop") == Some(step));
        // Work for the card is finished elsewhere.
        if let Some(e) = ends
            && let Some((time, from, ended)) = stuck(&s.times, &e.times, length)
            && !e.times.is_empty()
            && step.starts_with("SCHEDULE_")
        {
            out.push((step.to_string(), from, time, ended));
        }
    }
    out
}

/// Screens whose refresh signal stopped while a new picture waited for them,
/// just as dwm.exe got stuck. A signal that stops with nothing to show is
/// normal, because Windows turns it off then.
pub fn stalls(streams: &[Stream], length: f64) -> Vec<Stall> {
    let jams = jams(streams, length);
    let mut out: Vec<Stall> = vec![];
    for sync in streams.iter().filter(|s| s.who.starts_with(DRIVER) && s.what.starts_with("VSyncDPC")) {
        let ends = sync.times.iter().skip(1).copied().map(Some).chain([None]);
        for (from, to) in sync.times.iter().copied().zip(ends) {
            let end = to.unwrap_or(length);
            if end - from < PAUSE {
                continue;
            }
            // The signal may have been off for a while, as it is when nothing
            // changes. What matters is the picture that did not wake it.
            let held = jams.iter().filter(|j| (from - 0.5..end).contains(&j.1) && j.1 + j.2 > end - 1.0).find(|j| {
                let asked = from - 0.02..(j.1 + 1.0).min(end - 0.5);
                streams.iter().filter(|f| f.who == sync.who && f.what.contains("Flip")).any(|f| f.times.iter().any(|t| asked.contains(t)))
            });
            if let Some(j) = held
                && !out.iter().any(|o| o.who == sync.who)
            {
                out.push(Stall { who: sync.who.clone(), from, asked: j.1, to });
            }
        }
    }
    out
}

/// One line per stream, the ones that paused first.
pub fn describe(streams: &[Stream], start: DateTime<Local>, length: f64) -> Vec<String> {
    let clock = |s: f64| (start + chrono::Duration::milliseconds((s * 1000.0) as i64)).format("%H:%M:%S%.3f");
    let mut out = vec![format!("Recording of the graphics system from {} to {}. A pause is only a sign if there was something new to show.", clock(0.0), clock(length))];
    let mut lines: Vec<(bool, bool, usize, String)> = streams
        .iter()
        .filter(|s| s.times.len() >= 20)
        .filter_map(|s| {
            let (rate, pause, from) = rhythm(&s.times, length)?;
            let paused = pause >= PAUSE;
            let text = match paused {
                true if from + pause >= length - 0.01 => format!("stopped at {} and did not come back within {pause:.1} s", clock(from)),
                true => format!("paused for {pause:.1} s from {} to {}", clock(from), clock(from + pause)),
                false => "never paused".into(),
            };
            let desktop = s.who.eq_ignore_ascii_case("dwm.exe") || s.who.starts_with(DRIVER);
            Some((!desktop, !paused, usize::MAX - s.times.len(), format!("{}, {}: about {rate:.0} a second, {text}", s.who, s.what)))
        })
        .collect();
    lines.sort();
    if !streams.iter().any(|s| s.who.eq_ignore_ascii_case("dwm.exe")) {
        out.push("Nothing came from dwm.exe, which draws the desktop, in all that time".into());
    }
    // The best hint there is: the very step the desktop hung in.
    let steps = jams(streams, length).into_iter().map(|(step, from, time, ended)| {
        let end = if ended { format!("took {time:.1} s") } else { format!("had not finished {time:.1} s later") };
        format!("dwm.exe got stuck inside the step {step}, which began at {} and {end}", clock(from))
    });
    for Stall { who, from, to, .. } in stalls(streams, length) {
        let end = to.map_or("had not come back by the end of the recording".into(), |t| format!("came back at {}", clock(t)));
        out.push(format!("{STALLED}{} stopped sending its refresh signal at {} while a new picture waited for it, and {end}. dwm.exe waited for it, so every screen stood still. Look at the graphics driver, that output of the card, its cable and that monitor", who.trim_start_matches(DRIVER).trim_start_matches(", "), clock(from)));
    }
    out.extend(steps);
    out.extend(lines.into_iter().take(MOST).map(|l| l.3));
    out
}

pub const DRIVER: &str = "Graphics driver";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_part_that_stopped_is_told_from_the_part_that_went_on() {
        let every = |step: f64, on: &dyn Fn(f64) -> bool| (0..).map(|n| n as f64 * step).take_while(|t| *t < 60.0).filter(|t| on(*t)).collect::<Vec<_>>();
        let s = |who: &str, what: &str, times| Stream { who: who.into(), what: what.into(), times };
        let list = [
            s("game.exe", "Present", every(0.01, &|_| true)),
            s("dwm.exe", "Present", every(0.02, &|t| !(30.0..42.0).contains(&t))),
            s("Graphics driver, screen 0", "VSyncDPC", every(0.02, &|t| t < 50.0)),
            s("dwm.exe", "Rare", vec![1.0, 2.0]),
        ];
        let text = describe(&list, Local::now(), 60.0);
        assert_eq!(text.len(), 4, "{text:#?}");
        assert!(text[1..3].iter().any(|l| l.starts_with("dwm.exe, Present: about 50 a second, paused for 12.0 s")), "{text:#?}");
        assert!(text[1..3].iter().any(|l| l.contains("VSyncDPC") && l.contains("did not come back within 10.0 s")), "{text:#?}");
        assert!(text[3].starts_with("game.exe, Present: about 100 a second, never paused"), "{text:#?}");
        let list = [s("dwm.exe", "SCHEDULE_PRESENT Start", every(0.1, &|t| t < 20.05)), s("dwm.exe", "SCHEDULE_PRESENT Stop", every(0.1, &|t| t < 19.95))];
        assert!(describe(&list, Local::now(), 60.0)[1].contains("stuck inside the step SCHEDULE_PRESENT") && describe(&list, Local::now(), 60.0)[1].contains("had not finished 40.0 s later"));
        // The end of one step got lost, and the step began again later.
        assert_eq!(stuck(&[10.0, 72.0, 98.0, 99.0], &[9.0, 98.6, 99.1], 100.0), None);
        // The first real freeze this caught, in short.
        let list = [
            s("dwm.exe", "SCHEDULE_PRESENT Start", every(0.01, &|t| t < 20.025)),
            s("dwm.exe", "SCHEDULE_PRESENT Stop", every(0.01, &|t| t < 20.015)),
            s("Graphics driver, screen 0", "VSyncDPCMultiPlane", every(0.006, &|_| true)),
            s("Graphics driver, screen 1", "VSyncDPCMultiPlane", every(0.007, &|t| t < 20.0)),
            s("Graphics driver, screen 1", "MMIOFlipMultiPlaneOverlay", every(0.013, &|t| t < 20.0)),
            // Nothing new was shown here, so its silence means nothing.
            s("Graphics driver, screen 2", "VSyncDPCMultiPlane", every(0.016, &|t| t < 20.0)),
            s("Graphics driver, screen 2", "MMIOFlipMultiPlaneOverlay", every(0.016, &|t| t < 15.0)),
        ];
        let text = describe(&list, Local::now(), 60.0);
        assert!(text[1].starts_with("The output to screen 1 stopped sending its refresh signal at") && text[1].contains("had not come back"), "{text:#?}");
        assert_eq!(text.iter().filter(|l| l.starts_with(STALLED)).count(), 1, "{text:#?}");
        // The second one: that screen had been quiet for four seconds already,
        // and it all went on after a while.
        let list = [
            s("dwm.exe", "SCHEDULE_PRESENT Start", every(0.01, &|t| !(24.005..=40.0).contains(&t))),
            s("dwm.exe", "SCHEDULE_PRESENT Stop", every(0.01, &|t| !(23.995..=40.0).contains(&t))),
            s("Graphics driver, screen 0", "VSyncDPCMultiPlane", every(0.006, &|t| !(20.0..=40.0).contains(&t))),
            s("Graphics driver, screen 0", "MMIOFlipMultiPlaneOverlay", every(0.012, &|t| t < 19.9 || (23.99..24.01).contains(&t) || t > 40.01)),
            s("Graphics driver, screen 1", "VSyncDPCMultiPlane", every(0.007, &|t| !(23.0..=40.0).contains(&t))),
            s("Graphics driver, screen 1", "MMIOFlipMultiPlaneOverlay", every(0.013, &|t| !(22.0..=40.01).contains(&t))),
        ];
        let text = describe(&list, Local::now(), 60.0);
        assert!(text[1].starts_with("The output to screen 0 stopped sending its refresh signal at") && text[1].contains("came back at"), "{text:#?}");
        assert_eq!(text.iter().filter(|l| l.starts_with(STALLED)).count(), 1, "{text:#?}");
        assert!(describe(&[], Local::now(), 60.0)[1].starts_with("Nothing came from dwm.exe"));
    }

    #[test]
    fn the_missing_part_is_named() {
        let clock = |t: f64| format!("{t:.1}");
        let stall = Stall { who: "Graphics driver, screen 0".into(), from: 20.0, asked: 24.0, to: Some(40.0) };
        let w = |time, on| Switch { time, on, by: "dwm.exe".into() };
        let raw: Vec<f64> = (0..1000).map(|n| 10.0 + n as f64 * 0.01).chain([40.0]).collect();
        let say = |s: &[Switch], raw: &[f64]| cause(&stall, 60.0, s, !s.is_empty(), raw, &clock);
        assert!(say(&[w(5.0, true), w(20.1, false), w(39.99, true)], &raw).contains("points to Windows, not"));
        assert!(say(&[w(5.0, true), w(20.1, false), w(39.99, true)], &raw).contains("turned the signal on at 40.0"));
        assert!(say(&[w(20.1, false), w(24.0, true)], &raw).contains("on at 24.0 (by dwm.exe), but none came. That points to the graphics driver"));
        assert!(say(&[w(5.0, true)], &raw).contains("left the refresh signal of this screen on since 5.0"));
        assert!(say(&[w(5.0, true)], &[]).contains("stays open"));
        assert!(say(&[], &raw).contains("stays open who"));
        assert!(cause(&stall, 60.0, &[], true, &raw, &clock).contains("gave no order to turn"));
        assert!(cause(&stall, 60.0, &[], true, &[], &clock).contains("stays open who"));
        let through: Vec<f64> = (0..3000).map(|n| 10.0 + n as f64 * 0.01).collect();
        assert!(say(&[w(5.0, true)], &through).contains("did not act on them"));
    }
}
