# Contributing to `rsql`

Thank you for your interest in contributing to `rsql`!

## Development Setup

1. Install the Rust toolchain specified in [`rust-toolchain.toml`](rust-toolchain.toml) (Rust `1.100.1` or newer via `rustup`).
2. Clone the repository and run the checks:

```shell
cargo fmt --all --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features --examples --tests
cargo test --workspace --features all
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items --all-features
```

## Documentation

- **User Guide (mdBook)**: Sources live in [`rsql_cli/docs/`](rsql_cli/docs/src/SUMMARY.md). Run `mdbook build rsql_cli/docs` or `oranda build` to preview locally.
- **Crate & Driver READMEs**: Every crate includes its `README.md` as crate-level rustdoc (`#![cfg_attr(doc, doc = include_str!("../README.md"))]`), so documentation changes are checked by both `cargo clippy` and `cargo doc`.

## Contributing Translations

Most initial translations were machine-generated, and human corrections or new locales are welcome.
Translation files use `rust-i18n` YAML format across four crates:

- [`rsql_cli/locales/`](rsql_cli/locales/) — CLI welcome banner and updater prompts
- [`rsql_repl/locales/`](rsql_repl/locales/) — REPL commands, help text, and shell messages
- [`rsql_formatters/locales/`](rsql_formatters/locales/) — Result formatter footers and labels
- [`rsql_driver/locales/`](rsql_driver/locales/) — Locale-specific formatting helpers

When adding a new locale, also add it to [`rsql_cli/docs/src/appendix/supported-locales.md`](rsql_cli/docs/src/appendix/supported-locales.md).

## Pull Requests

- Ensure `cargo fmt`, `cargo clippy`, `cargo doc`, and tests pass.
- Follow conventional commit prefixes where practical (`feat:`, `fix:`, `docs:`, `chore:`).

## Licensing

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
the work by you, as defined in the Apache-2.0 license, shall be dual licensed under Apache-2.0 and
MIT, without any additional terms or conditions.
