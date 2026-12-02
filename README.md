# Muqun Gateway

The program that lets [Muqun](https://muqun.dev) reach a terminal on your
own computer. It runs on your machine, carries its own terminal server
(herdr-core) and drives your coding agents, and answers your phone directly — there is no account and no server of ours in between.

**Get the app: [muqun.dev](https://muqun.dev)**

macOS and Linux. Windows is not supported yet.

## Architecture

Two planes are implemented in this binary:

- **Terminal control plane** — sessions, workspaces, tabs, panes, output,
  scrollback and SSE, behind the `TerminalBackend` port; the built-in
  herdr-core implements it.
- **Agents plane** — agent sessions, models, prompts, tasks,
  permissions, approvals and event history, behind the `AgentPort`
  port; the OpenCode, DeepSeek, T3 Code, Codex, FX, Qoder CLI, Claude Code, Pi,
  Antigravity and Cursor adapters
  implement it.

`/api/discovery` also reports an **SSH plane**, but that one is the app's own
transport, not a gateway subsystem: the phone can open an SSH connection to a
host and tunnel the gateway's loopback port, so the same HTTP API answers on
the far side. The gateway implements no SSH client or server itself.

```text
 Muqun app (phone)
        │
        ├── SSH host / tunnel (app-side: the phone is the SSH client; the
        │   gateway answers the same HTTP API on its loopback port)
        │
        │   HTTPS + SSE — device token, optional AES-GCM transport envelope
        ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ muqun-gateway — one binary, one user                                     │
│                                                                          │
│  src/main.rs · src/cli/ — composition root and commands                  │
│  src/platform/server.rs — startup + middleware: locale · security        │
│    headers · known hosts · encrypted transport · compression · routing   │
│                                                                          │
│  the two planes this binary implements                                   │
│                                                                          │
│   ┌────────────────────────────┐  ┌────────────────────────────────┐     │
│   │ Terminal plane             │  │ Agents plane                   │     │
│   │ sessions · workspaces ·    │  │ agent sessions · models ·      │     │
│   │ tabs · panes · output ·    │  │ prompts · tasks · permissions ·│     │
│   │ SSE · scrollback           │  │ approvals · event history      │     │
│   │ port: TerminalBackend      │  │ port: AgentPort                │     │
│   └─────────────┬──────────────┘  └───────────────┬────────────────┘     │
│                 │                                 │                      │
│        herdr-core adapter             OpenCode · DeepSeek · T3 · Codex   │
│                       FX · Qoder CLI · Claude Code · Pi adapters         │
│                                                                          │
│  routes: platform (health, discovery, openapi) · connectivity (pairing,  │
│    push registration) · terminal · agents                                │
│  shared: config · store (identity, devices, secrets) · http (envelope,   │
│    auth, validation) · metadata · uploads · assets · i18n (one catalog   │
│    per language) · git · parts · discovery · openapi · manage ·          │
│    lifecycle · service · state_lock                                      │
└──────────────────────────────────────────────────────────────────────────┘
        │
        ▼
 herdr-core unix socket · OpenCode / DeepSeek HTTP · T3 WebSocket
 Codex private app-server stdio · FX/Qoder/Claude Code ACP · Pi RPC
```

A request travels: the phone authenticates with its device token (and, when
paired with transport encryption, the body arrives sealed); `platform::server`
resolves the locale, checks the host, decrypts and routes; the route's plane
calls its port; the adapter talks to the terminal or agent; the answer
returns through the compatibility mapper in the versioned content envelope,
with SSE events sealed one by one.

## Install

One command. It checks the machine, installs the gateway, and on a first
install also configures it, starts it, and shows you the pairing QR:

```sh
curl -fsSL https://muqun.dev/gateway.sh | sh
```

It downloads a prebuilt, statically linked binary for your platform, so no Rust
toolchain is needed.

Nothing else needs to be installed: terminals run in the herdr-core built into
the gateway. tmux and Herdr are no longer used; see [Upgrading from tmux or
Herdr](#upgrading-from-tmux-or-herdr).
For an existing install, the script identifies and delegates to its protected
updater; it does not overwrite the binary or issue a second restart. An older
install without that updater is retained and refused with manual migration
guidance: back up config/state, verify a reviewed release, stop through the
existing service owner, and keep the old image for recovery. Do not delete the
installed binary to bypass the check.

Fresh installs resolve one stable `vX.Y.Z` tag, download its binary and matching
checksum over HTTPS into private staging, and display the verified SHA-256 before installation
(integrity, not publisher signing). Native ELF/Mach-O headers and architecture
are checked before staged execution; a time/output-bounded `--version` probe
must match the pinned tag before publication. Fresh installation requires `curl`
and `sha256sum` or `shasum`; macOS also requires preinstalled system Perl for
atomic no-clobber publication via direct `link()`, and fails closed if unavailable.
The script does not install dependencies automatically or perform a global install.
Numbered stages report `OK`, `FAILED`, or
readiness `UNCONFIRMED`, rather than claiming an unconfirmed Gateway is running.
Supported TTYs show curl's measured download progress; `NO_COLOR`, dumb terminals
and non-TTY output stay plain. Stage lines remain usable in narrow terminals,
including 32 columns.

The installer downloads the [agent command catalog](https://agent-commands.muqun.dev/)
once for terminal slash-command suggestions. It does not run a refresh service.
To refresh the local copy later, run:

```sh
muqun-gateway commands update
```

If the catalog site is unavailable during installation, command suggestions
remain empty until the command above succeeds. OpenCode's live command API
remains the source for native OpenCode sessions.

### Upgrading from tmux or Herdr

Earlier releases drove tmux or Herdr sessions. This release uses the built-in
herdr-core for every terminal. A config that names tmux, Herdr or Muqun
Desktop's terminal daemon loads as one built-in herdr-core session (keeping the
first session's id, so the App opens it as before); the gateway says once which
sessions it no longer manages and writes the config back without them. Running
tmux and Herdr sessions are not stopped, moved or adopted: they keep running
outside the gateway and can still be attached from a terminal. Agents in panes
(spawning an agent or delegating a task to one) were removed with them; agents
run as agent sessions, and any agent CLI can still be run by hand in a terminal.

## Pair your phone

Open the manager on your computer:

```sh
muqun-gateway manage
```

Open **Devices** (`3`), then press Enter (first device) or `p` (new device).
The pairing flow is three steps, shown on screen as
"1 Scan the QR in Muqun · 2 Type this code on the phone · 3 Done" (a narrow
terminal shows only the current step, as "Step 1 of 3: Scan the QR in
Muqun"): scan the QR, type the short code your computer displays into the
phone, and the screen reports "Paired as <name>" on its own. The state line under the QR
("Waiting for the phone…") updates without a key press, and a phone that
scans the QR opens the code step by itself. Esc, Enter, or `r` returns to the
device list; `p` pairs another device.

No camera on the phone? Type the gateway's address into the app instead, and
finish with the same short code.

Manual code pairing remains supported. Without the QR's pairing key, the
claim sends `code` and `request_id` without an application encryption envelope.
Encrypting the response with a key derived from those values does not prevent
a passive observer who captures both request and response on an unprotected
link from recovering the credentials. Use the QR key, a verified protected
tunnel, or HTTPS where available.

Every view starts with a one-line header: Gateway version, whether it is
running and where it listens, whether its terminals answer, the agents in use counted
by state (`Agents 6 ready · 1 needs setup`), and how many devices are paired.
The Agents view lists each agent's state, whether the App lists it (`auto` or
`hidden`) and its version, folds the not installed ones into one line, and
shows the selected agent's next step below. While Gateway runs, the links refresh
every few seconds; a stopped Gateway is not asked.

The manager has five views: 1 Overview, 2 Agents, 3 Terminals, 4 Devices,
5 Settings. `1`–`5`, Tab/Shift-Tab, or Left/Right switches views; Up/Down or `j`/`k`
selects a row, and **Enter is the only verb on a row**: it toggles a switch,
opens a chooser for a choice, or edits a text. On Overview Enter does nothing;
starting and stopping Gateway always take `s` and `t`. Esc always goes one
level back (pairing flow → device list, dialog → its view, view → Overview,
Overview → closed); `q` closes from any main view without stopping Gateway.
Confirmations default to **cancel**.

The footer is one line of the same shape on every view,
`↑↓ select · Enter change · Tab next view · q quit` (Overview, which has no
rows, shows `Tab next view · q quit`), plus the view's own keys for actions
that are not a row:

| view | rows (Enter) | own keys |
| --- | --- | --- |
| Overview (`1`) | — | `s` start, `t` stop, `r` restart the gateway |
| Agents (`2`) | show/hide the agent in the App's new-session list (every device, no restart) | `e` turn the agent's adapter off/on (restart to apply); `a` list not installed agents too; `r` restart |
| Terminals (`3`) | the built-in herdr-core session (nothing to change) | — |
| Devices (`4`) | the device's kind, pairing and last-seen times (last seen is saved every few minutes, so it can lag); `x` there revokes it | `p` pair a device; `x` revoke the selected one |
| Settings (`5`) | change the selected setting (Detect address offers the address; Enter applies it) | `PgUp`/`PgDn` page; `r` restart the gateway |

Settings lists every setting as one row with its current value, a one-line
explanation of the feature it switches, and, in grey, where it lives
(`config.json › history.storage`), grouped as: *Gateway* (login autostart,
address, detect address, transport encryption, updates), *Storage* (history
checkpoints memory/SQLite, store encryption, read-only), *Agents started from
the phone* (skipping the agents' own approval prompts, trusting the task
folder, the environment passed to agents, values never shown), and
*Assistant access* (the MCP server, loopback only), and *Other computers*
(where linking with your other computers will appear). A change that applies
only after a restart says `restart needed` on its row, and the header shows
`Restart needed` until `r` restarts Gateway. Rows longer than the terminal end
in `…` rather than a clipped word. Empty lists explain the next step. Gateway
stop, backend removal, and device revocation explain their scope before you
confirm; none closes terminal tasks.

Runtime/connectivity/backend panels use the terminal's default background,
with bold/reversed active tabs and rows, restrained status accents, and a
bounded content width. Compact terminals use a simpler layout; CJK and combining
characters are clipped/wrapped by display cells. Color is never the only status cue.

On a small terminal the QR is replaced with address pairing instructions;
resize to show the complete QR. No clipped QR is presented as usable.

Backend and address changes take effect when the gateway restarts, and never
close your terminal sessions.

## Run it

```sh
muqun-gateway start     # start in the background, or through the installed user service
muqun-gateway status    # whether it is running, and where it listens
muqun-gateway stop      # stop it
muqun-gateway restart   # restart through the same owner
```

Without a user service, `start` keeps running after you close the terminal, but **not** after the
machine restarts. To have it come back on its own:

```sh
muqun-gateway service install     # start at login, and restart if it stops
muqun-gateway service status      # whether an init system is managing it
muqun-gateway service uninstall   # stop doing that; pairings are untouched
```

The installer offers this and will not do it unless you say yes.

It registers the gateway with **your own user account** — a LaunchAgent in
`~/Library/LaunchAgents` on macOS, a systemd user unit in
`~/.config/systemd/user` on Linux. There is no administrator password, nothing
is written outside your home directory, and nothing runs as root. That is not
caution for its own sake: the gateway runs *your* terminals and agents, as you.

On Linux it also runs `loginctl enable-linger`, without which the service is
torn down when you log out and the phone can only reach the machine while
somebody is signed in. If your host refuses it, the install still succeeds and
says so.

With a service installed, `start`, `stop`, and `restart` use systemd/launchd
instead of signalling its process behind the supervisor's back. `stop` leaves
autostart registered, but does not immediately respawn the gateway; it can start
again at the next login/boot. `service uninstall` removes that registration and
keeps a running gateway running as an ordinary background process. If it was
already stopped, it stays stopped.

On Linux, lifecycle actions reload and inspect the **effective** systemd unit,
including drop-ins. They require process-only shutdown (`KillMode=process` or
`none`) and matching executable, config, and state ownership. Inspection uses
`systemctl` and systemd's `busctl`; if inspection fails, or an environment file
or custom stop hook makes safety ambiguous, no stop/restart/removal is attempted.
Older units without explicit directory pins also have their inherited user-manager
environment checked. Repair an incompatible unit/drop-in before retrying.

Lifecycle commands serialize per state directory, wait for a local authenticated
management response on startup, and use the state lock's live owner rather than
trusting a stale PID file or killing anything found on a port. Failure is reported
without starting a competing replacement. Terminal servers and their tasks are
not stopped. Custom systemd gateway units are controlled only as the user, and
must exec the gateway as their MainPID and use `KillMode=process` (or `none`);
system-wide units require the operator's
own systemctl command.

## Manual stable updates

```sh
muqun-gateway update --check   # metadata only: no binary download or restart
muqun-gateway update           # explicitly download, verify and install a newer stable release
muqun-gateway --version        # side-effect-free installed binary version
```

Settings (`4`) in `manage` has the same update/check use case: Enter on
Updates checks, and asks for confirmation before downloading or downtime. Nothing
checks or installs updates in the background. The default channel is stable.
Use `--channel preview` to check or install a preview explicitly. Both channels
require a forward version change for installation.

The updater resolves its channel at `https://muqun.dev/api/releases/gateway/`
and pins the version before downloading. The release manifest lists all four
macOS/Linux binaries and their checksum files. Publication verifies the release
assets before advancing the channel. The updater checks the download size,
SHA-256, native platform headers and the binary's reported version before
stopping the service. The integrity checks depend on the official release
publisher and the HTTPS distribution endpoint.

Self-update supports the owned, writable, regular standalone executable at
`~/.local/bin/muqun-gateway`. For a custom installer directory, supply the same
`MUQUN_GATEWAY_INSTALL_DIR` used by `install.sh`; it must be inside your home,
without symlinks or shared-write permissions. Root/global installs, package
manager paths, source `target` builds, plugin executables and ambiguous paths
are refused; update those through their original installer/package manager.
The installed user service and any running gateway must use that same executable
and installation identity. No sudo or global install is attempted.

A running gateway stops/starts through its existing user supervisor (or its
ordinary background owner); a stopped one stays stopped. Terminal servers,
sessions, backend tasks, configuration and pairings are not removed or rewritten.
The binary is staged next to the destination, with one per-executable update lock
and a single held lifecycle lock, and replaced by a same-filesystem atomic rename.
An exact old-image backup is kept until readiness succeeds. A failed new startup
gets one rollback/recovery attempt, restoring the old binary and running state;
failed recovery is reported, never retried indefinitely.

The manager stays open on its original mapped image after success: reopen
`manage` to load the updated UI. Its lifecycle actions continue using the original
installation path, not Linux's renamed/deleted executable path. Do not interrupt
the replacement/restart phase. Abrupt termination or a failed recovery can leave
`.muqun-gateway.update-backup` beside the executable. A later update refuses that
backup rather than guessing: inspect the logs, stop the correct owner, restore
the backup or recover using your original installer, then start only if previously
running. Unique `.muqun-gateway.update-<UUID>` staging files can also survive a
hard kill; inspect/remove them only with no update in progress. The update lock
file is deliberately kept; never unlink a live lock. No state/config migration
is part of this update command.

### Retired Herdr plugin

Gateway is distributed only as the standalone binary/installer. The old
`herdr.gateway` plugin manifest and plugin build/fetch script are no longer
shipped, and Herdr is no longer a terminal backend; legacy App metadata and
pairing formats are unchanged.

For a prior plugin install, stop the legacy Gateway process and disable/remove
the Gateway plugin in Herdr, not Herdr itself. Then run:

```sh
muqun-gateway import-herdr-plugin
muqun-gateway start
```

The installer retains its guarded `import-herdr-plugin --if-present` migration.
Import preserves the server identity and paired-device records, merges compatible
configuration, and retains source files and backups. It refuses to import while
a gateway owns the target state or the old gateway is running. Do not re-pair or
delete plugin state to perform the migration.

Old `HERDR_PLUGIN_CONFIG_DIR` / `HERDR_PLUGIN_STATE_DIR` environments remain
supported until the import marker redirects ownership to standalone storage.
Explicit `MUQUN_GATEWAY_CONFIG_DIR` / `MUQUN_GATEWAY_STATE_DIR` overrides take
precedence, and newly installed units pin the resolved directories along with
HOME, PATH, and LC_CTYPE. Lifecycle commands refuse to control a same-label unit
that points to another installation.

### Agents at a glance

```sh
muqun-gateway agent                  # each agent's state and the next step (--json for the raw list, --all for not installed)
muqun-gateway agent hide pi          # keep an agent out of the App's new-session list (show: back to auto)
muqun-gateway agent setup t3         # store a T3 Code credential and enable T3
muqun-gateway agent setup deepseek   # enable DeepSeek; Gateway starts or joins the harness
muqun-gateway agent setup fx         # explain local FX ACP configuration (no process starts)
muqun-gateway agent setup qoder      # explain local Qoder CLI ACP configuration (no process starts)
muqun-gateway agent setup claude     # explain Claude Code native sessions (no process starts)
muqun-gateway agent setup antigravity # explain local Antigravity ACP configuration (no process starts)
muqun-gateway agent setup cursor     # explain local Cursor ACP configuration (no process starts)
```

`agent` asks the running gateway for its agent list and prints one row per
agent (`AGENT  STATE  VERSION  NEXT`, state one of ready, needs setup, not
running, not installed, needs update, off), with the agents that are not
installed folded into one line (`--all` lists them) and the ones hidden from the
App in another, and exits non-zero while
an enabled agent is not usable. When no gateway is running it probes the agents
from your shell instead and says so: that probe never attaches or signs in, so
Codex shows `unknown` until the gateway checks it.
A T3 bearer the server refuses (expired or
revoked) shows as needs setup (`unconfigured`). `setup t3` checks that a T3 server answers
(`--url`, else `t3.url`, else `http://127.0.0.1:3773`), mints a bearer with
`t3 auth session issue` when `t3` is on `PATH` (`--base-dir` is passed through) or
exchanges a `--token <code>` from `t3 pair` (`--token` wins over the local `t3`,
and `--base-dir` is ignored with it; a non-loopback `--url` always needs
`--token`), stores it in `t3-credential.json`,
and sets `t3.enabled`/`t3.url` in `config.json`. It prints how long the bearer
lasts: what T3 granted for a pairing code, or 30 days (unless T3 caps it) for
an issued one. The gateway cannot renew it; re-run `agent setup t3` when it
expires (`agent` then shows T3 as `unconfigured`). `setup deepseek` enables
DeepSeek. Gateway adopts a healthy harness, or starts one when
`deepseek.autostart` is on. That flag defaults to true, the same way
`opencode.autostart` does, but `deepseek.enabled` defaults to false, so a
config that omits the new key does not start a process until DeepSeek is
enabled. Set `autostart` to false to only adopt a harness you started.
The listen address is `deepseek.endpoint`, or `http://127.0.0.1:3080` when
it is absent and no environment override is set. Configured HTTP(S) URLs use
their normal scheme default port (80/443) when no port is written, and retain
reverse-proxy path prefixes. Scheme-less host:port addresses use HTTP;
query/fragment are removed from the base and userinfo is refused. Setup probes
`--endpoint`, else `deepseek.endpoint`, else `DEEPSEEK_HARNESS_URL`/`DSH_URL`,
else ports 3080 and 19387 (with
`deepseek.token`/`secret`, else the `DEEPSEEK_HARNESS_*` / `DSH_*` token and
secret from the environment) and joins a healthy one. Port 19387 is not a
port the gateway opens; it is only adopted when something is already
listening there. The command prints the manual start line for the runner
that exists (`dsh`, otherwise `bunx` without `--bun`, otherwise
`npx --yes`), still `web --no-open`, with `--host` and `--port` from that
endpoint. If none of those runners is on PATH it says so and exits normally.
A failed explicit environment override never falls back to a different target
or starts a harness. Setup leaves configuration unchanged on such a failure;
after a successful environment-only setup it saves that endpoint with
`autostart: false`, preserving attach-only behavior.
A missing runner does not stop the gateway. The harness is started in its
own session and is not stopped when the gateway stops. An explicit endpoint
still takes the token and secret from the environment when config.json has
none. Both offer to restart the gateway's user service when the change needs
one (`--yes` skips the question). `agent setup opencode` only shows the
OpenCode binary the gateway would use: OpenCode needs no setup.

### Agents started from the phone

Nobody sits at the terminal of an agent the gateway starts for the phone or an
MCP caller in a terminal pane, so by default terminal Codex starts with
`--dangerously-bypass-approvals-and-sandbox` and Claude Code with
`--dangerously-skip-permissions`, and the task directory is marked trusted
for both (only directories inside your home). That agent then runs commands
without asking. To keep the prompts, set the launch arguments per kind in
`config.json` (an empty list means none) and turn folder trust off:

```json
{ "agent_launch_args": { "codex": [], "claude": [] }, "agent_trust_folders": false }
```

The gateway logs the launch arguments in effect at startup, and `manage` shows
and switches them under Settings › Agents started from the phone. Details: [Agent API](docs/agent-api.md#terminal-agents-launched-for-remote-dispatch).

Delegated agents run as your OS user. Selecting a task folder is not a sandbox;
`agent_launch_args` and `agent_trust_folders` are owner controls, not isolation
from other processes or shell commands running as that same user.

### The Codex service agent

Codex support is **on by default**. At boot Gateway starts the one shared
daemon with `codex app-server daemon start` when its socket is absent, or
attaches if Codex already started it. A terminal Codex opened later joins that
same socket and the same threads. Gateway does not start a second private
server, and it never stops or restarts the daemon. It never installs Codex or
logs you in automatically. A missing installation or authentication does not
block other agents. Codex **0.162.1 or newer** is accepted. The protocol was checked against 0.162.1.

To turn it off in `config.json`:

```json
{ "codex": { "enabled": false } }
```

`agent_runtime.enabled: false` turns off all service agents, not terminal agents.
`muqun-gateway agent setup codex` only explains setup; it does not start Codex or
change authentication. Terminal Codex launch routes and their permission flags
are unchanged and separate from this private service agent. Model selection is
an ephemeral next-turn choice, not a durable pre-turn upstream change. See the
[Agent API](docs/agent-api.md) and [Codex protocol reference](docs/codex-protocol.md)
for capabilities and limits. Real Codex and paired App/macOS acceptance remain
deferred; protocol fixtures are not live certification.

### The FX service agent

FX is discovered by default when `fx` is on the Gateway's PATH. Install and
configure FX authentication on this host yourself. Set `fx.binary` to an absolute
executable path when needed, or `fx.enabled: false` to disable it. The master
`agent_runtime.enabled` switch also applies. No package is installed or upgraded.

Discovery performs a bounded `fx --version` probe, reads a cached native model
catalog when the adapter is attached, and reports `reachable`; it
does not establish model authentication or promise ACP support from a version
number. Opening a session checks the actual ACP initialization response and
starts a private `fx acp` child for that session. Gateway never auto-accepts
permission requests and never automatically retries an ambiguous prompt.

An FX TUI opened separately is not a shared live ACP session. The adapter does
not adopt it, steal its lock or promise its terminal history. Native saved
sessions can be listed and explicitly resumed with ACP load; a live external
TUI may hold an exclusive lock, which Gateway respects. The Gateway mirror
retains the timeline observed during this Gateway run. Model/effort controls
use actual native catalog options; mode
switching remains disabled. Unsupported controls are explicitly false in
discovery. See [FX protocol](docs/fx-protocol.md).

### The Qoder CLI service agent

Qoder CLI is discovered by default through `qodercli` on PATH. Its Gateway
provider id is `qoder`. Set `qoder.binary` to an absolute CLI executable for a
differently named installation, or `qoder.enabled: false` to disable the adapter.
Gateway deliberately does not guess that an executable named `qoder` is the CLI:
it can also be an IDE launcher. The `agent_runtime.enabled` master switch applies.

Configure Qoder CLI authentication on this host yourself. Gateway reuses the
CLI's own credentials and starts one private `--acp` child per selected session.
Discovery only probes `--version`; it does not log in, start ACP or send a model
request. Permission requests require the owner's explicit answer. A lost prompt
is never automatically resubmitted.

A separate Qoder terminal or IDE is not a shared live ACP connection. Session
metadata reads do not load or take ownership of its conversation. Unsupported
App controls remain explicitly gated: native model choices and observed effort
options can be selected temporarily within a session; permission-mode switching
remains unavailable. See [Qoder protocol](docs/qoder-protocol.md).

### The Claude Code service agent

Claude Code is also a native agent (provider id `claude`), next to its terminal
panes. Claude Code does not speak ACP itself; Gateway starts its official ACP
adapter, `claude-agent-acp` from PATH or else
`npx -y @agentclientprotocol/claude-agent-acp`, which runs your own `claude`
and reuses its login. It is on by default when `claude` and Node.js 22 or newer
are on PATH; `muqun-gateway agent` names whichever is missing. Sign in to
Claude Code yourself. `claude.binary` (an absolute adapter path),
`claude.acp_package` (to pin the npx package) and `claude.idle_timeout_secs`
are optional; `claude.enabled: false` disables it.

Startup only probes versions. The adapter starts on the first session open,
create or prompt and is released when verified idle. Session lists come from
Claude Code's transcripts (`~/.claude/projects`, or `CLAUDE_CONFIG_DIR`)
without starting anything; opening one replays its history over ACP. A
conversation still open in a terminal is shown with the terminal's status and
its transcript, and prompts from the App are typed into that terminal; no
second Claude Code is started. Model and
effort use the adapter's native options; the muqun MCP server is passed per
session and `~/.claude` is never edited. A goal delegated to `claude` without
an explicit delivery still starts in a pane. See
[Claude Code ACP](docs/claude-acp-protocol.md).

### The Antigravity service agent

Google Antigravity is discovered by default through `agy` on PATH; its provider
id is `antigravity`. Install Antigravity's CLI and sign in with your Google
account by running `agy` once in a terminal on this host. Gateway starts one
private `agy acp` child per opened session, reuses that login, and passes its
muqun tools to each session directly; it never edits Antigravity's settings.
Listing sessions reads Antigravity's own conversation index and starts nothing.
When `agy` is not signed in, opening a session says so instead of waiting.
Set `antigravity.binary` to an absolute executable or `antigravity.enabled:
false` to disable it. See [Antigravity protocol](docs/antigravity-protocol.md).

### The Cursor service agent

The Cursor CLI is discovered by default through `agent` on PATH; its provider
id is `cursor`. Sign in once with `agent login` in a terminal on this host.
Gateway starts one private `agent acp` child per opened session, checks the
login with `agent status` first (it never starts a browser sign-in), and passes
its muqun tools to each session directly; it never edits Cursor's settings.
Listing sessions reads Cursor's ACP session folder and starts nothing. Chats
started in Cursor's terminal UI are a separate store that ACP cannot open, so
they are not listed. Set `cursor.binary` to an absolute executable or
`cursor.enabled: false` to disable it. See [Cursor protocol](docs/cursor-protocol.md).

### The OpenCode agent

The gateway's agent features require OpenCode 2 with `GET /api/info`. While the
gateway runs, it adopts a registered service or runs `opencode service start`.
OpenCode starts the background server and loads
the environment saved by `opencode service set env`; the gateway does not copy
credentials or manage a second service.

**It runs `opencode` as your `PATH` resolves it**, or the file you name:

```json
{ "opencode": { "autostart": true, "binary": "/absolute/path/to/opencode" } }
```

in `config.json`. Set `autostart` to `false` to have it only ever adopt a
service you start yourself. The gateway does not go looking in an install
directory of its own — where OpenCode lives differs per OS and per install, and
guessing would run a different binary than your shell does.

That is worth knowing because **the two ways of running the gateway do not
share a `PATH`**. `muqun-gateway start` inherits the shell you typed it in,
version managers and all; `service install` runs under your init system with
its own environment. The same machine can resolve `opencode` to two different
files depending on which you used. So the gateway logs the file it resolved,
and its version, every time it starts or adopts one:

```
INFO no OpenCode service found, starting one binary=/home/you/.opencode/bin/opencode version="opencode v2.0.14"
INFO adopted the running OpenCode service url=http://127.0.0.1:49374 version="2.0.14" binary=/home/you/.opencode/bin/opencode
```

The binary probe refuses a known major other than 2; adoption requires a known
2.x live version. Refusal messages are generic and do not echo the untrusted
version. Check your installation and the available startup diagnostics; set
`opencode.binary` to the intended binary's absolute path in `config.json` if
needed. OpenCode 1 is a different API, and future major versions are not
accepted. `GET /api/agent-status` reports the service version and whether the
agent was `adopted` or `spawned` when available.

Adoption requires authenticated live `/api/info` with a valid PID and 2.x
version; a registration's PID and version must match that reply. Credentials
are redacted from debug output. An explicit `OPENCODE_URL` (or legacy
`HERDR_GATEWAY_OPENCODE_URL`) is attach-only: failed authentication, identity
or version checks never start a fallback local service.

The upstream contract baseline is OpenCode **2.0.27** (released October 12,
2026), checked against published source and mocked protocol replies, not live
platform certification. Gateway absorbs the protocol mapping without requiring
an existing App update. Session lists remain arrays; optional pagination needs
`agent_session_pages_v1` and the selected agent's `sessionPagination` flag
(OpenCode and Codex). The current App still requests fifty sessions and does not
automatically fetch further pages. See the [Agent API](docs/agent-api.md#get-apiagent-sessionspage).

### DeepSeek Harness compatibility

The Gateway adapter tracks the **rc.2** contract: history uses one
authoritative projection cut, file references use a live session scope, and
model selection/probing validate the upstream success payload. These mappings
require no existing App change or replacement of your upstream package. Existing
HTTP and HTTP-backed reverse-proxy paths remain supported. The **0.2.1-alpha.2**
native HTTPS Origin/Cookie flow and optional asynchronous questions with late
answers are currently unsupported; this does not mean all HTTPS reverse proxies
are unsupported, or that ordinary blocking forms are unsupported.

### T3 Code

The gateway can also drive a [T3 Code](https://t3.codes) server (`t3 serve`),
which runs Claude Code, Codex and other agents behind one API. It is off
until you turn it on in `config.json`, and the gateway only ever tries the URL
you give it (T3's default `http://127.0.0.1:3773` if you give none):

```json
{ "t3": { "enabled": true, "url": "http://127.0.0.1:3773", "pairing_token": "…" } }
```

`muqun-gateway agent setup t3` does all of this for you. By hand: get the
pairing token by running `t3 pair` on the T3 host; it prints a pairing
link ending in `#token=…` and the token itself. The gateway exchanges the token
once for a long-lived credential, keeps that in `t3-credential.json` in its
state directory (readable by you only), and never needs the token again.
`t3.runtime_mode` sets what new threads may do without asking
(`full-access` by default, or `approval-required`, `auto-accept-edits`,
`auto`). The full reference is in `docs/agent-api.md` under "Configuring T3
Code". Protocol 1 or 2 is selected automatically from the server descriptor;
an omitted protocol means 1, and unknown values are unsupported. Revert is
available only after protocol 1 is known; it is false for V2 or an unknown
protocol. See [T3 protocol reference](docs/t3-protocol.md) for the pinned V2
nightly-source baseline and validation limits.

If the configured listen IP changes or is unavailable, startup reports the
address and asks you to update `listen` in the gateway's `config.json`, then
restart. It never switches addresses automatically. If the pairing URL contains
the old IP too, update that URL through `muqun-gateway manage`.

### Terminals

The built-in herdr-core starts with the gateway and keeps its terminals running
across gateway restarts and upgrades. Reinstall the service after upgrading to
apply the child-process lifetime rules. On macOS this is login startup; on Linux
boot startup requires the user service and lingering.

### Lazygit

Install `lazygit` on the Gateway host to offer it in a compatible App's Terminal
Git workspace. The Gateway advertises `pane_lazygit` and
checks the installed executable and the source pane's Git checkout before the
App shows an entry. No App-provided shell command or arbitrary working directory is used.

`pane_lazygit_worktree` adds an optional `worktree` query parameter to the
availability and launch routes. The App must select an exact canonical path
from `git/worktrees`; the Gateway verifies it against the source repository's
current linked-checkout inventory for every request. A removed or unrelated
checkout is refused before creating a terminal. Omit the selector to retain
the original source-checkout behavior on older Apps and Gateways.

Launching creates a dedicated tab in the same workspace and starts lazygit in
the selected checkout, leaving the source terminal's desktop focus unchanged. The App
selects the new pane and exposes its virtual keyboard. Lazygit has its own key
profile and full-screen output handling; it receives no Vim-specific commands.
If startup cannot be confirmed, open the already-created terminal to inspect it
instead of retrying automatically. Gateways without this capability retain their
existing terminal and Changes behavior.

### Recording pane reads

Set `MUQUN_SCROLLBACK_TRACE_DIR` to a directory and the gateway appends every
pane read it serves or samples -- buffered or passed through -- to
`<dir>/<session>_<pane>.jsonl`, one JSON line per read: time, source, format,
whether the gateway was keeping its own history for the pane, whether the pane
owns its screen, and the rows. It is off by default and is for replaying a real
pane through the scrollback model in a test; it writes terminal contents to
disk, so switch it on for a session (a systemd drop-in with
`Environment=MUQUN_SCROLLBACK_TRACE_DIR=…`) and off again.

## Reaching it from outside your network

Put both devices on [Tailscale](https://tailscale.com) and point the gateway at
your tailnet address. That keeps the gateway off the public internet and needs
no port forwarding. Use Tailscale Serve, not Funnel.

HTTP calls remain supported, including inside a verified SSH or Tailscale
tunnel. That protected path differs from plain HTTP on an unprotected LAN or
WAN link; a hostname or address range alone does not prove the path is protected.

## Update

### Preview channel

Stable remains the default for installation, `muqun-gateway update`, and the
management UI. Preview is selected explicitly on each invocation:

```sh
curl -fsSL https://muqun.dev/gateway.sh | sh -s -- --channel preview
muqun-gateway update --channel preview --check
muqun-gateway update --channel preview
```

The preview command reads the Gateway preview channel and downloads from its
versioned release directory. Publication advances this channel only after the
complete platform matrix and checksums are available. If the preview channel
is empty or unavailable, installation stops. Desktop previews have a separate
channel under `/api/releases/desktop/preview`.

An existing channel-capable installation uses its protected updater. If its
protected updater predates channels, the installer verifies the selected preview
image, then asks that image's protected bootstrap command to perform the transition.
The helper validates the fixed standalone destination and official release again,
preserving update/lifecycle locks, service ownership and rollback. The shell never
overwrites the image, reruns setup, or restarts the service itself. This needs a
preview containing bootstrap support; `v0.14.1-preview.1` does not have it. No new
stable release is required. Truly legacy installations without the protected
updater still require manual migration. Preview uses the existing
binary, service, config, and pairings. It does not create a second instance, and
running test code on a working installation can affect that installation.

Return to stable with `muqun-gateway update --channel stable`. A stable release
equal to the preview base is newer (`0.15.0` follows `0.15.0-preview.10`). If the
latest stable is older, no download or restart occurs: downgrades remain refused.
A binary backup does not reverse database migrations. Recovery to older code
requires compatible database, encryption-key and config backups; never delete
state or rotate credentials to force a rollback.

Preview publication is a separate, manually dispatched GitHub workflow. It runs
checks, builds all four platforms, validates eight assets, and only then publishes
a prerelease that cannot become GitHub's latest stable release. Version stamping
uses the source version's next patch plus `preview.<CI run number>`; the source
tag preserves the reviewed commit, while CI stamps the package and lockfile for
the binaries. Reproduce the version with `scripts/prepare-preview.py` in a scratch
checkout and the same `GITHUB_RUN_NUMBER`. Human-written `release-notes/unreleased.md`
is included with the source SHA and exact build version. Reruns never overwrite
existing tags or releases. Publication requires an explicit release request;
ordinary pushes do not publish previews.

For bootstrap rollout, first publish an explicitly authorized preview containing
the helper from the reviewed branch and verify its complete binary/checksum matrix.
Then merge this installer into main: the hosted `gateway.sh` redirects to main's
`install.sh`, so no separate website deployment is needed. If main is merged first,
the new installer safely refuses an older preview until the helper release is
available. Publishing only the script cannot add the bootstrap command to an older
preview. If a newer preview appears between the
shell download and the helper's check, bootstrap refuses without replacement;
rerun the installer to select the new image.

### Stable updates

Re-run the install command to use the installed protected updater, or use
`muqun-gateway update` directly. See [Manual stable updates](#manual-stable-updates)
for supported installs and recovery limits. Back up the shared database and its
encryption key together before a schema upgrade; binary rollback alone cannot
undo a database migration.

### Push registration after upgrading

`push_token_owner_binding_v1` means notifications are sent only to registrations
owned by a currently paired App device. Legacy registrations without an owner
are retained but suppressed until an authenticated registration replaces them.
An older App may cache registration for seven days, so reopening it alone need
not restore notifications. On each paired App, turn notifications **OFF**, let
unregistration finish, then **ON** in App settings to clear the cache and register
again (notification permission and a working Gateway connection are required).
Recovery is not automatic or a seamless upgrade guarantee.

Future App integration must negotiate this capability and remember a stable
registration revision after a successful authenticated re-registration, not
re-register on every Gateway build or restart. That App work is still pending.

### Captured terminal history

`pane_captured_history_segments_v1` adds `/history/segments` for bounded sampled
history in memory or SQLite, with explicit segment boundaries and no live viewport
or native backlog stitching. The legacy `pane_captured_history` `/history` API
remains a single prefix, not all retained segments. SQLite checkpoint support is
still separately advertised. See [Captured history](docs/captured-history.md).
App capability negotiation and its history window limits are deferred; this
Gateway contract does not mean the current App browses every segment.

## License

Apache-2.0. See [LICENSE](LICENSE).
The original MIT copyright and permission notice for inherited code is retained
in [LICENSE-MIT](LICENSE-MIT).
