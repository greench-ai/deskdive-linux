//! deskdive-linux CLI.

use std::time::Duration;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "deskdive-linux",
    about = "Native Linux desktop capture and control for GNOME/Wayland via XDG portals",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Report which portal interfaces are reachable on this desktop.
    Doctor,
    /// Capture one screenshot through the portal and report its real content.
    Shot {
        /// Write the PNG here instead of a temporary file.
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
    /// Move the pointer through the RemoteDesktop portal (needs consent).
    Move {
        /// Absolute X in logical pixels.
        x: f64,
        /// Absolute Y in logical pixels.
        y: f64,
        /// Seconds to wait for the consent dialog.
        #[arg(long, default_value_t = 60)]
        consent_timeout: u64,
    },
    /// Print an MCP-shaped JSON description of the desktop without capturing.
    Info,
    /// Open a ScreenCast session, reusing a saved grant when possible.
    ///
    /// The first run shows a consent dialog and saves a restore token; later
    /// runs reuse it and are silent.
    Stream {
        /// Print the token and stream info but do not consume frames.
        #[arg(long)]
        probe_only: bool,
        /// Ignore any saved token and ask for consent again.
        #[arg(long)]
        forget: bool,
        /// Seconds to wait for the consent dialog.
        #[arg(long, default_value_t = 120)]
        consent_timeout: u64,
        /// Claim this portal app id. Pass an empty string to skip registration
        /// and accept the id the portal infers from the launcher.
        #[arg(long, default_value = deskdive_linux::portal::DEFAULT_APP_ID)]
        app_id: String,
        /// Use this restore token instead of reading one from the permission db.
        #[arg(long)]
        restore_token: Option<String>,
    },
    /// Capture one frame and ask a local vision model about it.
    ///
    /// Downscales to 512px and disables thinking by default: measured on this
    /// CPU box, a 512px frame costs 3.6-4.7 s while a 768px one costs ~10 s, and
    /// thinking tokens produce an empty answer for this task.
    Describe {
        /// Ollama model to use. Must support vision.
        #[arg(long, default_value = "lfm3-vl:2b")]
        model: String,
        /// Question to ask about the frame.
        #[arg(long, default_value = "Describe what is on this desktop in one sentence.")]
        prompt: String,
        /// Width to downscale the frame to before sending.
        #[arg(long, default_value_t = 512)]
        width: u32,
        /// Ollama endpoint.
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        endpoint: String,
    },
    /// Stream frames continuously, saving the latest as a PNG.
    Watch {
        /// Frames per second to request from the compositor.
        #[arg(long, default_value_t = 10)]
        fps: u32,
        /// Stop after this many seconds.
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Save the newest frame here, overwriting each time.
        #[arg(long, default_value = "/tmp/deskdive-linux-live.png")]
        output: std::path::PathBuf,
        /// Write every Nth frame to `output` and print a line per write.
        #[arg(long, default_value_t = 10)]
        save_every: u32,
        /// Seconds to wait for the consent dialog.
        #[arg(long, default_value_t = 120)]
        consent_timeout: u64,
        /// Portal app id to claim; empty means use the inferred id.
        #[arg(long, default_value = deskdive_linux::portal::DEFAULT_APP_ID)]
        app_id: String,
        /// Use this restore token instead of reading one from the permission db.
        #[arg(long)]
        restore_token: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Doctor => {
            let conn = zbus::Connection::session().await?;
            println!("deskdive-linux diagnostics");

            let shot = deskdive_linux::capture::portal_available(
                &conn,
                deskdive_linux::capture::SCREENSHOT_INTERFACE,
            )
            .await;
            println!(
                "[{}] Screenshot portal",
                if shot { "ok" } else { "missing" }
            );

            let rd = deskdive_linux::capture::portal_available(
                &conn,
                deskdive_linux::input::REMOTE_DESKTOP_INTERFACE,
            )
            .await;
            println!(
                "[{}] RemoteDesktop portal (input)",
                if rd { "ok" } else { "missing" }
            );

            let screencast = deskdive_linux::capture::portal_available(
                &conn,
                "org.freedesktop.portal.ScreenCast",
            )
            .await;
            println!(
                "[{}] ScreenCast portal (needs consent dialog)",
                if screencast { "ok" } else { "missing" }
            );

            let gst = deskdive_linux::frame::gst_available();
            println!(
                "[{}] gstreamer pipewiresrc (frame capture)",
                if gst { "ok" } else { "missing" }
            );
            if !gst {
                println!(
                    "     Fix: sudo apt install gstreamer1.0-tools gstreamer1.0-pipewire"
                );
            }

            match deskdive_linux::capture::screenshot(&conn, false).await {
                Ok(s) => {
                    let frac = s.nonzero_fraction();
                    println!(
                        "[ok] live capture {}x{} ({:.1}% non-black)",
                        s.width(),
                        s.height(),
                        frac * 100.0
                    );
                    if frac < 0.001 {
                        println!(
                            "     WARNING: frame is effectively black; a model would see nothing"
                        );
                    }
                }
                Err(e) => println!("[failed] live capture: {e}"),
            }
        }

        Command::Shot { output } => {
            let conn = zbus::Connection::session().await?;
            let shot = deskdive_linux::capture::screenshot(&conn, false).await?;
            let frac = shot.nonzero_fraction();
            let dest = output.unwrap_or_else(|| std::path::PathBuf::from("/tmp/deskdive-linux.png"));
            shot.image.save(&dest)?;
            println!(
                "captured {}x{} -> {} ({:.2}% non-black)",
                shot.width(),
                shot.height(),
                dest.display(),
                frac * 100.0
            );
            if frac < 0.001 {
                eprintln!("warning: the captured frame is effectively black");
            }
        }

        Command::Move {
            x,
            y,
            consent_timeout,
        } => {
            let conn = zbus::Connection::session().await?;
            println!("requesting pointer control (a consent dialog may appear)");
            let rd = deskdive_linux::input::RemoteDesktop::connect(
                conn,
                deskdive_linux::input::DEVICE_POINTER | deskdive_linux::input::DEVICE_KEYBOARD,
                Duration::from_secs(consent_timeout),
            )
            .await?;
            rd.move_absolute(x, y).await?;
            println!("pointer moved to ({x}, {y})");
        }

        Command::Info => {
            let conn = zbus::Connection::session().await?;
            let shot = deskdive_linux::capture::screenshot(&conn, false).await?;
            let info = serde_json::json!({
                "backend": "xdg-desktop-portal",
                "width": shot.width(),
                "height": shot.height(),
                "nonzero_fraction": shot.nonzero_fraction(),
                "uri": shot.uri,
            });
            println!("{}", serde_json::to_string_pretty(&info)?);
        }

        Command::Stream {
            probe_only,
            forget,
            consent_timeout,
            app_id,
            restore_token,
        } => {
            let conn = zbus::Connection::session().await?;

            // Claim a stable identity first: portal grants are stored per app
            // id, so the restore token is only reusable under the same id.
            if app_id.is_empty() {
                println!("app-id registration skipped; using the portal's inferred id");
            } else {
                match deskdive_linux::portal::register_app_id(&conn, &app_id).await {
                    Ok(true) => println!("registered app id {app_id}"),
                    Ok(false) => println!(
                        "portal has no app-id registry; grants will use the inferred id"
                    ),
                    Err(e) => println!("app-id registration failed (continuing): {e}"),
                }
            }

            let saved = if forget {
                None
            } else if restore_token.is_some() {
                restore_token
            } else {
                let lookup = if app_id.is_empty() {
                    deskdive_linux::portal::DEFAULT_APP_ID
                } else {
                    app_id.as_str()
                };
                deskdive_linux::screencast::cached_restore_token(lookup)
            };
            match &saved {
                Some(t) => println!("reusing saved grant {t}"),
                None => println!("no saved grant; a consent dialog will appear once"),
            }

            let started = std::time::Instant::now();
            let session = deskdive_linux::screencast::ScreenCastSession::open(
                conn,
                deskdive_linux::screencast::ScreenCastOptions {
                    restore_token: saved,
                    consent_timeout: Duration::from_secs(consent_timeout),
                    ..Default::default()
                },
            )
            .await?;
            let elapsed = started.elapsed();

            println!(
                "session {} opened in {:.2}s with {} stream(s)",
                session.session_path(),
                elapsed.as_secs_f64(),
                session.streams.len()
            );
            for s in &session.streams {
                println!(
                    "  node_id={} id={:?} source_type={} size={:?}",
                    s.node_id, s.id, s.source_type, s.size
                );
            }
            if let Some(t) = &session.restore_token {
                println!("restore_token {t}");
            }
            println!(
                "consent was {} (fast open means the grant was reused)",
                if elapsed < Duration::from_secs(3) {
                    "reused"
                } else {
                    "requested now"
                }
            );

            if !probe_only {
                let node = session.streams[0].node_id;
                let fd = session.pipewire_fd().await?;
                println!("pipewire remote fd acquired; capturing node {node}");

                let out = std::path::PathBuf::from("/tmp/deskdive-linux-stream.png");
                let started = std::time::Instant::now();
                // zbus wraps the descriptor in its own OwnedFd; convert to the
                // std one so the frame module (and its CLOEXEC handling) stays
                // independent of the D-Bus library.
                let std_fd: std::os::fd::OwnedFd = fd.into();
                let image =
                    deskdive_linux::frame::capture_frame_owned(std_fd, node, &out)?;
                let elapsed = started.elapsed();

                let (w, h) = (image.width(), image.height());
                let total = f64::from(w) * f64::from(h);
                let lit = image
                    .pixels()
                    .filter(|p| {
                        u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) > 0
                    })
                    .count() as f64;
                let frac = if total > 0.0 { lit / total } else { 0.0 };

                println!(
                    "captured {w}x{h} from stream in {:.2}s -> {} ({:.1}% non-black)",
                    elapsed.as_secs_f64(),
                    out.display(),
                    frac * 100.0
                );
                if frac < 0.001 {
                    eprintln!("warning: the streamed frame is effectively black");
                }
            }
        }

        Command::Describe {
            model,
            prompt,
            width,
            endpoint,
        } => {
            let conn = zbus::Connection::session().await?;
            let shot = deskdive_linux::capture::screenshot(&conn, false).await?;
            if shot.is_blank() {
                anyhow::bail!(
                    "captured frame is effectively black (is the screen locked?);                      refusing to ask a model about it"
                );
            }
            println!(
                "captured {}x{}, sending at {}px wide",
                shot.width(),
                shot.height(),
                width
            );

            let started = std::time::Instant::now();
            match deskdive_linux::describe::describe(
                &endpoint,
                &model,
                &shot.image,
                &prompt,
                width,
                Duration::from_secs(300),
            )
            .await
            {
                Ok(d) => {
                    println!("model: {}", d.model);
                    if let (Some(p), Some(e)) = (d.prompt_tokens, d.eval_tokens) {
                        println!("tokens: prompt={p} eval={e}");
                    }
                    println!("elapsed: {:.2}s", d.total.as_secs_f64());
                    println!("---");
                    println!("{}", d.text);
                }
                Err(e) => {
                    println!("describe failed after {:.2}s: {e}", started.elapsed().as_secs_f64());
                }
            }
        }

        Command::Watch {
            fps,
            seconds,
            output,
            save_every,
            consent_timeout,
            app_id,
            restore_token,
        } => {
            let conn = zbus::Connection::session().await?;

            if !app_id.is_empty() {
                let _ = deskdive_linux::portal::register_app_id(&conn, &app_id).await;
            }

            let saved = if restore_token.is_some() {
                restore_token
            } else {
                let lookup = if app_id.is_empty() {
                    deskdive_linux::portal::DEFAULT_APP_ID
                } else {
                    app_id.as_str()
                };
                deskdive_linux::screencast::cached_restore_token(lookup)
            };

            let session = deskdive_linux::screencast::ScreenCastSession::open(
                conn,
                deskdive_linux::screencast::ScreenCastOptions {
                    restore_token: saved,
                    consent_timeout: Duration::from_secs(consent_timeout),
                    ..Default::default()
                },
            )
            .await?;

            let stream = session
                .streams
                .first()
                .ok_or_else(|| anyhow::anyhow!("session returned no streams"))?;
            let (w, h) = stream.size.unwrap_or((0, 0));
            println!(
                "streaming node {} at {w}x{h}, {fps} fps requested",
                stream.node_id
            );

            let fd = session.pipewire_fd().await?;
            let std_fd: std::os::fd::OwnedFd = fd.into();
            let stream = deskdive_linux::stream::FrameStream::start(
                std_fd,
                stream.node_id,
                u32::try_from(w)?,
                u32::try_from(h)?,
                fps,
                3,
            )?;

            let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
            let started = std::time::Instant::now();
            let mut count: u64 = 0;
            let mut last_frac = 0.0_f64;

            while std::time::Instant::now() < deadline {
                let Some(frame) = stream.next_frame() else {
                    break;
                };
                count += 1;
                last_frac = frame.nonzero_fraction();

                if count.is_multiple_of(u64::from(save_every.max(1)))
                    && let Some(img) = frame.to_image()
                {
                    img.save(&output)?;
                    let elapsed = started.elapsed().as_secs_f64();
                    println!(
                        "frame {count} at {:.2}s ({:.1} fps) -> {} ({:.1}% non-black)",
                        elapsed,
                        count as f64 / elapsed.max(f64::EPSILON),
                        output.display(),
                        last_frac * 100.0
                    );
                }
            }

            let elapsed = started.elapsed().as_secs_f64();
            println!(
                "stopped after {count} frames in {elapsed:.2}s ({:.2} fps), last frame {:.1}% non-black",
                count as f64 / elapsed.max(f64::EPSILON),
                last_frac * 100.0
            );
        }
    }

    Ok(())
}
