// Smoke run of docs/try/index.html: loads the page's script in a vm with a small DOM stand-in and
// draws it. Run by tests/try_page.rs with `node tests/try_page/smoke.js docs/try/index.html`;
// exit 0 and one summary line when every drawing is sound, exit 1 and the problems otherwise.
// What it fails on: any exception, a row count other than 34, a row wider than the terminal,
// `undefined` or `NaN` in a row, a glyph the script can draw that is not one cell wide by class, and a font size,
// row height or frame height that is not a finite, sane number. Section 11 reads what a user sees in the demo data
// (header and rail order, what `u` does on each kind of row, the help scrolled to its last line).
'use strict';
const fs = require('fs');
const vm = require('vm');

function load(html, opts = {}) {
  let script = html.slice(html.indexOf('<script>') + 8, html.lastIndexOf('</script>'));
  script = script.replace(/\}\)\(\);\s*$/, 'globalThis.__peek = () => ({ agentScreen, SCREENS, PREV, cols: () => COLS }); })();');
  let clock = 1_000_000; const errors = [];
  // The page's timers: a callback waits in the queue until `flush` runs it, so a toast, a notice or a page note
  // clears when the run says so and the drawing after it is checked like any other.
  let timers = new Map(), timerId = 0;
  const setTimeout = f => { timers.set(++timerId, f); return timerId; };
  const clearTimeout = id => { timers.delete(id); };
  let measures = 0;
  // The sizes the stand-in measures, so the page's fit code works with real numbers: a monospace advance of 0.6 em
  // (the probe is 50 characters at 100 px), a text box 1.2 em tall, a window as wide as its parent (1400 px) and as
  // tall as its rows, a `main` a little taller than that. `rectW` and `rectH` still force one size on every element.
  const rect = el => {
    measures++;
    const size = parseFloat(el.style.fontSize || (el._parent && el._parent.style.fontSize)) || 0;
    let width = el.clientWidth, height = 20, top = 0;
    if ((el.style.cssText || '').includes('font:100px/1')) { width = 3000; height = 100; }
    else if (el._parent && el._parent.style.cssText && el._parent.style.cssText.includes('font-family')) { width = size * 0.6; height = size * 1.2; }
    else if (el.id === 'term') height = ROWS * (parseFloat(el.style.props['--lh']) || 17);
    else if (el.tagName === 'MAIN') { height = ROWS * (parseFloat(term.style.props['--lh']) || 17) + 140; top = 0; }
    if (opts.rectW) width = opts.rectW;
    if (opts.rectH) height = opts.rectH;
    return { top, left: 0, bottom: top + height, right: width, width, height };
  };
  class El {
    constructor(tag, attrs = {}) { this.tagName = tag.toUpperCase(); this.attrs = attrs; this.id = attrs.id || ''; this._html = ''; this.textContent = ''; this.value = attrs.value || ''; this.checked = !!attrs.checked; this.dataset = {}; this.listeners = {}; this.classSet = new Set(); this.parentElement = new Proxy({}, { get: (t, k) => k === 'classList' ? { toggle() {}, add() {}, remove() {}, contains: () => false } : undefined }); this.style = { props: {}, setProperty(k, v) { this.props[k] = v; } }; this.clientWidth = opts.clientWidth || 1400; this.offsetWidth = 100; this.offsetHeight = 20; }
    addEventListener(t, f) { (this.listeners[t] = this.listeners[t] || []).push(f); }
    fire(t, ev) { for (const f of (this.listeners[t] || [])) f(ev); }
    get classList() { const s = this.classSet; return { toggle: (c, on) => { if (on === undefined) on = !s.has(c); if (on) s.add(c); else s.delete(c); }, add: c => s.add(c), remove: c => s.delete(c), contains: c => s.has(c) }; }
    focus() { this.fire('focus', {}); } closest() { return null; }
    set innerHTML(v) { this._html = v; } get innerHTML() { return this._html; }
    get children() { return []; } querySelectorAll() { return []; } dispatchEvent() {} append() {} appendChild(c) { c._parent = this; } setAttribute() {}
    getBoundingClientRect() { return rect(this); }
  }
  class Row extends El { constructor(h) { super('div'); this._html = h; } closest(s) { return s === '.row' ? this : null; } }
  class Term extends El {
    set innerHTML(v) { const rows = []; const re = /<div class="row">([\s\S]*?)<\/div>/g; let m; while ((m = re.exec(v))) rows.push(new Row(m[1])); this.rows = rows; this._raw = v; for (const o of observers) o(); }
    get innerHTML() { return (this.rows || []).map(r => `<div class="row">${r.innerHTML}</div>`).join(''); }
    querySelectorAll(s) { return s === '.row' ? (this.rows || []) : []; } get children() { return this.rows || []; }
  }
  const observers = [];
  const byId = {}; const term = byId.term = new Term('div', { id: 'term' });
  byId.nameprobe = new El('input', { id: 'nameprobe', value: '~/oss/api' });
  const radios = [];
  for (const m of html.matchAll(/<input type="radio" name="(\w+)" value="([^"]+)"( checked)?>/g)) radios.push(new El('input', { name: m[1], value: m[2], checked: !!m[3] }));
  for (const m of html.matchAll(/<input type="checkbox" id="([\w-]+)"( checked)?>/g)) byId[m[1]] = new El('input', { id: m[1], checked: !!m[2] });
  const buttons = []; for (const m of html.matchAll(/<button data-sc="(\w+)">/g)) { const el = new El('button'); el.dataset.sc = m[1]; buttons.push(el); }
  const orderBody = new El('tbody'); const docListeners = []; const winListeners = {};
  const docEl = new El('html'); const body = new El('body'); const mainEl = new El('main');
  const document = { documentElement: docEl, body, getElementById: id => byId[id] || (byId[id] = new El('div', { id })), querySelector: s => (s === '#ordertable tbody' ? orderBody : s === 'main' ? mainEl : null), querySelectorAll: s => { const m = s.match(/^input\[name=(\w+)\]$/); if (m) return radios.filter(r => r.attrs.name === m[1]); if (s === '[data-sc]') return buttons; return []; }, addEventListener: (t, f) => docListeners.push([t, f]), createElement: t => new El(t) };
  const mq = q => ({ matches: q.includes('max-width: 599px') ? !!opts.phone : false, addEventListener() {} });
  const parentBody = { getAttribute: () => null }; const themeWatchers = new Set();
  const parentWin = opts.frame ? { innerHeight: opts.parentH || 860, document: { querySelector: () => ({ getBoundingClientRect: () => ({ bottom: 48 }) }), body: parentBody }, getComputedStyle: () => ({ scrollMarginTop: '60px' }), addEventListener: (t, f, o) => { const list = (winListeners['p' + t] = winListeners['p' + t] || []); list.push(f); if (o && o.signal) o.signal.addEventListener('abort', () => { const i = list.indexOf(f); if (i >= 0) list.splice(i, 1); }); } } : null;
  const window = { location: { search: opts.embed ? '?embed=1' : '' }, matchMedia: mq, scrollY: 0, innerHeight: opts.innerH || 860, frameElement: opts.frame ? { parentElement: new El('div'), style: {} } : null, addEventListener: (t, f) => (winListeners[t] = winListeners[t] || []).push(f) };
  window.parent = parentWin || window;
  class KeyboardEvent { constructor(t, e) { Object.assign(this, e); this.type = t; } }
  class MutationObserver { constructor(f) { this.f = f; } observe(t) { if (t === term) observers.push(this.f); if (t === parentBody) themeWatchers.add(this); } disconnect() { themeWatchers.delete(this); } }
  const sizeObservers = [];
  class ResizeObserver { constructor(f) { this.f = f; } observe() { sizeObservers.push(this.f); this.f(); } }
  const ctx = { AbortController, document, window, KeyboardEvent, MutationObserver, ResizeObserver, URLSearchParams, Intl, TextEncoder, getComputedStyle: () => ({ fontFamily: 'mono' }), setTimeout, clearTimeout, Date: { now: () => clock }, console };
  ctx.globalThis = ctx;
  vm.runInNewContext(script, ctx, { filename: 'try-script.js' });
  const SHIFT = new Set('ABCDEFGHIJKLMNOPQRSTUVWXYZ?!@#$%^&*()"<>:'.split(''));
  const api = {
    ctx,
    key(k, mods = {}) { clock += 100; const shiftKey = mods.shift !== undefined ? mods.shift : SHIFT.has(k); const key = shiftKey && /^[A-Z]$/.test(k) ? k.toLowerCase() : k; term.fire('keydown', { key, ctrlKey: !!mods.ctrl, shiftKey, altKey: !!mods.alt, metaKey: false, preventDefault() {}, target: term }); },
    type(t) { for (const c of t) api.key(c); },
    check(id, on) { const el = byId[id]; if (!el) throw new Error('no checkbox ' + id); el.checked = on; el.fire('change', {}); },
    radio(n, v) { const el = radios.find(r => r.attrs.name === n && r.attrs.value === v); if (!el) throw new Error(`no radio ${n}=${v}`); radios.filter(r => r.attrs.name === n).forEach(r => { r.checked = r === el; }); el.fire('change', {}); },
    scenario(sc) { const b = buttons.find(x => x.dataset.sc === sc); if (!b) throw new Error('no scenario ' + sc); b.fire('click', {}); },
    click(line) { const row = term.rows[line]; term.fire('click', { target: { closest: s => (s === '.row' ? row : null) } }); },
    rightClick(line) { const row = term.rows[line]; term.fire('contextmenu', { preventDefault() {}, target: { closest: s => (s === '.row' ? row : null) } }); },
    // The frame's own pagehide, as the browser sends it: `persisted` is true when the page goes into the back/forward cache.
    pagehide(persisted) { for (const f of (winListeners.pagehide || [])) f({ persisted }); },
    // A resize of the parent window alone (the frame's own resize listeners stay quiet).
    parentResize() { for (const f of (winListeners.presize || [])) f(); },
    resize() { for (const f of (winListeners.resize || [])) f(); for (const f of (winListeners.presize || [])) f(); for (const f of sizeObservers) f(); },
    text() { return (term.rows || []).map(r => r.innerHTML.replace(/<[^>]+>/g, '').replace(/&lt;/g, '<').replace(/&amp;/g, '&')); },
    rows() { return (term.rows || []).map(r => r.innerHTML); },
    raw() { return term._raw || ''; },
    frame() { return term.innerHTML; },
    winListeners,
    // How many observers the frame still has on its parent's body (the theme watch).
    themeWatchers: () => themeWatchers.size,
    measures: () => measures,
    fontSize: () => term.style.fontSize,
    // What the page's fit code decided: the font size, the row height and the frame's height, in px.
    sizes: () => ({ font: parseFloat(term.style.fontSize), row: parseFloat(term.style.props['--lh']), frame: opts.frame ? parseFloat(window.frameElement.style.height) : null }),
    cols: () => ctx.__peek().cols(),
    flush() { const due = [...timers]; for (const [id, f] of due) if (timers.delete(id)) f(); return due.length; },
  };
  return api;
}

const ROWS = 34;
const BANNED = /undefined|NaN|\[object/;
const problems = new Map();
let drawings = 0;
const glyphs = new Set();
const note = (where, what) => { const k = what; if (!problems.has(k)) problems.set(k, { n: 0, where }); problems.get(k).n++; };

function check(p, cols, where) {
  const rows = p.text();
  drawings++;
  if (rows.length !== ROWS) note(where, `${rows.length} rows, not ${ROWS}`);
  rows.forEach(r => {
    if (r.length > cols) note(where, `a row of ${r.length} columns in a terminal of ${cols}`);
    const bad = r.match(BANNED);
    if (bad) note(where, `"${bad[0]}" drawn: ${r.trim().slice(0, 60)}`);
    for (const c of r) if (c.charCodeAt(0) > 127) glyphs.add(c);
  });
}
// `cols` is a width, or a function that gives it: it is read after `fn` has run, so a step that changes the
// width is checked at the width it leaves.
function step(p, cols, where, fn) {
  try { fn(); } catch (e) { note(where, `exception ${String(e).slice(0, 90)} at ${((e.stack || '').split('\n')[1] || '').trim().slice(0, 60)}`); return false; }
  check(p, typeof cols === 'function' ? cols() : cols, where);
  return true;
}

const html = fs.readFileSync(process.argv[2], 'utf8');
const loadPage = (where, o, cols) => {
  try { const p = load(html, o); check(p, cols, where + ' first drawing'); return p; }
  catch (e) { note(where, `exception on load ${String(e).slice(0, 90)} at ${((e.stack || '').split('\n')[1] || '').trim().slice(0, 60)}`); return null; }
};

// 1. The first view in each way the page opens: embedded, standalone, on a phone.
loadPage('standalone', {}, 160);
loadPage('phone', { phone: true }, 60);
loadPage('embedded without a frame', { embed: true }, 160);

// 2. Each width with the preview on and off, then the views the user meets.
const views = {
  'the first view': () => {},
  'the flat list': p => p.radio('layout', 'flat'),
  'a filter': p => { p.type('api'); },
  'titles off': p => p.check('opt-titles', false),
  'the away machine live': p => p.radio('rmpi', 'live'),
  'every state of the away machine': p => { for (const v of ['connecting', 'notaw', 'oldtaw', 'live', 'dropped']) p.radio('rmpi', v); },
  'the inside view': p => { p.key('j'); p.key('j'); p.key('Enter'); },
  'help': p => p.key('?'),
  'the sessions depth': p => p.radio('depth', 'sessions'),
  'the all depth': p => p.radio('depth', 'all'),
  'the search model': p => p.radio('model', 'search'),
};
for (const cols of [160, 100, 99, 60]) {
  for (const preview of [true, false]) {
    for (const [name, view] of Object.entries(views)) {
      const where = `${cols} columns, preview ${preview ? 'on' : 'off'}, ${name}`;
      const p = loadPage(where, { embed: true, frame: true }, 160);
      if (!p) continue;
      step(p, cols, where, () => { p.radio('width', String(cols)); p.check('opt-preview', preview); });
      if (!step(p, cols, where, () => view(p))) continue;
      if (name !== 'the first view' && name !== 'the flat list' && name !== 'the away machine live') continue;
      step(p, cols, where, () => { for (let i = 0; i < 40; i++) p.key('j'); });
      for (const sc of ['ask', 'finish', 'err', 'retry', 'look', 'reset', 'rask']) {
        step(p, cols, where + ', scenario ' + sc, () => p.scenario(sc));
        step(p, cols, where + ', scenario ' + sc + ' and its timers', () => p.flush());
      }
    }
  }
}

// 3. Every agent kind in every state, at each width a pane can have: the screens themselves.
{
  let peeked = null;
  try { peeked = load(html, { embed: true, frame: true, peek: true }).ctx.__peek(); } catch (e) { note('the screens', `exception on load ${String(e).slice(0, 90)}`); }
  const { agentScreen, SCREENS } = peeked || { agentScreen: null, SCREENS: {} };
  for (const kind of Object.keys(SCREENS).concat(['unknown-kind'])) {
    for (const state of ['working', 'blocked', 'error', 'done', 'idle', 'unknown']) {
      for (const w of [158, 98, 97, 58, 30, 3, 0, -3]) {
        const where = `${kind} ${state} screen at ${w}`;
        let lines;
        try { lines = agentScreen(kind, state, w); } catch (e) { note(where, `exception ${String(e).slice(0, 90)}`); continue; }
        lines.forEach(l => {
          if (l.length > Math.max(w, 30)) note(where, `a screen line of ${l.length} columns at ${w}`);
          if (BANNED.test(l)) note(where, `"${l.match(BANNED)[0]}" drawn`);
          for (const c of l) if (c.charCodeAt(0) > 127) glyphs.add(c);
        });
      }
    }
  }
}

// 4. A seeded fuzz over keys, filters, every radio and checkbox, the scenarios and clicks.
// TAW_SMOKE_SEED moves the random stream (the default is 7).
{
  const SEED = +(process.env.TAW_SMOKE_SEED || 7);
  const rng = seed => { let a = seed >>> 0; return () => { a = (a + 0x6D2B79F5) >>> 0; let t = a; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296; }; };
  const KEYS = ['j', 'k', 'J', 'K', 'h', 'l', 'f', 'a', 'b', 'c', 'd', 'e', 'g', 'n', 'w', 'r', 'x', 'X', 'o', 'y', 'q', 's', 'z', '?', '/', ' ', '1', '2', '3', 'Tab', 'Enter', 'Escape', 'Backspace', 'Home', 'End', 'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight', 'O', 'C', 'Q', 'p', 'v', 'm', 'i', 't', 'u'];
  const CHORDS = [['s', 'ctrl'], ['b', 'ctrl'], ['n', 'ctrl'], ['p', 'ctrl'], ['j', 'ctrl'], ['k', 'ctrl'], ['w', 'ctrl'], ['a', 'ctrl'], ['e', 'ctrl'], ['u', 'ctrl'], ['Tab', 'shift']];
  const WORDS = ['api', '~/o', 'tax', 'docker', 'clau', 'codex', 'gem', 'open', 'studio', 'pi', 'not ans', 'working', 'idle'];
  const RADIOS = { model: ['modal', 'search'], depth: ['agents', 'all', 'sessions'], cursor: ['you', 'attention', 'previous'], naming: ['directory', 'full-path', 'short-path'], layout: ['tree', 'flat'], sort: ['attention', 'sessions'], bar: ['taw', 'own'], width: ['160', '100', '99', '60'], rmpi: ['dropped', 'live', 'connecting', 'notaw', 'oldtaw'], rmwhere: ['app', 'popup'] };
  const CHECKS = ['opt-pif', 'opt-openmark', 'opt-wrap', 'opt-git', 'opt-symbols', 'opt-statustop', 'opt-zoxide', 'opt-dirs', 'opt-labels', 'opt-titles', 'opt-remote', 'opt-preview'];
  const SC = ['ask', 'finish', 'err', 'retry', 'look', 'reset', 'rask'];
  for (let run = 0; run < 6; run++) {
    const r = rng(SEED + run), pick = xs => xs[Math.floor(r() * xs.length)];
    const p = loadPage(`fuzz run ${run}`, { embed: true, frame: true }, 160);
    if (!p) continue;
    const cols = () => p.cols();
    for (let i = 0; i < 60; i++) {
      const x = r(); let name, fn;
      if (x < 0.5) { const k = pick(KEYS); name = 'key ' + k; fn = () => p.key(k); }
      else if (x < 0.6) { const [k, m] = pick(CHORDS); name = m + '-' + k; fn = () => p.key(k, { [m]: true }); }
      else if (x < 0.68) { const w = pick(WORDS); name = 'type ' + w; fn = () => p.type(w); }
      else if (x < 0.8) { const n = pick(Object.keys(RADIOS)), v = pick(RADIOS[n]); name = `radio ${n}=${v}`; fn = () => p.radio(n, v); }
      else if (x < 0.9) { const id = pick(CHECKS), on = r() < 0.5; name = `check ${id}=${on}`; fn = () => p.check(id, on); }
      else if (x < 0.93) { const s = pick(SC); name = 'scenario ' + s; fn = () => p.scenario(s); }
      else if (x < 0.97) { name = 'the timers run'; fn = () => p.flush(); }
      else { const l = Math.floor(r() * ROWS); name = 'click ' + l; fn = () => p.click(l); }
      if (!step(p, cols, `fuzz run ${run} step ${i} (${name})`, fn)) break;
    }
  }
}

// 5. The inside view draws a pane as wide as the terminal: its rules reach the right edge, as a
// full-width pane's would.
for (const cols of [160, 100, 60]) {
  const where = `the inside view at ${cols} columns`;
  const p = loadPage(where, { embed: true, frame: true }, 160);
  if (!p) continue;
  if (!step(p, cols, where, () => { p.radio('width', String(cols)); p.key('Enter'); })) continue;
  const rules = p.text().map(r => r.trimEnd()).filter(r => /^\u2500+$/.test(r));
  if (!rules.length) note(where, 'no rule is drawn in the inside view');
  else if (Math.max(...rules.map(r => r.length)) !== cols) note(where, `the inside view's rules are ${Math.max(...rules.map(r => r.length))} columns, not ${cols}`);
}

// 6. The glyphs. Every non-ASCII glyph a screen draws is in the page's one-cell class, `esc`'s
// `.g` (or its two-cell class `.g2`), or is a no-break space or box drawing, which every monospace font draws in a cell.
// The same holds for every non-ASCII code point the script can draw at all, drawn in this run or not: a static pass
// over the script's text (its `\uXXXX` escapes decoded) lists them. Two things are allowed without being in a class:
// U+2733, the roster's title prefix, which `stripTitle` takes off before anything is drawn (only in a roster title
// and in `stripTitle`'s class: anywhere else it is scanned like any other glyph), and the lone surrogates
// of the regex in `cutAt`, which match halves of a pair and are never drawn.
{
  const re = /replace\(\/\[([^\]]+)\]\/g, c => `<span class="g">/.exec(html);
  if (!re) note('glyph class', 'the one-cell glyph class of esc was not found in the page');
  else {
    const decode = t => t.replace(/\\u\{([0-9a-fA-F]+)\}/g, (m, h) => String.fromCodePoint(parseInt(h, 16))).replace(/\\u([0-9a-fA-F]{4})/g, (m, h) => String.fromCharCode(parseInt(h, 16)));
    const cls = new Set(decode(re[1]));
    const two = /replace\(\/(\S+)\/gu, c => `<span class="g2">/.exec(html);
    const twoSet = new Set(two ? [...two[1]] : []);
    const inClass = g => { const cp = g.codePointAt(0); return cls.has(g) || twoSet.has(g) || g === '\u00a0' || (cp >= 0x2500 && cp <= 0x257f); };
    const hex = g => 'U+' + g.codePointAt(0).toString(16).toUpperCase().padStart(4, '0');
    for (const g of glyphs) if (!inClass(g)) note('glyphs', `the glyph ${g} (${hex(g)}) is drawn but not in esc's one-cell class`);
    // U+2733 is taken out where it is allowed (the roster's titles and `stripTitle`'s class), so any other is scanned.
    const source = decode(html.slice(html.indexOf('<script>') + 8, html.lastIndexOf('</script>')))
      .replace(/title: '\u2733 /g, "title: '").replace(/replace\(\/\^\[\u2733/, 'replace(/^[');
    const seen = new Set();
    for (const g of source) {
      const cp = g.codePointAt(0);
      if (cp < 128 || seen.has(g)) continue;
      seen.add(g);
      if (inClass(g) || (cp >= 0xd800 && cp <= 0xdfff && g.length === 1)) continue;
      note('the script', `the script can draw the glyph ${g} (${hex(g)}), which is not in esc's one-cell class`);
    }
    if (seen.size < 30) note('the script', `only ${seen.size} non-ASCII code points were found in the script: the scan reads nothing`);
  }
}

// 7. The top line names a machine that is not answering, as taw's does: before the clock when no header
// names it (the flat list, a filter that leaves it without a row), and not when its header says it (the tree).
{
  const WORDS = 'pi not connected';
  const top = p => p.text()[0];
  for (const kind of ['app', 'popup']) {
    const here = `the top line in the ${kind}`;
    const p = loadPage(here, { embed: true, frame: true }, 160);
    if (!p) continue;
    if (kind === 'popup') step(p, 160, here, () => { p.radio('rmwhere', 'popup'); p.radio('bar', 'taw'); });
    if (top(p).includes(WORDS)) note(here, `the tree, where pi's header says it, repeats ${WORDS}`);
    if (!p.text().some(r => r.includes('not answering, last seen 2m ago'))) note(here, "pi's header does not say not answering in the tree");
    step(p, 160, here, () => p.radio('layout', 'flat'));
    if (!/pi not connected {2}\u2502 {2}\d\d:\d\d $/.test(top(p))) note(here, `the flat list's top line does not end with the away words and the clock: ${top(p)}`);
    step(p, 160, here, () => p.radio('layout', 'tree'));
    if (top(p).includes(WORDS)) note(here, 'the tree names pi on the top line again after the flat list');
    step(p, 160, here, () => p.radio('layout', 'flat'));
    step(p, 160, here, () => p.radio('rmpi', 'live'));
    if (top(p).includes(WORDS)) note(here, 'a connected pi is named on the top line');
    step(p, 160, here, () => p.radio('rmpi', 'dropped'));
    if (!top(p).includes(WORDS)) note(here, 'pi is not named in the flat list once it drops again');
    // A filter in the tree: pi has a header only while a row of it matches.
    step(p, 160, here, () => p.radio('layout', 'tree'));
    step(p, 160, here, () => { p.key('/'); p.type('claude'); });
    const filtered = top(p);
    const header = p.text().some(r => r.includes('not answering, last seen 2m ago'));
    if (header === filtered.includes(WORDS)) note(here, `under a filter pi's header ${header ? 'is' : 'is not'} drawn and the top line ${filtered.includes(WORDS) ? 'names' : 'does not name'} it: ${filtered.trim()}`);
    step(p, 160, here, () => { p.key('Escape'); p.type('/zzzzq'); });
    if (!top(p).includes(WORDS)) note(here, `a filter that matches nothing leaves pi without a header and without a name: ${top(p).trim()}`);
  }
  // A notice takes the left of the app's top line, as a toast does in taw; the right still names the away machine, with
  // the clock while the notice, a gap and the words and the clock fit, the words alone when they do not.
  for (const cols of [160, 60]) {
    const here = `the app's top line under a notice at ${cols} columns`;
    const p = loadPage(here, { embed: true, frame: true }, 160);
    if (!p) continue;
    step(p, cols, here, () => { p.radio('layout', 'flat'); p.radio('width', String(cols)); });
    step(p, cols, here, () => p.scenario('finish'));
    const line = top(p);
    if (!/^ \u2713 done claude/.test(line)) { note(here, `the notice is not on the left of the top line: ${line.trim()}`); continue; }
    if (!line.includes(WORDS) && cols >= 100) note(here, `the notice hides the away machine: ${line.trim()}`);
    if (cols === 160 && !/pi not connected {2}\u2502 {2}\d\d:\d\d $/.test(line)) note(here, `the right does not end with the away words and the clock: ${line.trim()}`);
    if (cols === 60 && (!/pi not connected $/.test(line) || /\d\d:\d\d/.test(line))) note(here, `the words do not stand alone beside a notice that leaves no room for the clock: ${line.trim()}`);
    p.flush();
    if (/^ \u2713/.test(top(p))) note(here, 'the top line keeps the notice after its timer ran');
  }
  // A narrow line keeps the away words; the clock goes first, then the machine count.
  const p = loadPage('the narrow top line', { embed: true, frame: true }, 160);
  if (p) {
    step(p, 160, 'the narrow top line', () => p.radio('layout', 'flat'));
    for (const cols of [160, 100, 99, 60]) {
      step(p, cols, `the narrow top line at ${cols}`, () => p.radio('width', String(cols)));
      const t = top(p);
      if (!t.includes(WORDS)) note(`the top line at ${cols}`, `the away words are gone: ${t.trim()}`);
      if (t.length > cols) note(`the top line at ${cols}`, `the line is ${t.length} columns`);
      // The clock goes before the machine count: a line with the clock and no count has dropped them in the wrong order.
      if (/\d\d:\d\d/.test(t) && !/\d machines/.test(t)) note(`the top line at ${cols}`, `the clock stays while the machine count is gone: ${t.trim()}`);
    }
  }
}

// 8. A key does not size the window again: the size is worked out on load and on resize, so a key press
// reads no layout (no getBoundingClientRect) and leaves the font size as it was.
{
  const where = 'keys after the first drawing';
  const p = loadPage(where, { embed: true, frame: true, rectW: 1400, rectH: 600 }, 160);
  if (p) {
    const size = p.fontSize(), before = p.measures();
    step(p, 160, where, () => { for (const k of ['j', 'j', 'k', 'Tab', 'j', 'J', 'K', '/', 'Escape']) p.key(k); });
    if (p.measures() !== before) note(where, `${p.measures() - before} layout reads while keys were pressed`);
    if (p.fontSize() !== size) note(where, `the font size went from ${size} to ${p.fontSize()} on keys`);
    const reads = p.measures();
    p.resize();
    if (p.measures() === reads) note(where, 'a resize does not size the window again');
  }
}

// 9. The page's size is a real number: with the stand-in's sizes (a 1400 px frame, an advance of 0.6 em, a parent
// 860 px tall) the fit code works out a font size, a row height and a frame height that are finite and sane at each
// width the run uses, and a narrower terminal never gets a smaller font than a wider one. The sizes are read right
// after the radio alone (picking a width sizes the window), then again after a separate resize, which changes nothing (and settles the frame's height).
{
  const ways = { 'the embedded page in a frame': { embed: true, frame: true }, 'the standalone page': {} };
  for (const [way, o] of Object.entries(ways)) {
    let last = 0; const fonts = {};
    for (const cols of [160, 100, 99, 60]) {
      const where = `${way} at ${cols} columns`;
      const p = loadPage(where, o, 160);
      if (!p) continue;
      if (!step(p, cols, where, () => { p.radio('width', String(cols)); })) continue;
      const { font, row, frame } = p.sizes();
      const sane = (what, v, lo, hi) => { if (!Number.isFinite(v) || v < lo || v > hi) note(where, `the ${what} is ${v}, not a number from ${lo} to ${hi}`); };
      sane('font size', font, 6, 40);
      sane('row height', row, Math.floor(font), Math.floor(font * 1.35));
      if (font < last) note(where, `the font size ${font} is smaller than ${last}, the size at a wider terminal`);
      last = Number.isFinite(font) ? font : last;
      fonts[cols] = font;
      if (!step(p, cols, where, () => { p.resize(); })) continue;
      if (p.sizes().font !== font) note(where, `the font size went from ${font} to ${p.sizes().font} on a resize after the width was picked`);
      // The frame follows its content through a ResizeObserver, which the stand-in fires on a resize.
      if (o.frame) sane('frame height', p.sizes().frame, ROWS * row, 3000);
    }
    if (!(fonts[100] > fonts[160])) note(way, `the font size at 100 columns (${fonts[100]}) is not larger than at 160 (${fonts[160]})`);
  }
}

// 10. What the frame hangs on its parent window goes when the frame is removed (pagehide, persisted false: a parent
// resize then reads no layout), and stays when the page only goes into the back/forward cache (persisted true: a
// parent resize still sizes the window, so Back finds a page that follows the parent).
for (const persisted of [true, false]) {
  const where = `the embedded page after pagehide, persisted ${persisted}`;
  const p = loadPage(where, { embed: true, frame: true }, 160);
  if (!p) continue;
  if (!step(p, 160, where, () => { p.pagehide(persisted); })) continue;
  const before = p.measures();
  p.parentResize();
  const reads = p.measures() - before;
  if (persisted && reads === 0) note(where, 'a parent resize does not size the window after a pagehide that kept the page');
  if (!persisted && reads !== 0) note(where, `${reads} layout reads on a parent resize after the frame was removed`);
  const watching = p.themeWatchers();
  if (persisted && watching !== 1) note(where, `${watching} theme observers on the parent's body after a pagehide that kept the page, wanted 1`);
  if (!persisted && watching !== 0) note(where, `${watching} theme observers still on the parent's body after the frame was removed`);
}

// 11. What a user sees, not only that the page draws: the sessions header and the status rails count the states in
// taw's order, `u` does what taw's does on each kind of row, and the help can be scrolled to its last line. Each check
// reads the drawn text of the demo data, so it fails when the code that draws or does it is taken out.
{
  const ok = (where, cond, what) => { if (!cond) note(where, what); };
  const fresh = (where, o = {}) => { const p = loadPage(where, { embed: true, frame: true }, 160); if (!p) return null; p.text = p.text.bind(p); p.idx = sub => p.text().findIndex(r => r.includes(sub)); p.row = sub => (p.text()[p.idx(sub)] || '').slice(0, 64); p.on = sub => { const i = p.idx(sub); if (i < 0) note(where, `no row shows ${sub}`); else p.click(i); }; p.u = () => { p.flush(); p.key('u'); }; p.said = () => p.text()[p.text().length - 1]; p.chip = () => (p.text().map(r => r.match(/((?:[⏸✗✓]\d+ ?)+) need you/)).find(Boolean) || [])[1]; return p; };
  const GONE = 'not marked unread: ';
  const READ_ONLY = m => `${m}'s rows are acted on from the app: Enter goes there`;

  // The sessions header counts need-you in taw's order, blocked then error then done: the demo has 3, 1 and 2.
  { const where = 'the sessions header'; const p = fresh(where); if (p) {
    ok(where, p.chip() === '⏸3 ✗1 ✓2', `the sessions header does not read blocked 3, error 1, done 2: ${p.chip()}`);
    p.radio('rmwhere', 'popup'); p.radio('bar', 'own');
    ok(where, p.chip() === '⏸3 ✗1 ✓2', `the popup's sessions header does not read blocked 3, error 1, done 2: ${p.chip()}`); } }

  // The status rail counts blocked, error, working, done, idle, in that order: tmux's own bar in the popup, and the
  // status line inside a session.
  { const where = 'the status rails'; const p = fresh(where); if (p) {
    const order = line => (line.match(/[⏸✗⏵✓○?]\d+/g) || []).map(x => x[0]).join('');
    p.radio('rmwhere', 'popup'); p.radio('bar', 'own');
    ok(where, order(p.text()[0]) === '⏸✗⏵✓○', `tmux's bar does not count blocked, error, working, done, idle: ${p.text()[0].trim().slice(-40)}`);
    const q = fresh(where); q.key('Enter');
    ok(where, order(q.text()[0]) === '\u23f8\u2717\u23f5\u2713\u25cb', `the status line inside a session does not count blocked, error, working, done, idle: ${q.text()[0].trim().slice(-40)}`); } }

  // `u` on an agent looked at after a finished turn puts done back, and the header counts it.
  { const where = 'u on an idle agent that finished a turn'; const p = fresh(where); if (p) {
    p.radio('rmwhere', 'popup'); p.on('Review PR 42'); ok(where, p.row('Review PR 42').includes('idle'), 'the sample is not idle before u');
    p.u();
    ok(where, p.row('Review PR 42').includes('✓ claude') && p.row('Review PR 42').includes('done'), `the agent did not become done: ${p.row('Review PR 42').trim().slice(0, 60)}`);
    ok(where, p.chip() === '⏸3 ✗1 ✓3', `the header did not count one more done: ${p.chip()}`);
    // and `u` on that unseen done reads it again
    p.u(); ok(where, p.row('Review PR 42').includes('idle') && p.chip() === '⏸3 ✗1 ✓2', `a second u did not read it: ${p.row('Review PR 42').trim().slice(0, 60)} ${p.chip()}`); } }

  // `u` on a done nobody has looked at marks it read: idle, and one fewer done in the header.
  { const where = 'u on a done that was not looked at'; const p = fresh(where); if (p) {
    p.radio('rmwhere', 'popup'); p.on('update the snaps'); ok(where, p.row('update the snaps').includes('done'), 'the sample is not done before u');
    p.u();
    ok(where, p.row('update the snaps').includes('idle') && !p.row('update the snaps').includes('done'), `the done was not marked read: ${p.row('update the snaps').trim().slice(0, 60)}`);
    ok(where, p.chip() === '⏸3 ✗1 ✓1', `the header did not count one fewer done: ${p.chip()}`); } }

  // The right-click menu of an agent row has taw's mark unread entry, or mark read on an unseen done, and its `u`
  // does what the list's `u` does.
  { const where = 'the right-click menu marks unread or read'; const p = fresh(where); if (p) {
    const shown = label => p.text().some(r => r.includes('u  ' + label));
    p.radio('rmwhere', 'popup'); p.flush(); p.rightClick(p.idx('Review PR 42'));
    ok(where, shown('mark unread'), `the menu of an idle agent has no mark unread entry: ${p.text().filter(r => r.includes('paste image')).join(' | ').trim()}`);
    p.key('u');
    ok(where, p.row('Review PR 42').includes('done') && p.chip() === '⏸3 ✗1 ✓3', `the menu's mark unread did not put done back: ${p.row('Review PR 42').trim().slice(0, 60)} ${p.chip()}`);
    p.flush(); p.rightClick(p.idx('Review PR 42'));
    ok(where, shown('mark read') && !shown('mark unread'), 'the menu of an unseen done does not say mark read');
    p.key('u');
    ok(where, p.row('Review PR 42').includes('idle') && p.chip() === '⏸3 ✗1 ✓2', `the menu's mark read did not read it: ${p.row('Review PR 42').trim().slice(0, 60)} ${p.chip()}`); } }

  // `u` on any other state says why, in taw's words, and changes nothing.
  for (const [what, sub, why] of [['working', 'Add signup form', 'it is not idle after a finished turn'], ['blocked', 'Triage the error', 'it is not idle after a finished turn'], ['error', 'Export the audit', 'it is not idle after a finished turn'], ['idle without a turn', 'gemini     2:zsh.2', 'it has not finished a turn']]) {
    const where = `u on a ${what} agent`; const p = fresh(where); if (!p) continue;
    p.radio('rmwhere', 'popup'); const before = p.row(sub); p.on(sub); p.u();
    ok(where, p.said().includes(GONE + why), `the toast is not "${GONE}${why}": ${p.said().trim()}`);
    ok(where, p.row(sub) === before && p.chip() === '⏸3 ✗1 ✓2', 'the agent or the header changed');
  }

  // Another machine's row in the popup is read-only: u says so and changes nothing; in the app a live machine's row is acted on.
  { const where = "u on another machine's row in the popup"; const p = fresh(where); if (p) {
    p.radio('rmwhere', 'popup'); const before = p.row('resize the thumb');
    p.on('resize the thumb'); p.u();
    ok(where, p.said().includes(READ_ONLY('studio')), `the toast is not the read-only words: ${p.said().trim()}`);
    ok(where, p.row('resize the thumb') === before, `the studio row changed: ${p.row('resize the thumb').trim().slice(0, 60)}`);
    p.on('Water schedule'); p.u(); ok(where, p.said().includes(READ_ONLY('studio')), `the toast on a working row is not the read-only words: ${p.said().trim()}`);
    p.radio('rmwhere', 'app'); p.on('resize the thumb'); p.u();
    ok(where, p.row('resize the thumb').includes('idle') && !p.row('resize the thumb').includes('done'), `in the app u did not read the studio row: ${p.row('resize the thumb').trim().slice(0, 60)}`); } }

  // `u` on a machine's name row: the read-only words in the popup, the not-an-agent words in the app, and the
  // not-connected words for a machine that is away.
  { const where = "u on a machine's name row"; const p = fresh(where); if (p) {
    p.radio('rmwhere', 'popup'); p.on('● studio'); p.u(); ok(where, p.said().includes(READ_ONLY('studio')), `the popup's toast is not the read-only words: ${p.said().trim()}`);
    p.on('● pi'); p.u(); ok(where, p.said().includes('pi is not connected'), `the away machine's toast is not the not-connected words: ${p.said().trim()}`);
    p.radio('rmwhere', 'app'); p.on('● studio'); p.u(); ok(where, p.said().includes('only an agent row can be marked unread'), `the app's toast is not the not-an-agent words: ${p.said().trim()}`);
    ok(where, !p.text().some(r => r.includes('needs a session row')), 'the page-only words are drawn'); } }

  // A machine that is away says the not-connected words before the read-only words, in the popup too, as taw's refusal does:
  // x, r and w on its row, and x on its name row. Once it answers, the same keys say the read-only words.
  { const where = "x, r and w on an away machine's rows in the popup"; const p = fresh(where); if (p) {
    p.radio('rmwhere', 'popup');
    for (const [sub, keys] of [['restic prune sch', ['x', 'r', 'w']], ['● pi', ['x']]]) for (const k of keys) {
      p.on(sub); p.flush(); p.key(k);
      ok(where, p.said().includes('pi is not connected'), `${k} on ${sub} does not say the not-connected words: ${p.said().trim()}`);
      ok(where, !p.said().includes('acted on from the app'), `${k} on ${sub} says the read-only words: ${p.said().trim()}`); }
    p.radio('rmpi', 'live');
    for (const k of ['x', 'r', 'w']) { p.on('restic prune sch'); p.flush(); p.key(k); ok(where, p.said().includes(READ_ONLY('pi')), `${k} on a live pi row does not say the read-only words: ${p.said().trim()}`); } } }

  // The help scrolls as taw's does, so every line can be reached: j and k by a line, PageDown and PageUp by ten, Home
  // to the top, the last line reachable at each width, and Esc closes it.
  for (const cols of [160, 100, 60]) {
    const where = `the help at ${cols} columns`; const p = fresh(where); if (!p) continue;
    p.radio('width', String(cols));
    const LAST = 'window 2, named zsh', FIRST = 'next / previous row', MID = 'Tab / Shift-Tab', hasLine = (sub) => p.text().some(r => r.includes(sub)), at = sub => p.idx(sub);
    p.key('?');
    ok(where, hasLine(FIRST) && !hasLine(LAST), 'the help does not open at its top with its end out of sight');
    ok(where, p.text()[p.text().length - 1].includes('j/k scroll'), `the hint does not say j/k scroll: ${p.text()[p.text().length - 1].trim()}`);
    const top = at(MID); p.key('j'); ok(where, at(MID) === top - 1, 'j does not scroll the help by one line');
    p.key('ArrowDown'); ok(where, at(MID) === top - 2, 'Down does not scroll the help by one line');
    p.key('k'); p.key('ArrowUp'); ok(where, at(MID) === top, 'k and Up do not scroll back');
    // The help is only a few lines taller than the window, so ten lines is more than it can move: PageDown shows the end.
    p.key('PageDown'); ok(where, hasLine(LAST) && !hasLine(MID), 'PageDown does not scroll the help to its end');
    p.key('PageUp'); ok(where, at(MID) === top && !hasLine(LAST), 'PageUp does not scroll the help back to its top');
    p.key('PageDown'); p.key('Home'); ok(where, at(MID) === top && !hasLine(LAST), 'Home does not go to the top');
    for (let i = 0; i < 80; i++) p.key('j');
    ok(where, hasLine(LAST), 'the last line of the help cannot be reached');
    ok(where, p.text().some(r => r.includes('╰')), "the help's bottom border is not drawn at the end");
    p.key('Escape'); ok(where, !hasLine('legend'), 'Esc does not close the help');
    p.key('?'); ok(where, hasLine(FIRST), 'the help does not open at the top again'); p.key('q'); ok(where, !hasLine('legend'), 'q does not close the help');
  }
}

if (problems.size) {
  for (const [what, v] of problems) console.log(`FAIL x${v.n} ${what} (first: ${v.where})`);
  process.exit(1);
}
console.log(`try page smoke ok: ${drawings} drawings, ${glyphs.size} glyphs`);
