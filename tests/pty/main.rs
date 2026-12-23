//! Pty-driven integration tests.
//!
//! These tests cover the interactive raw-mode paths in `client::attach()`
//! that the protocol-level integration harness can't exercise: the welcome
//! banner, the `Ctrl+a d` / `Ctrl+a k` keystroke state machine, and the
//! `Ctrl+a Ctrl+a` literal-passthrough escape.
//!
//! The test process spawns `keep-running run -- ...` with a pty as its
//! controlling terminal, drives keystrokes by writing to the master, and
//! reads the binary's output (banner + program output) from the master.

mod harness;

use harness::PtySession;
use std::time::Duration;

fn binary_path() -> String {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_keep-running") {
        return p;
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set");
    std::path::PathBuf::from(manifest_dir)
        .join("target")
        .join("debug")
        .join("keep-running")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn ctrl_a_d_detaches_and_leaves_daemon_running() {
    let mut session =
        PtySession::spawn(&binary_path(), &["run", "--", "sleep", "30"]).expect("spawn");

    session
        .wait_for("attached to", Duration::from_secs(5))
        .expect("welcome banner");

    let daemon_pid = session
        .daemon_pid()
        .expect("daemon pid should be in session file once attached");
    assert!(
        pid_alive(daemon_pid),
        "daemon should be alive while attached"
    );

    session.write(b"\x01d").expect("send Ctrl+a d");

    session
        .wait_for("detached from", Duration::from_secs(5))
        .expect("detach banner");

    let status = session
        .wait_exit(Duration::from_secs(5))
        .expect("client should exit after detach");
    assert!(
        status.success(),
        "client exit should be clean: {:?}",
        status
    );

    // Detach must leave the daemon alive so we can reattach.
    assert!(
        pid_alive(daemon_pid),
        "daemon should still be running after detach"
    );

    // Manual cleanup since detach left the daemon behind.
    unsafe {
        libc::kill(daemon_pid, libc::SIGTERM);
    }
}

#[test]
fn ctrl_a_k_kills_session() {
    let mut session =
        PtySession::spawn(&binary_path(), &["run", "--", "sleep", "30"]).expect("spawn");

    session
        .wait_for("attached to", Duration::from_secs(5))
        .expect("welcome banner");

    let daemon_pid = session.daemon_pid().expect("daemon pid");

    session.write(b"\x01k").expect("send Ctrl+a k");

    session
        .wait_for("killed", Duration::from_secs(5))
        .expect("kill banner");

    let status = session
        .wait_exit(Duration::from_secs(5))
        .expect("client should exit after kill");
    assert!(
        status.success(),
        "client exit should be clean: {:?}",
        status
    );

    // The daemon was sent SIGHUP; give it a moment to die.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pid_alive(daemon_pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !pid_alive(daemon_pid),
        "daemon should be gone after Ctrl+a k"
    );
}

#[test]
fn ctrl_a_ctrl_a_passes_through_literal_byte() {
    // `cat -v` echoes \x01 as the visible string `^A`. If the client
    // intercepted the second \x01 (treating it as a fresh prefix) we'd
    // never see it round-trip back through the daemon's pty.
    let mut session =
        PtySession::spawn(&binary_path(), &["run", "--", "cat", "-v"]).expect("spawn");

    session
        .wait_for("attached to", Duration::from_secs(5))
        .expect("welcome banner");

    // Two literal Ctrl+A bytes (the client should fold these into one byte
    // sent to the child) followed by newline so `cat` flushes its line.
    session
        .write(b"\x01\x01\n")
        .expect("send doubled Ctrl+a + newline");

    session
        .wait_for("^A", Duration::from_secs(5))
        .expect("cat -v should echo ^A from a passed-through Ctrl+a");

    // Clean up: detach so the daemon doesn't linger past the test.
    let daemon_pid = session.daemon_pid().expect("daemon pid");
    session.write(b"\x01d").expect("send Ctrl+a d");
    let _ = session.wait_exit(Duration::from_secs(5));
    unsafe {
        libc::kill(daemon_pid, libc::SIGTERM);
    }
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

const PATIENCE: Duration = Duration::from_secs(10);

#[test]
fn connect_starts_a_session_then_attaches_to_the_same_one() {
    let mut first = PtySession::connect(
        &binary_path(),
        &["sh", "-c", "printf 'start\\007\\033[c'; exec cat"],
    )
    .expect("spawn");
    first.wait_for("start", PATIENCE).expect("output");
    let pid = first.daemon_pid().expect("daemon pid");
    first.write(b"typed-before\n").expect("write");
    first.wait_for("typed-before", PATIENCE).expect("echo");
    first.hang_up();
    assert!(pid_alive(pid), "the session outlives its connection");

    let mut second = first
        .connect_again(&binary_path(), &["sh", "-c", "echo not-this"])
        .expect("spawn");
    second.wait_for("typed-before", PATIENCE).expect("history");
    assert_eq!(second.daemon_pid(), Some(pid), "the same session");
    second.write(b"typed-after\n").expect("write");
    second
        .wait_for("typed-after", PATIENCE)
        .expect("still alive");

    let out = second.output();
    assert!(out.starts_with(b"\x1b[3J\x1bc"), "history starts afresh");
    assert_eq!(count(&out, b"not-this"), 0);
    assert_eq!(count(&out, b"\x07"), 0, "old bells stay silent");
    assert_eq!(count(&out, b"\x1b[c"), 0, "old questions stay unasked");
    assert_eq!(count(&out, b"attached to"), 0, "no banner");
    // A question asked live still reaches the terminal.
    assert_eq!(count(&first.output(), b"\x1b[c"), 1);
}

#[test]
fn connect_passes_ctrl_a_through() {
    let mut session = PtySession::connect(&binary_path(), &["cat", "-v"]).expect("spawn");
    // Not a detach: both keys reach the program.
    std::thread::sleep(Duration::from_millis(500));
    session.write(b"\x01d\n").expect("write");
    session.wait_for("^Ad", PATIENCE).expect("both keys");
}

#[test]
fn connect_says_when_the_session_ended_and_when_it_was_taken() {
    let mut first =
        PtySession::connect(&binary_path(), &["sh", "-c", "echo ready; exec cat"]).expect("spawn");
    first.wait_for("ready", PATIENCE).expect("started");
    first.write(b"one\n").expect("write");
    first.wait_for("one", PATIENCE).expect("echo");

    let mut second = first
        .connect_again(&binary_path(), &["cat"])
        .expect("spawn");
    second.wait_for("one", PATIENCE).expect("history");
    let status = first.wait_exit(PATIENCE).expect("the first client stops");
    assert_eq!(status.code(), Some(3), "taken by another client");

    second.write(b"\x04").expect("end of file ends cat");
    let status = second.wait_exit(PATIENCE).expect("the session ended");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn connect_replaces_a_session_that_did_not_survive_a_reboot() {
    let mut first =
        PtySession::connect(&binary_path(), &["sh", "-c", "echo ready; exec cat"]).expect("spawn");
    first.wait_for("ready", PATIENCE).expect("started");
    first.write(b"old\n").expect("write");
    first.wait_for("old", PATIENCE).expect("echo");
    let pid = first.daemon_pid().expect("daemon pid");
    // A reboot leaves the record, no socket, and a pid something else may have.
    let record = std::fs::read_to_string(first.session_file()).expect("record");
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let _ = first.wait_exit(PATIENCE);
    std::fs::write(
        first.session_file(),
        record.replace(&pid.to_string(), &std::process::id().to_string()),
    )
    .expect("write record");
    let _ = std::fs::remove_file(first.socket_file());

    let second = first
        .connect_again(&binary_path(), &["sh", "-c", "echo fresh; exec cat"])
        .expect("spawn");
    second.wait_for("fresh", PATIENCE).expect("a new session");
}

#[test]
fn connecting_twice_at_once_starts_one_session() {
    let command = ["sh", "-c", "echo pid-$$-; exec cat"];
    let first = PtySession::connect(&binary_path(), &command).expect("spawn");
    let second = first
        .connect_again(&binary_path(), &command)
        .expect("spawn");
    first.wait_for("pid-", PATIENCE).expect("started");
    second.wait_for("pid-", PATIENCE).expect("attached");
    let pid = |session: &PtySession| {
        let text = String::from_utf8_lossy(&session.output()).into_owned();
        let from = text.find("pid-").unwrap() + 4;
        text[from..].split('-').next().unwrap().to_string()
    };
    assert_eq!(pid(&first), pid(&second));
}

#[test]
fn a_large_paste_arrives_whole() {
    // The program starts reading late, so the paste overruns the pty's own buffer.
    let mut session = PtySession::connect(
        &binary_path(),
        &[
            "sh",
            "-c",
            "stty raw -echo; echo ready; sleep 1; head -c 200000 | cksum",
        ],
    )
    .expect("spawn");
    session.wait_for("ready", PATIENCE).expect("ready");
    let paste: Vec<u8> = (0..200_000u32).map(|i| b'a' + (i % 23) as u8).collect();
    let expected = {
        use std::io::Write;
        let mut child = std::process::Command::new("cksum")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("cksum");
        child.stdin.take().unwrap().write_all(&paste).unwrap();
        let out = child.wait_with_output().unwrap().stdout;
        String::from_utf8(out).unwrap().trim().to_string()
    };
    session.write(&paste).expect("paste");
    session.wait_for(&expected, PATIENCE).expect("every byte");
}

#[test]
fn output_during_a_replay_arrives_once_and_in_order() {
    let mut first = PtySession::connect(
        &binary_path(),
        &[
            "sh",
            "-c",
            "i=0; while [ $i -lt 60000 ]; do echo line-$i; i=$((i+1)); done; echo finished; exec cat",
        ],
    )
    .expect("spawn");
    first.wait_for("line-15000\r", PATIENCE).expect("output");
    first.hang_up();
    let second = first
        .connect_again(&binary_path(), &["cat"])
        .expect("spawn");
    second
        .wait_for("finished", Duration::from_secs(60))
        .expect("all of it");
    let text = String::from_utf8_lossy(&second.output()).into_owned();
    let mut last = None;
    for line in text.lines().skip(1) {
        // macOS writes a newline's \r twice when the pty fills up between it and the \n.
        let Some(n) = line
            .trim_end_matches('\r')
            .strip_prefix("line-")
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if let Some(last) = last {
            assert_eq!(n, last + 1, "line-{n} followed line-{last}");
        }
        last = Some(n);
    }
    assert_eq!(last, Some(59_999));
}

fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}
