# Contributing to Tokscale

Thanks for your interest in improving Tokscale. This guide covers the development workflow and the most common contribution — adding support for a new AI coding client. For commit-message and pull-request conventions, see [`AGENTS.md`](./AGENTS.md).

## Licensing and the CLA

- The CLI and core library (`crates/`) are under the [MIT License](./LICENSE). The web app (`packages/frontend`) is under the GNU AGPL v3.0; see [`packages/frontend/LICENSING.md`](./packages/frontend/LICENSING.md).
- Pull requests that change `packages/frontend` need a one-time signature of the [Contributor License Agreement](./CLA.md). The CLA check comments on your pull request with instructions. A new client integration changes the frontend, so it needs the signature too. Post the exact signing sentence as the whole comment, without quotes or extra text. The check also runs on signing comments and `recheck`, but never requests a CLA for changes outside the frontend. Maintainers must complete the [branch and JSON storage setup](./docs/cla-setup.md) before enabling it.
- Do not include code or data that you cannot license under these terms.

## Development setup

Tokscale is a Cargo workspace (the `tokscale` CLI and its core library) plus a Next.js web frontend.

Prerequisites: a stable Rust toolchain (`rustup` recommended) and [Bun](https://bun.sh) for the frontend and package scripts. Alternatively, Docker or Podman (with `docker compose` / `podman compose`) can substitute for both — the repo ships a `Makefile` that builds and runs everything in containers.

| Task | `make` target | Raw command |
| --- | --- | --- |
| Format check | `make fmt/rs/check` | `cargo fmt --all -- --check` |
| Lint (must pass with **no** warnings) | `make lint/rs` | `cargo clippy --locked --workspace --all-features -- -D warnings` |
| Rust tests | `make test/rs` | `cargo test --workspace --all-features` |
| Build the CLI | `make build/cli` | `cargo build --release -p tokscale-cli` |
| Frontend dev server | `make dev/frontend` | `bun run dev:frontend` |
| Frontend tests (all) | `make test/frontend` | `bun run --cwd packages/frontend test` |
| Frontend type check | `make typecheck` | `bun run --cwd packages/frontend typecheck` |
| Build container image | `make docker/build` | `docker/podman build --build-arg DATABASE_URL=postgresql://tokscale:tokscale@localhost:5432/tokscale -t tokscale:latest .` |
| Start full stack (DB + web) | `make up` | `docker/podman compose up -d` |
| Launch TUI in a container | `make tui` | `docker/podman compose --profile tui run --rm tui` |

Run `make help` for the full target list.

CI routes changes to the smallest relevant checks: Rust format, Clippy, and tests; release-script validation; frontend tests and migration replay; package launcher smoke tests; Python bridge tests; and separate self-hosted frontend/TUI container builds. A clean local `cargo fmt`, `cargo clippy`, and `cargo test` is the baseline for a reviewable Rust PR.

## Repository layout

| Path | Contents |
| --- | --- |
| `crates/tokscale-core` | Client registry, per-client session parsers, scanner, aggregation, and cache |
| `crates/tokscale-cli` | CLI entrypoint, argument parsing, and the terminal UI |
| `packages/frontend` | Next.js web app: public profiles, the submission API, and the frontend client registry |
| `.github/assets` | Client logos, served to the frontend over the GitHub raw CDN |

## Adding a new client integration

A "client" is one AI coding tool whose local session logs Tokscale scans, parses, and reports (Claude Code, Codex, Cursor, and so on). A complete integration spans three areas — the Rust core, the CLI, and the web frontend — and the frontend half is required even though the Rust build passes without it. The single most common mistake is registering a client only in Rust: the CLI then scans and submits usage for it, but the server rejects every submission that includes it. See [Registry enforcement](#registry-enforcement) for why.

Work through the checklist in order.

### 1. Register the client (Rust core)

Add an entry to the `define_clients!` invocation in `crates/tokscale-core/src/clients.rs`. Indices must be sequential — use the next unused number (a compile-time assertion enforces this):

```rust
Pi = 8 => {
    id: "pi",                       // stable id used everywhere: CLI flag, submit payload, frontend
    root: PathRoot::Home,           // base directory the relative path resolves against
    relative: ".pi/agent/sessions", // where the client stores its session logs
    pattern: "*.jsonl",             // glob for session files under that directory
    headless: false,                // supports headless / subprocess capture
    parse_local: true,              // parse files locally (vs. remote-only)
    submit_default: true            // included in `tokscale submit` by default
},
```

The `id` string is the contract that ties every other layer together. Choose it once and reuse it verbatim.

### 2. Write the parser (Rust core)

Add `crates/tokscale-core/src/sessions/<client>.rs` with a function that returns `Vec<UnifiedMessage>`, and register the module in `crates/tokscale-core/src/sessions/mod.rs` with `pub mod <client>;`. Model it on an existing parser of the same shape — JSONL (`pi.rs`), SQLite (`opencode.rs`), or NDJSON (`devin.rs`). Parse defensively: skip malformed rows instead of panicking, and clamp token counts to non-negative values.

### 3. Wire discovery and dispatch (Rust core)

Discover the client's session files in `crates/tokscale-core/src/scanner.rs` (follow the pattern used by a similar client), then dispatch parsing inside `parse_all_messages_*` in `crates/tokscale-core/src/lib.rs`, passing the client identity so cache entries record their owner:

```rust
load_or_parse_source(
    message_cache::CacheIdentity::for_client(ClientId::MyClient),
    path,
    &source_cache,
    pricing,
    sessions::myclient::parse_myclient_file,
);
```

Neither step is compile-enforced: a client that is registered but not wired here builds cleanly and silently produces no data.

### 4. Wire the CLI

In `crates/tokscale-cli/src/main.rs`, add the `ClientFilter` variant and its two mappings — the `id` string and the `ClientId` it resolves to — so `--client <id>` works. In `crates/tokscale-cli/src/tui/client_ui.rs`, add a `ClientUi { display_name, hotkey }` entry with an unused `hotkey`. `CLIENT_UI` is a fixed-size array (`[ClientUi; ClientId::COUNT]`), so the build fails until it has exactly one entry per client.

### 5. Register the client on the web frontend (required)

Run `python3 scripts/generate-client-registry.py` (Python 3.10 or later) from the repository root after updating `clients.rs`. Commit the resulting `packages/frontend/src/lib/clients.generated.ts` change; do not edit that file by hand. Its `SUPPORTED_CLIENT_TYPES` list gates `POST /api/submit`: a submission containing an unrecognized client ID is rejected in full.

In `packages/frontend/src/lib/constants.ts`, add the `id` to `SOURCE_DISPLAY_NAMES` (human-readable name), `SOURCE_LOGOS` (logo URL; see step 6), and `SOURCE_COLORS` (a chart color that reads well in both light and dark themes). Each is a `Record<ClientType, …>`, so TypeScript reports missing entries once you regenerate the list.

Frontend CI runs when `clients.rs` changes. It checks that the generated list is up to date and verifies that each Rust client ID passes submission validation and has a display name, logo, and color.

### 6. Add the logo asset

Add `.github/assets/client-<id>.png` (or `.jpg`) and reference it from `SOURCE_LOGOS`:

```ts
"<id>": `${GITHUB_CDN_BASE}/client-<id>.png`,
```

`SOURCE_LOGOS` may point at an external URL instead, but any `GITHUB_CDN_BASE` reference must resolve to a file that exists in `.github/assets` on `main`, or the frontend renders a broken image. CLI and desktop variants of the same product may share a single asset (as `antigravity` and `antigravity-cli` do).

The frontend registry contract test checks every GitHub CDN logo against the checked-in asset directory. It is triggered by `.github/assets/**` changes as well as frontend changes.

### 7. Update user-facing documentation

Add the client to the supported-client overview and feature list in `README.md`, plus the data-location matrix when a platform-specific path matters. Mirror those user-facing updates in the maintained localized READMEs (`README.ko.md`, `README.ja.md`, and `README.zh-cn.md`).

### Registry enforcement

Some registries fail the build when they are incomplete; others fail silently at runtime. Know which is which:

| Registry / step | Enforced by | If omitted |
| --- | --- | --- |
| `define_clients!` sequential index | Rust compile-time assertion | Build fails |
| `CLIENT_UI` array | Rust fixed-size array | Build fails |
| `SOURCE_DISPLAY_NAMES` / `SOURCE_LOGOS` / `SOURCE_COLORS` | TypeScript `Record<ClientType>` + frontend registry contract test | Type check or CI test fails |
| **`SUPPORTED_CLIENT_TYPES`** | **Generated registry check and frontend registry contract test, triggered by Rust registry changes** | **CI fails before a server-rejected client ships** |
| Scanner + `lib.rs` dispatch | Nothing | Client is defined but scans and reports no data |
| Logo asset file | Frontend registry contract test, triggered by asset changes | CI fails for a missing GitHub CDN asset |

The scanner/dispatch row is the remaining silent integration gap. Verify it by hand.

### Verifying the integration

1. Run `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-features -- -D warnings`, and `cargo test --workspace --all-features`.
2. Add a parser unit test with a small fixture in the client's real log format.
3. Run `tokscale --no-spinner --client <id>` against real local data and confirm the message and token counts look right.
4. Run `bun run --cwd packages/frontend test -- __tests__/lib/clientRegistry.test.ts` and `bun run --cwd packages/frontend typecheck`.
5. Update the supported-client and data-location documentation, including maintained translations.

## Commit messages and pull requests

Tokscale uses [Conventional Commits](https://www.conventionalcommits.org), and a PR title becomes its squash-merge commit message. The full rules — allowed types, atomic-commit guidance, and title restrictions — live in [`AGENTS.md`](./AGENTS.md). In short: a new client is a `feat` (for example, `feat(clients): add <Name> session parsing`), and titles should describe the change, not internal review or process labels.
