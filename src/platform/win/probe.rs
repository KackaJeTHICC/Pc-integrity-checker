//! Questions to the graphics card while the picture stands still. The driver may
//! never answer, so each question gets its own thread and a time limit.

use super::trace::{Screen, list};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use windows::Wdk::Graphics::Direct3D::*;

fn within<T: Send + 'static>(limit: Duration, ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(ask()));
    rx.recv_timeout(limit).ok()
}

/// Opens the card of a screen for one question.
fn with_card<T>(s: &Screen, ask: impl FnOnce(u32) -> Result<T, String>) -> Result<T, String> {
    unsafe {
        let mut open = D3DKMT_OPENADAPTERFROMLUID { AdapterLuid: s.card, ..Default::default() };
        let r = D3DKMTOpenAdapterFromLuid(&mut open);
        if r.is_err() {
            return Err(format!("the card could not be opened, {:#010x}", r.0));
        }
        let answer = ask(open.hAdapter);
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: open.hAdapter });
        answer
    }
}

/// The picture lines an output sends, looked at for about 60 ms.
fn lines(s: &Screen) -> Result<BTreeSet<u32>, String> {
    with_card(s, |card| {
        let mut seen = BTreeSet::new();
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(60) {
            let mut q = D3DKMT_GETSCANLINE { hAdapter: card, VidPnSourceId: s.source, ..Default::default() };
            let r = unsafe { D3DKMTGetScanLine(&mut q) };
            if r.is_err() {
                return Err(format!("Windows refused with {:#010x}", r.0));
            }
            seen.insert(q.ScanLine);
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(seen)
    })
}

/// Does each output still send a picture to its monitor?
pub fn outputs() -> Vec<String> {
    list()
        .into_iter()
        .map(|s| {
            let name = s.label();
            match within(Duration::from_secs(3), move || lines(&s)) {
                None => format!("{name}: the driver did not answer within 3 s where the output is"),
                Some(Err(e)) => format!("{name}: could not ask where the output is: {e}"),
                Some(Ok(l)) if l.len() > 2 => format!("{name}: the output is running, its picture line keeps moving"),
                Some(Ok(l)) => format!("{name}: the output stands still at picture line {l:?}"),
            }
        })
        .collect()
}

/// Asks each output for its next refresh signal, as games do all the time. That
/// makes Windows turn the signal on, so it can also end the freeze.
pub fn wake() -> Vec<String> {
    list()
        .into_iter()
        .map(|s| {
            let name = s.label();
            let begin = Instant::now();
            let answer = within(Duration::from_secs(2), move || {
                with_card(&s, |card| {
                    let r = unsafe { D3DKMTWaitForVerticalBlankEvent(&D3DKMT_WAITFORVERTICALBLANKEVENT { hAdapter: card, hDevice: 0, VidPnSourceId: s.source }) };
                    if r.0 == 0 { Ok(()) } else { Err(format!("Windows answered {:#010x}", r.0)) }
                })
            });
            match answer {
                None => format!("{name}: asked for a refresh signal, none came within 2 s"),
                Some(Err(e)) => format!("{name}: asked for a refresh signal: {e}"),
                Some(Ok(())) => format!("{name}: asked for a refresh signal, it came after {:.0} ms", begin.elapsed().as_secs_f64() * 1000.0),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn asking_never_hangs() {
        super::super::trace::learn_screens();
        for l in super::outputs().into_iter().chain(super::wake()) {
            println!("{l}");
        }
    }
}
