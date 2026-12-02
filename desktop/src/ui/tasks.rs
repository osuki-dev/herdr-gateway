//! The Tasks page: every delegation and command across this computer and
//! the linked ones, as a table with a detail pane. Filter by state and
//! computer, delegate a new goal, open a task's session, confirm a paused
//! one done or cancel one, from the pointer or the keyboard.

use std::collections::HashMap;

use rune::{col, el, row, text, El, TextEdit, Tx};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Keybind, Kit, Menu,
    MenuItem, ScrollBar, TextInput,
};

use super::copy::{tr, tr_ref};
use super::inbox::keyed;
use super::keymap::Action;
use super::UiState;
use crate::config::Language;
use crate::hub::{TaskRow, TaskStep};
use crate::model::commands::Command;

/// The page's selection, filters, and the histories read so far.
#[derive(Debug, Default)]
pub struct TasksView {
    pub pick: Option<String>,
    pub filter: Filter,
    /// `None`: every computer; `Some(None)`: this one; `Some(Some(name))`:
    /// a linked one.
    pub machine: Option<Option<String>>,
    /// The task Cancel was pressed once for: the next press cancels it.
    pub arm_cancel: Option<String>,
    /// The task Clean worktree was pressed once for: the next press confirms.
    pub arm_clean_wt: Option<String>,
    pub history: HashMap<String, Vec<TaskStep>>,
    /// Why the list could not be read, until it next is.
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Active,
    Paused,
    Done,
    Stopped,
}

impl Filter {
    const ALL: [Filter; 5] = [
        Filter::All,
        Filter::Active,
        Filter::Paused,
        Filter::Done,
        Filter::Stopped,
    ];

    fn word(self, language: Language) -> &'static str {
        match self {
            Filter::All => tr_ref(language, "All"),
            Filter::Active => tr_ref(language, "Active"),
            Filter::Paused => tr_ref(language, "Paused"),
            Filter::Done => tr_ref(language, "Done"),
            Filter::Stopped => tr_ref(language, "Stopped"),
        }
    }

    fn keeps(self, state: &str) -> bool {
        match self {
            Filter::All => true,
            Filter::Active => matches!(state, "queued" | "dispatching" | "working"),
            Filter::Paused => matches!(state, "waiting" | "idle_unconfirmed"),
            Filter::Done => state == "done",
            Filter::Stopped => matches!(state, "failed" | "cancelled"),
        }
    }
}

/// A task's state in the App's words (`taskStateWord`).
fn state_word(language: Language, state: &str) -> String {
    let t = |en| tr(language, en);
    match state {
        "queued" => t("Queued"),
        "dispatching" => t("Starting"),
        "working" => t("Working"),
        "waiting" => t("Needs you"),
        "idle_unconfirmed" => t("Paused"),
        "done" => t("Done"),
        "failed" => t("Failed"),
        "cancelled" => t("Cancelled"),
        other => other.replace('_', " "),
    }
}

/// The state's quiet mark: a spinner while it works, else a small dot.
fn state_mark(k: &Kit, state: &str) -> El {
    let color = match state {
        "working" | "dispatching" | "queued" => k.c.text_accent,
        "waiting" | "idle_unconfirmed" => k.c.warning.icon,
        "done" => k.c.success.icon,
        "failed" => k.c.danger.icon,
        _ => k.c.text_faint,
    };
    let mark = if state == "working" {
        crate::ui::art::ActivityMark::Compact.build(k)
    } else {
        el().size(7.0, 7.0).radius(3.5).fill(color)
    };
    row().size(12.0, 12.0).center().child(mark).a11y_hidden()
}

fn state_cell(k: &Kit, language: Language, state: &str) -> El {
    row().gap(6.0).center_y().child(state_mark(k, state)).child(
        text(state_word(language, state))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .truncate()
            .shrink()
            .min_w(0.0),
    )
}

/// Where the task runs: its agent, or the computer a mirror runs on.
fn place(s: &UiState, t: &TaskRow) -> String {
    let language = s.cfg.general.language;
    match (&t.machine, &t.agent_id) {
        (Some(m), _) => format!("→ {m}"),
        (None, Some(a)) => s.agent_name(a),
        (None, None) if t.kind == "command" => tr(language, "Terminal"),
        _ => String::new(),
    }
}

/// How long it has run: to its last update once it ended, to now before.
fn duration(t: &TaskRow, now: u64, language: Language) -> String {
    if t.started_ms == 0 {
        return String::new();
    }
    let end = if t.is_ended() { t.updated_ms } else { now };
    super::running::elapsed(end.saturating_sub(t.started_ms), language)
}

/// The tasks the filters keep, in the gateway's order (newest update first).
fn shown(s: &UiState) -> Vec<&TaskRow> {
    let v = &s.tasks_view;
    s.tasks
        .iter()
        .filter(|t| v.filter.keeps(&t.state))
        .filter(|t| v.machine.as_ref().is_none_or(|m| *m == t.machine))
        .collect()
}

fn current(list: &[&TaskRow], view: &TasksView) -> Option<usize> {
    if list.is_empty() {
        return None;
    }
    Some(
        view.pick
            .as_ref()
            .and_then(|p| list.iter().position(|t| &t.id == p))
            .unwrap_or(0),
    )
}

/// The selected task, as the page shows it.
fn selected(s: &UiState) -> Option<&TaskRow> {
    let list = shown(s);
    current(&list, &s.tasks_view).map(|i| list[i])
}

fn select(s: &mut UiState, id: String) {
    if s.tasks_view.arm_cancel.as_ref() != Some(&id) {
        s.tasks_view.arm_cancel = None;
    }
    if s.tasks_view.arm_clean_wt.as_ref() != Some(&id) {
        s.tasks_view.arm_clean_wt = None;
    }
    s.send(Command::TaskHistory { id: id.clone() });
    s.tasks_view.pick = Some(id);
}

/// Record subagent lineage for a delegated child task that has a bound session.
pub(super) fn remember_task_lineage(s: &mut UiState, task: &TaskRow) {
    let Some(parent_task_id) = task
        .parent_task_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return;
    };
    let Some(child_asid) = task
        .asid
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return;
    };
    let parent_asid = s
        .tasks
        .iter()
        .find(|p| p.id == parent_task_id)
        .and_then(|p| p.asid.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != child_asid)
        .map(str::to_owned);
    let agent = task.agent_id.clone();
    s.remember_subagent_context_with_agent(child_asid, parent_asid.as_deref(), agent.as_deref());
}

/// Record lineage for every child task in `s.tasks` so none leak into the sidebar.
pub(super) fn remember_all_task_lineage(s: &mut UiState) {
    let tasks = s.tasks.clone();
    for task in &tasks {
        remember_task_lineage(s, task);
    }
}

/// A new list arrived: it reads again, and the selected task's history
/// follows it while the page is open.
pub fn listed(s: &mut UiState) {
    remember_all_task_lineage(s);
    s.tasks_view.error = None;
    if s.mode != super::Mode::Tasks {
        return;
    }
    if let Some(id) = selected(s).map(|t| t.id.clone()) {
        s.send(Command::TaskHistory { id });
    }
}

fn cancel(s: &mut UiState, id: &str) {
    s.tasks_view.arm_clean_wt = None;
    if s.tasks_view.arm_cancel.as_deref() == Some(id) {
        s.tasks_view.arm_cancel = None;
        s.send(Command::CancelTask { id: id.to_string() });
    } else {
        s.tasks_view.arm_cancel = Some(id.to_string());
    }
}

fn create(s: &mut UiState) {
    let goal = s.task_goal.text.trim().to_string();
    if goal.is_empty() {
        return;
    }
    s.task_goal = TextEdit::new("");
    s.send(Command::CreateTask {
        goal,
        agent: None,
        cwd: None,
    });
}

fn open_task_terminal(s: &mut UiState, pane_id: Option<&str>, cwd: Option<&str>) {
    let pane_id = pane_id.filter(|p| !p.is_empty());
    let cwd = cwd.filter(|c| !c.is_empty());

    if let Some(pid) = pane_id {
        if let Some(idx) = s.term.tabs.iter().position(|tab| {
            tab.session
                .as_ref()
                .and_then(|sess| sess.terminal_id())
                .as_deref()
                == Some(pid)
        }) {
            s.reveal_terminal_tab(idx);
            return;
        }
    }

    if let Some(dir) = cwd {
        let target = std::path::PathBuf::from(dir);
        if let Some(idx) = s.term.tabs.iter().position(|tab| tab.cwd == target) {
            s.reveal_terminal_tab(idx);
            return;
        }
        s.term_new_tab_in(target, None);
        return;
    }

    s.open_terminal_default();
}

/// The Tasks keys (`keymap::run`): j/k and the arrows move, Enter opens
/// the session (or terminal when no session is bound), M confirms a paused
/// task done, X twice cancels.
pub fn key(s: &mut UiState, action: Action) -> bool {
    let list = shown(s);
    let Some(at) = current(&list, &s.tasks_view) else {
        return false;
    };
    let t = list[at];
    match action {
        Action::NextRow | Action::PrevRow => {
            let to = if action == Action::NextRow {
                (at + 1).min(list.len() - 1)
            } else {
                at.saturating_sub(1)
            };
            let id = list[to].id.clone();
            select(s, id);
        }
        Action::OpenRow => {
            if let Some(asid) = t.asid.clone() {
                let task = t.clone();
                remember_task_lineage(s, &task);
                s.open_session(&asid);
            } else if t.cwd.is_some() || t.pane_id.is_some() {
                let pane_id = t.pane_id.clone();
                let cwd = t.cwd.clone();
                open_task_terminal(s, pane_id.as_deref(), cwd.as_deref());
            } else {
                return false;
            }
        }
        Action::MarkDone if t.completable => {
            let id = t.id.clone();
            s.send(Command::CompleteTask { id });
        }
        Action::CancelTask if !t.is_ended() => {
            let id = t.id.clone();
            cancel(s, &id);
        }
        _ => return false,
    }
    true
}

// ---- the view ------------------------------------------------------------------------

/// Columns that fold away as the table narrows.
#[derive(Clone, Copy)]
struct Cols {
    agent: bool,
    updated: bool,
    duration: bool,
}

impl Cols {
    fn for_width(w: f32) -> Cols {
        Cols {
            agent: w >= 520.0,
            updated: w >= 400.0,
            duration: w >= 600.0,
        }
    }
}

const AGENT_W: f32 = 128.0;
const STATE_W: f32 = 104.0;
const TIME_W: f32 = 64.0;

pub fn view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    view_in_surface(s, k, layer, true)
}

/// Render Tasks either as a full-screen page (`full_page == true`, lifted under
/// the empty toolbar row via `card_stage`) or inside an embedded Tile / Drawer
/// (`full_page == false`, no negative top offset).
pub fn view_in_surface(s: &UiState, k: &Kit, layer: &mut Vec<El>, full_page: bool) -> El {
    let language = s.cfg.general.language;
    // On a very wide card the table and its detail stay together.
    let card_w = if full_page {
        rune::memo::layout_with("main", |r| r[2])
            .unwrap_or(1080.0)
            .min(MAX_W)
    } else {
        rune::memo::layout_with("tasks-surface", |r| r[2])
            .unwrap_or(680.0)
            .min(MAX_W)
    };
    let list = shown(s);
    let at = current(&list, &s.tasks_view);
    let stacked_detail = !full_page && card_w < 640.0;
    let detail_w = (card_w * 0.36).clamp(300.0, 440.0);
    let table_w = if stacked_detail {
        card_w
    } else {
        card_w - detail_w - 1.0
    };
    let body = if s.tasks.is_empty() {
        row()
            .key("tasks-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(empty(s, k))
    } else if stacked_detail {
        col()
            .key("tasks-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(
                table(s, k, &list, at, Cols::for_width(table_w - 32.0))
                    .grow(1.0)
                    .min_h(0.0),
            )
            .child(
                el().key("tasks-rule")
                    .w_full()
                    .h(1.0)
                    .fill(k.c.border_weak)
                    .a11y_hidden(),
            )
            .child(match at {
                Some(i) => detail(s, k, list[i], card_w).w_full().h(260.0),
                None => col().key("task-detail").w_full().h(120.0).center().child(
                    text(tr_ref(language, "No task selected"))
                        .font(k.ty.small)
                        .color(k.c.text_faint),
                ),
            })
    } else {
        row()
            .key("tasks-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(table(s, k, &list, at, Cols::for_width(table_w - 56.0)))
            .child(
                el().key("tasks-rule")
                    .w(1.0)
                    .h_full()
                    .fill(k.c.border_weak)
                    .a11y_hidden(),
            )
            .child(match at {
                Some(i) => detail(s, k, list[i], detail_w),
                None => col()
                    .key("task-detail")
                    .w(detail_w)
                    .h_full()
                    .center()
                    .child(
                        text(tr_ref(language, "No task selected"))
                            .font(k.ty.small)
                            .color(k.c.text_faint),
                    ),
            })
    };
    let page = col()
        .key("tasks")
        .max_w(MAX_W)
        .child(head(s, k, card_w < STACK_AT))
        .children((!s.tasks.is_empty()).then(|| filters(s, k, layer)))
        .children(error_line(s, k))
        .child(body);
    if full_page {
        super::card_stage(
            "tasks",
            row()
                .key("tasks-centre")
                .child(el().grow(1.0))
                .child(page.w_full())
                .child(el().grow(1.0)),
        )
    } else {
        col()
            .key("tasks-surface")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(page.w_full().grow(1.0).min_h(0.0))
    }
}

/// The page's widest: past it the table would stretch its title column.
const MAX_W: f32 = 1760.0;
/// Under this card width the delegate field goes under the title.
const STACK_AT: f32 = 900.0;

fn head(s: &UiState, k: &Kit, stacked: bool) -> El {
    let language = s.cfg.general.language;
    let placeholder = match &s.task_cwd {
        Some(cwd) => tr(language, &format!("Delegate a goal… (runs in {cwd})")),
        None => tr(language, "Delegate a goal…"),
    };
    let delegate = if stacked {
        row().w_full()
    } else {
        row().w(460.0)
    };
    let delegate = delegate
        .key("task-new")
        .shrink()
        .min_w(240.0)
        .gap(8.0)
        .center_y()
        .child(
            TextInput::new(&s.task_goal)
                .placeholder(placeholder)
                .label(tr_ref(language, "Task goal"))
                .on_edit(|s: &mut UiState| &mut s.task_goal)
                .on_submit(|s: &mut UiState, _: &mut Tx| create(s))
                .build(k)
                .key("task-goal")
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        // The button shows once there is a goal to send; Enter sends it too.
        .children((!s.task_goal.text.trim().is_empty()).then(|| {
            Button::new(tr_ref(language, "Delegate"))
                .variant(ButtonVariant::Submit)
                .shortcut("↵")
                .on_press(create)
                .build(k)
                .key("task-create")
        }));
    let line = if stacked { col() } else { row().center_y() };
    line.key("tasks-head")
        .w_full()
        .px(28.0)
        .pt(26.0)
        .pb(14.0)
        .gap(if stacked { 12.0 } else { 24.0 })
        .child(
            col()
                .key("tasks-title")
                .grow(if stacked { 0.0 } else { 1.0 })
                .shrink()
                .min_w(0.0)
                .gap(4.0)
                .child(
                    text(tr_ref(language, "Tasks"))
                        .key("page-title")
                        .font(rune::TextStyle {
                            size: 22.0,
                            line_height: 28.0,
                            ..k.ty.ui_medium
                        })
                        .color(k.c.text_base),
                )
                .child(
                    text(tr_ref(
                        language,
                        "Work handed to agents, here and on linked computers.",
                    ))
                    .key("page-subtitle")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .truncate(),
                ),
        )
        .child(delegate)
}

fn filters(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let v = &s.tasks_view;
    let labels: Vec<String> = Filter::ALL
        .iter()
        .map(|f| {
            let n = s.tasks.iter().filter(|t| f.keeps(&t.state)).count();
            if *f == Filter::All || n == 0 {
                f.word(language).to_string()
            } else {
                format!("{} {n}", f.word(language))
            }
        })
        .collect();
    let at = Filter::ALL.iter().position(|f| *f == v.filter);
    let mut bar = row()
        .key("tasks-filters")
        .w_full()
        .px(28.0)
        .pb(12.0)
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .child(super::settings::segmented(
            k,
            "tasks-state",
            tr_ref(language, "State"),
            &labels,
            at,
            false,
            |s: &mut UiState, i| {
                s.tasks_view.filter = Filter::ALL[i];
                s.tasks_view.arm_cancel = None;
                s.tasks_view.arm_clean_wt = None;
            },
        ));
    let mut machines: Vec<String> = s.tasks.iter().filter_map(|t| t.machine.clone()).collect();
    for comp in s.all_computers() {
        if comp.server_id != "local" && comp.server_id != "self" && comp.server_id != "all" {
            machines.push(comp.name.clone());
        }
    }
    machines.sort();
    machines.dedup();
    if !machines.is_empty() {
        let open = s.menu == Some(super::OpenMenu::TasksComputerPicker);
        let (icon_glyph, display_name) = match &v.machine {
            None => (
                &super::parts::glyphs::NETWORK,
                tr(language, "All computers"),
            ),
            Some(None) => (
                &super::parts::glyphs::COMPUTER,
                tr(language, "This computer"),
            ),
            Some(Some(m)) => (&super::parts::glyphs::COMPUTER, m.clone()),
        };

        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        let mut trigger = rune::row()
            .key("tasks-computer-picker-trigger")
            .h(32.0)
            .px(10.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .border(0.0, c0.alpha(0.0))
            .cursor(rune::Cursor::Pointer)
            .role("button")
            .label(tr_ref(language, "Filter by computer"))
            .child(rune::icon(icon_glyph, 14.0).color(k.c.text_base))
            .child(
                rune::text(display_name)
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base),
            )
            .child(super::art::directional_arrow(
                s,
                k,
                12.0,
                if open {
                    -std::f32::consts::FRAC_PI_2
                } else {
                    std::f32::consts::FRAC_PI_2
                },
                k.c.icon_muted,
            ))
            .on_press(|s: &mut UiState| {
                let open = s.menu == Some(super::OpenMenu::TasksComputerPicker);
                s.menu = (!open).then_some(super::OpenMenu::TasksComputerPicker);
            });
        if open {
            trigger = trigger.linear_gradient(
                std::f32::consts::FRAC_PI_2,
                [(0.0, c0.alpha(0.18)), (1.0, c1.alpha(0.12))],
            );
        } else {
            trigger = trigger.fill(k.c.layer_01.alpha(0.55));
        }

        let mut menu = Menu::new("tasks-computer-picker-menu")
            .trigger(trigger)
            .open(open)
            .min_width(200.0)
            .placement(rune_kit::Placement::BottomStart)
            .on_close(|s: &mut UiState| s.menu = None);

        menu = menu.item(
            MenuItem::new(super::copy::tr_ref(language, "All computers"))
                .lead(rune::icon(&super::parts::glyphs::NETWORK, 15.0).color(k.c.text_accent))
                .checked(v.machine.is_none())
                .on_select(|s: &mut UiState| {
                    s.menu = None;
                    s.tasks_view.machine = None;
                }),
        );

        menu = menu.item(
            MenuItem::new(super::copy::tr_ref(language, "This computer"))
                .lead(rune::icon(&super::parts::glyphs::COMPUTER, 15.0).color(k.c.text_base))
                .checked(v.machine == Some(None))
                .on_select(|s: &mut UiState| {
                    s.menu = None;
                    s.tasks_view.machine = Some(None);
                }),
        );

        menu = menu.separator();
        for m in machines {
            let is_curr = v.machine == Some(Some(m.clone()));
            let target = m.clone();
            menu = menu.item(
                MenuItem::new(m)
                    .lead(rune::icon(&super::parts::glyphs::COMPUTER, 15.0).color(k.c.text_base))
                    .checked(is_curr)
                    .on_select(move |s: &mut UiState| {
                        s.menu = None;
                        s.tasks_view.machine = Some(Some(target.clone()));
                    }),
            );
        }

        // Keep Menu::build's own anchor key intact so the popup anchors below the trigger.
        bar = bar.child(menu.build(k, layer));
    }
    bar.child(el().grow(1.0)).child(
        IconButton::new(&super::icons::REFRESH)
            .variant(IconButtonVariant::Ghost)
            .label(tr_ref(language, "Refresh"))
            .help(tr_ref(language, "Refresh"))
            .on_press(|s: &mut UiState| s.send(Command::RefreshTasks))
            .build(k)
            .key("task-refresh"),
    )
}

/// The list could not be read: why, and a retry, over the last list.
fn error_line(s: &UiState, k: &Kit) -> Option<El> {
    let why = s.tasks_view.error.as_ref()?;
    let language = s.cfg.general.language;
    Some(
        row()
            .key("tasks-error")
            .w_full()
            .px(28.0)
            .pb(10.0)
            .gap(8.0)
            .center_y()
            .child(
                el().size(7.0, 7.0)
                    .radius(3.5)
                    .fill(k.c.warning.icon)
                    .a11y_hidden(),
            )
            .child(
                text(tr(language, &format!("Couldn't refresh tasks: {why}")))
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .truncate()
                    .help_when_truncated(why.clone())
                    .shrink()
                    .min_w(0.0),
            )
            .child(
                Button::new(tr_ref(language, "Retry"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut UiState| s.send(Command::RefreshTasks))
                    .build(k)
                    .key("tasks-retry"),
            ),
    )
}

fn header_cell(k: &Kit, label: &str, w: Option<f32>, end: bool) -> El {
    let t = text(label.to_string())
        .font(k.ty.small_medium)
        .color(k.c.text_faint)
        .truncate();
    let cell = row().center_y();
    let cell = match w {
        Some(w) => cell.w(w),
        None => cell.grow(1.0).shrink().min_w(0.0),
    };
    if end {
        cell.child(el().grow(1.0)).child(t)
    } else {
        cell.child(t)
    }
}

fn table(s: &UiState, k: &Kit, list: &[&TaskRow], at: Option<usize>, cols: Cols) -> El {
    let language = s.cfg.general.language;
    let now = super::now_ms();
    let mut header = row()
        .key("tasks-columns")
        .w_full()
        .h(28.0)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .child(header_cell(k, tr_ref(language, "Task"), None, false));
    if cols.agent {
        header = header.child(header_cell(
            k,
            tr_ref(language, "Runs on"),
            Some(AGENT_W),
            false,
        ));
    }
    header = header.child(header_cell(
        k,
        tr_ref(language, "State"),
        Some(STATE_W),
        false,
    ));
    if cols.updated {
        header = header.child(header_cell(
            k,
            tr_ref(language, "Updated"),
            Some(TIME_W),
            true,
        ));
    }
    if cols.duration {
        header = header.child(header_cell(
            k,
            tr_ref(language, "Duration"),
            Some(TIME_W),
            true,
        ));
    }
    let mut rows = col()
        .key("tasks-rows")
        .w_full()
        .pt(4.0)
        .pb(16.0)
        .gap(1.0)
        .role("list")
        .label(tr_ref(language, "Tasks"));
    if list.is_empty() {
        let word = s.tasks_view.filter.word(language);
        rows = rows.child(
            text(tr(language, &format!("Nothing in “{word}”.")))
                .key("tasks-none")
                .font(k.ty.small)
                .color(k.c.text_faint)
                .px(12.0)
                .py(16.0),
        );
    }
    for (i, t) in list.iter().enumerate() {
        rows = rows.child(task_row(s, k, t, at == Some(i), cols, now));
    }
    col()
        .key("tasks-table")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .px(16.0)
        .child(header)
        .child(
            el().key("tasks-columns-rule")
                .w_full()
                .h(1.0)
                .fill(k.c.border_weak)
                .a11y_hidden(),
        )
        .child(
            col()
                .key("tasks-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(rows)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
        .child(foot(s, k, cols.agent))
}

fn time_cell(k: &Kit, value: String) -> El {
    row()
        .w(TIME_W)
        .center_y()
        .child(el().grow(1.0))
        .child(text(value).font(k.ty.small).color(k.c.text_faint))
}

fn task_row(s: &UiState, k: &Kit, t: &TaskRow, selected: bool, cols: Cols, now: u64) -> El {
    let language = s.cfg.general.language;
    let id = t.id.clone();
    let child = t
        .parent_task_id
        .as_ref()
        .is_some_and(|p| s.tasks.iter().any(|x| &x.id == p));
    let mut title = row().grow(1.0).shrink().min_w(0.0).gap(6.0).center_y();
    if child {
        title = title.child(text("↳").font(k.ty.small).color(k.c.text_faint));
    }
    title = title.child(
        text(t.title.clone())
            .font(k.ty.ui)
            .color(if selected {
                k.c.text_base
            } else if t.is_ended() {
                k.c.text_muted
            } else {
                k.c.text_base
            })
            .truncate()
            .help_when_truncated(t.title.clone())
            .shrink()
            .min_w(0.0),
    );
    let mut line = row()
        .key(format!("task-{}", t.id))
        .w_full()
        .h(34.0)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.md)
        .role("listitem")
        .label(t.title.clone())
        .focus_selected(selected)
        .child(title);
    if cols.agent {
        let mut cell = row().w(AGENT_W).gap(6.0).center_y();
        if let (None, Some(agent)) = (&t.machine, &t.agent_id) {
            cell = cell.child(super::agents::mark(agent, 12.0, s.dark).a11y_hidden());
        }
        cell = cell.child(
            text(place(s, t))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
        line = line.child(cell);
    }
    line = line.child(state_cell(k, language, &t.state).w(STATE_W));
    if cols.updated {
        line = line.child(time_cell(k, super::ago(t.updated_ms, now, language)));
    }
    if cols.duration {
        line = line.child(time_cell(k, duration(t, now, language)));
    }
    line = k.interactive(line);
    if selected {
        line = line.fill(k.c.pressed);
    }
    line.on_press(move |s: &mut UiState| select(s, id.clone()))
}

/// The table's foot: the keys that work here.
fn foot(s: &UiState, k: &Kit, wide: bool) -> El {
    let language = s.cfg.general.language;
    let hint = |keys: &[&str], what: &str| {
        row()
            .gap(6.0)
            .center_y()
            .child(Keybind::new(keys).build(k))
            .child(
                text(what.to_string())
                    .font(k.ty.small)
                    .color(k.c.text_faint),
            )
    };
    let line = row()
        .key("tasks-hints")
        .w_full()
        .h(FOOT_H)
        .px(12.0)
        .gap(16.0)
        .center_y()
        .child(hint(&["J", "K"], tr_ref(language, "Move")))
        .child(hint(&["↵"], tr_ref(language, "Open session")))
        .children(wide.then(|| hint(&["M"], tr_ref(language, "Mark done"))))
        .children(wide.then(|| hint(&["X"], tr_ref(language, "Cancel"))));
    col()
        .key("tasks-foot")
        .w_full()
        .child(
            el().key("tasks-foot-rule")
                .w_full()
                .h(1.0)
                .fill(k.c.border_weak)
                .a11y_hidden(),
        )
        .child(line)
}

/// Both panes' feet: the hints under the table, the actions under the detail.
const FOOT_H: f32 = 52.0;

fn section(k: &Kit, key: &str, title: &str, body: El) -> El {
    col()
        .key(key.to_string())
        .w_full()
        .gap(6.0)
        .child(
            text(title.to_string())
                .font(k.ty.small_medium)
                .color(k.c.text_faint),
        )
        .child(body)
}

fn fact(k: &Kit, label: &str, value: String) -> El {
    row()
        .w_full()
        .gap(12.0)
        .child(
            text(label.to_string())
                .font(k.ty.small)
                .color(k.c.text_faint)
                .w(76.0),
        )
        .child(
            text(value)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

fn detail(s: &UiState, k: &Kit, t: &TaskRow, w: f32) -> El {
    let language = s.cfg.general.language;
    let now = super::now_ms();
    let kind = if t.kind == "command" {
        tr(language, "Command")
    } else {
        tr(language, "Delegation")
    };
    let mut body = col()
        .key(format!("task-detail-{}", t.id))
        .w_full()
        .px(24.0)
        .pt(26.0)
        .pb(20.0)
        .gap(18.0)
        .child(
            col()
                .key("task-head")
                .w_full()
                .gap(6.0)
                .child(
                    row()
                        .key("task-state")
                        .gap(6.0)
                        .center_y()
                        .child(state_mark(k, &t.state))
                        .child(
                            text(format!("{} · {kind}", state_word(language, &t.state)))
                                .font(k.ty.small_medium)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    text(t.title.clone())
                        .key("task-title")
                        .font(rune::TextStyle {
                            size: 18.0,
                            line_height: 24.0,
                            ..k.ty.ui_medium
                        })
                        .color(k.c.text_base)
                        .wrap()
                        .selectable(true)
                        .w_full(),
                ),
        );
    let mut facts = col().key("task-facts").w_full().gap(4.0);
    let where_ = place(s, t);
    if !where_.is_empty() {
        facts = facts.child(fact(k, tr_ref(language, "Runs on"), where_));
    }
    if let Some(cwd) = t.cwd.as_ref().filter(|c| !c.is_empty()) {
        facts = facts.child(fact(k, tr_ref(language, "Folder"), cwd.clone()));
    }
    if let Some(branch) = t.worktree_branch.as_ref().filter(|b| !b.is_empty()) {
        facts = facts.child(fact(k, tr_ref(language, "Worktree"), branch.clone()));
    }
    if t.started_ms > 0 {
        facts = facts.child(fact(
            k,
            tr_ref(language, "Started"),
            super::ago(t.started_ms, now, language),
        ));
    }
    if t.updated_ms > 0 {
        facts = facts.child(fact(
            k,
            tr_ref(language, "Updated"),
            super::ago(t.updated_ms, now, language),
        ));
    }
    let ran = duration(t, now, language);
    if !ran.is_empty() {
        facts = facts.child(fact(k, tr_ref(language, "Duration"), ran));
    }
    if let Some(code) = t.exit_code {
        facts = facts.child(fact(k, tr_ref(language, "Exit code"), code.to_string()));
    }
    body = body.child(facts);
    if !t.goal.trim().is_empty() && t.goal.trim() != t.title.trim() {
        body = body.child(section(
            k,
            "task-goal-text",
            if t.kind == "command" {
                tr_ref(language, "Command line")
            } else {
                tr_ref(language, "Goal")
            },
            text(t.goal.clone())
                .font(if t.kind == "command" {
                    k.ty.mono
                } else {
                    k.ty.ui
                })
                .color(k.c.text_base)
                .wrap_anywhere()
                .selectable(true)
                .w_full(),
        ));
    }
    if let Some(now_doing) = t.progress.as_ref().filter(|p| !p.is_empty()) {
        body = body.child(section(
            k,
            "task-progress",
            tr_ref(language, "Now"),
            text(now_doing.clone())
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        ));
    }
    if let Some(summary) = t.summary.as_ref().filter(|p| !p.is_empty()) {
        body = body.child(section(
            k,
            "task-summary",
            tr_ref(language, "Summary"),
            text(summary.clone())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .wrap()
                .selectable(true)
                .w_full(),
        ));
    }
    if t.children.total > 0 {
        body = body.child(children(s, k, t));
    }
    if let Some(steps) = s.tasks_view.history.get(&t.id).filter(|h| !h.is_empty()) {
        body = body.child(history(s, k, steps, now));
    }
    col()
        .key("task-detail")
        .w(w)
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key("task-detail-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(s.look().arrive(body, 0))
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
        .child(actions(s, k, t))
}

fn children(s: &UiState, k: &Kit, t: &TaskRow) -> El {
    let language = s.cfg.general.language;
    let c = &t.children;
    let mut parts = vec![tr(
        language,
        &format!(
            "{} sub-task{}",
            c.total,
            if c.total == 1 { "" } else { "s" }
        ),
    )];
    if c.active > 0 {
        parts.push(tr(language, &format!("{} active", c.active)));
    }
    if c.waiting > 0 {
        parts.push(format!("{} {}", c.waiting, tr(language, "waiting")));
    }
    if c.failed > 0 {
        parts.push(format!("{} {}", c.failed, tr(language, "failed")));
    }
    let mut list = col().key("task-children").w_full().gap(2.0).child(
        text(parts.join(" · "))
            .font(k.ty.small)
            .color(k.c.text_muted),
    );
    for child in s
        .tasks
        .iter()
        .filter(|x| x.parent_task_id.as_deref() == Some(t.id.as_str()))
    {
        let id = child.id.clone();
        list = list.child(
            k.interactive(
                row()
                    .key(format!("child-{}", child.id))
                    .w_full()
                    .h(28.0)
                    .px(6.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.md)
                    .child(state_mark(k, &child.state))
                    .child(
                        text(child.title.clone())
                            .font(k.ty.small)
                            .color(k.c.text_base)
                            .truncate()
                            .help_when_truncated(child.title.clone())
                            .shrink()
                            .min_w(0.0),
                    ),
            )
            .on_press(move |s: &mut UiState| select(s, id.clone())),
        );
    }
    section(k, "task-subtasks", tr_ref(language, "Sub-tasks"), list)
}

/// The latest state changes, newest first, as a thin timeline.
fn history(s: &UiState, k: &Kit, steps: &[TaskStep], now: u64) -> El {
    let language = s.cfg.general.language;
    let mut list = col().key("task-history").w_full().gap(8.0);
    for (i, step) in steps.iter().rev().take(8).enumerate() {
        let mut words = col().grow(1.0).shrink().min_w(0.0).gap(2.0).child(
            text(state_word(language, &step.to))
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        );
        if let Some(note) = step.note.as_ref().filter(|n| !n.trim().is_empty()) {
            words = words.child(
                text(note.clone())
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap()
                    .w_full(),
            );
        }
        list = list.child(
            row()
                .key(format!("step-{i}"))
                .w_full()
                .gap(10.0)
                .child(state_mark(k, &step.to).mt(2.0))
                .child(words)
                .child(
                    text(super::ago(step.at_ms, now, language))
                        .font(k.ty.small)
                        .color(k.c.text_faint),
                ),
        );
    }
    section(k, "task-timeline", tr_ref(language, "Timeline"), list)
}

fn actions(s: &UiState, k: &Kit, t: &TaskRow) -> El {
    let language = s.cfg.general.language;
    let mut line = row()
        .key("task-actions")
        .w_full()
        .min_h(FOOT_H)
        .py(8.0)
        .px(20.0)
        .gap(8.0)
        .center_y()
        .flex_wrap();
    if let Some(asid) = t.asid.clone() {
        let task_row = t.clone();
        let label = tr(language, "Open session");
        line = line.child(
            Button::new(label.clone())
                .variant(ButtonVariant::Outline)
                .label_with(keyed(label, &["↵"]))
                .build(k)
                .key("task-open")
                .on_press_tx(move |s: &mut UiState, tx: &mut Tx| {
                    remember_task_lineage(s, &task_row);
                    let mods = tx.mods();
                    if mods.ctrl || mods.cmd || mods.alt || mods.shift {
                        s.open_in_tile(&asid);
                    } else {
                        s.open_session(&asid);
                    }
                }),
        );
    }
    if t.cwd.is_some() || t.pane_id.is_some() {
        let pane_id = t.pane_id.clone();
        let cwd = t.cwd.clone();
        let label = tr(language, "Open terminal");
        let mut btn = Button::new(label.clone()).variant(ButtonVariant::Outline);
        if t.asid.is_none() {
            btn = btn.label_with(keyed(label, &["↵"]));
        }
        line = line.child(
            btn.on_press(move |s: &mut UiState| {
                open_task_terminal(s, pane_id.as_deref(), cwd.as_deref());
            })
            .build(k)
            .key("task-open-terminal"),
        );
    }
    if t.completable {
        let id = t.id.clone();
        let label = tr(language, "Mark done");
        line = line.child(
            Button::new(label.clone())
                .variant(ButtonVariant::Submit)
                .label_with(keyed(label, &["M"]))
                .on_press(move |s: &mut UiState| s.send(Command::CompleteTask { id: id.clone() }))
                .build(k)
                .key("task-done"),
        );
    }
    if let Some(branch) = t.worktree_branch.as_ref().filter(|b| !b.is_empty()) {
        let task_id = t.id.clone();
        let cwd = t.cwd.clone().unwrap_or_default();
        let branch_for_merge = branch.clone();
        let branch_for_clean = branch.clone();

        let merge_label = tr(language, "Merge worktree");
        line = line.child(
            Button::new(merge_label)
                .variant(ButtonVariant::Outline)
                .on_press(move |s: &mut UiState| {
                    s.send(Command::MergeTaskWorktree {
                        task_id: task_id.clone(),
                        base_dir: cwd.clone(),
                        branch: branch_for_merge.clone(),
                        worktree_dir: Some(cwd.clone()),
                    });
                })
                .build(k)
                .key("task-merge-worktree"),
        );

        let task_id_clean = t.id.clone();
        let cwd_clean = t.cwd.clone().unwrap_or_default();
        let armed = s.tasks_view.arm_clean_wt.as_deref() == Some(t.id.as_str());
        let clean_label = if armed {
            tr(language, "Confirm clean")
        } else {
            tr(language, "Clean worktree")
        };
        line = line.child(
            Button::new(clean_label)
                .variant(if armed {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Ghost
                })
                .on_press(move |s: &mut UiState| {
                    if armed {
                        s.tasks_view.arm_clean_wt = None;
                        s.send(Command::CleanTaskWorktree {
                            task_id: task_id_clean.clone(),
                            base_dir: cwd_clean.clone(),
                            worktree_dir: Some(cwd_clean.clone()),
                            branch: Some(branch_for_clean.clone()),
                        });
                    } else {
                        s.tasks_view.arm_clean_wt = Some(task_id_clean.clone());
                    }
                })
                .build(k)
                .key("task-clean-worktree"),
        );
    }
    if !t.is_ended() {
        let armed = s.tasks_view.arm_cancel.as_deref() == Some(t.id.as_str());
        let id = t.id.clone();
        let label = if armed {
            tr(language, "Confirm cancel")
        } else {
            tr(language, "Cancel task")
        };
        line = line.child(
            Button::new(label.clone())
                .variant(if armed {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Ghost
                })
                .label_with(keyed(label, &["X"]))
                .on_press(move |s: &mut UiState| cancel(s, &id))
                .build(k)
                .key("task-cancel"),
        );
    }
    col()
        .key("task-foot")
        .w_full()
        .child(
            el().key("task-foot-rule")
                .w_full()
                .h(1.0)
                .fill(k.c.border_weak)
                .a11y_hidden(),
        )
        .child(line)
}

/// No tasks at all: a calm line, or why the list could not be read.
fn empty(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let (title, detail) = if s.tasks_view.error.is_some() {
        (
            tr_ref(language, "Tasks are unavailable"),
            tr_ref(
                language,
                "The gateway didn't answer. Retry, or check that it is running.",
            ),
        )
    } else {
        (
            tr_ref(language, "No tasks yet"),
            tr_ref(
                language,
                "Delegate a goal above, or ask an agent to hand work to another computer.",
            ),
        )
    };
    col()
        .key("tasks-empty")
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .child(text(title).font(k.ty.ui_medium).color(k.c.text_base))
        .child(
            text(detail)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .max_w(420.0),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands;

    #[test]
    fn task_and_editor_entries_preserve_terminal_surface_and_tab_ownership() {
        use super::super::Tile;
        use crate::config::TerminalOpenMode;

        for mode in [
            TerminalOpenMode::Docked,
            TerminalOpenMode::Split,
            TerminalOpenMode::Floating,
        ] {
            let (tx, _) = commands::channel();
            let mut s = UiState::new(tx);
            s.cfg.ui.terminal_open_mode = mode;
            open_task_terminal(&mut s, None, Some("/tmp/task-one"));
            assert_eq!(s.term.tabs.len(), 1);
            assert_eq!(s.term.open, mode == TerminalOpenMode::Docked);
            assert_eq!(s.has_terminal_tile(), mode != TerminalOpenMode::Docked);
            let surfaces = s.tiles.len();
            s.cfg.ui.terminal_open_mode = TerminalOpenMode::Docked;
            s.open_file_in_terminal(std::path::Path::new("/tmp/editor.txt"), "vi");
            assert_eq!(s.term.tabs.len(), 2);
            assert_eq!(
                s.term.tabs[1].pending_command.as_deref(),
                Some("vi '/tmp/editor.txt'\n")
            );
            assert_eq!(s.tiles.len(), surfaces);
            assert_eq!(s.term.open, mode == TerminalOpenMode::Docked);
            s.term_sync_cwd();
            assert_eq!(s.term.tabs.len(), 3);
            assert_eq!(s.tiles.len(), surfaces);
            assert_eq!(s.term.open, mode == TerminalOpenMode::Docked);
        }

        let (tx, _) = commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.ui.terminal_open_mode = TerminalOpenMode::Split;
        s.term_new_tab_in("/tmp/task-one".into(), None);
        s.term_new_tab_in("/tmp/task-two".into(), None);
        let first = s.tile_of_terminal().unwrap();
        let mut second = Tile::empty();
        second.set_terminal_tab(0);
        s.tiles.push(second);
        let owner = s.tiles.len() - 1;
        open_task_terminal(&mut s, None, Some("/tmp/task-one"));
        assert_eq!(s.focus, owner);
        assert_eq!(s.term.active_tab, 0);
        assert_eq!(s.tiles[first].term_tab, Some(1));
        assert_eq!(s.tiles[owner].term_tab, Some(0));
        assert!(!s.term.open);
        assert_eq!(s.term.tabs.len(), 2);
        // A new tab opened from the conversation uses the existing terminal
        // surface and remains selected, rather than restoring the old tab.
        s.focus_tile(0);
        s.term_new_tab_in("/tmp/task-three".into(), None);
        assert_eq!(s.term.active_tab, 2);
        assert_eq!(s.tiles[s.focus].term_tab, Some(2));
        assert_eq!(s.tiles.len(), 3);
        assert!(!s.term.open);
    }

    #[test]
    fn cancel_needs_a_second_press_and_moving_disarms_it() {
        let (tx, mut rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.mode = super::super::Mode::Tasks;
        for id in ["a", "b"] {
            s.tasks.push(TaskRow {
                id: id.into(),
                state: "working".into(),
                ..TaskRow::default()
            });
        }
        let cancels = |rx: &mut commands::CommandReceiver| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|c| matches!(c, Command::CancelTask { .. }))
                .count()
        };
        assert!(key(&mut s, Action::CancelTask));
        assert_eq!(cancels(&mut rx), 0);
        // Moving away disarms it: the next X on b only arms b.
        assert!(key(&mut s, Action::NextRow));
        assert!(key(&mut s, Action::CancelTask));
        assert_eq!(cancels(&mut rx), 0);
        assert!(key(&mut s, Action::CancelTask));
        assert_eq!(cancels(&mut rx), 1);
    }

    #[test]
    fn open_row_opens_terminal_in_task_worktree_when_no_session_bound() {
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.mode = super::super::Mode::Tasks;
        s.tasks.push(TaskRow {
            id: "task-1".into(),
            state: "working".into(),
            kind: "command".into(),
            title: "cargo test".into(),
            goal: "!cargo test".into(),
            pane_id: Some("task-1".into()),
            worktree_branch: Some("muqun/task-1".into()),
            cwd: Some("/tmp/muqun-worktree-1".into()),
            ..TaskRow::default()
        });

        assert!(!s.term.open);
        assert!(key(&mut s, Action::OpenRow));
        assert!(s.term.open);
        assert!(s
            .term
            .tabs
            .iter()
            .any(|t| t.cwd == std::path::Path::new("/tmp/muqun-worktree-1")));

        // Verify detail and actions render without panicking
        let k = Kit::neutral(true);
        let mut layer = Vec::new();
        let _el = view(&s, &k, &mut layer);
    }

    #[test]
    fn task_worktree_merge_and_clean_actions() {
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.mode = super::super::Mode::Tasks;
        let task = TaskRow {
            id: "task-wt".into(),
            state: "working".into(),
            title: "Task with worktree".into(),
            worktree_branch: Some("muqun/task-wt".into()),
            cwd: Some("/tmp/muqun-wt".into()),
            ..TaskRow::default()
        };
        s.tasks.push(task.clone());
        let k = Kit::neutral(true);
        let _act = actions(&s, &k, &task);

        // Arm clean worktree
        assert_eq!(s.tasks_view.arm_clean_wt, None);
        s.tasks_view.arm_clean_wt = Some("task-wt".into());
        // Selecting another task disarms it
        select(&mut s, "other-task".into());
        assert_eq!(s.tasks_view.arm_clean_wt, None);
    }
}
