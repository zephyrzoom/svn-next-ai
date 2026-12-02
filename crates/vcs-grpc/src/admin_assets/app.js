/* svn-next 内置 Web 管理端：纯原生 JS，无外部依赖。 */
const TOKEN_KEY = 'vcs_admin_token';
let token = localStorage.getItem(TOKEN_KEY) || '';
let currentView = 'overview';
let allRepos = [];
let selectedRepo = '';

const $ = (id) => document.getElementById(id);
const esc = (value) => String(value == null ? '' : value).replace(/[&<>"']/g, (c) => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
}[c]));

function toast(message, isError = false) {
  const box = $('toast');
  box.textContent = message;
  box.classList.toggle('error', isError);
  box.classList.remove('hidden');
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => box.classList.add('hidden'), 3600);
}

async function act(fn) {
  try {
    return await fn();
  } catch (err) {
    toast(err.message || String(err), true);
    return undefined;
  }
}

async function request(path, options = {}) {
  const headers = { ...(options.headers || {}) };
  if (token) headers.Authorization = `Bearer ${token}`;
  if (options.body) headers['Content-Type'] = 'application/json';
  const res = await fetch(`/api${path}`, { ...options, headers });
  let body;
  try {
    body = await res.json();
  } catch {
    throw new Error(`服务端返回异常（HTTP ${res.status}）`);
  }
  if (res.status === 401 || res.status === 403) {
    if (path !== '/login') signOut();
    throw new Error(body.message || '登录已失效，请重新登录');
  }
  if (!body.ok) throw new Error(body.message || '操作失败');
  return body.data;
}

const get = (path) => request(path);
const post = (path, data) => request(path, { method: 'POST', body: JSON.stringify(data || {}) });
const put = (path, data) => request(path, { method: 'PUT', body: JSON.stringify(data || {}) });
const del = (path) => request(path, { method: 'DELETE' });

function humanBytes(n) {
  const value = Number(n || 0);
  if (value < 1024) return `${value} B`;
  const units = ['KiB', 'MiB', 'GiB', 'TiB'];
  let size = value / 1024;
  let i = 0;
  while (size >= 1024 && i < units.length - 1) { size /= 1024; i += 1; }
  return `${size.toFixed(1)} ${units[i]}`;
}

/* 配额在界面上统一按 GB 填写（1 GB = 1024³ 字节），接口仍按字节传递。 */
const GIB = 1024 * 1024 * 1024;

const QUOTA_FIELDS = [
  { id: 'create-quota-gb', note: 'create-quota-note', zero: '0 = 继承全局默认配额' },
  { id: 'repo-quota-gb', note: 'repo-quota-note', zero: '0 = 继承全局默认配额' },
  { id: 'defaults-quota-gb', note: 'defaults-quota-note', zero: '0 = 未配置，按内置兜底 100 GiB' },
];

/* 服务端存的是字节，这里记住每个输入框「加载时的原文与原值」：
   管理员没动过输入框就原样回传字节，避免 GB→字节 的二次取整把历史值改掉。 */
const quotaLoaded = {};

function gbFromBytes(bytes) {
  const value = Number(bytes || 0);
  if (!value) return '0';
  const gb = value / GIB;
  // 取「能还原回原始字节」的最短小数位，常见整 GB / 0.5 GB 都显示得很干净。
  for (let digits = 0; digits <= 9; digits += 1) {
    const text = gb.toFixed(digits);
    if (Math.round(Number(text) * GIB) === value) return String(Number(text));
  }
  return String(Number(gb.toPrecision(12)));
}

function bytesFromGb(value) {
  const gb = Number(String(value == null ? '' : value).trim());
  if (!Number.isFinite(gb) || gb <= 0) return 0;
  return Math.round(gb * GIB);
}

function quotaBytesFor(id, raw) {
  const text = String(raw == null ? '' : raw).trim();
  const loaded = quotaLoaded[id];
  if (loaded && text === loaded.text) return loaded.bytes;
  return bytesFromGb(text);
}

function syncQuotaNotes() {
  QUOTA_FIELDS.forEach((field) => {
    const input = $(field.id);
    const note = $(field.note);
    if (!input || !note) return;
    const bytes = quotaBytesFor(field.id, input.value);
    note.textContent = bytes ? `= ${humanBytes(bytes)}（${bytes} 字节）` : field.zero;
  });
}

function setQuotaGb(id, bytes) {
  const input = $(id);
  const value = Number(bytes || 0);
  if (input) input.value = gbFromBytes(value);
  quotaLoaded[id] = { text: input ? String(input.value).trim() : '0', bytes: value };
  syncQuotaNotes();
}

QUOTA_FIELDS.forEach((field) => {
  const input = $(field.id);
  if (input) input.addEventListener('input', syncQuotaNotes);
});

function fmtTime(seconds) {
  if (!seconds) return '—';
  return new Date(Number(seconds) * 1000).toLocaleString('zh-CN', { hour12: false });
}

const STATE_LABEL = {
  Pending: '待处理', Approved: '已通过', Rejected: '已拒绝', Expired: '已过期',
  Active: '正常', Disabled: '停用', Archived: '归档', Deleted: '已注销',
  pending: '待审批', approved: '已通过', rejected: '已拒绝', expired: '已过期',
  active: '正常', disabled: '停用', archived: '归档', deleted: '已注销',
};

function stateBadge(state) {
  const label = STATE_LABEL[state] || state || '—';
  const cls = state === 'Pending' ? 'warn'
    : (state === 'Rejected' || state === 'Expired' || state === 'Disabled' || state === 'Deleted') ? 'bad'
      : (state === 'Approved' || state === 'Active') ? 'ok' : '';
  return `<span class="badge ${cls}">${esc(label)}</span>`;
}

const ROLE_LABEL = { Admin: '管理员', User: '普通用户', admin: '管理员', user: '普通用户' };
const MEMBER_LABEL = { Owner: 'owner', Maintainer: 'maintainer', Writer: 'writer', Reader: 'reader' };

function empty(text) {
  return `<div class="empty">${esc(text)}</div>`;
}

/* ---------------- 登录与导航 ---------------- */

function signOut() {
  token = '';
  localStorage.removeItem(TOKEN_KEY);
  $('app').classList.add('hidden');
  $('login').classList.remove('hidden');
}

function showApp(user) {
  $('login').classList.add('hidden');
  $('app').classList.remove('hidden');
  $('who').textContent = `${user.username}（管理员）`;
  setView('overview');
}

function setView(view) {
  currentView = view;
  document.querySelectorAll('.view').forEach((node) => node.classList.add('hidden'));
  $(`view-${view}`).classList.remove('hidden');
  document.querySelectorAll('.nav-item').forEach((node) => {
    node.classList.toggle('active', node.dataset.view === view);
  });
  const loaders = {
    overview: loadOverview, approvals: loadApprovals, users: loadUsers,
    repos: loadRepos, quota: loadQuota, ldap: loadLdap, space: loadSpace,
    clients: loadClients, feedback: loadFeedback,
  };
  if (loaders[view]) void act(loaders[view]);
}

$('login-form').addEventListener('submit', (event) => {
  event.preventDefault();
  void (async () => {
    try {
      const data = await post('/login', {
        username: $('login-username').value.trim(),
        password: $('login-password').value,
        source: $('login-source').value,
      });
      token = data.token;
      localStorage.setItem(TOKEN_KEY, token);
      $('login-error').classList.add('hidden');
      $('login-password').value = '';
      showApp(data.user);
    } catch (err) {
      $('login-error').textContent = err.message || '登录失败，请检查账号与密码';
      $('login-error').classList.remove('hidden');
    }
  })();
});

$('logout').addEventListener('click', () => {
  signOut();
  toast('已退出登录');
});

$('nav').addEventListener('click', (event) => {
  const item = event.target.closest('.nav-item');
  if (item) setView(item.dataset.view);
});

/* ---------------- 概览 ---------------- */

async function loadOverview() {
  const data = await get('/overview');
  const disk = data.storage || {};
  const cards = [
    ['账号', data.users, `其中 ${data.active_users} 个可用`],
    ['仓库', data.repos, `其中 ${data.active_repos} 个启用`],
    ['待审批注册', data.pending_registrations, '需要管理员处理', data.pending_registrations > 0],
    ['待审批建库', data.pending_repo_requests, '需要管理员处理', data.pending_repo_requests > 0],
    ['待审批扩容', data.pending_quota_requests, '每次 +10 GiB', data.pending_quota_requests > 0],
    ['待处理反馈', data.pending_feedback, '来自桌面端「意见反馈」', data.pending_feedback > 0],
    // 磁盘是真实容量：按仓库计量的用量算的是「账」，跨仓库共享的内容会各记一份；
    // 这块盘还剩多少才是审批扩容时的硬约束。
    [
      '磁盘已用',
      disk.total_bytes ? humanBytes(disk.used_bytes) : '—',
      disk.total_bytes
        ? `可用 ${humanBytes(disk.available_bytes)} / 共 ${humanBytes(disk.total_bytes)}`
        : '无法读取数据卷容量',
    ],
    ['CAS 对象', data.objects, `物理占用 ${humanBytes(data.object_bytes)}`],
    ['待转正清理', data.purged_pending, '宽限期内的回收站记录'],
  ];
  $('stats').innerHTML = cards.map(([name, num, note, alert]) => `
    <div class="stat ${alert ? 'alert' : ''}">
      <div class="num">${esc(num)}</div>
      <div class="name">${esc(name)} · ${esc(note)}</div>
    </div>`).join('');
  const todo = [];
  if (data.pending_registrations) todo.push(`${data.pending_registrations} 条注册申请待审批`);
  if (data.pending_repo_requests) todo.push(`${data.pending_repo_requests} 条建库申请待审批`);
  if (data.pending_quota_requests) todo.push(`${data.pending_quota_requests} 条扩容申请待审批`);
  if (data.pending_feedback) todo.push(`${data.pending_feedback} 条客户端反馈待处理`);
  $('todo').innerHTML = todo.length
    ? todo.map((text) => `<span class="pill">${esc(text)}</span>`).join('')
    : empty('当前没有待办事项');
}

$('refresh-overview').addEventListener('click', () => void act(loadOverview));

/* ---------------- 审批台 ---------------- */

/* 审批台两个视图：待处理（默认）与审批历史（已处理的记录永不下线）。 */
let approvalMode = 'pending';
let historyRows = [];

async function loadApprovals() {
  if (approvalMode === 'history') {
    await loadApprovalHistory();
    return;
  }
  const [regs, reqs, expansions] = await Promise.all([
    get('/registrations?state=pending'),
    get('/repo-requests?state=pending'),
    get('/repo-expansions?state=pending'),
  ]);
  $('reg-list').innerHTML = regs.items.length ? regs.items.map((r) => `
    <div class="list-item" data-id="${esc(r.request_id)}">
      <div>
        <div class="title">${esc(r.username)} <span class="muted">${esc(r.display_name)}</span> ${stateBadge(r.state)}</div>
        <div class="meta">申请理由：${esc(r.reason || '—')} · ${esc(fmtTime(r.submitted_at))}</div>
      </div>
      <div class="actions">
        <button class="mini primary" data-action="approve-reg">通过</button>
        <button class="mini danger" data-action="reject-reg">拒绝</button>
      </div>
    </div>`).join('') : empty('没有待审批的注册申请');

  $('req-list').innerHTML = reqs.items.length ? reqs.items.map((r) => `
    <div class="list-item" data-id="${esc(r.request_id)}">
      <div>
        <div class="title">${esc(r.repo_name)} ${stateBadge(r.state)}</div>
        <div class="meta">申请人 ${esc(r.requester_user_id)} · 默认容量 ${esc(humanBytes(r.requested_quota_bytes))} · ${esc(fmtTime(r.submitted_at))}<br />理由：${esc(r.reason || '—')}</div>
      </div>
      <div class="actions">
        <input data-field="note" placeholder="审批意见（可选）" />
        <button class="mini primary" data-action="approve-req">通过</button>
        <button class="mini danger" data-action="reject-req">拒绝</button>
      </div>
    </div>`).join('') : empty('没有待审批的建库申请');

  const disk = expansions.storage || {};
  $('storage-note').textContent = disk.total_bytes
    ? `磁盘可用 ${humanBytes(disk.available_bytes)} / 共 ${humanBytes(disk.total_bytes)}`
    : '';
  $('expansion-list').innerHTML = expansions.items.length ? expansions.items.map((r) => `
    <div class="list-item" data-id="${esc(r.request_id)}">
      <div>
        <div class="title">${esc(r.repo_name || r.repo_id)} ${stateBadge(r.state)}</div>
        <div class="meta">申请人 ${esc(r.requester_user_id)} · 上限 ${esc(humanBytes(r.quota_before_bytes))} → ${esc(humanBytes(r.target_quota_bytes))}（+${esc(humanBytes(r.increment_bytes))}） · ${esc(fmtTime(r.submitted_at))}<br />说明：${esc(r.reason || '—')}</div>
      </div>
      <div class="actions">
        <input data-field="note" placeholder="审批意见（可选）" />
        <button class="mini primary" data-action="approve-expansion">通过</button>
        <button class="mini danger" data-action="reject-expansion">拒绝</button>
      </div>
    </div>`).join('') : empty('没有待审批的扩容申请');
}

/* 审批历史：三类申请各取最近 200 条（服务端按提交时间倒序），只留已处理的记录。
   申请单本身在库里是永久保留的，这里不会因为审批完就消失；
   处理人 / 申请人存的是 user_id，用用户表映射成用户名，映射不到就退回 id。 */
async function loadApprovalHistory() {
  const [regs, reqs, expansions, users] = await Promise.all([
    get('/registrations'),
    get('/repo-requests'),
    get('/repo-expansions'),
    get('/users'),
  ]);
  const names = new Map();
  (users.items || []).forEach((u) => names.set(u.user_id, u.username));
  const nameOf = (id) => (id ? (names.get(id) || id) : '');

  const rows = [];
  (regs.items || []).forEach((r) => rows.push({
    kind: 'register',
    kindLabel: '注册',
    target: r.display_name ? `${r.username}（${r.display_name}）` : r.username,
    state: r.state,
    reason: r.reason,
    submitted_at: r.submitted_at,
    decided_at: r.decided_at,
    decided_by: nameOf(r.decided_by),
    note: r.decision_note,
  }));
  (reqs.items || []).forEach((r) => rows.push({
    kind: 'repo',
    kindLabel: '建库',
    target: `${r.repo_name} · 初始 ${humanBytes(r.requested_quota_bytes)}`,
    state: r.state,
    reason: r.reason,
    submitted_at: r.submitted_at,
    decided_at: r.decided_at,
    decided_by: nameOf(r.decided_by),
    note: r.decision_note,
  }));
  (expansions.items || []).forEach((r) => rows.push({
    kind: 'expansion',
    kindLabel: '扩容',
    target: `${r.repo_name || r.repo_id} · ${humanBytes(r.quota_before_bytes)} → ${humanBytes(r.target_quota_bytes)}`,
    state: r.state,
    reason: r.reason,
    submitted_at: r.submitted_at,
    decided_at: r.decided_at,
    decided_by: nameOf(r.decided_by),
    note: r.decision_note,
  }));

  historyRows = rows
    .filter((row) => row.state && row.state !== 'Pending')
    .sort((a, b) => Number(b.decided_at || b.submitted_at) - Number(a.decided_at || a.submitted_at));
  renderApprovalHistory();
}

function renderApprovalHistory() {
  const kind = $('history-kind').value;
  const state = $('history-state').value;
  const rows = historyRows.filter((row) => (!kind || row.kind === kind)
    && (!state || row.state === state));
  $('history-note').textContent = historyRows.length
    ? `已处理 ${historyRows.length} 条（每类最多显示最近 200 条），当前筛选 ${rows.length} 条。`
    : '还没有已处理的申请；通过 / 拒绝 / 过期都会在这里留档。';
  const tbody = $('history-table').querySelector('tbody');
  tbody.innerHTML = rows.length ? rows.map((row) => `
    <tr>
      <td>${esc(row.kindLabel)}</td>
      <td class="wrap">${esc(row.target)}</td>
      <td>${stateBadge(row.state)}</td>
      <td class="wrap">${esc(row.reason || '—')}</td>
      <td class="muted">${esc(fmtTime(row.submitted_at))}</td>
      <td class="muted">${esc(fmtTime(row.decided_at))}</td>
      <td>${esc(row.decided_by || '—')}</td>
      <td class="wrap">${esc(row.note || '—')}</td>
    </tr>`).join('') : `<tr><td colspan="8">${empty('没有符合条件的记录')}</td></tr>`;
}

$('approval-mode').addEventListener('click', (event) => {
  const button = event.target.closest('.seg');
  if (!button || button.dataset.mode === approvalMode) return;
  approvalMode = button.dataset.mode;
  document.querySelectorAll('#approval-mode .seg').forEach((node) => {
    node.classList.toggle('active', node.dataset.mode === approvalMode);
  });
  $('approval-pending').classList.toggle('hidden', approvalMode !== 'pending');
  $('approval-history').classList.toggle('hidden', approvalMode !== 'history');
  void act(loadApprovals);
});

$('history-kind').addEventListener('change', renderApprovalHistory);
$('history-state').addEventListener('change', renderApprovalHistory);

function field(row, name) {
  const node = row.querySelector(`[data-field="${name}"]`);
  return node ? node.value.trim() : '';
}

/// 拒绝请求体：审批意见框有内容才带 reason（没有该输入框的卡片返回空体）。
function rejectBody(row) {
  const note = field(row, 'note');
  return note ? { reason: note } : {};
}

$('reg-list').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action]');
  if (!button) return;
  const row = button.closest('.list-item');
  const id = row.dataset.id;
  void act(async () => {
    if (button.dataset.action === 'approve-reg') {
      await post(`/registrations/${encodeURIComponent(id)}/approve`, {});
      toast('已通过，申请人成为普通用户，可直接用注册时设置的密码登录');
    } else {
      // 拒绝不强制填原因：审批意见框填了就带上，空着就只标记拒绝。
      await post(`/registrations/${encodeURIComponent(id)}/reject`, rejectBody(row));
      toast('已拒绝该申请');
    }
    await loadApprovals();
  });
});

$('req-list').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action]');
  if (!button) return;
  const row = button.closest('.list-item');
  const id = row.dataset.id;
  void act(async () => {
    if (button.dataset.action === 'approve-req') {
      await post(`/repo-requests/${encodeURIComponent(id)}/approve`, {
        note: field(row, 'note'),
      });
      toast('建库申请已通过，仓库已按 10 GiB 初始容量创建');
    } else {
      await post(`/repo-requests/${encodeURIComponent(id)}/reject`, rejectBody(row));
      toast('已拒绝该申请');
    }
    await loadApprovals();
  });
});

$('expansion-list').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action]');
  if (!button) return;
  const row = button.closest('.list-item');
  const id = row.dataset.id;
  void act(async () => {
    if (button.dataset.action === 'approve-expansion') {
      await post(`/repo-expansions/${encodeURIComponent(id)}/approve`, {
        note: field(row, 'note'),
      });
      toast('扩容申请已通过，仓库上限已增加 10 GiB');
    } else {
      await post(`/repo-expansions/${encodeURIComponent(id)}/reject`, rejectBody(row));
      toast('已拒绝该扩容申请');
    }
    await loadApprovals();
  });
});

$('refresh-approvals').addEventListener('click', () => void act(loadApprovals));

/* ---------------- 用户 ---------------- */

async function loadUsers() {
  const data = await get('/users');
  const tbody = $('users-table').querySelector('tbody');
  tbody.innerHTML = data.items.length ? data.items.map((u) => `
    <tr data-id="${esc(u.user_id)}">
      <td>${esc(u.username)}</td><td>${esc(u.display_name)}</td>
      <td>${esc(u.source === 'ldap' ? 'LDAP' : '本地')}</td>
      <td>${esc(STATE_LABEL[u.status] || u.status)}</td>
      <td>${esc(ROLE_LABEL[u.role] || u.role)}</td>
      <td class="muted">${esc(fmtTime(u.last_login_at))}</td>
      <td><div class="actions">
        <select data-field="role">
          <option value="user" ${u.role !== 'admin' ? 'selected' : ''}>普通用户</option>
          <option value="admin" ${u.role === 'admin' ? 'selected' : ''}>管理员</option>
        </select>
        <button class="mini" data-action="role">改身份</button>
        <button class="mini ${u.status === 'active' ? 'danger' : ''}" data-action="status">
          ${u.status === 'active' ? '停用' : '启用'}
        </button>
      </div></td>
    </tr>`).join('') : '<tr><td colspan="7">' + empty('还没有账号') + '</td></tr>';
}

$('users-table').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action]');
  if (!button) return;
  const row = button.closest('tr');
  const id = row.dataset.id;
  void act(async () => {
    if (button.dataset.action === 'role') {
      await post(`/users/${encodeURIComponent(id)}/role`, { role: field(row, 'role') });
      toast('身份已更新，该用户的登录令牌已失效');
    } else {
      const active = button.textContent.trim() === '启用';
      await post(`/users/${encodeURIComponent(id)}/status`, { active });
      toast(active ? '账号已启用' : '账号已停用');
    }
    await loadUsers();
  });
});

$('create-user-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const form = event.target;
  void act(async () => {
    await post('/users', {
      username: form.username.value.trim(),
      display_name: form.display_name.value.trim(),
      password: form.password.value,
      role: form.role.value,
    });
    form.reset();
    toast('账号已创建');
    await loadUsers();
  });
});

$('refresh-users').addEventListener('click', () => void act(loadUsers));

/* ---------------- 仓库 ---------------- */

const QUOTA_SOURCE_LABEL = {
  RepoOverride: '单独设置', GlobalDefault: '继承默认', Fallback: '内置兜底',
};

/* 列表里的配额格：已用 / 上限 + 使用率条 + 配额来源。
   用量是「本仓库独立计量、含历史版本」，与详情页数字同源（`GetQuota` 口径）。 */
function quotaCell(repo) {
  const quota = repo.quota;
  if (!quota || !quota.effective) return '<span class="muted">—</span>';
  const used = Number(quota.used_bytes || 0);
  const limit = Number(quota.effective.bytes || 0);
  const pct = limit > 0 ? Math.min(100, (used / limit) * 100) : 0;
  const level = pct >= 90 ? 'bad' : pct >= 75 ? 'warn' : '';
  const pctText = limit <= 0 ? '—'
    : pct >= 99.95 ? '100%' : (pct > 0 && pct < 1 ? '<1%' : `${pct.toFixed(0)}%`);
  const source = QUOTA_SOURCE_LABEL[quota.effective.source] || esc(quota.effective.source || '—');
  return `<div class="quota-cell" title="已用 ${esc(humanBytes(used))} / 上限 ${esc(humanBytes(limit))}（${source}；按本仓库计量，含历史版本）">
      <div class="quota-text">${esc(humanBytes(used))} <span class="muted">/ ${esc(humanBytes(limit))}</span>
        <span class="badge ${level}">${pctText}</span></div>
      <div class="quota-bar"><i class="${level}" style="width:${pct.toFixed(1)}%"></i></div>
      <div class="quota-source">${source}</div>
    </div>`;
}

async function loadRepos() {
  const data = await get('/repos');
  allRepos = data.items;
  const tbody = $('repos-table').querySelector('tbody');
  tbody.innerHTML = data.items.length ? data.items.map((r) => `
    <tr data-id="${esc(r.repo_id)}" data-name="${esc(r.name)}">
      <td>${esc(r.name)}</td><td>r${esc(r.head_rev)}</td>
      <td>${stateBadge(r.status)}</td><td>${quotaCell(r)}</td><td class="muted">${esc(r.repo_id)}</td>
      <td><button class="mini" data-action="detail">管理</button></td>
    </tr>`).join('') : '<tr><td colspan="6">' + empty('还没有仓库') + '</td></tr>';
  const select = $('space-repo');
  const keep = selectedRepo || (allRepos[0] && allRepos[0].repo_id) || '';
  select.innerHTML = allRepos.map((r) => `<option value="${esc(r.repo_id)}">${esc(r.name)}</option>`).join('');
  if (allRepos.some((r) => r.repo_id === keep)) select.value = keep;
  selectedRepo = select.value;
  await loadDeletedRepos();
}

/* ---------------- 回收站 ---------------- */

async function loadDeletedRepos() {
  const data = await get('/repos/deleted');
  $('delete-grace-days').value = data.grace_days;
  const tbody = $('deleted-table').querySelector('tbody');
  const nowSeconds = Date.now() / 1000;
  tbody.innerHTML = data.items.length
    ? data.items.map((r) => {
      const expired = Number(r.purge_after || 0) > 0 && Number(r.purge_after) <= nowSeconds;
      return `
      <tr data-id="${esc(r.repo_id)}" data-name="${esc(r.name)}">
        <td>${esc(r.name)}</td>
        <td>r${esc(r.head_rev)}</td>
        <td>${esc(fmtTime(r.deleted_at))}</td>
        <td>${esc(fmtTime(r.purge_after))}${expired ? ' <span class="badge warn">已到期</span>' : ''}</td>
        <td class="muted">${esc(r.delete_reason || '—')}</td>
        <td>
          <button class="mini" data-action="restore">恢复</button>
          <button class="mini danger" data-action="purge">彻底删除</button>
        </td>
      </tr>`;
    }).join('')
    : '<tr><td colspan="6">' + empty('回收站是空的') + '</td></tr>';
}

$('deleted-table').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action]');
  if (!button) return;
  const row = button.closest('tr');
  const id = row.dataset.id;
  const name = row.dataset.name;
  void act(async () => {
    if (button.dataset.action === 'restore') {
      await post(`/repos/${encodeURIComponent(id)}/restore`, {});
      toast(`仓库 ${name} 已恢复`);
    } else {
      const ok = window.confirm(
        `彻底删除「${name}」后不可恢复：历史版本、成员与对象都会从磁盘回收。\n如果只是暂时不用，建议保留到到期自动删除。继续？`,
      );
      if (!ok) return;
      const result = await post(`/repos/${encodeURIComponent(id)}/destroy`, {});
      toast(`已彻底删除 ${name}，释放 ${humanBytes(result.reclaimed_bytes)}`);
      if ($('repo-detail').dataset.repo === id) $('repo-detail').classList.add('hidden');
    }
    await loadRepos();
  });
});

$('refresh-deleted').addEventListener('click', () => void act(loadDeletedRepos));

$('save-delete-policy').addEventListener('click', () => {
  void act(async () => {
    const days = Number($('delete-grace-days').value || 0);
    const data = await put('/repo-delete-policy', { grace_days: days });
    toast(`注销保留期已设为 ${data.grace_days} 天`);
    await loadDeletedRepos();
  });
});

$('repos-table').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action="detail"]');
  if (!button) return;
  const row = button.closest('tr');
  openRepoDetail(row.dataset.id, row.dataset.name);
});

function openRepoDetail(repoId, name) {
  selectedRepo = repoId;
  $('repo-detail').classList.remove('hidden');
  $('repo-detail-title').textContent = `仓库详情 · ${name}`;
  $('repo-detail').dataset.repo = repoId;
  $('repo-detail').dataset.name = name;
  void act(loadRepoDetail);
}

$('close-repo-detail').addEventListener('click', () => $('repo-detail').classList.add('hidden'));

async function loadRepoDetail() {
  const id = $('repo-detail').dataset.repo;
  if (!id) return;
  const [members, quota] = await Promise.all([
    get(`/repos/${encodeURIComponent(id)}/members`),
    get(`/repos/${encodeURIComponent(id)}/quota`),
  ]);
  $('repo-members').innerHTML = members.items.length ? members.items.map((m) => `
    <div class="list-item" data-user="${esc(m.username)}">
      <div><span class="title">${esc(m.username)}</span> <span class="muted">${esc(m.display_name)}</span>
        <span class="badge">${esc(MEMBER_LABEL[m.role] || m.role)}</span></div>
      <div class="actions">
        <select data-field="role">
          ${['reader', 'writer', 'maintainer'].map((r) => `<option value="${r}">${r}</option>`).join('')}
        </select>
        <button class="mini" data-action="member-role">改角色</button>
        <button class="mini danger" data-action="member-remove">移除</button>
      </div>
    </div>`).join('') : empty('还没有成员');
  $('repo-usage').textContent = `已用 ${humanBytes(quota.usage.used_bytes)} / 上限 ${humanBytes(quota.effective.bytes)}（${esc(quota.effective.source)}；本仓库计量，含历史，跨仓库共享内容各记一份）`;
  setQuotaGb('repo-quota-gb', quota.quota_bytes);
}

$('repo-members').addEventListener('click', (event) => {
  const button = event.target.closest('[data-action]');
  if (!button) return;
  const row = button.closest('.list-item');
  const id = $('repo-detail').dataset.repo;
  const username = row.dataset.user;
  void act(async () => {
    if (button.dataset.action === 'member-role') {
      await put(`/repos/${encodeURIComponent(id)}/members/${encodeURIComponent(username)}`, { role: field(row, 'role') });
      toast('成员角色已更新');
    } else {
      await del(`/repos/${encodeURIComponent(id)}/members/${encodeURIComponent(username)}`);
      toast('成员已移除');
    }
    await loadRepoDetail();
  });
});

$('add-member-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const form = event.target;
  const id = $('repo-detail').dataset.repo;
  void act(async () => {
    await post(`/repos/${encodeURIComponent(id)}/members`, {
      username: form.username.value.trim(), role: form.role.value,
    });
    form.reset();
    toast('成员已添加');
    await loadRepoDetail();
  });
});

$('repo-quota-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const form = event.target;
  const id = $('repo-detail').dataset.repo;
  const bytes = quotaBytesFor('repo-quota-gb', form.quota_gb.value);
  void act(async () => {
    await put(`/repos/${encodeURIComponent(id)}/quota`, {
      quota_bytes: bytes,
      inherit: bytes === 0,
    });
    toast(bytes ? `仓库配额已保存：${humanBytes(bytes)}` : '仓库配额已恢复继承全局默认');
    await Promise.all([loadRepos(), loadRepoDetail()]);
  });
});

$('inherit-quota').addEventListener('click', () => {
  const id = $('repo-detail').dataset.repo;
  void act(async () => {
    await put(`/repos/${encodeURIComponent(id)}/quota`, { quota_bytes: 0, inherit: true });
    toast('已恢复继承全局默认');
    await Promise.all([loadRepos(), loadRepoDetail()]);
  });
});

$('save-repo-status').addEventListener('click', () => {
  const id = $('repo-detail').dataset.repo;
  void act(async () => {
    await post(`/repos/${encodeURIComponent(id)}/status`, { status: $('repo-status-select').value });
    toast('仓库状态已更新');
    await Promise.all([loadRepos(), loadRepoDetail()]);
  });
});

$('do-delete-repo').addEventListener('click', () => {
  const id = $('repo-detail').dataset.repo;
  const name = $('repo-detail').dataset.name || id;
  const ok = window.confirm(
    `注销「${name}」后仓库立即不可用，所有在途提交作废；保留期内可在回收站恢复，到期彻底删除。继续？`,
  );
  if (!ok) return;
  void act(async () => {
    const data = await post(`/repos/${encodeURIComponent(id)}/delete`, {
      reason: $('delete-reason').value.trim(),
    });
    toast(`已注销 ${name}，保留至 ${fmtTime((data.repo || {}).purge_after)}`);
    $('delete-reason').value = '';
    $('repo-detail').classList.add('hidden');
    await loadRepos();
  });
});

$('create-repo-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const form = event.target;
  const bytes = quotaBytesFor('create-quota-gb', form.quota_gb.value);
  void act(async () => {
    await post('/repos', {
      name: form.name.value.trim(),
      quota_bytes: bytes,
    });
    form.reset();
    setQuotaGb('create-quota-gb', bytesFromGb(form.quota_gb.value));
    toast('仓库已创建');
    await loadRepos();
  });
});

$('refresh-repos').addEventListener('click', () => void act(loadRepos));

/* ---------------- 全局配额 ---------------- */

async function loadQuota() {
  const data = await get('/quota-defaults');
  setQuotaGb('defaults-quota-gb', data.bytes);
  $('defaults-note').textContent = `当前默认：${humanBytes(data.bytes)}（0 表示未配置，按内置兜底 100 GiB）`;
}

$('defaults-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const form = event.target;
  const bytes = quotaBytesFor('defaults-quota-gb', form.quota_gb.value);
  void act(async () => {
    await put('/quota-defaults', {
      quota_bytes: bytes,
    });
    toast(bytes ? `全局默认配额已保存：${humanBytes(bytes)}` : '全局默认配额已清空（按内置兜底）');
    await loadQuota();
  });
});

$('refresh-quota').addEventListener('click', () => void act(loadQuota));

/* ---------------- LDAP ---------------- */

function ldapFormData() {
  const form = $('ldap-form');
  return {
    host: form.host.value.trim(), port: Number(form.port.value) || 636,
    tls_mode: form.tls_mode.value, enabled: form.enabled.value === '1',
    base_dn: form.base_dn.value.trim(), bind_dn: form.bind_dn.value.trim(),
    bind_password: form.bind_password.value,
    user_filter: form.user_filter.value.trim(), group_filter: form.group_filter.value.trim(),
    attr_username: form.attr_username.value.trim(),
    attr_display_name: form.attr_display_name.value.trim(),
    group_roles: form.group_roles.value,
  };
}

async function loadLdap() {
  const cfg = await get('/ldap');
  const form = $('ldap-form');
  ['host', 'port', 'tls_mode', 'base_dn', 'bind_dn', 'user_filter', 'group_filter',
    'attr_username', 'attr_display_name', 'group_roles'].forEach((key) => {
    form[key].value = cfg[key] == null ? '' : cfg[key];
  });
  form.enabled.value = cfg.enabled ? '1' : '0';
  form.bind_password.value = '';
  $('ldap-state').textContent = cfg.bind_password_set ? '服务账号密码已保存（留空表示不修改）' : '尚未设置服务账号密码';
}

$('ldap-form').addEventListener('submit', (event) => {
  event.preventDefault();
  void act(async () => {
    await put('/ldap', ldapFormData());
    toast('目录配置已保存');
    await loadLdap();
  });
});

$('test-ldap').addEventListener('click', () => {
  void act(async () => {
    const data = await post('/ldap/test', ldapFormData());
    toast(`连接成功：${data.bound_dn}（抽样 ${data.user_count_sample} 个用户）`);
  });
});

$('refresh-ldap').addEventListener('click', () => void act(loadLdap));

/* ---------------- 客户端版本 ---------------- */

/* 平台名只做展示映射；接口里始终是 darwin / windows / linux。 */
const PLATFORM_LABEL = { darwin: 'macOS', windows: 'Windows', linux: 'Linux' };

let clientReleases = [];

/* 「推送中」只给真正会被下发的那一行（同平台版本号最高且未撤回）。
   列表里同时存在 0.1.5 和 0.2.0 时，旧版本写成「旧版本」而不是也标成推送中。 */
function releaseRow(row, latest) {
  const current = latest && latest[row.platform];
  const isCurrent = !row.withdrawn && current && current.release_id === row.release_id;
  const badge = row.withdrawn
    ? '<span class="badge">已撤回</span>'
    : isCurrent
      ? '<span class="badge ok">推送中</span>'
      : '<span class="badge">旧版本</span>';
  return `<tr data-id="${esc(row.release_id)}">
    <td>${esc(PLATFORM_LABEL[row.platform] || row.platform)}</td>
    <td>${esc(row.version)}</td>
    <td>${badge}</td>
    <td class="wrap">${esc(row.file_name)}</td>
    <td>${esc(humanBytes(row.size_bytes))}</td>
    <td>${esc(fmtTime(row.uploaded_at))}</td>
    <td class="wrap">${esc(row.notes || '—')}</td>
    <td>
      <button class="ghost" data-act="withdraw" data-withdrawn="${row.withdrawn ? '0' : '1'}">${row.withdrawn ? '恢复推送' : '撤回'}</button>
      <button class="ghost danger" data-act="delete">删除</button>
    </td>
  </tr>`;
}

async function loadClients() {
  const data = await get('/client-releases');
  clientReleases = data.items || [];
  const latest = data.latest || {};
  $('clients-latest').textContent = Object.keys(PLATFORM_LABEL)
    .map((platform) => {
      const item = latest[platform];
      return `${PLATFORM_LABEL[platform]} ${item ? 'v' + item.version : '—'}`;
    })
    .join(' · ');
  $('clients-table').querySelector('tbody').innerHTML = clientReleases.length
    ? clientReleases.map((row) => releaseRow(row, latest)).join('')
    : '<tr><td colspan="8" class="empty">还没有上传过客户端版本</td></tr>';
}

$('refresh-clients').addEventListener('click', () => void act(loadClients));

$('clients-table').addEventListener('click', (event) => {
  const button = event.target.closest('button[data-act]');
  if (!button) return;
  const id = button.closest('tr').dataset.id;
  const row = clientReleases.find((item) => item.release_id === id);
  if (!row) return;
  void act(async () => {
    if (button.dataset.act === 'withdraw') {
      const withdrawn = button.dataset.withdrawn === '1';
      await post(`/client-releases/${encodeURIComponent(id)}/withdraw`, { withdrawn });
      toast(withdrawn ? `已撤回 ${row.version}，推送回落到次高版本` : `已恢复推送 ${row.version}`);
      await loadClients();
      return;
    }
    if (!window.confirm(`彻底删除 ${row.version} 的安装包？删除后已安装该版本的客户端也拿不到这份文件。`)) return;
    await del(`/client-releases/${encodeURIComponent(id)}`);
    toast(`已删除 ${row.version}`);
    await loadClients();
  });
});

/* 上传用 XHR 而不是 fetch：只有 XHR 能拿到上传进度，几百 MiB 的安装包
   不给进度条就没法判断是卡住还是在传。 */
$('upload-release-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const form = $('upload-release-form');
  const fileInput = $('release-file');
  const file = fileInput.files && fileInput.files[0];
  if (!file) {
    toast('请选择要上传的安装包', true);
    return;
  }
  const body = new FormData();
  body.append('platform', form.platform.value);
  body.append('version', form.version.value.trim());
  body.append('notes', form.notes.value);
  body.append('file', file, file.name);

  const bar = $('upload-bar');
  const fill = $('upload-fill');
  const label = $('upload-progress');
  const button = form.querySelector('button[type="submit"]');
  button.disabled = true;
  bar.classList.remove('hidden');
  fill.style.width = '0%';
  label.textContent = `上传中… 0%（${humanBytes(file.size)}）`;

  const xhr = new XMLHttpRequest();
  xhr.open('POST', '/api/client-releases');
  if (token) xhr.setRequestHeader('Authorization', `Bearer ${token}`);
  xhr.upload.addEventListener('progress', (progress) => {
    if (!progress.lengthComputable) return;
    const percent = Math.round((progress.loaded / progress.total) * 100);
    fill.style.width = `${percent}%`;
    label.textContent = `上传中… ${percent}%（${humanBytes(progress.loaded)} / ${humanBytes(progress.total)}）`;
  });
  const reset = () => {
    button.disabled = false;
    bar.classList.add('hidden');
  };
  xhr.addEventListener('load', () => {
    reset();
    let body2 = null;
    try {
      body2 = JSON.parse(xhr.responseText);
    } catch {
      body2 = null;
    }
    if (xhr.status === 401 || xhr.status === 403) {
      signOut();
      label.textContent = '';
      toast('登录已失效，请重新登录', true);
      return;
    }
    if (!body2 || !body2.ok) {
      label.textContent = '';
      toast((body2 && body2.message) || `上传失败（HTTP ${xhr.status}）`, true);
      return;
    }
    const release = body2.data.release;
    label.textContent = `已推送 v${release.version}（${humanBytes(release.size_bytes)}）`;
    toast(`v${release.version} 已上传，低于它的客户端会收到升级提示`);
    form.reset();
    void act(loadClients);
  });
  xhr.addEventListener('error', () => {
    reset();
    label.textContent = '';
    toast('上传失败：无法连接服务端', true);
  });
  xhr.addEventListener('abort', () => {
    reset();
    label.textContent = '';
    toast('已取消上传');
  });
  xhr.send(body);
});

/* ---------------- 意见反馈 ---------------- */

const FEEDBACK_CATEGORY = { bug: '问题反馈', idea: '功能建议', other: '其他' };
const FEEDBACK_PLATFORM = { darwin: 'macOS', windows: 'Windows', linux: 'Linux' };

let feedbackMode = 'pending';
let feedbackRows = [];

function feedbackItem(row) {
  const handled = row.handled_at != null;
  const badge = handled
    ? '<span class="badge ok">已处理</span>'
    : '<span class="badge warn">待处理</span>';
  const contact = row.contact ? ` · 联系方式 ${esc(row.contact)}` : '';
  const version = row.app_version ? ` · v${esc(row.app_version)}` : '';
  const platform = row.platform
    ? ` · ${esc(FEEDBACK_PLATFORM[row.platform] || row.platform)}`
    : '';
  return `<div class="feedback-item" data-id="${esc(row.feedback_id)}">
    <div class="main">
      <div class="head">
        <span class="who">${esc(FEEDBACK_CATEGORY[row.category] || row.category)}</span>
        ${badge}
        <span class="meta">${esc(row.display_name || row.username)}（${esc(row.username)}） · ${esc(fmtTime(row.created_at))}${version}${platform}${contact}</span>
      </div>
      <p class="body">${esc(row.content)}</p>
      ${handled ? `<p class="meta">由 ${esc(row.handled_by || '管理员')} 于 ${esc(fmtTime(row.handled_at))} 标记已处理</p>` : ''}
    </div>
    <div class="actions">
      <button class="ghost" data-act="handled" data-handled="${handled ? '0' : '1'}">${handled ? '重新打开' : '标记已处理'}</button>
      <button class="ghost danger" data-act="delete">删除</button>
    </div>
  </div>`;
}

async function loadFeedback() {
  const filter = feedbackMode === 'all' ? 'all' : feedbackMode;
  const data = await get(`/client-feedback?handled=${encodeURIComponent(filter)}`);
  feedbackRows = data.items || [];
  $('feedback-pending').textContent = data.pending ? `（${data.pending} 条待处理）` : '';
  $('feedback-list').innerHTML = feedbackRows.length
    ? feedbackRows.map(feedbackItem).join('')
    : empty(feedbackMode === 'pending' ? '没有待处理的反馈' : '暂无反馈');
}

$('refresh-feedback').addEventListener('click', () => void act(loadFeedback));

$('feedback-mode').addEventListener('click', (event) => {
  const button = event.target.closest('.seg');
  if (!button) return;
  feedbackMode = button.dataset.mode;
  document.querySelectorAll('#feedback-mode .seg').forEach((node) => {
    node.classList.toggle('active', node === button);
  });
  void act(loadFeedback);
});

$('feedback-list').addEventListener('click', (event) => {
  const button = event.target.closest('button[data-act]');
  if (!button) return;
  const id = button.closest('.feedback-item').dataset.id;
  const row = feedbackRows.find((item) => item.feedback_id === id);
  if (!row) return;
  void act(async () => {
    if (button.dataset.act === 'handled') {
      const handled = button.dataset.handled === '1';
      await post(`/client-feedback/${encodeURIComponent(id)}/handled`, { handled });
      toast(handled ? '已标记为处理完成' : '已重新打开');
    } else {
      if (!window.confirm('删除这条反馈？删除后无法恢复。')) return;
      await del(`/client-feedback/${encodeURIComponent(id)}`);
      toast('已删除');
    }
    await loadFeedback();
  });
});

/* ---------------- 空间治理 ---------------- */

function selectedPaths() {
  return Array.from($('candidate-list').querySelectorAll('input[type="checkbox"]:checked'))
    .map((node) => node.value);
}

async function loadSpace() {
  if (!allRepos.length) await loadRepos();
  const select = $('space-repo');
  if (!select.value) {
    $('candidate-list').innerHTML = empty('请先创建仓库');
    return;
  }
  selectedRepo = select.value;
  const id = encodeURIComponent(selectedRepo);
  const [candidates, purged] = await Promise.all([
    get(`/repos/${id}/candidates`), get(`/repos/${id}/purged`),
  ]);
  $('candidate-list').innerHTML = candidates.items.length ? candidates.items.map((c) => `
    <div class="list-item">
      <label class="check"><input type="checkbox" value="${esc(c.path)}" /> ${esc(c.path)}</label>
      <span class="meta">逻辑 ${esc(humanBytes(c.logical_bytes))} · 独占 ${esc(humanBytes(c.unique_bytes))} · r${esc(c.first_seen_rev)}~r${esc(c.last_modified_rev)}</span>
    </div>`).join('') : empty('没有可清理的顶层目录');
  $('purged-list').innerHTML = purged.items.length ? purged.items.map((p) => `
    <div class="list-item" data-id="${esc(p.purge_id)}">
      <div><span class="title">${esc(p.path)}</span> <span class="badge ${p.state === 'pending' ? 'warn' : ''}">${esc(p.state)}</span>
        <div class="meta">${esc(p.reason || '—')} · ${esc(fmtTime(p.created_at))}</div></div>
      <div class="actions"></div>
    </div>`).join('') : empty('回收站为空');
  $('space-result').textContent = '';
}

$('space-repo').addEventListener('change', () => {
  selectedRepo = $('space-repo').value;
  void act(loadSpace);
});

$('estimate-purge').addEventListener('click', () => {
  void act(async () => {
    const paths = selectedPaths();
    if (!paths.length) throw new Error('请先勾选要清理的目录');
    const data = await post(`/repos/${encodeURIComponent(selectedRepo)}/estimate`, { paths });
    $('space-result').textContent = `预估可释放 ${humanBytes(data.reclaimable_bytes)}（共享 ${humanBytes(data.shared_bytes)}，涉及 ${data.affected_revisions} 个版本）`;
  });
});

$('purge-selected').addEventListener('click', () => {
  void act(async () => {
    const paths = selectedPaths();
    if (!paths.length) throw new Error('请先勾选要清理的目录');
    if (!window.confirm(`确认彻底删除 ${paths.length} 个路径？内容字节会被立即回收，无法撤销。`)) return;
    const data = await post(`/repos/${encodeURIComponent(selectedRepo)}/purge`, {
      paths, reason: '管理端彻底删除',
    });
    $('space-result').textContent = `已生成 r${data.rev}，预计释放 ${humanBytes(data.estimate.reclaimable_bytes)}，GC 任务 ${data.gc_job_id}`;
    await loadSpace();
  });
});

$('run-gc').addEventListener('click', () => {
  void act(async () => {
    const data = await post(`/repos/${encodeURIComponent(selectedRepo)}/gc`, {});
    $('space-result').textContent = `GC ${data.state}：回收 ${humanBytes(data.reclaimed_bytes)}，清理对象 ${data.swept_objects}`;
    await loadSpace();
  });
});

/* ---------------- 启动 ---------------- */

syncQuotaNotes();

async function bootstrap() {
  if (!token) return;
  try {
    const user = await get('/session');
    showApp(user);
  } catch {
    signOut();
  }
}

void bootstrap();
