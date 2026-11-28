// Tools module - re-exports all tool functionality

#[macro_use]
pub mod arg_macros;

pub mod background;
pub mod bash;
pub mod builtin;
pub mod complete_todo;
pub mod create_directory;
pub mod create_todo;
pub mod delete_file;
pub mod diff;
pub mod edit_file;
pub mod glob;
pub mod list_directory;
pub mod list_todos;
pub mod mcp;
pub mod multi_edit;
pub mod multi_read_files;
pub mod path;
pub mod read_file;
pub mod read_tracker;
pub mod search_in_files;
pub mod security_utils;
pub mod types;
pub mod walk;
pub mod web_fetch;
pub mod write_file;

// New display system modules
pub mod display;
pub mod registry;

#[cfg(test)]
mod tests;

// Re-export all public types and functions for backward compatibility
pub use builtin::*;
pub use mcp::*;
pub use types::*;

// Re-export new display system
pub use registry::*;

// Re-export tool creation functions for security manager integration
pub use bash::{bash, create_bash_tool};
pub use create_directory::{create_create_directory_tool, create_directory};
pub use delete_file::{create_delete_file_tool, delete_file};
pub use edit_file::{create_edit_file_tool, edit_file};
pub use multi_edit::{create_multi_edit_tool, multi_edit};
pub use web_fetch::{create_web_fetch_tool, web_fetch};
pub use write_file::{create_write_file_tool, write_file};
