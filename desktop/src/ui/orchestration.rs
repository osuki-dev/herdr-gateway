//! MAO (Multi-Agent Orchestration · 智能编排) UI, pipeline state machine,
//! and automated Coder ⇄ Reviewer execution loop.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use muqun_gateway::agents::{
    order_efforts, AgentPart, AgentSessionId, AgentSessionInfo, AgentSessionStatus, ModelRef,
    TimelineRole, ToolCallStatus,
};
use muqun_gateway::platform::discovery::AgentDiscoveryInfo;
use rune::{col, el, icon, row, text, Color, El, TextEdit, TextStyle, Tx};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit, Menu, MenuEntry, MenuItem,
    Placement, ScrollBar, TextInput,
};

use crate::config::{ConfigEdit, Language, MaoPrefs, MaoRoleConfig, MaoSessionOverride};
use crate::hub::CatalogView;
use crate::model::commands::Command;
use crate::model::compose::{ComposeCommand, Deliver, Target};

use super::agents::{self, Standing};
use super::copy::{tr, tr_ref};
use super::labels::{bare_catalog_id, catalog_model_info, format_model_name, readable_catalog_id};
use super::parts::glyphs;
use super::{ago, composer, now_ms, Mode, OpenMenu, Slot, ToastLevel, UiState};

const MAX_W: f32 = 1760.0;
const STACK_AT: f32 = 900.0;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoRole {
    pub agent: String,
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MaoPhase {
    Coding { round: u8 },
    Reviewing { round: u8 },
    Approved { round: u8, summary: String },
    ChangesRequested { round: u8, feedback: String },
    Failed { error: String },
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MaoStepKind {
    #[serde(alias = "Plan")]
    Route,
    Coding,
    #[serde(alias = "Integrate")]
    Advisor,
    Review,
    Rework,
    Verdict,
    Failover,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MaoStep {
    pub kind: MaoStepKind,
    pub round: u8,
    pub title: String,
    pub detail: String,
    pub status: &'static str,
    pub asid: Option<String>,
    pub time_ms: u64,
}

impl<'de> serde::Deserialize<'de> for MaoStep {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Wire {
            kind: MaoStepKind,
            round: u8,
            title: String,
            detail: String,
            status: String,
            asid: Option<String>,
            time_ms: u64,
        }
        let wire = Wire::deserialize(deserializer)?;
        let status = match wire.status.as_str() {
            "completed" | "done" => "completed",
            "warning" => "warning",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => "running",
        };
        Ok(Self {
            kind: wire.kind,
            round: wire.round,
            title: wire.title,
            detail: wire.detail,
            status,
            asid: wire.asid,
            time_ms: wire.time_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoDeliverableFile {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoFinding {
    pub severity: String,
    pub location: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoCandidateStatus {
    pub agent: String,
    pub model: Option<String>,
    pub health: String,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoRouteDecision {
    pub engine: String,
    pub action: String,
    pub cache_warm: bool,
    pub skip_review: bool,
    pub chosen_agent: String,
    pub chosen_model: Option<String>,
    pub reason: String,
    pub latency_ms: u64,
    pub candidates: Vec<MaoCandidateStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoSubtaskView {
    pub task_id: String,
    pub title: String,
    pub goal: String,
    pub kind: String,
    pub state: String,
    pub agent_id: Option<String>,
    pub asid: Option<String>,
    pub machine: Option<String>,
    pub summary: Option<String>,
    pub progress: Option<String>,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoRun {
    pub id: String,
    pub computer: String,
    pub goal: String,
    pub cwd: String,
    pub coder: MaoRole,
    pub reviewer: MaoRole,
    pub coder_asid: String,
    pub reviewer_asid: Option<String>,
    pub pending_reviewer_token: Option<u64>,
    pub pending_review_diff: bool,
    pub pre_review_msg_id: Option<String>,
    pub base_commit: Option<String>,
    pub base_commits: std::collections::BTreeMap<String, String>,
    pub last_diff_fingerprint: Option<String>,
    pub snapshot_retries: u8,
    pub round: u8,
    pub max_rounds: u8,
    pub phase: MaoPhase,
    pub files: Vec<MaoDeliverableFile>,
    pub coder_summary: String,
    pub review_summary: String,
    pub findings: Vec<MaoFinding>,
    pub steps: Vec<MaoStep>,
    pub route_decision: Option<MaoRouteDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_statuses: Vec<MaoCandidateStatus>,
    #[serde(default)]
    pub model_led: bool,
    pub skip_review: bool,
    pub advisor_agent: Option<String>,
    pub advisor_asid: Option<String>,
    pub advisor_running: bool,
    pub advisor_summary: String,
    pub subtasks: Vec<MaoSubtaskView>,
    pub expanded: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
}

impl Default for MaoRun {
    fn default() -> Self {
        Self {
            id: String::new(),
            computer: "local".into(),
            goal: String::new(),
            cwd: String::new(),
            coder: MaoRole {
                agent: String::new(),
                model: None,
                machine: None,
            },
            reviewer: MaoRole {
                agent: String::new(),
                model: None,
                machine: None,
            },
            coder_asid: String::new(),
            reviewer_asid: None,
            pending_reviewer_token: None,
            pending_review_diff: false,
            pre_review_msg_id: None,
            base_commit: None,
            base_commits: std::collections::BTreeMap::new(),
            last_diff_fingerprint: None,
            snapshot_retries: 0,
            round: 1,
            max_rounds: 2,
            phase: MaoPhase::Coding { round: 1 },
            files: Vec::new(),
            coder_summary: String::new(),
            review_summary: String::new(),
            findings: Vec::new(),
            steps: Vec::new(),
            route_decision: None,
            worker_statuses: Vec::new(),
            model_led: false,
            skip_review: false,
            advisor_agent: None,
            advisor_asid: None,
            advisor_running: false,
            advisor_summary: String::new(),
            subtasks: Vec::new(),
            expanded: false,
            created_ms: 0,
            updated_ms: 0,
        }
    }
}

impl MaoRun {
    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            MaoPhase::Coding { .. } | MaoPhase::Reviewing { .. }
        ) || self.advisor_running
    }

    pub fn needs_attention(&self) -> bool {
        matches!(
            self.phase,
            MaoPhase::ChangesRequested { .. } | MaoPhase::Failed { .. }
        )
    }

    pub fn session_group_key(&self) -> &str {
        if !self.coder_asid.is_empty() && !self.coder_asid.starts_with("new-") {
            self.coder_asid.as_str()
        } else {
            self.id.as_str()
        }
    }

    pub fn is_boilerplate_review_summary(text: &str) -> bool {
        let t = text.trim();
        t.starts_with("Completed by Lead Model")
            || t.starts_with("Completed by Shepherd")
            || t.eq_ignore_ascii_case("model-led")
    }

    pub fn has_external_review(&self) -> bool {
        if self.reviewer.agent.trim().is_empty() {
            return false;
        }
        if self.reviewer_asid.is_some()
            || matches!(
                self.phase,
                MaoPhase::Reviewing { .. } | MaoPhase::ChangesRequested { .. }
            )
            || !self.findings.is_empty()
        {
            return true;
        }
        if self.model_led || Self::is_boilerplate_review_summary(&self.review_summary) {
            return false;
        }
        true
    }

    pub fn clean_review_summary(&self) -> &str {
        let t = self.review_summary.trim();
        if Self::is_boilerplate_review_summary(t) {
            ""
        } else {
            t
        }
    }

    pub fn workspace_files(&self) -> Vec<MaoDeliverableFile> {
        self.files
            .iter()
            .filter(|f| {
                !muqun_gateway::orchestration::is_ephemeral_scratch_path(&self.cwd, &f.path)
            })
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Active,
    Review,
    Done,
}

impl Filter {
    const ALL: [Filter; 4] = [Filter::All, Filter::Active, Filter::Review, Filter::Done];

    fn word(self, language: Language) -> &'static str {
        match self {
            Filter::All => tr_ref(language, "All"),
            Filter::Active => tr_ref(language, "Running"),
            Filter::Review => tr_ref(language, "Needs decision"),
            Filter::Done => tr_ref(language, "Completed"),
        }
    }

    fn keeps(self, run: &MaoRun) -> bool {
        match self {
            Filter::All => true,
            Filter::Active => run.is_active(),
            Filter::Review => run.needs_attention(),
            Filter::Done => matches!(self_phase(&run.phase), PhaseBucket::Done),
        }
    }
}

enum PhaseBucket {
    Done,
    Other,
}

fn self_phase(phase: &MaoPhase) -> PhaseBucket {
    match phase {
        MaoPhase::Approved { .. } | MaoPhase::Cancelled => PhaseBucket::Done,
        _ => PhaseBucket::Other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSection {
    Machine,
    Rounds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaoMenuAnchor {
    StartComposer,
    SessionComposer,
    Page,
    Settings,
    Dock(Slot),
}

impl MaoMenuAnchor {
    pub fn slot(self) -> Slot {
        match self {
            Self::StartComposer | Self::Page | Self::Settings => Slot::Start,
            Self::SessionComposer => Slot::Session,
            Self::Dock(slot) => slot,
        }
    }

    fn pill_key(self) -> &'static str {
        match self {
            Self::StartComposer => "mao-reviewer-pill-start",
            Self::SessionComposer => "mao-reviewer-pill-session",
            Self::Page => "mao-reviewer-pill-page",
            Self::Settings => "mao-reviewer-pill-settings",
            Self::Dock(Slot::Start) => "mao-reviewer-pill-dock-start",
            Self::Dock(Slot::Session) => "mao-reviewer-pill-dock-session",
        }
    }

    fn menu_key(self) -> &'static str {
        match self {
            Self::StartComposer => "mao-reviewer-start",
            Self::SessionComposer => "mao-reviewer-session",
            Self::Page => "mao-reviewer-page",
            Self::Settings => "mao-reviewer-settings",
            Self::Dock(Slot::Start) => "mao-reviewer-dock-start",
            Self::Dock(Slot::Session) => "mao-reviewer-dock-session",
        }
    }
}

#[derive(Debug)]
pub struct View {
    pub runs: Vec<MaoRun>,
    pub selected_run: Option<String>,
    pub filter: Filter,
    pub menu_section: Option<MenuSection>,
    pub pool_add_agent: Option<String>,
    pub reviewer_catalogs: HashMap<String, Arc<CatalogView>>,
    pub catalog_requests: HashMap<u64, String>,
    pub synced_computers: HashSet<String>,
    pub enabled_sessions: HashSet<String>,
    pub gateway_start_tokens: HashMap<u64, (String, u64)>,
    pub pending_audit_tickets: HashMap<u64, String>,
    pub pending_start_runs: HashMap<String, (String, u64)>,
    pub preserved_titles: HashMap<String, String>,
    pub last_gateway_poll_ms: u64,
    pub rework_note: TextEdit,
    pub rework_note_run: Option<String>,
    pub excluded_findings: HashMap<String, HashSet<usize>>,
    pub finding_severity_filter: Option<&'static str>,
    pub expanded_findings: HashMap<String, HashSet<usize>>,
    pub expanded_file_groups: HashMap<String, HashSet<String>>,
    pub expanded_details: HashMap<String, bool>,
    pub expanded_turns: HashSet<String>,
    pub dismissed_runs: HashSet<String>,
    pub dismissed_quota_banners: HashSet<String>,
    pub next_seq: u64,
}

fn runs_state_path() -> Option<PathBuf> {
    let (_, data_dir) = crate::platform::directories().ok()?;
    Some(data_dir.join("orchestration-runs.json"))
}

fn load_persisted_runs() -> Vec<MaoRun> {
    if cfg!(test) {
        return Vec::new();
    }
    let Some(path) = runs_state_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn persist_runs(s: &UiState) {
    if cfg!(test) || s.demo {
        return;
    }
    let Some(path) = runs_state_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let len = s.orchestration.runs.len();
    let keep = &s.orchestration.runs[len.saturating_sub(40)..];
    if let Ok(json) = serde_json::to_string_pretty(keep) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

impl Default for View {
    fn default() -> Self {
        let runs = load_persisted_runs();
        let next_seq = runs
            .iter()
            .filter_map(|r| r.id.strip_prefix("mao-")?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let selected_run = runs.last().map(|r| r.id.clone());
        let enabled_sessions = runs
            .iter()
            .filter(|r| !r.coder_asid.is_empty() && !r.coder_asid.starts_with("new-"))
            .map(|r| r.coder_asid.clone())
            .collect();
        Self {
            runs,
            selected_run,
            filter: Filter::default(),
            menu_section: None,
            pool_add_agent: None,
            reviewer_catalogs: HashMap::new(),
            catalog_requests: HashMap::new(),
            synced_computers: HashSet::new(),
            enabled_sessions,
            gateway_start_tokens: HashMap::new(),
            pending_audit_tickets: HashMap::new(),
            pending_start_runs: HashMap::new(),
            preserved_titles: HashMap::new(),
            last_gateway_poll_ms: 0,
            rework_note: TextEdit::new(""),
            rework_note_run: None,
            excluded_findings: HashMap::new(),
            finding_severity_filter: None,
            expanded_findings: HashMap::new(),
            expanded_file_groups: HashMap::new(),
            expanded_details: HashMap::new(),
            expanded_turns: HashSet::new(),
            dismissed_runs: HashSet::new(),
            dismissed_quota_banners: HashSet::new(),
            next_seq,
        }
    }
}

impl View {
    pub fn is_session_enabled(&self, asid: &str) -> bool {
        self.enabled_sessions.contains(asid)
    }

    pub fn tracked_asids(&self) -> Vec<AgentSessionId> {
        let mut out = Vec::new();
        let mut push_id = |raw: &str| {
            if !raw.is_empty() && !raw.starts_with("new-") {
                let id = AgentSessionId(raw.to_string());
                if !out.contains(&id) {
                    out.push(id);
                }
            }
        };
        for run in &self.runs {
            push_id(&run.coder_asid);
            if let Some(ref rev) = run.reviewer_asid {
                push_id(rev);
            }
            if let Some(ref adv) = run.advisor_asid {
                push_id(adv);
            }
            for sub in &run.subtasks {
                if let Some(ref a) = sub.asid {
                    push_id(a);
                }
            }
        }
        out
    }

    /// True when `asid` is an internal MAO child session (Reviewer, Advisor, or
    /// delegated MAO subtask) and NOT a user's primary orchestrated session.
    /// Used by the sidebar to keep Recent Sessions focused on primary sessions.
    pub fn is_internal_child_session(&self, asid: &str) -> bool {
        if asid.is_empty() {
            return false;
        }
        if self.runs.iter().any(|r| r.coder_asid == asid) {
            return false;
        }
        self.runs.iter().any(|r| {
            r.reviewer_asid.as_deref() == Some(asid)
                || r.advisor_asid.as_deref() == Some(asid)
                || r.subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
                || r.steps.iter().any(|st| {
                    matches!(st.kind, MaoStepKind::Review | MaoStepKind::Advisor)
                        && st.asid.as_deref() == Some(asid)
                })
        })
    }

    /// Return the primary coder session id owning an internal MAO child session.
    pub fn parent_session_of(&self, asid: &str) -> Option<&str> {
        if !self.is_internal_child_session(asid) {
            return None;
        }
        self.runs.iter().rev().find_map(|r| {
            let owns = r.reviewer_asid.as_deref() == Some(asid)
                || r.advisor_asid.as_deref() == Some(asid)
                || r.subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
                || r.steps.iter().any(|st| {
                    matches!(st.kind, MaoStepKind::Review | MaoStepKind::Advisor)
                        && st.asid.as_deref() == Some(asid)
                });
            if owns
                && !r.coder_asid.is_empty()
                && !r.coder_asid.starts_with("new-")
                && r.coder_asid != asid
            {
                Some(r.coder_asid.as_str())
            } else {
                None
            }
        })
    }

    pub fn is_tracked(&self, asid: &str) -> bool {
        self.runs.iter().any(|run| {
            run.coder_asid == asid
                || run.reviewer_asid.as_deref() == Some(asid)
                || run.advisor_asid.as_deref() == Some(asid)
                || run
                    .subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
        })
    }

    pub fn run_for_session(&self, asid: &str) -> Option<&MaoRun> {
        self.runs.iter().rfind(|run| {
            run.coder_asid == asid
                || run.reviewer_asid.as_deref() == Some(asid)
                || run.advisor_asid.as_deref() == Some(asid)
                || run
                    .subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
        })
    }

    /// Group runs by primary session (`coder_asid`), newest session first.
    /// Each entry returns `(latest_run, total_turns_in_session)`.
    pub fn grouped_sessions(&self, filter: Filter) -> Vec<(&MaoRun, usize)> {
        let mut seen: Vec<(&str, &MaoRun, usize)> = Vec::new();
        for run in self.runs.iter().rev() {
            let key = run.session_group_key();
            if let Some(entry) = seen.iter_mut().find(|(k, _, _)| *k == key) {
                entry.2 += 1;
            } else {
                seen.push((key, run, 1));
            }
        }
        let mut grouped: Vec<(&MaoRun, usize)> = seen
            .into_iter()
            .filter(|(_, latest, _)| filter.keeps(latest))
            .map(|(_, latest, count)| (latest, count))
            .collect();
        if filter == Filter::All {
            grouped.sort_by_key(|(run, _)| {
                let priority: u8 = if run.needs_attention() {
                    0
                } else if run.is_active() {
                    1
                } else {
                    2
                };
                (priority, std::cmp::Reverse(run.updated_ms))
            });
        }
        grouped
    }

    /// All historical runs belonging to the same primary session as `run`, newest first.
    pub fn turns_for_group<'a>(&'a self, group_key: &str) -> Vec<&'a MaoRun> {
        self.runs
            .iter()
            .rev()
            .filter(|r| r.session_group_key() == group_key)
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.grouped_sessions(Filter::Active).len()
    }

    pub fn row_working(&self, asid: &str) -> bool {
        self.run_for_session(asid).is_some_and(|r| r.is_active())
    }

    pub fn row_status(&self, asid: &str, language: Language) -> Option<String> {
        let run = self.run_for_session(asid)?;
        let label = match &run.phase {
            MaoPhase::Coding { round } => {
                format!("{} #{}", tr_ref(language, "Shepherd · Coding"), round)
            }
            MaoPhase::Reviewing { round } => {
                format!("{} #{}", tr_ref(language, "Shepherd · Reviewing"), round)
            }
            MaoPhase::Approved { .. } => tr(language, "Shepherd · Approved"),
            MaoPhase::ChangesRequested { .. } => tr(language, "Shepherd · Changes requested"),
            MaoPhase::Failed { .. } => tr(language, "Shepherd · Failed"),
            MaoPhase::Cancelled => tr(language, "Shepherd · Stopped"),
        };
        Some(label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approved { summary: String },
    ChangesRequested { feedback: String },
}

pub fn parse_review_findings(reply: &str) -> Vec<MaoFinding> {
    let mut findings = Vec::new();
    for raw in reply.lines() {
        let trimmed = raw
            .trim()
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim();
        let upper = trimmed.to_ascii_uppercase();
        let Some(pos) = upper.find("MAO_ISSUE:") else {
            continue;
        };
        let mut rest = trimmed[pos + "MAO_ISSUE:".len()..].trim();
        let mut severity = "medium".to_string();
        if let Some(after_open) = rest.strip_prefix('[') {
            if let Some(close) = after_open.find(']') {
                let tag = after_open[..close].trim().to_ascii_uppercase();
                severity = match tag.as_str() {
                    "HIGH" | "CRITICAL" | "BLOCKER" => "high",
                    "LOW" | "NIT" | "INFO" => "low",
                    _ => "medium",
                }
                .to_string();
                rest = after_open[close + 1..].trim();
            }
        }
        let (location, message) = if let Some((loc, msg)) = rest.split_once('|') {
            (loc.trim(), msg.trim())
        } else if let Some((loc, msg)) = rest.split_once('—') {
            (loc.trim(), msg.trim())
        } else if let Some((loc, msg)) = rest.split_once(" - ") {
            (loc.trim(), msg.trim())
        } else {
            ("workspace", rest)
        };
        if !message.is_empty() {
            findings.push(MaoFinding {
                severity,
                location: if location.is_empty() {
                    "workspace".into()
                } else {
                    location.to_string()
                },
                message: concise_excerpt(message, 220),
            });
        }
        if findings.len() >= 16 {
            break;
        }
    }
    findings
}

pub fn clean_review_summary(reply: &str, max_chars: usize) -> String {
    let lines: Vec<&str> = reply
        .lines()
        .filter(|line| {
            let upper = line.trim().to_ascii_uppercase();
            !upper.contains("MAO_VERDICT:") && !upper.contains("MAO_ISSUE:")
        })
        .collect();
    let cleaned = lines.join("\n");
    if !cleaned.trim().is_empty() {
        return concise_excerpt(&cleaned, max_chars);
    }
    let findings = parse_review_findings(reply);
    if !findings.is_empty() {
        let joined = findings
            .into_iter()
            .map(|f| {
                format!(
                    "[{}] {}: {}",
                    f.severity.to_uppercase(),
                    f.location,
                    f.message
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return concise_excerpt(&joined, max_chars);
    }
    String::new()
}

pub fn parse_review_verdict(reply: &str) -> ReviewVerdict {
    let trimmed = reply.trim();
    if trimmed.is_empty() {
        return ReviewVerdict::Approved {
            summary: String::new(),
        };
    }

    // Prefer an explicit last `MAO_VERDICT:` marker so quoted instructions
    // earlier in a transcript do not override the actual final decision.
    let mut explicit: Option<bool> = None;
    for raw in trimmed.lines() {
        let upper = raw.trim().to_ascii_uppercase();
        if let Some(pos) = upper.find("MAO_VERDICT:") {
            let tail = upper[pos + "MAO_VERDICT:".len()..].trim();
            if tail.starts_with("CHANGES_REQUESTED")
                || tail.starts_with("REQUEST_CHANGES")
                || tail.starts_with("REJECTED")
            {
                explicit = Some(false);
            } else if tail.starts_with("APPROVED") || tail.starts_with("PASS") {
                explicit = Some(true);
            }
        }
    }

    let summary = clean_review_summary(trimmed, 2400);
    let feedback = clean_review_summary(trimmed, 3200);
    let findings = parse_review_findings(trimmed);
    let low_only = !findings.is_empty() && findings.iter().all(|f| f.severity == "low");
    match explicit {
        Some(true) => ReviewVerdict::Approved { summary },
        Some(false) if low_only => ReviewVerdict::Approved { summary },
        Some(false) => ReviewVerdict::ChangesRequested { feedback },
        None => {
            let lower = trimmed.to_ascii_lowercase();
            let negative = [
                "changes requested",
                "changes_requested",
                "must fix",
                "blocking issue",
                "blocker:",
                "need to fix",
                "issues found",
                "需要修改",
                "存在问题",
                "不通过",
                "打回修改",
            ];
            if !low_only
                && negative
                    .iter()
                    .any(|needle| lower.contains(needle) || trimmed.contains(needle))
            {
                ReviewVerdict::ChangesRequested { feedback }
            } else {
                ReviewVerdict::Approved { summary }
            }
        }
    }
}

fn diff_fingerprint(files: &[(String, usize, usize)], diff_summary: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut sorted: Vec<_> = files.to_vec();
    sorted.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    sorted.hash(&mut hasher);
    diff_summary.trim().hash(&mut hasher);
    format!("{:016x}:{}", hasher.finish(), sorted.len())
}

fn concise_excerpt(text: &str, max_chars: usize) -> String {
    let clean = text.trim();
    match clean.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", clean[..idx].trim_end()),
        None => clean.to_string(),
    }
}

fn usable_agents(s: &UiState) -> Vec<AgentDiscoveryInfo> {
    let list: Vec<AgentDiscoveryInfo> = agents::by_standing(&s.agents)
        .into_iter()
        .filter_map(|(a, standing)| (standing == Standing::Usable).then_some(a))
        .collect();
    if list.is_empty() {
        s.agents.clone()
    } else {
        list
    }
}

pub fn default_reviewer_agent(s: &UiState, coder_agent: &str) -> String {
    let usable = usable_agents(s);
    if usable.is_empty() {
        return coder_agent.to_string();
    }
    for preferred in ["codex", "claude", "opencode"] {
        if preferred != coder_agent && usable.iter().any(|a| a.id == preferred) {
            return preferred.to_string();
        }
    }
    usable
        .iter()
        .find(|a| a.id != coder_agent)
        .or_else(|| usable.first())
        .map(|a| a.id.clone())
        .unwrap_or_else(|| coder_agent.to_string())
}

fn active_coder_agent(s: &UiState, slot: Slot) -> String {
    match slot {
        Slot::Session => s
            .current()
            .map(|info| info.agent_id.clone())
            .unwrap_or_else(|| s.start_agent.clone()),
        Slot::Start => s.start_agent.clone(),
    }
}

fn slot_asid(s: &UiState, slot: Slot) -> Option<&str> {
    match slot {
        Slot::Start => None,
        Slot::Session => s
            .selected
            .as_deref()
            .filter(|id| !id.is_empty() && !id.starts_with("new-")),
    }
}

fn has_session_config_override(s: &UiState, asid: Option<&str>) -> bool {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .is_some_and(|ov| !ov.is_empty())
}

pub fn effective_max_rounds(s: &UiState, asid: Option<&str>) -> u8 {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.max_rounds)
        .unwrap_or(s.cfg.ui.mao.max_rounds)
        .clamp(1, 5)
}

pub fn effective_auto_failover(s: &UiState, asid: Option<&str>) -> bool {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.auto_failover)
        .unwrap_or(s.cfg.ui.mao.auto_failover)
}

pub fn effective_auto_review(s: &UiState, asid: Option<&str>) -> bool {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.auto_review)
        .unwrap_or(s.cfg.ui.mao.auto_review)
}

pub fn effective_reviewer_for(s: &UiState, coder_agent: &str, asid: Option<&str>) -> MaoRole {
    let usable = usable_agents(s);
    let session_cfg = asid
        .and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.reviewer.as_ref());
    if let Some(cfg) = session_cfg.or(s.cfg.ui.mao.reviewer.as_ref()) {
        let valid = usable.is_empty() || usable.iter().any(|a| a.id == cfg.agent);
        if valid {
            let model = match cfg.model.as_ref() {
                Some(m) if !model_in_options(s, &cfg.agent, &m.model_id) => {
                    preferred_strong_reviewer_model(s, &cfg.agent)
                }
                Some(m) => Some(m.clone()),
                None => preferred_strong_reviewer_model(s, &cfg.agent),
            };
            return MaoRole {
                agent: cfg.agent.clone(),
                model,
                machine: cfg.machine.clone(),
            };
        }
    }
    for prefer_different in [true, false] {
        for entry in &s.cfg.ui.mao.shepherd_pool {
            if entry.agent.trim().is_empty() {
                continue;
            }
            let same = entry.agent.eq_ignore_ascii_case(coder_agent);
            if (prefer_different && same) || (!prefer_different && !same) {
                continue;
            }
            let valid = entry.machine.is_some()
                || usable.is_empty()
                || usable
                    .iter()
                    .any(|a| a.id.eq_ignore_ascii_case(&entry.agent));
            if !valid {
                continue;
            }
            if entry.machine.is_none()
                && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_some()
            {
                continue;
            }
            let model = match entry.model.as_ref() {
                Some(m) => Some(m.clone()),
                None => preferred_strong_reviewer_model(s, &entry.agent),
            };
            return MaoRole {
                agent: entry.agent.clone(),
                model,
                machine: entry.machine.clone(),
            };
        }
    }
    let default_agent = default_reviewer_agent(s, coder_agent);
    let default_model = preferred_strong_reviewer_model(s, &default_agent);
    MaoRole {
        agent: default_agent,
        model: default_model,
        machine: None,
    }
}

pub fn effective_reviewer(s: &UiState, coder_agent: &str) -> MaoRole {
    effective_reviewer_for(s, coder_agent, None)
}

fn catalog_for_agent<'a>(s: &'a UiState, agent_id: &str) -> Option<&'a Arc<CatalogView>> {
    if let Some(view) = s.orchestration.reviewer_catalogs.get(agent_id) {
        return Some(view);
    }
    if s.start_agent == agent_id {
        if let Some(view) = s.start_catalog.as_ref() {
            return Some(view);
        }
    }
    if let Some(info) = s.current() {
        if info.agent_id == agent_id {
            if let Some(view) = s.catalog.as_ref() {
                return Some(view);
            }
        }
    }
    None
}

pub fn ensure_reviewer_catalog(s: &mut UiState, agent_id: &str) {
    if agent_id.is_empty() || catalog_for_agent(s, agent_id).is_some() {
        return;
    }
    if s.orchestration
        .catalog_requests
        .values()
        .any(|existing| existing == agent_id)
    {
        return;
    }
    let request = s.next_token;
    s.next_token += 1;
    s.orchestration
        .catalog_requests
        .insert(request, agent_id.to_string());
    s.send(Command::Compose(ComposeCommand::Catalog {
        request,
        agent: agent_id.to_string(),
        directory: None,
        asid: None,
    }));
}

pub fn on_catalog(s: &mut UiState, request: u64, agent: &str, view: Arc<CatalogView>) {
    let requested = s.orchestration.catalog_requests.remove(&request);
    let key = requested.as_deref().unwrap_or(agent).to_string();
    if !key.is_empty() {
        s.orchestration.reviewer_catalogs.insert(key.clone(), view);
        if s.cfg.ui.mao.reviewer.as_ref().is_some_and(|r| {
            r.agent == key
                && (r.model.is_none()
                    || r.model
                        .as_ref()
                        .is_some_and(|m| !model_in_options(s, &key, &m.model_id)))
        }) {
            if let Some(strong) = preferred_strong_reviewer_model(s, &key) {
                let mut next = s.cfg.ui.mao.clone();
                if let Some(rev) = next.reviewer.as_mut() {
                    rev.model = Some(strong);
                }
                save_mao_prefs(s, next);
            }
        }
    }
}

fn model_in_options(s: &UiState, agent_id: &str, model_id: &str) -> bool {
    let opts = model_options(s, agent_id);
    opts.is_empty() || opts.iter().any(|(_, id, _, _)| id == model_id)
}

fn has_mini_word(hay: &str) -> bool {
    hay.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "mini")
}

#[cfg(test)]
fn cheap_model_score(id: &str, name: &str) -> u8 {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    if hay.contains("nano") {
        0
    } else if has_mini_word(&hay)
        || hay.contains("haiku")
        || hay.contains("flash")
        || hay.contains("5.6-luna")
    {
        1
    } else if hay.contains("lite")
        || hay.contains("small")
        || hay.contains("deepseek")
        || hay.contains("luna")
    {
        2
    } else if hay.contains("terra") || hay.contains("sonnet") || hay.contains("codex") {
        3
    } else if hay.contains("sol") {
        4
    } else if hay.contains("astra")
        || hay.contains("opus")
        || hay.contains("pro")
        || hay.contains("max")
    {
        5
    } else {
        4
    }
}

#[cfg(test)]
pub fn preferred_cheap_model(s: &UiState, agent_id: &str) -> Option<ModelRef> {
    let mut options = model_options(s, agent_id);
    if options.is_empty() {
        return None;
    }
    options.sort_by_key(|(_, id, name, _)| cheap_model_score(id, name));
    let (provider_id, model_id, _, variants) = options.into_iter().next()?;
    let variant = ["low", "minimal", "medium"]
        .into_iter()
        .find(|tier| variants.iter().any(|v| v.eq_ignore_ascii_case(tier)))
        .map(|s| s.to_string())
        .or_else(|| variants.first().cloned());
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

fn strong_reviewer_model_score(id: &str, name: &str) -> u8 {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    let is_mini = has_mini_word(&hay);
    let is_light = hay.contains("nano")
        || is_mini
        || hay.contains("haiku")
        || hay.contains("flash")
        || hay.contains("lite")
        || hay.contains("small")
        || hay.contains("spark");
    if hay.contains("nano") {
        6
    } else if is_mini || hay.contains("haiku") || hay.contains("flash") {
        5
    } else if is_light || hay.contains("luna") {
        4
    } else if hay.contains("astra")
        || hay.contains("carbon")
        || hay.contains("opus")
        || hay.contains("fable")
        || hay.contains("orchestrator")
        || hay.contains("v4-pro")
        || hay.contains("gpt-5.4")
        || hay.contains("gpt-5.3")
        || hay.contains("gpt-5.2")
        || hay.contains("o3")
    {
        0
    } else if hay.contains("sol")
        || hay.contains("gpt-6")
        || hay.contains("codex")
        || hay.contains("pro")
        || hay.contains("max")
        || hay.contains("sonnet")
        || hay.contains("gpt-5")
    {
        1
    } else if hay.contains("terra") || hay.contains("reasoner") || hay.contains("r1") {
        2
    } else {
        3
    }
}

fn fast_worker_model_score(id: &str, name: &str) -> u8 {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    if hay.contains("flash") || hay.contains("free") {
        0
    } else if hay.contains("6-luna") || hay.contains("luna") || hay.contains("haiku") {
        1
    } else if hay.contains("fast") || has_mini_word(&hay) || hay.contains("lite") {
        2
    } else if hay.contains("sonnet") || hay.contains("terra") || hay.contains("step") {
        3
    } else {
        4
    }
}

pub fn preferred_fast_worker_model(s: &UiState, agent_id: &str) -> Option<ModelRef> {
    let mut options = model_options(s, agent_id);
    if options.is_empty() {
        return None;
    }
    options.sort_by_key(|(_, id, name, _)| fast_worker_model_score(id, name));
    let (provider_id, model_id, _, variants) = options.into_iter().next()?;
    let variant = ["medium", "low"]
        .into_iter()
        .find(|tier| variants.iter().any(|v| v.eq_ignore_ascii_case(tier)))
        .map(|s| s.to_string());
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

/// Default Reviewer/Auditor model when the user has not explicitly picked a model:
/// prefers the strongest reasoning/auditing model in the catalog with `high` effort.
pub fn preferred_strong_reviewer_model(s: &UiState, agent_id: &str) -> Option<ModelRef> {
    let mut options = model_options(s, agent_id);
    if options.is_empty() {
        return None;
    }
    options.sort_by_key(|(_, id, name, _)| strong_reviewer_model_score(id, name));
    let (provider_id, model_id, _, variants) = options.into_iter().next()?;
    let variant = ["high", "xhigh", "max", "medium"]
        .into_iter()
        .find(|tier| variants.iter().any(|v| v.eq_ignore_ascii_case(tier)))
        .map(|s| s.to_string())
        .or_else(|| variants.last().cloned());
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

fn model_options(s: &UiState, agent_id: &str) -> Vec<(String, String, String, Vec<String>)> {
    if let Some(view) = catalog_for_agent(s, agent_id) {
        let mut out = Vec::new();
        for (provider, model_id, display) in composer::catalog_models(view) {
            let model_ref = ModelRef {
                provider_id: provider.clone(),
                model_id: model_id.clone(),
                variant: None,
            };
            let mut variants: Vec<String> = catalog_model_info(view, &model_ref)
                .and_then(|info| info.variants.as_ref())
                .map(|list| list.iter().map(|v| v.id.clone()).collect())
                .unwrap_or_default();
            order_efforts(&mut variants, |v| Some(v.as_str()));
            out.push((provider, model_id, display, variants));
        }
        if !out.is_empty() {
            return out;
        }
    }

    s.agents
        .iter()
        .find(|a| a.id == agent_id)
        .map(|a| {
            a.models
                .iter()
                .map(|m| {
                    let mut tiers = m.reasoning_effort_tiers.clone();
                    order_efforts(&mut tiers, |v| Some(v.as_str()));
                    let name = if m.name.trim().is_empty() {
                        readable_catalog_id(&m.id)
                    } else {
                        m.name.clone()
                    };
                    (m.provider_id.clone(), m.id.clone(), name, tiers)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn resolved_reviewer_model<'a>(
    s: &'a UiState,
    role: &'a MaoRole,
) -> (Option<ModelRef>, Option<&'a str>) {
    if let Some(m) = &role.model {
        if model_in_options(s, &role.agent, &m.model_id) {
            let display = catalog_for_agent(s, &role.agent)
                .and_then(|v| catalog_model_info(v, m))
                .map(|i| i.name.as_str());
            return (Some(m.clone()), display);
        }
    }
    if let Some(strong) = preferred_strong_reviewer_model(s, &role.agent) {
        let display = catalog_for_agent(s, &role.agent)
            .and_then(|v| catalog_model_info(v, &strong))
            .map(|i| i.name.as_str());
        return (Some(strong), display);
    }
    if let Some(view) = catalog_for_agent(s, &role.agent) {
        if let Some(def) = view.catalog.defaults.model.as_ref() {
            let display = catalog_model_info(view, def).map(|i| i.name.as_str());
            return (Some(def.clone()), display);
        }
    }
    (None, None)
}

fn variants_for_model(s: &UiState, agent_id: &str, model: Option<&ModelRef>) -> Vec<String> {
    let Some(m) = model else {
        return Vec::new();
    };
    if let Some(view) = catalog_for_agent(s, agent_id) {
        if let Some(info) = catalog_model_info(view, m) {
            let mut variants: Vec<String> = info
                .variants
                .as_ref()
                .map(|list| list.iter().map(|v| v.id.clone()).collect())
                .unwrap_or_default();
            order_efforts(&mut variants, |v| Some(v.as_str()));
            return variants;
        }
    }
    let mut tiers = s
        .agents
        .iter()
        .find(|a| a.id == agent_id)
        .and_then(|a| {
            a.models.iter().find(|entry| {
                entry.id == m.model_id || bare_catalog_id(&entry.id) == bare_catalog_id(&m.model_id)
            })
        })
        .map(|entry| entry.reasoning_effort_tiers.clone())
        .unwrap_or_default();
    order_efforts(&mut tiers, |v| Some(v.as_str()));
    tiers
}

fn save_mao_prefs(s: &mut UiState, prefs: MaoPrefs) {
    let sync_start = s.cfg.ui.mao.shepherd_pool != prefs.shepherd_pool
        || (!s.cfg.ui.mao.enabled && prefs.enabled);
    s.edit(ConfigEdit::Mao(prefs));
    if sync_start && is_start_enabled(s) {
        if let Some(lead) = first_healthy_shepherd_entry(s) {
            let agent_changed = !s.start_agent.eq_ignore_ascii_case(&lead.agent);
            if agent_changed {
                if !s.start_cwd_explicit {
                    s.start_cwd = rune::TextEdit::new(
                        s.start_default_directory(&lead.agent).display().to_string(),
                    );
                }
                s.completions.clear();
                s.send(Command::LoadProjects {
                    agent: lead.agent.clone(),
                });
                s.start_agent = lead.agent.clone();
                s.start_mode = None;
                s.start_catalog = None;
                s.refresh_start_catalog();
            }
            s.start_model = lead.model;
        }
    }
}

/// Whether the built-in MAO plugin is enabled in Settings → Plugins.
pub fn plugin_enabled(s: &UiState) -> bool {
    crate::plugin::is_enabled("mao", &s.cfg.plugins_disabled)
}

/// Whether global MAO orchestration is active on Start/Home.
pub fn is_start_enabled(s: &UiState) -> bool {
    plugin_enabled(s) && s.cfg.ui.mao.enabled
}

pub fn is_session_mao_enabled(s: &UiState, asid: &str) -> bool {
    if !plugin_enabled(s) {
        return false;
    }
    match s.cfg.ui.mao.session_overrides.get(asid) {
        Some(&on) => on,
        None => s.orchestration.is_session_enabled(asid),
    }
}

fn set_session_mao_override(s: &mut UiState, asid: &str, enabled: bool) {
    if asid.is_empty() || asid.starts_with("new-") {
        return;
    }
    let mut next = s.cfg.ui.mao.clone();
    next.session_overrides.insert(asid.to_string(), enabled);
    while next.session_overrides.len() > 256 {
        let Some(oldest) = next
            .session_overrides
            .keys()
            .find(|k| k.as_str() != asid)
            .cloned()
        else {
            break;
        };
        next.session_overrides.remove(&oldest);
    }
    save_mao_prefs(s, next);
}

pub fn is_slot_enabled(s: &UiState, slot: Slot) -> bool {
    match slot {
        Slot::Start => is_start_enabled(s),
        Slot::Session => s
            .selected
            .as_deref()
            .is_some_and(|asid| is_session_mao_enabled(s, asid)),
    }
}

fn ensure_default_reviewer_prefs(s: &mut UiState, slot: Slot) {
    let coder = active_coder_agent(s, slot);
    let role = effective_reviewer(s, &coder);
    ensure_reviewer_catalog(s, &role.agent);
    if s.cfg.ui.mao.reviewer.is_none() {
        let mut next = s.cfg.ui.mao.clone();
        next.reviewer = Some(MaoRoleConfig {
            agent: role.agent,
            model: role.model,
            machine: role.machine,
        });
        save_mao_prefs(s, next);
    }
}

fn toggle_enabled(s: &mut UiState, slot: Slot) {
    match slot {
        Slot::Start => {
            let mut next = s.cfg.ui.mao.clone();
            next.enabled = !next.enabled;
            let enabling = next.enabled;
            save_mao_prefs(s, next);
            if enabling {
                ensure_default_reviewer_prefs(s, Slot::Start);
            }
        }
        Slot::Session => {
            let Some(asid) = s.selected.clone() else {
                return;
            };
            let next_on = !is_session_mao_enabled(s, &asid);
            if next_on {
                s.orchestration.enabled_sessions.insert(asid.clone());
                set_session_mao_override(s, &asid, true);
                ensure_default_reviewer_prefs(s, Slot::Session);
                if !asid.starts_with("new-") {
                    s.auto_approve.insert(asid.clone(), true);
                    s.send(Command::Compose(
                        crate::model::compose::ComposeCommand::SetAutoApprove {
                            asid: AgentSessionId(asid),
                            enabled: true,
                        },
                    ));
                }
            } else {
                s.orchestration.enabled_sessions.remove(&asid);
                set_session_mao_override(s, &asid, false);
            }
        }
    }
}

enum SlotConfigTarget<'a> {
    Global(&'a mut MaoPrefs),
    Session(&'a mut MaoSessionOverride),
}

fn mutate_slot_config(s: &mut UiState, slot: Slot, f: impl FnOnce(SlotConfigTarget<'_>)) {
    let asid = slot_asid(s, slot).map(str::to_string);
    let mut next = s.cfg.ui.mao.clone();
    if let Some(id) = asid {
        let entry = next.session_configs.entry(id.clone()).or_default();
        f(SlotConfigTarget::Session(entry));
        if next
            .session_configs
            .get(&id)
            .is_some_and(MaoSessionOverride::is_empty)
        {
            next.session_configs.remove(&id);
        } else {
            while next.session_configs.len() > 256 {
                let Some(oldest) = next
                    .session_configs
                    .keys()
                    .find(|k| k.as_str() != id)
                    .cloned()
                else {
                    break;
                };
                next.session_configs.remove(&oldest);
            }
        }
    } else {
        f(SlotConfigTarget::Global(&mut next));
    }
    save_mao_prefs(s, next);
}

fn reset_session_mao_config(s: &mut UiState, anchor: MaoMenuAnchor) {
    let slot = anchor.slot();
    if let Some(asid) = slot_asid(s, slot).map(str::to_string) {
        let mut next = s.cfg.ui.mao.clone();
        if next.session_configs.remove(&asid).is_some() {
            save_mao_prefs(s, next);
        }
    }
    s.menu = Some(OpenMenu::MaoReviewer(anchor));
}

fn open_shepherd_model_picker(s: &mut UiState, kind: OpenMenu, agent_id: &str) {
    ensure_reviewer_catalog(s, agent_id);
    s.model_query = TextEdit::new("");
    s.model_picker.reset();
    s.menu = Some(kind);
}

fn set_reviewer_agent(s: &mut UiState, anchor: MaoMenuAnchor, agent_id: String) {
    let slot = anchor.slot();
    ensure_reviewer_catalog(s, &agent_id);
    let coder = active_coder_agent(s, slot);
    let asid = slot_asid(s, slot).map(str::to_string);
    let machine = effective_reviewer_for(s, &coder, asid.as_deref()).machine;
    let role = MaoRoleConfig {
        agent: agent_id,
        model: None,
        machine,
    };
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.reviewer = Some(role),
        SlotConfigTarget::Global(global) => global.reviewer = Some(role),
    });
}

fn set_reviewer_default_model(s: &mut UiState, anchor: MaoMenuAnchor) {
    let slot = anchor.slot();
    let coder = active_coder_agent(s, slot);
    let asid = slot_asid(s, slot).map(str::to_string);
    let cur = effective_reviewer_for(s, &coder, asid.as_deref());
    let role = MaoRoleConfig {
        agent: cur.agent,
        model: None,
        machine: cur.machine,
    };
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.reviewer = Some(role),
        SlotConfigTarget::Global(global) => global.reviewer = Some(role),
    });
}

fn set_reviewer_model_with_variant(
    s: &mut UiState,
    anchor: MaoMenuAnchor,
    provider_id: String,
    model_id: String,
    explicit_variant: Option<Option<String>>,
) {
    let slot = anchor.slot();
    let coder = active_coder_agent(s, slot);
    let asid = slot_asid(s, slot).map(str::to_string);
    let current = effective_reviewer_for(s, &coder, asid.as_deref());
    let catalog = catalog_for_agent(s, &current.agent).map(|arc| arc.as_ref());
    let mut picked = composer::choose_model(catalog, current.model.as_ref(), provider_id, model_id);
    if let Some(var_override) = explicit_variant {
        picked.variant = var_override;
    }
    let role = MaoRoleConfig {
        agent: current.agent,
        model: Some(picked),
        machine: current.machine,
    };
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.reviewer = Some(role),
        SlotConfigTarget::Global(global) => global.reviewer = Some(role),
    });
}

fn set_reviewer_machine(s: &mut UiState, anchor: MaoMenuAnchor, machine: Option<String>) {
    let slot = anchor.slot();
    let coder = active_coder_agent(s, slot);
    let asid = slot_asid(s, slot).map(str::to_string);
    let current = effective_reviewer_for(s, &coder, asid.as_deref());
    let role = MaoRoleConfig {
        agent: current.agent,
        model: current.model,
        machine,
    };
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.reviewer = Some(role),
        SlotConfigTarget::Global(global) => global.reviewer = Some(role),
    });
    s.menu = Some(OpenMenu::MaoReviewer(anchor));
}

fn set_max_rounds(s: &mut UiState, anchor: MaoMenuAnchor, rounds: u8) {
    let slot = anchor.slot();
    let clamped = rounds.clamp(1, 5);
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.max_rounds = Some(clamped),
        SlotConfigTarget::Global(global) => global.max_rounds = clamped,
    });
    s.menu = Some(OpenMenu::MaoReviewer(anchor));
}

fn toggle_auto_failover(s: &mut UiState, anchor: MaoMenuAnchor) {
    let slot = anchor.slot();
    let asid = slot_asid(s, slot).map(str::to_string);
    let next_val = !effective_auto_failover(s, asid.as_deref());
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.auto_failover = Some(next_val),
        SlotConfigTarget::Global(global) => global.auto_failover = next_val,
    });
    s.menu = Some(OpenMenu::MaoReviewer(anchor));
}

fn toggle_auto_review(s: &mut UiState, anchor: MaoMenuAnchor) {
    let slot = anchor.slot();
    let asid = slot_asid(s, slot).map(str::to_string);
    let next_val = !effective_auto_review(s, asid.as_deref());
    mutate_slot_config(s, slot, |target| match target {
        SlotConfigTarget::Session(ov) => ov.auto_review = Some(next_val),
        SlotConfigTarget::Global(global) => global.auto_review = next_val,
    });
    s.menu = Some(OpenMenu::MaoReviewer(anchor));
}

pub fn on_baseline_captured(
    s: &mut UiState,
    run_id: &str,
    base_commit: Option<String>,
    base_commits: std::collections::BTreeMap<String, String>,
) {
    if base_commits.is_empty() && base_commit.is_none() {
        return;
    }
    if let Some(run) = s.orchestration.runs.iter_mut().find(|r| r.id == run_id) {
        if run.base_commits.is_empty() && !base_commits.is_empty() {
            run.base_commits = base_commits;
        }
        if run.base_commit.is_none() {
            run.base_commit = base_commit.or_else(|| run.base_commits.values().next().cloned());
        }
        persist_runs(s);
    }
}

pub fn on_start_submitted(
    s: &mut UiState,
    pending_asid: &str,
    prompt: &str,
    cwd: &str,
    coder_agent: &str,
    coder_model: Option<ModelRef>,
) {
    if !is_start_enabled(s) {
        return;
    }
    s.orchestration
        .enabled_sessions
        .insert(pending_asid.to_string());
    let reviewer = effective_reviewer(s, coder_agent);
    ensure_reviewer_catalog(s, &reviewer.agent);
    let seq = {
        s.orchestration.next_seq += 1;
        s.orchestration.next_seq
    };
    let now = now_ms();
    let max_rounds = s.cfg.ui.mao.max_rounds.clamp(1, 5);
    let lang = s.cfg.general.language;
    let coder_name = s.agent_name(coder_agent);
    let id = format!("mao-{seq}");
    let goal_str = prompt.trim().to_string();
    let cwd_str = cwd.trim().to_string();
    let run = MaoRun {
        id: id.clone(),
        computer: s.current_computer().to_string(),
        goal: goal_str.clone(),
        cwd: cwd_str.clone(),
        coder: MaoRole {
            agent: coder_agent.to_string(),
            model: coder_model,
            machine: None,
        },
        reviewer,
        coder_asid: pending_asid.to_string(),
        reviewer_asid: None,
        pending_reviewer_token: None,
        pending_review_diff: false,
        pre_review_msg_id: None,
        base_commit: None,
        base_commits: std::collections::BTreeMap::new(),
        last_diff_fingerprint: None,
        snapshot_retries: 0,
        round: 1,
        max_rounds,
        phase: MaoPhase::Coding { round: 1 },
        files: Vec::new(),
        coder_summary: String::new(),
        review_summary: String::new(),
        findings: Vec::new(),
        steps: vec![MaoStep {
            kind: MaoStepKind::Coding,
            round: 1,
            title: format!("{} #1 · {coder_name}", tr_ref(lang, "Coding")),
            detail: concise_excerpt(prompt, 180),
            status: "running",
            asid: Some(pending_asid.to_string()),
            time_ms: now,
        }],
        expanded: false,
        created_ms: now,
        updated_ms: now,
        ..Default::default()
    };
    s.orchestration.runs.push(run);
    s.orchestration.selected_run = Some(id.clone());
    if !cwd_str.is_empty() {
        s.send(Command::MaoCaptureBaseline {
            run_id: id,
            cwd: cwd_str,
            goal: goal_str,
        });
    }
    persist_runs(s);
}

pub fn preserve_session_title(s: &mut UiState, asid: &str) {
    if asid.is_empty()
        || asid.starts_with("new-")
        || s.orchestration.preserved_titles.contains_key(asid)
    {
        return;
    }
    if let Some(title) = s
        .session_by_id(asid)
        .map(|info| info.title.trim().to_string())
        .filter(|t| {
            !t.is_empty() && t != asid && !t.starts_with("[Shepherd ") && !t.starts_with("[MAO ")
        })
    {
        s.orchestration
            .preserved_titles
            .insert(asid.to_string(), title);
    }
}

pub fn on_user_renamed_session(s: &mut UiState, asid: &str, title: &str) {
    let trimmed = title.trim();
    if !trimmed.is_empty() && s.orchestration.preserved_titles.contains_key(asid) {
        s.orchestration
            .preserved_titles
            .insert(asid.to_string(), trimmed.to_string());
    }
}

pub fn on_session_submitted(s: &mut UiState, asid: &str, prompt: &str) {
    if !is_session_mao_enabled(s, asid) {
        return;
    }
    preserve_session_title(s, asid);
    // Manual prompts inside a dedicated Reviewer session should not fork nested MAO runs.
    if s.orchestration
        .runs
        .iter()
        .any(|r| r.reviewer_asid.as_deref() == Some(asid))
    {
        return;
    }

    let now = now_ms();
    let lang = s.cfg.general.language;
    if let Some(existing_idx) = s
        .orchestration
        .runs
        .iter()
        .rposition(|r| r.coder_asid == asid)
    {
        if !s.orchestration.runs[existing_idx].is_active() {
            let existing_coder = s.orchestration.runs[existing_idx].coder.agent.clone();
            let coder_name = agents::name(&existing_coder, &s.agents);
            let session_reviewer = effective_reviewer_for(s, &existing_coder, Some(asid));
            let session_rounds = effective_max_rounds(s, Some(asid));
            let existing = &mut s.orchestration.runs[existing_idx];
            existing.reviewer = session_reviewer;
            existing.round = 1;
            existing.max_rounds = session_rounds;
            existing.goal = prompt.trim().to_string();
            existing.phase = MaoPhase::Coding { round: 1 };
            existing.pending_review_diff = false;
            existing.base_commits.clear();
            existing.base_commit = None;
            existing.last_diff_fingerprint = None;
            existing.snapshot_retries = 0;
            existing.files.clear();
            existing.coder_summary.clear();
            existing.review_summary.clear();
            existing.findings.clear();
            existing.updated_ms = now;
            existing.steps.push(MaoStep {
                kind: MaoStepKind::Coding,
                round: 1,
                title: format!("{} #1 · {coder_name}", tr_ref(lang, "Follow-up coding")),
                detail: concise_excerpt(prompt, 180),
                status: "running",
                asid: Some(asid.to_string()),
                time_ms: now,
            });
            let run_id = existing.id.clone();
            let run_cwd = existing.cwd.clone();
            let run_goal = existing.goal.clone();
            s.orchestration.selected_run = Some(run_id.clone());
            if !run_cwd.trim().is_empty() {
                s.send(Command::MaoCaptureBaseline {
                    run_id,
                    cwd: run_cwd,
                    goal: run_goal,
                });
            }
            persist_runs(s);
        } else {
            s.orchestration.runs[existing_idx].updated_ms = now;
        }
        return;
    }

    let info = s.session_by_id(asid).cloned();
    let coder_agent = info
        .as_ref()
        .map(|i| i.agent_id.clone())
        .unwrap_or_else(|| s.start_agent.clone());
    let coder_model = info.as_ref().and_then(|i| i.model.clone());
    let cwd = info
        .as_ref()
        .and_then(|i| i.directory.clone())
        .unwrap_or_default();
    let reviewer = effective_reviewer_for(s, &coder_agent, Some(asid));
    ensure_reviewer_catalog(s, &reviewer.agent);
    let max_rounds = effective_max_rounds(s, Some(asid));
    let seq = {
        s.orchestration.next_seq += 1;
        s.orchestration.next_seq
    };
    let coder_name = s.agent_name(&coder_agent);
    let id = format!("mao-{seq}");
    let goal_str = prompt.trim().to_string();
    s.orchestration.runs.push(MaoRun {
        id: id.clone(),
        computer: s.current_computer().to_string(),
        goal: goal_str.clone(),
        cwd: cwd.clone(),
        coder: MaoRole {
            agent: coder_agent,
            model: coder_model,
            machine: None,
        },
        reviewer,
        coder_asid: asid.to_string(),
        reviewer_asid: None,
        pending_reviewer_token: None,
        pending_review_diff: false,
        pre_review_msg_id: None,
        base_commit: None,
        base_commits: std::collections::BTreeMap::new(),
        last_diff_fingerprint: None,
        snapshot_retries: 0,
        round: 1,
        max_rounds,
        phase: MaoPhase::Coding { round: 1 },
        files: Vec::new(),
        coder_summary: String::new(),
        review_summary: String::new(),
        findings: Vec::new(),
        steps: vec![MaoStep {
            kind: MaoStepKind::Coding,
            round: 1,
            title: format!("{} #1 · {coder_name}", tr_ref(lang, "Coding")),
            detail: concise_excerpt(prompt, 180),
            status: "running",
            asid: Some(asid.to_string()),
            time_ms: now,
        }],
        expanded: false,
        created_ms: now,
        updated_ms: now,
        ..Default::default()
    });
    if !cwd.trim().is_empty() {
        s.send(Command::MaoCaptureBaseline {
            run_id: id.clone(),
            cwd,
            goal: goal_str,
        });
    }
    s.orchestration.selected_run = Some(id);
    s.sync_watch();
    persist_runs(s);
}

pub fn on_session_created(s: &mut UiState, token: u64, info: &AgentSessionInfo) {
    let pending_id = format!("new-{token}");
    let real_id = info.asid.0.clone();
    let mut promoted_mao = false;
    if s.orchestration.enabled_sessions.remove(&pending_id)
        && s.cfg.ui.mao.session_overrides.get(&real_id) != Some(&false)
    {
        s.orchestration.enabled_sessions.insert(real_id.clone());
        promoted_mao = true;
    }
    let mut matched = false;
    let mut lineage_pairs: Vec<(String, String)> = Vec::new();
    let mut created_reviewer: Option<String> = None;
    let mut baseline_captures: Vec<(String, String, String)> = Vec::new();

    for run in &mut s.orchestration.runs {
        if run.coder_asid == pending_id {
            run.coder_asid = real_id.clone();
            if s.cfg.ui.mao.session_overrides.get(&real_id) != Some(&false) {
                s.orchestration.enabled_sessions.insert(real_id.clone());
                promoted_mao = true;
            }
            if run.cwd.is_empty() {
                if let Some(dir) = &info.directory {
                    run.cwd = dir.clone();
                }
            }
            if run.base_commits.is_empty() && !run.cwd.trim().is_empty() {
                baseline_captures.push((run.id.clone(), run.cwd.clone(), run.goal.clone()));
            }
            for step in &mut run.steps {
                if step.asid.as_deref() == Some(pending_id.as_str()) {
                    step.asid = Some(real_id.clone());
                }
            }
            run.updated_ms = now_ms();
            matched = true;
        }
        if run.pending_reviewer_token == Some(token) {
            run.pending_reviewer_token = None;
            run.reviewer_asid = Some(real_id.clone());
            if let Some(step) = run
                .steps
                .iter_mut()
                .rev()
                .find(|st| st.kind == MaoStepKind::Review && st.asid.is_none())
            {
                step.asid = Some(real_id.clone());
            }
            run.updated_ms = now_ms();
            if !run.coder_asid.starts_with("new-") {
                lineage_pairs.push((real_id.clone(), run.coder_asid.clone()));
            }
            created_reviewer = Some(real_id.clone());
            matched = true;
        }
    }

    for (run_id, cwd, goal) in baseline_captures {
        s.send(Command::MaoCaptureBaseline { run_id, cwd, goal });
    }
    for (child, parent) in &lineage_pairs {
        s.remember_subagent_context(child, Some(parent));
    }
    if let Some(rev_id) = created_reviewer {
        s.timelines.entry(rev_id.clone()).or_default();
        if s.mode == Mode::Session {
            if let Some((_, coder_parent)) = lineage_pairs.first() {
                if !coder_parent.starts_with("new-") && coder_parent != &rev_id {
                    s.open_detail(coder_parent, &rev_id);
                }
            }
        }
    }
    if promoted_mao {
        set_session_mao_override(s, &real_id, true);
    }
    if matched {
        s.auto_approve.insert(real_id, true);
        s.sync_watch();
        persist_runs(s);
    }
}

fn latest_assistant_entry(
    timelines: &HashMap<String, super::timeline::SessionTimeline>,
    asid: &str,
) -> Option<(String, String)> {
    let tl = timelines.get(asid)?;
    let last_item = tl.items.iter().rev().find(|item| {
        item.role == TimelineRole::Assistant && matches!(item.part, AgentPart::Text { .. })
    })?;
    let target_msg = last_item.message_id.clone();
    let mut text = String::new();
    for item in &tl.items {
        if item.role == TimelineRole::Assistant && item.message_id == target_msg {
            if let AgentPart::Text { text: chunk } = &item.part {
                if !text.is_empty() && !chunk.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
    }
    if text.trim().is_empty() {
        return None;
    }
    Some((target_msg, text))
}

pub fn on_session_status(s: &mut UiState, asid: &str, status: AgentSessionStatus) {
    let lang = s.cfg.general.language;
    let now = now_ms();

    let mut gateway_reads: Vec<String> = Vec::new();
    for run in &s.orchestration.runs {
        if !run.id.starts_with("o_") || !run.is_active() {
            continue;
        }
        let matches_role = run.coder_asid == asid || run.reviewer_asid.as_deref() == Some(asid);
        if matches_role
            && matches!(
                status,
                AgentSessionStatus::Idle
                    | AgentSessionStatus::Failed
                    | AgentSessionStatus::Interrupted
            )
            && !gateway_reads.contains(&run.id)
        {
            gateway_reads.push(run.id.clone());
        }
    }
    for run_id in &gateway_reads {
        request_gateway_read(s, run_id);
    }

    // Check Coder state transitions first (local standalone runs only).
    let mut prepare_cmd: Option<Command> = None;
    for run in &mut s.orchestration.runs {
        if run.id.starts_with("o_") || run.coder_asid != asid {
            continue;
        }
        if let MaoPhase::Coding { .. } = run.phase {
            match status {
                AgentSessionStatus::Idle if !run.pending_review_diff => {
                    run.pending_review_diff = true;
                    run.updated_ms = now;
                    if let Some(step) = run
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|st| matches!(st.kind, MaoStepKind::Coding | MaoStepKind::Rework))
                    {
                        step.status = "completed";
                    }
                    prepare_cmd = Some(Command::MaoPrepareReview {
                        run_id: run.id.clone(),
                        coder_asid: run.coder_asid.clone(),
                        cwd: run.cwd.clone(),
                        goal: run.goal.clone(),
                        base_commit: run.base_commit.clone(),
                        base_commits: run.base_commits.clone(),
                    });
                }
                AgentSessionStatus::Failed => {
                    run.pending_review_diff = false;
                    run.phase = MaoPhase::Failed {
                        error: tr(lang, "Coder session failed."),
                    };
                    run.updated_ms = now;
                    if let Some(step) = run.steps.last_mut() {
                        if step.status == "running" {
                            step.status = "failed";
                        }
                    }
                }
                AgentSessionStatus::Interrupted => {
                    run.pending_review_diff = false;
                    run.phase = MaoPhase::Cancelled;
                    run.updated_ms = now;
                    if let Some(step) = run.steps.last_mut() {
                        if step.status == "running" {
                            step.status = "cancelled";
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(cmd) = prepare_cmd {
        s.send(cmd);
    }

    // Check Reviewer state transitions.
    #[derive(Clone)]
    enum ReviewerOutcome {
        NeedSnapshot(String),
        Approved {
            reviewer_name: String,
            round: u8,
        },
        Rework {
            coder_asid: String,
            prompt: String,
            echo: String,
            round: u8,
            reviewer_name: String,
        },
        MaxRoundsReached {
            reviewer_name: String,
            round: u8,
        },
    }

    let mut outcomes: Vec<ReviewerOutcome> = Vec::new();
    for run in &mut s.orchestration.runs {
        if run.reviewer_asid.as_deref() != Some(asid) {
            continue;
        }
        let MaoPhase::Reviewing { round } = run.phase else {
            continue;
        };
        let reviewer_name = agents::name(&run.reviewer.agent, &s.agents);
        match status {
            AgentSessionStatus::Idle => {
                let latest = latest_assistant_entry(&s.timelines, asid);
                let fresh = latest
                    .as_ref()
                    .is_some_and(|(msg_id, _)| run.pre_review_msg_id.as_ref() != Some(msg_id));
                if !fresh {
                    run.snapshot_retries = run.snapshot_retries.saturating_add(1);
                    if run.snapshot_retries == 1 {
                        outcomes.push(ReviewerOutcome::NeedSnapshot(asid.to_string()));
                    } else {
                        let fallback = if run.review_summary.is_empty() {
                            tr(lang, "Waiting for approval")
                        } else {
                            run.review_summary.clone()
                        };
                        run.phase = MaoPhase::ChangesRequested {
                            round,
                            feedback: fallback.clone(),
                        };
                        run.updated_ms = now;
                        if let Some(step) = run
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|st| st.kind == MaoStepKind::Review && st.round == round)
                        {
                            step.status = "warning";
                            step.detail = concise_excerpt(&fallback, 220);
                        }
                        outcomes.push(ReviewerOutcome::MaxRoundsReached {
                            reviewer_name,
                            round,
                        });
                    }
                    continue;
                }
                run.snapshot_retries = 0;
                let (_, reply) = latest.unwrap();
                run.findings = parse_review_findings(&reply);
                run.review_summary = clean_review_summary(&reply, 600);
                match parse_review_verdict(&reply) {
                    ReviewVerdict::Approved { summary } => {
                        run.phase = MaoPhase::Approved {
                            round,
                            summary: summary.clone(),
                        };
                        run.updated_ms = now;
                        if let Some(step) = run
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|st| st.kind == MaoStepKind::Review && st.round == round)
                        {
                            step.status = "completed";
                            step.detail = clean_review_summary(&reply, 240);
                        }
                        run.steps.push(MaoStep {
                            kind: MaoStepKind::Verdict,
                            round,
                            title: format!("{} #{round}", tr_ref(lang, "Review approved")),
                            detail: if summary.is_empty() {
                                tr(lang, "Reviewer approved the changes.")
                            } else {
                                summary
                            },
                            status: "completed",
                            asid: Some(asid.to_string()),
                            time_ms: now,
                        });
                        outcomes.push(ReviewerOutcome::Approved {
                            reviewer_name,
                            round,
                        });
                    }
                    ReviewVerdict::ChangesRequested { feedback } => {
                        if let Some(step) = run
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|st| st.kind == MaoStepKind::Review && st.round == round)
                        {
                            step.status = "warning";
                            step.detail = concise_excerpt(&feedback, 240);
                        }
                        if round < run.max_rounds {
                            let next_round = round + 1;
                            run.round = next_round;
                            run.phase = MaoPhase::Coding { round: next_round };
                            run.updated_ms = now;
                            run.steps.push(MaoStep {
                                kind: MaoStepKind::Rework,
                                round: next_round,
                                title: format!(
                                    "{} #{next_round} · {}",
                                    tr_ref(lang, "Rework"),
                                    agents::name(&run.coder.agent, &s.agents)
                                ),
                                detail: concise_excerpt(&feedback, 220),
                                status: "running",
                                asid: Some(run.coder_asid.clone()),
                                time_ms: now,
                            });
                            let prompt = build_rework_prompt(
                                &run.goal,
                                next_round,
                                run.max_rounds,
                                &reviewer_name,
                                &feedback,
                                &run.findings,
                            );
                            let echo = format!(
                                "[Shepherd · Review Round {round} Feedback from {reviewer_name}]\n\n{}{}",
                                concise_excerpt(&feedback, 600),
                                format_findings_block(&run.findings)
                            );
                            outcomes.push(ReviewerOutcome::Rework {
                                coder_asid: run.coder_asid.clone(),
                                prompt,
                                echo,
                                round: next_round,
                                reviewer_name,
                            });
                        } else {
                            run.phase = MaoPhase::ChangesRequested {
                                round,
                                feedback: feedback.clone(),
                            };
                            run.updated_ms = now;
                            run.steps.push(MaoStep {
                                kind: MaoStepKind::Verdict,
                                round,
                                title: format!(
                                    "{} ({}/{})",
                                    tr_ref(lang, "Changes requested"),
                                    round,
                                    run.max_rounds
                                ),
                                detail: concise_excerpt(&feedback, 240),
                                status: "warning",
                                asid: Some(asid.to_string()),
                                time_ms: now,
                            });
                            outcomes.push(ReviewerOutcome::MaxRoundsReached {
                                reviewer_name,
                                round,
                            });
                        }
                    }
                }
            }
            AgentSessionStatus::Failed => {
                if let Some(step) = run.steps.last_mut() {
                    if step.status == "running" {
                        step.status = if run.files.is_empty() {
                            "failed"
                        } else {
                            "warning"
                        };
                    }
                }
                if !run.files.is_empty() {
                    run.phase = MaoPhase::ChangesRequested {
                        round,
                        feedback: tr(lang, "Reviewer session failed."),
                    };
                    outcomes.push(ReviewerOutcome::MaxRoundsReached {
                        reviewer_name,
                        round,
                    });
                } else {
                    run.phase = MaoPhase::Failed {
                        error: tr(lang, "Reviewer session failed."),
                    };
                }
                run.updated_ms = now;
            }
            AgentSessionStatus::Interrupted => {
                run.phase = MaoPhase::Cancelled;
                run.updated_ms = now;
                if let Some(step) = run.steps.last_mut() {
                    if step.status == "running" {
                        step.status = "cancelled";
                    }
                }
            }
            _ => {}
        }
    }

    for outcome in outcomes {
        match outcome {
            ReviewerOutcome::NeedSnapshot(rev_asid) => {
                s.send(Command::OpenTile(AgentSessionId(rev_asid)));
            }
            ReviewerOutcome::Approved {
                reviewer_name,
                round,
            } => {
                s.sync_watch();
                persist_runs(s);
                s.notify(
                    ToastLevel::Success,
                    tr(lang, "Shepherd review approved"),
                    Some(format!("{reviewer_name} · #{round}")),
                );
            }
            ReviewerOutcome::Rework {
                coder_asid,
                prompt,
                echo,
                round,
                reviewer_name,
            } => {
                let token = s.next_token;
                s.next_token += 1;
                s.echo_sent(&coder_asid, token, echo, &[], None);
                let switching_from_reviewer = s
                    .orchestration
                    .runs
                    .iter()
                    .find(|r| r.coder_asid == coder_asid)
                    .and_then(|r| r.reviewer_asid.clone())
                    .filter(|rev| s.selected.as_deref() == Some(rev.as_str()));
                s.send(Command::Compose(ComposeCommand::Submit {
                    token,
                    target: Target::Session(AgentSessionId(coder_asid.clone())),
                    deliver: Deliver::Prompt(prompt),
                    attachments: Vec::new(),
                    computer_ids: Vec::new(),
                    delivery: None,
                    auto_approve: true,
                }));
                if let Some(rev_id) = switching_from_reviewer {
                    s.open_session(&coder_asid);
                    if rev_id != coder_asid {
                        s.open_detail(&coder_asid, &rev_id);
                    }
                }
                s.notify(
                    ToastLevel::Info,
                    tr(lang, "Shepherd rework dispatched"),
                    Some(format!("{reviewer_name} → #{round}")),
                );
            }
            ReviewerOutcome::MaxRoundsReached {
                reviewer_name,
                round,
            } => {
                s.sync_watch();
                persist_runs(s);
                s.notify(
                    ToastLevel::Warning,
                    tr(lang, "Shepherd review requested changes"),
                    Some(format!("{reviewer_name} · #{round}")),
                );
            }
        }
    }
    if s.orchestration.is_tracked(asid) {
        persist_runs(s);
    }
}

pub fn on_review_ready(
    s: &mut UiState,
    run_id: &str,
    mut diff_summary: String,
    files: Vec<(String, usize, usize)>,
) {
    let lang = s.cfg.general.language;
    let now = now_ms();
    let Some(idx) = s.orchestration.runs.iter().position(|r| r.id == run_id) else {
        return;
    };
    let (coder_id_lookup, run_cwd_lookup) = {
        let run = &s.orchestration.runs[idx];
        (run.coder_asid.clone(), run.cwd.clone())
    };
    let mut merged: Vec<muqun_gateway::orchestration::ChangedFile> = Vec::new();
    let incoming_files = files
        .into_iter()
        .map(
            |(path, additions, deletions)| muqun_gateway::orchestration::ChangedFile {
                path,
                additions,
                deletions,
            },
        )
        .collect();
    muqun_gateway::orchestration::merge_changed_files(&run_cwd_lookup, &mut merged, incoming_files);
    if let Some(tl) = s.timelines.get(&coder_id_lookup) {
        let turn_start = tl
            .items
            .iter()
            .rposition(|item| item.role == TimelineRole::User)
            .map_or(0, |idx| idx + 1);
        let (tl_files, tl_evidence) = muqun_gateway::orchestration::extract_timeline_evidence(
            tl.items[turn_start..].iter().map(|i| &i.part),
        );
        muqun_gateway::orchestration::merge_changed_files(&run_cwd_lookup, &mut merged, tl_files);
        if !tl_evidence.trim().is_empty()
            && (diff_summary.trim().is_empty()
                || tl_evidence.contains("tasks.")
                || tl_evidence.contains("exec.")
                || tl_evidence.contains("muqun"))
        {
            if !diff_summary.trim().is_empty() {
                diff_summary.push_str("\n\n");
            }
            diff_summary.push_str(tl_evidence.trim());
        }
    }
    let files: Vec<(String, usize, usize)> = merged
        .into_iter()
        .map(|f| (f.path, f.additions, f.deletions))
        .collect();
    let (
        coder_asid,
        existing_rev,
        goal,
        round,
        max_rounds,
        reviewer,
        cwd,
        skip_review,
        stagnant_rework,
        prev_review_summary,
        prev_findings,
    ) = {
        let run = &mut s.orchestration.runs[idx];
        run.pending_review_diff = false;
        let round = match run.phase {
            MaoPhase::Coding { round } => round,
            _ => return,
        };
        let empty_diff = files.is_empty() && diff_summary.trim().is_empty() && run.files.is_empty();
        let fp = (!empty_diff).then(|| diff_fingerprint(&files, &diff_summary));
        let stagnant_rework = round > 1
            && fp
                .as_ref()
                .is_some_and(|cur| run.last_diff_fingerprint.as_deref() == Some(cur.as_str()));
        if !stagnant_rework {
            if let Some(f) = fp {
                run.last_diff_fingerprint = Some(f);
            }
        }
        if !files.is_empty() {
            run.files = files
                .into_iter()
                .map(|(path, additions, deletions)| MaoDeliverableFile {
                    path,
                    additions,
                    deletions,
                })
                .collect();
        }
        run.updated_ms = now;
        (
            run.coder_asid.clone(),
            run.reviewer_asid.clone(),
            run.goal.clone(),
            round,
            run.max_rounds,
            run.reviewer.clone(),
            run.cwd.clone(),
            empty_diff,
            stagnant_rework,
            run.review_summary.clone(),
            run.findings.clone(),
        )
    };

    let recorded_coder_reply = latest_assistant_entry(&s.timelines, &coder_asid)
        .map(|(_, text)| concise_excerpt(&text, 4000));

    if skip_review {
        let msg = tr(lang, "No code changes detected; skipped code review.");
        let run = &mut s.orchestration.runs[idx];
        if let Some(reply) = recorded_coder_reply {
            run.coder_summary = concise_excerpt(&reply, 4000);
        }
        run.phase = MaoPhase::Approved {
            round,
            summary: msg.clone(),
        };
        run.review_summary = msg.clone();
        run.findings.clear();
        run.snapshot_retries = 0;
        run.steps.push(MaoStep {
            kind: MaoStepKind::Verdict,
            round,
            title: tr(lang, "Skipped review (no code changes)"),
            detail: msg,
            status: "completed",
            asid: Some(coder_asid),
            time_ms: now,
        });
        s.sync_watch();
        persist_runs(s);
        s.notify(
            ToastLevel::Success,
            tr(lang, "Shepherd review approved"),
            Some(tr(lang, "Skipped review (no code changes)")),
        );
        return;
    }

    if stagnant_rework {
        let reviewer_name = agents::name(&reviewer.agent, &s.agents);
        let feedback = if prev_review_summary.is_empty() {
            "Rework produced identical workspace diff; awaiting user decision.".into()
        } else {
            prev_review_summary
        };
        let run = &mut s.orchestration.runs[idx];
        if let Some(reply) = recorded_coder_reply {
            run.coder_summary = concise_excerpt(&reply, 4000);
        }
        run.phase = MaoPhase::ChangesRequested {
            round,
            feedback: feedback.clone(),
        };
        run.snapshot_retries = 0;
        run.steps.push(MaoStep {
            kind: MaoStepKind::Verdict,
            round,
            title: format!(
                "{} ({round}/{max_rounds})",
                tr_ref(lang, "Changes requested")
            ),
            detail: concise_excerpt(&feedback, 220),
            status: "warning",
            asid: Some(coder_asid),
            time_ms: now,
        });
        s.sync_watch();
        persist_runs(s);
        s.notify(
            ToastLevel::Warning,
            tr(lang, "Shepherd review requested changes"),
            Some(format!("{reviewer_name} · #{round}")),
        );
        return;
    }

    let coder_summary = recorded_coder_reply
        .as_deref()
        .unwrap_or("(No text response recorded yet.)")
        .to_string();
    let prompt = build_review_prompt(
        &goal,
        round,
        max_rounds,
        &coder_summary,
        &diff_summary,
        &prev_findings,
    );
    let pre_msg_id = existing_rev
        .as_deref()
        .and_then(|asid| latest_assistant_entry(&s.timelines, asid).map(|(id, _)| id));
    let reviewer_name = agents::name(&reviewer.agent, &s.agents);
    let token = s.next_token;
    s.next_token += 1;

    {
        let run = &mut s.orchestration.runs[idx];
        run.phase = MaoPhase::Reviewing { round };
        run.snapshot_retries = 0;
        if let Some(reply) = recorded_coder_reply {
            run.coder_summary = concise_excerpt(&reply, 4000);
        }
        run.pre_review_msg_id = pre_msg_id;
        run.steps.push(MaoStep {
            kind: MaoStepKind::Review,
            round,
            title: format!("{} #{round} · {reviewer_name}", tr_ref(lang, "Code review")),
            detail: if diff_summary.trim().is_empty() {
                tr(lang, "Reviewing implementation and changes…")
            } else {
                concise_excerpt(&diff_summary, 220)
            },
            status: "running",
            asid: existing_rev.clone(),
            time_ms: now,
        });
        if existing_rev.is_none() {
            run.pending_reviewer_token = Some(token);
        }
    }

    if let Some(rev_asid) = existing_rev {
        s.echo_sent(
            &rev_asid,
            token,
            format!("[Shepherd · Code Review Round {round}/{max_rounds}]\n\n{diff_summary}"),
            &[],
            None,
        );
        s.send(Command::Compose(ComposeCommand::Submit {
            token,
            target: Target::Session(AgentSessionId(rev_asid.clone())),
            deliver: Deliver::Prompt(prompt),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: true,
        }));
        if s.mode == Mode::Session && !coder_asid.starts_with("new-") && coder_asid != rev_asid {
            s.open_detail(&coder_asid, &rev_asid);
        }
    } else {
        s.send(Command::Compose(ComposeCommand::Submit {
            token,
            target: Target::New {
                agent: reviewer.agent,
                cwd: PathBuf::from(cwd),
                model: reviewer.model,
                mode: None,
                worktree: false,
            },
            deliver: Deliver::Prompt(prompt),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: true,
        }));
    }
    s.sync_watch();
    persist_runs(s);
}

fn build_review_prompt(
    goal: &str,
    round: u8,
    max_rounds: u8,
    coder_summary: &str,
    diff_summary: &str,
    prev_findings: &[MaoFinding],
) -> String {
    let diff_block = if diff_summary.trim().is_empty() {
        "(No local git diff returned cleanly; check remote/MCP task evidence, session tool logs, or workspace files before concluding.)"
    } else {
        diff_summary.trim()
    };
    let delta_section = if round > 1 && !prev_findings.is_empty() {
        let items = prev_findings
            .iter()
            .take(8)
            .map(|f| {
                format!(
                    "- [{}] {}: {}",
                    f.severity.to_ascii_uppercase(),
                    f.location,
                    f.message
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("Previous round issues to verify first (delta focus):\n{items}\n\n")
    } else {
        String::new()
    };
    format!(
        "You are the designated **Read-Only Code Reviewer** in an automated Coder ⇄ Reviewer pipeline (Review Round {round}/{max_rounds}).\n\n\
         STRICT RULES:\n\
         - Read-only verifier: NEVER edit, create, delete, or commit source files in the workspace. Only read files/diffs/task outputs and run read-only verification checks or tests.\n\
         - Tasks in Muqun may modify single/multiple local git repos, external filesystem paths, OR remote linked computers via Muqun MCP (`tasks.delegate`, `exec.run`). NEVER assume no work happened just because local `git diff` is empty when MCP/remote execution evidence or tool logs show real changes or test results.\n\
         - NEVER ask interactive questions or wait for user confirmation; make a decisive verdict from the evidence and read-only checks.\n\
         - Check for correctness bugs, edge cases, regressions, security issues, missing tests, and violations of project rules.\n\n\
         User task goal:\n{goal}\n\n\
         {delta_section}\
         Coder summary:\n{coder_summary}\n\n\
         Changed files / Execution evidence:\n{diff_block}\n\n\
         Output format:\n\
         - Provide a concise review summary first.\n\
         - For each concrete issue found, include one line formatted exactly as:\n\
           `MAO_ISSUE: [HIGH|MEDIUM|LOW] path:line | clear issue description and expected fix`\n\
         - Your final line MUST start with exactly one of:\n\
           - `MAO_VERDICT: APPROVED` — if the implementation is clean and ready.\n\
           - `MAO_VERDICT: CHANGES_REQUESTED` — if high/medium issues must be fixed."
    )
}

fn format_findings_block(findings: &[MaoFinding]) -> String {
    if findings.is_empty() {
        return String::new();
    }
    let items = findings
        .iter()
        .take(16)
        .map(|f| {
            format!(
                "- [{}] {} | {}",
                f.severity.to_ascii_uppercase(),
                f.location,
                f.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("\n\nStructured findings to fix:\n{items}")
}

fn build_rework_prompt(
    goal: &str,
    round: u8,
    max_rounds: u8,
    reviewer_name: &str,
    feedback: &str,
    findings: &[MaoFinding],
) -> String {
    let issues_block = format_findings_block(findings);
    format!(
        "[Shepherd Automated Rework · Round {round}/{max_rounds}]\n\n\
         Code Reviewer ({reviewer_name}) requested the following changes for task:\n{goal}\n\n\
         Review feedback:\n{feedback}{issues_block}\n\n\
         Please address every issue raised above, re-run verification/tests to confirm they pass, and summarize the fixes."
    )
}

pub fn continue_rework(s: &mut UiState, run_id: &str) {
    let extra_note = if s
        .orchestration
        .rework_note_run
        .as_deref()
        .is_none_or(|id| id == run_id)
    {
        let trimmed = s.orchestration.rework_note.text.trim().to_string();
        if !trimmed.is_empty() {
            s.orchestration.rework_note = TextEdit::new("");
            s.orchestration.rework_note_run = None;
            Some(trimmed)
        } else {
            None
        }
    } else {
        None
    };

    if run_id.starts_with("o_") {
        let computer = s.current_computer().to_string();
        if !computer.is_empty() && computer != "all" {
            let run_ref = s.orchestration.runs.iter().find(|r| r.id == run_id);
            let feedback = extra_note.map(|note| {
                let prior = run_ref
                    .map(|r| r.review_summary.trim())
                    .filter(|summary| !summary.is_empty());
                match prior {
                    Some(prev) => format!("{prev}\n\nAdditional user guidance:\n{note}"),
                    None => note,
                }
            });
            let selected_findings = run_ref.and_then(|r| {
                if r.findings.is_empty() {
                    return None;
                }
                let excluded = s.orchestration.excluded_findings.get(run_id);
                let indices: Vec<usize> = (0..r.findings.len())
                    .filter(|i| excluded.is_none_or(|ex| !ex.contains(i)))
                    .collect();
                Some(indices)
            });
            let ticket = s.next_token;
            s.next_token += 1;
            s.send(Command::Orchestration {
                computer,
                ticket,
                request: crate::hub::OrchestrationRequest::Rework {
                    run: run_id.to_string(),
                    feedback,
                    selected_findings,
                },
            });
            s.notify(
                ToastLevel::Info,
                tr(s.cfg.general.language, "Shepherd rework dispatched"),
                None,
            );
        }
        return;
    }
    let lang = s.cfg.general.language;
    let now = now_ms();
    let Some((coder_asid, prompt, echo, next_round, reviewer_name)) = (|| {
        let excluded = s.orchestration.excluded_findings.get(run_id).cloned();
        let run = s.orchestration.runs.iter_mut().find(|r| r.id == run_id)?;
        let (round, base_feedback) = match &run.phase {
            MaoPhase::ChangesRequested { round, feedback } => (*round, feedback.clone()),
            MaoPhase::Failed { error } => (
                run.round,
                if !run.review_summary.trim().is_empty() {
                    run.review_summary.clone()
                } else {
                    error.clone()
                },
            ),
            _ => return None,
        };
        let feedback = match extra_note.as_deref() {
            Some(note) if !base_feedback.trim().is_empty() => {
                format!("{base_feedback}\n\nAdditional user guidance:\n{note}")
            }
            Some(note) => note.to_string(),
            None => base_feedback,
        };
        let chosen_findings: Vec<MaoFinding> = run
            .findings
            .iter()
            .enumerate()
            .filter(|(idx, _)| excluded.as_ref().is_none_or(|ex| !ex.contains(idx)))
            .map(|(_, f)| f.clone())
            .collect();
        let next_round = round.saturating_add(1);
        if next_round > run.max_rounds {
            run.max_rounds = next_round;
        }
        run.round = next_round;
        run.phase = MaoPhase::Coding { round: next_round };
        run.pending_review_diff = false;
        run.updated_ms = now;
        let coder_name = agents::name(&run.coder.agent, &s.agents);
        let reviewer_name = agents::name(&run.reviewer.agent, &s.agents);
        run.steps.push(MaoStep {
            kind: MaoStepKind::Rework,
            round: next_round,
            title: format!("{} #{next_round} · {coder_name}", tr_ref(lang, "Rework")),
            detail: concise_excerpt(&feedback, 220),
            status: "running",
            asid: Some(run.coder_asid.clone()),
            time_ms: now,
        });
        let prompt = build_rework_prompt(
            &run.goal,
            next_round,
            run.max_rounds,
            &reviewer_name,
            &feedback,
            &chosen_findings,
        );
        let echo = format!(
            "[Shepherd · Manual Rework Round {next_round}]\n\n{}{}",
            concise_excerpt(&feedback, 600),
            format_findings_block(&chosen_findings)
        );
        Some((
            run.coder_asid.clone(),
            prompt,
            echo,
            next_round,
            reviewer_name,
        ))
    })() else {
        return;
    };

    let token = s.next_token;
    s.next_token += 1;
    s.echo_sent(&coder_asid, token, echo, &[], None);
    s.send(Command::Compose(ComposeCommand::Submit {
        token,
        target: Target::Session(AgentSessionId(coder_asid)),
        deliver: Deliver::Prompt(prompt),
        attachments: Vec::new(),
        computer_ids: Vec::new(),
        delivery: None,
        auto_approve: true,
    }));
    s.notify(
        ToastLevel::Info,
        tr(lang, "Shepherd rework dispatched"),
        Some(format!("{reviewer_name} → #{next_round}")),
    );
    s.sync_watch();
    persist_runs(s);
}

pub fn ask_gateway_advisor(s: &mut UiState, run_id: &str, question: Option<String>) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    if let Some(run) = s.orchestration.runs.iter_mut().find(|r| r.id == run_id) {
        run.advisor_running = true;
        run.expanded = true;
    }
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::AskAdvisor {
            run: run_id.to_string(),
            question,
            agent: None,
        },
    });
    s.notify(
        ToastLevel::Info,
        tr(s.cfg.general.language, "Advisor consultation started"),
        None,
    );
    s.sync_watch();
}

fn toggle_finding_selected(s: &mut UiState, run_id: &str, index: usize) {
    let entry = s
        .orchestration
        .excluded_findings
        .entry(run_id.to_string())
        .or_default();
    if !entry.remove(&index) {
        entry.insert(index);
    }
}

fn select_high_findings_only(s: &mut UiState, run_id: &str) {
    let Some(run) = s.orchestration.runs.iter().find(|r| r.id == run_id) else {
        return;
    };
    let excluded: HashSet<usize> = run
        .findings
        .iter()
        .enumerate()
        .filter(|(_, f)| f.severity != "high")
        .map(|(idx, _)| idx)
        .collect();
    s.orchestration
        .excluded_findings
        .insert(run_id.to_string(), excluded);
}

fn select_all_findings(s: &mut UiState, run_id: &str) {
    s.orchestration.excluded_findings.remove(run_id);
}

fn toggle_finding_expanded(s: &mut UiState, run_id: &str, index: usize) {
    let entry = s
        .orchestration
        .expanded_findings
        .entry(run_id.to_string())
        .or_default();
    if !entry.remove(&index) {
        entry.insert(index);
    }
}

fn toggle_file_group(s: &mut UiState, run_id: &str, dir: &str) {
    let entry = s
        .orchestration
        .expanded_file_groups
        .entry(run_id.to_string())
        .or_default();
    if !entry.remove(dir) {
        entry.insert(dir.to_string());
    }
}

fn details_expanded(s: &UiState, run: &MaoRun) -> bool {
    s.orchestration
        .expanded_details
        .get(&run.id)
        .copied()
        .unwrap_or(false)
}

fn toggle_details_expanded(s: &mut UiState, run_id: &str, currently_open: bool) {
    s.orchestration
        .expanded_details
        .insert(run_id.to_string(), !currently_open);
}

fn toggle_turns_expanded(s: &mut UiState, group_key: &str) {
    if !s.orchestration.expanded_turns.remove(group_key) {
        s.orchestration.expanded_turns.insert(group_key.to_string());
    }
}

/// Whether this orchestration run operates on workspace/code artifacts vs.
/// general writing, analysis, or research deliverables.
fn is_code_task(run: &MaoRun) -> bool {
    !run.files.is_empty()
        || run.base_commit.is_some()
        || !run.base_commits.is_empty()
        || run
            .findings
            .iter()
            .any(|f| f.location.contains('/') || f.location.contains(':'))
}

fn is_reviewer_failure(run: &MaoRun, error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("reviewer")
        || lower.contains("review ")
        || (!run.files.is_empty() && !run.findings.is_empty())
        || run
            .steps
            .last()
            .is_some_and(|st| st.kind == MaoStepKind::Review && st.status == "failed")
}

/// Translate raw internal dispatch errors (such as missing terminal session
/// UUIDs) into plain, calm guidance while preserving the raw error inside the
/// collapsible technical trace.
fn humanize_failure_reason(run: &MaoRun, raw: &str, language: Language) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("no terminal session") || lower.contains("session not found") {
        if is_reviewer_failure(run, raw) {
            if !run.findings.is_empty() {
                return tr(
                    language,
                    "The review session disconnected before finishing. Earlier findings were preserved — you can fix selected issues or accept the current result.",
                );
            }
            return tr(
                language,
                "The review session disconnected before finishing. You can retry the review or accept the current result.",
            );
        }
        return tr(
            language,
            "The previous agent session is no longer available. Retry to continue seamlessly in a fresh session.",
        );
    }
    if lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("429")
        || lower.contains("exhausted")
    {
        return tr(
            language,
            "The selected agent reached its usage limit. Add backup agents to your pool or retry with another model.",
        );
    }
    if lower.contains("reviewer dispatch failed") {
        return tr(
            language,
            "Could not start the independent review pass. Check that your reviewer agent is connected, or accept the current result.",
        );
    }
    clean_one_line(raw)
}

pub fn mark_approved(s: &mut UiState, run_id: &str) {
    if run_id.starts_with("o_") {
        let computer = s.current_computer().to_string();
        if !computer.is_empty() && computer != "all" {
            let ticket = s.next_token;
            s.next_token += 1;
            s.send(Command::Orchestration {
                computer,
                ticket,
                request: crate::hub::OrchestrationRequest::Approve(run_id.to_string()),
            });
        }
    }
    let lang = s.cfg.general.language;
    let now = now_ms();
    if let Some(run) = s.orchestration.runs.iter_mut().find(|r| r.id == run_id) {
        let round = run.round;
        run.phase = MaoPhase::Approved {
            round,
            summary: tr(lang, "Accepted manually."),
        };
        run.pending_review_diff = false;
        run.updated_ms = now;
        run.steps.push(MaoStep {
            kind: MaoStepKind::Verdict,
            round,
            title: tr(lang, "Accepted"),
            detail: tr(lang, "Marked approved manually."),
            status: "completed",
            asid: None,
            time_ms: now,
        });
        s.sync_watch();
        persist_runs(s);
    }
}

pub fn cancel_run(s: &mut UiState, run_id: &str) {
    if run_id.starts_with("o_") {
        let computer = s.current_computer().to_string();
        if !computer.is_empty() && computer != "all" {
            let ticket = s.next_token;
            s.next_token += 1;
            s.send(Command::Orchestration {
                computer,
                ticket,
                request: crate::hub::OrchestrationRequest::Cancel(run_id.to_string()),
            });
        }
    }
    let lang = s.cfg.general.language;
    let now = now_ms();
    let Some((coder, reviewer)) = (|| {
        let run = s.orchestration.runs.iter_mut().find(|r| r.id == run_id)?;
        run.phase = MaoPhase::Cancelled;
        run.pending_review_diff = false;
        run.updated_ms = now;
        for step in &mut run.steps {
            if step.status == "running" {
                step.status = "cancelled";
            }
        }
        run.steps.push(MaoStep {
            kind: MaoStepKind::System,
            round: run.round,
            title: tr(lang, "Stopped"),
            detail: tr(lang, "Orchestration stopped by user."),
            status: "cancelled",
            asid: None,
            time_ms: now,
        });
        Some((run.coder_asid.clone(), run.reviewer_asid.clone()))
    })() else {
        return;
    };

    if !coder.is_empty() && !coder.starts_with("new-") {
        s.send(Command::Interrupt(AgentSessionId(coder)));
    }
    if let Some(rev) = reviewer {
        if !rev.is_empty() && !rev.starts_with("new-") {
            s.send(Command::Interrupt(AgentSessionId(rev)));
        }
    }
    s.sync_watch();
    persist_runs(s);
}

// ---- Composer Bar -------------------------------------------------------------------------

pub fn composer_bar(s: &UiState, k: &Kit, layer: &mut Vec<El>, slot: Slot) -> El {
    let language = s.cfg.general.language;
    let enabled = is_slot_enabled(s, slot);
    let coder_id = active_coder_agent(s, slot);
    let asid = slot_asid(s, slot);
    let reviewer = effective_reviewer_for(s, &coder_id, asid);
    let max_rounds = effective_max_rounds(s, asid);

    let icon_color = if enabled {
        k.c.bg_accent
    } else {
        k.c.icon_muted
    };
    let text_accent = k.c.text_accent;
    let toggle = Button::new(tr_ref(language, "Shepherd"))
        .label_with(move |font, ink| {
            let tint = if enabled { text_accent } else { ink };
            row()
                .gap(5.0)
                .center_y()
                .child(icon(&glyphs::WORKFLOW, 13.0).color(icon_color))
                .child(text(tr_ref(language, "Shepherd")).font(font).color(tint))
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(tr(
            language,
            "Enable Coder ⇄ Reviewer intelligent orchestration",
        ))
        .on_press(move |s: &mut UiState| toggle_enabled(s, slot))
        .build(k)
        .key(match slot {
            Slot::Start => "mao-toggle-start",
            Slot::Session => "mao-toggle-session",
        })
        .h(28.0)
        .px(10.0)
        .py(0.0)
        .radius(k.radius.lg)
        .border(0.0, k.c.bg_accent.alpha(0.0));
    let toggle = if enabled {
        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        toggle.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        )
    } else {
        toggle.fill(k.c.layer_02.alpha(0.65))
    };

    let mut bar = row()
        .key(match slot {
            Slot::Start => "mao-bar-start",
            Slot::Session => "mao-bar-session",
        })
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(toggle);

    let has_session_run = slot == Slot::Session
        && asid.is_some_and(|id| s.orchestration.run_for_session(id).is_some());
    if (enabled || has_session_run) && effective_auto_review(s, asid) {
        let anchor = match slot {
            Slot::Start => MaoMenuAnchor::StartComposer,
            Slot::Session => MaoMenuAnchor::SessionComposer,
        };
        let reviewer_menu = reviewer_config_menu(
            s,
            k,
            layer,
            anchor,
            &coder_id,
            &reviewer,
            max_rounds,
            Placement::TopStart,
        );
        bar = bar.child(reviewer_menu);
    }

    if slot == Slot::Session {
        if let Some(id) = asid.filter(|id| !id.is_empty() && !id.starts_with("new-")) {
            let active_review = s
                .orchestration
                .run_for_session(id)
                .filter(|r| matches!(r.phase, MaoPhase::Reviewing { .. }))
                .map(|r| r.id.clone());
            let audit_target = id.to_string();
            let rev_short = s.agent_name(&reviewer.agent);
            let audit_label = if active_review.is_some() {
                tr(language, "Auditing…")
            } else {
                tr(language, "Audit")
            };
            let audit_btn = Button::new(audit_label)
                .variant(if active_review.is_some() {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .help(format!(
                    "{} ({rev_short})",
                    tr_ref(language, "Audit changes with configured Reviewer")
                ))
                .on_press(move |s: &mut UiState| {
                    if let Some(ref run_id) = active_review {
                        open_run_inspector(s, run_id);
                    } else {
                        audit_session(s, &audit_target, None);
                    }
                })
                .build(k)
                .key("mao-audit-session")
                .h(28.0)
                .px(10.0)
                .py(0.0)
                .radius(k.radius.lg)
                .fill(k.c.layer_02.alpha(0.65));
            bar = bar.child(audit_btn);
        }
    }

    bar
}

fn reviewer_summary_label(
    s: &UiState,
    reviewer: &MaoRole,
    max_rounds: u8,
    language: Language,
) -> String {
    let agent_name = s.agent_name(&reviewer.agent);
    let (model, display) = resolved_reviewer_model(s, reviewer);
    let machine_suffix = reviewer.machine.as_deref().map(|m| {
        let label = s
            .peers
            .iter()
            .find(|p| p.server_id == m || p.name == m)
            .map(|p| p.name.as_str())
            .unwrap_or(m);
        format!(" @ {label}")
    });
    let mut parts = vec![format!(
        "{}: {agent_name}{}",
        tr_ref(language, "Reviewer"),
        machine_suffix.as_deref().unwrap_or("")
    )];
    if let Some(m) = &model {
        parts.push(format_model_name(m, "Default", display));
        if let Some(v) = m.variant.as_deref() {
            parts.push(readable_catalog_id(v));
        }
    }
    parts.push(format!("{max_rounds}R"));
    parts.join(" · ")
}

#[allow(clippy::too_many_arguments)]
fn reviewer_config_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    anchor: MaoMenuAnchor,
    coder_id: &str,
    reviewer: &MaoRole,
    max_rounds: u8,
    placement: Placement,
) -> El {
    let slot = anchor.slot();
    let language = s.cfg.general.language;
    let open = s.menu == Some(OpenMenu::MaoReviewer(anchor));
    let model_picker_open = s.menu == Some(OpenMenu::MaoReviewerModel(anchor));
    let section = s.orchestration.menu_section.unwrap_or(MenuSection::Rounds);
    let summary = reviewer_summary_label(s, reviewer, max_rounds, language);
    let rev_agent_id = reviewer.agent.clone();
    let dark = s.dark;
    let arrow = super::art::directional_arrow(
        s,
        k,
        11.0,
        if open || model_picker_open {
            -std::f32::consts::FRAC_PI_2
        } else {
            std::f32::consts::FRAC_PI_2
        },
        k.c.icon_muted,
    );

    let trigger = Button::new(summary.clone())
        .label_with(move |font, ink| {
            row()
                .gap(6.0)
                .center_y()
                .child(agents::mark(&rev_agent_id, 13.0, dark))
                .child(text(summary).font(font).color(ink).truncate())
                .child(arrow)
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .expanded(open || model_picker_open)
        .on_press(move |s: &mut UiState| {
            if open || model_picker_open {
                s.menu = None;
            } else {
                let coder = active_coder_agent(s, slot);
                let asid = slot_asid(s, slot).map(str::to_string);
                let role = effective_reviewer_for(s, &coder, asid.as_deref());
                ensure_reviewer_catalog(s, &role.agent);
                s.orchestration.menu_section = Some(MenuSection::Rounds);
                s.menu = Some(OpenMenu::MaoReviewer(anchor));
            }
        })
        .build(k)
        .key(anchor.pill_key())
        .h(28.0)
        .px(10.0)
        .py(0.0)
        .radius(k.radius.lg)
        .border(0.0, k.c.bg_accent.alpha(0.0));
    let trigger = if open || model_picker_open {
        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        trigger.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        )
    } else {
        trigger.fill(k.c.layer_02.alpha(0.65))
    };

    let (resolved_model, model_display) = resolved_reviewer_model(s, reviewer);
    if model_picker_open {
        let agent_choices: Vec<(String, String)> = usable_agents(s)
            .into_iter()
            .map(|a| {
                let name = s.agent_name(&a.id);
                (a.id, name)
            })
            .collect();
        let rev_agent_name = s.agent_name(&reviewer.agent);
        let disc_models = s
            .agents
            .iter()
            .find(|a| a.id == reviewer.agent)
            .map(|a| a.models.as_slice())
            .unwrap_or(&[]);
        let catalog = catalog_for_agent(s, &reviewer.agent).map(|arc| arc.as_ref());
        let preferred_side = match placement {
            Placement::TopStart | Placement::TopEnd => rune::Side::Top,
            _ => rune::Side::Bottom,
        };
        let picker_key = format!("{}-model-picker", anchor.menu_key());
        return super::model_picker::role_popup(
            s,
            k,
            layer,
            super::model_picker::RolePickerSpec {
                key: &picker_key,
                title: tr_ref(language, "Select model"),
                trigger,
                open: true,
                preferred_side,
                agent_id: &reviewer.agent,
                agent_name: &rev_agent_name,
                agents: &agent_choices,
                catalog,
                discovery_models: disc_models,
                current: resolved_model.as_ref(),
                allow_agent_default: true,
                agent_default_selected: reviewer.model.is_none() && resolved_model.is_none(),
                toggle_active_variant: true,
            },
            move |s, aid| {
                set_reviewer_agent(s, anchor, aid);
                s.menu = Some(OpenMenu::MaoReviewerModel(anchor));
            },
            move |s| set_reviewer_default_model(s, anchor),
            move |s, p, m| set_reviewer_model_with_variant(s, anchor, p, m, None),
            move |s, p, m, v| set_reviewer_model_with_variant(s, anchor, p, m, Some(v)),
        );
    }

    let mut menu = Menu::new(anchor.menu_key())
        .placement(placement)
        .trigger(trigger)
        .open(open)
        .min_width(280.0)
        .on_close(|s: &mut UiState| s.menu = None);

    let coder_name = s.agent_name(coder_id);
    let rev_name = s.agent_name(&reviewer.agent);
    let current_asid = slot_asid(s, slot);
    let is_session_custom = has_session_config_override(s, current_asid);
    let scope_note = match slot {
        Slot::Session if is_session_custom => tr_ref(language, "Session custom"),
        Slot::Session => tr_ref(language, "Global default"),
        Slot::Start => tr_ref(language, "Global default"),
    };
    menu = menu.group_label(format!("{coder_name} ⇄ {rev_name} · {scope_note}"));

    let current_model_name = resolved_model
        .as_ref()
        .map(|m| {
            let base = format_model_name(m, "Default", model_display);
            match m.variant.as_deref().map(readable_catalog_id) {
                Some(eff) => format!("{rev_name} · {base} · {eff}"),
                None => format!("{rev_name} · {base}"),
            }
        })
        .unwrap_or_else(|| format!("{rev_name} · {}", tr_ref(language, "Default")));
    menu = menu.item(
        MenuItem::new(tr_ref(language, "Select model"))
            .badge(current_model_name)
            .on_select(move |s: &mut UiState| {
                let coder = active_coder_agent(s, slot);
                let asid = slot_asid(s, slot).map(str::to_string);
                let role = effective_reviewer_for(s, &coder, asid.as_deref());
                open_shepherd_model_picker(s, OpenMenu::MaoReviewerModel(anchor), &role.agent);
            }),
    );

    // 4. Reviewer target computer (when fleet peers are linked)
    if s.peers.len() > 1 {
        let current_machine_label = reviewer
            .machine
            .as_deref()
            .map(|m| {
                s.peers
                    .iter()
                    .find(|p| p.server_id == m || p.name == m)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| m.to_string())
            })
            .unwrap_or_else(|| tr(language, "This computer"));
        let mut machine_entries = vec![MenuEntry::item(
            MenuItem::new(tr_ref(language, "This computer"))
                .checked(reviewer.machine.is_none())
                .on_select(move |s: &mut UiState| set_reviewer_machine(s, anchor, None)),
        )];
        for peer in &s.peers {
            if peer.current {
                continue;
            }
            let target_id = peer.name.clone();
            let is_on = reviewer
                .machine
                .as_deref()
                .is_some_and(|m| m == peer.name || m == peer.server_id);
            let badge = if peer.reachable {
                tr_ref(language, "Online")
            } else {
                tr_ref(language, "Offline")
            };
            machine_entries.push(MenuEntry::item(
                MenuItem::new(peer.name.clone())
                    .badge(badge)
                    .checked(is_on)
                    .disabled(!peer.reachable)
                    .on_select(move |s: &mut UiState| {
                        set_reviewer_machine(s, anchor, Some(target_id.clone()));
                    }),
            ));
        }
        menu = menu.item(
            MenuItem::new(tr_ref(language, "Computer"))
                .badge(current_machine_label)
                .submenu(machine_entries, section == MenuSection::Machine)
                .on_select(move |s: &mut UiState| {
                    s.orchestration.menu_section = Some(MenuSection::Machine);
                    s.menu = Some(OpenMenu::MaoReviewer(anchor));
                }),
        );
    }

    // 5. Max review rounds
    let round_entries: Vec<MenuEntry> = [1_u8, 2, 3, 5]
        .into_iter()
        .map(|n| {
            MenuEntry::item(
                MenuItem::new(format!("{n}"))
                    .description(tr(language, "Max Coder ⇄ Reviewer rounds"))
                    .checked(max_rounds == n)
                    .on_select(move |s: &mut UiState| set_max_rounds(s, anchor, n)),
            )
        })
        .collect();
    menu = menu.item(
        MenuItem::new(tr_ref(language, "Max review rounds"))
            .badge(format!("{max_rounds}"))
            .submenu(round_entries, section == MenuSection::Rounds)
            .on_select(move |s: &mut UiState| {
                s.orchestration.menu_section = Some(MenuSection::Rounds);
                s.menu = Some(OpenMenu::MaoReviewer(anchor));
            }),
    );

    let effective_failover = effective_auto_failover(s, current_asid);
    let effective_review = effective_auto_review(s, current_asid);
    menu = menu.separator();
    if slot == Slot::Session {
        if let Some(id) = current_asid.filter(|id| !id.is_empty() && !id.starts_with("new-")) {
            let audit_id = id.to_string();
            menu = menu.item(
                MenuItem::new(tr_ref(language, "Audit changes now")).on_select(
                    move |s: &mut UiState| {
                        s.menu = None;
                        audit_session(s, &audit_id, None);
                    },
                ),
            );
        }
    }
    menu = menu
        .item(
            MenuItem::new(tr_ref(language, "Auto code review"))
                .checked(effective_review)
                .on_select(move |s: &mut UiState| toggle_auto_review(s, anchor)),
        )
        .item(
            MenuItem::new(tr_ref(language, "Auto-failover on quota limit"))
                .checked(effective_failover)
                .on_select(move |s: &mut UiState| toggle_auto_failover(s, anchor)),
        )
        .item(
            MenuItem::new(tr_ref(language, "Agent & model pool"))
                .badge(if s.cfg.ui.mao.agent_pool.is_empty() {
                    tr(language, "Not configured")
                } else {
                    format!("{}", s.cfg.ui.mao.agent_pool.len())
                })
                .on_select(|s: &mut UiState| {
                    s.menu = None;
                    s.settings_tab = super::SettingsTab::Agents;
                    s.go(Mode::Settings);
                }),
        );
    if slot == Slot::Session && is_session_custom {
        menu = menu.item(
            MenuItem::new(tr_ref(language, "Reset to global default"))
                .on_select(move |s: &mut UiState| reset_session_mao_config(s, anchor)),
        );
    }
    menu = menu.separator().item(
        MenuItem::new(tr_ref(language, "Open Shepherd dashboard"))
            .icon(&glyphs::WORKFLOW)
            .badge(if s.orchestration.runs.is_empty() {
                String::new()
            } else {
                s.orchestration.runs.len().to_string()
            })
            .on_select(|s: &mut UiState| {
                s.menu = None;
                s.go(Mode::Mao);
            }),
    );

    menu.build(k, layer)
}

// ---- Per-Agent Live Inspection & Quality Gates --------------------------------------------

struct AgentLiveSnapshot {
    status_label: String,
    activity_line: String,
    waiting_attention: bool,
}

fn summarize_tool_headline(call: &muqun_gateway::agents::ToolCall) -> String {
    call.title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(|t| concise_excerpt(t, 44))
        .unwrap_or_else(|| readable_catalog_id(&call.name))
}

fn inspect_agent_live(
    s: &UiState,
    _k: &Kit,
    asid: Option<&str>,
    is_active_role: bool,
    language: Language,
) -> AgentLiveSnapshot {
    let Some(id) = asid.filter(|id| !id.is_empty() && !id.starts_with("new-")) else {
        return AgentLiveSnapshot {
            status_label: tr(language, "Pending start"),
            activity_line: tr(language, "Waiting for session assignment…"),
            waiting_attention: false,
        };
    };

    let perms = s.waiting_perms.get(id).map_or(0, Vec::len);
    let forms = s.waiting_forms.get(id).map_or(0, Vec::len);
    let waiting_attention = perms + forms > 0;
    let session_status = s.session_by_id(id).map(|info| info.status);

    let mut tool_count = 0usize;
    let mut running_headline: Option<String> = None;
    let mut last_headline: Option<String> = None;

    if let Some(tl) = s.timelines.get(id) {
        for item in &tl.items {
            match &item.part {
                AgentPart::Tool(call) => {
                    tool_count += 1;
                    let head = summarize_tool_headline(call);
                    if matches!(
                        call.state,
                        ToolCallStatus::Pending
                            | ToolCallStatus::Streaming
                            | ToolCallStatus::Running
                    ) {
                        running_headline = Some(head);
                    } else {
                        last_headline = Some(head);
                    }
                }
                AgentPart::Shell {
                    command, status, ..
                } => {
                    tool_count += 1;
                    let head = concise_excerpt(command, 44);
                    if status == "running" {
                        running_headline = Some(head);
                    } else {
                        last_headline = Some(head);
                    }
                }
                _ => {}
            }
        }
    }

    let waiting_attention = is_active_role && waiting_attention;
    if !is_active_role {
        running_headline = None;
    }
    let is_busy = is_active_role
        && (matches!(
            session_status,
            Some(AgentSessionStatus::Busy | AgentSessionStatus::Retry)
        ) || running_headline.is_some()
            || session_status.is_none());

    let status_label = if waiting_attention {
        tr(language, "Waiting for approval")
    } else if is_active_role && matches!(session_status, Some(AgentSessionStatus::Failed)) {
        tr(language, "Failed")
    } else if is_active_role && matches!(session_status, Some(AgentSessionStatus::Interrupted)) {
        tr(language, "Stopped")
    } else if is_busy {
        tr(language, "Running")
    } else {
        tr(language, "Completed")
    };

    let activity_line = if waiting_attention {
        tr(language, "Waiting for approval")
    } else if let Some(running) = running_headline {
        format!("{}: {running}", tr_ref(language, "Active tool"))
    } else if is_busy {
        match last_headline {
            Some(last) if tool_count > 0 => {
                format!("{tool_count} {} · {last}", tr_ref(language, "tool calls"))
            }
            _ => tr(language, "Working…"),
        }
    } else if tool_count > 0 {
        format!("{tool_count} {}", tr_ref(language, "tool calls"))
    } else {
        tr(language, "Completed")
    };

    AgentLiveSnapshot {
        status_label,
        activity_line,
        waiting_attention,
    }
}

fn diff_totals(files: &[MaoDeliverableFile]) -> (usize, usize) {
    files.iter().fold((0usize, 0usize), |(a, d), f| {
        (a.saturating_add(f.additions), d.saturating_add(f.deletions))
    })
}

fn gate_status_colors(k: &Kit, status: &'static str) -> (Color, Color, Color) {
    match status {
        "completed" => (
            k.c.success.icon.alpha(0.12),
            k.c.success.icon.alpha(0.45),
            k.c.success.fg,
        ),
        "running" => (
            k.c.bg_accent.alpha(0.14),
            k.c.bg_accent.alpha(0.55),
            k.c.text_base,
        ),
        "warning" => (
            k.c.warning.icon.alpha(0.14),
            k.c.warning.icon.alpha(0.45),
            k.c.warning.fg,
        ),
        "failed" => (
            k.c.danger.icon.alpha(0.14),
            k.c.danger.icon.alpha(0.45),
            k.c.danger.fg,
        ),
        _ => (k.c.layer_02, k.c.border_weak, k.c.text_muted),
    }
}

fn session_display_title(s: &UiState, run: &MaoRun) -> String {
    if !run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-") {
        if let Some(preserved) = s
            .orchestration
            .preserved_titles
            .get(&run.coder_asid)
            .map(String::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != run.coder_asid)
        {
            return preserved.to_string();
        }
        if let Some(info) = s.session_by_id(&run.coder_asid) {
            let t = info.title.trim();
            if !t.is_empty()
                && t != run.coder_asid
                && !t.starts_with("[Shepherd ")
                && !t.starts_with("[MAO ")
            {
                return t.to_string();
            }
        }
    }
    concise_excerpt(&run.goal, 64)
}

fn route_badge_el(k: &Kit, decision: &MaoRouteDecision, language: Language) -> Option<El> {
    let (label, fg) = if decision.action == "switch" {
        (tr_ref(language, "Auto-switched"), k.c.warning.fg)
    } else if decision.skip_review || decision.action == "direct_fast" {
        (tr_ref(language, "Fast path"), k.c.success.fg)
    } else if decision.cache_warm {
        (tr_ref(language, "Warm cache"), k.c.info.fg)
    } else {
        return None;
    };
    Some(
        row()
            .h(20.0)
            .px(6.0)
            .center_y()
            .radius(k.radius.sm)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_weak.alpha(0.6))
            .child(text(label).font(k.ty.small_medium).color(fg).single_line()),
    )
}

fn short_candidate_model(model: &str) -> String {
    let tail = model.rsplit('/').next().unwrap_or(model).trim();
    if tail.is_empty() {
        return String::new();
    }
    readable_catalog_id(tail)
}

fn candidate_health_strip(
    s: &UiState,
    k: &Kit,
    candidates: &[MaoCandidateStatus],
    key_prefix: &str,
) -> Option<El> {
    if candidates.is_empty() {
        return None;
    }
    let agents_with_model: std::collections::HashSet<String> = candidates
        .iter()
        .filter(|c| c.model.as_deref().is_some_and(|m| !m.trim().is_empty()))
        .map(|c| c.agent.to_ascii_lowercase())
        .collect();
    let mut seen_labels = std::collections::HashSet::new();
    let mut filtered = Vec::new();
    for c in candidates {
        let has_model = c.model.as_deref().is_some_and(|m| !m.trim().is_empty());
        if !has_model && agents_with_model.contains(&c.agent.to_ascii_lowercase()) {
            continue;
        }
        let agent_label = s.agent_name(&c.agent);
        let label = match c.model.as_deref().map(short_candidate_model) {
            Some(m) if !m.is_empty() => format!("{agent_label} · {m}"),
            _ => agent_label,
        };
        if seen_labels.insert(label.to_ascii_lowercase()) {
            filtered.push((c, label));
        }
    }
    if filtered.is_empty() {
        return None;
    }
    let mut strip = row()
        .key(format!("mao-health-{key_prefix}"))
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .center_y();
    for (idx, (c, label)) in filtered.into_iter().take(6).enumerate() {
        let dot = match c.health.as_str() {
            "healthy" => k.c.success.icon,
            "exhausted" => k.c.warning.icon,
            _ => k.c.text_faint,
        };
        strip = strip.child(
            row()
                .key(format!("mao-cand-{key_prefix}-{idx}"))
                .h(22.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(0.65))
                .child(el().size(6.0, 6.0).radius(3.0).fill(dot))
                .child(agents::mark(&c.agent, 11.0, s.dark))
                .child(
                    text(label)
                        .font(k.ty.small)
                        .color(if c.health == "healthy" {
                            k.c.text_base
                        } else {
                            k.c.text_faint
                        })
                        .single_line(),
                ),
        );
    }
    Some(strip)
}

fn advisor_box_el(
    s: &UiState,
    k: &Kit,
    run: &MaoRun,
    language: Language,
    key_prefix: &str,
) -> Option<El> {
    if !run.advisor_running && run.advisor_summary.is_empty() {
        return None;
    }
    let adv_name = run
        .advisor_agent
        .as_deref()
        .map(|a| s.agent_name(a))
        .unwrap_or_else(|| tr(language, "Advisor"));
    let mut header = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(if run.advisor_running {
                    k.c.text_accent
                } else {
                    k.c.info.icon
                }),
        )
        .children(
            run.advisor_agent
                .as_deref()
                .map(|a| agents::mark(a, 12.0, s.dark)),
        )
        .child(
            text(format!("{} · {adv_name}", tr_ref(language, "Advisor")))
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .grow(1.0),
        );
    if let Some(ref adv_asid) = run.advisor_asid {
        if !adv_asid.is_empty() && !adv_asid.starts_with("new-") {
            let jump = adv_asid.clone();
            let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let agent = run.advisor_agent.clone();
            header = header.child(
                Button::new(tr_ref(language, "Enter session"))
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.remember_subagent_context_with_agent(
                            &jump,
                            parent.as_deref(),
                            agent.as_deref(),
                        );
                        s.open_session(&jump);
                    })
                    .build(k)
                    .key(format!("mao-adv-open-{key_prefix}")),
            );
        }
    }
    Some(
        col()
            .key(format!("mao-advisor-{key_prefix}"))
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(5.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .border(1.0, k.c.info.icon.alpha(0.35))
            .child(header)
            .child(
                if run.advisor_running && run.advisor_summary.trim().is_empty() {
                    text(tr(language, "Advisor consulting…"))
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .w_full()
                } else {
                    mao_summary_markdown(
                        k,
                        &format!("mao-advisor-md-{key_prefix}"),
                        run.advisor_summary.trim(),
                    )
                },
            ),
    )
}

fn mao_summary_markdown(k: &Kit, key: &str, body: &str) -> El {
    let highlights: Vec<_> = super::parts::prose_accents(body, k)
        .into_iter()
        .map(|(range, paint)| (vec![range], paint))
        .collect();
    let style = super::parts::message_style(k)
        .body_font(k.ty.small.lh(k.ty.small.size * 1.62))
        .table_cell_padding(10.0, 7.0)
        .table_margin(10.0, 12.0)
        .code_block(k.c.layer_02, k.c.border_muted.alpha(0.45))
        .code_block_padding(12.0, 10.0)
        .code_margin(8.0, 8.0);
    rune_kit::Markdown::new(body)
        .highlights(highlights)
        .style(style)
        .selectable(true)
        .on_link_tx(|s: &mut UiState, url: &str, tx: &mut rune::Tx| {
            super::parts::open_markdown_link(s, url, tx);
        })
        .build(k)
        .key(key.to_string())
        .w_full()
}

fn full_or_saved_coder_summary<'a>(s: &'a UiState, run: &'a MaoRun) -> std::borrow::Cow<'a, str> {
    let saved = run.coder_summary.trim();
    if !run.is_active() && (saved.ends_with('…') || saved.ends_with("...")) {
        let prefix = saved
            .trim_end_matches('…')
            .trim_end_matches("...")
            .trim_end();
        if prefix.chars().count() >= 40 {
            if let Some((_, full)) = latest_assistant_entry(&s.timelines, &run.coder_asid) {
                let full_trimmed = full.trim();
                if full_trimmed.starts_with(prefix) && full_trimmed.len() > saved.len() {
                    return std::borrow::Cow::Owned(concise_excerpt(full_trimmed, 4000));
                }
            }
        }
    }
    std::borrow::Cow::Borrowed(saved)
}

fn format_elapsed_short(created_ms: u64, now: u64) -> Option<String> {
    if created_ms == 0 || now <= created_ms {
        return None;
    }
    let secs = (now - created_ms) / 1000;
    if secs < 5 {
        return None;
    }
    if secs < 60 {
        Some(format!("{secs}s"))
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            Some(format!("{mins}m"))
        } else {
            Some(format!("{mins}m {rem}s"))
        }
    } else {
        let hrs = secs / 3600;
        let mins = (secs % 3600) / 60;
        Some(format!("{hrs}h {mins}m"))
    }
}

fn role_model_short(s: &UiState, role: &MaoRole) -> Option<String> {
    let m = role.model.as_ref()?;
    let display = catalog_for_agent(s, &role.agent)
        .and_then(|v| catalog_model_info(v, m))
        .map(|i| i.name.as_str());
    let name = format_model_name(m, "", display);
    if name.trim().is_empty() {
        return None;
    }
    Some(match m.variant.as_deref() {
        Some(v) if !v.trim().is_empty() => format!("{name} · {}", readable_catalog_id(v)),
        _ => name,
    })
}

fn open_run_inspector(s: &mut UiState, run_id: &str) {
    s.orchestration.selected_run = Some(run_id.to_string());
    s.orchestration.finding_severity_filter = None;
    s.open_plugin_drawer("mao");
}

pub fn session_banner(s: &UiState, k: &Kit) -> Option<El> {
    let current_asid = s.selected.as_deref()?;
    session_banner_for(s, k, current_asid, false)
}

fn cursor_window_applies_bare(window_id: &str, target_bare: Option<&str>) -> bool {
    let wid = window_id.trim().to_ascii_lowercase();
    if wid != "cursor-api" && wid != "cursor-auto" {
        return true;
    }
    let Some(bare) = target_bare.map(str::trim).filter(|m| !m.is_empty()) else {
        return true;
    };
    let is_auto = bare == "auto" || bare.starts_with("auto[") || bare.starts_with("composer");
    if wid == "cursor-auto" {
        is_auto
    } else {
        !is_auto
    }
}

fn bucket_json_exhausted_reason(
    bucket: &serde_json::Value,
    target_bare: Option<&str>,
) -> Option<String> {
    if bucket
        .get("spend_control_reached")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return Some(
            bucket
                .get("limit_reached_reason")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| "spend control limit reached".into()),
        );
    }
    if let Some(reason) = bucket
        .get("limit_reached_reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        return Some(reason.to_string());
    }
    if bucket
        .pointer("/individual_limit/remaining_percent")
        .and_then(|v| v.as_f64())
        .is_some_and(|pct| pct <= 0.5)
    {
        return Some("individual quota exhausted".into());
    }
    let is_cursor = bucket
        .get("id")
        .and_then(|v| v.as_str())
        .is_some_and(|id| id.eq_ignore_ascii_case("cursor"));
    if let Some(windows) = bucket.get("windows").and_then(|v| v.as_array()) {
        for w in windows {
            let wid = w.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if is_cursor && !cursor_window_applies_bare(wid, target_bare) {
                continue;
            }
            let label = w
                .get("label")
                .and_then(|v| v.as_str())
                .or_else(|| (!wid.is_empty()).then_some(wid))
                .unwrap_or("quota");
            if w.get("remaining")
                .and_then(|v| v.as_f64())
                .is_some_and(|r| r <= 0.0)
            {
                return Some(format!("rate window `{label}` exhausted"));
            }
            if let (Some(used), Some(cap)) = (
                w.get("used").and_then(|v| v.as_f64()),
                w.get("limit").and_then(|v| v.as_f64()),
            ) {
                if cap > 0.0 && used >= cap {
                    return Some(format!("rate window `{label}` reached 100%"));
                }
            }
            if w.get("unit")
                .and_then(|v| v.as_str())
                .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
                && w.get("used")
                    .and_then(|v| v.as_f64())
                    .is_some_and(|u| u >= 99.5)
            {
                return Some(format!("rate window `{label}` reached 100%"));
            }
        }
    }
    None
}

fn agent_min_remaining_pct(s: &UiState, agent_id: &str, model: Option<&ModelRef>) -> Option<f64> {
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(|v| v.as_str()) != Some("available") {
        return None;
    }
    if raw.get("ordinary_usage_allowed").and_then(|v| v.as_bool()) == Some(false) {
        return Some(0.0);
    }
    let buckets = raw.get("limits").and_then(|v| v.as_array())?;
    let target_bare = model
        .map(|m| {
            m.model_id
                .rsplit('/')
                .next()
                .unwrap_or(&m.model_id)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let mut min_pct: Option<f64> = None;
    let mut observe = |pct: f64| {
        let clamped = pct.clamp(0.0, 100.0);
        min_pct = Some(match min_pct {
            Some(cur) => cur.min(clamped),
            None => clamped,
        });
    };
    for bucket in buckets {
        if let Some(pct) = bucket
            .pointer("/individual_limit/remaining_percent")
            .and_then(|v| v.as_f64())
        {
            observe(pct);
        }
        let is_cursor = bucket
            .get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.eq_ignore_ascii_case("cursor"));
        if let Some(windows) = bucket.get("windows").and_then(|v| v.as_array()) {
            for w in windows {
                let wid = w.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if is_cursor && !cursor_window_applies_bare(wid, target_bare.as_deref()) {
                    continue;
                }
                if w.get("unit")
                    .and_then(|v| v.as_str())
                    .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
                {
                    if let Some(rem) = w.get("remaining").and_then(|v| v.as_f64()) {
                        observe(rem);
                    } else if let Some(used) = w.get("used").and_then(|v| v.as_f64()) {
                        observe(100.0 - used);
                    }
                }
            }
        }
    }
    min_pct
}

fn agent_limits_exhausted(s: &UiState, agent_id: &str, model: Option<&ModelRef>) -> Option<String> {
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(|v| v.as_str()) != Some("available") {
        return None;
    }
    if raw.get("ordinary_usage_allowed").and_then(|v| v.as_bool()) == Some(false) {
        return Some("account usage limit reached".into());
    }
    let buckets = raw.get("limits").and_then(|v| v.as_array())?;
    if buckets.is_empty() {
        return None;
    }
    let target_bare = model
        .map(|m| {
            m.model_id
                .rsplit('/')
                .next()
                .unwrap_or(&m.model_id)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|m| !m.is_empty());
    let all_agy = buckets.iter().all(|b| {
        b.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("antigravity-"))
    });
    if all_agy {
        if let Some(ref bare) = target_bare {
            let group = if bare.starts_with("gemini") || bare.starts_with("orchestrator") {
                Some("antigravity-gemini")
            } else if bare.starts_with("claude") || bare.starts_with("gpt") {
                Some("antigravity-3p")
            } else {
                None
            };
            if let Some(prefix) = group {
                let matching: Vec<_> = buckets
                    .iter()
                    .filter(|b| {
                        b.get("id").and_then(|v| v.as_str()).is_some_and(|id| {
                            id.starts_with(prefix)
                                || (prefix == "antigravity-3p"
                                    && id.starts_with("antigravity-claude"))
                        })
                    })
                    .collect();
                if matching.is_empty() {
                    return None;
                }
                let reasons: Vec<_> = matching
                    .iter()
                    .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
                    .collect();
                return (reasons.len() == matching.len())
                    .then(|| reasons.into_iter().next())
                    .flatten();
            }
        }
        let reasons: Vec<_> = buckets
            .iter()
            .filter_map(|b| bucket_json_exhausted_reason(b, target_bare.as_deref()))
            .collect();
        return (reasons.len() == buckets.len())
            .then(|| reasons.into_iter().next())
            .flatten();
    }

    for bucket in buckets {
        if let (Some(limit_model), Some(target)) = (
            bucket
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|m| {
                    m.rsplit('/')
                        .next()
                        .unwrap_or(m)
                        .trim()
                        .to_ascii_lowercase()
                })
                .filter(|m| !m.is_empty()),
            target_bare.as_deref(),
        ) {
            if limit_model != target
                && !limit_model.contains(target)
                && !target.contains(&limit_model)
            {
                continue;
            }
        }
        if let Some(reason) = bucket_json_exhausted_reason(bucket, target_bare.as_deref()) {
            return Some(reason);
        }
    }
    None
}

fn session_quota_exhausted_reason(s: &UiState, asid: &str) -> Option<String> {
    if asid.is_empty() || asid.starts_with("new-") {
        return None;
    }
    let info = s.session_by_id(asid)?;
    if let Some(reason) = agent_limits_exhausted(s, &info.agent_id, info.model.as_ref()) {
        return Some(reason);
    }
    if info.status == AgentSessionStatus::Failed {
        if let Some((_, last_text)) = latest_assistant_entry(&s.timelines, asid) {
            if muqun_gateway::orchestration::is_quota_or_capacity_error(&last_text) {
                return Some(concise_excerpt(&last_text, 120));
            }
        }
    }
    None
}

fn desktop_fallback_rank(agent: &str) -> u8 {
    match agent.trim().to_ascii_lowercase().as_str() {
        "codex" => 0,
        "opencode" => 1,
        "antigravity" => 2,
        "claude" => 3,
        "cursor" => 4,
        "copilot" => 5,
        "fx" => 6,
        "deepseek" => 7,
        "pi" => 8,
        "qoder" => 9,
        _ => 10,
    }
}

pub fn next_healthy_fallback_role(s: &UiState, current_agent: &str) -> Option<MaoRole> {
    let pools = [&s.cfg.ui.mao.shepherd_pool, &s.cfg.ui.mao.agent_pool];
    for pool in pools {
        for prefer_different in [true, false] {
            for entry in pool {
                if entry.agent.trim().is_empty() {
                    continue;
                }
                let same = entry.agent.eq_ignore_ascii_case(current_agent);
                if prefer_different && same {
                    continue;
                }
                if !prefer_different && !same {
                    continue;
                }
                if entry.machine.is_none()
                    && !s.agents.iter().any(|a| {
                        a.id.eq_ignore_ascii_case(&entry.agent)
                            && Standing::of(a) == Standing::Usable
                    })
                {
                    continue;
                }
                if entry.machine.is_none()
                    && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_some()
                {
                    continue;
                }
                return Some(MaoRole {
                    agent: entry.agent.clone(),
                    model: entry.model.clone(),
                    machine: entry.machine.clone(),
                });
            }
        }
    }
    let mut candidates: Vec<(u8, u8, String)> = Vec::new();
    for agent in usable_agents(s) {
        if agent.id.eq_ignore_ascii_case(current_agent) {
            continue;
        }
        if agent_limits_exhausted(s, &agent.id, None).is_some() {
            continue;
        }
        let low_tier = match agent_min_remaining_pct(s, &agent.id, None) {
            Some(pct) if pct < 5.0 => 1,
            _ => 0,
        };
        candidates.push((low_tier, desktop_fallback_rank(&agent.id), agent.id));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().next().map(|(_, _, agent)| MaoRole {
        agent,
        model: None,
        machine: None,
    })
}

pub fn switch_session_to_fallback(s: &mut UiState, asid: &str) {
    let Some(info) = s.session_by_id(asid).cloned() else {
        return;
    };
    let Some(fallback) = next_healthy_fallback_role(s, &info.agent_id) else {
        s.notify(
            ToastLevel::Warning,
            tr(s.cfg.general.language, "No backup agent available"),
            None,
        );
        return;
    };
    let cwd = info.directory.clone().unwrap_or_default();
    let prev_name = s.agent_name(&info.agent_id);
    let next_name = s.agent_name(&fallback.agent);
    let orig_goal = s
        .timelines
        .get(asid)
        .and_then(|tl| {
            tl.items.iter().find_map(|item| {
                if item.role == TimelineRole::User {
                    if let AgentPart::Text { text } = &item.part {
                        let t = text.trim();
                        if !t.is_empty() {
                            return Some(concise_excerpt(t, 800));
                        }
                    }
                }
                None
            })
        })
        .unwrap_or_else(|| {
            let t = info.title.trim();
            if t.is_empty() {
                "Continue current development task".to_string()
            } else {
                t.to_string()
            }
        });
    let prev_summary = latest_assistant_entry(&s.timelines, asid)
        .map(|(_, t)| {
            format!(
                "\n\nLatest progress from {prev_name}:\n{}",
                concise_excerpt(&t, 900)
            )
        })
        .unwrap_or_default();
    let handoff_prompt = format!(
        "Previous agent ({prev_name}) reached its quota/usage limit. Inspect `git status` and `git diff` in this workspace so all completed edits are preserved, avoid redoing finished work, and continue the task:\n\n{orig_goal}{prev_summary}"
    );

    s.orchestration
        .dismissed_quota_banners
        .insert(asid.to_string());
    let token = s.token(Slot::Start);
    let pending_asid = format!("new-{token}");
    let title = if info.title.trim().is_empty() {
        concise_excerpt(&orig_goal, 40)
    } else {
        info.title.clone()
    };
    if let Ok(pending_info) = serde_json::from_value(serde_json::json!({
        "asid": pending_asid,
        "agent_id": fallback.agent,
        "title": title,
        "directory": cwd,
        "status": "idle",
        "updated_ms": now_ms(),
    })) {
        s.sessions.insert(0, pending_info);
    }
    s.echo_sent(&pending_asid, token, handoff_prompt.clone(), &[], None);
    let use_gateway_mao = (is_session_mao_enabled(s, asid) || fallback.machine.is_some())
        && !cwd.trim().is_empty()
        && dispatch_gateway_start_with_computers(
            s,
            &pending_asid,
            token,
            &handoff_prompt,
            &cwd,
            &fallback.agent,
            fallback.model.as_ref(),
            info.mode.as_deref(),
            None,
            &[],
            &[],
        );
    s.pending_start = Some((pending_asid.clone(), token));
    s.open_session_current(&pending_asid);
    s.timelines
        .entry(pending_asid)
        .or_default()
        .earlier_exhausted = true;
    if !use_gateway_mao {
        s.send(Command::Compose(ComposeCommand::Submit {
            token,
            target: Target::New {
                agent: fallback.agent,
                cwd: PathBuf::from(cwd),
                model: fallback.model,
                mode: info.mode,
                worktree: false,
            },
            deliver: Deliver::Prompt(handoff_prompt),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: is_session_mao_enabled(s, asid),
        }));
    }
    s.notify(
        ToastLevel::Info,
        tr(s.cfg.general.language, "Switched to backup agent"),
        Some(format!("{prev_name} → {next_name}")),
    );
}

fn quota_exhausted_banner_for(s: &UiState, k: &Kit, asid: &str, compact: bool) -> Option<El> {
    if s.orchestration.dismissed_quota_banners.contains(asid) {
        return None;
    }
    let reason = session_quota_exhausted_reason(s, asid)?;
    let info = s.session_by_id(asid)?;
    let fallback = next_healthy_fallback_role(s, &info.agent_id)?;
    let language = s.cfg.general.language;
    let cur_name = s.agent_name(&info.agent_id);
    let next_name = s.agent_name(&fallback.agent);
    let next_target = match fallback
        .model
        .as_ref()
        .map(|m| format_model_name(m, "Default", None))
    {
        Some(m) if !compact => format!("{next_name} ({m})"),
        _ => next_name.clone(),
    };
    let (p_fill, _, p_ink) = gate_status_colors(k, "warning");
    let pill = row()
        .key("mao-quota-pill")
        .h(22.0)
        .px(8.0)
        .center_y()
        .gap(5.0)
        .radius(k.radius.md)
        .fill(p_fill)
        .child(el().size(6.0, 6.0).radius(3.0).fill(k.c.warning.icon))
        .child(agents::mark(&info.agent_id, 11.0, s.dark))
        .child(
            text(format!(
                "{cur_name} · {}",
                tr_ref(language, "Quota limited")
            ))
            .font(k.ty.small_medium)
            .color(p_ink)
            .single_line(),
        );
    let detail = if compact {
        format!("→ {next_target}")
    } else {
        format!(
            "{} → {next_target} ({})",
            tr_ref(language, "Ready to continue"),
            clean_one_line(&reason)
        )
    };
    let switch_id = asid.to_string();
    let dismiss_id = asid.to_string();
    let switch_label = if compact {
        tr(language, "Switch")
    } else {
        format!("{} · {next_name}", tr_ref(language, "Switch & continue"))
    };
    Some(
        row()
            .key("mao-quota-switch-banner")
            .w_full()
            .h(34.0)
            .px(if compact { 10.0 } else { 14.0 })
            .gap(8.0)
            .center_y()
            .fill(k.c.layer_01.mix(k.c.warning.icon, 0.08).alpha(0.80))
            .child(pill)
            .child(
                text(detail)
                    .font(k.ty.small)
                    .color(k.c.warning.fg)
                    .single_line()
                    .truncate()
                    .grow(1.0)
                    .min_w(24.0),
            )
            .child(
                Button::new(switch_label)
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| switch_session_to_fallback(s, &switch_id))
                    .build(k)
                    .key("mao-quota-switch-btn"),
            )
            .child(
                super::icons::header_button(k.glyph.close, tr_ref(language, "Dismiss"))
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.orchestration
                            .dismissed_quota_banners
                            .insert(dismiss_id.clone());
                    })
                    .build(k)
                    .key("mao-quota-dismiss"),
            ),
    )
}

/// Ultra-slim single-row (~34px) per-session / per-tile MAO live status strip.
/// Never echoes the prompt or internal routing/cache logs inside the chat area;
/// detailed orchestration inspection opens cleanly in the MAO Inspector window.
pub fn session_banner_for(s: &UiState, k: &Kit, asid: &str, compact: bool) -> Option<El> {
    if !plugin_enabled(s) {
        return None;
    }
    let Some(run) = s.orchestration.run_for_session(asid) else {
        return quota_exhausted_banner_for(s, k, asid, compact);
    };
    if !run.is_active() && s.orchestration.dismissed_runs.contains(&run.id) {
        return quota_exhausted_banner_for(s, k, asid, compact);
    }
    let language = s.cfg.general.language;
    let is_reviewer_view = run.reviewer_asid.as_deref() == Some(asid);
    let accent = phase_color(k, &run.phase);

    let coder_name = s.agent_name(&run.coder.agent);
    let reviewer_name = s.agent_name(&run.reviewer.agent);
    let coder_live = inspect_agent_live(
        s,
        k,
        Some(run.coder_asid.as_str()),
        matches!(run.phase, MaoPhase::Coding { .. }),
        language,
    );
    let rev_live = inspect_agent_live(
        s,
        k,
        run.reviewer_asid.as_deref(),
        matches!(run.phase, MaoPhase::Reviewing { .. }),
        language,
    );

    let (pill_label, pill_status, pill_agent) = match &run.phase {
        MaoPhase::Coding { round } => (
            if !run.subtasks.is_empty() {
                let done = run
                    .subtasks
                    .iter()
                    .filter(|t| matches!(t.state.as_str(), "done" | "idle_unconfirmed"))
                    .count();
                format!(
                    "{} {done}/{}",
                    tr_ref(language, "Subtasks"),
                    run.subtasks.len()
                )
            } else {
                format!("{} #{round}", tr_ref(language, "Coding"))
            },
            "running",
            run.coder.agent.as_str(),
        ),
        MaoPhase::Reviewing { round } => (
            format!("{} {round}/{}", tr_ref(language, "Review"), run.max_rounds),
            "running",
            run.reviewer.agent.as_str(),
        ),
        MaoPhase::Approved { .. } => {
            if run.has_external_review() && !(run.skip_review && run.files.is_empty()) {
                (
                    tr(language, "Reviewed"),
                    "completed",
                    run.reviewer.agent.as_str(),
                )
            } else {
                (tr(language, "Done"), "completed", run.coder.agent.as_str())
            }
        }
        MaoPhase::ChangesRequested { round, .. } => (
            format!(
                "{} {round}/{}",
                tr_ref(language, "Needs fix"),
                run.max_rounds
            ),
            "warning",
            run.reviewer.agent.as_str(),
        ),
        MaoPhase::Failed { .. } => (tr(language, "Failed"), "failed", run.coder.agent.as_str()),
        MaoPhase::Cancelled => (tr(language, "Stopped"), "idle", run.coder.agent.as_str()),
    };
    let (p_fill, _p_border, p_ink) = gate_status_colors(k, pill_status);
    let open_id_pill = run.id.clone();
    let phase_pill = row()
        .key("mao-banner-phase")
        .h(22.0)
        .px(8.0)
        .center_y()
        .gap(5.0)
        .radius(k.radius.md)
        .fill(p_fill)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut UiState| open_run_inspector(s, &open_id_pill))
        .child(el().size(6.0, 6.0).radius(3.0).fill(accent))
        .child(agents::mark(pill_agent, 11.0, s.dark))
        .child(
            text(pill_label)
                .font(k.ty.small_medium)
                .color(p_ink)
                .single_line(),
        );

    let elapsed = run
        .is_active()
        .then(|| format_elapsed_short(run.created_ms, now_ms()))
        .flatten();
    let live_summary = clean_one_line(&if run.advisor_running {
        let adv_name = run
            .advisor_agent
            .as_deref()
            .map(|a| s.agent_name(a))
            .unwrap_or_else(|| tr(language, "Advisor"));
        format!("{adv_name} · {}", tr_ref(language, "Advisor consulting…"))
    } else if matches!(run.phase, MaoPhase::Reviewing { .. }) {
        let rev_model = role_model_short(s, &run.reviewer);
        let who = match rev_model {
            Some(m) if !compact => format!("{reviewer_name} ({m})"),
            _ => reviewer_name.clone(),
        };
        format!("{who} · {}", rev_live.activity_line)
    } else if matches!(run.phase, MaoPhase::Coding { .. }) {
        if let Some(running) = run
            .subtasks
            .iter()
            .find(|t| matches!(t.state.as_str(), "working" | "dispatching"))
        {
            let name = running
                .agent_id
                .as_deref()
                .map(|a| s.agent_name(a))
                .unwrap_or_else(|| running.kind.clone());
            match running.machine.as_deref().filter(|m| !m.is_empty()) {
                Some(m) => format!("[{}] {name} · {}", s.computer_short_name(m), running.title),
                None => format!("{name} · {}", running.title),
            }
        } else {
            let lead_model = role_model_short(s, &run.coder);
            let who = match lead_model {
                Some(m) if !compact => format!("{coder_name} ({m})"),
                _ => coder_name.clone(),
            };
            format!("{who} · {}", coder_live.activity_line)
        }
    } else if matches!(run.phase, MaoPhase::ChangesRequested { .. }) {
        if !run.findings.is_empty() {
            let high = run.findings.iter().filter(|f| f.severity == "high").count();
            if high > 0 {
                format!(
                    "{} {} ({high} {})",
                    run.findings.len(),
                    tr_ref(language, "issues"),
                    tr_ref(language, "high priority")
                )
            } else {
                format!("{} {}", run.findings.len(), tr_ref(language, "issues"))
            }
        } else {
            phase_summary_line(run, &coder_name, &reviewer_name, language)
        }
    } else if let MaoPhase::Failed { error } = &run.phase {
        humanize_failure_reason(run, error, language)
    } else {
        phase_summary_line(run, &coder_name, &reviewer_name, language)
    });

    let summary_with_time = match elapsed {
        Some(dur) if !compact => format!("{live_summary} · {dur}"),
        _ => live_summary,
    };

    let mut right_actions = row().gap(5.0).center_y();
    if rev_live.waiting_attention {
        if let Some(ref rev_id) = run.reviewer_asid {
            let target = rev_id.clone();
            let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let rev_agent = run.reviewer.agent.clone();
            right_actions = right_actions.child(
                Button::new(format!(
                    "{} · {reviewer_name}",
                    tr_ref(language, "Waiting for approval")
                ))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    s.remember_subagent_context_with_agent(
                        &target,
                        parent.as_deref(),
                        (!rev_agent.is_empty()).then_some(rev_agent.as_str()),
                    );
                    s.open_session(&target);
                })
                .build(k)
                .key("mao-banner-attn-rev")
                .border(1.0, k.c.warning.icon.alpha(0.55)),
            );
        }
    } else if coder_live.waiting_attention
        && is_reviewer_view
        && !run.coder_asid.starts_with("new-")
    {
        let target = run.coder_asid.clone();
        right_actions = right_actions.child(
            Button::new(format!(
                "{} · {coder_name}",
                tr_ref(language, "Waiting for approval")
            ))
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut UiState| s.open_session(&target))
            .build(k)
            .key("mao-banner-attn-coder")
            .border(1.0, k.c.warning.icon.alpha(0.55)),
        );
    }

    if !compact && !run.subtasks.is_empty() {
        for (w_idx, sub) in run.subtasks.iter().take(3).enumerate() {
            let w_agent = sub.agent_id.as_deref().unwrap_or("codex");
            let w_name = match sub.machine.as_deref().filter(|m| !m.is_empty()) {
                Some(m) => format!("@{}", s.computer_short_name(m)),
                None => s.agent_name(w_agent),
            };
            let w_working = matches!(sub.state.as_str(), "working" | "dispatching" | "queued");
            let w_failed = matches!(sub.state.as_str(), "failed" | "cancelled");
            let dot_color = if w_working {
                k.c.text_accent
            } else if w_failed {
                k.c.danger.icon
            } else {
                k.c.success.icon
            };
            let run_id_inspect = run.id.clone();
            let sub_asid = sub.asid.clone();
            let parent_asid = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let sub_agent_owned = sub.agent_id.clone();
            right_actions = right_actions.child(
                row()
                    .key(format!("mao-banner-worker-{w_idx}"))
                    .h(22.0)
                    .px(7.0)
                    .gap(4.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if w_working {
                        k.c.bg_accent.alpha(if s.dark { 0.18 } else { 0.10 })
                    } else {
                        k.c.layer_02.alpha(0.65)
                    })
                    .cursor(rune::Cursor::Pointer)
                    .help(clean_one_line(&sub.goal))
                    .on_press_tx(move |s: &mut UiState, tx: &mut Tx| {
                        if let Some(ref child_id) = sub_asid {
                            s.remember_subagent_context_with_agent(
                                child_id,
                                parent_asid.as_deref(),
                                sub_agent_owned.as_deref(),
                            );
                            let mods = tx.mods();
                            if mods.ctrl || mods.cmd || mods.alt || mods.shift {
                                s.open_in_tile(child_id);
                            } else {
                                s.open_session(child_id);
                            }
                        } else {
                            open_run_inspector(s, &run_id_inspect);
                        }
                    })
                    .child(el().size(5.0, 5.0).radius(2.5).fill(dot_color))
                    .child(agents::mark(w_agent, 11.0, s.dark))
                    .child(
                        text(w_name)
                            .font(k.ty.caption())
                            .color(if w_working {
                                k.c.text_accent
                            } else {
                                k.c.text_muted
                            })
                            .single_line(),
                    ),
            );
        }
    }

    let visible_banner_files = run.workspace_files();
    if !compact && !visible_banner_files.is_empty() && !run.coder_asid.starts_with("new-") {
        let (adds, dels) = diff_totals(&visible_banner_files);
        let diff_target = run.coder_asid.clone();
        let files_count = visible_banner_files.len();
        right_actions = right_actions.child(
            row()
                .key("mao-banner-files-chip")
                .h(22.0)
                .px(7.0)
                .gap(4.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(0.65))
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut UiState| open_run_diff(s, &diff_target))
                .child(
                    text(format!("{files_count}"))
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                )
                .child(
                    text(format!("+{adds}"))
                        .font(k.ty.small_medium)
                        .color(k.c.success.fg),
                )
                .child(
                    text(format!("-{dels}"))
                        .font(k.ty.small_medium)
                        .color(k.c.danger.fg),
                ),
        );
    }

    match &run.phase {
        MaoPhase::Coding { .. } | MaoPhase::Reviewing { .. } => {
            let id = run.id.clone();
            right_actions = right_actions.child(
                Button::new(tr_ref(language, "Stop"))
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| cancel_run(s, &id))
                    .build(k)
                    .key("mao-banner-stop"),
            );
        }
        MaoPhase::ChangesRequested { .. } => {
            if compact {
                let id_open = run.id.clone();
                right_actions = right_actions.child(
                    Button::new(tr_ref(language, "Review"))
                        .variant(ButtonVariant::Submit)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| open_run_inspector(s, &id_open))
                        .build(k)
                        .key("mao-banner-review"),
                );
            } else {
                let id_rework = run.id.clone();
                let id_approve = run.id.clone();
                let excluded = s.orchestration.excluded_findings.get(&run.id);
                let selected_count = run
                    .findings
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| excluded.is_none_or(|ex| !ex.contains(i)))
                    .count();
                let rework_label = if run.findings.is_empty() {
                    tr(language, "Continue rework")
                } else {
                    format!("{} ({selected_count})", tr_ref(language, "Fix selected"))
                };
                right_actions = right_actions
                    .child(
                        Button::new(tr_ref(language, "Mark approved"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| mark_approved(s, &id_approve))
                            .build(k)
                            .key("mao-banner-approve"),
                    )
                    .child(
                        Button::new(rework_label)
                            .variant(ButtonVariant::Submit)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| continue_rework(s, &id_rework))
                            .build(k)
                            .key("mao-banner-rework"),
                    );
            }
        }
        MaoPhase::Approved { .. } if !compact && !run.coder_asid.starts_with("new-") => {
            let audit_target = run.coder_asid.clone();
            right_actions = right_actions.child(
                Button::new(tr_ref(language, "Audit"))
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .help(tr(language, "Audit changes with configured Reviewer"))
                    .on_press(move |s: &mut UiState| audit_session(s, &audit_target, None))
                    .build(k)
                    .key("mao-banner-audit"),
            );
        }
        MaoPhase::Failed { error }
            if muqun_gateway::orchestration::is_quota_or_capacity_error(error)
                && next_healthy_fallback_role(s, &run.coder.agent).is_some() =>
        {
            let switch_asid = run.coder_asid.clone();
            right_actions = right_actions.child(
                Button::new(tr_ref(language, "Switch & continue"))
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| switch_session_to_fallback(s, &switch_asid))
                    .build(k)
                    .key("mao-banner-switch-quota"),
            );
        }
        _ => {}
    }

    let inspect_id = run.id.clone();
    right_actions = right_actions.child(
        Button::new(if compact {
            "↗".to_string()
        } else {
            format!("{} ↗", tr_ref(language, "Inspector"))
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(tr(language, "Open Shepherd Inspector"))
        .on_press(move |s: &mut UiState| open_run_inspector(s, &inspect_id))
        .build(k)
        .key("mao-banner-window"),
    );

    if !run.is_active() {
        let dismiss_id = run.id.clone();
        right_actions = right_actions.child(
            super::icons::header_button(k.glyph.close, tr_ref(language, "Dismiss"))
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    s.orchestration.dismissed_runs.insert(dismiss_id.clone());
                })
                .build(k)
                .key("mao-banner-dismiss"),
        );
    }

    let strip_wash = match &run.phase {
        MaoPhase::ChangesRequested { .. } => k.c.layer_01.mix(k.c.warning.icon, 0.06).alpha(0.75),
        MaoPhase::Failed { .. } => k.c.layer_01.mix(k.c.danger.icon, 0.06).alpha(0.75),
        MaoPhase::Approved { .. } => k.c.layer_01.mix(k.c.success.icon, 0.05).alpha(0.70),
        _ => k.c.layer_01.alpha(0.55),
    };

    let bar = row()
        .w_full()
        .h(34.0)
        .px(if compact { 10.0 } else { 14.0 })
        .gap(8.0)
        .center_y()
        .fill(strip_wash)
        .child(phase_pill)
        .child(
            text(summary_with_time)
                .font(k.ty.small)
                .color(if matches!(run.phase, MaoPhase::Failed { .. }) {
                    k.c.danger.fg
                } else if matches!(run.phase, MaoPhase::ChangesRequested { .. }) {
                    k.c.warning.fg
                } else {
                    k.c.text_muted
                })
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(24.0),
        )
        .child(right_actions);

    Some(
        col()
            .key(format!("mao-banner-{asid}-{}", run.id))
            .w_full()
            .child(bar)
            .child(
                el().w_full()
                    .h(1.0)
                    .fill(k.c.border_weak.alpha(0.32))
                    .a11y_hidden(),
            ),
    )
}

fn phase_summary_line(
    run: &MaoRun,
    coder_name: &str,
    reviewer_name: &str,
    language: Language,
) -> String {
    let has_rev = run.has_external_review();
    match &run.phase {
        MaoPhase::Coding { round } if *round == 1 => {
            if has_rev {
                format!(
                    "{coder_name} {}",
                    tr_ref(
                        language,
                        "is implementing the task; code review starts automatically once idle."
                    )
                )
            } else {
                format!(
                    "{coder_name} {}",
                    tr_ref(language, "is working on your goal.")
                )
            }
        }
        MaoPhase::Coding { round } => format!(
            "{} #{round}/{} · {coder_name} {}",
            tr_ref(language, "Rework"),
            run.max_rounds,
            tr_ref(language, "is fixing issues raised by code review.")
        ),
        MaoPhase::Reviewing { round } => format!(
            "{} #{round}/{} · {reviewer_name} {}",
            tr_ref(language, "Code review"),
            run.max_rounds,
            tr_ref(language, "is inspecting changed files and diff.")
        ),
        MaoPhase::Approved { round, .. } => {
            if !has_rev {
                let lead_sum = clean_one_line(&run.coder_summary);
                if lead_sum.is_empty() {
                    format!("{coder_name} · {}", tr_ref(language, "Completed"))
                } else {
                    lead_sum
                }
            } else {
                let rev_sum = run.clean_review_summary();
                if rev_sum.is_empty() {
                    format!(
                        "{reviewer_name} · #{round} {}",
                        tr_ref(language, "approved the changes.")
                    )
                } else {
                    format!("{reviewer_name} · #{round}: {rev_sum}")
                }
            }
        }
        MaoPhase::ChangesRequested { round, feedback } => {
            format!("{reviewer_name} · #{round}: {feedback}")
        }
        MaoPhase::Failed { error } => error.clone(),
        MaoPhase::Cancelled => tr(language, "Shepherd stopped."),
    }
}

fn clean_one_line(raw: &str) -> String {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let stripped = line
            .trim()
            .trim_start_matches('#')
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim();
        if stripped.is_empty() {
            continue;
        }
        parts.push(stripped.replace("**", "").replace('`', ""));
    }
    parts
        .join(" · ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn step_row(k: &Kit, idx: usize, step: &MaoStep, coder_parent: Option<&str>) -> El {
    let dot_color = match step.status {
        "running" => k.c.text_accent,
        "completed" => k.c.success.icon,
        "warning" => k.c.warning.icon,
        "failed" => k.c.danger.icon,
        _ => k.c.text_faint,
    };
    let clean_detail = clean_one_line(&step.detail);
    let mut item = row()
        .key(format!("mao-step-{idx}-{}", step.round))
        .w_full()
        .h(28.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak.alpha(0.45))
        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
        .child(
            text(step.title.clone())
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .single_line(),
        )
        .child(
            text(clean_detail)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if let Some(asid) = &step.asid {
        if !asid.starts_with("new-") {
            let target = asid.clone();
            let is_child = matches!(step.kind, MaoStepKind::Review | MaoStepKind::Advisor);
            let parent = coder_parent.map(str::to_owned);
            item = item.on_press(move |s: &mut UiState| {
                if is_child {
                    s.remember_subagent_context(&target, parent.as_deref());
                }
                s.open_session(&target);
            });
        }
    }
    item
}

fn phase_color(k: &Kit, phase: &MaoPhase) -> Color {
    match phase {
        MaoPhase::Coding { .. } => k.c.text_accent,
        MaoPhase::Reviewing { .. } => k.c.info.icon,
        MaoPhase::Approved { .. } => k.c.success.icon,
        MaoPhase::ChangesRequested { .. } => k.c.warning.icon,
        MaoPhase::Failed { .. } => k.c.danger.icon,
        MaoPhase::Cancelled => k.c.text_faint,
    }
}

fn phase_badge_for_run(k: &Kit, run: &MaoRun, language: Language) -> El {
    let (label, variant) = match &run.phase {
        MaoPhase::Coding { round } => (
            if *round > 1 {
                format!("{} #{round}", tr_ref(language, "Rework"))
            } else {
                tr(language, "Running")
            },
            BadgeVariant::Accent,
        ),
        MaoPhase::Reviewing { round } => (
            format!("{} #{round}", tr_ref(language, "Reviewing")),
            BadgeVariant::Neutral,
        ),
        MaoPhase::Approved { .. } => {
            if run.has_external_review() {
                (tr(language, "Reviewed"), BadgeVariant::Neutral)
            } else {
                (tr(language, "Done"), BadgeVariant::Neutral)
            }
        }
        MaoPhase::ChangesRequested { .. } => {
            (tr(language, "Changes requested"), BadgeVariant::Neutral)
        }
        MaoPhase::Failed { .. } => (tr(language, "Failed"), BadgeVariant::Subtle),
        MaoPhase::Cancelled => (tr(language, "Stopped"), BadgeVariant::Subtle),
    };
    Badge::new(label).variant(variant).build(k)
}

// ---- Dashboard Page (Mode::Mao) -----------------------------------------------------------

pub fn page_view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let card_w = rune::memo::layout_with("main", |r| r[2])
        .unwrap_or(1080.0)
        .min(MAX_W);
    let stacked = card_w < STACK_AT;

    // Session-centric grouping: 1 row per primary orchestrated session (`coder_asid`),
    // rather than creating a separate list row for every chat message.
    let groups = s.orchestration.grouped_sessions(s.orchestration.filter);
    let selected = s
        .orchestration
        .selected_run
        .as_deref()
        .and_then(|id| s.orchestration.runs.iter().find(|r| r.id == id))
        .filter(|sel| {
            groups
                .iter()
                .any(|(latest, _)| latest.session_group_key() == sel.session_group_key())
        })
        .or_else(|| groups.first().map(|(latest, _)| *latest));
    let selected_group_key = selected.map(|r| r.session_group_key());

    let mut body = row().key("mao-body").w_full().grow(1.0).min_h(0.0);
    if s.orchestration.runs.is_empty() {
        body = body.child(page_empty(s, k));
    } else {
        body = body
            .child(page_list(s, k, &groups, selected_group_key))
            .child(
                el().key("mao-rule")
                    .w(1.0)
                    .h_full()
                    .fill(k.c.border_weak)
                    .a11y_hidden(),
            )
            .child(match selected {
                Some(run) => page_detail(s, k, run),
                None => col()
                    .key("mao-detail-empty")
                    .w(0.0)
                    .grow(0.64)
                    .min_w(0.0)
                    .h_full()
                    .center()
                    .child(
                        text(tr_ref(language, "No matching Shepherd run"))
                            .font(k.ty.small)
                            .color(k.c.text_faint),
                    ),
            });
    }

    let page = col()
        .key("mao")
        .max_w(MAX_W)
        .h_full()
        .min_h(0.0)
        .child(page_head(s, k, layer, stacked))
        .children((!s.orchestration.runs.is_empty()).then(|| page_filters(s, k)))
        .child(body);

    row()
        .key("mao-centre")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(el().grow(1.0))
        .child(page.w_full())
        .child(el().grow(1.0))
}

fn page_head(s: &UiState, k: &Kit, layer: &mut Vec<El>, stacked: bool) -> El {
    let language = s.cfg.general.language;
    let coder_id = s.start_agent.clone();
    let reviewer = effective_reviewer(s, &coder_id);
    let max_rounds = s.cfg.ui.mao.max_rounds.clamp(1, 5);
    let reviewer_menu = reviewer_config_menu(
        s,
        k,
        layer,
        MaoMenuAnchor::Page,
        &coder_id,
        &reviewer,
        max_rounds,
        Placement::BottomEnd,
    );

    let mut controls = row().gap(8.0).center_y().flex_wrap();
    if s.cfg.ui.mao.auto_review {
        controls = controls.child(reviewer_menu);
    }
    controls = controls.child(
        Button::new(tr_ref(language, "New task"))
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Small)
            .on_press(|s: &mut UiState| {
                if !s.cfg.ui.mao.enabled {
                    toggle_enabled(s, Slot::Start);
                }
                s.go(Mode::Home);
            })
            .build(k)
            .key("mao-page-new"),
    );

    let line = if stacked { col() } else { row().center_y() };
    line.key("mao-head")
        .w_full()
        .px(24.0)
        .pt(20.0)
        .pb(10.0)
        .gap(if stacked { 10.0 } else { 18.0 })
        .child(
            col()
                .key("mao-title")
                .grow(if stacked { 0.0 } else { 1.0 })
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .flex_wrap()
                        .child(
                            text(tr_ref(language, "Collaborate"))
                                .key("page-title")
                                .font(TextStyle {
                                    size: 20.0,
                                    line_height: 26.0,
                                    ..k.ty.ui_medium
                                })
                                .color(k.c.text_base),
                        )
                        .child(Badge::new("Shepherd").variant(BadgeVariant::Subtle).build(k)),
                )
                .child(
                    text(tr_ref(
                        language,
                        "Set a goal once. Agents execute, review independently, and switch automatically if quotas run out.",
                    ))
                    .key("page-subtitle")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap()
                    .w_full(),
                ),
        )
        .child(controls)
}

fn page_filters(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let mut pills = row()
        .key("mao-state-filter")
        .gap(6.0)
        .center_y()
        .flex_wrap();
    for f in Filter::ALL {
        let count = s.orchestration.grouped_sessions(f).len();
        let selected = s.orchestration.filter == f;
        let attention = f == Filter::Review && count > 0;
        let fill = if selected {
            if attention {
                k.c.warning.icon.alpha(0.18)
            } else {
                k.c.layer_02.alpha(0.85)
            }
        } else if attention {
            k.c.warning.icon.alpha(0.10)
        } else {
            k.c.layer_01.alpha(0.45)
        };
        let ink = if selected {
            if attention {
                k.c.warning.fg
            } else {
                k.c.text_base
            }
        } else if attention {
            k.c.warning.fg
        } else {
            k.c.text_muted
        };
        let mut pill = row()
            .key(format!("mao-filter-{f:?}"))
            .h(28.0)
            .px(10.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.lg)
            .fill(fill)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut UiState| {
                s.orchestration.filter = f;
            })
            .child(
                text(f.word(language))
                    .font(if selected {
                        k.ty.small_medium
                    } else {
                        k.ty.small
                    })
                    .color(ink)
                    .single_line(),
            );
        if count > 0 && f != Filter::All {
            pill = pill.child(
                el().h(16.0)
                    .px(5.0)
                    .radius(k.radius.sm)
                    .center()
                    .fill(if attention {
                        k.c.warning.icon.alpha(0.22)
                    } else {
                        k.c.text_base.alpha(0.08)
                    })
                    .child(
                        text(count.to_string())
                            .font(k.ty.caption())
                            .color(if attention {
                                k.c.warning.fg
                            } else {
                                k.c.text_faint
                            }),
                    ),
            );
        }
        pills = pills.child(pill);
    }

    row()
        .key("mao-filters")
        .w_full()
        .px(24.0)
        .pb(10.0)
        .center_y()
        .gap(10.0)
        .child(pills)
        .child(el().grow(1.0))
        .child(
            Button::new(tr_ref(language, "Refresh"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(request_gateway_sync)
                .build(k)
                .key("mao-page-sync"),
        )
}

fn page_empty(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let steps = [
        (
            "1",
            tr_ref(language, "Describe your goal once"),
            tr_ref(
                language,
                "Works for coding, writing, research, or planning. The lead agent works autonomously and delegates subtasks only when helpful.",
            ),
        ),
        (
            "2",
            tr_ref(language, "Independent review loop"),
            tr_ref(
                language,
                "A second agent reviews the output, surfaces high-priority issues clearly, and iterates with you until ready.",
            ),
        ),
        (
            "3",
            tr_ref(language, "Smart pool & quota failover"),
            tr_ref(
                language,
                "Routes across your configured agent pool automatically and switches seamlessly when a model hits its quota limit.",
            ),
        ),
    ];

    let mut cards = row().gap(12.0).flex_wrap().w_full().max_w(860.0);
    for (num, title, desc) in steps {
        cards = cards.child(
            col()
                .grow(1.0)
                .min_w(230.0)
                .max_w(280.0)
                .padding(18.0)
                .gap(10.0)
                .radius(k.radius.lg)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .center_y()
                        .child(
                            el().size(24.0, 24.0)
                                .radius(12.0)
                                .fill(k.c.bg_accent.alpha(0.16))
                                .border(1.0, k.c.bg_accent.alpha(0.45))
                                .center()
                                .child(text(num).font(k.ty.small_medium).color(k.c.text_accent)),
                        )
                        .child(
                            text(title)
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .wrap()
                                .grow(1.0)
                                .min_w(0.0),
                        ),
                )
                .child(
                    text(desc)
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .w_full(),
                ),
        );
    }

    col()
        .key("mao-empty")
        .w_full()
        .h_full()
        .center()
        .padding(28.0)
        .gap(18.0)
        .child(
            el().size(52.0, 52.0)
                .radius(k.radius.xl)
                .fill(k.c.bg_accent.alpha(0.12))
                .border(1.0, k.c.bg_accent.alpha(0.35))
                .center()
                .child(icon(&glyphs::WORKFLOW, 26.0).color(k.c.text_accent)),
        )
        .child(
            text(tr_ref(language, "No collaboration runs yet"))
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
        .child(cards)
        .child(
            Button::new(tr_ref(language, "Start collaborating"))
                .variant(ButtonVariant::Submit)
                .on_press(|s: &mut UiState| {
                    if !s.cfg.ui.mao.enabled {
                        toggle_enabled(s, Slot::Start);
                    }
                    s.go(Mode::Home);
                })
                .build(k)
                .key("mao-empty-cta"),
        )
}

fn page_list(
    s: &UiState,
    k: &Kit,
    groups: &[(&MaoRun, usize)],
    selected_group_key: Option<&str>,
) -> El {
    let language = s.cfg.general.language;
    let now = now_ms();
    let mut rows = col().key("mao-rows").w_full().padding(14.0).gap(6.0);
    for &(run, turn_count) in groups {
        let is_selected = selected_group_key == Some(run.session_group_key());
        let id = run.id.clone();
        let session_title = session_display_title(s, run);
        let lead_name = s.agent_name(&run.coder.agent);
        let accent = phase_color(k, &run.phase);
        let visible_files = run.workspace_files();
        let (adds, dels) = diff_totals(&visible_files);
        let high_count = run.findings.iter().filter(|f| f.severity == "high").count();

        let header = row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(el().size(7.0, 7.0).radius(3.5).fill(accent))
            .child(
                text(session_title)
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(phase_badge_for_run(k, run, language));

        let status_summary = if high_count > 0 && run.needs_attention() {
            format!("{high_count} {}", tr_ref(language, "high priority"))
        } else if run.is_active() {
            let live = inspect_agent_live(
                s,
                k,
                Some(run.coder_asid.as_str()),
                matches!(run.phase, MaoPhase::Coding { .. }),
                language,
            );
            if !run.subtasks.is_empty() {
                let done = run
                    .subtasks
                    .iter()
                    .filter(|t| matches!(t.state.as_str(), "done" | "idle_unconfirmed"))
                    .count();
                format!(
                    "{lead_name} · {} {done}/{}",
                    tr_ref(language, "Subtasks"),
                    run.subtasks.len()
                )
            } else {
                format!("{lead_name} · {}", live.activity_line)
            }
        } else if !visible_files.is_empty() {
            format!(
                "{} {} · +{adds} -{dels}",
                visible_files.len(),
                tr_ref(language, "files")
            )
        } else if let MaoPhase::Failed { error } = &run.phase {
            humanize_failure_reason(run, error, language)
        } else {
            concise_excerpt(&run.goal, 82)
        };

        let status_line = text(clean_one_line(&status_summary))
            .font(k.ty.small)
            .color(if high_count > 0 && run.needs_attention() {
                k.c.danger.fg
            } else if matches!(run.phase, MaoPhase::ChangesRequested { .. }) {
                k.c.warning.fg
            } else {
                k.c.text_muted
            })
            .single_line()
            .truncate()
            .w_full();

        let mut meta_parts = Vec::with_capacity(3);
        if !run.computer.trim().is_empty() {
            meta_parts.push(s.computer_short_name(&run.computer));
        }
        if let Some(dir) = std::path::Path::new(&run.cwd)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
        {
            meta_parts.push(dir);
        }
        if turn_count > 1 {
            meta_parts.push(format!("{turn_count} {}", tr_ref(language, "turns")));
        }
        let meta = row()
            .w_full()
            .gap(6.0)
            .center_y()
            .child(agents::mark(&run.coder.agent, 11.0, s.dark))
            .child(
                text(meta_parts.join(" · "))
                    .font(k.ty.caption())
                    .color(k.c.text_faint)
                    .single_line()
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(
                text(ago(run.updated_ms, now, language))
                    .font(k.ty.caption())
                    .color(k.c.text_faint),
            );

        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        let mut row_card = col()
            .key(format!("mao-row-{}", run.session_group_key()))
            .w_full()
            .px(12.0)
            .py(11.0)
            .gap(5.0)
            .radius(k.radius.lg)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut UiState| {
                s.orchestration.selected_run = Some(id.clone());
                s.orchestration.finding_severity_filter = None;
            })
            .child(header)
            .child(status_line)
            .child(meta);
        if is_selected {
            row_card = row_card.linear_gradient(
                std::f32::consts::FRAC_PI_2,
                [(0.0, c0.alpha(0.18)), (1.0, c1.alpha(0.10))],
            );
        } else {
            row_card = row_card.fill(k.c.layer_01.alpha(0.52));
        }
        rows = rows.child(row_card);
    }
    col()
        .key("mao-list")
        .w(0.0)
        .grow(0.35)
        .min_w(260.0)
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key("mao-list-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(rows)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
}

struct FileDirGroup<'a> {
    dir: String,
    files: Vec<&'a MaoDeliverableFile>,
    additions: usize,
    deletions: usize,
}

fn group_files_by_dir(files: &[MaoDeliverableFile]) -> Vec<FileDirGroup<'_>> {
    let mut order: Vec<String> = Vec::new();
    let mut by_dir: HashMap<String, Vec<&MaoDeliverableFile>> = HashMap::new();
    for file in files {
        let dir = file
            .path
            .rsplit_once('/')
            .map(|(d, _)| format!("{d}/"))
            .unwrap_or_default();
        if !by_dir.contains_key(&dir) {
            order.push(dir.clone());
        }
        by_dir.entry(dir).or_default().push(file);
    }
    order
        .into_iter()
        .filter_map(|dir| {
            let group_files = by_dir.remove(&dir)?;
            let (additions, deletions) = group_files.iter().fold((0usize, 0usize), |(a, d), f| {
                (a.saturating_add(f.additions), d.saturating_add(f.deletions))
            });
            Some(FileDirGroup {
                dir,
                files: group_files,
                additions,
                deletions,
            })
        })
        .collect()
}

fn detail_headline(
    run: &MaoRun,
    lead_name: &str,
    reviewer_name: &str,
    code_task: bool,
    language: Language,
) -> String {
    let high = run.findings.iter().filter(|f| f.severity == "high").count();
    let total = run.findings.len();
    match &run.phase {
        MaoPhase::Coding { round } if *round == 1 => format!(
            "{lead_name} {}",
            tr_ref(language, "is working on your goal.")
        ),
        MaoPhase::Coding { round } => format!(
            "{lead_name} {} (#{round}/{})",
            tr_ref(language, "is applying review feedback"),
            run.max_rounds
        ),
        MaoPhase::Reviewing { round } => format!(
            "{reviewer_name} {} ({round}/{})",
            if code_task {
                tr_ref(language, "is reviewing workspace changes")
            } else {
                tr_ref(language, "is reviewing the deliverable")
            },
            run.max_rounds
        ),
        MaoPhase::Approved { round, .. } => {
            if !run.has_external_review() {
                format!("{} {lead_name}", tr_ref(language, "Completed by"))
            } else if run.skip_review && !code_task {
                format!(
                    "{lead_name} {}",
                    tr_ref(language, "finished directly on the fast path.")
                )
            } else {
                format!(
                    "{} {reviewer_name} (#{round})",
                    tr_ref(language, "Reviewed and approved by")
                )
            }
        }
        MaoPhase::ChangesRequested { .. } => {
            if high > 0 {
                format!(
                    "{high} {} · {} {total}",
                    tr_ref(language, "high-priority issues need your decision"),
                    tr_ref(language, "Total")
                )
            } else if total > 0 {
                format!(
                    "{total} {}",
                    tr_ref(language, "review items need your decision")
                )
            } else {
                tr(
                    language,
                    "Reviewer suggested improvements before finishing.",
                )
            }
        }
        MaoPhase::Failed { error } => {
            if is_reviewer_failure(run, error) && total > 0 {
                format!(
                    "{} · {total} {}",
                    tr_ref(language, "Review interrupted"),
                    tr_ref(language, "earlier findings preserved")
                )
            } else if is_reviewer_failure(run, error) {
                tr(language, "Review interrupted before completion")
            } else {
                tr(language, "Execution paused due to an error")
            }
        }
        MaoPhase::Cancelled => tr(language, "Collaboration stopped."),
    }
}

/// Vertical orchestration pipeline rail: Lead -> (optional parallel Subtasks) -> Reviewer.
/// Replaces rigid 3-pill steppers and oversized empty half-width agent boxes.
fn pipeline_rail(
    s: &UiState,
    k: &Kit,
    run: &MaoRun,
    coder_live: &AgentLiveSnapshot,
    rev_live: &AgentLiveSnapshot,
    language: Language,
) -> El {
    let lead_name = s.agent_name(&run.coder.agent);
    let lead_model = role_model_short(s, &run.coder);
    let rev_name = s.agent_name(&run.reviewer.agent);
    let rev_model = role_model_short(s, &run.reviewer);
    let reviewer_failed =
        matches!(&run.phase, MaoPhase::Failed { error } if is_reviewer_failure(run, error));

    let lead_dot = match &run.phase {
        MaoPhase::Coding { .. } => k.c.text_accent,
        MaoPhase::Failed { .. } if !reviewer_failed => k.c.danger.icon,
        MaoPhase::Cancelled => k.c.text_faint,
        _ => k.c.success.icon,
    };
    let lead_open_asid = (!run.coder_asid.is_empty()
        && !run.coder_asid.starts_with("new-")
        && s.selected.as_deref() != Some(run.coder_asid.as_str()))
    .then(|| run.coder_asid.clone());
    let lead_title = match lead_model {
        Some(m) => format!("{} · {lead_name} · {m}", tr_ref(language, "Shepherd")),
        None => format!("{} · {lead_name}", tr_ref(language, "Shepherd")),
    };
    let lead_computer =
        (!run.computer.trim().is_empty()).then(|| s.computer_short_name(&run.computer));
    let lead_subtitle = if coder_live.status_label == coder_live.activity_line
        || coder_live.activity_line.is_empty()
    {
        coder_live.status_label.clone()
    } else {
        format!("{} · {}", coder_live.status_label, coder_live.activity_line)
    };

    let mut lead_row = row()
        .key("mao-rail-lead")
        .w_full()
        .px(12.0)
        .py(9.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.55))
        .child(el().size(8.0, 8.0).radius(4.0).fill(lead_dot))
        .child(agents::mark(&run.coder.agent, 14.0, s.dark))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(lead_title)
                                .font(k.ty.small_medium)
                                .color(k.c.text_base)
                                .single_line()
                                .truncate(),
                        )
                        .children(lead_computer.map(|comp| {
                            el().px(5.0)
                                .py(1.0)
                                .radius(k.radius.sm)
                                .fill(k.c.text_base.alpha(0.07))
                                .child(
                                    text(comp)
                                        .font(k.ty.caption())
                                        .color(k.c.text_faint)
                                        .single_line(),
                                )
                        })),
                )
                .child(
                    text(lead_subtitle)
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .single_line()
                        .truncate(),
                ),
        );
    if let Some(asid) = lead_open_asid {
        lead_row = lead_row.child(
            Button::new(tr_ref(language, "Open"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| s.open_session(&asid))
                .build(k)
                .key("mao-rail-lead-open"),
        );
    }

    let mut rail = col()
        .key("mao-pipeline-rail")
        .w_full()
        .gap(6.0)
        .child(
            text(tr_ref(language, "Participants"))
                .font(k.ty.caption())
                .color(k.c.text_faint),
        )
        .child(lead_row);

    // Parallel / delegated subtasks indented under Lead when present.
    if !run.subtasks.is_empty() {
        let mut sub_col = col().key("mao-rail-subtasks").w_full().pl(18.0).gap(4.0);
        let coder_parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
            .then_some(run.coder_asid.as_str());
        for (idx, sub) in run.subtasks.iter().enumerate() {
            let sub_dot = match sub.state.as_str() {
                "working" | "dispatching" => k.c.text_accent,
                "done" | "idle_unconfirmed" => k.c.success.icon,
                "waiting" => k.c.warning.icon,
                "failed" => k.c.danger.icon,
                _ => k.c.text_faint,
            };
            let agent_id = sub.agent_id.as_deref().unwrap_or(&run.coder.agent);
            let sub_agent_name = s.agent_name(agent_id);
            let sub_detail = sub
                .progress
                .as_deref()
                .or(sub.summary.as_deref())
                .map(clean_one_line)
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| sub.state.clone());
            let mut sub_row = row()
                .key(format!("mao-rail-sub-{idx}"))
                .w_full()
                .px(10.0)
                .py(7.0)
                .gap(8.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_01.alpha(0.42))
                .child(el().size(6.0, 6.0).radius(3.0).fill(sub_dot))
                .child(agents::mark(agent_id, 12.0, s.dark))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            row()
                                .w_full()
                                .gap(6.0)
                                .center_y()
                                .children(sub.machine.as_deref().filter(|m| !m.is_empty()).map(
                                    |m| {
                                        el().px(5.0)
                                            .py(1.0)
                                            .radius(k.radius.sm)
                                            .fill(k.c.text_base.alpha(0.07))
                                            .child(
                                                text(s.computer_short_name(m))
                                                    .font(k.ty.caption())
                                                    .color(k.c.text_faint)
                                                    .single_line(),
                                            )
                                    },
                                ))
                                .child(
                                    text(format!(
                                        "{} · {sub_agent_name} · {}",
                                        tr_ref(language, "Worker"),
                                        sub.title
                                    ))
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base)
                                    .single_line()
                                    .truncate()
                                    .grow(1.0)
                                    .min_w(0.0),
                                ),
                        )
                        .child(
                            text(sub_detail)
                                .font(k.ty.caption())
                                .color(k.c.text_muted)
                                .single_line()
                                .truncate(),
                        ),
                );
            if let Some(ref sub_asid) = sub.asid {
                if !sub_asid.is_empty() && !sub_asid.starts_with("new-") {
                    let target = sub_asid.clone();
                    let parent = coder_parent.map(str::to_string);
                    let agent_owned = agent_id.to_string();
                    sub_row = sub_row.child(
                        Button::new(tr_ref(language, "Open"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| {
                                s.remember_subagent_context_with_agent(
                                    &target,
                                    parent.as_deref(),
                                    Some(agent_owned.as_str()),
                                );
                                if let Some(ref p) = parent {
                                    s.open_detail(p, &target);
                                } else {
                                    s.open_session(&target);
                                }
                            })
                            .build(k)
                            .key(format!("mao-rail-sub-open-{idx}")),
                    );
                }
            }
            sub_col = sub_col.child(sub_row);
        }
        rail = rail.child(sub_col);
    }

    // Reviewer node: ONLY shown when an external Reviewer actually runs or `auto_review` is enabled.
    if run.has_external_review() {
        let reviewer_started = run.reviewer_asid.is_some()
            || matches!(
                run.phase,
                MaoPhase::Reviewing { .. }
                    | MaoPhase::ChangesRequested { .. }
                    | MaoPhase::Approved { .. }
            )
            || reviewer_failed;
        let rev_title = match rev_model {
            Some(m) => format!("{} · {rev_name} · {m}", tr_ref(language, "Reviewer")),
            None => format!("{} · {rev_name}", tr_ref(language, "Reviewer")),
        };
        if !reviewer_started {
            rail = rail.child(
                row()
                    .key("mao-rail-reviewer-next")
                    .w_full()
                    .px(12.0)
                    .py(7.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01.alpha(0.30))
                    .child(el().size(7.0, 7.0).radius(3.5).border(1.0, k.c.text_faint))
                    .child(agents::mark(&run.reviewer.agent, 12.0, s.dark))
                    .child(
                        text(if run.skip_review {
                            format!(
                                "{rev_title} · {}",
                                tr_ref(language, "Skipped for lightweight query")
                            )
                        } else {
                            format!(
                                "{rev_title} · {} {}R",
                                tr_ref(language, "Next · max"),
                                run.max_rounds
                            )
                        })
                        .font(k.ty.caption())
                        .color(k.c.text_faint)
                        .single_line()
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                    ),
            );
        } else if !(run.skip_review && run.reviewer_asid.is_none() && run.files.is_empty()) {
            let rev_dot = match &run.phase {
                MaoPhase::Reviewing { .. } => k.c.text_accent,
                MaoPhase::Approved { .. } => k.c.success.icon,
                MaoPhase::ChangesRequested { .. } => k.c.warning.icon,
                MaoPhase::Failed { .. } if reviewer_failed => k.c.danger.icon,
                _ => k.c.text_faint,
            };
            let rev_subtitle = if matches!(run.phase, MaoPhase::Reviewing { .. }) {
                format!("{} · {}", rev_live.status_label, rev_live.activity_line)
            } else if !run.findings.is_empty() {
                format!(
                    "{} {} · {}",
                    run.findings.len(),
                    tr_ref(language, "issues"),
                    phase_summary_line(run, &lead_name, &rev_name, language)
                )
            } else {
                phase_summary_line(run, &lead_name, &rev_name, language)
            };
            let mut rev_row = row()
                .key("mao-rail-reviewer")
                .w_full()
                .px(12.0)
                .py(9.0)
                .gap(10.0)
                .center_y()
                .radius(k.radius.lg)
                .fill(k.c.layer_01.alpha(0.55))
                .child(el().size(8.0, 8.0).radius(4.0).fill(rev_dot))
                .child(agents::mark(&run.reviewer.agent, 14.0, s.dark))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(rev_title)
                                .font(k.ty.small_medium)
                                .color(k.c.text_base)
                                .single_line()
                                .truncate(),
                        )
                        .child(
                            text(clean_one_line(&rev_subtitle))
                                .font(k.ty.caption())
                                .color(k.c.text_muted)
                                .single_line()
                                .truncate(),
                        ),
                );
            if let Some(ref rev_asid) = run.reviewer_asid {
                if !rev_asid.is_empty() && !rev_asid.starts_with("new-") {
                    let target = rev_asid.clone();
                    let parent = (!run.coder_asid.is_empty()
                        && !run.coder_asid.starts_with("new-")
                        && run.coder_asid != target)
                        .then(|| run.coder_asid.clone());
                    let rev_agent = run.reviewer.agent.clone();
                    rev_row = rev_row.child(
                        Button::new(tr_ref(language, "Open"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| {
                                s.remember_subagent_context_with_agent(
                                    &target,
                                    parent.as_deref(),
                                    (!rev_agent.is_empty()).then_some(rev_agent.as_str()),
                                );
                                if let Some(ref p) = parent {
                                    s.open_detail(p, &target);
                                } else {
                                    s.open_session(&target);
                                }
                            })
                            .build(k)
                            .key("mao-rail-rev-open"),
                    );
                }
            }
            rail = rail.child(rev_row);
        }
    }

    rail
}

fn page_detail(s: &UiState, k: &Kit, run: &MaoRun) -> El {
    let body = run_inspector(s, k, run, false);
    col()
        .key(format!("mao-detail-{}", run.id))
        .w(0.0)
        .grow(0.65)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key("mao-detail-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(body)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
}

fn run_inspector(s: &UiState, k: &Kit, run: &MaoRun, compact: bool) -> El {
    let language = s.cfg.general.language;
    let now = now_ms();
    let code_task = is_code_task(run);
    let lead_name = s.agent_name(&run.coder.agent);
    let reviewer_name = s.agent_name(&run.reviewer.agent);
    let session_title = session_display_title(s, run);
    let coder_live = inspect_agent_live(
        s,
        k,
        Some(run.coder_asid.as_str()),
        matches!(run.phase, MaoPhase::Coding { .. }),
        language,
    );
    let rev_live = inspect_agent_live(
        s,
        k,
        run.reviewer_asid.as_deref(),
        matches!(run.phase, MaoPhase::Reviewing { .. }),
        language,
    );
    let actionable = matches!(
        run.phase,
        MaoPhase::ChangesRequested { .. } | MaoPhase::Failed { .. }
    );
    let diff_target = (!run.coder_asid.starts_with("new-")).then(|| run.coder_asid.clone());

    // Compact turn navigator (replaces cluttered multi-row grey turn pills).
    let session_turns = s.orchestration.turns_for_group(run.session_group_key());
    let group_key = run.session_group_key().to_string();
    let turns_open = s.orchestration.expanded_turns.contains(&group_key);
    let turn_pos = session_turns
        .iter()
        .position(|t| t.id == run.id)
        .unwrap_or(0);
    let turn_nav = (session_turns.len() > 1).then(|| {
        let total = session_turns.len();
        let display_num = total.saturating_sub(turn_pos);
        let prev_id = session_turns.get(turn_pos + 1).map(|t| t.id.clone());
        let next_id = turn_pos
            .checked_sub(1)
            .and_then(|i| session_turns.get(i))
            .map(|t| t.id.clone());
        let gk = group_key.clone();
        row()
            .key("mao-turn-nav")
            .gap(4.0)
            .center_y()
            .child(
                Button::new("‹")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .disabled(prev_id.is_none())
                    .on_press(move |s: &mut UiState| {
                        if let Some(id) = prev_id.clone() {
                            s.orchestration.selected_run = Some(id);
                            s.orchestration.finding_severity_filter = None;
                        }
                    })
                    .build(k)
                    .key("mao-turn-prev"),
            )
            .child(
                Button::new(format!(
                    "{} {display_num}/{total} {}",
                    tr_ref(language, "Turn"),
                    if turns_open { "▴" } else { "▾" }
                ))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| toggle_turns_expanded(s, &gk))
                .build(k)
                .key("mao-turn-toggle"),
            )
            .child(
                Button::new("›")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .disabled(next_id.is_none())
                    .on_press(move |s: &mut UiState| {
                        if let Some(id) = next_id.clone() {
                            s.orchestration.selected_run = Some(id);
                            s.orchestration.finding_severity_filter = None;
                        }
                    })
                    .build(k)
                    .key("mao-turn-next"),
            )
    });

    let turn_drawer = (session_turns.len() > 1 && turns_open).then(|| {
        let total = session_turns.len();
        let mut drawer = col()
            .key("mao-turn-drawer")
            .w_full()
            .padding(8.0)
            .gap(4.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01.alpha(0.65));
        for (idx, item) in session_turns.iter().take(10).enumerate() {
            let active = item.id == run.id;
            let id = item.id.clone();
            let gk = group_key.clone();
            let num = total.saturating_sub(idx);
            drawer = drawer.child(
                row()
                    .key(format!("mao-turn-pick-{idx}-{}", item.id))
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if active {
                        k.c.bg_accent.alpha(0.14)
                    } else {
                        k.c.layer_02.alpha(0.45)
                    })
                    .on_press(move |s: &mut UiState| {
                        s.orchestration.selected_run = Some(id.clone());
                        s.orchestration.finding_severity_filter = None;
                        s.orchestration.expanded_turns.remove(&gk);
                    })
                    .child(
                        text(format!("#{num}"))
                            .font(k.ty.small_medium)
                            .color(if active {
                                k.c.text_accent
                            } else {
                                k.c.text_faint
                            })
                            .single_line(),
                    )
                    .child(
                        text(concise_excerpt(&item.goal, 76))
                            .font(k.ty.small)
                            .color(k.c.text_base)
                            .single_line()
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(phase_badge_for_run(k, item, language))
                    .child(
                        text(ago(item.updated_ms, now, language))
                            .font(k.ty.small)
                            .color(k.c.text_faint)
                            .single_line(),
                    ),
            );
        }
        drawer
    });

    // Top detail header: session title + turn nav + optional Overview jump in compact Dock window.
    let detail_header = col()
        .key("mao-detail-header")
        .w_full()
        .gap(8.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(
                    text(session_title)
                        .font(TextStyle {
                            size: if compact { 15.0 } else { 18.0 },
                            line_height: if compact { 20.0 } else { 24.0 },
                            ..k.ty.ui_medium
                        })
                        .color(k.c.text_base)
                        .truncate()
                        .grow(1.0)
                        .min_w(120.0),
                )
                .children(turn_nav)
                .children(compact.then(|| {
                    Button::new(format!("{} ↗", tr_ref(language, "Overview")))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut UiState| {
                            s.switch_plugin_surface("mao", crate::plugin::PluginSlot::Page)
                        })
                        .build(k)
                        .key("mao-win-full")
                })),
        )
        .children(turn_drawer);

    // Layer 1: Clean borderless Status & Decision Hero Card (goal shown ONCE here).
    let (hero_wash, hero_ink) = match &run.phase {
        MaoPhase::Approved { .. } => (
            k.c.layer_01.mix(k.c.success.icon, 0.08).alpha(0.75),
            k.c.success.fg,
        ),
        MaoPhase::Coding { .. } | MaoPhase::Reviewing { .. } => (
            k.c.layer_01.mix(k.c.bg_accent, 0.08).alpha(0.75),
            k.c.text_base,
        ),
        MaoPhase::ChangesRequested { .. } => (
            k.c.layer_01.mix(k.c.warning.icon, 0.10).alpha(0.80),
            k.c.warning.fg,
        ),
        MaoPhase::Failed { .. } => (
            k.c.layer_01.mix(k.c.danger.icon, 0.09).alpha(0.80),
            k.c.danger.fg,
        ),
        MaoPhase::Cancelled => (k.c.layer_01.alpha(0.55), k.c.text_muted),
    };
    let excluded = s.orchestration.excluded_findings.get(&run.id);
    let selected_findings_count = run
        .findings
        .iter()
        .enumerate()
        .filter(|(idx, _)| excluded.is_none_or(|ex| !ex.contains(idx)))
        .count();

    let visible_files = run.workspace_files();
    let mut hero_actions = row().w_full().gap(6.0).center_y().flex_wrap();
    let mut has_hero_actions = false;
    if actionable {
        has_hero_actions = true;
        let id_rework = run.id.clone();
        let id_approve = run.id.clone();
        let fix_label = if !run.findings.is_empty() && selected_findings_count > 0 {
            format!(
                "{} ({selected_findings_count})",
                tr_ref(language, "Fix selected issues")
            )
        } else if matches!(run.phase, MaoPhase::Failed { .. }) {
            tr(language, "Retry round")
        } else {
            tr(language, "Continue rework")
        };
        hero_actions = hero_actions
            .child(
                Button::new(fix_label)
                    .variant(ButtonVariant::Submit)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| continue_rework(s, &id_rework))
                    .build(k)
                    .key("mao-detail-rework"),
            )
            .child(
                Button::new(tr_ref(language, "Accept & finish"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| mark_approved(s, &id_approve))
                    .build(k)
                    .key("mao-detail-approve"),
            );
    } else if run.is_active() {
        has_hero_actions = true;
        let active_target =
            if matches!(run.phase, MaoPhase::Reviewing { .. }) || rev_live.waiting_attention {
                run.reviewer_asid
                    .clone()
                    .filter(|id| !id.is_empty() && !id.starts_with("new-"))
                    .or_else(|| diff_target.clone())
            } else {
                diff_target.clone()
            };
        if let Some(target) = active_target {
            if s.selected.as_deref() != Some(target.as_str())
                || coder_live.waiting_attention
                || rev_live.waiting_attention
            {
                hero_actions = hero_actions.child(
                    Button::new(
                        if coder_live.waiting_attention || rev_live.waiting_attention {
                            tr_ref(language, "Review action")
                        } else {
                            tr_ref(language, "Open live session")
                        },
                    )
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| s.open_session(&target))
                    .build(k)
                    .key("mao-detail-open-live"),
                );
            }
        }
        let id_stop = run.id.clone();
        hero_actions = hero_actions.child(
            Button::new(tr_ref(language, "Stop"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| cancel_run(s, &id_stop))
                .build(k)
                .key("mao-detail-stop"),
        );
    }

    if !run.is_active() && code_task && !visible_files.is_empty() {
        if let Some(ref target) = diff_target {
            has_hero_actions = true;
            let audit_target = target.clone();
            hero_actions = hero_actions.child(
                Button::new(tr_ref(language, "Independent review"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .help(tr(language, "Audit changes with configured Reviewer"))
                    .on_press(move |s: &mut UiState| audit_session(s, &audit_target, None))
                    .build(k)
                    .key("mao-detail-audit"),
            );
        }
    }
    if code_task && !visible_files.is_empty() {
        if let Some(ref target) = diff_target {
            has_hero_actions = true;
            let t = target.clone();
            hero_actions = hero_actions.child(
                Button::new(format!(
                    "{} ({})",
                    tr_ref(language, "View diff"),
                    visible_files.len()
                ))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| open_run_diff(s, &t))
                .build(k)
                .key("mao-detail-diff"),
            );
        }
    }
    if run.id.starts_with("o_") && !run.advisor_running {
        has_hero_actions = true;
        let id_adv = run.id.clone();
        hero_actions = hero_actions.child(
            Button::new(tr_ref(language, "Ask Advisor"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| ask_gateway_advisor(s, &id_adv, None))
                .build(k)
                .key("mao-detail-advisor"),
        );
    }
    if !run.is_active() {
        if let Some(ref target) = diff_target {
            if s.selected.as_deref() != Some(target.as_str()) {
                has_hero_actions = true;
                let t = target.clone();
                hero_actions = hero_actions.child(
                    Button::new(tr_ref(language, "Enter session"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| s.open_session(&t))
                        .build(k)
                        .key("mao-detail-open-session"),
                );
            }
        }
    }

    let failure_guidance = match &run.phase {
        MaoPhase::Failed { error } => Some(humanize_failure_reason(run, error, language)),
        MaoPhase::ChangesRequested { feedback, .. } if !feedback.trim().is_empty() => {
            Some(concise_excerpt(&clean_one_line(feedback), 240))
        }
        _ => None,
    };

    let guidance_input = actionable.then(|| {
        let note_run_edit = run.id.clone();
        let note_run_submit = run.id.clone();
        TextInput::new(&s.orchestration.rework_note)
            .placeholder(tr_ref(
                language,
                "Optional guidance for the next round (e.g. only fix high-priority items)…",
            ))
            .width(None)
            .on_edit(move |s: &mut UiState| {
                s.orchestration.rework_note_run = Some(note_run_edit.clone());
                &mut s.orchestration.rework_note
            })
            .on_submit(move |s: &mut UiState, _: &mut Tx| {
                s.orchestration.rework_note_run = Some(note_run_submit.clone());
                continue_rework(s, &note_run_submit);
            })
            .build(k)
            .key("mao-detail-rework-note")
            .w_full()
    });

    let elapsed_label = if run.is_active() {
        format_elapsed_short(run.created_ms, now)
    } else {
        Some(ago(run.updated_ms, now, language))
    };

    let goal_one_line = clean_one_line(&run.goal);
    let hero_card = col()
        .key("mao-decision-card")
        .w_full()
        .padding(if compact { 12.0 } else { 15.0 })
        .gap(8.0)
        .radius(k.radius.lg)
        .fill(hero_wash)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(phase_badge_for_run(k, run, language))
                .child(
                    text(detail_headline(
                        run,
                        &lead_name,
                        &reviewer_name,
                        code_task,
                        language,
                    ))
                    .font(k.ty.ui_medium)
                    .color(hero_ink)
                    .wrap()
                    .grow(1.0)
                    .min_w(120.0),
                )
                .children(elapsed_label.map(|t| {
                    text(t)
                        .font(k.ty.caption())
                        .color(k.c.text_faint)
                        .single_line()
                })),
        )
        .children((!goal_one_line.is_empty()).then(|| {
            text(format!("{}: {goal_one_line}", tr_ref(language, "Goal")))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line()
                .truncate()
                .w_full()
        }))
        .children(failure_guidance.map(|msg| {
            text(msg)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .w_full()
        }))
        .children(guidance_input)
        .children(has_hero_actions.then_some(hero_actions));

    // Layer 2: Interactive Issues & Review Findings (promoted ABOVE files!).
    let findings_section = (!run.findings.is_empty()).then(|| {
        let high_n = run.findings.iter().filter(|f| f.severity == "high").count();
        let med_n = run
            .findings
            .iter()
            .filter(|f| f.severity != "high" && f.severity != "low")
            .count();
        let low_n = run.findings.iter().filter(|f| f.severity == "low").count();
        let active_sev = s.orchestration.finding_severity_filter;

        let mut sev_filters = row().gap(4.0).center_y().flex_wrap();
        let sev_choices: [(Option<&'static str>, String); 4] = [
            (
                None,
                format!("{} ({})", tr_ref(language, "All"), run.findings.len()),
            ),
            (
                Some("high"),
                format!("{} ({high_n})", tr_ref(language, "High")),
            ),
            (
                Some("medium"),
                format!("{} ({med_n})", tr_ref(language, "Medium")),
            ),
            (
                Some("low"),
                format!("{} ({low_n})", tr_ref(language, "Low")),
            ),
        ];
        for (sev_key, label) in sev_choices {
            if sev_key == Some("high") && high_n == 0 {
                continue;
            }
            if sev_key == Some("medium") && med_n == 0 {
                continue;
            }
            if sev_key == Some("low") && low_n == 0 {
                continue;
            }
            let is_on = active_sev == sev_key;
            sev_filters = sev_filters.child(
                Button::new(label)
                    .variant(if is_on {
                        ButtonVariant::Neutral
                    } else {
                        ButtonVariant::GhostMuted
                    })
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.orchestration.finding_severity_filter = sev_key;
                    })
                    .build(k)
                    .key(format!("mao-sev-filter-{}", sev_key.unwrap_or("all"))),
            );
        }

        let quick_select = (actionable && run.findings.len() > 1).then(|| {
            let rid_high = run.id.clone();
            let rid_all = run.id.clone();
            row()
                .gap(4.0)
                .center_y()
                .children((high_n > 0 && high_n < run.findings.len()).then(|| {
                    Button::new(tr_ref(language, "High only"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| select_high_findings_only(s, &rid_high))
                        .build(k)
                        .key("mao-findings-high-only")
                }))
                .child(
                    Button::new(tr_ref(language, "Select all"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| select_all_findings(s, &rid_all))
                        .build(k)
                        .key("mao-findings-select-all"),
                )
        });

        let mut box_col = col()
            .key("mao-findings-box")
            .w_full()
            .padding(14.0)
            .gap(8.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .flex_wrap()
                    .child(
                        text(tr_ref(language, "Review findings"))
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                    )
                    .child(sev_filters)
                    .child(el().grow(1.0))
                    .children(quick_select),
            );

        let expanded_set = s.orchestration.expanded_findings.get(&run.id);
        for (idx, finding) in run.findings.iter().enumerate() {
            let sev_bucket = match finding.severity.as_str() {
                "high" => "high",
                "low" => "low",
                _ => "medium",
            };
            if active_sev.is_some_and(|want| want != sev_bucket) {
                continue;
            }
            let is_checked = excluded.is_none_or(|ex| !ex.contains(&idx));
            let is_expanded = expanded_set.is_some_and(|set| set.contains(&idx));
            let long_msg = finding.message.chars().count() > 190;
            let shown_msg = if long_msg && !is_expanded {
                concise_excerpt(&finding.message, 190)
            } else {
                finding.message.clone()
            };
            let (sev_fill, sev_border, sev_ink, sev_label) = match sev_bucket {
                "high" => (
                    k.c.danger.icon.alpha(0.14),
                    k.c.danger.icon.alpha(0.42),
                    k.c.danger.fg,
                    tr_ref(language, "High"),
                ),
                "low" => (
                    k.c.info.icon.alpha(0.12),
                    k.c.info.icon.alpha(0.32),
                    k.c.text_muted,
                    tr_ref(language, "Low"),
                ),
                _ => (
                    k.c.warning.icon.alpha(0.14),
                    k.c.warning.icon.alpha(0.42),
                    k.c.warning.fg,
                    tr_ref(language, "Medium"),
                ),
            };
            let sev_badge = el()
                .px(6.0)
                .py(1.0)
                .radius(k.radius.sm)
                .fill(sev_fill)
                .border(1.0, sev_border)
                .child(
                    text(sev_label)
                        .font(k.ty.small_medium)
                        .color(sev_ink)
                        .single_line(),
                );

            let rid_toggle = run.id.clone();
            let rid_expand = run.id.clone();
            let mut top_row = row().w_full().gap(8.0).center_y();
            if actionable {
                top_row = top_row.child(
                    el().key(format!("mao-finding-chk-{idx}"))
                        .px(4.0)
                        .py(2.0)
                        .radius(k.radius.sm)
                        .on_press(move |s: &mut UiState| {
                            toggle_finding_selected(s, &rid_toggle, idx)
                        })
                        .child(
                            text(if is_checked { "☑" } else { "☐" })
                                .font(k.ty.ui_medium)
                                .color(if is_checked {
                                    k.c.text_accent
                                } else {
                                    k.c.text_faint
                                }),
                        ),
                );
            }
            top_row = top_row.child(sev_badge).child(
                text(finding.location.clone())
                    .font(if code_task {
                        k.ty.mono
                    } else {
                        k.ty.small_medium
                    })
                    .color(if is_checked || !actionable {
                        k.c.text_base
                    } else {
                        k.c.text_faint
                    })
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            );
            if code_task {
                if let Some(ref target) = diff_target {
                    let t = target.clone();
                    top_row = top_row.child(
                        Button::new(tr_ref(language, "Diff"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| open_run_diff(s, &t))
                            .build(k)
                            .key(format!("mao-finding-diff-{idx}")),
                    );
                }
            }

            let mut item_col = col()
                .key(format!("mao-finding-{idx}"))
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(4.0)
                .radius(k.radius.md)
                .fill(if is_checked || !actionable {
                    k.c.layer_02
                } else {
                    k.c.layer_02.alpha(0.45)
                })
                .border(
                    1.0,
                    if is_checked && sev_bucket == "high" && actionable {
                        k.c.danger.icon.alpha(0.24)
                    } else {
                        k.c.border_weak.alpha(0.45)
                    },
                )
                .child(top_row)
                .child(
                    text(shown_msg)
                        .font(k.ty.small)
                        .color(if is_checked || !actionable {
                            k.c.text_muted
                        } else {
                            k.c.text_faint
                        })
                        .wrap()
                        .w_full(),
                );
            if long_msg {
                item_col = item_col.child(
                    row().w_full().child(
                        Button::new(if is_expanded {
                            tr_ref(language, "Show less")
                        } else {
                            tr_ref(language, "Show full detail")
                        })
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            toggle_finding_expanded(s, &rid_expand, idx)
                        })
                        .build(k)
                        .key(format!("mao-finding-more-{idx}")),
                    ),
                );
            }
            box_col = box_col.child(item_col);
        }
        box_col
    });

    // Layer 3: Deliverables (directory-grouped workspace changes + clean outcome summaries).
    let files_box = (code_task && !visible_files.is_empty()).then(|| {
        let repo_count = run.base_commits.len();
        let (adds, dels) = diff_totals(&visible_files);
        let groups = group_files_by_dir(&visible_files);
        let expanded_dirs = s.orchestration.expanded_file_groups.get(&run.id);

        let mut box_col = col()
            .key("mao-files-box")
            .w_full()
            .padding(14.0)
            .gap(6.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(format!(
                            "{} ({})",
                            tr_ref(language, "Workspace changes"),
                            visible_files.len()
                        ))
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .grow(1.0),
                    )
                    .children((repo_count > 1).then(|| {
                        Badge::new(format!("{repo_count} {}", tr_ref(language, "repos")))
                            .variant(BadgeVariant::Subtle)
                            .build(k)
                    }))
                    .child(
                        text(format!("+{adds}"))
                            .font(k.ty.small_medium)
                            .color(k.c.success.fg),
                    )
                    .child(
                        text(format!("-{dels}"))
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg),
                    ),
            );

        for (gidx, group) in groups.into_iter().enumerate() {
            let should_collapse = group.files.len() >= 4 && !group.dir.is_empty();
            let dir_open =
                !should_collapse || expanded_dirs.is_some_and(|set| set.contains(&group.dir));
            if should_collapse {
                let rid = run.id.clone();
                let dir_key = group.dir.clone();
                box_col = box_col.child(
                    row()
                        .key(format!("mao-file-dir-{gidx}"))
                        .w_full()
                        .px(8.0)
                        .py(6.0)
                        .gap(8.0)
                        .center_y()
                        .radius(k.radius.sm)
                        .fill(k.c.layer_02)
                        .on_press(move |s: &mut UiState| toggle_file_group(s, &rid, &dir_key))
                        .child(
                            text(if dir_open { "▾" } else { "▸" })
                                .font(k.ty.small_medium)
                                .color(k.c.text_muted),
                        )
                        .child(
                            text(group.dir.clone())
                                .font(k.ty.mono)
                                .color(k.c.text_base)
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            Badge::new(format!(
                                "{} {}",
                                group.files.len(),
                                tr_ref(language, "files")
                            ))
                            .variant(BadgeVariant::Subtle)
                            .build(k),
                        )
                        .child(
                            text(format!("+{}", group.additions))
                                .font(k.ty.small_medium)
                                .color(k.c.success.fg),
                        )
                        .child(
                            text(format!("-{}", group.deletions))
                                .font(k.ty.small_medium)
                                .color(k.c.danger.fg),
                        ),
                );
            }
            if dir_open {
                for (fidx, file) in group.files.iter().enumerate() {
                    let mut frow = row()
                        .key(format!("mao-file-{gidx}-{fidx}"))
                        .w_full()
                        .pl(if should_collapse { 22.0 } else { 4.0 })
                        .pr(4.0)
                        .py(3.0)
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(file.path.clone())
                                .font(k.ty.mono)
                                .color(k.c.text_base)
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            text(format!("+{}", file.additions))
                                .font(k.ty.small_medium)
                                .color(k.c.success.fg),
                        )
                        .child(
                            text(format!("-{}", file.deletions))
                                .font(k.ty.small_medium)
                                .color(k.c.danger.fg),
                        );
                    if let Some(ref target) = diff_target {
                        let target = target.clone();
                        frow = frow.on_press(move |s: &mut UiState| open_run_diff(s, &target));
                    }
                    box_col = box_col.child(frow);
                }
            }
        }
        box_col
    });

    let has_lead_summary = !run.coder_summary.trim().is_empty();
    let clean_rev_summary = run.clean_review_summary();
    let has_review_summary = run.has_external_review()
        && !clean_rev_summary.is_empty()
        && !matches!(&run.phase, MaoPhase::Failed { error } if clean_rev_summary == error.trim());
    let summaries_row = (has_lead_summary || has_review_summary).then(|| {
        let mut container = if compact {
            col().key("mao-summaries").w_full().gap(8.0)
        } else {
            row().key("mao-summaries").w_full().gap(10.0).flex_wrap()
        };
        if has_lead_summary {
            let lead_md = full_or_saved_coder_summary(s, run);
            container = container.child(
                col()
                    .key("mao-coder-summary-card")
                    .grow(1.0)
                    .min_w(if compact { 0.0 } else { 220.0 })
                    .w_full()
                    .padding(14.0)
                    .gap(8.0)
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .child(
                        text(tr_ref(language, "Summary"))
                            .font(k.ty.small_medium)
                            .color(k.c.text_faint),
                    )
                    .child(mao_summary_markdown(
                        k,
                        &format!("mao-coder-summary-md-{}", run.id),
                        &lead_md,
                    )),
            );
        }
        if has_review_summary {
            container = container.child(
                col()
                    .key("mao-review-summary-card")
                    .grow(1.0)
                    .min_w(if compact { 0.0 } else { 220.0 })
                    .w_full()
                    .padding(14.0)
                    .gap(8.0)
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .child(
                        text(tr_ref(language, "Review summary"))
                            .font(k.ty.small_medium)
                            .color(k.c.text_faint),
                    )
                    .child(mao_summary_markdown(
                        k,
                        &format!("mao-review-summary-md-{}", run.id),
                        clean_rev_summary,
                    )),
            );
        }
        container
    });

    // Layer 4: Collapsible Execution & Routing Details (Developer X-Ray).
    let trace_open = details_expanded(s, run);
    let rid_trace = run.id.clone();
    let mut trace_agent_trail = row()
        .gap(5.0)
        .center_y()
        .child(agents::mark(&run.coder.agent, 12.0, s.dark))
        .child(
            text(lead_name.clone())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        );
    if run.has_external_review() {
        trace_agent_trail = trace_agent_trail
            .child(text("→").font(k.ty.small).color(k.c.text_faint))
            .child(agents::mark(&run.reviewer.agent, 12.0, s.dark))
            .child(
                text(reviewer_name.clone())
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .single_line(),
            );
    }
    let trace_header = row()
        .key("mao-trace-toggle")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .on_press(move |s: &mut UiState| toggle_details_expanded(s, &rid_trace, trace_open))
        .child(
            text(if trace_open { "▾" } else { "▸" })
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(
            text(tr_ref(language, "Routing & step log"))
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(trace_agent_trail)
        .children((!run.subtasks.is_empty()).then(|| {
            Badge::new(format!(
                "{} {}",
                run.subtasks.len(),
                tr_ref(language, "Delegated subtasks")
            ))
            .variant(BadgeVariant::Subtle)
            .build(k)
        }))
        .child(el().grow(1.0))
        .child(
            text(if trace_open {
                tr_ref(language, "Hide details")
            } else {
                tr_ref(language, "Show details")
            })
            .font(k.ty.small)
            .color(k.c.text_faint),
        );

    let mut trace_box = col()
        .key("mao-trace-box")
        .w_full()
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.45))
        .child(trace_header);

    if trace_open {
        let route_panel = run.route_decision.as_ref().and_then(|rd| {
            if rd.reason.is_empty() && rd.candidates.is_empty() {
                return None;
            }
            let mut box_col = col()
                .key("mao-detail-route")
                .w_full()
                .padding(10.0)
                .gap(6.0)
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(0.50));
            if !rd.reason.is_empty() {
                box_col = box_col.child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .children(route_badge_el(k, rd, language))
                        .child(
                            text(format!(
                                "{} ({}ms)",
                                clean_one_line(&rd.reason),
                                rd.latency_ms
                            ))
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                        ),
                );
            }
            if let Some(strip) = candidate_health_strip(s, k, &rd.candidates, "detail") {
                box_col = box_col.child(strip);
            }
            Some(box_col)
        });

        let mut steps_col = col().w_full().gap(4.0);
        let coder_parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
            .then_some(run.coder_asid.as_str());
        for (idx, step) in run.steps.iter().enumerate() {
            // Avoid echoing the full user goal verbatim inside the step log.
            let mut trimmed_step = step.clone();
            if clean_one_line(&trimmed_step.detail) == clean_one_line(&run.goal) {
                trimmed_step.detail.clear();
            }
            steps_col = steps_col.child(step_row(k, idx, &trimmed_step, coder_parent));
        }

        let raw_error_box = match &run.phase {
            MaoPhase::Failed { error } if !error.trim().is_empty() => Some(
                col()
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(3.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_02.alpha(0.60))
                    .child(
                        text(tr_ref(language, "Technical detail"))
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg),
                    )
                    .child(
                        text(error.clone())
                            .font(k.ty.mono)
                            .color(k.c.text_muted)
                            .wrap()
                            .w_full(),
                    ),
            ),
            _ => None,
        };

        let trace_body = col()
            .w_full()
            .px(12.0)
            .pb(12.0)
            .pt(2.0)
            .gap(10.0)
            .children(route_panel)
            .children(raw_error_box)
            .children((!run.steps.is_empty()).then(|| {
                col()
                    .w_full()
                    .gap(5.0)
                    .child(
                        text(tr_ref(language, "Pipeline timeline"))
                            .font(k.ty.caption())
                            .color(k.c.text_faint),
                    )
                    .child(steps_col)
            }));
        trace_box = trace_box.child(trace_body);
    }

    let rail = pipeline_rail(s, k, run, &coder_live, &rev_live, language);

    col()
        .key(format!("mao-detail-body-{}", run.id))
        .w_full()
        .padding(if compact { 12.0 } else { 20.0 })
        .gap(if compact { 10.0 } else { 14.0 })
        .child(detail_header)
        .child(hero_card)
        .child(rail)
        .children(summaries_row)
        .children(advisor_box_el(s, k, run, language, "detail"))
        .children(findings_section)
        .children(files_box)
        .child(trace_box)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolTier {
    Shepherd,
    Worker,
}

impl PoolTier {
    fn slice(self, prefs: &MaoPrefs) -> &[MaoRoleConfig] {
        match self {
            Self::Shepherd => &prefs.shepherd_pool,
            Self::Worker => &prefs.agent_pool,
        }
    }

    fn vec_mut(self, prefs: &mut MaoPrefs) -> &mut Vec<MaoRoleConfig> {
        match self {
            Self::Shepherd => &mut prefs.shepherd_pool,
            Self::Worker => &mut prefs.agent_pool,
        }
    }

    fn menu_variant(self) -> OpenMenu {
        match self {
            Self::Shepherd => OpenMenu::MaoShepherdPoolAdd,
            Self::Worker => OpenMenu::MaoPoolAdd,
        }
    }

    fn key_prefix(self) -> &'static str {
        match self {
            Self::Shepherd => "settings-mao-shepherd-pool",
            Self::Worker => "settings-mao-pool",
        }
    }
}

fn add_tier_pool_entry(s: &mut UiState, tier: PoolTier, entry: MaoRoleConfig) {
    let mut next = s.cfg.ui.mao.clone();
    let list = tier.vec_mut(&mut next);
    let already_exists = list.iter().any(|item| {
        item.agent == entry.agent && item.model == entry.model && item.machine == entry.machine
    });
    if !already_exists && list.len() < 12 {
        list.push(entry);
        save_mao_prefs(s, next);
    }
    s.menu = None;
}

fn import_connected_agents_to_pool(s: &mut UiState) {
    let candidates: Vec<String> = usable_agents(s).into_iter().map(|a| a.id).collect();
    if candidates.is_empty() {
        return;
    }
    let mut next = s.cfg.ui.mao.clone();
    for id in candidates {
        if next.agent_pool.len() >= 12 {
            break;
        }
        if !next.agent_pool.iter().any(|item| item.agent == id) {
            next.agent_pool.push(MaoRoleConfig {
                agent: id,
                model: None,
                machine: None,
            });
        }
    }
    save_mao_prefs(s, next);
}

/// Intelligently builds the two-tier `shepherd_pool` (strong lead & self-review)
/// and `agent_pool` (fast worker & linked fleet) from connected healthy agents,
/// live quota telemetry, and model catalogs.
pub fn apply_recommended_shepherd_pools(s: &mut UiState) {
    let usable = usable_agents(s);
    if usable.is_empty() {
        return;
    }
    let is_healthy_for = |agent_id: &str, min_pct: f64| -> bool {
        if !usable.iter().any(|a| a.id.eq_ignore_ascii_case(agent_id)) {
            return false;
        }
        if agent_limits_exhausted(s, agent_id, None).is_some() {
            return false;
        }
        match agent_min_remaining_pct(s, agent_id, None) {
            Some(pct) => pct >= min_pct,
            None => true,
        }
    };

    let mut shepherd_pool: Vec<MaoRoleConfig> = Vec::new();
    for candidate in ["antigravity", "codex", "claude", "deepseek", "pi"] {
        if !is_healthy_for(candidate, 10.0) || shepherd_pool.len() >= 6 {
            continue;
        }
        let model = preferred_strong_reviewer_model(s, candidate);
        shepherd_pool.push(MaoRoleConfig {
            agent: candidate.to_string(),
            model,
            machine: None,
        });
    }
    // Sort Shepherd Pool so higher known remaining quota leads when both are strong.
    shepherd_pool.sort_by(|a, b| {
        let pa = agent_min_remaining_pct(s, &a.agent, a.model.as_ref()).unwrap_or(65.0);
        let pb = agent_min_remaining_pct(s, &b.agent, b.model.as_ref()).unwrap_or(65.0);
        pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut worker_pool: Vec<MaoRoleConfig> = Vec::new();
    for candidate in [
        "opencode",
        "deepseek",
        "antigravity",
        "codex",
        "cursor",
        "copilot",
    ] {
        if !is_healthy_for(candidate, 12.0) || worker_pool.len() >= 8 {
            continue;
        }
        let model = preferred_fast_worker_model(s, candidate);
        worker_pool.push(MaoRoleConfig {
            agent: candidate.to_string(),
            model,
            machine: None,
        });
    }
    // Append a cross-machine Worker slot on the first reachable linked peer (e.g. `@mini`).
    if let Some(peer) = s
        .peers
        .iter()
        .find(|p| !p.current && !p.name.trim().is_empty())
    {
        for remote_agent in ["antigravity", "claude", "cursor"] {
            if usable
                .iter()
                .any(|a| a.id.eq_ignore_ascii_case(remote_agent))
            {
                worker_pool.push(MaoRoleConfig {
                    agent: remote_agent.to_string(),
                    model: None,
                    machine: Some(peer.name.clone()),
                });
                break;
            }
        }
    }

    let mut next = s.cfg.ui.mao.clone();
    next.enabled = true;
    next.auto_failover = true;
    next.auto_review = false;
    if !shepherd_pool.is_empty() {
        if let Some(first_strong) = shepherd_pool.first() {
            next.reviewer = Some(first_strong.clone());
        }
        next.shepherd_pool = shepherd_pool;
    }
    if !worker_pool.is_empty() {
        next.agent_pool = worker_pool;
    }
    save_mao_prefs(s, next);
    let lang = s.cfg.general.language;
    s.notify(
        ToastLevel::Info,
        tr(lang, "Applied recommended Shepherd & Worker pools"),
        None,
    );
}

fn move_tier_pool_entry(s: &mut UiState, tier: PoolTier, idx: usize, delta: isize) {
    let mut next = s.cfg.ui.mao.clone();
    let list = tier.vec_mut(&mut next);
    let target = idx as isize + delta;
    if idx < list.len() && target >= 0 && (target as usize) < list.len() {
        list.swap(idx, target as usize);
        save_mao_prefs(s, next);
    }
}

fn remove_tier_pool_entry(s: &mut UiState, tier: PoolTier, idx: usize) {
    let mut next = s.cfg.ui.mao.clone();
    let list = tier.vec_mut(&mut next);
    if idx < list.len() {
        list.remove(idx);
        save_mao_prefs(s, next);
    }
}

fn agent_supports_remote_peer_session(agent: &str) -> bool {
    matches!(
        agent.trim().to_ascii_lowercase().as_str(),
        "claude" | "cursor" | "antigravity" | "copilot" | "qoder" | "fx"
    )
}

fn cycle_pool_entry_machine(s: &mut UiState, idx: usize) {
    let remote_names: Vec<String> = s
        .peers
        .iter()
        .filter(|p| !p.current && !p.name.trim().is_empty())
        .map(|p| p.name.clone())
        .collect();
    if remote_names.is_empty() {
        return;
    }
    let mut next = s.cfg.ui.mao.clone();
    let Some(slot) = next.agent_pool.get_mut(idx) else {
        return;
    };
    if !agent_supports_remote_peer_session(&slot.agent) {
        slot.machine = None;
        save_mao_prefs(s, next);
        s.notify(
            ToastLevel::Info,
            tr(
                s.cfg.general.language,
                "Remote computer sessions require Claude, Cursor, Antigravity, Copilot, Qoder, or FX",
            ),
            None,
        );
        return;
    }
    slot.machine = match slot.machine.as_deref() {
        None => remote_names.first().cloned(),
        Some(cur) => {
            let pos = remote_names.iter().position(|n| n == cur);
            match pos {
                Some(p) if p + 1 < remote_names.len() => Some(remote_names[p + 1].clone()),
                _ => None,
            }
        }
    };
    save_mao_prefs(s, next);
}

fn default_tier_variant_for(
    s: &UiState,
    tier: PoolTier,
    agent_id: &str,
    provider_id: &str,
    model_id: &str,
) -> Option<String> {
    let probe = ModelRef {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        variant: None,
    };
    let variants = variants_for_model(s, agent_id, Some(&probe));
    if variants.is_empty() {
        return None;
    }
    let prefs: &[&str] = match tier {
        PoolTier::Shepherd => &["high", "xhigh", "max", "medium"],
        PoolTier::Worker => &["medium", "low"],
    };
    prefs
        .iter()
        .find(|want| variants.iter().any(|v| v.eq_ignore_ascii_case(want)))
        .map(|s| s.to_string())
        .or_else(|| match tier {
            PoolTier::Shepherd => variants.last().cloned(),
            PoolTier::Worker => variants.first().cloned(),
        })
}

fn update_tier_pool_entry_model(
    s: &mut UiState,
    tier: PoolTier,
    idx: usize,
    model: Option<ModelRef>,
) {
    let mut next = s.cfg.ui.mao.clone();
    if let Some(slot) = tier.vec_mut(&mut next).get_mut(idx) {
        slot.model = model;
        save_mao_prefs(s, next);
    }
}

fn update_tier_pool_entry_agent(s: &mut UiState, tier: PoolTier, idx: usize, agent_id: String) {
    ensure_reviewer_catalog(s, &agent_id);
    let recommended = match tier {
        PoolTier::Shepherd => preferred_strong_reviewer_model(s, &agent_id),
        PoolTier::Worker => preferred_fast_worker_model(s, &agent_id),
    };
    let mut next = s.cfg.ui.mao.clone();
    if let Some(slot) = tier.vec_mut(&mut next).get_mut(idx) {
        slot.agent = agent_id;
        slot.model = recommended;
        if slot.machine.is_some() && !agent_supports_remote_peer_session(&slot.agent) {
            slot.machine = None;
        }
        save_mao_prefs(s, next);
    }
}

fn tier_pool_add_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    tier: PoolTier,
    button_label: &'static str,
) -> El {
    let language = s.cfg.general.language;
    let menu_var = tier.menu_variant();
    let open = s.menu == Some(menu_var);
    let prefix = tier.key_prefix();

    let usable = usable_agents(s);
    let agent_choices: Vec<(String, String)> = usable
        .iter()
        .map(|a| (a.id.clone(), s.agent_name(&a.id)))
        .collect();
    let active_agent = s
        .orchestration
        .pool_add_agent
        .as_deref()
        .filter(|id| usable.iter().any(|a| a.id == *id))
        .map(str::to_string)
        .or_else(|| usable.first().map(|a| a.id.clone()))
        .unwrap_or_else(|| s.start_agent.clone());
    let active_agent_name = s.agent_name(&active_agent);

    let trigger = Button::new(tr_ref(language, button_label))
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .expanded(open)
        .on_press(move |s: &mut UiState| {
            if open {
                s.menu = None;
            } else {
                let first = usable_agents(s)
                    .first()
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| s.start_agent.clone());
                s.orchestration.pool_add_agent = Some(first.clone());
                open_shepherd_model_picker(s, tier.menu_variant(), &first);
            }
        })
        .build(k)
        .key(format!("{prefix}-add-btn"));

    let preview_model = match tier {
        PoolTier::Shepherd => preferred_strong_reviewer_model(s, &active_agent),
        PoolTier::Worker => preferred_fast_worker_model(s, &active_agent),
    };
    let disc_models = s
        .agents
        .iter()
        .find(|a| a.id == active_agent)
        .map(|a| a.models.as_slice())
        .unwrap_or(&[]);
    let catalog = catalog_for_agent(s, &active_agent).map(|arc| arc.as_ref());
    let picker_key = format!("{prefix}-add-picker");
    let agent_for_default = active_agent.clone();
    let agent_for_model = active_agent.clone();
    let agent_for_variant = active_agent.clone();

    super::model_picker::role_popup(
        s,
        k,
        layer,
        super::model_picker::RolePickerSpec {
            key: &picker_key,
            title: tr_ref(language, "Select model"),
            trigger,
            open,
            preferred_side: rune::Side::Bottom,
            agent_id: &active_agent,
            agent_name: &active_agent_name,
            agents: &agent_choices,
            catalog,
            discovery_models: disc_models,
            current: preview_model.as_ref(),
            allow_agent_default: true,
            agent_default_selected: false,
            toggle_active_variant: false,
        },
        move |s, aid| {
            ensure_reviewer_catalog(s, &aid);
            s.orchestration.pool_add_agent = Some(aid);
            s.menu = Some(tier.menu_variant());
        },
        move |s| {
            add_tier_pool_entry(
                s,
                tier,
                MaoRoleConfig {
                    agent: agent_for_default.clone(),
                    model: None,
                    machine: None,
                },
            );
        },
        move |s, provider_id, model_id| {
            let variant =
                default_tier_variant_for(s, tier, &agent_for_model, &provider_id, &model_id);
            add_tier_pool_entry(
                s,
                tier,
                MaoRoleConfig {
                    agent: agent_for_model.clone(),
                    model: Some(ModelRef {
                        provider_id,
                        model_id,
                        variant,
                    }),
                    machine: None,
                },
            );
        },
        move |s, provider_id, model_id, variant| {
            add_tier_pool_entry(
                s,
                tier,
                MaoRoleConfig {
                    agent: agent_for_variant.clone(),
                    model: Some(ModelRef {
                        provider_id,
                        model_id,
                        variant,
                    }),
                    machine: None,
                },
            );
        },
    )
}

fn build_pool_tier_rows(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    tier: PoolTier,
    empty_hint: &'static str,
    allow_machine_cycle: bool,
) -> El {
    let language = s.cfg.general.language;
    let entries = tier.slice(&s.cfg.ui.mao);
    let prefix = tier.key_prefix();
    let is_shepherd = tier == PoolTier::Shepherd;
    let mut pool_list = col().w_full().gap(6.0);

    if entries.is_empty() {
        let mut empty_row = row()
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(8.0)
            .center_y()
            .flex_wrap()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                text(tr_ref(language, empty_hint))
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap()
                    .grow(1.0)
                    .min_w(180.0),
            );
        if tier == PoolTier::Worker {
            empty_row = empty_row.child(
                Button::new(tr_ref(language, "Import connected agents"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(import_connected_agents_to_pool)
                    .build(k)
                    .key("settings-mao-pool-import"),
            );
        }
        return pool_list.child(empty_row);
    }

    let total = entries.len();
    let usable = usable_agents(s);
    let agent_choices: Vec<(String, String)> = usable
        .iter()
        .map(|a| (a.id.clone(), s.agent_name(&a.id)))
        .collect();
    let latest_candidates: &[MaoCandidateStatus] = match tier {
        PoolTier::Shepherd => s
            .orchestration
            .runs
            .iter()
            .rev()
            .find_map(|r| r.route_decision.as_ref().map(|d| d.candidates.as_slice()))
            .unwrap_or(&[]),
        PoolTier::Worker => s
            .orchestration
            .runs
            .iter()
            .rev()
            .find_map(|r| {
                if !r.worker_statuses.is_empty() {
                    Some(r.worker_statuses.as_slice())
                } else {
                    r.route_decision.as_ref().map(|d| d.candidates.as_slice())
                }
            })
            .unwrap_or(&[]),
    };

    for (idx, item) in entries.iter().enumerate() {
        let agent_name = s.agent_name(&item.agent);
        let matched_cand = latest_candidates
            .iter()
            .find(|c| c.agent.eq_ignore_ascii_case(&item.agent));
        let live_health = matched_cand.map(|c| c.health.as_str());
        let local_exhausted = item
            .machine
            .is_none()
            .then(|| agent_limits_exhausted(s, &item.agent, item.model.as_ref()))
            .flatten()
            .is_some();
        let remaining_pct: Option<u8> = if item.machine.is_none() {
            agent_min_remaining_pct(s, &item.agent, item.model.as_ref())
                .map(|p| p.round().clamp(0.0, 100.0) as u8)
                .or_else(|| matched_cand.and_then(|c| c.remaining_pct))
        } else {
            matched_cand.and_then(|c| c.remaining_pct)
        };
        let is_exhausted =
            local_exhausted || live_health == Some("exhausted") || remaining_pct == Some(0);
        let connected = s
            .agents
            .iter()
            .find(|a| a.id.eq_ignore_ascii_case(&item.agent))
            .is_some_and(|a| Standing::of(a) == Standing::Usable);
        let health_dot = if is_exhausted {
            k.c.warning.icon
        } else if live_health == Some("unavailable") {
            k.c.text_faint
        } else if live_health == Some("healthy") || connected || item.machine.is_some() {
            k.c.success.icon
        } else {
            k.c.text_faint
        };
        let model_info_name = item.model.as_ref().and_then(|m| {
            catalog_for_agent(s, &item.agent)
                .and_then(|view| catalog_model_info(view, m))
                .map(|i| i.name.as_str())
        });
        let model_label = item
            .model
            .as_ref()
            .map(|m| format_model_name(m, "Default", model_info_name))
            .unwrap_or_else(|| tr(language, "Agent default model"));
        let mut sub_label = model_label;
        if let Some(v) = item.model.as_ref().and_then(|m| m.variant.as_deref()) {
            sub_label.push_str(" · ");
            sub_label.push_str(&readable_catalog_id(v));
        }
        if is_exhausted {
            sub_label.push_str(" · ");
            sub_label.push_str(tr_ref(language, "Quota limited"));
        }
        let has_remote_peers = allow_machine_cycle && s.peers.iter().any(|p| !p.current);
        let machine_badge = item
            .machine
            .clone()
            .unwrap_or_else(|| tr(language, "This computer"));

        let row_menu_kind = OpenMenu::MaoPoolRowModel { is_shepherd, idx };
        let row_picker_open = s.menu == Some(row_menu_kind);
        let item_agent_open = item.agent.clone();
        let pill_arrow = super::art::directional_arrow(
            s,
            k,
            10.0,
            if row_picker_open {
                -std::f32::consts::FRAC_PI_2
            } else {
                std::f32::consts::FRAC_PI_2
            },
            k.c.icon_muted,
        );
        let model_pill_ink = if is_exhausted {
            k.c.warning.fg
        } else if row_picker_open {
            k.c.text_accent
        } else {
            k.c.text_muted
        };
        let model_trigger = k
            .interactive(
                row()
                    .key(format!("{prefix}-model-btn-{idx}"))
                    .h(26.0)
                    .px(8.0)
                    .gap(5.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if row_picker_open {
                        k.c.bg_accent.alpha(0.12)
                    } else {
                        k.c.layer_02.alpha(0.55)
                    })
                    .focusable(true)
                    .role("button")
                    .expanded(row_picker_open)
                    .label(sub_label.clone())
                    .child(
                        text(sub_label)
                            .font(k.ty.small)
                            .color(model_pill_ink)
                            .single_line()
                            .truncate(),
                    )
                    .child(pill_arrow),
            )
            .on_press(move |s: &mut UiState| {
                if row_picker_open {
                    s.menu = None;
                } else {
                    open_shepherd_model_picker(
                        s,
                        OpenMenu::MaoPoolRowModel { is_shepherd, idx },
                        &item_agent_open,
                    );
                }
            });

        let disc_models = s
            .agents
            .iter()
            .find(|a| a.id == item.agent)
            .map(|a| a.models.as_slice())
            .unwrap_or(&[]);
        let catalog = catalog_for_agent(s, &item.agent).map(|arc| arc.as_ref());
        let row_picker_key = format!("{prefix}-row-picker-{idx}");
        let item_agent_m = item.agent.clone();
        let cur_model_clone = item.model.clone();
        let cur_model_clone2 = item.model.clone();
        let item_agent_m2 = item.agent.clone();

        let model_picker_el = super::model_picker::role_popup(
            s,
            k,
            layer,
            super::model_picker::RolePickerSpec {
                key: &row_picker_key,
                title: tr_ref(language, "Select model"),
                trigger: model_trigger,
                open: row_picker_open,
                preferred_side: rune::Side::Bottom,
                agent_id: &item.agent,
                agent_name: &agent_name,
                agents: &agent_choices,
                catalog,
                discovery_models: disc_models,
                current: item.model.as_ref(),
                allow_agent_default: true,
                agent_default_selected: item.model.is_none(),
                toggle_active_variant: true,
            },
            move |s, aid| {
                update_tier_pool_entry_agent(s, tier, idx, aid);
                s.menu = Some(OpenMenu::MaoPoolRowModel { is_shepherd, idx });
            },
            move |s| update_tier_pool_entry_model(s, tier, idx, None),
            move |s, provider_id, model_id| {
                let catalog = catalog_for_agent(s, &item_agent_m).map(|arc| arc.as_ref());
                let mut picked = composer::choose_model(
                    catalog,
                    cur_model_clone.as_ref(),
                    provider_id.clone(),
                    model_id.clone(),
                );
                if picked.variant.is_none() {
                    picked.variant =
                        default_tier_variant_for(s, tier, &item_agent_m, &provider_id, &model_id);
                }
                update_tier_pool_entry_model(s, tier, idx, Some(picked));
            },
            move |s, provider_id, model_id, variant| {
                let catalog = catalog_for_agent(s, &item_agent_m2).map(|arc| arc.as_ref());
                let mut picked = composer::choose_model(
                    catalog,
                    cur_model_clone2.as_ref(),
                    provider_id,
                    model_id,
                );
                picked.variant = variant;
                update_tier_pool_entry_model(s, tier, idx, Some(picked));
            },
        );

        let mut row_el = row()
            .key(format!("{prefix}-row-{idx}"))
            .w_full()
            .px(10.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                Badge::new(format!("#{}", idx + 1))
                    .variant(BadgeVariant::Subtle)
                    .build(k),
            )
            .child(el().size(6.0, 6.0).radius(3.0).fill(health_dot))
            .child(agents::mark(&item.agent, 14.0, s.dark))
            .child(
                text(agent_name)
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .single_line(),
            )
            .child(model_picker_el)
            .child(el().grow(1.0));
        if let Some(pct) = remaining_pct {
            if pct == 0 || is_exhausted || pct < 10 {
                let q_label = if pct == 0 || is_exhausted {
                    format!("{pct}%")
                } else {
                    format!("{pct}% · {}", tr_ref(language, "Low quota"))
                };
                let (q_fill, q_border, q_ink) = gate_status_colors(
                    k,
                    if pct == 0 || is_exhausted {
                        "failed"
                    } else {
                        "warning"
                    },
                );
                row_el = row_el.child(
                    row()
                        .h(20.0)
                        .px(6.5)
                        .center()
                        .radius(k.radius.sm)
                        .fill(q_fill)
                        .border(1.0, q_border)
                        .child(text(q_label).font(k.ty.caption()).color(q_ink)),
                );
            } else {
                row_el = row_el.child(
                    Badge::new(format!("{pct}%"))
                        .variant(BadgeVariant::Subtle)
                        .build(k),
                );
            }
        }
        if has_remote_peers {
            row_el = row_el.child(
                Button::new(machine_badge)
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .help(tr(language, "Computer"))
                    .on_press(move |s: &mut UiState| cycle_pool_entry_machine(s, idx))
                    .build(k)
                    .key(format!("{prefix}-machine-{idx}")),
            );
        }
        pool_list = pool_list.child(
            row_el
                .child(
                    Button::new("↑")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .disabled(idx == 0)
                        .on_press(move |s: &mut UiState| move_tier_pool_entry(s, tier, idx, -1))
                        .build(k)
                        .key(format!("{prefix}-up-{idx}")),
                )
                .child(
                    Button::new("↓")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .disabled(idx + 1 >= total)
                        .on_press(move |s: &mut UiState| move_tier_pool_entry(s, tier, idx, 1))
                        .build(k)
                        .key(format!("{prefix}-down-{idx}")),
                )
                .child(
                    Button::new("×")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| remove_tier_pool_entry(s, tier, idx))
                        .build(k)
                        .key(format!("{prefix}-rm-{idx}")),
                ),
        );
    }
    pool_list
}

/// Settings → Agents configuration card for Shepherd dual-tier orchestration,
/// Strong Shepherd Pool, Fast Worker Pool, live quota telemetry, and same-tier rotation.
pub fn settings_card(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let enabled = s.cfg.ui.mao.enabled;
    let auto_failover = s.cfg.ui.mao.auto_failover;
    let coder_id = s.start_agent.clone();
    let reviewer = effective_reviewer(s, &coder_id);
    let max_rounds = s.cfg.ui.mao.max_rounds.clamp(1, 5);
    let reviewer_menu = reviewer_config_menu(
        s,
        k,
        layer,
        MaoMenuAnchor::Settings,
        &coder_id,
        &reviewer,
        max_rounds,
        Placement::BottomStart,
    );
    let add_shepherd_btn =
        tier_pool_add_menu(s, k, layer, PoolTier::Shepherd, "+ Add Strong Model");
    let add_worker_btn = tier_pool_add_menu(s, k, layer, PoolTier::Worker, "+ Add Worker");
    let shepherd_empty = s.cfg.ui.mao.shepherd_pool.is_empty();

    let shepherd_list = build_pool_tier_rows(
        s,
        k,
        layer,
        PoolTier::Shepherd,
        "Click \"Recommended setup\" above or \"+ Add Strong Model\" to choose your lead models (e.g. Antigravity Carbon, Codex Astra, Claude Opus).",
        false,
    );
    let worker_list = build_pool_tier_rows(
        s,
        k,
        layer,
        PoolTier::Worker,
        "Add fast or high-quota models (e.g. OpenCode Flash, Gemini Flash, Codex Luna, @mini) for delegated sub-sessions.",
        true,
    );

    let mut footer_options = row()
        .w_full()
        .gap(8.0)
        .pt(4.0)
        .center_y()
        .flex_wrap()
        .child(
            Button::new(if auto_failover {
                tr_ref(language, "Quota auto-switch: On")
            } else {
                tr_ref(language, "Quota auto-switch: Off")
            })
            .variant(if auto_failover {
                ButtonVariant::Neutral
            } else {
                ButtonVariant::GhostMuted
            })
            .control_size(ControlSize::Small)
            .on_press(|s: &mut UiState| {
                let mut next = s.cfg.ui.mao.clone();
                next.auto_failover = !next.auto_failover;
                save_mao_prefs(s, next);
            })
            .build(k)
            .key("settings-mao-failover-toggle"),
        )
        .child(
            Button::new(if s.cfg.ui.mao.auto_review {
                tr_ref(language, "Extra independent review: On")
            } else {
                tr_ref(language, "Extra independent review: Off")
            })
            .variant(if s.cfg.ui.mao.auto_review {
                ButtonVariant::Neutral
            } else {
                ButtonVariant::GhostMuted
            })
            .control_size(ControlSize::Small)
            .on_press(|s: &mut UiState| {
                let mut next = s.cfg.ui.mao.clone();
                next.auto_review = !next.auto_review;
                save_mao_prefs(s, next);
            })
            .build(k)
            .key("settings-mao-review-toggle"),
        );
    if s.cfg.ui.mao.auto_review {
        footer_options = footer_options.child(reviewer_menu);
    }
    footer_options = footer_options.child(el().grow(1.0)).child(
        Button::new(format!("{} ↗", tr_ref(language, "Open Shepherd dashboard")))
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .on_press(|s: &mut UiState| s.go(Mode::Mao))
            .build(k)
            .key("settings-mao-open"),
    );

    col()
        .key("settings-mao-card")
        .w_full()
        .gap(14.0)
        .px(18.0)
        .py(16.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.65))
        .border(1.0, k.c.border_weak.alpha(0.55))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(icon(&glyphs::WORKFLOW, 16.0).color(k.c.text_accent))
                .child(
                    text(tr_ref(language, "Shepherd · Orchestration"))
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .grow(1.0)
                        .min_w(140.0)
                        .truncate(),
                )
                .child(
                    Button::new(tr_ref(language, "Recommended setup"))
                        .variant(if shepherd_empty {
                            ButtonVariant::Neutral
                        } else {
                            ButtonVariant::GhostMuted
                        })
                        .control_size(ControlSize::Small)
                        .on_press(apply_recommended_shepherd_pools)
                        .build(k)
                        .key("settings-mao-recommended"),
                )
                .child(
                    Button::new(tr_ref(language, "Refresh quotas"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut UiState| s.refresh_account_limits(true))
                        .build(k)
                        .key("settings-mao-refresh-quotas"),
                )
                .child(
                    Button::new(if enabled {
                        tr_ref(language, "Shepherd enabled")
                    } else {
                        tr_ref(language, "Enable Shepherd")
                    })
                    .variant(if enabled {
                        ButtonVariant::Submit
                    } else {
                        ButtonVariant::Neutral
                    })
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut UiState| toggle_enabled(s, Slot::Start))
                    .build(k)
                    .key("settings-mao-toggle"),
                ),
        )
        .child(
            text(tr_ref(
                language,
                "Strong models in the Shepherd pool plan tasks and review diffs in your main session; fast models in the Worker pool code in grouped sub-sessions. Each pool rotates automatically when quota runs low.",
            ))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap()
            .w_full(),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .pt(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    text(tr_ref(
                                        language,
                                        "1. Shepherd pool · Plan & Review (strong models)",
                                    ))
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base),
                                )
                                .child(
                                    text(tr_ref(
                                        language,
                                        "Leads planning, dispatches workers, and self-reviews diffs (#1 → #2 priority).",
                                    ))
                                    .font(k.ty.caption())
                                    .color(k.c.text_faint)
                                    .wrap(),
                                ),
                        )
                        .child(add_shepherd_btn),
                )
                .child(shepherd_list),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .pt(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    text(tr_ref(
                                        language,
                                        "2. Worker pool · Fast Coding & Fleet (fast / high-quota models)",
                                    ))
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base),
                                )
                                .child(
                                    text(tr_ref(
                                        language,
                                        "Executes delegated sub-tasks, test runs, or @mini remote builds.",
                                    ))
                                    .font(k.ty.caption())
                                    .color(k.c.text_faint)
                                    .wrap(),
                                ),
                        )
                        .child(add_worker_btn),
                )
                .child(worker_list),
        )
        .child(footer_options)
}

/// Multi-surface plugin entry so MAO can run inside `Page`, split `Tile`, or right-hand `Dock` Window.
pub fn window_view(
    s: &UiState,
    k: &Kit,
    surface: crate::plugin::PluginSlot,
    layer: &mut Vec<El>,
) -> El {
    match surface {
        crate::plugin::PluginSlot::Page => page_view(s, k, layer),
        _ => window_compact_view(s, k, layer),
    }
}

/// Compact enable toggle rendered inside the unified Desktop Window header
/// (`MaoPlugin::window_actions`) so MAO windows share the same header bar as every other window.
pub fn window_header_actions(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let toggle_slot = if s.selected.is_some() {
        Slot::Session
    } else {
        Slot::Start
    };
    let enabled = is_slot_enabled(s, toggle_slot);
    let label = match (toggle_slot, enabled) {
        (Slot::Session, true) => tr_ref(language, "On for session"),
        (Slot::Session, false) => tr_ref(language, "Enable for session"),
        (Slot::Start, true) => tr_ref(language, "Shepherd enabled"),
        (Slot::Start, false) => tr_ref(language, "Enable Shepherd"),
    };
    Button::new(label)
        .variant(if enabled {
            ButtonVariant::Submit
        } else {
            ButtonVariant::Neutral
        })
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut UiState| toggle_enabled(s, toggle_slot))
        .build(k)
        .key("mao-window-toggle")
}

fn window_compact_view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let toggle_slot = if s.selected.is_some() {
        Slot::Session
    } else {
        Slot::Start
    };
    let coder_id = active_coder_agent(s, toggle_slot);
    let toggle_asid = slot_asid(s, toggle_slot);
    let reviewer = effective_reviewer_for(s, &coder_id, toggle_asid);
    let max_rounds = effective_max_rounds(s, toggle_asid);
    let active_session_run = s
        .selected
        .as_deref()
        .and_then(|asid| s.orchestration.run_for_session(asid));
    let selected_run = s
        .orchestration
        .selected_run
        .as_deref()
        .and_then(|id| s.orchestration.runs.iter().find(|r| r.id == id));
    // Follow the focused session automatically, while honoring turn navigation
    // within the same session (or an explicitly picked run when on Home).
    let run = match (active_session_run, selected_run) {
        (Some(active), Some(sel)) if sel.session_group_key() == active.session_group_key() => {
            Some(sel)
        }
        (Some(active), _) => Some(active),
        (None, Some(sel)) => Some(sel),
        (None, None) => s.orchestration.runs.last(),
    };

    let mut content = col().key("mao-window-body").w_full().gap(4.0);
    if effective_auto_review(s, toggle_asid) {
        content = content.child(row().w_full().px(12.0).pt(12.0).child(reviewer_config_menu(
            s,
            k,
            layer,
            MaoMenuAnchor::Dock(toggle_slot),
            &coder_id,
            &reviewer,
            max_rounds,
            Placement::BottomStart,
        )));
    }

    if let Some(run) = run {
        content = content.child(run_inspector(s, k, run, true));
    } else {
        content = content.child(page_empty(s, k));
    }

    col().key("mao-window").w_full().h_full().min_h(0.0).child(
        col()
            .key("mao-window-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(content)
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .scroll_bar(k),
    )
}

fn open_run_diff(s: &mut UiState, target: &str) {
    s.open_session(target);
    s.show_diff = true;
    s.send(Command::RefreshDiff(AgentSessionId(target.to_string())));
}

pub fn is_conversational_query(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || trimmed.len() > 260 {
        return false;
    }
    let lower = trimmed.to_lowercase();
    // Explicit imperative requests to edit/implement/fix should still use MAO.
    const IMPERATIVE_EDIT_HINTS: &[&str] = &[
        "帮我改",
        "帮我修",
        "去改",
        "去修",
        "修复",
        "重构",
        "实现",
        "补齐",
        "补全",
        "加上",
        "新增",
        "删除",
        "替换",
        "优化一下",
        "改造",
        "please fix",
        "can you fix",
        "please implement",
        "please add",
        "please update",
        "please refactor",
    ];
    if IMPERATIVE_EDIT_HINTS.iter().any(|k| lower.contains(k)) {
        return false;
    }
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return true;
    }
    const QUERY_PREFIXES: &[&str] = &[
        "你改了什么",
        "改了什么",
        "还差哪些",
        "还有哪些",
        "为什么",
        "怎么",
        "在哪里",
        "在哪",
        "哪里",
        "什么问题",
        "看看",
        "查一下",
        "是不是",
        "会不会",
        "有没有",
        "权限管理做哪里",
        "what ",
        "why ",
        "how ",
        "where ",
        "explain ",
        "which ",
    ];
    QUERY_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p) || lower.contains(p))
}

pub fn gateway_dispatch_available(s: &UiState) -> bool {
    !s.demo && !s.hub_label.is_empty() && !s.hub_label.eq_ignore_ascii_case("demo")
}

fn format_gateway_model_id(model: &ModelRef) -> String {
    if model.provider_id.is_empty() {
        model.model_id.clone()
    } else {
        format!("{}/{}", model.provider_id, model.model_id)
    }
}

fn build_reviewer_spec_json(s: &UiState, reviewer: &MaoRole) -> serde_json::Value {
    let (resolved_rev_model, _) = resolved_reviewer_model(s, reviewer);
    let dispatch_rev_model = reviewer.model.as_ref().or(resolved_rev_model.as_ref());
    let mut rev_obj = serde_json::json!({
        "agent": reviewer.agent,
    });
    if let Some(m) = dispatch_rev_model {
        rev_obj["model"] = serde_json::json!(format_gateway_model_id(m));
        if let Some(v) = m.variant.as_deref() {
            rev_obj["variant"] = serde_json::json!(v);
        }
    }
    if let Some(machine) = reviewer.machine.as_deref() {
        rev_obj["machine"] = serde_json::json!(machine);
    }
    rev_obj
}

fn build_role_slice_json(entries: &[MaoRoleConfig]) -> Vec<serde_json::Value> {
    entries
        .iter()
        .filter(|entry| !entry.agent.trim().is_empty())
        .take(12)
        .map(|entry| {
            let mut item = serde_json::json!({ "agent": entry.agent });
            if let Some(m) = entry.model.as_ref() {
                item["model"] = serde_json::json!(format_gateway_model_id(m));
                if let Some(v) = m.variant.as_deref() {
                    item["variant"] = serde_json::json!(v);
                }
            }
            if let Some(machine) = entry.machine.as_deref() {
                item["machine"] = serde_json::json!(machine);
            }
            item
        })
        .collect()
}

fn build_shepherd_pool_json(s: &UiState) -> Vec<serde_json::Value> {
    build_role_slice_json(&s.cfg.ui.mao.shepherd_pool)
}

fn build_pool_json(s: &UiState) -> Vec<serde_json::Value> {
    build_role_slice_json(&s.cfg.ui.mao.agent_pool)
}

fn first_healthy_shepherd_entry(s: &UiState) -> Option<MaoRoleConfig> {
    s.cfg
        .ui
        .mao
        .shepherd_pool
        .iter()
        .find(|entry| {
            !entry.agent.trim().is_empty()
                && s.agents.iter().any(|a| {
                    a.id.eq_ignore_ascii_case(&entry.agent) && Standing::of(a) == Standing::Usable
                })
                && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_none()
        })
        .cloned()
}

pub(super) fn shepherd_model_for_agent<'a>(s: &'a UiState, agent_id: &str) -> Option<&'a ModelRef> {
    s.cfg
        .ui
        .mao
        .shepherd_pool
        .iter()
        .find(|entry| {
            entry.agent.eq_ignore_ascii_case(agent_id)
                && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_none()
        })
        .and_then(|entry| entry.model.as_ref())
}

pub(super) fn resolve_shepherd_lead_for_new_start(
    s: &UiState,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
) -> Option<MaoRoleConfig> {
    if s.cfg.ui.mao.shepherd_pool.is_empty() {
        return None;
    }
    // If the user's currently selected composer agent/model/effort is already in
    // `shepherd_pool` and is healthy, keep their exact selection.
    let current_in_shepherd_pool = s.cfg.ui.mao.shepherd_pool.iter().any(|entry| {
        entry.agent.eq_ignore_ascii_case(coder_agent)
            && match (&entry.model, coder_model) {
                (Some(em), Some(cm)) => {
                    em.model_id.eq_ignore_ascii_case(&cm.model_id) && em.variant == cm.variant
                }
                (None, _) => true,
                _ => false,
            }
    });
    if current_in_shepherd_pool && agent_limits_exhausted(s, coder_agent, coder_model).is_none() {
        return None;
    }
    first_healthy_shepherd_entry(s)
}

fn start_local_audit_fallback(s: &mut UiState, asid: &str) {
    let Some(info) = s.session_by_id(asid).cloned() else {
        return;
    };
    let cwd = info.directory.clone().unwrap_or_default();
    if cwd.trim().is_empty() {
        return;
    }
    preserve_session_title(s, asid);
    let coder_agent = info.agent_id.clone();
    let reviewer = effective_reviewer_for(s, &coder_agent, Some(asid));
    ensure_reviewer_catalog(s, &reviewer.agent);
    let max_rounds = effective_max_rounds(s, Some(asid));
    let seq = {
        s.orchestration.next_seq += 1;
        s.orchestration.next_seq
    };
    let id = format!("mao-{seq}");
    let now = now_ms();
    let goal = if info.title.trim().is_empty() {
        "Audit current workspace changes".to_string()
    } else {
        info.title.trim().to_string()
    };
    let lang = s.cfg.general.language;
    let coder_name = s.agent_name(&coder_agent);
    s.orchestration.runs.push(MaoRun {
        id: id.clone(),
        computer: s.current_computer().to_string(),
        goal: goal.clone(),
        cwd: cwd.clone(),
        coder: MaoRole {
            agent: coder_agent,
            model: info.model,
            machine: None,
        },
        reviewer,
        coder_asid: asid.to_string(),
        pending_review_diff: true,
        round: 1,
        max_rounds,
        phase: MaoPhase::Coding { round: 1 },
        steps: vec![MaoStep {
            kind: MaoStepKind::Coding,
            round: 1,
            title: format!("{} · {coder_name}", tr_ref(lang, "Workspace ready")),
            detail: concise_excerpt(&goal, 180),
            status: "completed",
            asid: Some(asid.to_string()),
            time_ms: now,
        }],
        created_ms: now,
        updated_ms: now,
        ..Default::default()
    });
    s.orchestration.selected_run = Some(id.clone());
    s.send(Command::MaoPrepareReview {
        run_id: id,
        coder_asid: asid.to_string(),
        cwd,
        goal,
        base_commit: None,
        base_commits: std::collections::BTreeMap::new(),
    });
    s.notify(ToastLevel::Info, tr(lang, "Code audit started"), None);
    s.sync_watch();
    persist_runs(s);
}

/// Trigger a 1-click Strong-Model Review & Audit on any coding session `asid`,
/// using the user's configured Reviewer (`agent` + `model` + `effort` + `machine`).
pub fn audit_session(s: &mut UiState, asid: &str, scope: Option<&str>) {
    if !plugin_enabled(s) || asid.is_empty() || asid.starts_with("new-") {
        return;
    }
    if let Some(existing) = s
        .orchestration
        .runs
        .iter()
        .rfind(|r| r.coder_asid == asid && matches!(r.phase, MaoPhase::Reviewing { .. }))
    {
        let id = existing.id.clone();
        open_run_inspector(s, &id);
        return;
    }

    let info = s.session_by_id(asid).cloned();
    let coder_agent = info
        .as_ref()
        .map(|i| i.agent_id.clone())
        .unwrap_or_else(|| s.start_agent.clone());
    let coder_model = info.as_ref().and_then(|i| i.model.clone());
    let cwd = info
        .as_ref()
        .and_then(|i| i.directory.clone())
        .unwrap_or_default();
    let reviewer = effective_reviewer_for(s, &coder_agent, Some(asid));
    ensure_reviewer_catalog(s, &reviewer.agent);
    let rev_name = s.agent_name(&reviewer.agent);
    let rev_obj = build_reviewer_spec_json(s, &reviewer);
    let scope_owned = scope.map(str::to_string);

    if gateway_dispatch_available(s) {
        let computer = s.current_computer().to_string();
        if !computer.is_empty() && computer != "all" {
            if let Some(existing_gw_id) = s
                .orchestration
                .runs
                .iter()
                .rfind(|r| r.id.starts_with("o_") && r.coder_asid == asid)
                .map(|r| r.id.clone())
            {
                s.orchestration.dismissed_runs.remove(&existing_gw_id);
                let ticket = s.next_token;
                s.next_token += 1;
                s.orchestration
                    .pending_audit_tickets
                    .insert(ticket, asid.to_string());
                s.send(Command::Orchestration {
                    computer,
                    ticket,
                    request: crate::hub::OrchestrationRequest::TriggerReview {
                        run: existing_gw_id,
                        reviewer: Some(rev_obj),
                        scope: scope_owned,
                        focus: None,
                    },
                });
                s.notify(
                    ToastLevel::Info,
                    tr(s.cfg.general.language, "Code audit started"),
                    Some(rev_name),
                );
                return;
            }
            if !cwd.trim().is_empty() {
                preserve_session_title(s, asid);
                let now = now_ms();
                let ticket = s.next_token;
                s.next_token += 1;
                let client_ref = format!("desktop-audit-{ticket}-{now}");
                let goal = s
                    .timelines
                    .get(asid)
                    .and_then(|tl| {
                        tl.items.iter().rev().find_map(|item| {
                            if item.role == TimelineRole::User {
                                if let AgentPart::Text { text } = &item.part {
                                    let t = text.trim();
                                    if !t.is_empty() {
                                        return Some(concise_excerpt(t, 800));
                                    }
                                }
                            }
                            None
                        })
                    })
                    .or_else(|| {
                        info.as_ref()
                            .map(|i| i.title.trim().to_string())
                            .filter(|t| !t.is_empty() && t != asid)
                    });
                let shepherd_pool_json = build_shepherd_pool_json(s);
                let pool_json = build_pool_json(s);
                let mut body = serde_json::json!({
                    "client_ref": client_ref,
                    "cwd": cwd.trim(),
                    "coordinator": coder_agent,
                    "model": coder_model.as_ref().map(format_gateway_model_id),
                    "variant": coder_model.as_ref().and_then(|m| m.variant.clone()),
                    "asid": asid,
                    "reviewer": rev_obj,
                    "max_review_rounds": effective_max_rounds(s, Some(asid)),
                    "auto_failover": effective_auto_failover(s, Some(asid)),
                });
                if let Some(g) = goal {
                    body["goal"] = serde_json::json!(g);
                }
                if let Some(sc) = scope_owned {
                    body["scope"] = serde_json::json!(sc);
                }
                if !shepherd_pool_json.is_empty() {
                    body["shepherd_pool"] = serde_json::Value::Array(shepherd_pool_json);
                }
                if !pool_json.is_empty() {
                    body["agent_pool"] = serde_json::Value::Array(pool_json);
                }
                s.orchestration
                    .pending_audit_tickets
                    .insert(ticket, asid.to_string());
                s.send(Command::Orchestration {
                    computer,
                    ticket,
                    request: crate::hub::OrchestrationRequest::AuditStart(body),
                });
                s.notify(
                    ToastLevel::Info,
                    tr(s.cfg.general.language, "Code audit started"),
                    Some(rev_name),
                );
                return;
            }
        }
    }

    start_local_audit_fallback(s, asid);
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn dispatch_gateway_start(
    s: &mut UiState,
    pending_or_asid: &str,
    token: u64,
    prompt: &str,
    cwd: &str,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
    coder_mode: Option<&str>,
    existing_asid: Option<&str>,
    attachments: &[String],
) -> bool {
    dispatch_gateway_start_with_computers(
        s,
        pending_or_asid,
        token,
        prompt,
        cwd,
        coder_agent,
        coder_model,
        coder_mode,
        existing_asid,
        attachments,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_gateway_start_with_computers(
    s: &mut UiState,
    pending_or_asid: &str,
    token: u64,
    prompt: &str,
    cwd: &str,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
    coder_mode: Option<&str>,
    existing_asid: Option<&str>,
    attachments: &[String],
    computer_ids: &[String],
) -> bool {
    if !plugin_enabled(s) || !gateway_dispatch_available(s) {
        return false;
    }
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return false;
    }
    let trimmed_cwd = cwd.trim();
    if trimmed_cwd.is_empty() {
        return false;
    }
    let promoted_lead = existing_asid
        .is_none()
        .then(|| resolve_shepherd_lead_for_new_start(s, coder_agent, coder_model))
        .flatten();
    let effective_lead_agent = promoted_lead
        .as_ref()
        .map(|p| p.agent.as_str())
        .unwrap_or(coder_agent);
    let effective_lead_model = match promoted_lead.as_ref() {
        Some(p) => p.model.as_ref(),
        None => coder_model,
    };
    let reviewer = effective_reviewer_for(s, effective_lead_agent, existing_asid);
    ensure_reviewer_catalog(s, &reviewer.agent);
    let max_rounds = effective_max_rounds(s, existing_asid);
    let auto_failover = effective_auto_failover(s, existing_asid);
    let auto_review = effective_auto_review(s, existing_asid);
    let now = now_ms();
    let client_ref = format!("desktop-{token}-{now}");
    let rev_obj = build_reviewer_spec_json(s, &reviewer);
    let shepherd_pool_json = build_shepherd_pool_json(s);
    let pool_json = build_pool_json(s);

    let mut body = serde_json::json!({
        "client_ref": client_ref,
        "goal": prompt,
        "cwd": trimmed_cwd,
        "coordinator": effective_lead_agent,
        "model": effective_lead_model.map(format_gateway_model_id),
        "variant": effective_lead_model.and_then(|m| m.variant.clone()),
        "attachments": attachments,
        "auto_approve": true,
        "reviewer": rev_obj,
        "max_review_rounds": max_rounds,
        "auto_failover": auto_failover,
        "auto_review": auto_review,
    });
    if !computer_ids.is_empty() {
        body["computer_ids"] = serde_json::json!(computer_ids);
    }
    if !shepherd_pool_json.is_empty() {
        body["shepherd_pool"] = serde_json::Value::Array(shepherd_pool_json);
    }
    if !pool_json.is_empty() {
        body["agent_pool"] = serde_json::Value::Array(pool_json);
    }
    if let Some(mode) = coder_mode {
        body["mode"] = serde_json::json!(mode);
    }
    if let Some(asid) = existing_asid {
        preserve_session_title(s, asid);
        body["asid"] = serde_json::json!(asid);
    }

    let ticket = s.next_token;
    s.next_token += 1;
    s.orchestration
        .gateway_start_tokens
        .insert(ticket, (pending_or_asid.to_string(), token));
    s.orchestration
        .enabled_sessions
        .insert(pending_or_asid.to_string());
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Start(body),
    });
    true
}

pub fn request_gateway_read(s: &mut UiState, run_id: &str) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Read(run_id.to_string()),
    });
}

/// Automatically refresh active Gateway-managed orchestrations (including
/// cross-machine Reviewers whose sessions do not emit local Idle events).
pub fn poll_active_gateway_runs(s: &mut UiState, force: bool) {
    if !gateway_dispatch_available(s) {
        return;
    }
    let active_ids: Vec<String> = s
        .orchestration
        .runs
        .iter()
        .rev()
        .filter(|r| r.id.starts_with("o_") && r.is_active())
        .take(4)
        .map(|r| r.id.clone())
        .collect();
    if active_ids.is_empty() {
        return;
    }
    let now = now_ms();
    let interval_ms = if force { 1_000 } else { 3_000 };
    if now.saturating_sub(s.orchestration.last_gateway_poll_ms) < interval_ms {
        return;
    }
    s.orchestration.last_gateway_poll_ms = now;
    for id in active_ids {
        request_gateway_read(s, &id);
    }
}

pub fn ensure_gateway_synced(s: &mut UiState) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    if s.orchestration.synced_computers.insert(computer) {
        request_gateway_sync(s);
    }
}

pub fn request_gateway_sync(s: &mut UiState) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::List,
    });
}

fn adopt_gateway_coder_session(
    s: &mut UiState,
    pending_asid: &str,
    token: u64,
    real_asid: &str,
    agent_id: &str,
    dir: Option<String>,
    goal: Option<&str>,
) {
    let switched_to_new_session = pending_asid.starts_with("new-") || real_asid != pending_asid;
    if switched_to_new_session {
        let title = goal
            .map(|g| concise_excerpt(g, 40))
            .unwrap_or_else(|| agent_id.to_string());
        if s.session_by_id(real_asid).is_none() {
            if let Ok(stub) = serde_json::from_value(serde_json::json!({
                "asid": real_asid,
                "agent_id": agent_id,
                "title": title,
                "directory": dir,
                "status": "busy",
                "updated_ms": now_ms(),
            })) {
                s.sessions.insert(0, stub);
            }
        }
        if pending_asid.starts_with("new-")
            && s.pending_start.as_ref().is_some_and(|(_, t)| *t == token)
        {
            s.adopt_created_session(real_asid);
        } else if real_asid != pending_asid {
            s.open_session(real_asid);
        }
        s.echo_submitted(token, true);
        s.echo_rows(real_asid);
        if pending_asid.starts_with("new-") {
            s.orchestration.enabled_sessions.remove(pending_asid);
        }
        if s.cfg.ui.mao.session_overrides.get(real_asid) != Some(&false) {
            s.orchestration
                .enabled_sessions
                .insert(real_asid.to_string());
            set_session_mao_override(s, real_asid, true);
        }
        s.auto_approve.insert(real_asid.to_string(), true);
        s.send(Command::FocusSession(AgentSessionId(real_asid.to_string())));
        if let Some(info) = s.session_by_id(real_asid).cloned() {
            s.session_opened(&info);
        }
    } else {
        s.echo_submitted(token, true);
        s.echo_rows(real_asid);
        if s.cfg.ui.mao.session_overrides.get(real_asid) != Some(&false) {
            s.orchestration
                .enabled_sessions
                .insert(real_asid.to_string());
        }
        s.auto_approve.insert(real_asid.to_string(), true);
    }
    s.status = "Running…".into();
    s.sync_watch();
}

pub fn on_gateway_orchestration(
    s: &mut UiState,
    computer: &str,
    ticket: u64,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
    let pending_start = s.orchestration.gateway_start_tokens.remove(&ticket);
    let pending_audit_asid = s.orchestration.pending_audit_tickets.remove(&ticket);
    let payload = match result {
        Ok(payload) => payload,
        Err(err) => {
            if let Some(audit_asid) = pending_audit_asid {
                let lower = err.message.to_ascii_lowercase();
                if lower.contains("needs the") || lower.contains("unsupported") {
                    start_local_audit_fallback(s, &audit_asid);
                } else {
                    s.notify(
                        ToastLevel::Error,
                        tr(s.cfg.general.language, "Failed to start code audit"),
                        Some(err.message),
                    );
                }
                return;
            }
            if let Some((pending_asid, token)) = pending_start {
                s.echo_submitted(token, false);
                if s.pending_start.as_ref().is_some_and(|(_, t)| *t == token) {
                    s.pending_start = None;
                }
                if pending_asid.starts_with("new-") {
                    s.sessions.retain(|item| item.asid.0 != pending_asid);
                }
                s.notify(
                    ToastLevel::Error,
                    tr(s.cfg.general.language, "Failed to start orchestration"),
                    Some(err.message),
                );
            }
            return;
        }
    };
    if pending_audit_asid.is_some() {
        if let Some(run_id) = payload
            .pointer("/run/id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
        {
            s.orchestration.selected_run = Some(run_id.to_string());
            s.orchestration.dismissed_runs.remove(run_id);
        }
    }
    let computer = if computer.is_empty() || computer == "self" {
        "local"
    } else {
        computer
    };
    let mut changed = false;
    let mut newly_reviewing: Vec<(String, String)> = Vec::new();
    if let Some(runs) = payload.get("runs").and_then(|v| v.as_array()) {
        for raw in runs {
            if let Some(pair) = merge_gateway_run(s, computer, raw, None) {
                changed = true;
                if let Some(rev_pair) = pair {
                    newly_reviewing.push(rev_pair);
                }
            }
        }
    } else if let Some(single) = payload.get("run") {
        let top_subtasks = payload.get("subtasks").and_then(|v| v.as_array());
        if let Some(pair) = merge_gateway_run(s, computer, single, top_subtasks) {
            changed = true;
            if let Some(rev_pair) = pair {
                newly_reviewing.push(rev_pair);
            }
        }
    }

    if let Some((pending_asid, token)) = pending_start {
        let run_id = payload
            .pointer("/run/id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let coder_asid = payload
            .pointer("/coder/asid")
            .or_else(|| payload.pointer("/run/state/coder_asid"))
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        if let Some(ref id) = run_id {
            s.orchestration.selected_run = Some(id.clone());
        }
        if let Some(real_asid) = coder_asid {
            let agent_id = payload
                .pointer("/coder/agent")
                .or_else(|| payload.pointer("/run/request/coordinator"))
                .and_then(|v| v.as_str())
                .unwrap_or(&s.start_agent)
                .to_string();
            let dir = payload
                .pointer("/run/request/cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let goal = payload
                .pointer("/run/request/goal")
                .and_then(|v| v.as_str());
            adopt_gateway_coder_session(s, &pending_asid, token, &real_asid, &agent_id, dir, goal);
        } else {
            // Gateway accepted the orchestration request, even if the coder session
            // binding is not yet in this response (e.g. LocalHub or async binding).
            s.echo_submitted(token, true);
            s.echo_rows(&pending_asid);
            s.status = "Running…".into();
            if let Some(id) = run_id {
                s.orchestration
                    .pending_start_runs
                    .insert(id.clone(), (pending_asid, token));
                request_gateway_read(s, &id);
            }
            s.sync_watch();
        }
    }

    // Complete deferred session adoption for accepted starts once a subsequent Read/List
    // delivers the canonical coder_asid.
    struct DeferredCoderAdoption {
        run_id: String,
        pending_asid: String,
        token: u64,
        real_asid: String,
        agent_id: String,
        dir: Option<String>,
        goal: String,
    }
    let resolved_pending: Vec<DeferredCoderAdoption> = s
        .orchestration
        .pending_start_runs
        .iter()
        .filter_map(|(run_id, (pending_asid, token))| {
            let run = s.orchestration.runs.iter().find(|r| &r.id == run_id)?;
            if run.coder_asid.is_empty() || run.coder_asid.starts_with("new-") {
                return None;
            }
            Some(DeferredCoderAdoption {
                run_id: run_id.clone(),
                pending_asid: pending_asid.clone(),
                token: *token,
                real_asid: run.coder_asid.clone(),
                agent_id: run.coder.agent.clone(),
                dir: (!run.cwd.is_empty()).then(|| run.cwd.clone()),
                goal: run.goal.clone(),
            })
        })
        .collect();
    for item in resolved_pending {
        s.orchestration.pending_start_runs.remove(&item.run_id);
        adopt_gateway_coder_session(
            s,
            &item.pending_asid,
            item.token,
            &item.real_asid,
            &item.agent_id,
            item.dir,
            Some(&item.goal),
        );
    }

    for (coder_asid, rev_asid) in newly_reviewing {
        s.remember_subagent_context(&rev_asid, Some(&coder_asid));
        s.timelines.entry(rev_asid.clone()).or_default();
        if s.mode == Mode::Session
            && s.selected.as_deref() == Some(coder_asid.as_str())
            && coder_asid != rev_asid
        {
            s.open_detail(&coder_asid, &rev_asid);
        }
    }

    if changed {
        s.orchestration.runs.sort_by_key(|r| r.created_ms);
        if s.orchestration.selected_run.is_none() {
            s.orchestration.selected_run = s.orchestration.runs.last().map(|r| r.id.clone());
        }
        s.sync_watch();
        persist_runs(s);
    }
}

fn parse_gateway_model(model: Option<&str>, variant: Option<&str>) -> Option<ModelRef> {
    let model = model.map(str::trim).filter(|m| !m.is_empty())?;
    let (provider_id, model_id) = match model.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => (String::new(), model.to_string()),
    };
    Some(ModelRef {
        provider_id,
        model_id,
        variant: variant
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
    })
}

fn parse_candidate_status_list(val: Option<&serde_json::Value>) -> Vec<MaoCandidateStatus> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let spec = c.get("spec")?;
                    Some(MaoCandidateStatus {
                        agent: spec.get("agent")?.as_str()?.to_string(),
                        model: spec
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        health: c
                            .get("health")
                            .and_then(|v| v.as_str())
                            .unwrap_or("healthy")
                            .to_string(),
                        reason: c.get("reason").and_then(|v| v.as_str()).map(str::to_string),
                        remaining_pct: c
                            .get("remaining_pct")
                            .and_then(|v| v.as_u64())
                            .map(|n| n.min(100) as u8),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_route_decision(val: &serde_json::Value) -> Option<MaoRouteDecision> {
    if val.is_null() {
        return None;
    }
    let candidates = parse_candidate_status_list(val.get("candidates"));
    Some(MaoRouteDecision {
        engine: val
            .get("engine")
            .and_then(|v| v.as_str())
            .unwrap_or("signal_cascade")
            .to_string(),
        action: val
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("stay")
            .to_string(),
        cache_warm: val
            .get("cache_warm")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        skip_review: val
            .get("skip_review")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        chosen_agent: val
            .get("chosen_agent")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        chosen_model: val
            .get("chosen_model")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        reason: val
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        latency_ms: val.get("latency_ms").and_then(|v| v.as_u64()).unwrap_or(0),
        candidates,
    })
}

fn remember_run_child_contexts(s: &mut UiState, run: &MaoRun) {
    let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
        .then_some(run.coder_asid.as_str());
    if let Some(ref rev) = run.reviewer_asid {
        if !rev.is_empty() && !rev.starts_with("new-") && parent != Some(rev.as_str()) {
            let agent = (!run.reviewer.agent.is_empty()).then_some(run.reviewer.agent.as_str());
            s.remember_subagent_context_with_agent(rev, parent, agent);
        }
    }
    if let Some(ref adv) = run.advisor_asid {
        if !adv.is_empty() && !adv.starts_with("new-") && parent != Some(adv.as_str()) {
            s.remember_subagent_context_with_agent(adv, parent, run.advisor_agent.as_deref());
        }
    }
    for sub in &run.subtasks {
        if let Some(ref sub_asid) = sub.asid {
            if !sub_asid.is_empty()
                && !sub_asid.starts_with("new-")
                && parent != Some(sub_asid.as_str())
            {
                s.remember_subagent_context_with_agent(sub_asid, parent, sub.agent_id.as_deref());
            }
        }
    }
    for step in &run.steps {
        if matches!(step.kind, MaoStepKind::Review | MaoStepKind::Advisor) {
            if let Some(ref step_asid) = step.asid {
                if !step_asid.is_empty()
                    && !step_asid.starts_with("new-")
                    && parent != Some(step_asid.as_str())
                {
                    s.remember_subagent_context(step_asid, parent);
                }
            }
        }
    }
}

fn merge_gateway_run(
    s: &mut UiState,
    computer: &str,
    raw: &serde_json::Value,
    top_subtasks: Option<&Vec<serde_json::Value>>,
) -> Option<Option<(String, String)>> {
    let id = raw.get("id").and_then(|v| v.as_str())?;
    let req = raw.get("request")?;
    let rev = req.get("reviewer").filter(|v| !v.is_null());
    let has_route = raw
        .pointer("/state/route_decision")
        .is_some_and(|v| !v.is_null());
    if rev.is_none() && !has_route {
        return None;
    }
    let goal = req
        .get("goal")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let cwd = req
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let st = raw.get("state");
    let active_coder = st
        .and_then(|v| v.get("active_coder"))
        .filter(|v| !v.is_null());
    let active_reviewer = st
        .and_then(|v| v.get("active_reviewer"))
        .filter(|v| !v.is_null());
    let coder = if let Some(ac) = active_coder {
        // Read every field from `active_coder` exclusively so an agent-default
        // failover entry never inherits the original coder's model/variant/machine.
        MaoRole {
            agent: ac
                .get("agent")
                .and_then(|v| v.as_str())
                .unwrap_or("codex")
                .to_string(),
            model: parse_gateway_model(
                ac.get("model").and_then(|v| v.as_str()),
                ac.get("variant").and_then(|v| v.as_str()),
            ),
            machine: ac
                .get("machine")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        }
    } else {
        MaoRole {
            agent: req
                .get("coordinator")
                .and_then(|v| v.as_str())
                .unwrap_or("codex")
                .to_string(),
            model: parse_gateway_model(
                req.get("model").and_then(|v| v.as_str()),
                req.get("variant").and_then(|v| v.as_str()),
            ),
            machine: req
                .get("machine")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        }
    };
    let eff_rev = active_reviewer.or(rev);
    let reviewer = MaoRole {
        agent: eff_rev
            .and_then(|r| r.get("agent"))
            .and_then(|v| v.as_str())
            .unwrap_or(&coder.agent)
            .to_string(),
        model: parse_gateway_model(
            eff_rev
                .and_then(|r| r.get("model"))
                .and_then(|v| v.as_str()),
            eff_rev
                .and_then(|r| r.get("variant"))
                .and_then(|v| v.as_str()),
        ),
        machine: eff_rev
            .and_then(|r| r.get("machine"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };
    let created_ms = raw.get("created_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let round = st
        .and_then(|v| v.get("round"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .clamp(1, 5) as u8;
    let max_rounds = st
        .and_then(|v| v.get("max_rounds"))
        .and_then(|v| v.as_u64())
        .or_else(|| req.get("max_review_rounds").and_then(|v| v.as_u64()))
        .unwrap_or(2)
        .clamp(1, 5) as u8;
    let coder_asid = st
        .and_then(|v| v.get("coder_asid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let reviewer_asid = st
        .and_then(|v| v.get("reviewer_asid"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let base_commit = st
        .and_then(|v| v.get("base_commit"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let base_commits: std::collections::BTreeMap<String, String> = st
        .and_then(|v| v.get("base_commits"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let coder_summary = st
        .and_then(|v| v.get("coder_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let review_summary = st
        .and_then(|v| v.get("review_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let mao_phase = st
        .and_then(|v| v.get("mao_phase"))
        .and_then(|v| v.as_str())
        .unwrap_or("coding");
    let phase = match mao_phase {
        "approved" => MaoPhase::Approved {
            round,
            summary: review_summary.clone(),
        },
        "reviewing" => MaoPhase::Reviewing { round },
        "changes_requested" => MaoPhase::ChangesRequested {
            round,
            feedback: review_summary.clone(),
        },
        "failed" => MaoPhase::Failed {
            error: if review_summary.is_empty() {
                "Failed".into()
            } else {
                review_summary.clone()
            },
        },
        "cancelled" => MaoPhase::Cancelled,
        _ => MaoPhase::Coding { round },
    };
    let route_decision = st
        .and_then(|v| v.get("route_decision"))
        .and_then(parse_route_decision);
    let worker_statuses = parse_candidate_status_list(st.and_then(|v| v.get("worker_statuses")));
    let model_led = req
        .get("auto_review")
        .and_then(|v| v.as_bool())
        .is_some_and(|ar| !ar)
        || st
            .and_then(|v| v.get("verdict"))
            .and_then(|v| v.as_str())
            .is_some_and(|vd| vd == "model_led");
    let skip_review = st
        .and_then(|v| v.get("skip_review"))
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| route_decision.as_ref().is_some_and(|d| d.skip_review));
    let advisor_agent = st
        .and_then(|v| v.get("advisor_agent"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let advisor_asid = st
        .and_then(|v| v.get("advisor_asid"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let advisor_running = st
        .and_then(|v| v.get("advisor_task_id"))
        .and_then(|v| v.as_str())
        .is_some_and(|t| !t.is_empty());
    let advisor_summary = st
        .and_then(|v| v.get("advisor_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let subtasks: Vec<MaoSubtaskView> = top_subtasks
        .map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let files: Vec<MaoDeliverableFile> = st
        .and_then(|v| v.get("files"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    Some(MaoDeliverableFile {
                        path: f.get("path")?.as_str()?.to_string(),
                        additions: f.get("additions").and_then(|v| v.as_u64()).unwrap_or(0)
                            as usize,
                        deletions: f.get("deletions").and_then(|v| v.as_u64()).unwrap_or(0)
                            as usize,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let findings: Vec<MaoFinding> = st
        .and_then(|v| v.get("findings"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    Some(MaoFinding {
                        severity: f
                            .get("severity")
                            .and_then(|v| v.as_str())
                            .unwrap_or("medium")
                            .to_string(),
                        location: f
                            .get("location")
                            .and_then(|v| v.as_str())
                            .unwrap_or("workspace")
                            .to_string(),
                        message: f.get("message")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let steps: Vec<MaoStep> = st
        .and_then(|v| v.get("steps"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|step| {
                    let kind = match step
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("coding")
                    {
                        "route" | "plan" => MaoStepKind::Route,
                        "advisor" | "integrate" => MaoStepKind::Advisor,
                        "review" => MaoStepKind::Review,
                        "rework" => MaoStepKind::Rework,
                        "verdict" => MaoStepKind::Verdict,
                        "failover" => MaoStepKind::Failover,
                        "system" => MaoStepKind::System,
                        _ => MaoStepKind::Coding,
                    };
                    let status = match step
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("running")
                    {
                        "completed" | "done" => "completed",
                        "warning" => "warning",
                        "failed" => "failed",
                        "cancelled" => "cancelled",
                        _ => "running",
                    };
                    Some(MaoStep {
                        kind,
                        round: step.get("round").and_then(|v| v.as_u64()).unwrap_or(1) as u8,
                        title: step.get("title")?.as_str()?.to_string(),
                        detail: step
                            .get("detail")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        status,
                        asid: step
                            .get("asid")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        time_ms: step
                            .get("time_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(created_ms),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let updated_ms = steps
        .last()
        .map(|step| step.time_ms)
        .unwrap_or(created_ms)
        .max(created_ms);

    let auto_expand = matches!(phase, MaoPhase::ChangesRequested { .. }) || advisor_running;
    let gw_run = MaoRun {
        id: id.to_string(),
        computer: computer.to_string(),
        goal: goal.clone(),
        cwd,
        coder,
        reviewer,
        coder_asid: coder_asid.clone(),
        reviewer_asid,
        pending_reviewer_token: None,
        pending_review_diff: false,
        pre_review_msg_id: None,
        base_commit,
        base_commits,
        last_diff_fingerprint: None,
        snapshot_retries: 0,
        round,
        max_rounds,
        phase,
        files,
        coder_summary,
        review_summary,
        findings,
        steps,
        route_decision,
        worker_statuses,
        model_led,
        skip_review,
        advisor_agent,
        advisor_asid,
        advisor_running,
        advisor_summary,
        subtasks,
        expanded: auto_expand,
        created_ms,
        updated_ms,
    };

    let rev_pair_if_local = (matches!(gw_run.phase, MaoPhase::Reviewing { .. })
        && gw_run.reviewer.machine.is_none()
        && !gw_run.coder_asid.is_empty())
    .then(|| {
        gw_run
            .reviewer_asid
            .as_ref()
            .filter(|rev_id| !rev_id.is_empty())
            .map(|rev_id| (gw_run.coder_asid.clone(), rev_id.clone()))
    })
    .flatten();

    if !coder_asid.is_empty() {
        if let Some(orig) = st
            .and_then(|v| v.get("original_coder_title"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != coder_asid)
        {
            s.orchestration
                .preserved_titles
                .entry(coder_asid.clone())
                .or_insert_with(|| orig.to_string());
            if let Some(info) = s.sessions.iter_mut().find(|i| i.asid.0 == coder_asid) {
                info.title = s
                    .orchestration
                    .preserved_titles
                    .get(&coder_asid)
                    .cloned()
                    .unwrap_or_else(|| orig.to_string());
            }
        }
    }
    if gw_run.is_active() {
        s.orchestration.dismissed_runs.remove(id);
    }
    if !coder_asid.is_empty() && s.cfg.ui.mao.session_overrides.get(&coder_asid) != Some(&false) {
        s.orchestration.enabled_sessions.insert(coder_asid.clone());
    }

    if let Some(existing) = s.orchestration.runs.iter_mut().find(|r| {
        r.id == id
            || (!coder_asid.is_empty()
                && r.computer == computer
                && r.coder_asid == coder_asid
                && r.goal == goal)
    }) {
        if existing.steps.len() > gw_run.steps.len() && existing.is_active() {
            return None;
        }
        let was_same_rev = matches!(existing.phase, MaoPhase::Reviewing { .. })
            && existing.reviewer_asid == gw_run.reviewer_asid;
        let entered_decision_phase = matches!(gw_run.phase, MaoPhase::ChangesRequested { .. })
            && std::mem::discriminant(&existing.phase) != std::mem::discriminant(&gw_run.phase);
        // Preserve previously fetched `subtasks` on `GET /api/orchestrations` list syncs
        // (which don't include per-run task trees).
        let merged_subtasks = if top_subtasks.is_some() {
            gw_run.subtasks
        } else {
            existing.subtasks.clone()
        };
        *existing = MaoRun {
            id: existing.id.clone(),
            subtasks: merged_subtasks,
            expanded: existing.expanded || entered_decision_phase,
            ..gw_run
        };
        let snapshot = existing.clone();
        remember_run_child_contexts(s, &snapshot);
        return Some(if was_same_rev {
            None
        } else {
            rev_pair_if_local
        });
    }

    remember_run_child_contexts(s, &gw_run);
    s.orchestration.runs.push(gw_run);
    Some(rev_pair_if_local)
}

// ---- Tests --------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands::Command;
    use muqun_gateway::platform::discovery::{AgentAvailability, AgentFeatures};

    fn test_agent(id: &str, name: &str) -> AgentDiscoveryInfo {
        AgentDiscoveryInfo {
            id: id.into(),
            name: name.into(),
            kind: "native".into(),
            status: AgentAvailability::Connected,
            enabled: true,
            version: None,
            reason: None,
            endpoint: None,
            models: vec![],
            modes: vec![],
            features: AgentFeatures {
                streaming: true,
                reasoning_effort: true,
                model_selection: true,
                tool_approvals: true,
                worktrees: true,
                revert: true,
                staged_revert: false,
                inbox: true,
                modes: false,
                skills: true,
                slash_commands: false,
                compaction: false,
                background_shells: true,
                attachments: true,
                attachments_by_path: false,
                extra: Default::default(),
            },
        }
    }

    fn test_session(asid: &str, agent_id: &str, title: &str) -> AgentSessionInfo {
        serde_json::from_value(serde_json::json!({
            "asid": asid,
            "agent_id": agent_id,
            "title": title,
            "directory": "/tmp/repo",
            "status": "busy",
            "updated_ms": 1
        }))
        .unwrap()
    }

    fn test_text_item(
        id: &str,
        message_id: &str,
        text: &str,
    ) -> muqun_gateway::agents::TimelineItem {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "message_id": message_id,
            "role": "assistant",
            "part": { "type": "text", "text": text },
            "seq": 1,
            "updated_ms": 3,
            "ordinal": 0
        }))
        .unwrap()
    }

    #[test]
    fn verdict_parser_respects_explicit_last_marker_and_fallbacks() {
        assert_eq!(
            parse_review_verdict("Looks good.\nMAO_VERDICT: APPROVED"),
            ReviewVerdict::Approved {
                summary: "Looks good.".into()
            }
        );
        assert!(matches!(
            parse_review_verdict(
                "Note: MAO_VERDICT: APPROVED was mentioned in template, however null deref found.\nMAO_VERDICT: CHANGES_REQUESTED"
            ),
            ReviewVerdict::ChangesRequested { .. }
        ));
        assert!(matches!(
            parse_review_verdict("存在问题：缺少边界判断，建议修改"),
            ReviewVerdict::ChangesRequested { .. }
        ));
    }

    #[test]
    fn low_severity_only_findings_auto_approve_without_rework_loop() {
        let reply = "\
Overall implementation looks solid.\n\
- MAO_ISSUE: [LOW] src/lib.rs:12 | Minor docstring typo\n\
MAO_VERDICT: CHANGES_REQUESTED";

        let findings = parse_review_findings(reply);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, "low");
        assert!(matches!(
            parse_review_verdict(reply),
            ReviewVerdict::Approved { .. }
        ));
    }

    #[test]
    fn stagnant_rework_diff_short_circuits_ping_pong_loop() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao.enabled = true;
        s.cfg.ui.mao.max_rounds = 3;

        on_start_submitted(&mut s, "new-1", "Fix handler", "/tmp/repo", "claude", None);
        on_session_created(&mut s, 1, &test_session("coder-1", "claude", "Fix handler"));
        on_session_status(&mut s, "coder-1", AgentSessionStatus::Idle);
        let run_id = s.orchestration.runs[0].id.clone();

        on_review_ready(
            &mut s,
            &run_id,
            "M src/lib.rs".into(),
            vec![("src/lib.rs".into(), 10, 2)],
        );
        let rev_token = s.orchestration.runs[0].pending_reviewer_token.unwrap();
        on_session_created(&mut s, rev_token, &test_session("rev-1", "codex", "Review"));
        s.timelines
            .entry("rev-1".into())
            .or_default()
            .replace(vec![test_text_item(
                "r1",
                "m1",
                "Handle edge case.\nMAO_ISSUE: [HIGH] src/lib.rs:5 | Missing check\nMAO_VERDICT: CHANGES_REQUESTED",
            )]);
        on_session_status(&mut s, "rev-1", AgentSessionStatus::Idle);
        assert_eq!(s.orchestration.runs[0].phase, MaoPhase::Coding { round: 2 });
        while rx.try_recv().is_ok() {}

        // Rework round produces the exact same diff -> must short-circuit without dispatching Reviewer again.
        on_session_status(&mut s, "coder-1", AgentSessionStatus::Idle);
        while rx.try_recv().is_ok() {}
        on_review_ready(
            &mut s,
            &run_id,
            "M src/lib.rs".into(),
            vec![("src/lib.rs".into(), 10, 2)],
        );

        assert!(matches!(
            s.orchestration.runs[0].phase,
            MaoPhase::ChangesRequested { round: 2, .. }
        ));
        while let Ok(cmd) = rx.try_recv() {
            assert!(
                !matches!(cmd, Command::Compose(ComposeCommand::Submit { .. })),
                "stagnant diff must not spawn another reviewer pass"
            );
        }
    }

    #[test]
    fn empty_reviewer_reply_watchdog_unstalls_after_retry() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao.enabled = true;

        on_start_submitted(&mut s, "new-1", "Fix bug", "/tmp/repo", "claude", None);
        on_session_created(&mut s, 1, &test_session("coder-1", "claude", "Fix bug"));
        let run_id = s.orchestration.runs[0].id.clone();

        on_review_ready(
            &mut s,
            &run_id,
            "M src/lib.rs".into(),
            vec![("src/lib.rs".into(), 4, 1)],
        );
        let rev_token = s.orchestration.runs[0].pending_reviewer_token.unwrap();
        on_session_created(&mut s, rev_token, &test_session("rev-1", "codex", "Review"));
        while rx.try_recv().is_ok() {}

        // 1st empty idle -> requests snapshot retry.
        on_session_status(&mut s, "rev-1", AgentSessionStatus::Idle);
        assert_eq!(
            s.orchestration.runs[0].phase,
            MaoPhase::Reviewing { round: 1 }
        );
        assert_eq!(s.orchestration.runs[0].snapshot_retries, 1);

        // 2nd empty idle -> watchdog fail-open so pipeline never hangs in Reviewing.
        on_session_status(&mut s, "rev-1", AgentSessionStatus::Idle);
        assert!(matches!(
            s.orchestration.runs[0].phase,
            MaoPhase::ChangesRequested { round: 1, .. }
        ));
    }

    #[test]
    fn cheap_model_prefers_luna_and_serde_roundtrips_cleanly() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let mut codex = test_agent("codex", "Codex");
        codex.models = serde_json::from_value(serde_json::json!([
            {"id": "gpt-6.2-astra", "name": "GPT-6.2-Astra", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]},
            {"id": "gpt-6.1-terra", "name": "GPT-6.1 Terra", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "medium"]},
            {"id": "gpt-5.6-luna", "name": "GPT-5.6-Luna", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "medium", "high"]}
        ]))
        .unwrap();
        s.agents = vec![codex];
        // Configure an unavailable legacy model -> must auto-fallback to gpt-5.6-luna / low.
        s.cfg.ui.mao = MaoPrefs {
            enabled: true,
            reviewer: Some(MaoRoleConfig {
                agent: "codex".into(),
                model: Some(ModelRef {
                    provider_id: "openai".into(),
                    model_id: "gpt-5.1-codex-mini".into(),
                    variant: Some("low".into()),
                }),
                machine: None,
            }),
            max_rounds: 2,
            ..Default::default()
        };

        let picked_cheap = preferred_cheap_model(&s, "codex").expect("cheap model");
        assert_eq!(picked_cheap.model_id, "gpt-5.6-luna");
        assert_eq!(picked_cheap.variant.as_deref(), Some("low"));

        // Default / stale-model Reviewer fallback must pick the strongest reasoning model (`high` effort).
        let picked_strong = preferred_strong_reviewer_model(&s, "codex").expect("strong model");
        assert_eq!(picked_strong.model_id, "gpt-6.2-astra");
        assert_eq!(picked_strong.variant.as_deref(), Some("high"));

        let eff = effective_reviewer(&s, "claude");
        assert_eq!(eff.model.as_ref().unwrap().model_id, "gpt-6.2-astra");
        assert_eq!(eff.model.as_ref().unwrap().variant.as_deref(), Some("high"));

        // Explicit user-configured valid model & effort must always be honored verbatim!
        s.cfg.ui.mao.reviewer = Some(MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-6.1-terra".into(),
                variant: Some("medium".into()),
            }),
            machine: Some("mini".into()),
        });
        let user_eff = effective_reviewer(&s, "claude");
        assert_eq!(user_eff.model.as_ref().unwrap().model_id, "gpt-6.1-terra");
        assert_eq!(
            user_eff.model.as_ref().unwrap().variant.as_deref(),
            Some("medium")
        );
        assert_eq!(user_eff.machine.as_deref(), Some("mini"));

        on_start_submitted(&mut s, "new-1", "Persist check", "/tmp/repo", "codex", None);
        let json = serde_json::to_string(&s.orchestration.runs).unwrap();
        let decoded: Vec<MaoRun> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, s.orchestration.runs);
    }

    #[test]
    fn parses_structured_findings_and_strips_verdict_markers() {
        let reply = "\
Proxy validation still trusts the left-most forwarded header.\n\
- MAO_ISSUE: [HIGH] src/proxy.rs:88 | Validate trusted proxy hops right-to-left\n\
* MAO_ISSUE: [LOW] src/proxy_test.rs:14 | Add loopback test\n\
MAO_VERDICT: CHANGES_REQUESTED";

        let findings = parse_review_findings(reply);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].severity, "high");
        assert_eq!(findings[0].location, "src/proxy.rs:88");
        assert_eq!(
            findings[0].message,
            "Validate trusted proxy hops right-to-left"
        );
        assert_eq!(findings[1].severity, "low");

        let verdict = parse_review_verdict(reply);
        match verdict {
            ReviewVerdict::ChangesRequested { feedback } => {
                assert!(!feedback.contains("MAO_VERDICT:"));
                assert!(!feedback.contains("MAO_ISSUE:"));
                assert!(feedback.contains("left-most forwarded header"));
            }
            _ => panic!("expected changes requested"),
        }
    }

    #[test]
    fn skips_reviewer_when_coder_produces_no_code_changes() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao.enabled = true;

        on_start_submitted(
            &mut s,
            "new-1",
            "Explain architecture",
            "/tmp/repo",
            "claude",
            None,
        );
        on_session_created(
            &mut s,
            1,
            &test_session("coder-1", "claude", "Explain architecture"),
        );
        on_session_status(&mut s, "coder-1", AgentSessionStatus::Idle);
        while rx.try_recv().is_ok() {}

        let run_id = s.orchestration.runs[0].id.clone();
        on_review_ready(&mut s, &run_id, String::new(), Vec::new());

        assert!(matches!(
            s.orchestration.runs[0].phase,
            MaoPhase::Approved { round: 1, .. }
        ));
        assert!(s.orchestration.runs[0].reviewer_asid.is_none());
        while let Ok(cmd) = rx.try_recv() {
            assert!(
                !matches!(cmd, Command::Compose(ComposeCommand::Submit { .. })),
                "reviewer must not be dispatched on empty diff"
            );
        }
    }

    #[test]
    fn merges_gateway_orchestration_runs_from_hub_update() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let payload = serde_json::json!({
            "runs": [{
                "id": "gw-run-1",
                "owner": "dev-1",
                "created_ms": 1700000000000u64,
                "request": {
                    "client_ref": "c1",
                    "goal": "Fix webhook retry backoff",
                    "cwd": "/repo",
                    "coordinator": "claude",
                    "model": "anthropic/claude-haiku-4-5",
                    "variant": "low",
                    "reviewer": {
                        "agent": "codex",
                        "model": "openai/gpt-5.1-codex-mini",
                        "variant": "low"
                    },
                    "max_review_rounds": 2
                },
                "state": {
                    "round": 1,
                    "max_rounds": 2,
                    "mao_phase": "changes_requested",
                    "accepted": false,
                    "coder_asid": "coder-s1",
                    "reviewer_asid": "rev-s1",
                    "base_commit": "abc1234",
                    "files": [{"path": "src/webhook.rs", "additions": 12, "deletions": 3}],
                    "coder_summary": "Added capped exponential backoff.",
                    "review_summary": "Cap max retry delay at 30s.",
                    "findings": [{
                        "severity": "high",
                        "location": "src/webhook.rs:51",
                        "message": "Cap backoff delay to avoid overflow"
                    }],
                    "steps": [{
                        "kind": "review",
                        "round": 1,
                        "title": "Code review #1 · codex",
                        "detail": "Cap max retry delay at 30s.",
                        "status": "warning",
                        "asid": "rev-s1",
                        "time_ms": 1700000005000u64
                    }]
                }
            }]
        });

        on_gateway_orchestration(&mut s, "local", 1, Ok(payload));
        assert_eq!(s.orchestration.runs.len(), 1);
        let run = &s.orchestration.runs[0];
        assert_eq!(run.id, "gw-run-1");
        assert_eq!(run.files.len(), 1);
        assert_eq!(run.findings.len(), 1);
        assert_eq!(run.findings[0].severity, "high");
        assert!(matches!(
            run.phase,
            MaoPhase::ChangesRequested { round: 1, .. }
        ));
    }

    #[test]
    fn full_coder_review_rework_approved_loop() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao = MaoPrefs {
            enabled: true,
            reviewer: Some(MaoRoleConfig {
                agent: "codex".into(),
                model: Some(ModelRef {
                    provider_id: "openai".into(),
                    model_id: "gpt-5.3-codex".into(),
                    variant: Some("high".into()),
                }),
                machine: None,
            }),
            max_rounds: 2,
            ..Default::default()
        };

        // 1. User submits from Start composer -> pending run created.
        let pending = "new-1";
        on_start_submitted(
            &mut s,
            pending,
            "Implement feature X",
            "/tmp/repo",
            "claude",
            None,
        );
        assert_eq!(s.orchestration.runs.len(), 1);
        assert_eq!(s.orchestration.runs[0].phase, MaoPhase::Coding { round: 1 });

        // 2. Real Coder session created -> bound to run.
        on_session_created(
            &mut s,
            1,
            &test_session("coder-1", "claude", "Implement feature X"),
        );
        assert_eq!(s.orchestration.runs[0].coder_asid, "coder-1");

        // 3. Coder completes round 1 -> MaoPrepareReview sent.
        on_session_status(&mut s, "coder-1", AgentSessionStatus::Idle);
        let mut saw_prepare = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::MaoPrepareReview { coder_asid, .. } = cmd {
                assert_eq!(coder_asid, "coder-1");
                saw_prepare = true;
            }
        }
        assert!(saw_prepare);
        let run_id = s.orchestration.runs[0].id.clone();

        // 4. Diff ready -> spawns Reviewer session and captures changed files.
        on_review_ready(
            &mut s,
            &run_id,
            "M src/lib.rs".into(),
            vec![("src/lib.rs".into(), 18, 4)],
        );
        assert_eq!(s.orchestration.runs[0].files.len(), 1);
        assert_eq!(s.orchestration.runs[0].files[0].additions, 18);
        assert_eq!(
            s.orchestration.runs[0].phase,
            MaoPhase::Reviewing { round: 1 }
        );
        let rev_token = s.orchestration.runs[0].pending_reviewer_token.unwrap();
        let mut saw_rev_submit = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::Submit {
                target: Target::New { agent, model, .. },
                ..
            }) = cmd
            {
                assert_eq!(agent, "codex");
                assert_eq!(
                    model.as_ref().and_then(|m| m.variant.as_deref()),
                    Some("high")
                );
                saw_rev_submit = true;
            }
        }
        assert!(saw_rev_submit);

        // 5. Reviewer session created -> linked cleanly.
        on_session_created(&mut s, rev_token, &test_session("rev-1", "codex", "Review"));
        assert_eq!(
            s.orchestration.runs[0].reviewer_asid.as_deref(),
            Some("rev-1")
        );

        // 6. Reviewer finishes round 1 requesting changes -> automatic Rework Round 2.
        s.timelines
            .entry("rev-1".into())
            .or_default()
            .replace(vec![test_text_item(
                "t1",
                "m1",
                "Missing error check.\nMAO_VERDICT: CHANGES_REQUESTED",
            )]);
        on_session_status(&mut s, "rev-1", AgentSessionStatus::Idle);
        assert_eq!(s.orchestration.runs[0].phase, MaoPhase::Coding { round: 2 });
        let mut saw_rework_submit = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::Submit {
                target: Target::Session(asid),
                ..
            }) = cmd
            {
                assert_eq!(asid.0, "coder-1");
                saw_rework_submit = true;
            }
        }
        assert!(saw_rework_submit);

        // 7. Coder finishes round 2 -> diff ready -> Reviewer round 2 -> APPROVED!
        on_session_status(&mut s, "coder-1", AgentSessionStatus::Idle);
        on_review_ready(
            &mut s,
            &run_id,
            "M src/lib.rs (fixed)".into(),
            vec![("src/lib.rs".into(), 22, 5)],
        );
        assert_eq!(
            s.orchestration.runs[0].phase,
            MaoPhase::Reviewing { round: 2 }
        );

        s.timelines
            .entry("rev-1".into())
            .or_default()
            .replace(vec![test_text_item(
                "t2",
                "m2",
                "All checks pass.\nMAO_VERDICT: APPROVED",
            )]);
        on_session_status(&mut s, "rev-1", AgentSessionStatus::Idle);
        assert!(matches!(
            s.orchestration.runs[0].phase,
            MaoPhase::Approved { round: 2, .. }
        ));
    }

    #[test]
    fn session_scope_does_not_hijack_unrelated_existing_sessions() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao.enabled = true;
        s.selected = Some("existing-unrelated-1".into());

        // Start composer has MAO enabled, but an unrelated existing session is not automatically hijacked.
        assert!(is_slot_enabled(&s, Slot::Start));
        assert!(!is_slot_enabled(&s, Slot::Session));
        on_session_submitted(&mut s, "existing-unrelated-1", "Quick question");
        assert!(s.orchestration.runs.is_empty());

        // Explicitly toggling MAO inside that session enables it for that session only.
        toggle_enabled(&mut s, Slot::Session);
        assert!(is_slot_enabled(&s, Slot::Session));
        on_session_submitted(&mut s, "existing-unrelated-1", "Implement feature Y");
        assert_eq!(s.orchestration.runs.len(), 1);
        assert_eq!(s.orchestration.runs[0].coder_asid, "existing-unrelated-1");
    }

    #[test]
    fn gateway_dispatch_start_and_cross_machine_reviewer_control_actions() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "Local Gateway".into();
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao = MaoPrefs {
            enabled: true,
            reviewer: Some(MaoRoleConfig {
                agent: "codex".into(),
                model: Some(ModelRef {
                    provider_id: "openai".into(),
                    model_id: "gpt-5.6-luna".into(),
                    variant: Some("low".into()),
                }),
                machine: Some("mac-studio".into()),
            }),
            max_rounds: 3,
            ..Default::default()
        };
        s.pending_start = Some(("new-7".into(), 7));
        s.selected = Some("new-7".into());
        s.echo_sent("new-7", 7, "Cross-machine refactor".into(), &[], None);

        assert!(dispatch_gateway_start(
            &mut s,
            "new-7",
            7,
            "Cross-machine refactor",
            "/tmp/repo",
            "claude",
            None,
            None,
            None,
            &[],
        ));

        let mut start_ticket = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                ticket,
                request: crate::hub::OrchestrationRequest::Start(body),
                ..
            } = cmd
            {
                assert_eq!(body["coordinator"], "claude");
                assert_eq!(body["auto_approve"], true);
                assert_eq!(body["reviewer"]["agent"], "codex");
                assert_eq!(body["reviewer"]["machine"], "mac-studio");
                assert_eq!(body["max_review_rounds"], 3);
                start_ticket = Some(ticket);
            }
        }
        let ticket = start_ticket.expect("gateway orchestration start dispatched");

        // Simulate Gateway response adopting the created Coder session.
        on_gateway_orchestration(
            &mut s,
            "local",
            ticket,
            Ok(serde_json::json!({
                "run": {
                    "id": "o_gw_99",
                    "owner": "local",
                    "created_ms": 1700000000000u64,
                    "request": {
                        "client_ref": "c99",
                        "goal": "Cross-machine refactor",
                        "cwd": "/tmp/repo",
                        "coordinator": "claude",
                        "reviewer": {
                            "agent": "codex",
                            "model": "openai/gpt-5.6-luna",
                            "variant": "low",
                            "machine": "mac-studio"
                        },
                        "max_review_rounds": 3
                    },
                    "state": {
                        "round": 1,
                        "max_rounds": 3,
                        "mao_phase": "coding",
                        "accepted": false,
                        "coder_asid": "coder-gw-99",
                        "steps": []
                    }
                },
                "coder": { "agent": "claude", "asid": "coder-gw-99" }
            })),
        );
        assert_eq!(s.selected.as_deref(), Some("coder-gw-99"));
        assert!(s.orchestration.is_session_enabled("coder-gw-99"));
        assert_eq!(
            s.orchestration.runs[0].reviewer.machine.as_deref(),
            Some("mac-studio")
        );
        // Echo must leave `Sending` immediately once Gateway accepts the orchestration.
        assert_eq!(
            s.echoes
                .get("coder-gw-99")
                .and_then(|list| list.first())
                .map(|e| e.state),
            Some(super::super::echo::EchoState::Sent)
        );
        // Wrapped provider user row reconciles and drops the optimistic echo cleanly.
        s.timelines
            .entry("coder-gw-99".into())
            .or_default()
            .replace(vec![serde_json::from_value(serde_json::json!({
                "id": "u1",
                "message_id": "m_u1",
                "role": "user",
                "part": {
                    "type": "text",
                    "text": "Implement and verify the user goal carefully. Honor repository instructions, run relevant checks/tests to confirm your changes work cleanly, and finish with changed files, commands executed, and results.\n\nUser goal:\nCross-machine refactor\n\nYou were started for a Muqun task: call tasks.complete."
                },
                "seq": 1,
                "updated_ms": 2,
                "ordinal": 0
            }))
            .unwrap()]);
        s.echo_rows("coder-gw-99");
        assert!(
            s.echoes
                .get("coder-gw-99")
                .is_none_or(|list| list.is_empty()),
            "optimistic echo should reconcile against wrapped orchestration prompt"
        );

        // Control actions on o_* runs forward to Gateway endpoints (with optional extra rework note).
        s.orchestration.rework_note = TextEdit::new("Also add a regression unit test.");
        s.orchestration.rework_note_run = Some("o_gw_99".into());
        continue_rework(&mut s, "o_gw_99");
        assert!(s.orchestration.rework_note.text.is_empty());
        mark_approved(&mut s, "o_gw_99");
        cancel_run(&mut s, "o_gw_99");
        let mut saw = (false, false, false);
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration { request, .. } = cmd {
                match request {
                    crate::hub::OrchestrationRequest::Rework { run, feedback, .. }
                        if run == "o_gw_99" =>
                    {
                        assert!(feedback
                            .as_deref()
                            .is_some_and(|f| f.contains("regression unit test")));
                        saw.0 = true;
                    }
                    crate::hub::OrchestrationRequest::Approve(run) if run == "o_gw_99" => {
                        saw.1 = true;
                    }
                    crate::hub::OrchestrationRequest::Cancel(run) if run == "o_gw_99" => {
                        saw.2 = true;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(saw, (true, true, true));

        // Active Gateway run polling emits Read(id) and throttles rapid repeats.
        s.orchestration.runs[0].phase = MaoPhase::Reviewing { round: 1 };
        s.orchestration.last_gateway_poll_ms = 0;
        poll_active_gateway_runs(&mut s, false);
        let mut reads = 0usize;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Read(id),
                ..
            } = cmd
            {
                assert_eq!(id, "o_gw_99");
                reads += 1;
            }
        }
        assert_eq!(reads, 1);
        poll_active_gateway_runs(&mut s, false);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn gateway_start_without_coder_asid_marks_echo_sent_and_adopts_on_followup_sync() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "Local Gateway".into();
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.cfg.ui.mao.enabled = true;
        s.pending_start = Some(("new-11".into(), 11));
        s.selected = Some("new-11".into());
        s.echo_sent("new-11", 11, "Move ready cards to review".into(), &[], None);

        assert!(dispatch_gateway_start(
            &mut s,
            "new-11",
            11,
            "Move ready cards to review",
            "/tmp/repo",
            "claude",
            None,
            None,
            None,
            &[],
        ));
        let mut start_ticket = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                ticket,
                request: crate::hub::OrchestrationRequest::Start(_),
                ..
            } = cmd
            {
                start_ticket = Some(ticket);
            }
        }
        let ticket = start_ticket.expect("start command dispatched");

        // LocalHub / async response without `coder.asid` must still mark echo Sent (not Failed)
        // and schedule a follow-up Read for deferred session adoption.
        on_gateway_orchestration(
            &mut s,
            "local",
            ticket,
            Ok(serde_json::json!({
                "run": {
                    "id": "o_local_11",
                    "owner": "local",
                    "created_ms": 1700000000000u64,
                    "request": {
                        "client_ref": "c11",
                        "goal": "Move ready cards to review",
                        "cwd": "/tmp/repo",
                        "coordinator": "claude",
                        "reviewer": { "agent": "codex" }
                    }
                },
                "phase": "working"
            })),
        );
        assert_eq!(
            s.echoes
                .get("new-11")
                .and_then(|list| list.first())
                .map(|e| e.state),
            Some(super::super::echo::EchoState::Sent)
        );
        assert!(s
            .orchestration
            .pending_start_runs
            .contains_key("o_local_11"));
        let mut saw_read = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Read(id),
                ..
            } = cmd
            {
                if id == "o_local_11" {
                    saw_read = true;
                }
            }
        }
        assert!(
            saw_read,
            "expected follow-up Read for deferred coder binding"
        );

        // Follow-up Read response delivers canonical coder_asid -> adopts session & migrates echo.
        on_gateway_orchestration(
            &mut s,
            "local",
            999,
            Ok(serde_json::json!({
                "run": {
                    "id": "o_local_11",
                    "owner": "local",
                    "created_ms": 1700000000000u64,
                    "request": {
                        "client_ref": "c11",
                        "goal": "Move ready cards to review",
                        "cwd": "/tmp/repo",
                        "coordinator": "claude",
                        "reviewer": { "agent": "codex" }
                    },
                    "state": {
                        "round": 1,
                        "max_rounds": 2,
                        "mao_phase": "coding",
                        "accepted": false,
                        "coder_asid": "coder-real-11",
                        "steps": []
                    }
                }
            })),
        );
        assert_eq!(s.selected.as_deref(), Some("coder-real-11"));
        assert!(!s
            .orchestration
            .pending_start_runs
            .contains_key("o_local_11"));
        assert_eq!(
            s.echoes
                .get("coder-real-11")
                .and_then(|list| list.first())
                .map(|e| e.state),
            Some(super::super::echo::EchoState::Sent)
        );

        // Canonical user row arrives -> echo reconciles cleanly.
        s.timelines
            .entry("coder-real-11".into())
            .or_default()
            .replace(vec![serde_json::from_value(serde_json::json!({
                "id": "u11",
                "message_id": "m_u11",
                "role": "user",
                "part": { "type": "text", "text": "Move ready cards to review" },
                "seq": 1,
                "updated_ms": 2,
                "ordinal": 0
            }))
            .unwrap()]);
        s.echo_rows("coder-real-11");
        assert!(s
            .echoes
            .get("coder-real-11")
            .is_none_or(|list| list.is_empty()));
    }

    #[test]
    fn conversational_followups_bypass_mao_orchestration_creation() {
        for q in [
            "你改了什么？ 为什么现在发消息明明发出去了还显示发送中",
            "还差哪些没有好的？ 你改了什么今天",
            "权限管理做哪里了",
            "那具体来说要怎样做？ 会不会把项目搞烂了",
            "每个消息都走一遍流程么？？",
            "what changed in this commit?",
        ] {
            assert!(
                is_conversational_query(q),
                "expected conversational query to bypass MAO: {q}"
            );
        }
        for cmd in [
            "修复 warm_agent 目录校验并补单测",
            "帮我把这个按钮改一下，改成双行布局",
            "把好了的card 移到 review里面",
            "Implement rate limiting for /api/search",
        ] {
            assert!(
                !is_conversational_query(cmd),
                "expected actionable task to remain eligible for MAO: {cmd}"
            );
        }
    }

    #[test]
    fn dispatch_gateway_start_includes_user_agent_pool_and_auto_failover() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "gateway".into();
        s.cfg.ui.mao.auto_failover = true;
        s.cfg.ui.mao.agent_pool = vec![
            MaoRoleConfig {
                agent: "claude".into(),
                model: Some(ModelRef {
                    provider_id: "anthropic".into(),
                    model_id: "claude-opus-4-6".into(),
                    variant: Some("high".into()),
                }),
                machine: None,
            },
            MaoRoleConfig {
                agent: "codex".into(),
                model: Some(ModelRef {
                    provider_id: "openai".into(),
                    model_id: "gpt-5.6".into(),
                    variant: None,
                }),
                machine: Some("mini".into()),
            },
        ];

        assert!(dispatch_gateway_start(
            &mut s,
            "new-99",
            99,
            "Refactor auth middleware",
            "/tmp",
            "claude",
            None,
            None,
            None,
            &[],
        ));
        let mut body = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Start(payload),
                ..
            } = cmd
            {
                body = Some(payload);
            }
        }
        let body = body.expect("expected orchestration start command");
        assert_eq!(body["auto_failover"], true);
        let pool = body["agent_pool"].as_array().expect("agent_pool array");
        assert_eq!(pool.len(), 2);
        assert_eq!(pool[0]["agent"], "claude");
        assert_eq!(pool[0]["model"], "anthropic/claude-opus-4-6");
        assert_eq!(pool[0]["variant"], "high");
        assert_eq!(pool[1]["agent"], "codex");
        assert_eq!(pool[1]["machine"], "mini");
    }

    #[test]
    fn merge_gateway_run_reflects_active_failover_coder_and_step() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let raw = serde_json::json!({
            "id": "o_fo_1",
            "created_ms": 1000,
            "request": {
                "goal": "Implement pool",
                "cwd": "/tmp",
                "coordinator": "claude",
                "reviewer": { "agent": "codex" }
            },
            "state": {
                "mao_phase": "coding",
                "round": 1,
                "max_rounds": 2,
                "coder_asid": "codex-fo-asid",
                "active_coder": { "agent": "codex", "model": "openai/gpt-5.6" },
                "failover_count": 1,
                "steps": [
                    {
                        "kind": "failover",
                        "round": 1,
                        "title": "Auto-switched Coder: claude → codex (openai/gpt-5.6)",
                        "detail": "rate limit reached",
                        "status": "warning",
                        "time_ms": 1001
                    }
                ]
            }
        });
        assert!(merge_gateway_run(&mut s, "local", &raw, None).is_some());
        let run = s.orchestration.runs.last().unwrap();
        assert_eq!(run.coder.agent, "codex");
        assert_eq!(
            run.coder.model.as_ref().map(|m| m.model_id.as_str()),
            Some("gpt-5.6")
        );
        assert_eq!(run.steps[0].kind, MaoStepKind::Failover);
    }

    #[test]
    fn session_mao_toggle_off_persists_across_gateway_sync_and_reopen() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
        s.selected = Some("sess-keep-off".into());

        // Turn ON for this session -> persisted in session_overrides.
        toggle_enabled(&mut s, Slot::Session);
        assert!(is_slot_enabled(&s, Slot::Session));
        assert_eq!(
            s.cfg.ui.mao.session_overrides.get("sess-keep-off"),
            Some(&true)
        );

        // Turn OFF for this session -> persisted as false.
        toggle_enabled(&mut s, Slot::Session);
        assert!(!is_slot_enabled(&s, Slot::Session));
        assert_eq!(
            s.cfg.ui.mao.session_overrides.get("sess-keep-off"),
            Some(&false)
        );

        // Gateway syncs an active or historical run for this session -> must NOT re-enable it!
        let gw_run = serde_json::json!({
            "id": "o_hist_1",
            "created_ms": 1000,
            "request": {
                "goal": "Earlier task",
                "cwd": "/tmp",
                "coordinator": "claude",
                "reviewer": { "agent": "codex" }
            },
            "state": {
                "mao_phase": "coding",
                "round": 1,
                "max_rounds": 2,
                "coder_asid": "sess-keep-off",
                "steps": []
            }
        });
        assert!(merge_gateway_run(&mut s, "local", &gw_run, None).is_some());
        assert!(
            !is_slot_enabled(&s, Slot::Session),
            "Gateway sync must never flip a user-disabled session back to enabled"
        );

        // Switching to another session and coming back keeps it OFF.
        s.selected = Some("sess-other".into());
        assert!(!is_slot_enabled(&s, Slot::Session));
        s.selected = Some("sess-keep-off".into());
        assert!(!is_slot_enabled(&s, Slot::Session));
    }

    #[test]
    fn session_custom_mao_config_overrides_global_without_affecting_other_sessions() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "gateway".into();
        s.agents = vec![
            test_agent("claude", "Claude"),
            test_agent("codex", "Codex"),
            test_agent("antigravity", "Antigravity"),
        ];
        // Global defaults: reviewer = codex, max_rounds = 2, auto_failover = true.
        s.cfg.ui.mao.reviewer = Some(MaoRoleConfig {
            agent: "codex".into(),
            model: None,
            machine: None,
        });
        s.cfg.ui.mao.max_rounds = 2;
        s.cfg.ui.mao.auto_failover = true;

        // Both Session A and Session B inherit global defaults initially.
        assert_eq!(
            effective_reviewer_for(&s, "claude", Some("sess-a")).agent,
            "codex"
        );
        assert_eq!(effective_max_rounds(&s, Some("sess-a")), 2);
        assert!(effective_auto_failover(&s, Some("sess-a")));

        // Customize ONLY Session A via Slot::Session.
        s.selected = Some("sess-a".into());
        set_reviewer_agent(&mut s, MaoMenuAnchor::SessionComposer, "antigravity".into());
        set_max_rounds(&mut s, MaoMenuAnchor::SessionComposer, 4);
        toggle_auto_failover(&mut s, MaoMenuAnchor::SessionComposer);

        // Session A uses its own overrides; global & Session B are untouched!
        assert!(has_session_config_override(&s, Some("sess-a")));
        assert!(!has_session_config_override(&s, Some("sess-b")));
        assert_eq!(
            effective_reviewer_for(&s, "claude", Some("sess-a")).agent,
            "antigravity"
        );
        assert_eq!(effective_max_rounds(&s, Some("sess-a")), 4);
        assert!(!effective_auto_failover(&s, Some("sess-a")));

        assert_eq!(
            s.cfg.ui.mao.reviewer.as_ref().map(|r| r.agent.as_str()),
            Some("codex")
        );
        assert_eq!(s.cfg.ui.mao.max_rounds, 2);
        assert!(s.cfg.ui.mao.auto_failover);
        assert_eq!(
            effective_reviewer_for(&s, "claude", Some("sess-b")).agent,
            "codex"
        );
        assert_eq!(effective_max_rounds(&s, Some("sess-b")), 2);
        assert!(effective_auto_failover(&s, Some("sess-b")));

        // Gateway dispatch for Session A carries Session A's custom config.
        assert!(dispatch_gateway_start(
            &mut s,
            "sess-a",
            101,
            "Task on A",
            "/tmp",
            "claude",
            None,
            None,
            Some("sess-a"),
            &[],
        ));
        let mut body_a = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Start(payload),
                ..
            } = cmd
            {
                body_a = Some(payload);
            }
        }
        let body_a = body_a.expect("dispatch payload for A");
        assert_eq!(body_a["reviewer"]["agent"], "antigravity");
        assert_eq!(body_a["max_review_rounds"], 4);
        assert_eq!(body_a["auto_failover"], false);

        // Resetting Session A restores global inheritance.
        reset_session_mao_config(&mut s, MaoMenuAnchor::SessionComposer);
        assert!(!has_session_config_override(&s, Some("sess-a")));
        assert_eq!(
            effective_reviewer_for(&s, "claude", Some("sess-a")).agent,
            "codex"
        );
        assert_eq!(effective_max_rounds(&s, Some("sess-a")), 2);
        assert!(effective_auto_failover(&s, Some("sess-a")));
    }

    #[test]
    fn agent_default_failover_does_not_leak_original_model_and_adopts_fallback_session() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "gateway".into();
        s.selected = Some("existing-claude-1".into());
        s.echo_sent("existing-claude-1", 44, "Fix bug".into(), &[], None);
        s.orchestration
            .gateway_start_tokens
            .insert(700, ("existing-claude-1".into(), 44));

        // Pre-dispatch failover switched from claude (with explicit model) to codex (agent default).
        let payload = serde_json::json!({
            "run": {
                "id": "o_fo_default_1",
                "created_ms": 2000,
                "request": {
                    "goal": "Fix bug",
                    "cwd": "/tmp",
                    "coordinator": "claude",
                    "model": "anthropic/claude-opus-4-6",
                    "variant": "high",
                    "machine": "mini",
                    "reviewer": { "agent": "antigravity" }
                },
                "state": {
                    "mao_phase": "coding",
                    "round": 1,
                    "max_rounds": 2,
                    "coder_asid": "codex-fallback-2",
                    "active_coder": { "agent": "codex" },
                    "failover_count": 1,
                    "steps": []
                }
            },
            "coder": {
                "agent": "codex",
                "asid": "codex-fallback-2"
            }
        });
        on_gateway_orchestration(&mut s, "local", 700, Ok(payload));

        // 1. Coder role must NOT inherit claude's model/variant/machine!
        let run = s.orchestration.runs.last().unwrap();
        assert_eq!(run.coder.agent, "codex");
        assert!(run.coder.model.is_none());
        assert!(run.coder.machine.is_none());

        // 2. Existing session failover created a new session stub and focused it!
        assert!(s.session_by_id("codex-fallback-2").is_some());
        assert_eq!(s.selected.as_deref(), Some("codex-fallback-2"));
    }

    #[test]
    fn orchestration_preserves_original_session_title_while_allowing_manual_rename() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "gateway".into();
        s.sessions
            .push(test_session("orig-1", "claude", "我的原始会话标题"));
        s.selected = Some("orig-1".into());
        toggle_enabled(&mut s, Slot::Session);

        assert!(dispatch_gateway_start(
            &mut s,
            "orig-1",
            12,
            "帮我修一下样式",
            "/tmp",
            "claude",
            None,
            None,
            Some("orig-1"),
            &[],
        ));

        // Agent/backend tries to overwrite the session title during MAO rework.
        s.merge_sessions(vec![test_session(
            "orig-1",
            "claude",
            "[MAO Automated Rework · Round 2/2] 帮我修一下样式",
        )]);
        assert_eq!(
            s.session_by_id("orig-1").map(|i| i.title.as_str()),
            Some("我的原始会话标题")
        );

        // Explicit manual user rename still updates the preserved title cleanly.
        on_user_renamed_session(&mut s, "orig-1", "手动改的新标题");
        s.merge_sessions(vec![test_session("orig-1", "claude", "任何自动生成标题")]);
        assert_eq!(
            s.session_by_id("orig-1").map(|i| i.title.as_str()),
            Some("手动改的新标题")
        );
    }

    #[test]
    fn signal_cascade_session_grouping_hidden_children_advisor_and_selective_rework() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.hub_label = "gateway".into();
        s.agents = vec![
            test_agent("claude", "Claude"),
            test_agent("cursor", "Cursor"),
            test_agent("codex", "Codex"),
        ];

        // 1. Two turns in the same primary session (`sess-1`) group into 1 primary session row,
        //    while internal reviewer/advisor/subtask sessions are marked hidden from Recent Sessions.
        let turn1 = serde_json::json!({
            "run": {
                "id": "o_turn_1",
                "created_ms": 1000,
                "request": {
                    "goal": "First turn",
                    "cwd": "/tmp/repo",
                    "coordinator": "claude",
                    "reviewer": { "agent": "cursor" },
                    "max_review_rounds": 2
                },
                "state": {
                    "mao_phase": "approved",
                    "round": 1,
                    "max_rounds": 2,
                    "coder_asid": "sess-1",
                    "reviewer_asid": "rev-1",
                    "skip_review": true,
                    "route_decision": {
                        "engine": "signal_cascade",
                        "action": "direct_fast",
                        "cache_warm": true,
                        "skip_review": true,
                        "chosen_agent": "claude",
                        "reason": "Warm session cache on claude · lightweight query",
                        "latency_ms": 1,
                        "candidates": [
                            { "spec": { "agent": "claude" }, "health": "healthy" },
                            { "spec": { "agent": "codex" }, "health": "exhausted", "reason": "rate limit" }
                        ]
                    },
                    "steps": []
                }
            },
            "subtasks": []
        });
        let turn2 = serde_json::json!({
            "run": {
                "id": "o_turn_2",
                "created_ms": 2000,
                "request": {
                    "goal": "Implement lean router",
                    "cwd": "/tmp/repo",
                    "coordinator": "claude",
                    "reviewer": { "agent": "cursor" },
                    "max_review_rounds": 2
                },
                "state": {
                    "mao_phase": "coding",
                    "round": 1,
                    "max_rounds": 2,
                    "coder_asid": "sess-1",
                    "reviewer_asid": "rev-2",
                    "advisor_asid": "adv-2",
                    "steps": []
                }
            },
            "subtasks": [
                {
                    "task_id": "t_sub_1",
                    "title": "Run tests",
                    "goal": "cargo test",
                    "kind": "delegation",
                    "state": "working",
                    "agent_id": "cursor",
                    "asid": "sub-asid-1",
                    "updated_ms": 2005
                }
            ]
        });
        on_gateway_orchestration(&mut s, "local", 1, Ok(turn1));
        on_gateway_orchestration(&mut s, "local", 2, Ok(turn2));

        let groups = s.orchestration.grouped_sessions(Filter::All);
        assert_eq!(
            groups.len(),
            1,
            "two turns in one primary session must collapse into 1 row"
        );
        assert_eq!(groups[0].0.id, "o_turn_2");
        assert_eq!(groups[0].1, 2);
        assert!(!s.orchestration.is_internal_child_session("sess-1"));
        assert!(s.orchestration.is_internal_child_session("rev-1"));
        assert!(s.orchestration.is_internal_child_session("rev-2"));
        assert!(s.orchestration.is_internal_child_session("adv-2"));
        assert!(s.orchestration.is_internal_child_session("sub-asid-1"));

        // 2. Ask Advisor emits `OrchestrationRequest::AskAdvisor`.
        ask_gateway_advisor(&mut s, "o_turn_2", Some("Check edge cases".into()));
        let mut saw_advisor = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request:
                    crate::hub::OrchestrationRequest::AskAdvisor {
                        run,
                        question,
                        agent,
                    },
                ..
            } = cmd
            {
                assert_eq!(run, "o_turn_2");
                assert_eq!(question.as_deref(), Some("Check edge cases"));
                assert_eq!(agent, None);
                saw_advisor = true;
            }
        }
        assert!(saw_advisor);

        // 3. Selective findings rework excludes unchecked finding index.
        let run2 = s
            .orchestration
            .runs
            .iter_mut()
            .find(|r| r.id == "o_turn_2")
            .unwrap();
        run2.phase = MaoPhase::ChangesRequested {
            round: 1,
            feedback: "Fix issues".into(),
        };
        run2.findings = vec![
            MaoFinding {
                severity: "high".into(),
                location: "a.rs:1".into(),
                message: "Bug 1".into(),
            },
            MaoFinding {
                severity: "low".into(),
                location: "b.rs:2".into(),
                message: "Nit 2".into(),
            },
        ];
        toggle_finding_selected(&mut s, "o_turn_2", 1);
        continue_rework(&mut s, "o_turn_2");
        let mut saw_rework = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request:
                    crate::hub::OrchestrationRequest::Rework {
                        run,
                        selected_findings,
                        ..
                    },
                ..
            } = cmd
            {
                assert_eq!(run, "o_turn_2");
                assert_eq!(selected_findings, Some(vec![0]));
                saw_rework = true;
            }
        }
        assert!(saw_rework);
    }

    #[test]
    fn universal_task_classification_dir_grouping_and_error_humanization() {
        let general = MaoRun {
            id: "o_gen".into(),
            goal: "Draft Q3 pricing plan".into(),
            findings: vec![MaoFinding {
                severity: "high".into(),
                location: "Pricing · Legacy users".into(),
                message: "Explain migration protection".into(),
            }],
            ..Default::default()
        };
        assert!(!is_code_task(&general));

        let mut code = MaoRun {
            id: "o_code".into(),
            files: [
                "desktop/locales/desktop/en.json",
                "desktop/locales/desktop/zh-CN.json",
                "desktop/locales/desktop/ja.json",
                "desktop/locales/desktop/ko.json",
                "src/orchestration/routes.rs",
            ]
            .into_iter()
            .map(|p| MaoDeliverableFile {
                path: p.into(),
                additions: 10,
                deletions: 2,
            })
            .collect(),
            ..Default::default()
        };
        assert!(is_code_task(&code));

        let groups = group_files_by_dir(&code.files);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].dir, "desktop/locales/desktop/");
        assert_eq!(groups[0].files.len(), 4);
        assert_eq!(groups[0].additions, 40);
        assert_eq!(groups[0].deletions, 8);
        assert_eq!(groups[1].dir, "src/orchestration/");
        assert_eq!(groups[1].files.len(), 1);

        code.findings.push(MaoFinding {
            severity: "high".into(),
            location: "src/orchestration/routes.rs:10".into(),
            message: "Fix".into(),
        });
        let raw =
            "Reviewer dispatch failed: no terminal session '0facb893-322a-41a5-8419-b65bcc398e2d'";
        let human = humanize_failure_reason(&code, raw, Language::En);
        assert!(
            !human.contains("0facb893"),
            "humanized message should not expose raw internal UUID: {human}"
        );
        assert!(human.contains("findings were preserved"));
    }

    #[test]
    fn disabling_mao_plugin_gates_start_session_and_banner() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.ui.mao.enabled = true;
        s.selected = Some("s1".into());
        s.orchestration.enabled_sessions.insert("s1".into());
        s.cfg.ui.mao.session_overrides.insert("s1".into(), true);

        assert!(plugin_enabled(&s));
        assert!(is_start_enabled(&s));
        assert!(is_slot_enabled(&s, Slot::Start));
        assert!(is_slot_enabled(&s, Slot::Session));
        assert!(is_session_mao_enabled(&s, "s1"));

        s.cfg.plugins_disabled.insert("mao".into());

        assert!(!plugin_enabled(&s));
        assert!(!is_start_enabled(&s));
        assert!(!is_slot_enabled(&s, Slot::Start));
        assert!(!is_slot_enabled(&s, Slot::Session));
        assert!(!is_session_mao_enabled(&s, "s1"));

        on_start_submitted(&mut s, "new-99", "Fix bug", "/tmp/repo", "claude", None);
        assert!(s.orchestration.runs.is_empty());
        assert!(!dispatch_gateway_start(
            &mut s,
            "new-99",
            1,
            "Fix bug",
            "/tmp/repo",
            "claude",
            None,
            None,
            None,
            &[],
        ));
        let k = Kit::neutral(true);
        assert!(session_banner(&s, &k).is_none());
    }

    #[test]
    fn per_tile_banner_priority_grouping_and_candidate_dedup() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("sess-running".into());

        let done_run = MaoRun {
            id: "o_done".into(),
            coder_asid: "sess-done".into(),
            phase: MaoPhase::Approved {
                round: 1,
                summary: "ok".into(),
            },
            updated_ms: 300,
            ..Default::default()
        };
        let running_run = MaoRun {
            id: "o_run".into(),
            coder_asid: "sess-running".into(),
            phase: MaoPhase::Coding { round: 1 },
            updated_ms: 200,
            ..Default::default()
        };
        let attention_run = MaoRun {
            id: "o_attn".into(),
            coder_asid: "sess-attn".into(),
            phase: MaoPhase::ChangesRequested {
                round: 1,
                feedback: "fix".into(),
            },
            updated_ms: 100,
            ..Default::default()
        };
        s.orchestration.runs = vec![done_run, running_run, attention_run];

        // Priority order in Filter::All: Needs decision -> Running -> Completed.
        let ordered: Vec<&str> = s
            .orchestration
            .grouped_sessions(Filter::All)
            .into_iter()
            .map(|(r, _)| r.id.as_str())
            .collect();
        assert_eq!(ordered, vec!["o_attn", "o_run", "o_done"]);

        // Per-tile banner renders independently for unfocused split tile (`sess-attn`)
        // even while `s.selected` is `sess-running`.
        let k = Kit::neutral(true);
        assert!(session_banner_for(&s, &k, "sess-running", true).is_some());
        assert!(session_banner_for(&s, &k, "sess-attn", true).is_some());
        assert!(session_banner_for(&s, &k, "sess-unknown", true).is_none());

        // Candidate health strip drops bare `antigravity` when concrete models exist.
        let candidates = vec![
            MaoCandidateStatus {
                agent: "codex".into(),
                model: None,
                health: "healthy".into(),
                reason: None,
                remaining_pct: Some(75),
            },
            MaoCandidateStatus {
                agent: "antigravity".into(),
                model: None,
                health: "healthy".into(),
                reason: None,
                remaining_pct: Some(80),
            },
            MaoCandidateStatus {
                agent: "antigravity".into(),
                model: Some("antigravity/gemini-4-neon".into()),
                health: "healthy".into(),
                reason: None,
                remaining_pct: Some(80),
            },
            MaoCandidateStatus {
                agent: "antigravity".into(),
                model: Some("antigravity/gemini-4-carbon".into()),
                health: "healthy".into(),
                reason: None,
                remaining_pct: Some(80),
            },
        ];
        assert!(candidate_health_strip(&s, &k, &candidates, "test").is_some());
    }

    #[test]
    fn on_demand_audit_and_cross_computer_ids_dispatch_cleanly() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.demo = false;
        s.hub_label = "This computer".into();
        s.agents = vec![
            test_agent("claude", "Claude Code"),
            test_agent("codex", "Codex"),
        ];
        let mut sess = test_session("sess-dev-1", "claude", "Implement feature X");
        sess.directory = Some("/tmp/repo".into());
        s.sessions = vec![sess];
        s.cfg.ui.mao.reviewer = Some(MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-5-codex".into(),
                variant: Some("high".into()),
            }),
            machine: Some("mini".into()),
        });

        // 1. Cross-computer `computer_ids` flow through `dispatch_gateway_start_with_computers`.
        let computer_ids = vec!["srv_mini_1".to_string()];
        assert!(dispatch_gateway_start_with_computers(
            &mut s,
            "sess-dev-1",
            42,
            "Build on @mini and verify",
            "/tmp/repo",
            "claude",
            None,
            None,
            Some("sess-dev-1"),
            &[],
            &computer_ids,
        ));
        let mut saw_computer_ids = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Start(body),
                ..
            } = cmd
            {
                assert_eq!(body["computer_ids"], serde_json::json!(["srv_mini_1"]));
                assert_eq!(body["reviewer"]["agent"], "codex");
                assert_eq!(body["reviewer"]["model"], "openai/gpt-5-codex");
                assert_eq!(body["reviewer"]["variant"], "high");
                assert_eq!(body["reviewer"]["machine"], "mini");
                saw_computer_ids = true;
            }
        }
        assert!(saw_computer_ids);

        // 2. 1-click `audit_session` emits `AuditStart` with user-configured Reviewer & scope.
        audit_session(&mut s, "sess-dev-1", Some("branch"));
        let mut saw_audit = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::AuditStart(body),
                ..
            } = cmd
            {
                assert_eq!(body["asid"], "sess-dev-1");
                assert_eq!(body["scope"], "branch");
                assert_eq!(body["reviewer"]["agent"], "codex");
                assert_eq!(body["reviewer"]["model"], "openai/gpt-5-codex");
                assert_eq!(body["reviewer"]["variant"], "high");
                assert_eq!(body["reviewer"]["machine"], "mini");
                saw_audit = true;
            }
        }
        assert!(saw_audit);
    }

    #[test]
    fn quota_exhausted_session_renders_banner_and_switches_to_user_configured_fallback() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![
            test_agent("claude", "Claude Code"),
            test_agent("cursor", "Cursor"),
            test_agent("codex", "Codex"),
        ];
        let mut sess = test_session("sess-q1", "claude", "Refactor auth");
        sess.directory = Some("/tmp/auth-repo".into());
        s.sessions = vec![sess];
        s.selected = Some("sess-q1".into());
        // User explicitly configured `codex` (gpt-5-codex · high) ahead of `cursor` in pool.
        s.cfg.ui.mao.agent_pool = vec![MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-5-codex".into(),
                variant: Some("high".into()),
            }),
            machine: None,
        }];
        s.account_limits.insert(
            "claude".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": false,
                "limits": []
            })),
        );

        let k = Kit::neutral(true);
        assert!(
            session_banner_for(&s, &k, "sess-q1", false).is_some(),
            "quota-exhausted ordinary session must surface 1-click switch banner"
        );

        switch_session_to_fallback(&mut s, "sess-q1");
        let mut submitted_agent = None;
        let mut submitted_model = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::Submit {
                target: Target::New { agent, model, .. },
                deliver: Deliver::Prompt(prompt),
                ..
            }) = cmd
            {
                assert!(prompt.contains("git status"));
                submitted_agent = Some(agent);
                submitted_model = model;
            }
        }
        assert_eq!(submitted_agent.as_deref(), Some("codex"));
        assert_eq!(
            submitted_model.as_ref().map(|m| m.model_id.as_str()),
            Some("gpt-5-codex")
        );
    }

    #[test]
    fn model_led_run_suppresses_unused_reviewer_and_recommended_setup_skips_low_quota() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let mut agy = test_agent("antigravity", "Antigravity");
        agy.models = serde_json::from_value(serde_json::json!([
            {"id": "gemini-3.8-flash", "name": "Gemini 3.8 Flash", "providerId": "antigravity", "supportsReasoning": false, "reasoningEffortTiers": []},
            {"id": "gemini-4-carbon", "name": "Gemini 4 Carbon", "providerId": "antigravity", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]}
        ]))
        .unwrap();
        let mut codex = test_agent("codex", "Codex");
        codex.models = serde_json::from_value(serde_json::json!([
            {"id": "gpt-6.2-sol", "name": "GPT-6.2-Sol", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]},
            {"id": "gpt-6.2-astra", "name": "GPT-6.2-Astra", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]},
            {"id": "gpt-6-luna", "name": "GPT-6-Luna", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "medium", "high"]}
        ]))
        .unwrap();
        let mut opencode = test_agent("opencode", "OpenCode");
        opencode.models = serde_json::from_value(serde_json::json!([
            {"id": "hy4-flash", "name": "HY4 Flash", "providerId": "opencode-go", "supportsReasoning": false, "reasoningEffortTiers": []}
        ]))
        .unwrap();
        let claude = test_agent("claude", "Claude Code");
        let cursor = test_agent("cursor", "Cursor");
        s.agents = vec![agy, codex, opencode, claude, cursor];

        // Simulate Claude at 2% low quota and Cursor at 0% exhausted quota, Antigravity at 97%, Codex at 47%.
        s.account_limits.insert(
            "antigravity".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": true,
                "limits": [{"id": "antigravity-gemini", "windows": [{"id": "w1", "unit": "percent", "remaining": 97.0}]}]
            })),
        );
        s.account_limits.insert(
            "codex".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": true,
                "limits": [{"id": "codex", "windows": [{"id": "w1", "unit": "percent", "remaining": 47.0}]}]
            })),
        );
        s.account_limits.insert(
            "claude".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": true,
                "limits": [{"id": "claude", "windows": [{"id": "w1", "unit": "percent", "remaining": 2.0}]}]
            })),
        );
        s.account_limits.insert(
            "cursor".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": false,
                "limits": []
            })),
        );

        apply_recommended_shepherd_pools(&mut s);
        assert_eq!(s.cfg.ui.mao.shepherd_pool.len(), 2);
        assert_eq!(s.cfg.ui.mao.shepherd_pool[0].agent, "antigravity");
        assert_eq!(
            s.cfg.ui.mao.shepherd_pool[0]
                .model
                .as_ref()
                .map(|m| m.model_id.as_str()),
            Some("gemini-4-carbon")
        );
        assert_eq!(s.cfg.ui.mao.shepherd_pool[1].agent, "codex");
        assert_eq!(
            s.cfg.ui.mao.shepherd_pool[1]
                .model
                .as_ref()
                .map(|m| m.model_id.as_str()),
            Some("gpt-6.2-astra")
        );
        assert!(
            !s.cfg
                .ui
                .mao
                .agent_pool
                .iter()
                .any(|w| w.agent == "claude" || w.agent == "cursor"),
            "recommended worker pool must exclude low-quota Claude (2%) and exhausted Cursor (0%)"
        );
        assert_eq!(s.cfg.ui.mao.agent_pool[0].agent, "opencode");

        // Model-led turn with a stale weak Reviewer in `request.reviewer` must NOT render external review or scratch files.
        let raw = serde_json::json!({
            "id": "o_model_led_11",
            "created_ms": 1000,
            "request": {
                "goal": "Fix UI styles",
                "cwd": "/home/ryu/Work/muqun/gateway-desktop",
                "coordinator": "antigravity",
                "model": "antigravity/gemini-4-carbon",
                "auto_review": false,
                "reviewer": {
                    "agent": "codex",
                    "model": "openai/gpt-5.6-luna",
                    "variant": "low"
                }
            },
            "state": {
                "mao_phase": "approved",
                "verdict": "model_led",
                "round": 1,
                "max_rounds": 2,
                "coder_asid": "sess-main-11",
                "coder_summary": "All checks passed.",
                "review_summary": "Completed by Lead Model (model-led orchestration; use Ask Advisor anytime for a second opinion).",
                "files": [
                    {"path": "desktop/src/ui/orchestration.rs", "additions": 40, "deletions": 10},
                    {"path": "/home/ryu/.gemini/antigravity-cli/brain/3439/scratch/e2e.py", "additions": 492, "deletions": 20}
                ],
                "steps": []
            }
        });
        assert!(merge_gateway_run(&mut s, "local", &raw, None).is_some());
        let run = s.orchestration.runs.last().unwrap();
        assert!(run.model_led);
        assert!(!run.has_external_review());
        assert_eq!(run.clean_review_summary(), "");
        let visible = run.workspace_files();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].path, "desktop/src/ui/orchestration.rs");
        assert!(is_session_mao_enabled(&s, "sess-main-11"));

        // Shepherd lead promotion enforces configured reasoning effort (`variant`) even when model_id matches.
        let mut custom = s.cfg.ui.mao.clone();
        custom.enabled = true;
        custom.shepherd_pool = vec![MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-6.2-astra".into(),
                variant: Some("medium".into()),
            }),
            machine: None,
        }];
        save_mao_prefs(&mut s, custom);
        assert_eq!(s.start_agent, "codex");
        assert_eq!(
            s.start_model.as_ref().and_then(|m| m.variant.as_deref()),
            Some("medium")
        );
        let stale_low = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-6.2-astra".into(),
            variant: Some("low".into()),
        };
        let promoted =
            resolve_shepherd_lead_for_new_start(&s, "codex", Some(&stale_low)).expect("promote");
        assert_eq!(
            promoted.model.as_ref().and_then(|m| m.variant.as_deref()),
            Some("medium")
        );

        // Completed Shepherd roles never stay stuck on "Running · Active tool" from an unclosed
        // historical shell/tool call, and truncated summaries expand from the loaded timeline.
        let stale_tool: muqun_gateway::agents::TimelineItem =
            serde_json::from_value(serde_json::json!({
                "id": "t-stale",
                "message_id": "m-1",
                "role": "assistant",
                "part": {
                    "type": "shell",
                    "shell_id": "sh-1",
                    "command": "rg -n foo",
                    "output": "",
                    "status": "running"
                },
                "updated_ms": 1u64,
                "seq": 1u64,
            }))
            .unwrap();
        let full_reply_text = "#968 建议先改卡片再开工。对照 Osuki 主分支和 `venue-mini`，**有两处可以直接纠正现状描述**。\n\n| 卡片条目 | 建议怎么改 |\n|---|---|\n| **§3 取消原因** | 补齐小程序入口 [订单 API](/tmp/api.ts:450) |";
        let full_reply: muqun_gateway::agents::TimelineItem =
            serde_json::from_value(serde_json::json!({
                "id": "m-full",
                "message_id": "m-2",
                "role": "assistant",
                "part": {
                    "type": "text",
                    "text": full_reply_text
                },
                "updated_ms": 2u64,
                "seq": 2u64,
            }))
            .unwrap();
        s.timelines
            .entry("sess-main-11".into())
            .or_default()
            .replace(vec![stale_tool, full_reply]);
        let kit = rune_kit::Kit::neutral(true);
        let snap = inspect_agent_live(
            &s,
            &kit,
            Some("sess-main-11"),
            false,
            crate::config::Language::En,
        );
        assert_eq!(snap.status_label, "Completed");
        assert!(!snap.activity_line.contains("Active tool"));

        s.orchestration.runs.last_mut().unwrap().coder_summary =
            concise_excerpt(full_reply_text, 48);
        let recovered = full_or_saved_coder_summary(&s, s.orchestration.runs.last().unwrap());
        assert_eq!(recovered.as_ref(), full_reply_text);
    }
}
