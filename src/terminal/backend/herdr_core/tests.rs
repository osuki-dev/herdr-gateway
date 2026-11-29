use super::*;

#[test]
fn an_uppercase_letter_keeps_its_shift() {
    assert_eq!(translate_gateway_key("A").unwrap(), "shift+a");
    assert_eq!(translate_gateway_key("ctrl+c").unwrap(), "ctrl+c");
    assert_eq!(translate_gateway_key("escape").unwrap(), "esc");
}

#[test]
fn only_local_addresses_are_terminal_ids() {
    for ok in ["t1", "t42", "t1b"] {
        assert!(is_terminal_address(ok), "{ok}");
    }
    for bad in ["", "t", "tx", "rohan/t7", "my-shell", "t1/../x", "T1"] {
        assert!(!is_terminal_address(bad), "{bad}");
    }
}

#[cfg(herdr_core_embedded)]
mod real_core {
    use super::*;
    use crate::terminal::backend::herdr_core::test_core::TestCore;

    fn backend(core: &TestCore) -> HerdrCoreBackend {
        HerdrCoreBackend::new(Some(core.socket().to_path_buf()))
    }

    async fn new_tab(backend: &HerdrCoreBackend) -> PaneId {
        backend
            .create_tab(&CreateTab {
                workspace_id: None,
                cwd: Some(PathBuf::from("/tmp")),
                label: Some("Tab".into()),
                focus: true,
                env: None,
            })
            .await
            .unwrap()
            .active_pane_id
            .unwrap()
    }

    #[tokio::test]
    async fn real_errors_map_to_backend_errors() {
        let core = TestCore::start();
        let backend = backend(&core);
        let missing = PaneId::new("t999");
        assert!(matches!(
            backend.get_pane(&missing).await,
            Err(BackendError::InvalidTarget(_))
        ));
        assert!(matches!(
            backend.send_keys(&missing, &["enter".to_owned()]).await,
            Err(BackendError::InvalidTarget(_))
        ));
        let pane = new_tab(&backend).await;
        assert!(matches!(
            backend.send_keys(&pane, &["ctrl+shift+a".to_owned()]).await,
            Err(BackendError::KeyUnsupported(_))
        ));
        backend.close_pane(&pane).await.unwrap();
        assert!(matches!(
            backend.send_text(&pane, "x", SendTextMode::Keys).await,
            Err(BackendError::InvalidTarget(_))
        ));
        assert!(matches!(
            backend.close_pane(&pane).await,
            Err(BackendError::InvalidTarget(_))
        ));
    }

    #[tokio::test]
    async fn closed_and_exited_terminals_do_not_linger() {
        let core = TestCore::start();
        let backend = backend(&core);
        let closed = new_tab(&backend).await;
        let exited = new_tab(&backend).await;
        backend.close_pane(&closed).await.unwrap();
        backend
            .send_text(&exited, "exit\r", SendTextMode::Keys)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let all = backend
                .call("terminal.list", json!({ "all": true }))
                .await
                .unwrap();
            if all["terminals"].as_array().unwrap().is_empty() && all["hidden_finished"] == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "finished terminals left behind: {all}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn typing_does_not_resize_a_terminal() {
        let core = TestCore::start();
        let backend = backend(&core);
        let pane = new_tab(&backend).await;
        let size = |t: HcTerminal| (t.cols, t.rows);
        let unwatched = size(backend.get_terminal(pane.as_str()).await.unwrap());
        backend
            .send_text(&pane, "echo a", SendTextMode::Keys)
            .await
            .unwrap();
        assert_eq!(
            size(backend.get_terminal(pane.as_str()).await.unwrap()),
            unwatched
        );

        // A viewer at its own size keeps it while input arrives from elsewhere.
        let mut viewer = HcAttach::connect(
            core.socket(),
            pane.as_str(),
            AttachOptions {
                cols: 90,
                rows: 30,
                ..AttachOptions::default()
            },
        )
        .await
        .unwrap();
        backend
            .send_text(&pane, "echo b", SendTextMode::Keys)
            .await
            .unwrap();
        backend
            .send_keys(&pane, &["enter".to_owned()])
            .await
            .unwrap();
        assert_eq!(
            size(backend.get_terminal(pane.as_str()).await.unwrap()),
            (90, 30)
        );
        viewer.detach().await.unwrap();
    }

    #[tokio::test]
    async fn a_key_right_after_typing_is_not_held_back() {
        let core = TestCore::start();
        let backend = backend(&core);
        let pane = new_tab(&backend).await;
        backend
            .send_text(&pane, "echo hi", SendTextMode::Keys)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        backend
            .send_keys(&pane, &["enter".to_owned()])
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "terminal.keys waited {:?} for keyboard quiet",
            started.elapsed()
        );
    }

    #[tokio::test]
    #[ignore = "needs an older herdr-core executable in MUQUN_TEST_OLDER_HERDR_CORE"]
    async fn an_older_running_core_is_upgraded_and_its_terminals_survive() {
        let older = std::env::var_os("MUQUN_TEST_OLDER_HERDR_CORE")
            .expect("set MUQUN_TEST_OLDER_HERDR_CORE to an older herdr-core executable");
        let core = TestCore::start_from(Some(std::path::Path::new(&older)));
        let backend = backend(&core);
        let old_version = backend.hello().await.unwrap().version;
        assert_ne!(old_version, server::VERSION);
        let pane = new_tab(&backend).await;
        let before = backend.get_terminal(pane.as_str()).await.unwrap();

        // Blocking, as on the supervisor's worker; nothing else runs here.
        let running = core.ensure().unwrap();
        assert_eq!(running.version, server::VERSION);

        let after = backend.get_terminal(pane.as_str()).await.unwrap();
        assert!(after.is_live(), "the upgrade ended {pane:?}");
        assert_eq!(after.pid, before.pid, "the shell was replaced");
    }

    #[tokio::test]
    async fn a_server_not_run_from_the_gateways_copy_is_left_alone() {
        let elsewhere = tempfile::Builder::new()
            .prefix("mq-hcx-")
            .tempdir_in("/tmp")
            .unwrap();
        let foreign = server::materialise(elsewhere.path()).unwrap();
        let core = TestCore::start_with(Some(&foreign), true);
        let refused = core.ensure().unwrap_err().to_string();
        assert!(refused.contains("not this gateway's own copy"), "{refused}");
        assert!(backend(&core).hello().await.is_ok(), "it was left running");
    }
}
