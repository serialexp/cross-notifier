# Changelog

## 0.12.0 (2026-12-11)

### Features

- migrate rendering to wgpu-gameui and restore popup action buttons
- adopt intrinsic declarative layout
- resolve local exclusive notifications and show action failures
- manage ongoing notification lifecycle
- adopt the Forge theme on wgpu-gameui 0.6.0
- mark notifications that came in through a server
- give the notification center the popup's drop shadow
- replace Reconnect with a Test button that checks the form's values
- show how many servers are connected at the top of the tray menu
- restyle toasts and notification center to the redesign
- end a collapsed card's body in an ellipsis
- add do not disturb and fill out the tray menu
- right-align server states in the tray menu
- group repeated notifications
- complete repeats that carry the same action
- rebuild settings on gameui's settings view
- show who resolved an exclusive notification
- put dark logos on a light plate
- keep notification icons in a content-hashed cache

### Bug Fixes

- correct notification stacking and animation
- handle wrapped calendar diagnostics
- improve popup startup and queue visibility
- put the popup back in the top-right each time it shows
- keep expired notifications in the notification center by default
- keep server-expired notifications in the notification center
- drop the macOS window shadow on the popup and center
- bring the settings window to the front when it opens
- stop a replaced server client at once
- open a gameui frame before each window render

### Refactoring

- migrate settings window from egui to wgpu-gameui
- drop the unused font-metrics overlay setting

### Chores

- upgrade to wgpu 30 and wgpu-gameui 0.7.0

### Styles

- simplify snooze retention check

### Build

- consume wgpu-gameui from crates.io
- use wgpu-gameui 0.3.0
- update wgpu-gameui to 0.3.1
- use wgpu-gameui 0.8.1

