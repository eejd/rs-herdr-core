# Local branch: what it carries

`local` = herdrdev/herdr-core `master` at `23bae62` (11 commits past v0.1.23) + the changes below.
Builds use its `v<base>-local<NN>` tags.

| Branch / commit | What | Upstream PR status |
|---|---|---|
| `b82c965`, `2b8a2a9`, `fix/launchd-user-session-type` | Select the macOS launchd domain the core runs in; user-domain jobs are Background sessions, not GUI logins. | not submitted |
| `feat/macports-config-path` | Read `${prefix}/etc/herdr` as a system config fallback on macOS. MacPorts-only. | n/a |
| `topic/spawn-error-folder` | Name the folder in spawn errors and log the request. | not submitted |
| `topic/zig-017` | Build with Zig 0.17, Ghostty at its Zig 0.17 merge, repaint regression tests. Adopted from Juan Ibiapina, `Source: herdrdev/herdr-core@0a4354c8c3c7794923eb1dd0717549f49a8800fb` (with `@163bb237271ed7575f196e1ba2974a0c6f29da70`). Drop when a release contains it. | herdrdev/herdr-core#289 (includes #288), open |
| `feature/missing-shell-folder` | Open a plain shell in the machine's home, with a notice, when the requested folder does not exist; commands and templates still fail. | local feature, not submitted |
