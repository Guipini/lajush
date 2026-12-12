//! `lajush usage`: the report of a transcript whose counts are known.

use std::process::Command;

const TRANSCRIPT: &str = r#"{"type":"user","promptId":"p1","message":{"role":"user","content":"hi"}}
{"type":"assistant","message":{"id":"a1","usage":{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":10},"content":[{"type":"tool_use","id":"t1","name":"run","input":{"command":"git status"}}]}}
{"type":"assistant","message":{"id":"a1","usage":{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":12},"content":[{"type":"tool_use","id":"t2","name":"run","input":{"command":"git status"}}]}}
{"type":"user","promptId":"p1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"abcd"},{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"abcdef"}]}]}}
not json
{"type":"user","promptId":"p2","message":{"role":"user","content":"next"}}
{"type":"assistant","message":{"id":"a2","usage":{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":200,"output_tokens":5},"content":[{"type":"tool_use","id":"t3","name":"read","input":{"path":"x"}}]}}
{"type":"assistant","message":{"id":"a2","usage":{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":200,"output_tokens":5},"content":[{"type":"tool_use","id":"t3","name":"read","input":{"path":"x"}}]}}
{"type":"user","promptId":"p2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"12"}]}}

"#;

const REPORT: &str = r#"lines 9, not JSON 1
prompts 2, model calls 2, calls per prompt 1.0
tokens: input 3, cache write 100, cache read 200, output 17
context per call 151.5

tool calls result-bytes bytes-per-call
run 2 10 5.0
read 1 2 2.0

repeated calls (same tool, same input): 1 beyond the first
2x run {"command":"git status"}
"#;

fn usage(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lajush")).arg("usage").args(args).output().unwrap()
}

#[test]
fn report_counts_calls_once_and_tasks_by_prompt() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("usage-transcript.jsonl");
    std::fs::write(&path, TRANSCRIPT).unwrap();
    let out = usage(&[path.to_str().unwrap()]);
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(String::from_utf8_lossy(&out.stdout), REPORT);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn missing_transcript_is_an_error() {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("usage-no-such.jsonl");
    let out = usage(&[path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("lajush usage: "));
    assert_eq!(out.stdout, b"");
}

#[test]
fn no_transcript_prints_usage() {
    let out = usage(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "usage: lajush usage <transcript.jsonl>...\n");
}

/// `usage --help` prints dedicated help — the transcript format and the
/// report columns — and exits 0, as `run --help` does.
#[test]
fn help_describes_the_transcript_format_and_the_report_columns() {
    let out = usage(&["--help"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    let said = String::from_utf8_lossy(&out.stdout);
    for needle in ["transcript", "promptId", "tool_use", "tool_result", "cache write", "calls per prompt", "result bytes", "repeated"] {
        assert!(said.contains(needle), "{said}");
    }
    // More than the one-line usage it printed before.
    assert!(said.lines().count() > 3, "{said}");
}
