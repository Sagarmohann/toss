// A pretend backend, so the window can be opened in a browser while designing it.
const person = (id, name, more) => ({ id, name, platform: '', nearby: false, online: true, contact: true, trusted: false, relayed: false, refused: false, tag: null, ...more });
const view = {
  name: 'My Mac', code: '3F9A 22B1 7C04', hidden: false, offers: [], jobs: [], joined: [], asks: [], agents: null, rules: [], blocked: [],
  people: [person('p', 'Emily', { nearby: true, trusted: true }), person('s', 'Studio Mac', { nearby: true, contact: false }), person('a', 'Jake'), person('r', 'Ryan', { online: false })],
};
let next = 1;
const push = () => dispatchEvent(new CustomEvent('view', { detail: structuredClone(view) }));
const start = (peer, sending, title, bytes) => view.jobs.push({ id: next++, peer, who: view.people.find(p => p.id === peer).name, skipped: 0, sending, title, stage: view.people.find(p => p.id === peer).online ? 'moving' : 'waiting', size: bytes, moved: 0, rate: 0, error: null, saved: [] });
setInterval(() => {
  let live = false;
  for (const j of view.jobs) if (j.stage === 'moving') { live = true; j.rate = 28e6; j.moved = Math.min(j.size, j.moved + 9e7); if (j.moved >= j.size) j.stage = 'done'; }
  if (live) push();
}, 400);
const does = {
  view: () => view,
  choose: a => start(a.to, true, 'Project', 5e9),
  send: a => start(a.to, true, 'Project', 5e9),
  cancel: a => { view.jobs = view.jobs.filter(j => j.id !== a.job); },
  confirm: a => { const j = view.joined.shift(); if (a.right) view.people.push(person(j.id, j.name)); },
  keep: a => { view.people.find(p => p.id === a.person).contact = true; },
  answer: a => { const o = view.offers.shift(); if (a.yes) start(o.peer, false, o.title, o.size); },
  add: a => { if (!a.link.startsWith('toss:')) throw "That isn't a Toss invite link. Copy the whole link and paste it again."; view.people.push(person('n' + next++, 'Ashley')); return 'Ashley'; },
  remove: a => { view.people = view.people.filter(p => p.id !== a.person); },
  block: a => { const p = view.people.find(p => p.id === a.person); view.blocked.push({ code: p.id, name: p.name }); view.people = view.people.filter(q => q !== p); }, unblock: a => { view.blocked = view.blocked.filter(b => b.code !== a.code); },
  trust: a => { view.people.find(p => p.id === a.person).trusted = a.trusted; },
  answer_agent: a => { const q = view.asks.shift(); if (q.kind === 'use') view.agents = a.yes; else if (a.yes && q.kind === 'send') start('a', true, q.title, q.size); },
  let_agents: a => { view.agents = a.allowed; }, forget_rule: a => { view.rules.splice(a.index, 1); },
  rename: a => { view.name = a.name; }, hide: a => { view.hidden = a.hidden; },
};
export async function call(name, args) { const r = does[name]?.(args); if (name !== 'view') setTimeout(push); return structuredClone(r); }
window.demo = { view, push, agent: (kind = 'send') => { view.asks.push({ id: next++, kind, agent: 'Claude Code', who: 'Jake', code: '8C21 04FE 9A3B', title: 'Report', files: 12, size: 4e7, place: 'Work/Reports', worries: [], always: kind === 'send' ? 'Work/Reports' : null }); push(); }, ask: (peer = 'a') => { const p = view.people.find(p => p.id === peer); view.offers.push({ id: next++, peer, name: p.name, contact: p.contact, title: 'Interview footage', files: 42, size: 2.4e9 }); push(); } };
