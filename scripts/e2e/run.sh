#!/usr/bin/env bash
# End-to-end tests against a disposable Stalwart in Docker (publishes 127.0.0.1:443).
# Usage: scripts/e2e/run.sh   (from the repository root)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
work=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; docker rm -f jmap-rmcp-test >/dev/null 2>&1 || true; rm -rf "$work"' EXIT

cargo build --manifest-path "$root/Cargo.toml"
bin="$root/target/debug/jmap-rmcp"
(cd "$work" && python3 "$here/stalwart.py" > stalwart.json)
pw=$(python3 -c "import json;print(json.load(open('$work/stalwart.json'))['password'])")
dev=(--allow-private-networks --dev-insecure-tls --dev-resolve "mail.example.test=127.0.0.1,example.test=127.0.0.1" --enable-send)

JMAP_MCP_DATA_DIR="$work/static" "$bin" serve --listen 127.0.0.1:8090 "${dev[@]}" \
  --jmap-server alice@example.test --jmap-username alice@example.test --jmap-password "$pw" \
  --api-token test-token-0123456789abcdef > "$work/static.log" 2>&1 &
JMAP_MCP_DATA_DIR="$work/oauth" "$bin" serve --listen 127.0.0.1:8091 --public-url http://127.0.0.1:8091 "${dev[@]}" \
  > "$work/oauth.log" 2>&1 &
for p in 8090 8091; do
  for _ in $(seq 50); do curl -sf --noproxy '*' "http://127.0.0.1:$p/healthz" >/dev/null && break; sleep 0.2; done
done

cd "$work"
cp "$here/mcp.py" .
python3 "$here/tools_test.py"
python3 "$here/mrtr_test.py"
python3 "$here/oauth_test.py"
python3 "$here/calendar_test.py"
python3 "$here/changes_test.py"
echo "e2e: done"
