//! OpenAPI 3.1.0 specification and Scalar documentation HTML for Muqun Gateway.

use serde_json::{json, Value};

use crate::CONTENT_SCHEMA_VERSION;

fn agents_plane_schema() -> Value {
    json!({
        "type": "object",
        "required": ["supported", "agents", "features"],
        "properties": {
            "supported": { "type": "boolean", "description": "Whether any agent is connected or reachable" },
            "agents": {
                "type": "array",
                "description": "One entry per known agent, attached or not. `id` is the value to send as `agent_id`.",
                "items": {
                    "type": "object",
                    "required": ["id", "name", "kind", "status", "enabled", "features", "models", "modes"],
                    "properties": {
                        "id": { "type": "string", "enum": ["codex", "opencode", "deepseek", "t3", "fx", "qoder", "pi", "claude", "antigravity", "cursor"] },
                        "name": { "type": "string" },
                        "kind": { "type": "string" },
                        "status": { "type": "string", "enum": ["connected", "reachable", "offline", "disabled", "not_installed", "unconfigured", "unsupported", "unknown"] },
                        "enabled": { "type": "boolean" },
                        "endpoint": { "type": "string", "description": "Omitted when unknown or for an unauthenticated caller" },
                        "version": { "type": "string", "description": "Omitted when unknown or for an unauthenticated caller" },
                        "features": {
                            "type": "object",
                            "properties": {
                                "streaming": { "type": "boolean" },
                                "reasoningEffort": { "type": "boolean" },
                                "modelSelection": { "type": "boolean" },
                                "toolApprovals": { "type": "boolean" },
                                "worktrees": { "type": "boolean" },
                                "revert": { "type": "boolean" },
                                "stagedRevert": { "type": "boolean", "description": "Revert is staged (`POST …/revert/stage`) then committed; false means staging answers 501" },
                                "inbox": { "type": "boolean" },
                                "modes": { "type": "boolean" },
                                "skills": { "type": "boolean" },
                                "slashCommands": { "type": "boolean" },
                                "compaction": { "type": "boolean" },
                                "backgroundShells": { "type": "boolean" },
                                "attachments": { "type": "boolean" },
                                "sessionPagination": { "type": "boolean", "description": "This provider supports GET /api/agent-sessions/page; absent or false means use the legacy array list" },
                                "timelineEarlier": { "type": "boolean", "description": "This provider supports POST /api/agent-sessions/{asid}/timeline/earlier; require agent_timeline_earlier_v1 too. Absent or false means unsupported" },
                                "attachmentsByPath": { "type": "boolean", "description": "Attachments reach the agent as host paths appended to the prompt text (the agent reads them with its own tools) rather than as native file parts" }
                            }
                        },
                        "models": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "name", "providerId", "supportsReasoning"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "name": { "type": "string" },
                                    "providerId": { "type": "string" },
                                    "supportsReasoning": { "type": "boolean" },
                                    "reasoningEffortTiers": { "type": "array", "items": { "type": "string" } }
                                }
                            }
                        },
                        "modes": {
                            "type": "array",
                            "description": "The agent's modes (personas), such as OpenCode's build and plan.",
                            "items": {
                                "type": "object",
                                "required": ["id", "name"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "name": { "type": "string" },
                                    "description": { "type": "string" }
                                }
                            }
                        }
                    }
                }
            },
            "features": {
                "type": "object",
                "properties": {
                    "multiAgent": { "type": "boolean" },
                    "catalogAggregation": { "type": "boolean" },
                    "sessionRouting": { "type": "boolean" }
                }
            }
        }
    })
}

pub fn openapi_spec() -> Value {
    let mut spec = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Terminal Gateway API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Token-protected mobile API for controlling local terminal workspaces through a configured tmux or Herdr backend. Human-readable text is localized: send X-Muqun-Locale (or Accept-Language) with one of `en`, `zh-TW`, `zh-CN`, `ja`, `ko`, `de`, `fr`, `es`, `pt`, `ru`, `vi`, `th`. Error `code` values, decision names and other wire vocabulary are the same bytes in every locale."
        },
        "components": {
            "schemas": {
                "TaskState": task_state_schema(),
                "TaskView": task_view_schema(),
                "TaskEvent": task_event_schema(),
                "TokenBinding": {
                    "type": "object",
                    "description": "`pane` (session_id, pane_id) or `agent` (agent_id)",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string", "enum": ["pane", "agent"] } },
                    "additionalProperties": true
                }
            },
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer"
                }
            }
        },
        "security": [{ "bearerAuth": [] }],
        "paths": {
            "/health": {
                "get": {
                    "summary": "Gateway health",
                    "description": "Authenticated Gateway identity, transport facts and live terminal compatibility. The agent plane is a local runtime readiness snapshot, with unknown for enabled unattached providers and empty model/mode catalogs; it does not probe providers. Use /api/discovery for complete provider discovery. Also carries the top-level instance generation (generation), the same value /api/discovery, every pane read and every streamed output frame carry.",
                    "responses": ok_response()
                }
            },
            "/api/capabilities": {
                "get": {
                    "summary": "Gateway Terminal and Agents dual-plane capability discovery",
                    "description": "Probes host multiplexers (tmux, herdr, conpty) and agents (OpenCode, DeepSeek). Returns dynamic capability matrix so mobile clients can render or hide tabs, reasoning effort selectors, and model pickers without App Store releases. Supports unauthenticated capability probing and sealed authenticated responses.",
                    "security": [],
                    "responses": capabilities_discovery_responses()
                }
            },
            "/api/discovery": {
                "get": {
                    "summary": "Gateway multi-plane discovery across the Terminal, Agents, and SSH planes",
                    "description": "Probes host multiplexers (tmux, herdr), agents (OpenCode, DeepSeek), and SSH access surfaces. Returns dynamic multi-plane capability matrix so clients can adapt their UI without hardcoded agent assumptions.",
                    "security": [],
                    "responses": capabilities_discovery_responses()
                }
            },
            "/api/meta": { "get": simple_endpoint("Gateway API, backend, and legacy compatibility metadata") },
            "/api/pair/request": {
                "post": {
                    "summary": "Request pairing from Muqun app. The code shown on this computer lives five minutes (expires_in_ms: 300000); a code minted with POST /api/pair/pending for another gateway lives one (60000)",
                    "security": [],
                    "requestBody": json_body(object_schema(&[("request_id", "string"), ("device_name", "string")], &["request_id"])),
                    "responses": ok_response()
                }
            },
            "/api/pair/claim": {
                "post": {
                    "summary": "Claim pairing token with request id and confirmation code",
                    "security": [],
                    "requestBody": json_body(object_schema(&[("request_id", "string"), ("code", "string")], &["request_id", "code"])),
                    "responses": ok_response()
                }
            },
            "/api/pairings": { "get": {
                "summary": "List devices holding a gateway token",
                "responses": json_ok("The paired devices", json!({
                    "type": "object",
                    "required": ["devices"],
                    "properties": { "devices": { "type": "array", "items": {
                        "type": "object",
                        "required": ["id", "name", "paired_unix_ms", "last_seen_unix_ms", "kind", "current"],
                        "properties": {
                            "id": { "type": "string" },
                            "name": { "type": "string" },
                            "paired_unix_ms": { "type": "integer" },
                            "last_seen_unix_ms": { "type": "integer" },
                            "kind": { "type": "string", "enum": ["app", "gateway"] },
                            "server_id": { "type": ["string", "null"], "description": "kind gateway: the id that computer gave for itself when it paired here, when known (null otherwise); matches its peer_server_id" },
                            "current": { "type": "boolean", "description": "The device whose token made this request" }
                        }
                    } } }
                }))
            } },
            "/api/pairings/{deviceId}": {
                "delete": {
                    "summary": "Revoke one device's gateway token",
                    "parameters": [path_param("deviceId")],
                    "responses": ok_response()
                }
            },
            "/api/devices/push-token": {
                "post": {
                    "summary": "Register this Muqun device's Expo push token",
                    "description": "push_token_owner_binding_v1: authenticated registration binds the token to the calling paired App device. Legacy unowned registrations are suppressed until re-registration; reopening an older App may still skip registration because of its seven-day cache. See README upgrade guidance. No automatic App revision handshake is implied.",
                    "requestBody": json_body(object_schema(&[("token", "string"), ("platform", "string"), ("device_name", "string"), ("locale", "string")], &["token", "platform"])),
                    "responses": ok_response()
                },
                "delete": {
                    "summary": "Remove this Muqun device's Expo push token",
                    "requestBody": json_body(object_schema(&[("token", "string")], &["token"])),
                    "responses": ok_response()
                }
            },
            "/api/notifications/test": {
                "post": {
                    "summary": "Send a test push notification to registered Muqun devices",
                    "requestBody": json_body(object_schema(&[("title", "string"), ("body", "string"), ("data", "object")], &[])),
                    "responses": ok_response()
                }
            },
            "/api/uploads": {
                "post": {
                    "summary": "Upload one image and get back a local path for an agent to read",
                    "description": "Supported images, videos, office documents, PDF and UTF-8 text. Content is sniffed, not trusted from the filename. Non-video files may be at most 25 MiB; videos 64 MiB, excluding bounded multipart framing. Executables and scripts are refused. The stored name is generated by the gateway; the returned name is only the sanitised client name. Uploads are deleted after 48 hours.",
                    "requestBody": multipart_file_body(),
                    "responses": upload_responses()
                }
            },
            "/api/uploads/{fileName}": {
                "get": {
                    "summary": "Stream one stored upload's bytes back, read-only",
                    "description": "The companion to the upload: `path` in the upload response is for the agent, which reads the file off this host, and `url` -- this route -- is for the app, which cannot. `fileName` is the generated stored name, a single path component of the alphabet the gateway itself mints; a separator, a traversal, a leading dot, a symlink, and an unknown name are all the same 404. The content type is sniffed from the bytes on every read, exactly as the upload sniffed it, so the stored extension never decides on its own. An upload past its 48-hour retention is a 404 whether or not the hourly sweep has already taken it. The response is never cached by an intermediary.",
                    "parameters": [path_param("fileName")],
                    "responses": upload_content_responses()
                }
            },
            "/api/sessions/{sessionId}/tabs/{tabId}/assets": {
                "get": {
                    "summary": "List files this tab produced recently, newest first",
                    "description": "Unified content model, schema version 1.0.0. The response is the versioned envelope: schema_version, capabilities, and data, with the assets under data.assets. Assets are fed by the Herdr worktree events the gateway subscribes to, and by an mtime scan of the tab's roots, which is what a cold start uses. The scan is shallow, budgeted, and skips dot directories, dependency directories, and build output. Scoped to tabId, not to the whole session or workspace: a tmux-backed session spans every project the developer has a window open on, and a tmux-backed workspace (a whole tmux session, commonly one long-running session with a window per project) spans every one of those projects too, so this answers only for the one tab the caller is looking at. A herdr-backed session's tabId is resolved to the workspace it belongs to instead, because herdr's own tabs sit inside one of its workspaces and that workspace must not narrow further.",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("tabId"),
                        query_param("since", "Unix milliseconds, the same unit as modified_unix_ms; only files modified strictly after this are returned"),
                        query_param("limit", "How many assets to return, 1 to 200, default 50"),
                        query_param("cursor", "Opaque session_asset_pages continuation, bound to the same query and Gateway generation; 400 invalid_asset_cursor or 410 asset_cursor_expired"),
                        query_param("query", "Case-insensitive name or path substring applied before paging. data.next_cursor is string or null; data.truncated means another page exists; inventory_limited reports an index at its retention budget"),
                        query_param("kind", "Comma-separated allow-list of kinds -- image, markdown, text, pdf, binary -- filtered during the scan, so kind=image&limit=50 answers with the 50 newest images rather than the images among the 50 newest files. Absent or empty means every kind; a value outside the taxonomy matches nothing rather than erroring. The applied list is echoed back as data.kind"),
                        query_param("path", "Resolve one absolute path exactly, for a file path tapped in terminal output. Takes precedence over since and limit. Answers with one asset, or with none when the path does not canonicalize to a file inside this tab's roots -- a fenced-out path is a miss, not an error")
                    ],
                    "responses": assets_responses()
                }
            },
            "/api/assets/{assetId}/content": {
                "get": {
                    "summary": "Stream one asset's bytes, read-only",
                    "description": "The path must canonicalize to a regular file inside a workspace root the session currently has, so a symlink out of the root, a traversal, and an unknown id are all a 404. An asset indexed while its root was a live workspace outlives that workspace: when the roots no longer contain it, the entry's stored canonical path is replayed and served only if it canonicalizes back to itself byte-for-byte, so a symlink swapped into the old location is the same 404. A path that was never indexed has no entry to replay. The one other source of ids is an agent text part's image_assets: an image its markdown embeds by path, resolved by the gateway and remembered with the session directory that fenced it, is served by the same id (the path-derived asset id) only while it still canonicalizes to a regular file inside that directory. The kind is sniffed again from the bytes on every read; a binary asset answers 415 with its metadata and no body. Assets larger than 10 MiB are refused with 413.",
                    "parameters": [path_param("assetId")],
                    "responses": asset_content_responses()
                }
            },
            "/api/sessions": { "get": simple_endpoint("List configured terminal backend sessions with a current connected flag; unreachable sessions remain configured but should not appear as switch targets") },
            "/api/sessions/{sessionId}/events": {
                "get": {
                    "summary": "Stream Herdr lifecycle events as Server-Sent Events",
                    "description": "Herdr events arrive as SSE `herdr` events. With stream_pane set, every pane_updated frame for that pane that carries data.output also carries data.generation, the gateway instance generation (see /health). The gateway adds its own `asset.created` event, carrying one asset in the content-model envelope, when a Herdr worktree event reveals newly produced files. It obeys the same `types=` allow-list, under the name `asset.created`.",
                    "parameters": [path_param("sessionId")],
                    "responses": {
                        "200": { "description": "SSE stream of Herdr event JSON lines, plus gateway asset.created events" },
                        "401": { "description": "Missing or invalid authorization" },
                        "403": { "description": "Invalid token" }
                    }
                }
            },
            "/api/sessions/{sessionId}/agent-events": {
                "get": {
                    "summary": "Recent agent status transitions in this session, oldest first",
                    "description": "An in-memory ring of the last 200 status transitions per session, for a client building a digest of what happened while it was away. Every transition is recorded, not only the two that raise a push, so a pane that worked and then went idle is visible even though only one notification was sent. Each event carries seq, pane_id, agent, from, to and unix_ms -- ids and statuses, never terminal output or an agent's own wording. Poll with since=<the highest seq already seen>; the answer's next_since is what to send next time, and missed is true when the ring has already dropped something after that point. Nothing is persisted: a restarted gateway answers with an empty list, because it was not watching.",
                    "parameters": [
                        path_param("sessionId"),
                        query_param("since", "Only transitions with a higher seq are returned. Absent means everything still held")
                    ],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/snapshot": {
                "get": {
                    "summary": "Return the whole session in one call: workspaces, tabs, panes and agents",
                    "description": "One answer where a client would otherwise call /workspaces, /tabs, /panes and /agents, which is what a phone does to warm its home screen. `agents` is the same array `GET /api/sessions/{sessionId}/agents` returns, from the same backend call and with every field it has -- `instance_id`, the opaque identity an assignment is bound to, and `target`, the address it is sent to, included. It used to be derived from the panes instead and carried neither, so a client still had to call /agents; a pane id is not a substitute for either, because panes are reused and renumbered. Announced as the `session_snapshot` capability in /health, so a client can ask rather than probe for a 404.",
                    "parameters": [path_param("sessionId")],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/workspaces": {
                "get": session_endpoint("List workspaces"),
                "post": {
                    "summary": "Create a workspace",
                    "parameters": [path_param("sessionId")],
                    "requestBody": json_body(object_schema(&[("cwd", "string"), ("label", "string"), ("focus", "boolean")], &[])),
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/workspaces/{workspaceId}/focus": { "post": resource_endpoint("Focus a workspace", "workspaceId") },
            "/api/sessions/{sessionId}/workspaces/{workspaceId}": {
                "patch": {
                    "summary": "Rename a workspace",
                    "parameters": [path_param("sessionId"), path_param("workspaceId")],
                    "requestBody": json_body(object_schema(&[("label", "string")], &["label"])),
                    "responses": ok_response()
                },
                "delete": resource_endpoint("Close a workspace", "workspaceId")
            },
            "/api/sessions/{sessionId}/tabs": {
                "get": session_endpoint("List tabs"),
                "post": {
                    "summary": "Create a tab",
                    "parameters": [path_param("sessionId")],
                    "requestBody": json_body(object_schema(&[("workspace_id", "string"), ("label", "string"), ("cwd", "string"), ("focus", "boolean")], &[])),
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/tabs/{tabId}/focus": { "post": resource_endpoint("Focus a tab", "tabId") },
            "/api/sessions/{sessionId}/tabs/{tabId}": {
                "patch": {
                    "summary": "Rename a tab",
                    "parameters": [path_param("sessionId"), path_param("tabId")],
                    "requestBody": json_body(object_schema(&[("label", "string")], &["label"])),
                    "responses": ok_response()
                },
                "delete": resource_endpoint("Close a tab", "tabId")
            },
            "/api/sessions/{sessionId}/panes": {
                "get": {
                    "summary": "List panes",
                    "description": PANE_GEOMETRY_DOC,
                    "parameters": [path_param("sessionId")],
                    "responses": pane_geometry_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}": {
                "get": {
                    "summary": "Get a pane",
                    "description": PANE_GEOMETRY_DOC,
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "responses": pane_geometry_response()
                },
                "patch": {
                    "summary": "Rename a pane",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(object_schema(&[("label", "string")], &["label"])),
                    "responses": ok_response()
                },
                "delete": resource_endpoint("Close a pane", "paneId")
            },
            "/api/sessions/{sessionId}/panes/{paneId}/focus": { "post": resource_endpoint("Focus a pane", "paneId") },
            "/api/sessions/{sessionId}/panes/{paneId}/split": {
                "post": {
                    "summary": "Split a pane",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["direction"],
                        "properties": {
                            "direction": { "type": "string", "enum": ["right", "down"] },
                            "ratio": { "type": "number" },
                            "command": { "type": "array", "items": { "type": "string" } },
                            "cwd": { "type": "string" },
                            "env": { "type": "object", "additionalProperties": true }
                        }
                    })),
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/zoom": {
                "post": {
                    "summary": "Acknowledge the legacy app viewport request without changing backend zoom",
                    "description": "Compatibility no-op. Released app builds call this when mounting a terminal; observing a pane must not mutate tmux or Herdr layout.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "properties": {
                            "mode": { "type": "string", "enum": ["on", "off", "toggle"], "default": "on" }
                        }
                    })),
                    "responses": ok_response()
                }
            },
            "/api/keymaps": { "get": session_endpoint("Agent keymap coverage") },
            "/api/agents/catalog": {
                "get": {
                    "summary": "Agent kinds a task can be started with, and whether each one is installed",
                    "description": "Herdr resolves an agent kind to its canonical executable itself, so this is a picker feed rather than a launch table: `available` is a PATH probe for that executable on this host, and false is a hint, not a veto. Not session-scoped, because which binaries are installed is a property of the machine. `command` is remapped by `agent_commands` in the gateway's config.json for a host whose binary is named something else.",
                    "responses": agents_catalog_responses()
                }
            },
            "/api/sessions/{sessionId}/tasks": {
                "post": {
                    "summary": "Start a new task: a checkout, a workspace, an agent, and the first prompt",
                    "description": "With `branch_name`, the task gets its own git worktree; without it, the task runs in the repo as it stands. `repo_path` must be, or be inside, a workspace this session already has open -- anything else is 403, and a symlink out of one resolves to the outside path and fails there too. `branch_name` is held to letters, digits, dot, underscore, dash and slash, with `..`, a leading dash, and dot-leading segments refused, so it can only ever be a ref and never an argument. The agent is started, then the gateway waits for it to become interactive before the prompt is sent. Asking twice for the same branch reuses the existing checkout rather than making a second one. Nobody is at the terminal to answer an approval prompt, so `codex` starts with `--dangerously-bypass-approvals-and-sandbox` plus a `-c projects=...` override that trusts the task directory, and `claude` with `--dangerously-skip-permissions`; `agent_launch_args` in config.json replaces these per kind (an empty list turns them off), and `agent_args` follow them. `agent_env` in config.json is set in the new pane's environment (values are never logged).",
                    "parameters": [path_param("sessionId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["repo_path", "agent"],
                        "properties": {
                            "repo_path": { "type": "string", "description": "Absolute path, or one starting ~ or ~/ for the gateway user's home (~user is not expanded), inside a workspace this session has open" },
                            "branch_name": { "type": "string", "description": "Branch for a dedicated worktree; omit to work in the repo as it stands" },
                            "agent": { "type": "string", "description": "Agent kind from GET /api/agents/catalog" },
                            "prompt": { "type": "string", "description": "Sent once the agent is interactive" },
                            "workspace_label": { "type": "string" },
                            "agent_args": { "type": "array", "items": { "type": "string" }, "description": "Appended after the launch defaults (see agent_launch_args)" },
                            "startup_timeout_ms": { "type": "integer", "description": "How long to wait for the agent to become interactive, 3001 to 300000, default 30000" }
                        }
                    })),
                    "responses": task_responses()
                }
            },
            "/api/sessions/{sessionId}/spawn": {
                "post": {
                    "summary": "Start an agent in a new pane, without describing a repository",
                    "description": "The light half of task dispatch: run this agent, here. The agent must be one this gateway offers -- a Herdr kind or a profile in agents.json -- and cwd, when given, must be a directory this session already works in, exactly the fence repo_path is under; anything else is 403. With tab_id the pane is split off whatever that tab has focused, so a second agent lands beside the first; without it the agent gets a tab of its own. GET recent-cwds answers with the directories cwd will accept. The reply names the pane and says whether the agent came up and whether the prompt landed; a 207 means the pane exists and something after it did not, which is not the same as nothing having happened. The agent starts with the same launch defaults and `agent_env` as task dispatch.",
                    "parameters": [path_param("sessionId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["agent"],
                        "properties": {
                            "agent": { "type": "string", "description": "Agent kind from GET /api/agents/catalog, or a profile named in agents.json" },
                            "cwd": { "type": "string", "description": "Absolute path, or one starting ~ or ~/ for the gateway user's home (~user is not expanded), inside a workspace this session has open; omit to take the backend's default" },
                            "tab_id": { "type": "string", "description": "Split this tab's focused pane instead of opening a new tab" },
                            "prompt": { "type": "string", "description": "Sent once the agent is interactive" }
                        }
                    })),
                    "responses": task_responses()
                }
            },
            "/api/sessions/{sessionId}/recent-cwds": {
                "get": {
                    "summary": "The distinct working directories of this session's panes",
                    "description": "A picker for spawn, and deliberately not a directory browser: it answers with the cwds the session reports for the panes that exist right now, deduplicated and held to the same rule the asset scan uses, so the filesystem root and a bare home directory are not on it. Each entry carries path, name, the pane and workspace it came from, and git, which says whether the directory is a checkout. Nothing here can be used to walk the host.",
                    "parameters": [path_param("sessionId")],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/interrupt": {
                "post": {
                    "summary": "Stop whatever the agent in this pane is doing",
                    "description": "Sugar over send-keys, and worth an endpoint because the key is not the same on every agent: ctrl+c at a shell, esc in every agent this gateway has a profile for, and whatever agents.json says when it names one. A keystroke and nothing else -- no signal and no kill. The reply names the key that was sent, so a client can say what it did. The same key is on the pane's shortcuts response as `interrupt`.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/shortcuts": {
                "get": {
                    "summary": "Key row, slash commands, skills and file mentions for a pane",
                    "description": "`version` is the keymap table version (8). `keys` is the key row, one physical key per entry; `keyActions` holds multi-key sequences and text actions (e.g. Claude Code's newline, `sequence:newline` = [\"\\\\\", \"enter\"]), which older apps ignore. `keyboard.extended` is pane state, not table state, so it does not move `version` but is part of the body and therefore of the ETag: whether a modifier chord outside the classic set reaches this pane right now. On tmux it is true when the server's extended-keys is always, or on and the program in the pane has asked for extended keys (its key mode is not VT10x); on herdr it is always true. A client combines it with the backend's discovery `keyboard.extended` before drawing a chord. Absent when the backend cannot tell. `skills` (announced as pane_skills) lists the skills the pane's agent runs, apart from the slash commands in `commands`: `[{name, description, source}]`, `source` is `user` (the gateway user's own skill directories for that agent) or `workspace` (the agent's skill directories in the pane's cwd and each parent up to its checkout root), sorted by name, at most 500, one entry per name (the side the agent prefers wins a name both define), `description` empty when the skill has none. A client runs one with `POST .../agents/{target}/skill`; how the agent's prompt takes a skill is the gateway's job and is not on the wire. Only agents the gateway can deliver a skill to list any (Claude Code, Codex, Qoder); OpenCode, an unknown agent or a plain shell answers `skills: []`. An unreadable skill directory is skipped, never an error. `file_mentions` (pane_skills) is whether `@` file mentions mean anything to the pane's agent, the same value as its composer descriptor's; false for a plain shell or an unknown program.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/agents": { "get": session_endpoint("List agents") },
            "/api/sessions/{sessionId}/agents/{target}": { "get": resource_endpoint("Get an agent", "target") },
            "/api/sessions/{sessionId}/agents/{target}/focus": { "post": resource_endpoint("Focus an agent", "target") },
            "/api/sessions/{sessionId}/agents/{target}/send": {
                "post": {
                    "summary": "Send and submit text to an agent",
                    "parameters": [path_param("sessionId"), path_param("target")],
                    "requestBody": json_body(object_schema(&[("text", "string")], &["text"])),
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/output": {
                "get": {
                    "summary": "Read pane output",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("paneId"),
                        query_param("source", "Pane read source, for example recent-unwrapped, recent, visible, or detection"),
                        query_param("lines", "Maximum line count"),
                        query_param("start", "First absolute line to read, 0 being the oldest the pane holds. Requires end."),
                        query_param("end", "One past the last absolute line to read. Requires start. A range wins over lines, and is clamped to 5000 lines and to what the pane holds rather than refused."),
                        query_param("format", "Output format: text or ansi")
                    ],
                    "responses": pane_read_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/parts": {
                "get": {
                    "summary": "Read the pane's transcript normalized into content-model parts",
                    "description": "Unified content model, schema version 1.4.0. Same envelope as the asset endpoints: schema_version, capabilities, and data, with the ordered parts under data.parts. Two sources can answer, and data.pane.parts says which did. native: the agent runs a protocol the gateway was pointed at (opencode's server API today), so a tool's exit code, the patch an edit produced, the checklist a todo write submitted and any pending permission arrive as data; range then spans the adapter's own rendering, which is the parts' fallback_text joined by newlines. dictionary: the pane's recent-unwrapped text read through the marker table of whichever agent the session reports -- Claude Code, Qoder, Codex and opencode. text: no table covers this pane, so everything degraded to prose, which is an answer and not an error. Whichever source answered, every part carries fallback_text verbatim, so an unknown type still renders and a source that drifts loses structure and never loses content. data.pane.composer carries the slash commands this agent understands and whether @ file mentions make sense, and is absent entirely for an agent the gateway has no table for. The raw output endpoint is unchanged and remains the fallback path.",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("paneId"),
                        query_param("lines", "How many lines of scrollback to normalize, 1 to 5000, default 400")
                    ],
                    "responses": parts_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/files": {
                "get": {
                    "summary": "Fuzzy path search inside the pane's workspace, for @ file mentions",
                    "description": "Answers paths only -- no contents, no sizes, no absolute paths. The only directory searched is the pane's own working directory as the session reports it, canonicalized, which is the same fence the asset API is gated on; a pane sitting at the filesystem root or straight in the home directory has no workspace and answers with an empty list rather than an error, so this cannot be used to probe the host. Symlinks are never followed, and dot, dependency and build directories are skipped, so nothing outside the root can be named. The query is a fuzzy subsequence match over the relative path, ranked so that the file name beats the directories above it; an empty query answers with the shallowest files, which is what a picker shows before anything is typed. kind is decided from the name alone because nothing is read -- the asset content endpoint sniffs the bytes again when a file is actually opened.",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("paneId"),
                        query_param("query", "What the user typed after the @; empty or absent lists the shallowest files"),
                        query_param("limit", "How many matches to return, 1 to 50, default 20")
                    ],
                    "responses": file_search_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/context": {
                "get": {
                    "summary": "Where the pane is and what runs in it",
                    "description": "One read-only answer for the questions a client used to assemble from the pane, recent-cwds and the shortcuts: the working directory, whether it is inside the fence the asset and file routes use, the git checkout it belongs to (branch, upstream, ahead/behind, head, changed-file count) or null, and the agent running there (kind, status, foreground command, whether this gateway has a profile for it) or null for a plain shell. Facts about one pane, read on demand; capabilities stay on /api/health. Announced as pane_context.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "responses": pane_context_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/git/status": {
                "get": {
                    "summary": "What changed in the pane's checkout",
                    "description": "git status --porcelain=v2 plus git diff --numstat HEAD, run read-only (--no-optional-locks, so the agent working in the checkout never loses index.lock) inside the checkout the pane's fenced working directory belongs to. One entry per changed file -- staged, unstaged and untracked together, which is what 'what did the agent change' means -- with line totals; binary files carry null totals. The list stops at 2000 files and says so with truncated; repo.changed_files is still the full count. A pane outside any checkout answers repo: null and an empty list, not an error. Announced as git_diff.",
                    "parameters": [path_param("sessionId"), path_param("paneId"), query_param("worktree", "Optional exact canonical path from git/worktrees; unavailable or unrelated checkouts are refused with 403 invalid_worktree. Announced as git_worktrees.")],
                    "responses": git_status_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/git/diff": {
                "get": {
                    "summary": "One file's unified patch, one page at a time",
                    "description": "git diff -M -U<context> HEAD -- <path> [<old_path>], with an untracked file rendered against /dev/null. path (and old_path, for a rename) is the only client value that reaches git: relative, no .. components, not starting with -, placed after a literal --; an untracked path must additionally be a regular file (not a symlink) inside the checkout. from is a 0-based line offset into the whole patch and lines (at most 4000) the page size; a page is cut back to the nearest hunk or file boundary past its middle, so a page normally starts on @@ or diff --git; a single hunk longer than a page is cut raw and the next page continues it, so a reader carries the line counters from one page to the next. truncated says whether another page follows from end. binary is true for a change git prints no hunks for. 400 for a path that is not a relative path, 404 no_repository for a pane outside a checkout, 404 no_such_path for a path nothing in the checkout has, 504 when git takes more than five seconds.",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("paneId"),
                        query_param("worktree", "Optional exact canonical path from git/worktrees; read-only and restricted to this pane's repository"),
                        query_param("path", "The file, relative to the checkout's top level"),
                        query_param("old_path", "For a renamed or copied file, the path before, so git renders the rename rather than a new file"),
                        query_param("staged", "Absent: working tree against HEAD. true: index against HEAD. false: working tree against index"),
                        query_param("context", "Context lines per hunk, 0 to 25, default 3"),
                        query_param("from", "0-based line offset into the whole patch, default 0"),
                        query_param("lines", "Page size in patch lines, 1 to 4000, default 4000")
                    ],
                    "responses": git_diff_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/vcs/files": {
                "get": {
                    "summary": "List the files changed in the pane's git checkout: the same answer as GET /api/agent-sessions/{asid}/vcs/files, run in the checkout of the cwd the terminal backend reports for this pane. A pane with no cwd, a deleted cwd or a cwd in no checkout answers vcs: null, reason: not_a_repository. 404 unknown_pane, 400 invalid_mode, 501 git_missing, 502 git_failed, 504 git_timeout. Announced as pane_vcs_files",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("paneId"),
                        query_param("mode", "working (default) or branch, as for the agent session route")
                    ],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/vcs/file": {
                "get": {
                    "summary": "One changed file's whole unified patch in the pane's checkout: the same answer as GET /api/agent-sessions/{asid}/vcs/file. 404 unknown_pane, 404 not_a_repository, 404 unknown_path, 400 invalid_mode",
                    "parameters": [
                        path_param("sessionId"),
                        path_param("paneId"),
                        query_param("mode", "working (default) or branch, as for vcs/files"),
                        query_param("path", "Repo-relative file name, matched exactly: a file in the change list, or a tracked file"),
                        query_param("context", "Context lines per hunk, 0 to 25, default 3")
                    ],
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/vcs/discard": {
                "post": {
                    "summary": "Discard one file's uncommitted changes in the pane's checkout: the same rules and answer as POST /api/agent-sessions/{asid}/vcs/discard. data: { path, action }. 404 unknown_pane, 404 not_a_repository, 404 unknown_path, 403 path_outside_repository, 403 repository_is_home, 409 listing_truncated, 500 discard_failed, 501 git_missing, 502 git_failed, 504 git_timeout",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["path"],
                        "properties": {
                            "path": { "type": "string", "description": "Repo-relative" }
                        }
                    })),
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/approval": {
                "get": {
                    "summary": "Read whether the pane is blocked on an approval, and what it asks",
                    "description": "Agents ask for permission by drawing a numbered menu and blocking. This reads that menu off the pane's visible screen: the question, the answers, which one the cursor is on, what each answer means (allow, allow_always, deny), and the lines the agent drew around the request. data.state is pending or idle, and data.approval is null when idle. The fingerprint identifies this question with these answers; send it back on POST and an approval that changed underneath is rejected rather than answered blind. Approvals are not parts: docs/content-model.md keeps the part set closed and gives approvals a part type only in v2, so until then they ride their own endpoint and their own SSE events (approval.pending, approval.resolved).",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "responses": approval_responses()
                },
                "post": {
                    "summary": "Answer the approval the pane is blocked on",
                    "description": "Answer by option number or by decision (allow, allow_always, deny); the gateway turns it into the keystrokes that agent's menu wants, and confirms with Enter only when the same menu is still standing afterwards. 409 when the pane is not waiting, or when the pending approval is not the one the fingerprint names. Raw send-keys remains the fallback for a menu no client understands.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "description": "Give option or decision; fingerprint is optional optimistic concurrency.",
                        "properties": {
                            "option": { "type": "integer", "description": "The option number the agent printed" },
                            "decision": { "type": "string", "enum": ["allow", "allow_always", "deny"] },
                            "fingerprint": { "type": "string" }
                        }
                    })),
                    "responses": approval_responses()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/send-text": {
                "post": {
                    "summary": "Send text to a pane, as a paste or as keystrokes",
                    "description": "`mode` says how the text should reach the program in the pane, because a terminal program acts on the difference. `paste` (the default, and what this route did before the field existed) wraps the text in bracketed-paste markers where the program asked for them: a multi-line composer message then arrives as one message instead of submitting at its first newline, and an agent that rewrites an attachment path into an image reference only does so inside its paste handler. `keys` delivers the bytes a keyboard would have produced, with no markers, which is what a virtual keyboard and an editor key row need -- nvim in Normal mode executes a typed `i` and inserts a pasted one. Omit the field and nothing changes; a value this gateway does not recognise is also treated as `paste` rather than refused, so a newer app and an older gateway keep working together.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["text"],
                        "properties": {
                            "text": { "type": "string" },
                            "mode": {
                                "type": "string",
                                "enum": ["paste", "keys"],
                                "default": "paste",
                                "description": "How the text reaches the program: as a bracketed paste, or as keystrokes."
                            }
                        }
                    })),
                    "responses": ok_response()
                }
            },
            "/api/sessions/{sessionId}/panes/{paneId}/send-keys": {
                "post": {
                    "summary": "Send key names to a pane",
                    "description": "Each entry is one printable character or a key from the backend's keyboard vocabulary (planes.terminal.backends[].keyboard in /api/discovery): a base such as enter, esc, tab, backspace, space, up, home, pageup, delete or f1..f12, optionally prefixed by ctrl+, alt+ and shift+ in that order (ctrl+shift+enter, alt+left). The classic chords -- ctrl+<a-z>, ctrl+[, ctrl+], ctrl+\\, ctrl+space, shift+tab -- always work; every other modifier chord needs keyboard.extended. On tmux that is extended-keys on or always, and a chord is also refused when the program in the pane has not turned on extended keys and would receive it as a different key. Anything a backend cannot deliver is 400 key_unsupported and nothing is sent.",
                    "parameters": [path_param("sessionId"), path_param("paneId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["keys"],
                        "properties": { "keys": { "type": "array", "minItems": 1, "maxItems": 32, "items": { "type": "string" } } }
                    })),
                    "responses": send_keys_responses()
                }
            },
            "/api/agent-status": {
                "get": {
                    "summary": "Get the status of one agent",
                    "description": "Returns availability, origin, endpoint, version and stream state of the agent named by agent_id, or of the primary agent when agent_id is absent. The response carries agent_id and kind. An unknown agent_id is 400 invalid_agent; a known one that is not attached is 503 agent_unavailable.",
                    "parameters": [query_param("agent_id", "The agent to describe: opencode or deepseek. Absent, the primary agent")],
                    "responses": ok_response()
                }
            },
            "/api/agent-catalog": {
                "get": {
                    "summary": "Global catalog of AI models and agent roles",
                    "description": "Lists available LLM models and agent modes, merged across every attached agent, or for one agent with agent_id.",
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions": {
                "get": {
                    "summary": "List all active AI agent sessions",
                    "description": "Returns an array of agent sessions merged across every attached agent, or for one agent with agent_id, sorted newest updated_ms first. The default limit is 50 per agent and failing providers are skipped while another succeeds. Each session carries agent_id. An unscoped cursor is rejected before fanout; this legacy response exposes no continuation cursors. Use /api/agent-sessions/page for explicit single-provider pagination.",
                    "responses": ok_response()
                },
                "post": {
                    "summary": "Create a new AI agent session",
                    "description": "Spawns an agent conversation session with the given model, mode, agent_id and workspace directory. Absent agent_id means the primary agent. directory is absolute or starts ~ or ~/ for the gateway user's home (~user is not expanded); it must exist, and the session records it canonicalized, so ~/x and its absolute spelling are the same project. A relative path or ~user is 400 invalid_directory, a missing one 400 directory_not_found. Every other agent route that takes a directory expands ~ the same way.",
                    "requestBody": json_body(object_schema(&[("directory", "string"), ("mode", "string"), ("agent_id", "string")], &[])),
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}": {
                "get": {
                    "summary": "Get details of an AI agent session",
                    "description": "The session snapshot: info, timeline, pending permissions and forms. A text part in the timeline whose markdown embeds images by host path (![alt](src) or <img src>, the src relative to the session directory, absolute, or file://) carries image_assets: [{src, asset_id, url, mime, width?, height?}], one per src that resolves to an image file inside the session directory, with url the /api/assets/{asset_id}/content route that serves it. The text itself is never rewritten; a client swaps src for url when it renders. Web URLs, data URIs, paths outside the directory and non-images are absent from the map. The same field rides on timeline rows from /timeline, /events replay, the SSE stream and /api/ws; capabilities.message_image_assets says the gateway sends it.",
                    "parameters": [path_param("asid")],
                    "responses": ok_response()
                },
                "delete": {
                    "summary": "Delete an AI agent session",
                    "parameters": [path_param("asid")],
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/prompt": {
                "post": {
                    "summary": "Send a prompt to an AI agent session",
                    "description": "Submits one prompt to the selected session. Model and mode are session state. Computer references negotiate agent_computer_context_v1 and supply context, never credentials or execution authority. client_ref is correlation only, not an idempotency key; do not repeat a submission whose outcome is unknown.",
                    "parameters": [path_param("asid")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["text"],
                        "properties": {
                            "text": { "type": "string" },
                            "computer_ids": { "type": "array", "maxItems": 8, "items": { "type": "string", "minLength": 1, "maxLength": 256 }, "description": "Immutable machine IDs from the destination Gateway; names are display data only" },
                            "attachments": { "type": "array", "items": { "type": "string" }, "description": "Attachment references owned by this Gateway" },
                            "delivery": { "type": "string", "enum": ["steer", "queue"] },
                            "client_ref": { "type": "string", "minLength": 1, "maxLength": 128, "pattern": "^[A-Za-z0-9_-]+$", "description": "Optional submission correlation, echoed on success; not a retry or deduplication guarantee" }
                        }
                    })),
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/events": {
                "get": {
                    "summary": "Stream agent session events via Server-Sent Events",
                    "description": "Streams real-time agent execution events, thoughts, tool calls, and text deltas.",
                    "parameters": [path_param("asid")],
                    "responses": {
                        "200": { "description": "SSE stream of agent session events" }
                    }
                }
            },
            "/api/ws": {
                "get": {
                    "summary": "Agent events for many sessions over one WebSocket",
                    "description": "Upgrade to a WebSocket that carries the same agent events as the per-session SSE stream, for the sessions the client subscribes to (or all). Authenticated like the SSE stream; frames are sealed per connection on an encrypted device. The first frame is hello, carrying connection_id, protocol and generation (the gateway instance generation, see /health). See docs/agent-api.md, \"WebSocket events\". Announced as ws_events.",
                    "responses": {
                        "101": { "description": "Switched to the WebSocket protocol" },
                        "429": { "description": "too_many_connections: the gateway-wide socket cap is reached" }
                    }
                }
            },
            "/api/agent-sessions/{asid}/interrupt": {
                "post": {
                    "summary": "Interrupt active agent turn",
                    "description": "Cancels running model completion or tool execution for the session.",
                    "parameters": [path_param("asid")],
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/mode": {
                "post": {
                    "summary": "Switch the session's mode",
                    "description": "Switches the mode (persona) the session runs in, such as build or plan. The body is {\"mode\": \"build\"} or a bare \"build\".",
                    "parameters": [path_param("asid")],
                    "requestBody": json_body(object_schema(&[("mode", "string")], &["mode"])),
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/permissions/{reqId}/reply": {
                "post": {
                    "summary": "Reply to a pending agent tool execution permission request",
                    "parameters": [path_param("asid"), path_param("reqId")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["decision"],
                        "properties": {
                            "decision": { "type": "string", "enum": ["allow", "allow_always", "deny"] },
                            "message": { "type": "string" }
                        }
                    })),
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/vcs/diff": {
                "get": {
                    "summary": "Get git diff produced by this agent session. data: { files, vcs: \"git\"|null, reason: null|\"not_a_repository\", repo?: the same branch line as vcs/files (omitted outside a repository or when git cannot answer) }",
                    "parameters": [path_param("asid")],
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/vcs/files": {
                "get": {
                    "summary": "List the files changed in this agent session's git checkout, with line totals and no patches. data: { vcs: \"git\"|null, reason: null|\"not_a_repository\"|\"no_default_branch\", mode, base?, repo?: { branch: string|null (null when detached or unborn), head: string|null (7-char abbreviated, null when unborn), detached, upstream: string|null, ahead, behind (0 with no upstream) } (present whenever vcs is \"git\", for both modes), truncated, files: [{ path, old_path?, status: added|modified|deleted|renamed|untracked|copied|typechange|conflicted, additions (null when an untracked file was not counted), deletions, binary }] }. At most 2000 files. 400 invalid_mode, 501 git_missing, 502 git_failed, 504 git_timeout",
                    "parameters": [
                        path_param("asid"),
                        query_param("mode", "working (default): index and working tree against HEAD, plus untracked files. branch: everything since the merge-base with the default branch (origin/HEAD, else main, master, origin/main, origin/master: the first sharing history with HEAD), plus untracked files; base names the ref, and reason is no_default_branch when none was found. A working list also carries base when a default branch exists, so a client can offer the branch comparison up front")
                    ],
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/vcs/file": {
                "get": {
                    "summary": "One changed file's whole unified patch. data: { path, old_path?, status, additions, deletions, binary, patch, truncated }. An untracked file is an all-additions patch; a binary file has an empty patch; a tracked file with no change is status unchanged with an empty patch; truncated when the patch reached 8 MB. 404 unknown_path, 404 not_a_repository, 400 invalid_mode",
                    "parameters": [
                        path_param("asid"),
                        query_param("mode", "working (default) or branch, as for vcs/files"),
                        query_param("path", "Repo-relative file name, matched exactly (never a pattern or a directory): a file in the change list, or a tracked file"),
                        query_param("context", "Context lines per hunk, 0 to 25, default 3")
                    ],
                    "responses": ok_response()
                }
            },
            "/api/agent-sessions/{asid}/vcs/discard": {
                "post": {
                    "summary": "Discard one file's uncommitted changes. The path must be exactly one row of the working list. A tracked file is restored from HEAD in the index and working tree (action restored; a staged new file is removed, action deleted); an untracked file is deleted (action deleted), never a directory. data: { path, action }. 404 unknown_path, 403 path_outside_repository, 403 repository_is_home, 404 not_a_repository, 409 listing_truncated, 500 discard_failed, 501 git_missing, 502 git_failed, 504 git_timeout",
                    "parameters": [path_param("asid")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["path"],
                        "properties": {
                            "path": { "type": "string", "description": "Repo-relative" }
                        }
                    })),
                    "responses": ok_response()
                }
            }
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/overview"] = json!({
        "get": {
            "summary": "Repository overview: summary, local branches (up to 200), normalized remote URL/host, and worktrees. Returns is_repo: false outside a checkout rather than 404. Announced as vcs_git_ops_v1",
            "parameters": [path_param("asid")],
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/stage"] = json!({
        "post": {
            "summary": "Stage validated repo-relative paths or all changes. Announced as vcs_git_ops_v1",
            "parameters": [path_param("asid")],
            "requestBody": json_body(json!({
                "type": "object",
                "properties": {
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "all": { "type": "boolean" }
                }
            })),
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/unstage"] = json!({
        "post": {
            "summary": "Unstage validated repo-relative paths or all staged changes (including unborn HEAD). Announced as vcs_git_ops_v1",
            "parameters": [path_param("asid")],
            "requestBody": json_body(json!({
                "type": "object",
                "properties": {
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "all": { "type": "boolean" }
                }
            })),
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/checkout"] = json!({
        "post": {
            "summary": "Switch to an existing local/origin branch or check out a pull request by number. Announced as vcs_git_ops_v1 / vcs_prs_v1",
            "parameters": [path_param("asid")],
            "requestBody": json_body(json!({
                "type": "object",
                "properties": {
                    "branch": { "type": "string" },
                    "pr_number": { "type": "integer", "minimum": 1 }
                }
            })),
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/commit"] = json!({
        "post": {
            "summary": "Create a git commit (optionally staging all changes first). Announced as vcs_git_ops_v1",
            "parameters": [path_param("asid")],
            "requestBody": json_body(json!({
                "type": "object",
                "required": ["message"],
                "properties": {
                    "message": { "type": "string" },
                    "stage_all": { "type": "boolean" }
                }
            })),
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/sync"] = json!({
        "post": {
            "summary": "Run fetch (--prune), pull (--ff-only), or push (auto-setting upstream on origin when absent). Announced as vcs_git_ops_v1",
            "parameters": [path_param("asid")],
            "requestBody": json_body(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["fetch", "pull", "push"] }
                }
            })),
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/commits"] = json!({
        "get": {
            "summary": "Paginated recent commits (limit clamped 1..=50). Announced as vcs_git_ops_v1",
            "parameters": [
                path_param("asid"),
                query_param("offset", "Number of commits to skip (default 0)"),
                query_param("limit", "Commits per page, clamped 1..=50 (default 10)")
            ],
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agent-sessions/{asid}/vcs/prs"] = json!({
        "get": {
            "summary": "Paginated pull requests for the checkout's origin remote (GitHub via gh CLI, Gitea via tea CLI), with a 30s TTL cache. Announced as vcs_prs_v1",
            "parameters": [
                path_param("asid"),
                query_param("state", "open (default), closed, or all"),
                query_param("author", "all (default) or me"),
                query_param("page", "1-based page number (default 1)"),
                query_param("limit", "Items per page, clamped 1..=30 (default 10)"),
                query_param("refresh", "Bypass the 30s cache when true")
            ],
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/history"] = captured_history_path();
    spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/history/segments"] =
        captured_history_segments_path();
    spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/git/worktrees"] = git_worktrees_path();
    spec["paths"]["/api/agent-sessions/{asid}/auto-approve"] = json!({
        "get": {
            "summary": "Whether the session runs in the agent's own bypass mode",
            "description": "data: { enabled: true|false|null, native: string|null }. `native` names the agent's own control (Claude Code `bypassPermissions`, Codex `approvalPolicy=never`, ...); `enabled` is null where the agent has no session-scoped control. Discovery's `features.autoApprove` states the scope per agent.",
            "parameters": [path_param("asid")],
            "responses": ok_response()
        },
        "post": {
            "summary": "Put the session into the agent's own bypass mode, or take it back out",
            "description": "Switches the agent itself, never an App-side rule: Claude Code and Qoder `session/set_mode`, Codex a `turn/start` approval-policy and sandbox override carried by the next prompt, OpenCode a session permission rule allowing everything, T3 `thread.runtime-mode.set full-access`. Off restores the mode the session had before. `enabled: true` answers 403 `auto_approve_disabled` unless config.json sets `allow_remote_auto_approve: true`; Antigravity, Cursor and FX relaunch the session's agent process with or without their launch flag and load it again (refused while a turn runs); Pi's launch-only bypass answers 501.",
            "parameters": [path_param("asid")],
            "requestBody": json_body(object_schema(&[("enabled", "boolean")], &["enabled"])),
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agents/{agent_id}/sessions/{asid}"] = json!({
        "delete": {
            "summary": "Delete a session from its exact owning agent",
            "description": "Announced as agent_session_delete_scoped. Verify the exact session belongs to the named attached agent and delete only there, without falling back to another agent. Older gateways return 404 for this distinct route; clients must never fall back to the legacy unscoped DELETE. 400 invalid_agent or invalid_session, 503 agent_unavailable, 404 session_not_found, 409 session_changed, 502 agent_error, 501 feature_unsupported. Provider deletion removes a conversation; it does not guarantee active processes have stopped.",
            "parameters": [path_param("agent_id"), path_param("asid")],
            "responses": ok_response()
        }
    });
    spec["paths"]["/api/agents/{kind}/visibility"] = json!({ "put": {
        "summary": "Hide a session agent from the App's new-session list on every device, or set it back to automatic",
        "description": "Owner App or admin token only; a linked gateway gets 403. Body `{\"visibility\": \"auto\"|\"hidden\"}`. Written to `agent_visibility` in config.json and applied on the next discovery, without a restart. A hidden agent keeps running and its sessions stay listed; discovery reports it with `visibility: hidden` and `picker: more`.",
        "parameters": [path_param("kind")],
        "requestBody": json_body(object_schema(&[("visibility", "string")], &["visibility"])),
        "responses": ok_response()
    }});
    spec["paths"]["/api/agents/{kind}/signin-check"] = json!({ "post": {
        "summary": "Forget that opening a session last failed because the agent was not signed in",
        "description": "Owner App or admin token. Discovery then reports the agent usable again (no `signInFailedAtMs`) and the next session open asks the agent; nothing is started here. Answers `{\"kind\", \"cleared\"}`; 404 when the agent is not attached.",
        "parameters": [path_param("kind")],
        "responses": ok_response()
    }});
    if let Some(paths) = chunked_upload_paths().as_object() {
        for (path, item) in paths {
            spec["paths"][path.as_str()] = item.clone();
        }
    }
    spec["paths"]["/api/history/storage"] = json!({ "get": {
        "summary": "Which captured-history storage this Gateway runs with (memory or sqlite, from config.json at startup), whether it captures at all, and, for sqlite with capture on, what it holds, from counters the write loop keeps. Requires the admin token or a device",
        "responses": json_ok("The storage", json!({
            "type": "object",
            "required": ["storage"],
            "properties": {
                "storage": { "type": "string", "enum": ["memory", "sqlite"] },
                "capture": { "type": "boolean", "description": "history.capture: whether panes without backend scrollback are folded into captured history. Off by default; off, every pane history route answers not_captured" },
                "healthy": { "type": "boolean", "description": "sqlite only: the last write pass worked (a failing store retries on its own)" },
                "checkpoints": { "type": "integer", "description": "sqlite only: stored checkpoints, one per pane and format" },
                "wal_bytes": { "type": "integer", "description": "sqlite only: the store's WAL file, as of the last write pass" }
            }
        }))
    }});
    spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/lazygit"] = lazygit_endpoints();
    spec["paths"]["/api/sessions/{sessionId}/agents/{target}/skill"] = json!({ "post": {
        "summary": "Run one of a pane agent's skills",
        "description": "Announced as pane_skills. `skill` must be one of the names the pane's shortcuts answer lists in `skills` right now: one token matching ^[A-Za-z0-9][A-Za-z0-9._:-]*$, at most 128 bytes. `args`, optional, is one line of at most 4096 bytes without control characters. The gateway types the line the agent's own prompt runs a skill with and submits it exactly as `.../send` submits text, once; an ambiguous delivery is reported, never retried. Answers as `.../send` does. Refusals: 400 `invalid_skill` or `invalid_args`; 409 `skills_unsupported` for an agent the gateway delivers no skill to (OpenCode, unknown agents, plain shells); 404 `skill_not_found` for a name the list does not carry; a target that is not a live agent or delivery errors as `.../send`.",
        "parameters": [path_param("sessionId"), path_param("target")],
        "requestBody": json_body(object_schema(&[("skill", "string"), ("args", "string")], &["skill"])),
        "responses": ok_response()
    }});
    spec["paths"]["/api/agent-sessions/{asid}/audio-asset"] = audio_asset_endpoint();
    spec["paths"]["/api/agent-sessions/page"] = session_page_endpoint();
    for path in [
        "/api/agent-sessions/{asid}/prepare",
        "/api/agents/{agent_id}/sessions/{asid}/prepare",
    ] {
        let mut parameters = vec![path_param("asid")];
        if path.contains("{agent_id}") {
            parameters.push(path_param("agent_id"));
        }
        spec["paths"][path] = json!({"post": {
            "summary": "Prepare one explicitly selected foreground conversation",
            "description": "Requires a paired App and agent_session_resume_v1. May restore one dormant same-ID native runtime; sends no model prompt and answers no approval. Call only for actual foreground user selection/open, never a background watcher or automatic resync. Prefer the explicit agent-scoped path. Concurrent same-ID preparation is serialized by the owning adapter. Normal snapshot/window/refresh reads use the observed hook and do not activate dormant ACP/Pi children. Success is the content envelope with data.prepared=true; fetch the ordinary snapshot/catalog afterward. No request body is required.",
            "parameters": parameters,
            "responses": ok_response()
        }});
    }

    spec["paths"]["/api/agent-sessions/{asid}/timeline/earlier"] = json!({"post": {
        "summary": "Read the next older timeline batch for the session owner",
        "description": "Requires a paired App device and both agent_timeline_earlier_v1 and owning-provider features.timelineEarlier true. No body or client cursor. Load the selected snapshot first; merge rows by stable ID and (message_id, ordinal), preserving the viewport. At most 80 mapped rows. exhausted is true only on an empty adapter batch; filtering may produce an empty visible items array with exhausted false. State is provider/session scoped; serialize client pulls and do not automatically retry an ambiguously completed POST. Failed/cancelled provider reads preserve the cursor; successful explicit snapshot refresh resets the newest-tail boundary. See docs/agent-api.md.",
        "parameters": [{"name":"asid","in":"path","required":true,"schema":{"type":"string"}}],
        "responses": {
            "200": {"description":"Content envelope containing data.items and data.exhausted", "content":{"application/json":{"schema":{
                "type":"object", "required":["schema_version","capabilities","data"], "properties":{
                    "schema_version":{"const":CONTENT_SCHEMA_VERSION}, "capabilities":{"type":"object"},
                    "data":{"type":"object","required":["items","exhausted"],"properties":{
                        "items":{"type":"array","maxItems":80,"items":{"type":"object"}},
                        "exhausted":{"type":"boolean"}
                    }}
                }
            }}}},
            "401":{"description":"Missing authentication"},
            "403":{"description":"Invalid device credential or forbidden peer"},
            "404":{"description":"Session not found"},
            "501":{"description":"feature_unsupported: the owning adapter does not implement earlier timeline pages"},
            "502":{"description":"agent_error: provider or bounded history traversal failed; cursor not consumed"},
            "503":{"description":"agent_unavailable"}
        }
    }});
    spec["paths"]["/api/pty/ws"] = json!({"get": {
        "summary": "Interactive remote PTY over WebSocket",
        "description": "Upgrade to a paired-device WebSocket backed by a real pseudo-terminal running the host owner's login shell. Frames use the same per-connection E2EE sealing as /api/ws. Client sends open(cwd, cols, rows), input(base64), resize, ping, close; server sends hello, opened, output(base64), exit, pong, error. Announced as remote_pty_v1 on Unix hosts.",
        "responses": {
            "101": {"description": "Switched to the WebSocket protocol"},
            "429": {"description": "too_many_ptys: device or gateway PTY cap reached"},
            "501": {"description": "pty_unsupported: host platform does not support remote PTY"}
        }
    }});
    spec["paths"]["/api/agent-sessions/{asid}/file-asset"] = json!({"get": {
        "summary": "Resolve a local file output inside an agent session",
        "description": "Requires device authentication and agent_file_assets capability. Resolves audio, video, images, documents and binary files inside the server-owned directory. Web URLs, path escapes and symlinks outside the root are refused. Returns data.asset metadata with an opaque id.",
        "parameters": [path_param("asid"), query_param("uri", "Local file URI or path")], "responses": ok_response()
    }});
    spec["paths"]["/api/agent-sessions/{asid}/file-source"] = json!({"get": {
        "summary": "Resolve an explicit file or request a computer choice",
        "description": "Requires paired App authentication and agent_file_source_selection_v1. Uses the ordinary file-asset policy. If an absolute host reference is unavailable here, returns data.file_source {state: choose_computer, path}. This is a source choice, never a grant or a remote file probe. The selected computer authenticates its own paired caller and applies its explicit-file policy before returning bytes. Other failures retain their status.",
        "parameters": [path_param("asid"), query_param("uri", "Local file URI or path")], "responses": ok_response()
    }});
    spec["paths"]["/api/agent-images/{id}/{variant}"] = json!({"get": {
        "summary": "Read an authorized original or optional WebP derivative",
        "description": "Requires paired App authentication and agent_image_previews_v1. Registration and original canonical-file scope are rechecked even on cache hits. Legacy original/download stream authorized files in 64 KiB chunks with weak metadata ETag and single Range; these unversioned URLs do not fix content across requests. With agent_image_versions_v1, variant=version lazily returns data.asset {id,version,etag,size,mime,name,url,download_url} for a fixed original; use its returned versioned URLs and strong If-Match for multipart consistency. Existing sealed transport has a bounded collector, so large consumers still need small ranges (e.g. 8 MiB). thumbnail/preview return bounded WebP (384/1600 edge; source <=25 MiB), or 415 without replacing the original. No arbitrary path query. Private/no-store and existing pairing transport rules apply.",
        "parameters": [path_param("id"), {"in":"path", "name":"variant", "required":true, "schema":{"type":"string", "enum":["original","download","thumbnail","preview","version"]}}],
        "responses": {"200":{"description":"Original/WebP bytes, or fixed-version descriptor JSON for variant=version"},"206":{"description":"Original single byte range"},"304":{"description":"ETag matched"},"401":{"description":"Missing device authentication"},"403":{"description":"Invalid credential or forbidden peer"},"404":{"description":"Registration or authorized original unavailable"},"409":{"description":"Source/version changed during acquisition"},"415":{"description":"image_preview_unavailable: use original"},"416":{"description":"Original range not satisfiable"},"503":{"description":"Original storage unavailable"},"507":{"description":"Fixed-version copy admission full; originals preserved"}}
    }});
    spec["paths"]["/api/agent-images/{id}/{variant}/{version}"] = json!({"get": {
        "summary":"Read one fixed original content version",
        "description":"Requires agent_image_versions_v1 and paired App auth. First GET the asset's version_url (/api/agent-images/{id}/version) for data.asset {id,version,etag,size,mime,name,url,download_url}; acquisition lazily reuses an immutable original or streams/copies/hashes then atomically publishes a fixed original. Version is full SHA256; ETag is the strong quoted sha256-<hex>. Send bounded Range plus exact strong If-Match to returned URL. Verify whole AEAD reply, ETag, Content-Range/length/total; never append a 200 fallback or combine versions. Wrong/weak If-Match or weak If-Range gives 412. Old unversioned routes retain weak semantics. Original authorization fence/expiry and fixed-object identity are rechecked. No per-range full-file hashing. Additional copies use fixed original-store 1 GiB/4096-file admission, never deleting unique originals. Registrations are bounded/ephemeral; 409 requires descriptor refresh, not mixing old/new parts. Copy bytes are fixed, not a claim of an instantaneous atomic source snapshot.",
        "parameters":[path_param("id"),{"in":"path","name":"variant","required":true,"schema":{"type":"string","enum":["original","download"]}},{"in":"path","name":"version","required":true,"schema":{"type":"string","pattern":"^[a-f0-9]{64}$"}}],
        "responses":{"200":{"description":"Full fixed original; never append as a range"},"206":{"description":"Fixed original range"},"304":{"description":"Version ETag matched"},"401":{"description":"Missing auth"},"403":{"description":"Invalid credential/peer"},"404":{"description":"Original authorization unavailable"},"409":{"description":"Source/version changed or registration unavailable"},"412":{"description":"Strong version precondition failed"},"416":{"description":"Range not satisfiable"},"503":{"description":"Original storage unavailable"},"507":{"description":"Version storage admission full; sources/originals preserved"}}
    }});
    for (path, item) in tasks_fleet_mcp_paths() {
        spec["paths"][path] = item;
    }
    spec["paths"]["/api/search"] = crate::search::routes::openapi();
    spec["paths"]["/api/assets/{assetId}/download"] = json!({"get": {
        "summary": "Save one authenticated asset, including binary files",
        "description": "Requires device authentication and asset_download capability. Rechecks the indexed directory boundary. Full reads keep a 32 MiB preview budget; bounded_file_ranges supports one Range up to 1 MiB, including larger files. Pin and echo X-Muqun-File-Version; changed files return 412, invalid ranges 416. Mutable files have a weak ETag, not an immutable original. Returns attachment content disposition.",
        "parameters": [path_param("assetId")], "responses": ok_response()
    }});
    spec
}

fn task_view_schema() -> Value {
    json!({
        "type": "object",
        "required": ["task_id", "state", "kind", "goal", "summary", "exit_code", "binding", "updated_ms", "parent_task_id", "origin", "label", "requested_by", "children"],
        "properties": {
            "task_id": { "type": "string", "description": "`t_` followed by 22 URL-safe characters" },
            "state": { "$ref": "#/components/schemas/TaskState" },
            "kind": { "type": "string", "enum": ["delegation", "command"] },
            "goal": { "type": "string", "description": "The delegated goal, or the command line of a command task" },
            "summary": { "type": ["string", "null"], "description": "A delegation's result as one line of at most 240 characters: the agent's own summary when done, a hint (its last message) when idle_unconfirmed, and when failed the error the agent, provider or backend gave (never a bare word); a command's exit code and output tail" },
            "progress": { "type": "string", "description": "Only while the task is working (not paused, waiting or ended), and once something is known (task_ledger_complete): what it is doing now, one line of at most 120 characters -- a session agent's current tool call or the start of its latest message, a terminal agent's last prose line. Updates are published as task.updated at most every 2 s per task, a held-back line when the 2 s are up; kept in memory, so absent after a gateway restart until the agent moves again" },
            "exit_code": { "type": ["integer", "null"] },
            "peer_reachable": { "type": "boolean", "description": "A mirror only (binding peer): its computer answered within the last 2 minutes" },
            "peer_last_seen_ms": { "type": "integer", "description": "A mirror only: when its computer last answered; absent if it never did" },
            "reason": { "type": "string", "enum": ["peer_unlinked", "peer_lost_task", "peer_not_confirmed", "peer_unreachable"], "description": "A mirror only, made when the view is: why a failed mirror failed (peer_unlinked, peer_lost_task, peer_not_confirmed) or why an open one is stuck (peer_unreachable); the app words it, the summary stays plain prose" },
            "binding": {
                "type": "object",
                "description": "What the task runs in. `kind` is `none`, `agent_session` (with agent_id, asid), `pane` (with session_id, pane_id, tab_id; plus agent_id, the terminal agent kind, for a delegation to a terminal agent -- absent for a command), or `peer` (fleet_peers: a mirror of task remote_task_id on linked computer peer_id, whose own server id is peer_server_id; peer_name is that computer's name when the mirror was made, a display fallback; remote_task_id is empty while a create that got no answer has not found its task there yet)",
                "required": ["kind"],
                "properties": { "kind": { "type": "string", "enum": ["none", "agent_session", "pane", "peer"] } },
                "additionalProperties": true
            },
            "created_ms": { "type": "integer" },
            "updated_ms": { "type": "integer" },
            "reopened_ms": { "type": ["integer", "null"], "description": "When the same live session or pane started another user turn after finishing" },
            "reopen_count": { "type": "integer", "description": "Number of times this assignment resumed; acknowledgements apply to one finish only" },
            "client_ref": { "type": "string", "description": "The requester's own reference for the task (POST /api/tasks client_ref), when it gave one" },
            "model": { "type": "string", "description": "A terminal delegation only: the model its launch passed, else (codex) its own config's -- what GET /api/tasks/defaults answers -- else \"default\" (the agent's own)" },
            "variant": { "type": "string", "description": "A terminal delegation only: the effort that goes with model, when known" },
            "parent_task_id": { "type": ["string", "null"], "description": "The open task this one was started from, when the gateway could tell" },
            "origin": { "type": "string", "enum": ["device", "agent", "mcp", "peer"], "description": "device: POST /api/tasks; peer: POST /api/tasks by another of the owner's computers (fleet_peers); agent: started by work the gateway tracks (its agent service, or the pane of an open task); mcp: any other MCP host. Tasks stored before origins existed are mcp" },
            "label": { "type": ["string", "null"], "description": "A short title the requester gave" },
            "mentions": { "type": "array", "items": { "type": "string" }, "description": "Only when there are any: the computers the user named when opening the task, as this gateway names them, or self" },
            "requested_by": {
                "description": "The device that opened the task (origin device), or the computer (origin peer, kind gateway, named from its device record); otherwise null",
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "object",
                        "required": ["kind", "id", "name"],
                        "properties": {
                            "kind": { "type": "string", "enum": ["device", "gateway"] },
                            "id": { "type": "string" },
                            "name": { "type": "string" },
                            "server_id": { "type": "string", "description": "kind gateway: the id that computer gave for itself when it paired here, when known" }
                        }
                    }
                ]
            },
            "children": {
                "type": "object",
                "description": "Direct children, counted when the view is made. active: not finished and not waiting",
                "required": ["total", "active", "waiting", "failed"],
                "properties": {
                    "total": { "type": "integer" },
                    "active": { "type": "integer" },
                    "waiting": { "type": "integer" },
                    "failed": { "type": "integer" }
                }
            }
        }
    })
}

fn task_state_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["queued", "dispatching", "working", "waiting", "idle_unconfirmed", "done", "failed", "cancelled"],
        "description": "done, failed and cancelled are terminal. A delegation is done only on an explicit signal (task_ledger_complete: the agent's tasks.complete call or MUQUN_TASK_DONE marker, or POST /api/tasks/{id}/complete); an agent that stops without one is idle_unconfirmed, a pause whose summary is a hint"
    })
}

fn task_event_schema() -> Value {
    json!({
        "type": "object",
        "required": ["task_id", "seq", "at_ms", "from", "to", "source", "note"],
        "properties": {
            "task_id": { "type": "string" },
            "seq": { "type": "integer" },
            "at_ms": { "type": "integer" },
            "from": { "oneOf": [{ "$ref": "#/components/schemas/TaskState" }, { "type": "null" }] },
            "to": { "$ref": "#/components/schemas/TaskState" },
            "source": { "type": "string" },
            "note": { "type": ["string", "null"] }
        }
    })
}

fn json_ok(description: &str, schema: Value) -> Value {
    json!({
        "200": {
            "description": description,
            "content": { "application/json": { "schema": schema } }
        },
        "401": { "description": "Missing or invalid authorization" },
        "403": { "description": "Invalid token" }
    })
}

/// `/api/tasks*`, `/api/fleet/self`, the peer routes (`/api/peers*`,
/// `POST /api/pair/pending`, `/api/fleet/settings`) and `/api/mcp/tokens*`. The last pair is
/// mounted only while `mcp.enabled` is true (the default).
fn tasks_fleet_mcp_paths() -> Vec<(&'static str, Value)> {
    let task_view = || json!({ "$ref": "#/components/schemas/TaskView" });
    let not_found = |mut responses: Value, text: &str| {
        responses["404"] = json!({ "description": text });
        responses
    };
    let mut list_responses = json_ok(
        "Tasks, newest update first",
        json!({
            "type": "object",
            "required": ["tasks"],
            "properties": { "tasks": { "type": "array", "items": task_view() } }
        }),
    );
    list_responses["400"] = json!({ "description": "invalid_request: an unknown state name, a limit that is not a positive integer, or an empty root" });
    let mut create_responses = json_ok(
        "The new task's view, plus where to open it: the agent session (asid), or for a terminal agent the pane it runs in (pane_id). A terminal agent's task answers dispatching as soon as its pane exists, and moves to working or failed once the agent is started in the background",
        json!({
            "allOf": [task_view(), {
                "type": "object",
                "properties": {
                    "asid": { "type": ["string", "null"], "description": "Present unless the agent is a terminal agent" },
                    "pane_id": { "type": "string", "description": "Present for a terminal agent (binding.kind pane)" }
                }
            }]
        }),
    );
    create_responses["400"] = json!({ "description": "invalid_request (empty or oversized goal, oversized label, empty name), invalid_directory, directory_not_found, not_a_directory, unknown_model, invalid_mentions (too many mentions, or one naming no linked computer), terminal_unknown (session_id names no terminal session here), attachments_unsupported (attachments with a terminal agent, for another computer, or from one), invalid_attachment (a reference that is no file uploaded here; checked before anything is made)" });
    create_responses["502"] = json!({ "description": "agent_error: the agent could not start the session or take the prompt, or no pane could be made for a terminal agent" });
    create_responses["403"] = json!({ "description": "delegations_disabled: another of the owner's computers (fleet_peers) asked while this computer takes no work from other computers (fleet.accept_delegations); checked before the body. Its task otherwise opens as a device's does, with origin peer and requested_by named from its device record" });
    create_responses["503"] = json!({ "description": "agent_unavailable: the agent is not attached (a session agent is never started in a pane) or a terminal agent is not on PATH; no_terminal: no terminal session answers (or the one session_id names does not)" });
    let read_responses = not_found(
        json_ok(
            "The task and its state history, oldest first",
            json!({
                "type": "object",
                "required": ["task", "events"],
                "properties": {
                    "task": task_view(),
                    "events": { "type": "array", "items": { "$ref": "#/components/schemas/TaskEvent" } }
                }
            }),
        ),
        "task_not_found",
    );
    let cancel_responses = not_found(
        json_ok(
            "The task after the cancel; cancelling a finished task changes nothing",
            task_view(),
        ),
        "task_not_found",
    );
    let mut complete_responses = not_found(
        json_ok(
            "The task, now done; a task already done is answered as it stands",
            task_view(),
        ),
        "task_not_found",
    );
    complete_responses["400"] = json!({ "description": "invalid_request: the body is not a JSON object with an optional string summary" });
    complete_responses["409"] = json!({ "description": "task_not_confirmable: the task was not opened on a device (origin device), or it is neither idle_unconfirmed nor waiting" });
    let mut delete_responses = not_found(
        json_ok(
            "The task and its history are gone; task.deleted is published",
            json!({
                "type": "object",
                "required": ["deleted", "task_id"],
                "properties": {
                    "deleted": { "const": true },
                    "task_id": { "type": "string" }
                }
            }),
        ),
        "task_not_found",
    );
    delete_responses["403"] =
        json!({ "description": "peer_forbidden: another computer's gateway token" });
    delete_responses["409"] = json!({ "description": "task_active: the task (or a sub-task of it) is queued, dispatching, working or waiting; cancel it first" });
    let mut issue_responses = json_ok(
        "A fresh pane-bound assistant token. The token is shown only here",
        json!({
            "type": "object",
            "required": ["token", "token_id", "expires_ms", "binding"],
            "properties": {
                "token": { "type": "string" },
                "token_id": { "type": "string" },
                "expires_ms": { "type": ["integer", "null"], "description": "null for an agent token, which does not expire" },
                "binding": { "$ref": "#/components/schemas/TokenBinding" }
            }
        }),
    );
    issue_responses["400"] = json!({ "description": "invalid_request" });
    issue_responses["404"] = json!({ "description": "None of ancestor_pids is the shell of a pane the gateway manages" });
    let revoke_responses = not_found(
        json!({
            "204": { "description": "Revoked; /mcp refuses the token from the next call" },
            "401": { "description": "Missing or invalid authorization" },
            "403": { "description": "Invalid token" }
        }),
        "token_not_found",
    );
    vec![
        (
            "/api/orchestrations",
            json!({"get": {
                "summary": "List the newest 100 orchestration runs visible to paired Apps; requires agent_orchestration_preview_v1",
                "responses": {"200":{"description":"Run records; read an individual run for current execution state"},"401":{"description":"Authentication required"},"403":{"description":"App device required"}}
            },"post": {
                "summary": "Start a goal-driven coordinator using native agent and Muqun task tools; requires agent_orchestration_preview_v1",
                "requestBody": json_body(json!({"type":"object","additionalProperties":false,
                    "required":["client_ref","goal","cwd","coordinator"],
                    "properties":{
                        "client_ref":{"type":"string","description":"Required idempotency key, scoped to this device; reuse only for an identical request"},
                        "goal":{"type":"string","description":"User objective and constraints, maximum 24 KiB"},
                        "cwd":{"type":"string","description":"Existing absolute project directory"},
                        "coordinator":{"type":"string","description":"Attached native agent that supports Muqun MCP registration"},
                        "model":{"type":"string"},
                        "variant":{"type":"string"},
                        "asid":{"type":"string"},
                        "attachments":{"type":"array","items":{"type":"string"}},
                        "mode":{"type":"string"},
                        "reviewer":{"type":"object","additionalProperties":false,"required":["agent"],"properties":{
                            "agent":{"type":"string"},
                            "model":{"type":"string"},
                            "variant":{"type":"string"}
                        }},
                        "max_review_rounds":{"type":"integer","minimum":1,"maximum":5}
                    }})),
                "responses":{"200":{"description":"Run and observed task tree. dispatch_unconfirmed means delivery is not confirmed; never automatically resubmit with a new key. accepted is false: execution is not quality verification."},"400":{"description":"Invalid request or directory"},"401":{"description":"Authentication required"},"403":{"description":"App device required"},"409":{"description":"Coordinator unavailable or idempotency key reused with a different request"}}
            }}),
        ),
        (
            "/api/orchestrations/{id}",
            json!({"get": {
                "summary":"Read a run, reconcile MAO pipeline state, and return universal deliverables, quality gates, steps, and current task tree; idle runs require explicit acceptance",
                "parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],
                "responses":{"200":{"description":"Run, phase, mao_phase, round, max_review_rounds, coder, reviewer, deliverables, quality_gates, steps, tasks, truncation flag and accepted flag. A truncated tree is incomplete_observation. Follow task IDs through the existing task API for history and cancellation."},"401":{"description":"Authentication required"},"403":{"description":"App device required"},"404":{"description":"Unknown run"}}
            }}),
        ),
        (
            "/api/orchestrations/{id}/approve",
            json!({"post": {
                "summary":"Accept and close a MAO orchestration run after reviewing deliverables and quality gates",
                "parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],
                "responses":{"200":{"description":"Updated orchestration run state with mao_phase=done and accepted=true"},"401":{"description":"Authentication required"},"403":{"description":"App device required"},"404":{"description":"Unknown run"}}
            }}),
        ),
        (
            "/api/orchestrations/{id}/rework",
            json!({"post": {
                "summary":"Send feedback to the coder agent and start a new rework round in the orchestration run",
                "parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],
                "requestBody":{"required":false,"content":{"application/json":{"schema":{"type":"object","properties":{"feedback":{"type":"string"}}}}}},
                "responses":{"200":{"description":"Updated orchestration run state with mao_phase=reworking"},"401":{"description":"Authentication required"},"403":{"description":"App device required"},"404":{"description":"Unknown run"}}
            }}),
        ),
        (
            "/api/orchestrations/{id}/cancel",
            json!({"post": {
                "summary":"Cancel active coder/reviewer tasks and mark the orchestration run cancelled",
                "parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],
                "responses":{"200":{"description":"Updated orchestration run state with mao_phase=cancelled and accepted=false"},"401":{"description":"Authentication required"},"403":{"description":"App device required"},"404":{"description":"Unknown run"}}
            }}),
        ),
        (
            "/api/tasks",
            json!({ "get": {
                "summary": "List tasks. Requires the task_ledger capability and a device token",
                "parameters": [
                    query_param("state", "Comma list of task states; empty is no filter"),
                    query_param("limit", "Page size, default 50, at most 200"),
                    query_param("root", "Only this task and its descendants (task_ledger_create); an unknown id lists nothing")
                ],
                "responses": list_responses
            }, "post": {
                "summary": "Open a delegation from the device: a new agent session with the goal as its first prompt, or, for a terminal agent from the agent catalog (codex, claude, ...), a new pane running it with the goal as its first prompt (on the command line for codex and claude on tmux, else typed in). Requires the task_ledger_create capability and a device token (or, fleet_peers, another computer's gateway token); a terminal agent needs task_ledger_pane",
                "requestBody": json_body(json!({
                    "type": "object",
                    "properties": {
                        "goal": { "type": "string", "description": "At most 32 KiB; required unless kind is command" },
                        "agent_id": { "type": "string", "description": "An attached agent (opencode, ...) or a terminal agent kind from GET /api/agents/catalog (codex, claude, ...). Default: the primary agent" },
                        "cwd": { "type": "string", "description": "Absolute directory (~ expands); default: the home directory" },
                        "mode": { "type": "string", "description": "Ignored for a terminal agent" },
                        "model": { "type": "string", "description": "A model id from the agent's catalog, or provider_id/model_id. For a terminal agent, passed to its launch for this run only (codex: -c model; claude: --model where its --help lists it); 1 to 128 of A-Z a-z 0-9 . _ : / @ + -, not starting with -" },
                        "variant": { "type": "string", "description": "The model's variant (reasoning effort), applied when the session is created so the first turn uses it. Applied only together with model (ignored otherwise); must be one of the model's catalog variants when it lists any. For a terminal agent, passed to its launch (codex: -c model_reasoning_effort; claude: --effort where listed)" },
                        "kind": { "type": "string", "enum": ["delegation", "command"], "description": "command: run `command` as a command task (a visible pane, no agent) and answer with its exit_code, stdout_tail and pane_id once it ended within timeout_s; goal is then not needed. Another computer's command (exec.run with machine) runs only in a directory inside this computer's home" },
                        "command": { "type": "string", "description": "kind command: the shell command, at most 16 KiB" },
                        "timeout_s": { "type": "integer", "description": "kind command: how long the create waits for it, 1..=45 (default 30)" },
                        "computer_ids": { "type": "array", "maxItems": 8, "items": { "type": "string" }, "description": "Optional immutable computer IDs, negotiated with agent_computer_context_v1; never computer names" },
                        "attachments": { "type": "array", "items": { "type": "string" }, "maxItems": 16, "description": "Files sent with the goal, as POST /api/agent-sessions/{asid}/prompt takes them (uploaded asset references or file paths on this computer), handed to the agent with its first prompt. A session agent on this computer only: with a terminal agent or another computer it is 400 attachments_unsupported" },
                        "session_id": { "type": "string", "description": "For a terminal agent: the terminal session to start it in, by its config id (a tmux session or Herdr). Default: the first that answers. One this computer has no session for is 400 terminal_unknown" },
                        "label": { "type": "string", "description": "A short title, at most 200 characters" },
                        "client_ref": { "type": "string", "description": "The requester's own reference, 1 to 128 of A-Z, a-z, 0-9, - and _, echoed in the task's view: how another computer whose create got no answer finds the task" },
                        "mentions": { "type": "array", "items": { "type": "string" }, "maxItems": 8, "description": "The computers the user named: linked computers' names (any case) or self; more than 8, or a name that is neither, is 400 invalid_mentions. Kept on the task, never added to the goal" }
                    }
                })),
                "responses": create_responses
            }}),
        ),
        (
            "/api/tasks/defaults",
            json!({ "get": {
                "summary": "What a task the device opens would run with: default_cwd (the device's most recent task directory, null when unknown); with agent_id naming an agent that runs in a terminal pane, also model and variant -- the model/variant query values where its launch can pass them, else the agent's own (Codex's config), else model \"default\"",
                "parameters": [
                    query_param("agent_id", "An agent kind; a terminal agent adds model and variant to the answer"),
                    query_param("model", "The model the task would name"),
                    query_param("variant", "The effort the task would name")
                ],
                "responses": json_ok("Defaults", json!({
                    "type": "object",
                    "properties": {
                        "default_cwd": { "type": ["string", "null"] },
                        "model": { "type": "string" },
                        "variant": { "type": ["string", "null"] }
                    }
                }))
            }}),
        ),
        (
            "/api/tasks/{id}",
            json!({ "get": {
                "summary": "Read one task and its state history",
                "parameters": [path_param("id")],
                "responses": read_responses
            }, "delete": {
                "summary": "Delete an ended task (done, failed, cancelled or idle_unconfirmed) with its history; the agent session it was bound to is kept. Requires the task_ledger_delete capability and an app device token (or the admin token)",
                "parameters": [path_param("id")],
                "responses": delete_responses
            }}),
        ),
        (
            "/api/tasks/{id}/cancel",
            json!({ "post": {
                "summary": "Interrupt the agent or send Ctrl-C to the command",
                "parameters": [path_param("id")],
                "responses": cancel_responses
            }}),
        ),
        (
            "/api/tasks/{id}/complete",
            json!({ "post": {
                "summary": "Confirm that a delegation the device opened, paused (idle_unconfirmed) or waiting on the user, is finished: it becomes done and task.updated is published. Requires the task_ledger_complete capability and a device token",
                "parameters": [path_param("id")],
                "requestBody": {
                    "required": false,
                    "content": { "application/json": { "schema": {
                        "type": "object",
                        "properties": {
                            "summary": { "type": "string", "description": "The new summary, one line, cut to 240 characters; without it the task keeps its hint" }
                        }
                    }}}
                },
                "responses": complete_responses
            }}),
        ),
        (
            "/api/fleet/self",
            json!({ "get": {
                "summary": "This machine's capability manifest. Requires the fleet capability",
                "responses": json_ok("The manifest", json!({
                    "type": "object",
                    "required": ["machineId", "label", "hostname", "os", "arch", "gatewayVersion", "agents", "terminal", "toolchains", "tasks", "suitableFor"],
                    "properties": {
                        "machineId": { "type": "string" },
                        "label": { "type": "string" },
                        "hostname": { "type": "string" },
                        "os": { "type": "string" },
                        "arch": { "type": "string" },
                        "gatewayVersion": { "type": "string" },
                        "agents": { "type": "array", "items": { "type": "object" } },
                        "terminal": { "type": "array", "items": { "type": "object" } },
                        "toolchains": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "version", "path"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "version": { "type": ["string", "null"] },
                                    "path": { "type": ["string", "null"] }
                                }
                            }
                        },
                        "tasks": {
                            "type": "object",
                            "properties": { "active": { "type": "integer" }, "waiting": { "type": "integer" } }
                        },
                        "suitableFor": { "type": "array", "items": { "type": "string" } }
                    }
                }))
            }}),
        ),
        (
            "/api/mcp/tokens",
            json!({
                "post": {
                    "summary": "Issue an assistant token for the pane the caller runs in. Requires the admin token (the `muqun-gateway mcp token-helper` command uses it); present only while mcp.enabled is true",
                    "requestBody": json_body(json!({
                        "type": "object",
                        "oneOf": [
                            { "required": ["ancestor_pids"], "not": { "anyOf": [{ "required": ["task_id"] }, { "required": ["agent_id"] }] } },
                            { "required": ["task_id"], "not": { "anyOf": [{ "required": ["ancestor_pids"] }, { "required": ["agent_id"] }] } },
                            { "required": ["agent_id"], "not": { "anyOf": [{ "required": ["ancestor_pids"] }, { "required": ["task_id"] }] } }
                        ],
                        "properties": {
                            "ancestor_pids": { "type": "array", "items": { "type": "integer" }, "description": "The caller's own pid first, then its parent, and so on up" },
                            "task_id": { "type": "string", "description": "An eligible immutable Codex task ID; requires admin authentication" },
                            "agent_id": { "type": "string", "enum": ["codex"], "description": "Attached native Codex runtime; requires admin authentication and automatic injection enabled" },
                            "label": { "type": "string" }
                        }
                    })),
                    "responses": issue_responses
                },
                "get": {
                    "summary": "List assistant tokens, never the tokens themselves. Requires a device token",
                    "responses": json_ok("Issued tokens", json!({
                        "type": "object",
                        "required": ["tokens"],
                        "properties": { "tokens": { "type": "array", "items": {
                            "type": "object",
                            "required": ["id", "binding", "label", "issued_ms", "expires_ms", "last_used_ms", "revoked_ms"],
                            "properties": {
                                "id": { "type": "string" },
                                "binding": { "$ref": "#/components/schemas/TokenBinding" },
                                "label": { "type": "string" },
                                "issued_ms": { "type": "integer" },
                                "expires_ms": { "type": ["integer", "null"], "description": "null for an agent token, which does not expire" },
                                "last_used_ms": { "type": ["integer", "null"] },
                                "revoked_ms": { "type": ["integer", "null"] }
                            }
                        }}}
                    }))
                }
            }),
        ),
        (
            "/api/mcp/tokens/{id}",
            json!({ "delete": {
                "summary": "Revoke an assistant token. Requires a device token",
                "parameters": [path_param("id")],
                "responses": revoke_responses
            }}),
        ),
        (
            "/api/mcp/upstreams",
            json!({ "get": {
                "summary": "List Muqun's built-in MCP server status/tools/skills and external upstream MCP servers registered in Muqun's unified MCP Hub (sensitive headers/env masked). Requires a device token and mcp_hub_v1",
                "responses": ok_response()
            }}),
        ),
        (
            "/api/mcp/upstreams/{id}",
            json!({
                "put": {
                    "summary": "Create or update an external upstream MCP server in Muqun's unified MCP Hub. Requires a device token and mcp_hub_v1",
                    "parameters": [path_param("id")],
                    "responses": ok_response()
                },
                "delete": {
                    "summary": "Remove an external upstream MCP server from Muqun's unified MCP Hub. Requires a device token and mcp_hub_v1",
                    "parameters": [path_param("id")],
                    "responses": ok_response()
                }
            }),
        ),
        (
            "/api/mcp/upstreams/{id}/probe",
            json!({ "post": {
                "summary": "Connect to an upstream MCP server, refresh its cached tools/skills catalog, and return live health status. Requires a device token and mcp_hub_v1",
                "parameters": [path_param("id")],
                "responses": ok_response()
            }}),
        ),
        (
            "/api/mcp/upstreams/{id}/call",
            json!({ "post": {
                "summary": "Call a tool on an enabled upstream MCP server with ACL, timeout, size cap, and secret redaction enforcement. Requires a device token and mcp_hub_v1",
                "parameters": [path_param("id")],
                "requestBody": json_body(json!({
                    "type": "object",
                    "required": ["tool"],
                    "properties": {
                        "tool": { "type": "string", "description": "Name of the tool exposed by this upstream MCP server" },
                        "arguments": { "type": "object", "description": "Optional JSON object of tool arguments (defaults to {})", "additionalProperties": true }
                    }
                })),
                "responses": with_errors(json_ok("Tool call result", json!({
                    "type": "object",
                    "required": ["ok", "data"],
                    "properties": {
                        "ok": { "type": "boolean" },
                        "data": {
                            "type": "object",
                            "required": ["upstream", "tool", "result", "redacted", "duration_ms"],
                            "properties": {
                                "upstream": { "type": "string" },
                                "tool": { "type": "string" },
                                "result": {},
                                "redacted": { "type": "boolean" },
                                "duration_ms": { "type": "integer" }
                            }
                        }
                    }
                })), &[
                    ("400", "invalid_request, invalid_tool, invalid_arguments"),
                    ("403", "upstream_disabled, scope_denied, tool_denied"),
                    ("404", "upstream_not_found"),
                    ("502", "upstream_call_failed"),
                    ("504", "upstream_timeout"),
                ])
            }}),
        ),
        (
            "/api/pair/pending",
            json!({ "post": {
                "summary": "Mint a pairing code on the owner's behalf for a device not in front of this computer: another gateway being linked (kind gateway). Requires the admin token or an app device; another gateway's token is refused (peer_forbidden). Requires the fleet_peers capability",
                "requestBody": json_body(json!({
                    "type": "object",
                    "required": ["device_name"],
                    "properties": {
                        "device_name": { "type": "string", "description": "At most 80 characters, no control characters" },
                        "kind": { "type": "string", "enum": ["gateway"], "description": "Must be gateway; an app pairs in front of the screen" },
                        "server_id": { "type": "string", "description": "kind gateway: the claiming gateway's own server id, kept on its device record so DELETE /api/peers/{id} on this computer can revoke it; never used to replace or evict a device" }
                    }
                })),
                "responses": with_errors(json_ok("What POST /api/pair/claim takes", json!({
                    "type": "object",
                    "required": ["request_id", "code", "expires_in_ms"],
                    "properties": {
                        "request_id": { "type": "string" },
                        "code": { "type": "string" },
                        "expires_in_ms": { "type": "integer", "description": "60000: a minted code lives one minute (a pairing a device asks for itself, POST /api/pair/request, lives five: 300000)" }
                    }
                })), &[
                    ("400", "invalid_request, invalid_device_name"),
                    ("409", "pairing_in_progress: another pairing is pending (a minted code lives a minute only: then it is neither shown nor claimable)"),
                    ("429", "pairing_rate_limited"),
                ])
            }}),
        ),
        (
            "/api/pair/pending/{request_id}",
            json!({ "delete": {
                "summary": "Take back a code minted with POST /api/pair/pending (the link attempt failed), freeing the pending slot. Only the device token (or the admin token) that minted it; another gateway's token is refused (peer_forbidden)",
                "parameters": [path_param("request_id")],
                "responses": with_errors(json_ok("Cancelled", json!({
                    "type": "object",
                    "required": ["cancelled"],
                    "properties": { "cancelled": { "type": "boolean" } }
                })), &[
                    ("404", "pairing_not_found: no code of this caller's with that request_id is pending"),
                ])
            }}),
        ),
        (
            "/api/peers",
            json!({
                "get": {
                    "summary": "The accept switch and this computer's linked gateways; a peer not heard from for a minute is pinged first. Requires the fleet_peers capability and the admin token or an app device",
                    "responses": json_ok("Peers", json!({
                        "type": "object",
                        "required": ["accept_delegations", "peers"],
                        "properties": {
                            "accept_delegations": { "type": "boolean" },
                            "peers": { "type": "array", "items": peer_view() }
                        }
                    }))
                },
                "post": {
                    "summary": "Pair this gateway with the one at url through a code minted there (POST /api/pair/pending), and remember it as name",
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["url", "name", "request_id", "code"],
                        "properties": {
                            "url": { "type": "string", "description": "http:// or https://, at most 512 bytes; the address the phone uses for it" },
                            "name": { "type": "string" },
                            "request_id": { "type": "string" },
                            "code": { "type": "string" }
                        }
                    })),
                    "responses": with_errors(json_ok("The new peer", peer_view()), &[
                        ("400", "invalid_request; peer_is_self: the url is this gateway"),
                        ("409", "name_conflict: name is this computer's own (checked before the claim, so the code stays good). peer_refused: the other gateway refused the code; error.reason is pairing_code_expired, invalid_pairing_code, pairing_not_requested, invalid_token or refused. peer_name_taken: another peer has that name. peer_conflict: a peer giving the same id is already linked (remove it first)"),
                        ("502", "peer_unreachable: nothing answered at url"),
                    ])
                }
            }),
        ),
        (
            "/api/peers/{id}",
            json!({
                "patch": {
                    "summary": "Rename a linked gateway and/or change the address it is reached at; a new url is proven with one call carrying the link's token before it is kept",
                    "parameters": [path_param("id")],
                    "requestBody": json_body(json!({
                        "type": "object",
                        "minProperties": 1,
                        "properties": {
                            "name": { "type": "string" },
                            "url": { "type": "string", "description": "http:// or https://, at most 512 bytes" }
                        }
                    })),
                    "responses": with_errors(json_ok("The changed peer", peer_view()), &[
                        ("400", "invalid_request"),
                        ("404", "peer_not_found"),
                        ("409", "peer_name_taken: another peer has that name. name_conflict: this computer's own name. peer_refused: what answers at the new url does not know this link (error.reason)"),
                        ("502", "peer_unreachable: nothing answered at the new url"),
                    ])
                },
                "delete": {
                    "summary": "Unlink a gateway: forget it here, ask it to revoke this gateway's token, and revoke the gateway devices here that paired as its server_id. Each revoke is best effort and runs whatever the other did. The admin token or an app device only",
                    "parameters": [path_param("id")],
                    "responses": {
                        "200": { "description": "Unlinked", "content": { "application/json": { "schema": {
                            "type": "object",
                            "required": ["remote_revoked", "counterpart_found", "counterpart_revoked"],
                            "properties": {
                                "remote_revoked": { "type": "boolean", "description": "The peer confirmed it revoked this gateway's token" },
                                "counterpart_found": { "type": "boolean", "description": "A gateway device here paired as the peer's server_id" },
                                "counterpart_revoked": { "type": "boolean", "description": "A gateway device here that paired as the peer's server_id was found and revoked" }
                            }
                        } } } },
                        "401": { "description": "Missing or invalid authorization" },
                        "403": { "description": "Invalid token, or peer_forbidden" },
                        "404": { "description": "peer_not_found" }
                    }
                }
            }),
        ),
        (
            "/api/fleet/settings",
            json!({
                "get": {
                    "summary": "Read the accept switch: whether linked gateways may open tasks here. Requires the fleet_peers capability and the admin token or an app device",
                    "responses": json_ok("The switch as it currently stands", json!({
                        "type": "object",
                        "required": ["accept_delegations"],
                        "properties": { "accept_delegations": { "type": "boolean" } }
                    }))
                },
                "put": {
                    "summary": "The accept switch: whether linked gateways may open tasks here. Written to config.json (fleet.accept_delegations). Requires the fleet_peers capability and the admin token or an app device",
                    "requestBody": json_body(json!({
                        "type": "object",
                        "required": ["accept_delegations"],
                        "properties": { "accept_delegations": { "type": "boolean" } }
                    })),
                    "responses": with_errors(json_ok("The switch as it now stands", json!({
                        "type": "object",
                        "required": ["accept_delegations"],
                        "properties": { "accept_delegations": { "type": "boolean" } }
                    })), &[("400", "invalid_request")])
                }
            }),
        ),
        (
            "/api/system/update",
            json!({
                "get": {
                    "summary": "Inspect gateway self-update preflight status, latest channel version, and live busy activity. Requires remote_gateway_update_v1 and the admin token or an app device",
                    "parameters": [
                        query_param("channel", "Optional release channel override: stable or preview")
                    ],
                    "responses": {
                        "200": { "description": "Preflight and update availability", "content": { "application/json": { "schema": {
                            "type": "object",
                            "required": [
                                "current_version",
                                "latest_version",
                                "update_available",
                                "channel",
                                "can_self_update",
                                "can_restart",
                                "blocker_reason",
                                "release_url",
                                "check_error",
                                "active_tasks",
                                "active_pty_sessions"
                            ],
                            "properties": {
                                "current_version": { "type": "string" },
                                "latest_version": { "type": ["string", "null"] },
                                "update_available": { "type": "boolean" },
                                "channel": { "type": "string", "enum": ["stable", "preview"] },
                                "can_self_update": { "type": "boolean" },
                                "can_restart": { "type": "boolean" },
                                "blocker_reason": { "type": ["string", "null"] },
                                "release_url": { "type": ["string", "null"] },
                                "check_error": { "type": ["string", "null"] },
                                "active_tasks": { "type": "integer" },
                                "active_pty_sessions": { "type": "integer" }
                            }
                        } } } },
                        "400": json_error_response("invalid_channel", false),
                        "401": { "description": "Missing or invalid authorization" },
                        "403": { "description": "Invalid token or peer_forbidden" }
                    }
                },
                "post": {
                    "summary": "Start a detached gateway self-update after verifying preflight and busy confirmation. Requires remote_gateway_update_v1 and the admin token or an app device",
                    "requestBody": {
                        "required": false,
                        "content": { "application/json": { "schema": {
                            "type": "object",
                            "properties": {
                                "channel": { "type": "string", "enum": ["stable", "preview"] },
                                "confirm_busy": { "type": "boolean" }
                            }
                        } } }
                    },
                    "responses": {
                        "200": { "description": "Already up to date", "content": { "application/json": { "schema": {
                            "type": "object",
                            "required": ["accepted", "status", "current_version", "latest_version", "channel"],
                            "properties": {
                                "accepted": { "type": "boolean" },
                                "status": { "type": "string", "const": "up_to_date" },
                                "current_version": { "type": "string" },
                                "latest_version": { "type": ["string", "null"] },
                                "channel": { "type": "string", "enum": ["stable", "preview"] }
                            }
                        } } } },
                        "202": { "description": "Detached self-update scheduled", "content": { "application/json": { "schema": {
                            "type": "object",
                            "required": ["accepted", "status", "current_version", "target_version", "channel"],
                            "properties": {
                                "accepted": { "type": "boolean" },
                                "status": { "type": "string", "const": "updating" },
                                "current_version": { "type": "string" },
                                "target_version": { "type": ["string", "null"] },
                                "channel": { "type": "string", "enum": ["stable", "preview"] }
                            }
                        } } } },
                        "400": json_error_response("invalid_channel or invalid_request", false),
                        "401": { "description": "Missing or invalid authorization" },
                        "403": { "description": "Invalid token or peer_forbidden" },
                        "409": json_error_response("preflight_failed, operation_in_progress, or busy (can_confirm indicates whether confirm_busy retries)", true)
                    }
                }
            }),
        ),
        (
            "/api/system/restart",
            json!({
                "post": {
                    "summary": "Start a detached gateway restart after verifying lifecycle preflight and busy confirmation. Requires remote_gateway_update_v1 and the admin token or an app device",
                    "requestBody": {
                        "required": false,
                        "content": { "application/json": { "schema": {
                            "type": "object",
                            "properties": {
                                "confirm_busy": { "type": "boolean" }
                            }
                        } } }
                    },
                    "responses": {
                        "202": { "description": "Detached restart scheduled", "content": { "application/json": { "schema": {
                            "type": "object",
                            "required": ["accepted", "status"],
                            "properties": {
                                "accepted": { "type": "boolean" },
                                "status": { "type": "string", "const": "restarting" }
                            }
                        } } } },
                        "400": json_error_response("invalid_request", false),
                        "401": { "description": "Missing or invalid authorization" },
                        "403": { "description": "Invalid token or peer_forbidden" },
                        "409": json_error_response("preflight_failed, operation_in_progress, or busy (can_confirm indicates whether confirm_busy retries)", true)
                    }
                }
            }),
        ),
    ]
}

fn json_error_response(description: &str, include_busy_counts: bool) -> Value {
    let mut properties = json!({
        "error": { "type": "string" },
        "message": { "type": "string" },
        "can_confirm": { "type": "boolean" }
    });
    if include_busy_counts {
        properties["active_tasks"] = json!({ "type": "integer" });
        properties["active_pty_sessions"] = json!({ "type": "integer" });
    }
    json!({
        "description": description,
        "content": {
            "application/json": {
                "schema": {
                    "type": "object",
                    "required": ["error", "message", "can_confirm"],
                    "properties": properties
                }
            }
        }
    })
}

/// `responses` plus the named error statuses.
fn with_errors(mut responses: Value, errors: &[(&str, &str)]) -> Value {
    for (status, description) in errors {
        responses[*status] = json!({ "description": description });
    }
    responses
}

/// A linked gateway as `/api/peers*` answers it: never its token.
fn peer_view() -> Value {
    json!({
        "type": "object",
        "required": ["peer_id", "server_id", "name", "url", "reachable", "last_seen_ms"],
        "properties": {
            "peer_id": { "type": "string", "description": "This gateway's own id for the link" },
            "server_id": { "type": "string", "description": "The id the other gateway gave for itself; display data, never a key" },
            "name": { "type": "string" },
            "url": { "type": "string" },
            "reachable": { "type": "boolean", "description": "It answered within the last 2 minutes, and no call since failed to reach it (a closed task socket or a failed call reads unreachable at once)" },
            "last_seen_ms": { "type": ["integer", "null"] },
            "unauthorized": { "type": "boolean", "description": "Present (true) when it no longer takes this gateway's token: link it again; a link for the same computer or name replaces it" }
        }
    })
}

fn audio_asset_endpoint() -> Value {
    json!({
        "get": {
            "summary": "Resolve an audio tool output inside the agent session directory",
            "description": "Requires device authentication and agent_audio_assets capability. Resolves a relative, absolute or file:// URI inside the server-owned session directory, verifies audio bytes and returns data.asset metadata with an opaque id. GET /api/assets/{id}/content rechecks containment, requires authentication and limits content to 10 MiB. Web URIs, non-audio files and paths outside the directory return 404. Video is not supported.",
            "parameters": [path_param("asid"), query_param("uri", "Audio file URI or path")],
            "responses": ok_response()
        }
    })
}

fn task_steps_schema() -> Value {
    json!({
        "type": "array",
        "description": "What happened, in order: worktree, workspace, agent, prompt, and rollback if one was needed. Present on success and on a partial run alike, so a client never has to guess how far a request got.",
        "items": {
            "type": "object",
            "required": ["step", "status"],
            "properties": {
                "step": { "type": "string", "enum": ["worktree", "workspace", "agent", "prompt", "rollback"] },
                "status": { "type": "string", "enum": ["ok", "skipped", "failed", "rolled_back"] },
                "detail": { "type": "object" },
                "reason": { "type": "string" },
                "error": object_schema(&[("code", "string"), ("message", "string")], &["code", "message"])
            }
        }
    })
}

fn task_result_schema() -> Value {
    json!({
        "type": "object",
        "required": ["workspace_id", "pane_id", "agent", "agent_started", "prompt_submitted", "steps"],
        "properties": {
            "workspace_id": { "type": "string" },
            "pane_id": { "type": "string", "description": "Where the agent runs; also the target for the agent endpoints" },
            "worktree_path": { "type": ["string", "null"], "description": "Absent when no branch_name was given" },
            "branch": { "type": ["string", "null"] },
            "agent": { "type": "string" },
            "reused_worktree": { "type": "boolean", "description": "True when the branch already had a checkout, which is what makes a retry safe" },
            "agent_started": { "type": "boolean" },
            "agent_instance_id": { "type": ["string", "null"], "description": "Opaque identity of the ready agent conversation. Never correlate assignment history by pane id alone." },
            "prompt_submitted": { "type": "boolean" },
            "steps": task_steps_schema()
        }
    })
}

fn task_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Every step succeeded",
        "content": { "application/json": { "schema": task_result_schema() } }
    });
    responses["207"] = json!({
        "description": "Somewhere to work was created, but a later step failed -- the agent did not come up, or the prompt did not land. The body is the same shape as a 200; the failed step names what went wrong. Nothing is rolled back here: the checkout and pane are usable.",
        "content": { "application/json": { "schema": task_result_schema() } }
    });
    responses["400"] = json!({
        "description": "Unknown agent kind, malformed branch name, repo_path that is not a git checkout, or Herdr refusing the request. Nothing was created; a worktree this request made and could not attach a workspace to is removed again."
    });
    responses["403"] =
        json!({ "description": "repo_path is not inside a workspace this session has open" });
    responses["404"] = json!({ "description": "Unknown session" });
    responses["502"] = json!({ "description": "Herdr is unavailable, or answered without the fields its schema promises" });
    responses
}

fn agents_catalog_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Agent kinds, sorted, with PATH availability",
        "content": { "application/json": { "schema": json!({
            "type": "object",
            "required": ["agents", "default_startup_timeout_ms"],
            "properties": {
                "agents": { "type": "array", "items": json!({
                    "type": "object",
                    "required": ["kind", "command", "available", "source"],
                    "properties": {
                        "kind": { "type": "string" },
                        "command": { "type": "string" },
                        "available": { "type": "boolean" },
                        "path": { "type": ["string", "null"] },
                        "source": { "type": "string", "enum": ["builtin", "config"] }
                    }
                }) },
                "default_startup_timeout_ms": { "type": "integer" }
            }
        }) } }
    });
    responses
}

fn send_keys_responses() -> Value {
    let mut responses = ok_response();
    responses["400"] = json!({
        "description": "invalid_keys when the list is empty or longer than 32; key_unsupported, naming the key, when this backend cannot deliver it -- on tmux the message names the fix (tmux set -s extended-keys on)"
    });
    responses
}

fn keyboard_schema() -> Value {
    json!({
        "type": "object",
        "description": "Key names send-keys delivers on this backend. Absent while the backend is unreachable and from older gateways.",
        "required": ["version", "bases", "modifiers", "extended"],
        "properties": {
            "version": { "type": "integer", "const": 1 },
            "bases": { "type": "array", "items": { "type": "string" }, "description": "Named keys deliverable on their own: enter, esc, tab, backspace, space, up, down, left, right, home, end, pageup, pagedown, insert, delete, f1..f12. herdr delivers home/end/pageup/pagedown/insert/delete as typed vt220/xterm bytes, since its own key names lack them" },
            "modifiers": { "type": "array", "items": { "type": "string", "enum": ["ctrl", "alt", "shift"] } },
            "extended": { "type": "boolean", "description": "Whether modifier + special-key chords beyond the classic set reach the pane" }
        }
    })
}

fn capabilities_discovery_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Terminal and Agents dual-plane capabilities discovery",
        "content": { "application/json": { "schema": json!({
            "type": "object",
            "required": ["serverVersion", "protocolVersion", "planes", "capabilities"],
            "properties": {
                "serverVersion": { "type": "string", "description": "Gateway binary semver" },
                "protocolVersion": { "type": "string", "description": "Protocol revision date (e.g. 2026-09-28)" },
                "generation": { "type": "string", "description": GENERATION_DOC },
                "planes": {
                    "type": "object",
                    "required": ["terminal", "agents"],
                    "properties": {
                        "terminal": {
                            "type": "object",
                            "required": ["supported", "activeBackend", "availableBackends", "features"],
                            "properties": {
                                "supported": { "type": "boolean", "description": "Whether any terminal multiplexer is available" },
                                "activeBackend": { "type": ["string", "null"], "description": "Currently active multiplexer backend (tmux, herdr, conpty)" },
                                "availableBackends": { "type": "array", "items": { "type": "string" } },
                                "backends": { "type": "array", "items": {
                                    "type": "object",
                                    "properties": {
                                        "sessionId": { "type": "string" },
                                        "label": { "type": "string" },
                                        "kind": { "type": "string" },
                                        "connected": { "type": "boolean" },
                                        "version": { "type": "string" },
                                        "capabilities": { "type": "array", "items": { "type": "string" } },
                                        "keyboard": keyboard_schema(),
                                        "features": {
                                            "type": "object",
                                            "properties": {
                                                "pagedHistory": { "type": "boolean", "description": "Whether older terminal history can be pulled (pull-to-load-more): by range where rangeReads is true, otherwise by re-reading a longer tail (lines=N). true on a connected tmux or herdr backend; false on a disconnected backend. Absent from gateways that predate it. Separate from Gateway capturedHistory." },
                                                "rangeReads": { "type": "boolean", "description": "Whether ranged recent-unwrapped reads (start/end on the pane output route) are served. true on a connected tmux backend; false on herdr, whose pane.read takes no range, and on a disconnected backend. Absent from gateways that predate it." }
                                            }
                                        }
                                    }
                                } },
                                "degradedReason": { "type": ["string", "null"], "description": "Reason terminal plane is unavailable if supported is false" },
                                "features": {
                                    "type": "object",
                                    "properties": {
                                        "capturedHistory": { "type": "boolean", "description": "Build-wide Gateway-captured frozen history API, independent of native pagedHistory. Does not promise captured rows for every pane." },
                                        "sessionList": { "type": "boolean" },
                                        "splitPanes": { "type": "boolean" },
                                        "resize": { "type": "boolean" },
                                        "mouseReporting": { "type": "boolean" },
                                        "broadcast": { "type": "boolean" }
                                    }
                                }
                            }
                        },
                        "agents": agents_plane_schema(),
                        "ssh": {
                            "type": "object",
                            "properties": {
                                "supported": { "type": "boolean", "description": "Whether SSH plane is available" },
                                "tunnelSupported": { "type": "boolean", "description": "Whether SSH gateway tunnels are supported" },
                                "pushTokenSupported": { "type": "boolean", "description": "Whether push token registration is supported" }
                            }
                        }
                    }
                },
                "capabilities": {
                    "type": "array",
                    "items": { "type": "string" }
                }
            }
        }) } }
    });
    responses
}

/// What `generation` means, wherever it appears.
const GENERATION_DOC: &str = "The gateway instance generation: an opaque string minted once at process start and unchanged until the process exits. Compare it for equality only. Rows read under a different generation came from a gateway whose in-memory scrollback has since started over, so a client drops them instead of merging new reads under them.";

fn captured_history_path() -> Value {
    json!({ "get": {
        "summary": "Page bounded Gateway-captured historical rows",
        "description": "Requires pane_captured_history. Legacy single historical prefix of already-observed recent-unwrapped rows, not all sealed segments; excludes the mutable screen and never seeds from native backlog. Memory storage is default; optional SQLite checkpoints require verified identity. ANSI/text captures are independent. First page is newest; prepend older pages, each internally oldest-to-newest. Snapshots last 60 seconds from creation. This is not a complete archive and has no native range coordinates. See docs/captured-history.md for retention and reset semantics. Existing output routes are unchanged.",
        "parameters": [
            path_param("sessionId"), path_param("paneId"),
            { "name": "limit", "in": "query", "schema": { "type": "integer", "minimum": 1, "maximum": 500, "default": 200 }, "description": "Maximum rows per page; keep fixed throughout traversal. Raw row bytes plus newline allowances are capped at 256 KiB." },
            query_param("before", "Opaque server-held cursor. Bound to authenticated device, session, pane, format, source, limit and generation. Not a credential."),
            { "name": "format", "in": "query", "schema": { "type": "string", "enum": ["text", "ansi"], "default": "text" } },
            { "name": "source", "in": "query", "schema": { "type": "string", "enum": ["recent-unwrapped"], "default": "recent-unwrapped" } }
        ],
        "responses": captured_history_responses()
    } })
}

fn captured_history_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Versioned captured-history page; empty not_captured is a successful answer, not a backend error",
        "content": { "application/json": { "schema": {
            "type": "object", "required": ["schema_version", "capabilities", "data"],
            "properties": {
                "schema_version": { "type": "string", "const": CONTENT_SCHEMA_VERSION },
                "capabilities": { "type": "object" },
                "data": {
                    "type": "object",
                    "required": ["session_id", "pane_id", "generation", "source", "read_source", "format", "availability", "snapshot_id", "capture_epoch", "rows", "row_count", "has_more", "next_before", "order", "includes_live_viewport", "complete_archive"],
                    "properties": {
                        "session_id": { "type": "string" }, "pane_id": { "type": "string" },
                        "generation": { "type": "string", "description": GENERATION_DOC },
                        "source": { "const": "gateway-captured" }, "read_source": { "const": "recent-unwrapped" },
                        "format": { "enum": ["text", "ansi"] }, "availability": { "enum": ["captured", "not_captured"] },
                        "snapshot_id": { "type": ["string", "null"] }, "capture_epoch": { "type": ["string", "null"] },
                        "rows": { "type": "array", "maxItems": 500, "items": { "type": "string" } },
                        "row_count": { "type": "integer", "minimum": 0, "maximum": 500 },
                        "has_more": { "type": "boolean" }, "next_before": { "type": ["string", "null"], "maxLength": 65 },
                        "order": { "const": "oldest-to-newest" }, "includes_live_viewport": { "const": false }, "complete_archive": { "const": false }
                    }
                }
            }
        } } }
    });
    for (status, description) in [
        ("400", "Invalid query, identity, limit, source, format or cursor syntax"),
        ("404", "Session or first-page pane not found"),
        ("409", "history_cursor_mismatch: request shape/device/generation mismatch; restart without before"),
        ("410", "history_cursor_gone: expired/evicted/reset/unknown cursor or vanished pane; restart without before"),
        ("413", "history_snapshot_too_large: snapshot/row byte cap exceeded; no partial rows served"),
        ("503", "history_storage_unavailable: storage failed; no empty success is substituted"),
    ] {
        responses[status] = json!({ "description": description });
    }
    responses
}

fn captured_history_segments_path() -> Value {
    let mut path = captured_history_path();
    path["get"]["summary"] = json!("Page bounded Gateway-captured history segments");
    path["get"]["description"] = json!("Requires pane_captured_history_segments_v1 (memory or SQLite). First page contains the newest retained historical rows; older pages can span segments. Blocks and rows are oldest-to-newest within each page; limit bounds total rows, not blocks. Segment IDs are stable across pages. Boundaries are metadata, never separator rows; no cross-segment deduplication, live viewport or native backlog stitching. Distinct endpoint-bound snapshots expire 60 seconds from creation. This is sampled retained history, not a complete archive. Legacy /history remains a single prefix. See docs/captured-history.md.");
    let mut responses = captured_history_responses();
    responses["200"]["description"] =
        json!("Versioned segment page; empty not_captured is a successful answer");
    let data = &mut responses["200"]["content"]["application/json"]["schema"]["properties"]["data"];
    let required = data["required"].as_array_mut().unwrap();
    required.retain(|field| field != "capture_epoch" && field != "rows");
    required.push(json!("segments"));
    let properties = data["properties"].as_object_mut().unwrap();
    properties.remove("capture_epoch");
    properties.remove("rows");
    properties.insert("segments".into(), json!({
        "type": "array", "maxItems": 64,
        "items": {
            "type": "object",
            "required": ["segment_id", "started_at_ms", "sealed_at_ms", "boundary_reason", "rows"],
            "properties": {
                "segment_id": { "type": "string" },
                "started_at_ms": { "type": "integer", "minimum": 0 },
                "sealed_at_ms": { "type": ["integer", "null"], "minimum": 0 },
                "boundary_reason": { "type": "string", "enum": ["observation-start", "gateway-restart", "capture-policy-change", "resize", "editor-change", "capture-reset"] },
                "rows": { "type": "array", "maxItems": 500, "items": { "type": "string" } }
            }
        }
    }));
    path["get"]["responses"] = responses;
    path
}

/// `GET .../output`: Herdr's `pane_read` result shape, plus the generation.
fn pane_read_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "The pane's text",
        "content": { "application/json": { "schema": {
            "type": "object",
            "required": ["result"],
            "properties": {
                "result": {
                    "type": "object",
                    "required": ["type", "read"],
                    "properties": {
                        "type": { "type": "string", "const": "pane_read" },
                        "read": {
                            "type": "object",
                            "required": ["output", "generation"],
                            "properties": {
                                "output": { "type": "string" },
                                "revision": { "type": ["integer", "null"] },
                                "range": object_schema(&[("start", "integer"), ("end", "integer"), ("total", "integer")], &["start", "end", "total"]),
                                "generation": { "type": "string", "description": GENERATION_DOC }
                            }
                        }
                    }
                }
            }
        } } }
    });
    responses
}

fn simple_endpoint(summary: &str) -> Value {
    json!({
        "summary": summary,
        "responses": ok_response()
    })
}

/// What a client can rely on from a pane's geometry, and what it cannot.
///
/// Written once and attached to both pane routes, because a reader who finds
/// `width: null` on one of them needs the same explanation on the other.
const PANE_GEOMETRY_DOC: &str = "Geometry fields are optional and differ by backend, so a client has to cope with `null` on any of them. tmux reports `width`, `height`, `alternate_on`, `cursor_x` and `cursor_y` for every pane. herdr reports `height` (its `scroll.viewport_rows`, which is the pane's real row count) and nothing else: its socket API has no pane width, no alternate-screen flag and no cursor position at protocol 20, so those four arrive `null` and a client that needs columns must still measure them from the text it reads. `cursor_x` and `cursor_y` are zero-based, column then row, from the top left of the viewport rather than of the scrollback.";

/// The geometry half of a pane, for the two routes that answer with panes.
/// Not the whole pane -- only the fields whose nullability a client has to
/// dispatch on.
fn pane_geometry_response() -> Value {
    json!({
        "200": {
            "description": "OK",
            "content": { "application/json": { "schema": {
                "type": "object",
                "properties": { "result": { "type": "object", "properties": { "panes": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "pane_id": { "type": "string" },
                            "width": { "type": ["integer", "null"], "description": "Columns. Null on herdr." },
                            "height": { "type": ["integer", "null"], "description": "Rows." },
                            "cursor_x": { "type": ["integer", "null"], "description": "Zero-based cursor column. Null where the backend has no cursor to report." },
                            "cursor_y": { "type": ["integer", "null"], "description": "Zero-based cursor row." },
                            "scroll": { "type": "object", "properties": {
                                "viewport_rows": { "type": ["integer", "null"] },
                                "max_offset_from_bottom": { "type": ["integer", "null"] },
                                "alternate_on": { "type": ["boolean", "null"], "description": "Whether the pane's program owns an alternate screen. Null on herdr." }
                            } }
                        },
                        "required": ["pane_id"]
                    }
                } } } }
            } } }
        }
    })
}

fn session_endpoint(summary: &str) -> Value {
    json!({
        "summary": summary,
        "parameters": [path_param("sessionId")],
        "responses": ok_response()
    })
}

fn resource_endpoint(summary: &str, resource_param: &str) -> Value {
    json!({
        "summary": summary,
        "parameters": [path_param("sessionId"), path_param(resource_param)],
        "responses": ok_response()
    })
}

/// The chunked upload routes, kept out of the big literal above so it stays
/// under the macro recursion limit.
fn chunked_upload_paths() -> Value {
    json!({
            "/api/uploads/chunked": {
                "post": {
                    "summary": "Open a chunked upload for a file too big for one request",
                    "description": "JSON `{name, size, mime?}`; answers `{uploadId, chunkBytes}`. Refused with 413 when `size` is over the ceiling of its claimed kind (a video, by `mime` or file extension: 1 GiB; anything else 25 MiB). A device may have `uploads.chunked.maxConcurrentPerDevice` uploads open; past it 429. Then `PUT` each chunk, `POST …/complete`.",
                    "requestBody": json_body(object_schema(&[("name", "string"), ("size", "integer"), ("mime", "string")], &["name", "size"])),
                    "responses": ok_response()
                }
            },
            "/api/uploads/chunked/{uploadId}": {
                "delete": {
                    "summary": "Abort a chunked upload and delete its partial file",
                    "description": "Idle uploads are also dropped after 30 minutes. Another device's upload is a 404.",
                    "parameters": [path_param("uploadId")],
                    "responses": ok_response()
                }
            },
            "/api/uploads/chunked/{uploadId}/{index}": {
                "put": {
                    "summary": "Send one chunk of a chunked upload",
                    "description": "Raw bytes (`application/octet-stream`), at most `chunkBytes` (8 MiB), `index` from 0, in order. Re-sending the last chunk with the same bytes is answered again; any other out-of-order index is 409 `chunk_out_of_order`; more bytes than the upload declared is 413. Answers `{uploadId, index, received, size}`.",
                    "parameters": [path_param("uploadId"), path_param("index")],
                    "requestBody": {
                        "required": true,
                        "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } }
                    },
                    "responses": ok_response()
                }
            },
            "/api/uploads/chunked/{uploadId}/complete": {
                "post": {
                    "summary": "Finish a chunked upload: sniff the content and store it",
                    "description": "The same content rules and the same answer as `POST /api/uploads`. 409 `upload_incomplete` until every declared byte has arrived; 415 for an executable or unsupported type (the partial is deleted); calling it again returns the same answer.",
                    "parameters": [path_param("uploadId")],
                    "responses": upload_responses()
                }
            }
    })
}

fn object_schema(properties: &[(&str, &str)], required: &[&str]) -> Value {
    let properties = properties
        .iter()
        .map(|(name, ty)| ((*name).to_owned(), json!({ "type": ty })))
        .collect::<serde_json::Map<_, _>>();
    json!({
        "type": "object",
        "required": required,
        "properties": properties
    })
}

fn path_param(name: &str) -> Value {
    json!({
        "name": name,
        "in": "path",
        "required": true,
        "schema": { "type": "string" }
    })
}

fn query_param(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "description": description,
        "schema": { "type": "string" }
    })
}

fn multipart_file_body() -> Value {
    json!({
        "required": true,
        "content": {
            "multipart/form-data": {
                "schema": {
                    "type": "object",
                    "required": ["file"],
                    "properties": { "file": { "type": "string", "format": "binary" } }
                }
            }
        }
    })
}

fn upload_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Stored upload: `path` is the host path for the agent to read, `url` the gateway route the app reads the same bytes from",
        "content": { "application/json": { "schema": object_schema(
            &[("path", "string"), ("url", "string"), ("name", "string"), ("size", "integer"), ("mime", "string")],
            &["path", "url", "name", "size", "mime"],
        ) } }
    });
    responses["400"] =
        json!({ "description": "Malformed multipart body, or no usable file field" });
    responses["413"] = json!({ "description": "Upload is larger than 25 MiB" });
    responses["415"] = json!({ "description": "Content is an executable or script, or not an accepted image type" });
    responses
}

fn upload_content_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "The upload's bytes, with the sniffed type in content-type and `cache-control: private`",
        "content": { "*/*": { "schema": { "type": "string", "format": "binary" } } }
    });
    responses["404"] = json!({ "description": "Unknown, unreadable, expired, or not a plain file directly inside the upload directory" });
    responses
}

fn asset_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id", "path", "name", "kind", "mime", "size", "modified_unix_ms", "origin", "previewable"],
        "properties": {
            "id": { "type": "string" },
            "path": { "type": "string" },
            "name": { "type": "string" },
            "kind": { "type": "string", "enum": ["image", "audio", "video", "markdown", "text", "pdf", "binary"] },
            "mime": { "type": "string" },
            "size": { "type": "integer" },
            "modified_unix_ms": { "type": "integer" },
            "origin": object_schema(
                &[("session_id", "string"), ("workspace_id", "string"), ("pane_id", "string"), ("root", "string")],
                &["session_id"],
            ),
            "previewable": { "type": "boolean" }
        }
    })
}

fn content_envelope_schema(data: Value) -> Value {
    json!({
        "type": "object",
        "required": ["schema_version", "capabilities", "data"],
        "properties": {
            "schema_version": { "type": "string", "const": CONTENT_SCHEMA_VERSION },
            "capabilities": object_schema(
                &[
                    ("parts", "boolean"),
                    ("assets", "boolean"),
                    ("image_upload", "boolean"),
                    ("composer", "boolean"),
                    ("message_image_assets", "boolean"),
                    ("session_descendants", "boolean"),
                    ("task_ledger_delivery", "boolean"),
                ],
                &[
                    "parts",
                    "assets",
                    "image_upload",
                    "composer",
                    "message_image_assets",
                    "session_descendants",
                    "task_ledger_delivery",
                ],
            ),
            "data": data
        }
    })
}

fn assets_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Recent assets, newest first",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "assets"],
            "properties": {
                "session_id": { "type": "string" },
                "assets": { "type": "array", "items": asset_schema() },
                "limit": { "type": "integer" },
                "since": { "type": ["integer", "null"], "description": "Unix milliseconds, echoed back" },
                "path": { "type": ["string", "null"], "description": "The requested exact path, echoed back on a path lookup" },
                "roots": { "type": "array", "items": { "type": "string" } }
            }
        })) } }
    });
    responses["404"] = json!({ "description": "Unknown session" });
    responses
}

/// One part on the wire. Deliberately loose about the payload and strict about
/// the two fields the contract rests on: `type`, so a client can dispatch, and
/// `fallback_text`, so it can render whatever it could not dispatch on.
fn part_schema() -> Value {
    json!({
        "type": "object",
        "required": ["type", "fallback_text"],
        "properties": {
            "type": {
                "type": "string",
                "enum": ["text", "tool-block", "diff", "todo", "table", "status", "prompt", "asset-ref", "approval"],
                "description": "Closed set. A client that does not know a value renders fallback_text; new types arrive on a minor bump"
            },
            "fallback_text": { "type": "string", "description": "The source lines verbatim" },
            "range": object_schema(&[("start", "integer"), ("end", "integer")], &["start", "end"]),
            "markdown": { "type": "string", "description": "text: prose, rendered best-effort" },
            "tool": { "type": "string", "description": "tool-block: the tool the agent named" },
            "input": { "type": "string", "description": "tool-block: what it was called with" },
            "result": { "type": "array", "items": { "type": "string" }, "description": "tool-block: the result lines" },
            "status": { "type": "string", "enum": ["ok", "error", "running"], "description": "tool-block: read off the first result line; running means no result yet" },
            "truncated": { "type": "boolean", "description": "tool-block: the agent printed an ellipsis, so this is not all of it" },
            "file": { "type": ["string", "null"], "description": "diff: the file the block edited, when the tool named one" },
            "hunks": { "type": "array", "items": { "type": "string" }, "description": "diff: the numbered source lines" },
            "items": {
                "type": "array",
                "description": "todo: the checklist",
                "items": object_schema(&[("text", "string"), ("done", "boolean")], &["text", "done"])
            },
            "text": { "type": "string", "description": "status and prompt: the line's content" },
            "attachments": { "type": "array", "items": { "type": "string" }, "description": "prompt: optional verified image data URIs, declared by codex_transcript_images_v1; 2 MiB per decoded image and 8 MiB encoded total per response. Exact producer conversation binding is required. Text and ranges stay unchanged." },
            "spinner": { "type": "boolean", "description": "status: the line is one of the agent's animated frames" },
            "approval_id": { "type": "string", "description": "approval: what POST .../approval answers. Only a source that reports approval state can raise one; a pane read through a marker dictionary carries its menu on the approvals endpoint instead" },
            "prompt": { "type": "string", "description": "approval: the question, written by the gateway from the protocol's own action name and never quoted out of a terminal" },
            "context": { "type": "array", "items": { "type": "string" }, "description": "approval: what is being asked for -- the command, the path, the host -- verbatim from the protocol" },
            "options": {
                "type": "array",
                "description": "approval: the answers, labelled by the gateway so an agent's own wording (which routinely embeds the command) never travels",
                "items": object_schema(&[("index", "integer"), ("label", "string"), ("decision", "string")], &["index", "label", "decision"])
            }
        }
    })
}

/// What a pane's composer can offer. Absent from `data.pane` entirely when the
/// gateway has no command table for the agent, which is how a client tells "no
/// table" from "no commands".
fn composer_schema() -> Value {
    json!({
        "type": "object",
        "description": "Absent for an agent the gateway has no table for",
        "required": ["version", "table", "slash_commands", "file_mentions"],
        "properties": {
            "version": { "type": "integer", "description": "Bumped whenever a builtin table changes, so a client can cache this" },
            "table": { "type": "string", "description": "Which table answered, the same id the part dictionaries use" },
            "captured_from": { "type": "string", "description": "The agent release the builtin table was read off" },
            "file_mentions": { "type": "boolean", "description": "Whether @ in the composer means 'mention a file' to this agent" },
            "slash_commands": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["name", "description", "source"],
                    "properties": {
                        "name": { "type": "string", "description": "The literal text to send, leading slash included" },
                        "description": { "type": "string" },
                        "args_hint": { "type": ["string", "null"], "description": "What may follow the command; null means it runs exactly as typed, so a client may send it on one tap" },
                        "source": { "type": "string", "enum": ["builtin", "workspace"], "description": "builtin: the gateway's table for this agent. workspace: a skill or command file found in the pane's workspace, which wins over a builtin of the same name" }
                    }
                }
            }
        }
    })
}

fn file_search_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Fuzzy path matches inside the pane's workspace, best first",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "pane_id", "files", "root"],
            "properties": {
                "session_id": { "type": "string" },
                "pane_id": { "type": "string" },
                "query": { "type": "string", "description": "The query, echoed back" },
                "limit": { "type": "integer", "description": "The clamped limit, echoed back" },
                "root": { "type": ["string", "null"], "description": "The workspace directory every path is relative to, or null when this pane has none the gateway will look in" },
                "files": {
                    "type": "array",
                    "items": object_schema(&[("path", "string"), ("name", "string"), ("kind", "string")], &["path", "name", "kind"])
                }
            }
        })) } }
    });
    responses["404"] = json!({ "description": "Unknown session" });
    responses
}

fn repo_summary_schema() -> Value {
    json!({
        "type": ["object", "null"],
        "description": "The checkout's branch line, or null when the pane is not inside one",
        "required": ["toplevel", "detached", "changed_files"],
        "properties": {
            "toplevel": { "type": "string" },
            "branch": { "type": ["string", "null"] },
            "upstream": { "type": ["string", "null"] },
            "ahead": { "type": ["integer", "null"] },
            "behind": { "type": ["integer", "null"] },
            "detached": { "type": "boolean" },
            "head": { "type": ["string", "null"], "description": "Abbreviated commit id; null on an unborn branch" },
            "changed_files": { "type": "integer", "description": "Every changed file, before any list cap" }
        }
    })
}

fn pane_context_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "Where the pane is and what runs in it",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "pane_id", "cwd", "cwd_in_fence", "git", "agent"],
            "properties": {
                "session_id": { "type": "string" },
                "pane_id": { "type": "string" },
                "cwd": { "type": ["string", "null"] },
                "cwd_in_fence": { "type": "boolean", "description": "Whether the file and asset routes will look inside cwd" },
                "git": repo_summary_schema(),
                "agent": {
                    "type": ["object", "null"],
                    "required": ["kind", "status", "profile"],
                    "properties": {
                        "kind": { "type": "string" },
                        "status": { "type": "string", "enum": ["starting", "working", "idle", "blocked", "done", "unknown"] },
                        "foreground_command": { "type": ["string", "null"] },
                        "profile": { "type": "boolean", "description": "Whether this gateway has a key row and interrupt key for the agent" }
                    }
                }
            }
        })) } }
    });
    responses["404"] = json!({ "description": "Unknown session" });
    responses
}

fn git_worktrees_path() -> Value {
    json!({
        "get": {
            "summary": "List available Git-linked checkouts of this pane's repository",
            "description": "Paired-device read, announced as git_worktrees. Uses Git's authoritative worktree inventory, main checkout first, and verifies each entry's canonical checkout/common-directory identity on disk (a linked checkout's .git file and its administrative directory's gitdir back-pointer) without running git per entry. Missing, bare, replaced and fenced-out checkouts are omitted. The content envelope data contains current (canonical pane checkout path or null), worktrees (path, branch, head, detached; at most 512), truncated (true when the list stopped at 512 with entries unchecked, or Git's output hit its size cap) and total (entries Git reported, before verification). A large inventory is cut, never refused. Outside a checkout the list is empty. A worktree selection on git/status, git/diff or lazygit is verified by the same check on its own, so it need not be within the listed 512. Selecting a worktree on git/status or git/diff never checks out a branch or moves a pane. The existing vcs/discard route always targets the pane's original checkout; lazygit can select a verified linked checkout when pane_lazygit_worktree is advertised.",
            "parameters": [path_param("sessionId"), path_param("paneId")],
            "responses": {
                "200": {
                    "description": "Versioned content envelope with current, worktrees, truncated and total",
                    "content": { "application/json": { "schema": content_envelope_schema(json!({
                        "type": "object",
                        "required": ["current", "worktrees", "truncated", "total"],
                        "properties": {
                            "current": { "type": ["string", "null"], "description": "Canonical checkout of the pane, or null outside one" },
                            "worktrees": {
                                "type": "array",
                                "maxItems": 512,
                                "items": {
                                    "type": "object",
                                    "required": ["path", "branch", "head", "detached"],
                                    "properties": {
                                        "path": { "type": "string" },
                                        "branch": { "type": ["string", "null"] },
                                        "head": { "type": ["string", "null"] },
                                        "detached": { "type": "boolean" }
                                    }
                                }
                            },
                            "truncated": { "type": "boolean", "description": "The list stopped at 512 with entries unchecked, or Git's output hit its size cap. Absent from older Gateways: treat as false" },
                            "total": { "type": "integer", "minimum": 0, "description": "Entries Git reported, before verification omitted missing, bare or foreign ones" }
                        }
                    })) } }
                },
                "403": { "description": "Paired device required" },
                "504": { "description": "Git inventory timed out" }
            }
        }
    })
}

fn git_status_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "The checkout's changed files, working tree against HEAD",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "pane_id", "repo", "truncated", "files"],
            "properties": {
                "session_id": { "type": "string" },
                "pane_id": { "type": "string" },
                "repo": repo_summary_schema(),
                "truncated": { "type": "boolean", "description": "The list stopped at the cap" },
                "files": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["path", "status", "staged", "unstaged", "binary"],
                        "properties": {
                            "path": { "type": "string", "description": "Relative to toplevel" },
                            "old_path": { "type": ["string", "null"], "description": "For a rename or copy" },
                            "status": { "type": "string", "enum": ["added", "modified", "deleted", "renamed", "copied", "untracked", "conflicted", "type_changed"] },
                            "staged": { "type": "boolean" },
                            "unstaged": { "type": "boolean" },
                            "binary": { "type": "boolean" },
                            "added": { "type": ["integer", "null"] },
                            "removed": { "type": ["integer", "null"] }
                        }
                    }
                }
            }
        })) } }
    });
    responses["404"] = json!({ "description": "Unknown session" });
    responses["502"] = json!({ "description": "git failed" });
    responses["504"] = json!({ "description": "git took more than five seconds" });
    responses
}

fn git_diff_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "One page of one file's unified patch",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "pane_id", "path", "binary", "from", "end", "total_lines", "truncated", "patch"],
            "properties": {
                "session_id": { "type": "string" },
                "pane_id": { "type": "string" },
                "path": { "type": "string" },
                "binary": { "type": "boolean" },
                "from": { "type": "integer" },
                "end": { "type": "integer", "description": "One past the last line in this page; pass as from for the next" },
                "total_lines": { "type": "integer" },
                "truncated": { "type": "boolean", "description": "Another page follows" },
                "patch": { "type": "string", "description": "Unified diff text, a/ b/ prefixes, no colour" }
            }
        })) } }
    });
    responses["400"] = json!({ "description": "path is not a relative path inside the checkout" });
    responses["404"] = json!({ "description": "Unknown session, no checkout (no_repository), or nothing at that path (no_such_path)" });
    responses["502"] = json!({ "description": "git failed" });
    responses["504"] = json!({ "description": "git took more than five seconds" });
    responses
}

fn parts_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "The pane's transcript as ordered parts",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "pane_id", "parts", "pane"],
            "properties": {
                "session_id": { "type": "string" },
                "pane_id": { "type": "string" },
                "source": { "type": "string", "enum": ["recent-unwrapped", "native"], "description": "recent-unwrapped: the pane's own text, which is what the dictionaries key off. native: the agent's own protocol answered, and range spans the adapter's rendering -- which is the parts' fallback_text joined by newlines -- rather than terminal rows" },
                "lines": { "type": "integer", "description": "How many lines were read, echoed back" },
                "revision": { "type": ["integer", "null"], "description": "Herdr's pane revision for this read, when it reported one" },
                "generation": { "type": "string", "description": GENERATION_DOC },
                "pane": {
                    "type": "object",
                    "required": ["pane_id", "parts", "image_input"],
                    "properties": {
                        "pane_id": { "type": "string" },
                        "agent": { "type": ["string", "null"], "description": "What Herdr reports is running in the pane" },
                        "parts": { "type": "string", "enum": ["native", "dictionary", "text"], "description": "native: the agent's own protocol answered. dictionary: typed parts read off the screen. text: no dictionary covers this pane, everything degraded to prose" },
                        "dictionary": { "type": ["string", "null"], "description": "Which dictionary normalized it, for cache keys and bug reports" },
                        "native": {
                            "type": ["object", "null"],
                            "description": "Null unless a protocol actually answered, so a client cannot mistake 'an adapter could have read this pane' for 'an adapter did'",
                            "properties": {
                                "protocol": { "type": ["string", "null"], "description": "What the agent's own release calls it, for bug reports" },
                                "version": { "type": ["string", "null"], "description": "The version the agent's server reported" },
                                "session": { "type": ["string", "null"], "description": "The agent's own session identity, so a client can tell one native read from the next" }
                            }
                        },
                        "image_input": { "type": "string", "description": "How an image reaches this agent; file-path means upload first, then send the path" },
                        "composer": composer_schema()
                    }
                },
                "parts": { "type": "array", "items": part_schema() }
            }
        })) } }
    });
    responses["404"] = json!({ "description": "Unknown session" });
    responses["502"] =
        json!({ "description": "Herdr is unavailable, or the pane could not be read" });
    responses
}

fn approval_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "The pane's approval state, in the content-model envelope",
        "content": { "application/json": { "schema": content_envelope_schema(json!({
            "type": "object",
            "required": ["session_id", "pane_id", "state", "approval", "pane"],
            "properties": {
                "session_id": { "type": "string" },
                "pane_id": { "type": "string" },
                "state": { "type": "string", "enum": ["pending", "idle"] },
                "pane": {
                    "type": "object",
                    "required": ["pane_id", "approvals"],
                    "properties": {
                        "pane_id": { "type": "string" },
                        "agent": { "type": ["string", "null"] },
                        "approvals": { "type": "string", "enum": ["menu"], "description": "How the approval was obtained: menu means it was read off what the agent drew" }
                    }
                },
                "approval": {
                    "type": ["object", "null"],
                    "required": ["fingerprint", "prompt", "options"],
                    "properties": {
                        "fingerprint": { "type": "string", "description": "Stable identity of this question with these answers" },
                        "prompt": { "type": "string", "description": "The question, verbatim" },
                        "tool": { "type": ["string", "null"], "description": "The tool the request is about, when the agent named one" },
                        "context": { "type": "array", "items": { "type": "string" }, "description": "The lines the agent drew around the question, verbatim and capped" },
                        "hint": { "type": ["string", "null"], "description": "The agent's own key-hint footer" },
                        "range": object_schema(&[("start", "integer"), ("end", "integer")], &["start", "end"]),
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["index", "label", "selected", "decision"],
                                "properties": {
                                    "index": { "type": "integer", "description": "The number the agent printed, which is what POST takes" },
                                    "label": { "type": "string", "description": "The answer verbatim" },
                                    "selected": { "type": "boolean", "description": "Where the agent's cursor is" },
                                    "decision": { "type": "string", "enum": ["allow", "allow_always", "deny", "other"] }
                                }
                            }
                        }
                    }
                },
                "resolved": { "type": "boolean", "description": "POST only: whether the menu was gone after answering" },
                "sent_keys": { "type": "array", "items": { "type": "string" }, "description": "POST only: the keys the gateway sent, including a deferred Enter when one was needed" },
                "answered": {
                    "type": "object",
                    "description": "POST only: which option was taken",
                    "properties": {
                        "fingerprint": { "type": "string" },
                        "index": { "type": "integer" },
                        "decision": { "type": "string" }
                    }
                }
            }
        })) } }
    });
    responses["404"] = json!({ "description": "Unknown session" });
    responses["409"] = json!({ "description": "The pane is not waiting on an approval, or it is waiting on a different one" });
    responses["502"] =
        json!({ "description": "Herdr is unavailable, or the pane could not be read" });
    responses
}

fn asset_content_responses() -> Value {
    let mut responses = ok_response();
    responses["200"] = json!({
        "description": "The asset's bytes, with the sniffed type in content-type and x-asset-kind",
        "content": { "*/*": { "schema": { "type": "string", "format": "binary" } } }
    });
    responses["404"] = json!({ "description": "Unknown asset, or a path that does not resolve inside a session workspace root" });
    responses["413"] = json!({ "description": "The asset is larger than 10 MiB" });
    responses["415"] = json!({
        "description": "Binary asset: metadata only, no preview",
        "content": { "application/json": { "schema": {
            "type": "object",
            "properties": { "error": { "type": "object" }, "asset": asset_schema() }
        } } }
    });
    responses
}

fn json_body(schema: Value) -> Value {
    json!({
        "required": true,
        "content": { "application/json": { "schema": schema } }
    })
}

fn ok_response() -> Value {
    json!({
        "200": {
            "description": "Successful response",
            "content": { "application/json": { "schema": {} } }
        },
        "401": { "description": "Missing or invalid authorization" },
        "403": { "description": "Invalid token" },
        "502": { "description": "Terminal backend unavailable or returned an error" }
    })
}

fn session_page_endpoint() -> Value {
    json!({"get": {
        "summary": "Read one ordered session page from one selected agent",
        "description": "Requires a paired App device and the existing encrypted transport policy. agent_session_pages_v1 declares the endpoint, while planes.agents.agents[].features.sessionPagination declares provider support. No aggregation, sorting or automatic continuation: provider order and cursors are retained. The versioned content envelope intentionally contains data.data and data.cursor, whose next and previous keys are explicit null when unavailable. Cursors are upstream opaque values, not locally cryptographically bound by Gateway. Reuse only with the same selected agent, this endpoint, normalized directory, parent_id/roots filter, search, order and limit; restart pagination when any changes. Supports the list's private ETag/If-None-Match behavior. Older Apps still request 50 and do not automatically page; App adoption is deferred.",
        "parameters": [
            {"name": "agent_id", "in": "query", "required": true, "description": "One explicit nonempty agent identifier. Unknown: 400 invalid_agent; known but unattached: 503 agent_unavailable", "schema": {"type": "string", "minLength": 1, "maxLength": 256}},
            {"name": "directory", "in": "query", "description": "Nonempty absolute or home-relative workspace path; trimmed, ~ expanded and canonicalized when it exists. Maximum 4096 UTF-8 bytes", "schema": {"type": "string", "minLength": 1, "maxLength": 4096}},
            {"name": "parent_id", "in": "query", "description": "Nonempty parent session ID (maximum 256 UTF-8 bytes), or literal null for roots; takes precedence over roots", "schema": {"type": "string", "minLength": 1, "maxLength": 256}},
            {"name": "roots", "in": "query", "description": "true means parent_id=null when no explicit parent_id is given", "schema": {"type": "boolean"}},
            {"name": "limit", "in": "query", "schema": {"type": "integer", "minimum": 1, "maximum": 100, "default": 50}},
            {"name": "order", "in": "query", "schema": {"type": "string", "enum": ["asc", "desc"], "default": "desc"}},
            {"name": "search", "in": "query", "description": "Provider search filter, maximum 4096 UTF-8 bytes", "schema": {"type": "string", "maxLength": 4096}},
            {"name": "cursor", "in": "query", "description": "Nonempty opaque provider cursor, URL-encoded without altering its bytes; maximum 16384 UTF-8 bytes. Control characters are rejected in all string filters", "schema": {"type": "string", "minLength": 1, "maxLength": 16384}}
        ],
        "responses": {
            "200": {"description": "One provider page in the content envelope", "headers": {"ETag": {"schema": {"type": "string"}}}, "content": {"application/json": {"schema": {
                "type": "object", "required": ["schema_version", "capabilities", "data"], "properties": {
                    "schema_version": {"const": CONTENT_SCHEMA_VERSION},
                    "capabilities": {"type": "object"},
                    "data": {"type": "object", "required": ["data", "cursor"], "properties": {
                        "data": {"type": "array", "items": {"type": "object", "description": "AgentSessionInfo as documented in docs/agent-api.md; service-owned agent_id and read-marker overlays, in provider order", "required": ["asid", "agent_id", "title", "status", "updated_ms"], "properties": {
                            "asid": {"type": "string"}, "agent_id": {"type": "string"}, "title": {"type": "string"}, "status": {"type": "string"}, "updated_ms": {"type": "integer"}
                        }}},
                        "cursor": {"type": "object", "required": ["next", "previous"], "properties": {
                            "next": {"type": ["string", "null"]}, "previous": {"type": ["string", "null"]}
                        }}
                    }}
                }
            }}}},
            "304": {"description": "Unchanged page; empty body"},
            "400": {"description": "Invalid query or unknown agent; rejected before upstream requests"},
            "401": {"description": "Missing authentication"},
            "403": {"description": "Invalid device credential, forbidden peer, or required encrypted transport missing"},
            "501": {"description": "feature_unsupported: selected adapter does not support session pagination"},
            "502": {"description": "agent_error: selected provider failed"},
            "503": {"description": "agent_unavailable: selected provider is not attached"}
        }
    }})
}

pub const DOCS_HTML: &str = r#"<!doctype html>
<html>
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Terminal Gateway API Docs</title>
  </head>
  <body>
    <script id="api-reference" data-url="/openapi.json"></script>
    <script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference"></script>
  </body>
</html>
"#;

fn lazygit_endpoints() -> Value {
    json!({
        "get": {
            "summary": "Check whether lazygit can open for this pane",
            "description": "Requires a paired device. Checks an executable lazygit on the Gateway host's PATH and the source pane's canonical Git checkout. No process is launched. Announced as pane_lazygit; optional worktree selection requires pane_lazygit_worktree and is revalidated against the source repository's canonical Git inventory.",
            "parameters": [path_param("sessionId"), path_param("paneId"), query_param("worktree", "Optional exact canonical path from git/worktrees. Announced as pane_lazygit_worktree; unavailable or unrelated checkouts are refused with 403 invalid_worktree.")],
            "responses": ok_response()
        },
        "post": {
            "summary": "Open lazygit in a dedicated terminal tab",
            "description": "No client command or arbitrary cwd is accepted. Optional worktree selection requires pane_lazygit_worktree and is revalidated before creating a terminal. Creates an unfocused tab in the source pane's workspace and verified selected checkout (the original checkout when omitted), starts the installed lazygit once, and returns data.target with session_id, workspace_id, tab_id and pane_id plus started. A false started means inspect the created target, not automatically repeat the launch. Desktop focus is preserved.",
            "parameters": [path_param("sessionId"), path_param("paneId"), query_param("worktree", "Optional exact canonical path from git/worktrees. Announced as pane_lazygit_worktree; unavailable or unrelated checkouts are refused with 403 invalid_worktree.")],
            "responses": ok_response()
        }
    })
}

#[cfg(test)]
mod history_contract_tests {
    use super::*;

    #[test]
    fn timeline_earlier_spec_has_explicit_gates_bounded_rows_and_unsupported_error() {
        let spec = openapi_spec();
        let post = &spec["paths"]["/api/agent-sessions/{asid}/timeline/earlier"]["post"];
        let description = post["description"].as_str().unwrap();
        assert!(description.contains("agent_timeline_earlier_v1"));
        assert!(description.contains("features.timelineEarlier true"));
        assert!(post.get("requestBody").is_none());
        let data = &post["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
            ["data"];
        assert_eq!(data["required"], json!(["items", "exhausted"]));
        assert_eq!(data["properties"]["items"]["maxItems"], 80);
        assert!(post["responses"].get("501").is_some());
        assert!(crate::API_CAPABILITIES.contains(&"agent_timeline_earlier_v1"));
    }

    #[test]
    fn session_page_spec_has_selected_scope_limits_and_nested_null_cursors() {
        let spec = openapi_spec();
        let get = &spec["paths"]["/api/agent-sessions/page"]["get"];
        let parameters = get["parameters"].as_array().unwrap();
        let parameter = |name| parameters.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(parameter("agent_id")["required"], true);
        assert_eq!(
            parameter("limit")["schema"],
            json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 50})
        );
        assert_eq!(parameter("order")["schema"]["enum"], json!(["asc", "desc"]));
        let page =
            &get["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["data"];
        assert_eq!(page["required"], json!(["data", "cursor"]));
        assert_eq!(page["properties"]["data"]["type"], "array");
        let cursor = &page["properties"]["cursor"];
        assert_eq!(cursor["required"], json!(["next", "previous"]));
        for direction in ["next", "previous"] {
            assert_eq!(
                cursor["properties"][direction]["type"],
                json!(["string", "null"])
            );
        }
        assert!(get["responses"].get("501").is_some());
        assert!(crate::API_CAPABILITIES.contains(&"agent_session_pages_v1"));
    }

    #[test]
    fn tasks_fleet_and_mcp_token_paths_are_in_the_spec() {
        let spec = openapi_spec();
        for (path, method) in [
            ("/api/tasks", "get"),
            ("/api/tasks/{id}", "get"),
            ("/api/tasks/{id}", "delete"),
            ("/api/tasks/{id}/cancel", "post"),
            ("/api/tasks/{id}/complete", "post"),
            ("/api/fleet/self", "get"),
            ("/api/search", "get"),
            ("/api/history/storage", "get"),
            ("/api/mcp/tokens", "post"),
            ("/api/mcp/tokens", "get"),
            ("/api/mcp/tokens/{id}", "delete"),
            ("/api/pair/pending", "post"),
            ("/api/pair/pending/{request_id}", "delete"),
            ("/api/peers", "get"),
            ("/api/peers", "post"),
            ("/api/peers/{id}", "patch"),
            ("/api/peers/{id}", "delete"),
            ("/api/fleet/settings", "get"),
            ("/api/fleet/settings", "put"),
            ("/api/system/update", "get"),
            ("/api/system/update", "post"),
            ("/api/system/restart", "post"),
        ] {
            assert!(spec["paths"][path][method].is_object(), "{method} {path}");
        }
        assert!(crate::API_CAPABILITIES.contains(&"remote_gateway_update_v1"));
        assert_eq!(
            spec["paths"]["/api/mcp/tokens/{id}"]["delete"]["responses"]["204"]["description"],
            "Revoked; /mcp refuses the token from the next call"
        );
        assert!(spec["components"]["schemas"]["TaskState"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("idle_unconfirmed")));
    }

    #[test]
    fn captured_history_segments_openapi_preserves_the_additive_contract() {
        let spec = openapi_spec();
        let legacy = &spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/history"]["get"];
        let get =
            &spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/history/segments"]["get"];
        assert!(get["description"]
            .as_str()
            .unwrap()
            .contains("pane_captured_history_segments_v1"));
        assert_eq!(get["parameters"], legacy["parameters"]);
        assert_eq!(
            get["responses"].as_object().unwrap().len(),
            legacy["responses"].as_object().unwrap().len()
        );
        let data =
            &get["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["data"];
        let properties = &data["properties"];
        assert!(data["required"]
            .as_array()
            .unwrap()
            .contains(&json!("segments")));
        assert!(properties.get("capture_epoch").is_none());
        assert!(properties.get("rows").is_none());
        assert_eq!(properties["row_count"]["maximum"], 500);
        assert_eq!(properties["snapshot_id"]["type"], json!(["string", "null"]));
        assert_eq!(properties["next_before"]["type"], json!(["string", "null"]));
        assert_eq!(properties["order"]["const"], "oldest-to-newest");
        assert_eq!(properties["includes_live_viewport"]["const"], false);
        assert_eq!(properties["complete_archive"]["const"], false);
        let segment = &properties["segments"]["items"];
        assert_eq!(
            segment["required"],
            json!([
                "segment_id",
                "started_at_ms",
                "sealed_at_ms",
                "boundary_reason",
                "rows"
            ])
        );
        assert_eq!(
            segment["properties"]["boundary_reason"]["enum"],
            json!([
                "observation-start",
                "gateway-restart",
                "capture-policy-change",
                "resize",
                "editor-change",
                "capture-reset"
            ])
        );
        assert!(crate::API_CAPABILITIES.contains(&"pane_captured_history_segments_v1"));
    }

    #[test]
    fn captured_history_openapi_capability_and_bounded_contract_are_explicit() {
        let spec = openapi_spec();
        assert_eq!(spec["security"], json!([{ "bearerAuth": [] }]));
        let get = &spec["paths"]["/api/sessions/{sessionId}/panes/{paneId}/history"]["get"];
        assert!(get["description"]
            .as_str()
            .unwrap()
            .contains("pane_captured_history"));
        let limit = get["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|parameter| parameter["name"] == "limit")
            .unwrap();
        assert_eq!(limit["schema"]["minimum"], 1);
        assert_eq!(limit["schema"]["maximum"], 500);
        for status in [
            "200", "400", "401", "403", "404", "409", "410", "413", "503",
        ] {
            assert!(get["responses"].get(status).is_some(), "{status}");
        }
        let schema = &get["responses"]["200"]["content"]["application/json"]["schema"]
            ["properties"]["data"]["properties"];
        assert_eq!(schema["source"]["const"], "gateway-captured");
        assert_eq!(schema["includes_live_viewport"]["const"], false);
        assert_eq!(schema["complete_archive"]["const"], false);
        assert!(crate::API_CAPABILITIES.contains(&"pane_captured_history"));
    }
}
