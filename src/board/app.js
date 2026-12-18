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
  etag: '', fetchLimit: 100, endedShown: 40, diffLimit: 1000, diffViewMode: 'unified', filterRepo: '', filterQ: '',
  detailDeferred: false, lastFocus: null,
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

async function api(method, path, body, extraHeaders) {
  const opts = { method, credentials: 'same-origin', headers: { ...(extraHeaders || {}) } };
  if (method !== 'GET') {
    opts.headers['X-VeriDeck'] = '1';
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body || {});
  }
  const r = await fetch(path, opts);
  if (r.status === 304) return { __notModified: true };
  let v = null;
  try { v = await r.json(); } catch (_) { v = null; }
  if (r.status === 403 && path.startsWith('/api/state')) {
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
  if (s < 60) return `${s}초 전`;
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
  }
  if (t.status === 'awaiting_approval' && !t.gone) {
    b.push(el('button', { type: 'button', class: 'primary', 'data-key': key('approve'), text: '승인', on: { click: () => confirmApprove(t) } }));
  }
  if (t.status === 'awaiting_approval' || t.status === 'interrupted') {
    b.push(el('button', { type: 'button', class: 'danger', 'data-key': key('reject'), text: '반려', on: { click: () => confirmReject(t) } }));
  }
  if (ENDED.includes(t.status)) {
    b.push(el('button', { type: 'button', class: 'danger', 'data-key': key('purge'), text: '기록 지우기', on: { click: () => confirmPurge(t) } }));
  }
  if (where === 'detail' && detail && detail.spec_toml) {
    b.push(el('button', { type: 'button', 'data-key': key('clone'), text: '이 명세로 새 작업', on: { click: () => cloneFromDetail(detail) } }));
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

function renderHeader(d) {
  const runningCount = d.tasks.filter((t) => t.status === 'running').length;
  const maxRun = d.max_running || 3;
  $('run-quota').textContent = `실행 ${runningCount}/${maxRun}`;
  const cb = $('claude-btn');
  cb.textContent = d.claude ? 'Claude 켜짐' : 'Claude 꺼짐';
  cb.className = d.claude ? 'badge pass' : '';
  const lb = $('local-btn');
  if (lb) {
    lb.textContent = d.local ? '로컬 켜짐' : '로컬 꺼짐';
    lb.className = d.local ? 'badge pass' : '';
  }
  const hud = $('provider-hud');
  if (hud) {
    const items = [
      ['CLD', 'claude', !!d.claude, () => openProviderDialog('claude')],
      ['GPT', 'codex', !!d.codex, () => openProviderDialog('codex')],
      ['GEM', 'gemini', !!d.gemini, () => openProviderDialog('gemini')],
      ['LOC', 'local', !!d.local, () => openLocalDialog()],
    ];
    hud.replaceChildren(...items.map(([tag, name, on, fn]) => el('button', {
      type: 'button', class: `hud-btn ${on ? 'on' : 'off'}`, 'data-key': `hud:${name}`,
      title: `${name}: ${on ? '켜짐' : '꺼짐'}`,
      text: `${on ? '●' : '○'} ${tag}`,
      on: { click: fn },
    })));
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
  const sig = JSON.stringify([d.tasks, d.launches, d.repos, d.claude, d.local, d.codex, d.gemini, d.local_endpoint, state.selected, state.endedShown, state.filterRepo, state.filterQ, Math.floor(Date.now() / 30000)]);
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
  for (const [name, items] of Object.entries(cols)) {
    const col = document.querySelector(`.column[data-col="${name}"]`);
    const shown = name === 'ended' ? items.slice(0, state.endedShown) : items;
    col.querySelector('.count').textContent = String(items.length);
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
  const key = `${t.updated}|${t.status}|${t.now}`;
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
        el('span', { class: 'cond', text: `교차 감사 (${r.review.reviewer})` }),
        el('span', { class: `badge ${revPass ? 'pass' : 'manual'}`, text: revPass ? '이상 없음' : '주의 필요' })));
    box.append(el('p', { class: 'note', text: r.review.summary }));
    if (r.review.concerns && r.review.concerns.length) {
      box.append(el('ul', { class: 'files' }, r.review.concerns.map((item) => el('li', { text: item }))));
    }
    out.push(box);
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
  if (fileDiffs.length) {
    out.push(el('div', { class: 'diff-toolbar' },
      renderDiffModeToggle(state.diffViewMode, (mode) => {
        state.diffViewMode = mode;
        renderDetail();
      }),
    ));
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
  if (lines.length > max && limit >= max) out.push(el('p', { class: 'note', text: `${lines.length - max}줄은 생략했습니다. 전체는 verideck show로 보세요.` }));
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
    out.push(el('div', { class: 'section-title', text: `교차 감사 (${r.review.reviewer})` }));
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
  try {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      await navigator.clipboard.writeText(val);
      toast(`${label} 복사했습니다: ${val}`);
    } else {
      toast(`${label}: ${val}`);
    }
  } catch (_) {
    toast(`${label}: ${val}`);
  }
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
  const copyBtns = [el('button', { type: 'button', class: 'chip-btn', 'data-key': `copy:id:${r.id}`, text: 'ID 복사', on: { click: () => copyText('작업 번호', r.id) } })];
  if (r.commit || r.status === 'awaiting_approval' || r.status === 'done') {
    copyBtns.push(el('button', { type: 'button', class: 'chip-btn', 'data-key': `copy:br:${r.id}`, text: '브랜치 복사', on: { click: () => copyText('브랜치 이름', `verideck/${r.id}`) } }));
  }
  keepFocus(() => box.replaceChildren(
    el('div', { class: 'head' }, el('h2', { text: r.title }), el('button', { type: 'button', text: '닫기', 'aria-label': '상세 닫기', 'data-key': 'detail:close', on: { click: closeDetail } })),
    el('div', { class: 'meta' }, `${d.gone ? '폴더 지워짐' : d.state} · ${r.repo} · ${d.agent}${model} · ${r.rounds}차 / 최대 ${r.max_rework + 1}차 · 작업 ${r.id} `, ...copyBtns),
    el('div', { class: 'buttons' }, actionButtons({ ...t, status: r.status, gone: d.gone, title: r.title, id: r.id }, 'detail', d)),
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
    toast(e.message, true);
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

function confirmSwap(t) {
  confirmDialog({
    title: '원자적 담당 교체(핫스왑)',
    text: `"${t.title}"을(를) 안전하게 멈춘 뒤 Handoff 체크포인트를 남기고 새 담당으로 이어서 실행합니다.`,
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

function cloneFromDetail(d) {
  const r = d.record;
  openNew();
  if ([...$('f-repo').options].some((o) => o.value === r.repo)) $('f-repo').value = r.repo;
  $('f-model').value = r.model || '';
  $('f-rework').value = String(r.max_rework ?? 2);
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
  $('claude-title').textContent = `${label} 켜기`;
  $('claude-enable-ok').textContent = `동의하고 ${label} 켜기`;
  $('claude-notice').textContent = notices[name] || '';
  $('claude-accept').checked = false;
  $('claude-error').textContent = '';
  $('claude-dialog').showModal();
}
function openClaudeDialog() {
  openProviderDialog('claude');
}

async function submitClaudeEnable(e) {
  e.preventDefault();
  $('claude-error').textContent = '';
  const btn = $('claude-enable-ok');
  btn.disabled = true;
  try {
    const r = await apiJson('POST', '/api/enable', { agent: enableTarget, accept: $('claude-accept').checked });
    $('claude-dialog').close();
    toast(r.message || '공급자를 켰습니다.');
    state.etag = '';
    await poll();
    if ($('new-dialog').open) openNew();
    if (team.repo) loadTeamSessions(team.repo, team.sessionId);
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
  $('local-error').textContent = '';
  $('local-dialog').showModal();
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
    toast(r.message || '로컬 모델(local)을 켰습니다.');
    state.etag = '';
    await poll();
    if ($('new-dialog').open) openNew();
    if (team.repo) loadTeamSessions(team.repo, team.sessionId);
  } catch (err) {
    $('local-error').textContent = err.message;
  } finally {
    btn.disabled = false;
  }
}

async function openDoctor() {
  $('doctor-error').textContent = '';
  $('doctor-meta').textContent = '격리 백엔드와 로그인 상태를 점검하는 중…';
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
    $('doctor-meta').textContent = `백엔드: ${rep.backend || '-'} · OS: ${rep.os || '-'}`;
    const list = el('ul', {}, (rep.items || []).map((i) => el('li', {
      class: i.ok ? '' : 'warn',
      text: `${i.off ? '-' : i.ok ? '✓' : '✗'} ${i.name}: ${i.detail}`,
    })));
    const parts = [list];
    if (rep.ignored_env && rep.ignored_env.length) {
      parts.push(el('p', { class: 'help', text: `claude에 넘기지 않는 환경변수: ${rep.ignored_env.join(', ')}` }));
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
    el('button', { type: 'button', class: 'chip-btn', text: 'Claude 켜기', on: { click: openClaudeDialog } })]));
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
  try {
    const r = await apiJson('POST', '/api/run', body);
    $('new-dialog').close();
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
      el('span', { class: 'meta', text: [`등급: ${CLASS_NAME[r.class] || r.class}`, r.class === 'private' ? `Claude: ${r.claude ? '보냄' : '보내지 않음'}` : '', `설치: ${r.install.length ? r.install.join(', ') : '안 함'}`, r.tools.length ? `도구 ${r.tools.length}개` : '', (r.secret_globs || []).length ? `기밀 규칙 ${r.secret_globs.length}개` : ''].filter(Boolean).join(' · ') })),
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
    hint.replaceChildren(`현재 보드를 연 저장소(${cwd}) `, el('button', {
      type: 'button', class: 'chip-btn', text: '채우기',
      on: { click: () => { $('r-path').value = cwd; checkRepo(); } },
    }));
  } else {
    hint.hidden = true;
    hint.replaceChildren();
  }
  for (const r of document.querySelectorAll('input[name="r-class"], input[name="r-claude"]')) r.checked = false;
  $('r-keys').checked = false;
  $('r-trust').checked = false;
  $('r-settings').hidden = true;
  $('r-install').value = '';
  $('r-tools').value = '';
  $('r-secrets').value = '';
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
  $('r-secrets').value = (r.secret_globs || []).join('\n');
}
function secretGlobsInput() {
  return $('r-secrets').value.split('\n').map((x) => x.trim()).filter(Boolean);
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
    syncRepoForm();
    return f;
  } catch (e) {
    if (seq !== repoForm.seq) return null;
    repoForm.checked = '';
    repoForm.found = null;
    $('r-found').replaceChildren();
    $('repo-error').textContent = e.message;
    return null;
  } finally {
    if (seq === repoForm.seq) $('r-check').disabled = false;
  }
}

function addInstallChip(value) {
  return el('button', {
    type: 'button', class: 'chip-btn', text: '적용',
    on: { click: () => { $('r-install').value = value; } },
  });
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
  const claude = document.querySelector('input[name="r-claude"]:checked');
  if (cls.value === 'private' && !claude) { $('repo-error').textContent = '이 저장소의 코드를 Claude에 보낼지 고르세요.'; return; }
  const body = {
    path: $('r-path').value.trim(),
    class: cls.value,
    claude: cls.value === 'private' ? claude.value === 'yes' : null,
    install: $('r-install').value.split(',').map((x) => x.trim()).filter(Boolean),
    tools: $('r-tools').value.split('\n').map((x) => x.trim()).filter(Boolean),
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
    resetRepoForm();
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

async function poll() {
  if (state.denied) return;
  try {
    const headers = state.etag ? { 'If-None-Match': state.etag } : {};
    const res = await api('GET', `/api/state?limit=${state.fetchLimit}`, null, headers);
    if (!res.__notModified) {
      state.etag = res.__etag || '';
      state.data = res.value;
    }
    const c = $('conn');
    c.textContent = '연결됨';
    c.className = 'conn ok';
    if (state.failures >= LOST_AFTER) showBanner('');
    state.failures = 0;
    renderBoard();
    syncTeamReposFromState();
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

async function logout() {
  try {
    await apiJson('POST', '/api/logout', {});
    state.denied = true;
    closeTeamStream();
    if (sseSource) {
      sseSource.close();
      sseSource = null;
    }
    showBanner('로그아웃했습니다. 다시 열려면 터미널에서 verideck board를 실행하세요.');
  } catch (e) {
    toast(e.message, true);
  }
}

let sseSource = null;
function startSse() {
  if (state.denied || typeof EventSource === 'undefined' || sseSource) return;
  try {
    sseSource = new EventSource(`/api/events/stream?limit=${state.fetchLimit}`);
    sseSource.addEventListener('state', async (ev) => {
      try {
        state.data = JSON.parse(ev.data);
        const c = $('conn');
        c.textContent = '실시간 연결됨';
        c.className = 'conn ok';
        if (state.failures >= LOST_AFTER) showBanner('');
        state.failures = 0;
        renderBoard();
        syncTeamReposFromState();
        await loadDetail(false);
      } catch (_) {}
    });
    sseSource.onerror = () => {
      if (sseSource) {
        sseSource.close();
        sseSource = null;
      }
    };
  } catch (_) {
    sseSource = null;
  }
}

async function loop() {
  startSse();
  if (!sseSource) await poll();
  if (!state.denied) setTimeout(loop, sseSource ? POLL_MS * 3 : POLL_MS);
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

// ---- 팀 워크스페이스 ----

const TEAM_PROVIDERS = ['claude', 'local', 'gemini', 'codex'];
const TEAM_LABELS = { claude: 'Claude', local: 'Local', gemini: 'Gemini', codex: 'Codex' };
const PANE_RING_MAX = 32768;
const TOOL_RING_MAX = 30;
const DIFF_PREVIEW_LIMIT = 400;
const TEAM_STATUS_TEXT = {
  idle: ['대기', ''],
  running: ['실행 중', 'info'],
  stopping: ['중단 중', 'warn'],
  thinking: ['생각 중', 'info'],
  waiting: ['병합 대기', 'info'],
  done: ['완료', 'pass'],
  stopped: ['중단됨', 'warn'],
  degraded: ['제외됨', 'warn'],
  error: ['오류', 'fail'],
};

const team = {
  activeView: 'team',
  repo: '',
  reposSig: '',
  sessionId: null,
  session: null,
  sessions: [],
  health: [],
  headDrifted: false,
  planMd: '',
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
  sendingComments: false,
  selectedAgents: new Set(),
  explicitToggled: false,
  mode: 'auto',
  focusPath: '',
  active: false,
  sending: false,
  es: null,
  reconnectTimer: 0,
  reconnectAttempt: 0,
  timelinePinned: true,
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
  const v = Number(n) || 0;
  if (v <= 0) return '0 tok';
  if (v >= 1000) return `${(v / 1000).toFixed(1)}k tok`;
  return `${v} tok`;
}

function formatElapsed(ms) {
  const v = Number(ms) || 0;
  if (v <= 0) return '0.0s';
  if (v < 60000) return `${(v / 1000).toFixed(1)}s`;
  const m = Math.floor(v / 60000);
  const s = Math.floor((v % 60000) / 1000);
  return `${m}m ${s}s`;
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
    return r ? r.slice(0, 24) : '성능 저하';
  }
  const r = String(item.reason || '');
  if (r.includes('기밀')) return '기밀 차단';
  if (r.includes('로그인') || r.toLowerCase().includes('auth')) return '로그인 필요';
  if (r.includes('미설치') || r.toLowerCase().includes('not found')) return '미설치';
  if (!item.enabled) return '꺼짐';
  if (r.includes('허용')) return '미허용';
  return r ? r.slice(0, 24) : '사용 불가';
}

function healthyProviders() {
  return team.health.filter((h) => h.enabled && h.healthy && !h.degraded).map((h) => h.provider);
}

function selectedHealthyAgents() {
  const ok = healthyProviders();
  if (!ok.length) return [];
  const chosen = ok.filter((p) => team.selectedAgents.has(p));
  return chosen.length ? chosen : ok;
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

function setTeamConn(text, cls) {
  const c = $('team-conn');
  if (!c) return;
  c.textContent = text;
  c.className = cls ? `conn ${cls}` : 'conn';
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
    renderTeamEmptyPanes('등록된 저장소가 없습니다', '저장소를 등록하면 Claude · Local · Gemini · Codex와 바로 대화하고 격리 사본에서 협업할 수 있습니다.', true);
    renderTeamTimeline(true);
    return;
  }
  const opts = repos.map((r) => el('option', { value: r.path, text: `${repoName(r.path)} (${CLASS_NAME[r.class] || r.class})` }));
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

async function loadTeamSessions(repo, preferredId) {
  if (!repo || state.denied) return;
  const seq = ++team.listReqSeq;
  try {
    const res = await apiJson('GET', `/api/team/sessions?repo=${encodeURIComponent(repo)}`);
    if (seq !== team.listReqSeq || team.repo !== repo) return;
    team.sessions = Array.isArray(res.sessions) ? res.sessions : [];
    team.health = Array.isArray(res.health) ? res.health : [];
    const ok = healthyProviders();
    if (!team.explicitToggled) {
      team.selectedAgents = new Set(ok);
    } else {
      const next = new Set([...team.selectedAgents].filter((p) => ok.includes(p)));
      team.selectedAgents = next.size ? next : new Set(ok);
    }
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
      setTeamConn('새 대화 대기', '');
      renderTeamHeaderState();
      renderTeamPlan('');
      renderTeamDiffCard();
      renderTeamEmptyPanes('팀 대화를 시작해 보세요', '아래 입력창에 질문·토론·수정 요청을 적고 Enter를 누르면 세션이 자동으로 만들어집니다.', false);
      renderTeamTimeline(true);
    } else if (targetId) {
      renderTeamSessionSelect();
    }
  } catch (e) {
    if (seq === team.listReqSeq) toast(`팀 상태 조회 실패: ${e.message}`, true);
  }
}

function renderTeamProviders() {
  const box = $('team-providers');
  if (!box) return;
  if (!team.health.length) {
    box.replaceChildren();
    return;
  }
  const byName = new Map(team.health.map((h) => [h.provider, h]));
  const items = TEAM_PROVIDERS.map((p) => {
    const h = byName.get(p) || { provider: p, enabled: false, healthy: false, degraded: false, reason: '상태 미확인' };
    const usable = h.enabled && h.healthy && !h.degraded;
    const selected = usable && team.selectedAgents.has(p);
    const dot = selected ? '●' : usable ? '◐' : '○';
    const label = usable ? `${dot} ${TEAM_LABELS[p] || p}` : `${dot} ${TEAM_LABELS[p] || p} · ${shortProviderReason(h)}`;
    const cls = ['prov-pill', `p-${p}`];
    if (usable) cls.push('healthy');
    if (selected) cls.push('selected');
    if (h.degraded) cls.push('degraded');
    return el('button', {
      type: 'button',
      class: cls.join(' '),
      'data-key': `team-prov:${p}`,
      'aria-pressed': selected ? 'true' : 'false',
      title: h.reason || `${TEAM_LABELS[p] || p}: ${usable ? '사용 가능' : '사용 불가'}`,
      text: label,
      on: {
        click: () => {
          if (!usable) {
            toast(`${TEAM_LABELS[p] || p}을(를) 지금 사용할 수 없습니다: ${h.reason || shortProviderReason(h)}`, true);
            return;
          }
          team.explicitToggled = true;
          if (team.selectedAgents.has(p)) {
            if (selectedHealthyAgents().length <= 1) {
              toast('최소 1명의 팀원이 필요합니다.');
              return;
            }
            team.selectedAgents.delete(p);
          } else {
            team.selectedAgents.add(p);
          }
          renderTeamProviders();
        },
      },
    });
  });
  box.replaceChildren(...items);
}

function renderTeamSessionSelect() {
  const sel = $('team-session');
  if (!sel) return;
  if (!team.sessions.length) {
    sel.replaceChildren(el('option', { value: '', text: '대화 세션 없음' }));
    sel.value = '';
    return;
  }
  const opts = team.sessions.map((s) => {
    const shortId = s.id.replace(/^team-/, '').slice(0, 8);
    const mark = s.has_unapplied_edits ? ' • 미적용' : '';
    const st = teamStatusBadge(s.status)[0];
    return el('option', { value: s.id, text: `${shortId} · ${st}${mark} (${ago(s.updated)})` });
  });
  sel.replaceChildren(...opts);
  if (team.sessionId && team.sessions.some((s) => s.id === team.sessionId)) sel.value = team.sessionId;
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
  }
  const stopBtn = $('team-stop');
  if (stopBtn) stopBtn.disabled = !team.sessionId || !team.active;
}

function renderTeamEmptyPanes(title, desc, showRepoBtn) {
  const grid = $('team-panes');
  if (!grid) return;
  team.paneUi.clear();
  grid.setAttribute('data-count', '0');
  const kids = [el('strong', { text: title }), el('span', { text: desc })];
  if (showRepoBtn) {
    kids.push(el('button', { type: 'button', class: 'primary', text: '저장소 등록', on: { click: () => openRepos() } }));
  }
  grid.replaceChildren(el('div', { class: 'team-empty' }, ...kids));
}

async function createTeamSession(quiet) {
  if (!team.repo) {
    toast('먼저 저장소를 등록하고 선택하세요.', true);
    openRepos();
    return null;
  }
  const agents = selectedHealthyAgents();
  const payload = { repo: team.repo };
  if (agents.length) payload.agents = agents;
  const btn = $('team-new');
  if (btn) btn.disabled = true;
  try {
    const view = await apiJson('POST', '/api/team/sessions', payload);
    const sid = view.session && view.session.id;
    if (!sid) throw new Error('세션 ID가 비어 있습니다.');
    team.sessions = [
      {
        id: sid,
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
    if (Array.isArray(view.health)) {
      team.health = view.health;
      renderTeamProviders();
    }
    closeTeamStream();
    team.sessionId = sid;
    team.focusPath = '';
    renderFocusChip();
    team.diffExpanded = false;
    team.diffBoxOpen = true;
    clearTeamReviewComments();
    team.paneUi.clear();
    applyTeamSnapshot(view);
    renderTeamSessionSelect();
    openTeamStream(sid);
    if (!quiet) toast('새 팀 대화를 만들었습니다.');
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
  clearTeamReviewComments();
  team.paneUi.clear();
  setTeamConn('연결 중…', '');
  renderTeamSessionSelect();
  try {
    const view = await apiJson('GET', `/api/team/session/${encodeURIComponent(id)}`);
    if (seq !== team.sessionReqSeq || team.sessionId !== id) return;
    if (Array.isArray(view.health)) {
      team.health = view.health;
      renderTeamProviders();
    }
    applyTeamSnapshot(view);
    openTeamStream(id);
  } catch (e) {
    if (seq !== team.sessionReqSeq) return;
    setTeamConn('연결 오류', 'bad');
    toast(`세션 불러오기 실패: ${e.message}`, true);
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
  const es = new EventSource(`/api/team/stream?session=${encodeURIComponent(id)}`);
  team.es = es;
  const parse = (ev) => {
    try { return JSON.parse(ev.data); } catch (_) { return null; }
  };
  es.onopen = () => {
    if (team.es !== es) return;
    team.reconnectAttempt = 0;
    setTeamConn('실시간 연결됨', 'ok');
  };
  es.addEventListener('snapshot', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (!data) return;
    team.reconnectAttempt = 0;
    setTeamConn('실시간 연결됨', 'ok');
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
      renderTeamDiffCard();
    }
  });
  es.addEventListener('session_status', (ev) => {
    if (team.es !== es) return;
    const data = parse(ev);
    if (!data) return;
    const st = data.status || 'idle';
    const isApplyOrDiscard = typeof data.detail === 'string' && (data.detail.startsWith('적용 완료') || data.detail.startsWith('미적용 변경'));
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
    renderTeamHeaderState();
    renderTeamDiffCard();
    if (isApplyOrDiscard || (st === 'idle' && data.has_unapplied_edits)) {
      refreshTeamSessionQuiet(team.sessionId);
    }
  });
  es.onerror = () => {
    if (team.es !== es) return;
    es.close();
    team.es = null;
    if (state.denied || team.sessionId !== id) return;
    setTeamConn('재연결 중…', 'bad');
    team.reconnectAttempt = Math.min(team.reconnectAttempt + 1, 5);
    const delay = Math.min(5000, 1000 * team.reconnectAttempt);
    clearTimeout(team.reconnectTimer);
    team.reconnectTimer = setTimeout(() => {
      if (team.sessionId === id && !state.denied) {
        refreshTeamSessionQuiet(id);
        openTeamStream(id);
      }
    }, delay);
  };
}

function applyTeamSnapshot(snap) {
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
  team.messages = [];
  team.msgIds.clear();
  for (const m of (Array.isArray(snap.messages) ? snap.messages : [])) {
    const key = m.id || `seq:${m.seq}`;
    if (!team.msgIds.has(key)) {
      team.msgIds.add(key);
      team.messages.push(m);
    }
  }
  renderTeamHeaderState();
  renderTeamPlan(team.planMd);
  renderAllTeamPanes();
  renderTeamDiffCard();
  renderTeamTimeline(true);
}

function renderTeamPlan(planMd) {
  const body = $('team-plan-body');
  const st = $('team-plan-state');
  const text = (planMd || '').trim();
  if (body) body.textContent = text || '팀 토론이나 구현을 시작하면 목표·설계·파일 분담이 여기에 정리됩니다.';
  if (st) st.textContent = text ? `동기화됨 · ${text.length}자` : '비어 있음';
}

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
    const emptyEl = grid.querySelector('.team-empty');
    if (emptyEl) emptyEl.remove();
    const roleEl = el('span', { class: 'pane-role', hidden: true });
    const statusEl = el('span', { class: 'badge', text: '대기' });
    const usageEl = el('span', { class: 'pane-usage', text: '0 tok · 0.0s' });
    const summaryEl = el('div', { class: 'pane-summary' });
    const toolsEl = el('div', { class: 'pane-tools' });
    const thinkBody = el('pre', { class: 'pane-think-body' });
    const thinkDetails = el('details', { class: 'pane-think', hidden: true },
      el('summary', { text: '사고 과정 (Thinking)' }),
      thinkBody,
    );
    const outputEl = el('pre', { class: 'pane-output empty', text: '응답 대기 중…' });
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
    const root = el('article', { class: `agent-pane p-${agent}`, 'data-agent': agent },
      el('div', { class: 'pane-head' },
        el('div', { class: 'pane-id' },
          el('span', { class: 'pane-agent', text: TEAM_LABELS[agent] || agent }),
          roleEl,
        ),
        el('div', { class: 'pane-metrics' }, statusEl, usageEl),
      ),
      summaryEl,
      toolsEl,
      thinkDetails,
      outputEl,
      jumpBtn,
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

function syncPaneUi(pane, ui) {
  const [stLabel, stCls] = teamStatusBadge(pane.status);
  ui.statusEl.textContent = stLabel;
  ui.statusEl.className = stCls ? `badge ${stCls}` : 'badge';
  if (pane.role_lens && pane.role_lens.label) {
    ui.roleEl.textContent = pane.role_lens.label;
    ui.roleEl.title = pane.role_lens.focus || '';
    ui.roleEl.hidden = false;
  } else {
    ui.roleEl.hidden = true;
  }
  ui.usageEl.textContent = `${formatTokens(pane.tokens)} · ${formatElapsed(pane.elapsed_ms)}`;
  ui.summaryEl.textContent = pane.summary || '';
  ui.summaryEl.className = pane.status === 'degraded' || pane.status === 'error' ? 'pane-summary warn' : 'pane-summary';
  renderPaneTools(pane, ui);
  if (pane.thinking) {
    ui.thinkDetails.hidden = false;
    ui.thinkBody.textContent = pane.thinking;
  } else {
    ui.thinkDetails.hidden = true;
    ui.thinkBody.textContent = '';
  }
  if (pane.stream) {
    ui.outputEl.classList.remove('empty');
    ui.outputEl.textContent = pane.stream;
    if (ui.pinned) ui.outputEl.scrollTop = ui.outputEl.scrollHeight;
  } else {
    ui.outputEl.classList.add('empty');
    ui.outputEl.textContent = '응답 대기 중…';
  }
}

function renderPaneTools(pane, ui) {
  const tools = pane.tools || [];
  if (!tools.length) {
    ui.toolsEl.replaceChildren();
    return;
  }
  const kindIcon = { read: '읽기', edit: '수정', search: '검색', command: '명령', other: '도구' };
  ui.toolsEl.replaceChildren(...tools.slice(-12).map((t) => {
    const label = t.path ? `${kindIcon[t.kind] || t.tool}: ${t.path}` : `${t.tool}`;
    const mark = t.status === 'running' ? '◐ ' : t.status === 'done' ? '✓ ' : t.status === 'failed' ? '✗ ' : '';
    return el('span', { class: `tool-chip ${t.status || ''}`, title: `${t.tool} (${t.status}) ${t.path || ''}`.trim(), text: mark + label });
  }));
}

function renderAllTeamPanes() {
  const grid = $('team-panes');
  if (!grid) return;
  if (!team.panes.size) {
    renderTeamEmptyPanes('활성 에이전트 창이 없습니다', '상단에서 팀원을 선택하고 대화를 시작하세요.', false);
    return;
  }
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
      ui.summaryEl.textContent = pane.summary;
      ui.summaryEl.className = 'pane-summary';
    }
  }
  pane.tools = tools;
  renderPaneTools(pane, ui);
}

function updatePaneUsage(ev) {
  ensureTeamPane(ev.agent);
  const pane = team.panes.get(ev.agent);
  const ui = team.paneUi.get(ev.agent);
  if (!pane || !ui) return;
  pane.tokens = ev.tokens ?? pane.tokens;
  pane.elapsed_ms = ev.elapsed_ms ?? pane.elapsed_ms;
  ui.usageEl.textContent = `${formatTokens(pane.tokens)} · ${formatElapsed(pane.elapsed_ms)}`;
}

function updatePaneStatus(ev) {
  ensureTeamPane(ev.agent);
  const pane = team.panes.get(ev.agent);
  const ui = team.paneUi.get(ev.agent);
  if (!pane || !ui) return;
  if (ev.status) pane.status = ev.status;
  if (ev.summary) pane.summary = ev.summary;
  if (ev.role_lens) pane.role_lens = ev.role_lens;
  const [stLabel, stCls] = teamStatusBadge(pane.status);
  ui.statusEl.textContent = stLabel;
  ui.statusEl.className = stCls ? `badge ${stCls}` : 'badge';
  if (pane.role_lens && pane.role_lens.label) {
    ui.roleEl.textContent = pane.role_lens.label;
    ui.roleEl.title = pane.role_lens.focus || '';
    ui.roleEl.hidden = false;
  }
  ui.summaryEl.textContent = ev.warning || pane.summary || '';
  ui.summaryEl.className = ev.warning || pane.status === 'degraded' || pane.status === 'error' ? 'pane-summary warn' : 'pane-summary';
}

function teamMsgNode(m) {
  const isUser = m.sender === 'user';
  const isSys = m.sender === 'system';
  const isMod = team.session && team.session.moderator === m.sender;
  const cls = ['team-msg'];
  if (isUser) cls.push('user');
  else if (isSys) cls.push('system');
  if (TEAM_PROVIDERS.includes(m.sender)) cls.push(`p-${m.sender}`);
  if (['steer', 'warning', 'error', 'audit'].includes(m.kind)) cls.push(m.kind);
  const kindTag = { steer: '개입', audit: '교차 감사', warning: '경고', error: '오류', status: '상태' }[m.kind];
  const senderLabel = isUser ? '나' : isSys ? '시스템' : (TEAM_LABELS[m.sender] || m.sender);
  const head = el('div', { class: 'team-msg-head' },
    el('span', { class: 'team-msg-sender', text: senderLabel }),
    isMod ? el('span', { class: 'badge info', text: '의장' }) : null,
    m.target ? el('span', { class: 'badge', text: `@${m.target}` }) : null,
    kindTag ? el('span', { class: `badge ${m.kind === 'error' ? 'fail' : m.kind === 'warning' || m.kind === 'steer' ? 'warn' : 'info'}`, text: kindTag }) : null,
    m.created ? el('span', { text: clock(m.created) }) : null,
  );
  return el('article', { class: cls.join(' ') }, head, el('p', { class: 'team-msg-body', text: m.body || '' }));
}

function renderTeamTimeline(forceScroll) {
  const box = $('team-timeline');
  const jump = $('team-timeline-jump');
  if (!box) return;
  const pinned = forceScroll || team.timelinePinned || isNearBottom(box);
  if (!team.messages.length) {
    box.replaceChildren(el('div', { class: 'empty', text: '아직 대화가 없습니다. 질문을 보내거나 팀 토론·구현을 시작하세요.' }));
    if (jump) jump.hidden = true;
    return;
  }
  box.replaceChildren(...team.messages.map(teamMsgNode));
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
  const box = $('team-timeline');
  const jump = $('team-timeline-jump');
  if (!box) return;
  const empty = box.querySelector('.empty');
  if (empty) empty.remove();
  const pinned = team.timelinePinned || isNearBottom(box);
  box.append(teamMsgNode(m));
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
  const sideLabel = side === 'old' ? '이전' : '신규';
  return startLine === endLine ? `${sideLabel} L${startLine}` : `${sideLabel} L${startLine}-L${endLine}`;
}

function renderDiffModeToggle(currentMode, onChange) {
  const mode = currentMode === 'split' ? 'split' : 'unified';
  return el('div', { class: 'diff-mode-toggle', role: 'group', 'aria-label': 'Diff 보기 방식' },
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

function handleLineGutterClick(e, path, side, lineNum, codeLine) {
  if (lineNum == null || lineNum < 1) return;
  if (e.shiftKey && team.commentDraft && team.commentDraft.path === path && team.commentDraft.side === side) {
    const anchor = team.commentDraft.anchorLine;
    team.commentDraft.startLine = Math.min(anchor, lineNum);
    team.commentDraft.endLine = Math.max(anchor, lineNum);
  } else {
    team.commentDraft = {
      path,
      side,
      anchorLine: lineNum,
      startLine: lineNum,
      endLine: lineNum,
      codeLine: String(codeLine || '').slice(0, 380),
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
  const sideLabel = side === 'old' ? '이전' : '신규';
  return el('button', {
    type: 'button',
    class: cls,
    'aria-pressed': selected ? 'true' : 'false',
    'aria-label': `${path} ${sideLabel} ${lineNum}번 줄 코멘트 (Shift+클릭 범위 선택)`,
    title: '클릭: 라인 코멘트 · Shift+클릭: 범위 선택',
    text: String(lineNum),
    on: { click: (e) => handleLineGutterClick(e, path, side, lineNum, codeLine) },
  });
}

function saveCommentDraft(errEl) {
  const d = team.commentDraft;
  if (!d) return;
  const body = String(d.body || '').trim();
  if (!body) {
    if (errEl) errEl.textContent = '코멘트 내용을 입력하세요.';
    return;
  }
  if (new TextEncoder().encode(body).length > 2000) {
    if (errEl) errEl.textContent = '코멘트 내용은 UTF-8 기준 2000바이트를 넘을 수 없습니다.';
    return;
  }
  if (d.editId == null && team.reviewComments.length >= 20) {
    if (errEl) errEl.textContent = '라인별 코멘트는 한 번에 최대 20건까지 추가할 수 있습니다.';
    return;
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
}

function renderCommentDraftForm() {
  const d = team.commentDraft;
  if (!d) return null;
  const errEl = el('p', { class: 'error diff-comment-error', role: 'alert' });
  const textarea = el('textarea', {
    class: 'diff-comment-input',
    rows: 2,
    maxlength: 1900,
    placeholder: '이 라인에 대한 수정 요청 내용을 입력하세요 (Cmd/Ctrl+Enter 저장 · Esc 취소)',
    'aria-label': '라인 리뷰 코멘트 입력',
    on: {
      input: (e) => {
        if (team.commentDraft) team.commentDraft.body = e.target.value;
      },
      keydown: (e) => {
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
    el('span', { class: 'pane-role', text: 'Shift+클릭으로 범위 확장' }),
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
      text: d.editId != null ? '수정 저장' : '코멘트 저장',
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
    const headerKids = [
      el('div', { class: 'diff-file-info' },
        el('span', { class: 'badge info', text: kindMap[fp.kind] || fp.kind || '변경' }),
        el('span', { class: 'diff-file-path', text: fp.path || '' }),
        fp.owner ? el('span', { class: 'pane-role', text: `@${fp.owner}` }) : null,
        el('span', { class: 'diff-stat-add', text: `+${Number(fp.additions) || 0}` }),
        el('span', { class: 'diff-stat-del', text: `-${Number(fp.deletions) || 0}` }),
        fp.binary ? el('span', { class: 'badge warn', text: '바이너리' }) : null,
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

    if (fp.binary) {
      sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: '바이너리 파일은 줄 단위 diff를 표시하지 않습니다.' }));
    } else if (!hunks.length) {
      sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: '표시할 변경 hunk가 없습니다.' }));
    } else {
      for (const h of hunks) {
        sectionKids.push(el('div', { class: 'diff-hunk-head', text: h.header || '@@' }));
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
        sectionKids.push(el('p', { class: 'diff-note diff-section-note', text: '변경 내용이 길어 일부 줄만 표시합니다.' }));
      }
    }

    nodes.push(el('section', { class: 'diff-file-section', 'data-diff-file': fp.path || null }, ...sectionKids));
  }

  return { nodes, renderedCommentIds, draftRendered };
}

async function sendReviewComments() {
  if (team.sending || team.sendingComments || !team.reviewComments.length || !team.sessionId) return;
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
  const payload = { text, mode: team.mode, review_comments };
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
    if (team.commentDraft && team.commentDraft.editId != null && sentIds.has(team.commentDraft.editId)) {
      team.commentDraft = null;
    }
    if (text && input && input.value.trim() === text) input.value = '';
    if (team.focusPath) {
      team.focusPath = '';
      renderFocusChip();
    }
    if (res.steered) {
      toast('실행 중인 팀 턴에 라인별 수정 요청을 전달했습니다.');
    } else {
      team.active = true;
      renderTeamHeaderState();
      toast('라인별 수정 요청을 전송했습니다.');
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

function renderTeamDiffCard() {
  const slot = $('team-diff-slot');
  if (!slot) return;
  const meta = (team.session && team.session.meta) || {};
  const d = team.diffCard;
  if (!d && !meta.pending_worktree_apply) {
    slot.hidden = true;
    slot.replaceChildren();
    return;
  }
  slot.hidden = false;
  if (!d && meta.pending_worktree_apply) {
    const branch = meta.applied_branch || 'verideck/team-*';
    const commit = meta.applied_commit ? meta.applied_commit.slice(0, 8) : '';
    slot.replaceChildren(el('section', { class: 'diff-card', 'aria-label': '대기 중인 작업 폴더 적용' },
      el('div', { class: 'diff-card-head' },
        el('strong', { text: '백업 브랜치 커밋 완료 · 작업 폴더 반영 대기' }),
        el('span', { class: 'badge warn', text: branch }),
      ),
      el('p', { class: 'diff-note', text: `이전 시도에서 작업 트리가 깨끗하지 않아 ${branch}${commit ? ` (${commit})` : ''}에만 저장됐습니다. 작업 폴더를 정리한 뒤 다시 반영하세요.` }),
      el('div', { class: 'diff-actions' },
        el('button', { type: 'button', class: 'primary', disabled: team.active, text: '작업 폴더에 반영', on: { click: () => requestTeamApply('working_tree', false) } }),
      ),
    ));
    return;
  }
  const files = Array.isArray(d.files) ? d.files : [];
  const blocked = Array.isArray(d.blocked) ? d.blocked : [];
  const notes = Array.isArray(d.notes) ? d.notes : [];
  const hasBlocked = blocked.length > 0;
  const probeBadge = d.probe_passed === true
    ? el('span', { class: 'badge pass', text: '검증 통과' })
    : d.probe_passed === false
      ? el('span', { class: 'badge warn', text: '검증 실패 · WIP 저장 가능' })
      : el('span', { class: 'badge', text: '검증 생략' });
  const kindMap = { added: '추가', modified: '수정', deleted: '삭제' };
  const fileList = files.length
    ? el('ul', { class: 'diff-files' }, files.map((f) => el('li', { class: 'diff-file-row' },
      el('div', { class: 'diff-file-info' },
        el('span', { class: 'badge info', text: kindMap[f.kind] || f.kind || '변경' }),
        el('span', { class: 'diff-file-path', text: f.path }),
        f.owner ? el('span', { class: 'pane-role', text: `@${f.owner}` }) : null,
      ),
      el('button', {
        type: 'button', class: 'chip-btn', text: '이 파일만 수정',
        on: { click: () => setFocusFile(f.path, f.owner) },
      }),
    )))
    : el('p', { class: 'diff-note', text: '변경된 파일이 없습니다.' });
  const kids = [
    el('div', { class: 'diff-card-head' },
      el('strong', { text: `변경 요약 (${files.length}개 파일)` }),
      probeBadge,
    ),
  ];
  if (hasBlocked) kids.push(el('div', { class: 'diff-blocked', role: 'alert', text: `보안·차단 위반으로 적용할 수 없습니다:\n${blocked.join('\n')}` }));
  if (d.probe_summary) kids.push(el('p', { class: 'diff-note', text: `검증: ${d.probe_summary}` }));
  if (d.audit_summary) kids.push(el('p', { class: 'diff-note', text: `교차 감사: ${d.audit_summary}` }));
  for (const n of notes) kids.push(el('p', { class: 'diff-note', text: n }));
  kids.push(fileList);
  const fileDiffs = Array.isArray(d.file_diffs) ? d.file_diffs : [];
  let renderedCommentIds = new Set();
  let draftRendered = false;
  if (fileDiffs.length) {
    kids.push(el('div', { class: 'diff-toolbar' },
      renderDiffModeToggle(team.diffViewMode, (mode) => {
        team.diffViewMode = mode;
        renderTeamDiffCard();
      }),
      el('span', { class: 'diff-hint', text: '라인 번호 클릭: 코멘트 · Shift+클릭: 범위' }),
    ));
    const rendered = renderStructuredFileDiffs(fileDiffs, { mode: team.diffViewMode, interactive: true });
    renderedCommentIds = rendered.renderedCommentIds;
    draftRendered = rendered.draftRendered;
    kids.push(el('details', {
      class: 'diff-preview-box',
      open: team.diffBoxOpen,
      on: { toggle: (e) => { team.diffBoxOpen = e.target.open; } },
    },
    el('summary', { text: `구조화 Hunk Diff (${fileDiffs.length}개 파일)` }),
    ...rendered.nodes));
  } else if (d.diff_preview) {
    kids.push(el('details', { class: 'diff-preview-box' },
      el('summary', { text: 'Diff 미리보기 펼치기' }),
      ...renderDiffPreview(d.diff_preview),
    ));
  }
  if (team.reviewComments.length || (team.commentDraft && !draftRendered)) {
    const orphans = team.reviewComments.filter((c) => !renderedCommentIds.has(c.id));
    if (team.reviewComments.length) {
      kids.push(el('div', { class: 'diff-review-bar' },
        el('span', { class: 'badge info', text: `리뷰 코멘트 ${team.reviewComments.length}건` }),
        el('button', {
          type: 'button',
          class: 'primary',
          disabled: team.sending || team.sendingComments,
          text: team.sendingComments ? '요청 전송 중…' : '코멘트 기반 수정 요청',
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
  kids.push(el('div', { class: 'diff-actions' },
    el('button', {
      type: 'button', class: 'primary', disabled: team.active || hasBlocked || !files.length,
      text: '브랜치에 적용·커밋',
      on: { click: () => requestTeamApply('branch', false) },
    }),
    el('button', {
      type: 'button', disabled: team.active || hasBlocked || !files.length,
      text: '작업 폴더에 반영',
      on: { click: () => requestTeamApply('working_tree', false) },
    }),
    el('button', {
      type: 'button', class: 'danger', disabled: team.active,
      text: '폐기',
      on: { click: confirmTeamDiscard },
    }),
  ));
  slot.replaceChildren(el('section', { class: 'diff-card', 'aria-label': '변경 Diff 및 적용 카드' }, ...kids));
}

function setFocusFile(path, owner) {
  team.focusPath = path;
  renderFocusChip();
  const input = $('team-input');
  if (!input) return;
  const target = owner || selectedHealthyAgents()[0] || '';
  const prefix = target ? `@${target} ${path} ` : `${path} `;
  input.value = prefix;
  input.focus();
  input.setSelectionRange(prefix.length, prefix.length);
  toast(`집중 파일이 설정됐습니다: ${path}`);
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
  label.textContent = `집중 파일: ${team.focusPath}`;
}

function setTeamMode(mode) {
  team.mode = mode;
  for (const btn of document.querySelectorAll('#team-modes .mode-chip')) {
    btn.setAttribute('aria-pressed', btn.dataset.mode === mode ? 'true' : 'false');
  }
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

async function requestTeamApply(strategy, allowWip) {
  if (!team.sessionId) return;
  const d = team.diffCard;
  if (!allowWip && d && d.probe_passed === false) {
    confirmTeamWipApply(strategy, '자동 검증을 통과하지 못했습니다. 그래도 [WIP] 커밋으로 적용할까요?');
    return;
  }
  try {
    const res = await apiJson('POST', `/api/team/session/${encodeURIComponent(team.sessionId)}/apply`, {
      strategy,
      allow_wip: !!allowWip,
    });
    const suffix = res.wip ? ' [WIP]' : '';
    const where = res.applied_to_worktree ? `작업 폴더 반영 완료 (백업 ${res.branch})` : `${res.branch} 커밋 완료`;
    toast(`${where}${suffix} · ${(res.commit || '').slice(0, 8)}`);
    team.diffCard = null;
    clearTeamReviewComments();
    await refreshTeamSessionQuiet(team.sessionId);
    loadTeamSessions(team.repo, team.sessionId);
  } catch (e) {
    const msg = String(e.message || '');
    if (!allowWip && (msg.includes('allow_wip') || msg.includes('검증을 통과하지 못했습니다'))) {
      confirmTeamWipApply(strategy, msg);
      return;
    }
    toast(msg, true);
    if (msg.includes('깨끗하지 않아')) await refreshTeamSessionQuiet(team.sessionId);
  }
}

function confirmTeamWipApply(strategy, detail) {
  const isBranch = strategy === 'branch';
  confirmDialog({
    title: '검증 실패 상태에서 적용할까요? (WIP)',
    text: `${detail}\n계속 진행하면 커밋 메시지에 [WIP] 접두사가 붙습니다.`,
    ok: isBranch ? '그래도 브랜치에 적용(WIP)' : '그래도 작업 폴더에 적용(WIP)',
    destructive: true,
    run: async () => {
      await requestTeamApply(strategy, true);
      return true;
    },
  });
}

function confirmTeamDiscard() {
  if (!team.sessionId) return;
  confirmDialog({
    title: '미적용 변경을 폐기할까요?',
    text: '격리 사본의 미적용 변경을 기준 커밋 상태로 되돌립니다. 이미 커밋된 verideck/team-* 브랜치는 유지됩니다.',
    ok: '폐기',
    destructive: true,
    run: async () => {
      try {
        await apiJson('POST', `/api/team/session/${encodeURIComponent(team.sessionId)}/discard`, {});
        toast('미적용 변경을 폐기했습니다.');
        team.diffCard = null;
        clearTeamReviewComments();
        await refreshTeamSessionQuiet(team.sessionId);
        loadTeamSessions(team.repo, team.sessionId);
        return true;
      } catch (e) {
        toast(e.message, true);
        return false;
      }
    },
  });
}

async function sendTeamMessage(e) {
  if (e) e.preventDefault();
  if (team.sending) return;
  const input = $('team-input');
  const text = (input.value || '').trim();
  if (!text) return;
  team.sending = true;
  $('team-send').disabled = true;
  try {
    if (!team.sessionId) {
      const created = await createTeamSession(true);
      if (!created) return;
    }
    const payload = { text, mode: team.mode };
    const agents = selectedHealthyAgents();
    if (agents.length) payload.agents = agents;
    if (team.focusPath) payload.focus_path = team.focusPath;
    const res = await apiJson('POST', `/api/team/session/${encodeURIComponent(team.sessionId)}/send`, payload);
    input.value = '';
    if (team.focusPath) {
      team.focusPath = '';
      renderFocusChip();
    }
    if (res.steered) {
      toast('실행 중인 팀 턴에 사용자 개입을 전달했습니다.');
    } else {
      team.active = true;
      renderTeamHeaderState();
    }
  } catch (err) {
    toast(err.message, true);
  } finally {
    team.sending = false;
    $('team-send').disabled = false;
  }
}

async function stopTeamTurn() {
  if (!team.sessionId) return;
  try {
    await apiJson('POST', `/api/team/session/${encodeURIComponent(team.sessionId)}/stop`, {});
    toast('실행 중인 팀 턴을 중단 요청했습니다.');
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
    team.sessionId = null;
    team.explicitToggled = false;
    clearTeamReviewComments();
    closeTeamStream();
    loadTeamSessions(nextRepo, null);
  });
  $('team-session').addEventListener('change', (e) => selectTeamSession(e.target.value));
  $('team-new').addEventListener('click', () => createTeamSession(false));
  $('team-stop').addEventListener('click', stopTeamTurn);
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
  }
  for (const btn of document.querySelectorAll('#team-mentions .mention-chip')) {
    btn.addEventListener('click', () => insertMention(btn.dataset.mention));
  }
  $('team-focus-clear').addEventListener('click', () => {
    team.focusPath = '';
    renderFocusChip();
  });
  const tl = $('team-timeline');
  const jump = $('team-timeline-jump');
  tl.addEventListener('scroll', () => {
    team.timelinePinned = isNearBottom(tl);
    jump.hidden = team.timelinePinned;
  });
  jump.addEventListener('click', () => {
    team.timelinePinned = true;
    tl.scrollTop = tl.scrollHeight;
    jump.hidden = true;
  });
  let savedView = 'team';
  try { savedView = localStorage.getItem('vd-view') || 'team'; } catch (_) {}
  switchView(savedView === 'board' ? 'board' : 'team');
}

document.addEventListener('DOMContentLoaded', () => {
  try { applyTheme(localStorage.getItem('vd-theme') || 'auto'); } catch (_) { applyTheme('auto'); }
  wireTeamWorkspace();
  $('theme-btn').addEventListener('click', cycleTheme);
  $('new-task').addEventListener('click', openNew);
  $('repos-btn').addEventListener('click', () => openRepos());
  $('claude-btn').addEventListener('click', openClaudeDialog);
  $('local-btn').addEventListener('click', openLocalDialog);
  $('doctor-btn').addEventListener('click', openDoctor);
  $('logout-btn').addEventListener('click', logout);
  $('onboard-repo').addEventListener('click', () => openRepos());
  $('onboard-claude').addEventListener('click', openClaudeDialog);
  $('onboard-doctor').addEventListener('click', openDoctor);
  $('onboard-new').addEventListener('click', openNew);
  $('claude-form').addEventListener('submit', submitClaudeEnable);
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
  $('new-form').addEventListener('submit', submitNew);
  $('new-cancel').addEventListener('click', () => $('new-dialog').close());
  $('draft-btn').addEventListener('click', makeDraft);
  $('f-spec').addEventListener('input', schedulePreview);
  $('confirm-cancel').addEventListener('click', () => $('confirm-dialog').close());
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && state.selected && !document.querySelector('dialog[open]')) { closeDetail(); return; }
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
