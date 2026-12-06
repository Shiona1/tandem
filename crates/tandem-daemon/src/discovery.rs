//! Unauthenticated LAN discovery over UDP.
//!
//! Every daemon answers a small JSON probe and periodically announces itself.
//! Discovery is a hint, not trust: it carries no tokens and nothing here is
//! authenticated. Web links and real trust come from TLS fingerprint pinning at
//! pairing time plus an explicit human confirmation.
//!
//! Wire format (see `docs/CONTROL_API.md`): one JSON object per datagram, at
//! most [`MAX_DATAGRAM`] bytes. Anything larger or malformed is ignored.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tandem_core::config::DiscoveryConfig;
use tandem_proto::PROTOCOL_VERSION;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::credentials::parse_fingerprint;
use crate::state::{now_ms, DiscoveredPeer, SharedState};

/// Magic value that starts every datagram.
pub const MAGIC: &str = "TANDEM";

/// Discovery wire version (independent of the session protocol version).
pub const DISCOVERY_VERSION: u16 = 1;

/// Datagrams larger than this are ignored before any parsing.
pub const MAX_DATAGRAM: usize = 2048;

/// Forget a peer that has been silent for this long.
pub const PEER_TTL: Duration = Duration::from_secs(45);

const PROBE: &[u8] = b"{\"magic\":\"TANDEM\",\"v\":1,\"cmd\":\"discover\"}";

/// Announcement sent by a daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    /// Always `TANDEM`.
    pub magic: String,
    /// Discovery version, currently `1`.
    pub v: u16,
    /// Session protocol version of the sender.
    pub protocol: u16,
    /// Stable device id.
    pub device_id: String,
    /// Friendly name.
    pub name: String,
    /// `primary` or `secondary`.
    pub role: String,
    /// TCP port the sender listens on.
    pub port: u16,
    /// `SHA256:<hex>` of the sender's certificate.
    pub fingerprint: String,
    /// Software version of the sender.
    pub version: String,
}

/// What a datagram meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Datagram {
    /// A probe asking for an announcement.
    Probe,
    /// A peer announcing itself.
    Announcement(Announcement),
    /// Malformed, oversized, our own announcement, or an unknown command.
    Ignored,
}

/// The probe payload used to look for peers.
pub fn probe_bytes() -> &'static [u8] {
    PROBE
}

/// Classify a received datagram.
///
/// `local_device_id` is used to ignore our own announcements. This function is
/// pure: it never sends and never mutates state, which keeps it easy to test.
pub fn classify(bytes: &[u8], local_device_id: &str) -> Datagram {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM {
        return Datagram::Ignored;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Datagram::Ignored;
    };
    if value.get("magic").and_then(|v| v.as_str()) != Some(MAGIC) {
        return Datagram::Ignored;
    }
    if value.get("v").and_then(|v| v.as_u64()) != Some(DISCOVERY_VERSION as u64) {
        return Datagram::Ignored;
    }
    if value.get("cmd").and_then(|v| v.as_str()) == Some("discover") {
        return Datagram::Probe;
    }
    match parse_announcement_value(&value, local_device_id) {
        Some(announcement) => Datagram::Announcement(announcement),
        None => Datagram::Ignored,
    }
}

/// Parse an announcement datagram, returning `None` for anything invalid or
/// coming from `local_device_id`.
pub fn parse_announcement(bytes: &[u8], local_device_id: &str) -> Option<Announcement> {
    match classify(bytes, local_device_id) {
        Datagram::Announcement(announcement) => Some(announcement),
        _ => None,
    }
}

fn parse_announcement_value(
    value: &serde_json::Value,
    local_device_id: &str,
) -> Option<Announcement> {
    let announcement: Announcement = match serde_json::from_value(value.clone()) {
        Ok(announcement) => announcement,
        Err(error) => {
            debug!(%error, "ignoring a malformed discovery announcement");
            return None;
        }
    };
    if announcement.protocol != PROTOCOL_VERSION {
        // Loud on purpose: an old binary on the LAN is a support question, not
        // background noise. Only the number is logged; everything else in the
        // datagram is unauthenticated.
        warn!(
            protocol = announcement.protocol,
            expected = PROTOCOL_VERSION,
            "ignoring a discovery announcement from an incompatible protocol version"
        );
        return None;
    }
    if !valid_id(&announcement.device_id)
        || announcement.device_id == local_device_id
        || !valid_name(&announcement.name)
        || !matches!(announcement.role.as_str(), "primary" | "secondary")
        // A secondary does not accept connections, so it advertises port 0.
        // Any other zero port is invalid: only a primary can be dialled.
        || (announcement.port == 0 && announcement.role != "secondary")
        || parse_fingerprint(&announcement.fingerprint).is_none()
        || !valid_version(&announcement.version)
    {
        debug!("ignoring an invalid discovery announcement");
        return None;
    }
    Some(announcement)
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn valid_name(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 64
        && !value.chars().any(|c| c.is_control())
}

fn valid_version(value: &str) -> bool {
    !value.is_empty() && value.len() <= 32 && !value.chars().any(|c| c.is_control())
}

/// Fixed identity of the local daemon, advertised in every announcement.
#[derive(Debug, Clone)]
pub struct DiscoveryInfo {
    /// Stable device id.
    pub device_id: String,
    /// Friendly name.
    pub name: String,
    /// `primary` or `secondary`.
    pub role: &'static str,
    /// Advertised TCP port.
    pub tcp_port: u16,
    /// `SHA256:<hex>` of the local certificate.
    pub fingerprint: String,
    /// Local software version.
    pub version: String,
}

impl DiscoveryInfo {
    fn announcement(&self) -> Announcement {
        Announcement {
            magic: MAGIC.to_string(),
            v: DISCOVERY_VERSION,
            protocol: PROTOCOL_VERSION,
            device_id: self.device_id.clone(),
            name: self.name.clone(),
            role: self.role.to_string(),
            port: self.tcp_port,
            fingerprint: self.fingerprint.clone(),
            version: self.version.clone(),
        }
    }
}

/// Bind the discovery socket, answer probes and announce on a timer.
///
/// Returns the bound UDP port. The task stops with `shutdown`.
pub async fn start(
    config: &DiscoveryConfig,
    info: DiscoveryInfo,
    state: SharedState,
    broadcasts: Vec<IpAddr>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<u16> {
    let socket = UdpSocket::bind(("0.0.0.0", config.port)).await?;
    let bound = socket.local_addr()?.port();
    // Best effort: broadcast may be blocked by policy.
    if let Err(error) = socket.set_broadcast(true) {
        debug!(%error, "cannot enable UDP broadcast");
    }
    let socket = Arc::new(socket);
    let payload = Arc::new(
        serde_json::to_vec(&info.announcement())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
    );
    let info = Arc::new(info);
    let destination_port = if config.port == 0 { bound } else { config.port };
    let broadcast = config.broadcast;
    let interval = Duration::from_secs(config.announce_interval_secs.max(1));

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut buffer = [0u8; MAX_DATAGRAM + 1];
        loop {
            tokio::select! {
                _ = wait_shutdown(&mut shutdown) => break,
                received = socket.recv_from(&mut buffer) => match received {
                    Ok((len, source)) => {
                        match classify(&buffer[..len], &info.device_id) {
                            Datagram::Probe => {
                                if let Err(error) = send_to(&socket, &payload, source).await {
                                    debug!(%error, "cannot answer discovery probe");
                                }
                            }
                            Datagram::Announcement(announcement) => {
                                observe(&state, announcement, source.ip());
                            }
                            Datagram::Ignored => {}
                        }
                    }
                    Err(error) => {
                        debug!(%error, "discovery socket read failed");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                },
                _ = tick.tick() => {
                    prune(&state);
                    if broadcast {
                        let mut target_ips = vec![IpAddr::from([255, 255, 255, 255])];
                        for ip in &broadcasts {
                            if !target_ips.contains(ip) {
                                target_ips.push(*ip);
                            }
                        }
                        for ip in target_ips {
                            let target = SocketAddr::new(ip, destination_port);
                            // Ask first so a newly started peer answers
                            // immediately, then announce ourselves. Directed
                            // broadcasts are required on Windows with VPN/WSL
                            // adapters: 255.255.255.255 may leave the wrong NIC.
                            if let Err(error) = send_to(&socket, probe_bytes(), target).await {
                                debug!(%ip, %error, "cannot broadcast discovery probe");
                            }
                            if let Err(error) = send_to(&socket, &payload, target).await {
                                debug!(%ip, %error, "cannot broadcast announcement");
                            }
                        }
                    }
                    let targets: Vec<SocketAddr> = state
                        .read()
                        .discovered
                        .iter()
                        .filter_map(|peer| {
                            peer.host
                                .parse::<IpAddr>()
                                .ok()
                                .map(|ip| SocketAddr::new(ip, destination_port))
                        })
                        .collect();
                    for target in targets {
                        let _ = send_to(&socket, &payload, target).await;
                    }
                }
            }
        }
        debug!("discovery stopped");
    });

    Ok(bound)
}

async fn send_to(socket: &UdpSocket, payload: &[u8], target: SocketAddr) -> std::io::Result<()> {
    socket.send_to(payload, target).await.map(|_| ())
}

fn observe(state: &SharedState, announcement: Announcement, source_ip: IpAddr) {
    let host = source_ip.to_string();
    let now = now_ms();
    let mut state = state.write();
    if let Some(existing) = state
        .discovered
        .iter_mut()
        .find(|peer| peer.device_id == announcement.device_id)
    {
        existing.name = announcement.name;
        existing.role = announcement.role;
        existing.host = host;
        existing.port = announcement.port;
        existing.fingerprint = announcement.fingerprint;
        existing.version = announcement.version;
        existing.last_seen_ms = now;
        return;
    }
    state.discovered.push(DiscoveredPeer {
        device_id: announcement.device_id,
        name: announcement.name,
        role: announcement.role,
        host,
        port: announcement.port,
        fingerprint: announcement.fingerprint,
        version: announcement.version,
        last_seen_ms: now,
        trusted: false,
        pairing_open: true,
    });
}

fn prune(state: &SharedState) {
    let now = now_ms();
    let ttl_ms = PEER_TTL.as_millis() as u64;
    state
        .write()
        .discovered
        .retain(|peer| now.saturating_sub(peer.last_seen_ms) < ttl_ms);
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    match shutdown.changed().await {
        Ok(()) => *shutdown.borrow(),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(device_id: &str) -> Announcement {
        Announcement {
            magic: MAGIC.to_string(),
            v: DISCOVERY_VERSION,
            protocol: PROTOCOL_VERSION,
            device_id: device_id.to_string(),
            name: "DESKTOP-B".to_string(),
            role: "secondary".to_string(),
            port: 24_800,
            fingerprint: format!("SHA256:{}", "ab".repeat(32)),
            version: "0.2.0".to_string(),
        }
    }

    fn encode(announcement: &Announcement) -> Vec<u8> {
        serde_json::to_vec(announcement).unwrap()
    }

    #[test]
    fn probe_is_classified() {
        assert_eq!(classify(probe_bytes(), "self"), Datagram::Probe);
    }

    #[test]
    fn announcement_roundtrip() {
        let encoded = encode(&announcement("other"));
        let parsed = parse_announcement(&encoded, "self").expect("valid announcement");
        assert_eq!(parsed, announcement("other"));
        assert!(String::from_utf8_lossy(&encoded).contains("\"magic\":\"TANDEM\""));
    }

    #[test]
    fn own_announcement_is_ignored() {
        let encoded = encode(&announcement("self"));
        assert_eq!(classify(&encoded, "self"), Datagram::Ignored);
        assert!(parse_announcement(&encoded, "self").is_none());
    }

    #[test]
    fn malformed_datagrams_are_ignored() {
        let cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"not json".to_vec(),
            b"{}".to_vec(),
            b"{\"magic\":\"OTHER\",\"v\":1,\"cmd\":\"discover\"}".to_vec(),
            b"{\"magic\":\"TANDEM\",\"v\":2,\"cmd\":\"discover\"}".to_vec(),
            b"{\"magic\":\"TANDEM\",\"v\":1,\"cmd\":\"hello\"}".to_vec(),
            br#"{"magic":"TANDEM","v":1,"protocol":4,"device_id":"bad id","name":"x","role":"primary","port":24800,"fingerprint":"SHA256:00","version":"1"}"#.to_vec(),
            br#"{"magic":"TANDEM","v":1,"protocol":4,"device_id":"ok","name":"x","role":"router","port":24800,"fingerprint":"SHA256:00","version":"1"}"#.to_vec(),
            br#"{"magic":"TANDEM","v":1,"protocol":4,"device_id":"ok","name":"x","role":"primary","port":0,"fingerprint":"SHA256:00","version":"1"}"#.to_vec(),
            br#"{"magic":"TANDEM","v":1,"protocol":4,"device_id":"ok","name":"x","role":"primary","port":24800,"fingerprint":"nope","version":"1"}"#.to_vec(),
        ];
        for case in cases {
            assert_eq!(
                classify(&case, "self"),
                Datagram::Ignored,
                "should ignore {:?}",
                String::from_utf8_lossy(&case)
            );
        }
    }

    #[test]
    fn oversized_datagram_is_ignored_before_parsing() {
        let mut bytes = encode(&announcement("other"));
        bytes.resize(MAX_DATAGRAM + 1, b' ');
        assert_eq!(classify(&bytes, "self"), Datagram::Ignored);
    }

    #[test]
    fn foreign_protocol_is_ignored() {
        let mut value = announcement("other");
        value.protocol = PROTOCOL_VERSION + 1;
        assert_eq!(classify(&encode(&value), "self"), Datagram::Ignored);
    }

    #[test]
    fn only_a_secondary_may_advertise_port_zero() {
        let mut secondary = announcement("other");
        secondary.role = "secondary".to_string();
        secondary.port = 0;
        let parsed =
            parse_announcement(&encode(&secondary), "self").expect("a secondary has no endpoint");
        assert_eq!(parsed.port, 0);

        let mut primary = announcement("other");
        primary.role = "primary".to_string();
        primary.port = 0;
        assert!(
            parse_announcement(&encode(&primary), "self").is_none(),
            "a primary must advertise the port it listens on"
        );
    }

    #[test]
    fn observe_upserts_and_keeps_local_flags() {
        let state: SharedState = Arc::new(parking_lot::RwLock::new(crate::state::AppState::new(
            "primary", "PC", "mock",
        )));
        observe(
            &state,
            announcement("other"),
            IpAddr::from([192, 168, 1, 20]),
        );
        {
            let mut guard = state.write();
            assert_eq!(guard.discovered.len(), 1);
            guard.discovered[0].trusted = true;
            guard.discovered[0].pairing_open = false;
        }
        observe(
            &state,
            announcement("other"),
            IpAddr::from([192, 168, 1, 21]),
        );
        let guard = state.read();
        assert_eq!(guard.discovered.len(), 1);
        assert_eq!(guard.discovered[0].host, "192.168.1.21");
        assert!(guard.discovered[0].trusted);
        assert!(!guard.discovered[0].pairing_open);
    }

    #[tokio::test]
    async fn answers_a_probe_on_loopback() {
        let state: SharedState = Arc::new(parking_lot::RwLock::new(crate::state::AppState::new(
            "primary", "PC", "mock",
        )));
        let mut config = DiscoveryConfig::default();
        config.enabled = true;
        config.port = 0;
        config.announce_interval_secs = 3600;
        config.broadcast = false;
        let info = DiscoveryInfo {
            device_id: "local-id".to_string(),
            name: "PC".to_string(),
            role: "primary",
            tcp_port: 24_800,
            fingerprint: format!("SHA256:{}", "cd".repeat(32)),
            version: "0.2.0".to_string(),
        };
        let (_tx, rx) = watch::channel(false);
        let port = start(&config, info, Arc::clone(&state), Vec::new(), rx)
            .await
            .unwrap();

        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        probe.set_broadcast(true).ok();
        probe
            .send_to(probe_bytes(), ("127.0.0.1", port))
            .await
            .unwrap();
        let mut buffer = [0u8; MAX_DATAGRAM + 1];
        let (len, from) =
            tokio::time::timeout(Duration::from_secs(2), probe.recv_from(&mut buffer))
                .await
                .expect("no reply from the discovery listener")
                .unwrap();
        assert_eq!(from.port(), port);
        let announcement = parse_announcement(&buffer[..len], "someone-else").unwrap();
        assert_eq!(announcement.device_id, "local-id");
        assert_eq!(announcement.port, 24_800);
        assert_eq!(announcement.protocol, PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn records_peer_announcements_and_ignores_its_own() {
        let state: SharedState = Arc::new(parking_lot::RwLock::new(crate::state::AppState::new(
            "primary", "PC", "mock",
        )));
        let mut config = DiscoveryConfig::default();
        config.enabled = true;
        config.port = 0;
        config.announce_interval_secs = 3600;
        config.broadcast = false;
        let info = DiscoveryInfo {
            device_id: "local-id".to_string(),
            name: "PC".to_string(),
            role: "primary",
            tcp_port: 24_800,
            fingerprint: format!("SHA256:{}", "cd".repeat(32)),
            version: "0.2.0".to_string(),
        };
        let (_tx, rx) = watch::channel(false);
        let port = start(&config, info, Arc::clone(&state), Vec::new(), rx)
            .await
            .unwrap();

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = ("127.0.0.1", port);

        // Our own announcement must not appear in the list.
        sender
            .send_to(&encode(&announcement("local-id")), target)
            .await
            .unwrap();
        // A peer's announcement must.
        sender
            .send_to(&encode(&announcement("peer-id")), target)
            .await
            .unwrap();

        let recorded = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !state.read().discovered.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(recorded.is_ok(), "the listener did not record the peer");
        let guard = state.read();
        assert_eq!(guard.discovered.len(), 1);
        assert_eq!(guard.discovered[0].device_id, "peer-id");
        assert_eq!(guard.discovered[0].host, "127.0.0.1");
        assert_eq!(guard.discovered[0].role, "secondary");
    }
}
