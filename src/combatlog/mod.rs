//! After-pull review: tails the WoW: Forever combat log, parses and segments `ENCOUNTER_START..END` pulls,
//! builds a `PullSummary v1` payload and uploads it to sidequest-guild.com. See
//! `local://pull-review-contract.md` for the shared contract this module implements, and
//! `docs/combat-log-format.md` (in the sylvanai reference, MIT) for the verified log format this parser
//! ports.
//!
//! No raw log upload and no replay UI here: only the summarized `PullSummary` leaves the machine.

pub mod parser;
pub mod queue;
pub mod replay;
pub mod segmenter;
pub mod summary;
pub mod tailer;
pub mod types;
pub mod watcher;

pub use types::PullSummary;
