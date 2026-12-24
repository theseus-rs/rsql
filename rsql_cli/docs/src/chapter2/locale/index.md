# locale

The `.locale` command sets or displays the active locale used by `rsql`. The locale controls integer
digit grouping, array and map delimiters, dot-command names, and CLI UI strings (prompts, headers,
and messages). Floating-point numbers, decimals, dates, and times are not currently localized.

By default, `rsql` detects your system locale on startup and falls back to `en` (English) if the
system locale cannot be determined or is unsupported.

## Usage

```text
.locale [locale]
```

## When to use

- Use `.locale` with no arguments to check the active locale setting.
- Set a specific locale (for example, `.locale de` or `.locale fr`) to switch CLI messages, command
  names, and integer formatting to that language.
- Useful for multi-language environments, demos, or sharing output with users in different regions.

## Examples

Show the current locale setting:

```text
.locale
```

Set the locale to German:

```text
.locale de
```

Set the locale to French:

```text
.locale fr
```

## Troubleshooting

- If `.locale` rejects a locale code, check that it is one of the 114 supported codes listed in
  [Supported Locales](../../appendix/supported-locales.md). Country-qualified codes such as `en-GB`
  are not supported as command arguments.
- Remember that switching locales also localizes dot-command names (for example, `.help` and
  `.locale` itself change to their localized equivalents in the new language).
- Database-engine errors and date, time, and floating-point values are not localized.

## Related

- See the `locale` option in [rsql.toml configuration](../../appendix/rsql-toml.md).
- For the full list of supported codes and how to contribute translations, see
  [Supported Locales](../../appendix/supported-locales.md#contributing-translations).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
