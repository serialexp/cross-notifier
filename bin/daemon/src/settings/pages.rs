//! What the settings view asks of the app: the rows it cannot draw from the
//! schema (the server and rule lists, the calendar feeds, the duplicate
//! calendar warning), the page badges, the footer, and which calendar
//! settings show for the chosen source.

use wgpu_gameui::layout::Rect;
use wgpu_gameui::{
    Banner, Button, CustomFrame, CustomLayout, CustomPlan, CustomRow, CustomStop, DrawList,
    DropdownId, EmptyState, FocusId, IconKey, Ink, PageBadge, PhosphorIcon, PlacedRow, Setting,
    SettingField, SettingList, SettingListAction, SettingListEditor, SettingListItem,
    SettingListPart, SettingListState, SettingSection, SettingStatus, SettingsHooks, SettingsPage,
    SettingsTab, Severity, SpanTab, SpanTabs, StyleKey, StyleResolver, TextBlock, TextInputOptions,
    TextSize, Tone, UiContext,
};

use super::model::{
    ACTIONS, Model, ServerItem, Status, action_label, regex_error, sound_label, url_error,
};
use super::schema::*;
use crate::config::{NotificationRule, RuleAction};

/// The lists. Servers are not ordered and have no switch; rules are
/// checked top to bottom, so they are numbered and can be dragged.
const SERVER_LIST: SettingList = SettingList::new(0x5E00_0000_0000)
    .numbered(false)
    .reorderable(false)
    .toggles(false);
const RULE_LIST: SettingList = SettingList::new(0x5F00_0000_0000).toggles(false);

/// The focus ids of the page's own keys.
const ADD_SERVER: FocusId = 0x6000_0000_0001;
const ADD_RULE: FocusId = 0x6000_0000_0002;
const EMPTY_SERVER: FocusId = 0x6000_0000_0003;
const EMPTY_RULE: FocusId = 0x6000_0000_0004;

/// An editor's widgets: `base + key × 16 + which`, so each item keeps its
/// own caret and a dropdown's pick names the item it belongs to.
const SERVER_FIELDS: FocusId = 0x6100_0000_0000;
const RULE_FIELDS: FocusId = 0x6200_0000_0000;
const PER_ITEM: u64 = 16;

const S_LABEL: u64 = 0;
const S_URL: u64 = 1;
const S_SECRET: u64 = 2;
const S_TEST: u64 = 3;

const R_SERVER: u64 = 0;
const R_SOURCE: u64 = 1;
const R_STATUS: u64 = 2;
const R_PATTERN: u64 = 3;
const R_THEN: u64 = 4;
const R_SOUND: u64 = 5;
const R_BROWSE: u64 = 6;
const R_PLAY: u64 = 7;

fn widget(base: FocusId, key: u64, which: u64) -> FocusId {
    base + key * PER_ITEM + which
}

/// The item and widget a focus id of `base` names.
fn decode(base: FocusId, id: FocusId) -> Option<(u64, u64)> {
    let offset = id.checked_sub(base)?;
    (offset < 0x0100_0000_0000).then_some((offset / PER_ITEM, offset % PER_ITEM))
}

/// The page's own rows. A list's rows carry the top bit, so these stay
/// clear of it.
const HEAD: u64 = 0;
const EMPTY: u64 = 1;
const FEEDS_HEAD: u64 = 2;
const BANNER: u64 = 3;
const FEED_ROW: u64 = 0x100;
const SEARCH_ROW: u64 = 0x1000;

/// The gap between a summary's lines (Forge's).
const SUMMARY_GAP: f32 = 3.0;
/// A calendar feed's row, the space above the first, and its id column.
const FEED_H: f32 = 22.0;
const FEED_TOP: f32 = 4.0;
const FEED_PAD_X: f32 = 6.0;
const FEED_GAP: f32 = 10.0;
const FEED_ID_W: f32 = 84.0;
/// A search result's row, and the space above the first.
const SEARCH_GAP: f32 = 6.0;
const SEARCH_TOP: f32 = 6.0;
/// The status column at the right of a server's search result.
const SEARCH_STATUS_W: f32 = 96.0;
/// The space above the duplicate calendar warning.
const BANNER_TOP: f32 = 12.0;
/// The Connection field: the space above its status lines, between them,
/// and between them and the Test key (Forge's).
const CONNECTION_TOP: f32 = 4.0;
const CONNECTION_GAP: f32 = 4.0;
const TEST_GAP: f32 = 10.0;
const TEST_PAD_X: f32 = 10.0;
/// The keys beside the sound dropdown.
const SOUND_GAP: f32 = 6.0;
const BROWSE_PAD_X: f32 = 8.0;

const STATUSES: [&str; 4] = ["info", "success", "warning", "error"];

/// A key's tooltip: its words, where it is, and its focus id.
type Tip = (&'static str, Rect, FocusId);

/// What the rows asked for that the window does: a test, a file picker, a
/// sound.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Test { url: String, secret: String },
    PickSound(u64),
    Play(String),
}

pub struct Pages {
    pub model: Model,
    servers: SettingListState,
    rules: SettingListState,
    /// What the hooks read of the values while the view holds them.
    cal_source: String,
    cal_summary: bool,
    footer: String,
    pub requests: Vec<Request>,
}

impl Pages {
    pub fn new(model: Model, footer: String) -> Self {
        let mut pages = Self {
            model,
            servers: SettingListState::new(),
            rules: SettingListState::new(),
            cal_source: String::new(),
            cal_summary: false,
            footer,
            requests: Vec::new(),
        };
        pages.sync();
        pages
    }

    /// Read what the hooks need from the values, before the view takes
    /// them for a frame.
    pub fn sync(&mut self) {
        self.model
            .values
            .text(CAL_SOURCE)
            .clone_into(&mut self.cal_source);
        self.cal_summary = self.model.values.flag(CAL_SUMMARY);
    }

    /// A dropdown of the custom rows picked `index`. False for another
    /// dropdown.
    pub fn picked(&mut self, id: DropdownId, index: usize) -> bool {
        let Some((key, which)) = decode(RULE_FIELDS, id) else {
            return false;
        };
        let Some(rule) = self.model.rule(key) else {
            return false;
        };
        let options = match which {
            R_SERVER => server_options(&self.model, rule),
            R_STATUS => status_options(rule),
            R_SOUND => sound_options(rule),
            _ => return false,
        };
        let Some((value, _)) = options.into_iter().nth(index) else {
            return true;
        };
        self.model.edit_rule(key, |rule| match which {
            R_SERVER => rule.server = value,
            R_STATUS => rule.status = value,
            _ => rule.sound = value,
        });
        true
    }

    fn apply_server_action(&mut self, action: Option<SettingListAction>) {
        match action {
            Some(SettingListAction::Edit(key)) => self.model.editing_server = Some(key),
            Some(SettingListAction::Done(key)) => self.model.server_done(key),
            Some(SettingListAction::Remove(key)) => self.model.remove_server(key),
            _ => {}
        }
    }

    fn apply_rule_action(&mut self, action: Option<SettingListAction>) {
        match action {
            Some(SettingListAction::Edit(key)) => self.model.editing_rule = Some(key),
            Some(SettingListAction::Done(key)) => self.model.rule_done(key),
            Some(SettingListAction::Remove(key)) => self.model.remove_rule(key),
            Some(SettingListAction::Move(moved)) => self.model.move_rule(moved.from, moved.to),
            _ => {}
        }
    }

    // ── Servers ──────────────────────────────────────────────────────────

    fn servers_head(&self) -> SettingSection<'static> {
        SettingSection::new("Notification servers")
            .count(self.model.servers.len())
            .action("Add Server", ADD_SERVER)
            .describe(
                "Every server's notifications arrive here. An exclusive notification resolves \
                 on whichever client acts first.",
            )
    }

    fn plan_servers(
        &mut self,
        query: Option<&str>,
        layout: &CustomLayout,
        list: &mut DrawList,
    ) -> CustomPlan {
        let styles = layout.styles;
        let edges = (layout.left, layout.right);
        if let Some(query) = query {
            let line = line_height(list, styles);
            let hits = self.server_hits(query);
            return search_plan(hits.len(), line);
        }
        let mut rows = vec![CustomRow {
            id: HEAD,
            height: self.servers_head().height(edges.1 - edges.0, list, styles),
            stops: vec![CustomStop::new(ADD_SERVER)],
        }];
        if self.model.servers.is_empty() {
            rows.push(CustomRow {
                id: EMPTY,
                height: EmptyState::HEIGHT,
                stops: vec![CustomStop::new(EMPTY_SERVER)],
            });
        }
        let summary_w = SERVER_LIST.summary_width(edges, false, list, styles);
        let field_w = SettingList::field_width(edges, styles);
        let control_h = styles.scalar(StyleKey::InputHeight);
        let items: Vec<SettingListItem> = (self.model.servers.iter())
            .map(|item| {
                let summary_h = self.server_summary_height(item, summary_w, list, styles);
                let row = SettingListItem::new(item.key, summary_h);
                if self.model.editing_server != Some(item.key) {
                    return row;
                }
                row.editing(self.server_editor(item, field_w, control_h, list, styles))
            })
            .collect();
        rows.extend(SERVER_LIST.plan(&items, &mut self.servers, list, styles));
        let feeds = self.model.server_feeds();
        if !feeds.is_empty() {
            let note = feeds_note(&feeds);
            let head = feeds_head(feeds.len(), &note);
            rows.push(CustomRow {
                id: FEEDS_HEAD,
                height: head.height(edges.1 - edges.0, list, styles) + FEED_TOP,
                stops: Vec::new(),
            });
            rows.extend((0..feeds.len() as u64).map(|i| CustomRow {
                id: FEED_ROW + i,
                height: FEED_H,
                stops: Vec::new(),
            }));
        }
        CustomPlan { rows, count: 0 }
    }

    /// The servers whose label or address holds `query`.
    fn server_hits(&self, query: &str) -> Vec<&ServerItem> {
        (self.model.servers.iter())
            .filter(|item| {
                let server = item.saved.as_ref().unwrap_or(&item.draft);
                format!("{} {}", server.label, server.url)
                    .to_lowercase()
                    .contains(query)
            })
            .collect()
    }

    fn server_summary_height(
        &self,
        item: &ServerItem,
        width: f32,
        list: &mut DrawList,
        styles: &StyleResolver,
    ) -> f32 {
        let status = self.model.server_status(item);
        list.measure_block(&title(styles, "A", 0.0, 0.0)).1
            + SUMMARY_GAP
            + line_height(list, styles)
            + SUMMARY_GAP
            + setting_status(&status).height(width, list, styles)
    }

    fn server_editor(
        &self,
        item: &ServerItem,
        field_w: f32,
        control_h: f32,
        list: &mut DrawList,
        styles: &StyleResolver,
    ) -> SettingListEditor {
        let key = item.key;
        let url_problem = url_error(&item.draft.url);
        let height = |field: SettingField, control_h: f32, list: &mut DrawList| {
            field.height(field_w, control_h, list, styles)
        };
        let connection_h =
            connection_height(&self.model, item, control_width(field_w), list, styles);
        let (title, footer) = match (item.is_new(), item.is_dirty()) {
            (true, _) => ("new server", "Done saves and reconnects"),
            (false, true) => ("editing \u{b7} not saved", "Done saves and reconnects"),
            (false, false) => ("editing", "no changes"),
        };
        SettingListEditor::new()
            .title(title)
            .note(footer)
            .remove_label(if item.is_new() { "Discard" } else { "Remove" })
            .field(
                height(label_field(), control_h, list),
                vec![CustomStop::text(widget(SERVER_FIELDS, key, S_LABEL))],
            )
            .field(
                height(address_field(url_problem), control_h, list),
                vec![CustomStop::text(widget(SERVER_FIELDS, key, S_URL))],
            )
            .field(
                height(secret_field(), control_h, list),
                vec![CustomStop::text(widget(SERVER_FIELDS, key, S_SECRET))],
            )
            .field(
                height(connection_field(), connection_h, list),
                vec![CustomStop::new(widget(SERVER_FIELDS, key, S_TEST))],
            )
    }

    fn draw_servers(&mut self, row: &PlacedRow, frame: &mut CustomFrame, ui: &mut UiContext) {
        let styles = frame.styles;
        let edges = (frame.left, frame.right);
        if let Some(query) = frame.query {
            let index = (row.id - SEARCH_ROW) as usize;
            let hits = self.server_hits(query);
            let Some(item) = hits.get(index) else {
                return;
            };
            let server = item.saved.as_ref().unwrap_or(&item.draft);
            let top = row.top + search_top(index);
            let status = self.model.server_status(item);
            let text_w = (edges.1 - edges.0 - SEARCH_STATUS_W - FEED_GAP).max(1.0);
            let list = ui.list();
            list.text(
                mono(
                    styles,
                    format!("{} \u{b7} {}", named(&server.label), server.url),
                    edges.0,
                    top,
                )
                .with_max_width(text_w)
                .with_ellipsis(),
            );
            SettingStatus::new(status.tone).label(&status.label).draw(
                (edges.1 - SEARCH_STATUS_W, edges.1),
                top,
                list,
                styles,
            );
            return;
        }
        match row.id {
            HEAD => {
                if self.servers_head().draw(edges, row.top, styles, ui) {
                    self.add_server(frame);
                }
            }
            EMPTY => {
                let rect = Rect::new(edges.0, row.top, edges.1 - edges.0, row.height);
                let pressed = ui.with_draw_context(|cx| {
                    EmptyState::new()
                        .icon(PhosphorIcon::Plugs)
                        .title("No servers")
                        .hint("Local notifications still arrive on localhost:9876.")
                        .action("Add Server")
                        .action_focus(EMPTY_SERVER)
                        .draw(rect, cx)
                });
                if pressed == Some(true) {
                    self.add_server(frame);
                }
            }
            FEEDS_HEAD => {
                let feeds = self.model.server_feeds();
                let note = feeds_note(&feeds);
                feeds_head(feeds.len(), &note).draw(edges, row.top, styles, ui);
            }
            id if (FEED_ROW..SEARCH_ROW).contains(&id) => {
                let index = (id - FEED_ROW) as usize;
                if let Some(feed) = self.model.server_feeds().get(index) {
                    draw_feed(feed, index, edges, row.top, ui.list(), styles);
                }
            }
            _ => {
                let Self { model, servers, .. } = self;
                let mut tests = Vec::new();
                let action = SERVER_LIST.draw(row, servers, frame, ui, |part, ui| match part {
                    SettingListPart::Summary { key, rect, .. } => {
                        if let Some(item) = model.server(key) {
                            draw_server_summary(model, item, rect, ui.list(), styles);
                        }
                    }
                    SettingListPart::Field {
                        key,
                        field,
                        edges,
                        top,
                        ..
                    } => {
                        if let Some(request) =
                            draw_server_field(model, key, field, edges, top, ui, styles)
                        {
                            tests.push(request);
                        }
                    }
                });
                self.requests.extend(tests);
                self.apply_server_action(action);
            }
        }
    }

    fn add_server(&mut self, frame: &mut CustomFrame) {
        let key = self.model.add_server();
        frame.reveal(SettingList::row(key));
    }

    // ── Rules ────────────────────────────────────────────────────────────

    fn rules_head(&self) -> SettingSection<'static> {
        SettingSection::new("Rules")
            .count(self.model.rules.len())
            .action("Add Rule", ADD_RULE)
            .describe(
                "Checked top to bottom against every notification. The first rule that matches \
                 decides. Drag \u{283F} to reorder.",
            )
    }

    fn plan_rules(
        &mut self,
        query: Option<&str>,
        layout: &CustomLayout,
        list: &mut DrawList,
    ) -> CustomPlan {
        let styles = layout.styles;
        let edges = (layout.left, layout.right);
        if let Some(query) = query {
            let line = line_height(list, styles);
            return search_plan(self.rule_hits(query).len(), line);
        }
        let mut rows = vec![CustomRow {
            id: HEAD,
            height: self.rules_head().height(edges.1 - edges.0, list, styles),
            stops: vec![CustomStop::new(ADD_RULE)],
        }];
        if self.model.rules.is_empty() {
            rows.push(CustomRow {
                id: EMPTY,
                height: EmptyState::HEIGHT,
                stops: vec![CustomStop::new(EMPTY_RULE)],
            });
        }
        let summary_w = RULE_LIST.summary_width(edges, false, list, styles);
        let field_w = SettingList::field_width(edges, styles);
        let control_h = styles.scalar(StyleKey::InputHeight);
        let items: Vec<SettingListItem> = (self.model.rules.iter())
            .zip(&self.model.config.rules.rules)
            .map(|(item, rule)| {
                let summary_h = rule_summary_height(rule, summary_w, list, styles);
                let row = SettingListItem::new(item.key, summary_h);
                if self.model.editing_rule != Some(item.key) {
                    return row;
                }
                row.editing(rule_editor(
                    item.key, item.new, rule, field_w, control_h, list, styles,
                ))
            })
            .collect();
        rows.extend(RULE_LIST.plan(&items, &mut self.rules, list, styles));
        CustomPlan { rows, count: 0 }
    }

    /// The places of the rules whose fields hold `query`.
    fn rule_hits(&self, query: &str) -> Vec<usize> {
        (self.model.config.rules.rules.iter().enumerate())
            .filter(|(_, rule)| {
                [
                    &rule.server,
                    &rule.source,
                    &rule.status,
                    &rule.pattern,
                    &rule.sound,
                ]
                .iter()
                .any(|field| field.to_lowercase().contains(query))
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn draw_rules(&mut self, row: &PlacedRow, frame: &mut CustomFrame, ui: &mut UiContext) {
        let styles = frame.styles;
        let edges = (frame.left, frame.right);
        if let Some(query) = frame.query {
            let index = (row.id - SEARCH_ROW) as usize;
            let Some(&place) = self.rule_hits(query).get(index) else {
                return;
            };
            let rule = &self.model.config.rules.rules[place];
            let text = format!(
                "#{}  {}  \u{2192} {}",
                place + 1,
                rule_summary(rule),
                action_label(rule.effective_action())
            );
            ui.list().text(
                mono(styles, text, edges.0, row.top + search_top(index))
                    .with_max_width(edges.1 - edges.0)
                    .with_ellipsis(),
            );
            return;
        }
        match row.id {
            HEAD => {
                if self.rules_head().draw(edges, row.top, styles, ui) {
                    self.add_rule(frame);
                }
            }
            EMPTY => {
                let rect = Rect::new(edges.0, row.top, edges.1 - edges.0, row.height);
                let pressed = ui.with_draw_context(|cx| {
                    EmptyState::new()
                        .icon(PhosphorIcon::Funnel)
                        .title("No rules")
                        .hint("Every notification shows with its own sound.")
                        .action("Add Rule")
                        .action_focus(EMPTY_RULE)
                        .draw(rect, cx)
                });
                if pressed == Some(true) {
                    self.add_rule(frame);
                }
            }
            _ => {
                let Self { model, rules, .. } = self;
                let mut requests = Vec::new();
                let mut tips = Vec::new();
                let action = RULE_LIST.draw(row, rules, frame, ui, |part, ui| match part {
                    SettingListPart::Summary { key, rect, .. } => {
                        if let Some(rule) = model.rule(key) {
                            draw_rule_summary(rule, rect, ui.list(), styles);
                        }
                    }
                    SettingListPart::Field {
                        key,
                        field,
                        edges,
                        top,
                        ..
                    } => {
                        let request =
                            draw_rule_field(model, key, field, edges, top, ui, styles, &mut tips);
                        requests.extend(request);
                    }
                });
                for (label, rect, id) in tips {
                    frame.tooltip(label, rect, Some(id));
                }
                self.requests.extend(requests);
                self.apply_rule_action(action);
            }
        }
    }

    fn add_rule(&mut self, frame: &mut CustomFrame) {
        let key = self.model.add_rule();
        frame.reveal(SettingList::row(key));
    }

    // ── Calendar ─────────────────────────────────────────────────────────

    fn plan_calendar(
        &self,
        query: Option<&str>,
        layout: &CustomLayout,
        list: &mut DrawList,
    ) -> CustomPlan {
        if query.is_some() {
            return CustomPlan::default();
        }
        let Some(warning) = self.model.duplicate_calendar() else {
            return CustomPlan::default();
        };
        let width = layout.right - layout.left;
        let banner = Banner::new(Severity::Warning, &warning);
        CustomPlan {
            rows: vec![CustomRow {
                id: BANNER,
                height: BANNER_TOP + banner.measure_height(list, layout.styles, width),
                stops: Vec::new(),
            }],
            count: 0,
        }
    }

    fn draw_calendar(&self, row: &PlacedRow, frame: &CustomFrame, ui: &mut UiContext) {
        if row.id != BANNER {
            return;
        }
        let Some(warning) = self.model.duplicate_calendar() else {
            return;
        };
        let rect = Rect::new(
            frame.left,
            row.top + BANNER_TOP,
            frame.right - frame.left,
            row.height - BANNER_TOP,
        );
        Banner::new(Severity::Warning, &warning).draw(rect, ui.list(), frame.styles);
    }
}

impl SettingsHooks for Pages {
    fn unavailable(&self, setting: &Setting) -> Option<&str> {
        (setting.key == CAL_SUMMARY_AT && !self.cal_summary)
            .then_some("Turn on Daily summary first")
    }

    fn hidden(&self, setting: &Setting) -> bool {
        let source = self.cal_source.as_str();
        match setting.key {
            CAL_URL => source != SOURCE_ICS_URL,
            CAL_ENDPOINT => source != SOURCE_CALDAV,
            CAL_FILE => source != SOURCE_ICS_FILE,
            // A URL can need credentials as much as a CalDAV server does.
            CAL_USER | CAL_PASS => source == SOURCE_ICS_FILE,
            // Only macOS can start the daemon at login so far.
            STARTUP_AUTO => !crate::autostart::SUPPORTED,
            _ => false,
        }
    }

    fn footer_note(&self, _tab: Option<&SettingsTab>) -> Option<String> {
        Some(self.footer.clone())
    }

    fn page_badge(&self, page: &SettingsPage) -> Option<PageBadge> {
        match page.id {
            PAGE_SERVERS => self.model.servers_badge(),
            PAGE_RULES => self.model.rules_badge(),
            _ => None,
        }
    }

    fn plan_custom(
        &mut self,
        tag: u32,
        query: Option<&str>,
        layout: &CustomLayout,
        list: &mut DrawList,
    ) -> CustomPlan {
        match tag {
            TAG_SERVERS => self.plan_servers(query, layout, list),
            TAG_RULES => self.plan_rules(query, layout, list),
            TAG_CALENDAR => self.plan_calendar(query, layout, list),
            _ => CustomPlan::default(),
        }
    }

    fn draw_custom(
        &mut self,
        tag: u32,
        row: &PlacedRow,
        frame: &mut CustomFrame,
        ui: &mut UiContext,
    ) {
        match tag {
            TAG_SERVERS => self.draw_servers(row, frame, ui),
            TAG_RULES => self.draw_rules(row, frame, ui),
            TAG_CALENDAR => self.draw_calendar(row, frame, ui),
            _ => {}
        }
    }

    fn finish_custom(&mut self, tag: u32, frame: &mut CustomFrame, ui: &mut UiContext) {
        match tag {
            TAG_SERVERS => {
                let action = SERVER_LIST.finish(&mut self.servers, frame, ui);
                self.apply_server_action(action);
            }
            TAG_RULES => {
                let action = RULE_LIST.finish(&mut self.rules, frame, ui);
                self.apply_rule_action(action);
            }
            _ => {}
        }
    }
}

// ── Text ─────────────────────────────────────────────────────────────────

/// A summary's first line: a name, in the row ink.
fn title(styles: &StyleResolver, text: &str, x: f32, y: f32) -> TextBlock {
    styles.sans_block(text, x, y, TextSize::Row, Ink::Row)
}

/// A mono line: an address, a rule's match.
fn mono(styles: &StyleResolver, text: impl Into<String>, x: f32, y: f32) -> TextBlock {
    styles.mono_block(text.into(), x, y, TextSize::Dense, Ink::Row)
}

fn line_height(list: &mut DrawList, styles: &StyleResolver) -> f32 {
    list.measure_block(&mono(styles, "A", 0.0, 0.0)).1
}

fn named(label: &str) -> &str {
    if label.is_empty() { "Untitled" } else { label }
}

fn setting_status(status: &Status) -> SettingStatus<'_> {
    let line = SettingStatus::new(status.tone).label(&status.label);
    match &status.detail {
        Some(detail) => line.detail(detail),
        None => line,
    }
}

/// `prefix` in the muted ink, then `text` in `block`'s, from `x`. Returns
/// the bottom of the line.
fn prefixed(
    list: &mut DrawList,
    styles: &StyleResolver,
    prefix: &str,
    block: TextBlock,
    width: f32,
) -> f32 {
    let (x, y) = (block.x, block.y);
    let lead = styles
        .mono_block(prefix, x, y, TextSize::Dense, Ink::Muted)
        .with_max_width(width);
    let lead_w = styles.mono_width(list, prefix, TextSize::Dense);
    let mut rest = block;
    rest.x = x + lead_w;
    let rest = rest
        .with_max_width((width - lead_w).max(1.0))
        .with_ellipsis();
    let height = list.measure_block(&rest).1;
    list.text(lead);
    list.text(rest);
    y + height
}

// ── Servers ──────────────────────────────────────────────────────────────

fn draw_server_summary(
    model: &Model,
    item: &ServerItem,
    rect: Rect,
    list: &mut DrawList,
    styles: &StyleResolver,
) {
    let server = item.saved.as_ref().unwrap_or(&item.draft);
    let name = title(styles, named(&server.label), rect.x, rect.y)
        .with_max_width(rect.width)
        .with_ellipsis();
    let mut y = rect.y + list.measure_block(&name).1 + SUMMARY_GAP;
    list.text(name);
    let address = if server.url.is_empty() {
        "no address"
    } else {
        &server.url
    };
    let address = mono(styles, address, rect.x, y)
        .with_max_width(rect.width)
        .with_ellipsis();
    y += list.measure_block(&address).1 + SUMMARY_GAP;
    list.text(address);
    let status = model.server_status(item);
    setting_status(&status).draw((rect.x, rect.right()), y, list, styles);
}

fn label_field() -> SettingField<'static> {
    SettingField::new("Label").hint("Shown on notifications as source \u{b7} label.")
}

fn address_field(error: Option<&str>) -> SettingField<'_> {
    let field = SettingField::new("Address")
        .hint("The server's WebSocket endpoint, usually ending in /ws.");
    match error {
        Some(error) => field.error(error),
        None => field,
    }
}

fn secret_field() -> SettingField<'static> {
    SettingField::new("Secret").hint("Shared secret the server was started with (-secret).")
}

fn connection_field() -> SettingField<'static> {
    SettingField::new("Connection")
        .hint("Test tries the address and secret above without saving them.")
}

fn test_key() -> Button {
    Button::new("Test").pad_x(TEST_PAD_X)
}

/// How wide a field's control is in fields `field_w` wide.
fn control_width(field_w: f32) -> f32 {
    SettingField::control_rect((0.0, field_w), 0.0, 0.0).width
}

/// A text field in `control`. Returns the text when it was typed in.
fn text_field(
    ui: &mut UiContext,
    id: FocusId,
    control: Rect,
    value: &str,
    placeholder: &str,
    mono: bool,
    invalid: bool,
) -> Option<String> {
    let mut text = value.to_owned();
    ui.push();
    ui.translate(control.x, control.y);
    let typed = ui.text_input_with(
        id,
        &mut text,
        placeholder,
        Some(control.width),
        TextInputOptions { mono, invalid },
    );
    ui.pop();
    typed.then_some(text)
}

/// Draw field `field` of server `key`'s editor. Returns the test its Test
/// key started.
fn draw_server_field(
    model: &mut Model,
    key: u64,
    field: usize,
    edges: (f32, f32),
    top: f32,
    ui: &mut UiContext,
    styles: &StyleResolver,
) -> Option<Request> {
    let control_h = styles.scalar(StyleKey::InputHeight);
    let item = model.server(key)?.clone();
    let draft = &item.draft;
    let id = |which| widget(SERVER_FIELDS, key, which);
    match field as u64 {
        S_LABEL => {
            let control = label_field().draw(edges, top, control_h, ui.list(), styles);
            let text = text_field(ui, id(S_LABEL), control, &draft.label, "Work", false, false)?;
            model.server_mut(key)?.draft.label = text;
        }
        S_URL => {
            let field = address_field(url_error(&draft.url));
            let control = field.draw(edges, top, control_h, ui.list(), styles);
            let text = text_field(
                ui,
                id(S_URL),
                control,
                &draft.url,
                "wss://host:9876/ws",
                true,
                field.invalid(),
            )?;
            model.server_mut(key)?.draft.url = text;
        }
        S_SECRET => {
            let control = secret_field().draw(edges, top, control_h, ui.list(), styles);
            let text = text_field(ui, id(S_SECRET), control, &draft.secret, "", true, false)?;
            model.server_mut(key)?.draft.secret = text;
        }
        S_TEST => {
            let width = control_width(edges.1 - edges.0);
            let height = connection_height(model, &item, width, ui.list(), styles);
            let control = connection_field().draw(edges, top, height, ui.list(), styles);
            let (test_w, test_h) = test_key().intrinsic_size(ui.list(), styles);
            let lines_right = control.right() - TEST_GAP - test_w;
            let mut y = control.y + CONNECTION_TOP;
            let client = model.editor_status(&item);
            let line = setting_status(&client);
            let lines = (control.x, lines_right.max(control.x + 1.0));
            line.draw(lines, y, ui.list(), styles);
            if let Some(test) = model.test_status(&item) {
                y += line.height(lines.1 - lines.0, ui.list(), styles) + CONNECTION_GAP;
                setting_status(&test).draw(lines, y, ui.list(), styles);
            }
            ui.push();
            ui.translate(control.right() - test_w, control.y);
            let pressed = ui.button(
                test_key()
                    .enabled(model.can_test(&item))
                    .focusable(id(S_TEST)),
                Some(test_w),
                Some(test_h),
            );
            ui.pop();
            if pressed {
                let (url, secret) = model.start_test(key)?;
                return Some(Request::Test { url, secret });
            }
        }
        _ => {}
    }
    None
}

/// How tall the Connection field's control is: the client's status, the
/// test's under it, and the Test key at the right.
fn connection_height(
    model: &Model,
    item: &ServerItem,
    width: f32,
    list: &mut DrawList,
    styles: &StyleResolver,
) -> f32 {
    let (test_w, test_h) = test_key().intrinsic_size(list, styles);
    let lines_w = (width - TEST_GAP - test_w).max(1.0);
    let mut lines =
        CONNECTION_TOP + setting_status(&model.editor_status(item)).height(lines_w, list, styles);
    if let Some(test) = model.test_status(item) {
        lines += CONNECTION_GAP + setting_status(&test).height(lines_w, list, styles);
    }
    lines.max(test_h)
}

fn feeds_head(count: usize, note: &str) -> SettingSection<'_> {
    SettingSection::new("Calendar feeds from servers")
        .count(count)
        .describe(note)
}

/// Which servers push the feeds: "Pushed by the Work server.", "Pushed by
/// the Work and Home servers."
fn feeds_note(feeds: &[super::model::ServerFeed]) -> String {
    let mut servers: Vec<&str> = Vec::new();
    for feed in feeds {
        if !servers.contains(&feed.server.as_str()) {
            servers.push(&feed.server);
        }
    }
    let names = match servers.as_slice() {
        [one] => format!("the {one} server"),
        [rest @ .., last] => format!("the {} and {last} servers", rest.join(", ")),
        [] => String::new(),
    };
    format!("Pushed by {names}. Change them in the server's config.")
}

/// How a feed's kind reads.
fn kind_label(kind: &str) -> &str {
    match kind {
        cross_notifier_calendar::KIND_CALDAV => "caldav",
        cross_notifier_calendar::KIND_ICS_URL => "icsUrl",
        cross_notifier_calendar::KIND_ICS_FILE => "icsFile",
        other => other,
    }
}

fn draw_feed(
    feed: &super::model::ServerFeed,
    index: usize,
    edges: (f32, f32),
    top: f32,
    list: &mut DrawList,
    styles: &StyleResolver,
) {
    let top = top + if index == 0 { FEED_TOP } else { 0.0 };
    if index.is_multiple_of(2) {
        let zebra = styles.color(StyleKey::RowZebra);
        list.quad(edges.0, top, edges.1 - edges.0, FEED_H, zebra);
    }
    let cell = |text: &str, x: f32, ink: Ink| {
        styles.mono_block(text.to_owned(), x, 0.0, TextSize::Dense, ink)
    };
    let id = format!(
        "id {}",
        feed.fingerprint.chars().take(8).collect::<String>()
    );
    let origin = format!("{} \u{b7} {}", kind_label(&feed.kind), feed.server);
    let origin_w = styles.mono_width(list, &origin, TextSize::Dense);
    let id_x = edges.1 - FEED_PAD_X - FEED_ID_W;
    let origin_x = id_x - FEED_GAP - origin_w;
    let label_x = edges.0 + FEED_PAD_X;
    let blocks = [
        cell(&feed.label, label_x, Ink::Cell)
            .with_max_width((origin_x - FEED_GAP - label_x).max(1.0)),
        cell(&origin, origin_x, Ink::Muted),
        cell(&id, id_x, Ink::Muted).with_max_width(FEED_ID_W),
    ];
    for mut block in blocks {
        let height = list.measure_block(&block).1;
        block.y = top + (FEED_H - height) / 2.0;
        list.text(block.with_ellipsis());
    }
}

// ── Rules ────────────────────────────────────────────────────────────────

/// What a rule matches: "any server · ci · error  /pattern/".
fn rule_summary(rule: &NotificationRule) -> String {
    let or = |value: &str, any: &str| {
        if value.is_empty() {
            any.to_owned()
        } else {
            value.to_owned()
        }
    };
    let mut text = [
        or(&rule.server, "any server"),
        or(&rule.source, "any source"),
        or(&rule.status, "any status"),
    ]
    .join(" \u{b7} ");
    if !rule.pattern.is_empty() {
        text.push_str(&format!("  /{}/", rule.pattern));
    }
    text
}

/// What a matching rule does: "Silent · ding.wav".
fn rule_then(rule: &NotificationRule) -> String {
    let action = action_label(rule.effective_action());
    if rule.sound.is_empty() {
        action.to_owned()
    } else {
        format!("{action} \u{b7} {}", sound_label(&rule.sound))
    }
}

fn rule_problem(rule: &NotificationRule) -> Option<Status> {
    regex_error(&rule.pattern).map(|_| Status {
        tone: wgpu_gameui::SettingStatusTone::Error,
        label: "1 problem".to_owned(),
        detail: Some("Skipped until fixed.".to_owned()),
    })
}

fn rule_summary_height(
    rule: &NotificationRule,
    width: f32,
    list: &mut DrawList,
    styles: &StyleResolver,
) -> f32 {
    let mut height = line_height(list, styles)
        + SUMMARY_GAP
        + list.measure_block(&title(styles, "A", 0.0, 0.0)).1;
    if let Some(problem) = rule_problem(rule) {
        height += SUMMARY_GAP + setting_status(&problem).height(width, list, styles);
    }
    height
}

fn draw_rule_summary(
    rule: &NotificationRule,
    rect: Rect,
    list: &mut DrawList,
    styles: &StyleResolver,
) {
    let matches = mono(styles, rule_summary(rule), rect.x, rect.y);
    let y = prefixed(list, styles, "if ", matches, rect.width) + SUMMARY_GAP;
    let then = title(styles, &rule_then(rule), rect.x, y);
    let mut y = prefixed(list, styles, "then ", then, rect.width);
    if let Some(problem) = rule_problem(rule) {
        y += SUMMARY_GAP;
        setting_status(&problem).draw((rect.x, rect.right()), y, list, styles);
    }
}

/// Add `current` to `options` when none holds it, so a value set by hand
/// still shows.
fn keep_current(options: &mut Vec<(String, String)>, current: &str, label: String) {
    if !current.is_empty() && !options.iter().any(|(value, _)| value == current) {
        options.push((current.to_owned(), label));
    }
}

fn status_options(rule: &NotificationRule) -> Vec<(String, String)> {
    let mut options = vec![(String::new(), "Any status".to_owned())];
    options.extend(
        STATUSES
            .iter()
            .map(|status| ((*status).to_owned(), (*status).to_owned())),
    );
    keep_current(&mut options, &rule.status, rule.status.clone());
    options
}

fn sound_options(rule: &NotificationRule) -> Vec<(String, String)> {
    let mut options = vec![(String::new(), "No sound".to_owned())];
    options.extend(
        crate::sound::builtin_sounds()
            .iter()
            .map(|sound| ((*sound).to_owned(), (*sound).to_owned())),
    );
    keep_current(&mut options, &rule.sound, sound_label(&rule.sound));
    options
}

/// "Any server" and the saved servers' labels, and the rule's own when no
/// server has it now. Rules match a server by its label.
fn server_options(model: &Model, rule: &NotificationRule) -> Vec<(String, String)> {
    let mut options = vec![(String::new(), "Any server".to_owned())];
    for saved in model.servers.iter().filter_map(|item| item.saved.as_ref()) {
        let name = if saved.label.is_empty() {
            &saved.url
        } else {
            &saved.label
        };
        if !name.is_empty() && !options.iter().any(|(value, _)| value == name) {
            options.push((name.clone(), name.clone()));
        }
    }
    keep_current(&mut options, &rule.server, rule.server.clone());
    options
}

fn action_hint(action: &RuleAction) -> &'static str {
    match action {
        RuleAction::Normal => "Popup and sound as usual.",
        RuleAction::Silent => "Stored in the center without a popup.",
        RuleAction::Dismiss => "Never shown and never stored.",
    }
}

/// A rule editor's fields; `error` is the pattern's.
fn rule_fields<'a>(rule: &NotificationRule, error: Option<&'a str>) -> [SettingField<'a>; 6] {
    let pattern =
        SettingField::new("Pattern").hint("Regex over title and message. (?i) ignores case.");
    let pattern = match error {
        Some(error) => pattern.error(error),
        None => pattern,
    };
    [
        SettingField::new("Server"),
        SettingField::new("Source").hint("Exact source name. Empty matches any."),
        SettingField::new("Status"),
        pattern,
        SettingField::new("Then").hint(action_hint(rule.effective_action())),
        SettingField::new("Sound"),
    ]
}

#[allow(clippy::too_many_arguments)]
fn rule_editor(
    key: u64,
    new: bool,
    rule: &NotificationRule,
    field_w: f32,
    control_h: f32,
    list: &mut DrawList,
    styles: &StyleResolver,
) -> SettingListEditor {
    let id = |which| widget(RULE_FIELDS, key, which);
    let stops = [
        vec![CustomStop::new(id(R_SERVER))],
        vec![CustomStop::text(id(R_SOURCE))],
        vec![CustomStop::new(id(R_STATUS))],
        vec![CustomStop::text(id(R_PATTERN))],
        vec![CustomStop::own_arrows(id(R_THEN))],
        vec![
            CustomStop::new(id(R_SOUND)),
            CustomStop::new(id(R_BROWSE)),
            CustomStop::new(id(R_PLAY)),
        ],
    ];
    let error = regex_error(&rule.pattern);
    let footer = if error.is_some() {
        "skipped until fixed"
    } else {
        "changes apply as you type"
    };
    let editor = SettingListEditor::new()
        .title(if new { "new rule" } else { "editing" })
        .note(footer)
        .remove_label(if new { "Discard" } else { "Remove" });
    rule_fields(rule, error.as_deref())
        .into_iter()
        .zip(stops)
        .fold(editor, |editor, (field, stops)| {
            editor.field(field.height(field_w, control_h, list, styles), stops)
        })
}

/// Draw field `field` of rule `key`'s editor, adding its keys' tooltips to
/// `tips`. Returns what its keys asked for.
#[allow(clippy::too_many_arguments)]
fn draw_rule_field(
    model: &mut Model,
    key: u64,
    field: usize,
    edges: (f32, f32),
    top: f32,
    ui: &mut UiContext,
    styles: &StyleResolver,
    tips: &mut Vec<Tip>,
) -> Option<Request> {
    let control_h = styles.scalar(StyleKey::InputHeight);
    let rule = model.rule(key)?.clone();
    let id = |which| widget(RULE_FIELDS, key, which);
    let error = regex_error(&rule.pattern);
    let spec = rule_fields(&rule, error.as_deref()).get(field)?.clone();
    let control = spec.draw(edges, top, control_h, ui.list(), styles);
    match field as u64 {
        R_SERVER => dropdown(
            ui,
            id(R_SERVER),
            control,
            &server_options(model, &rule),
            &rule.server,
        ),
        R_SOURCE => {
            let text = text_field(
                ui,
                id(R_SOURCE),
                control,
                &rule.source,
                "any source",
                false,
                false,
            )?;
            model.edit_rule(key, |rule| rule.source = text);
        }
        R_STATUS => dropdown(
            ui,
            id(R_STATUS),
            control,
            &status_options(&rule),
            &rule.status,
        ),
        R_PATTERN => {
            let text = text_field(
                ui,
                id(R_PATTERN),
                control,
                &rule.pattern,
                "(?i)deploy",
                true,
                spec.invalid(),
            )?;
            model.edit_rule(key, |rule| rule.pattern = text);
        }
        R_THEN => {
            let tabs: Vec<SpanTab> = ACTIONS
                .iter()
                .map(|(_, label)| SpanTab::new(label))
                .collect();
            let action = rule.effective_action();
            let active = ACTIONS
                .iter()
                .position(|(each, _)| each == action)
                .unwrap_or(0);
            let tabs_id = id(R_THEN);
            let picked = ui
                .with_draw_context(|cx| {
                    cx.register_focus(tabs_id);
                    let styles = cx.styles();
                    let picked =
                        SpanTabs::new(&tabs).draw(control, active, cx.draw_list, &styles, cx.input);
                    if picked.is_some() {
                        cx.focus.request(tabs_id);
                    }
                    if cx.focus.is_focused(tabs_id) {
                        cx.draw_focus_ring(control);
                    }
                    picked
                })
                .flatten();
            if let Some((action, _)) = picked.and_then(|index| ACTIONS.get(index)) {
                let action = action.clone();
                model.edit_rule(key, |rule| rule.action = action);
            }
        }
        R_SOUND => return draw_sound(ui, key, &rule, control, styles, tips),
        _ => {}
    }
    None
}

/// A dropdown of `options` in `control`, showing `current`. Its pick comes
/// back through [`Pages::picked`].
fn dropdown(
    ui: &mut UiContext,
    id: DropdownId,
    control: Rect,
    options: &[(String, String)],
    current: &str,
) {
    let labels: Vec<&str> = options.iter().map(|(_, label)| label.as_str()).collect();
    let selected = options
        .iter()
        .position(|(value, _)| value == current)
        .unwrap_or(0);
    ui.push();
    ui.translate(control.x, control.y);
    ui.dropdown(id, &labels, selected, Some(control.width));
    ui.pop();
}

/// The Sound field: the dropdown, "…" to choose a file, and ▶ to hear it.
fn draw_sound(
    ui: &mut UiContext,
    key: u64,
    rule: &NotificationRule,
    control: Rect,
    styles: &StyleResolver,
    tips: &mut Vec<Tip>,
) -> Option<Request> {
    let id = |which| widget(RULE_FIELDS, key, which);
    let browse = Button::new("\u{2026}").pad_x(BROWSE_PAD_X);
    let browse_w = browse.intrinsic_size(ui.list(), styles).0;
    let play = play_key(control.height)
        .enabled(!rule.sound.is_empty())
        .focusable(id(R_PLAY));
    let play_w = play.outer_size(styles)[0];
    let dropdown_w = (control.width - 2.0 * SOUND_GAP - browse_w - play_w).max(1.0);
    dropdown(
        ui,
        id(R_SOUND),
        Rect::new(control.x, control.y, dropdown_w, control.height),
        &sound_options(rule),
        &rule.sound,
    );
    let browse_x = control.x + dropdown_w + SOUND_GAP;
    ui.push();
    ui.translate(browse_x, control.y);
    let chose = ui.button(
        browse.focusable(id(R_BROWSE)),
        Some(browse_w),
        Some(control.height),
    );
    ui.pop();
    let play_rect = Rect::new(control.right() - play_w, control.y, play_w, control.height);
    let browse_rect = Rect::new(browse_x, control.y, browse_w, control.height);
    tips.push(("Choose a sound file\u{2026}", browse_rect, id(R_BROWSE)));
    tips.push(("Play", play_rect, id(R_PLAY)));
    let played = ui
        .with_draw_context(|cx| play.draw(play_rect, cx).clicked)
        .unwrap_or(false);
    if chose {
        Some(Request::PickSound(key))
    } else if played {
        Some(Request::Play(rule.sound.clone()))
    } else {
        None
    }
}

fn play_key(size: f32) -> IconKey {
    IconKey::new(PhosphorIcon::Play, size).tone(Tone::Default)
}

/// Rows for `hits` search results, each `line` tall.
fn search_plan(hits: usize, line: f32) -> CustomPlan {
    CustomPlan {
        rows: (0..hits)
            .map(|index| CustomRow {
                id: SEARCH_ROW + index as u64,
                height: search_top(index) + line,
                stops: Vec::new(),
            })
            .collect(),
        count: hits,
    }
}

fn search_top(index: usize) -> f32 {
    if index == 0 { SEARCH_TOP } else { SEARCH_GAP }
}
