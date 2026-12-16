#!/usr/bin/env bash
# Range-Request Testscript für httpbox
# Verwendung: HTTPBOX_USER=alice HTTPBOX_PASS=geheim ./test_range.sh
# Optional:   HTTPBOX_FILE=/download/pfad/zur/datei.iso ./test_range.sh
set -euo pipefail

HOST="${HTTPBOX_HOST:-https://warez.qaqqar.cc}"
USER="${HTTPBOX_USER:-}"
PASS="${HTTPBOX_PASS:-}"
# Bekannte große Datei zum Testen — kein Upload nötig
FILE="${HTTPBOX_FILE:-/download/games/pc_new/Gothic.1.Remake-RUNE.(Fixed.RAR's)(1)/Gothic.1.Remake-RUNE.(Fixed.RAR's)(1).iso}"

if [ -z "$USER" ] || [ -z "$PASS" ]; then
  echo "Fehler: HTTPBOX_USER und HTTPBOX_PASS setzen"
  echo "  HTTPBOX_USER=alice HTTPBOX_PASS=geheim $0"
  exit 1
fi

COOKIEJAR=$(mktemp)
trap 'rm -f "$COOKIEJAR"' EXIT

GREEN='\033[0;32m'
RED='\033[0;31m'
GRAY='\033[0;90m'
NC='\033[0m'

ok()    { echo -e "  ${GREEN}PASS${NC} $1"; }
fail()  { echo -e "  ${RED}FAIL${NC} $1"; FAILURES=$((FAILURES+1)); }
info()  { echo -e "  ${GRAY}$1${NC}"; }
FAILURES=0

DL="${HOST}${FILE}"

# Login
echo "==> Login als $USER @ $HOST"
STATUS=$(curl -s -o /dev/null -w "%{http_code}" -c "$COOKIEJAR" \
  -d "username=$USER&password=$PASS" "$HOST/login")
if [ "$STATUS" = "200" ] || [ "$STATUS" = "303" ]; then
  ok "Login ($STATUS)"
else
  fail "Login fehlgeschlagen ($STATUS)"
  exit 1
fi

# Dateigröße per HEAD ermitteln
echo "==> Dateiinfo: $(basename "$FILE")"
HEADERS=$(curl -s -b "$COOKIEJAR" -I "$DL")
FILESIZE=$(echo "$HEADERS" | grep -i "^content-length:" | awk '{print $2}' | tr -d '\r')
ACCEPT_RANGES=$(echo "$HEADERS" | grep -i "^accept-ranges:" | awk '{print $2}' | tr -d '\r')
info "Dateigröße: ${FILESIZE:-unbekannt} Bytes"
info "Accept-Ranges: ${ACCEPT_RANGES:-nicht gesetzt}"

# Test 1: Accept-Ranges Header
echo "==> Test 1: Accept-Ranges Header"
if echo "$ACCEPT_RANGES" | grep -qi "bytes"; then
  ok "Accept-Ranges: bytes"
else
  fail "Accept-Ranges Header fehlt oder falsch: '$ACCEPT_RANGES'"
fi

# Test 2: Erste 1024 Bytes
echo "==> Test 2: Range bytes=0-1023 (erste 1 KB)"
RESP=$(curl -s -b "$COOKIEJAR" -r 0-1023 -D - -o /dev/null "$DL")
STATUS=$(echo "$RESP" | grep -m1 "^HTTP" | awk '{print $2}')
CRANGE=$(echo "$RESP" | grep -i "^content-range:" | tr -d '\r')
CLEN=$(echo "$RESP" | grep -i "^content-length:" | awk '{print $2}' | tr -d '\r')
if [ "$STATUS" = "206" ]; then
  ok "206 Partial Content"
else
  fail "Erwartet 206, bekommen $STATUS"
fi
info "Content-Range: $CRANGE"
info "Content-Length: $CLEN"
[ "${CLEN:-0}" = "1024" ] && ok "Content-Length = 1024" || fail "Content-Length falsch: '$CLEN'"

# Test 3: Mittlerer Bereich (bytes=1024-2047)
echo "==> Test 3: Range bytes=1024-2047 (zweite 1 KB)"
STATUS=$(curl -s -o /dev/null -w "%{http_code}" -b "$COOKIEJAR" -r 1024-2047 "$DL")
[ "$STATUS" = "206" ] && ok "206 Partial Content" || fail "Erwartet 206, bekommen $STATUS"

# Test 4: Suffix-Range (letzte 512 Bytes)
echo "==> Test 4: Suffix-Range bytes=-512 (letzte 512 Bytes)"
RESP=$(curl -s -b "$COOKIEJAR" -r -512 -D - -o /dev/null "$DL")
STATUS=$(echo "$RESP" | grep -m1 "^HTTP" | awk '{print $2}')
CLEN=$(echo "$RESP" | grep -i "^content-length:" | awk '{print $2}' | tr -d '\r')
[ "$STATUS" = "206" ] && ok "206 Partial Content" || fail "Erwartet 206, bekommen $STATUS"
[ "${CLEN:-0}" = "512" ] && ok "Content-Length = 512" || fail "Content-Length falsch: '$CLEN'"

# Test 5: Content-Range Format prüfen
echo "==> Test 5: Content-Range Format (bytes A-B/Gesamt)"
CRANGE=$(curl -s -b "$COOKIEJAR" -r 0-99 -D - -o /dev/null "$DL" \
  | grep -i "^content-range:" | tr -d '\r')
info "$CRANGE"
if echo "$CRANGE" | grep -qE "bytes 0-99/[0-9]+"; then
  ok "Content-Range Format korrekt"
else
  fail "Content-Range Format falsch: '$CRANGE'"
fi

# Test 6: Ungültiger Range → 416
echo "==> Test 6: Ungültiger Range (jenseits Dateiende) → 416"
if [ -n "$FILESIZE" ] && [ "$FILESIZE" -gt 0 ]; then
  OVER=$((FILESIZE + 1000))
  STATUS=$(curl -s -o /dev/null -w "%{http_code}" -b "$COOKIEJAR" \
    -H "Range: bytes=${OVER}-$((OVER+999))" "$DL")
  [ "$STATUS" = "416" ] && ok "416 Range Not Satisfiable" || fail "Erwartet 416, bekommen $STATUS"
else
  info "Übersprungen (Dateigröße unbekannt)"
fi

# Test 7: Voller Download (kein Range) → 200
echo "==> Test 7: HEAD ohne Range → 200"
STATUS=$(curl -s -o /dev/null -w "%{http_code}" -b "$COOKIEJAR" -I "$DL")
[ "$STATUS" = "200" ] && ok "200 OK" || fail "Erwartet 200, bekommen $STATUS"

# Zusammenfassung
echo ""
if [ "$FAILURES" -eq 0 ]; then
  echo -e "${GREEN}Alle Tests bestanden.${NC}"
else
  echo -e "${RED}$FAILURES Test(s) fehlgeschlagen.${NC}"
  exit 1
fi
