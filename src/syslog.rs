// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

//! Minimal syslog sink for ephemeral init environments.
//!
//! Programs expect /dev/log to exist for logging. We provide this socket. Its
//! messages are written to /run/syslog.log. After the handoff appends stop at
//! `MAX_LOG_SIZE`. This file serves as the source of truth for daemon
//! synchronization - wait_for_marker() reads from it to detect when daemons
//! are ready. File-based approach works regardless of log level.

use log::debug;
use nix::poll::{PollFd, PollFlags, PollTimeout};
use once_cell::sync::OnceCell;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Global syslog socket—lazily initialized on first poll().
/// OnceCell ensures thread-safe one-time init. Ephemeral init runs once,
/// no need for reset capability.
static SYSLOG: OnceCell<UnixDatagram> = OnceCell::new();

/// Global log file for daemon synchronization and bounded post-startup diagnostics.
/// Mutex protects concurrent writes from multiple poll() calls.
static LOGFILE: OnceCell<Mutex<File>> = OnceCell::new();

/// Bound socket-error retry delays so callers can recheck deadlines and daemon health.
pub const MAX_POLL_WAIT: Duration = Duration::from_millis(500);

// /run uses guest RAM; daemon readiness checks have finished after handoff.
const MAX_LOG_SIZE: u64 = 16 * 1024 * 1024;

const DEV_LOG: &str = "/dev/log";
const SYSLOG_FILE: &str = "/run/syslog.log";

/// Public path to the syslog file for cross-module access.
pub const SYSLOG_FILE_PATH: &str = SYSLOG_FILE;

/// Create and bind a Unix datagram socket at the given path.
fn bind(path: &Path) -> io::Result<UnixDatagram> {
    let sock = UnixDatagram::bind(path)?;
    // poll and recv are not atomic: a blocking recv could hang.
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// Wait up to `timeout` for the socket to have a message queued.
fn readable(sock: &UnixDatagram, timeout: PollTimeout) -> io::Result<bool> {
    let mut fds = [PollFd::new(sock.as_fd(), PollFlags::POLLIN)];
    nix::poll::poll(&mut fds, timeout).map_err(io::Error::from)?;
    ready(fds[0].revents())
}

/// Interpret poll events. A broken socket is an error, not "no message", so
/// callers back off instead of spinning on a socket that never blocks.
fn ready(revents: Option<PollFlags>) -> io::Result<bool> {
    let revents = revents.unwrap_or_else(PollFlags::empty);
    if revents.contains(PollFlags::POLLIN) {
        return Ok(true);
    }
    if revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
        return Err(io::Error::other(format!("syslog socket poll: {revents:?}")));
    }
    Ok(false)
}

/// Read one message, waiting up to `timeout` for it to arrive.
fn poll_socket(sock: &UnixDatagram, timeout: PollTimeout) -> io::Result<Option<String>> {
    if !readable(sock, timeout)? {
        return Ok(None);
    }

    // Read the message—4KB buffer matches typical syslog max message size
    let mut buf = [0u8; 4096];
    let len = match sock.recv_from(&mut buf) {
        Ok((len, _)) => len,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(e) => return Err(e),
    };
    let msg = String::from_utf8_lossy(&buf[..len]);
    Ok(Some(strip_priority(msg.trim_end()).to_string()))
}

fn socket() -> io::Result<&'static UnixDatagram> {
    SYSLOG.get_or_try_init(|| bind(Path::new(DEV_LOG)))
}

fn logfile() -> io::Result<&'static Mutex<File>> {
    LOGFILE.get_or_try_init(|| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600) // Restrict to owner only
            .open(SYSLOG_FILE)
            .map(Mutex::new)
    })
}

/// Read one message, waiting up to `timeout`. A socket error sleeps out the
/// timeout: no message was consumed, so retrying at once would busy-loop.
fn receive(sock: io::Result<&UnixDatagram>, timeout: Duration) -> io::Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    let wait = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
    sock.and_then(|sock| poll_socket(sock, wait))
        .inspect_err(|_| std::thread::sleep(deadline.saturating_duration_since(Instant::now())))
}

/// Append `msg` as one line. Once the file has reached `limit` nothing more is
/// written, and the write that reaches it is followed by a line saying so, so
/// that a reader can tell a capped log from a quiet one.
fn append(file: &Mutex<File>, msg: &str, limit: Option<u64>) -> io::Result<()> {
    debug!("{msg}");
    let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let reached = |file: &File| -> io::Result<bool> {
        limit.map_or(Ok(false), |limit| Ok(file.metadata()?.len() >= limit))
    };
    if reached(&file)? {
        return Ok(());
    }
    writeln!(file, "{msg}")?;
    if reached(&file)? {
        writeln!(
            file,
            "nvrc: syslog file size limit reached, dropping further messages"
        )?;
    }
    file.flush()
}

/// Poll the global /dev/log socket, appending any message to the log file.
pub fn poll() {
    use crate::macros::ResultExt;
    receive(socket(), Duration::ZERO)
        .and_then(|msg| msg.map_or(Ok(()), |msg| append(logfile()?, &msg, None)))
        .or_panic("syslog poll");
}

/// Best-effort [`poll`] that waits up to `timeout` for a message. Errors are
/// ignored, and a broken socket is slept on, so callers never busy-loop.
pub fn try_poll_for(timeout: Duration) {
    if let Ok(Some(msg)) = receive(socket(), timeout) {
        let _ = logfile().and_then(|file| append(file, &msg, None));
    }
}

/// Drain the syslog socket (bound in `main()` before fork) after agent handoff.
/// Errors must not invoke the inherited VM power-off hook.
pub fn drain(timeout: Option<Duration>) {
    if let Some(sock) = SYSLOG.get() {
        drain_into(sock, logfile().ok(), timeout);
    }
}

fn drain_into(sock: &UnixDatagram, file: Option<&Mutex<File>>, timeout: Option<Duration>) {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    loop {
        let wait = match deadline {
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(remaining) => remaining.min(MAX_POLL_WAIT),
                None => return,
            },
            None => MAX_POLL_WAIT,
        };
        if let (Ok(Some(msg)), Some(file)) = (receive(Ok(sock), wait), file) {
            let _ = append(file, &msg, Some(MAX_LOG_SIZE));
        }
    }
}

/// Strip the syslog priority prefix <N> from a message.
/// Priority levels are noise for us—all messages go to trace!() equally.
/// Example: "<6>hello" → "hello"
fn strip_priority(msg: &str) -> &str {
    msg.strip_prefix('<')
        .and_then(|s| s.find('>').map(|i| &s[i + 1..]))
        .unwrap_or(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use serial_test::serial;
    use std::path::PathBuf;
    use tempfile::TempDir;

    // === strip_priority tests ===

    #[test]
    fn test_strip_priority_normal() {
        assert_eq!(strip_priority("<6>test message"), "test message");
        assert_eq!(strip_priority("<13>another msg"), "another msg");
        assert_eq!(strip_priority("<191>high pri"), "high pri");
    }

    #[test]
    fn test_strip_priority_no_prefix() {
        assert_eq!(strip_priority("no prefix"), "no prefix");
    }

    #[test]
    fn test_strip_priority_edge_cases() {
        assert_eq!(strip_priority("<>empty"), "empty");
        assert_eq!(strip_priority("<6>"), "");
        assert_eq!(strip_priority(""), "");
        assert_eq!(strip_priority("<"), "<");
        assert_eq!(strip_priority("<6"), "<6"); // No closing >
    }

    // === bind tests ===

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_bind_success() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.sock");
        let sock = bind(&path);
        assert!(sock.is_ok());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_bind_nonexistent_dir() {
        let path = Path::new("/nonexistent/dir/test.sock");
        let err = bind(path).unwrap_err();
        // Should fail with "No such file or directory" (ENOENT)
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_bind_already_exists() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.sock");
        let _sock1 = bind(&path).unwrap();
        // Binding again to same path should fail with "Address already in use"
        let err = bind(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    }

    // === poll_socket tests ===

    const NO_WAIT: PollTimeout = PollTimeout::ZERO;

    /// A bound socket; the TempDir guard keeps its path alive.
    fn server() -> (TempDir, PathBuf, UnixDatagram) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.sock");
        let sock = bind(&path).unwrap();
        (tmp, path, sock)
    }

    fn send(path: &Path, msg: &[u8]) {
        UnixDatagram::unbound().unwrap().send_to(msg, path).unwrap();
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_poll_socket_no_data() {
        let (_tmp, _path, sock) = server();
        assert_eq!(poll_socket(&sock, NO_WAIT).unwrap(), None);
    }

    #[rstest]
    #[case::plain("<6>hello world", "hello world")]
    #[case::strips_priority("<3>error message", "error message")]
    #[case::trims_trailing_whitespace("<6>message with newline\n", "message with newline")]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_poll_socket_message(#[case] sent: &str, #[case] expected: &str) {
        let (_tmp, path, sock) = server();
        send(&path, sent.as_bytes());
        assert_eq!(
            poll_socket(&sock, NO_WAIT).unwrap().as_deref(),
            Some(expected)
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_poll_socket_drains_one_message_at_a_time() {
        let (_tmp, path, sock) = server();
        send(&path, b"<6>first");
        send(&path, b"<6>second");

        let drained: Vec<_> = (0..3)
            .map(|_| poll_socket(&sock, NO_WAIT).unwrap())
            .collect();
        assert_eq!(
            drained,
            [Some("first".to_owned()), Some("second".to_owned()), None]
        );
    }

    #[rstest]
    #[case::nothing(None, false)]
    #[case::idle(Some(PollFlags::empty()), false)]
    #[case::message(Some(PollFlags::POLLIN), true)]
    #[case::message_then_hangup(Some(PollFlags::POLLIN | PollFlags::POLLHUP), true)]
    fn test_ready_ok(#[case] revents: Option<PollFlags>, #[case] expected: bool) {
        assert_eq!(ready(revents).unwrap(), expected);
    }

    #[rstest]
    #[case::error(PollFlags::POLLERR)]
    #[case::hangup(PollFlags::POLLHUP)]
    #[case::invalid(PollFlags::POLLNVAL)]
    fn test_ready_broken_socket_is_an_error(#[case] revents: PollFlags) {
        assert!(ready(Some(revents)).is_err());
    }

    // === blocking wait ===

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_poll_socket_times_out_when_idle() {
        let (_tmp, _path, sock) = server();

        let start = Instant::now();
        let result = poll_socket(&sock, PollTimeout::from(50u16)).unwrap();

        assert_eq!(result, None);
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_poll_socket_wakes_when_message_arrives() {
        let (_tmp, path, sock) = server();

        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            send(&path, b"<6>late arrival");
        });

        let start = Instant::now();
        let result = poll_socket(&sock, PollTimeout::from(10_000u16)).unwrap();
        sender.join().unwrap();

        assert_eq!(result.as_deref(), Some("late arrival"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_poll_dev_log() {
        use std::panic;
        // poll() tries to bind /dev/log - may panic if already bound or no permission
        // Just exercise the code path, don't assert success
        let _ = panic::catch_unwind(poll);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "fork/socket syscalls are foreign functions miri cannot emulate"
    )]
    fn test_try_poll_for_swallows_errors() {
        // /dev/log may be foreign (bind fails) or already ours; both must be
        // non-fatal while waiting for a readiness marker.
        try_poll_for(Duration::ZERO);
    }

    fn log_file(tmp: &TempDir) -> (PathBuf, Mutex<File>) {
        let path = tmp.path().join("syslog.log");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        (path, Mutex::new(file))
    }

    fn assert_waited(start: Instant, timeout: Duration) {
        assert!(start.elapsed() >= timeout);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn test_receive_backs_off_after_bind_error() {
        let start = Instant::now();
        let result = receive(
            Err(io::ErrorKind::NotFound.into()),
            Duration::from_millis(100),
        );

        assert!(result.is_err());
        assert_waited(start, Duration::from_millis(100));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Unix socket syscalls cannot be emulated")]
    fn test_receive_backs_off_after_receive_error() {
        use std::os::fd::OwnedFd;

        let sock = UnixDatagram::from(OwnedFd::from(File::open("/dev/null").unwrap()));

        let start = Instant::now();
        assert!(receive(Ok(&sock), Duration::from_millis(100)).is_err());
        assert_waited(start, Duration::from_millis(100));
    }

    // The child inherits the power-off panic hook, so a socket error must
    // neither panic (kata exit 255) nor spin.
    #[test]
    #[cfg_attr(miri, ignore = "Unix socket syscalls cannot be emulated")]
    fn test_drain_into_survives_receive_errors() {
        use std::os::fd::OwnedFd;

        let sock = UnixDatagram::from(OwnedFd::from(File::open("/dev/null").unwrap()));

        let start = Instant::now();
        drain_into(&sock, None, Some(Duration::from_millis(100)));
        assert_waited(start, Duration::from_millis(100));
    }

    // drain_into returns at the deadline with whatever is still queued, and
    // these run next to the fork and exec tests, so leave room for a stall.
    const BURST_DEADLINE: Duration = Duration::from_secs(1);

    #[test]
    #[cfg_attr(miri, ignore = "Unix socket syscalls cannot be emulated")]
    fn test_drain_into_drains_burst() {
        let (tmp, path, sock) = server();
        let (log_path, logfile) = log_file(&tmp);
        for _ in 0..8 {
            send(&path, b"<6>fabric event");
        }

        let start = Instant::now();
        drain_into(&sock, Some(&logfile), Some(BURST_DEADLINE));

        assert_eq!(poll_socket(&sock, NO_WAIT).unwrap(), None);
        assert_eq!(
            std::fs::read_to_string(log_path).unwrap().lines().count(),
            8
        );
        assert_waited(start, BURST_DEADLINE);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Unix socket syscalls cannot be emulated")]
    fn test_drain_into_drains_burst_without_log_file() {
        let (_tmp, path, sock) = server();
        for _ in 0..8 {
            send(&path, b"<6>fabric event");
        }

        drain_into(&sock, None, Some(BURST_DEADLINE));

        assert_eq!(poll_socket(&sock, NO_WAIT).unwrap(), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Unix socket syscalls cannot be emulated")]
    fn test_drain_into_drains_burst_when_log_write_fails() {
        let (_tmp, path, sock) = server();
        let file = OpenOptions::new().write(true).open("/dev/full").unwrap();
        let logfile = Mutex::new(file);
        assert!(append(&logfile, "probe", None).is_err());
        for _ in 0..8 {
            send(&path, b"<6>fabric event");
        }

        drain_into(&sock, Some(&logfile), Some(BURST_DEADLINE));

        assert_eq!(poll_socket(&sock, NO_WAIT).unwrap(), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Unix socket syscalls cannot be emulated")]
    fn test_drain_into_drains_burst_after_log_cap() {
        let (tmp, path, sock) = server();
        let (_log_path, logfile) = log_file(&tmp);
        logfile.lock().unwrap().set_len(MAX_LOG_SIZE).unwrap();
        for _ in 0..8 {
            send(&path, b"<6>fabric event");
        }

        drain_into(&sock, Some(&logfile), Some(BURST_DEADLINE));

        assert_eq!(poll_socket(&sock, NO_WAIT).unwrap(), None);
        assert_eq!(
            logfile.lock().unwrap().metadata().unwrap().len(),
            MAX_LOG_SIZE
        );
    }

    #[test]
    fn test_append_stops_after_the_limit_without_gaps() {
        let tmp = TempDir::new().unwrap();
        let (path, logfile) = log_file(&tmp);

        for msg in ["abc", "defgh", "a long dropped message", "xyz"] {
            append(&logfile, msg, Some(8)).unwrap();
        }

        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "abc\ndefgh\nnvrc: syslog file size limit reached, dropping further messages\n"
        );
    }

    #[test]
    fn test_append_preserves_startup_markers_above_log_cap() {
        let tmp = TempDir::new().unwrap();
        let (_path, logfile) = log_file(&tmp);
        logfile.lock().unwrap().set_len(MAX_LOG_SIZE).unwrap();
        let marker = "Fabric Manager ready";

        append(&logfile, marker, None).unwrap();

        assert_eq!(
            logfile.lock().unwrap().metadata().unwrap().len(),
            MAX_LOG_SIZE + marker.len() as u64 + 1
        );
    }

    // Serialized with the kmsg test that removes and recreates the same file.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "root-gated: require_root re-execs the test binary via sudo, which miri cannot emulate"
    )]
    #[cfg_attr(not(miri), serial)]
    fn test_append_to_syslog_file() {
        crate::test_utils::require_root();
        // Nonce keeps the assertion honest against /run/syslog.log contents
        // accumulated by earlier runs on the same machine.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let marker = format!("<test> append smoke {nonce}");
        append(logfile().unwrap(), &marker, None).unwrap();
        let content = std::fs::read_to_string(SYSLOG_FILE).unwrap();
        assert!(content.contains(&marker));
    }
}
