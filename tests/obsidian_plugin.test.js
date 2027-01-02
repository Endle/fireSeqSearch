// node --test tests/obsidian_plugin.test.js
const { test } = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const vm = require('node:vm')

const code = ['fireSeqSearch_logseq/client.js', 'fireSeqSearch_obsidian/index.js']
  .map(file => fs.readFileSync(path.join(__dirname, '..', file), 'utf8')).join('\n')
const VAULT = '/Toronto/mock'
const server = 'http://127.0.0.1:3030'
const settle = () => new Promise(resolve => setImmediate(resolve))

async function open(vaultPath = VAULT) {
  const calls = [], opened = [], timers = []
  const seen = { calls, opened }
  const status = {
    software: 'Obsidian', notebook_path: vaultPath, started_at: 1, version: '1',
    models: { embed: { state: 'up' }, chat: { state: 'up' } },
    kb: { pages: [], queue: [], failed: {}, job: { state: 'idle' } },
  }
  const answers = {
    '/status': status,
    '/kb/topics': [{ name: 'T&T', kind: 'Record' }],
    '/kb/topics/T%26T?sub=Market%20list': { name: 'T&T', sub: 'Market list' },
    '/query/coffee': [
      { logseq_uri: 'obsidian://open?vault=mock&file=Daily%2F2026-12-13', top_snippet: 'Bought [[Coffee/Machine|it]]', near: true },
      { logseq_uri: 'obsidian://open?vault=mock&file=Coffee%2FEspresso%20machine%2FCare%20log', top_snippet: 'puddle' },
    ],
  }
  const shadow = { appendChild: node => node }
  const el = { style: {}, createDiv: () => ({ style: {}, attachShadow: () => shadow }), empty() {} }
  const workspace = {
    getRightLeaf: () => leaf, getLeavesOfType: () => [], revealLeaf() {},
    getActiveFile: () => ({ path: 'Coffee/Coffee.md' }),
    getLeaf: mode => ({ openFile: file => opened.push([mode, file.path]) }),
    on(event, fn) { if (event === 'file-open') seen.follow = fn },
  }
  const app = { workspace, vault: { adapter: { getBasePath: () => vaultPath }, getFileByPath: path => ({ path }) } }
  const leaf = { async setViewState() { this.view = seen.create(this); await this.view.onOpen() } }
  const obsidian = {
    Plugin: class {
      app = app
      loadData() { return { folded: ['home|Records'] } }
      saveData(data) { seen.saved = data }
      registerView(type, fn) { seen.create = fn }
      addRibbonIcon() {}
      addCommand(cmd) { seen.command = cmd.callback }
      addSettingTab() {}
    },
    ItemView: class { app = app; contentEl = el; registerEvent() {} },
    PluginSettingTab: class {},
    async requestUrl(params) {
      calls.push(params)
      const url = params.url.slice(server.length)
      return { status: 200, json: answers[url], text: '' }
    },
  }
  const context = {
    module: {}, require: name => name === 'obsidian' ? obsidian : require(name),
    URL, AbortController, document: { createElement: () => ({}) }, PANEL_CSS: '',
    setTimeout(fn, delay) { if (delay === 2000) timers.push(fn) },
    fsqPanel(el, options) {
      Object.assign(seen, options)
      return {
        focusSearch() { seen.focused = true }, follow({ page }) { seen.page = page },
        server(s, v) { seen.view = v }, async refresh() {},
      }
    },
  }
  vm.runInNewContext(code, context)
  const plugin = new context.module.exports()
  await plugin.onload()
  await seen.command()
  await settle()
  return { ...seen, seen, status, close: () => leaf.view.onClose(), tick: async () => { timers.shift()(); await settle() } }
}

test('the desktop panel follows files and opens exact vault paths in the current or a new tab', async () => {
  const { seen, source, host, opened } = await open()
  assert.equal(seen.focused, true)
  assert.equal(seen.page, 'Coffee/Coffee')
  const [day, nested] = await source.search('coffee')
  assert.equal(day.date, '2026-12-13')
  assert.equal(day.snippet, 'Bought it')
  await host.open(day.title)
  await host.open(nested.title, { sidebar: true })
  await host.open((await source.openTopicPage()).title)
  assert.deepEqual(opened, [[false, 'Daily/2026-12-13.md'], ['tab', 'Coffee/Espresso machine/Care log.md'], [false, 'fireSeqSearchKnowledgeBase/Topic.md']])
  seen.follow({ path: 'Other/Care log.md' })
  assert.equal(seen.page, 'Other/Care log')
  host.remember([])
  assert.deepEqual(seen.saved.folded, [])
})

test('the Obsidian transport sends encoded subtopics and JSON generation requests, and stops on close', async () => {
  const { calls, source, close, tick } = await open()
  assert.equal((await source.topics())[0].kind, 1)
  assert.equal((await source.topic('T&T', 'Market list')).sub, 'Market list')
  await source.makePage('T&T')
  const post = calls.find(c => c.method === 'POST')
  assert.equal(post.contentType, 'application/json')
  assert.equal(post.url, server + '/kb/generate')
  assert.deepEqual(JSON.parse(post.body), { page: 'T&T' })
  await close()
  const count = calls.length
  await tick()
  assert.equal(calls.length, count)
})

test('a topic of the user is defined with JSON, like a page', async () => {
  const view = await open()
  await view.source.terms('coffee')
  await view.source.define('Espresso', ['coffee', '咖啡'])
  const posts = view.calls.filter((c) => c.method === 'POST').map((c) => [c.url.slice(server.length), c.contentType, c.body])
  assert.deepEqual(posts, [
    ['/kb/terms', 'application/json', '{"name":"coffee"}'],
    ['/kb/topics', 'application/json', '{"name":"Espresso","words":["coffee","咖啡"]}'],
  ])
  await view.close()
})

test('a change to a same-named vault or Logseq blocks writes even between polls', async () => {
  const { seen, source, status, calls, tick } = await open()
  status.notebook_path = '/Other/mock'
  await source.makeTopics()
  assert.equal(seen.view.wrongGraph, true)
  status.notebook_path = VAULT
  status.software = 'Logseq'
  await tick()
  assert.equal(seen.view.wrongGraph, true)
  await source.scan()
  assert.equal(calls.some(c => c.method === 'POST'), false)
})

test('a vault that is opened through a link is the same one', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'fsq-'))
  fs.mkdirSync(path.join(dir, 'real'))
  fs.symlinkSync(path.join(dir, 'real'), path.join(dir, 'link'))
  const { seen, status, tick } = await open(path.join(dir, 'link'))
  status.notebook_path = path.join(dir, 'real') + '/'
  await tick()
  assert.equal(seen.view.wrongGraph, false)
  status.notebook_path = dir
  await tick()
  assert.equal(seen.view.wrongGraph, true)
  fs.rmSync(dir, { recursive: true })
})
