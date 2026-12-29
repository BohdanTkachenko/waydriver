//! Headless GUI testing for Wayland applications.
//!
//! WayDriver launches apps in isolated compositor sessions, interacts with them
//! via AT-SPI accessibility APIs, and captures screenshots via PipeWire.
//!
//! The library is backend-agnostic: three traits ([`CompositorRuntime`],
//! [`InputBackend`], [`CaptureBackend`]) define the interface, and concrete
//! implementations live in separate crates (e.g. `waydriver-compositor-mutter`).

/// AT-SPI accessibility tree inspection and interaction.
pub mod atspi;
/// Backend trait definitions for compositors, input, and capture.
pub mod backend;
/// GStreamer-based PipeWire frame capture helpers.
pub mod capture;
/// Error types used throughout the crate.
pub mod error;
/// Driving GTK `app.*` / `win.*` GActions over the `org.gtk.Actions`
/// session-bus interface — for menu/dialog items absent from the AT-SPI tree.
pub mod gaction;
/// Per-session GSettings isolation via the keyfile backend.
pub mod gsettings;
/// X11 keysym utilities for keyboard input.
pub mod keysym;
/// XPath-based lazy locators over the AT-SPI tree.
pub mod locator;
/// Child-process helpers shared by the backends.
pub mod process;
/// Typed AT-SPI roles for the ergonomic locator helpers.
pub mod role;
/// Test session lifecycle management.
pub mod session;
/// Mock D-Bus services that capture an app's external effects (desktop
/// notifications, portal open-URI) for assertion.
pub mod sink;
/// OCR-backed visual locator for widgets that don't surface in AT-SPI.
/// Opt-in via the `visual` Cargo feature.
#[cfg(feature = "visual")]
pub mod visual;

pub use atspi::{CachedAccessible, Rect, ValueInfo};
pub use backend::{
    CaptureBackend, CompositorRuntime, InputBackend, PipeWireStream, PointerAxis, PointerButton,
    StreamToken,
};
pub use error::{Error, Result};
pub use gsettings::{GSettingEntry, GSettingsConfig};
pub use locator::{FillMode, Locator, SelectBy};
pub use role::Role;
pub use session::{
    AttachConfig, SecondaryInstance, Session, SessionConfig, VisualRegionTuning, VisualTextTuning,
};
pub use sink::{CapturedNotification, CapturedOpenUri, ExternalEffect, ExternalSinks};
#[cfg(feature = "visual")]
pub use visual::{
    BaselineComparison, ImageLocator, MatchMode, RegionLocator, Shape, TextHit, VisualLocator,
};
