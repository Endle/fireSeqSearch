// Connects the panel (panel.js), docked to the right side of Logseq, to Logseq and
// to the fireSeqSearch server. The server does all of the work and is the only one
// that writes.

const HEADER = '48px' // Logseq's title bar
const WIDTH = '370px'

const serverUrl = () => (logseq.settings?.serverUrl || DEFAULT_SERVER).trim().replace(/\/+$/, '')

// The server names a hit after its file, `2026_12_31` or `Home___Garden`. The link has
// the title Logseq knows.
function toNote({ title, logseq_uri, top_snippet, near }) {
  const day = /^(\d{4})_(\d\d)_(\d\d)$/.exec(title)
  const lines = top_snippet.split('\n').map((l) => l.replace(/^\s*([-*] )?\s*/, '')).filter(Boolean)
  return { title: new URL(logseq_uri).searchParams.get('page'), date: day && day.slice(1).join('-'), snippet: lines.join(' / '), near }
}

let client
let shown = false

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

// Logseq keeps the text of the block the cursor is in, and saves it over the new
// page as soon as the cursor leaves. So no cursor in a page about to be replaced.
async function leave(name) {
  const uuid = await logseq.Editor.checkEditing()
  const block = uuid && (await logseq.Editor.getBlock(uuid))
  const page = block && (await logseq.Editor.getPage(block.page.id))
  if (page?.name === (GENERATED + name).toLowerCase()) await logseq.Editor.exitEditingMode()
}

// Says how a run ended, for when the panel is closed.
function announce(page, error) {
  if (!error) logseq.UI.showMsg(`fireSeqSearch: ${page} is ready.`, 'success')
  else logseq.UI.showMsg(`fireSeqSearch: ${page} was not written. ${sentence(error)} Nothing was changed.`, 'error')
}

// ---- Where the user is in Logseq.

let opening = 0
const knownAs = {} // the name Logseq has for a page → the title the panel asked for

async function follow() {
  const it = await logseq.Editor.getCurrentPage() // a block, if only that one is shown
  const page = it?.page ? await logseq.Editor.getPage(it.page.id) : it
  const name = page?.originalName || page?.name || '' // no page: the journals, the graph, …
  client.panel.follow({ page: knownAs[name] || name })
}

// What the panel can ask Logseq for.
const host = {
  async open(title, { sidebar } = {}) {
    const turn = ++opening
    const page = await findPage(title)
    if (turn !== opening) return // something else was clicked meanwhile
    if (!page) return logseq.UI.showMsg(`fireSeqSearch: Logseq has no page “${title}” yet.`, 'warning')
    if (sidebar) return logseq.Editor.openInRightSidebar(page.uuid)
    const name = page.originalName || page.name
    knownAs[name] = title
    logseq.App.pushState('page', { name })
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
  makeRoom(true)
  logseq.showMainUI({ autoFocus: false })
  useTheme()
  return client.show()
}

function hidePanel() {
  shown = false
  client.hide()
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

  client = connectPanel(document.getElementById('panel'), {
    host: { ...host, folded: logseq.settings?.folded },
    graph: () => logseq.App.getCurrentGraph(), settings: () => logseq.settings,
    serverUrl, call, toNote, leave, announce,
  })

  logseq.App.onRouteChanged(follow)
  await follow()

  // Logseq was reloaded while a page was being generated: say when it is ready.
  await client.start()
}

logseq.ready(main).catch(console.error)
