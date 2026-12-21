//! `lajush hook <client>`: run by the hook lajush install puts in a client,
//! before the client's own shell tool runs. It denies the call, in the form
//! that client reads, and tells the agent to use lajush's tools instead.

use std::io::{IsTerminal, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::json;

/// How long the hook waits for the client's payload to end before it
/// denies anyway. The payload is never read for its content: it is only
/// drained so the client is not left writing to a closed pipe. A client
/// writes a few KB down a local pipe in well under this; a stdin left open
/// must never hold the denial hostage (Findings 8/15).
const PAYLOAD_GRACE: Duration = Duration::from_millis(200);

/// Drains stdin to EOF, but only within the grace period: `true` when the
/// payload ended on its own, `false` when the wait gave up first. The
/// reader thread is left behind when the wait gives up; the process exits
/// right after the denial, which ends the thread with it.
fn drain_stdin() -> bool {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        let _ = tx.send(());
    });
    rx.recv_timeout(PAYLOAD_GRACE).is_ok()
}

/// Why the call is denied, and what to do instead.
pub const REASON: &str = "Shell commands go through the lajush MCP server here, not this shell tool: \
use its `run` tool (one command line, with `cwd` for the folder) or `run_batch` (several side by side). \
If those tools are not listed, run `lajush install` and start this client again.";

/// How a client reads a hook's denial.
enum Deny {
    /// The reason on stderr, exit status 2 (Claude Code; also what the
    /// clients that read Claude Code's hooks take as a denial).
    Exit2,
    /// `hookSpecificOutput.permissionDecision: "deny"` on stdout (Codex, ZCode, Qwen Code, Droid, Qoder, Kiro).
    PermissionDecision,
    /// `permissionDecision: "deny"` at the top on stdout (Copilot CLI).
    TopPermissionDecision,
    /// `permission: "deny"` on stdout (Cursor).
    Permission,
    /// `decision: "block"` on stdout (Devin).
    Block,
    /// `decision: "deny"` on stdout (Grok, Antigravity, Gemini CLI).
    Decision,
}

/// @param client: a client id. @returns how it reads a denial, or `None` if it has no hook.
fn deny_for(client: &str) -> Option<Deny> {
    Some(match client {
        "claude-code" => Deny::Exit2,
        "codex" | "zcode" | "qwen" | "droid" | "qoder" | "kiro" => Deny::PermissionDecision,
        "copilot-cli" => Deny::TopPermissionDecision,
        "cursor" => Deny::Permission,
        "devin" => Deny::Block,
        "grok" | "antigravity" | "gemini" => Deny::Decision,
        _ => return None,
    })
}

/// @param args: one client id, whose shell call is denied; never for a client it does not know.
/// @returns the exit status.
pub fn main(args: &[&str]) -> u8 {
    let [client] = args else {
        // Run by hand: say what it is instead of waiting for a payload.
        // No stdin is read here at all: with no client id there is nothing
        // to deny, so the process must end at once, never wait for EOF.
        if std::io::stdin().is_terminal() {
            eprintln!("usage: lajush hook <client>\nA client's guard hook: it reads the client's JSON payload on standard input.");
            return 2;
        }
        eprintln!("lajush hook: expected one client id (usage: lajush hook <client>, payload on stdin); not denying");
        return 0;
    };
    // Classify the client before draining stdin: a client with no hook
    // needs no payload, and an unknown client is never denied, so neither
    // waits for stdin — an open stdin must never hold the answer hostage.
    // Only a client with a hook to run is drained, and only within the
    // grace period, never to EOF.
    let Some(deny) = deny_for(client) else {
        match crate::install::no_hook_reason(client) {
            Some(why) => eprintln!("lajush hook: {client} has no hook: {why}; not denying"),
            None => eprintln!("lajush hook: unknown client {client:?}; not denying"),
        }
        return 0;
    };
    // Drain what the client sends, so it is never left writing to a closed
    // pipe — but only within the grace period, never to EOF.
    let _ = drain_stdin();
    let out = match deny {
        Deny::Exit2 => {
            eprintln!("{REASON}");
            return 2;
        }
        Deny::PermissionDecision => json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": REASON,
        }}),
        Deny::TopPermissionDecision => json!({"permissionDecision": "deny", "permissionDecisionReason": REASON}),
        Deny::Permission => json!({"permission": "deny", "user_message": REASON, "agent_message": REASON}),
        Deny::Block => json!({"decision": "block", "reason": REASON}),
        Deny::Decision => json!({"decision": "deny", "reason": REASON}),
    };
    let mut stdout = std::io::stdout().lock();
    // If the answer cannot be written the client sees no denial; say so.
    if writeln!(stdout, "{out}").and_then(|()| stdout.flush()).is_err() {
        eprintln!("lajush hook: could not write the denial");
        return 1;
    }
    0
}
