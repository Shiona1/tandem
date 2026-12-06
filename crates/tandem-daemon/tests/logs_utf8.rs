//! Regression test for REPAIR-PLAN 8.2.11 / Q13: the daily log must be strict
//! UTF-8 and keep its level, target and English failure text.
//!
//! The log file is written by the CLI, so this test drives the real `tandem`
//! binary. It only ever builds one process per phase and kills it afterwards;
//! nothing outside a temporary data directory is touched.
//!
//! The binary is taken from `TANDEM_CLI` or, failing that, from the `target`
//! directory the test itself was built into. Building with
//! `cargo test --workspace` produces it; a plain
//! `cargo test -p tandem-daemon --test logs_utf8` needs
//! `cargo build -p tandem-cli` first.
#![allow(clippy::field_reassign_with_default)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tandem_core::config::Config;

/// The log line every process writes before doing anything else.
const STARTUP: &str = "tandem starting";

/// Path of the CLI binary under test.
fn cli_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("TANDEM_CLI") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test executable path");
    // <target>/<profile>/deps/<test>.exe -> <target>/<profile>
    let profile = exe
        .parent()
        .and_then(Path::parent)
        .expect("target profile directory");
    let name = if cfg!(windows) {
        "tandem.exe"
    } else {
        "tandem"
    };
    let candidate = profile.join(name);
    assert!(
        candidate.exists(),
        "{} is missing; build it with `cargo build -p tandem-cli` or set TANDEM_CLI",
        candidate.display()
    );
    candidate
}

/// Kill the process on every exit path, including a failed assertion.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_cli(args: &[&str], data_dir: &Path) -> ChildGuard {
    // `RUST_LOG` would override `logging.level`; drop it so the startup line is
    // guaranteed to be logged at INFO.
    let child = Command::new(cli_binary())
        .args(args)
        .env("TANDEM_DATA_DIR", data_dir)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tandem");
    ChildGuard(child)
}

/// A port the OS just handed out; it is free again for the child.
fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind an ephemeral port");
    listener.local_addr().expect("local addr").port()
}

/// Write a trusted-primary record that points at an unroutable address
/// (TEST-NET-1, RFC 5737). Without a stored peer `connect` stays idle and never
/// tries the network, so the log would miss the failure path this test covers.
fn write_unreachable_credentials(data_dir: &Path) {
    let identity = data_dir.join("identity");
    std::fs::create_dir_all(&identity).expect("identity dir");
    let record = format!(
        concat!(
            r#"{{"version":2,"peers":[{{"device_id":"peer-test","name":"UNREACHABLE","#,
            r#""host":"192.0.2.1","port":24999,"token":"{}","#,
            r#""fingerprint":"SHA256:{}","last_seen_ms":0}}]}}"#
        ),
        "00".repeat(32),
        "ab".repeat(32)
    );
    std::fs::write(identity.join("client.json"), record).expect("write client.json");
}

/// Snapshot of every `tandem.log*` file in `<data>/logs`.
struct LogSnapshot {
    /// Concatenated text; lossy only if `strict_utf8` is false.
    text: String,
    /// True when every byte of every log file is valid UTF-8.
    strict_utf8: bool,
    /// Files that failed the strict check, with the decoding error.
    bad_files: Vec<String>,
}

fn read_logs(data_dir: &Path) -> LogSnapshot {
    let dir = data_dir.join("logs");
    let mut snapshot = LogSnapshot {
        text: String::new(),
        strict_utf8: true,
        bad_files: Vec::new(),
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return snapshot;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with("tandem.log"))
            .unwrap_or(false);
        if !is_log {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        match std::str::from_utf8(&bytes) {
            Ok(text) => snapshot.text.push_str(text),
            Err(error) => {
                snapshot.strict_utf8 = false;
                snapshot
                    .bad_files
                    .push(format!("{}: {error}", path.display()));
                snapshot.text.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }
    snapshot
}

/// Wait until the log contains `needle`. Polling reads the file every 50 ms
/// with a deadline; nothing is spun on.
async fn wait_for_line(data_dir: &Path, needle: &str, timeout: Duration) -> LogSnapshot {
    let start = Instant::now();
    loop {
        let snapshot = read_logs(data_dir);
        if snapshot.text.contains(needle) {
            return snapshot;
        }
        if start.elapsed() >= timeout {
            panic!(
                "the log never contained {needle:?} within {timeout:?}; so far:\n{}",
                snapshot.text
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One process is enough to prove the format; both phases are checked so that
/// a startup line and a failure line are covered by the same assertions.
fn assert_log_contract(snapshot: &LogSnapshot, phase: &str) {
    assert!(
        snapshot.strict_utf8,
        "the {phase} log is not valid UTF-8: {:?}",
        snapshot.bad_files
    );
    assert!(
        !snapshot.text.contains('\u{FFFD}'),
        "the {phase} log contains U+FFFD replacement characters:\n{}",
        snapshot.text
    );
    assert!(
        snapshot.text.contains(" INFO "),
        "the {phase} log lost its level field:\n{}",
        snapshot.text
    );
    assert!(
        snapshot.text.contains("tandem: "),
        "the {phase} log lost the `tandem` target:\n{}",
        snapshot.text
    );
    assert!(
        snapshot.text.contains(STARTUP),
        "the {phase} log has no startup line:\n{}",
        snapshot.text
    );
    let quoted = format!("version=\"{}\"", tandem_core::version::VERSION);
    let bare = format!("version={}", tandem_core::version::VERSION);
    assert!(
        snapshot.text.contains(&quoted) || snapshot.text.contains(&bare),
        "the {phase} startup line lost the version:\n{}",
        snapshot.text
    );
    // Errors are logged in English by design: the OS text is localized and
    // used to arrive as mojibake. Any WARN/ERROR line must stay ASCII.
    for line in snapshot
        .text
        .lines()
        .filter(|line| line.contains(" WARN ") || line.contains(" ERROR "))
    {
        assert!(
            line.is_ascii(),
            "a {phase} warning line contains non-English text: {line}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_are_strict_utf8_and_keep_context() {
    // The shipped logging settings must write a file; the test would otherwise
    // check nothing.
    let defaults = Config::default();
    assert!(
        defaults.logging.file,
        "logging.file must default to true for the daily log to exist"
    );

    // --- Phase 1: `serve` writes the startup line and the listening line. ---
    let serve_dir = tempfile::tempdir().expect("serve temp dir");
    let port = free_port();
    let port_text = port.to_string();
    let serve = spawn_cli(
        &[
            "serve",
            "--mock",
            "--bind",
            "127.0.0.1",
            "--port",
            port_text.as_str(),
        ],
        serve_dir.path(),
    );
    let serve_log = wait_for_line(serve_dir.path(), STARTUP, Duration::from_secs(15)).await;
    assert_log_contract(&serve_log, "serve");
    // The startup line is followed by the daemon's own line, with a target from
    // the daemon crate. This keeps the test honest about a log that stopped
    // after the first record.
    let serve_log = wait_for_line(
        serve_dir.path(),
        "primary listening",
        Duration::from_secs(15),
    )
    .await;
    assert_log_contract(&serve_log, "serve");
    drop(serve);

    // --- Phase 2: `connect` to an unreachable host logs an English warning. ---
    let connect_dir = tempfile::tempdir().expect("connect temp dir");
    write_unreachable_credentials(connect_dir.path());
    let connect = spawn_cli(&["connect", "--mock"], connect_dir.path());
    // The startup line is written before the TCP attempt, so a slow or filtered
    // network cannot make this phase lose its context.
    let startup_log = wait_for_line(connect_dir.path(), STARTUP, Duration::from_secs(15)).await;
    assert_log_contract(&startup_log, "connect");
    // 192.0.2.1 never answers; the connect timeout is 5 s, then the retry loop
    // warns. A 30 s deadline leaves room for a loaded machine without hiding a
    // missing log line behind a short timeout.
    let failure_log = wait_for_line(
        connect_dir.path(),
        "secondary session ended; retrying",
        Duration::from_secs(30),
    )
    .await;
    assert_log_contract(&failure_log, "connect");
    assert!(
        failure_log.text.contains(" WARN "),
        "the failed connect was not logged as a warning:\n{}",
        failure_log.text
    );
    assert!(
        failure_log.text.contains("reason=") && failure_log.text.contains("phase="),
        "the failure line lost its phase/reason context:\n{}",
        failure_log.text
    );
    drop(connect);

    // Nothing left behind: the data directory only holds the temp files.
    for dir in [serve_dir.path(), connect_dir.path()] {
        let logs = read_logs(dir);
        assert!(logs.strict_utf8, "{:?}", logs.bad_files);
    }
}
