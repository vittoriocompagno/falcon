# Falcon

Lightweight agent control plane in Rust: token-first, single binary.

Falcon runs AI agents on your own machine with your own subscriptions (Codex, Claude Code, Antigravity CLIs, or its own loop). It keeps tokens per turn and machine weight as its guiding metrics: every turn is measured at full price in a token ledger, and idle memory stays small.

Status: early development. Linux and macOS only.

See the [first-run guide](docs/first-run.md) for `falcon init` and `falcon doctor`.

## License

Apache-2.0, see [LICENSE](LICENSE).
