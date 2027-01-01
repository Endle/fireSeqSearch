// node --test tests/logseq_plugin.test.js
// Runs the Logseq plugin against stand-ins for Logseq and the panel. No server needed.
const { test } = require('node:test')
const assert = require('node:assert')
const fs = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')

const DIR = path.join(__dirname, '../fireSeqSearch_logseq')
const CODE = fs.readFileSync(path.join(DIR, 'index.js'), 'utf8')
const SERVER = 'http://127.0.0.1:3030'
const NOW = 1_800_000_000

// What a healthy, idle server says; `change` edits a copy.
function status(change = () => {}) {
  const s = {
    version: '1.0.1', notebook_path: '/var/home/me/logseq', started_at: NOW - 750,
    models: {
      chat: { name: 'qwen', address: 'localhost:18081', managed: false, state: 'up', error: null },
      embed: { name: 'bge-m3', address: 'localhost:8082', managed: true, state: 'up', error: null },
    },
    indexer: { total_notes: 2640, indexed_notes: 2640, indexed_chunks: 9, in_flight: false, last_scan_at: NOW - 60, failed_notes: 0, error: null },
    kb: { job: { state: 'idle', step: '', done: 0, total: 0, error: null }, pages: [{ page: 'Topic', updated: '2026-12-31 10:07:21', topics: 35 }] },
  }
  change(s)
  return s
}
const down = (model) => Object.assign(model, { state: 'down', error: 'nothing is running at this address' })

// `answers` maps a path to a list of replies; the last one repeats, an Error is thrown.
async function start(answers = {}, { graph = '/home/me/logseq', editing = null, settings = {} } = {}) {
  const seen = { calls: [], messages: [], opened: [], left: 0, hidden: 0, saved: {} }
  const next = (list) => (list.length > 1 ? list.shift() : list[0])
  const timers = []
  const nothing = () => {}
  const context = vm.createContext({
    console,
    // Only runs out when a test says so, except the limit on a request, which never does.
    setTimeout: (f, ms) => { if (ms < 6000) timers.push(f) },
    document: { getElementById: (id) => id, documentElement: { style: { setProperty: nothing } } },
    // Only remembers what it is told and given.
    fsqPanel: (element, { source, host }) => {
      Object.assign(seen, { element, source, host })
      return { server: (status, view) => Object.assign(seen, { status, view }) }
    },
    logseq: {
      settings: { serverUrl: `${SERVER}/ `, ...settings },
      updateSettings: (s) => Object.assign(seen.saved, s),
      ready: (f) => Promise.resolve(f()),
      provideModel: (m) => Object.assign(seen, m),
      useSettingsSchema: nothing, setMainUIInlineStyle: nothing, provideStyle: nothing, showMainUI: nothing, hideMainUI: () => { seen.hidden += 1 },
      UI: { showMsg: (text) => seen.messages.push(text), resolveThemeCssPropsVals: async () => ({}) },
      Editor: {
        // The block being edited has its page's name as its id.
        checkEditing: async () => editing, getBlock: async (id) => ({ page: { id } }), getPage: async (id) => ({ name: id.toLowerCase() }),
        exitEditingMode: async () => { seen.left += 1 },
      },
      App: {
        getCurrentGraph: async () => ({ path: graph }), getUserConfigs: async () => ({}), onThemeModeChanged: nothing,
        registerUIItem: nothing, registerCommandPalette: nothing, pushState: (_, p) => seen.opened.push(p.name),
      },
      Request: {
        _request: async (r) => {
          seen.calls.push(r)
          const a = next(answers[r.url.replace(SERVER, '')] || [new Error('404')])
          if (a instanceof Error) throw a
          return a
        },
      },
    },
  })
  vm.runInContext(CODE, context)
  const settle = () => new Promise((r) => setTimeout(r, 5))
  await settle()
  return {
    seen, settle,
    later: async () => { for (const f of timers.splice(0)) f(); await settle() },
    // What a click in the panel does.
    press: async (method) => { seen.source[method](); await settle() },
    posts: () => seen.calls.filter((c) => c.method === 'POST').map((c) => [c.url.replace(SERVER, ''), JSON.stringify(c.data)]),
    describe: (s, options) => JSON.parse(JSON.stringify(context.describe(s, { graph: { path: graph }, server: SERVER, now: NOW, ...options }))),
  }
}

test('a healthy server: no problems, plain numbers', async () => {
  const v = (await start()).describe(status())
  assert.deepEqual(v.problems, [])
  assert.deepEqual(v.headline, ['ok', 'Running'])
  assert.equal(v.server, 'Version 1.0.1, up 12 min')
  assert.equal(v.notes, '2,640 notes indexed')
  assert.deepEqual([v.topic, v.topicMore], ['35 topics', 'Written 2026-12-31 10:07:21'])
  assert.deepEqual([v.canRegenerate, v.canOpen], [true, true])
  assert.equal((await start()).describe(status((s) => { s.kb.pages[0].notes = '1950 of 2159' })).topic, '35 topics, leading to 1950 of 2159 notes')
})

test('each problem is named, with the command to fix it', async () => {
  const p = await start()
  const first = (s, options) => p.describe(s, options).problems[0]
  assert.match(first('down').text, /does not answer at http:\/\/127/)
  assert.equal(first('down').command, 'fire_seq_search_server --notebook-path "/home/me/logseq"')
  assert.equal(first('down', { serverCommand: './run_fsq.sh' }).command, './run_fsq.sh')
  assert.match(first('old').text, /too old/)

  const chat = first(status((s) => down(s.models.chat)), { modelCommand: './qwen.sh' })
  assert.match(chat.text, /chat model does not answer at localhost:18081.*Start it/)
  assert.equal(chat.command, './qwen.sh')
  // The server started this one itself, so a command for the model would not help.
  const embed = first(status((s) => down(s.models.embed)), { modelCommand: './qwen.sh' })
  assert.match(embed.text, /embedding model.*Search does not work.*restart the server/)
  assert.ok(!embed.command)
})

test('Topic is not regenerated for another graph, without a model, or twice', async () => {
  const p = await start()
  const other = p.describe(status(), { graph: { path: '/home/me/work' } })
  assert.match(other.problems[0].text, /“logseq”.*“work”/)
  assert.deepEqual([other.wrongGraph, p.describe(status()).wrongGraph], [true, false])
  assert.deepEqual([other.canRegenerate, other.canOpen], [false, false])
  assert.equal(p.describe(status((s) => down(s.models.chat))).canRegenerate, false)
  const running = p.describe(status((s) => { s.kb.job = { state: 'running', step: 'Reading notes', done: 2, total: 17, started_at: NOW - 75 } }))
  assert.deepEqual([running.topic, running.topicBar, running.topicMore, running.canRegenerate], ['Reading notes, 3 of 17', [2, 17], 'Running for 1 min', false])
})

test('failures say why', async () => {
  const v = (await start()).describe(status((s) => {
    Object.assign(s.indexer, { failed_notes: 1, error: 'pages/a.md: broken' })
    Object.assign(s.kb.job, { state: 'failed', error: 'the chat model did not answer' })
  }))
  assert.match(v.notesError, /1 note could not be indexed.*broken/)
  assert.match(v.topicError, /unchanged.*did not answer/)
})

test('the panel asks the server for the right thing', async () => {
  const p = await start({ '/status': [status()], '/reindex': [''], '/kb/generate': [{ state: 'running' }] })
  for (const method of ['scan', 'makeTopics', 'startOver']) await p.press(method)
  assert.deepEqual(p.posts(), [
    ['/reindex', '{}'],
    ['/kb/generate', '{"page":"Topic"}'],
    ['/kb/generate', '{"page":"Topic","start_over":true}'],
  ])
  assert.ok(p.seen.calls.every((c) => c.headers['Content-Type'] === 'application/json'))
  assert.ok(!p.seen.view.topicError && !p.seen.view.notesError)
})

test('a refused request is shown where it was made, until the next one', async () => {
  const p = await start({ '/status': [status()], '/reindex': [new Error('500'), ''] })
  p.seen.togglePanel()
  await p.settle()
  await p.press('scan')
  assert.match(p.seen.view.notesError, /did not accept the request to scan/)
  assert.ok(!p.seen.view.topicError)
  await p.press('makeTopics')
  assert.match(p.seen.view.topicError, /did not accept the request to regenerate Topic/)
  assert.ok(!p.seen.view.notesError)
  await p.press('scan')
  assert.ok(!p.seen.view.topicError && !p.seen.view.notesError)
})

test('the panel opens pages in Logseq, and its folded sections are kept', async () => {
  const p = await start({ '/status': [status()] }, { settings: { folded: ['home|Records'] } })
  assert.equal(p.seen.element, 'panel')
  assert.deepEqual(p.seen.host.folded, ['home|Records'])
  p.seen.host.remember([])
  assert.equal(p.seen.saved.folded.length, 0)
  p.seen.host.open(p.seen.source.openTopicPage().title)
  await p.settle()
  assert.deepEqual(p.seen.opened, ['fireSeqSearchKnowledgeBase/Topic'])
})

test('it only polls while open, or until a running page is ready', async () => {
  const busy = status((s) => { s.kb.job.state = 'running' })
  const p = await start({ '/status': [status(), status(), busy, busy, status((s) => { s.kb.job.state = 'done' })] })
  const asked = () => p.seen.calls.length
  await p.later()
  assert.equal(asked(), 1, 'closed: one look at the start')
  p.seen.togglePanel()
  await p.settle()
  await p.later()
  assert.equal(p.seen.view.topicMore.startsWith('Running'), true)
  p.seen.host.close()
  assert.equal(p.seen.hidden, 1)
  await p.later()
  assert.deepEqual(p.seen.messages, [])
  await p.later()
  assert.deepEqual(p.seen.messages, ['fireSeqSearch: Topic is ready.'])
  const before = asked()
  await p.later()
  await p.later()
  assert.equal(asked(), before)
})

test('the cursor leaves Topic while it is regenerated, and only then', async () => {
  const idle = { '/status': [status()] }
  const busy = { '/status': [status((s) => { s.kb.job.state = 'running' })] }
  const left = async (answers, editing) => (await start(answers, { editing })).seen.left > 0
  assert.equal(await left(busy, 'fireSeqSearchKnowledgeBase/Topic'), true)
  assert.equal(await left(busy, 'Coffee'), false)
  assert.equal(await left(busy, null), false)
  assert.equal(await left(idle, 'fireSeqSearchKnowledgeBase/Topic'), false)
})

test('the prompts are the server\'s own, and only read', async () => {
  const prompts = [{ step: 'Is it a subject?', when: 'Once for each label.', text: 'Answer <b>yes</b> or no.' }]
  const p = await start({ '/status': [status()], '/kb/prompts': [[{ page: 'Topic', prompts }], new Error('404')] })
  assert.ok(!p.seen.calls.some((c) => c.url.endsWith('/kb/prompts')))
  assert.deepEqual(await p.seen.source.prompts(), prompts)
  assert.equal(await p.seen.source.prompts(), null)
  assert.deepEqual(p.posts(), [])
})

test('an old server is told apart from none', async () => {
  const old = await start({ '/server_info': [{ version: '1.0.1' }] })
  assert.deepEqual([old.seen.status, old.seen.view.headline[1]], ['old', 'Too old'])
  const none = await start()
  assert.deepEqual([none.seen.status, none.seen.view.headline[1]], ['down', 'Not running'])
})
