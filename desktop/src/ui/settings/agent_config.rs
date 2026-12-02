//! Settings → Agents: each agent's configuration as the connected gateway
//! stores it (`agent_config_v1`). Nothing is kept here but what was last
//! read: a change is sent, then the gateway is read again.

use std::collections::{HashMap, HashSet};

use rune::{row as hrow, El, TextEdit, Tx};
use rune_kit::{Kit, TextInput};
use serde_json::{Map, Value};

use super::{
    button, button_w, control_w, edit_of, field_at, field_button, flag_disabled, row, select,
    status, Tone,
};
use crate::hub::{AgentConfigSave, AgentConfigs};
use crate::model::commands::Command;
use crate::ui::copy::tr_ref;
use crate::ui::UiState;

/// What the page knows of the gateway's agent configuration.
#[derive(Debug, Default)]
pub struct AgentConfigView {
    pub loaded: Option<AgentConfigs>,
    /// Why the gateway could not be read.
    pub error: Option<String>,
    /// Agent kinds with a change on its way.
    pub pending: HashSet<String>,
    /// The gateway's refusal of the last change, per kind.
    pub refused: HashMap<String, String>,
    /// The gateway's words about one field of the last change: kind → (field, message).
    pub invalid: HashMap<String, (String, String)>,
    /// Kinds whose change lost to another that landed first.
    pub superseded: HashSet<String>,
    /// Kinds changed since the page was read: they apply after a restart.
    pub restart: HashSet<String>,
}

impl AgentConfigView {
    pub fn apply_loaded(&mut self, result: Result<AgentConfigs, String>) {
        match result {
            Ok(config) => {
                self.loaded = Some(config);
                self.error = None;
            }
            Err(err) => {
                self.loaded = None;
                self.error = Some(err);
            }
        }
    }

    /// Records the gateway's answer; `true` when what is typed should give
    /// way to what the gateway stores (it stored the change, or another).
    pub fn apply_written(&mut self, kind: &str, result: Result<AgentConfigSave, String>) -> bool {
        self.pending.remove(kind);
        self.refused.remove(kind);
        self.invalid.remove(kind);
        self.superseded.remove(kind);
        match result {
            Ok(AgentConfigSave::Saved) => {
                self.restart.insert(kind.to_owned());
                return true;
            }
            Ok(AgentConfigSave::Invalid {
                field: Some(field),
                message,
            }) => {
                self.invalid.insert(kind.to_owned(), (field, message));
            }
            Ok(AgentConfigSave::Invalid {
                field: None,
                message,
            }) => {
                self.refused.insert(kind.to_owned(), message);
            }
            Ok(AgentConfigSave::Changed) => {
                self.superseded.insert(kind.to_owned());
                return true;
            }
            Err(err) => {
                self.refused.insert(kind.to_owned(), err);
            }
        }
        false
    }
}

/// How a field is edited.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Flag,
    /// Write-only: GET says whether one is set.
    Secret,
    /// One of these values (`None` is the gateway's default).
    Choice(&'static [(Option<&'static str>, &'static str)]),
    Seconds,
    Text,
}

const RUNTIME_MODES: &[(Option<&str>, &str)] = &[
    (None, "Default"),
    (Some("full-access"), "Full access"),
    (Some("approval-required"), "Approval required"),
    (Some("auto-accept-edits"), "Auto-accept edits"),
    (Some("auto"), "Auto"),
];
const APPROVALS: &[(Option<&str>, &str)] = &[(Some("ask"), "Ask"), (Some("never"), "Never")];

/// The fields in the order they are shown, with their titles.
const FIELDS: &[(&str, &str)] = &[
    ("enabled", "Enabled"),
    ("autostart", "Start with the Gateway"),
    ("binary", "Program"),
    ("endpoint", "Endpoint"),
    ("url", "URL"),
    ("token", "Token"),
    ("secret", "Secret"),
    ("pairing_token", "Pairing token"),
    ("runtime_mode", "Runtime mode"),
    ("session_dir", "Session folder"),
    ("approvals", "Approvals"),
    ("acp_package", "ACP package"),
    ("idle_timeout_secs", "Idle timeout (seconds)"),
];

fn shape(name: &str, value: &Value) -> Shape {
    match name {
        "token" | "secret" | "pairing_token" => Shape::Secret,
        "runtime_mode" => Shape::Choice(RUNTIME_MODES),
        "approvals" => Shape::Choice(APPROVALS),
        "idle_timeout_secs" => Shape::Seconds,
        _ if value.is_boolean() => Shape::Flag,
        _ => Shape::Text,
    }
}

/// What a typed value means to the gateway: an empty text field clears
/// the value; seconds must be a whole number.
fn typed_value(shape: Shape, text: &str) -> Option<Value> {
    let text = text.trim();
    match shape {
        Shape::Seconds => text.parse::<u64>().ok().map(Value::from),
        _ if text.is_empty() => Some(Value::Null),
        _ => Some(Value::String(text.to_owned())),
    }
}

/// The text a stored value is edited as.
fn stored_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn slot(kind: &str, field: &str) -> String {
    format!("agent-config:{kind}:{field}")
}

impl UiState {
    pub(crate) fn refresh_agent_config(&mut self) {
        if self.current_computer() == "all" {
            return;
        }
        self.send(Command::LoadAgentConfig);
    }

    pub(crate) fn agent_config_written(
        &mut self,
        kind: String,
        result: Result<AgentConfigSave, String>,
    ) {
        if self.agent_config.apply_written(&kind, result) {
            // Typed values give way to what the gateway stored.
            let prefix = slot(&kind, "");
            self.agent_inputs.retain(|key, _| !key.starts_with(&prefix));
        }
    }

    fn set_agent_config(&mut self, kind: &str, field: &str, value: Value) {
        if !self.agent_config.pending.insert(kind.to_owned()) {
            return;
        }
        let revision = self
            .agent_config
            .loaded
            .as_ref()
            .and_then(|c| c.agents.get(kind))
            .and_then(|fields| fields.get("revision"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut changes = Map::new();
        changes.insert(field.to_owned(), value);
        self.send(Command::SetAgentConfig {
            kind: kind.to_owned(),
            changes,
            revision,
        });
    }

    /// Sends what is typed into `field`, when it means something.
    fn save_typed(&mut self, kind: &str, field: &str, shape: Shape) {
        let Some(edit) = self.agent_inputs.get(&slot(kind, field)) else {
            return;
        };
        match typed_value(shape, &edit.text) {
            Some(value) => self.set_agent_config(kind, field, value),
            None => {
                let words = tr_ref(
                    self.cfg.general.language,
                    "Enter a whole number of seconds.",
                );
                self.agent_config
                    .invalid
                    .insert(kind.to_owned(), (field.to_owned(), words.to_owned()));
            }
        }
    }
}

/// A text field editing `slot`, starting from `stored`.
fn input(edit: &TextEdit, title: &str, slot: &str, stored: String) -> TextInput {
    let slot = slot.to_owned();
    TextInput::new(edit)
        .label(title.to_owned())
        .on_edit(move |s: &mut UiState| {
            let stored = stored.clone();
            s.agent_inputs
                .entry(slot.clone())
                .or_insert_with(|| TextEdit::new(stored))
        })
}

/// One field's control.
fn control(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    kind: &str,
    field: &str,
    title: &str,
    value: &Value,
) -> (El, String) {
    let language = s.cfg.general.language;
    let busy = s.agent_config.pending.contains(kind);
    let key = slot(kind, field);
    let (kind, field) = (kind.to_owned(), field.to_owned());
    match shape(&field, value) {
        Shape::Flag => {
            let on = value.as_bool().unwrap_or(false);
            let control = flag_disabled(k, &key, on, title, busy, move |s: &mut UiState| {
                s.set_agent_config(&kind, &field, Value::Bool(!on))
            });
            (control, String::new())
        }
        Shape::Choice(options) => {
            let current = value.as_str();
            let at = options.iter().position(|(v, _)| *v == current).unwrap_or(0);
            let labels: Vec<&str> = options.iter().map(|(_, l)| tr_ref(language, l)).collect();
            let pick = move |s: &mut UiState, i: usize| {
                if i != at && !s.agent_config.pending.contains(&kind) {
                    let value = options[i].0.map_or(Value::Null, Value::from);
                    s.set_agent_config(&kind, &field, value);
                }
            };
            let control = if options.len() > 2 {
                select(s, k, layer, &key, &labels, at, pick)
            } else {
                super::choice(k, &key, &labels, at, pick)
            };
            (control, String::new())
        }
        Shape::Secret => {
            let set = value.as_bool().unwrap_or(false);
            let edit = edit_of(s, &key, String::new);
            let replace = tr_ref(language, if set { "Replace" } else { "Set" });
            let clear = tr_ref(language, "Clear");
            let (replace_w, clear_w) = (button_w(k, replace), button_w(k, clear));
            let typed = !edit.text.trim().is_empty();
            let (save_kind, save_field) = (kind.clone(), field.clone());
            let save = move |s: &mut UiState| {
                if let Some(text) = s
                    .agent_inputs
                    .get(&slot(&save_kind, &save_field))
                    .map(|e| e.text.trim().to_owned())
                    .filter(|t| !t.is_empty())
                {
                    s.set_agent_config(&save_kind, &save_field, Value::String(text));
                }
            };
            let submit = save.clone();
            let field_input = input(&edit, title, &key, String::new())
                .secure()
                .placeholder(if set { "••••••••" } else { "" })
                .on_submit(move |s: &mut UiState, _: &mut Tx| submit(s));
            let control = hrow()
                .key(format!("secret-{key}"))
                .w(control_w())
                .gap(8.0)
                .center_y()
                .child(field_at(
                    field_input,
                    &edit,
                    k,
                    &key,
                    control_w() - replace_w - clear_w - 16.0,
                ))
                .child(
                    button(replace)
                        .disabled(busy || !typed)
                        .on_press(save)
                        .build(k)
                        .key(format!("replace-{key}"))
                        .w(replace_w),
                )
                .child(
                    button(clear)
                        .disabled(busy || !set)
                        .on_press(move |s: &mut UiState| {
                            s.set_agent_config(&kind, &field, Value::Null)
                        })
                        .build(k)
                        .key(format!("clear-{key}"))
                        .w(clear_w),
                );
            let detail = tr_ref(
                language,
                if set {
                    "Set. The Gateway never shows it again."
                } else {
                    "Not set."
                },
            );
            (control, detail.to_owned())
        }
        shape @ (Shape::Seconds | Shape::Text) => {
            let stored = stored_text(value);
            let edit = edit_of(s, &key, || stored.clone());
            let label = tr_ref(language, "Save");
            let changed = edit.text.trim() != stored;
            let (save_kind, save_field) = (kind.clone(), field.clone());
            let control = field_button(
                input(&edit, title, &key, stored)
                    .placeholder(if shape == Shape::Text {
                        tr_ref(language, "Default")
                    } else {
                        ""
                    })
                    .on_submit(move |s: &mut UiState, _: &mut Tx| {
                        s.save_typed(&save_kind, &save_field, shape)
                    }),
                &edit,
                k,
                &key,
                button(label)
                    .disabled(busy || !changed)
                    .on_press(move |s: &mut UiState| s.save_typed(&kind, &field, shape)),
                button_w(k, label),
            );
            (control, String::new())
        }
    }
}

/// Agent `kind`'s configuration as the gateway stores it, as rows.
pub(super) fn rows(s: &UiState, k: &Kit, layer: &mut Vec<El>, kind: &str) -> Vec<El> {
    let language = s.cfg.general.language;
    let view = &s.agent_config;
    let Some(config) = view.loaded.as_ref() else {
        let (tone, words) = match &view.error {
            Some(err) => (
                Tone::Bad,
                format!(
                    "{}: {err}",
                    tr_ref(language, "Gateway configuration unavailable")
                ),
            ),
            None => (
                Tone::Quiet,
                tr_ref(language, "Reading the Gateway's configuration…").to_owned(),
            ),
        };
        return vec![status(k, &format!("agent-config-{kind}"), tone, words)];
    };
    if !config.supported {
        return vec![status(
            k,
            &format!("agent-config-{kind}"),
            Tone::Quiet,
            tr_ref(
                language,
                "This Gateway cannot change agent configuration (needs agent_config_v1): update Muqun Gateway.",
            ),
        )];
    }
    let Some(fields) = config.agents.get(kind) else {
        return Vec::new();
    };
    let mut names: Vec<(&str, &str)> = FIELDS
        .iter()
        .filter(|(name, _)| fields.contains_key(*name))
        .map(|(name, title)| (*name, tr_ref(language, title)))
        .collect();
    names.extend(
        fields
            .keys()
            .map(String::as_str)
            .filter(|name| *name != "revision" && !FIELDS.iter().any(|(n, _)| n == name))
            .map(|name| (name, name)),
    );
    let mut out = Vec::new();
    for (name, title) in names {
        let (control, detail) = control(s, k, layer, kind, name, title, &fields[name]);
        out.push(row(
            k,
            &format!("agent-config-row-{kind}-{name}"),
            title,
            &detail,
            control,
        ));
        if let Some((_, message)) = view.invalid.get(kind).filter(|(f, _)| f == name) {
            out.push(status(
                k,
                &format!("agent-config-invalid-{kind}-{name}"),
                Tone::Bad,
                message.clone(),
            ));
        }
    }
    let notice = |key: &str, tone: Tone, words: String| {
        status(k, &format!("agent-config-{key}-{kind}"), tone, words)
    };
    if let Some((field, message)) = view
        .invalid
        .get(kind)
        .filter(|(f, _)| !fields.contains_key(f))
    {
        out.push(notice("invalid", Tone::Bad, format!("{field}: {message}")));
    }
    if view.superseded.contains(kind) {
        out.push(notice(
            "superseded",
            Tone::Bad,
            tr_ref(
                language,
                "Another change reached the Gateway first. Showing what it stores now; make your change again if it is still needed.",
            )
            .to_owned(),
        ));
    }
    if let Some(refusal) = view.refused.get(kind) {
        out.push(notice(
            "refused",
            Tone::Bad,
            format!(
                "{}: {refusal}",
                tr_ref(language, "Gateway refused the change")
            ),
        ));
    }
    if view.restart.contains(kind) {
        out.push(notice(
            "restart",
            Tone::Good,
            tr_ref(language, "Saved. Restart Gateway to apply.").to_owned(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_gateway_answer_leaves_the_page_saying_what_happened() {
        let mut view = AgentConfigView::default();
        view.pending.insert("pi".into());
        let stored = view.apply_written(
            "pi",
            Ok(AgentConfigSave::Invalid {
                field: Some("session_dir".into()),
                message: "must be an absolute directory".into(),
            }),
        );
        assert!(!stored);
        assert!(view.pending.is_empty());
        assert_eq!(
            view.invalid.get("pi"),
            Some(&("session_dir".into(), "must be an absolute directory".into()))
        );
        // A change that lost to another replaces the field complaint.
        assert!(view.apply_written("pi", Ok(AgentConfigSave::Changed)));
        assert!(view.invalid.is_empty() && view.superseded.contains("pi"));
        assert!(!view.apply_written("pi", Err("only the owner".into())));
        assert_eq!(
            view.refused.get("pi").map(String::as_str),
            Some("only the owner")
        );
        assert!(view.apply_written("pi", Ok(AgentConfigSave::Saved)));
        assert!(view.refused.is_empty() && view.superseded.is_empty());
        assert!(view.restart.contains("pi"));
    }

    #[test]
    fn typed_values_clear_when_empty_and_seconds_must_be_whole() {
        assert_eq!(typed_value(Shape::Text, "  "), Some(Value::Null));
        assert_eq!(
            typed_value(Shape::Text, " /usr/bin/pi "),
            Some(Value::from("/usr/bin/pi"))
        );
        assert_eq!(typed_value(Shape::Seconds, "300"), Some(Value::from(300)));
        assert_eq!(typed_value(Shape::Seconds, "5m"), None);
        assert_eq!(typed_value(Shape::Seconds, ""), None);
    }
}
