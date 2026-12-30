//! The window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{self, Align, Button, Color32, CornerRadius, Frame, Key, Layout, Margin, ProgressBar, RichText, Sense, Stroke, Ui, vec2};
use pcic::engine::{Check, Places, Run, Tile};
use pcic::eta::{Machine, Times};
use pcic::model::*;
use pcic::platform::{self, Drive};
use pcic::resume::{self, Unfinished};
use pcic::{ai, checks, eta, journal, monitor, report, util};
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

fn main() -> eframe::Result {
    // The same program is the background monitor.
    let done = match std::env::args().nth(1).as_deref() {
        Some("--monitor") => {
            let limit = std::env::args().nth(2).and_then(|s| s.parse().ok()).map(Duration::from_secs);
            Some(monitor::run(&monitor::dir(), limit))
        }
        Some("--monitor-on") => Some(platform::monitor_install()),
        Some("--monitor-off") => Some(platform::monitor_remove()),
        _ => None,
    };
    if let Some(r) = done {
        std::process::exit(r.is_err() as i32);
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PC Integrity Checker")
            .with_icon(egui::IconData { rgba: include_bytes!("../../assets/icon-64.rgba").to_vec(), width: 64, height: 64 })
            .with_inner_size([1080.0, 760.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native("pc-integrity-checker", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Check,
    Results,
    Monitor,
    Tools,
    Limits,
}

struct App {
    page: Page,
    checks: Vec<Arc<dyn Check>>,
    chosen: HashSet<&'static str>,
    opts: Options,
    drives: Vec<Drive>,
    /// For guessing how long a run takes.
    machine: Machine,
    admin: bool,
    run: Option<Run>,
    report: Option<RunReport>,
    /// Runs that can go on, newest first.
    unfinished: Vec<Unfinished>,
    /// The text for AI was just copied.
    copied: bool,
    watching: Watching,
    notice: Option<String>,
    tool_notice: Option<String>,
    blocked: bool,
    on_battery: bool,
    /// When the journal was last looked at, in window time.
    looked: f64,
    closing: bool,
    screen_test: Option<usize>,
    keys: BTreeSet<Key>,
    typing: bool,
    shown_check: Option<&'static str>,
}

/// Installed, running, records, and their files and bytes.
type Seen = (bool, bool, monitor::History, (usize, u64));

/// State of the monitor page.
#[derive(Default)]
struct Watching {
    installed: bool,
    alive: bool,
    history: monitor::History,
    looked: Option<Instant>,
    /// Reads the state and the records, away from the window.
    reader: Option<std::thread::JoinHandle<Seen>>,
    copied: bool,
    error: Option<String>,
    /// The test at a freeze, and its steps as text.
    trial: Option<(monitor::Trial, String)>,
    /// Turning it on or off takes seconds, so that runs on the side.
    job: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    /// Files and bytes of the recordings.
    size: (usize, u64),
    /// Asked to delete them, not confirmed yet.
    sure: bool,
}

impl Watching {
    fn refresh(&mut self) {
        if self.job.as_ref().is_some_and(|j| j.is_finished())
            && let Some(j) = self.job.take()
        {
            self.error = j.join().unwrap_or_else(|_| Err(anyhow::anyhow!("It crashed inside the app."))).err().map(|e| format!("{e:#}"));
            self.looked = None;
        }
        if self.job.is_none() && self.looked.is_none_or(|l| l.elapsed() > Duration::from_secs(10)) {
            self.looked = Some(Instant::now());
            self.reader = Some(std::thread::spawn(|| (platform::monitor_installed(), monitor::alive(&monitor::dir()), monitor::load(&monitor::dir(), 30), monitor::logs_size(&monitor::dir()))));
        }
        if self.reader.as_ref().is_some_and(|r| r.is_finished())
            && let Some(Ok(r)) = self.reader.take().map(|r| r.join())
        {
            (self.installed, self.alive, self.history, self.size) = r;
        }
    }

    /// The button that deletes all recordings.
    fn delete_row(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let size = format!("{} ({})", util::plural(self.size.0, "file", "files"), util::bytes(self.size.1));
            if self.job.is_some() {
                ui.label("Working...");
            } else if !self.sure {
                if ui.add_enabled(self.size.0 > 0, Button::new("Delete all logs")).clicked() {
                    self.sure = true;
                }
                dim(ui, if self.size.0 > 0 { format!("Everything the monitor recorded: {size}") } else { "The monitor has no logs".into() });
            } else {
                ui.label(format!("Delete {size}, with the recordings of every freeze so far? This can't be undone."));
                if ui.button("Delete").clicked() {
                    self.sure = false;
                    self.error = None;
                    self.job = Some(std::thread::spawn(platform::delete_logs));
                }
                if ui.button("Keep").clicked() {
                    self.sure = false;
                }
            }
        });
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).color(color(ui, Status::Fail)));
        }
    }
}

/// Puts text into the clipboard of the system.
fn copy(text: String) -> Result<(), arboard::Error> {
    // On Linux the text only stays as long as this lives.
    static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);
    let mut c = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if c.is_none() {
        *c = Some(arboard::Clipboard::new()?);
    }
    c.as_mut().map_or(Ok(()), |c| c.set_text(text))
}

/// Other programs get the text, not only this one.
#[cfg(windows)]
#[test]
fn copied_text_reaches_other_programs() {
    copy("PCIC test, ä".into()).unwrap();
    let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", "(Get-Clipboard) -eq ('PCIC test, ' + [char]0xE4)"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("True"), "{out:?}");
}

fn sentence(text: &str) -> String {
    text[..1].to_uppercase() + &text[1..]
}

fn color(ui: &Ui, s: Status) -> Color32 {
    let dark = ui.visuals().dark_mode;
    let pick = |d: u32, l: u32| {
        let v = if dark { d } else { l };
        Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
    };
    match s {
        Status::Pass => pick(0x4CC38A, 0x1A7F4B),
        Status::Info => pick(0x6FA8F0, 0x2F6FBF),
        Status::Warn => pick(0xF0A83C, 0xA15C00),
        Status::Fail => pick(0xFF6B6B, 0xC0262D),
        Status::Unknown | Status::Skipped => pick(0x9AA4B1, 0x6B7280),
    }
}

fn style(ctx: &egui::Context) {
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.style_mut_of(theme, |s| {
            use egui::{FontFamily::Proportional, FontId, TextStyle::*};
            s.text_styles.insert(Heading, FontId::new(24.0, Proportional));
            s.text_styles.insert(Body, FontId::new(15.0, Proportional));
            s.text_styles.insert(Button, FontId::new(15.0, Proportional));
            s.text_styles.insert(Small, FontId::new(13.0, Proportional));
            s.spacing.item_spacing = vec2(8.0, 6.0);
            s.spacing.button_padding = vec2(12.0, 6.0);
            s.spacing.interact_size.y = 26.0;
            let v = &mut s.visuals;
            let (back, card, line) = if theme == egui::Theme::Dark {
                (Color32::from_rgb(20, 23, 27), Color32::from_rgb(29, 33, 38), Color32::from_rgb(46, 52, 59))
            } else {
                (Color32::from_rgb(246, 247, 249), Color32::WHITE, Color32::from_rgb(223, 227, 232))
            };
            let (text, weak) = if theme == egui::Theme::Dark {
                (Color32::from_rgb(230, 233, 237), Color32::from_rgb(154, 164, 177))
            } else {
                (Color32::from_rgb(28, 33, 40), Color32::from_rgb(93, 102, 115))
            };
            v.widgets.noninteractive.fg_stroke.color = text;
            v.weak_text_color = Some(weak);
            v.panel_fill = back;
            v.faint_bg_color = card;
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, line);
            v.selection.bg_fill = Color32::from_rgb(47, 111, 191);
            v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
            for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] {
                w.corner_radius = CornerRadius::same(6);
            }
        });
    }
}

fn card<R>(ui: &mut Ui, body: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(8)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui)
        })
        .inner
}

fn dim(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).weak());
}

fn primary(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    let b = Button::new(RichText::new(text).color(Color32::WHITE).strong()).fill(Color32::from_rgb(47, 111, 191)).min_size(vec2(150.0, 38.0));
    ui.add_enabled(enabled, b).clicked()
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        style(ctx);
        let checks = checks::all();
        let mut app = App {
            page: Page::Check,
            chosen: checks.iter().map(|c| c.id()).collect(),
            checks,
            opts: Options::quick(),
            drives: platform::drives(),
            machine: Machine::read(Times::load(&eta::path())),
            admin: platform::is_admin(),
            run: None,
            report: report::latest(),
            unfinished: vec![],
            copied: false,
            watching: Watching::default(),
            notice: None,
            tool_notice: None,
            blocked: false,
            on_battery: platform::on_battery(),
            looked: 0.0,
            closing: false,
            screen_test: None,
            keys: BTreeSet::new(),
            typing: false,
            shown_check: None,
        };
        app.look_back();
        // A new version of the app brings its new monitor along.
        if app.admin && platform::monitor_installed() && platform::monitor_outdated() {
            app.watching.job = Some(std::thread::spawn(platform::monitor_install));
        }
        app
    }

    /// Picks up a run that a crash cut short.
    fn look_back(&mut self) {
        self.blocked = false;
        match journal::leftover(&journal::path(), &resume::dir()) {
            journal::Leftover::Nothing => {}
            journal::Leftover::StillRunning => self.blocked = true,
            journal::Leftover::Interrupted(r, verdict) => {
                self.notice = r.results.last().and_then(|c| c.findings.first()).map(|f| format!("{}. See Results.", f.title));
                let _ = report::save(&r, &report::archive_dir());
                if verdict != journal::Verdict::AppEnded {
                    self.page = Page::Results;
                }
                self.report = Some(*r);
            }
        }
        self.unfinished = resume::list(&resume::dir());
    }

    fn start(&mut self) {
        let list = self.checks.iter().filter(|c| self.chosen.contains(c.id())).cloned().collect();
        self.notice = None;
        self.run = Some(Run::start(list, self.opts.clone(), Places::standard()));
    }

    fn go_on(&mut self, from: Unfinished) {
        self.notice = None;
        self.page = Page::Check;
        self.run = Some(Run::resume(from, Places::standard()));
    }

    /// Offers to go on with runs that were closed, stopped or cut short.
    fn unfinished_runs(&mut self, ui: &mut Ui) {
        let mut go = None;
        let mut drop = None;
        for u in &self.unfinished {
            card(ui, |ui| {
                ui.strong(format!("Unfinished {} check from {}", u.plan.opts.mode.to_lowercase(), u.report.started.format("%Y-%m-%d %H:%M")));
                dim(ui, u.summary());
                let crashed = u.crashed_in.as_ref().and_then(|id| self.checks.iter().find(|c| c.id() == id));
                if let Some(c) = crashed {
                    ui.label(format!("It ended abruptly during \"{}\". Going on runs that check again, so the same may happen.", c.name()));
                }
                ui.horizontal(|ui| {
                    if primary(ui, "Continue", !self.blocked) {
                        go = Some(u.clone());
                    }
                    if let Some(c) = crashed.filter(|_| u.plan.left.len() > 1)
                        && ui.add_enabled(!self.blocked, Button::new(format!("Continue without \"{}\"", c.name()))).clicked()
                    {
                        go = Some(u.clone().without(c.id()));
                    }
                    if ui.button("Discard").on_hover_text("The results so far stay in Earlier reports on the Tools page.").clicked() {
                        drop = Some(u.report.started);
                    }
                });
            });
            ui.add_space(6.0);
        }
        if let Some(started) = drop {
            resume::remove(&resume::dir(), started);
            self.unfinished.retain(|u| u.report.started != started);
        }
        if let Some(u) = go {
            self.go_on(u);
        }
    }

    /// A rough guess in seconds, for the start button.
    fn estimate(&self) -> f64 {
        self.chosen.iter().map(|id| self.machine.expect(id, &self.opts)).sum()
    }

    fn check_page(&mut self, ui: &mut Ui) {
        ui.heading("Check this PC");
        ui.add_space(6.0);
        if !self.admin {
            warn_box(ui, "Not running as administrator. Drive tests, health data and some Windows checks will give no answer.");
        }
        if self.on_battery {
            warn_box(ui, "Running on battery. Plug in the charger first, or the PC may slow down or shut off in the middle of a test.");
        }
        if self.blocked {
            warn_box(ui, "Another copy of this app is running a test, or was closed seconds ago. This clears by itself once that copy is gone.");
        }
        if let Some(n) = &self.notice {
            warn_box(ui, n);
        }
        self.unfinished_runs(ui);
        ui.columns(2, |c| {
            for (ui, (preset, text)) in c.iter_mut().zip([
                (Options::quick(), "A first look. Short load tests and a sample of each drive."),
                (Options::deep(), "Reads every sector of every drive, tests RAM in several passes and keeps the PC under full load. Let it run overnight."),
            ]) {
                let active = self.opts.mode == preset.mode;
                card(ui, |ui| {
                    if ui.radio(active, RichText::new(&preset.mode).size(18.0).strong()).clicked() {
                        self.opts = Options { skip_drives: self.opts.skip_drives.clone(), write_test_gb: self.opts.write_test_gb, ..preset };
                    }
                    ui.set_min_height(74.0);
                    ui.with_layout(Layout::top_down(Align::Min), |ui| dim(ui, text));
                });
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if primary(ui, "Start", !self.blocked && !self.chosen.is_empty()) {
                self.start();
            }
            dim(ui, format!("Takes {}. Save your work and close other programs first, because an unstable PC may crash.", eta::roughly(self.estimate())));
        });
        ui.add_space(12.0);

        card(ui, |ui| {
            ui.strong("Drives");
            dim(ui, "Tests only read from them. Your files are not touched.");
            for d in &self.drives {
                let mut on = !self.opts.skip_drives.contains(&d.path);
                if ui.checkbox(&mut on, d.label()).changed() {
                    if on {
                        self.opts.skip_drives.retain(|p| *p != d.path);
                    } else {
                        self.opts.skip_drives.push(d.path.clone());
                    }
                }
            }
            if self.drives.is_empty() {
                dim(ui, "None found.");
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Write test in free space:");
                ui.add(egui::Slider::new(&mut self.opts.write_test_gb, 0..=500).logarithmic(true).suffix(" GB"));
                dim(ui, if self.opts.write_test_gb == 0 { "off" } else { "per volume, deleted afterwards" });
            });
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.strong("Settings");
            egui::Grid::new("settings").num_columns(4).spacing([18.0, 6.0]).show(ui, |ui| {
                let o = &mut self.opts;
                ui.label("RAM passes");
                ui.add(egui::DragValue::new(&mut o.ram_passes).range(1..=1000));
                ui.label("Free RAM to test");
                ui.add(egui::DragValue::new(&mut o.ram_percent).range(5..=98).suffix(" %"));
                ui.end_row();
                ui.label("CPU, all cores");
                minutes(ui, &mut o.cpu_seconds);
                ui.label("CPU, each core");
                ui.add(egui::DragValue::new(&mut o.cpu_core_seconds).range(1..=3600).suffix(" s"));
                ui.end_row();
                ui.label("Graphics, each test");
                minutes(ui, &mut o.gpu_seconds);
                ui.label("Everything at once");
                minutes(ui, &mut o.combined_seconds);
                ui.end_row();
                ui.label("Drive surface to read");
                ui.add(egui::DragValue::new(&mut o.surface_percent).range(1..=100).suffix(" %"));
                ui.end_row();
            });
            ui.separator();
            self.watching.refresh();
            self.watching.delete_row(ui);
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong(format!("Checks ({} of {})", self.chosen.len(), self.checks.len()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("None").clicked() {
                        self.chosen.clear();
                    }
                    if ui.button("All").clicked() {
                        self.chosen = self.checks.iter().map(|c| c.id()).collect();
                    }
                });
            });
            for category in Category::ALL {
                let list: Vec<_> = self.checks.iter().filter(|c| c.category() == category).cloned().collect();
                if list.is_empty() {
                    continue;
                }
                ui.add_space(8.0);
                ui.label(RichText::new(category.label()).strong().small());
                for c in list {
                    ui.horizontal(|ui| {
                        let mut on = self.chosen.contains(c.id());
                        if ui.checkbox(&mut on, c.name()).changed() {
                            if on {
                                self.chosen.insert(c.id());
                            } else {
                                self.chosen.remove(c.id());
                            }
                        }
                        let open = self.shown_check == Some(c.id());
                        if ui.small_button(if open { "Hide" } else { "What it does" }).clicked() {
                            self.shown_check = (!open).then_some(c.id());
                        }
                    });
                    if self.shown_check == Some(c.id()) {
                        ui.indent(c.id(), |ui| dim(ui, c.about()));
                    }
                }
            }
        });
    }

    fn running_page(&mut self, ui: &mut Ui) {
        let Some(run) = &self.run else { return };
        let live = run.ctx.live();
        let count = live.names.len().max(1);
        let stopping = run.ctx.cancelled();
        ui.horizontal(|ui| {
            ui.heading(live.names.get(live.index).map_or("", |n| n));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(!stopping, Button::new(if stopping { "Stopping..." } else { "Stop" })).clicked() {
                    run.ctx.cancel();
                }
            });
        });
        ui.horizontal(|ui| {
            dim(ui, format!("Check {} of {count}", live.index + 1));
            if let Some(left) = live.left().filter(|_| !stopping) {
                let end = chrono::Local::now() + chrono::Duration::seconds(left as i64);
                let day = if end.date_naive() == chrono::Local::now().date_naive() { "" } else { "%A " };
                ui.label(RichText::new(format!("{} left for the whole run, done around {}", sentence(&eta::roughly(left)), end.format(&format!("{day}%H:%M")))).strong());
            }
        });
        ui.add(ProgressBar::new(live.fraction).desired_height(14.0).text(format!("{:.0}%", live.fraction * 100.0)));
        // The drive maps carry their own text.
        if live.maps.is_empty() {
            ui.label(&live.message);
        }
        ui.add_space(8.0);
        for map in &live.maps {
            card(ui, |ui| {
                ui.strong(&map.title);
                drive_map(ui, &map.tiles);
            });
            ui.add_space(8.0);
        }
        for r in live.results.iter().rev() {
            result(ui, r, false);
        }
    }

    fn results_page(&mut self, ui: &mut Ui) {
        ui.heading("Results");
        let Some(r) = &self.report else {
            ui.add_space(6.0);
            ui.label("No results yet. Start a check first.");
            return;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(report::headline(r)).size(18.0).color(color(ui, r.worst())).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(if self.copied { "Copied, now paste it" } else { "Copy report for AI" }).on_hover_text("Copies everything as text, with instructions. Paste it into an AI assistant so it can fix what was found.").clicked() {
                    match copy(ai::text(r)) {
                        Ok(()) => self.copied = true,
                        Err(e) => self.notice = Some(format!("Could not copy: {e}. 'Save report' writes the same text to a file.")),
                    }
                }
                if ui.button("Save report").on_hover_text("Puts a web page, a data file and the text for AI in your Documents folder.").clicked() {
                    match report::save(r, &platform::documents_dir()) {
                        Ok(p) => platform::open_path(&p),
                        Err(e) => self.notice = Some(format!("Could not save the report: {e}")),
                    }
                }
            });
        });
        dim(ui, format!("{} check, {}{}", r.mode, r.started.format("%Y-%m-%d %H:%M"), if r.cancelled { ", stopped early" } else { "" }));
        if let Some(n) = &self.notice {
            warn_box(ui, n);
        }
        let waiting = self.unfinished.iter().find(|u| u.report.started == r.started).cloned();
        if let Some(u) = waiting {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if primary(ui, "Continue", !self.blocked) {
                    self.go_on(u.clone());
                }
                dim(ui, format!("Not finished: {}.", u.summary()));
            });
        }
        if let Some(n) = &self.notice {
            ui.label(n);
        }
        let Some(r) = &self.report else { return };
        ui.add_space(8.0);
        for category in Category::ALL {
            let mut list: Vec<_> = r.results.iter().filter(|c| c.category == category).collect();
            if list.is_empty() {
                continue;
            }
            list.sort_by_key(|c| std::cmp::Reverse(c.status));
            ui.add_space(8.0);
            ui.strong(category.label());
            for c in list {
                result(ui, c, c.status >= Status::Warn);
            }
        }
    }

    fn monitor_page(&mut self, ui: &mut Ui) {
        ui.heading("Monitor");
        dim(ui, "Watches in the background from sign-in on and records what happens around a freeze, a crash or a failed shutdown.");
        ui.add_space(8.0);
        if !platform::monitor_available() {
            ui.label("Not available on this system yet.");
            return;
        }
        let w = &mut self.watching;
        w.refresh();
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let (text, status) = match (w.job.is_some(), w.installed, w.alive) {
                    (true, ..) => ("Working...", Status::Info),
                    (_, true, true) => ("On and recording", Status::Pass),
                    (_, true, false) => ("On, but not recording. It tries again every minute", Status::Warn),
                    _ => ("Off", Status::Unknown),
                };
                ui.label(RichText::new(text).color(color(ui, status)).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(w.job.is_none(), Button::new(if w.installed { "Turn off" } else { "Turn on" })).clicked() {
                        w.error = None;
                        w.job = Some(std::thread::spawn(if w.installed { platform::monitor_remove } else { platform::monitor_install }));
                    }
                });
            });
            if let Some(e) = &w.error {
                ui.label(RichText::new(e).color(color(ui, Status::Fail)));
            }
            ui.label(format!("Once it is on, you never have to open this app during a freeze. You hear a sound after about 6 seconds, which means it is being recorded. Then do what you always do, such as the power button. No sound? Press {}. The result shows up next to the clock afterwards.", monitor::HOTKEY));
            ui.label("After 7 seconds of a freeze it also asks the card whether each output still runs, saves a snapshot of the Windows kernel, and asks each output for a new refresh signal. That last request is what games do all the time, and it may end the freeze.");
            dim(ui, "The snapshot takes a few gigabytes and can hold private data from memory. The app never sends it anywhere. The last two are kept, and only if 25 GB are free. 'Delete all logs' in the settings removes them.");
            dim(ui, "It puts a copy of this app into the Programs folder and a task into the task scheduler. Turning it off removes both. It records program names, not what you type or see. Records stay on this PC for 30 days.");
        });
        ui.add_space(8.0);
        card(ui, |ui| {
            let (trial, text) = w.trial.get_or_insert_with(|| {
                let t = monitor::Trial::load(&monitor::dir());
                let text = t.steps.join("\n");
                (t, text)
            });
            let mut changed = ui.checkbox(&mut trial.on, RichText::new("Experiment: close programs during a freeze").strong()).changed();
            ui.label("If the desktop stays frozen for 8 seconds and everything is recorded, the monitor closes the programs below one by one, 4 seconds apart, until the picture is back. That can point to a program, but it proves nothing: closing one may only push Windows into recovering. The recording works without this.");
            dim(ui, "Closed programs lose what was not saved. The program in front and Windows itself are never closed.");
            ui.collapsing("Programs it may close, in this order", |ui| {
                changed |= ui.add(egui::TextEdit::multiline(text).desired_width(f32::INFINITY)).changed();
                dim(ui, "One step per line, as in the task manager's details. Join programs that belong together with +.");
            });
            if changed {
                trial.steps = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
                if let Err(e) = trial.save(&monitor::dir()) {
                    w.error = Some(format!("The setting could not be saved: {e}"));
                }
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let h = &w.history;
            ui.strong(format!("{} in the last 30 days", util::plural(h.incidents.len(), "incident", "incidents")));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Open folder").clicked() {
                    let _ = std::fs::create_dir_all(monitor::dir());
                    platform::open_path(&monitor::dir());
                }
                if ui.button(if w.copied { "Copied, now paste it" } else { "Copy for AI" }).clicked() {
                    match copy(h.text()) {
                        Ok(()) => w.copied = true,
                        Err(e) => w.error = Some(format!("Could not copy: {e}")),
                    }
                }
            });
        });
        for s in w.history.suspects() {
            ui.label(RichText::new(s).color(color(ui, Status::Warn)));
        }
        for i in w.history.incidents.iter().take(50) {
            card(ui, |ui| {
                egui::CollapsingHeader::new(RichText::new(format!("{}  {}", i.start.format("%Y-%m-%d %H:%M:%S"), i.title())).strong()).id_salt((i.start, i.kind as u8)).show(ui, |ui| {
                    i.evidence().into_iter().for_each(|e| {
                        ui.label(e);
                    });
                    if !i.notes.is_empty() {
                        ui.add_space(4.0);
                        ui.strong("In the minutes before");
                        i.notes.iter().for_each(|n| dim(ui, format!("{}  {}", n.time.format("%H:%M:%S"), n.text)));
                    }
                });
            });
        }
        if w.history.incidents.is_empty() {
            dim(ui, "Nothing recorded so far.");
        }
    }

    fn tools_page(&mut self, ui: &mut Ui) {
        ui.heading("Tools");
        dim(ui, "Tests that need your eyes, ears or hands, or a restart.");
        ui.add_space(8.0);
        card(ui, |ui| {
            ui.strong("Test all RAM at next restart");
            dim(ui, "Opens the memory test built into Windows. It runs before Windows starts, so it reaches the RAM the normal test can't. Windows asks when to restart. The result shows after you sign in.");
            if ui.button("Open Windows Memory Diagnostic").clicked()
                && let Err(e) = platform::schedule_boot_memory_test()
            {
                self.tool_notice = Some(e.to_string());
            }
            if let Some(n) = &self.tool_notice {
                ui.label(n);
            }
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.strong("Screen");
            dim(ui, "Fills the screen with plain colours. Look for dots that stay dark, bright or the wrong colour, for stains, and for light bleeding in at the edges. Click for the next colour, Esc to stop.");
            if ui.button("Start screen test").clicked() {
                self.screen_test = Some(0);
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            }
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.strong("Speakers");
            dim(ui, "Plays one second on the left, then one second on the right.");
            if ui.button("Play").clicked() && !platform::play_wav(tone()) {
                self.tool_notice = Some("Sound could not be played.".into());
            }
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Keyboard");
                if ui.small_button(if self.typing { "Stop" } else { "Start" }).clicked() {
                    self.typing = !self.typing;
                    self.keys.clear();
                }
            });
            dim(ui, "Start it, then press every key. Each one lights up once it works. Keys Windows handles itself, such as the Windows key, don't show up here.");
            ui.add_space(4.0);
            keyboard(ui, &mut self.keys, self.typing);
        });
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.strong("Earlier reports");
            if ui.button("Open folder").clicked() {
                let dir = report::archive_dir();
                let _ = std::fs::create_dir_all(&dir);
                platform::open_path(&dir);
            }
        });
    }
}

fn limits_page(ui: &mut Ui) {
    ui.heading("What this can't tell you");
    ui.add_space(8.0);
    card(ui, |ui| {
        for l in report::LIMITS {
            ui.label(format!("• {l}"));
            ui.add_space(4.0);
        }
    });
}

fn minutes(ui: &mut Ui, seconds: &mut u64) {
    let mut m = *seconds as f64 / 60.0;
    if ui.add(egui::DragValue::new(&mut m).range(0.5..=1440.0).speed(0.5).max_decimals(1).suffix(" min")).changed() {
        *seconds = (m * 60.0) as u64;
    }
}

fn warn_box(ui: &mut Ui, text: &str) {
    let c = color(ui, Status::Warn);
    Frame::new().stroke(Stroke::new(1.0, c)).corner_radius(8).inner_margin(Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(text).color(c));
    });
    ui.add_space(6.0);
}

fn result(ui: &mut Ui, r: &CheckResult, open: bool) {
    card(ui, |ui| {
        let id = ui.make_persistent_id((&r.id, &r.name, r.seconds.to_bits(), open));
        let state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, open);
        state
            .show_header(ui, |ui| {
                ui.label(RichText::new(r.status.label()).color(color(ui, r.status)).strong());
                ui.strong(&r.name);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| dim(ui, util::duration(r.seconds)));
            })
            .body(|ui| {
                if let Some(c) = r.coverage.as_ref().filter(|c| !c.is_empty()) {
                    dim(ui, format!("Tested: {c}"));
                }
                for f in &r.findings {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&f.title).color(color(ui, f.status)).strong());
                    if !f.detail.is_empty() {
                        ui.label(&f.detail);
                    }
                    if let Some(a) = &f.advice {
                        ui.label(format!("What to do: {a}"));
                    }
                }
                if !r.facts.is_empty() {
                    ui.add_space(6.0);
                    egui::Grid::new((id, "facts")).num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                        for (k, v) in &r.facts {
                            ui.scope(|ui| {
                                ui.set_max_width(260.0);
                                ui.add(egui::Label::new(RichText::new(k).weak()).wrap());
                            });
                            ui.add(egui::Label::new(v).wrap());
                            ui.end_row();
                        }
                    });
                }
            });
    });
}

fn drive_map(ui: &mut Ui, tiles: &[Tile]) {
    let size = 11.0;
    let columns = ((ui.available_width() / size) as usize).max(1);
    let rows = tiles.len().div_ceil(columns);
    let (area, _) = ui.allocate_exact_size(vec2(columns as f32 * size, rows as f32 * size), Sense::hover());
    let (none, good, slow, bad) = (
        ui.visuals().widgets.noninteractive.bg_stroke.color,
        color(ui, Status::Pass),
        color(ui, Status::Warn),
        color(ui, Status::Fail),
    );
    let shade = |t: Tile| match t {
        Tile::Untouched => none,
        Tile::Good => good,
        Tile::Slow => slow,
        Tile::Bad => bad,
    };
    for (i, t) in tiles.iter().enumerate() {
        let at = area.min + vec2((i % columns) as f32 * size, (i / columns) as f32 * size);
        ui.painter().rect_filled(egui::Rect::from_min_size(at, vec2(size - 2.0, size - 2.0)), 2, shade(*t));
    }
    ui.horizontal(|ui| {
        for (t, name) in [(Tile::Good, "Read fine"), (Tile::Slow, "Slow twice"), (Tile::Bad, "Read error"), (Tile::Untouched, "Not read")] {
            let (r, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
            ui.painter().rect_filled(r, 2, shade(t));
            dim(ui, name);
        }
    });
}

fn keyboard(ui: &mut Ui, seen: &mut BTreeSet<Key>, on: bool) {
    use Key::*;
    let rows: [&[Key]; 7] = [
        &[Escape, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12],
        &[Backtick, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9, Num0, Minus, Equals, Backspace],
        &[Tab, Q, W, E, R, T, Y, U, I, O, P, OpenBracket, CloseBracket, Backslash],
        &[A, S, D, F, G, H, J, K, L, Semicolon, Quote, Enter],
        &[Z, X, C, V, B, N, M, Comma, Period, Slash],
        &[Space, ArrowLeft, ArrowUp, ArrowDown, ArrowRight],
        &[Insert, Delete, Home, End, PageUp, PageDown],
    ];
    if on {
        // Keep Space, Enter and Tab from pressing buttons during the test.
        ui.memory_mut(|m| m.focused().into_iter().for_each(|id| m.surrender_focus(id)));
    }
    ui.input(|i| {
        for e in i.events.iter().filter(|_| on) {
            if let egui::Event::Key { key, physical_key, pressed: true, .. } = e {
                // The position on the board matters, not the letter printed on it.
                seen.insert(physical_key.unwrap_or(*key));
            }
        }
    });
    for row in rows {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for k in row {
                let on = seen.contains(k);
                let text = RichText::new(k.name()).small().color(if on { Color32::WHITE } else { ui.visuals().weak_text_color() });
                Frame::new()
                    .fill(if on { Color32::from_rgb(26, 127, 75) } else { ui.visuals().widgets.noninteractive.bg_stroke.color })
                    .corner_radius(4)
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| ui.label(text));
            }
        });
    }
}

/// One second of 440 Hz on the left, then on the right, as a WAV file.
fn tone() -> &'static [u8] {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    WAV.get_or_init(|| {
        const RATE: u32 = 44_100;
        let frames = RATE * 2;
        let size = frames * 4;
        let mut w = Vec::with_capacity(44 + size as usize);
        w.extend(b"RIFF");
        w.extend((36 + size).to_le_bytes());
        w.extend(b"WAVEfmt ");
        w.extend(16u32.to_le_bytes());
        w.extend(1u16.to_le_bytes());
        w.extend(2u16.to_le_bytes());
        w.extend(RATE.to_le_bytes());
        w.extend((RATE * 4).to_le_bytes());
        w.extend(4u16.to_le_bytes());
        w.extend(16u16.to_le_bytes());
        w.extend(b"data");
        w.extend(size.to_le_bytes());
        for i in 0..frames {
            let v = ((i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 6000.0) as i16;
            let (l, r) = if i < RATE { (v, 0) } else { (0, v) };
            w.extend(l.to_le_bytes());
            w.extend(r.to_le_bytes());
        }
        w
    })
}

const COLORS: [Color32; 6] = [Color32::BLACK, Color32::WHITE, Color32::RED, Color32::GREEN, Color32::BLUE, Color32::GRAY];

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(n) = self.screen_test {
            let area = ui.max_rect();
            let click = ui.interact(area, ui.scope_id().with("screen"), Sense::click()).clicked();
            let stop = ctx.input(|i| i.key_pressed(Key::Escape));
            if let Some(c) = COLORS.get(n).filter(|_| !stop) {
                ui.painter().rect_filled(area, 0, *c);
                ctx.set_cursor_icon(egui::CursorIcon::None);
                self.screen_test = Some(n + click as usize);
            } else {
                self.screen_test = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            return;
        }
        if self.run.as_ref().is_some_and(Run::finished) {
            if let Some(mut run) = self.run.take() {
                self.notice = run.ctx.live().save_error.map(|e| format!("Could not keep a copy of the report: {e}"));
                match run.take_report() {
                    Some(r) => {
                        self.report = Some(r);
                        self.machine = Machine::read(Times::load(&eta::path()));
                    }
                    None => self.notice = Some("The run ended without a report. Please start it again.".into()),
                }
            }
            self.page = Page::Results;
            self.copied = false;
            self.unfinished = resume::list(&resume::dir());
            if self.closing {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if let Some(run) = &self.run {
            ctx.request_repaint_after(Duration::from_millis(250));
            // Closing in the middle of a test: stop it cleanly first.
            if ctx.input(|i| i.viewport().close_requested()) {
                run.ctx.cancel();
                self.closing = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }
        if self.run.is_none() && self.page == Page::Check {
            if ctx.input(|i| i.time) - self.looked > 2.0 {
                self.looked = ctx.input(|i| i.time);
                self.on_battery = platform::on_battery();
                if self.blocked {
                    self.look_back();
                }
            }
            ctx.request_repaint_after(Duration::from_secs(2));
        }
        egui::Panel::left("nav").resizable(false).exact_size(170.0).show(ui, |ui| {
            ui.add_space(14.0);
            ui.label(RichText::new("PC Integrity Checker").strong());
            dim(ui, format!("Version {}", env!("CARGO_PKG_VERSION")));
            ui.add_space(14.0);
            for (page, name) in [(Page::Check, "Check"), (Page::Results, "Results"), (Page::Monitor, "Monitor"), (Page::Tools, "Tools"), (Page::Limits, "Limits")] {
                let name = if page == Page::Check && self.run.is_some() { "Running" } else { name };
                if ui.add_sized([150.0, 32.0], Button::selectable(self.page == page, name)).clicked() {
                    self.page = page;
                }
            }
        });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt(self.page as u8).auto_shrink(false).show(ui, |ui| {
                Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| match self.page {
                    Page::Check if self.run.is_some() => self.running_page(ui),
                    Page::Check => self.check_page(ui),
                    Page::Results => self.results_page(ui),
                    Page::Monitor => self.monitor_page(ui),
                    Page::Tools => self.tools_page(ui),
                    Page::Limits => limits_page(ui),
                });
            });
        });
    }
}
