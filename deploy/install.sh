#!/bin/sh
# BlockHarbor cross-distro Linux installer.
# Supports systemd, OpenRC, runit, dinit and SysV-compatible init systems.
set -eu

PREFIX=/usr/local
BIN_DEST="$PREFIX/bin/blockharbor"
LIBEXEC="$PREFIX/libexec/blockharbor-start"
DATA_DIR=/var/lib/blockharbor/data
SERVICE_USER=blockharbor
SERVICE_GROUP=blockharbor
ENV_DIR=/etc/blockharbor
ENV_FILE="$ENV_DIR/panel.env"

say() { printf '%s\n' "$*"; }
die() { say "ERROR: $*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || die "Run this installer as root (for example: sudo sh deploy/install.sh)."

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
PROJECT_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
BIN_SOURCE=${1:-"$PROJECT_DIR/target/release/blockharbor"}
[ -f "$BIN_SOURCE" ] || die "Compiled binary not found: $BIN_SOURCE. Build it first with cargo build --release."
[ -x "$BIN_SOURCE" ] || die "Binary is not executable: $BIN_SOURCE"

# Create a dedicated system group and user, compatible with common Linux account tools.
if ! (getent group "$SERVICE_GROUP" >/dev/null 2>&1 || grep -q "^$SERVICE_GROUP:" /etc/group 2>/dev/null); then
  if command -v groupadd >/dev/null 2>&1; then
    groupadd --system "$SERVICE_GROUP"
  elif command -v addgroup >/dev/null 2>&1; then
    addgroup -S "$SERVICE_GROUP" 2>/dev/null || addgroup "$SERVICE_GROUP"
  else
    die "Cannot create service group $SERVICE_GROUP."
  fi
fi

if ! id "$SERVICE_USER" >/dev/null 2>&1; then
  NOLOGIN=$(command -v nologin 2>/dev/null || true)
  [ -n "$NOLOGIN" ] || NOLOGIN=/sbin/nologin
  if command -v useradd >/dev/null 2>&1; then
    useradd --system --gid "$SERVICE_GROUP" --home-dir /var/lib/blockharbor --no-create-home --shell "$NOLOGIN" "$SERVICE_USER"
  elif command -v adduser >/dev/null 2>&1; then
    adduser -S -D -H -h /var/lib/blockharbor -s "$NOLOGIN" -G "$SERVICE_GROUP" "$SERVICE_USER"
  else
    die "Could not create the $SERVICE_USER service account."
  fi
elif command -v usermod >/dev/null 2>&1; then
  usermod -g "$SERVICE_GROUP" "$SERVICE_USER"
fi

install -d -m 0755 "$PREFIX/bin" "$PREFIX/libexec" "$ENV_DIR"
install -d -m 0750 -o "$SERVICE_USER" -g "$SERVICE_GROUP" /var/lib/blockharbor "$DATA_DIR" "$DATA_DIR/servers" "$DATA_DIR/backups" "$DATA_DIR/imports"
install -m 0755 "$BIN_SOURCE" "$BIN_DEST"

cat > "$LIBEXEC" <<'RUN'
#!/bin/sh
set -a
. /etc/blockharbor/panel.env
set +a
cd /var/lib/blockharbor
exec /usr/local/bin/blockharbor
RUN
chmod 0755 "$LIBEXEC"
chown root:root "$LIBEXEC" "$BIN_DEST"

if [ ! -f "$ENV_FILE" ]; then
  umask 077
  cat > "$ENV_FILE" <<ENV
# BlockHarbor service configuration. Readable by root and the dedicated service group.
PANEL_BIND=127.0.0.1:8787
PANEL_DATA_DIR=$DATA_DIR
PANEL_IMPORT_ROOTS=$DATA_DIR/imports
PANEL_COOKIE_SECURE=false
RUST_LOG=info,tower_http=info
# Optional: set a maintainer contact URL/email for upstream API User-Agent identification.
# PANEL_CONTACT=https://your-project.example
# Optional: set your own CurseForge API key here, or add it in Settings.
# CURSEFORGE_API_KEY=
# Optional: enable paid/private Pumpkin Market plugins with a market access token.
# PUMPKIN_MARKET_TOKEN=
# Optional: read private BlockHarbor GitHub releases for the in-panel updater.
# BLOCKHARBOR_GITHUB_TOKEN=
ENV
  chmod 0640 "$ENV_FILE"
  chown root:"$SERVICE_GROUP" "$ENV_FILE"
else
  say "Keeping existing $ENV_FILE"
fi
chmod 0640 "$ENV_FILE"
chown root:"$SERVICE_GROUP" "$ENV_FILE"

# Ensure the service account owns mutable server state, never the application binary.
chown -R "$SERVICE_USER:$SERVICE_GROUP" /var/lib/blockharbor "$DATA_DIR"

if [ -r /proc/1/comm ]; then
  INIT_NAME=$(cat /proc/1/comm 2>/dev/null | tr -d '[:space:]' || true)
else
  INIT_NAME=$(ps -p 1 -o comm= 2>/dev/null | tr -d '[:space:]' || true)
fi

install_systemd() {
  cat > /etc/systemd/system/blockharbor.service <<'UNIT'
[Unit]
Description=BlockHarbor Minecraft Server Panel
After=network.target
Wants=network.target

[Service]
Type=simple
User=blockharbor
Group=blockharbor
EnvironmentFile=/etc/blockharbor/panel.env
WorkingDirectory=/var/lib/blockharbor
ExecStart=/usr/local/libexec/blockharbor-start
Restart=on-failure
RestartSec=3
UMask=0027
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=read-only
ProtectSystem=strict
ReadWritePaths=/var/lib/blockharbor
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
LockPersonality=true
RestrictSUIDSGID=true

[Install]
WantedBy=multi-user.target
UNIT
  systemctl daemon-reload
  systemctl enable --now blockharbor.service
  say "Installed and started the systemd service."
}

install_openrc() {
  cat > /etc/init.d/blockharbor <<'OPENRC'
#!/sbin/openrc-run
description="BlockHarbor Minecraft Server Panel"
command="/usr/local/libexec/blockharbor-start"
command_user="blockharbor:blockharbor"
command_background=true
pidfile="/run/blockharbor.pid"
depend() { need net; }
OPENRC
  chmod 0755 /etc/init.d/blockharbor
  rc-update add blockharbor default
  rc-service blockharbor start
  say "Installed and started the OpenRC service."
}

install_runit() {
  command -v chpst >/dev/null 2>&1 || die "runit was detected but chpst is missing. Install runit and retry."
  install -d -m 0755 /etc/sv/blockharbor
  cat > /etc/sv/blockharbor/run <<'RUNIT'
#!/bin/sh
exec chpst -u blockharbor:blockharbor /usr/local/libexec/blockharbor-start
RUNIT
  chmod 0755 /etc/sv/blockharbor/run
  if [ ! -e /var/service/blockharbor ]; then ln -s /etc/sv/blockharbor /var/service/blockharbor; fi
  say "Installed the runit service in /var/service/blockharbor."
}

install_dinit() {
  command -v dinitctl >/dev/null 2>&1 || die "dinit was detected but dinitctl is missing."
  install -d -m 0755 /etc/dinit.d
  cat > /etc/dinit.d/blockharbor <<'DINIT'
type = process
command = /usr/local/libexec/blockharbor-start
working-dir = /var/lib/blockharbor
run-as = blockharbor
restart = true
DINIT
  dinitctl enable blockharbor || true
  dinitctl start blockharbor || true
  say "Installed the dinit service."
}

install_sysv() {
  cat > /etc/init.d/blockharbor <<'SYSV'
#!/bin/sh
### BEGIN INIT INFO
# Provides:          blockharbor
# Required-Start:    $network
# Required-Stop:     $network
# Default-Start:     2 3 4 5
# Default-Stop:      0 1 6
# Short-Description: BlockHarbor Minecraft server panel
### END INIT INFO
PIDFILE=/run/blockharbor.pid
case "${1:-}" in
  start)
    if command -v start-stop-daemon >/dev/null 2>&1; then
      start-stop-daemon --start --background --make-pidfile --pidfile "$PIDFILE" --chuid blockharbor:blockharbor --startas /usr/local/libexec/blockharbor-start
    else
      echo "This SysV init needs start-stop-daemon to manage the service safely." >&2
      exit 1
    fi
    ;;
  stop)
    if command -v start-stop-daemon >/dev/null 2>&1; then
      start-stop-daemon --stop --retry TERM/20/KILL/5 --pidfile "$PIDFILE" --remove-pidfile
    else
      echo "start-stop-daemon is required to stop BlockHarbor." >&2
      exit 1
    fi
    ;;
  restart) "$0" stop; "$0" start ;;
  status)
    if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then echo "BlockHarbor is running"; else echo "BlockHarbor is stopped"; exit 3; fi
    ;;
  *) echo "Usage: $0 {start|stop|restart|status}"; exit 2 ;;
esac
SYSV
  chmod 0755 /etc/init.d/blockharbor
  if command -v update-rc.d >/dev/null 2>&1; then update-rc.d blockharbor defaults
  elif command -v chkconfig >/dev/null 2>&1; then chkconfig --add blockharbor
  fi
  /etc/init.d/blockharbor start
  say "Installed and started the SysV-compatible service."
}

case "$INIT_NAME" in
  systemd) command -v systemctl >/dev/null 2>&1 || die "systemd PID 1 detected but systemctl is missing."; install_systemd ;;
  openrc|openrc-init) install_openrc ;;
  runit|runsvdir) install_runit ;;
  dinit) install_dinit ;;
  *)
    if command -v rc-update >/dev/null 2>&1 && command -v openrc-run >/dev/null 2>&1; then install_openrc
    elif command -v dinitctl >/dev/null 2>&1; then install_dinit
    elif command -v sv >/dev/null 2>&1 && [ -d /var/service ]; then install_runit
    elif [ -d /etc/init.d ] && command -v start-stop-daemon >/dev/null 2>&1; then install_sysv
    else
      say "Binary and service account installed, but this init system was not recognized: ${INIT_NAME:-unknown}."
      say "The service launcher is $LIBEXEC. Add it to your init's service/supervision configuration."
      exit 2
    fi
    ;;
esac

say ""
say "BlockHarbor is installed."
say "Local dashboard: http://127.0.0.1:8787"
say "On first visit, create the administrator account (minimum 12-character password)."
say "Configuration: $ENV_FILE"
say "Data: $DATA_DIR"
say "The panel binds to localhost by default. Use a trusted HTTPS reverse proxy or VPN for remote access."
say "To import server folders, edit PANEL_IMPORT_ROOTS in $ENV_FILE and grant the service account read access."
