const T = window.__TAURI__;
const call = T
  ? (name, args) => T.core.invoke(name, args)
  : (await import('./demo.js')).call;

const $ = id => document.getElementById(id);
const el = (tag, props = {}, ...kids) => {
  const e = Object.assign(document.createElement(tag), props);
  e.append(...kids);
  return e;
};
const mac = /Mac/.test(navigator.userAgent) && !/iPhone|iPad/.test(navigator.userAgent);
const windows = /Windows/.test(navigator.userAgent);
const phone = /Android/.test(navigator.userAgent);
const touch = matchMedia('(pointer:coarse)').matches;
// Windows draws its own title bar, so ours makes room.
document.documentElement.classList.toggle('framed', !!T && !mac && !phone);

let view = { name: '', code: '', hidden: false, people: [], jobs: [], offers: [], joined: [], asks: [], agents: null, rules: [], blocked: [] };
let problem = '';
// What another app shared into Toss on a phone. The next tap on someone sends it.
let handed = null;

// ---- Words ----

const size = b => b >= 1e9 ? `${+(b / 1e9).toFixed(1)} GB` : b >= 1e6 ? `${Math.round(b / 1e6)} MB` : `${Math.max(1, Math.round(b / 1e3))} KB`;
const time = s => s >= 5400 ? `${Math.round(s / 3600)} hours left` : s >= 90 ? `${Math.round(s / 60)} min left` : `${Math.max(1, Math.ceil(s))} sec left`;
const percent = j => j.size ? Math.min(99, Math.floor(j.moved / j.size * 100)) : 0;

function words(p, j) {
  if (!j) return !p.contact ? 'Nearby, not added' : p.refused ? 'Their link was already used' : p.nearby ? 'Nearby' : p.online ? 'Online' : 'Away';
  switch (j.stage) {
    case 'reading': return 'Getting ready';
    case 'waiting': return j.sending ? 'Sends when online' : `Paused\n${size(j.moved)} of ${size(j.size)}`;
    case 'asking': return 'Not accepted yet';
    case 'moving': return j.moved >= j.size ? 'Finishing' : `${size(j.moved)} of ${size(j.size)}\n${j.rate ? time((j.size - j.moved) / j.rate) : 'Starting'}`;
    case 'done': return !j.sending ? (j.skipped ? `Received, without ${j.skipped} blocked by Windows Security` : 'Received') : j.skipped ? `Delivered, without ${j.skipped} ${j.skipped > 1 ? 'links' : 'link'}` : 'Delivered';
    case 'declined': return 'Declined';
    default: return j.sending ? 'Not sent' : 'Not received';
  }
}

// ---- Home ----

const cards = new Map();
const running = j => ['moving', 'asking', 'reading'].includes(j.stage);
const active = j => running(j) || j.stage === 'waiting';

// Someone nearby can be kept in the list once files have reached them.
const keepable = (p, j) => j.stage === 'done' && j.sending && !p.contact;

function jobOf(id) {
  return view.jobs.filter(j => j.peer === id).sort((a, b) => running(b) - running(a) || b.id - a.id)[0];
}

function card(p) {
  let c = cards.get(p.id);
  if (c) return c;
  const b = el('b'), i = el('i'), name = el('span', { className: 'text' }), tag = el('span', { className: 'tag' }), state = el('span', { className: 'state' });
  const who = el('button', { className: 'who' }, el('span', { className: 'disc', ariaHidden: 'true' }, b, i), el('span', { className: 'name' }, name, tag), state);
  const act = el('button', { className: 'act' });
  c = { li: el('li', { className: 'person' }, who, act), who, act, b, i, name, tag, state };
  c.li.dataset.id = p.id;
  who.onclick = () => choose(p.id);
  act.onclick = () => {
    const j = jobOf(p.id);
    if (!j) { choose(p.id, true); return; }
    // One slip must not throw away hours of work.
    if (active(j) && j.moved > 1e9 && act.textContent !== 'Stop?') {
      set(act, 'Stop?');
      c.sure = setTimeout(() => { c.sure = null; draw(); }, 3000);
      return;
    }
    clearTimeout(c.sure);
    c.sure = null;
    if (j.stage === 'done' && !j.sending) call('show', { job: j.id }).catch(report).finally(() => call('cancel', { job: j.id }));
    else {
      if (j.stage === 'done') call('keep', { person: p.id });
      call('cancel', { job: j.id });
    }
  };
  cards.set(p.id, c);
  return c;
}

const plus = el('li', { className: 'person add' },
  el('button', { className: 'who', onclick: () => open('add') }, el('span', { className: 'disc' }), el('span', { className: 'name' }, el('span', { className: 'text', textContent: 'Add' }))));
plus.querySelector('.disc').innerHTML = '<svg viewBox="0 0 28 28" fill="none" aria-hidden="true"><path d="M14 4v20M4 14h20"/></svg>';

const set = (node, text) => { if (node.textContent !== text) node.textContent = text; };
const spoken = new Map();

function draw() {
  const list = $('people'), wanted = [];
  for (const p of view.people) {
    const c = card(p), j = jobOf(p.id), moving = j?.stage === 'moving';
    const face = moving ? `${percent(j)}` : [...p.name][0].toUpperCase();
    set(c.b, face); set(c.i, face);
    set(c.name, p.name);
    c.who.title = p.name;
    c.tag.hidden = !p.tag; set(c.tag, p.tag ?? '');
    set(c.state, words(p, j));
    c.li.classList.toggle('away', !p.online && j?.stage !== 'done');
    c.li.classList.toggle('new', !p.contact && !j);
    c.li.classList.toggle('count', moving);
    c.li.classList.toggle('asking', j?.stage === 'asking' || j?.stage === 'reading');
    c.li.style.setProperty('--full', !j ? '0%' : moving ? `${j.size ? j.moved / j.size * 100 : 0}%` : j.stage === 'done' ? '100%' : '0%');
    // On a Mac one picker takes files and folders alike. Elsewhere a click on the person is for files.
    const folders = !j && !mac && (phone || !touch) && !p.refused && !handed;
    c.act.hidden = !folders && (!j || (j.stage === 'done' && j.sending && p.contact) || j.stage === 'declined');
    if (!c.sure) set(c.act, !j ? 'Send a folder' : active(j) ? 'Stop' : keepable(p, j) ? 'Keep in my list' : j.stage === 'done' ? (mac ? 'Show in Finder' : phone ? 'Open' : 'Show files') : 'OK');
    if (j) speak(p, j);
    if (j && (j.stage === 'declined' || (j.stage === 'done' && j.sending))) fade(j.id, keepable(p, j) ? 30 : 6);
    wanted.push(c.li);
  }
  wanted.push(plus);
  if (list.children.length !== wanted.length || wanted.some((n, k) => list.children[k] !== n)) {
    const had = document.activeElement;
    list.replaceChildren(...wanted);
    if (list.contains(had)) had.focus();
  }
  for (const id of cards.keys()) if (!view.people.some(p => p.id === id)) cards.delete(id);
  // Someone who is gone has no card to say it on, so it is said below, for a while.
  for (const j of view.jobs) if (j.stage === 'failed' && !cards.has(j.peer)) fade(j.id, 300);
  hint();
  question();
}

const fading = new Set();
function fade(job, seconds) {
  if (fading.has(job)) return;
  fading.add(job);
  setTimeout(() => { fading.delete(job); call('cancel', { job }); }, seconds * 1000);
}

function speak(p, j) {
  const key = `${j.id}${j.stage}`;
  if (spoken.get(p.id) === key) return;
  spoken.set(p.id, key);
  if (j.stage !== 'moving') $('say').textContent = `${p.name}: ${words(p, j)}`;
}

function hint() {
  const h = $('hint');
  const failed = view.jobs.find(j => j.stage === 'failed');
  const slow = view.people.find(p => p.relayed && jobOf(p.id)?.stage === 'moving');
  const refused = view.people.find(p => p.refused);
  const text = problem || (handed ? `Tap who gets ${handed}.` : '') || (failed ? `${failed.who}: ${failed.error}` : '')
    || (refused ? `Ask ${refused.name} for a new link, then press Add and paste it.` : '')
    || (slow ? `Can't reach ${slow.name} directly, so this will be very slow. Another Wi-Fi or a phone hotspot often fixes it.` : '')
    || (!view.people.length ? 'Open Toss on a computer near you and it shows up here. For anyone further away, press Add.' : '')
    || (!view.people.some(p => p.nearby) && lonely ? nobody : '')
    || (phone || touch ? 'Tap someone to send them files.' : 'Drop files or folders on someone, or click them.');
  set(h, text);
}

// Nobody nearby after a while can mean that macOS was told to keep Toss off the local network.
const nobody = windows
  ? 'Nobody nearby. If someone should be, run the Toss installer again and choose Yes when Windows asks.'
  : phone ? 'Nobody nearby. If someone should be, check that both of you are on the same Wi-Fi.'
  : 'Nobody nearby. If someone should be, check that Local Network is on for Toss in System Settings, Privacy & Security.';
let lonely = false;
setTimeout(() => { lonely = true; hint(); }, 20000);

let problemTimer;
function report(e) {
  problem = String(e?.message ?? e);
  clearTimeout(problemTimer);
  problemTimer = setTimeout(() => { problem = ''; hint(); }, 10000);
  hint();
}

// ---- Sending ----

async function choose(id, folder = false) {
  try { await call('choose', { to: id, folder }); } catch (e) { report(e); }
  if (handed) look();
}
async function look() {
  handed = await call('shared', { forget: false }).catch(() => null);
  draw();
}

function target(x, y) {
  const id = document.elementFromPoint(x, y)?.closest('.person')?.dataset.id;
  for (const [key, c] of cards) c.li.classList.toggle('over', key === id);
  return id;
}

function drag(kind, x, y, paths) {
  if (!$('offer').hidden) { document.body.classList.remove('dropping'); return; }
  if (kind === 'leave' || kind === 'drop') {
    const id = kind === 'drop' && target(x, y);
    document.body.classList.remove('dropping');
    for (const c of cards.values()) c.li.classList.remove('over');
    if (id) call('send', { to: id, paths }).catch(report);
    return;
  }
  if (current && current !== 'offer') close();
  document.body.classList.add('dropping');
  target(x, y);
}

// ---- Screens ----

let current = null, before = null;
function open(id) {
  if (current) close();
  current = id;
  before = document.activeElement;
  $(id).hidden = false;
  $('home').inert = true;
  $('open-settings').hidden = true;
  bars();
  if (id === 'add') { set($('copy'), phone ? 'Send my link' : 'Copy my link'); set($('add-note'), 'Send them your link. They stay in your list after that.'); $('paste').value = ''; $('copy').focus(); }
  if (id === 'settings') { $('name').value = view.name; set($('code'), view.code); settings(); $('settings').querySelector('[data-close]').focus(); }
}
function close() {
  if (!current) return;
  $(current).hidden = true;
  current = null;
  $('home').inert = false;
  $('open-settings').hidden = false;
  bars();
  before?.focus?.();
}
// Android's back button. Says whether there was something here to close.
window.back = () => {
  if (handed) { handed = null; call('shared', { forget: true }); draw(); return true; }
  if (!current || current === 'offer') return false;
  close();
  return true;
};
$('open-settings').onclick = () => open('settings');
document.querySelectorAll('[data-close]').forEach(b => b.onclick = close);
addEventListener('keydown', e => { if (e.key === 'Escape' && current && current !== 'offer') close(); });

// Questions take over the window: who used my link, and whether to take files.
let asked = null, unlock;
function question() {
  const j = view.joined[0], o = view.offers[0], a = view.asks[0];
  const key = j ? `joined ${j.id}` : o ? `offer ${o.id}` : a ? `ask ${a.id}` : null;
  if (key === asked) return;
  if (!key) {
    asked = null;
    if (current === 'offer') close();
    return;
  }
  asked = key;
  open('offer');
  $('always').checked = false;
  $('always').parentElement.hidden = !!j || !o && !a.always;
  if (j) {
    set($('offer-title'), `${j.name} used your link`);
    set($('offer-note'), `Is that who you sent it to? If you aren't sure, ask them for their code. It should be ${j.code}.`);
    set($('no'), 'No'); set($('yes'), 'Yes, add them');
  } else if (!o) {
    agentQuestion(a);
  } else {
    set($('offer-title'), `${o.name} is sending you ${o.title}`);
    const what = `${size(o.size)}${o.files > 1 ? ` in ${o.files.toLocaleString()} files` : ''}. It goes to Downloads.`;
    set($('offer-note'), o.contact ? what : `${what} This device isn't in your list, so only accept if you know it.`);
    set($('always-text'), o.contact ? `Always accept from ${o.name}` : 'Keep in my list and always accept');
    set($('no'), 'Decline'); set($('yes'), 'Accept');
  }
  $('offer-title').focus();
  // A click or key press meant for something else must not answer a question that just appeared.
  for (const b of [$('yes'), $('no')]) b.disabled = true;
  clearTimeout(unlock);
  unlock = setTimeout(() => { for (const b of [$('yes'), $('no')]) b.disabled = false; }, !j && !o ? 1500 : 500);
}
// What an agent calls itself is only its own word, so it never comes first.
function agentQuestion(a) {
  if (a.kind === 'use') {
    set($('offer-title'), 'Let AI agents use Toss?');
    set($('offer-note'), `One on this computer asks. It calls itself “${a.agent}”. Agents will see who is in your list. You are asked before they send anything.`);
    set($('no'), 'No'); set($('yes'), 'Allow');
  } else {
    set($('offer-title'), `Send ${a.title} to ${a.who}?`);
    const worry = a.worries.length ? ` It contains ${a.worries.slice(0, 3).join(', ')}${a.worries.length > 3 ? ' and more' : ''}, which looks like a password or key.` : '';
    set($('offer-note'), `An AI agent asks. It calls itself “${a.agent}”. ${size(a.size)}${a.files > 1 ? ` in ${a.files.toLocaleString()} files` : ''} from ${a.place}.${worry}`);
    set($('always-text'), `Always allow from ${a.always} to ${a.who}`);
    set($('no'), "Don't send"); set($('yes'), 'Send');
  }
}
function reply(yes) {
  const [kind, id] = asked.split(' ');
  if (kind === 'joined') call('confirm', { person: id, right: yes });
  else if (kind === 'ask') call('answer_agent', { ask: +id, yes, always: $('always').checked });
  else call('answer', { offer: +id, yes, always: $('always').checked });
}
$('yes').onclick = () => reply(true);
$('no').onclick = () => reply(false);

$('copy').onclick = async () => {
  try {
    await call('copy_invite');
    if (!phone) set($('copy'), 'Copied');
    set($('add-note'), `${phone ? '' : 'Now paste it to them in any chat. '}It works for one person, for 3 days. Only send it to them.`);
  } catch (e) { set($('add-note'), String(e)); }
};
async function join() {
  const link = $('paste').value.trim();
  if (!link) return;
  try {
    const name = await call('add', { link });
    close();
    report(`Added ${name}. If they ask, your code is ${view.code}.`);
    $('say').textContent = `Added ${name}`;
  } catch (e) { set($('add-note'), String(e)); }
}
$('paste').onpaste = () => setTimeout(join);
$('paste').onkeydown = e => { if (e.key === 'Enter') join(); };

const worn = () => localStorage.look || 'auto';
function wear(value) {
  localStorage.look = value;
  if (value === 'auto') delete document.documentElement.dataset.look;
  else document.documentElement.dataset.look = value;
  if (phone) bars(); else call('look', { value }).catch(() => {});
}
// On a phone the clock has to stay readable, also while a question turns the window over.
const dim = matchMedia('(prefers-color-scheme:dark)');
function bars() {
  if (!phone) return;
  const dark = worn() === 'black' || (worn() === 'auto' && dim.matches);
  call('look', { value: dark !== (current === 'offer') ? 'dark' : 'light' }).catch(() => {});
}
dim.addEventListener('change', bars);
wear(worn());
for (const r of document.getElementsByName('look')) {
  r.checked = r.value === worn();
  r.onchange = () => wear(r.value);
}
$('name').onchange = () => call('rename', { name: $('name').value });
$('agents').onchange = () => call('let_agents', { allowed: $('agents').checked });
$('agent-setup').onclick = async () => {
  try { await call('copy_agent_setup'); set($('agent-setup'), 'Copied. Paste it to your agent'); } catch (e) { set($('agent-setup'), String(e)); }
};
// Agents work on computers. A phone is someone in their list.
for (const id of ['agents', 'agent-setup']) (id === 'agents' ? $(id).parentElement : $(id)).hidden = phone;
$('visible').onchange = () => call('hide', { hidden: !$('visible').checked });

function settings() {
  $('visible').checked = !view.hidden;
  $('agents').checked = !!view.agents;
  set($('agent-setup'), 'Connect an AI agent');
  $('rules').replaceChildren(...view.rules.map((r, index) => {
    const gone = el('button', { className: 'act', textContent: 'Remove' });
    gone.onclick = async () => {
      // The others move up, so a second click would hit the wrong one.
      for (const b of $('rules').querySelectorAll('button')) b.disabled = true;
      await call('forget_rule', { index });
      setTimeout(settings, 200);
    };
    return el('div', { className: 'row' }, el('span', { textContent: `Agents may send ${r.from} to ${r.to}` }), gone);
  }));
  const known = view.people.filter(p => p.contact).map(p => {
    const always = el('input', { type: 'checkbox', className: 'switch', checked: p.trusted });
    always.setAttribute('aria-label', `Always accept from ${p.name}`);
    always.onchange = () => call('trust', { person: p.id, trusted: always.checked });
    const gone = el('button', { className: 'act', textContent: 'Remove' });
    gone.setAttribute('aria-label', `Remove ${p.name}`);
    gone.onclick = () => {
      if (gone.textContent === 'Remove') { gone.textContent = 'Remove?'; setTimeout(() => gone.textContent = 'Remove', 3000); return; }
      call('remove', { person: p.id });
      gone.closest('.row').remove();
    };
    return el('div', { className: 'row' }, el('span', { textContent: p.name }), el('span', { className: 'tools' }, gone, 'Always accept', always));
  });
  // Someone nearby who isn't in the list can be kept away, and let back in.
  const other = (name, state, word, name2, args) => {
    const act = el('button', { className: 'act', textContent: word });
    act.setAttribute('aria-label', `${word} ${name}`);
    act.onclick = async () => { await call(name2, args); setTimeout(settings, 200); };
    return el('div', { className: 'row' }, el('span', { textContent: name }), el('span', { className: 'tools' }, state, act));
  };
  const near = view.people.filter(p => !p.contact).map(p => other(p.name, 'Nearby', 'Block', 'block', { person: p.id }));
  const gone = view.blocked.map(b => other(b.name, 'Blocked', 'Unblock', 'unblock', { code: b.code }));
  $('known').replaceChildren(...known, ...near, ...gone);
}

// ---- Start ----

function update(v) { view = v; draw(); }

if (T) {
  await T.event.listen('view', e => update(e.payload));
  await T.event.listen('trouble', e => { problem = e.payload; hint(); });
  if (phone) { await T.event.listen('shared', look); look(); }
  else await T.webview.getCurrentWebview().onDragDropEvent(({ payload: e }) => {
    // Named physical pixels, but on a Mac these are already the same units the page uses.
    const s = mac ? 1 : devicePixelRatio;
    drag(e.type, (e.position?.x ?? 0) / s, (e.position?.y ?? 0) / s, e.paths);
  });
} else {
  addEventListener('view', e => update(e.detail));
  const at = e => { e.preventDefault(); drag(e.type === 'drop' ? 'drop' : 'over', e.clientX, e.clientY, ['demo']); };
  addEventListener('dragover', at);
  addEventListener('drop', at);
}
// The window is not a web page: no reloading, printing or searching.
addEventListener('keydown', e => {
  if (e.key === 'F5' || ((e.ctrlKey || e.metaKey) && ['p', 'r', 'f', 'g', 'j'].includes(e.key.toLowerCase()))) e.preventDefault();
});
addEventListener('contextmenu', e => { if (!e.target.closest('input')) e.preventDefault(); });
// The engine may still be starting; then the first news arrives by itself.
call('view').then(update).catch(() => { $('hint').textContent = phone ? 'Starting' : `Starting. If ${mac ? 'your Mac' : 'Windows'} asks about your network, allow it so nearby devices show up.`; });
