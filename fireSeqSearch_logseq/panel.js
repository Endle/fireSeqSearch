/* Reading companion for Logseq, the side panel. Plain script, no build step.

   const panel = fsqPanel(element, { source, host });

   source  talks to the server. Every method may return a promise.
     topics()          -> [{name, kind, notes, page, subs:[{name, notes}], words, under}] or null if there is no topic list yet
                          kind is 0, 1 or 2: the three sections of the Topic page, or 3: no longer listed there, but it has a page,
                          or 4: only there because the user defined it. That can be without a topic list, too
                          words: what its notes have, if the user defined it. under: the topic it shares most notes with, or null
                          page: true if a page was generated. notes can be null for kind 3
                          subs: what was filed below it, like Restaurant for [[Food/Restaurant]], biggest first
     topic(name, sub)  -> {name, sub, notes, subs, words, list:[note], page: null or
                           {title, written:'2026-09-20', fresh: 3, edited: 4, sections:[{name, repeated, entries:[{text, notes:[title]}]}]}}
                          list: pages first, the topic's own before others, then days, newest first
                          repeated: its entries say the same again and again, so it opens folded
                          fresh: notes added since it was written. edited: lines changed by hand.
                          keeps_edits: they stay when it is written again. If not, edited isn't known, and the panel asks first
                          title: the page in Logseq. It opens when the topic is clicked
                          fixed: why it can't be written again, if it can't
                          failed (next to page): why the last run for it failed
                          With a sub, list has only the notes of that sub-topic, and page is null
     makePage(name)    writes the page, or writes it again. Leave it out while the server can't do that: no "Make page" buttons then
     search(text)      -> [note]
     ask(text, topic)  -> what the page of a topic has about a question. Takes 5 to 10 s. Without a topic, the server finds it
                          {topic: name or null, page: null if it has none, entries, maybe:[{text, notes:[title]}], list:[note], others:[name]}
                          entries: best first. others: more topics that it may be about. Leave it out if the server can't do that
     pick(text)        -> {yes:[note], maybe:[note]}, what the chat model picks from a long list of search results, best first.
                          Asked after ask(), as there is one chat model. Takes 5 to 10 s too
     terms(name)       -> {name, notes, words:[{word, notes}]}, the words to find a thing by that could be a topic of the user. The chat
                          model thinks of them in 1 to 2 s. null if the name is a question, a topic already, or in too few notes.
                          Leave it out if the server can't do that
     define(name, words) makes it a topic, and its page. An error says why not. For a sub-topic the words are those of topic(name, sub)
     openMyTopics()    -> {title} of the page with the topics of the user
     prompts()         -> [{step, when, text}]
     openTopicPage()   -> {title} of the page with the topic list
     makeTopics()      makes the topic list, or makes it again
     startOver()       the same, but forgets the earlier answers. Leave it out if the server has no memory: no button then
     scan(), retry()
   note    {title, date:'2024-08-09' or null, snippet, near:false for a weak match}

   TODO (server), nothing here is needed to try the panel:
     - topics() and topic(): the topic list as data, with full dates and the passage that matched
     - makePage(): one page per topic. /status names the topic in kb.job.page, and the ones waiting in kb.queue ('Topic' is the list)
     - page: when it was written, notes added since, whether it was edited by hand
     - /status: whether the chat model is busy with something else, such as /ask
     - search(): page title and date for each note, and an error when the embedding model is down

   host    talks to Logseq.
     open(title, {sidebar})   show a note
     settings(), close()
     folded, remember(list)   the folded sections of the first screen, to keep them after a restart
     Before a page is written again, take the cursor out of it, as leaveTopic() does for Topic. The page is
     usually open now, and Logseq would save the block under the cursor over the new text.

   Tell the panel what happens in Logseq:
     panel.follow({page})          on every page change, '' if it is not a page
     panel.refresh()               when a generated page was edited, or notes were added
     panel.server(status, view)    after every poll. status is the answer of GET /status, or 'down' or 'old';
                                   view is describe(status, …) from client.js.
                                   Nothing is redrawn unless something on the screen changed. */
const fsqPanel = (function () {
'use strict';

const SEARCH_PAUSE = 450;
const KINDS = ['Experiences and opinions', 'Records', 'Study and reference', 'No longer in the list', 'Your own topics'];
const ORDER = [4, 0, 1, 2, 3], MINE = 4;
const SUBS_FOUND = 10;     // sub-topics shown by a search
const MAYBE = 'ask|maybe', MAYBE_NOTES = 'pick|maybe';  // the less certain parts of an answer, folded
const LONG_PAGE = 60;      // entries. A longer page opens with its sections folded
const MONTHS = ['Jan','Feb','Mar','Apr','May','Jun','Jul','Aug','Sep','Oct','Nov','Dec'];

const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const svg = (d, s = 16) => `<svg width="${s}" height="${s}" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${d}</svg>`;
const ICON = {
  find: svg('<circle cx="7" cy="7" r="4.5"/><path d="m10.5 10.5 3.5 3.5"/>'),
  up: svg('<path d="M10 3 5 8l5 5"/>'),
  more: svg('<path d="m6 3 5 5-5 5"/>', 14),
  fold: svg('<path d="m4 6 4 4 4-4"/>', 12),
  clear: svg('<path d="m4 4 8 8M12 4l-8 8"/>', 13),
  page: svg('<path d="M4 1.8h5.2L12.5 5v9.2H4Z"/><path d="M6.3 7.5h3.9M6.3 10.4h3.9"/>', 14),
};
const num = n => n.toLocaleString('en');
const plural = (n, one, many) => `${num(n)} ${n === 1 ? one : many || one + 's'}`;
/* Like in a mailbox: the day for the last ten months, the month and year before that */
const month = date => date ? `${MONTHS[+date.slice(5, 7) - 1]} ${Date.now() - Date.parse(date) < 300 * 864e5 ? +date.slice(8) : date.slice(0, 4)}` : 'page';
const today = () => { const d = new Date(); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
const han = s => /^[\u3400-\u9fff]/.test(s) ? 1 : 0;
const byName = (a, b) => han(a.name) - han(b.name) || a.name.localeCompare(b.name, 'zh');


return function (root, { source, host = {}, onview = () => {} }) {
  const S = {
    view: 'home', trail: [], opened: null, seen: new Set(), met: new Set(),
    via: null, q: '', hits: null, hitsFor: '', finding: false, asked: null, picks: null,
    topics: undefined, topic: null, parent: null, walking: false, groups: new Set(), folded: new Set(host.folded || []), sure: false, hot: null,
    server: null, sv: null, prompts: null, open: new Set(), named: null, making: null,
  };
  let findNo = 0, topicNo = 0, findTimer, scrolls = {}, lastJob = '';

  root.classList.add('fsq'); root.tabIndex = -1;
  root.innerHTML = `
    <div class="fsq-top">
      <button class="fsq-up" data-act="up" aria-label="Back" title="Back (Esc)" hidden>${ICON.up}</button>
      <label class="fsq-field">${ICON.find}<input type="search" placeholder="Search notes and topics" aria-label="Search notes and topics" autocomplete="off" spellcheck="false"><button class="fsq-clear" data-act="clear" aria-label="Clear the search" hidden>${ICON.clear}</button></label>
      <button class="fsq-sign" data-act="server" hidden></button>
      <button class="fsq-sign fsq-close" data-act="close" aria-label="Close" title="Close">${ICON.clear}</button>
    </div>
    <div class="fsq-main" style="display:contents"></div>`;
  const main = root.querySelector('.fsq-main'), input = root.querySelector('input');
  const upBtn = root.querySelector('.fsq-up'), clearBtn = root.querySelector('.fsq-clear'), sign = root.querySelector('.fsq-sign'), closeBtn = root.querySelector('.fsq-close');
  const scroller = () => main.querySelector('.fsq-scroll');

  /* ---------- what the backend is doing ---------- */
  const ok = () => S.server && typeof S.server === 'object';
  const job = () => ok() && S.server.kb && S.server.kb.job.state === 'running' ? S.server.kb.job : null;
  const queue = () => ok() && S.server.kb && S.server.kb.queue || [];
  /* Measured on a notebook of 2,000 notes: 12 to 15 minutes */
  const takes = () => { const n = ok() && S.server.indexer ? S.server.indexer.total_notes : 2000; return n < 200 ? 'a minute or two' : n < 1000 ? 'about 5 minutes' : '10 to 20 minutes'; };
  const listMade = () => ok() && S.server.kb && S.server.kb.pages.find(p => p.page === 'Topic');
  const chatDown = () => ok() && S.server.models.chat.state === 'down';
  const searchDown = () => ok() && S.server.models.embed.state === 'down';
  const steps = m => `${num(Math.min(m.done + 1, m.total))} of ${num(m.total)}`;
  const isList = m => !m.page || m.page === 'Topic';
  function states() {
    const { models: { chat, embed }, indexer: ix } = S.server, m = job();
    const plain = x => x.state === 'down' ? ['bad', 'not connected'] : x.state === 'unknown' ? ['new', 'not used yet'] : ['ok', 'ready'];
    const c = chat.state !== 'down' && m ? ['busy', isList(m) ? 'making topic list' : 'writing ' + m.page, m.done / (m.total || 1), steps(m)] : plain(chat);
    const e = embed.state !== 'down' && ix && ix.in_flight ? ['busy', 'scanning', ix.indexed_notes / (ix.total_notes || 1), `${num(ix.indexed_notes)} of ${num(ix.total_notes)}`] : plain(embed);
    return { chat: c, search: e };
  }
  const ring = part => `<svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke-width="2.6" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="var(--line)"/><circle cx="8" cy="8" r="6" stroke="var(--link)" pathLength="100" stroke-dasharray="${Math.max(6, 100 * part)} 100" transform="rotate(-90 8 8)"/></svg>`;
  const SIGN = {
    ok: '<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><circle cx="5" cy="5" r="4" fill="var(--good)"/></svg>',
    new: '<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><circle cx="5" cy="5" r="3.6" fill="none" stroke="var(--edge)" stroke-width="1.5"/></svg>',
    bad: '<svg width="14" height="13" viewBox="0 0 14 13" aria-hidden="true"><path d="M7 1 13 12H1Z" fill="none" stroke="var(--warn)" stroke-width="1.8" stroke-linejoin="round"/><path d="M7 5v3.2M7 10v.1" stroke="var(--warn)" stroke-width="1.6" stroke-linecap="round"/></svg>',
  };
  const says = x => x[3] ? `${x[1]}, ${x[3]}` : x[1];
  const mark = ([state, , part]) => state === 'busy' ? ring(part) : SIGN[state];

  /* Two lines, always there and always the same height, so nothing jumps when a model starts or stops. */
  function stateLines() {
    if (!ok()) return '<div class="fsq-state"></div>';
    const s = states(), line = (name, x) => `<span class="ln ${x[0]}"><i>${mark(x)}</i><b>${name}</b><span>${esc(x[1])}</span>${x[3] ? `<em>${x[3]}</em>` : ''}${x[0] === 'bad' ? '<u>How to fix</u>' : ''}</span>`;
    return `<button class="fsq-state" data-act="server" data-k="state" title="Server, notes and prompts">${line('Chat model', s.chat)}${line('Search model', s.search)}<span class="go">${ICON.more}</span></button>`;
  }

  /* ---------- pieces ---------- */
  const words = () => (S.q.toLowerCase().match(/[\p{sc=Han}]{2,}|[\p{L}\p{N}]{3,}/gu) || []);
  /* Logseq's markup is for Logseq: [Coffee]([[Kitchen/Coffee]]) reads Coffee here */
  const plain = t => String(t || '').replace(/\{\{.*?\}\}+|\(\([0-9a-f]{8}-[0-9a-f-]+\)\)|!\[[^\]]*\]\([^)]*\)|(SCHEDULED|DEADLINE): <[^>]*>|^\s*[\w-]+:: .*$/gm, '')
    .replace(/\[([^\[\]]+)\]\((\[\[.*?\]\]|[^)]*)\)/g, '$1').replace(/\[\[|\]\]|\*\*/g, '').replace(/\s+/g, ' ').trim();
  function snippet(text, hot) {
    let h = esc(plain(text));
    if (hot && words().length) {
      const re = new RegExp(words().map(w => esc(w).replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|'), 'gi');
      h = h.replace(re, m => `<mark>${m}</mark>`);
    }
    return h;
  }
  /* One note can be behind many entries. Only the row that was clicked is shaded, or the first one if the note was reached by a link. */
  let shaded = false;
  const isNow = (t, k) => t === S.opened && (S.spot ? k === S.spot : !shaded) && (shaded = true);
  const cls = (t, k) => `${isNow(t, k) ? ' now' : ''}${S.seen.has(t) ? ' seen' : ''}`;
  const opens = (n, k) => `data-act="open" data-t="${esc(n.title)}" data-k="${esc(k)}" data-step tabindex="-1"${n.title === S.opened && (!S.spot || k === S.spot) ? ' aria-current="true"' : ''}`;
  const noteRow = (n, k, hot) => `<button class="fsq-note${cls(n.title, k)}" ${opens(n, k)}><span class="ti">${esc(n.title)}</span><span class="sn">${snippet(n.snippet, hot)}</span></button>`;
  const bar = ([n, of]) => `<div class="fsq-bar"><i style="width:${of ? 100 * n / of : 0}%"></i></div>`;
  const count = (title, n) => `<h3 class="fsq-h"><span>${esc(title)}</span>${n == null ? '' : `<small>${esc(n)}</small>`}</h3>`;

  function topicRow(t, inside) {
    const m = job(), mine = m && m.page === t.name, k = esc(t.name);
    const slot = mine ? `<span class="mk on">${ring(m.done / m.total)}${steps(m)}</span>`
      : queue().includes(t.name) ? '<span class="mk">waiting</span>'
      : t.page ? `<span class="mk has">${ICON.page}page</span>`
      : !source.makePage ? '' : `<button class="mk btn" data-act="write" data-name="${k}" data-k="w-${k}" tabindex="-1"${chatDown() ? ' disabled title="The chat model isn’t connected"' : ''}>Make page</button>`;
    const said = mine ? ', its page is being written' : t.page ? ', has a page' : '';
    return `<div class="fsq-row${S.hot === t.name ? ' hot' : ''}${inside ? ' in' : ''}"><button class="go" data-act="topic" data-name="${k}" data-k="t-${k}" data-step tabindex="-1" title="${k}" aria-label="${k}${t.notes == null ? '' : ', ' + plural(t.notes, 'note')}${said}">${k}</button>${slot}<span class="ct">${t.notes == null ? '' : num(t.notes)}</span></div>`;
  }

  /* A topic of the user comes right after the one it shares most notes with, like Dota2 after Games. */
  const byParent = T => { const top = T.filter(t => !t.under || !T.some(p => p.name === t.under && p.kind !== MINE)); return { top, below: t => T.filter(x => !top.includes(x) && x.under === t.name).sort(byName) }; };
  const path = sub => sub.split('/').join(' › ');
  function subRow(topic, s, full) {
    const name = (full ? topic + ' › ' : '') + path(s.name), k = esc(`${topic}/${s.name}`);
    return `<div class="fsq-row"><button class="go" data-act="sub" data-name="${esc(topic)}" data-sub="${esc(s.name)}" data-k="s-${k}" data-step tabindex="-1" title="${k}" aria-label="${esc(name)}, ${plural(s.notes, 'note')}">${esc(name)}</button><span class="ct">${num(s.notes)}</span></div>`;
  }

  /* ---------- screens ---------- */
  const screens = {
    home() {
      const T = S.topics;
      let list;
      if (T === undefined) list = '<div class="fsq-say soft">Opening…</div>';
      else if (!T || !T.some(t => t.kind !== MINE)) {
        const m = job();
        list = m && isList(m) ? `<div class="fsq-say"><h2>Your topics will appear here</h2>${bar([m.done, m.total])}<p>${esc(m.step)}, ${steps(m)}. This usually takes ${takes()}. You can search meanwhile.</p></div>`
          : `<div class="fsq-say"><h2>No topic list yet</h2><p>The chat model can sort your ${ok() && S.server.indexer ? num(S.server.indexer.total_notes) + ' ' : ''}notes into topics. Your notes stay as they are.</p><p class="soft">It takes ${takes()}. Search works meanwhile.</p>${S.sv && S.sv.topicError ? `<p><b>${esc(S.sv.topicError)}</b></p>` : ''}<button class="btn" data-act="make" data-k="make"${chatDown() ? ' disabled' : ''}>Make topic list</button>${chatDown() ? '<p class="soft">The chat model isn’t connected.</p>' : ''}</div>`;
        if (T) list = `<section>${count(KINDS[MINE], 'notes')}${[...T].sort(byName).map(t => topicRow(t)).join('')}</section>${list}`;
      } else {
        const { top, below } = byParent(T);
        list = ORDER.map(i => {
          const title = KINDS[i], t = top.filter(x => (x.kind || 0) === i).sort(byName), id = 'home|' + title, p = t.filter(x => x.page).length;
          return t.length ? section(title, id, 'h' + i, S.folded.has(id) ? plural(t.length, 'topic') + (p ? `, ${plural(p, 'page')}` : '') : 'notes', () => t.map(x => topicRow(x) + below(x).map(y => topicRow(y, true)).join('')).join('')) : '';
        }).join('') + reach();
      }
      return `${stateLines()}${T && T.some(t => t.kind !== MINE) ? listBar(T) : ''}<div class="fsq-scroll fsq-home">${list}</div>`;
    },

    find() {
      const q = S.q.trim(), low = q.toLowerCase(), tops = (S.topics || []).filter(t => t.name.toLowerCase().includes(low)).sort(byName);
      const subs = (S.topics || []).flatMap(t => (t.subs || []).map(s => ({ t: t.name, s }))).filter(({ t, s }) => (low.includes('/') ? `${t}/${s.name}` : s.name).toLowerCase().includes(low)).sort((a, b) => b.s.notes - a.s.notes);
      const more = subs.length - SUBS_FOUND, under = subs.slice(0, SUBS_FOUND).map(x => subRow(x.t, x.s, true)).join('') + (more > 0 ? `<p class="fsq-end">${plural(more, 'more sub-topic')}</p>` : '');
      let notes;
      if (searchDown()) notes = `<div class="fsq-say box"><p><b>Notes can’t be searched now.</b> The search model isn’t connected. Topics still open.</p><button class="link" data-act="server" data-k="fix">How to fix it</button></div>`;
      else if (picksFor(q).r) notes = picked(picksFor(q).r, S.hitsFor === q && S.hits || []);
      else {
        const old = S.finding && S.hits && S.hitsFor !== q, P = picksFor(q), busy = S.finding ? 'Looking…' : P.busy ? 'Picking those that fit…' : '';
        const hd = `<h3 class="fsq-h"><span class="${old ? 'stale' : ''}">${old ? `Still for “${esc(S.hitsFor)}”` : 'Notes'}</span><small aria-live="polite">${busy ? `<span class="fsq-look">${busy}</span>` : P.lost ? 'The chat model didn’t answer' : ''}</small></h3>`;
        const near = (S.hits || []).filter(n => n.near !== false), far = (S.hits || []).filter(n => n.near === false);
        notes = S.finding || !S.hits || S.hits.length ? hd + found(near) + (far.length ? further(near.length ? 'Further off' : 'Only loosely related', far) : '')
          : S.lost ? `<div class="fsq-say"><p><b>The search didn’t answer.</b></p><p class="soft">The server may be busy or still starting. Press Enter to try again.</p></div>`
          : `<div class="fsq-say"><p><b>No note found for “${esc(q)}”.</b></p><p class="soft">The search goes by meaning, in Chinese and English. A few plain words about what happened work best.</p></div>`;
      }
      return `<div class="fsq-scroll">${tops.length || subs.length ? count('Topics', 'notes') + tops.map(t => topicRow(t)).join('') + under : ''}${offer(q)}${answer(q)}${notes}</div>`;
    },

    topic() {
      const T = S.topic; if (!T) return '<div class="fsq-scroll"><div class="fsq-say soft">Opening…</div></div>';
      const P = T.page, L = T.list, subs = !T.sub && T.subs || [];
      const head = `<div class="fsq-tt"><div class="hd"><h2>${T.sub ? `<button class="nm" data-act="topic" data-name="${esc(T.name)}" data-k="parent" title="All notes of this topic">${esc(T.name)}</button> › ${esc(path(T.sub))}` : P ? `<button class="nm${P.title === S.opened ? ' here' : ''}" data-act="openpage" data-k="name" title="Show the page">${esc(T.name)}</button>` : esc(T.name)}</h2><span class="sub">${plural(T.notes, 'note')}</span></div>${T.sub ? subPage(T) : pageBar(T) + alsoIn(T)}${!T.sub && (T.words || []).length ? `<p class="fsq-with">Notes with ${esc(T.words.join(', '))} <button class="link" data-act="openmine" data-k="openmine">Change</button></p>` : ''}</div>`;
      const under = subs.length ? section('Sub-topics', T.name + '|subs', 'subs', 'notes', () => `<div class="fsq-subs">${subs.map(s => subRow(T.name, s)).join('')}</div>`) : '';
      const list = !L.length ? `<div class="fsq-say soft">${esc(T.empty || 'No notes in this topic.')}</div>` : P ? index(T) : byDate(L);
      return `${head}<div class="fsq-scroll">${under}${list}</div>`;
    },

    server() {
      const v = S.sv; if (!v || !v.server || !ok()) return '';
      const off = v.canRegenerate && !queue().includes('Topic') ? '' : ' disabled';
      const s = states(), p = t => t ? `<p class="soft">${esc(t)}</p>` : '';
      const line = (what, model, x) => `<p class="st">${mark(x)}<span>${what}: ${esc(model.name)}<br><span class="soft">${esc(says(x))}</span></span></p>`;
      return `<div class="fsq-scroll">${v.problems.map(problem).join('')}<div class="fsq-srv">
        <section><h3>Models</h3>${line('Chat', S.server.models.chat, s.chat)}${line('Search', S.server.models.embed, s.search)}</section>
        <section><h3>Notes</h3><div class="act"><div><p>${esc(v.notes)}</p>${p(v.notesMore)}</div><button class="btn" data-act="scan" data-k="scan"${/^Scanning/.test(v.notes) ? ' disabled' : ''}>Scan now</button></div>${v.notesBar ? bar(v.notesBar) : ''}${p(v.notesError)}</section>
        ${v.topic ? `<section><h3>Topic list</h3><p>${esc(v.topic)}</p>${v.topicBar ? bar(v.topicBar) : ''}${p(v.topicMore)}${p(v.topicError)}
          <div class="two">${listMade() ? `<button class="btn" data-act="make" data-k="make"${off}>Regenerate</button>${source.startOver ? `<button class="btn" data-act="over" data-k="over"${off}>Start over</button>` : ''}` : `<button class="btn" data-act="make" data-k="make"${off}>Make topic list</button>`}<button class="btn" data-act="openlist" data-k="openlist"${v.canOpen ? '' : ' disabled'}>Open page</button></div>
          <p class="soft">${listMade() && source.startOver ? `Regenerate asks only about what changed. Start over forgets the earlier answers and takes ${takes()}. Both replace` : `Takes ${takes()}. It replaces`} the Topic page, your edits included. The old text is saved outside the notebook.</p></section>
        <section><details data-d="all"${S.open.has('all') ? ' open' : ''}><summary data-k="d-all">Prompts</summary>${!S.prompts ? p('Opening…') : `<p class="soft">What the chat model is told, in the order it is used. They can only be read here.</p>${S.prompts.map((q, i) => `<details data-d="${i}"${S.open.has('' + i) ? ' open' : ''}><summary data-k="d-${i}">${esc(q.step)}</summary><p class="soft">${esc(q.when)}</p><pre>${esc(q.text)}</pre></details>`).join('')}`}</details></section>` : ''}
        <section><h3>Server</h3><p>${esc(v.server)}</p>${p(v.notebook)}<button class="link" data-act="settings">Settings</button></section></div></div>`;
    },
  };

  /* The topic list itself: how old it is, and one click to make it again. Always one line high, unless a run failed. */
  function listBar(T) {
    const m = job(), w = listMade(), failed = S.sv && S.sv.topicError, [d, t] = (w && w.updated || '').split(' ');
    const again = label => `<button class="btn" data-act="make" data-k="make"${chatDown() ? ' disabled title="The chat model isn’t connected"' : ''}>${label}</button>`;
    if (m && isList(m)) return `<div class="fsq-lb"><p><b>${esc(m.step)}</b></p>${bar([m.done, m.total])}</div>`;
    if (queue().includes('Topic')) return `<div class="fsq-lb"><p><b>Waiting</b> for ${m ? esc(m.page) + ' to finish' : 'the chat model'}</p></div>`;
    if (failed) return `<div class="fsq-lb"><p>${esc(failed)}</p>${again('Try again')}</div>`;
    return `<div class="fsq-lb"><p><button class="nm" data-act="openlist" data-k="openlist" title="Show the Topic page">${plural(T.filter(t => t.kind !== 3).length, 'topic')}</button>${d ? `, made ${d === today() ? 'today at ' + t.slice(0, 5) : `${MONTHS[+d.slice(5, 7) - 1]} ${+d.slice(8)}, ${d.slice(0, 4)}`}` : ''}</p>${again('Regenerate')}</div>`;
  }
  const section = (title, id, k, n, inner) => { const shut = S.folded.has(id);
    return `<section><h3 class="fsq-sec"><button data-act="fold" data-id="${esc(id)}" data-k="${k}" data-step tabindex="-1" aria-expanded="${!shut}">${ICON.fold}<span>${esc(title)}</span><small>${n}</small></button></h3>${shut ? '' : inner()}</section>`; };

  /* The page of a topic: is there one, how old is it, and the button. */
  function pageBar(T) {
    const P = T.page, m = job(), k = esc(T.name), fix = '<button class="link" data-act="server" data-k="fix">How to fix it</button>';
    const write = label => !source.makePage || P && P.fixed ? '' : `<button class="btn${P ? '' : ' main'}" data-act="write" data-name="${k}" data-k="w-${k}"${chatDown() ? ' disabled' : ''}>${label}</button>`;
    if (m && m.page === T.name) return `<div class="fsq-pb"><p><b>Writing the page, ${steps(m)}</b></p>${bar([m.done, m.total])}<p class="soft">${P ? 'The old page stays until the new one is ready.' : 'You can read the notes meanwhile.'}</p></div>`;
    if (queue().includes(T.name)) return `<div class="fsq-pb"><p><b>Waiting to be written</b></p><p class="soft">${m ? isList(m) ? 'The chat model is making the topic list first.' : `The chat model is writing ${esc(m.page)} first.` : chatDown() ? 'It starts when the chat model is back.' : 'It starts in a moment.'}</p></div>`;
    if (T.failed) return `<div class="fsq-pb"><p><b>The page wasn’t written.</b> ${esc(T.failed)}</p><p class="soft">${P ? 'The old page is unchanged.' : 'Nothing was changed.'}</p><div class="two">${write('Try again')}</div></div>`;
    if (!P) return `<div class="fsq-pb row"><p>${ICON.page}No page yet</p>${write('Make page')}${chatDown() && source.makePage ? `<p class="in">The chat model isn’t connected. ${fix}</p>` : ''}</div>`;
    if (S.sure) return `<div class="fsq-pb"><p><b>Replace this page?</b> If you edited it, your changes can’t be kept: this server has no copy of the page to compare it with. The old text is saved outside the notebook.</p><div class="two"><button class="btn main" data-act="replace" data-name="${k}" data-k="replace">Replace it</button><button class="btn" data-act="keep" data-k="keep">Keep it</button></div></div>`;
    const left = rest(T).length, when = P.written === today() ? 'today' : `${MONTHS[+P.written.slice(5, 7) - 1]} ${+P.written.slice(8)}, ${P.written.slice(0, 4)}`;
    return `<div class="fsq-pb row made"><p>${ICON.page}<span>Written ${when}<br><b>${P.fresh ? plural(P.fresh, 'new note') + ' since' : 'Up to date'}</b>${P.edited ? `<br><small>You edited ${plural(P.edited, 'line')}, kept when it is written again</small>` : ''}${P.fixed ? `<br><small>${esc(P.fixed)}</small>` : ''}${left ? `<br><button class="link" data-act="rest" data-k="rest">${plural(left, 'note')} not on the page</button>` : ''}</span></p>${write('Regenerate')}${chatDown() && source.makePage && !P.fixed ? `<p class="in">The chat model isn’t connected. ${fix}</p>` : ''}</div>`;
  }

  /* A topic of the user shares its notes with a bigger one, which may be the page somebody is looking for. */
  function alsoIn(T) {
    const all = S.topics || [], t = all.find(x => x.name === T.name), up = t && t.under && all.find(x => x.name === t.under);
    return up ? `<p class="fsq-with">Also in <button class="link" data-act="also" data-name="${esc(up.name)}" data-k="also">${esc(up.name)}</button>, ${plural(up.notes, 'note')}</p>` : '';
  }

  /* A sub-topic gets a page by becoming a topic of the user, as the chat model never lists it by itself. */
  function subPage(T) {
    const same = name => (S.topics || []).find(t => t.name.toLowerCase() === name.toLowerCase()), last = T.sub.split('/').pop();
    const label = (T.words || [])[0], name = same(last) ? `${T.name} ${last}` : last;      // Dog/Food is not the topic Food
    const has = (S.topics || []).find(t => (t.words || []).includes((label || '').toLowerCase())) || [same(last)].find(t => t && t.kind === MINE);
    if (has) return `<div class="fsq-pb row"><p>${ICON.page}Also a topic: <button class="link" data-act="topic" data-name="${esc(has.name)}" data-k="same">${esc(has.name)}</button></p></div>`;
    return source.define && label ? `<div class="fsq-pb row"><p>${ICON.page}No page yet</p><button class="btn" data-act="create" data-name="${esc(name)}" data-words="${esc(label)}" data-k="create"${chatDown() ? ' disabled title="The chat model isn’t connected"' : isMaking(name) ? ' disabled' : ''}>Make page</button>${whyNot(name)}</div>` : '';
  }

  /* The notes of a search. Their keys are titles, so that a note keeps the focus when the chat model changes the order. */
  const found = L => L.map(n => noteRow(n, 'n-' + n.title, true)).join('');
  const further = (title, L) => `<div class="fsq-far"><h3 class="fsq-h"><span class="stale">${title}</span></h3>${found(L)}</div>`;
  const picksFor = q => S.picks && S.picks.q === q ? S.picks : {};
  function picked(r, hits) {
    const taken = new Set([...r.yes, ...r.maybe].map(n => n.title)), left = hits.filter(n => !taken.has(n.title));
    return `<h3 class="fsq-h"><span>Notes that fit</span><small aria-live="polite">${r.yes.length || ''}</small></h3>${r.yes.length ? found(r.yes) : '<p class="fsq-end in">The chat model found none that surely fits.</p>'}`
      + (r.maybe.length ? section('Maybe', MAYBE_NOTES, 'pm', r.maybe.length, () => found(r.maybe)) : '') + (left.length ? further('Other results', left) : '');
  }

  /* What was typed can be the name of something that is no topic: dota2. */
  const namedFor = q => S.named && S.named.q === q ? S.named : {};
  function offer(q) {
    const N = namedFor(q).r; if (!N || !source.define) return '';
    const words = N.words.map(w => w.word), more = words.filter(w => w.toLowerCase() !== N.name.toLowerCase()).map(esc), last = more.pop();
    const or = last ? (more.length ? ', ' + more.join(', ') : '') + ' or ' + last : '';
    return `<div class="fsq-ask"><span class="on">${plural(N.notes, 'note')} ${N.notes === 1 ? 'mentions' : 'mention'} <b>${esc(N.name)}</b>${or}.</span><button class="btn" data-act="create" data-name="${esc(N.name)}" data-words="${esc(words.join('\n'))}" data-k="create"${chatDown() || isMaking(N.name) ? ' disabled' : ''}>Make ${esc(N.name)} page</button>${whyNot(N.name)}</div>`;
  }
  const isMaking = name => !!S.making && S.making.name === name && !S.making.error;
  const whyNot = name => S.making && S.making.name === name && S.making.error ? `<p class="in"><b>${esc(S.making.error)}</b></p>` : '';

  /* What the topic pages have about the question. The search results stay below it. */
  const canAsk = () => source.ask && !chatDown() && !searchDown();
  function answer(q) {
    const A = S.asked && S.asked.q === q ? S.asked : null, name = t => `<button class="link" data-act="topic" data-name="${esc(t)}" data-k="at-${esc(t)}">${esc(t)}</button>`;
    if (!A) return canAsk() && !picksFor(q).q ? '<div class="fsq-ask"><button class="btn" data-act="ask" data-k="ask">Find what fits</button><span>or press Enter</span></div>' : '';
    const head = (title, n) => `<h3 class="fsq-h"><span>${title}</span><small aria-live="polite">${n}</small></h3>`;
    if (A.busy) return head(A.topic ? `From the page ${name(A.topic)}` : 'From your topic pages', '<span class="fsq-look">Reading…</span>') + `<p class="fsq-end in">${job() ? 'The chat model is also writing a page, so this can take a minute.' : 'This takes 5 to 10 seconds.'}</p>`;
    const r = A.r, by = new Map((r && r.list || []).map(n => [n.title, n])), rows = (L, k) => L.map((e, i) => entryRow(e, k + i, by, MAYBE)).join('');
    if (!r) return '<div class="fsq-say"><p><b>The chat model didn’t answer.</b></p><p class="soft">Press Enter to try again.</p></div>';
    const has = t => (S.topics || []).some(x => x.name === t && x.page), more = A.others.filter(t => t !== r.topic && has(t));
    const also = more.length ? `<p class="fsq-end in">Look in another page: ${more.map(t => `<button class="link" data-act="ask" data-name="${esc(t)}" data-k="ask-${esc(t)}">${esc(t)}</button>`).join(' · ')}</p>` : '';
    if (!r.topic) return '<div class="fsq-say"><p class="soft">None of your topics fits.</p></div>';
    if (!r.page) return `<div class="fsq-ask"><span class="on">This looks like ${name(r.topic)}, which has no page yet.</span>${source.makePage ? `<button class="btn" data-act="write" data-name="${esc(r.topic)}" data-k="w-${esc(r.topic)}"${job() && job().page === r.topic || queue().includes(r.topic) ? ' disabled' : ''}>Make ${esc(r.topic)} page</button>` : ''}</div>${also}`;
    const maybe = r.maybe.length ? section('Maybe', MAYBE, 'am', r.maybe.length, () => rows(r.maybe, 'am')) : '';
    return `<div class="fsq-ans">${head(`From the page ${name(r.topic)}`, r.entries.length || '')}${r.entries.length ? rows(r.entries, 'a') : '<p class="fsq-end in">Nothing on this page fits.</p>'}${maybe}${also}</div>`;
  }

  /* The notes of a topic that no entry of its page mentions. */
  function rest(T) { const used = new Set(T.page.sections.flatMap(s => s.entries.flatMap(e => e.notes))); return T.list.filter(n => !used.has(n.title)); }

  /* An entry of a page. `by` has the notes by title, `scope` tells the same entry apart in two lists. */
  function entryRow(e, k, by, scope) {
    const N = e.notes.map(t => by.get(t)).filter(Boolean), id = scope + '|' + k;
    if (!N.length) return `<div class="fsq-en gone" title="${esc(e.notes.join(', '))}: renamed or deleted since the page was written"><span class="tx">${esc(e.text)}</span><span class="wh">note not found</span></div>`;
    if (N.length === 1) return `<button class="fsq-en${cls(N[0].title, k)}" ${opens(N[0], k)} title="${esc(N[0].title)}"><span class="tx">${esc(e.text)}</span><span class="wh">${month(N[0].date)}</span></button>`;
    const open = S.groups.has(id), here = !open && N.some((n, x) => isNow(n.title, k + '-' + x)), all = N.every(n => S.seen.has(n.title));
    return `<button class="fsq-en many${here ? ' now' : ''}${all ? ' seen' : ''}" data-act="group" data-id="${esc(id)}" data-k="${k}" data-step tabindex="-1" aria-expanded="${open}"><span class="tx">${esc(e.text)}</span><span class="wh">${N.length} notes${ICON.fold}</span></button>${open ? N.map((n, x) => `<button class="fsq-en sub${cls(n.title, k + '-' + x)}" ${opens(n, k + '-' + x)}><span class="ti">${esc(n.title)}</span><span class="sn">${snippet(n.snippet)}</span></button>`).join('') : ''}`;
  }

  /* With a page: its sections and entries, like the index of a book. */
  function index(T) {
    const by = new Map(T.list.map(n => [n.title, n])), left = rest(T);
    const sec = (title, i, n, inner) => section(title, T.name + '|' + i, 's' + i, n, () => inner);
    const out = T.page.sections.map((s, i) => sec(s.name, i, s.entries.length, s.entries.map((e, j) => entryRow(e, `e${i}-${j}`, by, T.name)).join(''))).join('');
    return out + (left.length ? sec('Not on the page', 'rest', left.length, `<div class="fsq-far">${left.map((n, i) => noteRow(n, 'r' + i)).join('')}</div>`) : '');
  }

  /* Without a page: the notes themselves, newest first. Pages without a date come first. */
  function byDate(L) {
    let last = '';
    return L.map((n, i) => { const g = n.date ? n.date.slice(0, 4) : 'Pages', h = g === last ? '' : `<h3 class="fsq-yr">${g}</h3>`; last = g; return h + noteRow(n, 'n' + i); }).join('');
  }

  const problem = p => `<div class="fsq-say box"><p>${esc(p.text)}</p>${p.command ? command(p.command) : ''}</div>`;
  const command = c => `<pre>${esc(c)}</pre><button class="btn" style="margin-top:0" data-act="copy" data-text="${esc(c)}">Copy command</button>`;

  /* Nothing can work: no server, one that is too old, or one that reads another notebook. */
  const blocked = () => typeof S.server === 'string' ? S.server : S.sv && S.sv.wrongGraph ? 'graph' : null;
  function blockedScreen() {
    const title = { down: 'Server not connected', old: 'The server is too old', graph: 'The server reads another notebook' }[blocked()], p = S.sv.problems[0];
    return `<div class="fsq-scroll"><div class="fsq-say"><h2 class="st">${SIGN.bad}${title}</h2><p>${esc(p.text)}</p>${p.command ? `<p>Paste this into a terminal:</p>${command(p.command)}` : ''}<p class="soft">The panel keeps looking and continues by itself.</p><p><button class="link" data-act="retry">Look now</button><button class="link" style="margin-left:16px" data-act="settings">Settings</button></p></div></div>`;
  }

  function reach() {          // fsq-notes on the Topic page, like "1890 of 2060"
    const w = listMade(), m = w && /^(\d+) of (\d+)$/.exec(w.notes || '');
    return m ? `<p class="fsq-end">These lead to ${+m[1] >= +m[2] ? `all ${num(+m[2])} notes.` : `${num(+m[1])} of ${num(+m[2])} notes. Search finds the rest.`}</p>` : '';
  }

  /* ---------- drawing ---------- */
  let drawn = '', pressed = false, later = false;
  const html = () => (shaded = false, blocked()) ? blockedScreen() : screens[S.view]();
  function render(o = {}) {
    const old = scroller(), active = root.getRootNode().activeElement;
    const k = active && root.contains(active) ? active.dataset.k || null : null;
    if (old && main.dataset.v) scrolls[main.dataset.v] = old.scrollTop;
    const v = S.view === 'topic' ? `topic:${S.topic && S.topic.name}:${S.topic && S.topic.sub || ''}:${!!(S.topic && S.topic.page)}` : S.view;
    main.querySelectorAll('details[data-d]').forEach(d => d.open ? S.open.add(d.dataset.d) : S.open.delete(d.dataset.d));   // its toggle event may still be on the way
    main.innerHTML = drawn = html(); later = false;
    main.dataset.v = v;
    const sc = scroller();
    if (sc) {
      sc.scrollTop = o.top ? 0 : scrolls[v] || 0;
      const first = sc.querySelector('.now[data-step]') || sc.querySelector('[data-step]'); if (first) first.tabIndex = 0;
    }
    if (k) {                 // the focused button may be gone or off now: stay close by, and never leave the panel
      const by = x => [...main.querySelectorAll('[data-k]')].find(e => e.dataset.k === x && !e.disabled), name = k.slice(2);
      const e = by(k) || (k === 'keep' || k === 'replace' ? S.topic && by('w-' + S.topic.name) : k.startsWith('w-') && by('t-' + name) || k.startsWith('n-') && by('pm')) || root;
      if (e !== root.getRootNode().activeElement) e === root ? root.focus({ preventScroll: true }) : focus(e);
    }
    upBtn.hidden = S.view === 'home'; closeBtn.hidden = S.view !== 'home';
    clearBtn.hidden = !input.value;
    drawSign();
    onview(S.view, S);
  }
  /* On the other screens the two lines shrink to one sign beside the field. */
  function drawSign() {
    sign.hidden = S.view === 'home' || S.view === 'server' || !ok(); if (sign.hidden) return;
    const s = states(), x = [s.chat, s.search].find(v => v[0] === 'bad') || [s.chat, s.search].find(v => v[0] === 'busy') || ['ok', 'ready'];
    const t = x[0] === 'ok' ? 'Both models are ready' : `${x === s.chat ? 'Chat' : 'Search'} model: ${says(x)}`, h = mark(x);
    if (sign.dataset.now === h + t) return; sign.dataset.now = h + t;
    sign.innerHTML = h; sign.title = t; sign.setAttribute('aria-label', t + '. Show details');
  }
  function focus(e) {
    if (e.matches('[data-step]')) { main.querySelectorAll('[data-step]').forEach(b => b.tabIndex = -1); e.tabIndex = 0; }
    e.focus({ preventScroll: true });
  }
  function inSight(e) {
    const sc = scroller(); if (!sc || !e) return; const y = (e.closest('.fsq-sec') ? e.closest('section') : e.closest('.fsq-row') || e).offsetTop, h = e.offsetHeight;
    if (y - 60 < sc.scrollTop) sc.scrollTop = y - 60;
    else if (y + h + 24 > sc.scrollTop + sc.clientHeight) sc.scrollTop = y + h + 24 - sc.clientHeight;
  }

  /* ---------- moving about ---------- */
  /* The entries of the page that Logseq shows are marked. */
  function follow(t) {
    if (t.page === S.opened) return;
    S.opened = t.page; S.spot = null; S.seen.add(t.page); render();
  }
  function go(v) { if (S.view !== v) { S.trail.push(S.view); S.view = v; } S.sure = false; render({ top: v !== 'home' }); }
  function up() {
    if (S.view === 'home') return act.close();
    topicNo++;
    if (S.view === 'topic' && S.parent) {      // from a sub-topic to its topic, or back to the one that links here
      const sub = S.topic && S.topic.sub; S.topic = S.parent; S.parent = S.spot = null; const P = S.topic.page; if (sub || !P || P.title === S.opened) render(); else showPage(); refresh();
      const e = main.querySelector(`[data-k="${CSS.escape(sub ? `s-${S.topic.name}/${sub}` : 'also')}"]`); if (e) focus(e); return;
    }
    if (S.view === 'find') clearFind();
    S.view = S.trail.pop() || 'home'; S.sure = false; if (S.view === 'find' && !S.q.trim()) S.view = 'home';
    const name = S.view === 'home' && S.topic && S.topic.name; render();
    const e = name && main.querySelector(`[data-k="${CSS.escape('t-' + name)}"]`) || main.querySelector('[data-step][tabindex="0"]'); if (e) focus(e);
  }
  function clearFind() { input.value = S.q = ''; S.hits = null; S.hitsFor = ''; S.finding = false; findNo++; clearTimeout(findTimer); }
  async function refresh() {
    S.topics = await source.topics() || null;
    if (S.topic) { const T = await source.topic(S.topic.name, S.topic.sub); if (S.topic && T && T.name === S.topic.name && T.sub == S.topic.sub) { if ((T.page && T.page.written) !== (S.topic.page && S.topic.page.written)) S.spot = null; S.topic = T; foldLong(T); } }
    render();
  }
  function openNote(title, sidebar, k) {
    S.seen.add(title);
    if (!sidebar) {
      S.opened = title; S.spot = k;
      if (S.view === 'topic') S.walking = true;
    }
    render();
    if (host.open) host.open(title, { sidebar: !!sidebar, from: S.view });
  }
  async function openTopic(name, sidebar, sub, back) {
    const no = ++topicNo; S.parent = (sub || back) && S.view === 'topic' ? S.topic : null;
    S.topic = null; S.walking = false; S.spot = null; go('topic');
    const T = await source.topic(name, sub); if (S.view !== 'topic' || no !== topicNo) return;
    S.topic = T; foldLong(T); if (T.page) showPage(sidebar, { top: true }); else render({ top: true });
    const e = main.querySelector('.fsq-scroll [data-step]'); if (e) focus(e);
  }
  /* The first time a long page is opened, its sections are the overview. Of a shorter one only the repeats are folded. */
  function foldLong(T) {
    if (!T.page || S.met.has(T.name)) return;
    const L = T.page.sections, long = L.reduce((n, s) => n + s.entries.length, 0) > LONG_PAGE;
    const shut = long ? [...L.keys(), 'rest'] : [...L.keys()].filter(i => L[i].repeated);
    if (!shut.length) return;
    S.met.add(T.name); shut.forEach(i => S.folded.add(T.name + '|' + i));
  }
  /* Logseq shows the page of the topic, and the panel stays beside it as the index. */
  function showPage(sidebar, o) {
    const T = S.topic, t = T && T.page && T.page.title; if (!t) return;
    openPage({ title: t }, sidebar, o);
  }
  function openPage(p, sidebar, o) {
    if (!p) return;
    if (!sidebar) S.opened = p.title;
    render(o);
    if (host.open) host.open(p.title, { sidebar: !!sidebar, from: 'page' });
  }
  function write(name) { S.sure = false; Promise.resolve(source.makePage && source.makePage(name)).then(() => render()); }

  const act = {
    up, close() { host.close && host.close(); }, server() { S.view === 'server' ? up() : go('server'); },
    clear() { clearFind(); if (S.view === 'find') S.view = S.trail.pop() || 'home'; input.focus(); render(); },
    topic(b, e) { openTopic(b.dataset.name, e.shiftKey); },
    sub(b) { openTopic(b.dataset.name, false, b.dataset.sub); },
    also(b, e) { openTopic(b.dataset.name, e.shiftKey, null, true); },
    ask(b) { ask(b.dataset.name); },
    create(b) { create(b.dataset.name, b.dataset.words.split('\n')); },
    async openmine() { openPage(source.openMyTopics && await source.openMyTopics()); },
    open(b, e) { openNote(b.dataset.t, e.shiftKey, b.dataset.k); },
    group(b) { const id = b.dataset.id; S.groups.has(id) ? S.groups.delete(id) : S.groups.add(id); render(); },
    fold(b) { const id = b.dataset.id; S.folded.has(id) ? S.folded.delete(id) : S.folded.add(id); render(); if (host.remember) host.remember([...S.folded].filter(x => x.startsWith('home|'))); },
    write(b) { const T = S.view === 'topic' && S.topic; if (T && T.page && !T.page.keeps_edits) { S.sure = true; render(); const e = main.querySelector('[data-k=keep]'); if (e) e.focus(); } else write(b.dataset.name); },
    replace(b) { write(b.dataset.name); }, keep() { S.sure = false; render(); },
    openpage(b, e) { showPage(e.shiftKey); },
    rest() { S.folded.delete(S.topic.name + '|rest'); render(); const e = [...main.querySelectorAll('.fsq-sec button')].pop(), sc = scroller(); if (e) { focus(e); sc.scrollTop = e.closest('section').offsetTop; } },
    async openlist() { openPage(source.openTopicPage && await source.openTopicPage()); },
    scan() { source.scan && source.scan(); }, make() { source.makeTopics && source.makeTopics(); }, over() { source.startOver && source.startOver(); },
    retry() { source.retry && source.retry(); }, settings() { host.settings && host.settings(); },
    copy(b) {                 // execCommand first: the clipboard API is not always allowed in a plugin's frame
      const s = getSelection(); s.selectAllChildren(b.previousElementSibling);
      if (document.execCommand('copy')) { s.removeAllRanges(); b.textContent = 'Copied'; } else b.textContent = 'Selected, press Ctrl+C';
    },
  };
  root.addEventListener('click', e => { const b = e.target.closest('[data-act]'); if (b && !b.disabled) { e.preventDefault(); act[b.dataset.act](b, e); } });

  root.addEventListener('toggle', async e => {
    const d = e.target.dataset && e.target.dataset.d; if (d == null) return;
    if (e.target.open) S.open.add(d); else S.open.delete(d);
    if (d === 'all' && e.target.open && !S.prompts && source.prompts) { S.prompts = await source.prompts(); render(); }
  }, true);
  /* A click has to land on the button it started on, so a poll never redraws under a pressed button. */
  root.addEventListener('pointerdown', () => pressed = true, true);
  for (const t of ['pointerup', 'pointercancel']) addEventListener(t, () => { if (pressed) setTimeout(() => { pressed = false; if (later) render(); }); }, { signal: host.signal });

  /* ---------- the field ---------- */
  input.addEventListener('input', () => {
    S.q = input.value; clearTimeout(findTimer); findNo++; S.finding = !!S.q.trim();
    if (S.finding && S.view !== 'find') { S.trail.push(S.view); S.view = 'find'; }
    if (!S.finding) { S.hits = null; S.hitsFor = ''; if (S.view === 'find') S.view = S.trail.pop() || 'home'; }
    render(); if (S.finding) findTimer = setTimeout(find, SEARCH_PAUSE);
  });
  const redraw = () => { if (pressed) later = true; else render(); };
  /* Reading takes the chat model seconds, so it is only asked on Enter or a click. It reads the
     page of a topic first, and then picks from the search results. */
  async function ask(topic) {
    const q = S.q.trim(); if (!q || !canAsk()) return;
    const naming = topic ? null : name(q);
    if (!(S.topics || []).some(t => t.kind !== MINE || t.page)) { await naming; return S.q.trim() === q ? pick(q) : undefined; }
    const old = S.asked && S.asked.q === q && S.asked.others || [], A = S.asked = { q, topic, busy: true, others: old };
    S.folded.add(MAYBE); render({ top: true });
    try { A.r = await source.ask(q, topic); } catch (e) { /* said on the screen */ }
    await naming;            // both at once, so that nothing moves down later
    if (S.asked !== A) return;
    A.busy = false; if (!topic) A.others = A.r && A.r.topic ? [A.r.topic, ...A.r.others] : [];      // all pages to choose from, for this question
    S.spot = null; redraw(); if (S.q.trim() === q) pick(q);
  }
  async function name(q) {
    if (!source.terms || namedFor(q).r !== undefined || namedFor(q).busy) return;
    const N = S.named = { q, busy: true };
    try { N.r = await source.terms(q) || null; } catch (e) { /* no offer then */ }
    N.busy = false; if (S.named === N && S.view === 'find') redraw();
  }

  /* A topic of the user. Its words can be changed on the page My topics. */
  async function create(name, words) {
    if (isMaking(name)) return;
    const here = () => [S.view, S.q, S.topic && S.topic.sub].join('|'), at = here(), M = S.making = { name }; render();
    try { await source.define(name, words); } catch (e) { M.error = e.message; }
    if (M.error) return redraw();
    S.making = S.named = null; S.topics = await source.topics() || null;
    if (here() === at) openTopic(name); else redraw();      // not if the user went on meanwhile
  }
  async function pick(q) {
    const P = picksFor(q); if (!source.pick || P.busy || P.r || !canAsk()) return;
    const N = S.picks = { q, busy: true }; S.folded.add(MAYBE_NOTES); redraw();
    try { N.r = await source.pick(q); } catch (e) { N.lost = !S.asked || S.asked.q !== q; }      // with a page's answer, it isn't missed
    N.busy = false; if (S.picks === N) redraw();
  }
  async function find() {
    clearTimeout(findTimer); const no = ++findNo, q = S.q.trim(); if (!q || searchDown()) { S.finding = false; return render(); }
    S.finding = true; render();
    let r = []; S.lost = false; try { r = await source.search(q); } catch (e) { if (no === findNo) S.lost = true; }
    if (no !== findNo) return; S.spot = null; S.hits = r; S.hitsFor = q; S.finding = false; render({ top: true });
  }

  /* ---------- keys ---------- */
  root.addEventListener('keydown', e => {
    if (e.ctrlKey || e.metaKey || e.altKey || e.isComposing) return;
    const typing = e.target === input, k = e.key, stop = () => { e.preventDefault(); e.stopPropagation(); }, b = e.target;
    if (k === 'Escape') { stop(); if (typing && input.value) return act.clear(); return up(); }
    if (typing) {
      if (k === 'Enter' && S.q.trim()) {
        stop(); const q = S.q.trim(), A = S.asked; if (S.hitsFor !== q || S.lost) find();
        if (!A || A.q !== q || !A.busy && !A.r) ask(); else if (!A.busy) pick(q);
      }
      if (k === 'ArrowDown') { stop(); const f = main.querySelector('.fsq-scroll [data-step]'); if (f) { focus(f); inSight(f); } }
      return;
    }
    if (k === '/') { stop(); input.focus(); return input.select(); }
    if (k === 'ArrowRight' && b.matches('.fsq-row .go')) { const w = b.parentNode.querySelector('.mk.btn'); if (w && !w.disabled) { stop(); w.focus({ preventScroll: true }); } return; }
    if (k === 'ArrowLeft' && b.matches('.mk.btn')) { stop(); return focus(b.parentNode.querySelector('.go')); }
    if ((k === 'ArrowRight' && b.getAttribute('aria-expanded') === 'false') || (k === 'ArrowLeft' && b.getAttribute('aria-expanded') === 'true')) { stop(); return act[b.dataset.act](b, e); }
    if (k === 'ArrowDown' || k === 'ArrowUp') {
      const L = [...main.querySelectorAll('.fsq-scroll [data-step]')]; if (!L.length) return; stop();
      const row = b.closest('.fsq-row'), i = L.indexOf(row ? row.querySelector('.go') : b);
      let n = L[i < 0 ? 0 : i + (k === 'ArrowDown' ? 1 : -1)];
      if (S.view === 'topic' && !S.walking && i >= 0 && L[i].dataset.act === 'open') n = L[i];     // the first press opens the note that has the focus
      if (!n) { if (i === 0 && k === 'ArrowUp') input.focus(); return; }
      focus(n); inSight(n);
      if (S.view === 'topic' && n.dataset.act === 'open') { const key = n.dataset.k; openNote(n.dataset.t, false, key); const e2 = main.querySelector(`[data-k="${CSS.escape(key)}"]`); if (e2) focus(e2); }
      return;
    }
    if (k === 'Enter' && e.shiftKey && /^(open|topic|openpage)$/.test(b.dataset.act || '')) { stop(); act[b.dataset.act](b, { shiftKey: true }); }
  });

  render();
  return {
    follow, el: root, state: S, openTopic, refresh, focusSearch() { input.focus(); },
    server(s, v) {
      const first = !ok(); S.server = s; S.sv = v; const was = lastJob, m = job(); lastJob = m ? m.page || 'Topic' : '';
      if (ok() && (S.topics === undefined || first || (was && was !== lastJob))) refresh();     // a page or a list is ready
      if (html() === drawn) return drawSign();
      if (pressed) { later = true; return drawSign(); }
      render();
    },
    show(patch) { Object.assign(S, patch); if (patch.q != null) input.value = patch.q; render(); const e = main.querySelector('.fsq-scroll .now'); if (e) inSight(e); },
  };
};
})();
