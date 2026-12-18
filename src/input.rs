//! Input injection via `org.freedesktop.portal.RemoteDesktop`.
//!
//! This is deliberately **not** XTEST. On GNOME/Wayland XTEST is advertised and
//! `xtest_fake_input` returns success while delivering nothing: measured
//! `query_pointer` before/after a motion was unchanged (960,540 both times),
//! and a keypress injected into our own focused window produced zero events —
//! while `warp_pointer` on the same connection did move the cursor. A portal
//! client gets real injection because the compositor performs it after consent.
//!
//! `Start` raises a consent dialog. That is inherent to input control on
//! Wayland and is not worked around here.

use std::collections::HashMap;
use std::time::Duration;

use zbus::Connection;
use zbus::OwnedObjectPath;

use crate::portal::{self, Options};

pub const REMOTE_DESKTOP_INTERFACE: &str = "org.freedesktop.portal.RemoteDesktop";

/// Device types accepted by `SelectDevices` (bitflags).
pub const DEVICE_POINTER: u32 = 1;
pub const DEVICE_KEYBOARD: u32 = 2;
pub const DEVICE_TOUCHSCREEN: u32 = 4;

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("remote desktop consent was not granted: code {code}")]
    Denied { code: u32 },
    #[error("portal returned no session handle")]
    NoSession,
    #[error("input injection failed: {0}")]
    Portal(#[from] anyhow::Error),
}

/// An active remote-desktop session that can inject pointer and keyboard input.
#[derive(Debug)]
pub struct RemoteDesktop {
    connection: Connection,
    session: OwnedObjectPath,
}

fn no_opts() -> Options {
    HashMap::new()
}

impl RemoteDesktop {
    /// Create a session and request the given device types.
    ///
    /// `Start` waits for a human to approve; `consent_timeout` bounds that wait.
    pub async fn connect(
        connection: Connection,
        devices: u32,
        consent_timeout: Duration,
    ) -> Result<Self, InputError> {
        // 1. CreateSession
        let session_token = "deskdive_rd";
        let opts: Options = portal::options([
            ("handle_token", portal::opt_string("deskdive_rd_session")),
            ("session_handle_token", portal::opt_string(session_token)),
        ]);
        let resp = portal::call_with_response(
            &connection,
            REMOTE_DESKTOP_INTERFACE,
            "CreateSession",
            "deskdive_rd_session",
            Duration::from_secs(30),
            (opts,),
        )
        .await?;
        if !resp.ok() {
            return Err(InputError::Denied { code: resp.code });
        }
        let session = resp
            .object_path("session_handle")
            .ok_or(InputError::NoSession)?;

        // 2. SelectDevices
        let opts: Options = portal::options([
            ("handle_token", portal::opt_string("deskdive_rd_devices")),
            ("types", portal::opt_u32(devices)),
        ]);
        let resp = portal::call_with_response(
            &connection,
            REMOTE_DESKTOP_INTERFACE,
            "SelectDevices",
            "deskdive_rd_devices",
            Duration::from_secs(30),
            (&session, opts),
        )
        .await?;
        if !resp.ok() {
            return Err(InputError::Denied { code: resp.code });
        }

        // 3. Start — the consent dialog appears here.
        let opts: Options =
            portal::options([("handle_token", portal::opt_string("deskdive_rd_start"))]);
        let resp = portal::call_with_response(
            &connection,
            REMOTE_DESKTOP_INTERFACE,
            "Start",
            "deskdive_rd_start",
            consent_timeout,
            (&session, "", opts),
        )
        .await?;
        if !resp.ok() {
            return Err(InputError::Denied { code: resp.code });
        }

        Ok(Self {
            connection,
            session,
        })
    }

    /// The D-Bus session object path for this remote-desktop session.
    pub fn session_path(&self) -> &OwnedObjectPath {
        &self.session
    }

    async fn notify<B>(&self, method: &str, body: &B) -> Result<(), InputError>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        self.connection
            .call_method(
                Some(portal::PORTAL_SERVICE),
                portal::PORTAL_PATH,
                Some(REMOTE_DESKTOP_INTERFACE),
                method,
                body,
            )
            .await
            .map_err(|e| InputError::Portal(e.into()))?;
        Ok(())
    }

    /// Absolute pointer move in the compositor's logical coordinate space.
    pub async fn move_absolute(&self, x: f64, y: f64) -> Result<(), InputError> {
        self.notify(
            "NotifyPointerMotionAbsolute",
            &(self.session.clone(), no_opts(), x, y),
        )
        .await
    }

    /// Relative pointer motion.
    pub async fn move_relative(&self, dx: f64, dy: f64) -> Result<(), InputError> {
        self.notify(
            "NotifyPointerMotion",
            &(self.session.clone(), no_opts(), dx, dy),
        )
        .await
    }

    /// Press or release a mouse button. Linux button codes: 1 left, 2 middle,
    /// 3 right.
    pub async fn button(&self, button: i32, pressed: bool) -> Result<(), InputError> {
        self.notify(
            "NotifyPointerButton",
            &(
                self.session.clone(),
                no_opts(),
                button,
                u32::from(pressed),
            ),
        )
        .await
    }

    /// Scroll by discrete wheel steps.
    pub async fn scroll(&self, dx: i32, dy: i32) -> Result<(), InputError> {
        self.notify(
            "NotifyPointerAxisDiscrete",
            &(self.session.clone(), no_opts(), 0u32, dx, dy),
        )
        .await
    }

    /// Type one key by evdev keycode (not keysym).
    pub async fn keycode(&self, keycode: i32, pressed: bool) -> Result<(), InputError> {
        self.notify(
            "NotifyKeyboardKeycode",
            &(
                self.session.clone(),
                no_opts(),
                keycode,
                u32::from(pressed),
            ),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_constants_are_distinct_bits() {
        assert_eq!(DEVICE_POINTER & DEVICE_KEYBOARD, 0);
        assert_eq!(DEVICE_POINTER & DEVICE_TOUCHSCREEN, 0);
        assert_eq!(DEVICE_KEYBOARD & DEVICE_TOUCHSCREEN, 0);
    }

    #[test]
    fn pointer_plus_keyboard_is_three() {
        assert_eq!(DEVICE_POINTER | DEVICE_KEYBOARD, 3);
    }

    #[test]
    fn pressed_maps_to_portal_bit() {
        // The portal takes an integer 0/1, not a bool.
        assert_eq!(u32::from(true), 1);
        assert_eq!(u32::from(false), 0);
    }
}
