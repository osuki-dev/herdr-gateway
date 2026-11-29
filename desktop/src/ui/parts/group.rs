//! A run of tool calls between two messages, folded: one line showing the
//! newest call as it happens (a spinner while it runs), how many calls the
//! run holds and what they came to (+/- lines, failures, time). It opens to
//! the calls' own rows. Folded, it still shows what needs the owner: a call
//! waiting for approval and pictures stay in view, failures are a badge
//! that opens the group at the first one.

use muqun_gateway::agents::{AgentPart, TimelineItem};
use rune::{col, icon, row, text, Cursor, El, Icon};

use super::{glyphs, CardState, Tcx};
use crate::model::activity::{self, Summary};
use crate::model::tool_view as tv;
use crate::ui::UiState;

/// `n` of a thing: `6 files`.
fn count(cx: &Tcx, n: usize, en_one: &'static str, en_many: &'static str) -> String {
    if n == 1 {
        format!("1 {}", cx.t(en_one))
    } else {
        format!("{n} {}", cx.t(en_many))
    }
}

/// The summary's phrases, in the order a reader scans for them (the line's
/// tooltip).
pub fn phrases(cx: &Tcx, s: &Summary) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |n: usize, verb: &'static str, noun: String| {
        if n > 0 {
            out.push(format!("{} {noun}", cx.t(verb)));
        }
    };
    push(s.read, "Read", count(cx, s.read, "file", "files"));
    push(s.edited, "edited", count(cx, s.edited, "file", "files"));
    push(s.ran, "ran", count(cx, s.ran, "command", "commands"));
    push(
        s.searched,
        "searched",
        count(cx, s.searched, "time", "times"),
    );
    push(s.web, "browsed", count(cx, s.web, "page", "pages"));
    push(
        s.subagents,
        "started",
        count(cx, s.subagents, "subagent", "subagents"),
    );
    push(s.other, "used", count(cx, s.other, "tool", "tools"));
    // Sentence case: the line starts with a capital whatever comes first.
    if let Some(first) = out.first_mut() {
        let mut chars = first.chars();
        if let Some(c) = chars.next() {
            *first = c.to_uppercase().chain(chars).collect();
        }
    }
    out
}

/// The newest row as the folded line names it: glyph, verb and target.
fn latest(cx: &Tcx, item: &TimelineItem) -> (&'static Icon, String, String) {
    match &item.part {
        AgentPart::Tool(call) => {
            let kind = activity::tool_kind(call);
            let rec = tv::input_record(call);
            let mut target = tv::target(kind, rec.as_ref());
            if kind == tv::ToolKind::Shell {
                target = tv::display_command(&target);
            } else if target.starts_with('/') || target.starts_with("~/") {
                target = tv::basename(&target).to_string();
            }
            if target.is_empty() {
                target = call.title.clone().unwrap_or_default();
            }
            let verb = super::tool::verb_of(cx, kind, call);
            (
                super::tool::glyph(kind),
                verb,
                tv::first_line(&target).to_string(),
            )
        }
        AgentPart::Shell { command, .. } => (
            &glyphs::TERMINAL,
            cx.t("Run").to_string(),
            tv::first_line(command).to_string(),
        ),
        AgentPart::Diff { file, .. } => (
            &glyphs::EDIT_FILE,
            cx.t("Changed").to_string(),
            tv::basename(file).to_string(),
        ),
        AgentPart::Todo { .. } => (&glyphs::TASK_LIST, cx.t("Tasks").to_string(), String::new()),
        AgentPart::Reasoning { text, .. } => (
            &glyphs::REASONING,
            cx.t("Thought").to_string(),
            tv::first_line(text.trim().trim_start_matches('*')).to_string(),
        ),
        _ => (&glyphs::TOOL, cx.t("Working").to_string(), String::new()),
    }
}

fn seconds(ms: u64) -> String {
    if ms < 60_000 {
        format!("{:.0} s", ms as f32 / 1000.0)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// The only row of a group holding one, which draws as that plain row.
pub fn lone<'a>(cx: &Tcx<'a>, start: usize, end: usize) -> Option<&'a TimelineItem> {
    let tl = cx.tl()?;
    if tl.folds(start, end) {
        return None;
    }
    tl.items[start..end]
        .iter()
        .find(|i| activity::class(i) == activity::Class::Activity)
}

/// The calls under a hairline rail, as the list draws them.
fn rail(cx: &Tcx, key: &'static str, rows: Vec<El>) -> El {
    let k = cx.k;
    let mut list = col().key(key).w_full().gap(4.0).grow(1.0).shrink();
    for r in rows {
        list = list.child(r);
    }
    let rail = row()
        .key(format!("rail-{key}"))
        .w_full()
        .child(
            col()
                .key("line")
                .w(1.0)
                .h_full()
                .ml(11.0)
                .mr(6.0)
                .fill(k.c.bg_accent.alpha(0.25)),
        )
        .child(list);
    if cx.reduced_motion() {
        rail
    } else {
        rail.transition(rune::Transition::opacity())
    }
}

pub fn view(cx: &Tcx, key: &str, start: usize, end: usize) -> El {
    let k = cx.k;
    let Some(tl) = cx.tl() else {
        return col();
    };
    let items = &tl.items[start..end];
    let summary = tl.group_stats(key, start, end);
    let open = cx.is_open(key, false);
    let stopped = cx.stopped();
    let tail = tl.block_key(tl.blocks.len().saturating_sub(1)) == Some(key);
    let waiting =
        cx.s.waiting_perms
            .get(cx.asid)
            .map(Vec::as_slice)
            .unwrap_or_default();
    let awaiting = activity::awaiting(items, waiting, tail);
    let selected = cx.selected(key);
    let turn = if open {
        0.0
    } else {
        -std::f32::consts::FRAC_PI_2
    };
    let newest = summary.latest.map(|i| &items[i]);
    let newest_failed = newest.is_some_and(activity::failed);
    let mut line = row()
        .key("summary")
        .w_full()
        .h(32.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.bg_accent.alpha(0.07))
        .child(
            crate::ui::art::directional_arrow(
                cx.s,
                k,
                11.0,
                turn + std::f32::consts::FRAC_PI_2,
                k.c.text_accent,
            )
            .key("chevron")
            .a11y_hidden(),
        );
    let mut label = String::new();
    if let Some(item) = newest {
        let (glyph, verb, target) = latest(cx, item);
        let tint = if newest_failed {
            k.c.danger.fg
        } else {
            k.c.text_accent
        };
        label = format!("{verb} {target}");
        line = line
            .child(icon(glyph, 13.0).color(tint).a11y_hidden())
            .child(
                text(verb)
                    .key("verb")
                    .font(k.ty.small_medium)
                    .color(tint)
                    .single_line(),
            )
            .child(
                text(target)
                    .key("step")
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .single_line()
                    .truncate()
                    .shrink(),
            );
    }
    line = line.child(col().key("gap").grow(1.0));
    if awaiting.is_some() {
        line = line.child(
            text(cx.t("Waiting for approval"))
                .key("awaiting")
                .font(k.ty.small_medium)
                .color(k.c.warning.fg)
                .single_line(),
        );
    }
    if let Some(first) = summary.first_failed {
        let words = format!("{} {}", summary.failed, cx.t("failed"));
        let (asid, group, id) = (
            cx.asid.to_string(),
            key.to_string(),
            items[first].id.clone(),
        );
        line = line.child(
            k.interactive(
                row()
                    .key("failed")
                    .px(6.0)
                    .h(22.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(k.c.danger.fg.alpha(0.12))
                    .hover(k.c.danger.fg.alpha(0.2))
                    .child(
                        text(words.clone())
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg)
                            .single_line(),
                    ),
            )
            .cursor(Cursor::Pointer)
            .role("button")
            .label(words)
            .help(cx.t("Show the first failed call"))
            .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| {
                s.reveal_in_group(&asid, &group, &id, tx)
            }),
        );
    }
    if !cx.narrow {
        if summary.added > 0 {
            line = line.child(super::chip(
                k,
                format!("+{}", summary.added),
                k.c.success.fg,
            ));
        }
        if summary.removed > 0 {
            line = line.child(super::chip(
                k,
                format!("−{}", summary.removed),
                k.c.danger.fg,
            ));
        }
        if let Some(ms) = summary.elapsed_ms().filter(|ms| *ms >= 1000) {
            line = line.child(
                text(seconds(ms))
                    .key("elapsed")
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .single_line(),
            );
        }
    }
    // A run of thoughts alone names no count.
    let calls = if summary.calls > 0 {
        count(cx, summary.calls, "tool call", "tool calls")
    } else {
        String::new()
    };
    if !calls.is_empty() {
        line = line.child(
            text(calls.clone())
                .key("count")
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        );
    }
    if summary.running.is_some() {
        line = line.child(super::state_mark(
            cx,
            if stopped {
                CardState::Stopped
            } else {
                CardState::Running
            },
        ));
    }
    if selected {
        line = line.fill(k.c.surface_raised_hover);
    }
    let (asid, toggle) = (cx.asid.to_string(), key.to_string());
    let line = k
        .interactive(line)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(
            [label, calls]
                .join(" · ")
                .trim_end_matches(" · ")
                .to_string(),
        )
        .help(phrases(cx, &summary).join(" · "))
        .expanded(open)
        .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| s.toggle_group(&asid, &toggle, tx));
    let mut block = col()
        .key(format!("group-{key}"))
        .w_full()
        .gap(4.0)
        .child(line);
    let shown: Vec<&TimelineItem> = if open {
        items.iter().filter(|i| !activity::invisible(i)).collect()
    } else {
        // Folded, what needs the owner (or is a picture) stays in view.
        activity::surfaced(&summary, awaiting)
            .into_iter()
            .map(|i| &items[i])
            .collect()
    };
    if !shown.is_empty() {
        let rows = shown
            .into_iter()
            .map(|item| super::part(cx, item).key(format!("in-{}", item.id)))
            .collect();
        block = block.child(rail(cx, if open { "calls" } else { "surfaced" }, rows));
    }
    let asid_sec = cx.asid.to_string();
    let key_sec = key.to_string();
    block.on_secondary_press(move |s: &mut UiState, press, tx: &mut rune::Tx| {
        s.row_menu = Some(crate::ui::RowMenu::at(&asid_sec, &key_sec, press, tx));
    })
}

impl UiState {
    /// Open group `key` at its row `id` (a failure the folded line counts):
    /// selected, and the group scrolled into view.
    pub fn reveal_in_group(&mut self, asid: &str, key: &str, id: &str, tx: &mut rune::Tx) {
        tx.blur();
        self.draft.focused = false;
        if let Some(tl) = self.timelines.get_mut(asid) {
            if !tl.is_open(key, false) {
                tl.flip(key);
            }
            tl.selected = Some(id.to_string());
            tl.rev += 1;
        }
        tx.scroll_into_view(key.to_string());
    }
}
