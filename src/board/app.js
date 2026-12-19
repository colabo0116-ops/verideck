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

const state = {
  data: null, selected: null, detail: null, detailKey: '', detailSig: '', boardSig: '', tab: null,
  busy: false, denied: false, open: new Map(), pendingDraft: null,
  etag: '', fetchLimit: 100, endedShown: 40, diffLimit: 1000, diffViewMode: 'unified', diffRaw: false, filterRepo: '', filterQ: '',
  detailDeferred: false, lastFocus: null,
  news: '', taskStatus: null, started: null, hudSig: '', hardware: null,
};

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

// 접속할 때 받은 열쇠. 쿠키는 이 PC의 다른 웹 페이지에도 가므로, 이 주소의 화면만 읽을 수 있는 곳에 따로 둔다.
// 다른 탭에서 다시 접속하면 쿠키와 열쇠가 함께 바뀌므로 쓸 때마다 읽는다.
const TOKEN_KEY = 'vd-token';
let loginToken = '';
function token() {
  try { return localStorage.getItem(TOKEN_KEY) || loginToken; } catch (_) { return loginToken; }
}
function keepToken() {
  const given = document.querySelector('meta[name="vd-token"]');
  if (!given) return;
  loginToken = given.content;
  given.remove();
  try { localStorage.setItem(TOKEN_KEY, loginToken); } catch (_) {}
  // 접속 주소는 한 번만 쓸 수 있으므로, 새로 고쳐도 열리는 주소로 바꾼다.
  history.replaceState(null, '', '/');
}
function forgetToken() {
  loginToken = '';
  try { localStorage.removeItem(TOKEN_KEY); } catch (_) {}
}
// 다른 탭에서 다시 접속하면 이 탭도 그대로 이어 쓴다. 적던 글을 잃지 않게 새로 고치라고 하지 않는다.
function resumeLogin(e) {
  if (e.key !== TOKEN_KEY || !e.newValue || !state.denied) return;
  state.denied = false;
  state.failures = 0;
  state.etag = '';
  showBanner('');
  loop();
  if (team.sessionId) openTeamStream(team.sessionId);
}
// 실시간 연결은 머리글을 붙일 수 없어 주소로 열쇠를 보낸다.
function streamUrl(path) {
  return `${path}&token=${encodeURIComponent(token())}`;
}

async function api(method, path, body, extraHeaders) {
  const key = token();
  const opts = { method, credentials: 'same-origin', headers: { ...(extraHeaders || {}), 'X-VeriDeck-Token': key } };
  if (method !== 'GET') {
    opts.headers['X-VeriDeck'] = '1';
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body || {});
  }
  let r;
  try {
    r = await fetch(path, opts);
  } catch (_) {
    throw new Error('보드에 연결되지 않습니다. VeriDeck을 다시 실행해 새로 열린 화면을 쓰세요.');
  }
  if (r.status === 304) return { __notModified: true };
  let v = null;
  try { v = await r.json(); } catch (_) { v = null; }
  // 보내는 사이에 다른 탭이 다시 접속했으면 새 열쇠로 다시 물어보면 된다.
  if (r.status === 403 && path.startsWith('/api/state') && key === token()) {
    state.denied = true;
    showBanner((v && v.error) || '보드에 접속할 수 없습니다.');
  }
  if (!r.ok) throw new Error((v && v.error) || `요청 실패 (${r.status})`);
  return { __etag: r.headers.get('ETag') || '', value: v };
}

async function apiJson(method, path, body) {
  const r = await api(method, path, body);
  return r.value;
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
  if (s < 60) return '방금'; // 화면은 30초마다 고쳐 그리므로 초는 적지 않는다.
  if (s < 3600) return `${Math.floor(s / 60)}분 전`;
  if (s < 86400) return `${Math.floor(s / 3600)}시간 전`;
  return new Date(ms).toLocaleString('ko-KR');
}
function span(ms) {
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 60) return `${s}초`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}분 ${s % 60}초`;
  return `${Math.floor(m / 60)}시간 ${m % 60}분`;
}
function activityLine(a) {
  if (!a) return '';
  const parts = [`경과 ${span(a.started)}`, `이벤트 ${a.events}개`];
  if (a.last_event) parts.push(`마지막 활동 ${ago(a.last_event)}`);
  return parts.join(' · ');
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

function actionButtons(t, where, detail) {
  const b = [];
  const key = (a) => `${t.id}:${a}:${where}`;
  if (t.status === 'running') {
    b.push(el('button', { type: 'button', 'data-key': key('stop'), text: '멈춤', on: { click: () => confirmStop(t) } }));
    if (where === 'detail') {
      b.push(el('button', { type: 'button', 'data-key': key('steer'), text: '추가 지시', on: { click: () => confirmSteer(t) } }));
      b.push(el('button', { type: 'button', 'data-key': key('swap'), text: '담당 교체', on: { click: () => confirmSwap(t) } }));
    }
  }
  if (t.status === 'interrupted' && !t.gone) {
    b.push(el('button', { type: 'button', class: 'primary', 'data-key': key('resume'), text: '이어서 하기', on: { click: (e) => act(t, 'resume', undefined, e.currentTarget) } }));
    if (where === 'detail') {
      b.push(el('button', { type: 'button', 'data-key': key('steer'), text: '추가 지시', on: { click: () => confirmSteer(t) } }));
      b.push(el('button', { type: 'button', 'data-key': key('swap'), text: '담당 교체', on: { click: () => confirmSwap(t) } }));
      b.push(el('button', { type: 'button', 'data-key': key('resume-model'), text: '모델 바꿔 이어서', on: { click: () => confirmResumeModel(t) } }));
    }
    if (t.can_restore) b.push(el('button', { type: 'button', 'data-key': key('unsteer'), text: '수정 요청 거두기', on: { click: () => confirmUnsteer(t) } }));
  }
  if (t.status === 'awaiting_approval' && !t.gone) {
    b.push(el('button', { type: 'button', class: 'primary', 'data-key': key('approve'), text: '승인', on: { click: () => confirmApprove(t) } }));
    b.push(el('button', { type: 'button', 'data-key': key('rework'), text: '수정 요청', on: { click: () => confirmRework(t) } }));
  }
  if (t.status === 'awaiting_approval' || t.status === 'interrupted') {
    b.push(el('button', { type: 'button', class: 'danger', 'data-key': key('reject'), text: '반려', on: { click: () => confirmReject(t) } }));
  }
  if (STUCK.includes(t.status) && where === 'detail') {
    b.push(el('button', { type: 'button', 'data-key': key('swap'), text: '담당 교체', on: { click: () => confirmSwap(t) } }));
  }
  if (ENDED.includes(t.status)) {
    b.push(el('button', { type: 'button', class: 'danger', 'data-key': key('purge'), text: '기록 지우기', on: { click: () => confirmPurge(t) } }));
  }
  if (where === 'detail' && detail && detail.spec_toml) {
    b.push(el('button', { type: 'button', 'data-key': key('clone'), text: '이 명세로 새 작업', on: { click: () => cloneFromDetail(detail) } }));
    const other = otherAgent(state.data, detail.record.repo, detail.record.agent);
    if (other) b.push(el('button', { type: 'button', 'data-key': key('other'), text: '다른 담당으로도 해 보기', on: { click: () => cloneFromDetail(detail, other) } }));
  }
  return b;
}

function card(t) {
  const round = t.rounds ? `${t.rounds}차 / 최대 ${t.max_rework + 1}차` : '시작 전';
  const model = t.model ? ` (${t.model})` : '';
  const openBtn = el('button', {
    type: 'button', class: 'card-open', 'data-key': `card:${t.id}`, 'aria-label': `${t.title} 상세 보기`,
    on: { click: () => select(t.id) },
  },
  el('div', { class: 'title', text: t.title }),
  el('div', { class: 'meta', text: `${repoName(t.repo)} · ${t.agent}${model} · ${round}` }),
  );
  const c = el('article', { class: 'card' + (state.selected === t.id ? ' selected' : '') }, openBtn);
  if (t.status === 'running' && t.now) c.append(el('div', { class: 'now', text: `지금: ${t.now}` }));
  if (t.status === 'running' && t.activity) c.append(el('div', { class: 'meta', text: activityLine(t.activity) }));
  const badges = el('div', { class: 'badges' });
  if (column(t) === 'ended' || t.gone) badges.append(el('span', { class: 'badge ' + (t.status === 'done' ? 'pass' : t.status === 'rejected' ? 'warn' : 'fail'), text: t.gone ? '폴더 지워짐' : t.state }));
  if (t.status !== 'running') badges.append(...checkBadges(t));
  if (t.changes) badges.append(el('span', { class: 'badge info', text: `파일 ${t.changes}개` }));
  if (t.lease_conflicts && t.lease_conflicts.length) badges.append(el('span', { class: 'badge warn', text: `병합 충돌 주의 ${t.lease_conflicts.length}` }));
  if (t.status === 'running' || badges.childElementCount) c.append(badges);
  c.append(el('div', { class: 'meta', text: ago(t.updated) }));
  const b = actionButtons(t, 'card');
  if (b.length) c.append(el('div', { class: 'buttons' }, b));
  return c;
}

// 자리가 나기를 기다리는 새 작업.
function waitingCard(q) {
  const why = q.error ? `시작하지 못했습니다: ${q.error}` : q.held ? '보드를 닫았다 열어 멈춰 두었습니다. 시작을 누르면 자리가 날 때 실행합니다.' : '';
  return el('article', { class: 'card waiting' },
    el('div', { class: 'title', text: q.title }),
    el('div', { class: 'meta', text: `${repoName(q.repo)} · ${q.agent}` }),
    el('div', { class: 'badges' }, el('span', { class: `badge ${q.held ? 'warn' : 'info'}`, text: q.held ? '시작을 기다림' : '차례를 기다리는 중' })),
    why ? el('div', { class: 'meta', role: q.error ? 'alert' : null, text: why }) : null,
    el('div', { class: 'buttons' },
      q.held ? el('button', { type: 'button', class: 'primary', 'data-key': `queue:${q.id}:start`, 'aria-label': `${q.title} 시작`, text: '시작', on: { click: (e) => queueAct(q, 'start', e.currentTarget) } }) : null,
      el('button', { type: 'button', 'data-key': `queue:${q.id}:remove`, 'aria-label': `${q.title} 대기에서 빼기`, text: '대기에서 빼기', on: { click: () => confirmUnqueue(q) } })));
}

function confirmUnqueue(q) {
  confirmDialog({
    title: '대기에서 뺄까요?',
    text: `"${q.title}"을(를) 시작하지 않고 지웁니다. 적어 둔 명세도 함께 지워집니다.`,
    ok: '대기에서 빼기',
    destructive: true,
    run: () => queueAct(q, 'remove', $('confirm-ok')),
  });
}

async function queueAct(q, action, btn) {
  btn.disabled = true;
  try {
    const r = await apiJson('POST', `/api/queue/${encodeURIComponent(q.id)}/${action}`);
    toast(r.message);
    state.etag = '';
    await poll();
    return true;
  } catch (e) {
    tellFailure(e.message);
    return false;
  } finally {
    btn.disabled = false;
  }
}

function renderHeader(d) {
  const runningCount = d.tasks.filter((t) => t.status === 'running').length;
  const maxRun = d.max_running || 3;
  const waiting = (d.queue || []).length;
  $('run-quota').textContent = `실행 ${runningCount}/${maxRun}${waiting ? ` · 대기 ${waiting}` : ''}`;
  // 메뉴를 열어 둔 채 다시 그리면 누르던 단추가 사라지므로, 켜짐이 바뀔 때만 그린다.
  const on = TEAM_PROVIDERS.map((p) => !!d[p]);
  if (on.join() !== state.hudSig) {
    state.hudSig = on.join();
    keepFocus(() => $('provider-hud').replaceChildren(...TEAM_PROVIDERS.map((p, i) => el('button', {
      type: 'button', class: 'hud-btn', 'data-key': `hud:${p}`,
      on: { click: () => openProviderFix({ provider: p }, 'enable') },
    }, TEAM_LABELS[p], el('span', { class: on[i] ? 'badge pass' : 'badge', text: on[i] ? '켜짐' : '꺼짐 · 켜기' })))));
  }
  const sel = $('filter-repo');
  const seen = new Set(d.repos.map((r) => r.path));
  for (const t of d.tasks) seen.add(t.repo);
  const opts = [el('option', { value: '', text: '모든 저장소' }), ...[...seen].sort().map((p) => el('option', { value: p, text: `${repoName(p)} — ${p}` }))];
  sel.replaceChildren(...opts);
  if ([...seen].includes(state.filterRepo)) sel.value = state.filterRepo;
  else state.filterRepo = '';
  $('onboarding').hidden = !(d.repos.length === 0 && d.tasks.length === 0 && d.launches.length === 0);
  if (d.follow_warning) showBanner(`반영 추적 알림: ${d.follow_warning}`);
  else if (!state.denied && (!state.failures || state.failures < LOST_AFTER)) showBanner('');
}

function renderBoard(force) {
  const d = state.data;
  if (!d) return;
  // 바뀐 것이 없으면 다시 그리지 않는다. "몇 분 전" 표시는 30초마다 고친다.
  const sig = JSON.stringify([d.tasks, d.launches, d.queue, d.repos, d.claude, d.local, d.codex, d.gemini, d.local_endpoint, state.selected, state.endedShown, state.filterRepo, state.filterQ, Math.floor(Date.now() / 30000)]);
  if (!force && sig === state.boardSig) return;
  state.boardSig = sig;
  renderHeader(d);
  keepFocus(() => drawBoard(d));
}

function drawBoard(d) {
  const cols = { running: [], interrupted: [], approval: [], ended: [] };
  const q = state.filterQ.trim().toLowerCase();
  for (const t of d.tasks) {
    if (state.filterRepo && t.repo !== state.filterRepo) continue;
    if (q && !t.title.toLowerCase().includes(q) && !t.id.toLowerCase().includes(q)) continue;
    cols[column(t)].push(t);
  }
  for (const l of d.launches) {
    if (l.error == null && l.kind !== 'draft' && !q && !state.filterRepo) {
      cols.running.unshift(el('article', { class: 'card' }, el('div', { class: 'title', text: l.title }), el('div', { class: 'meta', text: l.kind === 'resume' ? '이어서 하는 중…' : '시작하는 중…' })));
    }
  }
  const waiting = (d.queue || []).filter((w) => (!state.filterRepo || w.repo === state.filterRepo) && (!q || w.title.toLowerCase().includes(q)));
  cols.running.push(...waiting.map(waitingCard));
  for (const [name, items] of Object.entries(cols)) {
    const col = document.querySelector(`.column[data-col="${name}"]`);
    const shown = name === 'ended' ? items.slice(0, state.endedShown) : items;
    col.querySelector('.count').textContent = name === 'running' && waiting.length ? `${items.length - waiting.length} · 대기 ${waiting.length}` : String(items.length);
    const box = col.querySelector('.cards');
    const nodes = shown.length ? shown.map((t) => (t instanceof Node ? t : card(t))) : [el('div', { class: 'empty', text: '없음' })];
    if (name === 'ended' && (items.length > state.endedShown || (d.total > d.tasks.length && state.fetchLimit < 500))) {
      nodes.push(el('button', {
        type: 'button', class: 'more-btn', 'data-key': 'ended:more', text: '더 보기',
        on: {
          click: async () => {
            state.endedShown += 40;
            if (state.endedShown > state.fetchLimit && d.total > d.tasks.length && state.fetchLimit < 500) {
              state.fetchLimit = Math.min(500, state.fetchLimit + 100);
              state.etag = '';
              await poll();
            } else {
              renderBoard(true);
            }
          },
        },
      }));
    }
    box.replaceChildren(...nodes);
  }
  const dismiss = (l) => el('button', { type: 'button', text: '닫기', 'data-key': `launch:${l.n}`, on: { click: () => apiJson('POST', `/api/launch/${l.n}/dismiss`).then(poll).catch((e) => toast(e.message, true)) } });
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
      : el('button', { type: 'button', text: '멈추기', 'data-key': `draft:${l.n}`, on: { click: () => apiJson('POST', `/api/launch/${l.n}/cancel`).then(poll).catch((e) => toast(e.message, true)) } }),
    l.ready ? dismiss(l) : '',
  ));
  $('launches').replaceChildren(...drafts, ...fails);
}

// ---- 상세 ----

async function select(id) {
  state.lastFocus = document.activeElement instanceof HTMLElement ? document.activeElement.dataset.key || null : null;
  state.selected = id;
  state.detailKey = '';
  state.detailSig = '';
  state.tab = null;
  state.diffLimit = 1000;
  state.diffRaw = false;
  state.detailDeferred = false;
  renderBoard();
  await loadDetail(true);
}

function hasDetailSelection() {
  const sel = window.getSelection && window.getSelection();
  if (!sel || sel.isCollapsed) return false;
  const detail = $('detail');
  return detail && (detail.contains(sel.anchorNode) || detail.contains(sel.focusNode));
}

async function loadDetail(force) {
  const id = state.selected;
  if (!id || !state.data) return;
  const t = state.data.tasks.find((x) => x.id === id);
  if (!t) { closeDetail(); return; }
  if (!force && hasDetailSelection()) {
    state.detailDeferred = true;
    return;
  }
  const applyDeferred = state.detailDeferred;
  state.detailDeferred = false;
  // 실행 중에는 진행 기록이 계속 늘어나므로 자주 다시 읽는다.
  const shown = JSON.stringify(state.data.preview || null);
  const key = `${t.updated}|${t.status}|${t.now}|${shown}`;
  if (!force && !applyDeferred && key === state.detailKey && (t.status !== 'running' || Date.now() - state.lastDetail < 2000)) return;
  try {
    const d = await apiJson('GET', `/api/task/${encodeURIComponent(id)}`);
    if (state.selected !== id) return;
    if (!force && hasDetailSelection()) {
      state.detailDeferred = true;
      return;
    }
    state.detailKey = key;
    state.lastDetail = Date.now();
    const sig = JSON.stringify(d) + shown;
    if (!force && sig === state.detailSig) return;
    state.detail = d;
    state.detailSig = sig;
    renderDetail();
  } catch (e) {
    toast(e.message, true);
  }
}

function closeDetail() {
  const prev = state.selected;
  const returnKey = state.lastFocus || (prev ? `card:${prev}` : null);
  state.selected = null;
  state.detail = null;
  state.detailDeferred = false;
  $('detail').hidden = true;
  renderBoard(true);
  if (returnKey) {
    const target = [...document.querySelectorAll('[data-key]')].find((e) => e.dataset.key === returnKey);
    if (target) target.focus({ preventScroll: true });
  }
}

const VERDICT = { pass: ['통과', 'pass'], fail: ['실패', 'fail'], manual: ['직접 확인 필요', 'manual'] };

function checksTab(r) {
  if (!r.checks.length) {
    return [el('p', { class: 'note', text: '아직 검사 결과가 없습니다. 완료 조건은 다음과 같습니다.' }),
      ...r.spec.acceptance.map((a) => el('div', { class: 'check' }, el('div', { class: 'cond', text: `[${a.id}] ${a.condition}` })))];
  }
  const out = [];
  if (r.lease_conflicts && r.lease_conflicts.length) {
    out.push(el('div', { class: 'warning', text: r.lease_conflicts.join(' · ') }));
  }
  if (r.review) {
    const revPass = r.review.verdict === 'pass';
    const box = el('div', { class: 'check' },
      el('div', { class: 'head' },
        el('span', { class: 'cond', text: `교차 검토 (${r.review.reviewer})` }),
        el('span', { class: `badge ${revPass ? 'pass' : 'manual'}`, text: revPass ? '이상 없음' : '주의 필요' })));
    box.append(el('p', { class: 'note', text: r.review.summary }));
    if (r.review.concerns && r.review.concerns.length) {
      box.append(el('ul', { class: 'files' }, r.review.concerns.map((item) => el('li', { text: item }))));
    }
    out.push(box);
  } else if (r.no_review && (r.status === 'awaiting_approval' || r.status === 'done')) {
    out.push(el('p', { class: 'note', text: `교차 검토 없음: ${r.no_review}` }));
  }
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

// 바뀐 파일 중 화면에서 내용을 다 볼 수 없는 것. 카드가 아무 말도 하지 않은 파일도 못 본 것으로 친다.
function unseenFiles(changes, fileDiffs) {
  const seen = new Map();
  for (const fp of Array.isArray(fileDiffs) ? fileDiffs : []) {
    const whole = !fp.binary && !fp.truncated && ((fp.hunks || []).length > 0 || (fp.notes || []).length > 0);
    seen.set(fp.path, whole && seen.get(fp.path) !== false);
  }
  return changes.map((c) => c.path).filter((p) => !seen.get(p));
}

function unseenText(unseen, total) {
  if (!unseen.length) return '';
  const more = unseen.length > 10 ? `\n외 ${unseen.length - 10}개` : '';
  return `바뀐 파일 ${total}개 중 ${unseen.length}개는 내용이 화면에 다 보이지 않습니다. 확인하지 못한 변경이 있을 수 있습니다.\n${unseen.slice(0, 10).map((p) => `- ${p}`).join('\n')}${more}`;
}

function unseenWarning(unseen, total, ...kids) {
  return unseen.length ? el('div', { class: 'diff-unchecked diff-unseen', role: 'note' }, unseenText(unseen, total), ...kids) : null;
}

function showRawDiff(raw) {
  state.tab = 'diff';
  state.diffRaw = raw;
  renderDetail();
}

function diffTab(d) {
  const r = d.record;
  const out = [];
  if (r.changes.length) {
    const kind = { added: '추가', modified: '수정', deleted: '삭제' };
    out.push(el('ul', { class: 'files' }, r.changes.map((c) => el('li', {}, el('button', {
      type: 'button', class: 'link-btn', text: `${kind[c.kind] || c.kind} ${c.path}`,
      on: { click: () => jumpToDiffFile(c.path) },
    })))));
  }
  const fileDiffs = Array.isArray(d.file_diffs) ? d.file_diffs : [];
  const rawButton = el('button', {
    type: 'button', class: 'chip-btn', 'data-key': 'diff:raw', text: state.diffRaw ? '파일별로 보기' : '원문 보기',
    on: { click: () => showRawDiff(!state.diffRaw) },
  });
  if (fileDiffs.length && state.diffRaw) out.push(el('div', { class: 'diff-toolbar' }, rawButton));
  if (fileDiffs.length && !state.diffRaw) {
    out.push(el('div', { class: 'diff-toolbar' },
      renderDiffModeToggle(state.diffViewMode, (mode) => {
        state.diffViewMode = mode;
        renderDetail();
      }),
      rawButton,
    ));
    const cut = fileDiffs.filter((fp) => fp.truncated).length;
    if (cut) out.push(el('p', { class: 'diff-unchecked', text: `${cut}개 파일의 내용이 일부 생략되었습니다. ‘원문 보기’를 누르면 더 볼 수 있습니다.` }));
    const rendered = renderStructuredFileDiffs(fileDiffs, { mode: state.diffViewMode, interactive: false });
    out.push(...rendered.nodes);
    return out;
  }
  if (!d.diff) {
    out.push(el('p', { class: 'note', text: '아직 바뀐 파일이 없습니다.' }));
    return out;
  }
  const lines = d.diff.split('\n');
  const max = 20000;
  const limit = Math.min(state.diffLimit, max, lines.length);
  const pre = el('pre', { class: 'diff' });
  const frag = document.createDocumentFragment();
  for (const line of lines.slice(0, limit)) {
    let cls = '';
    let filePath = null;
    if (line.startsWith('diff --git ')) {
      cls = 'file';
      const idx = line.indexOf(' b/');
      if (idx >= 0) filePath = line.slice(idx + 3);
    } else if (line.startsWith('+++ ') || line.startsWith('--- ')) cls = 'file';
    else if (line.startsWith('@@')) cls = 'hunk';
    else if (line.startsWith('+')) cls = 'add';
    else if (line.startsWith('-')) cls = 'del';
    frag.append(el('span', { class: cls, 'data-diff-file': filePath, text: line }));
  }
  pre.append(frag);
  out.push(pre);
  if (limit < Math.min(lines.length, max)) {
    const next = Math.min(max, limit + 2000, lines.length);
    out.push(el('button', {
      type: 'button', class: 'more-btn', 'data-key': 'diff:more',
      text: `더 보기 (${limit}/${Math.min(lines.length, max)}줄 표시 중)`,
      on: { click: () => { state.diffLimit = next; renderDetail(); } },
    }));
  }
  if (lines.length > max && limit >= max) out.push(el('p', { class: 'note', text: `${lines.length - max}줄은 생략했습니다.` }));
  return out;
}

function jumpToDiffFile(path) {
  const findSpan = () => [...document.querySelectorAll('#detail-panel [data-diff-file]')].find((s) => {
    const df = s.getAttribute('data-diff-file');
    return df === path || df === `base/${path}` || df === `final-${state.detail.record.result_round}/${path}`;
  });
  let target = findSpan();
  if (!target && state.detail && state.detail.diff) {
    const total = Math.min(20000, state.detail.diff.split('\n').length);
    if (state.diffLimit < total) {
      state.diffLimit = total;
      renderDetail();
      target = findSpan();
    }
  }
  // 원문은 길이가 정해져 있어 뒤쪽 파일이 없을 수 있다.
  if (!target && state.diffRaw) {
    showRawDiff(false);
    target = findSpan();
  }
  if (target) target.scrollIntoView({ behavior: 'smooth', block: 'start' });
}

function logTab(d, t) {
  const out = [];
  if (d.now) out.push(el('p', { class: 'note', text: `지금: ${d.now}${t && t.activity ? ` (${activityLine(t.activity)})` : ''}` }));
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
  if (r.review) {
    out.push(el('div', { class: 'section-title', text: `교차 검토 (${r.review.reviewer})` }));
    out.push(el('p', { class: r.review.verdict === 'warn' ? 'note warn' : 'note', text: `[${r.review.verdict}] ${r.review.summary}` }));
    if (r.review.concerns && r.review.concerns.length) {
      out.push(el('ul', { class: 'files' }, r.review.concerns.map((c) => el('li', { text: c }))));
    }
  }
  if (r.notes.length) out.push(el('div', { class: 'section-title', text: '알림' }), ...r.notes.map((n) => el('p', { class: 'note', text: n })));
  if (r.excluded.length) {
    out.push(el('div', { class: 'section-title', text: '에이전트에게 주지 않은 파일' }), el('ul', { class: 'files' }, r.excluded.map((e) => el('li', { text: `${e.path} (${e.reason})` }))));
  }
  out.push(el('div', { class: 'section-title', text: '명세' }), el('p', { class: 'note', text: r.spec.goal }));
  if (r.spec.constraints.length) out.push(el('ul', { class: 'files' }, r.spec.constraints.map((c) => el('li', { text: c }))));
  if (!out.length) out.push(el('p', { class: 'note', text: '알림이 없습니다.' }));
  return out;
}

async function copyText(label, val) {
  const shown = val.length > 80 ? `${val.slice(0, 80)}…` : val;
  try {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      await navigator.clipboard.writeText(val);
      toast(`${label} 복사했습니다: ${shown}`);
    } else {
      toast(`${label}: ${val}`);
    }
  } catch (_) {
    toast(`${label}: ${val}`);
  }
}

// 승인한 작업을 내 폴더로 가져오는 명령. 폴더 이름에 작은따옴표가 있어도 그대로 붙여 넣을 수 있게 감싼다.
function gitCommand(repo, verb, id) {
  return `git -C '${String(repo).replace(/'/g, "'\\''")}' ${verb} verideck/${id}`;
}

// replaceChildren은 없는 조각(null)을 글자 "null"로 그린다. 없을 수 있는 조각은 이것으로 넣는다.
function fill(node, ...kids) {
  node.replaceChildren(...kids.filter((k) => k != null && k !== false));
}

function nextStep(d) {
  const r = d.record;
  if (d.not_landed) {
    const copy = (verb, label) => el('button', {
      type: 'button', class: 'chip-btn', 'data-key': `copy:${verb}:${r.id}`, text: `${label} 명령 복사`,
      on: { click: () => copyText(`${label} 명령`, gitCommand(r.repo, verb, r.id)) },
    });
    return el('div', { class: 'note' },
      `변경은 검토용 브랜치(verideck/${r.id})에만 있고, 열어 둔 폴더는 바꾸지 않았습니다. `,
      d.not_landed.uncommitted ? '저장하지 않은 변경이 있으니 먼저 커밋하세요. ' : '',
      '내 폴더에 넣으려면 아래 명령을 복사해 터미널에 붙여 넣으세요. ', copy('show', '내용 보기'), copy('merge', '내 브랜치에 합치기'));
  }
  if (STUCK.includes(r.status)) {
    return el('div', { class: 'note', text: r.status === 'blocked'
      ? '알림에 적힌 변경은 받아들일 수 없어 멈췄습니다. 꼭 필요한 변경이면 직접 해서 커밋하고, 아니면 명세에 하지 말라고 적은 뒤 이 명세로 새 작업을 시작하세요. 다른 담당에게 이어 맡길 수도 있습니다.'
      : '담당을 바꿔 이어 맡기거나, 명세가 원하는 것과 다르면 고쳐서 이 명세로 새 작업을 시작하세요.' });
  }
  return '';
}

// 이 작업의 미리보기가 지금 어떤지. 보드 전체에서 한 번에 하나만 켜진다.
function previewOf(id) {
  const p = state.data && state.data.preview;
  return p && p.task === id ? p : null;
}

// 승인하기 전에 결과를 열어 보는 칸. 웹 서버로 확인한 작업에만 있다.
function previewBox(d, t) {
  if (!d.preview) return '';
  const id = d.record.id;
  const now = previewOf(id);
  const box = (...kids) => el('div', { class: 'note preview-box', role: 'group', 'aria-label': '결과 미리보기' }, kids);
  if (d.preview.blocked) return box(`결과 미리보기를 열 수 없습니다: ${d.preview.blocked}`);
  const button = (action, label) => el('button', {
    type: 'button', class: 'chip-btn', 'data-key': `preview:${id}`, text: label, on: { click: (e) => act(t, action, undefined, e.currentTarget) },
  });
  if (now && now.status === 'starting') return box(el('span', { role: 'status', text: '결과를 띄우고 있습니다… ' }), button('preview/stop', '그만두기'));
  if (now && now.status === 'ready') {
    const link = mdLink(now.url);
    if (link) {
      link.textContent = '새 탭에서 결과 열기';
      link.dataset.key = `preview-link:${id}`;
    }
    return box(
      link, ' ',
      button('preview/stop', '미리보기 닫기'),
      el('p', { role: 'status', text: '새 탭에 열리는 것은 보드가 아니라 에이전트가 만든 페이지이고, 인터넷에도 접속할 수 있습니다. 비밀번호나 개인 정보를 적지 마세요. 승인하거나 반려할 때, 또는 15분이 지나면 저절로 닫힙니다.' }),
    );
  }
  const [why, ...more] = String((now && now.note) || '').split('\n');
  const other = state.data && state.data.preview && !now && state.data.preview.status !== 'ended';
  return box(
    now && now.note ? el('p', { role: 'status', text: why }) : '',
    more.length ? el('details', {}, el('summary', { text: '자세히', 'data-key': `preview-log:${id}` }), el('pre', { text: more.join('\n') })) : '',
    button('preview', now ? '미리보기 다시 열기' : '결과 미리보기'),
    el('p', { text: `승인하기 전에 결과를 브라우저로 직접 열어 봅니다. 결과의 사본을 검사 때처럼 격리해 이 PC에서 잠시 실행하며, 내 폴더는 바꾸지 않습니다.${other ? ' 다른 작업의 미리보기는 닫힙니다.' : ''}` }),
  );
}

function renderDetail() {
  const d = state.detail;
  const r = d.record;
  const t = state.data.tasks.find((x) => x.id === r.id) || { ...r, status: r.status, gone: d.gone };
  const box = $('detail');
  box.hidden = false;
  const top = box.scrollTop;
  const diffPre = box.querySelector('pre.diff');
  const diffScroll = diffPre ? diffPre.scrollTop : 0;
  if (!state.tab) state.tab = r.status === 'running' ? 'log' : r.checks.length ? 'checks' : 'log';
  const tabs = [['checks', '검사'], ['diff', '변경분'], ['log', '진행 기록'], ['notes', '알림·명세']];
  const onTabKey = (e) => {
    const idx = tabs.findIndex(([k]) => k === state.tab);
    let next = -1;
    if (e.key === 'ArrowRight') next = (idx + 1) % tabs.length;
    else if (e.key === 'ArrowLeft') next = (idx - 1 + tabs.length) % tabs.length;
    else if (e.key === 'Home') next = 0;
    else if (e.key === 'End') next = tabs.length - 1;
    if (next < 0) return;
    e.preventDefault();
    state.tab = tabs[next][0];
    renderDetail();
    const target = $(`tab-${state.tab}`);
    if (target) target.focus();
  };
  const content = { checks: () => checksTab(r), diff: () => diffTab(d), log: () => logTab(d, t), notes: () => notesTab(r) }[state.tab]();
  const model = r.model ? ` (${r.model})` : '';
  const copyBtns = [el('button', { type: 'button', class: 'chip-btn', 'data-key': `copy:id:${r.id}`, text: '작업 번호 복사', on: { click: () => copyText('작업 번호', r.id) } })];
  if (r.commit || r.status === 'awaiting_approval' || r.status === 'done') {
    copyBtns.push(el('button', { type: 'button', class: 'chip-btn', 'data-key': `copy:br:${r.id}`, text: '브랜치 복사', on: { click: () => copyText('브랜치 이름', `verideck/${r.id}`) } }));
  }
  keepFocus(() => fill(box,
    el('div', { class: 'head' }, el('h2', { text: r.title }), el('button', { type: 'button', text: '닫기', 'aria-label': '상세 닫기', 'data-key': 'detail:close', on: { click: closeDetail } })),
    el('div', { class: 'meta' }, `${d.gone ? '폴더 지워짐' : d.state} · ${r.repo} · ${d.agent}${model} · ${r.rounds}차 / 최대 ${r.max_rework + 1}차 · 작업 ${r.id} `, ...copyBtns),
    el('div', { class: 'buttons' }, actionButtons({ ...t, status: r.status, result_round: r.result_round, gone: d.gone, title: r.title, id: r.id }, 'detail', d)),
    nextStep(d),
    r.status === 'awaiting_approval' && !d.gone ? unseenWarning(unseenFiles(r.changes, d.file_diffs), r.changes.length, el('div', {},
      el('button', { type: 'button', class: 'chip-btn', 'data-key': `unseen:${r.id}`, text: '원문 보기', on: { click: () => showRawDiff(true) } }))) : null,
    previewBox(d, t),
    el('div', { class: 'tabs', role: 'tablist', 'aria-label': '작업 상세 탭' }, tabs.map(([k, label]) => el('button', {
      type: 'button', role: 'tab', id: `tab-${k}`, 'aria-controls': 'detail-panel',
      'aria-selected': state.tab === k ? 'true' : 'false', tabindex: state.tab === k ? '0' : '-1',
      text: label, 'data-key': `tab:${k}`,
      on: { click: () => { state.tab = k; renderDetail(); }, keydown: onTabKey },
    }))),
    el('div', { id: 'detail-panel', role: 'tabpanel', 'aria-labelledby': `tab-${state.tab}` }, content),
  ));
  box.scrollTop = top;
  const newDiffPre = box.querySelector('pre.diff');
  if (newDiffPre && diffScroll) newDiffPre.scrollTop = diffScroll;
}

// ---- 조작 ----

// 확인 창이 열려 있으면 그 뒤의 알림은 흐리고 곧 사라지므로 창 안에 적는다.
function tellFailure(text) {
  if ($('confirm-dialog').open) $('confirm-error').textContent = text;
  else toast(text, true);
}

async function act(t, action, body, btn) {
  if (state.busy) return false;
  state.busy = true;
  const orig = btn ? btn.textContent : '';
  if (btn) {
    btn.disabled = true;
    btn.textContent = '처리 중…';
  }
  try {
    const r = await apiJson('POST', `/api/task/${encodeURIComponent(t.id)}/${action}`, body);
    toast(r.message || '처리했습니다');
    state.etag = '';
    await poll();
    if (state.selected === t.id) await loadDetail(true);
    return true;
  } catch (e) {
    tellFailure(e.message);
    return false;
  } finally {
    if (btn) {
      btn.disabled = false;
      btn.textContent = orig;
    }
    state.busy = false;
  }
}

function confirmDialog({ title, text, ok, reason, reasonLabel, agentInput, modelInput, destructive, run }) {
  const dlg = $('confirm-dialog');
  $('confirm-title').textContent = title;
  $('confirm-text').textContent = text;
  const okBtn = $('confirm-ok');
  okBtn.textContent = ok;
  okBtn.className = destructive ? 'danger-solid' : 'primary';
  $('confirm-agent-label').hidden = !agentInput;
  $('confirm-agent').value = '';
  $('confirm-reason-label').hidden = !reason;
  if ($('confirm-reason-label').firstChild && reasonLabel) $('confirm-reason-label').firstChild.textContent = reasonLabel;
  $('confirm-reason').value = '';
  $('confirm-model-label').hidden = !modelInput;
  $('confirm-model').value = '';
  $('confirm-error').textContent = '';
  okBtn.onclick = async () => {
    const why = $('confirm-reason').value.trim();
    const model = $('confirm-model').value.trim();
    const agent = $('confirm-agent').value.trim();
    if (agentInput && !agent) { $('confirm-error').textContent = '교체할 담당을 적어 주세요 (claude, local, codex, gemini).'; return; }
    if (reason && reason !== 'optional' && !why) { $('confirm-error').textContent = '내용을 적어 주세요.'; return; }
    okBtn.disabled = true;
    $('confirm-error').textContent = '';
    const done = await run({ reason: why, model, agent });
    okBtn.disabled = false;
    if (done) dlg.close();
  };
  dlg.showModal();
  (agentInput ? $('confirm-agent') : reason ? $('confirm-reason') : modelInput ? $('confirm-model') : destructive ? $('confirm-cancel') : okBtn).focus();
}

function confirmSteer(t) {
  confirmDialog({
    title: '실행 중 추가 지시 보내기',
    text: `"${t.title}"의 다음 차례 프롬프트에 교정 지시를 최우선으로 주입합니다.`,
    ok: '지시 보내기',
    reason: true,
    reasonLabel: '추가 지시 (필수)',
    run: ({ reason }) => act(t, 'steer', { instruction: reason }),
  });
}

function confirmRework(t) {
  confirmDialog({
    title: '고칠 점을 보낼까요?',
    text: `"${t.title}"의 지금 결과에서 이어서 고치고 다시 검사합니다. 새 결과가 나오면 지금 결과를 대신하고, 검사를 통과해야 승인할 수 있습니다. 그 전에 멈추면 요청을 거두고 지금 결과로 돌아올 수 있습니다. 담당의 한도를 씁니다.`,
    ok: '수정 요청',
    reason: true,
    reasonLabel: '고칠 점 (필수)',
    run: ({ reason }) => act(t, 'steer', { instruction: reason }),
  });
}

function confirmUnsteer(t) {
  confirmDialog({
    title: '수정 요청을 거둘까요?',
    text: `"${t.title}"을(를) 더 고치지 않고 ${t.result_round}차 결과를 다시 승인할 수 있게 합니다. 보낸 고칠 점은 지워집니다.`,
    ok: '거두기',
    run: () => act(t, 'unsteer'),
  });
}

function confirmSwap(t) {
  confirmDialog({
    title: '원자적 담당 교체(핫스왑)',
    text: STUCK.includes(t.status)
      ? `"${t.title}"을(를) 새 담당이 이어받아 한 번 더 시도합니다. 왜 끝났는지도 함께 전합니다. 새 담당의 구독 한도를 씁니다.`
      : `"${t.title}"을(를) 안전하게 멈춘 뒤 Handoff 체크포인트를 남기고 새 담당으로 이어서 실행합니다.`,
    ok: '교체하고 이어서',
    agentInput: true,
    modelInput: true,
    reason: 'optional',
    reasonLabel: '교체 사유 (선택)',
    run: ({ agent, model, reason }) => act(t, 'swap', { agent, ...(model ? { model } : {}), ...(reason ? { reason } : {}) }),
  });
}

function confirmStop(t) {
  confirmDialog({
    title: '작업을 멈출까요?',
    text: `"${t.title}" 실행을 멈춥니다. 지금까지 끝낸 차례의 결과는 남고, 나중에 이어서 할 수 있습니다.`,
    ok: '멈춤',
    destructive: true,
    run: () => act(t, 'stop'),
  });
}

function confirmResumeModel(t) {
  confirmDialog({
    title: '모델을 바꿔 이어서 할까요?',
    text: `"${t.title}" 작업을 새 모델(또는 비우면 기존 모델)로 이어서 실행합니다.`,
    ok: '이어서 하기',
    modelInput: true,
    run: ({ model }) => act(t, 'resume', model ? { model } : {}),
  });
}

async function confirmApprove(t) {
  // 카드에서 바로 승인할 때도 화면에 다 보이지 않는 변경을 알린다.
  let warn = '';
  try {
    const d = await apiJson('GET', `/api/task/${encodeURIComponent(t.id)}`);
    warn = unseenText(unseenFiles(d.record.changes, d.file_diffs), d.record.changes.length);
  } catch (_) {
    warn = '바뀐 내용을 읽지 못해, 화면에 다 보이는지 확인하지 못했습니다.';
  }
  if ($('confirm-dialog').open) return;
  confirmDialog({
    title: '승인하고 커밋할까요?',
    text: `${warn ? `${warn}\n\n` : ''}"${t.title}"의 변경을 verideck/${t.id} 브랜치에 커밋합니다. 열어 둔 폴더와 스테이징 상태는 바꾸지 않습니다. GitHub에는 올리지 않습니다.`,
    ok: '승인',
    run: async () => {
      const ok = await act(t, 'approve', { round: t.result_round });
      // 카드에서 승인했어도 폴더로 가져오는 방법이 보이게 연다.
      if (ok && state.selected !== t.id) select(t.id);
      return ok;
    },
  });
}

const ENDED = ['done', 'rejected', 'failed', 'blocked'];
// 검사를 통과하지 못하고 끝나, 다른 담당에게 이어 맡길 수 있는 상태.
const STUCK = ['failed', 'blocked'];

function confirmPurge(t) {
  confirmDialog({
    title: '기록을 지울까요?',
    text: `"${t.title}"의 요청, 검사 결과, 에이전트 기록과 작업 폴더를 지웁니다. 되돌릴 수 없습니다.` + (t.commit ? ` 저장소의 verideck/${t.id} 브랜치는 그대로 남습니다.` : ''),
    ok: '지우기',
    destructive: true,
    run: () => act(t, 'purge'),
  });
}

function confirmReject(t) {
  confirmDialog({
    title: '반려할까요?',
    text: `"${t.title}"을(를) 커밋하지 않고 닫습니다. 이유는 기록에 남습니다.`,
    ok: '반려',
    reason: true,
    reasonLabel: '반려 이유 (필수)',
    destructive: true,
    run: ({ reason }) => act(t, 'reject', { reason }),
  });
}

// 이 저장소를 맡겨도 되는 켜진 담당 가운데 `agent`가 아닌 것.
function otherAgent(d, repo, agent) {
  const r = d.repos.find((x) => x.path === repo);
  if (!r) return null;
  const allowed = (p) => p === 'local' || r.class === 'open' || (r.class === 'private' && allowedClouds(r).includes(p));
  return TEAM_PROVIDERS.find((p) => p !== agent && d[p] && allowed(p)) || null;
}

function chooseAgent(name) {
  const fake = name.startsWith('fake:');
  const radio = $(`f-${fake ? 'fake' : name}`);
  if (!radio || radio.disabled) return;
  radio.checked = true;
  if (fake) $('f-fake-path').value = name.slice('fake:'.length);
}

// `other`를 주면 같은 일을 그 담당에게 맡긴다. 결과가 따로 나오므로 나란히 두고 고를 수 있다.
function cloneFromDetail(d, other) {
  const r = d.record;
  openNew();
  chooseAgent(other || r.agent);
  if (other) $('draft-status').textContent = `담당을 ${agentName(other)}(으)로 바꿔 채웠습니다. 확인하고 시작하면 결과가 따로 나옵니다.`;
  if ([...$('f-repo').options].some((o) => o.value === r.repo)) $('f-repo').value = r.repo;
  $('f-model').value = (!other && r.model) || '';
  // 수정을 여러 번 요청한 작업은 새 작업에 고를 수 있는 것보다 많이 고쳤을 수 있다.
  $('f-rework').value = String(Math.min(r.max_rework ?? 2, 5));
  $('f-spec').value = d.spec_toml;
  updatePreview();
}

let enableTarget = 'claude';
function openProviderDialog(name) {
  const d = state.data;
  enableTarget = name;
  const labels = { claude: 'Claude', codex: 'OpenAI Codex', gemini: 'Google Gemini' };
  const notices = { claude: d && d.claude_notice, codex: d && d.codex_notice, gemini: d && d.gemini_notice };
  const label = labels[name] || name;
  // 이미 켜져 있으면 안내만 다시 보여 주고, 또 동의하라고 하지 않는다.
  const on = !!(d && d[name]);
  $('claude-title').textContent = on ? `${label} · 켜져 있습니다` : `${label} 켜기`;
  $('claude-accept').parentElement.hidden = on;
  $('claude-enable-ok').hidden = on;
  $('claude-off').hidden = !on;
  $('claude-enable-ok').textContent = `동의하고 ${label} 켜기`;
  $('claude-notice').textContent = notices[name] || '';
  $('claude-accept').checked = false;
  $('claude-error').textContent = '';
  $('claude-dialog').showModal();
}

// 단추 아래에 펼치는 메뉴. 바깥을 누르거나 Esc를 누르면 브라우저가 닫고 초점을 단추로 돌려준다.
function wireMenu(btnId, menuId) {
  const [btn, menu] = [$(btnId), $(menuId)];
  const place = () => {
    const at = btn.getBoundingClientRect();
    const top = Math.max(at.bottom, 0) + 6;
    const width = document.documentElement.clientWidth;
    menu.style.top = `${top}px`;
    menu.style.right = `${Math.max(12, Math.min(width - at.right, width - 12 - MENU_WIDTH))}px`;
    menu.style.maxHeight = `${Math.max(160, window.innerHeight - top - 12)}px`;
  };
  menu.addEventListener('beforetoggle', place);
  for (const ev of ['resize', 'scroll']) window.addEventListener(ev, () => { if (menu.matches(':popover-open')) place(); });
  // 창을 여는 단추를 누르면 메뉴를 먼저 닫는다. 그래야 그 창을 닫았을 때 초점이 메뉴 단추로 돌아온다.
  menu.addEventListener('click', (e) => {
    const hit = e.target.closest('button');
    if (hit && !('stay' in hit.dataset)) menu.hidePopover();
  }, true);
}
const MENU_WIDTH = 280;

// 켤 에이전트를 고르게 설정 메뉴를 펼친다.
function openAgentMenu() {
  $('settings-menu').showPopover();
  const first = $('provider-hud').querySelector('button');
  if (first) first.focus();
}

// 켰지만 아직 쓸 수 없으면 무엇을 해야 하는지 서버가 알려 준다.
function toastEnabled(name, message) {
  const notReady = String(message || '').includes('아직 쓸 수 없습니다');
  toast(notReady ? message : `${TEAM_LABELS[name]} 켜짐 · 바로 쓸 수 있습니다`, notReady);
}

async function submitClaudeEnable(e) {
  e.preventDefault();
  $('claude-error').textContent = '';
  const btn = $('claude-enable-ok');
  btn.disabled = true;
  try {
    const r = await apiJson('POST', '/api/enable', { agent: enableTarget, accept: $('claude-accept').checked });
    $('claude-dialog').close();
    toastEnabled(enableTarget, r.message);
    state.etag = '';
    await poll();
    if ($('new-dialog').open) openNew();
    reloadTeamHealth();
  } catch (err) {
    $('claude-error').textContent = err.message;
  } finally {
    btn.disabled = false;
  }
}

function openLocalDialog() {
  const d = state.data;
  $('local-notice').textContent = (d && d.local_notice) || '';
  $('local-endpoint').value = (d && d.local_endpoint) || '';
  $('local-model').value = (d && d.local_model) || '';
  $('local-accept').checked = !!(d && d.local);
  $('local-off').hidden = !(d && d.local);
  $('local-error').textContent = '';
  $('local-dialog').showModal();
  showLocalAdvice();
}

// 이 PC에 맞는 모델 크기. 환경 점검을 한 적이 없으면 뒤에서 한 번 점검한다.
async function showLocalAdvice() {
  const box = $('local-advice');
  const draw = () => {
    const lines = hardwareLines(state.hardware);
    box.hidden = !lines.length;
    box.textContent = lines.join('\n');
  };
  draw();
  if (state.hardware) return;
  try {
    state.hardware = ((await apiJson('GET', '/api/doctor')).report || {}).hardware || null;
    draw();
  } catch (_) {}
}

// 환경 점검 결과에서 로컬 모델에 대한 안내만 뽑는다.
function hardwareLines(hardware) {
  const tier = (hardware && hardware.tier) || {};
  const text = tier.summary || '';
  // 온전한 문장이면 그대로, 모델 이름뿐이면 무엇을 적은 것인지 앞에 붙인다.
  const advice = !text || /[다요]\.?$/.test(text) ? text : `이 PC에 맞는 로컬 모델: ${text}`;
  return [advice, ...(tier.advisories || [])].filter(Boolean);
}

// 끄는 일은 언제든 되돌릴 수 있으므로 다시 묻지 않는다.
async function disableProvider(name, dialog, errEl) {
  $(errEl).textContent = '';
  try {
    const r = await apiJson('POST', '/api/disable', { agent: name });
    $(dialog).close();
    toast(r.message);
    state.etag = '';
    await poll();
    if ($('new-dialog').open) openNew();
    reloadTeamHealth();
  } catch (err) {
    $(errEl).textContent = err.message;
  }
}

async function submitLocalEnable(e) {
  e.preventDefault();
  $('local-error').textContent = '';
  const btn = $('local-enable-ok');
  btn.disabled = true;
  try {
    const r = await apiJson('POST', '/api/enable', {
      agent: 'local',
      accept: $('local-accept').checked,
      endpoint: $('local-endpoint').value.trim(),
      model: $('local-model').value.trim(),
    });
    $('local-dialog').close();
    toastEnabled('local', r.message);
    state.etag = '';
    await poll();
    if ($('new-dialog').open) openNew();
    reloadTeamHealth();
  } catch (err) {
    $('local-error').textContent = err.message;
  } finally {
    btn.disabled = false;
  }
}

async function openDoctor() {
  $('doctor-error').textContent = '';
  $('doctor-meta').textContent = '이 PC의 격리 기능과 에이전트의 로그인 상태를 점검하는 중…';
  $('doctor-body').replaceChildren();
  $('doctor-dialog').showModal();
  await refreshDoctor();
}

async function refreshDoctor() {
  $('doctor-error').textContent = '';
  $('doctor-refresh').disabled = true;
  try {
    const r = await apiJson('GET', '/api/doctor');
    const rep = r.report || {};
    $('doctor-meta').textContent = `VeriDeck ${rep.version || '-'} · 격리 방식: ${rep.backend || '-'} · 운영체제: ${rep.os || '-'}`;
    const list = el('ul', {}, (rep.items || []).map((i) => el('li', {
      class: i.ok ? '' : 'warn',
      text: `${i.off ? '-' : i.ok ? '✓' : '✗'} ${i.name}: ${i.off ? '꺼져 있음 · 설정 메뉴에서 켤 수 있습니다' : i.detail}`,
    })));
    state.hardware = rep.hardware || null;
    const advice = hardwareLines(state.hardware);
    const parts = [list, ...advice.map((text) => el('p', { class: 'help', text }))];
    // 나머지 기록에는 운영체제의 내부 용어가 섞여 있어 접어 둔다.
    const rest = (rep.notes || []).filter((n) => !advice.includes(n));
    if (rest.length) parts.push(el('details', { class: 'msg-more' }, el('summary', { text: '자세한 점검 기록' }), el('ul', {}, rest.map((n) => el('li', { text: n })))));
    if (rep.ignored_env && rep.ignored_env.length) {
      parts.push(el('p', { class: 'help', text: `에이전트에게 넘기지 않는 환경변수: ${rep.ignored_env.join(', ')}` }));
    }
    $('doctor-body').replaceChildren(...parts);
  } catch (e) {
    $('doctor-error').textContent = e.message;
  } finally {
    $('doctor-refresh').disabled = false;
  }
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
  $('f-claude-help').replaceChildren(...(d.claude ? [] : ['(꺼져 있음) ',
    el('button', { type: 'button', class: 'chip-btn', text: 'Claude 켜기', on: { click: () => openProviderDialog('claude') } })]));
  const local = $('f-local');
  if (local) {
    local.disabled = !d.local;
    $('f-local-help').replaceChildren(...(d.local ? [] : ['(꺼져 있음) ',
      el('button', { type: 'button', class: 'chip-btn', text: '로컬 켜기', on: { click: openLocalDialog } })]));
  }
  const codex = $('f-codex');
  if (codex) {
    codex.disabled = !d.codex;
    $('f-codex-help').replaceChildren(...(d.codex ? [] : ['(꺼져 있음) ',
      el('button', { type: 'button', class: 'chip-btn', text: 'Codex 켜기', on: { click: () => openProviderDialog('codex') } })]));
  }
  const gemini = $('f-gemini');
  if (gemini) {
    gemini.disabled = !d.gemini;
    $('f-gemini-help').replaceChildren(...(d.gemini ? [] : ['(꺼져 있음) ',
      el('button', { type: 'button', class: 'chip-btn', text: 'Gemini 켜기', on: { click: () => openProviderDialog('gemini') } })]));
  }
  if (!$('f-spec').value) $('f-spec').value = SPEC_TEMPLATE;
  updatePreview();
  if (!document.querySelector('input[name="agent"]:checked')) {
    (d.claude ? claude : (d.local && local ? local : (d.codex && codex ? codex : (d.gemini && gemini ? gemini : $('f-fake'))))).checked = true;
  }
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
    renderPreview(await apiJson('POST', '/api/spec/check', { spec: text }));
  } catch (e) {
    renderPreview({ ok: false, error: e.message });
  }
}

function renderPreview(p) {
  const box = $('preview');
  $('new-submit').disabled = !p.ok;
  if (!p.conditions) {
    box.replaceChildren(el('h3', { text: '확인할 내용' }), el('p', { class: 'error', text: p.error || '명세를 읽을 수 없습니다.' }));
    return;
  }
  const parts = [el('h3', { text: `확인할 내용 · ${p.title}` })];
  if (p.original) parts.push(el('h3', { text: '처음 요청' }), el('p', { class: 'note', text: p.original }));
  parts.push(el('ul', {}, p.conditions.map((c) => el('li', {}, `[${c.id}] ${c.condition}`,
    c.shell_warning ? el('span', { class: 'badge warn', text: '셸·인라인 명령 — 직접 확인' }) : '',
    el('span', { class: 'how', text: c.how })))));
  if (p.out_of_scope.length) parts.push(el('h3', { text: '하지 않을 것' }), el('ul', {}, p.out_of_scope.map((x) => el('li', { text: x }))));
  if (p.assumptions.length) parts.push(el('h3', { text: '팀리드가 짐작한 것 (맞는지 확인하세요)' }), el('ul', {}, p.assumptions.map((x) => el('li', { text: x }))));
  if (p.questions.length) {
    const inputs = [];
    const rows = p.questions.map((q, idx) => {
      const inp = el('input', { type: 'text', placeholder: '여기에 답을 적으세요', 'data-key': `q:${idx}` });
      inputs.push(inp);
      return el('div', { class: 'answer-row' }, el('div', { text: `${idx + 1}. ${q}` }), inp);
    });
    const applyBtn = el('button', {
      type: 'button', class: 'primary', text: '답변을 명세에 반영',
      on: {
        click: async () => {
          $('new-error').textContent = '';
          applyBtn.disabled = true;
          try {
            const res = await apiJson('POST', '/api/spec/answer', { spec: $('f-spec').value, answers: inputs.map((i) => i.value) });
            $('f-spec').value = res.spec;
            renderPreview(res.preview);
            $('draft-status').textContent = '답변을 명세에 반영했습니다.';
          } catch (err) {
            $('new-error').textContent = err.message;
          } finally {
            applyBtn.disabled = false;
          }
        },
      },
    });
    parts.push(el('h3', { text: '답해야 시작할 수 있는 질문' }),
      el('div', { class: 'ask' }, rows, el('div', { class: 'answer-actions' }, applyBtn)));
  }
  box.replaceChildren(...parts);
}

// 다 만든 초안을 명세 칸에 넣는다. 지금 적힌 명세를 덮어쓸 때는 묻는다. 채웠으면 true.
async function openDraft(n) {
  if (state.pendingDraft === n) state.pendingDraft = null;
  const later = '초안이 준비됐습니다. 보드 위쪽에서 열 수 있습니다.';
  try {
    const d = await apiJson('GET', `/api/draft/${n}`);
    if (d.state !== 'done') { toast(d.error || '아직 만드는 중입니다.', d.state === 'error'); return false; }
    if (!$('new-dialog').open) openNew();
    if (d.repo && ![...$('f-repo').options].some((o) => o.value === d.repo)) {
      $('new-error').textContent = `초안을 만든 저장소(${d.repo})가 등록 목록에 없어 채우지 않았습니다.`;
      return false;
    }
    const apply = async () => {
      if (d.repo) $('f-repo').value = d.repo;
      $('f-spec').value = d.spec;
      renderPreview(d.preview);
      $('draft-status').textContent = d.preview.questions && d.preview.questions.length ? '초안을 채웠습니다. 질문에 답한 뒤 시작하세요.' : '초안을 채웠습니다. 확인하고 고친 뒤 시작하세요.';
      await apiJson('POST', `/api/launch/${n}/dismiss`).catch(() => {});
      state.etag = '';
      poll();
    };
    const spec = $('f-spec').value;
    if (spec.trim() && spec !== SPEC_TEMPLATE && spec !== d.spec) {
      confirmDialog({
        title: '지금 명세를 초안으로 바꿀까요?',
        text: '지금 적혀 있던 명세 내용은 사라집니다.',
        ok: '바꾸기',
        destructive: true,
        run: async () => { await apply(); return true; },
      });
      $('draft-status').textContent = later;
      return false;
    }
    await apply();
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
  if (!request) {
    $('new-error').textContent = '하고 싶은 일을 먼저 적으세요.';
    status.textContent = '';
    $('f-request').focus();
    return;
  }
  if (!agent) return;
  $('draft-btn').disabled = true;
  status.textContent = '팀리드가 저장소를 읽고 초안을 만드는 중… 창을 닫아도 보드 위쪽에서 다시 열 수 있습니다.';
  try {
    const repo = $('f-repo').value;
    const r = await apiJson('POST', '/api/draft', { repo, request, agent, model: $('f-model').value.trim() || null });
    const n = r.draft;
    state.pendingDraft = n;
    // 기다리는 동안 명세나 저장소를 바꿨으면 덮어쓰지 않고 보드에서 열게 둔다.
    const before = $('f-spec').value;
    let misses = 0;
    const check = async () => {
      // 보드에서 먼저 열었거나 닫았으면 더 기다리지 않는다.
      if (state.pendingDraft !== n) { $('draft-btn').disabled = false; return; }
      try {
        const d = await apiJson('GET', `/api/draft/${n}`);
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
  return kind.value === 'claude' ? 'claude' : kind.value === 'local' ? 'local' : kind.value === 'codex' ? 'codex' : kind.value === 'gemini' ? 'gemini' : `fake:${fakePath}`;
}

async function submitNew(e) {
  e.preventDefault();
  const agent = chosenAgent();
  if (!agent) return;
  const reviewerEl = $('f-reviewer');
  const reviewer = reviewerEl && reviewerEl.value && reviewerEl.value !== agent ? reviewerEl.value : null;
  const body = {
    repo: $('f-repo').value,
    spec: $('f-spec').value,
    agent,
    reviewer,
    model: $('f-model').value.trim() || null,
    max_rework: Number($('f-rework').value),
  };
  $('new-submit').disabled = true;
  const known = new Set(state.data.tasks.map((t) => t.id));
  try {
    const r = await apiJson('POST', '/api/run', body);
    $('new-dialog').close();
    switchView('board');
    if (!r.queued) state.started = { n: r.launch, repo: body.repo, known, selected: state.selected, until: Date.now() + 60000 };
    toast(r.message || '시작했습니다');
    state.etag = '';
    await poll();
  } catch (err) {
    $('new-error').textContent = err.message;
  } finally {
    $('new-submit').disabled = false;
  }
}

// ---- 저장소 등록 ----

const CLASS_NAME = { private: '비공개', open: '공개', secret: '기밀' };
const repoForm = { checked: '', found: null, seq: 0 };

function allowedClouds(r) {
  return Array.isArray(r.allow_private) ? r.allow_private : r.claude ? ['claude'] : [];
}

// '아무 데도 보내지 않음'과 공급자는 함께 고를 수 없다. 방금 고른 쪽을 남긴다.
function exclusiveClouds(checked, changed) {
  if (!checked.includes(changed)) return checked;
  return changed === 'none' ? ['none'] : checked.filter((x) => x !== 'none');
}
function checkedClouds() {
  return [...document.querySelectorAll('input[name="r-cloud"]:checked')].map((x) => x.value);
}
function setClouds(values) {
  for (const x of document.querySelectorAll('input[name="r-cloud"]')) x.checked = values.includes(x.value);
}

function openRepos(path) {
  drawRepoList();
  resetRepoForm();
  $('repo-dialog').showModal();
  if (path) {
    editRepo(path);
    // 변경 카드의 '검사 안 함'에서 온다. 검사 명령을 적는 칸으로 바로 데려간다.
    $('r-checks').focus();
  }
}

function drawRepoList() {
  const repos = (state.data && state.data.repos) || [];
  $('repo-list').replaceChildren(...(repos.length ? repos.map((r) => el('div', { class: 'repo' },
    el('div', { class: 'what' }, el('strong', { text: repoName(r.path) }),
      el('span', { class: 'meta', text: r.path }),
      el('span', { class: 'meta', text: [`등급: ${CLASS_NAME[r.class] || r.class}`, r.class === 'private' ? `코드를 보내는 곳: ${allowedClouds(r).map((p) => TEAM_LABELS[p] || p).join(', ') || '없음'}` : '', `검사: ${(r.check || []).join(', ') || '안 함'}`, `설치: ${r.install.length ? r.install.join(', ') : '안 함'}`, r.tools.length ? `도구 ${r.tools.length}개` : '', (r.secret_globs || []).length ? `기밀 규칙 ${r.secret_globs.length}개` : ''].filter(Boolean).join(' · ') })),
    el('button', { type: 'button', text: '바꾸기', 'data-key': `repo-edit:${r.path}`, on: { click: () => editRepo(r.path) } }),
    el('button', { type: 'button', text: '등록 지우기', 'data-key': `repo-forget:${r.path}`, on: { click: () => forgetRepo(r.path) } }),
  )) : [el('p', { class: 'help', text: '등록한 저장소가 없습니다. 아래에서 등록하세요.' })]));
}

function resetRepoForm() {
  $('repo-form-title').textContent = '저장소 등록';
  $('repo-save').textContent = '등록';
  $('r-path').value = '';
  $('r-path').readOnly = false;
  const cwd = state.data && state.data.cwd_repo;
  const hint = $('r-cwd-hint');
  if (cwd) {
    hint.hidden = false;
    hint.replaceChildren(el('button', {
      type: 'button', text: `이 보드를 연 폴더 쓰기 (${repoName(cwd)})`, title: cwd,
      on: { click: () => { $('r-path').value = cwd; checkRepo(); } },
    }));
  } else {
    hint.hidden = true;
    hint.replaceChildren();
  }
  for (const r of document.querySelectorAll('input[name="r-class"]')) r.checked = false;
  setClouds([]);
  $('r-keys').checked = false;
  $('r-trust').checked = false;
  $('r-settings').hidden = true;
  $('r-checks').value = '';
  $('r-checks-suggest').replaceChildren();
  $('r-install').value = '';
  $('r-tools').value = '';
  $('r-secrets').value = '';
  $('r-more').open = false;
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
  $('r-cwd-hint').hidden = true;
  $('repo-form-title').textContent = `설정 바꾸기 · ${repoName(r.path)}`;
  $('repo-save').textContent = '저장';
  $('r-path').value = r.path;
  $('r-path').readOnly = true;
  fillRepoForm(r);
  syncRepoForm();
  checkRepo();
}

// 등급에 따라 코드를 보낼 곳과 키 동의를 보이거나 숨긴다.
function syncRepoForm() {
  const cls = document.querySelector('input[name="r-class"]:checked');
  $('r-cloud-set').hidden = !cls || cls.value !== 'private';
  const f = repoForm.found;
  $('r-keys-label').hidden = !(f && f.keys && cls && cls.value !== 'secret');
}

function fillRepoForm(r) {
  for (const x of document.querySelectorAll('input[name="r-class"]')) x.checked = false;
  const cls = document.querySelector(`input[name="r-class"][value="${r.class}"]`);
  if (cls) cls.checked = true;
  const clouds = allowedClouds(r);
  setClouds(r.class !== 'private' ? [] : clouds.length ? clouds : ['none']);
  $('r-checks').value = (r.check || []).join('\n');
  $('r-install').value = r.install.join(', ');
  $('r-tools').value = r.tools.join('\n');
  $('r-secrets').value = (r.secret_globs || []).join('\n');
  $('r-more').open = !!($('r-install').value || $('r-tools').value || $('r-secrets').value);
}
function inputLines(id) {
  return $(id).value.split('\n').map((x) => x.trim()).filter(Boolean);
}
function secretGlobsInput() {
  return inputLines('r-secrets');
}
async function checkRepo() {
  const path = $('r-path').value.trim();
  $('repo-error').textContent = '';
  if (!path) { $('repo-error').textContent = '폴더를 적으세요.'; return null; }
  const seq = ++repoForm.seq;
  $('r-check').disabled = true;
  try {
    const globs = secretGlobsInput();
    const body = globs.length || $('r-path').readOnly ? { path, secret_globs: globs } : { path };
    const f = await apiJson('POST', '/api/repo/check', body);
    if (seq !== repoForm.seq) return null;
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
    drawCheckSuggest(f);
    syncRepoForm();
    return f;
  } catch (e) {
    if (seq !== repoForm.seq) return null;
    repoForm.checked = '';
    repoForm.found = null;
    $('r-found').replaceChildren();
    $('r-checks-suggest').replaceChildren();
    $('repo-error').textContent = e.message;
    return null;
  } finally {
    if (seq === repoForm.seq) $('r-check').disabled = false;
  }
}

function addInstallChip(value) {
  return el('button', {
    type: 'button', class: 'chip-btn', text: '적용',
    on: { click: () => { $('r-install').value = value; $('r-more').open = true; } },
  });
}

function drawCheckSuggest(f) {
  const left = (f.suggest_check || []).filter((c) => !inputLines('r-checks').includes(c));
  $('r-checks-suggest').replaceChildren(...left.map((c) => el('p', { class: 'help' }, `이 저장소에서 쓸 만한 검사: ${c}`, el('button', {
    type: 'button', class: 'chip-btn', text: '적용', 'aria-label': `검사 명령으로 ${c} 적용`,
    on: { click: () => { $('r-checks').value = [...inputLines('r-checks'), c].join('\n'); drawCheckSuggest(f); $('r-checks').focus(); } },
  }))));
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
  if ((s.install || []).length) notes.push(el('li', {}, `설치 제안: ${s.install.join(', ')} (설치는 아래에서 고른 것만 합니다)`, addInstallChip(s.install.join(', '))));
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
  if (f.suggest && !$('r-install').value.trim()) {
    parts.push(el('p', { class: 'help' }, `패키지 목록이 있습니다. 검사에 패키지가 필요하면 설치할 것에 ${f.suggest}을(를) 적으세요.`, addInstallChip(f.suggest)));
  }
  $('r-found').replaceChildren(...parts);
}

async function saveRepo(e) {
  e.preventDefault();
  $('repo-error').textContent = '';
  // 살펴본 뒤에 경로를 바꿨으면 다시 살펴보고, 사용자가 결과를 읽게 멈춘다.
  if (repoForm.checked !== $('r-path').value.trim()) {
    const f = await checkRepo();
    if (!f) return;
    if (f.keys || f.count || f.existing || f.settings) {
      $('repo-error').textContent = '저장소 검사 결과를 아래에서 확인한 뒤 저장(등록)을 한 번 더 누르세요.';
      $('r-found').scrollIntoView({ block: 'nearest' });
      return;
    }
  }
  const cls = document.querySelector('input[name="r-class"]:checked');
  if (!cls) { $('repo-error').textContent = '등급을 고르세요.'; return; }
  const clouds = checkedClouds();
  if (cls.value === 'private' && !clouds.length) { $('repo-error').textContent = '이 저장소의 코드를 보내도 되는 곳을 고르세요. 보내지 않으려면 아무 데도 보내지 않음을 고르세요.'; return; }
  const body = {
    path: $('r-path').value.trim(),
    class: cls.value,
    allow_private: cls.value === 'private' ? clouds.filter((x) => x !== 'none') : [],
    install: $('r-install').value.split(',').map((x) => x.trim()).filter(Boolean),
    tools: inputLines('r-tools'),
    check: inputLines('r-checks'),
    secret_globs: secretGlobsInput(),
    keys_ok: $('r-keys').checked,
    trust: repoForm.found && repoForm.found.settings && repoForm.found.settings.hash && !repoForm.found.settings.blocked && $('r-trust').checked ? repoForm.found.settings.hash : null,
  };
  $('repo-save').disabled = true;
  try {
    const r = await apiJson('POST', '/api/repo/save', body);
    toast(`저장했습니다: ${repoName(r.path)}`);
    state.etag = '';
    await poll();
    drawRepoList();
    if ((r.warnings || []).length) {
      editRepo(r.path);
      $('repo-error').textContent = `저장했습니다. 그런데 이대로면 검사가 실패할 수 있습니다. ${r.warnings.join(' ')}`;
    } else {
      resetRepoForm();
      $('repo-dialog').close();
    }
  } catch (err) {
    $('repo-error').textContent = err.message;
  } finally {
    $('repo-save').disabled = false;
  }
}

async function forgetRepo(path) {
  confirmDialog({
    title: '저장소 등록을 지울까요?',
    text: `${repoName(path)}의 등록을 지웁니다. 저장소 폴더와 작업 기록은 그대로 둡니다.`,
    ok: '지우기',
    destructive: true,
    run: async () => {
      try {
        await apiJson('POST', '/api/repo/forget', { path });
        toast('등록을 지웠습니다.');
        state.etag = '';
        await poll();
        drawRepoList();
        if ($('r-path').value.trim() === path) resetRepoForm();
        return true;
      } catch (e) {
        toast(e.message, true);
        return false;
      }
    },
  });
}

// ---- 실시간 상태 ----

// 연결이 끊긴 것으로 볼 때. 이때 보낸 말은 사라지므로 보내지 못하게 한다.
function connLost() {
  return state.denied || (state.failures || 0) >= LOST_AFTER;
}

function syncConnUi() {
  const c = $('conn');
  const bad = state.denied || !!state.failures;
  c.textContent = state.denied ? '접속 만료' : bad ? '연결 끊김 · 다시 연결하는 중' : '연결됨';
  c.className = bad ? 'conn bad' : 'conn ok';
  syncSendButton();
  renderTeamLive();
  renderTitle();
  // 보드가 통째로 끊긴 것은 위쪽 줄이 알린다. 여기에는 이 대화만 끊겼을 때 알린다.
  if (connLost() || (team.es && team.es.readyState === 1)) setTeamConn('');
}

// ---- 자리를 비운 사이의 소식 ----

const PAGE_OPENED = Date.now();
const TASK_NEWS = {
  awaiting_approval: ['승인 필요', '작업이 승인을 기다립니다'],
  interrupted: ['중단됨', '작업이 중단됐습니다'],
  failed: ['실패', '작업이 실패했습니다'],
  blocked: ['막힘', '작업이 막혔습니다'],
};

// 화면을 연 뒤에 상태가 바뀐 작업. 전부터 그 상태이던 것과 '더 보기'로 이제 보인 옛 작업은 뺀다.
function changedTasks(before, tasks, opened) {
  if (!before) return [];
  return tasks.filter((t) => TASK_NEWS[t.status] && (before.has(t.id) ? before.get(t.id) !== t.status : t.updated > opened));
}

function pageTitle(news, workingRepo) {
  if (news) return news;
  return workingRepo ? `● 작업 중 · ${repoName(workingRepo)}` : 'VeriDeck';
}

function renderTitle() {
  const work = !connLost() && state.data && (state.data.tasks.find((t) => t.status === 'running') || (state.data.chats || []).find(isAnswering));
  document.title = pageTitle(state.news, team.active && team.session && !connLost() ? team.session.repo : work && work.repo);
}

// 화면을 보고 있지 않을 때만 제목과 알림으로 알린다. 알림은 남이 볼 수 있으니 정해 둔 글과 저장소 이름만 넣는다.
function tellNews(title, text, repo) {
  if (!document.hidden) return;
  state.news = title;
  renderTitle();
  if (!notifyOn()) return;
  const n = new Notification('VeriDeck', { body: `${text} · ${repoName(repo)}` });
  n.onclick = () => { window.focus(); n.close(); };
}

function tellTaskNews(d) {
  const changed = changedTasks(state.taskStatus, d.tasks, PAGE_OPENED);
  state.taskStatus = new Map(d.tasks.map((t) => [t.id, t.status]));
  for (const t of changed) {
    const [word, text] = TASK_NEWS[t.status];
    const waiting = d.tasks.filter((x) => x.status === 'awaiting_approval').length;
    tellNews(t.status === 'awaiting_approval' ? `! ${word} (${waiting}) · VeriDeck` : `! ${word} · ${repoName(t.repo)}`, text, t.repo);
  }
}

function tellTurnNews(wasActive) {
  if (!wasActive || team.active || !team.session) return;
  tellTurnEnd(team.session);
}

function tellTurnEnd(chat) {
  const [title, text] = { error: ['! 오류', '팀 대화가 오류로 멈췄습니다'], stopped: ['! 중단됨', '팀 대화가 중단됐습니다'] }[chat.status]
    || ['✓ 끝남', '팀 답변이 끝났습니다'];
  tellNews(`${title} · ${repoName(chat.repo)}`, text, chat.repo);
}

function isAnswering(chat) {
  return !!chat && (chat.status === 'running' || chat.status === 'stopping');
}

// 앞서 답하고 있었는데 이제 아닌 채팅. 목록에서 사라졌으면 잘 끝난 것이다.
function endedChats(before, chats) {
  return (before || []).filter((c) => isAnswering(c) && !isAnswering(chats.find((x) => x.id === c.id)))
    .map((c) => chats.find((x) => x.id === c.id) || { ...c, status: 'idle' });
}

function tellChatNews(chats) {
  const before = team.chats;
  team.chats = chats;
  for (const c of endedChats(before, chats)) {
    const open = c.id === team.sessionId;
    // 지금 연 채팅의 알림은 그 채팅의 스트림이 보낸다.
    if (!open) tellTurnEnd(c);
    if (!document.hidden && !(open && team.activeView === 'team')) toast(`"${c.title || '새 대화'}" ${{ error: '대화가 오류로 멈췄습니다', stopped: '대화가 중단됐습니다' }[c.status] || '답변이 끝났습니다'}`, c.status === 'error');
  }
  const here = (list) => JSON.stringify((list || []).filter((c) => c.repo === team.repo));
  if (before && here(before) !== here(chats)) refreshTeamSessionList();
}

function notifyOn() {
  if (typeof Notification === 'undefined' || Notification.permission !== 'granted') return false;
  try { return localStorage.getItem('vd-notify') === 'on'; } catch (_) { return false; }
}

function renderNotifyButton() {
  const btn = $('notify-btn');
  btn.hidden = typeof Notification === 'undefined';
  btn.textContent = notifyOn() ? '알림 끄기' : '알림 켜기';
}

async function toggleNotify() {
  const next = notifyOn() ? 'off' : 'on';
  if (next === 'on' && await Notification.requestPermission() !== 'granted') {
    toast('브라우저가 알림을 막고 있습니다. 주소창 옆의 사이트 설정에서 알림을 허용하세요.', true);
    return;
  }
  try { localStorage.setItem('vd-notify', next); } catch (_) {}
  renderNotifyButton();
  toast(next === 'on' ? '다른 창을 보는 동안 끝나거나 승인이 필요하면 알립니다. 이 탭은 열어 두세요.' : '알림을 껐습니다.');
}

// 팀 대화를 보는 동안에도 엄격 검증 쪽에 할 일이 있는지 알 수 있게 한다.
function boardTabText(tasks) {
  const count = (status) => tasks.filter((t) => t.status === status && !t.gone).length;
  const [approve, look] = [count('awaiting_approval'), count('interrupted')];
  return `엄격 검증 보드${approve ? ` · 승인 ${approve}` : ''}${look ? ` · 확인 필요 ${look}` : ''}`;
}

// 다른 채팅이나 다른 저장소를 보고 있어도 몇 개가 답하고 있는지 알 수 있게 한다.
function teamTabText(chats) {
  const answering = chats.filter(isAnswering).length;
  const left = chats.filter((c) => c.has_unapplied_edits && !isAnswering(c)).length;
  return `팀 워크스페이스${answering ? ` · 답하는 중 ${answering}` : ''}${left ? ` · 미적용 ${left}` : ''}`;
}

// '+ 새 작업'으로 방금 시작한 작업. 시작 중에는 번호가 없어, 전에 없던 것 중 저장소와 제목이 같은 것을 찾는다.
function findStarted(d, wait) {
  const launch = d.launches.find((l) => l.n === wait.n);
  if (launch) wait.title = launch.title;
  return d.tasks.find((t) => !wait.known.has(t.id) && t.repo === wait.repo && (!wait.title || t.title === wait.title));
}

function selectStarted(d) {
  const wait = state.started;
  if (!wait) return;
  const found = findStarted(d, wait);
  const gone = d.launches.some((l) => l.n === wait.n && l.error != null) || state.selected !== wait.selected || Date.now() > wait.until;
  if (!found && !gone) return;
  state.started = null;
  if (found && !gone) select(found.id);
}

// 보드 상태를 새로 받을 때마다 하는 일. 물어서 받든 실시간으로 받든 같다.
async function onState(fresh) {
  if (fresh) state.data = fresh;
  if (state.failures >= LOST_AFTER) showBanner('');
  state.failures = 0;
  syncConnUi();
  tellTaskNews(state.data);
  setText($('tab-board'), boardTabText(state.data.tasks));
  const chats = state.data.chats || [];
  tellChatNews(chats);
  setText($('tab-team'), teamTabText(chats));
  selectStarted(state.data);
  renderBoard();
  syncTeamReposFromState();
  for (const r of state.data.repos) {
    const opt = [...$('team-repo').options].find((o) => o.value === r.path);
    if (opt) setText(opt, teamRepoText(r, chats));
  }
  await loadDetail(false);
}

async function poll() {
  if (state.denied) return;
  let res;
  try {
    const headers = state.etag ? { 'If-None-Match': state.etag } : {};
    res = await api('GET', `/api/state?limit=${state.fetchLimit}`, null, headers);
  } catch (e) {
    state.failures = (state.failures || 0) + 1;
    syncConnUi();
    if (state.denied) closeTeamStream();
    // 보드를 다시 열면 주소(포트)가 바뀌므로 이 화면으로는 다시 연결되지 않는다.
    else if (state.failures === LOST_AFTER) {
      showBanner('보드에 연결되지 않습니다. 보드가 닫혔다면 VeriDeck을 다시 실행해 새로 열린 화면을 쓰세요. 엄격 검증 작업은 보드와 상관없이 계속되지만, 팀 대화에서 하던 일은 멈췄을 수 있습니다.');
    }
    return;
  }
  if (!res.__notModified) state.etag = res.__etag || '';
  try {
    await onState(res.__notModified ? null : res.value);
  } catch (e) {
    console.error(e);
  }
}

async function logout() {
  try {
    await apiJson('POST', '/api/logout', {});
    forgetToken();
    state.denied = true;
    closeTeamStream();
    syncConnUi();
    if (sseSource) {
      sseSource.close();
      sseSource = null;
    }
    showBanner('로그아웃했습니다. 다시 열려면 VeriDeck을 다시 실행하세요.');
  } catch (e) {
    toast(e.message, true);
  }
}

let sseSource = null;
// 이 스트림에서 상태를 한 번이라도 받았는지. 받기 전에는 연결됐다고 보지 않고 직접 물어본다.
let sseLive = false;
function startSse() {
  if (state.denied || typeof EventSource === 'undefined' || sseSource) return;
  let es;
  try {
    es = new EventSource(streamUrl(`/api/events/stream?limit=${state.fetchLimit}`));
  } catch (_) {
    return;
  }
  sseSource = es;
  sseLive = false;
  es.addEventListener('state', async (ev) => {
    if (sseSource !== es) return;
    sseLive = true;
    try { await onState(JSON.parse(ev.data)); } catch (e) { console.error(e); }
  });
  es.onerror = () => {
    es.close();
    if (sseSource !== es) return;
    const was = sseLive;
    sseSource = null;
    sseLive = false;
    // 서버는 이 스트림을 가끔 스스로 닫는다. 바로 물어보아 정말 끊긴 것인지 확인한다.
    if (was && loopTimer) loop();
  };
}

let loopTimer = 0;
async function loop() {
  clearTimeout(loopTimer);
  loopTimer = 0;
  startSse();
  if (!sseLive) await poll();
  if (!state.denied) loopTimer = setTimeout(loop, sseLive ? POLL_MS * 3 : POLL_MS);
}

const THEMES = [['auto', '테마: 자동'], ['light', '테마: 라이트'], ['dark', '테마: 다크']];
function applyTheme(mode) {
  const m = THEMES.some(([k]) => k === mode) ? mode : 'auto';
  if (m === 'auto') delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = m;
  try { localStorage.setItem('vd-theme', m); } catch (_) {}
  const btn = $('theme-btn');
  if (btn) btn.textContent = THEMES.find(([k]) => k === m)[1];
}
function cycleTheme() {
  const cur = document.documentElement.dataset.theme || 'auto';
  const next = THEMES[(THEMES.findIndex(([k]) => k === cur) + 1) % THEMES.length][0];
  applyTheme(next);
}

// ---- 에이전트의 글(Markdown) ----
// 에이전트가 쓴 글은 믿지 않는다. 요소는 el()로만 만들고 글은 글자로만 넣으며, 모르는 표기는 적힌 그대로 둔다.
// 아주 긴 글이나 깊이 겹친 글로 화면이 멈추지 않게 길이와 깊이에 한도를 둔다.

const MD_MAX_CHARS = 60000;
const MD_MAX_DEPTH = 4;
const MD_MAX_SPAN = 1000;
const MD_MAX_COLS = 20;
const MD_LIST = /^[ \t]*(?:[-*+]|(\d{1,9})[.)])(?=[ \t])/;

function mdNodes(text) {
  const src = String(text || '').replace(/\r\n?/g, '\n');
  const out = mdBlocks(src.slice(0, MD_MAX_CHARS).split('\n'), 0);
  if (src.length > MD_MAX_CHARS) out.push(el('p', { text: src.slice(MD_MAX_CHARS) }));
  return out;
}

function mdIndent(line) {
  let n = 0;
  while (line[n] === ' ' || line[n] === '\t') n += 1;
  return n;
}

// 코드 묶음의 시작. 뒤에 긴 글이나 `가 더 있으면 한 줄에 쓴 코드이므로 시작으로 보지 않는다.
function mdFence(line) {
  const m = /^[ \t]*(`{3,}|~{3,})/.exec(line);
  const info = m ? line.slice(m[0].length).trim() : '';
  return m && info.length <= 60 && !info.includes('`') ? { mark: m[1], info } : null;
}

function mdHeading(line) {
  const m = /^ {0,3}(#{1,6})[ \t]/.exec(line);
  return m && { level: m[1].length, text: line.slice(m[0].length).trim() };
}

function mdRule(line) {
  const t = line.length <= 200 ? line.trim() : '';
  return /^(?:(?:- *){3,}|(?:\* *){3,}|(?:_ *){3,})$/.test(t);
}

function mdTableAt(lines, i) {
  if (!lines[i].includes('|') || i + 1 >= lines.length) return null;
  const marks = lines[i + 1];
  if (marks.length > 2000 || !marks.includes('|') || !/^[ \t|:-]+$/.test(marks)) return null;
  const cols = mdRow(marks);
  const head = mdRow(lines[i]);
  const ok = head.length === cols.length && cols.length <= MD_MAX_COLS && cols.every((c) => /^:?-+:?$/.test(c));
  return ok ? head : null;
}

// 표의 한 줄을 칸으로 나눈다. 코드(`a|b`) 안의 세로줄과 \| 는 칸을 나누지 않는다.
function mdRow(line) {
  const t = line.trim();
  const cells = [];
  let cell = '';
  let code = false;
  for (let i = t[0] === '|' ? 1 : 0; i < t.length; i += 1) {
    const c = t[i];
    if (c === '\\' && t[i + 1] === '|') { cell += '|'; i += 1; } else if (c === '|' && !code) { cells.push(cell.trim()); cell = ''; } else {
      if (c === '`') code = !code;
      cell += c;
    }
  }
  if (cell.trim()) cells.push(cell.trim());
  return cells;
}

function mdStartsBlock(lines, i) {
  const line = lines[i];
  return !!mdFence(line) || !!mdHeading(line) || mdRule(line) || /^ {0,3}>/.test(line) || MD_LIST.test(line) || !!mdTableAt(lines, i);
}

function mdBlocks(lines, depth) {
  const out = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) { i += 1; continue; }
    const fence = mdFence(line);
    if (fence) {
      const indent = mdIndent(line);
      const body = [];
      for (i += 1; i < lines.length; i += 1) {
        const end = mdFence(lines[i]);
        if (end && !end.info && end.mark.startsWith(fence.mark)) { i += 1; break; }
        body.push(lines[i].slice(Math.min(indent, mdIndent(lines[i]))));
      }
      out.push(mdCode(body.join('\n'), fence.info));
      continue;
    }
    const heading = mdHeading(line);
    if (heading) {
      // 화면 자체의 제목(h1·h2)보다 아래 단계로 둔다.
      out.push(el(`h${Math.min(6, heading.level + 2)}`, null, mdInline(heading.text)));
      i += 1;
      continue;
    }
    if (mdRule(line)) { out.push(el('hr')); i += 1; continue; }
    if (depth < MD_MAX_DEPTH && /^ {0,3}>/.test(line)) {
      const inner = [];
      for (; i < lines.length && /^ {0,3}>/.test(lines[i]); i += 1) inner.push(lines[i].replace(/^ {0,3}> ?/, ''));
      out.push(el('blockquote', null, mdBlocks(inner, depth + 1)));
      continue;
    }
    if (depth < MD_MAX_DEPTH && MD_LIST.test(line)) {
      const list = mdList(lines, i, depth);
      out.push(list.node);
      i = list.next;
      continue;
    }
    const head = mdTableAt(lines, i);
    if (head) {
      const rows = [];
      for (i += 2; i < lines.length && lines[i].trim() && lines[i].includes('|'); i += 1) {
        const cells = mdRow(lines[i]);
        // 칸이 더 많은 줄은 남는 것을 마지막 칸에 모아 글을 잃지 않는다.
        if (cells.length > head.length) cells.push(cells.splice(head.length - 1).join(' | '));
        rows.push(el('tr', null, head.map((_, n) => el('td', null, mdInline(cells[n] || '')))));
      }
      out.push(el('div', { class: 'md-table', tabindex: '0', role: 'group', 'aria-label': '표' }, el('table', null,
        el('thead', null, el('tr', null, head.map((c) => el('th', { scope: 'col' }, mdInline(c))))),
        el('tbody', null, rows),
      )));
      continue;
    }
    const para = [line];
    for (i += 1; i < lines.length && lines[i].trim() && (depth >= MD_MAX_DEPTH || !mdStartsBlock(lines, i)); i += 1) para.push(lines[i]);
    out.push(el('p', null, mdInline(para.join('\n'))));
  }
  return out;
}

function mdList(lines, start, depth) {
  const indent = mdIndent(lines[start]);
  const first = MD_LIST.exec(lines[start]);
  const ordered = first[1] !== undefined;
  const items = [];
  let i = start;
  while (i < lines.length) {
    const m = MD_LIST.exec(lines[i]);
    if (!m || (m[1] !== undefined) !== ordered || mdRule(lines[i]) || Math.abs(mdIndent(lines[i]) - indent) > 1) break;
    const offset = m[0].length + 1;
    const task = /^\[([ xX])\] /.exec(lines[i].slice(offset).trimStart());
    const text = lines[i].slice(offset).trimStart();
    const inner = [task ? `${task[1] === ' ' ? '☐' : '☑'} ${text.slice(4)}` : text];
    for (i += 1; i < lines.length; i += 1) {
      const line = lines[i];
      if (!line.trim()) {
        // 빈 줄 다음이 들여 쓴 글이면 아직 같은 항목이다.
        let next = i + 1;
        while (next < lines.length && !lines[next].trim()) next += 1;
        if (next < lines.length && mdIndent(lines[next]) > indent + 1) { inner.push(''); i = next - 1; continue; }
        i = next;
        break;
      }
      if (mdIndent(line) <= indent + 1 && mdStartsBlock(lines, i)) break;
      inner.push(line.slice(Math.min(offset, mdIndent(line))));
    }
    items.push(el('li', null, mdBlocks(inner, depth + 1)));
  }
  const from = ordered ? Number(first[1]) : 1;
  return { node: el(ordered ? 'ol' : 'ul', from !== 1 ? { start: from } : null, items), next: i };
}

function mdCode(code, info) {
  return el('div', { class: 'md-code' },
    el('div', { class: 'md-code-head' },
      el('span', { text: info }),
      el('button', { type: 'button', class: 'chip-btn', 'aria-label': '코드 복사', text: '복사', on: { click: () => copyText('코드', code) } }),
    ),
    el('pre', { tabindex: '0' }, el('code', { text: code })),
  );
}

// 한 문단 안의 `코드`, **굵게**, 링크. 닫는 표시가 가까이에 없으면 적힌 그대로 둔다.
function mdInline(text) {
  const out = [];
  let plain = '';
  const push = (node) => {
    if (plain) out.push(plain);
    plain = '';
    out.push(node);
  };
  let i = 0;
  while (i < text.length) {
    const c = text[i];
    if (c === '`') {
      let n = 1;
      while (text[i + n] === '`') n += 1;
      const mark = text.slice(i, i + n);
      const end = n > MD_MAX_SPAN ? -1 : text.slice(i + n, i + n + MD_MAX_SPAN).indexOf(mark);
      if (end > 0) {
        push(el('code', { text: text.slice(i + n, i + n + end) }));
        i += n + end + n;
      } else {
        plain += mark;
        i += n;
      }
      continue;
    }
    if (c === '*' && text[i + 1] === '*') {
      const end = text.slice(i + 2, i + 2 + MD_MAX_SPAN).indexOf('**');
      const inner = end > 0 ? text.slice(i + 2, i + 2 + end) : '';
      if (inner && inner === inner.trim()) {
        push(el('strong', null, mdInline(inner)));
        i += end + 4;
      } else {
        plain += '**';
        i += 2;
      }
      continue;
    }
    if (c === '[') {
      const m = /^\[([^\[\]\n]{1,300})\]\(([^\s()]{1,1000})\)/.exec(text.slice(i, i + MD_MAX_SPAN + 310));
      const link = m && mdLink(m[2]);
      if (link) {
        // 글과 실제 주소가 다를 수 있으니 주소를 함께 보여 준다.
        if (m[1] !== m[2]) plain += `${m[1]} (`;
        push(link);
        if (m[1] !== m[2]) plain += ')';
        i += m[0].length;
        continue;
      }
    }
    if (c === 'h' && text.startsWith('http', i)) {
      const m = /^https?:\/\/[!#-;=?-Z_a-z~%]{1,1000}/.exec(text.slice(i, i + MD_MAX_SPAN + 8));
      const url = m && m[0].replace(/[.,;:!?)*]{1,9}$/, '');
      const link = url && mdLink(url);
      if (link) {
        push(link);
        i += url.length;
        continue;
      }
    }
    plain += c;
    i += 1;
  }
  if (plain) out.push(plain);
  return out;
}

function mdLink(address) {
  if (!/^https?:\/\/[!-~]+$/i.test(address)) return null;
  try {
    if (!['http:', 'https:'].includes(new URL(address).protocol)) return null;
  } catch (_) {
    return null;
  }
  return el('a', { href: address, target: '_blank', rel: 'noopener noreferrer', text: address });
}

// ---- 팀 워크스페이스 ----

const TEAM_PROVIDERS = ['claude', 'local', 'gemini', 'codex'];
const TEAM_LABELS = { claude: 'Claude', local: '로컬', gemini: 'Gemini', codex: 'Codex' };
const PANE_RING_MAX = 32768;
const TOOL_RING_MAX = 30;
const DIFF_PREVIEW_LIMIT = 400;
const TEAM_STATUS_TEXT = {
  idle: ['대기', ''],
  running: ['실행 중', 'info'],
  stopping: ['중단 중', 'warn'],
  thinking: ['생각 중', 'info'],
  waiting: ['동료 기다리는 중', 'info'],
  done: ['완료', 'pass'],
  stopped: ['중단됨', 'warn'],
  degraded: ['빠짐', 'warn'],
  error: ['오류', 'fail'],
};

const team = {
  activeView: 'team',
  repo: '',
  reposSig: '',
  sessionId: null,
  session: null,
  sessions: [],
  chats: null,
  health: [],
  headDrifted: false,
  planMd: '',
  planShown: '',
  panes: new Map(),
  paneUi: new Map(),
  messages: [],
  msgIds: new Set(),
  diffCard: null,
  diffExpanded: false,
  diffViewMode: 'unified',
  diffBoxOpen: true,
  reviewComments: [],
  reviewCommentSeq: 1,
  commentDraft: null,
  commentShelf: new Map(),
  commentComposing: false,
  diffCardWaiting: false,
  sendingComments: false,
  cardBusy: false,
  selectedAgents: new Set(),
  explicitToggled: false,
  models: {},
  modelsSig: '',
  mode: 'auto',
  focusPath: '',
  active: false,
  sending: false,
  statusSeq: 0,
  es: null,
  reconnectTimer: 0,
  reconnectAttempt: 0,
  timelinePinned: true,
  emptySig: '',
  focusPrefix: '',
  barSig: '',
  shownId: null,
  tail: null,
  liveUi: new Map(),
  liveTimer: 0,
  retrySig: 'null',
  cardSig: '',
  composing: false,
  sessionReqSeq: 0,
  listReqSeq: 0,
};

function appendRingTail(prev, delta, maxChars) {
  const combined = (prev || '') + (delta || '');
  if (combined.length <= maxChars) return combined;
  let cut = combined.length - maxChars;
  const code = combined.charCodeAt(cut);
  if (code >= 0xdc00 && code <= 0xdfff && cut + 1 < combined.length) cut += 1;
  return combined.slice(cut);
}

function isNearBottom(node) {
  return !node || node.scrollHeight - node.scrollTop - node.clientHeight < 48;
}

function formatTokens(n) {
  const v = Math.max(0, Number(n) || 0);
  if (v >= 9950) return `${(v / 10000).toFixed(1)}만 토큰`;
  if (v >= 1000) return `${(v / 1000).toFixed(1)}천 토큰`;
  return `${v} 토큰`;
}

function formatElapsed(ms) {
  const s = Math.round((Number(ms) || 0) / 1000);
  return s < 60 ? `${s}초` : `${Math.floor(s / 60)}분 ${s % 60}초`;
}

const PANE_WORKING = ['thinking', 'running'];

function setText(node, text) {
  if (node.textContent !== text) node.textContent = text;
}

function minSec(ms) {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

// 예: 'Codex가 Gemini에게 답하는 중 · 0:42'
function liveTitle(pane, now) {
  const to = pane.target && pane.target !== pane.agent ? ` ${agentName(pane.target)}에게` : '';
  const doing = pane.status === 'running' ? ' 파일을 고치는 중' : ' 답하는 중';
  const took = pane.started_at > 0 ? ` · ${minSec(now - pane.started_at)}` : '';
  return withSubject(pane.agent) + to + doing + took;
}

// 지금 쓰고 있는 글의 끝부분. 아직 글이 없으면 무엇을 하는지 보여 준다.
function liveText(pane) {
  const tail = String(pane.stream || '').slice(-600).trim();
  if (tail) return tail.split('\n').slice(-3).join('\n').slice(-280);
  const tool = (pane.tools || []).at(-1);
  if (tool) return toolLabel(tool);
  return paneSummary(pane);
}

// 'completed'처럼 프로그램이 남긴 상태 표시는 읽을 말이 아니므로 보이지 않는다.
function paneSummary(pane) {
  return /^[a-z_]*$/i.test(pane.summary || '') ? '' : pane.summary;
}

function paneEmptyText(status) {
  if (status === 'idle' || !status) return '아직 부르지 않음';
  return PANE_WORKING.includes(status) ? '답을 준비하는 중…' : '받은 글이 없습니다';
}

function paneUsageText(pane, now) {
  const took = PANE_WORKING.includes(pane.status) && pane.started_at > 0 ? now - pane.started_at : pane.elapsed_ms;
  if (!took && !pane.tokens && !pane.tokens_total) return '';
  const total = pane.tokens_total > pane.tokens ? ` · 모두 ${formatTokens(pane.tokens_total)}` : '';
  return `${formatTokens(pane.tokens)} · ${formatElapsed(took)}${total}`;
}

function teamStatusBadge(status) {
  return TEAM_STATUS_TEXT[status] || [status || '대기', ''];
}

function shortProviderReason(item) {
  if (!item) return '상태 미확인';
  if (item.degraded) {
    const r = String(item.reason || '');
    if (r.includes('로그인') || r.toLowerCase().includes('auth')) return '로그인 필요';
    if (r.includes('한도') || r.toLowerCase().includes('quota')) return '한도 소진';
    return r ? r.slice(0, 24) : '잠시 쉬는 중';
  }
  const r = String(item.reason || '');
  if (r.includes('기밀')) return '기밀 차단';
  if (r.includes('로그인') || r.toLowerCase().includes('auth')) return '로그인 필요';
  if (r.includes('로컬 모델 서버를 찾지') || r.includes('연결하지 못')) return '실행 안 됨';
  if (r.includes('모델이 없')) return '모델 없음';
  if (r.includes('미설치') || r.includes('찾을 수 없') || r.toLowerCase().includes('not found')) return '설치 안 됨';
  if (!item.enabled) return '꺼짐';
  if (r.includes('허용')) return '허용 안 함';
  return r ? r.slice(0, 24) : '사용 불가';
}

function healthyProviders() {
  return team.health.filter((h) => h.enabled && h.healthy && !h.degraded).map((h) => h.provider);
}

// 고른 에이전트 중 지금 쓸 수 있는 것. 직접 고른 적이 없으면 쓸 수 있는 것을 모두 쓴다.
function usableChosenAgents() {
  const ok = healthyProviders();
  return team.explicitToggled ? ok.filter((p) => team.selectedAgents.has(p)) : ok;
}

// 고른 에이전트를 하나도 쓸 수 없어도 고르지 않은 곳으로 바꿔 보내지 않는다. 쓸 수 없는 이유는 서버가 알려 준다.
function selectedHealthyAgents() {
  const usable = usableChosenAgents();
  return usable.length || !team.explicitToggled ? usable : [...team.selectedAgents];
}

// 고른 에이전트에 따로 적은 모델. 비워 두면 그 에이전트의 기본 모델을 쓴다.
function teamModels() {
  return Object.fromEntries(selectedHealthyAgents().filter((p) => team.models[p]).map((p) => [p, team.models[p]]));
}

function renderTeamModels() {
  const agents = usableChosenAgents();
  const used = Object.entries(teamModels()).map(([p, m]) => `${TEAM_LABELS[p] || p} ${m}`);
  $('team-models').hidden = !agents.length;
  $('team-models-summary').textContent = `모델 · ${used.join(', ') || '기본'}`;
  // 적는 중에 칸을 새로 만들면 커서를 잃으므로, 에이전트나 대화가 바뀔 때만 다시 그린다.
  const sig = `${team.sessionId}:${agents.join()}`;
  if (sig === team.modelsSig) return;
  team.modelsSig = sig;
  $('team-models-fields').replaceChildren(...agents.map((p) => {
    const input = el('input', {
      type: 'text', autocomplete: 'off', spellcheck: 'false', placeholder: '기본 모델',
      on: { input: (e) => { team.models[p] = e.target.value.trim(); renderTeamProviders(); } },
    });
    input.value = team.models[p] || '';
    return el('label', {}, TEAM_LABELS[p] || p, input);
  }));
}

function renderTeamTokens() {
  const total = [...team.panes.values()].reduce((sum, p) => sum + (Number(p.tokens_total) || 0), 0);
  const box = $('team-tokens');
  box.hidden = !total;
  box.textContent = `이 대화에서 쓴 양: ${formatTokens(total)}`;
}

function adoptTeamAgents(meta) {
  const agents = (meta && meta.agents) || [];
  team.selectedAgents = new Set(agents);
  team.explicitToggled = agents.length > 0;
}

function switchView(view) {
  const next = view === 'board' ? 'board' : 'team';
  team.activeView = next;
  const isTeam = next === 'team';
  $('tab-team').setAttribute('aria-selected', isTeam ? 'true' : 'false');
  $('tab-team').tabIndex = isTeam ? 0 : -1;
  $('tab-board').setAttribute('aria-selected', isTeam ? 'false' : 'true');
  $('tab-board').tabIndex = isTeam ? -1 : 0;
  $('view-team').hidden = !isTeam;
  $('view-board').hidden = isTeam;
  try { localStorage.setItem('vd-view', next); } catch (_) {}
  if (isTeam && state.data) syncTeamReposFromState();
}

function closeTeamStream() {
  clearTimeout(team.reconnectTimer);
  team.reconnectTimer = 0;
  if (team.es) {
    team.es.close();
    team.es = null;
  }
}

// 이 대화의 연결에 문제가 있을 때만 보인다. 빈 글이면 숨긴다.
function setTeamConn(text) {
  const c = $('team-conn');
  c.textContent = text;
  c.className = 'conn bad';
  c.hidden = !text;
}

function teamRepoText(r, chats) {
  const answering = chats.filter((c) => c.repo === r.path && isAnswering(c)).length;
  return `${repoName(r.path)} (${CLASS_NAME[r.class] || r.class})${answering ? ` · 답하는 중 ${answering}` : ''}`;
}

function syncTeamReposFromState() {
  const repos = (state.data && state.data.repos) || [];
  const sig = JSON.stringify(repos.map((r) => [
    r.path,
    r.class,
    !!r.claude,
    Array.isArray(r.allow_private) ? [...r.allow_private].sort() : [],
  ]));
  if (sig === team.reposSig) return;
  team.reposSig = sig;
  const sel = $('team-repo');
  if (!sel) return;
  $('team-controls').hidden = !repos.length;
  if (!repos.length) {
    team.repo = '';
    team.sessionId = null;
    team.session = null;
    team.sessions = [];
    team.health = [];
    team.headDrifted = false;
    team.planMd = '';
    team.diffCard = null;
    clearTeamReviewComments();
    team.panes.clear();
    team.paneUi.clear();
    team.messages = [];
    team.msgIds.clear();
    closeTeamStream();
    sel.replaceChildren(el('option', { value: '', text: '등록된 저장소 없음' }));
    renderTeamProviders();
    renderTeamSessionSelect();
    renderTeamHeaderState();
    renderTeamPlan('');
    renderTeamDiffCard();
    renderAllTeamPanes();
    renderTeamTimeline(true);
    return;
  }
  const opts = repos.map((r) => el('option', { value: r.path, text: teamRepoText(r, state.data.chats || []) }));
  sel.replaceChildren(...opts);
  const stillThere = repos.some((r) => r.path === team.repo);
  if (!stillThere) {
    team.repo = repos[0].path;
    team.sessionId = null;
    team.explicitToggled = false;
  }
  sel.value = team.repo;
  loadTeamSessions(team.repo, team.sessionId);
}

// 목록의 상태만 새로 읽는다. 지금 연 대화는 바꾸지 않는다.
async function refreshTeamSessionList() {
  const [repo, seq] = [team.repo, team.listReqSeq];
  if (!repo || state.denied) return;
  try {
    const res = await apiJson('GET', `/api/team/sessions?repo=${encodeURIComponent(repo)}`);
    if (seq !== team.listReqSeq || team.repo !== repo || !Array.isArray(res.sessions)) return;
    // 읽는 사이에 새로 만든 대화는 아직 없을 수 있다.
    const open = team.sessions.find((s) => s.id === team.sessionId);
    team.sessions = open && !res.sessions.some((s) => s.id === open.id) ? [open, ...res.sessions] : res.sessions;
    renderTeamSessionSelect();
  } catch (_) {}
}

async function loadTeamSessions(repo, preferredId) {
  if (!repo || state.denied) return;
  const seq = ++team.listReqSeq;
  try {
    const res = await apiJson('GET', `/api/team/sessions?repo=${encodeURIComponent(repo)}`);
    if (seq !== team.listReqSeq || team.repo !== repo) return;
    team.sessions = Array.isArray(res.sessions) ? res.sessions : [];
    team.health = Array.isArray(res.health) ? res.health : [];
    renderTeamProviders();
    renderTeamSessionSelect();
    const targetId = preferredId && team.sessions.some((s) => s.id === preferredId)
      ? preferredId
      : team.sessions.length ? team.sessions[0].id : null;
    if (targetId && targetId !== team.sessionId) {
      await selectTeamSession(targetId);
    } else if (!targetId) {
      closeTeamStream();
      team.sessionId = null;
      team.session = null;
      team.headDrifted = false;
      team.active = false;
      team.planMd = '';
      team.diffCard = null;
      clearTeamReviewComments();
      team.panes.clear();
      team.paneUi.clear();
      team.messages = [];
      team.msgIds.clear();
      setTeamConn('');
      renderTeamHeaderState();
      renderTeamPlan('');
      renderTeamDiffCard();
      renderAllTeamPanes();
      renderTeamTimeline(true);
    } else {
      renderTeamSessionSelect();
      if (!team.panes.size) renderAllTeamPanes();
    }
  } catch (e) {
    if (seq === team.listReqSeq) toast(`에이전트와 대화 목록을 읽지 못했습니다: ${e.message}`, true);
  }
}

// 쓸 수 없는 에이전트를 쓰게 하려면 무엇을 해야 하는지.
function providerFix(h, repo) {
  const reason = String(h.reason || '');
  const cloud = h.provider !== 'local';
  if (cloud && ((repo && repo.class === 'secret') || reason.includes('기밀'))) return 'secret';
  if (!h.enabled) return 'enable';
  const refused = repo && repo.class === 'private' && !(repo.allow_private || []).includes(h.provider);
  if (cloud && (refused || reason.includes('허용하지 않'))) return 'allow';
  return h.degraded && shortProviderReason(h) === '한도 소진' ? 'wait' : 'doctor';
}

function openProviderFix(h, fix) {
  if (fix === 'enable') {
    if (h.provider === 'local') openLocalDialog();
    else openProviderDialog(h.provider);
  } else if (fix === 'allow') openRepos(team.repo);
  else if (fix === 'doctor') openDoctor();
  else toast(providerFixText(h, fix), true);
}

function providerFixText(h, fix) {
  const label = TEAM_LABELS[h.provider] || h.provider;
  if (fix === 'secret') return '기밀 저장소의 코드는 클라우드로 보내지 않습니다. 로컬 모델만 쓸 수 있습니다.';
  if (fix === 'enable') return `${label}이(가) 꺼져 있습니다. 누르면 켜는 창을 엽니다.`;
  if (fix === 'allow') return `이 저장소의 코드를 ${label}에 보내도록 허용하지 않았습니다. 누르면 저장소 설정을 엽니다.`;
  if (fix === 'doctor') return `${h.reason || '지금 쓸 수 없습니다.'}\n누르면 환경 점검을 엽니다.`;
  return h.reason || '지금 쓸 수 없습니다.';
}

function teamRepoEntry() {
  return ((state.data && state.data.repos) || []).find((r) => r.path === team.repo);
}

// 켜기·허용·로그인을 바꾼 뒤 에이전트 상태를 다시 읽는다.
function reloadTeamHealth() {
  if (team.repo) {
    loadTeamSessions(team.repo, team.sessionId);
    return;
  }
  team.reposSig = '';
  if (state.data) syncTeamReposFromState();
}

function renderTeamProviders() {
  const box = $('team-providers');
  if (!box) return;
  renderTeamModels();
  renderMentions();
  renderTeamEmpty();
  if (!team.health.length) {
    box.replaceChildren();
    return;
  }
  const byName = new Map(team.health.map((h) => [h.provider, h]));
  const chosen = usableChosenAgents();
  const repo = teamRepoEntry();
  const items = TEAM_PROVIDERS.map((p) => {
    const h = byName.get(p) || { provider: p, enabled: false, healthy: false, degraded: false, reason: '상태 미확인' };
    const usable = h.enabled && h.healthy && !h.degraded;
    const selected = chosen.includes(p);
    const dot = selected ? '●' : usable ? '◐' : '○';
    const fix = usable ? '' : providerFix(h, repo);
    const model = selected && team.models[p] ? ` (${team.models[p]})` : '';
    const label = usable ? `${dot} ${TEAM_LABELS[p] || p}${model}` : `${dot} ${TEAM_LABELS[p] || p} · ${shortProviderReason(h)}`;
    const cls = ['prov-pill', `p-${p}`];
    if (usable) cls.push('healthy');
    if (selected) cls.push('selected');
    if (h.degraded) cls.push('degraded');
    if (!h.enabled) cls.push('off');
    return el('button', {
      type: 'button',
      class: cls.join(' '),
      'data-key': `team-prov:${p}`,
      'aria-pressed': selected ? 'true' : 'false',
      title: usable ? `${TEAM_LABELS[p] || p}${model}: ${selected ? '부름' : '쉼'} · 누르면 바꿉니다` : providerFixText(h, fix),
      text: label,
      on: {
        click: () => {
          if (!usable) {
            openProviderFix(h, fix);
            return;
          }
          if (selected && chosen.length <= 1) {
            toast('에이전트가 하나는 있어야 합니다.');
            return;
          }
          team.selectedAgents = new Set(selected ? chosen.filter((x) => x !== p) : [...chosen, p]);
          team.explicitToggled = true;
          renderTeamProviders();
        },
      },
    });
  });
  if (!chosen.length && healthyProviders().length) {
    items.push(el('span', { class: 'prov-note', role: 'status', text: '이 대화에서 쓰던 에이전트를 지금 쓸 수 없습니다. 다른 에이전트를 골라 주세요.' }));
  }
  keepFocus(() => box.replaceChildren(...items));
}

// 이 대화에서 지금 답할 수 있는 에이전트만 부르는 단추를 둔다.
function renderMentions() {
  const agents = usableChosenAgents();
  const box = $('team-mentions');
  if (box.dataset.agents === agents.join()) return;
  box.dataset.agents = agents.join();
  keepFocus(() => box.replaceChildren(...agents.map((p) => el('button', {
    type: 'button', class: 'mention-chip', 'data-key': `mention:${p}`, text: `@${p}`, 'aria-label': `${TEAM_LABELS[p] || p} 부르기 (@${p})`,
    on: { click: () => insertMention(p) },
  }))));
}

// 제목이 아직 목록에 없으면 열어 둔 대화의 첫 질문을 쓴다.
function sessionTitle(s) {
  if (s.title) return s.title;
  if (s.id !== team.sessionId) return '새 대화';
  const own = team.session && team.session.id === s.id && team.session.meta && team.session.meta.title;
  if (own) return own;
  const first = team.messages.find((m) => m.sender === 'user' && m.body && m.body.trim());
  return first ? [...first.body.trim().split('\n')[0]].slice(0, 40).join('') : '새 대화';
}

// 지금 연 대화는 찾는 말과 맞지 않아도 남긴다. 빠지면 엉뚱한 대화가 골라진 것처럼 보인다.
function filterSessions(sessions, q, openId, titleOf) {
  const want = q.trim().toLowerCase();
  return want ? sessions.filter((s) => s.id === openId || titleOf(s).toLowerCase().includes(want)) : sessions;
}

const SESSION_FILTER_MIN = 10;
function renderTeamSessionSelect() {
  const sel = $('team-session');
  if (!sel) return;
  const open = team.sessions.some((s) => s.id === team.sessionId);
  $('team-rename').disabled = !open;
  $('team-delete').disabled = !open;
  const box = $('team-session-q');
  box.hidden = team.sessions.length <= SESSION_FILTER_MIN;
  if (box.hidden) box.value = '';
  if (!team.sessions.length) {
    sel.replaceChildren(el('option', { value: '', text: '저장된 대화 없음' }));
    sel.value = '';
    return;
  }
  const opts = filterSessions(team.sessions, box.value, team.sessionId, sessionTitle).map((s) => {
    const mark = s.has_unapplied_edits ? ' • 반영 전' : '';
    return el('option', { value: s.id, text: `${sessionTitle(s)} · ${teamStatusBadge(s.status)[0]}${mark} · ${ago(s.updated)}` });
  });
  sel.replaceChildren(...opts);
  if (open) sel.value = team.sessionId;
}

function openTeamRename() {
  const s = team.sessions.find((x) => x.id === team.sessionId);
  if (!s) return;
  $('rename-title').value = sessionTitle(s) === '새 대화' ? '' : sessionTitle(s);
  $('rename-dialog').showModal();
  $('rename-title').select();
}

async function submitTeamRename(e) {
  e.preventDefault();
  const title = $('rename-title').value.trim();
  if (!title) return;
  $('rename-dialog').close();
  if (await postTeamCard('rename', { title })) toast('대화 이름을 바꿨습니다');
}

function confirmTeamDelete(force) {
  const s = team.sessions.find((x) => x.id === team.sessionId);
  if (!s) return;
  const dlg = $('confirm-dialog');
  confirmDialog({
    title: force ? '반영하지 않은 변경도 함께 지울까요?' : '대화를 지울까요?',
    text: force
      ? `"${sessionTitle(s)}"에는 아직 반영하지 않은 변경이 있습니다. 지우면 그 변경도 사라지고 되돌릴 수 없습니다.`
      : `"${sessionTitle(s)}"의 대화와 작업용 사본을 지웁니다. 되돌릴 수 없습니다. 내 폴더에 반영한 파일과 저장한 브랜치는 그대로 남습니다.`,
    ok: force ? '변경까지 지우기' : '대화 지우기',
    destructive: true,
    run: async () => {
      try {
        await apiJson('POST', `/api/team/session/${encodeURIComponent(s.id)}/delete`, { force: !!force });
      } catch (e) {
        dlg.close();
        await refreshTeamSessionQuiet(s.id);
        const unapplied = team.sessionId === s.id && !team.active && team.session && team.session.meta && team.session.meta.has_unapplied_edits;
        if (!force && unapplied) confirmTeamDelete(true);
        else toast(e.message, true);
        return false;
      }
      toast('대화를 지웠습니다');
      team.sessions = team.sessions.filter((x) => x.id !== s.id);
      if (team.sessionId === s.id) {
        closeTeamStream();
        team.sessionId = null;
        team.session = null;
      }
      loadTeamSessions(team.repo, team.sessionId);
      return true;
    },
  });
}

function renderTeamHeaderState() {
  const drift = $('team-drift');
  if (drift) drift.hidden = !team.headDrifted;
  const statusVal = team.session ? team.session.status : 'idle';
  const [label, cls] = teamStatusBadge(team.active && statusVal === 'idle' ? 'running' : statusVal);
  const badge = $('team-status');
  if (badge) {
    badge.textContent = label;
    badge.className = cls ? `badge ${cls}` : 'badge';
    // 일하는 중인 것은 대화 끝의 말풍선과 중단 단추가 보여 주므로, 멈추거나 실패했을 때만 적는다.
    badge.hidden = !['warn', 'fail'].includes(cls);
  }
  const stopBtn = $('team-stop');
  if (!team.active && document.activeElement === stopBtn) $('team-input').focus();
  stopBtn.hidden = !team.sessionId || !team.active;
  stopBtn.disabled = statusVal === 'stopping';
  renderTeamLive();
  renderTeamRetry();
  renderTitle();
  renderTeamTokens();
}

// 첫 질문을 보내기까지 남은 일. 쓸 수 있는 에이전트가 생기면 더 보이지 않는다.
function teamStartSteps(data, health, repo) {
  const repos = (data && data.repos) || [];
  const on = TEAM_PROVIDERS.filter((p) => data && data[p]);
  const allowed = health.some((h) => h.enabled && !['secret', 'allow'].includes(providerFix(h, repo)));
  // 기밀 저장소에서는 클라우드 에이전트를 켠 것이 소용없다. 등급을 낮추게 이끌지 않고 로컬 모델을 켜게 한다.
  const secret = health.some((h) => providerFix(h, repo) === 'secret');
  const done = { repo: repos.length > 0, enable: secret ? on.includes('local') : on.length > 0, allow: repos.length > 0 && allowed };
  return { on, secret, ...done, next: ['repo', 'enable', 'allow'].find((k) => !done[k]) || 'check' };
}

function teamStartNode() {
  const st = teamStartSteps(state.data, team.health, teamRepoEntry());
  const step = (key, title, desc, ...buttons) => el('li', { class: st.next === key ? 'now' : null, 'aria-current': st.next === key ? 'step' : null },
    el('strong', { text: title }), st[key] ? el('span', { class: 'badge pass', text: '끝남' }) : null,
    el('span', { class: 'help', text: desc }), el('div', { class: 'start-buttons' }, ...buttons));
  const main = (key) => (st.next === key ? 'primary' : null);
  const enable = TEAM_PROVIDERS.filter((p) => !st.secret || p === 'local').map((p) => el('button', {
    type: 'button', class: main('enable'), 'data-key': `start:${p}`, disabled: st.on.includes(p), text: `${TEAM_LABELS[p]} ${st.on.includes(p) ? '켜짐' : '켜기'}`,
    on: { click: () => openProviderFix({ provider: p }, 'enable') },
  }));
  return el('section', { class: 'team-start', 'aria-label': '시작 안내' },
    el('h2', { text: 'VeriDeck 시작하기' }),
    el('p', { text: '이 PC에 설치한 AI 에이전트에게 코드에 대해 묻고 고칠 일을 맡기는 곳입니다. 에이전트는 사본에서만 일하고, 바뀐 내용은 직접 확인하고 누르기 전까지 내 폴더에 들어가지 않습니다.' }),
    el('ol', { class: 'steps' },
      step('repo', '저장소 등록', '에이전트와 함께 볼 코드 폴더를 고르고, 코드를 어디까지 보내도 되는지 정합니다.',
        el('button', { type: 'button', class: main('repo'), 'data-key': 'start:repo', text: st.repo ? '저장소 보기' : '저장소 등록', on: { click: () => openRepos() } })),
      step('enable', '에이전트 켜기', st.secret
        ? '기밀 저장소라 이 PC에서 도는 로컬 모델만 쓸 수 있습니다. 코드를 밖으로 보내지 않습니다.'
        : '이미 쓰고 있는 것 하나만 켜도 됩니다. 로컬은 이 PC에서 도는 모델입니다.', enable),
      // 등록할 때 이미 허용했으면 따로 할 일이 없으므로, 빠졌을 때만 보인다.
      st.next === 'allow' ? step('allow', '이 저장소의 코드를 보낼 곳 허용', '켠 에이전트에게 이 저장소의 코드를 보내도 된다고 정하지 않았습니다.',
        el('button', { type: 'button', class: main('allow'), 'data-key': 'start:allow', text: '저장소 설정', on: { click: () => openRepos(team.repo) } })) : null,
      st.next === 'check' ? step('check', '에이전트 준비', '켠 에이전트가 아직 답할 수 없습니다. 설치했는지, 로그인했는지 환경 점검에서 확인하세요.',
        el('button', { type: 'button', class: main('check'), 'data-key': 'start:doctor', text: '환경 점검', on: { click: openDoctor } })) : null,
      step('ask', '질문 보내기', '위를 마치면 아래 칸에 궁금한 것이나 고칠 일을 적어 보냅니다.'),
    ));
}

const TEAM_EXAMPLES = [
  '이 저장소가 무엇을 하는 코드인지 쉽게 설명해줘',
  '지금 가장 먼저 고치면 좋을 점 세 가지를 알려줘',
  '잘못 동작하는 곳을 하나 찾아 고치고, 무엇이 달라졌는지 알려줘',
];

function teamExamplesNode() {
  return el('section', { class: 'team-start', 'aria-label': '예시 요청' },
    el('h2', { text: '무엇을 도와드릴까요?' }),
    el('p', { text: '궁금한 것이나 고칠 일을 아래 칸에 평소 말하듯 적으세요. 예시를 누르면 칸에 채워지고, 고쳐서 보낼 수 있습니다.' }),
    el('div', { class: 'start-examples' }, TEAM_EXAMPLES.map((text, i) => el('button', {
      type: 'button', 'data-key': `example:${i}`, text,
      on: { click: () => fillExample(text) },
    }))));
}

// 이미 적던 글은 덮지 않는다. 다른 예시로 바꾸는 것은 괜찮다.
function fillExample(text) {
  const input = $('team-input');
  const typed = input.value.trim();
  if (typed && !TEAM_EXAMPLES.includes(typed)) toast('적던 글이 있어 예시를 채우지 않았습니다. 예시를 쓰려면 먼저 칸을 비우세요.');
  else input.value = text;
  input.focus();
}

// 빈 대화에 보일 것. 준비가 덜 됐으면 할 일을, 다 됐으면 예시를 보인다.
function renderTeamEmpty() {
  if (team.messages.length) return;
  const box = $('team-timeline');
  const ready = healthyProviders().length > 0;
  const sig = JSON.stringify(ready || [teamStartSteps(state.data, team.health, teamRepoEntry())]);
  if (box.querySelector('.team-start') && team.emptySig === sig) return;
  team.emptySig = sig;
  keepFocus(() => box.replaceChildren(ready ? teamExamplesNode() : teamStartNode(), teamTail().root));
}

async function createTeamSession(quiet) {
  if (!team.repo) {
    toast('먼저 저장소를 등록하고 선택하세요.', true);
    openRepos();
    return null;
  }
  const agents = usableChosenAgents();
  const payload = { repo: team.repo };
  if (agents.length) payload.agents = agents;
  const btn = $('team-new');
  if (btn) btn.disabled = true;
  try {
    const view = await apiJson('POST', '/api/team/sessions', payload);
    const sid = view.session && view.session.id;
    if (!sid) throw new Error('새 대화를 열지 못했습니다. 다시 시도하세요.');
    const reused = team.sessions.some((s) => s.id === sid);
    team.sessions = [
      {
        id: sid,
        title: (view.session.meta && view.session.meta.title) || '',
        repo: view.session.repo,
        class: view.session.class,
        mode: view.session.mode,
        status: view.session.status,
        moderator: view.session.moderator,
        agents: (view.session.meta && view.session.meta.agents) || agents,
        has_unapplied_edits: !!(view.session.meta && view.session.meta.has_unapplied_edits),
        created: view.session.created,
        updated: view.session.updated,
      },
      ...team.sessions.filter((s) => s.id !== sid),
    ];
    if (!agents.length) adoptTeamAgents(view.session.meta);
    if (Array.isArray(view.health)) {
      team.health = view.health;
      renderTeamProviders();
    }
    closeTeamStream();
    swapTeamReviewComments(sid);
    team.sessionId = sid;
    team.focusPath = '';
    renderFocusChip();
    team.diffExpanded = false;
    team.diffBoxOpen = true;
    team.paneUi.clear();
    applyTeamSnapshot(view);
    renderTeamSessionSelect();
    openTeamStream(sid);
    if (!quiet) toast(reused ? '아직 비어 있는 대화를 열었습니다.' : '새 대화를 만들었습니다.');
    return view;
  } catch (e) {
    toast(e.message, true);
    return null;
  } finally {
    if (btn) btn.disabled = false;
  }
}

async function selectTeamSession(id) {
  closeTeamStream();
  swapTeamReviewComments(id);
  if (!id) {
    team.sessionId = null;
    team.session = null;
    renderTeamHeaderState();
    return;
  }
  const seq = ++team.sessionReqSeq;
  team.sessionId = id;
  team.focusPath = '';
  renderFocusChip();
  team.diffExpanded = false;
  team.diffBoxOpen = true;
  team.paneUi.clear();
  setTeamConn('');
  renderTeamSessionSelect();
  try {
    const view = await apiJson('GET', `/api/team/session/${encodeURIComponent(id)}`);
    if (seq !== team.sessionReqSeq || team.sessionId !== id) return;
    // 그사이 반영하거나 버린 변경에 적은 코멘트는 가리킬 줄이 없다.
    if (!view.active && !(view.session.meta && view.session.meta.last_diff)) clearTeamReviewComments();
    // 대화를 바꿀 때만 그 대화의 선택을 따른다. 그 뒤로는 사용자가 이 화면에서 고른 것이 우선이다.
    adoptTeamAgents(view.session.meta);
    team.models = { ...((view.session.meta && view.session.meta.models) || {}) };
    team.modelsSig = '';
    setTeamMode(view.session.mode || 'auto');
    if (Array.isArray(view.health)) team.health = view.health;
    renderTeamProviders();
    applyTeamSnapshot(view);
    renderTeamSessionSelect();
    openTeamStream(id);
  } catch (e) {
    if (seq !== team.sessionReqSeq) return;
    setTeamConn('대화를 열지 못함');
    toast(`대화를 열지 못했습니다: ${e.message}`, true);
  }
}

async function refreshTeamSessionQuiet(id) {
  if (!id || team.sessionId !== id || state.denied) return;
  try {
    const view = await apiJson('GET', `/api/team/session/${encodeURIComponent(id)}`);
    if (team.sessionId !== id) return;
    if (Array.isArray(view.health)) {
      team.health = view.health;
      renderTeamProviders();
    }
    applyTeamSnapshot(view);
  } catch (_) {}
}

function openTeamStream(id) {
  closeTeamStream();
  if (!id || state.denied || typeof EventSource === 'undefined') return;
  const es = new EventSource(streamUrl(`/api/team/stream?session=${encodeURIComponent(id)}`));
  team.es = es;
  const parse = (ev) => {
    try { return JSON.parse(ev.data); } catch (_) { return null; }
  };
  es.onopen = () => {
    if (team.es !== es) return;
    setTeamConn('');
  };
  es.addEventListener('snapshot', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (!data) return;
    team.reconnectAttempt = 0;
    setTeamConn('');
    applyTeamSnapshot(data);
  });
  es.addEventListener('pane_delta', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (data && data.agent) updatePaneDelta(data.agent, data.channel, data.delta || '');
  });
  es.addEventListener('pane_tool', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (data && data.agent) updatePaneTool(data);
  });
  es.addEventListener('pane_usage', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (data && data.agent) updatePaneUsage(data);
  });
  es.addEventListener('pane_status', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (data && data.agent) updatePaneStatus(data);
  });
  es.addEventListener('plan_update', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (data) {
      team.planMd = data.plan_md || '';
      renderTeamPlan(team.planMd);
    }
  });
  es.addEventListener('message', (ev) => {
    if (team.es !== es) return;
    const msg = parse(ev);
    if (msg) appendTeamMessage(msg);
  });
  es.addEventListener('diff_card', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (data && data.diff) {
      team.diffCard = data.diff;
      team.diffExpanded = false;
      if (team.session && team.session.meta) {
        team.session.meta.last_diff = data.diff;
        team.session.meta.has_unapplied_edits = true;
      }
      refreshTeamDiffCard();
    }
  });
  es.addEventListener('session_status', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (!data) return;
    team.statusSeq += 1;
    const st = data.status || 'idle';
    const isApplyOrDiscard = typeof data.detail === 'string' && (data.detail.startsWith('적용 완료') || data.detail.startsWith('미적용 변경'));
    const wasActive = team.active;
    team.active = st === 'running' || st === 'stopping';
    if (team.session) {
      team.session.status = st;
      if (team.session.meta && typeof data.has_unapplied_edits === 'boolean') {
        team.session.meta.has_unapplied_edits = data.has_unapplied_edits;
        if (isApplyOrDiscard && !data.has_unapplied_edits && !team.session.meta.pending_worktree_apply) {
          team.diffCard = null;
          team.session.meta.last_diff = null;
          clearTeamReviewComments();
        }
      }
    }
    const idx = team.sessions.findIndex((s) => s.id === data.session_id);
    if (idx >= 0) {
      team.sessions[idx].status = st;
      if (typeof data.has_unapplied_edits === 'boolean') {
        team.sessions[idx].has_unapplied_edits = data.has_unapplied_edits;
      }
      renderTeamSessionSelect();
    }
    tellTurnNews(wasActive);
    renderTeamHeaderState();
    refreshTeamDiffCard();
    if (isApplyOrDiscard || (st === 'idle' && data.has_unapplied_edits)) {
      refreshTeamSessionQuiet(team.sessionId);
    }
    restoreUnsent(data.unsent);
  });
  // 서버가 예정대로 닫는 것이라 알리지 않고 바로 다시 잇는다.
  es.addEventListener('bye', () => {
    if (team.es === es) openTeamStream(id);
  });
  es.onerror = () => {
    if (team.es !== es) return;
    es.close();
    team.es = null;
    if (state.denied || team.sessionId !== id) return;
    team.reconnectAttempt = Math.min(team.reconnectAttempt + 1, 5);
    // 첫 번째 다시 잇기까지 실패했을 때만 끊겼다고 보여 준다.
    if (team.reconnectAttempt > 1 && !connLost()) setTeamConn('이 대화를 다시 연결하는 중…');
    clearTimeout(team.reconnectTimer);
    // 빠진 내용은 다시 이었을 때 오는 snapshot에 모두 들어 있다.
    team.reconnectTimer = setTimeout(() => {
      if (team.sessionId === id && !state.denied) openTeamStream(id);
    }, team.reconnectAttempt === 1 ? 300 : 1000 * team.reconnectAttempt);
  };
}

// 이미 보고 있는 대화면 달라진 것만 고친다. 읽던 위치나 적던 글을 건드리지 않기 위해서다.
function applyTeamSnapshot(snap) {
  const wasActive = team.active;
  if (snap.session) {
    team.session = snap.session;
    team.sessionId = snap.session.id;
  }
  team.headDrifted = !!snap.head_drifted;
  if (typeof snap.active === 'boolean') team.active = snap.active;
  else team.active = !!(team.session && (team.session.status === 'running' || team.session.status === 'stopping'));
  team.planMd = snap.plan_md || '';
  team.diffCard = (team.session && team.session.meta && team.session.meta.last_diff) || null;
  team.panes.clear();
  const panes = Array.isArray(snap.panes) ? snap.panes : [];
  for (const p of panes) team.panes.set(p.agent, { ...p, tools: Array.isArray(p.tools) ? p.tools.slice(-TOOL_RING_MAX) : [] });
  const messages = Array.isArray(snap.messages) ? snap.messages : [];
  if (team.shownId && team.shownId === team.sessionId) {
    // 끊긴 사이에 끝난 일도 알린다.
    tellTurnNews(wasActive);
    renderTeamHeaderState();
    renderTeamPlan(team.planMd);
    if (panes.length === team.paneUi.size && panes.every((p) => team.paneUi.has(p.agent))) {
      for (const p of panes) syncPaneUi(team.panes.get(p.agent), team.paneUi.get(p.agent));
    } else {
      renderAllTeamPanes();
    }
    for (const m of messages) appendTeamMessage(m);
    renderTeamLive();
    renderTeamRetry();
    refreshTeamDiffCard();
    return;
  }
  team.messages = [];
  team.msgIds.clear();
  for (const m of messages) {
    const key = m.id || `seq:${m.seq}`;
    if (!team.msgIds.has(key)) {
      team.msgIds.add(key);
      team.messages.push(m);
    }
  }
  renderTeamHeaderState();
  renderTeamPlan(team.planMd);
  renderAllTeamPanes();
  refreshTeamDiffCard(true);
  renderTeamTimeline(true);
}

// 카드에 보이는 것이 달라졌을 때만 다시 그리고, 적던 코멘트의 커서를 되돌린다.
function refreshTeamDiffCard(force) {
  const sig = JSON.stringify([team.active, team.diffCard, team.session && team.session.meta]);
  if (!force && sig === team.cardSig) return;
  const at = document.activeElement;
  const typing = at && at.classList.contains('diff-comment-input') ? [at.selectionStart, at.selectionEnd] : null;
  if (!force && typing && team.composing) {
    // 한글을 조합하는 중에 칸을 바꾸면 글자가 깨진다. 조합이 끝나면 다시 부른다.
    return;
  }
  team.cardSig = sig;
  renderTeamDiffCard();
  if (!typing) return;
  focusCommentDraftInput();
  const again = document.activeElement;
  if (again && again.classList.contains('diff-comment-input')) again.setSelectionRange(...typing);
}

function renderTeamPlan(planMd) {
  const body = $('team-plan-body');
  const text = (planMd || '').trim();
  if (!body || text === team.planShown) return;
  // 처음 생기면 펼치고 없어지면 접는다. 그 사이에 사용자가 접거나 편 것은 그대로 둔다.
  if (!text !== !team.planShown) $('team-plan').open = !!text;
  team.planShown = text;
  $('team-plan').hidden = !text;
  body.replaceChildren(...(text ? mdNodes(text) : []));
  syncTeamSide();
}

// 보여 줄 것이 없으면 오른쪽 칸을 접어 대화를 넓게 쓰고, 변경 카드가 있거나 창이 좁으면 에이전트 창을 한 줄씩 접는다.
function syncTeamSide() {
  const card = !$('team-diff-slot').hidden;
  $('team-side').hidden = !team.messages.length && !card && !team.planShown;
  $('team-panes').classList.toggle('compact', card || NARROW.matches);
}
const NARROW = window.matchMedia('(max-width: 999px)');

function ensureTeamPane(agent) {
  if (!team.panes.has(agent)) {
    team.panes.set(agent, {
      session_id: team.sessionId || '',
      agent,
      status: 'idle',
      updated: Date.now(),
      summary: '',
      role_lens: null,
      thinking: '',
      stream: '',
      tokens: 0,
      elapsed_ms: 0,
      tools: [],
    });
  }
  const pane = team.panes.get(agent);
  const grid = $('team-panes');
  if (!grid) return null;
  if (!team.paneUi.has(agent)) {
    const roleEl = el('span', { class: 'pane-role', hidden: true });
    const statusEl = el('span', { class: 'badge', text: '대기' });
    const usageEl = el('span', { class: 'pane-usage', text: '' });
    const summaryEl = el('div', { class: 'pane-summary' });
    const toolsEl = el('div', { class: 'pane-tools' });
    const thinkBody = el('pre', { class: 'pane-think-body' });
    const thinkDetails = el('details', { class: 'pane-think', hidden: true },
      el('summary', { text: '생각한 과정' }),
      thinkBody,
    );
    const outputEl = el('pre', { class: 'pane-output empty' });
    const jumpBtn = el('button', {
      type: 'button', class: 'jump-btn', text: '최신으로', hidden: true,
      on: {
        click: () => {
          ui.pinned = true;
          outputEl.scrollTop = outputEl.scrollHeight;
          jumpBtn.hidden = true;
        },
      },
    });
    // 좁은 창에서는 한 줄로 접어 두고 눌러서 편다. 넓은 창에서는 늘 펼쳐져 있어 이 단추를 숨긴다.
    const toggle = el('button', {
      type: 'button', class: 'pane-toggle', 'aria-expanded': 'false', 'aria-label': `${agentName(agent)} 창 펼치기`,
      on: { click: () => toggle.setAttribute('aria-expanded', String(root.classList.toggle('open'))) },
    });
    const root = el('article', { class: `agent-pane p-${agent}`, 'data-agent': agent },
      el('div', { class: 'pane-head' },
        toggle,
        el('div', { class: 'pane-id' },
          el('span', { class: 'pane-agent', text: TEAM_LABELS[agent] || agent }),
          roleEl,
        ),
        el('div', { class: 'pane-metrics' }, statusEl, usageEl),
      ),
      el('div', { class: 'pane-body' }, summaryEl, toolsEl, thinkDetails, outputEl, jumpBtn),
    );
    const ui = { root, roleEl, statusEl, usageEl, summaryEl, toolsEl, thinkDetails, thinkBody, outputEl, jumpBtn, pinned: true };
    outputEl.addEventListener('scroll', () => {
      ui.pinned = isNearBottom(outputEl);
      jumpBtn.hidden = ui.pinned;
    });
    team.paneUi.set(agent, ui);
    grid.append(root);
    grid.setAttribute('data-count', String(Math.min(4, team.paneUi.size)));
  }
  syncPaneUi(pane, team.paneUi.get(agent));
  return team.paneUi.get(agent);
}

// 서버가 정한 역할을 쉬운 말로 보인다.
const ROLE_TEXT = { moderator: '대표', impl: '구현 관점', security: '안전 관점', perf: '속도 관점' };

function syncPaneUi(pane, ui) {
  const [stLabel, stCls] = teamStatusBadge(pane.status);
  ui.statusEl.textContent = stLabel;
  ui.statusEl.className = stCls ? `badge ${stCls}` : 'badge';
  ui.root.classList.toggle('idle', !pane.status || pane.status === 'idle');
  if (pane.role_lens && pane.role_lens.label) {
    ui.roleEl.textContent = ROLE_TEXT[pane.role_lens.id] || pane.role_lens.label;
    ui.roleEl.title = pane.role_lens.focus || '';
    ui.roleEl.hidden = false;
  } else {
    ui.roleEl.hidden = true;
  }
  ui.usageEl.textContent = paneUsageText(pane, Date.now());
  ui.summaryEl.textContent = pane.warning || paneSummary(pane);
  ui.summaryEl.className = pane.warning || pane.status === 'degraded' || pane.status === 'error' ? 'pane-summary warn' : 'pane-summary';
  renderPaneTools(pane, ui);
  if (pane.thinking) {
    ui.thinkDetails.hidden = false;
    if (ui.thinkBody.textContent !== pane.thinking) ui.thinkBody.textContent = pane.thinking;
  } else {
    ui.thinkDetails.hidden = true;
    ui.thinkBody.textContent = '';
  }
  if (pane.stream) {
    ui.outputEl.classList.remove('empty');
    if (ui.outputEl.textContent !== pane.stream) ui.outputEl.textContent = pane.stream;
    if (ui.pinned) ui.outputEl.scrollTop = ui.outputEl.scrollHeight;
  } else {
    ui.outputEl.classList.add('empty');
    ui.outputEl.textContent = paneEmptyText(pane.status);
    ui.pinned = true;
    ui.jumpBtn.hidden = true;
  }
}

function toolLabel(t) {
  const kind = { read: '읽기', edit: '수정', search: '검색', command: '명령', other: '도구' }[t.kind];
  return t.path ? `${kind || t.tool}: ${t.path}` : `${t.tool}`;
}

function renderPaneTools(pane, ui) {
  const tools = pane.tools || [];
  if (!tools.length) {
    ui.toolsEl.replaceChildren();
    return;
  }
  ui.toolsEl.replaceChildren(...tools.slice(-12).map((t) => {
    const label = toolLabel(t);
    const mark = t.status === 'running' ? '◐ ' : t.status === 'done' ? '✓ ' : t.status === 'failed' ? '✗ ' : '';
    return el('span', { class: `tool-chip ${t.status || ''}`, title: `${t.tool} (${t.status}) ${t.path || ''}`.trim(), text: mark + label });
  }));
}

function renderAllTeamPanes() {
  const grid = $('team-panes');
  if (!grid) return;
  syncTeamSide();
  const order = [...team.panes.keys()].sort((a, b) => {
    const ia = TEAM_PROVIDERS.indexOf(a);
    const ib = TEAM_PROVIDERS.indexOf(b);
    return (ia < 0 ? 99 : ia) - (ib < 0 ? 99 : ib) || a.localeCompare(b);
  });
  team.paneUi.clear();
  grid.replaceChildren();
  grid.setAttribute('data-count', String(Math.min(4, order.length)));
  for (const agent of order) ensureTeamPane(agent);
}

function updatePaneDelta(agent, channel, delta) {
  if (!delta) return;
  ensureTeamPane(agent);
  const pane = team.panes.get(agent);
  const ui = team.paneUi.get(agent);
  if (!pane || !ui) return;
  if (channel === 'thought') {
    pane.thinking = appendRingTail(pane.thinking, delta, PANE_RING_MAX);
    ui.thinkDetails.hidden = false;
    const pinnedThink = isNearBottom(ui.thinkBody);
    ui.thinkBody.textContent = pane.thinking;
    if (pinnedThink) ui.thinkBody.scrollTop = ui.thinkBody.scrollHeight;
    return;
  }
  pane.stream = appendRingTail(pane.stream, delta, PANE_RING_MAX);
  ui.outputEl.classList.remove('empty');
  const pinned = ui.pinned;
  ui.outputEl.textContent = pane.stream;
  if (pinned) {
    ui.outputEl.scrollTop = ui.outputEl.scrollHeight;
    ui.jumpBtn.hidden = true;
  } else {
    ui.jumpBtn.hidden = false;
  }
  renderTeamLive();
}

function updatePaneTool(ev) {
  ensureTeamPane(ev.agent);
  const pane = team.panes.get(ev.agent);
  const ui = team.paneUi.get(ev.agent);
  if (!pane || !ui) return;
  const tools = pane.tools || [];
  const idx = tools.findIndex((t) => t.id === ev.id);
  if (ev.phase === 'call') {
    const item = { id: ev.id, tool: ev.tool || 'tool', path: ev.path || null, kind: ev.kind || 'other', status: ev.status || 'running' };
    if (idx >= 0) tools[idx] = item;
    else tools.push(item);
    while (tools.length > TOOL_RING_MAX) tools.shift();
  } else {
    if (idx >= 0) tools[idx].status = ev.status || 'done';
    else {
      tools.push({ id: ev.id, tool: ev.tool || 'tool', path: ev.path || null, kind: ev.kind || 'other', status: ev.status || 'done' });
      while (tools.length > TOOL_RING_MAX) tools.shift();
    }
    if (ev.summary) {
      pane.summary = ev.summary;
      ui.summaryEl.textContent = paneSummary(pane);
      ui.summaryEl.className = 'pane-summary';
    }
  }
  pane.tools = tools;
  renderPaneTools(pane, ui);
  renderTeamLive();
}

function updatePaneUsage(ev) {
  ensureTeamPane(ev.agent);
  const pane = team.panes.get(ev.agent);
  const ui = team.paneUi.get(ev.agent);
  if (!pane || !ui) return;
  pane.tokens = ev.tokens ?? pane.tokens;
  pane.elapsed_ms = ev.elapsed_ms ?? pane.elapsed_ms;
  pane.tokens_total = ev.tokens_total ?? pane.tokens_total;
  ui.usageEl.textContent = paneUsageText(pane, Date.now());
}

function updatePaneStatus(ev) {
  ensureTeamPane(ev.agent);
  const pane = team.panes.get(ev.agent);
  const ui = team.paneUi.get(ev.agent);
  if (!pane || !ui) return;
  const was = pane.status;
  if (ev.status) pane.status = ev.status;
  if (ev.reset) {
    // 새 답이 시작됐다. 앞 답의 글이 이어 붙어 보이지 않게 비운다.
    Object.assign(pane, { stream: '', thinking: '', tools: [], tokens: 0, elapsed_ms: 0 });
  }
  if (typeof ev.summary === 'string') pane.summary = ev.summary;
  if (ev.role_lens) pane.role_lens = ev.role_lens;
  if (ev.target !== undefined) pane.target = ev.target;
  pane.tokens_total = ev.tokens_total ?? pane.tokens_total;
  if (ev.started_at !== undefined) pane.started_at = ev.started_at;
  // 시작 시각을 알려 주지 않는 서버라면 이 화면이 본 때부터 센다.
  else if (PANE_WORKING.includes(pane.status) && !PANE_WORKING.includes(was)) pane.started_at = Date.now();
  pane.warning = ev.warning || '';
  syncPaneUi(pane, ui);
  renderTeamLive();
}

// 대화 끝에 붙는 임시 말풍선. 지금 일하는 에이전트마다 하나씩, 누가 누구에게 답하는지 보여 준다.
function renderTeamLive() {
  const tail = teamTail();
  // 연결이 끊겼으면 정말 일하고 있는지 알 수 없으니 보여 주지 않는다.
  const working = team.active && !connLost() ? [...team.panes.values()].filter((p) => PANE_WORKING.includes(p.status)) : [];
  const now = Date.now();
  for (const [agent, ui] of team.liveUi) {
    if (working.some((p) => p.agent === agent)) continue;
    ui.root.remove();
    team.liveUi.delete(agent);
  }
  for (const p of working) {
    let ui = team.liveUi.get(p.agent);
    if (!ui) {
      const title = el('div', { class: 'live-title' });
      const text = el('div', { class: 'live-text' });
      ui = { root: el('div', null, title, text), title, text };
      team.liveUi.set(p.agent, ui);
      tail.live.append(ui.root);
    }
    ui.root.className = `team-msg live p-${p.agent}${p.target ? ' peer' : ''}`;
    setText(ui.title, liveTitle(p, now));
    setText(ui.text, liveText(p));
    const pane = team.paneUi.get(p.agent);
    if (pane) setText(pane.usageEl, paneUsageText(p, now));
  }
  if (working.length && !team.liveTimer) team.liveTimer = setInterval(renderTeamLive, 1000);
  if (!working.length) {
    clearInterval(team.liveTimer);
    team.liveTimer = 0;
  }
  const box = $('team-timeline');
  if (working.length && team.timelinePinned) box.scrollTop = box.scrollHeight;
}

// 대화 글 다음에 늘 놓이는 자리. 말풍선은 계속 바뀌므로 화면 읽기 프로그램에는 읽히지 않게 한다.
function teamTail() {
  if (!team.tail) {
    const live = el('div', { class: 'team-live', 'aria-hidden': 'true' });
    const retry = el('div', { class: 'team-retry' });
    team.tail = { root: el('div', { class: 'team-tail' }, live, retry), live, retry };
  }
  return team.tail;
}

// 오류나 중단으로 끝난 요청을 다시 보낼 때 쓸 것. 다시 보낼 것이 없으면 null.
function retryPlan(session, messages, usable, panes, active) {
  if (active || !session || !['error', 'stopped'].includes(session.status)) return null;
  const last = messages.findLast((m) => m.sender === 'user' && m.kind === 'chat');
  if (!last || !usable.length) return null;
  const meta = session.meta || {};
  const used = (meta.agents || []).filter((a) => usable.includes(a));
  const failed = panes.filter((p) => ['error', 'degraded'].includes(p.status)).map((p) => p.agent);
  const others = session.status === 'error' && failed.length ? usable.filter((a) => !failed.includes(a)) : [];
  return { text: last.body, mode: session.mode, agents: used.length ? used : usable, others, models: meta.models };
}

function renderTeamRetry() {
  const { retry } = teamTail();
  const plan = retryPlan(team.session, team.messages, healthyProviders(), [...team.panes.values()], team.active);
  const sig = JSON.stringify(plan);
  if (sig === team.retrySig) return;
  team.retrySig = sig;
  if (!plan) {
    retry.replaceChildren();
    return;
  }
  const again = (agents) => {
    if (team.sending) return;
    const extra = plan.models && Object.keys(plan.models).length ? { models: plan.models } : {};
    postTeamMessage(plan.text, plan.mode, agents, extra);
  };
  retry.replaceChildren(
    el('button', { type: 'button', 'data-key': 'team-retry', text: '다시 시도', on: { click: () => again(plan.agents) } }),
    plan.others.length
      ? el('button', { type: 'button', 'data-key': 'team-retry-other', text: `다른 에이전트로 시도 (${plan.others.map(agentName).join(', ')})`, on: { click: () => again(plan.others) } })
      : '',
  );
  const box = $('team-timeline');
  if (team.timelinePinned) box.scrollTop = box.scrollHeight;
}

function agentName(name) {
  return name === 'user' ? '나' : name === 'system' ? '시스템' : TEAM_LABELS[name] || name;
}

function withSubject(name) {
  return agentName(name) + (name === 'local' ? '이' : '가');
}

// 오류 글은 첫 줄만 쉬운 말이고 나머지는 원래 글이다.
function splitError(body) {
  const text = String(body || '').trim();
  const at = text.indexOf('\n');
  return at < 0 ? [text, ''] : [text.slice(0, at).trim(), text.slice(at).trim()];
}

function teamMsgNode(m) {
  const isAgent = TEAM_PROVIDERS.includes(m.sender);
  const toAgent = isAgent && TEAM_PROVIDERS.includes(m.target);
  const isMod = team.session && team.session.moderator === m.sender;
  const cls = ['team-msg'];
  if (m.sender === 'user' || m.sender === 'system') cls.push(m.sender);
  if (isAgent) cls.push(`p-${m.sender}`);
  if (toAgent) cls.push('peer');
  if (['steer', 'warning', 'error', 'audit'].includes(m.kind)) cls.push(m.kind);
  const kindTag = { steer: '도중에 한 말', audit: '동료 검토', warning: '알림', error: '오류', status: '상태', result: '작업 기록' }[m.kind];
  const used = m.meta ? [m.meta.model, m.meta.tokens ? formatTokens(m.meta.tokens) : ''].filter(Boolean).join(' · ') : '';
  const head = el('div', { class: 'team-msg-head' },
    el('span', { class: 'team-msg-sender', text: agentName(m.sender) }),
    m.target ? el('span', { class: 'team-msg-arrow', text: '→' }) : null,
    m.target ? el('span', { class: `team-msg-target${toAgent ? ` p-${m.target}` : ''}`, text: agentName(m.target) }) : null,
    isMod && team.panes.size > 1 ? el('span', { class: 'badge info', text: '대표' }) : null,
    kindTag ? el('span', { class: `badge ${m.kind === 'error' ? 'fail' : m.kind === 'warning' || m.kind === 'steer' ? 'warn' : 'info'}`, text: kindTag }) : null,
    m.created ? el('span', { text: clock(m.created) }) : null,
    used ? el('span', { text: used }) : null,
  );
  const label = m.target ? `${withSubject(m.sender)} ${agentName(m.target)}에게 한 말` : `${withSubject(m.sender)} 한 말`;
  return el('article', { class: cls.join(' '), 'aria-label': isAgent ? label : null }, head, teamMsgBody(m, isAgent));
}

function teamMsgBody(m, isAgent) {
  if (m.kind === 'error') {
    const [first, rest] = splitError(m.body);
    return el('div', { class: 'team-msg-body' }, first,
      rest ? el('details', { class: 'msg-more' }, el('summary', { text: '자세히' }), el('pre', { text: rest })) : null);
  }
  if (isAgent) return el('div', { class: 'team-msg-body md' }, mdNodes(m.body));
  return el('p', { class: 'team-msg-body', text: m.body || '' });
}

function renderTeamTimeline(forceScroll) {
  const box = $('team-timeline');
  const jump = $('team-timeline-jump');
  if (!box) return;
  const pinned = forceScroll || team.timelinePinned || isNearBottom(box);
  team.shownId = team.sessionId;
  renderTeamLive();
  renderTeamRetry();
  syncTeamSide();
  if (!team.messages.length) {
    renderTeamEmpty();
    if (jump) jump.hidden = true;
    return;
  }
  box.replaceChildren(...team.messages.map(teamMsgNode), teamTail().root);
  if (pinned) {
    box.scrollTop = box.scrollHeight;
    team.timelinePinned = true;
    if (jump) jump.hidden = true;
  } else if (jump) {
    jump.hidden = false;
  }
}

function appendTeamMessage(m) {
  const key = m.id || `seq:${m.seq}`;
  if (team.msgIds.has(key)) return;
  team.msgIds.add(key);
  team.messages.push(m);
  if (m.sender === 'user') renderTeamRetry();
  const box = $('team-timeline');
  const jump = $('team-timeline-jump');
  if (!box) return;
  const empty = box.querySelector('.team-start');
  if (empty) empty.remove();
  syncTeamSide();
  const pinned = team.timelinePinned || isNearBottom(box);
  const tail = teamTail().root;
  if (tail.parentNode !== box) box.append(tail);
  box.insertBefore(teamMsgNode(m), tail);
  if (pinned) {
    box.scrollTop = box.scrollHeight;
    team.timelinePinned = true;
    if (jump) jump.hidden = true;
  } else if (jump) {
    jump.hidden = false;
  }
}

function clearTeamReviewComments() {
  team.reviewComments = [];
  team.commentDraft = null;
}

// 대화를 옮겨도 아직 보내지 않은 코멘트를 잃지 않게, 떠나는 대화의 것을 맡아 두고 새 대화의 것을 꺼낸다.
function swapTeamReviewComments(nextId) {
  if (nextId && nextId === team.sessionId) return;
  if (team.sessionId) team.commentShelf.set(team.sessionId, [team.reviewComments, team.commentDraft]);
  [team.reviewComments, team.commentDraft] = team.commentShelf.get(nextId) || [[], null];
  team.commentShelf.delete(nextId);
}

function pairHunkLines(lines) {
  const rows = [];
  const arr = Array.isArray(lines) ? lines : [];
  let i = 0;
  while (i < arr.length) {
    const line = arr[i];
    if (line && line.kind === 'context') {
      rows.push({ left: line, right: line });
      i += 1;
      continue;
    }
    const dels = [];
    const adds = [];
    while (i < arr.length && arr[i] && arr[i].kind === 'del') {
      dels.push(arr[i]);
      i += 1;
    }
    while (i < arr.length && arr[i] && arr[i].kind === 'add') {
      adds.push(arr[i]);
      i += 1;
    }
    if (!dels.length && !adds.length) {
      rows.push({ left: line || null, right: line || null });
      i += 1;
      continue;
    }
    const max = Math.max(dels.length, adds.length);
    for (let k = 0; k < max; k += 1) {
      rows.push({ left: dels[k] || null, right: adds[k] || null });
    }
  }
  return rows;
}

function formatLineRange(side, startLine, endLine) {
  const sideLabel = side === 'old' ? '고치기 전' : '고친 뒤';
  return startLine === endLine ? `${sideLabel} ${startLine}번째 줄` : `${sideLabel} ${startLine}~${endLine}번째 줄`;
}

function renderDiffModeToggle(currentMode, onChange) {
  const mode = currentMode === 'split' ? 'split' : 'unified';
  return el('div', { class: 'diff-mode-toggle', role: 'group', 'aria-label': '바뀐 내용 보는 방식' },
    el('button', {
      type: 'button',
      class: 'diff-mode-btn' + (mode === 'unified' ? ' active' : ''),
      'aria-pressed': mode === 'unified' ? 'true' : 'false',
      text: '통합',
      on: { click: () => { if (mode !== 'unified') onChange('unified'); } },
    }),
    el('button', {
      type: 'button',
      class: 'diff-mode-btn' + (mode === 'split' ? ' active' : ''),
      'aria-pressed': mode === 'split' ? 'true' : 'false',
      text: '나란히',
      on: { click: () => { if (mode !== 'split') onChange('split'); } },
    }),
  );
}

function isLineInDraft(path, side, lineNum) {
  const d = team.commentDraft;
  return !!(d && lineNum != null && d.path === path && d.side === side && lineNum >= d.startLine && lineNum <= d.endLine);
}

function hasSavedCommentAt(path, side, lineNum) {
  return lineNum != null && team.reviewComments.some((c) => c.path === path && c.side === side && lineNum >= c.startLine && lineNum <= c.endLine);
}

function focusCommentDraftInput() {
  const slot = $('team-diff-slot');
  if (!slot) return;
  const input = slot.querySelector('.diff-comment-input');
  if (input) input.focus({ preventScroll: true });
}

// 쓰던 코멘트를 잃지 않게 저장해 둔다. 저장할 수 없으면 그대로 두고 이유를 알린다.
function parkCommentDraft() {
  if (!team.commentDraft || !String(team.commentDraft.body || '').trim()) return true;
  const err = { textContent: '' };
  if (saveCommentDraft(err)) return true;
  toast(`쓰던 의견을 먼저 정리해 주세요. ${err.textContent}`, true);
  focusCommentDraftInput();
  return false;
}

function handleLineGutterClick(e, path, side, lineNum, codeLine) {
  if (lineNum == null || lineNum < 1) return;
  const here = team.commentDraft && team.commentDraft.path === path && team.commentDraft.side === side;
  if (here && !e.shiftKey && team.commentDraft.anchorLine === lineNum) {
    team.commentDraft.startLine = lineNum;
    team.commentDraft.endLine = lineNum;
  } else if (here && e.shiftKey) {
    const anchor = team.commentDraft.anchorLine;
    team.commentDraft.startLine = Math.min(anchor, lineNum);
    team.commentDraft.endLine = Math.max(anchor, lineNum);
  } else {
    if (!parkCommentDraft()) return;
    team.commentDraft = {
      path,
      side,
      anchorLine: lineNum,
      startLine: lineNum,
      endLine: lineNum,
      codeLine: Array.from(String(codeLine || '')).slice(0, 380).join(''),
      body: '',
      editId: null,
    };
  }
  renderTeamDiffCard();
  focusCommentDraftInput();
}

function renderLineGutterCell(path, side, lineNum, codeLine, interactive, extraClass) {
  if (lineNum == null) {
    return el('span', { class: `diff-ln diff-cell-empty${extraClass ? ` ${extraClass}` : ''}` });
  }
  if (!interactive) {
    return el('span', { class: `diff-ln${extraClass ? ` ${extraClass}` : ''}`, text: String(lineNum) });
  }
  const selected = isLineInDraft(path, side, lineNum);
  const hasComment = hasSavedCommentAt(path, side, lineNum);
  const cls = [
    'diff-ln-btn',
    selected ? 'selected' : '',
    hasComment ? 'has-comment' : '',
    extraClass || '',
  ].filter(Boolean).join(' ');
  return el('button', {
    type: 'button',
    class: cls,
    'aria-pressed': selected ? 'true' : 'false',
    'aria-label': `${path} ${formatLineRange(side, lineNum, lineNum)}에 의견 적기`,
    title: '누르면 이 줄에 의견을 적습니다. 여러 줄이면 Shift를 누른 채 끝 줄을 누르세요',
    text: String(lineNum),
    on: { click: (e) => handleLineGutterClick(e, path, side, lineNum, codeLine) },
  });
}

function saveCommentDraft(errEl) {
  const d = team.commentDraft;
  if (!d) return true;
  const body = String(d.body || '').trim();
  if (!body) {
    if (errEl) errEl.textContent = '의견을 적으세요.';
    return false;
  }
  if (new TextEncoder().encode(body).length > 2000) {
    if (errEl) errEl.textContent = '의견이 너무 깁니다. 한글로 650자쯤까지 적을 수 있습니다.';
    return false;
  }
  if (d.editId == null && team.reviewComments.length >= 20) {
    if (errEl) errEl.textContent = '의견은 한 번에 20개까지 적을 수 있습니다.';
    return false;
  }
  if (d.editId != null) {
    const idx = team.reviewComments.findIndex((c) => c.id === d.editId);
    if (idx >= 0) {
      team.reviewComments[idx] = {
        ...team.reviewComments[idx],
        path: d.path,
        side: d.side,
        startLine: d.startLine,
        endLine: d.endLine,
        codeLine: d.codeLine || '',
        body,
      };
    }
  } else {
    team.reviewComments.push({
      id: team.reviewCommentSeq++,
      path: d.path,
      side: d.side,
      startLine: d.startLine,
      endLine: d.endLine,
      codeLine: d.codeLine || '',
      body,
    });
  }
  team.commentDraft = null;
  renderTeamDiffCard();
  return true;
}

function renderCommentDraftForm() {
  const d = team.commentDraft;
  if (!d) return null;
  const errEl = el('p', { class: 'error diff-comment-error', role: 'alert' });
  // 조합하던 입력칸이 사라졌으면 끝났다는 신호가 오지 않는다.
  team.commentComposing = false;
  const textarea = el('textarea', {
    class: 'diff-comment-input',
    rows: 2,
    maxlength: 1900,
    placeholder: '이 줄을 어떻게 고칠지 적으세요 (Cmd/Ctrl+Enter 저장 · Esc 취소)',
    'aria-label': '이 줄에 대한 의견',
    on: {
      input: (e) => {
        if (team.commentDraft) team.commentDraft.body = e.target.value;
      },
      compositionstart: () => { team.commentComposing = true; },
      compositionend: (e) => {
        team.commentComposing = false;
        if (team.commentDraft) team.commentDraft.body = e.target.value;
        // 글자를 맞추는 동안 미룬 다시 그리기. 입력이 끝난 뒤에 한다.
        if (team.diffCardWaiting) setTimeout(renderTeamDiffCard, 0);
      },
      keydown: (e) => {
        if (e.isComposing || e.keyCode === 229) return;
        if (e.key === 'Escape') {
          e.preventDefault();
          team.commentDraft = null;
          renderTeamDiffCard();
        } else if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
          e.preventDefault();
          saveCommentDraft(errEl);
        }
      },
    },
  });
  textarea.value = d.body || '';
  return el('form', {
    class: 'diff-comment-draft',
    on: {
      submit: (e) => {
        e.preventDefault();
        saveCommentDraft(errEl);
      },
    },
  },
  el('div', { class: 'diff-comment-head' },
    el('span', { class: 'badge info', text: formatLineRange(d.side, d.startLine, d.endLine) }),
    el('span', { class: 'diff-file-path', text: d.path }),
    el('span', { class: 'pane-role', text: 'Shift를 누른 채 다른 줄 번호를 누르면 여러 줄' }),
  ),
  textarea,
  errEl,
  el('div', { class: 'diff-comment-actions' },
    el('button', {
      type: 'button',
      text: '취소',
      on: {
        click: () => {
          team.commentDraft = null;
          renderTeamDiffCard();
        },
      },
    }),
    el('button', {
      type: 'submit',
      class: 'primary',
      text: d.editId != null ? '고쳐서 저장' : '의견 저장',
    }),
  ));
}

function renderSavedCommentItem(c) {
  return el('div', { class: 'diff-comment-item', 'data-comment-id': String(c.id) },
    el('div', { class: 'diff-comment-head' },
      el('span', { class: 'badge info', text: formatLineRange(c.side, c.startLine, c.endLine) }),
      el('span', { class: 'diff-file-path', text: c.path }),
      el('div', { class: 'diff-comment-actions' },
        el('button', {
          type: 'button',
          class: 'chip-btn',
          text: '수정',
          on: {
            click: () => {
              if (team.commentDraft && team.commentDraft.editId === c.id) return;
              if (!parkCommentDraft()) return;
              team.commentDraft = {
                path: c.path,
                side: c.side,
                anchorLine: c.startLine,
                startLine: c.startLine,
                endLine: c.endLine,
                codeLine: c.codeLine || '',
                body: c.body,
                editId: c.id,
              };
              renderTeamDiffCard();
              focusCommentDraftInput();
            },
          },
        }),
        el('button', {
          type: 'button',
          class: 'chip-btn danger',
          text: '삭제',
          on: {
            click: () => {
              team.reviewComments = team.reviewComments.filter((x) => x.id !== c.id);
              if (team.commentDraft && team.commentDraft.editId === c.id) team.commentDraft = null;
              renderTeamDiffCard();
            },
          },
        }),
      ),
    ),
    el('p', { class: 'diff-comment-body', text: c.body }),
  );
}

// '@@ -10,4 +12,6 @@ fn main' -> '12번째 줄부터 · fn main'
function hunkTitle(header) {
  const m = /^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@ ?(.*)$/.exec(header || '');
  return m ? `${Math.max(1, Number(m[1]))}번째 줄부터${m[2] ? ` · ${m[2]}` : ''}` : header || '';
}

function matchesCommentAnchor(entry, path, oldLine, newLine) {
  if (!entry || entry.path !== path) return false;
  if (entry.side === 'old') return oldLine != null && oldLine === entry.endLine;
  if (entry.side === 'new') return newLine != null && newLine === entry.endLine;
  return false;
}

function renderStructuredFileDiffs(fileDiffs, opts) {
  const mode = opts && opts.mode === 'split' ? 'split' : 'unified';
  const interactive = !!(opts && opts.interactive);
  const kindMap = { added: '추가', modified: '수정', deleted: '삭제' };
  const renderedCommentIds = new Set();
  let draftRendered = false;
  const nodes = [];

  for (const fp of fileDiffs) {
    const hunks = Array.isArray(fp.hunks) ? fp.hunks : [];
    const notes = Array.isArray(fp.notes) ? fp.notes : [];
    // 내용을 읽지 못한 파일을 +0 -0으로 적으면 바뀐 것이 없는 것처럼 보인다.
    const uncounted = fp.binary || (fp.truncated && !hunks.length && !fp.additions && !fp.deletions);
    const headerKids = [
      el('div', { class: 'diff-file-info' },
        el('span', { class: 'badge info', text: kindMap[fp.kind] || fp.kind || '변경' }),
        el('span', { class: 'diff-file-path', text: fp.path || '' }),
        fp.owner ? el('span', { class: 'pane-role', text: `@${fp.owner}` }) : null,
        uncounted ? null : el('span', { class: 'diff-stat-add', text: `+${Number(fp.additions) || 0}` }),
        uncounted ? null : el('span', { class: 'diff-stat-del', text: `-${Number(fp.deletions) || 0}` }),
        fp.binary ? el('span', { class: 'badge warn', text: '글자 아님' }) : null,
        fp.truncated ? el('span', { class: 'badge warn', text: '일부 생략' }) : null,
      ),
    ];
    if (interactive && fp.path) {
      headerKids.push(el('button', {
        type: 'button',
        class: 'chip-btn',
        text: '이 파일만 수정',
        on: { click: () => setFocusFile(fp.path, fp.owner) },
      }));
    }
    const sectionKids = [el('div', { class: 'diff-file-header' }, ...headerKids)];
    for (const n of notes) sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: n }));

    if (fp.binary) {
      sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: '그림처럼 글자가 아닌 파일이라 줄별로 보여 줄 수 없습니다.' }));
    } else if (!hunks.length) {
      const why = fp.truncated ? '내용이 너무 크거나 읽을 수 없어 표시하지 못했습니다.' : notes.length ? '' : '표시할 변경 내용이 없습니다.';
      if (why) sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: why }));
    } else {
      for (const h of hunks) {
        sectionKids.push(el('div', { class: 'diff-hunk-head', text: hunkTitle(h.header) }));
        const grid = el('div', { class: mode === 'split' ? 'diff-grid-split' : 'diff-grid-unified' });
        const frag = document.createDocumentFragment();
        const lines = Array.isArray(h.lines) ? h.lines : [];

        if (mode === 'split') {
          for (const pair of pairHunkLines(lines)) {
            const left = pair.left;
            const right = pair.right;
            if (left) {
              const lCls = left.kind === 'del' ? 'del' : 'context';
              frag.append(
                renderLineGutterCell(fp.path, 'old', left.old_line, left.text, interactive, `diff-left-ln ${lCls}`),
                el('span', { class: `diff-code diff-left ${lCls}`, text: left.text || '' }),
              );
            } else {
              frag.append(
                el('span', { class: 'diff-ln diff-cell-empty diff-left-ln' }),
                el('span', { class: 'diff-code diff-left diff-cell-empty' }),
              );
            }
            if (right) {
              const rCls = right.kind === 'add' ? 'add' : 'context';
              frag.append(
                renderLineGutterCell(fp.path, 'new', right.new_line, right.text, interactive, rCls),
                el('span', { class: `diff-code ${rCls}`, text: right.text || '' }),
              );
            } else {
              frag.append(
                el('span', { class: 'diff-ln diff-cell-empty' }),
                el('span', { class: 'diff-code diff-cell-empty' }),
              );
            }
            if (interactive) {
              const oldLn = left ? left.old_line : null;
              const newLn = right ? right.new_line : null;
              for (const c of team.reviewComments) {
                if (!renderedCommentIds.has(c.id) && matchesCommentAnchor(c, fp.path, oldLn, newLn)) {
                  renderedCommentIds.add(c.id);
                  if (!team.commentDraft || team.commentDraft.editId !== c.id) {
                    frag.append(renderSavedCommentItem(c));
                  }
                }
              }
              if (matchesCommentAnchor(team.commentDraft, fp.path, oldLn, newLn)) {
                const draftForm = renderCommentDraftForm();
                if (draftForm) {
                  draftRendered = true;
                  frag.append(draftForm);
                }
              }
            }
          }
        } else {
          for (const l of lines) {
            const rowCls = l.kind === 'add' ? 'add' : l.kind === 'del' ? 'del' : 'context';
            const marker = l.kind === 'add' ? '+' : l.kind === 'del' ? '-' : ' ';
            frag.append(
              renderLineGutterCell(fp.path, 'old', l.old_line, l.text, interactive, rowCls),
              renderLineGutterCell(fp.path, 'new', l.new_line, l.text, interactive, rowCls),
              el('span', { class: `diff-marker ${rowCls}`, text: marker }),
              el('span', { class: `diff-code ${rowCls}`, text: l.text || '' }),
            );
            if (interactive) {
              for (const c of team.reviewComments) {
                if (!renderedCommentIds.has(c.id) && matchesCommentAnchor(c, fp.path, l.old_line, l.new_line)) {
                  renderedCommentIds.add(c.id);
                  if (!team.commentDraft || team.commentDraft.editId !== c.id) {
                    frag.append(renderSavedCommentItem(c));
                  }
                }
              }
              if (matchesCommentAnchor(team.commentDraft, fp.path, l.old_line, l.new_line)) {
                const draftForm = renderCommentDraftForm();
                if (draftForm) {
                  draftRendered = true;
                  frag.append(draftForm);
                }
              }
            }
          }
        }

        grid.append(frag);
        sectionKids.push(el('div', { class: 'diff-hunk-scroll' }, grid));
      }
      if (fp.truncated) {
        sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: '내용이 길거나 가린 글이 있어 일부만 표시합니다.' }));
      }
    }

    nodes.push(el('section', { class: 'diff-file-section', 'data-diff-file': fp.path || null }, ...sectionKids));
  }

  return { nodes, renderedCommentIds, draftRendered };
}

async function sendReviewComments() {
  if (team.sending || team.sendingComments || !team.reviewComments.length || !team.sessionId) return;
  if (!parkCommentDraft()) return;
  const sid = team.sessionId;
  const pending = [...team.reviewComments];
  const sentIds = new Set(pending.map((c) => c.id));
  const review_comments = pending.map((c) => ({
    path: c.path,
    side: c.side,
    start_line: c.startLine,
    end_line: c.endLine,
    code_line: c.codeLine || '',
    body: c.body,
  }));
  const input = $('team-input');
  const text = input ? (input.value || '').trim() : '';
  // 고쳐 달라는 단추라, 읽기만 하는 방식을 골라 두었어도 고칠 수 있게 보낸다.
  const mode = team.mode === 'instant' || team.mode === 'discuss' ? 'auto' : team.mode;
  const payload = { text, mode, review_comments, models: teamModels() };
  const agents = selectedHealthyAgents();
  if (agents.length) payload.agents = agents;
  if (team.focusPath) payload.focus_path = team.focusPath;

  team.sending = true;
  team.sendingComments = true;
  const sendBtn = $('team-send');
  if (sendBtn) sendBtn.disabled = true;
  renderTeamDiffCard();
  try {
    const res = await apiJson('POST', `/api/team/session/${encodeURIComponent(sid)}/send`, payload);
    if (team.sessionId !== sid) return;
    team.reviewComments = team.reviewComments.filter((c) => !sentIds.has(c.id));
    // 보내는 사이 고치기 시작한 글은 새 코멘트로 남긴다.
    if (team.commentDraft && sentIds.has(team.commentDraft.editId)) team.commentDraft.editId = null;
    if (text && input && input.value.trim() === text) input.value = '';
    if (team.focusPath) {
      team.focusPath = '';
      renderFocusChip();
    }
    if (res.steered) {
      toast('적은 의견을 받았습니다. 지금 하는 일에 이어서 처리합니다.');
    } else {
      team.active = true;
      renderTeamHeaderState();
      toast('적은 의견대로 고쳐 달라고 보냈습니다.');
    }
  } catch (err) {
    if (team.sessionId === sid) toast(err.message, true);
  } finally {
    team.sending = false;
    team.sendingComments = false;
    if (sendBtn) sendBtn.disabled = false;
    if (team.sessionId === sid) renderTeamDiffCard();
  }
}

function renderDiffPreview(text) {
  const lines = String(text || '').split('\n');
  const limit = team.diffExpanded ? Math.min(lines.length, 4000) : Math.min(lines.length, DIFF_PREVIEW_LIMIT);
  const pre = el('pre', { class: 'diff' });
  const frag = document.createDocumentFragment();
  for (const line of lines.slice(0, limit)) {
    let cls = '';
    if (line.startsWith('diff --git ') || line.startsWith('+++ ') || line.startsWith('--- ')) cls = 'file';
    else if (line.startsWith('@@')) cls = 'hunk';
    else if (line.startsWith('+')) cls = 'add';
    else if (line.startsWith('-')) cls = 'del';
    frag.append(el('span', { class: cls, text: line }));
  }
  pre.append(frag);
  const parts = [pre];
  if (limit < Math.min(lines.length, 4000)) {
    parts.push(el('button', {
      type: 'button', class: 'more-btn', text: `더 보기 (${limit}/${Math.min(lines.length, 4000)}줄)`,
      on: { click: () => { team.diffExpanded = true; renderTeamDiffCard(); } },
    }));
  }
  return parts;
}

const BRANCH_CLOSED_KEY = 'vd-branch-closed';
function closedBranchCards() {
  try { return new Set(JSON.parse(localStorage.getItem(BRANCH_CLOSED_KEY)) || []); } catch (_) { return new Set(); }
}
function closeBranchCard(commit) {
  try { localStorage.setItem(BRANCH_CLOSED_KEY, JSON.stringify([...closedBranchCards(), commit].slice(-50))); } catch (_) {}
  renderTeamDiffCard();
}

// 지금 보여 줄 카드. 확인할 변경이 남아 있으면 그것부터 처리하게 하고, 브랜치에만 있는 결과는 그다음에 보인다.
function teamCardKinds(meta, card, active, closed) {
  const kinds = [];
  if (card) kinds.push('diff');
  else if (meta.has_unapplied_edits && !active) kinds.push('unknown');
  if (!card && (meta.pending_worktree_apply || (meta.pending_conflicts || []).length)) kinds.push('pending');
  else if (!card && meta.applied_commit && meta.applied_commit !== meta.worktree_commit && !closed.has(meta.applied_commit)) kinds.push('branch');
  if (meta.last_worktree_apply) kinds.push('undo');
  return kinds;
}

function renderTeamDiffCard() {
  const slot = $('team-diff-slot');
  if (!slot) return;
  const typing = slot.querySelector('.diff-comment-input');
  const hadFocus = typing && typing === document.activeElement;
  // 한글을 조합하는 중에 입력칸을 바꾸면 글자가 깨진다.
  team.diffCardWaiting = !!(hadFocus && team.commentComposing && team.commentDraft);
  if (team.diffCardWaiting) return;
  const at = hadFocus ? [typing.selectionStart, typing.selectionEnd, typing.scrollTop, slot.scrollTop] : null;
  const meta = (team.session && team.session.meta) || {};
  const draw = { diff: () => diffCardNode(team.diffCard), unknown: unknownCardNode, pending: () => pendingCardNode(meta), branch: () => branchCardNode(meta), undo: () => undoCardNode(meta) };
  const kinds = teamCardKinds(meta, team.diffCard, team.active, closedBranchCards());
  slot.hidden = !kinds.length;
  slot.replaceChildren(...kinds.map((k) => draw[k]()));
  const again = at && slot.querySelector('.diff-comment-input');
  if (again) {
    again.focus({ preventScroll: true });
    again.setSelectionRange(at[0], at[1]);
    again.scrollTop = at[2];
    slot.scrollTop = at[3];
  }
  syncTeamSide();
  renderCardBar(kinds);
}

// 대화 바로 아래의 한 줄. 변경 카드가 옆이나 아래에 있어 못 보고 지나치지 않게 한다.
function cardBarText(kinds, card) {
  if (kinds.includes('diff')) {
    const checked = card.probe_passed === true ? '검사 통과' : card.probe_passed === false ? '검사 실패' : '검사 안 함';
    return `바뀐 파일 ${(card.files || []).length}개 · ${checked} · 아직 내 폴더에 없음`;
  }
  if (kinds.includes('unknown')) return '확인하지 않은 변경이 남아 있습니다';
  return kinds.includes('pending') ? '내 폴더에는 아직 넣지 못했습니다' : '';
}

function renderCardBar(kinds) {
  const bar = $('team-card-bar');
  const text = cardBarText(kinds, team.diffCard);
  if (text === team.barSig) return;
  team.barSig = text;
  bar.hidden = !text;
  bar.replaceChildren(...(text ? [el('span', { text }), el('button', { type: 'button', class: 'primary', 'data-key': 'card:jump', text: '확인하기', on: { click: jumpToCard } })] : []));
}

function jumpToCard() {
  const card = $('team-diff-slot').querySelector('.diff-card');
  if (!card) return;
  card.tabIndex = -1;
  card.scrollIntoView({ block: 'start' });
  card.focus({ preventScroll: true });
}

function cardButton(text, cls, off, run) {
  return el('button', { type: 'button', class: cls, disabled: off || team.active || team.cardBusy, text, on: { click: run } });
}

// 멈추거나 실패한 요청이 남긴 변경이다. 무엇이 바뀌었는지 보여 줄 수 없으므로 반영은 권하지 않는다.
function unknownCardNode() {
  return el('section', { class: 'diff-card', 'aria-label': '확인하지 않은 변경' },
    el('div', { class: 'diff-card-head' },
      el('strong', { text: '확인하지 않은 변경이 남아 있습니다' }),
      el('span', { class: 'badge warn', text: '검사 안 함' }),
    ),
    el('p', { class: 'diff-note', text: '요청이 끝까지 가지 못해 고치다 만 파일이 작업용 사본에 있을 수 있습니다. 내 폴더는 바뀌지 않았습니다. 이어서 요청하면 마무리할 수 있고, 필요 없으면 폐기하세요.' }),
    el('div', { class: 'diff-actions' }, cardButton('폐기', 'danger', false, confirmTeamDiscard)),
  );
}

function pendingCardNode(meta) {
  const branch = meta.applied_branch || '별도 브랜치';
  const conflicts = meta.pending_conflicts || [];
  return el('section', { class: 'diff-card', 'aria-label': '내 폴더에 넣지 못한 변경' },
    el('div', { class: 'diff-card-head' },
      el('strong', { text: '내 폴더에는 아직 넣지 못했습니다' }),
      el('span', { class: 'badge warn', text: branch }),
    ),
    el('p', { class: 'diff-note', text: conflicts.length
      ? `다음 파일을 직접 고치셔서 덮어쓰지 않았습니다. 변경은 ${branch}에 저장돼 있습니다.`
      : `변경은 ${branch}에 저장돼 있습니다. 내 폴더에 다시 넣어 볼 수 있습니다.` }),
    conflicts.length ? el('ul', { class: 'diff-files' }, conflicts.map((p) => el('li', { class: 'diff-file-row' }, el('span', { class: 'diff-file-path', text: p })))) : null,
    conflicts.length ? el('p', { class: 'diff-note', text: '이 파일들을 고치기 전으로 되돌리거나 다른 곳에 옮겨 둔 뒤 다시 반영하세요.' }) : null,
    el('div', { class: 'diff-actions' },
      cardButton('내 폴더에 다시 반영', 'primary', meta.has_unapplied_edits, () => requestTeamApply('working_tree')),
      cardButton('닫기(브랜치에는 남음)', null, false, () => keepTeamBranch(meta.applied_commit)),
    ),
  );
}

function branchCardNode(meta) {
  const branch = meta.applied_branch || '별도 브랜치';
  return el('section', { class: 'diff-card', 'aria-label': '브랜치에만 저장된 변경' },
    el('p', { class: 'diff-note', text: `변경이 ${branch}에 저장돼 있습니다. 내 폴더에는 들어 있지 않습니다.` }),
    el('div', { class: 'diff-actions' },
      cardButton('내 폴더에도 반영', 'primary', meta.has_unapplied_edits, () => requestTeamApply('working_tree')),
      meta.applied_branch ? cardButton('브랜치 이름 복사', null, false, () => copyText('브랜치 이름을', branch)) : null,
      cardButton('닫기', null, false, () => closeBranchCard(meta.applied_commit)),
    ),
  );
}

function undoCardNode(meta) {
  const files = meta.last_worktree_apply.files || [];
  return el('section', { class: 'diff-card', 'aria-label': '마지막 반영' },
    el('div', { class: 'diff-card-head' },
      el('span', { class: 'diff-note', text: `내 폴더에 반영했습니다 · 파일 ${files.length}개`, title: files.join('\n') }),
      cardButton('마지막 반영 되돌리기', null, false, () => confirmTeamUndo(files)),
    ),
  );
}

function diffCardNode(d) {
  const files = Array.isArray(d.files) ? d.files : [];
  const blocked = Array.isArray(d.blocked) ? d.blocked : [];
  const notes = Array.isArray(d.notes) ? d.notes : [];
  const hasBlocked = blocked.length > 0;
  const probeBadge = d.probe_passed === true
    ? el('span', { class: 'badge pass', text: '검사 통과' })
    : d.probe_passed === false
      ? el('span', { class: 'badge fail', text: '검사 실패' })
      : el('span', { class: 'badge warn', text: '검사 안 함' });
  const kindMap = { added: '추가', modified: '수정', deleted: '삭제' };
  // 아래에서 내용까지 보여 주는 파일은 거기에 이름이 나오므로 여기에 또 적지 않는다.
  const fileDiffs = Array.isArray(d.file_diffs) ? d.file_diffs : [];
  const unseen = files.filter((f) => !fileDiffs.some((x) => x.path === f.path));
  const fileList = files.length
    ? unseen.length ? el('ul', { class: 'diff-files' }, unseen.map((f) => el('li', { class: 'diff-file-row' },
      el('div', { class: 'diff-file-info' },
        el('span', { class: 'badge info', text: kindMap[f.kind] || f.kind || '변경' }),
        el('span', { class: 'diff-file-path', text: f.path }),
        f.owner ? el('span', { class: 'pane-role', text: `@${f.owner}` }) : null,
      ),
      el('button', {
        type: 'button', class: 'chip-btn', text: '이 파일만 수정',
        on: { click: () => setFocusFile(f.path, f.owner) },
      }),
    ))) : ''
    : el('p', { class: 'diff-note', text: '변경된 파일이 없습니다.' });
  const kids = [
    el('div', { class: 'diff-card-head' },
      el('strong', { text: `바뀐 파일 ${files.length}개` }),
      probeBadge,
    ),
  ];
  if (hasBlocked) kids.push(el('div', { class: 'diff-blocked', role: 'alert', text: `지켜야 할 규칙을 어겨 내 폴더에 넣을 수 없습니다:\n${blocked.join('\n')}` }));
  if (d.probe_passed == null) kids.push(el('p', { class: 'diff-unchecked', text: '이 변경이 실제로 동작하는지 확인하지 않았습니다.' }));
  if (d.probe_summary) kids.push(el('p', { class: 'diff-note', text: `검사: ${d.probe_summary}` }));
  kids.push(el('p', { class: 'diff-note', text: d.audit_summary ? `동료 검토: 있음 · ${d.audit_summary}` : '동료 검토: 없음' }));
  for (const n of notes) kids.push(el('p', { class: 'diff-note', text: n }));
  // 다 보지 못한 파일은 반영 단추 바로 위에서 알린다.
  const warn = unseenWarning(unseenFiles(files, fileDiffs), files.length);
  if (warn) kids.push(warn);
  const off = hasBlocked || !files.length;
  const branch = (team.session && team.session.meta && team.session.meta.applied_branch) || '새 브랜치';
  kids.push(el('div', { class: 'apply-choices' },
    cardButton('내 폴더에 반영', 'primary', off, () => requestTeamApply('working_tree')),
    el('span', { class: 'diff-note', text: '열어 둔 폴더의 파일을 바로 바꿉니다. 나중에 되돌릴 수 있습니다.' }),
    cardButton('별도 브랜치에만 저장', null, off, () => requestTeamApply('branch')),
    el('span', { class: 'diff-note', text: `내 폴더는 그대로 두고 ${branch}에만 남깁니다. 나중에 내 폴더에 넣을 수 있습니다.` }),
    cardButton('폐기', 'danger', false, confirmTeamDiscard),
    el('span', { class: 'diff-note', text: '이 변경을 버립니다.' }),
  ));
  kids.push(fileList);
  let renderedCommentIds = new Set();
  let draftRendered = false;
  if (fileDiffs.length) {
    const rendered = renderStructuredFileDiffs(fileDiffs, { mode: team.diffViewMode, interactive: true });
    const toolbar = el('div', { class: 'diff-toolbar' },
      renderDiffModeToggle(team.diffViewMode, (mode) => {
        team.diffViewMode = mode;
        renderTeamDiffCard();
      }),
      el('span', { class: 'diff-hint', text: '줄 번호를 누르면 그 줄에 의견을 적을 수 있습니다' }),
    );
    renderedCommentIds = rendered.renderedCommentIds;
    draftRendered = rendered.draftRendered;
    kids.push(el('details', {
      class: 'diff-preview-box',
      open: team.diffBoxOpen,
      on: { toggle: (e) => { team.diffBoxOpen = e.target.open; } },
    },
    el('summary', { text: `바뀐 내용 보기 (파일 ${fileDiffs.length}개)` }),
    toolbar,
    ...rendered.nodes));
  } else if (d.diff_preview) {
    kids.push(el('details', { class: 'diff-preview-box' },
      el('summary', { text: '바뀐 내용 보기' }),
      ...renderDiffPreview(d.diff_preview),
    ));
  }
  if (team.reviewComments.length || (team.commentDraft && !draftRendered)) {
    const orphans = team.reviewComments.filter((c) => !renderedCommentIds.has(c.id));
    if (team.reviewComments.length) {
      kids.push(el('div', { class: 'diff-review-bar' },
        el('span', { class: 'badge info', text: `적은 의견 ${team.reviewComments.length}개` }),
        el('button', {
          type: 'button',
          class: 'primary',
          disabled: team.sending || team.sendingComments,
          text: team.sendingComments ? '보내는 중…' : '의견대로 고쳐 달라고 하기',
          on: { click: sendReviewComments },
        }),
      ));
    }
    if (orphans.length || (team.commentDraft && !draftRendered)) {
      const orphanKids = orphans.map((c) => (
        team.commentDraft && team.commentDraft.editId === c.id ? renderCommentDraftForm() : renderSavedCommentItem(c)
      ));
      if (team.commentDraft && !draftRendered && !orphans.some((c) => c.id === team.commentDraft.editId)) {
        orphanKids.push(renderCommentDraftForm());
      }
      kids.push(el('div', { class: 'diff-orphan-comments' }, orphanKids));
    }
  }
  return el('section', { class: 'diff-card', 'aria-label': '바뀐 내용 확인' }, ...kids);
}

function setFocusFile(path, owner) {
  team.focusPath = path;
  renderFocusChip();
  const input = $('team-input');
  if (!input) return;
  const target = owner || selectedHealthyAgents()[0] || '';
  const prefix = target ? `@${target} ${path} ` : `${path} `;
  // 적던 글은 남기고, 앞서 다른 파일을 골라 붙은 머리말만 바꾼다.
  const typed = team.focusPrefix && input.value.startsWith(team.focusPrefix) ? input.value.slice(team.focusPrefix.length) : input.value;
  team.focusPrefix = prefix;
  input.value = prefix + typed;
  input.focus();
  input.setSelectionRange(input.value.length, input.value.length);
  toast(`이 파일만 고치게 합니다: ${path}`);
}

function renderFocusChip() {
  const chip = $('team-focus-chip');
  const label = $('team-focus-label');
  if (!chip || !label) return;
  if (!team.focusPath) {
    chip.hidden = true;
    label.textContent = '';
    return;
  }
  chip.hidden = false;
  label.textContent = `이 파일만: ${team.focusPath}`;
}

function setTeamMode(mode) {
  team.mode = mode;
  for (const btn of document.querySelectorAll('#team-modes .mode-chip')) {
    btn.setAttribute('aria-pressed', btn.dataset.mode === mode ? 'true' : 'false');
  }
  showModeHelp(mode);
}

// 고른 방식이 무엇을 하는지 한 줄로 보인다. 다른 방식에 올려 보거나 초점을 두면 그 설명을 먼저 보여 준다.
function showModeHelp(mode) {
  for (const s of $('team-mode-help').children) s.hidden = s.dataset.mode !== mode;
}

function insertMention(provider) {
  const input = $('team-input');
  if (!input) return;
  const token = `@${provider} `;
  const start = input.selectionStart ?? input.value.length;
  const end = input.selectionEnd ?? input.value.length;
  const before = input.value.slice(0, start);
  const after = input.value.slice(end);
  const spacer = before && !/\s$/.test(before) ? ' ' : '';
  input.value = before + spacer + token + after;
  const caret = (before + spacer + token).length;
  input.focus();
  input.setSelectionRange(caret, caret);
}

// 카드의 단추가 쓰는 요청. 거절돼도 서버가 카드를 바꿔 놓았을 수 있어 늘 다시 읽는다.
async function postTeamCard(action, body) {
  const sid = team.sessionId;
  if (!sid || team.cardBusy) return null;
  team.cardBusy = true;
  renderTeamDiffCard();
  let res = null;
  try {
    res = (await apiJson('POST', `/api/team/session/${encodeURIComponent(sid)}/${action}`, body)) || {};
  } catch (e) {
    toast(e.message, true);
  }
  team.cardBusy = false;
  if (team.sessionId === sid) {
    await refreshTeamSessionQuiet(sid);
    if (!team.diffCard) clearTeamReviewComments();
    loadTeamSessions(team.repo, team.sessionId);
  }
  renderTeamDiffCard();
  return res;
}

// consent: 사용자가 확인 창에서 고른 것. 'wip'은 검사 실패, 'unchecked'는 검사하지 않은 변경.
async function requestTeamApply(strategy, consent) {
  const d = team.diffCard;
  if (!consent && d && d.probe_passed === false) {
    confirmTeamWipApply(strategy);
    return;
  }
  if (!consent && d && d.probe_passed == null) {
    confirmTeamUncheckedApply(strategy, d);
    return;
  }
  const res = await postTeamCard('apply', { strategy, allow_wip: consent === 'wip', ...(consent === 'unchecked' ? { allow_unchecked: true } : {}) });
  if (!res) return;
  toast((res.applied_to_worktree ? '내 폴더에 반영했습니다' : `${res.branch}에 저장했습니다. 내 폴더는 그대로입니다`) + (res.wip ? ' [WIP]' : ''));
}

function confirmTeamUncheckedApply(strategy, d) {
  confirmDialog({
    title: '검사하지 않은 변경을 적용할까요?',
    text: `이 변경이 실제로 동작하는지 확인하지 않았습니다.\n동료 검토: ${d.audit_summary ? '있음' : '없음'}`,
    ok: strategy === 'branch' ? '브랜치에 저장' : '내 폴더에 반영',
    destructive: true,
    run: async () => {
      await requestTeamApply(strategy, 'unchecked');
      return true;
    },
  });
}

function confirmTeamWipApply(strategy) {
  confirmDialog({
    title: '검사에 실패한 변경을 적용할까요?',
    text: '자동 검사를 통과하지 못했습니다. 계속하면 저장 기록의 제목에 아직 끝나지 않았다는 표시([WIP])가 붙습니다.',
    ok: strategy === 'branch' ? '그래도 브랜치에 저장' : '그래도 내 폴더에 반영',
    destructive: true,
    run: async () => {
      await requestTeamApply(strategy, 'wip');
      return true;
    },
  });
}

async function keepTeamBranch(commit) {
  if (await postTeamCard('keep_branch', {})) closeBranchCard(commit);
}

function confirmTeamUndo(files) {
  const shown = files.slice(0, 10).map((p) => `- ${p}`).join('\n');
  confirmDialog({
    title: '마지막 반영을 되돌릴까요?',
    text: `내 폴더의 파일을 반영하기 전으로 되돌립니다. 변경은 브랜치에 남아 있어 다시 반영할 수 있습니다.\n${shown}${files.length > 10 ? `\n외 ${files.length - 10}개` : ''}`,
    ok: '되돌리기',
    destructive: true,
    run: async () => {
      if (await postTeamCard('undo', {})) toast('마지막 반영을 되돌렸습니다');
      return true;
    },
  });
}

function confirmTeamDiscard() {
  confirmDialog({
    title: '변경을 폐기할까요?',
    text: '아직 반영하지 않은 변경을 버립니다. 다시 살릴 수 없습니다. 이미 브랜치에 저장했거나 내 폴더에 반영한 것은 그대로 남습니다.',
    ok: '폐기',
    destructive: true,
    run: async () => {
      if (await postTeamCard('discard', {})) toast('변경을 폐기했습니다.');
      return true;
    },
  });
}

function syncSendButton() {
  const btn = $('team-send');
  if (btn) btn.disabled = team.sending || connLost();
}

async function sendTeamMessage(e) {
  if (e) e.preventDefault();
  if (team.sending) return;
  const input = $('team-input');
  const text = (input.value || '').trim();
  if (!text) return;
  if (connLost()) {
    toast('보드에 연결되지 않아 보내지 못했습니다. 적은 글은 그대로 둡니다.', true);
    return;
  }
  const extra = { models: teamModels() };
  if (team.focusPath) extra.focus_path = team.focusPath;
  if (!await postTeamMessage(text, team.mode, selectedHealthyAgents(), extra)) return;
  if (input.value.trim() === text) input.value = '';
  if (team.focusPath) {
    team.focusPath = '';
    renderFocusChip();
  }
}

// 보냈으면 참. 실패하면 이유를 알리고 거짓을 돌려줘, 적은 글을 지우지 않게 한다.
async function postTeamMessage(text, mode, agents, extra) {
  team.sending = true;
  syncSendButton();
  try {
    if (!team.sessionId && !await createTeamSession(true)) return false;
    const payload = { text, mode, ...extra };
    if (agents.length) payload.agents = agents;
    const seen = team.statusSeq;
    const res = await apiJson('POST', `/api/team/session/${encodeURIComponent(team.sessionId)}/send`, payload);
    if (res.steered) {
      toast('지금 답이 끝나면 이어서 처리합니다');
    } else if (seen === team.statusSeq) {
      // 답이 아주 빨리 끝나 끝났다는 소식이 먼저 왔으면, 일하는 중으로 되돌리지 않는다.
      team.active = true;
      renderTeamHeaderState();
    }
    if (!res.steered && team.session) {
      // 실패했을 때 같은 방식과 같은 에이전트로 다시 보낼 수 있게 기억한다.
      team.session.mode = mode;
      if (team.session.meta && agents.length) team.session.meta.agents = agents;
    }
    return true;
  } catch (err) {
    toast(err.message, true);
    return false;
  } finally {
    team.sending = false;
    syncSendButton();
  }
}

// 답이 멈추는 바람에 쓰이지 못한 말을 입력칸에 되돌린다.
function restoreUnsent(list) {
  const text = (Array.isArray(list) ? list : []).filter((t) => typeof t === 'string' && t.trim()).join('\n');
  const input = $('team-input');
  if (!text || !input) return;
  if (input.value.trim()) {
    toast('답하는 동안 보낸 말은 전해지지 않았습니다. 대화에 남은 글을 보고 다시 보내세요.', true);
    return;
  }
  input.value = text;
  toast('답하는 동안 보낸 말이 전해지지 않아 입력칸에 되돌려 놓았습니다.');
}

async function stopTeamTurn() {
  if (!team.sessionId) return;
  try {
    await apiJson('POST', `/api/team/session/${encodeURIComponent(team.sessionId)}/stop`, {});
    toast('멈추는 중입니다');
  } catch (e) {
    toast(e.message, true);
  }
}

function wireTeamWorkspace() {
  const onViewTabKey = (e) => {
    const order = ['team', 'board'];
    const idx = order.indexOf(team.activeView);
    let next = -1;
    if (e.key === 'ArrowRight') next = (idx + 1) % order.length;
    else if (e.key === 'ArrowLeft') next = (idx - 1 + order.length) % order.length;
    else if (e.key === 'Home') next = 0;
    else if (e.key === 'End') next = order.length - 1;
    if (next < 0) return;
    e.preventDefault();
    switchView(order[next]);
    $(`tab-${order[next]}`).focus();
  };
  $('tab-team').addEventListener('click', () => switchView('team'));
  $('tab-board').addEventListener('click', () => switchView('board'));
  $('tab-team').addEventListener('keydown', onViewTabKey);
  $('tab-board').addEventListener('keydown', onViewTabKey);
  $('team-repo').addEventListener('change', (e) => {
    const nextRepo = e.target.value;
    if (nextRepo === team.repo) return;
    team.repo = nextRepo;
    swapTeamReviewComments(null);
    team.sessionId = null;
    team.explicitToggled = false;
    closeTeamStream();
    loadTeamSessions(nextRepo, null);
  });
  $('team-session').addEventListener('change', (e) => selectTeamSession(e.target.value));
  $('team-new').addEventListener('click', () => createTeamSession(false));
  $('team-stop').addEventListener('click', stopTeamTurn);
  $('team-session-q').addEventListener('input', renderTeamSessionSelect);
  $('team-rename').addEventListener('click', openTeamRename);
  $('team-delete').addEventListener('click', () => confirmTeamDelete(false));
  $('rename-form').addEventListener('submit', submitTeamRename);
  $('rename-cancel').addEventListener('click', () => $('rename-dialog').close());
  $('team-composer').addEventListener('submit', sendTeamMessage);
  $('team-input').addEventListener('keydown', (e) => {
    if (e.isComposing || e.keyCode === 229) return;
    if ((e.key === 'Enter' && !e.shiftKey) || ((e.metaKey || e.ctrlKey) && e.key === 'Enter')) {
      e.preventDefault();
      sendTeamMessage();
    }
  });
  for (const btn of document.querySelectorAll('#team-modes .mode-chip')) {
    btn.addEventListener('click', () => setTeamMode(btn.dataset.mode));
    for (const ev of ['mouseenter', 'focus']) btn.addEventListener(ev, () => showModeHelp(btn.dataset.mode));
    for (const ev of ['mouseleave', 'blur']) btn.addEventListener(ev, () => showModeHelp(team.mode));
  }
  wireMenu('settings-btn', 'settings-menu');
  wireMenu('team-more', 'team-menu');
  NARROW.addEventListener('change', syncTeamSide);
  // 다른 창에서 로그인하거나 설치하고 돌아왔을 수 있다.
  $('doctor-dialog').addEventListener('close', reloadTeamHealth);
  window.addEventListener('focus', () => {
    if (team.activeView === 'team' && !state.denied && !state.failures) reloadTeamHealth();
  });
  $('team-focus-clear').addEventListener('click', () => {
    team.focusPath = '';
    renderFocusChip();
  });
  const tl = $('team-timeline');
  const jump = $('team-timeline-jump');
  // 창 크기나 입력칸 높이가 바뀌어도 맨 아래를 보고 있었으면 계속 맨 아래를 보인다.
  let shown = '';
  const tlSize = () => `${tl.clientWidth}x${tl.clientHeight}`;
  new ResizeObserver(() => {
    shown = tlSize();
    if (team.timelinePinned && team.messages.length) tl.scrollTop = tl.scrollHeight;
  }).observe(tl);
  tl.addEventListener('scroll', () => {
    // 칸 크기가 바뀌며 저절로 생긴 움직임은 사용자가 위로 올린 것이 아니다.
    if (shown !== tlSize()) return;
    team.timelinePinned = isNearBottom(tl);
    jump.hidden = team.timelinePinned;
  });
  jump.addEventListener('click', () => {
    team.timelinePinned = true;
    tl.scrollTop = tl.scrollHeight;
    jump.hidden = true;
  });
  const slot = $('team-diff-slot');
  slot.addEventListener('compositionstart', () => { team.composing = true; });
  slot.addEventListener('compositionend', () => {
    team.composing = false;
    // 마지막 글자가 적던 글에 담긴 다음에, 미뤄 둔 것이 있으면 그린다.
    setTimeout(refreshTeamDiffCard, 0);
  });
  let savedView = 'team';
  try { savedView = localStorage.getItem('vd-view') || 'team'; } catch (_) {}
  switchView(savedView === 'board' ? 'board' : 'team');
}

document.addEventListener('DOMContentLoaded', () => {
  keepToken();
  window.addEventListener('storage', resumeLogin);
  try { applyTheme(localStorage.getItem('vd-theme') || 'auto'); } catch (_) { applyTheme('auto'); }
  wireTeamWorkspace();
  $('theme-btn').addEventListener('click', cycleTheme);
  renderNotifyButton();
  $('notify-btn').addEventListener('click', toggleNotify);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) return;
    state.news = '';
    renderTitle();
  });
  $('new-task').addEventListener('click', openNew);
  $('repos-btn').addEventListener('click', () => openRepos());
  $('doctor-btn').addEventListener('click', openDoctor);
  $('logout-btn').addEventListener('click', logout);
  $('onboard-repo').addEventListener('click', () => openRepos());
  $('onboard-agents').addEventListener('click', openAgentMenu);
  $('onboard-doctor').addEventListener('click', openDoctor);
  $('onboard-new').addEventListener('click', openNew);
  $('claude-form').addEventListener('submit', submitClaudeEnable);
  $('claude-off').addEventListener('click', () => disableProvider(enableTarget, 'claude-dialog', 'claude-error'));
  $('local-off').addEventListener('click', () => disableProvider('local', 'local-dialog', 'local-error'));
  $('claude-cancel').addEventListener('click', () => $('claude-dialog').close());
  $('local-form').addEventListener('submit', submitLocalEnable);
  $('local-cancel').addEventListener('click', () => $('local-dialog').close());
  $('doctor-refresh').addEventListener('click', refreshDoctor);
  $('doctor-close').addEventListener('click', () => $('doctor-dialog').close());
  $('filter-repo').addEventListener('change', (e) => { state.filterRepo = e.target.value; renderBoard(true); });
  $('filter-q').addEventListener('input', (e) => { state.filterQ = e.target.value; renderBoard(true); });
  $('repo-form').addEventListener('submit', saveRepo);
  $('repo-close').addEventListener('click', () => $('repo-dialog').close());
  $('repo-reset').addEventListener('click', resetRepoForm);
  $('r-check').addEventListener('click', checkRepo);
  for (const r of document.querySelectorAll('input[name="r-class"]')) r.addEventListener('change', syncRepoForm);
  for (const r of document.querySelectorAll('input[name="r-cloud"]')) r.addEventListener('change', () => setClouds(exclusiveClouds(checkedClouds(), r.value)));
  $('new-form').addEventListener('submit', submitNew);
  $('new-cancel').addEventListener('click', () => $('new-dialog').close());
  $('draft-btn').addEventListener('click', makeDraft);
  $('f-spec').addEventListener('input', schedulePreview);
  $('confirm-cancel').addEventListener('click', () => $('confirm-dialog').close());
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && state.selected && !document.querySelector('dialog[open], :popover-open')) { closeDetail(); return; }
    if (e.defaultPrevented || e.metaKey || e.ctrlKey || e.altKey || document.querySelector('dialog[open]')) return;
    const tag = e.target && e.target.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target && e.target.isContentEditable)) return;
    if (e.key === 'n') { e.preventDefault(); openNew(); }
    else if (e.key === 'r') { e.preventDefault(); openRepos(); }
    else if (e.key === '/') {
      e.preventDefault();
      if (team.activeView === 'team') $('team-input').focus();
      else $('filter-q').focus();
    }
    else if (e.key === '?') { e.preventDefault(); toast('단축키: n 새 작업 · r 저장소 · / 입력·검색 · 1~4 상세 탭 · Esc 상세 닫기'); }
    else if (team.activeView === 'board' && state.selected && ['1', '2', '3', '4'].includes(e.key)) {
      const order = ['checks', 'diff', 'log', 'notes'];
      state.tab = order[Number(e.key) - 1];
      renderDetail();
    }
  });
  loop();
});
