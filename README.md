# Rinko Bot V2

Rinko serves amateur satellite status queries through a Rust gRPC backend and an official QQ bot frontend. Use `/q ISS` for one satellite, `/q fm` for a mode, or `/help` for commands and data credits.

Generate local PNG previews with `cargo run --locked -p rinko-backend --example render_preview`. The output is written to `var/previews/`.

## Build and run

Use a recent stable Rust toolchain with edition 2024 support. Run from the repository root.

```sh
cargo test --workspace --locked
cargo build --workspace --release --locked
cp -n config/rinko.example.toml config/rinko.toml
./target/release/rinko-backend
```

The backend defaults to loopback gRPC on port 50051. Configure the QQ credentials and webhook separately before starting `./target/release/rinko-frontend-qq`. Keep credentials out of version control. The [example configuration](config/rinko.example.toml) and [systemd templates](deploy/systemd) describe the two processes.

The example uses `media_upload_mode = "get_media_multipart"`. The frontend retrieves PNGs over gRPC and uploads them to QQ. For URL uploads, set `media_upload_mode = "url"`, enable `[backend.media_http]`, and set `public_base_url` to the public HTTPS address of `/media` served through your reverse proxy. QQ must be able to fetch that URL. If upload fails, users receive a text summary.

## AMSAT synchronization

One backend refreshes the [AMSAT catalog and reports](https://status.amsat.org/api/v1/overview.php) for all users. Queries read the last committed SQLite snapshot in memory. They never trigger upstream requests.

- The catalog is due every six hours. If unavailable, the backend uses cached identities or the curated satellite list.
- By default successful refreshes run 15 minutes apart, measured from the start of each cycle. The minimum interval is 300 seconds. A failed report refresh doubles the delay up to eight times the configured interval.
- Each cycle reads a complete rolling window of 48 hours, following pages of up to 500 reports. Set `report_retention_hours` to change the window. Legacy `cold_start_hours`, `gap_fill_hours` and `incremental_hours` are ignored.
- An incomplete, invalid, empty or entirely unmappable report window leaves the previous snapshot in place. A successful replacement includes late observations and removes superseded reports.
- Check the backend logs for page counts, last successful sync, latest observation and last change to report contents. A ready backend can serve cached data during an upstream outage. After three missed intervals (at least one hour), the gRPC health message and query results warn that the snapshot is stale. This measures synchronization age, independent of when a satellite was last heard.

Satellite status data: AMSAT, https://status.amsat.org

Reports are licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). See [third-party notices](THIRD_PARTY_NOTICES.md) for processing details.

The offline naming tests use only the `name` fields from the [public catalogue](https://status.amsat.org/api/v1/catalog.php). To update the fixture, save the names one per line in `crates/rinko-amsat/tests/fixtures/`, check the count against `meta.count`, and review changes in parsed modes and identities before updating the expected count.

## Private deployment files

The systemd files in `deploy/systemd` are templates. Substitute `@SERVICE_USER@` and `@SERVICE_GROUP@` with the local service account and group. Set `@APP_ROOT@` to the absolute installation directory, without a trailing slash. Remove the `.in` suffix from the rendered unit. Create the writable directories listed in each unit before starting it. Keep rendered units and secrets outside version control.

Two local files under the configured assets directory are optional. Without `satellites.toml`, the backend uses the AMSAT catalog or the existing database. A new installation needs one successful catalog and report sync to serve queries. Without `quotes.toml`, the renderer displays a generic UTC note when there is no news. Keep private copies backed up separately from Git.
