# Supported Locales

`rsql` ships with **114 built-in locales**. Locale identifiers use
[ISO 639-1](https://www.iso.org/iso-639-language-code) two-letter codes,
ISO 639-2 / ISO 639-3 three-letter codes (for historical and constructed languages), or custom codes
(such as `leet` and `shaw`). No regional country-code variants are currently defined; if your system
locale includes a region suffix (for example, `en-US` or `de-DE`), `rsql` matches the base language
code (`en` or `de`).

Locales affect CLI messages, prompts, localized dot-command names, integer grouping, and array/map
delimiters. Set your preferred locale with the [`.locale`](../chapter2/locale/index.md) command,
the `locale` setting in [`rsql.toml`](./rsql-toml.md), or the `RSQL_GLOBAL_LOCALE` environment
variable. When unset, `rsql` detects your system locale and falls back to `en` (English) if
detection fails or the locale is not supported.

## Contributing Translations

Most translations are machine-generated and may be imperfect. To improve an existing translation or
add a new locale:

1. Fork the [rsql repository](https://github.com/theseus-rs/rsql).
2. Add or update the translation files across the locale directories:
   - `rsql_cli/locales/`
   - `rsql_repl/locales/`
   - `rsql_formatters/locales/`
   - `rsql_driver/locales/`
3. Follow the project's
   [CONTRIBUTING.md](https://github.com/theseus-rs/rsql/blob/main/CONTRIBUTING.md) guidelines and
   submit a pull request with your changes.

## Troubleshooting Locale Issues

- If you see untranslated or garbled text, verify your locale code is listed below and that your
  terminal font supports the script.
- If your locale is not listed, you can contribute a translation following the steps above.
- Database-engine errors and floating-point, date, and time values are not currently localized.

## Available Locales

| Locale | Description     |
|--------|-----------------|
| `af`   | Afrikaans       |
| `am`   | Amharic         |
| `ar`   | Arabic          |
| `az`   | Azerbaijani     |
| `be`   | Belarusian      |
| `bg`   | Bulgarian       |
| `bn`   | Bengali         |
| `bs`   | Bosnian         |
| `ca`   | Catalan         |
| `cs`   | Czech           |
| `cy`   | Welsh           |
| `da`   | Danish          |
| `de`   | German          |
| `egy`  | Ancient Egyptian |
| `el`   | Greek           |
| `en`   | English         |
| `eo`   | Esperanto       |
| `es`   | Spanish         |
| `et`   | Estonian        |
| `eu`   | Basque          |
| `fa`   | Persian         |
| `fi`   | Finnish         |
| `fr`   | French          |
| `fy`   | Western Frisian |
| `ga`   | Irish           |
| `gd`   | Scottish Gaelic |
| `gl`   | Galician        |
| `got`  | Gothic          |
| `gu`   | Gujarati        |
| `ha`   | Hausa           |
| `he`   | Hebrew          |
| `hi`   | Hindi           |
| `hr`   | Croatian        |
| `ht`   | Haitian Creole  |
| `hu`   | Hungarian       |
| `hy`   | Armenian        |
| `id`   | Indonesian      |
| `ig`   | Igbo            |
| `is`   | Icelandic       |
| `it`   | Italian         |
| `itk`  | Old Italic      |
| `ja`   | Japanese        |
| `jv`   | Javanese        |
| `ka`   | Georgian        |
| `kk`   | Kazakh          |
| `km`   | Khmer           |
| `kn`   | Kannada         |
| `ko`   | Korean          |
| `ku`   | Kurdish         |
| `ky`   | Kyrgyz          |
| `la`   | Latin           |
| `lb`   | Luxembourgish   |
| `leet` | Leetspeak       |
| `lo`   | Lao             |
| `lt`   | Lithuanian      |
| `lv`   | Latvian         |
| `mg`   | Malagasy        |
| `mi`   | Maori           |
| `mk`   | Macedonian      |
| `ml`   | Malayalam       |
| `mn`   | Mongolian       |
| `mr`   | Marathi         |
| `ms`   | Malay           |
| `mt`   | Maltese         |
| `my`   | Burmese         |
| `ne`   | Nepali          |
| `nl`   | Dutch           |
| `no`   | Norwegian       |
| `ny`   | Nyanja          |
| `or`   | Odia            |
| `pa`   | Punjabi         |
| `peo`  | Old Persian     |
| `phn`  | Phoenician      |
| `pl`   | Polish          |
| `ps`   | Pashto          |
| `pt`   | Portuguese      |
| `qya`  | Quenya          |
| `ro`   | Romanian        |
| `ru`   | Russian         |
| `rw`   | Kinyarwanda     |
| `sd`   | Sindhi          |
| `shaw` | Shavian         |
| `si`   | Sinhala         |
| `sjn`  | Sindarin        |
| `sk`   | Slovak          |
| `sl`   | Slovenian       |
| `sm`   | Samoan          |
| `sn`   | Shona           |
| `so`   | Somali          |
| `sq`   | Albanian        |
| `sr`   | Serbian         |
| `st`   | Southern Sotho  |
| `su`   | Sundanese       |
| `sv`   | Swedish         |
| `sw`   | Swahili         |
| `ta`   | Tamil           |
| `te`   | Telugu          |
| `tg`   | Tajik           |
| `th`   | Thai            |
| `tk`   | Turkmen         |
| `tl`   | Tagalog         |
| `tlh`  | Klingon         |
| `tr`   | Turkish         |
| `tt`   | Tatar           |
| `ug`   | Uyghur          |
| `uk`   | Ukrainian       |
| `ur`   | Urdu            |
| `uz`   | Uzbek           |
| `vi`   | Vietnamese      |
| `xh`   | Xhosa           |
| `yi`   | Yiddish         |
| `yo`   | Yoruba          |
| `zh`   | Chinese         |
| `zu`   | Zulu            |
