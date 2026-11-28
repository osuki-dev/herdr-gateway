# Pi RPC adapter

The `pi` agent drives a locally installed [Pi](https://pi.dev) coding agent
through its RPC mode. Verified against Pi **1.4.0**; the sources are the docs
shipped with the install (`docs/rpc.md`, `rpc-commands.md`, `json.md`,
`rpc-extension-ui.md`, `session-format.md`, `extensions.md`). No App change is
required: the App renders the agent from discovery.

## Configuration

`config.json` block `pi` (all keys optional; the block is omitted while it is
the default):

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Attach when a `pi` binary is found. Session children start on use; discovery and catalogs may run short probes. |
| `binary` | `pi` on `PATH` | A value with a path separator is a file path. |
| `session_dir` | `PI_CODING_AGENT_SESSION_DIR`, else `~/.pi/agent/sessions` | Pi's session-file root. Must match where Pi writes. Discovery/history read existing files; explicit clone/delete operations create or remove files. |
| `approvals` | `ask` | `ask`: `bash`/`edit`/`write` wait for an App approval. `never`: no gate. Any other value asks. |
| `idle_timeout_secs` | `3600` | An eligible child with no active work or explicit user activity for this long is closed. Explicit configured values are preserved; the previous default was 900 seconds. The default is now one hour. |

Discovery: id/kind `pi`, name `Pi`, endpoint `stdio://pi`, version from
`pi --version`. `disabled` when `enabled` is false, `not_installed` when no
binary is found, `reachable` before the first supervision pass, `connected`
once attached. It ranks last in `AGENT_PREFERENCE`.

`muqun-gateway agent setup pi` prints host setup and configuration guidance.
It does not start Pi, change configuration, install packages, start a login
flow or restart Gateway. Providers and authentication are configured in Pi
on the host; discovery alone does not verify model authentication.

## Process model

- Session id = the session header `id` (a UUID). Session files are
  `<root>/--<cwd>--/<timestamp>_<id>.jsonl`, or flat in the root when Pi's
  session directory was overridden. Listings, titles, models and history are
  read from the files without a child.
- A child is started lazily for an explicit foreground selection, the first
  write to a session (prompt, model switch, rename, compact), or by `create_session`:
  `pi --mode rpc --session <file> -e <state_dir>/pi/muqun-extension.js`, with
  `current_dir` = the header `cwd`. A new session is
  `pi --mode rpc -e <ext>` in the requested directory, then `get_state` for
  `sessionId`/`sessionFile`. Pi writes the file only with the first message, so
  until then the session is answered from the driver's live state.
- Explicit foreground selection wakes the same native session only through the
  capability-gated `agent_session_resume_v1` preparation contract. Older Apps
  can still wake an eligible dormant conversation by sending a new message;
  background history and inventory reads do not carry foreground intent.
- Child environment: `MUQUN_MCP_URL` and `MUQUN_MCP_TOKEN` (a runtime token
  minted per attach, agent id `pi`) when MCP is on, and `MUQUN_PI_APPROVALS`.
- Framing: LF-terminated JSON objects, optional CR dropped, 8 MiB per record
  (a longer one kills the child). Commands carry a string `id`; the matching
  `response` resolves it (60 s timeout). Writes have a 5 s deadline. An
  interrupted write or timed-out request closes the transport, reports an
  unknown outcome and is never automatically replayed. Native diagnostics
  are drained without retaining their contents; upstream errors returned to
  the App use fixed messages.
- Idle: explicit user operations and native session events renew the idle
  deadline. Read-only RPC commands and their replies do not; background
  metadata/history polls neither keep an idle child alive nor recreate it.
  The reaper runs every 30 s and preserves active operations, running or
  retrying turns, compaction, native queued messages, pending approvals and
  provisional rows that have not reached the session file. Pi exposes no
  supported active-job query: model settlement does not prove tool, extension
  or MCP background work has ended. A live execution record, extension UI or
  custom entry, native RPC bash command, slash-command submission, or successful
  prompt/steer/follow-up reply with `disposition: "handled"` latches
  the owned child generation against automatic idle retirement. Later turns,
  cancellation and compaction do not clear this protection. Historical file
  replay alone does not set it. Such generations remain until explicit
  shutdown or native process exit; idle memory reclamation is limited to
  generations without this unproven background work. Ordinary built-in
  service startup alone does not set this latch. Arbitrary third-party hooks
  may start silent background work without a protocol execution record; Pi
  exposes no supported inventory that can certify those jobs, so this policy
  does not guarantee their absence and does not disable user extensions.
  Conversations
  require the same validated, discoverable session file used for resume.
  A Gateway-created blank session may also retire: Pi intentionally writes
  no setup-only file, so its bounded ID/cwd/model/title descriptor remains
  in the driver and foreground selection recreates that exact ID through
  native `--session-id`, without a prompt or fabricated session file. These
  unsent blank descriptors last for the current Gateway runtime; they do
  not claim native durability across a Gateway restart. Missing files for
  sessions that have started a conversation still keep their child alive.
  Retirement and operation
  admission share one lock, and startup is serialized with close, preventing
  a command from reaching a retiring child. Idle children get stdin closed,
  then a kill after 5 s; conversation folders are released after exit and
  blank folders retain only setup metadata. Foreground
  selection resumes that file and verifies Pi returned the original session
  ID, without submitting a prompt. Manager shutdown closes every child.
- Children use an owned process group on Unix. Cleanup kills remaining tool
  descendants before reaping the leader, so its process-group identity
  cannot be reused during cleanup. Shutdown includes the stdin-lock wait in
  its deadline.
- All children and both event queues share a 16 MiB queued-record byte budget;
  each queue also holds at most 32 records. Exceeding a byte budget or losing
  a child event stops that child. Losing manager events stops every Pi child
  and explicitly resolves pending approvals before requesting a resync.
  Limits also include 8 live children, 64 cached session folders, and 4 MiB
  of conservatively accounted retained payload per folder. A folder overflow
  fails that session. Accounting traverses retained payloads without
  serializing the entire folder on every text delta.
- Saved history pages use a file index of row IDs and byte ranges. Opening
  a saved session builds its index. Later pages reuse it while the file is
  unchanged and read the requested rows and their associated tool results.
  A changed file invalidates the index. Large records use a compact projection
  for display. Native forks preserve the original attachment data.
  Headers are bounded at 64 KiB. Discovery scans at most 4,096 session files
  and 1,024 directories. Reads reject non-regular files and final symlinks.
  Unix opens are nonblocking so a FIFO cannot hold session discovery open.
- The extension is written to `<state_dir>/pi/` (owner-only directory, atomic
  rename, a symlink at the file is removed, a symlinked directory refused).
  Without a state directory Pi is not attached (discovery `offline`, reason
  "no state directory for the Pi extension"): Pi executes that file, so it
  never goes to a shared temp path.
- The model catalog comes from a throwaway
  `pi --mode rpc --no-session --no-extensions` child
  (`get_available_models`, `get_available_thinking_levels`, `get_state`),
  cached 60 s.
- Temporary catalog and clone probes have separate lifecycle ownership from
  session children. Cancellation terminates a probe, and its handle stays
  registered until shutdown or reaping can await its exit. Gateway shutdown
  waits for admissions and owned children; stopped supervision cannot attach
  another Pi runtime.

## Session inventory and metadata

Session summaries use a separate streaming projection. It retains entry
identity and parent links, titles, model/effort changes and usage counters,
while discarding image data and conversation bodies from the summary. A
large image entry can be scanned without retaining its encoded payload.
When the in-memory projection fills, a temporary SQLite index stores branch
links and summary fields for the remainder of the scan. Usage and cost
follow the active branch from its root to the current leaf.
An incomplete summary leaves unknown values unset.
At most 64 summaries are cached by file path, precise modification time and
length. An appended model change, rename or message invalidates that file's
cached summary. Live status and authoritative native statistics are applied
after the cached file summary.

## Live events and re-keying

The driver subscribes to every child and forwards each record, tagged with the
session, to the manager (`agents/manager/pi.rs`), which runs it through the
driver's per-session `LiveFolder` and applies the result to the mirror.

Pi 1.4.0 sends no entry id for a live message (`entry_appended` is emitted only
for extension entries). Live rows are keyed `live-<n>[:<contentIndex>]`; after
every `message_end`, `tool_execution_start`, `extension_ui_request`,
`turn_end` and `agent_settled` the driver reads the session file from the
last byte it saw (Pi prints `message_end` before it appends the entry, so the
later records catch a lost race before a tool run or an approval wait) and feeds each new `message` entry back as a synthetic
`{"type":"entry_appended","entry":…}`. The folder matches it on role and
message timestamp, removes the provisional rows and upserts them under the
entry id, so a later file read produces the same rows. Row `message_id` is
`<message timestamp ms, 20 digits>:<entry id>` so the mirror's ordering
follows creation time.

A newly created session may have no `sessionFile` before its first message.
Tail reads discover the matching native file after it is written and bind
it only to the same child generation. If a persisted entry is observed
before its live echo, its entry identity is retained and reused when that
echo arrives. Identical text in distinct native entries remains distinct.

Live timeline events are emitted from the mirror's stamped upsert result.
Their item revisions match the event sequence and snapshot revisions, so a
follow-up can acknowledge the App's optimistic row after earlier events.
Model changes likewise publish the actual normalized `get_state` selection
to the mirror rather than leaving the toolbar and session snapshot divergent.

A child that exits during a run produces a synthetic
`agent_settled{aborted:true}`, and its open approvals are resolved. When a
write respawns a dead child before its forwarder noticed, the driver publishes
a synthetic `muqun_discard` naming the old child's open approvals and
provisional rows, so the mirror drops them. `agent_settled` resolves any
approval still open. Records carry the child's generation through both
queues. Folding and tail-offset updates reject an older generation, including
records already queued before a replacement. Records for a deleted session
are dropped.

## Uploads and compaction failures

Uploads remain inside the Gateway upload directory and are read through the
shared bounded regular-file reader; final symlinks and outside paths are
refused. Image MIME types come from bytes, supporting PNG, JPEG, GIF and WebP.
Images use Pi's native `images: [{type: "image", mimeType, data}]` field for
idle prompts, steer and follow-up delivery. UTF-8 files are embedded in the
message. Attachment paths remain in the transcript for App thumbnail links;
Pi receives the pixels directly without a tool call.

At most 16 uploads are prepared together. Each image allows 5 MiB of base64
(3.75 MiB of source bytes); the complete serialized prompt, including text,
paths, JSON escaping and all images, must fit 7 MiB. Preparation failure
rejects the whole submission before starting a child or sending a prompt.
Native user-image echoes are omitted from Gateway event queues, including
synthetic persisted-entry echoes; the original native session file and model
input retain them. Text and entry identity are preserved.

Compaction follows Pi's own retained-tail threshold. A short session can
correctly fail with nothing to compact even when its context includes many
system/tool tokens. Failed `agent.compaction.changed` events carry optional
`error: {name, message}`; `reason` remains `manual`/`auto` and `delta` contains
only a real summary. Known short-session, already-compacted and cancellation
failures use fixed safe messages; unknown upstream text is not exposed.
The same stamped error event is retained for replay. The App can display
`error.message`; older consumers may ignore this optional field.

## Extension contract

`muqun-extension.js` (embedded, rewritten at every attach):

- With `MUQUN_MCP_URL` and `MUQUN_MCP_TOKEN` set, registers the MCP server
  `muqun` with a bearer header.
- Unless `MUQUN_PI_APPROVALS=never`, on `tool_call` for `bash`, `edit`, `write`
  (including nested calls) asks
  `ctx.ui.confirm("muqun.permission", JSON.stringify({tool, toolCallId, input}))`
  with no timeout and `{signal: ctx.signal}`, and blocks the call when the
  answer is false. Stop (`abort`) fires that signal: Pi resolves the dialog
  `false` without sending anything, the call is blocked and the run settles
  with `aborted:true`, which drops the card.
- RPC mode reports `ctx.hasUI=true`; its dialogs use the RPC subprotocol.
  Missing UI, a failed bridge, an exception, cancellation or any answer
  other than the boolean `true` blocks the tool. MCP registration failure
  cannot remove the installed gate. No approval expires into an allow.
- A permission payload must identify `bash.command`, `edit.path` or
  `write.path` as a nonempty string. Unknown tools and malformed or empty
  resources are cancelled instead of becoming unscoped permission cards.

On the wire this is
`{"type":"extension_ui_request","id":…,"method":"confirm","title":"muqun.permission","message":"<json>"}`,
answered with `{"type":"extension_ui_response","id":…,"confirmed":true|false}`.
Any other dialog (`select`, `confirm`, `input`, `editor`) is answered
`{"cancelled":true}` at once; fire-and-forget UI methods are ignored. The reply
the gateway sends is also folded, which resolves the pending approval.

## Mapping

| AgentPort | Pi |
|---|---|
| `probe` | healthy while a session child is alive; otherwise `pi --version` succeeds (cached 60 s) |
| `list_projects` | distinct header `cwd`; `name` = last segment; `missing` when the directory is gone |
| `list_sessions` | session files (one bucket with a directory filter), newest first (`order=asc` reverses); title = latest `session_info.name`, else first user text (80 chars), else `New session`; model from the last `model_change`/`thinking_level_change`; status `Busy` while the live child runs, else `Idle`; `search` matches the title; a parent filter other than top-level matches nothing |
| `get_session` | the same, one file; a fresh session without a file from live state |
| `create_session(dir, model, _)` | new child in `dir`; `set_model` (+ `set_thinking_level` for a variant); `get_state` |
| `send_prompt` | validated uploads as native `images` blocks plus embedded UTF-8 text; idle → `prompt`; running → `prompt` with `streamingBehavior:"followUp"` for delivery `queue`, else `steer` (Pi's own Enter while it works); failures are returned without replay |
| `interrupt` | `abort`; no child means no run. Pi may continue existing native queued messages after abort; the Gateway preserves those messages rather than clearing another client's queue |
| `switch_model` | `set_model {provider, modelId}`; `variant` → `set_thinking_level {level}`; read `get_state` afterward and retain the actual normalized model/level, including before the first session-file write |
| `reply_permission` | `extension_ui_response {id, confirmed}`; accepts only one reply while that generation's request is pending; persistent permission and reason text are refused |
| `get_pending_permissions` | the driver's live pending map |
| `get_timeline(limit)` | active branch of the file (follow `parentId` from the last entry) mapped, merged with live rows not yet in the file, last `limit` |
| `prepare_timeline` / `prepare_earlier_timeline` | file-backed row-id cursor; snapshot and older-page boundaries move only when the mirror accepts the candidate. Snapshot refresh preserves an older accepted boundary. A lost anchor or concurrent stale commit reports `HistoryCursorLost`; empty means the actual active-branch start |
| `rename_session` | `set_session_name` (child started if needed) |
| `delete_session` | close the child, remove the file (only under the session root) |
| `compact_session` | `compact` sent in the background (it answers only when done); progress via `compaction_start`/`compaction_end`; returns `{"started":true}` |
| `get_catalog` | model probe child, see above; thinking levels become variants of reasoning models. Commands come from a live child in the requested directory, or an isolated extension-free probe there. Cold command results are cached per directory for 30 s, at most 64 directories; a matching live child is always queried directly. The cold probe lists only the templates/skills it observes; extension commands become available with a live session |
| `run_command` / `execute_command` | validate against that session's current `get_commands`, then submit `/name arguments` through `prompt`, including when busy. Built-in TUI-only commands are not offered |
| `fork_session` | whole-session native `clone` runs against an owner-only private source snapshot, with output kept private until the probe exits. The new header points to the original source, and a complete new file is published atomically into the source bucket without replacing an existing file. The source file and source child are preserved. Forking at a message boundary remains unsupported |
| `get_pending_forms` | empty |
| `switch_mode`, `revert_session`, `find_files`, `get_vcs_diff`, `reply_form` | `Unsupported` |

The isolated clone probe uses `--no-extensions`; user
`session_before_fork` handlers do not participate in this copy operation.

Live record → change: `agent_start` Busy; `agent_settled` Idle,
Interrupted (`aborted: true`), or Failed when the run's last assistant
message ended in `stopReason: "error"` (or Pi's own `"aborted"` after
exhausting retries). Such a message usually has no content, so without this
the run would end as a quiet Idle. The `StatusChanged` error carries a fixed
classification (`provider_http` with the HTTP status, `provider_tls`,
`provider_disconnected`, `provider_aborted`, else `provider_error`); the
upstream `errorMessage` text itself is not forwarded. A later successful
message in the same run (after `auto_retry_start`) clears the failure, and a
user stop outranks it. `auto_retry_start` Retry; `message_update` text/thinking deltas
and `toolcall_end` rows; `tool_execution_start/end` tool state; `message_end`
the authoritative rows of the message; `compaction_start/end` compaction
status; `session_info_changed` title; usage from `message_update.usage` and
`message_end.message.usage`. Message usage accumulates per response without
double-counting streaming snapshots, seeded from persisted history. Live
session reads and settlement refresh `get_session_stats`, whose authoritative
totals also include tool and compaction usage. After those native totals are
available, partial-message counters cannot overwrite them. `context_usage`
comes only from Pi's `contextUsage`; a post-compaction unknown stays unknown.

Features: streaming, reasoning effort, model selection, compaction,
native image and UTF-8 text uploads, session rename/delete/fork, slash commands and older
timeline pages; tool approvals when `approvals` asks. Optional `accountLimits`
reads `<agent-dir>/auth.json` and explicit provider environment variables read-only
(skipping `!`-prefixed command secrets and never refreshing OAuth tokens) to
report OpenAI Codex/ChatGPT, GitHub Copilot, DeepSeek, and OpenRouter quota
windows, balances, and reset dates across per-provider buckets. No modes, separate
skills catalog, revert, inbox, worktrees or session-list pagination. Native
`fork(entryId)`, `get_tree` and arbitrary branch navigation exist in Pi but
are not exposed by this adapter's current App contract.
