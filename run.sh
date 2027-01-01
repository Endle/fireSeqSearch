#!/usr/bin/env bash
#
# Run fire_seq_search_server on an Apple Silicon Mac: Qwen4-35B-A3B for chat and
# bge-m3 for embeddings, both on a Metal llama-server. Needs ~14 GB of memory.
# Ctrl-C stops all of it.
#
# Usage:  bash run.sh
#         bash run.sh obsidian [vault-path]  # defaults to ../mock-obsidian-notes/mock
#         FIRE_SEQ_LOGSEQ_PATH=~/notes bash run.sh
#
# Your own defaults go in run.local.env (not committed). It is sourced by bash;
# write `: "${NAME:=value}"` so that the command line still wins.
#   FIRE_SEQ_LOGSEQ_PATH  notebook (default ~/logseq)
#   FIRE_SEQ_OBSIDIAN_PATH  vault for the obsidian subcommand
#   LLAMA_SERVER          llama-server with Metal, b12969 or newer (default: on PATH)
#   CHAT_GGUF             first shard of the chat model; the second must be next to it
#   EMBED_GGUF            bge-m3. Without it the server downloads its llamafile, which
#                         may run on the CPU and index much more slowly.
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
LLAMA_SERVER="${LLAMA_SERVER:-llama-server}"
CHAT_GGUF="${CHAT_GGUF:-$HOME/llm/Qwen4-35B-A3B-UD-IQ2_S/Qwen4-35B-A3B-UD-IQ2_S-00001-of-00002.gguf}"
EMBED_GGUF="${EMBED_GGUF:-$HOME/llm/bge-m3/bge-m3-Q4_K_M.gguf}"

die() { echo "run.sh: $*" >&2; exit 1; }
[ -d "$NOTEBOOK" ] || die "no notebook at $NOTEBOOK"
NOTEBOOK="$(cd "$NOTEBOOK" && pwd)"   # a link keeps its name, which is the name of the notebook
command -v "$LLAMA_SERVER" >/dev/null 2>&1 || die "llama-server not found: $LLAMA_SERVER (set LLAMA_SERVER)"
[ -f "$CHAT_GGUF" ] || die "no chat model at $CHAT_GGUF (UD-IQ2_S from huggingface.co/unsloth/Qwen4-35B-A3B-GGUF)"

# - The 11 GB n-gram table is read from the SSD, not held in memory.
# - One slot, and no prompt cache in RAM (it may take 8 GB by default).
# - draft-mtp: speculative decoding with the model's own draft layer.
# - Sampling: the model card's values for answers without thinking.
CHAT_ARGS="-np 1 --cache-ram 0 --load-mode mmap --lazy-mode on -ot per_layer_token_embd=CPU"
CHAT_ARGS+=" --spec-type draft-mtp --spec-draft-n-max 2 --temp 0.7 --top-p 0.8 --top-k 20 --min-p 0"

ARGS=(--notebook-path "$NOTEBOOK" "${FLAVOUR[@]}"
      --llama-server-bin "$LLAMA_SERVER"
      --chat-model "$CHAT_GGUF" --chat-model-name qwen4 "--chat-extra-args=$CHAT_ARGS")
if [ -f "$EMBED_GGUF" ]; then
    ARGS+=(--embed-model "$EMBED_GGUF")
fi

cargo build --release --manifest-path "$REPO_DIR/fire_seq_search_server/Cargo.toml"

export RUST_LOG="${RUST_LOG:-warn,fire_seq_search_server=info}"
export RUST_BACKTRACE=1

exec "$REPO_DIR/fire_seq_search_server/target/release/fire_seq_search_server" "${ARGS[@]}" "$@"
