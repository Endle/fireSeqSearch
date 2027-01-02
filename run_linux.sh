#!/usr/bin/env bash
#
# Run fire_seq_search_server on Linux with a 16 GB AMD card: Qwen4-35B-A3B for chat on Strata,
# and bge-m3 for embeddings on the CPU, as the card has no room for both. Ctrl-C stops all of it.
#
# Usage:  bash run_linux.sh
#         bash run_linux.sh obsidian [vault-path]  # defaults to ../mock-obsidian-notes/mock
#         FIRE_SEQ_LOGSEQ_PATH=~/notes bash run_linux.sh
#
# Your own defaults go in run.local.env (not committed). run.local.env.example has all of them.
set -e

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -f "$REPO_DIR/run.local.env" ]; then
    . "$REPO_DIR/run.local.env"
fi

if [ "${1:-}" = obsidian ]; then
    shift
    NOTEBOOK="${FIRE_SEQ_OBSIDIAN_PATH:-$REPO_DIR/../mock-obsidian-notes/mock}"
    if [ "$#" -gt 0 ] && [[ "$1" != -* ]]; then
        NOTEBOOK="$1"
        shift
    fi
    FLAVOUR=(--notebook obsidian)
else
    NOTEBOOK="${FIRE_SEQ_LOGSEQ_PATH:-$HOME/logseq}"
    FLAVOUR=(--enable-journal-query)
fi
STRATA_PROFILE="${STRATA_PROFILE:-$HOME/.local/state/strata/launch/compact-32k.json}"
CHAT_PORT=18081
CHAT_URL="http://127.0.0.1:$CHAT_PORT"
MIN_FREE_MIB=1150   # on the card. Below that, Strata is stopped before the desktop freezes

die() { echo "run_linux.sh: $*" >&2; exit 1; }
[ -d "$NOTEBOOK" ] || die "no notebook at $NOTEBOOK"
NOTEBOOK="$(cd "$NOTEBOOK" && pwd)"   # a link keeps its name, which is the name of the notebook

cargo +stable build --release --manifest-path "$REPO_DIR/fire_seq_search_server/Cargo.toml"

STARTED=()
stop_all() {
    trap - EXIT INT TERM
    [ "${#STARTED[@]}" -eq 0 ] || kill "${STARTED[@]}" 2>/dev/null || true
    wait
}
trap stop_all EXIT
trap 'exit 130' INT TERM

# Stops the process $1 when the biggest card is nearly full.
watch_card() {
    local card size most=0 vram="" free
    for card in /sys/class/drm/card*/device/mem_info_vram_total; do
        [ -r "$card" ] && size="$(cat "$card")" || continue
        if [ "$size" -gt "$most" ]; then most="$size"; vram="${card%total}used"; fi
    done
    [ -n "$vram" ] || return 0
    while kill -0 "$1" 2>/dev/null; do
        free=$(( (most - $(cat "$vram")) / 1048576 ))
        if [ "$free" -lt "$MIN_FREE_MIB" ]; then
            echo "run_linux.sh: only $free MiB left on the graphics card, stopping the chat model. Search goes on." >&2
            kill "$1"
            return 0
        fi
        sleep 2
    done
}

if curl -sf -m 2 "$CHAT_URL/health" >/dev/null; then
    echo "run_linux.sh: using the chat model that already runs at $CHAT_URL"
else
    command -v strata >/dev/null 2>&1 || die "strata not found"
    [ -f "$STRATA_PROFILE" ] || die "no Strata profile at $STRATA_PROFILE (set STRATA_PROFILE)"
    grep -q -- --vram-reserve-mib "$STRATA_PROFILE" || die "no --vram-reserve-mib in $STRATA_PROFILE"
    strata serve --profile "$STRATA_PROFILE" --port "$CHAT_PORT" --offline &
    STRATA=$!
    STARTED+=("$STRATA")
    watch_card "$STRATA" &
    STARTED+=("$!")
    for _ in $(seq 120); do
        curl -sf -m 2 "$CHAT_URL/health" >/dev/null && break
        kill -0 "$STRATA" 2>/dev/null || die "Strata stopped, see above"
        sleep 1
    done
    curl -sf -m 2 "$CHAT_URL/health" >/dev/null || die "Strata did not answer within 2 minutes"
fi

export RUST_LOG="${RUST_LOG:-warn,fire_seq_search_server=info}"
export RUST_BACKTRACE=1

# The server remembers the model's answers under this name. With another one it asks everything again.
"$REPO_DIR/fire_seq_search_server/target/release/fire_seq_search_server" \
    --notebook-path "$NOTEBOOK" "${FLAVOUR[@]}" --embed-gpu-layers 0 \
    --chat-endpoint "$CHAT_URL" --chat-model-name qwen4-35b-a3b-compact "$@" &
SERVER=$!
STARTED+=("$SERVER")
wait "$SERVER"
