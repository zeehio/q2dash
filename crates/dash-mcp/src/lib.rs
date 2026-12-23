//! q2dash authoring core: schema snapshots, shared tools, the local stdio
//! MCP server (`q2dash mcp`) and the `q2dash` CLI.

pub mod cli;
pub mod mcp;
pub mod snapshot;
pub mod standalone;
pub mod tools;

pub use cli::{USAGE, run as run_cli};
pub use mcp::{handle_message_line, serve_stdio, tool_definitions};
pub use snapshot::{
    SNAPSHOT_DIR, SNAPSHOT_FORMAT, SchemaSnapshot, SnapshotColumn, SnapshotSource, SnapshotTable,
    build_snapshot_reader, capture_snapshot, load_snapshot, save_snapshot, snapshot_path,
};
