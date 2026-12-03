// Notification card rendering (wgpu-gameui DrawList), in the Forge style.
//
// One card painter serves both the popup toasts and the notification center:
// Forge's toast chrome (panel surface, hairline border, top highlight, drop
// shadow), a severity pip, an optional icon, a title over a wrapped body, a
// mono metadata line, and an optional row of real gameui `Button`s. Layout and
// hit-testing share the same geometry functions so the two cannot drift.

use wgpu_gameui::layout::Rect;
use wgpu_gameui::{
    Background, BoxShadow, Button, DrawContext, DrawList, FocusState, IconKey, Ink, InputState,
    LayerStack, PhosphorIcon, QuadStyle, Severity, StructuralLine, StyleKey, StyleResolver,
    SurfacePainter, TextBlock, TextSize, Theme, Tone, WrapMode,
};

use crate::notification::{ActionState, Notification};
use crate::server::{LOCAL_SERVER_KEY, LOCAL_SERVER_LABEL};

/// Width of a popup card.
pub const CARD_W: f32 = 300.0;
/// Transparent margin around the popup cards, so their drop shadow has room
/// inside the window.
pub const MARGIN: f32 = 16.0;
/// Popup window width: the card plus its margin on both sides.
pub const POPUP_W: f32 = CARD_W + MARGIN * 2.0;
pub const MAX_VISIBLE: usize = 4;
pub const STACK_PEEK: f32 = 20.0;
const STACK_SHRINK: f32 = 0.02; // each stacked card shrinks by 2%

/// Padding inside a card (Forge toast: `9px 10px`).
const PAD_X: f32 = 10.0;
const PAD_Y: f32 = 9.0;
/// The severity pip's width.
const PIP_W: f32 = 3.0;
/// Space between the pip, the icon, the text and the close key.
const GAP: f32 = 9.0;
/// Space between the title and the body.
const LINE_GAP: f32 = 2.0;
/// Space above the metadata line.
const META_GAP: f32 = 4.0;
/// Space between the server icon and the metadata text.
const META_ICON_GAP: f32 = 4.0;
/// The body's line height, as a multiple of its size (Forge toast).
const BODY_LEADING: f32 = 1.45;
/// Body lines shown while a card is collapsed.
const COLLAPSED_LINES: f32 = 2.0;
/// Side of the drawn notification icon.
pub const ICON_DRAW: f32 = 40.0;
/// Space above the action row, and between action buttons.
const ACTION_GAP_Y: f32 = 8.0;
const ACTION_GAP_X: f32 = 6.0;

/// The popup's drop shadow. Forge's toast shadow (30px blur, 12px drop) needs
/// ~60px of empty window around every card; this keeps its colour but tightens
/// it to fit inside [`MARGIN`].
const SHADOW_BLUR: f32 = 8.0;
const SHADOW_Y: f32 = 3.0;

/// Gap between the ongoing / overflow indicators and the cards.
const INDICATOR_GAP: f32 = 6.0;
/// Height and horizontal padding of the indicator chips.
const INDICATOR_H: f32 = 22.0;
const INDICATOR_PAD_X: f32 = 12.0;

/// Map a notification's `status` string onto Forge's severity tones.
pub fn severity(status: &str) -> Severity {
    match status {
        "success" => Severity::Success,
        "warning" => Severity::Warning,
        "error" => Severity::Error,
        _ => Severity::Info,
    }
}

/// One action button on a card.
#[derive(Debug, Clone)]
pub struct CardAction<'a> {
    pub label: &'a str,
    /// The action's tracked state; `None` means idle.
    pub state: Option<ActionState>,
}

/// Everything a card shows, independent of where it comes from (a live popup
/// [`Notification`] or a stored center entry).
#[derive(Debug, Clone)]
pub struct CardView<'a> {
    pub title: &'a str,
    pub message: &'a str,
    /// Muted metadata line under the body (sender, server, time); see
    /// [`meta_text`].
    pub meta: String,
    /// The notification arrived through a remote server: the metadata line
    /// leads with a server icon.
    pub via_server: bool,
    pub severity: Severity,
    /// Atlas key of the card's icon (registered in `UiHost`), if any.
    pub icon_key: Option<String>,
    pub actions: Vec<CardAction<'a>>,
    /// Whether the card shows a close (×) key in its top-right corner.
    pub closable: bool,
}

impl<'a> CardView<'a> {
    /// The card for a popup notification. Cards with actions get a close key
    /// (a body click does nothing on them); action-less cards dismiss on any
    /// click, so they need none.
    pub fn popup(notification: &'a Notification) -> Self {
        let via_server = via_server(&notification.server_key, &notification.server_label);
        let meta = meta_text(
            notification.source(),
            via_server,
            &notification.server_label,
            None,
        );
        let actions: Vec<_> = notification
            .payload
            .actions
            .iter()
            .enumerate()
            .map(|(i, action)| CardAction {
                label: &action.label,
                state: notification.action_states.get(i).copied(),
            })
            .collect();
        Self {
            title: notification.title(),
            message: notification.message(),
            meta,
            via_server,
            severity: severity(notification.status()),
            icon_key: notification
                .icon
                .is_some()
                .then(|| format!("popup-{}", notification.id)),
            closable: !actions.is_empty(),
            actions,
        }
    }
}

/// Whether a notification arrived through a remote server rather than this
/// machine's own `/notify`. Records stored before origins were tracked have no
/// `server_key`; their label still tells the two apart.
pub fn via_server(server_key: &str, server_label: &str) -> bool {
    if server_key.is_empty() {
        !server_label.is_empty() && server_label != LOCAL_SERVER_LABEL
    } else {
        server_key != LOCAL_SERVER_KEY
    }
}

/// The card's metadata line: the sender, then the server it came through (if
/// any), then the age when given. A local notification with no sender reads
/// "local" so the line is never blank.
pub fn meta_text(source: &str, via_server: bool, server_label: &str, age: Option<&str>) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if !source.is_empty() {
        parts.push(source);
    }
    if via_server {
        parts.push(server_label);
    }
    if parts.is_empty() {
        parts.push(LOCAL_SERVER_LABEL);
    }
    if let Some(age) = age {
        parts.push(age);
    }
    parts.join(" · ")
}

/// How to paint one card.
#[derive(Debug, Clone, Copy)]
pub struct CardPaint {
    /// The card's border box.
    pub rect: Rect,
    /// Body reveal: 0.0 = collapsed to two lines, 1.0 = every line.
    pub expand_t: f32,
    /// Lift the surface, as a hovered row does.
    pub hovered: bool,
    /// Cursor position for the action buttons and close key, or `None` to
    /// leave those out (stacked popup cards behind the front one).
    pub controls: Option<(f32, f32)>,
    /// Cast the popup drop shadow.
    pub shadow: bool,
}

/// Card geometry derived from its content and width.
struct Layout {
    content_x: f32,
    text_x: f32,
    text_w: f32,
    title_h: f32,
    body_line_h: f32,
    body_full_h: f32,
    body_lines: f32,
    meta_h: f32,
    /// Width taken by the server icon (and its gap) before the metadata text.
    meta_icon_w: f32,
    has_body: bool,
    has_icon: bool,
}

impl Layout {
    fn new(list: &mut DrawList, s: &StyleResolver, view: &CardView, x: f32, w: f32) -> Self {
        let content_x = x + PAD_X + PIP_W + GAP;
        let has_icon = view.icon_key.is_some();
        let icon_space = if has_icon { ICON_DRAW + GAP } else { 0.0 };
        let close_space = if view.closable {
            GAP + close_key(s).outer_size(s)[0]
        } else {
            0.0
        };
        let text_x = content_x + icon_space;
        let text_w = (x + w - PAD_X - close_space - text_x).max(1.0);

        let title_h = list
            .measure_block(&title_block(s, view.title, 0.0, 0.0, text_w))
            .1;
        let has_body = !view.message.trim().is_empty();
        let body_line_h = s.text_size(TextSize::Row) * BODY_LEADING;
        let body_full_h = if has_body {
            list.measure_block(&body_block(s, view.message, 0.0, 0.0, text_w))
                .1
        } else {
            0.0
        };
        let body_lines = (body_full_h / body_line_h).round().max(1.0);
        let meta_icon_w = if view.via_server {
            meta_icon_side(s) + META_ICON_GAP
        } else {
            0.0
        };
        let meta_h = list
            .measure_block(&meta_block(
                s,
                &view.meta,
                0.0,
                0.0,
                (text_w - meta_icon_w).max(1.0),
            ))
            .1;
        Self {
            content_x,
            text_x,
            text_w,
            title_h,
            body_line_h,
            body_full_h,
            body_lines,
            meta_h,
            meta_icon_w,
            has_body,
            has_icon,
        }
    }

    fn overflows(&self) -> bool {
        self.has_body && self.body_lines > COLLAPSED_LINES
    }

    /// Visible body height at reveal `expand_t`.
    fn body_h(&self, expand_t: f32) -> f32 {
        if !self.has_body {
            return 0.0;
        }
        let collapsed = self.body_lines.min(COLLAPSED_LINES);
        let lines = collapsed + (self.body_lines - collapsed) * expand_t.clamp(0.0, 1.0);
        (lines * self.body_line_h).min(self.body_full_h)
    }

    fn text_h(&self, expand_t: f32) -> f32 {
        let body = if self.has_body {
            LINE_GAP + self.body_h(expand_t)
        } else {
            0.0
        };
        self.title_h + body + META_GAP + self.meta_h
    }

    /// Height of the pip/icon/text block.
    fn content_h(&self, expand_t: f32) -> f32 {
        let icon_h = if self.has_icon { ICON_DRAW } else { 0.0 };
        self.text_h(expand_t).max(icon_h)
    }
}

fn title_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    s.sans_block(text, x, y, TextSize::Menu, Ink::Emph)
        .with_max_width(w)
        .with_ellipsis()
}

fn body_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    let size = s.text_size(TextSize::Row);
    s.sans_block(text, x, y, TextSize::Row, Ink::Glyph)
        .with_line_height(size * BODY_LEADING)
        .with_max_width(w)
        .with_wrap(WrapMode::WordOrGlyph)
}

fn meta_block(s: &StyleResolver, text: &str, x: f32, y: f32, w: f32) -> TextBlock {
    s.mono_block(text, x, y, TextSize::Meta, Ink::Muted)
        .with_max_width(w)
        .with_ellipsis()
}

/// Side of the server icon on the metadata line: the line's own text size.
fn meta_icon_side(s: &StyleResolver) -> f32 {
    s.text_size(TextSize::Meta)
}

fn close_key(s: &StyleResolver) -> IconKey {
    IconKey::new(PhosphorIcon::X, IconKey::header_size(s)).tone(Tone::Ghost)
}

fn action_button(action: &CardAction) -> Button {
    let button = Button::new(action.label);
    match action.state {
        Some(ActionState::Loading | ActionState::Disabled) => button.enabled(false),
        // A failed action stays clickable (a retry), in the danger tone.
        Some(ActionState::Error) => button.tone(Tone::Danger),
        _ => button,
    }
}

/// The card surface: Forge's toast chrome with an opaque fill. Popup cards
/// overlap by design, so text from a card behind must not show through.
fn card_surface(theme: &Theme, hovered: bool) -> QuadStyle {
    let mut surface = theme.chrome.toast.surface;
    let base = [theme.panel[0], theme.panel[1], theme.panel[2], 1.0];
    let fill = if hovered {
        let lift = theme.row_hover;
        let a = lift[3];
        [
            base[0] * (1.0 - a) + lift[0] * a,
            base[1] * (1.0 - a) + lift[1] * a,
            base[2] * (1.0 - a) + lift[2] * a,
            1.0,
        ]
    } else {
        base
    };
    surface.background = Background::Solid(fill);
    surface
}

/// The popup drop shadow (see [`SHADOW_BLUR`]).
pub fn popup_shadow(theme: &Theme) -> BoxShadow {
    let mut shadow = theme.chrome.toast.shadow;
    shadow.blur = SHADOW_BLUR;
    shadow.offset = [0.0, SHADOW_Y];
    shadow
}

/// Paint a surface with no shadow (indicator chips, the center's cards when
/// they sit on the panel).
fn paint_surface(
    list: &mut DrawList,
    rect: Rect,
    surface: QuadStyle,
    shadows: &[BoxShadow],
    theme: &Theme,
    content: impl FnOnce(&mut DrawList),
) {
    let padding_box = rect.inset(surface.border_widths.left);
    // Forge's toast chrome pads its line slots with zero-thickness
    // placeholders, which the draw list would record as dropped primitives.
    let lines: Vec<StructuralLine> = theme
        .chrome
        .toast
        .lines
        .iter()
        .copied()
        .filter(|line| line.style.thickness > 0.0)
        .collect();
    let mut painter = SurfacePainter::new(
        list,
        rect,
        padding_box,
        surface.corner_radii,
        surface,
        shadows,
        &lines,
    );
    painter.paint_pre_content();
    content(painter.draw_list());
    painter.paint_post_content();
}

/// Full card height for `view` at width `w` and reveal `expand_t`.
pub fn card_height(
    list: &mut DrawList,
    theme: &Theme,
    view: &CardView,
    w: f32,
    expand_t: f32,
) -> f32 {
    let s = StyleResolver::new(theme);
    let layout = Layout::new(list, &s, view, 0.0, w);
    PAD_Y * 2.0 + layout.content_h(expand_t) + action_row_h(&s, view)
}

fn action_row_h(s: &StyleResolver, view: &CardView) -> f32 {
    if view.actions.is_empty() {
        0.0
    } else {
        ACTION_GAP_Y + s.scalar(StyleKey::ButtonHeight)
    }
}

/// Whether the body is longer than the collapsed two lines (so hovering the
/// card should expand it).
pub fn message_overflows(list: &mut DrawList, theme: &Theme, view: &CardView, w: f32) -> bool {
    let s = StyleResolver::new(theme);
    Layout::new(list, &s, view, 0.0, w).overflows()
}

/// Rects of the card's action buttons, in action order, for a card drawn at
/// `rect`. Shared by drawing and click handling.
pub fn action_rects(list: &mut DrawList, theme: &Theme, view: &CardView, rect: Rect) -> Vec<Rect> {
    let s = StyleResolver::new(theme);
    let button_h = s.scalar(StyleKey::ButtonHeight);
    let y = rect.bottom() - PAD_Y - button_h;
    let mut x = rect.x + PAD_X + PIP_W + GAP;
    view.actions
        .iter()
        .map(|action| {
            let w = action_button(action).intrinsic_size(list, &s).0;
            let r = Rect::new(x, y, w, button_h);
            x += w + ACTION_GAP_X;
            r
        })
        .collect()
}

/// Rect of the close key on a card drawn at `rect`, or `None` when the card
/// has none.
pub fn close_rect(theme: &Theme, view: &CardView, rect: Rect) -> Option<Rect> {
    if !view.closable {
        return None;
    }
    let s = StyleResolver::new(theme);
    let [w, h] = close_key(&s).outer_size(&s);
    Some(Rect::new(rect.right() - PAD_X - w, rect.y + PAD_Y, w, h))
}

/// Draw one card.
pub fn draw_card(list: &mut DrawList, theme: &Theme, view: &CardView, paint: CardPaint) {
    let s = StyleResolver::new(theme);
    let rect = paint.rect;
    let layout = Layout::new(list, &s, view, rect.x, rect.width);
    let shadow = popup_shadow(theme);
    let shadows: &[BoxShadow] = if paint.shadow {
        std::slice::from_ref(&shadow)
    } else {
        &[]
    };

    paint_surface(
        list,
        rect,
        card_surface(theme, paint.hovered),
        shadows,
        theme,
        |list| {
            let top = rect.y + PAD_Y;
            let content_h = layout.content_h(paint.expand_t);
            // The pip runs beside the content, a pixel below its top.
            list.quad(
                rect.x + PAD_X,
                top + 1.0,
                PIP_W,
                (content_h - 1.0).max(1.0),
                s.color(view.severity.style_key()),
            );

            if let Some(key) = &view.icon_key {
                list.icon(key, layout.content_x, top, ICON_DRAW, ICON_DRAW);
            }

            let mut y = top;
            list.text(title_block(&s, view.title, layout.text_x, y, layout.text_w));
            y += layout.title_h;

            if layout.has_body {
                y += LINE_GAP;
                // One wrapped block, clipped to the animated reveal height.
                let body_h = layout.body_h(paint.expand_t);
                list.push_clip_viewport(Rect::new(layout.text_x, y, layout.text_w, body_h));
                list.text(body_block(
                    &s,
                    view.message,
                    layout.text_x,
                    y,
                    layout.text_w,
                ));
                list.pop_clip();
                y += body_h;
            }

            y += META_GAP;
            if view.via_server {
                let side = meta_icon_side(&s);
                list.phosphor_icon(
                    Rect::new(layout.text_x, y + (layout.meta_h - side) / 2.0, side, side),
                    PhosphorIcon::HardDrives,
                    s.ink(Ink::Muted),
                );
            }
            list.text(meta_block(
                &s,
                &view.meta,
                layout.text_x + layout.meta_icon_w,
                y,
                (layout.text_w - layout.meta_icon_w).max(1.0),
            ));
        },
    );

    let Some((mouse_x, mouse_y)) = paint.controls else {
        return;
    };
    let actions = action_rects(list, theme, view, rect);
    let close = close_rect(theme, view, rect);
    if actions.is_empty() && close.is_none() {
        return;
    }
    let input = InputState {
        mouse_x,
        mouse_y,
        ..Default::default()
    };
    let mut focus = FocusState::new();
    let (screen_w, screen_h) = (rect.right(), rect.bottom());
    let mut ctx = DrawContext::new(list, &mut focus, theme, &input, screen_w, screen_h);
    for (action, r) in view.actions.iter().zip(actions) {
        action_button(action).draw(r, &mut ctx);
    }
    if let Some(r) = close {
        close_key(&StyleResolver::new(theme)).draw(r, &mut ctx);
    }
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

/// Vertical origin for popup cards: the margin, plus the ongoing-center
/// indicator when there is one.
pub fn popup_cards_y(ongoing_count: usize) -> f32 {
    if ongoing_count > 0 {
        MARGIN + INDICATOR_H + INDICATOR_GAP
    } else {
        MARGIN
    }
}

/// Where the front popup card sits at reveal `expand_t` (settled, unscaled).
/// Click handling and hover tracking use this, so they agree with drawing.
pub fn popup_front_rect(
    list: &mut DrawList,
    theme: &Theme,
    view: &CardView,
    ongoing_count: usize,
    expand_t: f32,
) -> Rect {
    Rect::new(
        MARGIN,
        popup_cards_y(ongoing_count),
        CARD_W,
        card_height(list, theme, view, CARD_W, expand_t),
    )
}

/// Draw a small centred indicator chip (the ongoing / overflow labels) with
/// its top at `y`, in its own popup layer.
fn draw_indicator(layers: &mut LayerStack, theme: &Theme, name: &str, label: &str, y: f32) {
    let s = StyleResolver::new(theme);
    let text_w = s.mono_width(layers.base_mut(), label, TextSize::Meta);
    let w = (text_w + INDICATOR_PAD_X * 2.0).min(CARD_W);
    let rect = Rect::new(MARGIN + (CARD_W - w) * 0.5, y, w, INDICATOR_H);
    layers.push_popup(rect);
    let list = layers.current_mut();
    list.push_debug_scope_rect(name, rect);
    paint_surface(list, rect, card_surface(theme, false), &[], theme, |list| {
        let block = s.mono_block(label, 0.0, 0.0, TextSize::Meta, Ink::Body2);
        let text_h = list.measure_block(&block).1;
        list.text(s.mono_block(
            label,
            rect.x + INDICATOR_PAD_X,
            y + (INDICATOR_H - text_h) * 0.5,
            TextSize::Meta,
            Ink::Body2,
        ));
    });
    list.pop_debug_scope();
    layers.pop_layer();
}

/// Build a complete popup frame and return its required logical height.
///
/// This is shared by the live window and headless tests so validation and
/// screenshots exercise exactly the geometry presented to users. `cursor` is
/// the pointer in window coordinates; it drives the front card's button hover.
#[allow(clippy::too_many_arguments)]
pub fn build_popup_frame(
    layers: &mut LayerStack,
    theme: &Theme,
    notifications: &[Notification],
    ongoing_count: usize,
    topmost_hovered: bool,
    topmost_expand_t: f32,
    anim_t: f32,
    cursor: (f32, f32),
) -> f32 {
    layers.clear();
    let cards_y = popup_cards_y(ongoing_count);
    if let Some(label) = ongoing_indicator_label(ongoing_count) {
        draw_indicator(layers, theme, "popup.ongoing_indicator", &label, MARGIN);
    }

    let count = notifications.len().min(MAX_VISIBLE);
    let views: Vec<CardView> = notifications[..count].iter().map(CardView::popup).collect();
    let front_height = views.first().map_or(0.0, |view| {
        let scale = stack_scale(1) + (stack_scale(0) - stack_scale(1)) * anim_t;
        card_height(layers.base_mut(), theme, view, CARD_W, topmost_expand_t) * scale
    });
    let mut bottom = if count > 0 {
        cards_y + front_height
    } else {
        cards_y - INDICATOR_GAP
    };

    // A DrawList groups primitives by render pass (all geometry, then all text),
    // so cards that overlap cannot share one list: text from a rear card would be
    // painted after the foreground card's background. Give each card a complete
    // layer so gameui composites background + icon + text before the next card.
    let shadow = popup_shadow(theme);
    for index in (0..count).rev() {
        let notification = &notifications[index];
        let view = &views[index];
        let is_front = index == 0;
        let animation_index = index as f32 + (1.0 - anim_t);
        let expand_t = if is_front { topmost_expand_t } else { 0.0 };
        let scale = stack_scale(index + 1) + (stack_scale(index) - stack_scale(index + 1)) * anim_t;
        let card_h = card_height(layers.base_mut(), theme, view, CARD_W, expand_t) * scale;
        let card_w = CARD_W * scale;
        let card_x = MARGIN + (CARD_W - card_w) * 0.5;
        let y = cards_y + stack_y(front_height, card_h, animation_index);
        bottom = bottom.max(y + card_h);

        let rect = Rect::new(card_x, y, card_w, card_h);
        let ink = rect.union(shadow.ink_rect(rect));
        layers.push_popup(ink);
        let list = layers.current_mut();
        list.push_debug_scope_rect(format!("popup.card.{}", notification.id), ink);
        draw_card(
            list,
            theme,
            view,
            CardPaint {
                rect,
                expand_t,
                hovered: is_front && topmost_hovered,
                controls: is_front.then_some(cursor),
                shadow: true,
            },
        );
        list.pop_debug_scope();
        layers.pop_layer();
    }

    if let Some(label) = overflow_indicator_label(notifications.len()) {
        let y = bottom + INDICATOR_GAP;
        draw_indicator(layers, theme, "popup.overflow_indicator", &label, y);
        bottom = y + INDICATOR_H;
    }

    bottom + MARGIN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::{Action, NotificationPayload};
    use wgpu_gameui::{DebugReport, HeadlessGpu, shared_font_system};

    const FRAME_W: f32 = POPUP_W;
    const AWAY: (f32, f32) = (-1000.0, -1000.0);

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

    fn validate(notifications: &[Notification], expand_t: f32) -> (LayerStack, f32) {
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &Theme::forge(),
            notifications,
            0,
            false,
            expand_t,
            1.0,
            AWAY,
        );
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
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
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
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
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        let indicator = report
            .node("popup.overflow_indicator")
            .expect("overflow indicator should be present");
        assert!(indicator.bounds.y >= height - MARGIN - INDICATOR_H);
        assert_eq!(
            overflow_indicator_label(notifications.len()).as_deref(),
            Some("7 notifications total")
        );
    }

    #[test]
    fn popup_ongoing_indicator_renders_without_cards() {
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(&mut layers, &Theme::forge(), &[], 1, false, 0.0, 1.0, AWAY);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        assert!(report.node("popup.ongoing_indicator").is_some());
        assert_eq!(
            ongoing_indicator_label(1).as_deref(),
            Some("1 ongoing notification")
        );
        assert!(height > INDICATOR_H);
    }

    #[test]
    fn popup_ongoing_indicator_moves_cards_below_it() {
        let notifications = [notification(1, "Visible notification", &[])];
        let mut layers = LayerStack::with_font_system(shared_font_system());
        let height = build_popup_frame(
            &mut layers,
            &Theme::forge(),
            &notifications,
            2,
            false,
            0.0,
            1.0,
            AWAY,
        );
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        // The card's own rect (its layer also covers the shadow) starts
        // below the indicator chip.
        let view = CardView::popup(&notifications[0]);
        let card = popup_front_rect(layers.base_mut(), &Theme::forge(), &view, 2, 0.0);
        let indicator = report.node("popup.ongoing_indicator").unwrap().bounds;
        assert!(card.y >= indicator.bottom() + INDICATOR_GAP);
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
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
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
                .all(|layer| layer.list.chrome_instances().next().is_some())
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
        let theme = Theme::forge();
        for hovered in [false, true] {
            match card_surface(&theme, hovered).background {
                Background::Solid(c) => assert_eq!(c[3], 1.0),
                other => panic!("expected a solid card fill, got {other:?}"),
            }
        }
    }

    #[test]
    fn popup_shadow_fits_inside_the_window_margin() {
        let shadow = popup_shadow(&Theme::forge());
        let card = Rect::new(MARGIN, MARGIN, CARD_W, 80.0);
        let ink = shadow.ink_rect(card);
        assert!(ink.x >= 0.0 && ink.y >= 0.0, "{ink:?}");
        assert!(ink.right() <= POPUP_W, "{ink:?}");
        assert!(ink.bottom() <= card.bottom() + MARGIN, "{ink:?}");
    }

    #[test]
    fn controls_sit_inside_the_card() {
        let theme = Theme::forge();
        let notification = notification(1, "Body", &["Open", "Snooze"]);
        let view = CardView::popup(&notification);
        let mut list = DrawList::with_font_system(shared_font_system());
        let rect = popup_front_rect(&mut list, &theme, &view, 0, 0.0);
        let actions = action_rects(&mut list, &theme, &view, rect);
        assert_eq!(actions.len(), 2);
        let close = close_rect(&theme, &view, rect).expect("cards with actions are closable");
        for r in actions.iter().chain(std::iter::once(&close)) {
            assert!(
                r.x >= rect.x && r.right() <= rect.right(),
                "{r:?} in {rect:?}"
            );
            assert!(
                r.y >= rect.y && r.bottom() <= rect.bottom(),
                "{r:?} in {rect:?}"
            );
        }
        assert!(actions[0].right() < actions[1].x);
        assert!(!close.contains(actions[1].x, actions[1].y));
    }

    #[test]
    fn action_less_cards_have_no_close_key() {
        let notification = notification(1, "Body", &[]);
        let view = CardView::popup(&notification);
        let rect = Rect::new(0.0, 0.0, CARD_W, 60.0);
        assert!(close_rect(&Theme::forge(), &view, rect).is_none());
    }

    #[test]
    fn long_messages_overflow_and_expand() {
        let theme = Theme::forge();
        let long = notification(1, &"word ".repeat(80), &[]);
        let short = notification(2, "Short", &[]);
        let mut list = DrawList::with_font_system(shared_font_system());
        let long_view = CardView::popup(&long);
        assert!(message_overflows(&mut list, &theme, &long_view, CARD_W));
        assert!(!message_overflows(
            &mut list,
            &theme,
            &CardView::popup(&short),
            CARD_W
        ));
        let collapsed = card_height(&mut list, &theme, &long_view, CARD_W, 0.0);
        let expanded = card_height(&mut list, &theme, &long_view, CARD_W, 1.0);
        assert!(expanded > collapsed);
    }

    #[test]
    fn meta_line_names_the_server_only_for_remote_notifications() {
        assert!(via_server("wss://home/ws", "home"));
        assert!(!via_server(LOCAL_SERVER_KEY, LOCAL_SERVER_LABEL));
        assert!(via_server("", "home"));
        assert!(!via_server("", LOCAL_SERVER_LABEL));
        assert!(!via_server("", ""));

        assert_eq!(meta_text("sso", true, "home", None), "sso · home");
        assert_eq!(meta_text("sso", false, "local", None), "sso");
        assert_eq!(meta_text("", true, "home", Some("5m ago")), "home · 5m ago");
        assert_eq!(
            meta_text("", false, "local", Some("just now")),
            "local · just now"
        );
    }

    #[test]
    fn remote_cards_draw_a_server_icon_and_local_cards_do_not() {
        let theme = Theme::forge();
        let remote = notification(1, "From a server", &[]);
        let mut local = notification(2, "From this machine", &[]);
        local.server_key = LOCAL_SERVER_KEY.to_string();
        local.server_label = LOCAL_SERVER_LABEL.to_string();

        let remote_view = CardView::popup(&remote);
        assert!(remote_view.via_server);
        assert_eq!(remote_view.meta, "Tests · Test server");
        let local_view = CardView::popup(&local);
        assert!(!local_view.via_server);
        assert_eq!(local_view.meta, "Tests");

        for (view, icons) in [(&remote_view, 1), (&local_view, 0)] {
            let mut list = DrawList::with_font_system(shared_font_system());
            let rect = Rect::new(
                0.0,
                0.0,
                CARD_W,
                card_height(&mut list, &theme, view, CARD_W, 0.0),
            );
            draw_card(
                &mut list,
                &theme,
                view,
                CardPaint {
                    rect,
                    expand_t: 0.0,
                    hovered: false,
                    controls: None,
                    shadow: false,
                },
            );
            assert_eq!(list.icons_msdf.len(), icons);
            DebugReport::measured(&mut list, rect).assert_clean();
        }
    }

    #[test]
    fn status_strings_map_to_severity() {
        assert_eq!(severity("success"), Severity::Success);
        assert_eq!(severity("warning"), Severity::Warning);
        assert_eq!(severity("error"), Severity::Error);
        assert_eq!(severity("info"), Severity::Info);
        assert_eq!(severity("anything else"), Severity::Info);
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
        let theme = Theme::forge();
        let mut front = notification(
            1,
            "This expanded notification demonstrates wrapped content and action controls, with enough text to need the hover expansion.",
            &["Open", "Retry", "Dismiss"],
        );
        front.action_states = vec![ActionState::Idle, ActionState::Error, ActionState::Loading];
        let mut rear = notification(2, "A notification stacked behind the first card.", &[]);
        rear.payload.status = "warning".to_string();
        let notifications = [front, rear];
        let mut layers = gpu.layer_stack();
        // Hover the first action button so its hover face shows.
        let mut probe = DrawList::with_font_system(shared_font_system());
        let view = CardView::popup(&notifications[0]);
        let rect = popup_front_rect(&mut probe, &theme, &view, 2, 1.0);
        let first = action_rects(&mut probe, &theme, &view, rect)[0];
        let cursor = (first.x + 4.0, first.y + 4.0);
        let height = build_popup_frame(
            &mut layers,
            &theme,
            &notifications,
            2,
            true,
            1.0,
            1.0,
            cursor,
        );
        let size = (FRAME_W as u32, height.ceil() as u32);
        let report =
            DebugReport::measured_layers(&mut layers, Rect::new(0.0, 0.0, FRAME_W, height.ceil()));
        report.assert_clean();
        let output = std::path::Path::new("target/ui-screenshots/popup");
        report.write_to_dir(output).expect("write popup report");
        let pixels = gpu.capture_layers(&layers, size, wgpu_gameui::Srgb::TRANSPARENT);
        wgpu_gameui::write_png(output.join("frame.png"), &pixels, size)
            .expect("write popup screenshot");
        println!("wrote {}", output.join("frame.png").display());
    }
}
