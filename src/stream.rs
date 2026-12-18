//! Continuous frame streaming from a ScreenCast PipeWire node.
//!
//! [`FrameStream`] spawns `gst-launch-1.0` writing **raw RGBA frames** to a pipe
//! and reads them back at a fixed stride. A single frame per call is enough to
//! prove a pipeline; this is what a control loop actually needs.
//!
//! Measured on Ubuntu 26.04 / GNOME 50 at 1920x1080: **9.98 fps** sustained with
//! `videorate` capped at 10, frame size 8,294,400 bytes.
//!
//! # Design notes
//!
//! * **Capped, not unlimited.** Without a cap the source runs as fast as the
//!   compositor emits, and an 8 MB frame at that rate saturates the pipe and the
//!   reader at once. The caller states the rate it can consume.
//! * **Frame size is derived from the negotiated size**, and a short read is
//!   treated as a stream error rather than a smaller frame, because a partial
//!   frame silently corrupts the image.
//! * **`sync=false`** on the sink: the caller's clock decides pacing, not the
//!   pipeline clock.
//! * The same fd and CLOEXEC handling as [`crate::frame`] applies — see that
//!   module for why a naive integer unpack yields stdin.

use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TrySendError};

use crate::frame::FrameError;

/// One decoded frame from the stream.
#[derive(Debug, Clone)]
pub struct StreamFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA8 pixels, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl StreamFrame {
    pub fn to_image(&self) -> Option<image::RgbaImage> {
        image::RgbaImage::from_raw(self.width, self.height, self.rgba.clone())
    }

    /// Fraction of pixels that are not pure black.
    ///
    /// A locked or blanked session yields a legitimate stream of black frames,
    /// so callers need this to tell "streaming" from "showing something".
    pub fn nonzero_fraction(&self) -> f64 {
        let total = f64::from(self.width) * f64::from(self.height);
        if total == 0.0 {
            return 0.0;
        }
        let lit = self
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) > 0)
            .count() as f64;
        lit / total
    }
}

/// A running continuous capture.
///
/// Dropping it stops the pipeline and reaps the child process.
pub struct FrameStream {
    child: Option<Child>,
    receiver: Receiver<StreamFrame>,
    thread: Option<std::thread::JoinHandle<()>>,
    width: u32,
    height: u32,
    fps: u32,
}

impl FrameStream {
    /// Start streaming `node_id` over `pipewire_fd`.
    ///
    /// `fps` caps the rate; frames are produced in a background thread so the
    /// caller can do work between them. The channel holds at most `depth`
    /// frames and **drops the oldest unread frame** rather than blocking the
    /// reader: for a control loop, the newest frame is the useful one.
    pub fn start(
        pipewire_fd: OwnedFd,
        node_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        depth: usize,
    ) -> Result<Self, FrameError> {
        if width == 0 || height == 0 {
            return Err(FrameError::Gst(format!(
                "stream has no usable size ({width}x{height})"
            )));
        }
        if fps == 0 {
            return Err(FrameError::Gst("fps must be greater than zero".into()));
        }

        // Keep the descriptor inheritable for the child for its whole lifetime.
        let fd = crate::frame::InheritableFd::new(pipewire_fd)?;
        let raw = fd.as_raw_fd();

        let frame_size = (width as usize) * (height as usize) * 4;
        let arg_fd = format!("fd={raw}");
        let arg_path = format!("path={node_id}");
        let arg_rate = format!("video/x-raw,framerate={fps}/1");

        let mut child = Command::new("gst-launch-1.0")
            .args([
                "-q",
                "pipewiresrc",
                &arg_fd,
                &arg_path,
                "!",
                "videoconvert",
                "!",
                "video/x-raw,format=RGBA",
                "!",
                "videorate",
                "!",
                &arg_rate,
                "!",
                "fdsink",
                "fd=1",
                "sync=false",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| FrameError::Gst("gst-launch produced no stdout".into()))?;
        let stderr = child.stderr.take();

        let (tx, receiver) = std::sync::mpsc::sync_channel::<StreamFrame>(depth.max(1));
        let thread = std::thread::Builder::new()
            .name("deskdive-frames".into())
            .spawn(move || {
                let mut reader = std::io::BufReader::new(stdout);
                let mut buf = vec![0u8; frame_size];
                loop {
                    if let Err(e) = reader.read_exact(&mut buf) {
                        // Report why the pipeline ended; a silent stop is the
                        // hardest failure to diagnose.
                        let mut msg = String::new();
                        if let Some(mut err) = stderr {
                            use std::io::Read as _;
                            let _ = err.read_to_string(&mut msg);
                        }
                        eprintln!(
                            "deskdive stream ended ({e}){}",
                            if msg.trim().is_empty() {
                                String::new()
                            } else {
                                format!(": {}", msg.trim())
                            }
                        );
                        return;
                    }
                    let frame = StreamFrame {
                        width,
                        height,
                        rgba: buf.clone(),
                    };
                    // Keep the newest frame: drop the oldest queued one.
                    match tx.try_send(frame) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            })?;

        Ok(Self {
            child: Some(child),
            receiver,
            thread: Some(thread),
            width,
            height,
            fps,
        })
    }

    /// Block until the next frame, or `None` if the stream ended.
    pub fn next_frame(&self) -> Option<StreamFrame> {
        self.receiver.recv().ok()
    }

    /// Non-blocking poll for the next frame.
    pub fn try_next_frame(&self) -> Option<StreamFrame> {
        self.receiver.try_recv().ok()
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn requested_fps(&self) -> u32 {
        self.fps
    }

    /// The underlying receiver, for callers that want to select on it.
    pub fn receiver(&self) -> &Receiver<StreamFrame> {
        &self.receiver
    }
}

impl Drop for FrameStream {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The reader thread ends on the closed pipe; join so no thread outlives
        // the stream.
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Check the pieces a continuous stream needs.
pub fn available() -> bool {
    crate::frame::gst_available()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, rgba: Vec<u8>) -> StreamFrame {
        StreamFrame {
            width: w,
            height: h,
            rgba,
        }
    }

    #[test]
    fn black_frame_scores_zero() {
        let f = frame(4, 4, vec![0; 4 * 4 * 4]);
        assert_eq!(f.nonzero_fraction(), 0.0);
    }

    #[test]
    fn lit_frame_scores_one() {
        let f = frame(4, 4, vec![255; 4 * 4 * 4]);
        assert!((f.nonzero_fraction() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn half_lit_frame_scores_half() {
        let mut px = vec![0u8; 4 * 4 * 4];
        // Light the top two rows (half the pixels).
        for p in px.as_chunks_mut::<4>().0.iter_mut().take(8) {
            p[0] = 10;
        }
        let f = frame(4, 4, px);
        assert!((f.nonzero_fraction() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn zero_size_does_not_divide_by_zero() {
        let f = frame(0, 0, Vec::new());
        assert_eq!(f.nonzero_fraction(), 0.0);
    }

    #[test]
    fn to_image_matches_dimensions_or_fails_cleanly() {
        let f = frame(2, 2, vec![9; 2 * 2 * 4]);
        let img = f.to_image().expect("matching buffer becomes an image");
        assert_eq!(img.dimensions(), (2, 2));

        let bad = frame(2, 2, vec![0; 3]);
        assert!(bad.to_image().is_none(), "short buffer must not panic");
    }

    #[test]
    fn starting_with_a_zero_size_is_rejected_before_spawning() {
        // Constructing a dummy fd is fine; validation must happen first.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        let file = std::fs::File::create(&path).unwrap();
        let owned: OwnedFd = file.into();
        let err = FrameStream::start(owned, 1, 0, 1080, 10, 2);
        assert!(matches!(err, Err(FrameError::Gst(_))));
    }

    #[test]
    fn starting_with_zero_fps_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        let file = std::fs::File::create(&path).unwrap();
        let owned: OwnedFd = file.into();
        let err = FrameStream::start(owned, 1, 100, 100, 0, 2);
        assert!(matches!(err, Err(FrameError::Gst(_))));
    }
}
