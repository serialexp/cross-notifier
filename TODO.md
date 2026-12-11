# TODO

## wgpu-gameui dependency notes are stale (daemon)

`bin/daemon/Cargo.toml` says gameui "0.7.0 is not on crates.io; pinned to
its release tag on gothab" next to a `v0.8.1` tag, and CLAUDE.md also says
it is not on crates.io. Check whether it is published there now and either
switch to the crates.io dependency or fix both comments.

## Expired notification UI (daemon)

When the server broadcasts an `expired` message (new WS message type added
alongside `wait` / `maxWait` long-polling), the daemon currently dismisses
the popup and files it in the notification center with a disabled
"Timed out" pill in place of its actions. Bart's intended popup behavior:
keep the card on screen with that same pill, so the user still sees what
happened but can no longer respond.

Touches:
- `daemon/src/notification.rs` — add a `timed_out: bool` state on the in-memory notification.
- Action button rendering (search for where `payload.actions` are drawn) — branch on `timed_out`.
- `daemon/src/main.rs::AppEvent::NotificationExpired` — set the flag instead of dismissing (the center already renders the pill via `StoredNotification::timed_out`).

## Start at Login on Linux and Windows

`autostart.rs` only implements macOS (a LaunchAgent), so the tray hides its
"Start at Login" item elsewhere (`autostart::SUPPORTED`). The redesign's
tray page says Linux should use a systemd user service; Windows would use
the Run registry key or a Startup-folder shortcut.

## wgpu-gameui: SurfacePainter draws zero-thickness structural lines

Forge's `FloatingSurfaceChrome` (toast, curve key, ...) pads `lines` with
zero-thickness placeholders. `SurfacePainter::paint_post_content` passes
them to `edge_line`, which counts each as a dropped degenerate primitive,
so `DebugReport` flags every toast as `dropped_degenerate`. The daemon's
cards no longer use that chrome (they paint their own surface with no
structural lines), but the fix still belongs in gameui: skip
`thickness <= 0` lines inside `SurfacePainter` (or use `Option` slots).

## Settings window: cursor shapes on Linux

On Linux the settings window draws its own frame (`OWN_FRAME`), so its
edges resize it through `TitleBar::resize_edge` → `drag_resize_window`.
The daemon never sets a cursor, so the pointer doesn't change to a resize
arrow over those edges (or to a text caret over the text fields). gameui
already tracks a `CursorState`; the settings window should read it each
frame and call `window.set_cursor`, picking the resize shape from
`resize_edge` itself.
