// node --test tests/logseq_plugin.test.js
// Runs the Logseq plugin against stand-ins for Logseq and the panel. No server needed.
const { test } = require('node:test')
const assert = require('node:assert')
const fs = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')

const DIR = path.join(__dirname, '../fireSeqSearch_logseq')
const CODE = ['client.js', 'index.js'].map(f => fs.readFileSync(path.join(DIR, f), 'utf8')).join('\n')
const SERVER = 'http://127.0.0.1:3030'
const NOW = 1_800_000_000

// What a healthy, idle server says; `change` edits a copy.
function status(change = () => {}) {
  const s = {
    version: '2.0', notebook_path: '/var/home/me/logseq', started_at: NOW - 750,
    models: {
      chat: { name: 'qwen', address: 'localhost:18081', managed: false, state: 'up', error: null },
      embed: { name: 'bge-m3', address: 'localhost:8082', managed: true, state: 'up', error: null },
    },
    indexer: { total_notes: 2640, indexed_notes: 2640, indexed_chunks: 9, in_flight: false, last_scan_at: NOW - 60, failed_notes: 0, error: null },
    kb: { job: { state: 'idle', page: null, step: '', done: 0, total: 0, error: null }, queue: [], failed: {}, pages: [{ page: 'Topic', updated: '2026-12-31 10:07:21', topics: 35 }] },
  }
  change(s)
  return s
}
const busy = (page, more = {}) => status((s) => { Object.assign(s.kb.job, { state: 'running', page, step: 'Reading notes', started_at: NOW - 75, ...more }) })
const down = (model) => Object.assign(model, { state: 'down', error: 'nothing is running at this address' })

// `answers` maps a path to a list of replies; the last one repeats, an Error is thrown.
async function start(answers = {}, { graph = '/home/me/logseq', editing = null, settings = {} } = {}) {
  const seen = { calls: [], messages: [], opened: [], left: 0, hidden: 0, saved: {}, here: [], refreshed: 0, side: [], page: null }
  const next = (list) => (list.length > 1 ? list.shift() : list[0])
  const timers = []
  const nothing = () => {}
  const context = vm.createContext({
    console, URL,
    // Only runs out when a test says so, except the limit on a request, which never does.
    setTimeout: (f, ms) => { if (ms < 6000) timers.push(f) },
    document: { getElementById: (id) => id, documentElement: { style: { setProperty: nothing } } },
    // Only remembers what it is told and given.
    fsqPanel: (element, { source, host }) => {
      Object.assign(seen, { element, source, host })
      return {
        server: (status, view) => Object.assign(seen, { status, view }),
        follow: (place) => seen.here.push(place),
        refresh: async () => { seen.refreshed += 1 },
      }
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
        checkEditing: async () => editing, getBlock: async (id) => ({ page: { id } }),
        getPage: async (id) => (id === 'Gone' ? null : { name: id.toLowerCase(), originalName: id === 'contents' ? 'Contents' : id, uuid: `id of ${id}` }),
        getCurrentPage: async () => seen.page,
        openInRightSidebar: (uuid) => seen.side.push(uuid),
        exitEditingMode: async () => { seen.left += 1 },
      },
      App: {
        getCurrentGraph: async () => ({ path: graph }), getUserConfigs: async () => ({}), onThemeModeChanged: nothing,
        registerUIItem: nothing, registerCommandPalette: nothing, pushState: (_, p) => seen.opened.push(p.name),
        onRouteChanged: (f) => { seen.go = async (page) => { seen.page = page; await f({}) } },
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
    press: async (method, ...args) => { seen.source[method](...args); await settle() },
    posts: () => seen.calls.filter((c) => c.method === 'POST').map((c) => [c.url.replace(SERVER, ''), JSON.stringify(c.data)]),
    describe: (s, options) => JSON.parse(JSON.stringify(context.describe(s, { graph: { path: graph }, server: SERVER, now: NOW, ...options }))),
  }
}

test('a healthy server: no problems, plain numbers', async () => {
  const v = (await start()).describe(status())
  assert.deepEqual(v.problems, [])
  assert.equal(v.server, 'Version 2.0, up 12 min')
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
  const running = p.describe(busy('Topic', { done: 2, total: 17 }))
  assert.deepEqual([running.topic, running.topicBar, running.topicMore, running.canRegenerate], ['Reading notes, 3 of 17', [2, 17], 'Running for 1 min', false])
  // Another page is being written: the list is as it was, and can be queued.
  const other_page = p.describe(busy('Food'))
  assert.deepEqual([other_page.topic, other_page.topicBar, other_page.canRegenerate], ['35 topics', undefined, true])
})

test('failures say why', async () => {
  const v = (await start()).describe(status((s) => {
    Object.assign(s.indexer, { failed_notes: 1, error: 'pages/a.md: broken' })
    s.kb.failed = { Topic: 'the chat model did not answer', Food: 'no notes' }
  }))
  assert.match(v.notesError, /1 note could not be indexed.*broken/)
  assert.match(v.topicError, /unchanged\. The chat model did not answer\.$/)
})

test('the panel asks the server for the right thing', async () => {
  const p = await start({ '/status': [status()], '/reindex': [''], '/kb/generate': [{ state: 'running' }] })
  for (const method of ['scan', 'makeTopics', 'startOver']) await p.press(method)
  await p.press('makePage', '园艺')
  assert.deepEqual(p.posts(), [
    ['/reindex', '{}'],
    ['/kb/generate', '{"page":"Topic"}'],
    ['/kb/generate', '{"page":"Topic","start_over":true}'],
    ['/kb/generate', '{"page":"园艺"}'],
  ])
  assert.ok(p.seen.calls.every((c) => c.headers['Content-Type'] === 'application/json'))
  assert.ok(!p.seen.view.topicError && !p.seen.view.notesError)
})

test('a refused request is shown where it was made, until the next one', async () => {
  const topic = { name: 'Food', notes: 3, list: [], page: null }
  const p = await start({ '/status': [status()], '/reindex': [new Error('500'), ''], '/kb/topics/Food': [topic] })
  p.seen.togglePanel()
  await p.settle()
  await p.press('scan')
  assert.match(p.seen.view.notesError, /did not accept the request to scan/)
  assert.ok(!p.seen.view.topicError)
  await p.press('makeTopics')
  assert.match(p.seen.view.topicError, /did not accept the request to regenerate Topic/)
  assert.ok(!p.seen.view.notesError)
  const before = p.seen.refreshed
  await p.press('makePage', 'Food')
  assert.ok(!p.seen.view.topicError && p.seen.refreshed > before)
  assert.match((await p.seen.source.topic('Food')).failed, /did not accept the request to write it/)
  await p.press('scan')
  assert.ok(!p.seen.view.topicError && !p.seen.view.notesError)
  assert.equal((await p.seen.source.topic('Food')).failed, undefined)
})

test('topics, their notes and hits are handed on in the form the panel wants', async () => {
  const p = await start({
    '/status': [status((s) => { s.kb.failed = { '园艺': 'the chat model did not answer' } })],
    '/kb/topics': [[
      { name: 'Food', kind: 'Personal', notes: 9, page: true }, { name: 'Garden', kind: 'Record', notes: 3, page: false },
      { name: 'Tea', kind: 'Reference', notes: 2, page: false }, { name: 'Old', kind: null, notes: null, page: true },
    ], null],
    [`/kb/topics/${encodeURIComponent('园艺')}`]: [{ name: '园艺', notes: 1, list: [], page: null }, new Error('404')],
    '/kb/topics/Travel?sub=Train%2FA%26B': [{ name: 'Travel', sub: 'Train/A&B', notes: 7, list: [], page: null }, new Error('404')],
    [`/query/${encodeURIComponent('a/b 茶?')}`]: [[
      { title: '2026_11_07', logseq_uri: 'logseq://graph/logseq?page=Nov%207th%2C%202026', top_snippet: 'tea', score: 0.1, near: true },
      { title: 'Home___T%26T', logseq_uri: 'logseq://graph/logseq?page=Home%2FT%26T+Supermarket', top_snippet: '- oolong\n\n\t- *very* good - 2 - 3\n\t  price:: 4', score: 0.1, near: false },
    ]],
  })
  const plain = (x) => JSON.parse(JSON.stringify(x))
  assert.deepEqual(plain(await p.seen.source.topics()).map((t) => [t.name, t.kind]), [['Food', 0], ['Garden', 1], ['Tea', 2], ['Old', 3]])
  assert.ok(!(await p.seen.source.topics()), 'no list yet')
  const topic = await p.seen.source.topic('园艺')
  assert.deepEqual([topic.notes, topic.failed], [1, 'The chat model did not answer.'])
  assert.equal((await p.seen.source.topic('园艺')).notes, 1, 'no answer: what was there before')
  assert.match((await p.seen.source.topic('Tea')).empty, /did not send/)
  const train = await p.seen.source.topic('Travel', 'Train/A&B')
  assert.deepEqual([train.sub, train.notes], ['Train/A&B', 7])
  assert.equal((await p.seen.source.topic('Travel', 'Train/A&B')).notes, 7, 'no answer: what was there before')
  assert.match((await p.seen.source.topic('Travel')).empty, /did not send/, 'the topic is not its sub-topic')
  assert.deepEqual(plain(await p.seen.source.search('a/b 茶?')), [
    { title: 'Nov 7th, 2026', date: '2026-11-07', snippet: 'tea', near: true },
    { title: 'Home/T&T Supermarket', date: null, snippet: 'oolong / *very* good - 2 - 3 / price:: 4', near: false },
  ])
})

test('a search that failed is not the same as no notes', async () => {
  const query = { '/query/tea': [[]] }
  const p = await start({ '/status': [status()], ...query })
  assert.equal((await p.seen.source.search('tea')).length, 0)
  const q = await start({ '/status': [down('embed')], ...query })
  await assert.rejects(q.seen.source.search('tea'))
})

test('a question goes to the topic pages, and no answer is an error', async () => {
  const answer = { topic: 'Tea', page: 'fireSeqSearchKnowledgeBase/Tea', entries: [{ text: 'green tea', notes: ['Home'] }], maybe: [], list: [], others: [] }
  const p = await start({ '/status': [status()], '/kb/ask': [answer, { error: 'busy' }] })
  assert.equal((await p.seen.source.ask('which tea?')).entries[0].text, 'green tea')
  await assert.rejects(p.seen.source.ask('which tea?', 'Food'))
  assert.deepEqual(p.posts(), [['/kb/ask', '{"question":"which tea?"}'], ['/kb/ask', '{"question":"which tea?","topic":"Food"}']])
  const q = await start({ '/status': [status()] })
  await assert.rejects(q.seen.source.ask('which tea?'))
})

test('the notes that the chat model picks look like those of a search', async () => {
  const hit = (title) => ({ title, logseq_uri: `logseq://graph/x?page=${title}`, top_snippet: 'green [[Tea|tea]]', near: true })
  const p = await start({ '/status': [status()], '/pick': [{ yes: [hit('Tea')], maybe: [hit('2026_01_02')] }, null], '/query/tea': [[hit('Tea'), hit('2026_01_02')]] })
  const picks = await p.seen.source.pick('which tea?')
  assert.deepEqual([...picks.yes, ...picks.maybe], await p.seen.source.search('tea'))
  await assert.rejects(p.seen.source.pick('which tea?'), 'an older server has no such page')
  assert.deepEqual(p.posts()[0], ['/pick', '{"question":"which tea?"}'])
})

test('a typed name can become a topic of the user', async () => {
  const offer = { name: 'Hades2', notes: 33, words: [{ word: 'hades', notes: 33 }] }
  const p = await start({
    '/status': [status()], '/kb/terms': [offer, null, { error: 'old server' }], '/kb/topics': [{}, new Error('400'), new Error('400'), new Error('400')],
  }, { editing: 'fireseqsearchknowledgebase/my topics' })
  assert.deepEqual(await p.seen.source.terms('hades2'), offer)
  assert.equal(await p.seen.source.terms('which cards?'), null)
  await assert.rejects(p.seen.source.terms('hades2'))
  assert.deepEqual(p.posts().map((c) => c[1]), ['{"name":"hades2"}', '{"name":"which cards?"}', '{"name":"hades2"}'])

  // The cursor must not be in a page that the server is about to change.
  assert.equal(await p.seen.source.define('Hades2', ['hades']), true)
  assert.equal(p.seen.left, 1)
  assert.deepEqual(p.posts().at(-1), ['/kb/topics', '{"name":"Hades2","words":["hades"]}'])
  assert.deepEqual({ ...await p.seen.source.openMyTopics() }, { title: 'fireSeqSearchKnowledgeBase/My topics' })
  await assert.rejects(p.seen.source.define('a/b', ['hades']), /did not take this name/)
})

test('a topic of the user that could not be made because the server is gone is not about its name', async () => {
  const p = await start({ '/status': [status(), new Error('gone')], '/kb/topics': [new Error('gone')] })
  await assert.rejects(p.seen.source.define('Hades2', ['hades']), /Is it still running/)
})

test('the panel looks again when a page or the notes have changed, and only then', async () => {
  const edited = status((s) => { s.kb.pages[0].changed_at = 5 })
  const p = await start({ '/status': [status(), status(), status(), edited, edited] })
  p.seen.togglePanel()
  await p.settle()
  await p.later()
  assert.equal(p.seen.refreshed, 0)
  await p.later()
  await p.later()
  assert.equal(p.seen.refreshed, 1)
})

test('pages open in Logseq or its sidebar, and the folded sections are kept', async () => {
  const p = await start({ '/status': [status()] }, { settings: { folded: ['home|Records'] } })
  assert.equal(p.seen.element, 'panel')
  assert.deepEqual(p.seen.host.folded, ['home|Records'])
  p.seen.host.remember([])
  assert.equal(p.seen.saved.folded.length, 0)
  await p.seen.host.open((await p.seen.source.openTopicPage()).title)
  await p.seen.host.open('Coffee', { sidebar: true })
  assert.deepEqual([p.seen.opened, p.seen.side], [['fireSeqSearchKnowledgeBase/Topic'], ['id of Coffee']])
  // Logseq doesn't know a page yet, and the next click comes before it does.
  p.seen.host.open('Gone')
  await p.settle()
  await p.seen.host.open('Tea')
  await p.later()
  assert.deepEqual(p.seen.opened.slice(1), ['Tea'])
  assert.deepEqual(p.seen.messages, [])
})

test('the panel knows which page the user is on', async () => {
  const p = await start({ '/status': [status()] })
  const last = () => p.seen.here.at(-1).page
  assert.equal(last(), '', 'the journals are no page')
  await p.seen.host.open('contents')
  await p.seen.go({ name: 'contents', originalName: 'Contents' })
  assert.equal(last(), 'contents', 'the name the panel asked for')
  await p.seen.go({ uuid: 'b', page: { id: 'Coffee' } }) // zoomed into a block
  assert.equal(last(), 'Coffee')
  await p.seen.go(null)
  assert.equal(last(), '')
})

test('it only polls while open, or until the running pages are ready', async () => {
  const then = (change) => status((s) => { s.kb.job.state = 'done'; change?.(s) })
  const p = await start({ '/status': [status(), status(), busy('Topic'), busy('Topic'), busy('Food'), busy('Tea'), then((s) => { s.kb.failed = { Tea: 'no notes' } })] })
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
  for (let i = 0; i < 3; i++) await p.later()
  assert.deepEqual(p.seen.messages, [
    'fireSeqSearch: Topic is ready.',
    'fireSeqSearch: Food is ready.',
    'fireSeqSearch: Tea was not written. No notes. Nothing was changed.',
  ])
  const before = asked()
  await p.later()
  await p.later()
  assert.equal(asked(), before)
})

test('the cursor leaves a page that is being written, and no other', async () => {
  const left = async (answers, editing) => (await start({ '/status': [answers] }, { editing })).seen.left > 0
  assert.equal(await left(busy('Topic'), 'fireSeqSearchKnowledgeBase/Topic'), true)
  assert.equal(await left(busy('Food'), 'fireSeqSearchKnowledgeBase/Food'), true)
  assert.equal(await left(busy('Food'), 'fireSeqSearchKnowledgeBase/Topic'), false)
  assert.equal(await left(busy('Topic'), 'Coffee'), false)
  assert.equal(await left(busy('Topic'), null), false)
  assert.equal(await left(status(), 'fireSeqSearchKnowledgeBase/Topic'), false)
  // A short run can be over before the next look, so also before asking for one.
  const p = await start({ '/status': [status()], '/kb/generate': [{}] }, { editing: 'fireSeqSearchKnowledgeBase/Food' })
  await p.press('makePage', 'Food')
  assert.equal(p.seen.left, 1)
})

test('the prompts are the server\'s own, and only read', async () => {
  const prompts = [{ step: 'Is it a subject?', when: 'Once for each label.', text: 'Answer <b>yes</b> or no.' }]
  const p = await start({ '/status': [status()], '/kb/prompts': [[{ page: 'Topic', prompts }, { page: 'Page of a topic', prompts }], new Error('404')] })
  assert.ok(!p.seen.calls.some((c) => c.url.endsWith('/kb/prompts')))
  const shown = JSON.parse(JSON.stringify(await p.seen.source.prompts()))
  assert.deepEqual(shown, [prompts[0], { ...prompts[0], step: 'Page of a topic: Is it a subject?' }])
  assert.equal(await p.seen.source.prompts(), null)
  assert.deepEqual(p.posts(), [])
})

test('an old server is told apart from none', async () => {
  const old = await start({ '/server_info': [{ version: '1.0.1' }] })
  assert.equal(old.seen.status, 'old')
  assert.match(old.seen.view.problems[0].text, /too old/)
  const early = await start({ '/status': [status((s) => { delete s.kb.queue })], '/server_info': [{}] })
  assert.equal(early.seen.status, 'old')
  const none = await start()
  assert.equal(none.seen.status, 'down')
  assert.match(none.seen.view.problems[0].text, /does not answer/)
})
