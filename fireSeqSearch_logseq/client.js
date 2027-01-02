// Shared by the Logseq and Obsidian panels. Each host supplies its own transport and navigation.
const GENERATED = 'fireSeqSearchKnowledgeBase/'
const TOPIC = 'Topic' // the page with the topic list; the others are called like their topic
const MY_TOPICS = 'My topics' // the one with the topics that the user defined
const DEFAULT_SERVER = 'http://127.0.0.1:3030'
const POLL_MS = 2000
const ANSWER_MS = 6000 // the server itself waits up to 2 s for a model
const ASK_MS = 120000 // 5 to 10 s, and more while the model is writing a page
const SEARCH_MS = 20000 // a search can take 7 s while the computer is busy, and so can reading all notes

const wait = (ms) => new Promise((done) => setTimeout(done, ms))
const lastPart = (path) => (path || '').replace(/[\\/]+$/, '').split(/[\\/]/).pop()

// ---- What the panel says. No Logseq and no page in here, so it is easy to test.

const number = (n) => n.toLocaleString('en')
const sentence = (s) => s.charAt(0).toUpperCase() + s.slice(1).replace(/\.?$/, '.')
const plural = (n, word) => `${number(n)} ${word}${n === 1 ? '' : 's'}`

function duration(seconds) {
  const s = Math.max(0, Math.round(seconds))
  if (s < 60) return `${s} s`
  if (s < 3600) return `${Math.floor(s / 60)} min`
  if (s < 86400) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`
  return plural(Math.floor(s / 86400), 'day')
}

function clock(unix, now) {
  const [d, today] = [new Date(unix * 1000), new Date(now * 1000)]
  const time = d.toLocaleTimeString('en-GB')
  return d.toDateString() === today.toDateString() ? time : `${d.toLocaleDateString('en-CA')} ${time}`
}

function modelProblem(kind, model, command) {
  const effect = kind === 'chat' ? 'No answers or generated pages until it is back.' : 'Search does not work until it is back.'
  const fix = model.managed ? 'The server started it, so restart the server.' : 'Start it, and the server carries on by itself.'
  return {
    text: `The ${kind === 'chat' ? 'chat' : 'embedding'} model does not answer at ${model.address}: ${model.error}. ${effect} ${fix}`,
    command: kind === 'chat' && !model.managed ? command : '',
  }
}

// `status` is the server's answer, or 'down' or 'old'.
function describe(status, { graph, server, serverCommand, modelCommand, now }) {
  if (status === 'down') {
    return {
      problems: [{
        text: `The server does not answer at ${server}. Start it, or correct the address in the settings.`,
        command: serverCommand || graph?.command || `fire_seq_search_server --notebook-path "${graph?.path || '/path/to/your/graph'}"`,
      }],
    }
  }
  if (status === 'old') {
    return { problems: [{ text: 'This server is too old for the panel. Please update it.' }] }
  }

  const { models: { chat, embed }, indexer, kb } = status
  const problems = []
  const [theirs, ours] = [lastPart(status.notebook_path), lastPart(graph?.path)]
  const wrongGraph = graph?.matches ? !graph.matches(status) : theirs !== ours || (status.software != null && status.software !== 'Logseq')
  if (wrongGraph) problems.push({ text: graph?.mismatch || `The server reads the notebook “${theirs}”, but the open graph is “${ours}”.` })
  if (chat.state === 'down') problems.push(modelProblem('chat', chat, modelCommand))
  if (embed.state === 'down') problems.push(modelProblem('embed', embed))

  const view = { problems, wrongGraph }
  view.server = `Version ${status.version}, up ${duration(now - status.started_at)}`
  view.notebook = status.notebook_path

  const scanning = indexer?.in_flight
  if (indexer) {
    const { total_notes: total, indexed_notes: done, failed_notes: failed } = indexer
    view.notes = !scanning ? `${plural(total - failed, 'note')} indexed` : total ? `Scanning ${number(done)} of ${number(total)}` : 'Scanning'
    view.notesBar = scanning && total ? [done, total] : null
    view.notesMore = indexer.last_scan_at ? `Last scan ${clock(indexer.last_scan_at, now)}` : ''
    view.notesError = !indexer.error ? ''
      : failed ? `${plural(failed, 'note')} could not be indexed and will be tried again. ${indexer.error}`
      : `The last scan failed. ${indexer.error}`
  }

  if (kb) {
    const { job } = kb
    const running = job.state === 'running' && job.page === TOPIC
    const page = kb.pages.find((p) => p.page === TOPIC)
    const written = page?.updated ? `Written ${page.updated}` : ''
    if (running) {
      view.topic = job.total > 1 ? `${job.step}, ${job.done + 1} of ${job.total}` : job.step
      view.topicBar = [job.done, job.total]
      view.topicMore = `Running for ${duration(now - job.started_at)}`
    } else {
      view.topic = !page ? 'Not written yet' : page.topics ? plural(page.topics, 'topic') + (page.notes ? `, leading to ${page.notes} notes` : '') : 'Written by hand or by an older version'
      view.topicMore = written
    }
    view.topicError = kb.failed[TOPIC] ? `The last run failed, and the page is unchanged. ${sentence(kb.failed[TOPIC])}` : ''
    view.canRegenerate = !running && !wrongGraph && chat.state !== 'down'
    view.canOpen = Boolean(page) && !wrongGraph
  }

  return view
}

const SECTIONS = { Personal: 0, Record: 1, Reference: 2 }
const NO_LONGER_LISTED = 3
const MINE = 4
const toTopic = (t) => ({ ...t, kind: SECTIONS[t.kind] ?? (t.words?.length ? MINE : NO_LONGER_LISTED) })

function connectPanel(element, { host, graph: getGraph, settings, serverUrl, call, toNote, leave, announce }) {
  let shown = false // the panel is open
  let running = null // the page that was being generated when we last looked
  let watching = false
  let shows = '' // the state of the pages and notes the panel was last told about
  let failed = {} // page → why its last run failed
  let refused = {} // why the last click did nothing: {place, text}

  async function getStatus() {
    try {
      const s = await call('/status')
      if (s?.models && s.kb?.queue) return s
    } catch (e) { /* told apart below */ }
    return call('/server_info').then(() => 'old', () => 'down')
  }

  async function refresh() {
    const [status, graph] = await Promise.all([getStatus(), getGraph()])
    if (disposed) return
    const view = describe(status, {
      graph,
      server: serverUrl(),
      serverCommand: settings()?.serverCommand?.trim(),
      modelCommand: settings()?.modelCommand?.trim(),
      now: Date.now() / 1000,
    })
    const kb = status.kb
    if (view.wrongGraph) {
      running = null
      shows = 'wrong notebook'
    } else if (kb) { // without an answer, keep looking
      const now = kb.job.state === 'running' ? kb.job.page : null
      failed = kb.failed
      if (running && running !== now && !shown) announce(running, failed[running] || (kb.job.state === 'idle' ? 'the server was restarted' : ''))
      running = now
    }
    if (running) await leave(running).catch(() => {})
    if (refused.place in PLACES) view[refused.place] = refused.text
    connected = !view.wrongGraph && !!kb
    panel.server(status, view)

    // A page was written or edited, or there may be new notes.
    const state = JSON.stringify([kb?.pages, kb?.failed, status.indexer?.last_scan_at, refused])
    if (connected && shows !== state) {
      if (shows) panel.refresh().catch(() => {}) // the first time, it asks by itself
      shows = state
    }
  }

  // Looks only while somebody is watching or a page is being generated.
  async function watch() {
    if (watching) return refresh()
    watching = true
    try {
      while (!disposed && (shown || running)) {
        await refresh()
        await wait(POLL_MS)
      }
    } finally {
      watching = false
    }
  }

  const PLACES = { topicError: true, notesError: true }

  // `place` is where the panel shows that it was refused: one of PLACES, or a topic.
  async function ask(place, what, path, body, returnType) {
    if (!connected) return refresh()
    refused = {}
    try {
      await call(path, { body, returnType })
    } catch (e) {
      refused = { place, text: `The server did not accept the request to ${what}.` }
    }
    return watch()
  }

  async function generate(page, startOver) {
    if (!connected) return refresh()
    await leave(page).catch(() => {})
    const body = startOver ? { page, start_over: true } : { page }
    if (page !== TOPIC) return ask(page, 'write it', '/kb/generate', body)
    return ask('topicError', startOver ? 'start over' : 'regenerate Topic', '/kb/generate', body)
  }

  // What the panel can ask the server for. The top of panel.js says what it expects.
  let lastTopic = null
  const source = {
    topics: async () => connected ? (await call('/kb/topics', { limit: SEARCH_MS }).catch(() => null))?.map(toTopic) : null,
    async topic(name, sub) {
      if (!connected) return null
      const only = sub ? `?sub=${encodeURIComponent(sub)}` : ''
      try {
        lastTopic = await call(`/kb/topics/${encodeURIComponent(name)}${only}`, { limit: SEARCH_MS })
      } catch (e) {
        if (lastTopic?.name !== name || lastTopic.sub != sub) lastTopic = { name, sub, notes: 0, list: [], page: null, empty: 'The server did not send the notes of this topic.' }
      }
      const why = refused.place === name ? refused.text : failed[name] && sentence(failed[name])
      return { ...lastTopic, failed: why }
    },
    makePage: (name) => generate(name),
    makeTopics: () => generate(TOPIC),
    startOver: () => generate(TOPIC, true),
    openTopicPage: async () => ({ title: GENERATED + TOPIC }),
    openMyTopics: async () => ({ title: GENERATED + MY_TOPICS }),
    async terms(name) {
      if (!connected) throw new Error('not connected')
      const found = await call('/kb/terms', { body: { name }, limit: ASK_MS })
      if (found && !Array.isArray(found.words)) throw new Error('no answer')
      return found
    },
    async define(name, words) {
      if (!connected) throw new Error('The server isn’t connected.')
      await Promise.all([name, MY_TOPICS].map((page) => leave(page).catch(() => {})))
      try {
        await call('/kb/topics', { body: { name, words } })
      } catch (e) {
        // Logseq doesn't say what the server refused, so look whether it is there at all.
        const there = await call('/status').then(() => true, () => false)
        throw new Error(there
          ? 'The server did not take this name. Some characters can’t be in the name of a page.'
          : 'The server didn’t answer. Is it still running?')
      }
      watch()
      return true
    },
    async search(text) {
      if (!connected) throw new Error('not connected')
      const hits = await call(`/query/${encodeURIComponent(text)}`, { limit: SEARCH_MS })
      // The server also sends an empty list if the search itself failed.
      if (!hits.length && (await call('/status')).models.embed.state === 'down') throw new Error('no search model')
      return hits.map(toNote)
    },
    async ask(question, topic) {
      if (!connected) throw new Error('not connected')
      const answer = await call('/kb/ask', { body: { question, topic }, limit: ASK_MS })
      if (!Array.isArray(answer?.entries)) throw new Error('no answer')
      return answer
    },
    async pick(question) {
      if (!connected) throw new Error('not connected')
      const picks = await call('/pick', { body: { question }, limit: ASK_MS })
      return { yes: picks.yes.map(toNote), maybe: picks.maybe.map(toNote) }
    },
    scan: () => ask('notesError', 'scan the notes', '/reindex', {}, 'text'),
    async prompts() {
      const pages = await call('/kb/prompts').catch(() => null)
      return pages && pages.flatMap(({ page, prompts }) => prompts.map((p) => (page === TOPIC ? p : { ...p, step: `${page}: ${p.step}` })))
    },
    retry: refresh,
  }

  let disposed = false, connected = false
  const panel = fsqPanel(element, { source, host })
  return {
    panel,
    async start() { await refresh(); if (running) watch() },
    show() { shown = true; refused = {}; return watch() },
    hide() { shown = false },
    dispose() { disposed = true; connected = false },
  }
}
