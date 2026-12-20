# Things that will help with running
- [tracing-bunyan-formatter](https://github.com/LukeMathWalker/tracing-bunyan-formatter) (A way to make the stdout logs look better)
- [sqlx-cli](https://docs.rs/crate/sqlx-cli/0.5.7) Help get the database setup

## Installing them

```shell
cargo install tracing-bunyan-formatter sqlx-cli
```

# Preparing the project
## Setup your environment variables (direnv helps I find)
These are largely the same variable but the first is for sqlx-cli
and the second is for the actual app.
```shell
export DATABASE_URL="sqlite://$PWD/develop.db"
export BOTIFACTORY_APP__DATABASE__URL="file://$PWD/develop.db"
```
You can also do this
```shell
export DATABASE_URL="sqlite://$PWD/develop.db"
export BOTIFACTORY_APP__DATABASE__URL="$DATABASE_URL"
```

## Set up the database
```shell
sqlx database setup
```

### Run with formatted logs
cargo run | bunyan

## Upgrading to immutable releases

Back up the database and release volume together. Before applying migration 07, check for legacy duplicate versions.

```sql
SELECT channel_id, version, count(*) AS copies
FROM releases GROUP BY channel_id, version HAVING count(*) > 1;
```

If this returns rows, compare each stored hash with the actual file and identify the authoritative release before resolving the duplicates. The migration refuses ambiguous data and never picks a winner or deletes history automatically.

New uploads store immutable files named by SHA-256 in the channel directory. Different versions may share a file. A repeated channel/version returns HTTP 409. Existing paths continue to work. A crash before database commit may leave an unreferenced file. A later upload with the same digest verifies and reuses it. Check all database references before cleaning up files.

An ESP image is rejected with HTTP 400 if the version in its application descriptor differs from the published version. Other file types are not checked.

Deploy the server before the new device builds. Request metadata from `/{project}/{channel}/latest`, then use `GET /releases/{id}` with `Accept: application/octet-stream` to download that exact version. The same ID route still returns JSON for metadata clients. Preserve the Accept header in any proxy and cache configuration.
