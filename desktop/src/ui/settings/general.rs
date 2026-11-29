//! Settings → General: language, where new sessions start, notifications.

use std::path::PathBuf;

use rune::{El, TextEdit, Tx};
use rune_kit::{Kit, TextInput};

use super::{button, edit_of, field, flag, group, label, row, row_with, select, status, Tone};
use crate::config::{ConfigEdit, Language, TerminalOpenMode};
use crate::platform::editors::Editor;
use crate::ui::copy::tr_ref;
use crate::ui::UiState;

pub(super) fn page(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let language = s.cfg.general.language;
    let lang_at = Language::ALL
        .iter()
        .position(|&l| l == language)
        .unwrap_or(0);
    let editor = edit_of(s, "editor", || {
        s.cfg.general.editor_command.clone().unwrap_or_default()
    });
    let notify = s.cfg.notifications.enabled;
    let tray = s.cfg.general.close_to_tray;
    let notify_title = tr_ref(language, "System notifications");
    let tray_title = tr_ref(language, "Keep running in the tray");
    let config_group = group(
        k,
        "general-config-file",
        tr_ref(language, "Configuration File"),
        vec![row_with(
            k,
            "config-file",
            {
                let mut info = label(
                    k,
                    tr_ref(language, "User configuration (JSONC)"),
                    &s.user_config_path.display().to_string(),
                );
                if let Some(err) = &s.user_config_broken {
                    info = info.child(
                        status(
                            k,
                            "user-config-broken",
                            Tone::Bad,
                            format!("{}: {err}", tr_ref(language, "Syntax error")),
                        )
                        .pt(4.0),
                    );
                }
                info
            },
            rune::row()
                .key("config-file-actions")
                .gap(8.0)
                .center_y()
                .child(
                    button(tr_ref(language, "Open config.json"))
                        .on_press(UiState::open_user_config)
                        .build(k)
                        .key("open-user-config"),
                )
                .child(
                    button(tr_ref(language, "Reload Config"))
                        .on_press(UiState::reload_user_config)
                        .build(k)
                        .key("reload-user-config"),
                ),
        )],
    );
    let mut groups = vec![
        group(k, "file-opening", tr_ref(language, "Files"), vec![row(k, "files-in-editor",
            tr_ref(language, "Open files directly in editor"),
            tr_ref(language, "Text and code use the editor below; images keep the built-in preview."),
            flag(k, "files-in-editor", s.cfg.general.files_in_editor, tr_ref(language, "Enabled"),
                |s| s.edit(ConfigEdit::FilesInEditor(!s.cfg.general.files_in_editor))))]),
        group(k, "general-timeline", tr_ref(language, "Timeline"), vec![row(k, "group-tool-calls",
            tr_ref(language, "Group tool calls"),
            tr_ref(language, "Tool calls between two messages fold into one line that shows the latest call; click it for the full list."),
            flag(k, "group-tool-calls", !s.cfg.general.flat_tool_calls, tr_ref(language, "Enabled"),
                |s| s.edit(ConfigEdit::FlatToolCalls(!s.cfg.general.flat_tool_calls))))]),
        group(k, "general-terminal", tr_ref(language, "Terminal"), vec![row(
            k, "terminal-open-mode",
            tr_ref(language, "Default terminal placement"),
            tr_ref(language, "Applies when opening a terminal. Existing terminals stay where they are."),
            select(s, k, layer, "terminal-open-mode",
                &[tr_ref(language, "Docked"), tr_ref(language, "Split"), tr_ref(language, "Floating")],
                match s.cfg.ui.terminal_open_mode {
                    TerminalOpenMode::Docked => 0,
                    TerminalOpenMode::Split => 1,
                    TerminalOpenMode::Floating => 2,
                },
                |s, i| s.edit(ConfigEdit::TerminalOpenMode(match i {
                    1 => TerminalOpenMode::Split,
                    2 => TerminalOpenMode::Floating,
                    _ => TerminalOpenMode::Docked,
                })),
            ),
        )]),
        group(
            k,
            "general-language",
            tr_ref(language, "Language"),
            vec![row(
                k,
                "language",
                tr_ref(language, "Interface language"),
                tr_ref(
                    language,
                    "Applies at once to everything in this window."
                ),
                select(
                    s,
                    k,
                    layer,
                    "language",
                    Language::LABELS,
                    lang_at,
                    |s, i| {
                        s.edit(ConfigEdit::Language(Language::ALL[i]));
                    },
                ),
            )],
        ),
        group(
            k,
            "general-workspace",
            tr_ref(language, "New sessions"),
            vec![
                row(
                    k,
                    "cwd",
                    tr_ref(language, "Default folder"),
                    tr_ref(
                        language,
                        "Where a new session starts when its agent remembers no folder."
                    ),
                    field(
                        TextInput::new(&s.cwd_input)
                            .label(tr_ref(language, "Default folder"))
                            .placeholder(tr_ref(language, "Home folder"))
                            .on_edit(|s: &mut UiState| &mut s.cwd_input)
                            .on_change(|s: &mut UiState, _: &mut Tx| {
                                let text = s.cwd_input.text.trim().to_string();
                                s.edit(ConfigEdit::DefaultCwd(
                                    (!text.is_empty()).then(|| PathBuf::from(text)),
                                ));
                            }),
                        &s.cwd_input,
                        k,
                        "cwd",
                    ),
                ),
                row(
                    k,
                    "open-in",
                    tr_ref(language, "Open projects in"),
                    tr_ref(
                        language,
                        "What “Open in editor” opens a project folder with."
                    ),
                    select(
                        s,
                        k,
                        layer,
                        "open-in",
                        &Editor::LABELS,
                        Editor::ALL
                            .iter()
                            .position(|e| *e == s.cfg.general.editor)
                            .unwrap_or(0),
                        |s, i| s.edit(ConfigEdit::Editor(Editor::ALL[i])),
                    ),
                ),
                row(
                    k,
                    "editor",
                    tr_ref(language, "Editor command"),
                    tr_ref(
                        language,
                        "Optional: a command to run instead, given the folder."
                    ),
                    field(
                        TextInput::new(&editor)
                            .label(tr_ref(language, "Editor command"))
                            .placeholder("code, zed, nvim, …")
                            .on_edit(|s: &mut UiState| {
                                let stored =
                                    s.cfg.general.editor_command.clone().unwrap_or_default();
                                s.agent_inputs
                                    .entry("editor".into())
                                    .or_insert_with(|| TextEdit::new(stored))
                            })
                            .on_change(|s: &mut UiState, _: &mut Tx| {
                                let text = s
                                    .agent_inputs
                                    .get("editor")
                                    .map(|e| e.text.clone())
                                    .unwrap_or_default();
                                s.edit(ConfigEdit::EditorCommand(
                                    (!text.trim().is_empty()).then_some(text),
                                ));
                            }),
                        &editor,
                        k,
                        "editor",
                    ),
                ),
            ],
        ),
        // The App's "Gateway notifications": an approval, a question or a
        // finished turn in a session that is not on screen.
        group(
            k,
            "general-notify",
            tr_ref(language, "Notifications"),
            vec![
                row(
                    k,
                    "notify",
                    notify_title,
                    tr_ref(
                        language,
                        "When a session you are not looking at needs approval, asks a question or finishes."
                    ),
                    flag(k, "notify", notify, notify_title, move |s| {
                        s.edit(ConfigEdit::Notifications(!notify))
                    }),
                ),
                row(
                    k,
                    "tray",
                    tray_title,
                    tr_ref(
                        language,
                        "Closing the window leaves Muqun in the tray, still notifying. Quit from the tray's menu."
                    ),
                    flag(k, "tray", tray, tray_title, move |s| {
                        s.edit(ConfigEdit::CloseToTray(!tray))
                    }),
                ),
            ],
        ),
    ];
    if s.user_config_broken.is_some() {
        groups.insert(0, config_group);
    } else {
        groups.push(config_group);
    }
    groups
}

#[cfg(test)]
mod tests {
    use crate::model::commands::{self, Command};
    use crate::ui::{settings::SettingsTab, Mode, UiState};
    use rune::{Env, Runtime};

    #[test]
    fn general_page_shows_config_file_status_and_triggers_actions() {
        let (tx, mut rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        while rx.try_recv().is_ok() {}
        s.mode = Mode::Settings;
        s.settings_tab = SettingsTab::General;
        s.user_config_path = std::path::PathBuf::from("/tmp/muqun-test/config.json");
        s.user_config_broken = Some("line 2, column 4: expected value".into());

        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 1600.0), Env::new(true, 1.0));
        rt.frame(0.0);

        assert!(rt
            .elements()
            .iter()
            .any(|e| e.key.as_deref() == Some("user-config-broken")));
        let open_pos = rt
            .find("open-user-config")
            .expect("Open config.json button");
        rt.pointer_down(open_pos.0, open_pos.1);
        rt.pointer_up(open_pos.0, open_pos.1);
        rt.frame(1.0 / 60.0);

        let reload_pos = rt.find("reload-user-config").expect("Reload Config button");
        rt.pointer_down(reload_pos.0, reload_pos.1);
        rt.pointer_up(reload_pos.0, reload_pos.1);
        rt.frame(1.0 / 60.0);

        let mut saw_open = false;
        let mut saw_reload = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Command::OpenUserConfig => saw_open = true,
                Command::ReloadUserConfig => saw_reload = true,
                _ => {}
            }
        }
        assert!(saw_open, "expected OpenUserConfig command");
        assert!(saw_reload, "expected ReloadUserConfig command");
    }
}
