//! Persistent self-signed server identity.

use std::path::Path;

use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
use tandem_core::paths::Paths;
use tracing::{debug, info, warn};

use crate::{describe_io, fingerprint_hex, NetError, Result};

/// Server certificate and private key, loaded from or created in `identity/`.
#[derive(Clone)]
pub struct Identity {
    /// PEM-encoded certificate.
    pub cert_pem: String,
    /// PEM-encoded private key.
    pub key_pem: String,
    /// DER-encoded certificate.
    pub cert_der: Vec<u8>,
    /// SHA-256 of `cert_der`.
    pub fingerprint: [u8; 32],
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint_hex())
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// Load the identity from disk, generating a new one on first use.
    ///
    /// A new identity is generated only when *both* files are absent (first
    /// run, or immediately after an explicit [`Identity::rotate`]). With only
    /// one of the pair present, or a file that does not parse, this returns an
    /// error and leaves the files untouched: regenerating silently would leave
    /// every paired peer pinned to the old certificate, which shows up only as
    /// an unexplained TLS handshake failure on the other machine.
    pub fn load_or_create(paths: &Paths) -> Result<Self> {
        let cert_path = paths.cert_file();
        let key_path = paths.key_file();
        let cert_exists = cert_path.exists();
        let key_exists = key_path.exists();
        if cert_exists && key_exists {
            let identity = Self::load_pair(&cert_path, &key_path)?;
            debug!(
                fingerprint = %identity.fingerprint_hex(),
                "loaded the existing server identity"
            );
            return Ok(identity);
        }
        if !cert_exists && !key_exists {
            let identity = Self::generate_to(&cert_path, &key_path)?;
            info!(
                fingerprint = %identity.fingerprint_hex(),
                "generated a new server identity on first use; peers must pair against this fingerprint"
            );
            return Ok(identity);
        }
        Err(NetError::Identity(format!(
            "identity is incomplete: cert.pem {}, key.pem {}; restore the pair or rotate deliberately (delete both files, or run `tandem rotate`)",
            if cert_exists { "exists" } else { "is missing" },
            if key_exists { "exists" } else { "is missing" },
        )))
    }

    /// Read and validate an existing certificate/key pair.
    fn load_pair(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let cert_pem = std::fs::read_to_string(cert_path).map_err(|e| {
            NetError::Identity(format!(
                "cannot read cert: {}",
                describe_io("reading the certificate", &e)
            ))
        })?;
        let key_pem = std::fs::read_to_string(key_path).map_err(|e| {
            NetError::Identity(format!(
                "cannot read key: {}",
                describe_io("reading the private key", &e)
            ))
        })?;
        Self::from_pem(cert_pem, key_pem).map_err(|error| match error {
            NetError::Identity(reason) => NetError::Identity(format!(
                "identity is corrupt: {reason}; restore the pair or rotate deliberately"
            )),
            other => other,
        })
    }

    /// Generate a fresh identity and write it to disk.
    pub fn generate_to(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let key = KeyPair::generate()
            .map_err(|e| NetError::Identity(format!("cannot generate key: {e}")))?;

        let mut params = CertificateParams::new(vec!["tandem.local".to_string()])
            .map_err(|e| NetError::Identity(format!("invalid certificate params: {e}")))?;
        params.is_ca = rcgen::IsCa::NoCa;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Tandem");
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(1);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(3650);

        let cert = params
            .self_signed(&key)
            .map_err(|e| NetError::Identity(format!("cannot self-sign certificate: {e}")))?;

        let cert_pem = cert.pem();
        let key_pem = key.serialize_pem();

        std::fs::write(cert_path, &cert_pem).map_err(|e| {
            NetError::Identity(format!(
                "cannot write certificate: {}",
                describe_io("writing the certificate", &e)
            ))
        })?;
        std::fs::write(key_path, &key_pem).map_err(|e| {
            // Do not leave half an identity behind: a lone certificate now
            // means "restore or rotate", a confusing state after a failed
            // first run. Removing it lets the next start generate cleanly.
            if let Err(remove_error) = std::fs::remove_file(cert_path) {
                debug!(
                    error = %describe_io("removing the half-written certificate", &remove_error),
                    "cannot clean up after a failed identity write"
                );
            }
            NetError::Identity(format!(
                "cannot write private key: {}",
                describe_io("writing the private key", &e)
            ))
        })?;

        Self::from_pem(cert_pem, key_pem)
    }

    /// Build from PEM strings.
    ///
    /// Both PEM blocks are parsed here, so a truncated or corrupted file fails
    /// at load time with a clear message instead of during the TLS handshake.
    pub fn from_pem(cert_pem: String, key_pem: String) -> Result<Self> {
        let cert_der = parse_first_cert(cert_pem.as_bytes())?;
        validate_private_key(key_pem.as_bytes())?;
        let fingerprint = tandem_core::clipboard::sha256(&cert_der);
        Ok(Self {
            cert_pem,
            key_pem,
            cert_der,
            fingerprint,
        })
    }

    /// `SHA256:<hex>` fingerprint.
    pub fn fingerprint_hex(&self) -> String {
        fingerprint_hex(&self.fingerprint)
    }

    /// Replace the identity on disk and return the new one.
    ///
    /// This is the only deliberate way to change the certificate. Every peer
    /// pinned to the old fingerprint will refuse the next handshake and must
    /// pair again, so the rotation is logged with both fingerprints.
    pub fn rotate(paths: &Paths) -> Result<Self> {
        let cert = paths.cert_file();
        let key = paths.key_file();
        let previous = Self::load_pair(&cert, &key)
            .ok()
            .map(|identity| identity.fingerprint_hex());
        for path in [&cert, &key] {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                // The following `generate_to` overwrites the file anyway; the
                // note is useful only when the overwrite also fails.
                Err(error) => debug!(
                    path = %path.display(),
                    error = %describe_io("removing the old identity file", &error),
                    "cannot remove the old identity file before rotation"
                ),
            }
        }
        let identity = Self::generate_to(&cert, &key)?;
        warn!(
            previous = %previous.as_deref().unwrap_or("none"),
            fingerprint = %identity.fingerprint_hex(),
            "server identity rotated deliberately; every peer must re-pair"
        );
        Ok(identity)
    }
}

fn parse_first_cert(pem: &[u8]) -> Result<Vec<u8>> {
    let mut reader = std::io::BufReader::new(pem);
    let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| NetError::Identity(format!("cannot parse certificate: {e}")))?;
    let first = certs
        .into_iter()
        .next()
        .ok_or_else(|| NetError::Identity("certificate file is empty".to_string()))?;
    Ok(first.as_ref().to_vec())
}

fn validate_private_key(pem: &[u8]) -> Result<()> {
    let mut reader = std::io::BufReader::new(pem);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| NetError::Identity(format!("cannot parse private key: {e}")))?
        .ok_or_else(|| NetError::Identity("private key file is empty".to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Write;
    use std::sync::Once;

    thread_local! {
        /// Per-thread capture buffer; `None` means "this thread is not
        /// capturing", so concurrent tests cannot see each other's logs.
        static CAPTURE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    }

    /// Writer installed once as the process subscriber; only the thread that
    /// called [`capture_logs`] records anything.
    #[derive(Clone, Copy, Default)]
    struct CaptureWriter;

    impl Write for CaptureWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            CAPTURE.with(|cell| {
                if let Some(buffer) = cell.borrow_mut().as_mut() {
                    buffer.extend_from_slice(bytes);
                }
            });
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            *self
        }
    }

    /// Capture events emitted by `f` on the current thread.
    ///
    /// The subscriber is global (and installed once) rather than thread-local:
    /// `tracing` caches per-callsite interest process-wide, and a thread-local
    /// subscriber installed after another test already hit the callsite may
    /// never be consulted. The writer routes by thread instead.
    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(CaptureWriter)
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
        CAPTURE.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
        let value = f();
        let logs = CAPTURE.with(|cell| {
            let bytes = cell.borrow_mut().take().unwrap_or_default();
            String::from_utf8(bytes).expect("log output is UTF-8")
        });
        (value, logs)
    }

    #[test]
    fn generates_and_reloads_identity() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let first = Identity::load_or_create(&paths).unwrap();
        let second = Identity::load_or_create(&paths).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert!(first.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(first.key_pem.contains("PRIVATE KEY"));
        assert!(first.fingerprint_hex().starts_with("SHA256:"));
    }

    #[test]
    fn first_use_generation_logs_the_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let (fingerprint, logs) =
            capture_logs(|| Identity::load_or_create(&paths).unwrap().fingerprint_hex());
        assert!(logs.contains(&fingerprint), "log must name it: {logs}");
        assert!(
            logs.contains("generated a new server identity"),
            "first use must be visible: {logs}"
        );
    }

    #[test]
    fn only_cert_is_an_error_and_is_not_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        Identity::load_or_create(&paths).unwrap();
        let cert_path = paths.cert_file();
        let key_path = paths.key_file();
        let cert_before = std::fs::read(&cert_path).unwrap();
        std::fs::remove_file(&key_path).unwrap();

        let error = Identity::load_or_create(&paths).unwrap_err().to_string();
        assert!(error.contains("identity is incomplete"), "{error}");
        assert!(error.contains("cert.pem exists"), "{error}");
        assert!(error.contains("key.pem is missing"), "{error}");
        assert!(
            error.contains("tandem rotate"),
            "the message must name a command that exists: {error}"
        );
        assert!(!key_path.exists(), "a missing key must not be recreated");
        assert_eq!(std::fs::read(&cert_path).unwrap(), cert_before);
    }

    #[test]
    fn only_key_is_an_error_and_is_not_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        Identity::load_or_create(&paths).unwrap();
        let cert_path = paths.cert_file();
        let key_path = paths.key_file();
        let key_before = std::fs::read(&key_path).unwrap();
        std::fs::remove_file(&cert_path).unwrap();

        let error = Identity::load_or_create(&paths).unwrap_err().to_string();
        assert!(error.contains("identity is incomplete"), "{error}");
        assert!(error.contains("cert.pem is missing"), "{error}");
        assert!(error.contains("key.pem exists"), "{error}");
        assert!(!cert_path.exists(), "a missing cert must not be recreated");
        assert_eq!(std::fs::read(&key_path).unwrap(), key_before);
    }

    #[test]
    fn corrupt_cert_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        Identity::load_or_create(&paths).unwrap();
        let broken = b"not a certificate".to_vec();
        std::fs::write(paths.cert_file(), &broken).unwrap();

        let error = Identity::load_or_create(&paths).unwrap_err().to_string();
        assert!(error.contains("identity is corrupt"), "{error}");
        assert!(error.contains("certificate"), "{error}");
        assert_eq!(std::fs::read(paths.cert_file()).unwrap(), broken);
        assert!(paths.key_file().exists(), "the key must be left untouched");
    }

    #[test]
    fn corrupt_key_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        Identity::load_or_create(&paths).unwrap();
        let broken = b"not a private key".to_vec();
        std::fs::write(paths.key_file(), &broken).unwrap();

        let error = Identity::load_or_create(&paths).unwrap_err().to_string();
        assert!(error.contains("identity is corrupt"), "{error}");
        assert!(error.contains("private key"), "{error}");
        assert_eq!(std::fs::read(paths.key_file()).unwrap(), broken);
        assert!(paths.cert_file().exists());
    }

    #[test]
    fn rotation_changes_fingerprint_and_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let first = Identity::load_or_create(&paths).unwrap();
        let (rotated, logs) = capture_logs(|| Identity::rotate(&paths).unwrap());
        assert_ne!(first.fingerprint, rotated.fingerprint);
        assert!(logs.contains("rotated deliberately"), "{logs}");
        assert!(logs.contains(&rotated.fingerprint_hex()), "{logs}");
        assert!(logs.contains(&first.fingerprint_hex()), "{logs}");
    }

    #[test]
    fn debug_does_not_leak_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let identity = Identity::load_or_create(&paths).unwrap();
        let debug = format!("{identity:?}");
        assert!(!debug.contains("PRIVATE"));
        assert!(debug.contains("SHA256:"));
    }
}
