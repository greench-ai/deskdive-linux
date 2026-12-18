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

## Continuous streaming

```console
$ deskdive-linux watch --fps 10 --seconds 5
streaming node 82 at 1920x1080, 10 fps requested
frame 25 at 3.35s (7.5 fps) -> /tmp/deskdive-linux-live.png (56.3% non-black)
stopped after 45 frames in 5.02s (8.97 fps), last frame 56.3% non-black
```

`FrameStream` spawns `gst-launch-1.0` with `fdsink` writing **raw RGBA frames**
to a pipe, and reads them at a fixed stride in a background thread. The channel
is **newest-frame-wins**: when it is full the oldest frame is dropped, because a
control loop wants the latest state, not every frame. Frames were confirmed to
differ between runs, so this is live, not a repeated still.

Cost at 1920x1080 is ~8.3 MB per frame; request only the rate you can consume.

## Small vision models

`deskdive-linux describe` captures a frame and asks a local model about it.
Benchmarks and caveats in [`docs/small-vision-models.md`](docs/small-vision-models.md);
the headline numbers on a CPU-only Ryzen 7 5825U:

| Input | Time |
| --- | --- |
| text only | 286 ms |
| 384px frame | 4.3 s |
| **512px frame** | **3.6-4.7 s** |
| 768px frame | 10.2 s |

Image tokens dominate: ~25-40 ms each. Two rules fall out of the measurements:

* **Thinking must be off.** `think: true` made `lfm3-vl:2b` spend its whole
  token budget reasoning and return an **empty** answer. `describe` always
  disables it and treats an empty reply as a failure.
* **Do not ask it for coordinates.** The same model asked for a click target
  returned the entire screen as the bounding box. Use `xwininfo`/AT-SPI for
  targets and let the model choose among *named* elements.

A frame that is effectively black is refused rather than sent — a locked session
produces a valid, all-black stream, and a model will confidently describe
nothing.

## Frame capture: portal -> PipeWire -> PNG

Session negotiation alone is not pixels. The portal gives a PipeWire remote fd
plus a node id, and something has to read frames off that fd.

This crate delegates to `gst-launch-1.0` with `pipewiresrc`, which needs **no
build-time C dependency** — only the `gstreamer1.0-pipewire` runtime plugin that
most desktops already have. Linking `libpipewire` and writing a main-loop
consumer would work too, but it raises the bar for anyone building this.

```console
$ deskdive-linux stream
session ... opened in 0.02s with 1 stream(s)
  node_id=84 id=Some("0") source_type=1 size=Some((1920, 1080))
pipewire remote fd acquired; capturing node 84
captured 1920x1080 from stream in 0.24s -> /tmp/deskdive-linux-stream.png (53.5% non-black)
```

### The fd trap

`OpenPipeWireRemote` returns a **unix fd**, delivered over D-Bus as a *handle
index* plus a separate fd list — **not** as a plain integer. Reading only the
integer yields `0` (stdin), and the consumer then hangs with no error at all.
Measured exactly that: a naive unpack produced `fd=0`, gstreamer sat for 60 s and
timed out. The descriptor has to come from the fd list (`call_with_unix_fd_list`
on the client side).

A second trap: Rust sets `CLOEXEC` on descriptors it owns, so a spawned
`gst-launch-1.0` inherits nothing and also hangs. `frame::InheritableFd` clears
the flag for the duration and restores it on drop.

### Requirements

```sh
sudo apt install gstreamer1.0-tools gstreamer1.0-pipewire
```

`deskdive-linux doctor` reports whether `pipewiresrc` is actually available.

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
xdg-desktop-portal).

### The application id must be claimed, not inferred

This mattered enough to be a bug. Without an explicit claim, GNOME *infers* the
app id from the process's launcher, and on this machine that produced
`ollama-agent` for every run — taken from the systemd cgroup scope
`app-ollama\x2dagent-14437.scope`. Renaming the binary, `env -i`, and unsetting
`GIO_LAUNCHED_DESKTOP_FILE` all failed to change it.

That is unusable in the general case: a grant filed under `ollama-agent` does
not exist on any machine without that agent installed.

So the crate **claims its own id** before asking for a grant, using
`org.freedesktop.host.portal.Registry`:

```console
$ deskdive-linux stream --probe-only
registered app id io.github.greenchai.DeskDiveLinux
reusing saved grant 01d22137-cdc8-43f9-8123-2cb33f2654e9
session ... opened in 0.02s with 1 stream(s)
```

Verified from a clean environment (`env -i`, no agent variables, no cgroup
change): registration succeeds and the saved grant is reused in 0.02 s.

Registration requires an installed `.desktop` file whose **filename equals the
app id**; the portal rejects ids it cannot resolve
(`App info not found for '<id>'`). The crate ships
`io.github.greenchai.DeskDiveLinux.desktop` and treats registration as
best-effort — if a portal lacks the interface, capture still works, it simply
falls back to the inferred id.

To force the dialog again, delete the entry:

```sh
rm ~/.local/share/flatpak/db/screencast
```

`deskdive-linux stream --forget` ignores the saved token without deleting it.

Note that the table holds **one entry per app id**, so reading it must match on
the id. A naive "first UUID in the file" scan returns another app's token and
silently fails to skip the dialog; `cached_restore_token(app_id)` matches on the
id, and a regression test pins that behaviour.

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
| `stream` | Open a ScreenCast session and capture one real frame; reuses a saved grant |
| `watch` | Stream frames continuously at a chosen fps, saving the newest as PNG |
| `describe` | Capture a frame and ask a local vision model about it |
| `info` | Capture metadata as JSON |

## What is not done yet

Stated plainly so nobody mistakes this for finished:

- **No closed control loop.** Capture (`watch`), inspection (`describe`) and
  input (`move`) all work, but nothing yet chains them into look-decide-act.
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

No `libpipewire` or `libei` development headers are needed for capture or input:
capture is a file via the portal, and input is plain D-Bus. (They are only
needed once frame consumption off the PipeWire fd is implemented.)

For a stable portal identity, install the shipped desktop entry:

```sh
cp io.github.greenchai.DeskDiveLinux.desktop ~/.local/share/applications/
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

**The filename must equal the app id.** `org.freedesktop.host.portal.Registry`
resolves the id by looking for `<id>.desktop`, so a file named
`deskdive-linux.desktop` is rejected with
`App info not found for 'io.github.greenchai.DeskDiveLinux'`. Verified both ways.

Adjust `Exec=` to the binary's absolute path if it is not on `PATH`.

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
