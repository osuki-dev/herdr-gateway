//! Application configuration: CLI-facing types, persisted configuration, and
//! the shared tuning constants.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::agents;
use crate::backend::BackendKind;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TransportEncryptionMode {
    #[default]
    Required,
    Disabled,
}

impl TransportEncryptionMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Config {
    /// Captured-prefix storage selection; changing it requires a restart.
    #[serde(default, skip_serializing_if = "HistoryConfig::is_default")]
    pub(crate) history: HistoryConfig,
    pub(crate) server_id: String,
    pub(crate) label: String,
    pub(crate) listen: String,
    pub(crate) public_url: String,
    /// Hash of the admin token. The admin token lives in `pairing.json` and is
    /// used by the local `manage` UI; paired devices get their own tokens.
    pub(crate) token_hash: String,
    /// Controls how newly paired devices authenticate their HTTP transport.
    /// Existing encrypted device records keep working after this changes.
    #[serde(default, skip_serializing_if = "is_required_transport")]
    pub(crate) transport_encryption: TransportEncryptionMode,
    /// Answer every device route without asking for a token at all.
    ///
    /// For a mock or test double that has no pairing to offer and talks to a
    /// gateway bound to loopback. It is not a transport setting and is not
    /// implied by `transport_encryption: disabled`: cleartext means no
    /// envelope, never no authentication. Off unless the owner writes it, and
    /// said loudly at startup when it is on.
    ///
    /// Omitted from a written config when false, so an existing `config.json`
    /// round-trips untouched.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) dev_unauthenticated: bool,
    /// The terminal sessions: the built-in herdr-core. A file that names the
    /// removed tmux, Herdr or Desktop-terminal backends loads with them
    /// mapped (see [`retired_sessions`]); the next write drops them, as it
    /// drops `autostart_backends`, which applied only to those.
    #[serde(deserialize_with = "sessions_on_load")]
    pub(crate) sessions: Vec<SessionConfig>,
    /// Agent kind -> the executable `GET /api/agents/catalog` looks for on
    /// `PATH`. Only needed when a kind's binary is named something else on this
    /// machine; absent, every kind probes for its own name. Optional and
    /// omitted when empty, so an existing `config.json` keeps working untouched.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) agent_commands: BTreeMap<String, String>,
    /// Agent kind -> how the App lists that session agent: `"hidden"` keeps
    /// it out of the new-session list (its sessions stay listed and usable);
    /// absent, `"auto"` or anything else is automatic. Read from disk on
    /// every discovery, so a change applies without a restart. A plain
    /// string map, so an unknown value never stops the gateway from
    /// starting. Omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) agent_visibility: BTreeMap<String, String>,
    /// Let a paired phone put a session into its agent's own bypass mode
    /// (`POST /api/agent-sessions/{asid}/auto-approve` with `enabled: true`),
    /// after which that agent asks the owner nothing. On by default; the
    /// owner turns it off here, on this computer, with `false`. Turning
    /// auto-approve off is always allowed. Omitted when true.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub(crate) allow_remote_auto_approve: bool,
    /// Put the agent's own question, and the answers it is offering, into an
    /// approval or question push.
    ///
    /// Off, and it has to stay off by default. Everything else this gateway
    /// notifies with is locale-free or a name the user typed; this is the one
    /// switch that puts terminal text on a lock screen, and it travels through
    /// Expo's servers and Apple's or Google's to get there. It is worth having
    /// because "Claude is asking something" is not worth unlocking a phone for
    /// and "Run `rm -rf build/`?" is -- but that is the owner's trade to make,
    /// on their own machine, deliberately.
    ///
    /// Omitted from a written config when false, so an existing `config.json`
    /// round-trips untouched.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) rich_agent_pushes: bool,
    /// How this gateway gets an OpenCode agent to talk to. Absent, it starts
    /// one when it cannot find a running service, which is the behaviour the
    /// owner asked for; `{"autostart": false}` leaves that to them.
    #[serde(default, skip_serializing_if = "is_default_opencode")]
    pub(crate) opencode: agents::OpencodeConfig,
    /// DeepSeek Harness. Off unless `enabled` or `endpoint` is set. `autostart`
    /// defaults to true, matching OpenCode, but a missing key does not start a
    /// process until DeepSeek is enabled.
    #[serde(default, skip_serializing_if = "is_default_deepseek")]
    pub(crate) deepseek: agents::DeepseekConfig,
    /// The T3 Code agent adapter: off unless `enabled` or `url` is set.
    #[serde(default, skip_serializing_if = "is_default_t3")]
    pub(crate) t3: agents::T3Config,
    /// The Pi agent adapter: on, attached once a `pi` binary is found.
    #[serde(default, skip_serializing_if = "is_default_pi")]
    pub(crate) pi: agents::PiConfig,
    /// Private Codex app-server support is on unless explicitly disabled.
    /// Authentication and permission configuration remain owned by Codex.
    #[serde(default, skip_serializing_if = "is_default_codex")]
    pub(crate) codex: agents::runtime::CodexConfig,
    /// Installed FX is discovered by default; ACP starts only when a session is opened.
    #[serde(default, skip_serializing_if = "is_default_fx")]
    pub(crate) fx: agents::runtime::FxConfig,
    /// Local Qoder CLI ACP support; private children start only on explicit session operations.
    #[serde(default, skip_serializing_if = "is_default_qoder")]
    pub(crate) qoder: agents::runtime::QoderConfig,
    /// Opt-in GitHub Copilot CLI ACP support; never installs or signs in.
    #[serde(default, skip_serializing_if = "is_default_copilot")]
    pub(crate) copilot: agents::runtime::CopilotConfig,
    /// Claude Code native sessions through its official ACP adapter; on when
    /// `claude`, Node.js 22+ and the adapter or npx are found.
    #[serde(default, skip_serializing_if = "is_default_claude")]
    pub(crate) claude: agents::runtime::ClaudeConfig,
    /// Google Antigravity's own ACP server, `agy acp`; on when `agy` is found.
    #[serde(default, skip_serializing_if = "is_default_antigravity")]
    pub(crate) antigravity: agents::runtime::AntigravityConfig,
    /// The Cursor CLI's own ACP server, `agent acp`; on when `agent` is found.
    #[serde(default, skip_serializing_if = "is_default_cursor")]
    pub(crate) cursor: agents::runtime::CursorConfig,
    /// Master switch for service agents; terminal agents remain independent.
    #[serde(default, skip_serializing_if = "AgentRuntimeConfig::is_default")]
    pub(crate) agent_runtime: AgentRuntimeConfig,
    /// The shared SQLite store. Omitted from a written config while it is the
    /// default, so an existing `config.json` round-trips untouched.
    #[serde(default, skip_serializing_if = "StoreConfig::is_default")]
    pub(crate) store: StoreConfig,
    /// The `/mcp` endpoint for agents on this machine. On unless switched off.
    #[serde(default, skip_serializing_if = "McpConfig::is_default")]
    pub(crate) mcp: McpConfig,
    /// The owner's other computers. See `FleetConfig`.
    #[serde(default, skip_serializing_if = "FleetConfig::is_default")]
    pub(crate) fleet: FleetConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentRuntimeConfig {
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
}

impl Default for AgentRuntimeConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl AgentRuntimeConfig {
    fn is_default(&self) -> bool {
        self.enabled
    }
}

/// Who may invoke an upstream MCP server configured in Muqun's MCP Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpstreamScope {
    /// Only local interactive owner sessions (never delegated sub-tasks or remote peer tasks).
    #[default]
    LocalOnly,
    /// Local owner sessions and local delegated sub-tasks (never remote peer-originated tasks).
    Tasks,
    /// Any authenticated `/mcp` caller (still loopback-only).
    All,
}

/// Process / connection lifecycle for an upstream MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpstreamIsolation {
    /// One shared upstream connection/process reused across calls (serialized for stdio).
    #[default]
    Shared,
    /// Fresh connection/process per call (useful for stateful servers like browsers).
    PerSession,
}

/// Transport configuration for an upstream MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum UpstreamTransport {
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

/// One upstream MCP server registered in Muqun Gateway's unified MCP Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpstreamMcpConfig {
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) scope: UpstreamScope,
    #[serde(default)]
    pub(crate) isolation: UpstreamIsolation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) timeout_s: Option<u64>,
    /// Optional allowlist of tool name patterns (exact or `*` wildcards). Empty allows all non-denied tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) allowed_tools: Vec<String>,
    /// Optional denylist of tool name patterns (exact or `*` wildcards). Always overrides `allowed_tools`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) denied_tools: Vec<String>,
    pub(crate) transport: UpstreamTransport,
}

/// `{"mcp": {"enabled": false}}` removes `/mcp` and `/api/mcp/tokens*`, stops
/// the token sweeper and gives OpenCode no `MUQUN_MCP_*` environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpConfig {
    #[serde(default = "mcp_enabled_default")]
    pub(crate) enabled: bool,
    /// Give the agents the gateway starts the muqun server at launch
    /// (`mcp::inject`). Native Codex registers one missing host entry through
    /// its configuration API; terminal injection remains per launch. Omitted
    /// from a written Gateway config while on.
    #[serde(default = "mcp_enabled_default", skip_serializing_if = "is_true")]
    pub(crate) inject_into_agents: bool,
    /// Upstream MCP servers proxied through Muqun's unified MCP Hub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) upstreams: Vec<UpstreamMcpConfig>,
}

fn mcp_enabled_default() -> bool {
    true
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inject_into_agents: true,
            upstreams: Vec::new(),
        }
    }
}

impl McpConfig {
    pub(crate) fn is_default(&self) -> bool {
        *self == McpConfig::default()
    }
}

/// `{"fleet": {"accept_delegations": false}}`: other computers this one is
/// linked with may not open tasks here (`POST /api/tasks` with a gateway
/// token answers 403 `delegations_disabled`). On by default; the phone's
/// "Accept work from other computers" switch writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FleetConfig {
    #[serde(default = "default_true")]
    pub(crate) accept_delegations: bool,
}

impl Default for FleetConfig {
    fn default() -> Self {
        Self {
            accept_delegations: true,
        }
    }
}

impl FleetConfig {
    pub(crate) fn is_default(&self) -> bool {
        *self == FleetConfig::default()
    }
}

/// Whether the shared SQLite store is encrypted, and where its key lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum StoreEncryption {
    /// Plain SQLite. For machines where the state directory is already encrypted.
    Off,
    /// SQLCipher, keyed by `store.key` in the state directory.
    #[default]
    File,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoreConfig {
    #[serde(default)]
    pub(crate) encryption: StoreEncryption,
}

impl StoreConfig {
    pub(crate) fn is_default(&self) -> bool {
        *self == StoreConfig::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HistoryStorage {
    Memory,
    Sqlite,
}

/// What `history.storage` is when config.json does not say: making SQLite the
/// default is this one line (a config that names its storage keeps it).
pub(crate) const DEFAULT_HISTORY_STORAGE: HistoryStorage = HistoryStorage::Memory;

impl Default for HistoryStorage {
    fn default() -> Self {
        DEFAULT_HISTORY_STORAGE
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryConfig {
    #[serde(default)]
    pub(crate) storage: HistoryStorage,
    /// Whether the gateway folds what it reads of panes Herdr keeps no
    /// scrollback for into captured history (memory, and SQLite checkpoints
    /// when `storage` is `sqlite`). Off by default: an alternate-screen agent
    /// repaints in place and only watched stretches were ever kept, so the
    /// capture did not serve its main case. Off, panes are answered exactly as
    /// Herdr gives them, history routes answer `not_captured`, and stored
    /// checkpoints are left untouched -- neither read nor pruned -- until it
    /// is turned back on.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) capture: bool,
}

impl HistoryConfig {
    fn is_default(&self) -> bool {
        self.storage == DEFAULT_HISTORY_STORAGE && !self.capture
    }

    /// Whether SQLite checkpoints are read and written: both switches on.
    pub(crate) fn checkpoints(&self) -> bool {
        self.capture && self.storage == HistoryStorage::Sqlite
    }
}

/// `skip_serializing_if` for the OpenCode block, so an existing `config.json`
/// round-trips untouched until someone changes something.
pub(crate) fn is_default_opencode(config: &agents::OpencodeConfig) -> bool {
    config.enabled && config.autostart && config.binary.is_none()
}

pub(crate) fn is_default_deepseek(config: &agents::DeepseekConfig) -> bool {
    !config.enabled
        && config.autostart
        && config.endpoint.is_none()
        && config.token.is_none()
        && config.secret.is_none()
}

pub(crate) fn is_default_t3(config: &agents::T3Config) -> bool {
    *config == agents::T3Config::default()
}

pub(crate) fn is_default_pi(config: &agents::PiConfig) -> bool {
    *config == agents::PiConfig::default()
}

pub(crate) fn is_default_codex(config: &agents::runtime::CodexConfig) -> bool {
    *config == agents::runtime::CodexConfig::default()
}

pub(crate) fn is_default_fx(config: &agents::runtime::FxConfig) -> bool {
    *config == agents::runtime::FxConfig::default()
}

pub(crate) fn is_default_claude(config: &agents::runtime::ClaudeConfig) -> bool {
    *config == agents::runtime::ClaudeConfig::default()
}

pub(crate) fn is_default_antigravity(config: &agents::runtime::AntigravityConfig) -> bool {
    *config == agents::runtime::AntigravityConfig::default()
}

pub(crate) fn is_default_cursor(config: &agents::runtime::CursorConfig) -> bool {
    *config == agents::runtime::CursorConfig::default()
}

pub(crate) fn is_default_qoder(config: &agents::runtime::QoderConfig) -> bool {
    *config == agents::runtime::QoderConfig::default()
}

pub(crate) fn is_default_copilot(config: &agents::runtime::CopilotConfig) -> bool {
    *config == agents::runtime::CopilotConfig::default()
}

pub(crate) fn is_required_transport(mode: &TransportEncryptionMode) -> bool {
    *mode == TransportEncryptionMode::Required
}

/// `skip_serializing_if` for a flag whose absence is its default.
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// `skip_serializing_if` for a flag that is on when absent.
fn is_true(value: &bool) -> bool {
    *value
}

fn default_true() -> bool {
    true
}

impl Config {
    pub(crate) fn port(&self) -> u16 {
        self.listen
            .parse::<SocketAddr>()
            .map(|addr| addr.port())
            .unwrap_or(DEFAULT_PORT)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionConfig {
    pub(crate) id: String,
    pub(crate) label: String,
    /// A `socket_path` an older config carried: no longer a setting (the
    /// built-in terminal always uses the gateway's own socket, see
    /// `server::session_socket`), never written back. Tests point a session
    /// at a scratch server through it.
    #[serde(default, skip_serializing)]
    pub(crate) socket_path: String,
    /// Always written, so a rolled-back binary (for which an absent
    /// `backend` meant Herdr) reads it as herdr-core.
    pub(crate) backend: BackendKind,
}

impl SessionConfig {
    /// The built-in herdr-core session named `id`, on the gateway-managed
    /// socket.
    pub(crate) fn herdr_core(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: crate::terminal::factory::DEFAULT_BACKEND_LABEL.to_owned(),
            socket_path: String::new(),
            backend: BackendKind::HerdrCore,
        }
    }
}

/// A session entry as config files have held it: any backend, the
/// `backend` key absent for Herdr.
#[derive(Deserialize)]
struct StoredSession {
    id: String,
    label: String,
    #[serde(default)]
    socket_path: String,
    #[serde(default)]
    backend: Option<String>,
}

/// The sessions of removed backends this process has read, as
/// `<id> (<backend>)`, for the one notice that they are no longer managed.
static RETIRED_SESSIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The sessions of removed backends (tmux, Herdr, the Desktop terminal
/// daemon) found in configs read so far, once: a second call answers what
/// was read since.
pub(crate) fn retired_sessions() -> Vec<String> {
    std::mem::take(&mut *RETIRED_SESSIONS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The `sessions` array as loaded. herdr-core entries are kept as written.
/// Entries of the removed backends are dropped and recorded
/// ([`retired_sessions`]); their tmux/Herdr servers and terminals are left
/// running, outside the gateway. When nothing herdr-core is left, one
/// gateway-managed herdr-core session takes the first entry's id, so a
/// client that remembered the session keeps it.
fn sessions_on_load<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SessionConfig>, D::Error> {
    let (sessions, retired) = map_stored_sessions(Vec::deserialize(deserializer)?);
    if !retired.is_empty() {
        let mut seen = RETIRED_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        for session in retired {
            if !seen.contains(&session) {
                seen.push(session);
            }
        }
    }
    Ok(sessions)
}

/// The label herdr-core sessions carried before they were named "Terminal":
/// shown as "Terminal" now; a label the user chose is kept.
fn migrated_label(label: String) -> String {
    if label == "Herdr Core" {
        crate::terminal::factory::DEFAULT_BACKEND_LABEL.to_owned()
    } else {
        label
    }
}

/// [`sessions_on_load`]'s mapping: the sessions kept, and the retired ones
/// as `<id> (<backend>)`.
fn map_stored_sessions(stored: Vec<StoredSession>) -> (Vec<SessionConfig>, Vec<String>) {
    let first_id = stored.first().map(|session| session.id.clone());
    let mut sessions = Vec::new();
    let mut retired = Vec::new();
    for session in stored {
        match session.backend.as_deref() {
            Some("herdr-core") => sessions.push(SessionConfig {
                id: session.id,
                label: migrated_label(session.label),
                socket_path: session.socket_path,
                backend: BackendKind::HerdrCore,
            }),
            other => {
                let kind = match other {
                    None | Some("herdr") if session.id == DESKTOP_TERMINAL_ID => "Desktop terminal",
                    None | Some("herdr") => "legacy terminal",
                    Some("tmux") => "tmux",
                    Some(_) => "unknown backend",
                };
                retired.push(format!("{} ({kind})", session.id));
            }
        }
    }
    if sessions.is_empty() {
        if let Some(id) = first_id.filter(|_| !retired.is_empty()) {
            let id = if id == DESKTOP_TERMINAL_ID {
                String::from("default")
            } else {
                id
            };
            sessions.push(SessionConfig::herdr_core(id));
        }
    }
    (sessions, retired)
}

/// The session id the retired Desktop terminal daemon was configured under.
const DESKTOP_TERMINAL_ID: &str = "desktop-terminal";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PairingPayload {
    pub(crate) kind: String,
    pub(crate) server_id: String,
    pub(crate) label: String,
    pub(crate) url: String,
    pub(crate) token: String,
    /// QR-only bootstrap secret used to protect pairing before a device token
    /// exists. Older pairing files are upgraded the next time setup runs.
    #[serde(default)]
    pub(crate) transport_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PairingFile {
    pub(crate) payload: PairingPayload,
}

pub(crate) struct PublicUrlSelection {
    pub(crate) url: String,
    pub(crate) source: String,
    pub(crate) listen_host: String,
}

pub(crate) const CONFIG_FILE: &str = "config.json";

pub(crate) const PAIRING_FILE: &str = "pairing.json";

pub(crate) const PUSH_TOKENS_FILE: &str = "push-tokens.json";

pub(crate) const DEVICES_FILE: &str = "devices.json";

/// The generation of `devices.json` that the last write replaced, kept so a
/// device file that goes bad is recoverable rather than terminal.
pub(crate) const DEVICES_BACKUP_FILE: &str = "devices.json.bak";

pub(crate) const PID_FILE: &str = "gateway.pid";

pub(crate) const LOG_FILE: &str = "gateway.log";

pub(crate) const HERDR_PLUGIN_IMPORT_MARKER: &str = ".herdr-plugin-imported";

// Deliberately outside the common-service range and outside the OS ephemeral
// ranges (Linux 32768-60999, macOS 49152-65535) so setup rarely collides.
pub(crate) const DEFAULT_PORT: u16 = 23847;

// Scrollback a phone can page back through. Herdr keeps far more; this is the
// ceiling on a single read, and 1000 ran out after a few screens of an agent
// transcript.
pub(crate) const MAX_OUTPUT_LINES: u32 = 5000;

/// Normalizing costs more than streaming text does, and a phone opens on the
/// last screen or two, so the parts endpoint asks for less than the raw one by
/// default. A client that wants the whole scrollback still says so.
pub(crate) const PARTS_DEFAULT_LINES: u32 = 400;

pub(crate) const MAX_SEND_TEXT_BYTES: usize = 64 * 1024;

pub(crate) const PAIRING_CODE_CHARACTER_COUNT: usize = 8;

pub(crate) const PAIRING_CODE_TTL_MS: u128 = 5 * 60 * 1000;

pub(crate) const MAX_PAIRING_CODE_ATTEMPTS: u8 = 8;

pub(crate) const PAIRING_RATE_LIMIT_WINDOW_MS: u128 = 10 * 60 * 1000;

/// Pairing requests per window. Twelve: an owner pairing their devices again
/// after `required` transport refused the key-less ones (an emulator or two,
/// a phone, a linked computer) must not run into "too many pairing
/// requests" halfway. Online code guessing is bounded separately by the
/// eight-attempt lockout on each code (`MAX_PAIRING_CODE_ATTEMPTS`).
pub(crate) const MAX_PAIRING_REQUESTS_PER_WINDOW: usize = 12;

pub(crate) const MAX_SEND_KEYS: usize = 32;

pub(crate) const MAX_WORKSPACE_LABEL_CHARS: usize = 120;

/// How often each session's pane listing is read for the scrollback store.
pub(crate) const PANE_LISTING_INTERVAL: Duration = Duration::from_millis(1500);

/// A permission menu is a screenful. Reading more only slows the poll down.
pub(crate) const APPROVAL_READ_LINES: u32 = 60;

/// How many activity events one session's hub buffers for a slow subscriber.
///
/// Generous, because a subscriber that falls behind is dropped events, not
/// backpressure on the producer: a phone on a bad connection would otherwise
/// miss layout changes during a burst. Small enough that a session nobody is
/// reading holds nothing worth counting.
pub(crate) const ACTIVITY_EVENT_CAPACITY: usize = 128;

pub(crate) const MAX_PUSH_TOKENS: usize = 64;

pub(crate) const MAX_DEVICES: usize = 32;

pub(crate) const MAX_DEVICE_NAME_CHARS: usize = 80;

/// Device `last_seen` is kept in memory and only flushed to disk past this
/// interval so that routine polling does not rewrite the file on every request.
pub(crate) const DEVICE_LAST_SEEN_FLUSH_MS: u128 = 5 * 60 * 1000;

pub(crate) const MANAGE_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Herdr's general `pane.updated` subscription is intentionally coalesced and
/// can arrive several seconds after terminal output is already readable. While
/// a phone is actively viewing one pane, sample that pane locally and publish a
/// frame only when its actual content changes. Herdr's revision is coalesced
/// along with `pane.updated`, so it can remain stale even after `pane.read`
/// already exposes new text. This keeps the mobile SSE live without polling
/// every pane or sending unchanged terminal frames over the network.
pub(crate) const STREAM_OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(150);

pub(crate) const STREAM_OUTPUT_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// How often a live event stream re-checks that the device holding it is
/// still paired.
///
/// Every other route is authorised once, per request, and that is enough
/// because the request is over in milliseconds. An event stream is not: it is
/// authorised once and then runs for as long as the phone keeps it open,
/// which for a phone on a charger is days. So `DELETE /api/pairings/{id}` --
/// the button whose entire purpose is cutting off a device somebody no longer
/// controls -- removed the record while the revoked device carried on
/// receiving that session's terminal output, keystrokes and all, through the
/// stream it already had. Nothing timed it out either: the 15s keep-alive is
/// the gateway writing to the socket, so an idle connection never lapses.
///
/// Short enough that revocation is effective while somebody is still looking
/// at the screen they pressed it on; long enough that a stream costs one
/// mutex acquisition every few seconds and nothing else.
pub(crate) const STREAM_DEVICE_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

/// The oldest Herdr socket protocol this gateway knows how to speak.
///
/// There is deliberately no ceiling. `PROTOCOL_VERSION` in Herdr versions its
/// *bincode TUI* client/server link; the JSON socket API this gateway actually
/// speaks merely echoes the same number back from `ping`. Its bumps therefore
/// track terminal input work the gateway never touches -- 17 to 19, across
/// Herdr 0.7.5 to 0.8.0, was repeat counts, a text-commit message and a Kitty
/// keyboard report -- while the JSON schema itself has only ever grown
/// additively: new event types, new optional params, no field removed or
/// retyped. Pinning a maximum turned every future Herdr release into a total
/// outage for changes this gateway does not consume, and `herdr update` puts
/// that one command away. So a newer Herdr is assumed compatible, and a real
/// break is caught where it would actually surface -- the request that fails --
/// rather than by refusing to serve anything at all.
///
/// The floor stays, because old and new are not symmetric. A genuinely ancient
/// Herdr predates JSON fields this gateway requires, so failing fast beats a
/// stream of unrelated errors from every workspace, pane, and event request.
pub(crate) const HERDR_PROTOCOL_MIN: u64 = 17;

pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024;

/// The body a prompt, a slash command or a new task may carry: a pasted
/// log or a long goal is ordinary there. Only these routes take it, and
/// only from a caller `require_device` already let through
/// (`server::large_body_after_auth`); everything else stays at
/// [`MAX_REQUEST_BODY_BYTES`].
pub(crate) const MAX_PROMPT_BODY_BYTES: usize = 1024 * 1024;

/// Whether `path` is one of the routes that take [`MAX_PROMPT_BODY_BYTES`].
pub(crate) fn takes_large_body(path: &str) -> bool {
    path == "/api/tasks" || path.ends_with("/prompt") || path.ends_with("/command")
}

/// Version of the unified content model this gateway speaks. Declared on every
/// content envelope so a client renders what it knows and falls back for the
/// rest; additive changes bump the minor. 1.1.0 added the parts endpoint, which
/// is why `capabilities.parts` is now true: nothing in 1.0.0 changed shape.
/// 1.2.0 adds the Codex and opencode marker dictionaries -- more panes answer
/// `parts: "dictionary"` where they used to answer `parts: "text"` -- and again
/// changes no payload's shape. 1.3.0 adds the composer capabilities: a pane's
/// descriptor may now carry `composer`, and the file search endpoint answers in
/// the same envelope. Both are additions -- a 1.2.0 client reads every 1.3.0
/// payload unchanged and simply does not see the new field. 1.4.0 is the v2
/// slice: native protocol adapters feed the same parts, so a pane may answer
/// `parts: "native"` -- a third value of an enum that already had two -- and the
/// closed part set gains `approval`, which an old client renders through
/// `fallback_text` like any type it does not know. Again nothing existing moved.
/// 1.5.0 adds three read-only pane routes in the same envelope -- `context`,
/// `git/status` and `git/diff` -- behind the `pane_context` and `git_diff`
/// capabilities; no existing payload changes.
pub(crate) const CONTENT_SCHEMA_VERSION: &str = "1.5.0";

#[cfg(test)]
mod tests {
    use crate::*;

    /// A config.json as installs before herdr-core-only wrote it: a tmux
    /// session first, a Herdr one (no `backend` key), the Desktop terminal
    /// daemon, and settings that applied only to those. It loads as one
    /// gateway-managed herdr-core session under the first id, names what it
    /// dropped, and writes back without any of it -- a file that reloads clean.
    #[test]
    fn an_old_tmux_herdr_and_desktop_terminal_config_loads_as_herdr_core() {
        let old = json!({
            "server_id": "s1", "label": "mac", "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net", "token_hash": "abc",
            "sessions": [
                { "id": "old-tmux-7f1", "label": "tmux", "socket_path": "", "backend": "tmux" },
                { "id": "old-herdr-7f1", "label": "Herdr", "socket_path": "/run/user/1000/herdr.sock" },
                { "id": "desktop-terminal", "label": "Muqun Terminal",
                  "socket_path": "/home/u/.config/muqun-desktop/term.sock" }
            ],
            "autostart_backends": ["old-tmux-7f1"],
            "agent_launch_args": { "codex": [] },
            "agent_env": { "HTTPS_PROXY": "http://proxy:7890" },
            "agent_trust_folders": false
        });
        let (_, retired) =
            super::map_stored_sessions(serde_json::from_value(old["sessions"].clone()).unwrap());
        assert_eq!(
            retired,
            [
                "old-tmux-7f1 (tmux)",
                "old-herdr-7f1 (legacy terminal)",
                "desktop-terminal (Desktop terminal)"
            ]
        );
        let config: Config = serde_json::from_value(old).unwrap();
        assert_eq!(config.sessions.len(), 1);
        let session = &config.sessions[0];
        assert_eq!(session.id, "old-tmux-7f1", "the id a client remembered");
        assert_eq!(session.backend, BackendKind::HerdrCore);
        assert_eq!(session.socket_path, "", "the gateway-managed socket");
        assert!(crate::terminal::kept::session(&config).is_some());

        let written = serde_json::to_value(&config).unwrap();
        for gone in [
            "autostart_backends",
            "agent_launch_args",
            "agent_env",
            "agent_trust_folders",
        ] {
            assert!(written.get(gone).is_none(), "{gone}");
        }
        assert_eq!(written["sessions"][0]["backend"], "herdr-core");
        let (reloaded, retired) = super::map_stored_sessions(
            serde_json::from_value(written["sessions"].clone()).unwrap(),
        );
        assert_eq!(reloaded.len(), 1);
        assert!(retired.is_empty(), "{retired:?}");
    }

    #[test]
    fn only_the_old_default_label_is_renamed() {
        let stored = |label: &str| {
            serde_json::from_value(json!([{
                "id": "hc", "label": label, "socket_path": "", "backend": "herdr-core"
            }]))
            .unwrap()
        };
        let (old, _) = super::map_stored_sessions(stored("Herdr Core"));
        let (custom, _) = super::map_stored_sessions(stored("Build box"));
        assert_eq!(old[0].label, "Terminal");
        assert_eq!(custom[0].label, "Build box");
    }

    /// The mapped session serves terminals: its backend is herdr-core, here
    /// on a scratch server.
    #[cfg(herdr_core_embedded)]
    #[tokio::test]
    async fn the_mapped_session_opens_a_terminal_on_herdr_core() {
        let core = crate::terminal::backend::herdr_core::test_core::TestCore::start();
        let mut config: Config = serde_json::from_value(json!({
            "server_id": "s1", "label": "mac", "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net", "token_hash": "abc",
            "sessions": [{ "id": "default", "label": "tmux", "socket_path": "", "backend": "tmux" }]
        }))
        .unwrap();
        // Pointed at the scratch server instead of the gateway-managed socket.
        config.sessions[0].socket_path = core.socket().to_string_lossy().into_owned();
        let backend = crate::terminal_backend(&config.sessions[0]);
        assert_eq!(
            backend.metadata().await.unwrap().kind,
            BackendKind::HerdrCore
        );
        let tab = backend
            .create_tab(&crate::backend::CreateTab {
                workspace_id: None,
                cwd: Some(std::env::temp_dir()),
                label: Some("compat".into()),
                focus: false,
                env: None,
            })
            .await
            .unwrap();
        let pane = tab.active_pane_id.unwrap();
        assert!(backend
            .list_panes()
            .await
            .unwrap()
            .iter()
            .any(|p| p.id == pane));
        backend.close_tab(&tab.id).await.unwrap();
    }

    #[test]
    fn service_agents_and_master_runtime_default_on_roundtrip_explicit_off_and_reject_secrets() {
        let base = json!({"server_id":"synthetic-server","label":"fixture","listen":"127.0.0.1:23847","public_url":"","token_hash":"synthetic-hash","sessions":[]});
        let default: Config = serde_json::from_value(base.clone()).unwrap();
        assert!(
            default.codex.enabled
                && default.fx.enabled
                && default.qoder.enabled
                && default.agent_runtime.enabled
        );
        assert_eq!(serde_json::to_value(default).unwrap(), base);
        for key in ["codex", "fx", "qoder", "agent_runtime"] {
            let mut off = base.clone();
            off[key] = if matches!(key, "fx" | "qoder") {
                // Saving an explicit off setting must also retain its configured
                // retirement timeout, rather than replacing it with the default.
                json!({"enabled":false,"idle_timeout_secs":731})
            } else {
                json!({"enabled":false})
            };
            let config: Config = serde_json::from_value(off.clone()).unwrap();
            assert!(!match key {
                "codex" => config.codex.enabled,
                "fx" => config.fx.enabled,
                "qoder" => config.qoder.enabled,
                _ => config.agent_runtime.enabled,
            });
            assert_eq!(serde_json::to_value(config).unwrap(), off);
            let mut empty = base.clone();
            empty[key] = json!({});
            let config: Config = serde_json::from_value(empty).unwrap();
            assert!(
                config.codex.enabled
                    && config.fx.enabled
                    && config.qoder.enabled
                    && config.agent_runtime.enabled
            );
            let mut unknown = base.clone();
            unknown[key] = json!({"api_key":"synthetic-not-a-credential"});
            assert!(serde_json::from_value::<Config>(unknown).is_err());
        }
        let mut configured = base;
        configured["codex"] = json!({"enabled":true,"binary":"/synthetic/bin/codex"});
        let config: Config = serde_json::from_value(configured.clone()).unwrap();
        assert_eq!(config.codex.binary.as_deref(), Some("/synthetic/bin/codex"));
        assert_eq!(serde_json::to_value(config).unwrap(), configured);
    }

    #[test]
    fn the_store_block_is_left_out_when_default_and_strict_when_present() {
        let base = json!({
            "server_id": "s1",
            "label": "mac",
            "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net",
            "token_hash": "abc",
            "sessions": []
        });
        let config: Config = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(config.store.encryption, StoreEncryption::File);
        assert_eq!(serde_json::to_value(&config).unwrap(), base);

        let mut off = base.clone();
        off["store"] = json!({"encryption": "off"});
        let config: Config = serde_json::from_value(off.clone()).unwrap();
        assert_eq!(config.store.encryption, StoreEncryption::Off);
        assert_eq!(serde_json::to_value(&config).unwrap(), off);

        let mut unknown = base;
        unknown["store"] = json!({"foo": 1});
        assert!(serde_json::from_value::<Config>(unknown).is_err());
    }

    #[test]
    fn the_mcp_block_is_left_out_when_default_and_strict_when_present() {
        let base = json!({
            "server_id": "s1",
            "label": "mac",
            "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net",
            "token_hash": "abc",
            "sessions": []
        });
        let config: Config = serde_json::from_value(base.clone()).unwrap();
        assert!(config.mcp.enabled);
        assert_eq!(serde_json::to_value(&config).unwrap(), base);

        let mut off = base.clone();
        off["mcp"] = json!({"enabled": false});
        let config: Config = serde_json::from_value(off.clone()).unwrap();
        assert!(!config.mcp.enabled);
        assert_eq!(serde_json::to_value(&config).unwrap(), off);

        let mut empty = base.clone();
        empty["mcp"] = json!({});
        assert!(serde_json::from_value::<Config>(empty).unwrap().mcp.enabled);

        let mut unknown = base;
        unknown["mcp"] = json!({"path": "/x"});
        assert!(serde_json::from_value::<Config>(unknown).is_err());
    }

    #[test]
    fn history_storage_defaults_to_memory_roundtrips_sqlite_and_rejects_unknown_modes() {
        let base = json!({"server_id":"s", "label":"fixture", "listen":"127.0.0.1:23847", "public_url":"", "token_hash":"fixture", "sessions":[]});
        let default: Config = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(default.history.storage, super::HistoryStorage::Memory);
        assert!(serde_json::to_value(default)
            .unwrap()
            .get("history")
            .is_none());
        for storage in ["sqlite", "unknown"] {
            let mut configured = base.clone();
            configured["history"] = json!({"storage":storage});
            let parsed = serde_json::from_value::<Config>(configured);
            if storage == "sqlite" {
                assert_eq!(
                    serde_json::to_value(parsed.unwrap()).unwrap()["history"]["storage"],
                    "sqlite"
                );
            } else {
                assert!(parsed.is_err());
            }
        }
    }

    #[test]
    fn history_capture_defaults_off_and_roundtrips_when_on() {
        let base = json!({"server_id":"s", "label":"fixture", "listen":"127.0.0.1:23847", "public_url":"", "token_hash":"fixture", "sessions":[]});
        let mut configured = base.clone();
        configured["history"] = json!({"storage":"sqlite"});
        let sqlite: Config = serde_json::from_value(configured.clone()).unwrap();
        assert!(!sqlite.history.capture && !sqlite.history.checkpoints());
        assert!(serde_json::to_value(sqlite).unwrap()["history"]
            .get("capture")
            .is_none());
        configured["history"]["capture"] = json!(true);
        let on: Config = serde_json::from_value(configured).unwrap();
        assert!(on.history.checkpoints());
        assert_eq!(
            serde_json::to_value(on).unwrap()["history"],
            json!({"storage":"sqlite","capture":true})
        );
        let mut memory = base;
        memory["history"] = json!({"capture":true});
        let memory: Config = serde_json::from_value(memory).unwrap();
        assert!(memory.history.capture && !memory.history.checkpoints());
    }

    #[test]
    fn the_t3_block_is_read_from_config_json_and_left_out_when_default() {
        let base = json!({
            "server_id": "s1",
            "label": "mac",
            "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net",
            "token_hash": "abc",
            "sessions": []
        });
        let config: Config = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(config.t3, agents::T3Config::default());
        assert!(!config.t3.wanted());
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            base,
            "an absent t3 block stays absent"
        );

        let mut with_t3 = base.clone();
        with_t3["t3"] = json!({
            "enabled": true,
            "url": "http://127.0.0.1:3773",
            "pairing_token": "from-t3-pair",
            "runtime_mode": "approval-required"
        });
        let config: Config = serde_json::from_value(with_t3.clone()).unwrap();
        assert!(config.t3.wanted());
        assert_eq!(config.t3.url.as_deref(), Some("http://127.0.0.1:3773"));
        assert_eq!(config.t3.pairing_token.as_deref(), Some("from-t3-pair"));
        assert_eq!(serde_json::to_value(&config).unwrap(), with_t3);
        assert!(
            !format!("{config:?}").contains("from-t3-pair"),
            "the logged config never shows the token"
        );
    }

    #[test]
    fn a_config_without_agent_commands_still_loads_and_round_trips_unchanged() {
        // Every gateway already in the field has a config.json written before
        // this field existed. Reading one must not fail, and rewriting one must
        // not add noise to it.
        let existing = json!({
            "server_id": "s1",
            "label": "mac",
            "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net",
            "token_hash": "abc",
            "sessions": [{ "id": "default", "label": "Default", "backend": "herdr-core" }]
        });
        let config: Config = serde_json::from_value(existing.clone()).unwrap();
        assert!(config.agent_commands.is_empty());
        assert_eq!(serde_json::to_value(&config).unwrap(), existing);

        let with_override = json!({
            "server_id": "s1",
            "label": "mac",
            "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net",
            "token_hash": "abc",
            "sessions": [{ "id": "default", "label": "Default", "socket_path": "/tmp/h.sock", "backend": "herdr-core" }],
            "agent_commands": { "claude": "claude-canary" }
        });
        let config: Config = serde_json::from_value(with_override).unwrap();
        assert_eq!(
            config.agent_commands.get("claude").map(String::as_str),
            Some("claude-canary")
        );
    }

    /// A config from before the terminal socket stopped being a setting
    /// loads with its `socket_path`, and writing it back drops the key.
    #[test]
    fn an_old_socket_path_loads_and_is_not_written_back() {
        let old = json!({
            "server_id": "s1", "label": "mac", "listen": "127.0.0.1:23847",
            "public_url": "", "token_hash": "abc",
            "sessions": [{ "id": "hc", "label": "Terminal", "backend": "herdr-core",
                           "socket_path": "/run/user/1000/muqun-hc.sock" }]
        });
        let config: Config = serde_json::from_value(old).unwrap();
        assert_eq!(
            config.sessions[0].socket_path,
            "/run/user/1000/muqun-hc.sock"
        );
        let written = serde_json::to_value(&config).unwrap();
        assert_eq!(
            written["sessions"],
            json!([{ "id": "hc", "label": "Terminal", "backend": "herdr-core" }])
        );
    }
}
