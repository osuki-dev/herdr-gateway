//! Two real gateways on scratch state and ports, linked as the owner's
//! computers, each with a fake Claude Code ACP adapter. An agent on A hands
//! a goal to B; B runs it in a session of its own whose MCP credential is
//! bound to that task; the result reaches A. Cancelling from A stops B's
//! session, and restarting B ends its open task with a reason.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

/// The fake adapter. A prompt says what it does:
/// `PARENT <goal>` delegates `<goal>` to computer `b` through this
/// gateway's MCP; `CHILD` probes what its own credential may do, then
/// completes its task; `HOLD` keeps the turn open until it is cancelled.
/// Everything it sees and every answer is logged next to it.
const FAKE_ACP: &str = r#"#!/usr/bin/env python3
import json, os, sys, uuid, urllib.request, urllib.error
LOG = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'acp-log.jsonl')
META = {'io.modelcontextprotocol/protocolVersion': '2026-07-28',
        'io.modelcontextprotocol/clientInfo': {'name': 'fake', 'version': '0'},
        'io.modelcontextprotocol/clientCapabilities': {}}
servers, held = {}, {}
def log(value):
    with open(LOG, 'a') as f:
        f.write(json.dumps(value) + '\n')
def send(value):
    print(json.dumps(value), flush=True)
def mcp(sid, method, params, name=None):
    muqun = [s for s in servers.get(sid, []) if s.get('name') == 'muqun']
    if not muqun:
        return {'http': None}
    auth = [h['value'] for h in muqun[0]['headers'] if h['name'] == 'Authorization'][0]
    params = dict(params)
    params['_meta'] = META
    body = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params}).encode()
    headers = {'Content-Type': 'application/json', 'Accept': 'application/json, text/event-stream',
               'MCP-Protocol-Version': '2026-07-28', 'Mcp-Method': method, 'Authorization': auth}
    if name:
        headers['Mcp-Name'] = name
    try:
        with urllib.request.urlopen(urllib.request.Request(muqun[0]['url'], data=body, headers=headers), timeout=30) as r:
            data = json.loads(r.read())
    except urllib.error.HTTPError as e:
        return {'http': e.code}
    result = data.get('result', {})
    if method == 'tools/list':
        return {'http': 200, 'tools': sorted(t['name'] for t in result.get('tools', []))}
    text = result.get('content', [{}])[0].get('text', '{}')
    return {'http': 200, 'is_error': bool(result.get('isError')), 'body': json.loads(text)}
def tool(sid, name, arguments):
    return mcp(sid, 'tools/call', {'name': name, 'arguments': arguments}, name)
def reply(sid, message, text):
    send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': sid, 'update': {
        'sessionUpdate': 'agent_message_chunk', 'messageId': str(uuid.uuid4()),
        'content': {'type': 'text', 'text': text}}}})
    send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'stopReason': 'end_turn'}})
for line in sys.stdin:
    message = json.loads(line)
    method = message.get('method')
    params = message.get('params') or {}
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'protocolVersion': 1, 'agentCapabilities': {}, 'authMethods': []}})
    elif method == 'session/new':
        sid = str(uuid.uuid4())
        servers[sid] = params.get('mcpServers', [])
        log({'event': 'new', 'sid': sid, 'servers': servers[sid]})
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'sessionId': sid}})
    elif method == 'session/prompt':
        sid = params['sessionId']
        text = ''.join(p.get('text', '') for p in params.get('prompt', []))
        if text.startswith('PARENT '):
            goal = text[len('PARENT '):].split('\n')[0].strip()
            result = tool(sid, 'tasks.delegate', {'goal': goal, 'machine': 'b', 'agent_id': 'claude', 'cwd': '~'})
            log({'event': 'delegated', 'sid': sid, 'goal': goal, 'result': result})
            reply(sid, message, 'Handed it to b.')
        elif text.startswith('HOLD'):
            held[sid] = message['id']
            log({'event': 'holding', 'sid': sid})
        elif text.startswith('CHILD'):
            probes = {
                'tools': mcp(sid, 'tools/list', {}),
                'own': tool(sid, 'tasks.read', {'what': 'summary'}),
                'delegate_a': tool(sid, 'tasks.delegate', {'goal': 'x', 'machine': 'a'}),
                'exec_a': tool(sid, 'exec.run', {'cwd': '~', 'command': 'true', 'machine': 'a'}),
                'fleet': tool(sid, 'fleet.list', {}),
                'complete': tool(sid, 'tasks.complete', {'summary': 'done on b'}),
            }
            probes['after'] = tool(sid, 'tasks.read', {'what': 'summary'})
            log({'event': 'child', 'sid': sid, 'probes': probes})
            reply(sid, message, 'Done.')
        else:
            reply(sid, message, 'ok')
    elif method == 'session/cancel':
        sid = params.get('sessionId')
        log({'event': 'cancelled', 'sid': sid})
        if sid in held:
            send({'jsonrpc': '2.0', 'id': held.pop(sid), 'result': {'stopReason': 'cancelled'}})
    elif 'id' in message:
        send({'jsonrpc': '2.0', 'id': message['id'], 'error': {'code': -32601, 'message': 'unsupported'}})
"#;

struct Gateway {
    root: PathBuf,
    url: String,
    admin: String,
    server_id: String,
    child: Option<Child>,
}

impl Gateway {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("muqun-peer-{name}-{}", uuid::Uuid::new_v4()));
        for dir in ["config", "state", "home", "bin", "acp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let address = format!("127.0.0.1:{port}");
        let admin = format!("admin-{name}-{}", uuid::Uuid::new_v4().simple());
        let server_id = format!("srv-{name}-{}", uuid::Uuid::new_v4().simple());
        let hash =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(admin.as_bytes()));
        let executable = |path: PathBuf, body: &str| {
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let adapter = executable(root.join("acp/claude-agent-acp"), FAKE_ACP);
        executable(
            root.join("bin/claude"),
            "#!/bin/sh\necho '2.0.0 (Claude Code)'\n",
        );
        executable(root.join("bin/node"), "#!/bin/sh\necho v22.0.0\n");
        for blocked in [
            "tmux",
            "tailscale",
            "codex",
            "opencode",
            "t3",
            "deepseek",
            "pi",
            "npx",
        ] {
            executable(root.join("bin").join(blocked), "#!/bin/sh\nexit 1\n");
        }
        // A terminal socket under a plain file: no terminal server starts.
        fs::write(root.join("not-a-directory"), b"").unwrap();
        let off = json!({"enabled": false});
        let config = json!({
            "server_id": server_id, "label": name, "listen": address,
            "public_url": format!("http://{address}"), "token_hash": hash,
            "transport_encryption": "disabled",
            "sessions": [{"id": "qa", "label": "isolated", "backend": "herdr-core",
                          "socket_path": root.join("not-a-directory/hc.sock")}],
            "opencode": {"enabled": false, "autostart": false},
            "deepseek": off, "t3": off, "codex": off, "pi": off, "fx": off, "qoder": off,
            "copilot": off, "cursor": off, "antigravity": off,
            "claude": {"enabled": true, "binary": adapter},
        });
        fs::write(
            root.join("config/config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("config/pairing.json"),
            serde_json::to_vec(&json!({"payload": {
                "kind": "muqun-gateway", "server_id": server_id, "label": name,
                "url": format!("http://{address}"), "token": admin,
            }}))
            .unwrap(),
        )
        .unwrap();
        Self {
            root,
            url: format!("http://{address}"),
            admin,
            server_id,
            child: None,
        }
    }

    fn start(&mut self) {
        let log = |name: &str| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.join(name))
                .unwrap()
        };
        let child = Command::new(env!("CARGO_BIN_EXE_muqun-gateway"))
            .arg("run")
            .env_clear()
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("CODEX_HOME", self.root.join("codex-home"))
            .env("MUQUN_GATEWAY_CONFIG_DIR", self.root.join("config"))
            .env("MUQUN_GATEWAY_STATE_DIR", self.root.join("state"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            // The built-in terminal always uses its own socket; a debug build
            // takes this one instead, under a plain file: no server starts.
            .env(
                "MUQUN_GATEWAY_DEBUG_TERMINAL_SOCKET",
                self.root.join("not-a-directory/hc.sock"),
            )
            .env("LC_CTYPE", "C.UTF-8")
            .env("MUQUN_LOG", "info")
            .stdin(Stdio::null())
            .stdout(log("gateway.out"))
            .stderr(log("gateway.err"))
            .spawn()
            .unwrap();
        self.child = Some(child);
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn acp_log(&self) -> Vec<Value> {
        fs::read_to_string(self.root.join("acp/acp-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn diagnostics(&self) -> String {
        let read = |name: &str| fs::read_to_string(self.root.join(name)).unwrap_or_default();
        let err = read("gateway.err");
        let tail: String = err
            .lines()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "{}:\n{tail}\nacp: {}",
            self.root.display(),
            read("acp/acp-log.jsonl")
        )
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let client = reqwest::Client::new();
        let mut request = client
            .request(method.parse().unwrap(), format!("{}{path}", self.url))
            .bearer_auth(&self.admin)
            .timeout(Duration::from_secs(60));
        if let Some(body) = body {
            request = request.json(&body);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                (status, response.json().await.unwrap_or(Value::Null))
            }
            Err(_) => (0, Value::Null),
        }
    }

    async fn ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.call("GET", "/api/tasks", None).await.0 != 200 {
            assert!(
                Instant::now() < deadline,
                "not ready: {}",
                self.diagnostics()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Open a device task for the fake Claude Code, waiting for it to attach.
    async fn open(&self, goal: &str) -> Value {
        let body = json!({"goal": goal, "agent_id": "claude", "cwd": self.root.join("home")});
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, task) = self.call("POST", "/api/tasks", Some(body.clone())).await;
            if status == 200 {
                return task;
            }
            assert!(
                status == 503 && Instant::now() < deadline,
                "{status} {task}\n{}",
                self.diagnostics()
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn task(&self, id: &str) -> Value {
        self.call("GET", &format!("/api/tasks/{id}"), None).await.1["task"].clone()
    }

    async fn tasks(&self) -> Vec<Value> {
        self.call("GET", "/api/tasks?limit=200", None).await.1["tasks"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop();
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

async fn eventually<T>(what: &str, seconds: u64, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Link A to B as the owner's phone or `peers link` would: B is asked to
/// pair, its owner reads the code, A claims it.
async fn link(a: &Gateway, b: &Gateway) {
    let request_id = format!("peer-{}", uuid::Uuid::new_v4());
    let offer = reqwest::Client::new()
        .post(format!("{}/api/pair/request", b.url))
        .json(&json!({"request_id": request_id, "device_name": "a", "kind": "gateway", "server_id": a.server_id}))
        .send()
        .await
        .unwrap();
    assert!(offer.status().is_success(), "{:?}", offer.text().await);
    let (_, pending) = b.call("GET", "/api/pair/pending", None).await;
    let code = pending["code"].as_str().expect("a pending code").to_owned();
    let (status, linked) = a
        .call(
            "POST",
            "/api/peers",
            Some(
                json!({"url": b.url, "name": "b", "request_id": request_id, "code": code,
                        "transport_encryption": "disabled"}),
            ),
        )
        .await;
    assert_eq!(
        status,
        200,
        "{linked}\n{}\n{}",
        a.diagnostics(),
        b.diagnostics()
    );
}

/// The mirror A keeps of the `n`th goal its agent sent B, as
/// `tasks.delegate` answered it (a shared runtime credential files it under
/// no parent).
async fn mirror_of(a: &Gateway, n: usize) -> String {
    eventually("the mirror on A", 60, async || {
        let log = a.acp_log();
        let delegated: Vec<&Value> = log.iter().filter(|e| e["event"] == "delegated").collect();
        let result = &delegated.get(n)?["result"];
        assert_eq!(result["is_error"], false, "{result}");
        Some(result["body"]["task_id"].as_str()?.to_owned())
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_goal_runs_on_a_linked_computer_with_a_task_bound_credential() {
    let mut a = Gateway::new("a");
    let mut b = Gateway::new("b");
    a.start();
    b.start();
    a.ready().await;
    b.ready().await;
    link(&a, &b).await;

    // A's agent hands a goal to B; B runs it and A sees it finish.
    a.open("PARENT CHILD").await;
    let mirror_id = mirror_of(&a, 0).await;
    let done = eventually("the result on A", 60, async || {
        let task = a.task(&mirror_id).await;
        (task["state"] == "done").then_some(task)
    })
    .await;
    assert_eq!(done["summary"], "done on b", "{done}");

    // On B: a session of its own, whose credential did only what its task needed.
    let log = b.acp_log();
    let child = log
        .iter()
        .find(|entry| entry["event"] == "child")
        .unwrap_or_else(|| panic!("{}", b.diagnostics()));
    let probes = &child["probes"];
    assert_eq!(
        probes["tools"]["tools"],
        json!([
            "hub.call_tool",
            "hub.search_tools",
            "skills.read",
            "tasks.complete",
            "tasks.read"
        ]),
        "{probes}"
    );
    assert_eq!(probes["own"]["is_error"], false, "{probes}");
    for refused in ["delegate_a", "exec_a", "fleet"] {
        assert_eq!(
            probes[refused]["body"]["error"], "not_permitted",
            "{refused}: {probes}"
        );
    }
    assert_eq!(probes["complete"]["is_error"], false, "{probes}");
    assert_eq!(
        probes["after"]["http"], 403,
        "dead once its task ended: {probes}"
    );
    let b_task = b
        .tasks()
        .await
        .into_iter()
        .find(|task| task["origin"] == "peer")
        .unwrap();
    assert_eq!(b_task["state"], "done");
    // Not the credential B's own sessions get: B's owner opens one there.
    b.open("ok").await;
    let token = |entry: &Value| entry["servers"][0]["headers"][0]["value"].clone();
    let log = b.acp_log();
    let sessions: Vec<&Value> = log.iter().filter(|e| e["event"] == "new").collect();
    let (task_session, owner_session) = (sessions[0], sessions.last().unwrap());
    assert_eq!(task_session["sid"], child["sid"]);
    assert!(token(owner_session).is_string(), "{owner_session}");
    assert_ne!(token(task_session), token(owner_session));

    // Cancelling on A stops the session on B.
    a.open("PARENT HOLD").await;
    let mirror_id = mirror_of(&a, 1).await;
    eventually("B holding the goal", 60, async || {
        b.acp_log()
            .iter()
            .any(|e| e["event"] == "holding")
            .then_some(())
    })
    .await;
    let (status, cancelled) = a
        .call("POST", &format!("/api/tasks/{mirror_id}/cancel"), None)
        .await;
    assert_eq!(status, 200, "{cancelled}");
    eventually("B's session told to stop", 60, async || {
        b.acp_log()
            .iter()
            .any(|e| e["event"] == "cancelled")
            .then_some(())
    })
    .await;
    eventually("B's task cancelled", 60, async || {
        b.tasks()
            .await
            .iter()
            .any(|task| task["origin"] == "peer" && task["state"] == "cancelled")
            .then_some(())
    })
    .await;

    // B restarts while it holds another computer's task: the task ends, with
    // the reason, on both computers, and its credential is gone.
    a.open("PARENT HOLD").await;
    let mirror_id = mirror_of(&a, 2).await;
    let held = eventually("B holding the second goal", 60, async || {
        let log = b.acp_log();
        (log.iter().filter(|e| e["event"] == "holding").count() == 2).then(|| {
            let sid = log.iter().rev().find(|e| e["event"] == "holding").unwrap()["sid"].clone();
            log.iter()
                .find(|e| e["event"] == "new" && e["sid"] == sid)
                .unwrap()
                .clone()
        })
    })
    .await;
    let bearer = held["servers"][0]["headers"][0]["value"]
        .as_str()
        .unwrap()
        .to_owned();
    let mcp_url = held["servers"][0]["url"].as_str().unwrap().to_owned();
    b.stop();
    b.start();
    b.ready().await;
    let failed = eventually("the restart reaching A", 150, async || {
        let task = a.task(&mirror_id).await;
        (task["state"] == "failed").then_some(task)
    })
    .await;
    assert!(
        failed["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("restarted"),
        "{failed}"
    );
    let status = reqwest::Client::new()
        .post(&mcp_url)
        .header("authorization", bearer)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}).to_string())
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 403, "the old credential is revoked");
    a.stop();
    b.stop();
}
