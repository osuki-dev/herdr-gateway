# Muqun Desktop

A native desktop client for the coding agents on this computer, written in Rust on
[Rune](https://github.com/ryuhzk/rune). Rune draws the native UI. On Linux, browser
tabs and plugins with web content can embed a Wry surface in the same window. Every
agent's sessions in one window: Codex, OpenCode, Claude Code, Cursor, Qoder, Pi, FX, Antigravity,
DeepSeek and T3.

The desktop runs no agents or terminals itself: it attaches to the Muqun Gateway service on this
computer (the token in its `local-client.json`), or to a paired computer's, so the phone and the
desktop see the same sessions. Without a Gateway it says that one is required and waits for one.

On first launch with a missing local Gateway, packaged Desktop shows a setup
screen. Choose the install action to download and verify the Gateway from
Desktop's release channel. The Gateway carries its own terminal server
(herdr-core). The workspace opens after setup succeeds. If setup fails, retry or
exit and return to setup on the next launch. Existing Gateway installations and
remote-computer selections are preserved.

For released packages, startup behavior and the local Gateway setup flow, see the [Desktop deployment guide](../docs/desktop-deployment.md).

## Install a published Desktop package

Use the official `install-desktop.sh` for Linux x86_64 or macOS arm64. Stable is the default. Use `--channel preview` for a published Desktop preview. The installer installs only the Desktop package. Open Desktop to complete Gateway setup. [Installation options](../docs/desktop-deployment.md)

## Local development install (Linux)

```sh
desktop/scripts/install-local.sh          # builds --release, installs for this user (no sudo)
desktop/scripts/uninstall-local.sh        # removes it again; settings and state stay
```

`install-local.sh` puts the binary at `~/.local/bin/muqun-desktop`, the launcher entry at
`~/.local/share/applications/muqun-desktop.desktop` and the icons under
`~/.local/share/icons/hicolor/<size>/apps/muqun-desktop.png`. It is idempotent: run it again to
update (a running Muqun keeps its old binary until it is reopened). `--no-build` installs
`target/release` as it is; `PREFIX=/some/dir` installs somewhere else (`$PREFIX/bin`,
`$PREFIX/share`). It also removes the `muqun.desktop` entry an older version of the script wrote.

The installer includes Pull Requests & Issues under
`$PREFIX/share/muqun-desktop/bundled-plugins/`. User extensions in the config/data
`plugins/` directories take precedence and are preserved by upgrade and uninstall.
The review plugin requires Bun and GitHub CLI with an existing login; Neovim is
only required when selected as the external editor. No dependency is installed
or account signed in automatically.

To assemble a Linux candidate without publishing it:

```sh
bash desktop/scripts/package-linux.sh
# After downloading and extracting a candidate archive:
bash muqun-desktop-linux-x86_64/desktop/scripts/install-local.sh --no-build
```

The archive includes the binary, launcher, icons, bundled plugin, install/remove
scripts, source identity and a separate SHA-256 checksum. A dirty source tree is
explicitly marked as a local candidate. Compatibility follows the build host's
system libraries; a successful local Arch build does not establish support for
older distributions. CI candidates still require platform acceptance before
publication. Windows packaging remains outside this preview scope.

The launcher entry and icons come from `desktop/packaging/linux/`. The icons are generated from
`assets/icons/app-icon.png` by `scripts/gen-linux-icons.sh` (ImageMagick) and committed, so
installing needs no tools beyond `cargo`. The app id — Wayland `app_id`, X11 class, desktop file
and icon name — is `muqun-desktop` everywhere (`src/branding.rs`).

On macOS, `bash desktop/scripts/package-macos.sh` creates an app bundle and ZIP.
Set `MACOS_SIGN_IDENTITY` to use an existing Developer ID identity; otherwise the
candidate is ad-hoc signed for local testing. Public distribution additionally
requires notarization and stapling.

Manually run **Desktop CI** with `notarize=true` to validate signing and
notarization of its macOS artifact without publishing a release.

Run the **preview** workflow with product **desktop** to build, check, sign and notarize a candidate.
Its `publish_desktop` input defaults to false, so validation does not create a tag or
release. Only an explicitly requested publication should set `publish_desktop=true`;
it creates a separate Desktop prerelease and leaves Gateway's stable release alone.

Linux needs a GPU stack wgpu can use (Vulkan, or GL through Mesa) and a session D-Bus for
notifications, file dialogs and "Reveal in folder". For the fonts the UI looks for — Noto Sans CJK
and JetBrains Mono Nerd Font (`src/platform/fonts.rs`) — missing ones fall back to the system's.

## Release build

Linux and macOS builds include a sibling executable, `muqun-wry-embedded`, for embedded browser
and plugin tabs. It uses the system WebKitGTK 4.1 library. Building the helper requires
the GTK 3 and WebKitGTK 4.1 development packages. For a local debug build, run
`cargo build --locked --manifest-path desktop/webview-helper/Cargo.toml` alongside the
Desktop build. Both executables must be in the same directory.

Desktop candidate CI uses Rust 1.99.1, matching the validated Linux and macOS
builds. Rust 1.100 currently fails to compile the locked async-stream activity
stream; upgrading the compiler requires resolving that compatibility issue.

Use `bash desktop/scripts/build-release.sh` for the same optimized build used by
packaging and CI. It checks Zig 0.15.2 (including an existing mise install), selects
the macOS SDK and preserves the portable CPU baseline. It does not install tools,
change global toolchain settings, sign, publish or restart the app.

The release profile uses optimization level 3, Thin LTO, one codegen unit and
stripped symbols. Panic unwinding stays enabled because startup cleanup and
extension/database isolation use `catch_unwind`. Do not use `target-cpu=native`
for distributable builds, or pack the executable with UPX. Linux archives use
maximum gzip compression; this reduces download size, not runtime memory.

On the pre-change 74,093,656-byte Linux binary, gzip level 6 produced 33,891,016
bytes and level 9 produced 33,747,542 bytes (about 140 KiB saved). This is a
compression measurement only, not a claimed rendering/startup speed improvement.
More aggressive LTO or size-oriented optimization needs repeatable startup,
scrolling and terminal-throughput measurements before replacing these defaults.

## Run

```sh
muqun-desktop                 # or Muqun from the app launcher
muqun-desktop path/to/file    # open a file in the viewer
cargo run -p muqun-desktop --release
RUST_LOG=muqun_desktop=debug cargo run -p muqun-desktop --release
```

**One instance.** A second launch hands its request to the running window — focus it (with the
launcher's activation token, which a Wayland compositor needs before it lets a window take focus)
and open the file it was given — and exits before it starts any agent. Instances are keyed by
window title, so `MUQUN_WINDOW_TITLE` builds from different worktrees still run side by side, and
Rune's tooling flags (`--scene`, `--snap`, …) always run on their own. Unix only; on Windows every
launch is its own (`src/platform/instance.rs`).

`SIGTERM` / `SIGINT` close the window cleanly and exit 0 after saving the config.

## What it does

* **Home** — start a session: agent, folder (recent projects, folders under what you type,
  Browse…, a typed path as typed), model, mode, worktree, then the first prompt. Recent and
  pinned sessions.
* **Sidebar** — every session, searchable, grouped by time, agent or folder, with agent filter
  chips; pin, rename, fork, delete, move to background; projects can be pinned, hidden and named.
  Search (Ctrl/Cmd+F) filters titles at once and, on a gateway with `session_search_v1`, lists
  hits inside messages below them (Ctrl/Cmd+Shift+F: messages only); ↑/↓ and Enter open one at
  its row, lit for a moment. A warning row at the foot shows only while the gateway link is down.
* **Session** — a streaming timeline (Markdown with highlighted code, tool calls, inline diffs,
  todos, images), approvals and questions answered in place, Stop. The composer sends with Enter
  (Shift+Enter for a newline), takes attachments (pick, paste an image, drop files; images and
  videos are shrunk to what the agent accepts), `@` files and computers, `/` commands and skills,
  and switches model, effort, mode and branch. Queued prompts wait above it.
* **Command palette** — Ctrl/Cmd+K: a frosted launcher that fuzzy-matches every session (title,
  agent, folder; most recent first) and action — new session by agent and folder, split,
  inspector, every page and Settings tab, theme packs, light/dark, dictation — with ↑/↓, Enter,
  matched letters lit and your recent commands first.
* **Status icon** — Linux (StatusNotifierItem) and Windows: the tooltip and menu list the sessions
  that need you; Open Muqun, a session, or Quit. Settings → General → Keep running in the tray
  makes closing the window leave Muqun running there (off by default).
* **Dictation** — the mic button (or Ctrl/Cmd+Shift+Space) records; a waveform scrolls while
  you speak and, in realtime mode, the words fade in as the service hears them. Done
  transcribes into the draft — never sent on its own; Escape cancels. Settings → Voice: after
  recording (an OpenAI-compatible `/v1/audio/transcriptions`) or realtime (an
  OpenAI-Realtime-compatible WebSocket, PCM16 mono 24 kHz), URL, model, language, and an API
  key kept in the system keyring (Secret Service on Linux, Keychain on macOS; a 0600 file when there is none).
  Building on Linux needs the ALSA headers (`libasound2-dev`) for the microphone.
* **Inspector** — the open session's queue, git and worktrees, subagents, saved permissions and
  background shells. The working-tree diff, with staged revert.
* **Terminals** — the Herdr (and tmux) workspaces of the gateway this desktop is attached to:
  every tab and pane with its agent and status, a live view of a pane's screen (colours follow
  the theme), a key row (Esc, Tab, arrows, Ctrl+C, Backspace, Enter) and a field that types into
  the pane, as the App's terminal workspace does. It never focuses, closes or rearranges a pane.
  Needs the gateway service.
* **Inbox** — every waiting approval and question across sessions. **Tasks** — delegated tasks,
  new ones, cancel and complete.
* **File viewer** — highlighted text and code with line numbers, rendered Markdown (source a
  click away), images fit to the window or zoomed; video, audio, PDF and anything else show their
  metadata and **Open with system app**. **Save as…** and **Reveal in folder** for every file.
* **Notifications** — an approval, a question or a finished turn in a session you are not looking
  at raises a system notification titled with the session; clicking it brings the window up on
  that session. Rules and words are the gateway's native agent pushes (one per request; a turn
  counts as finished after 30 s idle, at most once per 2 min; never for a subagent's turn).
  Settings → General → Notifications turns them off. Linux (freedesktop notifications) only for
  now; macOS and Windows build with a no-op.
* **Settings** — Agents (enable, every config field, T3 pairing, sign-in hints), Appearance
  (light / dark / system, density, reduce motion, reduce transparency), General (language
  English / 简体中文, default folder, editor for "Open in", notifications), Themes (installed,
  gallery, import a `.muqun-theme` file or link; applied live), About.
* **Themes** — the App's theme packs: colours, materials and artwork follow the active pack in
  light and dark. Six are built in (`assets/themes/README.md`).

Keys: one table, `src/ui/keymap.rs`, drives dispatch, the shortcuts sheet (Ctrl/Cmd+/, or `?`
when not typing), the palette's hints, button tooltips and Settings → Shortcuts. Ctrl/Cmd+K
opens the command palette, Ctrl/Cmd+P jumps to a session, Ctrl/Cmd+B toggles the sidebar.
Escape closes the innermost popup, then leaves a page for the last session. In the terminal
every key is the shell's; the app's Ctrl chords reach the window with Shift added.

### Opening a file from code

`UiState::open_file(target)` (`src/ui/viewer.rs`) is the one entry point. `target` is a
`PathBuf` (`~` is expanded) or a `model::viewer::FileRef::Asset { asset, directory }` for a file
the gateway presented (`files.present`, a timeline image or file link) with the session's folder.
It resolves the file on this computer, reads text off the UI thread, and says so plainly when the
file is on another computer.

## Files

| What | Linux | macOS | Windows |
|---|---|---|---|
| Config (`config.json`) | `~/.config/muqun-desktop/` | `~/Library/Application Support/muqun-desktop/` | `%APPDATA%\muqun-desktop\` |
| State (store, uploads) | `~/.local/share/muqun-desktop/` | same as config | `%LOCALAPPDATA%\muqun-desktop\` |

These are deliberately **not** the gateway's directories: a gateway service owns its state
directory through a lock, and a second owner would push it off the phones it serves. Settings →
About shows both paths.

`config.json` is written atomically (temporary file, flush, rename), 500 ms after the last change
and once more at exit. Agent blocks use the gateway's own `*Config` types and key names. Besides
agents it remembers the window size, pane widths, sidebar grouping and filters, project choices,
pinned sessions, unsent drafts, the last folder / model / mode per agent, language, appearance,
theme and the notification switch.

## OpenCode ownership rule

There is one OpenCode service per user. When a Muqun gateway service is running on this computer
(its `gateway.lock` is held) the desktop only **adopts** a running OpenCode and never starts one;
with no gateway it follows `opencode.autostart`. DeepSeek is only ever adopted. Codex joins the
shared daemon; the ACP agents (Pi, FX, Qoder, Claude, Antigravity, Cursor) use private child
processes; T3 needs pairing in the desktop (Settings → Agents → T3).

## Daily development

The desktop is the `desktop/` member of the gateway workspace.

The terminal panel's emulator (`libghostty-vt`) is Zig built from source: its build script clones
Ghostty and needs **Zig 0.15.2** on `PATH` (with mise: `mise exec zig@0.15.2 -- cargo build …`;
the first build also needs network for the clone).

```sh
cargo build -p muqun-desktop             # type-check fast
cargo run --release -p muqun-desktop     # judge speed on release; debug is slow with 300+ sessions
cargo test -p muqun-desktop

# before every commit (Desktop CI runs the same):
cargo fmt --all -- --check
cargo clippy -p muqun-desktop --all-targets -- -D warnings
cargo test -p muqun-desktop --locked
desktop/scripts/lint-theme-tokens.sh     # no colour literals outside theme/{tokens,agents,pack}.rs
grep -rn 'cfg(target_os' desktop/src | grep -v 'desktop/src/platform/'   # must be empty
```

**Look at it without a screen.** Named demo states live in `src/ui/scenes.rs` (the only place
demo data may live); Rune renders one headless:

```sh
./target/debug/muqun-desktop --scene session --snap out.png --size 1440x900 --scale 1 --frames 30
./target/debug/muqun-desktop --list-scenes
```

`--theme light|dark`, `--script` for scripted input and `--tree` (dump the element tree) are
Rune's; see its README. Add a scene for every new state you build.

**Rune** comes from our fork, pinned by git rev in `desktop/Cargo.toml` (`patches/rune/` lists
what the fork adds over upstream). To iterate on Rune itself, override the pin with a local
checkout: see the comment at the end of the root `Cargo.toml`.

Where things go:

| You want to… | Edit |
|---|---|
| change how a page looks | `src/ui/<page>.rs` (`home`, `sessions`, `timeline`, `composer`, `inspector`, `inbox`, `tasks`, `settings`, `viewer`) |
| add a command the UI sends to the core | `model/commands.rs` → handle in `model/projection.rs` |
| react to a new gateway event | `model/projection.rs` (filter) → `ui/mod.rs` `apply_updates` |
| talk to the gateway | `hub/` (via `SessionHub` only: `remote.rs`, this computer's or a paired one) |
| platform-specific behaviour | `src/platform/*.rs` (the only place `cfg(target_os)` is allowed) |
| colours, materials, artwork | theme tokens and pack slots (`src/theme/`); never literals in UI code |
| a new icon | `assets/glyphs/` via `scripts/sync-glyphs.sh` (the App is the source) |
| strings | `ui::copy::tr(language, en, zh)` |
| the launcher entry or icons | `packaging/linux/`, `scripts/gen-linux-icons.sh` |

The UI never runs on the tokio thread: the core pushes `Update`s into the inbox
(`model/inbox.rs`), and the main thread folds a batch per frame. Kill every instance you start.

## Environment

* `MUQUN_WINDOW_TITLE` — the window's title, so builds from several worktrees can run side by
  side (it also keys the single-instance socket).
* `MUQUN_LOCAL_GATEWAY` — the gateway credential file to attach with (default: the gateway
  service's own `local-client.json`).
* `MUQUN_GATEWAY_STATE_DIR` — where to look for a running gateway's lock.
* `MUQUN_THEME_GALLERY` — another theme gallery (an `https://` base ending in `/`), for testing.
* `MUQUN_QA_*` — composer and session-switch QA harnesses, off unless set.

## Known limits

* Window position and maximized state are not restored (Wayland never reports position to
  clients; size is saved).
* System notifications are Linux-only so far (macOS and Windows build with a no-op), and single
  instance is Unix-only (on Windows every launch is its own).
* macOS preview distribution uses a signed and notarized app ZIP. The macOS status icon and Windows installer are still pending.
