# touch-mouse fork of xwayland-satellite

Phone-style touch for RuneLite (and any X11 app matched by WM_CLASS). Branch `touch-mouse`,
based on upstream tag `v0.8.3`. All of the logic is in `src/server/event/touchmouse.rs`. The
hooks into upstream code are small:

- `src/server/event.rs`: `mod touchmouse;`, an early return at the top of the `wl_touch`
  handler, and `touchmouse::real_pointer(...)` calls in the pointer Enter / Leave / Motion /
  Button / Axis arms.
- `src/server/dispatch.rs`: one `on_commit` call in the `WlSurface` `Commit` arm.

## Rules (do not break these when changing it)

No timers, no randomness, no synthesized mouse paths, and one gesture = one mouse action. Button
events wait for the X client's own frame commits, never for a clock.

## Gestures

| Touch | Mouse |
|---|---|
| tap | left click (on lift) |
| hold, then lift | right click (on lift; hold >= `XWLS_TOUCH_HOLD`, default 400 ms) |
| one-finger drag | left drag |
| two-finger tap | right click at the first finger |
| two-finger drag | middle drag (camera) |
| pinch | wheel (zoom) |

Settings are environment variables read by satellite at startup: `XWLS_TOUCH_MOUSE` (class
substrings, default `runelite`, empty = off), `XWLS_TOUCH_FRAMES` (default 2), `XWLS_TOUCH_SLOP`
(default 12 px), `XWLS_TOUCH_PINCH` (default 48 px per notch), `XWLS_TOUCH_HOLD` (default 400 ms; only
picks the button, the click is still sent at the lift). niri spawns satellite, so set
them in niri's `environment { }` block.

## Audit log

Append-only, one file per local day: `~/.local/state/touch-mouse/YYYY-MM-DD.log` (code in
`src/audit.rs`). Earlier days are compressed to `.log.zst` with zstd when satellite starts or the
date rolls over, and never deleted. Read old days with `zstdcat` or `zstdless`. Set
`XWLS_AUDIT_DIR` to change the folder, or to an empty string to turn it off. Under cargo (tests,
`cargo run`) it is off unless `XWLS_AUDIT_DIR` is set, so test windows never reach the real log.

Every line starts with a local timestamp (ms, with UTC offset). Touch lines also carry
`input_time`, the compositor's own timestamp for that touch event (ms, monotonic clock).

It records satellite starts, X11 toplevel windows opening, closing or changing title (class and
title; RuneLite's title includes the character name), and for every touch gesture: each finger
down and up (position, how long it was held, what it was classified as) plus each mouse event it
produced (button, press or release, cursor position, frames waited). Touchpad and mouse input is
not logged. Example tap:

    2026-12-29T23:50:01.120+11:00 touch down finger=0 at=(612,402) input_time=8123401 window=0x600003 class="net-runelite-launcher-Launcher" title="RuneLite - CharacterName"
    2026-12-29T23:50:01.214+11:00 touch up finger=0 at=(613,402) held=94ms input_time=8123495 -> left-click
    2026-12-29T23:50:01.215+11:00 mouse left press at=(612,402) frames=5
    2026-12-29T23:50:01.236+11:00 mouse left release at=(612,402) frames=6

Size: about 300 bytes per tap. Heavy touch play is roughly 0.4 MB/hour raw and much less once
compressed.

### Trusted timestamps

`tools/touch-mouse-anchor` (installed to `~/.local/bin`, run every 30 minutes by the user timer
`touch-mouse-anchor.timer`) sends the SHA-256 of each daily log that has grown to an RFC 3161
timestamp authority (DigiCert, falling back to Sectigo). Only the hash leaves the machine. The
signed tokens and an index go to `anchors/` next to the logs. A token proves the first N bytes of
that day's log existed, unchanged, at the authority's time.

`touch-mouse-verify [YYYY-MM-DD]` re-hashes each stamped prefix and checks each token's
signature as of its issue time. It prints OK/FAIL per stamp and fails on any edit to stamped
content. Run `touch-mouse-anchor` by hand to stamp immediately (e.g. right after a session).

Limits: the logs are written on this machine, so the stamps prove that a log existed by a given
time and wasn't edited afterwards. They can't prove the log was truthful when it was written.
Lines written since the last stamp are unprotected until the next run.

Install:

    install -m755 tools/touch-mouse-anchor tools/touch-mouse-verify ~/.local/bin/
    install -m644 tools/systemd/touch-mouse-anchor.{service,timer} ~/.config/systemd/user/
    systemctl --user daemon-reload && systemctl --user enable --now touch-mouse-anchor.timer

## Build / install

    cd ~/.local/src/xwayland-satellite-touch
    nice -n 19 cargo build --release -j 4
    install -m755 target/release/xwayland-satellite ~/.local/bin/xwayland-satellite-touch

niri (cfg/misc.kdl):

    xwayland-satellite {
        path "/home/lily/.local/bin/xwayland-satellite-touch"
    }

Swapping the binary or the path kills every X11 app (RuneLite, the Jagex Launcher). Close them
first, then `pkill -f '^\S*xwayland-satellite'` (pkill -x can't match: the process name is cut off at 15 chars). niri starts
the new one when the next X11 app connects. To roll back, delete the block and do the same.

## After a big system update

1. `pacman -Q xwayland-satellite niri xorg-xwayland`. If xwayland-satellite has a new upstream
   tag, rebase: `git fetch upstream --tags && git rebase --onto vX.Y.Z v0.8.3 touch-mouse`. The conflict
   surface is the hooks listed above.
2. Rebuild and reinstall (above). Run `cargo test --release --lib`. In the integration suite,
   `window_properties_after_reparent` is flaky upstream too.
3. Check whether upstream has added its own touch-to-pointer handling (grep the changelog and
   `src/server/event.rs` for touch), and whether niri still accepts `xwayland-satellite { path }`
   (`niri validate`).
