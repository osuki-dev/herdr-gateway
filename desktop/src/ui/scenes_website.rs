// Website scenes (included into `scenes.rs`): the states muqun.dev shows,
// with neutral demo content only -- a fictional "shop" project and two
// linked computers named "studio" and "laptop". Used for the website's
// screenshots, rendered by `scripts/shots.ts` in the website repository.

/// A picture the website scene shows as coming from the laptop. Set
/// `MUQUN_SCENE_REMOTE_PICTURE` to a PNG; the theme artwork stands in otherwise.
fn website_picture() -> String {
    std::env::var("MUQUN_SCENE_REMOTE_PICTURE").unwrap_or_else(|_| SCENE_PICTURE.to_string())
}

fn website_computers(s: &mut UiState) {
    for (id, name) in [("studio-id", "studio"), ("laptop-id", "laptop")] {
        s.cfg.computers.insert(
            id.into(),
            crate::config::ComputerProfile {
                name: name.into(),
                url: Some(format!("http://{name}.example:23847")),
                token: Some("scene".into()),
                ..Default::default()
            },
        );
    }
}

fn website_sidebar(s: &mut UiState) {
    let titles = [
        ("s1", "Fix the double charge"),
        ("s2", "Review the release notes"),
        ("s3", "Translate the receipt emails"),
    ];
    for (asid, title) in titles {
        if let Some(info) = s.sessions.iter_mut().find(|i| i.asid.0 == asid) {
            info.title = title.into();
        }
    }
}

/// The shop's dev server and its tests, as a kept terminal would show them.
fn shop_fixture(_cols: u16, _rows: u16) -> Vec<u8> {
    let mut o = String::from("\x1b]2;~/shop\x07");
    let prompt = |o: &mut String, cmd: &str| {
        o.push_str("\x1b[1;32mdemo\x1b[0m \x1b[1;34m~/shop\x1b[0m \x1b[35mmain\x1b[0m \x1b[1m$\x1b[0m ");
        o.push_str(cmd);
        o.push_str("\r\n");
    };
    prompt(&mut o, "bun test checkout");
    o.push_str("bun test v1.4.2\r\n\r\n");
    o.push_str("src/pages/checkout/pay.test.tsx:\r\n");
    o.push_str("\x1b[32m✓\x1b[0m pressing Pay twice charges once \x1b[2m[38ms]\x1b[0m\r\n");
    o.push_str("\x1b[32m✓\x1b[0m a failed charge enables Pay again \x1b[2m[12ms]\x1b[0m\r\n");
    o.push_str("\x1b[32m✓\x1b[0m sends the order id as the idempotency key \x1b[2m[4ms]\x1b[0m\r\n");
    o.push_str("src/api/refunds.test.ts:\r\n");
    o.push_str("\x1b[32m✓\x1b[0m a repeated refund is dropped \x1b[2m[9ms]\x1b[0m\r\n\r\n");
    o.push_str(" \x1b[32m4 pass\x1b[0m\r\n \x1b[2m0 fail\x1b[0m\r\nRan 4 tests across 2 files. \x1b[2m[311ms]\x1b[0m\r\n");
    prompt(&mut o, "git log --oneline -3");
    o.push_str("\x1b[33m4f1c2ab\x1b[0m fix(checkout): charge once when Pay is pressed twice\r\n");
    o.push_str("\x1b[33m9d07e31\x1b[0m feat(receipts): send the receipt in the buyer's language\r\n");
    o.push_str("\x1b[33m2be8c40\x1b[0m chore: update the payment client\r\n");
    prompt(&mut o, "");
    o.truncate(o.len() - 2);
    o.into_bytes()
}

/// The same shell after the Gateway restarted: its scrollback is intact and
/// its history shows it is the same shell, not a new one.
fn shop_fixture_after(cols: u16, rows: u16) -> Vec<u8> {
    let mut o = shop_fixture(cols, rows);
    o.extend_from_slice(b"history 3\r\n   41  bun test checkout\r\n   42  git log --oneline -3\r\n   43  history 3\r\n");
    o.extend_from_slice("\x1b[1;32mdemo\x1b[0m \x1b[1;34m~/shop\x1b[0m \x1b[35mmain\x1b[0m \x1b[1m$\x1b[0m".as_bytes());
    o
}

fn website_terminals(s: &mut UiState) {
    groups_state(s, GroupsPhase::Sealed);
    website_sidebar(s);
    s.term.fixture = Some(shop_fixture);
    s.term.open = true;
    s.term.pane.set_open(true);
    s.term.pane.set_width(620.0);
    s.term.sink.focused = true;
    s.term.tabs = vec![
        super::terminal_panel::TermTab {
            id: 1,
            session: None,
            frame: None,
            cwd: std::path::PathBuf::from("/home/demo/shop"),
            title: Some("~/shop".into()),
            pending_command: None,
        },
        super::terminal_panel::TermTab {
            id: 2,
            session: None,
            frame: None,
            cwd: std::path::PathBuf::from("/home/demo/shop"),
            title: Some("bun run dev".into()),
            pending_command: None,
        },
        super::terminal_panel::TermTab {
            id: 3,
            session: None,
            frame: None,
            cwd: std::path::PathBuf::from("/home/demo/shop"),
            title: Some("laptop: ~/shop".into()),
            pending_command: None,
        },
    ];
    s.term.next_tab_id = 4;
    s.term.active_tab = 0;
}

/// A session on this computer that looked at the checkout page on the
/// laptop: the screenshot shows inline, labelled with the computer it is on.
fn website_remote_pictures(s: &mut UiState) {
    use crate::model::media::{Picture, PictureKey};
    use TimelineRole::{Assistant, User};
    base(s);
    website_sidebar(s);
    website_computers(s);
    if let Some(info) = s.sessions.iter_mut().find(|i| i.asid.0 == "s1") {
        info.status = muqun_gateway::agents::AgentSessionStatus::Idle;
    }
    let shot = "/home/demo/shop/shots/checkout-after.png";
    let items = vec![
        item("u1", User, AgentPart::Text {
            text: "Show me Pay on the laptop while a charge is in flight.".into(),
        }),
        tool_item("x1", "mcp__muqun__exec_run", "completed", json!({
            "input": { "command": "bun run shot /checkout --press pay --out shots/checkout-after.png", "cwd": "~/shop", "machine": "laptop" },
            "output": { "state": "done", "exit_code": 0, "stdout_tail": shot, "machine": "laptop", "server_id": "laptop-id",
                "files": [{ "path": shot, "name": "checkout-after.png", "size": 184_320 }] },
        })),
        item("a1", Assistant, AgentPart::Text {
            text: "Here it is on the laptop. Pay turns into a disabled \"Paying…\" button until the charge returns, so a second press does nothing.".into(),
        }),
        item("u2", User, AgentPart::Text { text: "Good. Does the receipt email on studio still render?".into() }),
        tool_item("x2", "mcp__muqun__exec_run", "completed", json!({
            "input": { "command": "bun run mail:preview receipt", "cwd": "~/shop", "machine": "studio" },
            "output": { "state": "done", "exit_code": 0, "stdout_tail": "Wrote previews/receipt.html", "machine": "studio", "server_id": "studio-id" },
        })),
        item("a2", Assistant, AgentPart::Text {
            text: "Yes: on studio the receipt renders with the new total.".into(),
        }),
    ];
    s.open_session_current(&s.sessions[0].asid.0.clone());
    s.apply_updates(vec![crate::model::inbox::Update::Snapshot(Box::new(
        muqun_gateway::agents::ports::AgentSessionSnapshot {
            info: s.sessions[0].clone(),
            timeline: items.clone(),
            permissions: vec![],
            forms: vec![],
            inbox: vec![],
            seq: 2,
        },
    ))]);
    if let Some(tl) = s.timelines.get_mut("s1") {
        tl.earlier_exhausted = true;
    }
    let asid = s.sessions[0].asid.0.clone();
    let mut answers = Vec::new();
    for row in &items {
        let call = match &row.part {
            AgentPart::Tool(call) => Some(call),
            _ => None,
        };
        for p in super::parts::images::elsewhere(s, &asid, row, call) {
            let Ok(computers) = s.picture_sources(&asid, &p.path, p.origin.as_deref()) else {
                continue;
            };
            let key = PictureKey { path: p.path.clone(), computers };
            s.picture(&key, None);
            if p.path.ends_with(".png") {
                answers.push(crate::model::inbox::Update::ComputerPicture {
                    key,
                    picture: Picture::Ready { computer: "laptop-id".into(), file: website_picture().into() },
                });
            }
        }
    }
    s.apply_updates(answers);
    s.mode = Mode::Session;
    s.right_open = false;
    s.right.set_open(false);
    s.draft = TextEdit::new("");
    s.demo = true;
}

fn website_scenes() -> Vec<Scene> {
    vec![
        ("web-session", |s| {
            groups_state(s, GroupsPhase::Sealed);
            website_sidebar(s);
        }),
        ("web-session-live", |s| {
            groups_state(s, GroupsPhase::Live);
            website_sidebar(s);
        }),
        ("web-terminals", website_terminals),
        // The film's terminal beat: the Gateway goes away, then the same
        // terminal is back with its scrollback.
        ("film-terminals-down", |s| {
            website_terminals(s);
            s.hub_down = Some("Connection refused (os error 111)".into());
        }),
        ("film-terminals-back", |s| {
            website_terminals(s);
            s.term.fixture = Some(shop_fixture_after);
        }),
        ("film-gateway-installing", |s| {
            home_first(s);
            s.show_gateway_setup(crate::platform::gateway_bootstrap::Status::Downloading {
                received: 21_400_000,
                total: 32_000_000,
            });
        }),
        ("film-gateway-ready", |s| {
            home_first(s);
            s.show_gateway_setup(crate::platform::gateway_bootstrap::Status::Verifying);
            s.show_gateway_setup(crate::platform::gateway_bootstrap::Status::Ready);
        }),
        ("web-remote", website_remote_pictures),
        ("web-gateway-required", |s| {
            home_first(s);
            s.show_gateway_setup(crate::platform::gateway_bootstrap::Status::Missing(
                crate::platform::gateway_bootstrap::Remedy::Install,
            ));
        }),
    ]
}
