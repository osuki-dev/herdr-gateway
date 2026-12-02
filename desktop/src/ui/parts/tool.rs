//! One tool call, drawn as what it is (App `agent-tool-card.tsx`): a card
//! per family, each with the header, chips and body the App gives it.

use muqun_gateway::agents::{AgentPart, AgentSessionId, TimelineItem, ToolCall};
use rune::{col, icon, row, text, Cursor, El, Icon};
use rune_kit::{Button, ButtonVariant, ControlSize};
use serde_json::{Map, Value};

use super::{
    caption, chip, code, files, glyphs, images, mono, more_count, prose, CardState, Tcx, ToolCard,
};
use crate::model::commands::Command;
use crate::model::tool_view::{self as tv, Output, ToolKind};
use crate::ui::UiState;

/// Lines of output a card shows before "N more lines".
const OUTPUT_LINES: usize = 24;

/// The verb a row leads with for a call of `kind`.
pub fn verb_of(cx: &Tcx, kind: ToolKind, call: &ToolCall) -> String {
    verb(cx, kind, call)
}

fn verb(cx: &Tcx, kind: ToolKind, call: &ToolCall) -> String {
    let w = |en| cx.t(en).to_string();
    match kind {
        ToolKind::Shell => w("Run"),
        ToolKind::Read => w("Read"),
        ToolKind::Edit => w("Edit"),
        ToolKind::Write => w("Write"),
        ToolKind::Patch => w("Patch"),
        ToolKind::Glob => w("Find files"),
        ToolKind::Grep => w("Search"),
        ToolKind::Search => w("Search code"),
        ToolKind::Web => {
            let n = call.name.to_ascii_lowercase();
            if n.contains("search") {
                w("Web search")
            } else {
                w("Fetch")
            }
        }
        ToolKind::Subagent => w("Subagent"),
        ToolKind::Skill => w("Skill"),
        ToolKind::Todo => w("Tasks"),
        ToolKind::Question => w("Question"),
        ToolKind::Execute => w("Code"),
        ToolKind::Browser => w("Browser"),
        ToolKind::Mcp => mcp_name(&call.name),
    }
}

/// `mcp__server__tool` as `server · tool`; anything else as it is.
fn mcp_name(name: &str) -> String {
    match name.strip_prefix("mcp__").and_then(|r| r.split_once("__")) {
        Some((server, tool)) => format!("{server} · {tool}"),
        None => name.to_string(),
    }
}

pub fn glyph(kind: ToolKind) -> &'static Icon {
    match kind {
        ToolKind::Shell => &glyphs::TERMINAL,
        ToolKind::Read => &glyphs::DOCUMENT,
        ToolKind::Edit | ToolKind::Write | ToolKind::Patch => &glyphs::EDIT_FILE,
        ToolKind::Glob => &glyphs::FOLDER,
        ToolKind::Grep | ToolKind::Search => &glyphs::SEARCH,
        ToolKind::Web | ToolKind::Browser => &glyphs::NETWORK,
        ToolKind::Subagent => &glyphs::AGENT,
        ToolKind::Skill => &glyphs::WORKFLOW,
        ToolKind::Todo => &glyphs::TASK_LIST,
        ToolKind::Question => &glyphs::CHOICE,
        ToolKind::Execute => &glyphs::CODE,
        ToolKind::Mcp => &glyphs::TOOL,
    }
}

/// The card's state: a call the stopped turn left pending says Stopped.
fn card_state(cx: &Tcx, call: &ToolCall, failed: bool) -> CardState {
    if tv::pending(call.state) {
        if cx.stopped() {
            CardState::Stopped
        } else {
            CardState::Running
        }
    } else if failed || call.state == muqun_gateway::agents::ToolCallStatus::Failed {
        CardState::Failed
    } else {
        CardState::Done
    }
}

fn error_line(cx: &Tcx, call: &ToolCall) -> Option<String> {
    let message = call.error.as_ref()?.message.trim();
    if message.is_empty() {
        return None;
    }
    Some(if tv::declined_by_user(message) {
        cx.t("Denied by you").to_string()
    } else {
        message.to_string()
    })
}

fn seconds(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f32 / 1000.0)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

pub fn card(cx: &Tcx, item: &TimelineItem, call: &ToolCall) -> El {
    if let Some(m) = tv::muqun(call) {
        return super::muqun::card(cx, item, call, &m);
    }
    let rec = tv::input_record(call);
    // ACP names a shell call by its category, `execute`.
    let kind = crate::model::activity::tool_kind(call);
    let out = tv::output_text(call);
    let mut target = tv::target(kind, rec.as_ref());
    if kind == ToolKind::Shell {
        target = tv::display_command(&target);
    }
    let caption_line = tv::caption(kind, rec.as_ref());
    let id = item.id.as_str();
    let mut card = ToolCard::new(id, glyph(kind), verb(cx, kind, call));
    card.error = error_line(cx, call);
    if !target.is_empty() {
        card.copy = Some(target.clone());
    }
    if matches!(
        kind,
        ToolKind::Read | ToolKind::Edit | ToolKind::Write | ToolKind::Patch
    ) && !target.is_empty()
        && !target.contains('\n')
    {
        card.open = Some(target.clone());
        if matches!(kind, ToolKind::Edit | ToolKind::Write | ToolKind::Patch) {
            card.diff = Some(target.clone());
        }
    }
    let mut failed = false;

    // Header title and caption (App `headerTitle` / `headerCaption`).
    match kind {
        ToolKind::Read | ToolKind::Edit | ToolKind::Write | ToolKind::Patch => {
            card.title = tv::basename(&target).to_string();
            card.caption = if kind == ToolKind::Patch {
                tv::dirname(&target).to_string()
            } else {
                caption_line.clone()
            };
        }
        ToolKind::Web => match tv::split_url(&target) {
            Some((host, path)) => {
                card.title = host;
                card.caption = path;
            }
            None => card.title = target.clone(),
        },
        _ => {
            card.title = if target.is_empty() {
                call.title.clone().unwrap_or_default()
            } else {
                target.clone()
            };
            card.caption = caption_line.clone();
            // Claude says what a command is for; that is the better second line.
            if kind == ToolKind::Shell {
                if let Some(d) = rec
                    .as_ref()
                    .and_then(|r| r.get("description"))
                    .and_then(Value::as_str)
                    .filter(|d| !d.trim().is_empty())
                {
                    card.caption = d.trim().to_string();
                }
            }
        }
    }
    if card.title.is_empty() {
        card.title = call.title.clone().unwrap_or_default();
    }
    // A path as a title reads as its file name, over its folder.
    if (card.title.starts_with('/') || card.title.starts_with("~/")) && card.caption.is_empty() {
        card.caption = tv::dirname(&card.title).to_string();
        card.title = tv::basename(&card.title).to_string();
    }

    if let Some(ms) = tv::sleep_ms(call, rec.as_ref()) {
        card.glyph = &glyphs::TIME;
        card.verb = format!("{} · {}", cx.t("Wait"), seconds(ms));
        card.title.clear();
        card.state = card_state(cx, call, false);
        card.body = output_body(cx, &out);
        return card.build(cx);
    }

    match kind {
        ToolKind::Shell => {
            let exit = tv::shell_exit(call, &out);
            let timed_out = tv::shell_timed_out(call);
            // An exit code is news only when it is not 0.
            if let Some(code) = exit.filter(|c| *c != 0) {
                card.chips
                    .push(chip(cx.k, format!("exit {code}"), cx.k.c.danger.fg));
            }
            if timed_out {
                card.chips
                    .push(chip(cx.k, cx.t("timed out"), cx.k.c.warning.fg));
            }
            failed = exit.is_some_and(|c| c != 0) || timed_out;
            let mut body = col().key("shell").w_full().gap(8.0);
            // The pane's title is the command already.
            if !target.is_empty() && !cx.pane {
                body = body.child(command_line(cx, &target));
            }
            if let Some(diff) = files::inline_diff(cx, &item.id) {
                body = body.child(diff);
                if let Some((_, a, r)) = files::diff_rows(cx, &item.id) {
                    card.chips.extend(files::diff_chips(cx, a, r));
                }
            } else if !out.stdout.trim().is_empty() {
                body = body.child(mono(cx, "out", &out.stdout, OUTPUT_LINES));
            }
            card.body = Some(body);
            let detached = call.background
                || rec
                    .as_ref()
                    .is_some_and(|r| r.get("background") == Some(&Value::Bool(true)));
            if tv::pending(call.state) && !cx.stopped() && !detached {
                let asid = cx.asid.to_string();
                card.actions.push(
                    Button::new(cx.t("Run in background"))
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            s.send(Command::BackgroundSession {
                                asid: AgentSessionId(asid.clone()),
                            })
                        })
                        .build(cx.k),
                );
            }
        }
        ToolKind::Read => {
            let is_image_read = !crate::model::media::tool_image_refs(call).is_empty()
                || item
                    .image_assets
                    .iter()
                    .flatten()
                    .any(|a| a.unavailable_reason.is_none() && a.mime.starts_with("image/"));
            if is_image_read {
                card.glyph = &rune_kit::glyphs::FILE_IMAGE;
                card.verb = cx.t("Image").to_string();
            }
            card.open_file_on_press = true;
            card.body = files::read_body(cx, call, &target);
        }
        ToolKind::Edit | ToolKind::Write | ToolKind::Patch => {
            let (body, chips) = files::change_body(cx, item, call, kind);
            card.body = body;
            card.chips = chips;
        }
        ToolKind::Glob => {
            let groups = tv::group_paths(&out.stdout);
            count_chip(
                cx,
                call,
                &mut card,
                groups.iter().map(|g| g.files.len()).sum(),
            );
            card.body = if groups.is_empty() {
                output_body(cx, &out)
            } else {
                Some(glob_body(cx, &groups))
            };
        }
        ToolKind::Grep => {
            let groups = tv::group_grep(&out.stdout);
            count_chip(
                cx,
                call,
                &mut card,
                groups.iter().map(|g| g.lines.len()).sum(),
            );
            card.body = if groups.is_empty() {
                output_body(cx, &out)
            } else {
                Some(grep_body(cx, &groups))
            };
        }
        ToolKind::Search => {
            count_chip(cx, call, &mut card, 0);
            // A count alone (Cursor's `{totalMatches}`) is the chip, not a body.
            if !call.output.as_ref().is_some_and(Value::is_object) {
                card.body = output_body(cx, &out);
            }
        }
        ToolKind::Web => {
            if let Some(t) = tv::meta_str(call, &["contentType", "content_type", "mime"]) {
                let t = t.split(';').next().unwrap_or(t).trim().to_string();
                card.chips.push(chip(cx.k, t, cx.k.c.text_muted));
            }
            if let Some(p) = tv::meta_str(call, &["provider", "engine"]) {
                card.chips
                    .push(chip(cx.k, p.to_string(), cx.k.c.text_muted));
            }
            let hits = tv::web_hits(call);
            if !hits.is_empty() {
                count_chip(cx, call, &mut card, hits.len());
                card.body = Some(web_hits_body(cx, &hits));
            } else if !out.stdout.trim().is_empty() {
                let (shown, hidden) = super::cap_lines(&out.stdout, 80);
                let mut body = col()
                    .key("web")
                    .w_full()
                    .gap(4.0)
                    .child(prose(cx, "web", &shown));
                if hidden > 0 {
                    body = body.child(super::more_lines(cx, hidden));
                }
                card.body = Some(body);
            }
        }
        ToolKind::Subagent => subagent(cx, call, rec.as_ref(), &out, &mut card),
        ToolKind::Skill => {
            if let Some(name) = tv::meta_str(call, &["name", "title"]) {
                card.title = name.to_string();
            }
            if let Some(dir) = tv::meta_str(call, &["directory", "dir", "path"]) {
                card.caption = dir.to_string();
            }
            let description = rec
                .as_ref()
                .and_then(|r| r.get("description"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| out.stdout.clone());
            if !description.trim().is_empty() {
                let (shown, hidden) = super::cap_lines(&description, 60);
                let mut body = col()
                    .key("skill")
                    .w_full()
                    .child(prose(cx, "skill", &shown));
                if hidden > 0 {
                    body = body.child(super::more_lines(cx, hidden));
                }
                card.body = Some(body);
            }
        }
        ToolKind::Todo => {
            let items = tv::todo_items(rec.as_ref());
            if !items.is_empty() {
                return todo_card(cx, id, &items);
            }
            card.body = generic_body(cx, item, call, &out);
        }
        ToolKind::Question => {
            super::question::question_card(cx, item, call, rec.as_ref(), &out, &mut card)
        }
        ToolKind::Execute => {
            failed = tv::execute_errored(call);
            if failed {
                card.chips.push(chip(cx.k, cx.t("error"), cx.k.c.danger.fg));
            }
            let mut body = col().key("exec").w_full().gap(8.0);
            if let Some(code_text) = rec
                .as_ref()
                .and_then(|r| r.get("code"))
                .and_then(Value::as_str)
            {
                body = body.child(code(cx, "code", code_text, Some("javascript"), 60));
            }
            let calls = tv::execute_calls(call);
            for (i, c) in calls.iter().take(12).enumerate() {
                body = body.child(execute_row(cx, i, c));
            }
            if calls.len() > 12 {
                body = body.child(more_count(cx, calls.len() - 12));
            }
            if !out.stdout.trim().is_empty() {
                body = body.child(mono(cx, "out", &out.stdout, OUTPUT_LINES));
            }
            card.body = Some(body);
        }
        ToolKind::Browser | ToolKind::Mcp => {
            if let Some((_, a, r)) = files::diff_rows(cx, &item.id) {
                card.chips.extend(files::diff_chips(cx, a, r));
            }
            card.body = generic_body(cx, item, call, &out);
        }
    }

    // While the input is still arriving, its arguments are all there is.
    if tv::pending(call.state) && !cx.stopped() && (kind != ToolKind::Shell || target.is_empty()) {
        if let Some(line) = rec
            .as_ref()
            .map(tv::argument_line)
            .filter(|l| !l.is_empty())
        {
            card.preview = Some(
                text(line)
                    .font(cx.k.ty.mono)
                    .color(cx.k.c.text_faint)
                    .max_lines(2)
                    .w_full(),
            );
        }
    }
    // Unified image/file card for any tool that read or returned media/files.
    if let Some(media_card) = images::tool_media_preview(cx, item, call, &target) {
        card.preview = Some(media_card);
    }
    if let Some(ms) = tv::duration_ms(call).filter(|ms| *ms >= 1000) {
        if card.chips.is_empty() || kind == ToolKind::Shell {
            card.chips.push(
                text(seconds(ms))
                    .font(cx.k.ty.small)
                    .color(cx.k.c.text_faint)
                    .single_line(),
            );
        }
    }
    if out.truncated && card.body.is_some() {
        card.chips
            .push(chip(cx.k, cx.t("Truncated"), cx.k.c.warning.fg));
    }
    card.state = card_state(cx, call, failed);
    card.build(cx)
}

fn count_chip(cx: &Tcx, call: &ToolCall, card: &mut ToolCard, counted: usize) {
    let n = tv::result_count(call).map_or(counted, |n| n as usize);
    if n == 0 && tv::pending(call.state) {
        return;
    }
    let label = if n == 1 {
        cx.t("1 result").to_string()
    } else {
        format!("{n} {}", cx.t("results"))
    };
    card.chips.push(chip(cx.k, label, cx.k.c.text_muted));
}

fn output_body(cx: &Tcx, out: &Output) -> Option<El> {
    (!out.stdout.trim().is_empty()).then(|| mono(cx, "out", &out.stdout, OUTPUT_LINES))
}

fn command_line(cx: &Tcx, command: &str) -> El {
    row()
        .key("cmd")
        .w_full()
        .gap(8.0)
        .child(text("$").font(cx.k.ty.mono).color(cx.k.c.text_faint))
        .child(
            text(command.to_string())
                .font(cx.k.ty.mono)
                .color(cx.k.c.text_accent)
                .wrap_anywhere()
                .selectable(true)
                .selection_color(cx.k.selection())
                .shrink()
                .grow(1.0),
        )
}

/// Unknown tools: their arguments (as JSON) and what they returned.
fn generic_body(cx: &Tcx, item: &TimelineItem, call: &ToolCall, out: &Output) -> Option<El> {
    let mut body = col().key("generic").w_full().gap(8.0);
    let mut any = false;
    let input = match &call.input {
        Value::Object(m) if !m.is_empty() => Some(Value::Object(m.clone())),
        Value::Array(a) if !a.is_empty() => Some(Value::Array(a.clone())),
        _ => None,
    };
    // Cursor's `createPlan` (and the like) carry their document in `plan`.
    if let Some(plan) = call
        .input
        .get("plan")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        let (shown, hidden) = super::cap_lines(plan, 80);
        body = body.child(prose(cx, "plan", &shown));
        if hidden > 0 {
            body = body.child(super::more_lines(cx, hidden));
        }
        return Some(body);
    }
    if let Some(input) = input {
        let pretty = serde_json::to_string_pretty(&input).unwrap_or_default();
        body = body.child(caption(cx.k, cx.t("Input")));
        body = body.child(code(cx, "input", &pretty, Some("json"), 40));
        any = true;
    }
    if let Some(diff) = files::inline_diff(cx, &item.id) {
        body = body.child(caption(cx.k, cx.t("Output")));
        body = body.child(diff);
        any = true;
    } else if !out.stdout.trim().is_empty() {
        body = body.child(caption(cx.k, cx.t("Output")));
        let marked = ["\n#", "\n- ", "\n* ", "```", "|---", "**"]
            .iter()
            .any(|m| out.stdout.contains(m))
            || out.stdout.starts_with('#');
        body = body.child(if marked {
            let (shown, hidden) = super::cap_lines(&out.stdout, 80);
            let mut b = col().key("md").w_full().child(prose(cx, "out", &shown));
            if hidden > 0 {
                b = b.child(super::more_lines(cx, hidden));
            }
            b
        } else {
            mono(cx, "out", &out.stdout, OUTPUT_LINES)
        });
        any = true;
    }
    any.then_some(body)
}

fn web_hits_body(cx: &Tcx, hits: &[tv::WebHit]) -> El {
    let k = cx.k;
    let mut body = col().key("hits").w_full().gap(8.0);
    for (i, hit) in hits.iter().take(10).enumerate() {
        let host = tv::split_url(&hit.url).map(|(h, _)| h).unwrap_or_default();
        let mut block = col().key(format!("h{i}")).w_full().gap(1.0).child(
            text(hit.title.clone())
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .single_line()
                .truncate(),
        );
        block = block.child(caption(k, host));
        if !hit.snippet.is_empty() {
            block = block.child(
                text(hit.snippet.clone())
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .max_lines(2),
            );
        }
        body = body.child(block);
    }
    if hits.len() > 10 {
        body = body.child(more_count(cx, hits.len() - 10));
    }
    body
}

fn glob_body(cx: &Tcx, groups: &[tv::PathGroup]) -> El {
    let k = cx.k;
    let mut body = col().key("glob").w_full().gap(8.0);
    for (gi, group) in groups.iter().take(8).enumerate() {
        let mut block = col().key(format!("g{gi}")).w_full().gap(2.0).child(
            text(if group.directory.is_empty() {
                "/".to_string()
            } else {
                group.directory.clone()
            })
            .font(k.ty.small_medium)
            .color(k.c.text_muted)
            .single_line()
            .truncate_head()
            .w_full(),
        );
        for (fi, name) in group.files.iter().take(12).enumerate() {
            let path = if group.directory.is_empty() {
                name.clone()
            } else {
                format!("{}/{name}", group.directory)
            };
            block = block.child(
                k.interactive(
                    row()
                        .key(format!("f{fi}"))
                        .w_full()
                        .gap(6.0)
                        .px(4.0)
                        .py(1.0)
                        .radius(k.radius.sm)
                        .center_y()
                        .child(icon(&glyphs::DOCUMENT, 11.0).color(k.c.icon_faint))
                        .child(
                            text(name.clone())
                                .font(k.ty.mono)
                                .color(k.c.text_base)
                                .single_line()
                                .truncate_middle()
                                .shrink(),
                        ),
                )
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut UiState| s.open_timeline_file(&path)),
            );
        }
        if group.files.len() > 12 {
            block = block.child(more_count(cx, group.files.len() - 12));
        }
        body = body.child(block);
    }
    if groups.len() > 8 {
        body = body.child(more_count(cx, groups.len() - 8));
    }
    body
}

fn grep_body(cx: &Tcx, groups: &[tv::GrepFile]) -> El {
    let k = cx.k;
    let mut body = col().key("grep").w_full().gap(8.0);
    for (gi, group) in groups.iter().take(12).enumerate() {
        let path = group.file.clone();
        let mut block = col().key(format!("g{gi}")).w_full().gap(1.0).child(
            k.interactive(
                text(group.file.clone())
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .single_line()
                    .truncate_head()
                    .w_full(),
            )
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut UiState| s.open_timeline_file(&path)),
        );
        for (li, (n, line)) in group.lines.iter().take(8).enumerate() {
            block = block.child(
                row()
                    .key(format!("l{li}"))
                    .w_full()
                    .gap(8.0)
                    .child(
                        text(n.map(|n| n.to_string()).unwrap_or_default())
                            .font(k.ty.mono)
                            .color(k.c.text_faint)
                            .w(36.0)
                            .single_line(),
                    )
                    .child(
                        text(line.clone())
                            .font(k.ty.mono)
                            .color(k.c.text_muted)
                            .single_line()
                            .truncate()
                            .shrink()
                            .grow(1.0),
                    ),
            );
        }
        if group.lines.len() > 8 {
            block = block.child(more_count(cx, group.lines.len() - 8));
        }
        body = body.child(block);
    }
    if groups.len() > 12 {
        body = body.child(more_count(cx, groups.len() - 12));
    }
    body
}

fn execute_row(cx: &Tcx, i: usize, c: &tv::ExecuteCall) -> El {
    let k = cx.k;
    let color = match c.ok {
        Some(false) => k.c.danger.icon,
        None => k.c.warning.icon,
        Some(true) => k.c.success.icon,
    };
    row()
        .key(format!("call{i}"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(col().size(6.0, 6.0).radius(3.0).fill(color))
        .child(
            text(c.name.clone())
                .font(k.ty.small_medium)
                .color(if c.ok == Some(false) {
                    k.c.danger.fg
                } else {
                    k.c.text_base
                }),
        )
        .child(
            text(c.input.clone())
                .font(k.ty.mono)
                .color(k.c.text_faint)
                .single_line()
                .truncate()
                .shrink(),
        )
}

/// App `subagentPresentation` and its inline body.
fn subagent(
    cx: &Tcx,
    call: &ToolCall,
    rec: Option<&Map<String, Value>>,
    out: &Output,
    card: &mut ToolCard,
) {
    let k = cx.k;
    let child = call
        .child_session_id
        .as_deref()
        .and_then(|c| cx.s.session_by_id(c));
    let get = |key: &str| {
        rec.and_then(|r| r.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let identity = ["agent", "agentID", "agent_id", "subagent_type"]
        .iter()
        .find_map(|k| get(k))
        .map(str::to_string)
        .or_else(|| tv::meta_str(call, &["agentPath"]).map(str::to_string));
    let summary = get("description")
        .map(str::to_string)
        .or_else(|| get("prompt").map(|p| tv::first_line(p).to_string()))
        .or_else(|| child.map(|c| c.title.clone()).filter(|t| !t.is_empty()));
    card.title = summary
        .clone()
        .or_else(|| call.title.clone())
        .unwrap_or_default();
    card.caption = identity.unwrap_or_default();
    let (result, envelope_state) = tv::strip_subagent_envelope(&out.stdout);
    let state = child
        .map(|c| format!("{:?}", c.status).to_ascii_lowercase())
        .or_else(|| tv::meta_str(call, &["status"]).map(str::to_string))
        .or(envelope_state);
    if let Some(state) = state.as_deref() {
        let (label, color) = match state {
            "busy" | "working" | "starting" | "retry" => (cx.t("Working"), k.c.warning.fg),
            "idle" => (cx.t("Idle"), k.c.text_muted),
            "completed" => (cx.t("Completed"), k.c.success.fg),
            "failed" | "error" => (cx.t("Failed"), k.c.danger.fg),
            "interrupted" | "shutdown" | "stopped" => (cx.t("Stopped"), k.c.text_muted),
            "blocked" => (cx.t("Needs input"), k.c.warning.fg),
            _ => ("", k.c.text_muted),
        };
        if !label.is_empty() {
            card.chips.push(chip(k, label, color));
        }
    }
    let mut body = col().key("sub").w_full().gap(8.0);
    if !result.trim().is_empty() {
        let (shown, hidden) = super::cap_lines(&result, 80);
        body = body.child(prose(cx, "result", &shown));
        if hidden > 0 {
            body = body.child(super::more_lines(cx, hidden));
        }
    } else {
        if let Some(prompt) = get("prompt") {
            body = body
                .child(caption(k, cx.t("Prompt")))
                .child(prose(cx, "prompt", prompt));
        }
        body = body.child(caption(
            k,
            if call.child_session_id.is_some() {
                cx.t(
                    "This activity has no result attached. Open the session to read the conversation."
                )
            } else {
                cx.t("This activity has no result attached.")
            },
        ));
    }
    card.body = Some(body);
    if let Some(child_id) = call.child_session_id.clone() {
        let view = child_id.clone();
        let parent = cx.asid.to_owned();
        let split_id = child_id.clone();
        let split_parent = parent.clone();
        let open_parent = parent.clone();
        let in_tile = cx.s.tile_of(&child_id).is_some();
        card.actions.push(
            Button::new(if in_tile {
                cx.t("Tiled")
            } else {
                cx.t("Split view")
            })
            .variant(if in_tile {
                ButtonVariant::Outline
            } else {
                ButtonVariant::Ghost
            })
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut UiState| {
                s.remember_subagent_context(&split_id, Some(&split_parent));
                s.open_in_tile(&split_id);
            })
            .build(k),
        );
        card.actions.push(
            Button::new(cx.t("Details"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| s.open_detail(&parent, &view))
                .build(k),
        );
        card.actions.push(
            Button::new(cx.t("Open session"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .build(k)
                .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| {
                    s.remember_subagent_context(&child_id, Some(&open_parent));
                    let mods = tx.mods();
                    if mods.ctrl || mods.cmd || mods.alt || mods.shift {
                        s.open_in_tile(&child_id);
                    } else {
                        s.open_session(&child_id);
                    }
                }),
        );
    }
}

/// A checklist (a todo tool or a `Todo` part): "N of M done" over the items.
pub fn todo_card(cx: &Tcx, id: &str, items: &[(String, bool)]) -> El {
    let k = cx.k;
    let done = items.iter().filter(|(_, d)| *d).count();
    let mut card = ToolCard::new(id, &glyphs::TASK_LIST, cx.t("Tasks"));
    card.title = format!("{done}/{} {}", items.len(), cx.t("done"));
    card.open_default = true;
    let mut list = col().key("todo").w_full().gap(4.0);
    for (i, (label, finished)) in items.iter().enumerate() {
        list = list.child(
            row()
                .key(format!("todo-{i}"))
                .w_full()
                .gap(8.0)
                .child(
                    icon(
                        if *finished {
                            &glyphs::COMPLETED
                        } else {
                            &glyphs::CHOICE
                        },
                        14.0,
                    )
                    .color(if *finished {
                        k.c.success.icon
                    } else {
                        k.c.icon_faint
                    })
                    .mt(3.0),
                )
                .child(
                    {
                        let line = text(label.clone());
                        if *finished {
                            line.strike(0, label.len(), None)
                        } else {
                            line
                        }
                    }
                    .font(k.ty.ui)
                    .color(if *finished {
                        k.c.text_muted
                    } else {
                        k.c.text_base
                    })
                    .wrap()
                    .shrink()
                    .grow(1.0),
                ),
        );
    }
    card.body = Some(list);
    card.build(cx)
}

/// A shell run outside the tool loop (`Session.Message.Shell`).
pub fn shell_part(cx: &Tcx, item: &TimelineItem) -> El {
    let AgentPart::Shell {
        command,
        status,
        exit,
        output,
        truncated,
        ..
    } = &item.part
    else {
        return col();
    };
    let k = cx.k;
    let mut card = ToolCard::new(&item.id, &glyphs::TERMINAL, cx.t("Shell"));
    card.title = command.clone();
    if let Some(code) = exit.filter(|c| *c != 0.0) {
        card.chips
            .push(chip(k, format!("exit {code}"), k.c.danger.fg));
    }
    card.copy = Some(command.clone());
    if *truncated {
        card.chips.push(chip(k, cx.t("Truncated"), k.c.warning.fg));
    }
    card.state = match status.as_str() {
        "running" | "pending" if !cx.stopped() => CardState::Running,
        "running" | "pending" => CardState::Stopped,
        _ if exit.is_some_and(|e| e != 0.0) => CardState::Failed,
        _ => CardState::Done,
    };
    let mut body = col()
        .key("shell")
        .w_full()
        .gap(8.0)
        .child(command_line(cx, command));
    if let Some(out) = output.as_ref().filter(|o| !o.trim().is_empty()) {
        body = body.child(mono(cx, "out", out, OUTPUT_LINES));
    }
    card.body = Some(body);
    card.build(cx)
}
