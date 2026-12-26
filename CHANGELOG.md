# Changelog

## 1.2.2

- Automatically starts every registered server when BlockHarbor launches; individual launch failures are logged without preventing the panel from starting.
- Expanded the server file manager with multi-file uploads (up to 512 MiB per file), binary downloads, and file/folder renaming.
- File operations reject path traversal and symbolic-link targets, avoid overwriting existing uploads or rename destinations, and record upload/rename actions in the audit log.

## 1.2.1

- Fixed the dashboard reporting an outdated application version: the release package version is now set to `1.2.1`, which is embedded into the binary at compile time and returned by the dashboard API.
- Added a release-workflow guard that fails when the pushed version tag does not match `Cargo.toml`, preventing mislabeled binaries from being published.


## 1.1.0 (development)

- Added Pumpkin Market search, WASM plugin installation, install tracking and update checks for Pumpkin servers.
- Added official-release downloaders for Pumpkin, Soulshale, Temper, Coral and FerrumC on supported Linux architectures and Minecraft versions.
- Added SHA-256 verification when upstream GitHub release metadata supplies an asset digest.
- Added Update Center for server software updates, BlockHarbor release checks and staged panel updates.
- Server software updates require stopped servers and create a backup before replacing the executable or server JAR.
- Added release and CI GitHub Actions workflows.
- Documented why Horizon is excluded from the dedicated-server selector (its repository publishes launcher builds).
