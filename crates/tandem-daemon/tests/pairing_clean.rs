//! Regression test for the one-time pairing exchange (REPAIR-PLAN 1.4).
//!
//! The secondary pairs with a code, receives a token, sends `Bye` and
//! reconnects with that token. The primary must close the pairing connection
//! without waiting for a `Layout` the client never sends, must log one clean
//! end-of-session line, and must free the single-session slot before the token
//! reconnect arrives.
#![allow(clippy::field_reassign_with_default)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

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

/// Minimal subscriber that keeps the rendered event fields as strings.
#[derive(Clone, Default)]
struct Collector {
    events: Arc<Mutex<Vec<String>>>,
}

impl Subscriber for Collector {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let line = format!(
            "{} {} {}",
            event.metadata().level(),
            event.metadata().target(),
            fields.fields.join(" ")
        );
        if let Ok(mut events) = self.events.lock() {
            events.push(line);
        }
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

#[derive(Default)]
struct Fields {
    fields: Vec<String>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.fields.push(format!("{}={:?}", field.name(), value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields.push(format!("{}={:?}", field.name(), value));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_by_code_closes_cleanly_and_frees_the_slot() {
    let collected = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Collector {
        events: Arc::clone(&collected),
    })
    .expect("no other global subscriber in this test binary");

    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_997;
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

    tandem_daemon::pair(&secondary_cfg, &secondary_paths, "127.0.0.1", listen, &code)
        .await
        .expect("pairing with a code succeeds");

    // The pairing connection must end on its own, well before the old 10 s
    // Layout timeout, with a single `phase="auth"` line and no error field.
    let found = wait_for(
        || {
            collected.lock().is_ok_and(|events| {
                events.iter().any(|event| {
                    event.contains("primary session ended") && event.contains("phase=\"auth\"")
                })
            })
        },
        Duration::from_secs(2),
    )
    .await;
    assert!(
        found,
        "pairing session did not log a final line: {:?}",
        collected.lock().unwrap()
    );

    let events = collected.lock().unwrap().clone();
    let pairing_end = events
        .iter()
        .find(|event| event.contains("primary session ended") && event.contains("phase=\"auth\""))
        .expect("checked above");
    assert!(
        !pairing_end.contains("error="),
        "pairing session reported an error: {pairing_end}"
    );
    assert!(
        pairing_end.contains("session="),
        "final line is missing the session id: {pairing_end}"
    );

    // The slot must already be free: a token session started immediately must
    // not be refused as Busy while the primary finishes the pairing exchange.
    let started = Instant::now();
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
            Duration::from_secs(3)
        )
        .await,
        "token session could not claim the slot after pairing"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the session slot stayed busy for {:?}; pairing did not release it",
        started.elapsed()
    );
    assert_eq!(
        primary.state().read().last_error,
        None,
        "a clean pairing left an error in state"
    );

    secondary.stop().await;
    primary.stop().await;
}
