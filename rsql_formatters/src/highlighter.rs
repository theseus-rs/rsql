use crate::writers::Output;
use crate::{FormatterOptions, Result};
#[cfg(not(target_family = "wasm"))]
use ansi_colours::ansi256_from_rgb;
use std::borrow::Cow;
#[cfg(not(target_family = "wasm"))]
use std::fmt::Write;
#[cfg(not(target_family = "wasm"))]
use std::sync::{LazyLock, OnceLock};
#[cfg(not(target_family = "wasm"))]
use supports_color::Stream;
#[cfg(not(target_family = "wasm"))]
use syntect::easy::HighlightLines;
#[cfg(not(target_family = "wasm"))]
use syntect::highlighting::{Style, Theme, ThemeSet};
#[cfg(not(target_family = "wasm"))]
use syntect::parsing::{SyntaxReference, SyntaxSet};
#[cfg(not(target_family = "wasm"))]
use syntect::util::{LinesWithEndings, as_24_bit_terminal_escaped};

#[cfg(target_family = "wasm")]
/// No-op syntax highlighter stub for WebAssembly targets.
#[derive(Debug)]
pub struct Highlighter;

#[cfg(target_family = "wasm")]
impl Highlighter {
    /// Create a new no-op highlighter.
    #[must_use]
    pub const fn new(_options: &FormatterOptions, _syntax_name: &str) -> Self {
        Self
    }

    /// Create a new no-op highlighter bound to an output sink.
    #[must_use]
    pub const fn for_output(
        _options: &FormatterOptions,
        _syntax_name: &str,
        _output: &Output,
    ) -> Self {
        Self
    }

    /// Always returns `false` on WebAssembly targets.
    #[must_use]
    #[expect(clippy::unused_self, reason = "matches the non-wasm Highlighter API")]
    pub const fn is_active(&self) -> bool {
        false
    }

    /// Returns `content` unchanged on WebAssembly targets.
    ///
    /// # Errors
    ///
    /// Never returns an error on WebAssembly targets.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the non-wasm Highlighter::highlight signature"
    )]
    #[expect(clippy::unused_self, reason = "matches the non-wasm Highlighter API")]
    pub const fn highlight<'l>(&self, content: &'l str) -> Result<Cow<'l, str>> {
        Ok(Cow::Borrowed(content))
    }
}

#[cfg(not(target_family = "wasm"))]
const RESET: &str = "\x1b[0m";

#[cfg(not(target_family = "wasm"))]
static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
#[cfg(not(target_family = "wasm"))]
static THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);
#[cfg(not(target_family = "wasm"))]
static DEFAULT_THEME: LazyLock<Theme> = LazyLock::new(Theme::default);

/// Syntax highlighter that emits ANSI escape sequences for terminal output.
///
/// Syntect's `SyntaxSet` and `ThemeSet` are loaded lazily on the first non-empty highlight call
/// when color output is both enabled and supported by stdout, avoiding any deserialization cost
/// during CLI/REPL startup or non-color runs.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub struct Highlighter {
    color: bool,
    syntax_name: String,
    theme_name: String,
    resolved: OnceLock<(&'static SyntaxReference, &'static Theme)>,
}

#[cfg(not(target_family = "wasm"))]
impl Highlighter {
    /// Create a new highlighter.
    #[must_use]
    pub fn new(options: &FormatterOptions, syntax_name: &str) -> Self {
        if !options.color {
            return Self {
                color: false,
                syntax_name: String::new(),
                theme_name: String::new(),
                resolved: OnceLock::new(),
            };
        }

        Self {
            color: true,
            syntax_name: syntax_name.to_string(),
            theme_name: options.theme.clone(),
            resolved: OnceLock::new(),
        }
    }

    fn resolve(&self) -> (&'static SyntaxReference, &'static Theme) {
        *self.resolved.get_or_init(|| {
            let syntax = SYNTAX_SET
                .find_syntax_by_extension(self.syntax_name.as_str())
                .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
            let theme = THEME_SET
                .themes
                .get(self.theme_name.as_str())
                .unwrap_or(&DEFAULT_THEME);
            (syntax, theme)
        })
    }

    /// Create a highlighter gated on both `options.color` and whether `output` supports ANSI color
    /// sequences (disabling highlighting for file/clipboard/tee sinks).
    #[must_use]
    pub fn for_output(options: &FormatterOptions, syntax_name: &str, output: &Output) -> Self {
        if !options.color || !output.supports_color() {
            return Self {
                color: false,
                syntax_name: String::new(),
                theme_name: String::new(),
                resolved: OnceLock::new(),
            };
        }
        Self::new(options, syntax_name)
    }

    /// Returns `true` if highlighting may emit ANSI sequences.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.color
    }

    /// Highlight the content line-by-line per `syntect`'s contract.
    ///
    /// # Errors
    ///
    /// Returns an error if the content cannot be highlighted.
    pub fn highlight<'l>(&self, content: &'l str) -> Result<Cow<'l, str>> {
        if !self.color || content.is_empty() {
            return Ok(content.into());
        }

        let Some(level) = supports_color::on(Stream::Stdout) else {
            return Ok(content.into());
        };

        let has_256_or_basic = level.has_256 || level.has_basic;
        self.highlight_with_color_mode(content, level.has_16m, has_256_or_basic)
    }

    fn highlight_with_color_mode<'l>(
        &self,
        content: &'l str,
        has_16m: bool,
        has_256_or_basic: bool,
    ) -> Result<Cow<'l, str>> {
        if !has_16m && !has_256_or_basic {
            return Ok(content.into());
        }

        let (syntax, theme) = self.resolve();
        let mut highlighter = HighlightLines::new(syntax, theme);
        let mut out = String::with_capacity(content.len().saturating_mul(2));

        for line in LinesWithEndings::from(content) {
            let ranges = highlighter.highlight_line(line, &SYNTAX_SET)?;

            if has_16m {
                out.push_str(&as_24_bit_terminal_escaped(&ranges, false));
                out.push_str(RESET);
            } else {
                out.push_str(&Self::as_256_color_terminal_escaped(&ranges)?);
            }
        }

        Ok(out.into())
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

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_highlight_empty_is_lazy_and_borrowed() -> Result<()> {
        let options = FormatterOptions {
            color: true,
            ..Default::default()
        };
        let helper = Highlighter::new(&options, "sql");
        assert!(helper.resolved.get().is_none());
        let highlighted = helper.highlight("")?;
        assert_eq!(highlighted, "");
        assert!(helper.resolved.get().is_none());
        Ok(())
    }

    #[test]
    fn test_highlight_with_color_levels_and_lazy_resolve() -> Result<()> {
        let options = FormatterOptions {
            color: true,
            theme: "Solarized (dark)".to_string(),
            ..Default::default()
        };
        let helper = Highlighter::new(&options, "sql");
        assert!(helper.resolved.get().is_none());

        let truecolor_output = helper.highlight_with_color_mode("SELECT 1", true, true)?;
        assert!(helper.resolved.get().is_some());
        assert!(truecolor_output.contains("SELECT"));
        assert!(truecolor_output.ends_with(RESET));

        let fallback_options = FormatterOptions {
            color: true,
            theme: "nonexistent-theme".to_string(),
            ..Default::default()
        };
        let fallback_helper = Highlighter::new(&fallback_options, "unknown_ext");
        let ansi256_output = fallback_helper.highlight_with_color_mode("SELECT 1", false, true)?;
        assert!(ansi256_output.contains("SELECT"));
        assert!(ansi256_output.ends_with(RESET));

        let plain = fallback_helper.highlight_with_color_mode("SELECT 1", false, false)?;
        assert_eq!(plain, "SELECT 1");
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

    #[test]
    fn test_for_output_disables_color_for_non_terminal_sinks_and_multiline_works() -> Result<()> {
        let options = FormatterOptions {
            color: true,
            ..Default::default()
        };
        let memory_output = Output::default();
        let non_tty = Highlighter::for_output(&options, "json", &memory_output);
        let input = "{\n  \"a\": 1\n}";
        assert_eq!(non_tty.highlight(input)?, input);

        // Multiline highlighting preserves lines and emits ANSI escapes when color mode is active
        let forced = Highlighter::new(&options, "json");
        let highlighted = forced.highlight_with_color_mode(input, false, true)?;
        assert!(highlighted.contains("\x1b["));
        assert!(highlighted.contains('\n'));
        Ok(())
    }
}
