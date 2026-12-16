#!/usr/bin/env bash
# deploy.sh — Baut httpbox und installiert es auf dem Zielserver
# Aufruf: bash deploy.sh [user@host] [ssh-key]
# Beispiel: bash deploy.sh root@172.16.140.33

set -euo pipefail

# ── Konfiguration ────────────────────────────────────────────────────────────
TARGET="${1:-root@172.16.140.33}"
SSH_KEY="${2:-}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ARCHIVE="$SCRIPT_DIR/httpbox-deploy.tar.gz"
STAGE="$SCRIPT_DIR/.stage"

SSH_OPTS="-o StrictHostKeyChecking=no -o ConnectTimeout=15"
if [[ -n "$SSH_KEY" ]]; then
    SSH_OPTS="$SSH_OPTS -i $SSH_KEY"
fi

echo "╔══════════════════════════════════════════════════════╗"
echo "║  httpbox BBS — Remote Deploy                        ║"
echo "║  Ziel: $TARGET"
echo "╚══════════════════════════════════════════════════════╝"
echo ""

# ── 1. Binary bauen ──────────────────────────────────────────────────────────
echo "[1/4] Baue Binary (cargo build --release) ..."
cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml" --target-dir "$SCRIPT_DIR/target"
echo "      OK"

# ── 2. Archiv packen ─────────────────────────────────────────────────────────
echo "[2/4] Packe Deploy-Archiv ..."
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$SCRIPT_DIR/target/release/httpbox"   "$STAGE/httpbox"
cp "$SCRIPT_DIR/install.sh"               "$STAGE/install.sh"
cp "$SCRIPT_DIR/httpbox.service"          "$STAGE/httpbox.service"
cp "$SCRIPT_DIR/apache/httpbox.conf"      "$STAGE/httpbox.conf"
cp -r "$SCRIPT_DIR/templates"             "$STAGE/templates"
tar -czf "$ARCHIVE" -C "$SCRIPT_DIR" --transform 's|\.stage|httpbox-deploy|' .stage
echo "      OK"

# ── 3. Archiv hochladen ──────────────────────────────────────────────────────
echo "[3/4] Übertrage Archiv nach $TARGET ..."
scp $SSH_OPTS "$ARCHIVE" "$TARGET:/tmp/httpbox-deploy.tar.gz"
echo "      OK"

# ── 4. httpbox installieren ──────────────────────────────────────────────────
echo "[4/4] Installiere httpbox ..."
ssh $SSH_OPTS "$TARGET" bash <<'REMOTE'
set -euo pipefail
tar -xzf /tmp/httpbox-deploy.tar.gz -C /tmp/
bash /tmp/httpbox-deploy/install.sh
# Service-Unit nochmals kopieren (install.sh macht das auch, aber sicher ist sicher)
cp /tmp/httpbox-deploy/httpbox.service /etc/systemd/system/httpbox.service
systemctl daemon-reload
systemctl restart httpbox
REMOTE
echo "      OK"

# ── Apache einrichten ────────────────────────────────────────────────────────
echo "      Konfiguriere Apache (httpd) ..."
ssh $SSH_OPTS "$TARGET" bash <<'REMOTE'
set -euo pipefail

CONF_DEST="/etc/httpd/conf/conf.d/httpbox.conf"
cp /tmp/httpbox-deploy/httpbox.conf "$CONF_DEST"
echo "      Config nach $CONF_DEST kopiert."

# Benötigte Module in httpd.conf aktivieren (Raute entfernen)
HTTPD_CONF="/etc/httpd/conf/httpd.conf"
for mod in proxy_module proxy_http_module rewrite_module headers_module ssl_module; do
    if grep -q "^#.*LoadModule ${mod}" "$HTTPD_CONF"; then
        sed -i "s|^#\(.*LoadModule ${mod}\)|\1|" "$HTTPD_CONF"
        echo "      Modul aktiviert: ${mod}"
    elif grep -q "^LoadModule ${mod}" "$HTTPD_CONF"; then
        echo "      Modul bereits aktiv: ${mod}"
    else
        echo "      WARNUNG: ${mod} nicht in httpd.conf gefunden"
    fi
done

httpd -t
systemctl reload httpd
echo "      httpd neu geladen."
REMOTE
echo "      OK"

echo ""
echo "╔══════════════════════════════════════════════════════╗"
echo "║  ✓  httpbox BBS erfolgreich installiert!            ║"
echo "║                                                      ║"
echo "║  URL:  https://warez.qaqqar.cc                      ║"
echo "║                                                      ║"
echo "║  Nutzer anlegen:                                     ║"
echo "║    cd /home/httpbox                                  ║"
echo "║    sudo -u httpbox ./bin/httpbox adduser NAME PASS   ║"
echo "║                                                      ║"
echo "║  Logs:                                               ║"
echo "║    journalctl -u httpbox -f                         ║"
echo "╚══════════════════════════════════════════════════════╝"
