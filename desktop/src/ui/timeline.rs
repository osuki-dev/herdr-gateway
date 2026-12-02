//! The session timeline: per-session state and the virtualised list.
//!
//! Public entry points, all a function of an explicit session so a window can
//! show several timelines at once:
//!
//! - [`session_view`]`(s, k, asid)`: one session's timeline, filling the
//!   space it is given (any width; tiles down to ~480 pt). Call it once per
//!   visible session.
//! - [`view`]`(s, k)`: the selected session's, for the single-session page.
//! - Split tiles (`ui::tiles`) open sessions beside the focused one; every
//!   open session's timeline is kept in `UiState::timelines`.
//!
//! Each session's [`SessionTimeline`] (items, parsed diffs, expanded cards,
//! loaded-history state) lives in `UiState::timelines`; the scroll anchor is
//! the list's own (Rune keeps the reader's row when rows are prepended).
//! Cards are drawn by `ui::parts`, one module per part kind.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};

use muqun_gateway::agents::{
    AgentPart, AgentSessionId, AgentSessionStatus, TimelineItem, TimelineRole,
};
use rune::{col, el, icon, row, text, Cursor, El, GrowthSpec, ScrollSpec};
use rune_kit::diff::{DiffMode, DiffState, DiffView, FileDiff, FileStatus};
use rune_kit::{
    glyphs, Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant,
    Kit, ScrollBar, TextInput,
};

use super::copy::tr_ref;
use super::parts::{self, Tcx};
use super::{muted, UiState};
use crate::model::activity::{self, Block};
use crate::model::commands::Command;

pub use super::parts::approval::permission_card;
pub use super::parts::detail::DetailSheet;
pub use super::parts::question::form_card;

thread_local! {
    static EMPTY: &'static DiffState = Box::leak(Box::new(DiffState::default()));
}

/// A diff with no files, for views whose state went away between frames.
pub fn empty_diff() -> &'static DiffState {
    EMPTY.with(|d| *d)
}

pub fn clip(text: &str, max: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match clean.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &clean[..at]),
        None => clean,
    }
}

/// The least time between two older pages asked for by scrolling.
const PAGE_PAUSE: std::time::Duration = std::time::Duration::from_millis(700);

/// Rows a list estimates before it has measured them.
const ROW_ESTIMATE: f32 = 64.0;
/// Readable line length when a single tile fills the workspace. The session
/// composer shares it so the two line up.
pub const FEED_MAX_W: f32 = 860.0;
/// Left/right breathing room when multiple tiles are visible and content uses 100% width.
pub const MULTI_TILE_FEED_PAD_X: f32 = 24.0;

/// An item's change, parsed the first time a card draws it: a long session
/// of whole-file edits would otherwise diff every one of them on open.
pub struct LazyDiff {
    source: u64,
    build: RefCell<Option<parts::files::BuildFiles>>,
    files: OnceCell<Vec<FileDiff>>,
}

impl LazyDiff {
    pub fn files(&self) -> &[FileDiff] {
        self.files.get_or_init(|| {
            self.build
                .borrow_mut()
                .take()
                .map(|build| build())
                .unwrap_or_default()
        })
    }
}

/// One session's timeline as the UI holds it.
#[derive(Default)]
pub struct SessionTimeline {
    pub items: Vec<TimelineItem>,
    /// Diffs drawn inline, by item id, with the source they were built from.
    pub diffs: HashMap<String, LazyDiff>,
    /// Cards the reader flipped from their default (open ↔ closed), by id.
    pub flipped: HashSet<String>,
    /// No older history to page in.
    pub earlier_exhausted: bool,
    /// A page of older history is on its way.
    pub loading_earlier: bool,
    /// When the last older page landed. While a fling holds the list at its
    /// top, each page would ask for the next at once and pull the whole
    /// history in; the next one waits until the reader moves again.
    pub paged_at: Option<std::time::Instant>,
    /// Bumped whenever rows are added, removed or reordered (the virtual
    /// list's key version).
    pub rev: u64,
    /// The list's rows: items, and runs of tool activity folded together.
    pub blocks: Vec<Block>,
    /// Every item its own row (Settings → General → Group tool calls off).
    pub flat: bool,
    /// Grouping state at the list's end, so appending costs O(1).
    fold: activity::Fold,
    /// Items that name their group: a group's key is its first member's
    /// id, unless an older page grew it upward (see [`Self::prepend`]).
    anchors: HashSet<String>,
    /// Each block's virtual-list key, in step with `blocks`.
    row_keys: Vec<String>,
    /// Group summaries by key, dropped when one of their rows changes.
    stats: RefCell<HashMap<String, std::rc::Rc<activity::Summary>>>,
    pub(super) sent_images: HashMap<String, Vec<String>>,
    inbox_ids: HashSet<String>,
    inbox_seq: u64,
    /// The row the keyboard is on (an item id, or a group's key).
    pub selected: Option<String>,
    /// The reader scrolled up off the bottom: the list stopped following it
    /// and the "Latest" pill shows.
    pub away: bool,
    /// Messages that arrived while away, for the pill's "N new".
    pub unseen: usize,
    /// The row a search hit opened, lit until a moment after `Instant`.
    pub flash: Option<(String, std::time::Instant)>,
}

impl SessionTimeline {
    /// A snapshot: the whole list, as of now. Reader state stays.
    pub fn replace(&mut self, mut items: Vec<TimelineItem>) {
        for item in &mut items {
            self.restore_sent_images(item);
        }
        let started = std::time::Instant::now();
        let keep: HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
        self.sent_images.retain(|id, _| keep.contains(id.as_str()));
        self.diffs.retain(|id, _| keep.contains(id.as_str()));
        self.anchors.retain(|id| keep.contains(id.as_str()));
        for item in &items {
            self.ingest(item);
        }
        self.items = items;
        self.regroup();
        tracing::debug!(
            rows = self.items.len(),
            us = started.elapsed().as_micros() as u64,
            "timeline replaced"
        );
    }

    /// Live rows: replace by id, else append. An update that leaves an
    /// item's [`activity::Class`] alone (a streamed token, a call's output or
    /// state) changes no row; an append touches only the end of the list.
    pub fn upsert(&mut self, items: Vec<TimelineItem>) {
        let mut regroup = false;
        for mut item in items {
            self.restore_sent_images(&mut item);
            self.ingest(&item);
            // New and updated rows are nearly always at the tail.
            match self.items.iter().rposition(|t| t.id == item.id) {
                Some(at) => {
                    regroup |= activity::class(&self.items[at]) != activity::class(&item);
                    self.items[at] = item;
                    if !regroup {
                        self.forget_stats_at(at);
                    }
                }
                None => {
                    if self.away && matches!(item.part, AgentPart::Text { .. }) {
                        self.unseen += 1;
                    }
                    self.items.push(item);
                    if !regroup {
                        self.append_last();
                    }
                }
            }
        }
        if regroup {
            self.regroup();
        }
    }

    /// Fold the newest item into the rows.
    fn append_last(&mut self) {
        let i = self.items.len() - 1;
        let hidden = self.hidden(&self.items[i]);
        let before = self.fold.members();
        match self
            .fold
            .push(&mut self.blocks, &self.items[i], i, !self.flat, hidden)
        {
            activity::Step::Quiet => {}
            activity::Step::Grew => {
                let b = self.blocks.len() - 1;
                self.stats.borrow_mut().remove(&self.row_keys[b]);
                // A lone call the reader opened becomes a group: open the
                // group too, so the call stays in view.
                if before == 1 && self.fold.members() == 2 {
                    if let Block::Group { start, .. } = self.blocks[b] {
                        let first = self.items[start..i]
                            .iter()
                            .find(|t| !activity::invisible(t))
                            .map(|t| t.id.clone());
                        let key = self.row_keys[b].clone();
                        if first.is_some_and(|id| self.flipped.contains(&id))
                            && !self.flipped.contains(&key)
                        {
                            self.flipped.insert(key);
                        }
                    }
                }
            }
            activity::Step::Added => {
                let b = self.blocks.len() - 1;
                self.row_keys.push(self.key_of(self.blocks[b]));
                self.rev += 1;
            }
        }
    }

    /// The block holding item `at`, by its start (blocks are in order).
    fn block_at(&self, at: usize) -> Option<usize> {
        let b = self
            .blocks
            .partition_point(|block| match *block {
                Block::Item(i) | Block::Group { start: i, .. } => i <= at,
            })
            .checked_sub(1)?;
        match self.blocks[b] {
            Block::Item(i) => (i == at).then_some(b),
            Block::Group { end, .. } => (at < end).then_some(b),
        }
    }

    fn forget_stats_at(&self, at: usize) {
        if let Some(b) = self.block_at(at) {
            self.stats.borrow_mut().remove(&self.row_keys[b]);
        }
    }

    /// The reader's virtual-list key of a block: an item's id, or
    /// `grp-<id>` of the item that names its group.
    fn key_of(&self, block: Block) -> String {
        match block {
            Block::Item(i) => self.items[i].id.clone(),
            Block::Group { start, end } => {
                let named = (!self.anchors.is_empty())
                    .then(|| {
                        self.items[start..end]
                            .iter()
                            .find(|t| self.anchors.contains(&t.id))
                    })
                    .flatten()
                    .unwrap_or(&self.items[start]);
                group_key(named)
            }
        }
    }

    /// Block `b`'s key (what scrolling and the keyboard address).
    pub fn block_key(&self, b: usize) -> Option<&str> {
        self.row_keys.get(b).map(String::as_str)
    }

    /// A group's summary, counted once per change to its rows.
    pub fn group_stats(
        &self,
        key: &str,
        start: usize,
        end: usize,
    ) -> std::rc::Rc<activity::Summary> {
        if let Some(hit) = self.stats.borrow().get(key) {
            return hit.clone();
        }
        let items = &self.items[start..end];
        let mut summary = activity::summarize(items);
        for item in items {
            if let Some(files) = self.diffs.get(&item.id).map(LazyDiff::files) {
                summary.added += files.iter().map(|f| f.additions()).sum::<usize>();
                summary.removed += files.iter().map(|f| f.deletions()).sum::<usize>();
            }
        }
        let summary = std::rc::Rc::new(summary);
        self.stats
            .borrow_mut()
            .insert(key.to_string(), summary.clone());
        summary
    }

    /// Whether a group draws folded: it holds more than one row (a run of
    /// one draws as that plain row). Counts classes only, no summary.
    pub fn folds(&self, start: usize, end: usize) -> bool {
        self.items[start..end]
            .iter()
            .filter(|t| activity::class(t) == activity::Class::Activity)
            .nth(1)
            .is_some()
    }

    /// Turn grouping on (`flat` false) or off, refolding when it changes.
    pub fn set_flat(&mut self, flat: bool) {
        if self.flat != flat {
            self.flat = flat;
            self.regroup();
        }
    }

    /// The viewport reached its bottom (`true`) or left it. Arriving
    /// back is when the new messages count as seen.
    pub fn at_bottom(&mut self, at: bool) {
        if at && self.away {
            self.unseen = 0;
        }
        self.away = !at;
    }

    /// A provider may expose a user row before it removes the matching inbox
    /// receipt. Keep the row for replay but present it only after delivery.
    pub fn apply_inbox(&mut self, items: &[crate::model::compose::InboxItem], seq: u64) -> bool {
        if seq < self.inbox_seq {
            return false;
        }
        self.inbox_seq = seq;
        let ids = items.iter().map(|i| i.id.clone()).collect();
        if self.inbox_ids != ids {
            self.inbox_ids = ids;
            self.regroup();
        }
        true
    }

    pub(super) fn holds_inbox(&self, id: &str) -> bool {
        self.inbox_ids.contains(id)
    }

    pub(super) fn inbox_ids_snapshot(&self) -> HashSet<String> {
        self.inbox_ids.clone()
    }

    fn restore_sent_images(&self, item: &mut TimelineItem) {
        if item.role == TimelineRole::User && item.attachments.as_ref().is_none_or(Vec::is_empty) {
            if let Some(paths) = self.sent_images.get(&item.id) {
                item.attachments = Some(paths.clone());
            }
        }
    }

    /// A prompt the inbox still holds: not shown in the list yet.
    fn hidden(&self, row: &TimelineItem) -> bool {
        row.role == TimelineRole::User && self.inbox_ids.contains(&row.message_id)
    }

    /// Fold every row again, after the list changed other than at its end.
    pub(super) fn regroup(&mut self) {
        let (blocks, fold) = activity::blocks(&self.items, !self.flat, |row| self.hidden(row));
        self.blocks = blocks;
        self.fold = fold;
        self.stats.borrow_mut().clear();
        let keys: Vec<String> = self.blocks.iter().map(|b| self.key_of(*b)).collect();
        // Rune's version caches keys, not row contents or measurements.
        if keys != self.row_keys {
            self.row_keys = keys;
            self.rev += 1;
        }
    }

    pub fn remove(&mut self, ids: &[String]) {
        self.items.retain(|t| !ids.contains(&t.id));
        self.regroup();
        for id in ids {
            self.sent_images.remove(id);
            self.diffs.remove(id);
        }
    }

    /// An older page, above what is loaded. When it continues the top
    /// group upward, that group keeps its key (and so its expansion, its
    /// selection and the reader's place).
    pub fn prepend(&mut self, older: Vec<TimelineItem>, exhausted: bool) {
        self.loading_earlier = false;
        self.paged_at = Some(std::time::Instant::now());
        self.earlier_exhausted = exhausted;
        let have: HashSet<String> = self.items.iter().map(|i| i.id.clone()).collect();
        let mut older: Vec<TimelineItem> = older
            .into_iter()
            .filter(|i| !have.contains(&i.id))
            .collect();
        for item in &older {
            self.ingest(item);
        }
        if let Some(id) = self
            .row_keys
            .first()
            .and_then(|key| key.strip_prefix("grp-"))
        {
            self.anchors.insert(id.to_string());
        }
        older.append(&mut self.items);
        self.items = older;
        self.regroup();
    }

    /// Parse the item's change (a diff part, an edit's files) once, for drawing.
    fn ingest(&mut self, item: &TimelineItem) {
        match parts::files::diff_source(item) {
            None => {
                self.diffs.remove(&item.id);
            }
            Some((source, build)) => {
                if self.diffs.get(&item.id).is_none_or(|d| d.source != source) {
                    self.diffs.insert(
                        item.id.clone(),
                        LazyDiff {
                            source,
                            build: RefCell::new(Some(build)),
                            files: OnceCell::new(),
                        },
                    );
                }
            }
        }
    }

    /// Whether card `id` is open, given whether it opens by default.
    pub fn is_open(&self, id: &str, default: bool) -> bool {
        default != self.flipped.contains(id)
    }

    pub fn flip(&mut self, id: &str) {
        if !self.flipped.remove(id) {
            self.flipped.insert(id.to_string());
        }
    }
}

/// Split a linked path from a trailing position (`:line`, `:line:column`,
/// `#L123`, or `#L123-L145`). A path with no position returns `(path, None)`.
pub(super) fn split_position(path: &str) -> (&str, Option<usize>) {
    if let Some((file, anchor)) = path.rsplit_once('#') {
        if let Some(rest) = anchor.strip_prefix('L') {
            if !file.is_empty() {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                let line = digits.parse::<usize>().ok().filter(|&n| n > 0);
                return (file, line);
            }
        }
    }
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut rest = path;
    let mut nums: Vec<usize> = Vec::with_capacity(2);
    for _ in 0..2 {
        match rest.rsplit_once(':') {
            Some((file, part)) if digits(part) && !file.is_empty() => {
                if let Ok(n) = part.parse::<usize>() {
                    nums.push(n);
                }
                rest = file;
            }
            _ => break,
        }
    }
    // `nums` is collected right-to-left: `:line` -> `[line]`, `:line:col` -> `[col, line]`.
    let line = nums.last().copied().filter(|&n| n > 0);
    (rest, line)
}

/// A linked path without a trailing position: `:line`, `:line:column` or
/// `#L…`. A path that has none is returned unchanged.
pub(super) fn without_position(path: &str) -> &str {
    split_position(path).0
}

/// A folded group's key, from the item that names it.
fn group_key(first: &TimelineItem) -> String {
    format!("grp-{}", first.id)
}

impl UiState {
    /// Drop the timelines no longer on screen.
    pub(super) fn retain_timelines(&mut self) {
        let selected = self.selected.clone();
        let mut keep: Vec<String> = self.tiles.iter().filter_map(|t| t.asid.clone()).collect();
        keep.extend(self.detail_asids());
        self.timelines.retain(|asid, _| {
            selected.as_deref() == Some(asid.as_str())
                || keep.contains(asid)
                || self.orchestration.is_tracked(asid)
        });
    }

    /// Open a file a timeline card or message names (a presented file, a
    /// glob or grep hit, a link) on the computer it is on
    /// ([`UiState::open_timeline_file_on`] without a known origin).
    pub fn open_timeline_file(&mut self, path: &str) {
        self.open_timeline_file_on(path, None);
    }

    /// `path` on this computer, if it is here. Relative paths are the
    /// selected session's; `~/` is home; a trailing position (`notes.md:64`,
    /// `lib.rs:12:5`, `a.rs#L20`) is dropped when the path with it is not a
    /// file.
    pub(super) fn local_timeline_path(&self, path: &str) -> Option<std::path::PathBuf> {
        let resolved = if let Some(rest) = path.strip_prefix("~/") {
            dirs::home_dir().map(|h| h.join(rest))
        } else if std::path::Path::new(path).is_absolute() {
            Some(std::path::PathBuf::from(path))
        } else {
            self.current()
                .and_then(|i| i.directory.as_deref())
                .map(|d| std::path::Path::new(d).join(path))
        }?;
        if resolved.exists() {
            return Some(resolved);
        }
        let bare = std::path::PathBuf::from(without_position(resolved.to_str()?));
        bare.exists().then_some(bare)
    }

    pub fn session_busy(&self, asid: &str) -> bool {
        self.session_by_id(asid).is_some_and(|s| {
            matches!(
                s.status,
                AgentSessionStatus::Busy | AgentSessionStatus::Retry
            )
        })
    }
}

/// A split tile's timeline (the tiles call this). The rows come from the
/// session's own [`SessionTimeline`], whatever the tile hands in.
#[allow(dead_code)] // kept for callers that hand in their own rows
pub fn view_items(
    s: &UiState,
    k: &Kit,
    asid: Option<&str>,
    _items: &[TimelineItem],
    _earlier_exhausted: bool,
    _busy: bool,
) -> El {
    match asid {
        Some(asid) => session_view(s, k, asid),
        None => empty(s, k, "feed"),
    }
}

/// The selected session's timeline.
pub fn view(s: &UiState, k: &Kit) -> El {
    match s.selected.clone() {
        Some(asid) => session_view(s, k, &asid),
        None => empty(s, k, "feed"),
    }
}

fn empty(s: &UiState, k: &Kit, key: &str) -> El {
    let language = s.cfg.general.language;
    col()
        .key(key.to_string())
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .child(
            text(if s.selected.is_some() {
                tr_ref(language, "No messages yet.")
            } else {
                tr_ref(language, "Select a session or start a new one.")
            })
            .key("empty-feed")
            .font(k.ty.ui)
            .color(k.c.text_muted),
        )
}

/// What row `i` of a session's list is.
enum Row<'a> {
    Top,
    Item(&'a TimelineItem),
    /// A run of activity: its key and `start..end`.
    Group(&'a str, usize, usize),
    /// A prompt just sent, before its own row arrives (`echo.rs`).
    Echo(&'a super::echo::Echo),
}

fn row_at<'a>(s: &'a UiState, asid: &str, i: usize) -> Option<Row<'a>> {
    let tl = s.timelines.get(asid)?;
    if i == 0 {
        return Some(Row::Top);
    }
    match tl.blocks.get(i - 1) {
        Some(Block::Item(at)) => tl.items.get(*at).map(Row::Item),
        Some(Block::Group { start, end }) => {
            tl.block_key(i - 1).map(|key| Row::Group(key, *start, *end))
        }
        None => s
            .timeline_echoes(asid)
            .nth(i - 1 - tl.blocks.len())
            .map(Row::Echo),
    }
}

fn row_count(s: &UiState, asid: &str) -> usize {
    let n = s.timelines.get(asid).map_or(0, |t| t.blocks.len());
    1 + n + s.timeline_echoes(asid).count()
}

/// One session's timeline: a virtualised list that only builds the rows
/// near the viewport, follows the bottom while the agent writes, keeps the
/// reader's row when older history lands above it, and pages that history
/// in as the reader nears the top.
pub fn session_view(s: &UiState, k: &Kit, asid: &str) -> El {
    let key = format!("feed-{asid}");
    let Some(tl) = s.timelines.get(asid) else {
        // Opened, its history not read yet.
        let language = s.cfg.general.language;
        if let Some(message) = s.session_open_errors.get(asid) {
            let retry_asid = asid.to_string();
            return col().key(key).w_full().grow(1.0).min_h(0.0).center().child(
                col()
                    .max_w(420.0)
                    .gap(12.0)
                    .items_center()
                    .child(
                        text(
                            super::i18n::lookup(language, message)
                                .unwrap_or(message)
                                .to_string(),
                        )
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .wrap()
                        .align(rune::Align::Center),
                    )
                    .child(
                        Button::new(tr_ref(language, "Retry"))
                            .control_size(ControlSize::Small)
                            .variant(ButtonVariant::Neutral)
                            .on_press(move |s: &mut UiState| {
                                s.retry_open_session(&retry_asid);
                            })
                            .build(k),
                    ),
            );
        }
        return col().key(key).w_full().grow(1.0).min_h(0.0).center().child(
            row()
                .gap(8.0)
                .center_y()
                .child(crate::ui::art::ActivityMark::Standalone.build(k))
                .child(
                    text(tr_ref(language, "Opening the session…"))
                        .font(k.ty.ui)
                        .color(k.c.text_muted),
                ),
        );
    };
    if tl.items.is_empty() && tl.earlier_exhausted && s.echoes_of(asid).is_empty() {
        return empty(s, k, &key);
    }
    let count = row_count(s, asid);
    let (key_asid, build_asid, edge_asid) = (asid.to_string(), asid.to_string(), asid.to_string());
    let kit = k.clone();
    let narrow = super::Fit::of(&format!("feed-{asid}")) == super::Fit::Tight;
    let rows = col()
        .key(format!("rows-{asid}"))
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            ROW_ESTIMATE,
            move |s: &UiState, i| -> Cow<'_, str> {
                match row_at(s, &key_asid, i) {
                    Some(Row::Item(item)) => Cow::Borrowed(item.id.as_str()),
                    Some(Row::Group(key, ..)) => Cow::Borrowed(key),
                    Some(Row::Top) => Cow::Borrowed("tl-top"),
                    Some(Row::Echo(echo)) => Cow::Owned(format!("echo-{}", echo.token)),
                    None => Cow::Borrowed("tl-empty"),
                }
            },
            move |s: &UiState, i| {
                let mut cx = Tcx::new(s, &kit, &build_asid);
                cx.narrow = narrow;
                let mut tail = false;
                let row = row_at(s, &build_asid, i);
                let lit =
                    cx.tl()
                        .and_then(|t| t.flash.as_ref())
                        .is_some_and(|(key, _)| match &row {
                            Some(Row::Item(item)) => &item.id == key,
                            Some(Row::Group(group, ..)) => *group == key,
                            _ => false,
                        });
                let body = match row {
                    Some(Row::Top) => top_row(&cx),
                    Some(Row::Item(item)) => {
                        // The answer being written: Rune eases its growth.
                        tail = s.session_busy(&build_asid)
                            && matches!(item.part, AgentPart::Text { .. })
                            && cx.tl().and_then(|t| t.items.last()).map(|l| &l.id)
                                == Some(&item.id);
                        item_row(&cx, item)
                    }
                    Some(Row::Group(key, start, end)) => {
                        match parts::group::lone(&cx, start, end) {
                            // One call between two messages: its own plain row.
                            Some(item) => item_row(&cx, item),
                            None => parts::group::view(&cx, key, start, end),
                        }
                    }
                    Some(Row::Echo(echo)) => super::echo::view(&cx, echo),
                    None => el().key("tl-empty"),
                };
                // Rows space themselves with padding: virtual rows take no gaps.
                let full_width = s.has_multiple_visible_tiles();
                let mut column = col().key("tl-column").w_full();
                if !full_width {
                    column = column.max_w(FEED_MAX_W);
                }
                if lit {
                    column = column.child(super::search::flash(s, &kit));
                }
                col()
                    .w_full()
                    .items_center()
                    .px(if full_width {
                        MULTI_TILE_FEED_PAD_X
                    } else {
                        16.0
                    })
                    .py(3.0)
                    .streaming(tail)
                    .child(column.child(body.w_full()))
            },
        )
        .virtual_rows_version((
            tl.rev,
            s.echo_rev,
            s.session_busy(asid),
            s.has_multiple_visible_tiles(),
        ))
        .on_visible_rows(move |s: &mut UiState, range: std::ops::Range<usize>| {
            // Near the top with more history upstream: ask for the next page.
            if range.start > 2 {
                return false;
            }
            let Some(tl) = s.timelines.get_mut(&edge_asid) else {
                return false;
            };
            if tl.earlier_exhausted || tl.loading_earlier || tl.items.is_empty() {
                return false;
            }
            // Only throttle rapid fling-paging once the feed already holds enough
            // visible blocks to scroll; if tool-call folding compressed an entire
            // initial batch into a couple of rows, keep paging until the viewport fills.
            if tl.blocks.len() >= 8 && tl.paged_at.is_some_and(|at| at.elapsed() < PAGE_PAUSE) {
                return false;
            }
            tl.loading_earlier = true;
            s.send(Command::LoadEarlier(AgentSessionId(edge_asid.clone())));
            true
        });
    let bottom_asid = asid.to_string();
    let feed_asid = asid.to_string();
    let feed = col()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(rows)
        .scroll(ScrollSpec { stick_bottom: true })
        .on_at_bottom(move |s: &mut UiState, at| {
            if let Some(tl) = s.timelines.get_mut(&bottom_asid) {
                tl.at_bottom(at);
            }
        })
        .on_secondary_press(move |s: &mut UiState, press, tx: &mut rune::Tx| {
            if s.row_menu.is_none() {
                s.row_menu = Some(crate::ui::RowMenu::at(&feed_asid, "", press, tx));
            }
        })
        .scroll_bar(k);
    let mut stage = col()
        .key(format!("feed-stage-{asid}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(feed);
    if tl.away {
        stage = stage.child(latest_pill(s, k, asid, tl.unseen));
    }
    if s.timeline_search.active && s.selected.as_deref() == Some(asid) {
        stage = stage.child(timeline_search_bar(s, k, asid));
    }
    stage
}

/// "↓ Latest" (or "↓ 3 new") over the timeline's bottom-right corner while
/// the reader is scrolled up: a press glides back down and follows again.
fn latest_pill(s: &UiState, k: &Kit, asid: &str, unseen: usize) -> El {
    let language = s.cfg.general.language;
    let words = if unseen == 0 {
        tr_ref(language, "Latest").to_string()
    } else {
        super::copy::tr(language, &format!("{unseen} new"))
    };
    let tip = super::keymap::tip(
        &super::keymap::entry(super::keymap::Action::JumpLatest).what(language),
        super::keymap::Action::JumpLatest,
    );
    let fresh = unseen > 0;
    let (ink, fill) = if fresh {
        (k.c.text_accent, k.c.bg_accent.alpha(0.16))
    } else {
        (k.c.text_muted, k.c.layer_02)
    };
    let target = asid.to_string();
    let mut pill = row()
        .key(format!("latest-{asid}"))
        .h(28.0)
        .px(12.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.lg)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted)
        .child(
            row()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .radius(k.radius.lg)
                .fill(fill)
                .a11y_hidden(),
        )
        .child(rune::icon(&super::icons::MOVE_DOWN, 13.0).color(ink))
        .child(text(words.clone()).font(k.ty.small_medium).color(ink))
        .hover(k.c.hover)
        .role("button")
        .label(words)
        .help(tip)
        .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| s.jump_to_latest(&target, tx));
    for shadow in k.shadow_layers(&k.elevation.overlay) {
        pill = pill.box_shadow(shadow);
    }
    let pill = if s.cfg.appearance.reduced_motion {
        pill.transition(rune::Transition::opacity())
    } else {
        pill.transition(
            rune::Transition::opacity()
                .combined(rune::Transition::offset(0.0, 8.0))
                .combined(rune::Transition::scale(0.94)),
        )
        .motion(rune::Spring::new(0.3, 0.2))
    };
    // On the reading column's right edge, wherever the column sits.
    let full_width = s.has_multiple_visible_tiles();
    let mut inner = row().w_full().justify_end().child(pill);
    if !full_width {
        inner = inner.max_w(FEED_MAX_W);
    }
    row()
        .key(format!("latest-band-{asid}"))
        .pin(Some(0.0), None, Some(0.0), Some(12.0))
        .justify_center()
        .px(if full_width {
            MULTI_TILE_FEED_PAD_X
        } else {
            16.0
        })
        .child(inner)
}

/// Floating in-session search bar pinned at the top of the timeline feed.
fn timeline_search_bar(s: &UiState, k: &Kit, asid: &str) -> El {
    let language = s.cfg.general.language;
    let match_count = format!(
        "{}/{}",
        if s.timeline_search.matches.is_empty() {
            0
        } else {
            s.timeline_search.active_index + 1
        },
        s.timeline_search.matches.len(),
    );
    let field = TextInput::new(&s.timeline_search.query)
        .placeholder(super::copy::t_ref(language, "Find in timeline…"))
        .leading_icon(&glyphs::SEARCH)
        .leading_icon_size(14.0)
        .width(Some(160.0))
        .plain()
        .on_edit(|s: &mut UiState| &mut s.timeline_search.query)
        .on_change(|s: &mut UiState, tx: &mut rune::Tx| {
            if let Some(asid) = s.selected.clone() {
                s.update_timeline_search_matches(&asid);
                s.timeline_search_jump_to_current(tx);
            }
        })
        .on_key(|s: &mut UiState, ev: &rune::KeyEvent, tx: &mut rune::Tx| {
            if ev.key == rune::Key::Enter {
                if ev.mods.shift {
                    s.timeline_search_prev(tx);
                } else {
                    s.timeline_search_next(tx);
                }
                return true;
            }
            if ev.key == rune::Key::Escape {
                s.close_timeline_search();
                return true;
            }
            false
        })
        .build(k)
        .key("timeline-search-input");

    let counter = text(match_count).font(k.ty.small).color(k.c.text_faint);

    let prev_btn = super::art::direction_button(
        s,
        k,
        super::copy::t_ref(language, "Previous match"),
        -std::f32::consts::FRAC_PI_2,
    )
    .variant(rune_kit::ButtonVariant::GhostMuted)
    .control_size(ControlSize::Small)
    .on_press_tx(|s: &mut UiState, tx: &mut rune::Tx| s.timeline_search_prev(tx))
    .build(k)
    .key("timeline-search-prev");

    let next_btn = super::art::direction_button(
        s,
        k,
        super::copy::t_ref(language, "Next match"),
        std::f32::consts::FRAC_PI_2,
    )
    .variant(rune_kit::ButtonVariant::GhostMuted)
    .control_size(ControlSize::Small)
    .on_press_tx(|s: &mut UiState, tx: &mut rune::Tx| s.timeline_search_next(tx))
    .build(k)
    .key("timeline-search-next");

    let close_btn = IconButton::new(&glyphs::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label(super::copy::t_ref(language, "Close search"))
        .on_press(|s: &mut UiState| s.close_timeline_search())
        .build(k)
        .key("timeline-search-close");

    let mut bar = row()
        .key("timeline-search-bar")
        .gap(6.0)
        .center_y()
        .px(10.0)
        .py(4.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(field)
        .child(counter)
        .child(prev_btn)
        .child(next_btn)
        .child(close_btn);

    for shadow in k.shadow_layers(&k.elevation.overlay) {
        bar = bar.box_shadow(shadow);
    }

    let full_width = s.has_multiple_visible_tiles();
    let mut inner = row().w_full().justify_end().child(bar);
    if !full_width {
        inner = inner.max_w(FEED_MAX_W);
    }
    row()
        .key(format!("search-band-{asid}"))
        .pin(Some(0.0), Some(12.0), Some(0.0), None)
        .justify_center()
        .px(if full_width {
            MULTI_TILE_FEED_PAD_X
        } else {
            16.0
        })
        .child(inner)
}

impl UiState {
    /// Glide `asid`'s timeline to its bottom; it follows the end again once
    /// there (reduce motion jumps).
    pub fn jump_to_latest(&mut self, asid: &str, tx: &mut rune::Tx) {
        tx.scroll_to_bottom(format!("feed-{asid}"));
    }
}

/// Row 0: the start of the conversation, or older history arriving.
fn top_row(cx: &Tcx) -> El {
    let tl = cx.tl();
    let exhausted = tl.is_none_or(|t| t.earlier_exhausted);
    if exhausted {
        return col().key("tl-top").h(8.0);
    }
    let loading = tl.is_some_and(|t| t.loading_earlier);
    let mut line = row().key("tl-top").gap(8.0).center().py(6.0);
    if loading {
        line = line
            .child(
                crate::ui::art::ActivityMark::Inline
                    .build(cx.k)
                    .key("top-spin"),
            )
            .child(
                text(cx.t("Loading earlier messages…"))
                    .font(cx.k.ty.small)
                    .color(cx.k.c.text_faint),
            );
    } else {
        let asid = cx.asid.to_string();
        line = line.child(
            Button::new(cx.t("Load earlier messages"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    if let Some(tl) = s.timelines.get_mut(&asid) {
                        tl.loading_earlier = true;
                    }
                    s.send(Command::LoadEarlier(AgentSessionId(asid.clone())));
                })
                .build(cx.k)
                .key("load-earlier"),
        );
    }
    line
}

/// Copy message text and fork from here: small icon buttons on a raised chip,
/// shown while the pointer is on the message. No hover tooltip popovers.
fn message_actions(cx: &Tcx, it: &TimelineItem) -> El {
    let k = cx.k;
    let asid = AgentSessionId(cx.asid.to_string());
    let fork_id = it.message_id.clone();
    let text = match &it.part {
        AgentPart::Text { text } => {
            if it.role == TimelineRole::User {
                muqun_gateway::agents::ports::agent::prompt_display_body(text).to_string()
            } else {
                text.clone()
            }
        }
        _ => return el(),
    };
    if text.is_empty() {
        return el();
    }
    let copied_label = cx.t("Copied to clipboard");
    let copy_id = it.id.clone();
    let chip = row()
        .key(format!("actions-{}", it.id))
        .gap(2.0)
        .padding(2.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_base)
        .group_opacity(0.0, 1.0)
        .child(
            IconButton::new(&rune_kit::glyphs::COPY)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label(cx.t("Copy"))
                .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| {
                    tx.copy(text.clone());
                    s.status = copied_label.to_string();
                })
                .build(k)
                .key(format!("copy-{}", copy_id)),
        )
        .children(
            (!fork_id.is_empty() && cx.s.can_fork_from_message(cx.asid)).then(|| {
                IconButton::new(&super::icons::FORK)
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .label(cx.t("Fork from here"))
                    .on_press(move |s: &mut UiState| {
                        if s.can_fork_from_message(&asid.0) {
                            s.send(Command::ForkSession {
                                asid: asid.clone(),
                                message_id: Some(fork_id.clone()),
                            });
                        }
                    })
                    .build(k)
                    .key(format!("fork-{}", it.id))
            }),
        );
    k.elevate(chip, &k.elevation.floating)
}

fn item_row(cx: &Tcx, it: &TimelineItem) -> El {
    let cx = &Tcx {
        item_id: Some(&it.id),
        ..*cx
    };
    let is_text = matches!(it.part, AgentPart::Text { .. });
    let user_text = it.role == TimelineRole::User && is_text;
    let mut wrap = col().key(format!("item-{}", it.id)).w_full().gap(4.0);
    if user_text {
        // The owner's words: a quiet bubble on the trailing side, any
        // pasted pictures above it, a little air before the answer.
        let (body, gallery) = parts::message::text_parts(cx, it);
        wrap = wrap.pt(10.0).pb(4.0);
        if let Some(g) = gallery {
            wrap = wrap.child(g.justify_end().key("user-imgs"));
        }
        if !body.is_empty() {
            let mut bubble = col()
                .key("user")
                .min_w(0.0)
                .shrink()
                .px(14.0)
                .py(8.0)
                .radius(cx.k.radius.lg)
                .fill(cx.k.c.layer_02)
                .child(parts::message::rich_text(cx, &it.id, &body));
            if !cx.s.has_multiple_visible_tiles() {
                bubble = bubble.max_w(620.0);
            }
            // The actions sit beside the bubble, where they cover none of it.
            wrap = wrap.hover_group().child(
                row()
                    .key("user-line")
                    .w_full()
                    .justify_end()
                    .items_start()
                    .gap(6.0)
                    .child(message_actions(cx, it))
                    .child(bubble),
            );
        }
    } else {
        if is_text {
            wrap = wrap.py(4.0);
        }
        wrap = wrap.child(parts::part(cx, it));
    }
    if is_text && it.role == TimelineRole::Assistant {
        let actions = message_actions(cx, it).pin(None, Some(0.0), Some(0.0), None);
        wrap = wrap.hover_group().child(actions);
    }
    let asid = cx.asid.to_string();
    let item_id = it.id.clone();
    wrap.on_secondary_press(move |s: &mut UiState, press, tx: &mut rune::Tx| {
        s.row_menu = Some(crate::ui::RowMenu::at(&asid, &item_id, press, tx));
    })
}

/// The right-hand detail pane, while a row is open in it.
pub fn detail_pane(s: &UiState, k: &Kit) -> Option<El> {
    parts::pane::view(s, k)
}

/// The session header's context meter (how full the model's context is);
/// a click opens the context and account-limits sheet. `None` when the
/// session reports no usage.
pub fn context_meter(s: &UiState, k: &Kit, asid: &str) -> Option<El> {
    parts::context::meter(s, k, asid)
}

/// Toolbar for the changes review workspace: back to chat, stats, mode toggles, wrap, and refresh.
fn changes_toolbar(s: &UiState, k: &Kit, asid: &str) -> El {
    let language = s.cfg.general.language;
    let mode = s
        .diff
        .as_ref()
        .map(|d| d.mode())
        .unwrap_or(DiffMode::Unified);
    let wrap = s.diff.as_ref().map(|d| d.wrap()).unwrap_or(false);
    let files_count = s
        .diff
        .as_ref()
        .map(|d| d.files().len())
        .unwrap_or(s.diff_stat.files);
    let added = s
        .diff
        .as_ref()
        .map(|d| d.files().iter().map(|f| f.additions()).sum::<usize>())
        .unwrap_or(s.diff_stat.added);
    let removed = s
        .diff
        .as_ref()
        .map(|d| d.files().iter().map(|f| f.deletions()).sum::<usize>())
        .unwrap_or(s.diff_stat.removed);

    let back_btn = Button::new(tr_ref(language, "← Chat"))
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(|s: &mut UiState| s.show_diff = false)
        .build(k)
        .key("back-to-chat");

    let title = text(tr_ref(language, "Working Tree Changes"))
        .font(k.ty.ui_medium)
        .color(k.c.text_base)
        .single_line();

    let stats_badge = Badge::new(format!(
        "{} {}  +{} −{}",
        files_count,
        tr_ref(language, "files"),
        added,
        removed
    ))
    .variant(BadgeVariant::Subtle)
    .build(k)
    .key("changes-stats");

    let row_top = row()
        .key("tb-top")
        .w_full()
        .center_y()
        .gap(8.0)
        .child(back_btn)
        .child(title)
        .child(col().grow(1.0))
        .child(stats_badge);

    let unified_active = mode == DiffMode::Unified;
    let unified_btn = Button::new(tr_ref(language, "Unified"))
        .variant(if unified_active {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Ghost
        })
        .control_size(ControlSize::Small)
        .on_press(|s: &mut UiState| {
            if let Some(d) = &mut s.diff {
                d.set_mode(DiffMode::Unified);
            }
        })
        .build(k)
        .key("btn-unified");

    let split_btn = Button::new(tr_ref(language, "Split"))
        .variant(if !unified_active {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Ghost
        })
        .control_size(ControlSize::Small)
        .on_press(|s: &mut UiState| {
            if let Some(d) = &mut s.diff {
                d.set_mode(DiffMode::Split);
            }
        })
        .build(k)
        .key("btn-split");

    let wrap_btn = Button::new(tr_ref(language, "Wrap"))
        .variant(if wrap {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Ghost
        })
        .control_size(ControlSize::Small)
        .on_press(|s: &mut UiState| {
            if let Some(d) = &mut s.diff {
                d.set_wrap(!d.wrap());
            }
        })
        .build(k)
        .key("btn-wrap");

    let asid_str = asid.to_string();
    let refresh_btn = Button::new(tr_ref(language, "Refresh"))
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut UiState| {
            if !asid_str.is_empty() {
                s.send(Command::RefreshDiff(AgentSessionId(asid_str.clone())));
            }
        })
        .build(k)
        .key("btn-refresh");

    let commit_btn = Button::new(tr_ref(language, "Commit with agent"))
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut UiState| {
            let msg = if language == crate::config::Language::En {
                "Commit the working tree changes with a descriptive conventional commit message"
            } else {
                "Please write a proper commit message for workspace changes"
            };
            s.draft = rune::TextEdit::new(msg);
            s.draft.focused = true;
            s.show_diff = false;
        })
        .build(k)
        .key("btn-commit-agent");

    let row_bottom = row()
        .key("tb-bottom")
        .w_full()
        .center_y()
        .gap(6.0)
        .child(unified_btn)
        .child(split_btn)
        .child(wrap_btn)
        .child(col().grow(1.0))
        .child(commit_btn)
        .child(refresh_btn);

    col()
        .key("changes-toolbar")
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(6.0)
        .fill(k.c.layer_01)
        .child(row_top)
        .child(row_bottom)
}

/// Horizontal selector pills for changed files when reviewing a multi-file diff.
fn changes_file_strip(s: &UiState, k: &Kit, files: &[FileDiff]) -> El {
    let mut strip = row()
        .key("file-strip")
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(6.0)
        .center_y()
        .fill(k.alpha(k.c.layer_02, 0.45));

    for (fi, file) in files.iter().enumerate() {
        let is_active = s.diff_active_file == fi;
        let path = file.path().to_string();
        let name = match path.rfind('/') {
            Some(idx) => &path[idx + 1..],
            None => path.as_str(),
        };

        let status_color = match file.status {
            FileStatus::Added => k.c.success.fg,
            FileStatus::Deleted => k.c.danger.fg,
            _ => k.c.info.fg,
        };
        let status_letter = match file.status {
            FileStatus::Added => "A",
            FileStatus::Deleted => "D",
            _ => "M",
        };

        let mut pill = row()
            .gap(6.0)
            .px(8.0)
            .py(4.0)
            .center_y()
            .radius(k.radius.sm)
            .child(
                text(status_letter)
                    .font(k.ty.small_medium)
                    .color(status_color),
            )
            .child(
                text(name.to_string())
                    .font(if is_active {
                        k.ty.small_medium
                    } else {
                        k.ty.small
                    })
                    .color(if is_active {
                        k.c.text_base
                    } else {
                        k.c.text_muted
                    })
                    .single_line(),
            )
            .child(
                text(format!("+{} −{}", file.additions(), file.deletions()))
                    .font(k.ty.small)
                    .color(k.c.text_faint),
            );

        if is_active {
            pill = pill
                .fill(k.c.surface_raised_base)
                .border(1.0, k.c.border_strong);
        } else {
            pill = pill
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .hover(k.c.surface_raised_hover);
        }

        let idx = fi;
        let interactive_pill = k
            .interactive(pill)
            .cursor(Cursor::Pointer)
            .role("button")
            .label(path.clone())
            .key(format!("f-pill-{fi}"))
            .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| {
                s.diff_active_file = idx;
                if let Some(diff) = &mut s.diff {
                    diff.scroll_to_file(idx, tx);
                }
            });

        strip = strip.child(interactive_pill);
    }

    col()
        .key("file-strip-container")
        .w_full()
        .child(
            strip
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
        .child(col().h(1.0).w_full().fill(k.c.border_weak))
}

/// Action buttons in each file's header within the DiffView.
fn diff_file_actions(s: &UiState, k: &Kit, file_idx: usize) -> El {
    let Some(file) = s.diff.as_ref().and_then(|d| d.files().get(file_idx)) else {
        return row();
    };
    let path = file.path().to_string();
    let copy_path = path.clone();

    let copy_btn = k
        .interactive(
            row()
                .size(22.0, 22.0)
                .center()
                .radius(k.radius.sm)
                .hover(k.c.surface_raised_hover)
                .child(
                    icon(&rune_kit::glyphs::COPY, 12.0)
                        .color(k.c.icon_faint)
                        .a11y_hidden(),
                ),
        )
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Copy path".to_string())
        .on_press_tx(move |_: &mut UiState, tx: &mut rune::Tx| tx.copy(copy_path.clone()))
        .key(format!("hdr-copy-{file_idx}"));

    let open_path = path.clone();
    let open_btn = k
        .interactive(
            row()
                .size(22.0, 22.0)
                .center()
                .radius(k.radius.sm)
                .hover(k.c.surface_raised_hover)
                .child(
                    icon(&parts::glyphs::OPEN, 12.0)
                        .color(k.c.icon_faint)
                        .a11y_hidden(),
                ),
        )
        .cursor(Cursor::Pointer)
        .role("button")
        .label("Open file".to_string())
        .on_press(move |s: &mut UiState| s.open_timeline_file(&open_path))
        .key(format!("hdr-open-{file_idx}"));

    row()
        .key(format!("hdr-actions-{file_idx}"))
        .gap(4.0)
        .center_y()
        .child(copy_btn)
        .child(open_btn)
}

fn empty_changes_placeholder(k: &Kit, language: crate::config::Language) -> El {
    col()
        .key("empty-changes")
        .w_full()
        .grow(1.0)
        .center()
        .gap(12.0)
        .py(64.0)
        .child(
            icon(&parts::glyphs::DIFF, 36.0)
                .color(k.c.icon_faint)
                .a11y_hidden(),
        )
        .child(
            text(tr_ref(language, "No working tree changes"))
                .font(k.ty.ui_medium)
                .color(k.c.text_muted),
        )
        .child(
            text(tr_ref(
                language,
                "Changes made by the agent will appear here for review.",
            ))
            .font(k.ty.small)
            .color(k.c.text_faint),
        )
}

fn changes_file_list(s: &UiState, k: &Kit, language: crate::config::Language, asid: &str) -> El {
    let mut list = col()
        .key("changes-list")
        .gap(6.0)
        .w_full()
        .px(24.0)
        .py(24.0);
    list = list.child(muted(
        k,
        match language {
            crate::config::Language::En => format!(
                "{} changed file(s); the agent gave no patch.",
                s.diff_stat.files
            ),
            _ => super::copy::tr(language, ""),
        },
    ));
    for f in &s.diff_stat.paths {
        let (asid_c, path) = (asid.to_string(), f.path.clone());
        list = list.child(
            row()
                .key(format!("chg-{}", f.path))
                .gap(8.0)
                .center_y()
                .child(
                    Button::new(f.path.clone())
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            if !asid_c.is_empty() {
                                s.send(Command::OpenDiff {
                                    asid: AgentSessionId(asid_c.clone()),
                                    file: Some(path.clone()),
                                });
                            }
                        })
                        .build(k)
                        .key(format!("chg-open-{}", f.path))
                        .grow(1.0),
                )
                .child(
                    Badge::new(format!("+{} −{}", f.added, f.removed))
                        .variant(BadgeVariant::Subtle)
                        .build(k),
                ),
        );
    }
    list.scroll(ScrollSpec {
        stick_bottom: false,
    })
    .grow(1.0)
    .min_h(0.0)
    .scroll_bar(k)
}

/// The session's working-tree changes, full height with review workspace.
pub fn changes(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let asid = s.selected.clone().unwrap_or_default();
    let toolbar = changes_toolbar(s, k, &asid);

    let content = if let Some(diff) = &s.diff {
        let files = diff.files();
        if files.is_empty() {
            empty_changes_placeholder(k, language)
        } else {
            let mut view_col = col().key("diff-body").w_full().grow(1.0).min_h(0.0);
            if files.len() > 1 {
                view_col = view_col.child(changes_file_strip(s, k, files));
            }
            let kit = k.clone();
            view_col = view_col.child(
                DiffView::new(
                    |s: &UiState| s.diff.as_ref().unwrap_or_else(|| empty_diff()),
                    |s: &mut UiState| s.diff.get_or_insert_with(DiffState::default),
                )
                .key("changes-diff")
                .on_visible_file(|s: &mut UiState, file_idx| {
                    s.diff_active_file = file_idx;
                })
                .on_comment(|s: &mut UiState, lines, _tx| {
                    if let Some(file) = s.diff.as_ref().and_then(|d| d.files().get(lines.file)) {
                        let path = file.path();
                        let target = if lines.start.line == lines.end.line {
                            format!("Regarding `{}` line {}: ", path, lines.start.line)
                        } else {
                            format!(
                                "Regarding `{}` lines {}-{}: ",
                                path, lines.start.line, lines.end.line
                            )
                        };
                        s.draft = rune::TextEdit::new(target);
                        s.draft.focused = true;
                        s.show_diff = false;
                    }
                })
                .header_actions(move |s: &UiState, file_idx| diff_file_actions(s, &kit, file_idx))
                .build(s, k),
            );
            view_col
        }
    } else if s.diff_stat.files > 0 {
        changes_file_list(s, k, language, &asid)
    } else {
        empty_changes_placeholder(k, language)
    };

    col()
        .key("changes-workspace")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(toolbar)
        .child(col().h(1.0).w_full().fill(k.c.border_weak))
        .child(content)
}

#[cfg(test)]
mod tests {
    /// A real bug: a link written as `…/sandbox.md:64` answered "File not
    /// found" because the position was taken as part of the file name.
    #[test]
    fn a_linked_path_opens_without_its_line_position() {
        use super::{split_position, without_position};
        assert_eq!(
            without_position("/w/log/sandbox.md:64"),
            "/w/log/sandbox.md"
        );
        assert_eq!(without_position("/w/src/lib.rs:12:5"), "/w/src/lib.rs");
        assert_eq!(without_position("/w/src/lib.rs#L20-L24"), "/w/src/lib.rs");
        assert_eq!(without_position("/w/notes.md"), "/w/notes.md");
        assert_eq!(without_position("/w/a:b/notes.md"), "/w/a:b/notes.md");

        assert_eq!(
            split_position("/w/log/sandbox.md:64"),
            ("/w/log/sandbox.md", Some(64))
        );
        assert_eq!(
            split_position("/w/src/lib.rs:12:5"),
            ("/w/src/lib.rs", Some(12))
        );
        assert_eq!(
            split_position("/w/src/lib.rs#L20-L24"),
            ("/w/src/lib.rs", Some(20))
        );
        assert_eq!(
            split_position("/w/src/lib.rs#L9"),
            ("/w/src/lib.rs", Some(9))
        );
        assert_eq!(split_position("/w/notes.md"), ("/w/notes.md", None));
        assert_eq!(split_position("/w/a:b/notes.md"), ("/w/a:b/notes.md", None));
    }

    use super::*;
    use muqun_gateway::agents::TimelineRole;

    fn text_item(id: &str) -> TimelineItem {
        TimelineItem {
            id: id.into(),
            message_id: format!("m-{id}"),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text: id.into() },
            seq: 0,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    #[test]
    fn pages_and_live_rows_keep_one_ordered_list() {
        let mut tl = SessionTimeline::default();
        tl.replace(vec![text_item("c"), text_item("d")]);
        // A live update replaces in place; a new row appends.
        tl.upsert(vec![text_item("d"), text_item("e")]);
        // An older page goes above, without the rows already held.
        tl.loading_earlier = true;
        tl.prepend(vec![text_item("a"), text_item("b"), text_item("c")], false);
        let ids: Vec<&str> = tl.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d", "e"]);
        assert!(!tl.loading_earlier && !tl.earlier_exhausted);
        // A reader's choice survives a snapshot that still has the row.
        tl.flip("c");
        tl.replace(vec![text_item("c")]);
        assert!(tl.is_open("c", false));
    }

    fn call(id: &str, state: &str, output: &str) -> TimelineItem {
        serde_json::from_value(serde_json::json!({
            "id": id, "message_id": id, "role": "assistant", "seq": 0,
            "updated_ms": 0, "ordinal": 0,
            "part": { "type": "tool", "id": id, "name": "bash",
                "input": {"command": "cargo check"}, "output": output,
                "state": state, "status": state }
        }))
        .unwrap()
    }

    #[test]
    fn a_live_group_keeps_its_key_and_expansion_while_it_streams_and_seals_on_words() {
        let mut tl = SessionTimeline::default();
        tl.replace(vec![text_item("ask"), call("c1", "completed", "")]);
        // A second call arrives: the run's one row, under one key, grows.
        tl.upsert(vec![call("c2", "running", "")]);
        assert_eq!(
            tl.blocks,
            [Block::Item(0), Block::Group { start: 1, end: 3 }]
        );
        let key = tl.block_key(1).unwrap().to_string();
        tl.flip(&key);
        let rev = tl.rev;
        // Streamed output, then a failure: nothing about the rows changes,
        // but the folded line's counts follow the newest call.
        for (state, out) in [
            ("running", "checking"),
            ("running", "more"),
            ("failed", "boom"),
        ] {
            tl.upsert(vec![call("c2", state, out)]);
            assert_eq!(
                tl.blocks,
                [Block::Item(0), Block::Group { start: 1, end: 3 }]
            );
            assert_eq!(tl.rev, rev, "no row was added or re-keyed");
            assert_eq!(tl.block_key(1), Some(key.as_str()));
            assert!(tl.is_open(&key, false), "the reader's expansion holds");
        }
        let stats = tl.group_stats(&key, 1, 3);
        assert_eq!((stats.calls, stats.failed, stats.latest), (2, 1, Some(1)));
        // The agent's words seal the group; the next call starts another.
        tl.upsert(vec![text_item("found"), call("c3", "running", "")]);
        assert_eq!(
            tl.blocks,
            [
                Block::Item(0),
                Block::Group { start: 1, end: 3 },
                Block::Item(3),
                Block::Group { start: 4, end: 5 },
            ]
        );
        assert_eq!(tl.block_key(1), Some(key.as_str()));
        assert!(tl.is_open(&key, false));
        assert!(!tl.is_open(tl.block_key(3).unwrap(), false));
    }

    #[test]
    fn a_lone_call_the_reader_opened_stays_open_when_its_run_grows() {
        let mut tl = SessionTimeline::default();
        tl.replace(vec![text_item("ask"), call("c1", "completed", "out")]);
        tl.flip("c1");
        tl.upsert(vec![call("c2", "running", "")]);
        let key = tl.block_key(1).unwrap().to_string();
        assert!(tl.is_open(&key, false));
        assert!(tl.is_open("c1", false));
    }

    #[test]
    fn an_older_page_that_continues_the_top_group_keeps_its_key() {
        let mut tl = SessionTimeline::default();
        tl.replace(vec![
            call("c3", "completed", ""),
            call("c4", "completed", ""),
        ]);
        let key = tl.block_key(0).unwrap().to_string();
        tl.flip(&key);
        tl.selected = Some(key.clone());
        tl.prepend(
            vec![
                text_item("ask"),
                call("c1", "completed", ""),
                call("c2", "completed", ""),
            ],
            true,
        );
        assert_eq!(
            tl.blocks,
            [Block::Item(0), Block::Group { start: 1, end: 5 }]
        );
        assert_eq!(tl.block_key(1), Some(key.as_str()));
        assert!(tl.is_open(&key, false));
    }

    #[test]
    fn turning_grouping_off_shows_every_call_and_back_on_restores_the_groups() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let mut tl = SessionTimeline::default();
        tl.replace(vec![
            text_item("ask"),
            call("c1", "completed", ""),
            call("c2", "completed", ""),
            text_item("done"),
        ]);
        s.timelines.insert("a".into(), tl);
        s.edit(crate::config::ConfigEdit::FlatToolCalls(true));
        assert_eq!(s.timelines["a"].blocks, [0, 1, 2, 3].map(Block::Item));
        s.edit(crate::config::ConfigEdit::FlatToolCalls(false));
        assert_eq!(
            s.timelines["a"].blocks,
            [
                Block::Item(0),
                Block::Group { start: 1, end: 3 },
                Block::Item(3)
            ]
        );
    }

    #[test]
    fn the_failure_badge_on_a_folded_group_opens_it_at_the_failed_call() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let (_, scene) = crate::ui::scenes::scenes()
            .iter()
            .find(|(name, _)| *name == "tool-groups")
            .expect("the tool groups scene");
        scene(&mut s);
        let mut rt = rune::Runtime::new(
            s,
            crate::ui::view,
            (1280.0, 1000.0),
            rune::Env::new(true, 1.0),
        );
        let mut now = 0.0;
        let mut settle = |rt: &mut rune::Runtime<UiState>| {
            for _ in 0..30 {
                now += 1.0 / 60.0;
                rt.frame(now);
            }
        };
        settle(&mut rt);
        assert!(!rt.state.timelines["s1"].is_open("grp-g1-r1", false));
        assert!(
            rt.find("in-g1-8").is_none(),
            "folded: the failed call is out of view"
        );
        let [x, y, w, h] = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("failed"))
            .expect("the failure badge")
            .rect;
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        settle(&mut rt);
        let tl = &rt.state.timelines["s1"];
        assert!(tl.is_open("grp-g1-r1", false), "one press opens the group");
        assert_eq!(tl.selected.as_deref(), Some("g1-8"));
        assert!(rt.find("in-g1-8").is_some(), "the failed call is in view");
    }

    #[test]
    fn the_latest_pill_shows_off_the_bottom_counts_arrivals_and_jumps_back() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let (_, scene) = crate::ui::scenes::scenes()
            .iter()
            .find(|(name, _)| *name == "session")
            .expect("the session scene");
        scene(&mut s);
        let asid = s.selected.clone().expect("a session");
        let history: Vec<_> = (0..40).map(|i| text_item(&format!("h{i}"))).collect();
        s.timelines
            .get_mut(&asid)
            .expect("its rows")
            .upsert(history);
        let (feed, pill) = (format!("feed-{asid}"), format!("latest-{asid}"));
        let mut rt = rune::Runtime::new(
            s,
            crate::ui::view,
            (1100.0, 560.0),
            rune::Env::new(true, 1.0),
        );
        let mut now = 0.0;
        let mut settle = |rt: &mut rune::Runtime<UiState>| {
            for _ in 0..30 {
                now += 1.0 / 60.0;
                rt.frame(now);
            }
        };
        settle(&mut rt);
        assert!(rt.find(&pill).is_none(), "at the bottom: no pill");
        // A wheel turn up leaves the bottom.
        let (x, y) = rt.find(&feed).expect("the feed");
        rt.wheel(x, y, 600.0);
        settle(&mut rt);
        assert!(rt.state.timelines[&asid].away);
        assert!(rt.find(&pill).is_some(), "scrolled up: the pill");
        // Three messages arrive (a fourth row only updates one in place).
        let rows: Vec<_> = ["n1", "n2", "n3", "n1"]
            .iter()
            .map(|id| text_item(id))
            .collect();
        for row in rows {
            rt.state.timelines.get_mut(&asid).unwrap().upsert(vec![row]);
        }
        assert_eq!(rt.state.timelines[&asid].unseen, 3);
        // Reading on without reaching the end keeps them unseen.
        rt.wheel(x, y, 100.0);
        settle(&mut rt);
        assert_eq!(rt.state.timelines[&asid].unseen, 3);
        // The pill's jump glides down and follows again.
        let target = asid.clone();
        rt.update(move |s, tx| s.jump_to_latest(&target, tx));
        settle(&mut rt);
        let tl = &rt.state.timelines[&asid];
        assert!(!tl.away && tl.unseen == 0);
        assert!(rt.find(&pill).is_none());
    }

    #[test]
    fn live_rows_reach_the_focused_session_and_a_parked_tile() {
        use crate::model::inbox::Update;
        use muqun_gateway::agents::{AgentDomainEvent, AgentSessionId};
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        let info = |asid: &str| -> muqun_gateway::agents::AgentSessionInfo {
            serde_json::from_value(serde_json::json!({
                "asid": asid, "agent_id": "codex", "title": "", "status": "busy",
                "updated_ms": 1u64,
            }))
            .unwrap()
        };
        let snapshot = |asid: &str| {
            Update::Snapshot(Box::new(
                muqun_gateway::agents::ports::AgentSessionSnapshot {
                    info: info(asid),
                    timeline: vec![text_item(&format!("{asid}-1"))],
                    permissions: vec![],
                    forms: vec![],
                    inbox: vec![],
                    seq: 1,
                },
            ))
        };
        s.open_session("a");
        s.open_in_tile("b");
        s.apply_updates(vec![snapshot("a"), snapshot("b")]);
        let upsert = |asid: &str, id: &str, seq| {
            Update::event(AgentDomainEvent::TimelineUpsert {
                asid: AgentSessionId(asid.into()),
                items: vec![text_item(id)],
                seq,
            })
        };
        s.apply_updates(vec![
            upsert("a", "a-2", 2),
            upsert("b", "b-2", 2),
            upsert("z", "z-1", 2),
        ]);
        fn ids(s: &UiState, asid: &str) -> Vec<String> {
            s.timelines[asid]
                .items
                .iter()
                .map(|i| i.id.clone())
                .collect()
        }
        assert_eq!(ids(&s, "a"), ["a-1", "a-2"]);
        assert_eq!(ids(&s, "b"), ["b-1", "b-2"]);
        assert!(
            !s.timelines.contains_key("z"),
            "a session not on screen keeps no rows"
        );

        // Switching focus between tiles preserves selection and allows live streaming
        s.focus_tile(0);
        assert_eq!(s.selected.as_deref(), Some("a"));
        s.apply_updates(vec![upsert("b", "b-3", 3)]);
        assert_eq!(ids(&s, "b"), ["b-1", "b-2", "b-3"]);

        s.focus_tile(1);
        assert_eq!(s.selected.as_deref(), Some("b"));
        s.apply_updates(vec![upsert("a", "a-3", 3)]);
        assert_eq!(ids(&s, "a"), ["a-1", "a-2", "a-3"]);
    }

    #[test]
    fn right_click_copies_only_the_highlighted_part_of_a_timeline_row() {
        use rune::{Env, Runtime};
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        s.mode = crate::ui::Mode::Session;
        let info: muqun_gateway::agents::AgentSessionInfo =
            serde_json::from_value(serde_json::json!({
                "asid": "s1", "agent_id": "codex", "title": "Test", "status": "idle",
                "updated_ms": 1u64,
            }))
            .unwrap();
        let full = "Review these exact changes today";
        let mut item = text_item("msg-1");
        item.part = AgentPart::Text { text: full.into() };
        s.open_session("s1");
        s.apply_updates(vec![crate::model::inbox::Update::Snapshot(Box::new(
            muqun_gateway::agents::ports::AgentSessionSnapshot {
                info,
                timeline: vec![item],
                permissions: vec![],
                forms: vec![],
                inbox: vec![],
                seq: 1,
            },
        ))]);

        let mut rt = Runtime::new(s, crate::ui::view, (1000.0, 800.0), Env::new(true, 1.0));
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        rt.frame(0.0);
        let [x, y, w, h] = rt
            .elements()
            .iter()
            .find(|e| e.text.as_deref() == Some(full))
            .unwrap()
            .rect;
        let y = y + h / 2.0;
        // Drag partway into the sentence, then right-click inside the range.
        let start = x + 4.0;
        let end = x + w.min(80.0);
        rt.pointer_move(start, y);
        rt.pointer_down(start, y);
        rt.frame(0.016);
        rt.pointer_move(end, y);
        rt.frame(0.016);
        rt.pointer_up(end, y);
        rt.frame(0.016);
        let selected = rt.selection().unwrap();
        assert!(full.contains(selected.text()));
        assert!(!selected.text().is_empty() && selected.text() != full);
        rt.secondary_down((start + end) * 0.5, y);
        rt.secondary_up((start + end) * 0.5, y);
        rt.frame(0.016);
        let snapshot = rt
            .state
            .row_menu
            .as_ref()
            .and_then(|m| m.selection.as_ref())
            .unwrap();
        assert_eq!(snapshot.as_ref(), &selected);
        for _ in 0..20 {
            rt.frame(0.016);
        }
        let pos = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("row-menu-item0"))
            .unwrap()
            .rect;
        rt.pointer_down(pos[0] + pos[2] / 2.0, pos[1] + pos[3] / 2.0);
        rt.pointer_up(pos[0] + pos[2] / 2.0, pos[1] + pos[3] / 2.0);
        rt.frame(0.016);
        assert!(rt.state.row_menu.is_none());
        assert_eq!(
            clipboard.text().as_deref().map(String::as_str),
            Some(selected.text())
        );
    }

    #[test]
    fn busy_session_animates_bottom_left_composer_agent_icon_without_timeline_working_row() {
        use muqun_gateway::agents::{AgentSessionInfo, AgentSessionStatus, TimelineRole};
        use rune::{Env, Runtime};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let info: AgentSessionInfo = serde_json::from_value(serde_json::json!({
            "asid": "s-busy-logo",
            "agent_id": "antigravity",
            "title": "Busy session",
            "status": "busy",
            "updated_ms": 1000u64,
        }))
        .unwrap();
        let mut user_msg = text_item("u1");
        user_msg.role = TimelineRole::User;
        user_msg.part = AgentPart::Text {
            text: "Hello".into(),
        };
        s.sessions = vec![info.clone()];
        s.open_session("s-busy-logo");
        s.splash = None;
        s.apply_updates(vec![crate::model::inbox::Update::Snapshot(Box::new(
            muqun_gateway::agents::ports::AgentSessionSnapshot {
                info: info.clone(),
                timeline: vec![user_msg],
                permissions: vec![],
                forms: vec![],
                inbox: vec![],
                seq: 1,
            },
        ))]);

        let mut rt = Runtime::new(s, crate::ui::view, (1000.0, 800.0), Env::new(false, 1.0));
        rt.settle_all();
        rt.frame(1.0 / 60.0);

        let nodes = rt.elements();
        assert!(
            !nodes.iter().any(|e| e.key.as_deref() == Some("tl-working")),
            "no working row should be rendered above the composer"
        );
        let agent_pill = nodes
            .iter()
            .find(|e| e.key.as_deref() == Some("agent"))
            .expect("expected bottom-left composer agent pill");
        assert!(
            (agent_pill.rect[2] - 32.0).abs() < 1.0,
            "agent pill should be icon-only (32pt wide), got {:?}",
            agent_pill.rect
        );
        assert!(
            nodes
                .iter()
                .any(|e| e.key.as_deref() == Some("agent-work-mark-antigravity")),
            "expected bottom-left composer agent icon to animate while session is busy"
        );
        let overlaps_pill = |rect: [f32; 4], pill: [f32; 4]| {
            rect[0] < pill[0] + pill[2]
                && rect[0] + rect[2] > pill[0]
                && rect[1] < pill[1] + pill[3]
                && rect[1] + rect[3] > pill[1]
        };
        assert!(
            !nodes
                .iter()
                .any(|e| e.text.is_some() && overlaps_pill(e.rect, agent_pill.rect)),
            "agent name text should not be rendered inside the bottom-left agent pill"
        );

        // Once the session goes idle, the bottom-left agent icon stops animating.
        let mut idle_info = info;
        idle_info.status = AgentSessionStatus::Idle;
        rt.state.sessions[0] = idle_info;
        rt.invalidate();
        rt.settle_all();
        rt.frame(1.0 / 60.0);

        let idle_nodes = rt.elements();
        let idle_pill = idle_nodes
            .iter()
            .find(|e| e.key.as_deref() == Some("agent"))
            .expect("expected bottom-left composer agent pill when idle");
        assert!(
            (idle_pill.rect[2] - 32.0).abs() < 1.0,
            "idle agent pill should remain icon-only (32pt wide), got {:?}",
            idle_pill.rect
        );
        assert!(
            !idle_nodes
                .iter()
                .any(|e| e.key.as_deref() == Some("agent-work-mark-antigravity")),
            "idle session must show static agent icon rather than working animation"
        );
        assert!(
            !idle_nodes
                .iter()
                .any(|e| e.text.is_some() && overlaps_pill(e.rect, idle_pill.rect)),
            "idle session must also omit agent name text inside the bottom-left agent pill"
        );
    }
}
