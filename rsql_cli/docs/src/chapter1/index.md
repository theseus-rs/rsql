# Getting Started

Welcome to the `rsql` quick start guide! This section will help you install `rsql`, run your first
query, and learn how to configure and automate the CLI efficiently.

## Quick Start

1. **Install rsql**
   - See [Installation](./installation.md) for shell installers, Homebrew, Windows MSI,
     `cargo-binstall`, and building from source with Cargo.
2. **Run your first query**
   - Launch an instant in-memory SQLite session or connect to a database or data file. See
     [First Query](./first-query.md) for examples.
3. **Configure flags and environment variables**
   - See [CLI Options & Environment Variables](./cli-options.md) for all flags, `.env` loading, and
     `RSQL_*` overrides, or customize persistent defaults in the
     [Configuration File](../appendix/rsql-toml.md).
4. **Choose output formats and themes**
   - Explore all 15 output formats, piping machine-readable results, and built-in color themes in
     [Output Formats & Themes](./formats-and-themes.md).
5. **Master the REPL and scripting**
   - Learn about Emacs/Vi key bindings, smart SQL completions, non-interactive scripts, and exit
     codes in [Interactive REPL & Scripting](./repl-and-scripting.md).
6. **Use rsql with LLM and AI coding agents**
   - Learn about automatic agent detection, read-only guardrails, OS-keystore named profiles,
     `columnar` JSON output, and one-shot schema discovery in
     [Using rsql with LLM Agents](./llm-agents.md).
7. **Set your locale**
   - Use the `.locale` command to switch between 114 supported languages. See
     [Supported Locales](../appendix/supported-locales.md).

## Best Practices

- **Leverage command history and smart completions** to speed up interactive work.
- **Disable footers when piping machine-readable formats** (`--footer false` or `.footer off`) so
  tools like `jq` or CSV parsers receive clean output.
- **Enable `.bail on` in scripts and CI** so execution stops immediately on the first error.
- **Use named profiles and `--read-only` for LLM agents** so credentials stay in the OS keystore
  and queries stay safely bounded (see [Using rsql with LLM Agents](./llm-agents.md)).
- **Check the [FAQ & Tips](../appendix/index.md#faq--tips--tricks)** for troubleshooting and
  advanced usage.

Ready to get started? Continue to [Installation](./installation.md) or jump to
[First Query](./first-query.md).
