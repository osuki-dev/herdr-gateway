use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use super::client::AcpRetirement;
use super::idle::{IdleSignals, IdleVerdict, Warm};
use super::mapper::{self, Permission, Projection};
use super::operations::{self, PromptCapabilities};
use super::recovery::{self, Checkpoint, NativeSnapshot, TurnEvidence};
use super::session_models;
use super::{AcpClient, AcpEvent};
use crate::agents::adapters::codex::process_tree::ProcessKey;
use crate::agents::adapters::inbox::{Delivery, Inbox, Queued};
use crate::agents::adapters::memory_mirror::{MemoryMirror, SessionPatch};
use crate::agents::domain::*;
use crate::agents::ports::agent::{
    AgentError, AgentFuture, AgentPort, AttachmentMode, FileDiffItem,
};
use crate::agents::ports::mirror::{AgentSessionSnapshot, SessionMirrorPort};
use std::marker::PhantomData;
use std::path::PathBuf;

fn is_orchestration_title_noise(title: &str) -> bool {
    let trimmed = title.trim_start();
    trimmed.starts_with("[MAO ")
        || trimmed.starts_with("MAO Rework")
        || trimmed.starts_with("MAO Automated Rework")
        || trimmed.starts_with("MAO Manual Rework")
        || trimmed.starts_with("MAO Code Review")
        || trimmed.starts_with("Implement and verify the user goal carefully.")
        || trimmed.starts_with("You are the designated **Read-Only Code Reviewer**")
}

/// Native launch and verified differences; protocol lifecycle is shared.
/// An agent whose bypass is a launch flag: the session's child is started
/// again with `before` ahead of and `after` behind its arguments, and `env`
/// added to its environment.
pub struct LaunchBypass {
    pub before: &'static [&'static str],
    pub after: &'static [&'static str],
    pub env: &'static [(&'static str, &'static str)],
}

/// The agent's independent select-valued permission control.
pub struct ConfigBypass {
    pub id: &'static str,
    pub enabled: &'static str,
    pub disabled: &'static str,
}

pub trait AcpProvider: Send + Sync + 'static {
    const KIND: &'static str;
    const LABEL: &'static str;
    const ARGS: &'static [&'static str];
    /// Provider-specific launch policy; never persisted to the user's environment.
    const ENV: &'static [(&'static str, &'static str)] = &[];
    const REQUIRE_MESSAGE_ID: bool;
    const MODEL_SELECTION: bool;
    const SESSION_NOTICES: bool = false;
    const TRANSCRIPT_USAGE: bool = false;
    const IDLE_RETIREMENT: bool = false;
    /// How long a child stays warm after its last turn or explicit open
    /// before idle retirement is considered, unless the agent's
    /// `idle_timeout_secs` says otherwise. Longer where starting a child is
    /// slow (a sign-in round trip), as every release makes the next open cold.
    const IDLE_TIMEOUT: Duration = Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS);
    /// How long `initialize` may take; a runner that downloads the agent on
    /// first use needs longer than a normal request.
    const INITIALIZE_TIMEOUT: Duration = RPC_TIMEOUT;
    /// Permission modes belong to the session (`session/set_mode`) and are
    /// offered as its modes. Off where a mode change persists elsewhere.
    const SESSION_MODES: bool = false;
    /// The agent's own bypass-everything permission modes, by the ids its
    /// `modes.availableModes` uses, most specific first. The App's
    /// auto-approve switch selects the first one the live session offers
    /// (`session/set_mode`); empty where the agent has no such mode.
    const BYPASS_MODES: &'static [&'static str] = &[];
    /// An independent session permission selector, separate from autonomy modes.
    const BYPASS_CONFIG: Option<ConfigBypass> = None;
    /// Advertised informational commands whose reply repeats prior turn usage.
    const NON_INFERENCE_COMMANDS: &'static [&'static str] = &[];
    /// The agent's bypass is a launch flag, not a session mode: the App's
    /// switch relaunches that session's child with the flag added or removed
    /// and loads the same session again.
    const LAUNCH_BYPASS: Option<LaunchBypass> = None;
    /// A prompt sent while a turn runs may be steered into it
    /// (`_session/steering`, initialize `_meta.steering.supported`).
    const STEERING: bool = false;
    /// Advertise form elicitation; questions arrive as `elicitation/create`.
    const FORM_ELICITATION: bool = false;
    /// What the agent's own tool vocabulary means for a permission: the
    /// `rawInput` fields, in order, that carry an execute permission's
    /// complete shell command (the ACP convention is `command`; an agent whose
    /// own tool schema names it differently lists that name here, so the
    /// App's shell scanner always receives the real command and no unknown
    /// shape is guessed at), and the App action of each tool whose `kind` the
    /// agent does not state.
    const PERMISSION_FIELDS: mapper::PermissionFields = mapper::PERMISSION_FIELDS;
    /// The session takes an appended system prompt (`systemPrompt` on
    /// `session/new`, `session/load`, `session/resume`).
    const SYSTEM_PROMPT: bool = false;
    /// Without a proven system prompt, the task sentence is appended to a
    /// task's first prompt ([`AgentPort::task_sentence_in_prompt`]).
    const TASK_SENTENCE_IN_PROMPT: bool = false;
    /// The native command that renames a session without a model turn.
    const RENAME_COMMAND: Option<&'static str> = None;
    /// What the agent's own session registry says of session `id` in the
    /// child under `process` (a turn, background command or subagent still
    /// running is `Active`), or `None` for an agent that keeps none. Asked
    /// before every idle retirement ([`super::idle`]).
    fn registry_work(_directory: &str, _id: &str, _process: u32) -> Option<super::idle::Work> {
        None
    }
    /// `transcript_modified` changes with every write of the session's
    /// native store, so a quiet store is evidence for idle retirement.
    const STORE_ACTIVITY: bool = false;
    /// A live update that starts work outliving its tool call (a command
    /// sent to the background). Its generation is never idle-retired.
    fn starts_background_work(_update: &Value) -> bool {
        false
    }
    /// The `_meta` sent with `mcpServers` on `session/new`, `session/load`,
    /// `session/resume` and `session/fork`, if any.
    fn session_meta(_mcp_servers: &Value) -> Option<Value> {
        None
    }
    /// `session/delete` deletes any saved session, loaded or not (Claude
    /// Code: the SDK's transcript delete), so every listed session may be
    /// deleted, not only those this Gateway created.
    const DELETE_LISTED: bool = false;
    /// The session modes the agent always offers (`SESSION_MODES`), listed
    /// before any session has reported its own.
    fn static_modes() -> Vec<ModeInfo> {
        Vec::new()
    }
    fn recovery_snapshot<'a>(
        _binary: &'a str,
        _directory: &'a str,
        _id: &'a str,
        _stop: &'a CancellationToken,
    ) -> AgentFuture<'a, NativeSnapshot> {
        unsupported("read-only native recovery evidence")
    }
    const PROVIDER_CONFIG: bool = true;
    const EFFORT_CONFIG: &'static str = "effort";
    fn session_metadata<'a>(
        rows: Vec<Value>,
        _stop: &'a CancellationToken,
    ) -> AgentFuture<'a, Vec<Value>> {
        Box::pin(async move { Ok(rows) })
    }
    fn global_catalog<'a>(
        _binary: &'a str,
        _directory: &'a str,
        _stop: &'a CancellationToken,
    ) -> AgentFuture<'a, AgentCatalog> {
        unsupported("global ACP model catalog")
    }
    /// How long a successful global catalog is reused. Discovery asks on
    /// every refresh, and each lookup launches a native process.
    const CATALOG_TTL: Duration = Duration::from_secs(60);
    /// Where the agent reads skills from on disk, so the skills among its
    /// listed slash commands can be offered as skills too
    /// ([`super::skills`]). `None` for an agent that lists no skills as
    /// commands.
    const SKILL_LAYOUT: Option<&'static super::skills::SkillLayout> = None;
    /// Cheap token that changes whenever the native saved-session store does.
    /// While it holds, a listing stays valid for `SESSION_STORE_MAX_AGE`, so
    /// periodic Home refreshes do not launch a process to learn nothing new.
    fn session_store_fingerprint() -> Option<u64> {
        None
    }
    /// Tracked via live ACP notifications (`observe_*`) and RPC errors so
    /// `AgentSessionManager`'s 30s `AccountLimitsCache` invalidates immediately.
    const USES_LIVE_LIMITS_EPOCH: bool = false;
    fn observe_authenticate(_store: &ObservedLimitsStore, _result: &Value) {}
    /// An opaque key of the account the agent's single stored login names
    /// now, which a child started now runs as. A child started as another
    /// account than the limits read last saw ([`ObservedLimitsStore::account`])
    /// is retired once idle (`retire_idle`): `agy` writes the login it holds
    /// back to the shared slot, so a kept child would bring an old login back.
    fn signed_in_account<'a>(_stop: &'a CancellationToken) -> AgentFuture<'a, Option<u64>> {
        Box::pin(async { Ok(None) })
    }
    fn observe_usage_update(_store: &ObservedLimitsStore, _update: &Value) {}
    fn observe_notice(_store: &ObservedLimitsStore, _update: &Value) {}
    /// Whether an error notice proves this ACP child's in-memory model catalog
    /// lost the session's active model mapping (for example `agy acp`'s
    /// `unknown model key MODEL_PLACEHOLDER_M*: model not found` after a failed
    /// background `fetchAvailableModels` refresh), requiring the child process
    /// to be parked and reloaded cleanly before the next turn.
    fn is_poisoned_model_catalog_notice(_update: &Value) -> bool {
        false
    }
    /// Optional provider-specific clarification of a cryptic native notice
    /// before it is projected onto the user-facing timeline.
    fn rewrite_notice(_update: &Value) -> Option<Value> {
        None
    }
    fn observe_turn_end(_store: &ObservedLimitsStore) {}
    fn observe_rpc_error(_store: &ObservedLimitsStore, _error: &Value) {}
    fn account_limits<'a>(
        _binary: &'a str,
        _directory: &'a str,
        _stop: &'a CancellationToken,
    ) -> AgentFuture<'a, crate::agents::domain::account_limits::AccountLimits> {
        unsupported("ACP account limits")
    }
    fn account_limits_with_state<'a>(
        binary: &'a str,
        directory: &'a str,
        _store: &'a ObservedLimitsStore,
        _signin_failure: Option<u64>,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, crate::agents::domain::account_limits::AccountLimits> {
        Self::account_limits(binary, directory, stop)
    }
    fn safe_error_message(_: &Value) -> Option<&'static str> {
        None
    }
    /// Whether [`Self::live_timeline`] reads the native store. Without it a
    /// terminal-held session's history is read by loading it in a private
    /// child that is shut down at once, and is not followed.
    const LIVE_TIMELINE: bool = false;
    /// History of a session another process (a terminal) is writing, read
    /// from the native store without loading it. See [`TerminalBridge`].
    fn live_timeline<'a>(
        _directory: &'a str,
        _id: &'a str,
        _stop: &'a CancellationToken,
    ) -> AgentFuture<'a, Vec<TimelineItem>> {
        unsupported("reading a session held by a terminal")
    }
    /// Whether [`Self::preview_timeline`] can read recent messages directly
    /// from the native store without spawning an ACP child.
    const PREVIEW_TIMELINE: bool = false;
    /// Whether [`Self::preview_timeline`] requires the session's working
    /// directory to locate the transcript on disk (true for Claude Code).
    const PREVIEW_NEEDS_DIRECTORY: bool = false;
    fn preview_timeline<'a>(
        _directory: &'a str,
        _id: &'a str,
        _limit: usize,
        _stop: &'a CancellationToken,
    ) -> AgentFuture<'a, Vec<TimelineItem>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// The model and effort the native store says the session last ran
    /// with, applied when it is loaded so it does not fall back to the
    /// agent's default. `None` when the store records none.
    fn transcript_model<'a>(
        _directory: &'a str,
        _id: &'a str,
    ) -> AgentFuture<'a, Option<TranscriptModel>> {
        Box::pin(async { Ok(None) })
    }
    /// The session's cumulative token usage as the native store records it,
    /// for an agent whose prompt responses carry none. Replaces the
    /// response-derived total wherever it is known.
    fn transcript_usage<'a>(
        _directory: &'a str,
        _id: &'a str,
    ) -> AgentFuture<'a, Option<TokensUsage>> {
        Box::pin(async { Ok(None) })
    }
    /// When that store last changed for `id`, to notice terminal progress.
    fn transcript_modified(_directory: &str, _id: &str) -> Option<std::time::SystemTime> {
        None
    }
    /// An agent that refuses every session until the client sends ACP
    /// `authenticate`, even with a login already stored on the computer.
    const AUTHENTICATE: Option<Authenticate> = None;
    /// Rows for `session/list` read from the native store without starting
    /// the agent, or `None` to ask the agent itself. `owned` names the
    /// sessions this Gateway created, which are always listed.
    fn offline_sessions<'a>(
        _directory: Option<&'a str>,
        _owned: HashSet<String>,
        _stop: &'a CancellationToken,
    ) -> Option<AgentFuture<'a, Vec<Value>>> {
        None
    }
    /// `session/list` rows for conversations a terminal holds that
    /// [`Self::offline_sessions`] does not list (a store `agent acp` does
    /// not read), or `None` when there is no such store.
    fn terminal_sessions<'a>(
        _ids: Vec<String>,
        _stop: &'a CancellationToken,
    ) -> Option<AgentFuture<'a, Vec<Value>>> {
        None
    }
    /// Asked before a child is started, for an agent whose `authenticate`
    /// opens a browser sign-in when no login is stored: `Ok(false)` refuses
    /// with `AUTHENTICATE.refusal` and nothing is spawned.
    fn signed_in<'a>(
        _binary: &'a str,
        _stop: &'a CancellationToken,
    ) -> Option<AgentFuture<'a, bool>> {
        None
    }
}

/// A session that another process on this computer (a terminal) has open.
/// The driver never starts a second agent process for it: history is read
/// from the native store, and input belongs to that terminal, not here.
#[derive(Clone, Debug)]
pub struct TerminalLive {
    pub runtime: SessionRuntime,
}

/// Finds the sessions another process on this computer holds open.
pub trait TerminalBridge: Send + Sync {
    fn live<'a>(&'a self, ids: &'a [String]) -> AgentFuture<'a, HashMap<String, TerminalLive>>;
    /// Conversations the terminals hold, listed or not.
    fn held(&self) -> AgentFuture<'_, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

type TerminalHistory = (Option<std::time::SystemTime>, Vec<TimelineItem>);

/// How long a terminal-held transcript is followed after input from here.
const TERMINAL_FOLLOW: Duration = Duration::from_secs(600);

/// How the driver starts its ACP child when it is not `binary` with
/// [`AcpProvider::ARGS`]: a runner's arguments and the child's environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcpLaunch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// `authenticate` with a stored login. Without one the agent starts an
/// interactive sign-in and never answers in time, so a refusal or timeout
/// means "not signed in here": `refusal` says so in the user's terms.
pub struct Authenticate {
    pub method: &'static str,
    pub timeout: Duration,
    pub refusal: &'static str,
}

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
const RETIREMENT_TIMEOUT: Duration = Duration::from_secs(15);
// At most 8 MiB of serialized dormant info, plus bounded map/index overhead.
const MAX_DORMANT_SESSIONS: usize = 512;
const MAX_DORMANT_INFO_BYTES: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 16;
const MAX_LIST_PAGES: usize = 64;
/// Session-level updates (title, usage, catalog, mode, config) replayed by
/// `session/load` wait for its response; the timeline streams past them.
const MAX_DEFERRED_REPLAY_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEFERRED_REPLAY_UPDATES: usize = 10_000;
const SESSION_METADATA_TTL: Duration = Duration::from_secs(30);
/// How long a workspace's skill names on disk are reused by the catalog.
const SKILLS_TTL: Duration = Duration::from_secs(60);
/// One workspace's skill names, and when they were read.
type ScannedSkills = (tokio::time::Instant, Arc<HashSet<String>>);
/// Workspaces whose skill names are kept.
const MAX_SKILL_SCANS: usize = 64;
const SESSION_LIST_TTL: Duration = SESSION_METADATA_TTL;
const SESSION_STORE_MAX_AGE: Duration = Duration::from_secs(600);
const MAX_LIST_SCOPES: usize = 4;
const MAX_CACHED_LIST_ROWS: usize = 4096;

struct CachedSessionList {
    directory: Option<String>,
    listed_at: tokio::time::Instant,
    fingerprint: Option<u64>,
    sessions: Vec<AgentSessionInfo>,
}

impl CachedSessionList {
    fn fresh(&self, fingerprint: Option<u64>) -> bool {
        let age = self.listed_at.elapsed();
        age < SESSION_LIST_TTL
            || (fingerprint.is_some()
                && self.fingerprint == fingerprint
                && age < SESSION_STORE_MAX_AGE)
    }
}

struct SessionMetadata {
    listed_at: tokio::time::Instant,
    /// The store token taken before this listing, as `CachedSessionList`.
    fingerprint: Option<u64>,
    sessions: HashMap<String, AgentSessionInfo>,
}

impl SessionMetadata {
    /// The store has not changed since this snapshot, which therefore still
    /// names every saved session: an identity it lacks is absent, not stale.
    fn unchanged(&self, fingerprint: Option<u64>) -> bool {
        fingerprint.is_some()
            && self.fingerprint == fingerprint
            && self.listed_at.elapsed() < SESSION_STORE_MAX_AGE
    }
}

struct SessionState {
    info: AgentSessionInfo,
    /// ACP `sessionId` for RPC. Equals `info.asid` except after an empty
    /// launch-bypass rebind, where the App keeps the old asid and ACP talks
    /// to a fresh native identity that was never saved under the old one.
    native_id: String,
    catalog: AgentCatalog,
    config: Value,
    owned_mutations: bool,
    usage: mapper::SessionUsage,
    ignore_turn_usage: bool,
    projection: Projection,
    permissions: HashMap<String, Permission>,
    last_activity: tokio::time::Instant,
    recovery: Option<RecoveryEvidence>,
    prompt_checkpoint: Option<Checkpoint>,
    prompt_user_digest: Option<String>,
    turn_had_output: bool,
    /// A permission request of this turn the Gateway could not read and
    /// refused; the turn is reported failed instead of ending silently.
    refused_permission: Option<AgentErrorInfo>,
    forms: HashMap<String, super::elicitation::Elicitation>,
    /// A native command runs that leaves no rows (rename).
    hidden_command: bool,
    /// This generation started work that outlives its tool call.
    background_work: bool,
    /// The child's process tree before any work: read at the start and
    /// again just before the first prompt (`None` when unreadable).
    process_baseline: Option<HashSet<ProcessKey>>,
    prompted: bool,
    /// The permission mode the session ran in before auto-approve put it
    /// into a bypass mode, so switching auto-approve off restores it.
    restore_mode: Option<String>,
}

impl SessionState {
    fn acp_id(&self) -> &str {
        &self.native_id
    }
}

/// The mode the App's auto-approve switch selects, if a change is needed.
///
/// On: the first of the provider's `bypass` ids the session `offered`,
/// unless `current` already is one. Off: the mode remembered from before
/// (`restore`) when still offered, else `default`; nothing when the session
/// is not in bypass. `Err` says why the agent cannot do it, in its terms.
fn bypass_transition(
    current: Option<&str>,
    offered: &[String],
    bypass: &[&str],
    enabled: bool,
    restore: Option<&str>,
) -> Result<Option<String>, &'static str> {
    let offers = |mode: &str| offered.iter().any(|offered| offered == mode);
    let in_bypass = current.is_some_and(|mode| bypass.contains(&mode));
    if enabled {
        if in_bypass {
            return Ok(None);
        }
        return bypass
            .iter()
            .find(|mode| offers(mode))
            .map(|mode| Some((*mode).to_owned()))
            .ok_or("does not offer its bypass mode in this session");
    }
    if !in_bypass {
        return Ok(None);
    }
    restore
        .filter(|mode| offers(mode) && !bypass.contains(mode))
        .or_else(|| offers("default").then_some("default"))
        .map(|mode| Some(mode.to_owned()))
        .ok_or("offers no mode to return to in this session")
}

/// The permission mode ids this session offers: its catalog's (a provider
/// with `SESSION_MODES`) and whatever `modes.availableModes` the agent
/// itself reported, in that order, without repeats.
fn permission_modes(state: &SessionState) -> Vec<String> {
    let mut ids: Vec<String> = state.catalog.modes.iter().map(|m| m.id.clone()).collect();
    for mode in mapper::session_modes(&state.config).0 {
        if !ids.contains(&mode.id) {
            ids.push(mode.id);
        }
    }
    ids
}

#[derive(Clone)]
enum RecoveryEvidence {
    Loaded(Checkpoint),
    Turn {
        before: Checkpoint,
        expected: TurnEvidence,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DormantKind {
    Parked,
    Unexpected,
}

#[derive(Clone)]
struct DormantSession {
    info: AgentSessionInfo,
    owned_mutations: bool,
    kind: DormantKind,
    complete_metadata: bool,
}

fn dormant_metadata_fits(info: &AgentSessionInfo) -> bool {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_DORMANT_INFO_BYTES.saturating_sub(self.0) {
                return Err(std::io::Error::other("dormant metadata byte budget"));
            }
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(0), info).is_ok()
}

fn parked_runtime() -> SessionRuntime {
    SessionRuntime {
        transcript: Some(TranscriptSource::Snapshot),
        source: RuntimeSource::Native,
        interaction: RuntimeInteraction::Native,
        status: Some(TerminalRuntimeStatus::Idle),
        terminal: None,
        reason: Some(RuntimeReason::NotLoaded),
    }
}

fn parked_metadata_fits(info: &AgentSessionInfo) -> bool {
    if !dormant_metadata_fits(info) {
        return false;
    }
    let mut parked = info.clone();
    parked.runtime = Some(parked_runtime());
    dormant_metadata_fits(&parked)
}

impl DormantSession {
    fn new(info: &AgentSessionInfo, owned_mutations: bool, kind: DormantKind) -> Self {
        let complete_metadata = dormant_metadata_fits(info);
        let info = if complete_metadata {
            info.clone()
        } else {
            // Display reads retain the full title in the bounded mirror. Do
            // not duplicate an oversized native JSON tree in another store.
            let mut compact = mapper::session(
                &info.asid.0,
                info.directory.as_deref().unwrap_or_default(),
                &Value::Null,
            );
            compact.status = AgentSessionStatus::Unknown;
            compact.runtime = Some(SessionRuntime {
                transcript: Some(TranscriptSource::Snapshot),
                source: RuntimeSource::Native,
                interaction: RuntimeInteraction::Unavailable,
                status: Some(TerminalRuntimeStatus::Unknown),
                terminal: None,
                reason: Some(RuntimeReason::NotLoaded),
            });
            if !dormant_metadata_fits(&compact) {
                compact.directory = None;
            }
            compact
        };
        Self {
            info,
            owned_mutations,
            kind,
            complete_metadata,
        }
    }

    fn overlay(&self, info: &mut AgentSessionInfo) {
        if self.complete_metadata {
            *info = self.info.clone();
        } else {
            info.status = self.info.status;
            info.runtime = self.info.runtime.clone();
        }
    }
}

/// Shared per-driver store for account rate-limit & tier facts observed on
/// live ACP traffic (`authenticate`, `usage_update`, `notice`, RPC errors).
#[derive(Default)]
pub struct ObservedLimitsStore {
    inner: StdMutex<Value>,
    epoch: AtomicU64,
}

impl ObservedLimitsStore {
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// The account the stored login named at the last limits read.
    pub fn account(&self) -> Option<u64> {
        self.read(|state| state.get("account").and_then(Value::as_u64))
    }

    pub fn record_account(&self, account: u64) {
        self.update(|state| {
            if !state.is_object() {
                *state = json!({});
            }
            let Some(root) = state.as_object_mut() else {
                return false;
            };
            root.insert("account".into(), json!(account)) != Some(json!(account))
        });
    }

    pub fn update(&self, f: impl FnOnce(&mut Value) -> bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if f(&mut guard) {
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn read<R>(&self, f: impl FnOnce(&Value) -> R) -> R {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        f(&guard)
    }
}

struct Session {
    client: Arc<AcpClient>,
    state: Mutex<SessionState>,
    busy: AtomicBool,
    connected: AtomicBool,
    catalog_poisoned: AtomicBool,
    completions: mpsc::UnboundedSender<Result<Value, String>>,
    native_capabilities: Value,
    commands_observed: Arc<AtomicBool>,
    limits_store: Arc<ObservedLimitsStore>,
    /// The account the child was started as (`P::signed_in_account`).
    account: Option<u64>,
    /// Where the model selected in this session is remembered.
    store: Option<Arc<crate::platform::store::sqlite::SqliteStore>>,
    prompt_capabilities: PromptCapabilities,
    finished: CancellationToken,
    retirement: Mutex<()>,
    usage_read: Mutex<()>,
    /// A token refresh is waiting to read (`refresh_tokens`).
    usage_refresh: AtomicBool,
    /// Prompts sent while a turn runs, handed over when it ends normally.
    inbox: Arc<StdMutex<Inbox<QueuedPrompt>>>,
    /// Serializes queueing against a turn's end and a queued delivery, so
    /// a prompt is either queued behind a running turn or sent now.
    turn_gate: Arc<Mutex<()>>,
}

impl Session {
    fn queue(&self) -> std::sync::MutexGuard<'_, Inbox<QueuedPrompt>> {
        self.inbox.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A turn the agent has accepted and not yet ended -- or one admitted and
    /// still starting (`busy` is taken before the status says Busy), so a
    /// prompt sent then queues instead of failing as a second turn.
    async fn in_turn(&self) -> bool {
        self.connected.load(Ordering::Acquire)
            && (self.busy.load(Ordering::Acquire)
                || self.state.lock().await.info.status == AgentSessionStatus::Busy)
    }
}

/// A prompt validated for its session, ready to start a turn.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct QueuedPrompt {
    prepared: operations::PreparedPrompt,
    attachments: bool,
    /// A native slash command, whose work may outlive the turn.
    command: bool,
}

fn inbox_item_not_found(id: &str) -> AgentError {
    AgentError::InboxItemNotFound(format!("ACP inbox item {id} is not queued"))
}

type LiveSessions = Arc<StdMutex<HashMap<String, Arc<Session>>>>;
type Activation =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<Arc<Session>, AgentError>>>;
type DormantSessions = Arc<StdMutex<HashMap<String, DormantSession>>>;

struct ListenerContext {
    sessions: LiveSessions,
    dormant: DormantSessions,
    idle_timeout_secs: Arc<AtomicU64>,
    binary: String,
    inspection: Arc<Mutex<()>>,
}

struct Admission<'a> {
    busy: &'a AtomicBool,
    handed_off: bool,
}
impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if !self.handed_off {
            self.busy.store(false, Ordering::Release);
        }
    }
}

const WARM_STANDBY_TTL: Duration = Duration::from_secs(90);
/// How often an open turn's token total is read again (`P::TRANSCRIPT_USAGE`).
const USAGE_REFRESH: Duration = Duration::from_secs(15);

struct WarmStandby {
    directory: String,
    bypass: bool,
    client: Arc<AcpClient>,
    events: broadcast::Receiver<AcpEvent>,
    capabilities: Value,
    created_at: tokio::time::Instant,
}

/// The sessions this Gateway created (or forked), kept across restarts in a
/// small file so they stay deletable after the Gateway is upgraded. Without
/// a file (tests, other providers) ownership lasts for the process.
#[derive(Default)]
struct OwnedSessions {
    path: Option<std::path::PathBuf>,
    ids: Vec<String>,
}

const MAX_OWNED_SESSIONS: usize = 4096;

impl OwnedSessions {
    fn load(path: std::path::PathBuf) -> Self {
        let ids = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
            .unwrap_or_default();
        Self {
            path: Some(path),
            ids,
        }
    }
    fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|owned| owned == id)
    }
    fn mark(&mut self, id: &str) {
        if self.contains(id) {
            return;
        }
        self.ids.push(id.to_owned());
        if self.ids.len() > MAX_OWNED_SESSIONS {
            self.ids.remove(0);
        }
        self.save();
    }
    fn forget(&mut self, id: &str) {
        let before = self.ids.len();
        self.ids.retain(|owned| owned != id);
        if self.ids.len() != before {
            self.save();
        }
    }
    fn save(&self) {
        let Some(path) = &self.path else { return };
        let temporary = path.with_extension("tmp");
        let written = serde_json::to_vec(&self.ids)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&temporary, bytes))
            .and_then(|()| std::fs::rename(&temporary, path));
        if let Err(error) = written {
            tracing::warn!(%error, "owned ACP sessions were not saved");
        }
    }
}

type CatalogCacheEntry = (
    String,
    tokio::time::Instant,
    Result<AgentCatalog, AgentError>,
);

pub struct AcpDriver<P: AcpProvider> {
    provider: PhantomData<P>,
    binary: String,
    default_directory: String,
    mirror: Arc<MemoryMirror>,
    tx: broadcast::Sender<AgentDomainEvent>,
    sessions: LiveSessions,
    dormant: DormantSessions,
    idle_timeout_secs: Arc<AtomicU64>,
    inspection: Arc<Mutex<()>>,
    connections: StdMutex<Vec<Weak<AcpClient>>>,
    connection_admission: Mutex<()>,
    /// Native loads in flight, one per session (`load_once`).
    activations: StdMutex<HashMap<String, (u64, Activation)>>,
    next_activation: AtomicU64,
    starting: tokio::sync::RwLock<()>,
    mutations: Mutex<()>,
    global_catalog: Mutex<Option<CatalogCacheEntry>>,
    session_metadata: Mutex<Option<SessionMetadata>>,
    metadata_refresh: Mutex<()>,
    session_lists: Mutex<Vec<CachedSessionList>>,
    session_store: StdMutex<fn() -> Option<u64>>,
    list_refreshes: StdMutex<HashMap<Option<String>, Weak<Mutex<()>>>>,
    metadata_revision: AtomicU64,
    native_capabilities: StdMutex<Value>,
    commands_observed: Arc<AtomicBool>,
    /// The skill names on disk per workspace (`P::SKILL_LAYOUT`), reused for
    /// `SKILLS_TTL` so catalog polling does not rescan the skill directories.
    skill_names: StdMutex<HashMap<PathBuf, ScannedSkills>>,
    /// Whether a catalog read has offered at least one skill.
    skills_observed: AtomicBool,
    launch: StdMutex<Option<AcpLaunch>>,
    /// Sessions whose child is launched with the provider's bypass flag
    /// (`P::LAUNCH_BYPASS`). Backed by `acp_launch_bypass` in SQLite when
    /// a store is attached (`attach_store`) so per-session choices survive restarts.
    launch_bypass: StdMutex<HashSet<String>>,
    /// The shared store: launch-bypass flags, selected session models and queued prompts.
    store: std::sync::OnceLock<Arc<crate::platform::store::sqlite::SqliteStore>>,
    /// Driver-wide prompt queue shared with loaded sessions and persisted in `store`.
    inbox: Arc<StdMutex<Inbox<QueuedPrompt>>>,
    /// App-facing asid → current ACP `sessionId` after an empty launch-bypass
    /// rebind. Later `session/load`s must use the native id; the App keeps
    /// the original asid.
    native_ids: StdMutex<HashMap<String, String>>,
    mcp_servers: StdMutex<Value>,
    /// Sessions started for a task that may not hold the driver-wide
    /// credential (`create_scoped_session`): app asid → their own
    /// `mcpServers`, given again whenever the session is loaded or resumed in
    /// this process. After a restart the store says such a session is
    /// isolated and it gets none ([`AcpDriver::start_servers`]).
    scoped_servers: StdMutex<HashMap<String, Value>>,
    terminal: StdMutex<Option<Arc<dyn TerminalBridge>>>,
    /// Terminal-held history read by `loaded_timeline`, with the store
    /// modification it was read at.
    terminal_history: StdMutex<HashMap<String, TerminalHistory>>,
    /// Terminal-held sessions a follower task is polling, and until when
    /// (`follow_terminal`). One follower per session.
    followers: StdMutex<HashMap<String, tokio::time::Instant>>,
    me: Weak<Self>,
    /// The last model catalog a live session offered, kept after its
    /// process is released so choices stay available.
    last_catalog: StdMutex<Option<AgentCatalog>>,
    owned: StdMutex<OwnedSessions>,
    /// Per-session instructions (key → text), appended to the system prompt
    /// whenever the session is started (`P::SYSTEM_PROMPT`).
    instructions: StdMutex<HashMap<String, BTreeMap<String, String>>>,
    /// When `session/new` or `session/load` last answered ACP's
    /// `auth_required`; cleared by the next one that succeeds.
    signin_failure: StdMutex<Option<u64>>,
    limits_store: Arc<ObservedLimitsStore>,
    warm_standby: StdMutex<Option<WarmStandby>>,
    warming: Mutex<()>,
    stop: CancellationToken,
}

/// ACP's `auth_required` error, as the client words a rejection: the code,
/// never the agent's own text.
fn is_auth_required(error: &str) -> bool {
    error.contains("ACP request rejected (code -32000)")
}

/// Maximum remembered per-session launch-bypass flags per ACP agent.
const MAX_LAUNCH_BYPASS: usize = 4096;

/// Persisted per-session launch-bypass flags (`P::LAUNCH_BYPASS`), so enabling
/// auto-approve on an existing Antigravity/Cursor/FX session survives Gateway
/// and Desktop restarts without altering defaults for newly created sessions.
pub(crate) const LAUNCH_BYPASS_MIGRATION: crate::platform::store::sqlite::Migration =
    crate::platform::store::sqlite::Migration {
        namespace: "acp_launch_bypass",
        steps: &["CREATE TABLE acp_launch_bypass (
            agent_id TEXT NOT NULL,
            asid TEXT NOT NULL,
            updated_ms INTEGER NOT NULL,
            PRIMARY KEY (agent_id, asid)
        );"],
    };

/// The model a session's last reply ran with, from its native store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptModel {
    pub model: String,
    pub effort: Option<String>,
    /// When that reply was written, when the store says.
    pub at_ms: Option<u64>,
}

fn unsupported<'a, T: Send + 'a>(feature: &'static str) -> AgentFuture<'a, T> {
    Box::pin(async move { Err(AgentError::Unsupported(feature.into())) })
}

fn protocol(message: &str) -> AgentError {
    AgentError::Protocol(message.into())
}

/// Host paths from a prepared prompt's inbox file entries (`file://…`).
fn attachment_paths(files: &[Value]) -> Option<Vec<String>> {
    let paths: Vec<String> = files
        .iter()
        .filter_map(|file| file.get("uri").and_then(Value::as_str))
        .map(|uri| uri.strip_prefix("file://").unwrap_or(uri).to_owned())
        .filter(|path| !path.is_empty())
        .collect();
    (!paths.is_empty()).then_some(paths)
}

pub(crate) async fn read_metadata_output(
    binary: &str,
    arguments: &[&str],
    directory: &str,
    stop: &CancellationToken,
) -> Result<Vec<u8>, AgentError> {
    read_metadata_output_bounded(
        binary,
        arguments,
        directory,
        stop,
        1024 * 1024,
        Duration::from_secs(15),
    )
    .await
}

pub(crate) async fn read_metadata_output_bounded(
    binary: &str,
    arguments: &[&str],
    directory: &str,
    stop: &CancellationToken,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, AgentError> {
    use std::process::Stdio;
    let mut child = tokio::process::Command::new(binary)
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| AgentError::NotAvailable("Could not run Agent metadata command".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| AgentError::Protocol("Agent metadata stdout missing".into()))?
        .take(limit as u64 + 1);
    let mut bytes = Vec::new();
    let result = tokio::select! {
        _ = stop.cancelled() => Err(AgentError::NotAvailable("Agent metadata command cancelled".into())),
        result = tokio::time::timeout(timeout, async {
            stdout.read_to_end(&mut bytes).await.map_err(|_| AgentError::Protocol("Could not read Agent metadata".into()))?;
            if bytes.len() > limit { return Err(AgentError::Protocol("Agent metadata exceeds its byte budget".into())); }
            let status = child.wait().await.map_err(|_| AgentError::NotAvailable("Agent metadata process failed".into()))?;
            if !status.success() { return Err(AgentError::NotAvailable("Agent metadata is unavailable; inspect FX authentication in the terminal".into())); }
            Ok(bytes)
        }) => result.unwrap_or_else(|_| Err(AgentError::NotAvailable("Agent metadata command timed out".into()))),
    };
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    result
}

impl<P: AcpProvider> AcpDriver<P> {
    pub fn new(
        binary: String,
        default_directory: String,
        mirror: Arc<MemoryMirror>,
        tx: broadcast::Sender<AgentDomainEvent>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            provider: PhantomData,
            binary,
            default_directory,
            mirror,
            tx,
            sessions: Arc::new(StdMutex::new(HashMap::new())),
            dormant: Arc::new(StdMutex::new(HashMap::new())),
            idle_timeout_secs: Arc::new(AtomicU64::new(P::IDLE_TIMEOUT.as_secs())),
            inspection: Arc::new(Mutex::new(())),
            connections: StdMutex::new(Vec::new()),
            connection_admission: Mutex::new(()),
            activations: StdMutex::new(HashMap::new()),
            next_activation: AtomicU64::new(0),
            starting: tokio::sync::RwLock::new(()),
            mutations: Mutex::new(()),
            global_catalog: Mutex::new(None),
            session_metadata: Mutex::new(None),
            metadata_refresh: Mutex::new(()),
            session_lists: Mutex::new(Vec::new()),
            session_store: StdMutex::new(P::session_store_fingerprint),
            list_refreshes: StdMutex::new(HashMap::new()),
            metadata_revision: AtomicU64::new(0),
            native_capabilities: StdMutex::new(Value::Null),
            commands_observed: Arc::new(AtomicBool::new(false)),
            skill_names: StdMutex::new(HashMap::new()),
            skills_observed: AtomicBool::new(false),
            launch: StdMutex::new(None),
            launch_bypass: StdMutex::new(HashSet::new()),
            store: std::sync::OnceLock::new(),
            inbox: Arc::new(StdMutex::new(Inbox::default())),
            native_ids: StdMutex::new(HashMap::new()),
            mcp_servers: StdMutex::new(json!([])),
            scoped_servers: StdMutex::new(HashMap::new()),
            terminal: StdMutex::new(None),
            terminal_history: StdMutex::new(HashMap::new()),
            followers: StdMutex::new(HashMap::new()),
            me: me.clone(),
            last_catalog: StdMutex::new(None),
            owned: StdMutex::new(OwnedSessions::default()),
            instructions: StdMutex::new(HashMap::new()),
            signin_failure: StdMutex::new(None),
            limits_store: Arc::new(ObservedLimitsStore::default()),
            warm_standby: StdMutex::new(None),
            warming: Mutex::new(()),
            stop: CancellationToken::new(),
        })
    }

    /// Tests point the store probe away from the real native store.
    #[cfg(test)]
    pub(crate) fn set_session_store(&self, probe: fn() -> Option<u64>) {
        *self.session_store.lock().unwrap() = probe;
    }

    /// Keep the ids of Gateway-created sessions in `path` across restarts.
    pub fn set_owned_store(&self, path: std::path::PathBuf) {
        *self.owned.lock().unwrap() = OwnedSessions::load(path);
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, Inbox<QueuedPrompt>> {
        self.inbox.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn has_queued(&self, id: &str) -> bool {
        !self.queue().is_empty(id)
    }

    /// Keep per-session choices (selected models, launch-bypass flags, queued
    /// prompts) in `db` from now on, and load what a previous run left.
    pub(crate) async fn attach_store(&self, db: Arc<crate::platform::store::sqlite::SqliteStore>) {
        let _ = self.store.set(db.clone());
        let restored_inboxes =
            crate::agents::adapters::inbox::load_agent_inboxes::<QueuedPrompt>(&db, P::KIND).await;
        if !restored_inboxes.is_empty() {
            let mut queue = self.queue();
            for (session_id, items) in restored_inboxes {
                queue.restore_if_empty(&session_id, items);
            }
        }
        if P::LAUNCH_BYPASS.is_none() {
            return;
        }
        let agent = P::KIND;
        let loaded = db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT asid FROM acp_launch_bypass WHERE agent_id=?1 ORDER BY updated_ms DESC LIMIT ?2",
                )?;
                let ids: Vec<String> = stmt
                    .query_map(rusqlite::params![agent, MAX_LAUNCH_BYPASS as i64], |row| {
                        row.get(0)
                    })?
                    .collect::<Result<_, _>>()?;
                Ok(ids)
            })
            .await;
        match loaded {
            Ok(ids) => {
                let mut flags = self.launch_bypass.lock().unwrap();
                for id in ids {
                    flags.insert(id);
                }
            }
            Err(error) => tracing::warn!(
                agent = P::KIND,
                "ACP launch-bypass flags could not be loaded: {error:#}"
            ),
        }
    }

    async fn save_launch_bypass(&self, id: &str, enabled: bool) {
        let Some(db) = self.store.get() else {
            return;
        };
        let agent = P::KIND;
        let asid = id.to_owned();
        let written = db
            .call(move |conn| {
                if enabled {
                    conn.execute(
                        "INSERT OR REPLACE INTO acp_launch_bypass(agent_id, asid, updated_ms) VALUES(?1, ?2, ?3)",
                        rusqlite::params![agent, asid, crate::tasks::domain::now_ms() as i64],
                    )?;
                    conn.execute(
                        "DELETE FROM acp_launch_bypass WHERE agent_id=?1 AND asid NOT IN (SELECT asid FROM acp_launch_bypass WHERE agent_id=?1 ORDER BY updated_ms DESC LIMIT ?2)",
                        rusqlite::params![agent, MAX_LAUNCH_BYPASS as i64],
                    )?;
                } else {
                    conn.execute(
                        "DELETE FROM acp_launch_bypass WHERE agent_id=?1 AND asid=?2",
                        rusqlite::params![agent, asid],
                    )?;
                }
                Ok(())
            })
            .await;
        if let Err(error) = written {
            tracing::warn!(
                agent = P::KIND,
                asid = id,
                enabled,
                "ACP launch-bypass flag could not be saved: {error:#}"
            );
        }
    }

    fn launch_bypassed(&self, id: &str) -> bool {
        self.launch_bypass.lock().unwrap().contains(id)
    }

    /// Relaunch `id`'s child with the bypass flag on or off. A session that
    /// already has turns is `session/load`'d again. A brand-new empty one
    /// (Cursor/FX have not saved it yet) is replaced through `session/new`
    /// under the same App-facing asid — `session/load` would answer -32602
    /// and leave the conversation broken. A running turn is never killed.
    async fn set_launch_bypass(&self, id: &str, enabled: bool) -> Result<(), AgentError> {
        if self.launch_bypassed(id) == enabled {
            return Ok(());
        }
        let set = |on: bool| {
            let mut flags = self.launch_bypass.lock().unwrap();
            if on {
                flags.insert(id.to_owned());
            } else {
                flags.remove(id);
            }
        };
        let live = self
            .retained(id)
            .filter(|session| session.connected.load(Ordering::Acquire));
        let Some(session) = live else {
            // No child to change: the flag applies to the next launch.
            set(enabled);
            let mapped = self.native_ids.lock().unwrap().get(id).cloned();
            if enabled {
                self.save_launch_bypass(id, true).await;
                if let Some(native) = mapped.as_deref().filter(|n| *n != id) {
                    self.save_launch_bypass(native, true).await;
                }
            } else {
                self.save_launch_bypass(id, false).await;
                if let Some(native) = mapped.filter(|n| n != id) {
                    self.save_launch_bypass(&native, false).await;
                }
            }
            return Ok(());
        };
        let busy = || {
            AgentError::NotAvailable(format!(
                "{} is working; switch YOLO when it is idle",
                P::LABEL
            ))
        };
        let _retirement = session.retirement.lock().await;
        if session
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(busy());
        }
        let _admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        let (status, empty, directory) = {
            let state = session.state.lock().await;
            (
                state.info.status,
                state.projection.is_empty(),
                state.info.directory.clone(),
            )
        };
        if status == AgentSessionStatus::Busy {
            return Err(busy());
        }
        set(enabled);
        // The listener resolves the old child's pending requests and parks
        // the session; the start below opens a new child.
        session.client.shutdown().await;
        let restarted =
            match tokio::time::timeout(RETIREMENT_TIMEOUT, session.finished.cancelled()).await {
                Ok(()) if empty => {
                    // Unsaved empty identity: session/new under the new flag, keep
                    // the App-facing asid (see adopt_empty_launch_rebind).
                    self.sessions.lock().unwrap().remove(id);
                    let Some(directory) = directory else {
                        set(!enabled);
                        return Err(AgentError::NotAvailable(format!(
                            "{} empty session has no workspace; try again",
                            P::LABEL
                        )));
                    };
                    // The same identity: it keeps its credential.
                    let servers = self.start_servers(Some(id)).await;
                    match self
                        .open_launch(&directory, None, self.launch_bypassed(id), Some(servers))
                        .await
                    {
                        Ok(fresh) => self.adopt_empty_launch_rebind(id, fresh).await,
                        Err(error) => Err(error),
                    }
                }
                Ok(()) => self.load_once(id).await.map(|_| ()),
                Err(_) => Err(AgentError::NotAvailable(format!(
                    "{} did not stop; try again",
                    P::LABEL
                ))),
            };
        if restarted.is_err() {
            set(!enabled);
        } else {
            let mapped = self.native_ids.lock().unwrap().get(id).cloned();
            if enabled {
                self.save_launch_bypass(id, true).await;
                if let Some(native) = mapped.as_deref().filter(|n| *n != id) {
                    self.save_launch_bypass(native, true).await;
                }
            } else {
                self.save_launch_bypass(id, false).await;
                if let Some(native) = mapped.filter(|n| n != id) {
                    self.save_launch_bypass(&native, false).await;
                }
            }
        }
        restarted
    }

    /// Move a freshly `session/new`'d child onto `app_id` so the App keeps
    /// its open conversation while ACP talks to the new native identity.
    async fn adopt_empty_launch_rebind(
        &self,
        app_id: &str,
        fresh: Arc<Session>,
    ) -> Result<(), AgentError> {
        let native_id = {
            let mut state = fresh.state.lock().await;
            let native = state.info.asid.0.clone();
            state.native_id = native.clone();
            if native != app_id {
                state.info.asid = AgentSessionId::from(app_id);
            }
            state.owned_mutations = true;
            native
        };
        let previous_native = self
            .native_ids
            .lock()
            .unwrap()
            .insert(app_id.to_owned(), native_id.clone());
        if let Some(prev) = previous_native.filter(|p| p != &native_id) {
            self.save_launch_bypass(&prev, false).await;
        }
        if self.launch_bypassed(app_id) {
            self.save_launch_bypass(app_id, true).await;
            self.save_launch_bypass(&native_id, true).await;
        } else {
            self.save_launch_bypass(app_id, false).await;
            self.save_launch_bypass(&native_id, false).await;
        }
        if native_id != app_id {
            {
                let mut sessions = self.sessions.lock().unwrap();
                sessions.remove(&native_id);
                sessions.insert(app_id.to_owned(), fresh.clone());
            }
            {
                let mut owned = self.owned.lock().unwrap();
                owned.forget(&native_id);
                owned.mark(app_id);
            }
            self.mirror
                .remove_session(&AgentSessionId::from(native_id.as_str()))
                .await;
        }
        let info = fresh.state.lock().await.info.clone();
        let seq = self.mirror.update_session(info.clone()).await;
        Self::emit(
            &self.mirror,
            &self.tx,
            AgentDomainEvent::SessionUpdated {
                asid: info.asid.clone(),
                info: Box::new(info),
                seq,
            },
        );
        Ok(())
    }

    fn owns(&self, id: &str) -> bool {
        self.owned.lock().unwrap().contains(id)
    }

    /// The `systemPrompt` a start of `id` carries, if it has instructions.
    fn system_prompt(&self, id: Option<&str>) -> Option<Value> {
        if !P::SYSTEM_PROMPT {
            return None;
        }
        let instructions = self.instructions.lock().unwrap();
        let text = instructions
            .get(id?)?
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(json!({ "mode": "append", "content": [{ "type": "text", "text": text }] }))
    }

    /// Replace `ARGS` and add child environment for every later spawn.
    pub fn set_launch(&self, launch: AcpLaunch) {
        *self.launch.lock().unwrap() = Some(launch);
    }

    /// ACP `mcpServers` entries given to every `session/new`, `session/load`
    /// and `session/fork`. Never written to the agent's own configuration.
    pub fn set_mcp_servers(&self, servers: Value) {
        if servers.is_array() {
            *self.mcp_servers.lock().unwrap() = servers;
        }
    }

    fn has_muqun_mcp(&self) -> bool {
        self.mcp_servers
            .lock()
            .unwrap()
            .as_array()
            .is_some_and(|servers| {
                servers
                    .iter()
                    .any(|server| server["name"] == crate::mcp::hosts::SERVER_NAME)
            })
    }

    /// Add `servers` as `mcpServers`, and the provider's
    /// [`AcpProvider::session_meta`] for them, to the params of a session start.
    fn add_mcp_servers(params: &mut Value, servers: Value) {
        if let Some(meta) = P::session_meta(&servers) {
            params["_meta"] = meta;
        }
        params["mcpServers"] = servers;
    }

    /// The `mcpServers` for (re)starting the session the App knows as
    /// `app_id` (`None`: a new session). A session started with its own
    /// credential gets that again; one the store says is isolated -- started
    /// for another computer's work, here or by an earlier run -- gets none,
    /// and so does any session when the store cannot answer. Only other
    /// sessions get the driver-wide credential.
    async fn start_servers(&self, app_id: Option<&str>) -> Value {
        let Some(id) = app_id else {
            return self.mcp_servers.lock().unwrap().clone();
        };
        if let Some(servers) = self.scoped_servers.lock().unwrap().get(id) {
            return servers.clone();
        }
        if self.isolated(id).await {
            return json!([]);
        }
        self.mcp_servers.lock().unwrap().clone()
    }

    /// Whether session `id` may not hold the driver-wide credential.
    async fn isolated(&self, id: &str) -> bool {
        if self.scoped_servers.lock().unwrap().contains_key(id) {
            return true;
        }
        // Without the store nothing proves the session is an ordinary one.
        let Some(db) = self.store.get() else {
            tracing::warn!(
                provider = P::KIND,
                "no store to tell whether a session is isolated; giving it no tools"
            );
            return true;
        };
        let (agent, asid) = (P::KIND, id.to_owned());
        match db
            .call(move |c| crate::mcp::session_tokens::session_isolated(c, agent, &asid))
            .await
        {
            Ok(isolated) => isolated,
            Err(error) => {
                tracing::warn!(%error, "could not read whether a session is isolated; giving it no tools");
                true
            }
        }
    }

    pub fn set_terminal_bridge(&self, bridge: Arc<dyn TerminalBridge>) {
        *self.terminal.lock().unwrap() = Some(bridge);
    }

    fn terminal_bridge(&self) -> Option<Arc<dyn TerminalBridge>> {
        self.terminal.lock().unwrap().clone()
    }

    /// The terminal holding `id`, if any. A native child this driver holds
    /// for the same session is handed over: released now when idle, else
    /// after its turn (the next observation). Until then both may write --
    /// the window is one turn and is logged.
    async fn terminal_live(&self, id: &str) -> Option<TerminalLive> {
        let bridge = self.terminal_bridge()?;
        let live = bridge.live(&[id.to_owned()]).await.ok()?.remove(id)?;
        if let Some(session) = self.retained(id) {
            if session.busy.load(Ordering::Acquire) {
                tracing::warn!(
                    session = id,
                    "Claude Code session resumed in a terminal while a Gateway turn runs; \
                     handing over after this turn"
                );
                return None;
            }
            tracing::info!(
                session = id,
                "session resumed in a terminal; releasing the Gateway's process"
            );
            self.sessions.lock().unwrap().remove(id);
            session.connected.store(false, Ordering::Release);
            session.client.shutdown().await;
        }
        Some(live)
    }

    /// Put a terminal-held session's transcript into the mirror and tell
    /// readers to refetch.
    /// A terminal-held session's history, read from its transcript. Never
    /// pending approvals or forms: those belong to the terminal.
    async fn terminal_snapshot(
        &self,
        id: &str,
        live: &TerminalLive,
    ) -> Result<AgentSessionSnapshot, AgentError> {
        let mut info = match self.native_session_info(id).await {
            Ok(info) => info,
            Err(error) => self
                .mirror
                .session_info(&AgentSessionId::from(id))
                .await
                .ok_or(error)?,
        };
        let directory = info.directory.clone().ok_or_else(|| {
            AgentError::NotAvailable("The session has no verified working directory".into())
        })?;
        let timeline = if P::LIVE_TIMELINE {
            P::live_timeline(&directory, id, &self.stop).await?
        } else {
            self.loaded_timeline(&directory, id).await?
        };
        if let Ok(Some(tokens)) = P::transcript_usage(&directory, id).await {
            info.tokens = Some(tokens);
        }
        info.runtime = Some(live.runtime.clone());
        live.runtime.clone().apply(&mut info);
        Ok(AgentSessionSnapshot {
            info,
            timeline,
            permissions: Vec::new(),
            forms: Vec::new(),
            inbox: Vec::new(),
            seq: 0,
        })
    }

    /// A terminal-held session's history for an agent that cannot read its
    /// store: `session/load` in a private child, shut down at once and never
    /// prompted. Kept while the store says the session is unchanged.
    async fn loaded_timeline(
        &self,
        directory: &str,
        id: &str,
    ) -> Result<Vec<TimelineItem>, AgentError> {
        let modified = P::transcript_modified(directory, id);
        if let Some((at, timeline)) = self.terminal_history.lock().unwrap().get(id) {
            if modified.is_some() && *at == modified {
                return Ok(timeline.clone());
            }
        }
        let (client, mut events, capabilities) = self.initialized(directory).await?;
        if capabilities["loadSession"].as_bool() != Some(true) {
            client.shutdown().await;
            return Err(AgentError::Unsupported(
                "ACP native session history loading".into(),
            ));
        }
        // A read needs none of the Gateway's tools.
        let params = json!({ "cwd": directory, "sessionId": id, "mcpServers": [] });
        let mut projection = Projection::new(P::REQUIRE_MESSAGE_ID);
        let result = async {
            let request = client
                .start_request("session/load", params)
                .await
                .map_err(AgentError::RequestFailed)?;
            let response = request.wait_with_timeout(RPC_TIMEOUT);
            tokio::pin!(response);
            let mut absorb = |event: AcpEvent| -> Result<(), AgentError> {
                match event {
                    AcpEvent::Notification { method, params }
                        if method == "session/update"
                            && params["sessionId"].as_str() == Some(id) =>
                    {
                        // A record this reader cannot render is skipped.
                        let _ = Self::project(&mut projection, false, &params["update"]);
                        Ok(())
                    }
                    AcpEvent::Disconnected { reason } => Err(AgentError::Network(reason)),
                    _ => Ok(()),
                }
            };
            loop {
                tokio::select! {
                    biased;
                    event = events.recv() => match event {
                        Ok(event) => absorb(event)?,
                        Err(_) => return Err(protocol("ACP history stream was interrupted")),
                    },
                    value = &mut response => {
                        value.map_err(AgentError::RequestFailed)?;
                        break;
                    }
                }
            }
            while let Ok(event) = events.try_recv() {
                absorb(event)?;
            }
            Ok(())
        }
        .await;
        client.shutdown().await;
        result?;
        let timeline = projection.timeline();
        let mut history = self.terminal_history.lock().unwrap();
        if history.len() >= MAX_CONNECTIONS {
            history.clear();
        }
        history.insert(id.to_owned(), (modified, timeline.clone()));
        Ok(timeline)
    }

    async fn refresh_terminal_snapshot(
        &self,
        id: &str,
        live: &TerminalLive,
    ) -> Result<(), AgentError> {
        let snapshot = self.terminal_snapshot(id, live).await?;
        let revision = self
            .mirror
            .snapshot_read_revision(&snapshot.info.asid)
            .await;
        self.mirror
            .refresh_prepared_snapshot(snapshot, revision.0, revision.1, None)
            .await?;
        Ok(())
    }

    /// Follow a terminal-held transcript after input from here, so readers
    /// see the turn the terminal runs.
    ///
    /// One follower per session: every prepare and every send asks, and
    /// each follower re-reads the whole transcript on every change, so a
    /// second ask extends the running follower's window rather than
    /// adding another reader of the same file.
    fn follow_terminal(&self, id: String) {
        let deadline = tokio::time::Instant::now() + TERMINAL_FOLLOW;
        if self
            .followers
            .lock()
            .unwrap()
            .insert(id.clone(), deadline)
            .is_some()
        {
            return;
        }
        let driver = self.me.clone();
        tokio::spawn(async move {
            let mut seen = None;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(driver) = driver.upgrade() else {
                    return;
                };
                // Decided under the lock, so an extension that lands as the
                // window closes keeps this follower rather than losing it.
                {
                    let mut followers = driver.followers.lock().unwrap();
                    let open = followers.get(&id).is_some_and(|deadline| {
                        tokio::time::Instant::now() < *deadline && !driver.stop.is_cancelled()
                    });
                    if !open {
                        followers.remove(&id);
                        return;
                    }
                }
                let Some(directory) = driver
                    .native_session_info(&id)
                    .await
                    .ok()
                    .and_then(|info| info.directory)
                else {
                    driver.followers.lock().unwrap().remove(&id);
                    return;
                };
                let modified = P::transcript_modified(&directory, &id);
                if modified == seen {
                    continue;
                }
                seen = modified;
                // Keep following as long as the terminal transcript is actively advancing;
                // otherwise a long-running conversation would silently stop streaming after
                // TERMINAL_FOLLOW elapsed since the initial prepare.
                if let Some(deadline) = driver.followers.lock().unwrap().get_mut(&id) {
                    *deadline = tokio::time::Instant::now() + TERMINAL_FOLLOW;
                }
                let Some(live) = driver.terminal_live(&id).await else {
                    driver.followers.lock().unwrap().remove(&id);
                    return;
                };
                if driver.refresh_terminal_snapshot(&id, &live).await.is_ok() {
                    Self::emit(
                        &driver.mirror,
                        &driver.tx,
                        AgentDomainEvent::Resync {
                            asid: id.as_str().into(),
                            reason: "terminal transcript advanced".into(),
                        },
                    );
                }
            }
        });
    }

    pub fn set_idle_timeout(&self, timeout: Duration) {
        self.idle_timeout_secs
            .store(timeout.as_secs().max(1), Ordering::Release);
    }

    /// Discovery verifies the binary. ACP is initialized only on an explicit read or mutation.
    pub fn is_connected(&self) -> bool {
        !self.stop.is_cancelled()
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub fn has_live_stream(&self) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .any(|session| session.connected.load(Ordering::Acquire))
    }

    pub async fn shutdown(&self) {
        self.stop();
        // Initialization registers every private child before releasing this
        // gate, including short-lived listing clients and unfinished creates.
        let _starting = self.starting.write().await;
        let clients: Vec<_> = self
            .connections
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        futures::future::join_all(clients.iter().map(|client| client.shutdown())).await;
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        futures::future::join_all(sessions.iter().map(|session| async move {
            session.client.shutdown().await;
            let _ =
                tokio::time::timeout(Duration::from_secs(5), session.finished.cancelled()).await;
        }))
        .await;
    }

    /// Only catalogs actually received from native sessions contribute choices.
    pub async fn observed_catalog(&self) -> AgentCatalog {
        let mut sessions: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, session)| (id.clone(), session.clone()))
            .collect();
        sessions.sort_by(|a, b| a.0.cmp(&b.0));
        let mut models: BTreeMap<(String, String), ModelInfo> = BTreeMap::new();
        let mut commands = BTreeMap::new();
        let mut modes = Vec::new();
        for (_, session) in sessions {
            if !session.connected.load(Ordering::Acquire) {
                continue;
            }
            let state = session.state.lock().await;
            if P::SESSION_MODES && modes.is_empty() {
                modes.clone_from(&state.catalog.modes);
            }
            for command in &state.catalog.commands {
                commands
                    .entry(command.name.clone())
                    .or_insert_with(|| command.clone());
            }
            for model in &state.catalog.models {
                let current = models
                    .entry((model.provider_id.clone(), model.id.clone()))
                    .or_insert_with(|| model.clone());
                if let Some(variants) = &model.variants {
                    let mut known: BTreeMap<_, _> = current
                        .variants
                        .take()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|variant| (variant.id.clone(), variant))
                        .collect();
                    for variant in variants {
                        known
                            .entry(variant.id.clone())
                            .or_insert_with(|| variant.clone());
                    }
                    current.variants = Some(known.into_values().collect());
                }
            }
        }
        if modes.is_empty() {
            modes = P::static_modes();
        }
        AgentCatalog {
            models: models.into_values().collect(),
            commands: commands.into_values().collect(),
            modes,
            ..Default::default()
        }
    }

    pub fn observed_capabilities(&self) -> Value {
        self.native_capabilities.lock().unwrap().clone()
    }

    /// A verified read-only provider catalog may bootstrap choices before a
    /// session exists. Native session catalogs remain the authoritative source.
    pub async fn available_catalog(
        &self,
        directory: Option<&str>,
    ) -> Result<AgentCatalog, AgentError> {
        let mut catalog = self.available_catalog_without_skills(directory).await?;
        self.attach_skills(&mut catalog, directory).await;
        Ok(catalog)
    }

    async fn available_catalog_without_skills(
        &self,
        directory: Option<&str>,
    ) -> Result<AgentCatalog, AgentError> {
        let mut observed = self.observed_catalog().await;
        if !P::MODEL_SELECTION {
            observed.models.clear();
            observed.defaults.model = None;
            return Ok(observed);
        }
        if !observed.models.is_empty() {
            *self.last_catalog.lock().unwrap() = Some(observed.clone());
            return Ok(observed);
        }

        let directory = directory.unwrap_or(&self.default_directory);
        let mut cached = self.global_catalog.lock().await;
        if let Some((scope, at, result)) = &*cached {
            let ttl = if result.is_ok() {
                P::CATALOG_TTL
            } else {
                Duration::from_secs(5)
            };
            if scope == directory && at.elapsed() < ttl {
                return Self::merge_global_catalog(result.clone(), observed);
            }
        }
        let result = match P::global_catalog(&self.binary, directory, &self.stop).await {
            // Without a read-only catalog, what a live session last offered.
            Err(AgentError::Unsupported(_)) => Ok(self
                .last_catalog
                .lock()
                .unwrap()
                .clone()
                .map(|mut last| {
                    last.commands.clear();
                    last.defaults.model = None;
                    last
                })
                .unwrap_or_default()),
            result => result,
        };
        *cached = Some((
            directory.into(),
            tokio::time::Instant::now(),
            result.clone(),
        ));
        Self::merge_global_catalog(result, observed)
    }

    fn merge_global_catalog(
        result: Result<AgentCatalog, AgentError>,
        observed: AgentCatalog,
    ) -> Result<AgentCatalog, AgentError> {
        match result {
            Ok(mut catalog) => {
                let mut commands: BTreeMap<_, _> = catalog
                    .commands
                    .into_iter()
                    .map(|command| (command.name.clone(), command))
                    .collect();
                for command in observed.commands {
                    commands.insert(command.name.clone(), command);
                }
                catalog.commands = commands.into_values().collect();
                if catalog.modes.is_empty() {
                    catalog.modes = observed.modes;
                }
                Ok(catalog)
            }
            Err(_) if !observed.commands.is_empty() => Ok(observed),
            Err(error) => Err(error),
        }
    }

    /// The skills among `catalog.commands`, by the skill files on disk for
    /// `directory` (else the default workspace), as `catalog.skills`. The
    /// commands stay: `/name args` is how the agent runs a skill.
    async fn attach_skills(&self, catalog: &mut AgentCatalog, directory: Option<&str>) {
        let Some(layout) = P::SKILL_LAYOUT else {
            return;
        };
        if catalog.commands.is_empty() {
            return;
        }
        let cwd = PathBuf::from(directory.unwrap_or(&self.default_directory));
        let cached = self
            .skill_names
            .lock()
            .unwrap()
            .get(&cwd)
            .and_then(|(at, names)| (at.elapsed() < SKILLS_TTL).then(|| names.clone()));
        let names = match cached {
            Some(names) => names,
            None => {
                let scan = cwd.clone();
                let Ok(names) = tokio::task::spawn_blocking(move || {
                    let home = dirs::home_dir();
                    super::skills::skill_names(layout, &scan, home.as_deref(), |key| {
                        std::env::var_os(key)
                    })
                })
                .await
                else {
                    return;
                };
                let names = Arc::new(names);
                let mut cache = self.skill_names.lock().unwrap();
                if cache.len() >= MAX_SKILL_SCANS && !cache.contains_key(&cwd) {
                    cache.clear();
                }
                cache.insert(cwd, (tokio::time::Instant::now(), names.clone()));
                names
            }
        };
        catalog.skills = super::skills::split(&catalog.commands, &names);
        if !catalog.skills.is_empty() {
            self.skills_observed.store(true, Ordering::Release);
        }
    }

    /// Select the model and effort a loaded session last ran with. The
    /// recorded id is matched exactly, else by family alias; anything not
    /// offered is left at the agent's choice, which the catalog then shows.
    async fn restore_recorded_model(
        &self,
        session: &Session,
        id: &str,
        model: &str,
        effort: Option<&str>,
    ) {
        let (model_choice, effort_choice) = {
            let state = session.state.lock().await;
            let values = |key: &str| -> Vec<String> {
                mapper::config_option(&state.config, key)
                    .map(|option| {
                        mapper::select_options(option)
                            .into_iter()
                            .filter_map(|native| native["value"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            (
                mapper::recorded_choice(model, &values("model")),
                effort.filter(|effort| values(P::EFFORT_CONFIG).iter().any(|v| v == effort)),
            )
        };
        match &model_choice {
            Some(choice) => {
                if choice != model {
                    tracing::info!(session = id, recorded = model, selected = %choice, "restored the nearest offered model");
                }
                if let Err(error) = self.select_config(session, "model", choice).await {
                    tracing::warn!(session = id, %error, "could not restore the recorded model");
                }
            }
            None => tracing::info!(
                session = id,
                recorded = model,
                "recorded model is not offered; keeping the agent's default"
            ),
        }
        if let Some(effort) = effort_choice {
            if let Err(error) = self.select_config(session, P::EFFORT_CONFIG, effort).await {
                tracing::warn!(session = id, %error, "could not restore the recorded effort");
            }
        }
    }

    async fn select_config(
        &self,
        session: &Session,
        config_id: &str,
        value: &str,
    ) -> Result<(), AgentError> {
        let mut state = session.state.lock().await;
        state.last_activity = tokio::time::Instant::now();
        let option = mapper::config_option(&state.config, config_id)
            .ok_or_else(|| AgentError::Unsupported(format!("ACP {config_id} selection")))?;
        if option["currentValue"].as_str() == Some(value) {
            return Ok(());
        }
        if !mapper::offers_config_value(&state.config, config_id, value) {
            return Err(AgentError::InvalidRequest(format!(
                "ACP {config_id} choice is not offered by this session"
            )));
        }
        let previous_provider = state
            .info
            .model
            .as_ref()
            .map(|model| model.provider_id.clone());
        let response = session
            .client
            .request_with_timeout(
                "session/set_config_option",
                json!({
                    "sessionId": state.acp_id(), "configId": config_id, "value": value
                }),
                RPC_TIMEOUT,
            )
            .await;
        self.invalidate_session_lists().await;
        let response = response.map_err(AgentError::RequestFailed)?;
        if !response["configOptions"].is_array() {
            return Err(protocol(
                "ACP config selection returned no configOptions; refresh before retrying",
            ));
        }
        let update = json!({"sessionUpdate":"config_option_update","configOptions":response["configOptions"]});
        Self::reduce(&mut state, &update)?;
        let info = state.info.clone();
        let seq = self.mirror.update_session(info.clone()).await;
        Self::emit(
            &self.mirror,
            &self.tx,
            AgentDomainEvent::SessionUpdated {
                asid: info.asid.clone(),
                info: Box::new(info),
                seq,
            },
        );
        if config_id != "provider"
            && state
                .info
                .model
                .as_ref()
                .map(|model| model.provider_id.clone())
                != previous_provider
        {
            return Err(protocol("ACP changed the provider during model or effort selection; native state was retained, refresh before retrying"));
        }
        if mapper::config_option(&state.config, config_id)
            .and_then(|option| option["currentValue"].as_str())
            != Some(value)
        {
            return Err(protocol(
                "ACP did not confirm the requested config value; refresh before retrying",
            ));
        }
        Ok(())
    }

    /// `session/set_mode` to a mode the live session offers (its catalog's,
    /// or `modes.availableModes` as the agent reported them). The agent
    /// answers with a `config_option_update` or `current_mode_update`,
    /// which moves `info.mode`.
    async fn select_mode(&self, session: &Session, mode: &str) -> Result<(), AgentError> {
        let offered = permission_modes(&*session.state.lock().await)
            .iter()
            .any(|offered| offered == mode);
        if !offered {
            return Err(AgentError::InvalidRequest(format!(
                "{} does not offer the mode {mode} in this session",
                P::LABEL
            )));
        }
        self.send_set_mode(session, mode).await
    }

    async fn send_set_mode(&self, session: &Session, mode: &str) -> Result<(), AgentError> {
        let id = session.state.lock().await.acp_id().to_owned();
        session
            .client
            .request_with_timeout(
                "session/set_mode",
                json!({ "sessionId": id, "modeId": mode }),
                RPC_TIMEOUT,
            )
            .await
            .map_err(AgentError::RequestFailed)?;
        let mut state = session.state.lock().await;
        if state.info.mode.as_deref() != Some(mode) {
            state.info.mode = Some(mode.into());
            state.catalog.defaults.mode = Some(mode.into());
            let asid = state.info.asid.clone();
            drop(state);
            // Only the mode: a copy of the whole info would carry the status
            // it had here, and a turn that ended meanwhile would read busy.
            let patch = SessionPatch {
                agent: Some(mode.into()),
                ..SessionPatch::default()
            };
            if let Some((seq, info)) = self.mirror.merge_session_fields(&asid, patch).await {
                Self::emit(
                    &self.mirror,
                    &self.tx,
                    AgentDomainEvent::SessionUpdated {
                        asid,
                        info: Box::new(info),
                        seq,
                    },
                );
            }
        }
        Ok(())
    }

    async fn select_model(&self, session: &Session, model: &ModelRef) -> Result<(), AgentError> {
        if !P::MODEL_SELECTION {
            return Err(AgentError::Unsupported("ACP model selection".into()));
        }
        if !session.connected.load(Ordering::Acquire) {
            return Err(AgentError::NotAvailable("ACP connection ended".into()));
        }
        if session
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AgentError::NotAvailable(
                "ACP session is busy; model changes require an idle session".into(),
            ));
        }
        let _admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        if P::PROVIDER_CONFIG {
            self.select_config(session, "provider", &model.provider_id)
                .await?;
        } else if model.provider_id != P::KIND {
            return Err(AgentError::InvalidRequest(
                "model belongs to another ACP provider".into(),
            ));
        }
        let native_model = {
            let state = session.state.lock().await;
            mapper::resolve_model_value(&state.config, &model.model_id)?
        };
        self.select_config(session, "model", &native_model).await?;
        if let Some(effort) = &model.variant {
            self.select_config(session, P::EFFORT_CONFIG, effort)
                .await?;
        }
        let (asid, selected) = {
            let state = session.state.lock().await;
            (state.info.asid.0.clone(), state.info.model.clone())
        };
        if let (Some(db), Some(selected)) = (&session.store, selected) {
            session_models::save(db, P::KIND, &asid, &selected).await;
        }
        Ok(())
    }

    async fn initialized(
        &self,
        directory: &str,
    ) -> Result<(Arc<AcpClient>, broadcast::Receiver<AcpEvent>, Value), AgentError> {
        self.initialized_for(directory, false).await
    }

    /// `bypass`: start the child with the provider's launch bypass flag.
    fn take_warm_standby(
        &self,
        directory: &str,
        bypass: bool,
    ) -> Option<(Arc<AcpClient>, broadcast::Receiver<AcpEvent>, Value)> {
        let mut slot = self.warm_standby.lock().unwrap();
        let entry = slot.take()?;
        let valid = entry.created_at.elapsed() < WARM_STANDBY_TTL && entry.client.is_running();
        if valid && entry.directory == directory && entry.bypass == bypass {
            return Some((entry.client, entry.events, entry.capabilities));
        }
        if valid {
            *slot = Some(entry);
        } else {
            tokio::spawn(async move {
                entry.client.shutdown().await;
            });
        }
        None
    }

    async fn initialized_for(
        &self,
        directory: &str,
        bypass: bool,
    ) -> Result<(Arc<AcpClient>, broadcast::Receiver<AcpEvent>, Value), AgentError> {
        let _starting = self.starting.read().await;
        if self.stop.is_cancelled() {
            return Err(AgentError::NotAvailable("ACP runtime stopped".into()));
        }
        if let Some(warm) = self.take_warm_standby(directory, bypass) {
            tracing::debug!(
                provider = P::KIND,
                directory,
                bypass,
                "reusing pre-warmed ACP child"
            );
            return Ok(warm);
        }
        self.spawn_initialized_for(directory, bypass).await
    }

    async fn spawn_initialized_for(
        &self,
        directory: &str,
        bypass: bool,
    ) -> Result<(Arc<AcpClient>, broadcast::Receiver<AcpEvent>, Value), AgentError> {
        if self.stop.is_cancelled() {
            return Err(AgentError::NotAvailable("ACP runtime stopped".into()));
        }
        if let (Some(auth), Some(check)) =
            (&P::AUTHENTICATE, P::signed_in(&self.binary, &self.stop))
        {
            if !check.await? {
                return Err(AgentError::NotAvailable(auth.refusal.into()));
            }
        }
        // Reserve two short-lived listing connections beyond the session cap.
        // Serialize spawn admission only; prompts and initialization stay concurrent.
        let admission = self.connection_admission.lock().await;
        {
            let mut connections = self.connections.lock().unwrap();
            connections.retain(|client| client.upgrade().is_some_and(|client| client.is_running()));
            if connections.len() >= MAX_CONNECTIONS + 2 {
                return Err(AgentError::NotAvailable(
                    "ACP connection capacity exhausted".into(),
                ));
            }
        }
        let mut launch = self.launch.lock().unwrap().clone().unwrap_or_default();
        launch.env.extend(
            P::ENV
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let mut args: Vec<&str> = if launch.args.is_empty() {
            P::ARGS.to_vec()
        } else {
            launch.args.iter().map(String::as_str).collect()
        };
        if let Some(flag) = P::LAUNCH_BYPASS.as_ref().filter(|_| bypass) {
            args.splice(0..0, flag.before.iter().copied());
            args.extend(flag.after.iter().copied());
            launch.env.extend(
                flag.env
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
            );
        }
        let limits_store = self.limits_store.clone();
        let rpc_error_hook: super::client::RpcErrorHook = Arc::new(move |error| {
            P::observe_rpc_error(&limits_store, error);
        });
        let client = AcpClient::spawn_with_env_and_error_hook(
            &self.binary,
            &args,
            &launch.env,
            directory,
            P::LABEL,
            P::safe_error_message,
            Some(rpc_error_hook),
        )
        .await
        .map_err(AgentError::NotAvailable)?;
        {
            let mut connections = self.connections.lock().unwrap();
            connections.retain(|client| client.upgrade().is_some_and(|client| client.is_running()));
            connections.push(Arc::downgrade(&client));
        }
        drop(admission);
        let events = client.subscribe();
        let mut client_capabilities = json!({
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false
        });
        if P::SESSION_NOTICES {
            client_capabilities["session"] = json!({ "notices": {} });
        }
        if P::FORM_ELICITATION {
            client_capabilities["elicitation"] = json!({ "form": {} });
        }
        let initialize = client.request_with_timeout(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": { "name": "muqun-gateway", "version": env!("CARGO_PKG_VERSION") },
                "clientCapabilities": client_capabilities
            }),
            P::INITIALIZE_TIMEOUT,
        );
        let result = tokio::select! {
            _ = self.stop.cancelled() => Err("ACP runtime stopped".into()),
            result = initialize => result,
        };
        match result {
            Ok(value) if value["protocolVersion"].as_u64() == Some(1) => {
                let capabilities = value["agentCapabilities"].clone();
                *self.native_capabilities.lock().unwrap() = capabilities.clone();
                if let Some(auth) = &P::AUTHENTICATE {
                    let offered = value["authMethods"].as_array().is_some_and(|methods| {
                        methods
                            .iter()
                            .any(|method| method["id"].as_str() == Some(auth.method))
                    });
                    let auth_result = if offered {
                        client
                            .request_with_timeout(
                                "authenticate",
                                json!({ "methodId": auth.method }),
                                auth.timeout,
                            )
                            .await
                    } else {
                        Err("auth method not offered".into())
                    };
                    if let Ok(ref auth_value) = auth_result {
                        P::observe_authenticate(&self.limits_store, auth_value);
                    }
                    if auth_result.is_err() {
                        client.shutdown().await;
                        return Err(AgentError::NotAvailable(auth.refusal.into()));
                    }
                }
                Ok((client, events, capabilities))
            }
            result => {
                client.shutdown().await;
                Err(match result {
                    Ok(_) => protocol("ACP did not negotiate ACP protocol 1"),
                    Err(error) => AgentError::Protocol(error),
                })
            }
        }
    }

    fn retained(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    async fn native_sessions(
        &self,
        directory: Option<&str>,
    ) -> Result<Vec<AgentSessionInfo>, AgentError> {
        self.native_sessions_with_timeout(directory, RPC_TIMEOUT)
            .await
    }

    async fn native_sessions_with_timeout(
        &self,
        directory: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<AgentSessionInfo>, AgentError> {
        // Queueing, startup and every page share one budget. Failed refreshes
        // must not give each queued caller another full native RPC timeout.
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(AgentError::NotAvailable("ACP runtime stopped".into())),
            result = tokio::time::timeout(timeout, self.refresh_session_list(directory)) => {
                result.unwrap_or_else(|_| Err(AgentError::NotAvailable("ACP session listing timed out".into())))
            }
        }
    }

    async fn refresh_session_list(
        &self,
        directory: Option<&str>,
    ) -> Result<Vec<AgentSessionInfo>, AgentError> {
        if self.stop.is_cancelled() {
            return Err(AgentError::NotAvailable("ACP runtime stopped".into()));
        }
        // Taken before listing: a store change during the read invalidates it.
        let probe = *self.session_store.lock().unwrap();
        let fingerprint = tokio::task::spawn_blocking(probe).await.ok().flatten();
        if let Some(sessions) = self.cached_session_list(directory, fingerprint).await {
            return Ok(sessions);
        }
        // Equal scopes share one native startup; unrelated directories do not
        // wait behind each other. Weak gates disappear after their last caller.
        let scope = directory.map(str::to_owned);
        let gate = {
            let mut gates = self.list_refreshes.lock().unwrap();
            gates.retain(|_, gate| gate.strong_count() > 0);
            if let Some(gate) = gates.get(&scope).and_then(Weak::upgrade) {
                gate
            } else {
                if gates.len() >= MAX_CONNECTIONS + 2 {
                    return Err(AgentError::NotAvailable(
                        "ACP metadata request capacity exhausted".into(),
                    ));
                }
                let gate = Arc::new(Mutex::new(()));
                gates.insert(scope, Arc::downgrade(&gate));
                gate
            }
        };
        let _refresh = tokio::select! {
            _ = self.stop.cancelled() => return Err(AgentError::NotAvailable("ACP runtime stopped".into())),
            guard = gate.lock() => guard,
        };
        if let Some(sessions) = self.cached_session_list(directory, fingerprint).await {
            return Ok(sessions);
        }
        let revision = self.metadata_revision.load(Ordering::Acquire);
        let sessions = self.read_native_sessions(directory, fingerprint).await?;
        let mut lists = self.session_lists.lock().await;
        if self.metadata_revision.load(Ordering::Acquire) == revision {
            lists.retain(|list| list.fresh(fingerprint) && list.directory.as_deref() != directory);
            while !lists.is_empty()
                && (lists.len() >= MAX_LIST_SCOPES
                    || lists.iter().map(|list| list.sessions.len()).sum::<usize>() + sessions.len()
                        > MAX_CACHED_LIST_ROWS)
            {
                lists.remove(0);
            }
            if sessions.len() <= MAX_CACHED_LIST_ROWS {
                lists.push(CachedSessionList {
                    directory: directory.map(str::to_owned),
                    listed_at: tokio::time::Instant::now(),
                    fingerprint,
                    sessions: sessions.clone(),
                });
            }
        }
        Ok(sessions)
    }

    async fn cached_session_list(
        &self,
        directory: Option<&str>,
        fingerprint: Option<u64>,
    ) -> Option<Vec<AgentSessionInfo>> {
        let mut sessions = {
            let mut lists = self.session_lists.lock().await;
            lists.retain(|list| list.fresh(fingerprint));
            lists
                .iter()
                .find(|list| list.directory.as_deref() == directory)?
                .sessions
                .clone()
        };
        // A metadata snapshot never freezes a Gateway-owned session's live
        // status, model, title, permissions or latest activity.
        for info in &mut sessions {
            if let Some(known) = self.retained(&info.asid.0) {
                *info = known.state.lock().await.info.clone();
            } else if let Some(known) = self.dormant.lock().unwrap().get(&info.asid.0) {
                known.overlay(info);
            }
        }
        Some(sessions)
    }

    async fn invalidate_session_lists(&self) {
        self.metadata_revision.fetch_add(1, Ordering::AcqRel);
        self.session_lists.lock().await.clear();
        *self.session_metadata.lock().await = None;
    }

    /// `fingerprint` is the store token taken before this read; the metadata
    /// snapshot remembers it so an unchanged store keeps answering.
    async fn read_native_sessions(
        &self,
        directory: Option<&str>,
        fingerprint: Option<u64>,
    ) -> Result<Vec<AgentSessionInfo>, AgentError> {
        let revision = self.metadata_revision.load(Ordering::Acquire);
        let owned = self.owned.lock().unwrap().ids.iter().cloned().collect();
        if let Some(rows) = P::offline_sessions(directory, owned, &self.stop) {
            let mut sessions = self.project_listed_sessions(rows.await?).await?;
            self.link_terminals(directory, &mut sessions).await;
            self.remember_session_metadata(revision, fingerprint, &sessions)
                .await;
            return Ok(sessions);
        }
        let (client, _events, capabilities) = self.initialized(&self.default_directory).await?;
        if !capabilities
            .pointer("/sessionCapabilities/list")
            .is_some_and(Value::is_object)
        {
            client.shutdown().await;
            let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
            let mut retained = Vec::new();
            for session in sessions {
                let info = session.state.lock().await.info.clone();
                if directory.is_none_or(|cwd| info.directory.as_deref() == Some(cwd)) {
                    retained.push(info);
                }
            }
            return Ok(retained);
        }
        let mut result = async {
            let mut cursor = None;
            let mut seen = HashSet::new();
            let mut sessions = Vec::new();
            let mut listed = HashSet::new();
            let mut observed_bytes: usize = 0;
            for _ in 0..MAX_LIST_PAGES {
                let mut params = json!({});
                if let Some(directory) = directory {
                    params["cwd"] = json!(directory);
                }
                if let Some(cursor) = &cursor {
                    params["cursor"] = json!(cursor);
                }
                let value = client
                    .request_with_timeout("session/list", params, RPC_TIMEOUT)
                    .await
                    .map_err(AgentError::RequestFailed)?;
                observed_bytes = observed_bytes.saturating_add(
                    serde_json::to_vec(&value)
                        .map(|bytes| bytes.len())
                        .unwrap_or(usize::MAX),
                );
                if observed_bytes > 8 * 1024 * 1024 {
                    return Err(AgentError::NotAvailable(
                        "ACP session listing exceeded its byte budget".into(),
                    ));
                }
                let rows = value["sessions"]
                    .as_array()
                    .ok_or_else(|| protocol("ACP list missing sessions"))?;
                for row in rows {
                    let id = row["sessionId"]
                        .as_str()
                        .ok_or_else(|| protocol("ACP listed session missing sessionId"))?;
                    row["cwd"]
                        .as_str()
                        .ok_or_else(|| protocol("ACP listed session missing cwd"))?;
                    if !listed.insert(id.to_owned()) {
                        continue;
                    }
                    if sessions.len() >= 4096 {
                        return Err(AgentError::NotAvailable(
                            "ACP session listing exceeded its session budget".into(),
                        ));
                    }
                    sessions.push(row.clone());
                }
                let Some(next) = value["nextCursor"].as_str() else {
                    return self.project_listed_sessions(sessions).await;
                };
                if next.is_empty() || !seen.insert(next.to_owned()) {
                    return Err(protocol("ACP session cursor did not advance"));
                }
                cursor = Some(next.to_owned());
            }
            Err(AgentError::NotAvailable(
                "ACP session listing exceeded its page budget".into(),
            ))
        }
        .await;
        client.shutdown().await;
        if let Ok(sessions) = &mut result {
            self.link_terminals(directory, sessions).await;
            self.remember_session_metadata(revision, fingerprint, sessions)
                .await;
        }
        result
    }

    /// Shows each listed session a terminal pane holds as held there, and
    /// lists the held ones the native listing lacks when the agent can read
    /// them (`AcpProvider::terminal_sessions`).
    async fn link_terminals(&self, directory: Option<&str>, sessions: &mut Vec<AgentSessionInfo>) {
        let Some(bridge) = self.terminal_bridge() else {
            return;
        };
        let listed: HashSet<_> = sessions.iter().map(|info| info.asid.0.clone()).collect();
        let missing: Vec<_> = bridge
            .held()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|id| !listed.contains(id))
            .collect();
        if !missing.is_empty() {
            if let Some(rows) = P::terminal_sessions(missing, &self.stop) {
                let rows = rows
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| directory.is_none_or(|cwd| row["cwd"].as_str() == Some(cwd)))
                    .collect();
                if let Ok(found) = self.project_listed_sessions(rows).await {
                    sessions.extend(found);
                }
            }
        }
        let ids: Vec<_> = sessions.iter().map(|info| info.asid.0.clone()).collect();
        let mut live = bridge.live(&ids).await.unwrap_or_default();
        for info in sessions {
            if let Some(live) = live.remove(&info.asid.0) {
                live.runtime.apply(info);
            }
        }
    }

    async fn remember_session_metadata(
        &self,
        revision: u64,
        fingerprint: Option<u64>,
        sessions: &[AgentSessionInfo],
    ) {
        let mut metadata = self.session_metadata.lock().await;
        if self.metadata_revision.load(Ordering::Acquire) == revision {
            *metadata = Some(SessionMetadata {
                listed_at: tokio::time::Instant::now(),
                fingerprint,
                sessions: sessions
                    .iter()
                    .map(|info| (info.asid.0.clone(), info.clone()))
                    .collect(),
            });
        }
    }

    async fn project_listed_sessions(
        &self,
        rows: Vec<Value>,
    ) -> Result<Vec<AgentSessionInfo>, AgentError> {
        let mut expected: HashSet<_> = rows
            .iter()
            .filter_map(|row| row["sessionId"].as_str().map(str::to_owned))
            .collect();
        let rows = P::session_metadata(rows, &self.stop).await?;
        for row in &rows {
            let id = row["sessionId"]
                .as_str()
                .ok_or_else(|| protocol("ACP session metadata missing identity"))?;
            if !expected.remove(id) {
                return Err(protocol("ACP session metadata changed listed identities"));
            }
        }
        if !expected.is_empty() {
            return Err(protocol("ACP session metadata dropped listed identities"));
        }
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row["sessionId"].as_str().unwrap();
            let cwd = row["cwd"].as_str().unwrap_or_default();
            let mut info = mapper::session(id, cwd, &row);
            if !std::path::Path::new(cwd).is_absolute() {
                info.directory = None;
            }
            // A native listing proves neither runtime ownership nor idle state.
            info.status = AgentSessionStatus::Unknown;
            let dormant = self.dormant.lock().unwrap().get(id).cloned();
            if let Some(known) = self.retained(id) {
                let mut state = known.state.lock().await;
                let mut changed = false;
                if !known.busy.load(Ordering::Acquire) && row["title"].is_string() {
                    let has_real_title = !state.info.title.trim().is_empty()
                        && state.info.title != state.info.asid.0;
                    if !(has_real_title && is_orchestration_title_noise(&info.title)) {
                        changed = state.info.title != info.title;
                        state.info.title = info.title;
                    }
                    state.info.updated_ms = state.info.updated_ms.max(info.updated_ms);
                }
                info = state.info.clone();
                if changed {
                    let seq = self.mirror.update_session(info.clone()).await;
                    Self::emit(
                        &self.mirror,
                        &self.tx,
                        AgentDomainEvent::SessionUpdated {
                            asid: info.asid.clone(),
                            info: Box::new(info.clone()),
                            seq,
                        },
                    );
                }
            } else if let Some(known) = dormant {
                known.overlay(&mut info);
            } else if info.directory.is_none() {
                info.directory = self
                    .mirror
                    .session_info(&info.asid)
                    .await
                    .and_then(|known| known.directory)
                    .filter(|cwd| std::path::Path::new(cwd).is_absolute());
            }
            if P::KIND == "qoder"
                && info.directory.is_none()
                && row["_muqunEmptySession"].as_bool() == Some(true)
            {
                info.runtime = Some(Self::empty_runtime());
            }
            sessions.push(info);
        }
        Ok(sessions)
    }

    /// What the metadata snapshot says about `id`, or `None` when it cannot
    /// answer: a young snapshot or one the unchanged store vouches for names a
    /// listed session; only the latter also proves an unlisted one absent.
    async fn cached_session_info(
        &self,
        id: &str,
        fingerprint: Option<u64>,
    ) -> Option<Result<AgentSessionInfo, AgentError>> {
        let metadata = self.session_metadata.lock().await;
        let metadata = metadata.as_ref()?;
        let unchanged = metadata.unchanged(fingerprint);
        match metadata.sessions.get(id) {
            Some(info) if unchanged || metadata.listed_at.elapsed() < SESSION_METADATA_TTL => {
                Some(Ok(info.clone()))
            }
            None if unchanged => Some(Err(AgentError::SessionNotFound(id.into()))),
            _ => None,
        }
    }

    async fn native_session_info(&self, id: &str) -> Result<AgentSessionInfo, AgentError> {
        // The task follower and Home refresh read saved sessions every minute,
        // longer than the metadata cache: the store token keeps an unchanged
        // store's snapshot answering instead of starting a process each time.
        let probe = *self.session_store.lock().unwrap();
        let fingerprint = tokio::task::spawn_blocking(probe).await.ok().flatten();
        if let Some(answer) = self.cached_session_info(id, fingerprint).await {
            return answer;
        }
        let _refresh = self.metadata_refresh.lock().await;
        if let Some(answer) = self.cached_session_info(id, fingerprint).await {
            return answer;
        }
        // A snapshot kept only by its age must not become a cached claim that
        // an exact native identity was deleted or never existed.
        self.read_native_sessions(None, fingerprint)
            .await?
            .into_iter()
            .find(|info| info.asid.0 == id)
            .ok_or_else(|| AgentError::SessionNotFound(id.into()))
    }

    fn empty_runtime() -> SessionRuntime {
        SessionRuntime {
            transcript: Some(TranscriptSource::Persisted),
            source: RuntimeSource::Native,
            interaction: RuntimeInteraction::Unavailable,
            status: Some(TerminalRuntimeStatus::Unknown),
            terminal: None,
            reason: Some(RuntimeReason::NotLoaded),
        }
    }

    async fn readonly_empty_snapshot(&self, id: &str) -> Result<bool, AgentError> {
        if self.retained(id).is_some() || self.dormant.lock().unwrap().contains_key(id) {
            return Ok(false);
        }
        // A terminal-held session is read from its transcript instead.
        if self.terminal_live(id).await.is_some() {
            return Ok(false);
        }
        let info = self.native_session_info(id).await?;
        if info.directory.is_some() || info.runtime.as_ref() != Some(&Self::empty_runtime()) {
            return Ok(false);
        }
        if let Some(snapshot) = self.mirror.get_snapshot(&info.asid).await {
            if !snapshot.timeline.is_empty()
                || !snapshot.permissions.is_empty()
                || !snapshot.forms.is_empty()
                || !snapshot.inbox.is_empty()
            {
                return Err(AgentError::NotAvailable(
                    "Native empty-session metadata conflicts with the retained conversation".into(),
                ));
            }
            return Ok(true);
        }
        let revision = self.mirror.snapshot_read_revision(&info.asid).await;
        let snapshot = AgentSessionSnapshot {
            info,
            timeline: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            inbox: self.queue().items(id),
            seq: 0,
        };
        if self
            .mirror
            .refresh_prepared_snapshot(snapshot, revision.0, revision.1, None)
            .await?
            .is_none()
        {
            return Err(AgentError::NotAvailable(
                "Empty-session snapshot changed; refresh again".into(),
            ));
        }
        Ok(true)
    }

    async fn ensure_loaded(&self, id: &str) -> Result<Arc<Session>, AgentError> {
        self.activate(id, false, false).await
    }

    async fn activate(
        &self,
        id: &str,
        explicit_prepare: bool,
        reserve_prompt: bool,
    ) -> Result<Arc<Session>, AgentError> {
        // A terminal holds it: never a second agent process.
        if let Some(live) = self.terminal_live(id).await {
            return Err(AgentError::TerminalInteraction(Box::new(live.runtime)));
        }
        {
            let _mutation = self.mutations.lock().await;
            if let Some(session) = self.retained(id) {
                let retirement = session.retirement.lock().await;
                if session.connected.load(Ordering::Acquire)
                    && !session.catalog_poisoned.load(Ordering::Acquire)
                {
                    if reserve_prompt
                        && session
                            .busy
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                    {
                        return Err(AgentError::NotAvailable(
                            "ACP session is already processing a turn".into(),
                        ));
                    }
                    if explicit_prepare {
                        session.state.lock().await.last_activity = tokio::time::Instant::now();
                    }
                    drop(retirement);
                    return Ok(session);
                }
                drop(retirement);
                // Its end decides whether it may be loaded again (below).
                tokio::time::timeout(RETIREMENT_TIMEOUT, session.finished.cancelled())
                    .await
                    .map_err(|_| {
                        AgentError::NotAvailable("Previous ACP generation has not stopped".into())
                    })?;
            }
            if reserve_prompt {
                self.refuse_unopened_prompt(id)?;
            }
        }
        let session = self.load_once(id).await?;
        if reserve_prompt
            && session
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Err(AgentError::NotAvailable(
                "ACP session is already processing a turn".into(),
            ));
        }
        Ok(session)
    }

    /// A prompt never replays one an unexpectedly ended process may have
    /// lost; the App's open (`/prepare`) restores it first. Reads, model or
    /// mode switches and deletion load it without this.
    fn refuse_unopened_prompt(&self, id: &str) -> Result<(), AgentError> {
        if self
            .dormant
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|entry| entry.kind == DormantKind::Unexpected)
        {
            return Err(AgentError::OpenRequired("The conversation's agent process ended unexpectedly; open the conversation again before sending; delivery was not retried".into()));
        }
        Ok(())
    }

    /// Load `id`, or wait for the load already under way. The load runs on
    /// its own: a caller that stops waiting (a request timeout, a closed
    /// connection, an App retry) neither cancels it nor kills the process
    /// it started, and the next caller attaches to the same process.
    async fn load_once(&self, id: &str) -> Result<Arc<Session>, AgentError> {
        use futures::FutureExt;
        let flight = {
            let mut flights = self.activations.lock().unwrap();
            match flights.get(id) {
                Some((_, flight)) => flight.clone(),
                None => {
                    let driver = self
                        .me
                        .upgrade()
                        .ok_or_else(|| AgentError::NotAvailable("ACP runtime stopped".into()))?;
                    let number = self.next_activation.fetch_add(1, Ordering::Relaxed);
                    let owned = id.to_owned();
                    let task = tokio::spawn(async move {
                        let result = driver.load(&owned).await;
                        let mut flights = driver.activations.lock().unwrap();
                        if flights
                            .get(&owned)
                            .is_some_and(|(current, _)| *current == number)
                        {
                            flights.remove(&owned);
                        }
                        result
                    });
                    let flight = async move {
                        task.await.unwrap_or_else(|_| {
                            Err(AgentError::NotAvailable("ACP session load stopped".into()))
                        })
                    }
                    .boxed()
                    .shared();
                    flights.insert(id.to_owned(), (number, flight.clone()));
                    flight
                }
            }
        };
        flight.await
    }

    async fn load(&self, id: &str) -> Result<Arc<Session>, AgentError> {
        let _mutation = self.mutations.lock().await;
        if let Some(session) = self.retained(id) {
            if session.connected.load(Ordering::Acquire) {
                return Ok(session);
            }
            tokio::time::timeout(RETIREMENT_TIMEOUT, session.finished.cancelled())
                .await
                .map_err(|_| {
                    AgentError::NotAvailable("Previous ACP generation has not stopped".into())
                })?;
        }
        let dormant = self.dormant.lock().unwrap().get(id).cloned();
        let info = match &dormant {
            Some(entry) => self.dormant_info(id, entry).await?,
            None => self.native_session_info(id).await?,
        };
        let directory = info.directory.clone()
            .filter(|cwd| std::path::Path::new(cwd).is_absolute())
            .ok_or_else(|| AgentError::NotAvailable("The native session has no verified working directory; open it in Qoder or FX once before loading it here".into()))?;
        // The model to come back on: the one this run held the session with,
        // else the newer of the one last selected in it (kept across
        // restarts) and the one its transcript's last reply ran with -- a
        // switch made where the Gateway cannot see it (a terminal) shows
        // only as a later reply.
        let held = dormant
            .as_ref()
            .is_some_and(|entry| entry.info.model.is_some());
        let (selected, recorded) = if held {
            (None, None)
        } else {
            let selected = match self.store.get() {
                Some(db) => session_models::load(db, P::KIND, id).await,
                None => None,
            };
            let recorded = P::transcript_model(&directory, id).await.ok().flatten();
            match (selected, recorded) {
                (Some((_, selected_ms)), Some(recorded))
                    if recorded.at_ms.is_some_and(|at| at > selected_ms) =>
                {
                    (None, Some(recorded))
                }
                (Some((model, _)), _) => (Some(model), None),
                (None, recorded) => (None, recorded),
            }
        };
        let session = self.open(&directory, Some(info)).await?;
        if let Some(model) = selected {
            let provider = session
                .state
                .lock()
                .await
                .info
                .model
                .as_ref()
                .map(|current| current.provider_id.clone());
            if P::PROVIDER_CONFIG && provider.as_ref() != Some(&model.provider_id) {
                if let Err(error) = self
                    .select_config(&session, "provider", &model.provider_id)
                    .await
                {
                    tracing::warn!(session = id, %error, "could not restore the selected provider");
                }
            }
            self.restore_recorded_model(&session, id, &model.model_id, model.variant.as_deref())
                .await;
        } else if let Some(recorded) = recorded {
            self.restore_recorded_model(&session, id, &recorded.model, recorded.effort.as_deref())
                .await;
        }
        if let Some(entry) = dormant {
            session.state.lock().await.owned_mutations = entry.owned_mutations || self.owns(id);
            if let Some(model) = &entry.info.model {
                if session.state.lock().await.info.model.as_ref() != Some(model) {
                    // Model/effort choices are session-scoped. Restore the
                    // previous offered selection without changing host defaults.
                    self.select_model(&session, model).await?;
                }
            }
            self.dormant.lock().unwrap().remove(id);
        }
        if P::TRANSCRIPT_USAGE {
            // Restoring the conversation must not wait for a lifetime usage
            // scan. Publish its result through the ordinary session event.
            Self::refresh_tokens(&session, &self.mirror, &self.tx);
        }
        Ok(session)
    }

    async fn observed_snapshot(
        &self,
        id: &str,
    ) -> Result<Option<AgentSessionSnapshot>, AgentError> {
        if self.retained(id).is_some() {
            return Ok(None);
        }
        if let Some(snapshot) = self.parked_snapshot(id).await {
            return Ok(Some(snapshot));
        }
        if let Some(live) = self.terminal_live(id).await {
            return self.terminal_snapshot(id, &live).await.map(Some);
        }
        // Not held here (the Gateway restarted, or its parked copy expired):
        // reading it loads it, as opening it does.
        self.activate(id, true, false).await?;
        Ok(None)
    }

    /// A parked session's retained history, read without waking it.
    async fn parked_snapshot(&self, id: &str) -> Option<AgentSessionSnapshot> {
        if !self.dormant.lock().unwrap().contains_key(id) {
            return None;
        }
        self.mirror.get_snapshot(&AgentSessionId::from(id)).await
    }

    async fn dormant_info(
        &self,
        id: &str,
        entry: &DormantSession,
    ) -> Result<AgentSessionInfo, AgentError> {
        if entry.complete_metadata {
            return Ok(entry.info.clone());
        }
        let mut info = match self.mirror.session_info(&AgentSessionId::from(id)).await {
            Some(info) => info,
            None => self.native_session_info(id).await?,
        };
        entry.overlay(&mut info);
        Ok(info)
    }

    /// A new session; `scoped`: its own `mcpServers`, kept for its later
    /// starts in this process (`create_scoped_session`).
    async fn create_with(
        &self,
        directory: Option<&str>,
        model: Option<&ModelRef>,
        mode: Option<&str>,
        auto_approve: bool,
        scoped: Option<Value>,
    ) -> Result<AgentSessionInfo, AgentError> {
        if model.is_some() && !P::MODEL_SELECTION {
            return Err(AgentError::Unsupported("ACP model selection".into()));
        }
        if mode.is_some() && !P::SESSION_MODES {
            return Err(AgentError::Unsupported("ACP mode selection".into()));
        }
        let directory = directory.unwrap_or(&self.default_directory);
        if !std::path::Path::new(directory).is_dir() {
            return Err(AgentError::WorkspaceMissing(directory.into()));
        }
        let _mutation = self.mutations.lock().await;
        self.invalidate_session_lists().await;
        let launch_bypass = P::LAUNCH_BYPASS.is_some()
            && (auto_approve
                || mode.is_some_and(|m| crate::agents::auto_approve::is_elevating(P::KIND, m)));
        let opened = self
            .open_launch(directory, None, launch_bypass, scoped.clone())
            .await;
        self.invalidate_session_lists().await;
        let session = opened?;
        if let Some(servers) = scoped {
            let id = session.state.lock().await.info.asid.0.clone();
            self.scoped_servers.lock().unwrap().insert(id, servers);
        }
        if launch_bypass {
            let id = session.state.lock().await.info.asid.0.clone();
            self.launch_bypass.lock().unwrap().insert(id.clone());
            self.save_launch_bypass(&id, true).await;
        }
        if let Some(model) = model {
            if let Err(error) = self.select_model(&session, model).await {
                let id = session.state.lock().await.info.asid.0.clone();
                return Err(AgentError::RequestFailed(format!("ACP session {id} was created, but model selection failed: {error}; do not retry creation")));
            }
        }
        // An elevating mode (a remembered one, sent back by the App) is
        // applied only when this session's own list offers it; otherwise
        // the session keeps the adapter's default.
        let mode = match mode {
            Some(mode) if crate::agents::session_defaults::ELEVATING_MODES.contains(&mode) => {
                let state = session.state.lock().await;
                let offered = state.catalog.modes.iter().any(|m| m.id == mode);
                if !offered {
                    tracing::info!(
                        mode,
                        "the new session does not offer this mode; keeping its default"
                    );
                }
                offered.then_some(mode)
            }
            other => other,
        };
        if let Some(mode) = mode {
            if let Err(error) = self.select_mode(&session, mode).await {
                let id = session.state.lock().await.info.asid.0.clone();
                return Err(AgentError::RequestFailed(format!("ACP session {id} was created, but mode selection failed: {error}; do not retry creation")));
            }
        }
        let info = session.state.lock().await.info.clone();
        drop(_mutation);
        if auto_approve && !launch_bypass {
            let _ = self.set_auto_approve(&info.asid.0, true).await;
        }
        Ok(info)
    }

    async fn open(
        &self,
        directory: &str,
        existing: Option<AgentSessionInfo>,
    ) -> Result<Arc<Session>, AgentError> {
        let bypass = existing.as_ref().is_some_and(|info| {
            self.launch_bypassed(&info.asid.0)
                || (!info.backend_session_id.is_empty()
                    && self.launch_bypassed(&info.backend_session_id))
                || self
                    .native_ids
                    .lock()
                    .unwrap()
                    .get(&info.asid.0)
                    .is_some_and(|native| self.launch_bypassed(native))
        });
        self.open_launch(directory, existing, bypass, None).await
    }

    /// `bypass`: start the child with the provider's launch bypass flag. Used
    /// for an empty launch-bypass rebind that must `session/new` under the
    /// flag (there is no existing native id to load). `servers`: the
    /// `mcpServers` to start it with instead of [`AcpDriver::start_servers`].
    async fn open_launch(
        &self,
        directory: &str,
        existing: Option<AgentSessionInfo>,
        bypass: bool,
        servers: Option<Value>,
    ) -> Result<Arc<Session>, AgentError> {
        {
            let sessions = self.sessions.lock().unwrap();
            let dormant = self.dormant.lock().unwrap();
            if dormant.len() + sessions.len() >= MAX_DORMANT_SESSIONS
                && existing
                    .as_ref()
                    .is_none_or(|info| !dormant.contains_key(&info.asid.0))
            {
                return Err(AgentError::NotAvailable(
                    "ACP recovery metadata capacity exhausted".into(),
                ));
            }
            if sessions.len() >= MAX_CONNECTIONS {
                return Err(AgentError::NotAvailable(
                    "ACP active-session capacity exhausted".into(),
                ));
            }
        }
        let new_session = existing.is_none();
        // App-facing asid (stable across empty launch-bypass rebinds).
        let app_id = existing.as_ref().map(|info| info.asid.0.clone());
        // ACP identity to load: the rebound native id when one was recorded.
        let acp_id = app_id.as_ref().map(|id| {
            self.native_ids
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.clone())
        });
        let revision = match &app_id {
            Some(id) => {
                self.mirror
                    .native_reload_revision(&AgentSessionId::from(id.as_str()))
                    .await
            }
            None => Default::default(),
        };
        if let Some(id) = &app_id {
            if let Some(live) = self.terminal_live(id).await {
                return Err(AgentError::TerminalInteraction(Box::new(live.runtime)));
            }
        }
        let (client, mut events, capabilities) = self.initialized_for(directory, bypass).await?;
        if acp_id.is_some() && capabilities["loadSession"].as_bool() != Some(true) {
            client.shutdown().await;
            return Err(AgentError::Unsupported(
                "ACP native session history loading".into(),
            ));
        }
        let method = if acp_id.is_some() {
            "session/load"
        } else {
            "session/new"
        };
        let mut params = json!({ "cwd": directory });
        let servers = match servers {
            Some(servers) => servers,
            None => self.start_servers(app_id.as_deref()).await,
        };
        Self::add_mcp_servers(&mut params, servers);
        if let Some(id) = &acp_id {
            params["sessionId"] = json!(id);
        }
        if let Some(prompt) = self.system_prompt(app_id.as_deref()) {
            params["systemPrompt"] = prompt;
        }
        let request = client
            .start_request(method, params)
            .await
            .map_err(AgentError::RequestFailed)?;
        let response = request.wait_with_timeout(RPC_TIMEOUT);
        tokio::pin!(response);
        let mut projection = Projection::new(P::REQUIRE_MESSAGE_ID);
        let mut deferred = Vec::new();
        let mut deferred_bytes: usize = 0;
        // Drain as the full load replays, instead of leaving the bounded transport
        // subscription full while waiting for the response.
        let value = loop {
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Ok(AcpEvent::Notification { method, params }) if method == "session/update" => {
                        if let Err(error) = Self::absorb_replay(acp_id.as_deref(), params, &mut projection, &mut deferred, &mut deferred_bytes) {
                            client.shutdown().await;
                            return Err(error);
                        }
                    },
                    Ok(AcpEvent::Disconnected { reason }) => { client.shutdown().await; return Err(AgentError::Network(reason)); },
                    Ok(AcpEvent::Request { .. }) => {
                        client.shutdown().await;
                        return Err(AgentError::NotAvailable("ACP requested user interaction before the session was loaded; open it in the agent's terminal".into()));
                    },
                    Ok(_) => {},
                    Err(_) => { client.shutdown().await; return Err(protocol("ACP history stream was interrupted")); },
                },
                value = &mut response => break value,
            }
        };
        let value = match value {
            Ok(value) => value,
            Err(error) => {
                client.shutdown().await;
                if is_auth_required(&error) {
                    *self.signin_failure.lock().unwrap() = Some(crate::now_unix_ms() as u64);
                }
                return Err(AgentError::RequestFailed(error));
            }
        };
        *self.signin_failure.lock().unwrap() = None;
        while let Ok(event) = events.try_recv() {
            match event {
                AcpEvent::Notification { method, params } if method == "session/update" => {
                    if let Err(error) = Self::absorb_replay(
                        acp_id.as_deref(),
                        params,
                        &mut projection,
                        &mut deferred,
                        &mut deferred_bytes,
                    ) {
                        client.shutdown().await;
                        return Err(error);
                    }
                }
                AcpEvent::Disconnected { reason } => {
                    client.shutdown().await;
                    return Err(AgentError::Network(reason));
                }
                AcpEvent::Request { .. } => {
                    client.shutdown().await;
                    return Err(AgentError::NotAvailable("ACP requested interaction before session load completed; use the agent's terminal".into()));
                }
                _ => {}
            }
        }
        let native_id = acp_id
            .or_else(|| value["sessionId"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                protocol(
                    "ACP session creation returned no sessionId; do not retry creation automatically",
                )
            })?;
        if native_id.is_empty() || native_id.len() > 256 || native_id.chars().any(char::is_control)
        {
            client.shutdown().await;
            return Err(protocol(
                "ACP returned an invalid native session identity; do not retry creation",
            ));
        }
        // App-facing asid: keep a rebound identity; otherwise the native one.
        let id = app_id.unwrap_or_else(|| native_id.clone());
        let mut info = existing.unwrap_or_else(|| mapper::session(&id, directory, &value));
        info.asid = AgentSessionId::from(id.as_str());
        info.status = AgentSessionStatus::Idle;
        info.runtime = None;
        info.error = None;
        info.model = mapper::selected_model_for(&value, P::KIND);
        if info.updated_ms == 0 {
            info.updated_ms = mapper::now_ms();
        }
        info.mode = value
            .pointer("/modes/currentModeId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut catalog = mapper::catalog_for(&value, P::KIND);
        if P::SESSION_MODES {
            (catalog.modes, catalog.defaults.mode) = mapper::session_modes(&value);
            info.mode.clone_from(&catalog.defaults.mode);
        }
        if new_session {
            self.owned.lock().unwrap().mark(&id);
        }
        let (completions, completed) = mpsc::unbounded_channel();
        let mut state = SessionState {
            native_id: native_id.clone(),
            info,
            catalog,
            config: value.clone(),
            owned_mutations: self.owns(&id),
            usage: mapper::SessionUsage::new(new_session),
            ignore_turn_usage: false,
            projection,
            permissions: HashMap::new(),
            last_activity: tokio::time::Instant::now(),
            recovery: None,
            prompt_checkpoint: None,
            prompt_user_digest: None,
            turn_had_output: false,
            refused_permission: None,
            forms: HashMap::new(),
            hidden_command: false,
            background_work: false,
            process_baseline: client
                .process_id()
                .and_then(crate::agents::adapters::codex::process_tree::descendants),
            prompted: false,
            restore_mode: None,
        };
        for params in deferred {
            if params["sessionId"].as_str() != Some(native_id.as_str()) {
                client.shutdown().await;
                return Err(protocol("ACP history replay changed session identity"));
            }
            if let Err(error) = Self::reduce(&mut state, &params["update"]) {
                client.shutdown().await;
                return Err(error);
            }
        }
        if state.projection.elided() > 0 {
            tracing::info!(
                session = %id,
                elided = state.projection.elided(),
                "ACP history replay was longer than the retained window; its oldest rows are not shown"
            );
        }
        if self.stop.is_cancelled() {
            client.shutdown().await;
            return Err(AgentError::NotAvailable(
                "ACP runtime stopped while loading a session".into(),
            ));
        }
        // Native replay ids need not survive a load. Only a fully validated
        // replacement may replace the old snapshot; no replay row is broadcast.
        let snapshot = AgentSessionSnapshot {
            info: state.info.clone(),
            timeline: state
                .projection
                .timeline()
                .into_iter()
                .map(|mut row| {
                    row.seq = 0;
                    row
                })
                .collect(),
            permissions: Vec::new(),
            forms: Vec::new(),
            inbox: self.queue().items(&id),
            seq: 0,
        };
        // No other generation of this session runs while it loads, so what
        // was written meanwhile (an App refresh or cold read of the parked
        // copy) came from the Gateway's older copy: the replay is newer. Take
        // the new revision and replace again instead of discarding a process
        // that loaded correctly; give up only if writes never stop.
        let mut revision = revision;
        let mut attempts = 0;
        while !self
            .mirror
            .replace_native_snapshot(snapshot.clone(), revision)
            .await?
        {
            attempts += 1;
            if attempts == 3 {
                client.shutdown().await;
                return Err(AgentError::NotAvailable(
                    "ACP session changed while loading; refresh again".into(),
                ));
            }
            revision = self
                .mirror
                .native_reload_revision(&AgentSessionId::from(id.as_str()))
                .await;
        }
        if !state.catalog.commands.is_empty() {
            self.commands_observed.store(true, Ordering::Release);
        }
        state.last_activity = tokio::time::Instant::now();
        let account = P::signed_in_account(&self.stop).await.ok().flatten();
        let session = Arc::new(Session {
            client,
            state: Mutex::new(state),
            busy: AtomicBool::new(false),
            connected: AtomicBool::new(true),
            catalog_poisoned: AtomicBool::new(false),
            completions,
            prompt_capabilities: PromptCapabilities {
                images: capabilities
                    .pointer("/promptCapabilities/image")
                    .and_then(Value::as_bool)
                    == Some(true),
                embedded_context: capabilities
                    .pointer("/promptCapabilities/embeddedContext")
                    .and_then(Value::as_bool)
                    == Some(true),
            },
            native_capabilities: capabilities,
            commands_observed: self.commands_observed.clone(),
            limits_store: self.limits_store.clone(),
            account,
            store: self.store.get().cloned(),
            finished: CancellationToken::new(),
            retirement: Mutex::new(()),
            usage_read: Mutex::new(()),
            usage_refresh: AtomicBool::new(false),
            inbox: self.inbox.clone(),
            turn_gate: Arc::new(Mutex::new(())),
        });
        self.sessions
            .lock()
            .unwrap()
            .insert(id.clone(), session.clone());
        Self::emit(
            &self.mirror,
            &self.tx,
            AgentDomainEvent::Resync {
                asid: id.as_str().into(),
                reason: "acp_session_loaded".into(),
            },
        );
        Self::listen(
            session.clone(),
            ListenerContext {
                sessions: self.sessions.clone(),
                dormant: self.dormant.clone(),
                idle_timeout_secs: self.idle_timeout_secs.clone(),
                binary: self.binary.clone(),
                inspection: self.inspection.clone(),
            },
            events,
            completed,
            self.mirror.clone(),
            self.tx.clone(),
            self.stop.child_token(),
        );
        // Compute idle-retirement recovery evidence asynchronously so opening
        // a cold session does not block first paint on a second full-file parse.
        if P::IDLE_RETIREMENT {
            let session = session.clone();
            let inspection = self.inspection.clone();
            let binary = self.binary.clone();
            let directory = directory.to_owned();
            let native_id = native_id.clone();
            let stop = self.stop.child_token();
            tokio::spawn(async move {
                let _inspection = inspection.lock().await;
                if stop.is_cancelled() || session.finished.is_cancelled() {
                    return;
                }
                if let Ok(snapshot) =
                    P::recovery_snapshot(&binary, &directory, &native_id, &stop).await
                {
                    let mut state = session.state.lock().await;
                    if !state.prompted
                        && state.recovery.is_none()
                        && snapshot.session_id == native_id
                        && Self::snapshot_matches_projection(&snapshot, &state.projection)
                    {
                        state.recovery = Some(RecoveryEvidence::Loaded(snapshot.checkpoint()));
                    }
                }
            });
        }
        Ok(session)
    }

    fn emit(
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        mut event: AgentDomainEvent,
    ) {
        mirror.stamp_event(&mut event);
        let _ = tx.send(event);
    }

    async fn status(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        status: AgentSessionStatus,
        error: Option<AgentErrorInfo>,
    ) {
        let asid = {
            let mut state = session.state.lock().await;
            state.info.status = status;
            state.info.error = error.clone();
            state.info.updated_ms = mapper::now_ms();
            state.info.asid.clone()
        };
        if let Some(seq) = mirror.update_status(&asid, status, error.clone()).await {
            Self::emit(
                mirror,
                tx,
                AgentDomainEvent::StatusChanged {
                    asid,
                    status,
                    error,
                    seq,
                },
            );
        }
    }

    /// Updates that amend the session (title, usage, catalog, mode, config)
    /// rather than its timeline.
    fn is_session_update(update: &Value) -> bool {
        matches!(
            update["sessionUpdate"].as_str(),
            Some(
                "session_info_update"
                    | "usage_update"
                    | "available_commands_update"
                    | "current_mode_update"
                    | "config_option_update"
            )
        )
    }

    /// A replayed `session/load` update. Timeline rows go straight into the
    /// projection, which keeps the newest window of them, so a transcript of
    /// any length loads; only session-level updates wait for the response
    /// they amend. A `session/new` has no identity yet: everything waits.
    fn absorb_replay(
        id: Option<&str>,
        params: Value,
        projection: &mut Projection,
        deferred: &mut Vec<Value>,
        deferred_bytes: &mut usize,
    ) -> Result<(), AgentError> {
        if let Some(id) = id {
            if params["sessionId"].as_str() != Some(id) {
                return Err(protocol("ACP history replay changed session identity"));
            }
            if !Self::is_session_update(&params["update"]) {
                return Self::project(projection, false, &params["update"]).map(drop);
            }
        }
        *deferred_bytes = deferred_bytes
            .saturating_add(serde_json::to_vec(&params).map_or(usize::MAX, |bytes| bytes.len()));
        if *deferred_bytes > MAX_DEFERRED_REPLAY_BYTES
            || deferred.len() >= MAX_DEFERRED_REPLAY_UPDATES
        {
            return Err(AgentError::NotAvailable("ACP session metadata replay exceeds the Gateway budget; open this session in the agent's terminal".into()));
        }
        deferred.push(params);
        Ok(())
    }

    fn project(
        projection: &mut Projection,
        hidden_command: bool,
        update: &Value,
    ) -> Result<Option<TimelineItem>, AgentError> {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk" | "agent_thought_chunk") if hidden_command => Ok(None),
            // A rename leaves its command in the history; it is not a prompt.
            Some("user_message_chunk")
                if P::RENAME_COMMAND.is_some_and(|command| {
                    update["content"]["text"]
                        .as_str()
                        .and_then(|text| text.strip_prefix(command))
                        .is_some_and(|rest| rest.starts_with(' '))
                }) =>
            {
                Ok(None)
            }
            _ => projection.update(update),
        }
    }

    fn reduce(
        state: &mut SessionState,
        update: &Value,
    ) -> Result<Option<TimelineItem>, AgentError> {
        if !Self::is_session_update(update) {
            return Self::project(&mut state.projection, state.hidden_command, update);
        }
        match update["sessionUpdate"].as_str() {
            Some("session_info_update") => {
                if let Some(title) = update["title"].as_str() {
                    let has_real_title = !state.info.title.trim().is_empty()
                        && state.info.title != state.info.asid.0;
                    if !(has_real_title && is_orchestration_title_noise(title)) {
                        state.info.title = title.into();
                    }
                }
                Ok(None)
            }
            Some("usage_update") => {
                if let Some(used) = update["used"].as_u64() {
                    state.info.context_usage = Some(SessionContextUsage {
                        tokens: None,
                        total_tokens: used,
                        limit: update["size"].as_u64().map(|size| json!({"context":size})),
                    });
                }
                Ok(None)
            }
            Some("available_commands_update") => {
                state.catalog.commands = operations::commands(update)?;
                Ok(None)
            }
            Some("current_mode_update") => {
                state.info.mode = update["currentModeId"].as_str().map(str::to_owned);
                if P::SESSION_MODES {
                    state.catalog.defaults.mode = state.info.mode.clone();
                }
                Ok(None)
            }
            Some("config_option_update") => {
                state.config["configOptions"] = update["configOptions"].clone();
                let mut catalog = mapper::catalog_for(&state.config, P::KIND);
                catalog.commands = state.catalog.commands.clone();
                catalog.modes = state.catalog.modes.clone();
                catalog.defaults.mode = state.catalog.defaults.mode.clone();
                state.catalog = catalog;
                state.config["configOptions"] = update["configOptions"].clone();
                state.info.model = mapper::selected_model_for(&state.config, P::KIND);
                // `session/set_mode` answers with this update alone.
                if P::SESSION_MODES {
                    if let Some(current) = mapper::config_option(&state.config, "mode")
                        .and_then(|option| option["currentValue"].as_str())
                    {
                        state.info.mode = Some(current.into());
                        state.catalog.defaults.mode = Some(current.into());
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn notification(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        params: &Value,
    ) {
        let mut state = session.state.lock().await;
        let asid = state.info.asid.clone();
        if params["sessionId"].as_str() != Some(state.acp_id()) {
            session.connected.store(false, Ordering::Release);
            state.info.status = AgentSessionStatus::Unknown;
            if let Some(seq) = mirror
                .update_status(&asid, AgentSessionStatus::Unknown, None)
                .await
            {
                Self::emit(
                    mirror,
                    tx,
                    AgentDomainEvent::StatusChanged {
                        asid: asid.clone(),
                        status: AgentSessionStatus::Unknown,
                        error: None,
                        seq,
                    },
                );
            }
            Self::emit(
                mirror,
                tx,
                AgentDomainEvent::Resync {
                    asid,
                    reason: "ACP event changed session identity".into(),
                },
            );
            return;
        }
        if P::starts_background_work(&params["update"]) {
            state.background_work = true;
        }
        match params["update"]["sessionUpdate"].as_str() {
            Some("usage_update") => {
                P::observe_usage_update(&session.limits_store, &params["update"])
            }
            Some("notice") => {
                P::observe_notice(&session.limits_store, &params["update"]);
                if P::is_poisoned_model_catalog_notice(&params["update"]) {
                    session.catalog_poisoned.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
        if session.busy.load(Ordering::Acquire)
            && params["update"]["sessionUpdate"].as_str() == Some("agent_message_chunk")
            && params["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
        {
            state.turn_had_output = true;
        }
        let old_info = state.info.clone();
        let old_commands = state.catalog.commands.clone();
        let rewritten_notice = (params["update"]["sessionUpdate"].as_str() == Some("notice"))
            .then(|| P::rewrite_notice(&params["update"]))
            .flatten();
        let reduced = Self::reduce(
            &mut state,
            rewritten_notice.as_ref().unwrap_or(&params["update"]),
        );
        // A switch made inside the agent (Claude Code's `/model` typed as a
        // prompt) is the session's selection as much as one made here.
        if let (Ok(_), Some(db), Some(model)) = (&reduced, &session.store, &state.info.model) {
            if old_info.model.as_ref() != Some(model) {
                session_models::save(db, P::KIND, &asid.0, model).await;
            }
        }
        match reduced {
            Ok(Some(row)) => {
                let event = mirror.record_timeline_upsert(&asid, vec![row]).await;
                Self::emit(mirror, tx, event);
            }
            Ok(None) if old_commands != state.catalog.commands => {
                if !state.catalog.commands.is_empty() {
                    session.commands_observed.store(true, Ordering::Release);
                }
                Self::emit(
                    mirror,
                    tx,
                    AgentDomainEvent::Resync {
                        asid,
                        reason: "agent_catalog_changed".into(),
                    },
                );
            }
            Ok(None) if old_info != state.info => {
                let info = state.info.clone();
                let seq = mirror.update_session(info.clone()).await;
                Self::emit(
                    mirror,
                    tx,
                    AgentDomainEvent::SessionUpdated {
                        asid,
                        info: Box::new(info),
                        seq,
                    },
                );
            }
            Ok(None) => {}
            Err(error) => {
                session.connected.store(false, Ordering::Release);
                state.info.status = AgentSessionStatus::Unknown;
                let error_info = Some(AgentErrorInfo {
                    name: "AcpHistoryUnavailable".into(),
                    message: error.to_string(),
                    status: None,
                    retry_after_ms: None,
                });
                state.info.error = error_info.clone();
                if let Some(seq) = mirror
                    .update_status(&asid, AgentSessionStatus::Unknown, error_info.clone())
                    .await
                {
                    Self::emit(
                        mirror,
                        tx,
                        AgentDomainEvent::StatusChanged {
                            asid: asid.clone(),
                            status: AgentSessionStatus::Unknown,
                            error: error_info,
                            seq,
                        },
                    );
                }
                Self::emit(
                    mirror,
                    tx,
                    AgentDomainEvent::Resync {
                        asid,
                        reason: error.to_string(),
                    },
                );
            }
        }
    }

    /// Cursor checklist extension: project into `AgentPart::Todo` and ack.
    async fn cursor_todos(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        rpc_id: Option<Value>,
        params: Value,
    ) {
        let mut state = session.state.lock().await;
        if let Some(sid) = params["sessionId"].as_str() {
            if sid != state.acp_id() {
                tracing::warn!(
                    session = %state.info.asid.0,
                    agent = P::KIND,
                    requested = sid,
                    "cursor/update_todos names another session; ignored"
                );
                if let Some(id) = rpc_id {
                    let _ = session
                        .client
                        .respond_error(id, -32602, "Session identity mismatch")
                        .await;
                }
                return;
            }
        }
        match state.projection.apply_todos(&params) {
            Ok(Some(row)) => {
                let asid = state.info.asid.clone();
                let event = mirror.record_timeline_upsert(&asid, vec![row]).await;
                drop(state);
                Self::emit(mirror, tx, event);
                if let Some(id) = rpc_id {
                    let _ = session.client.respond(id, json!({})).await;
                }
            }
            Ok(None) => {
                drop(state);
                if let Some(id) = rpc_id {
                    let _ = session.client.respond(id, json!({})).await;
                }
            }
            Err(error) => {
                tracing::warn!(
                    session = %state.info.asid.0,
                    agent = P::KIND,
                    %error,
                    "cursor/update_todos could not be applied"
                );
                drop(state);
                if let Some(id) = rpc_id {
                    let _ = session
                        .client
                        .respond_error(id, -32602, "Invalid todo update")
                        .await;
                }
            }
        }
    }

    async fn event(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        event: AcpEvent,
    ) -> bool {
        match event {
            AcpEvent::Notification { method, params } if method == "session/update" => {
                Self::notification(session, mirror, tx, &params).await
            }
            AcpEvent::Request { id, method, params } if method == "session/request_permission" => {
                let mut state = session.state.lock().await;
                if params["sessionId"].as_str() != Some(state.acp_id()) {
                    tracing::warn!(
                        session = %state.info.asid.0,
                        agent = P::KIND,
                        requested = params["sessionId"].as_str().unwrap_or("-"),
                        "ACP permission request names another session; refused"
                    );
                    let _ = session
                        .client
                        .respond_error(id, -32602, "Session identity mismatch")
                        .await;
                    return true;
                }
                match state
                    .projection
                    .permission(id.clone(), &params, P::PERMISSION_FIELDS)
                {
                    Ok(mut permission) => {
                        let mut tool = params["toolCall"].clone();
                        tool["sessionUpdate"] = json!("tool_call");
                        match state.projection.update(&tool) {
                            Ok(Some(row)) => {
                                permission.request.source_message_id = Some(row.message_id.clone());
                                let event = mirror
                                    .record_timeline_upsert(&state.info.asid, vec![row])
                                    .await;
                                Self::emit(mirror, tx, event);
                            }
                            Ok(None) => {}
                            Err(error) => {
                                session.connected.store(false, Ordering::Release);
                                state.info.status = AgentSessionStatus::Unknown;
                                let asid = state.info.asid.clone();
                                if let Some(seq) = mirror
                                    .update_status(&asid, AgentSessionStatus::Unknown, None)
                                    .await
                                {
                                    Self::emit(
                                        mirror,
                                        tx,
                                        AgentDomainEvent::StatusChanged {
                                            asid: asid.clone(),
                                            status: AgentSessionStatus::Unknown,
                                            error: None,
                                            seq,
                                        },
                                    );
                                }
                                Self::emit(
                                    mirror,
                                    tx,
                                    AgentDomainEvent::Resync {
                                        asid,
                                        reason: error.to_string(),
                                    },
                                );
                                return false;
                            }
                        }
                        let request = permission.request.clone();
                        state.permissions.insert(request.id.clone(), permission);
                        let seq = mirror.add_permission(request.clone()).await;
                        Self::emit(
                            mirror,
                            tx,
                            AgentDomainEvent::PermissionPending {
                                asid: request.asid.clone(),
                                request,
                                seq,
                            },
                        );
                    }
                    Err(error) => {
                        // The agent reads the RPC error as a denial and the
                        // turn goes on without the tool; the turn's end says why.
                        let tool = params["toolCall"]["name"]
                            .as_str()
                            .or_else(|| params["toolCall"]["kind"].as_str())
                            .unwrap_or("tool");
                        tracing::warn!(
                            session = %state.info.asid.0,
                            agent = P::KIND,
                            tool,
                            %error,
                            "ACP permission request could not be read; refused"
                        );
                        state.refused_permission = Some(AgentErrorInfo {
                            name: "AcpPermissionUnreadable".into(),
                            message: format!(
                                "{} asked to run `{tool}` in a form the Gateway could not read ({error}); the request was refused",
                                P::LABEL
                            ),
                            status: None,
                            retry_after_ms: None,
                        });
                        let _ = session
                            .client
                            .respond_error(id, -32602, "Invalid permission request")
                            .await;
                    }
                }
            }
            AcpEvent::Request { id, method, params }
                if P::FORM_ELICITATION && method == "elicitation/create" =>
            {
                let mut state = session.state.lock().await;
                let asid = state.info.asid.clone();
                match super::elicitation::form(&id, &asid.0, &params) {
                    Some(elicitation) => {
                        let request = elicitation.form.clone();
                        state.forms.insert(request.id.clone(), elicitation);
                        let seq = mirror.add_form(request.clone()).await;
                        Self::emit(
                            mirror,
                            tx,
                            AgentDomainEvent::FormPending { asid, request, seq },
                        );
                    }
                    None => {
                        // Not a form the App can show whole: say no answer
                        // was given instead of answering part of it.
                        tracing::info!(session = %asid.0, "ACP elicitation cannot be shown; cancelled");
                        let _ = session.client.respond(id, json!({"action":"cancel"})).await;
                    }
                }
            }
            AcpEvent::Request { id, method, params } if method == "cursor/update_todos" => {
                Self::cursor_todos(session, mirror, tx, Some(id), params).await;
            }
            AcpEvent::Notification { method, params } if method == "cursor/update_todos" => {
                Self::cursor_todos(session, mirror, tx, None, params).await;
            }
            AcpEvent::Request { id, .. } => {
                let _ = session
                    .client
                    .respond_error(id, -32601, "Method not supported by Muqun Gateway")
                    .await;
            }
            AcpEvent::Disconnected { reason } => {
                session.connected.store(false, Ordering::Release);
                Self::status(
                    session,
                    mirror,
                    tx,
                    AgentSessionStatus::Unknown,
                    Some(AgentErrorInfo {
                        name: "AcpDisconnected".into(),
                        message: format!("{reason}; prompt delivery will not be retried"),
                        status: None,
                        retry_after_ms: None,
                    }),
                )
                .await;
                Self::clear_permissions(session, mirror, tx).await;
                return false;
            }
            _ => {}
        }
        session.connected.load(Ordering::Acquire)
    }

    async fn clear_permissions(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
    ) {
        let mut state = session.state.lock().await;
        state.projection.end_turn();
        let asid = state.info.asid.clone();
        for (request_id, _) in state.permissions.drain() {
            let seq = mirror.resolve_permission(&asid, &request_id).await;
            Self::emit(
                mirror,
                tx,
                AgentDomainEvent::PermissionResolved {
                    asid: asid.clone(),
                    request_id,
                    seq,
                },
            );
        }
        for (form_id, _) in state.forms.drain() {
            let seq = mirror
                .resolve_form_with_reason(&asid, &form_id, Some(FormResolutionReason::Expired))
                .await;
            Self::emit(
                mirror,
                tx,
                AgentDomainEvent::FormResolved {
                    asid: asid.clone(),
                    form_id,
                    reason: Some(FormResolutionReason::Expired),
                    seq,
                },
            );
        }
    }

    async fn finish_usage(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        response: Option<&Value>,
    ) {
        if session.state.lock().await.ignore_turn_usage {
            return;
        }
        let _read = session.usage_read.lock().await;
        let recorded = Self::transcript_tokens(session).await;
        let total = {
            let mut state = session.state.lock().await;
            let native_provider = state
                .info
                .model
                .as_ref()
                .map(|model| model.provider_id.as_str())
                .unwrap_or(P::KIND);
            let turn = response
                .and_then(|response| mapper::turn_usage(response, P::KIND, native_provider));
            let total = state.usage.finish(turn);
            recorded.or(total)
        };
        Self::publish_tokens(session, mirror, tx, total).await;
    }

    /// Read the native store's token total again in the background and
    /// publish it if it changed. One read runs at a time per session; asks
    /// made while one waits fold into it, and one made during a read gets
    /// one more read after it, so the total ends current without piling up.
    fn refresh_tokens(
        session: &Arc<Session>,
        mirror: &Arc<MemoryMirror>,
        tx: &broadcast::Sender<AgentDomainEvent>,
    ) {
        if session.usage_refresh.swap(true, Ordering::AcqRel) {
            return;
        }
        let (session, mirror, tx) = (session.clone(), mirror.clone(), tx.clone());
        tokio::spawn(async move {
            let _read = session.usage_read.lock().await;
            session.usage_refresh.store(false, Ordering::Release);
            if let Some(tokens) = Self::transcript_tokens(&session).await {
                if session.connected.load(Ordering::Acquire) {
                    Self::publish_tokens(&session, &mirror, &tx, Some(tokens)).await;
                }
            }
        });
    }

    /// The native store's token total for this session, when it keeps one.
    async fn transcript_tokens(session: &Session) -> Option<TokensUsage> {
        let (directory, id) = {
            let state = session.state.lock().await;
            (state.info.directory.clone()?, state.acp_id().to_owned())
        };
        P::transcript_usage(&directory, &id).await.ok().flatten()
    }

    async fn publish_tokens(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        total: Option<TokensUsage>,
    ) {
        let mut state = session.state.lock().await;
        if state.info.tokens != total {
            state.info.tokens = total;
            let info = state.info.clone();
            let seq = mirror.update_session(info.clone()).await;
            Self::emit(
                mirror,
                tx,
                AgentDomainEvent::SessionUpdated {
                    asid: info.asid.clone(),
                    info: Box::new(info),
                    seq,
                },
            );
        }
    }

    async fn submit_prompt(
        &self,
        id: &str,
        text: &str,
        attachments: &[String],
        delivery: Option<&str>,
        native_command: bool,
    ) -> Result<(), AgentError> {
        // A prompt with no stated delivery is the agent's own mid-turn input,
        // the same as "steer": steered into the running turn where the agent
        // does that, else the next prompt the turn's end sends.
        let queued = match delivery {
            None | Some("auto" | "steer") => {
                let session = self.retained(id);
                if let Some(session) = &session {
                    // Idle retirement holds `busy` while it inspects the
                    // session; that is not a turn. Wait for its decision, as
                    // `activate` does: a retired generation queues nothing.
                    drop(session.retirement.lock().await);
                }
                let running = session.filter(|session| {
                    session.connected.load(Ordering::Acquire)
                        && session.busy.load(Ordering::Acquire)
                });
                match running {
                    Some(session) if P::STEERING && !native_command => {
                        let prepared = operations::prompt_parts(
                            text,
                            attachments,
                            session.prompt_capabilities,
                        )
                        .await?;
                        if self.steer_queued(&session, id).await?
                            && self.steer(&session, id, &prepared).await?
                        {
                            return Ok(());
                        }
                        // The turn ended meanwhile: an ordinary prompt.
                        None
                    }
                    // A native command, or an agent without steering: it goes
                    // first when the turn ends (`enqueue` sends it now when
                    // no turn runs).
                    Some(_) => Some(Delivery::Steer),
                    None => None,
                }
            }
            Some(mode) => Some(Delivery::parse(mode).ok_or_else(|| {
                AgentError::InvalidRequest("delivery must be steer or queue".into())
            })?),
        };
        // Prompts left queued by a turn that did not end normally (stopped,
        // failed, or across a Gateway restart) still go first: a new one waits behind them.
        let queued = queued.or_else(|| self.has_queued(id).then_some(Delivery::Queue));
        if let Some(delivery) = queued {
            if self
                .enqueue(id, text, attachments, native_command, delivery)
                .await?
            {
                return Ok(());
            }
            // Nothing runs: it starts now, as an idle OpenCode session
            // delivers a queued prompt at once.
        }
        let session = self.activate(id, false, true).await?;
        let mut admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        let prompt = Self::prepare(&session, text, attachments, native_command).await?;
        Self::start_turn(
            &session,
            &self.mirror,
            &self.tx,
            &self.binary,
            &self.inspection,
            &self.stop,
            &prompt,
        )
        .await?;
        admission.handed_off = true;
        Ok(())
    }

    async fn prepare(
        session: &Session,
        text: &str,
        attachments: &[String],
        native_command: bool,
    ) -> Result<QueuedPrompt, AgentError> {
        Ok(QueuedPrompt {
            prepared: operations::prompt_parts(text, attachments, session.prompt_capabilities)
                .await?,
            attachments: !attachments.is_empty(),
            // Direct prompt delivery can carry the same native slash command
            // as run_command; catalogs may be stale or omit extension commands.
            command: native_command || text.trim_start().starts_with('/'),
        })
    }

    /// Queue a prompt behind the running turn (or behind prompts restored
    /// from disk). `Ok(false)`: no turn runs and nothing was queued.
    async fn enqueue(
        &self,
        id: &str,
        text: &str,
        attachments: &[String],
        native_command: bool,
        delivery: Delivery,
    ) -> Result<bool, AgentError> {
        let session = match self.retained(id) {
            Some(session) => session,
            None if self.has_queued(id) => self.ensure_loaded(id).await?,
            None => return Ok(false),
        };
        let prompt = Self::prepare(&session, text, attachments, native_command).await?;
        let gate = session.turn_gate.lock().await;
        let running = session.in_turn().await;
        if !running && session.queue().next(id).is_none() {
            return Ok(false);
        }
        session.queue().push(
            id,
            Queued {
                id: format!("inbox_{}", uuid::Uuid::new_v4().simple()),
                created_ms: mapper::now_ms(),
                delivery,
                text: text.to_owned(),
                files: prompt.prepared.files.clone(),
                input: prompt,
            },
        )?;
        Self::publish_inbox(&session, &self.mirror, &self.tx).await;
        drop(gate);
        // The prompt is queued either way; a turn that started meanwhile
        // drains it when it ends.
        if !running {
            if let Err(error) = self.send_queue_head(id).await {
                tracing::warn!(session = id, %error, "Queued ACP prompts not started");
            }
        }
        Ok(true)
    }

    /// Start the oldest queued prompt when no turn will: the queue only
    /// drains itself when a turn ends normally.
    async fn send_queue_head(&self, id: &str) -> Result<(), AgentError> {
        let session = self.activate(id, false, true).await?;
        let mut admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        let Some(item) = session.queue().next(id).cloned() else {
            return Ok(());
        };
        let result = Self::start_turn(
            &session,
            &self.mirror,
            &self.tx,
            &self.binary,
            &self.inspection,
            &self.stop,
            &item.input,
        )
        .await;
        admission.handed_off = result.is_ok();
        Self::settle_queued(&session, &self.mirror, &self.tx, &item.id, &result).await;
        result
    }

    async fn publish_inbox_for(
        inbox: &StdMutex<Inbox<QueuedPrompt>>,
        store: Option<&Arc<crate::platform::store::sqlite::SqliteStore>>,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        asid: AgentSessionId,
    ) {
        let (items, serialized) = {
            let queue = inbox.lock().unwrap_or_else(|p| p.into_inner());
            (queue.items(&asid.0), queue.serialized_thread(&asid.0))
        };
        if let Some(db) = store {
            crate::agents::adapters::inbox::save_serialized_inbox(db, P::KIND, &asid.0, serialized)
                .await;
        }
        let (seq, items) = mirror.set_inbox(&asid, items).await;
        Self::emit(
            mirror,
            tx,
            AgentDomainEvent::InboxChanged { asid, items, seq },
        );
    }

    async fn publish_inbox(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
    ) {
        let asid = session.state.lock().await.info.asid.clone();
        Self::publish_inbox_for(&session.inbox, session.store.as_ref(), mirror, tx, asid).await;
    }

    /// A queued prompt left the queue: published, and when its delivery
    /// failed it may still have reached the agent, so readers refetch.
    async fn settle_queued(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        item: &str,
        result: &Result<(), AgentError>,
    ) {
        let asid = session.state.lock().await.info.asid.clone();
        session.queue().remove(&asid.0, item);
        Self::publish_inbox(session, mirror, tx).await;
        if let Err(error) = result {
            tracing::warn!(
                session = %asid.0,
                %error,
                "A queued ACP prompt may have been delivered; removed and not resent"
            );
            Self::emit(
                mirror,
                tx,
                AgentDomainEvent::Resync {
                    asid,
                    reason: "acp_queued_delivery_outcome_unknown".into(),
                },
            );
        }
    }

    /// Start a turn with `prompt`. The caller holds `session.busy`; `Ok`
    /// hands it to the turn's completion.
    async fn start_turn(
        session: &Session,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        binary: &str,
        inspection: &Mutex<()>,
        stop: &CancellationToken,
        prompt: &QueuedPrompt,
    ) -> Result<(), AgentError> {
        let prepared = &prompt.prepared;
        let (acp_id, initial_empty, directory) = {
            let state = session.state.lock().await;
            (
                state.acp_id().to_owned(),
                state.owned_mutations && state.projection.is_empty(),
                state.info.directory.clone().unwrap_or_default(),
            )
        };
        let checkpoint = if P::IDLE_RETIREMENT && !prompt.attachments {
            if initial_empty {
                Some(NativeSnapshot::empty(&acp_id).checkpoint())
            } else {
                let _inspection = inspection.lock().await;
                P::recovery_snapshot(binary, &directory, &acp_id, stop)
                    .await
                    .ok()
                    .filter(|snapshot| snapshot.session_id == acp_id)
                    .map(|snapshot| snapshot.checkpoint())
            }
        } else {
            None
        };
        // Admission and the local user row share the state lock: a fast
        // native response cannot appear ahead of its submitted user text.
        // Busy is published only after a request was actually flushed.
        let mut state = session.state.lock().await;
        state.recovery = None;
        state.hidden_command = false;
        state.ignore_turn_usage = !prompt.attachments
            && P::NON_INFERENCE_COMMANDS.iter().any(|command| {
                prepared.transcript == format!("/{command}")
                    && state
                        .catalog
                        .commands
                        .iter()
                        .any(|offered| offered.name == *command)
            });
        state.prompt_checkpoint = checkpoint;
        state.prompt_user_digest = Some(recovery::text_digest(&prepared.transcript));
        state.turn_had_output = false;
        state.refused_permission = None;
        state.last_activity = tokio::time::Instant::now();
        if P::IDLE_RETIREMENT && !state.prompted {
            // MCP servers may still be starting when the session opens.
            state.prompted = true;
            let now = session
                .client
                .process_id()
                .and_then(crate::agents::adapters::codex::process_tree::descendants);
            state.process_baseline = state.process_baseline.take().zip(now).map(|(a, b)| &a | &b);
        }
        if prompt.command {
            session.client.protect_unverified_live_work();
        }
        let request = session
            .client
            .start_request(
                "session/prompt",
                json!({ "sessionId": acp_id, "prompt": prepared.content }),
            )
            .await;
        match request {
            Ok(request) => {
                state.info.status = AgentSessionStatus::Busy;
                state.info.error = None;
                state.info.updated_ms = mapper::now_ms();
                if let Some(seq) = mirror
                    .update_status(&state.info.asid, AgentSessionStatus::Busy, None)
                    .await
                {
                    Self::emit(
                        mirror,
                        tx,
                        AgentDomainEvent::StatusChanged {
                            asid: state.info.asid.clone(),
                            status: AgentSessionStatus::Busy,
                            error: None,
                            seq,
                        },
                    );
                }
                let attachments = attachment_paths(&prepared.files);
                let row = state
                    .projection
                    .submitted(&prepared.transcript, attachments);
                let event = mirror
                    .record_timeline_upsert(&state.info.asid, vec![row])
                    .await;
                Self::emit(mirror, tx, event);
                drop(state);
                let sender = session.completions.clone();
                tokio::spawn(async move {
                    let _ = sender.send(request.wait_for_turn().await);
                });
                Ok(())
            }
            Err(error) => {
                drop(state);
                // A partial stdio write can be ambiguous. Preserve the uncertainty;
                // no automatic retry, queue fallback or second delivery is allowed.
                session.connected.store(false, Ordering::Release);
                Self::status(session, mirror, tx, AgentSessionStatus::Unknown, None).await;
                Err(AgentError::Network(format!(
                    "{error}; prompt delivery may have occurred; do not retry automatically"
                )))
            }
        }
    }

    /// Before a prompt is steered into the running turn, steer in the prompts
    /// queued ahead of it, oldest first: once the agent takes input, an older
    /// prompt must not be overtaken and left for the turn's end. Claude Code
    /// keeps a turn open while its background subagents run, so that end can
    /// be hours after the answer. `Ok(false)`: the turn ended meanwhile, and
    /// what is left waits in the queue.
    async fn steer_queued(&self, session: &Session, id: &str) -> Result<bool, AgentError> {
        let _gate = session.turn_gate.lock().await;
        loop {
            let Some(item) = session.queue().next(id).cloned() else {
                return Ok(true);
            };
            // A native command is never steered; it waits for the turn's end.
            if item.input.command {
                return Ok(true);
            }
            let result = self.steer(session, id, &item.input.prepared).await;
            if matches!(result, Ok(false)) {
                return Ok(false);
            }
            let result = result.map(drop);
            Self::settle_queued(session, &self.mirror, &self.tx, &item.id, &result).await;
            result?;
        }
    }

    /// Steer `text` into the turn `session` is running. `Ok(false)` when
    /// the agent answers that no turn runs: nothing was delivered.
    async fn steer(
        &self,
        session: &Session,
        _id: &str,
        prepared: &operations::PreparedPrompt,
    ) -> Result<bool, AgentError> {
        let acp_id = session.state.lock().await.acp_id().to_owned();
        let outcome = session
            .client
            .request_with_timeout(
                "_session/steering",
                json!({
                    "sessionId": acp_id,
                    "prompt": prepared.content,
                    "_meta": { "steering": { "idleBehavior": "promptRequired" } },
                }),
                RPC_TIMEOUT,
            )
            .await
            .map_err(|error| {
                AgentError::RequestFailed(format!(
                    "{error}; the steered prompt may have been delivered; do not retry automatically"
                ))
            })?;
        match outcome["outcome"].as_str() {
            Some("injected") => {
                let mut state = session.state.lock().await;
                state.hidden_command = false;
                state.last_activity = tokio::time::Instant::now();
                let attachments = attachment_paths(&prepared.files);
                let row = state.projection.steered(&prepared.transcript, attachments);
                let event = self
                    .mirror
                    .record_timeline_upsert(&state.info.asid, vec![row])
                    .await;
                Self::emit(&self.mirror, &self.tx, event);
                Ok(true)
            }
            Some("promptRequired") => Ok(false),
            _ => Err(protocol(
                "ACP steering answered an unknown outcome; do not retry automatically",
            )),
        }
    }

    /// Rename through the agent's own command, a prompt that runs no model
    /// turn; its echo and output leave no rows.
    async fn rename(&self, id: &str, command: &str, title: &str) -> Result<(), AgentError> {
        let session = self.activate(id, false, true).await?;
        let _admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        let acp_id = {
            let mut state = session.state.lock().await;
            state.hidden_command = true;
            state.acp_id().to_owned()
        };
        let result = session
            .client
            .request_with_timeout(
                "session/prompt",
                json!({ "sessionId": acp_id, "prompt": [{ "type": "text", "text": format!("{command} {title}") }] }),
                RPC_TIMEOUT,
            )
            .await;
        // Its output may still be on the way; the flag drops with the next
        // prompt (`submit_prompt`, `steer`).
        let mut state = session.state.lock().await;
        result.map_err(|error| {
            AgentError::RequestFailed(format!("{error}; the session may have been renamed"))
        })?;
        state.info.title = title.to_owned();
        state.info.updated_ms = mapper::now_ms();
        let info = state.info.clone();
        drop(state);
        self.invalidate_session_lists().await;
        let seq = self.mirror.update_session(info.clone()).await;
        Self::emit(
            &self.mirror,
            &self.tx,
            AgentDomainEvent::SessionUpdated {
                asid: info.asid.clone(),
                info: Box::new(info),
                seq,
            },
        );
        Ok(())
    }

    /// Start the live, idle session `id` again with its current
    /// instructions (`session/resume` with a changed `systemPrompt` makes the
    /// agent rebuild it), then restore its model, effort and mode. A session
    /// that is not live takes them at its next start.
    async fn restart_with_instructions(&self, id: &str) -> Result<(), AgentError> {
        let Some(session) = self.retained(id) else {
            return Ok(());
        };
        if !session.connected.load(Ordering::Acquire) {
            return Ok(());
        }
        let _mutation = self.mutations.lock().await;
        if session
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AgentError::NotAvailable(
                "the session is busy; its instructions apply at its next start".into(),
            ));
        }
        let admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        let (directory, model, mode, acp_id) = {
            let state = session.state.lock().await;
            (
                state.info.directory.clone().unwrap_or_default(),
                state.info.model.clone(),
                state.info.mode.clone(),
                state.acp_id().to_owned(),
            )
        };
        let mut params = json!({ "sessionId": acp_id, "cwd": directory });
        Self::add_mcp_servers(&mut params, self.start_servers(Some(id)).await);
        if let Some(prompt) = self.system_prompt(Some(id)) {
            params["systemPrompt"] = prompt;
        }
        let value = session
            .client
            .request_with_timeout("session/resume", params, RPC_TIMEOUT)
            .await
            .map_err(AgentError::RequestFailed)?;
        if value["configOptions"].is_array() {
            let update = json!({"sessionUpdate":"config_option_update","configOptions":value["configOptions"]});
            Self::reduce(&mut *session.state.lock().await, &update)?;
        }
        drop(admission);
        let now = session.state.lock().await.info.clone();
        if let Some(model) = model.filter(|model| now.model.as_ref() != Some(model)) {
            self.select_model(&session, &model).await?;
        }
        if let Some(mode) = mode.filter(|mode| P::SESSION_MODES && now.mode.as_ref() != Some(mode))
        {
            self.select_mode(&session, &mode).await?;
        }
        Ok(())
    }

    /// Delete through the session's own process, then stop it.
    async fn delete_live(&self, id: &str, session: &Session) -> Result<(), AgentError> {
        if !session.connected.load(Ordering::Acquire) {
            return Err(AgentError::NotAvailable(
                "The conversation's process is ending; try deleting again".into(),
            ));
        }
        if !session.state.lock().await.owned_mutations && !P::DELETE_LISTED {
            return Err(AgentError::Unsupported(format!(
                "{} deletes only conversations started from Muqun on this computer",
                P::LABEL
            )));
        }
        if !operations::supports_operation(&session.native_capabilities, "delete") {
            return Err(AgentError::Unsupported(format!(
                "This {} version does not offer deleting conversations",
                P::LABEL
            )));
        }
        if session
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AgentError::NotAvailable(
                "The conversation is working; stop it before deleting".into(),
            ));
        }
        let _admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        let params = operations::delete_params(id)?;
        // Qoder resolves deletion through this connection's bound workspace.
        // An unbound temporary client may acknowledge without deleting it.
        let result = session
            .client
            .request_with_timeout("session/delete", params, RPC_TIMEOUT)
            .await;
        self.invalidate_session_lists().await;
        let value = result.map_err(AgentError::RequestFailed)?;
        if !value.is_object() {
            return Err(protocol(
                "native deletion outcome is unknown; do not retry automatically",
            ));
        }
        session.connected.store(false, Ordering::Release);
        session.client.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), session.finished.cancelled())
            .await
            .map_err(|_| {
                AgentError::NotAvailable("deleted session connection has not stopped".into())
            })?;
        Ok(())
    }

    /// Delete a listed session that is not loaded (`P::DELETE_LISTED`)
    /// through a short-lived child; nothing is resumed.
    async fn delete_saved(&self, id: &str) -> Result<(), AgentError> {
        let dormant = self.dormant.lock().unwrap().get(id).cloned();
        let info = match &dormant {
            Some(entry) => self.dormant_info(id, entry).await?,
            None => self.native_session_info(id).await?,
        };
        let directory = info
            .directory
            .filter(|cwd| std::path::Path::new(cwd).is_dir())
            .unwrap_or_else(|| self.default_directory.clone());
        let (client, _events, capabilities) = self.initialized(&directory).await?;
        if !operations::supports_operation(&capabilities, "delete") {
            client.shutdown().await;
            return Err(AgentError::Unsupported(format!(
                "This {} version does not offer deleting conversations",
                P::LABEL
            )));
        }
        let result = client
            .request_with_timeout(
                "session/delete",
                operations::delete_params(id)?,
                RPC_TIMEOUT,
            )
            .await;
        self.invalidate_session_lists().await;
        client.shutdown().await;
        if !result.map_err(AgentError::RequestFailed)?.is_object() {
            return Err(protocol(
                "native deletion outcome is unknown; do not retry automatically",
            ));
        }
        Ok(())
    }

    fn snapshot_matches_projection(snapshot: &NativeSnapshot, projection: &Projection) -> bool {
        if projection.is_empty() {
            return snapshot.is_empty();
        }
        snapshot.last_user.as_deref() == projection.latest_text(TimelineRole::User)
            && snapshot.last_assistant.as_deref().is_some_and(|text| {
                !text.is_empty() && Some(text) == projection.latest_text(TimelineRole::Assistant)
            })
    }

    async fn retire_idle(
        session: &Session,
        context: &ListenerContext,
        events: &mut broadcast::Receiver<AcpEvent>,
        mirror: &MemoryMirror,
        tx: &broadcast::Sender<AgentDomainEvent>,
        stop: &CancellationToken,
    ) -> Option<DormantKind> {
        let Ok(_retirement) = session.retirement.try_lock() else {
            return None;
        };
        if !P::IDLE_RETIREMENT
            || !session.connected.load(Ordering::Acquire)
            || session
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return None;
        }
        let _admission = Admission {
            busy: &session.busy,
            handed_off: false,
        };
        // A child started as an account the login no longer names is let go
        // as soon as it is idle, not after the warm window.
        let signed_out = session.account.is_some()
            && session
                .limits_store
                .account()
                .is_some_and(|now| Some(now) != session.account);
        let window = if signed_out {
            Duration::ZERO
        } else {
            Duration::from_secs(context.idle_timeout_secs.load(Ordering::Acquire))
        };
        let (id, acp_id, directory, evidence, baseline) = {
            let state = session.state.lock().await;
            let warm = Warm {
                in_turn: state.info.status != AgentSessionStatus::Idle,
                answer_pending: !state.permissions.is_empty() || !state.forms.is_empty(),
                background_work: state.background_work,
                idle_for: state.last_activity.elapsed(),
            };
            if warm.keeps(window) || !parked_metadata_fits(&state.info) {
                return None;
            }
            (
                state.info.asid.0.clone(),
                state.acp_id().to_owned(),
                state.info.directory.clone()?,
                state.recovery.clone(),
                state.process_baseline.clone(),
            )
        };
        // Taken before the signals are read: work that arrives after is not
        // covered by them.
        let mark = session.client.live_work_mark();
        let process = session.client.process_id()?;
        let signals = {
            let (directory, id) = (directory.clone(), acp_id.clone());
            tokio::task::spawn_blocking(move || IdleSignals {
                registry: P::registry_work(&directory, &id, process),
                processes: super::idle::process_work(
                    crate::agents::adapters::codex::process_tree::descendants(process).as_ref(),
                    baseline.as_ref(),
                ),
                store: P::STORE_ACTIVITY.then(|| {
                    super::idle::store_work(
                        P::transcript_modified(&directory, &id),
                        std::time::SystemTime::now(),
                        window,
                    )
                }),
            })
            .await
            .ok()?
        };
        match super::idle::idle_verdict(&signals) {
            IdleVerdict::Retire => {}
            IdleVerdict::Wait => return None,
            IdleVerdict::Rearm => {
                session.state.lock().await.last_activity = tokio::time::Instant::now();
                return None;
            }
        }
        // At most one potentially large native history inspection per provider.
        let Ok(_inspection) = context.inspection.try_lock() else {
            return None;
        };
        let snapshot = P::recovery_snapshot(&context.binary, &directory, &id, stop)
            .await
            .ok();
        // The store holds the turn the Gateway saw, else at least the last
        // exchange it shows (as a load proves it): a steered or interrupted
        // turn leaves no turn evidence but may still be saved whole.
        let verified = match &snapshot {
            Some(snapshot) => {
                let proven = match &evidence {
                    Some(RecoveryEvidence::Loaded(expected)) => {
                        snapshot.session_id == id && snapshot.checkpoint() == *expected
                    }
                    Some(RecoveryEvidence::Turn { before, expected }) => {
                        snapshot.proves_turn(&id, before, expected)
                    }
                    None => false,
                };
                proven
                    || (snapshot.session_id == id
                        && Self::snapshot_matches_projection(
                            snapshot,
                            &session.state.lock().await.projection,
                        ))
            }
            None => false,
        };
        let Some(snapshot) = snapshot.filter(|_| verified) else {
            // Read a possibly large store again after another idle period,
            // not every sweep.
            session.state.lock().await.last_activity = tokio::time::Instant::now();
            return None;
        };
        let confirmed = snapshot.checkpoint();
        drop(snapshot);
        // Tools ran in this generation: the signals above say nothing they
        // started still runs, unless more work arrived since. Without the
        // store signal they cannot say that.
        if session.client.has_unverified_live_work()
            && !(P::STORE_ACTIVITY && session.client.settle_live_work(mark))
        {
            return None;
        }
        let retirement = session.client.retire(RETIREMENT_TIMEOUT);
        tokio::pin!(retirement);
        let mut result = loop {
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Ok(event) => if !Self::event(session, mirror, tx, event).await {
                        break Err("ACP stream ended during retirement".to_owned());
                    },
                    Err(_) => break Err("ACP retirement stream was interrupted".to_owned()),
                },
                result = &mut retirement => break result,
            }
        };
        if result == Ok(AcpRetirement::NotIdle) {
            return None;
        }
        while let Ok(event) = events.try_recv() {
            if !Self::event(session, mirror, tx, event).await {
                result = Err("ACP retirement stream was interrupted".into());
                break;
            }
        }
        if result.is_ok() {
            result = match P::recovery_snapshot(&context.binary, &directory, &id, stop).await {
                Ok(after) if after.session_id == id && after.checkpoint() == confirmed => {
                    let state = session.state.lock().await;
                    if Self::snapshot_matches_projection(&after, &state.projection)
                        && parked_metadata_fits(&state.info)
                    {
                        Ok(AcpRetirement::Retired)
                    } else {
                        Err("Live history changed during native retirement".into())
                    }
                }
                _ => Err("Native recovery changed during retirement".into()),
            };
        }
        session.connected.store(false, Ordering::Release);
        if result.is_err() {
            Self::status(session, mirror, tx, AgentSessionStatus::Unknown, Some(AgentErrorInfo {
                name: "AcpRetirementUnconfirmed".into(), message: "Native session recovery was not confirmed; explicitly open the conversation before sending; no prompt was retried".into(),
                status: None, retry_after_ms: None,
            })).await;
            return Some(DormantKind::Unexpected);
        }
        let mut state = session.state.lock().await;
        state.info.runtime = Some(parked_runtime());
        let info = state.info.clone();
        let seq = mirror.update_session(info.clone()).await;
        Self::emit(
            mirror,
            tx,
            AgentDomainEvent::SessionUpdated {
                asid: info.asid.clone(),
                info: Box::new(info),
                seq,
            },
        );
        Some(DormantKind::Parked)
    }

    fn listen(
        session: Arc<Session>,
        context: ListenerContext,
        mut events: broadcast::Receiver<AcpEvent>,
        mut completed: mpsc::UnboundedReceiver<Result<Value, String>>,
        mirror: Arc<MemoryMirror>,
        tx: broadcast::Sender<AgentDomainEvent>,
        stop: CancellationToken,
    ) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Subagents spend while the main agent reports nothing (a turn
            // held open on background work), so an open turn's total is
            // also read on a timer.
            let mut usage_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + USAGE_REFRESH,
                USAGE_REFRESH,
            );
            usage_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut dormant_kind = DormantKind::Unexpected;
            let mut ended = "idle ACP session released its process";
            loop {
                tokio::select! {
                    biased;
                    // The Gateway stopping, a deletion or a terminal taking over
                    // ends the process on purpose: nothing was lost, and the
                    // session loads again like a parked one.
                    _ = stop.cancelled() => {
                        (dormant_kind, ended) = (DormantKind::Parked, "ACP session process stopped by the Gateway");
                        break;
                    }
                    event = events.recv() => match event {
                        Ok(AcpEvent::Disconnected { reason }) if reason == super::client::LOCAL_SHUTDOWN => {
                            (dormant_kind, ended) = (DormantKind::Parked, "ACP session process stopped by the Gateway");
                            break;
                        }
                        Ok(event) => {
                            let usage = P::TRANSCRIPT_USAGE && matches!(&event, AcpEvent::Notification { method, params }
                                if method == "session/update" && params["update"]["sessionUpdate"] == "usage_update");
                            if !Self::event(&session, &mirror, &tx, event).await { break; }
                            if usage { Self::refresh_tokens(&session, &mirror, &tx); }
                        }
                        Err(_) => { Self::status(&session, &mirror, &tx, AgentSessionStatus::Unknown, None).await; break; }
                    },
                    Some(result) = completed.recv() => {
                        // The RPC reader queued all updates before resolving this reply.
                        while let Ok(event) = events.try_recv() { if !Self::event(&session, &mirror, &tx, event).await { break; } }
                        if !session.connected.load(Ordering::Acquire) { break; }
                        Self::finish_usage(&session, &mirror, &tx, result.as_ref().ok()).await;
                        if let Some(db) = &session.store {
                            let asid = session.state.lock().await.info.asid.0.clone();
                            session_models::touch(db, P::KIND, &asid).await;
                        }
                        let normal_end = result.as_ref().is_ok_and(|value| value["stopReason"].as_str() == Some("end_turn"));
                        if normal_end {
                            P::observe_turn_end(&session.limits_store);
                        }
                        let refused_permission = session.state.lock().await.refused_permission.take();
                        let (status, error) = match result {
                            Ok(value) => match value["stopReason"].as_str() {
                                Some("cancelled") => (AgentSessionStatus::Interrupted, None),
                                // A tool the Gateway refused unseen is not a quiet turn.
                                Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal") => match refused_permission {
                                    Some(error) => (AgentSessionStatus::Failed, Some(error)),
                                    None => (AgentSessionStatus::Idle, None),
                                },
                                _ => (AgentSessionStatus::Unknown, Some(AgentErrorInfo { name: "AcpUnknownStop".into(), message: "ACP returned no recognized stop reason".into(), status: None, retry_after_ms: None })),
                            },
                            Err(error) => (AgentSessionStatus::Failed, Some(AgentErrorInfo { name: "AcpPromptFailed".into(), message: format!("{error}; delivery was not retried"), status: None, retry_after_ms: None })),
                        };
                        Self::clear_permissions(&session, &mirror, &tx).await;
                        // Held from the turn's end until what waits behind it
                        // is handed over: a prompt is queued before, or sent after.
                        let gate = session.turn_gate.clone().lock_owned().await;
                        Self::status(&session, &mirror, &tx, status, error).await;
                        {
                            let mut state = session.state.lock().await;
                            state.last_activity = tokio::time::Instant::now();
                            state.recovery = if normal_end && state.turn_had_output {
                                match (state.prompt_checkpoint.take(), state.prompt_user_digest.take(), state.projection.latest_text(TimelineRole::Assistant)) {
                                    (Some(before), Some(user_digest), Some(assistant)) if !assistant.is_empty() => Some(RecoveryEvidence::Turn { before, expected: TurnEvidence { user_digest, assistant_digest: recovery::text_digest(assistant) } }),
                                    _ => None,
                                }
                            } else { None };
                        }
                        // Only a turn that ended normally on a healthy catalog sends what waits behind it.
                        let poisoned = session.catalog_poisoned.load(Ordering::Acquire);
                        let (id, can_recycle_poisoned) = {
                            let state = session.state.lock().await;
                            (
                                state.info.asid.0.clone(),
                                poisoned
                                    && !state.background_work
                                    && state.permissions.is_empty()
                                    && state.forms.is_empty(),
                            )
                        };
                        let next = (status == AgentSessionStatus::Idle && !poisoned)
                            .then(|| session.queue().next(&id).cloned())
                            .flatten();
                        let Some(item) = next else {
                            session.busy.store(false, Ordering::Release);
                            if can_recycle_poisoned && session.queue().next(&id).is_none() {
                                (dormant_kind, ended) = (
                                    DormantKind::Parked,
                                    "ACP session process recycled after upstream model catalog refresh lost active model key",
                                );
                                break;
                            }
                            continue;
                        };
                        // `busy` stays held: the next turn takes it over.
                        let (session, mirror, tx, binary, inspection, stop) = (session.clone(), mirror.clone(), tx.clone(), context.binary.clone(), context.inspection.clone(), stop.clone());
                        tokio::spawn(async move {
                            let _gate = gate;
                            let result = Self::start_turn(&session, &mirror, &tx, &binary, &inspection, &stop, &item.input).await;
                            if result.is_err() {
                                session.busy.store(false, Ordering::Release);
                            }
                            Self::settle_queued(&session, &mirror, &tx, &item.id, &result).await;
                        });
                    }
                    _ = usage_tick.tick(), if P::TRANSCRIPT_USAGE => {
                        if session.in_turn().await { Self::refresh_tokens(&session, &mirror, &tx); }
                    }
                    _ = tick.tick(), if P::IDLE_RETIREMENT => {
                        if let Some(kind) = Self::retire_idle(&session, &context, &mut events, &mirror, &tx, &stop).await {
                            dormant_kind = kind; break;
                        }
                    }
                }
            }
            session.connected.store(false, Ordering::Release);
            Self::clear_permissions(&session, &mirror, &tx).await;
            if matches!(dormant_kind, DormantKind::Unexpected) {
                // Only an unexpected child exit drops queued prompts; intentional
                // Gateway stops and idle/relaunch parking preserve the inbox.
                let _gate = session.turn_gate.lock().await;
                let id = session.state.lock().await.info.asid.0.clone();
                if session.queue().clear(&id) {
                    Self::publish_inbox(&session, &mirror, &tx).await;
                }
            }
            session.client.shutdown().await;
            let mut state = session.state.lock().await;
            let id = state.info.asid.0.clone();
            let runtime = match dormant_kind {
                DormantKind::Parked => parked_runtime(),
                DormantKind::Unexpected => SessionRuntime {
                    transcript: Some(TranscriptSource::Snapshot),
                    source: RuntimeSource::Native,
                    interaction: RuntimeInteraction::Unavailable,
                    status: Some(TerminalRuntimeStatus::Unknown),
                    terminal: None,
                    reason: Some(RuntimeReason::NotLoaded),
                },
            };
            if state.info.runtime.as_ref() != Some(&runtime) {
                state.info.runtime = Some(runtime);
                let info = state.info.clone();
                let seq = mirror.update_session(info.clone()).await;
                Self::emit(
                    &mirror,
                    &tx,
                    AgentDomainEvent::SessionUpdated {
                        asid: info.asid.clone(),
                        info: Box::new(info),
                        seq,
                    },
                );
            }
            match dormant_kind {
                DormantKind::Parked => tracing::info!(session = %id, "{ended}"),
                DormantKind::Unexpected => tracing::warn!(
                    session = %id,
                    reason = state.info.error.as_ref().map(|error| error.message.as_str()).unwrap_or("-"),
                    "ACP session process ended"
                ),
            }
            let compact = DormantSession::new(&state.info, state.owned_mutations, dormant_kind);
            drop(state);
            let mut sessions = context.sessions.lock().unwrap();
            if sessions
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &session))
            {
                let mut dormant = context.dormant.lock().unwrap();
                if dormant.len() < MAX_DORMANT_SESSIONS || dormant.contains_key(&id) {
                    dormant.insert(id.clone(), compact);
                    sessions.remove(&id);
                }
            }
            session.finished.cancel();
        });
    }
}

impl<P: AcpProvider> Drop for AcpDriver<P> {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl<P: AcpProvider> AgentPort for AcpDriver<P> {
    fn kind(&self) -> &'static str {
        P::KIND
    }
    fn supports_earlier_timeline(&self) -> bool {
        true
    }
    fn load_earlier_timeline<'a>(
        &'a self,
        id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Vec<TimelineItem>> {
        Box::pin(async move {
            if limit == 0 {
                return Err(AgentError::InvalidRequest(
                    "history page limit must be positive".into(),
                ));
            }
            // An ACP load keeps the newest window of the native replay; the
            // mirror pages those rows before this hook runs, and nothing older
            // is served from here.
            if self.readonly_empty_snapshot(id).await? {
                return Ok(Vec::new());
            }
            if self.retained(id).is_none() {
                // A terminal-held transcript is mirrored whole; nothing older.
                if self.terminal_live(id).await.is_none() {
                    self.observed_snapshot(id).await?;
                }
                return Ok(Vec::new());
            }

            Ok(Vec::new())
        })
    }
    fn probe(&self) -> AgentFuture<'_, bool> {
        Box::pin(async { Ok(self.is_connected()) })
    }
    fn account_limits(
        &self,
    ) -> AgentFuture<'_, crate::agents::domain::account_limits::AccountLimits> {
        let limits_store = self.limits_store.clone();
        let signin_failure = self.signin_failure();
        Box::pin(async move {
            P::account_limits_with_state(
                &self.binary,
                &self.default_directory,
                &limits_store,
                signin_failure,
                &self.stop,
            )
            .await
        })
    }
    fn account_limits_cache_key(&self) -> Option<u64> {
        if P::USES_LIVE_LIMITS_EPOCH {
            Some((self.limits_store.epoch() << 1) ^ u64::from(self.signin_failure().is_some()))
        } else {
            Some(0)
        }
    }
    fn attachment_mode(&self) -> AttachmentMode {
        AttachmentMode::NativeUploads
    }
    fn slash_commands_listed(&self) -> bool {
        self.commands_observed.load(Ordering::Acquire)
    }
    fn skills_listed(&self) -> bool {
        self.skills_observed.load(Ordering::Acquire)
    }
    /// A skill runs as its slash command, `/name`, without arguments (the
    /// skill route carries none). Only a skill this session's catalog lists.
    fn activate_skill<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        resume: Option<bool>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if resume == Some(false) {
                return Err(AgentError::Unsupported(
                    "ACP skill activation without a turn".into(),
                ));
            }
            // A dormant session's skills are read for its own workspace.
            let directory = self.get_session(id).await?.directory;
            let catalog = self
                .get_catalog_for_session(Some(id), directory.as_deref())
                .await?;
            if !catalog.skills.iter().any(|skill| skill.id == name) {
                return Err(AgentError::InvalidRequest(
                    "that skill is not offered by this session".into(),
                ));
            }
            self.run_command(id, name, "", None).await
        })
    }
    fn signin_failure(&self) -> Option<u64> {
        *self.signin_failure.lock().unwrap()
    }
    fn forget_signin_failure(&self) {
        *self.signin_failure.lock().unwrap() = None;
    }
    fn run_command<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        arguments: &'a str,
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.refuse_unopened_prompt(id)?;
            let session = self.ensure_loaded(id).await?;
            let prompt = operations::command_prompt(
                &session.state.lock().await.catalog.commands,
                name,
                arguments,
            )?;
            self.submit_prompt(id, &prompt, &[], delivery, true).await
        })
    }
    fn list_projects(&self) -> AgentFuture<'_, Vec<AgentProject>> {
        Box::pin(async move {
            let mut directories = HashSet::new();
            Ok(self
                .native_sessions(None)
                .await?
                .into_iter()
                .filter_map(|info| info.directory)
                .filter(|directory| directories.insert(directory.clone()))
                .map(|directory| AgentProject {
                    id: directory.clone(),
                    canonical: directory.clone(),
                    name: std::path::Path::new(&directory)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| directory.clone()),
                    vcs: None,
                    sandboxes: Vec::new(),
                    missing: !std::path::Path::new(&directory).is_dir(),
                })
                .collect())
        })
    }
    fn list_sessions<'a>(
        &'a self,
        query: &'a SessionQuery,
    ) -> AgentFuture<'a, Vec<AgentSessionInfo>> {
        Box::pin(async move {
            if query.cursor.is_some() {
                return Err(AgentError::Unsupported("session pagination".into()));
            }
            let mut sessions = self.native_sessions(query.directory.as_deref()).await?;
            sessions.retain(|info| {
                query.keeps_parent(info.parent_id.as_deref())
                    && query.search.as_ref().is_none_or(|search| {
                        info.title.to_lowercase().contains(&search.to_lowercase())
                    })
            });
            sessions.sort_by(|a, b| {
                b.updated_ms
                    .cmp(&a.updated_ms)
                    .then_with(|| a.asid.0.cmp(&b.asid.0))
            });
            if query.order.as_deref() == Some("asc") {
                sessions.reverse();
            }
            if let Some(limit) = query.limit {
                sessions.truncate(limit);
            }
            Ok(sessions)
        })
    }
    fn warm_session<'a>(
        &'a self,
        directory: Option<&'a str>,
        auto_approve: bool,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let dir = directory.unwrap_or(&self.default_directory);
            if !std::path::Path::new(dir).is_dir() {
                return Ok(());
            }
            let bypass = P::LAUNCH_BYPASS.is_some() && auto_approve;
            let Ok(_warming) = self.warming.try_lock() else {
                return Ok(());
            };
            {
                let slot = self.warm_standby.lock().unwrap();
                if let Some(entry) = slot.as_ref() {
                    if entry.directory == dir
                        && entry.bypass == bypass
                        && entry.created_at.elapsed() < WARM_STANDBY_TTL
                        && entry.client.is_running()
                    {
                        return Ok(());
                    }
                }
            }
            let _starting = self.starting.read().await;
            let Ok((client, events, capabilities)) = self.spawn_initialized_for(dir, bypass).await
            else {
                return Ok(());
            };
            let warm_client = Arc::clone(&client);
            let replaced = self.warm_standby.lock().unwrap().replace(WarmStandby {
                directory: dir.to_string(),
                bypass,
                client,
                events,
                capabilities,
                created_at: tokio::time::Instant::now(),
            });
            if let Some(prev) = replaced {
                tokio::spawn(async move {
                    prev.client.shutdown().await;
                });
            }
            let me = self.me.clone();
            let stop = self.stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(WARM_STANDBY_TTL + Duration::from_secs(5)) => {}
                    _ = stop.cancelled() => {}
                }
                if let Some(driver) = me.upgrade() {
                    let expired = {
                        let mut slot = driver.warm_standby.lock().unwrap();
                        if slot
                            .as_ref()
                            .is_some_and(|e| Arc::ptr_eq(&e.client, &warm_client))
                        {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    if let Some(entry) = expired {
                        entry.client.shutdown().await;
                    }
                }
            });
            Ok(())
        })
    }
    fn create_session<'a>(
        &'a self,
        directory: Option<&'a str>,
        model: Option<&'a ModelRef>,
        mode: Option<&'a str>,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        self.create_session_with_auto_approve(directory, model, mode, false)
    }
    fn create_session_with_auto_approve<'a>(
        &'a self,
        directory: Option<&'a str>,
        model: Option<&'a ModelRef>,
        mode: Option<&'a str>,
        auto_approve: bool,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(self.create_with(directory, model, mode, auto_approve, None))
    }
    fn scoped_session_credentials(&self) -> bool {
        true
    }
    fn create_scoped_session<'a>(
        &'a self,
        directory: Option<&'a str>,
        model: Option<&'a ModelRef>,
        mode: Option<&'a str>,
        auto_approve: bool,
        mcp_servers: &'a Value,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async move {
            if !mcp_servers.is_array() {
                return Err(AgentError::InvalidRequest(
                    "mcpServers must be a list".into(),
                ));
            }
            self.create_with(
                directory,
                model,
                mode,
                auto_approve,
                Some(mcp_servers.clone()),
            )
            .await
        })
    }
    fn get_session<'a>(&'a self, id: &'a str) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async move {
            if let Some(session) = self.retained(id) {
                return Ok(session.state.lock().await.info.clone());
            }
            let dormant = self.dormant.lock().unwrap().get(id).cloned();
            if let Some(entry) = dormant {
                return self.dormant_info(id, &entry).await;
            }
            self.native_session_info(id).await
        })
    }
    fn session_runtime<'a>(&'a self, id: &'a str) -> AgentFuture<'a, Option<SessionRuntime>> {
        Box::pin(async move { Ok(self.terminal_live(id).await.map(|live| live.runtime)) })
    }
    fn prepare_selected_session<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if let Some(live) = self.terminal_live(id).await {
                self.refresh_terminal_snapshot(id, &live).await?;
                if P::LIVE_TIMELINE {
                    self.follow_terminal(id.to_owned());
                }
                return Ok(());
            }
            if self.readonly_empty_snapshot(id).await? {
                return Ok(());
            }
            self.activate(id, true, false).await.map(|_| ())
        })
    }
    fn prepare_observed_session<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if self.retained(id).is_some() || self.parked_snapshot(id).await.is_some() {
                return Ok(());
            }
            // Otherwise as an open: a listed session the Gateway does not hold
            // (after a restart) is loaded rather than refused.
            self.prepare_selected_session(id).await
        })
    }
    fn send_prompt<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
        attachments: &'a [String],
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if let Some(live) = self.terminal_live(id).await {
                return Err(AgentError::TerminalInteraction(Box::new(live.runtime)));
            }
            self.submit_prompt(id, text, attachments, delivery, false)
                .await
        })
    }
    fn interrupt<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if let Some(live) = self.terminal_live(id).await {
                return Err(AgentError::TerminalInteraction(Box::new(live.runtime)));
            }
            let session = self
                .retained(id)
                .ok_or_else(|| AgentError::SessionNotFound(id.into()))?;
            if !session.connected.load(Ordering::Acquire) {
                return Err(AgentError::NotAvailable("ACP connection ended".into()));
            }
            let acp_id = session.state.lock().await.acp_id().to_owned();
            session
                .client
                .notify("session/cancel", json!({"sessionId": acp_id}))
                .await
                .map_err(AgentError::Network)
        })
    }
    fn reply_permission<'a>(
        &'a self,
        id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if message.is_some_and(|message| !message.is_empty()) {
                return Err(AgentError::Unsupported(
                    "ACP permission rejection reasons".into(),
                ));
            }
            let session = self
                .retained(id)
                .ok_or_else(|| AgentError::SessionNotFound(id.into()))?;
            let mut state = session.state.lock().await;
            let permission = state.permissions.get(request_id).ok_or_else(|| {
                AgentError::InvalidRequest("ACP permission is no longer pending".into())
            })?;
            let option = permission
                .options
                .iter()
                .filter(|(candidate, _)| *candidate == decision)
                .collect::<Vec<_>>();
            if option.len() != 1 {
                return Err(AgentError::Unsupported(
                    "requested ACP permission option is unavailable or ambiguous".into(),
                ));
            }
            session
                .client
                .respond(
                    permission.rpc_id.clone(),
                    json!({"outcome":{"outcome":"selected","optionId":option[0].1}}),
                )
                .await
                .map_err(AgentError::Network)?;
            state.permissions.remove(request_id);
            let asid = AgentSessionId::from(id);
            let seq = self.mirror.resolve_permission(&asid, request_id).await;
            Self::emit(
                &self.mirror,
                &self.tx,
                AgentDomainEvent::PermissionResolved {
                    asid,
                    request_id: request_id.into(),
                    seq,
                },
            );
            Ok(())
        })
    }
    fn get_pending_permissions<'a>(
        &'a self,
        id: &'a str,
    ) -> AgentFuture<'a, Vec<PermissionRequest>> {
        Box::pin(async move {
            if self.readonly_empty_snapshot(id).await? {
                return Ok(Vec::new());
            }
            if let Some(snapshot) = self.observed_snapshot(id).await? {
                return Ok(snapshot.permissions);
            }
            let session = self.retained(id).ok_or_else(|| {
                AgentError::NotAvailable("ACP generation changed during observation".into())
            })?;
            let pending = session
                .state
                .lock()
                .await
                .permissions
                .values()
                .map(|permission| permission.request.clone())
                .collect();
            Ok(pending)
        })
    }
    fn get_pending_forms<'a>(&'a self, id: &'a str) -> AgentFuture<'a, Vec<FormRequest>> {
        Box::pin(async move {
            if let Some(session) = self.retained(id) {
                let state = session.state.lock().await;
                return Ok(state.forms.values().map(|e| e.form.clone()).collect());
            }
            self.get_session(id).await?;
            Ok(Vec::new())
        })
    }
    fn rename_session<'a>(&'a self, id: &'a str, title: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let Some(command) = P::RENAME_COMMAND else {
                return Err(AgentError::Unsupported("ACP session rename".into()));
            };
            let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
            if title.is_empty() || title.len() > 512 {
                return Err(AgentError::InvalidRequest(
                    "a title needs 1 to 512 bytes of text".into(),
                ));
            }
            self.rename(id, command, &title).await
        })
    }
    fn adds_mcp_servers(&self) -> bool {
        self.has_muqun_mcp()
    }
    fn mcp_server_connected<'a>(
        &'a self,
        name: &'a str,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, bool> {
        let connected = name == crate::mcp::hosts::SERVER_NAME && self.has_muqun_mcp();
        Box::pin(async move { Ok(connected) })
    }
    fn takes_session_instructions(&self) -> bool {
        P::SYSTEM_PROMPT
    }
    fn task_sentence_in_prompt(&self) -> bool {
        P::TASK_SENTENCE_IN_PROMPT
    }
    fn set_session_instruction<'a>(
        &'a self,
        id: &'a str,
        key: &'a str,
        text: &'a str,
    ) -> AgentFuture<'a, bool> {
        Box::pin(async move {
            if !P::SYSTEM_PROMPT {
                return Ok(false);
            }
            let previous = self
                .instructions
                .lock()
                .unwrap()
                .entry(id.to_owned())
                .or_default()
                .insert(key.to_owned(), text.to_owned());
            if previous.as_deref() != Some(text) {
                if let Err(error) = self.restart_with_instructions(id).await {
                    let mut instructions = self.instructions.lock().unwrap();
                    let entry = instructions.entry(id.to_owned()).or_default();
                    match previous {
                        Some(previous) => entry.insert(key.to_owned(), previous),
                        None => entry.remove(key),
                    };
                    if entry.is_empty() {
                        instructions.remove(id);
                    }
                    return Err(error);
                }
            }
            Ok(true)
        })
    }
    fn remove_session_instruction<'a>(&'a self, id: &'a str, key: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let removed = {
                let mut instructions = self.instructions.lock().unwrap();
                let removed = instructions
                    .get_mut(id)
                    .and_then(|entry| entry.remove(key))
                    .is_some();
                if instructions.get(id).is_some_and(BTreeMap::is_empty) {
                    instructions.remove(id);
                }
                removed
            };
            // A busy or released session starts without it next time.
            if removed {
                if let Err(error) = self.restart_with_instructions(id).await {
                    tracing::debug!(session = id, %error, "instruction removed for the next start");
                }
            }
            Ok(())
        })
    }
    fn get_catalog<'a>(&'a self, directory: Option<&'a str>) -> AgentFuture<'a, AgentCatalog> {
        Box::pin(async move { self.available_catalog(directory).await })
    }
    fn get_catalog_for_session<'a>(
        &'a self,
        id: Option<&'a str>,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, AgentCatalog> {
        Box::pin(async move {
            if let Some(id) = id {
                if self.readonly_empty_snapshot(id).await? {
                    return Ok(AgentCatalog::default());
                }
                if self.retained(id).is_none() {
                    // A terminal's process holds it: its mode cannot be
                    // switched from here, so none is offered.
                    if self.terminal_live(id).await.is_some() {
                        let mut catalog = self.available_catalog(directory).await?;
                        catalog.modes.clear();
                        catalog.defaults.mode = None;
                        return Ok(catalog);
                    }
                    if self.observed_snapshot(id).await?.is_some() {
                        return self.available_catalog(directory).await;
                    }
                }
                let session = self.retained(id).ok_or_else(|| {
                    AgentError::NotAvailable(
                        "ACP generation changed during catalog observation".into(),
                    )
                })?;
                let (mut catalog, session_directory) = {
                    let state = session.state.lock().await;
                    (state.catalog.clone(), state.info.directory.clone())
                };
                if !P::MODEL_SELECTION {
                    catalog.models.clear();
                    catalog.defaults.model = None;
                }
                // ACP mode changes persist permission defaults outside the current
                // session, so the existing App must not offer them as local choices
                // -- unless the agent keeps them per session.
                if !P::SESSION_MODES {
                    catalog.modes.clear();
                    catalog.defaults.mode = None;
                }
                self.attach_skills(&mut catalog, session_directory.as_deref().or(directory))
                    .await;
                Ok(catalog)
            } else {
                self.get_catalog(directory).await
            }
        })
    }
    fn get_timeline<'a>(
        &'a self,
        id: &'a str,
        _limit: usize,
    ) -> AgentFuture<'a, Vec<TimelineItem>> {
        Box::pin(async move {
            if self.readonly_empty_snapshot(id).await? {
                return Ok(Vec::new());
            }
            if let Some(snapshot) = self.observed_snapshot(id).await? {
                return Ok(snapshot.timeline);
            }
            let session = self.retained(id).ok_or_else(|| {
                AgentError::NotAvailable("ACP generation changed during observation".into())
            })?;
            let timeline = session
                .state
                .lock()
                .await
                .projection
                .timeline()
                .into_iter()
                .map(|mut row| {
                    row.seq = 0;
                    row
                })
                .collect();
            Ok(timeline)
        })
    }
    fn preview_timeline<'a>(
        &'a self,
        id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Option<Vec<TimelineItem>>> {
        Box::pin(async move {
            if !P::PREVIEW_TIMELINE {
                return Ok(None);
            }
            let directory = if P::PREVIEW_NEEDS_DIRECTORY {
                let info = match self.mirror.session_info(&AgentSessionId::from(id)).await {
                    Some(info) => info,
                    None => match self.native_session_info(id).await {
                        Ok(info) => info,
                        Err(_) => return Ok(None),
                    },
                };
                let Some(directory) = info.directory else {
                    return Ok(None);
                };
                directory
            } else {
                self.mirror
                    .session_info(&AgentSessionId::from(id))
                    .await
                    .and_then(|info| info.directory)
                    .unwrap_or_default()
            };
            let native_id = self
                .native_ids
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.to_owned());
            let items = P::preview_timeline(&directory, &native_id, limit, &self.stop).await?;
            Ok((!items.is_empty()).then_some(items))
        })
    }
    /// ACP's `pending` covers a tool call the agent is already executing:
    /// `claude-agent-acp` reports `in_progress` only with a progress beat,
    /// so a quick MCP call stays `pending` until its result. An MCP request
    /// arriving with that call's exact arguments is the call running.
    fn mcp_call_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Option<Vec<TimelineItem>>> {
        Box::pin(async move {
            let mut items = self.get_timeline(session_id, limit).await?;
            for item in &mut items {
                if let AgentPart::Tool(call) = &mut item.part {
                    if call.state == ToolCallStatus::Pending {
                        call.set_state(ToolCallStatus::Running);
                    }
                }
            }
            Ok(Some(items))
        })
    }
    fn fork_session<'a>(
        &'a self,
        id: &'a str,
        message_id: Option<&'a str>,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async move {
            if let Some(live) = self.terminal_live(id).await {
                return Err(AgentError::TerminalInteraction(Box::new(live.runtime)));
            }
            let _mutation = self.mutations.lock().await;
            let source = self.retained(id).ok_or_else(|| {
                AgentError::Unsupported("open a Gateway-owned session before forking".into())
            })?;
            if !source.connected.load(Ordering::Acquire)
                || !operations::supports_operation(&source.native_capabilities, "fork")
            {
                return Err(AgentError::Unsupported("native session fork".into()));
            }
            if source
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(AgentError::NotAvailable("session is busy".into()));
            }
            let _admission = Admission {
                busy: &source.busy,
                handed_off: false,
            };
            let info = source.state.lock().await.info.clone();
            if message_id.is_some() {
                return Err(AgentError::Unsupported(
                    "ACP fork at a message boundary".into(),
                ));
            }
            if source.state.lock().await.projection.rows.is_empty() {
                return Err(AgentError::InvalidRequest(
                    "No conversation to branch".into(),
                ));
            }
            let directory = info
                .directory
                .as_deref()
                .ok_or_else(|| protocol("source session has no directory"))?;
            let mut params = operations::fork_params(id, directory, message_id)?;
            // A fork of an isolated session is a new session no task is
            // bound to: it gets no credential at all.
            let servers = if self.isolated(id).await {
                json!([])
            } else {
                self.start_servers(None).await
            };
            Self::add_mcp_servers(&mut params, servers);
            let (client, _events, capabilities) = self.initialized(directory).await?;
            if !operations::supports_operation(&capabilities, "fork") {
                client.shutdown().await;
                return Err(AgentError::Unsupported("native session fork".into()));
            }
            let response = client
                .request_with_timeout("session/fork", params, RPC_TIMEOUT)
                .await;
            self.invalidate_session_lists().await;
            client.shutdown().await;
            let response = response.map_err(AgentError::RequestFailed)?;
            let new_id = operations::forked_session_id(id, &response)?;
            if self.retained(&new_id).is_some()
                || self
                    .mirror
                    .session_info(&AgentSessionId::from(new_id.as_str()))
                    .await
                    .is_some()
            {
                return Err(protocol(
                    "fork returned an existing session identity; do not retry automatically",
                ));
            }
            let cloned=self.open(directory,Some(mapper::session(&new_id,directory,&response))).await.map_err(|error|AgentError::RequestFailed(format!("session {new_id} was forked but could not be loaded: {error}; do not retry fork")))?;
            self.owned.lock().unwrap().mark(&new_id);
            let mut state = cloned.state.lock().await;
            state.owned_mutations = true;
            Ok(state.info.clone())
        })
    }
    fn delete_session<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if let Some(live) = self.terminal_live(id).await {
                return Err(AgentError::TerminalInteraction(Box::new(live.runtime)));
            }
            // Created here, possibly before the Gateway last restarted: load
            // it so its own agent deletes it.
            if !P::DELETE_LISTED && self.retained(id).is_none() && self.owns(id) {
                self.ensure_loaded(id).await?;
            }
            let _mutation = self.mutations.lock().await;
            match self.retained(id) {
                Some(session) => self.delete_live(id, &session).await?,
                None if P::DELETE_LISTED => self.delete_saved(id).await?,
                None => {
                    return Err(AgentError::Unsupported(format!(
                        "{} deletes only conversations started from Muqun on this computer",
                        P::LABEL
                    )))
                }
            }
            self.sessions.lock().unwrap().remove(id);
            self.dormant.lock().unwrap().remove(id);
            self.owned.lock().unwrap().forget(id);
            self.instructions.lock().unwrap().remove(id);
            self.launch_bypass.lock().unwrap().remove(id);
            let mapped_native = self.native_ids.lock().unwrap().remove(id);
            self.save_launch_bypass(id, false).await;
            let _ = self.queue().clear(id);
            if let Some(db) = self.store.get() {
                session_models::forget(db, P::KIND, id).await;
                crate::agents::adapters::inbox::save_serialized_inbox(db, P::KIND, id, None).await;
            }
            if let Some(native) = mapped_native.filter(|n| n != id) {
                self.launch_bypass.lock().unwrap().remove(&native);
                self.save_launch_bypass(&native, false).await;
            }
            if let Some(metadata) = self.session_metadata.lock().await.as_mut() {
                metadata.sessions.remove(id);
            }
            Ok(())
        })
    }
    fn get_inbox<'a>(&'a self, id: &'a str) -> AgentFuture<'a, Vec<Value>> {
        Box::pin(async move { Ok(self.queue().items(id)) })
    }
    fn cancel_inbox_item<'a>(&'a self, id: &'a str, inbox_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let session = self.retained(id);
            // Waits for an in-flight delivery when the session is loaded.
            let _gate = match &session {
                Some(session) => Some(session.turn_gate.lock().await),
                None => None,
            };
            self.queue()
                .remove(id, inbox_id)
                .ok_or_else(|| inbox_item_not_found(inbox_id))?;
            Self::publish_inbox_for(
                &self.inbox,
                self.store.get(),
                &self.mirror,
                &self.tx,
                AgentSessionId(id.to_owned()),
            )
            .await;
            Ok(())
        })
    }
    /// "Send now" (`steer`): into the running turn where the agent steers,
    /// else next when the turn ends, or at once when no turn runs.
    fn set_inbox_delivery<'a>(
        &'a self,
        id: &'a str,
        inbox_id: &'a str,
        delivery: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let delivery = Delivery::parse(delivery).ok_or_else(|| {
                AgentError::InvalidRequest("delivery must be steer or queue".into())
            })?;
            if delivery == Delivery::Queue && self.retained(id).is_none() {
                if !self.queue().set_delivery(id, inbox_id, Delivery::Queue) {
                    return Err(inbox_item_not_found(inbox_id));
                }
                Self::publish_inbox_for(
                    &self.inbox,
                    self.store.get(),
                    &self.mirror,
                    &self.tx,
                    AgentSessionId(id.to_owned()),
                )
                .await;
                return Ok(());
            }
            let session = match self.retained(id) {
                Some(session) => session,
                None if self.queue().get(id, inbox_id).is_some() => self.ensure_loaded(id).await?,
                None => return Err(inbox_item_not_found(inbox_id)),
            };
            let _gate = session.turn_gate.lock().await;
            let item = session
                .queue()
                .get(id, inbox_id)
                .cloned()
                .ok_or_else(|| inbox_item_not_found(inbox_id))?;
            let running = session.in_turn().await;
            if delivery == Delivery::Steer && running && P::STEERING && !item.input.command {
                let result = self.steer(&session, id, &item.input.prepared).await;
                if !matches!(result, Ok(false)) {
                    let result = result.map(drop);
                    Self::settle_queued(&session, &self.mirror, &self.tx, inbox_id, &result).await;
                    return result;
                }
                // The turn is ending: it goes first when it has.
            }
            if delivery == Delivery::Queue || running {
                session.queue().set_delivery(id, inbox_id, delivery);
                Self::publish_inbox(&session, &self.mirror, &self.tx).await;
                return Ok(());
            }
            if !session.connected.load(Ordering::Acquire) {
                return Err(AgentError::NotAvailable("ACP connection ended".into()));
            }
            if session
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(AgentError::NotAvailable(
                    "ACP session is already processing a turn".into(),
                ));
            }
            let mut admission = Admission {
                busy: &session.busy,
                handed_off: false,
            };
            let result = Self::start_turn(
                &session,
                &self.mirror,
                &self.tx,
                &self.binary,
                &self.inspection,
                &self.stop,
                &item.input,
            )
            .await;
            admission.handed_off = result.is_ok();
            Self::settle_queued(&session, &self.mirror, &self.tx, inbox_id, &result).await;
            result
        })
    }
    fn revert_session<'a>(&'a self, _id: &'a str, _message: &'a str) -> AgentFuture<'a, ()> {
        unsupported("revert")
    }
    fn switch_model<'a>(&'a self, id: &'a str, model: &'a ModelRef) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let session = self.ensure_loaded(id).await?;
            self.select_model(&session, model).await
        })
    }
    fn switch_mode<'a>(&'a self, id: &'a str, mode: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if !P::SESSION_MODES {
                return Err(AgentError::Unsupported("mode selection".into()));
            }
            let session = self.ensure_loaded(id).await?;
            self.select_mode(&session, mode).await
        })
    }
    fn set_auto_approve<'a>(&'a self, id: &'a str, enabled: bool) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            if let Some(config) = P::BYPASS_CONFIG {
                let session = self.ensure_loaded(id).await?;
                return self
                    .select_config(
                        &session,
                        config.id,
                        if enabled {
                            config.enabled
                        } else {
                            config.disabled
                        },
                    )
                    .await;
            }
            if P::LAUNCH_BYPASS.is_some() {
                return self.set_launch_bypass(id, enabled).await;
            }
            if P::BYPASS_MODES.is_empty() {
                return Err(AgentError::Unsupported(format!(
                    "{} has no session bypass mode",
                    P::LABEL
                )));
            }
            let session = self.ensure_loaded(id).await?;
            let (current, offered, restore) = {
                let state = session.state.lock().await;
                (
                    state.info.mode.clone(),
                    permission_modes(&state),
                    state.restore_mode.clone(),
                )
            };
            let target = bypass_transition(
                current.as_deref(),
                &offered,
                P::BYPASS_MODES,
                enabled,
                restore.as_deref(),
            )
            .map_err(|refusal| AgentError::Unsupported(format!("{} {refusal}", P::LABEL)))?;
            let Some(target) = target else {
                return Ok(());
            };
            session.state.lock().await.restore_mode = if enabled { current } else { None };
            self.select_mode(&session, &target).await
        })
    }
    fn auto_approve<'a>(&'a self, id: &'a str) -> AgentFuture<'a, Option<bool>> {
        Box::pin(async move {
            if let Some(config) = P::BYPASS_CONFIG {
                let session = self.ensure_loaded(id).await?;
                let state = session.state.lock().await;
                let current = mapper::config_option(&state.config, config.id)
                    .and_then(|option| option["currentValue"].as_str());
                return match current {
                    Some(value) if value == config.enabled => Ok(Some(true)),
                    Some(value) if value == config.disabled => Ok(Some(false)),
                    _ => Err(AgentError::Unsupported(format!(
                        "{} did not report its session permission setting",
                        P::LABEL
                    ))),
                };
            }
            if P::LAUNCH_BYPASS.is_some() {
                let mapped = self.native_ids.lock().unwrap().get(id).cloned();
                let bypassed = self.launch_bypassed(id)
                    || mapped.as_deref().is_some_and(|m| self.launch_bypassed(m));
                return Ok(Some(bypassed));
            }
            if P::BYPASS_MODES.is_empty() {
                return Ok(None);
            }
            let session = self.ensure_loaded(id).await?;
            let mode = session.state.lock().await.info.mode.clone();
            Ok(Some(
                mode.as_deref()
                    .is_some_and(|mode| P::BYPASS_MODES.contains(&mode)),
            ))
        })
    }
    fn find_files<'a>(
        &'a self,
        _query: &'a str,
        _limit: usize,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<Value>> {
        unsupported("file search")
    }
    fn reply_form<'a>(&'a self, id: &'a str, form: &'a str, answers: Value) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let session = self
                .retained(id)
                .ok_or_else(|| AgentError::SessionNotFound(id.into()))?;
            let mut state = session.state.lock().await;
            let elicitation = state.forms.get(form).ok_or_else(|| {
                AgentError::InvalidRequest("ACP question is no longer pending".into())
            })?;
            let result = super::elicitation::answer(elicitation, &answers)?;
            session
                .client
                .respond(elicitation.rpc_id.clone(), result)
                .await
                .map_err(AgentError::Network)?;
            state.forms.remove(form);
            drop(state);
            let asid = AgentSessionId::from(id);
            let seq = self
                .mirror
                .resolve_form_with_reason(&asid, form, Some(FormResolutionReason::Answered))
                .await;
            Self::emit(
                &self.mirror,
                &self.tx,
                AgentDomainEvent::FormResolved {
                    asid,
                    form_id: form.into(),
                    reason: Some(FormResolutionReason::Answered),
                    seq,
                },
            );
            Ok(())
        })
    }
    fn get_vcs_diff<'a>(
        &'a self,
        _id: &'a str,
        _mode: &'a str,
    ) -> AgentFuture<'a, Vec<FileDiffItem>> {
        unsupported("VCS diff")
    }
}

#[cfg(test)]
mod bypass_tests {
    use super::bypass_transition;

    /// The switch selects only a bypass mode the live session offers, and
    /// off returns to the remembered mode -- never to another bypass --
    /// else to `default`.
    #[test]
    fn auto_approve_moves_between_the_sessions_own_modes() {
        let claude = [
            "default",
            "acceptEdits",
            "plan",
            "auto",
            "bypassPermissions",
        ];
        let locked = ["default", "acceptEdits", "plan", "auto"];
        let qoder = ["default", "acceptEdits", "auto", "dontAsk", "yolo"];
        let owned = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        for (name, current, offered, bypass, enabled, restore, want) in [
            // On: the agent's own bypass mode, first candidate it offers.
            (
                "claude on",
                Some("default"),
                &claude[..],
                &["bypassPermissions"][..],
                true,
                None,
                Ok(Some("bypassPermissions")),
            ),
            (
                "qoder on",
                Some("default"),
                &qoder[..],
                &["yolo", "bypassPermissions"][..],
                true,
                None,
                Ok(Some("yolo")),
            ),
            (
                "already on",
                Some("bypassPermissions"),
                &claude[..],
                &["bypassPermissions"][..],
                true,
                None,
                Ok(None),
            ),
            // Claude Code's settings disable bypass: refused, nothing sent.
            (
                "locked",
                Some("plan"),
                &locked[..],
                &["bypassPermissions"][..],
                true,
                None,
                Err("does not offer its bypass mode in this session"),
            ),
            (
                "no modes",
                None,
                &[][..],
                &["yolo"][..],
                true,
                None,
                Err("does not offer its bypass mode in this session"),
            ),
            // Off: back to what the session ran in before, else default.
            (
                "off restores",
                Some("bypassPermissions"),
                &claude[..],
                &["bypassPermissions"][..],
                false,
                Some("plan"),
                Ok(Some("plan")),
            ),
            (
                "off default",
                Some("yolo"),
                &qoder[..],
                &["yolo"][..],
                false,
                None,
                Ok(Some("default")),
            ),
            (
                "off never to bypass",
                Some("bypassPermissions"),
                &claude[..],
                &["bypassPermissions"][..],
                false,
                Some("bypassPermissions"),
                Ok(Some("default")),
            ),
            (
                "off while off",
                Some("acceptEdits"),
                &claude[..],
                &["bypassPermissions"][..],
                false,
                Some("plan"),
                Ok(None),
            ),
            (
                "off nowhere",
                Some("yolo"),
                &["yolo"][..],
                &["yolo"][..],
                false,
                None,
                Err("offers no mode to return to in this session"),
            ),
        ] {
            let got = bypass_transition(current, &owned(offered), bypass, enabled, restore);
            assert_eq!(got, want.map(|mode| mode.map(str::to_owned)), "{name}");
        }
    }
}

#[cfg(all(test, unix))]
mod admission_tests {
    use super::*;
    use crate::agents::adapters::fx::tests::integration::Fixture;

    #[tokio::test]
    async fn verified_empty_history_is_readonly_without_starting_a_child() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        let mut empty =
            mapper::session("verified-empty", "", &json!({"title":"Empty conversation"}));
        empty.directory = None;
        empty.status = AgentSessionStatus::Unknown;
        empty.runtime = Some(AcpDriver::<
            crate::agents::adapters::qoder::driver::QoderProvider,
        >::empty_runtime());
        let mut nonempty = empty.clone();
        nonempty.asid = "unknown-nonempty".into();
        nonempty.backend_session_id = "unknown-nonempty".into();
        nonempty.runtime = None;
        *driver.session_metadata.lock().await = Some(SessionMetadata {
            listed_at: tokio::time::Instant::now(),
            fingerprint: None,
            sessions: [empty.clone(), nonempty]
                .into_iter()
                .map(|info| (info.asid.0.clone(), info))
                .collect(),
        });
        let before = fixture.methods();
        driver
            .prepare_selected_session("verified-empty")
            .await
            .unwrap();
        assert_eq!(driver.get_session("verified-empty").await.unwrap(), empty);
        assert!(driver
            .get_timeline("verified-empty", 100)
            .await
            .unwrap()
            .is_empty());
        assert!(driver
            .get_pending_permissions("verified-empty")
            .await
            .unwrap()
            .is_empty());
        assert!(driver
            .get_pending_forms("verified-empty")
            .await
            .unwrap()
            .is_empty());
        assert!(driver
            .load_earlier_timeline("verified-empty", 80)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            driver
                .get_catalog_for_session(Some("verified-empty"), None)
                .await
                .unwrap(),
            AgentCatalog::default()
        );
        let snapshot = driver.mirror.get_snapshot(&empty.asid).await.unwrap();
        assert_eq!(snapshot.info.asid, empty.asid);
        assert!(snapshot.info.directory.is_none());
        assert!(
            snapshot.timeline.is_empty()
                && snapshot.permissions.is_empty()
                && snapshot.forms.is_empty()
        );
        assert!(matches!(
            driver
                .send_prompt("verified-empty", "do not send", &[], None)
                .await,
            Err(AgentError::NotAvailable(_))
        ));
        assert!(matches!(
            driver.get_timeline("unknown-nonempty", 100).await,
            Err(AgentError::NotAvailable(_))
        ));
        assert!(driver
            .mirror
            .get_snapshot(&AgentSessionId::from("unknown-nonempty"))
            .await
            .is_none());
        assert_eq!(fixture.methods(), before);
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn listed_metadata_avoids_a_second_list_before_history_load() {
        let fixture = Fixture::new().await;
        let original = fixture.qoder_driver();
        let info = original.create_session(None, None, None).await.unwrap();
        original.shutdown().await;
        let resumed = fixture.qoder_driver();
        let before = fixture.methods();
        resumed.native_sessions(None).await.unwrap();
        assert_eq!(
            resumed.get_session(&info.asid.0).await.unwrap().asid,
            info.asid
        );
        resumed
            .prepare_selected_session(&info.asid.0)
            .await
            .unwrap();
        let methods = fixture.methods();
        let recent = &methods[before.len()..];
        assert_eq!(
            recent
                .iter()
                .filter(|method| *method == "session/list")
                .count(),
            1
        );
        assert_eq!(
            recent
                .iter()
                .filter(|method| *method == "session/load")
                .count(),
            1
        );
        assert!(!recent.iter().any(|method| method == "session/prompt"));
        resumed
            .session_metadata
            .lock()
            .await
            .as_mut()
            .unwrap()
            .listed_at = tokio::time::Instant::now() - SESSION_METADATA_TTL;
        resumed.session_lists.lock().await.clear();
        resumed.native_session_info(&info.asid.0).await.unwrap();
        assert_eq!(
            fixture
                .methods()
                .iter()
                .filter(|method| *method == "session/list")
                .count(),
            2
        );
        resumed.shutdown().await;
    }

    #[tokio::test]
    async fn complete_lists_share_native_startup_only_within_the_exact_scope() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        let (a, b, c) = tokio::join!(
            driver.native_sessions(None),
            driver.native_sessions(None),
            driver.native_sessions(None)
        );
        assert!(a.unwrap().is_empty() && b.unwrap().is_empty() && c.unwrap().is_empty());
        assert_eq!(fixture.methods(), ["initialize", "session/list"]);
        let directory = fixture.directory.to_str().unwrap();
        driver.native_sessions(Some(directory)).await.unwrap();
        driver.native_sessions(None).await.unwrap();
        driver.native_sessions(Some(directory)).await.unwrap();
        assert_eq!(
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count(),
            2
        );
        assert_eq!(driver.session_lists.lock().await.len(), 2);
        driver.shutdown().await;
        assert!(driver.native_sessions(None).await.is_err());
    }

    #[tokio::test]
    async fn concurrent_failed_lists_share_a_total_timeout_including_gate_wait() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        std::fs::write(fixture.directory.join("list-delay"), "1").unwrap();
        std::fs::write(fixture.directory.join("fail-list"), "1").unwrap();
        let budget = Duration::from_millis(350);
        let (a, b, c, d) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                driver.native_sessions_with_timeout(None, budget),
                driver.native_sessions_with_timeout(None, budget),
                driver.native_sessions_with_timeout(None, budget),
                driver.native_sessions_with_timeout(None, budget)
            )
        })
        .await
        .unwrap();
        let results = [a, b, c, d];
        assert!(results.iter().all(Result::is_err));
        assert!(results.iter().any(|result| matches!(result,
            Err(AgentError::NotAvailable(message)) if message == "ACP session listing timed out"
        )));
        assert!(driver.session_lists.lock().await.is_empty());
        assert!(driver
            .connections
            .lock()
            .unwrap()
            .iter()
            .all(|c| c.strong_count() == 0));
        // A failed caller cannot make every waiter start another slow refresh.
        assert!(
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count()
                < 4
        );
        std::fs::remove_file(fixture.directory.join("list-delay")).unwrap();
        std::fs::remove_file(fixture.directory.join("fail-list")).unwrap();
        assert!(driver.native_sessions(None).await.unwrap().is_empty());
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn stopping_cancels_both_list_refresh_and_same_scope_waiters() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        std::fs::write(fixture.directory.join("list-delay"), "1").unwrap();
        std::fs::write(fixture.directory.join("fail-list"), "1").unwrap();
        let listing_driver = driver.clone();
        let listing = tokio::spawn(async move {
            tokio::join!(
                listing_driver.native_sessions(None),
                listing_driver.native_sessions(None),
                listing_driver.native_sessions(None)
            )
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fixture.directory.join("list-started").exists() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        driver.stop.cancel();
        let (a, b, c) = tokio::time::timeout(Duration::from_secs(1), listing)
            .await
            .unwrap()
            .unwrap();
        for result in [a, b, c] {
            assert!(
                matches!(result, Err(AgentError::NotAvailable(message)) if message == "ACP runtime stopped")
            );
        }
        assert_eq!(
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count(),
            1
        );
        assert!(driver.session_lists.lock().await.is_empty());
        assert!(driver
            .connections
            .lock()
            .unwrap()
            .iter()
            .all(|c| c.strong_count() == 0));
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn unchanged_native_store_keeps_listing_without_a_new_process() {
        static STORE: AtomicU64 = AtomicU64::new(1);
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        driver.set_session_store(|| Some(STORE.load(Ordering::SeqCst)));
        let lists = || {
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count()
        };
        driver.native_sessions(None).await.unwrap();
        // (list age, store changed, native list launched)
        for (by, changed, relisted) in [
            (SESSION_LIST_TTL, false, false),
            (SESSION_LIST_TTL, true, true),
            (SESSION_STORE_MAX_AGE, false, true),
        ] {
            let before = lists();
            driver.session_lists.lock().await[0].listed_at = tokio::time::Instant::now() - by;
            if changed {
                STORE.fetch_add(1, Ordering::SeqCst);
            }
            driver.native_sessions(None).await.unwrap();
            assert_eq!(lists() - before, usize::from(relisted), "{by:?} {changed}");
        }
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn unchanged_native_store_answers_session_reads_without_a_new_process() {
        static STORE: AtomicU64 = AtomicU64::new(1);
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        std::fs::write(fixture.directory.join("sessions.json"), r#"{"listed":[]}"#).unwrap();
        let lists = || {
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count()
        };
        // The task follower reads a saved session every minute, longer than
        // the metadata cache; a dormant task's session may not be listed.
        // (store token offered, snapshot age, store changed, listings launched
        // by one read of a listed and one of an unlisted identity)
        for (fingerprinted, by, changed, relisted) in [
            (true, SESSION_METADATA_TTL, false, 0),
            (true, SESSION_METADATA_TTL, true, 1),
            (true, SESSION_STORE_MAX_AGE, false, 1),
            // Age alone never proves an identity absent.
            (false, Duration::ZERO, false, 1),
            (false, SESSION_METADATA_TTL, false, 2),
        ] {
            if fingerprinted {
                driver.set_session_store(|| Some(STORE.load(Ordering::SeqCst)));
            } else {
                driver.set_session_store(|| None);
            }
            assert!(driver.get_session("listed").await.is_ok());
            if changed {
                STORE.fetch_add(1, Ordering::SeqCst);
            }
            driver
                .session_metadata
                .lock()
                .await
                .as_mut()
                .unwrap()
                .listed_at = tokio::time::Instant::now() - by;
            let before = lists();
            assert!(driver.get_session("listed").await.is_ok());
            assert!(matches!(
                driver.get_session("absent").await,
                Err(AgentError::SessionNotFound(_))
            ));
            assert_eq!(
                lists() - before,
                relisted,
                "{fingerprinted} {by:?} {changed}"
            );
        }
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn list_expiry_observes_external_sessions_and_failures_are_not_cached() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        assert!(driver.native_sessions(None).await.unwrap().is_empty());
        std::fs::write(
            fixture.directory.join("sessions.json"),
            r#"{"external":[]}"#,
        )
        .unwrap();
        assert!(driver.native_sessions(None).await.unwrap().is_empty());
        driver.session_lists.lock().await[0].listed_at =
            tokio::time::Instant::now() - SESSION_LIST_TTL;
        std::fs::write(fixture.directory.join("fail-list"), "1").unwrap();
        assert!(driver.native_sessions(None).await.is_err());
        assert!(driver.native_sessions(None).await.is_err());
        assert!(driver.session_lists.lock().await.is_empty());
        std::fs::remove_file(fixture.directory.join("fail-list")).unwrap();
        let listed = driver.native_sessions(None).await.unwrap();
        assert_eq!(listed[0].asid.0, "external");
        assert_eq!(
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count(),
            4
        );
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn partial_lists_do_not_become_successful_snapshots_or_negative_identity_lookups() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        driver.native_sessions(None).await.unwrap();
        std::fs::write(
            fixture.directory.join("sessions.json"),
            r#"{"external":[]}"#,
        )
        .unwrap();
        // A young list may omit an external identity, but an exact lookup
        // still asks native metadata rather than declaring the identity gone.
        assert_eq!(
            driver.get_session("external").await.unwrap().asid.0,
            "external"
        );
        driver.invalidate_session_lists().await;
        std::fs::write(fixture.directory.join("fail-list-page"), "1").unwrap();
        assert!(driver.native_sessions(None).await.is_err());
        assert!(driver.native_sessions(None).await.is_err());
        assert!(driver.session_lists.lock().await.is_empty());
        assert!(driver.session_metadata.lock().await.is_none());
        std::fs::remove_file(fixture.directory.join("fail-list-page")).unwrap();
        assert_eq!(driver.native_sessions(None).await.unwrap().len(), 1);
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn list_query_limits_and_order_never_truncate_the_cached_native_snapshot() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        std::fs::write(
            fixture.directory.join("sessions.json"),
            r#"{"first":[],"second":[]}"#,
        )
        .unwrap();
        let limited = driver
            .list_sessions(&SessionQuery {
                limit: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(limited.len(), 1);
        let all = driver
            .list_sessions(&SessionQuery {
                order: Some("asc".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].asid.0, "second");
        assert_eq!(
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count(),
            1
        );
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn owned_changes_invalidate_lists_and_cached_rows_keep_live_state() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        driver.native_sessions(None).await.unwrap();
        let info = driver.create_session(None, None, None).await.unwrap();
        let listed = driver.native_sessions(None).await.unwrap();
        assert_eq!(listed.len(), 1);
        let session = driver.retained(&info.asid.0).unwrap();
        session.state.lock().await.info.title = "Latest local title".into();
        assert_eq!(
            driver.native_sessions(None).await.unwrap()[0].title,
            "Latest local title"
        );
        assert_eq!(
            fixture
                .methods()
                .iter()
                .filter(|m| *m == "session/list")
                .count(),
            2
        );
        driver
            .switch_model(
                &info.asid.0,
                &ModelRef {
                    provider_id: "qoder".into(),
                    model_id: "other-model".into(),
                    variant: None,
                },
            )
            .await
            .unwrap();
        assert!(driver.session_lists.lock().await.is_empty());
        driver.native_sessions(None).await.unwrap();
        // This executable is the protocol fixture, never a real model process.
        driver
            .send_prompt(&info.asid.0, "fixture turn", &[], None)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while session.busy.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let forked = driver.fork_session(&info.asid.0, None).await.unwrap();
        assert!(driver.session_lists.lock().await.is_empty());
        assert_eq!(driver.native_sessions(None).await.unwrap().len(), 2);
        driver.delete_session(&forked.asid.0).await.unwrap();
        assert!(driver.session_lists.lock().await.is_empty());
        let listed = driver.native_sessions(None).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].asid, info.asid);
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn a_list_started_before_creation_cannot_repopulate_the_new_revision() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        std::fs::write(fixture.directory.join("list-delay"), "1").unwrap();
        let listing_driver = driver.clone();
        let listing = tokio::spawn(async move { listing_driver.native_sessions(None).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fixture.directory.join("list-started").exists() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let created = driver.create_session(None, None, None).await.unwrap();
        assert!(listing.await.unwrap().unwrap().is_empty());
        assert!(driver.session_lists.lock().await.is_empty());
        let listed = driver.native_sessions(None).await.unwrap();
        assert_eq!(listed[0].asid, created.asid);
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn list_cache_bounds_scopes_and_total_rows_without_retaining_children() {
        let fixture = Fixture::new().await;
        let driver = fixture.qoder_driver();
        let created = driver.create_session(None, None, None).await.unwrap();
        driver.session_lists.lock().await.push(CachedSessionList {
            directory: Some("/older".into()),
            listed_at: tokio::time::Instant::now(),
            fingerprint: None,
            sessions: (0..MAX_CACHED_LIST_ROWS)
                .map(|n| {
                    let mut info = created.clone();
                    info.asid = format!("cached-{n}").into();
                    info
                })
                .collect(),
        });
        driver.native_sessions(None).await.unwrap();
        assert_eq!(driver.session_lists.lock().await.len(), 1);
        for index in 0..MAX_LIST_SCOPES + 2 {
            driver
                .native_sessions(Some(&format!("/scope-{index}")))
                .await
                .unwrap();
        }
        let lists = driver.session_lists.lock().await;
        assert_eq!(lists.len(), MAX_LIST_SCOPES);
        assert!(
            lists.iter().map(|list| list.sessions.len()).sum::<usize>() <= MAX_CACHED_LIST_ROWS
        );
        drop(lists);
        assert_eq!(
            driver
                .connections
                .lock()
                .unwrap()
                .iter()
                .filter(|client| client.strong_count() > 0)
                .count(),
            1,
            "only the explicitly created session retains a native child"
        );
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn unknown_directory_is_not_replaced_with_home_and_native_titles_refresh() {
        let fixture = Fixture::new().await;
        let driver = &fixture.driver;
        let info = driver.create_session(None, None, None).await.unwrap();
        let rows = driver
            .project_listed_sessions(vec![
                json!({
                    "sessionId":info.asid.0, "cwd":"", "title":"Native renamed title"
                }),
                json!({"sessionId":"unknown-directory", "cwd":"", "title":"Unknown"}),
            ])
            .await
            .unwrap();
        assert_eq!(rows[0].directory, info.directory);
        assert_eq!(rows[0].title, "Native renamed title");
        assert!(rows[1].directory.is_none());
        assert_eq!(
            driver
                .mirror
                .get_snapshot(&info.asid)
                .await
                .unwrap()
                .info
                .title,
            "Native renamed title"
        );
        *driver.session_metadata.lock().await = Some(SessionMetadata {
            listed_at: tokio::time::Instant::now(),
            fingerprint: None,
            sessions: rows
                .into_iter()
                .map(|info| (info.asid.0.clone(), info))
                .collect(),
        });
        let before = fixture.methods();
        assert!(matches!(
            driver.ensure_loaded("unknown-directory").await,
            Err(AgentError::NotAvailable(_))
        ));
        assert_eq!(fixture.methods(), before);
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn global_catalog_cache_and_failure_preserve_current_commands() {
        let fixture = Fixture::new().await;
        let driver = &fixture.driver;
        let info = driver.create_session(None, None, None).await.unwrap();
        let session = driver.retained(&info.asid.0).unwrap();
        let command = |name: &str| CommandInfo {
            name: name.into(),
            description: None,
            mode: None,
            template: None,
        };
        let mut state = session.state.lock().await;
        let global = state.catalog.clone();
        assert!(!global.models.is_empty());
        assert!(global.commands.is_empty());
        state.catalog.models.clear();
        state.catalog.commands = vec![command("rename")];
        drop(state);
        *driver.global_catalog.lock().await = Some((
            driver.default_directory.clone(),
            tokio::time::Instant::now(),
            Ok(global.clone()),
        ));

        let catalog = driver.available_catalog(None).await.unwrap();
        assert_eq!(catalog.models, global.models);
        assert_eq!(catalog.commands, vec![command("rename")]);
        session.state.lock().await.catalog.commands = vec![command("goal")];
        let catalog = driver.available_catalog(None).await.unwrap();
        assert_eq!(catalog.commands, vec![command("goal")]);
        assert!(driver
            .global_catalog
            .lock()
            .await
            .as_ref()
            .unwrap()
            .2
            .as_ref()
            .unwrap()
            .commands
            .is_empty());

        // This ACP-only fixture returns no CLI metadata. A fresh global lookup
        // fails, and its cached failure must not erase known session commands.
        *driver.global_catalog.lock().await = None;
        for _ in 0..2 {
            let catalog = driver.available_catalog(None).await.unwrap();
            assert!(catalog.models.is_empty());
            assert_eq!(catalog.commands, vec![command("goal")]);
            assert!(driver
                .global_catalog
                .lock()
                .await
                .as_ref()
                .unwrap()
                .2
                .is_err());
        }
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_before_dispatch_keeps_idle_and_sends_no_prompt() {
        let fixture = Fixture::new().await;
        let info = fixture
            .driver
            .create_session(None, None, None)
            .await
            .unwrap();
        let session = fixture.driver.retained(&info.asid.0).unwrap();
        let projection = session.state.lock().await;
        let driver = fixture.driver.clone();
        let id = info.asid.0.clone();
        let pending =
            tokio::spawn(
                async move { driver.send_prompt(&id, "never dispatched", &[], None).await },
            );
        tokio::time::timeout(Duration::from_secs(2), async {
            while !session.busy.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        assert!(!session.busy.load(Ordering::Acquire));
        assert_eq!(projection.info.status, AgentSessionStatus::Idle);
        drop(projection);
        let snapshot = fixture
            .driver
            .mirror
            .get_snapshot(&info.asid)
            .await
            .unwrap();
        assert_eq!(snapshot.info.status, AgentSessionStatus::Idle);
        assert!(snapshot.timeline.is_empty());
        assert!(!fixture.methods().contains(&"session/prompt".into()));
    }
}

#[cfg(all(test, unix))]
mod inbox_tests {
    use super::*;
    use crate::agents::adapters::fx::tests::integration::Fixture;

    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// The prompts the mock agent received for `id`, in order.
    fn received(fixture: &Fixture, id: &str) -> Vec<String> {
        let store: Value = std::fs::read(fixture.directory.join("sessions.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        store[id]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry[2] == true)
            .map(|entry| entry[1].as_str().unwrap().to_owned())
            .collect()
    }

    fn texts(items: &[Value]) -> Vec<&str> {
        items
            .iter()
            .map(|item| item["payload"]["text"].as_str().unwrap())
            .collect()
    }

    /// Prompts sent during a turn wait in the inbox (driver and mirror
    /// alike), "steer" first, and follow only a normal end: an interrupted
    /// turn keeps them for the user until the next prompt, an ended process
    /// drops them.
    #[tokio::test]
    async fn prompts_sent_during_a_turn_follow_only_its_normal_end() {
        #[derive(Debug)]
        enum End {
            Answered,
            Interrupted,
            ProcessExited,
        }
        for (end, status, sent, kept) in [
            (
                End::Answered,
                AgentSessionStatus::Idle,
                &["approval", "next", "first", "second"][..],
                &[][..],
            ),
            (
                End::Interrupted,
                AgentSessionStatus::Interrupted,
                &["approval"][..],
                &["first", "second", "next"][..],
            ),
            (
                End::ProcessExited,
                AgentSessionStatus::Unknown,
                &["approval"][..],
                &[][..],
            ),
        ] {
            let fixture = Fixture::new().await;
            let driver = fixture.driver.clone();
            let info = driver.create_session(None, None, None).await.unwrap();
            let (id, asid) = (info.asid.0.as_str(), &info.asid);
            driver.send_prompt(id, "approval", &[], None).await.unwrap();
            until("permission asked", async || {
                !driver.get_pending_permissions(id).await.unwrap().is_empty()
            })
            .await;
            for (text, delivery) in [("first", "queue"), ("second", "queue"), ("next", "steer")] {
                driver
                    .send_prompt(id, text, &[], Some(delivery))
                    .await
                    .unwrap();
            }
            let queued = driver.get_inbox(id).await.unwrap();
            assert_eq!(texts(&queued), ["first", "second", "next"], "{end:?}");
            assert_eq!(driver.mirror.inbox(asid).await, queued, "{end:?}");
            assert_eq!(received(&fixture, id), ["approval"], "{end:?}");
            match end {
                End::Answered => {
                    let permission = driver.get_pending_permissions(id).await.unwrap();
                    driver
                        .reply_permission(id, &permission[0].id, PermissionDecision::Allow, None)
                        .await
                        .unwrap();
                }
                End::Interrupted => driver.interrupt(id).await.unwrap(),
                End::ProcessExited => {
                    let process = driver.retained(id).unwrap().client.process_id().unwrap();
                    // SAFETY: the mock agent's own child process.
                    unsafe { libc::kill(process as i32, libc::SIGKILL) };
                }
            }
            until("turn settled", async || {
                driver.get_session(id).await.unwrap().status == status
                    && received(&fixture, id).len() == sent.len()
                    && texts(&driver.mirror.inbox(asid).await) == kept
            })
            .await;
            assert_eq!(received(&fixture, id), sent, "{end:?}");
            assert_eq!(texts(&driver.get_inbox(id).await.unwrap()), kept, "{end:?}");
            if let End::Interrupted = end {
                // Kept, not stuck: the next prompt starts them and waits its turn.
                driver.send_prompt(id, "after", &[], None).await.unwrap();
                until("kept prompts sent", async || {
                    received(&fixture, id).len() == 5 && driver.mirror.inbox(asid).await.is_empty()
                })
                .await;
                assert_eq!(
                    received(&fixture, id),
                    ["approval", "next", "first", "second", "after"]
                );
            }
            driver.shutdown().await;
        }
    }

    struct SteeringProvider;
    impl AcpProvider for SteeringProvider {
        const KIND: &'static str = "fx";
        const LABEL: &'static str = "Steering";
        const ARGS: &'static [&'static str] = &["acp"];
        const REQUIRE_MESSAGE_ID: bool = true;
        const MODEL_SELECTION: bool = true;
        const STEERING: bool = true;
        fn recovery_snapshot<'a>(
            binary: &'a str,
            directory: &'a str,
            id: &'a str,
            stop: &'a CancellationToken,
        ) -> AgentFuture<'a, NativeSnapshot> {
            crate::agents::adapters::fx::driver::FxProvider::recovery_snapshot(
                binary, directory, id, stop,
            )
        }
    }

    /// A turn the agent holds open (Claude Code waiting on background
    /// subagents) does not strand a queued prompt behind a later steer: the
    /// queued one is steered in first.
    #[tokio::test]
    async fn a_steer_takes_the_prompts_queued_before_it_into_the_turn() {
        let fixture = Fixture::new().await;
        let (tx, _) = broadcast::channel(256);
        let mirror = Arc::new(MemoryMirror::for_agent("fx"));
        let driver = AcpDriver::<SteeringProvider>::new(
            fixture
                .directory
                .join("mock-fx")
                .to_string_lossy()
                .into_owned(),
            fixture.directory.to_string_lossy().into_owned(),
            mirror.clone(),
            tx,
        );
        driver.set_session_store(|| None);
        let info = driver.create_session(None, None, None).await.unwrap();
        let (id, asid) = (info.asid.0.as_str(), &info.asid);
        driver.send_prompt(id, "hold", &[], None).await.unwrap();
        driver
            .send_prompt(id, "queued", &[], Some("queue"))
            .await
            .unwrap();
        assert_eq!(texts(&driver.get_inbox(id).await.unwrap()), ["queued"]);
        driver
            .send_prompt(id, "steered", &[], Some("steer"))
            .await
            .unwrap();
        assert_eq!(received(&fixture, id), ["hold", "queued", "steered"]);
        assert!(driver.get_inbox(id).await.unwrap().is_empty());
        assert!(mirror.inbox(asid).await.is_empty());
        driver.shutdown().await;
    }

    /// Idle, every delivery is an ordinary prompt. During a turn, a prompt
    /// with no stated delivery is the agent's own mid-turn input, the same
    /// as "steer": steered into the turn (after what was queued before it)
    /// where the agent steers, else first when the turn ends; "queue" always
    /// waits for the end. Nothing is refused, lost or reordered.
    #[tokio::test]
    async fn a_prompt_sent_during_a_turn_is_the_agents_own_mid_turn_input() {
        async fn run<P: AcpProvider>(fixture: &Fixture, driver: &Arc<AcpDriver<P>>) {
            let info = driver.create_session(None, None, None).await.unwrap();
            let (id, asid) = (info.asid.0.as_str(), &info.asid);
            let mut sent = Vec::new();
            for (text, delivery) in [
                ("idle-none", None),
                ("idle-steer", Some("steer")),
                ("idle-queue", Some("queue")),
            ] {
                driver.send_prompt(id, text, &[], delivery).await.unwrap();
                sent.push(text);
                until("idle prompt answered", async || {
                    received(fixture, id) == sent
                        && driver.get_session(id).await.unwrap().status == AgentSessionStatus::Idle
                })
                .await;
            }
            assert!(driver.get_inbox(id).await.unwrap().is_empty());
            driver.send_prompt(id, "approval", &[], None).await.unwrap();
            sent.push("approval");
            until("permission asked", async || {
                !driver.get_pending_permissions(id).await.unwrap().is_empty()
            })
            .await;
            for (text, delivery) in [
                ("queued", Some("queue")),
                ("plain", None),
                ("steered", Some("steer")),
            ] {
                driver.send_prompt(id, text, &[], delivery).await.unwrap();
            }
            let (now, inbox, end): (&[&str], &[(&str, &str)], &[&str]) = if P::STEERING {
                (&["queued", "plain", "steered"], &[], &[])
            } else {
                (
                    &[],
                    &[
                        ("queued", "queue"),
                        ("plain", "steer"),
                        ("steered", "steer"),
                    ],
                    &["plain", "steered", "queued"],
                )
            };
            sent.extend(now);
            assert_eq!(received(fixture, id), sent, "steering {}", P::STEERING);
            let items = driver.get_inbox(id).await.unwrap();
            assert_eq!(
                items
                    .iter()
                    .map(|item| (
                        item["payload"]["text"].as_str().unwrap(),
                        item["delivery"].as_str().unwrap()
                    ))
                    .collect::<Vec<_>>(),
                inbox,
                "steering {}",
                P::STEERING
            );
            assert_eq!(driver.mirror.inbox(asid).await, items);
            let permission = driver.get_pending_permissions(id).await.unwrap();
            driver
                .reply_permission(id, &permission[0].id, PermissionDecision::Allow, None)
                .await
                .unwrap();
            sent.extend(end);
            until("turn ended and queue drained", async || {
                received(fixture, id) == sent
                    && driver.mirror.inbox(asid).await.is_empty()
                    && driver.get_session(id).await.unwrap().status == AgentSessionStatus::Idle
            })
            .await;
            assert!(driver.get_inbox(id).await.unwrap().is_empty());
            driver.shutdown().await;
        }
        let fixture = Fixture::new().await;
        run(&fixture, &fixture.driver.clone()).await;
        let (tx, _) = broadcast::channel(256);
        let steering = AcpDriver::<SteeringProvider>::new(
            fixture
                .directory
                .join("mock-fx")
                .to_string_lossy()
                .into_owned(),
            fixture.directory.to_string_lossy().into_owned(),
            Arc::new(MemoryMirror::for_agent("fx")),
            tx,
        );
        steering.set_session_store(|| None);
        run(&fixture, &steering).await;
    }

    /// A mode switch publishes only the mode: a turn whose end was published
    /// meanwhile stays ended instead of reading busy again.
    #[tokio::test]
    async fn a_mode_switch_never_republishes_a_finished_turn_as_busy() {
        let fixture = Fixture::new().await;
        let driver = fixture.driver.clone();
        let info = driver.create_session(None, None, None).await.unwrap();
        driver
            .send_prompt(&info.asid.0, "hold", &[], None)
            .await
            .unwrap();
        let session = driver.retained(&info.asid.0).unwrap();
        assert_eq!(
            session.state.lock().await.info.status,
            AgentSessionStatus::Busy
        );
        // The turn's end reaches the mirror while the mode answer is on its way.
        driver
            .mirror
            .update_status(&info.asid, AgentSessionStatus::Idle, None)
            .await;
        driver.send_set_mode(&session, "plan").await.unwrap();
        let mirrored = driver.mirror.session_info(&info.asid).await.unwrap();
        assert_eq!(mirrored.status, AgentSessionStatus::Idle);
        assert_eq!(mirrored.mode.as_deref(), Some("plan"));
        driver.shutdown().await;
    }

    #[tokio::test]
    async fn queued_prompts_survive_gateway_restart_and_drain_in_order() {
        use crate::platform::store::sqlite::{SqliteStore, ALL_MIGRATIONS};

        let fixture = Fixture::new().await;
        let db_path = fixture.directory.join("gateway.sqlite3");
        let db = SqliteStore::open(&db_path, None, ALL_MIGRATIONS).unwrap();
        let driver = fixture.driver.clone();
        driver.attach_store(db.clone()).await;

        let info = driver.create_session(None, None, None).await.unwrap();
        let id = info.asid.0.clone();
        driver
            .send_prompt(&id, "approval", &[], None)
            .await
            .unwrap();
        until("permission asked", async || {
            !driver
                .get_pending_permissions(&id)
                .await
                .unwrap()
                .is_empty()
        })
        .await;

        for (text, delivery) in [
            ("queued-1", "queue"),
            ("queued-cancel", "queue"),
            ("queued-next", "steer"),
        ] {
            driver
                .send_prompt(&id, text, &[], Some(delivery))
                .await
                .unwrap();
        }
        assert_eq!(
            texts(&driver.get_inbox(&id).await.unwrap()),
            ["queued-1", "queued-cancel", "queued-next"]
        );

        // Simulate graceful Gateway restart (`systemctl restart`): stops the ACP
        // driver without wiping persisted queues, then attaches a fresh driver.
        driver.shutdown().await;
        drop(db);

        let reopened_db = SqliteStore::open(&db_path, None, ALL_MIGRATIONS).unwrap();
        let (tx, _) = broadcast::channel(256);
        let restarted = AcpDriver::<crate::agents::adapters::fx::driver::FxProvider>::new(
            fixture
                .directory
                .join("mock-fx")
                .to_string_lossy()
                .into_owned(),
            fixture.directory.to_string_lossy().into_owned(),
            Arc::new(MemoryMirror::for_agent("fx")),
            tx,
        );
        restarted.set_session_store(|| None);
        restarted.attach_store(reopened_db).await;

        // Cold read before any child process is spawned returns the full restored queue.
        let cold_inbox = restarted.get_inbox(&id).await.unwrap();
        assert_eq!(
            texts(&cold_inbox),
            ["queued-1", "queued-cancel", "queued-next"]
        );
        let cancel_id = cold_inbox[1]["id"].as_str().unwrap().to_owned();
        restarted.cancel_inbox_item(&id, &cancel_id).await.unwrap();
        assert_eq!(
            texts(&restarted.get_inbox(&id).await.unwrap()),
            ["queued-1", "queued-next"]
        );

        // Sending a new prompt loads the session and drains restored prompts first.
        restarted
            .send_prompt(&id, "after-restart", &[], None)
            .await
            .unwrap();
        until("restored queue drained in order", async || {
            received(&fixture, &id).len() == 4 && restarted.get_inbox(&id).await.unwrap().is_empty()
        })
        .await;
        assert_eq!(
            received(&fixture, &id),
            ["approval", "queued-next", "queued-1", "after-restart"]
        );
        restarted.shutdown().await;
    }
}

#[cfg(all(test, unix))]
mod session_model_tests {
    use super::*;
    use crate::agents::adapters::fx::tests::integration::Fixture;
    use crate::platform::store::sqlite::{SqliteStore, ALL_MIGRATIONS};

    /// What the provider's transcript says the last reply ran with.
    static TRANSCRIPT: StdMutex<Option<TranscriptModel>> = StdMutex::new(None);

    struct TranscriptProvider;
    impl AcpProvider for TranscriptProvider {
        const KIND: &'static str = "fx";
        const LABEL: &'static str = "Transcript";
        const ARGS: &'static [&'static str] = &["acp"];
        const REQUIRE_MESSAGE_ID: bool = true;
        const MODEL_SELECTION: bool = true;
        fn transcript_model<'a>(
            _directory: &'a str,
            _id: &'a str,
        ) -> AgentFuture<'a, Option<TranscriptModel>> {
            let recorded = TRANSCRIPT.lock().unwrap().clone();
            Box::pin(async move { Ok(recorded) })
        }
    }

    fn model(id: &str, effort: &str) -> ModelRef {
        ModelRef {
            provider_id: "mock-provider".into(),
            model_id: id.into(),
            variant: Some(effort.into()),
        }
    }

    fn driver(fixture: &Fixture, db: Arc<SqliteStore>) -> Arc<AcpDriver<TranscriptProvider>> {
        let (tx, _) = broadcast::channel(256);
        let driver = AcpDriver::<TranscriptProvider>::new(
            fixture
                .directory
                .join("mock-fx")
                .to_string_lossy()
                .into_owned(),
            fixture.directory.to_string_lossy().into_owned(),
            Arc::new(MemoryMirror::for_agent("fx")),
            tx,
        );
        driver.set_session_store(|| None);
        let _ = driver.store.set(db);
        driver
    }

    /// The transcript's last reply, relative to the stored choice.
    enum Reply<'a> {
        /// Before the choice, on the agent's default.
        BeforeChoice,
        /// After it, in a turn the Gateway ran, recorded under another
        /// spelling of the model (an id where the choice was an alias).
        InGatewayTurn(&'a str),
        /// After it, on a model switched to in a terminal.
        InTerminal(&'a str, &'a str),
    }

    /// Select `chosen` in a new session, then load it again as after a
    /// restart (a new driver, the store file reopened, a new agent process
    /// that starts on its default) and say which model it came back on.
    async fn restored_after_restart(
        fixture: &Fixture,
        chosen: &ModelRef,
        reply: Reply<'_>,
    ) -> Option<ModelRef> {
        let path = crate::test_state_dir().join(format!("{}.sqlite3", uuid::Uuid::new_v4()));
        let open = || SqliteStore::open(&path, None, ALL_MIGRATIONS).unwrap();
        let first = driver(fixture, open());
        let id = first.create_session(None, None, None).await.unwrap().asid.0;
        first.switch_model(&id, chosen).await.unwrap();
        let recorded = |model: &str, effort: Option<&str>, at_ms| TranscriptModel {
            model: model.into(),
            effort: effort.map(Into::into),
            at_ms: Some(at_ms),
        };
        *TRANSCRIPT.lock().unwrap() = Some(match reply {
            Reply::BeforeChoice => recorded("mock-model", Some("low"), 1),
            Reply::InGatewayTurn(model) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let at = crate::tasks::domain::now_ms();
                tokio::time::sleep(Duration::from_millis(5)).await;
                first.send_prompt(&id, "hello", &[], None).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while first.get_session(&id).await.unwrap().status != AgentSessionStatus::Idle {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
                recorded(model, None, at)
            }
            Reply::InTerminal(model, effort) => {
                recorded(model, Some(effort), crate::tasks::domain::now_ms() + 60_000)
            }
        });
        first.shutdown().await;
        let second = driver(fixture, open());
        second.prepare_selected_session(&id).await.unwrap();
        let model = second.get_session(&id).await.unwrap().model;
        second.shutdown().await;
        model
    }

    /// The model selected in a session comes back after a Gateway restart
    /// ahead of the transcript's last reply, which ran before the choice.
    #[tokio::test]
    async fn the_selected_model_survives_a_restart_ahead_of_the_transcript() {
        let fixture = Fixture::new().await;
        let chosen = model("other-model", "high");
        let restored = restored_after_restart(&fixture, &chosen, Reply::BeforeChoice).await;
        assert_eq!(restored, Some(chosen));
    }

    /// A reply the Gateway's own turn produced on the choice is no switch:
    /// the stored choice still comes back, not the reply's spelling of it.
    #[tokio::test]
    async fn a_gateway_turn_after_the_choice_keeps_the_choice() {
        let fixture = Fixture::new().await;
        let chosen = model("other-model", "high");
        let restored =
            restored_after_restart(&fixture, &chosen, Reply::InGatewayTurn("mock-model")).await;
        assert_eq!(restored, Some(chosen));
    }

    /// A reply after the stored choice ran on another model (switched where
    /// the Gateway cannot see, a terminal): that newer model comes back.
    #[tokio::test]
    async fn a_reply_after_the_stored_choice_wins_over_it() {
        let fixture = Fixture::new().await;
        let restored = restored_after_restart(
            &fixture,
            &model("mock-model", "low"),
            Reply::InTerminal("other-model", "high"),
        )
        .await;
        assert_eq!(restored, Some(model("other-model", "high")));
    }
}

#[cfg(all(test, unix))]
mod live_usage_tests {
    use super::*;
    use crate::agents::adapters::fx::tests::integration::Fixture;

    /// Reads Claude Code's transcript layout, with `<id>.jsonl` (and its
    /// `subagents/`) directly in the session's directory.
    struct TranscriptUsage;
    impl AcpProvider for TranscriptUsage {
        const KIND: &'static str = "fx";
        const LABEL: &'static str = "Transcript usage";
        const ARGS: &'static [&'static str] = &["acp"];
        const REQUIRE_MESSAGE_ID: bool = true;
        const MODEL_SELECTION: bool = true;
        const TRANSCRIPT_USAGE: bool = true;
        fn transcript_usage<'a>(
            directory: &'a str,
            id: &'a str,
        ) -> AgentFuture<'a, Option<TokensUsage>> {
            let main = std::path::Path::new(directory).join(format!("{id}.jsonl"));
            Box::pin(async move {
                Ok(tokio::task::spawn_blocking(move || {
                    crate::agents::adapters::claude::recovery::session_usage(&main)
                })
                .await
                .unwrap())
            })
        }
    }

    /// A long turn's total moves while it runs: a usage report mid-turn
    /// publishes what the transcript has spent so far, before the turn ends.
    #[tokio::test]
    async fn the_session_total_moves_while_its_turn_runs() {
        let fixture = Fixture::new().await;
        let (tx, mut events) = broadcast::channel(256);
        let driver = AcpDriver::<TranscriptUsage>::new(
            fixture
                .directory
                .join("mock-fx")
                .to_string_lossy()
                .into_owned(),
            fixture.directory.to_string_lossy().into_owned(),
            Arc::new(MemoryMirror::for_agent("fx")),
            tx,
        );
        driver.set_session_store(|| None);
        let id = driver
            .create_session(None, None, None)
            .await
            .unwrap()
            .asid
            .0;
        let record = json!({"type":"assistant","message":{"id":"msg-1","usage":{
            "input_tokens":7,"output_tokens":5,"cache_read_input_tokens":900}}});
        std::fs::write(
            fixture.directory.join(format!("{id}.jsonl")),
            format!("{record}\n"),
        )
        .unwrap();
        driver.send_prompt(&id, "spend", &[], None).await.unwrap();
        let info = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(AgentDomainEvent::SessionUpdated { info, .. }) = events.recv().await {
                    if info.tokens.is_some() {
                        return info;
                    }
                }
            }
        })
        .await
        .expect("a token update during the turn");
        let tokens = info.tokens.unwrap();
        assert_eq!(
            (tokens.input, tokens.output, tokens.cache_read),
            (7, 5, Some(900))
        );
        assert_eq!(
            driver.get_session(&id).await.unwrap().status,
            AgentSessionStatus::Busy
        );
        driver.shutdown().await;
    }
}

#[cfg(all(test, unix))]
#[path = "idle_tests.rs"]
mod idle_tests;

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use crate::agents::adapters::qoder::driver::QoderProvider;

    fn driver() -> Arc<AcpDriver<QoderProvider>> {
        let driver = AcpDriver::<QoderProvider>::new(
            "/nonexistent/qoder".into(),
            std::env::temp_dir().to_string_lossy().into_owned(),
            Arc::new(MemoryMirror::for_agent("qoder")),
            broadcast::channel(16).0,
        );
        driver.set_mcp_servers(json!([{ "name": "muqun", "owner": true }]));
        driver
    }

    /// Which `mcpServers` a session is (re)started with: the shared
    /// credential only for a session the store proves ordinary; a session
    /// with a credential of its own gets that; anything the store cannot
    /// vouch for -- no store, a failed read, a recorded task session -- gets
    /// none.
    #[tokio::test]
    async fn only_a_session_the_store_proves_ordinary_gets_the_shared_credential() {
        let owner = json!([{ "name": "muqun", "owner": true }]);
        let none = json!([]);

        // No store: a new session is the owner's; an existing one is not proven.
        let bare = driver();
        assert_eq!(bare.start_servers(None).await, owner);
        assert_eq!(bare.start_servers(Some("loaded")).await, none);
        assert!(bare.isolated("loaded").await);

        let path =
            crate::test_state_dir().join(format!("isolation-{}.sqlite3", uuid::Uuid::new_v4()));
        let db = crate::platform::store::sqlite::SqliteStore::open(
            &path,
            None,
            crate::platform::store::sqlite::ALL_MIGRATIONS,
        )
        .unwrap();
        let driver = driver();
        driver.attach_store(db.clone()).await;
        assert_eq!(driver.start_servers(Some("ordinary")).await, owner);
        assert!(!driver.isolated("ordinary").await);

        // A session started for a task: its own servers in this process,
        // none once only the store remembers it (after a restart).
        let own = json!([{ "name": "muqun", "task": true }]);
        driver
            .scoped_servers
            .lock()
            .unwrap()
            .insert("scoped".into(), own.clone());
        assert_eq!(driver.start_servers(Some("scoped")).await, own);
        db.call(|c| {
            c.execute(
                "INSERT INTO task_scoped_sessions(agent_id, asid, task_id, created_ms) \
                 VALUES('qoder', 'recorded', 't_x', 0)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(driver.start_servers(Some("recorded")).await, none);
        assert!(
            driver.isolated("recorded").await,
            "a fork of it gets none too"
        );

        // The store cannot answer: no session is proven ordinary.
        db.call(|c| {
            c.execute("DROP TABLE task_scoped_sessions", [])?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(driver.start_servers(Some("ordinary")).await, none);
        assert_eq!(driver.start_servers(None).await, owner);
    }
}
