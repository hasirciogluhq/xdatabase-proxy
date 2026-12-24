# Contributing

Thanks for helping. Please read the [Code of Conduct](CODE_OF_CONDUCT.md) first.

## Quick start

```bash
git clone https://github.com/hasirciogluhq/xdatabase-proxy
cd xdatabase-proxy
cargo test
scripts/dev-run.sh        # needs a PostgreSQL on localhost:5432
```

rustup installs the Rust version in `rust-toolchain.toml` by itself. Project layout and rules are in [AGENTS.md](AGENTS.md) and [docs/development.md](docs/development.md).

## Workflow

1. Open an issue for larger changes so we can agree on the approach.
2. Branch from `development` (`feature/...` or `fix/...`).
3. Keep the change small and simple. Prefer the standard library and well-maintained crates over hand-written TLS or Kubernetes code.
4. Add or update tests. Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`, and `cargo kani` when a parser changed.
5. Update `docs/`, and `AGENTS.md` if layout, commands or variables changed.
6. Open a pull request against `development`. CI must pass.

## Commit messages

[Conventional Commits](https://www.conventionalcommits.org): `fix: apply the startup deadline to GSS requests`. Explain why in the body when it is not obvious.

release-please derives the next version and `CHANGELOG.md` from them: `fix:` and `deps:` make a patch release, `feat:` a minor one, and `feat!:` or a `BREAKING CHANGE:` footer a major one. Other types (`docs:`, `ci:`, `test:`, `refactor:`, `chore:`) release nothing. Do not edit `CHANGELOG.md` or the version by hand.

## Reporting bugs and requesting features

Use the issue templates. For security problems do **not** open a public issue, see [SECURITY.md](SECURITY.md).

## License

By contributing you agree that your contributions are licensed under the [Apache License 2.0](LICENSE), as described in section 5 of that license.
