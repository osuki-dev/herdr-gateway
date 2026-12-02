# Codebase context

## Purpose

This repository implements Muqun's local terminal gateway. It exposes one
authenticated HTTP/SSE contract over the terminals of its built-in herdr-core
and the agent sessions of the agent adapters. The repository, package, and
binary are `muqun-gateway`. Distribution and lifecycle are standalone. The tmux
and external Herdr backends are removed; the retired `herdr.gateway`
identifier remains only for migration compatibility.

## Shape of the codebase

- `src/lib.rs`: the `muqun_gateway` library and composition root -- module
  declarations, the legacy crate-root re-exports, `AppState`, and `run_main`.
  `src/main.rs` is a thin binary that calls `muqun_gateway::run_main`. Domain
  code lives in the module tree below. The root `Cargo.toml` is also a
  (single-member) workspace. The only public surface is `agents`
  (`AgentRuntime`, the adapter config types, `domain`, `use_cases`, `manager`,
  `ports`, `compose`), `platform::discovery`, `platform::i18n` and
  `set_directories`; everything else is `pub(crate)`, so a host crate can embed
  the agents plane without the HTTP server.
- `src/agents/compose.rs`: the one place that builds the `AgentRuntime` from
  settings (`RuntimeSettings`, `build_runtime`) and opens/attaches the shared
  store (`open_store`, `attach_store`); the server, the `agent` command and an
  embedding host all go through it.
- `set_directories` (`platform/store.rs`): pins the config and state
  directories once per process, ahead of `MUQUN_GATEWAY_*_DIR` and the
  platform defaults, for hosts that own where their files live.
- `src/cli/`: CLI arguments, subcommands, and dispatch.
- `src/test_support.rs`: shared test fixtures and fakes, compiled only for
  test builds.
- `src/agents/`: agents plane.
  - `domain/`: neutral agent entities: sessions, timeline, permissions, forms.
  - `ports/`: `AgentPort` (`ports/agent.rs`) and `SessionMirrorPort`.
  - `adapters/`: OpenCode, DeepSeek, Codex (`adapters/codex/`, private app-server
    stdio or verified shared-daemon Unix WebSocket; wire reference in `docs/codex-protocol.md`), T3 Code (`adapters/t3/`,
    Effect RPC over a WebSocket; wire reference in `docs/t3-protocol.md`), FX and
    Qoder CLI (`adapters/fx/`, `adapters/qoder/`), Pi (`adapters/pi/`,
    private `pi --mode rpc` children; see `docs/pi-protocol.md`), and the in-memory mirror.
    FX/Qoder share the bounded private stdio client and session projection in
    `adapters/acp/`; provider profiles retain their native launch, message-id
    and capability differences. Their drivers own session children and domain
    events; other service event streams are folded under `manager/`
    (`deepseek.rs`, `t3.rs`, `codex.rs`, `pi.rs`). See `docs/fx-protocol.md` and
    `docs/qoder-protocol.md` for their separate upstream contracts. Copilot
    (`adapters/copilot/`) also uses this private ACP driver, behind an opt-in
    `copilot` config block; see `docs/copilot-protocol.md` for discovery, existing
    authentication, advertised modes and permission boundaries.
  - `manager.rs`, `runtime.rs`, `use_cases/`: agent supervision and the
    session/prompt/interaction services. `runtime/t3.rs` holds T3's config
    block, its pairing-token-to-bearer credential (persisted by
    `platform/store/t3_credentials.rs` in SQLCipher when store encryption is
    enabled; the legacy private `t3-credential.json` is imported and removed
    only after verified persistence), and its attach and
    discovery. `runtime/codex.rs` adopts a verified existing Codex daemon connection
    or owns a private fallback child and its lifecycle;
    `adapters/codex/native_sessions.rs` retains accepted native session IDs scoped
    to the verified Codex home in the shared SQLite store. Selected unloaded
    sessions can request official same-ID resume after restart; this evidence
    grants neither runtime ownership nor permission to replay a prompt.
    Service agents default on for Codex and OpenCode. `runtime/fx.rs` and
    `runtime/qoder.rs` default to discovering installed CLIs without starting
    ACP; explicit session operations create private children. Both retain
    independent configuration and shutdown ownership.
  - `routes.rs`: the OpenCode-style agent-session API (global and legacy paths).
    The session-to-agent routes `manager_for_session` records (which adapter
    to ask for a session) are kept in the shared store's
    `agent_session_routes` namespace across restarts, the newest 4,096; a
    route is a hint of whom to ask, never an authorisation.
  - `session_routes.rs`: agent routes on terminal sessions -- a pane's drawn
    approval menu, read and answered on demand -- and the `501
    feature_unsupported` refusals of the removed pane-agent routes (spawn,
    session tasks, agent get/focus/send/skill). The agent catalog, the
    `/agents` list, the snapshot's `agents` and the legacy `agent-events`
    digest answer empty (the `agent_events` capability is no longer declared).
    No pane is watched for status or menus, so terminals raise no pushes.
  - `tasks.rs`, `approvals.rs`: task step logs and approval classification.
  - `child_usage.rs`: per parent session, the last known usage of each
    subagent child an adapter counted in the parent's token total (store
    namespace `child_usage`; 256 children per parent, 65,536 rows overall,
    least recently changed dropped first). A readable child replaces its row;
    one that is gone (a deleted OpenCode child, a missing Codex rollout, an
    unlisted DeepSeek subagent) contributes its retained row, so a total does
    not shrink. Rows are dropped when the parent session is deleted. DeepSeek
    children are `session/list` items with `origin: "subagent"` and
    `parentSessionId` (forks carry no `origin` and are not counted).
- `src/terminal/`: terminal control plane.
  - `backend/model.rs`: backend-neutral entities, commands, errors, and the
    `TerminalBackend` port. The port is the test surface for synchronous terminal
    use cases (topology and terminal I/O); `test_support::FakeHerdr` is an
    in-process implementation tests register by socket path. `BackendKind` has
    one variant, `herdr-core`; it stays as the config and wire spelling.
  - `backend/herdr_core/`: the built-in herdr-core backend, terminals only
    (`mod.rs`), the gateway-owned server (`server.rs`: embedded executable,
    private socket, start, generation check, upgrade), the framed attach with
    its reader task (`attach.rs`, `wire.rs`). Desktop never talks to it: its
    terminals use `/api/pty/ws` and `/api/pty/terminals*`. See "herdr-core"
    below.
  - `kept.rs`: kept terminals -- owner labels, the per-device cap, the
    revoked-device sweep, the herdr-core supervisor, and
    `GET`/`POST /api/pty/terminals`. `pty_ws.rs`: `/api/pty/ws`.
  - `backend/compat.rs`: maps neutral models into the legacy Herdr-shaped API
    older Apps read.
  - `routes.rs`: session/workspace/tab/pane HTTP routes, pane views
    (output/parts/files/context/git), the terminal SSE hub, the pane listing
    the scrollback store is fed from (every 1.5 s), and the native-session
    pushes.
  - `factory.rs`: the one call site that turns a session config into a live
    herdr-core backend; on a build without herdr-core every terminal call
    answers `501 terminals_unavailable`.
  - `scrollback.rs`: bounded scrollback retention and the application policy
    for observing frames and serving row-bounded reads. Callers do not assemble
    cache keys or compare output byte lengths.
  - `history.rs`, `history_memory.rs`, `history_sqlite.rs`, `history_routes.rs`:
    captured-history pagination use case and async repository port, the memory
    adapter, the opt-in SQLite checkpoint adapter, and authenticated HTTP
    boundary. Captured historical prefix only, separately from native ranges and
    the mutable viewport; bounded ephemeral snapshots. The additive
    `/history/segments` contract (`pane_captured_history_segments_v1`) pages
    retained segments in either storage mode; legacy `/history` remains one
    prefix. Storage is selected at
    composition from `config.history.storage` (default `memory`); `sqlite` keeps
    checkpoints in the shared store's `history` namespace, with verified native
    identities, replacement recovery and bounded retention. Operational and
    recovery constraints are in `docs/captured-history.md`.
    Segment boundaries are metadata, never fabricated rows or cross-segment
    deduplication. Each shape shares 5,000 rows/2 MiB/64 segments; global
    retention is 48 shapes/24 MiB/7 days, with separate 60-second snapshots.
    SQLite migrates old prefixes and recovers verified checkpoints before fresh
    writes can overwrite them; storage stats count shapes, not segments.
    App negotiation and its 2,000-row history window fix remain deferred.
  - `login_env.rs`: the `PATH` and `LC_CTYPE` recovered from a login shell,
    which an init system starts the gateway without. Written into the unit
    file.
- `src/connectivity/`: pairing identity, transports, and push.
  - `authority.rs`: pure pairing-code and credential authority; owns hashed
    device records (with their `DeviceKind`: `app`, or `gateway` for another of
    the owner's computers), token verification, install replacement, and
    last-seen policy.
  - `transport.rs`, `gateway_listener.rs`: the AES-GCM envelope and the listener
    bind behind the Tailscale-friendly address policy.
  - `routes.rs`: pairing and push-token registration routes.
  - `push.rs`: Expo notification payloads and the device records that receive
    them.
    `push_token_owner_binding_v1` declares paired-App-owned authenticated
    registrations; legacy unowned records are suppressed. Older Apps can skip
    registration for seven days from their cache: reopening is not sufficient.
    On each paired App, notifications OFF (wait for unregistration), then ON
    clears that cache and performs authenticated registration. Future App work
    must negotiate a stable registration revision, not re-register on every
    Gateway build or restart; seamless upgrade acceptance remains pending.
- `src/tasks/`: the work the gateway tracks. Domain types and the state
  machine (`domain.rs`), the `TaskStore` port with its SQLite adapter, the
  `TaskService` (delegate, wait, read, cancel, list, the task tree), command
  runs in a visible pane (`run_command.rs`), the startup/60 s reconcile of
  tasks nobody waits on and the follower that settles delegations from agent
  events as they arrive (`driver.rs`), change events for `/api/ws`, and
  `/api/tasks*` (including `POST /api/tasks`, a device opening a delegation).
  Delegations go to agent sessions only (ACP and the native adapters): a
  `delivery: "pane"`, or a terminal-only agent kind no session adapter
  serves (one of `agents::tasks::AGENT_KINDS` or the owner's
  `agent_commands`), is refused with `feature_unsupported` before anything is
  recorded. An open pane delegation stored by an older gateway fails on the
  next reconcile pass (`driver::PANE_AGENTS_REMOVED`); its agent is left
  alone in its terminal. A delegation is `done` only on an explicit signal --
  the agent's `tasks.complete` MCP call, the `MUQUN_TASK_DONE` marker in the
  session's last message (`marker.rs`, read by `service::turn_end`), or the
  device's `POST /api/tasks/{id}/complete`; a stop without one is
  `idle_unconfirmed`. Command tasks (`exec.run`) still run in a terminal tab
  (`run_command.rs`, `TaskBinding::Pane`); a named one (`name`, the task's
  `label`, unique among the caller's running commands) is how agents keep a
  server or watcher running across gateway restarts, with `ready` ending the
  start's wait early and `tasks.wait`/`tasks.cancel`/`tasks.read(what:
  "commands")` finding it by name (`TaskService::named_commands`). The
  server instructions and the `fleet-and-exec` skill tell agents so.
  The goal goes to the agent alone: how to finish is the MCP server's
  `instructions` and the `tasks.complete` description, never conversation
  text. `transcript.rs` cuts the consumed marker (and the instruction older
  gateways sent) from the served transcript of a task's session.
  An agent that needs the user says it is blocked (`tasks.complete` with
  `outcome: blocked`, or `MUQUN_TASK_BLOCKED`): the task is `waiting`, and
  stays so through idles until the agent works on a later turn or finishes
  (`TaskService::blocked_at`/`settle`).
  An open task's `progress` line (what it is doing now) and the agent
  session names behind an open task's `TaskView.title` live in
  `TaskService` memory only, fed by agent events and pane polls; progress is
  published at most every 2 s per task. An ended session delegation stores
  its session's last name (`session_title`). A device's default task folder
  (`default_cwd`, named from `~`) is served by `GET /api/tasks/defaults` and
  a `defaults` frame on `subscribe_tasks` (capability `task_defaults`); the
  blocked outcome, the waiting line, `title` and the worded `progress` are
  `task_outcome`.
  Every task carries `parent_task_id` and `origin`; `children` counts are
  computed when a view is made, never stored. The driver's pass deletes
  tasks that ended over 30 days ago (`TASK_RETENTION`) with their events;
  the MCP sweep deletes token rows revoked or expired over 7 days ago.
- `src/fleet/`: this machine's capability manifest (agents, terminal backends,
  probed toolchains, task counts) behind `GET /api/fleet/self` and the
  `fleet.*` MCP tools, which also list the linked computers from what this
  gateway last heard, at once (`FleetService::describe`/`list` over
  `PeerService::reachability`); a stale peer is checked and its manifest
  fetched in the background, one refresh per peer at a time
  (`refresh_later`).
  The owner's other gateways (`peers.rs`, `peers_sqlite.rs`, `/api/peers*`
  and `PUT /api/fleet/settings` in `peer_routes.rs`, `muqun-gateway peers`):
  a peer is linked by pairing with it as a phone does, as a device of
  `kind: gateway`, and its token, device id and transport key live in the
  shared store's `peers` table. `peer_client.rs` speaks to it through its
  device API, sealed when it issued a transport key. On the receiving side a
  gateway token reaches only `require_device_or_peer` routes (the task
  routes except `complete`, `subscribe_tasks`, `GET /api/fleet/self`,
  its own `DELETE /api/pairings/{id}`); `require_device` refuses it with
  `peer_forbidden`. `fleet.accept_delegations` is the accept switch.
  A linked computer's agent goal runs only on an agent with
  `AgentPort::scoped_session_credentials` (the ACP drivers), in a session
  with a task-session credential (`mcp/session_tokens.rs`); other agents
  refuse it with `delegation_scope_unsupported`.
  `exec.run(machine)` uses `POST /api/tasks` with `kind: command` to run a
  short command on a peer without starting an agent. It retains a command
  mirror and returns bounded output through `tasks.wait`; the receiver
  restricts the working directory to its home and the sender enforces one hop.
  A peer command keeps a single background observer after the create request
  returns its handle, so its exit reaches waiters and result notices promptly;
  the driver restores that observer after a restart without resending the command.
  A `peers` row is keyed by this gateway's own id; the `server_id` the
  peer gave is display data, and a second link giving one already held is
  `409 peer_conflict`, never a merge. An owner-given `server_id` on
  `POST /api/peers` must match the claim answer (`409
  peer_identity_mismatch`). A gateway-kind login record's `server_id` is
  set only by the owner's mint (`POST /api/pair/pending`), never by the
  claimant's `POST /api/pair/request`, since unlinking revokes by it. On the other side a gateway enrolment
  has no install id, so a claim can never replace or revoke another
  device; a link that fails after the claim revokes what it enrolled, with
  that device's own token. A name another peer holds is refused
  (`409 peer_name_taken`), never silently replaced.
  After rolling a gateway back below the build that added device kinds,
  revoke its gateway devices: an older build reads them as app devices.
- `src/mcp/`: the gateway as an MCP server for local agents: `/mcp` on the
  existing listener (loopback, proxy-header refusal, assistant token in
  `auth.rs`), the tools in `tools.rs` (which file what they start under
  the calling task through `lineage.rs`), assistant tokens (`tokens.rs`,
  `tokens_sqlite.rs`, pane-bound issue and sweep in `issue.rs`,
  task-session credentials for sessions started for another computer's task
  in `session_tokens.rs` -- minted per task, given only in that session's
  ACP `mcpServers`, limited to its own `tasks.read`/`tasks.complete`
  (`ALLOWED_TOOLS`), dead when the task ends and revoked then, on session
  deletion and at every start, which also fails such tasks left open;
  `task_scoped_sessions` records those sessions so the ACP driver never
  gives one the shared credential (`AcpDriver::start_servers` fails closed),
  `/api/mcp/tokens*` in `token_routes.rs`), per-host client config in
  `hosts.rs`, and the server handed to the session agents the gateway
  drives (`inject.rs`: OpenCode's runtime API and the ACP drivers' session
  servers; no user file is written). Off with `mcp.enabled: false`;
  contract in `docs/mcp.md`. `McpConfig` denies unknown fields: a config.json
  that sets `mcp.inject_into_agents` does not load in a build from before
  it, so rolling back to such a binary means removing that key first.
- `src/search/`: full-text search over agent session content
  (`GET /api/search`, capability `session_search_v1`; contract in
  `docs/session-search.md`). A trigram FTS5 index in its own
  `store/search.sqlite3` (derived data, rebuilt when it does not open),
  written by one background worker (`indexer.rs`) from each agent's own
  store without waking a session (`sources.rs`: Claude transcripts, Codex
  rollouts by byte offset, OpenCode's SQLite store read-only, Pi's session
  files); other agents are indexed from domain events and the mirror. Rows
  pass through `tasks::transcript::hide_in_items` first; tool output is
  never indexed. Per-session watermarks survive restarts.
- `src/platform/`: shared infrastructure.
  - `store/`: the shared SQLite store (`sqlite.rs`, one worker thread,
    migrations per domain) and its optional SQLCipher key file (`db_key.rs`);
    selected by `store.encryption`.
  - `config.rs`: configuration types and the shared tuning constants.
  - `store.rs`: config/device/pairing/push-token persistence, PID files, and
    secret-file permissions.
  - `http.rs`: the versioned content envelope, API errors, device
    authentication, and request validators.
  - `server.rs`: HTTP startup, the middleware stack (encrypted transport,
    compression gate, security headers), and route composition via each
    domain's `mount()`.
  - `setup.rs`: setup, Herdr plugin import, and the
    service/background lifecycle.
  - `manage.rs`: crossterm management views (overview, terminals, devices,
    settings). Settings is one row per setting (`Setting`: value, one-line
    explanation, config key; Enter toggles, opens a chooser or edits), the
    footer one navigation line plus the view's own keys; default-cancel scope
    confirmations, selected-row scrolling and cell-safe, `…`-cut rows.
  - `lifecycle.rs`: shared CLI/TUI start/stop/restart/status ownership and
    transition checks; serializes commands separately from the runtime state lock.
  - `update.rs`: explicit official GitHub release checks and self-update, stable by
    default and preview only with `--channel preview`. Preview resolves the highest
    numeric `X.Y.Z-preview.N` from a bounded, fully fetched release listing;
    requires the complete four-platform binary/checksum matrix, verifies bounded
    HTTPS downloads, SHA256/native platform/version, then atomically replaces with
    exact-image rollback. Retains one lifecycle controller across downtime; no
    automatic update polling, downgrades or history database.
  - `metadata.rs`: capabilities, health metadata, and session liveness ordering.
  - `uploads.rs`, `assets.rs`: phone uploads and the workspace asset index.
    `video.rs` shares bounded content-based container recognition across upload
    acceptance, authenticated readback, and workspace/session metadata. Container
    recognition does not promise device codec support; filenames and client MIME
    never authorize a video upload.
  - `git.rs`: read-only, bounded `git` for one pane's checkout -- the
    branch line, the changed-file list with totals, and one file's unified patch
    a page at a time -- behind the `pane_context` and `git_diff` capabilities.
    Fixed argument lists, one validated path after `--`, a timeout and an output
    cap, `--no-optional-locks` so the agent's index lock is never taken.
  - `i18n/`, `parts.rs`, `discovery.rs`, `openapi.rs`, `routes.rs`,
    `service.rs`, `state_lock.rs`: localization (one catalog file per
    language), pane-output parsing,
    capability discovery, the OpenAPI/Scalar spec, the platform routes, service
    unit files, and the single-owner state lock.
- `docs/mcp.md`: the MCP server, assistant tokens, host setup and the Tasks API.
- `docs/content-model.md`, `docs/agent-api.md`: the two wire contracts shared
  with the app team -- the versioned content envelope and part set, and the
  agent-session field names. Contract tests in `platform/parts.rs` and
  `agents/domain/` enforce them.
- `install.sh`, `release.sh`, `.github/workflows/release.yml`: standalone
  installation and releases. The plugin manifest/fetch step are retired;
  import compatibility and historical fixtures remain.
  Existing installs delegate to the identified protected updater without shell
  overwrite or a second restart. For protected updaters predating channels, explicit
  preview installation verifies a new preview helper and invokes its fixed-target
  bootstrap, reusing update/lifecycle locks, service-owner validation and rollback.
  Truly legacy installs remain refused with manual migration guidance. Fresh
  installs pin one selected-channel tag for HTTPS binary/checksum downloads
  in private staging and verify SHA256 (integrity, not signing). Native
  ELF/Mach-O architecture is checked before staged execution; a time/output-bounded
  `--version` probe must match the pinned tag before publication. Fresh installs
  require curl and sha256sum/shasum; macOS also requires preinstalled system Perl
  for direct `link()` atomic no-clobber publication and fails closed without it.
  No automatic dependency or global installation is attempted. Numbered stages report
  OK/FAILED/UNCONFIRMED; supported TTYs use real curl progress, with plain
  NO_COLOR/dumb/non-TTY output and narrow-terminal-friendly stage labels.

There are no nested `CONTEXT.md` files at present.

## Domain model and data flow

The stable domain concepts are sessions, workspaces, tabs, panes, agents,
terminal output, and backend commands. A configured session is a herdr-core
`TerminalBackend` (normally one, the gateway-managed server). HTTP handlers
authenticate a device, resolve `sessionId`, invoke the backend port, then pass
neutral results through the compatibility mapper. `TerminalBackend::activity_stream`
normalizes herdr-core events into the internal vocabulary for SSE and push.

### Configs from tmux/Herdr installs

`Config.sessions` is read through `config::sessions_on_load`: herdr-core
entries are kept as written; `tmux`, Herdr (no `backend` key) and Desktop
terminal-daemon entries are dropped and recorded (`config::retired_sessions`).
When nothing herdr-core remains, one gateway-managed herdr-core session takes
the first entry's id, so a client that remembered it keeps it. `run` and
`setup` say once which sessions are no longer managed, and `run`, once it
holds its state lock and port, writes the config back without them (the
original kept as `config.json.before-herdr-core`); `backend` is always written so an earlier herdr-core-aware binary
reads herdr-core. Fields that applied only to removed features
(`autostart_backends`, `agent_launch_args`, `agent_env`, `agent_trust_folders`)
are ignored on read and dropped on write. Live tmux/Herdr servers are never
stopped, migrated or adopted.

Two planes are implemented here: the terminal control plane
(`TerminalBackend`) and the agents plane (`AgentPort`).
`/api/discovery` additionally reports an SSH plane, but that is the app's own
transport -- the phone can open an SSH connection and tunnel the gateway's
loopback port, and the same HTTP API answers on the far side -- not a gateway
subsystem; the gateway implements no SSH client or server.

The gateway owns pairing identity, device tokens, network listener, backend
registry, Manager, SSE fan-out, and lifecycle. A backend owns only interaction
with its terminal system. The first session is compatibility-sensitive because
older Muqun UI currently opens the first `/api/sessions` item.

HTTP extracts credentials and maps errors; `connectivity/authority.rs` decides
whether a credential is a paired device or the narrow local-manager identity.
Device records persist only token hashes. File I/O stays in
`platform/store.rs`, so credential policy is testable without HTTP or disk.

### Linked computers

A peer is a `gateway` device on the other side: this gateway paired with it
as a phone would and holds an ordinary device token for it, which there
reaches only the peer routes (`require_device_or_peer`). Nothing pings a
peer on a timer: `PeerService::checked` pings one whose last answer is over
60 s old when something needs it (`GET /api/peers`, `fleet.*`), and it is
reachable while that answer is under 2 minutes old; a 401 forgets it. Its
compact manifest is cached in its row for 60 s (`manifest_of`). `fleet.*`
never waits on a peer except `fleet.describe(machine: <peer>)` on a peer
not checked lately or without a manifest; a manifest is asked for at most
once a minute, answered or not. The
computers the user `@`-named when opening a task (`POST /api/tasks`
`mentions`, checked against the peer names) are stored on the task
(`Task::mentions`) and reach the agent only through `tasks.read` of its own
task, never through its conversation.

### Agent configuration (`agent_config_v1`)

`src/agents/config_routes.rs`. Owner only, on both verbs (`require_device`:
a paired App or the local desktop; the admin token only in cleartext mode,
where it acts as the App). A linked computer's token, an agent's MCP token
and the admin token in encrypted mode are refused. A same-user process can
already read the local desktop's token and `config.json`, so this adds no
reach beyond the owner's account; a path is checked when stored, not at
launch. Reads and writes the gateway's own `config.json`
(the path it runs from) under `acquire_config_lock`, changing only that
agent's block.

- `GET /api/agents/config` → `{"agents":{"<kind>":{<fields>,"revision"}}}`
  for `opencode`, `deepseek`, `t3`, `pi`, `codex`, `fx`, `qoder`, `copilot`,
  `claude`, `antigravity`, `cursor`, every field present (unset optionals
  `null`). Secrets (`deepseek.token`/`secret`, `t3.token`/`pairing_token`)
  answer `true`/`false` (set or not), never their value.
- Fields: opencode `enabled, autostart, binary`; deepseek `enabled,
  autostart, endpoint, token, secret`; t3 `enabled, url, token,
  pairing_token, runtime_mode`; pi `enabled, binary, session_dir, approvals,
  idle_timeout_secs`; codex, copilot `enabled, binary`; claude `enabled,
  binary, acp_package, idle_timeout_secs`; fx, qoder, antigravity, cursor
  `enabled, binary, idle_timeout_secs`.
- `PATCH /api/agents/{kind}/config`: the changed fields only, plus optional
  `revision` from the GET; answers the stored block (same shape) with
  `"restart_required": true`. `null` clears an optional field or secret.
- Validation: `binary` an absolute (or `~/`) path to an existing executable
  file, no `..`; `session_dir` an existing directory; `acp_package`
  `[@scope/]name[@version]` in npm's name characters (nothing npm or `npx`
  reads as an option, path or URL); `url`/`endpoint` http(s) with a host and
  no credentials; `runtime_mode` `full-access|approval-required|auto-accept-edits|auto`;
  `approvals` `ask|never`; `idle_timeout_secs` 60-604800; secrets 1-4096
  characters, no whitespace. Errors: `400 invalid_field {field, message}`
  (nothing written), `404 unknown_agent`, `409 config_changed` when
  `revision` no longer matches the stored block (an HMAC of it, secrets
  included, under a random per-process key: not an oracle for a secret, and
  stale after a restart), `503 config_locked`/`config_unavailable`.
- Every field applies when the gateway next starts: agent runtimes read their
  block once, at start, and none reconfigures live today.

### Agent upstream contract baselines

OpenCode's upstream baseline is **2.0.27**, released October 12, 2026. The
contract was checked against published source and mocked protocol replies;
this is not live macOS/Linux platform certification. Discovery authenticates
`GET /api/info`, requires a valid live PID and a known 2.x version, and matches
any registered PID/version. Supervision also tracks the registration identity
and reattaches when the instance changes. Credential-bearing debug output is
redacted. Explicit `OPENCODE_URL` / `HERDR_GATEWAY_OPENCODE_URL` endpoints are
attach-only: failed identity, authentication or version checks must not start a
local fallback service. Older and future major versions are refused.

Gateway absorbs upstream mappings without requiring an existing App update.
The legacy session-list/children arrays remain; the additive page endpoint is
gated by `agent_session_pages_v1` and per-agent `sessionPagination` (OpenCode
and Codex). It preserves provider page order without automatically following
pages. The current App's fifty-session request does not become full pagination.
See [Agent API](docs/agent-api.md#get-apiagent-sessionspage) for the contract.

DeepSeek's **rc.2** mapping reads `session/projections.asOfSeq` as the
authoritative history cut and retains it across backward pages
(`DeepseekClient::read_history`): the opening read keeps the newest pages
within `INITIAL_HISTORY_RETAINED_BYTES` (2 MiB) and says `hasMore` rather
than failing for the size of a history, and the driver keeps a per-session
cursor (`through_seq`, the oldest seq delivered, carried tool results) that
`load_earlier_timeline` continues from, one batch within
`MAX_HISTORY_RETAINED_BYTES` (8 MiB) at a time, until seq 0. The
end-of-run refetch of the newest messages never moves that cursor back up. File references
use `fileReferences/list` with the live session as `agentId`; workspace file
list/stat use `workspaceFileScopeId`, not a directory substituted for session
scope. Model switching reads the returned `selected` model; readiness requires
a matching `server-response`/`rpcId`, successful result and model-catalog shape,
not merely HTTP 200. No upstream package replacement is required. Existing HTTP
and HTTP-backed reverse-proxy paths are preserved; **0.2.1-alpha.2** native
HTTPS Origin/Cookie handling and optional asynchronous questions with late
answers remain unsupported. Do not generalize that limitation to every HTTPS
reverse proxy or to ordinary blocking forms.

Codex targets stable **rust-v0.162.1**. Its default-enabled service adapter runs
a verified existing daemon connection on Unix, falling back to one private
`codex app-server --listen stdio://` child from the existing `PATH`
and CLI authentication/configuration; Gateway never installs or logs in for the
owner. `codex.enabled: false` disables it; `agent_runtime.enabled: false` disables
all service agents. Primary preference is `opencode`, `deepseek`, `t3`, `codex`. Model/effort
selection is ephemeral Gateway-local next-turn state, pending until authoritative
normalization confirms application; it is not a fabricated pre-turn upstream
update. Unsupported optional features remain false. See
[Codex protocol reference](docs/codex-protocol.md) for mappings and limits.

T3 requires orchestration protocol **2** in the public descriptor. Legacy,
missing, unknown, and malformed versions are rejected before pairing. Revert
and cumulative VCS diff remain unsupported. See [T3 protocol reference](docs/t3-protocol.md).
Real Codex and paired App/macOS checks for this phase are deferred by user
instruction; source/fixture evidence does not replace the required acceptance.

## Engineering conventions

- Keep backend branching in adapter construction or adapter modules, not route
  handlers and application workflows.
- Treat backend IDs as opaque untrusted input. Validate them before forming any
  native command.
- Preserve the legacy `herdr` metadata and response envelope until the app
  compatibility floor explicitly changes.
- Setup and imports must be idempotent and preserve pairing identity. Write
  secrets atomically with `0600` files under `0700` directories.
- Errors returned to clients are bounded and generic; detailed backend errors
  belong in local logs. Avoid logging bearer or admin tokens.
- Prefer small neutral model additions over copying a use case per backend.
- A removed feature a client may still
  call answers `501 feature_unsupported`, the code Apps read as "not on this
  gateway" rather than an outage to retry.

## Configuration and deployment

Standalone config defaults to `~/.config/muqun-gateway`; mutable state defaults
to `~/.local/share/muqun-gateway`. An install that predates the muqun-gateway
rename is migrated once, automatically, the first time either directory is
resolved: if the new name is absent and the old `herdr-gateway` one is
present, it is renamed in place (an atomic same-filesystem `rename`, so there
is no partially-migrated state) and never looked at again. The Herdr plugin
supplies its own directories through environment variables until
`import-herdr-plugin` writes the migration marker. After that, direct CLI and
legacy environments share standalone ownership. Explicit
`MUQUN_GATEWAY_CONFIG_DIR`/`MUQUN_GATEWAY_STATE_DIR` overrides take precedence;
service units pin the resolved paths so service and ordinary runs share identity.

Lifecycle uses a live state-lock owner, verified as a gateway process, not a
PID-file value or a port scan, for running status and direct signals. A separate
`state/lifecycle/gateway.lock` serializes lifecycle commands. Detached startup
waits for the child's authenticated local manager endpoint and reports/reaps
failed starts. Supervised actions go through the installed user unit/LaunchAgent;
custom user systemd units must use process-only shutdown, and system units are
left to their operator. A failed stop never starts a replacement. Gateway
autostart registers the service; herdr-core is always started by the gateway.
Gateway shutdown never terminates terminals. Disabling gateway autostart preserves whether it was running.
On Linux, safety and identity checks follow daemon-reload and inspect effective
systemd properties, including drop-ins. `busctl` supplies structured argv and
environment values that `systemctl show` renders lossily. Unpinned older units
also require the inherited manager environment; unsupported environment files,
custom stop hooks, missing inspection tools, or ambiguous ownership fail closed.
TUI clipping/wrapping measures display cells using POSIX `wcwidth` under a private
thread-local UTF-8 locale, without changing the multithreaded process's global locale.

The public listener is normally localhost behind Tailscale Serve HTTPS or a
Tailscale IPv4 address. HTTPS is preferred. Application transport encryption is
`required` by default and binds a per-device AES-GCM key to each newly paired
device, so its bearer token is not sufficient by itself. `disabled` is an
explicit token-only compatibility mode. In `required` mode every device is
held to it: a record paired while the setting was `disabled` holds no
transport key, and its bearer-only requests are refused with
`426 device_repair_required` by `require_device`/`require_device_or_peer`
(so by every device route) until it pairs again. Switching to `required`
therefore means pairing every earlier device again; switching to `disabled`
keeps serving sealed devices on their token.

HTTP calls and manual HTTP code pairing remain supported. HTTP inside a
verified SSH or Tailscale tunnel differs from plain HTTP on an unprotected
LAN/WAN link; a hostname or address range alone is not evidence of protection.
Without the QR's pairing key, the manual claim sends `code` and `request_id`
without an application encryption envelope. A response key derived from those
values cannot protect credentials from passive capture of both legs on an
unprotected link. Use the QR key, a verified protected tunnel, or HTTPS where
available. A gateway linking to another (`POST /api/peers`) gets that key
from the mint: `POST /api/pair/pending` answers `pairing_key` in `required`
mode, the phone hands it over with the code, and `peer_client::claim` seals
the claim as the phone's QR claim is sealed and takes only an answer sealed
under that key and bound to the claim's nonce (`claim_unsealed`,
`claim_not_opened`). Without the key (an older app, `muqun-gateway peers
link`), the code-sealed answer is kept, but an answer in the clear from a
gateway that said `required` of itself is refused.

`fleet.accept_delegations` (default `true`) is whether linked computers may
open tasks here; the phone's switch writes it (`PUT /api/fleet/settings`),
changing only that key in `config.json`.

### herdr-core

herdr-core (`hc`) is built into the gateway and used only for terminals;
agents go through ACP. Users never install it. `build.rs` embeds the release
pinned in `herdr-core.pin` (version and per-target sha256 from
`https://releases.herdr.dev/core/latest.json`) for the build *target*: a
verified `vendor/herdr-core/<version>/` cache, else a verified `curl`
download into it; `MUQUN_HERDR_CORE_ARCHIVE` names a local archive (verified)
and `MUQUN_HERDR_CORE_BINARY` an executable (unverified, development only).
Release and preview jobs run `scripts/fetch-herdr-core.sh <target>` on the
host first, so `cross` containers need no network. Targets without an
upstream build and non-Unix targets compile without it (`server::EMBEDDED`
false): they have no terminals at all -- every terminal route answers `501
terminals_unavailable` and nothing herdr-core is advertised; pairing and
agent sessions work as ever.
Bumping herdr-core is editing `herdr-core.pin` (and `PROTOCOL_GENERATION`
when the generation moves).

The gateway writes the embedded executable to
`<state>/herdr-core/<version>/herdr-core` (directories `0700`, file `0755`,
atomic, rewritten when missing or its hash differs) and only ever runs that
copy: no `PATH` lookup, no runtime download. The server runs as
`HC_SESSION=muqun` (its state is herdr-core's own
`$XDG_STATE_HOME/herdr-core/muqun`) on `$XDG_RUNTIME_DIR/muqun-gateway/hc.sock`,
else `<state>/herdr-core/run/hc.sock`, always: a session's `socket_path` is
no longer a setting. One an older config carries is read and dropped on the
next config write (`SessionConfig::socket_path` is never serialized); the
gateway follows it only while it is positively held
(`server::retired_state`): its directory passes the private-directory
checks, the kernel's peer credentials of the listener (`SO_PEERCRED` on
Linux, `LOCAL_PEERPID` and `getpeereid` on macOS) name this user and an
executable under `<state>/herdr-core/`, and the server lists a live
terminal. Certainly not held (non-private path, nothing listening, another
user or executable, no live terminal) moves to the default socket for good;
this gateway's own server there with no live terminal (`Retired::Empty`:
only finished terminals or idle holders) is stopped first with
`server.stop`, since herdr-core runs one core per session and state and a
second core would refuse to start (a failed stop is logged and retried on
the next pass). A `server start` refused with "the core listens at X" is
handled the same way: X empty and its own, stopped and the start retried;
X with live terminals, followed until they close; anything else, the usual
refusal;
an answer that cannot be read uses the default for now and asks again in
15 s (`retired_socket_choice`), so neither a passing failure strands
terminals nor an unidentified socket is used. The path is remembered in
`<state>/herdr-core/retired-socket` across config writes; each outcome is
logged once. `ensure_own` (the foreign-server refusal) identifies the
server the same way, from peer credentials, never from a pid it reports. A
server with live terminals is never stopped. At start, a config whose
sessions still carry `socket_path` or the label `Herdr Core` is written back
once without them, as for retired backends (`config.json.before-herdr-core`
kept). A debug build takes the socket
from `MUQUN_GATEWAY_DEBUG_TERMINAL_SOCKET` (subprocess tests). A socket
directory that is a symlink, not this user's, or too long fails closed. Gateway-private and
service-manager variables (`MUQUN_*`, `HERDR_*`, `HC_*`, `TMUX*`,
`INVOCATION_ID`, ...) are removed from the server's environment, so user
shells do not inherit them. The server gets `HC_QUIET_MS=50`, an
undocumented knob of the pinned release, so a key press right after typing
is not held for herdr-core's 3 s agent-delivery quiet period.

`terminal::kept::supervise` always runs for a configured herdr-core session
(it is not an `autostart_backends` entry): every 15 s it probes `hello`,
starts the server when nothing answers, and checks it. A server of another
protocol generation is an error and is left running. A server *older* than
the embedded version is upgraded in place with `herdr-core update --from
<embedded>`, herdr-core's planned restart: running programs stay in the
holder process that owns them, so users' terminals and shells survive a
gateway upgrade, and new terminals go to the new holder. The check runs on
every pass because an old holder resurrects an old core from its own path if
the new core dies. A *newer* server (the gateway was rolled back) is kept:
herdr-core state only moves forward. Old version directories are never
deleted, since old holders run from them. Failures are logged as errors (once
per reason, then at warn once a minute while it lasts), retried with
backoff from 2 s up to the 15 s pass interval, and turn the herdr-core
capabilities off. Gateway restart or shutdown never stops herdr-core or its
terminals: they run in herdr-core's own units (below), outside the gateway
unit's cgroup.

The backend maps terminals onto workspaces/tabs/panes through `muqun.*`
labels. It runs no gateway-driven agents (no agent list; discovery
`features.terminalsOnly: true`); a person can run any agent CLI by hand in
one. Input goes
through a `resumed` attach at the terminal's current size (an observer may
not type), so typing never resizes; an unwatched terminal sits at
herdr-core's headless size (200x120 unless configured), to which herdr-core
returns it whenever its last viewer detaches. Terminals are created with
`rm`, and closing one kills then removes it, so finished terminals do not
accumulate. Reads are the screen plus history as plain text: no ANSI, no
ranges (`range: None`).

### Kept terminals (Desktop/App API)

Capabilities, advertised only while kept terminals work (the build carries
herdr-core, a herdr-core session is configured, and its server is up):
`herdr_core_backend_v1`, `persistent_pty_v1`, `pty_terminals_v1` (list and
create) and `pty_terminals_v2` (`origin`, per-terminal kill/input/output).
`GET /api/meta` also carries `kept_terminals`, present on every gateway
that has it (its absence means a gateway too old to say):
`{"supported": bool, "available": bool, "reason": null|"not_configured"|"server_down"|"server_foreign"}`.
`supported`: this build carries herdr-core. `available`: the capabilities
above hold. `reason` when not available: `not_configured` (no herdr-core in
this build, or no herdr-core session), `server_foreign` (the socket answers
a herdr-core not running from the gateway's own copy, left running, see
"herdr-core processes and cgroups"), `server_down` (anything else: not
started or not yet checked, failed to start, failed upgrade, another
protocol generation, a socket directory that is not private).

Every route takes a paired device's credentials; a local desktop presents the
`local-client.json` token on loopback and acts as device `local-desktop`.
A device sees, reattaches, kills, types into, reads and counts only its own
kept terminals (label `muqun.owner`), at most 16 live at once; another
device's id answers exactly like an unknown one. The kept terminals of a
device whose pairing is revoked are ended within one supervisor pass (15 s);
`local-desktop`'s never are. Every local client (each Desktop window, its
task runner) shares `local-desktop` and its one cap of 16, so a creator sets
`origin` to tell its terminals apart.

`origin`: 1-32 of `a-z 0-9 _ . -`, starting with a letter or digit (e.g.
`desktop`, `task`), stored as label `muqun.origin`. Default `pty` for the
WebSocket, `api` for `POST`. `label`: trimmed, at most 128 characters, no
control characters; shown as the pane label. Terminal ids are local
herdr-core addresses: `t` then digits and lower-case letters (`t7`, `t1b`);
anything else is `terminal_not_found`.

`Terminal` object:
`{"terminal_id":"t7","session_id":"herdr-core","origin":"desktop","label":"build"|null,"cwd":"/home/u/src"|null,"title":"zsh"|null,"cols":200,"rows":120,"created_ms":1795940000000|null}`.

HTTP routes (JSON bodies; errors are the usual
`{"error":{"code","message"}}`):

| Method and path | Request | Success |
|---|---|---|
| `GET /api/pty/terminals[?origin=O]` | -- | `200 {"terminals":[Terminal]}`, this device's live kept terminals, only origin `O` when given |
| `POST /api/pty/terminals` | `{"cwd"?,"label"?,"origin"?,"input"?}` (unknown fields refused) | `201 Terminal` |
| `DELETE /api/pty/terminals/{id}` | -- | `204`; the program is ended and the finished terminal removed |
| `POST /api/pty/terminals/{id}/input` | `{"text"}` (unknown fields refused) | `204` |
| `GET /api/pty/terminals/{id}/output[?lines=N]` | -- | `200 {"terminal_id","text"}` |

- `POST`: `cwd` falls back to the home directory when absent, not a
  directory or not acceptable; `input` is typed into the new shell once it
  runs (`"make test\n"`; if typing fails the terminal is ended and the
  request fails). A new terminal has herdr-core's headless size until a
  viewer attaches.
- `input`: `text` is typed as is, as keystrokes (no bracketed paste, no
  added Enter: `"\r"` is Enter, `"\u0003"` ctrl+c), without resizing the
  terminal.
- `output`: the screen plus `N` lines of history above it (default 200, at
  most 5000), plain text without ANSI.
- Errors: `400 invalid_origin`, `400 invalid_label`, `404 terminal_not_found`
  (unknown, finished, another device's, or not an address),
  `404 herdr_core_not_configured`, `503 herdr_core_unavailable`,
  `429 too_many_terminals` (POST), `413 text_too_large` (`input`, `text`),
  `502 backend_error`, `401`/`426` as on every device route.

`GET /api/pty/ws` (WebSocket, protocol 1). The first client frame is
`{"t":"open","cwd"?,"cols"?,"rows"?,"px_w"?,"px_h"?,"persistent"?,"terminal_id"?,"history"?,"origin"?,"label"?}`:
- `persistent` absent or `false`, no `terminal_id`: the ephemeral PTY,
  unchanged (`opened` is `{"t":"opened","cwd"}`; closing ends the shell).
  `origin`/`label` are ignored.
- `persistent: true`: a new kept terminal at `cols`x`rows` with `origin`
  (default `pty`) and `label`; `opened` is
  `{"t":"opened","cwd","terminal_id":"t7","persistent":true}`.
- `terminal_id`: reattach to one of this device's kept terminals, first
  repainting `history` scrollback lines (default 2000 on reattach and 0 for a
  new terminal, capped at 10000).
- A refusal is `{"t":"error","code","message"}` then a close, never another
  shell: `persistent_unavailable` (no herdr-core session, or its server is
  down), `terminal_not_found`, `too_many_terminals`, `invalid_origin`,
  `invalid_label`, `pty_spawn_failed`, `device_revoked`.

Client frames after `open`: `input` / `automatic_input` `{"data":base64}`,
`resize {"cols","rows","px_w"?,"px_h"?}` (pixel sizes reach herdr-core as a
display fact), `focus {"focused"}`, `ping`, `close {"kill"?}`. `kill: true`
ends the kept terminal and removes it; otherwise it is detached and keeps
running. Server frames: `output {"data"}`, `exit {"code"}` or `{"signal"}`
(also when the terminal ends during the attach), `pong`, and `error` with
`herdr_core_disconnected` when herdr-core drops the stream (the terminal may
still run and can be reattached).

The pane routes (`/api/sessions/{session_id}/panes/{id}/...` with the
listing's `session_id` and `id` = `terminal_id`) also reach herdr-core
terminals, kept or not, but are not owner-checked, as on every backend.
Older Apps never send `persistent` and keep getting ephemeral PTYs. To older
Apps a herdr-core session looks like any other: its backend `kind` (session
metadata, discovery, `activeBackend`, SSE `data.backend`) is the new string
`herdr-core`; pane `agent` is always null and `foreground_command` is the
real program (`bash`), so nothing names `herdr-core` as an agent.

### herdr-core processes and cgroups

Measured on Linux with systemd (0.1.22, isolated socket and state): herdr-core
places its own processes in transient user units, never in the caller's
cgroup, whether started from inside the gateway's service (`INVOCATION_ID`
set) or from a plain shell, and also after `update --from`:

| Process | Unit (`/proc/<pid>/cgroup` under `app.slice/`) |
|---|---|
| core (`herdr-core serve`) | `hc-serve-<hash>.service` |
| holder (`herdr-core hold`) | `hc-hold-<hash>.service` |
| a terminal's shell | the same `hc-hold-<hash>.service` as its holder |
| core after `update --from` | a new `hc-serve-<hash>.service` |

So gateway restarts and its `KillMode` do not reach terminals, and the
gateway wraps none of them. When it adopts a server it logs a warning if that
server is nevertheless in the gateway's own cgroup
(`scope::warn_if_in_own_cgroup`).

`update --from` restarts the core with the *invoking* process's environment
(`HOME`, `XDG_STATE_HOME`, and what herdr-core's login-shell capture adds),
and the state directory follows `XDG_STATE_HOME`: a core restarted from a
different environment opens a different state and loses sight of the running
terminals (they keep running in their holder). That is why the gateway
adopts only a server running from its own copy (`server::ensure_own`: the
server's `/proc/<pid>/exe`, or `proc_pidpath` on macOS, must be under
`<state>/herdr-core/`), which it always started and upgrades with its own
environment. Any other server on the socket -- e.g. a `PATH`-installed
`herdr-core` started with another `XDG_STATE_HOME` -- is refused with an
error naming it and left running; it has to be stopped once, the way it was
started (`HC_SESSION=muqun HC_SOCKET=<socket> XDG_STATE_HOME=<its state>
herdr-core server stop`, which ends the programs in its terminals), after
which the supervisor starts the gateway's own.

### Process lifetimes and the user service

Processes are classed by who owns their lifetime.

| Class | Examples | Linux user service | macOS LaunchAgent, Linux without systemd |
|---|---|---|---|
| Gateway-owned helpers | ACP adapters and their agent CLIs, Pi, private Codex app-server (each its own process group); MCP stdio servers, probes | in the unit's cgroup: stopped by the gateway's shutdown, the rest SIGKILLed when it exits; a crash kills the cgroup | the gateway's shutdown kills each helper group; after a crash the next gateway kills the recorded groups (`helpers`) |
| Agent-started background programs | a dev server or daemon an agent's shell tool left running | in the cgroup: **gone** after a restart | in the agent's helper group: gone with it, unless the program left the group itself (`setsid`, `nohup ... &` in its own group) |
| Terminals | herdr-core core, holders, shells, `exec.run` commands | herdr-core's `hc-serve-*` / `hc-hold-*` units: keep running | herdr-core's own process group/session: keep running |
| Shared agent servers | DeepSeek Harness (`dsh web`), the OpenCode service, the Codex shared daemon | `muqun-agent-<name>-<hash of state dir>.scope`: keep running, adopted by the next gateway | own session (dsh `setsid`; OpenCode and Codex detach themselves): keep running, adopted |
| Restart/update child | `POST /api/system/restart`, `/update` | `muqun-gateway-<action>-<pid>-<ms>-<n>.scope` | own session (`setsid`) |

Long-lived work belongs in `exec.run`, not in an agent's background shell.

**Linux unit.** `KillMode=mixed`, `TimeoutStopSec=30`: systemd sends SIGTERM to
the gateway alone; its shutdown (`serve_until_shutdown`) stops admission and
kills every ACP/Pi/private-Codex process group it owns (in-flight turns end
there, as on any restart; the store is SQLite with per-transaction commits)
and exits; systemd then SIGKILLs whatever is still in the cgroup at once. A
shutdown that takes longer than 30 s is SIGKILLed too. Lifecycle commands
accept any systemd `KillMode` (`mixed` from this version, `process`/`none` from
earlier installs, `control-group`, which keeps everything that must survive
just as safe) and refuse a value systemd does not define.

`platform::scope::detached_unit` does the placement with `systemd-run --user
--scope --collect --unit=<name>` when the gateway runs as a systemd service
(`INVOCATION_ID`) and `systemd-run` is on `PATH`, and runs the command directly
in a new session otherwise. A scope, not a transient service: `systemd-run`
execs the command in place, so the gateway keeps the same pid (dsh's exit
watch revokes its MCP token), exit status, environment (MCP credentials stay
off command lines), working directory and log descriptors. A launcher whose
stable scope is still active runs under a suffixed name; dsh is not started a
second time while its scope is active (the gateway waits and logs how to stop
it). The OpenCode and Codex launchers are wrapped only under systemd and are
otherwise unchanged.

**Upgrade.** `service install` writes the `mixed` unit, reloads, validates and
restarts. The first self-update *to* this version is applied by the previous
binary's updater, so the new gateway updates its own unit
(`service::spawn_unit_upgrade`) once it is the unit's `MainPID`: while a
lifecycle command holds the `lifecycle` lock it retries every 15 s for
10 min; it rewrites `KillMode=process`/`none` in place (adding
`TimeoutStopSec=30`) only when the unit validates as this installation, has
no drop-ins, is writable and contains only directives a gateway writes, and
otherwise logs why it left the unit alone. After writing it reloads and
validates again and requires an effective `mixed`; if that fails it restores
the previous file and reloads. The policy applies from the next stop. Debug
builds can point this at a scratch unit with
`MUQUN_GATEWAY_DEBUG_SERVICE_UNIT=<unit file>`; release builds ignore it.

**Rollback.** An older binary's validators accept only `process`/`none`: with
the `mixed` unit, its `restart`, `stop`, `update`, `service` and the App's
restart/update refuse (the gateway itself runs). Restore the binary *and* the
unit file (`KillMode=process`, no `TimeoutStopSec`), `systemctl --user
daemon-reload`, restart. The database needs no restore.

**macOS.** The LaunchAgent is unchanged (`AbandonProcessGroup` true,
`ExitTimeOut` launchd's default): launchd signals only the gateway, so
terminals, the shared agent servers and the restart/update child, each in its
own group or session, survive any restart. Helper groups are recorded in
`<state>/helper-groups` with their leader's start time while they run; the
gateway's shutdown kills them, and after a crash the next gateway kills what
is left before it starts anything, never a group whose id was recycled. The
same applies to Linux without systemd.

## Verification

Run `cargo fmt --check`, `cargo test --offline`, `cargo clippy --offline --all-targets
-- -D warnings`, and `cargo build --release --offline`. CI
(`.github/workflows/ci.yml`) runs the same formatting, clippy, test and audit
checks on every push and pull request; the audit job is what keeps a RustSec
advisory from landing unnoticed. herdr-core tests run the embedded executable
on a scratch socket and state directory (`herdr_core::test_core::TestCore`,
stopped on drop) and are skipped in a build without it; `exec.run` is covered
there end to end. Tests never resolve the user's runtime socket
(`server::default_socket` ignores `XDG_RUNTIME_DIR` under `cfg(test)`), and
gateway subprocess fixtures name a herdr-core socket under a plain file so no
server is started for them. Startup/delivery changes additionally require real
paired App checks on an explicitly isolated QA gateway, following the
trust/approval and proxy rules in `AGENTS.md`.

Important quirks:

- The current Muqun data layer is multi-session capable, but its ordinary UI
  automatically selects the first session and does not yet expose a picker.
- The historical plugin ID (`herdr.gateway`) still identifies migration paths;
  legacy `herdr` response metadata remains unchanged for older Apps.

### Encrypted transport revision 2 and durable request admission

`transport_versions: [1, 2]` in authenticated health/discovery answers advertises
revision 2. The transport header remains `1` (an encryption marker); paired keys
and the HKDF key family do not change. Revision 2 authenticates
`muqun-transport-v2\n<timestamp_ms>\n<existing AAD>`. Existing AAD is method plus
path/query, with the initiating request nonce appended for replies. Responses
use the authenticated request revision. SSE/WebSocket record keys and counters
remain unchanged; their opening request uses the negotiated envelope.

A sealed request body cannot be authenticated before it is read: the token is
inside the envelope, and the clear headers carry only a device id anyone on
the path can copy. The pre-authentication read of a large sealed body is
therefore *bounded* rather than prevented (`server::preauth_sealed_permit`,
`GatedBody`): its own small budgets per route (uploads; prompt/command/task),
a per-address count (IPv4 per address, IPv6 per /64), one read per clear
device id, a minimum throughput and a deadline, with the request moving to the
main pool and the device's slot only once the envelope has opened and the
device is verified. This is the accepted residual: authenticating earlier
needs a header MAC in a future envelope revision (v3), which is deferred.

An envelope that authenticates but whose timestamp is outside the five-minute
window is refused as `403 clock_skew` with `error.server_time_ms`, on the
request path, at replay admission and on a QR pairing claim; an envelope that
does not open stays `invalid_envelope`, so the distinction reaches only the
key's holder (`transport::open_checked` authenticates before it judges
freshness).

Clients verify an authenticated, nonce-bound v2 read before durably pinning v2
and sending an application operation. A plain `transport_version_required`
refusal may suggest a v2 read but cannot establish a trusted pin. Lost replies
can be recovered with read-only negotiation; never retry an ambiguous mutation
or downgrade a pin. `fleet::Peer.transport_min_version` persists outbound choice.

`connectivity::replay_store` stores canonical nonce bytes and the minimum inbound
revision per credential in SQLite, atomically before dispatch. A successfully
admitted v2 request pins its credential across restart. Admission rechecks
freshness on the SQLite worker inside the transaction, not only at decryption;
invalid metadata changes neither the nonce ledger nor the version pin. Global
v2 pruning advances a durable monotonic cutoff: v2 timestamps below it remain
invalid after clock rollback or restart. Accepted legacy v1 identities remain
until upgrade; unauthenticated timestamps are never grounds for eviction.
Admission refuses at 262,144 outstanding identities per credential instead of
evicting protection. A full legacy ledger returns `transport_version_required`
so a read-only v2 negotiation can release old history without re-pairing.

Legacy v1 still works during migration, including pairing bootstrap. Durable
identities prevent replay of requests this Gateway has accepted, but cannot
authenticate an unseen v1 request's freshness or recover pre-upgrade history.
Do not describe legacy v1 as equivalent to v2. Update App and Gateway peers and
verify v2 before claiming remediation for that connection. Back up the store
before updating: the fleet migration and appended `transport` migration #2
mean an older binary alone is not a valid rollback of the migrated database;
store migration checks reject schemas newer than that binary supports. Recovery
requires a database backup compatible with the exact binary version, not deleting
the database. Replay history cleared by pre-fix builds cannot be reconstructed;
this change does not retroactively repair that loss.

Outbound MCP forwarding resolves context separately from best-effort local task
filing. Missing, ambiguous, failed, timed-out or truncated evidence and broken
ancestry return `lineage_unresolved` before remote work. Peer ancestry returns
`delegation_loop`. Local operations retain their behavior. Shared provider
credentials and same-user shell access are not a session sandbox; this is a
conservative workflow boundary rather than hostile OS isolation.
