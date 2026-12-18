//! rupu transcript — JSONL event schema, writer, and reader.

pub mod aggregate;
pub mod cursor;
pub mod event;
pub mod grant;
pub mod messages;
pub mod netflow_sink;
pub mod outcome;
pub mod reader;
pub mod recorded;
pub mod skills;
pub mod writer;

pub use aggregate::{
    aggregate, call_usage, no_long_context, no_price_periods, CallUsage, LongContextBoundary,
    PeriodShare, PricePeriod, TierTokens, TimeWindow, UsageRow,
};
pub use cursor::{transcript_key, DrainStats, JsonlCursor};
pub use event::{
    Event, FileEditKind, RemoteToolIdentity, RunMode, RunStatus, SkillIndexEntry,
    ToolApprovalRecord, ToolGrantEntry, ToolGrantMissing,
};
pub use messages::{MessageDirection, MessageVia};
pub use netflow_sink::TranscriptSink;
pub use outcome::{OutcomeRecord, RecoveryAction, Severity, StopCause, StopRecord};
pub use reader::{final_answer, final_turn_text, JsonlReader, ReadError, RunHead, RunSummary};
pub use recorded::{Recorded, RecordedField};
pub use writer::{JsonlWriter, WriteError};
