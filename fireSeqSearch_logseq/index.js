// A button for the fireSeqSearch server's knowledge base. The server does all of
// the work and is the only one that writes: this starts the job, shows how far
// it is, and opens the page.

const PAGE = 'fireSeqSearchKnowledgeBase/Topic'
const DEFAULT_SERVER = 'http://127.0.0.1:3030'
const POLL_MS = 2000
const GIVE_UP_AFTER = 5 // failed polls in a row

let following = false

const say = (text, status = 'success', timeout = 8000) =>
  logseq.UI.showMsg(`fireSeqSearch: ${text}`, status, { key: 'fireseqsearch-kb', timeout })
const wait = (ms) => new Promise((done) => setTimeout(done, ms))

// Logseq makes the request outside the page. `fetch` would be stopped by the
// browser's cross-site rules, which the server relies on to keep websites out.
async function call(path, body) {
  const server = (logseq.settings?.serverUrl || DEFAULT_SERVER).trim().replace(/\/+$/, '')
  const request = logseq.Request._request({
    url: server + path,
    method: body ? 'POST' : 'GET',
    headers: { 'Content-Type': 'application/json' },
    data: body,
    returnType: 'json',
  })
  const late = wait(10000).then(() => { throw new Error('no answer') })
  return Promise.race([request, late])
}

const lastPart = (path) => (path || '').replace(/[\\/]+$/, '').split(/[\\/]/).pop()

// Why the button can't work right now, or null if it can.
async function problem() {
  let info
  try {
    info = await call('/server_info')
  } catch (e) {
    return 'the server does not answer. Is it running, and is the address in the plugin settings right?'
  }
  if (!info?.capabilities?.includes('kb')) return 'this server is too old to generate pages. Please update it.'
  const graph = await logseq.App.getCurrentGraph()
  const [theirs, ours] = [lastPart(info.notebook_path), lastPart(graph?.path)]
  if (theirs !== ours) return `the server reads the notebook “${theirs}”, but the open graph is “${ours}”.`
  return null
}

async function follow(openWhenDone) {
  if (following) return
  following = true
  try {
    for (let failures = 0; ; await wait(POLL_MS)) {
      let s
      try {
        s = await call('/kb/status')
        failures = 0
      } catch (e) {
        if (++failures < GIVE_UP_AFTER) continue
        return say('lost the connection to the server.', 'error')
      }
      if (s.state === 'running') {
        const count = s.total > 1 ? ` (${s.done + 1} of ${s.total})` : ''
        say(`regenerating Topic. ${s.step}${count}…`, 'success', 0)
      } else if (s.state === 'done') {
        say('Topic is ready.')
        return openWhenDone && openPage()
      } else {
        const why = s.error || 'the server was restarted'
        return say(`Topic was not regenerated: ${why}. Your page is unchanged.`, 'error')
      }
    }
  } finally {
    following = false
  }
}

// Logseq needs a moment to notice a page that wasn't there before; opening it
// too early would create an empty one.
async function openPage() {
  for (let i = 0; i < 15; i++) {
    if (await logseq.Editor.getPage(PAGE)) return logseq.App.pushState('page', { name: PAGE })
    await wait(1000)
  }
}

async function regenerateTopic() {
  if (following) return
  const why = await problem()
  if (why) return say(why, 'error')
  try {
    await call('/kb/generate', { page: 'Topic' }) // already running is fine: follow that job
  } catch (e) {
    return say('the server refused to start.', 'error')
  }
  return follow(true)
}

async function main() {
  logseq.useSettingsSchema([{
    key: 'serverUrl',
    type: 'string',
    default: DEFAULT_SERVER,
    title: 'Server address',
    description: 'Where fire_seq_search_server is running.',
  }])
  logseq.provideModel({ regenerateTopic })
  logseq.App.registerUIItem('toolbar', {
    key: 'fireseqsearch-regenerate',
    template: '<a class="button" data-on-click="regenerateTopic" title="fireSeqSearch: force regenerate Topic"><i class="ti ti-refresh"></i></a>',
  })
  logseq.App.registerCommandPalette(
    { key: 'fireseqsearch-regenerate-topic', label: 'fireSeqSearch: force regenerate Topic' },
    regenerateTopic,
  )
  // Logseq was reloaded while a job was running: pick it up again, quietly.
  call('/kb/status').then((s) => s?.state === 'running' && follow(false)).catch(() => {})
}

logseq.ready(main).catch(console.error)
