#!/usr/bin/env bash
#
# Run fire_seq_search_server against a Logseq notebook on an Apple Silicon Mac.
# Ctrl-C stops the server and every model it started.
#
# Usage:  bash run.sh               # chat: Ollama (`ollama serve` must be running)
#         CHAT=qwen4 bash run.sh    # chat: Qwen4-35B-A3B on llama.cpp, needs ~14 GB of memory
#         CHAT=local bash run.sh    # chat: the server's default GGUF on llama.cpp
#         FIRE_SEQ_LOGSEQ_PATH=~/notes bash run.sh
#
# Your own defaults go in run.local.env (not committed). It is sourced by bash;
# write `: "${NAME:=value}"` so that the command line still wins.
#   FIRE_SEQ_LOGSEQ_PATH  notebook (default ~/logseq)
#   CHAT                  qwen4, or anything `--chat` takes (default ollama:qwen3-nothink)
#   LLAMA_SERVER          llama-server binary with Metal (default: the one on PATH)
#   QWEN4_MODEL           first shard of the GGUF; the second must be next to it
#   EMBED_GGUF            bge-m3 GGUF. Used if it exists: it runs on the GPU, where
#                         the auto-downloaded llamafile may fall back to the CPU.
set -e

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -f "$REPO_DIR/run.local.env" ]; then
    . "$REPO_DIR/run.local.env"
fi

NOTEBOOK="${FIRE_SEQ_LOGSEQ_PATH:-$HOME/logseq}"
CHAT="${CHAT:-ollama:qwen3-nothink}"
LLAMA_SERVER="${LLAMA_SERVER:-llama-server}"
QWEN4_MODEL="${QWEN4_MODEL:-$HOME/llm/Qwen4-35B-A3B-UD-IQ2_S/Qwen4-35B-A3B-UD-IQ2_S-00001-of-00002.gguf}"
EMBED_GGUF="${EMBED_GGUF:-$HOME/llm/bge-m3/bge-m3-Q4_K_M.gguf}"

die() { echo "run.sh: $*" >&2; exit 1; }
have_llama() { command -v "$LLAMA_SERVER" >/dev/null 2>&1; }

[ -d "$NOTEBOOK" ] || die "no notebook at $NOTEBOOK (set FIRE_SEQ_LOGSEQ_PATH)"

ARGS=(--notebook-path "$NOTEBOOK" --enable-journal-query)

case "$CHAT" in
    qwen4)
        have_llama || die "llama-server not found: $LLAMA_SERVER (set LLAMA_SERVER; Qwen4 needs b12969 or newer)"
        [ -f "$QWEN4_MODEL" ] || die "no model at $QWEN4_MODEL (UD-IQ2_S from huggingface.co/unsloth/Qwen4-35B-A3B-GGUF)"
        # - The 11 GB n-gram table is read from the SSD, not held in memory.
        # - One slot, and no prompt cache in RAM (it may take 8 GB by default).
        # - draft-mtp: speculative decoding with the model's own draft layer.
        # - Sampling: the model card's values for answers without thinking.
        ARGS+=(--chat local --chat-model "$QWEN4_MODEL" --chat-model-name qwen4
               "--chat-extra-args=-np 1 --cache-ram 0 --load-mode mmap --lazy-mode on -ot per_layer_token_embd=CPU --spec-type draft-mtp --spec-draft-n-max 2 --temp 0.7 --top-p 0.8 --top-k 20 --min-p 0")
        ;;
    local)
        have_llama || die "llama-server not found: $LLAMA_SERVER (set LLAMA_SERVER)"
        ARGS+=(--chat local)
        ;;
    *)
        ARGS+=(--chat "$CHAT")
        ;;
esac

if have_llama; then
    ARGS+=(--llama-server-bin "$LLAMA_SERVER")
    if [ -f "$EMBED_GGUF" ]; then
        ARGS+=(--embed-model "$EMBED_GGUF")
    fi
fi

cargo build --release --manifest-path "$REPO_DIR/fire_seq_search_server/Cargo.toml"

export RUST_LOG="${RUST_LOG:-warn,fire_seq_search_server=info}"
export RUST_BACKTRACE=1

exec "$REPO_DIR/fire_seq_search_server/target/release/fire_seq_search_server" "${ARGS[@]}" "$@"
