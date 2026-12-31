// A control panel for the fireSeqSearch server, docked to the right side of
// Logseq. It shows what `GET /status` says and has a button for each thing the
// server can be asked to do. The server does all of the work and is the only
// one that writes.

const TOPIC = 'fireSeqSearchKnowledgeBase/Topic'
const DEFAULT_SERVER = 'http://127.0.0.1:3030'
const POLL_MS = 2000
const ANSWER_MS = 6000 // the server itself waits up to 2 s for a model
const HEADER = '48px' // Logseq's title bar
const WIDTH = '370px'

const $ = (id) => document.getElementById(id)
const wait = (ms) => new Promise((done) => setTimeout(done, ms))
const lastPart = (path) => (path || '').replace(/[\\/]+$/, '').split(/[\\/]/).pop()
const serverUrl = () => (logseq.settings?.serverUrl || DEFAULT_SERVER).trim().replace(/\/+$/, '')

// ---- What the panel says. No Logseq and no page in here, so it is easy to test.

const number = (n) => n.toLocaleString('en')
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
  const effect = kind === 'chat' ? 'No summaries, answers or generated pages until it is back.' : 'Search does not work until it is back.'
  const fix = model.managed ? 'The server started it, so restart the server.' : 'Start it, and the server carries on by itself.'
  return {
    text: `The ${kind === 'chat' ? 'chat' : 'embedding'} model does not answer at ${model.address}: ${model.error}. ${effect} ${fix}`,
    command: kind === 'chat' && !model.managed ? command : '',
  }
}

// Many pages usually fail for one reason, so each reason is said once.
function byReason(failures) {
  const pages = new Map()
  for (const { page, error } of failures) {
    const reason = error || 'the reason was not recorded'
    pages.set(reason, [...(pages.get(reason) || []), page])
  }
  return [...pages].map(([reason, names]) => `${names.join(', ')}: ${reason}`)
}

// `status` is the server's answer, or 'down' or 'old'.
function describe(status, { graph, server, serverCommand, modelCommand, now }) {
  if (status === 'down') {
    return {
      headline: ['bad', 'Not running'],
      problems: [{
        text: `The server does not answer at ${server}. Start it, or correct the address in the settings.`,
        command: serverCommand || `fire_seq_search_server --notebook-path "${graph?.path || '/path/to/your/graph'}"`,
      }],
    }
  }
  if (status === 'old') {
    return { headline: ['bad', 'Too old'], problems: [{ text: 'This server is too old for the control panel. Please update it.' }] }
  }

  const { models: { chat, embed }, indexer, summarizer, kb } = status
  const problems = []
  const [theirs, ours] = [lastPart(status.notebook_path), lastPart(graph?.path)]
  const wrongGraph = theirs !== ours
  if (wrongGraph) problems.push({ text: `The server reads the notebook “${theirs}”, but the open graph is “${ours}”.` })
  if (chat.state === 'down') problems.push(modelProblem('chat', chat, modelCommand))
  if (embed.state === 'down') problems.push(modelProblem('embed', embed))

  const view = { problems }
  view.server = `Version ${status.version}, up ${duration(now - status.started_at)}`
  view.notebook = status.notebook_path
  const model = (what, m) => [{ up: 'ok', down: 'bad' }[m.state], `${what}: ${m.name}${m.state === 'unknown' ? ' (not used yet)' : ''}`]
  view.chat = model('Chat', chat)
  view.embed = model('Embedding', embed)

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

  if (summarizer) {
    const { ok, pending, failed, state, detail, failures } = summarizer
    view.summaries = `${number(ok)} of ${number(ok + pending + failed)} done`
    // With nothing left to do, "paused" would read as the reason for a failed page.
    const doing = { working: `Now: ${detail}`, paused: 'Paused while a page is generated.', waiting: 'Waiting for a model.' }[state] || ''
    view.summariesMore = pending ? `${number(pending)} to go. ${doing}` : ''
    view.failures = failed ? [`${plural(failed, 'page')} failed earlier. Press Retry to try again.`, ...byReason(failures)] : []
    if (failed > failures.length) view.failures.push(`and ${number(failed - failures.length)} more`)
    view.canRetry = failed > 0
  }

  const running = kb?.job.state === 'running'
  if (kb) {
    const { job } = kb
    const page = kb.pages.find((p) => p.page === 'Topic')
    const written = page?.updated ? `Written ${page.updated}` : ''
    if (running) {
      view.topic = job.total > 1 ? `${job.step}, ${job.done + 1} of ${job.total}` : job.step
      view.topicBar = [job.done, job.total]
      view.topicMore = `Running for ${duration(now - job.started_at)}`
    } else {
      view.topic = !page ? 'Not written yet' : page.topics ? plural(page.topics, 'topic') : 'Written by hand or by an older version'
      view.topicMore = written
    }
    view.topicError = job.state === 'failed' ? `The last run failed, and the page is unchanged. ${job.error}` : ''
    view.canRegenerate = !running && !wrongGraph && chat.state !== 'down'
    view.canOpen = Boolean(page) && !wrongGraph
  }

  view.headline = problems.length ? ['warn', 'Needs attention']
    : running ? ['busy', 'Writing Topic']
    : scanning ? ['busy', 'Scanning notes']
    : summarizer?.state === 'working' ? ['busy', 'Summarizing']
    : ['ok', 'Running']
  return view
}

// ---- Drawing. The elements are never replaced, only filled: a click has to land
// on the same button it started on, even if an update comes in between.

function text(id, value) {
  const [state, words] = Array.isArray(value) ? value : [undefined, value ?? '']
  const el = $(id)
  if (el.textContent !== words) el.textContent = words
  if (state) el.dataset.state = state
  else delete el.dataset.state
}

function bar(id, value) {
  $(id).hidden = !value
  if (value) [$(id).value, $(id).max] = value
}

// Rebuilds a list, but only if it changed.
function list(id, items, build) {
  const key = JSON.stringify(items)
  if ($(id).dataset.key === key) return
  $(id).dataset.key = key
  $(id).replaceChildren(...items.map(build))
}

function element(tag, className, ...children) {
  const el = document.createElement(tag)
  el.className = className
  el.append(...children)
  return el
}

function problemBox({ text, command }) {
  const box = element('div', 'problem', element('p', '', text))
  if (command) {
    const code = element('code', '', command)
    const copy = element('button', '', 'Copy')
    copy.addEventListener('click', async () => {
      getSelection().selectAllChildren(code)
      if (!document.execCommand('copy')) return void (copy.textContent = 'Press Ctrl+C')
      getSelection().removeAllRanges()
      copy.textContent = 'Copied'
      await wait(2000)
      copy.textContent = 'Copy'
    })
    box.append(element('div', 'command', code, copy))
  }
  return box
}

function draw(view) {
  text('headline', view.headline)
  list('problems', complaint ? [{ text: complaint }, ...view.problems] : view.problems, problemBox)
  $('rows').hidden = !view.server
  if (!view.server) return
  for (const id of ['server', 'notebook', 'chat', 'embed', 'notes', 'summaries', 'topic']) text(id, view[id])
  text('notes-more', view.notesMore)
  text('notes-error', view.notesError)
  bar('notes-bar', view.notesBar)
  text('summaries-more', view.summariesMore)
  list('failures', view.failures || [], (line) => element('li', '', line))
  $('retry').hidden = !view.canRetry
  $('topic-row').hidden = !view.topic
  text('topic-more', view.topicMore)
  text('topic-error', view.topicError)
  bar('topic-bar', view.topicBar)
  $('regenerate').disabled = !view.canRegenerate
  $('open').disabled = !view.canOpen
}

// ---- Talking to the server and to Logseq.

let shown = false // the panel is open
let running = false // a page was being generated when we last looked
let watching = false
let complaint = '' // why the last click did nothing

// Logseq makes the request outside the page. `fetch` would be stopped by the
// browser's cross-site rules, which the server relies on to keep websites out.
async function call(path, body, returnType = 'json') {
  const request = logseq.Request._request({
    url: serverUrl() + path,
    method: body ? 'POST' : 'GET',
    headers: { 'Content-Type': 'application/json' },
    data: body,
    returnType,
  })
  return Promise.race([request, wait(ANSWER_MS).then(() => { throw new Error('no answer') })])
}

async function getStatus() {
  try {
    const s = await call('/status')
    if (s?.models) return s
  } catch (e) { /* told apart below */ }
  return call('/server_info').then(() => 'old', () => 'down')
}

// Logseq keeps the text of the block the cursor is in, and saves it over the new
// page as soon as the cursor leaves. So no cursor in a page about to be replaced.
async function leaveTopic() {
  const uuid = await logseq.Editor.checkEditing()
  const block = uuid && (await logseq.Editor.getBlock(uuid))
  const page = block && (await logseq.Editor.getPage(block.page.id))
  if (page?.name === TOPIC.toLowerCase()) await logseq.Editor.exitEditingMode()
}

async function refresh() {
  const [status, graph] = await Promise.all([getStatus(), logseq.App.getCurrentGraph()])
  const job = status.kb?.job
  if (running && job && job.state !== 'running' && !shown) {
    if (job.state === 'done') logseq.UI.showMsg('fireSeqSearch: Topic is ready.', 'success')
    else logseq.UI.showMsg(`fireSeqSearch: Topic was not regenerated: ${job.error || 'the server was restarted'}. Your page is unchanged.`, 'error')
  }
  if (job) running = job.state === 'running' // without an answer, keep looking
  if (running) await leaveTopic().catch(() => {})
  draw(describe(status, {
    graph,
    server: serverUrl(),
    serverCommand: logseq.settings?.serverCommand?.trim(),
    modelCommand: logseq.settings?.modelCommand?.trim(),
    now: Date.now() / 1000,
  }))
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

async function ask(what, path, body, returnType) {
  complaint = ''
  try {
    await call(path, body, returnType)
  } catch (e) {
    complaint = `The server did not accept the request to ${what}.`
  }
  return watch()
}

// Logseq needs a moment to notice a page that wasn't there before; opening it
// too early would create an empty one.
async function openTopic() {
  for (let i = 0; i < 15; i++) {
    if (await logseq.Editor.getPage(TOPIC)) return logseq.App.pushState('page', { name: TOPIC })
    await wait(1000)
  }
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
  complaint = ''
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
    template: '<a class="button" data-on-click="togglePanel" title="fireSeqSearch control panel"><i class="ti ti-flame"></i></a>',
  })
  logseq.App.registerCommandPalette({ key: 'fireseqsearch-panel', label: 'fireSeqSearch: open or close the control panel' }, togglePanel)
  logseq.App.onThemeModeChanged(() => wait(300).then(useTheme)) // the new colours aren't in place yet

  $('close').addEventListener('click', hidePanel)
  document.addEventListener('keydown', (e) => e.key === 'Escape' && hidePanel())
  $('settings').addEventListener('click', () => logseq.showSettingsUI())
  $('scan').addEventListener('click', () => ask('scan the notes', '/reindex', {}, 'text'))
  $('retry').addEventListener('click', () => ask('retry the summaries', '/summaries/retry', {}))
  $('regenerate').addEventListener('click', () => ask('regenerate Topic', '/kb/generate', { page: 'Topic' }))
  $('open').addEventListener('click', openTopic)

  // Logseq was reloaded while a page was being generated: say when it is ready.
  await refresh()
  if (running) watch()
}

logseq.ready(main).catch(console.error)
