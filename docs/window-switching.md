# Window switching

Wayland-enabled Rofi can search and activate existing applications with:

```sh
rofi -show window
```

This uses `wlr-foreign-toplevel-management-unstable-v1`, not i3/Sway IPC. Weld
implements version 2, compatible with Rofi 2.0's negotiated protocol version.
The separate `ext-foreign-toplevel-list-v1` protocol supports capture discovery;
it does not supply the activation requests used by Rofi's window mode.

The switcher lists mapped applications admitted to local window management,
including native Wayland and XWayland windows on inactive workspaces. It excludes
layer surfaces, popups, vacant slots and headless applications held outside local
management. Admitting a headless application to the desktop makes it eligible.
Moving away from a workspace keeps its applications searchable without claiming
they are visible on an output or requiring them to keep rendering.

Titles, application IDs, visible output membership, activation and fullscreen
state update as desktop policy changes. Inventory publication skips unchanged
state; content-only client commits do not require new protocol updates.

Activation first reveals the owning workspace using the existing workspace
policy, then selects the exact current occupant through the ordinary window
intent. It does not transfer remote-control ownership. Requests must identify
the advertised desktop seat; application-specific input contexts still resolve
to that seat. Session locking blocks requests and cancels pending ones.

Close requests follow normal window-close/dismissal policy. Fullscreen requests
use the existing reversible fullscreen policy, with output selection retained by
the window manager. Minimize/maximize and animation-rectangle requests are hints
that Weld currently ignores; inactive workspaces are not reported as minimized.
Version 3 parent events are not advertised.

`weld-window` projects managed state into owned `weld-app`/`weld-core` inventory.
The native host owns Wayland resources and a bounded request queue. Requests are
revalidated at policy dispatch, so removed/unmapped occupants and stale protocol
handles cannot activate a replacement window. Destroying a handle suppresses
reannouncement until that window leaves the inventory. Stopping a manager stops
new announcements while existing handles retain their normal lifetime.

Validation uses real socket clients without a display or GPU, plus an ECS test
that selects a non-recent window on another workspace:

```sh
cargo test -p weldwm -p weld-core -p weld-i3-quirks --lib --test behavior switcher --locked -- --include-ignored --test-threads=1
```

The native fixture requires `XDG_RUNTIME_DIR`. Tests also cover metadata/state
updates, unchanged snapshots, hidden windows, remapping, close/fullscreen,
manager stop, handle destruction, request bounds, remote-seat rejection and
session-lock cancellation.

References: [Rofi 2.0 window mode](https://github.com/davatorium/rofi/blob/2.0.0/source/modes/wayland-window.c),
[WLR protocol definition](https://gitlab.freedesktop.org/wlroots/wlr-protocols/-/blob/master/unstable/wlr-foreign-toplevel-management-unstable-v1.xml).
