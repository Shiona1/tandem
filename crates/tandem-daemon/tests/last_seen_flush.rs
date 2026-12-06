//! Headless-primary regression test for REPAIR-PLAN 0.7.
//!
//! `authorize` updates `last_seen_ms` in memory only. The daemon must flush it
//! once at session teardown, so a primary that never opens the GUI still
//! records when a client was last seen across restarts.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-TEST".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config
}

fn secondary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "SECONDARY-TEST".to_string();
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
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    predicate()
}

/// Read the primary's `clients.json` and return the `last_seen_ms` of every
/// record, or `None` when the file is not readable yet.
fn last_seen_values(paths: &Paths) -> Vec<Option<u64>> {
    let Ok(text) = std::fs::read_to_string(paths.clients_file()) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    value
        .get("clients")
        .and_then(|clients| clients.as_array())
        .map(|clients| {
            clients
                .iter()
                .map(|record| record.get("last_seen_ms").and_then(|v| v.as_u64()))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_teardown_flushes_last_seen_ms() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_995;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved_cfg).expect("serialize primary config"),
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
    let listen = primary.listen_port();
    let code = primary.pairing_code().expect("pairing code");

    let mut secondary_cfg = secondary_config();
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = listen;

    // Pairing issues the token with `last_seen_ms: null`; only authentication
    // sets it, and only the teardown flush persists it.
    tandem_daemon::pair(&secondary_cfg, &secondary_paths, "127.0.0.1", listen, &code)
        .await
        .expect("pairing with a code succeeds");

    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");
    assert!(
        wait_for(
            || primary.state().read().peer.is_some(),
            Duration::from_secs(8)
        )
        .await,
        "secondary did not authenticate"
    );

    // End the session; the primary must flush the in-memory `last_seen_ms`.
    secondary.stop().await;
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(5)
        )
        .await,
        "primary did not notice the session ended"
    );
    assert!(
        wait_for(
            || last_seen_values(&primary_paths).iter().any(Option::is_some),
            Duration::from_secs(5)
        )
        .await,
        "last_seen_ms was not persisted on session teardown: {:?}",
        last_seen_values(&primary_paths)
    );

    // A fresh load (what the next process start does) sees the timestamp.
    let store =
        tandem_net::ClientStore::load(primary_paths.clients_file()).expect("clients file reloads");
    let seen = store
        .records()
        .iter()
        .filter_map(|record| record.last_seen_ms)
        .max();
    assert!(seen.is_some(), "no record kept last_seen_ms");
    assert!(seen.unwrap_or(0) > 0, "last_seen_ms must be a real time");

    primary.stop().await;
}
