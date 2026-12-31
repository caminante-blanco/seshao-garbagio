#!/usr/bin/env bash
set -euo pipefail

# Interactive multi-protocol preview:
# - HTTP opens in your real browser (xdg-open)
# - Gopher (lynx), Gemini (amfora), Finger (nc | less), Spartan (nc | less),
#   ANSI/Telnet (nc interactive), and SSH (ssh interactive) each get their own
#   full tmux window (no splitting).
#
# Usage:
#   ./scripts/preview.sh [path]          # browser + tmux windows (default: /)
#   ./scripts/preview.sh --dump [path]   # non-interactive snapshot to stdout

DUMP=0
if [[ "${1:-}" == "--dump" ]]; then
  DUMP=1
  shift
fi

REQ_PATH="${1:-/}"
if [[ "$REQ_PATH" != /* ]]; then
  REQ_PATH="/$REQ_PATH"
fi

if [[ "$DUMP" -eq 1 ]]; then
  echo "==================== HTTP ($REQ_PATH) ===================="
  lynx -dump "http://127.0.0.1:8080${REQ_PATH}" || true
  echo "==================== GOPHER ($REQ_PATH) ===================="
  lynx -dump "gopher://127.0.0.1:7070${REQ_PATH}" || true
  echo "==================== FINGER ($REQ_PATH) ===================="
  printf '%s\r\n' "${REQ_PATH}" | nc -w 2 127.0.0.1 7979 || true
  echo "==================== SPARTAN ($REQ_PATH) ===================="
  printf '127.0.0.1 %s 0\r\n' "${REQ_PATH}" | nc -w 2 127.0.0.1 3000 || true
  echo "==================== GEMINI ($REQ_PATH) ===================="
  printf 'gemini://127.0.0.1:1965%s\r\n' "${REQ_PATH}" | openssl s_client -quiet -connect 127.0.0.1:1965 2>/dev/null || true
  echo "==================== TELNET ($REQ_PATH) ===================="
  printf '%s\r\n' "${REQ_PATH}" | nc -w 2 127.0.0.1 2323 || true
  exit 0
fi

# Open HTTP in the default GUI browser.
if command -v xdg-open >/dev/null 2>&1; then
  setsid xdg-open "http://127.0.0.1:8080${REQ_PATH}" >/dev/null 2>&1 || true
fi

SESSION="seshao-preview"
tmux kill-session -t "$SESSION" 2>/dev/null || true

# One full window per protocol (works with any base-index).
tmux new-session -d -s "$SESSION" -n "gopher" \
  "lynx 'gopher://127.0.0.1:7070${REQ_PATH}'"

tmux set-option -t "$SESSION" mouse on

tmux new-window -t "$SESSION" -n "gemini" \
  "amfora 'gemini://127.0.0.1:1965${REQ_PATH}'"

tmux new-window -t "$SESSION" -n "finger" \
  "printf '%s\r\n' '${REQ_PATH}' | nc -w 2 127.0.0.1 7979 | less -R"

tmux new-window -t "$SESSION" -n "spartan" \
  "printf '127.0.0.1 %s 0\r\n' '${REQ_PATH}' | nc -w 2 127.0.0.1 3000 | less -R"

tmux new-window -t "$SESSION" -n "telnet" \
  "nc 127.0.0.1 2323"

tmux new-window -t "$SESSION" -n "ssh" \
  "ssh -tt -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -p 2222 127.0.0.1"

tmux select-window -t "$SESSION:gopher"

echo "Opened HTTP in browser and launched tmux session '$SESSION' with windows: gopher, gemini, finger, spartan, telnet, ssh (click tabs or Ctrl-b n/p)."
exec tmux attach-session -t "$SESSION"
