// VeriDeck 보드 화면. 에이전트와 저장소에서 온 글은 모두 글자(textContent)로만 그리고, HTML로 해석하지 않는다.
'use strict';

const POLL_MS = 1000;
const LOST_AFTER = 5;
const SPEC_TEMPLATE = `title = "할 일을 한 줄로"
goal = "무엇을 왜 바꾸는지 적습니다."
constraints = ["라이브러리를 추가하지 않는다"]

[[acceptance]]
id = "test"
condition = "테스트가 통과한다"
probe = { kind = "cmd", run = ["npm", "test"] }

[[acceptance]]
id = "look"
condition = "화면이 자연스럽다"
probe = { kind = "manual" }
`;

const state = { data: null, selected: null, detail: null, detailKey: '', detailSig: '', boardSig: '', tab: null, busy: false, denied: false, open: new Map(), pendingDraft: null };

function el(tag, props, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k === 'class') e.className = v;
    else if (k === 'text') e.textContent = v;
    else if (k === 'on') for (const [ev, fn] of Object.entries(v)) e.addEventListener(ev, fn);
    else e.setAttribute(k, v === true ? '' : String(v));
  }
  for (const c of kids.flat()) {
    if (c == null || c === false) continue;
    e.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return e;
}
const $ = (id) => document.getElementById(id);

// 다시 그려도 키보드 위치를 잃지 않게, 같은 표시(data-key)를 가진 요소로 초점을 돌려 놓는다.
function keepFocus(draw) {
  const key = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.key : null;
  draw();
  if (!key) return;
  const again = [...document.querySelectorAll('[data-key]')].find((e) => e.dataset.key === key);
  if (again && again !== document.activeElement) again.focus({ preventScroll: true });
}

async function api(method, path, body) {
  const opts = { method, credentials: 'same-origin', headers: {} };
  if (method !== 'GET') {
    opts.headers['X-VeriDeck'] = '1';
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body || {});
  }
  const r = await fetch(path, opts);
  let v = null;
  try { v = await r.json(); } catch (_) { v = null; }
  if (r.status === 403 && path === '/api/state') {
    state.denied = true;
    showBanner((v && v.error) || '보드에 접속할 수 없습니다.');
  }
  if (!r.ok) throw new Error((v && v.error) || `요청 실패 (${r.status})`);
  return v;
}

function showBanner(text) {
  const b = $('banner');
  b.textContent = text;
  b.hidden = !text;
}

let toastTimer = 0;
function toast(text, bad) {
  const t = $('toast');
  t.textContent = text;
  t.className = bad ? 'toast bad' : 'toast';
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.hidden = true; }, bad ? 7000 : 3500);
}

function ago(ms) {
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 60) return `${s}초 전`;
  if (s < 3600) return `${Math.floor(s / 60)}분 전`;
  if (s < 86400) return `${Math.floor(s / 3600)}시간 전`;
  return new Date(ms).toLocaleString('ko-KR');
}
function clock(ms) {
  return new Date(ms).toLocaleTimeString('ko-KR', { hour: '2-digit', minute: '2-digit', second: '2-digit' });
}
function repoName(p) {
  const parts = String(p).split('/').filter(Boolean);
  return parts[parts.length - 1] || p;
}

// ---- 보드 ----

function column(t) {
  if (t.status === 'running') return 'running';
  if (t.status === 'interrupted') return 'interrupted';
  if (t.status === 'awaiting_approval') return 'approval';
  return 'ended';
}

function checkBadges(t) {
  const c = t.checks;
  const out = [];
  if (!c.done) {
    out.push(el('span', { class: 'badge', text: `검사 ${c.total}개` }));
    return out;
  }
  if (c.pass) out.push(el('span', { class: 'badge pass', text: `통과 ${c.pass}` }));
  if (c.fail) out.push(el('span', { class: 'badge fail', text: `실패 ${c.fail}` }));
  if (c.manual) out.push(el('span', { class: 'badge manual', text: `직접 확인 ${c.manual}` }));
  return out;
}

function actionButtons(t, where) {
  const b = [];
  const stop = (e) => e.stopPropagation();
  const key = (a) => `${t.id}:${a}:${where}`;
  if (t.status === 'running') b.push(el('button', { type: 'button', 'data-key': key('stop'), text: '멈춤', on: { click: (e) => { stop(e); act(t, 'stop'); } } }));
  if (t.status === 'interrupted' && !t.gone) {
    b.push(el('button', { type: 'button', class: 'primary', 'data-key': key('resume'), text: '이어서 하기', on: { click: (e) => { stop(e); act(t, 'resume'); } } }));
  }
  if (t.status === 'awaiting_approval' && !t.gone) {
    b.push(el('button', { type: 'button', class: 'primary', 'data-key': key('approve'), text: '승인', on: { click: (e) => { stop(e); confirmApprove(t); } } }));
  }
  if (t.status === 'awaiting_approval' || t.status === 'interrupted') {
    b.push(el('button', { type: 'button', class: 'danger', 'data-key': key('reject'), text: '반려', on: { click: (e) => { stop(e); confirmReject(t); } } }));
  }
  if (ENDED.includes(t.status)) {
    b.push(el('button', { type: 'button', class: 'danger', 'data-key': key('purge'), text: '기록 지우기', on: { click: (e) => { stop(e); confirmPurge(t); } } }));
  }
  return b;
}

function card(t) {
  const round = t.rounds ? `${t.rounds}차 / 최대 ${t.max_rework + 1}차` : '시작 전';
  const c = el('div', {
    class: 'card' + (state.selected === t.id ? ' selected' : ''), tabindex: '0', role: 'button', 'data-key': `card:${t.id}`,
    'aria-label': `${t.title} 상세 보기`,
    on: { click: () => select(t.id), keydown: (e) => { if (e.target !== e.currentTarget) return; if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); select(t.id); } } },
  },
  el('div', { class: 'title', text: t.title }),
  el('div', { class: 'meta', text: `${repoName(t.repo)} · ${t.agent} · ${round}` }),
  );
  if (t.status === 'running' && t.now) c.append(el('div', { class: 'now', text: `지금: ${t.now}` }));
  const badges = el('div', { class: 'badges' });
  if (column(t) === 'ended' || t.gone) badges.append(el('span', { class: 'badge ' + (t.status === 'done' ? 'pass' : t.status === 'rejected' ? 'warn' : 'fail'), text: t.gone ? '폴더 지워짐' : t.state }));
  if (t.status !== 'running') badges.append(...checkBadges(t));
  if (t.changes) badges.append(el('span', { class: 'badge info', text: `파일 ${t.changes}개` }));
  if (t.status === 'running' || badges.childElementCount) c.append(badges);
  c.append(el('div', { class: 'meta', text: ago(t.updated) }));
  const b = actionButtons(t, 'card');
  if (b.length) c.append(el('div', { class: 'buttons' }, b));
  return c;
}

function renderBoard(force) {
  const d = state.data;
  // 바뀐 것이 없으면 다시 그리지 않는다. "몇 분 전" 표시는 30초마다 고친다.
  const sig = JSON.stringify([d.tasks, d.launches, state.selected, Math.floor(Date.now() / 30000)]);
  if (!force && sig === state.boardSig) return;
  state.boardSig = sig;
  keepFocus(() => drawBoard(d));
}

function drawBoard(d) {
  const cols = { running: [], interrupted: [], approval: [], ended: [] };
  for (const t of d.tasks) cols[column(t)].push(t);
  for (const l of d.launches) {
    if (l.error == null && l.kind !== 'draft') cols.running.unshift(el('div', { class: 'card' }, el('div', { class: 'title', text: l.title }), el('div', { class: 'meta', text: l.kind === 'resume' ? '이어서 하는 중…' : '시작하는 중…' })));
  }
  for (const [name, items] of Object.entries(cols)) {
    const col = document.querySelector(`.column[data-col="${name}"]`);
    const shown = name === 'ended' ? items.slice(0, 40) : items;
    col.querySelector('.count').textContent = String(items.length);
    const box = col.querySelector('.cards');
    box.replaceChildren(...(shown.length ? shown.map((t) => (t instanceof Node ? t : card(t))) : [el('div', { class: 'empty', text: '없음' })]));
  }
  const dismiss = (l) => el('button', { type: 'button', text: '닫기', 'data-key': `launch:${l.n}`, on: { click: () => api('POST', `/api/launch/${l.n}/dismiss`).then(poll).catch((e) => toast(e.message, true)) } });
  const fails = d.launches.filter((l) => l.error != null).map((l) => el('div', { class: 'launch', role: 'alert' },
    el('strong', { text: `${{ resume: '이어서 하기', draft: '명세 초안 만들기' }[l.kind] || '작업 시작'}에 실패했습니다: ${l.title}` }),
    el('pre', { text: l.error }),
    dismiss(l),
  ));
  // 만드는 중이거나 다 만든 초안. 창을 닫거나 새로 고쳐도 여기서 다시 열거나 멈출 수 있다.
  const drafts = d.launches.filter((l) => l.kind === 'draft' && l.error == null).map((l) => el('div', { class: 'launch draft' },
    el('strong', { text: `${l.ready ? '명세 초안이 준비됐습니다' : '명세 초안을 만드는 중…'}: ${l.title}` }),
    l.ready
      ? el('button', { type: 'button', class: 'primary', text: '열기', 'data-key': `draft:${l.n}`, on: { click: () => openDraft(l.n) } })
      : el('button', { type: 'button', text: '멈추기', 'data-key': `draft:${l.n}`, on: { click: () => api('POST', `/api/launch/${l.n}/cancel`).then(poll).catch((e) => toast(e.message, true)) } }),
    l.ready ? dismiss(l) : '',
  ));
  $('launches').replaceChildren(...drafts, ...fails);
}

// ---- 상세 ----

async function select(id) {
  state.selected = id;
  state.detailKey = '';
  state.detailSig = '';
  state.tab = null;
  renderBoard();
  await loadDetail(true);
}

async function loadDetail(force) {
  const id = state.selected;
  if (!id || !state.data) return;
  const t = state.data.tasks.find((x) => x.id === id);
  if (!t) { closeDetail(); return; }
  // 실행 중에는 진행 기록이 계속 늘어나므로 자주 다시 읽는다.
  const key = `${t.updated}|${t.status}|${t.now}`;
  if (!force && key === state.detailKey && (t.status !== 'running' || Date.now() - state.lastDetail < 2000)) return;
  try {
    const d = await api('GET', `/api/task/${encodeURIComponent(id)}`);
    if (state.selected !== id) return;
    state.detailKey = key;
    state.lastDetail = Date.now();
    const sig = JSON.stringify(d);
    if (!force && sig === state.detailSig) return;
    state.detail = d;
    state.detailSig = sig;
    renderDetail();
  } catch (e) {
    toast(e.message, true);
  }
}

function closeDetail() {
  state.selected = null;
  state.detail = null;
  $('detail').hidden = true;
  renderBoard(true);
}

const VERDICT = { pass: ['통과', 'pass'], fail: ['실패', 'fail'], manual: ['직접 확인 필요', 'manual'] };

function checksTab(r) {
  if (!r.checks.length) {
    return [el('p', { class: 'note', text: '아직 검사 결과가 없습니다. 완료 조건은 다음과 같습니다.' }),
      ...r.spec.acceptance.map((a) => el('div', { class: 'check' }, el('div', { class: 'cond', text: `[${a.id}] ${a.condition}` })))];
  }
  const out = [];
  if (r.result_round < r.rounds) out.push(el('p', { class: 'note', text: `${r.rounds}차 구현은 끝나지 않았습니다. 아래는 ${r.result_round}차의 결과입니다.` }));
  for (const c of r.checks) {
    const [label, cls] = VERDICT[c.verdict] || [c.verdict, ''];
    const box = el('div', { class: 'check' },
      el('div', { class: 'head' }, el('span', { class: 'cond', text: `[${c.id}] ${c.condition}` }), el('span', { class: `badge ${cls}`, text: label })));
    if (c.passed_before && c.verdict === 'pass') box.append(el('div', { class: 'warning', text: '구현 전에도 통과했습니다. 검사가 변경을 제대로 확인하는지 살펴보세요.' }));
    if (c.evidence) {
      const k = `${r.id}:${c.id}`;
      const open = state.open.has(k) ? state.open.get(k) : c.verdict === 'fail';
      box.append(el('details', { open, on: { toggle: (e) => state.open.set(k, e.target.open) } },
        el('summary', { text: '근거', 'data-key': `evidence:${k}` }), el('pre', { text: c.evidence })));
    }
    out.push(box);
  }
  return out;
}

function diffTab(d) {
  const r = d.record;
  const out = [];
  if (r.changes.length) {
    const kind = { added: '추가', modified: '수정', deleted: '삭제' };
    out.push(el('ul', { class: 'files' }, r.changes.map((c) => el('li', { text: `${kind[c.kind] || c.kind} ${c.path}` }))));
  }
  if (!d.diff) {
    out.push(el('p', { class: 'note', text: '아직 바뀐 파일이 없습니다.' }));
    return out;
  }
  const lines = d.diff.split('\n');
  const max = 20000;
  const pre = el('pre', { class: 'diff' });
  for (const line of lines.slice(0, max)) {
    let cls = '';
    if (line.startsWith('diff --git') || line.startsWith('+++ ') || line.startsWith('--- ')) cls = 'file';
    else if (line.startsWith('@@')) cls = 'hunk';
    else if (line.startsWith('+')) cls = 'add';
    else if (line.startsWith('-')) cls = 'del';
    pre.append(el('span', { class: cls, text: line }));
  }
  out.push(pre);
  if (lines.length > max) out.push(el('p', { class: 'note', text: `${lines.length - max}줄은 생략했습니다. 전체는 verideck show로 보세요.` }));
  return out;
}

function logTab(d) {
  const out = [];
  if (d.now) out.push(el('p', { class: 'note', text: `지금: ${d.now}` }));
  if (d.attempts.length) {
    out.push(el('div', { class: 'section-title', text: '에이전트 호출' }));
    for (const a of d.attempts) {
      const end = a.ended ? `${clock(a.ended)} 끝` : a.error ? '' : '진행 중이거나 멈춤';
      out.push(el('div', { class: 'event' }, el('span', { class: 'when', text: clock(a.started) }),
        el('span', { class: 'text', text: `${a.round}차 구현 · ${end}${a.error ? ` · 오류: ${a.error}` : ''}` })));
    }
  }
  out.push(el('div', { class: 'section-title', text: '에이전트 기록 (최근 300개)' }));
  if (!d.events.length) out.push(el('p', { class: 'note', text: '남은 기록이 없습니다.' }));
  for (const e of d.events) {
    out.push(el('div', { class: 'event' }, el('span', { class: 'when', text: clock(e.at) }), el('span', { class: 'text', text: `${e.round}차 · ${e.text || e.kind}` })));
  }
  return out;
}

function outcomeView(o) {
  const at = `${o.branch} 브랜치(${o.commit.slice(0, 10)})`;
  const how = o.through_review ? '검토용 브랜치에서 고친 뒤' : '합칠 때 고쳐서';
  const pct = o.submitted ? ` (${Math.floor((o.edited * 100) / o.submitted)}%)` : '';
  const out = [el('div', { class: 'section-title', text: '반영' }),
    el('p', { class: 'note', text: o.edited ? `${at}에 ${how} 들어갔습니다. 제출한 변경 ${o.submitted}줄, 사용자가 고친 줄 ${o.edited}줄${pct}${o.conflicted ? '. 합칠 때 충돌이 있어 충돌을 푼 줄도 포함' : ''}` : `${at}에 고치지 않고 들어갔습니다.` })];
  if (o.files.length) out.push(el('ul', { class: 'files' }, o.files.map((e) => el('li', { text: `+${e.added ?? '-'} -${e.removed ?? '-'} ${e.path}` }))));
  if (o.patch) out.push(el('pre', { class: 'diff', text: o.patch }));
  return out;
}

function notesTab(r) {
  const out = [];
  if (r.rejected) out.push(el('div', { class: 'section-title', text: '반려 이유' }), el('p', { class: 'note', text: r.rejected }));
  if (r.commit) out.push(el('div', { class: 'section-title', text: '커밋' }), el('p', { class: 'note', text: `verideck/${r.id} 브랜치 · ${r.commit.slice(0, 10)}` }));
  if (r.outcome) out.push(...outcomeView(r.outcome));
  else if (r.commit) out.push(el('p', { class: 'note', text: '아직 다른 브랜치에 반영되지 않았습니다. 반영되면 사용자가 고친 내용을 기록합니다.' }));
  if (r.notes.length) out.push(el('div', { class: 'section-title', text: '알림' }), ...r.notes.map((n) => el('p', { class: 'note', text: n })));
  if (r.excluded.length) {
    out.push(el('div', { class: 'section-title', text: '에이전트에게 주지 않은 파일' }), el('ul', { class: 'files' }, r.excluded.map((e) => el('li', { text: `${e.path} (${e.reason})` }))));
  }
  out.push(el('div', { class: 'section-title', text: '명세' }), el('p', { class: 'note', text: r.spec.goal }));
  if (r.spec.constraints.length) out.push(el('ul', { class: 'files' }, r.spec.constraints.map((c) => el('li', { text: c }))));
  if (!out.length) out.push(el('p', { class: 'note', text: '알림이 없습니다.' }));
  return out;
}

function renderDetail() {
  const d = state.detail;
  const r = d.record;
  const t = state.data.tasks.find((x) => x.id === r.id) || { ...r, status: r.status, gone: d.gone };
  const box = $('detail');
  box.hidden = false;
  const top = box.scrollTop;
  if (!state.tab) state.tab = r.status === 'running' ? 'log' : r.checks.length ? 'checks' : 'log';
  const tabs = [['checks', '검사'], ['diff', '변경분'], ['log', '진행 기록'], ['notes', '알림·명세']];
  const content = { checks: () => checksTab(r), diff: () => diffTab(d), log: () => logTab(d), notes: () => notesTab(r) }[state.tab]();
  const model = r.model ? ` (${r.model})` : '';
  keepFocus(() => box.replaceChildren(
    el('div', { class: 'head' }, el('h2', { text: r.title }), el('button', { type: 'button', text: '닫기', 'aria-label': '상세 닫기', 'data-key': 'detail:close', on: { click: closeDetail } })),
    el('div', { class: 'meta', text: `${d.gone ? '폴더 지워짐' : d.state} · ${r.repo} · ${d.agent}${model} · ${r.rounds}차 / 최대 ${r.max_rework + 1}차 · 작업 ${r.id}` }),
    el('div', { class: 'buttons' }, actionButtons({ ...t, status: r.status, gone: d.gone, title: r.title, id: r.id }, 'detail')),
    el('div', { class: 'tabs', role: 'tablist' }, tabs.map(([k, label]) => el('button', {
      type: 'button', role: 'tab', 'aria-selected': state.tab === k ? 'true' : 'false', text: label, 'data-key': `tab:${k}`,
      on: { click: () => { state.tab = k; renderDetail(); } },
    }))),
    el('div', { role: 'tabpanel' }, content),
  ));
  box.scrollTop = top;
}

// ---- 조작 ----

async function act(t, action, body) {
  if (state.busy) return;
  state.busy = true;
  try {
    const r = await api('POST', `/api/task/${encodeURIComponent(t.id)}/${action}`, body);
    toast(r.message || '처리했습니다');
    await poll();
    if (state.selected === t.id) await loadDetail(true);
    return true;
  } catch (e) {
    toast(e.message, true);
    return false;
  } finally {
    state.busy = false;
  }
}

function confirmDialog({ title, text, ok, reason, run }) {
  const dlg = $('confirm-dialog');
  $('confirm-title').textContent = title;
  $('confirm-text').textContent = text;
  $('confirm-ok').textContent = ok;
  $('confirm-reason-label').hidden = !reason;
  $('confirm-reason').value = '';
  $('confirm-error').textContent = '';
  $('confirm-ok').onclick = async () => {
    const why = $('confirm-reason').value.trim();
    if (reason && !why) { $('confirm-error').textContent = '반려 이유를 적어 주세요.'; return; }
    $('confirm-ok').disabled = true;
    const done = await run(why);
    $('confirm-ok').disabled = false;
    if (done) dlg.close();
  };
  dlg.showModal();
  (reason ? $('confirm-reason') : $('confirm-ok')).focus();
}

function confirmApprove(t) {
  confirmDialog({
    title: '승인하고 커밋할까요?',
    text: `"${t.title}"의 변경을 verideck/${t.id} 브랜치에 커밋합니다. 열어 둔 폴더와 스테이징 상태는 바꾸지 않습니다. GitHub에는 올리지 않습니다.`,
    ok: '승인',
    run: () => act(t, 'approve'),
  });
}

const ENDED = ['done', 'rejected', 'failed', 'blocked'];

function confirmPurge(t) {
  confirmDialog({
    title: '기록을 지울까요?',
    text: `"${t.title}"의 요청, 검사 결과, 에이전트 기록과 작업 폴더를 지웁니다. 되돌릴 수 없습니다.` + (t.commit ? ` 저장소의 verideck/${t.id} 브랜치는 그대로 남습니다.` : ''),
    ok: '지우기',
    run: () => act(t, 'purge'),
  });
}

function confirmReject(t) {
  confirmDialog({
    title: '반려할까요?',
    text: `"${t.title}"을(를) 커밋하지 않고 닫습니다. 이유는 기록에 남습니다.`,
    ok: '반려',
    reason: true,
    run: (why) => act(t, 'reject', { reason: why }),
  });
}

function openNew() {
  const d = state.data;
  if (!d) return;
  const repo = $('f-repo');
  const chosen = repo.value;
  repo.replaceChildren(...d.repos.map((r) => el('option', { value: r.path, text: `${repoName(r.path)} (${CLASS_NAME[r.class] || r.class}) — ${r.path}` })));
  if (d.repos.some((r) => r.path === chosen)) repo.value = chosen;
  if (state.pendingDraft == null) $('draft-status').textContent = '';
  $('f-repo-help').replaceChildren(...(d.repos.length ? [] : ['등록한 저장소가 없습니다. ',
    el('button', { type: 'button', text: '저장소 등록', on: { click: () => { $('new-dialog').close(); openRepos(); } } })]));
  const claude = $('f-claude');
  claude.disabled = !d.claude;
  $('f-claude-help').textContent = d.claude ? '' : '(꺼져 있음: 터미널에서 verideck enable claude로 켭니다)';
  if (!$('f-spec').value) $('f-spec').value = SPEC_TEMPLATE;
  schedulePreview();
  if (!document.querySelector('input[name="agent"]:checked')) (d.claude ? claude : $('f-fake')).checked = true;
  $('new-error').textContent = '';
  $('new-dialog').showModal();
}

// ---- 명세 초안과 미리 보기 ----

let previewTimer = 0;
function schedulePreview() {
  clearTimeout(previewTimer);
  previewTimer = setTimeout(updatePreview, 400);
}

async function updatePreview() {
  const text = $('f-spec').value;
  try {
    renderPreview(await api('POST', '/api/spec/check', { spec: text }));
  } catch (e) {
    renderPreview({ ok: false, error: e.message });
  }
}

function renderPreview(p) {
  const box = $('preview');
  if (!p.conditions) {
    box.replaceChildren(el('h3', { text: '확인할 내용' }), el('p', { class: 'error', text: p.error || '명세를 읽을 수 없습니다.' }));
    return;
  }
  const parts = [el('h3', { text: `확인할 내용 · ${p.title}` })];
  parts.push(el('ul', {}, p.conditions.map((c) => el('li', {}, `[${c.id}] ${c.condition}`, el('span', { class: 'how', text: c.how })))));
  if (p.out_of_scope.length) parts.push(el('h3', { text: '하지 않을 것' }), el('ul', {}, p.out_of_scope.map((x) => el('li', { text: x }))));
  if (p.assumptions.length) parts.push(el('h3', { text: '팀리드가 짐작한 것 (맞는지 확인하세요)' }), el('ul', {}, p.assumptions.map((x) => el('li', { text: x }))));
  if (p.questions.length) {
    parts.push(el('h3', { text: '답해야 시작할 수 있는 질문' }),
      el('div', { class: 'ask' }, el('ul', {}, p.questions.map((x) => el('li', { text: x }))),
        '답을 명세의 goal이나 constraints에 적고 questions 줄을 지우세요.'));
  }
  box.replaceChildren(...parts);
}

// 다 만든 초안을 명세 칸에 넣는다. 지금 적힌 명세를 덮어쓸 때는 묻는다. 채웠으면 true.
async function openDraft(n) {
  if (state.pendingDraft === n) state.pendingDraft = null;
  const later = '초안이 준비됐습니다. 보드 위쪽에서 열 수 있습니다.';
  try {
    const d = await api('GET', `/api/draft/${n}`);
    if (d.state !== 'done') { toast(d.error || '아직 만드는 중입니다.', d.state === 'error'); return false; }
    if (!$('new-dialog').open) openNew();
    if (d.repo && ![...$('f-repo').options].some((o) => o.value === d.repo)) {
      $('new-error').textContent = `초안을 만든 저장소(${d.repo})가 등록 목록에 없어 채우지 않았습니다.`;
      return false;
    }
    const spec = $('f-spec').value;
    if (spec.trim() && spec !== SPEC_TEMPLATE && spec !== d.spec && !window.confirm('지금 명세를 초안으로 바꿀까요? 고친 내용은 사라집니다.')) {
      $('draft-status').textContent = later;
      return false;
    }
    if (d.repo) $('f-repo').value = d.repo;
    $('f-spec').value = d.spec;
    renderPreview(d.preview);
    $('draft-status').textContent = d.preview.questions && d.preview.questions.length ? '초안을 채웠습니다. 질문에 답한 뒤 시작하세요.' : '초안을 채웠습니다. 확인하고 고친 뒤 시작하세요.';
    await api('POST', `/api/launch/${n}/dismiss`).catch(() => {});
    poll();
    return true;
  } catch (e) {
    toast(e.message, true);
    return false;
  }
}

async function makeDraft() {
  const request = $('f-request').value.trim();
  const status = $('draft-status');
  const agent = chosenAgent();
  if (!request) { status.textContent = '하고 싶은 일을 먼저 적으세요.'; return; }
  if (!agent) return;
  $('draft-btn').disabled = true;
  status.textContent = '팀리드가 저장소를 읽고 초안을 만드는 중… 창을 닫아도 보드 위쪽에서 다시 열 수 있습니다.';
  try {
    const repo = $('f-repo').value;
    const r = await api('POST', '/api/draft', { repo, request, agent, model: $('f-model').value.trim() || null });
    const n = r.draft;
    state.pendingDraft = n;
    // 기다리는 동안 명세나 저장소를 바꿨으면 덮어쓰지 않고 보드에서 열게 둔다.
    const before = $('f-spec').value;
    let misses = 0;
    const check = async () => {
      // 보드에서 먼저 열었거나 닫았으면 더 기다리지 않는다.
      if (state.pendingDraft !== n) { $('draft-btn').disabled = false; return; }
      try {
        const d = await api('GET', `/api/draft/${n}`);
        if (state.pendingDraft !== n) { $('draft-btn').disabled = false; return; }
        misses = 0;
        if (d.state === 'running') { setTimeout(check, 1000); return; }
        $('draft-btn').disabled = false;
        if (d.state === 'error') { state.pendingDraft = null; status.textContent = ''; $('new-error').textContent = d.error; return; }
        const same = $('new-dialog').open && $('f-spec').value === before && $('f-repo').value === repo;
        if (same) openDraft(n);
        else {
          state.pendingDraft = null;
          status.textContent = $('new-dialog').open ? '초안이 준비됐습니다. 그동안 명세나 저장소가 바뀌어 덮어쓰지 않았습니다. 보드 위쪽에서 여세요.' : '';
        }
      } catch (e) {
        // 잠깐 연결이 끊긴 것이면 다시 시도한다. 초안은 보드에 남아 있다.
        if (++misses < 5) { setTimeout(check, 2000); return; }
        state.pendingDraft = null;
        $('draft-btn').disabled = false;
        status.textContent = '초안 상태를 읽지 못했습니다. 보드 위쪽에서 확인하세요.';
      }
    };
    check();
  } catch (e) {
    $('draft-btn').disabled = false;
    status.textContent = '';
    $('new-error').textContent = e.message;
  }
}

// 고른 담당. 고르지 않았거나 경로가 없으면 오류를 보이고 값이 없다.
function chosenAgent() {
  const kind = document.querySelector('input[name="agent"]:checked');
  const fakePath = $('f-fake-path').value.trim();
  if (!kind) { $('new-error').textContent = '구현 담당을 고르세요.'; return null; }
  if (kind.value === 'fake' && !fakePath.startsWith('/')) { $('new-error').textContent = '가짜 에이전트 파일의 절대 경로를 적으세요.'; return null; }
  $('new-error').textContent = '';
  return kind.value === 'claude' ? 'claude' : `fake:${fakePath}`;
}

async function submitNew(e) {
  e.preventDefault();
  const agent = chosenAgent();
  if (!agent) return;
  const body = {
    repo: $('f-repo').value,
    spec: $('f-spec').value,
    agent,
    model: $('f-model').value.trim() || null,
    max_rework: Number($('f-rework').value),
  };
  $('new-submit').disabled = true;
  try {
    const r = await api('POST', '/api/run', body);
    $('new-dialog').close();
    toast(r.message || '시작했습니다');
    await poll();
  } catch (err) {
    $('new-error').textContent = err.message;
  } finally {
    $('new-submit').disabled = false;
  }
}

// ---- 저장소 등록 ----

const CLASS_NAME = { private: '비공개', open: '공개', secret: '기밀' };
const repoForm = { checked: '', found: null };

function openRepos(path) {
  drawRepoList();
  resetRepoForm();
  $('repo-dialog').showModal();
  if (path) editRepo(path);
}

function drawRepoList() {
  const repos = (state.data && state.data.repos) || [];
  $('repo-list').replaceChildren(...(repos.length ? repos.map((r) => el('div', { class: 'repo' },
    el('div', { class: 'what' }, el('strong', { text: repoName(r.path) }),
      el('span', { class: 'meta', text: r.path }),
      el('span', { class: 'meta', text: [`등급: ${CLASS_NAME[r.class] || r.class}`, r.class === 'private' ? `Claude: ${r.claude ? '보냄' : '보내지 않음'}` : '', `설치: ${r.install.length ? r.install.join(', ') : '안 함'}`, r.tools.length ? `도구 ${r.tools.length}개` : ''].filter(Boolean).join(' · ') })),
    el('button', { type: 'button', text: '바꾸기', 'data-key': `repo-edit:${r.path}`, on: { click: () => editRepo(r.path) } }),
    el('button', { type: 'button', text: '등록 지우기', 'data-key': `repo-forget:${r.path}`, on: { click: () => forgetRepo(r.path) } }),
  )) : [el('p', { class: 'help', text: '등록한 저장소가 없습니다. 아래에서 등록하세요.' })]));
}

function resetRepoForm() {
  $('repo-form-title').textContent = '저장소 등록';
  $('repo-save').textContent = '등록';
  $('r-path').value = '';
  $('r-path').readOnly = false;
  for (const r of document.querySelectorAll('input[name="r-class"], input[name="r-claude"]')) r.checked = false;
  $('r-keys').checked = false;
  $('r-trust').checked = false;
  $('r-settings').hidden = true;
  $('r-install').value = '';
  $('r-tools').value = '';
  $('r-found').replaceChildren();
  $('repo-error').textContent = '';
  repoForm.checked = '';
  repoForm.found = null;
  syncRepoForm();
}

function editRepo(path) {
  const r = ((state.data && state.data.repos) || []).find((x) => x.path === path);
  if (!r) return;
  resetRepoForm();
  $('repo-form-title').textContent = `설정 바꾸기 · ${repoName(r.path)}`;
  $('repo-save').textContent = '저장';
  $('r-path').value = r.path;
  $('r-path').readOnly = true;
  fillRepoForm(r);
  syncRepoForm();
  checkRepo();
}

// 등급에 따라 Claude 질문과 키 동의를 보이거나 숨긴다.
function syncRepoForm() {
  const cls = document.querySelector('input[name="r-class"]:checked');
  $('r-claude-set').hidden = !cls || cls.value !== 'private';
  const f = repoForm.found;
  $('r-keys-label').hidden = !(f && f.keys && cls && cls.value !== 'secret');
}

function fillRepoForm(r) {
  for (const x of document.querySelectorAll('input[name="r-class"], input[name="r-claude"]')) x.checked = false;
  const cls = document.querySelector(`input[name="r-class"][value="${r.class}"]`);
  if (cls) cls.checked = true;
  if (r.class === 'private') document.querySelector(`input[name="r-claude"][value="${r.claude ? 'yes' : 'no'}"]`).checked = true;
  $('r-install').value = r.install.join(', ');
  $('r-tools').value = r.tools.join('\n');
}
async function checkRepo() {
  const path = $('r-path').value.trim();
  $('repo-error').textContent = '';
  if (!path) { $('repo-error').textContent = '폴더를 적으세요.'; return null; }
  $('r-check').disabled = true;
  try {
    const f = await api('POST', '/api/repo/check', { path });
    // 키 파일 동의는 살펴본 그 결과에만 한다. 다시 살펴보면 다시 고른다.
    $('r-keys').checked = false;
    // 신뢰는 이 PC에 저장된 지문과 지금 내용이 같을 때만 이어진다(서버가 판단).
    $('r-trust').checked = !!f.trusted;
    drawSettings(f);
    // 이미 등록한 저장소면 지금 설정을 채운다. 저장해도 설치나 도구가 지워지지 않는다.
    if (f.existing && !$('r-path').readOnly) fillRepoForm(f.existing);
    repoForm.checked = path;
    repoForm.found = f;
    drawFound(f);
    syncRepoForm();
    return f;
  } catch (e) {
    repoForm.checked = '';
    repoForm.found = null;
    $('r-found').replaceChildren();
    $('repo-error').textContent = e.message;
    return null;
  } finally {
    $('r-check').disabled = false;
  }
}

function drawSettings(f) {
  const s = f.settings;
  $('r-settings').hidden = !s;
  if (!s) return;
  const notes = [];
  if (s.error) notes.push(el('li', { class: 'warn', text: `읽을 수 없어 고치기 전까지 작업하지 않습니다: ${s.error}` }));
  if (s.blocked) notes.push(el('li', { class: 'warn', text: s.blocked }));
  if (s.class) notes.push(el('li', { text: `파일이 정한 등급: ${CLASS_NAME[s.class] || s.class} (이 PC의 등급보다 엄격하면 이 등급을 따릅니다)` }));
  for (const i of s.ignored || []) notes.push(el('li', { text: `무시: ${i}` }));
  if ((s.install || []).length) notes.push(el('li', { text: `설치 제안: ${s.install.join(', ')} (설치는 아래에서 고른 것만 합니다)` }));
  for (const st of s.steps || []) notes.push(el('li', { text: st.run != null ? `검사 단계 ${st.step}: ${st.run}` : `검사 단계 ${st.step}: 쓸 수 없음 (${st.error})` }));
  $('r-settings-notes').replaceChildren(...notes);
  $('r-settings-check').textContent = s.check || '';
  $('r-settings-check').hidden = !s.check;
  $('r-trust-label').hidden = !s.hash || !!s.blocked;
  if (s.blocked) $('r-trust').checked = false;
}
function drawFound(f) {
  const parts = [el('p', {}, '저장소: ', el('strong', { text: f.root }))];
  if (f.existing && !$('r-path').readOnly) parts.push(el('p', { class: 'help', text: '이미 등록한 저장소입니다. 저장하면 설정을 바꿉니다.' }));
  if (f.empty) {
    parts.push(el('p', { class: 'help', text: '아직 커밋이 없어 기밀 파일을 살펴보지 못했습니다. 작업할 때 커밋된 내용으로 다시 확인합니다.' }));
  } else if (f.count) {
    parts.push(el('p', { text: `작업 사본에서 빼는 파일 ${f.count}개 · 에이전트와 검사에 보이지 않습니다` }));
    parts.push(el('ul', {}, f.excluded.map((x) => el('li', { text: `${x.path} (${x.reason})` }))));
    if (f.count > f.excluded.length) parts.push(el('p', { class: 'help', text: `… 외 ${f.count - f.excluded.length}개` }));
  } else {
    parts.push(el('p', { class: 'help', text: '빼야 할 기밀 파일은 보이지 않습니다.' }));
  }
  if (f.keys) parts.push(el('p', { class: 'warn', text: '파일 안에서 키처럼 보이는 값이 있는 파일이 있습니다. 그 파일은 빼고 작업합니다. 저장소 전체를 지키려면 등급을 기밀로 고르세요.' }));
  if (f.suggest && !$('r-install').value.trim()) parts.push(el('p', { class: 'help', text: `패키지 목록이 있습니다. 검사에 패키지가 필요하면 설치할 것에 ${f.suggest}을(를) 적으세요.` }));
  $('r-found').replaceChildren(...parts);
}

async function saveRepo(e) {
  e.preventDefault();
  $('repo-error').textContent = '';
  // 살펴본 뒤에 경로를 바꿨으면 다시 살펴보고, 사용자가 결과를 읽게 멈춘다.
  if (repoForm.checked !== $('r-path').value.trim()) {
    const f = await checkRepo();
    if (!f || f.keys || f.count || f.existing || f.settings) return;
  }
  const cls = document.querySelector('input[name="r-class"]:checked');
  if (!cls) { $('repo-error').textContent = '등급을 고르세요.'; return; }
  const claude = document.querySelector('input[name="r-claude"]:checked');
  if (cls.value === 'private' && !claude) { $('repo-error').textContent = '이 저장소의 코드를 Claude에 보낼지 고르세요.'; return; }
  const body = {
    path: $('r-path').value.trim(),
    class: cls.value,
    claude: cls.value === 'private' ? claude.value === 'yes' : null,
    install: $('r-install').value.split(',').map((x) => x.trim()).filter(Boolean),
    tools: $('r-tools').value.split('\n').map((x) => x.trim()).filter(Boolean),
    keys_ok: $('r-keys').checked,
    trust: repoForm.found && repoForm.found.settings && repoForm.found.settings.hash && !repoForm.found.settings.blocked && $('r-trust').checked ? repoForm.found.settings.hash : null,
  };
  $('repo-save').disabled = true;
  try {
    const r = await api('POST', '/api/repo/save', body);
    toast(`저장했습니다: ${repoName(r.path)}`);
    await poll();
    drawRepoList();
    resetRepoForm();
  } catch (err) {
    $('repo-error').textContent = err.message;
  } finally {
    $('repo-save').disabled = false;
  }
}

async function forgetRepo(path) {
  if (!window.confirm(`${repoName(path)}의 등록을 지울까요? 저장소 폴더와 작업 기록은 그대로 둡니다.`)) return;
  try {
    await api('POST', '/api/repo/forget', { path });
    toast('등록을 지웠습니다.');
    await poll();
    drawRepoList();
    if ($('r-path').value.trim() === path) resetRepoForm();
  } catch (e) {
    toast(e.message, true);
  }
}

// ---- 실시간 상태 ----

async function poll() {
  if (state.denied) return;
  try {
    state.data = await api('GET', '/api/state');
    const c = $('conn');
    c.textContent = '연결됨';
    c.className = 'conn ok';
    if (state.failures >= LOST_AFTER) showBanner('');
    state.failures = 0;
    renderBoard();
    await loadDetail(false);
  } catch (e) {
    const c = $('conn');
    c.textContent = state.denied ? '접속 만료' : '연결 끊김 · 다시 연결하는 중';
    c.className = 'conn bad';
    state.failures = (state.failures || 0) + 1;
    // 보드를 다시 열면 주소(포트)가 바뀌므로 이 화면으로는 다시 연결되지 않는다.
    if (!state.denied && state.failures === LOST_AFTER) {
      showBanner('보드에 연결되지 않습니다. 보드가 닫혔다면 터미널에서 verideck board를 실행해 새로 열린 화면을 쓰세요. 작업은 보드와 상관없이 계속됩니다.');
    }
  }
}

async function loop() {
  await poll();
  if (!state.denied) setTimeout(loop, POLL_MS);
}

document.addEventListener('DOMContentLoaded', () => {
  $('new-task').addEventListener('click', openNew);
  $('repos-btn').addEventListener('click', () => openRepos());
  $('repo-form').addEventListener('submit', saveRepo);
  $('repo-close').addEventListener('click', () => $('repo-dialog').close());
  $('repo-reset').addEventListener('click', resetRepoForm);
  $('r-check').addEventListener('click', checkRepo);
  for (const r of document.querySelectorAll('input[name="r-class"]')) r.addEventListener('change', syncRepoForm);
  $('new-form').addEventListener('submit', submitNew);
  $('new-cancel').addEventListener('click', () => $('new-dialog').close());
  $('draft-btn').addEventListener('click', makeDraft);
  $('f-spec').addEventListener('input', schedulePreview);
  $('confirm-cancel').addEventListener('click', () => $('confirm-dialog').close());
  document.addEventListener('keydown', (e) => { if (e.key === 'Escape' && state.selected && !document.querySelector('dialog[open]')) closeDetail(); });
  loop();
});
