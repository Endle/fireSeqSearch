// The shared panel and client are bundled by build.py. Only this file talks to Obsidian.
const { Plugin, ItemView, Notice, PluginSettingTab, Setting, requestUrl } = require('obsidian')
const { realpathSync } = require('fs')
const VIEW = 'fireseqsearch-panel'

// The same folder can have two paths: on Fedora's immutable desktops /home is a link to
// /var/home, and the server started there says the other one.
function realPath(path) {
  try {
    return realpathSync.native(path)
  } catch (e) {
    return path
  }
}

function toNote({ logseq_uri, top_snippet, near }) {
  const title = new URL(logseq_uri).searchParams.get('file')
  const day = title.match(/(?:^|\/)(\d{4}-\d\d-\d\d)$/)
  const snippet = top_snippet.replace(/!?\[\[([^\]|]+)\|([^\]]+)\]\]/g, '$2')
  return { title, date: day && day[1], snippet, near }
}

async function request(server, path, { body, returnType = 'json', limit = ANSWER_MS } = {}) {
  const response = requestUrl({
    url: server + path,
    method: body ? 'POST' : 'GET',
    contentType: 'application/json',
    body: body && JSON.stringify(body),
  })
  const timeout = wait(limit).then(() => { throw new Error('no answer') })
  const result = await Promise.race([response, timeout])
  if (result.status >= 400) throw new Error(String(result.status))
  return result[returnType]
}

class SearchPanel extends ItemView {
  constructor(leaf, plugin) {
    super(leaf)
    this.plugin = plugin
  }

  getViewType() { return VIEW }
  getDisplayText() { return 'fireSeqSearch' }
  getIcon() { return 'flame' }

  async onOpen() {
    const { vault, workspace } = this.app
    const { plugin, contentEl } = this
    const path = vault.adapter.getBasePath()
    const graph = {
      path,
      command: `fire_seq_search_server --notebook obsidian --notebook-path '${path.replaceAll("'", "'\\''")}'`,
      matches: s => s.software === 'Obsidian' && realPath(s.notebook_path) === realPath(path),
      mismatch: `Start the server in Obsidian mode for the open vault “${path}” or check the server address.`,
    }
    contentEl.style.padding = '0'
    const wrapper = contentEl.createDiv()
    wrapper.style.height = '100%'
    const shadow = wrapper.attachShadow({ mode: 'open' })
    const style = document.createElement('style')
    style.textContent = PANEL_CSS
    shadow.appendChild(style)
    const root = shadow.appendChild(document.createElement('div'))
    this.events = new AbortController()
    const host = {
      signal: this.events.signal,
      folded: plugin.settings.folded,
      remember: folded => plugin.save({ folded }),
      close: () => this.leaf.detach(),
      settings: () => {
        this.app.setting.open()
        this.app.setting.openTabById(plugin.manifest.id)
      },
      open: (title, options) => this.openNote(title, options),
    }
    this.client = connectPanel(root, {
      host, graph: () => graph,
      settings: () => plugin.settings,
      serverUrl: () => plugin.address(),
      async call(url, options) {
        const server = plugin.address()
        // The address or the process listening there can change between polls.
        if (options?.body && !graph.matches(await request(server, '/status'))) {
          throw new Error('Server is reading a different vault')
        }
        return request(server, url, options)
      },
      toNote,
      // Flush the editor's pending changes before regeneration.
      leave: async name => {
        for (const { view } of workspace.getLeavesOfType('markdown')) {
          if (view.file?.path === GENERATED + name + '.md') await view.save()
        }
      },
      announce: (name, error) => new Notice(error || `${name} is ready.`),
    })
    const follow = file => this.client.panel.follow({ page: file?.path.replace(/\.md$/, '') || '' })
    this.registerEvent(workspace.on('file-open', follow))
    follow(workspace.getActiveFile())
    this.client.show()
  }

  async openNote(title, { sidebar } = {}) {
    // The server can finish before the vault sees a new file. Never create a
    // blank note or fall back to a different note with the same basename.
    const turn = this.opening = Symbol()
    for (let i = 0; i < 20 && this.opening === turn; i++) {
      const file = this.app.vault.getFileByPath(title + '.md')
      if (file) return this.app.workspace.getLeaf(sidebar ? 'tab' : false).openFile(file)
      await wait(250)
    }
    if (this.opening === turn) new Notice(`fireSeqSearch could not find “${title}”.`)
  }

  async onClose() {
    this.opening = null
    this.events?.abort()
    this.client?.dispose()
    this.contentEl.empty()
  }
}

class Settings extends PluginSettingTab {
  constructor(app, plugin) {
    super(app, plugin)
    this.plugin = plugin
  }

  display() {
    this.containerEl.empty()
    for (const [key, title, placeholder] of [
      ['serverUrl', 'Server address', DEFAULT_SERVER],
      ['serverCommand', 'Command to show when the server is down', ''],
      ['modelCommand', 'Command to show when the chat model is down', ''],
    ]) {
      new Setting(this.containerEl).setName(title).addText(field => field
        .setPlaceholder(placeholder).setValue(this.plugin.settings[key] || '')
        .onChange(value => this.plugin.save({ [key]: value.trim() })))
    }
  }
}

module.exports = class FireSeqSearch extends Plugin {
  async onload() {
    this.settings = (await this.loadData()) || {}
    this.registerView(VIEW, leaf => new SearchPanel(leaf, this))
    this.addRibbonIcon('flame', 'Open fireSeqSearch', () => this.showPanel())
    this.addCommand({ id: 'open-panel', name: 'Search notes and topics', callback: () => this.showPanel() })
    this.addSettingTab(new Settings(this.app, this))
  }

  address() { return (this.settings.serverUrl || DEFAULT_SERVER).replace(/\/+$/, '') }

  save(change) {
    Object.assign(this.settings, change)
    return this.saveData(this.settings)
  }

  async showPanel() {
    const { workspace } = this.app
    let [leaf] = workspace.getLeavesOfType(VIEW)
    if (!leaf) {
      leaf = workspace.getRightLeaf(false)
      if (!leaf) return
      await leaf.setViewState({ type: VIEW, active: true })
    }
    await workspace.revealLeaf(leaf)
    leaf.view.client?.panel.focusSearch()
  }
}
