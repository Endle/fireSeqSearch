# fireSeqSearch

Local search server + side panels for Logseq and Obsidian. Architecture is **LLM-first**:
dense semantic retrieval over the user's notes, plus LLM-written pages that serve
as an entry point to them. Search itself needs no chat model.

**The goal is to lead to the right page or note, not to answer.** The user wrote the notes,
so finding them is enough.

## Surface area

- `/query/:term` — semantic search, sub-second. Returns ranked `PageHit`s
  (`title`, `logseq_uri`, `score`, `chunk_id`, `top_snippet`).
- `POST /pick` — body `{question}`: `{yes, maybe}`, both lists of `PageHit`, which the chat model
  picks from the best 60 notes of the search. Takes 4 to 10 s, needs no generated page.
- `POST /reindex` — manual rescan trigger.
- `/server_info` — config + indexer counts + version + capabilities. The plugins only use it to
  tell an old server from none.
- `GET /status` — everything the Logseq control panel shows, in one call: both
  models (`up`/`down`/`unknown`), indexer, knowledge base. Advertised as the `status` capability.
- `/query` hits also carry `near`: `false` for a weak match. A search that fails is still
  `[]` with `200`; the plugins then look at `/status`.
- `POST /kb/generate` — body `{"page":"Topic"}`, or the name of a topic on that page
  for a page of its own (`404` if there is no such topic), with
  `"start_over":true` to forget the model's earlier answers about it. Starts a
  background job that force-regenerates the page, or queues it behind the running one:
  `202`, or `409` if this page is already being written or waiting. `GET /kb/status` — `{state, step, done, total, file, previous, error, …}`.
  `GET /kb/prompts` — the prompts of each page, read-only, for the panel.
  `GET /kb/topics` — the topics with their number of notes, `null` without a `Topic` page;
  `GET /kb/topics/:name` — the notes of a topic with what they say about it, and its page
  as sections and entries. With `?sub=Train`, only the notes of that sub-topic. Both are
  worked out from the notes as they are now (`view.rs`), without asking the model.
  `POST /kb/ask` — body `{question, topic?}`: the entries of a topic's page that fit the question,
  `{topic, page, entries, maybe, list, others}`. `page` is `null` if the topic has none. Takes as long
  as the model reads, 3 to 10 s, and a request goes in between two of a page being written.
  `POST /kb/terms` — body `{name}`: `{name, notes, words: [{word, notes}]}`, the words by which the
  notes about a typed name can be found. The model thinks of them in 1 to 2 s.
  `null` if it is a question, a topic already, or in fewer than 5 notes.
  `POST /kb/topics` — body `{name, words}`: defines a topic of the user and starts its page, `202`.
  `400` for a name that can't be a page, or words that no note has.
  Both Logseq and Obsidian advertise the `kb` capability.
- `POST /highlight` — dormant, nothing uses it.

## Locked decisions — don't relitigate without strong evidence

### Retrieval

- **Embedding:** `bge-m3` (1024-dim, multilingual, 8K context), Q4_K_M GGUF.
  Chosen to take retrieval quality off the debug list.
- **Index:** flat in-memory `Vec<(ChunkId, [f32; 1024])>`, brute-force cosine.
  No ANN, no vector DB. ~10K chunks fits under 50ms.
- **Storage:** SQLite (`notes` + `chunks`, raw f32 LE BLOBs). Storage, not a
  search index — all rows hydrate into the in-memory vec on startup.
- **Change detection:** mtime as fast filter, Blake3 `content_hash` as truth.
- **Ranking:** a note ranks by its best chunk: reciprocal rank fusion of the dense
  ranking and the word search (`word_search.rs`, BM25 over pairs of characters for Chinese).
  The word search reads all text each time, so there is no second index. The fused
  `score` only knows ranks; how good a match is (`near`) comes from the
  cosine `similarity`.
- **A word match counts by its `share`**, the part of the question that the chunk has. Measured
  2027-01-01 on the author's notebook (278 searches, 71 pages; right page in the top 5 for
  details / gist / vague / the other language): only the whole question word for word, as it
  was: 85/76/54/70. BM25 with full weight: 92/77/52/63, as a question in English finds Chinese
  notes by a few common words. By share: 90/77/59/75. BM25 alone: 93/70/41/43, and with
  search words that Qwen4 thought of, 90/79/58/61.
- **A note whose title is the question comes first.** In AstroWiki, without this rule, longer notes
  that repeat the words went past it. There, a part of a title or its words in another order
  find the page in 86% of searches, 59% before.
- **The question inside of other words** doesn't count as found word for word: "ai" is in 1,165
  of the author's 2,639 chunks and a word in 56. So a question of up to 3 characters has to be
  a word of its own, and a longer one the beginning of a word; inside of one ("book" in
  "facebook") it comes last. Measured 2027-01-02 with 60 words each: hits that have the word
  went from 1.9 to 5.8 of 10 for 2 or 3 letters, and from 6.0 to 7.2 for 4 to 6. The 278
  searches gave the same results. Send those one at a time: with several at once the
  embeddings differ a little, and so does the order.
- **No page summaries.** They used to be a third ranking signal and the text in the
  results. Measured 2026-12-31 on the author's notebook (211 searches, 71 pages):
  without them the right page is in the top 5 in 72% of searches instead of 64%.
  They lose detail, and most notes are one chunk anyway. The `summary*` columns of
  older databases are left alone and unused.
- **Snippets are embedded in advance** (`indexer/snippets.rs`, table `snippets`). A search
  shows the bullet of a chunk that is closest to the question, and embedding the 25 to 48
  bullets of ten hits took 3 to 5 s on a CPU. They are prepared after each scan, in small
  batches so that a search needn't wait long, and a new scan stops this. Keys are hashes of
  the text, so nothing needs a version. What isn't ready yet is embedded by the search.
  Choosing by the words of the question instead was faster too, but picked another bullet
  in 10 of 51 cases.
- **`CHUNKER_VERSION`** in `store.rs` — bump it when chunker logic changes.
  Stale chunks otherwise hash-match and skip re-embedding forever.

### Chunking (flavour-aware via `--notebook obsidian`)

- **Logseq:** top-level bullets are the boundary unit; stub-only `-`/`*`
  lines dropped; adjacent bullets greedy-packed to `CAP_TOKENS = 600`;
  oversized units split at descendant-bullet boundaries. Strips `key:: value`,
  `#+BEGIN_QUERY ... #+END_QUERY`, SCHEDULED/DEADLINE/CLOSED continuation
  lines, and "Journal Template" parent bullets.
- **Obsidian:** single chunk per note when total ≤ `CAP_TOKENS` (notes are
  concept-granular; splitting them fragments retrieval). Big notes fall back
  to splitting at `#` ATX headings, then paragraph-splitting oversized
  sections. `#tag` (no space) is not a heading.
- **Both:** YAML frontmatter stripped, image embeds stripped (`![[…]]` +
  `![…](…)`), chunk text is `# {page_title}\n\n{body}` so the title
  participates in retrieval.

### Walker (flavour-aware)

- **Logseq:** `pages/` + `journals/` only. `logseq/` and `assets/` skipped by
  construction.
- **Obsidian:** recursive walk over the vault; skips any dot-prefixed
  directory (`.obsidian/`, `.git/`, `.stversions/`, …) and `trash/`.
- **Both:** the `fireSeqSearchKnowledgeBase` namespace (`KB_NAMESPACE`) is never
  indexed. It holds LLM-generated pages; indexing them would show
  the model's own output as the user's notes.

### URI generation

- **Logseq:** derived from page title (flat layout — basename is enough).
- **Obsidian:** derived from `rel_path` (minus `.md`). The `file=` query
  param MUST carry the directory prefix as `%2F` segments — otherwise
  `obsidian://open` fails on nested notes or opens a basename collision.

### LLM serving

- **Transport:** OpenAI-compat HTTP. Embed `/v1/embeddings`, chat
  `/v1/chat/completions`.
- **Backend:** subprocess `llama-server` by default; `--embed-endpoint` /
  `--chat-endpoint` point at a pre-running server (Ollama, remote llama) as
  a first-class alternative. `--chat <preset>` is shorthand for the common
  hosted cases — `local` (spawn), `ollama[:MODEL]`, `openai[:MODEL]` — and
  expands to the endpoint + flavour + model-name; it's mutually exclusive with
  the granular `--chat-endpoint`/`--chat-flavour` flags. Preset grammar +
  parsing live in `main.rs` (`parse_chat_preset`).
- **Embed model is zero-config:** with no `--embed-model` and no
  `--embed-endpoint`, the server auto-downloads a pinned `bge-m3` llamafile
  (URL + SHA-256 in `llm_backend/model_fetch.rs`) into
  `~/.cache/fire_seq_search` and spawns it. The `.llamafile` extension is what
  switches `process.rs` into llamafile mode (no `--model` arg). An explicit
  `--embed-model PATH` overrides; bump all three pin constants together.
- **One chat backend, shared between picking and the generated pages.** Deliberate —
  one process to warm, one set of args to tune. If quality demands more, the
  lever is `--chat-endpoint` pointed at a bigger server, which upgrades both
  paths at once. Don't fork the chat path.
- **Embed backend args:** `--embedding -ub 8192 -b 8192 -c 8192 -ngl 99`
  injected by default. `-ub 8192` is required — llama-server's default
  512-token ubatch rejects packed chunks with HTTP 500.
- **GPU:** Vulkan, not ROCm. gfx1102 + ROCm 6.4 on Fedora is rough; Vulkan
  works on stock Mesa 25.3+. We build llama-server in podman/Fedora 43
  (`scripts/Containerfile`, `scripts/build_llama_server.sh`).

### Indexing lifecycle

- Cold start is non-blocking — HTTP up immediately, indexer hydrates from
  SQLite, then `scan_once` in a background task.
- Refresh: 10-min periodic + `POST /reindex`. No filesystem-watch dep.
- **Transactional**: `upsert_note` only fires after embeddings succeed for
  all of a note's chunks. Prior versions committed `content_hash` before
  chunks, leaving orphan rows whose hash-match fast-path then skipped
  re-embedding forever.

### Knowledge base (LLM-written pages, `src/knowledge_base/`)

- **Generated pages** go only in the `fireSeqSearchKnowledgeBase` namespace in
  Logseq's `pages/` or in the vault's root `fireSeqSearchKnowledgeBase/` folder.
  Obsidian pages use YAML properties, Markdown headings and vault-relative wikilinks.
  Obsidian topic generation skips the configured templates folder. A request can
  only name `Topic`, a topic in the memory file or one on `My topics` (`KbJob::find`), never a path.
- **One form inside, two outside.** Pages are made, merged with the user's edits and read
  for the panel as Logseq outlines. `obsidian::outline` turns a page of a vault into one and
  `obsidian::markdown` turns it back; no other code knows how a vault's page looks. What the
  user can write only in Markdown (paragraphs, tables, numbered lists, `###`) is a block
  with `NO_BULLET` in front there. Obsidian indents with tabs and the server with four
  spaces, so count columns.
- **A topic's page is only replaced if it has `fsq-entries`.** A few of the author's
  pages come from a prototype and are corrected by hand.
- **Generate = force regenerate.** `Topic` is replaced, hand edits included. The
  old text is first copied next to the database (`<db>.kb_backup/`). A failed job
  leaves the page alone.
- **The page of a topic keeps the user's edits** (`edits.rs`), as in a merge: `<db>.kb_written/`
  has the page as the server alone would have it, so what differs is from the user and is
  done to the new version. Nothing else is stored, so the edits survive another model and a
  start over. Deleting an entry is how the user says "not about this": it stays away, and the
  note stays in the topic. In doubt the user's line is kept, even next to a similar one.
  Sections are followed by what is in them, if the user or the server names them anew.
  A heading that the user worded stays, also if the server has nothing for it any more.
  Read the page after the model has answered, not before: that takes minutes.
  A copy only counts if its `fsq-updated` is that of the page (`KbJob::original`). It is in
  `~/.cache`, so it can be gone, or from another computer or a notebook of the same name.
  Without it the edits can't be told, and the panel asks before it replaces the page.
  Changing `edits.rs`? Try random edits on real pages in both forms, that found what the
  tests didn't: a part that both the user and the server had renamed was lost with all in it.
- **Few entries for one note** (`combine`): at most 1 for an article or a paper by
  someone else (`is_clipped`), 3 for other pages, 6 for a diary day, 12 for a page that
  lists things by date (`is_log`). The model reads a
  long note in parts and doesn't know that they belong together: a clipped article gave
  25 entries in 4 places, and 19 notes gave 225 of the 357 entries of a page. So the
  entries of such a note are shown to it together once more. Letting it choose the best
  ones instead kept details and lost the subject. Days got 6 because 3 lost whole
  subjects. Lists got 12 because 3 turned a page with a list into the name of its kind. A higher
  limit alone gives only categories there; the prompt has to ask for names.
- **Repeats are folded** (`repeats.rs`): "2nd refill in July" (made up) and 51 more like it came first in
  a section and buried what mattered. They are the last part of their section now, `collapsed::`, with
  all their links; one of them is filed for all. Found by code alone: without numbers and dates, every
  word of an entry has to be in 3 of a group of 8 or more. In 1,841 entries of six real pages that found one
  group, all 52 right. Embeddings found 66, but hid entries that said something more.
- **The model sometimes thinks out loud** even with thinking turned off ("The user wants
  me to …"), and its answers are remembered. So a reply that is taken over as free text
  needs a check like `usable` and `usable_entries`, for new and for remembered answers,
  and is asked for again in another order: the same question gets the same answer.
- **A section has an explanation** (`Sections::about`, not on the page), and an entry is
  filed with the title of its note, even if that is a date. With the bare names 71 of 200
  entries of one page were in the wrong place, and "Other" was almost never used: a
  section named after a website was taken for small talk and got all sorts of things. Of 77
  wrong ones (the same question again), titles alone left 60, explanations alone 56, the
  stricter question alone 47, all three 21. Names the model explains itself left about 10.
  The title of a clipped article goes without its website (`subject`).
- **No long lists of bare links.** `Topic` used to link every note found by its text:
  2,253 links, so half of all diary days had it among their linked references, each time
  with the whole block of a hundred dates. Now `Topic` and the topic pages only give the
  number, and the panel shows the notes. An entry on a topic page does link to its notes:
  there the backlink says something.
- **A new page is linked from `Topic` at once** (`with_page_link`): one line is added, and
  the rest of `Topic`, hand edits included, stays.
- **The page is the only store of its entries.** The panel reads them back from the
  Markdown (`view::sections`), so hand edits show up in it. It reads the prototype's form
  too; those pages have `fixed`, and the panel has no Regenerate there.
- **`edited`** is the number of lines that the user changed, also before the last run. Folding
  a block is not an edit. `fresh` is the number of notes that came to the topic after it was
  written: neither linked in `<db>.kb_written/` nor among the texts it was made from.
- **A queue, not parallel jobs:** there is one chat model. Queue and failures are in memory
  only, so a restart drops them, and the plugin then says that the page was not written.
- **The model is asked once** (`memory.rs`, `<db>.kb_memory.json`). Two runs over the
  same notes gave half of the loose notes other topics and swapped a whole topic. So
  topics, left-out labels and sorted texts are remembered, and a run asks only about
  what is new: a label past 10 notes or twice as big as when it was asked about, a
  changed text, a text whose topics are all gone, or every text again if there is a
  new topic (its old answer stands).
  A label filed under a topic stays there until *Start over*. Changed prompts don't
  reach old answers either, so start over when testing one.
- **Names.** *Label*: a link, tag or page title, sub-pages counted under it. *Label
  index*: all labels with their notes, made by code alone. *Candidate*: a label with
  ≥10 notes. *Topic*: an accepted candidate plus the labels filed under it; *listed*
  with ≥15 notes. *Loose note*: no listed topic reaches it through a label.
  *Sub-topic*: what the user filed below a topic (`Travel/Train`), with ≥5 notes.
- **Sub-topics are only shown in the panel**, in its search and at the top of their topic,
  not on its first screen: that would add 124 rows to 39. The model isn't asked about them. They get a page only
  if the user asks for one, by becoming a topic of the user with its label as the word (`- Train: Travel/Train`).
  So it has the notes that the panel shows for it, and not each one with the word "air".
  Looked into 2027-01-01 for the biggest five (30 to 85 notes): the page of the topic has all their
  notes already, mostly in one section. And the number of notes says little: the biggest was the same small record, 85 times.
  Searching for the name of one used to give 10 of its 44 notes. Notes
  found by their text count for the topic only.
- **Topics of the user** (`own.rs`) are lines on the page `My topics`, `- Hades2: hades, hades2`. The server adds or
  changes one line there and never writes the page anew, so it survives a start over and another model. They are for
  what has too few labels to be found: 34 notes mention one game and 3 have its label. Their notes are those with one of
  the words (`has_word`: whole words, and from 4 letters on also with a number or an s behind: "hades" in "hades2",
  "tire" in "tires" but not in "tired"). Nothing is sorted by its text for them, so a page takes half a minute and
  needs no `Topic` list. If the model has a topic of the same name, that gets the notes as well.
- **Pages may overlap**, the author's wish: Hades2 takes nothing from Games, nor Train from Travel. Don't remove
  doubles between pages. The panel lists such a topic under the one that has at least half of its notes,
  and its screen links there ("Also in Coffee, 36 notes").
  One step of indentation is enough there, the author doesn't need a good hierarchy.
- **One click makes the page** of a typed name. A form to check the words first was built and put off by the author as
  too heavy, so the words have to be good without it, and are corrected on `My topics`.
- **The model only thinks of words, code counts them** (`own::offer`). Words in no note, in over 5 times as many
  as the name itself (twice for two letters), or with another of the words in them are left out. The 5 is there for
  a short form that means something else as well (38 notes, its name has 6) and for what the thing belongs to (65), while
  good words have about 3 times as many as what was typed. Asking for no unusual abbreviations lost right ones. Measured
  2027-01-02 with 12 names: 109 notes as typed, 273 with the words, and 68 of 105 sampled new ones were right, by
  Qwen4's own judgement and before whole words were required. For questions the words were useless (0 of 20), so those
  are not sent (`is_name`).
- **Code counts, the model judges.** Every candidate is asked about; the model only
  says whether its notes are a subject (majority of up to five answers, on different
  excerpts), and merges and describes.
  Don't ask it for a list of topics: it echoes the labels, and what it skips is lost.
  Replies are matched back to known names; unplaced labels are listed on the page.
  Two rules overrule it: `GTD`, `Habit` and `quick capture` are never topics (as one,
  `GTD` kept its notes from being sorted by their text), and two topics with ≥20
  notes each are never joined.
- **Recall before precision.** `Topic` is an entry point: a missing note is worse
  than an extra one. Links and tags are right about nearly every note that has them,
  but over a third of the notes with text have none that name a subject. So loose
  notes are sorted by their text (`sort_by_text`), all of it, in parts of 600
  characters, and what fits nowhere is listed too. Topics too small to be listed take
  part, and their loose notes count towards the 15. `fsq-notes` on the page says how
  many notes it leads to.
- **Labelled diary days are sorted by their text too**, without the lines around their
  labels: a day labelled with one subject can go on about another. In parts of 300 characters with
  a question of its own (`SORT_DAYS`): a sample of 40 days gained 62 topics, of which
  about 42 right and 6 wrong, against 38 and 14 of 76 with the question for loose notes
  on the whole day. Not done for pages: of 20, 6 gained one, nearly all a neighbouring
  subject.
- **The page of a topic is an index** (`entries.rs`), like at the back of a book, not a
  summary: the model writes entries of 3 to 12 words for each passage, names sections
  and files the entries; code adds the links. Approved by the author on two pages.
  Read are all of the user's own pages under the topic (`Pet/food`), which are linked
  at the top whatever the model says, the lines around a label in other notes, and the
  texts that were sorted into the topic.
  A note without an entry is read once more for a short mention, in the words of the
  note (66 → 79 of 88 notes of one topic; asking the first question again gave 2).
  How many are still without one is said at the end. Entries and sections are
  remembered; sections are named anew once there are half as many entries again.
  `plain()` takes out what Logseq would act on: a copied `TODO` would turn up in the
  user's task queries.
- **Code says which language a passage is in** (`language`, `MARKED_LANGUAGE`), if a topic has Chinese notes: among those the
  model writes about English ones in Chinese too. Measured 2027-01-02. On five requests that are mostly English: 39 of 59
  entries for English passages were in Chinese, and 2 of 63 with the mark. On two whole pages: 18 of 236 entries for Chinese
  notes were in English, now 1 of 239; 38 of 58 for English notes were in Chinese, now 34 of 60, so a short English to-do
  among Chinese ones still gets a Chinese entry. Sentences that leave it to the model fixed one and broke the other, and
  even the examples in the prompt change this, so compare before changing one. In a notebook in one language nothing is
  marked. Vaults have their own prompt and no marks.
- **A question goes against a page** (`questions.rs`), the author's idea. The model sees all entries
  with numbers and answers with numbers, so it can't make anything up, and a list with links is
  what the old `/ask` lacked: that missed notes and explained things out of the model's own knowledge.
  The topic comes from the notes that the search finds (right in 85 of 100 searches, 18 of 18 broad
  questions within two). Asked for the topic by name, the model was right in 64.
  Two lines, YES and MAYBE: with one line it always filled up the 40 that it may name.
  Measured 2027-01-01 with 18 broad questions, each note judged on its own (found / right, at 19 or 20
  notes): the search 43/58%, a page 52/74%, the model picking from the texts of 60 search results, without
  any page, 52/71%. The two find different notes: asked separately and put together 73/68% with 28 notes,
  against 58/52% for 30 of the search. Both in one prompt is worse than either (39%). For one certain note, the
  picks bring it to the top 5 in 84% of 96 searches instead of 69%. So Enter in the panel does both, the page first
  (`/kb/ask`, then `/pick`). What wasn't picked stays below: the right note was in YES in 86%.
  Most notes that a page misses do have an entry, which doesn't say what was asked. Adding the
  sub-topic or the name of its page to each entry didn't help.
- **Tried and dropped** (2026-12-31, author's notebook): PageRank instead of counting
  notes (diary days link out and nothing links back, so it lifts one-off labels); only
  sorting notes that contain a label's name (loses 42% of them); frequent words as
  extra candidates (65 of 235 accepted, no subject that wasn't there already).
- **The panel shows the real prompts:** `topics::PROMPTS` holds the constants that
  are sent, and a test fails if a prompt is missing there. `entries::PROMPTS` is served
  and shown too, or `VAULT_PROMPTS` for Obsidian.
- **Vaults have prompts and checks of their own** (`VAULT_ENTRIES`, `VAULT_COMBINE`,
  `supported`, `compact_passage`), tuned on a fictional English vault, see
  `docs/obsidian-topic-review.md`. A rejected entry is a lost one, so a check must not be
  stricter than the notes: amounts are compared as numbers ("$1,000" is "1000 CAD"), and
  Chinese words are counted by characters.
- **No CORS headers.** `/kb/generate` takes JSON only, so a website would need a
  preflight that never succeeds. The plugins use `logseq.Request` and Obsidian's
  `requestUrl` to make requests outside the browser.

- **Nothing from the author's notebook in this repository**, which is public: examples in prompts, tests, comments and
  here are made up, and checked against the notebook. The panel shows the prompts to everybody.

## Don't propose these

- **ANN indexing** (HNSW, faiss). Brute-force cosine over ~10K vectors beats
  maintaining an ANN structure at this scale.
- **Vector database** (Qdrant, Chroma). SQLite + in-memory Vec is enough.
- **Filesystem-watching** (notify, inotify). 10-min periodic + `/reindex`
  covers the use case.
- **Server-side HTML rendering** of results. The panel renders.
- **tantivy, or a stored word index.** The word search reads 2 MB of text in well under 0.1 s.
- **Per-chunk LLM context blurbs** (Anthropic-style contextual retrieval).
  Most notes are a single chunk already, and page summaries made ranking worse.
- **Late chunking** (Jina). Requires per-token hidden states that
  llama-server's `/v1/embeddings` doesn't expose.
- **Forking the chat path** into separate models for picking and generated pages.
- **Written answers.** `/ask` was removed 2027-01-02, for 2.0: 4 of 14 of its answers said that there is no such
  note though there was. The author thinks it is too hard for a 35B model, and not needed. So no guide with
  example questions either.
- **A browser extension.** `fireSeqSearch_addon` was deleted 2027-01-02. There is no automatic update, so
  breaking changes between 1.0.1 and 2.0 are fine.

## Where things live

- Indexer + chunker + store: `fire_seq_search_server/src/indexer/`
- Questions to the topic pages, and picking from the search: `fire_seq_search_server/src/knowledge_base/questions.rs`
- Topics that the user defines: `fire_seq_search_server/src/knowledge_base/own.rs`
- Query path: `fire_seq_search_server/src/semantic_query.rs`, `word_search.rs`
- URI generation: `fire_seq_search_server/src/post_query/`
- Knowledge base: `fire_seq_search_server/src/knowledge_base/`
- `/status`: `fire_seq_search_server/src/http_client/status.rs`
- Side panels share `fireSeqSearch_logseq/panel.js` and `panel.css` from the
  author's design. Don't redraw them. `client.js` connects the panel to the server,
  and its pure `describe()` turns `/status` into words. Each plugin's `index.js`
  supplies platform-specific navigation and HTTP requests.
- Logseq loads the scripts directly. Its `Request` doesn't reject on an error status,
  only if the reply is not JSON, so an endpoint for the plugin should refuse without
  a JSON body.
- Obsidian desktop loads the bundle from `python3 fireSeqSearch_obsidian/build.py`.
  See the README for installation. Test both with `node --test tests/*plugin.test.js`.
  The server keeps the vault's path as it was given, because its last part is the name in
  `obsidian://open`. The plugin resolves links before it compares: on Fedora's immutable
  desktops `/home` is one.

## Running

- **Logseq:** `bash tests/run_logseq.sh` (defaults to `~/logseq`; override with
  `FIRE_SEQ_LOGSEQ_PATH`)
- **With Qwen4:** `bash run_mac.sh` or `bash run_linux.sh`, for `~/logseq`. With `obsidian` and
  a vault path behind it, for a vault (default `../mock-obsidian-notes/mock`). Paths are set by
  environment variables or in `run.local.env` (not committed), see `run.local.env.example`.
- **Linux (16 GB AMD card):** Qwen4-35B-A3B runs on Strata, which takes the whole card, so
  bge-m3 runs on the CPU. The script stops Strata when the card is nearly full, as the desktop
  froze without that.
- **Mac (Apple Silicon):** runs Qwen4-35B-A3B (UD-IQ2_S, ~14 GB of memory)
  and bge-m3 on a Metal `llama-server`. Use a bge-m3 GGUF: on an M5
  the pinned llamafile ran on the CPU, which is far slower. It holds that GGUF, `unzip`
  gets it out.
- **Version:** `2.0`, then `2.1`: no third number. `Cargo.toml` and the manifests of the two
  plugins have to have one, which stays 0, and `VERSION` in `lib.rs` is what people are shown.
- **Tests:** `cd fire_seq_search_server && cargo test --all-targets`
  Needs Rust 1.89. `tests/launch.rs` starts the real server with `stand_in_llama_server.py` in
  place of the models, and is the quickest way to see whether everything still starts.
- **CI** runs on pushes to `master` and `dev/**` and on PRs: all tests on Linux, macOS and
  Windows, and the plugin tests. Jobs with real models (`live-llm.yml`) only for `master` and PRs.
- **/query smoke:** `.claude/agents/fsq-smoke.md` (Logseq, boots
  `tests/run_logseq.sh` against `~/logseq`). Obsidian is scripted:
  `bash tests/run_smoke.sh [llamacpp|ollama] [lite|full] [query]` composes a vault
  provisioner (`tests/vault_*.sh`) + a chat provisioner (`tests/chat_*.sh`, one per
  flavour) with the flavour-agnostic `tests/obsidian_smoke.sh`.
  - **lite** — committed `tests/astro-wiki-lite` fixture (2 notes). Fast and hermetic;
    asserts walker parity, URI integrity. Proves the plumbing only:
    with 2 notes there is nothing to outrank, so it says nothing about ranking.
  - **full** — the real `AstroWiki_2.0` vault (~366 notes), cloned + cached under
    `~/.cache/fire_seq_search`, pinned to the revision `tests/astro_wiki_eval.json`
    was tuned against. The **only** mode that can grade score
    priority: every gold query has a near-miss neighbour in the corpus (Compton vs.
    Inverse-Compton, Oort Cloud vs. Oort Constants). Grading runs through
    `tests/eval_retrieval.py --set`; a right-page-but-outranked result is a WARN,
    a right-page-missing result is a FAIL.

  `.claude/agents/obsidian-smoke.md` drives both and judges snippet
  *quality* — the part the script can't assert.
- **Eval regression set:** `tests/eval_retrieval.py` (without `--set` it takes the
  author's own searches from `private_notes/logseq_eval.json`, not committed; `--set FILE --base URL` runs a portable set, e.g.
  `tests/astro_wiki_eval.json` for the Obsidian full smoke)
- **Manual HTTP client** for a live server on `127.0.0.1:3030`: `tests/test_endpoints.py <query>`
  renders `/query` hits.
