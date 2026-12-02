use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::client::OpencodeClient;
use super::client::SessionListFilter;
use super::discovery::OpencodeEndpoint;
use super::mapper;
use crate::agents::domain::{
    AgentCatalog, AgentProject, AgentSessionInfo, ModelRef, PermissionDecision, SessionPage,
    SessionQuery,
};
use crate::agents::ports::agent::{AgentError, AgentFuture, AgentPort, FileDiffItem};

/// The permission action OpenCode raises when a tool reaches outside the
/// session's own directory.
const EXTERNAL_DIRECTORY_ACTION: &str = "external_directory";

fn map_session_list(raw: &[Value]) -> Result<Vec<AgentSessionInfo>, AgentError> {
    raw.iter()
        .map(|session| {
            mapper::map_session(session)
                .ok_or_else(|| AgentError::Protocol("Failed to parse listed session".into()))
        })
        .collect()
}

/// How long a missing directory stays quiet in the log after being reported
/// once. A phone polling a screen whose folder is gone would otherwise write a
/// line per read, and nothing new is learned after the first.
const MISSING_DIRECTORY_LOG_INTERVAL: Duration = Duration::from_secs(300);

/// Directories already reported gone, and when.
static MISSING_REPORTED: std::sync::OnceLock<Mutex<HashMap<String, std::time::Instant>>> =
    std::sync::OnceLock::new();

/// Is this workspace directory still on the host?
///
/// Every directory-scoped read OpenCode offers answers a bare HTTP 500 with an
/// empty body when the directory has been deleted, which the gateway relayed
/// as `502 agent_error` with nothing after the colon -- the user was
/// told the agent had failed when their folder had simply gone. One `stat`
/// ahead of the call turns that into a 404 that says which folder.
///
/// A path that exists but cannot be read is treated as present: the guard is
/// for "it is not there", not for permissions, and OpenCode's own answer is
/// the better one for anything else.
pub(crate) fn check_directory(directory: Option<&str>) -> Result<(), AgentError> {
    let Some(directory) = directory.map(str::trim).filter(|d| !d.is_empty()) else {
        return Ok(());
    };
    if std::path::Path::new(directory).is_dir() {
        return Ok(());
    }
    report_missing_directory(directory);
    Err(AgentError::WorkspaceMissing(directory.to_string()))
}

/// Say it once, at INFO. A folder that is gone is news the first time and
/// noise every time after, and it is not a warning: nothing is broken.
fn report_missing_directory(directory: &str) {
    let seen = MISSING_REPORTED.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut seen) = seen.lock() else {
        return;
    };
    if should_report_missing(&mut seen, directory, std::time::Instant::now()) {
        tracing::info!(directory, "workspace directory is gone; answering 404");
    }
}

/// Whether this directory is due another line, and book-keeping for the next
/// time. Separated from the logging so the rate limit can be tested without
/// reading a log.
fn should_report_missing(
    seen: &mut HashMap<String, std::time::Instant>,
    directory: &str,
    now: std::time::Instant,
) -> bool {
    let due = seen
        .get(directory)
        .map(|last| now.duration_since(*last) >= MISSING_DIRECTORY_LOG_INTERVAL)
        .unwrap_or(true);
    if !due {
        return false;
    }
    // Bounded: a client could otherwise name a new directory every request.
    if seen.len() > 256 {
        seen.retain(|_, last| now.duration_since(*last) < MISSING_DIRECTORY_LOG_INTERVAL);
    }
    seen.insert(directory.to_string(), now);
    true
}

/// Whether a directory is inside a git working tree.
///
/// OpenCode does not distinguish: `GET /api/vcs/diff` answers `200` with an
/// empty list both for a clean repository and for a directory that is not a
/// repository at all, so the app could not tell "no changes" from "nothing to
/// have changes in". Walking up for a `.git` entry is what git itself does,
/// and it covers a subdirectory of a repo and a worktree's `.git` file as well
/// as a plain `.git` directory.
pub(crate) fn is_git_worktree(directory: &str) -> bool {
    let mut current = Some(std::path::Path::new(directory));
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return true;
        }
        current = dir.parent();
    }
    false
}

/// How long to wait between asking `GET /api/agent` again while its answer is
/// still filling in. About a second and a half in total, which covers the
/// settlement measured on 2.0.1 with room to spare, and is bounded because a
/// catalog request is a user waiting on a picker.
const AGENT_SETTLE_BACKOFF: &[Duration] = &[
    Duration::from_millis(120),
    Duration::from_millis(250),
    Duration::from_millis(400),
    Duration::from_millis(750),
];

/// Every entry in `floor` that `scoped` has not got.
///
/// Naming a directory scopes the catalog *up* -- the global entries plus the
/// project's own -- so anything missing from the scoped answer that the
/// unscoped one had is an answer that has not finished arriving. Entries are
/// matched on `id`, or on `name` for the surfaces that use that instead.
fn missing_ids(scoped: &[Value], floor: &[Value]) -> Vec<String> {
    let key = |v: &Value| {
        v.get("id")
            .or_else(|| v.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let have: HashSet<String> = scoped.iter().filter_map(key).collect();
    floor
        .iter()
        .filter_map(key)
        .filter(|id| !have.contains(id))
        .collect()
}

/// How long a built catalog is reused.
///
/// Rebuilding it is eight calls into OpenCode, and the app asks for it on
/// every foreground -- the measured cost was the same 16 ms whether the answer
/// was a 200 or a 304, because the work happened before the tag was compared.
/// Short, because the honest invalidation is the agent's own events and this
/// is only the floor under them.
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(30);

/// One directory's catalog and when it was built.
type CachedCatalog = (std::time::Instant, AgentCatalog);

#[derive(Clone, Debug)]
struct ObservedOpencodeRateLimit {
    observed_at_ms: u64,
    resets_at_ms: Option<u64>,
    reason: String,
}

pub struct OpencodeDriver {
    client: Arc<OpencodeClient>,
    /// Sessions whose ruleset already carries the uploads allowance. The work
    /// is two HTTP calls, so it is done once per session per attached agent
    /// rather than on every prompt; a reconnect builds a new driver and primes
    /// again, which is the cheap side to be wrong on.
    primed: Mutex<HashSet<String>>,
    /// Built catalogs by directory. See [`CATALOG_CACHE_TTL`]; cleared
    /// outright whenever OpenCode says a catalog surface changed.
    catalog_cache: Mutex<HashMap<String, CachedCatalog>>,
    /// Where `load_earlier_timeline` stands per session.
    earlier: Mutex<HashMap<String, EarlierCursor>>,
    /// Remembered session directories so `get_vcs_diff` avoids an extra
    /// `GET /api/session/{id}` roundtrip when the session was already loaded.
    session_dirs: Mutex<HashMap<String, String>>,
    /// Latest context usage observed from `get_timeline` messages so opening a
    /// session populates `info.context_usage` without an extra `/context` read.
    context_usage: Mutex<HashMap<String, crate::agents::domain::SessionContextUsage>>,
    rate_limit: Mutex<Option<ObservedOpencodeRateLimit>>,
    limits_epoch: AtomicU64,
    #[cfg(test)]
    limits_test: Mutex<Option<super::account_limits::TestOverrides>>,
}

/// The newest messages of a session delivered so far. OpenCode's message
/// route takes `limit` and `order` and no cursor, so the page below is
/// read as the newest `held + page` messages and cut at the oldest one
/// held; `oldest_id` is where that cut falls.
#[derive(Clone)]
struct EarlierCursor {
    held: usize,
    oldest_id: String,
    /// The last read answered fewer than asked: nothing lies below.
    exhausted: bool,
}

/// Maximum caller-requested page size, not a total conversation limit.
const MAX_HISTORY_MESSAGES: usize = 2000;
/// How many older messages one `load_earlier_timeline` adds.
const EARLIER_PAGE_MESSAGES: usize = 80;

fn message_id(message: &Value) -> Option<&str> {
    message
        .get("id")
        .or_else(|| message.pointer("/info/id"))
        .and_then(Value::as_str)
}

impl OpencodeDriver {
    pub fn new(endpoint: OpencodeEndpoint) -> Self {
        Self {
            client: Arc::new(OpencodeClient::new(endpoint)),
            primed: Mutex::new(HashSet::new()),
            catalog_cache: Mutex::new(HashMap::new()),
            earlier: Mutex::new(HashMap::new()),
            session_dirs: Mutex::new(HashMap::new()),
            context_usage: Mutex::new(HashMap::new()),
            rate_limit: Mutex::new(None),
            limits_epoch: AtomicU64::new(0),
            #[cfg(test)]
            limits_test: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_limits_test_overrides(
        &self,
        overrides: super::account_limits::TestOverrides,
    ) {
        *self.limits_test.lock().unwrap_or_else(|p| p.into_inner()) = Some(overrides);
    }

    pub(crate) fn note_error(&self, error: Option<&crate::agents::domain::AgentErrorInfo>) {
        self.note_error_at(error, crate::tasks::domain::now_ms());
    }

    pub(crate) fn note_error_at(
        &self,
        error: Option<&crate::agents::domain::AgentErrorInfo>,
        now_ms: u64,
    ) {
        let Some(err) = error else {
            return;
        };
        let is_rate_limit = err.name == "provider.rate_limit"
            || (err.retry_after_ms.is_some()
                && crate::orchestration::is_quota_or_capacity_error(&err.message));
        if !is_rate_limit {
            return;
        }
        let reason = {
            let trimmed = err.name.trim();
            if trimmed.is_empty() {
                "rate_limit".to_owned()
            } else {
                trimmed.chars().take(256).collect()
            }
        };
        let resets_at_ms = err.retry_after_ms.and_then(|d| now_ms.checked_add(d));
        *self.rate_limit.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(ObservedOpencodeRateLimit {
                observed_at_ms: now_ms,
                resets_at_ms,
                reason,
            });
        self.limits_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn clear_rate_limit(&self) {
        let mut guard = self.rate_limit.lock().unwrap_or_else(|p| p.into_inner());
        if guard.take().is_some() {
            self.limits_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn has_active_rate_limit(&self) -> bool {
        self.active_rate_limit_at(crate::tasks::domain::now_ms())
            .is_some()
    }

    fn active_rate_limit_at(&self, now_ms: u64) -> Option<ObservedOpencodeRateLimit> {
        let guard = self.rate_limit.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.as_ref()?;
        let active = match entry.resets_at_ms {
            Some(at) => at > now_ms,
            None => now_ms.saturating_sub(entry.observed_at_ms) < 60_000,
        };
        active.then(|| entry.clone())
    }

    fn account_limits_at(
        &self,
        now_ms: u64,
    ) -> Result<crate::agents::domain::account_limits::AccountLimits, AgentError> {
        use crate::agents::domain::account_limits::{
            AccountLimit, AccountLimitWindow, AccountLimits,
        };
        let Some(entry) = self.active_rate_limit_at(now_ms) else {
            return Err(AgentError::Unsupported("OpenCode account limits".into()));
        };
        let windows = entry
            .resets_at_ms
            .into_iter()
            .map(|at| AccountLimitWindow {
                id: "cooldown".into(),
                label: None,
                unit: "percent".into(),
                used: Some(100.0),
                limit: Some(100.0),
                remaining: Some(0.0),
                window_duration_minutes: None,
                resets_at_ms: Some(at),
            })
            .collect();
        Ok(AccountLimits {
            status: "available",
            reason: None,
            observed_at_ms: entry.observed_at_ms,
            ordinary_usage_allowed: Some(false),
            reset_credits: None,
            limits: vec![AccountLimit {
                id: "opencode-rate-limit".into(),
                name: None,
                plan_type: None,
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: Some(entry.reason),
                windows,
            }],
        })
    }

    fn remember_context_usage(
        &self,
        session_id: &str,
        usage: Option<crate::agents::domain::SessionContextUsage>,
    ) {
        let Some(usage) = usage else {
            return;
        };
        let mut map = self.context_usage.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= 256 && !map.contains_key(session_id) {
            map.clear();
        }
        map.insert(session_id.to_string(), usage);
    }

    fn remember_session_dir(&self, session_id: &str, directory: Option<&str>) {
        let Some(dir) = directory.filter(|d| !d.is_empty()) else {
            return;
        };
        let mut dirs = self.session_dirs.lock().unwrap_or_else(|p| p.into_inner());
        if dirs.len() > 2048 && !dirs.contains_key(session_id) {
            dirs.clear();
        }
        dirs.insert(session_id.to_owned(), dir.to_owned());
    }

    /// Remember the newest `messages` as delivered for `session_id`. A
    /// shallower read than one already held (the end-of-run refetch of the
    /// newest few) does not move the cursor back up.
    fn hold_newest(&self, session_id: &str, messages: &[Value], asked: usize) {
        let Some(oldest_id) = messages.first().and_then(message_id) else {
            return;
        };
        let mut earlier = self.earlier.lock().unwrap_or_else(|p| p.into_inner());
        if earlier
            .get(session_id)
            .is_some_and(|held| held.held >= messages.len())
        {
            return;
        }
        earlier.insert(
            session_id.to_owned(),
            EarlierCursor {
                held: messages.len(),
                oldest_id: oldest_id.to_owned(),
                exhausted: messages.len() < asked,
            },
        );
    }

    pub fn client(&self) -> &OpencodeClient {
        &self.client
    }

    /// Let the agent read the gateway's own upload directory without asking.
    ///
    /// An attachment sent from the app is written into the gateway's upload
    /// directory and handed to OpenCode as a host path. That path is outside
    /// the session's directory, so the first tool that opens it raises
    /// `permission.asked` for `external_directory` -- an approval prompt for
    /// the file the user just attached themselves, which is not a decision
    /// anyone is in a position to make usefully. The folder is ours, its
    /// contents are what this device uploaded, and nothing else is granted:
    /// the rule names that one directory and no other.
    ///
    /// The `PUT` replaces the whole session ruleset, so what is already there
    /// is read first and sent back with this rule appended. A session that
    /// already carries it is left alone.
    async fn prime_uploads_permission(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        {
            let Ok(primed) = self.primed.lock() else {
                return;
            };
            if primed.contains(session_id) {
                return;
            }
        }

        let Ok(uploads) = crate::uploads_dir() else {
            tracing::debug!("no upload directory to allow; skipping permission priming");
            return;
        };
        let resource = format!("{}/*", uploads.to_string_lossy());

        let existing = match self.client.get_session_permission_rules(session_id).await {
            Ok(rules) => rules,
            Err(err) => {
                // Not fatal: without the rule the agent still asks, which is
                // the behaviour this replaces, not something it breaks.
                tracing::debug!(session_id, %err, "could not read session permission rules");
                return;
            }
        };

        let Some(rules) = merge_uploads_rule(&existing, &resource) else {
            tracing::debug!(
                session_id,
                resource,
                "uploads already allowed for this session"
            );
            self.mark_primed(session_id);
            return;
        };

        match self
            .client
            .set_session_permission_rules(session_id, &rules)
            .await
        {
            Ok(()) => {
                tracing::debug!(
                    session_id,
                    resource,
                    rules = rules.len(),
                    "allowed the gateway upload directory for this session"
                );
                self.mark_primed(session_id);
            }
            Err(err) => {
                tracing::debug!(session_id, %err, "could not set session permission rules");
            }
        }
    }

    fn mark_primed(&self, session_id: &str) {
        if let Ok(mut primed) = self.primed.lock() {
            primed.insert(session_id.to_string());
        }
    }

    fn cached_catalog(&self, key: &str) -> Option<AgentCatalog> {
        let cache = self.catalog_cache.lock().ok()?;
        let (built, catalog) = cache.get(key)?;
        (built.elapsed() < CATALOG_CACHE_TTL).then(|| catalog.clone())
    }

    fn remember_catalog(&self, key: String, catalog: AgentCatalog) {
        if let Ok(mut cache) = self.catalog_cache.lock() {
            cache.retain(|_, (built, _)| built.elapsed() < CATALOG_CACHE_TTL);
            cache.insert(key, (std::time::Instant::now(), catalog));
        }
    }

    /// Drop every cached catalog.
    ///
    /// Called when OpenCode says something in one changed -- an agent,
    /// command, skill, provider or the config itself. The TTL is the floor;
    /// this is the part that makes the cache honest, because a user who edits
    /// an agent file expects to see it in the picker, not in thirty seconds.
    pub fn invalidate_catalog(&self) {
        if let Ok(mut cache) = self.catalog_cache.lock() {
            cache.clear();
        }
    }

    /// Seed and inspect the cache, for the tests that check invalidation
    /// without standing up an agent to build a real catalog from.
    #[cfg(test)]
    pub fn remember_test_catalog(&self, key: &str) {
        self.remember_catalog(
            key.to_string(),
            AgentCatalog {
                models: Vec::new(),
                modes: Vec::new(),
                mcp: Vec::new(),
                skills: Vec::new(),
                providers: Vec::new(),
                commands: Vec::new(),
                defaults: Default::default(),
            },
        );
    }

    #[cfg(test)]
    pub fn has_cached_catalog(&self, key: &str) -> bool {
        self.cached_catalog(key).is_some()
    }

    /// A catalog list, asked again until the answer has finished arriving.
    ///
    /// These lists are snapshots, and OpenCode's own spec warns a snapshot
    /// "may precede initial plugin settlement". Measured on 2.0.1, a directory
    /// nothing has opened yet answers in stages roughly four hundred
    /// milliseconds apart: agents go `[]`, then the seven built-ins, then the
    /// user's own; skills go from a handful to all of them. The gateway used
    /// to hand over whichever stage it happened to catch -- which is why a
    /// user-defined agent went missing from the picker while the built-ins
    /// were all present, and why naming a directory could return nothing.
    ///
    /// So "not empty" is not the test. The unscoped list is the floor: naming
    /// a directory scopes the catalog *up*, never down, so the answer is not
    /// finished until it holds everything the unscoped one holds. That is
    /// asked again, briefly, and then given up on -- a picker that waits
    /// forever is worse than one that is a moment stale.
    async fn settled_list<'a, F, Fut>(
        &'a self,
        what: &'static str,
        directory: Option<&'a str>,
        fetch: F,
    ) -> Vec<Value>
    where
        F: Fn(Option<&'a str>) -> Fut,
        Fut: std::future::Future<Output = Vec<Value>>,
    {
        if directory.is_none() {
            return self.once_present(&fetch, None).await;
        }

        let (floor, mut scoped) = tokio::join!(
            self.once_present(&fetch, None),
            self.once_present(&fetch, directory),
        );
        for wait in AGENT_SETTLE_BACKOFF {
            if missing_ids(&scoped, &floor).is_empty() {
                return scoped;
            }
            tokio::time::sleep(*wait).await;
            scoped = fetch(directory).await;
        }

        let missing = missing_ids(&scoped, &floor);
        if !missing.is_empty() {
            // Not necessarily wrong -- a project may switch a global entry off
            // -- but it is what the old bug looked like, so it is said out loud
            // rather than passed over.
            tracing::warn!(
                surface = what,
                directory = directory.unwrap_or("<none>"),
                missing = %missing.join(", "),
                "catalog for this directory is missing entries the unscoped one has"
            );
        }
        scoped
    }

    /// Ask until there is something to return, or the waits run out. An empty
    /// list is never a real answer here: the built-ins are always there.
    async fn once_present<'a, F, Fut>(&'a self, fetch: &F, directory: Option<&'a str>) -> Vec<Value>
    where
        F: Fn(Option<&'a str>) -> Fut,
        Fut: std::future::Future<Output = Vec<Value>>,
    {
        let mut last = fetch(directory).await;
        for wait in AGENT_SETTLE_BACKOFF {
            if !last.is_empty() {
                return last;
            }
            tokio::time::sleep(*wait).await;
            last = fetch(directory).await;
        }
        last
    }
}

/// The ruleset to send back, or `None` when the session already allows the
/// upload directory and the `PUT` would only rewrite what is there.
///
/// Every rule the session already carries is preserved and kept in order:
/// OpenCode evaluates session rules last and lets the last match win, so
/// appending is what makes this an addition rather than a replacement of
/// whatever the owner set up.
/// The rule OpenCode's `permission: "allow"` becomes: every action, every
/// resource. `Permission.Rule` is `{action, resource, effect}` and nothing
/// else.
fn allow_all_rule() -> serde_json::Value {
    serde_json::json!({ "action": "*", "resource": "*", "effect": "allow" })
}

/// Whether the session's last `*`/`*` rule allows: the last matching rule
/// decides, so a later wildcard `ask` or `deny` means it does not.
fn allows_all(rules: &[serde_json::Value]) -> bool {
    rules
        .iter()
        .rev()
        .find(|rule| rule["action"] == "*" && rule["resource"] == "*")
        .is_some_and(|rule| rule["effect"] == "allow")
}

/// The ruleset with the allow-all rule appended last (`enabled`) or every
/// allow-all rule removed; `None` when the ruleset already says so.
fn allow_all_rules(
    existing: &[serde_json::Value],
    enabled: bool,
) -> Option<Vec<serde_json::Value>> {
    if allows_all(existing) == enabled {
        return None;
    }
    let mut rules: Vec<serde_json::Value> = existing
        .iter()
        .filter(|rule| **rule != allow_all_rule())
        .cloned()
        .collect();
    if enabled {
        rules.push(allow_all_rule());
    }
    Some(rules)
}

fn merge_uploads_rule(
    existing: &[serde_json::Value],
    resource: &str,
) -> Option<Vec<serde_json::Value>> {
    let field = |rule: &serde_json::Value, key: &str| {
        rule.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let already = existing.iter().any(|rule| {
        field(rule, "action").as_deref() == Some(EXTERNAL_DIRECTORY_ACTION)
            && field(rule, "resource").as_deref() == Some(resource)
            && field(rule, "effect").as_deref() == Some("allow")
    });
    if already {
        return None;
    }
    let mut rules = existing.to_vec();
    rules.push(serde_json::json!({
        "action": EXTERNAL_DIRECTORY_ACTION,
        "resource": resource,
        "effect": "allow",
    }));
    Some(rules)
}

impl AgentPort for OpencodeDriver {
    fn supports_earlier_timeline(&self) -> bool {
        true
    }

    fn kind(&self) -> &'static str {
        "opencode"
    }

    fn account_limits(
        &self,
    ) -> AgentFuture<'_, crate::agents::domain::account_limits::AccountLimits> {
        let now_ms = crate::tasks::domain::now_ms();
        let cooldown = self.account_limits_at(now_ms).ok();
        #[cfg(test)]
        let overrides = self
            .limits_test
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        #[cfg(not(test))]
        let overrides: Option<super::account_limits::TestOverrides> = None;

        Box::pin(async move {
            let remote = super::account_limits::read_account_limits(overrides.as_ref()).await;
            match (cooldown, remote) {
                (Some(mut cd), Some(mut rem)) if rem.status == "available" => {
                    cd.limits.append(&mut rem.limits);
                    rem.limits = cd.limits;
                    rem.ordinary_usage_allowed = Some(false);
                    Ok(rem)
                }
                (Some(cd), _) => Ok(cd),
                (None, Some(rem)) => Ok(rem),
                (None, None) => Err(AgentError::Unsupported("OpenCode account limits".into())),
            }
        })
    }

    fn account_limits_cache_key(&self) -> Option<u64> {
        Some(self.limits_epoch.load(Ordering::Acquire))
    }

    fn has_active_account_limits(&self) -> bool {
        self.has_active_rate_limit()
    }

    fn probe(&self) -> AgentFuture<'_, bool> {
        Box::pin(async move { Ok(self.client.endpoint.probe_healthy(self.client.http()).await) })
    }

    fn list_projects(&self) -> AgentFuture<'_, Vec<AgentProject>> {
        Box::pin(async move {
            let raw_projects = self.client.list_projects().await?;
            let mut projects: Vec<AgentProject> = raw_projects
                .iter()
                .filter_map(mapper::map_project)
                .collect();
            // OpenCode remembers a project for ever: there is no remove and no
            // archive anywhere in its 2.0.1 API, so every throwaway checkout
            // anyone has ever opened is still in this list. The gateway cannot
            // take them out, but it can say which of them are not there any
            // more, so the app can stop offering to open a folder that is gone.
            //
            // One `stat` per project, on a route that is already validated and
            // cached by the client.
            for project in &mut projects {
                project.missing = !std::path::Path::new(&project.canonical).is_dir();
            }
            Ok(projects)
        })
    }

    fn list_sessions<'a>(
        &'a self,
        query: &'a SessionQuery,
    ) -> AgentFuture<'a, Vec<AgentSessionInfo>> {
        Box::pin(async move {
            // OpenCode v2 validates `parentID` as an OpenCode session id (`ses_...`)
            // and answers HTTP 400 for foreign agent ids (UUIDs from Codex/Claude/etc.).
            if let Some(parent) = query.parent_id.as_deref() {
                if parent != "null" && !parent.starts_with("ses_") {
                    return Ok(Vec::new());
                }
            }
            let filter = SessionListFilter {
                parent_id: query.parent_id.as_deref(),
                limit: query.limit,
                order: query.order.as_deref(),
                search: query.search.as_deref(),
                cursor: query.cursor.as_deref(),
            };
            let raw_sessions = self
                .client
                .list_sessions(query.directory.as_deref(), &filter)
                .await?;
            let mut sessions = map_session_list(&raw_sessions)?;
            super::child_usage::roll_up(&mut sessions).await;
            for info in &sessions {
                self.remember_session_dir(&info.asid.0, info.directory.as_deref());
            }
            Ok(sessions)
        })
    }

    fn list_sessions_page<'a>(&'a self, query: &'a SessionQuery) -> AgentFuture<'a, SessionPage> {
        Box::pin(async move {
            if let Some(parent) = query.parent_id.as_deref() {
                if parent != "null" && !parent.starts_with("ses_") {
                    return Ok(SessionPage {
                        data: Vec::new(),
                        cursor: crate::agents::domain::SessionCursor {
                            next: None,
                            previous: None,
                        },
                    });
                }
            }
            let filter = SessionListFilter {
                parent_id: query.parent_id.as_deref(),
                limit: query.limit,
                order: query.order.as_deref(),
                search: query.search.as_deref(),
                cursor: query.cursor.as_deref(),
            };
            let page = self
                .client
                .list_sessions_page(query.directory.as_deref(), &filter)
                .await?;
            let mut data = map_session_list(&page.data)?;
            super::child_usage::roll_up(&mut data).await;
            Ok(SessionPage {
                data,
                cursor: page.cursor,
            })
        })
    }

    fn create_session<'a>(
        &'a self,
        directory: Option<&'a str>,
        model: Option<&'a ModelRef>,
        mode: Option<&'a str>,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async move {
            let raw = self.client.create_session(directory, model, mode).await?;
            let mut info = mapper::map_session(&raw).ok_or_else(|| {
                AgentError::Protocol("Failed to parse created session".to_string())
            })?;
            // Ensure an explicitly requested model/provider/variant is pinned even
            // if OpenCode ignored `model` on creation or applied an agent/default
            // model (e.g. a paid OpenRouter default or agent-configured model).
            if let Some(requested_model) = model {
                if info.model.as_ref() != Some(requested_model) {
                    self.client
                        .switch_model(&info.asid.0, requested_model)
                        .await?;
                    info.model = Some(requested_model.clone());
                }
            }
            // Done at birth so the first prompt with an attachment is not also
            // the first one to pay for two extra round trips.
            self.prime_uploads_permission(&info.asid.0).await;
            Ok(info)
        })
    }

    fn get_session<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async move {
            let raw = self.client.get_session(session_id).await?;
            let mut info = mapper::map_session(&raw)
                .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
            super::child_usage::roll_up(std::slice::from_mut(&mut info)).await;
            // A failed session's reason is on its failed message only.
            if info.status == crate::agents::domain::AgentSessionStatus::Failed
                && info.error.is_none()
            {
                if let Ok(messages) = self.client.get_messages(session_id, 5).await {
                    info.error = mapper::last_failure(&messages);
                }
            }
            if info.context_usage.is_none() {
                if let Some(mut observed) = self.observed_context_usage(&info.asid.0) {
                    if observed.limit.is_none() {
                        observed.limit = info.limit.clone();
                    }
                    info.context_usage = Some(observed);
                }
            }
            self.remember_session_dir(&info.asid.0, info.directory.as_deref());
            Ok(info)
        })
    }

    fn send_prompt<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        attachments: &'a [String],
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.send_prompt_with_receipt(session_id, text, text, attachments, delivery)
                .await
                .map(|_| ())
        })
    }

    fn send_prompt_with_receipt<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        _display_text: &'a str,
        attachments: &'a [String],
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, Option<String>> {
        Box::pin(async move {
            // An attachment is a path into the gateway's upload directory,
            // which sits outside the session's own -- so the allowance goes on
            // before the prompt that will make the agent open it, never after.
            if !attachments.is_empty() {
                self.prime_uploads_permission(session_id).await;
            }
            let response = self
                .client
                .send_prompt(session_id, text, attachments, delivery)
                .await?;
            // OpenCode 2 responds with Session.Inbox.User. Older versions
            // may acknowledge with no body. Both are successful submissions.
            Ok(response
                .get("data")
                .filter(|receipt| {
                    receipt.get("sessionID").and_then(Value::as_str) == Some(session_id)
                        && receipt.get("type").and_then(Value::as_str) == Some("user")
                })
                .and_then(|receipt| receipt.get("id")?.as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned))
        })
    }

    fn adds_mcp_servers(&self) -> bool {
        true
    }

    fn set_session_instruction<'a>(
        &'a self,
        session_id: &'a str,
        key: &'a str,
        text: &'a str,
    ) -> AgentFuture<'a, bool> {
        Box::pin(async move {
            self.client
                .set_session_instruction(session_id, key, text)
                .await
        })
    }

    fn remove_session_instruction<'a>(
        &'a self,
        session_id: &'a str,
        key: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client
                .remove_session_instruction(session_id, key)
                .await
        })
    }

    fn mcp_server_connected<'a>(
        &'a self,
        name: &'a str,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, bool> {
        Box::pin(async move {
            let servers = self.client.get_mcp(directory).await?;
            Ok(servers.iter().any(|server| {
                server.get("name").and_then(Value::as_str) == Some(name)
                    && server.pointer("/status/status").and_then(Value::as_str) == Some("connected")
            }))
        })
    }

    fn add_mcp_server<'a>(
        &'a self,
        name: &'a str,
        config: &'a Value,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.add_mcp_server(name, config, directory).await?;
            Ok(())
        })
    }

    fn revert_session<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.revert_session(session_id, message_id).await?;
            Ok(())
        })
    }

    fn interrupt<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.interrupt(session_id).await?;
            Ok(())
        })
    }

    fn switch_model<'a>(&'a self, session_id: &'a str, model: &'a ModelRef) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.switch_model(session_id, model).await?;
            Ok(())
        })
    }

    fn switch_mode<'a>(&'a self, session_id: &'a str, mode: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.switch_mode(session_id, mode).await?;
            Ok(())
        })
    }

    /// OpenCode's own bypass for one session is a session permission rule
    /// allowing every action on every resource -- the rule its `--auto`
    /// flag and a `permission: "allow"` config express -- appended last so
    /// it wins (the last matching rule decides). Off removes that rule and
    /// nothing else.
    fn set_auto_approve<'a>(&'a self, session_id: &'a str, enabled: bool) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let existing = self.client.get_session_permission_rules(session_id).await?;
            let Some(rules) = allow_all_rules(&existing, enabled) else {
                return Ok(());
            };
            self.client
                .set_session_permission_rules(session_id, &rules)
                .await
        })
    }

    fn auto_approve<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, Option<bool>> {
        Box::pin(async move {
            let rules = self.client.get_session_permission_rules(session_id).await?;
            Ok(Some(allows_all(&rules)))
        })
    }

    fn find_files<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move {
            // A failed search is an error, not an empty result set: the two
            // are indistinguishable to the caller otherwise.
            self.client.find_files(query, limit, directory).await
        })
    }

    fn reply_permission<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            let reply_str = match decision {
                PermissionDecision::Allow => "once",
                PermissionDecision::AllowAlways => "always",
                PermissionDecision::Deny => "reject",
            };
            self.client
                .reply_permission(session_id, request_id, reply_str, message)
                .await?;
            Ok(())
        })
    }

    fn reply_form<'a>(
        &'a self,
        session_id: &'a str,
        form_id: &'a str,
        answers: serde_json::Value,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client
                .reply_form(session_id, form_id, &answers)
                .await?;
            Ok(())
        })
    }

    fn get_catalog<'a>(&'a self, directory: Option<&'a str>) -> AgentFuture<'a, AgentCatalog> {
        Box::pin(async move {
            let key = directory.unwrap_or_default().to_string();
            if let Some(cached) = self.cached_catalog(&key) {
                return Ok(cached);
            }
            // One failing fan-out arm must not empty the whole catalog, but it
            // is worth saying which one failed.
            let log = |what: &str, err: &AgentError| {
                tracing::warn!(surface = what, %err, "catalog fan-out arm failed");
            };
            // One check for the whole fan-out: without it each of the seven
            // arms called a dead directory, failed, and logged its own WARN.
            check_directory(directory)?;
            // Eight reads of the same agent that do not depend on each
            // other. In sequence they were eight round trips the app waited
            // through before it could open a picker; together they cost the
            // slowest of them. Three of them settle (see `settled_list`), and
            // settling concurrently is the same waiting either way; skills
            // and commands do not (see below).
            let (
                raw_models,
                raw_agents,
                raw_mcp,
                raw_skills,
                raw_providers,
                raw_commands,
                default_model,
                config,
            ) = tokio::join!(
                self.settled_list("model", directory, |d| self.client.models_or_empty(d)),
                self.settled_list("agent", directory, |d| self.client.agents_or_empty(d)),
                async {
                    self.client
                        .get_mcp(directory)
                        .await
                        .inspect_err(|e| log("mcp", e))
                        .unwrap_or_default()
                },
                // Skills and commands are legitimately empty for most
                // directories: waiting for them to "settle" cost a second and
                // a half per empty surface. They are read once; models,
                // agents and providers, which are never truly empty, settle.
                self.client.skills_or_empty(directory),
                self.settled_list("provider", directory, |d| self.client.providers_or_empty(d)),
                self.client.commands_or_empty(directory),
                async {
                    self.client
                        .get_default_model(directory)
                        .await
                        .inspect_err(|e| log("model/default", e))
                        .unwrap_or_default()
                },
                async {
                    self.client
                        .get_config(directory)
                        .await
                        .inspect_err(|e| log("config", e))
                        .unwrap_or_default()
                },
            );

            let models = mapper::map_models(&raw_models);
            let catalog = AgentCatalog {
                modes: mapper::map_agents(&raw_agents),
                mcp: mapper::map_mcp(&raw_mcp),
                skills: mapper::map_skills(&raw_skills),
                providers: mapper::map_providers(&raw_providers, &models),
                commands: mapper::map_commands(&raw_commands),
                defaults: mapper::map_catalog_defaults(default_model.as_ref(), &config),
                models,
            };
            // Never cache an unsettled answer. Models, providers and agents
            // all come back empty from a directory OpenCode has not loaded,
            // and any one of them empty would otherwise be served to every
            // caller until the entry expired.
            if !crate::agents::routes::catalog_is_incomplete(&catalog) {
                self.remember_catalog(key, catalog.clone());
            }
            Ok(catalog)
        })
    }

    fn get_vcs_diff<'a>(
        &'a self,
        session_id: &'a str,
        mode: &'a str,
    ) -> AgentFuture<'a, Vec<FileDiffItem>> {
        Box::pin(async move {
            // The diff is scoped to the session's own directory; a global diff
            // is not what the caller asked for.
            let cached_dir = self
                .session_dirs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .cloned();
            let directory = match cached_dir {
                Some(dir) => Some(dir),
                None => match self.client.get_session(session_id).await {
                    Ok(raw) => {
                        let dir = mapper::map_session(&raw).and_then(|s| s.directory);
                        self.remember_session_dir(session_id, dir.as_deref());
                        dir
                    }
                    Err(err) => {
                        tracing::debug!(session_id, %err, "vcs diff: session lookup failed, using server cwd");
                        None
                    }
                },
            };
            let raw_diff = self
                .client
                .get_vcs_diff(directory.as_deref(), mode, None)
                .await?;
            let mut diffs = Vec::new();
            for item in raw_diff {
                // `FileDiff.Info` names the path `file`; `path` is the v1 name.
                let path = item
                    .get("file")
                    .or_else(|| item.get("path"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let patch = item
                    .get("patch")
                    .or_else(|| item.get("diff"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let additions = item
                    .get("additions")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                let deletions = item
                    .get("deletions")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                diffs.push(FileDiffItem {
                    path,
                    patch,
                    additions,
                    deletions,
                });
            }
            Ok(diffs)
        })
    }

    fn get_pending_permissions<'a>(
        &'a self,
        session_id: &'a str,
    ) -> AgentFuture<'a, Vec<crate::agents::domain::PermissionRequest>> {
        Box::pin(async move {
            let raw = self.client.get_session_permissions(session_id).await?;
            let asid = crate::agents::domain::AgentSessionId(session_id.to_string());
            Ok(raw
                .iter()
                .filter_map(|p| mapper::map_permission_request(p, &asid))
                .collect())
        })
    }

    fn get_pending_forms<'a>(
        &'a self,
        session_id: &'a str,
    ) -> AgentFuture<'a, Vec<crate::agents::domain::FormRequest>> {
        Box::pin(async move {
            let raw = self.client.get_session_forms(session_id).await?;
            let asid = crate::agents::domain::AgentSessionId(session_id.to_string());
            Ok(raw
                .iter()
                .filter_map(|f| mapper::map_form_request(f, &asid))
                .collect())
        })
    }

    fn observed_context_usage(
        &self,
        session_id: &str,
    ) -> Option<crate::agents::domain::SessionContextUsage> {
        self.context_usage
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(session_id)
            .cloned()
    }

    fn get_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Vec<crate::agents::domain::TimelineItem>> {
        Box::pin(async move {
            let messages = self.client.get_messages(session_id, limit).await?;
            self.remember_context_usage(session_id, mapper::map_context_usage(&messages, None));
            self.hold_newest(session_id, &messages, limit);
            let asid = crate::agents::domain::AgentSessionId(session_id.to_string());
            Ok(mapper::map_messages_to_timeline(&messages, &asid))
        })
    }

    /// The messages below the oldest one delivered, up to
    /// [`EARLIER_PAGE_MESSAGES`] of them, read as the newest `held + page`
    /// messages and cut at that one. Empty once a read answered fewer than
    /// asked (nothing older); `HistoryCursorLost` before any snapshot was
    /// read here or when the cut message is no longer in the history.
    fn load_earlier_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Vec<crate::agents::domain::TimelineItem>> {
        Box::pin(async move {
            if limit == 0 || limit > MAX_HISTORY_MESSAGES {
                return Err(AgentError::InvalidRequest(
                    "OpenCode history limit exceeds 2000 messages".into(),
                ));
            }
            let cursor = self
                .earlier
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .cloned();
            let Some(cursor) = cursor else {
                return Err(AgentError::HistoryCursorLost);
            };
            if cursor.exhausted {
                return Ok(Vec::new());
            }
            // The upstream only supports growing newest windows. Keep its byte
            // budget in get_messages_capped, but never mistake a local count
            // ceiling for the verified end of the conversation.
            let asked = cursor
                .held
                .checked_add(limit.min(EARLIER_PAGE_MESSAGES))
                .ok_or_else(|| AgentError::Protocol("History window overflow".into()))?;
            let messages = self.client.get_messages_capped(session_id, asked).await?;
            let Some(cut) = messages
                .iter()
                .position(|message| message_id(message) == Some(cursor.oldest_id.as_str()))
            else {
                return Err(AgentError::HistoryCursorLost);
            };
            let older = &messages[..cut];
            let exhausted = messages.len() < asked || older.is_empty();
            if let Some(oldest_id) = messages.first().and_then(message_id) {
                self.earlier
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(
                        session_id.to_owned(),
                        EarlierCursor {
                            held: messages.len(),
                            oldest_id: oldest_id.to_owned(),
                            exhausted,
                        },
                    );
            }
            let asid = crate::agents::domain::AgentSessionId(session_id.to_string());
            Ok(mapper::map_messages_to_timeline(older, &asid))
        })
    }

    fn delete_session<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.delete_session(session_id).await?;
            Ok(())
        })
    }

    fn rename_session<'a>(&'a self, session_id: &'a str, title: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.rename_session(session_id, title).await?;
            Ok(())
        })
    }

    fn clear_revert<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.clear_revert(session_id).await?;
            Ok(())
        })
    }

    fn stage_revert<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        files: Option<bool>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move {
            self.client
                .stage_revert(session_id, message_id, files)
                .await
        })
    }

    fn commit_revert<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.commit_revert(session_id).await?;
            Ok(())
        })
    }

    fn move_session<'a>(&'a self, session_id: &'a str, directory: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.move_session(session_id, directory).await?;
            Ok(())
        })
    }

    fn compact_session<'a>(
        &'a self,
        session_id: &'a str,
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move { self.client.compact_session(session_id, delivery).await })
    }

    fn get_context<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move { self.client.get_context(session_id).await })
    }

    fn background_session<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.background_session(session_id).await?;
            Ok(())
        })
    }

    fn wait_session<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.wait_session(session_id).await?;
            Ok(())
        })
    }

    fn view_session<'a>(&'a self, session_id: &'a str, idle: u64) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.view_session(session_id, idle).await?;
            Ok(())
        })
    }

    fn export_session<'a>(
        &'a self,
        session_id: &'a str,
        sanitize: Option<bool>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move {
            self.client
                .export_session(session_id, sanitize.unwrap_or(true))
                .await
        })
    }

    fn run_command<'a>(
        &'a self,
        session_id: &'a str,
        name: &'a str,
        arguments: &'a str,
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client
                .run_command(session_id, name, arguments, delivery)
                .await?;
            Ok(())
        })
    }

    fn list_worktrees<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move { self.client.list_worktrees(directory).await })
    }

    fn create_worktree<'a>(
        &'a self,
        directory: Option<&'a str>,
        input: &'a serde_json::Value,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move { self.client.create_worktree(directory, input).await })
    }

    fn remove_worktree<'a>(
        &'a self,
        directory: Option<&'a str>,
        worktree: &'a str,
        force: Option<bool>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client
                .remove_worktree(directory, worktree, force.unwrap_or(false))
                .await?;
            Ok(())
        })
    }

    fn refresh_worktrees<'a>(&'a self, directory: Option<&'a str>) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.refresh_worktrees(directory).await?;
            Ok(())
        })
    }

    fn get_skills<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move { self.client.get_skills(directory).await })
    }

    fn activate_skill<'a>(
        &'a self,
        session_id: &'a str,
        name: &'a str,
        resume: Option<bool>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.activate_skill(session_id, name, resume).await?;
            Ok(())
        })
    }

    fn list_shells<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move { self.client.list_shells(directory).await })
    }

    fn get_shell<'a>(&'a self, shell_id: &'a str) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move { self.client.get_shell(shell_id).await })
    }

    fn get_shell_output<'a>(
        &'a self,
        shell_id: &'a str,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move { self.client.get_shell_output(shell_id, cursor, limit).await })
    }

    fn kill_shell<'a>(&'a self, shell_id: &'a str) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move { self.client.kill_shell(shell_id).await })
    }

    fn get_inbox<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move { self.client.get_inbox(session_id).await })
    }

    fn cancel_inbox_item<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.cancel_inbox_item(session_id, inbox_id).await?;
            Ok(())
        })
    }

    fn set_inbox_delivery<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
        delivery: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client
                .set_inbox_delivery(session_id, inbox_id, delivery)
                .await?;
            Ok(())
        })
    }

    fn list_saved_permissions<'a>(
        &'a self,
        project_id: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async move {
            let items = self.client.list_saved_permissions(project_id).await?;
            Ok(items
                .iter()
                .filter_map(mapper::map_saved_permission)
                .collect())
        })
    }

    fn delete_saved_permission<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async move {
            self.client.delete_saved_permission(id).await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OpenCode pages its messages by `limit` and `order` alone. Each
    /// earlier batch is the newest `held + 80` messages cut at the oldest
    /// one held, so the batches tile the history downwards without a gap or
    /// a repeat, and the end is where a read answers fewer than asked. The
    /// end-of-run refetch of the newest few never moves the cursor back up.
    #[tokio::test]
    async fn earlier_pages_cut_below_the_oldest_held_message() {
        use axum::{extract::Query, routing::get, Router};
        use std::sync::{Arc, Mutex};
        let asked: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen = asked.clone();
        let app = Router::new().route(
            "/api/session/{id}/message",
            get(
                move |Query(query): Query<std::collections::HashMap<String, String>>| {
                    let seen = seen.clone();
                    async move {
                        assert_eq!(query.get("order").map(String::as_str), Some("desc"));
                        let limit: usize = query["limit"].parse().unwrap();
                        seen.lock().unwrap().push(limit);
                        // More than the old 2,000-message ceiling, newest first.
                        let page: Vec<Value> = (0..2300)
                            .rev()
                            .take(limit)
                            .map(|n| serde_json::json!({ "id": format!("m-{n}"), "type": "user", "text": format!("message {n}") }))
                            .collect();
                        axum::Json(page)
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let driver = OpencodeDriver::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.0.27".into()),
            pid: None,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ids = |items: &[crate::agents::domain::TimelineItem]| -> Vec<String> {
            items.iter().map(|item| item.message_id.clone()).collect()
        };

        let tail = driver.get_timeline("s", 100).await.unwrap();
        assert_eq!(ids(&tail).first().map(String::as_str), Some("m-2200"));
        assert_eq!(ids(&tail).last().map(String::as_str), Some("m-2299"));
        // The refetch of the newest few: the cursor stays at m-2200.
        assert_eq!(driver.get_timeline("s", 5).await.unwrap().len(), 5);

        let mut lowest = 2200usize;
        while lowest > 0 {
            let expected = lowest.saturating_sub(80);
            let batch = driver.load_earlier_timeline("s", 80).await.unwrap();
            let batch_ids = ids(&batch);
            assert_eq!(
                batch_ids.first().map(String::as_str),
                Some(format!("m-{expected}").as_str())
            );
            assert_eq!(
                batch_ids.last().map(String::as_str),
                Some(format!("m-{}", lowest - 1).as_str())
            );
            lowest = expected;
        }
        assert!(driver
            .load_earlier_timeline("s", 80)
            .await
            .unwrap()
            .is_empty());
        assert!(matches!(
            driver.load_earlier_timeline("never", 80).await,
            Err(AgentError::HistoryCursorLost)
        ));
        let mut expected_reads = vec![100, 5];
        expected_reads.extend((180..=2340).step_by(80));
        assert_eq!(*asked.lock().unwrap(), expected_reads);
        server.abort();
    }
    use serde_json::json;

    const UPLOADS: &str = "/home/example-user/.local/share/muqun-gateway/uploads/*";

    async fn session_page_driver(page: Value) -> (OpencodeDriver, tokio::task::JoinHandle<()>) {
        use axum::{routing::get, Json, Router};
        let app = Router::new().route(
            "/api/session",
            get(move || {
                let page = page.clone();
                async move { Json(page) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let driver = OpencodeDriver::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.0.27".into()),
            pid: None,
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (driver, task)
    }

    #[tokio::test]
    async fn session_page_mapping_preserves_upstream_ascending_order_and_cursors() {
        let (driver, task) = session_page_driver(json!({
            "data": [{"id": "ses-older", "time": {"updated": 1}}, {"id": "ses-newer", "time": {"updated": 2}}],
            "cursor": {"next": "opaque-next", "previous": "opaque-previous"}
        })).await;
        let page = driver
            .list_sessions_page(&SessionQuery {
                order: Some("asc".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            page.data
                .iter()
                .map(|info| (info.asid.0.as_str(), info.updated_ms))
                .collect::<Vec<_>>(),
            vec![("ses-older", 1), ("ses-newer", 2)]
        );
        assert_eq!(page.cursor.next.as_deref(), Some("opaque-next"));
        assert_eq!(page.cursor.previous.as_deref(), Some("opaque-previous"));
        task.abort();
    }

    #[tokio::test]
    async fn session_lists_fail_on_unmappable_records_instead_of_returning_partial_data() {
        for malformed in [
            json!({"title": "missing id"}),
            json!({"id": 1}),
            json!("not a session"),
        ] {
            let (driver, task) = session_page_driver(json!({
                "data": [{"id": "ses-valid"}, malformed], "cursor": {"next": null, "previous": null}
            }))
            .await;
            assert!(matches!(
                driver.list_sessions_page(&SessionQuery::default()).await,
                Err(AgentError::Protocol(_))
            ));
            assert!(matches!(
                driver.list_sessions(&SessionQuery::default()).await,
                Err(AgentError::Protocol(_))
            ));
            task.abort();
        }
    }

    /// Every project OpenCode remembers, checked against the host.
    ///
    /// The list only grows -- 2.0.1 has no remove and no archive -- so this is
    /// the only thing standing between the app and a workspace list full of
    /// folders that were deleted months ago. Run against a live service with
    /// `cargo test --offline -- --ignored a_deleted_project_directory`.
    #[tokio::test]
    #[ignore = "requires a running OpenCode 2.0.1 service"]
    async fn a_deleted_project_directory_is_reported_missing() {
        let Some(endpoint) = OpencodeEndpoint::discover().await else {
            eprintln!("no OpenCode service registered; skipping");
            return;
        };
        let driver = OpencodeDriver::new(endpoint);
        let projects = driver.list_projects().await.expect("a project list");
        assert!(!projects.is_empty(), "this host has opened something");

        for project in &projects {
            let on_disk = std::path::Path::new(&project.canonical).is_dir();
            assert_eq!(
                project.missing,
                !on_disk,
                "{} is {} on disk but reported missing = {}",
                project.canonical,
                if on_disk { "present" } else { "absent" },
                project.missing
            );
        }

        // A project whose folder is there is never flagged, which is the half
        // that must not go wrong: flagging a live workspace would hide it.
        let home = projects.iter().find(|p| p.canonical == "/home/ryu");
        if let Some(home) = home {
            assert!(!home.missing);
        }
    }

    /// The first catalog for a directory OpenCode has never seen is already a
    /// real catalog.
    ///
    /// This is the defect the app found: the floor covered agents, skills and
    /// commands but not models or providers, so a cold directory answered with
    /// seven agents and **zero models** -- and an ETag, which pinned an empty
    /// model picker. The first answer must already hold everything the
    /// unscoped list holds, on every arm. Run with
    /// `cargo test --offline -- --ignored a_cold_catalog_is_complete`.
    #[tokio::test]
    #[ignore = "requires a running OpenCode 2.0.1 service"]
    async fn a_cold_catalog_is_complete_on_the_first_read() {
        let Some(endpoint) = OpencodeEndpoint::discover().await else {
            eprintln!("no OpenCode service registered; skipping");
            return;
        };
        let driver = OpencodeDriver::new(endpoint);
        let floor = driver.get_catalog(None).await.expect("an unscoped catalog");
        assert!(!floor.models.is_empty() && !floor.providers.is_empty());

        // A directory nothing has opened. Inside the persistent probe
        // directory, so this does not leave a new project behind -- OpenCode
        // keeps a project entry for ever and cannot remove one.
        let directory = std::path::Path::new("/tmp/muqun-gw-c1")
            .join(format!("cold-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let scoped = driver
            .get_catalog(directory.to_str())
            .await
            .expect("a scoped catalog");
        let _ = std::fs::remove_dir(&directory);

        // The first read, not the second.
        assert!(
            scoped.models.len() >= floor.models.len(),
            "cold read has {} models, unscoped has {}",
            scoped.models.len(),
            floor.models.len()
        );
        assert!(
            scoped.providers.len() >= floor.providers.len(),
            "cold read has {} providers, unscoped has {}",
            scoped.providers.len(),
            floor.providers.len()
        );
        assert!(scoped.modes.len() >= floor.modes.len());
        for expected in &floor.providers {
            assert!(
                scoped.providers.iter().any(|p| p.id == expected.id),
                "{} is missing from the cold catalog",
                expected.id
            );
        }
        assert!(
            !crate::agents::routes::catalog_is_incomplete(&scoped),
            "and it is therefore cacheable, which is the whole point"
        );
    }

    /// Naming a directory must never return fewer agents than not naming one.
    ///
    /// That is the whole bug this guards: a directory scopes the catalog *up*
    /// -- the global agents plus the project's own -- and the empty snapshot
    /// made it scope to nothing. Run against a live OpenCode 2.0.1 with
    /// `cargo test --offline -- --ignored a_directory_never_narrows`.
    #[tokio::test]
    #[ignore = "requires a running OpenCode 2.0.1 service"]
    async fn a_directory_never_narrows_the_agent_list() {
        let Some(endpoint) = OpencodeEndpoint::discover().await else {
            eprintln!("no OpenCode service registered; skipping");
            return;
        };
        let driver = OpencodeDriver::new(endpoint);

        let global = driver.get_catalog(None).await.expect("a global catalog");
        assert!(
            !global.modes.is_empty(),
            "OpenCode always has its built-in agents"
        );

        // A directory nothing has opened is the cold case that used to answer
        // with nothing at all.
        let directory =
            std::env::temp_dir().join(format!("muqun-catalog-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let scoped = driver
            .get_catalog(directory.to_str())
            .await
            .expect("a scoped catalog");
        let _ = std::fs::remove_dir(&directory);

        assert!(
            scoped.modes.len() >= global.modes.len(),
            "a directory adds agents, it never takes them away: {} scoped vs {} global",
            scoped.modes.len(),
            global.modes.len()
        );
        for expected in &global.modes {
            assert!(
                scoped.modes.iter().any(|a| a.id == expected.id),
                "{} is missing from the scoped catalog",
                expected.id
            );
        }
    }

    /// A folder that is gone is a 404 naming it, not a bare 500 from
    /// OpenCode relayed as a blank 502.
    #[test]
    fn a_directory_that_is_gone_is_its_own_error() {
        let dir =
            std::env::temp_dir().join(format!("muqun-missing-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.to_str().unwrap().to_string();

        match check_directory(Some(&path)) {
            Err(AgentError::WorkspaceMissing(reported)) => assert_eq!(reported, path),
            other => panic!("expected a missing workspace, got {other:?}"),
        }

        // A directory that is there is simply allowed through.
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert!(check_directory(Some(&path)).is_ok());
        let _ = std::fs::remove_dir(&dir);

        // Naming no directory is not a missing directory: the unscoped reads
        // are the common case and must not start failing.
        assert!(check_directory(None).is_ok());
        assert!(check_directory(Some("")).is_ok());
        assert!(check_directory(Some("   ")).is_ok());

        // A file is not a workspace.
        let file = std::env::temp_dir().join(format!(
            "muqun-missing-{}.txt",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&file, b"x").expect("write");
        assert!(check_directory(file.to_str()).is_err());
        let _ = std::fs::remove_file(&file);
    }

    /// The message this becomes is the one the user reads, so it says which
    /// folder rather than which status code.
    #[test]
    fn a_missing_workspace_says_which_folder() {
        let err = AgentError::WorkspaceMissing("/tmp/muqun-c10/repo".to_string());
        assert_eq!(
            err.to_string(),
            "The workspace folder is gone: /tmp/muqun-c10/repo"
        );
    }

    /// One line per directory per interval. A phone polling a screen whose
    /// folder is gone would otherwise write a line per read.
    #[test]
    fn a_missing_directory_is_reported_once_not_once_per_read() {
        let mut seen = HashMap::new();
        let start = std::time::Instant::now();

        assert!(
            should_report_missing(&mut seen, "/gone", start),
            "the first time"
        );
        assert!(
            !should_report_missing(&mut seen, "/gone", start),
            "and not again on the next read"
        );
        assert!(
            !should_report_missing(
                &mut seen,
                "/gone",
                start + MISSING_DIRECTORY_LOG_INTERVAL - Duration::from_secs(1)
            ),
            "nor just before the interval is up"
        );
        assert!(
            should_report_missing(&mut seen, "/gone", start + MISSING_DIRECTORY_LOG_INTERVAL),
            "but once it has passed, it is news again"
        );
        // A different folder is different news.
        assert!(should_report_missing(&mut seen, "/also-gone", start));
    }

    /// OpenCode answers `200` with an empty list both for a clean repository
    /// and for a directory that is not one, so the gateway has to know the
    /// difference itself. Walking up is what git does, so a subdirectory
    /// counts and a worktree's `.git` file counts.
    #[test]
    fn a_git_worktree_is_recognised_from_anywhere_inside_it() {
        let root =
            std::env::temp_dir().join(format!("muqun-git-{}", uuid::Uuid::new_v4().simple()));
        let nested = root.join("src").join("deep");
        std::fs::create_dir_all(&nested).expect("temp dirs");

        assert!(
            !is_git_worktree(root.to_str().unwrap()),
            "a plain directory is not a repository"
        );

        std::fs::create_dir_all(root.join(".git")).expect("git dir");
        assert!(is_git_worktree(root.to_str().unwrap()));
        assert!(
            is_git_worktree(nested.to_str().unwrap()),
            "a subdirectory of a repository is in the repository"
        );

        // A linked worktree has a `.git` file, not a directory.
        let linked =
            std::env::temp_dir().join(format!("muqun-wt-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&linked).expect("temp dir");
        assert!(!is_git_worktree(linked.to_str().unwrap()));
        std::fs::write(linked.join(".git"), b"gitdir: /elsewhere\n").expect("write");
        assert!(is_git_worktree(linked.to_str().unwrap()));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&linked);
    }

    fn agent(id: &str) -> Value {
        json!({ "id": id, "name": id })
    }

    /// The unscoped list is the floor, and the whole bug is that a scoped
    /// answer arrives in stages: first nothing, then the built-ins, and only
    /// then the user's own agents. Anything the floor has and the scoped
    /// answer has not is an answer that has not finished arriving.
    #[test]
    fn what_is_missing_is_measured_against_the_unscoped_list() {
        let floor = vec![agent("build"), agent("plan"), agent("osuki-coder")];

        // The stage that caused the report: the built-ins are all there, and
        // the user's own agent is not.
        let built_ins_only = vec![agent("build"), agent("plan")];
        assert_eq!(
            missing_ids(&built_ins_only, &floor),
            vec!["osuki-coder".to_string()],
            "a full-looking list can still be missing the one that matters"
        );

        // The first stage: nothing at all.
        assert_eq!(missing_ids(&[], &floor).len(), 3);

        // Settled.
        assert!(missing_ids(&floor, &floor).is_empty());

        // A directory adds its own, and that is not missing anything.
        let mut with_project = floor.clone();
        with_project.push(agent("probe-coder"));
        assert!(missing_ids(&with_project, &floor).is_empty());

        // An entry with no id cannot be matched and is simply not counted.
        assert!(missing_ids(&[json!({ "name": "nameless" })], &[]).is_empty());
    }

    /// The waits are bounded: a catalog request is a user waiting on a picker,
    /// so a list that never settles has to be given up on rather than hung on.
    #[test]
    fn the_settle_waits_are_bounded_and_ordered() {
        assert!(!AGENT_SETTLE_BACKOFF.is_empty());
        assert!(
            AGENT_SETTLE_BACKOFF.windows(2).all(|w| w[1] >= w[0]),
            "the waits only grow"
        );
        let total: Duration = AGENT_SETTLE_BACKOFF.iter().sum();
        assert!(
            total <= Duration::from_secs(3),
            "a picker must not wait longer than a person will, got {total:?}"
        );
        assert!(
            total >= Duration::from_millis(1200),
            "and it has to cover the settlement measured on 2.0.1, got {total:?}"
        );
    }

    /// Auto-approve is the one allow-all rule, last so it decides; off takes
    /// exactly that rule away and leaves every other rule in place.
    #[test]
    fn auto_approve_adds_or_removes_only_the_allow_all_rule() {
        let allow_all = allow_all_rule();
        let bash_ask = json!({ "action": "bash", "resource": "*", "effect": "ask" });
        let wildcard_deny = json!({ "action": "*", "resource": "*", "effect": "deny" });
        for (existing, enabled, want) in [
            (vec![], true, Some(vec![allow_all.clone()])),
            (vec![], false, None),
            (vec![allow_all.clone()], true, None),
            (vec![allow_all.clone()], false, Some(vec![])),
            // Other rules come back unchanged, the allowance last.
            (
                vec![bash_ask.clone()],
                true,
                Some(vec![bash_ask.clone(), allow_all.clone()]),
            ),
            (
                vec![allow_all.clone(), bash_ask.clone()],
                false,
                Some(vec![bash_ask.clone()]),
            ),
            // A later wildcard deny means not allowed: the allowance is
            // appended after it.
            (
                vec![allow_all.clone(), wildcard_deny.clone()],
                true,
                Some(vec![wildcard_deny.clone(), allow_all.clone()]),
            ),
        ] {
            assert_eq!(
                allow_all_rules(&existing, enabled),
                want,
                "{existing:?} {enabled}"
            );
        }
        assert!(allows_all(std::slice::from_ref(&allow_all)));
        assert!(!allows_all(&[allow_all, wildcard_deny]));
        assert!(!allows_all(&[bash_ask]));
    }

    /// The rule the gateway adds is exactly the one OpenCode asked about --
    /// the same action, the gateway's own directory and nothing wider, and
    /// `allow` rather than a blanket `ask` removal.
    #[test]
    fn the_uploads_rule_names_one_directory_and_allows_only_that() {
        let rules = merge_uploads_rule(&[], UPLOADS).expect("an empty ruleset needs the rule");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["action"], "external_directory");
        assert_eq!(rules[0]["resource"], UPLOADS);
        assert_eq!(rules[0]["effect"], "allow");
        // `Permission.Rule` declares additionalProperties:false.
        assert_eq!(rules[0].as_object().unwrap().len(), 3);
    }

    /// The `PUT` replaces the ruleset, so anything the session already had has
    /// to come back with it -- in order, because the last match wins.
    #[test]
    fn existing_session_rules_survive_the_merge_in_order() {
        let existing = vec![
            json!({ "action": "bash", "resource": "rm *", "effect": "deny" }),
            json!({ "action": "external_directory", "resource": "/etc/*", "effect": "ask" }),
        ];
        let rules = merge_uploads_rule(&existing, UPLOADS).expect("a new rule is needed");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0], existing[0]);
        assert_eq!(rules[1], existing[1]);
        assert_eq!(rules[2]["resource"], UPLOADS);
    }

    /// Priming twice must not grow the ruleset, whatever else is on it.
    #[test]
    fn a_session_that_already_allows_the_uploads_directory_is_left_alone() {
        let existing = vec![
            json!({ "action": "bash", "resource": "*", "effect": "ask" }),
            json!({ "action": "external_directory", "resource": UPLOADS, "effect": "allow" }),
        ];
        assert!(merge_uploads_rule(&existing, UPLOADS).is_none());
    }

    /// A rule for the same directory that is not an allowance is not this
    /// rule: the allowance still has to be appended, and being last it wins.
    #[test]
    fn a_denied_or_asked_uploads_rule_does_not_count_as_the_allowance() {
        for effect in ["deny", "ask"] {
            let existing = vec![json!({
                "action": "external_directory",
                "resource": UPLOADS,
                "effect": effect,
            })];
            let rules = merge_uploads_rule(&existing, UPLOADS)
                .unwrap_or_else(|| panic!("effect {effect} is not an allowance"));
            assert_eq!(rules.len(), 2);
            assert_eq!(rules[1]["effect"], "allow");
        }
    }

    /// A different directory's allowance is a different rule. The uploads
    /// directory is resolved per host, so a near-miss must not be taken for it.
    #[test]
    fn another_directorys_allowance_is_not_this_one() {
        let existing = vec![json!({
            "action": "external_directory",
            "resource": "/home/ryu/.local/share/muqun-gateway/*",
            "effect": "allow",
        })];
        assert!(merge_uploads_rule(&existing, UPLOADS).is_some());
    }

    #[tokio::test]
    async fn rate_limit_tracks_cooldown_expires_and_stays_unsupported_when_healthy() {
        use crate::agents::domain::AgentErrorInfo;

        let driver = OpencodeDriver::new(OpencodeEndpoint {
            url: "http://127.0.0.1:1".into(),
            password: None,
            version: Some("2.0.27".into()),
            pid: None,
        });
        driver.set_limits_test_overrides(super::super::account_limits::TestOverrides {
            store_only: true,
            ..Default::default()
        });
        assert!(!driver.has_active_account_limits());
        assert!(matches!(
            driver.account_limits().await,
            Err(AgentError::Unsupported(_))
        ));

        driver.note_error_at(
            Some(&AgentErrorInfo {
                name: "provider.rate_limit".into(),
                message: "Slow down".into(),
                status: Some(429),
                retry_after_ms: Some(15_000),
            }),
            1_000_000,
        );
        assert_eq!(driver.account_limits_cache_key(), Some(1));
        assert!(driver.active_rate_limit_at(1_005_000).is_some());

        let active = driver.account_limits_at(1_005_000).unwrap();
        assert_eq!(active.status, "available");
        assert_eq!(active.ordinary_usage_allowed, Some(false));
        assert_eq!(
            active.limits[0].limit_reached_reason.as_deref(),
            Some("provider.rate_limit")
        );
        assert_eq!(active.limits[0].windows[0].resets_at_ms, Some(1_015_000));
        assert!(crate::orchestration::is_account_limits_exhausted(&active, None).is_some());

        // Expiry clears active limits cleanly.
        assert!(driver.active_rate_limit_at(1_015_000).is_none());
        assert!(matches!(
            driver.account_limits_at(1_015_000),
            Err(AgentError::Unsupported(_))
        ));

        // Explicit recovery clears immediately even before cooldown deadline.
        driver.note_error_at(
            Some(&AgentErrorInfo {
                name: "APIError".into(),
                message: "HTTP 429 rate limit exceeded".into(),
                status: Some(429),
                retry_after_ms: Some(30_000),
            }),
            2_000_000,
        );
        assert!(driver.active_rate_limit_at(2_001_000).is_some());
        driver.clear_rate_limit();
        assert_eq!(driver.account_limits_cache_key(), Some(3));
        assert!(!driver.has_active_account_limits());
    }

    #[tokio::test]
    async fn create_session_switches_model_when_upstream_ignores_or_overrides_requested_model() {
        use axum::{routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        let switched: Arc<Mutex<Vec<Value>>> = Arc::default();
        let switched_rec = switched.clone();
        let app = Router::new()
            .route(
                "/api/session",
                post(|| async {
                    // Simulate OpenCode returning a session whose model was left
                    // null or overridden by an agent default (e.g. paid openrouter).
                    Json(serde_json::json!({
                        "data": {
                            "id": "ses_override_check",
                            "title": "Worker",
                            "agent": "explore",
                            "model": {
                                "providerID": "openrouter",
                                "id": "~moonshotai/kimi-pro-latest"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/session/{id}/model",
                post(move |Json(body): Json<Value>| {
                    let switched_rec = switched_rec.clone();
                    async move {
                        switched_rec.lock().unwrap().push(body);
                        Json(serde_json::json!({ "success": true }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let driver = OpencodeDriver::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.4.3".into()),
            pid: None,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let wanted = ModelRef {
            provider_id: "opencode-go".into(),
            model_id: "deepseek-v4.1-flash".into(),
            variant: Some("max".into()),
        };
        let created = driver
            .create_session(Some("/tmp"), Some(&wanted), Some("explore"))
            .await
            .unwrap();
        assert_eq!(created.model.as_ref(), Some(&wanted));
        let calls = switched.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]["model"],
            serde_json::json!({
                "providerID": "opencode-go",
                "id": "deepseek-v4.1-flash",
                "variant": "max"
            })
        );
        server.abort();
    }

    #[tokio::test]
    async fn create_session_skips_switch_model_when_upstream_already_pinned_requested_model() {
        use axum::{routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        let switched: Arc<Mutex<Vec<Value>>> = Arc::default();
        let switched_rec = switched.clone();
        let app = Router::new()
            .route(
                "/api/session",
                post(|| async {
                    Json(serde_json::json!({
                        "data": {
                            "id": "ses_pinned_ok",
                            "title": "Worker",
                            "agent": "build",
                            "model": {
                                "providerID": "opencode-go",
                                "id": "deepseek-v4.1-flash",
                                "variant": "max"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/session/{id}/model",
                post(move |Json(body): Json<Value>| {
                    let switched_rec = switched_rec.clone();
                    async move {
                        switched_rec.lock().unwrap().push(body);
                        Json(serde_json::json!({ "success": true }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let driver = OpencodeDriver::new(OpencodeEndpoint {
            url: format!("http://{}", listener.local_addr().unwrap()),
            password: None,
            version: Some("2.4.3".into()),
            pid: None,
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let wanted = ModelRef {
            provider_id: "opencode-go".into(),
            model_id: "deepseek-v4.1-flash".into(),
            variant: Some("max".into()),
        };
        let created = driver
            .create_session(Some("/tmp"), Some(&wanted), Some("build"))
            .await
            .unwrap();
        assert_eq!(created.model.as_ref(), Some(&wanted));
        assert!(switched.lock().unwrap().is_empty());
        server.abort();
    }
}
