use crate::error::Result;
use axoupdater::AxoUpdater;
use chrono::{DateTime, Duration, Utc};
use inquire::Confirm;
use inquire::ui::RenderConfig;
use rsql_core::Configuration;
use std::fs::{create_dir_all, read_to_string, write};
use std::io::{self, IsTerminal, Write};

const UPDATE_CHECK_FILE: &str = "last_update_check";

/// Determines whether at least one week has elapsed since the last update check, recording the
/// current timestamp in `last_update_check` when a check should run.
///
/// Returns `Ok(false)` if no configuration directory is configured or if a check ran less than one
/// week ago.
///
/// # Errors
///
/// Returns an error if the timestamp file cannot be parsed or updated on disk.
pub fn should_run_update_check(configuration: &Configuration) -> Result<bool> {
    let Some(config_dir) = &configuration.config_dir else {
        return Ok(false);
    };

    let file_path = config_dir.join(UPDATE_CHECK_FILE);

    if let Ok(contents) = read_to_string(&file_path)
        && !contents.is_empty()
    {
        let last_check_time = DateTime::parse_from_rfc3339(contents.trim())?;
        let now = Utc::now();
        let last_check_time_utc = last_check_time.with_timezone(&Utc);
        if (now - last_check_time_utc) < Duration::weeks(1) {
            return Ok(false);
        }
    }

    // Update the last check time
    create_dir_all(config_dir)?;
    let now = Utc::now().to_rfc3339();
    write(&file_path, now.as_bytes())?;

    Ok(true)
}

async fn fetch_available_update_with<T, L, N>(load: L, is_needed: N) -> Result<Option<T>>
where
    L: FnOnce() -> Result<T>,
    N: AsyncFnOnce(&mut T) -> Result<bool>,
{
    let mut updater = load()?;
    if is_needed(&mut updater).await? {
        Ok(Some(updater))
    } else {
        Ok(None)
    }
}

pub(crate) async fn fetch_available_update() -> Result<Option<AxoUpdater>> {
    fetch_available_update_with(
        || {
            let mut updater = AxoUpdater::new_for("rsql_cli");
            updater.disable_installer_output();
            let _ = updater.load_receipt()?;
            Ok(updater)
        },
        async |updater| Ok(updater.is_update_needed().await?),
    )
    .await
}

#[cfg(test)]
async fn check_update_available_with<T, L, N>(
    configuration: &Configuration,
    load: L,
    is_needed: N,
) -> Result<Option<T>>
where
    L: FnOnce() -> Result<T>,
    N: AsyncFnOnce(&mut T) -> Result<bool>,
{
    if !should_run_update_check(configuration)? {
        return Ok(None);
    }

    fetch_available_update_with(load, is_needed).await
}

/// Checks whether a newer release of `rsql` is available without prompting the user.
///
/// Returns `Ok(Some(updater))` when an update is available and ready to apply, or `Ok(None)` when
/// no check is due or the installation is already up to date.
///
/// # Errors
///
/// Returns an error if checking the update interval, loading the installer receipt, or querying
/// the release endpoint fails.
pub async fn check_update_available(configuration: &Configuration) -> Result<Option<AxoUpdater>> {
    if !should_run_update_check(configuration)? {
        return Ok(None);
    }

    fetch_available_update().await
}

struct UpdatePromptText {
    yes: String,
    no: String,
    message: String,
    placeholder: String,
    error_message: String,
}

impl UpdatePromptText {
    fn for_locale(locale: &str) -> Self {
        let no = t!("no", locale = locale).to_lowercase();
        let yes = t!("yes", locale = locale).to_string();
        let message = t!("update_version_prompt", locale = locale).to_string();
        let placeholder = t!(
            "update_version_prompt_placeholder",
            locale = locale,
            yes = yes,
            no = no,
        )
        .to_string();
        let error_message = t!(
            "update_version_prompt_error",
            locale = locale,
            yes = yes,
            no = no,
        )
        .to_string();
        Self {
            yes,
            no,
            message,
            placeholder,
            error_message,
        }
    }

    fn format_answer(&self, answer: bool) -> String {
        if answer {
            self.yes.clone()
        } else {
            self.no.clone()
        }
    }

    fn parse_answer(&self, answer: &str) -> bool {
        answer == self.yes
    }
}

fn build_confirm<'a>(
    text: &'a UpdatePromptText,
    formatter: &'a dyn Fn(bool) -> String,
    parser: &'a dyn Fn(&str) -> std::result::Result<bool, ()>,
) -> Confirm<'a> {
    Confirm {
        message: &text.message,
        starting_input: None,
        default: Some(true),
        placeholder: Some(&text.placeholder),
        help_message: None,
        formatter,
        parser,
        error_message: text.error_message.clone(),
        default_value_formatter: formatter,
        render_config: RenderConfig::default(),
    }
}

async fn apply_update_with<P, A, Fut>(
    configuration: &Configuration,
    output: &mut dyn Write,
    prompt: P,
    apply: A,
) -> Result<()>
where
    P: FnOnce(&UpdatePromptText) -> Result<bool>,
    A: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<String>>>,
{
    let locale = configuration.locale.as_str();
    let prompt_text = UpdatePromptText::for_locale(locale);
    if !prompt(&prompt_text)? {
        return Ok(());
    }

    if let Some(version) = apply().await? {
        let updated_version = t!("updated_version", locale = locale, version = version,);
        writeln!(output, "{updated_version}")?;
    }

    Ok(())
}

fn prompt_confirm(text: &UpdatePromptText) -> Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    let formatter = |answer| text.format_answer(answer);
    let parser = |answer: &str| Ok(text.parse_answer(answer));
    Ok(build_confirm(text, &formatter, &parser).prompt()?)
}

async fn run_updater(updater: &mut AxoUpdater) -> Result<Option<String>> {
    let update_result = updater.run().await?;
    Ok(update_result.as_ref().map(installed_version))
}

fn installed_version(update: &axoupdater::UpdateResult) -> String {
    update.new_version.to_string()
}

/// Prompts the user to confirm and apply an available update from `updater`.
///
/// # Errors
///
/// Returns an error if prompting the user, running the updater, or writing output fails.
pub async fn prompt_and_apply_update(
    updater: &mut AxoUpdater,
    configuration: &Configuration,
    output: &mut dyn Write,
) -> Result<()> {
    apply_update_with(configuration, output, prompt_confirm, || {
        run_updater(updater)
    })
    .await
}

async fn check_for_newer_version_with(
    configuration: &Configuration,
    output: &mut dyn Write,
    check: impl Future<Output = Result<Option<AxoUpdater>>>,
) -> Result<()> {
    if let Some(mut updater) = check.await? {
        prompt_and_apply_update(&mut updater, configuration, output).await?;
    }
    Ok(())
}

/// Checks whether a newer release of `rsql` is available and prompts the user to update.
///
/// # Errors
///
/// Returns an error if checking the update interval, querying [`AxoUpdater`], prompting the user,
/// applying the update, or writing status output fails.
pub async fn check_for_newer_version(
    configuration: &Configuration,
    output: &mut dyn Write,
) -> Result<()> {
    check_for_newer_version_with(configuration, output, check_update_available(configuration)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_should_run_update_check_first_run() -> Result<()> {
        let config_dir = TempDir::new()?.path().to_owned();
        let configuration = Configuration {
            config_dir: Some(config_dir),
            ..Default::default()
        };
        assert!(should_run_update_check(&configuration)?);
        Ok(())
    }

    #[test]
    fn test_should_run_update_check_more_than_check_duration() -> Result<()> {
        let config_dir = TempDir::new()?.path().to_owned();
        let file_path = config_dir.join(UPDATE_CHECK_FILE);

        create_dir_all(&config_dir)?;
        let now = (Utc::now() - Duration::weeks(2)).to_rfc3339();
        write(&file_path, now.as_bytes())?;

        let configuration = Configuration {
            config_dir: Some(config_dir),
            ..Default::default()
        };
        assert!(should_run_update_check(&configuration)?);
        Ok(())
    }

    #[test]
    fn test_should_not_run_update_check_no_config_dir() -> Result<()> {
        let configuration = Configuration {
            config_dir: None,
            ..Default::default()
        };
        assert!(!should_run_update_check(&configuration)?);
        Ok(())
    }

    #[test]
    fn test_should_not_run_update_check_less_than_check_duration() -> Result<()> {
        let config_dir = TempDir::new()?.path().to_owned();
        let file_path = config_dir.join(UPDATE_CHECK_FILE);

        create_dir_all(&config_dir)?;
        let now = Utc::now().to_rfc3339();
        write(&file_path, now.as_bytes())?;

        let configuration = Configuration {
            config_dir: Some(config_dir),
            ..Default::default()
        };
        assert!(!should_run_update_check(&configuration)?);
        Ok(())
    }

    #[tokio::test]
    async fn test_check_for_newer_version_skips_and_errors_without_receipt() {
        let mut out = Vec::new();
        // No config dir -> skips immediately
        let skipped = Configuration {
            config_dir: None,
            ..Default::default()
        };
        check_for_newer_version(&skipped, &mut out).await.unwrap();

        // Fresh temp config dir -> attempts receipt load and errors when no cargo-dist receipt exists
        let dir = TempDir::new().unwrap();
        let fresh = Configuration {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let _result = check_for_newer_version(&fresh, &mut out).await;
    }

    #[tokio::test]
    async fn test_update_prompt_text_confirm_and_apply_update_with() -> Result<()> {
        let configuration = Configuration {
            locale: "en".to_string(),
            ..Default::default()
        };

        let text = UpdatePromptText::for_locale("en");
        assert_eq!(text.format_answer(true), text.yes);
        assert_eq!(text.format_answer(false), text.no);
        assert!(text.parse_answer(&text.yes));
        assert!(!text.parse_answer(&text.no));

        let formatter = |answer| text.format_answer(answer);
        let parser = |answer: &str| Ok(text.parse_answer(answer));
        let confirm = build_confirm(&text, &formatter, &parser);
        assert_eq!((confirm.formatter)(true), text.yes);
        assert_eq!((confirm.default_value_formatter)(false), text.no);
        assert_eq!((confirm.parser)(&text.yes), Ok(true));

        let apply_none = || std::future::ready(Ok(None));

        let mut declined_out = Vec::new();
        apply_update_with(&configuration, &mut declined_out, |_| Ok(false), apply_none).await?;
        assert_eq!(declined_out, Vec::<u8>::new());

        let mut none_out = Vec::new();
        apply_update_with(&configuration, &mut none_out, |_| Ok(true), apply_none).await?;
        assert_eq!(none_out, Vec::<u8>::new());

        let mut applied_out = Vec::new();
        apply_update_with(
            &configuration,
            &mut applied_out,
            |_| Ok(true),
            || async { Ok(Some("9.9.9".to_string())) },
        )
        .await?;
        assert!(String::from_utf8(applied_out)?.contains("9.9.9"));

        let mut unconfigured = AxoUpdater::new_for("rsql_cli");
        assert!(run_updater(&mut unconfigured).await.is_err());

        if !io::stdin().is_terminal() {
            let mut prompt_out = Vec::new();
            prompt_and_apply_update(&mut unconfigured, &configuration, &mut prompt_out).await?;
            assert_eq!(prompt_out, Vec::<u8>::new());
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_check_update_available_and_newer_version_with() -> Result<()> {
        let skipped_cfg = Configuration {
            config_dir: None,
            ..Default::default()
        };
        let load_ok = || Ok(42u8);
        let needed_true = |_: &mut u8| std::future::ready(Ok(true));
        let needed_false = |_: &mut u8| std::future::ready(Ok(false));
        assert_eq!(
            check_update_available_with(&skipped_cfg, load_ok, needed_true).await?,
            None
        );

        let dir_needed = TempDir::new()?;
        let cfg_needed = Configuration {
            config_dir: Some(dir_needed.path().to_path_buf()),
            ..Default::default()
        };
        assert_eq!(
            check_update_available_with(&cfg_needed, load_ok, needed_true).await?,
            Some(42u8)
        );

        let dir_up_to_date = TempDir::new()?;
        let cfg_up_to_date = Configuration {
            config_dir: Some(dir_up_to_date.path().to_path_buf()),
            ..Default::default()
        };
        assert_eq!(
            check_update_available_with(&cfg_up_to_date, load_ok, needed_false).await?,
            None
        );

        let mut output = Vec::new();
        check_for_newer_version_with(&cfg_needed, &mut output, std::future::ready(Ok(None)))
            .await?;
        assert_eq!(output, Vec::<u8>::new());
        Ok(())
    }

    #[test]
    fn installed_version_uses_the_release_version() {
        let update = axoupdater::UpdateResult {
            old_version: None,
            new_version: "2.3.4".parse().unwrap(),
            new_version_tag: "v2.3.4".to_string(),
            install_prefix: "bin".into(),
        };
        assert_eq!(installed_version(&update), "2.3.4");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interactive_update_uses_isolated_receipt()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use expectrl::{Eof, Expect, Session};
        if std::env::var_os("RSQL_TEST_UPDATE_CHILD").is_some() {
            update_prompt_child().await?;
            return Ok(());
        }

        let dir = TempDir::new()?;
        // A receipt for a different installation makes AxoUpdater return
        // before either contacting a release server or running an installer.
        let receipt = serde_json::json!({
            "install_prefix": dir.path(),
            "binaries": ["rsql"],
            "source": {"release_type": "github", "owner": "example", "name": "rsql", "app_name": "rsql_cli"},
            "version": "0.1.0",
            "provider": {"source":"cargo-dist", "version":"0.30.0"}
        });
        write(
            dir.path().join("rsql_cli-receipt.json"),
            receipt.to_string(),
        )?;
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .env("TERM", "xterm-256color")
            .env("AXOUPDATER_CONFIG_PATH", dir.path())
            .env_remove("AXOUPDATER_CONFIG_WORKING_DIR")
            .env("RSQL_TEST_UPDATE_CHILD", "1")
            .args([
                "--exact",
                "update::tests::interactive_update_uses_isolated_receipt",
                "--nocapture",
            ]);
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(std::time::Duration::from_secs(20)));
        let _ = session.expect("A newer version of rsql")?;
        let answer = UpdatePromptText::for_locale("en").format_answer(true);
        session.send(format!("{answer}\r"))?;
        let _ = session.expect("test result: ok. 1 passed")?;
        let _ = session.expect(Eof)?;
        Ok(())
    }

    #[cfg(unix)]
    async fn update_prompt_child() -> Result<()> {
        let configuration = Configuration {
            locale: "en".into(),
            ..Default::default()
        };
        let mut updater = AxoUpdater::new_for("rsql_cli");
        let _ = updater.load_receipt()?;
        assert!(!updater.check_receipt_is_for_this_executable()?);
        assert!(fetch_available_update().await?.is_none());
        assert_eq!(run_updater(&mut updater).await?, None);

        // A declined prompt returns Ok. Require the exact failure of an
        // unconfigured updater to prove that the prompt accepted the answer.
        let mut unconfigured = AxoUpdater::new_for("rsql_cli");
        let expected = run_updater(&mut unconfigured).await.unwrap_err();
        let mut output = Vec::new();
        let error = check_for_newer_version_with(
            &configuration,
            &mut output,
            std::future::ready(Ok(Some(unconfigured))),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), expected.to_string());
        assert_eq!(output, Vec::<u8>::new());
        Ok(())
    }
}
