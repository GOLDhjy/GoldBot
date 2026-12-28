pub(crate) mod atomic_file;
pub mod command;
pub(crate) mod edit_diff;
pub mod file_edits;
pub mod git;
pub mod glob;
pub mod mcp;
pub mod safety;
pub mod search;
pub mod shell;
pub mod skills;
pub mod terminal;
pub(crate) mod walk;
pub mod web_search;
mod workspace;
pub mod workspace_index;

pub use workspace::AdditionalDirectories;
pub(crate) use workspace::{resolve_unrestricted, workspace_path};
