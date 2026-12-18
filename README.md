# deskdive-linux

Native desktop **capture and control for GNOME/Wayland**, via the XDG desktop
portal. Written in Rust. Built because the parts of
[DeskDive](https://github.com/lymvista/DeskDive) that matter on GNOME do not
work there.

MIT OR Apache-2.0.

---

## Why this exists

DeskDive's Wayland backend picks its capture path by desktop name: KDE gets
`KWin ScreenShot2`, everything else gets `grim`. GNOME falls into the `grim`
branch, and `grim` speaks `zwlr_screencopy_manager_v1` — a global Mutter **does
not implement**. Measured on Ubuntu 26.04 / GNOME 50 (Mutter 18) by enumerating
the live compositor's globals:

```
zwlr_screencopy_manager_v1          ABSENT
wlr_screencopy_manager_v1           ABSENT
ext_image_copy_capture_manager_v1   ABSENT
org_kde_kwin_screenshot             ABSENT
zwlr_layer_shell_v1                 ABSENT
```

So on GNOME there is no capture and no layer-shell HUD through those protocols.
The remaining route is the **XDG desktop portal**, which GNOME does implement.
This crate implements that route.

## Three measured findings that shaped the design

Everything below was verified on this machine, not inferred.

### 1. XWayland capture is black; the portal is the only source of real pixels

Capturing the X11 root window under XWayland returns an **all-black** frame —
1 unique colour in a 160×90 sample. Native Wayland surfaces are not composited
into the X root. This is not a DeskDive bug: an unrelated tool fails the same
way (`PIL.ImageGrab` → `X get_image failed: error 8`).

Through the portal, the same screen yields **1599 unique colours, mean
brightness 15.6**. That gap is the whole reason this crate exists.

### 2. XTEST is silently dropped on GNOME/Wayland — so this crate does not use it

XTEST is advertised, and `xtest_fake_input` returns success, while nothing is
delivered:

| Probe | Result |
| --- | --- |
| `query_pointer` before/after `xtest_fake_input(MOTION_NOTIFY)` | `960,540` → `960,540` |
| XTEST `KEY_PRESS` into our own focused window | **0 events received** |
| `warp_pointer(…, 321, 211)` on the same connection | `960,540` → `321,211` ✅ |

A capability check of the form `xtest_get_version(2,2)` therefore reports
`[ok] Input injection available` on a display where injection does nothing.
`deskdive-linux` uses `RemoteDesktop` instead, where the compositor performs the
injection after the user consents.

### 3. A black frame is a *successful* portal call

The portal happily returns `code 0` for a frame with no content — for example
while the session screen is locked (`org.gnome.ScreenSaver.GetActive` → `true`)
or blanked. Feeding that to a vision model produces confident nonsense.

So `Screenshot::nonzero_fraction()` and `is_blank()` exist, and `doctor` warns
rather than reporting success.

## Persistent consent: ask once, never again

The `Start` dialog is the main obstacle to automating `ScreenCast`. The portal
has a mechanism for it, and it works on GNOME:

* `SelectSources` with **`persist_mode = 2`** asks for a grant that lasts until
  explicitly revoked.
* A successful `Start` then returns a **`restore_token`**.
* Pass that token back into `SelectSources` on later sessions and the dialog is
  skipped entirely.

Measured on Ubuntu 26.04 / GNOME 50:

```
first run:  dialog shown, Start -> 1 stream (node 83, 1920x1080)
            restore_token 2509709f-5784-42dd-9f4c-db9d7c27cd0c
later runs: session opened in 0.01s, same stream, no dialog
```

```console
$ deskdive-linux stream --probe-only
reusing saved grant 2509709f-5784-42dd-9f4c-db9d7c27cd0c
session /org/freedesktop/portal/desktop/session/1_1458/deskdive_sc opened in 0.01s with 1 stream(s)
  node_id=83 id=Some("0") source_type=1 size=Some((1920, 1080))
consent was reused (fast open means the grant was reused)
```

The grant is stored per **application id** in
`~/.local/share/flatpak/db/screencast` (a GVariant table written by
xdg-desktop-portal). The app id comes from `GIO_LAUNCHED_DESKTOP_FILE` when set,
otherwise the executable name — so a child process inherits its launcher's
identity, and launching from a *different* `.desktop` entry produces a
*different* grant and a fresh dialog. If the token is ever lost, the table on
disk can be scanned for it (`screencast::cached_restore_token`).

To force the dialog again, delete the entry:

```sh
rm ~/.local/share/flatpak/db/screencast
```

`deskdive-linux stream --forget` ignores the saved token without deleting it.

## What works today

```console
$ deskdive-linux doctor
deskdive-linux diagnostics
[ok] Screenshot portal
[ok] RemoteDesktop portal (input)
[ok] ScreenCast portal (needs consent dialog)
[ok] live capture 1920x1080 (53.5% non-black)
```

```console
$ deskdive-linux shot -o /tmp/frame.png
captured 1920x1080 -> /tmp/frame.png (52.64% non-black)
```

| Command | Behaviour |
| --- | --- |
| `doctor` | Reachability of each portal, then one real capture with a blank-frame warning |
| `shot -o FILE` | One screenshot through the portal, saved as PNG |
| `move X Y` | Absolute pointer move via `RemoteDesktop` (consent dialog) |
| `stream` | Open a ScreenCast session; reuses a saved grant, no dialog after the first |
| `info` | Capture metadata as JSON |

## What is not done yet

Stated plainly so nobody mistakes this for finished:

- **Frame consumption is not wired up.** Session negotiation works and yields
  a real PipeWire node (83 at 1920x1080) plus a remote fd, but no client reads
  frames off that fd yet, so `stream` proves the pipeline and stops short of
  pixels. `libpipewire-0.3-dev` and the `pipewire` crate are the intended route;
  `gst-launch-1.0` with `pipewiresrc` is a working fallback.
- **Input is not verified end-to-end.** `RemoteDesktop` and `InputCapture` are
  exported by the portal *and* implemented by `org.freedesktop.impl.portal.desktop.gnome`,
  and `NotifyPointerMotionAbsolute` is a direct D-Bus method needing no `libei`
  headers. But `Start` blocks on a consent dialog that a headless agent cannot
  click, so `move` is implemented and unproven.
- **No HUD/overlay.** Mutter lacks `zwlr_layer_shell_v1`, so a DeskDive-style
  pill overlay needs a different strategy.
- **No AI integration.** This is the capture/control substrate only.

## Requirements

- GNOME (Mutter) on Wayland, or any desktop exposing the standard portals.
- `xdg-desktop-portal` and `xdg-desktop-portal-gnome`.
- Rust 1.89+.

No `libpipewire` or `libei` development headers are needed: capture is a file
via the portal, and input is plain D-Bus.

## Build and test

```sh
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

Verified on Ubuntu 26.04, Rust 1.98.1: **14 tests pass**, clippy clean under
`-D warnings`.

## How the portal plumbing works

Portals are asynchronous: the method returns a `Request` object path and the
real answer arrives later as a `Response` signal. Two details cause hangs if
you get them wrong, and both are handled in `src/portal.rs`:

1. **Subscribe before calling.** The signal can fire before a
   post-call subscription exists, and the reply is then lost forever.
2. **Predict the request path** from the connection's unique name, because the
   path embeds it (`/request/<sender>/<token>`, with `:` and `.` replaced by
   `_`). The method's own return value is then compared against the prediction
   and re-subscribed if the portal overrode the token.

A `Response` code of `0` means success; `1` means the user cancelled. Treating
any non-zero as "error" hides a deliberate refusal, so `Response::reason()`
distinguishes them.

## Licence

MIT OR Apache-2.0. See `LICENSE-MIT` and `LICENSE-APACHE`.

Not affiliated with DeskDive or OpenAI. "DeskDive" is referenced only to
describe the upstream behaviour this crate works around.
