---
name: release
description: Release a new rtmp-relay version (version bump, changelog, tests, pull request, build, checksum)
disable-model-invocation: true
---

1. Work on a branch, never on `main`. If there is nothing to release, say so and stop.
2. Raise `version` in `Cargo.toml` (next patch unless told otherwise), then run `cargo check` so `Cargo.lock` follows.
3. Add a `## <version> — <date>` section at the top of `CHANGELOG.md`, in the style of the ones below it.
4. Run `cargo test --locked`. Stop if anything fails.
5. Commit, push and open the pull request (`gh pr create`; without `gh`, use the built-in browser). Say what was not
   tested.
6. Wait for the Windows build (`gh pr checks --watch`, in the background). **Do not merge**: ask the user.
7. After the merge, wait for the build on `main`, then check that the release `rtmp-relay-latest` names the new version.
8. Give the user the link to `rtmp-relay-setup.exe` and a PowerShell `Get-FileHash` check against the SHA-256 that
   GitHub shows for that file. Installing disconnects OBS and viewers for a few seconds.
9. Offer to update `main`, delete the merged branch and record the version in `HANDOFF.md`.
