//! Decisive probe for PR #2 candidate C-A (run #423): does a child process
//! started while a TCP connection is open keep the peer from seeing EOF
//! after the server closes its copy?
//!
//! Two cases, each on its own listener:
//! 1. `plain_accept`: the server holds only the socket `accept` returned.
//! 2. `cloned_reader`: the server holds the socket plus a `try_clone` of it
//!    as its reader — exactly what `Service::connection` did at 03174cc
//!    (`src/mcp/http.rs:112`).
//!
//! Each case writes a short reply, spawns a child that lives about five
//! seconds while the connection is open, closes the server side, and asks
//! whether the peer sees EOF within two seconds. A case that times out is
//! then re-checked after the child is killed: if EOF follows at once, the
//! child was the holder. Diagnostic for one CI run: remove once the
//! verdict is read. The verdict is in the test name and the panic message,
//! because `cargo test` hides a passing test's output.

use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long the peer waits for EOF after the server closes.
const EOF_WAIT: Duration = Duration::from_secs(2);

/// A child that stays alive past the EOF wait: long enough to hold a
/// socket it inherited, short enough not to stall the suite.
fn long_lived_child() -> Child {
    let mut command = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/c", "ping", "-n", "6", "127.0.0.1"]);
        c
    } else {
        let mut c = Command::new("sleep");
        c.arg("5");
        c
    };
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command.spawn().expect("the probe child spawns")
}

/// Reads until EOF or the read timeout, returning the bytes seen and
/// whether EOF arrived.
fn read_until_eof_or_timeout(peer: &mut TcpStream) -> (Vec<u8>, bool) {
    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        match peer.read(&mut buf) {
            Ok(0) => return (got, true),
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
                return (got, false);
            }
            Err(e) => panic!("the peer read failed: {e}"),
        }
    }
}

struct Outcome {
    bytes: usize,
    eof: bool,
    eof_after_kill: bool,
}

/// One case: accept, spawn a child while the connection is open, write a
/// reply, close the server side, and ask the peer whether EOF arrives.
fn probe(name: &'static str, clone_reader: bool) -> Outcome {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut peer = TcpStream::connect(("127.0.0.1", port)).unwrap();
    peer.set_read_timeout(Some(EOF_WAIT)).unwrap();
    let (server, _) = listener.accept().unwrap();
    let mut reader = clone_reader.then(|| BufReader::new(server.try_clone().unwrap()));
    let mut writer = server;
    let mut child = long_lived_child();
    writer.write_all(b"hello").unwrap();
    drop(reader.take());
    drop(writer);
    let start = Instant::now();
    let (got, eof) = read_until_eof_or_timeout(&mut peer);
    let waited = start.elapsed();
    let mut eof_after_kill = false;
    if !eof {
        let _ = child.kill();
        let _ = child.wait();
        let (more, eof_now) = read_until_eof_or_timeout(&mut peer);
        eof_after_kill = eof_now && got.len() + more.len() == 5;
    } else {
        let _ = child.kill();
        let _ = child.wait();
    }
    eprintln!("EOF-PROBE {name}: bytes={} eof_within_2s={eof} waited={waited:?} eof_after_child_killed={eof_after_kill}", got.len());
    Outcome { bytes: got.len(), eof, eof_after_kill }
}

#[test]
fn a_child_started_while_a_connection_is_open_does_not_hold_it_open() {
    let plain = probe("plain_accept", false);
    let cloned = probe("cloned_reader", true);
    if !cloned.eof {
        panic!(
            "EOF-PROBE VERDICT: C-A CONFIRMED via the cloned reader — the peer got {} bytes but no EOF within 2 s while the child lived, and EOF followed once the child was killed: {}; plain accept EOF: {}",
            cloned.bytes, cloned.eof_after_kill, plain.eof
        );
    }
    if !plain.eof {
        panic!(
            "EOF-PROBE VERDICT: C-A CONFIRMED via the accepted socket — the peer got {} bytes but no EOF within 2 s while the child lived, and EOF followed once the child was killed: {}; cloned reader EOF: {}",
            plain.bytes, plain.eof_after_kill, cloned.eof
        );
    }
    eprintln!("EOF-PROBE VERDICT: C-A DEAD — EOF arrived in both cases (plain and cloned reader)");
}
