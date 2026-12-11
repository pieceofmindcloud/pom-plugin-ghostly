# POM - Ghostly

POM plugin that brings [Ghostly](https://github.com/MiguelMedeiros/ghostly), the end-to-end encrypted, peer-to-peer messenger with wallets, into the POM with its own web app as the screen, and puts every node of the network in one Ghostly group, without modifying Ghostly.

- **Runtime** (`src/runtime.rs`): a pinned Node.js release, verified by SHA-256, and the Ghostly CLI and web app built on the node from the latest release tag of the original repository (`npm ci`, `npm run build` of both workspaces, the web app with `--base=/api/ui/plugins/ghostly/proxy/web/`, `npm pack`, `npm install -g --prefix`). Every start checks for a newer release.
- **Node member** (`src/chat.rs`): keeps `ghostly daemon` running on the node's own profile, makes its `did:key` identity proof with the node's Ed25519 key, creates the network's community on the principal and joins it everywhere else.
- **Node API** (`src/node_api.rs`): the POM's loopback API for plugins, handed over in `host.configure` as `host_api`: `GET /node`, `GET /peers`, `POST /peer` (this plugin's `peer.<op>` on another node, over the signed peer call) and `POST /sign` (the node key signs only an identity statement for its own `did:key`).
- **Screen** (`ui/src/screens/Ghostly.tsx`): Ghostly's own web app in a frame (`GET /web/…` of the plugin's upstream, `src/upstream.rs`, through the POM proxy), full screen, its profile and wallets in the browser; it reads `GET /state` and opens the app on the network group's join link. It keeps the app in the POM's light or dark theme and colours (`ui/src/screens/ghostlyTheme.ts`). The upstream still signs a `did:key` statement with the node key (`POST /sign`).

- **Phone** (`src/phone.rs`, screen `ui/src/screens/Phone.tsx`): an admin pairs their phone from the window's **Phone** button: a QR code of a new Ghostly chat invite of the node's profile. Once the phone arrived, `ghostly listen --turns --from <its key>` wakes the assistant for each of its messages only.
- **Assistant** (`src/assistant.rs`, `src/mcp.rs`): each message from the phone is answered by a model of the node's gateway (`host.configure.gateway`), which acts through the POM's MCP: one session on the node's `/mcp` with this plugin's own `plugin_tools` key (`host.configure.mcp`) opens every plugin that offers tools, so the model has `<code>.<tool>` of all of them and the `pom.*` built-ins. Destructive tools ask the phone first (Yes and No buttons). Events of the plugins about work the assistant started (`agent.finished`, `run.failed`, ...) reach it as MCP notifications and become new messages on the phone. The answer is formatted for Ghostly (`*bold*`, code blocks, no tables). On a POM that gives this plugin no MCP key the tools come from the node's plugin API (`GET /tools`, `POST /tools/call`), without built-ins or events.
- **MCP tools** (`src/tools.rs`, `tools` in `release/manifest.json`): `ghostly.send_to_phone {text}`, `ghostly.phone_status` and `ghostly.send_group_message {text}`, for the POM Chat, the coding agents and other plugins.

Peer operations the plugin answers: `peer.group_link` (the group and its link) and `peer.whoami` (this node's member key).

See [docs/README.md](docs/README.md) for what happens at start, the requirements and the data layout.

## Build and verify

Requirements: Rust stable, Node.js 20 or newer, and npm.

```sh
cargo test
cargo fmt --check
scripts/build-ui.sh
scripts/build.sh --platform linux-x86_64
scripts/package.sh --platform linux-x86_64 --version 0.1.0
```

Supported package platforms: `linux-x86_64` and `macos-aarch64` (the runtime also supports Linux arm64). The manual `Publish plugin release` workflow attaches the packages and their `pom-plugin-<os>-<arch>.json` manifests to a GitHub release, for POM's **Add from GitHub** flow. A stable release (not a prerelease) is then uploaded to the license server by `scripts/publish-to-license-server.sh`, with the repository secret `POM_RELEASE_TOKEN` (a `release_manager` operator token) and, optionally, `POM_RELEASE_API`.
