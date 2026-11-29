// Tool-call group scenes (included into `scenes.rs`): one long session where
// runs of tool calls sit between the owner's and the agent's words. Demo data only.

/// Where the session's last run of calls stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupsPhase {
    /// The turn ended: every group is sealed.
    Sealed,
    /// The agent is working: the last group's newest call is running.
    Live,
    /// The newest call waits for the owner's approval.
    Approval,
}

const CHECKOUT_PATCH: &str = "diff --git a/src/pages/checkout/pay.tsx b/src/pages/checkout/pay.tsx
--- a/src/pages/checkout/pay.tsx
+++ b/src/pages/checkout/pay.tsx
@@ -10,7 +10,11 @@ export function PayButton({ order }: Props) {
-  const onPay = () => charge(order.id, order.total);
+  const [busy, setBusy] = useState(false);
+  const onPay = async () => {
+    if (busy) return;
+    setBusy(true);
+    await charge(order.id, order.total, { idempotencyKey: order.id });
+  };
   return <Button onPress={onPay}>Pay</Button>;
 }
";

const CHARGE_PATCH: &str = "diff --git a/src/api/payments.ts b/src/api/payments.ts
--- a/src/api/payments.ts
+++ b/src/api/payments.ts
@@ -4,5 +4,9 @@
-export async function charge(id: string, amount: number) {
-  return post('/charges', { id, amount });
+export async function charge(
+  id: string,
+  amount: number,
+  opts: { idempotencyKey: string },
+) {
+  return post('/charges', { id, amount }, { headers: { 'Idempotency-Key': opts.idempotencyKey } });
 }
";

fn groups_items(phase: GroupsPhase) -> Vec<TimelineItem> {
    use TimelineRole::{Assistant, User};
    let words = |id: &str, role: TimelineRole, text: &str| {
        item(id, role, AgentPart::Text { text: text.into() })
    };
    let think = |id: &str, text: &str| {
        item(id, Assistant, AgentPart::Reasoning { text: text.into(), duration_ms: Some(2400) })
    };
    let read = |id: &str, path: &str| {
        tool_item(id, "Read", "completed", json!({
            "input": { "file_path": path },
            "content": [{ "type": "text", "text": READ_OUT }],
            "time": { "ran": 1_000, "completed": 1_200 },
        }))
    };
    let sh = |id: &str, cmd: &str, out: &str, exit: i64, ms: u64| {
        tool_item(id, "Bash", if exit == 0 { "completed" } else { "failed" }, json!({
            "input": { "command": cmd },
            "output": out,
            "metadata": { "exit": exit },
            "time": { "ran": 1_000, "completed": 1_000 + ms },
        }))
    };
    let edit = |id: &str, path: &str, patch: &str| {
        tool_item(id, "Edit", "completed", json!({
            "input": { "file_path": path },
            "metadata": { "files": [{ "file": path, "patch": patch }] },
        }))
    };
    let mut items = vec![
        words("u1", User, "The checkout page charges twice when Pay is pressed twice. Find out why, fix it, and add a test."),
        words("a1", Assistant, "I'll trace the Pay button's handler down to the payment call."),
        // A twenty-call run with one failed test run in it.
        think("g1-r1", "**Tracing the handler**\n\nThe button calls `charge` directly; nothing guards a second press."),
        read("g1-1", "/home/demo/shop/src/pages/checkout/index.tsx"),
        read("g1-2", "/home/demo/shop/src/pages/checkout/pay.tsx"),
        tool_item("g1-3", "Grep", "completed", json!({
            "input": { "pattern": "charge\\(", "path": "src" },
            "output": "Found 2 matches\n/home/demo/shop/src/pages/checkout/pay.tsx:\n  Line 11: const onPay = () => charge(order.id, order.total);\n/home/demo/shop/src/api/payments.ts:\n  Line 4: export async function charge(id: string, amount: number) {",
        })),
        read("g1-4", "/home/demo/shop/src/api/payments.ts"),
        read("g1-5", "/home/demo/shop/src/api/http.ts"),
        tool_item("g1-6", "Glob", "completed", json!({
            "input": { "pattern": "src/**/*.test.tsx" },
            "output": "/home/demo/shop/src/pages/checkout/pay.test.tsx\n/home/demo/shop/src/pages/orders/tabs.test.tsx",
        })),
        read("g1-7", "/home/demo/shop/src/pages/checkout/pay.test.tsx"),
        sh("g1-8", "pnpm test --run checkout", "FAIL src/pages/checkout/pay.test.tsx > pays once when pressed twice\nAssertionError: expected charge to be called 1 time, but got 2 times\n\nTests  1 failed | 3 passed (4)", 1, 4_100),
        think("g1-r2", "The failing test reproduces it. Guard the handler, and make the API call idempotent too."),
        edit("g1-9", "src/pages/checkout/pay.tsx", CHECKOUT_PATCH),
        edit("g1-10", "src/api/payments.ts", CHARGE_PATCH),
        tool_item("g1-11", "Grep", "completed", json!({
            "input": { "pattern": "charge\\(", "path": "src" },
            "output": "Found 1 match\n/home/demo/shop/src/pages/checkout/pay.tsx:\n  Line 15: await charge(order.id, order.total, { idempotencyKey: order.id });",
        })),
        edit("g1-12", "src/pages/checkout/pay.test.tsx", PATCH),
        sh("g1-13", "pnpm tsc --noEmit", "", 0, 5_800),
        sh("g1-14", "pnpm test --run checkout", "✓ src/pages/checkout/pay.test.tsx (4 tests) 52ms\n\nTests  4 passed (4)", 0, 3_900),
        tool_item("g1-15", "mcp__linear__get_issue", "completed", json!({
            "input": { "id": "SHOP-118" },
            "output": "SHOP-118 · Double charge on checkout · In Progress",
        })),
        tool_item("g1-16", "Task", "completed", json!({
            "input": { "description": "Check other payment buttons", "prompt": "Find other places that call charge() without a guard.", "subagent_type": "explore" },
            "output": "No other call sites: `charge` is only called from the checkout Pay button.",
            "child_session_id": "s2",
        })),
        read("g1-17", "/home/demo/shop/src/api/refunds.ts"),
        sh("g1-18", "git diff --stat", " src/api/payments.ts               |  8 ++++++--\n src/pages/checkout/pay.test.tsx   | 14 ++++++++++++++\n src/pages/checkout/pay.tsx        |  8 ++++++--\n 3 files changed, 26 insertions(+), 4 deletions(-)", 0, 300),
        sh("g1-19", "pnpm lint src/pages/checkout", "", 0, 2_200),
        read("g1-20", "/home/demo/shop/CHANGELOG.md"),
        words("a2", Assistant, "Found it: the Pay handler had no in-flight guard, so a second press sent a second charge. I disabled the handler while a charge is in flight and sent an `Idempotency-Key` with every charge, so the server drops a repeat even from another tab. A new test presses Pay twice and expects one charge; the checkout tests pass."),
        words("u2", User, "Does the refund path need the same key?"),
        words("a3", Assistant, "Checking the refund handler."),
        // One call between two messages.
        read("g2-1", "/home/demo/shop/src/api/refunds.ts"),
        words("a4", Assistant, "No: `createRefund` already sends the order's key, so a repeated refund is dropped the same way."),
        words("u3", User, "Great. Run the whole suite, then commit."),
        words("a5", Assistant, "Running the full suite first."),
        sh("g3-1", "pnpm test --run", "Test Files  38 passed (38)\n     Tests  412 passed (412)", 0, 48_000),
        sh("g3-2", "pnpm lint", "", 0, 9_400),
        think("g3-r1", "All green. Stage the three files and commit with a message that names the bug."),
        sh("g3-3", "git add src/api/payments.ts src/pages/checkout/pay.tsx src/pages/checkout/pay.test.tsx", "", 0, 120),
    ];
    let commit = "git commit -m \"fix(checkout): charge once when Pay is pressed twice\"";
    match phase {
        GroupsPhase::Sealed => {
            items.push(sh("g3-4", commit, "[main 4f1c2ab] fix(checkout): charge once when Pay is pressed twice\n 3 files changed, 26 insertions(+), 4 deletions(-)", 0, 400));
            items.push(words("a6", Assistant, "Committed as `4f1c2ab`: the full suite (412 tests) and lint pass."));
        }
        GroupsPhase::Live => items.push(tool_item("g3-4", "Bash", "running", json!({
            "input": { "command": "pnpm test --run --coverage" },
            "output": " RUN  v2.1.3 /home/demo/shop\n ✓ src/api/payments.test.ts (6 tests)",
            "time": { "ran": 1_000 },
        }))),
        GroupsPhase::Approval => items.push(tool_item("g3-4", "Bash", "pending", json!({
            "input": { "command": commit },
        }))),
    }
    items
}

fn commit_permission() -> PermissionRequest {
    serde_json::from_value(json!({
        "id": "perm-commit", "asid": "s1", "action": "bash",
        "resources": ["git commit -m \"fix(checkout): charge once when Pay is pressed twice\""],
        "prompt": "git commit -m \"fix(checkout): charge once when Pay is pressed twice\"",
        "source_tool_call_id": "g3-4",
        "options": [
            { "index": 0, "label": "Allow once", "decision": "allow" },
            { "index": 1, "label": "Deny", "decision": "deny" },
        ],
    }))
    .expect("demo permission")
}

fn groups_state(s: &mut UiState, phase: GroupsPhase) {
    base(s);
    // The calls below are Claude Code's own tools (Read, Grep, Bash, Edit,
    // Task), so the session is a Claude Code one, on a Claude model.
    s.agents.push(agent("claude", "Claude Code", true));
    s.catalog = Some(composer_catalog());
    if let Some(info) = s.sessions.iter_mut().find(|i| i.asid.0 == "s1") {
        info.agent_id = "claude".into();
        info.model = Some(muqun_gateway::agents::ModelRef {
            provider_id: "anthropic".into(),
            model_id: "opus".into(),
            variant: Some("medium".into()),
        });
        info.mode = Some("default".into());
        info.title = "Fix the double charge".into();
        info.status = if phase == GroupsPhase::Sealed {
            muqun_gateway::agents::AgentSessionStatus::Idle
        } else {
            muqun_gateway::agents::AgentSessionStatus::Busy
        };
    }
    let permissions = if phase == GroupsPhase::Approval {
        vec![commit_permission()]
    } else {
        vec![]
    };
    s.open_session_current(&s.sessions[0].asid.0.clone());
    s.apply_updates(vec![crate::model::inbox::Update::Snapshot(Box::new(
        muqun_gateway::agents::ports::AgentSessionSnapshot {
            info: s.sessions[0].clone(),
            timeline: groups_items(phase),
            permissions,
            forms: vec![],
            inbox: vec![],
            seq: 1,
        },
    ))]);
    if let Some(tl) = s.timelines.get_mut("s1") {
        tl.earlier_exhausted = true;
    }
    s.mode = Mode::Session;
    s.right_open = false;
    s.right.set_open(false);
    s.demo = true;
}

fn tool_group_scenes() -> Vec<Scene> {
    vec![
        ("tool-groups", |s| groups_state(s, GroupsPhase::Sealed)),
        ("tool-groups-live", |s| groups_state(s, GroupsPhase::Live)),
        ("tool-groups-approval", |s| groups_state(s, GroupsPhase::Approval)),
        // The twenty-call group opened, its failed run selected.
        ("tool-groups-open", |s| {
            groups_state(s, GroupsPhase::Sealed);
            if let Some(tl) = s.timelines.get_mut("s1") {
                tl.flip("grp-g1-r1");
                tl.selected = Some("g1-8".into());
            }
        }),
        // Settings → General → Group tool calls off: the flat list.
        ("tool-groups-flat", |s| {
            s.cfg.general.flat_tool_calls = true;
            groups_state(s, GroupsPhase::Sealed);
        }),
        ("tool-groups-zh", |s| {
            groups_state(s, GroupsPhase::Live);
            s.cfg.general.language = crate::config::Language::ZhCn;
        }),
    ]
}
