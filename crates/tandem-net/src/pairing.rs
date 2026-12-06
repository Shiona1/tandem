//! One-time pairing codes with expiry and attempt limiting.

use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;

use crate::constant_time_eq;

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Result of checking a pairing code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingVerdict {
    /// Code matched; the code has been invalidated.
    Ok,
    /// Code did not match; attempts remain.
    Invalid {
        /// Attempts left before the code locks.
        remaining: u32,
    },
    /// There is no active code, or it expired.
    Expired,
    /// Too many failed attempts; generate a new code.
    Locked,
}

/// State machine for the current pairing code.
#[derive(Debug)]
pub struct PairingState {
    ttl: Duration,
    max_attempts: u32,
    code: Option<String>,
    expires_at: Option<Instant>,
    attempts: u32,
}

impl PairingState {
    /// Create a state with the given TTL and attempt budget.
    pub fn new(ttl: Duration, max_attempts: u32) -> Self {
        Self {
            ttl,
            max_attempts: max_attempts.max(1),
            code: None,
            expires_at: None,
            attempts: 0,
        }
    }

    /// Generate a fresh code, invalidating any previous one.
    pub fn generate(&mut self) -> String {
        let code = generate_code();
        self.code = Some(code.clone());
        self.expires_at = Some(Instant::now() + self.ttl);
        self.attempts = 0;
        code
    }

    /// The active code, if it has not expired.
    ///
    /// This is only used for local display (CLI / GUI). It never leaves the
    /// machine except through a local control call.
    pub fn active_code(&self) -> Option<&str> {
        match self.expires_at {
            Some(deadline) if Instant::now() < deadline => self.code.as_deref(),
            _ => None,
        }
    }

    /// Seconds until the active code expires, or zero.
    pub fn seconds_left(&self) -> u64 {
        self.expires_at
            .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Verify a user-entered code.
    ///
    /// A successful verification invalidates the code (single use). Wrong
    /// attempts are counted; reaching the limit invalidates the code.
    pub fn verify(&mut self, input: &str) -> PairingVerdict {
        let Some(deadline) = self.expires_at else {
            return PairingVerdict::Expired;
        };
        if Instant::now() >= deadline {
            self.invalidate();
            return PairingVerdict::Expired;
        }
        if self.attempts >= self.max_attempts {
            self.invalidate();
            return PairingVerdict::Locked;
        }
        let Some(expected) = self.code.as_deref() else {
            return PairingVerdict::Expired;
        };
        let normalized = normalize(input);
        let expected = normalize(expected);
        if constant_time_eq(normalized.as_bytes(), expected.as_bytes()) {
            self.invalidate();
            PairingVerdict::Ok
        } else {
            self.attempts += 1;
            if self.attempts >= self.max_attempts {
                self.invalidate();
                PairingVerdict::Locked
            } else {
                PairingVerdict::Invalid {
                    remaining: self.max_attempts - self.attempts,
                }
            }
        }
    }

    fn invalidate(&mut self) {
        self.code = None;
        self.expires_at = None;
        self.attempts = 0;
    }
}

/// Generate a code in `XXXX-XXXX` form using an unambiguous alphabet.
pub fn generate_code() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(9);
    for (index, byte) in bytes.iter().enumerate() {
        if index == 4 {
            out.push('-');
        }
        out.push(ALPHABET[(*byte as usize) % ALPHABET.len()] as char);
    }
    out
}

fn normalize(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_codes_have_expected_shape() {
        for _ in 0..100 {
            let code = generate_code();
            assert_eq!(code.len(), 9);
            assert_eq!(&code[4..5], "-");
            assert!(code
                .chars()
                .filter(|c| *c != '-')
                .all(|c| ALPHABET.contains(&(c as u8))));
        }
    }

    #[test]
    fn correct_code_works_once() {
        let mut state = PairingState::new(Duration::from_secs(300), 5);
        let code = state.generate();
        assert_eq!(state.verify(&code), PairingVerdict::Ok);
        assert_eq!(state.verify(&code), PairingVerdict::Expired);
    }

    #[test]
    fn normalization_accepts_lowercase_and_spaces() {
        let mut state = PairingState::new(Duration::from_secs(300), 5);
        let code = state.generate();
        let messy = format!(" {} ", code.to_lowercase().replace('-', " "));
        assert_eq!(state.verify(&messy), PairingVerdict::Ok);
    }

    #[test]
    fn wrong_attempts_lock_the_code() {
        let mut state = PairingState::new(Duration::from_secs(300), 3);
        let _ = state.generate();
        assert!(matches!(
            state.verify("AAAA-AAAA"),
            PairingVerdict::Invalid { remaining: 2 }
        ));
        assert!(matches!(
            state.verify("BBBB-BBBB"),
            PairingVerdict::Invalid { remaining: 1 }
        ));
        assert_eq!(state.verify("CCCC-CCCC"), PairingVerdict::Locked);
        assert_eq!(state.verify("DDDD-DDDD"), PairingVerdict::Expired);
    }

    #[test]
    fn expiry_is_enforced() {
        let mut state = PairingState::new(Duration::from_millis(1), 5);
        let code = state.generate();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(state.verify(&code), PairingVerdict::Expired);
        assert!(state.active_code().is_none());
    }

    #[test]
    fn no_code_means_expired() {
        let mut state = PairingState::new(Duration::from_secs(300), 5);
        assert_eq!(state.verify("AAAA-AAAA"), PairingVerdict::Expired);
    }
}
