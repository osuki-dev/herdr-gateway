# Third-party software shipped inside muqun-gateway

## herdr-core

- **What:** the herdr-core (`hc`) terminal server executable, embedded in
  the gateway binary on Linux and macOS (x86_64 and aarch64) and written out
  to `<state>/herdr-core/<version>/herdr-core` at runtime.
- **Version:** 0.1.22, protocol generation 1 (pinned in `herdr-core.pin`).
- **Source:** the release archives at
  `https://releases.herdr.dev/core/0.1.22/herdr-core-<target>.tar.gz`
  (listed in `https://releases.herdr.dev/core/latest.json`), embedded
  unmodified after their pinned SHA-256 is verified.
- **Licence:** Apache-2.0, as stated by the `LICENSE` file in each release
  archive, by the `info.license` field of `hc schema`, and by the first line
  of `hc --licenses` ("hc (herdr-core) is Apache-2.0"). The archive's
  `THIRD-PARTY-NOTICES` lists the components herdr-core itself includes
  (among them Ghostty's libghostty-vt, MIT); the same notices are printed by
  the embedded executable: `<state>/herdr-core/0.1.22/herdr-core --licenses`.
