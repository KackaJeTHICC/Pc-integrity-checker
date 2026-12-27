//! Writes results as a single HTML page or as JSON.

use crate::model::*;
use crate::platform;
use crate::util::duration;
use std::fmt::Write;
use std::io;
use std::path::{Path, PathBuf};

pub fn json(r: &RunReport) -> String {
    serde_json::to_string_pretty(r).unwrap_or_default()
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// One line that sums up a run.
pub fn headline(r: &RunReport) -> String {
    let (fail, warn, unknown) = (r.count(Status::Fail), r.count(Status::Warn), r.count(Status::Unknown));
    let mut parts = vec![];
    if fail > 0 {
        parts.push(format!("{fail} failed"));
    }
    if warn > 0 {
        parts.push(format!("{warn} with warnings"));
    }
    if unknown > 0 {
        parts.push(format!("{unknown} without an answer"));
    }
    if parts.is_empty() {
        format!("All {} checks came back clean", r.results.len())
    } else {
        format!("Of {} checks: {}", r.results.len(), parts.join(", "))
    }
}

const STYLE: &str = "
:root{--bg:#f6f7f9;--card:#fff;--ink:#1c2128;--dim:#5d6673;--line:#dfe3e8;--pass:#1a7f4b;--info:#2f6fbf;--unknown:#6b7280;--warn:#a15c00;--fail:#c0262d}
@media(prefers-color-scheme:dark){:root{--bg:#14171b;--card:#1d2126;--ink:#e6e9ed;--dim:#9aa4b1;--line:#2e343b;--pass:#4cc38a;--info:#6fa8f0;--unknown:#9aa4b1;--warn:#f0a83c;--fail:#ff6b6b}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--ink);font:15px/1.5 system-ui,'Segoe UI',sans-serif}
main{max-width:860px;margin:0 auto;padding:32px 20px 64px}h1{font-size:24px;margin:0 0 4px}h2{font-size:16px;margin:32px 0 8px}
.sub,.about{color:var(--dim)}details{background:var(--card);border:1px solid var(--line);border-radius:8px;margin:8px 0}
summary{cursor:pointer;padding:10px 14px;display:flex;gap:12px;align-items:baseline}summary .n{font-weight:600;flex:1}
.tag{font-weight:600;min-width:86px}.pass{color:var(--pass)}.info{color:var(--info)}.unknown,.skipped{color:var(--unknown)}.warn{color:var(--warn)}.fail{color:var(--fail)}
.body{padding:0 14px 12px}.f{border-top:1px solid var(--line);padding:10px 0}.f p{margin:4px 0;white-space:pre-wrap;overflow-wrap:anywhere}
table{border-collapse:collapse;width:100%;border-top:1px solid var(--line)}td{padding:4px 12px 4px 0;vertical-align:top;overflow-wrap:anywhere}td:first-child{color:var(--dim);width:38%}";

pub fn html(r: &RunReport) -> String {
    let mut h = String::new();
    let when = r.started.format("%Y-%m-%d %H:%M");
    let took = r.finished.map_or(0.0, |f| (f - r.started).num_seconds() as f64 - r.paused_seconds);
    let _ = write!(
        h,
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>PC check {when}</title><style>{STYLE}</style><main><h1>{}</h1><p class=\"sub\">{} check on {when}, {}{}. PC Integrity Checker {}.</p>",
        escape(&headline(r)),
        escape(&r.mode),
        duration(took),
        match (r.cancelled, r.resumed) {
            (true, _) => ", stopped early",
            (_, 0) => "",
            _ => " of testing, with breaks",
        },
        escape(&r.app_version),
    );
    for category in Category::ALL {
        let list: Vec<_> = r.results.iter().filter(|c| c.category == category).collect();
        if list.is_empty() {
            continue;
        }
        let _ = write!(h, "<h2>{}</h2>", category.label());
        for c in list {
            let open = if c.status >= Status::Warn { " open" } else { "" };
            let _ = write!(
                h,
                "<details{open}><summary><span class=\"tag {}\">{}</span><span class=\"n\">{}</span><span class=\"sub\">{}</span></summary><div class=\"body\">",
                class(c.status),
                c.status.label(),
                escape(&c.name),
                duration(c.seconds)
            );
            if let Some(cover) = c.coverage.as_ref().filter(|s| !s.is_empty()) {
                let _ = write!(h, "<p class=\"about\">Tested: {}</p>", escape(cover));
            }
            for f in &c.findings {
                let _ = write!(h, "<div class=\"f\"><strong class=\"{}\">{}</strong>", class(f.status), escape(&f.title));
                if !f.detail.is_empty() {
                    let _ = write!(h, "<p>{}</p>", escape(&f.detail));
                }
                if let Some(a) = &f.advice {
                    let _ = write!(h, "<p><strong>What to do:</strong> {}</p>", escape(a));
                }
                h += "</div>";
            }
            if !c.facts.is_empty() {
                h += "<table>";
                for (k, v) in &c.facts {
                    let _ = write!(h, "<tr><td>{}</td><td>{}</td></tr>", escape(k), escape(v));
                }
                h += "</table>";
            }
            h += "</div></details>";
        }
    }
    h += "<h2>What this can't tell you</h2><ul class=\"about\">";
    for l in LIMITS {
        let _ = write!(h, "<li>{}</li>", escape(l));
    }
    h += "</ul></main></html>";
    h
}

fn class(s: Status) -> &'static str {
    match s {
        Status::Skipped => "skipped",
        Status::Pass => "pass",
        Status::Info => "info",
        Status::Unknown => "unknown",
        Status::Warn => "warn",
        Status::Fail => "fail",
    }
}

/// Things no program can check from inside a running system.
pub const LIMITS: [&str; 7] = [
    "RAM in use by the system and open programs can't be tested. Use the restart test on the Tools page for full coverage.",
    "The power supply can only be judged by whether the PC survives full load. Measuring its voltages takes a multimeter.",
    "Processor temperature and fan speeds need a kernel driver, which this app does not install. It measures slowdown from heat instead.",
    "PCIe cards other than graphics cards are checked for link, driver and logged errors. There is no general way to test what they do.",
    "BIOS updates have no common lookup. The app shows the version and age, and you compare it with the maker's site.",
    "Driver lookup covers Windows Update and current NVIDIA cards. AMD, Intel and others offer no public lookup.",
    "A pass means no error showed up in the time given. Faults that come and go need long or repeated runs.",
];

/// Saves every format and returns the path of the HTML page.
pub fn save(r: &RunReport, dir: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let name = format!("pc-check-{}", r.started.format("%Y-%m-%d-%H%M%S"));
    std::fs::write(dir.join(format!("{name}.json")), json(r))?;
    std::fs::write(dir.join(format!("{name}-for-ai.md")), crate::ai::text(r))?;
    let page = dir.join(format!("{name}.html"));
    std::fs::write(&page, html(r))?;
    Ok(page)
}

pub fn archive_dir() -> PathBuf {
    platform::data_dir().join("reports")
}

/// The newest saved report.
pub fn latest() -> Option<RunReport> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(archive_dir()).ok()?.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    files.sort();
    files.iter().rev().find_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> RunReport {
        RunReport {
            results: vec![CheckResult {
                id: "x".into(),
                name: "Drive <b>".into(),
                category: Category::Storage,
                status: Status::Fail,
                seconds: 3.0,
                coverage: None,
                findings: vec![Finding { status: Status::Fail, title: "<script>alert(1)</script>".into(), detail: "a & b".into(), advice: Some("replace".into()) }],
                facts: vec![("k".into(), "v".into())],
            }],
            ..RunReport::new("Quick")
        }
    }

    #[test]
    fn names_from_hardware_cannot_inject_html() {
        let h = html(&report());
        assert!(!h.contains("<script>"));
        assert!(h.contains("&lt;script&gt;") && h.contains("a &amp; b"));
    }

    #[test]
    fn json_round_trip_and_headline() {
        let r = report();
        let back: RunReport = serde_json::from_str(&json(&r)).unwrap();
        assert_eq!(back.results[0].findings, r.results[0].findings);
        assert_eq!(headline(&r), "Of 1 checks: 1 failed");
    }
}
