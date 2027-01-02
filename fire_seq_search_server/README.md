# fire_seq_search_server

The backend for [fireSeqSearch](https://github.com/Endle/fireSeqSearch) — local
semantic search over your **Logseq** or **Obsidian** notes.

It runs a small local HTTP server that searches your notebook by meaning and by
words. With a chat model it also sorts the notes into topics and writes pages that
lead to them. The fireSeqSearch side panel for Logseq and Obsidian shows all of it.

## Install

```sh
cargo install fire_seq_search_server
```

## Run

```sh
# Logseq (default flavour)
fire_seq_search_server --notebook-path ~/logseq

# Obsidian
fire_seq_search_server --notebook obsidian --notebook-path ~/vault
```

On first run, with no embedding model configured, the server auto-downloads a
pinned `bge-m3` llamafile (~one-time, several hundred MB) into
`~/.cache/fire_seq_search` and spawns it for embeddings. See the flags below to
point at an existing llama-server / Ollama instead.

Once running, the server listens on `127.0.0.1:3030`, where the side panel looks
for it. You can also query it directly:

```sh
curl http://127.0.0.1:3030/query/rust
```

## Configuration

Run `fire_seq_search_server --help` for the full flag list, including
`--embed-endpoint` / `--chat-endpoint` (use a pre-running llama-server, Ollama,
or a remote OpenAI-compatible server) and `--chat <preset>`.

## Documentation & source

Full documentation, the plugins, and development notes live in the
main repository: <https://github.com/Endle/fireSeqSearch>

## License

MIT © Zhenbo Li
