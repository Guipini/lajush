//! `lajush usage <transcript.jsonl>...`: where a Claude Code session's tokens
//! went. Every model call re-reads the whole context, so the counts that
//! matter are calls per task, what each tool returned, and calls repeated
//! with the same input.
//!
//! A transcript holds one JSON object per line. A model call is an
//! `assistant` line; its content blocks come as separate lines with the same
//! `message.id` and `usage`, so a call is counted once by id. A task is one
//! `promptId` of a `user` line. Lines that are not JSON objects are counted,
//! not read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;

use serde_json::Value;

/// Token counts of one model call (`message.usage`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Tokens {
    /// `input_tokens`: input neither written to nor read from the cache.
    pub input: u64,
    /// `cache_creation_input_tokens`.
    pub cache_write: u64,
    /// `cache_read_input_tokens`.
    pub cache_read: u64,
    /// `output_tokens`.
    pub output: u64,
}

/// What one tool was called for, and what it returned.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ToolStat {
    /// Calls made.
    pub calls: u64,
    /// Bytes of text its results returned.
    pub result_bytes: u64,
}

/// The counts of one or more transcripts.
#[derive(Default, Debug)]
pub struct Summary {
    lines: u64,
    unparsed: u64,
    prompts: HashSet<String>,
    calls: HashMap<String, Tokens>,
    tools: BTreeMap<String, ToolStat>,
    tool_of: HashMap<String, String>,
    inputs: HashMap<(String, String), u64>,
}

impl Summary {
    /// Counts one transcript line.
    pub fn add_line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        self.lines += 1;
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) else {
            self.unparsed += 1;
            return;
        };
        let message = record.get("message");
        match record.get("type").and_then(Value::as_str) {
            Some("assistant") => self.add_assistant(message),
            Some("user") => {
                if let Some(id) = record.get("promptId").and_then(Value::as_str) {
                    self.prompts.insert(id.to_owned());
                }
                self.add_results(message);
            }
            _ => {}
        }
    }

    fn add_assistant(&mut self, message: Option<&Value>) {
        let Some(message) = message else { return };
        if let Some(id) = message.get("id").and_then(Value::as_str) {
            let usage = message.get("usage");
            let count = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_u64).unwrap_or(0);
            // Each line of a call repeats its usage; the last one is final.
            self.calls.insert(
                id.to_owned(),
                Tokens {
                    input: count("input_tokens"),
                    cache_write: count("cache_creation_input_tokens"),
                    cache_read: count("cache_read_input_tokens"),
                    output: count("output_tokens"),
                },
            );
        }
        for block in blocks(message) {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let name = block.get("name").and_then(Value::as_str).unwrap_or("?").to_owned();
            let id = block.get("id").and_then(Value::as_str);
            if id.is_some_and(|id| self.tool_of.insert(id.to_owned(), name.clone()).is_some()) {
                // The same block seen again: already counted.
                continue;
            }
            self.tools.entry(name.clone()).or_default().calls += 1;
            let input = block.get("input").map(Value::to_string).unwrap_or_default();
            *self.inputs.entry((name, input)).or_default() += 1;
        }
    }

    fn add_results(&mut self, message: Option<&Value>) {
        let Some(message) = message else { return };
        for block in blocks(message) {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let name = block.get("tool_use_id").and_then(Value::as_str).and_then(|id| self.tool_of.get(id)).map_or("?", String::as_str);
            let bytes = text_bytes(block.get("content"));
            self.tools.entry(name.to_owned()).or_default().result_bytes += bytes;
        }
    }

    /// The model calls' tokens, summed.
    pub fn tokens(&self) -> Tokens {
        self.calls.values().fold(Tokens::default(), |sum, t| Tokens {
            input: sum.input + t.input,
            cache_write: sum.cache_write + t.cache_write,
            cache_read: sum.cache_read + t.cache_read,
            output: sum.output + t.output,
        })
    }

    /// The report `lajush usage` prints; at most `repeats` repeated calls are listed.
    pub fn report(&self, repeats: usize) -> String {
        let mut out = String::new();
        let calls = self.calls.len() as u64;
        let prompts = self.prompts.len() as u64;
        let t = self.tokens();
        let _ = writeln!(out, "lines {}, not JSON {}", self.lines, self.unparsed);
        let _ = writeln!(out, "prompts {prompts}, model calls {calls}, calls per prompt {}", ratio(calls, prompts));
        let _ = writeln!(out, "tokens: input {}, cache write {}, cache read {}, output {}", t.input, t.cache_write, t.cache_read, t.output);
        let context = t.input + t.cache_write + t.cache_read;
        let _ = writeln!(out, "context per call {}", ratio(context, calls));
        let mut tools: Vec<(&String, &ToolStat)> = self.tools.iter().collect();
        tools.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then(a.0.cmp(b.0)));
        let _ = writeln!(out, "\ntool calls result-bytes bytes-per-call");
        for (name, stat) in tools {
            let _ = writeln!(out, "{name} {} {} {}", stat.calls, stat.result_bytes, ratio(stat.result_bytes, stat.calls));
        }
        let mut repeated: Vec<(&(String, String), &u64)> = self.inputs.iter().filter(|(_, n)| **n > 1).collect();
        repeated.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let extra: u64 = repeated.iter().map(|(_, n)| **n - 1).sum();
        let _ = writeln!(out, "\nrepeated calls (same tool, same input): {extra} beyond the first");
        for ((name, input), n) in repeated.into_iter().take(repeats) {
            let _ = writeln!(out, "{n}x {name} {}", clip(input, 120));
        }
        out
    }
}

/// The content blocks of a message: its `content` array, or none.
fn blocks(message: &Value) -> impl Iterator<Item = &Value> {
    message.get("content").and_then(Value::as_array).into_iter().flatten()
}

/// Bytes of text in a tool result's `content`: a string, or `text` blocks.
fn text_bytes(content: Option<&Value>) -> u64 {
    match content {
        Some(Value::String(s)) => s.len() as u64,
        Some(Value::Array(items)) => items.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).map(|s| s.len() as u64).sum(),
        _ => 0,
    }
}

/// `n / d` with one decimal, or `-` when `d` is 0.
fn ratio(n: u64, d: u64) -> String {
    if d == 0 {
        return "-".to_owned();
    }
    let tenths = (n * 10 + d / 2) / d;
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// `s` cut to `max` characters, marked with `...` when cut.
fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &s[..at]),
        None => s.to_owned(),
    }
}

/// `lajush usage --help`.
pub const USAGE_HELP: &str = "usage: lajush usage <transcript.jsonl>...
Reports where a Claude Code session's tokens went, from its transcript
files (one JSON object per line).

A transcript line is an `assistant` line for a model call, counted once by
its message.id however many lines repeat it, or a `user` line, one task per
promptId. Tool calls are the `tool_use` blocks of an assistant message; what
each returned is the matching `tool_result` block of a user message. Lines
that are not JSON objects are counted, not read.

The report lists, in order: lines read and lines not JSON; prompts, model
calls and calls per prompt; tokens (input, cache write, cache read, output)
and context per call; one line per tool (calls, result bytes, bytes per
call); then the calls repeated with the same tool and the same input, as
`Nx <tool> <input>`.

Exit status: 0 when the report was printed; 1 when a transcript could not
be read; 2 for a usage error.

Example:
  lajush usage transcript.jsonl";

/// The `usage` subcommand: reads each transcript, prints one report.
pub fn main(args: &[&str]) -> u8 {
    if args == ["--help"] {
        let _ = writeln!(std::io::stdout(), "{USAGE_HELP}");
        return 0;
    }
    if args.is_empty() || args.iter().any(|a| a.starts_with('-')) {
        eprintln!("usage: lajush usage <transcript.jsonl>...");
        return 2;
    }
    let mut summary = Summary::default();
    for path in args {
        match std::fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).lines().for_each(|l| summary.add_line(l)),
            Err(e) => {
                eprintln!("lajush usage: {path}: {e}");
                return 1;
            }
        }
    }
    print!("{}", summary.report(20));
    0
}
