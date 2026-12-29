# RTMP Relay

A Rust RTMP-to-browser relay for Windows. Start with [HANDOFF.md](HANDOFF.md); setup is in [README.md](README.md),
technical detail in [ADVANCED.md](ADVANCED.md).

- **A new `version` in `Cargo.toml` merged into `main` publishes a release** and moves the download link. Merge only
  when the user says so, and only after the Windows build passes.
- Run `cargo test` before committing. If `rustc` crashes, check SentinelOne first.
- Don't run `cargo fmt`: the code isn't formatted that way, so it would rewrite large parts of it.
- Keep LTO off; it crashed the compiler on Windows.
- Never commit `config.toml`, `tls/` or logs: they hold keys.
- Old `config.toml` files must keep loading.
- Keep the release `rtmp-relay-v0.0.19`: the upgrade test downloads it.
- To release, use `/release`.
