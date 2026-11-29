#!/bin/sh
# Hirsel-OS MicroVM ACP Provider Supervisor (`/usr/local/bin/acp-supervisor.sh`).
#
# Runs inside isolated Tier-2 Linux MicroVMs (`vm-codex`, `vm-claude`, `vm-antigravity`)
# with ALL outbound traffic routed strictly through Hirsel-OS's capability-gated
# `10.0.3.1:7781` proxy -> private FIDL `egress_gw.cm` (per-VM domain allowlist!).
#
# Reads newline-delimited ACP JSON-RPC 2.0 requests on stdin and emits ACP JSON-RPC 2.0
# responses/notifications on stdout (framed across `/dev/hvc0` by `/init`).

PROVIDER="${1:-claude-code}"
export HOME="/mnt/data/home-${PROVIDER}"
export PATH="/mnt/data/bin:/usr/local/bin:/usr/bin:/bin"
export HTTP_PROXY="http://10.0.3.1:7781"
export HTTPS_PROXY="http://10.0.3.1:7781"
export NO_PROXY="127.0.0.1,localhost"
export HIRSEL_MCP_URL="http://10.0.3.1:7781/_hirsel/mcp"

mkdir -p "$HOME" /mnt/data/bin

# Sealed-Key Mode defaults (egress_gw.cm injects the real SAS-sealed key upstream!)
case "$PROVIDER" in
  codex)
    export OPENAI_BASE_URL="http://10.0.3.1:7781/openai/v1"
    CLI_BIN="$(command -v codex-acp 2>/dev/null || command -v codex 2>/dev/null || true)"
    ;;
  antigravity)
    export GEMINI_BASE_URL="http://10.0.3.1:7781/gemini"
    CLI_BIN="$(command -v antigravity-acp 2>/dev/null || true)"
    ;;
  claude-code|claude)
    export ANTHROPIC_BASE_URL="http://10.0.3.1:7781/anthropic"
    CLI_BIN="$(command -v claude-code-acp 2>/dev/null || command -v claude 2>/dev/null || true)"
    ;;
  *)
    CLI_BIN=""
    ;;
esac

if [ -n "$CLI_BIN" ] && [ -x "$CLI_BIN" ]; then
  exec "$CLI_BIN" --acp 2>/tmp/acp-stderr.log
fi

# Lightweight built-in ACP responder when the provider CLI binary has not yet been installed
# into `/mnt/data/bin` — keeps the MicroVM ACP channel live and self-diagnosing!
while IFS= read -r line; do
  [ -z "$line" ] && continue
  rpc_id="$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/"\1"/p')"
  [ -z "$rpc_id" ] && rpc_id="$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')"
  [ -z "$rpc_id" ] && rpc_id="null"
  printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32020,"message":"Provider CLI for %s not yet installed in /mnt/data/bin inside MicroVM; install binary into /mnt/data/bin or use F6 SAS sealed key fallback."}}\n' "$rpc_id" "$PROVIDER"
done
