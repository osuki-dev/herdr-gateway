//! `exec.run`: a shell command typed into a new, visible terminal tab, with
//! its exit code read back from a marker line the same typed line prints.
//!
//! The command runs in the user's own terminal, where they can watch it and
//! take over. On exit 0 the tab closes; otherwise it stays so the user can
//! look at what went wrong.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context as _};
use tokio::time::Instant;

use super::domain::{
    now_ms, Requested, Task, TaskBinding, TaskChange, TaskId, TaskKind, TaskOrigin, TaskState,
};
use super::may_touch;
use super::ports::TaskStore;
use crate::backend::{
    CreateTab, OutputFormat, OutputSource, PaneId, ReadPane, SendTextMode, TabId, TerminalBackend,
};
use crate::platform::config::SessionConfig;
use crate::terminal::exit_marker::{
    command_line, find_exit_after_command, output_after_command, script_line,
};
use crate::{terminal_backend, AppState};

/// The longest a call blocks; the caller polls again after that.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(45);
/// The last bytes of output a caller sees.
pub(crate) const TAIL_BYTES: usize = 8 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const READ_LINES: u32 = 400;
const LABEL_CHARS: usize = 24;
const SOURCE: &str = "run_command";
/// The error `start` gives when no configured session's backend answers.
pub(crate) const NO_TERMINAL: &str = "no reachable terminal session";
/// The pane is missing, changed, or cannot provide its bound shell identity.
const PANE_UNVERIFIED: &str = "the task's pane identity could not be verified";
/// A command whose shell is back at its prompt with no exit marker to read.
pub(crate) const ENDED_UNREPORTED: &str =
    "the command ended without reporting its exit code (its shell is back at the prompt); exit unknown";
pub(crate) const NEVER_DISPATCHED: &str = "never dispatched";
/// The longest line typed into the new tab as it is. Its shell may not be
/// reading yet, so the line can land in the terminal's canonical-mode buffer,
/// which silently drops a line longer than `MAX_CANON` (1024 bytes on macOS,
/// 4096 on Linux): the command would never run. A longer command is staged
/// in a file and a short line runs it.
const TYPED_LINE_MAX: usize = 768;
const STAGED_DIR: &str = "exec-commands";

/// The line to type for `command`, staging it in [`staged_script`] when the
/// typed line would be longer than [`TYPED_LINE_MAX`]. The file is the
/// owner's alone and removes itself before the command runs.
fn typed_line(command: &str, job_id: &str) -> anyhow::Result<String> {
    let line = command_line(command, job_id);
    if line.len() <= TYPED_LINE_MAX {
        return Ok(line);
    }
    let script = staged_script(job_id)?;
    if let Some(dir) = script.parent() {
        crate::platform::store::ensure_secret_dir(dir)?;
    }
    crate::platform::store::write_secret_file(
        &script,
        format!("rm -f -- \"$0\"\n{command}\n").as_bytes(),
    )
    .context("stage the command")?;
    Ok(script_line(&script.to_string_lossy(), job_id))
}

fn staged_script(job_id: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::platform::store::state_dir()?
        .join(STAGED_DIR)
        .join(format!("{job_id}.sh")))
}

pub(crate) struct RunRequest {
    pub cwd: PathBuf,
    pub command: String,
    /// At most [`MAX_WAIT`].
    pub timeout: Duration,
    /// The requester's reference for it (another computer's create): how a
    /// create that got no answer finds its task.
    pub client_ref: Option<String>,
    /// What the caller calls it (`exec.run` `name`): its task's `label`, the
    /// tab's name, and how `tasks.wait`/`tasks.cancel`/`tasks.read` find it.
    pub name: Option<String>,
    /// Text whose appearance in the output ends the wait while the command
    /// keeps running (`exec.run` `ready`): a server that is up.
    pub ready: Option<String>,
}

pub(crate) struct RunHandle {
    pub task: Task,
    /// `None` while the command is still running.
    pub exit_code: Option<i32>,
    /// What the command printed so far, the last [`TAIL_BYTES`].
    pub stdout_tail: String,
    pub duration_ms: u64,
    /// The request's `ready` text was seen in the output.
    pub ready: bool,
}

/// Open a tab in `request.cwd` on the first reachable session, type the
/// command there, and wait up to `request.timeout` for it to finish.
pub(crate) async fn start(
    state: &AppState,
    store: &dyn TaskStore,
    by: Requested,
    request: RunRequest,
) -> anyhow::Result<RunHandle> {
    launch(state, store, by, request, TaskId::new()).await
}

async fn launch(
    state: &AppState,
    store: &dyn TaskStore,
    by: Requested,
    request: RunRequest,
    id: TaskId,
) -> anyhow::Result<RunHandle> {
    let deadline = Instant::now() + request.timeout.min(MAX_WAIT);
    let (session, backend) = reachable_session(state)
        .await
        .ok_or_else(|| anyhow!(NO_TERMINAL))?;
    let label: String = match &request.name {
        Some(name) => name.clone(),
        None => request.command.chars().take(LABEL_CHARS).collect(),
    };
    let tab = backend
        .create_tab(&CreateTab {
            workspace_id: None,
            cwd: Some(request.cwd.clone()),
            label: Some(format!("muqun · {label}")),
            focus: false,
            env: None,
        })
        .await
        .context("create the command tab")?;
    // The new pane and its shell pid, which binds the task to this shell
    // rather than to an id tmux may hand out again after a restart.
    let tab_id = tab.id.clone();
    let found = match tab.active_pane_id.clone() {
        Some(pane_id) => backend
            .get_pane(&pane_id)
            .await
            .context("read the new pane")
            .and_then(|pane| {
                if pane.id == pane_id {
                    Ok((pane_id, pane.shell_pid))
                } else {
                    Err(anyhow!("the new tab returned another pane"))
                }
            }),
        None => backend
            .list_panes()
            .await
            .context("list panes")
            .and_then(|panes| {
                panes
                    .into_iter()
                    .find(|pane| pane.tab_id == tab.id)
                    .map(|pane| (pane.id, pane.shell_pid))
                    .ok_or_else(|| anyhow!("the new tab has no pane"))
            }),
    };
    let (pane_id, shell_pid) = match found {
        Ok(found) => found,
        Err(error) => {
            close_unused(backend.as_ref(), &tab_id).await;
            return Err(error);
        }
    };
    let now = now_ms();
    let recorded = async {
        let task = store
            .insert(&Task {
                id,
                kind: TaskKind::Command,
                goal: request.command.clone(),
                cwd: Some(request.cwd.to_string_lossy().into_owned()),
                binding: TaskBinding::Pane {
                    session_id: session.id.clone(),
                    pane_id: pane_id.as_str().to_owned(),
                    tab_id: Some(tab.id.as_str().to_owned()),
                    shell_pid,
                    agent_id: None,
                    agent_job: None,
                    model: None,
                    variant: None,
                    agent_session_id: None,
                },
                state: TaskState::Queued,
                summary: None,
                exit_code: None,
                created_by: by.by,
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: by.parent,
                origin: by.origin,
                label: request.name.clone(),
                requester_name: by.name,
                session_title: None,
                mentions: Vec::new(),
                client_ref: request.client_ref.clone(),
                requester_server_id: by.server_id,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await?;
        store
            .transition(&task.id, change(TaskState::Dispatching))
            .await
    };
    let task = match recorded.await {
        Ok(task) => task,
        Err(error) => {
            close_unused(backend.as_ref(), &tab_id).await;
            return Err(error);
        }
    };
    let typed = async {
        let line = typed_line(&request.command, &task.id.0)?;
        backend
            .send_text(&pane_id, &line, SendTextMode::Paste)
            .await?;
        backend.send_keys(&pane_id, &["Enter".to_owned()]).await?;
        anyhow::Ok(())
    };
    if let Err(error) = typed.await {
        if let Ok(script) = staged_script(&task.id.0) {
            let _ = std::fs::remove_file(script);
        }
        let why = format!("the command could not be typed: {error:#}");
        let failed = TaskChange {
            summary: Some(super::domain::one_line(&why, super::service::SUMMARY_CHARS)),
            note: Some(why),
            ..change(TaskState::Failed)
        };
        store.transition(&task.id, failed).await?;
        return Err(error.context("type the command"));
    }
    let task = store
        .transition(&task.id, change(TaskState::Working))
        .await?;
    match poll_until(state, store, &task, deadline, request.ready.as_deref()).await {
        Ok(handle) => Ok(handle),
        Err(error) => {
            // Dispatch already happened. Losing observation must not lose the
            // handle or invite the caller to execute the command again.
            tracing::warn!(task = %task.id.0, %error, "exec.run: command started but observation failed");
            Ok(RunHandle {
                duration_ms: now_ms().saturating_sub(task.created_ms),
                task,
                exit_code: None,
                stdout_tail: String::new(),
                ready: false,
            })
        }
    }
}

/// A peer cannot poll this pane itself. Keep observing after its create
/// request returned a handle so tasks.wait and the result notice receive the
/// exit promptly, without waiting for the driver's sixty-second sweep.
/// This only observes the command already running; it never dispatches again.
pub(crate) fn follow_peer_command(state: &AppState, task: &Task) {
    if task.kind != TaskKind::Command
        || task.origin != TaskOrigin::Peer
        || task.state.is_terminal()
        || !state.tasks.claim_follow(&task.id)
    {
        return;
    }
    let (state, id) = (state.clone(), task.id.clone());
    tokio::spawn(async move {
        while let Ok(Some(task)) = state.tasks.task(&id).await {
            if task.state.is_terminal() {
                break;
            }
            match state.tasks.poll_once(&state, &task).await {
                Ok(handle) if !handle.task.state.is_terminal() => {}
                Ok(_) => break,
                Err(error) => {
                    tracing::debug!(task = %id.0, %error, "peer command observation unavailable");
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        state.tasks.release_follow(&id);
    });
}

/// Whether the shell of `task`'s pane is its terminal's foreground: nothing
/// it started runs any more. `None` when that cannot be told (no such pane
/// or shell, `ps` unanswered, a shell on no terminal).
pub(crate) async fn shell_in_front(state: &AppState, task: &Task) -> Option<bool> {
    let TaskBinding::Pane {
        session_id,
        pane_id,
        ..
    } = &task.binding
    else {
        return None;
    };
    let session = state.config.sessions.iter().find(|s| &s.id == session_id)?;
    let pane = terminal_backend(session)
        .get_pane(&PaneId::new(pane_id))
        .await
        .ok()?;
    let out = tokio::process::Command::new("ps")
        .args(["-o", "pgid=,tpgid=", "-p", &pane.shell_pid?.to_string()])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    in_front(&String::from_utf8_lossy(&out.stdout))
}

/// `ps -o pgid=,tpgid=` of a shell: in front when its terminal's foreground
/// group is its own. A process on no terminal has no foreground (`-1` on
/// Linux, `0` on macOS): `None`.
fn in_front(row: &str) -> Option<bool> {
    let mut fields = row.split_whitespace().map(str::parse::<i64>);
    let (pgid, tpgid) = (fields.next()?.ok()?, fields.next()?.ok()?);
    (tpgid > 0).then_some(tpgid == pgid)
}

/// A command task whose shell is back in front (`shell_in_front`) has
/// ended: one more read of its pane for the marker, which settles it as
/// ever; without one, its exit is unknown -- the pane was restored after a
/// restart, say, without the output -- and the task fails saying so (or
/// "never dispatched" when it was never typed). Whether the task moved.
pub(crate) async fn settle_unreported(
    state: &AppState,
    task: &Task,
    shell_in_front: Option<bool>,
) -> bool {
    if task.kind != TaskKind::Command || shell_in_front != Some(true) {
        return false;
    }
    match state.tasks.poll_once(state, task).await {
        Ok(handle) if handle.task.state != task.state => return true,
        Ok(_) => {}
        Err(_) => return false,
    }
    let why = if task.state == TaskState::Queued {
        NEVER_DISPATCHED
    } else {
        ENDED_UNREPORTED
    };
    let failed = TaskChange {
        summary: Some(why.to_owned()),
        note: Some(why.to_owned()),
        ..change(TaskState::Failed)
    };
    state.tasks.move_to(&task.id, failed).await.is_ok()
}

/// Close a tab nothing was typed into, so a failed start leaves none behind.
async fn close_unused(backend: &dyn TerminalBackend, tab_id: &TabId) {
    if let Err(error) = backend.close_tab(tab_id).await {
        tracing::warn!("exec.run: could not close the unused tab: {error}");
    }
}

/// Read the task's pane until its exit marker shows or `deadline` passes.
/// On exit the task moves to Done (0) or Failed (anything else) and an exit-0
/// tab is closed. Past the deadline the task is left Working.
pub(crate) async fn poll(
    state: &AppState,
    store: &dyn TaskStore,
    task: &Task,
    deadline: Instant,
) -> anyhow::Result<RunHandle> {
    poll_until(state, store, task, deadline, None).await
}

/// [`poll`], returning early once `ready` shows in the output.
async fn poll_until(
    state: &AppState,
    store: &dyn TaskStore,
    task: &Task,
    deadline: Instant,
    ready: Option<&str>,
) -> anyhow::Result<RunHandle> {
    let current = store
        .get(&task.id)
        .await?
        .ok_or_else(|| anyhow!("task not found"))?;
    match observe(state, store, &current, deadline, ready).await {
        Ok(handle) => Ok(handle),
        Err(error) => {
            // Another observer may have persisted the result and closed the
            // pane while this one still held its Working snapshot.
            match store.get(&task.id).await? {
                Some(current) if current.state.is_terminal() => Ok(recorded_result(current)),
                _ => Err(error),
            }
        }
    }
}

fn recorded_result(task: Task) -> RunHandle {
    let stdout_tail = task
        .summary
        .as_deref()
        .and_then(|summary| summary.split_once('\n'))
        .filter(|(first, _)| {
            task.exit_code
                .is_some_and(|code| *first == format!("exit {code}"))
        })
        .map(|(_, output)| tail(output))
        .unwrap_or_default();
    RunHandle {
        exit_code: task.exit_code,
        stdout_tail,
        duration_ms: task.updated_ms.saturating_sub(task.created_ms),
        task,
        ready: false,
    }
}

async fn observe(
    state: &AppState,
    store: &dyn TaskStore,
    task: &Task,
    deadline: Instant,
    ready: Option<&str>,
) -> anyhow::Result<RunHandle> {
    let duration_ms = || now_ms().saturating_sub(task.created_ms);
    if task.state.is_terminal() {
        return Ok(recorded_result(task.clone()));
    }
    let (backend, pane_id, tab_id) = pane_of(state, task).await?;
    let read = ReadPane {
        pane_id: pane_id.clone(),
        source: OutputSource::RecentUnwrapped,
        format: OutputFormat::Text,
        lines: READ_LINES,
        start: None,
        end: None,
    };
    loop {
        let text = backend
            .read_pane(&read)
            .await
            .context("read the pane")?
            .text;
        let stdout_tail = tail(output_after_command(&text, &task.id.0));
        if let Some(code) = find_exit_after_command(&text, &task.id.0) {
            let finished = TaskChange {
                exit_code: Some(code),
                // Kept whatever the code: an exit-0 tab closes now, and any
                // other pane may be closed later, taking the output with it.
                summary: Some(format!("exit {code}\n{stdout_tail}")),
                ..change(if code == 0 {
                    TaskState::Done
                } else {
                    TaskState::Failed
                })
            };
            let task = match store.transition(&task.id, finished).await {
                Ok(task) => task,
                // Cancelled meanwhile: that is the answer.
                Err(error) => store.get(&task.id).await?.ok_or(error)?,
            };
            if code == 0 {
                if let Some(tab_id) = &tab_id {
                    if let Err(error) = backend.close_tab(tab_id).await {
                        tracing::warn!("exec.run: could not close the finished tab: {error}");
                    }
                }
            }
            let ready = ready.is_some_and(|ready| stdout_tail.contains(ready));
            return Ok(RunHandle {
                task,
                exit_code: Some(code),
                stdout_tail,
                duration_ms: duration_ms(),
                ready,
            });
        }
        let up = ready.is_some_and(|ready| stdout_tail.contains(ready));
        if up || Instant::now() + POLL_INTERVAL > deadline {
            return Ok(RunHandle {
                task: task.clone(),
                exit_code: None,
                stdout_tail,
                duration_ms: duration_ms(),
                ready: up,
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Interrupt the command: Ctrl-C into its pane, best effort -- a pane that
/// is gone, or no longer the task's, is left alone, and the caller records
/// the cancel either way.
pub(crate) async fn interrupt(state: &AppState, task: &Task) {
    let sent = match pane_of(state, task).await {
        Ok((backend, pane_id, _)) => backend
            .send_keys(&pane_id, &["ctrl+c".to_owned()])
            .await
            .map_err(anyhow::Error::from),
        Err(error) => Err(error),
    };
    if let Err(error) = sent {
        tracing::warn!(task = %task.id.0, "exec.run: could not interrupt the command: {error:#}");
    }
}

pub(crate) async fn reachable_session(
    state: &AppState,
) -> Option<(SessionConfig, Box<dyn TerminalBackend>)> {
    for session in &state.config.sessions {
        let backend = terminal_backend(session);
        if backend.metadata().await.is_ok() {
            return Some((session.clone(), backend));
        }
    }
    None
}

/// The task's backend, pane and tab. A pane bound with a shell pid must
/// still run that shell: after a tmux restart the same id can name a
/// stranger's pane, which must not be read or interrupted.
async fn pane_of(
    state: &AppState,
    task: &Task,
) -> anyhow::Result<(Box<dyn TerminalBackend>, PaneId, Option<TabId>)> {
    let TaskBinding::Pane {
        session_id,
        pane_id,
        tab_id,
        shell_pid,
        ..
    } = &task.binding
    else {
        return Err(anyhow!("not a command task"));
    };
    let session = state
        .config
        .sessions
        .iter()
        .find(|session| &session.id == session_id)
        .ok_or_else(|| anyhow!("the task's terminal session is gone"))?;
    let backend = terminal_backend(session);
    let pane_id = PaneId::new(pane_id);
    if !may_touch(backend.as_ref(), &pane_id, *shell_pid).await {
        return Err(anyhow!(PANE_UNVERIFIED));
    }
    Ok((backend, pane_id, tab_id.as_deref().map(TabId::new)))
}

fn change(to: TaskState) -> TaskChange {
    TaskChange {
        to,
        source: SOURCE.into(),
        ..Default::default()
    }
}

/// The last [`TAIL_BYTES`] of `text`, cut on a char boundary.
fn tail(text: &str) -> String {
    let mut start = text.len().saturating_sub(TAIL_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::domain::{PrincipalKind, TaskPrincipal};
    use crate::tasks::store_sqlite::SqliteTaskStore;
    use crate::test_support::{output_state, FakeHerdr};
    use serde_json::{json, Value};

    const ID: &str = "t_runtest";

    fn principal() -> Requested {
        Requested::mcp(TaskPrincipal {
            kind: PrincipalKind::Assistant,
            id: "pane:default/w1:p1".into(),
        })
    }

    fn request(command: &str, timeout: Duration) -> RunRequest {
        RunRequest {
            cwd: std::env::temp_dir(),
            command: command.into(),
            timeout,
            client_ref: None,
            name: None,
            ready: None,
        }
    }

    /// Prompt, then the echoed typed line, then output and the marker -- what
    /// a pane shows across three reads.
    fn screens(command: &str, output: &str, code: i32) -> Vec<String> {
        let echo = format!("$ {}", command_line(command, ID));
        vec![
            "$ ".into(),
            echo.clone(),
            format!("{echo}\n{output}\u{1f}muqun-exit:{ID}:{code}\u{1f}\n$ "),
        ]
    }

    fn methods(herdr: &FakeHerdr, method: &str) -> Vec<Value> {
        herdr
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call["method"] == method)
            .cloned()
            .collect()
    }

    async fn run(
        screens: Vec<String>,
        command: &str,
        timeout: Duration,
    ) -> (FakeHerdr, SqliteTaskStore, RunHandle) {
        let herdr = FakeHerdr::start(screens.iter().map(String::as_str).collect());
        let state = output_state(&herdr);
        let store = SqliteTaskStore::new(state.db.clone());
        let handle = launch(
            &state,
            &store,
            principal(),
            request(command, timeout),
            TaskId(ID.into()),
        )
        .await
        .unwrap();
        (herdr, store, handle)
    }

    /// `exec.run` on the embedded herdr-core, on a scratch server: a
    /// command's output and exit code come back, a failing one keeps its
    /// terminal and a succeeding one closes it, and a long one stops on
    /// interrupt.
    #[cfg(herdr_core_embedded)]
    #[tokio::test]
    async fn commands_run_on_a_real_herdr_core_terminal() {
        use crate::terminal::backend::herdr_core::test_core::TestCore;
        let core = TestCore::start();
        let mut state = crate::test_support::test_state("admin", Vec::new());
        state.config.sessions[0].socket_path = core.socket().to_string_lossy().into_owned();
        let store = SqliteTaskStore::new(state.db.clone());
        let backend = crate::terminal_backend(&state.config.sessions[0]);
        let live = |pane: String| {
            let backend = &backend;
            async move {
                backend
                    .list_panes()
                    .await
                    .unwrap()
                    .iter()
                    .any(|p| p.id.as_str() == pane)
            }
        };
        let pane_of = |task: &Task| match &task.binding {
            TaskBinding::Pane { pane_id, .. } => pane_id.clone(),
            other => panic!("{other:?}"),
        };

        let failing = launch(
            &state,
            &store,
            principal(),
            request("echo real-hc-out; exit 3", Duration::from_secs(30)),
            TaskId::new(),
        )
        .await
        .unwrap();
        assert_eq!(failing.exit_code, Some(3), "{}", failing.stdout_tail);
        assert!(
            failing.stdout_tail.contains("real-hc-out"),
            "{}",
            failing.stdout_tail
        );
        assert_eq!(failing.task.state, TaskState::Failed);
        assert!(
            live(pane_of(&failing.task)).await,
            "a failure keeps its terminal"
        );

        let passing = launch(
            &state,
            &store,
            principal(),
            request("echo real-hc-ok", Duration::from_secs(30)),
            TaskId::new(),
        )
        .await
        .unwrap();
        assert_eq!(passing.exit_code, Some(0), "{}", passing.stdout_tail);
        assert!(
            passing.stdout_tail.contains("real-hc-ok"),
            "{}",
            passing.stdout_tail
        );
        assert_eq!(passing.task.state, TaskState::Done);
        assert!(
            !live(pane_of(&passing.task)).await,
            "a success closes its terminal"
        );

        // Longer than any terminal's canonical-mode line, which dropped it
        // unrun when typed into a shell not yet reading (macOS: 1 KiB).
        let wide = format!(": {}; echo real-hc-wide-ok", "x".repeat(6000));
        let wide = launch(
            &state,
            &store,
            principal(),
            request(&wide, Duration::from_secs(30)),
            TaskId::new(),
        )
        .await
        .unwrap();
        assert_eq!(wide.exit_code, Some(0), "{}", wide.stdout_tail);
        assert!(
            wide.stdout_tail.contains("real-hc-wide-ok"),
            "{}",
            wide.stdout_tail
        );
        assert!(
            !staged_script(&wide.task.id.0).unwrap().exists(),
            "the staged command is removed"
        );

        let long = launch(
            &state,
            &store,
            principal(),
            request("sleep 300", Duration::from_secs(2)),
            TaskId::new(),
        )
        .await
        .unwrap();
        assert_eq!(long.exit_code, None);
        assert_eq!(long.task.state, TaskState::Working);
        assert_eq!(shell_in_front(&state, &long.task).await, Some(false));
        interrupt(&state, &long.task).await;
        // Ctrl-C ends the command and its wrapper, so no exit marker: the
        // shell back in front is what ends the task.
        tokio::time::timeout(Duration::from_secs(20), async {
            while shell_in_front(&state, &long.task).await != Some(true) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the interrupted command ends");
        assert!(settle_unreported(&state, &long.task, Some(true)).await);
        let ended = store.get(&long.task.id).await.unwrap().unwrap();
        assert_eq!(ended.state, TaskState::Failed);
    }

    #[tokio::test]
    async fn a_failing_command_reports_its_exit_code_and_keeps_its_pane() {
        let command = "echo hi; exit 3";
        let (herdr, store, handle) = run(
            screens(command, "hi\n", 3),
            command,
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(handle.exit_code, Some(3));
        assert_eq!(handle.stdout_tail, "hi\n");
        let task = store.get(&TaskId(ID.into())).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(task.exit_code, Some(3));
        assert_eq!(task.summary.as_deref(), Some("exit 3\nhi\n"));
        assert_eq!(task.kind, TaskKind::Command);
        assert_eq!(task.goal, command);
        assert_eq!(handle.task, task);
        assert!(
            methods(&herdr, "tab.close").is_empty(),
            "a failure keeps its pane"
        );

        let create = &methods(&herdr, "tab.create")[0]["params"];
        assert_eq!(create["label"], "muqun · echo hi; exit 3");
        assert_eq!(create["focus"], false);
        assert_eq!(create["cwd"], json!(std::env::temp_dir()));
        let typed = &methods(&herdr, "pane.send_text")[0]["params"];
        assert_eq!(
            typed["text"],
            format!(
                "sh -c 'PAGER=cat GIT_PAGER=cat sh -c \"$1\"; printf \"\\037muqun-exit:%s:%d\\037\\n\" \"$2\" \"$?\"' sh 'echo hi; exit 3' {ID}"
            )
        );
        assert_eq!(herdr.enters().len(), 1);
        let path: Vec<TaskState> = store
            .events(&task.id)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.to)
            .collect();
        assert_eq!(
            path,
            [
                TaskState::Queued,
                TaskState::Dispatching,
                TaskState::Working,
                TaskState::Failed
            ]
        );
    }

    #[tokio::test]
    async fn a_successful_command_closes_its_tab() {
        let (herdr, store, handle) =
            run(screens("true", "", 0), "true", Duration::from_secs(10)).await;
        assert_eq!(handle.exit_code, Some(0));
        assert_eq!(handle.stdout_tail, "");
        let task = store.get(&TaskId(ID.into())).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Done);
        let closed = methods(&herdr, "tab.close");
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0]["params"]["tab_id"], "w1:t9");
    }

    #[tokio::test]
    async fn a_real_command_without_a_final_newline_completes_with_exact_output() {
        let command = "printf no-newline";
        let line = command_line(command, ID);
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&line)
            .output()
            .unwrap();
        let captured = String::from_utf8(output.stdout).unwrap();
        let screen = format!("$ {line}\n{captured}$ ");
        let (herdr, store, handle) = run(vec![screen], command, Duration::from_secs(2)).await;
        assert_eq!(handle.task.state, TaskState::Done);
        assert_eq!(handle.exit_code, Some(0));
        assert_eq!(handle.stdout_tail, "no-newline");
        assert_eq!(
            store
                .get(&handle.task.id)
                .await
                .unwrap()
                .unwrap()
                .summary
                .as_deref(),
            Some("exit 0\nno-newline")
        );
        assert_eq!(herdr.enters().len(), 1);
        assert_eq!(methods(&herdr, "tab.close").len(), 1);
    }

    #[tokio::test]
    async fn a_peer_command_finishes_after_create_returned_without_another_wait() {
        let screens = screens("echo hi", "hi\n", 0);
        let herdr = FakeHerdr::start(screens.iter().map(String::as_str).collect());
        let state = output_state(&herdr);
        let store = SqliteTaskStore::new(state.db.clone());
        let mut by = principal();
        by.origin = TaskOrigin::Peer;
        let handle = launch(
            &state,
            &store,
            by,
            request("echo hi", Duration::ZERO),
            TaskId(ID.into()),
        )
        .await
        .unwrap();
        assert_eq!(handle.task.state, TaskState::Working);
        follow_peer_command(&state, &handle.task);
        follow_peer_command(&state, &handle.task);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let task = state.tasks.task(&handle.task.id).await.unwrap().unwrap();
                if task.state == TaskState::Done {
                    assert_eq!(task.exit_code, Some(0));
                    assert!(task.summary.as_deref().unwrap().contains("hi"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(herdr.enters().len(), 1, "the command is never sent twice");
    }

    #[tokio::test]
    async fn an_observation_failure_after_dispatch_preserves_the_handle_and_recovers() {
        let screens = screens("echo hi", "hi\n", 0);
        let herdr = FakeHerdr::start(screens.iter().map(String::as_str).collect());
        herdr.set_panes(new_pane(100));
        herdr.set_process_shells([Some(100), None, None, None, Some(100)]);
        let state = output_state(&herdr);
        let store = SqliteTaskStore::new(state.db.clone());
        let mut by = principal();
        by.origin = TaskOrigin::Peer;
        let handle = launch(
            &state,
            &store,
            by,
            request("echo hi", Duration::from_secs(5)),
            TaskId(ID.into()),
        )
        .await
        .unwrap();
        assert_eq!(handle.task.state, TaskState::Working);
        assert_eq!(handle.exit_code, None);
        assert!(
            methods(&herdr, "pane.read").is_empty(),
            "unknown proof never grants a read"
        );
        let keys = herdr.enters().len();
        interrupt(&state, &handle.task).await;
        assert_eq!(
            herdr.enters().len(),
            keys,
            "unknown proof never grants an interrupt"
        );
        follow_peer_command(&state, &handle.task);
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let task = store.get(&handle.task.id).await.unwrap().unwrap();
                if task.state == TaskState::Done {
                    assert_eq!(task.exit_code, Some(0));
                    assert_eq!(task.summary.as_deref(), Some("exit 0\nhi\n"));
                    // Done is persisted before the observer awaits tab.close.
                    // Wait for both effects before inspecting cleanup below.
                    if !methods(&herdr, "tab.close").is_empty() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            herdr.enters().len(),
            1,
            "observation recovery never redispatches"
        );
        assert_eq!(methods(&herdr, "tab.close").len(), 1);
        assert_eq!(
            methods(&herdr, "pane.list").len(),
            0,
            "launch and polls only ask for their own pane"
        );
    }

    #[tokio::test]
    async fn peer_observers_release_ownership_when_the_task_ends_or_disappears() {
        for outcome in ["cancelled", "deleted", "pane gone"] {
            let echo = format!("$ {}\n", command_line("sleep 60", ID));
            let herdr = FakeHerdr::start(vec![&echo]);
            herdr.set_panes(new_pane(100));
            let state = output_state(&herdr);
            let store = SqliteTaskStore::new(state.db.clone());
            let mut by = principal();
            by.origin = TaskOrigin::Peer;
            let handle = launch(
                &state,
                &store,
                by,
                request("sleep 60", Duration::ZERO),
                TaskId(ID.into()),
            )
            .await
            .unwrap();
            follow_peer_command(&state, &handle.task);
            assert!(!state.tasks.claim_follow(&handle.task.id));
            match outcome {
                "cancelled" => {
                    state
                        .tasks
                        .cancel(&state, &handle.task.created_by, &handle.task.id)
                        .await
                        .unwrap();
                }
                "deleted" => {
                    state
                        .db
                        .call(|c| {
                            c.execute("DELETE FROM tasks WHERE id = ?1", [ID])?;
                            Ok(())
                        })
                        .await
                        .unwrap();
                }
                _ => {
                    herdr.set_panes(json!([]));
                    crate::tasks::driver::reconcile(&state).await;
                    assert_eq!(
                        store.get(&handle.task.id).await.unwrap().unwrap().state,
                        TaskState::Failed
                    );
                }
            }
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    if state.tasks.claim_follow(&handle.task.id) {
                        state.tasks.release_follow(&handle.task.id);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                herdr
                    .enters()
                    .iter()
                    .filter(|call| call["params"]["keys"] == json!(["Enter"]))
                    .count(),
                1
            );
            assert!(
                methods(&herdr, "tab.close").is_empty(),
                "ending observation does not discard the tab: {outcome}"
            );
        }
    }

    #[tokio::test]
    async fn pane_authority_is_targeted_and_refuses_unknown_changed_or_missing_proof() {
        let herdr = FakeHerdr::start(vec![]);
        herdr.set_panes(new_pane(100));
        let backend = terminal_backend(&herdr.session());
        let pane = PaneId::new("w1:p9");
        assert!(may_touch(backend.as_ref(), &pane, Some(100)).await);
        assert!(!may_touch(backend.as_ref(), &pane, Some(200)).await);
        herdr.set_process_shells([None]);
        assert!(!may_touch(backend.as_ref(), &pane, Some(100)).await);
        herdr.set_panes(json!([]));
        assert!(!may_touch(backend.as_ref(), &pane, None).await);
        herdr.set_pane(json!({"pane_id": "w1:other", "workspace_id": "w1", "tab_id": "w1:t9"}));
        assert!(
            !may_touch(backend.as_ref(), &pane, None).await,
            "another returned id grants no authority"
        );
        assert!(methods(&herdr, "pane.list").is_empty());
        assert!(methods(&herdr, "pane.read").is_empty());
        assert!(methods(&herdr, "pane.send_keys").is_empty());
    }

    #[tokio::test]
    async fn a_stale_command_poll_returns_the_observers_persisted_result() {
        let screens = screens("echo hi", "hi\n", 0);
        let herdr = FakeHerdr::start(screens.iter().map(String::as_str).collect());
        herdr.set_panes(new_pane(100));
        let state = output_state(&herdr);
        let store = SqliteTaskStore::new(state.db.clone());
        let mut by = principal();
        by.origin = TaskOrigin::Peer;
        let handle = launch(
            &state,
            &store,
            by,
            request("echo hi", Duration::ZERO),
            TaskId(ID.into()),
        )
        .await
        .unwrap();
        assert_eq!(handle.task.state, TaskState::Working);
        // A driver's observer can settle the command before a concurrent
        // create/wait poll reaches the backend with its Working snapshot.
        crate::tasks::driver::reconcile(&state).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if store.get(&handle.task.id).await.unwrap().unwrap().state == TaskState::Done
                    && !methods(&herdr, "tab.close").is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // Reflect the successful observer's tab.close in the fake backend.
        herdr.set_panes(json!([]));
        let reads = methods(&herdr, "pane.read").len();
        let result = poll(&state, &store, &handle.task, Instant::now())
            .await
            .unwrap();
        assert_eq!(result.task.state, TaskState::Done);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout_tail, "hi\n");
        assert_eq!(methods(&herdr, "pane.read").len(), reads);
        assert_eq!(methods(&herdr, "tab.close").len(), 1);
        assert_eq!(herdr.enters().len(), 1, "the command is never sent twice");
    }

    #[tokio::test]
    async fn past_the_deadline_without_a_marker_the_task_is_still_working() {
        let echo = format!("$ {}\n", command_line("sleep 60", ID));
        let (herdr, store, handle) = run(
            vec!["$ ".into(), echo],
            "sleep 60",
            Duration::from_millis(1200),
        )
        .await;
        assert_eq!(handle.exit_code, None);
        assert_eq!(handle.task.state, TaskState::Working);
        let task = store.get(&TaskId(ID.into())).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Working);
        assert!(methods(&herdr, "tab.close").is_empty());
        // This backend could not tell the shell pid: bound by id only, as
        // stored rows from before the pid existed are.
        assert!(matches!(
            task.binding,
            TaskBinding::Pane {
                shell_pid: None,
                agent_id: None,
                ..
            }
        ));

        interrupt(&output_state(&herdr), &task).await;
        let keys = methods(&herdr, "pane.send_keys");
        assert_eq!(keys.last().unwrap()["params"]["keys"], json!(["ctrl+c"]));
    }

    #[tokio::test]
    async fn a_marker_printed_before_the_typed_line_does_not_finish_the_task() {
        let echo = format!("$ {}", command_line("sleep 60", ID));
        let forged = format!("\u{1f}muqun-exit:{ID}:0\u{1f}\n{echo}\n");
        let (_herdr, _store, handle) =
            run(vec![forged], "sleep 60", Duration::from_millis(600)).await;
        assert_eq!(handle.exit_code, None);
        assert_eq!(handle.task.state, TaskState::Working);
    }

    /// A long output scrolls the typed line out of the read window; the run
    /// still finishes on its marker.
    #[tokio::test]
    async fn a_long_output_that_scrolled_the_typed_line_away_still_finishes() {
        let long = (0..500).map(|i| format!("line {i}\n")).collect::<String>();
        let window = long.lines().skip(120).collect::<Vec<_>>().join("\n");
        let screen = format!("{window}\n\u{1f}muqun-exit:{ID}:2\u{1f}\n$ ");
        let (herdr, store, handle) =
            run(vec![screen], "seq 500; exit 2", Duration::from_secs(5)).await;
        assert_eq!(handle.exit_code, Some(2));
        assert!(handle.stdout_tail.ends_with("line 498\nline 499\n"));
        assert!(handle.stdout_tail.len() <= TAIL_BYTES);
        assert!(!handle.stdout_tail.contains("muqun-exit"));
        let task = store.get(&TaskId(ID.into())).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(task.exit_code, Some(2));
        assert!(methods(&herdr, "tab.close").is_empty());
    }

    fn new_pane(shell_pid: u32) -> Value {
        json!([{ "pane_id": "w1:p9", "workspace_id": "w1", "tab_id": "w1:t9", "shell_pid": shell_pid }])
    }

    /// tmux hands `%N` out again after a server restart: a pane with the
    /// task's id but another shell is not the task's pane.
    #[tokio::test]
    async fn a_pane_now_running_another_shell_is_gone() {
        let echo = format!("$ {}\n", command_line("sleep 60", ID));
        let herdr = FakeHerdr::start(vec!["$ ", &echo]);
        herdr.set_panes(new_pane(100));
        let state = output_state(&herdr);
        let store = SqliteTaskStore::new(state.db.clone());
        let handle = launch(
            &state,
            &store,
            principal(),
            request("sleep 60", Duration::from_millis(600)),
            TaskId(ID.into()),
        )
        .await
        .unwrap();
        assert_eq!(handle.task.state, TaskState::Working);
        assert!(matches!(
            handle.task.binding,
            TaskBinding::Pane {
                shell_pid: Some(100),
                agent_id: None,
                ..
            }
        ));

        herdr.set_panes(new_pane(200));
        let task = store.get(&TaskId(ID.into())).await.unwrap().unwrap();
        let Err(error) = poll(&state, &store, &task, Instant::now()).await else {
            panic!("a reused pane must not be read");
        };
        assert_eq!(error.to_string(), PANE_UNVERIFIED);
        let reads = methods(&herdr, "pane.read").len();
        interrupt(&state, &task).await;
        assert!(methods(&herdr, "pane.send_keys")
            .iter()
            .all(|call| call["params"]["keys"] != json!(["ctrl+c"])));
        assert_eq!(methods(&herdr, "pane.read").len(), reads, "nothing read");
        let task = store.get(&TaskId(ID.into())).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Working);
    }

    /// A command whose pane's shell is back at its prompt has ended: its
    /// marker settles it, and without one it fails with its exit unknown
    /// (a pane restored after a restart shows no output). While the shell
    /// is not in front, or that cannot be told, it is left alone.
    #[tokio::test]
    async fn a_command_whose_shell_is_back_in_front_has_ended() {
        use TaskState::{Done, Failed, Queued, Working};
        let typed = format!("$ {}\n", command_line("sleep 60", ID));
        let exited = format!("{typed}\u{1f}muqun-exit:{ID}:0\u{1f}\n$ ");
        for (screen, from, front, to, summary) in [
            (&*typed, Working, None, Working, None),
            (&*typed, Working, Some(false), Working, None),
            (&*typed, Working, Some(true), Failed, Some(ENDED_UNREPORTED)),
            (&*exited, Working, Some(true), Done, Some("exit 0\n")),
            ("$ ", Queued, Some(true), Failed, Some(NEVER_DISPATCHED)),
        ] {
            let herdr = FakeHerdr::start(vec![screen]);
            let state = output_state(&herdr);
            let now = now_ms();
            let task = Task {
                id: TaskId(ID.into()),
                kind: TaskKind::Command,
                goal: "sleep 60".into(),
                cwd: None,
                binding: TaskBinding::Pane {
                    session_id: state.config.sessions[0].id.clone(),
                    pane_id: "w1:p9".into(),
                    tab_id: None,
                    shell_pid: None,
                    agent_id: None,
                    agent_job: None,
                    model: None,
                    variant: None,
                    agent_session_id: None,
                },
                state: from,
                summary: None,
                exit_code: None,
                created_by: principal().by,
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: None,
                origin: TaskOrigin::Peer,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            };
            state.tasks.insert_for_test(&task).await;
            let moved = settle_unreported(&state, &task, front).await;
            let now = state.tasks.get_for_test(&task.id).await;
            assert_eq!((moved, now.state), (to != from, to), "{front:?} {screen:?}");
            assert_eq!(now.summary.as_deref(), summary);
        }
        // `ps -o pgid=,tpgid=` of the shell.
        for (row, front) in [
            (" 300   300\n", Some(true)),
            (" 300   412\n", Some(false)),
            (" 300    -1\n", None),
            (" 300     0\n", None),
            ("", None),
        ] {
            assert_eq!(in_front(row), front, "{row:?}");
        }
    }

    #[test]
    fn the_tail_keeps_the_last_bytes_on_a_char_boundary() {
        assert_eq!(tail("abc"), "abc");
        let long = format!("é{}", "a".repeat(TAIL_BYTES - 1));
        let cut = tail(&long);
        assert!(cut.len() <= TAIL_BYTES && cut.chars().all(|c| c == 'a'));
    }
}
