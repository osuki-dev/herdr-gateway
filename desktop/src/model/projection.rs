//! The core side of the boundary: runs on the tokio runtime, turns
//! [`Command`]s into hub calls and hub events into inbox [`Update`]s.
//!
//! Nothing here touches Blinc except through the inbox's wake-up.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use muqun_gateway::agents::ports::AgentError;
use muqun_gateway::agents::{AgentDomainEvent, AgentSessionId, SessionQuery};
use tokio::sync::{broadcast, watch};

use super::commands::{Command, CommandReceiver};
use super::compose::{self, ComposeCommand, ComposerUpdate, Deliver, Target};
use super::inbox::{Inbox, SearchOutcome, UiAction, UiError, Update};
use super::types::{DiffStat, SESSION_LIST_LIMIT};
use crate::config::{ConfigEdit, DesktopConfig, SaveTargets, SplitPaths};
use crate::hub::{DynamicHub, HubError, SessionHub, TaskHubEvent};

/// How long the typed prefix must stand still before folders are listed.
const COMPLETION_DEBOUNCE: Duration = Duration::from_millis(150);
/// The quiet after the last keystroke before the sidebar searches message content.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
/// How long the configuration must stand still before it is written.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// One agent's session list, at most.
/// Local agents answer in milliseconds; a hung adapter must not hold the
/// sidebar forever, while busy RPC adapters (e.g. Codex running subagents)
/// may legitimately take > 6 s to project titles.
const LIST_TIMEOUT: Duration = Duration::from_secs(6);
/// How long one linked computer has to say whether it has a file.
const FILE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a timeline picture from another computer may take to arrive.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeline pictures fetched from one computer at once.
const PICTURES_PER_COMPUTER: usize = 2;

/// The fetch slots of `computer`'s timeline pictures, shared by a remote
/// session's pictures and another computer's pictures in a local session.
fn picture_slots(computer: &str) -> Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>> =
        std::sync::OnceLock::new();
    SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(computer.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(PICTURES_PER_COMPUTER)))
        .clone()
}

/// Whether the file a gateway resolved `reference` to is that file in that
/// folder: the resolved path ends with the reference (or, for `~/…`, with
/// what follows `~`), and the reference has no `.`/`..` step.
fn resolves_in_place(reference: &str, resolved: &str) -> bool {
    let tail = reference.strip_prefix('~').unwrap_or(reference);
    let stepped = std::path::Path::new(tail).components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    });
    !stepped && tail.starts_with('/') && resolved.ends_with(tail)
}

/// The picture at `path` from the first of `hubs` that has it, into the
/// media cache. Each computer is asked in turn, one fetch slot at a time.
async fn load_computer_picture(
    path: &str,
    hubs: Vec<(String, Option<Arc<crate::hub::RemoteHub>>)>,
) -> super::media::Picture {
    use super::media::Picture;
    use crate::hub::FileProbe;
    let mut unreachable = false;
    let mut refused = None;
    for (computer, hub) in hubs {
        let Some(hub) = hub else {
            refused.get_or_insert(FileProbe::NotPaired);
            continue;
        };
        let slots = picture_slots(&computer);
        let Ok(_slot) = slots.acquire().await else {
            continue;
        };
        let fetched = tokio::time::timeout(PICTURE_TIMEOUT, async {
            let asset = hub.present_file(&computer, path).await?;
            // The gateway names the file it resolved: it must be the one
            // referred to, not somewhere a link or `..` led.
            if asset
                .path
                .as_deref()
                .is_some_and(|resolved| !resolves_in_place(path, resolved))
            {
                return Err(FileProbe::Refused);
            }
            let max = super::media::COMPUTER_PICTURE_MAX;
            if asset.size.is_some_and(|size| size > max) {
                return Err(FileProbe::TooLarge);
            }
            if let Some(file) = asset
                .size
                .and_then(|size| super::media::cached_computer_picture(&computer, path, size))
            {
                return Ok(file);
            }
            // A size the gateway did not give is unknown: the read itself
            // stops at the limit.
            let bytes = hub.asset_bytes_within(&asset.id, Some(max)).await?;
            if !super::media::sniffs_as_named(path, &bytes) {
                return Err(FileProbe::Refused);
            }
            let size = asset.size.unwrap_or(bytes.len() as u64);
            super::media::store_computer_picture(&computer, path, size, &bytes)
                .ok_or(FileProbe::Busy)
        })
        .await
        .unwrap_or(Err(FileProbe::Unreachable));
        match fetched {
            Ok(file) => return Picture::Ready { computer, file },
            Err(FileProbe::TooLarge) => return Picture::TooLarge { computer },
            // Not a picture, or not the file referred to: dropped unseen.
            Err(FileProbe::Refused) => return Picture::Refused,
            Err(FileProbe::Missing) => {}
            Err(FileProbe::Unreachable | FileProbe::Busy) => unreachable = true,
            Err(other) => {
                refused.get_or_insert(other);
            }
        }
    }
    match (unreachable, refused) {
        (true, _) => Picture::Unreachable,
        (false, Some(probe)) => Picture::Unavailable(probe),
        (false, None) => Picture::Missing,
    }
}
const SESSION_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_LIST_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// How long after startup newly attached agents are looked for: the gateway
/// probes cold agents for up to `DISCOVERY_TIMEOUT` (60 s).
const WATCH_AGENTS_FOR: Duration = Duration::from_secs(90);
const ATTACH_POLL: Duration = Duration::from_secs(2);
const DISCOVERY_POLL: Duration = Duration::from_secs(5);
/// How often the open session is marked read again while it stays open.
const VIEW_HEARTBEAT: Duration = Duration::from_secs(30);

struct StoreState {
    config: DesktopConfig,
    dirty: SaveTargets,
    user_config_broken: Option<String>,
    user_config_digest: Option<[u8; 32]>,
    last_reported_error: Option<String>,
}

/// The 3-file configuration store (`config.json`, `ui-state.json`,
/// `computers.json`), shared by the core side, the live watcher, and the
/// final flush at exit.
pub struct ConfigStore {
    paths: SplitPaths,
    writes: Mutex<()>,
    state: Mutex<StoreState>,
}

impl ConfigStore {
    pub fn open(config_dir: &Path, state_dir: &Path) -> Arc<Self> {
        let paths = SplitPaths::new(config_dir, state_dir);
        let loaded = crate::config::open_split(config_dir, state_dir);
        Arc::new(Self {
            paths,
            writes: Mutex::new(()),
            state: Mutex::new(StoreState {
                config: loaded.config,
                dirty: SaveTargets::NONE,
                last_reported_error: loaded.user_config_broken.clone(),
                user_config_broken: loaded.user_config_broken,
                user_config_digest: loaded.user_config_digest,
            }),
        })
    }

    #[cfg(test)]
    pub fn new(path: PathBuf, config: DesktopConfig) -> Arc<Self> {
        Arc::new(Self {
            paths: SplitPaths::from_single_path(path),
            writes: Mutex::new(()),
            state: Mutex::new(StoreState {
                config,
                dirty: SaveTargets::NONE,
                user_config_broken: None,
                user_config_digest: None,
                last_reported_error: None,
            }),
        })
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.paths.user_config
    }

    pub fn user_config_path(&self) -> &Path {
        &self.paths.user_config
    }

    #[allow(dead_code)]
    pub fn ui_state_path(&self) -> &Path {
        &self.paths.ui_state
    }

    #[allow(dead_code)]
    pub fn computers_path(&self) -> &Path {
        &self.paths.computers
    }

    pub fn user_config_broken(&self) -> Option<String> {
        self.state.lock().unwrap().user_config_broken.clone()
    }

    pub fn get(&self) -> DesktopConfig {
        self.state.lock().unwrap().config.clone()
    }

    /// Background connection maintenance does not need to clone drafts or UI state.
    pub(super) fn computer_profiles(&self) -> HashMap<String, crate::config::ComputerProfile> {
        self.state.lock().unwrap().config.computers.clone()
    }

    /// Apply a [`ConfigEdit`] in memory and mark only its affected file(s) dirty.
    pub fn apply_edit(&self, edit: ConfigEdit) {
        let targets = edit.save_targets();
        self.change_targets(targets, |config| config.apply(edit));
    }

    /// Change the configuration in memory and mark all files dirty.
    #[allow(dead_code)]
    pub fn change(&self, change: impl FnOnce(&mut DesktopConfig)) {
        self.change_targets(SaveTargets::ALL, change);
    }

    /// Change the configuration in memory and mark only `targets` dirty.
    pub fn change_targets(&self, targets: SaveTargets, change: impl FnOnce(&mut DesktopConfig)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state.config);
        state.dirty |= targets;
    }

    /// Write dirtied config file(s) to disk. Blocks on disk: call off async
    /// threads (or at exit).
    pub fn flush(&self) {
        if let Err(err) = self.flush_checked() {
            tracing::warn!("{err:#}");
        }
    }

    fn flush_checked(&self) -> anyhow::Result<()> {
        let _write = self.writes.lock().unwrap();
        let (dirty, broken, snapshot) = {
            let mut state = self.state.lock().unwrap();
            let dirty = state.dirty;
            if dirty.is_empty() {
                return Ok(());
            }
            state.dirty = SaveTargets::NONE;
            (
                dirty,
                state.user_config_broken.is_some(),
                state.config.clone(),
            )
        };
        let (user_cfg, ui_state, creds) = snapshot.to_parts();
        let mut failed = SaveTargets::NONE;
        let mut first_err: Option<anyhow::Error> = None;

        if dirty.contains(SaveTargets::USER_CONFIG) {
            if broken {
                tracing::debug!(
                    path = %self.paths.user_config.display(),
                    "skipping config.json write while user config has a syntax error"
                );
            } else {
                match user_cfg.save(&self.paths.user_config) {
                    Ok(bytes) => {
                        self.state.lock().unwrap().user_config_digest =
                            Some(crate::config::sha256_bytes(&bytes));
                    }
                    Err(err) => {
                        failed |= SaveTargets::USER_CONFIG;
                        first_err.get_or_insert(err);
                    }
                }
            }
        }

        if dirty.contains(SaveTargets::UI_STATE) {
            if let Err(err) = ui_state.save(&self.paths.ui_state) {
                failed |= SaveTargets::UI_STATE;
                first_err.get_or_insert(err);
            }
        }

        if dirty.contains(SaveTargets::COMPUTERS) {
            if let Err(err) = creds.save(&self.paths.computers) {
                failed |= SaveTargets::COMPUTERS;
                first_err.get_or_insert(err);
            }
        }

        if !failed.is_empty() {
            self.state.lock().unwrap().dirty |= failed;
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Check `<config_dir>/config.json` for external edits; returns `Some` only
    /// on a valid content change, recovery, or newly changed syntax error.
    pub fn poll_user_config(&self) -> Option<UiAction> {
        self.reload_user_config_inner(false)
    }

    /// Force-read and parse `<config_dir>/config.json` from disk.
    pub fn reload_user_config(&self) -> Option<UiAction> {
        self.reload_user_config_inner(true)
    }

    fn reload_user_config_inner(&self, force: bool) -> Option<UiAction> {
        let _write = self.writes.lock().unwrap();
        let read = crate::config::read_bounded_file(
            &self.paths.user_config,
            crate::config::MAX_USER_CONFIG_BYTES,
        );
        match read {
            Ok(None) => {
                if !force {
                    return None;
                }
                let bytes = crate::config::DEFAULT_USER_CONFIG_TEMPLATE.as_bytes();
                let _ = crate::platform::write_private_atomic(&self.paths.user_config, bytes);
                let digest = crate::config::sha256_bytes(bytes);
                let user_cfg = crate::config::parse_user_config_bytes(bytes).unwrap_or_default();
                let mut state = self.state.lock().unwrap();
                let recovered = state.user_config_broken.take().is_some();
                state.last_reported_error = None;
                state.user_config_digest = Some(digest);
                state.dirty = state.dirty.without(SaveTargets::USER_CONFIG);
                state.config.apply_user_config(user_cfg.clone());
                Some(UiAction::UserConfigReloaded {
                    config: Some(Box::new(user_cfg)),
                    broken: None,
                    recovered,
                    toast_error: None,
                    manual: true,
                })
            }
            Ok(Some(bytes)) => {
                let digest = crate::config::sha256_bytes(&bytes);
                if !force && self.state.lock().unwrap().user_config_digest == Some(digest) {
                    return None;
                }
                match crate::config::parse_user_config_bytes(&bytes) {
                    Ok(user_cfg) => {
                        let mut state = self.state.lock().unwrap();
                        let recovered = state.user_config_broken.take().is_some();
                        state.last_reported_error = None;
                        state.user_config_digest = Some(digest);
                        state.dirty = state.dirty.without(SaveTargets::USER_CONFIG);
                        state.config.apply_user_config(user_cfg.clone());
                        Some(UiAction::UserConfigReloaded {
                            config: Some(Box::new(user_cfg)),
                            broken: None,
                            recovered,
                            toast_error: None,
                            manual: force,
                        })
                    }
                    Err(err) => {
                        let mut state = self.state.lock().unwrap();
                        state.user_config_broken = Some(err.clone());
                        state.user_config_digest = Some(digest);
                        let changed = state.last_reported_error.as_deref() != Some(err.as_str());
                        if changed || force {
                            state.last_reported_error = Some(err.clone());
                            Some(UiAction::UserConfigReloaded {
                                config: None,
                                broken: Some(err.clone()),
                                recovered: false,
                                toast_error: Some(err),
                                manual: force,
                            })
                        } else {
                            None
                        }
                    }
                }
            }
            Err(err) => {
                let mut state = self.state.lock().unwrap();
                state.user_config_broken = Some(err.clone());
                let changed = state.last_reported_error.as_deref() != Some(err.as_str());
                if changed || force {
                    state.last_reported_error = Some(err.clone());
                    Some(UiAction::UserConfigReloaded {
                        config: None,
                        broken: Some(err.clone()),
                        recovered: false,
                        toast_error: Some(err),
                        manual: force,
                    })
                } else {
                    None
                }
            }
        }
    }
}

/// Poll `<config_dir>/config.json` every 1500 ms for external JSONC edits and
/// push hot-reload updates to the UI inbox.
pub fn watch_user_config(inbox: Arc<Inbox>, store: Arc<ConfigStore>) {
    if let Err(err) = std::thread::Builder::new()
        .name("muqun-config-watch".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(1500));
            if let Some(action) = store.poll_user_config() {
                inbox.push(Update::Ui(action));
            }
        })
    {
        tracing::warn!("could not start config.json watcher: {err}");
    }
}

/// How long all the existence checks of one project list may take together;
/// a folder on a stalled mount is left unmarked rather than held against it.
const EXISTS_BUDGET: Duration = Duration::from_secs(2);

/// Set `missing` on projects whose folder is gone, for agents (and old
/// entries) whose own listing does not say.
async fn mark_missing(projects: &mut [muqun_gateway::agents::AgentProject]) {
    let check = async {
        for project in projects.iter_mut() {
            let path = std::path::Path::new(&project.canonical);
            if !project.missing
                && path.is_absolute()
                && matches!(tokio::fs::try_exists(path).await, Ok(false))
            {
                project.missing = true;
            }
        }
    };
    let _ = tokio::time::timeout(EXISTS_BUDGET, check).await;
}

/// Refreshes asked for within this of the last are folded into it.
const REFRESH_DEDUPE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the UI can show anything of `event`, with `active` the session
/// that is open. Every agent's sessions stream through one channel, and an
/// agent working in a session nobody is looking at sends its timeline many
/// times a second; queueing those would wake the window for nothing. What a
/// listed row shows (title, status, order, a pending approval) always goes
/// through; the rest only for the open session -- its snapshot, read after it
/// became the active one, covers anything dropped before.
fn wanted(
    event: &AgentDomainEvent,
    active: Option<&AgentSessionId>,
    watched: &[AgentSessionId],
) -> bool {
    match event {
        AgentDomainEvent::SessionUpdated { .. }
        | AgentDomainEvent::StatusChanged { .. }
        | AgentDomainEvent::PermissionPending { .. }
        | AgentDomainEvent::PermissionResolved { .. }
        // The Inbox counts every session's open forms.
        | AgentDomainEvent::FormPending { .. }
        | AgentDomainEvent::FormResolved { .. }
        | AgentDomainEvent::Resync { .. } => true,
        other => {
            active.is_some_and(|active| active == other.asid()) || watched.contains(other.asid())
        }
    }
}

/// One kind of re-read that must not pile up: while one runs, any number of
/// further requests fold into a single re-run after it finishes.
#[derive(Default)]
struct Coalesce {
    /// (running, asked again while running)
    state: Mutex<(bool, bool)>,
}

impl Coalesce {
    /// True when the caller should start the work now; false when a run is
    /// in flight and will go once more after it.
    fn begin(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.0 {
            state.1 = true;
            false
        } else {
            state.0 = true;
            true
        }
    }

    /// End a run. True when it was asked for again meanwhile and must run
    /// once more.
    fn again(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if std::mem::take(&mut state.1) {
            true
        } else {
            state.0 = false;
            false
        }
    }
}

/// Mutable read/view bookkeeping belongs to one connection generation.
/// In-flight work may retain an old state, but cannot write the next connection's state.
#[derive(Default)]
struct ConnectionState {
    /// The session the user is looking at, for resyncs.
    active: Mutex<Option<AgentSessionId>>,
    /// Sessions open in split tiles beside the active one: their events
    /// stream too (`Command::WatchSessions`).
    watched: Mutex<Vec<AgentSessionId>>,
    /// Re-reads of the active session's snapshot, after a resync.
    reread: Coalesce,
    /// Re-reads of every agent's list, after a resync.
    relist: Coalesce,
    /// Re-reads of the task list, after a task event.
    retask: Coalesce,
    /// Session folders already resolved to their projects.
    resolved: Mutex<std::collections::HashSet<String>>,
    /// The newest sequence handed to the UI per session, for catching up
    /// after a resync.
    last_seq: Mutex<HashMap<String, u64>>,
    /// Which view-heartbeat task is current; older ones end at their next tick.
    beat: AtomicU64,
    /// Monotonic sequence for background-shell loads so stale responses are dropped.
    shells_seq: AtomicU64,
    /// Monotonic sequence for worktree loads so stale responses are dropped.
    worktrees_seq: AtomicU64,
    /// When the last full refresh started: boot asks from main and from the
    /// window, and a second ask this soon is answered by the first.
    refreshed_at: Mutex<Option<std::time::Instant>>,
    tasks_reading: std::sync::atomic::AtomicBool,
    /// Gateway pictures being fetched into the media cache.
    fetching: Arc<Mutex<std::collections::HashSet<String>>>,
}

struct Core {
    connection: Mutex<crate::hub::ConnectionContext>,
    local_hub: Option<Arc<dyn SessionHub>>,
    fleet: Arc<super::fleet_attention::Fleet>,
    connection_generation: AtomicU64,
    connected: std::sync::atomic::AtomicBool,
    subscriptions: Mutex<Vec<tokio::task::AbortHandle>>,
    hub: Arc<DynamicHub>,
    inbox: Arc<Inbox>,
    config: Arc<ConfigStore>,
    state: Mutex<(u64, Arc<ConnectionState>)>,
    completions: watch::Sender<Option<(crate::hub::ConnectionContext, String)>>,
    /// Bumped on every edit; the saver waits for it to go quiet.
    edits: watch::Sender<u64>,
    /// Monotonic epoch per computer so superseded restart/update pollers exit quietly.
    remote_poll_epochs: Mutex<HashMap<String, u64>>,
}

/// Start the core side. Returns at once; the tasks live as long as the
/// runtime does.
pub fn spawn(
    hub: Arc<DynamicHub>,
    inbox: Arc<Inbox>,
    config: Arc<ConfigStore>,
    commands: CommandReceiver,
    initial_connected: bool,
) {
    let (completions, completion_rx) = watch::channel(None);
    let (edits, edits_rx) = watch::channel(0);
    let computer = match config.get().current_computer.as_str() {
        "" | "self" | "all" => "local".to_string(),
        other => other.to_string(),
    };
    let connection = hub.connection(computer, 0);
    let fleet = Arc::new(super::fleet_attention::Fleet::default());
    fleet.insert(
        if initial_connected {
            connection.computer.clone()
        } else {
            "local".into()
        },
        connection.hub.clone(),
        inbox.clone(),
        &config,
    );
    tokio::spawn(fleet.clone().maintain(config.clone(), inbox.clone()));
    if crate::platform::update::installed_package() {
        let inbox = inbox.clone();
        tokio::spawn(async move {
            // The first tick runs immediately. Skip missed ticks after sleep.
            let mut checks = tokio::time::interval(std::time::Duration::from_secs(6 * 60 * 60));
            checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                checks.tick().await;
                inbox.push(Update::Ui(super::inbox::UiAction::CheckDesktopUpdateIfIdle));
            }
        });
    }
    let core = Arc::new(Core {
        fleet,
        local_hub: (connection.computer == "local" || !initial_connected)
            .then(|| connection.hub.clone()),
        connection: Mutex::new(connection),
        connection_generation: AtomicU64::new(0),
        connected: std::sync::atomic::AtomicBool::new(initial_connected),
        subscriptions: Mutex::new(Vec::new()),
        hub,
        inbox,
        config,
        state: Mutex::new((0, Arc::new(ConnectionState::default()))),
        completions,
        edits,
        remote_poll_epochs: Mutex::new(HashMap::new()),
    });
    if initial_connected {
        core.start_subscriptions();
    }
    tokio::spawn(core.clone().complete_directories(completion_rx));
    tokio::spawn(core.clone().save_config(edits_rx));
    if let Ok(list) = std::env::var("MUQUN_QA_SWITCH") {
        tokio::spawn(core.clone().qa_switch(list));
    }
    tokio::spawn(core.commands(commands));
}

impl Core {
    fn state(&self) -> Arc<ConnectionState> {
        let state = self.state.lock().unwrap();
        match crate::hub::connection_origin() {
            Some((_, generation)) if generation != state.0 => Arc::new(ConnectionState::default()),
            _ => state.1.clone(),
        }
    }

    fn connection_is_current(&self) -> bool {
        crate::hub::connection_origin()
            .is_none_or(|(_, generation)| generation == self.state.lock().unwrap().0)
    }

    fn start_subscriptions(self: &Arc<Self>) {
        let core = self.clone();
        let context = self.connection.lock().unwrap().clone();
        let task = tokio::spawn(context.scope(async move {
            core.inbox.push(Update::HubMode(core.hub.mode()));
            let task_events = async {
                if let Some(events) = core.hub.task_events() {
                    core.clone().task_events(events).await;
                }
            };
            let link_events = async {
                if let Some(mut link) = core.hub.link() {
                    core.inbox
                        .push(Update::HubLink(link.borrow_and_update().clone()));
                    while link.changed().await.is_ok() {
                        core.inbox
                            .push(Update::HubLink(link.borrow_and_update().clone()));
                    }
                }
            };
            tokio::join!(
                core.clone().events(),
                core.clone().watch_agents(),
                task_events,
                link_events
            );
        }));
        self.subscriptions.lock().unwrap().push(task.abort_handle());
    }

    async fn commands(self: Arc<Self>, mut commands: CommandReceiver) {
        // The content search in flight: a newer one cancels it.
        let mut search: Option<tokio::task::AbortHandle> = None;
        while let Some(command) = commands.recv().await {
            let core = self.clone();
            match command {
                Command::Search { generation, query } => {
                    if let Some(stale) = search.take() {
                        stale.abort();
                    }
                    let connection = self.connection.lock().unwrap().clone();
                    let task = tokio::spawn(
                        connection.scope(async move { core.search(generation, query).await }),
                    );
                    search = Some(task.abort_handle());
                }
                Command::CompleteDirectory { prefix } => {
                    let connection = self.connection.lock().unwrap().clone();
                    let _ = self.completions.send(Some((connection, prefix)));
                }
                // In this loop, not a task: edits must apply in the order sent.
                Command::Edit(edit) => self.edit(edit),
                Command::CheckpointForUpdateRestart => {
                    let store = self.config.clone();
                    let saved = tokio::task::spawn_blocking(move || store.flush_checked())
                        .await
                        .is_ok_and(|r| r.is_ok());
                    self.inbox.push(Update::Ui(
                        super::inbox::UiAction::DesktopRestartCheckpoint(saved),
                    ));
                }
                Command::SwitchComputer(target) => {
                    if let Some(stale) = search.take() {
                        stale.abort();
                    }
                    self.clone().switch_computer(target).await;
                }
                command => {
                    let connection = self.connection.lock().unwrap().clone();
                    tokio::spawn(connection.scope(async move { core.run(command).await }));
                }
            }
        }
        tracing::debug!("the UI closed its command channel");
    }

    /// One content search; a first page waits out the typing first.
    async fn search(&self, generation: u64, query: crate::hub::SearchQuery) {
        if !self.connected.load(Ordering::Acquire) {
            self.inbox.push(Update::Search {
                generation,
                outcome: SearchOutcome::Failed,
            });
            return;
        }
        if query.cursor.is_none() {
            tokio::time::sleep(SEARCH_DEBOUNCE).await;
        }
        let outcome = match self.hub.search(&query).await {
            Ok(page) => SearchOutcome::Page(page),
            Err(HubError::Agent(AgentError::Unsupported(_))) => SearchOutcome::Unsupported,
            Err(err) => {
                tracing::debug!(%err, "content search failed");
                SearchOutcome::Failed
            }
        };
        self.inbox.push(Update::Search {
            generation,
            outcome,
        });
    }

    async fn run(self: Arc<Self>, command: Command) {
        if !self.connected.load(Ordering::Acquire)
            && !matches!(
                command,
                Command::SwitchComputer(_)
                    | Command::RefreshFleetSessions(_)
                    | Command::PairComputerRequest { .. }
                    | Command::PairComputerClaim { .. }
                    | Command::PairComputerToken { .. }
                    | Command::Voice(_)
                    | Command::ThemeRefresh
                    | Command::ThemeInstall(_)
                    | Command::ThemeRemove(_)
                    | Command::ThemeApply(..)
                    | Command::ThemeImportFile(_)
                    | Command::ThemeImportUrl(_)
                    | Command::UnpairComputer { .. }
                    | Command::RevokeLocalPairing(_)
                    | Command::ReadLocalInvite(_)
                    | Command::InstallDesktopUpdate(_)
                    | Command::CheckDesktopUpdate
                    | Command::CheckDesktopUpdateFresh
                    | Command::RefreshLocalPairings
                    | Command::RefreshLocalGatewayControl
                    | Command::RunLocalGatewayControl(_)
                    | Command::ScanStorage
                    | Command::ClearStorage
                    | Command::PluginPackage(..)
                    | Command::ProbeRuntimes
                    | Command::InstallManagedRuntime(_)
                    | Command::MaoPrepareReview { .. }
                    | Command::OpenUserConfig
                    | Command::ReloadUserConfig
                    | Command::InspectRemoteComputer { .. }
                    | Command::UpdateRemoteGateway { .. }
                    | Command::RestartRemoteGateway { .. }
                    | Command::RenameRemoteGateway { .. }
                    | Command::SetRemoteAcceptDelegations { .. }
                    | Command::RevokeRemoteDevice { .. }
                    | Command::MintRemotePairingCode { .. }
            )
        {
            if let Command::OpenSession(asid) | Command::OpenTile(asid) = &command {
                self.inbox.push(Update::SessionOpenFailed {
                    asid: asid.0.clone(),
                    message: "Computer connection failed. Select the computer again to reconnect."
                        .into(),
                });
            }
            if let Command::Compose(ComposeCommand::Submit { token, .. }) = command {
                self.inbox
                    .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                        token,
                        ok: false,
                    })));
            }
            if let Command::CheckGatewayUpdate = &command {
                self.inbox.push(Update::GatewayUpdate(
                    crate::platform::update::GatewayStatus::Failed(
                        "Computer is not connected".into(),
                    ),
                ));
            }
            if let Command::InstallGatewayUpdate { version, channel } = &command {
                self.inbox.push(Update::GatewayUpdate(
                    crate::platform::update::GatewayStatus::InstallFailed {
                        version: version.clone(),
                        channel: channel.clone(),
                        error: "Computer is not connected".into(),
                    },
                ));
            }
            return;
        }
        match command {
            Command::Refresh => self.refresh().await,
            Command::RefreshFleetSessions(target) => {
                self.fleet
                    .refresh_sessions(target.as_deref(), self.inbox.clone());
            }
            Command::SwitchComputer(target) => self.switch_computer(target).await,
            Command::PairComputerRequest {
                attempt,
                server_id,
                url,
            } => {
                let result = async {
                    let offer =
                        crate::platform::pairing::request_app_pairing(&url, "Muqun Desktop")
                            .await?;
                    crate::platform::pairing::validate_identity(&server_id, &offer.server_id)?;
                    anyhow::Ok(offer)
                }
                .await
                .map_err(|e| e.to_string());
                self.inbox.push(Update::ComputerPairingRequested {
                    attempt,
                    url,
                    result,
                });
            }
            Command::PairComputerClaim {
                attempt,
                server_id,
                url,
                request_id,
                code,
                transport_required,
            } => {
                let result = async {
                    let claimed = crate::platform::pairing::claim_app_pairing(
                        &url,
                        &request_id,
                        &code,
                        transport_required,
                    )
                    .await?;
                    crate::platform::pairing::validate_identity(&server_id, &claimed.server_id)?;
                    anyhow::Ok(claimed)
                }
                .await
                .map_err(|e| e.to_string());
                self.inbox.push(Update::ComputerPairingOutcome {
                    attempt,
                    url,
                    result,
                });
            }
            Command::PairComputerToken {
                attempt,
                server_id,
                url,
                token,
            } => {
                let result = async {
                    let verified = crate::platform::pairing::verify_token(&url, &token).await?;
                    crate::platform::pairing::validate_identity(&server_id, &verified.server_id)?;
                    anyhow::Ok(verified)
                }
                .await
                .map_err(|e| e.to_string());
                self.inbox.push(Update::ComputerPairingOutcome {
                    attempt,
                    url,
                    result,
                });
            }
            Command::OpenSession(asid) => {
                *self.state().active.lock().unwrap() = Some(asid.clone());
                self.open(&asid).await;
            }
            Command::ReadDetail(asid) => {
                let mut read = match self.hub.peek(&asid).await {
                    Ok(Some(snapshot)) => Ok(snapshot),
                    _ => self.hub.snapshot(&asid).await,
                };
                if let Ok(ref mut snapshot) = read {
                    self.ready_rows(&mut snapshot.timeline);
                }
                self.inbox.push(Update::Detail {
                    asid: asid.0,
                    result: read.map(Box::new).map_err(|err| err.to_string()),
                });
            }
            Command::ReadRemoteFile {
                asid,
                computer,
                path,
            } => {
                let result = self
                    .hub
                    .read_file(&asid, &path)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::RemoteFileLoaded {
                    computer,
                    path,
                    result,
                });
            }
            Command::LocateFile {
                attempt,
                path,
                computers,
            } => {
                // Every computer at once, each within its own short wait: one
                // that is asleep never holds up the others' answers.
                for computer in computers {
                    let hub = self.remote_gateway_for(&computer);
                    let (inbox, path) = (self.inbox.clone(), path.clone());
                    tokio::spawn(async move {
                        let probe = match hub {
                            Ok(hub) => tokio::time::timeout(
                                FILE_PROBE_TIMEOUT,
                                hub.probe_file(&computer, &path),
                            )
                            .await
                            .unwrap_or(crate::hub::FileProbe::Unreachable),
                            Err(_) => crate::hub::FileProbe::NotPaired,
                        };
                        inbox.push(Update::FileProbed {
                            attempt,
                            computer,
                            probe,
                        });
                    });
                }
            }
            Command::LoadComputerPicture(key) => {
                let hubs: Vec<_> = key
                    .computers
                    .iter()
                    .map(|c| (c.clone(), self.remote_gateway_for(c).ok()))
                    .collect();
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    let picture = load_computer_picture(&key.path, hubs).await;
                    inbox.push(Update::ComputerPicture { key, picture });
                });
            }
            Command::ReadComputerFile { computer, path } => {
                let result = match self.remote_gateway_for(&computer) {
                    Ok(hub) => hub.read_presented_file(&computer, &path).await,
                    Err(_) => Err(crate::hub::FileProbe::NotPaired),
                };
                self.inbox.push(Update::ComputerFileLoaded {
                    computer,
                    path,
                    result,
                });
            }
            Command::LoadAccountLimits { agent, refresh } => {
                let limits = match self.hub.account_limits(&agent, refresh).await {
                    Ok(limits) => Some(limits),
                    Err(err) => {
                        tracing::debug!(%agent, %err, "account limits unavailable");
                        None
                    }
                };
                self.inbox.push(Update::AccountLimits { agent, limits });
            }
            Command::OpenTile(asid) => {
                {
                    let state = self.state();
                    let mut watched = state.watched.lock().unwrap();
                    if !watched.contains(&asid) {
                        watched.push(asid.clone());
                    }
                }
                self.open(&asid).await;
            }
            Command::FocusSession(asid) => {
                *self.state().active.lock().unwrap() = Some(asid.clone());
                self.watch_viewed(&asid);
                crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
            }
            Command::WatchSessions(asids) => {
                *self.state().watched.lock().unwrap() = asids;
            }
            Command::CreateSession { agent, cwd } => match self.hub.create(&agent, &cwd).await {
                Ok(info) => {
                    self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                    self.inbox
                        .push(Update::SessionCreated(Box::new(info), None));
                    self.config.change_targets(SaveTargets::UI_STATE, |config| {
                        config.general.last_agent = Some(agent.clone());
                        if crate::hub::connection_origin()
                            .is_none_or(|(computer, _)| computer == "local")
                        {
                            config.general.last_cwd.insert(agent, cwd);
                        }
                    });
                    self.edited();
                }
                Err(err) => self.fail(err),
            },
            Command::SendPrompt { asid, text } => {
                if let Err(err) = self.hub.prompt(&asid, &text).await {
                    self.fail(err);
                }
            }
            // Taken by the command loop, which cancels a stale one.
            Command::Search { .. } => {}
            Command::Interrupt(asid) => {
                if let Err(err) = self.hub.interrupt(&asid).await {
                    self.fail(err);
                }
            }
            Command::ReplyPermission { asid, id, decision } => {
                if let Err(err) = self.hub.reply_permission(&asid, &id, decision).await {
                    self.fail(err);
                }
            }
            Command::LoadEarlier(asid) => match self.hub.earlier(&asid).await {
                Ok(mut items) => {
                    self.ready_rows(&mut items);
                    let exhausted = items.is_empty();
                    tracing::debug!(asid = %asid.0, rows = items.len(), "older history page");
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items,
                        exhausted,
                    });
                }
                Err(HubError::Agent(AgentError::HistoryCursorLost)) => {
                    // The cursor went with the snapshot it belonged to:
                    // read the session again, then page on from there.
                    // Re-read, never prepare: preparing a terminal-held ACP
                    // session starts another transcript follower (see
                    // `resync`); the hub falls back to the session service
                    // only when the mirror no longer holds the session.
                    tracing::info!(asid = %asid.0, "history cursor lost; reading the session again");
                    match self.hub.snapshot(&asid).await {
                        Ok(snapshot) => self.push_snapshot(snapshot),
                        Err(err) => tracing::debug!(%err, "re-read after a lost cursor failed"),
                    }
                    // Answer the request all the same: the list is waiting on
                    // it, and asks again after a pause.
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items: Vec::new(),
                        exhausted: false,
                    });
                }
                Err(HubError::Agent(AgentError::Unsupported(_))) => {
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items: Vec::new(),
                        exhausted: true,
                    });
                }
                Err(err) => {
                    // Leave the session pageable; the next approach to the
                    // top asks again.
                    tracing::warn!(asid = %asid.0, %err, "older history unavailable");
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items: Vec::new(),
                        exhausted: false,
                    });
                }
            },
            Command::OpenDiff { asid, file } => match file {
                Some(path) => {
                    self.inbox
                        .push(Update::Ui(super::inbox::UiAction::OpenDiffFile {
                            asid: asid.0.clone(),
                            path: path.clone(),
                        }));
                    crate::hub::spawn_connected(self.clone().open_diff_file(asid, path));
                }
                None => {
                    self.inbox
                        .push(Update::Ui(super::inbox::UiAction::ToggleDiffPanel));
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            },
            Command::RefreshDiff(asid) => {
                crate::hub::spawn_connected(self.clone().diff(asid));
            }
            Command::StageRevert { asid, message_id } => {
                if let Err(err) = self.hub.stage_revert(&asid, &message_id, true).await {
                    self.fail(err);
                }
            }
            Command::CommitRevert { asid } => {
                if let Err(err) = self.hub.commit_revert(&asid).await {
                    self.fail(err);
                }
            }
            Command::ClearRevert { asid } => {
                if let Err(err) = self.hub.clear_revert(&asid).await {
                    self.fail(err);
                }
            }
            Command::CompactSession { asid } => {
                if let Err(err) = self.hub.compact(&asid, None).await {
                    self.fail(err);
                }
            }
            Command::ReplyForm { asid, id, answers } => {
                if let Err(err) = self.hub.reply_form(&asid, &id, answers).await {
                    self.fail(err);
                }
            }
            Command::LoadProjects { agent } => match self.hub.projects(&agent).await {
                Ok(mut projects) => {
                    if crate::hub::is_local_connection() {
                        mark_missing(&mut projects).await;
                    }
                    self.inbox.push(Update::Projects { agent, projects })
                }
                Err(err) => tracing::debug!(%err, "project list unavailable"),
            },
            Command::Compose(command) => self.compose(command).await,
            command @ (Command::ThemeRefresh
            | Command::ThemeInstall(_)
            | Command::ThemeRemove(_)
            | Command::ThemeApply(..)
            | Command::ThemeImportFile(_)
            | Command::ThemeImportUrl(_)) => {
                crate::theme::service::run(command, self.inbox.clone(), self.config.clone()).await;
            }
            Command::RenameSession { asid, title } => {
                let title = title.trim().to_string();
                if title.is_empty() {
                    return;
                }
                match self.hub.rename(&asid, &title).await {
                    Ok(()) => match self.hub.snapshot(&asid).await {
                        Ok(mut snapshot) => {
                            snapshot.info.title = title;
                            self.inbox
                                .push(Update::event(AgentDomainEvent::SessionUpdated {
                                    asid: asid.clone(),
                                    info: Box::new(snapshot.info),
                                    seq: 0,
                                }));
                        }
                        Err(_) => {
                            // Still refresh lists so the new title shows up.
                            self.refresh().await;
                        }
                    },
                    Err(err) => self.fail(err),
                }
            }
            Command::DeleteSession(asid) => match self.hub.delete(&asid).await {
                Ok(()) => {
                    if self
                        .state()
                        .active
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|a| a == &asid)
                    {
                        *self.state().active.lock().unwrap() = None;
                    }
                    self.inbox.push(Update::SessionGone(asid.0));
                }
                Err(err) => self.fail(err),
            },
            Command::ForkSession { asid, message_id } => {
                match self.hub.fork(&asid, message_id.as_deref()).await {
                    Ok(info) => {
                        self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                        self.inbox
                            .push(Update::SessionCreated(Box::new(info), None));
                    }
                    Err(err) => self.fail(err),
                }
            }
            Command::LoadDescendants { asid } => self.descendants(asid).await,
            Command::LoadSavedPermissions { asid } => self.saved_permissions(asid).await,
            Command::ForgetSavedPermission { asid, id } => {
                match self.hub.forget_saved_permission(&asid, &id).await {
                    Ok(()) => self.saved_permissions(asid).await,
                    Err(err) => self.fail(err),
                }
            }
            Command::LoadShells { agent, directory } => {
                self.load_shells(agent, directory).await;
            }
            Command::KillShell {
                agent,
                id,
                directory,
            } => match self.hub.kill_shell(&agent, &id).await {
                Ok(()) => self.load_shells(agent, directory).await,
                Err(err) => self.fail(err),
            },
            Command::BackgroundSession { asid } => {
                if let Err(err) = self.hub.background_session(&asid).await {
                    self.fail(err);
                }
            }
            Command::LoadWorktrees { agent, directory } => {
                self.load_worktrees(agent, directory).await;
            }
            Command::RemoveWorktree {
                agent,
                project,
                worktree,
            } => match self
                .hub
                .remove_worktree(&agent, &project, &worktree, false)
                .await
            {
                Ok(()) => self.load_worktrees(agent, project).await,
                Err(err) => self.fail(err),
            },
            Command::RefreshWorktrees { agent, directory } => {
                match self.hub.refresh_worktrees(&agent, &directory).await {
                    Ok(()) => self.load_worktrees(agent, directory).await,
                    Err(err) => self.fail(err),
                }
            }
            Command::VcsLoadOverview { asid, mode } => {
                self.load_vcs_overview(asid, mode).await;
            }
            Command::VcsStage {
                asid,
                paths,
                all,
                mode,
            } => {
                let res = self
                    .hub
                    .vcs_stage(&asid, &paths, all)
                    .await
                    .map(|()| "Staged changes".to_string())
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "stage".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsUnstage {
                asid,
                paths,
                all,
                mode,
            } => {
                let res = self
                    .hub
                    .vcs_unstage(&asid, &paths, all)
                    .await
                    .map(|()| "Unstaged changes".to_string())
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "unstage".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsDiscard { asid, path, mode } => {
                let res = self
                    .hub
                    .vcs_discard(&asid, &path)
                    .await
                    .map(|()| format!("Discarded {path}"))
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "discard".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsCheckout {
                asid,
                branch,
                pr_number,
                mode,
            } => {
                let res = self
                    .hub
                    .vcs_checkout(&asid, branch.as_deref(), pr_number)
                    .await
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "checkout".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsCommit {
                asid,
                message,
                stage_all,
                push,
                mode,
            } => {
                let mut res = self
                    .hub
                    .vcs_commit(&asid, &message, stage_all)
                    .await
                    .map_err(|e| e.to_string());
                if res.is_ok() && push {
                    res = match (res, self.hub.vcs_sync(&asid, "push").await) {
                        (Ok(summary), Ok(_)) => Ok(format!("{summary} · Pushed")),
                        (Ok(summary), Err(err)) => {
                            Err(format!("{summary}, but push failed: {err}"))
                        }
                        (Err(e), _) => Err(e),
                    };
                }
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: if push {
                        "commit_push".into()
                    } else {
                        "commit".into()
                    },
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsSync { asid, action, mode } => {
                let res = self
                    .hub
                    .vcs_sync(&asid, &action)
                    .await
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action,
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsLoadCommits {
                asid,
                offset,
                limit,
            } => {
                let result = self
                    .hub
                    .vcs_commits(&asid, offset, limit)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::VcsCommitsLoaded {
                    asid: asid.0,
                    append: offset > 0,
                    result,
                });
            }
            Command::VcsLoadPrs {
                asid,
                state,
                author,
                page,
                limit,
                refresh,
            } => {
                let result = self
                    .hub
                    .vcs_prs(&asid, &state, &author, page, limit, refresh)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::VcsPrsLoaded {
                    asid: asid.0,
                    state,
                    author,
                    append: page > 1,
                    result,
                });
            }
            Command::Orchestration {
                computer,
                ticket,
                request,
            } => {
                let target = if matches!(computer.as_str(), "" | "self") {
                    "local"
                } else {
                    computer.as_str()
                };
                let origin_matches = crate::hub::connection_origin()
                    .is_none_or(|(c, _)| c == target || (c == "local" && target == "self"));
                let result = if !origin_matches {
                    Err(crate::hub::OrchestrationError {
                        uncertain: false,
                        message: "Computer is still switching; wait for it to connect".into(),
                    })
                } else {
                    self.hub.orchestration(request).await.map_err(|e| {
                        crate::hub::OrchestrationError {
                            uncertain: !matches!(
                                &e,
                                HubError::Agent(
                                    AgentError::InvalidRequest(_)
                                        | AgentError::Unsupported(_)
                                        | AgentError::NotAvailable(_)
                                )
                            ),
                            message: e.to_string(),
                        }
                    })
                };
                self.inbox.push(Update::Orchestration {
                    computer,
                    ticket,
                    result,
                });
            }
            Command::RefreshTasks => self.refresh_tasks().await,
            Command::LoadAgentSettings => {
                let result = self.hub.agent_settings().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentSettingsLoaded(result));
            }
            Command::SetAgentVisibility { kind, hidden } => {
                let result = self
                    .hub
                    .set_agent_visibility(&kind, hidden)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox
                    .push(Update::AgentSettingWritten { kind, result });
                // What the gateway holds now, whoever changed it last.
                let settings = self.hub.agent_settings().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentSettingsLoaded(settings));
            }
            Command::LoadTerminalAccess { check } => {
                let result = self
                    .hub
                    .terminal_access(check)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::TerminalAccessLoaded(result));
            }
            Command::LoadAgentConfig => {
                let result = self.hub.agent_config().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentConfigLoaded(result));
            }
            Command::SetAgentConfig {
                kind,
                changes,
                revision,
            } => {
                let result = self
                    .hub
                    .set_agent_config(&kind, changes, revision)
                    .await
                    .map_err(|e| e.to_string());
                // What the gateway stores now, whoever changed it last; read
                // before the answer unlocks the controls, so the next change
                // carries the new revision.
                let config = self.hub.agent_config().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentConfigLoaded(config));
                self.inbox.push(Update::AgentConfigWritten { kind, result });
            }
            Command::RecheckAgentSignIn { kind } => {
                let result = self
                    .hub
                    .recheck_agent_sign_in(&kind)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox
                    .push(Update::AgentSettingWritten { kind, result });
                let settings = self.hub.agent_settings().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentSettingsLoaded(settings));
                if let Ok(agents) = self.hub.agents().await {
                    self.inbox.push(Update::Agents(agents));
                }
            }
            Command::LoadMcpUpstreams => {
                let result = match self.hub.list_mcp_upstreams().await {
                    Ok(list) => Ok(list),
                    Err(HubError::Agent(AgentError::Unsupported(msg))) => {
                        Err(crate::hub::McpHubError::Unsupported(msg))
                    }
                    Err(err) => Err(crate::hub::McpHubError::Failed(err.to_string())),
                };
                self.inbox.push(Update::McpUpstreamsLoaded { result });
            }
            Command::UpsertMcpUpstream { id, body } => {
                let result = self
                    .hub
                    .upsert_mcp_upstream(&id, body)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamSaved { id, result });
            }
            Command::DeleteMcpUpstream { id } => {
                let result = self
                    .hub
                    .delete_mcp_upstream(&id)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamDeleted { id, result });
            }
            Command::ProbeMcpUpstream { id } => {
                let result = self
                    .hub
                    .probe_mcp_upstream(&id)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamProbed { id, result });
            }
            Command::CallMcpUpstreamTool {
                id,
                tool,
                arguments,
            } => {
                let result = self
                    .hub
                    .call_mcp_upstream_tool(&id, &tool, arguments)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox
                    .push(Update::McpUpstreamToolCalled { id, tool, result });
            }
            Command::UnpairComputer {
                computer,
                request,
                gateway,
            } => {
                let result = match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    crate::hub::RemoteHub::revoke_own_login(gateway),
                )
                .await
                {
                    Ok(outcome) => outcome.map_err(|err| err.to_string()),
                    Err(_) => Err("Gateway timed out".into()),
                };
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::ComputerUnpaired {
                        computer,
                        request,
                        result,
                    },
                ));
            }
            Command::RevokeLocalPairing(id) => {
                let result = crate::platform::paired_devices::revoke(&id)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::LocalPairingRevoked { id, result },
                ));
            }
            Command::ReadLocalInvite(id) => {
                let invite = crate::platform::pairing_invite::load().await.ok();
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::LocalInvite(
                        id, invite,
                    )));
            }
            Command::CheckpointForUpdateRestart => {
                unreachable!("handled in the ordered command loop")
            }
            Command::InstallDesktopUpdate(version) => {
                let inbox = self.inbox.clone();
                let target = version.clone();
                let status = tokio::task::spawn_blocking(move || {
                    crate::platform::update::install(version.clone(), |phase| {
                        inbox.push(Update::Ui(super::inbox::UiAction::DesktopUpdate(
                            crate::platform::update::Status::Installing {
                                version: version.clone(),
                                phase: Some(phase),
                            },
                        )));
                    })
                })
                .await
                .unwrap_or(crate::platform::update::Status::InstallFailed(target));
                self.inbox
                    .push(Update::Ui(super::inbox::UiAction::DesktopUpdate(status)));
            }
            Command::CheckDesktopUpdate => {
                let status = crate::platform::update::check().await;
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::DesktopUpdate(
                        status,
                    )));
            }
            Command::CheckDesktopUpdateFresh => {
                let status = crate::platform::update::check_fresh().await;
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::DesktopUpdate(
                        status,
                    )));
            }
            Command::CheckGatewayUpdate => {
                let is_local = crate::hub::is_local_connection();
                let status = match self.hub.gateway_version().await {
                    Ok(version) => {
                        crate::platform::update::check_gateway_fresh(version, is_local).await
                    }
                    Err(err) => {
                        tracing::debug!(%err, "failed to read Gateway version from /api/meta");
                        crate::platform::update::GatewayStatus::Failed(
                            crate::model::inbox::clean_error_message(&err.to_string()),
                        )
                    }
                };
                self.inbox.push(Update::GatewayUpdate(status));
            }
            Command::InstallGatewayUpdate { version, channel } => {
                if !crate::hub::is_local_connection() {
                    self.inbox.push(Update::GatewayUpdate(
                        crate::platform::update::GatewayStatus::InstallFailed {
                            version,
                            channel,
                            error: "Remote host — update on that computer".into(),
                        },
                    ));
                    return;
                }
                let target_version = version.clone();
                let target_channel = channel.clone();
                let status = tokio::task::spawn_blocking(move || {
                    crate::platform::update::install_gateway(version, channel)
                })
                .await
                .unwrap_or_else(|err| {
                    crate::platform::update::GatewayStatus::InstallFailed {
                        version: target_version,
                        channel: target_channel,
                        error: err.to_string(),
                    }
                });
                let updated = matches!(
                    status,
                    crate::platform::update::GatewayStatus::Updated { .. }
                );
                self.inbox.push(Update::GatewayUpdate(status));
                if updated {
                    *self.state().refreshed_at.lock().unwrap() = None;
                    self.refresh().await;
                }
            }
            Command::RefreshLocalPairings => {
                let devices = crate::platform::paired_devices::load().await;
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::LocalPairings(
                        devices,
                    )));
            }
            Command::RefreshLocalGatewayControl => {
                let result =
                    tokio::task::spawn_blocking(muqun_gateway::gateway_control::load_snapshot)
                        .await
                        .map_err(|err| err.to_string())
                        .and_then(|res| res.map_err(|err| err.to_string()));
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::LocalGatewayControl(result),
                ));
            }
            Command::RunLocalGatewayControl(action) => {
                let result = tokio::task::spawn_blocking(move || {
                    muqun_gateway::gateway_control::apply(action)
                })
                .await
                .map_err(|err| err.to_string())
                .and_then(|res| res.map_err(|err| err.to_string()));
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::LocalGatewayControlApplied(result),
                ));
            }
            Command::InspectRemoteComputer {
                computer_id,
                channel,
                force_check,
            } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .inspect_computer_admin(&computer_id, channel.as_deref(), force_check)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerInspected {
                    computer_id,
                    result,
                });
            }
            Command::UpdateRemoteGateway {
                computer_id,
                channel,
                confirm_busy,
            } => {
                let (result, pre_generation) = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => {
                        let pre_generation = hub.probe_generation().await;
                        let res = hub
                            .update_remote_gateway(channel.as_deref(), confirm_busy)
                            .await
                            .map_err(|err| {
                                crate::model::inbox::clean_error_message(&err.to_string())
                            });
                        (res, pre_generation)
                    }
                    Err(err) => (Err(err), None),
                };
                let accepted_target = match &result {
                    Ok(crate::hub::RemoteGatewayOpResult::Accepted { target_version, .. }) => {
                        Some(target_version.clone())
                    }
                    _ => None,
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id: computer_id.clone(),
                    action: crate::model::inbox::RemoteComputerActionKind::Update {
                        channel: channel.clone(),
                    },
                    result: result.map(crate::model::inbox::RemoteActionOutcome::GatewayOp),
                });
                if let Some(expected_version) = accepted_target {
                    let epoch = self.bump_remote_poll_epoch(&computer_id);
                    tokio::spawn(self.clone().poll_remote_after_restart(
                        computer_id,
                        channel,
                        pre_generation,
                        expected_version,
                        epoch,
                    ));
                }
            }
            Command::RestartRemoteGateway {
                computer_id,
                confirm_busy,
            } => {
                let (result, pre_generation) = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => {
                        let pre_generation = hub.probe_generation().await;
                        let res = hub
                            .restart_remote_gateway(confirm_busy)
                            .await
                            .map_err(|err| {
                                crate::model::inbox::clean_error_message(&err.to_string())
                            });
                        (res, pre_generation)
                    }
                    Err(err) => (Err(err), None),
                };
                let accepted = matches!(
                    result,
                    Ok(crate::hub::RemoteGatewayOpResult::Accepted { .. })
                );
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id: computer_id.clone(),
                    action: crate::model::inbox::RemoteComputerActionKind::Restart,
                    result: result.map(crate::model::inbox::RemoteActionOutcome::GatewayOp),
                });
                if accepted {
                    let epoch = self.bump_remote_poll_epoch(&computer_id);
                    tokio::spawn(self.clone().poll_remote_after_restart(
                        computer_id,
                        None,
                        pre_generation,
                        None,
                        epoch,
                    ));
                }
            }
            Command::RenameRemoteGateway { computer_id, name } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .rename_remote_gateway(&name)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                if let Ok(updated_name) = &result {
                    let target_id = computer_id.clone();
                    let label = updated_name.clone();
                    self.config.change_targets(SaveTargets::COMPUTERS, |cfg| {
                        cfg.computers.entry(target_id).or_default().name = label;
                    });
                    self.edited();
                }
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::Rename,
                    result: result.map(crate::model::inbox::RemoteActionOutcome::Renamed),
                });
            }
            Command::SetRemoteAcceptDelegations {
                computer_id,
                accept,
            } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .set_remote_accept_delegations(accept)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::SetAcceptDelegations(
                        accept,
                    ),
                    result: result.map(crate::model::inbox::RemoteActionOutcome::AcceptDelegations),
                });
            }
            Command::RevokeRemoteDevice {
                computer_id,
                device_id,
            } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .revoke_remote_device(&device_id)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::RevokeDevice(device_id),
                    result: result.map(crate::model::inbox::RemoteActionOutcome::DeviceRevoked),
                });
            }
            Command::MintRemotePairingCode { computer_id } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .mint_remote_pairing_code(None)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::MintPairingCode,
                    result: result.map(crate::model::inbox::RemoteActionOutcome::PairingCode),
                });
            }
            Command::ScanStorage => {
                if let Ok(report) = tokio::task::spawn_blocking(super::storage::scan).await {
                    self.inbox.push(Update::Storage(report));
                }
            }
            Command::ClearStorage => {
                let cleared = tokio::task::spawn_blocking(|| {
                    super::storage::clear_caches();
                    super::storage::scan()
                })
                .await;
                if let Ok(report) = cleared {
                    self.inbox.push(Update::Storage(report));
                }
            }
            Command::Voice(start) => {
                if let Some(control) = start.control.lock().unwrap().take() {
                    super::voice::spawn(
                        start.config.clone(),
                        start.meter.clone(),
                        self.inbox.clone(),
                        control,
                    );
                }
            }
            Command::CreateTask { goal, agent, cwd } => {
                let goal = goal.trim().to_string();
                if goal.is_empty() {
                    return;
                }
                match self
                    .hub
                    .create_task(&goal, agent.as_deref(), cwd.as_deref(), None)
                    .await
                {
                    Ok(task) => {
                        tracing::info!(task = %task.id, state = %task.state, "task delegated");
                        self.refresh_tasks().await;
                    }
                    Err(err) => self.fail(err),
                }
            }
            Command::CancelTask { id } => match self.hub.cancel_task(&id).await {
                Ok(()) => self.refresh_tasks().await,
                Err(err) => self.fail(err),
            },
            Command::CompleteTask { id } => match self.hub.complete_task(&id).await {
                Ok(()) => self.refresh_tasks().await,
                Err(err) => self.fail(err),
            },
            Command::TaskHistory { id } => {
                match tokio::time::timeout(LIST_TIMEOUT, self.hub.task_history(&id)).await {
                    Ok(Ok(steps)) => self.inbox.push(Update::TaskHistory { id, steps }),
                    Ok(Err(err)) => tracing::debug!(task = %id, %err, "task history unavailable"),
                    Err(_) => tracing::debug!(task = %id, "task history timed out"),
                }
            }
            Command::GitCommit {
                cwd,
                message,
                push,
                asid,
            } => {
                if !crate::hub::is_local_connection() {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Git commit failed".into(),
                        detail: Some("Local git actions are unavailable on remote hosts.".into()),
                    }));
                    return;
                }
                let inbox = self.inbox.clone();
                let cwd_clone = cwd.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let path = PathBuf::from(&cwd_clone);
                    match crate::model::git_ops::git_commit(&path, &message) {
                        Ok(summary) => {
                            if push {
                                match crate::model::git_ops::git_push(&path) {
                                    Ok(_) => {
                                        inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                            title: "Committed and pushed".into(),
                                            detail: Some(summary),
                                        }));
                                    }
                                    Err(why) => {
                                        inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                            title: "Committed, but push failed".into(),
                                            detail: Some(why),
                                        }));
                                    }
                                }
                            } else {
                                inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                    title: "Committed changes".into(),
                                    detail: Some(summary),
                                }));
                            }
                        }
                        Err(why) => {
                            inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                title: "Git commit failed".into(),
                                detail: Some(why),
                            }));
                        }
                    }
                })
                .await;
                if let Some(asid) = asid {
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
                let path = PathBuf::from(&cwd);
                let info =
                    tokio::task::spawn_blocking(move || crate::model::compose::branch_info(&path))
                        .await
                        .unwrap_or_default();
                self.inbox.push(Update::Composer(Box::new(
                    super::compose::ComposerUpdate::Branch { cwd, info },
                )));
            }
            Command::GitPush { cwd, asid } => {
                if !crate::hub::is_local_connection() {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Git push failed".into(),
                        detail: Some("Local git actions are unavailable on remote hosts.".into()),
                    }));
                    return;
                }
                let inbox = self.inbox.clone();
                let cwd_clone = cwd.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let path = PathBuf::from(&cwd_clone);
                    match crate::model::git_ops::git_push(&path) {
                        Ok(msg) => {
                            inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                title: "Pushed to remote".into(),
                                detail: (!msg.trim().is_empty()).then_some(msg),
                            }));
                        }
                        Err(why) => {
                            inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                title: "Git push failed".into(),
                                detail: Some(why),
                            }));
                        }
                    }
                })
                .await;
                if let Some(asid) = asid {
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
                let path = PathBuf::from(&cwd);
                let info =
                    tokio::task::spawn_blocking(move || crate::model::compose::branch_info(&path))
                        .await
                        .unwrap_or_default();
                self.inbox.push(Update::Composer(Box::new(
                    super::compose::ComposerUpdate::Branch { cwd, info },
                )));
            }
            Command::MergeTaskWorktree {
                task_id,
                base_dir,
                branch,
                worktree_dir,
            } => {
                match self
                    .hub
                    .merge_task_worktree(&task_id, &base_dir, &branch, worktree_dir.as_deref())
                    .await
                {
                    Ok(msg) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: format!("Merged branch {branch}"),
                            detail: (!msg.trim().is_empty()).then_some(msg),
                        }));
                        self.refresh_tasks().await;
                    }
                    Err(err) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: format!("Merge failed: {branch}"),
                            detail: Some(err.to_string()),
                        }));
                    }
                }
            }
            Command::CleanTaskWorktree {
                task_id,
                base_dir,
                worktree_dir,
                branch,
            } => {
                match self
                    .hub
                    .clean_task_worktree(
                        &task_id,
                        &base_dir,
                        worktree_dir.as_deref(),
                        branch.as_deref(),
                    )
                    .await
                {
                    Ok(()) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: "Worktree cleaned".into(),
                            detail: Some(format!("Removed task {task_id} worktree")),
                        }));
                        self.refresh_tasks().await;
                    }
                    Err(err) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: "Failed to clean worktree".into(),
                            detail: Some(err.to_string()),
                        }));
                    }
                }
            }
            Command::PluginPackage(request, op, reserved) => {
                let inbox = self.inbox.clone();
                tokio::task::spawn_blocking(move || {
                    use crate::diagnostics::{Attempt, EventKind, Outcome};
                    use crate::plugin::packages::Operation;
                    let (action, source) = match &op {
                        Operation::Install(_) => (EventKind::PluginInstall, "Desktop"),
                        Operation::Update(id) => (EventKind::PluginUpdate, id.as_str()),
                        Operation::Remove(id) => (EventKind::PluginRemove, id.as_str()),
                    };
                    let mut attempt = Attempt::new(action, source, None);
                    let result =
                        crate::plugin::packages::apply_with_progress(op, &reserved, |stage| {
                            inbox.push(Update::PluginPackageProgress(request, stage))
                        });
                    if let Ok(id) = &result {
                        attempt.set_source(id);
                    }
                    let event =
                        attempt.finish(result.as_ref().err().map_or(Outcome::Completed, |err| {
                            err.downcast_ref::<Outcome>()
                                .copied()
                                .unwrap_or(Outcome::PackageFailed)
                        }));
                    inbox.push(Update::PluginPackage(
                        request,
                        event,
                        result.map_err(|err| format!("{err:#}")),
                    ));
                });
            }
            Command::ProbeRuntimes => {
                let inbox = self.inbox.clone();
                tokio::task::spawn_blocking(move || {
                    let statuses = crate::platform::plugin_runtimes();
                    inbox.push(Update::Runtimes(statuses));
                });
            }
            Command::InstallManagedRuntime(kind) => {
                let inbox = self.inbox.clone();
                crate::hub::spawn_connected(async move {
                    let attempt = crate::diagnostics::Attempt::new(
                        crate::diagnostics::EventKind::RuntimeInstall,
                        kind.id(),
                        None,
                    );
                    let result =
                        muqun_gateway::platform::runtimes::install_managed(kind, None, None)
                            .await
                            .map_err(|e| format!("{e:#}"));
                    let event = attempt.finish(if result.is_ok() {
                        crate::diagnostics::Outcome::Completed
                    } else {
                        crate::diagnostics::Outcome::RuntimeInstallFailed
                    });
                    inbox.push(Update::RuntimeInstalled {
                        kind,
                        result,
                        event,
                    });
                    let statuses = crate::platform::plugin_runtimes();
                    inbox.push(Update::Runtimes(statuses));
                });
            }
            Command::WarmAgent {
                agent,
                directory,
                auto_approve,
            } => {
                let hub = self.hub.clone();
                tokio::spawn(async move {
                    let _ = hub
                        .warm_agent(&agent, directory.as_deref(), auto_approve)
                        .await;
                });
            }
            Command::MaoCaptureBaseline { run_id, cwd, goal } => {
                let allow_local_git = crate::hub::is_local_connection();
                if !allow_local_git {
                    self.inbox.push(Update::MaoBaselineCaptured {
                        run_id,
                        base_commit: None,
                        base_commits: std::collections::BTreeMap::new(),
                    });
                    return;
                }
                let inbox = self.inbox.clone();
                tokio::task::spawn_blocking(move || {
                    let base_commits =
                        muqun_gateway::orchestration::capture_base_commits(&cwd, &goal);
                    let base_commit = base_commits.values().next().cloned();
                    inbox.push(Update::MaoBaselineCaptured {
                        run_id,
                        base_commit,
                        base_commits,
                    });
                });
            }
            Command::MaoPrepareReview {
                run_id,
                coder_asid,
                cwd,
                goal,
                base_commit,
                base_commits,
            } => {
                let hub = self.hub.clone();
                let inbox = self.inbox.clone();
                crate::hub::spawn_connected(async move {
                    let mut summary = String::new();
                    let mut changed_files: Vec<(String, usize, usize)> = Vec::new();
                    let allow_local_git = crate::hub::connection_origin()
                        .is_none_or(|(c, _)| c == "local" || c == "self");
                    let repos = if allow_local_git {
                        muqun_gateway::orchestration::discover_git_repos(&cwd, &goal)
                    } else {
                        Vec::new()
                    };
                    let has_local_git = !repos.is_empty() || !base_commits.is_empty();

                    if allow_local_git && has_local_git {
                        let cwd_clone = cwd.trim().to_string();
                        let goal_clone = goal.clone();
                        let base_map = base_commits.clone();
                        let base = base_commit.clone();
                        if let Ok((local_files, local_diff)) =
                            tokio::task::spawn_blocking(move || {
                                muqun_gateway::orchestration::collect_local_repos_diff(
                                    &cwd_clone,
                                    &goal_clone,
                                    &base_map,
                                    base.as_deref(),
                                )
                            })
                            .await
                        {
                            let mut merged: Vec<muqun_gateway::orchestration::ChangedFile> =
                                Vec::new();
                            muqun_gateway::orchestration::merge_changed_files(
                                &cwd,
                                &mut merged,
                                local_files,
                            );
                            summary = local_diff;
                            changed_files = merged
                                .into_iter()
                                .map(|f| (f.path, f.additions, f.deletions))
                                .collect();
                        }
                    }

                    if !coder_asid.starts_with("new-") {
                        if let Ok(Ok(files)) = tokio::time::timeout(
                            LIST_TIMEOUT,
                            hub.vcs_diff(&AgentSessionId(coder_asid.clone())),
                        )
                        .await
                        {
                            let non_empty: Vec<_> =
                                files.iter().filter(|f| !f.path.trim().is_empty()).collect();
                            if !non_empty.is_empty() {
                                let prev_count = changed_files.len();
                                let mut merged: Vec<muqun_gateway::orchestration::ChangedFile> =
                                    changed_files
                                        .into_iter()
                                        .map(|(path, additions, deletions)| {
                                            muqun_gateway::orchestration::ChangedFile {
                                                path,
                                                additions,
                                                deletions,
                                            }
                                        })
                                        .collect();
                                let incoming = non_empty
                                    .iter()
                                    .take(32)
                                    .map(|f| muqun_gateway::orchestration::ChangedFile {
                                        path: f.path.clone(),
                                        additions: f.additions,
                                        deletions: f.deletions,
                                    })
                                    .collect();
                                muqun_gateway::orchestration::merge_changed_files(
                                    &cwd,
                                    &mut merged,
                                    incoming,
                                );
                                changed_files = merged
                                    .into_iter()
                                    .map(|f| (f.path, f.additions, f.deletions))
                                    .collect();
                                if summary.trim().is_empty() || changed_files.len() > prev_count {
                                    if !summary.is_empty() {
                                        summary.push('\n');
                                    }
                                    summary.push_str("Changed files (from session diff):\n");
                                    for f in non_empty.iter().take(32) {
                                        summary.push_str(&format!(
                                            "- {} (+{} -{})\n",
                                            muqun_gateway::orchestration::normalize_changed_path(
                                                &cwd, &f.path,
                                            ),
                                            f.additions,
                                            f.deletions
                                        ));
                                    }
                                    if non_empty.len() > 32 {
                                        summary.push_str(&format!(
                                            "... and {} more file(s)\n",
                                            non_empty.len() - 32
                                        ));
                                    }
                                    let mut patches = String::new();
                                    for f in non_empty {
                                        if f.patch.trim().is_empty() {
                                            continue;
                                        }
                                        let entry = format!("\n--- {}\n{}", f.path, f.patch);
                                        if patches.len() + entry.len() > 10_000 {
                                            break;
                                        }
                                        patches.push_str(&entry);
                                    }
                                    if !patches.is_empty() {
                                        summary.push_str("\nDiff excerpt:\n");
                                        summary.push_str(&patches);
                                    }
                                }
                            }
                        }
                    }

                    inbox.push(Update::MaoReviewReady {
                        run_id,
                        diff_summary: summary,
                        files: changed_files,
                    });
                });
            }
            Command::OpenUserConfig => {
                let store = self.config.clone();
                let path = store.user_config_path().to_path_buf();
                let res = tokio::task::spawn_blocking(move || {
                    if !path.exists() && store.user_config_broken().is_none() {
                        let _ = crate::platform::write_private_atomic(
                            &path,
                            crate::config::DEFAULT_USER_CONFIG_TEMPLATE.as_bytes(),
                        );
                    }
                    crate::platform::open_in_editor(&path)
                })
                .await;
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        self.inbox.push(Update::Ui(UiAction::Toast {
                            title: "Could not open config.json".into(),
                            detail: Some(err.to_string()),
                        }));
                    }
                    Err(err) => {
                        self.inbox.push(Update::Ui(UiAction::Toast {
                            title: "Could not open config.json".into(),
                            detail: Some(err.to_string()),
                        }));
                    }
                }
            }
            Command::ReloadUserConfig => {
                let store = self.config.clone();
                if let Ok(Some(action)) =
                    tokio::task::spawn_blocking(move || store.reload_user_config()).await
                {
                    self.inbox.push(Update::Ui(action));
                }
            }
            Command::CompleteDirectory { .. } | Command::Edit(_) => {
                unreachable!("handled in the command loop")
            }
        }
    }

    async fn compose(self: Arc<Self>, command: ComposeCommand) {
        if let ComposeCommand::DiscardFile { cwd, path, asid } = command {
            if !crate::hub::is_local_connection() {
                self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                    title: "Could not discard file".into(),
                    detail: Some("Local git actions are unavailable on remote hosts.".into()),
                }));
                return;
            }
            let cwd_path = PathBuf::from(&cwd);
            let target = path.clone();
            let result =
                tokio::task::spawn_blocking(move || compose::discard_file(&cwd_path, &target))
                    .await;
            match result {
                Ok(Ok(())) => {
                    let diff_asid = asid.or_else(|| self.state().active.lock().unwrap().clone());
                    if let Some(asid) = diff_asid {
                        crate::hub::spawn_connected(self.clone().diff(asid));
                    }
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Reverted file changes".into(),
                        detail: Some(path),
                    }));
                }
                Ok(Err(why)) => {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Could not discard file".into(),
                        detail: Some(why),
                    }));
                }
                Err(err) => {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Could not discard file".into(),
                        detail: Some(err.to_string()),
                    }));
                }
            }
            return;
        }
        let ComposeCommand::Submit {
            token,
            target,
            deliver,
            attachments,
            computer_ids,
            delivery,
            auto_approve,
        } = command
        else {
            let resync = match &command {
                ComposeCommand::SwitchModel { asid, .. }
                | ComposeCommand::SwitchMode { asid, .. } => Some(asid.clone()),
                _ => None,
            };
            let checked_out_branch = match &command {
                ComposeCommand::Checkout { branch, .. } => Some(branch.clone()),
                _ => None,
            };
            if let Some(err) = compose::run(command, self.hub.clone(), self.inbox.clone()).await {
                self.fail(err);
                // Roll back the optimistic header after a failed switch.
                if let Some(asid) = resync {
                    self.open(&asid).await;
                }
            } else if let Some(branch) = checked_out_branch {
                if let Some(asid) = self.state().active.lock().unwrap().clone() {
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
                self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                    title: "Switched branch".into(),
                    detail: Some(branch),
                }));
            }
            return;
        };
        let (asid, created_new) = match target {
            Target::Session(asid) => (asid, false),
            Target::New {
                agent,
                cwd,
                model,
                mode,
                worktree,
            } => {
                let hint = match &deliver {
                    Deliver::Prompt(text) => text.as_str(),
                    Deliver::Command { name, .. } | Deliver::Skill { name, .. } => name.as_str(),
                };
                let cwd = if worktree {
                    if !crate::hub::is_local_connection() {
                        self.fail(HubError::Agent(
                            muqun_gateway::agents::ports::AgentError::Unsupported(
                                "Git worktree creation is only available on this computer.".into(),
                            ),
                        ));
                        self.inbox
                            .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                                token,
                                ok: false,
                            })));
                        return;
                    }
                    match compose::ensure_worktree(&cwd, hint) {
                        Ok(path) => path,
                        Err(err) => {
                            self.fail(err);
                            self.inbox.push(Update::Composer(Box::new(
                                ComposerUpdate::Submitted { token, ok: false },
                            )));
                            return;
                        }
                    }
                } else {
                    cwd
                };
                match self
                    .hub
                    .create_with_options(
                        &agent,
                        &cwd,
                        model.as_ref(),
                        mode.as_deref(),
                        auto_approve,
                    )
                    .await
                {
                    Ok(mut info) => {
                        if info.model.is_none() {
                            info.model = model;
                        }
                        if info.mode.is_none() {
                            info.mode = mode;
                        }
                        let asid = info.asid.clone();
                        *self.state().active.lock().unwrap() = Some(asid.clone());
                        self.watch_viewed(&asid);
                        self.inbox
                            .push(Update::SessionCreated(Box::new(info), Some(token)));
                        // The UI opens the canonical session only if its pending pane is still visible.
                        self.config.change_targets(SaveTargets::UI_STATE, |config| {
                            config.general.last_agent = Some(agent.clone());
                            if crate::hub::connection_origin()
                                .is_none_or(|(computer, _)| computer == "local")
                            {
                                config.general.last_cwd.insert(agent.clone(), cwd);
                            }
                        });
                        self.edited();
                        if auto_approve {
                            self.inbox.push(Update::Composer(Box::new(
                                ComposerUpdate::AutoApprove {
                                    asid: asid.0.clone(),
                                    enabled: Some(true),
                                },
                            )));
                        }
                        (asid, true)
                    }
                    Err(err) => {
                        self.fail(err);
                        self.inbox
                            .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                                token,
                                ok: false,
                            })));
                        return;
                    }
                }
            }
        };
        if auto_approve && !created_new {
            let shown = match self.hub.set_auto_approve(&asid, true).await {
                Ok(now) => Some(now),
                Err(_) => self.hub.auto_approve(&asid).await.ok(),
            };
            self.inbox
                .push(Update::Composer(Box::new(ComposerUpdate::AutoApprove {
                    asid: asid.0.clone(),
                    enabled: shown,
                })));
        }
        let result = compose::deliver(
            self.hub.as_ref(),
            &asid,
            &deliver,
            &attachments,
            &computer_ids,
            delivery.as_deref(),
        )
        .await;
        let ok = result.is_ok();
        if let Err(err) = result {
            self.fail(err);
        }
        self.inbox
            .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                token,
                ok,
            })));
    }

    /// Switch active computer target: reconnect or swap the hub and reload data.
    async fn switch_computer(self: Arc<Self>, target: String) {
        let target = match target.as_str() {
            "" | "self" => "local".to_string(),
            _ => target,
        };
        if target == "all" {
            return;
        }
        if self.connected.load(Ordering::Acquire)
            && self.connection.lock().unwrap().computer == target
        {
            return;
        }
        self.connected.store(false, Ordering::Release);
        for task in self.subscriptions.lock().unwrap().drain(..) {
            task.abort();
        }
        let generation = self.connection_generation.fetch_add(1, Ordering::AcqRel) + 1;
        *self.connection.lock().unwrap() = self.hub.connection(target.clone(), generation);
        *self.state.lock().unwrap() = (generation, Arc::new(ConnectionState::default()));
        tracing::info!(computer = %target, "switching active computer hub");

        let cfg = self.config.get();
        let maybe_new_hub: Option<Arc<dyn SessionHub>> = if let Some(hub) = self.fleet.hub(&target)
        {
            Some(hub)
        } else if target == "local" || target == "self" {
            if let Some(gw) = crate::hub::discover_local_gateway().await {
                crate::hub::RemoteHub::start_local(gw)
                    .ok()
                    .map(|h| h as Arc<dyn SessionHub>)
            } else {
                // A Gateway that went away keeps its hub, which reconnects.
                self.local_hub.clone()
            }
        } else if let Some(profile) = cfg.computers.get(&target) {
            if let (Some(url), Some(token)) = (&profile.url, &profile.token) {
                if !url.is_empty() && !token.is_empty() {
                    crate::hub::RemoteHub::start(crate::hub::LocalGateway {
                        url: url.clone(),
                        token: token.clone(),
                        device_id: profile.device_id.clone(),
                        transport_key: profile.transport_key.clone(),
                    })
                    .ok()
                    .map(|h| h as Arc<dyn SessionHub>)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(new_hub) = maybe_new_hub {
            if self.fleet.hub(&target).is_none() {
                self.fleet.insert(
                    target.clone(),
                    new_hub.clone(),
                    self.inbox.clone(),
                    &self.config,
                );
            }
            self.hub.switch(new_hub);
            let context = self.hub.connection(target.clone(), generation);
            *self.connection.lock().unwrap() = context.clone();
            self.connected.store(true, Ordering::Release);
            self.start_subscriptions();
            // The barrier covers swapping the backend and subscriptions. Listing
            // agents must not hold queued session opens behind a slow computer.
            tokio::spawn(context.scope(self.refresh()));
        } else if target == "local" {
            // Desktop runs nothing itself: this computer needs its Gateway.
            let context = self.connection.lock().unwrap().clone();
            context
                .scope(async {
                    self.inbox.push(Update::Error(UiError {
                        message: "Muqun Gateway is not running on this computer".into(),
                        detail: Some(
                            crate::platform::gateway_bootstrap::Status::Missing(
                                crate::platform::gateway_bootstrap::Remedy::Instructions,
                            )
                            .message()
                            .into(),
                        ),
                        unreachable: true,
                    }));
                })
                .await;
        } else if target != "all" {
            let context = self.connection.lock().unwrap().clone();
            context
                .scope(async {
                    self.inbox.push(Update::Error(UiError {
                        message: format!("Computer '{target}' is not configured or unpaired"),
                        detail: Some("Check computer connection in Settings".into()),
                        unreachable: true,
                    }));
                })
                .await;
        }
    }

    /// Agents and every attached agent's sessions. Each agent's list is
    /// delivered on its own as it arrives, so a slow one never holds the
    /// others back. Starts are staggered so ten agents listing at once do
    /// not spike the first second of startup.
    async fn refresh(self: Arc<Self>) {
        {
            let state = self.state();
            let mut at = state.refreshed_at.lock().unwrap();
            if at.is_some_and(|t| t.elapsed() < REFRESH_DEDUPE) {
                return;
            }
            *at = Some(std::time::Instant::now());
        }
        crate::hub::spawn_connected(self.clone().refresh_tasks());
        crate::hub::spawn_connected(self.clone().refresh_peers());
        match self.hub.agents().await {
            Ok(agents) => self.inbox.push(Update::Agents(agents)),
            Err(err) => {
                tracing::warn!(%err, "agents list failed during refresh");
                self.inbox.push(Update::Error(UiError {
                    message: format!("Could not reach computer: {err}"),
                    detail: Some("Connection failed or authorization was refused".into()),
                    unreachable: true,
                }));
            }
        }
        let attached = self.hub.attached().await.unwrap_or_default();
        self.spawn_lists(attached).await;
    }

    /// The delegated task list and the default folder. A gateway without
    /// task routes (or an unreachable one) leaves the list as it was.
    async fn refresh_tasks(self: Arc<Self>) {
        if self.state().tasks_reading.swap(true, Ordering::AcqRel) {
            return;
        }
        self.clone().read_tasks().await;
        self.state().tasks_reading.store(false, Ordering::Release);
    }

    async fn refresh_peers(self: Arc<Self>) {
        if let Ok(peers) = self.hub.list_peers().await {
            self.inbox.push(Update::Composer(Box::new(
                crate::model::compose::ComposerUpdate::Peers { peers },
            )));
        }
    }

    async fn read_tasks(self: Arc<Self>) {
        let list = tokio::time::timeout(LIST_TIMEOUT, self.hub.list_tasks(None, None));
        match list.await {
            Ok(Ok(rows)) => {
                let default_cwd = match self.hub.task_defaults().await {
                    Ok(defaults) => defaults.default_cwd,
                    Err(err) => {
                        tracing::debug!(%err, "task defaults unavailable");
                        None
                    }
                };
                self.inbox.push(Update::Tasks { rows, default_cwd });
            }
            Ok(Err(err)) => {
                tracing::warn!(%err, "task list unavailable");
                self.inbox.push(Update::TasksFailed(err.to_string()));
            }
            Err(_) => {
                tracing::warn!("task list timed out");
                self.inbox.push(Update::TasksFailed("timed out".into()));
            }
        }
    }

    /// The sessions below `asid` for the sub-agent panel. A failure leaves
    /// the panel as it was.
    async fn descendants(self: Arc<Self>, asid: AgentSessionId) {
        match tokio::time::timeout(LIST_TIMEOUT, self.hub.descendants(&asid)).await {
            Ok(Ok(sessions)) => self.inbox.push(Update::Descendants {
                asid: asid.0,
                sessions,
            }),
            Ok(Err(err)) => tracing::debug!(asid = %asid.0, %err, "descendants unavailable"),
            Err(_) => tracing::debug!(asid = %asid.0, "descendants timed out"),
        }
    }

    /// Remembered "always allow" decisions for the session's project.
    async fn saved_permissions(self: Arc<Self>, asid: AgentSessionId) {
        match tokio::time::timeout(LIST_TIMEOUT, self.hub.list_saved_permissions(&asid)).await {
            Ok(Ok(items)) => self.inbox.push(Update::SavedPermissions {
                asid: asid.0,
                items,
            }),
            Ok(Err(err)) => {
                tracing::debug!(asid = %asid.0, %err, "saved permissions unavailable")
            }
            Err(_) => tracing::debug!(asid = %asid.0, "saved permissions timed out"),
        }
    }

    async fn load_shells(self: Arc<Self>, agent: String, directory: Option<String>) {
        let state = self.state();
        let seq = state.shells_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let expected_active = state.active.lock().unwrap().clone();
        let items = match tokio::time::timeout(
            LIST_TIMEOUT,
            self.hub.list_shells(&agent, directory.as_deref()),
        )
        .await
        {
            Ok(Ok(items)) => items,
            Ok(Err(err)) => {
                tracing::debug!(%agent, %err, "shells unavailable");
                Vec::new()
            }
            Err(_) => {
                tracing::debug!(%agent, "shells timed out");
                Vec::new()
            }
        };
        if self.connection_is_current()
            && state.shells_seq.load(Ordering::SeqCst) == seq
            && *state.active.lock().unwrap() == expected_active
        {
            self.inbox.push(Update::Shells(items));
        }
    }

    async fn load_worktrees(self: Arc<Self>, agent: String, directory: String) {
        let state = self.state();
        let seq = state.worktrees_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let expected_active = state.active.lock().unwrap().clone();
        let items =
            match tokio::time::timeout(LIST_TIMEOUT, self.hub.list_worktrees(&agent, &directory))
                .await
            {
                Ok(Ok(items)) => items,
                Ok(Err(err)) => {
                    tracing::debug!(%agent, %err, "worktrees unavailable");
                    Vec::new()
                }
                Err(_) => {
                    tracing::debug!(%agent, "worktrees timed out");
                    Vec::new()
                }
            };
        if self.connection_is_current()
            && state.worktrees_seq.load(Ordering::SeqCst) == seq
            && *state.active.lock().unwrap() == expected_active
        {
            self.inbox.push(Update::Worktrees(items));
        }
    }

    async fn load_vcs_overview(&self, asid: AgentSessionId, mode: String) {
        let (overview_res, files_res) = tokio::join!(
            tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_overview(&asid)),
            tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_files(&asid, &mode)),
        );
        if !self.connection_is_current() {
            return;
        }
        let overview = match overview_res {
            Ok(Ok(o)) => Ok(o),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("Git overview timed out".into()),
        };
        let files = match files_res {
            Ok(Ok(f)) => Ok(f),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("Git file list timed out".into()),
        };
        self.inbox.push(Update::VcsOverviewLoaded {
            asid: asid.0,
            overview,
            files,
        });
    }

    /// Kick off one `list_sessions` per agent, briefly staggered so a cold
    /// attach storm does not spike the first frames.
    async fn spawn_lists(self: &Arc<Self>, agents: Vec<String>) {
        for (i, agent) in agents.into_iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            crate::hub::spawn_connected(self.clone().list_sessions(agent));
        }
    }

    async fn list_sessions(self: Arc<Self>, agent: String) {
        let query = SessionQuery {
            parent_id: Some("null".into()),
            limit: Some(SESSION_LIST_LIMIT),
            ..SessionQuery::default()
        };
        let mut attempt = 0usize;
        loop {
            match tokio::time::timeout(
                SESSION_LIST_TIMEOUT,
                self.hub.sessions(&agent, query.clone()),
            )
            .await
            {
                Ok(Ok(sessions)) => {
                    tracing::info!(agent, count = sessions.len(), "sessions listed");
                    let dirs = sessions
                        .iter()
                        .filter_map(|s| s.directory.clone())
                        .collect();
                    self.inbox.push(Update::AgentSessions {
                        agent: agent.clone(),
                        sessions,
                    });
                    // Paint the list first; project catalogues and folder resolve
                    // continue in the background so a slow agent does not stall Home.
                    self.resolve_dirs(dirs, false);
                    let core = self.clone();
                    crate::hub::spawn_connected(async move {
                        core.known_projects(agent).await;
                    });
                    return;
                }
                Ok(Err(err)) => {
                    tracing::warn!(agent, attempt, %err, "session list failed");
                }
                Err(_) => {
                    tracing::warn!(agent, attempt, "session list timed out");
                }
            }
            let Some(&delay) = SESSION_LIST_RETRY_DELAYS.get(attempt) else {
                return;
            };
            attempt += 1;
            tokio::time::sleep(delay).await;
        }
    }

    /// Follow the supervisor as it attaches agents after startup, and
    /// discovery as its cold probes finish (up to a minute each): list each
    /// newly attached agent's sessions, and re-read discovery a few times so
    /// "checking…" rows settle. Never blocks a UI request.
    async fn watch_agents(self: Arc<Self>) {
        let started = tokio::time::Instant::now();
        let mut listed: Vec<String> = Vec::new();
        let mut next_discovery = started;
        while started.elapsed() < WATCH_AGENTS_FOR {
            let attached = self.hub.attached().await.unwrap_or_default();
            let fresh: Vec<String> = attached
                .iter()
                .filter(|a| !listed.contains(a))
                .cloned()
                .collect();
            // A refresh that just started lists these already (boot).
            let refreshing = self
                .state()
                .refreshed_at
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() < REFRESH_DEDUPE);
            if !fresh.is_empty() && !refreshing {
                self.spawn_lists(fresh).await;
            }
            listed = attached;
            if tokio::time::Instant::now() >= next_discovery {
                if let Ok(agents) = self.hub.agents().await {
                    self.inbox.push(Update::Agents(agents));
                }
                next_discovery = tokio::time::Instant::now() + DISCOVERY_POLL;
            }
            tokio::time::sleep(ATTACH_POLL).await;
        }
    }

    /// QA: `MUQUN_QA_SWITCH=<asid>,<asid>,…` opens each session in turn, as
    /// a click on its row would, starting `MUQUN_QA_SWITCH_AFTER` seconds
    /// (default 60) after start and `MUQUN_QA_SWITCH_EVERY` (default 8) apart
    /// -- for measuring a session switch without driving the pointer.
    async fn qa_switch(self: Arc<Self>, list: String) {
        let secs = |var: &str, default: u64| {
            std::env::var(var)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let every = Duration::from_secs(secs("MUQUN_QA_SWITCH_EVERY", 8));
        tokio::time::sleep(Duration::from_secs(secs("MUQUN_QA_SWITCH_AFTER", 60))).await;
        for asid in list.split(',').map(str::trim).filter(|a| !a.is_empty()) {
            tracing::info!(asid, "qa: opening");
            self.inbox
                .push(Update::Ui(super::inbox::UiAction::Open(asid.to_string())));
            tokio::time::sleep(every).await;
        }
    }

    fn fetch_media_urls(&self, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        for url in urls {
            if !self.state().fetching.lock().unwrap().insert(url.clone()) {
                continue;
            }
            let (hub, inbox, fetching) = (
                Arc::clone(&self.hub),
                Arc::clone(&self.inbox),
                Arc::clone(&self.state().fetching),
            );
            let slots = picture_slots(&self.connection.lock().unwrap().computer.clone());
            crate::hub::spawn_connected(async move {
                let _slot = slots.acquire_owned().await;
                let landed = match hub.media(&url).await {
                    Ok(bytes) => super::media::target(&url)
                        .is_some_and(|path| super::media::write(&path, &bytes)),
                    Err(err) => {
                        tracing::debug!(%url, %err, "timeline picture unavailable");
                        // If a derivative `/preview` fails (e.g. unsupported
                        // codec/APNG or transient derivative error), fall back
                        // to `/original` so the thumbnail still renders.
                        if let Some(prefix) = url.strip_suffix("/preview") {
                            let original = format!("{prefix}/original");
                            match hub.media(&original).await {
                                Ok(bytes) => super::media::target(&original)
                                    .is_some_and(|path| super::media::write(&path, &bytes)),
                                Err(orig_err) => {
                                    tracing::debug!(url = %original, err = %orig_err, "timeline original picture unavailable");
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    }
                };
                fetching.lock().unwrap().remove(&url);
                if landed {
                    inbox.push(Update::MediaReady);
                }
            });
        }
    }

    /// Rows on their way to the UI: slimmed, and any picture only the
    /// gateway holds fetched into the media cache (the UI redraws when it
    /// lands).
    fn ready_rows(&self, items: &mut [muqun_gateway::agents::TimelineItem]) {
        super::compact::slim(items);
        let urls = super::media::missing(items);
        self.fetch_media_urls(urls);
    }

    /// Fetch remote gateway images carried by queued prompts so thumbnails and
    /// full-size previews work across computers.
    fn ready_inbox(&self, items: &[serde_json::Value]) {
        if items.is_empty() {
            return;
        }
        let parsed = super::compose::InboxItem::list(items);
        let remote = self.connection.lock().unwrap().computer != "local";
        let urls = super::media::missing_inbox(&parsed, remote);
        self.fetch_media_urls(urls);
    }

    /// A session's snapshot to the view, and its waiting prompts to the
    /// composer (the view keeps no inbox).
    fn push_snapshot(&self, mut snapshot: muqun_gateway::agents::ports::AgentSessionSnapshot) {
        if !self.connection_is_current() {
            return;
        }
        self.ready_rows(&mut snapshot.timeline);
        self.ready_inbox(&snapshot.inbox);
        self.state()
            .last_seq
            .lock()
            .unwrap()
            .insert(snapshot.info.asid.0.clone(), snapshot.seq);
        self.inbox.push(Update::Snapshot(Box::new(snapshot)));
    }

    async fn open(self: &Arc<Self>, asid: &AgentSessionId) {
        let started = std::time::Instant::now();
        let hub_auto = Arc::clone(&self.hub);
        let auto_asid = asid.clone();
        let inbox_auto = Arc::clone(&self.inbox);
        crate::hub::spawn_connected(async move {
            if let Ok(enabled) = hub_auto.auto_approve(&auto_asid).await {
                inbox_auto.push(Update::Composer(Box::new(
                    crate::model::compose::ComposerUpdate::AutoApprove {
                        asid: auto_asid.0,
                        enabled: Some(enabled),
                    },
                )));
            }
        });
        // Warm path: paint retained history now, wake the agent in the
        // background. Cold path still prepares, while the UI already shows
        // the opening placeholder or a desktop-cached timeline.
        match self.hub.peek(asid).await {
            Ok(Some(snapshot)) => {
                if !self.is_open(asid) {
                    return;
                }
                self.resolve_dirs(snapshot.info.directory.iter().cloned().collect(), false);
                self.push_snapshot(snapshot);
                self.watch_viewed(asid);
                tracing::info!(
                    asid = %asid.0,
                    ms = started.elapsed().as_millis() as u64,
                    cached = true,
                    "session open"
                );
                let hub = Arc::clone(&self.hub);
                let wake = asid.clone();
                let core = Arc::clone(self);
                crate::hub::spawn_connected(async move {
                    if let Err(err) = hub.wake(&wake).await {
                        tracing::debug!(asid = %wake.0, %err, "background wake after peek failed");
                    }
                    if core.is_open(&wake) {
                        if let Ok(fresh) = hub.snapshot(&wake).await {
                            if core.is_open(&wake) {
                                core.push_snapshot(fresh);
                            }
                        }
                    }
                });
                crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
            }
            Ok(None) => match self.hub.open(asid).await {
                Ok(snapshot) => {
                    if !self.is_open(asid) {
                        return;
                    }
                    self.resolve_dirs(snapshot.info.directory.iter().cloned().collect(), false);
                    self.push_snapshot(snapshot);
                    self.watch_viewed(asid);
                    tracing::info!(
                        asid = %asid.0,
                        ms = started.elapsed().as_millis() as u64,
                        cached = false,
                        "session open"
                    );
                    crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                    crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
                }
                Err(err) => {
                    if self.is_open(asid) {
                        self.inbox.push(Update::SessionOpenFailed {
                            asid: asid.0.clone(),
                            message: err.to_string(),
                        });
                        self.fail(err);
                    }
                }
            },
            Err(err) => {
                self.inbox.push(Update::SessionOpenFailed {
                    asid: asid.0.clone(),
                    message: err.to_string(),
                });
                self.fail(err);
            }
        }
    }

    /// The session is on screen: the active one or a split tile.
    fn is_open(&self, asid: &AgentSessionId) -> bool {
        if !self.connection_is_current() {
            return false;
        }
        self.state().active.lock().unwrap().as_ref() == Some(asid)
            || self.state().watched.lock().unwrap().contains(asid)
    }

    /// Mark the session read now, and again every [`VIEW_HEARTBEAT`] while it
    /// stays the open one. A newer call ends the heartbeat of an older one.
    fn watch_viewed(self: &Arc<Self>, asid: &AgentSessionId) {
        if !self.connection_is_current() {
            return;
        }
        let beat = self.state().beat.fetch_add(1, Ordering::SeqCst) + 1;
        let core = self.clone();
        let asid = asid.clone();
        crate::hub::spawn_connected(async move {
            loop {
                let open = core.is_open(&asid);
                if !open || core.state().beat.load(Ordering::SeqCst) != beat {
                    return;
                }
                if let Err(err) = core.hub.view(&asid).await {
                    tracing::debug!(asid = %asid.0, %err, "marking the session viewed failed");
                }
                tokio::time::sleep(VIEW_HEARTBEAT).await;
            }
        });
    }

    /// Hand the UI the rows newer than what it has, instead of a whole
    /// snapshot. False when the mirror cannot say (a resync, or an error),
    /// and the snapshot must be read.
    async fn catch_up(&self, asid: &AgentSessionId) -> bool {
        let after = self
            .state()
            .last_seq
            .lock()
            .unwrap()
            .get(&asid.0)
            .copied()
            .unwrap_or(0);
        if after == 0 {
            return false;
        }
        match self.hub.timeline_after(asid, after).await {
            Ok(mut found) if !found.resync => {
                self.ready_rows(&mut found.items);
                if !found.items.is_empty() {
                    self.state()
                        .last_seq
                        .lock()
                        .unwrap()
                        .entry(asid.0.clone())
                        .and_modify(|seq| *seq = (*seq).max(found.latest_seq))
                        .or_insert(found.latest_seq);
                    self.inbox
                        .push(Update::event(AgentDomainEvent::TimelineUpsert {
                            asid: asid.clone(),
                            items: found.items,
                            seq: found.latest_seq,
                        }));
                    true
                } else {
                    found.latest_seq <= after
                }
            }
            Ok(_) => false,
            Err(err) => {
                tracing::debug!(asid = %asid.0, %err, "catch-up failed; reading the snapshot");
                false
            }
        }
    }

    /// Fetch a single changed file's unified git patch on demand so clicking
    /// any file in the Git panel works for every agent (including agents whose
    /// native `vcs_diff` returns empty).
    async fn open_diff_file(self: Arc<Self>, asid: AgentSessionId, path: String) {
        let fetched = match tokio::time::timeout(
            LIST_TIMEOUT,
            self.hub.vcs_file_patch(&asid, &path, "working"),
        )
        .await
        {
            Ok(Ok(item)) if !item.patch.is_empty() => Some(item),
            _ => match tokio::time::timeout(
                LIST_TIMEOUT,
                self.hub.vcs_file_patch(&asid, &path, "branch"),
            )
            .await
            {
                Ok(Ok(item)) if !item.patch.is_empty() => Some(item),
                _ => None,
            },
        };
        if let Some(item) = fetched {
            self.inbox.push(Update::DiffFilePatch {
                asid: asid.0,
                file: super::types::DiffFile {
                    path: item.path,
                    added: item.additions,
                    removed: item.deletions,
                    patch: item.patch,
                },
            });
        } else {
            self.diff(asid).await;
        }
    }

    /// The open session's working-tree change count and patches. Falls back to
    /// agent-independent git (`vcs/files` + `vcs/file`) when the agent's native
    /// `vcs_diff` returns empty or unsupported.
    async fn diff(self: Arc<Self>, asid: AgentSessionId) {
        let mut files = match tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_diff(&asid)).await {
            Ok(Ok(files)) => files,
            Ok(Err(err)) => {
                tracing::debug!(asid = %asid.0, %err, "native vcs_diff unavailable; trying git");
                Vec::new()
            }
            Err(_) => {
                tracing::debug!(asid = %asid.0, "native vcs_diff timed out; trying git");
                Vec::new()
            }
        };

        if files.is_empty() {
            if let Ok(Ok(changed)) =
                tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_files(&asid, "working")).await
            {
                if !changed.files.is_empty() {
                    let mut assembled = Vec::with_capacity(changed.files.len().min(48));
                    for (idx, f) in changed.files.into_iter().take(48).enumerate() {
                        let patch = if idx < 16 && !f.binary {
                            match tokio::time::timeout(
                                std::time::Duration::from_secs(4),
                                self.hub.vcs_file_patch(&asid, &f.path, "working"),
                            )
                            .await
                            {
                                Ok(Ok(item)) => item.patch,
                                _ => String::new(),
                            }
                        } else {
                            String::new()
                        };
                        assembled.push(muqun_gateway::agents::ports::FileDiffItem {
                            path: f.path,
                            additions: f.added.unwrap_or(0) as usize,
                            deletions: f.removed.unwrap_or(0) as usize,
                            patch,
                        });
                    }
                    files = assembled;
                }
            }
        }

        if !files.is_empty() {
            self.inbox.push(Update::Diff(DiffStat {
                asid: asid.0,
                files: files.len(),
                added: files.iter().map(|f| f.additions).sum(),
                removed: files.iter().map(|f| f.deletions).sum(),
                paths: files
                    .into_iter()
                    .take(48)
                    .map(|f| super::types::DiffFile {
                        path: f.path,
                        added: f.additions,
                        removed: f.deletions,
                        patch: f.patch,
                    })
                    .collect(),
            }));
        }
    }

    /// One agent's own projects, for the sidebar: listed, their folders
    /// checked and resolved like session folders.
    async fn known_projects(self: &Arc<Self>, agent: String) {
        match tokio::time::timeout(LIST_TIMEOUT, self.hub.projects(&agent)).await {
            Ok(Ok(mut projects)) => {
                if crate::hub::is_local_connection() {
                    mark_missing(&mut projects).await;
                }
                let dirs = projects
                    .iter()
                    .filter(|p| !p.missing)
                    .map(|p| p.canonical.clone())
                    .collect();
                self.inbox.push(Update::KnownProjects { agent, projects });
                self.resolve_dirs(dirs, false);
            }
            Ok(Err(err)) => tracing::debug!(agent, %err, "no project list"),
            Err(_) => tracing::debug!(agent, "project list timed out"),
        }
    }

    /// Resolve session folders to their projects (`projects::resolve`) off
    /// the async threads; each folder once unless `again`.
    fn resolve_dirs(self: &Arc<Self>, dirs: Vec<String>, again: bool) {
        if !self.connection_is_current() || !crate::hub::is_local_connection() {
            return;
        }
        let fresh: Vec<String> = {
            let state = self.state();
            let mut resolved = state.resolved.lock().unwrap();
            dirs.into_iter()
                .filter(|d| !d.is_empty())
                .filter(|d| resolved.insert(d.clone()) || again)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        if fresh.is_empty() {
            return;
        }
        let core = self.clone();
        crate::hub::spawn_connected(async move {
            let started = std::time::Instant::now();
            let found = tokio::task::spawn_blocking(move || {
                fresh
                    .into_iter()
                    .map(|dir| {
                        let info = super::projects::resolve(std::path::Path::new(
                            dir.trim_end_matches(['/', '\\']),
                        ));
                        (dir.trim_end_matches(['/', '\\']).to_string(), info)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            match found {
                Ok(found) => {
                    tracing::debug!(
                        count = found.len(),
                        us = started.elapsed().as_micros() as u64,
                        "session folders resolved"
                    );
                    core.inbox.push(Update::Directories(found));
                }
                Err(err) => tracing::warn!("folder resolution failed: {err}"),
            }
        });
    }

    fn fail(&self, err: HubError) {
        tracing::warn!(%err, "hub call failed");
        let (unreachable, detail) = match &err {
            HubError::AgentUnavailable { .. } => (true, None),
            _ => (false, None),
        };
        self.inbox.push(Update::Error(UiError {
            message: err.to_string(),
            detail,
            unreachable,
        }));
    }

    async fn events(self: Arc<Self>) {
        let mut events = self.hub.events();
        loop {
            match events.recv().await {
                Ok(AgentDomainEvent::Resync { asid, reason }) => {
                    tracing::info!(asid = %asid.0, %reason, "resync requested");
                    self.resync(Some(&asid)).await;
                }
                Ok(event) => {
                    let active = self.state().active.lock().unwrap().clone();
                    let watched = self.state().watched.lock().unwrap().clone();
                    match &event {
                        AgentDomainEvent::SessionUpdated { info, .. } => {
                            self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                        }
                        // A turn ended in the open session: its changes moved.
                        AgentDomainEvent::StatusChanged { asid, status, .. }
                            if (active.as_ref() == Some(asid) || watched.contains(asid))
                                && *status == muqun_gateway::agents::AgentSessionStatus::Idle =>
                        {
                            crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                            crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
                            let core = self.clone();
                            let s_asid = asid.clone();
                            crate::hub::spawn_connected(async move {
                                if !core.catch_up(&s_asid).await {
                                    if let Ok(snapshot) = core.hub.snapshot(&s_asid).await {
                                        if core.is_open(&s_asid) {
                                            core.push_snapshot(snapshot);
                                        }
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                    if wanted(&event, active.as_ref(), &watched) {
                        if event.seq() != 0 {
                            self.state()
                                .last_seq
                                .lock()
                                .unwrap()
                                .entry(event.asid().0.clone())
                                .and_modify(|seq| *seq = (*seq).max(event.seq()))
                                .or_insert(event.seq());
                        }
                        let mut event = event;
                        match &mut event {
                            AgentDomainEvent::TimelineUpsert { items, .. } => {
                                self.ready_rows(items);
                            }
                            AgentDomainEvent::InboxChanged { items, .. } => {
                                self.ready_inbox(items);
                            }
                            _ => {}
                        }
                        self.inbox.push(Update::event(event));
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "event stream lagged; reading the session again");
                    self.resync(None).await;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Follow the hub's task changes: any of them (or a lag, or a resync)
    /// re-reads the task list, which stays the one source of the rows.
    async fn task_events(self: Arc<Self>, mut events: broadcast::Receiver<TaskHubEvent>) {
        loop {
            match events.recv().await {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => self.refresh_tasks_soon(),
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Re-read the task list in the background; a burst of events costs at
    /// most one read in flight and one after it.
    fn refresh_tasks_soon(self: &Arc<Self>) {
        if !self.state().retask.begin() {
            return;
        }
        let core = self.clone();
        crate::hub::spawn_connected(async move {
            loop {
                core.clone().refresh_tasks().await;
                if !core.state().retask.again() {
                    break;
                }
            }
        });
    }

    /// Read the active and watched session(s) again when `asid` is open (or unnamed),
    /// else -- or for an unnamed resync, also -- the lists.
    ///
    /// Re-reading never prepares the session: preparing a terminal-held ACP
    /// session starts another transcript follower, and every follower sends
    /// a resync each time the transcript moves, so answering resyncs with
    /// `open` doubled the followers -- and the reads -- every second the agent
    /// worked. Re-reads are also coalesced: a burst of resyncs costs at most
    /// one read in flight and one after it.
    async fn resync(self: &Arc<Self>, asid: Option<&AgentSessionId>) {
        let named = asid.filter(|x| !x.0.is_empty());
        let active = self.state().active.lock().unwrap().clone();
        let watched = self.state().watched.lock().unwrap().clone();
        let target_asids: Vec<AgentSessionId> = match named {
            Some(target) => {
                if active.as_ref() == Some(target) || watched.contains(target) {
                    vec![target.clone()]
                } else {
                    vec![]
                }
            }
            None => {
                let mut list = Vec::new();
                if let Some(ref a) = active {
                    list.push(a.clone());
                }
                for w in &watched {
                    if !list.contains(w) {
                        list.push(w.clone());
                    }
                }
                list
            }
        };
        let reread = !target_asids.is_empty();
        let named_target = named.cloned();
        if reread && self.state().reread.begin() {
            let core = self.clone();
            crate::hub::spawn_connected(async move {
                loop {
                    // Re-read the currently open sessions on every coalesced pass so a
                    // reconnect or session switch mid-flight never misses the visible pane.
                    let mut current_targets = Vec::new();
                    if let Some(ref target) = named_target {
                        if core.is_open(target) {
                            current_targets.push(target.clone());
                        }
                    } else {
                        if let Some(a) = core.state().active.lock().unwrap().clone() {
                            current_targets.push(a);
                        }
                        for w in core.state().watched.lock().unwrap().iter() {
                            if !current_targets.contains(w) {
                                current_targets.push(w.clone());
                            }
                        }
                    }
                    for asid in &current_targets {
                        if !core.is_open(asid) {
                            continue;
                        }
                        if !core.catch_up(asid).await {
                            match core.hub.snapshot(asid).await {
                                Ok(snapshot) => core.push_snapshot(snapshot),
                                Err(err) => {
                                    tracing::debug!(asid = %asid.0, %err, "resync read failed")
                                }
                            }
                        }
                    }
                    if !core.state().reread.again() {
                        break;
                    }
                }
            });
        }
        if (named.is_none() || !reread) && self.state().relist.begin() {
            let core = self.clone();
            crate::hub::spawn_connected(async move {
                loop {
                    core.clone().relist().await;
                    if !core.state().relist.again() {
                        break;
                    }
                }
            });
        }
    }

    /// Agents and every attached agent's sessions, finished before it
    /// returns (unlike [`Self::refresh`], which lists in the background).
    async fn relist(self: Arc<Self>) {
        if let Ok(agents) = self.hub.agents().await {
            self.inbox.push(Update::Agents(agents));
        }
        let attached = self.hub.attached().await.unwrap_or_default();
        let lists: Vec<_> = attached
            .into_iter()
            .map(|agent| crate::hub::spawn_connected(self.clone().list_sessions(agent)))
            .collect();
        for list in lists {
            let _ = list.await;
        }
    }

    async fn complete_directories(
        self: Arc<Self>,
        mut prefixes: watch::Receiver<Option<(crate::hub::ConnectionContext, String)>>,
    ) {
        while prefixes.changed().await.is_ok() {
            // Debounce: wait until the prefix stops changing.
            loop {
                match tokio::time::timeout(COMPLETION_DEBOUNCE, prefixes.changed()).await {
                    Ok(Ok(())) => continue,
                    Ok(Err(_)) => return,
                    Err(_) => break,
                }
            }
            let Some((connection, prefix)) = prefixes.borrow_and_update().clone() else {
                continue;
            };
            connection
                .scope(async {
                    if !self.connection_is_current() || !self.connected.load(Ordering::Acquire) {
                        return;
                    }
                    if prefix.trim().is_empty() {
                        // Nothing typed: nothing to suggest, and any earlier
                        // suggestions stop being offered.
                        self.inbox.push(Update::Completions {
                            prefix,
                            entries: Vec::new(),
                        });
                        return;
                    }
                    match self.hub.directories(&prefix).await {
                        Ok(found) => self.inbox.push(Update::Completions {
                            prefix,
                            entries: found.directories,
                        }),
                        Err(err) => tracing::debug!(%err, "directory completion failed"),
                    }
                })
                .await;
        }
    }

    fn edit(&self, edit: ConfigEdit) {
        let changed_login = match &edit {
            ConfigEdit::ComputerToken { computer, .. } | ConfigEdit::ForgetComputer(computer) => {
                Some(computer.clone())
            }
            _ => None,
        };
        self.config.apply_edit(edit);
        if let Some(computer) = changed_login {
            self.bump_remote_poll_epoch(&computer);
            self.fleet.invalidate(&computer);
            if self.connection.lock().unwrap().computer == computer {
                self.connected.store(false, Ordering::Release);
            }
        }
        self.edited();
    }

    fn edited(&self) {
        self.edits.send_modify(|n| *n += 1);
    }

    fn remote_gateway_for(&self, computer_id: &str) -> Result<Arc<crate::hub::RemoteHub>, String> {
        let trimmed = computer_id.trim();
        if matches!(trimmed, "" | "local" | "self" | "all") {
            return Err("Select a paired remote computer".into());
        }
        let cfg = self.config.get();
        let profile = cfg
            .computers
            .get(trimmed)
            .ok_or_else(|| format!("Computer '{trimmed}' is not configured"))?;
        let url = profile
            .url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Computer '{trimmed}' has no Gateway URL"))?;
        let token = profile
            .token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Computer '{trimmed}' has no pairing credential"))?;
        crate::hub::RemoteHub::for_gateway(crate::hub::LocalGateway {
            url: url.to_owned(),
            token: token.to_owned(),
            device_id: profile.device_id.clone(),
            transport_key: profile.transport_key.clone(),
        })
        .map_err(|err| err.to_string())
    }

    fn bump_remote_poll_epoch(&self, computer_id: &str) -> u64 {
        let mut epochs = self.remote_poll_epochs.lock().unwrap();
        let next = epochs.get(computer_id).copied().unwrap_or(0) + 1;
        epochs.insert(computer_id.to_owned(), next);
        next
    }

    fn current_remote_poll_epoch(&self, computer_id: &str) -> u64 {
        self.remote_poll_epochs
            .lock()
            .unwrap()
            .get(computer_id)
            .copied()
            .unwrap_or(0)
    }

    async fn poll_remote_after_restart(
        self: Arc<Self>,
        computer_id: String,
        channel: Option<String>,
        pre_generation: Option<String>,
        expected_version: Option<String>,
        epoch: u64,
    ) {
        const REMOTE_UPDATE_POLL_DELAYS: [Duration; 17] = [
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(3),
            Duration::from_secs(3),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
        ];
        const REMOTE_RESTART_POLL_DELAYS: [Duration; 9] = [
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(3),
            Duration::from_secs(4),
            Duration::from_secs(4),
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(5),
        ];
        let delays: &[Duration] = if expected_version.is_some() {
            &REMOTE_UPDATE_POLL_DELAYS
        } else {
            &REMOTE_RESTART_POLL_DELAYS
        };
        self.poll_remote_after_restart_with_delays(
            computer_id,
            channel,
            pre_generation,
            expected_version,
            epoch,
            delays,
        )
        .await;
    }

    async fn poll_remote_after_restart_with_delays(
        &self,
        computer_id: String,
        channel: Option<String>,
        pre_generation: Option<String>,
        expected_version: Option<String>,
        epoch: u64,
        delays: &[Duration],
    ) {
        let mut saw_disconnect = false;
        for (idx, delay) in delays.iter().enumerate() {
            tokio::time::sleep(*delay).await;
            if self.current_remote_poll_epoch(&computer_id) != epoch
                || !self.config.get().computers.contains_key(&computer_id)
            {
                return;
            }
            let result = match self.remote_gateway_for(&computer_id) {
                Ok(hub) => hub
                    .inspect_computer_admin(&computer_id, channel.as_deref(), true)
                    .await
                    .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                Err(err) => Err(err),
            };
            let last = idx + 1 >= delays.len();
            match result {
                Ok(insp) => {
                    let transitioned = match (&pre_generation, &insp.generation) {
                        (Some(pre), Some(cur)) => cur != pre,
                        _ => {
                            if let Some(exp) = &expected_version {
                                insp.gateway_version.as_deref() == Some(exp.as_str())
                                    || saw_disconnect
                            } else {
                                saw_disconnect || pre_generation.is_none()
                            }
                        }
                    };
                    if transitioned {
                        self.inbox.push(Update::RemoteComputerInspected {
                            computer_id,
                            result: Ok(insp),
                        });
                        return;
                    }
                    if last {
                        self.inbox.push(Update::RemoteComputerInspected {
                            computer_id,
                            result: Err(
                                "Timed out waiting for remote Gateway to restart.".to_owned()
                            ),
                        });
                        return;
                    }
                }
                Err(err) => {
                    saw_disconnect = true;
                    if last {
                        self.inbox.push(Update::RemoteComputerInspected {
                            computer_id,
                            result: Err(err),
                        });
                        return;
                    }
                }
            }
        }
    }

    /// Write the configuration once edits have stood still for
    /// [`SAVE_DEBOUNCE`]: dragging the sidebar or typing in a setting is
    /// many edits and one write.
    async fn save_config(self: Arc<Self>, mut edits: watch::Receiver<u64>) {
        while edits.changed().await.is_ok() {
            loop {
                match tokio::time::timeout(SAVE_DEBOUNCE, edits.changed()).await {
                    Ok(Ok(())) => continue,
                    Ok(Err(_)) => return,
                    Err(_) => break,
                }
            }
            let config = self.config.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || config.flush()).await {
                tracing::warn!("config save task failed: {err}");
            }
        }
    }
}

#[cfg(test)]
mod file_lookup_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use muqun_gateway::agents::AgentSessionStatus;

    fn id(s: &str) -> AgentSessionId {
        AgentSessionId(s.into())
    }

    pub(super) fn test_core() -> Arc<Core> {
        let backend = crate::hub::RemoteHub::start(crate::hub::LocalGateway {
            url: "http://127.0.0.1:1".into(),
            token: "test-only".into(),
            device_id: None,
            transport_key: None,
        })
        .unwrap();
        let hub = DynamicHub::new(backend);
        Arc::new(Core {
            connection: Mutex::new(hub.connection("local".into(), 0)),
            local_hub: None,
            fleet: Arc::new(super::super::fleet_attention::Fleet::default()),
            connection_generation: AtomicU64::new(0),
            connected: std::sync::atomic::AtomicBool::new(true),
            subscriptions: Mutex::new(Vec::new()),
            hub,
            inbox: Arc::new(Inbox::new()),
            config: ConfigStore::new(PathBuf::new(), DesktopConfig::default()),
            state: Mutex::new((0, Arc::new(ConnectionState::default()))),
            completions: watch::channel(None).0,
            edits: watch::channel(0).0,
            remote_poll_epochs: Mutex::new(HashMap::new()),
        })
    }

    #[tokio::test]
    async fn manual_pairing_uses_verified_identity_and_switches_once_after_saving() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let http = tokio::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = server.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim(), "GET /api/meta HTTP/1.1");
                let mut authorized = false;
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    authorized |= line
                        .trim()
                        .eq_ignore_ascii_case("Authorization: Bearer fixture");
                }
                assert!(authorized);
                let meta = r#"{"serverId":"lab-id","label":"Lab"}"#;
                socket.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{meta}", meta.len()).as_bytes()).await.unwrap();
            }
        });
        let core = test_core();
        let (tx, mut commands) = crate::model::commands::channel();
        let mut ui = crate::ui::UiState::new(tx);
        ui.open_manual_pairing();
        ui.pairing_busy = true;
        let verify = |id: &str| Command::PairComputerToken {
            attempt: 0,
            server_id: id.into(),
            url: url.clone(),
            token: "fixture".into(),
        };
        core.clone().run(verify("different-id")).await;
        ui.apply_updates(core.inbox.take());
        assert!(ui
            .pairing_error
            .as_deref()
            .is_some_and(|e| e.contains("mismatch")));
        assert_eq!(ui.current_computer(), "local");
        assert!(ui.cfg.computers.is_empty());

        ui.pairing_busy = true;
        core.clone().run(verify("")).await;
        ui.apply_updates(core.inbox.take());
        http.await.unwrap();
        assert_eq!(ui.current_computer(), "lab-id");
        let mut switched = 0;
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                Command::Edit(edit) => core.edit(edit),
                Command::SwitchComputer(id) => {
                    assert_eq!(id, "lab-id");
                    let saved = core.config.get();
                    let profile = &saved.computers[&id];
                    assert_eq!(profile.url.as_deref(), Some(url.as_str()));
                    assert_eq!(profile.token.as_deref(), Some("fixture"));
                    assert_eq!(profile.name, "Lab");
                    switched += 1;
                }
                _ => {}
            }
        }
        assert_eq!(switched, 1);
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("desktop.json");
        core.config.get().save(&path).unwrap();
        let restored = DesktopConfig::load(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        assert_eq!(restored.current_computer, "lab-id");
        assert!(crate::configured_remote_hub(&restored).unwrap().is_some());

        ui.open_manual_pairing();
        ui.pairing_busy = true;
        ui.pairing_attempt = 2;
        ui.apply_updates(vec![Update::ComputerPairingOutcome {
            attempt: 1,
            url: url.clone(),
            result: Err("late response".into()),
        }]);
        assert!(ui.pairing_error.is_none() && ui.pairing_busy);
    }

    #[tokio::test]
    async fn a_late_reader_cannot_change_the_new_computers_view_or_sequence() {
        let core = test_core();
        let old = core.connection.lock().unwrap().clone();
        let old_state = core.state();
        *old_state.active.lock().unwrap() = Some(id("shared-id"));
        let current = Arc::new(ConnectionState::default());
        *current.active.lock().unwrap() = Some(id("shared-id"));
        current
            .last_seq
            .lock()
            .unwrap()
            .insert("shared-id".into(), 5);
        *core.state.lock().unwrap() = (1, current.clone());
        old.scope(async {
            assert!(!core.is_open(&id("shared-id")));
            // A reader already holding the old state and one resuming after an
            // await both write outside the current computer's state.
            old_state
                .last_seq
                .lock()
                .unwrap()
                .insert("shared-id".into(), 90);
            core.state()
                .last_seq
                .lock()
                .unwrap()
                .insert("shared-id".into(), 100);
            core.resolve_dirs(vec!["/not-on-the-current-computer".into()], false);
            core.watch_viewed(&id("shared-id"));
        })
        .await;
        assert_eq!(current.last_seq.lock().unwrap().get("shared-id"), Some(&5));
        assert!(current.resolved.lock().unwrap().is_empty());
        assert_eq!(current.beat.load(Ordering::SeqCst), 0);
        assert!(core.inbox.is_empty());
    }

    #[tokio::test]
    async fn failed_switch_rejects_open_and_returns_unsent_prompt_to_its_composer() {
        let core = test_core();
        core.clone()
            .switch_computer("missing-computer".into())
            .await;
        let context = core.connection.lock().unwrap().clone();
        context
            .scope(async {
                core.clone()
                    .run(Command::OpenSession(id("old-computers-session")))
                    .await;
                core.clone()
                    .run(Command::Compose(ComposeCommand::Submit {
                        token: 71,
                        target: Target::Session(id("old-computers-session")),
                        deliver: Deliver::Prompt("must not be sent".into()),
                        attachments: Vec::new(),
                        computer_ids: Vec::new(),
                        delivery: None,
                        auto_approve: false,
                    }))
                    .await;
            })
            .await;
        assert!(!core.connected.load(Ordering::Acquire));
        assert!(core.state().active.lock().unwrap().is_none());
        let updates = core.inbox.take();
        let batch = updates
            .into_iter()
            .find_map(|update| match update {
                Update::Computer {
                    computer, updates, ..
                } if computer == "missing-computer" => Some(updates),
                _ => None,
            })
            .expect("errors and receipts belong to the attempted computer");
        assert!(batch.iter().any(|update| matches!(update, Update::SessionOpenFailed { asid, .. } if asid == "old-computers-session")));
        assert!(batch.iter().any(|update| matches!(update, Update::Composer(value) if matches!(**value, ComposerUpdate::Submitted { token: 71, ok: false }))));
    }

    #[test]
    fn a_burst_of_requests_runs_once_and_once_more() {
        let c = Coalesce::default();
        assert!(c.begin(), "the first starts");
        assert!(!c.begin() && !c.begin(), "the rest fold in");
        assert!(c.again(), "one more run for everything asked meanwhile");
        assert!(!c.again(), "then it is done");
        assert!(c.begin(), "and a later request starts again");
    }

    #[test]
    fn only_the_open_session_streams_its_timeline_to_the_ui() {
        let upsert = |asid: &str| AgentDomainEvent::TimelineUpsert {
            asid: id(asid),
            items: vec![],
            seq: 1,
        };
        assert!(wanted(&upsert("open"), Some(&id("open")), &[]));
        assert!(!wanted(&upsert("other"), Some(&id("open")), &[]));
        assert!(!wanted(&upsert("other"), None, &[]));
        assert!(
            wanted(&upsert("other"), Some(&id("open")), &[id("other")]),
            "a split tile's session streams too"
        );
        let status = AgentDomainEvent::StatusChanged {
            asid: id("other"),
            status: AgentSessionStatus::Busy,
            error: None,
            seq: 1,
        };
        assert!(
            wanted(&status, Some(&id("open")), &[]),
            "a row shows status"
        );
        let removed = |asid: &str| AgentDomainEvent::TimelineRemoved {
            asid: id(asid),
            ids: vec!["x".into()],
            seq: 2,
        };
        assert!(wanted(&removed("open"), Some(&id("open")), &[]));
        assert!(!wanted(&removed("other"), Some(&id("open")), &[]));
        let resolved = AgentDomainEvent::FormResolved {
            asid: id("open"),
            form_id: "f".into(),
            reason: None,
            seq: 3,
        };
        assert!(
            wanted(&resolved, Some(&id("open")), &[]),
            "the open session's forms"
        );
    }

    #[test]
    fn split_tiles_all_stream_regardless_of_which_is_focused() {
        let upsert = |asid: &str| AgentDomainEvent::TimelineUpsert {
            asid: id(asid),
            items: vec![],
            seq: 1,
        };
        let tiles = vec![id("tile-a"), id("tile-b")];
        // When tile-a is focused:
        assert!(wanted(&upsert("tile-a"), Some(&id("tile-a")), &tiles));
        assert!(wanted(&upsert("tile-b"), Some(&id("tile-a")), &tiles));
        assert!(!wanted(&upsert("tile-c"), Some(&id("tile-a")), &tiles));

        // When tile-b is focused:
        assert!(wanted(&upsert("tile-a"), Some(&id("tile-b")), &tiles));
        assert!(wanted(&upsert("tile-b"), Some(&id("tile-b")), &tiles));
        assert!(!wanted(&upsert("tile-c"), Some(&id("tile-b")), &tiles));
    }

    #[test]
    fn targeted_saves_do_not_touch_config_json_on_ui_or_computer_edits() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let state_dir = root.path().join("state");
        let store = ConfigStore::open(&config_dir, &state_dir);

        let custom_jsonc =
            "{\n  // keep my comment\n  \"appearance\": {\n    \"scheme\": \"dark\",\n  },\n}\n";
        std::fs::write(store.user_config_path(), custom_jsonc).unwrap();
        // Reload once so store picks up digest and config.
        let reloaded = store.reload_user_config().unwrap();
        assert!(matches!(
            reloaded,
            UiAction::UserConfigReloaded {
                broken: None,
                config: Some(_),
                ..
            }
        ));

        // UI state and credential edits must NOT touch config.json.
        store.apply_edit(ConfigEdit::SidebarWidth(315.0));
        store.apply_edit(ConfigEdit::Draft {
            key: "start".into(),
            text: "draft text".into(),
        });
        store.apply_edit(ConfigEdit::ComputerToken {
            computer: "mini".into(),
            label: "Mini".into(),
            url: "https://mini.example".into(),
            token: "tok-secret".into(),
            device_id: None,
            transport_key: None,
        });
        store.flush_checked().unwrap();

        assert_eq!(
            std::fs::read_to_string(store.user_config_path()).unwrap(),
            custom_jsonc,
            "UI and computer edits must preserve user comments in config.json"
        );
        assert!(store.ui_state_path().is_file());
        assert!(store.computers_path().is_file());
        let ui_raw = std::fs::read_to_string(store.ui_state_path()).unwrap();
        assert!(ui_raw.contains("draft text"));
        let creds_raw = std::fs::read_to_string(store.computers_path()).unwrap();
        assert!(creds_raw.contains("tok-secret"));
    }

    #[test]
    fn self_write_digest_is_ignored_and_broken_config_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let state_dir = root.path().join("state");
        let store = ConfigStore::open(&config_dir, &state_dir);

        // Self-write via apply_edit + flush_checked must be ignored by poll_user_config.
        store.apply_edit(ConfigEdit::Scheme(crate::config::Scheme::Dark));
        store.flush_checked().unwrap();
        assert!(
            store.poll_user_config().is_none(),
            "self-write digest must be ignored by watcher"
        );

        // External broken syntax edit surfaces error once without clobbering good settings.
        let broken_text = "{\n  \"appearance\": {\n    \"scheme\": invalid_value\n  }\n}\n";
        std::fs::write(store.user_config_path(), broken_text).unwrap();
        let first = store
            .poll_user_config()
            .expect("first broken poll must notify");
        match first {
            UiAction::UserConfigReloaded {
                config,
                broken,
                recovered,
                toast_error,
                ..
            } => {
                assert!(config.is_none());
                assert!(!recovered);
                let err = broken.expect("broken error present");
                assert!(err.contains("line 3"), "got: {err}");
                assert_eq!(toast_error.as_deref(), Some(err.as_str()));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            store.get().appearance.scheme,
            crate::config::Scheme::Dark,
            "last valid in-memory config stays intact"
        );

        // Second poll of unchanged or identically-broken file must not spam toast.
        assert!(store.poll_user_config().is_none());

        // While broken, UI and UserConfig edits MUST NEVER overwrite broken config.json,
        // while ui-state.json / computers.json still save cleanly.
        store.apply_edit(ConfigEdit::Language(crate::config::Language::Fr));
        store.apply_edit(ConfigEdit::SidebarWidth(330.0));
        store.flush_checked().unwrap();
        assert_eq!(
            std::fs::read_to_string(store.user_config_path()).unwrap(),
            broken_text,
            "broken config.json must never be overwritten"
        );
        let ui_state = crate::config::UiStateFile::load(store.ui_state_path()).unwrap();
        assert_eq!(ui_state.ui.sidebar_width, 330.0);

        // Fixing config.json recovers cleanly and clears user_config_broken.
        std::fs::write(
            store.user_config_path(),
            "{\n  // fixed\n  \"general\": { \"language\": \"ja\", },\n}\n",
        )
        .unwrap();
        let recovered_action = store.poll_user_config().expect("recovery should notify");
        match recovered_action {
            UiAction::UserConfigReloaded {
                config,
                broken,
                recovered,
                toast_error,
                ..
            } => {
                assert!(broken.is_none());
                assert!(recovered);
                assert!(toast_error.is_none());
                assert_eq!(
                    config.unwrap().general.language,
                    crate::config::Language::Ja
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(store.user_config_broken().is_none());
        assert_eq!(store.get().general.language, crate::config::Language::Ja);
        // Preserves UI state across reload!
        assert_eq!(store.get().ui.sidebar_width, 330.0);
    }

    #[tokio::test]
    async fn rename_and_delayed_reinspect_update_config_and_inbox() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let version_after_restart = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let version_flag = version_after_restart.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let version_flag = version_flag.clone();
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(&mut stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if len > 0 {
                        let mut buf = vec![0u8; len];
                        let _ = reader.read_exact(&mut buf).await;
                    }
                    let (status, json_body) = match (method.as_str(), path.as_str()) {
                        ("PATCH", "/api/meta") => (200, r#"{"label":"Renamed Box"}"#.to_owned()),
                        ("GET", "/api/meta") => {
                            let (ver, gen) = if version_flag.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                ("0.14.2", "gen-new")
                            } else {
                                ("0.14.1", "gen-old")
                            };
                            (
                                200,
                                format!(
                                    r#"{{"gatewayVersion":"{ver}","generation":"{gen}","label":"Renamed Box","capabilities":["remote_gateway_update_v1"]}}"#
                                ),
                            )
                        }
                        ("GET", "/api/system/update") => (
                            200,
                            r#"{"current_version":"0.14.2","latest_version":"0.14.2","update_available":false,"channel":"stable","can_self_update":true,"can_restart":true,"active_tasks":0,"active_pty_sessions":0}"#.to_owned(),
                        ),
                        ("GET", "/api/fleet/settings") => (200, r#"{"accept_delegations":true}"#.to_owned()),
                        ("GET", "/api/pairings") => (200, r#"{"devices":[]}"#.to_owned()),
                        _ => (404, "{}".to_owned()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let core = test_core();
        core.connected.store(false, Ordering::Release);
        core.config.change_targets(SaveTargets::COMPUTERS, |cfg| {
            cfg.computers.insert(
                "mini".into(),
                crate::config::ComputerProfile {
                    name: "Old Mini".into(),
                    url: Some(url),
                    token: Some("tok".into()),
                    ..Default::default()
                },
            );
        });

        // Rename works even while active hub is disconnected (`!self.connected`),
        // and updates ConfigStore profile name.
        core.clone()
            .run(Command::RenameRemoteGateway {
                computer_id: "mini".into(),
                name: "Renamed Box".into(),
            })
            .await;
        assert_eq!(
            core.config.get().computers.get("mini").unwrap().name,
            "Renamed Box"
        );
        let drained = core.inbox.take();
        assert!(drained.iter().any(|u| matches!(
            u,
            Update::RemoteComputerAction {
                computer_id,
                action: crate::model::inbox::RemoteComputerActionKind::Rename,
                result: Ok(crate::model::inbox::RemoteActionOutcome::Renamed(name)),
            } if computer_id == "mini" && name == "Renamed Box"
        )));

        // Delayed re-inspect skips unchanged pre-update generation on tick 1 and completes once generation bumps.
        let epoch = core.bump_remote_poll_epoch("mini");
        let flag_for_flip = version_after_restart.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            flag_for_flip.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        core.poll_remote_after_restart_with_delays(
            "mini".into(),
            None,
            Some("gen-old".into()),
            Some("0.14.2".into()),
            epoch,
            &[Duration::from_millis(10), Duration::from_millis(35)],
        )
        .await;
        let drained = core.inbox.take();
        assert!(drained.iter().any(|u| matches!(
            u,
            Update::RemoteComputerInspected {
                computer_id,
                result: Ok(insp),
            } if computer_id == "mini"
                && insp.gateway_version.as_deref() == Some("0.14.2")
                && insp.generation.as_deref() == Some("gen-new")
        )));
        server.abort();
    }
}
