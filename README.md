fireSeqSearch
=============

Local semantic search and RAG over your **Logseq** or **Obsidian** notes,
surfaced in your search engine.

When you google, fireSeqSearch appends hits from your personal notebook to the
search results — ranked by meaning as well as keywords, each with the lines of
your note that match. Ask a question and `/ask` answers it with citations back to your own notes. Everything runs on
your machine; no note ever leaves it.

> Works the same on Bing, DuckDuckGo, Searx, and Metager — "google" is just
> shorthand.

[AstroWiki-RAG-2026-05-24.webm](https://github.com/user-attachments/assets/9de7c1f1-d4d2-4ee0-af1c-3a8b81fdd956)

Notebook shown: [AYelland/AstroWiki_2.0](https://github.com/AYelland/AstroWiki_2.0).
More examples in [`docs/examples.md`](docs/examples.md).


Quick start
-----------

### 1. Chat backend — Ollama

```
brew install ollama          # or your platform's package
ollama serve &
ollama pull qwen3
```

Ollama is not the only choice — fireSeqSearch also supports llama.cpp and
external APIs; see [Chat backends](#chat-backends). The embedding model is
handled automatically either way.


### 2. Server

Install Rust: <https://doc.rust-lang.org/cargo/getting-started/installation.html>

```
cargo install fire_seq_search_server
```

Installs to `~/.cargo/bin`. The first build compiles a bundled SQLite from
source — expect a few minutes.

### 3. Launch

Logseq:

```
fire_seq_search_server --notebook-path ~/logseq_notebook --chat ollama:qwen3
```

Obsidian:

```
fire_seq_search_server --notebook-path ~/vault --notebook obsidian --chat ollama:qwen3
```

The server comes up on `http://127.0.0.1:3030` immediately and indexes in the
background. On the first launch it downloads the bge-m3 embedding model
(~723 MB, one-time) into `~/.cache/fire_seq_search`.

### 4. Browser extension

Firefox: <https://addons.mozilla.org/en-US/firefox/addon/fireseqsearch/>

Search for something you've written about. Notebook hits appear alongside the
engine's results.

### 5. Side panel and generated pages (optional)

The panel lists topics, searches as you type, and shows the server and model status.
Start the server separately. The plugin settings let you change the server address
and the startup commands the panel offers to copy.

#### Obsidian desktop

Needs Obsidian 1.5.7 or newer. Build the plugin from this checkout and copy it into the
vault, the folder that has `.obsidian` in it.

```bash
vault=~/vault
python3 fireSeqSearch_obsidian/build.py
mkdir -p "$vault/.obsidian/plugins/fireseqsearch"
cp fireSeqSearch_obsidian/dist/fireseqsearch/{main.js,manifest.json} "$vault/.obsidian/plugins/fireseqsearch/"
```

Open the vault, enable **fireSeqSearch** in **Settings → Community plugins**, then
click the flame or run **fireSeqSearch: Search notes and topics**. Reload Obsidian
if the plugin was copied while the vault was open.

Start the server as in step 3, with `--notebook obsidian`. Generated pages need the one
from this checkout. `bash run_mac.sh obsidian ~/vault` or `bash run_linux.sh obsidian ~/vault`
does it with the models the author uses. `run.local.env.example` says how to set the paths.
The panel checks that the server reads the vault that is open.

The topic list uses folders, wikilinks and tags. For example,
`[[Coffee/Espresso machine|the machine]]` counts towards Coffee, and links back
to the note keep the entire path. Notes named like `2026-12-13` count as
diary days, in any folder. Templates in the folder configured by the Templates core plugin
remain searchable and are excluded from topic generation.

#### Logseq

Turn on **Settings → Advanced → Developer mode**, then **Plugins → Load unpacked
plugin** and choose the `fireSeqSearch_logseq` folder. Click the flame in the
toolbar (you may have to pin it from the plugins menu), or run *fireSeqSearch:
open or close the panel* from the command palette.

#### Using the panel

The server can write `fireSeqSearchKnowledgeBase/Topic` in your notebook. In
Obsidian this is a Markdown file in a dedicated folder, with YAML properties.
In Logseq it is a namespaced page. It lists subjects with counts and links.
Notes that talk about a subject without a link or tag for it are counted as well,
and the panel lists them. The server never changes your own pages, and generated pages
are never searched or used as sources.

**Make topic list** in the panel writes it, and **Regenerate** writes it again. The
first time can take 15 minutes, and you can close the panel meanwhile. Later runs only
ask the model about new and changed notes. It **replaces the whole `Topic` page, including
your edits**. The previous text is saved next to the server's database, in
`~/.cache/fire_seq_search/<notebook>.kb_backup/`.

A click on the two lines about the models shows the rest. **Start over** forgets the
model's earlier answers and asks everything again, for when the topics are not to your
liking. **Prompts** shows what the model is told. Without the plugin:

```bash
curl -X POST -H 'Content-Type: application/json' -d '{"page":"Topic"}' http://127.0.0.1:3030/kb/generate
curl http://127.0.0.1:3030/kb/status
# Start over: -d '{"page":"Topic","start_over":true}'
```

Click a topic in the panel to see its notes and what each says about it. Click a note to
open it, or Shift-click to open it in a new Obsidian tab or Logseq's sidebar.

What you filed below a topic, such as `[[Food/Restaurant]]`, is listed at the top of it if
it has at least 5 notes. Click it to see only those. The search field finds it by name too.

**Make page** writes a **page of its own** for a topic. You can ask for several, they are
written one after the other. Once there is a page, the app opens it and the panel becomes its
index. The panel says how many newer notes aren't on it yet, and **Regenerate** adds them.

**Ask your notes:** type a question into the search field and press Enter. The chat model
reads the page of the topic it is about, and the panel lists the entries that fit, each with
its notes. Then it picks those that fit from the 60 best search results, and they move to the
top. Each takes 5 to 10 seconds. It can only point at your notes, so it may miss something, but it
doesn't make anything up. Questions about many notes, like "which restaurants do I want to go
back to?", work best if the topic has a page. Without one you still get the picked notes.

**Correct a topic's page as you like, your changes stay** when it is written again:
entries you deleted don't come back, and what you reworded, moved, renamed or added is kept,
as are the properties you gave the page. For that the server keeps a copy of each page next to
its database. If the copy is gone, or the page was written on another computer, the panel asks
before it replaces the page. A note whose entry you deleted is still listed in
the panel. Without the plugin:

```bash
curl -X POST -H 'Content-Type: application/json' -d '{"page":"Poker"}' http://127.0.0.1:3030/kb/generate
```

It reads like the index at the back of a book: short entries sorted into sections, each
with links to the notes it comes from. Entries that say the same again and again, such as
"3rd reload in April", are put together at the end of their section, in Logseq folded. The
first time takes one or two minutes for a hundred notes. `Topic` then links to the page.

In Obsidian, the server groups notes by the target of a wikilink and keeps its
display text for the index. A link in a heading brings along the section below it.
For a block embed such as `![[Daily/2026-12-15#^bean-debt]]`, the server reads
the line with the matching block ID from the vault. It follows one level of
embeds and skips ambiguous IDs. A regular link to a block stays a link.
See the [four-topic review](docs/obsidian-topic-review.md) for examples and
remaining limitations.


Chat backends
-------------

`--chat` takes a preset: `local` (spawn llama-server), `ollama[:MODEL]`, or
`openai[:MODEL]`. One chat backend serves both `/ask` and the
generated pages. Search doesn't need it.

### llama.cpp — best quality

The model this project is tuned against is **`Qwen3.5-9B-UD-Q4_K_XL`**. Put
the GGUF at `~/llm/Qwen3.5-9B-UD-Q4_K_XL.gguf` — the default `--chat-model`
path — and the server spawns llama-server for it with `--jinja`, which is what
lets it suppress the reasoning trace. No workaround needed, and it's the
configuration the eval set in `tests/astro_wiki_eval.json` was graded on.

```
fire_seq_search_server --notebook-path ~/vault --notebook obsidian
```

Needs a `llama-server` binary on `PATH` (override with `--llama-server-bin`).
[`scripts/build_llama_server.sh`](scripts/build_llama_server.sh) is a worked
example of building one — Vulkan, on Fedora, via podman — not a required step.
Use `--chat-model` for a GGUF kept elsewhere.

### OpenAI or any other endpoint

```
fire_seq_search_server --notebook-path ~/vault --chat openai:gpt-4o-mini
```

Key via `--chat-api-key` or `FIRE_SEQ_CHAT_API_KEY`. For any other
OpenAI-compatible server, use the granular `--chat-endpoint` /
`--chat-flavour` flags instead of a preset. Base URLs must **not** include
`/v1` — the server appends it.

### Building from source

For development, or to run an unreleased revision:

```
git clone https://github.com/Endle/fireSeqSearch
cd fireSeqSearch/fire_seq_search_server
cargo build --release
```

The binary lands at `target/release/fire_seq_search_server`.

> Want the pre-LLM, keyword-search version? Backend release `0.9` with the
> latest addon — see [`docs/README-pre-llm.md`](docs/README-pre-llm.md).


How it works
------------

```
  notes on disk                    local LLM backend
  (Logseq / Obsidian)              (llama-server / Ollama)
        │                                  │
        ▼                                  │
  chunker  ────────► embeddings ◄──────────┤
        │                                  │
        ▼                                  │
  SQLite store ──► in-memory cosine        │
        │                                  │
        ▼                                  │
   /query  /ask  ◄───────── chat ──────────┘
        │
        ▼
  browser extension appends to search results
```

**Retrieval.** Two rankings of the same chunks — by embedding similarity and by
the query's words — fused by reciprocal rank; no reranker. Embeddings are `bge-m3`
(1024-dim, multilingual, 8K context) at Q4_K_M, pinned so retrieval quality
isn't a moving variable. The index is a flat in-memory `Vec<(ChunkId,
[f32; 1024])>` scanned by brute-force cosine; at ~10K chunks that's under
50ms, which is why there's no ANN structure and no vector database. A page
ranks by its best chunk. Earlier versions also ranked by a one-sentence LLM summary
of each page; on a real notebook that made results worse, so it is gone.

**Chunking** is flavour-aware, because the two apps mean different things by
"a note". In Logseq, top-level bullets are the boundary unit — adjacent ones
greedy-packed to 600 tokens, oversized ones split at descendant boundaries,
with `key:: value` lines, query blocks and SCHEDULED/DEADLINE noise stripped.
In Obsidian, a note under 600 tokens stays whole (notes there are already
concept-granular; splitting them fragments retrieval); larger ones split at
`#` headings, then at paragraphs. Both strip YAML frontmatter and image
embeds, and both prepend the page title so it participates in matching.

**Storage.** SQLite holds `notes` and `chunks` with raw f32 little-endian
BLOBs. It's storage, not a search index — every row hydrates into the
in-memory vector on startup. Changes are detected by mtime as a fast filter
and a Blake3 content hash as truth. Writes are transactional: a note's
`content_hash` is committed only after every one of its chunks embeds
successfully, so a mid-scan failure can't leave rows that the hash fast-path
skips forever.

**Serving.** The LLM transport is OpenAI-compatible HTTP throughout —
`/v1/embeddings` and `/v1/chat/completions` — which is what makes
"spawn llama-server" and "point at Ollama" interchangeable. Indexing never
blocks HTTP: the server binds first, hydrates from SQLite, then scans in a
background task. Refresh is a 10-minute periodic rescan plus `POST /reindex`;
there's no filesystem watcher.

**Endpoints.** `/query/:term` returns ranked page hits. `POST /ask` streams
SSE — sources and confidence first, then answer deltas, then a done frame;
`[N]` citation markers are validated against the retrieved set and anything
invented is reported back rather than shown. `/server_info` exposes config,
version, and capabilities, which the extension uses to hard-floor on a minimum
backend version and soft-gate its UI.

[`CLAUDE.md`](CLAUDE.md) records these as locked decisions, with the rationale
and the alternatives that were considered and rejected.


Known limitations
-----------------

**Thinking models are slow over Ollama.** Qwen3-family models emit a reasoning
trace by default, and the flag that disables it
(`chat_template_kwargs.enable_thinking=false`) is one Ollama rejects — so
even a short answer takes a minute or more. The tested workaround is a
derived model whose chat template prefills a closed `<think></think>` block;
`tests/chat_ollama.sh` uses exactly that, under the name `qwen3-nothink`.
The llama.cpp path has no such problem: it passes `--jinja` and the flag is
honoured. Tracking a real fix in
[#181](https://github.com/Endle/fireSeqSearch/issues/181).


Similar projects
----------------

- [karlicoss/promnesia](https://github.com/karlicoss/promnesia) — broader
  scope; fireSeqSearch only appends notebook hits to search results.
- [Logseq Copilot](https://chrome.google.com/webstore/detail/logseq-copilot/hihgfcgbmnbomabfdbajlbpnacndeihl)


License
-------

MIT (both server and addon). Third-party libraries may have their own
licenses; see source.

LOGO: <https://www.flaticon.com/free-icon/web-browser_7328762> — Flaticon
license. UI icons by manshagraphics —
<a href="https://www.flaticon.com/free-icons/ui" title="ui icons">Flaticon</a>.


Star history
------------

[![Star History Chart](https://api.star-history.com/svg?repos=Endle/fireSeqSearch&type=Date)](https://star-history.com/#Endle/fireSeqSearch&Date)

Provided by <https://star-history.com>
