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
