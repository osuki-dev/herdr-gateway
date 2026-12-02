//! Settings → Computers → Manage remote computer:
//! lifecycle status, self-update / restart (with busy confirmation gate),
//! remote label & delegation settings, paired devices, and pairing invites.
//! Never exposes a remote Stop action.

use rune::{col, el, row as hrow, text, El, Key, TextEdit, Tx};
use rune_kit::{ButtonVariant, Kit, TextInput};

use super::{button, choice, field, flag, group, group_action, link_button, row, status, Tone};
use crate::hub::{
    RemoteComputerInspection, RemoteGatewayOpResult, REMOTE_GATEWAY_MANUAL_UPGRADE_CMD,
};
use crate::model::commands::Command;
use crate::model::inbox::{RemoteActionOutcome, RemoteComputerActionKind};
use crate::platform::update::{self, GatewayStatus, RELEASE_CACHE_TTL};
use crate::ui::copy::{tr, tr_ref};
use crate::ui::{ago, now_ms, ToastLevel, UiState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteBusyKind {
    Update { channel: Option<String> },
    Restart,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteBusyConfirm {
    pub kind: RemoteBusyKind,
    pub conflict: crate::hub::RemoteBusyConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RemoteLifecycleState {
    #[default]
    Idle,
    Updating,
    Restarting,
}

#[derive(Default)]
pub(crate) struct RemoteComputerState {
    pub inspecting: bool,
    pub last_checked_at: Option<std::time::Instant>,
    pub inspection: Option<RemoteComputerInspection>,
    pub inspect_error: Option<String>,
    pub channel_override: Option<String>,
    pub action_busy: bool,
    pub lifecycle: RemoteLifecycleState,
    pub pre_action_generation: Option<String>,
    pub busy_confirm: Option<RemoteBusyConfirm>,
    pub action_error: Option<String>,
    pub rename_input: TextEdit,
    pub rename_synced: String,
    pub revoke_confirm: Option<String>,
    pub revoking_device: Option<String>,
    pub minting_code: bool,
    pub invite: Option<crate::hub::RemotePairingInvite>,
}

impl UiState {
    pub(crate) fn manage_remote_computer(&mut self, id: &str) {
        if self.managed_remote_computer.as_deref() == Some(id) {
            self.managed_remote_computer = None;
            return;
        }
        self.managed_remote_computer = Some(id.to_owned());
        let fallback_name = self.computer_name(id);
        let should_inspect = {
            let state = self.remote_computers.entry(id.to_owned()).or_default();
            if state.rename_input.text.is_empty() && !fallback_name.is_empty() {
                state.rename_input = TextEdit::new(fallback_name.clone());
                state.rename_synced = fallback_name;
            }
            !state.inspecting
                && (state.inspection.is_none()
                    || state
                        .last_checked_at
                        .is_none_or(|t| t.elapsed() >= RELEASE_CACHE_TTL))
        };
        if should_inspect {
            self.inspect_remote_computer(id, None, false);
        }
    }

    pub(crate) fn inspect_remote_computer(
        &mut self,
        id: &str,
        channel: Option<String>,
        force_check: bool,
    ) {
        if matches!(id, "" | "local" | "self" | "all") {
            return;
        }
        let chosen_channel = {
            let state = self.remote_computers.entry(id.to_owned()).or_default();
            if state.inspecting && !force_check {
                return;
            }
            if let Some(ch) = channel {
                state.channel_override = Some(ch);
            }
            state.inspecting = true;
            state.inspect_error = None;
            state.channel_override.clone()
        };
        self.send(Command::InspectRemoteComputer {
            computer_id: id.to_owned(),
            channel: chosen_channel,
            force_check,
        });
    }

    pub(crate) fn trigger_remote_update(&mut self, id: &str, confirm_busy: bool) {
        let Some((channel, valid)) = self.remote_computers.get_mut(id).map(|state| {
            if state.action_busy || state.lifecycle != RemoteLifecycleState::Idle {
                return (None, false);
            }
            let channel = state.channel_override.clone().or_else(|| {
                state
                    .inspection
                    .as_ref()
                    .and_then(|insp| insp.update.as_ref())
                    .map(|upd| upd.channel.clone())
                    .filter(|c| !c.is_empty())
            });
            state.action_busy = true;
            state.lifecycle = RemoteLifecycleState::Updating;
            state.pre_action_generation =
                state.inspection.as_ref().and_then(|i| i.generation.clone());
            state.action_error = None;
            if confirm_busy {
                state.busy_confirm = None;
            }
            (channel, true)
        }) else {
            // Allow triggering update when initiated directly from About before Manage opened.
            let state = self.remote_computers.entry(id.to_owned()).or_default();
            state.action_busy = true;
            state.lifecycle = RemoteLifecycleState::Updating;
            state.pre_action_generation = None;
            state.action_error = None;
            self.send(Command::UpdateRemoteGateway {
                computer_id: id.to_owned(),
                channel: None,
                confirm_busy,
            });
            return;
        };
        if !valid {
            return;
        }
        self.send(Command::UpdateRemoteGateway {
            computer_id: id.to_owned(),
            channel,
            confirm_busy,
        });
    }

    pub(crate) fn trigger_remote_restart(&mut self, id: &str, confirm_busy: bool) {
        let state = self.remote_computers.entry(id.to_owned()).or_default();
        if state.action_busy || state.lifecycle != RemoteLifecycleState::Idle {
            return;
        }
        state.action_busy = true;
        state.lifecycle = RemoteLifecycleState::Restarting;
        state.pre_action_generation = state.inspection.as_ref().and_then(|i| i.generation.clone());
        state.action_error = None;
        if confirm_busy {
            state.busy_confirm = None;
        }
        self.send(Command::RestartRemoteGateway {
            computer_id: id.to_owned(),
            confirm_busy,
        });
    }

    pub(crate) fn cancel_remote_busy_confirm(&mut self, id: &str) {
        if let Some(state) = self.remote_computers.get_mut(id) {
            state.busy_confirm = None;
        }
    }

    pub(crate) fn rename_remote_gateway(&mut self, id: &str) {
        let Some(name) = self.remote_computers.get_mut(id).and_then(|state| {
            if state.action_busy || state.lifecycle != RemoteLifecycleState::Idle {
                return None;
            }
            let trimmed = state.rename_input.text.trim().to_owned();
            if trimmed.is_empty() || trimmed == state.rename_synced.trim() {
                return None;
            }
            state.action_busy = true;
            state.action_error = None;
            Some(trimmed)
        }) else {
            return;
        };
        self.send(Command::RenameRemoteGateway {
            computer_id: id.to_owned(),
            name,
        });
    }

    pub(crate) fn toggle_remote_accept_delegations(&mut self, id: &str, accept: bool) {
        let state = self.remote_computers.entry(id.to_owned()).or_default();
        if state.action_busy || state.lifecycle != RemoteLifecycleState::Idle {
            return;
        }
        state.action_busy = true;
        state.action_error = None;
        self.send(Command::SetRemoteAcceptDelegations {
            computer_id: id.to_owned(),
            accept,
        });
    }

    pub(crate) fn press_remote_revoke(&mut self, id: &str, device_id: &str, confirm: bool) {
        let Some(state) = self.remote_computers.get_mut(id) else {
            return;
        };
        if state.revoking_device.is_some() {
            return;
        }
        let revocable = state.inspection.as_ref().is_some_and(|insp| {
            insp.paired_devices
                .iter()
                .any(|d| d.id == device_id && !d.current)
        });
        if !revocable {
            return;
        }
        if confirm {
            if state.revoke_confirm.as_deref() != Some(device_id) {
                return;
            }
            state.revoke_confirm = None;
            state.revoking_device = Some(device_id.to_owned());
            self.send(Command::RevokeRemoteDevice {
                computer_id: id.to_owned(),
                device_id: device_id.to_owned(),
            });
        } else {
            state.revoke_confirm = Some(device_id.to_owned());
        }
    }

    pub(crate) fn cancel_remote_revoke(&mut self, id: &str) {
        if let Some(state) = self.remote_computers.get_mut(id) {
            state.revoke_confirm = None;
        }
    }

    pub(crate) fn mint_remote_pairing_code(&mut self, id: &str) {
        let state = self.remote_computers.entry(id.to_owned()).or_default();
        if state.minting_code {
            return;
        }
        state.minting_code = true;
        state.action_error = None;
        self.send(Command::MintRemotePairingCode {
            computer_id: id.to_owned(),
        });
    }

    pub(crate) fn on_remote_computer_inspected(
        &mut self,
        computer_id: String,
        result: Result<RemoteComputerInspection, String>,
    ) {
        let lang = self.cfg.general.language;
        let fallback_name = self.computer_name(&computer_id);
        let state = self
            .remote_computers
            .entry(computer_id.clone())
            .or_default();
        let prev_lifecycle = state.lifecycle;
        state.inspecting = false;

        match result {
            Ok(insp) => {
                state.last_checked_at = Some(std::time::Instant::now());
                state.inspect_error = None;
                let still_pre_restart = prev_lifecycle != RemoteLifecycleState::Idle
                    && insp.generation.is_some()
                    && insp.generation == state.pre_action_generation;
                let synced_label = insp.label.clone().unwrap_or(fallback_name);
                let user_unedited = state.rename_input.text.trim() == state.rename_synced.trim()
                    || state.rename_input.text.trim().is_empty();
                if user_unedited && !synced_label.is_empty() {
                    state.rename_input = TextEdit::new(synced_label.clone());
                    state.rename_synced = synced_label;
                }
                let version_detail = insp.gateway_version.as_ref().map(|v| format!("v{v}"));
                state.inspection = Some(insp);
                if still_pre_restart {
                    state.lifecycle = prev_lifecycle;
                } else {
                    state.lifecycle = RemoteLifecycleState::Idle;
                    state.action_busy = false;
                    state.pre_action_generation = None;
                    match prev_lifecycle {
                        RemoteLifecycleState::Updating => {
                            self.notify(
                                ToastLevel::Success,
                                tr(lang, "Remote Gateway updated"),
                                version_detail,
                            );
                        }
                        RemoteLifecycleState::Restarting => {
                            self.notify(
                                ToastLevel::Success,
                                tr(lang, "Remote Gateway restarted"),
                                version_detail,
                            );
                        }
                        RemoteLifecycleState::Idle => {}
                    }
                }
            }
            Err(err) => {
                state.inspect_error = Some(err.clone());
                if prev_lifecycle != RemoteLifecycleState::Idle {
                    state.lifecycle = RemoteLifecycleState::Idle;
                    state.action_busy = false;
                    state.pre_action_generation = None;
                    self.toast_error(tr_ref(lang, "Remote Gateway action failed"), Some(err));
                }
            }
        }
    }

    pub(crate) fn on_remote_computer_action(
        &mut self,
        computer_id: String,
        action: RemoteComputerActionKind,
        result: Result<RemoteActionOutcome, String>,
    ) {
        let lang = self.cfg.general.language;
        let mut toast_msg: Option<(ToastLevel, String, Option<String>)> = None;
        let mut updated_name_for_cfg: Option<String> = None;

        {
            let state = self
                .remote_computers
                .entry(computer_id.clone())
                .or_default();
            state.action_busy = false;
            match (action, result) {
                (action_kind, Ok(RemoteActionOutcome::GatewayOp(op))) => {
                    let is_restart = matches!(action_kind, RemoteComputerActionKind::Restart);
                    let channel = match action_kind {
                        RemoteComputerActionKind::Update { channel } => channel,
                        _ => None,
                    };
                    match op {
                        RemoteGatewayOpResult::Accepted { target_version, .. } => {
                            state.lifecycle = if is_restart {
                                RemoteLifecycleState::Restarting
                            } else {
                                RemoteLifecycleState::Updating
                            };
                            state.busy_confirm = None;
                            state.action_error = None;
                            toast_msg = Some((
                                ToastLevel::Info,
                                tr(
                                    lang,
                                    if is_restart {
                                        "Remote Gateway restart started"
                                    } else {
                                        "Remote Gateway update started"
                                    },
                                ),
                                target_version.map(|v| format!("v{v}")),
                            ));
                        }
                        RemoteGatewayOpResult::UpToDate {
                            current_version, ..
                        } => {
                            state.lifecycle = RemoteLifecycleState::Idle;
                            state.pre_action_generation = None;
                            state.busy_confirm = None;
                            state.action_error = None;
                            if let Some(insp) = &mut state.inspection {
                                if let Some(upd) = &mut insp.update {
                                    upd.update_available = false;
                                }
                            }
                            toast_msg = Some((
                                ToastLevel::Info,
                                tr(lang, "Up to date"),
                                current_version.map(|v| format!("v{v}")),
                            ));
                        }
                        RemoteGatewayOpResult::Busy(conflict) => {
                            state.lifecycle = RemoteLifecycleState::Idle;
                            state.pre_action_generation = None;
                            state.busy_confirm = Some(RemoteBusyConfirm {
                                kind: if is_restart {
                                    RemoteBusyKind::Restart
                                } else {
                                    RemoteBusyKind::Update { channel }
                                },
                                conflict,
                            });
                        }
                        RemoteGatewayOpResult::Blocked { reason } => {
                            state.lifecycle = RemoteLifecycleState::Idle;
                            state.pre_action_generation = None;
                            state.busy_confirm = None;
                            state.action_error = Some(reason.clone());
                            toast_msg = Some((
                                ToastLevel::Error,
                                tr(lang, "Update/restart blocked"),
                                Some(reason),
                            ));
                        }
                    }
                }
                (RemoteComputerActionKind::Rename, Ok(RemoteActionOutcome::Renamed(name))) => {
                    state.action_error = None;
                    state.rename_synced = name.clone();
                    state.rename_input = TextEdit::new(name.clone());
                    if let Some(insp) = &mut state.inspection {
                        insp.label = Some(name.clone());
                    }
                    updated_name_for_cfg = Some(name.clone());
                    toast_msg = Some((
                        ToastLevel::Success,
                        tr(lang, "Remote Gateway renamed"),
                        Some(name),
                    ));
                }
                (
                    RemoteComputerActionKind::SetAcceptDelegations(_),
                    Ok(RemoteActionOutcome::AcceptDelegations(accept)),
                ) => {
                    state.action_error = None;
                    if let Some(insp) = &mut state.inspection {
                        insp.accept_delegations = Some(accept);
                        insp.fleet_settings_error = None;
                    }
                    toast_msg = Some((
                        ToastLevel::Success,
                        tr(lang, "Delegation setting updated"),
                        None,
                    ));
                }
                (
                    RemoteComputerActionKind::RevokeDevice(_),
                    Ok(RemoteActionOutcome::DeviceRevoked(dev_id)),
                ) => {
                    state.revoking_device = None;
                    state.action_error = None;
                    if let Some(insp) = &mut state.inspection {
                        insp.paired_devices.retain(|d| d.id != dev_id);
                    }
                    toast_msg =
                        Some((ToastLevel::Success, tr(lang, "Remote device revoked"), None));
                }
                (RemoteComputerActionKind::RevokeDevice(_), Err(err)) => {
                    state.revoking_device = None;
                    state.action_error = Some(err.clone());
                    toast_msg = Some((
                        ToastLevel::Error,
                        tr(lang, "Could not revoke device access"),
                        Some(err),
                    ));
                }
                (
                    RemoteComputerActionKind::MintPairingCode,
                    Ok(RemoteActionOutcome::PairingCode(invite)),
                ) => {
                    state.minting_code = false;
                    state.action_error = None;
                    let code = invite.code.clone();
                    state.invite = Some(invite);
                    toast_msg = Some((
                        ToastLevel::Success,
                        tr(lang, "Pairing code created"),
                        Some(code),
                    ));
                }
                (RemoteComputerActionKind::MintPairingCode, Err(err)) => {
                    state.minting_code = false;
                    state.action_error = Some(err.clone());
                    toast_msg = Some((
                        ToastLevel::Error,
                        tr(lang, "Remote Gateway action failed"),
                        Some(err),
                    ));
                }
                (
                    RemoteComputerActionKind::Update { .. } | RemoteComputerActionKind::Restart,
                    Err(err),
                ) => {
                    state.lifecycle = RemoteLifecycleState::Idle;
                    state.pre_action_generation = None;
                    state.action_error = Some(err.clone());
                    toast_msg = Some((
                        ToastLevel::Error,
                        tr(lang, "Remote Gateway action failed"),
                        Some(err),
                    ));
                }
                (_, Err(err)) => {
                    state.action_error = Some(err.clone());
                    toast_msg = Some((
                        ToastLevel::Error,
                        tr(lang, "Remote Gateway action failed"),
                        Some(err),
                    ));
                }
                _ => {}
            }
        }

        if let Some(name) = updated_name_for_cfg {
            self.cfg
                .computers
                .entry(computer_id.clone())
                .or_default()
                .name = name.clone();
            for peer in &mut self.peers {
                if peer.server_id == computer_id {
                    peer.name = name.clone();
                }
            }
        }
        if let Some((level, title, detail)) = toast_msg {
            self.notify(level, title, detail);
        }
    }
}

pub(super) fn pill(k: &Kit, key: &str, label: &str, color: rune::Color) -> El {
    hrow()
        .key(key.to_string())
        .px(8.0)
        .py(3.0)
        .radius(k.radius.sm)
        .fill(color.alpha(0.14))
        .border(1.0, color.alpha(0.4))
        .child(text(label.to_string()).font(k.ty.small_medium).color(color))
}

pub(super) fn row_badges(s: &UiState, k: &Kit, id: &str) -> Vec<El> {
    let lang = s.cfg.general.language;
    let Some(state) = s.remote_computers.get(id) else {
        return Vec::new();
    };
    let Some(insp) = &state.inspection else {
        return Vec::new();
    };
    let mut badges = Vec::new();
    if let Some(ver) = &insp.gateway_version {
        badges.push(pill(
            k,
            &format!("ver-{id}"),
            &format!("v{ver}"),
            k.c.text_muted,
        ));
    }
    let update_available = insp.update.as_ref().is_some_and(|u| u.update_available)
        || matches!(
            insp.fallback_release_status,
            Some(GatewayStatus::Available { .. } | GatewayStatus::Manual { .. })
        );
    if update_available {
        badges.push(pill(
            k,
            &format!("upd-{id}"),
            tr_ref(lang, "Update available"),
            k.c.text_accent,
        ));
    } else if insp.upgrade_required {
        badges.push(pill(
            k,
            &format!("upg-{id}"),
            tr_ref(lang, "Manual upgrade"),
            k.c.warning.icon,
        ));
    }
    badges
}

pub(super) fn busy_confirmation_banner(
    k: &Kit,
    lang: crate::config::Language,
    id: &str,
    confirm: &RemoteBusyConfirm,
) -> El {
    let tr_s = |key| tr_ref(lang, key);
    let counts = format!(
        "{}: {} · {}: {}",
        tr_s("Active tasks"),
        confirm.conflict.active_tasks,
        tr_s("Open terminal sessions"),
        confirm.conflict.active_pty_sessions,
    );
    let cid_confirm = id.to_owned();
    let cid_cancel = id.to_owned();
    let kind = confirm.kind.clone();
    col()
        .key(format!("remote-busy-confirm-{id}"))
        .w_full()
        .gap(8.0)
        .px(12.0)
        .py(10.0)
        .radius(k.radius.md)
        .fill(k.c.warning.icon.alpha(0.10))
        .border(1.0, k.c.warning.icon.alpha(0.45))
        .child(text(counts).font(k.ty.ui_medium).color(k.c.text_base))
        .child(
            text(tr(
                lang,
                "This Gateway has active workloads. Continuing will interrupt active sessions.",
            ))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap(),
        )
        .child(
            hrow()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(
                    button(tr_s("Confirm"))
                        .variant(ButtonVariant::Danger)
                        .on_press(move |s: &mut UiState| match &kind {
                            RemoteBusyKind::Update { .. } => {
                                s.trigger_remote_update(&cid_confirm, true);
                            }
                            RemoteBusyKind::Restart => {
                                s.trigger_remote_restart(&cid_confirm, true);
                            }
                        })
                        .build(k)
                        .key(format!("remote-busy-confirm-btn-{id}")),
                )
                .child(
                    button(tr_s("Cancel"))
                        .on_press(move |s: &mut UiState| s.cancel_remote_busy_confirm(&cid_cancel))
                        .build(k)
                        .key(format!("remote-busy-cancel-btn-{id}")),
                ),
        )
}

pub(super) fn manual_upgrade_banner(k: &Kit, lang: crate::config::Language, id: &str) -> El {
    let tr_s = |key| tr_ref(lang, key);
    let cmd_str = REMOTE_GATEWAY_MANUAL_UPGRADE_CMD.to_owned();
    col()
        .key(format!("remote-manual-upgrade-{id}"))
        .w_full()
        .gap(8.0)
        .px(12.0)
        .py(10.0)
        .radius(k.radius.md)
        .fill(k.c.layer_02.alpha(0.65))
        .border(1.0, k.c.border_weak.alpha(0.6))
        .child(
            text(tr(lang, "Gateway upgrade required"))
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
        .child(
            text(tr(
                lang,
                "This remote Gateway does not support remote updates or restarts yet. Upgrade it once manually on that computer:",
            ))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap(),
        )
        .child(
            hrow()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(
                    el().px(10.0)
                        .py(6.0)
                        .radius(k.radius.sm)
                        .fill(k.c.bg_base)
                        .border(1.0, k.c.border_weak.alpha(0.5))
                        .child(
                            text(cmd_str.clone())
                                .font(k.ty.mono)
                                .color(k.c.text_base),
                        ),
                )
                .child(
                    button(tr_s("Copy command"))
                        .on_press_tx(move |s: &mut UiState, tx: &mut Tx| {
                            tx.copy(cmd_str.clone());
                            s.toast(tr(lang, "Copied to clipboard"), Some(cmd_str.clone()));
                        })
                        .build(k)
                        .key(format!("remote-copy-upgrade-{id}")),
                )
                .child(link_button(
                    k,
                    &format!("remote-upgrade-docs-{id}"),
                    tr_s("View downloads"),
                    update::GATEWAY_INSTALL_URL,
                )),
        )
}

pub(super) fn groups(s: &UiState, k: &Kit, id: &str) -> Vec<El> {
    let lang = s.cfg.general.language;
    let tr_s = |key| tr_ref(lang, key);
    let Some(state) = s.remote_computers.get(id) else {
        return Vec::new();
    };
    let name = s.computer_name(id);
    let title = format!("{} · {name}", tr_s("Manage remote computer"));

    let id_check = id.to_owned();
    let id_close = id.to_owned();
    let header_actions = hrow()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(
            button(tr_s(if state.inspecting {
                "Checking…"
            } else {
                "Check Update"
            }))
            .disabled(state.inspecting || state.lifecycle != RemoteLifecycleState::Idle)
            .on_press(move |s: &mut UiState| s.inspect_remote_computer(&id_check, None, true))
            .build(k)
            .key(format!("remote-check-{id}")),
        )
        .child(
            button(tr_s("Close"))
                .on_press(move |s: &mut UiState| {
                    if s.managed_remote_computer.as_deref() == Some(id_close.as_str()) {
                        s.managed_remote_computer = None;
                    }
                })
                .build(k)
                .key(format!("remote-close-{id}")),
        );

    let Some(insp) = &state.inspection else {
        let mut rows = vec![status(
            k,
            &format!("remote-loading-{id}"),
            if state.inspect_error.is_some() {
                Tone::Bad
            } else {
                Tone::Quiet
            },
            state
                .inspect_error
                .clone()
                .unwrap_or_else(|| tr(lang, "Checking…")),
        )];
        if let Some(err) = &state.action_error {
            rows.push(status(
                k,
                &format!("remote-act-err-{id}"),
                Tone::Bad,
                err.clone(),
            ));
        }
        return vec![group_action(
            k,
            &format!("remote-computer-panel-{id}"),
            &title,
            header_actions,
            rows,
        )];
    };

    let mut update_rows = Vec::new();

    if let Some(err) = &state.inspect_error {
        update_rows.push(status(
            k,
            &format!("remote-inspect-err-{id}"),
            Tone::Bad,
            err.clone(),
        ));
    }
    if let Some(err) = &state.action_error {
        update_rows.push(status(
            k,
            &format!("remote-action-err-{id}"),
            Tone::Bad,
            err.clone(),
        ));
    }

    if insp.upgrade_required {
        let ver_summary = match &insp.fallback_release_status {
            Some(GatewayStatus::Available {
                installed, latest, ..
            })
            | Some(GatewayStatus::Manual {
                installed, latest, ..
            }) => format!("v{installed} → {latest} {}", tr_s("available")),
            Some(GatewayStatus::Current { installed }) => {
                format!("v{installed} · {}", tr_s("Up to date"))
            }
            Some(GatewayStatus::NoRelease { installed }) => {
                format!(
                    "v{installed} · {}",
                    tr_s("No published version in this channel")
                )
            }
            Some(GatewayStatus::Failed(err)) => format!("{}: {err}", tr_s("Check failed")),
            _ => insp
                .gateway_version
                .as_ref()
                .map(|v| format!("v{v}"))
                .unwrap_or_default(),
        };
        if !ver_summary.is_empty() {
            update_rows.push(row(
                k,
                &format!("remote-ver-legacy-{id}"),
                tr_s("Version & updates"),
                &ver_summary,
                pill(
                    k,
                    &format!("remote-legacy-pill-{id}"),
                    tr_s("Manual upgrade"),
                    k.c.warning.icon,
                ),
            ));
        }
        update_rows.push(manual_upgrade_banner(k, lang, id));
    } else if let Some(upd) = &insp.update {
        let ver_detail = match state.lifecycle {
            RemoteLifecycleState::Updating => tr(lang, "Updating Gateway…"),
            RemoteLifecycleState::Restarting => tr(lang, "Restarting Gateway…"),
            RemoteLifecycleState::Idle => {
                if let Some(err) = &upd.check_error {
                    format!("v{} · {}: {err}", upd.current_version, tr_s("Check failed"))
                } else if upd.update_available {
                    match &upd.latest_version {
                        Some(latest) => {
                            format!("v{} → {latest} {}", upd.current_version, tr_s("available"))
                        }
                        None => format!("v{} · {}", upd.current_version, tr_s("Update available")),
                    }
                } else {
                    format!("v{} · {}", upd.current_version, tr_s("Up to date"))
                }
            }
        };

        let id_upd = id.to_owned();
        let id_rst = id.to_owned();
        let mut lifecycle_btns = hrow().gap(8.0).center_y().flex_wrap();
        let busy_self =
            state.inspecting || state.action_busy || state.lifecycle != RemoteLifecycleState::Idle;
        if upd.update_available || state.lifecycle == RemoteLifecycleState::Updating {
            lifecycle_btns = lifecycle_btns.child(
                button(tr_s(if state.lifecycle == RemoteLifecycleState::Updating {
                    "Updating…"
                } else {
                    "Update Gateway"
                }))
                .variant(ButtonVariant::Submit)
                .disabled(busy_self || !upd.can_self_update)
                .on_press(move |s: &mut UiState| s.trigger_remote_update(&id_upd, false))
                .build(k)
                .key(format!("remote-update-btn-{id}")),
            );
        }
        let busy_rst = busy_self;
        lifecycle_btns = lifecycle_btns.child(
            button(tr_s(
                if state.lifecycle == RemoteLifecycleState::Restarting {
                    "Restarting…"
                } else {
                    "Restart Gateway"
                },
            ))
            .disabled(busy_rst || !upd.can_restart)
            .on_press(move |s: &mut UiState| s.trigger_remote_restart(&id_rst, false))
            .build(k)
            .key(format!("remote-restart-btn-{id}")),
        );

        update_rows.push(row(
            k,
            &format!("remote-ver-{id}"),
            tr_s("Version & updates"),
            &ver_detail,
            lifecycle_btns,
        ));

        if let Some(blocker) = &upd.blocker_reason {
            if !blocker.trim().is_empty() {
                update_rows.push(status(
                    k,
                    &format!("remote-blocker-{id}"),
                    Tone::Quiet,
                    blocker.clone(),
                ));
            }
        }

        let ch_source = state
            .channel_override
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or(upd.channel.as_str());
        let ch_idx = usize::from(ch_source == "preview");
        let id_ch = id.to_owned();
        update_rows.push(row(
            k,
            &format!("remote-channel-{id}"),
            tr_s("Release channel"),
            tr_s("Channel used when checking or installing remote updates."),
            choice(
                k,
                &format!("remote-ch-{id}"),
                &[tr_s("Stable"), tr_s("Preview")],
                ch_idx,
                move |s: &mut UiState, idx: usize| {
                    let ch = if idx == 1 { "preview" } else { "stable" };
                    s.inspect_remote_computer(&id_ch, Some(ch.to_owned()), true);
                },
            ),
        ));

        if let Some(confirm) = &state.busy_confirm {
            update_rows.push(busy_confirmation_banner(k, lang, id, confirm));
        }
    }

    // Group 2: Rename & delegations
    let mut settings_rows = Vec::new();
    let label_dirty = {
        let trimmed = state.rename_input.text.trim();
        !trimmed.is_empty() && trimmed != state.rename_synced.trim()
    };
    let id_edit = id.to_owned();
    let id_enter = id.to_owned();
    let id_save = id.to_owned();
    settings_rows.push(row(
        k,
        &format!("remote-rename-{id}"),
        tr_s("Computer name"),
        tr_s("Shown on paired phones and other computers."),
        hrow()
            .gap(8.0)
            .center_y()
            .child(field(
                TextInput::new(&state.rename_input)
                    .label(tr_s("Computer name"))
                    .placeholder("workstation")
                    .on_edit(move |s: &mut UiState| {
                        &mut s
                            .remote_computers
                            .entry(id_edit.clone())
                            .or_default()
                            .rename_input
                    })
                    .on_key(move |s: &mut UiState, ev: &rune::KeyEvent, _: &mut Tx| {
                        if ev.key == Key::Enter && !ev.mods.shift {
                            s.rename_remote_gateway(&id_enter);
                            return true;
                        }
                        false
                    }),
                &state.rename_input,
                k,
                &format!("remote-rename-input-{id}"),
            ))
            .child(
                button(tr_s("Save"))
                    .variant(if label_dirty {
                        ButtonVariant::Submit
                    } else {
                        ButtonVariant::Neutral
                    })
                    .disabled(
                        state.action_busy
                            || state.lifecycle != RemoteLifecycleState::Idle
                            || !label_dirty,
                    )
                    .on_press(move |s: &mut UiState| s.rename_remote_gateway(&id_save))
                    .build(k)
                    .key(format!("remote-rename-save-{id}")),
            ),
    ));

    if let Some(accept) = insp.accept_delegations {
        let id_deleg = id.to_owned();
        settings_rows.push(row(
            k,
            &format!("remote-deleg-{id}"),
            tr_s("Accept Delegations"),
            tr_s("Allow other Gateways to delegate tasks to this computer."),
            flag(
                k,
                &format!("remote-deleg-{id}"),
                accept,
                tr_s("Accept Delegations"),
                move |s: &mut UiState| s.toggle_remote_accept_delegations(&id_deleg, !accept),
            ),
        ));
    } else {
        settings_rows.push(row(
            k,
            &format!("remote-deleg-{id}"),
            tr_s("Accept Delegations"),
            insp.fleet_settings_error.as_deref().unwrap_or_else(|| {
                tr_s("Fleet settings require a newer Gateway or are unavailable.")
            }),
            pill(k, &format!("remote-deleg-na-{id}"), "—", k.c.text_muted),
        ));
    }

    // Group 3: Paired devices & pairing invite
    let id_mint = id.to_owned();
    let devices_action = button(tr_s(if state.minting_code {
        "Minting…"
    } else {
        "Create Pairing Code"
    }))
    .disabled(state.minting_code)
    .on_press(move |s: &mut UiState| s.mint_remote_pairing_code(&id_mint))
    .build(k)
    .key(format!("remote-mint-code-{id}"));

    let mut device_rows = Vec::new();
    if let Some(invite) = &state.invite {
        let code_copy = invite.code.clone();
        let peer_url = s.peer_url(id);
        let mut invite_actions = hrow().gap(8.0).center_y().flex_wrap().child(
            button(tr_s("Copy code"))
                .on_press_tx(move |s: &mut UiState, tx: &mut Tx| {
                    tx.copy(code_copy.clone());
                    s.toast(tr(lang, "Copied to clipboard"), Some(code_copy.clone()));
                })
                .build(k)
                .key(format!("remote-copy-code-{id}")),
        );
        if let Some(url) = peer_url.clone() {
            let url_copy = url.clone();
            invite_actions = invite_actions.child(
                button(tr_s("Copy address"))
                    .on_press_tx(move |s: &mut UiState, tx: &mut Tx| {
                        tx.copy(url_copy.clone());
                        s.toast(tr(lang, "Copied to clipboard"), Some(url_copy.clone()));
                    })
                    .build(k)
                    .key(format!("remote-copy-url-{id}")),
            );
        }
        let expiry_note = if invite.expires_in_ms <= 90_000 {
            tr(lang, "Expires in ~1 minute.")
        } else {
            let mins = ((invite.expires_in_ms / 1000) + 30) / 60;
            tr_ref(lang, "Expires in ~{min} minutes.").replace("{min}", &mins.to_string())
        };
        let invite_summary = format!(
            "{} {expiry_note}",
            tr_ref(lang, "Share this code with another Gateway to link it.")
        );
        let invite_detail = match peer_url {
            Some(url) => format!("{}: {} · {}", tr_s("Gateway address"), url, invite_summary),
            None => invite_summary,
        };
        device_rows.push(row(
            k,
            &format!("remote-invite-{id}"),
            &format!("{}: {}", tr_s("Pairing code"), invite.code),
            &invite_detail,
            invite_actions,
        ));
    }

    if let Some(err) = &insp.paired_devices_error {
        device_rows.push(status(
            k,
            &format!("remote-devices-err-{id}"),
            Tone::Bad,
            err.clone(),
        ));
    } else if insp.paired_devices.is_empty() {
        device_rows.push(
            text(tr_s("No paired devices reported"))
                .font(k.ty.ui)
                .color(k.c.text_muted),
        );
    } else {
        let now = now_ms();
        for d in &insp.paired_devices {
            let kind_label = tr_ref(
                lang,
                if d.kind.as_deref() == Some("gateway") {
                    "Gateway"
                } else {
                    "App"
                },
            );
            let seen = d
                .last_seen_unix_ms
                .filter(|t| *t > 0)
                .map(|t| format!("{} · {}", tr(lang, "Last seen"), ago(t, now, lang)))
                .unwrap_or_default();
            let detail = if seen.is_empty() {
                kind_label.to_owned()
            } else {
                format!("{kind_label} · {seen}")
            };

            let control = if d.current {
                pill(
                    k,
                    &format!("remote-dev-self-{id}-{}", d.id),
                    tr_s("This device"),
                    k.c.text_accent,
                )
            } else {
                let confirm = state.revoke_confirm.as_deref() == Some(d.id.as_str());
                let pending = state.revoking_device.as_deref() == Some(d.id.as_str());
                let any_pending = state.revoking_device.is_some();
                let cid = id.to_owned();
                let did = d.id.clone();
                let mut revoke_btn = button(tr_s(if pending {
                    "Revoking…"
                } else if confirm {
                    "Confirm revoke"
                } else {
                    "Revoke access"
                }))
                .disabled(any_pending)
                .on_press(move |s: &mut UiState| s.press_remote_revoke(&cid, &did, confirm));
                if confirm {
                    revoke_btn = revoke_btn.variant(ButtonVariant::Danger);
                }
                let primary = revoke_btn
                    .build(k)
                    .key(format!("remote-dev-revoke-{id}-{}", d.id));
                if confirm {
                    let cid_cancel = id.to_owned();
                    hrow().gap(6.0).center_y().flex_wrap().child(primary).child(
                        button(tr_s("Cancel"))
                            .on_press(move |s: &mut UiState| {
                                s.cancel_remote_revoke(&cid_cancel);
                            })
                            .build(k)
                            .key(format!("remote-dev-cancel-{id}-{}", d.id)),
                    )
                } else {
                    primary
                }
            };
            device_rows.push(row(
                k,
                &format!("remote-dev-{id}-{}", d.id),
                &d.name,
                &detail,
                control,
            ));
        }
    }

    vec![
        group_action(
            k,
            &format!("remote-computer-lifecycle-{id}"),
            &title,
            header_actions,
            update_rows,
        ),
        group(
            k,
            &format!("remote-computer-settings-{id}"),
            tr_s("Rename & delegations"),
            settings_rows,
        ),
        group_action(
            k,
            &format!("remote-computer-devices-{id}"),
            tr_s("Remote paired devices"),
            devices_action,
            device_rows,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ComputerProfile;
    use crate::hub::{RemoteBusyConflict, RemotePairedDevice, RemoteUpdateStatus};
    use crate::model::commands;
    use crate::model::inbox::Update;

    fn remote_ui_fixture() -> (UiState, commands::CommandReceiver) {
        let (sender, mut receiver) = commands::channel();
        let mut s = UiState::new(sender);
        s.splash = None;
        s.cfg.computers.insert(
            "mini".into(),
            ComputerProfile {
                name: "Mac mini".into(),
                url: Some("http://100.64.0.10:23847".into()),
                token: Some("tok-mini".into()),
                device_id: Some("dev-self".into()),
                ..Default::default()
            },
        );
        while receiver.try_recv().is_ok() {}
        (s, receiver)
    }

    fn modern_inspection(update_available: bool, current_ver: &str) -> RemoteComputerInspection {
        RemoteComputerInspection {
            computer_id: "mini".into(),
            label: Some("Mac mini".into()),
            server_id: Some("mini".into()),
            generation: Some(format!("gen-{current_ver}")),
            gateway_version: Some(current_ver.into()),
            capabilities: vec![crate::hub::REMOTE_GATEWAY_UPDATE_CAPABILITY.into()],
            supports_remote_update: true,
            upgrade_required: false,
            update: Some(RemoteUpdateStatus {
                current_version: current_ver.into(),
                latest_version: Some("0.14.3".into()),
                update_available,
                channel: "stable".into(),
                can_self_update: true,
                can_restart: true,
                blocker_reason: None,
                release_url: None,
                check_error: None,
                active_tasks: 0,
                active_pty_sessions: 0,
            }),
            fallback_release_status: None,
            accept_delegations: Some(true),
            fleet_settings_error: None,
            paired_devices: vec![
                RemotePairedDevice {
                    id: "dev-self".into(),
                    name: "This Desktop".into(),
                    paired_unix_ms: 100,
                    last_seen_unix_ms: Some(200),
                    kind: Some("app".into()),
                    server_id: None,
                    current: true,
                },
                RemotePairedDevice {
                    id: "dev-phone".into(),
                    name: "My Phone".into(),
                    paired_unix_ms: 90,
                    last_seen_unix_ms: Some(150),
                    kind: Some("app".into()),
                    server_id: None,
                    current: false,
                },
            ],
            paired_devices_error: None,
        }
    }

    #[test]
    fn manage_remote_computer_respects_cache_ttl_until_force_check() {
        let (mut s, mut receiver) = remote_ui_fixture();

        // Opening Manage first time triggers cached inspect (`force_check: false`).
        s.manage_remote_computer("mini");
        assert_eq!(s.managed_remote_computer.as_deref(), Some("mini"));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::InspectRemoteComputer {
                computer_id,
                force_check: false,
                ..
            }) if computer_id == "mini"
        ));

        s.apply_updates(vec![Update::RemoteComputerInspected {
            computer_id: "mini".into(),
            result: Ok(modern_inspection(true, "0.14.2")),
        }]);

        // Collapse and reopen within TTL -> uses cached inspection without network command.
        s.manage_remote_computer("mini");
        assert!(s.managed_remote_computer.is_none());
        s.manage_remote_computer("mini");
        assert_eq!(s.managed_remote_computer.as_deref(), Some("mini"));
        assert!(receiver.try_recv().is_err());

        // Explicit Check Update sends `force_check: true`.
        s.inspect_remote_computer("mini", None, true);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::InspectRemoteComputer {
                computer_id,
                force_check: true,
                ..
            }) if computer_id == "mini"
        ));
    }

    #[test]
    fn busy_conflict_shows_confirm_gate_and_retries_with_confirm_busy() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let mut layer = Vec::new();
            let settings = super::super::view(s, &Kit::neutral(true), &mut layer);
            rune_kit::root(settings, layer)
        }
        let (mut s, mut receiver) = remote_ui_fixture();
        s.mode = crate::ui::Mode::Settings;
        s.settings_tab = crate::ui::SettingsTab::Computers;
        s.manage_remote_computer("mini");
        while receiver.try_recv().is_ok() {}
        s.apply_updates(vec![Update::RemoteComputerInspected {
            computer_id: "mini".into(),
            result: Ok(modern_inspection(true, "0.14.2")),
        }]);

        let mut rt = rune::Runtime::new(s, view, (1120.0, 900.0), rune::Env::new(true, 1.0));
        // Never expose a remote Stop button.
        rt.frame(0.0);
        assert!(rt.find("remote-stop-mini").is_none());

        let mut time = 0.0;
        let mut click = |rt: &mut rune::Runtime<UiState>, key: &str| {
            for _ in 0..20 {
                time += 1.0 / 60.0;
                rt.frame(time);
            }
            let (x, y) = rt
                .find(key)
                .unwrap_or_else(|| panic!("missing element {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            time += 1.0 / 60.0;
            rt.frame(time);
        };

        // Clicking Update dispatches confirm_busy: false.
        click(&mut rt, "remote-update-btn-mini");
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::UpdateRemoteGateway {
                computer_id,
                confirm_busy: false,
                ..
            }) if computer_id == "mini"
        ));

        // Gateway responds 409 busy -> UI surfaces confirmation banner and Confirm retries with confirm_busy: true.
        rt.update(|s, _| {
            s.apply_updates(vec![Update::RemoteComputerAction {
                computer_id: "mini".into(),
                action: RemoteComputerActionKind::Update {
                    channel: Some("stable".into()),
                },
                result: Ok(RemoteActionOutcome::GatewayOp(RemoteGatewayOpResult::Busy(
                    RemoteBusyConflict {
                        message: "Busy workloads".into(),
                        active_tasks: 2,
                        active_pty_sessions: 1,
                    },
                ))),
            }]);
        });
        click(&mut rt, "remote-busy-confirm-btn-mini");
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::UpdateRemoteGateway {
                computer_id,
                confirm_busy: true,
                ..
            }) if computer_id == "mini"
        ));

        // Accepted sets Updating lifecycle, then recovery inspection emits success toast and returns Idle.
        rt.update(|s, _| {
            s.toasts.clear();
            s.apply_updates(vec![Update::RemoteComputerAction {
                computer_id: "mini".into(),
                action: RemoteComputerActionKind::Update {
                    channel: Some("stable".into()),
                },
                result: Ok(RemoteActionOutcome::GatewayOp(
                    RemoteGatewayOpResult::Accepted {
                        status: "updating".into(),
                        current_version: Some("0.14.2".into()),
                        target_version: Some("0.14.3".into()),
                        channel: Some("stable".into()),
                    },
                )),
            }]);
        });
        assert_eq!(
            rt.state.remote_computers["mini"].lifecycle,
            RemoteLifecycleState::Updating
        );
        // Overlapping inspect with the old process generation keeps Updating intact and blocks rename.
        rt.update(|s, _| {
            s.toasts.clear();
            s.apply_updates(vec![Update::RemoteComputerInspected {
                computer_id: "mini".into(),
                result: Ok(modern_inspection(true, "0.14.2")),
            }]);
            s.remote_computers.get_mut("mini").unwrap().rename_input =
                TextEdit::new("Should Not Send Mid-Update");
            s.rename_remote_gateway("mini");
        });
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            rt.state.remote_computers["mini"].lifecycle,
            RemoteLifecycleState::Updating
        );
        assert!(rt.state.toasts.is_empty());

        // Recovery inspect with a new generation returns Idle and emits success toast.
        rt.update(|s, _| {
            s.apply_updates(vec![Update::RemoteComputerInspected {
                computer_id: "mini".into(),
                result: Ok(modern_inspection(false, "0.14.3")),
            }]);
        });
        assert_eq!(
            rt.state.remote_computers["mini"].lifecycle,
            RemoteLifecycleState::Idle
        );
        assert!(rt
            .state
            .toasts
            .iter()
            .any(|t| t.title.contains("updated") || t.detail.as_deref() == Some("v0.14.3")));
    }

    #[test]
    fn upgrade_required_and_current_device_protection_render_safely() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let mut layer = Vec::new();
            let settings = super::super::view(s, &Kit::neutral(true), &mut layer);
            rune_kit::root(settings, layer)
        }
        let (mut s, mut receiver) = remote_ui_fixture();
        s.mode = crate::ui::Mode::Settings;
        s.settings_tab = crate::ui::SettingsTab::Computers;
        s.manage_remote_computer("mini");
        while receiver.try_recv().is_ok() {}
        let mut legacy = modern_inspection(false, "0.13.5");
        legacy.supports_remote_update = false;
        legacy.upgrade_required = true;
        legacy.update = None;
        legacy.capabilities.clear();
        legacy.fallback_release_status = Some(GatewayStatus::Manual {
            installed: "0.13.5".into(),
            latest: "0.14.3".into(),
            channel: "stable".into(),
            remote: true,
        });
        s.apply_updates(vec![Update::RemoteComputerInspected {
            computer_id: "mini".into(),
            result: Ok(legacy),
        }]);

        let mut rt = rune::Runtime::new(s, view, (1120.0, 1400.0), rune::Env::new(true, 1.0));
        let mut time = 0.0;
        for _ in 0..20 {
            time += 1.0 / 60.0;
            rt.frame(time);
        }
        let mut click = |rt: &mut rune::Runtime<UiState>, key: &str| {
            for _ in 0..20 {
                time += 1.0 / 60.0;
                rt.frame(time);
            }
            let (x, y) = rt
                .find(key)
                .unwrap_or_else(|| panic!("missing element {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            time += 1.0 / 60.0;
            rt.frame(time);
        };

        // Manual upgrade banner with copy button renders; self-update/restart buttons do not.
        assert!(rt.find("remote-manual-upgrade-mini").is_some());
        assert!(rt.find("remote-copy-upgrade-mini").is_some());
        assert!(rt.find("remote-update-btn-mini").is_none());

        // Current device cannot be revoked; non-current device uses inline confirm then revokes.
        assert!(rt.find("remote-dev-self-mini-dev-self").is_some());
        assert!(rt.find("remote-dev-revoke-mini-dev-self").is_none());
        click(&mut rt, "remote-dev-revoke-mini-dev-phone");
        assert!(receiver.try_recv().is_err());
        assert!(rt.find("remote-dev-cancel-mini-dev-phone").is_some());
        click(&mut rt, "remote-dev-revoke-mini-dev-phone");
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::RevokeRemoteDevice {
                computer_id,
                device_id,
            }) if computer_id == "mini" && device_id == "dev-phone"
        ));
    }

    #[test]
    fn about_page_wires_active_remote_computer_to_remote_update_flow() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let kit = Kit::neutral(true);
            rune_kit::root(
                col().w_full().children(super::super::about::page(s, &kit)),
                Vec::new(),
            )
        }
        let (mut s, mut receiver) = remote_ui_fixture();
        s.cfg.current_computer = "mini".into();

        let mut rt = rune::Runtime::new(s, view, (1100.0, 900.0), rune::Env::new(true, 1.0));
        let mut time = 0.0;
        let mut click = |rt: &mut rune::Runtime<UiState>, key: &str| {
            for _ in 0..20 {
                time += 1.0 / 60.0;
                rt.frame(time);
            }
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            time += 1.0 / 60.0;
            rt.frame(time);
        };

        // Clicking Check on active remote computer sends force-check InspectRemoteComputer.
        click(&mut rt, "gateway-update-action");
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::InspectRemoteComputer {
                computer_id,
                force_check: true,
                ..
            }) if computer_id == "mini"
        ));

        // Once inspected with available remote update, clicking primary button sends UpdateRemoteGateway.
        rt.update(|s, _| {
            s.apply_updates(vec![Update::RemoteComputerInspected {
                computer_id: "mini".into(),
                result: Ok(modern_inspection(true, "0.14.2")),
            }]);
        });
        click(&mut rt, "gateway-update-action");
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::UpdateRemoteGateway {
                computer_id,
                confirm_busy: false,
                ..
            }) if computer_id == "mini"
        ));
    }
}
