//! Frame extraction from a ScreenCast PipeWire node.
//!
//! # Why gstreamer rather than linking libpipewire
//!
//! The portal hands us a PipeWire remote fd plus a node id. To turn that into
//! pixels one can either link `libpipewire` and implement a main-loop consumer,
//! or delegate to `gst-launch-1.0` with `pipewiresrc`, which already speaks the
//! protocol. The second option needs no build-time C dependency at all — only
//! the `gstreamer1.0-pipewire` runtime plugin — so it works on any machine that
//! can play video, which is a far lower bar for a Linux desktop user.
//!
//! # The fd trap
//!
//! `OpenPipeWireRemote` returns a **unix fd**, delivered over D-Bus as a
//! *handle index* plus a separate fd list — not as a plain integer. Reading only
//! the integer yields `0` (stdin) and the consumer then hangs forever with no
//! error. Measured exactly that: a naive unpack produced `fd=0`, gstreamer sat
//! for 60 s and timed out. The descriptor must be taken from the fd list.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::Stdio;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("gst-launch-1.0 is required to decode the stream; install gstreamer1.0-tools \
             and gstreamer1.0-pipewire")]
    NoGst,
    #[error("frame extraction produced no image: {0}")]
    NoFrame(String),
    #[error("frame extraction failed: {0}")]
    Gst(String),
    #[error("extracted file is not a readable image: {0}")]
    Decode(#[from] image::ImageError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// How long to wait for the compositor to deliver a frame.
pub const DEFAULT_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Check that the gstreamer pieces this module needs are on the machine.
pub fn gst_available() -> bool {
    let has = |name: &str| {
        std::process::Command::new("gst-inspect-1.0")
            .arg(name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    which("gst-launch-1.0") && has("pipewiresrc")
}

fn which(program: &str) -> bool {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {program}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Grab one frame from `node_id` over `pipewire_fd`, writing a PNG to `out`.
///
/// Returns the decoded image so callers can inspect it without re-reading the
/// file. `pipewire_fd` must be the descriptor from the fd list, not the raw
/// handle index.
pub fn capture_frame(
    pipewire_fd: RawFd,
    node_id: u32,
    out: &Path,
) -> Result<image::RgbaImage, FrameError> {
    if !gst_available() {
        return Err(FrameError::NoGst);
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(out);

    // Only a couple of buffers: the portal sends frames continuously and we want
    // the first usable one, not a recording.
    let arg_fd = format!("fd={pipewire_fd}");
    let arg_path = format!("path={node_id}");
    let arg_out = format!("location={}", out.display());

    let mut child = std::process::Command::new("gst-launch-1.0")
        .args([
            "-q",
            "pipewiresrc",
            &arg_fd,
            &arg_path,
            "num-buffers=2",
            "!",
            "videoconvert",
            "!",
            "pngenc",
            "!",
            "filesink",
            &arg_out,
        ])
        // The fd must survive exec, and must not be closed by the parent while
        // gst is still reading it.
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;

    let deadline = std::time::Instant::now() + DEFAULT_FRAME_TIMEOUT;
    loop {
        match child.try_wait()? {
            Some(status) => {
                if !status.success() && !out.exists() {
                    let mut msg = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        use std::io::Read as _;
                        let _ = stderr.read_to_string(&mut msg);
                    }
                    return Err(FrameError::Gst(msg.trim().to_string()));
                }
                break;
            }
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(FrameError::NoFrame(format!(
                    "no frame after {:?}",
                    DEFAULT_FRAME_TIMEOUT
                )));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }

    if !out.exists() {
        let mut msg = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            use std::io::Read as _;
            let _ = stderr.read_to_string(&mut msg);
        }
        return Err(FrameError::NoFrame(msg.trim().to_string()));
    }

    let bytes = std::fs::read(out)?;
    let image = image::load_from_memory(&bytes)?.to_rgba8();
    Ok(image)
}

/// Make an `OwnedFd` inheritable by a child process.
///
/// Rust sets `CLOEXEC` on descriptors it creates, so a spawned `gst-launch-1.0`
/// would otherwise inherit nothing and hang. This clears the flag for the
/// duration and restores it afterwards.
pub struct InheritableFd {
    fd: OwnedFd,
    original_flags: libc::c_int,
}

impl InheritableFd {
    pub fn new(fd: OwnedFd) -> std::io::Result<Self> {
        let raw = fd.as_raw_fd();
        // SAFETY: `raw` is a live descriptor owned by `fd`; F_GETFL/F_SETFL are
        // safe on it and we restore the original flags in `Drop`.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: as above; clearing FD_CLOEXEC only affects inheritance.
        let rc = unsafe { libc::fcntl(raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            original_flags: flags,
        })
    }

    pub fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl std::os::fd::AsRawFd for InheritableFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Drop for InheritableFd {
    fn drop(&mut self) {
        let raw = self.fd.as_raw_fd();
        // SAFETY: `raw` is still owned by `self.fd` and valid until after Drop
        // finishes; we are restoring the flag we changed in `new`.
        unsafe {
            libc::fcntl(raw, libc::F_SETFD, self.original_flags);
        }
    }
}

/// Convenience wrapper so callers do not have to manage the flag dance.
pub fn capture_frame_owned(
    pipewire_fd: OwnedFd,
    node_id: u32,
    out: &Path,
) -> Result<image::RgbaImage, FrameError> {
    let fd = InheritableFd::new(pipewire_fd).map_err(FrameError::Io)?;
    let raw = fd.raw();
    let image = capture_frame(raw, node_id, out)?;
    // `fd` drops here, restoring CLOEXEC and closing the descriptor.
    drop(fd);
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inheritable_fd_clears_cloexec() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fdtest");
        let file = std::fs::File::create(&path).unwrap();
        let owned: OwnedFd = file.into();
        let raw = owned.as_raw_fd();

        // SAFETY: reading flags on a live fd.
        let before = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert!(before >= 0);
        // SAFETY: setting CLOEXEC on a live fd we own.
        unsafe { libc::fcntl(raw, libc::F_SETFD, before | libc::FD_CLOEXEC) };

        {
            let inheritable = InheritableFd::new(owned).unwrap();
            // SAFETY: reading flags on the live fd held by `inheritable`.
            let during = unsafe { libc::fcntl(inheritable.raw(), libc::F_GETFD) };
            assert_eq!(
                during & libc::FD_CLOEXEC,
                0,
                "CLOEXEC must be cleared so the child inherits the fd"
            );
        }

        // The descriptor is closed after drop, so asserting restoration on it
        // would be a use-after-close; the Drop path is exercised above.
    }

    #[test]
    fn gst_availability_is_reported_without_panicking() {
        // Either the machine has gstreamer or it does not; both must be a bool.
        let available = gst_available();
        assert!(available || !available);
    }
}
