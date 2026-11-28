//! `search_in_files`: a ripgrep-style content search.
//!
//! Walks with the `ignore` crate (respecting `.gitignore`, skipping hidden
//! files and `.git`) and searches with `grep-searcher` + `grep-regex`, which
//! skips binary files, supports regex or literal queries, glob and file-type
//! filters, context lines, and several output modes.

use crate::tools::path::resolve_project_path;
use crate::tools::types::{Tool, ToolCall, ToolResult};
use crate::tools::walk::{walk_builder, WalkOptions};
use anyhow::{anyhow, Result};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch,
};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use log::debug;
use serde_json::{json, Value};
use std::io;
use std::path::{Path, PathBuf};
use tokio::task;

const DEFAULT_MAX_RESULTS: usize = 200;
const MAX_RESULTS_CAP: usize = 5000;
const MAX_CONTEXT_LINES: usize = 20;
/// Lines longer than this are cut so a single minified file can't flood the output.
const MAX_LINE_CHARS: usize = 500;
/// Files larger than this are skipped.
const MAX_FILE_SIZE: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Content,
    FilesWithMatches,
    Count,
}

impl OutputMode {
    fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("content") => Ok(Self::Content),
            Some("files_with_matches") | Some("files") | Some("files-with-matches") => {
                Ok(Self::FilesWithMatches)
            }
            Some("count") => Ok(Self::Count),
            Some(other) => Err(anyhow!(
                "Invalid output_mode '{}': expected 'content', 'files_with_matches', or 'count'",
                other
            )),
        }
    }
}

#[derive(Debug, Clone)]
struct SearchOptions {
    query: String,
    literal: bool,
    case_insensitive: bool,
    globs: Vec<String>,
    file_types: Vec<String>,
    before_context: usize,
    after_context: usize,
    output_mode: OutputMode,
    max_results: usize,
    walk: WalkOptions,
}

/// Read an argument that may be either a single string or an array of strings.
fn string_list(args: &Value, name: &str) -> Vec<String> {
    match args.get(name) {
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn bool_arg(args: &Value, name: &str) -> bool {
    args.get(name).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn usize_arg(args: &Value, name: &str) -> Option<usize> {
    args.get(name).and_then(|v| v.as_u64()).map(|v| v as usize)
}

fn parse_options(args: &Value, query: &str) -> Result<SearchOptions> {
    let context = usize_arg(args, "context").unwrap_or(0);
    let before_context = usize_arg(args, "before_context")
        .unwrap_or(context)
        .min(MAX_CONTEXT_LINES);
    let after_context = usize_arg(args, "after_context")
        .unwrap_or(context)
        .min(MAX_CONTEXT_LINES);
    let max_results = usize_arg(args, "max_results")
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .min(MAX_RESULTS_CAP);

    Ok(SearchOptions {
        query: query.to_string(),
        literal: bool_arg(args, "literal"),
        case_insensitive: bool_arg(args, "case_insensitive"),
        globs: string_list(args, "glob"),
        file_types: string_list(args, "file_type"),
        before_context,
        after_context,
        output_mode: OutputMode::parse(args.get("output_mode").and_then(|v| v.as_str()))?,
        max_results,
        walk: WalkOptions {
            include_hidden: bool_arg(args, "include_hidden"),
            no_ignore: bool_arg(args, "no_ignore"),
            max_depth: None,
        },
    })
}

/// One line of output for a file, before it is committed to the global results.
enum FileLine {
    Match(u64, String),
    Context(u64, String),
    Break,
}

/// Collects results for a single file. Results are buffered so that a file
/// later found to be binary contributes nothing.
struct FileSink<'a> {
    mode: OutputMode,
    /// Matches already committed from previous files.
    committed: usize,
    max_results: usize,
    lines: Vec<FileLine>,
    match_count: usize,
    binary: bool,
    truncated: &'a mut bool,
}

fn clean_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\n', '\r']);
    if text.chars().count() > MAX_LINE_CHARS {
        let cut: String = text.chars().take(MAX_LINE_CHARS).collect();
        format!("{}… [line truncated]", cut)
    } else {
        text.to_string()
    }
}

impl Sink for FileSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        self.match_count += 1;
        match self.mode {
            // One match is enough to list the file.
            OutputMode::FilesWithMatches => return Ok(false),
            OutputMode::Count => return Ok(true),
            OutputMode::Content => {}
        }
        let line_number = mat.line_number().unwrap_or(0);
        self.lines
            .push(FileLine::Match(line_number, clean_line(mat.bytes())));
        if self.committed + self.match_count >= self.max_results {
            *self.truncated = true;
            return Ok(false);
        }
        Ok(true)
    }

    fn context(&mut self, _searcher: &Searcher, ctx: &SinkContext<'_>) -> Result<bool, io::Error> {
        if self.mode == OutputMode::Content && *ctx.kind() != SinkContextKind::Other {
            let line_number = ctx.line_number().unwrap_or(0);
            self.lines
                .push(FileLine::Context(line_number, clean_line(ctx.bytes())));
        }
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &Searcher) -> Result<bool, io::Error> {
        if self.mode == OutputMode::Content {
            self.lines.push(FileLine::Break);
        }
        Ok(true)
    }

    fn binary_data(
        &mut self,
        _searcher: &Searcher,
        _binary_byte_offset: u64,
    ) -> Result<bool, io::Error> {
        self.binary = true;
        Ok(false)
    }
}

struct SearchOutcome {
    /// Rendered output lines.
    lines: Vec<String>,
    /// Matching lines (content/count mode) or matching files (files mode).
    match_count: usize,
    file_count: usize,
    truncated: bool,
}

fn build_walker(root: &Path, opts: &SearchOptions) -> Result<ignore::Walk> {
    let mut builder = walk_builder(root, opts.walk);
    builder.max_filesize(Some(MAX_FILE_SIZE));

    if !opts.globs.is_empty() {
        let mut overrides = OverrideBuilder::new(root);
        for glob in &opts.globs {
            overrides
                .add(glob)
                .map_err(|e| anyhow!("Invalid glob '{}': {}", glob, e))?;
        }
        builder.overrides(overrides.build()?);
    }

    if !opts.file_types.is_empty() {
        let mut types = TypesBuilder::new();
        types.add_defaults();
        let known: Vec<String> = types
            .definitions()
            .iter()
            .map(|d| d.name().to_string())
            .collect();
        for file_type in &opts.file_types {
            if !known.iter().any(|k| k == file_type) {
                return Err(anyhow!(
                    "Unknown file_type '{}'. Examples: rust, py, js, ts, go, java, c, cpp, md, json, toml, yaml",
                    file_type
                ));
            }
            types.select(file_type);
        }
        builder.types(types.build()?);
    }

    Ok(builder.build())
}

fn run_search(root: PathBuf, opts: SearchOptions) -> Result<SearchOutcome> {
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(opts.case_insensitive)
        .fixed_strings(opts.literal)
        .line_terminator(Some(b'\n'))
        .build(&opts.query)
        .map_err(|e| {
            anyhow!(
                "Invalid regex '{}': {}. Set \"literal\": true to search for the exact text.",
                opts.query,
                e
            )
        })?;

    let (before, after) = if opts.output_mode == OutputMode::Content {
        (opts.before_context, opts.after_context)
    } else {
        (0, 0)
    };
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .before_context(before)
        .after_context(after)
        .build();

    let walker = build_walker(&root, &opts)?;
    let mut outcome = SearchOutcome {
        lines: Vec::new(),
        match_count: 0,
        file_count: 0,
        truncated: false,
    };

    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                debug!("search_in_files: skipping entry: {}", e);
                continue;
            }
        };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();

        let mut truncated = false;
        let mut sink = FileSink {
            mode: opts.output_mode,
            committed: outcome.match_count,
            max_results: opts.max_results,
            lines: Vec::new(),
            match_count: 0,
            binary: false,
            truncated: &mut truncated,
        };
        if let Err(e) = searcher.search_path(&matcher, path, &mut sink) {
            debug!("search_in_files: skipping {}: {}", path.display(), e);
            continue;
        }
        if sink.binary || sink.match_count == 0 {
            continue;
        }

        let display = path.display();
        match opts.output_mode {
            OutputMode::FilesWithMatches => {
                outcome.lines.push(display.to_string());
                outcome.match_count += 1;
            }
            OutputMode::Count => {
                outcome
                    .lines
                    .push(format!("{}: {}", display, sink.match_count));
                outcome.match_count += sink.match_count;
            }
            OutputMode::Content => {
                let has_context = before > 0 || after > 0;
                if has_context && outcome.file_count > 0 {
                    outcome.lines.push("--".to_string());
                }
                for line in sink.lines.drain(..) {
                    match line {
                        FileLine::Match(n, text) => {
                            outcome.lines.push(format!("{}:{}: {}", display, n, text))
                        }
                        FileLine::Context(n, text) => {
                            outcome.lines.push(format!("{}-{}- {}", display, n, text))
                        }
                        FileLine::Break => outcome.lines.push("--".to_string()),
                    }
                }
                outcome.match_count += sink.match_count;
            }
        }
        outcome.file_count += 1;

        if truncated || outcome.match_count >= opts.max_results {
            outcome.truncated = true;
            break;
        }
    }

    Ok(outcome)
}

pub async fn search_in_files(call: &ToolCall) -> Result<ToolResult> {
    let path = call
        .arguments
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(".");

    let query = call
        .arguments
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Missing 'query' argument"))?;

    debug!("TOOL CALL: search_in_files('{}', '{}')", path, query);

    let tool_use_id = call.id.clone();
    let error = |content: String| ToolResult {
        tool_use_id: tool_use_id.clone(),
        content,
        is_error: true,
    };

    let search_root = match resolve_project_path(path) {
        Ok(path) => path,
        Err(e) => return Ok(error(format!("Invalid path for search_in_files: {}", e))),
    };
    if !search_root.exists() {
        return Ok(error(format!(
            "Path does not exist: {}",
            search_root.display()
        )));
    }

    let opts = match parse_options(&call.arguments, query) {
        Ok(opts) => opts,
        Err(e) => return Ok(error(e.to_string())),
    };
    let mode = opts.output_mode;
    let max_results = opts.max_results;
    let absolute_path_display = search_root.display().to_string();

    let outcome = match task::spawn_blocking(move || run_search(search_root, opts)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => {
            return Ok(error(format!(
                "Error searching '{}': {}",
                absolute_path_display, e
            )))
        }
        Err(e) => return Ok(error(format!("Search task failed: {}", e))),
    };

    if outcome.match_count == 0 {
        return Ok(ToolResult {
            tool_use_id,
            content: format!("No matches for '{}' under {}", query, absolute_path_display),
            is_error: false,
        });
    }

    let mut content = match mode {
        OutputMode::Content => format!(
            "Found {} matches for '{}' under {}:\n",
            outcome.match_count, query, absolute_path_display
        ),
        OutputMode::FilesWithMatches => format!(
            "Found {} files matching '{}' under {}:\n",
            outcome.file_count, query, absolute_path_display
        ),
        OutputMode::Count => format!(
            "Found {} matches in {} files for '{}' under {}:\n",
            outcome.match_count, outcome.file_count, query, absolute_path_display
        ),
    };
    content.push_str(&outcome.lines.join("\n"));
    if outcome.truncated {
        let unit = if mode == OutputMode::FilesWithMatches {
            "files"
        } else {
            "matches"
        };
        content.push_str(&format!(
            "\n...truncated after {} {} (limit {}; narrow the search or raise max_results)",
            outcome.match_count, unit, max_results
        ));
    }

    Ok(ToolResult {
        tool_use_id,
        content,
        is_error: false,
    })
}

pub fn search_in_files_sync(
    call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move { search_in_files(&call).await })
}

pub fn create_search_in_files_tool() -> Tool {
    Tool {
        name: "search_in_files".to_string(),
        description: "Search file contents with a regex (ripgrep-style). Respects .gitignore, \
            skips hidden files, .git, and binary files. Supports glob and file-type filters, \
            context lines, and content / files_with_matches / count output modes."
            .to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Regex to search for (Rust regex syntax). Set literal=true to match the text exactly."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search (default: current directory)"
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat query as a literal string instead of a regex (default: false)"
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "Case-insensitive matching (default: false)"
                },
                "glob": {
                    "description": "Glob(s) to include, e.g. '*.rs' or ['src/**/*.ts', '!**/*.test.ts']. Prefix with '!' to exclude.",
                    "anyOf": [
                        { "type": "string" },
                        { "type": "array", "items": { "type": "string" } }
                    ]
                },
                "file_type": {
                    "description": "File type(s) to include, using ripgrep type names, e.g. 'rust', 'py', 'js', 'ts', 'go', 'md'.",
                    "anyOf": [
                        { "type": "string" },
                        { "type": "array", "items": { "type": "string" } }
                    ]
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "'content' shows matching lines (default), 'files_with_matches' lists only file paths, 'count' shows match counts per file"
                },
                "context": {
                    "type": "integer",
                    "description": "Lines of context before and after each match (content mode only, max 20)"
                },
                "before_context": {
                    "type": "integer",
                    "description": "Lines of context before each match (overrides context)"
                },
                "after_context": {
                    "type": "integer",
                    "description": "Lines of context after each match (overrides context)"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum matching lines (or files, in files_with_matches mode) to return (default 200)"
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "Also search hidden files and directories (default: false; .git is always skipped)"
                },
                "no_ignore": {
                    "type": "boolean",
                    "description": "Don't respect .gitignore/.ignore files (default: false)"
                }
            },
            "required": ["query"]
        }),
        handler: Box::new(search_in_files_sync),
        metadata: None,
    }
}
