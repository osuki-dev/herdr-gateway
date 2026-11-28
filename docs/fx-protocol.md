# FX ACP adapter

The Gateway adapter targets the official [FX ACP interface](https://fx.sh/docs/using-fx/acp).
The implementation was developed against FX 0.0.16. A version is diagnostic
information, not a capability promise: the driver initializes ACP and checks the
actual response when opening a session.

## Configuration and ownership

FX is enabled by default when installed. Gateway uses `fx` from PATH, or the exact
absolute executable in `fx.binary`. `fx.enabled: false` disables FX, and
`agent_runtime.enabled: false` disables all service adapters. FX owns its existing
host configuration and authentication. Gateway does not install packages, log in,
change permission policy, or update a global FX configuration file.

Discovery uses a time- and output-bounded `--version` probe. An attached lazy
adapter can additionally read the native model catalog through bounded
`fx models --json` and `fx status --json`; successful results are cached for 60
seconds and failures for five. These reads start no ACP session or model prompt. A
`reachable` result means an executable answered, not that a model request has
succeeded. The first session open is the ACP negotiation boundary. A missing or
invalid executable does not block other adapters.

Session listings and reads of a saved session that the Gateway does not hold
go through a short-lived `fx acp` child (`initialize`, `session/list`). That
child is started again only when FX's saved-session store (`~/.fx/sessions`:
its indexes, each conversation's log, not blobs or lock files) has changed, or
at least every 10 minutes; an unchanged store answers from the previous
listing, including that an unlisted session is not saved. The Home refresh and
the task follower read every minute, so without this each read was a cold
process racing the 30-second listing budget.

Each Gateway session owns one private `fx acp` stdio child. The ACP connection
carries JSON-RPC messages, `session/update` notifications and
`session/request_permission` requests. Initialization and session creation happen
before a prompt. One ordinary prompt may be in flight per session. Cancellation
uses ACP's native cancellation notification; it is not evidence that a failed or
lost prompt never ran. Ambiguous delivery is never retried automatically.

Verified idle conversations release their private process after
`fx.idle_timeout_secs` (default 300 seconds, checked every 30 seconds). Gateway
records a native-history checkpoint before a prompt, then requires a normal
nonempty `end_turn`, one new saved turn, an unchanged prior-history prefix and
exact submitted-user/final-assistant hashes. The bounded read-only
`fx session --id <id> --json` inspection includes the complete native execution
records in its checkpoint. Busy turns, pending requests and approvals prevent
retirement. Gateway closes stdin in FIFO order, drains both output pipes, waits
for a successful exit and verifies the same native checkpoint afterward.

The child's process tree must also hold no process that was not there before
the session's first prompt; one that does starts the idle window again.

Observed live tool execution, native command delivery, permission requests or
unknown extension/subagent control activity protects that entire process
generation from automatic retirement, even after later ordinary turns finish.
Native EOF can stop background jobs; a completed reply does not prove those
jobs ended, and these CLIs expose no supported read-only job inventory.
Historical replay alone does not pin a new generation. Custom hooks that launch
silent work without observable execution/control records are outside this guard;
Gateway does not disable user extensions or claim universal job-absence proof.
Explicit configured timeouts remain unchanged, and history polling does not
renew the idle timer.

Retirement drops the live projection and child, retaining only small bounded
identity/workspace metadata and the ordinary bounded mirror cache.
Recovery descriptors are capped at 512 per provider and 16 KiB of serialized
info each (8 MiB payload plus bounded indexes). Oversized metadata is refused
before retirement; unexpected exits retain only a bounded recovery identity,
while full display metadata stays in the ordinary bounded mirror/native store.
Background snapshot, catalog and history reads do not reopen the child. Explicit foreground
preparation or a new user send restores one same-ID generation. Native history
replaces the prepared snapshot atomically; no earlier prompt is replayed.
An uncertain close or unexpected disconnect remains Unknown and requires
explicit foreground preparation before another prompt.

FX 0.0.16 does not save a newly created empty session before its first real
prompt, and provides no ordinary ACP exact-ID creation/save operation. Such
unsaved empty children remain protected: Gateway does not forge journals,
invent a prompt or substitute a new native identity. Cancelled, refused,
yielded or unverified turns are also ineligible. Missing or oversized recovery
evidence leaves the existing process intact.

An external FX TUI has its own connection and session lock. Gateway does not
adopt it or claim that it shares a live ACP session. Session listing reads
native saved metadata without claiming a live runtime.
An explicit session open may use native `session/load` to resume a saved
conversation and replay its history; an active external TUI may hold an
exclusive lock, which Gateway must respect. Timeline data is retained in the
Gateway mirror for this run. Earlier timeline reads page that complete bounded
cache; there is no separate native before-cursor source. Rename, delete
and fork are not advertised. A saved FX conversation alone does not establish
that Gateway owns a live runtime or may replay a prompt.

## Native messages

The private stdio connection uses newline-delimited JSON-RPC 2.0. Methods and
fields keep ACP's spelling; the App continues to use Gateway's existing contract.

| Direction | Method | Relevant fields |
| --- | --- | --- |
| Gateway → FX | `initialize` | `protocolVersion: 1`, `clientInfo`, explicit false filesystem/terminal client capabilities |
| Gateway → FX | `session/new` | `cwd`, `mcpServers: []`; reply carries `sessionId` |
| Gateway → FX | `session/list` | Optional `cwd`, `cursor`; reply carries `sessions`, optional `nextCursor` |
| Gateway → FX | `session/load` | `sessionId`, `cwd`, `mcpServers: []`; history arrives through session updates |
| Gateway → FX | `session/prompt` | `sessionId`, `prompt: [{type: "text", text}]`; response completes the turn |
| Gateway → FX | `session/cancel` | Notification with `sessionId` |
| Gateway → FX | `session/set_config_option` | `sessionId`, exact native `configId`, offered `value` |
| FX → Gateway | `session/update` | `sessionId`, typed `update` with `sessionUpdate` discriminator |
| FX → Gateway | `session/request_permission` | Request id, `sessionId`, `toolCall`, offered `options` |

A permission answer selects exactly one offered `optionId` in
`{outcome: {outcome: "selected", optionId}}`. Unknown or ambiguous choices are
refused. A native load replays a snapshot using new native row ids, so the driver
validates the replay and replaces the prepared mirror revision atomically;
concatenating it onto the old timeline would duplicate history. Live user text
is projected only after successful prompt admission because FX does not echo it
as a normal live user event.

## App contract

The provider id and kind are `fx`. It uses the existing Gateway session, prompt,
interaction and event routes. No App bundle changes are required: provider
selection is dynamic, and discovery states each control explicitly.

Streaming text, reasoning and tool updates enter the existing timeline mirror.
Gateway advertises ACP session notices and projects exact `notice` updates into
the existing collapsible system-notice rows. FX's skill-discovery and context
diagnostics therefore remain separate from assistant answers. Notice severity
is visible; oversized diagnostic text has an explicit truncation marker. Ordinary
assistant chunks are preserved without text-based diagnostic filtering, including
fallback text from clients or native versions that do not use notice metadata.
Permissions retain their native request identity and offered choices. The owner
must answer a request explicitly; missing or unsupported choices are refused.
No allow-all policy is installed and a timeout/disconnection is not approval.

Model selection is enabled only after a live native session supplies actual
model `configOptions`. Reasoning-effort selection additionally requires native
effort options for that model. Choices use session-scoped `session/set_config_option`
and refuse unknown values or changes while a turn is busy. A new session may
apply explicitly selected native provider/model/effort choices before its first
prompt. Unobserved choices are not fabricated from version numbers or global
configuration. These operations never write an FX mode/profile.

Native uploads are enabled only after initialization advertises image or embedded
context support, with upload-path and byte-budget checks. Slash commands require
an actually observed native command catalog. Native fork/delete are exposed only
when advertised and still enforce Gateway ownership, idle-state and native
operation guards. Modes, skills, worktrees, revert, compaction, background shells
and inbox editing remain disabled. Optional
`sessionRename`, `sessionPagination` and `computerTools` are explicitly false.
FX does not currently advertise native fork/delete, so those controls remain off. `timelineEarlier` reads the complete
validated replay cache. `accountLimits` exposes the implemented read-only FX CLI usage and credits
inspection (`fx usage --json` for ChatGPT, Vercel AI Gateway budgets, and Grok
allowances/credits, plus `fx credits --json` for AI Gateway balances);
unauthenticated states report `not_authenticated` and period spend totals alone
never fabricate quota values.
A mode being mentioned by native ACP does not enable mode switching: FX's mode
setter changes host configuration, so it is outside this session adapter.

## Validation boundary

Protocol fixtures exercise adapter behavior without model credentials or a
running user's session. Real model delivery and paired App acceptance must be
reported separately, including follow-up output, cancellation, permission
handling and terminal-focus preservation. A successful build or mock test alone
does not establish those behaviors on a live device.
