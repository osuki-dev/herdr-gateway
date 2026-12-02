//! First-class Developer Git Workbench panel (local & remote unified) and
//! shared per-tile inline drawer chrome.
//!
//! Can be rendered either:
//! - Directly inside a session window / split tile via [`tile_inline_drawer`]
//!   (bound strictly to that tile's `asid` so every tile has its own independent
//!   Git / Activity drawer right inside its own window!), or
//! - Standalone in the Dock / Tile / Page via [`view`].

use std::path::PathBuf;
use std::time::{Duration, Instant};

use muqun_gateway::agents::AgentSessionId;
use rune::{col, el, row, text, Color, El, Icon, ScrollSpec, Tx};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    Menu, MenuItem, Placement, Popover, ScrollBar, TextInput,
};

use super::copy::{tr, tr_ref};
use super::{icons, parts, timeline, Mode, OpenMenu, PanelTarget, TileInlinePanel, UiState};
use crate::hub::{
    GitChangedFile, GitChangedFiles, GitCommitRow, GitCommitsPage, GitPrRow, GitPrsPage,
    GitRepoOverview, WorktreeRow,
};
use crate::model::commands::Command;
use crate::model::compose::{ComposeCommand, GitRemoteHost};

const INITIAL_FILES_LIMIT: usize = 25;
const FILES_PAGE_STEP: usize = 25;
const INITIAL_WORKTREES_LIMIT: usize = 20;
const WORKTREES_PAGE_STEP: usize = 25;
const COMMITS_PAGE_SIZE: usize = 20;
const PRS_PAGE_SIZE: u32 = 15;
const LOCAL_AUTO_LOAD_COOLDOWN: Duration = Duration::from_millis(300);
const NETWORK_AUTO_LOAD_COOLDOWN: Duration = Duration::from_millis(900);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitPanelTab {
    #[default]
    Changes,
    PullRequests,
    Commits,
    Worktrees,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitDiffMode {
    #[default]
    Working,
    Branch,
}

impl GitDiffMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Branch => "branch",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitPanelState {
    pub target_asid: Option<String>,
    pub active_tab: GitPanelTab,
    pub diff_mode: GitDiffMode,
    pub overview: Option<GitRepoOverview>,
    pub overview_error: Option<String>,
    pub overview_loading: bool,
    pub files: GitChangedFiles,
    pub files_limit: usize,
    pub files_last_auto_load: Option<Instant>,
    pub pr_state: &'static str,
    pub pr_author: &'static str,
    pub prs: Vec<GitPrRow>,
    pub pr_page: u32,
    pub pr_has_more: bool,
    pub pr_loading: bool,
    pub pr_host: String,
    pub pr_supported: Option<bool>,
    pub pr_reason: Option<String>,
    pub pr_repo_url: Option<String>,
    pub pr_last_auto_load: Option<Instant>,
    pub commits: Vec<GitCommitRow>,
    pub commits_offset: usize,
    pub commits_has_more: bool,
    pub commits_loading: bool,
    pub commits_last_auto_load: Option<Instant>,
    pub worktrees_limit: usize,
    pub worktrees_last_auto_load: Option<Instant>,
    pub confirm: Option<String>,
    pub busy_action: Option<String>,
}

impl Default for GitPanelState {
    fn default() -> Self {
        Self {
            target_asid: None,
            active_tab: GitPanelTab::Changes,
            diff_mode: GitDiffMode::Working,
            overview: None,
            overview_error: None,
            overview_loading: false,
            files: GitChangedFiles::default(),
            files_limit: INITIAL_FILES_LIMIT,
            files_last_auto_load: None,
            pr_state: "open",
            pr_author: "all",
            prs: Vec::new(),
            pr_page: 0,
            pr_has_more: false,
            pr_loading: false,
            pr_host: String::new(),
            pr_supported: None,
            pr_reason: None,
            pr_repo_url: None,
            pr_last_auto_load: None,
            commits: Vec::new(),
            commits_offset: 0,
            commits_has_more: false,
            commits_loading: false,
            commits_last_auto_load: None,
            worktrees_limit: INITIAL_WORKTREES_LIMIT,
            worktrees_last_auto_load: None,
            confirm: None,
            busy_action: None,
        }
    }
}

impl GitPanelState {
    pub fn maybe_load_more_files(&mut self, total: usize, now: Instant) -> bool {
        if self.files_limit >= total {
            return false;
        }
        if self
            .files_last_auto_load
            .is_some_and(|t| now.saturating_duration_since(t) < LOCAL_AUTO_LOAD_COOLDOWN)
        {
            return false;
        }
        self.files_limit = self.files_limit.saturating_add(FILES_PAGE_STEP).min(total);
        self.files_last_auto_load = Some(now);
        true
    }

    pub fn maybe_load_more_worktrees(&mut self, total: usize, now: Instant) -> bool {
        if self.worktrees_limit >= total {
            return false;
        }
        if self
            .worktrees_last_auto_load
            .is_some_and(|t| now.saturating_duration_since(t) < LOCAL_AUTO_LOAD_COOLDOWN)
        {
            return false;
        }
        self.worktrees_limit = self
            .worktrees_limit
            .saturating_add(WORKTREES_PAGE_STEP)
            .min(total);
        self.worktrees_last_auto_load = Some(now);
        true
    }

    pub fn next_pr_auto_load_page(&mut self, now: Instant) -> Option<u32> {
        if !self.pr_has_more || self.pr_loading || self.prs.is_empty() {
            return None;
        }
        if self
            .pr_last_auto_load
            .is_some_and(|t| now.saturating_duration_since(t) < NETWORK_AUTO_LOAD_COOLDOWN)
        {
            return None;
        }
        self.pr_last_auto_load = Some(now);
        Some(self.pr_page.saturating_add(1).max(2))
    }

    pub fn next_commits_auto_load_offset(&mut self, now: Instant) -> Option<usize> {
        if !self.commits_has_more || self.commits_loading || self.commits.is_empty() {
            return None;
        }
        if self
            .commits_last_auto_load
            .is_some_and(|t| now.saturating_duration_since(t) < NETWORK_AUTO_LOAD_COOLDOWN)
        {
            return None;
        }
        self.commits_last_auto_load = Some(now);
        Some(self.commits_offset)
    }

    pub fn apply_overview(
        &mut self,
        asid: &str,
        overview: Result<GitRepoOverview, String>,
        files: Result<GitChangedFiles, String>,
    ) {
        if self.target_asid.as_deref().is_some_and(|t| t != asid) {
            return;
        }
        self.target_asid = Some(asid.to_string());
        self.overview_loading = false;
        match overview {
            Ok(ov) => {
                self.overview = Some(ov);
                self.overview_error = None;
            }
            Err(err) => {
                self.overview_error = Some(err);
            }
        }
        if let Ok(f) = files {
            self.files = f;
        }
    }

    pub fn apply_commits(
        &mut self,
        asid: &str,
        append: bool,
        result: Result<GitCommitsPage, String>,
    ) {
        if self.target_asid.as_deref().is_some_and(|t| t != asid) {
            return;
        }
        self.commits_loading = false;
        if let Ok(page) = result {
            if append {
                for row in page.items {
                    if !self.commits.iter().any(|c| c.hash == row.hash) {
                        self.commits.push(row);
                    }
                }
            } else {
                self.commits = page.items;
            }
            self.commits_offset = page.next_offset.unwrap_or(self.commits.len());
            self.commits_has_more = page.has_more;
        }
    }

    pub fn apply_prs(
        &mut self,
        asid: &str,
        state: &str,
        author: &str,
        append: bool,
        result: Result<GitPrsPage, String>,
    ) {
        if self.target_asid.as_deref().is_some_and(|t| t != asid)
            || self.pr_state != state
            || self.pr_author != author
        {
            return;
        }
        self.pr_loading = false;
        match result {
            Ok(page) => {
                self.pr_host = page.host;
                self.pr_supported = Some(page.supported);
                self.pr_reason = page.reason;
                self.pr_repo_url = page.repo_url;
                if append {
                    for row in page.items {
                        if !self.prs.iter().any(|p| p.number == row.number) {
                            self.prs.push(row);
                        }
                    }
                } else {
                    self.prs = page.items;
                }
                self.pr_page = page.page.max(1);
                self.pr_has_more = page.has_more;
            }
            Err(err) => {
                self.pr_supported = Some(false);
                self.pr_reason = Some(err);
                self.pr_has_more = false;
            }
        }
    }
}

pub(crate) fn small_btn(
    k: &Kit,
    label: &str,
    variant: ButtonVariant,
    key: String,
    f: impl Fn(&mut UiState) + 'static,
) -> El {
    Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Small)
        .on_press(f)
        .build(k)
        .key(key)
}

pub(crate) fn section_card(
    k: &Kit,
    key: impl Into<String>,
    glyph: &'static Icon,
    title: impl Into<String>,
    badge: Option<String>,
    trailing: Vec<El>,
    body: Vec<El>,
) -> El {
    let mut header = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .px(2.0)
        .py(2.0)
        .child(rune::icon(glyph, 13.5).color(k.c.icon_muted).a11y_hidden())
        .child(
            text(title.into())
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if let Some(badge) = badge {
        header = header.child(Badge::new(badge).variant(BadgeVariant::Subtle).build(k));
    }
    header = header.child(el().grow(1.0));
    if !trailing.is_empty() {
        header = header.child(row().gap(2.0).center_y().children(trailing));
    }

    let mut section = col().key(key.into()).w_full().gap(8.0).child(header);
    if !body.is_empty() {
        section = section.child(col().w_full().gap(6.0).children(body));
    }
    section
}

/// Separate flat sections with the same subtle hairline as the drawer header.
pub(crate) fn join_sections(k: &Kit, sections: Vec<El>) -> Vec<El> {
    let mut out = Vec::with_capacity(sections.len().saturating_mul(2));
    for (idx, section) in sections.into_iter().enumerate() {
        if idx > 0 {
            out.push(
                el().key(format!("section-sep-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(k.c.border_muted)
                    .a11y_hidden(),
            );
        }
        out.push(section);
    }
    out
}

pub(crate) fn sub_card(k: &Kit, key: impl Into<String>) -> El {
    col()
        .key(key.into())
        .w_full()
        .px(8.0)
        .py(7.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01.alpha(0.45))
}

pub(crate) fn short_path(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if let Some(rest) = path.strip_prefix(&home) {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

#[allow(clippy::too_many_arguments)]
fn confirm_btn(
    s: &UiState,
    k: &Kit,
    asid: &str,
    confirm_id: String,
    labels: (&str, &str),
    idle_variant: ButtonVariant,
    key: String,
    on_confirm: impl Fn(&mut UiState) + 'static,
) -> El {
    let armed = s.git_panel_for(asid).confirm.as_deref() == Some(confirm_id.as_str());
    let label = if armed { labels.1 } else { labels.0 };
    let variant = if armed {
        ButtonVariant::Danger
    } else {
        idle_variant
    };
    let asid_owned = asid.to_string();
    small_btn(k, label, variant, key, move |s| {
        if s.git_panel_for(&asid_owned).confirm.as_deref() == Some(confirm_id.as_str()) {
            s.git_panel_mut(&asid_owned).confirm = None;
            on_confirm(s);
        } else {
            s.git_panel_mut(&asid_owned).confirm = Some(confirm_id.clone());
        }
    })
}

/// Shared 30px Target Session Bar used only in standalone Dock/Tile/Page views.
pub(crate) fn target_session_bar(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    key_prefix: &str,
) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let target_asid = s.panel_target_asid().map(str::to_string);
    let pinned = matches!(s.panel_target, PanelTarget::Pinned(_));
    let info = s.panel_target_session();
    let host_id = s.panel_target_computer();
    let host_label = if UiState::is_remote_computer_id(&host_id) {
        Some(s.computer_name(&host_id))
    } else {
        None
    };

    let title = info
        .map(|i| {
            let trimmed = i.title.trim();
            if trimmed.is_empty() {
                tr(language, "Untitled session")
            } else {
                trimmed.to_string()
            }
        })
        .unwrap_or_else(|| tr(language, "No active session"));

    let open_tiles = s.open_tile_sessions();
    let open = s.menu == Some(OpenMenu::PanelTargetPicker);
    let can_pick = !open_tiles.is_empty();

    let agent_dot_color = info
        .map(|i| super::agents::color(&i.agent_id, s.dark))
        .unwrap_or(k.c.icon_muted);

    let mut label_row = row()
        .key(format!("{key_prefix}-target-trigger"))
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(26.0)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01.alpha(0.65))
        .border(
            1.0,
            if open {
                k.c.bg_accent
            } else {
                k.c.border_weak.alpha(0.8)
            },
        )
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(agent_dot_color)
                .a11y_hidden(),
        )
        .child(
            text(title)
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    if let Some(host) = host_label {
        label_row = label_row.child(Badge::new(host).variant(BadgeVariant::Subtle).build(k));
    }
    if can_pick {
        label_row = label_row.child(
            text(if open { "▴" } else { "▾" })
                .font(k.ty.small)
                .color(k.c.text_muted)
                .a11y_hidden(),
        );
    }

    let picker = if can_pick {
        let trigger = k
            .interactive(label_row)
            .role("button")
            .label(t("Select target session"))
            .expanded(open)
            .on_press(move |s: &mut UiState| {
                s.menu = (!open).then_some(OpenMenu::PanelTargetPicker);
            });
        let mut menu = Menu::new(format!("{key_prefix}-target-menu"))
            .trigger(trigger)
            .open(open)
            .min_width(220.0)
            .on_close(|s: &mut UiState| s.menu = None);
        menu = menu.item(
            MenuItem::new(t("Follow focused tile"))
                .checked(!pinned)
                .on_select(|s: &mut UiState| {
                    s.menu = None;
                    s.set_panel_target(PanelTarget::FollowFocused);
                }),
        );
        menu = menu.separator();
        for (idx, asid, tile_title) in open_tiles {
            let is_selected = pinned && target_asid.as_deref() == Some(asid.as_str());
            let label = format!("Tile {} · {}", idx + 1, timeline::clip(&tile_title, 28));
            let target_id = asid.clone();
            menu = menu.item(MenuItem::new(label).checked(is_selected).on_select(
                move |s: &mut UiState| {
                    s.menu = None;
                    s.set_panel_target(PanelTarget::Pinned(target_id.clone()));
                },
            ));
        }
        menu.build(k, layer).grow(1.0).shrink().min_w(0.0)
    } else {
        label_row
    };

    let pin_label = if pinned { t("Pinned") } else { t("Pin") };
    let pin_btn = Button::new(pin_label)
        .variant(if pinned {
            ButtonVariant::Neutral
        } else {
            ButtonVariant::GhostMuted
        })
        .control_size(ControlSize::Small)
        .disabled(target_asid.is_none())
        .on_press(|s: &mut UiState| s.toggle_panel_pin())
        .build(k)
        .key(format!("{key_prefix}-target-pin"));

    col()
        .key(format!("{key_prefix}-target-bar"))
        .w_full()
        .child(
            row()
                .w_full()
                .px(12.0)
                .py(6.0)
                .gap(6.0)
                .center_y()
                .child(picker)
                .child(pin_btn),
        )
        .child(el().w_full().h(1.0).fill(k.c.border_muted).a11y_hidden())
}

fn filter_pill(
    k: &Kit,
    label: &str,
    active: bool,
    key: String,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut b = row()
        .key(key)
        .h(22.0)
        .px(8.0)
        .center()
        .radius(k.radius.sm)
        .role("tab")
        .label(label.to_string())
        .focusable(true)
        .focus_selected(active)
        .child(
            text(label.to_string())
                .font(if active {
                    k.ty.small_medium
                } else {
                    k.ty.small
                })
                .color(if active {
                    k.c.text_base
                } else {
                    k.c.text_muted
                })
                .a11y_hidden(),
        );
    if active {
        b = b.fill(k.c.layer_02);
    }
    k.interactive(b).on_press(on_press)
}

/// Inline drawer rendered directly inside a session window or split tile, right beside
/// that tile's chat timeline and composer. Keeps each tile's Git / Activity strictly
/// scoped to that tile with zero cross-tile focus interference.
pub(crate) fn tile_inline_drawer(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    tile_idx: usize,
    asid: &str,
    panel: TileInlinePanel,
    width: f32,
) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let git_count = {
        let gp = s.git_panel_for(asid);
        if !gp.files.files.is_empty() {
            gp.files.files.len()
        } else if s.selected.as_deref() == Some(asid) {
            s.diff_stat.files
        } else {
            0
        }
    };
    let act_count = super::activity_panel::badge_count_for(s, asid);

    let git_label = if git_count > 0 {
        format!("Git ({git_count})")
    } else {
        "Git".to_string()
    };
    let act_label = if act_count > 0 {
        format!("{} ({act_count})", t("Activity"))
    } else {
        t("Activity").to_string()
    };

    let header = row()
        .key(format!("tile-inline-header-{tile_idx}"))
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .child(filter_pill(
            k,
            &git_label,
            panel == TileInlinePanel::Git,
            format!("tile-inline-tab-git-{tile_idx}"),
            move |s| s.set_tile_inline_panel(tile_idx, Some(TileInlinePanel::Git)),
        ))
        .child(filter_pill(
            k,
            &act_label,
            panel == TileInlinePanel::Activity,
            format!("tile-inline-tab-activity-{tile_idx}"),
            move |s| s.set_tile_inline_panel(tile_idx, Some(TileInlinePanel::Activity)),
        ))
        .child(el().grow(1.0))
        .child(
            IconButton::new(k.glyph.close)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label(t("Close"))
                .help(t("Close"))
                .on_press(move |s: &mut UiState| s.set_tile_inline_panel(tile_idx, None))
                .build(k)
                .key(format!("tile-inline-close-{tile_idx}")),
        );

    let content = match panel {
        TileInlinePanel::Git => view_for_session(s, k, layer, asid, true),
        TileInlinePanel::Activity => {
            super::activity_panel::view_for_session(s, k, layer, asid, true)
        }
    };

    row()
        .key(format!("tile-inline-drawer-{tile_idx}"))
        .h_full()
        .min_h(0.0)
        .w(width)
        .min_w(240.0)
        .shrink()
        .child(el().w(1.0).h_full().fill(k.c.border_muted).a11y_hidden())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .min_h(0.0)
                .fill(k.c.bg_base.alpha(0.32))
                .child(header)
                .child(el().w_full().h(1.0).fill(k.c.border_muted).a11y_hidden())
                .child(content.grow(1.0).min_h(0.0)),
        )
}

#[allow(clippy::too_many_arguments)]
fn branch_switcher_dropdown(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    asid: &str,
    cur_branch: &str,
    local: &[String],
    upstream: Option<&str>,
    use_gateway_vcs: bool,
    cwd: Option<&str>,
) -> El {
    let language = s.cfg.general.language;
    let open = s.menu == Some(OpenMenu::GitBranch);
    let can_switch = !local.is_empty();
    let chevron = if open { "▴" } else { "▾" };
    let tooltip = match upstream {
        Some(up) if !up.is_empty() => format!("{cur_branch} → {up}"),
        _ => tr(language, "Switch branch"),
    };

    let mut trigger = row()
        .key(format!("git-branch-switcher-trigger-{asid}"))
        .w_full()
        .h(30.0)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01.alpha(0.75))
        .border(
            1.0,
            if open {
                k.c.bg_accent
            } else {
                k.c.border_muted
            },
        )
        .role("button")
        .label(tr_ref(language, "Switch branch"))
        .help(tooltip)
        .focusable(can_switch)
        .child(
            rune::icon(&icons::BRANCH, 13.5)
                .color(k.c.text_accent)
                .a11y_hidden(),
        )
        .child(
            text(cur_branch.to_string())
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    if !local.is_empty() {
        trigger = trigger.child(
            text(local.len().to_string())
                .font(k.ty.small)
                .color(k.c.text_faint)
                .a11y_hidden(),
        );
    }
    trigger = trigger.child(
        text(chevron)
            .font(k.ty.small)
            .color(k.c.text_muted)
            .a11y_hidden(),
    );
    if !can_switch {
        return trigger;
    }
    let close_branches = |s: &mut UiState| {
        s.menu = None;
        s.git_branch_query = rune::TextEdit::new("");
    };
    trigger = k
        .interactive(trigger)
        .expanded(open)
        .on_press(move |s: &mut UiState| {
            if open {
                close_branches(s);
            } else {
                s.menu = Some(OpenMenu::GitBranch);
                s.git_branch_query = rune::TextEdit::new("");
                s.git_branch_query.focused = true;
            }
        });

    let checkout_branch = move |s: &mut UiState,
                                target_branch: String,
                                is_current: bool,
                                asid_owned: String,
                                cwd_owned: String| {
        close_branches(s);
        if is_current {
            return;
        }
        if use_gateway_vcs && !asid_owned.is_empty() {
            let mode = {
                let gp = s.git_panel_mut(&asid_owned);
                gp.busy_action = Some("checkout".into());
                gp.diff_mode.as_str().to_string()
            };
            s.send(Command::VcsCheckout {
                asid: AgentSessionId(asid_owned),
                branch: Some(target_branch),
                pr_number: None,
                mode,
            });
        } else if !cwd_owned.is_empty() {
            s.send(Command::Compose(ComposeCommand::Checkout {
                cwd: cwd_owned,
                branch: target_branch,
            }));
        }
    };

    const BRANCH_POPUP_W: f32 = 248.0;
    const BRANCH_LIST_MAX_H: f32 = 240.0;

    let mut pop = Popover::new(format!("git-branch-switcher-{asid}"))
        .placement(Placement::BottomStart)
        .trigger(trigger)
        .open(open)
        .padding(6.0)
        .label(tr_ref(language, "Switch branch"))
        .on_close(close_branches);

    if open {
        let query = s.git_branch_query.text.trim().to_ascii_lowercase();
        let filtered: Vec<&String> = local
            .iter()
            .filter(|b| query.is_empty() || b.to_ascii_lowercase().contains(&query))
            .collect();
        let first_match = filtered.first().map(|b| (*b).clone());
        let submit_cur = cur_branch.to_string();
        let submit_asid = asid.to_string();
        let submit_cwd = cwd.unwrap_or_default().to_string();

        pop = pop.child(
            TextInput::new(&s.git_branch_query)
                .placeholder(tr_ref(language, "Search branches…"))
                .label(tr_ref(language, "Search branches"))
                .leading_icon(&rune_kit::glyphs::SEARCH)
                .leading_icon_size(13.0)
                .width(Some(BRANCH_POPUP_W))
                .on_edit(|s: &mut UiState| &mut s.git_branch_query)
                .on_submit(move |s: &mut UiState, _: &mut Tx| {
                    if let Some(target) = first_match.clone() {
                        let is_cur = target == submit_cur;
                        checkout_branch(s, target, is_cur, submit_asid.clone(), submit_cwd.clone());
                    }
                })
                .build(k)
                .key(format!("git-branch-search-{asid}"))
                .mb(4.0),
        );

        let mut list = col()
            .key(format!("git-branch-list-{asid}"))
            .w(BRANCH_POPUP_W)
            .gap(1.0)
            .role("list");
        if filtered.is_empty() {
            list = list.child(
                row().w_full().px(8.0).py(10.0).child(
                    text(tr_ref(language, "No matching branches"))
                        .font(k.ty.small)
                        .color(k.c.text_faint),
                ),
            );
        } else {
            for branch in filtered {
                let is_current = branch == cur_branch;
                let target_branch = branch.clone();
                let asid_owned = asid.to_string();
                let cwd_owned = cwd.unwrap_or_default().to_string();
                let mut item = row()
                    .key(format!("git-branch-opt-{asid}-{branch}"))
                    .w_full()
                    .h(28.0)
                    .px(8.0)
                    .gap(6.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .role("listitem")
                    .label(branch.clone())
                    .focusable(true)
                    .child(
                        text(branch.clone())
                            .font(if is_current {
                                k.ty.small_medium
                            } else {
                                k.ty.small
                            })
                            .color(k.c.text_base)
                            .truncate()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .a11y_hidden(),
                    );
                if is_current {
                    item = item.fill(k.c.layer_02).child(
                        rune::icon(k.glyph.check, 12.0)
                            .color(k.c.icon_accent)
                            .a11y_hidden(),
                    );
                }
                list = list.child(k.interactive(item).on_press(move |s: &mut UiState| {
                    checkout_branch(
                        s,
                        target_branch.clone(),
                        is_current,
                        asid_owned.clone(),
                        cwd_owned.clone(),
                    );
                }));
            }
        }

        pop = pop.child(
            col()
                .key(format!("git-branch-scroll-{asid}"))
                .w(BRANCH_POPUP_W)
                .max_h(BRANCH_LIST_MAX_H)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k)
                .child(list),
        );
    }
    pop.build(k, layer).w_full()
}

fn format_relative_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let diff_s = ((now_ms - ts_ms) / 1000).max(0);
    if diff_s < 60 {
        format!("{diff_s}s")
    } else if diff_s < 3600 {
        format!("{}m", diff_s / 60)
    } else if diff_s < 86_400 {
        format!("{}h", diff_s / 3600)
    } else {
        format!("{}d", diff_s / 86_400)
    }
}

#[allow(clippy::too_many_arguments)]
fn file_row_view(
    s: &UiState,
    k: &Kit,
    asid: &str,
    file: &GitChangedFile,
    idx: usize,
    staged_group: bool,
    allow_stage_ops: bool,
    allow_discard: bool,
) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let path_for_diff = file.path.clone();
    let asid_for_diff = asid.to_string();

    let mut actions = row().gap(4.0).center_y();
    if allow_stage_ops {
        let p = file.path.clone();
        let a = asid.to_string();
        if staged_group {
            actions = actions.child(small_btn(
                k,
                "−",
                ButtonVariant::GhostMuted,
                format!("git-unstage-{asid}-{idx}"),
                move |s| {
                    let mode = s.git_panel_for(&a).diff_mode.as_str().to_string();
                    s.send(Command::VcsUnstage {
                        asid: AgentSessionId(a.clone()),
                        paths: vec![p.clone()],
                        all: false,
                        mode,
                    });
                },
            ));
        } else {
            actions = actions.child(small_btn(
                k,
                "+",
                ButtonVariant::GhostMuted,
                format!("git-stage-{asid}-{idx}"),
                move |s| {
                    let mode = s.git_panel_for(&a).diff_mode.as_str().to_string();
                    s.send(Command::VcsStage {
                        asid: AgentSessionId(a.clone()),
                        paths: vec![p.clone()],
                        all: false,
                        mode,
                    });
                },
            ));
        }
    }
    if allow_discard && !staged_group {
        let p = file.path.clone();
        let a = asid.to_string();
        let confirm_key = format!("discard:{p}");
        actions = actions.child(confirm_btn(
            s,
            k,
            asid,
            confirm_key,
            (t("Discard"), t("Confirm")),
            ButtonVariant::GhostMuted,
            format!("git-discard-{asid}-{idx}"),
            move |s| {
                let mode = s.git_panel_for(&a).diff_mode.as_str().to_string();
                s.send(Command::VcsDiscard {
                    asid: AgentSessionId(a.clone()),
                    path: p.clone(),
                    mode,
                });
            },
        ));
    }

    let status_badge = match file.status.as_str() {
        "added" => "A",
        "deleted" => "D",
        "renamed" => "R",
        "untracked" => "U",
        "conflicted" => "!",
        _ => "M",
    };
    let status_color = match file.status.as_str() {
        "added" | "untracked" => k.c.success.fg,
        "deleted" | "conflicted" => k.c.danger.fg,
        _ => k.c.warning.fg,
    };

    let mut stats = row().gap(6.0).center_y().child(
        text(status_badge.to_string())
            .font(k.ty.small_medium)
            .color(status_color),
    );
    if file.binary {
        stats = stats.child(text("bin").font(k.ty.small).color(k.c.text_faint));
    } else {
        if let Some(a) = file.added.filter(|&n| n > 0) {
            stats = stats.child(text(format!("+{a}")).font(k.ty.small).color(k.c.success.fg));
        }
        if let Some(r) = file.removed.filter(|&n| n > 0) {
            stats = stats.child(text(format!("−{r}")).font(k.ty.small).color(k.c.danger.fg));
        }
    }

    let file_target = k
        .interactive(
            col()
                .key(format!("git-diff-{asid}-{staged_group}-{idx}"))
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .px(4.0)
                .py(3.0)
                .radius(k.radius.sm)
                .role("button")
                .label(file.path.clone())
                .help(file.path.clone())
                .focusable(true)
                .child(
                    text(file.path.clone())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate()
                        .a11y_hidden(),
                )
                .child(stats.a11y_hidden()),
        )
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut UiState| {
            if !asid_for_diff.is_empty() {
                if s.selected.as_deref() != Some(asid_for_diff.as_str()) {
                    if let Some(tile_idx) = s.tile_of(&asid_for_diff) {
                        s.focus_tile(tile_idx);
                    }
                }
                s.send(Command::OpenDiff {
                    asid: AgentSessionId(asid_for_diff.clone()),
                    file: Some(path_for_diff.clone()),
                });
            }
            s.mode = Mode::Session;
            s.set_show_diff(true);
        });

    row()
        .key(format!("gf-{asid}-{staged_group}-{}", file.path))
        .w_full()
        .gap(4.0)
        .center_y()
        .px(2.0)
        .py(2.0)
        .radius(k.radius.sm)
        .fill(k.c.layer_01.alpha(0.28))
        .child(file_target)
        .child(actions)
}

fn start_agent_commit(s: &mut UiState, asid: &str, push: bool, staged_only: bool) {
    if asid.is_empty() || asid.starts_with("new-") {
        return;
    }
    if s.git_panel_for(asid).busy_action.is_some() {
        return;
    }
    let (agent, model, session_dir) = match s.session_by_id(asid) {
        Some(info) => (
            if info.agent_id.is_empty() {
                s.start_agent.clone()
            } else {
                info.agent_id.clone()
            },
            info.model.clone(),
            info.directory.clone().filter(|d| !d.is_empty()),
        ),
        None => (s.start_agent.clone(), None, None),
    };
    let (cwd, mode) = {
        let fallback_cwd = if !s.start_cwd.text.trim().is_empty() {
            s.start_cwd.text.trim().to_string()
        } else {
            s.cfg.general.initial_cwd(&agent).display().to_string()
        };
        let gp = s.git_panel_mut(asid);
        let cwd = session_dir
            .or_else(|| {
                gp.overview
                    .as_ref()
                    .and_then(|o| o.toplevel.as_deref())
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or(fallback_cwd);
        gp.busy_action = Some(if push { "commit_push" } else { "commit" }.into());
        (cwd, gp.diff_mode.as_str().to_string())
    };
    s.send(Command::VcsAgentCommit {
        asid: AgentSessionId(asid.to_string()),
        agent,
        cwd,
        model,
        stage_all: !staged_only,
        push,
        mode,
        language: s.cfg.general.language,
    });
}

fn git_tab_button(
    k: &Kit,
    label: &str,
    count: Option<String>,
    active: bool,
    key: String,
    on_press: impl Fn(&mut UiState) + 'static,
) -> El {
    let mut inner = row().grow(1.0).px(7.0).gap(4.0).center().child(
        text(label.to_string())
            .font(if active {
                k.ty.small_medium
            } else {
                k.ty.small
            })
            .color(if active {
                k.c.text_base
            } else {
                k.c.text_muted
            })
            .truncate()
            .shrink()
            .min_w(0.0)
            .a11y_hidden(),
    );
    if let Some(count) = count {
        inner = inner.child(
            text(count)
                .font(k.ty.small)
                .color(if active {
                    k.c.text_accent
                } else {
                    k.c.text_faint
                })
                .a11y_hidden(),
        );
    }

    let tab = col()
        .key(key)
        .h(32.0)
        .shrink()
        .min_w(0.0)
        .role("tab")
        .label(label.to_string())
        .focusable(true)
        .focus_selected(active)
        .child(inner)
        .child(
            el().w_full()
                .h(2.0)
                .radius(1.0)
                .fill(if active {
                    k.c.bg_accent
                } else {
                    Color::TRANSPARENT
                })
                .a11y_hidden(),
        );

    k.interactive(tab).on_press(on_press)
}

#[allow(clippy::too_many_arguments)]
fn changes_tab_view(
    s: &UiState,
    k: &Kit,
    asid: &str,
    files_list: &[GitChangedFile],
    has_gateway_ops: bool,
) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let gp = s.git_panel_for(asid);
    let total_files = files_list.len();

    let mode_asid_w = asid.to_string();
    let mode_asid_b = asid.to_string();
    let mut toolbar = row()
        .key(format!("git-changes-toolbar-{asid}"))
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(4.0)
        .center_y()
        .child(filter_pill(
            k,
            t("Working"),
            gp.diff_mode == GitDiffMode::Working,
            format!("git-mode-working-{asid}"),
            move |s| {
                if s.git_panel_for(&mode_asid_w).diff_mode != GitDiffMode::Working {
                    let gp = s.git_panel_mut(&mode_asid_w);
                    gp.diff_mode = GitDiffMode::Working;
                    gp.files_limit = INITIAL_FILES_LIMIT;
                    gp.files_last_auto_load = None;
                    s.send(Command::VcsLoadOverview {
                        asid: AgentSessionId(mode_asid_w.clone()),
                        mode: "working".into(),
                    });
                }
            },
        ))
        .child(filter_pill(
            k,
            t("Branch"),
            gp.diff_mode == GitDiffMode::Branch,
            format!("git-mode-branch-{asid}"),
            move |s| {
                if s.git_panel_for(&mode_asid_b).diff_mode != GitDiffMode::Branch {
                    let gp = s.git_panel_mut(&mode_asid_b);
                    gp.diff_mode = GitDiffMode::Branch;
                    gp.files_limit = INITIAL_FILES_LIMIT;
                    gp.files_last_auto_load = None;
                    s.send(Command::VcsLoadOverview {
                        asid: AgentSessionId(mode_asid_b.clone()),
                        mode: "branch".into(),
                    });
                }
            },
        ))
        .child(el().grow(1.0));

    if total_files > 0 {
        if super::orchestration::plugin_enabled(s) && !asid.is_empty() && !asid.starts_with("new-")
        {
            let audit_asid = asid.to_string();
            let audit_scope = gp.diff_mode.as_str();
            toolbar = toolbar.child(small_btn(
                k,
                t("Audit"),
                ButtonVariant::Neutral,
                format!("git-audit-changes-{asid}"),
                move |s| {
                    super::orchestration::audit_session(s, &audit_asid, Some(audit_scope));
                },
            ));
        }
        let diff_asid = asid.to_string();
        toolbar = toolbar.child(small_btn(
            k,
            t("View diff"),
            ButtonVariant::GhostMuted,
            format!("view-changes-{asid}"),
            move |s| {
                if s.selected.as_deref() != Some(diff_asid.as_str()) {
                    if let Some(tile_idx) = s.tile_of(&diff_asid) {
                        s.focus_tile(tile_idx);
                    }
                }
                if !diff_asid.is_empty() {
                    s.send(Command::RefreshDiff(AgentSessionId(diff_asid.clone())));
                }
                s.mode = Mode::Session;
                s.set_show_diff(true);
            },
        ));
    }

    let mut list_items = Vec::new();
    let mut shown_total = 0usize;
    let mut staged_count = 0usize;

    if total_files == 0 {
        list_items.push(
            text(if gp.diff_mode == GitDiffMode::Working {
                t("Working tree is clean")
            } else {
                t("No diff against base branch")
            })
            .font(k.ty.small)
            .color(k.c.text_faint),
        );
    } else {
        let staged_files: Vec<&GitChangedFile> = if gp.diff_mode == GitDiffMode::Working {
            files_list.iter().filter(|f| f.staged).collect()
        } else {
            Vec::new()
        };
        let unstaged_files: Vec<&GitChangedFile> = if gp.diff_mode == GitDiffMode::Working {
            files_list
                .iter()
                .filter(|f| f.unstaged || !f.staged)
                .collect()
        } else {
            files_list.iter().collect()
        };
        staged_count = staged_files.len();
        shown_total = staged_files.len() + unstaged_files.len();

        let mut remaining = gp.files_limit;

        if !staged_files.is_empty() {
            let unstage_asid = asid.to_string();
            let mut hdr = row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    text(format!("{} ({})", t("Staged"), staged_files.len()))
                        .font(k.ty.small_medium)
                        .color(k.c.success.fg),
                )
                .child(el().grow(1.0));
            if has_gateway_ops {
                hdr = hdr.child(small_btn(
                    k,
                    t("Unstage all"),
                    ButtonVariant::GhostMuted,
                    format!("git-unstage-all-{asid}"),
                    move |s| {
                        let mode = s
                            .git_panel_for(&unstage_asid)
                            .diff_mode
                            .as_str()
                            .to_string();
                        s.send(Command::VcsUnstage {
                            asid: AgentSessionId(unstage_asid.clone()),
                            paths: Vec::new(),
                            all: true,
                            mode,
                        });
                    },
                ));
            }
            list_items.push(hdr);
            let mut staged_list = col().w_full().gap(2.0);
            for (i, f) in staged_files.iter().take(remaining).enumerate() {
                staged_list = staged_list.child(file_row_view(
                    s,
                    k,
                    asid,
                    f,
                    i,
                    true,
                    has_gateway_ops,
                    false,
                ));
            }
            list_items.push(staged_list);
            remaining = remaining.saturating_sub(staged_files.len());
        }

        if !unstaged_files.is_empty() && remaining > 0 {
            let stage_asid = asid.to_string();
            let group_title = if gp.diff_mode == GitDiffMode::Working {
                format!("{} ({})", t("Changes"), unstaged_files.len())
            } else {
                format!("{} ({})", t("Branch diff"), unstaged_files.len())
            };
            let mut hdr = row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    text(group_title)
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                )
                .child(el().grow(1.0));
            if has_gateway_ops && gp.diff_mode == GitDiffMode::Working {
                hdr = hdr.child(small_btn(
                    k,
                    t("Stage all"),
                    ButtonVariant::GhostMuted,
                    format!("git-stage-all-{asid}"),
                    move |s| {
                        let mode = s.git_panel_for(&stage_asid).diff_mode.as_str().to_string();
                        s.send(Command::VcsStage {
                            asid: AgentSessionId(stage_asid.clone()),
                            paths: Vec::new(),
                            all: true,
                            mode,
                        });
                    },
                ));
            }
            list_items.push(hdr);
            let mut unstaged_list = col().w_full().gap(2.0);
            for (i, f) in unstaged_files.iter().take(remaining).enumerate() {
                unstaged_list = unstaged_list.child(file_row_view(
                    s,
                    k,
                    asid,
                    f,
                    i,
                    false,
                    has_gateway_ops && gp.diff_mode == GitDiffMode::Working,
                    gp.diff_mode == GitDiffMode::Working,
                ));
            }
            list_items.push(unstaged_list);
        }

        if shown_total > gp.files_limit {
            let more_count = shown_total - gp.files_limit;
            let more_asid = asid.to_string();
            let all_asid = asid.to_string();
            list_items.push(
                row()
                    .w_full()
                    .pt(2.0)
                    .gap(6.0)
                    .child(
                        small_btn(
                            k,
                            &format!("{} ({more_count})", t("Show more")),
                            ButtonVariant::Ghost,
                            format!("git-files-more-{asid}"),
                            move |s| {
                                let gp = s.git_panel_mut(&more_asid);
                                gp.files_limit = gp
                                    .files_limit
                                    .saturating_add(FILES_PAGE_STEP)
                                    .min(shown_total);
                                gp.files_last_auto_load = Some(Instant::now());
                            },
                        )
                        .grow(1.0),
                    )
                    .child(small_btn(
                        k,
                        t("Show all"),
                        ButtonVariant::GhostMuted,
                        format!("git-files-all-{asid}"),
                        move |s| {
                            let gp = s.git_panel_mut(&all_asid);
                            gp.files_limit = shown_total;
                            gp.files_last_auto_load = Some(Instant::now());
                        },
                    )),
            );
        }
    }

    let scroll_asid = asid.to_string();
    let scroll = col()
        .key(format!("git-tab-scroll-{asid}-changes"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pt(2.0)
        .pb(10.0)
        .gap(6.0)
        .children(list_items)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_at_bottom(move |s: &mut UiState, at| {
            if !at || scroll_asid.is_empty() || shown_total == 0 {
                return;
            }
            s.git_panel_mut(&scroll_asid)
                .maybe_load_more_files(shown_total, Instant::now());
        })
        .scroll_bar(k);

    let mut pane = col()
        .key(format!("git-changes-card-{asid}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(toolbar)
        .child(scroll);

    if total_files > 0
        && gp.diff_mode == GitDiffMode::Working
        && !asid.is_empty()
        && !asid.starts_with("new-")
    {
        let staged_only = staged_count > 0 && staged_count < total_files;
        let busy = gp.busy_action.is_some();
        let commit_label = if gp.busy_action.as_deref() == Some("commit") {
            t("Committing…")
        } else {
            t("Commit")
        };
        let commit_push_label = if gp.busy_action.as_deref() == Some("commit_push") {
            t("Committing…")
        } else {
            t("Commit & Push")
        };
        let btn_asid = asid.to_string();
        let push_asid = asid.to_string();
        pane = pane
            .child(el().w_full().h(1.0).fill(k.c.border_muted).a11y_hidden())
            .child(
                row()
                    .key(format!("git-commit-box-{asid}"))
                    .w_full()
                    .px(12.0)
                    .py(8.0)
                    .gap(6.0)
                    .center_y()
                    .child(
                        Button::new(commit_label)
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Regular)
                            .disabled(busy)
                            .on_press(move |s: &mut UiState| {
                                start_agent_commit(s, &btn_asid, false, staged_only)
                            })
                            .build(k)
                            .key(format!("git-commit-btn-{asid}"))
                            .grow(1.0),
                    )
                    .child(
                        Button::new(commit_push_label)
                            .variant(ButtonVariant::Submit)
                            .control_size(ControlSize::Regular)
                            .disabled(busy)
                            .on_press(move |s: &mut UiState| {
                                start_agent_commit(s, &push_asid, true, staged_only)
                            })
                            .build(k)
                            .key(format!("git-commit-push-btn-{asid}"))
                            .grow(1.0),
                    ),
            );
    }

    pane
}

fn pull_requests_tab_view(s: &UiState, k: &Kit, asid: &str, repo_url: Option<&str>) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let gp = s.git_panel_for(asid);

    let asid_open = asid.to_string();
    let asid_mine = asid.to_string();
    let asid_all = asid.to_string();
    let mut toolbar = row()
        .key(format!("git-prs-filters-{asid}"))
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(4.0)
        .center_y()
        .child(filter_pill(
            k,
            t("Open"),
            gp.pr_state == "open" && gp.pr_author == "all",
            format!("pr-filter-open-{asid}"),
            move |s| {
                let gp = s.git_panel_mut(&asid_open);
                gp.pr_state = "open";
                gp.pr_author = "all";
                gp.pr_last_auto_load = None;
                s.request_git_prs(&asid_open, 1, false);
            },
        ))
        .child(filter_pill(
            k,
            t("Mine"),
            gp.pr_author == "me",
            format!("pr-filter-mine-{asid}"),
            move |s| {
                let gp = s.git_panel_mut(&asid_mine);
                gp.pr_state = "open";
                gp.pr_author = "me";
                gp.pr_last_auto_load = None;
                s.request_git_prs(&asid_mine, 1, false);
            },
        ))
        .child(filter_pill(
            k,
            t("All"),
            gp.pr_state == "all" && gp.pr_author == "all",
            format!("pr-filter-all-{asid}"),
            move |s| {
                let gp = s.git_panel_mut(&asid_all);
                gp.pr_state = "all";
                gp.pr_author = "all";
                gp.pr_last_auto_load = None;
                s.request_git_prs(&asid_all, 1, false);
            },
        ))
        .child(el().grow(1.0));

    if let Some(url) = gp.pr_repo_url.as_deref().or(repo_url) {
        let host = GitRemoteHost::detect(url);
        if host != GitRemoteHost::Remote {
            let cur_branch = gp.overview.as_ref().and_then(|o| o.branch.as_deref());
            let pr_url = host.pr_url(url, cur_branch);
            toolbar = toolbar.child(small_btn(
                k,
                t("New PR"),
                ButtonVariant::GhostMuted,
                format!("git-prs-new-{asid}"),
                move |_| crate::platform::shell::open_url(&pr_url),
            ));
        }
    }
    let refresh_asid = asid.to_string();
    toolbar = toolbar.child(
        IconButton::new(&icons::REFRESH)
            .variant(IconButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .label(t("Refresh"))
            .help(t("Refresh"))
            .on_press(move |s: &mut UiState| {
                s.git_panel_mut(&refresh_asid).pr_last_auto_load = None;
                s.request_git_prs(&refresh_asid, 1, true);
            })
            .build(k)
            .key(format!("git-prs-refresh-{asid}")),
    );

    let mut body = Vec::new();
    if gp.pr_loading && gp.prs.is_empty() {
        body.push(
            text(t("Loading pull requests…"))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    } else if gp.pr_supported == Some(false) {
        let msg = gp
            .pr_reason
            .clone()
            .unwrap_or_else(|| tr(language, "PR listing unavailable for this repository."));
        body.push(text(msg).font(k.ty.small).color(k.c.text_faint));
        if let Some(url) = gp.pr_repo_url.as_deref().or(repo_url) {
            let host = GitRemoteHost::detect(url);
            let prs_url = host.pr_url(url, None);
            body.push(row().child(small_btn(
                k,
                t("Open PRs in browser"),
                ButtonVariant::Outline,
                format!("git-prs-open-web-{asid}"),
                move |_| crate::platform::shell::open_url(&prs_url),
            )));
        }
    } else if gp.prs.is_empty() {
        body.push(
            text(t("No matching pull requests"))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    } else {
        for pr in &gp.prs {
            let state_label = if pr.draft {
                "Draft"
            } else {
                match pr.state.as_str() {
                    "merged" => "Merged",
                    "closed" => "Closed",
                    _ => "Open",
                }
            };
            let state_variant = if pr.draft {
                BadgeVariant::Subtle
            } else if pr.state == "open" {
                BadgeVariant::Accent
            } else {
                BadgeVariant::Subtle
            };
            let open_url = pr.url.clone();
            let checkout_asid = asid.to_string();
            let pr_num = pr.number;
            let mut top_row = row()
                .w_full()
                .gap(6.0)
                .center_y()
                .child(
                    text(format!("#{}", pr.number))
                        .font(k.ty.mono)
                        .color(k.c.text_accent),
                )
                .child(Badge::new(state_label).variant(state_variant).build(k));
            if let Some(ci) = pr.checks_status.as_deref() {
                let dot_color = match ci {
                    "success" => k.c.success.fg,
                    "failure" => k.c.danger.fg,
                    _ => k.c.warning.fg,
                };
                top_row = top_row.child(el().size(6.0, 6.0).radius(3.0).fill(dot_color));
            }
            top_row = top_row
                .child(el().grow(1.0))
                .child(
                    IconButton::new(&parts::glyphs::OPEN)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .label(t("Open"))
                        .help(t("Open"))
                        .on_press(move |_: &mut UiState| {
                            crate::platform::shell::open_url(&open_url)
                        })
                        .build(k)
                        .key(format!("pr-open-{asid}-{}", pr.number)),
                )
                .child(small_btn(
                    k,
                    t("Checkout"),
                    ButtonVariant::Ghost,
                    format!("pr-co-{asid}-{}", pr.number),
                    move |s| {
                        let mode = {
                            let gp = s.git_panel_mut(&checkout_asid);
                            gp.busy_action = Some("checkout".into());
                            gp.diff_mode.as_str().to_string()
                        };
                        s.send(Command::VcsCheckout {
                            asid: AgentSessionId(checkout_asid.clone()),
                            branch: None,
                            pr_number: Some(pr_num),
                            mode,
                        });
                    },
                ));

            let mut meta_parts = Vec::new();
            if !pr.head_branch.is_empty() && !pr.base_branch.is_empty() {
                meta_parts.push(format!("{} → {}", pr.head_branch, pr.base_branch));
            }
            if !pr.author.is_empty() {
                meta_parts.push(format!("@{}", pr.author));
            }
            let card = sub_card(k, format!("pr-{asid}-{}", pr.number))
                .child(top_row)
                .child(
                    text(pr.title.clone())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate(),
                );
            let card = if !meta_parts.is_empty() {
                card.child(
                    text(meta_parts.join(" · "))
                        .font(k.ty.small)
                        .color(k.c.text_faint)
                        .truncate(),
                )
            } else {
                card
            };
            body.push(card);
        }

        if gp.pr_has_more {
            let next_page = gp.pr_page.saturating_add(1).max(2);
            let more_asid = asid.to_string();
            let label = if gp.pr_loading {
                t("Loading…")
            } else {
                t("Load more PRs")
            };
            body.push(
                Button::new(label)
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .disabled(gp.pr_loading)
                    .on_press(move |s: &mut UiState| {
                        s.git_panel_mut(&more_asid).pr_last_auto_load = Some(Instant::now());
                        s.request_git_prs(&more_asid, next_page, false);
                    })
                    .build(k)
                    .key(format!("git-prs-load-more-{asid}"))
                    .w_full(),
            );
        }
    }

    let scroll_asid = asid.to_string();
    let scroll = col()
        .key(format!("git-tab-scroll-{asid}-prs"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pt(2.0)
        .pb(10.0)
        .gap(6.0)
        .children(body)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_at_bottom(move |s: &mut UiState, at| {
            if !at || scroll_asid.is_empty() {
                return;
            }
            if let Some(next_page) = s
                .git_panel_mut(&scroll_asid)
                .next_pr_auto_load_page(Instant::now())
            {
                s.request_git_prs(&scroll_asid, next_page, false);
            }
        })
        .scroll_bar(k);

    col()
        .key(format!("git-prs-card-{asid}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(toolbar)
        .child(scroll)
}

fn commits_tab_view(s: &UiState, k: &Kit, asid: &str, has_gateway_ops: bool) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let gp = s.git_panel_for(asid);

    let refresh_asid = asid.to_string();
    let mut toolbar = row()
        .key(format!("git-commits-toolbar-{asid}"))
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(6.0)
        .center_y()
        .child(
            text(t("Recent Commits"))
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(el().grow(1.0));
    if has_gateway_ops {
        toolbar = toolbar.child(
            IconButton::new(&icons::REFRESH)
                .variant(IconButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .label(t("Refresh"))
                .help(t("Refresh"))
                .on_press(move |s: &mut UiState| {
                    s.git_panel_mut(&refresh_asid).commits_last_auto_load = None;
                    s.request_git_commits(&refresh_asid, 0);
                })
                .build(k)
                .key(format!("git-commits-refresh-{asid}")),
        );
    }

    let mut body = Vec::new();
    if (gp.commits_loading || (!has_gateway_ops && gp.overview_loading)) && gp.commits.is_empty() {
        body.push(
            text(t("Loading commits…"))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    } else if gp.commits.is_empty() {
        body.push(
            text(t("No commits yet"))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    } else {
        for c in &gp.commits {
            let rel = format_relative_time(c.timestamp_ms);
            let meta = if rel.is_empty() {
                c.author.clone()
            } else {
                format!("{} · {rel}", c.author)
            };
            body.push(
                sub_card(k, format!("commit-{asid}-{}", c.hash))
                    .child(
                        row()
                            .w_full()
                            .gap(6.0)
                            .center_y()
                            .child(
                                text(c.short_hash.clone())
                                    .font(k.ty.mono)
                                    .color(k.c.text_accent),
                            )
                            .child(
                                text(c.subject.clone())
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base)
                                    .truncate()
                                    .grow(1.0)
                                    .shrink()
                                    .min_w(0.0),
                            ),
                    )
                    .child(text(meta).font(k.ty.small).color(k.c.text_faint).truncate()),
            );
        }
        if gp.commits_has_more {
            let next_offset = gp.commits_offset;
            let more_asid = asid.to_string();
            body.push(
                Button::new(if gp.commits_loading {
                    t("Loading…")
                } else {
                    t("Load more commits")
                })
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .disabled(gp.commits_loading)
                .on_press(move |s: &mut UiState| {
                    s.git_panel_mut(&more_asid).commits_last_auto_load = Some(Instant::now());
                    s.request_git_commits(&more_asid, next_offset);
                })
                .build(k)
                .key(format!("git-commits-more-{asid}"))
                .w_full(),
            );
        }
    }

    let scroll_asid = asid.to_string();
    let scroll = col()
        .key(format!("git-tab-scroll-{asid}-commits"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pt(2.0)
        .pb(10.0)
        .gap(6.0)
        .children(body)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_at_bottom(move |s: &mut UiState, at| {
            if !at || scroll_asid.is_empty() || !has_gateway_ops {
                return;
            }
            if let Some(next_offset) = s
                .git_panel_mut(&scroll_asid)
                .next_commits_auto_load_offset(Instant::now())
            {
                s.request_git_commits(&scroll_asid, next_offset);
            }
        })
        .scroll_bar(k);

    col()
        .key(format!("git-commits-card-{asid}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(toolbar)
        .child(scroll)
}

fn worktrees_tab_view(
    s: &UiState,
    k: &Kit,
    asid: &str,
    worktrees: &[WorktreeRow],
    agent: &str,
    dir: &str,
) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let gp = s.git_panel_for(asid);
    let total = worktrees.len();

    let mut body = Vec::new();
    if worktrees.is_empty() {
        body.push(
            text(t("No linked worktrees"))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    } else {
        for w in worktrees.iter().take(gp.worktrees_limit) {
            let dir_path = PathBuf::from(&w.directory);
            let mut actions = row().gap(4.0).center_y().child(small_btn(
                k,
                t("Terminal"),
                ButtonVariant::GhostMuted,
                format!("term-wt-{asid}-{}", w.directory),
                move |s| {
                    s.term_new_tab_in(dir_path.clone(), None);
                },
            ));
            if !w.is_root() && !agent.is_empty() && !dir.is_empty() {
                let (a, project, worktree) =
                    (agent.to_string(), dir.to_string(), w.directory.clone());
                let confirm_key = format!("rm-wt:{}", w.directory);
                actions = actions.child(confirm_btn(
                    s,
                    k,
                    asid,
                    confirm_key,
                    (t("Remove"), t("Confirm")),
                    ButtonVariant::GhostMuted,
                    format!("rmw-{asid}-{}", w.directory),
                    move |s| {
                        s.worktrees.retain(|x| x.directory != worktree);
                        s.send(Command::RemoveWorktree {
                            agent: a.clone(),
                            project: project.clone(),
                            worktree: worktree.clone(),
                        });
                    },
                ));
            }
            let strategy = w
                .strategy
                .clone()
                .filter(|st| !st.is_empty())
                .unwrap_or_else(|| tr(language, "root"));
            body.push(
                sub_card(k, format!("wt-{asid}-{}", w.directory))
                    .child(
                        row()
                            .w_full()
                            .gap(6.0)
                            .center_y()
                            .child(Badge::new(strategy).variant(BadgeVariant::Subtle).build(k))
                            .child(el().grow(1.0))
                            .child(actions),
                    )
                    .child(
                        text(short_path(&w.directory))
                            .font(k.ty.mono)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            );
        }

        if total > gp.worktrees_limit {
            let more_count = total - gp.worktrees_limit;
            let more_asid = asid.to_string();
            let all_asid = asid.to_string();
            body.push(
                row()
                    .w_full()
                    .pt(2.0)
                    .gap(6.0)
                    .child(
                        small_btn(
                            k,
                            &format!("{} ({more_count})", t("Show more")),
                            ButtonVariant::Ghost,
                            format!("git-wt-more-{asid}"),
                            move |s| {
                                let gp = s.git_panel_mut(&more_asid);
                                gp.worktrees_limit = gp
                                    .worktrees_limit
                                    .saturating_add(WORKTREES_PAGE_STEP)
                                    .min(total);
                                gp.worktrees_last_auto_load = Some(Instant::now());
                            },
                        )
                        .grow(1.0),
                    )
                    .child(small_btn(
                        k,
                        t("Show all"),
                        ButtonVariant::GhostMuted,
                        format!("git-wt-all-{asid}"),
                        move |s| {
                            let gp = s.git_panel_mut(&all_asid);
                            gp.worktrees_limit = total;
                            gp.worktrees_last_auto_load = Some(Instant::now());
                        },
                    )),
            );
        }
    }

    let scroll_asid = asid.to_string();
    let scroll = col()
        .key(format!("git-tab-scroll-{asid}-worktrees"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .py(8.0)
        .gap(6.0)
        .children(body)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_at_bottom(move |s: &mut UiState, at| {
            if !at || scroll_asid.is_empty() || total == 0 {
                return;
            }
            s.git_panel_mut(&scroll_asid)
                .maybe_load_more_worktrees(total, Instant::now());
        })
        .scroll_bar(k);

    col()
        .key(format!("git-worktrees-card-{asid}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(scroll)
}

/// Render the Git Workbench for a specific session `asid`.
/// When `inline == true`, renders without the Target Session Bar (used inside a tile drawer).
pub(crate) fn view_for_session(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    asid: &str,
    inline: bool,
) -> El {
    let language = s.cfg.general.language;
    let t = |en: &'static str| tr_ref(language, en);
    let info = (!asid.is_empty()).then(|| s.session_by_id(asid)).flatten();
    let cwd = info.and_then(|i| i.directory.clone());
    let agent_id = info.map(|i| i.agent_id.clone()).unwrap_or_default();
    let comp = (!asid.is_empty())
        .then(|| s.computer_of_session(asid))
        .flatten()
        .unwrap_or_else(|| s.current_computer().to_string());
    let is_remote = UiState::is_remote_computer_id(&comp);
    let gp = s.git_panel_for(asid);

    let local_branch_fallback = (!is_remote)
        .then(|| cwd.as_ref().and_then(|c| s.branches.get(c)))
        .flatten();

    let is_repo = match gp.overview.as_ref() {
        Some(ov) => ov.is_repo,
        None => {
            if gp.files.is_repo && !gp.files.files.is_empty() {
                true
            } else {
                local_branch_fallback.is_some_and(|b| b.current.is_some())
            }
        }
    };

    let refresh_asid = asid.to_string();
    let refresh_btn = IconButton::new(&icons::REFRESH)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .label(t("Refresh"))
        .help(t("Refresh"))
        .on_press(move |s: &mut UiState| s.refresh_git_panel_for(&refresh_asid, true))
        .build(k)
        .key(format!("git-refresh-btn-{asid}"));

    let mut root = col()
        .key(if inline {
            format!("git-panel-inline-{asid}")
        } else {
            "git-panel".to_string()
        })
        .w_full()
        .h_full()
        .min_h(0.0);
    if !inline {
        root = root.child(target_session_bar(s, k, layer, "git"));
    }

    if asid.is_empty() {
        return root.child(col().w_full().grow(1.0).min_h(0.0).px(12.0).py(12.0).child(
            section_card(
                k,
                "git-no-session-card",
                &icons::BRANCH,
                "Git",
                None,
                Vec::new(),
                vec![
                        text(t("No session selected"))
                            .font(k.ty.ui_medium)
                            .color(k.c.text_muted),
                        text(t(
                            "Open a session to inspect its branch, diffs, and pull requests.",
                        ))
                        .font(k.ty.small)
                        .color(k.c.text_faint),
                    ],
            ),
        ));
    }

    if !is_repo && !gp.overview_loading {
        let cwd_path = cwd.as_ref().map(PathBuf::from);
        let init_btn = small_btn(
            k,
            t("Initialize Git in Terminal"),
            ButtonVariant::Outline,
            format!("git-init-term-{asid}"),
            move |s| {
                let dir = cwd_path.clone().unwrap_or_else(|| s.terminal_cwd());
                s.term_new_tab_in(dir, Some("git init && git status\n".into()));
            },
        );
        let mut body = Vec::new();
        if let Some(dir) = &cwd {
            body.push(
                text(short_path(dir))
                    .font(k.ty.mono)
                    .color(k.c.text_muted)
                    .truncate(),
            );
        }
        body.push(
            text(t("This folder is not a git checkout."))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
        if let Some(err) = gp.overview_error.as_deref().filter(|_| is_remote) {
            body.push(text(err.to_string()).font(k.ty.small).color(k.c.text_faint));
        }
        body.push(row().pt(2.0).child(init_btn));
        return root.child(col().w_full().grow(1.0).min_h(0.0).px(12.0).py(12.0).child(
            section_card(
                k,
                format!("git-no-repo-card-{asid}"),
                &icons::BRANCH,
                t("No repository"),
                None,
                vec![refresh_btn],
                body,
            ),
        ));
    }

    // ---- 1. Pinned Repository & Sync Header (2 compact rows) ----
    let cur_branch = gp
        .overview
        .as_ref()
        .and_then(|o| o.branch.clone())
        .or_else(|| local_branch_fallback.and_then(|b| b.current.clone()))
        .unwrap_or_else(|| "HEAD".into());
    let local_branches: Vec<String> = gp
        .overview
        .as_ref()
        .map(|o| o.local_branches.clone())
        .filter(|v| !v.is_empty())
        .or_else(|| local_branch_fallback.map(|b| b.local.clone()))
        .unwrap_or_default();
    let remote_url = gp
        .overview
        .as_ref()
        .and_then(|o| o.remote_url.clone())
        .or_else(|| local_branch_fallback.and_then(|b| b.remote_url.clone()));
    let upstream = gp.overview.as_ref().and_then(|o| o.upstream.as_deref());
    let ahead = gp.overview.as_ref().map_or(0, |o| o.ahead);
    let behind = gp.overview.as_ref().map_or(0, |o| o.behind);
    let has_gateway_ops = gp.overview.is_some();

    let cwd_path = cwd.as_ref().map(PathBuf::from);
    let open_term = IconButton::new(&parts::glyphs::TERMINAL)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Regular)
        .label(t("Terminal"))
        .help(t("Terminal"))
        .on_press(move |s: &mut UiState| {
            let dir = cwd_path.clone().unwrap_or_else(|| s.terminal_cwd());
            s.term_new_tab_in(dir, Some("git status\n".into()));
        })
        .build(k)
        .key(format!("git-open-term-{asid}"))
        .size(28.0, 28.0);

    let mut top_bar = row()
        .w_full()
        .gap(4.0)
        .center_y()
        .child(
            branch_switcher_dropdown(
                s,
                k,
                layer,
                asid,
                &cur_branch,
                &local_branches,
                upstream,
                has_gateway_ops,
                cwd.as_deref(),
            )
            .grow(1.0)
            .shrink()
            .min_w(0.0),
        )
        .child(open_term);

    if let Some(url) = remote_url.as_deref() {
        let repo_view_url = url.to_string();
        top_bar = top_bar.child(
            IconButton::new(&icons::OPEN_EXTERNAL)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .label(t("Repo"))
                .help(t("Repo"))
                .on_press(move |_: &mut UiState| crate::platform::shell::open_url(&repo_view_url))
                .build(k)
                .key(format!("git-view-repo-{asid}"))
                .size(28.0, 28.0),
        );
    }
    top_bar = top_bar.child(refresh_btn.size(28.0, 28.0));

    let mut repo_section = col()
        .key(format!("git-branch-card-{asid}"))
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .child(top_bar);

    if has_gateway_ops {
        let busy = gp.busy_action.is_some();
        let pull_label = if behind > 0 {
            format!("{} ↓{behind}", t("Pull"))
        } else {
            t("Pull").to_string()
        };
        let push_label = if ahead > 0 {
            format!("{} ↑{ahead}", t("Push"))
        } else {
            t("Push").to_string()
        };
        let mut sync_strip = row()
            .w_full()
            .px(2.0)
            .py(2.0)
            .gap(2.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01.alpha(0.55))
            .border(1.0, k.c.border_muted);
        for (action_id, label, emphasize) in [
            ("fetch", t("Fetch").to_string(), false),
            ("pull", pull_label, behind > 0),
            ("push", push_label, ahead > 0),
        ] {
            let a_asid = asid.to_string();
            let act = action_id.to_string();
            sync_strip = sync_strip.child(
                Button::new(label)
                    .variant(if emphasize {
                        ButtonVariant::Neutral
                    } else {
                        ButtonVariant::Ghost
                    })
                    .control_size(ControlSize::Small)
                    .disabled(busy)
                    .on_press(move |s: &mut UiState| {
                        let mode = {
                            let gp = s.git_panel_mut(&a_asid);
                            gp.busy_action = Some(act.clone());
                            gp.diff_mode.as_str().to_string()
                        };
                        s.send(Command::VcsSync {
                            asid: AgentSessionId(a_asid.clone()),
                            action: act.clone(),
                            mode,
                        });
                    })
                    .build(k)
                    .key(format!("git-sync-{asid}-{action_id}"))
                    .h(24.0)
                    .grow(1.0),
            );
        }
        repo_section = repo_section.child(sync_strip);
    }

    if let Some(err) = gp.overview_error.as_deref() {
        repo_section =
            repo_section.child(text(err.to_string()).font(k.ty.small).color(k.c.text_faint));
    }

    // ---- 2. Shared Data & 4-Tab Bar ----
    let files_list: Vec<GitChangedFile> = if !gp.files.files.is_empty() || gp.overview.is_some() {
        gp.files.files.clone()
    } else if s.selected.as_deref() == Some(asid) {
        s.diff_stat
            .paths
            .iter()
            .map(|p| GitChangedFile {
                path: p.path.clone(),
                old_path: None,
                status: "modified".into(),
                staged: false,
                unstaged: true,
                binary: false,
                added: Some(p.added as u64),
                removed: Some(p.removed as u64),
            })
            .collect()
    } else {
        Vec::new()
    };

    let worktrees = gp
        .overview
        .as_ref()
        .filter(|o| !o.worktrees.is_empty())
        .map(|o| o.worktrees.as_slice())
        .unwrap_or(&s.worktrees);
    let linked_worktrees = worktrees.iter().filter(|w| !w.is_root()).count();

    let changes_count = (!files_list.is_empty()).then(|| files_list.len().to_string());
    let prs_count = (!gp.prs.is_empty()).then(|| {
        if gp.pr_has_more {
            format!("{}+", gp.prs.len())
        } else {
            gp.prs.len().to_string()
        }
    });
    let commits_count = (!gp.commits.is_empty()).then(|| {
        if gp.commits_has_more {
            format!("{}+", gp.commits.len())
        } else {
            gp.commits.len().to_string()
        }
    });
    let worktrees_count = (linked_worktrees > 0).then(|| linked_worktrees.to_string());

    let tab_asid_changes = asid.to_string();
    let tab_asid_prs = asid.to_string();
    let tab_asid_commits = asid.to_string();
    let tab_asid_worktrees = asid.to_string();

    let tab_bar = row()
        .key(format!("git-tabs-{asid}"))
        .w_full()
        .px(8.0)
        .gap(2.0)
        .center_y()
        .child(git_tab_button(
            k,
            t("Changes"),
            changes_count,
            gp.active_tab == GitPanelTab::Changes,
            format!("git-tab-changes-{asid}"),
            move |s| {
                s.git_panel_mut(&tab_asid_changes).active_tab = GitPanelTab::Changes;
            },
        ))
        .child(git_tab_button(
            k,
            t("PRs"),
            prs_count,
            gp.active_tab == GitPanelTab::PullRequests,
            format!("git-tab-prs-{asid}"),
            move |s| {
                let should_load = {
                    let gp = s.git_panel_mut(&tab_asid_prs);
                    gp.active_tab = GitPanelTab::PullRequests;
                    gp.pr_supported.is_none() && !gp.pr_loading
                };
                if should_load {
                    s.request_git_prs(&tab_asid_prs, 1, false);
                }
            },
        ))
        .child(git_tab_button(
            k,
            t("Commits"),
            commits_count,
            gp.active_tab == GitPanelTab::Commits,
            format!("git-tab-commits-{asid}"),
            move |s| {
                let should_load = {
                    let gp = s.git_panel_mut(&tab_asid_commits);
                    gp.active_tab = GitPanelTab::Commits;
                    gp.commits.is_empty() && !gp.commits_loading && gp.overview.is_some()
                };
                if should_load {
                    s.request_git_commits(&tab_asid_commits, 0);
                }
            },
        ))
        .child(git_tab_button(
            k,
            t("Worktrees"),
            worktrees_count,
            gp.active_tab == GitPanelTab::Worktrees,
            format!("git-tab-worktrees-{asid}"),
            move |s| {
                s.git_panel_mut(&tab_asid_worktrees).active_tab = GitPanelTab::Worktrees;
            },
        ));

    // ---- 3. Active Tab Content (Independent Scroll + Auto Load-More) ----
    let tab_content = match gp.active_tab {
        GitPanelTab::Changes => changes_tab_view(s, k, asid, &files_list, has_gateway_ops),
        GitPanelTab::PullRequests => pull_requests_tab_view(s, k, asid, remote_url.as_deref()),
        GitPanelTab::Commits => commits_tab_view(s, k, asid, has_gateway_ops),
        GitPanelTab::Worktrees => worktrees_tab_view(
            s,
            k,
            asid,
            worktrees,
            &agent_id,
            cwd.as_deref().unwrap_or(""),
        ),
    };

    root.child(repo_section)
        .child(el().w_full().h(1.0).fill(k.c.border_muted).a11y_hidden())
        .child(tab_bar)
        .child(el().w_full().h(1.0).fill(k.c.border_muted).a11y_hidden())
        .child(tab_content)
}

/// Render the standalone top-level Git Workbench plugin panel.
pub fn view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let asid = s.panel_target_asid().unwrap_or_default().to_string();
    view_for_session(s, k, layer, &asid, false)
}

pub(crate) const COMMITS_LIMIT: usize = COMMITS_PAGE_SIZE;
pub(crate) const PRS_LIMIT: u32 = PRS_PAGE_SIZE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_pagination_appends_deduped_pages_and_resets_on_filter_mismatch() {
        let mut gp = GitPanelState {
            target_asid: Some("ses-1".into()),
            pr_state: "open",
            pr_author: "all",
            pr_loading: true,
            ..Default::default()
        };
        gp.apply_prs(
            "ses-1",
            "open",
            "all",
            false,
            Ok(GitPrsPage {
                host: "github".into(),
                supported: true,
                reason: None,
                repo_url: Some("https://github.com/org/repo".into()),
                items: vec![GitPrRow {
                    number: 10,
                    title: "First PR".into(),
                    state: "open".into(),
                    draft: false,
                    url: "https://github.com/org/repo/pull/10".into(),
                    author: "alice".into(),
                    head_branch: "feat-a".into(),
                    base_branch: "main".into(),
                    updated_at: String::new(),
                    checks_status: Some("success".into()),
                }],
                page: 1,
                next_page: Some(2),
                has_more: true,
            }),
        );
        assert_eq!(gp.prs.len(), 1);
        assert!(gp.pr_has_more);
        assert_eq!(gp.pr_page, 1);

        gp.apply_prs(
            "ses-1",
            "open",
            "all",
            true,
            Ok(GitPrsPage {
                host: "github".into(),
                supported: true,
                reason: None,
                repo_url: Some("https://github.com/org/repo".into()),
                items: vec![
                    GitPrRow {
                        number: 10,
                        title: "First PR".into(),
                        state: "open".into(),
                        draft: false,
                        url: "https://github.com/org/repo/pull/10".into(),
                        author: "alice".into(),
                        head_branch: "feat-a".into(),
                        base_branch: "main".into(),
                        updated_at: String::new(),
                        checks_status: None,
                    },
                    GitPrRow {
                        number: 9,
                        title: "Second PR".into(),
                        state: "open".into(),
                        draft: true,
                        url: "https://github.com/org/repo/pull/9".into(),
                        author: "bob".into(),
                        head_branch: "feat-b".into(),
                        base_branch: "main".into(),
                        updated_at: String::new(),
                        checks_status: None,
                    },
                ],
                page: 2,
                next_page: None,
                has_more: false,
            }),
        );
        assert_eq!(gp.prs.len(), 2);
        assert!(!gp.pr_has_more);
        assert_eq!(gp.pr_page, 2);

        gp.pr_author = "me";
        gp.apply_prs("ses-1", "open", "all", false, Ok(GitPrsPage::default()));
        assert_eq!(gp.prs.len(), 2);
    }

    #[test]
    fn auto_load_more_paginates_files_and_worktrees_with_cooldown() {
        let mut gp = GitPanelState::default();
        assert_eq!(gp.active_tab, GitPanelTab::Changes);
        assert_eq!(gp.files_limit, INITIAL_FILES_LIMIT);
        assert_eq!(gp.worktrees_limit, INITIAL_WORKTREES_LIMIT);

        let t0 = Instant::now();
        assert!(gp.maybe_load_more_files(60, t0));
        assert_eq!(gp.files_limit, INITIAL_FILES_LIMIT + FILES_PAGE_STEP);

        // Cooldown blocks immediate re-trigger on consecutive frames.
        assert!(!gp.maybe_load_more_files(60, t0 + Duration::from_millis(50)));

        // After cooldown, caps cleanly at total and stops.
        let t1 = t0 + LOCAL_AUTO_LOAD_COOLDOWN + Duration::from_millis(10);
        assert!(gp.maybe_load_more_files(60, t1));
        assert_eq!(gp.files_limit, 60);
        assert!(!gp.maybe_load_more_files(60, t1 + Duration::from_secs(1)));

        assert!(gp.maybe_load_more_worktrees(85, t0));
        assert_eq!(
            gp.worktrees_limit,
            INITIAL_WORKTREES_LIMIT + WORKTREES_PAGE_STEP
        );
        assert!(!gp.maybe_load_more_worktrees(85, t0 + Duration::from_millis(50)));
        assert!(gp.maybe_load_more_worktrees(85, t1));
        assert_eq!(
            gp.worktrees_limit,
            INITIAL_WORKTREES_LIMIT + WORKTREES_PAGE_STEP * 2
        );
    }

    #[test]
    fn commits_and_prs_auto_load_guard_loading_and_cooldown() {
        let mut gp = GitPanelState {
            target_asid: Some("ses-1".into()),
            ..Default::default()
        };
        let t0 = Instant::now();
        assert_eq!(gp.next_commits_auto_load_offset(t0), None);
        assert_eq!(gp.next_pr_auto_load_page(t0), None);

        gp.apply_commits(
            "ses-1",
            false,
            Ok(GitCommitsPage {
                items: vec![GitCommitRow {
                    hash: "aaaa".into(),
                    short_hash: "aaaa".into(),
                    subject: "init".into(),
                    author: "ryu".into(),
                    timestamp_ms: 0,
                }],
                offset: 0,
                next_offset: Some(1),
                has_more: true,
            }),
        );
        assert_eq!(gp.next_commits_auto_load_offset(t0), Some(1));
        assert_eq!(
            gp.next_commits_auto_load_offset(t0 + Duration::from_millis(100)),
            None
        );
        gp.commits_loading = true;
        assert_eq!(
            gp.next_commits_auto_load_offset(t0 + Duration::from_secs(2)),
            None
        );
        gp.commits_loading = false;
        assert_eq!(
            gp.next_commits_auto_load_offset(t0 + Duration::from_secs(2)),
            Some(1)
        );
    }

    #[test]
    fn commit_buttons_emit_background_vcs_agent_commit_without_touching_session_or_composer() {
        use crate::config::Language;
        use crate::model::inbox::Update;
        use muqun_gateway::agents::{AgentSessionInfo, AgentSessionStatus, ModelRef};

        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.general.language = Language::ZhCn;
        let expected_model = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-5.4".into(),
            variant: Some("high".into()),
        };
        s.sessions.push(AgentSessionInfo {
            asid: AgentSessionId("ses-git-1".into()),
            agent_id: "codex".into(),
            backend_session_id: String::new(),
            title: "Git test session".into(),
            mode: None,
            model: Some(expected_model.clone()),
            status: AgentSessionStatus::Idle,
            runtime: None,
            context_usage: None,
            git_info: None,
            agent_name: None,
            agent_role: None,
            directory: Some("/tmp/demo-repo".into()),
            cost: None,
            tokens: None,
            limit: None,
            parent_id: None,
            project_id: None,
            outcome: None,
            error: None,
            revert: None,
            fork: None,
            time_idle: None,
            time_viewed: None,
            deleted: false,
            updated_ms: 1,
        });
        s.selected = Some("other-session".into());
        s.mode = Mode::Tasks;
        s.draft = super::super::composer::fresh("unsent draft stays intact");
        while rx.try_recv().is_ok() {}

        // 1. Commit (all current changes)
        start_agent_commit(&mut s, "ses-git-1", false, false);
        assert_eq!(
            s.git_panel_for("ses-git-1").busy_action.as_deref(),
            Some("commit")
        );
        // Never touches composer, pending_submit, echoes, selection, or mode!
        assert!(s.pending_submit.is_none());
        assert_eq!(s.draft.text, "unsent draft stays intact");
        assert!(s.echoes_of("ses-git-1").is_empty());
        assert_eq!(s.selected.as_deref(), Some("other-session"));
        assert_eq!(s.mode, Mode::Tasks);

        let cmds1: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !cmds1
                .iter()
                .any(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. }))),
            "Commit must never submit a prompt into the conversation"
        );
        let cmd1 = cmds1
            .into_iter()
            .find(|c| matches!(c, Command::VcsAgentCommit { .. }))
            .expect("VcsAgentCommit command for Commit");
        match cmd1 {
            Command::VcsAgentCommit {
                asid,
                agent,
                cwd,
                model,
                stage_all,
                push,
                mode,
                language,
            } => {
                assert_eq!(asid.0, "ses-git-1");
                assert_eq!(agent, "codex");
                assert_eq!(cwd, "/tmp/demo-repo");
                assert_eq!(model, Some(expected_model.clone()));
                assert!(stage_all);
                assert!(!push);
                assert_eq!(mode, "working");
                assert_eq!(language, Language::ZhCn);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Duplicate clicks while busy are ignored.
        start_agent_commit(&mut s, "ses-git-1", true, true);
        assert!(rx.try_recv().is_err());

        // VcsActionResult clears busy_action.
        s.apply_updates(vec![Update::VcsActionResult {
            asid: "ses-git-1".into(),
            action: "commit".into(),
            result: Ok("Committed abc1234".into()),
        }]);
        assert!(s.git_panel_for("ses-git-1").busy_action.is_none());

        // 2. Commit & Push (staged subset only, English locale)
        s.cfg.general.language = Language::En;
        start_agent_commit(&mut s, "ses-git-1", true, true);
        assert_eq!(
            s.git_panel_for("ses-git-1").busy_action.as_deref(),
            Some("commit_push")
        );
        let cmds2: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(!cmds2
            .iter()
            .any(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. }))));
        let cmd2 = cmds2
            .into_iter()
            .find(|c| matches!(c, Command::VcsAgentCommit { .. }))
            .expect("VcsAgentCommit command for Commit & Push");
        match cmd2 {
            Command::VcsAgentCommit {
                asid,
                agent,
                cwd,
                model,
                stage_all,
                push,
                mode,
                language,
            } => {
                assert_eq!(asid.0, "ses-git-1");
                assert_eq!(agent, "codex");
                assert_eq!(cwd, "/tmp/demo-repo");
                assert_eq!(model, Some(expected_model));
                assert!(!stage_all);
                assert!(push);
                assert_eq!(mode, "working");
                assert_eq!(language, Language::En);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(s.pending_submit.is_none());
        assert!(s.echoes_of("ses-git-1").is_empty());
        assert_eq!(s.draft.text, "unsent draft stays intact");
        assert_eq!(s.mode, Mode::Tasks);

        s.apply_updates(vec![Update::VcsActionResult {
            asid: "ses-git-1".into(),
            action: "commit_push".into(),
            result: Ok("Committed def5678 · Pushed".into()),
        }]);
        assert!(s.git_panel_for("ses-git-1").busy_action.is_none());
    }
}
