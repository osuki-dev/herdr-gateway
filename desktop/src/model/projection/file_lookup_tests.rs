//! A file reference opens on the computer it is on: the click
//! (`UiState::open_timeline_file*`), the core's requests to each linked
//! computer (`Command::LocateFile`, `Command::ReadComputerFile`) and the
//! answers back in the UI, against fake linked gateways at the HTTP wire and
//! once against a real `muqun-gateway`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use muqun_gateway::agents::{AgentPart, TimelineItem, TimelineRole};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::tests::test_core;
use super::Core;
use crate::config::{ComputerProfile, SaveTargets};
use crate::hub::FileProbe;
use crate::model::commands::{self, Command, CommandReceiver};
use crate::ui::file_lookup::{self, Family, Outcome};
use crate::ui::viewer::Body;
use crate::ui::UiState;

/// A linked computer's gateway at the wire: `/api/meta`, the `files.present`
/// policy over `files` (path → bytes) and the asset read. `answers_as` is
/// the `server_id` it puts in its answers; `capable` whether it declares
/// `mcp_file_present_v1`.
async fn fake_computer(answers_as: &str, capable: bool, files: &[(&str, Vec<u8>)]) -> String {
    fake_computer_counted(answers_as, capable, files).await.0
}

/// [`fake_computer`], and how many times a file's bytes were read from it.
/// Special contents: `HUGE` says it weighs 26 MiB; `ENDLESS` gives no size
/// and sends 26 MiB; `LINK` answers that the path resolved elsewhere.
async fn fake_computer_counted(
    answers_as: &str,
    capable: bool,
    files: &[(&str, Vec<u8>)],
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = reads.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answers_as = answers_as.to_string();
    let files: Arc<Vec<(String, Vec<u8>)>> = Arc::new(
        files
            .iter()
            .map(|(path, bytes)| (path.to_string(), bytes.clone()))
            .collect(),
    );
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (answers_as, files, counted) = (answers_as.clone(), files.clone(), counted.clone());
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut words = line.split_whitespace();
                let (method, target) = (
                    words.next().unwrap_or("").to_string(),
                    words.next().unwrap_or("").to_string(),
                );
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if stream.read_line(&mut header).await.unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = header.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; length];
                let _ = stream.read_exact(&mut body).await;
                let (status, bytes): (u16, Vec<u8>) = match (method.as_str(), target.as_str()) {
                    ("GET", "/api/meta") => {
                        let caps = if capable {
                            json!(["agent_file_assets", "mcp_file_present_v1"])
                        } else {
                            json!(["agent_file_assets"])
                        };
                        (200, json!({ "capabilities": caps }).to_string().into())
                    }
                    ("POST", "/api/mcp/files/present") if capable => {
                        let asked: Value = serde_json::from_slice(&body).unwrap_or_default();
                        let path = asked["path"].as_str().unwrap_or_default();
                        match files.iter().position(|(p, _)| p == path) {
                            Some(at) => {
                                let bytes = &files[at].1;
                                let mut file = json!({"id": format!("as_{at}"),
                                    "path": if bytes == b"LINK" { "/etc/elsewhere.png" } else { path },
                                    "size": if bytes == b"HUGE" { 26 << 20 } else { bytes.len() },
                                    "name": path.rsplit('/').next(), "mime": "image/png"});
                                if bytes == b"ENDLESS" {
                                    file.as_object_mut().unwrap().remove("size");
                                }
                                (
                                    200,
                                    json!({"state": "done", "server_id": answers_as, "machine": "m",
                                        "files": [file]})
                                    .to_string()
                                    .into(),
                                )
                            }
                            None => (
                                404,
                                json!({"error": {"code": "file_not_found"}})
                                    .to_string()
                                    .into(),
                            ),
                        }
                    }
                    ("GET", asset) if asset.starts_with("/api/assets/as_") => {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let at: usize = asset
                            .trim_start_matches("/api/assets/as_")
                            .trim_end_matches("/content")
                            .parse()
                            .unwrap_or(0);
                        let bytes = files.get(at).map(|f| f.1.clone()).unwrap_or_default();
                        if bytes == b"ENDLESS" {
                            (200, vec![0u8; 26 << 20])
                        } else {
                            (200, bytes)
                        }
                    }
                    _ => (404, b"{}".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let stream = stream.get_mut();
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&bytes).await;
            });
        }
    });
    (url, reads)
}

/// Nothing listens here.
const DOWN: &str = "http://127.0.0.1:1";

fn png() -> Vec<u8> {
    let mut bytes = Vec::new();
    image::RgbaImage::from_pixel(3, 2, image::Rgba([200, 40, 40, 255]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

/// The desktop's view of one linked computer.
fn profile(name: &str, url: &str) -> ComputerProfile {
    ComputerProfile {
        name: name.into(),
        url: Some(url.into()),
        token: Some("paired-token".into()),
        ..Default::default()
    }
}

/// `exec.run` on another computer, as the session's timeline holds it.
fn ran_on(id: &str, machine: &str, server_id: &str) -> TimelineItem {
    let call = serde_json::from_value(json!({
        "id": id, "name": "mcp__muqun__exec_run", "state": "completed", "status": "completed",
        "input": {"command": "ls", "cwd": "~", "machine": machine},
        "output": {"state": "done", "exit_code": 0, "stdout_tail": "ok",
            "machine": machine, "server_id": server_id},
    }))
    .unwrap();
    TimelineItem {
        id: id.into(),
        message_id: format!("m-{id}"),
        role: TimelineRole::Assistant,
        part: AgentPart::Tool(call),
        seq: 1,
        updated_ms: 0,
        ordinal: 0,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    }
}

/// A desktop whose selected session runs on this computer, the core it
/// talks to, and the linked computers both know.
fn desktop(
    computers: &[(&str, ComputerProfile)],
    items: Vec<TimelineItem>,
) -> (UiState, Arc<Core>, CommandReceiver) {
    let (tx, rx) = commands::channel();
    let mut ui = UiState::new(tx);
    ui.cfg.general.files_in_editor = false;
    let core = test_core();
    for (id, profile) in computers {
        ui.cfg.computers.insert(id.to_string(), profile.clone());
    }
    core.config.change_targets(SaveTargets::COMPUTERS, |cfg| {
        for (id, profile) in computers {
            cfg.computers.insert(id.to_string(), profile.clone());
        }
    });
    ui.sessions.push(
        serde_json::from_value(json!({
            "asid": "here", "agent_id": "codex", "title": "t", "status": "idle",
            "directory": "/tmp", "updated_ms": 1,
        }))
        .unwrap(),
    );
    ui.selected = Some("here".into());
    ui.timelines
        .entry("here".into())
        .or_default()
        .replace(items);
    (ui, core, rx)
}

/// Run what the UI asked of the core and hand the answers back, until
/// nothing is on its way. The commands run, in order.
async fn settle(ui: &mut UiState, core: &Arc<Core>, rx: &mut CommandReceiver) -> Vec<Command> {
    let mut ran = Vec::new();
    for _ in 0..200 {
        let mut idle = true;
        while let Ok(command) = rx.try_recv() {
            if matches!(
                command,
                Command::LocateFile { .. }
                    | Command::ReadComputerFile { .. }
                    | Command::LoadComputerPicture(_)
            ) {
                idle = false;
                ran.push(command.clone());
                core.clone().run(command).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let updates = core.inbox.take();
        idle &= updates.is_empty();
        ui.apply_updates(updates);
        let looking = ui
            .file_lookup
            .as_ref()
            .is_some_and(|l| matches!(l.outcome(), Outcome::Looking(_)));
        let loading = ui
            .viewer
            .as_ref()
            .is_some_and(|v| matches!(v.body, Body::Loading))
            || ui
                .pictures
                .borrow()
                .values()
                .any(|p| *p == crate::model::media::Picture::Loading);
        if idle && !looking && !loading {
            break;
        }
    }
    ran
}

fn shown(ui: &UiState) -> (Option<&str>, Option<&str>) {
    let v = ui.viewer.as_ref().expect("the viewer is open");
    (v.remote_computer.as_deref(), v.remote_path.as_deref())
}

#[tokio::test]
async fn a_file_on_this_computer_opens_here_without_asking_any_other() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().canonicalize().unwrap().join("notes.md");
    std::fs::write(&file, "# here").unwrap();
    let mini = fake_computer("mini-id", true, &[(file.to_str().unwrap(), b"x".to_vec())]).await;
    let (mut ui, core, mut rx) = desktop(&[("mini-id", profile("mini", &mini))], vec![]);

    ui.open_timeline_file(&format!("{}:12", file.display()));
    let ran = settle(&mut ui, &core, &mut rx).await;

    assert!(ran.is_empty(), "nothing asked of another computer: {ran:?}");
    let v = ui.viewer.as_ref().unwrap();
    assert_eq!(v.path.as_deref(), Some(file.as_path()));
    assert_eq!(v.remote_computer, None);
}

#[tokio::test]
async fn a_reference_that_names_its_computer_opens_there_without_its_position() {
    let path = "/Users/okk/muqun/desktop-native-actual.png";
    let mini = fake_computer("mini-id", true, &[(path, png())]).await;
    // Another computer has a file at that path too: the origin decides.
    let studio = fake_computer("studio-id", true, &[(path, b"other".to_vec())]).await;
    let (mut ui, core, mut rx) = desktop(
        &[
            ("mini-id", profile("mini", &mini)),
            ("studio-id", profile("studio", &studio)),
        ],
        vec![
            ran_on("t1", "mini", "mini-id"),
            ran_on("t2", "studio", "studio-id"),
        ],
    );

    ui.open_timeline_file_on(&format!("{path}:3:1"), Some("mini-id"));
    let ran = settle(&mut ui, &core, &mut rx).await;

    assert!(matches!(
        ran.as_slice(),
        [Command::ReadComputerFile { computer, path: asked }] if computer == "mini-id" && asked == path
    ));
    assert_eq!(shown(&ui), (Some("mini-id"), Some(path)));
    // The picture is drawn from the bytes the computer sent.
    let v = ui.viewer.as_ref().unwrap();
    assert!(matches!(v.body, Body::Image(None)), "{:?}", v.body);
    let cached = v.path.as_deref().expect("a local copy to draw");
    assert_eq!(image::image_dimensions(cached).unwrap(), (3, 2));
}

#[tokio::test]
async fn a_bare_path_missing_here_opens_on_the_one_computer_that_has_it() {
    let path = "/Users/okk/muqun/desktop-native-actual.png";
    let mini = fake_computer("mini-id", true, &[(path, png())]).await;
    let studio = fake_computer("studio-id", true, &[]).await;
    let (mut ui, core, mut rx) = desktop(
        &[
            ("mini-id", profile("mini", &mini)),
            ("studio-id", profile("studio", &studio)),
        ],
        vec![
            ran_on("t1", "mini", "mini-id"),
            ran_on("t2", "studio", "studio-id"),
        ],
    );

    ui.open_timeline_file(&format!("{path}#L4"));
    let ran = settle(&mut ui, &core, &mut rx).await;

    assert!(matches!(&ran[0], Command::LocateFile { path: asked, .. } if asked == path));
    assert!(ui.file_lookup.is_none());
    assert_eq!(shown(&ui), (Some("mini-id"), Some(path)));
    assert!(matches!(
        ui.viewer.as_ref().unwrap().body,
        Body::Image(None)
    ));
}

#[tokio::test]
async fn a_path_on_two_computers_is_offered_to_choose_from_with_the_sessions_own_first() {
    let path = "/Users/okk/report.pdf";
    let mini = fake_computer("mini-id", true, &[(path, b"%PDF mini".to_vec())]).await;
    let studio = fake_computer("studio-id", true, &[(path, b"%PDF studio".to_vec())]).await;
    // The session ran a command on studio last, so studio is asked first
    // though mini sorts first by name.
    let (mut ui, core, mut rx) = desktop(
        &[
            ("mini-id", profile("mini", &mini)),
            ("studio-id", profile("studio", &studio)),
        ],
        vec![
            ran_on("t1", "mini", "mini-id"),
            ran_on("t2", "studio", "studio-id"),
        ],
    );

    ui.open_timeline_file(path);
    let ran = settle(&mut ui, &core, &mut rx).await;

    assert!(matches!(
        &ran[0],
        Command::LocateFile { computers, .. } if computers == &["studio-id", "mini-id"]
    ));
    assert!(
        ui.viewer.is_none(),
        "nothing opened before the owner chooses"
    );
    let lookup = ui.file_lookup.as_ref().unwrap();
    assert_eq!(
        lookup.outcome(),
        Outcome::Choose(vec!["studio-id".into(), "mini-id".into()])
    );
    let choices = ui.file_lookup_summary().unwrap().choices;
    assert_eq!(
        choices,
        [
            ("studio-id".to_string(), "studio".to_string()),
            ("mini-id".to_string(), "mini".to_string())
        ]
    );

    ui.open_looked_up("mini-id");
    settle(&mut ui, &core, &mut rx).await;
    assert_eq!(shown(&ui), (Some("mini-id"), Some(path)));
    assert!(ui.file_lookup.is_none());
}

#[tokio::test]
async fn an_unreachable_computer_is_reported_as_unreachable_not_as_missing() {
    let path = "/Users/okk/muqun/desktop-native-actual.png";
    let studio = fake_computer("studio-id", true, &[]).await;
    let old = fake_computer("old-id", false, &[(path, png())]).await;
    // Answers for a file it has, but as another computer.
    let impostor = fake_computer("mini-id", true, &[(path, png())]).await;
    let (mut ui, core, mut rx) = desktop(
        &[
            ("mini-id", profile("mini", DOWN)),
            ("studio-id", profile("studio", &studio)),
            ("old-id", profile("old", &old)),
            ("imp-id", profile("imp", &impostor)),
        ],
        vec![
            ran_on("t1", "mini", "mini-id"),
            ran_on("t2", "studio", "studio-id"),
            ran_on("t3", "old", "old-id"),
            ran_on("t4", "imp", "imp-id"),
        ],
    );

    ui.open_timeline_file(path);
    settle(&mut ui, &core, &mut rx).await;

    assert!(ui.viewer.is_none());
    let lookup = ui
        .file_lookup
        .as_ref()
        .expect("the failure stays on screen");
    assert_eq!(lookup.outcome(), Outcome::Failed);
    let answers: HashMap<&str, &FileProbe> = lookup
        .asked
        .iter()
        .map(|(c, p)| (c.as_str(), p.as_ref().unwrap()))
        .collect();
    assert_eq!(answers["mini-id"], &FileProbe::Unreachable);
    assert_eq!(answers["studio-id"], &FileProbe::Missing);
    assert_eq!(answers["old-id"], &FileProbe::Unsupported);
    assert_eq!(answers["imp-id"], &FileProbe::Refused);
    assert!(ui.file_lookup_summary().unwrap().retry);

    // Asking again asks the same computers, under a new attempt.
    ui.retry_lookup();
    let ran = settle(&mut ui, &core, &mut rx).await;
    assert!(matches!(&ran[0], Command::LocateFile { computers, .. } if computers.len() == 4));
}

#[tokio::test]
async fn a_late_answer_to_an_earlier_lookup_changes_nothing() {
    let (mut ui, _core, _rx) = desktop(
        &[("mini-id", profile("mini", DOWN))],
        vec![ran_on("t1", "mini", "mini-id")],
    );
    ui.open_timeline_file("/Users/okk/a.png");
    let first = ui.file_lookup.as_ref().unwrap().attempt;
    ui.retry_lookup();
    ui.file_probed(
        first,
        "mini-id",
        FileProbe::Found {
            name: "a.png".into(),
            size: None,
        },
    );
    assert!(ui.viewer.is_none());
    assert!(matches!(
        ui.file_lookup.as_ref().unwrap().outcome(),
        Outcome::Looking(_)
    ));
}

#[test]
fn a_paths_shape_skips_computers_that_cannot_have_it() {
    let paired = [
        "linux-box".to_string(),
        "mac".to_string(),
        "unknown".to_string(),
    ];
    let os = |c: &str| match c {
        "linux-box" => Some(Family::Linux),
        "mac" => Some(Family::Mac),
        _ => None,
    };
    assert_eq!(
        file_lookup::candidates("/Users/okk/a.png", &[], &paired, os),
        ["mac", "unknown"]
    );
    assert_eq!(
        file_lookup::candidates("/home/u/a.png", &["mac".into()], &paired, os),
        ["linux-box", "unknown"]
    );
    // A path whose shape says nothing asks everyone, the session's first.
    assert_eq!(
        file_lookup::candidates("/tmp/a.png", &["unknown".into()], &paired, os),
        ["unknown", "linux-box", "mac"]
    );
    assert!(file_lookup::is_rooted(r"C:\Users\okk\a.png"));
    assert_eq!(
        file_lookup::path_family(r"C:\Users\okk\a.png"),
        Some(Family::Windows)
    );
    assert!(!file_lookup::is_rooted("src/lib.rs"));
}

/// The real endpoint: a `muqun-gateway` with its own scratch home, asked
/// with the desktop's client the way a linked computer is.
#[cfg(unix)]
#[test]
fn a_real_gateway_hands_over_its_own_file_and_says_when_it_has_none() {
    let gateway = crate::term::gateway_tests::TestGateway::start();
    let home = gateway.home();
    std::fs::create_dir_all(home.join("muqun")).unwrap();
    std::fs::write(home.join("muqun/shot.png"), png()).unwrap();
    let credential = gateway.credential().unwrap();
    let server_id = crate::term::gateway_tests::SERVER_ID;
    let hub = crate::hub::RemoteHub::for_gateway(credential).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let file = hub
            .read_presented_file(server_id, "~/muqun/shot.png")
            .await
            .unwrap();
        assert_eq!(file.bytes, png());
        assert_eq!(
            hub.probe_file(server_id, "~/muqun/gone.png").await,
            FileProbe::Missing
        );
        // An answer is taken only from the computer it was asked of.
        assert_eq!(
            hub.probe_file("someone-else", "~/muqun/shot.png").await,
            FileProbe::Refused
        );
    });
}

#[tokio::test]
async fn in_a_session_on_another_computer_a_file_from_this_one_opens_here() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().canonicalize().unwrap().join("made-here.txt");
    std::fs::write(&file, "here").unwrap();
    let mini = fake_computer("mini-id", true, &[]).await;
    let (mut ui, core, mut rx) = desktop(&[("mini-id", profile("mini", &mini))], vec![]);
    ui.cfg.current_computer = "mini-id".into();

    // The result names this computer's own gateway, which is no paired
    // remote; the file is here.
    ui.open_timeline_file_on(file.to_str().unwrap(), Some("this-computer-id"));
    let sent: Vec<Command> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    settle(&mut ui, &core, &mut rx).await;

    assert!(
        !sent.iter().any(|c| matches!(
            c,
            Command::ReadRemoteFile { .. } | Command::LocateFile { .. }
        )),
        "{sent:?}"
    );
    let v = ui.viewer.as_ref().unwrap();
    assert_eq!(v.path.as_deref(), Some(file.as_path()));
    assert_eq!(v.remote_computer, None);
}

#[test]
fn in_a_session_on_another_computer_a_bare_path_goes_to_it_without_its_position() {
    let (tx, mut rx) = commands::channel();
    let mut ui = UiState::new(tx);
    ui.cfg.general.files_in_editor = false;
    ui.cfg.current_computer = "mini-id".into();
    ui.selected = Some("sess-remote".into());

    ui.open_timeline_file("/Users/mini/work/main.rs:12:5");

    let sent: Vec<Command> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        sent.iter().any(|c| matches!(c,
            Command::ReadRemoteFile { asid, path, computer }
                if asid.0 == "sess-remote" && computer == "mini-id" && path == "/Users/mini/work/main.rs")),
        "{sent:?}"
    );
    assert_eq!(
        shown(&ui),
        (Some("mini-id"), Some("/Users/mini/work/main.rs"))
    );
}

#[tokio::test]
async fn an_origin_the_session_never_ran_on_or_unknown_here_is_not_believed() {
    let path = "/Users/okk/muqun/desktop-native-actual.png";
    let mini = fake_computer("mini-id", true, &[(path, png())]).await;
    let studio = fake_computer("studio-id", true, &[(path, b"other".to_vec())]).await;
    let (mut ui, core, mut rx) = desktop(
        &[
            ("mini-id", profile("mini", &mini)),
            ("studio-id", profile("studio", &studio)),
        ],
        vec![ran_on("t1", "mini", "mini-id")],
    );

    // Paired, but the session never ran anything there; then unknown here.
    for origin in ["studio-id", "ghost-id"] {
        // The owner closes the viewer and clicks again in the session.
        ui.close_viewer();
        ui.selected = Some("here".into());
        ui.open_timeline_file_on(path, Some(origin));
        let ran = settle(&mut ui, &core, &mut rx).await;
        assert!(
            matches!(ran.as_slice(), [Command::LocateFile { computers, .. }, Command::ReadComputerFile { computer, .. }]
                if computers == &["mini-id"] && computer == "mini-id"),
            "{origin}: {ran:?}"
        );
        assert_eq!(shown(&ui), (Some("mini-id"), Some(path)), "{origin}");
    }
}

#[tokio::test]
async fn other_computers_are_asked_only_on_the_owners_word_and_offered_as_a_choice() {
    let path = "/Users/okk/muqun/desktop-native-actual.png";
    let studio = fake_computer("studio-id", true, &[(path, png())]).await;
    let (mut ui, core, mut rx) = desktop(&[("studio-id", profile("studio", &studio))], vec![]);

    ui.open_timeline_file(path);
    let ran = settle(&mut ui, &core, &mut rx).await;
    assert!(
        ran.is_empty(),
        "nothing asked of a computer the session never used: {ran:?}"
    );
    assert!(ui.viewer.is_none());
    assert!(ui.file_lookup_summary().unwrap().widen);

    ui.widen_lookup();
    let ran = settle(&mut ui, &core, &mut rx).await;
    assert!(
        matches!(&ran[0], Command::LocateFile { computers, .. } if computers == &["studio-id"])
    );
    // A single hit found by widening is still the owner's choice.
    assert!(ui.viewer.is_none());
    assert_eq!(
        ui.file_lookup.as_ref().unwrap().outcome(),
        Outcome::Choose(vec!["studio-id".into()])
    );
}

#[test]
fn an_answer_from_another_computer_never_fills_the_viewer() {
    let (tx, _rx) = commands::channel();
    let mut ui = UiState::new(tx);
    ui.cfg.general.files_in_editor = false;
    let path = "/Users/okk/notes.txt";
    ui.open_computer_file("mini-id", path);
    let file = |text: &str| crate::hub::RemoteFile {
        name: "notes.txt".into(),
        mime: Some("text/plain".into()),
        size: None,
        bytes: text.as_bytes().to_vec(),
    };
    ui.apply_updates(vec![
        crate::model::inbox::Update::ComputerFileLoaded {
            computer: "studio-id".into(),
            path: path.into(),
            result: Ok(file("studio's")),
        },
        crate::model::inbox::Update::RemoteFileLoaded {
            computer: "studio-id".into(),
            path: path.into(),
            result: Ok(file("studio's")),
        },
    ]);
    assert!(matches!(ui.viewer.as_ref().unwrap().body, Body::Loading));
    ui.apply_updates(vec![crate::model::inbox::Update::ComputerFileLoaded {
        computer: "mini-id".into(),
        path: path.into(),
        result: Ok(file("mini's")),
    }]);
    assert!(
        matches!(&ui.viewer.as_ref().unwrap().body, Body::Text { text, .. } if &**text == "mini's")
    );
}

/// A Muqun call that presented `path` from the computer `server_id`.
fn presented(id: &str, path: &str, server_id: &str) -> TimelineItem {
    let call = serde_json::from_value(json!({
        "id": id, "name": "mcp__muqun__files_present", "state": "completed", "status": "completed",
        "input": {"path": path, "machine": "mini"},
        "output": {"state": "done", "server_id": server_id, "machine": "mini",
            "files": [{"path": path, "name": "shot.png", "size": 10}]},
    }))
    .unwrap();
    let mut item = ran_on(id, "mini", server_id);
    item.part = AgentPart::Tool(call);
    item
}

/// What a row would show for the pictures of `item` that are elsewhere:
/// the computers asked, and the state, as the row's build asks for them.
fn shown_pictures(
    ui: &UiState,
    item: &TimelineItem,
) -> Vec<
    Result<
        (
            crate::model::media::PictureKey,
            crate::model::media::Picture,
        ),
        bool,
    >,
> {
    let call = match &item.part {
        AgentPart::Tool(call) => Some(call),
        _ => None,
    };
    crate::ui::parts::images::elsewhere(ui, "here", item, call)
        .into_iter()
        .map(|p| {
            let computers = ui.picture_sources("here", &p.path, p.origin.as_deref())?;
            let budget = (!p.presented).then_some("here");
            let key = crate::model::media::PictureKey {
                path: p.path,
                computers,
            };
            let state = ui.picture(&key, budget).ok_or(false)?;
            Ok((key, state))
        })
        .collect()
}

fn unique(path: &str) -> String {
    format!("/Users/okk/{}/{path}", uuid::Uuid::new_v4().simple())
}

#[tokio::test]
async fn a_picture_from_the_computer_a_call_ran_on_is_drawn_inline_and_fetched_once() {
    use crate::model::media::Picture;
    let path = unique("shot.png");
    let (mini, reads) = fake_computer_counted("mini-id", true, &[(&path, png())]).await;
    let item = presented("p1", &path, "mini-id");
    let (mut ui, core, mut rx) =
        desktop(&[("mini-id", profile("mini", &mini))], vec![item.clone()]);

    let first = shown_pictures(&ui, &item);
    let Ok((key, Picture::Loading)) = &first[0] else {
        panic!("{first:?}")
    };
    assert_eq!(key.computers, ["mini-id"]);
    settle(&mut ui, &core, &mut rx).await;
    let Ok((_, Picture::Ready { computer, file })) = &shown_pictures(&ui, &item)[0] else {
        panic!("not drawn")
    };
    assert_eq!(computer, "mini-id");
    assert_eq!(image::image_dimensions(file).unwrap(), (3, 2));
    // Drawn again (and after the desktop forgot it): the same file, read once.
    ui.pictures.borrow_mut().clear();
    shown_pictures(&ui, &item);
    settle(&mut ui, &core, &mut rx).await;
    assert!(matches!(
        &shown_pictures(&ui, &item)[0],
        Ok((_, Picture::Ready { .. }))
    ));
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_picture_on_a_computer_the_session_never_used_is_not_fetched() {
    let path = unique("shot.png");
    let studio = fake_computer("studio-id", true, &[(&path, png())]).await;
    // Named as studio's by the output, but the session never ran there.
    let item = presented("p1", &path, "studio-id");
    let text = TimelineItem {
        part: AgentPart::Text {
            text: format!("Here: ![shot]({path})"),
        },
        ..ran_on("a1", "x", "x")
    };
    let (mut ui, core, mut rx) = desktop(
        &[("studio-id", profile("studio", &studio))],
        vec![text.clone()],
    );

    for row in [&item, &text] {
        assert_eq!(
            shown_pictures(&ui, row),
            [Err(true)],
            "offered, not fetched"
        );
    }
    assert!(settle(&mut ui, &core, &mut rx).await.is_empty());
    assert!(ui.pictures.borrow().is_empty());
}

#[tokio::test]
async fn an_oversized_picture_says_so_instead_of_drawing() {
    use crate::model::media::Picture;
    let path = unique("huge.png");
    let mini = fake_computer("mini-id", true, &[(&path, b"HUGE".to_vec())]).await;
    let item = presented("p1", &path, "mini-id");
    let (mut ui, core, mut rx) =
        desktop(&[("mini-id", profile("mini", &mini))], vec![item.clone()]);

    shown_pictures(&ui, &item);
    settle(&mut ui, &core, &mut rx).await;
    assert!(matches!(
        &shown_pictures(&ui, &item)[0],
        Ok((_, Picture::TooLarge { computer })) if computer == "mini-id"
    ));
}

#[tokio::test]
async fn a_picture_answer_from_a_computer_not_asked_is_ignored() {
    use crate::model::media::{Picture, PictureKey};
    let path = unique("shot.png");
    let (mut ui, _core, _rx) = desktop(&[("mini-id", profile("mini", DOWN))], vec![]);
    let key = PictureKey {
        path,
        computers: vec!["mini-id".into()],
    };
    assert_eq!(ui.picture(&key, None), Some(Picture::Loading));
    ui.apply_updates(vec![crate::model::inbox::Update::ComputerPicture {
        key: key.clone(),
        picture: Picture::Ready {
            computer: "studio-id".into(),
            file: "/tmp/x.png".into(),
        },
    }]);
    assert_eq!(ui.picture(&key, None), Some(Picture::Loading));
}

#[tokio::test]
async fn an_unreachable_computers_picture_can_be_asked_again() {
    use crate::model::media::Picture;
    let path = unique("shot.png");
    let item = presented("p1", &path, "mini-id");
    let (mut ui, core, mut rx) = desktop(&[("mini-id", profile("mini", DOWN))], vec![item.clone()]);
    shown_pictures(&ui, &item);
    settle(&mut ui, &core, &mut rx).await;
    let Ok((key, Picture::Unreachable)) = shown_pictures(&ui, &item).remove(0) else {
        panic!("unreachable")
    };
    ui.retry_picture(&key);
    assert!(matches!(
        &shown_pictures(&ui, &item)[0],
        Ok((_, Picture::Loading))
    ));
    let ran = settle(&mut ui, &core, &mut rx).await;
    assert!(matches!(ran.as_slice(), [Command::LoadComputerPicture(_)]));
}

#[tokio::test]
async fn what_is_not_the_picture_its_name_says_is_dropped_unseen_and_not_asked_again() {
    use crate::model::media::Picture;
    let text = unique("notes.png");
    let link = unique("link.png");
    let (mini, reads) = fake_computer_counted(
        "mini-id",
        true,
        &[
            (&text, b"#!/bin/sh\necho not a picture\n".to_vec()),
            (&link, b"LINK".to_vec()),
        ],
    )
    .await;
    let rows = [
        presented("p1", &text, "mini-id"),
        presented("p2", &link, "mini-id"),
    ];
    let (mut ui, core, mut rx) = desktop(&[("mini-id", profile("mini", &mini))], rows.to_vec());

    for row in &rows {
        shown_pictures(&ui, row);
    }
    settle(&mut ui, &core, &mut rx).await;
    for row in &rows {
        assert!(matches!(
            &shown_pictures(&ui, row)[0],
            Ok((_, Picture::Refused))
        ));
    }
    // Shown again: nothing is asked; the text was read once and never kept,
    // the file a link led to never read.
    assert!(settle(&mut ui, &core, &mut rx).await.is_empty());
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    for size in [30, 4] {
        assert!(crate::model::media::cached_computer_picture("mini-id", &text, size).is_none());
    }
}

#[tokio::test]
async fn a_picture_without_a_size_stops_at_the_limit_while_it_arrives() {
    use crate::model::media::Picture;
    let path = unique("endless.png");
    let mini = fake_computer("mini-id", true, &[(&path, b"ENDLESS".to_vec())]).await;
    let item = presented("p1", &path, "mini-id");
    let (mut ui, core, mut rx) =
        desktop(&[("mini-id", profile("mini", &mini))], vec![item.clone()]);
    shown_pictures(&ui, &item);
    settle(&mut ui, &core, &mut rx).await;
    assert!(matches!(
        &shown_pictures(&ui, &item)[0],
        Ok((_, Picture::TooLarge { computer })) if computer == "mini-id"
    ));
}

#[tokio::test]
async fn a_session_s_words_fetch_only_so_many_pictures_before_the_owner_asks() {
    use crate::ui::file_lookup::AUTO_PICTURES;
    let mini = fake_computer("mini-id", true, &[]).await;
    let mut rows = vec![ran_on("t1", "mini", "mini-id")];
    for n in 0..4 {
        let text = (0..7)
            .map(|i| {
                format!(
                    "![p](/Users/okk/{}/{n}-{i}.png)",
                    uuid::Uuid::new_v4().simple()
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        rows.push(TimelineItem {
            part: AgentPart::Text { text },
            ..ran_on(&format!("a{n}"), "x", "x")
        });
    }
    let (mut ui, _core, mut rx) = desktop(&[("mini-id", profile("mini", &mini))], rows.clone());
    let shown: Vec<_> = rows
        .iter()
        .flat_map(|row| shown_pictures(&ui, row))
        .collect();
    let asked = shown.iter().filter(|s| s.is_ok()).count();
    assert_eq!((shown.len(), asked), (28, AUTO_PICTURES as usize));
    let sent = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|c| matches!(c, Command::LoadComputerPicture(_)))
        .count();
    assert_eq!(sent, AUTO_PICTURES as usize);

    // The owner presses "Load picture" on one past the budget.
    let path = crate::ui::parts::images::elsewhere(&ui, "here", rows.last().unwrap(), None)
        .pop()
        .unwrap()
        .path;
    let key = crate::model::media::PictureKey {
        path,
        computers: vec!["mini-id".into()],
    };
    ui.load_picture(&key);
    assert!(matches!(rx.try_recv(), Ok(Command::LoadComputerPicture(k)) if k == key));
}

#[test]
fn a_cached_picture_is_used_only_for_exactly_its_computer_path_and_size() {
    use crate::model::media::{cached_computer_picture, store_computer_picture};
    let path = unique("shot.png");
    let file = store_computer_picture("mini-id", &path, 10, &png()).unwrap();
    assert_eq!(
        cached_computer_picture("mini-id", &path, 10),
        Some(file.clone())
    );
    assert_eq!(cached_computer_picture("studio-id", &path, 10), None);
    assert_eq!(cached_computer_picture("mini-id", &path, 11), None);
    // A name shared with another identity (a collision) is not trusted.
    std::fs::write(file.with_extension("key"), "computer 6:studio\n").unwrap();
    assert_eq!(cached_computer_picture("mini-id", &path, 10), None);
}
