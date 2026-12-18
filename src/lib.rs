//! deskdive-linux — native desktop capture and control for GNOME/Wayland.
//!
//! DeskDive's own Wayland backend routes capture to KDE (`KWin ScreenShot2`) or
//! wlroots (`grim`). GNOME/Mutter implements neither global, so on GNOME the
//! only working path is the XDG desktop portal. This crate implements exactly
//! that path.

pub mod capture;
pub mod describe;
pub mod frame;
pub mod input;
pub mod portal;
pub mod screencast;
pub mod stream;

pub use capture::{CaptureError, Screenshot};
pub use describe::{describe, Description, DescribeError};
pub use frame::{capture_frame, capture_frame_owned, FrameError};
pub use input::{InputError, RemoteDesktop};
pub use screencast::{ScreenCastError, ScreenCastOptions, ScreenCastSession, Stream};
pub use stream::{FrameStream, StreamFrame};
