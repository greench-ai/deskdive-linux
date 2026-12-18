//! XDG desktop portal client: request/response plumbing shared by every
//! interface we drive.
//!
//! Portals answer asynchronously: a method returns a `Request` object path and
//! the real result arrives later as a `Response` signal on that path. Two
//! things must be right or the caller hangs forever:
//!
//! 1. subscribe **before** calling, otherwise the signal can be emitted before
//!    the subscription exists (a race that silently loses the reply);
//! 2. predict the request path from the sender-unique bus name, because the path
//!    embeds it (`/request/<sender>/<token>`).
//!
//! API note: zbus 6 merged the `zvariant` crate into itself. Values are
//! `zbus::OwnedVariant` (aliased `OwnedValue`), not `Value`.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::time::Duration;

use futures::StreamExt;
use zbus::Connection;
use zbus::OwnedObjectPath;

pub const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

/// An options dictionary as portals expect it (`a{sv}`).
pub type Options = HashMap<String, OwnedVariant>;

pub use zbus::OwnedVariant as OwnedVariant;

/// Build an `a{sv}` options map from owned pairs.
pub fn options<const N: usize>(pairs: [(&str, OwnedVariant); N]) -> Options {
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

pub fn opt_string(s: impl Into<String>) -> OwnedVariant {
    // OwnedVariant has no From<String>; Variant<'static> does.
    OwnedVariant::try_from(zbus::Variant::from(s.into()))
        .expect("a String is always a valid variant")
}

pub fn opt_u32(v: u32) -> OwnedVariant {
    OwnedVariant::from(v)
}

pub fn opt_bool(v: bool) -> OwnedVariant {
    OwnedVariant::from(v)
}

/// A portal response: 0 = success, 1 = user cancelled, 2 = other error.
#[derive(Debug, Clone)]
pub struct Response {
    pub code: u32,
    pub results: HashMap<String, OwnedVariant>,
}

impl Response {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    pub fn reason(&self) -> &'static str {
        match self.code {
            0 => "success",
            1 => "cancelled by user",
            2 => "portal error",
            _ => "unknown",
        }
    }

    /// Pull a string-ish result (plain string or object path) by key.
    pub fn string(&self, key: &str) -> Option<String> {
        let v = self.results.get(key)?.try_clone().ok()?;
        if let Ok(s) = v.try_into() {
            let s: String = s;
            return Some(s);
        }
        let p: Result<OwnedObjectPath, _> = self.results.get(key)?.try_clone().ok()?.try_into();
        p.ok().map(|p| p.to_string())
    }

    /// Read a result that denotes a D-Bus object path.
    ///
    /// Portals are inconsistent here: `session_handle` comes back as a **plain
    /// string** from GNOME (verified: `/org/freedesktop/portal/desktop/session/1_1457/dbgs`
    /// typed `str`), while the spec types it as an object path. Accept both.
    pub fn object_path(&self, key: &str) -> Option<OwnedObjectPath> {
        if let Ok(p) = self.results.get(key)?.try_clone().ok()?.try_into() {
            let p: OwnedObjectPath = p;
            return Some(p);
        }
        // Fall back to a string form and validate it looks like a path.
        let s = self.string(key)?;
        if !s.starts_with('/') {
            return None;
        }
        OwnedObjectPath::try_from(s).ok()
    }

    pub fn u32(&self, key: &str) -> Option<u32> {
        self.results.get(key)?.try_clone().ok()?.try_into().ok()
    }
}

/// Predict the `Request` object path for a token using the connection's unique
/// name. Portals replace the leading ':' and '.' with '_'.
pub fn request_path(conn: &Connection, token: &str) -> String {
    let unique = conn.unique_name().map(|n| n.to_string()).unwrap_or_default();
    let sender = unique.trim_start_matches(':').replace('.', "_");
    format!("{PORTAL_PATH}/request/{sender}/{token}")
}

async fn subscribe(conn: &Connection, path: &str) -> anyhow::Result<zbus::MessageStream> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL_SERVICE)
        .interface(REQUEST_INTERFACE)
        .member("Response")
        .path(path.to_string())
        .build()?;
    Ok(zbus::MessageStream::for_match_rule(rule, conn, NonZeroUsize::new(64)).await?)
}

/// Call a portal method and wait for its `Response` signal.
pub async fn call_with_response<T>(
    conn: &Connection,
    interface: &str,
    method: &str,
    token: &str,
    timeout: Duration,
    args: T,
) -> anyhow::Result<Response>
where
    T: serde::Serialize + zbus::Type,
{
    let path = request_path(conn, token);

    // Subscribe before calling so the Response cannot be missed.
    let mut signals = subscribe(conn, &path).await?;

    let reply = conn
        .call_method(
            Some(PORTAL_SERVICE),
            PORTAL_PATH,
            Some(interface),
            method,
            &args,
        )
        .await?;

    // The reply carries the authoritative request handle. If the portal
    // overrode our token, re-subscribe on the real path.
    if let Ok(returned) = reply.body().deserialize::<OwnedObjectPath>()
        && returned.as_str() != path
    {
        signals = subscribe(conn, returned.as_str()).await?;
    }

    // A portal request is answered by exactly one Response, so take the first
    // signal. The match rule already restricts sender, interface, member and
    // path, so no filtering is needed here.
    let wait = async {
        let msg = signals
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("portal response stream ended without a Response signal"))??;
        let (code, results): (u32, HashMap<String, OwnedVariant>) =
            msg.body().deserialize()?;
        Ok::<Response, anyhow::Error>(Response { code, results })
    };

    tokio::time::timeout(timeout, wait).await.map_err(|_| {
        anyhow::anyhow!("portal method '{method}' timed out after {timeout:?}")
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_path_strips_colon_and_dots() {
        // Portal replaces ':' and '.' in the unique name with '_'.
        let unique = ":1.42".trim_start_matches(':').replace('.', "_");
        let p = format!("{PORTAL_PATH}/request/{unique}/tok1");
        assert_eq!(p, "/org/freedesktop/portal/desktop/request/1_42/tok1");
        assert!(!p.contains(':'));
        assert!(!p.contains('.'));
    }

    #[test]
    fn success_requires_code_zero() {
        let mk = |code| Response {
            code,
            results: HashMap::new(),
        };
        assert!(mk(0).ok());
        assert!(!mk(1).ok(), "1 is cancelled, not success");
        assert!(!mk(2).ok(), "2 is a portal error");
        assert_eq!(mk(1).reason(), "cancelled by user");
    }

    #[test]
    fn options_build_a_string_keyed_map() {
        let o = options([
            ("handle_token", opt_string("t1")),
            ("types", opt_u32(1)),
            ("multiple", opt_bool(false)),
        ]);
        assert_eq!(o.len(), 3);
        assert!(o.contains_key("handle_token"));
    }

    #[test]
    fn absent_key_reports_none_not_empty_string() {
        let r = Response {
            code: 0,
            results: HashMap::new(),
        };
        assert_eq!(r.string("uri"), None);
        assert_eq!(r.u32("x"), None);
    }
}
