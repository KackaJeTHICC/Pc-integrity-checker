//! Plain data shared by the checks, the window, the command line and reports.

use serde::{Deserialize, Serialize};

/// Outcome of a finding or a whole check, ordered from harmless to serious.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Not run, or not applicable to this PC.
    Skipped,
    /// Tested, nothing wrong.
    Pass,
    /// Worth knowing. Not a verdict on the hardware.
    Info,
    /// The test could not give an answer. Never counted as a pass.
    Unknown,
    /// Suspicious or misconfigured.
    Warn,
    /// Broken, or returned wrong data.
    Fail,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Skipped => "Skipped",
            Status::Pass => "Pass",
            Status::Info => "Info",
            Status::Unknown => "No answer",
            Status::Warn => "Warning",
            Status::Fail => "Fail",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Overview,
    Memory,
    Processor,
    Storage,
    Graphics,
    Devices,
    Power,
    Network,
    Updates,
    System,
}

impl Category {
    pub const ALL: [Category; 10] = [
        Category::Overview,
        Category::Memory,
        Category::Processor,
        Category::Storage,
        Category::Graphics,
        Category::Devices,
        Category::Power,
        Category::Network,
        Category::Updates,
        Category::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Overview => "Overview",
            Category::Memory => "Memory",
            Category::Processor => "Processor",
            Category::Storage => "Drives",
            Category::Graphics => "Graphics",
            Category::Devices => "PCIe and devices",
            Category::Power => "Power",
            Category::Network => "Network",
            Category::Updates => "Updates and drivers",
            Category::System => "Windows health",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub status: Status,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<String>,
}

/// What a check collects while it runs. Whatever was gathered before an error
/// or a cancel is kept.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub findings: Vec<Finding>,
    pub facts: Vec<(String, String)>,
    pub coverage: Option<String>,
}

impl Outcome {
    pub fn add(&mut self, status: Status, title: impl Into<String>, detail: impl Into<String>) {
        self.findings.push(Finding {
            status,
            title: title.into(),
            detail: detail.into(),
            advice: None,
        });
    }

    pub fn advise(
        &mut self,
        status: Status,
        title: impl Into<String>,
        detail: impl Into<String>,
        advice: impl Into<String>,
    ) {
        self.findings.push(Finding {
            status,
            title: title.into(),
            detail: detail.into(),
            advice: Some(advice.into()),
        });
    }

    pub fn fact(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.facts.push((name.into(), value.into()));
    }

    /// Adds what another part of the same check found.
    pub fn merge(&mut self, other: Outcome) {
        self.findings.extend(other.findings);
        self.facts.extend(other.facts);
        self.coverage = match (self.coverage.take(), other.coverage) {
            (Some(a), Some(b)) => Some(format!("{a}; {b}")),
            (a, b) => a.or(b),
        };
    }

    pub fn worst(&self) -> Status {
        self.findings.iter().map(|f| f.status).max().unwrap_or(Status::Unknown)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckResult {
    pub id: String,
    pub name: String,
    pub category: Category,
    pub status: Status,
    pub seconds: f64,
    /// How much of the part was really tested, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<String>,
    pub findings: Vec<Finding>,
    pub facts: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunReport {
    pub app_version: String,
    pub started: chrono::DateTime<chrono::Local>,
    pub finished: Option<chrono::DateTime<chrono::Local>>,
    pub mode: String,
    pub cancelled: bool,
    /// How often the run was interrupted and continued.
    #[serde(default)]
    pub resumed: u32,
    /// Time between an interruption and going on.
    #[serde(default)]
    pub paused_seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Options>,
    pub results: Vec<CheckResult>,
}

impl RunReport {
    pub fn new(mode: impl Into<String>) -> Self {
        RunReport {
            app_version: env!("CARGO_PKG_VERSION").into(),
            started: chrono::Local::now(),
            finished: None,
            mode: mode.into(),
            cancelled: false,
            resumed: 0,
            paused_seconds: 0.0,
            options: None,
            results: vec![],
        }
    }

    pub fn worst(&self) -> Status {
        self.results.iter().map(|r| r.status).max().unwrap_or(Status::Unknown)
    }

    pub fn count(&self, status: Status) -> usize {
        self.results.iter().filter(|r| r.status == status).count()
    }
}

/// How hard to test. The presets are starting points; the window can change
/// each value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub mode: String,
    /// Share of the currently free memory to take, in percent.
    pub ram_percent: u32,
    pub ram_passes: u32,
    /// How long to leave data sitting in memory before re-reading it.
    pub ram_fade_seconds: u64,
    pub cpu_seconds: u64,
    pub cpu_core_seconds: u64,
    pub gpu_seconds: u64,
    pub combined_seconds: u64,
    /// Percent of each drive to read. 100 reads every sector.
    pub surface_percent: u32,
    /// Data to write to free space on each volume. 0 turns the test off.
    pub write_test_gb: u64,
    /// Paths of drives to leave out.
    pub skip_drives: Vec<String>,
    /// Test software graphics adapters too. Only useful for development.
    pub software_gpu: bool,
}

impl Options {
    pub fn quick() -> Self {
        Options {
            mode: "Quick".into(),
            ram_percent: 60,
            ram_passes: 1,
            ram_fade_seconds: 10,
            cpu_seconds: 60,
            cpu_core_seconds: 5,
            gpu_seconds: 45,
            combined_seconds: 60,
            surface_percent: 2,
            write_test_gb: 0,
            skip_drives: vec![],
            software_gpu: false,
        }
    }

    pub fn deep() -> Self {
        Options {
            mode: "Deep".into(),
            ram_percent: 95,
            ram_passes: 4,
            ram_fade_seconds: 120,
            cpu_seconds: 20 * 60,
            cpu_core_seconds: 60,
            gpu_seconds: 10 * 60,
            combined_seconds: 15 * 60,
            surface_percent: 100,
            write_test_gb: 0,
            skip_drives: vec![],
            software_gpu: false,
        }
    }
}
