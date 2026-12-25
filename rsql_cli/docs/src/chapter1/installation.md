# Installation

To install `rsql`, choose one of the installation methods below, or visit the
[rsql releases](https://github.com/theseus-rs/rsql/releases/latest) page to download prebuilt
archives and installers directly.

## Linux / macOS

### Shell Installer

Install the latest release with the official shell installer script (installs into `$CARGO_HOME/bin`,
defaulting to `~/.cargo/bin`):

```shell
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/theseus-rs/rsql/releases/latest/download/rsql_cli-installer.sh | sh
```

### Homebrew (macOS / Linux)

Install from the official `theseus-rs` Homebrew tap:

```shell
brew install theseus-rs/tap/rsql
```

Or install from Homebrew core:

```shell
brew install rsql
```

## Windows

### PowerShell Installer

```powershell
irm https://github.com/theseus-rs/rsql/releases/latest/download/rsql_cli-installer.ps1 | iex
```

### Windows MSI Installer

Download the `.msi` installer package attached to the
[latest GitHub release](https://github.com/theseus-rs/rsql/releases/latest) and run it to install
`rsql` with automatic `PATH` configuration and standard Windows uninstallation support.

## Cargo and `cargo-binstall`

### Prebuilt Binaries with `cargo-binstall`

If you have [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall) installed, you can
download a prebuilt binary without compiling from source:

```shell
cargo binstall rsql_cli
```

### Build from Source with Cargo

Build and install from crates.io (requires Rust **1.100.1** or newer, the workspace MSRV):

```shell
cargo install rsql_cli
```

By default, `rsql_cli` enables the `repl` and `tls-native-tls` features. To select an alternative
TLS backend (`tls-native-tls`, `tls-rustls`, `tls-rustls-aws-lc-rs`, or `tls-rustls-ring`), disable
default features and pass `repl` alongside your preferred TLS feature:

```shell
cargo install rsql_cli --no-default-features --features repl,tls-rustls-aws-lc-rs
```

## Automatic Updates

When `rsql` is installed using one of the official installers (shell, PowerShell, or MSI),
interactive sessions automatically check for newer releases once per week using `axoupdater` and
prompt you to upgrade. The timestamp of the last check is stored in `~/.rsql/last_update_check`.

To disable the update check, pass `--disable-update-check` on the command line or set the
`DISABLE_UPDATE_CHECK` environment variable:

```shell
rsql --disable-update-check
# or
export DISABLE_UPDATE_CHECK=true
```

## Troubleshooting Installation

- **Permission denied / Do not run the shell installer with `sudo`:** The official shell installer
  places the binary in `CARGO_HOME` (defaulting to `~/.cargo/bin`). Running the installer with
  `sudo` installs `rsql` into `root`'s home directory instead of your user's `~/.cargo/bin` and can
  leave root-owned files behind. Instead, ensure your user owns `~/.cargo/bin` (or set `CARGO_HOME`
  to a writable directory) and run the installer without `sudo`.
- **Command not found:** Ensure the installation directory (typically `~/.cargo/bin` on Linux/macOS,
  or the Homebrew bin directory) is in your `PATH`. Restart your terminal or source your shell
  profile after installation.
- **Antivirus/Defender blocks installer:** Temporarily allow or whitelist the installer if you trust
  the official release source.
- **Unsupported platform:** Check the
  [latest release page](https://github.com/theseus-rs/rsql/releases/latest) for available platform
  targets, or build from source with `cargo install rsql_cli`.
- **Network issues:** If the installer fails to download, verify your internet connection and
  proxy/firewall settings.

For more help, see the [FAQ](../appendix/index.md#faq--tips--tricks) or open an issue on the
[GitHub repository](https://github.com/theseus-rs/rsql/issues).
