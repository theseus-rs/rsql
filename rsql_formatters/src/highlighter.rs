use crate::{Error, FormatterOptions, Result};
use ansi_colours::ansi256_from_rgb;
use std::borrow::Cow;
use std::fmt::Write;
use std::sync::LazyLock;
use supports_color::Stream;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::as_24_bit_terminal_escaped;

const RESET: &str = "\x1b[0m";

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);
static DEFAULT_THEME: LazyLock<Theme> = LazyLock::new(Theme::default);

/// Syntax highlighter that emits ANSI escape sequences for terminal output.
///
/// Syntect's `SyntaxSet` and `ThemeSet` are loaded once per process via `LazyLock` and skipped
/// completely when `options.color` is `false`.
#[derive(Debug)]
pub struct Highlighter {
    color: bool,
    syntax: Option<&'static SyntaxReference>,
    theme: Option<&'static Theme>,
}

impl Highlighter {
    /// Create a new highlighter.
    #[must_use]
    pub fn new(options: &FormatterOptions, syntax_name: &str) -> Self {
        if !options.color {
            return Self {
                color: false,
                syntax: None,
                theme: None,
            };
        }

        let syntax = SYNTAX_SET
            .find_syntax_by_extension(syntax_name)
            .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
        let theme = THEME_SET
            .themes
            .get(options.theme.as_str())
            .unwrap_or(&DEFAULT_THEME);

        Self {
            color: true,
            syntax: Some(syntax),
            theme: Some(theme),
        }
    }

    /// Returns `true` if highlighting may emit ANSI sequences.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.color && supports_color::on(Stream::Stdout).is_some()
    }

    /// Highlight the content.
    ///
    /// # Errors
    ///
    /// Returns an error if the content cannot be highlighted.
    pub fn highlight<'l>(&self, content: &'l str) -> Result<Cow<'l, str>> {
        if !self.color {
            return Ok(content.into());
        }

        let (Some(syntax), Some(theme)) = (self.syntax, self.theme) else {
            return Ok(content.into());
        };

        let Some(color_level) = supports_color::on(Stream::Stdout) else {
            return Ok(content.into());
        };

        let mut highlighter = HighlightLines::new(syntax, theme);
        let ranges: Vec<(Style, &str)> = highlighter
            .highlight_line(content, &SYNTAX_SET)
            .map_err(|error| Error::IoError(error.to_string()))?;

        if color_level.has_16m {
            let mut escaped = as_24_bit_terminal_escaped(&ranges, false);
            escaped.push_str(RESET);
            return Ok(escaped.into());
        } else if color_level.has_256 || color_level.has_basic {
            return Self::as_256_color_terminal_escaped(&ranges);
        }

        Ok(content.into())
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "keeps both terminal color encoding paths on the same result interface"
    )]
    fn as_256_color_terminal_escaped<'l>(ranges: &[(Style, &'l str)]) -> Result<Cow<'l, str>> {
        let mut color_line = String::new();
        for (style, text) in ranges {
            let foreground =
                ansi256_from_rgb([style.foreground.r, style.foreground.g, style.foreground.b]);
            write!(color_line, "\x1b[38;5;{foreground}m{text}").unwrap_or_default();
        }

        write!(color_line, "{RESET}").unwrap_or_default();
        Ok(color_line.into())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_highlight_color_disabled() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            ..Default::default()
        };
        let helper = Highlighter::new(&options, "sql");
        let line = "SELECT";
        let highlighted = helper.highlight(line)?;
        assert_eq!(highlighted, line);
        Ok(())
    }

    #[test]
    fn test_highlight_color_forced() -> Result<()> {
        let options = FormatterOptions {
            color: true,
            ..Default::default()
        };
        let helper = Highlighter::new(&options, "sql");
        let line = "SELECT";
        let highlighted = helper.highlight(line)?;
        assert!(highlighted.contains(line));
        Ok(())
    }

    #[test]
    fn test_256_color_output() -> Result<()> {
        let ranges = [(Style::default(), "SELECT")];
        let highlighted = Highlighter::as_256_color_terminal_escaped(&ranges)?;
        assert!(highlighted.contains("SELECT"));
        assert!(highlighted.ends_with(RESET));
        Ok(())
    }
}
