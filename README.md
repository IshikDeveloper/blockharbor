# BlockHarbor

A self-hosted Minecraft server control panel written in Rust. BlockHarbor runs server processes directly on Linux; it does not require Docker or Kubernetes. This release is designed for **one Linux machine**. It does not include remote nodes or per-server cgroup resource quotas.

**Version: 1.2.2 — single-machine feature release candidate.** This release adds version-aware server installation for popular Java server software, Modrinth and CurseForge integrations, local user accounts, stronger browser-session protections, audit events, live performance telemetry and a cross-distro service installer. This release adds BlockHarbor Doctor, detailed Java/EULA/startup diagnostics, and a backup inventory with streamed downloads. Authentication is implemented with Axum 0.8 stateful extractor middleware rather than async Request middleware. This source package still requires a full Rust build/test run and deployment security review before it should be treated as production-ready. Back up worlds and test with disposable servers first.

## Features

### Server management

- Responsive dashboard with Catppuccin Mocha, Nord and plain-dark themes, selected at first login.
- Account-based login with first-run administrator setup, additional member/admin accounts and password changes.
- Start, graceful stop, restart, process status, uptime and live stdout/stderr console.
- Bored2Join tools for common player moderation, permissions and world commands without joining the game.
- Scoped file browser with a Monaco code editor, automatic language detection, minimap, bracket-pair coloring and word-wrap controls; UTF-8 text files up to 1 MiB.
- On-demand `.tar.gz` backups (the server must be stopped for a consistent archive), backup inventory and streamed backup downloads.
- Copy-based Crafty/other-folder import; source files are not deleted or modified.

### Version-aware server creation

Choose a Minecraft release in the selector. BlockHarbor looks up the newest stable/build release compatible with that game version and fetches it when you create the server. It currently supports automatic downloads for:

- Paper and Folia — newest stable PaperMC build for the selected Minecraft release.
- Purpur — latest published build for the selected release.
- Fabric — current stable loader and installer for the selected release.
- Quilt — latest published loader and installer for the selected release.
- Forge — latest promotion, falling back to recommended, for the selected release.
- NeoForge — newest matching published installer for the selected release.

If a software project has no compatible build for the selected Minecraft release, BlockHarbor reports that instead of silently choosing a different game version. Vanilla remains visible but disabled in the UI.

Rust-native projects are listed separately. Pumpkin is featured; the other entries from the current Days Since Last Rust Minecraft Server timeline are grouped as experimental/community projects. The catalogue includes Calcite, BeichenMC, Soulshale, gritmc, Coral, Infrarust, Temper, Spinel, Steel MC, PicoLimbo, KittyMC, Oxide, PKMC, FerrumC, Hyperion, Cactus, Valence, Bamboo, MCHPRS and Feather. Their packaging and setup requirements are not standardized, so this release keeps projects without a verified downloader on the explicit upload/manual setup path. Some entries are specialised or framework-like rather than drop-in survival replacements. Horizon is a launcher project rather than a dedicated server, so it is intentionally not offered as server software. Check each project's current documentation before using it. The list is a catalogue snapshot, not a certification that every project is actively maintained or suitable for a production world. See the [timeline](https://dayssincelastrustmcserver.com/) for discovery and use each project's official repository for current releases.

### Mods and plugins

- Search and install from Modrinth.
- Search and install from CurseForge, including file selection and update checks.
- Filter searches using the selected Minecraft version and loader where supported.
- Update checks cover packages installed through BlockHarbor and tracked in its per-server manifests. They do not track JARs copied manually into `mods/` or `plugins/`.

**CurseForge requires your own API key.** BlockHarbor does not ship a shared key. Add the key as an administrator under Settings → Integrations. The key is stored in `providers.json` with owner-only (`0600`) permissions on Unix; it is not encrypted at rest. Protect the host and its backups accordingly. Modrinth search does not require an API key.

### BlockHarbor Doctor

- Read-only panel and host checks for data-directory writability, backup storage, credential-file permissions, bind-address exposure, server directories, backup age, host CPU and available RAM.
- Per-server checks include process CPU/RAM, TPS/MSPT when observed, JVM version against Mojang metadata, heap limits, inconsistent `-Xms`/`-Xmx`, missing startup JARs, EULA acceptance, online-mode, view/simulation distance and plugin/mod JAR counts.
- Doctor never applies changes or restarts servers. Its recommendations are advisory; review a suggested change and make a backup before applying it.

### Optimization and diagnostics

- BlockHarbor Allocate samples Linux process RSS about every two seconds. When a Java server exits, it calculates `observed peak RSS + 512 MiB` and adjusts the next launch's `-Xmx`, capped by a host-memory safety budget. It cannot resize a running JVM. RSS is not identical to Java heap use; short peaks between samples may be missed. Native Rust servers do not use JVM heap allocation.
- Host and per-process CPU/RAM sampling, TPS/MSPT readings when exposed by the server console, and lag-warning counts.
- Read-only health checks for heap budget, Java runtime recommendation, online-mode, view distance, simulation distance, G1GC flags and plugin/mod JAR inventory.
- Optimization controls for view distance, simulation distance and conservative G1GC flags.
- Spark profiler and health-report shortcuts, plus Paper mob-cap and chunk-information commands. Spark/diagnostic commands are sent to the selected server console; the actual report is produced by the server software/plugin and may not be available on non-Paper servers.

These tools help diagnose performance; they do not promise a specific TPS or automatically rewrite arbitrary plugin/mod settings. Profile the live bottleneck before making gameplay-affecting changes.

## Build and run locally

### Arch Linux / CachyOS

```sh
sudo pacman -S --needed base-devel rust openssl
cargo check
cargo test
cargo build --release
```

Run the full local release-check script (requires `cargo`, `rustfmt`, `clippy`, and optionally Node.js):

```sh
sh scripts/verify-release.sh
```

Run in a local test directory:

```fish
mkdir -p ./bh-data/servers ./bh-data/backups
set -gx PANEL_DATA_DIR "$PWD/bh-data"
set -gx PANEL_IMPORT_ROOTS "$HOME"
cargo run --release
```

Open `http://127.0.0.1:8787`. On first visit, create the first administrator account using a unique password of at least 12 characters, then choose a theme. There is no shared default password or bearer token.

Java is expected to be installed already. The creation form uses `java` by default; set a different Java executable in the form if needed. The EULA confirmation is required for both Java and native Rust server uploads.

## Install as a Linux service

Build the release binary on the target machine when possible (this avoids glibc compatibility problems between distros), then run:

```sh
cargo build --release
sudo sh deploy/install.sh
```

The installer creates a dedicated `blockharbor` service account, installs the binary to `/usr/local/bin`, stores data in `/var/lib/blockharbor/data`, and detects common Linux init systems: systemd, OpenRC, runit, dinit and SysV-compatible init with `start-stop-daemon`. Unsupported init systems receive the service launcher path so an operator can add a native service definition. This is broad Linux init support, not a guarantee for every custom init/distro combination.

The service listens on `127.0.0.1:8787` by default. Complete first-run administrator setup locally before making it accessible from another machine. For remote access, use a private VPN or a carefully configured TLS reverse proxy. Set `PANEL_COOKIE_SECURE=true` in `/etc/blockharbor/panel.env` when HTTPS is correctly terminated in front of the panel, then restart the service. Do not bind it directly to the public Internet as-is.

For PaperMC metadata requests, set `PANEL_CONTACT` in `/etc/blockharbor/panel.env` to a maintainer URL or email address before wide distribution. The installer intentionally does not invent a project contact value.

### Service commands

- systemd: `sudo systemctl status blockharbor` / `sudo systemctl restart blockharbor`
- OpenRC: `sudo rc-service blockharbor status` / `sudo rc-service blockharbor restart`
- runit: service directory is `/etc/sv/blockharbor` and is linked into `/var/service`.
- dinit: `sudo dinitctl status blockharbor` / `sudo dinitctl restart blockharbor`
- SysV-compatible: `sudo /etc/init.d/blockharbor status` / `sudo /etc/init.d/blockharbor restart`

## Security model and limitations

- The panel binds to loopback by default.
- Passwords are hashed with Argon2id. Session IDs are random, HttpOnly and SameSite=Strict; sessions expire after 12 hours and are cleared on restart. Set `PANEL_COOKIE_SECURE=true` behind HTTPS.
- Mutating authenticated requests require a same-origin `Origin` and per-session CSRF token. Initial setup and sign-in also require a same-origin request.
- Login attempts are rate-limited per peer IP; authenticated mutations are rate-limited per account.
- Security response headers include a restrictive Content Security Policy, frame denial, MIME sniffing protection and no-referrer policy.
- Admin audit events are stored in `audit.jsonl`, rotated at roughly 5 MiB, and protected with owner-only permissions on Unix. Command contents are not logged.
- Panel file APIs confine browsing and editing to each registered server folder, reject path traversal, avoid following symlinks in directory listings and refuse edits through symlinks.
- The file manager loads pinned Monaco Editor 0.52.2 assets from jsDelivr on demand when a file is opened. If the CDN is unavailable, it falls back to the basic text editor.
- The system service runs under a dedicated unprivileged account with service-level filesystem/kernel hardening under systemd. Server processes are children of that service account; this is **not per-server OS sandboxing**. Treat downloaded plugins, mods and server binaries as executable code from third parties.
- All panel accounts currently share access to the one-machine server workspace. Account roles gate administrator settings, user management and provider credentials; they are not per-server tenancy/ownership.
- The CurseForge API key is owner-readable but not encrypted at rest. Protect the host and backups.
- This 1.2.2 source release has not yet been independently security-audited or compiled in the packaging environment. Do not expose it directly to the public Internet. Before production use, run `cargo check`, `cargo test`, `cargo clippy`, audit dependencies, test all supported init systems, validate backup restore procedures and complete a threat-model/security review.

## Crafty migration

1. Stop the Minecraft server in Crafty and create a separate backup first.
2. Identify the actual server root containing `server.properties` and/or the top-level server JAR. Crafty may store each instance in an ID-named subfolder.
3. Ensure the BlockHarbor service account can read that folder and include its parent in `PANEL_IMPORT_ROOTS` in `/etc/blockharbor/panel.env`.
4. Use **Import & migrate** to copy the server. Review Java and startup arguments before starting it.
5. Keep Crafty and the original files until the imported server has started, been checked and received a fresh backup.

The importer copies server data. It does not transfer Crafty accounts, schedules, webhooks, access-control policies or Crafty's internal database.

## Data layout

```text
<panel-data-dir>/
├── panel.json
├── users.json
├── providers.json
├── audit.jsonl
├── servers/<uuid>/
└── backups/<uuid>/
```

## Upstream documentation

- [PaperMC Downloads Service](https://docs.papermc.io/misc/downloads-service/)
- [Purpur API](https://purpurmc.org/docs/API/)
- [Fabric Meta API](https://meta.fabricmc.net/)
- [Quilt Meta API](https://meta.quiltmc.org/)
- [Forge downloads](https://files.minecraftforge.net/)
- [NeoForge](https://neoforged.net/)
- [Modrinth API](https://docs.modrinth.com/api/)
- [CurseForge API](https://docs.curseforge.com/)
- [Paper profiling](https://docs.papermc.io/paper/profiling/)
- [Paper commands](https://docs.papermc.io/paper/reference/commands/)




## BlockHarbor 1.2 development features

- **Pumpkin Market** is available only when a Pumpkin server is selected. It installs `.wasm` plugins from the official Marketplace API into `plugins/`, tracks installed plugin IDs and checks Marketplace update metadata. BlockHarbor downloads `.wasm` files from the official Marketplace API and does not bypass Pumpkin's plugin verification mechanisms. Free plugins work without credentials. Paid/private plugins can use `PUMPKIN_MARKET_TOKEN` in `/etc/blockharbor/panel.env`.
- **Rust-native automatic installers** are currently configured for Pumpkin (version-range matched releases), Soulshale (26.4.1 beta), Temper (26.2), Coral (1.8.9), FerrumC (1.21.8; legacy/unmaintained) . Linux x86_64/aarch64 support depends on each upstream project's published assets. Other Rust projects remain upload/manual until their official release format and target compatibility can be verified.
- **Update Center** checks registered server software against upstream releases, updates supported stopped servers after creating an automatic backup, and links to per-server mod/plugin updates. Forge/NeoForge and Quilt launcher-layout updates remain manual.
- **BlockHarbor self-updates** read the latest release from this private repository. Set `BLOCKHARBOR_GITHUB_TOKEN` in the service environment to a token with read access to this repository's releases. Staging verifies GitHub's SHA-256 asset digest and prints an install command; stop the panel before running it.

### Update workflow

Create a version tag such as `v1.2.2` and push it. `.github/workflows/release.yml` builds Linux x86_64 and aarch64 archives and publishes a GitHub Release. The workflow does not publish automatically from ordinary branch pushes.

### Important native-server notes

- Pumpkin plugins are WebAssembly `.wasm` files, not Bukkit `.jar` plugins.
- Horizon is not a dedicated server release; BlockHarbor does not offer it in the server software selector.
- FerrumC is no longer actively maintained upstream; treat it as experimental and do not use it for an exposed production server without reviewing the source and security status.
- Server software updates require the server to be stopped. A pre-update archive is created before the binary/JAR is replaced.


### GitHub Actions permissions

The repository now contains a CI workflow for pushes and pull requests, plus a tag-triggered release workflow. The release workflow publishes `blockharbor-linux-x86_64.tar.gz` and `blockharbor-linux-aarch64.tar.gz` (each with a `.sha256` sidecar). Create and push a tag such as `v1.2.2` after the source is present on `main`; do not tag this development package until CI passes.


- **Soulshale** currently uses the upstream beta release for Minecraft 26.4.1. BlockHarbor deliberately skips the `dev-*` nightly builds and downloads the platform-specific native executable with its published SHA-256 digest.
