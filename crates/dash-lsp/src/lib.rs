//! q2dash language server: diagnostics with source spans (live schema or
//! cached schema snapshots) and context-aware completion for frontmatter,
//! `{{...}}` templates, SQL and ggsql.

pub mod analysis;
pub mod completion;
pub mod server;
pub mod transport;

pub use analysis::{
    AnalysisResult, ColumnSchema, SchemaInfo, TableSchema, WorkerCache, analyze, uri_to_path,
};
pub use completion::{completions, offset_to_position, position_to_offset};
pub use server::{ServerOptions, run_server};
pub use transport::{read_message, write_message};
