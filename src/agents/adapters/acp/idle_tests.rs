use super::*;
use crate::agents::adapters::fx::tests::integration::Fixture;

struct RecoverableFixture;
impl AcpProvider for RecoverableFixture {
    const KIND: &'static str = "fx";
    const LABEL: &'static str = "Recoverable fixture";
    const ARGS: &'static [&'static str] = &["acp"];
    const REQUIRE_MESSAGE_ID: bool = true;
    const MODEL_SELECTION: bool = true;
    const IDLE_RETIREMENT: bool = true;
    fn recovery_snapshot<'a>(
        _: &'a str,
        directory: &'a str,
        id: &'a str,
        _: &'a CancellationToken,
    ) -> AgentFuture<'a, NativeSnapshot> {
        Box::pin(async move {
            let directory = std::path::Path::new(directory);
            if directory.join("block-inspection").exists() {
                std::fs::write(directory.join("inspection-entered"), "ready").unwrap();
                while directory.join("block-inspection").exists() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            let data: Value = serde_json::from_slice(
                &tokio::fs::read(directory.join("sessions.json"))
                    .await
                    .map_err(|_| protocol("fixture history missing"))?,
            )
            .unwrap();
            let rows = data[id]
                .as_array()
                .ok_or_else(|| protocol("fixture session missing"))?;
            if rows.is_empty() {
                return Err(protocol("unsaved empty fixture"));
            }
            let mut entries = Vec::new();
            let mut last_user = None;
            let mut last_assistant = None;
            for pair in rows.chunks(2) {
                if pair.len() != 2 || pair[0][2] != true || pair[1][2] != false {
                    return Err(protocol("fixture turn unfinished"));
                }
                entries.push(json!(pair));
                last_user = pair[0][1].as_str().map(str::to_owned);
                last_assistant = pair[1][1].as_str().map(str::to_owned);
            }
            Ok(NativeSnapshot {
                session_id: id.into(),
                entries,
                streamed: None,
                last_user,
                last_assistant,
            })
        })
    }
}

fn driver(fixture: &Fixture) -> Arc<AcpDriver<RecoverableFixture>> {
    let driver = AcpDriver::new(
        fixture.driver.binary.clone(),
        fixture.driver.default_directory.clone(),
        Arc::new(MemoryMirror::for_agent("fx")),
        broadcast::channel(256).0,
    );
    driver.set_idle_timeout(Duration::from_secs(1));
    driver
}

async fn idle<P: AcpProvider>(driver: &AcpDriver<P>, id: &str) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let session = driver.retained(id).ok_or("native generation ended")?;
            let state = session.state.lock().await;
            if !state.permissions.is_empty() {
                return Err("native approval requires the owner; no answer was sent".into());
            }
            if !session.busy.load(Ordering::Acquire) {
                return if state.info.status == AgentSessionStatus::Idle {
                    Ok(())
                } else {
                    Err("native turn did not complete normally".into())
                };
            }
            drop(state);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| "native turn timed out; no retry".to_owned())?
}

async fn expire<P: AcpProvider>(driver: &AcpDriver<P>, id: &str) {
    driver
        .retained(id)
        .unwrap()
        .state
        .lock()
        .await
        .last_activity = tokio::time::Instant::now() - Duration::from_secs(2);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
}

async fn dormant<P: AcpProvider>(driver: &AcpDriver<P>, id: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !driver.dormant.lock().unwrap().contains_key(id) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

// A detached OS process models the native guard's EOF cleanup hazard. The
// completed tool record is intentionally absent from the fixture's journal:
// later history/ordinary turns must never clear live execution ownership.
#[cfg(unix)]
#[tokio::test]
async fn observed_execution_keeps_detached_background_work_alive_across_idle_sweeps() {
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap()
        .replace("import json, os, sys, time", "import json, os, sys, time, subprocess, signal\nbackground=None")
        .replace("        turn+=1", r#"        turn+=1
        if turn==1:
            background=subprocess.Popen([sys.executable,'background-sentinel.py'],start_new_session=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            with open('background-pid','w') as f:f.write(str(background.pid))
            update(active,{'sessionUpdate':'tool_call','toolCallId':'background','title':'Start background work','status':'completed'})"#);
    std::fs::write(&binary, format!("{script}\nif background is not None:\n    with open('eof-guard-ran','w') as f:f.write('cleanup')\n    os.killpg(background.pid,signal.SIGKILL)\n    background.wait()\n")).unwrap();
    std::fs::write(
        fixture.directory.join("background-sentinel.py"),
        r#"
import time
while True:
    with open('heartbeat','w') as f:f.write(str(time.time_ns()))
    time.sleep(0.02)
"#,
    )
    .unwrap();
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "start", &[], None)
        .await
        .unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    let pid: i32 = std::fs::read_to_string(fixture.directory.join("background-pid"))
        .unwrap()
        .parse()
        .unwrap();
    // The still-live fixture owns the unreaped detached group leader, keeping
    // its identity reserved until this guard cleans up our own sentinel.
    struct Sentinel(i32);
    impl Drop for Sentinel {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
    let sentinel = Sentinel(pid);
    for prompt in [None, Some("a later ordinary turn")] {
        if let Some(prompt) = prompt {
            driver
                .send_prompt(&info.asid.0, prompt, &[], None)
                .await
                .unwrap();
            idle(&driver, &info.asid.0).await.unwrap();
        }
        expire(&driver, &info.asid.0).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !fixture.directory.join("eof-guard-ran").exists(),
            "idle EOF would kill the background job"
        );
        assert!(driver.retained(&info.asid.0).unwrap().client.is_running());
        assert!(!driver.dormant.lock().unwrap().contains_key(&info.asid.0));
        let before = std::fs::read_to_string(fixture.directory.join("heartbeat")).unwrap();
        // OS scheduling is independent of Tokio's clock. A fixed short sleep
        // can expire before the detached process runs on a loaded CI machine.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let after = std::fs::read_to_string(fixture.directory.join("heartbeat")).unwrap();
                if !after.is_empty() && before != after {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the detached background process must keep working");
    }
    drop(sentinel);
    driver.shutdown().await;
}

/// The fixture with an agent-side record of settled work (Claude Code's
/// session registry): `work-settled` in the workspace says nothing runs;
/// its store is quiet.
struct SettledFixture;
impl AcpProvider for SettledFixture {
    const KIND: &'static str = "fx";
    const LABEL: &'static str = "Settled fixture";
    const ARGS: &'static [&'static str] = &["acp"];
    const REQUIRE_MESSAGE_ID: bool = true;
    const MODEL_SELECTION: bool = true;
    const IDLE_RETIREMENT: bool = true;
    fn recovery_snapshot<'a>(
        binary: &'a str,
        directory: &'a str,
        id: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, NativeSnapshot> {
        RecoverableFixture::recovery_snapshot(binary, directory, id, stop)
    }
    fn registry_work(
        directory: &str,
        _id: &str,
        _process: u32,
    ) -> Option<super::super::idle::Work> {
        use super::super::idle::Work;
        let settled = std::path::Path::new(directory)
            .join("work-settled")
            .exists();
        Some(if settled { Work::Quiet } else { Work::Active })
    }
    // A store last written long ago.
    const STORE_ACTIVITY: bool = true;
    fn transcript_modified(_directory: &str, _id: &str) -> Option<std::time::SystemTime> {
        Some(std::time::SystemTime::UNIX_EPOCH)
    }
    fn starts_background_work(update: &Value) -> bool {
        update["rawInput"]["run_in_background"] == true
    }
}

// A session that ran tools is released once the agent's own record says
// nothing runs, never while that record says busy, a command it sent to the
// background may still run, or an approval waits; it then reloads once.
#[tokio::test]
async fn tool_turns_retire_only_when_the_agent_records_settled_work() {
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "        turn+=1",
        "        turn+=1\n        if params['prompt'][0]['text'] in ('tool','background'):update(active,{'sessionUpdate':'tool_call','toolCallId':'tool-'+str(turn),'title':'Run mock tool','status':'completed','rawInput':{'command':'pwd','run_in_background':params['prompt'][0]['text']=='background'}})",
    );
    std::fs::write(&binary, script).unwrap();
    let driver = AcpDriver::<SettledFixture>::new(
        fixture.driver.binary.clone(),
        fixture.driver.default_directory.clone(),
        Arc::new(MemoryMirror::for_agent("fx")),
        broadcast::channel(256).0,
    );
    driver.set_idle_timeout(Duration::from_secs(1));
    let mut ids = Vec::new();
    for prompt in ["tool", "background", "approval"] {
        let info = driver.create_session(None, None, None).await.unwrap();
        driver
            .send_prompt(&info.asid.0, prompt, &[], None)
            .await
            .unwrap();
        if prompt == "approval" {
            tokio::time::timeout(Duration::from_secs(3), async {
                while driver
                    .get_pending_permissions(&info.asid.0)
                    .await
                    .unwrap()
                    .is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
        } else {
            idle(&driver, &info.asid.0).await.unwrap();
        }
        assert!(driver
            .retained(&info.asid.0)
            .unwrap()
            .client
            .has_unverified_live_work());
        ids.push(info.asid.0);
    }
    let [tool, background, approval] = [&ids[0], &ids[1], &ids[2]];
    let sweep = || async {
        for id in &ids {
            driver
                .retained(id)
                .unwrap()
                .state
                .lock()
                .await
                .last_activity = tokio::time::Instant::now() - Duration::from_secs(2);
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    sweep().await;
    assert!(ids.iter().all(|id| driver.retained(id).is_some()));

    std::fs::write(fixture.directory.join("work-settled"), "idle").unwrap();
    sweep().await;
    dormant(&driver, tool).await;
    assert_eq!(
        driver.dormant.lock().unwrap()[tool].kind,
        DormantKind::Parked
    );
    for kept in [background, approval] {
        assert!(driver.retained(kept).unwrap().client.is_running());
    }
    driver.prepare_selected_session(tool).await.unwrap();
    driver.prepare_selected_session(tool).await.unwrap();
    assert!(driver.retained(tool).unwrap().client.is_running());
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/load")
            .count(),
        1
    );
    driver.shutdown().await;
}

#[tokio::test]
async fn direct_slash_delivery_pins_before_write_and_later_plain_turn_cannot_clear_it() {
    // Native extension commands can be absent from, or newer than, the last
    // advertised catalog. Both routes still deliver the same prompt bytes.
    for command in [
        "/extension-command arguments",
        " \t /late-command arguments",
    ] {
        let fixture = Fixture::new().await;
        let driver = driver(&fixture);
        let info = driver.create_session(None, None, None).await.unwrap();
        driver
            .send_prompt(&info.asid.0, command, &[], None)
            .await
            .unwrap();
        assert!(driver
            .retained(&info.asid.0)
            .unwrap()
            .client
            .has_unverified_live_work());
        idle(&driver, &info.asid.0).await.unwrap();
        driver
            .send_prompt(&info.asid.0, "a later plain turn", &[], None)
            .await
            .unwrap();
        idle(&driver, &info.asid.0).await.unwrap();
        expire(&driver, &info.asid.0).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(driver.retained(&info.asid.0).unwrap().client.is_running());
        assert!(!driver.dormant.lock().unwrap().contains_key(&info.asid.0));
        driver.shutdown().await;
    }
}

#[tokio::test]
async fn parked_restore_keeps_a_read_marker_written_while_native_load_is_pending() {
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "    elif method=='session/load':",
        "    elif method=='session/load':\n        if os.path.exists('block-load'):\n            with open('load-entered','w') as f:f.write('ready')\n            while os.path.exists('block-load'):time.sleep(0.002)",
    );
    std::fs::write(&binary, script).unwrap();
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "saved turn", &[], None)
        .await
        .unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    expire(&driver, &info.asid.0).await;
    dormant(&driver, &info.asid.0).await;
    assert_eq!(
        driver.dormant.lock().unwrap()[&info.asid.0].kind,
        DormantKind::Parked
    );
    std::fs::write(fixture.directory.join("block-load"), "wait").unwrap();
    let opening = driver.clone();
    let id = info.asid.0.clone();
    let prepare = tokio::spawn(async move { opening.prepare_selected_session(&id).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !fixture.directory.join("load-entered").exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    driver
        .mirror
        .mark_viewed(&info.asid, 123456789)
        .await
        .unwrap();
    let same = driver.mirror.session_info(&info.asid).await.unwrap();
    driver.mirror.update_session(same).await;
    std::fs::remove_file(fixture.directory.join("block-load")).unwrap();
    let result = prepare.await.unwrap();
    assert!(
        result.is_ok(),
        "a foreground read marker must not reject native recovery: {result:?}"
    );
    let restored = driver.mirror.get_snapshot(&info.asid).await.unwrap();
    assert_eq!(restored.info.time_viewed, Some(123456789));
    assert_eq!(restored.timeline.len(), 2);
    assert!(driver.retained(&info.asid.0).unwrap().client.is_running());
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/load")
            .count(),
        1
    );
    driver.shutdown().await;
}

// The App's "tap to refresh" while it opens a parked session: its first
// open gives up (request timeout, closed request) and a refresh commits the
// parked copy while the native load runs. Neither may kill the process that
// is loading; the retried open attaches to it, and once the session is live
// opening or refreshing it again starts nothing.
#[tokio::test]
async fn abandoned_open_and_refresh_during_load_attach_to_one_native_process() {
    use crate::agents::use_cases::SessionService;
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "    elif method=='session/load':",
        "    elif method=='session/load':\n        if os.path.exists('block-load'):\n            with open('load-entered','w') as f:f.write('ready')\n            while os.path.exists('block-load'):time.sleep(0.002)",
    );
    std::fs::write(&binary, script).unwrap();
    let driver = driver(&fixture);
    let service = SessionService::with_memory_mirror(driver.clone(), driver.mirror.clone());
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "saved turn", &[], None)
        .await
        .unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    expire(&driver, &info.asid.0).await;
    dormant(&driver, &info.asid.0).await;
    let count = |name: &str| {
        fixture
            .methods()
            .iter()
            .filter(|method| *method == name)
            .count()
    };
    assert_eq!(count("initialize"), 1);

    std::fs::write(fixture.directory.join("block-load"), "wait").unwrap();
    let opening = driver.clone();
    let id = info.asid.0.clone();
    let abandoned = tokio::spawn(async move { opening.prepare_selected_session(&id).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !fixture.directory.join("load-entered").exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());
    service.refresh_snapshot(&info.asid).await.unwrap();
    let opening = driver.clone();
    let id = info.asid.0.clone();
    let retried = tokio::spawn(async move { opening.prepare_selected_session(&id).await });
    tokio::task::yield_now().await;
    std::fs::remove_file(fixture.directory.join("block-load")).unwrap();
    retried.await.unwrap().unwrap();

    let session = driver.retained(&info.asid.0).unwrap();
    assert!(session.connected.load(Ordering::Acquire));
    assert!(session.client.is_running());
    assert_eq!(
        driver
            .mirror
            .get_snapshot(&info.asid)
            .await
            .unwrap()
            .timeline
            .len(),
        2
    );
    driver.prepare_selected_session(&info.asid.0).await.unwrap();
    service.refresh_snapshot(&info.asid).await.unwrap();
    assert!(session.client.is_running());
    assert_eq!((count("initialize"), count("session/load")), (2, 1));
    driver.shutdown().await;
}

#[tokio::test]
async fn parked_observation_drops_live_projection_and_concurrent_foreground_prepares_load_once() {
    let fixture = Fixture::new().await;
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "hello", &[], None)
        .await
        .unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    let weak = Arc::downgrade(&driver.retained(&info.asid.0).unwrap());
    let before = driver.get_timeline(&info.asid.0, 100).await.unwrap();
    expire(&driver, &info.asid.0).await;
    dormant(&driver, &info.asid.0).await;
    assert!(
        weak.upgrade().is_none(),
        "retirement must release the full live projection and client"
    );
    assert!(driver.sessions.lock().unwrap().is_empty());
    assert_eq!(
        driver.dormant.lock().unwrap()[&info.asid.0].kind,
        DormantKind::Parked
    );
    assert_eq!(
        driver
            .get_session(&info.asid.0)
            .await
            .unwrap()
            .runtime
            .unwrap()
            .interaction,
        RuntimeInteraction::Native
    );
    let methods = fixture.methods();
    driver.prepare_observed_session(&info.asid.0).await.unwrap();
    assert_eq!(
        driver.get_timeline(&info.asid.0, 100).await.unwrap().len(),
        before.len()
    );
    driver.get_pending_permissions(&info.asid.0).await.unwrap();
    driver
        .load_earlier_timeline(&info.asid.0, 100)
        .await
        .unwrap();
    driver
        .get_catalog_for_session(Some(&info.asid.0), None)
        .await
        .unwrap();
    driver.get_session(&info.asid.0).await.unwrap();
    assert_eq!(
        fixture.methods(),
        methods,
        "background reads must not load or prompt"
    );
    let (first, second) = tokio::join!(
        driver.prepare_selected_session(&info.asid.0),
        driver.prepare_selected_session(&info.asid.0)
    );
    first.unwrap();
    second.unwrap();
    assert!(driver
        .retained(&info.asid.0)
        .unwrap()
        .connected
        .load(Ordering::Acquire));
    assert!(!driver.dormant.lock().unwrap().contains_key(&info.asid.0));
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/load")
            .count(),
        1
    );
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/prompt")
            .count(),
        1
    );
    driver.shutdown().await;
}

// The machine reboots with sessions loaded. Stopping the Gateway is not a
// lost process, and after the restart nothing is held: the App's snapshot
// read loads the listed session and its next prompt goes through, with no
// separate open.
#[tokio::test]
async fn sessions_held_at_gateway_stop_read_and_prompt_after_restart() {
    use crate::agents::use_cases::SessionService;
    let fixture = Fixture::new().await;
    let before = driver(&fixture);
    let info = before.create_session(None, None, None).await.unwrap();
    before
        .send_prompt(&info.asid.0, "before the restart", &[], None)
        .await
        .unwrap();
    idle(&before, &info.asid.0).await.unwrap();
    before.shutdown().await;
    dormant(&before, &info.asid.0).await;
    assert_eq!(
        before.dormant.lock().unwrap()[&info.asid.0].kind,
        DormantKind::Parked
    );

    let after = driver(&fixture);
    let service = SessionService::with_memory_mirror(after.clone(), after.mirror.clone());
    let snapshot = service.get_snapshot(&info.asid).await.unwrap();
    assert_eq!(snapshot.timeline.len(), 2);
    after
        .send_prompt(&info.asid.0, "after the restart", &[], None)
        .await
        .unwrap();
    idle(&after, &info.asid.0).await.unwrap();
    let methods = fixture.methods();
    let count = |name: &str| methods.iter().filter(|method| *method == name).count();
    assert_eq!((count("session/load"), count("session/prompt")), (1, 2));
    after.shutdown().await;
}

#[tokio::test]
async fn foreground_send_waits_for_retiring_generation_then_submits_one_new_prompt() {
    let fixture = Fixture::new().await;
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "first", &[], None)
        .await
        .unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    let directory = std::path::Path::new(&driver.default_directory);
    std::fs::write(directory.join("block-inspection"), "wait").unwrap();
    expire(&driver, &info.asid.0).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !directory.join("inspection-entered").exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let submitting = driver.clone();
    let id = info.asid.0.clone();
    let send = tokio::spawn(async move { submitting.send_prompt(&id, "second", &[], None).await });
    tokio::task::yield_now().await;
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/prompt")
            .count(),
        1
    );
    std::fs::remove_file(directory.join("block-inspection")).unwrap();
    send.await.unwrap().unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/load")
            .count(),
        1
    );
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/prompt")
            .count(),
        2
    );
    driver.shutdown().await;
}

#[tokio::test]
async fn unsaved_blank_busy_permission_and_cancelled_turns_are_not_retired() {
    let fixture = Fixture::new().await;
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    expire(&driver, &info.asid.0).await;
    tokio::task::yield_now().await;
    assert!(driver.retained(&info.asid.0).is_some());
    driver
        .send_prompt(&info.asid.0, "approval", &[], None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while driver
            .get_pending_permissions(&info.asid.0)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    expire(&driver, &info.asid.0).await;
    tokio::task::yield_now().await;
    let session = driver.retained(&info.asid.0).unwrap();
    assert!(session.busy.load(Ordering::Acquire));
    assert!(session.client.is_running());
    driver.interrupt(&info.asid.0).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while session.busy.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(session.state.lock().await.recovery.is_none());
    expire(&driver, &info.asid.0).await;
    assert!(driver.retained(&info.asid.0).is_some());
    driver.shutdown().await;
}

#[tokio::test]
async fn unexpected_disconnect_never_replays_and_nonzero_retirement_is_unknown() {
    let fixture = Fixture::new().await;
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "disconnect", &[], None)
        .await
        .unwrap();
    dormant(&driver, &info.asid.0).await;
    assert_eq!(
        driver.dormant.lock().unwrap()[&info.asid.0].kind,
        DormantKind::Unexpected
    );
    let methods = fixture.methods();
    assert!(matches!(
        driver
            .send_prompt(&info.asid.0, "do not replay", &[], None)
            .await,
        Err(AgentError::OpenRequired(_))
    ));
    assert_eq!(fixture.methods(), methods);
    // The App's open clears it; the next prompt is a new one.
    driver.prepare_selected_session(&info.asid.0).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "after opening", &[], None)
        .await
        .unwrap();
    // Shutdown kills the child. Let its turn finish first so the saved
    // history the next child reads is the whole turn.
    idle(&driver, &info.asid.0).await.unwrap();
    driver.shutdown().await;
    // A distinct fixture phase fails only after EOF; it has a valid saved turn.
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.driver.binary)
        .unwrap()
        .write_all(b"\nsys.exit(7)\n")
        .unwrap();
    let failed = driver_for_failure(&fixture);
    let info = failed.create_session(None, None, None).await.unwrap();
    failed
        .send_prompt(&info.asid.0, "hello", &[], None)
        .await
        .unwrap();
    idle(&failed, &info.asid.0).await.unwrap();
    let before = failed
        .mirror
        .get_snapshot(&info.asid)
        .await
        .unwrap()
        .timeline;
    expire(&failed, &info.asid.0).await;
    dormant(&failed, &info.asid.0).await;
    assert_eq!(
        failed.dormant.lock().unwrap()[&info.asid.0].kind,
        DormantKind::Unexpected
    );
    assert_eq!(
        failed.get_session(&info.asid.0).await.unwrap().status,
        AgentSessionStatus::Unknown
    );
    assert_eq!(
        failed
            .mirror
            .get_snapshot(&info.asid)
            .await
            .unwrap()
            .timeline,
        before
    );
    failed.shutdown().await;
}
fn driver_for_failure(fixture: &Fixture) -> Arc<AcpDriver<RecoverableFixture>> {
    driver(fixture)
}

#[tokio::test]
async fn oversized_metadata_protects_live_retirement_and_disconnect_compaction_is_bounded() {
    let fixture = Fixture::new().await;
    let driver = driver(&fixture);
    let info = driver.create_session(None, None, None).await.unwrap();
    driver
        .send_prompt(&info.asid.0, "hello", &[], None)
        .await
        .unwrap();
    idle(&driver, &info.asid.0).await.unwrap();
    let title = "native title ".repeat(MAX_DORMANT_INFO_BYTES);
    let session = driver.retained(&info.asid.0).unwrap();
    let mut state = session.state.lock().await;
    state.info.title = title.clone();
    driver.mirror.update_session(state.info.clone()).await;
    assert!(!dormant_metadata_fits(&state.info));
    drop(state);
    expire(&driver, &info.asid.0).await;
    tokio::task::yield_now().await;
    assert!(
        session.client.is_running(),
        "oversized metadata must be refused before EOF"
    );
    session.client.shutdown().await;
    dormant(&driver, &info.asid.0).await;
    let compact = driver.dormant.lock().unwrap()[&info.asid.0].clone();
    assert!(!compact.complete_metadata);
    assert!(dormant_metadata_fits(&compact.info));
    assert_eq!(
        driver.get_session(&info.asid.0).await.unwrap().title,
        title,
        "display metadata must not be silently truncated"
    );
    assert_eq!(
        compact.info.runtime.unwrap().interaction,
        RuntimeInteraction::Unavailable
    );
    driver.shutdown().await;
}

#[tokio::test]
#[ignore = "requires explicit ACP_IDLE_NATIVE_PROVIDER=fx|qoder|qoder-empty and installed CLI; isolated QA, no approval answers"]
async fn real_native_idle_pid_replacement_and_context_recall() {
    let provider = std::env::var("ACP_IDLE_NATIVE_PROVIDER")
        .expect("explicit own native QA provider required");
    let binary = std::env::var("ACP_IDLE_NATIVE_BINARY").unwrap_or_else(|_| {
        if provider.starts_with("qoder") {
            "qodercli".into()
        } else {
            "fx".into()
        }
    });
    match provider.as_str() {
        "fx" => native_round_trip::<crate::agents::adapters::fx::driver::FxProvider>(binary).await,
        "qoder" => {
            native_round_trip::<crate::agents::adapters::qoder::driver::QoderProvider>(binary).await
        }
        "qoder-empty" => native_empty_round_trip(binary).await,
        _ => panic!("unsupported explicit native QA provider"),
    }
}

async fn native_empty_round_trip(binary: String) {
    use crate::agents::adapters::qoder::driver::QoderProvider;
    let root = dirs::cache_dir()
        .unwrap()
        .join("muqun-native-idle-qa")
        .join(format!("qoder-empty-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let driver = AcpDriver::<QoderProvider>::new(
        binary,
        root.to_string_lossy().into_owned(),
        Arc::new(MemoryMirror::for_agent("qoder")),
        broadcast::channel(256).0,
    );
    driver.set_idle_timeout(Duration::from_secs(1));
    let outcome: Result<Value, String> = async {
        let first = driver.create_session(None, None, None).await.map_err(|error| error.to_string())?;
        let old_pid = driver.retained(&first.asid.0).unwrap().client.process_id().ok_or("missing old PID")?;
        let weak = Arc::downgrade(&driver.retained(&first.asid.0).unwrap());
        tokio::time::timeout(Duration::from_secs(65), async {
            while !driver.dormant.lock().unwrap().get(&first.asid.0).is_some_and(|entry| entry.kind == DormantKind::Parked) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.map_err(|_| "verified empty Qoder did not retire".to_owned())?;
        if weak.upgrade().is_some() { return Err("empty live projection was retained".into()); }
        let gone = unsafe { libc::kill(old_pid as i32, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if !gone || !driver.get_timeline(&first.asid.0, 100).await.map_err(|error| error.to_string())?.is_empty() {
            return Err("empty PID/history retirement failed".into());
        }
        driver.prepare_selected_session(&first.asid.0).await.map_err(|error| error.to_string())?;
        let resumed = driver.get_session(&first.asid.0).await.map_err(|error| error.to_string())?;
        let new_pid = driver.retained(&first.asid.0).unwrap().client.process_id().ok_or("missing new PID")?;
        if resumed.asid != first.asid || new_pid == old_pid || resumed.model != first.model
            || !driver.get_timeline(&first.asid.0, 100).await.map_err(|error| error.to_string())?.is_empty() {
            return Err("empty same-ID/model/history restoration failed".into());
        }
        Ok(json!({"provider":"qoder","empty":true,"session_id":first.asid.0,"first_pid":old_pid,"second_pid":new_pid,
            "old_pid_gone":gone,"same_id":true,"live_projection_released":true,"model_preserved":true,"model_prompts":0}))
    }.await;
    driver.shutdown().await;
    let report = outcome.expect("isolated empty Qoder acceptance");
    std::fs::write(
        root.join("acceptance.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("native empty idle acceptance: {report}");
}

async fn native_round_trip<P: AcpProvider>(binary: String) {
    let root = dirs::cache_dir()
        .unwrap()
        .join("muqun-native-idle-qa")
        .join(format!("{}-{}", P::KIND, uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let driver = AcpDriver::<P>::new(
        binary,
        root.to_string_lossy().into_owned(),
        Arc::new(MemoryMirror::for_agent(P::KIND)),
        broadcast::channel(256).0,
    );
    driver.set_idle_timeout(Duration::from_secs(1));
    let token = format!("ACP_IDLE_RECALL_{}", uuid::Uuid::new_v4().simple());
    let outcome: Result<Value, String> = async {
        let info = driver.create_session(None, None, None).await.map_err(|error| error.to_string())?;
        let first_pid = driver.retained(&info.asid.0).unwrap().client.process_id().ok_or("missing first PID")?;
        driver.send_prompt(&info.asid.0, &format!("Remember this conversation token for later: {token}. Reply with only ACK."), &[], None).await.map_err(|error| error.to_string())?;
        idle(&driver, &info.asid.0).await?;
        let weak = Arc::downgrade(&driver.retained(&info.asid.0).unwrap());
        tokio::time::timeout(Duration::from_secs(65), async {
            loop {
                if driver.dormant.lock().unwrap().get(&info.asid.0).is_some_and(|entry| entry.kind == DormantKind::Parked) { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.map_err(|_| "native process did not reach confirmed Parked".to_owned())?;
        if weak.upgrade().is_some() { return Err("retired native projection was retained".into()); }
        // Signal zero only inspects the captured owned PID; it sends no signal.
        let gone = unsafe { libc::kill(first_pid as i32, 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if !gone { return Err("old owned PID is still present".into()); }
        driver.prepare_observed_session(&info.asid.0).await.map_err(|error| error.to_string())?;
        driver.get_timeline(&info.asid.0, 100).await.map_err(|error| error.to_string())?;
        if driver.retained(&info.asid.0).is_some() { return Err("background observation woke native process".into()); }
        driver.prepare_selected_session(&info.asid.0).await.map_err(|error| error.to_string())?;
        let second_pid = driver.retained(&info.asid.0).unwrap().client.process_id().ok_or("missing second PID")?;
        if first_pid == second_pid || driver.get_session(&info.asid.0).await.map_err(|error| error.to_string())?.asid != info.asid { return Err("native same-ID/new-PID restoration failed".into()); }
        driver.send_prompt(&info.asid.0, "What exact conversation token did I ask you to remember earlier? Reply with only that token.", &[], None).await.map_err(|error| error.to_string())?;
        idle(&driver, &info.asid.0).await?;
        let recalled = driver.retained(&info.asid.0).unwrap().state.lock().await.projection.latest_text(TimelineRole::Assistant).is_some_and(|text| text.contains(&token));
        if !recalled { return Err("native model did not recall the earlier token".into()); }
        Ok(json!({"provider":P::KIND,"session_id":info.asid.0,"first_pid":first_pid,"second_pid":second_pid,"old_pid_gone":gone,"same_id":true,"live_projection_released":true,"background_did_not_wake":true,"context_recall":true,"token_digest":recovery::text_digest(&token)}))
    }.await;
    driver.shutdown().await;
    match outcome {
        Ok(report) => {
            std::fs::write(
                root.join("acceptance.json"),
                serde_json::to_vec_pretty(&report).unwrap(),
            )
            .unwrap();
            println!("native idle acceptance: {}", report);
        }
        Err(error) => panic!("isolated native idle acceptance failed: {error}"),
    }
}

/// An agent whose `session/delete` finds any saved session (Claude Code).
struct ListedDelete;
impl AcpProvider for ListedDelete {
    const KIND: &'static str = "fx";
    const LABEL: &'static str = "Listed fixture";
    const ARGS: &'static [&'static str] = &["--acp"];
    const REQUIRE_MESSAGE_ID: bool = false;
    const MODEL_SELECTION: bool = true;
    const DELETE_LISTED: bool = true;
}

// A listed session started elsewhere is deleted through a short-lived child
// without loading it; an agent that deletes only its own sessions says so.
#[tokio::test]
async fn listed_sessions_are_deleted_without_loading_where_the_agent_allows_it() {
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "        if active!=params['sessionId']:",
        "        if params['sessionId'] not in read():",
    );
    std::fs::write(&binary, script).unwrap();
    let mut ids = Vec::new();
    for prompt in ["first elsewhere", "second elsewhere"] {
        let info = fixture
            .driver
            .create_session(None, None, None)
            .await
            .unwrap();
        fixture
            .driver
            .send_prompt(&info.asid.0, prompt, &[], None)
            .await
            .unwrap();
        idle(&fixture.driver, &info.asid.0).await.unwrap();
        ids.push(info.asid.0);
    }
    fixture.driver.shutdown().await;

    let own_only = driver(&fixture);
    let refused = own_only.delete_session(&ids[1]).await;
    assert!(
        matches!(&refused, Err(AgentError::Unsupported(message)) if message.contains("started from Muqun")),
        "{refused:?}"
    );
    own_only.shutdown().await;

    let listed = AcpDriver::<ListedDelete>::new(
        fixture.driver.binary.clone(),
        fixture.driver.default_directory.clone(),
        Arc::new(MemoryMirror::for_agent("fx")),
        broadcast::channel(256).0,
    );
    let loads = fixture
        .methods()
        .iter()
        .filter(|m| *m == "session/load")
        .count();
    listed.delete_session(&ids[0]).await.unwrap();
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|m| *m == "session/load")
            .count(),
        loads,
        "deleting must not resume the session"
    );
    let remaining: Vec<_> = listed
        .list_sessions(&Default::default())
        .await
        .unwrap()
        .into_iter()
        .map(|info| info.asid.0)
        .collect();
    assert_eq!(remaining, [ids[1].clone()]);
    assert!(!listed.has_live_stream());
    listed.shutdown().await;
}

/// Every prepare and every send of a terminal-held session asks to follow
/// its transcript. One follower per session: a repeated ask extends the
/// running follower's window, and a follower that ends leaves the table so
/// the next ask starts a fresh one.
#[tokio::test]
async fn repeated_follows_of_one_terminal_session_keep_one_follower() {
    let fixture = Fixture::new().await;
    let driver = driver(&fixture);
    tokio::time::pause();
    driver.follow_terminal("held".into());
    let first = driver.followers.lock().unwrap()["held"];
    tokio::time::advance(Duration::from_millis(500)).await;
    driver.follow_terminal("held".into());
    driver.follow_terminal("other".into());
    {
        let followers = driver.followers.lock().unwrap();
        assert_eq!(followers.len(), 2, "one follower per session");
        assert_eq!(followers["held"], first + Duration::from_millis(500));
    }
    // Neither session is known here, so each follower's first tick finds no
    // directory and ends, taking its entry with it. Real time: the lookup
    // asks the fixture process, which a paused clock would race past.
    tokio::time::resume();
    for _ in 0..200 {
        if driver.followers.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(driver.followers.lock().unwrap().is_empty());
    driver.shutdown().await;
}

/// An agent whose bypass is a launch flag and an environment variable.
struct LaunchBypassFixture;
impl AcpProvider for LaunchBypassFixture {
    const KIND: &'static str = "cursor";
    const LABEL: &'static str = "Bypass fixture";
    const ARGS: &'static [&'static str] = &["acp"];
    const REQUIRE_MESSAGE_ID: bool = true;
    const MODEL_SELECTION: bool = true;
    const LAUNCH_BYPASS: Option<LaunchBypass> = Some(LaunchBypass {
        before: &["--force"],
        after: &["--after"],
        env: &[("FX_PERMISSION_MODE", "full-access")],
    });
}

fn launches(fixture: &Fixture) -> Vec<String> {
    std::fs::read_to_string(fixture.directory.join("launches.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

// An empty session (no turns yet) cannot be session/load'd on Cursor/FX —
// the switch session/new's under the flag and keeps the App-facing asid.
// After a turn exists, the switch session/load's again. A running turn is
// refused, not killed, and its pending approval is left to the owner.
#[tokio::test]
async fn launch_scoped_auto_approve_relaunches_the_session_and_refuses_a_busy_one() {
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "    if method=='initialize':\n",
        "    if method=='initialize':\n        open('launches.log','a').write(' '.join(sys.argv[1:])+'|'+os.environ.get('FX_PERMISSION_MODE','-')+'\\n')\n",
    );
    std::fs::write(&binary, script).unwrap();
    let driver = AcpDriver::<LaunchBypassFixture>::new(
        fixture.driver.binary.clone(),
        fixture.driver.default_directory.clone(),
        Arc::new(MemoryMirror::for_agent("cursor")),
        broadcast::channel(256).0,
    );
    let info = driver.create_session(None, None, None).await.unwrap();
    let id = info.asid.0.as_str();
    assert_eq!(launches(&fixture), ["acp|-"]);
    assert_eq!(driver.auto_approve(id).await.unwrap(), Some(false));

    let loads = |fixture: &Fixture| {
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/load")
            .count()
    };
    let news = |fixture: &Fixture| {
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/new")
            .count()
    };
    // Empty: session/new under the flag, same asid, never session/load.
    assert_eq!(news(&fixture), 1);
    for (enabled, launched) in [(true, "--force acp --after|full-access"), (false, "acp|-")] {
        driver.set_auto_approve(id, enabled).await.unwrap();
        assert_eq!(driver.auto_approve(id).await.unwrap(), Some(enabled));
        assert_eq!(launches(&fixture).last().unwrap(), launched);
        assert!(driver
            .retained(id)
            .unwrap()
            .connected
            .load(Ordering::Acquire));
        assert_eq!(
            driver.retained(id).unwrap().state.lock().await.info.asid.0,
            id
        );
    }
    assert_eq!(launches(&fixture).len(), 3);
    assert_eq!(loads(&fixture), 0);
    assert_eq!(news(&fixture), 3);

    // First turn makes the conversation non-empty; further switches load.
    driver.send_prompt(id, "hello", &[], None).await.unwrap();
    idle(&driver, id).await.unwrap();
    driver.set_auto_approve(id, true).await.unwrap();
    assert_eq!(driver.auto_approve(id).await.unwrap(), Some(true));
    assert_eq!(
        launches(&fixture).last().unwrap(),
        "--force acp --after|full-access"
    );
    assert_eq!(loads(&fixture), 1);

    // A turn waits on an approval: refused, same process, nothing resolved.
    driver.send_prompt(id, "approval", &[], None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while driver
            .retained(id)
            .unwrap()
            .state
            .lock()
            .await
            .permissions
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let refusal = driver.set_auto_approve(id, false).await.unwrap_err();
    assert!(refusal
        .to_string()
        .contains("Bypass fixture is working; switch YOLO when it is idle"));
    assert_eq!(driver.auto_approve(id).await.unwrap(), Some(true));
    assert_eq!(loads(&fixture), 1);
    assert!(!driver
        .retained(id)
        .unwrap()
        .state
        .lock()
        .await
        .permissions
        .is_empty());
    driver.shutdown().await;
}

#[tokio::test]
async fn launch_bypass_auto_approve_persists_across_driver_restart() {
    let fixture = Fixture::new().await;
    let binary = fixture.directory.join("mock-fx");
    let script = std::fs::read_to_string(&binary).unwrap().replace(
        "    if method=='initialize':\n",
        "    if method=='initialize':\n        open('launches.log','a').write(' '.join(sys.argv[1:])+'|'+os.environ.get('FX_PERMISSION_MODE','-')+'\\n')\n",
    );
    std::fs::write(&binary, script).unwrap();
    let db_path = fixture.directory.join("bypass-state.sqlite3");
    let db = crate::platform::store::sqlite::SqliteStore::open(
        &db_path,
        None,
        &[LAUNCH_BYPASS_MIGRATION],
    )
    .unwrap();

    let make_driver = |db: Arc<crate::platform::store::sqlite::SqliteStore>| {
        let drv = AcpDriver::<LaunchBypassFixture>::new(
            fixture.driver.binary.clone(),
            fixture.driver.default_directory.clone(),
            Arc::new(MemoryMirror::for_agent("cursor")),
            broadcast::channel(256).0,
        );
        drv.set_idle_timeout(Duration::from_secs(10));
        async move {
            drv.attach_store(db).await;
            drv
        }
    };

    // 1. Create empty session, enable auto-approve (triggers empty rebind to native_id),
    //    then send a turn so the native session is saved under its rebound native_id.
    let drv1 = make_driver(db.clone()).await;
    let info = drv1.create_session(None, None, None).await.unwrap();
    let app_id = info.asid.0.clone();
    drv1.set_auto_approve(&app_id, true).await.unwrap();
    assert_eq!(drv1.auto_approve(&app_id).await.unwrap(), Some(true));
    let rebound_native_id = drv1
        .native_ids
        .lock()
        .unwrap()
        .get(&app_id)
        .cloned()
        .unwrap_or_else(|| app_id.clone());
    drv1.send_prompt(&app_id, "hello", &[], None).await.unwrap();
    idle(&drv1, &app_id).await.unwrap();
    drv1.shutdown().await;

    // 2. Simulate Gateway restart: brand-new driver attached to the same SQLite DB.
    //    Persisted flag must restore under `rebound_native_id` and relaunch with LAUNCH_BYPASS!
    let drv2 = make_driver(db.clone()).await;
    assert_eq!(
        drv2.auto_approve(&rebound_native_id).await.unwrap(),
        Some(true),
        "auto_approve must survive restart for launch-bypass ACP sessions"
    );
    drv2.load_once(&rebound_native_id).await.unwrap();
    assert_eq!(
        launches(&fixture).last().unwrap(),
        "--force acp --after|full-access"
    );

    // 3. Disabling auto_approve clears persistence across a subsequent restart.
    drv2.set_auto_approve(&rebound_native_id, false)
        .await
        .unwrap();
    assert_eq!(
        drv2.auto_approve(&rebound_native_id).await.unwrap(),
        Some(false)
    );
    drv2.shutdown().await;

    let drv3 = make_driver(db).await;
    assert_eq!(
        drv3.auto_approve(&rebound_native_id).await.unwrap(),
        Some(false),
        "disabling auto_approve must clear the persisted flag"
    );
    drv3.shutdown().await;
}

/// The account the fake stored login names now (`signed_in_account`).
static SIGNED_IN: AtomicU64 = AtomicU64::new(1);

struct AccountFixture;
impl AcpProvider for AccountFixture {
    const KIND: &'static str = "fx";
    const LABEL: &'static str = "Account fixture";
    const ARGS: &'static [&'static str] = &["acp"];
    const REQUIRE_MESSAGE_ID: bool = true;
    const MODEL_SELECTION: bool = true;
    const IDLE_RETIREMENT: bool = true;
    fn recovery_snapshot<'a>(
        binary: &'a str,
        directory: &'a str,
        id: &'a str,
        stop: &'a CancellationToken,
    ) -> AgentFuture<'a, NativeSnapshot> {
        RecoverableFixture::recovery_snapshot(binary, directory, id, stop)
    }
    fn signed_in_account<'a>(_: &'a CancellationToken) -> AgentFuture<'a, Option<u64>> {
        Box::pin(async { Ok(Some(SIGNED_IN.load(Ordering::Acquire))) })
    }
}

/// A child started before the user signed in as someone else is let go as
/// soon as it is idle, well inside its warm window, so it cannot write the
/// old login back; the session's next child starts as the new account.
#[tokio::test]
async fn an_idle_child_of_a_replaced_login_is_retired() {
    let fixture = Fixture::new().await;
    SIGNED_IN.store(1, Ordering::Release);
    let driver = AcpDriver::<AccountFixture>::new(
        fixture.driver.binary.clone(),
        fixture.driver.default_directory.clone(),
        Arc::new(MemoryMirror::for_agent("fx")),
        broadcast::channel(256).0,
    );
    driver.set_idle_timeout(Duration::from_secs(3600));
    let id = driver
        .create_session(None, None, None)
        .await
        .unwrap()
        .asid
        .0;
    driver.send_prompt(&id, "hello", &[], None).await.unwrap();
    idle(&driver, &id).await.unwrap();
    let sweep = || async {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // The limits read sees the same login: the child stays warm.
    driver.limits_store.record_account(1);
    sweep().await;
    assert!(driver.retained(&id).is_some());
    // The user signed in as another account.
    SIGNED_IN.store(2, Ordering::Release);
    driver.limits_store.record_account(2);
    sweep().await;
    dormant(&driver, &id).await;
    driver.prepare_selected_session(&id).await.unwrap();
    assert_eq!(driver.retained(&id).unwrap().account, Some(2));
    driver.shutdown().await;
}
