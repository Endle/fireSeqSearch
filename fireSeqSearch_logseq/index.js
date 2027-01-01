// Connects the panel (panel.js), docked to the right side of Logseq, to Logseq and
// to the fireSeqSearch server. The server does all of the work and is the only one
// that writes.

const GENERATED = 'fireSeqSearchKnowledgeBase/'
const TOPIC = 'Topic' // the page with the topic list; the others are called like their topic
const DEFAULT_SERVER = 'http://127.0.0.1:3030'
const POLL_MS = 2000
const ANSWER_MS = 6000 // the server itself waits up to 2 s for a model
const SEARCH_MS = 20000 // a search can take 7 s while the computer is busy, and so can reading all notes
const HEADER = '48px' // Logseq's title bar
const WIDTH = '370px'
const DRAWN_MS = 500 // until Logseq has drawn a page

const wait = (ms) => new Promise((done) => setTimeout(done, ms))
const lastPart = (path) => (path || '').replace(/[\\/]+$/, '').split(/[\\/]/).pop()
const serverUrl = () => (logseq.settings?.serverUrl || DEFAULT_SERVER).trim().replace(/\/+$/, '')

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
        command: serverCommand || `fire_seq_search_server --notebook-path "${graph?.path || '/path/to/your/graph'}"`,
      }],
    }
  }
  if (status === 'old') {
    return { problems: [{ text: 'This server is too old for the panel. Please update it.' }] }
  }

  const { models: { chat, embed }, indexer, kb } = status
  const problems = []
  const [theirs, ours] = [lastPart(status.notebook_path), lastPart(graph?.path)]
  const wrongGraph = theirs !== ours
  if (wrongGraph) problems.push({ text: `The server reads the notebook “${theirs}”, but the open graph is “${ours}”.` })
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
const toTopic = (t) => ({ ...t, kind: SECTIONS[t.kind] ?? NO_LONGER_LISTED })

// The server names a hit after its file, `2026_12_31` or `Home___Garden`. The link has
// the title Logseq knows.
function toNote({ title, logseq_uri, top_snippet, near }) {
  const day = /^(\d{4})_(\d\d)_(\d\d)$/.exec(title)
  const lines = top_snippet.split('\n').map((l) => l.replace(/^\s*([-*] )?\s*/, '')).filter(Boolean)
  return { title: new URL(logseq_uri).searchParams.get('page'), date: day && day.slice(1).join('-'), snippet: lines.join(' / '), near }
}

// ---- Talking to the server.

let shown = false // the panel is open
let running = null // the page that was being generated when we last looked
let watching = false
let panel // what fsqPanel() gave us
let shows = '' // the state of the pages and notes the panel was last told about
let failed = {} // page → why its last run failed
let refused = {} // why the last click did nothing: {place, text}

// Logseq makes the request outside the page. `fetch` would be stopped by the
// browser's cross-site rules, which the server relies on to keep websites out.
// Logseq also passes on refusals. Only those without an answer in them fail here.
async function call(path, { body, returnType = 'json', limit = ANSWER_MS } = {}) {
  const request = logseq.Request._request({
    url: serverUrl() + path,
    method: body ? 'POST' : 'GET',
    headers: { 'Content-Type': 'application/json' },
    data: body,
    returnType,
  })
  return Promise.race([request, wait(limit).then(() => { throw new Error('no answer') })])
}

async function getStatus() {
  try {
    const s = await call('/status')
    if (s?.models && (!s.kb || s.kb.queue)) return s
  } catch (e) { /* told apart below */ }
  return call('/server_info').then(() => 'old', () => 'down')
}

// Logseq keeps the text of the block the cursor is in, and saves it over the new
// page as soon as the cursor leaves. So no cursor in a page about to be replaced.
async function leave(name) {
  const uuid = await logseq.Editor.checkEditing()
  const block = uuid && (await logseq.Editor.getBlock(uuid))
  const page = block && (await logseq.Editor.getPage(block.page.id))
  if (page?.name === (GENERATED + name).toLowerCase()) await logseq.Editor.exitEditingMode()
}

// Says how a run ended, for when the panel is closed.
function announce(page, job) {
  const error = failed[page] || (job.state === 'idle' ? 'the server was restarted' : '')
  if (!error) logseq.UI.showMsg(`fireSeqSearch: ${page} is ready.`, 'success')
  else logseq.UI.showMsg(`fireSeqSearch: ${page} was not written. ${sentence(error)} Nothing was changed.`, 'error')
}

async function refresh() {
  const [status, graph] = await Promise.all([getStatus(), logseq.App.getCurrentGraph()])
  const kb = status.kb
  if (kb) { // without an answer, keep looking
    const now = kb.job.state === 'running' ? kb.job.page : null
    failed = kb.failed
    if (running && running !== now && !shown) announce(running, kb.job)
    running = now
  }
  if (running) await leave(running).catch(() => {})
  await rememberCursor().catch(() => {})
  const view = describe(status, {
    graph,
    server: serverUrl(),
    serverCommand: logseq.settings?.serverCommand?.trim(),
    modelCommand: logseq.settings?.modelCommand?.trim(),
    now: Date.now() / 1000,
  })
  if (refused.place in PLACES) view[refused.place] = refused.text
  panel.server(status, view)

  // A page was written or edited, or there may be new notes.
  const state = JSON.stringify([kb?.pages, kb?.failed, status.indexer?.last_scan_at, refused])
  if (kb && shows !== state) {
    if (shows) panel.refresh().catch(() => {}) // the first time, it asks by itself
    shows = state
  }
}

// Looks only while somebody is watching or a page is being generated.
async function watch() {
  if (watching) return refresh()
  watching = true
  try {
    while (shown || running) {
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
  refused = {}
  try {
    await call(path, { body, returnType })
  } catch (e) {
    refused = { place, text: `The server did not accept the request to ${what}.` }
  }
  return watch()
}

async function generate(page, startOver) {
  await leave(page).catch(() => {})
  const body = startOver ? { page, start_over: true } : { page }
  if (page !== TOPIC) return ask(page, 'write it', '/kb/generate', body)
  return ask('topicError', startOver ? 'start over' : 'regenerate Topic', '/kb/generate', body)
}

// What the panel can ask the server for. The top of panel.js says what it expects.
let lastTopic = null
const source = {
  topics: async () => (await call('/kb/topics', { limit: SEARCH_MS }))?.map(toTopic),
  async topic(name) {
    try {
      lastTopic = await call(`/kb/topics/${encodeURIComponent(name)}`, { limit: SEARCH_MS })
    } catch (e) {
      if (lastTopic?.name !== name) lastTopic = { name, notes: 0, list: [], page: null, empty: 'The server did not send the notes of this topic.' }
    }
    const why = refused.place === name ? refused.text : failed[name] && sentence(failed[name])
    return { ...lastTopic, failed: why }
  },
  makePage: (name) => generate(name),
  makeTopics: () => generate(TOPIC),
  startOver: () => generate(TOPIC, true),
  async openTopicPage() {
    const topics = (await source.topics().catch(() => null)) || []
    return { title: GENERATED + TOPIC, links: topics.flatMap((t) => [t.name, GENERATED + t.name]) }
  },
  async search(text) {
    const hits = await call(`/query/${encodeURIComponent(text)}`, { limit: SEARCH_MS })
    // The server also sends an empty list if the search itself failed.
    if (!hits.length && (await call('/status')).models.embed.state === 'down') throw new Error('no search model')
    return hits.map(toNote)
  },
  scan: () => ask('notesError', 'scan the notes', '/reindex', {}, 'text'),
  async prompts() {
    const pages = await call('/kb/prompts').catch(() => null)
    return pages && pages.flatMap(({ page, prompts }) => prompts.map((p) => (page === TOPIC ? p : { ...p, step: `${page}: ${p.step}` })))
  },
  retry: refresh,
}

// ---- Where the user is in Logseq, and the way back.

let here = null // what the panel was last told
let opening = 0
const cursors = {} // page → {block, pos} of the cursor
const knownAs = {} // the name Logseq has for a page → the title the panel asked for

async function today() {
  const d = new Date()
  const day = d.getFullYear() * 10000 + (d.getMonth() + 1) * 100 + d.getDate()
  const found = await logseq.DB.datascriptQuery(`[:find (pull ?p [*]) :where [?p :block/journal-day ${day}]]`)
  return found?.[0]?.[0]?.['original-name'] || 'Journals'
}

// `route` is there when it isn't a page: the journals, all pages, the graph.
async function whereAmI(template) {
  const it = await logseq.Editor.getCurrentPage() // a block, if only that one is shown
  const page = it?.page ? await logseq.Editor.getPage(it.page.id) : it
  const name = page?.originalName || page?.name
  if (name) return { page: knownAs[name] || name }
  const route = (template || '').replace(/^\//, '') || 'home'
  if (['home', 'all-journals'].includes(route)) return { page: await today(), route }
  return { page: sentence(route.replace(/-/g, ' ')).slice(0, -1), route }
}

async function follow(template) {
  const now = await whereAmI(template)
  if (now.page !== here?.page ) delete cursors[now.page] // a new visit
  here = now
  panel.follow(here)
}

// Logseq takes the cursor out of a block when the user clicks somewhere else.
async function rememberCursor() {
  const block = await logseq.Editor.checkEditing()
  const at = block && (await logseq.Editor.getEditingCursorPosition())
  if (block && here) cursors[here.page] = { block, pos: at?.pos }
}

// What the panel can ask Logseq for.
const host = {
  async open(title, { sidebar } = {}) {
    const turn = ++opening
    await rememberCursor().catch(() => {})
    const page = await findPage(title)
    if (turn !== opening) return // something else was clicked meanwhile
    if (!page) return logseq.UI.showMsg(`fireSeqSearch: Logseq has no page “${title}” yet.`, 'warning')
    if (sidebar) return logseq.Editor.openInRightSidebar(page.uuid)
    const name = page.originalName || page.name
    knownAs[name] = title
    logseq.App.pushState('page', { name })
  },
  async back(place) {
    opening++
    const cursor = cursors[place.page]
    if (place.route) logseq.App.pushState(place.route)
    else logseq.App.pushState('page', { name: place.page })
    if (!cursor) return
    await wait(DRAWN_MS)
    logseq.Editor.editBlock(cursor.block, { pos: cursor.pos })
  },
  close: hidePanel,
  settings: () => logseq.showSettingsUI(),
  remember: (folded) => logseq.updateSettings({ folded }),
}

// Logseq needs a moment to notice a page that wasn't there before; opening it
// too early would create an empty one.
async function findPage(title) {
  for (let i = 0; i < 15; i++) {
    const page = await logseq.Editor.getPage(title)
    if (page) return page
    await wait(1000)
  }
  return null
}

async function useTheme() {
  const names = {
    '--back': '--ls-primary-background-color',
    '--raised': '--ls-secondary-background-color',
    '--text': '--ls-primary-text-color',
    '--strong': '--ls-secondary-text-color',
    '--line': '--ls-border-color',
    '--link': '--ls-link-text-color',
  }
  const root = document.documentElement
  try {
    const [values, configs] = await Promise.all([
      logseq.UI.resolveThemeCssPropsVals(Object.values(names)),
      logseq.App.getUserConfigs(),
    ])
    for (const [ours, theirs] of Object.entries(names)) if (values?.[theirs]) root.style.setProperty(ours, values[theirs])
    root.style.colorScheme = configs?.preferredThemeMode === 'dark' ? 'dark' : 'light'
  } catch (e) { /* the colours in panel.css will do */ }
}

// Moves the notes, or the right sidebar if that is open, out from under the panel.
function makeRoom(yes) {
  const style = `
    #app-container:has(#right-sidebar.closed) #main-container,
    #right-sidebar:not(.closed) { margin-right: ${WIDTH}; }`
  logseq.provideStyle({ key: 'fireseqsearch-room', style: yes ? style : '/* closed */' })
}

function showPanel() {
  shown = true
  refused = {}
  makeRoom(true)
  logseq.showMainUI({ autoFocus: false })
  useTheme()
  return watch()
}

function hidePanel() {
  shown = false
  makeRoom(false)
  logseq.hideMainUI()
}

const togglePanel = () => (shown ? hidePanel() : showPanel())

async function main() {
  logseq.useSettingsSchema([{
    key: 'serverUrl',
    type: 'string',
    default: DEFAULT_SERVER,
    title: 'Server address',
    description: 'Where fire_seq_search_server is running.',
  }, {
    key: 'serverCommand',
    type: 'string',
    default: '',
    title: 'Command that starts the server',
    description: 'Shown in the panel when the server is down, ready to copy. Leave empty for the usual command.',
  }, {
    key: 'modelCommand',
    type: 'string',
    default: '',
    title: 'Command that starts the chat model',
    description: 'Shown in the panel when the chat model is down, ready to copy. Not needed if the server starts it.',
  }])
  logseq.setMainUIInlineStyle({
    position: 'fixed', top: HEADER, bottom: '0', left: 'auto', right: '0', width: WIDTH, height: 'auto',
  })
  logseq.provideModel({ togglePanel })
  logseq.App.registerUIItem('toolbar', {
    key: 'fireseqsearch-panel',
    template: '<a class="button" data-on-click="togglePanel" title="fireSeqSearch"><i class="ti ti-flame"></i></a>',
  })
  logseq.App.registerCommandPalette({ key: 'fireseqsearch-panel', label: 'fireSeqSearch: open or close the panel' }, togglePanel)
  logseq.App.onThemeModeChanged(() => wait(300).then(useTheme)) // the new colours aren't in place yet

  panel = fsqPanel(document.getElementById('panel'), { source, host: { ...host, folded: logseq.settings?.folded } })

  logseq.App.onRouteChanged(({ template }) => follow(template))
  await follow()

  // Logseq was reloaded while a page was being generated: say when it is ready.
  await refresh()
  if (running) watch()
}

logseq.ready(main).catch(console.error)
