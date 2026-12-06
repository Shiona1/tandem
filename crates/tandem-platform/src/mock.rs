//! The deterministic mock backend lives next to the trait so it can be reused
//! by integration tests and by `--platform mock`.
//!
//! The implementation is in `lib.rs` for cohesion; this module exists to keep
//! the public path `tandem_platform::mock` stable.

pub use crate::{MockPlatform, MockState};
