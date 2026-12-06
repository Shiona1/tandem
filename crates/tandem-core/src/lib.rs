//! Core domain types, configuration and screen geometry for Tandem.
//!
//! This crate is deliberately free of I/O, async runtimes and platform APIs so it
//! can be unit-tested everywhere and reused by future platform backends.

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod clipboard;
pub mod config;
pub mod device;
pub mod error;
pub mod geometry;
pub mod paths;
pub mod version;

pub use clipboard::{sha256, ClipboardKind, ClipboardSnapshot};
pub use config::{Config, LayoutConfig, Role, Side};
pub use device::{Device, DeviceIdentity};
pub use error::{CoreError, Result};
pub use geometry::{validated_bounds, virtual_bounds, DisplayInfo, Edge, Point, Rect};
pub use paths::Paths;
