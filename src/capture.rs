//! Screen capture via `org.freedesktop.portal.Screenshot`.
//!
//! Two facts drive this design, both measured on Ubuntu 26.04 / GNOME 50:
//!
//! * Capturing the X11 root window under XWayland returns an **all-black**
//!   frame (1 unique colour) because native Wayland surfaces are not composited
//!   into the X root. The portal is not a nicety, it is the only way to get real
//!   pixels on GNOME.
//! * `Screenshot` (non-interactive) completes with **no consent dialog**, while
//!   `ScreenCast` raises a "Share Screen" dialog that blocks until a human
//!   clicks Share. For a one-shot frame, `Screenshot` is the usable primitive.

use std::time::Duration;

use image::RgbaImage;

use crate::portal::{self, Options};

pub const SCREENSHOT_INTERFACE: &str = "org.freedesktop.portal.Screenshot";

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("portal rejected the screenshot: code {code} ({reason})")]
    Denied { code: u32, reason: String },
    #[error("portal returned no uri in its response")]
    NoUri,
    #[error("the portal screenshot is not a readable file: {0}")]
    Io(#[from] std::io::Error),
    #[error("the portal screenshot is not a decodable image: {0}")]
    Decode(#[from] image::ImageError),
    #[error("portal call failed: {0}")]
    Portal(#[from] anyhow::Error),
    #[error("the screenshot uri is not a file:// url: {0}")]
    BadUri(String),
}

/// A captured frame plus the portal's own description of what it is.
#[derive(Debug, Clone)]
pub struct Screenshot {
    pub image: RgbaImage,
    pub uri: String,
}

impl Screenshot {
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    pub fn height(&self) -> u32 {
        self.image.height()
    }

    /// Fraction of pixels that are not pure black. Near 0 reproduces the
    /// XWayland failure mode, so callers can reject a useless frame instead of
    /// silently feeding it to a model.
    pub fn nonzero_fraction(&self) -> f64 {
        let (w, h) = self.image.dimensions();
        if w == 0 || h == 0 {
            return 0.0;
        }
        let total = f64::from(w) * f64::from(h);
        let lit = self
            .image
            .pixels()
            .filter(|p| u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) > 0)
            .count() as f64;
        lit / total
    }

    /// True when the frame carries no usable picture. Checked explicitly
    /// because a black frame is a *successful* portal call.
    pub fn is_blank(&self) -> bool {
        self.nonzero_fraction() < 0.001
    }
}

fn uri_to_path(uri: &str) -> Result<std::path::PathBuf, CaptureError> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| CaptureError::BadUri(uri.to_string()))?;
    Ok(std::path::PathBuf::from(rest))
}

/// Take one screenshot through the portal.
///
/// `interactive` asks GNOME to show its own selection UI. Non-interactive needs
/// no human and is what automation should use.
pub async fn screenshot(
    conn: &zbus::Connection,
    interactive: bool,
) -> Result<Screenshot, CaptureError> {
    let token = "deskdive_shot";
    let opts: Options = portal::options([
        ("handle_token", portal::opt_string(token)),
        ("interactive", portal::opt_bool(interactive)),
    ]);

    let resp = portal::call_with_response(
        conn,
        SCREENSHOT_INTERFACE,
        "Screenshot",
        token,
        Duration::from_secs(60),
        ("", opts),
    )
    .await?;

    if !resp.ok() {
        return Err(CaptureError::Denied {
            code: resp.code,
            reason: resp.reason().to_string(),
        });
    }

    let uri = resp.string("uri").ok_or(CaptureError::NoUri)?;
    let path = uri_to_path(&uri)?;
    let bytes = std::fs::read(&path)?;
    let image = image::load_from_memory(&bytes)?.to_rgba8();

    Ok(Screenshot { image, uri })
}

/// Check that a portal interface is reachable before promising anything.
pub async fn portal_available(conn: &zbus::Connection, interface: &str) -> bool {
    conn.call_method(
        Some(portal::PORTAL_SERVICE),
        portal::PORTAL_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(interface, "version"),
    )
    .await
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(img: RgbaImage) -> Screenshot {
        Screenshot {
            image: img,
            uri: "file:///tmp/x.png".into(),
        }
    }

    #[test]
    fn black_frame_is_blank() {
        let s = shot(RgbaImage::from_pixel(10, 10, image::Rgba([0, 0, 0, 255])));
        assert_eq!(s.nonzero_fraction(), 0.0);
        assert!(s.is_blank(), "an all-black frame must be reported blank");
    }

    #[test]
    fn fully_lit_frame_is_not_blank() {
        let s = shot(RgbaImage::from_pixel(10, 10, image::Rgba([255, 255, 255, 255])));
        assert!((s.nonzero_fraction() - 1.0).abs() < f64::EPSILON);
        assert!(!s.is_blank());
    }

    #[test]
    fn half_lit_frame_scores_one_half() {
        let mut img = RgbaImage::from_pixel(10, 10, image::Rgba([0, 0, 0, 255]));
        for y in 0..5 {
            for x in 0..10 {
                img.put_pixel(x, y, image::Rgba([9, 9, 9, 255]));
            }
        }
        let s = shot(img);
        let f = s.nonzero_fraction();
        assert!((f - 0.5).abs() < 1e-9, "half-lit frame scored {f}");
    }

    #[test]
    fn a_single_dark_pixel_still_counts_as_lit() {
        // 1,1,1 is not pure black; the check must not use a brightness floor
        // that would hide a dim but real screen.
        let mut img = RgbaImage::from_pixel(10, 10, image::Rgba([0, 0, 0, 255]));
        img.put_pixel(0, 0, image::Rgba([1, 1, 1, 255]));
        let s = shot(img);
        assert!(!s.is_blank());
    }

    #[test]
    fn empty_image_does_not_divide_by_zero() {
        let s = shot(RgbaImage::new(0, 0));
        assert_eq!(s.nonzero_fraction(), 0.0);
    }

    #[test]
    fn file_uri_is_stripped() {
        let p = uri_to_path("file:///home/x/shot.png").unwrap();
        assert_eq!(p, std::path::PathBuf::from("/home/x/shot.png"));
    }

    #[test]
    fn non_file_uri_is_rejected() {
        assert!(matches!(
            uri_to_path("https://example.com/a.png"),
            Err(CaptureError::BadUri(_))
        ));
    }
}
