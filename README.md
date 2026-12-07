# power-outage-bot

**English** | [Українська](README.uk.md)

Pure-Rust Telegram outage notification bot, Telegram Mini App, and regional schedule
snapshot renderer for Ukrainian electricity outage schedules (DTEK, Oblenergo, and
Power API backends).

## Architecture

The repository is a single Cargo workspace producing three binaries backed by six
focused library crates, shared HTML rendering templates, and a zero-build vanilla JS
Telegram Mini App:

| Component | Path | Responsibility |
| --- | --- | --- |
| Worker daemon & CLI | `apps/dtek-worker` | Telegram bot long-polling, address/channel subscriptions, schedule sync & change detection, AI assistant, operator CLI tools |
| Telegram Mini App API | `apps/dtek-webapp` | Axum HTTP server for address selection, post settings, custom HTML template studio, live preview rendering, and AI template assistant |
| Snapshot generator | `apps/dtek-snapshot` | Headless regional schedule fetcher, PNG renderer, and git data-repo publisher |
| Core domain & auth | `crates/dtek-core` | Configuration loader, schedule models, change diffing, Telegram `initData` and signed launch-token crypto |
| SQLite storage | `crates/dtek-storage` | WAL-mode SQLite stores for subscriptions, resolved schedule history, drafts, grants, and retention |
| Network & Telegram | `crates/dtek-net` | Telegram Bot API client, send gates/queues, Data API client, Mykolaiv/DTEK/OE fetchers, proxy enforcement |
| HTML/PNG renderer | `crates/dtek-render` | Safe HTML/CSS allowlist validator, built-in/custom template renderers, `chrome-headless-shell` CDP pool |
| AI & MCP clients | `crates/dtek-ai` | OpenAI client, Power MCP evidence-backed Q&A assistant, and HTML template studio assistant |
| Bot workflows | `crates/dtek-bot-logic` | Command/FSM handlers, channel publisher, shared Data API address manager, admin panel |
| End-to-end tests | `crates/dtek-integration-tests` | Full-stack integration tests across worker, webapp, renderer, storage, and snapshot pipelines |
| Schedule templates | `templates/html/` | Built-in HTML/CSS/SVG/JS schedule card templates (single-group, all-groups, numeric, Mykolaiv) |
| Mini App frontend | `web/wwwroot/` & `web/tests/` | Telegram Mini App UI (address wizard, post settings, visual/code template studio) and Node test suite |

## Key Features

- **Personal & Channel Subscriptions**: Track specific addresses (city/street/house) or
  all regional queues across 18 Ukrainian regions.
- **Schedule Change Marks**: Visual diff highlights (added/removed/changed half-hour slots)
  and optional current-time indicators rendered consistently in both images and captions.
- **Telegram Mini App & Template Studio**: Interactive address selector, per-subscription
  post settings, visual/code HTML template editor with live PNG preview, strict allowlist
  validation, and optional AI template assistant.
- **Headless Chromium Rendering**: Renders crisp PNG schedule cards via
  `chrome-headless-shell` over CDP without requiring Node or Playwright at runtime.
- **Data API & MCP Integration**: Optional integration with a central Power API service
  for shared subscriptions, change feeds, and MCP-backed schedule Q&A.

## Prerequisites

- **Rust** (`rust-toolchain.toml` pins `1.100.0` with `clippy` and `rustfmt`)
- **Node.js 20+** (only for running the frontend unit tests in `web/tests/`)
- **Chromium / `chrome-headless-shell`** (at runtime for PNG rendering)

## Quickstart

1. Copy the example configuration files and fill in your secrets locally (never commit them):

   ```bash
   cp config/worker.example.json worker.json
   cp config/web.example.json web.json
   ```

2. Build and test the Rust workspace:

   ```bash
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo test --locked --workspace -- --test-threads=2
   cargo build --locked --release --bins
   ```

3. Run the Mini App & template JavaScript test suite:

   ```bash
   node --test web/tests/*.test.cjs
   ```

4. Inspect CLI options and run the services:

   ```bash
   ./target/release/dtek-worker --help
   ./target/release/dtek-webapp --help
   ./target/release/dtek-snapshot --help
   ```

   Start the worker and Mini App using your local config:

   ```bash
   DTEK_CONFIG_FILE=./worker.json ./target/release/dtek-worker
   DTEK_CONFIG_FILE=./web.json ./target/release/dtek-webapp --contentRoot ./web --urls http://127.0.0.1:8091
   ```

## Deployment

Hardened systemd unit templates and environment examples are provided in:

- `config/worker.env.example` & `config/web.env.example`
- `deploy/systemd/dtek-bot.service.example`
- `deploy/systemd/dtek-bot-web.service.example`

## License

Licensed under the **GNU General Public License v3.0 only** (`GPL-3.0-only`).
See [`LICENSE`](./LICENSE) for the full license text.
