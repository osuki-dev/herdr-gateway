// Remote file scenes (included into `scenes.rs`): a session on this computer
// that ran a command on the linked Mac and then named a file there. The
// lookup's states are reached through the real click and answer handlers;
// only the answers the linked computers would give are made up.

const MAC_SHOT: &str = "/Users/okk/muqun/desktop-native-actual.png";

fn remote_files_state(s: &mut UiState) {
    use TimelineRole::{Assistant, User};
    base(s);
    for (id, name) in [("mini-id", "mini"), ("studio-id", "studio")] {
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
    let items = vec![
        item("u1", User, AgentPart::Text {
            text: "Take a screenshot of the native app on the Mac and show me.".into(),
        }),
        tool_item("x1", "mcp__muqun__exec_run", "completed", json!({
            "input": { "command": "screencapture -x ~/muqun/desktop-native-actual.png && ls ~/muqun/*.png", "cwd": "~", "machine": "mini" },
            "output": { "state": "done", "exit_code": 0, "stdout_tail": MAC_SHOT, "machine": "mini", "server_id": "mini-id",
                "files": [{ "path": MAC_SHOT, "name": "desktop-native-actual.png", "size": 48_213 }] },
        })),
        tool_item("x2", "mcp__muqun__exec_run", "completed", json!({
            "input": { "command": "ls ~/muqun", "cwd": "~", "machine": "studio" },
            "output": { "state": "done", "exit_code": 0, "stdout_tail": "notes.md", "machine": "studio", "server_id": "studio-id" },
        })),
        item("a1", Assistant, AgentPart::Text {
            text: format!("Saved the screenshot to [{MAC_SHOT}]({MAC_SHOT}). The window renders at its native size."),
        }),
    ];
    s.open_session_current(&s.sessions[0].asid.0.clone());
    s.apply_updates(vec![crate::model::inbox::Update::Snapshot(Box::new(
        muqun_gateway::agents::ports::AgentSessionSnapshot {
            info: s.sessions[0].clone(),
            timeline: items,
            permissions: vec![],
            forms: vec![],
            inbox: vec![],
            seq: 1,
        },
    ))]);
    s.mode = Mode::Session;
    s.draft = TextEdit::new("");
}

/// The prose link clicked: the file is not here, so the linked computers
/// are asked, and these answers come back.
fn remote_files_lookup(s: &mut UiState, answers: &[(&str, crate::hub::FileProbe)]) {
    remote_files_state(s);
    s.open_timeline_file(MAC_SHOT);
    let attempt = s.file_lookup_attempts;
    s.apply_updates(
        answers
            .iter()
            .map(|(computer, probe)| crate::model::inbox::Update::FileProbed {
                attempt,
                computer: computer.to_string(),
                probe: probe.clone(),
            })
            .collect(),
    );
    s.demo = true;
}

fn found_shot() -> crate::hub::FileProbe {
    crate::hub::FileProbe::Found { name: "desktop-native-actual.png".into(), size: Some(48_213) }
}

fn remote_file_scenes() -> Vec<Scene> {
    use crate::hub::FileProbe;
    vec![
        ("remote-file-looking", |s| remote_files_lookup(s, &[])),
        // Neither computer the session used has it: the others wait for
        // the owner's word.
        ("remote-file-widen", |s| {
            remote_files_lookup(
                s,
                &[("mini-id", FileProbe::Missing), ("studio-id", FileProbe::Missing)],
            );
            s.demo = false;
            s.cfg.computers.insert(
                "lab-id".into(),
                crate::config::ComputerProfile {
                    name: "lab".into(),
                    url: Some("http://lab.example:23847".into()),
                    token: Some("scene".into()),
                    ..Default::default()
                },
            );
            if let Some(lookup) = s.file_lookup.as_mut() {
                lookup.others = vec!["lab-id".into()];
            }
            s.demo = true;
        }),
        ("remote-file-picker", |s| {
            remote_files_lookup(s, &[("mini-id", found_shot()), ("studio-id", found_shot())])
        }),
        ("remote-file-unreachable", |s| {
            remote_files_lookup(
                s,
                &[("mini-id", FileProbe::Unreachable), ("studio-id", FileProbe::Missing)],
            )
        }),
        // The exec.run card's file row clicked: it names the Mac, whose
        // bytes arrive and are drawn.
        ("remote-file-image", |s| {
            remote_files_state(s);
            s.open_timeline_file_on(MAC_SHOT, Some("mini-id"));
            s.apply_updates(vec![crate::model::inbox::Update::ComputerFileLoaded {
                computer: "mini-id".into(),
                path: MAC_SHOT.into(),
                result: Ok(crate::hub::RemoteFile {
                    name: "desktop-native-actual.png".into(),
                    mime: Some("image/png".into()),
                    size: None,
                    bytes: std::fs::read(SCENE_PICTURE).unwrap_or_default(),
                }),
            }]);
            s.demo = true;
        }),
    ]
}

