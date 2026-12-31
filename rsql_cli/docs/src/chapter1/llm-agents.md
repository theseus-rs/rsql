# Using rsql with LLM Agents

`rsql` includes built-in support for LLM and AI coding agents so they can inspect schemas, profile
data, and run SQL queries safely through standard shell commands—without requiring a separate
server or custom wrapper.

When `rsql` detects an AI coding agent environment (or when `--agent yes` is passed), it
automatically switches to machine-friendly defaults, disables shell escapes, bounds output size to
protect context windows, and emits structured JSON errors.

## Automatic Agent Mode (`--agent`)

By default, `--agent` is set to `auto` (configurable via `RSQL_AGENT`). `rsql` checks the
following environment variables and marker paths in priority order:

| Priority | Environment Variable / Path | Detected Agent |
|----------|-----------------------------|----------------|
| 1 | `AI_AGENT` *(non-empty; `github-copilot-cli` normalizes to `github-copilot`)* | Custom / universal override |
| 2 | `CURSOR_TRACE_ID` | Cursor |
| 3 | `CURSOR_AGENT` or `CURSOR_EXTENSION_HOST_ROLE=agent-exec` | Cursor CLI |
| 4 | `GEMINI_CLI` | Gemini CLI |
| 5 | `CODEX_SANDBOX`, `CODEX_CI`, or `CODEX_THREAD_ID` | Codex |
| 6 | `ANTIGRAVITY_AGENT` | Antigravity |
| 7 | `AUGMENT_AGENT` | Augment CLI |
| 8 | `OPENCODE=1` or `OPENCODE_CLIENT` | OpenCode |
| 9 | `CLAUDECODE` or `CLAUDE_CODE` *(refined by `CLAUDE_CODE_IS_COWORK`)* | Claude Code / Claude Cowork |
| 10 | `REPL_ID` | Replit |
| 11 | `COPILOT_CLI` or `COPILOT_AGENT_SESSION_ID` | GitHub Copilot CLI |
| 12 | `/opt/.devin` *(file/directory exists)* | Devin |

> **Note:** User preference variables such as `COPILOT_MODEL`, `COPILOT_ALLOW_ALL`, and
> `COPILOT_GITHUB_TOKEN` are intentionally excluded because they do not indicate active agent
> execution.

### What Changes in Agent Mode

When agent mode is active (`--agent yes`, or `--agent auto` in a detected agent environment),
`rsql` adjusts its defaults automatically:

| Behavior | Standard Default | Agent Mode Default | How to Override |
|----------|------------------|--------------------|-----------------|
| Output format | `psql` | `json` *(except `--version` / `--help`)* | `--format <FORMAT>` or profile `format` |
| ANSI color | Enabled on TTY (`--color auto`) | Disabled | `--color always` |
| Summary footer | Enabled (`true`) | Disabled (`false`) | `--footer true` or profile `footer` |
| Fail fast (`--bail`) | `false` *(REPL)* / `true` *(non-interactive)* | Enabled (`true`) | `--bail false` or profile `bail_on_error` |
| Cell size cap | `0` *(unlimited)* | `4096` bytes *(when otherwise `0`)* | `--max-cell-bytes <N>` (`0` disables) |
| `.system` command | Enabled | Disabled | `--agent no` |
| Execution errors | Formatted localized text on `stderr` | Single-line JSON (`{"error":"..."}`) on `stderr` | `--agent no` |
| Welcome banner & update check | Shown in interactive REPL | Suppressed | `--agent no` |
| `rsql profile` subcommands | Human-readable text; interactive prompts allowed | Redacted JSON output; interactive secret prompts blocked | `--agent no` / pass `--secret-stdin` |

To force agent mode in custom harnesses or CI scripts, pass `--agent yes` or set `RSQL_AGENT=yes`.
To inspect human-oriented terminal output from inside an agent session, pass `--agent no` (or
`RSQL_AGENT=no`).

## Credential Hygiene with Named Profiles

Avoid passing raw connection URLs with embedded passwords or tokens in agent prompts, shell
commands, or workspace `.env` files. Instead, create a named connection profile once as a human
operator and give the agent only the profile name:

```shell
# Create a read-only, time-bounded profile; the password is moved into the OS keystore automatically
rsql profile add analytics \
  --url "postgresql://ro_user:secret@db.example.com:5432/analytics" \
  --description "Read-only analytics replica" \
  --read-only \
  --timeout 30s \
  --limit 100 \
  --max-cell-bytes 4096 \
  --format columnar
```

`rsql profile add` automatically extracts embedded URL passwords and sensitive query parameters
(`password`, `pass`, `pwd`, `access_token`, `session_token`, `token`, `api_key`, `secret`) into
the platform OS keystore (macOS Keychain, Windows Credential Manager, or Linux Secret Service) and
stores `${secret}` in `~/.rsql/profiles.toml`.

The agent can then query the database without ever seeing the credential:

```shell
rsql --profile analytics -- "SELECT region, COUNT(*) AS orders FROM orders GROUP BY region;"
```

You can also bind a default profile via `RSQL_PROFILE=analytics` in the agent's environment.

### Inspecting and Rotating Profile Secrets

In agent mode, `rsql profile list` and `rsql profile show <name>` return JSON with credentials
redacted (never echoing plaintext secrets):

```shell
rsql profile list
rsql profile show analytics
```

Because interactive terminal prompts are disabled in agent mode, non-interactive secret updates
must supply the secret on standard input:

```shell
rsql profile set-secret analytics --secret-stdin < secret.txt
```

Profiles can also be declared manually under `[profiles.<name>]` in
[`rsql.toml`](../appendix/rsql-toml.md); entries in `profiles.toml` take precedence over entries
with the same name in `rsql.toml`.

## Safety Guardrails

Combine named profiles with execution guardrails to constrain what an agent can run:

### Read-Only Mode (`--read-only`)

Enable `--read-only` (or `RSQL_GLOBAL_READ_ONLY=true`, `global.read_only = true`, or
`rsql profile add ... --read-only`) to parse each SQL statement against the active connection's
SQL dialect and permit only read-only statements:

- **Allowed:** `SELECT` queries, read-only CTEs, `EXPLAIN` of read-only statements, metadata
  `SHOW` statements (`SHOW TABLES`, `SHOW COLUMNS`, `SHOW SCHEMAS`, etc.), and read-only SQLite
  `PRAGMA` queries (such as `PRAGMA table_info(...)` and `PRAGMA table_list`).
- **Blocked:** DML (`INSERT`, `UPDATE`, `DELETE`, `MERGE`), DDL (`CREATE`, `ALTER`, `DROP`,
  `TRUNCATE`), write CTEs, row-locking queries (`SELECT ... FOR UPDATE`), `COPY`, `ATTACH`,
  unparseable SQL, and multi-statement inputs containing any non-read-only statement.

### SQL-Only Mode (`--sql-only`)

Enable `--sql-only` (or `RSQL_GLOBAL_SQL_ONLY=true`, `global.sql_only = true`, or
`rsql profile add ... --sql-only`) to disable **all** REPL dot-commands (including `.system`,
`.output`, `.tee`, `.read`, `.schema`, `.profile`, and `.sample`).

> **Choosing between `--read-only` and `--sql-only`:** Because `.schema`, `.profile`, and
> `.sample` are dot-commands, enabling `--sql-only` blocks them too. For exploratory agent
> workflows that use those inspection commands, prefer `--read-only` (agent mode already disables
> `.system` automatically). Add `--sql-only` when you want to accept only raw SQL statements and
> block file-reading/writing dot-commands such as `.read`, `.output`, and `.tee`.

### Query Timeouts (`--timeout`)

Set `--timeout <DURATION>` (for example, `30s`, `500ms`, `2m`, or `1h`; `0` disables) so slow or
accidental full-table scans fail promptly instead of hanging an agent's tool call.

### Row and Cell Size Caps (`--limit` and `--max-cell-bytes`)

- **`--limit <N>`** (default `100`): caps how many rows are materialized and returned per query
  (`0` disables the limit).
- **`--max-cell-bytes <N>`** (default `4096` in agent mode, `0` otherwise): caps individual string,
  JSON, and base64-encoded binary cell values on a UTF-8 character boundary and appends a
  `... [truncated N bytes]` marker whenever a cell is shortened.

## Token-Efficient Discovery & Query Workflow

Rather than issuing dozens of trial-and-error metadata queries, agents can follow a four-step
progression that minimizes round trips and context usage:

### 1. Export the Schema in One Shot (`.schema`)

When using a JSON format (`json`, `jsonl`, or `columnar`—including agent mode's default `json`),
[`.schema`](../chapter2/schema/index.md) returns the entire active schema as a single JSON document
with tables, columns, primary keys, foreign keys (including inferred relationships marked
`"inferred": true`), indexes, and views:

```shell
# Full schema as JSON (agent mode defaults to json)
rsql --profile analytics -- ".schema"

# Single table as compact SQL DDL (often even fewer tokens)
rsql --profile analytics -- ".schema orders --ddl"
```

### 2. Profile Columns Before Aggregating (`.profile`)

Use [`.profile <table> [top_k]`](../chapter2/profile/index.md) to inspect row counts, null counts
and percentages, distinct counts, min/max values, and frequent values for low-cardinality columns
(default `top_k = 5`; pass `0` to omit top values):

```shell
rsql --profile analytics -- ".profile orders"
```

In `json`, `jsonl`, or `columnar` mode, `.profile` emits a single structured JSON object.

### 3. Preview Data Shape (`.sample`)

Use [`.sample <table> [limit]`](../chapter2/sample/index.md) (default `5` rows) to verify value
formats, date encodings, and enum conventions:

```shell
rsql --profile analytics --format columnar -- ".sample orders 5"
```

### 4. Query with `--format columnar`

For multi-row query results, `--format columnar` is significantly more token-efficient than `json`
or `jsonl` because column names appear **once** instead of repeating as keys on every row object.
It never appends a plain-text footer and includes explicit `row_count`, `truncated`, and optional
`elapsed_ms` metadata:

```shell
rsql --profile analytics --format columnar --limit 2 -- \
  "SELECT id, status, total_cents FROM orders ORDER BY id;"
```

Example output:

```json
{"columns":["id","status","total_cents"],"rows":[[101,"paid",4250],[102,"pending",1890]],"row_count":2,"truncated":true,"elapsed_ms":3}
```

- When `"truncated": true`, more rows existed beyond `--limit`; narrow the query with `WHERE`,
  `GROUP BY`, or pagination rather than assuming the result is complete.
- For non-query statements (`INSERT`, `UPDATE`, `DELETE`, DDL), `columnar` emits
  `{"rows_affected":N,"elapsed_ms":M}` (and `json` with `--footer false` emits
  `{"rows_affected":N}`).
- Pass `--timer false` if you want deterministic output without `"elapsed_ms"`.

## Error Handling & Exit Codes

- **Execution errors in agent mode:** SQL errors, read-only violations, timeouts, and disabled
  dot-commands are written to `stderr` as single-line JSON:
  ```json
  {"error":"Statement is not permitted in read-only mode"}
  ```
  ```json
  {"error":"Query timed out after 30s"}
  ```
- **Fail-fast exit status:** Because `--bail` defaults to `true` in agent mode and non-interactive
  runs, `rsql` stops on the first error and exits with status code `1`.
- **CLI startup errors:** Invalid CLI flags or missing profile names fail before the shell starts,
  printing a plain error message to `stderr` and exiting with status code `1`.

## Example `AGENTS.md` / `CLAUDE.md` Snippet

Include a brief section in your repository's agent instructions so coding agents use `rsql`
consistently:

```markdown
## Querying Data with `rsql`

- Use the configured read-only profile (`rsql --profile analytics ...`) instead of raw database URLs.
- Prefer `--format columnar` for query results to minimize tokens and inspect the `"truncated"` field.
- Explore unfamiliar databases in order: `.schema` (or `.schema <table> --ddl`), then
  `.profile <table>`, then `.sample <table> 5`, before writing analytical queries.
- Keep queries bounded with `WHERE` / `LIMIT` and respect `--timeout` and `--max-cell-bytes`.
- Do not pass `--agent no` unless specifically testing interactive terminal formatting.
```

## Related

- [CLI Options & Environment Variables](./cli-options.md)
- [Output Formats & Themes](./formats-and-themes.md)
- [Interactive REPL & Scripting](./repl-and-scripting.md)
- [`.schema` command](../chapter2/schema/index.md)
- [`.profile` command](../chapter2/profile/index.md)
- [`.sample` command](../chapter2/sample/index.md)
- [Configuration File (`rsql.toml`)](../appendix/rsql-toml.md)
