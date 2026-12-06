//! The download folder is re-read per transfer (GUI edit without reconnecting).
//!
//! `files.download_dir` is editable in the app. A session keeps its own
//! configuration snapshot for limits and behaviour, but the destination folder
//! must follow the file the engine was started with (`--config`), so the next
//! transfer lands in the new folder without a reconnect or a restart.
#![allow(clippy::field_reassign_with_default)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn primary_config(name: &str) -> Config {
    let mut config = Config::default();
    config.device_name = name.to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config
}

fn secondary_config(name: &str) -> Config {
    let mut config = Config::default();
    config.device_name = name.to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
    config
}

async fn wait_for<F>(mut predicate: F, timeout: Duration) -> bool
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    predicate()
}

async fn control(port: u16, token: &str, request: serde_json::Value) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut request = request;
    if let Some(object) = request.as_object_mut() {
        object.insert(
            "token".to_string(),
            serde_json::Value::String(token.to_string()),
        );
    }
    let mut payload = serde_json::to_vec(&request).unwrap();
    payload.push(b'\n');
    stream.write_all(&payload).await.unwrap();
    stream.flush().await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    serde_json::from_str(text.lines().next().unwrap()).unwrap()
}

fn daemon_token(paths: &Paths) -> String {
    std::fs::read_to_string(paths.daemon_token_file())
        .unwrap()
        .trim()
        .to_string()
}

/// First path under `root` whose file name is `name`.
fn find_path(root: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_path(&path, name) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(path);
        }
    }
    None
}

/// Whether any card in `direction` has reached `status`.
///
/// The first transfer's numeric id is an implementation detail of the sender;
/// waiting for "some receive is done" also proves the receiver has released its
/// single transfer slot before the next offer.
fn any_card_is(daemon: &tandem_daemon::Daemon, direction: &str, status: &str) -> bool {
    daemon
        .state()
        .read()
        .transfers
        .iter()
        .any(|transfer| transfer.direction == direction && transfer.status == status)
}

fn peer_addr(daemon: &tandem_daemon::Daemon) -> Option<String> {
    daemon
        .state()
        .read()
        .peer
        .as_ref()
        .map(|peer| peer.addr.clone())
}

/// Send `path` from the primary to the secondary and wait until the secondary
/// has written a file with that name under `download_root`.
async fn send_and_await(
    primary: &tandem_daemon::Daemon,
    token: &str,
    path: &Path,
    download_root: &Path,
    name: &str,
) {
    let response = control(
        primary.control_port(),
        token,
        serde_json::json!({"cmd": "send", "paths": [path.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send of {name} failed: {response}");
    assert!(
        wait_for(
            || find_path(download_root, name).is_some(),
            Duration::from_secs(20)
        )
        .await,
        "{name} did not arrive under {}",
        download_root.display()
    );
    assert!(
        wait_for(
            || any_card_is(primary, "send", "done"),
            Duration::from_secs(10)
        )
        .await,
        "the sender never received the receiver's FileResult: {:?}",
        primary.state().read().transfers
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gui_download_dir_edit_applies_to_the_next_transfer_without_reconnecting() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    // The saved file only needs a valid non-zero port for `Config::load`;
    // the live listener still binds port 0.
    let primary_cfg = primary_config("PRIMARY-DL-LIVE");
    let mut saved_primary = primary_cfg.clone();
    saved_primary.network.port = 25_027;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved_primary).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");

    // The secondary's config file is the one the GUI edits while the session
    // is alive. It deliberately lives outside the data directory: the engine
    // was started with `--config`, so a per-transfer reload must follow this
    // path and not `paths.config_file()`.
    let secondary_config_path = secondary_dir.path().join("portable").join("tandem.toml");
    let mut secondary_cfg = secondary_config("SECONDARY-DL-LIVE");
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = primary.listen_port();
    secondary_cfg
        .save(&secondary_config_path)
        .expect("write secondary config");

    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary.pairing_code(),
        false,
        secondary_config_path.clone(),
    )
    .await
    .expect("secondary starts");

    assert!(
        wait_for(
            || primary.state().read().peer.is_some() && secondary.state().read().peer.is_some(),
            Duration::from_secs(15)
        )
        .await,
        "the pair did not connect: {:?}",
        secondary.state().read().last_error
    );

    let token = daemon_token(&primary_paths);
    let first = primary_dir.path().join("first.bin");
    std::fs::write(&first, b"default folder payload").unwrap();

    // 1. No override yet: the file lands in `<data>/transfers`.
    send_and_await(
        &primary,
        &token,
        &first,
        &secondary_paths.transfers_dir(),
        "first.bin",
    )
    .await;
    assert!(
        find_path(&secondary_paths.transfers_dir(), "first.bin").is_some(),
        "the first transfer must land in the default transfers folder"
    );

    let addr_before = peer_addr(&primary).expect("a live peer before the edit");

    // 2. The user picks a folder in the app; only config.toml changes. This is
    // exactly what the GUI writes while the connection is alive.
    let chosen = secondary_dir.path().join("chosen-downloads");
    let mut edited = Config::load(&secondary_config_path).expect("load secondary config");
    edited.files.download_dir = Some(chosen.clone());
    edited
        .save(&secondary_config_path)
        .expect("save the edited config");

    let second = primary_dir.path().join("second.bin");
    std::fs::write(&second, b"chosen folder payload").unwrap();

    // 3. The next transfer follows the new folder, on the same connection.
    send_and_await(&primary, &token, &second, &chosen, "second.bin").await;
    assert!(
        find_path(&chosen, "second.bin").is_some(),
        "the second transfer did not use the edited download_dir"
    );
    assert!(
        find_path(&secondary_paths.transfers_dir(), "second.bin").is_none(),
        "the second transfer still went to the old default folder"
    );

    // A reconnect would change the primary's accepted peer address (a new
    // ephemeral client port) and restart the sessions. The same address proves
    // the folder change needed no reconnect.
    assert_eq!(
        peer_addr(&primary).as_deref(),
        Some(addr_before.as_str()),
        "the download folder change must not need a new session"
    );

    secondary.stop().await;
    primary.stop().await;
}
