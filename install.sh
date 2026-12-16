#!/usr/bin/env bash
# install.sh — httpbox Installations-Skript für warez.qaqqar.cc
# Muss als root auf dem Zielserver ausgeführt werden.
set -euo pipefail

INSTALL_USER="httpbox"
INSTALL_HOME="/home/httpbox"
DEPLOY_DIR="/tmp/httpbox-deploy"

echo "╔══════════════════════════════════════════════════════╗"
echo "║  httpbox BBS — Installer  │  warez.qaqqar.cc        ║"
echo "╚══════════════════════════════════════════════════════╝"
echo ""

# ── 1. System-User anlegen ──────────────────────────────────────────────────
if id "$INSTALL_USER" &>/dev/null; then
    echo "[OK] User '$INSTALL_USER' existiert bereits."
else
    echo "[..] Lege System-User '$INSTALL_USER' an ..."
    # /usr/sbin/nologin als Shell damit niemand einloggen kann
    useradd \
        --system \
        --shell /usr/sbin/nologin \
        --home-dir "$INSTALL_HOME" \
        --create-home \
        "$INSTALL_USER"
    echo "[OK] User '$INSTALL_USER' angelegt."
fi

# ── 2. Verzeichnisstruktur anlegen ──────────────────────────────────────────
echo "[..] Erstelle Verzeichnisstruktur unter $INSTALL_HOME ..."

mkdir -p "$INSTALL_HOME/bin"
mkdir -p "$INSTALL_HOME/db"
mkdir -p "$INSTALL_HOME/data"
mkdir -p "$INSTALL_HOME/data/video"
mkdir -p "$INSTALL_HOME/templates"

# Nur die Verzeichnisse selbst setzen — kein rekursives chown über data/
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME"
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/bin"
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/db"
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/data"
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/data/video"
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/templates"
chmod 750 "$INSTALL_HOME"
chmod 750 "$INSTALL_HOME/bin"
chmod 750 "$INSTALL_HOME/db"
chmod 755 "$INSTALL_HOME/data"
chmod 755 "$INSTALL_HOME/data/video"
chmod 755 "$INSTALL_HOME/templates"

echo "[OK] Verzeichnisse angelegt."

# ── 3. Binary installieren ──────────────────────────────────────────────────
echo "[..] Installiere Binary ..."

cp -f "$DEPLOY_DIR/httpbox" "$INSTALL_HOME/bin/httpbox"
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/bin/httpbox"
chmod 750 "$INSTALL_HOME/bin/httpbox"

echo "[OK] Binary: $INSTALL_HOME/bin/httpbox"

# ── 4. Templates installieren ───────────────────────────────────────────────
echo "[..] Installiere Templates ..."

cp -rf "$DEPLOY_DIR/templates/." "$INSTALL_HOME/templates/"
find "$INSTALL_HOME/templates" -type f -name "*.html" \
    -exec chown "$INSTALL_USER:$INSTALL_USER" {} + \
    -exec chmod 644 {} +
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/templates"
chmod 755 "$INSTALL_HOME/templates"

echo "[OK] Templates installiert."

# ── 5. Systemd-Unit installieren ────────────────────────────────────────────
echo "[..] Installiere systemd-Service ..."

cp -f "$DEPLOY_DIR/httpbox.service" /etc/systemd/system/httpbox.service
chmod 644 /etc/systemd/system/httpbox.service
systemctl daemon-reload
systemctl enable httpbox.service

echo "[OK] Service registriert."

# ── 6. Permissions nochmals explizit setzen (Schutz gegen Race-Conditions) ──
# SQLite braucht Schreibrecht auf das Verzeichnis (für WAL/Journal-Dateien)
chown "$INSTALL_USER:$INSTALL_USER" "$INSTALL_HOME/db"
chmod 750 "$INSTALL_HOME/db"

echo "[OK] Permissions gesetzt."

# ── 7. Service starten / neu starten ────────────────────────────────────────
if systemctl is-active --quiet httpbox; then
    echo "[..] Service läuft — starte neu ..."
    systemctl restart httpbox
else
    echo "[..] Starte Service ..."
    systemctl start httpbox
fi

sleep 2

# ── 8. Status prüfen ────────────────────────────────────────────────────────
echo ""
echo "═══════════════════════ STATUS ═══════════════════════"
systemctl status httpbox --no-pager -l | head -25
echo "═══════════════════════════════════════════════════════"
echo ""

if systemctl is-active --quiet httpbox; then
    echo "[✓] httpbox BBS läuft auf http://127.0.0.1:3000"
    echo "    Apache leitet warez.qaqqar.cc → :3000 weiter."
else
    echo "[!] Service nicht aktiv — Logs:"
    journalctl -u httpbox -n 20 --no-pager
fi

echo ""
echo "  Nutzer anlegen:"
echo "    sudo -u httpbox $INSTALL_HOME/bin/httpbox adduser NAME PASSWORT"
echo ""
echo "  Logs:"
echo "    journalctl -u httpbox -f"
echo ""
