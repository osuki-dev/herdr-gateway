# Contributing

Read `CONTEXT.md` for the architecture and existing development conventions.
Work on a branch. Complete local development and validation before opening a
pull request. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets
-- -D warnings`, and `cargo test --locked`; report the actual results.
Do not open a ready PR with failed or missing checks.

Agent startup, prompt-delivery and terminal changes also require a real paired App
check, not just mocked protocol replies. For agent sessions (ACP and the native
adapters), use a throwaway session in a scratch directory: verify the agent is ready
before the first prompt is submitted, an actual response, and delivery of a follow-up.
For terminals, use kept terminals on a gateway running from an isolated config and state
directory, so its herdr-core server and socket are its own: verify a terminal opens and
answers input, survives a reconnect (and a gateway restart where the change touches
it), and that typing never moves focus or resizes another viewer's terminal. On the
development Mac, run `proxy_on` in a new terminal before starting AI agents. Ask before
answering trust/approval prompts; never experiment on the user's main gateway, its
herdr-core server or its sessions, and never automatically retry an ambiguous prompt
submission.

## Releases

- Preview publication also requires an explicit user release request. The manually
  dispatched `preview.yml` workflow stamps the next patch version as
  `X.Y.Z-preview.<run number>` in CI, checks and builds the complete matrix, then
  publishes a GitHub prerelease with `make_latest=false`. Its tag preserves the
  reviewed source commit; notes record the exact stamped version and source SHA.
  Keep human-written `release-notes/unreleased.md` current before dispatch. Never
  move an existing preview tag or silently downgrade an installed preview.

- Publish releases from reviewed, tested commits using `vX.Y.Z` tags. Creating
  or pushing a tag requires a user request to release; a feature request does
  not authorize publishing a version.
- Every GitHub Release must have human-written release notes covering changes,
  fixes, the bundled herdr-core version, App compatibility, and any required restart
  or migration steps. Commit `release-notes/vX.Y.Z.md` before tagging. Binary
  attachments and generated commit lists do not replace release notes.
- `.github/workflows/release.yml` creates the release once and attaches the
  platform binaries to that same release. Verify that its notes and every
  expected binary are present after publishing.
- Add new App-facing features behind explicit capability declarations. Older
  Apps must continue to use existing endpoints, and newer Apps must be able to
  explain when a Gateway upgrade is required for an optional feature.
