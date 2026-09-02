// Notification card rendering (wgpu-gameui DrawList).
// Draws a single notification card with status bar, icon, title, message, and source text.

use wgpu_gameui::layout::Rect as GRect;
use wgpu_gameui::{DrawList, FontHandle, LayerStack, TextBlock, WrapMode};

use crate::icon;
use crate::notification::{ActionState, Notification};

pub const CARD_W: f32 = 300.0;
pub const PADDING: f32 = 10.0;
pub const ICON_SIZE: f32 = icon::ICON_SIZE as f32;
const ICON_GAP: f32 = 8.0;
pub const STATUS_BAR_W: f32 = 3.0;
pub const SECTION_GAP: f32 = 4.0;
pub const MAX_VISIBLE: usize = 4;
pub const STACK_PEEK: f32 = 20.0;
const STACK_SHRINK: f32 = 0.02; // each stacked card shrinks by 2%
const OVERFLOW_INDICATOR_GAP: f32 = 6.0;
const OVERFLOW_INDICATOR_BOTTOM_PAD: f32 = 4.0;
const ONGOING_INDICATOR_GAP: f32 = 6.0;
const ONGOING_INDICATOR_PAD: f32 = 6.0;

/// UI text size and derived line box height. gameui derives a TextBlock's line
/// height as `font_size * 1.25`, so `LINE_H` matches what `measure_text` reports.
pub const FONT_SIZE: f32 = 14.0;
pub const LINE_H: f32 = FONT_SIZE * 1.25;

pub const TEXT_COLOR: [f32; 4] = [0.95, 0.95, 0.95, 1.0];
const MUTED_COLOR: [f32; 4] = [0.5, 0.5, 0.5, 1.0];
// Popup cards overlap by design. Keep every card opaque so text and status bars
// from cards behind it cannot bleed through the foreground card.
const CARD_BG: [f32; 4] = [0.15, 0.15, 0.18, 1.0];
const CARD_BG_HOVER: [f32; 4] = [0.22, 0.22, 0.26, 1.0];
const CARD_BG_STACKED: [f32; 4] = [0.15, 0.15, 0.18, 1.0];

// Action-button + dismiss-button styling. Shared with the notification center
// (`center.rs` re-exports these) so both renderers stay visually identical.
pub const ACTION_BTN_H: f32 = 24.0;
pub const ACTION_BTN_GAP: f32 = 6.0;
pub const ACTION_BTN_PAD_X: f32 = 10.0;
pub const ACTION_BTN_BG: [f32; 4] = [0.25, 0.25, 0.28, 1.0];
pub const ACTION_BTN_HOVER: [f32; 4] = [0.35, 0.35, 0.38, 1.0];
const ACTION_BTN_LOADING: [f32; 4] = [0.18, 0.18, 0.20, 1.0];
/// Failed action: muted red so the failure is visibly distinct. The button
/// stays clickable, so this doubles as a retry affordance and brightens on
/// hover like the idle state.
pub const ACTION_BTN_ERROR: [f32; 4] = [0.45, 0.18, 0.18, 1.0];
pub const ACTION_BTN_ERROR_HOVER: [f32; 4] = [0.55, 0.24, 0.24, 1.0];
/// Size (square) of the X dismiss button shown on cards that have actions.
const DISMISS_BTN_SIZE: f32 = 18.0;
const DISMISS_BTN_HOVER: [f32; 4] = [0.5, 0.3, 0.3, 1.0];
/// Corner radius for card backgrounds and action buttons.
const CARD_RADIUS: f32 = 6.0;
pub const BTN_RADIUS: f32 = 4.0;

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
pub fn text_rgba(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        (c[3] * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// A single-line, ellipsized text block in the UI font at the standard size.
pub fn line_block(
    font: &FontHandle,
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    color: [f32; 4],
) -> TextBlock {
    let c = text_rgba(color);
    TextBlock::new(text, x, y)
        .with_size(FONT_SIZE)
        .with_max_width(max_w)
        .with_rgba(c[0], c[1], c[2], c[3])
        .with_ellipsis()
        .with_font(font.clone())
}

/// Measured width of `text` in the default font (single line, unconstrained).
pub fn measure_w(list: &mut DrawList, text: &str) -> f32 {
    list.measure_text(text, FONT_SIZE, None).0
}

/// Draw a single action button — background (resolved from `state` + `hovered`)
/// plus its ellipsized label. Shared by the popup toast and the notification
/// center so the two surfaces can't drift in appearance or in the state→colour
/// mapping. `state` is the action's tracked [`ActionState`]; `None` means no
/// state is tracked (rendered as idle).
#[allow(clippy::too_many_arguments)]
pub fn draw_action_button(
    list: &mut DrawList,
    font: &FontHandle,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    label: &str,
    state: Option<ActionState>,
    hovered: bool,
) {
    let bg = match state {
        Some(ActionState::Loading) => ACTION_BTN_LOADING,
        Some(ActionState::Error) if hovered => ACTION_BTN_ERROR_HOVER,
        Some(ActionState::Error) => ACTION_BTN_ERROR,
        _ if hovered => ACTION_BTN_HOVER,
        _ => ACTION_BTN_BG,
    };
    list.rounded_rect(GRect::new(x, y, w, h), BTN_RADIUS, bg);
    list.text(line_block(
        font,
        label,
        x + ACTION_BTN_PAD_X,
        y + (h - LINE_H) * 0.5,
        w - ACTION_BTN_PAD_X,
        TEXT_COLOR,
    ));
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

/// Position a stacked card so at least one additional peek remains visible below
/// the foreground card. The top-edge offset alone is insufficient when cards have
/// different heights: a short card could otherwise be completely covered.
fn stack_y(front_height: f32, card_height: f32, stack_index: f32) -> f32 {
    let peek_offset = stack_index * STACK_PEEK;
    peek_offset.max(front_height + peek_offset - card_height)
}

fn overflow_indicator_label(total: usize) -> Option<String> {
    (total > MAX_VISIBLE).then(|| format!("{total} notifications total"))
}

fn ongoing_indicator_label(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "{count} ongoing notification{}",
            if count == 1 { "" } else { "s" }
        )
    })
}

/// Vertical origin for popup cards after the optional ongoing-center indicator.
pub fn popup_cards_y(ongoing_count: usize) -> f32 {
    if ongoing_count > 0 {
        LINE_H + ONGOING_INDICATOR_PAD * 2.0 + ONGOING_INDICATOR_GAP
    } else {
        0.0
    }
}

/// Build a complete popup frame and return its required logical height.
///
/// This is shared by the live window and headless tests so validation and
/// screenshots exercise exactly the geometry presented to users.
#[allow(clippy::too_many_arguments)]
pub fn build_popup_frame(
    layers: &mut LayerStack,
    font: &FontHandle,
    notifications: &[Notification],
    ongoing_count: usize,
    topmost_hovered: bool,
    topmost_expand_t: f32,
    anim_t: f32,
    hovered_action: Option<usize>,
    dismiss_hovered: bool,
) -> f32 {
    layers.clear();
    let cards_y = popup_cards_y(ongoing_count);
    if let Some(label) = ongoing_indicator_label(ongoing_count) {
        let label_w = measure_w(layers.base_mut(), &label);
        let label_x = PADDING + (CARD_W - label_w) * 0.5;
        let label_y = ONGOING_INDICATOR_PAD;
        layers.push_popup(GRect::new(
            PADDING,
            0.0,
            CARD_W,
            cards_y - ONGOING_INDICATOR_GAP,
        ));
        let list = layers.current_mut();
        list.push_debug_scope_rect(
            "popup.ongoing_indicator",
            GRect::new(PADDING, 0.0, CARD_W, cards_y - ONGOING_INDICATOR_GAP),
        );
        list.text(line_block(
            font,
            &label,
            label_x,
            label_y,
            CARD_W,
            MUTED_COLOR,
        ));
        list.pop_debug_scope();
        layers.pop_layer();
    }

    let count = notifications.len().min(MAX_VISIBLE);
    let front_height = notifications.first().map_or(0.0, |notification| {
        let scale = stack_scale(1) + (stack_scale(0) - stack_scale(1)) * anim_t;
        card_height_for(layers.base_mut(), notification, topmost_expand_t) * scale
    });
    let mut height = cards_y + front_height;

    // A DrawList groups primitives by render pass (all geometry, then all text),
    // so cards that overlap cannot share one list: text from a rear card would be
    // painted after the foreground card's background. Give each card a complete
    // layer so gameui composites background + icon + text before the next card.
    for reverse_index in 0..count {
        let index = count - 1 - reverse_index;
        let notification = &notifications[index];
        let animation_index = index as f32 + (1.0 - anim_t);
        let expand_t = if index == 0 { topmost_expand_t } else { 0.0 };
        let scale = stack_scale(index + 1) + (stack_scale(index) - stack_scale(index + 1)) * anim_t;
        let card_h = card_height_for(layers.base_mut(), notification, expand_t) * scale;
        let card_w = CARD_W * scale;
        let card_x = PADDING + (CARD_W - card_w) * 0.5;
        let y = cards_y + stack_y(front_height, card_h, animation_index);
        height = height.max(y + card_h);

        layers.push_popup(GRect::new(card_x, y, card_w, card_h));
        let list = layers.current_mut();
        let icon_key = notification
            .icon
            .is_some()
            .then(|| format!("popup-{}", notification.id));
        list.push_debug_scope_rect(
            format!("popup.card.{}", notification.id),
            GRect::new(card_x, y, card_w, card_h),
        );
        draw_card(
            list,
            font,
            PADDING,
            y,
            CARD_W,
            notification,
            icon_key.as_deref(),
            index,
            anim_t,
            index == 0 && topmost_hovered,
            expand_t,
            if index == 0 { hovered_action } else { None },
            index == 0 && dismiss_hovered,
        );
        list.pop_debug_scope();
        layers.pop_layer();
    }

    if let Some(label) = overflow_indicator_label(notifications.len()) {
        let label_w = measure_w(layers.base_mut(), &label);
        let label_x = PADDING + (CARD_W - label_w) * 0.5;
        let label_y = height + OVERFLOW_INDICATOR_GAP;
        let indicator_h = LINE_H + OVERFLOW_INDICATOR_GAP + OVERFLOW_INDICATOR_BOTTOM_PAD;

        layers.push_popup(GRect::new(PADDING, label_y, CARD_W, LINE_H));
        let list = layers.current_mut();
        list.push_debug_scope_rect(
            "popup.overflow_indicator",
            GRect::new(PADDING, label_y, CARD_W, LINE_H),
        );
        list.text(line_block(
            font,
            &label,
            label_x,
            label_y,
            CARD_W,
            MUTED_COLOR,
        ));
        list.pop_debug_scope();
        layers.pop_layer();
        height += indicator_h;
    }

    height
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

    // Status color bar (left edge). Draw the visible strip directly instead of a
    // wider rounded underlay masked by background geometry.
    list.rounded_rect(
        GRect::new(x_offset, y, STATUS_BAR_W, h),
        STATUS_BAR_W * 0.5,
        status_color(notification.status()),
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
        list.push_clip_viewport(GRect::new(tx, ty, max_text_w, msg_h));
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
        for (i, rect) in action_button_rects(list, notification, x_offset, y, h) {
            let state = notification.action_states.get(i).copied();
            let hovered = hovered_action == Some(i);
            let label = &notification.payload.actions[i].label;
            draw_action_button(
                list, font, rect.x, rect.y, rect.w, rect.h, label, state, hovered,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{Action, NotificationPayload};
    use wgpu_gameui::{DebugReport, HeadlessGpu, load_font_bytes, shared_font_system};

    const FRAME_W: f32 = CARD_W + PADDING * 2.0;

    fn notification(id: i64, message: &str, actions: &[&str]) -> Notification {
        Notification::from_payload(
            id,
            "test://server".to_string(),
            "Test server".to_string(),
            NotificationPayload {
                source: "Tests".to_string(),
                title: format!("Notification {id}"),
                message: message.to_string(),
                status: "info".to_string(),
                actions: actions
                    .iter()
                    .map(|label| Action {
                        label: (*label).to_string(),
                        url: String::new(),
                        method: String::new(),
                        headers: Default::default(),
                        body: String::new(),
                        open: false,
                    })
                    .collect(),
                duration: 0,
                store_on_expire: true,
                lifecycle: None,
                ..serde_json::from_str("{}").expect("empty payload must deserialize")
            },
        )
    }

    fn test_font() -> FontHandle {
        load_font_bytes(
            &shared_font_system(),
            include_bytes!("../fonts/Hack-Regular.ttf"),
        )
        .expect("embedded test font must load")
    }

    fn validate(notifications: &[Notification], expand_t: f32) -> (LayerStack, f32) {
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &test_font(),
            notifications,
            0,
            false,
            expand_t,
            1.0,
            None,
            false,
        );
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        let expected_layers =
            notifications.len().min(MAX_VISIBLE) + usize::from(notifications.len() > MAX_VISIBLE);
        assert_eq!(layers.layers().len(), expected_layers);
        assert!(
            layers
                .layers()
                .iter()
                .all(|layer| layer.list.dropped_degenerate() == 0),
            "{}",
            report.to_text()
        );
        (layers, height)
    }

    #[test]
    fn popup_minimal_frame_is_layout_clean() {
        let notifications = [notification(1, "A short message", &[])];
        let (_, height) = validate(&notifications, 0.0);
        assert!(height > 0.0);
    }

    #[test]
    fn popup_collapsed_and_expanded_long_message_are_layout_clean() {
        let notifications = [notification(
            1,
            "A long notification message that wraps over several lines so both the collapsed viewport and the fully expanded frame are validated.",
            &[],
        )];
        let (_, collapsed) = validate(&notifications, 0.0);
        let (_, expanded) = validate(&notifications, 1.0);
        assert!(expanded > collapsed);
    }

    #[test]
    fn popup_actions_and_stack_are_layout_clean() {
        let notifications = [
            notification(1, "Top card", &["Open", "Dismiss"]),
            notification(2, "Second card", &[]),
            notification(3, "Third card", &[]),
        ];
        let (mut layers, height) = validate(&notifications, 0.0);
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        assert!(report.node("popup.card.1").is_some());
        assert!(report.node("popup.card.2").is_some());
        assert!(report.node("popup.card.3").is_some());
    }

    #[test]
    fn popup_overflow_indicator_reports_total_notification_count() {
        let notifications = (1..=7)
            .map(|id| notification(id, "Queued notification", &[]))
            .collect::<Vec<_>>();
        let (mut layers, height) = validate(&notifications, 0.0);
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        let indicator = report
            .node("popup.overflow_indicator")
            .expect("overflow indicator should be present");
        assert!(indicator.bounds.y >= height - LINE_H - OVERFLOW_INDICATOR_BOTTOM_PAD);
        assert_eq!(
            overflow_indicator_label(notifications.len()).as_deref(),
            Some("7 notifications total")
        );
    }

    #[test]
    fn popup_ongoing_indicator_renders_without_cards() {
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &test_font(),
            &[],
            1,
            false,
            0.0,
            1.0,
            None,
            false,
        );
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        assert!(report.node("popup.ongoing_indicator").is_some());
        assert_eq!(
            ongoing_indicator_label(1).as_deref(),
            Some("1 ongoing notification")
        );
        assert!(height > LINE_H);
    }

    #[test]
    fn popup_ongoing_indicator_moves_cards_below_it() {
        let notifications = [notification(1, "Visible notification", &[])];
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &test_font(),
            &notifications,
            2,
            false,
            0.0,
            1.0,
            None,
            false,
        );
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        assert!(report.node("popup.card.1").unwrap().bounds.y >= popup_cards_y(2));
        assert_eq!(
            ongoing_indicator_label(2).as_deref(),
            Some("2 ongoing notifications")
        );
    }

    #[test]
    fn popup_at_visible_limit_has_no_overflow_indicator() {
        let notifications = (1..=MAX_VISIBLE as i64)
            .map(|id| notification(id, "Visible notification", &[]))
            .collect::<Vec<_>>();
        let (mut layers, height) = validate(&notifications, 0.0);
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        assert!(report.node("popup.overflow_indicator").is_none());
        assert_eq!(overflow_indicator_label(notifications.len()), None);
    }

    #[test]
    fn each_overlapping_card_has_its_own_render_layer() {
        let notifications = [
            notification(1, "Front card", &[]),
            notification(2, "Rear card", &[]),
        ];
        let (layers, _) = validate(&notifications, 0.0);
        assert_eq!(layers.layers().len(), 2);
        assert!(
            layers
                .layers()
                .iter()
                .all(|layer| !layer.list.texts.is_empty())
        );
        assert!(
            layers
                .layers()
                .iter()
                .all(|layer| !layer.list.chrome_instances.is_empty())
        );
    }

    #[test]
    fn shorter_stacked_cards_still_peek_below_a_tall_front_card() {
        let front_height = 126.0;
        let short_height = 76.0;
        let y = stack_y(front_height, short_height, 1.0);
        assert_eq!(y + short_height, front_height + STACK_PEEK);
    }

    #[test]
    fn overlapping_popup_cards_have_opaque_backgrounds() {
        assert_eq!(CARD_BG[3], 1.0);
        assert_eq!(CARD_BG_HOVER[3], 1.0);
        assert_eq!(CARD_BG_STACKED[3], 1.0);
    }

    /// Generates a PNG and matching text/JSON layout report for manual review:
    /// `cargo test -p cross-notifier-daemon popup_screenshot -- --ignored --nocapture`
    #[test]
    #[ignore = "writes a visual-inspection artifact and requires a wgpu adapter"]
    fn popup_screenshot() {
        let Some(mut gpu) = HeadlessGpu::new() else {
            eprintln!("No headless wgpu adapter; skipping popup screenshot");
            return;
        };
        let font = test_font();
        let notifications = [
            notification(
                1,
                "This expanded notification demonstrates wrapped content and action controls.",
                &["Open", "Dismiss"],
            ),
            notification(2, "A notification stacked behind the first card.", &[]),
        ];
        let mut layers = gpu.layer_stack();
        let height = build_popup_frame(
            &mut layers,
            &font,
            &notifications,
            2,
            true,
            1.0,
            1.0,
            Some(0),
            false,
        );
        let size = (FRAME_W as u32, height.ceil() as u32);
        let report =
            DebugReport::measured_layers(&mut layers, GRect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/popup");
        report.write_to_dir(output).expect("write popup report");
        let pixels = gpu.capture_layers(&layers, size, wgpu::Color::TRANSPARENT);
        wgpu_gameui::write_png(output.join("frame.png"), &pixels, size)
            .expect("write popup screenshot");
        println!("wrote {}", output.join("frame.png").display());
    }
}
