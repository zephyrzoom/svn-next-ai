#!/usr/bin/env node
/**
 * 界面层运行时冒烟（可选，本地执行）：真的启动 Electron，加载真实页面与 preload。
 *
 * 和 check-startup-assets.cjs 的分工：
 *   - 后者是纯静态的「启动契约」检查，CI 里必跑，抓的是资源漏拷 / 路径漂移；
 *   - 本脚本抓静态检查抓不到的：CSP 挡住脚本、preload 桥接失败、app.js 启动即抛错。
 * 需要本机装了 Electron 二进制且有图形环境；CI 的 desktop job 刻意跳过二进制下载，
 * 所以 CI 不跑这一步。Linux 无 DISPLAY 时请用 `xvfb-run npm run smoke:ui`。
 *
 * 单文件双模式：
 *   `node scripts/smoke-ui.cjs`  → require('electron') 得到二进制路径，负责拉起 Electron；
 *   `electron scripts/smoke-ui.cjs` → require('electron') 得到 API，负责执行校验。
 */
'use strict';

const fs = require('node:fs');
const path = require('node:path');

const electronModule = require('electron');

if (typeof electronModule === 'string') {
  launch(electronModule);
} else {
  verify(electronModule);
}

function launch(binary) {
  if (!fs.existsSync(binary)) {
    console.error(`找不到 Electron 二进制：${binary}`);
    console.error('本冒烟只在本地开发机可用（CI 设置了 ELECTRON_SKIP_BINARY_DOWNLOAD=1）。');
    process.exit(1);
  }
  const { spawn } = require('node:child_process');
  const env = { ...process.env };
  // Electron 系 IDE 的内置终端会继承这个变量，令 Electron 退化成纯 Node。
  delete env.ELECTRON_RUN_AS_NODE;
  // 容器 / 受限沙箱里 Chromium 起不了 GPU 与网络子进程，默认关掉 Chromium 层的
  // sandbox（webPreferences.sandbox 仍在，preload 的受限上下文照样被验证）。
  // 需要原样复现桌面环境时，用 VCS_SMOKE_UI_FLAGS 覆盖整组开关。
  const flags = process.env.VCS_SMOKE_UI_FLAGS
    ? process.env.VCS_SMOKE_UI_FLAGS.split(/\s+/).filter(Boolean)
    : ['--disable-gpu', '--no-sandbox'];
  const child = spawn(binary, [__filename, ...flags], { stdio: 'inherit', env });
  child.on('error', (err) => {
    console.error(`启动 Electron 失败：${err.message}`);
    process.exit(1);
  });
  child.on('exit', (code, signal) => process.exit(code === null ? (signal ? 1 : 0) : code));
}

function verify({ app, BrowserWindow, ipcMain }) {
  const DESKTOP = path.resolve(__dirname, '..');
  const page = path.join(DESKTOP, 'dist', 'renderer', 'index.html');
  const preload = path.join(DESKTOP, 'dist', 'preload', 'index.js');
  const mainEntry = path.join(DESKTOP, 'dist', 'main', 'index.js');
  const PREFS = {
    target: 'smoke.example:50051',
    username: 'smoke',
    displayName: '张爱丽',
    hasToken: false,
    canPersistToken: true,
    sessionExpiresAt: 0,
  };
  const problems = [];
  let settled = false;

  function finish(info) {
    if (settled) return;
    settled = true;
    const pass = problems.length === 0 && Boolean(info && info.pass);
    console.log(`SMOKE_UI_RESULT=${JSON.stringify({ pass, problems, info })}`);
    app.exit(pass ? 0 : 1);
  }

  setTimeout(() => finish({ pass: false, fatal: '超时未完成（15s）' }), 15000).unref();

  if (![page, preload, mainEntry].every((file) => fs.existsSync(file))) {
    finish({ pass: false, fatal: '构建产物不全，先执行 npm run build' });
    return;
  }

  // 从真实主进程产物里抽出所有 IPC 通道名并打桩：不连服务端，但要让 app.js 的
  // bootstrap（loadPrefs / tryResume）能跑完，才能证明 preload 桥是通的。
  const channels = new Set(
    [
      ...fs
        .readFileSync(mainEntry, 'utf8')
        .matchAll(/ipcMain\.handle\(\s*['"](vcs:[^'"]+)['"]/g),
    ].map((match) => match[1]),
  );
  if (channels.size === 0) {
    problems.push('未能从主进程产物提取 IPC 通道，检查规则可能与源码脱节');
  }
  // 地址不再显示在界面上，只能靠 IPC 记录证明「保存 / 恢复默认」真的落到了主进程。
  const setTargetCalls = [];
  // 「选择…」接进已有工作副本的回归：pickDir 固定给一个「带 wc.db」的目录，wcInfo 只对
  // 它返回合法的工作副本信息；vcs:checkout 一次都不许被调用（那意味着整盘重铺）。
  const ADOPT_DIR = '/tmp/wc-adopt';
  const OTHER_DIR = '/tmp/wc-other';
  // 目录被用户删掉的回归：GONE_DIR 的 status 只回 missing（主进程不会把它重新建出来），
  // verifyRepoDirs 也只把「还活着的那份」留在映射里。
  const GONE_DIR = '/tmp/wc-gone';
  const LIVE_DIR = '/tmp/wc-live';
  const checkoutCalls = [];
  // 清理空间的请求参数：断言「勾选被规范化后再提交」只能在这里看。
  const cleanupCalls = { purges: [] };
  // 多份工作副本的回归会真的走一遍「切换 / 移出」，那两条路径会扫描工作副本：
  // 给 status / diff 塞合法数据，免得断言被 null 数据带偏。status 的 repoId 跟着目录走，
  // 否则跨仓库绑定后 refreshStatus 会把上下文又切回去。
  const stubData = {
    'vcs:loadPrefs': PREFS,
    'vcs:diff': [],
    'vcs:log': [],
  };
  // 自动刷新回归用：vcs:status 的变更条目从这里取，测试中途改它来模拟
  // 「用户在外面改了文件」。默认空表，不影响其它用例。
  const liveStatus = { entries: [], conflicts: [] };
  for (const channel of channels) {
    ipcMain.handle(channel, async (_event, ...args) => {
      if (channel === 'vcs:setTarget') setTargetCalls.push(args[0]);
      if (channel === 'vcs:checkout') {
        checkoutCalls.push(args);
        // 稀疏检出回归要真的走完 checkout()，所以回一份合法的检出结果。
        // args = [repoId, dir, rev, paths]，第 4 项正是界面勾选出来的稀疏规则。
        return {
          ok: true,
          data: { dir: args[1], rev: 3, files: 1, paths: args[3] || [] },
        };
      }
      if (channel === 'vcs:pickDir') return { ok: true, data: ADOPT_DIR };
      if (channel === 'vcs:tree') {
        return {
          ok: true,
          data: ['src/main.rs', 'src/api/v1.rs', 'docs/readme.md', 'README.md'],
        };
      }
      if (channel === 'vcs:getQuota') {
        return { ok: true, data: { usedBytes: 2048, limitBytes: 4096, source: 3 } };
      }
      if (channel === 'vcs:purge') {
        cleanupCalls.purges.push(args);
        return { ok: true, data: { newRev: 9, gcJobId: 'gc_x' } };
      }
      if (channel === 'vcs:deletedPaths') {
        // 与服务端语义一致：已经彻底删除的路径不再出现在待清理列表里。
        return { ok: true, data: cleanupCalls.purges.length ? [] : ['old/big.bin'] };
      }
      if (channel === 'vcs:setSparseRules') {
        return {
          ok: true,
          data: {
            added: 1,
            removed: 3,
            prunedDirs: 2,
            keptDirs: ['docs'],
            rules: args[1] || [],
          },
        };
      }
      if (channel === 'vcs:wcInfo') {
        return {
          ok: true,
          data:
            args[0] === ADOPT_DIR
              ? { repoId: 'r1', rev: 9, sparseRules: [] }
              : null,
        };
      }
      if (channel === 'vcs:status') {
        if (args[0] === GONE_DIR) {
          return {
            ok: true,
            data: { repoId: '', rev: 0, entries: [], conflicts: [], missing: true },
          };
        }
        return {
          ok: true,
          data: {
            repoId: args[0] === OTHER_DIR ? 'r2' : 'r1',
            rev: 2,
            entries: liveStatus.entries.slice(),
            conflicts: liveStatus.conflicts.slice(),
            missing: false,
          },
        };
      }
      if (channel === 'vcs:verifyRepoDirs') {
        return {
          ok: true,
          data: { dirs: { r1: [LIVE_DIR] }, removed: [{ repoId: 'r1', dir: GONE_DIR }] },
        };
      }
      const data = Object.prototype.hasOwnProperty.call(stubData, channel)
        ? stubData[channel]
        : null;
      return { ok: true, data };
    });
  }
  // 免登录改成默认行为后，界面上已经没有开关可查：直接钉住主进程契约，
  // 防止某次重构把桌面端登录又退回 12 小时会话。
  const mainSrc = fs.readFileSync(mainEntry, 'utf8');
  const fixedLongSession =
    /const DESKTOP_REMEMBER_ME\s*=\s*true/.test(mainSrc) &&
    /login\(username, password, source, DESKTOP_REMEMBER_ME\)/.test(mainSrc);

  app
    .whenReady()
    .then(async () => {
      const win = new BrowserWindow({
        show: false,
        webPreferences: {
          preload,
          contextIsolation: true,
          nodeIntegration: false,
          sandbox: true,
        },
      });
      win.webContents.on('did-fail-load', (_event, code, desc) => {
        problems.push(`页面加载失败：${code} ${desc}`);
      });
      win.webContents.on('preload-error', (_event, file, err) => {
        problems.push(`preload 加载失败：${path.basename(file)} — ${err && err.message}`);
      });
      win.webContents.on('console-message', (_event, level, message) => {
        const isError =
          typeof level === 'number' ? level >= 2 : /error/i.test(String(level));
        if (isError) problems.push(`渲染进程 console：${message}`);
      });
      win.webContents.on('render-process-gone', (_event, details) => {
        problems.push(`渲染进程退出：${details.reason}`);
      });

      try {
        await win.loadFile(page);
      } catch (err) {
        problems.push(`loadFile 抛错：${err && err.message}`);
      }

      let info;
      try {
        info = await win.webContents.executeJavaScript(`(() => {
          const settingsButton = document.getElementById('open-settings');
          const authText = document.getElementById('auth-screen').textContent;
          return {
            title: document.title,
            brand: document.querySelector('.brand') && document.querySelector('.brand').textContent,
            css: getComputedStyle(document.body).backgroundColor,
            apiType: typeof window.vcs,
            apiKeys: window.vcs ? Object.keys(window.vcs).length : 0,
            defaultTarget: window.vcsConfig && window.vcsConfig.defaultTarget,
            domIds: document.querySelectorAll('[id]').length,
            loginVisible: !document.getElementById('auth-screen').classList.contains('hidden'),
            appHidden: document.getElementById('app-shell').classList.contains('hidden'),
            hasRememberCheckbox: Boolean(document.getElementById('remember')),
            loginInputs: Array.from(document.querySelectorAll('#login-form input')).map((i) => i.id),
            hasTargetInput: Boolean(document.getElementById('target')),
            settingsHidden: document.getElementById('server-settings').classList.contains('hidden'),
            hasSettingsButton: Boolean(settingsButton),
            settingsIsIcon:
              Boolean(settingsButton) &&
              settingsButton.textContent.trim() === '' &&
              Boolean(settingsButton.querySelector('svg')) &&
              settingsButton.title === '服务器设置' &&
              settingsButton.getAttribute('aria-label') === '服务器设置',
            authShowsTarget:
              authText.includes('${PREFS.target}') ||
              /\\d{1,3}(\\.\\d{1,3}){3}:\\d+/.test(authText) ||
              authText.includes('服务器：'),
            hasServerLabel: Boolean(document.getElementById('server-label')),
            // 切换工作副本统一走上下文条下拉，不再有重复的「更换目录」按钮。
            hasPickDir: Boolean(document.getElementById('pick-dir')),
            localTabActive: document.getElementById('tab-local').classList.contains('active'),
            ldapLabel: document.getElementById('tab-ldap').textContent.trim(),
            hasSourceSelect: Boolean(document.getElementById('auth-source')),
          };
        })()`);
      } catch (err) {
        problems.push(`页面求值失败：${err && err.message}`);
        finish({ pass: false });
        return;
      }

      // 真点一遍：tab 切换要改登录身份与注册入口，齿轮面板要能覆盖并恢复默认地址。
      // IPC 已被 stub，所以这里的 click 不会连服务端，只验证界面逻辑与桥接链路。
      let interaction;
      try {
        interaction = await win.webContents.executeJavaScript(`(async () => {
          const wait = () => new Promise((resolve) => setTimeout(resolve, 150));
          const tabLdap = document.getElementById('tab-ldap');
          tabLdap.click();
          const ldap = {
            active: tabLdap.classList.contains('active'),
            registerHidden: document.getElementById('show-register').classList.contains('hidden'),
            subtitle: document.getElementById('auth-sub').textContent,
          };
          document.getElementById('tab-local').click();
          const local = {
            active: document.getElementById('tab-local').classList.contains('active'),
            registerVisible: !document.getElementById('show-register').classList.contains('hidden'),
          };
          const settings = document.getElementById('server-settings');
          const input = document.getElementById('server-target');
          const gear = document.getElementById('open-settings');
          const authText = () => document.getElementById('auth-screen').textContent;
          gear.click();
          const opened = !settings.classList.contains('hidden');
          const prefilled = input.value;
          input.value = '10.0.0.2:50051';
          document.getElementById('save-target').click();
          await wait();
          const savedPanelClosed = settings.classList.contains('hidden');
          const savedMessage = document.getElementById('auth-message').textContent;
          // 保存之后地址也不该出现在登录页正文里：界面只给一句确认。
          const addressHidden = !authText().includes('10.0.0.2:50051');
          gear.click();
          const savedAgain = input.value;
          document.getElementById('reset-target').click();
          await wait();
          const resetMessage = document.getElementById('auth-message').textContent;
          gear.click();
          const reset = input.value;
          return {
            ldap,
            local,
            opened,
            prefilled,
            savedPanelClosed,
            savedMessage,
            addressHidden,
            savedAgain,
            reset,
            resetMessage,
          };
        })()`);
      } catch (err) {
        problems.push(`交互求值失败：${err && err.message}`);
        finish({ pass: false });
        return;
      }

      // 身份区收尾：登录 / 免登录恢复都走 applySession，左下角必须是姓名。
      // 同时钉住主界面布局：没有顶部条 / 品牌字样，也没有原来的左侧说明文字。
      let identity = {};
      try {
        identity = await win.webContents.executeJavaScript(`(async () => {
          try {
            await applySession({
              user: { userId: 'u_smoke', username: 'smoke', displayName: '张爱丽', role: 3 },
              expiresAt: 0,
            }, { target: 'smoke.example:50051' });
          } catch (_) {
            // 仓库列表的 IPC 被打桩成 null，收尾会抛错；#who 在这之前已经写好。
          }
          const who = document.getElementById('who');
          const out = document.getElementById('disconnect');
          const box = document.querySelector('.nav-user');
          const nav = document.getElementById('nav');
          return {
            whoName: who ? who.textContent.trim() : '',
            inLeftFoot: Boolean(box && who && out && box.contains(who) && box.contains(out)),
            hasTopbar: Boolean(document.querySelector('#app-shell .topbar')),
            hasAppBrand: Boolean(document.querySelector('#app-shell .brand')),
            oldHintGone:
              !document.querySelector('.nav-foot') &&
              !nav.textContent.includes('选中仓库后') &&
              !nav.textContent.includes('服务端 Web 管理端'),
          };
        })()`);
      } catch (err) {
        problems.push(`身份区求值失败：${err && err.message}`);
      }

      // 工作副本版式：差异默认收起、按需展开；变更与差异各占整行，长路径可换行。
      let layout = {};
      try {
        layout = await win.webContents.executeJavaScript(`(() => {
          const shell = document.getElementById('view-repo');
          const workbench = document.getElementById('workbench');
          // IPC 被打桩时没有仓库，这两个容器默认隐藏；临时显示才量得到真实宽度。
          shell.classList.remove('hidden');
          workbench.classList.remove('hidden');
          const card = document.getElementById('diff-card');
          const toggle = document.getElementById('toggle-diff');
          const changeCard = workbench.querySelector('.card');
          const snapshot = () => ({
            hidden: card.classList.contains('hidden'),
            label: toggle.textContent.trim(),
            expanded: toggle.getAttribute('aria-expanded'),
          });
          const before = snapshot();
          toggle.click();
          const opened = snapshot();
          const stacked = getComputedStyle(workbench).flexDirection === 'column';
          const changeWidth = changeCard.getBoundingClientRect().width;
          const fullRow =
            changeWidth > 200 &&
            Math.abs(changeWidth - card.getBoundingClientRect().width) < 1;
          state.changes = [{ path: '一个/非常非常长的/目录层级/目录层级/文件名.txt', kind: 'MODIFY' }];
          state.conflicts = [];
          renderChanges();
          const name = document.querySelector('#changes li .name');
          const longPathWraps =
            Boolean(name) &&
            getComputedStyle(name).whiteSpace === 'normal' &&
            getComputedStyle(name).overflowWrap === 'anywhere';
          document.getElementById('close-diff').click();
          document.querySelector('#changes li').click();
          const clickOpened = !card.classList.contains('hidden');
          document.getElementById('close-diff').click();
          const after = snapshot();
          workbench.classList.add('hidden');
          shell.classList.add('hidden');
          return { before, opened, after, stacked, fullRow, longPathWraps, clickOpened };
        })()`);
      } catch (err) {
        problems.push(`工作副本版式求值失败：${err && err.message}`);
      }

      // 差异卡片头：标题与「收起」不被长路径挤成竖排，路径自己占一行并换行铺开。
      let diffHead = {};
      try {
        diffHead = await win.webContents.executeJavaScript(`(() => {
          const shell = document.getElementById('view-repo');
          const workbench = document.getElementById('workbench');
          shell.classList.remove('hidden');
          workbench.classList.remove('hidden');
          const card = document.getElementById('diff-card');
          card.classList.remove('hidden');
          const longPath = Array.from({ length: 24 }, (_, i) => '目录层级' + i).join('/') + '/文件名.txt';
          const path = document.getElementById('diff-path');
          path.textContent = longPath;
          path.title = longPath;
          const h2 = card.querySelector('.card-head h2');
          const close = document.getElementById('close-diff');
          const cs = getComputedStyle(path);
          const h2Box = h2.getBoundingClientRect();
          const closeBox = close.getBoundingClientRect();
          // 单行的按钮约 30px 高；被挤成两行会到 45px 以上。
          const out = {
            h2SingleLine: h2Box.height < 28 && h2.scrollWidth <= h2.clientWidth + 1,
            closeSingleLine: closeBox.height < 42 && close.scrollWidth <= close.clientWidth + 1,
            closeHeight: closeBox.height,
            h2Height: h2Box.height,
            pathWraps: cs.whiteSpace === 'normal' && cs.overflowWrap === 'anywhere',
            pathFull: path.scrollWidth <= path.clientWidth + 1,
            pathMultiline: path.getBoundingClientRect().height > 34,
            pathOutsideHead: !card.querySelector('.card-head #diff-path'),
          };
          path.textContent = '';
          card.classList.add('hidden');
          workbench.classList.add('hidden');
          shell.classList.add('hidden');
          return out;
        })()`);
      } catch (err) {
        problems.push(`差异卡片头求值失败：${err && err.message}`);
      }

      // 左侧列表「常用优先」：权重高的排前面，权重相同看最近一次使用；
      // 从没用过的仓库保持服务端顺序排在后面，彼此不会因为一次重排而换位。
      let navOrder = {};
      try {
        navOrder = await win.webContents.executeJavaScript(`(() => {
          const saved = { repos: state.repos, usage: state.repoUsage };
          state.repos = [
            { repoId: 'r1', name: '一', headRev: 1 },
            { repoId: 'r2', name: '二', headRev: 2 },
            { repoId: 'r3', name: '三', headRev: 3 },
            { repoId: 'r4', name: '四', headRev: 4 },
          ];
          state.repoUsage = {
            r4: { weight: 1.5, last: 100 },
            r2: { weight: 1.5, last: 300 },
            r3: { weight: 6, last: 50 },
          };
          const ordered = orderedRepos().map((repo) => repo.repoId);
          renderRepoNav();
          const listed = Array.from(
            document.querySelectorAll('#repo-nav .repo-item .repo-name'),
          ).map((node) => node.textContent);
          state.repos = saved.repos || [];
          state.repoUsage = saved.usage || {};
          renderRepoNav();
          return { ordered, listed };
        })()`);
      } catch (err) {
        problems.push(`仓库排序求值失败：${err && err.message}`);
      }

      // 添加成员：搜索行只有输入框（不含权限分类），点结果选中后才露出「权限 + 添加」。
      let picker = {};
      try {
        picker = await win.webContents.executeJavaScript(`(() => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          state.members = [];
          state.picked = null;
          state.candidates = [
            { userId: 'u1', username: 'lisi', displayName: '李四' },
            { userId: 'u2', username: 'wangwu', displayName: '王五' },
          ];
          state.candidateIndex = 0;
          const input = document.getElementById('member-query');
          const list = document.getElementById('member-candidates');
          input.value = '李';
          renderCandidates();
          const dropdown =
            !list.classList.contains('hidden') &&
            getComputedStyle(list).position === 'absolute' &&
            list.querySelectorAll('li').length === 2;
          const searchRowHasRole = Boolean(input.parentElement.querySelector('select'));
          const roleInsidePicker = Boolean(
            document.getElementById('member-picked').querySelector('#member-role'),
          );
          list.querySelectorAll('li')[1].click();
          const out = {
            dropdown,
            searchRowHasRole,
            roleInsidePicker,
            picked: state.picked && state.picked.username,
            pickedVisible: !document.getElementById('member-picked').classList.contains('hidden'),
            listClosed: list.classList.contains('hidden'),
            queryShown: input.value,
          };
          state.picked = null;
          state.candidates = [];
          input.value = '';
          renderCandidates();
          shell.classList.add('hidden');
          return out;
        })()`);
      } catch (err) {
        problems.push(`成员搜索求值失败：${err && err.message}`);
      }

      // 动盘防重：更新 / 提交 / 检出 / 还原共用一把锁。
      // 拉一个大文件要几十秒，这期间「更新」按钮必须是灰的、写上「更新中…」，
      // 再点一次（即使绕开 disabled 直接调函数）也不能发出第二个请求。
      let jobGuard = {};
      try {
        jobGuard = await win.webContents.executeJavaScript(`(async () => {
          const commitBtn = document.getElementById('commit');
          const updateBtn = document.getElementById('update');
          const message = document.getElementById('message');
          const banner = document.getElementById('banner');
          state.wcDir = '/tmp/不存在的目录';
          state.changes = [{ path: 'a.txt', kind: 'MODIFY' }];
          state.conflicts = [];
          message.value = '';
          renderWcBar();
          const began = beginJob('update');
          const busy = {
            updateDisabled: updateBtn.disabled,
            updateLabel: updateBtn.textContent.trim(),
            commitDisabled: commitBtn.disabled,
            statusText: document.getElementById('wc-status').textContent.trim(),
          };
          // 锁只允许一个：拿着锁再要一次必须失败。
          const second = beginJob('commit');
          endJob();
          const after = {
            updateDisabled: updateBtn.disabled,
            updateLabel: updateBtn.textContent.trim(),
            commitDisabled: commitBtn.disabled,
            commitLabel: commitBtn.textContent.trim(),
            inputDisabled: message.disabled,
          };
          // 连点：锁被占着时 commit / update 都得原地返回——零请求、零提示。
          const beforeBanner = banner.textContent;
          const calls = [];
          const realCommit = window.vcs.commit;
          const realUpdate = window.vcs.update;
          window.vcs.commit = (...args) => {
            calls.push(args);
            return new Promise(() => {});
          };
          window.vcs.update = (...args) => {
            calls.push(args);
            return new Promise(() => {});
          };
          state.job = 'update';
          await update();
          await commit();
          state.job = '';
          window.vcs.commit = realCommit;
          window.vcs.update = realUpdate;
          const blocked = calls.length === 0 && banner.textContent === beforeBanner;
          state.wcDir = '';
          state.changes = [];
          renderWcBar();
          return { began, busy, second, after, blocked };
        })()`);
      } catch (err) {
        problems.push(`动盘防重求值失败：${err && err.message}`);
      }

      // 一个仓库检出多份：已检出后仍要有「再检出一份」的入口，能切换、能移出列表。
      // 原来的 bug 是检出后卡片被永久藏起来，输入框被预填成当前目录，再也点不到「检出」。
      let multiWc = {};
      try {
        multiWc = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          const saved = {
            repos: state.repos, selected: state.selectedRepoId, dirs: state.wcDirs,
            wcDir: state.wcDir, checkoutOpen: state.checkoutOpen, tab: state.tab,
          };
          state.repos = [{ repoId: 'r1', name: '仓库一', headRev: 3 }];
          state.selectedRepoId = 'r1';
          state.wcDirs = { r1: ['/tmp/wc-a', '/tmp/wc-b'], r2: ['/tmp/wc-c'] };
          state.wcDir = '/tmp/wc-a';
          state.checkoutOpen = false;
          renderRepoNav();
          renderWcBar();
          const select = document.getElementById('wc-dir-select');
          const card = document.getElementById('checkout-card');
          const options = () => Array.from(select.options).map((o) => o.value);
          const before = {
            cardHidden: card.classList.contains('hidden'),
            workbenchVisible: !document.getElementById('workbench').classList.contains('hidden'),
            options: options(),
            selectVisible: !select.classList.contains('hidden'),
            addEnabled: !document.getElementById('open-checkout').disabled,
            navDot: document.querySelector('.repo-dot').classList.contains('on'),
            listed: document.querySelectorAll('#wc-dir-items li').length,
          };
          // 稀疏检出卡片平时不占版面：点「检出」摊开卡片时才跟着出现。
          const sparseHiddenBefore = document.getElementById('sparse-card').classList.contains('hidden');
          document.getElementById('open-checkout').click();
          const opened = !card.classList.contains('hidden') &&
            document.getElementById('dir').value === '' &&
            document.getElementById('checkout-title').textContent === '再检出一份' &&
            sparseHiddenBefore === true &&
            !document.getElementById('sparse-card').classList.contains('hidden');
          // 再登记一份；这个目录原本挂在 r2 名下，必须从 r2 摘掉（一个目录只属于一个仓库）。
          await bindWorkingCopy('r1', '/tmp/wc-c');
          const bound = {
            r1: (state.wcDirs.r1 || []).slice(),
            r2: (state.wcDirs.r2 || []).slice(),
            active: state.wcDir,
            cardHidden: card.classList.contains('hidden'),
            options: options(),
          };
          await switchWorkingCopy('/tmp/wc-b');
          const switched = {
            active: state.wcDir,
            first: (state.wcDirs.r1 || [])[0],
            selectValue: select.value,
          };
          await removeWorkingCopy('/tmp/wc-b');
          const removed = {
            active: state.wcDir,
            r1: (state.wcDirs.r1 || []).slice(),
            cardHidden: card.classList.contains('hidden'),
          };
          for (const dir of (state.wcDirs.r1 || []).slice()) await removeWorkingCopy(dir);
          const emptied = {
            active: state.wcDir,
            cardHidden: card.classList.contains('hidden'),
            workbenchHidden: document.getElementById('workbench').classList.contains('hidden'),
          };
          state.repos = saved.repos;
          state.selectedRepoId = saved.selected;
          state.wcDirs = saved.dirs;
          state.wcDir = saved.wcDir;
          state.checkoutOpen = saved.checkoutOpen;
          state.tab = saved.tab;
          shell.classList.add('hidden');
          return { before, opened, bound, switched, removed, emptied };
        })()`);
      } catch (err) {
        problems.push(`多份工作副本求值失败：${err && err.message}`);
      }

      // 「选择…」是唯一的目录选择入口：选到已有工作副本时只读探测后直接接进来，
      // 绝不调用 checkout 重铺；手敲同一个目录点「检出」也必须被挡住。
      // 记录基线：后面的稀疏检出回归会真的检出一次，不该算进这组断言。
      const adoptCheckoutBaseline = checkoutCalls.length;
      let adopt = {};
      try {
        adopt = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          const saved = {
            repos: state.repos, selected: state.selectedRepoId, dirs: state.wcDirs,
            wcDir: state.wcDir, checkoutOpen: state.checkoutOpen, tab: state.tab,
          };
          const wait = () => new Promise((resolve) => setTimeout(resolve, 250));
          state.repos = [
            { repoId: 'r1', name: '仓库一', headRev: 3 },
            { repoId: 'r2', name: '仓库二', headRev: 1 },
          ];
          state.selectedRepoId = 'r1';
          state.wcDirs = { r1: ['/tmp/wc-a'] };
          state.wcDir = '/tmp/wc-a';
          state.checkoutOpen = true;
          document.getElementById('dir').value = '/tmp/old-input';
          renderRepoNav();
          renderWcBar();
          document.getElementById('pick-checkout-dir').click();
          await wait();
          const bound = {
            active: state.wcDir,
            dirs: (state.wcDirs.r1 || []).slice(),
            checkoutOpen: state.checkoutOpen,
            input: document.getElementById('dir').value,
            cardHidden: document.getElementById('checkout-card').classList.contains('hidden'),
          };
          // 再点一次：已经接进来的这份只提示「已经在…」，不重复登记。
          document.getElementById('pick-checkout-dir').click();
          await wait();
          const again = { dirs: (state.wcDirs.r1 || []).slice(), active: state.wcDir };
          // 手敲同一个目录点「检出」：也要接进来，不能整盘重铺。
          state.checkoutOpen = true;
          renderWcBar();
          document.getElementById('dir').value = '/tmp/wc-adopt';
          document.getElementById('checkout').click();
          await wait();
          const typed = { dirs: (state.wcDirs.r1 || []).slice(), active: state.wcDir };
          // 目录属于另一个仓库：以 wc.db 里的 repoId 为准切上下文并绑到那个仓库。
          await adoptWorkingCopy('/tmp/wc-other', { repoId: 'r2', rev: 5 });
          const cross = {
            selected: state.selectedRepoId,
            active: state.wcDir,
            r2: (state.wcDirs.r2 || []).slice(),
          };
          state.repos = saved.repos;
          state.selectedRepoId = saved.selected;
          state.wcDirs = saved.dirs;
          state.wcDir = saved.wcDir;
          state.checkoutOpen = saved.checkoutOpen;
          state.tab = saved.tab;
          shell.classList.add('hidden');
          return { bound, again, typed, cross };
        })()`);
      } catch (err) {
        problems.push(`接进已有工作副本求值失败：${err && err.message}`);
      }

      // 稀疏检出：懒加载目录树 → 勾选 → 规范化规则 → 检出时把规则带给主进程。
      // 先固化 adopt 阶段的 checkout 次数，免得下面这次真实检出被算成「重铺」。
      const adoptCheckoutCount = checkoutCalls.length;
      let sparse = {};
      try {
        sparse = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          const saved = {
            repos: state.repos, selected: state.selectedRepoId, dirs: state.wcDirs,
            wcDir: state.wcDir, checkoutOpen: state.checkoutOpen, tab: state.tab,
            sparseOpen: state.sparse.open, sparsePaths: state.sparse.paths,
            sparseChecked: new Set(state.sparse.checked),
            sparseExpanded: new Set(state.sparse.expanded),
            sparseRules: state.sparse.rules, sparseRepoId: state.sparse.repoId,
          };
          const wait = () => new Promise((resolve) => setTimeout(resolve, 250));
          state.repos = [{ repoId: 'r1', name: '仓库一', headRev: 3 }];
          state.selectedRepoId = 'r1';
          state.wcDirs = {};
          state.wcDir = '';
          state.checkoutOpen = true;
          state.sparse.repoId = null;
          state.sparse.paths = [];
          state.sparse.checked = new Set();
          state.sparse.expanded = new Set(['src']);
          state.sparse.rules = [];
          state.sparse.open = true;
          renderRepoNav();
          renderWcBar();
          await loadSparseTree(true);
          const roots = Array.from(
            document.querySelectorAll('#sparse-tree > .sparse-node > .sparse-row label .sparse-name'),
          ).map((n) => n.textContent);
          const labelFor = (path) => Array.from(
            document.querySelectorAll('#sparse-tree .sparse-row label'),
          ).find((l) => l.querySelector('.sparse-name').title === path);
          labelFor('src').querySelector('input').click();
          const afterSrc = {
            rules: currentSparseRules(),
            inherited: document.querySelectorAll('#sparse-tree input:checked:disabled').length,
            summary: document.getElementById('sparse-summary').textContent,
          };
          labelFor('README.md').querySelector('input').click();
          const finalRules = currentSparseRules();
          // 真的检出一次：主进程 stub 会记下第 4 个参数（界面勾选出来的稀疏规则）。
          document.getElementById('dir').value = '/tmp/sparse-new';
          document.getElementById('checkout').click();
          await wait();
          const applyVisible = !document.getElementById('sparse-apply').classList.contains('hidden');
          // 检出完成后卡片收起，稀疏面板跟着一起退场——它只服务于「检出」这一步。
          const cardHiddenAfter = document.getElementById('sparse-card').classList.contains('hidden');
          // 应用规则：回报里的「清理了几个空目录 / 哪些目录因为还有用户文件被保留」
          // 必须落到提示语上，否则用户只会看到空文件夹赖着不走却不知道原因。
          state.wcDir = '/tmp/sparse-new';
          state.sparse.rules = ['src'];
          state.sparse.checked = new Set(['src']);
          document.getElementById('sparse-apply').click();
          await wait();
          const applyBanner = document.getElementById('banner').textContent;
          document.getElementById('sparse-all').click();
          const cleared = currentSparseRules();
          const normalized = normalizeSparsePaths(['src/api', 'src', 'docs/', 'docs', '/README.md']);
          state.repos = saved.repos;
          state.selectedRepoId = saved.selected;
          state.wcDirs = saved.dirs;
          state.wcDir = saved.wcDir;
          state.checkoutOpen = saved.checkoutOpen;
          state.tab = saved.tab;
          state.sparse.open = saved.sparseOpen;
          state.sparse.paths = saved.sparsePaths;
          state.sparse.checked = saved.sparseChecked;
          state.sparse.expanded = saved.sparseExpanded;
          state.sparse.rules = saved.sparseRules;
          state.sparse.repoId = saved.sparseRepoId;
          shell.classList.add('hidden');
          return {
            roots, afterSrc, finalRules, cleared, normalized, applyVisible,
            applyBanner, cardHiddenAfter,
          };
        })()`);
      } catch (err) {
        problems.push(`稀疏检出求值失败：${err && err.message}`);
      }

      // 清理空间：用户自己勾目录 / 文件 → 彻底删除。自动清理已经下线，
      // 这里验证设置页里的入口真的能读树、能预估、能带规范化后的路径去删。
      let cleanup = {};
      try {
        cleanup = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          const saved = {
            repos: state.repos, selected: state.selectedRepoId, tab: state.tab, user: state.user,
          };
          state.repos = [{ repoId: 'r1', name: '仓库一', headRev: 3, ownerUserId: 'u1' }];
          state.selectedRepoId = 'r1';

          setTab('settings');
          document.getElementById('cleanup-open').click();
          await new Promise((r) => setTimeout(r, 40));
          const roots = [...document.querySelectorAll('#cleanup-tree > .sparse-node > .sparse-row .sparse-name')]
            .map((node) => node.textContent);
          // 历史里删掉、HEAD 看不到的路径默认就在列表里（没有开关），并用删除线标出来，
          // 用户才知道自己清的是什么。
          const historyMarked = [...document.querySelectorAll('#cleanup-tree .sparse-name.history')]
            .map((node) => node.textContent);
          // 勾整个 docs/ 和单个文件 README.md：前者必须把子项的路径收掉。
          const boxes = [...document.querySelectorAll('#cleanup-tree > .sparse-node > .sparse-row input[type="checkbox"]')];
          boxes.forEach((box) => {
            const label = box.parentElement.textContent.trim();
            if (label.startsWith('docs') || label.includes('README.md')) {
              box.checked = true;
              box.dispatchEvent(new Event('change'));
            }
          });
          const summary = document.getElementById('cleanup-summary').textContent.trim();
          const realConfirm = window.confirm;
          window.confirm = () => true;
          document.getElementById('cleanup-purge').click();
          await new Promise((r) => setTimeout(r, 80));
          window.confirm = realConfirm;
          const resultText = document.getElementById('cleanup-result').textContent;
          const summaryAfter = document.getElementById('cleanup-summary').textContent.trim();
          // 彻底删除后这些路径必须从列表里消失，不能「删了还在」。
          const historyAfter = [...document.querySelectorAll('#cleanup-tree .sparse-name.history')]
            .map((node) => node.textContent);

          state.repos = saved.repos;
          state.selectedRepoId = saved.selected;
          state.user = saved.user;
          setTab(saved.tab || 'wc');
          shell.classList.add('hidden');
          return { roots, summary, resultText, summaryAfter, historyMarked, historyAfter };
        })()`);
      } catch (err) {
        problems.push(`清理空间求值失败：${err && err.message}`);
      }
      cleanup.purges = cleanupCalls.purges.slice();

      // 检出目录被用户删掉：刷新只摘登记（清单里不留虚空路径），扫描只回报 missing，
      // 两条路径都不许重新检出——那会把删掉的目录连同 .vcs/wc.db 原样建回来。
      const staleCheckoutBaseline = checkoutCalls.length;
      let stale = {};
      try {
        stale = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          const saved = {
            repos: state.repos, selected: state.selectedRepoId, dirs: state.wcDirs,
            wcDir: state.wcDir, checkoutOpen: state.checkoutOpen, tab: state.tab,
          };
          const wait = () => new Promise((resolve) => setTimeout(resolve, 250));
          state.repos = [{ repoId: 'r1', name: '仓库一', headRev: 3 }];
          state.selectedRepoId = 'r1';
          // 1) 刷新仓库页：主进程核对后说 /tmp/wc-gone 已经不在了，/tmp/wc-live 还在。
          state.wcDirs = { r1: ['/tmp/wc-gone', '/tmp/wc-live'] };
          state.wcDir = '/tmp/wc-gone';
          state.checkoutOpen = false;
          renderRepoNav();
          renderWcBar();
          await syncWorkingCopies();
          await wait();
          const refreshed = {
            dirs: (state.wcDirs.r1 || []).slice(),
            active: state.wcDir,
            navDot: document.querySelector('.repo-dot').classList.contains('on'),
          };
          // 2) 一份不剩：点「扫描」也要能自己收尾，回到检出引导而不是报错或重建目录。
          state.wcDirs = { r1: ['/tmp/wc-gone'] };
          state.wcDir = '/tmp/wc-gone';
          state.checkoutOpen = false;
          renderRepoNav();
          renderWcBar();
          await refreshStatus();
          await wait();
          const scanned = {
            dirs: (state.wcDirs.r1 || []).slice(),
            active: state.wcDir,
            checkoutOpen: state.checkoutOpen,
            cardHidden: document.getElementById('checkout-card').classList.contains('hidden'),
            workbenchHidden: document.getElementById('workbench').classList.contains('hidden'),
            navDot: document.querySelector('.repo-dot').classList.contains('on'),
          };
          state.repos = saved.repos;
          state.selectedRepoId = saved.selected;
          state.wcDirs = saved.dirs;
          state.wcDir = saved.wcDir;
          state.checkoutOpen = saved.checkoutOpen;
          state.tab = saved.tab;
          shell.classList.add('hidden');
          return { refreshed, scanned };
        })()`);
      } catch (err) {
        problems.push(`删除检出目录求值失败：${err && err.message}`);
      }

      // 自动刷新回归：「重新扫描」按钮已经不在了，改完文件不点任何按钮，界面自己就得跟上；
      // 结果没变时连列表节点都不该重建（否则自动刷新会把手动滚动 / 选中冲掉）。
      const auto = {};
      try {
        auto.setup = await win.webContents.executeJavaScript(`(() => {
          const shell = document.getElementById('view-repo');
          shell.classList.remove('hidden');
          window.__smokeAutoSaved = {
            repos: state.repos, selected: state.selectedRepoId, dirs: state.wcDirs,
            wcDir: state.wcDir, checkoutOpen: state.checkoutOpen, tab: state.tab,
          };
          state.repos = [{ repoId: 'r1', name: '仓库一', headRev: 2 }];
          state.selectedRepoId = 'r1';
          state.wcDirs = { r1: ['/tmp/wc-live'] };
          state.wcDir = '/tmp/wc-live';
          state.checkoutOpen = false;
          state.changes = [];
          state.conflicts = [];
          state.statusSig = '';
          state.diffOpen = false;
          state.detailPath = '';
          renderRepoNav();
          renderWcBar();
          return { buttonGone: document.getElementById('refresh-status') === null };
        })()`);
        // 第一轮：干净的工作副本。
        auto.clean = await win.webContents.executeJavaScript(`(async () => {
          await refreshStatus({ auto: true });
          return {
            empty: document.querySelectorAll('#changes li.empty').length,
            status: document.getElementById('wc-status').textContent,
          };
        })()`);
        // 模拟用户在外面改了文件：status 多出一条 MODIFY，再触发一次自动刷新。
        liveStatus.entries = [{ path: 'src/app.js', kind: 'MODIFY' }];
        auto.changed = await win.webContents.executeJavaScript(`(async () => {
          // 前面几步可能还挂着一条提示浮层：自动刷新前后它不该有任何变化。
          const bannerOf = () => {
            const node = document.getElementById('banner');
            return node.className + '|' + node.textContent;
          };
          const bannerBefore = bannerOf();
          await refreshStatus({ auto: true });
          const first = document.querySelector('#changes li');
          // 同样的结果再扫一次：指纹没变，节点必须原地不动。
          await refreshStatus({ auto: true });
          const result = {
            items: document.querySelectorAll('#changes li').length,
            title: first && first.title,
            text: first && first.textContent,
            kept: first === document.querySelector('#changes li'),
            status: document.getElementById('wc-status').textContent,
            bannerSame: bannerOf() === bannerBefore,
          };
          const saved = window.__smokeAutoSaved;
          state.repos = saved.repos;
          state.selectedRepoId = saved.selected;
          state.wcDirs = saved.dirs;
          state.wcDir = saved.wcDir;
          state.checkoutOpen = saved.checkoutOpen;
          state.tab = saved.tab;
          state.changes = [];
          state.conflicts = [];
          state.statusSig = '';
          delete window.__smokeAutoSaved;
          document.getElementById('view-repo').classList.add('hidden');
          return result;
        })()`);
        liveStatus.entries = [];
      } catch (err) {
        problems.push(`自动刷新求值失败：${err && err.message}`);
      }

      // 帮助与更新：帮助页要有完整目录与分节；更新弹窗能开、能关，
      // 「稍后提醒」只压住当前版本（同一个版本不再自动弹）。
      let help = {};
      try {
        help = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('app-shell');
          shell.classList.remove('hidden');
          await refreshAppInfo();
          openHelp();
          const toc = document.querySelectorAll('.help-toc a').length;
          const sections = document.querySelectorAll('.help-body section').length;
          const versionRow = Boolean(document.getElementById('help-version-now'));
          state.update.current = '0.1.0';
          state.update.latest = {
            releaseId: 'cl_smoke', platform: 'darwin', version: '0.2.0',
            fileName: 'svn-next-0.2.0.dmg', sizeBytes: 2048, contentHash: 'x',
            notes: '冒烟说明', releasedAt: 0,
          };
          showUpdateModal();
          const modalVisible = !document.getElementById('update-modal').classList.contains('hidden');
          const notes = document.getElementById('update-modal-notes').textContent;
          const later = document.getElementById('update-modal-later');
          later.click();
          const closed = document.getElementById('update-modal').classList.contains('hidden');
          const dismissed = state.update.dismissed;
          closeHelp();
          state.update.latest = null;
          state.update.dismissed = '';
          shell.classList.add('hidden');
          return { toc, sections, versionRow, modalVisible, notes, closed, dismissed };
        })()`);
      } catch (err) {
        problems.push(`帮助与更新求值失败：${err && err.message}`);
      }

      // 意见反馈：左下角入口 / 菜单都走同一个弹窗；内容过短要拦下，正常提交要清空并关闭。
      let feedback = {};
      try {
        feedback = await win.webContents.executeJavaScript(`(async () => {
          const shell = document.getElementById('app-shell');
          shell.classList.remove('hidden');
          const wait = () => new Promise((resolve) => setTimeout(resolve, 250));
          await openFeedback();
          const modalOpen = !document.getElementById('feedback-modal').classList.contains('hidden');
          const meta = document.getElementById('feedback-meta').textContent;
          document.getElementById('feedback-content').value = '更新大文件时进度卡住';
          document.getElementById('feedback-contact').value = 'a@example.com';
          document.getElementById('feedback-form').dispatchEvent(
            new Event('submit', { cancelable: true, bubbles: true }),
          );
          await wait();
          const closed = document.getElementById('feedback-modal').classList.contains('hidden');
          const bannerText = document.getElementById('banner').textContent;
          const cleared = document.getElementById('feedback-content').value === '';
          await openFeedback();
          document.getElementById('feedback-content').value = '啊';
          document.getElementById('feedback-form').dispatchEvent(
            new Event('submit', { cancelable: true, bubbles: true }),
          );
          await wait();
          const stillOpen = !document.getElementById('feedback-modal').classList.contains('hidden');
          closeFeedback();
          shell.classList.add('hidden');
          return { modalOpen, meta, closed, bannerText, cleared, stillOpen };
        })()`);
      } catch (err) {
        problems.push(`意见反馈求值失败：${err && err.message}`);
      }

      const checks = {
        页面标题: info.title === 'svn-next',
        // 桌面端剥离管理 UI 后 id 数下降，阈值按「仓库使用」客户端的实际结构设定。
        页面结构: info.brand === 'svn-next' && info.domIds > 25,
        样式已加载: /^rgb\(/.test(info.css),
        preload_桥接: info.apiType === 'object' && info.apiKeys > 20,
        // PREFS 里保存的覆盖值已生效：不显示在界面上，但打开齿轮面板能读到它。
        渲染脚本已启动: interaction.prefilled === PREFS.target,
        // 启动契约静态检查之外，这里再确认打包注入的默认地址真的到了渲染层。
        默认地址已注入: /^[A-Za-z0-9._:-]+:\d{1,5}$/.test(info.defaultTarget || ''),
        登录页默认可见: info.loginVisible === true && info.appHidden === true,
        // 免登录改为默认行为：登录页不再有勾选框，表单只留用户名与密码。
        登录页无免登录勾选框: info.hasRememberCheckbox === false,
        上下文条没有重复的更换目录按钮: info.hasPickDir === false,
        // 常用的仓库浮到最上面：权重 > 最近使用 > 服务端原始顺序。
        仓库列表按常用排序:
          navOrder.ordered?.join(',') === 'r3,r2,r4,r1' &&
          navOrder.listed?.join(',') === '三,二,四,一',
        登录表单只有用户名与密码:
          Array.isArray(info.loginInputs) &&
          info.loginInputs.join(',') === 'username,password',
        桌面端固定_30_天长期会话: fixedLongSession,
        左下角显示姓名: identity.whoName === '张爱丽' && identity.inLeftFoot === true,
        顶部条与左下角说明已移除:
          identity.hasTopbar === false &&
          identity.hasAppBrand === false &&
          identity.oldHintGone === true,
        // 地址一律不在界面上出现：登录页正文没有，主界面也没有。
        界面不显示服务器地址:
          info.authShowsTarget === false &&
          info.hasServerLabel === false &&
          info.hasTargetInput === false &&
          interaction.addressHidden === true,
        设置入口是齿轮图标:
          info.hasSettingsButton === true && info.settingsIsIcon === true && info.settingsHidden === true,
        账号类型_tab:
          info.localTabActive === true && info.ldapLabel === 'LDAP 账号' && info.hasSourceSelect === false,
        tab_切换生效:
          interaction.ldap.active === true &&
          interaction.ldap.registerHidden === true &&
          interaction.ldap.subtitle.includes('LDAP 账号') &&
          interaction.local.active === true &&
          interaction.local.registerVisible === true,
        设置覆盖与恢复默认:
          interaction.opened === true &&
          interaction.savedPanelClosed === true &&
          interaction.savedMessage.includes('已保存') &&
          interaction.savedAgain === '10.0.0.2:50051' &&
          interaction.reset === info.defaultTarget &&
          interaction.resetMessage.includes('默认地址') &&
          setTargetCalls.includes('10.0.0.2:50051') &&
          setTargetCalls.includes(''),
        差异默认收起:
          layout.before?.hidden === true &&
          layout.before.label === '查看差异' &&
          layout.before.expanded === 'false',
        差异按需展开与收起:
          layout.opened?.hidden === false &&
          layout.opened.label === '收起差异' &&
          layout.opened.expanded === 'true' &&
          layout.clickOpened === true &&
          layout.after?.hidden === true &&
          layout.after.label === '查看差异',
        变更与差异各占整行: layout.stacked === true && layout.fullRow === true,
        长文件路径换行显示: layout.longPathWraps === true,
        差异标题与收起按钮不竖排:
          diffHead.h2SingleLine === true && diffHead.closeSingleLine === true,
        差异路径独占一行并换行:
          diffHead.pathOutsideHead === true &&
          diffHead.pathWraps === true &&
          diffHead.pathFull === true &&
          diffHead.pathMultiline === true,
        成员搜索是下拉选人:
          picker.dropdown === true &&
          picker.picked === 'wangwu' &&
          picker.pickedVisible === true &&
          picker.listClosed === true &&
          picker.queryShown === '王五',
        搜索行不含权限分类:
          picker.searchRowHasRole === false && picker.roleInsidePicker === true,
        // 帮助页是客户端内的说明书：目录与分节一一对应，版本卡片在位。
        有帮助页与完整目录: help.toc === 14 && help.sections === 14 && help.versionRow === true,
        // 意见反馈：弹窗可开、能提交（关闭 + 清空 + 提示），过短内容被拦下。
        意见反馈可提交且校验内容:
          feedback.modalOpen === true &&
          feedback.closed === true &&
          feedback.cleared === true &&
          feedback.stillOpen === true &&
          String(feedback.bannerText || '').includes('反馈已提交') &&
          String(feedback.meta || '').includes('账号'),
        // 自动推送的提醒必须能开、能关，「稍后提醒」只压住当前版本。
        更新弹窗可开可关且记住稍后提醒:
          help.modalVisible === true && help.notes === '冒烟说明' &&
          help.closed === true && help.dismissed === '0.2.0',
        更新中按钮有忙碌态且其它动盘入口一起禁用:
          jobGuard.began === true &&
          jobGuard.busy?.updateDisabled === true &&
          jobGuard.busy?.updateLabel === '更新中…' &&
          jobGuard.busy?.commitDisabled === true &&
          jobGuard.busy?.statusText === '更新中…' &&
          jobGuard.second === false,
        更新进行中不会重复进入: jobGuard.blocked === true,
        // 一次操作结束必须把按钮还回去：不能点过一次更新就永久灰着。
        操作结束后按钮恢复可用:
          jobGuard.after?.updateDisabled === false &&
          jobGuard.after?.updateLabel === '更新' &&
          jobGuard.after?.commitDisabled === false &&
          jobGuard.after?.commitLabel === '提交' &&
          jobGuard.after?.inputDisabled === false,
        // 检出过一份之后，还得能再检出一份：卡片入口、切换下拉、目录清单都得在。
        已检出后仍可再检出一份:
          multiWc.before?.cardHidden === true &&
          multiWc.before?.workbenchVisible === true &&
          multiWc.before?.addEnabled === true &&
          multiWc.before?.navDot === true &&
          multiWc.before?.listed === 2 &&
          multiWc.opened === true,
        多份工作副本可切换且记住顺序:
          multiWc.before?.options?.join(',') === '/tmp/wc-a,/tmp/wc-b' &&
          multiWc.before?.selectVisible === true &&
          multiWc.bound?.r1?.join(',') === '/tmp/wc-c,/tmp/wc-a,/tmp/wc-b' &&
          multiWc.bound?.r2?.length === 0 &&
          multiWc.bound?.active === '/tmp/wc-c' &&
          multiWc.bound?.cardHidden === true &&
          multiWc.bound?.options?.length === 3 &&
          multiWc.switched?.active === '/tmp/wc-b' &&
          multiWc.switched?.first === '/tmp/wc-b' &&
          multiWc.switched?.selectValue === '/tmp/wc-b',
        移出列表不删文件且能回到检出引导:
          multiWc.removed?.r1?.join(',') === '/tmp/wc-c,/tmp/wc-a' &&
          multiWc.removed?.active === '/tmp/wc-c' &&
          multiWc.removed?.cardHidden === true &&
          multiWc.emptied?.active === '' &&
          multiWc.emptied?.cardHidden === false &&
          multiWc.emptied?.workbenchHidden === true,
        选择已有工作副本直接接进来且不重铺:
          adopt.bound?.active === '/tmp/wc-adopt' &&
          adopt.bound?.dirs?.join(',') === '/tmp/wc-adopt,/tmp/wc-a' &&
          adopt.bound?.checkoutOpen === false &&
          adopt.bound?.input === '' &&
          adopt.bound?.cardHidden === true &&
          adopt.again?.dirs?.length === 2 &&
          adopt.typed?.dirs?.length === 2 &&
          adopt.typed?.active === '/tmp/wc-adopt' &&
          adoptCheckoutCount === adoptCheckoutBaseline,
        别家仓库的工作副本以wc_db为准切上下文:
          adopt.cross?.selected === 'r2' &&
          adopt.cross?.active === '/tmp/wc-other' &&
          adopt.cross?.r2?.join(',') === '/tmp/wc-other',
        稀疏目录树可勾选且规则被规范化:
          sparse.roots?.join(',') === 'docs/,src/,README.md' &&
          sparse.afterSrc?.rules?.join(',') === 'src' &&
          sparse.afterSrc?.inherited >= 2 &&
          sparse.afterSrc?.summary?.includes('已选 1 个目录') === true &&
          sparse.finalRules?.join(',') === 'README.md,src' &&
          sparse.normalized?.join(',') === 'README.md,docs,src' &&
          sparse.cleared?.length === 0 &&
          sparse.applyVisible === true,
        稀疏面板只在检出时出现:
          sparse.cardHiddenAfter === true && multiWc.opened === true,
        应用规则后提示空目录已清理并说明保留原因:
          String(sparse.applyBanner || '').includes('清理 2 个空目录') &&
          String(sparse.applyBanner || '').includes('docs') &&
          String(sparse.applyBanner || '').includes('未纳入版本控制'),
        清理空间可勾选目录与文件并彻底删除:
          cleanup.roots?.join(',') === 'docs/,old/,src/,README.md' &&
          cleanup.summary === '已选 2 项' &&
          cleanup.purges?.length === 1 &&
          cleanup.purges[0][1].join(',') === 'README.md,docs' &&
          String(cleanup.purges[0][2] || '').includes('彻底删除') &&
          String(cleanup.resultText || '').includes('已彻底删除 2 项') &&
          String(cleanup.resultText || '').includes('当前已用') &&
          cleanup.summaryAfter === '' &&
          cleanup.historyMarked?.join(',') === 'big.bin',
        彻底删除后历史路径从待清理列表消失:
          cleanup.historyAfter?.length === 0,
        检出时把勾选的稀疏规则传给主进程:
          checkoutCalls.some(
            (args) =>
              args[1] === '/tmp/sparse-new' &&
              Array.isArray(args[3]) &&
              args[3].join(',') === 'README.md,src',
          ),
        // 删掉检出目录之后：刷新只摘掉失效的登记并退到还在的那份；
        // 扫描遇到不存在的目录也只摘登记、回到检出引导。
        删除检出目录后刷新会摘掉失效登记:
          stale.refreshed?.dirs?.join(',') === LIVE_DIR &&
          stale.refreshed?.active === LIVE_DIR,
        扫描已删除的目录不会重新检出:
          stale.scanned?.dirs?.length === 0 &&
          stale.scanned?.active === '' &&
          stale.scanned?.checkoutOpen === true &&
          stale.scanned?.cardHidden === false &&
          stale.scanned?.workbenchHidden === true &&
          stale.scanned?.navDot === false &&
          checkoutCalls.length === staleCheckoutBaseline,
        // 自动刷新接过「重新扫描」的班：按钮没了，改完文件界面自己跟上，
        // 结果没变时不重建列表（否则会冲掉滚动与选中）。
        扫描按钮已由自动刷新取代:
          auto.setup?.buttonGone === true &&
          auto.clean?.empty === 1 &&
          String(auto.clean?.status || '').includes('0 个待提交变更') &&
          auto.changed?.items === 1 &&
          auto.changed?.title === 'src/app.js' &&
          String(auto.changed?.text || '').includes('src/app.js') &&
          String(auto.changed?.status || '').includes('1 个待提交变更'),
        自动刷新结果没变时不重建列表: auto.changed?.kept === true,
        自动刷新不弹提示: auto.changed?.bannerSame === true,
      };
      for (const [name, ok] of Object.entries(checks)) {
        if (!ok) problems.push(`断言失败：${name}`);
      }
      finish({
        pass: Object.values(checks).every(Boolean),
        ...info,
        interaction,
        identity,
        layout,
        diffHead,
        picker,
        jobGuard,
        multiWc,
        adopt,
        sparse,
        cleanup,
        stale,
        auto,
        checkoutCalls: checkoutCalls.length,
      });
    })
    .catch((err) => finish({ pass: false, fatal: `whenReady 失败：${err && err.message}` }));
}
