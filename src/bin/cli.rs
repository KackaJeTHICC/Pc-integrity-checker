//! Command line version, for scripts and for machines without a screen.

use pcic::model::{Options, Status};
use pcic::engine::{Places, Run};
use pcic::{ai, checks, eta, journal, report, resume, util};
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "PC Integrity Checker, command line version

  pcic-cli [--quick | --deep] [options]

  --list             List all checks and their ids
  --only a,b,c       Run only these checks
  --skip a,b,c       Leave these out
  --set name=value   Change one setting, for example --set ram_passes=2
  --settings         Show the settings of the chosen mode
  --resume           Go on with the newest unfinished run, with its own settings
  --html FILE        Save the report as a web page
  --json FILE        Save the report as JSON
  --ai FILE          Save the report as text for an AI assistant

Run as administrator, or the drive tests can't work.
Exit code: 0 clean, 1 warnings or missing answers, 2 failures, 3 bad usage.";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::from(3)
        }
    }
}

fn run() -> anyhow::Result<ExitCode> {
    let mut opts = Options::quick();
    let mut list = checks::all();
    let (mut page, mut data, mut text) = (None, None, None);
    let mut changes: Vec<(String, String)> = vec![];
    let mut show = false;
    let mut go_on = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| anyhow::anyhow!("{arg} needs a value"));
        match arg.as_str() {
            "--quick" => opts = Options::quick(),
            "--deep" => opts = Options::deep(),
            "--list" => {
                for c in &list {
                    println!("{:<16} {:<28} {}", c.id(), c.name(), c.about());
                }
                return Ok(ExitCode::SUCCESS);
            }
            "--only" | "--skip" => {
                let text = value()?;
                let ids: Vec<&str> = text.split(',').map(str::trim).collect();
                if let Some(bad) = ids.iter().find(|i| !checks::all().iter().any(|c| c.id() == **i)) {
                    anyhow::bail!("No check is called \"{bad}\". Use --list to see them.");
                }
                list.retain(|c| ids.contains(&c.id()) == (arg == "--only"));
            }
            "--set" => {
                let text = value()?;
                let (k, v) = text.split_once('=').ok_or_else(|| anyhow::anyhow!("Write it as name=value"))?;
                changes.push((k.into(), v.into()));
            }
            "--settings" => show = true,
            "--html" => page = Some(value()?),
            "--json" => data = Some(value()?),
            "--ai" => text = Some(value()?),
            "--resume" => go_on = true,
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            _ => anyhow::bail!("Unknown option {arg}\n\n{HELP}"),
        }
    }
    let mut value = serde_json::to_value(&opts)?;
    for (k, v) in changes {
        let slot = value.get_mut(&k).ok_or_else(|| anyhow::anyhow!("No setting is called \"{k}\". Use --settings to see them."))?;
        *slot = serde_json::from_str(&v).unwrap_or(serde_json::Value::String(v));
    }
    let opts: Options = serde_json::from_value(value)?;
    if show {
        println!("{}", serde_json::to_string_pretty(&opts)?);
        return Ok(ExitCode::SUCCESS);
    }

    match journal::leftover(&journal::path(), &resume::dir()) {
        journal::Leftover::Nothing => {}
        journal::Leftover::StillRunning => anyhow::bail!("Another copy is already testing this PC."),
        journal::Leftover::Interrupted(r, _) => {
            if let Some(f) = r.results.last().and_then(|c| c.findings.first()) {
                println!("From the last run: {}. {}\n", f.title, f.detail);
            }
            report::save(&r, &report::archive_dir())?;
        }
    }

    let mut waiting = resume::list(&resume::dir());
    let mut run = if go_on {
        anyhow::ensure!(!waiting.is_empty(), "There is no unfinished run.");
        let u = waiting.remove(0);
        println!("Going on with the {} check from {}: {}\n", u.plan.opts.mode.to_lowercase(), u.report.started.format("%Y-%m-%d %H:%M"), u.summary());
        Run::resume(u, Places::standard())
    } else {
        if let Some(u) = waiting.first() {
            println!("An unfinished run from {} is waiting. Use --resume to go on with it.\n", u.report.started.format("%Y-%m-%d %H:%M"));
        }
        Run::start(list, opts, Places::standard())
    };
    let mut shown = run.ctx.live().results.len();
    let mut last = String::new();
    loop {
        let done = run.finished();
        let live = run.ctx.live();
        for r in &live.results[shown..] {
            println!("[{}] {} ({})", r.status.label(), r.name, util::duration(r.seconds));
            if let Some(c) = r.coverage.as_ref().filter(|c| !c.is_empty()) {
                println!("    Tested: {c}");
            }
            for f in &r.findings {
                println!("    {}: {}", f.status.label(), f.title);
                for line in f.detail.lines() {
                    println!("        {line}");
                }
            }
            for (k, v) in &r.facts {
                println!("    {k}: {v}");
            }
        }
        shown = live.results.len();
        if done {
            break;
        }
        let now = format!("{} {:.0}%", live.names.get(live.index).cloned().unwrap_or_default(), (live.fraction * 10.0).floor() * 10.0);
        if now != last {
            let left = live.left().map_or(String::new(), |l| format!(" [{} left in all]", eta::roughly(l)));
            eprintln!("... {now}{left} {}", live.message);
            last = now;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let r = run.take_report().ok_or_else(|| anyhow::anyhow!("The run ended without a report"))?;
    println!("\n{}", report::headline(&r));
    if let Some(p) = page {
        std::fs::write(p, report::html(&r))?;
    }
    if let Some(p) = data {
        std::fs::write(p, report::json(&r))?;
    }
    if let Some(p) = text {
        std::fs::write(p, ai::text(&r))?;
    }
    if let Some(e) = run.ctx.live().save_error {
        eprintln!("Could not keep a copy of the report: {e}");
    }
    Ok(match r.worst() {
        Status::Fail => ExitCode::from(2),
        Status::Warn | Status::Unknown => ExitCode::from(1),
        _ => ExitCode::SUCCESS,
    })
}
