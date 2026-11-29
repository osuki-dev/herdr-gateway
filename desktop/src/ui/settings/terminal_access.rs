//! Settings → Computers → Terminal access to your folders (macOS).
//!
//! macOS asks once per place (Documents, Desktop, Downloads, external disks)
//! before a command in a Muqun terminal may open it, and attributes the
//! request to the Gateway's terminal service, not to this app. This card
//! shows the answers the Gateway last saw and lets the user give them all at
//! once while looking, instead of a surprise prompt later. Showing status
//! never asks anything: only "Allow now…" makes the Gateway check, which
//! raises the system prompts for places not yet answered.

use rune::{row as hrow, text, El};
use rune_kit::{ButtonVariant, Kit};

use super::{button, group_action, row};
use crate::hub::{TerminalAccess, TerminalAccessLocation};
use crate::model::commands::Command;
use crate::ui::copy::tr_ref;
use crate::ui::UiState;

/// System Settings → Privacy & Security → Files and Folders. Undocumented and
/// on some versions lands on Privacy & Security only; the card says where to go.
const FILES_AND_FOLDERS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders";

#[derive(Default)]
pub(crate) struct TerminalAccessPanel {
    pub loading: bool,
    pub checking: bool,
    pub data: Option<TerminalAccess>,
    pub error: Option<String>,
}

impl TerminalAccessPanel {
    pub(crate) fn apply(&mut self, result: Result<TerminalAccess, String>) {
        self.loading = false;
        self.checking = false;
        match result {
            Ok(data) => {
                self.data = Some(data);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }
}

impl UiState {
    pub fn refresh_terminal_access(&mut self) {
        if self.terminal_access.loading || self.terminal_access.checking {
            return;
        }
        self.terminal_access.loading = true;
        self.send(Command::LoadTerminalAccess { check: false });
    }

    fn check_terminal_access(&mut self) {
        if self.terminal_access.checking {
            return;
        }
        self.terminal_access.checking = true;
        self.terminal_access.error = None;
        self.send(Command::LoadTerminalAccess { check: true });
    }
}

fn place_title(
    location: &TerminalAccessLocation,
    tr: impl Fn(&'static str) -> &'static str,
) -> String {
    match location.id.as_str() {
        "documents" => tr("Documents").to_owned(),
        "desktop" => tr("Desktop folder").to_owned(),
        "downloads" => tr("Downloads").to_owned(),
        _ => {
            let name = std::path::Path::new(&location.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("{} · {name}", tr("External disk"))
        }
    }
}

fn badge(k: &Kit, label: &str, color: rune::Color) -> El {
    hrow()
        .gap(6.0)
        .px(8.0)
        .py(3.0)
        .center_y()
        .radius(k.radius.sm)
        .fill(color.alpha(0.14))
        .border(1.0, color.alpha(0.35))
        .child(text(label.to_string()).font(k.ty.small_medium).color(color))
}

/// The card, when the connected Gateway reports folder access (macOS).
pub(super) fn group(s: &UiState, k: &Kit) -> Option<El> {
    let panel = &s.terminal_access;
    let data = panel.data.as_ref().filter(|data| data.supported)?;
    let lang = s.cfg.general.language;
    let tr = |key| tr_ref(lang, key);

    let actions = hrow()
        .gap(8.0)
        .flex_wrap()
        .center_y()
        .child(
            button(if panel.checking {
                tr("Checking…")
            } else {
                tr("Allow now…")
            })
            .variant(ButtonVariant::Submit)
            .disabled(panel.checking)
            .on_press(UiState::check_terminal_access)
            .build(k)
            .key("terminal-access-check"),
        )
        .child(
            button(tr("Open Privacy & Security"))
                .on_press(|_: &mut UiState| crate::platform::shell::open_url(FILES_AND_FOLDERS))
                .build(k)
                .key("terminal-access-settings"),
        );

    let mut rows = vec![text(format!(
        "{} {}",
        tr("Commands you or your agents run in Muqun terminals can open your Documents, Desktop and Downloads folders and external disks only after you allow it. macOS asks once for each place."),
        tr("In its prompts and settings macOS calls the terminal “Muqun Terminal”."),
    ))
    .font(k.ty.ui)
    .color(k.c.text_muted)
    .wrap()];
    if panel.checking {
        rows.push(
            text(tr("Answer the macOS prompts that appear now."))
                .font(k.ty.ui)
                .color(k.c.text_base)
                .wrap(),
        );
    }
    if let Some(error) = &panel.error {
        rows.push(
            text(error.clone())
                .font(k.ty.ui)
                .color(k.c.danger.icon)
                .wrap(),
        );
    }
    for (index, location) in data.locations.iter().enumerate() {
        let (label, color, detail) = match location.state.as_str() {
            "allowed" => (tr("Allowed"), k.c.success.icon, location.path.as_str()),
            "denied" => (
                tr("Not allowed"),
                k.c.danger.icon,
                tr("Turn it on in System Settings → Privacy & Security → Files and Folders."),
            ),
            "missing" => (tr("Not found"), k.c.text_muted, location.path.as_str()),
            _ if data.checked_ms.is_none() => (
                tr("Not checked yet"),
                k.c.text_muted,
                location.path.as_str(),
            ),
            _ => (
                tr("No answer yet"),
                k.c.warning.icon,
                location.path.as_str(),
            ),
        };
        rows.push(row(
            k,
            &format!("terminal-access-{index}"),
            &place_title(location, tr),
            detail,
            badge(k, label, color),
        ));
    }
    if data.locations.is_empty() {
        rows.push(
            text(tr("Not checked yet"))
                .font(k.ty.ui)
                .color(k.c.text_muted),
        );
    }
    Some(group_action(
        k,
        "terminal-access",
        tr("Terminal access to your folders"),
        actions,
        rows,
    ))
}
