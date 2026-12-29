# BigQuery

The `bigquery` driver connects to Google BigQuery through the BigQuery REST API v2.

## URL format

```text
bigquery://[<host>[:<port>]]/<project>[/<dataset>][?<options>]
```

## Options

| Option             | Behavior / default                                                                             |
|--------------------|------------------------------------------------------------------------------------------------|
| `credentials_file` | Path to a Google Cloud service account JSON key file. Falls back to `GOOGLE_APPLICATION_CREDENTIALS` on HTTPS. |
| `access_token`     | Static OAuth2 bearer token. Cannot be combined with `credentials_file`.                        |
| `location`         | BigQuery processing location (for example `US` or `EU`).                                       |
| `scheme`           | `https` (default, port `443`) or `http` (port `9050` for local emulators).                     |
| `timeout_ms`       | Synchronous query wait timeout in milliseconds; defaults to `30000`.                           |

## Examples

```shell
rsql --url 'bigquery:///my-project/my_dataset?credentials_file=/path/to/service-account.json' -- 'SELECT 1;'
rsql --url 'bigquery:///my-project/my_dataset?access_token=<token>&location=US' -- 'SELECT 1;'
rsql --url 'bigquery://127.0.0.1:9050/test-project/test_dataset?scheme=http' -- 'SELECT 1;'
```

## Usage notes

When `<host>` is omitted (`bigquery:///<project>[/<dataset>]`), connections default to
`https://bigquery.googleapis.com:443`. Queries use GoogleSQL (`useLegacySql: false`) and support
positional `?` parameters. Multi-page result sets stream lazily via `pageToken`.

Metadata inspection exposes the GCP project as the current catalog, datasets as schemas, and
tables, views, and columns through the BigQuery Datasets and Tables REST endpoints. This driver is
available on native targets.
