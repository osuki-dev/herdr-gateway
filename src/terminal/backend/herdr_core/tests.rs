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

    /// Two sockets for one scratch herdr-core state, as on a machine whose
    /// earlier gateway ran its own server at a configured socket: herdr-core
    /// runs one core per session and state, wherever it listens.
    struct TwoSockets {
        dir: PathBuf,
        legacy: PathBuf,
        default: PathBuf,
    }

    impl TwoSockets {
        fn new() -> Self {
            let dir = PathBuf::from(format!(
                "/tmp/mq-mv-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..10]
            ));
            for sub in ["old", "new", "state", "config"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            for sub in ["old", "new"] {
                server::private_dir(&dir.join(sub)).unwrap();
            }
            Self {
                legacy: dir.join("old/hc.sock"),
                default: dir.join("new/hc.sock"),
                dir,
            }
        }

        fn ensure(&self, socket: &Path) -> anyhow::Result<server::Running> {
            server::ensure_with(
                socket,
                &server::binary_root().unwrap(),
                &[
                    ("XDG_STATE_HOME", self.dir.join("state").as_path()),
                    ("XDG_CONFIG_HOME", self.dir.join("config").as_path()),
                ],
            )
        }

        fn state(&self) -> server::Retired {
            server::retired_state(&self.legacy, &server::binary_root().unwrap())
        }
    }

    impl Drop for TwoSockets {
        fn drop(&mut self) {
            for socket in [&self.legacy, &self.default] {
                let _ = server::stop_own_server(socket);
            }
            // A shell's login hooks can still write into the scratch state
            // just after the server stops; remove until it stays gone.
            for _ in 0..10 {
                let _ = std::fs::remove_dir_all(&self.dir);
                std::thread::sleep(Duration::from_millis(300));
                if !self.dir.exists() {
                    break;
                }
            }
        }
    }

    /// The upgrade that left terminals down: the gateway's own empty server
    /// on the old socket keeps a second core from starting on the new one.
    /// The start stops it and comes up on the new socket in the same pass.
    #[tokio::test]
    async fn an_empty_own_server_on_another_socket_is_stopped_and_replaced() {
        let sockets = TwoSockets::new();
        sockets.ensure(&sockets.legacy).unwrap();
        assert_eq!(sockets.state(), server::Retired::Empty);
        sockets.ensure(&sockets.default).unwrap();
        assert!(
            server::probe(&sockets.legacy).unwrap().is_none(),
            "the old one stopped"
        );
        assert!(server::probe(&sockets.default).unwrap().is_some());
        let backend = HerdrCoreBackend::new(Some(sockets.default.clone()));
        new_tab(&backend).await;
    }

    /// With a live terminal on the old socket the terminal stays there; once
    /// it ends, the move stops the old server and the new socket takes over.
    #[tokio::test]
    async fn a_live_terminal_keeps_the_old_socket_until_it_ends() {
        let sockets = TwoSockets::new();
        sockets.ensure(&sockets.legacy).unwrap();
        let old = HerdrCoreBackend::new(Some(sockets.legacy.clone()));
        let pane = new_tab(&old).await;
        let moved = std::sync::atomic::AtomicBool::new(false);
        let choose = || {
            server::retired_socket_choice(&sockets.legacy, sockets.default.clone(), &moved, |_| {
                sockets.state()
            })
        };
        assert_eq!(choose(), sockets.legacy);
        let refused = sockets.ensure(&sockets.default).unwrap_err().to_string();
        assert!(refused.contains("open terminals"), "{refused}");
        assert!(
            server::probe(&sockets.legacy).unwrap().is_some(),
            "nothing was stopped"
        );

        old.close_pane(&pane).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while sockets.state() != server::Retired::Empty {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the terminal did not end"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(choose(), sockets.default);
        assert!(
            server::probe(&sockets.legacy).unwrap().is_none(),
            "the old one stopped"
        );
        sockets.ensure(&sockets.default).unwrap();
        new_tab(&HerdrCoreBackend::new(Some(sockets.default.clone()))).await;
    }
}
