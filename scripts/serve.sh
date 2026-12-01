#!/usr/bin/env bash
# Serves the API for the app, on 127.0.0.1 and with TLS on the local
# network. Each upload is proved, signed and verified as soon as it arrives.
# Ctrl-C stops.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
cd "$ROOT"

PORT="${PORT:-8791}"
TLS_PORT="${TLS_PORT:-8792}"
HOME_DIR="${PROVENANCE_HOME:-.provenance}"
[ -x "$PROVENANCE" ] || die "no CLI built; run scripts/setup.sh"
[ -f "$HOME_DIR/tls/key.pem" ] || die "no TLS key for the app; run scripts/setup.sh"

# Rebuild what changed since the last run, so the demo never serves stale code.
say "checking the build"
cargo build --release --quiet -p provenance

# A leftover from an earlier run would take the port.
pkill -f "provenance serve" 2>/dev/null || true

say "serving"
echo "    the app connects over TLS to"
# The same addresses serve puts in the pairing payload: not loopback, not link-local.
lan_ips="$(ifconfig 2>/dev/null | awk '$1 == "inet" && $2 !~ /^(127\.|169\.254\.)/ { print $2 }' | sort -u)"
if [ -n "$lan_ips" ]; then
  for ip in $lan_ips; do echo "      https://$ip:$TLS_PORT"; done
else
  echo "      port $TLS_PORT, once this laptop joins a network (then restart this script)"
fi
echo "    Simulator: the app reads the pairing payload from http://127.0.0.1:$PORT/api/v2/pairing"
echo "    macOS may ask whether provenance can accept incoming connections: allow it for the app"

# serve prints the app's https addresses and the key pin under "app" and "pin".
exec "$PROVENANCE" serve --port "$PORT" --tls-port "$TLS_PORT"
