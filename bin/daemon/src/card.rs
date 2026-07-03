// Notification card rendering (wgpu-gameui DrawList).
// Draws a single notification card with status bar, icon, title, message, and source text.

use wgpu_gameui::layout::Rect as GRect;
use wgpu_gameui::{DrawList, FontHandle, TextBlock, WrapMode};

use crate::icon;
use crate::notification::Notification;

pub const CARD_W: f32 = 300.0;
pub const PADDING: f32 = 10.0;
pub const ICON_SIZE: f32 = icon::ICON_SIZE as f32;
const ICON_GAP: f32 = 8.0;
pub const STATUS_BAR_W: f32 = 3.0;
pub const SECTION_GAP: f32 = 4.0;
pub const MAX_VISIBLE: usize = 4;
pub const STACK_PEEK: f32 = 20.0;
const STACK_SHRINK: f32 = 0.02; // each stacked card shrinks by 2%

/// UI text size and derived line box height. gameui derives a TextBlock's line
/// height as `font_size * 1.25`, so `LINE_H` matches what `measure_text` reports.
pub const FONT_SIZE: f32 = 14.0;
pub const LINE_H: f32 = FONT_SIZE * 1.25;

const TEXT_COLOR: [f32; 4] = [0.95, 0.95, 0.95, 1.0];
const MUTED_COLOR: [f32; 4] = [0.5, 0.5, 0.5, 1.0];
const CARD_BG: [f32; 4] = [0.15, 0.15, 0.18, 0.95];
const CARD_BG_HOVER: [f32; 4] = [0.22, 0.22, 0.26, 1.0];
const CARD_BG_STACKED: [f32; 4] = [0.15, 0.15, 0.18, 0.85];

// Action-button + dismiss-button styling. Shared with the notification center
// (`center.rs` re-exports these) so both renderers stay visually identical.
pub const ACTION_BTN_H: f32 = 24.0;
pub const ACTION_BTN_GAP: f32 = 6.0;
pub const ACTION_BTN_PAD_X: f32 = 10.0;
pub const ACTION_BTN_BG: [f32; 4] = [0.25, 0.25, 0.28, 1.0];
pub const ACTION_BTN_HOVER: [f32; 4] = [0.35, 0.35, 0.38, 1.0];
const ACTION_BTN_LOADING: [f32; 4] = [0.18, 0.18, 0.20, 1.0];
/// Size (square) of the X dismiss button shown on cards that have actions.
const DISMISS_BTN_SIZE: f32 = 18.0;
const DISMISS_BTN_HOVER: [f32; 4] = [0.5, 0.3, 0.3, 1.0];
/// Corner radius for card backgrounds and action buttons.
const CARD_RADIUS: f32 = 6.0;
const BTN_RADIUS: f32 = 4.0;

/// Axis-aligned rectangle in logical pixels, used for hit-testing popup
/// buttons. Kept here so draw and hit-test share one geometry source.
#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        let (px, py) = (px as f32, py as f32);
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

pub fn status_color(status: &str) -> [f32; 4] {
    match status {
        "success" => [0.2, 0.8, 0.3, 1.0],
        "warning" => [1.0, 0.8, 0.0, 1.0],
        "error" => [0.9, 0.2, 0.2, 1.0],
        _ => [0.3, 0.5, 0.9, 1.0], // info (default)
    }
}

/// Convert a linear [f32;4] color (0..1) to the 8-bit RGBA a `TextBlock` wants.
fn text_rgba(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[3] * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// A single-line, ellipsized text block in the UI font at the standard size.
fn line_block(font: &FontHandle, text: &str, x: f32, y: f32, max_w: f32, color: [f32; 4]) -> TextBlock {
    let c = text_rgba(color);
    TextBlock::new(text, x, y)
        .with_size(FONT_SIZE)
        .with_max_width(max_w)
        .with_rgba(c[0], c[1], c[2], c[3])
        .with_ellipsis()
        .with_font(font.clone())
}

/// Measured width of `text` in the UI font (single line, unconstrained).
pub fn measure_w(list: &mut DrawList, text: &str) -> f32 {
    list.measure_text(text, FONT_SIZE, None).0
}

/// Number of wrapped lines `text` occupies at `max_w`. Empty/whitespace = 0.
fn wrapped_line_count(list: &mut DrawList, text: &str, max_w: f32) -> usize {
    if text.trim().is_empty() {
        return 0;
    }
    let (_, h) = list.measure_text(text, FONT_SIZE, Some(max_w));
    (h / LINE_H).round().max(1.0) as usize
}

/// Width available for text given whether an icon is present.
fn text_max_width(has_icon: bool) -> f32 {
    let icon_space = if has_icon { ICON_SIZE + ICON_GAP } else { 0.0 };
    CARD_W - PADDING * 2.0 - STATUS_BAR_W - icon_space
}

/// Returns true if the message wraps to more than 2 lines (needs an expand button).
pub fn message_overflows(list: &mut DrawList, message: &str, has_icon: bool) -> bool {
    wrapped_line_count(list, message, text_max_width(has_icon)) > 2
}

/// Calculate card height based on content.
/// `expand_t` is 0.0 (collapsed, max 2 lines) to 1.0 (expanded, all lines).
pub fn card_height(list: &mut DrawList, message: &str, has_icon: bool, expand_t: f32) -> f32 {
    let max_text_w = text_max_width(has_icon);
    let title_h = LINE_H; // 1 line
    let total_lines = wrapped_line_count(list, message, max_text_w);

    let collapsed_lines = total_lines.min(2) as f32;
    let expanded_lines = total_lines as f32;
    let msg_lines = collapsed_lines + (expanded_lines - collapsed_lines) * expand_t;
    let msg_h = msg_lines * LINE_H;
    let source_h = LINE_H;

    let text_h = PADDING + title_h + SECTION_GAP + msg_h + SECTION_GAP + source_h + PADDING;

    // Card must be at least tall enough for icon + padding
    if has_icon {
        text_h.max(PADDING + ICON_SIZE + PADDING)
    } else {
        text_h
    }
}

/// Extra height reserved for the action-button row (buttons + gap above them).
fn action_row_extra(has_actions: bool) -> f32 {
    if has_actions {
        ACTION_BTN_H + SECTION_GAP
    } else {
        0.0
    }
}

/// Full card height for a notification, including the action-button row when it
/// has actions. Popup callers use this instead of the bare `card_height` so
/// window sizing and hit-testing account for the buttons.
pub fn card_height_for(list: &mut DrawList, notification: &Notification, expand_t: f32) -> f32 {
    let has_icon = notification.icon.is_some();
    let base = card_height(list, notification.message(), has_icon, expand_t);
    base + action_row_extra(!notification.payload.actions.is_empty())
}

/// Hit-rectangles for a card's action buttons, paired with their action index.
/// `(x, y)` is the card's top-left and `card_h` its full height (from
/// `card_height_for`). Shared by draw and click handling to prevent drift.
pub fn action_button_rects(
    list: &mut DrawList,
    notification: &Notification,
    x: f32,
    y: f32,
    card_h: f32,
) -> Vec<(usize, Rect)> {
    let mut rects = Vec::new();
    if notification.payload.actions.is_empty() {
        return rects;
    }
    let actions_y = y + card_h - PADDING - ACTION_BTN_H;
    let mut ax = x + STATUS_BAR_W + PADDING;
    for (i, action) in notification.payload.actions.iter().enumerate() {
        let btn_w = measure_w(list, &action.label) + ACTION_BTN_PAD_X * 2.0;
        rects.push((
            i,
            Rect {
                x: ax,
                y: actions_y,
                w: btn_w,
                h: ACTION_BTN_H,
            },
        ));
        ax += btn_w + ACTION_BTN_GAP;
    }
    rects
}

/// Hit-rectangle for the X dismiss button (top-right), or `None` when the card
/// has no actions (action-less cards dismiss on any body click instead).
pub fn dismiss_button_rect(
    notification: &Notification,
    x: f32,
    y: f32,
    card_w: f32,
) -> Option<Rect> {
    if notification.payload.actions.is_empty() {
        return None;
    }
    let pad = PADDING * 0.5;
    Some(Rect {
        x: x + card_w - DISMISS_BTN_SIZE - pad,
        y: y + pad,
        w: DISMISS_BTN_SIZE,
        h: DISMISS_BTN_SIZE,
    })
}

/// Scale factor for a card at the given stack index. Index 0 = topmost = 1.0.
pub fn stack_scale(index: usize) -> f32 {
    1.0 - index as f32 * STACK_SHRINK
}

/// Compute the total window height needed for all visible notifications.
/// Cards are stacked at y = index * STACK_PEEK, scaled down progressively.
/// `topmost_expand_t` is the expand animation progress for the topmost card.
pub fn total_height(
    list: &mut DrawList,
    notifications: &[&Notification],
    topmost_expand_t: f32,
) -> f32 {
    if notifications.is_empty() {
        return 0.0;
    }

    let count = notifications.len().min(MAX_VISIBLE);
    let mut max_bottom: f32 = 0.0;
    for (i, notif) in notifications.iter().enumerate().take(count) {
        let scale = stack_scale(i);
        let et = if i == 0 { topmost_expand_t } else { 0.0 };
        let h = card_height_for(list, notif, et) * scale;
        let bottom = i as f32 * STACK_PEEK + h;
        max_bottom = max_bottom.max(bottom);
    }

    max_bottom
}

/// Draw a notification card and its text into `list`. Returns the scaled card height.
/// `stack_index` is 0 for topmost, 1+ for stacked cards behind it.
/// `icon_key` is the atlas key of the card's icon (registered in `UiHost`), or `None`.
/// `anim_t` is the dismiss animation progress (0.0 = just dismissed, 1.0 = settled).
/// `expand_t` is the hover-expand animation progress (0.0 = collapsed, 1.0 = fully expanded).
/// `hovered_action` is the index of the action button the cursor is over (topmost card only).
/// `dismiss_hovered` is true when the cursor is over the X button (topmost card only).
#[allow(clippy::too_many_arguments)]
pub fn draw_card(
    list: &mut DrawList,
    font: &FontHandle,
    x: f32,
    y: f32,
    card_w: f32,
    notification: &Notification,
    icon_key: Option<&str>,
    stack_index: usize,
    anim_t: f32,
    hovered: bool,
    expand_t: f32,
    hovered_action: Option<usize>,
    dismiss_hovered: bool,
) -> f32 {
    let is_topmost = stack_index == 0;
    // Interpolate scale: from old position (index+1) to new (index)
    let old_scale = stack_scale(stack_index + 1);
    let new_scale = stack_scale(stack_index);
    let scale = old_scale + (new_scale - old_scale) * anim_t;
    let has_icon = icon_key.is_some();
    let max_text_w = text_max_width(has_icon);
    let h = card_height_for(list, notification, expand_t) * scale;
    let w = card_w * scale;

    // Center scaled card horizontally within the full card width
    let x_offset = x + (card_w - w) * 0.5;

    // Card background — brighten on hover
    let bg = if hovered {
        CARD_BG_HOVER
    } else if is_topmost {
        CARD_BG
    } else {
        CARD_BG_STACKED
    };
    list.rounded_rect(GRect::new(x_offset, y, w, h), CARD_RADIUS, bg);

    // Status color bar (left edge, rounded to match the card corner)
    list.rounded_rect(
        GRect::new(x_offset, y, STATUS_BAR_W + CARD_RADIUS, h),
        CARD_RADIUS,
        status_color(notification.status()),
    );
    // Re-cover the right part of the status underlay so only the thin bar shows.
    list.quad(
        x_offset + STATUS_BAR_W,
        y,
        CARD_RADIUS,
        h,
        bg,
    );

    // Icon (if present)
    let content_x = x_offset + STATUS_BAR_W + PADDING;
    if let Some(key) = icon_key {
        list.icon(key, content_x, y + PADDING, ICON_SIZE, ICON_SIZE);
    }

    let tx = content_x + if has_icon { ICON_SIZE + ICON_GAP } else { 0.0 };
    let mut ty = y + PADDING;

    // Title (1 line, ellipsized)
    list.text(line_block(
        font,
        notification.title(),
        tx,
        ty,
        max_text_w,
        TEXT_COLOR,
    ));
    ty += LINE_H + SECTION_GAP;

    // Message — one wrapped block, vertically clipped to the animated reveal
    // height (2 lines collapsed → all lines expanded).
    let message = notification.message();
    if !message.trim().is_empty() {
        let total_lines = wrapped_line_count(list, message, max_text_w);
        let collapsed = total_lines.min(2) as f32;
        let msg_lines = collapsed + (total_lines as f32 - collapsed) * expand_t;
        let msg_h = msg_lines * LINE_H;

        let c = text_rgba(TEXT_COLOR);
        list.push_clip(GRect::new(tx, ty, max_text_w, msg_h));
        list.text(
            TextBlock::new(message, tx, ty)
                .with_size(FONT_SIZE)
                .with_max_width(max_text_w)
                .with_wrap(WrapMode::WordOrGlyph)
                .with_rgba(c[0], c[1], c[2], c[3])
                .with_font(font.clone()),
        );
        list.pop_clip();
        ty += msg_h;
    }
    ty += SECTION_GAP;

    // Source (muted)
    let source = if notification.source().is_empty() {
        notification.server_label.clone()
    } else {
        format!("{} · {}", notification.source(), notification.server_label)
    };
    list.text(line_block(font, &source, tx, ty, max_text_w, MUTED_COLOR));

    // Action buttons + X dismiss — topmost card only (stacked cards reserve the
    // row height via card_height_for but stay behind the topmost card).
    if is_topmost && !notification.payload.actions.is_empty() {
        use crate::notification::ActionState;

        for (i, rect) in action_button_rects(list, notification, x_offset, y, h) {
            let state = notification.action_states.get(i).copied();
            let bg = if state == Some(ActionState::Loading) {
                ACTION_BTN_LOADING
            } else if hovered_action == Some(i) {
                ACTION_BTN_HOVER
            } else {
                ACTION_BTN_BG
            };
            list.rounded_rect(GRect::new(rect.x, rect.y, rect.w, rect.h), BTN_RADIUS, bg);
            let label = &notification.payload.actions[i].label;
            list.text(
                line_block(
                    font,
                    label,
                    rect.x + ACTION_BTN_PAD_X,
                    rect.y + (ACTION_BTN_H - LINE_H) * 0.5,
                    rect.w - ACTION_BTN_PAD_X,
                    TEXT_COLOR,
                ),
            );
        }

        if let Some(rect) = dismiss_button_rect(notification, x_offset, y, w) {
            if dismiss_hovered {
                list.rounded_rect(
                    GRect::new(rect.x, rect.y, rect.w, rect.h),
                    BTN_RADIUS,
                    DISMISS_BTN_HOVER,
                );
            }
            // Center the ✕ glyph within the button.
            let glyph = "\u{00D7}"; // × multiplication sign
            let gw = measure_w(list, glyph);
            list.text(line_block(
                font,
                glyph,
                rect.x + (rect.w - gw) * 0.5,
                rect.y + (rect.h - LINE_H) * 0.5,
                rect.w,
                MUTED_COLOR,
            ));
        }
    }

    h
}
