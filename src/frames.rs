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
    let steps = starts.iter().map(|s| {
        let stop = stops.get(stops.partition_point(|e| e < s));
        (stop.unwrap_or(&length) - s, *s, stop.is_some())
    });
    steps.max_by(|a, b| a.0.total_cmp(&b.0)).filter(|s| s.0 >= PAUSE)
}

/// Start of the sentence that names a screen, for counting it over incidents.
pub const STALLED: &str = "The output to ";

/// Screens whose refresh signal stopped while a new picture waited for them,
/// just as dwm.exe got stuck. A signal that stops with nothing to show is
/// normal, because Windows turns it off then.
fn stalled(streams: &[Stream], jams: &[(f64, f64)], length: f64) -> Vec<(String, f64, Option<f64>)> {
    let mut out: Vec<(String, f64, Option<f64>)> = vec![];
    for sync in streams.iter().filter(|s| s.who.starts_with(DRIVER) && s.what.contains("VSync")) {
        let ends = sync.times.iter().skip(1).copied().map(Some).chain([None]);
        for (from, to) in sync.times.iter().copied().zip(ends) {
            if to.unwrap_or(length) - from < PAUSE {
                continue;
            }
            let end = to.unwrap_or(length);
            // The signal may have been off for a while, as it is when nothing
            // changes. What matters is the picture that did not wake it.
            let held = jams.iter().filter(|j| (from - 0.5..end).contains(&j.0) && j.0 + j.1 > end - 1.0).any(|j| {
                let asked = from - 0.02..(j.0 + 1.0).min(end - 0.5);
                streams.iter().filter(|f| f.who == sync.who && f.what.contains("Flip")).any(|f| f.times.iter().any(|t| asked.contains(t)))
            });
            if held && !out.iter().any(|o| o.0 == sync.who) {
                out.push((sync.who.clone(), from, to));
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
    let mut jams = vec![];
    let mut steps = vec![];
    // The best hint there is: the very step the desktop hung in.
    for s in streams.iter().filter(|s| s.who.eq_ignore_ascii_case("dwm.exe")) {
        let Some(step) = s.what.strip_suffix(" Start") else { continue };
        let ends = streams.iter().find(|e| e.who == s.who && e.what.strip_suffix(" Stop") == Some(step));
        // Work for the card is finished elsewhere.
        if let (Some(e), Some((time, from, ended))) = (ends, ends.and_then(|e| stuck(&s.times, &e.times, length)))
            && !e.times.is_empty()
            && step.starts_with("SCHEDULE_")
        {
            let end = if ended { format!("took {time:.1} s") } else { format!("had not finished {time:.1} s later") };
            jams.push((from, time));
            steps.push(format!("dwm.exe got stuck inside the step {step}, which began at {} and {end}", clock(from)));
        }
    }
    for (who, from, to) in stalled(streams, &jams, length) {
        let end = to.map_or("had not come back by the end of the recording".into(), |t| format!("came back at {}", clock(t)));
        out.push(format!("{STALLED}{} stopped refreshing at {} while a new picture waited for it, and {end}. dwm.exe waited for it, so every screen stood still. Look at the graphics driver, that output of the card, its cable and that monitor", who.trim_start_matches(DRIVER).trim_start_matches(", "), clock(from)));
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
        assert!(text[1].starts_with("The output to screen 1 stopped refreshing at") && text[1].contains("had not come back"), "{text:#?}");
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
        assert!(text[1].starts_with("The output to screen 0 stopped refreshing at") && text[1].contains("came back at"), "{text:#?}");
        assert_eq!(text.iter().filter(|l| l.starts_with(STALLED)).count(), 1, "{text:#?}");
        assert!(describe(&[], Local::now(), 60.0)[1].starts_with("Nothing came from dwm.exe"));
    }
}
