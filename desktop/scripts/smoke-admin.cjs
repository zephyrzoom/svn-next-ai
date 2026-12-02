#!/usr/bin/env node
/**
 * 内置 Web 管理端的端到端冒烟（不需要浏览器 / Electron）。
 *
 * 起真实 `vcs serve`，用 HTTP 验证：静态页面可访问、未登录被拒、管理员登录、
 * 全库视图、审批列表、直通建库、成员 / 配额 / 用户治理接口可用。
 * 管理端端口由内核分配，避免与并行任务抢固定 8080。
 *
 * 用法：node scripts/smoke-admin.cjs（需先在仓库根 cargo build -p vcs-cli）
 */
'use strict';

const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');

const ROOT = path.resolve(__dirname, '..', '..');
const BIN = path.join(ROOT, 'target', 'debug', 'vcs');
const WORK = fs.mkdtempSync(path.join(os.tmpdir(), 'vcs-admin-smoke-'));
// 反馈只能由登录用户经 gRPC 提交（管理端没有任何「代写」接口），所以这里复用
// 桌面端编译好的客户端制造数据。缺 dist 时跳过数据链路断言（cargo test 的
// e2e 已覆盖同一条路径），路由与鉴权仍然照测。
let VcsClientClass = null;
try {
  ({ VcsClient: VcsClientClass } = require(path.join(__dirname, '..', 'dist', 'main', 'client.js')));
} catch {
  VcsClientClass = null;
}
const STORE = path.join(WORK, 'store');
const PASSWORD = 'Abcdef1!';

function step(message) {
  process.stdout.write(`\n▶ ${message}\n`);
}

function fail(message) {
  process.stderr.write(`\n✗ ${message}\n`);
  throw new Error(message);
}

function check(condition, message) {
  if (!condition) fail(message);
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port;
      server.close(() => resolve(port));
    });
  });
}

function startServer(grpcPort, adminPort) {
  return new Promise((resolve, reject) => {
    const child = spawn(
      BIN,
      ['--store', STORE, 'serve',
        '--listen', `127.0.0.1:${grpcPort}`,
        '--admin-listen', `127.0.0.1:${adminPort}`,
        '--maintenance-interval', '0'],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    );
    const timer = setTimeout(() => reject(new Error('服务端启动超时')), 15000);
    let buffer = '';
    child.stdout.on('data', (chunk) => {
      buffer += chunk.toString();
      if (buffer.includes('Web 管理端已启动')) {
        clearTimeout(timer);
        resolve(child);
      }
    });
    child.stderr.on('data', (chunk) => process.stderr.write(chunk));
    child.on('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`服务端提前退出（code=${code}）`));
    });
  });
}

async function api(base, route, { method = 'GET', body, token } = {}) {
  const headers = {};
  if (token) headers.Authorization = `Bearer ${token}`;
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  const res = await fetch(`${base}${route}`, {
    method, headers, body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    data = text;
  }
  return { status: res.status, data };
}

async function main() {
  if (!fs.existsSync(BIN)) fail(`找不到 ${BIN}，请先执行 cargo build -p vcs-cli`);
  const init = spawnSync(
    BIN,
    ['--store', STORE, 'init-admin', '--username', 'alice', '--name', '管理员', '--password', PASSWORD],
    { encoding: 'utf8' },
  );
  if (init.status !== 0) fail(`init-admin 失败：${init.stderr || init.stdout}`);

  const grpcPort = await freePort();
  const adminPort = await freePort();
  const base = `http://127.0.0.1:${adminPort}`;
  step(`启动服务：gRPC ${grpcPort} / 管理端 ${adminPort}`);
  const server = await startServer(grpcPort, adminPort);

  try {
    step('静态页面与鉴权');
    for (const [route, needle] of [['/', 'Web 管理端'], ['/app.js', 'svn-next'], ['/styles.css', ':root']]) {
      const res = await fetch(`${base}${route}`);
      check(res.status === 200, `${route} 返回 ${res.status}`);
      check((await res.text()).includes(needle), `${route} 内容缺失`);
    }
    const html = await (await fetch(`${base}/`)).text();
    check(!html.includes('refresh-space'), '空间治理不应再有「加载」按钮');
    const js = await (await fetch(`${base}/app.js`)).text();
    check(js.includes('space: loadSpace'), '空间治理应随切换自动加载');
    // 审批拒绝不强制填原因：点「拒绝」就提交，审批意见框有内容才带上。
    check(!js.includes('拒绝原因（必填）'), '拒绝不应再弹「拒绝原因（必填）」');
    check(js.includes('rejectBody'), '拒绝应复用可选审批意见');
    // 审批历史：处理过的申请要能在管理端翻到。
    check(html.includes('审批历史'), '审批台应有「审批历史」入口');
    check(html.includes('history-table'), '审批历史应有合并表');
    check(js.includes('loadApprovalHistory'), '审批历史应有独立加载逻辑');
    // 回收站：注销的仓库要能从管理端恢复或立即彻底删除。
    check(html.includes('回收站') && html.includes('deleted-table'), '仓库页应有回收站');
    check(js.includes('loadDeletedRepos'), '回收站应有独立加载逻辑');
    // 客户端版本分发：上传入口、列表与推送状态。
    check(html.includes('view-clients') && html.includes('upload-release-form'), '应有客户端版本页与上传表单');
    check(js.includes('loadClients') && js.includes('/client-releases'), '客户端版本页应有独立加载逻辑');
    let res = await api(base, '/api/overview');
    check(res.status === 401, `未登录应返回 401，实际 ${res.status}`);
    res = await api(base, '/api/login', { method: 'POST', body: { username: 'alice', password: 'wrong' } });
    check(res.status === 400, `错误口令应被拒，实际 ${res.status}`);

    step('管理员登录与全库视图');
    res = await api(base, '/api/login', {
      method: 'POST', body: { username: 'alice', password: PASSWORD, source: 'LOCAL' },
    });
    check(res.status === 200 && res.data.ok && res.data.data.token, '管理员登录失败');
    const token = res.data.data.token;
    for (const route of ['/api/session', '/api/overview', '/api/users',
      '/api/registrations?state=pending', '/api/repo-requests?state=pending',
      '/api/repo-expansions?state=pending', '/api/storage',
      '/api/repos', '/api/quota-defaults', '/api/ldap']) {
      res = await api(base, route, { token });
      check(res.status === 200 && res.data.ok, `GET ${route} 失败：${JSON.stringify(res.data)}`);
    }

    step('磁盘容量与扩容审批视图');
    // 概览里的容量必须是数据卷的真实数字，不是按仓库计量出来的账。
    res = await api(base, '/api/overview', { token });
    check(typeof res.data.data.pending_feedback === 'number', '概览应带待处理反馈数');
    check(
      res.status === 200 && res.data.data.storage && res.data.data.storage.total_bytes > 0,
      '概览应带出数据卷真实容量',
    );
    res = await api(base, '/api/repo-expansions?state=pending', { token });
    check(res.status === 200 && Array.isArray(res.data.data.items), '扩容申请列表结构不对');
    check(res.data.data.storage.total_bytes > 0, '扩容审批页应带出磁盘容量');
    check(res.data.data.step_bytes > 0, '扩容步长缺失');

    step('审批历史接口');
    // 历史视图按类型各取一次「不带 state」的完整列表，再按结果筛选；三个状态过滤也都要通。
    for (const route of ['/api/registrations', '/api/repo-requests', '/api/repo-expansions']) {
      res = await api(base, route, { token });
      check(res.status === 200 && Array.isArray(res.data.data.items), `${route} 历史列表结构不对`);
    }
    for (const route of ['/api/registrations?state=approved', '/api/repo-requests?state=rejected',
      '/api/repo-expansions?state=expired']) {
      res = await api(base, route, { token });
      check(res.status === 200 && Array.isArray(res.data.data.items), `${route} 状态过滤不可用`);
    }

    step('直通建库与仓库治理');
    res = await api(base, '/api/repos', {
      method: 'POST', token, body: { name: 'reports', quota_bytes: 0 },
    });
    check(res.status === 200 && res.data.ok, '直通新建失败');
    const repoId = res.data.data.repo.repo_id;
    const repo = `/api/repos/${encodeURIComponent(repoId)}`;
    res = await api(base, `${repo}/members`, { token });
    check(res.status === 200 && res.data.data.items.length === 1, '管理端应能查看任意仓库成员');
    res = await api(base, `${repo}/quota`, { method: 'PUT', token, body: { quota_bytes: 2097152, inherit: false } });
    check(res.status === 200 && res.data.data.effective.bytes === 2097152, '单仓库配额覆盖失败');
    // 仓库列表要能一眼看到每行的配额与用量（管理端「全部仓库」表的配额列）。
    res = await api(base, '/api/repos', { token });
    const listed = res.data.data.items.find((r) => r.repo_id === repoId);
    check(!!listed && !!listed.quota, '仓库列表应带出配额信息');
    check(listed.quota.effective.bytes === 2097152, '仓库列表的配额上限应与详情一致');
    res = await api(base, `${repo}/quota`, { token });
    check(listed.quota.used_bytes === res.data.data.usage.used_bytes,
      '仓库列表的用量应与详情页同口径');
    res = await api(base, `${repo}/candidates`, { token });
    check(res.status === 200 && res.data.ok, '空间治理接口不可达');
    res = await api(base, `${repo}/status`, { method: 'POST', token, body: { status: 'Disabled' } });
    check(res.status === 200 && res.data.ok, '仓库状态变更失败');

    step('注销与回收站');
    res = await api(base, '/api/repo-delete-policy', { method: 'PUT', token, body: { grace_days: 5 } });
    check(res.status === 200 && res.data.data.grace_days === 5, '注销保留期保存失败');
    res = await api(base, `${repo}/delete`, { method: 'POST', token, body: { reason: '冒烟注销' } });
    check(res.status === 200 && res.data.data.repo.status === 'Deleted', '管理员注销仓库失败');
    res = await api(base, '/api/repos/deleted', { token });
    check(res.status === 200 && res.data.data.items.length === 1, '回收站应列出已注销仓库');
    check(res.data.data.grace_days === 5, '回收站应带出保留天数');
    check(res.data.data.items[0].delete_reason === '冒烟注销', '回收站应保留注销理由');
    res = await api(base, '/api/repos', { token });
    check(!res.data.data.items.some((r) => r.repo_id === repoId), '已注销仓库不该出现在全部仓库里');
    // 注销后仓库不可用；恢复后回到注销前的状态（这里是停用）。
    res = await api(base, `${repo}/status`, { method: 'POST', token, body: { status: 'Active' } });
    check(res.status === 400, '注销的仓库不能用状态接口绕过恢复');
    res = await api(base, `${repo}/restore`, { method: 'POST', token });
    check(res.status === 200 && res.data.data.repo.status === 'Disabled', '恢复应回到注销前状态');
    // 再注销并立即彻底删除：回收站清空。
    await api(base, `${repo}/delete`, { method: 'POST', token, body: { reason: '' } });
    res = await api(base, `${repo}/destroy`, { method: 'POST', token });
    check(res.status === 200 && res.data.data.repo_id === repoId, '彻底删除失败');
    res = await api(base, '/api/repos/deleted', { token });
    check(res.data.data.items.length === 0, '彻底删除后回收站应为空');
    res = await api(base, '/api/repo-delete-policy', { method: 'PUT', token, body: { grace_days: 30 } });
    check(res.status === 200, '注销保留期恢复默认失败');

    step('用户与全局配额');
    res = await api(base, '/api/users', {
      method: 'POST', token,
      body: { username: 'bob', display_name: '鲍勃', password: 'Bobpass1!', role: 'user' },
    });
    check(res.status === 200 && res.data.ok, '直接建号失败');
    const bob = res.data.data.user.user_id;
    res = await api(base, `/api/users/${encodeURIComponent(bob)}/status`, { method: 'POST', token, body: { active: false } });
    check(res.status === 200 && res.data.ok, '停用账号失败');
    res = await api(base, '/api/quota-defaults', { method: 'PUT', token, body: { quota_bytes: 4194304 } });
    check(res.status === 200 && res.data.ok, '全局默认配额保存失败');
    res = await api(base, '/api/session', { token: 'bogus-token' });
    check(res.status === 401, '无效 token 应被拒');

    step('客户端版本分发');
    res = await api(base, '/api/client-releases', { token });
    check(res.status === 200 && res.data.ok && res.data.data.items.length === 0, '初始应没有客户端版本');
    check(res.data.data.latest.darwin === null, '初始 darwin 不应有推送版本');

    // multipart 上传：Node 18+ 的原生 FormData / Blob，不打额外依赖。
    const payload = Buffer.from(Array.from({ length: 200_000 }, (_, i) => i % 251));
    const form = new FormData();
    form.append('platform', 'darwin');
    form.append('version', '0.2.0');
    form.append('notes', '冒烟版本');
    form.append('file', new Blob([payload]), 'svn-next-0.2.0.dmg');
    res = await fetch(`${base}/api/client-releases`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${token}` },
      body: form,
    });
    let uploaded = await res.json();
    check(res.status === 200 && uploaded.ok, `上传客户端版本失败：${JSON.stringify(uploaded)}`);
    check(uploaded.data.release.version === '0.2.0', '上传后版本号不对');
    check(uploaded.data.release.size_bytes === payload.length, '大小应与上传文件一致');
    check(/^[0-9a-f]{64}$/.test(uploaded.data.release.content_hash), '应返回 blake3 哈希');

    // 同平台同版本不允许重复上传。
    const dup = new FormData();
    dup.append('platform', 'darwin');
    dup.append('version', '0.2.0');
    dup.append('file', new Blob([payload]), 'again.dmg');
    res = await fetch(`${base}/api/client-releases`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${token}` },
      body: dup,
    });
    check(res.status === 400, `重复版本应被拒，实际 ${res.status}`);

    res = await api(base, '/api/client-releases', { token });
    const releaseId = res.data.data.items[0].release_id;
    check(res.data.data.latest.darwin.release_id === releaseId, '最新版本应指向刚上传的那份');

    res = await api(base, `/api/client-releases/${encodeURIComponent(releaseId)}/withdraw`, {
      method: 'POST', token, body: { withdrawn: true },
    });
    check(res.status === 200 && res.data.ok, '撤回失败');
    res = await api(base, '/api/client-releases', { token });
    check(res.data.data.latest.darwin === null, '撤回后不应再有推送版本');

    res = await api(base, `/api/client-releases/${encodeURIComponent(releaseId)}`, {
      method: 'DELETE', token,
    });
    check(res.status === 200 && res.data.ok, '删除客户端版本失败');
    res = await api(base, '/api/client-releases', { token });
    check(res.data.data.items.length === 0, '删除后列表应为空');
    res = await api(base, '/api/client-releases');
    check(res.status === 401, '未登录不应能管理客户端版本');

    step('客户端意见反馈');
    res = await api(base, '/api/client-feedback', { token });
    check(res.status === 200 && res.data.ok, '反馈列表接口应可用');
    check(Array.isArray(res.data.data.items) && res.data.data.items.length === 0, '初始应没有反馈');
    res = await api(base, '/api/client-feedback');
    check(res.status === 401, '未登录不应能查看反馈');

    if (VcsClientClass) {
      const grpc = new VcsClientClass(`127.0.0.1:${grpcPort}`);
      try {
        await grpc.login('alice', PASSWORD, 'LOCAL', false);
        const feedbackId = await grpc.submitFeedback({
          category: 'bug',
          content: '冒烟反馈：更新大文件时进度卡住',
          contact: 'alice@example.com',
          appVersion: '0.1.0',
          platform: 'darwin',
        });
        check(feedbackId.startsWith('fb_'), `应返回反馈 id，实际 ${feedbackId}`);

        res = await api(base, '/api/client-feedback?handled=pending', { token });
        check(res.data.data.items.length === 1, '待处理列表应有 1 条');
        check(res.data.data.pending === 1, '待处理计数应为 1');
        const row = res.data.data.items[0];
        check(row.username === 'alice' && row.display_name === '管理员', '反馈应记录提交人快照');
        check(row.content.includes('进度卡住'), '反馈内容应原样返回');
        check(row.platform === 'darwin' && row.app_version === '0.1.0', '应带版本与平台');

        res = await api(base, `/api/client-feedback/${encodeURIComponent(feedbackId)}/handled`, {
          method: 'POST', token, body: { handled: true },
        });
        check(res.status === 200 && res.data.ok, '标记已处理失败');
        res = await api(base, '/api/client-feedback', { token });
        check(res.data.data.pending === 0, '标记后待处理应为 0');
        res = await api(base, '/api/client-feedback?handled=handled', { token });
        check(res.data.data.items.length === 1, '已处理列表应有 1 条');

        res = await api(base, `/api/client-feedback/${encodeURIComponent(feedbackId)}`, {
          method: 'DELETE', token,
        });
        check(res.status === 200 && res.data.ok, '删除反馈失败');
        res = await api(base, '/api/client-feedback', { token });
        check(res.data.data.items.length === 0, '删除后列表应为空');
      } finally {
        grpc.close();
      }
    } else {
      process.stdout.write('  （缺少 desktop/dist，跳过反馈数据链路断言）\n');
    }

    process.stdout.write('\n✓ Web 管理端冒烟通过（页面 / 鉴权 / 审批 / 仓库 / 用户 / 配额 / 客户端版本 / 反馈 / 治理）\n');
  } finally {
    server.kill();
    fs.rmSync(WORK, { recursive: true, force: true });
  }
}

main().catch((err) => {
  process.stderr.write(`\n✗ ${err.message}\n`);
  process.exitCode = 1;
});
