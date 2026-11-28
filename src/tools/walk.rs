//! Shared directory walking for the read-only search tools (`search_in_files`, `glob`).
//!
//! Built on the `ignore` crate (the walker ripgrep uses), so `.gitignore`,
//! `.ignore`, and `.git/info/exclude` rules are honored, hidden files are
//! skipped by default, and `.git` directories are never descended into.

use ignore::WalkBuilder;
use std::path::Path;

/// Options shared by the walking tools.
#[derive(Debug, Clone, Copy, Default)]
pub struct WalkOptions {
    /// Include hidden files and directories (names starting with `.`).
    pub include_hidden: bool,
    /// Disable `.gitignore` / `.ignore` / exclude-file handling.
    pub no_ignore: bool,
    /// Maximum depth below the root (root is depth 0). `None` means unlimited.
    pub max_depth: Option<usize>,
}

/// Build a `WalkBuilder` rooted at `root` configured with `opts`.
///
/// Entries are yielded in a deterministic, file-name-sorted order.
pub fn walk_builder(root: &Path, opts: WalkOptions) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!opts.include_hidden)
        .ignore(!opts.no_ignore)
        .git_ignore(!opts.no_ignore)
        .git_global(!opts.no_ignore)
        .git_exclude(!opts.no_ignore)
        .parents(!opts.no_ignore)
        // Respect .gitignore files even when the project is not (yet) a git repo.
        .require_git(false)
        .follow_links(false)
        .max_depth(opts.max_depth)
        .sort_by_file_name(|a, b| a.cmp(b))
        // Never descend into .git, even when hidden files are included.
        .filter_entry(|entry| {
            !(entry.depth() > 0
                && entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && entry.file_name() == ".git")
        });
    builder
}
