# Security policy

BlockHarbor manages executable server software, plugins, mods and world files. Treat it as a privileged administration surface even though its service account is unprivileged.

## Deployment guidance

- Keep `PANEL_BIND=127.0.0.1:8787` unless you have a deliberate private-network/reverse-proxy design.
- Do not expose the panel directly to the public Internet. Put it behind a VPN or a correctly configured HTTPS reverse proxy and firewall.
- Set `PANEL_COOKIE_SECURE=true` only when TLS is correctly terminated before requests reach BlockHarbor.
- Protect `/var/lib/blockharbor`, `/etc/blockharbor/panel.env`, user data, provider credentials and backups.
- Only install plugins/mods/server binaries from projects you trust. They execute code inside the server process.
- Run BlockHarbor as its dedicated unprivileged account; do not run the panel as root.
- Back up server data before updates, migration or optimization changes.

## Reporting

This repository does not currently define a monitored security contact. For private deployments, report issues to the maintainer through the channel where you obtained the source. Do not include passwords, API keys, session cookies or private worlds in reports.

## Release status

The 1.1.0 source release still requires independent security review, dependency auditing, integration testing and production hardening before use on an untrusted network.
