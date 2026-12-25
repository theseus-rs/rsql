//! Detection and resolution for AI coding agent execution environments.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

const DEVIN_LOCAL_PATH: &str = "/opt/.devin";

/// Canonical agent identifier for Cursor.
pub const AGENT_CURSOR: &str = "cursor";
/// Canonical agent identifier for Cursor CLI.
pub const AGENT_CURSOR_CLI: &str = "cursor-cli";
/// Canonical agent identifier for Claude Code.
pub const AGENT_CLAUDE: &str = "claude";
/// Canonical agent identifier for Claude Cowork.
pub const AGENT_COWORK: &str = "cowork";
/// Canonical agent identifier for Devin.
pub const AGENT_DEVIN: &str = "devin";
/// Canonical agent identifier for Replit.
pub const AGENT_REPLIT: &str = "replit";
/// Canonical agent identifier for Gemini CLI.
pub const AGENT_GEMINI: &str = "gemini";
/// Canonical agent identifier for Codex.
pub const AGENT_CODEX: &str = "codex";
/// Canonical agent identifier for Antigravity.
pub const AGENT_ANTIGRAVITY: &str = "antigravity";
/// Canonical agent identifier for Augment CLI.
pub const AGENT_AUGMENT_CLI: &str = "augment-cli";
/// Canonical agent identifier for `OpenCode`.
pub const AGENT_OPENCODE: &str = "opencode";
/// Canonical agent identifier for GitHub Copilot.
pub const AGENT_GITHUB_COPILOT: &str = "github-copilot";
const AGENT_GITHUB_COPILOT_CLI: &str = "github-copilot-cli";
/// Canonical agent identifier for v0.
pub const AGENT_V0: &str = "v0";

/// Override mode for AI coding agent detection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AgentMode {
    /// Automatically detect whether the CLI is running inside an AI coding agent.
    #[default]
    Auto,
    /// Force agent mode on regardless of environment detection.
    Yes,
    /// Force agent mode off regardless of environment detection.
    No,
}

impl fmt::Display for AgentMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Yes => f.write_str("yes"),
            Self::No => f.write_str("no"),
        }
    }
}

impl FromStr for AgentMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "yes" => Ok(Self::Yes),
            "no" => Ok(Self::No),
            _ => Err(format!(
                "Invalid agent mode '{s}': expected 'auto', 'yes', or 'no'"
            )),
        }
    }
}

/// Information about a detected AI coding agent runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DetectedAgent {
    name: String,
}

impl DetectedAgent {
    /// Creates a new [`DetectedAgent`] with the given canonical name.
    pub fn new<S: Into<String>>(name: S) -> Self {
        Self { name: name.into() }
    }

    /// Returns the canonical agent name (for example, `"claude"`, `"codex"`, or `"cursor"`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the normalized agent name with hyphens replaced by underscores.
    #[must_use]
    pub fn normalized_name(&self) -> String {
        self.name.replace('-', "_")
    }
}

/// Detects whether the current process is executing inside an AI coding agent environment.
///
/// Environment variables and local markers are evaluated in priority order:
/// 1. `AI_AGENT` (universal standard override)
/// 2. `CURSOR_TRACE_ID`
/// 3. `CURSOR_AGENT` or `CURSOR_EXTENSION_HOST_ROLE=agent-exec`
/// 4. `GEMINI_CLI`
/// 5. `CODEX_SANDBOX`, `CODEX_CI`, or `CODEX_THREAD_ID`
/// 6. `ANTIGRAVITY_AGENT`
/// 7. `AUGMENT_AGENT`
/// 8. `OPENCODE=1` or `OPENCODE_CLIENT`
/// 9. `CLAUDECODE` or `CLAUDE_CODE` (refined by `CLAUDE_CODE_IS_COWORK`)
/// 10. `REPL_ID`
/// 11. `COPILOT_CLI` or `COPILOT_AGENT_SESSION_ID`
/// 12. Existence of `/opt/.devin`
#[must_use]
pub fn detect_agent() -> Option<DetectedAgent> {
    detect_agent_with(|key| std::env::var(key).ok(), Path::exists)
}

/// Detects an AI coding agent using injectable environment and filesystem lookup callbacks.
#[must_use]
pub fn detect_agent_with<F, P>(get_env: F, path_exists: P) -> Option<DetectedAgent>
where
    F: Fn(&str) -> Option<String>,
    P: Fn(&Path) -> bool,
{
    let is_set = |key: &str| get_env(key).is_some_and(|value| !value.is_empty());

    if let Some(raw) = get_env("AI_AGENT") {
        let name = raw.trim();
        if !name.is_empty() {
            let resolved = match name {
                AGENT_GITHUB_COPILOT | AGENT_GITHUB_COPILOT_CLI => AGENT_GITHUB_COPILOT,
                AGENT_V0 => AGENT_V0,
                other => other,
            };
            return Some(DetectedAgent::new(resolved));
        }
    }

    if is_set("CURSOR_TRACE_ID") {
        return Some(DetectedAgent::new(AGENT_CURSOR));
    }

    if is_set("CURSOR_AGENT")
        || get_env("CURSOR_EXTENSION_HOST_ROLE").as_deref() == Some("agent-exec")
    {
        return Some(DetectedAgent::new(AGENT_CURSOR_CLI));
    }

    if is_set("GEMINI_CLI") {
        return Some(DetectedAgent::new(AGENT_GEMINI));
    }

    if is_set("CODEX_SANDBOX") || is_set("CODEX_CI") || is_set("CODEX_THREAD_ID") {
        return Some(DetectedAgent::new(AGENT_CODEX));
    }

    if is_set("ANTIGRAVITY_AGENT") {
        return Some(DetectedAgent::new(AGENT_ANTIGRAVITY));
    }

    if is_set("AUGMENT_AGENT") {
        return Some(DetectedAgent::new(AGENT_AUGMENT_CLI));
    }

    if get_env("OPENCODE").as_deref() == Some("1") || is_set("OPENCODE_CLIENT") {
        return Some(DetectedAgent::new(AGENT_OPENCODE));
    }

    if is_set("CLAUDECODE") || is_set("CLAUDE_CODE") {
        if is_set("CLAUDE_CODE_IS_COWORK") {
            return Some(DetectedAgent::new(AGENT_COWORK));
        }
        return Some(DetectedAgent::new(AGENT_CLAUDE));
    }

    if is_set("REPL_ID") {
        return Some(DetectedAgent::new(AGENT_REPLIT));
    }

    // Copilot CLI sets these on commands it runs. User profile settings such as
    // COPILOT_MODEL, COPILOT_ALLOW_ALL, and COPILOT_GITHUB_TOKEN are intentionally
    // excluded because they do not indicate active agent execution.
    if is_set("COPILOT_CLI") || is_set("COPILOT_AGENT_SESSION_ID") {
        return Some(DetectedAgent::new(AGENT_GITHUB_COPILOT));
    }

    if path_exists(Path::new(DEVIN_LOCAL_PATH)) {
        return Some(DetectedAgent::new(AGENT_DEVIN));
    }

    None
}

/// Resolves whether agent mode should be enabled given an explicit [`AgentMode`] override
/// and any auto-detected agent.
#[must_use]
pub const fn resolve_agent_mode(mode: AgentMode, detected: Option<&DetectedAgent>) -> bool {
    match mode {
        AgentMode::Yes => true,
        AgentMode::No => false,
        AgentMode::Auto => detected.is_some(),
    }
}

/// Resolves the effective output format taking agent mode and explicit overrides into account.
///
/// An explicit format flag always takes precedence. Built-in text requests (such as `--version`
/// or `--help`) keep the configured default. Otherwise, active agent mode defaults the format
/// to `"json"`.
#[must_use]
pub fn resolve_agent_output_format(
    explicit_format: Option<&str>,
    agent_mode: bool,
    is_built_in_text_request: bool,
    default_format: &str,
) -> String {
    if let Some(format) = explicit_format {
        return format.to_string();
    }
    if agent_mode && !is_built_in_text_request {
        return "json".to_string();
    }
    default_format.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn detect_from_env(vars: &[(&str, &str)], devin_exists: bool) -> Option<DetectedAgent> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        detect_agent_with(
            |key| map.get(key).cloned(),
            |path| devin_exists && path == Path::new(DEVIN_LOCAL_PATH),
        )
    }

    #[test]
    fn test_agent_mode_from_str_and_display() {
        assert_eq!(AgentMode::from_str("auto").unwrap(), AgentMode::Auto);
        assert_eq!(AgentMode::from_str("YES").unwrap(), AgentMode::Yes);
        assert_eq!(AgentMode::from_str(" no ").unwrap(), AgentMode::No);
        assert!(AgentMode::from_str("invalid").is_err());

        assert_eq!(AgentMode::Auto.to_string(), "auto");
        assert_eq!(AgentMode::Yes.to_string(), "yes");
        assert_eq!(AgentMode::No.to_string(), "no");
    }

    #[test]
    fn test_detected_agent_normalized_name() {
        let agent = DetectedAgent::new(AGENT_GITHUB_COPILOT);
        assert_eq!(agent.name(), "github-copilot");
        assert_eq!(agent.normalized_name(), "github_copilot");
    }

    #[test]
    fn test_detect_none_when_empty() {
        assert_eq!(detect_from_env(&[], false), None);
    }

    #[test]
    fn test_detect_ai_agent_universal_override() {
        assert_eq!(
            detect_from_env(&[("AI_AGENT", "custom-agent"), ("CLAUDECODE", "1")], false),
            Some(DetectedAgent::new("custom-agent"))
        );
        assert_eq!(
            detect_from_env(&[("AI_AGENT", "  github-copilot-cli  ")], false),
            Some(DetectedAgent::new(AGENT_GITHUB_COPILOT))
        );
        assert_eq!(
            detect_from_env(&[("AI_AGENT", "github-copilot")], false),
            Some(DetectedAgent::new(AGENT_GITHUB_COPILOT))
        );
        assert_eq!(
            detect_from_env(&[("AI_AGENT", "v0")], false),
            Some(DetectedAgent::new(AGENT_V0))
        );
        // Blank AI_AGENT falls through to specific detectors
        assert_eq!(
            detect_from_env(&[("AI_AGENT", "   "), ("GEMINI_CLI", "1")], false),
            Some(DetectedAgent::new(AGENT_GEMINI))
        );
    }

    #[test]
    fn test_detect_cursor_and_cursor_cli() {
        assert_eq!(
            detect_from_env(&[("CURSOR_TRACE_ID", "trace-123")], false),
            Some(DetectedAgent::new(AGENT_CURSOR))
        );
        assert_eq!(
            detect_from_env(&[("CURSOR_AGENT", "1")], false),
            Some(DetectedAgent::new(AGENT_CURSOR_CLI))
        );
        assert_eq!(
            detect_from_env(&[("CURSOR_EXTENSION_HOST_ROLE", "agent-exec")], false),
            Some(DetectedAgent::new(AGENT_CURSOR_CLI))
        );
        assert_eq!(
            detect_from_env(&[("CURSOR_EXTENSION_HOST_ROLE", "other")], false),
            None
        );
    }

    #[test]
    fn test_detect_gemini_codex_antigravity_augment() {
        assert_eq!(
            detect_from_env(&[("GEMINI_CLI", "1")], false),
            Some(DetectedAgent::new(AGENT_GEMINI))
        );
        assert_eq!(
            detect_from_env(&[("CODEX_SANDBOX", "seatbelt")], false),
            Some(DetectedAgent::new(AGENT_CODEX))
        );
        assert_eq!(
            detect_from_env(&[("CODEX_CI", "1")], false),
            Some(DetectedAgent::new(AGENT_CODEX))
        );
        assert_eq!(
            detect_from_env(&[("CODEX_THREAD_ID", "thread-1")], false),
            Some(DetectedAgent::new(AGENT_CODEX))
        );
        assert_eq!(
            detect_from_env(&[("ANTIGRAVITY_AGENT", "1")], false),
            Some(DetectedAgent::new(AGENT_ANTIGRAVITY))
        );
        assert_eq!(
            detect_from_env(&[("AUGMENT_AGENT", "1")], false),
            Some(DetectedAgent::new(AGENT_AUGMENT_CLI))
        );
    }

    #[test]
    fn test_detect_opencode() {
        assert_eq!(
            detect_from_env(&[("OPENCODE", "1")], false),
            Some(DetectedAgent::new(AGENT_OPENCODE))
        );
        assert_eq!(detect_from_env(&[("OPENCODE", "0")], false), None);
        assert_eq!(
            detect_from_env(&[("OPENCODE_CLIENT", "cli")], false),
            Some(DetectedAgent::new(AGENT_OPENCODE))
        );
    }

    #[test]
    fn test_detect_claude_and_cowork() {
        assert_eq!(
            detect_from_env(&[("CLAUDECODE", "1")], false),
            Some(DetectedAgent::new(AGENT_CLAUDE))
        );
        assert_eq!(
            detect_from_env(&[("CLAUDE_CODE", "1")], false),
            Some(DetectedAgent::new(AGENT_CLAUDE))
        );
        assert_eq!(
            detect_from_env(
                &[("CLAUDECODE", "1"), ("CLAUDE_CODE_IS_COWORK", "1")],
                false
            ),
            Some(DetectedAgent::new(AGENT_COWORK))
        );
        // CLAUDE_CODE_IS_COWORK alone without CLAUDECODE/CLAUDE_CODE does not match
        assert_eq!(
            detect_from_env(&[("CLAUDE_CODE_IS_COWORK", "1")], false),
            None
        );
    }

    #[test]
    fn test_detect_replit_copilot_and_devin() {
        assert_eq!(
            detect_from_env(&[("REPL_ID", "abc")], false),
            Some(DetectedAgent::new(AGENT_REPLIT))
        );
        assert_eq!(
            detect_from_env(&[("COPILOT_CLI", "1")], false),
            Some(DetectedAgent::new(AGENT_GITHUB_COPILOT))
        );
        assert_eq!(
            detect_from_env(&[("COPILOT_AGENT_SESSION_ID", "sess-1")], false),
            Some(DetectedAgent::new(AGENT_GITHUB_COPILOT))
        );
        // Shell profile config vars must not trigger Copilot agent detection
        assert_eq!(
            detect_from_env(
                &[
                    ("COPILOT_MODEL", "gpt-5"),
                    ("COPILOT_ALLOW_ALL", "1"),
                    ("COPILOT_GITHUB_TOKEN", "ghp_xxx"),
                ],
                false
            ),
            None
        );
        assert_eq!(
            detect_from_env(&[], true),
            Some(DetectedAgent::new(AGENT_DEVIN))
        );
    }

    #[test]
    fn test_detect_waterfall_precedence() {
        assert_eq!(
            detect_from_env(
                &[
                    ("CURSOR_TRACE_ID", "t1"),
                    ("CLAUDECODE", "1"),
                    ("CODEX_CI", "1"),
                ],
                true
            ),
            Some(DetectedAgent::new(AGENT_CURSOR))
        );
        assert_eq!(
            detect_from_env(&[("GEMINI_CLI", "1"), ("CLAUDECODE", "1")], true),
            Some(DetectedAgent::new(AGENT_GEMINI))
        );
    }

    #[test]
    fn test_resolve_agent_mode() {
        let detected = DetectedAgent::new(AGENT_CLAUDE);
        assert!(resolve_agent_mode(AgentMode::Yes, None));
        assert!(!resolve_agent_mode(AgentMode::No, Some(&detected)));
        assert!(resolve_agent_mode(AgentMode::Auto, Some(&detected)));
        assert!(!resolve_agent_mode(AgentMode::Auto, None));
    }

    #[test]
    fn test_resolve_agent_output_format() {
        assert_eq!(
            resolve_agent_output_format(None, true, false, "psql"),
            "json"
        );
        assert_eq!(
            resolve_agent_output_format(None, false, false, "psql"),
            "psql"
        );
        assert_eq!(
            resolve_agent_output_format(Some("csv"), true, false, "psql"),
            "csv"
        );
        assert_eq!(
            resolve_agent_output_format(None, true, true, "psql"),
            "psql"
        );
    }
}
