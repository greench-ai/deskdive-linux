//! Continuous screen capture via `org.freedesktop.portal.ScreenCast`.
//!
//! # Why this exists rather than repeated `Screenshot` calls
//!
//! `Screenshot` returns one frame per call and rewrites a file each time, so it
//! cannot drive a live view. `ScreenCast` returns a PipeWire node that streams
//! frames continuously.
//!
//! # The consent dialog, and how to avoid repeating it
//!
//! `Start` normally raises a "Share Screen" dialog that blocks until a human
//! clicks Share. That is fatal for automation. The portal solves this with two
//! options (ScreenCast v2 and v3 respectively):
//!
//! * `persist_mode = 2` asks for a grant that survives until explicitly revoked;
//! * on success `Start` returns a **`restore_token`**, which a later session
//!   passes back to `SelectSources` to reuse the grant.
//!
//! Measured on Ubuntu 26.04 / GNOME 50: the first request popped the dialog and
//! returned `restore_token 2509709f-…`; a **new** session passing that token
//! returned the same stream in **0.0 s with no dialog**.
//!
//! The grant is stored per application id in
//! `~/.local/share/flatpak/db/screencast` (a GVariant table written by
//! xdg-desktop-portal). The application id is derived from
//! `GIO_LAUNCHED_DESKTOP_FILE` when present, otherwise the executable name — so
//! a child process inherits its launcher's identity, and launching from a
//! different desktop entry produces a *different* grant.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use zbus::Connection;
use zbus::OwnedObjectPath;
use zbus::OwnedFd;

use crate::portal::{self, Options};

pub const SCREENCAST_INTERFACE: &str = "org.freedesktop.portal.ScreenCast";

/// `SelectSources` source type: the whole monitor.
pub const SOURCE_MONITOR: u32 = 1;
/// `SelectSources` source type: a single window.
pub const SOURCE_WINDOW: u32 = 2;
/// `SelectSources` source type: a virtual monitor made of several.
pub const SOURCE_VIRTUAL: u32 = 4;

/// `cursor_mode`: hide the cursor from the stream.
pub const CURSOR_HIDDEN: u32 = 0;
/// `cursor_mode`: draw the cursor into the stream.
pub const CURSOR_EMBEDDED: u32 = 2;

/// `persist_mode`: do not remember this grant.
pub const PERSIST_NONE: u32 = 0;
/// `persist_mode`: remember while the application runs.
pub const PERSIST_APP: u32 = 1;
/// `persist_mode`: remember until explicitly revoked (survives restarts).
pub const PERSIST_FOREVER: u32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum ScreenCastError {
    #[error("ScreenCast consent was not granted (code {code}: {reason})")]
    Denied { code: u32, reason: String },
    #[error("ScreenCast returned no streams")]
    NoStreams,
    #[error("ScreenCast returned no session handle")]
    NoSession,
    #[error("ScreenCast portal call failed: {0}")]
    Portal(#[from] anyhow::Error),
}

/// One capture stream the compositor is willing to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// PipeWire node id to consume.
    pub node_id: u32,
    /// Compositor-assigned stream id.
    pub id: Option<String>,
    /// Source kind: 1 monitor, 2 window, 4 virtual.
    pub source_type: u32,
    /// Pixel size of the stream, when reported.
    pub size: Option<(i32, i32)>,
    /// Position of the source in the logical layout, when reported.
    pub position: Option<(i32, i32)>,
}

/// An open ScreenCast session.
#[derive(Debug)]
pub struct ScreenCastSession {
    connection: Connection,
    session: OwnedObjectPath,
    pub streams: Vec<Stream>,
    /// Pass this back into [`ScreenCastSession::open`] to skip the dialog.
    pub restore_token: Option<String>,
}

/// Options for opening a session.
#[derive(Debug, Clone)]
pub struct ScreenCastOptions {
    /// Source types to offer (bitmask of `SOURCE_*`).
    pub source_types: u32,
    /// Cursor handling for the stream.
    pub cursor_mode: u32,
    /// Whether the grant should be remembered.
    pub persist_mode: u32,
    /// A token from a previous session, to reuse its grant.
    pub restore_token: Option<String>,
    /// How long to wait for a human to answer the consent dialog.
    pub consent_timeout: Duration,
}

impl Default for ScreenCastOptions {
    fn default() -> Self {
        Self {
            source_types: SOURCE_MONITOR,
            cursor_mode: CURSOR_EMBEDDED,
            persist_mode: PERSIST_FOREVER,
            restore_token: None,
            consent_timeout: Duration::from_secs(120),
        }
    }
}

fn parse_streams(results: &HashMap<String, portal::OwnedVariant>) -> Vec<Stream> {
    // `streams` is a(ua{sv}): each entry is (node_id, properties).
    let Some(v) = results.get("streams") else {
        return Vec::new();
    };
    let Ok(cloned) = v.try_clone() else {
        return Vec::new();
    };
    let Ok(list): Result<Vec<(u32, HashMap<String, portal::OwnedVariant>)>, _> =
        cloned.try_into()
    else {
        return Vec::new();
    };

    list.into_iter()
        .map(|(node_id, props)| {
            let get_str = |k: &str| -> Option<String> {
                props.get(k)?.try_clone().ok()?.try_into().ok()
            };
            let get_u32 = |k: &str| -> Option<u32> {
                props.get(k)?.try_clone().ok()?.try_into().ok()
            };
            let get_pair = |k: &str| -> Option<(i32, i32)> {
                props.get(k)?.try_clone().ok()?.try_into().ok()
            };
            Stream {
                node_id,
                id: get_str("id"),
                source_type: get_u32("source_type").unwrap_or(0),
                size: get_pair("size"),
                position: get_pair("position"),
            }
        })
        .collect()
}

impl ScreenCastSession {
    /// Open a session and negotiate streams.
    pub async fn open(
        connection: Connection,
        options: ScreenCastOptions,
    ) -> Result<Self, ScreenCastError> {
        // 1. CreateSession
        let opts: Options = portal::options([
            ("handle_token", portal::opt_string("deskdive_sc_session")),
            ("session_handle_token", portal::opt_string("deskdive_sc")),
        ]);
        let resp = portal::call_with_response(
            &connection,
            SCREENCAST_INTERFACE,
            "CreateSession",
            "deskdive_sc_session",
            Duration::from_secs(30),
            (opts,),
        )
        .await?;
        if !resp.ok() {
            return Err(ScreenCastError::Denied {
                code: resp.code,
                reason: resp.reason().to_string(),
            });
        }
        let session = resp
            .object_path("session_handle")
            .ok_or(ScreenCastError::NoSession)?;

        // 2. SelectSources — persist_mode plus a restore token is what makes the
        //    dialog a one-time cost.
        let mut opts = portal::options([
            ("handle_token", portal::opt_string("deskdive_sc_sources")),
            ("types", portal::opt_u32(options.source_types)),
            ("multiple", portal::opt_bool(false)),
            ("cursor_mode", portal::opt_u32(options.cursor_mode)),
            ("persist_mode", portal::opt_u32(options.persist_mode)),
        ]);
        if let Some(token) = &options.restore_token {
            opts.insert("restore_token".into(), portal::opt_string(token.clone()));
        }
        let resp = portal::call_with_response(
            &connection,
            SCREENCAST_INTERFACE,
            "SelectSources",
            "deskdive_sc_sources",
            Duration::from_secs(30),
            (&session, opts),
        )
        .await?;
        if !resp.ok() {
            return Err(ScreenCastError::Denied {
                code: resp.code,
                reason: resp.reason().to_string(),
            });
        }

        // 3. Start — the dialog appears here, unless the restore token was
        //    accepted, in which case this returns immediately.
        let opts: Options = portal::options([(
            "handle_token",
            portal::opt_string("deskdive_sc_start"),
        )]);
        let resp = portal::call_with_response(
            &connection,
            SCREENCAST_INTERFACE,
            "Start",
            "deskdive_sc_start",
            options.consent_timeout,
            (&session, "", opts),
        )
        .await?;
        if !resp.ok() {
            return Err(ScreenCastError::Denied {
                code: resp.code,
                reason: resp.reason().to_string(),
            });
        }

        let streams = parse_streams(&resp.results);
        if streams.is_empty() {
            return Err(ScreenCastError::NoStreams);
        }

        Ok(Self {
            connection,
            session,
            streams,
            restore_token: resp.string("restore_token"),
        })
    }

    pub fn session_path(&self) -> &OwnedObjectPath {
        &self.session
    }

    /// Obtain a file descriptor for the PipeWire remote backing these streams.
    ///
    /// This is the fd a PipeWire client connects to; without it the node ids
    /// above are not addressable.
    pub async fn pipewire_fd(&self) -> anyhow::Result<OwnedFd> {
        let reply = self
            .connection
            .call_method(
                Some(portal::PORTAL_SERVICE),
                portal::PORTAL_PATH,
                Some(SCREENCAST_INTERFACE),
                "OpenPipeWireRemote",
                &(&self.session, Options::new()),
            )
            .await?;
        let fd: OwnedFd = reply.body().deserialize()?;
        Ok(fd)
    }
}

/// Read the restore token stored for `app_id`, if any.
///
/// This reads the GVariant permission table directly, which holds one entry per
/// application. It is a convenience for callers that lost the token; the
/// authoritative value is whatever the last `Start` returned.
///
/// `app_id` matters: the table can contain several apps' tokens, and returning
/// another app's token would silently fail to skip the dialog.
pub fn cached_restore_token(app_id: &str) -> Option<String> {
    let path = permission_db_path()?;
    let bytes = std::fs::read(path).ok()?;
    extract_token_for(&bytes, app_id)
}

fn permission_db_path() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
        })?;
    Some(data.join("flatpak/db/screencast"))
}

/// Extract every UUID-shaped substring, in order of appearance.
///
/// Tokens are **not** clean printable runs: the table stores them glued to a
/// GVariant type signature, so the run reads `(va{sas})2509709f-5784-…`. An
/// exact-shape test on the whole run misses them entirely, which is why the
/// lookup returned `None` while a valid grant existed.
fn uuids_in(bytes: &[u8]) -> Vec<(usize, String)> {
    let runs = printable_runs(bytes);
    let mut out = Vec::new();
    for (run_index, run) in runs.iter().enumerate() {
        let chars: Vec<char> = run.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if i + 36 <= chars.len() {
                let candidate: String = chars[i..i + 36].iter().collect();
                if is_uuid_shaped(&candidate) {
                    out.push((run_index, candidate));
                    i += 36;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

/// Pull the restore token belonging to `app_id` out of the raw permission table.
///
/// The table is a GVariant blob and it holds an entry **per app id**. Scanning
/// for "the first UUID" is wrong: with several apps registered it returns
/// whichever entry happens to sit first. Measured here, the file held four
/// distinct tokens across two identities and a naive scan handed back a stale
/// token belonging to another app — which fails silently, because the caller
/// then just sees the consent dialog again.
///
/// So: locate the app id's run, then take the next UUID that follows it.
fn extract_token_for(bytes: &[u8], app_id: &str) -> Option<String> {
    let runs = printable_runs(bytes);
    // The app id is also glued to its GVariant signature (`(suv)ollama-agent`),
    // so match on containment rather than an exact run.
    let id_pos = runs.iter().position(|r| r.contains(app_id))?;

    uuids_in(bytes)
        .into_iter()
        .filter(|(run_index, _)| *run_index >= id_pos)
        .map(|(_, uuid)| uuid)
        .next()
}

/// Split a binary blob into runs of printable characters.
fn printable_runs(bytes: &[u8]) -> Vec<String> {
    let mut runs = Vec::new();
    let mut cur = String::new();
    for &b in bytes {
        if b.is_ascii_graphic() {
            cur.push(b as char);
        } else if !cur.is_empty() {
            runs.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        runs.push(cur);
    }
    runs
}

fn is_uuid_shaped(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(groups.iter())
            .all(|(want, g)| {
                g.len() == *want && g.chars().all(|c| c.is_ascii_hexdigit())
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape_accepts_a_real_token() {
        assert!(is_uuid_shaped("2509709f-5784-42dd-9f4c-db9d7c27cd0c"));
    }

    #[test]
    fn uuid_shape_rejects_other_strings() {
        assert!(!is_uuid_shaped("ollama-agent"));
        assert!(!is_uuid_shaped("2509709f578442dd9f4cdb9d7c27cd0c"));
        assert!(!is_uuid_shaped("2509709f-5784-42dd-9f4c"));
        assert!(!is_uuid_shaped("zzzzzzzz-5784-42dd-9f4c-db9d7c27cd0c"));
    }

    #[test]
    fn extract_token_finds_token_among_gvariant_noise() {
        // Mirrors the real file: binary header, app id, then the token.
        // Real layout: the token is glued to a GVariant signature, so it is not
        // a clean printable run.
        let mut blob = Vec::new();
        blob.extend_from_slice(b"GVariant\0\0\0main\0");
        blob.extend_from_slice(b"(suv)ollama-agent\0");
        blob.extend_from_slice(b"(va{sas})2509709f-5784-42dd-9f4c-db9d7c27cd0c\0");
        blob.extend_from_slice(&[0x9a, 0x01, 0xff]);
        let got = extract_token_for(&blob, "ollama-agent").unwrap();
        assert_eq!(got, "2509709f-5784-42dd-9f4c-db9d7c27cd0c");
    }

    #[test]
    fn token_is_scoped_to_the_requested_app_id() {
        // The real failure: two apps in one table. A naive "first UUID" scan
        // returned the other app's stale token, which silently fails to skip
        // the dialog.
        let mut blob = Vec::new();
        blob.extend_from_slice(b"GVariant\0\0\0main\0");
        blob.extend_from_slice(b"(suv)ollama-agent\0");
        blob.extend_from_slice(b"(va{sas})aaaaaaaa-1111-2222-3333-444444444444\0");
        blob.extend_from_slice(b"(suv)io.github.greenchai.DeskDiveLinux\0");
        blob.extend_from_slice(b"(va{sas})bbbbbbbb-5555-6666-7777-888888888888\0");
        blob.extend_from_slice(&[0x01, 0x02]);

        assert_eq!(
            extract_token_for(&blob, "io.github.greenchai.DeskDiveLinux").as_deref(),
            Some("bbbbbbbb-5555-6666-7777-888888888888"),
            "must return the token belonging to the requested app"
        );
        assert_eq!(
            extract_token_for(&blob, "ollama-agent").as_deref(),
            Some("aaaaaaaa-1111-2222-3333-444444444444")
        );
    }

    #[test]
    fn unknown_app_id_yields_no_token() {
        let blob = b"GVariant\0\0main\0some-other-app\0(va{sas})aaaaaaaa-1111-2222-3333-444444444444\0";
        assert_eq!(extract_token_for(blob, "io.github.greenchai.DeskDiveLinux"), None);
    }

    #[test]
    fn extract_token_returns_none_for_blob_without_token() {
        let blob = b"GVariant\0\0main\0ollama-agent\0".to_vec();
        assert_eq!(extract_token_for(&blob, "ollama-agent"), None);
    }

    #[test]
    fn persist_constants_match_the_portal_enum() {
        // Guards against transposing "app lifetime" and "forever", which would
        // silently downgrade a persistent grant.
        assert_eq!(PERSIST_NONE, 0);
        assert_eq!(PERSIST_APP, 1);
        assert_eq!(PERSIST_FOREVER, 2);
    }

    #[test]
    fn source_type_constants_are_distinct_bits() {
        assert_eq!(SOURCE_MONITOR & SOURCE_WINDOW, 0);
        assert_eq!(SOURCE_MONITOR & SOURCE_VIRTUAL, 0);
        assert_eq!(SOURCE_WINDOW & SOURCE_VIRTUAL, 0);
    }

    #[test]
    fn default_options_request_a_durable_grant() {
        let d = ScreenCastOptions::default();
        assert_eq!(
            d.persist_mode, PERSIST_FOREVER,
            "the whole point is not re-asking, so the default must persist"
        );
        assert!(d.restore_token.is_none());
    }

    #[test]
    fn parse_streams_reads_a_real_portal_reply_shape() {
        // (u a{sv}) as GNOME returned it: node 83, 1920x1080, source_type 1.
        let mut props: HashMap<String, portal::OwnedVariant> = HashMap::new();
        props.insert("id".into(), portal::opt_string("0"));
        props.insert("source_type".into(), portal::opt_u32(1));
        let mut results: HashMap<String, portal::OwnedVariant> = HashMap::new();
        results.insert(
            "streams".into(),
            portal::OwnedVariant::try_from(zbus::Variant::from(vec![(
                83u32,
                HashMap::from([
                    ("source_type".to_string(), portal::opt_u32(1)),
                ]),
            )]))
            .unwrap(),
        );
        let parsed = parse_streams(&results);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].node_id, 83);
        assert_eq!(parsed[0].source_type, 1);
    }

    #[test]
    fn parse_streams_tolerates_missing_key() {
        let results: HashMap<String, portal::OwnedVariant> = HashMap::new();
        assert!(parse_streams(&results).is_empty());
    }
}
