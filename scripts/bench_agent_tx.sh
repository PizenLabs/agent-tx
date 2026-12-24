#!/usr/bin/env bash
# Reproducible benchmark + workflow gate harness for agent-tx.
#
#   ./scripts/bench_agent_tx.sh --repo /path/to/repo --name repo \
#       --runs 5 --out bench-report.json
#
# The Python driver runs every workflow inside an isolated copy of --repo and
# never mutates the source repository. See scripts/bench_agent_tx.py.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "$SCRIPT_DIR/bench_agent_tx.py" "$@"
