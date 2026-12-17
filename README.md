<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="frontend/static/logo/logo-full-dark.svg">
    <img src="frontend/static/logo/logo-full.svg" alt="OxiNimbus" width="320">
  </picture>
</p>

<h1 align="center">OxiNimbus</h1>

<p align="center">
  A fast self-hosted cloud for files, calendars, contacts and office editing that can serve several organizations from one server.
  OxiNimbus is a fork of <a href="https://github.com/AtalayaLabs/OxiCloud">OxiCloud</a> and keeps its Rust core, standard protocols and light footprint.
</p>

<p align="center">
  <a href="#what-oxinimbus-adds">What OxiNimbus Adds</a>
  ·
  <a href="#quick-start">Quick Start</a>
  ·
  <a href="#supported-clients">Supported Clients</a>
  ·
  <a href="#project-status">Project Status</a>
  ·
  <a href="#credits-and-license">Credits and License</a>
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.93%2B-orange?style=for-the-badge&logo=rust" alt="Rust 1.93+" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg?style=for-the-badge" alt="MIT license" /></a>
</p>

## What OxiNimbus Adds

Everything OxiCloud does, plus:

- **Organizations (multi-tenant mode).** One server serves several organizations, each with its own users, files, shares and jobs, picked by hostname. PostgreSQL row-level security enforces the boundary as well as the application. Off by default, so a single install behaves like OxiCloud. See [multi-tenancy](docs/architecture/multi-tenancy.md).
- **Upgrade in place.** An existing OxiCloud install becomes the default organization, and its files stay where they are. See [the M1 results](docs/plan/multi-tenant-m1-results.md).
- **File versions.** Old versions count toward quota, and the oldest are pruned first. See [file versions](docs/architecture/file-versions.md).
- **Organization quotas and handover.** Deleting a user never deletes their files: a successor takes over their drive, with links and history intact.
- **Public links and upload-only drop folders per organization.** Off until an organization's admin turns them on. See [public links and drops](docs/architecture/public-links-and-drops.md).
- **Resumable uploads and large files.** tus uploads that survive restarts, with defaults that match OpenCloud. See [resumable uploads](docs/architecture/resumable-uploads.md).
- **WebDAV and the Nextcloud desktop client per organization.** App passwords and the Nextcloud login flow only work inside their own organization.

Plan and status of this work: [docs/plan/multi-tenant-m2.md](docs/plan/multi-tenant-m2.md).

> **Internal names are unchanged.** Settings keep the `OXICLOUD_` prefix, and the program is still called `oxicloud`, as are its database and Helm chart. An existing OxiCloud install, its `.env` and its scripts carry over as they are, and upstream fixes keep merging cleanly.

## Quick Start

OxiNimbus doesn't publish Docker images or release binaries yet, so build it from this repository. The guides under [`docs/`](docs/) are inherited from OxiCloud: their Docker image and binary download steps install upstream OxiCloud, which doesn't include the changes above.

### Docker Compose

Requires Docker with Compose v2. The first start compiles the server from source, which takes a while.

```bash
git clone https://github.com/commonblue1914/OxiCloud.git oxinimbus
cd oxinimbus
cp example.env .env

# If users will reach OxiNimbus through a domain or reverse proxy,
# set OXICLOUD_BASE_URL in .env before the first login.
docker compose up -d
```

Open `http://localhost:8086`.

### Run from source

Requires Rust 1.93+ and PostgreSQL (15+ for multi-tenant mode, 13+ otherwise).

```bash
git clone https://github.com/commonblue1914/OxiCloud.git oxinimbus
cd oxinimbus
cp example.env .env

# If PostgreSQL runs on your host instead of Docker, update both
# OXICLOUD_DB_CONNECTION_STRING and DATABASE_URL to use localhost:5432.
cargo run
```

Deployment details: [deployment guide](docs/config/deployment.md) · [example.env](example.env) · [multi-tenant setup](docs/architecture/multi-tenancy.md#switching-it-on)

## What You Get

| Area             | Included                                                                                                               |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Files            | Multi-file upload, folders, inline previews, thumbnails, chunked and resumable uploads, deduplication, versions, trash |
| Organizations    | Separate users, files, shares, quotas and links per organization on one server                                         |
| Sync and clients | WebDAV, CalDAV, CardDAV, Nextcloud desktop client, native OS clients, Thunderbird, DAVx5                               |
| Security         | JWT auth, Argon2id, OIDC/SSO, shared links, quotas, admin/user roles                                                   |
| Integrations     | REST API and WOPI for Collabora or OnlyOffice                                                                          |
| Operations       | Docker Compose, env-driven config, PostgreSQL backend                                                                  |
| Project tooling  | Architecture docs, Helm chart, Nix module                                                                              |

## Supported Clients

OxiNimbus uses standard DAV protocols, so it works with native clients instead of requiring a custom sync stack for basic access.

| Use case                 | URL                          |
| ------------------------ | ---------------------------- |
| Files via WebDAV         | `https://your-host/webdav/`  |
| Calendars via CalDAV     | `https://your-host/caldav/`  |
| Contacts via CardDAV     | `https://your-host/carddav/` |
| Nextcloud desktop client | `https://your-host/`         |

Common clients that work well:

- Nextcloud desktop client
- macOS Finder
- Windows Explorer
- GNOME Files and KDE Dolphin
- Thunderbird
- Apple Calendar and Contacts
- DAVx5 on Android

Client setup guides: [DAV client setup](docs/guide/dav-client-setup.md) · [WebDAV guide](docs/guide/webdav.md) · [CalDAV & CardDAV guide](docs/guide/caldav-carddav.md)

## Project Status

OxiNimbus covers the core self-hosted cloud workflow. Multi-tenant mode is new and experimental.

| Capability              | Status       | Notes                                                                                                                                                                                                                           |
| ----------------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| File storage and web UI | Ready        | Uploads, previews, sharing, versions, trash, and search                                                                                                                                                                         |
| Multiple organizations  | Experimental | Off by default. Search, photos, music, calendars, contacts, office editing and a few other features stay off in this mode until they are proven isolated ([list](docs/architecture/multi-tenancy.md#requests-hostname--tenant)) |
| WebDAV                  | Ready        | Standard file access for desktop and mobile clients                                                                                                                                                                             |
| CalDAV and CardDAV      | Ready        | Single-organization mode only for now                                                                                                                                                                                           |
| OIDC / SSO              | Ready        | Documentation and config examples included                                                                                                                                                                                      |
| WOPI office editing     | Ready        | Works with Collabora or OnlyOffice. Single-organization mode only for now                                                                                                                                                       |
| DAVx5 Android support   | Partial      | File sync works well; calendar and contact behavior is still being refined                                                                                                                                                      |
| End-to-end encryption   | Planned      | Roadmap item                                                                                                                                                                                                                    |

## Testing & Quality

OxiNimbus inherits OxiCloud's **more than 4,500 automated tests**, covering every layer of the stack — Rust unit and integration tests, frontend unit tests, API wire tests, end-to-end browser flows, and WebDAV compliance — and adds its own isolation tests for organizations. The fork has no CI yet: the full suites run locally before each change merges.

**One guiding principle**: every issue a user reports lands with a test once it is fixed. A bug that reached production is proof the test suite missed something; the pin for it ships in the same patch as the fix, in the lowest layer that would have caught it. The test is the deliverable, not the diagnosis.

For the per-layer breakdown, see the [guide overview](docs/guide/index.md#testing).

## Architecture and Deployment

OxiNimbus follows OxiCloud's clean, hexagonal architecture so protocol handlers, business logic, and infrastructure stay separated.

- Backend: Rust + Axum
- Database: PostgreSQL
- Configuration: environment variables
- Default deployment: Docker Compose
- Additional packaging: [Helm chart](charts/oxicloud) and [Nix module](tools/nix/module.nix)

Architecture docs: [internal architecture](docs/architecture/index.md) · [multi-tenancy](docs/architecture/multi-tenancy.md) · [caching architecture](docs/architecture/caching.md) · [database transactions](docs/architecture/database-transactions.md) · [storage safety](docs/architecture/file-system-safety.md)

## Configuration and Integrations

Start with [example.env](example.env). The most important settings are:

- `OXICLOUD_BASE_URL` for reverse proxies, domains, and external access
- `OXICLOUD_DB_CONNECTION_STRING` for PostgreSQL
- `OXICLOUD_MULTI_TENANT` and `OXICLOUD_DEFAULT_TENANT_HOSTNAMES` for multiple organizations
- `OXICLOUD_OIDC_ENABLED` and related settings for SSO
- `OXICLOUD_WOPI_ENABLED` and discovery URL for office editing
- `MIMALLOC_PURGE_DELAY=0` for lower idle RSS in constrained environments

Integration docs: [OIDC setup](docs/config/oidc.md) · [OIDC config examples](docs/config/oidc-config-examples.md) · [WOPI integration](docs/config/wopi.md)

## Documentation

The documentation in [`docs/`](docs/) comes from OxiCloud and still uses that name. It describes the shared base accurately; the pages listed under [What OxiNimbus Adds](#what-oxinimbus-adds) cover the fork's own features.

- Deployment: [docs/config/deployment.md](docs/config/deployment.md)
- Batch operations: [docs/guide/batch-operations.md](docs/guide/batch-operations.md)
- Search: [docs/guide/search.md](docs/guide/search.md)
- Thumbnails and transcoding: [docs/guide/thumbnails-and-transcoding.md](docs/guide/thumbnails-and-transcoding.md)
- Deduplication: [docs/guide/deduplication.md](docs/guide/deduplication.md)

## Development

```bash
cargo fmt --all --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --features dev --lib --bins --tests
```

See [AGENTS.md](AGENTS.md) for the full checks and conventions.

## AI-Assisted Development

OxiNimbus, like OxiCloud, is **co-developed with large language models**. The project treats them as a productivity tool, not an authority: anything that touches **architecture, security, data integrity, or performance** is strictly challenged against first principles — reviewed against the hexagonal boundaries, measured against the 10k-user scale target, benchmarked where it matters, and often rewritten — before it lands. Code suggestions pass the same bar as any human contribution: tests, linters, benchmarks, and reviewer scrutiny.

The regression discipline from the [Testing & Quality](#testing--quality) section applies without exception here: an LLM-authored change that introduces a bug ships its own test the moment the bug is caught, in the same patch as the fix.

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) for community expectations. A fix that also applies to OxiCloud is best sent upstream first.

## Credits and License

OxiNimbus is built on [OxiCloud](https://github.com/AtalayaLabs/OxiCloud) and the work of its [contributors](https://github.com/AtalayaLabs/OxiCloud/graphs/contributors). It is released under the same [MIT license](LICENSE), which keeps OxiCloud's copyright notice.

**OxiCloud** is a trademark of the OxiCloud project. OxiNimbus is an independent fork and is not affiliated with or endorsed by the OxiCloud project. All other trademarks are the property of their respective owners.
