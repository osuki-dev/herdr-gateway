//! Settings → Agents: each agent the Gateway found, as a group with its
//! standing, account limits, usage, and its configuration as the
//! connected Gateway stores it ([`super::agent_config`]).

use rune::{col, el, row as hrow, text, El};
use rune_kit::Kit;

use super::{empty, flag_disabled, row, status, Tone};
use crate::hub::AgentSettings;
use crate::model::commands::Command;
use crate::ui::agents::Standing;
use crate::ui::copy::tr_ref;
use crate::ui::UiState;

/// What the page knows of the gateway's agent settings. Every value shown
/// is the gateway's own, as last read: a change is sent, then read back.
#[derive(Debug, Default)]
pub struct AgentSettingsView {
    pub loading: bool,
    pub loaded: Option<AgentSettings>,
    /// Why the gateway could not be read.
    pub error: Option<String>,
    /// Agents with a change on its way.
    pub pending: std::collections::HashSet<String>,
    /// The gateway's refusal of the last change, per agent kind.
    pub refused: std::collections::HashMap<String, String>,
}

impl AgentSettingsView {
    pub fn apply_loaded(&mut self, result: Result<AgentSettings, String>) {
        self.loading = false;
        match result {
            Ok(settings) => {
                self.loaded = Some(settings);
                self.error = None;
            }
            Err(err) => {
                // Not reachable: nothing it holds is known now.
                self.loaded = None;
                self.error = Some(err);
            }
        }
    }

    pub fn apply_written(&mut self, kind: String, result: Result<(), String>) {
        self.pending.remove(&kind);
        match result {
            Ok(()) => {
                self.refused.remove(&kind);
            }
            Err(err) => {
                self.refused.insert(kind, err);
            }
        }
    }
}

impl UiState {
    pub fn refresh_agent_settings(&mut self) {
        if self.current_computer() == "all" {
            return;
        }
        self.agent_settings.loading = true;
        self.send(Command::LoadAgentSettings);
    }

    fn set_agent_visibility(&mut self, kind: String, hidden: bool) {
        if !self.agent_settings.pending.insert(kind.clone()) {
            return;
        }
        self.agent_settings.refused.remove(&kind);
        self.send(Command::SetAgentVisibility { kind, hidden });
    }

    fn recheck_agent_sign_in(&mut self, kind: String) {
        if !self.agent_settings.pending.insert(kind.clone()) {
            return;
        }
        self.agent_settings.refused.remove(&kind);
        self.send(Command::RecheckAgentSignIn { kind });
    }
}

/// The settings the gateway holds for agent `id`, as rows.
fn gateway_rows(s: &UiState, k: &Kit, id: &str) -> Vec<El> {
    let language = s.cfg.general.language;
    let view = &s.agent_settings;
    let picker = tr_ref(language, "Show in new-session pickers");
    let Some(settings) = view.loaded.as_ref() else {
        let words = match &view.error {
            Some(err) => format!(
                "{}: {err}",
                tr_ref(language, "Gateway settings unavailable")
            ),
            None => tr_ref(language, "Reading the Gateway's settings…").to_string(),
        };
        let tone = if view.error.is_some() {
            Tone::Bad
        } else {
            Tone::Quiet
        };
        return vec![status(k, &format!("agent-settings-{id}"), tone, words)];
    };
    let Some(agent) = settings.agents.iter().find(|a| a.id == id) else {
        return Vec::new();
    };
    let kind = agent.kind.clone();
    let busy = view.pending.contains(&kind);
    let mut rows = Vec::new();
    let (detail, can) = match (&agent.visibility, settings.can_set_visibility) {
        (Some(_), true) => (
            tr_ref(
                language,
                "Every device of this Gateway lists it when starting a session.",
            ),
            true,
        ),
        _ => (
            tr_ref(
                language,
                "This Gateway cannot change it (needs agent_visibility): update Muqun Gateway.",
            ),
            false,
        ),
    };
    let shown = agent.visibility.as_deref() != Some("hidden");
    let flag_kind = kind.clone();
    rows.push(row(
        k,
        &format!("agent-visibility-{id}"),
        picker,
        detail,
        flag_disabled(
            k,
            &format!("visible-{id}"),
            shown,
            picker,
            !can || busy,
            move |s: &mut UiState| s.set_agent_visibility(flag_kind.clone(), shown),
        ),
    ));
    if agent.sign_in_failed {
        let check_kind = kind.clone();
        let control = super::button(tr_ref(language, "Check again"))
            .disabled(!settings.can_recheck_sign_in || busy)
            .on_press(move |s: &mut UiState| s.recheck_agent_sign_in(check_kind.clone()))
            .build(k)
            .key(format!("agent-signin-{id}"));
        rows.push(row(
            k,
            &format!("agent-signin-row-{id}"),
            tr_ref(language, "Sign-in"),
            tr_ref(
                language,
                "The last session open found it signed out. Sign in on that computer, then check again.",
            ),
            control,
        ));
    }
    if let Some(refusal) = view.refused.get(&kind) {
        rows.push(status(
            k,
            &format!("agent-refused-{id}"),
            Tone::Bad,
            format!(
                "{}: {refusal}",
                tr_ref(language, "Gateway refused the change")
            ),
        ));
    }
    rows
}

/// The agent's header: its mark, name, version and standing.
fn head(s: &UiState, k: &Kit, id: &str, standing: Standing, version: Option<&str>) -> El {
    let language = s.cfg.general.language;
    let brand = crate::ui::agents::color(id, s.dark);
    let name = crate::ui::agents::name(id, &s.agents);
    let mark = el()
        .key("mark")
        .size(32.0, 32.0)
        .radius(k.radius.md)
        .fill(brand.alpha(0.16))
        .center()
        .child(crate::ui::agents::mark(id, 18.0, s.dark))
        .a11y_hidden();
    let (dot_color, standing_color) = match standing {
        Standing::Usable => (k.c.success.icon, k.c.text_base),
        Standing::NeedsSetup | Standing::NeedsUpdate | Standing::Checking => {
            (k.c.bg_accent, k.c.text_base)
        }
        _ => (k.c.text_muted.alpha(0.6), k.c.text_muted),
    };
    let standing_pill = hrow()
        .key("standing-pill")
        .gap(6.0)
        .px(8.0)
        .py(2.0)
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak.alpha(0.5))
        .center_y()
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(dot_color)
                .a11y_hidden(),
        )
        .child(
            text(standing.word(language))
                .font(k.ty.small)
                .color(standing_color),
        );
    let mut meta = hrow().key("meta").gap(8.0).center_y().child(standing_pill);
    if let Some(v) = version {
        meta = meta.child(
            hrow()
                .key("version-pill")
                .px(6.0)
                .py(2.0)
                .radius(k.radius.sm)
                .fill(k.c.layer_02.alpha(0.6))
                .child(text(format!("v{v}")).font(k.ty.small).color(k.c.text_muted)),
        );
    }
    hrow()
        .key("head")
        .w_full()
        .gap(12.0)
        .center_y()
        .pb(4.0)
        .child(mark)
        .child(
            col()
                .key("words")
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text(name).font(k.ty.ui_medium).color(k.c.text_base))
                .child(meta),
        )
}

/// Totals are snapshots from loaded sessions, never increments from repeated events.
#[derive(Default)]
struct Usage {
    sessions: usize,
    reported: usize,
    input: u64,
    output: u64,
    cost: Option<f64>,
    cost_sessions: usize,
}

fn usage<'a>(
    sessions: impl Iterator<Item = &'a muqun_gateway::agents::AgentSessionInfo>,
    agent: &str,
) -> Usage {
    let mut total = Usage::default();
    let mut seen = std::collections::HashSet::new();
    for session in sessions.filter(|session| session.agent_id == agent) {
        if !seen.insert(&session.asid) {
            continue;
        }
        total.sessions += 1;
        if let Some(tokens) = &session.tokens {
            total.reported += 1;
            total.input = total.input.saturating_add(tokens.input);
            total.output = total.output.saturating_add(tokens.output);
        }
        if let Some(cost) = session.cost.filter(|cost| cost.is_finite() && *cost >= 0.0) {
            total.cost = Some(total.cost.unwrap_or(0.0) + cost);
            total.cost_sessions += 1;
        }
    }
    total
}

fn usage_card(s: &UiState, k: &Kit, agent: &str) -> El {
    let t = |en| tr_ref(s.cfg.general.language, en);
    let total = usage(s.sessions.iter(), agent);
    let mut line = hrow().w_full().gap(16.0).flex_wrap().child(
        text(format!("{} {}", total.sessions, t("Sessions")))
            .font(k.ty.small)
            .color(k.c.text_muted),
    );
    if total.reported > 0 {
        line = line.child(
            text(format!(
                "{} {} · {} {}",
                t("Input tokens"),
                crate::ui::parts::context::compact(total.input),
                t("Output tokens"),
                crate::ui::parts::context::compact(total.output)
            ))
            .font(k.ty.small)
            .color(k.c.text_muted),
        );
    }
    if let Some(cost) = total.cost {
        line = line.child(
            text(format!("{} ${cost:.2}", t("Estimated cost")))
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }
    line.help(t("Loaded sessions in this view only; not account quota. Input/output exclude separately reported cache and reasoning tokens."))
}

pub(super) fn actions(s: &UiState, k: &Kit) -> Vec<El> {
    let language = s.cfg.general.language;
    vec![super::button(tr_ref(language, "Look again"))
        .icon(&crate::ui::icons::REFRESH)
        .help(tr_ref(language, "Probe this computer for agents again"))
        .on_press(|s: &mut UiState| {
            s.send(Command::Refresh);
            s.refresh_account_limits(true);
            s.refresh_agent_settings();
            s.refresh_agent_config();
        })
        .build(k)
        .key("agents-refresh")]
}

pub(super) fn page(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let language = s.cfg.general.language;
    if s.agents.is_empty() {
        return vec![empty(
            k,
            "agents-empty",
            tr_ref(language, "Looking for agents…"),
            tr_ref(
                language,
                "Muqun probes the agents installed on this computer.",
            ),
        )];
    }

    let mut elements: Vec<El> = vec![crate::ui::orchestration::settings_card(s, k, layer)];

    let agent_groups =
        crate::ui::agents::by_standing(&s.agents)
            .into_iter()
            .map(|(a, standing)| {
                let mut rows = Vec::new();
                if let Some(quota) = crate::ui::parts::context::limits_section(s, k, &a.id) {
                    rows.push(quota.py(6.0));
                } else {
                    rows.push(
                        crate::ui::muted(
                            k,
                            tr_ref(language, "Account quota not provided by this agent"),
                        )
                        .py(4.0),
                    );
                    let total = usage(s.sessions.iter(), &a.id);
                    if total.sessions > 0 {
                        rows.push(usage_card(s, k, &a.id));
                    }
                }
                rows.extend(gateway_rows(s, k, &a.id));
                rows.extend(super::agent_config::rows(s, k, layer, &kind_of(s, &a.id)));
                let expanded = s.agent_details.contains(&a.id);
                let id = a.id.clone();
                rows.push(
                    hrow().w_full().child(
                        rune_kit::Button::new(tr_ref(language, "Details"))
                            .variant(rune_kit::ButtonVariant::Ghost)
                            .control_size(rune_kit::ControlSize::Large)
                            .expanded(expanded)
                            .on_press(move |s: &mut UiState| {
                                if !s.agent_details.remove(&id) {
                                    s.agent_details.insert(id.clone());
                                }
                            })
                            .build(k)
                            .key(format!("agent-details-{}", a.id)),
                    ),
                );
                if expanded {
                    if crate::ui::parts::context::supports_limits(s, &a.id) {
                        rows.push(usage_card(s, k, &a.id));
                    }
                    if let Some(reason) = &a.reason {
                        rows.push(el().key("reason").w_full().py(10.0).child(status(
                            k,
                            "reason",
                            Tone::Quiet,
                            reason.clone(),
                        )));
                    }
                }
                col()
                    .key(format!("agent-{}", a.id))
                    .w_full()
                    .gap(12.0)
                    .px(18.0)
                    .py(16.0)
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01.alpha(0.65))
                    .border(1.0, k.c.border_weak.alpha(0.6))
                    .child(head(s, k, &a.id, standing, a.version.as_deref()))
                    .children(rows)
            });

    elements.extend(agent_groups);
    // Configured agents this computer does not list (a disabled one), so
    // they can be turned on again.
    let listed: std::collections::HashSet<String> =
        s.agents.iter().map(|a| kind_of(s, &a.id)).collect();
    let unlisted: Vec<String> = s
        .agent_config
        .loaded
        .iter()
        .flat_map(|c| c.agents.keys())
        .filter(|kind| !listed.contains(*kind))
        .cloned()
        .collect();
    for kind in unlisted {
        elements.push(
            col()
                .key(format!("agent-config-only-{kind}"))
                .w_full()
                .gap(12.0)
                .px(18.0)
                .py(16.0)
                .radius(k.radius.lg)
                .fill(k.c.layer_01.alpha(0.65))
                .border(1.0, k.c.border_weak.alpha(0.6))
                .child(text(kind.clone()).font(k.ty.ui_medium).color(k.c.text_base))
                .children(super::agent_config::rows(s, k, layer, &kind)),
        );
    }
    elements
}

/// The kind the gateway's settings and configuration address agent `id` by.
fn kind_of(s: &UiState, id: &str) -> String {
    s.agent_settings
        .loaded
        .as_ref()
        .and_then(|settings| settings.agents.iter().find(|a| a.id == id))
        .map_or_else(|| id.to_owned(), |a| a.kind.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usage_counts_reported_snapshots_once_and_preserves_unknowns() {
        let reported: muqun_gateway::agents::AgentSessionInfo =
            serde_json::from_value(serde_json::json!({
                "asid":"a", "agent_id":"codex", "title":"one", "status":"idle", "updated_ms":0,
                "tokens":{"input":100,"output":20,"cache_read":300}, "cost":0.25
            }))
            .unwrap();
        let mut unknown = reported.clone();
        unknown.asid.0 = "b".into();
        unknown.tokens = None;
        unknown.cost = None;
        let mut other = reported.clone();
        other.asid.0 = "c".into();
        other.agent_id = "claude".into();
        let total = usage(
            [&reported, &reported, &unknown, &other].into_iter(),
            "codex",
        );
        assert_eq!(
            (total.sessions, total.reported, total.input, total.output),
            (2, 1, 100, 20)
        );
        assert_eq!(total.cost, Some(0.25));
        assert_eq!(total.cost_sessions, 1);
        let missing = usage([&unknown].into_iter(), "codex");
        assert_eq!(missing.cost, None);
        assert_eq!(missing.reported, 0);
    }
}
