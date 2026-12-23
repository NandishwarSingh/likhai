//! Reads agentNet's workers, tasks and logs, and runs its commands.
//!
//! agentNet is a local service that hands coding tasks to workers. Its
//! database is only ever read here; anything that changes something goes
//! through the `agentNet` program.

mod commands;
mod log;
mod state;

pub use commands::{Commands, find_program};
pub use log::{
    Change, Entry, EntryKind, LogReader, ToolOutput, ToolStatus, clean, describe_tool, keep_end,
};
pub use state::{
    AgentEvent, Check, Reader, Snapshot, State, Task, TaskDetails, TaskFiles, TaskState, Worker,
    WorkerKind, WorkerState,
};
