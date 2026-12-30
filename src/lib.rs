//! Deep hardware and system integrity checks.
//!
//! Layout: `checks` holds tests that work on any operating system, `platform`
//! holds everything that talks to a specific one, `engine` runs checks and
//! keeps a crash journal, `report` turns results into HTML or JSON, `ai` into
//! text for an AI assistant, `resume` goes on with a run that was cut short.

pub mod ai;
pub mod checks;
pub mod engine;
pub mod eta;
pub mod frames;
pub mod history;
pub mod journal;
pub mod model;
pub mod monitor;
pub mod platform;
pub mod report;
pub mod resume;
pub mod util;
