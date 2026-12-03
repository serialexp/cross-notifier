# TODO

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

## wgpu-gameui: SurfacePainter draws zero-thickness structural lines

Forge's `FloatingSurfaceChrome` (toast, curve key, ...) pads `lines` with
zero-thickness placeholders. `SurfacePainter::paint_post_content` passes
them to `edge_line`, which counts each as a dropped degenerate primitive,
so `DebugReport` flags every toast as `dropped_degenerate`. The daemon's
cards no longer use that chrome (they paint their own surface with no
structural lines), but the fix still belongs in gameui: skip
`thickness <= 0` lines inside `SurfacePainter` (or use `Option` slots).

## wgpu-gameui: line clamp with an ellipsis

The redesign clamps a collapsed card body to two lines ending in "…"
(`-webkit-line-clamp: 2`). gameui's `TextBlock` only ellipsizes a single
line, so `card.rs` clips the wrapped body to two lines with no "…". Add a
`with_max_lines(n)` (wrap, then ellipsize the last kept line) to
`TextBlock` and use it for the collapsed body.
