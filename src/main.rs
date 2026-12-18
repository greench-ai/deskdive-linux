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
        } => {
            let conn = zbus::Connection::session().await?;

            // Claim a stable identity first: portal grants are stored per app
            // id, so the restore token is only reusable under the same id.
            match deskdive_linux::portal::register_app_id(
                &conn,
                deskdive_linux::portal::DEFAULT_APP_ID,
            )
            .await
            {
                Ok(true) => println!(
                    "registered app id {}",
                    deskdive_linux::portal::DEFAULT_APP_ID
                ),
                Ok(false) => println!(
                    "portal has no app-id registry; grants will use the inferred id"
                ),
                Err(e) => println!("app-id registration failed (continuing): {e}"),
            }

            let saved = if forget {
                None
            } else {
                deskdive_linux::screencast::cached_restore_token(
                    deskdive_linux::portal::DEFAULT_APP_ID,
                )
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
                let fd = session.pipewire_fd().await?;
                println!("pipewire remote fd acquired: {fd:?}");
                println!(
                    "frame consumption needs a PipeWire client on that fd; use --probe-only \
                     for negotiation checks"
                );
            }
        }
    }

    Ok(())
}
