// node --test tests/logseq_plugin.test.js
// Runs the Logseq plugin against a stand-in for Logseq. No server needed.
const { test } = require('node:test')
const assert = require('node:assert')
const fs = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')

const CODE = fs.readFileSync(path.join(__dirname, '../fireSeqSearch_logseq/index.js'), 'utf8')
const INFO = { capabilities: ['query', 'ask', 'kb'], notebook_path: '/var/home/me/logseq/' }

// `answers` maps a path to a list of replies; the last one repeats, an Error is thrown.
async function run(answers, { graph = '/home/me/logseq', pages = [true] } = {}) {
  const seen = { calls: [], messages: [], opened: [] }
  const next = (list) => (list.length > 1 ? list.shift() : list[0])
  let click
  const logseq = {
    settings: { serverUrl: 'http://127.0.0.1:3030/ ' },
    useSettingsSchema() {},
    provideModel(m) { click = m.regenerateTopic },
    ready: (f) => Promise.resolve(f()),
    UI: { showMsg: (text, status) => { seen.messages.push([status, text]) } },
    Editor: { getPage: async () => next(pages) },
    App: {
      getCurrentGraph: async () => ({ path: graph }),
      registerUIItem() {},
      registerCommandPalette() {},
      pushState: (_, p) => { seen.opened.push(p.name) },
    },
    Request: {
      _request: async (r) => {
        seen.calls.push(r)
        const a = next(answers[r.url.replace('http://127.0.0.1:3030', '')] || [new Error('404')])
        if (a instanceof Error) throw a
        return a
      },
    },
  }
  // Waiting costs no time here; the ten-second limit on a request never fires.
  const setTimeout = (f, ms) => { if (ms < 10000) setImmediate(f) }
  vm.runInNewContext(CODE, { logseq, setTimeout, console, Promise, Error })
  await new Promise(setImmediate)
  seen.calls.length = 0
  await click()
  return { ...seen, click, last: seen.messages.at(-1) }
}
const posts = (r) => r.calls.filter((c) => c.method === 'POST')

test('starts the job, shows progress, opens the page', async () => {
  const r = await run({
    '/server_info': [INFO],
    '/kb/generate': [{ state: 'running' }],
    '/kb/status': [{ state: 'idle' }, { state: 'running', step: 'Reading notes', done: 2, total: 17 }, { state: 'done' }],
  }, { pages: [null, null, true] })
  assert.equal(posts(r).length, 1)
  assert.equal(JSON.stringify(posts(r)[0].data), '{"page":"Topic"}')
  assert.equal(posts(r)[0].headers['Content-Type'], 'application/json')
  assert.match(r.messages[0][1], /Reading notes \(3 of 17\)/)
  assert.deepEqual(r.opened, ['fireSeqSearchKnowledgeBase/Topic'])
})

test('a failed job says so and opens nothing', async () => {
  const r = await run({
    '/server_info': [INFO], '/kb/generate': [{ state: 'running' }],
    '/kb/status': [{ state: 'idle' }, { state: 'failed', error: 'the chat model did not answer' }],
  })
  assert.equal(r.last[0], 'error')
  assert.match(r.last[1], /did not answer.*unchanged/)
  assert.deepEqual(r.opened, [])
})

test('never starts a job for another graph, an old server, or no server', async () => {
  const status = { '/kb/status': [{ state: 'idle' }] }
  for (const [answers, options, why] of [
    [{ '/server_info': [INFO] }, { graph: '/home/me/work' }, /“logseq”.*“work”/],
    [{ '/server_info': [{ ...INFO, capabilities: ['query', 'ask'] }] }, {}, /too old/],
    [{ '/server_info': [new Error('refused')] }, {}, /does not answer/],
  ]) {
    const r = await run({ ...answers, ...status }, options)
    assert.equal(posts(r).length, 0)
    assert.match(r.last[1], why)
  }
})

test('a short outage is survived, a long one is reported', async () => {
  const down = new Error('refused')
  const base = { '/server_info': [INFO], '/kb/generate': [{ state: 'running' }] }
  const ok = await run({ ...base, '/kb/status': [{ state: 'idle' }, down, down, { state: 'done' }] })
  assert.match(ok.last[1], /ready/)
  const lost = await run({ ...base, '/kb/status': [{ state: 'idle' }, down] })
  assert.match(lost.last[1], /lost the connection/)
})
