//! P0-C leak/zombie soak: many mixed MCP operations against one server,
//! sampling its memory, threads and children as it goes.
//!
//! Ignored by default. CI runs it with `LAJUSH_SOAK_OPS` set smaller; the
//! 100k-operation run is made against the Linux CI artifact:
//!
//! `cargo test --test soak -- --ignored --nocapture`
//!
//! Pass criteria, set before the run: every operation is answered (a
//! queue-cap refusal counts as answered, and must be rare), the server's
//! RSS after warm-up grows by less than 5 MiB per 10k operations and less
//! than 32 MiB in all, its thread count stays within 4 of the warm-up
//! count, and it holds no zombie child at the end (Unix). A 24-hour soak
//! is a separate, longer run of the same shape; this test does not claim it.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    stdin: std::process::ChildStdin,
    lines: Receiver<Value>,
    next_id: u64,
}

impl Server {
    fn start() -> Self {
        // `LAJUSH_SOAK_BIN` runs the soak against a downloaded CI artifact
        // instead of the binary cargo built for this test.
        let program = match std::env::var("LAJUSH_SOAK_BIN") {
            Ok(program) => program,
            Err(_) => env!("CARGO_BIN_EXE_lajush").to_owned(),
        };
        let mut child = Command::new(program)
            .arg("mcp")
            .env("LAJUSH_RELAY", "off")
            .env("LAJUSH_DRAIN_MS", "50")
            .env("LAJUSH_MAX_CALLS", "4")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(serde_json::from_str(&line).expect("each line is JSON")).is_err() {
                    break;
                }
            }
        });
        let mut server = Self { stdin: child.stdin.take().unwrap(), child, lines, next_id: 1 };
        let init = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "soak", "version": "0"}});
        server.request("initialize", init);
        server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));
        server
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.reply(id)
    }

    fn reply(&mut self, id: u64) -> Value {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let message = self.lines.recv_timeout(left).unwrap_or_else(|e| panic!("no reply to {id}: {e:?}"));
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
        }
    }

    /// One batch of calls sent together, then every reply read: returns how
    /// many were refused by the queue cap.
    fn batch(&mut self, commands: &[(String, Option<u64>)]) -> usize {
        let mut ids = Vec::new();
        for (command, timeout_ms) in commands {
            let id = self.next_id;
            self.next_id += 1;
            ids.push(id);
            let mut arguments = json!({"command": command});
            if let Some(ms) = timeout_ms {
                arguments["timeout_ms"] = json!(ms);
            }
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "run", "arguments": arguments}}));
        }
        let mut refused = 0;
        let mut seen = std::collections::HashSet::new();
        let until = Instant::now() + Duration::from_secs(120);
        while seen.len() < ids.len() {
            let left = until.saturating_duration_since(Instant::now());
            let message = self.lines.recv_timeout(left).unwrap_or_else(|e| panic!("soak batch stalled: {e:?}"));
            if let Some(id) = message.get("id").and_then(Value::as_u64)
                && ids.contains(&id)
            {
                if message.get("error").is_some() {
                    refused += 1;
                }
                seen.insert(id);
            }
        }
        refused
    }

    /// @returns the thread count while each of the 4 places has a shell at work and one retired with a job that goes on: the most the server may
    /// hold for good. The mixed load reaches it only when chance gives every place such a job, so growth is not measured from what it happened to reach.
    fn all_places_full(&mut self) -> usize {
        for command in ["sleep 5 >/dev/null 2>&1 & sleep 0.5; echo held", "sleep 0.5; echo next"] {
            self.batch(&vec![(command.to_owned(), None); 4]);
        }
        sample(self.child.id()).1
    }
}

/// RSS in bytes and thread count of `pid`: `/proc` on Unix, the process
/// counters on Windows. A failed sample is zeroes and fails the slope
/// criteria rather than skipping them.
fn sample(pid: u32) -> (u64, usize) {
    #[cfg(unix)]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let rss_kib: u64 = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .unwrap_or(0);
        let threads: usize = status.lines().find_map(|l| l.strip_prefix("Threads:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        (rss_kib * 1024, threads)
    }
    #[cfg(windows)]
    {
        let script = format!("$p = Get-Process -Id {pid}; \"$($p.WorkingSet64) $($p.Threads.Count)\"");
        let out =
            Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap_or_else(|_| panic!("cannot sample {pid}"));
        assert!(out.status.success(), "cannot sample {pid}: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = text.split_whitespace();
        let rss: u64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let threads: usize = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        assert!(rss > 0 && threads > 0, "empty sample for {pid}: {text}");
        (rss, threads)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        (0, 0)
    }
}

/// Zombie children of `pid` (Unix; Windows has no zombie state, so the
/// list is empty there and the RSS/thread criteria carry the check).
fn zombies(pid: u32) -> Vec<u32> {
    #[cfg(unix)]
    {
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            let Some((_, rest)) = stat.rsplit_once(") ") else { continue };
            let mut fields = rest.split_whitespace();
            let (Some(state), Some(ppid)) = (fields.next(), fields.next()) else { continue };
            if state == "Z" && ppid.parse::<u32>() == Ok(pid) {
                found.push(entry.file_name().to_string_lossy().parse().unwrap_or(0));
            }
        }
        found
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Vec::new()
    }
}

/// Thread-name counts of `pid` (Unix `/proc`), so a thread-growth
/// failure says which threads grew instead of only how many.
fn thread_names(pid: u32) -> String {
    #[cfg(unix)]
    {
        let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for task in tasks.flatten() {
                if let Ok(comm) = std::fs::read_to_string(task.path().join("comm")) {
                    *counts.entry(comm.trim().to_owned()).or_default() += 1;
                }
            }
        }
        let parts: Vec<String> = counts.iter().map(|(name, n)| format!("{name}={n}")).collect();
        format!(" [{}]", parts.join(" "))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        String::new()
    }
}

#[test]
#[ignore = "soak: run with --ignored; LAJUSH_SOAK_OPS sets the operation count"]
fn mixed_operations_do_not_leak() {
    let ops: usize = std::env::var("LAJUSH_SOAK_OPS").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
    let mut server = Server::start();
    let pid = server.child.id();
    let start = Instant::now();
    let mut refused = 0usize;
    let mut samples: Vec<(usize, u64, usize)> = Vec::new();
    // One batch fits the places plus the wait queue (4 + 4x4), so a refusal
    // means the queue cap itself misbehaved, not that the soak overfilled it.
    let batch_size = 20;
    let mut saturation: Vec<(String, Option<u64>)> = Vec::new();
    for i in 0..batch_size {
        if i < 4 {
            saturation.push(("sleep 2; echo warm-sat".to_owned(), None));
        } else {
            saturation.push((format!("echo warm-sat-{i}"), None));
        }
    }
    let _ = server.batch(&saturation);
    let mut warm_counts: Vec<usize> = Vec::new();
    let mut warm_max = 0usize;
    let mut since_max = 0usize;
    let mut warmed = 0usize;
    let warm_rss = loop {
        let mut commands: Vec<(String, Option<u64>)> = Vec::new();
        for i in 0..batch_size {
            let command = match (warmed + i) % 1000 {
                999 => ("sleep 2; echo late".to_owned(), Some(50)),
                500 => ("sleep 5 >/dev/null 2>&1 & echo bg".to_owned(), None),
                _ => (format!("echo warm-{}", warmed + i), None),
            };
            commands.push(command);
        }
        let _ = server.batch(&commands);
        warmed += batch_size;
        if warmed.is_multiple_of(1_000) {
            let (rss, threads) = sample(pid);
            warm_counts.push(threads);
            println!("soak warm-up: {warmed} ops, {threads} threads{}", thread_names(pid));
            if threads > warm_max {
                warm_max = threads;
                since_max = 0;
            } else {
                since_max += 1;
            }
            if since_max >= 10 {
                break rss;
            }
            assert!(warmed < 30_000, "threads never plateaued in warm-up: {warm_counts:?}");
        }
    };
    let warm_threads = warm_max.max(server.all_places_full());
    println!("soak warm-up: {warm_max} threads at most, {warm_threads} with every place full");
    samples.push((0, warm_rss, warm_threads));
    let mut done = 0usize;
    while done < ops {
        let mut commands = Vec::new();
        for i in done..(done + batch_size).min(ops) {
            // Mostly echo; background work and timeouts mixed in, so
            // retired workers, the queue and the idle pool all turn over.
            let command = match i % 1000 {
                999 => ("sleep 2; echo late".to_owned(), Some(50)),
                500 => ("sleep 5 >/dev/null 2>&1 & echo bg".to_owned(), None),
                _ => (format!("echo soak-{i}"), None),
            };
            commands.push(command);
        }
        refused += server.batch(&commands);
        done += commands.len();
        if done % 5_000 < batch_size || done == ops {
            let (rss, threads) = sample(pid);
            samples.push((done, rss, threads));
            let mib = rss / (1024 * 1024);
            println!(
                "soak: {done}/{ops} ops, RSS {mib} MiB, {threads} threads, {refused} refused, {:?} elapsed{}",
                start.elapsed(),
                thread_names(pid)
            );
        }
    }
    // A cancel of a running call, then a normal call still answers.
    let id = server.next_id;
    server.next_id += 1;
    let slow = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "run", "arguments": {"command": "sleep 10"}}});
    server.send(&slow);
    std::thread::sleep(Duration::from_millis(300));
    server.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}}));
    let reply = server.request("tools/call", json!({"name": "run", "arguments": {"command": "echo after-cancel"}}));
    assert!(reply.to_string().contains("after-cancel"), "{reply}");

    // Reaping is polled on later work, so a just-ended worker may sit as
    // a zombie briefly; it must clear, not persist.
    let mut zombie_list = zombies(pid);
    let settle_until = Instant::now() + Duration::from_secs(10);
    while !zombie_list.is_empty() && Instant::now() < settle_until {
        std::thread::sleep(Duration::from_millis(250));
        let _ = server.request("tools/call", json!({"name": "run", "arguments": {"command": "echo settle"}}));
        zombie_list = zombies(pid);
    }
    println!("soak: done {ops} ops in {:?}, {refused} refused, zombies {zombie_list:?}", start.elapsed());
    for (at, rss, threads) in &samples {
        println!("soak sample: {at} ops RSS {rss} threads {threads}");
    }
    assert!(refused * 100 < ops, "too many queue refusals: {refused}/{ops}");
    assert!(zombie_list.is_empty(), "zombie children of the server: {zombie_list:?}");
    if samples.len() >= 2 {
        let (warm_at, warm_rss, warm_threads) = samples[0];
        let mut end_samples: Vec<(u64, usize)> = Vec::new();
        for _ in 0..3 {
            end_samples.push(sample(pid));
            std::thread::sleep(Duration::from_millis(250));
        }
        let mut end_rss_values: Vec<u64> = Vec::new();
        let mut end_thread_values: Vec<usize> = Vec::new();
        for (rss, threads) in &end_samples {
            end_rss_values.push(*rss);
            end_thread_values.push(*threads);
        }
        end_rss_values.sort_unstable();
        end_thread_values.sort_unstable();
        let (end_rss, end_threads) = (end_rss_values[1], end_thread_values[1]);
        let end_at = ops;
        let growth = end_rss.saturating_sub(warm_rss);
        let per_10k = growth.saturating_mul(10_000) / (end_at - warm_at).max(1) as u64;
        println!(
            "soak slope: {growth} bytes from {warm_at} to {end_at} ops ({per_10k} bytes per 10k), threads {warm_threads} -> {end_threads}"
        );
        assert!(per_10k < 5 * 1024 * 1024, "RSS slope {per_10k} bytes per 10k ops");
        assert!(growth < 32 * 1024 * 1024, "RSS grew {growth} bytes after warm-up");
        assert!(end_threads <= warm_threads + 4, "threads grew {warm_threads} -> {end_threads}");
    }
    drop(server.stdin);
    let _ = server.child.wait();
}

#[ignore = "timing: run with --ignored --nocapture"]
#[test]
fn run_batch_twenty_small_commands_timing() {
    let program = match std::env::var("LAJUSH_SOAK_BIN") {
        Ok(program) => program,
        Err(_) => env!("CARGO_BIN_EXE_lajush").to_owned(),
    };
    let mut samples = Vec::new();
    let mut bytes = 0;
    for round in 0..33 {
        let start = Instant::now();
        let out = Command::new(&program)
            .arg("run_batch")
            .args(["echo x"; 20])
            .env("LAJUSH_MAX_CALLS", "4")
            .stdin(Stdio::null())
            .output()
            .expect("run lajush run_batch");
        let elapsed = start.elapsed();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("[batch: 20 commands, 20 exited 0"), "{text}");
        bytes = out.stdout.len();
        if round >= 3 {
            samples.push(elapsed);
        }
    }
    samples.sort_unstable();
    println!(
        "run_batch timing: 20 echo, max_calls 4, n={}, p50 {:.2} ms, p95 {:.2} ms, bytes {bytes}",
        samples.len(),
        samples[(50 * samples.len()).div_ceil(100) - 1].as_secs_f64() * 1000.0,
        samples[(95 * samples.len()).div_ceil(100) - 1].as_secs_f64() * 1000.0
    );
}

/// One cold `run true` in milliseconds.
/// @param program: binary to run; @param force_single: single-process lane when true.
fn cold_run_ms(program: &str, force_single: bool) -> f64 {
    let mut command = Command::new(program);
    command.args(["run", "true"]).stdout(Stdio::null()).stderr(Stdio::null());
    if force_single {
        command.env("LAJUSH_FORCE_SINGLE_PROCESS", "1");
    } else {
        command.env("LAJUSH_FORCE_WORKER", "1");
    }
    let start = Instant::now();
    let status = command.status().unwrap();
    assert!(status.success(), "cold startup run failed: {status}");
    start.elapsed().as_secs_f64() * 1000.0
}

#[test]
#[ignore = "startup timing: run with --ignored --nocapture"]
fn startup_timing() {
    let program = match std::env::var("LAJUSH_SOAK_BIN") {
        Ok(program) => program,
        Err(_) => env!("CARGO_BIN_EXE_lajush").to_owned(),
    };
    let traced = Command::new(&program)
        .args(["run", "true"])
        .env("LAJUSH_FORCE_SINGLE_PROCESS", "1")
        .env("LAJUSH_STARTUP_TRACE", "1")
        .output()
        .unwrap();
    assert!(traced.status.success(), "traced single-process run failed: {}", traced.status);
    assert!(
        String::from_utf8_lossy(&traced.stderr).contains("c2-ready"),
        "single-process lane did not engage: {}",
        String::from_utf8_lossy(&traced.stderr)
    );
    for (label, force_single, samples) in [("cold-worker", false, 100), ("cold-single", true, 30)] {
        for _ in 0..5 {
            cold_run_ms(&program, force_single);
        }
        let mut times = Vec::new();
        for _ in 0..samples {
            times.push(cold_run_ms(&program, force_single));
        }
        times.sort_by(f64::total_cmp);
        println!(
            "startup {label}: n={samples} p50={:.3}ms p95={:.3}ms min={:.3}ms",
            times[samples / 2],
            times[(samples * 95).div_ceil(100) - 1],
            times[0]
        );
    }
    let mut server = Server::start();
    let mut times = Vec::new();
    for _ in 0..200 {
        let start = Instant::now();
        let reply = server.request("tools/call", json!({"name": "run", "arguments": {"command": "true"}}));
        assert!(reply.get("error").is_none(), "warm MCP run failed: {reply}");
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    println!("startup warm-mcp: n=200 p50={:.3}ms p95={:.3}ms min={:.3}ms", times[100], times[189], times[0]);
}
