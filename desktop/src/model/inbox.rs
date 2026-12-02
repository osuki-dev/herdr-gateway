//! Core → UI. The tokio side pushes [`Update`]s here; the main thread takes
//! them in one batch per frame (`drain.rs`). Nothing in here touches Blinc
//! state or builds UI -- the only Blinc call is the wake-up.
//!
//! Coalescing, so a burst of streaming deltas costs one rebuild per item per
//! frame instead of one per delta:
//!
//! * Events carrying a `seq` are dropped when they are not newer than the
//!   last one seen for their session -- a snapshot counts as having seen
//!   everything up to its own `seq`.
//! * Within one batch, a `TimelineUpsert` of an item that an earlier upsert
//!   in the same batch already carries replaces that earlier copy in place:
//!   only the newest version of each item is delivered, at the position the
//!   item first appeared.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use muqun_gateway::agents::directories::DirectoryEntry;
use muqun_gateway::agents::ports::AgentSessionSnapshot;
use muqun_gateway::agents::{AgentDomainEvent, AgentProject, AgentSessionInfo};
use muqun_gateway::platform::discovery::AgentDiscoveryInfo;

/// An error the UI shows in its notification stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiError {
    pub message: String,
    /// A second line: what to check (for an unreachable agent, which binary
    /// the desktop would start).
    pub detail: Option<String>,
    /// The agent could not be reached; a later successful read clears it.
    pub unreachable: bool,
}

/// Strip redundant nested `"Agent request failed: "` prefixes so UI error
/// messages remain concise and readable.
pub fn clean_error_message(msg: &str) -> String {
    let mut s = msg.trim();
    while let Some(rest) = s.strip_prefix("Agent request failed:") {
        s = rest.trim_start();
    }
    if s.is_empty() {
        msg.trim().to_string()
    } else {
        s.to_string()
    }
}

/// Work that originates on the UI thread but must run after the current
/// input has been fully dispatched (see `ui/composer.rs`).
#[derive(Debug, Clone)]
#[allow(dead_code)] // Several arms wait on platform hooks not yet re-wired on Rune.
pub enum UiAction {
    SubmitComposer,
    /// The composer's text or caret may have changed (posted from its key
    /// handlers, run once the keystroke has reached the text area).
    ComposerEdited,
    /// A key the composer's popup or history wants, with the caret as it was
    /// before the text area saw the key (it moves or inserts on its own).
    ComposerKey {
        key: u32,
        line: usize,
        column: usize,
    },
    /// A folder came back from the system picker (which may run on its own
    /// thread): the start page's project.
    ProjectPicked(std::path::PathBuf),
    /// One step of the composer's QA script (`MUQUN_QA_COMPOSER`).
    QaStep(String),
    /// A PNG came off the clipboard (read on its own thread).
    ImagePasted(Vec<u8>),
    /// A `.muqun-theme` file came back from Settings → Themes → Import file.
    ThemeFilePicked(std::path::PathBuf),
    PluginFilePicked(std::path::PathBuf),
    /// Files came back from the attach dialog.
    FilesPicked(Vec<std::path::PathBuf>),
    /// Folders were dropped on the window: their paths go into the draft.
    FoldersDropped(Vec<std::path::PathBuf>),
    /// A file drag entered (`true`) or left the window.
    DropHover(bool),
    /// Open a session as a click on its row would (QA, `MUQUN_QA_SWITCH`).
    Open(String),
    /// Toggle the top-bar working-tree file list.
    ToggleDiffPanel,
    /// The viewer's reader finished (`model/viewer.rs`).
    ViewerLoaded {
        path: std::path::PathBuf,
        loaded: Box<super::viewer::Loaded>,
    },
    /// The viewer's Save as… copied the file (or could not).
    FileSaved(Result<std::path::PathBuf, String>),
    /// Where the voice service's key is saved, after a lookup or a save.
    VoiceKey(Option<crate::platform::secrets::Store>),
    /// Open one changed file in the preferred editor.
    OpenDiffFile {
        asid: String,
        path: String,
    },
    /// Show a brief notification toast.
    Toast {
        title: String,
        detail: Option<String>,
    },
    /// A background installer completed and authenticated local discovery succeeded.
    LocalInvite(u64, Option<crate::platform::pairing_invite::Invite>),
    CheckDesktopUpdateIfIdle,
    DesktopUpdate(crate::platform::update::Status),
    DesktopRestartCheckpoint(bool),
    LocalPairings(crate::platform::paired_devices::List),
    LocalGatewayControl(Result<muqun_gateway::gateway_control::GatewayControlSnapshot, String>),
    LocalGatewayControlApplied(
        Result<muqun_gateway::gateway_control::GatewayControlOutcome, String>,
    ),
    LocalPairingRevoked {
        id: String,
        result: Result<(), String>,
    },
    ComputerUnpaired {
        computer: String,
        request: uuid::Uuid,
        result: Result<(), String>,
    },
    LocalGatewayReady,
    LocalGatewayStatus(crate::platform::gateway_bootstrap::Status),
    /// `<config_dir>/config.json` was reloaded from disk (live watch or manual reload).
    UserConfigReloaded {
        config: Option<Box<crate::config::UserConfigFile>>,
        broken: Option<String>,
        recovered: bool,
        toast_error: Option<String>,
        manual: bool,
    },
}

/// What a content search came back with.
#[derive(Debug, Clone)]
pub enum SearchOutcome {
    Page(crate::hub::SearchPage),
    /// No index behind this hub: the "In messages" group stays hidden.
    Unsupported,
    Failed,
}

#[derive(Debug, Clone)]
pub enum Update {
    Orchestration {
        computer: String,
        ticket: u64,
        result: Result<serde_json::Value, crate::hub::OrchestrationError>,
    },
    Computer {
        computer: String,
        generation: u64,
        updates: Vec<Update>,
    },
    SessionOpenFailed {
        asid: String,
        message: String,
    },
    Agents(Vec<AgentDiscoveryInfo>),
    /// One agent's session list, replacing what was listed for it.
    AgentSessions {
        agent: String,
        sessions: Vec<AgentSessionInfo>,
    },
    SessionCreated(Box<AgentSessionInfo>, Option<u64>),
    /// The session was deleted locally; drop it from the list and clear if open.
    SessionGone(String),
    Snapshot(Box<AgentSessionSnapshot>),
    Event(Box<AgentDomainEvent>),
    Error(UiError),
    Projects {
        agent: String,
        projects: Vec<AgentProject>,
    },
    Completions {
        prefix: String,
        entries: Vec<DirectoryEntry>,
    },
    Ui(UiAction),
    /// A computer pairing request response.
    ComputerPairingRequested {
        attempt: u64,
        url: String,
        result: Result<crate::platform::pairing::PairingOffer, String>,
    },
    ComputerPairingOutcome {
        attempt: u64,
        url: String,
        result: Result<crate::platform::pairing::ClaimedToken, String>,
    },
    /// A read-only snapshot for a detail sheet (`Command::ReadDetail`), or
    /// why it could not be read.
    Detail {
        asid: String,
        result: Result<Box<AgentSessionSnapshot>, String>,
    },
    /// One remote file fetched over the remote computer's Gateway.
    RemoteFileLoaded {
        computer: String,
        path: String,
        result: Result<crate::hub::RemoteFile, String>,
    },
    /// One linked computer's answer to `Command::LocateFile`.
    FileProbed {
        attempt: u64,
        computer: String,
        probe: crate::hub::FileProbe,
    },
    /// Where a `Command::LoadComputerPicture` ended.
    ComputerPicture {
        key: crate::model::media::PictureKey,
        picture: crate::model::media::Picture,
    },
    /// A file read from a named linked computer (`Command::ReadComputerFile`).
    ComputerFileLoaded {
        computer: String,
        path: String,
        result: Result<crate::hub::RemoteFile, crate::hub::FileProbe>,
    },
    /// An agent's account rate windows as the gateway words them (`None`:
    /// the agent has none to show).
    AccountLimits {
        agent: String,
        limits: Option<serde_json::Value>,
    },
    /// An older page of a session's history, oldest first. `exhausted`:
    /// the agent has nothing older.
    /// A gateway picture landed in the media cache: draw it.
    MediaReady,
    Earlier {
        asid: String,
        items: Vec<muqun_gateway::agents::TimelineItem>,
        exhausted: bool,
    },
    /// The composer's, applied by `ui/composer/state.rs` on the main thread.
    Composer(Box<super::compose::ComposerUpdate>),
    /// Themes, applied by `ui/themes.rs` on the main thread.
    Theme(Box<crate::theme::service::ThemeUpdate>),
    /// Session folders resolved to their projects (`projects.rs`).
    Directories(Vec<(String, super::projects::DirInfo)>),
    /// One agent's own project list, for the sidebar's projects.
    KnownProjects {
        agent: String,
        projects: Vec<AgentProject>,
    },
    /// The open session's working-tree change count.
    Diff(super::types::DiffStat),
    /// A single file's unified git patch fetched on demand for the diff viewer.
    DiffFilePatch {
        asid: String,
        file: super::types::DiffFile,
    },
    /// What the desktop keeps on disk, by folder (`Command::ScanStorage`).
    Storage(crate::model::storage::StorageReport),
    /// The link to the gateway went down (why) or came back (`None`).
    HubLink(Option<String>),
    /// The answer to `Command::Search` `generation`.
    Search {
        generation: u64,
        outcome: SearchOutcome,
    },
    /// The delegated task list, replacing the last, with the folder a new
    /// task would run in.
    Tasks {
        rows: Vec<crate::hub::TaskRow>,
        default_cwd: Option<String>,
    },
    /// The task list could not be read (why); the last list stays.
    TasksFailed(String),
    /// A task's state history (`Command::TaskHistory`).
    TaskHistory {
        id: String,
        steps: Vec<crate::hub::TaskStep>,
    },
    /// The sessions below `asid`, newest first, replacing the last read.
    Descendants {
        asid: String,
        sessions: Vec<AgentSessionInfo>,
    },
    /// Remembered "always allow" decisions for the open session's project.
    SavedPermissions {
        asid: String,
        items: Vec<crate::hub::SavedPermission>,
    },
    /// Background shells for the open session's agent/folder.
    Shells(Vec<crate::hub::ShellRow>),
    /// Worktrees under the open session's project folder.
    Worktrees(Vec<crate::hub::WorktreeRow>),
    /// Git workbench overview + changed files loaded for `asid`.
    VcsOverviewLoaded {
        asid: String,
        overview: Result<crate::hub::GitRepoOverview, String>,
        files: Result<crate::hub::GitChangedFiles, String>,
    },
    /// One page of recent commits loaded for `asid`.
    VcsCommitsLoaded {
        asid: String,
        append: bool,
        result: Result<crate::hub::GitCommitsPage, String>,
    },
    /// One page of Pull Requests loaded for `asid`.
    VcsPrsLoaded {
        asid: String,
        state: String,
        author: String,
        append: bool,
        result: Result<crate::hub::GitPrsPage, String>,
    },
    /// Result of a Git mutation (`commit`, `push`, `pull`, `fetch`, `checkout`, `stage`, `unstage`, `discard`).
    VcsActionResult {
        asid: String,
        action: String,
        result: Result<String, String>,
    },
    /// Where this desktop's sessions run, applied by the drain to a binding.
    HubMode(crate::hub::HubMode),
    /// Status of checking or updating the connected Muqun Gateway.
    #[allow(clippy::enum_variant_names)]
    GatewayUpdate(crate::platform::update::GatewayStatus),
    /// A session wants the owner, or finished (`model/notify.rs`): the UI
    /// raises a system notification unless that session is on screen.
    FleetAttention(Box<super::fleet_attention::Change>),
    FleetAttentionUnavailable(String),
    /// Background session inventory for one computer in the fleet, used to keep
    /// the sidebar's "All computers" and per-computer scopes populated without
    /// switching the active workspace hub.
    FleetSessions {
        computer: String,
        sessions: Vec<AgentSessionInfo>,
    },
    /// Dictation's progress (`model/voice.rs`).
    Voice(super::voice::VoiceEvent),
    /// Probed status of the plugin runtime (`bun`).
    Runtimes(Vec<muqun_gateway::platform::runtimes::RuntimeStatus>),
    PluginPackageProgress(uuid::Uuid, crate::plugin::packages::PackageStage),
    PluginPackage(uuid::Uuid, uuid::Uuid, Result<String, String>),
    /// Outcome of installing or updating a managed runtime.
    RuntimeInstalled {
        event: uuid::Uuid,
        kind: muqun_gateway::platform::runtimes::RuntimeKind,
        result: Result<muqun_gateway::platform::runtimes::RuntimeStatus, String>,
    },
    /// Baseline git commit map captured asynchronously for an MAO run.
    MaoBaselineCaptured {
        run_id: String,
        base_commit: Option<String>,
        base_commits: std::collections::BTreeMap<String, String>,
    },
    /// Prepared diff/context summary ready to dispatch to the MAO reviewer session.
    MaoReviewReady {
        run_id: String,
        diff_summary: String,
        files: Vec<(String, usize, usize)>,
    },
    /// Built-in Muqun MCP server + upstream MCP Hub servers loaded from Gateway.
    /// The gateway's agent settings, as read now.
    AgentSettingsLoaded(Result<crate::hub::AgentSettings, String>),
    /// A change to one agent's settings was answered (then re-read).
    AgentSettingWritten {
        kind: String,
        result: Result<(), String>,
    },
    /// Every agent's configuration, as the gateway stores it now.
    AgentConfigLoaded(Result<crate::hub::AgentConfigs, String>),
    TerminalAccessLoaded(Result<crate::hub::TerminalAccess, String>),
    /// The gateway answered a configuration change (then it is re-read).
    AgentConfigWritten {
        kind: String,
        result: Result<crate::hub::AgentConfigSave, String>,
    },
    McpUpstreamsLoaded {
        result: Result<crate::hub::McpHubSnapshot, crate::hub::McpHubError>,
    },
    /// Upstream MCP server saved (created or updated).
    McpUpstreamSaved {
        id: String,
        result: Result<crate::hub::McpUpstreamView, String>,
    },
    /// Upstream MCP server deleted.
    McpUpstreamDeleted {
        id: String,
        result: Result<(), String>,
    },
    /// Upstream MCP server probed.
    McpUpstreamProbed {
        id: String,
        result: Result<crate::hub::McpUpstreamView, String>,
    },
    /// Live test call to one upstream MCP tool completed.
    McpUpstreamToolCalled {
        id: String,
        tool: String,
        result: Result<crate::hub::McpToolCallResult, String>,
    },
    /// Remote Gateway administrative inspection completed.
    RemoteComputerInspected {
        computer_id: String,
        result: Result<crate::hub::RemoteComputerInspection, String>,
    },
    /// Remote Gateway administrative action completed.
    RemoteComputerAction {
        computer_id: String,
        action: RemoteComputerActionKind,
        result: Result<RemoteActionOutcome, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteComputerActionKind {
    Update { channel: Option<String> },
    Restart,
    Rename,
    SetAcceptDelegations(bool),
    RevokeDevice(String),
    MintPairingCode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteActionOutcome {
    GatewayOp(crate::hub::RemoteGatewayOpResult),
    Renamed(String),
    AcceptDelegations(bool),
    DeviceRevoked(String),
    PairingCode(crate::hub::RemotePairingInvite),
}

impl Update {
    /// A domain event; boxed because it is by far the largest variant.
    pub fn event(event: AgentDomainEvent) -> Self {
        Self::Event(Box::new(event))
    }
}

#[derive(Default)]
struct State {
    pending: Vec<Update>,
    /// (asid, item id) → (index in `pending`, index in that upsert's items).
    upserts: HashMap<(String, String), (usize, usize)>,
    /// The newest `seq` seen per session.
    last_seq: HashMap<String, u64>,
}

pub type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct ComputerUpdates {
    generation: u64,
    states: HashMap<(String, u64), State>,
}

impl ComputerUpdates {
    fn accept(&mut self, origin: (String, u64), update: Update) -> bool {
        self.generation = self.generation.max(origin.1);
        // A delivery already sent to an old connection must still settle its
        // parked draft. Other old reads cannot update the new workspace.
        if origin.1 < self.generation
            && !matches!(&update, Update::SessionCreated(..))
            && !matches!(&update,
            Update::Composer(value) if matches!(**value, super::compose::ComposerUpdate::Submitted { .. }))
        {
            return false;
        }
        self.states.entry(origin).or_default().accept(update)
    }
}

pub struct Inbox {
    state: Mutex<State>,
    computers: Mutex<ComputerUpdates>,
    wake: Mutex<Option<Wake>>,
}

impl Default for Inbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Inbox {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            computers: Mutex::new(ComputerUpdates::default()),
            wake: Mutex::new(None),
        }
    }

    /// What to call after every push. Set once the main thread is ready to
    /// drain; pushes before that simply wait in the queue.
    pub fn set_wake(&self, wake: Wake) {
        *self.wake.lock().unwrap() = Some(wake);
    }

    pub fn push(&self, update: Update) {
        if !matches!(
            update,
            Update::Ui(_)
                | Update::FleetAttention(_)
                | Update::FleetAttentionUnavailable(_)
                | Update::FleetSessions { .. }
                | Update::Theme(_)
                | Update::Voice(_)
                | Update::Storage(_)
                | Update::Runtimes(_)
                | Update::PluginPackageProgress(..)
                | Update::PluginPackage(..)
                | Update::RuntimeInstalled { .. }
                | Update::ComputerPairingRequested { .. }
                | Update::ComputerPairingOutcome { .. }
                | Update::RemoteComputerInspected { .. }
                | Update::RemoteComputerAction { .. }
                | Update::FileProbed { .. }
                | Update::ComputerPicture { .. }
                | Update::ComputerFileLoaded { .. }
        ) {
            if let Some(origin) = crate::hub::connection_origin() {
                let kept = self.computers.lock().unwrap().accept(origin, update);
                if kept {
                    self.wake();
                }
                return;
            }
        }
        let kept = {
            let mut state = self.state.lock().unwrap();
            state.accept(update)
        };
        if kept {
            self.wake();
        }
    }

    fn wake(&self) {
        let wake = self.wake.lock().unwrap().clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Everything queued, oldest first.
    pub fn take(&self) -> Vec<Update> {
        let mut state = self.state.lock().unwrap();
        state.upserts.clear();
        let mut pending = std::mem::take(&mut state.pending);
        drop(state);
        let mut computers = self.computers.lock().unwrap();
        for ((computer, generation), state) in computers.states.iter_mut() {
            state.upserts.clear();
            if !state.pending.is_empty() {
                pending.push(Update::Computer {
                    computer: computer.clone(),
                    generation: *generation,
                    updates: std::mem::take(&mut state.pending),
                });
            }
        }
        let generation = computers.generation;
        computers
            .states
            .retain(|(_, epoch), _| *epoch == generation);
        pending.sort_by_key(|update| match update {
            Update::Computer { generation, .. } => *generation,
            _ => 0,
        });
        pending
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.state.lock().unwrap().pending.is_empty()
            && self
                .computers
                .lock()
                .unwrap()
                .states
                .values()
                .all(|state| state.pending.is_empty())
    }
}

impl State {
    /// Queue `update`, coalesced. False when it was dropped as stale or
    /// folded entirely into an earlier entry.
    fn accept(&mut self, update: Update) -> bool {
        match update {
            Update::Snapshot(snapshot) => {
                // The snapshot is the truth as of its `seq`; it also resets a
                // session whose mirror restarted its numbering.
                self.last_seq
                    .insert(snapshot.info.asid.0.clone(), snapshot.seq);
                self.pending.push(Update::Snapshot(snapshot));
                true
            }
            Update::Event(event) => self.accept_event(*event),
            Update::FleetSessions { computer, sessions } => {
                if let Some(existing) = self.pending.iter_mut().find(
                    |u| matches!(u, Update::FleetSessions { computer: c, .. } if c == &computer),
                ) {
                    *existing = Update::FleetSessions { computer, sessions };
                } else {
                    self.pending
                        .push(Update::FleetSessions { computer, sessions });
                }
                true
            }
            other => {
                self.pending.push(other);
                true
            }
        }
    }

    fn accept_event(&mut self, event: AgentDomainEvent) -> bool {
        let seq = event.seq();
        let asid = event.asid().0.clone();
        if seq != 0 {
            let last = self.last_seq.entry(asid.clone()).or_insert(0);
            if seq <= *last {
                return false;
            }
            *last = seq;
        }
        let AgentDomainEvent::TimelineUpsert {
            asid: id,
            items,
            seq,
        } = event
        else {
            self.pending.push(Update::event(event));
            return true;
        };
        let mut fresh = Vec::with_capacity(items.len());
        for item in items {
            match self.upserts.get(&(asid.clone(), item.id.clone())) {
                Some(&(at, index)) => {
                    if let Some(Update::Event(event)) = self.pending.get_mut(at) {
                        if let AgentDomainEvent::TimelineUpsert { items: earlier, .. } =
                            &mut **event
                        {
                            earlier[index] = item;
                        }
                    }
                }
                None => fresh.push(item),
            }
        }
        if fresh.is_empty() {
            return false;
        }
        let at = self.pending.len();
        for (index, item) in fresh.iter().enumerate() {
            self.upserts
                .insert((asid.clone(), item.id.clone()), (at, index));
        }
        self.pending
            .push(Update::event(AgentDomainEvent::TimelineUpsert {
                asid: id,
                items: fresh,
                seq,
            }));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_generations_retire_without_losing_delivered_prompt_receipts() {
        let inbox = Inbox::new();
        let list = || Update::AgentSessions {
            agent: "codex".into(),
            sessions: vec![],
        };
        for generation in 0..128 {
            inbox
                .computers
                .lock()
                .unwrap()
                .accept(("mini".into(), generation), list());
            assert!(!inbox.is_empty());
            assert_eq!(inbox.take().len(), 1);
            assert_eq!(inbox.computers.lock().unwrap().states.len(), 1);
        }
        let mut updates = inbox.computers.lock().unwrap();
        assert!(!updates.accept(("mini".into(), 0), list()));
        let created = serde_json::from_value(serde_json::json!({
            "asid": "created", "agent_id": "codex", "title": "created", "status": "idle",
            "updated_ms": 1
        }))
        .unwrap();
        assert!(updates.accept(
            ("mini".into(), 0),
            Update::SessionCreated(Box::new(created), Some(42))
        ));
        assert!(updates.accept(
            ("mini".into(), 0),
            Update::Composer(Box::new(super::super::compose::ComposerUpdate::Submitted {
                token: 42,
                ok: true
            }))
        ));
        drop(updates);
        let pending = inbox.take();
        assert!(
            matches!(&pending[..], [Update::Computer { generation: 0, updates, .. }]
            if matches!(&updates[..], [Update::SessionCreated(..), Update::Composer(value)] if matches!(**value,
                super::super::compose::ComposerUpdate::Submitted { token: 42, ok: true })))
        );
        assert_eq!(inbox.computers.lock().unwrap().states.len(), 1);
        assert!(inbox.is_empty());
    }

    use muqun_gateway::agents::{
        AgentPart, AgentSessionId, AgentSessionStatus, TimelineItem, TimelineRole,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn item(id: &str, text: &str) -> TimelineItem {
        TimelineItem {
            id: id.into(),
            message_id: "msg_1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text: text.into() },
            seq: 0,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn upsert(asid: &str, seq: u64, items: Vec<TimelineItem>) -> Update {
        Update::event(AgentDomainEvent::TimelineUpsert {
            asid: AgentSessionId(asid.into()),
            items,
            seq,
        })
    }

    fn texts(update: &Update) -> Vec<String> {
        match update {
            Update::Event(event) => match &**event {
                AgentDomainEvent::TimelineUpsert { items, .. } => items
                    .iter()
                    .map(|i| match &i.part {
                        AgentPart::Text { text } => format!("{}={text}", i.id),
                        _ => unreachable!(),
                    })
                    .collect(),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_burst_of_deltas_for_one_item_delivers_only_the_newest_in_place() {
        let inbox = Inbox::new();
        inbox.push(upsert("s", 1, vec![item("a", "H")]));
        inbox.push(upsert("s", 2, vec![item("b", "x")]));
        inbox.push(upsert("s", 3, vec![item("a", "He")]));
        inbox.push(upsert("s", 4, vec![item("a", "Hel"), item("c", "y")]));
        let batch = inbox.take();
        assert_eq!(batch.len(), 3, "the folded upsert adds no entry");
        assert_eq!(texts(&batch[0]), ["a=Hel"]);
        assert_eq!(texts(&batch[1]), ["b=x"]);
        assert_eq!(texts(&batch[2]), ["c=y"]);
        assert!(inbox.is_empty());
    }

    #[test]
    fn coalescing_is_per_batch_and_per_session() {
        let inbox = Inbox::new();
        inbox.push(upsert("s", 1, vec![item("a", "1")]));
        inbox.push(upsert("t", 1, vec![item("a", "other")]));
        assert_eq!(inbox.take().len(), 2, "same id, different sessions");
        inbox.push(upsert("s", 2, vec![item("a", "2")]));
        let batch = inbox.take();
        assert_eq!(texts(&batch[0]), ["a=2"], "a new batch starts fresh");
    }

    #[test]
    fn stale_and_replayed_events_are_dropped() {
        let inbox = Inbox::new();
        let status = |seq| {
            Update::event(AgentDomainEvent::StatusChanged {
                asid: AgentSessionId("s".into()),
                status: AgentSessionStatus::Busy,
                error: None,
                seq,
            })
        };
        inbox.push(status(5));
        inbox.push(status(5));
        inbox.push(status(4));
        inbox.push(status(6));
        assert_eq!(inbox.take().len(), 2);
    }

    #[test]
    fn a_snapshot_marks_everything_up_to_its_seq_as_seen() {
        let inbox = Inbox::new();
        let snapshot = AgentSessionSnapshot {
            info: serde_json::from_value(serde_json::json!({
                "asid": "s", "title": "t", "status": "idle", "updated_ms": 1
            }))
            .unwrap(),
            timeline: vec![],
            permissions: vec![],
            forms: vec![],
            inbox: vec![],
            seq: 10,
        };
        inbox.push(Update::Snapshot(Box::new(snapshot)));
        inbox.push(upsert("s", 9, vec![item("a", "old")]));
        inbox.push(upsert("s", 11, vec![item("a", "new")]));
        let batch = inbox.take();
        assert_eq!(batch.len(), 2);
        assert_eq!(texts(&batch[1]), ["a=new"]);
    }

    #[test]
    fn unsequenced_events_always_pass_and_every_kept_push_wakes() {
        let inbox = Inbox::new();
        let woken = Arc::new(AtomicUsize::new(0));
        let counter = woken.clone();
        inbox.set_wake(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let resync = || {
            Update::event(AgentDomainEvent::Resync {
                asid: AgentSessionId(String::new()),
                reason: "lagged".into(),
            })
        };
        inbox.push(resync());
        inbox.push(resync());
        inbox.push(upsert("s", 1, vec![item("a", "1")]));
        inbox.push(upsert("s", 1, vec![item("a", "dup")]));
        assert_eq!(inbox.take().len(), 3);
        assert_eq!(
            woken.load(Ordering::SeqCst),
            3,
            "a dropped push does not wake"
        );
    }
}
