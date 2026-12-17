// 电脑与设备：刷新、匹配、侧栏
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

// ---------------- 电脑与设备 ----------------
let INFO = null;
const hosts = new Map();
// 启动时先放一个“本机”占位（loaded 为 false）：第一次刷新完成前侧栏就能显示“正在读取…”，而不是一片空白
hosts.set('local', { id: 'local', name: t('本机'), devices: [], loaded: false });
const viewers = new Map();
const STATE_TEXT = { unauthorized: t('未授权'), offline: t('离线'), recovery: 'Recovery', sideload: 'Sideload', bootloader: 'Bootloader' };
const STATE_HINT = { unauthorized: t('请在手机上点击“允许 USB 调试”'), offline: t('设备离线，请重新插拔数据线') };
let sideQuery = '';
let sideView = pref.get('side_view', 'devices') === 'hosts' ? 'hosts' : 'devices';
const SIDE_W = 252;
/** 设备总数达到这个数量才显示侧栏搜索框 */
const SIDE_SEARCH_MIN = 8;

function setSideView(v) {
  const next = v === 'hosts' ? 'hosts' : 'devices';
  if (next === sideView) return;
  sideView = next;
  pref.set('side_view', sideView);
  renderSide();
}

function devAlias(serial) {
  return (pref.get('alias_' + serial, '') || '').trim();
}
function setDevAlias(serial, val) {
  const v = (val || '').trim();
  if (v) pref.set('alias_' + serial, v);
  else localStorage.removeItem('db_alias_' + serial);
}
/** 备注名：设备同时有 USB 和无线连接时列表只显示一条，备注可能记在另一种连接的 serial 上 */
function devAliasOf(d) {
  return devAlias(d.serial) || (d.also || []).map(devAlias).find(Boolean) || '';
}
function devDisplayName(d) {
  return devAliasOf(d) || d.model || d.serial;
}
async function editDevAlias(hst, dev) {
  const next = await promptDialog(t('设置备注名'), (dev.model ? dev.model + ' · ' : '') + dev.serial, {
    placeholder: dev.model || dev.serial, value: devAliasOf(dev), okText: t('保存'),
  });
  if (next === null) return;
  for (const s of [dev.serial, ...(dev.also || [])]) setDevAlias(s, next);
  for (const v of viewers.values()) {
    if (v.dev.serial === dev.serial && v.nameEl) v.nameEl.textContent = devDisplayName(v.dev);
  }
  renderSide();
}

/** 收起 / 展开侧栏 */
function toggleSidebar(force) {
  if (isMobile()) return;
  const collapsed = force === undefined ? !document.body.classList.contains('side-collapsed') : !!force;
  document.body.classList.toggle('side-collapsed', collapsed);
  pref.set('side_collapsed', collapsed ? '1' : '0');
  const tip = collapsed ? t('展开侧栏 (Ctrl+B)') : t('收起侧栏 (Ctrl+B)');
  for (const el of document.querySelectorAll('.side-tog')) { el.title = tip; el.setAttribute('aria-label', tip); }
  setTimeout(fitAllViewers, 180);
}

function initSidebarLayout() {
  const savedW = parseInt(pref.get('side_w', String(SIDE_W)), 10);
  if (savedW >= 190 && savedW <= 440) document.documentElement.style.setProperty('--side-w', savedW + 'px');
  if (pref.get('side_collapsed', '0') === '1' && !isMobile()) document.body.classList.add('side-collapsed');

  // 品牌行的 logo 悬停时变成收起按钮；收起后左侧边缘留一个展开把手
  const logo = $('#logo');
  logo.append(h('span', { class: 'tog', html: svg('sidebar') }));
  logo.onclick = () => toggleSidebar();
  $('#sidePeek').innerHTML = svg('chevRight');
  $('#sidePeek').onclick = () => toggleSidebar(false);
  toggleSidebar(document.body.classList.contains('side-collapsed'));

  document.addEventListener('keydown', e => {
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'b') {
      if (document.querySelector('dialog[open]') || isMobile()) return;
      e.preventDefault();
      toggleSidebar();
    }
  });

  // 侧栏边缘拖拽调宽，双击恢复默认宽度
  const resizer = $('#sideResizer');
  resizer.title = t('拖拽调整侧栏宽度（双击重置）');
  const setW = (w) => { document.documentElement.style.setProperty('--side-w', w + 'px'); fitAllViewers(); };
  resizer.addEventListener('dblclick', () => { setW(SIDE_W); pref.set('side_w', String(SIDE_W)); });
  resizer.addEventListener('pointerdown', e => {
    if (e.button !== 0 || isMobile()) return;
    e.preventDefault();
    resizer.setPointerCapture(e.pointerId);
    document.body.classList.add('resizing-side');
    let w = SIDE_W;
    const onMove = ev => { w = Math.max(190, Math.min(440, Math.round(ev.clientX))); setW(w); };
    const onUp = () => {
      document.body.classList.remove('resizing-side');
      pref.set('side_w', String(w));
      resizer.removeEventListener('pointermove', onMove);
      resizer.removeEventListener('pointerup', onUp);
      resizer.removeEventListener('pointercancel', onUp);
    };
    resizer.addEventListener('pointermove', onMove);
    resizer.addEventListener('pointerup', onUp);
    resizer.addEventListener('pointercancel', onUp);
  });

  // 搜索框：设备多时才出现
  const box = $('#sideSearch');
  const inp = h('input', {
    class: 'input', type: 'search', placeholder: t('搜索'), spellcheck: 'false', title: t('型号、备注或序列号'),
    oninput: () => { sideQuery = inp.value.trim().toLowerCase(); renderSide(); },
    onkeydown: e => { if (e.key === 'Escape' && inp.value) { inp.value = ''; sideQuery = ''; renderSide(); } },
  });
  box.className = 'side-search';
  box.hidden = true;
  box.replaceChildren(h('span', { html: svg('search') }), inp);
}

async function loadPeers() {
  const peers = await api('/api/peers');
  const ids = new Set(['local', ...peers.map(p => p.id)]);
  for (const id of [...hosts.keys()]) if (!ids.has(id)) hosts.delete(id);
  const local = hosts.get('local') || { id: 'local', devices: [], loaded: false };
  local.name = (INFO && INFO.name) || t('本机');
  hosts.set('local', local);
  for (const p of peers) hosts.set(p.id, Object.assign(hosts.get(p.id) || { devices: [] }, p, { remote: true }));
}
async function refreshHost(hst) {
  // 跨网络连接没有建立：不请求对方，直接显示状态
  if (hst.link && hst.link.state !== 'running') {
    hst.error = hst.link.error || t('跨网络连接已断开'); hst.errCode = 'link_down'; hst.devices = []; hst.loaded = true;
    return;
  }
  // 按设备保存的投屏参数：存在这台电脑上；旧版本没有这个接口（或没有权限）时为 null，界面退回为只存在浏览器里
  const devq = api('/api/device-settings?peer=' + encodeURIComponent(hst.id)).then(r => { hst.devq = r; }, () => { hst.devq = null; });
  // 共享会话概况（谁在看、谁在操作）：旧版本或没有这个接口时忽略，不影响设备列表
  const mirrors = api('/api/mirrors?peer=' + encodeURIComponent(hst.id)).then(r => {
    const m = new Map();
    for (const it of (r && r.list) || []) if (it && it.serial) m.set(it.serial, { viewers: it.viewers || [], controller: it.controller || null });
    hst.mirrors = m;
  }, () => {});
  // 谁连着这台电脑：旧版本没有这个接口时为 null（不显示）
  const presence = api('/api/presence?peer=' + encodeURIComponent(hst.id)).then(r => { hst.presence = (r && r.list) || []; }, () => { hst.presence = null; });
  try { hst.devices = await api('/api/devices?peer=' + encodeURIComponent(hst.id)); hst.error = null; hst.errCode = null; }
  catch (e) { hst.error = e.message; hst.errCode = (e.body && (e.body.peer_code || e.body.code)) || null; hst.devices = []; }
  hst.loaded = true;
  await devq;
  try { await migrateLocalQuality(hst); } catch {}
  for (const v of viewers.values()) if (v.host === hst && v.syncQualityBtn) v.syncQualityBtn();
  // 远程电脑的版本信息：每 60 秒取一次，用于显示“可更新”
  if (hst.remote && !hst.error && (!hst.infoAt || Date.now() - hst.infoAt > 60000)) {
    try { hst.info = await api('/api/node?peer=' + encodeURIComponent(hst.id)); hst.infoAt = Date.now(); } catch {}
  }
  await mirrors;
  await presence;
  if (!hst.remote) notifyPresence(hst);
}

// ---------------- 谁连着这台电脑 ----------------
/** 除了自己以外，正连着这台电脑的人 */
function presenceOthers(hst) {
  return (hst.presence || []).filter(p => !p.you);
}
/** 设备序列号 → 备注或型号（显示用） */
function devLabel(hst, serial) {
  const d = (hst.devices || []).find(x => x.serial === serial);
  return devAlias(serial) || (d && d.model) || serial;
}
/** 悬停提示里的一行：名字 · 在看的设备 */
function presenceLine(hst, p) {
  const devs = (p.views || []).map(v => devLabel(hst, v.serial));
  return devs.length ? p.name + ' · ' + devs.join('、') : p.name;
}
/** 本机：有人新连上时提示一次（首次读取时不提示） */
function notifyPresence(hst) {
  if (!hst.presence) return;
  const keys = new Set(presenceOthers(hst).map(p => p.key));
  if (hst.seenKeys) for (const p of presenceOthers(hst)) if (!hst.seenKeys.has(p.key)) toast(t('{0} 已连接', p.name), { ms: 3000 });
  hst.seenKeys = keys;
}
/** 标题行：还有几个人连着这台电脑，悬停看名字 */
function presenceBadge(hst) {
  const others = presenceOthers(hst);
  if (!others.length) return null;
  return h('span', { class: 'ppl', title: others.map(p => presenceLine(hst, p)).join('\n') },
    h('span', { class: 'ico', html: svg('users') }), String(others.length));
}

/** 比较版本号 a 与 b：-1 / 0 / 1 */
function cmpVer(a, b) {
  const x = String(a || '0').split('.').map(n => parseInt(n, 10) || 0), y = String(b || '0').split('.').map(n => parseInt(n, 10) || 0);
  for (let i = 0; i < Math.max(x.length, y.length); i++) { const d = (x[i] || 0) - (y[i] || 0); if (d) return d < 0 ? -1 : 1; }
  return 0;
}
/** 远程电脑是否比本机旧（正式版按版本号比较；开发版版本号相同时再比较构建） */
function needsUpdate(r) {
  if (!r.info || !INFO || r.error) return false;
  const c = cmpVer(r.info.version, INFO.version);
  if (c) return c < 0;
  return !INFO.official && !!r.info.build && r.info.build !== INFO.build;
}

/** 一键更新：用安装时保存的 SSH 登录方式，把本机版本装到远程电脑 */
async function updatePeer(r) {
  if (r.updating) return;
  if (r.info && r.info.os === 'windows') {
    toast(t('「{0}」是 Windows 电脑，请在对方电脑上下载新版本安装包并运行', r.name), { ms: 6000 });
    return;
  }
  if (!r.ssh || r.ssh.auth === 'password') return peerDialog(r, { install: true });
  r.updating = true; renderSide();
  const tt = toast(t('正在更新「{0}」…', r.name), { sticky: true });
  try {
    const job = (await api('/api/peers/' + encodeURIComponent(r.id) + '/update', { method: 'POST', body: '{}' })).job;
    while (true) {
      await new Promise(res => setTimeout(res, 1000));
      let st; try { st = await api('/api/install/' + job); } catch { continue; }
      if (st.state === 'running') { tt.set(t('正在更新「{0}」：', r.name) + (st.steps[st.steps.length - 1] || '…')); continue; }
      if (st.state === 'done') tt.set(t('「{0}」已更新到 {1}', r.name, INFO.version), 'ok');
      else throw new Error(st.error);
      break;
    }
  } catch (e) {
    tt.set(t('更新失败：') + e.message, 'bad');
  }
  tt.close(6000);
  r.updating = false; r.infoAt = 0;
  refreshAll();
}
let FOUND = [];
let refreshBusy = null;
async function refreshAll() {
  if (refreshBusy) return refreshBusy;
  refreshBusy = (async () => {
    try {
      try { await loadPeers(); } catch {}
      // 电脑列表一出来就先画一次；之后每台电脑各自读完就画一次，
      // 慢的远程电脑（或第一次启动 adb / hdc）不再拖住本机设备的显示
      renderSide();
      await Promise.all([
        ...[...hosts.values()].map(hst => refreshHost(hst).then(() => { renderSide(); }, () => { renderSide(); })),
        api('/api/discovered').then(r => { FOUND = r.list || []; }, () => {}).then(() => { renderSideFoot(); }),
      ]);
      renderSide();
      pollPairRequests();
    } finally {
      refreshBusy = null;
    }
  })();
  return refreshBusy;
}

/** 在电脑的设备列表中找到同一台设备（无线重连后 serial 可能变化，按 uid 匹配） */
function matchDevice(hst, dev) {
  const list = hst.devices || [];
  return list.find(d => d.serial === dev.serial && d.state === 'device')
    || (dev.uid && list.find(d => d.uid === dev.uid && d.state === 'device'))
    || list.find(d => d.serial === dev.serial);
}
function findViewer(hst, dev) {
  for (const v of viewers.values()) if (v.host.id === hst.id && (v.dev.serial === dev.serial || (dev.uid && v.dev.uid === dev.uid))) return v;
  return null;
}

/** 授权相关的错误码；旧版本没有错误码时才看文字 */
const AUTH_ERROR_CODES = new Set(['peer_unauthorized', 'need_pair', 'token_invalid', 'local_only']);

/** 重新建立到远程电脑的跨网络连接（进程意外退出后） */
async function retryLink(hst) {
  const tt = toast(t('正在连接…'), { sticky: true });
  try {
    await api('/api/peers/' + encodeURIComponent(hst.id) + '/link/retry', { method: 'POST', body: '{}' });
    tt.close();
  } catch (e) { tt.set(e.message, 'bad'); tt.close(6000); }
  await refreshHost(hst); renderSide();
}

/** 远程电脑的错误是否表示“未授权本机 / 令牌错误 / 只允许本机” */
const needsAuth = (msg, code) => code ? AUTH_ERROR_CODES.has(code) : /授权|令牌|token|authoriz/i.test(msg || '');

/** 设备行悬停提示：备注 + 型号 +（远程电脑）+ 连接方式 + 序列号 */
function devTip(d, hst) {
  const alias = devAlias(d.serial);
  const head = alias ? `${alias} (${d.model || d.serial})` : (d.model || d.serial);
  const meta = [hst && hst.remote ? hst.name : null, d.wireless ? t('无线') : 'USB', [d.serial, ...(d.also || [])].join(' · ')].filter(Boolean).join(' · ');
  const lines = [head, meta];
  if (d.state !== 'device') lines.push(STATE_HINT[d.state] || (t('设备状态：') + d.state));
  return lines.join('\n');
}

function shortSerial(s) {
  if (!s) return '';
  if (s.includes(':')) return s.split(':')[0].split('.').slice(-2).join('.');
  return s.length > 6 ? '…' + s.slice(-5) : s;
}

function devMatches(hst, d) {
  if (!sideQuery) return true;
  return [devAliasOf(d), d.model, d.serial, hst && hst.remote ? hst.name : null].filter(Boolean).join(' ').toLowerCase().includes(sideQuery);
}

function devRow(hst, d, modelCnt, showHostTag) {
  const ready = d.state === 'device';
  const open = [...viewers.values()].some(v => v.host.id === hst.id && v.dev.serial === d.serial);
  const alias = devAliasOf(d);
  const tagText = !alias && d.model && modelCnt.get(d.model) > 1 ? shortSerial(d.serial) : null;
  return ctxMenu(h('div', {
    class: 'dev' + (open ? ' open' : '') + (ready ? '' : ' na'), title: devTip(d, hst), 'data-serial': d.serial,
    onclick: () => ready ? openViewer(hst, d) : toast(STATE_HINT[d.state] || (t('设备状态：') + d.state)),
  }, h('span', { class: 'dot ' + (ready ? 'ok' : 'warn') }),
    h('div', { class: 't' }, h('b', {}, alias || d.model || d.serial)),
    d.wireless ? h('span', { class: 'wl', html: svg('wifi') }) : null,
    d.kind === 'ios' ? h('span', { class: 'meta-tag' }, 'iOS ' + d.product) : null,
    d.kind === 'harmony' ? h('span', { class: 'meta-tag' }, t('鸿蒙')) : null,
    tagText ? h('span', { class: 'meta-tag' }, tagText) : null,
    showHostTag && hst.remote ? h('span', { class: 'meta-tag host-tag', title: hst.name }, hst.name) : null,
    ...pluginBadges(hst, d),
    ready ? null : h('span', { class: 'st' }, STATE_TEXT[d.state] || d.state),
    ready ? ib('more', t('更多'), e => { e.stopPropagation(); deviceMenu(e.currentTarget, hst, d); }) : null), () => deviceItems(hst, d));
}

/** 读取中：一行转圈 + 文字，替代第一次刷新完成前的空白 */
function loadingRow() {
  return h('div', { class: 'empty loading' }, h('span', { class: 'spin sm' }), t('正在读取…'));
}

function devRows(hst, emptyEl) {
  if (!hst.loaded) return [loadingRow()];
  // 详细错误放在标题行的提示里，这里只给出处理入口
  if (hst.error && hst.remote && needsAuth(hst.error, hst.errCode)) {
    // 令牌被对方撤销：重新请求授权；对方只允许本机访问：没有可用的入口
    if (hst.errCode === 'token_invalid') return [h('div', { class: 'empty' },
      h('button', { class: 'linkbtn', type: 'button', onclick: () => requestPeerAuth({ id: hst.id, addr: hst.addr, name: hst.name }) }, t('授权已失效 · 重新请求授权')))];
    if (hst.errCode === 'local_only') return [h('div', { class: 'empty' }, t('对方只允许本机访问'))];
    return [h('div', { class: 'empty' },
      h('button', { class: 'linkbtn', type: 'button', onclick: () => requestPeerAuth({ id: hst.id, addr: hst.addr, name: hst.name }) }, t('请求授权')),
      ' · ', h('button', { class: 'linkbtn', type: 'button', onclick: () => peerDialog(hst) }, t('填写令牌')))];
  }
  if (hst.error) return [h('div', { class: 'empty' },
    h('button', { class: 'linkbtn', type: 'button', onclick: async () => { if (hst.errCode === 'link_down') await retryLink(hst); else { await refreshHost(hst); renderSide(); } if (hst.error) toast(hst.error, { kind: 'bad', ms: 5000 }); } }, t('重试')),
    hst.remote ? [' · ', h('button', { class: 'linkbtn', type: 'button', onclick: () => peerDialog(hst) }, t('编辑'))] : null)];
  if (!hst.devices.length) return [emptyEl];
  // 同型号多台时追加短序列号区分
  const modelCnt = new Map();
  for (const d of hst.devices) if (d.model) modelCnt.set(d.model, (modelCnt.get(d.model) || 0) + 1);
  // 可用的设备排在前面，未授权 / 离线的放后面
  const list = [...hst.devices]
    .filter(d => devMatches(hst, d))
    .sort((a, b) => (a.state !== 'device') - (b.state !== 'device'));
  return list.map(d => devRow(hst, d, modelCnt, false));
}

/** 纯设备平铺模式：把本机和所有远程电脑的设备平铺在一起，远程设备带电脑名小标签 */
function flatDevRows(local, remotes) {
  const ordered = [local, ...remotes].filter(Boolean);
  const all = [];
  for (const hst of ordered) {
    if (hst.error) continue;
    for (const d of (hst.devices || [])) all.push({ hst, d });
  }
  const errRemotes = remotes.filter(r => r.error);
  const errHint = errRemotes.length
    ? h('div', { class: 'empty' }, t('{0} 台远程电脑无法连接 · ', errRemotes.length),
      h('button', { class: 'linkbtn', type: 'button', onclick: () => setSideView('hosts') }, t('查看')))
    : null;
  if (!all.length) {
    if (ordered.some(x => !x.loaded)) return [loadingRow()];
    const empty = h('div', { class: 'empty' }, t('未检测到设备 · '), h('a', { href: '#', onclick: e => { e.preventDefault(); helpDialog(); } }, t('如何连接')));
    return errHint ? [empty, errHint] : [empty];
  }
  const modelCnt = new Map();
  for (const { d } of all) if (d.model) modelCnt.set(d.model, (modelCnt.get(d.model) || 0) + 1);
  const list = all
    .filter(({ hst, d }) => devMatches(hst, d))
    .sort((a, b) => (a.d.state !== 'device') - (b.d.state !== 'device'));
  if (!list.length) return [h('div', { class: 'empty' }, t('没有匹配的设备'))];
  const rows = list.map(({ hst, d }) => devRow(hst, d, modelCnt, true));
  if (errHint) rows.push(errHint);
  return rows;
}

async function iosEnableWifi(hst, dev) {
  const tt = toast(t('正在开启 Wi-Fi 连接…'), { sticky: true });
  try {
    const q = new URLSearchParams({ peer: hst.id, serial: dev.serial, action: 'enable_wifi' });
    const r = await api('/api/ios/setup?' + q, { method: 'POST', headers: { 'content-type': 'application/octet-stream' } });
    tt.set((r && r.msg) || t('已开启 Wi-Fi 连接，拔掉 USB 后可在同一局域网下自动连接'), 'ok');
    tt.close(5000);
    await refreshHost(hst);
    renderSide();
  } catch (e) {
    tt.set(e.status === 404 || e.status === 405 ? t('请更新连接手机的电脑上的 DroidBridge。') : (e.message || t('开启 Wi-Fi 连接失败')), 'bad');
    tt.close(5000);
  }
}

/** iPhone 初始化向导：按当前阶段聚焦唯一主操作，已完成与未轮到的步骤自动折叠 */
function iosSetup(hst, dev) {
  const tr = (zh, en) => LANG === 'en' ? en : zh;
  const btn = (text, fn, cls = 'btn') => h('button', { class: cls, type: 'button', onclick: fn }, text);

  // 顶部状态/告警提示条
  const banner = h('div', { class: 'ios-banner', role: 'status', hidden: true });
  const setBanner = (kind, text) => {
    banner.className = 'ios-banner' + (kind ? ' ' + kind : '');
    if (!text) { banner.hidden = true; banner.replaceChildren(); return; }
    banner.hidden = false;
    const icon = kind === 'busy'
      ? h('span', { class: 'spin sm' })
      : h('span', { html: svg(kind === 'ok' ? 'check' : 'alert') }).firstChild;
    banner.replaceChildren(icon, h('span', {}, text));
  };

  // 构建单个向导步骤卡片
  const mkStep = (num, title) => {
    const badge = h('span', { class: 'ios-badge' }, String(num));
    const tag = h('span', { class: 'ios-tag' });
    const body = h('div', { class: 'ios-sb', hidden: true });
    const el = h('div', { class: 'ios-step wait' },
      h('div', { class: 'ios-sh' }, badge, h('span', { class: 'ios-stitle' }, title), tag),
      body);
    const setState = (state, tagText) => {
      el.className = 'ios-step ' + state;
      badge.replaceChildren(state === 'done' ? h('span', { html: svg('check') }).firstChild : String(num));
      tag.textContent = tagText || '';
      body.hidden = state !== 'active';
    };
    return { el, body, setState };
  };

  const s1 = mkStep(1, tr('开启开发者模式', 'Enable Developer Mode'));
  const s2 = mkStep(2, tr('准备投屏与触控环境', 'Prepare mirroring & touch'));
  const s3 = mkStep(3, tr('开始投屏', 'Ready to mirror'));

  // Step 1 控件
  let revealedOnce = false;
  const s1Desc = h('div', { class: 'ios-desc' });
  const reveal = btn(tr('在手机设置中显示入口', 'Show option in Settings'), () => call('reveal'), 'btn primary');
  const s1Recheck = btn(tr('我已开启，重新检测', 'I enabled it, check again'), () => call('status'), 'btn primary');
  s1Recheck.hidden = true;
  s1.body.append(s1Desc, h('div', { class: 'ios-acts' }, reveal, s1Recheck));

  // Step 2 控件
  const file = h('input', { type: 'file', accept: '.zip', hidden: true, onchange: () => {
    const zip = file.files[0]; file.value = '';
    if (!zip) return;
    if (zip.size === 0 || zip.size > 24 * 1024 * 1024) {
      setBanner('bad', tr('请选择 24 MiB 以内的非空 ZIP 文件。', 'Select a non-empty ZIP file up to 24 MiB.'));
      return;
    }
    prepare(zip);
  } });
  const prepare = async body => {
    if (current.ddi_mounted && !await confirmDialog(tr('更换开发者镜像', 'Replace developer image'),
      tr('若版本不匹配或无法识别，将卸载现有 DDI。请先关闭其他调试工具。', 'An unknown or different DDI will be removed. Close other debugging tools first.'),
      tr('继续', 'Continue'))) return;
    await call('mount_ddi', body);
  };
  const mount = btn(tr('准备并挂载 DDI', 'Prepare and mount DDI'), () => prepare(), 'btn primary');
  const local = btn(tr('离线导入本地 ZIP…', 'Import local ZIP…'), () => file.click(), 'linkbtn');
  s2.body.append(
    h('div', { class: 'ios-desc' }, tr('首次使用会自动下载并挂载开发者镜像（每台电脑仅需一次，后续自动复用）。', 'Downloads and mounts the developer image once per computer, then reuses it automatically.')),
    h('div', { class: 'ios-acts' }, mount, local),
  );

  // Step 3 控件（就绪态）
  const capsEl = h('div', { class: 'ios-caps' });
  const wifiState = h('span');
  const wifiBtn = btn(t('开启 Wi-Fi 连接'), () => call('enable_wifi'));
  const wifiRow = h('div', { class: 'ios-wifi', hidden: true },
    h('span', {}, tr('局域网无线连接：', 'Wi-Fi connection: '), wifiState),
    wifiBtn);
  const remount = btn(tr('重新挂载 DDI', 'Re-mount DDI'), () => prepare());
  const localAdv = btn(tr('导入本地 ZIP…', 'Import local ZIP…'), () => file.click(), 'linkbtn');
  const adv = h('details', { class: 'adv ios-adv', hidden: true },
    h('summary', {}, tr('高级选项（重新挂载 / 离线镜像）', 'Advanced (re-mount / local ZIP)')),
    h('div', { class: 'ios-acts' }, remount, localAdv));
  s3.body.append(capsEl, wifiRow);

  // 底部操作栏：左侧刷新检测，右侧关闭 + 开始投屏（仅就绪时高亮蓝色）
  const refresh = h('button', { class: 'btn ios-refresh', type: 'button', onclick: () => call('status') },
    h('span', { html: svg('refresh') }).firstChild, h('span', {}, tr('检测服务', 'Check services')));
  const open = btn(tr('开始投屏', 'Mirror'), () => {
    dlg.close();
    const v = findViewer(hst, dev);
    if (v) v.reconnect(); else openViewer(hst, dev);
  });
  const dlg = dialog({
    cls: 'ios-wiz',
    title: tr('iPhone 初始化', 'iPhone setup'),
    desc: [hst.name, dev.model, 'iOS ' + dev.product].filter(Boolean).join(' · '),
    body: [
      banner,
      h('div', { class: 'ios-steps' }, s1.el, s2.el, s3.el),
      file,
      adv,
    ],
    actions: [refresh, btn(t('关闭'), () => dlg.close()), open],
  });

  let current = {};
  let busy = false;
  const allBtns = [refresh, reveal, s1Recheck, mount, local, remount, localAdv, wifiBtn, open];

  function render() {
    const devMode = current.developer_mode;
    const caps = current.services || {};
    const hasVideo = !!(caps.cmio || caps.display || caps.capture);
    const hasHid = !!caps.hid;
    const step1Done = devMode === true;
    const step2Done = step1Done && (!!(current.ddi_mounted && hasVideo && hasHid) || (hasVideo && hasHid));
    const canMirror = devMode !== false && hasVideo;

    // Step 1：开发者模式
    if (step1Done) {
      s1.setState('done', tr('已开启', 'Enabled'));
    } else if (current.services || devMode === false) {
      s1.setState('active', devMode === false ? tr('未开启', 'Disabled') : tr('待确认', 'Check needed'));
      if (revealedOnce) {
        s1Desc.textContent = tr('入口已推送到手机。请在手机「设置 → 隐私与安全性」最底部开启「开发者模式」，重启并确认后，点击下方检测。',
          'Option sent to your iPhone. Open Settings → Privacy & Security → Developer Mode, restart and confirm, then check again.');
        reveal.className = 'btn';
        reveal.textContent = tr('重新显示入口', 'Show option again');
        s1Recheck.hidden = false;
      } else {
        s1Desc.textContent = tr('先解锁手机并点「信任此电脑」，再点击下方按钮在手机设置里显示「开发者模式」入口。',
          'Unlock your iPhone and trust this computer, then tap below to reveal Developer Mode in Settings.');
        reveal.className = 'btn primary';
        reveal.textContent = tr('在手机设置中显示入口', 'Show option in Settings');
        s1Recheck.hidden = true;
      }
    } else {
      s1.setState('wait', tr('检测中…', 'Checking…'));
    }

    // Step 2：开发者镜像 DDI
    const ddiMeta = [current.ddi_version, current.ddi_kind].filter(Boolean).join(' · ');
    if (step2Done) {
      s2.setState('done', ddiMeta ? tr('已就绪 · ', 'Ready · ') + ddiMeta : tr('已就绪', 'Ready'));
    } else if (!step1Done) {
      s2.setState('wait', tr('等待上一步', 'Waiting'));
    } else {
      s2.setState('active', current.ddi_mounted ? tr('等待服务就绪', 'Waiting for services') : tr('未挂载', 'Not mounted'));
    }

    // Step 3：就绪与投屏能力
    if (step2Done || canMirror) {
      s3.setState('active', tr('可以投屏', 'Ready'));
      const major = parseInt(String(dev.product || '').split('.')[0], 10) || 0;
      const videoInfo = (major >= 27 && caps.display) ? { text: 'HEVC ' + tr('高清视频流', 'video'), cls: 'ok' }
        : caps.cmio ? { text: tr('USB 高清视频流 (H.264)', 'USB HD video (H.264)'), cls: 'ok' }
        : caps.display ? { text: 'HEVC ' + tr('高清视频流', 'video'), cls: 'ok' }
        : caps.capture ? { text: tr('截图模式 (低帧率)', 'Screenshots (low FPS)'), cls: 'warn' }
        : { text: tr('无画面服务', 'No video service'), cls: 'warn' };
      capsEl.replaceChildren(
        h('span', { class: 'ios-chip ' + videoInfo.cls }, videoInfo.text),
        h('span', { class: 'ios-chip ' + (hasHid ? 'ok' : 'warn') }, hasHid ? tr('触控已就绪', 'Touch ready') : tr('未发现触控服务', 'Touch unavailable')),
      );
      const hasWifi = current.wifi_enabled != null;
      wifiRow.hidden = !hasWifi;
      if (hasWifi) {
        wifiState.textContent = current.wifi_enabled ? tr('已开启', 'Enabled') : tr('未开启', 'Off');
        wifiState.style.color = current.wifi_enabled ? 'var(--ok)' : '';
        wifiBtn.hidden = !!(dev.wireless || current.wifi_enabled);
      }
    } else {
      s3.setState('wait', tr('准备完成后可用', 'Available when ready'));
      wifiRow.hidden = true;
    }

    adv.hidden = !(step1Done && current.ddi_mounted);

    // 禁用状态与唯一主按钮控制
    for (const b of allBtns) b.disabled = busy;
    if (!busy) {
      reveal.disabled = step1Done;
      mount.disabled = local.disabled = !current.services || !step1Done || step2Done;
      open.disabled = !canMirror;
    }
    open.classList.toggle('primary', canMirror);
  }

  async function call(action, body) {
    busy = true;
    render();
    setBanner('busy', action === 'mount_ddi'
      ? tr('正在下载、校验并挂载开发者镜像，请保持 USB 连接…', 'Downloading, verifying and mounting the DDI. Keep USB connected…')
      : action === 'enable_wifi' ? t('正在开启 Wi-Fi 连接…')
      : action === 'reveal' ? tr('正在向手机推送「开发者模式」入口…', 'Revealing Developer Mode in Settings…')
      : tr('正在检测 iPhone 状态…', 'Checking iPhone status…'));
    try {
      const q = new URLSearchParams({ peer: hst.id, serial: dev.serial, action });
      const r = await api('/api/ios/setup?' + q, { method: 'POST', body, headers: { 'content-type': 'application/octet-stream' } });
      if (action === 'reveal') {
        if (!r || !r.revealed) throw new Error(tr('请更新 USB 节点的 DroidBridge。', 'Update DroidBridge on the USB host.'));
        revealedOnce = true;
        setBanner('ok', tr('已推送设置入口。请打开手机「设置 → 隐私与安全性」，滑到底部开启「开发者模式」并重启。',
          'Reopen Settings → Privacy & Security on your iPhone, scroll to the bottom to enable Developer Mode, and restart.'));
      } else if (action === 'enable_wifi') {
        if (!r) throw new Error(tr('请更新 USB 节点的 DroidBridge。', 'Update DroidBridge on the USB host.'));
        if (r.services) current = r;
        else current = Object.assign({}, current, { wifi_enabled: r.wifi_enabled ?? true });
        setBanner('ok', r.msg || t('已开启 Wi-Fi 连接，拔掉 USB 后可在同一局域网下自动连接'));
        refreshHost(hst).then(() => renderSide());
      } else {
        if (!r || !r.services) throw new Error(tr('请更新 USB 节点的 DroidBridge。', 'Update DroidBridge on the USB host.'));
        current = r;
        const caps = r.services;
        const warnText = (r.warnings || []).join('\n');
        if (warnText) {
          setBanner('warn', warnText);
        } else if (r.ddi_mounted && (!caps.hid || !(caps.cmio || caps.display || caps.capture))) {
          setBanner('warn', tr('镜像已挂载，等待系统启动服务。请几秒后再点左下角「检测服务」。',
            'Image mounted; waiting for services to start. Click Check services again in a few seconds.'));
        } else {
          setBanner('', '');
        }
      }
    } catch (e) {
      setBanner('bad', e.status === 404 || e.status === 405 ? tr('请更新连接手机的电脑上的 DroidBridge。', 'Update DroidBridge on the USB host.') : e.message);
    } finally {
      busy = false;
      render();
    }
  }
  call('status');
}

function deviceItems(hst, dev) {
  const ready = dev.state === 'device';
  const open = findViewer(hst, dev);
  const items = [
    ready ? (open
      ? { icon: 'x', label: t('关闭投屏'), fn: () => open.close() }
      : { icon: 'phone', label: t('开始投屏'), fn: () => openViewer(hst, dev) }) : null,
    ready ? '-' : null,
    ...(dev.kind === 'ios' ? [
      { icon: 'sliders', label: t('iPhone 初始化'), fn: () => iosSetup(hst, dev) },
      ready ? { icon: 'grid', label: t('应用管理…'), fn: () => appsDialog(hst, dev) } : null,
      ready ? { icon: 'folder', label: t('文件管理…'), fn: () => open ? open.toggleFiles(true) : filesDialog(hst, dev) } : null,
      ready && !dev.wireless ? { icon: 'wifi', label: t('开启 Wi-Fi 连接'), fn: () => iosEnableWifi(hst, dev) } : null,
      '-',
    ] : [
      ready ? { icon: 'grid', label: t('应用管理…'), fn: () => appsDialog(hst, dev) } : null,
      ready ? { icon: 'folder', label: t('文件管理…'), fn: () => open ? open.toggleFiles(true) : filesDialog(hst, dev) } : null,
      ready ? '-' : null,
      ...pluginMenuItems(hst, 'device', { serial: dev.serial }),
    ]),
    { icon: 'edit', label: t('设置备注名…'), fn: () => editDevAlias(hst, dev) },
    { icon: 'copy', label: t('复制序列号'), fn: () => copyText(dev.serial) },
  ].filter(Boolean);
  return items.filter((it, i, a) => it !== '-' || (i > 0 && i < a.length - 1 && a[i - 1] !== '-'));
}
/** “⋯”按钮：只放管理类操作（点设备行本身就是开始投屏） */
function deviceMenu(anchor, hst, dev) {
  if (dev.kind === 'ios') return menu(anchor, deviceItems(hst, dev));
  menu(anchor, [
    { icon: 'grid', label: t('应用管理…'), fn: () => appsDialog(hst, dev) },
    { icon: 'folder', label: t('文件管理…'), fn: () => filesDialog(hst, dev) },
    '-',
    { icon: 'edit', label: t('设置备注名…'), fn: () => editDevAlias(hst, dev) },
  ]);
}

let sideHTML = '';
let sideBarSig = '';
/** 侧栏顶部工具条：计数 +（平铺模式下本机无线连接）+ 视图切换（纯设备 / 按电脑分组） */
function renderSideBar(local, remotes) {
  const bar = $('#sideBar');
  if (!bar) return;
  const flat = sideView === 'devices';
  const total = [...hosts.values()].reduce((n, x) => n + (x.devices || []).length, 0);
  const viewing = viewers.size;
  const hostCount = (local ? 1 : 0) + remotes.length;
  const ppl = flat && local && !local.error ? presenceOthers(local) : [];
  const hasWifi = flat && local && !local.error;
  const sig = [sideView, total, viewing, hostCount, hasWifi, ppl.map(p => p.key + ':' + (p.views || []).length).join(','), LANG].join('|');
  if (sig === sideBarSig) return;
  sideBarSig = sig;

  const badge = flat
    ? (total ? h('span', { class: 'cnt' + (viewing ? ' on' : ''), title: t('{0} 台设备', total) + (viewing ? ' · ' + t('{0} 台投屏中', viewing) : '') }, String(total)) : null)
    : (hostCount ? h('span', { class: 'cnt' }, String(hostCount)) : null);
  const pplEl = flat && local && !local.error ? presenceBadge(local) : null;
  const seg = h('div', { class: 'stage-seg' },
    ib('phone', t('仅显示设备'), () => setSideView('devices'), flat ? 'on' : ''),
    ib('monitor', t('按电脑分组'), () => setSideView('hosts'), !flat ? 'on' : ''));
  bar.replaceChildren(...[
    h('div', { class: 'side-title' }, h('span', {}, flat ? t('设备') : t('电脑')), badge, pplEl),
    hasWifi ? ib('wifi', t('无线连接设备'), () => wirelessDialog(local)) : null,
    seg,
  ].filter(Boolean));
}

function renderSide() {
  // 有展开的菜单时先不刷新（菜单可能挂在设备行上，刷新会让它指向旧元素），关闭菜单后再补上
  if (openMenu) { renderPending = true; return; }
  renderPending = false;
  const local = hosts.get('local');
  const remotes = [...hosts.values()].filter(x => x.remote);
  renderSideBar(local, remotes);
  const out = [];
  if (sideView === 'devices') {
    out.push(...flatDevRows(local, remotes));
  } else {
    if (local) out.push(hostGroup(local, h('div', { class: 'empty' }, t('未检测到设备 · '), h('a', { href: '#', onclick: e => { e.preventDefault(); helpDialog(); } }, t('如何连接')))));
    for (const r of remotes) out.push(hostGroup(r, h('div', { class: 'empty' }, t('没有设备'))));
  }
  // 内容没变就不重建：定时刷新不再打断悬停、点击和展开状态
  const box = h('div');
  box.replaceChildren(...out);
  if (box.innerHTML !== sideHTML) {
    sideHTML = box.innerHTML;
    $('#lists').replaceChildren(...[...box.childNodes]);
  }
  renderSideFoot();
  const total = [...hosts.values()].reduce((n, x) => n + (x.devices || []).length, 0);
  $('#sideSearch').hidden = total < SIDE_SEARCH_MIN && !sideQuery;
  renderStageBar();
}

/** 一台电脑一组：标题行（名称 + 设备数角标，可折叠）+ 设备列表 */
function hostGroup(hst, emptyEl) {
  const local = !hst.remote;
  const key = 'fold_' + hst.id;
  const folded = pref.get(key, '0') === '1';
  const devs = hst.devices || [];
  const viewing = [...viewers.values()].filter(v => v.host.id === hst.id).length;
  const short = hst.error ? (needsAuth(hst.error) ? t('需要授权') : hst.errCode === 'link_down' ? t('连接已断开') : t('无法连接')) : null;
  // 设备数只用角标显示，数字含义放在悬停提示里
  const count = !short && hst.loaded && devs.length
    ? h('span', { class: 'cnt' + (viewing ? ' on' : ''), title: t('{0} 台设备', devs.length) + (viewing ? ' · ' + t('{0} 台投屏中', viewing) : '') }, String(devs.length))
    : null;
  const upd = local ? null : hst.updating
    ? h('span', { class: 'upd busy' }, h('span', { class: 'spin sm' }), t('更新中'))
    : needsUpdate(hst) ? h('button', { class: 'upd', type: 'button', title: t('对方 {0}，本机 {1}，点击更新', hst.info.version, INFO.version), onclick: e => { e.stopPropagation(); updatePeer(hst); } }, t('可更新')) : null;
  const tip = local ? (INFO ? INFO.name : '') : hst.name + '\n' + (hst.link ? t('跨网络连接（{0}）', hst.link.kind) + (hst.link.path === 'relay' ? ' · ' + t('经中继') : hst.link.path === 'direct' ? ' · ' + t('直连') : '') : hst.addr) + (hst.info ? ' · v' + hst.info.version : '') + (hst.error ? '\n' + hst.error : '');
  const ppl = short ? null : presenceBadge(hst);
  const head = ctxMenu(h('div', {
    class: 'host' + (local ? ' local' : ''), title: tip,
    onclick: () => { pref.set(key, folded ? '0' : '1'); renderSide(); },
  },
    h('span', { class: 'chev', html: svg('chevDown') }),
    h('span', { class: 'hi' + (short ? ' err' : ''), html: svg('monitor') }),
    h('div', { class: 't' }, h('div', { class: 'nm' }, h('b', {}, local ? t('本机') : hst.name),
      hst.link && hst.link.path === 'relay' ? h('span', { class: 'meta-tag', title: t('经中继连接，较慢；投屏已自动降低码率和帧率') }, t('中继')) : null, count),
      // 第二行只在有事时出现：连不上 / 可更新 / 还有别人连着
      short || upd || ppl ? h('div', { class: 'sub' }, short ? h('small', { class: 'err' }, short) : null, upd, ppl) : null),
    // 操作按钮悬停时浮在右侧，平时不占宽度，名称可以显示完整
    h('div', { class: 'acts' },
      hst.error ? null : ib('wifi', t('无线连接设备'), e => { e.stopPropagation(); wirelessDialog(hst); }),
      local ? null : ib('more', t('更多'), e => { e.stopPropagation(); hostMenu(e.currentTarget, hst); }))),
  () => local ? [
    { icon: 'wifi', label: t('无线连接设备…'), fn: () => wirelessDialog(hst) },
    { icon: 'refresh', label: t('刷新'), fn: async () => { await refreshHost(hst); renderSide(); } },
  ] : hostItems(hst));
  return h('div', { class: 'grp' + (folded ? ' folded' : '') }, head, folded ? null : devRows(hst, emptyEl));
}

/** 侧栏底部：仅在按电脑分组模式下显示“添加远程电脑” */
function renderSideFoot() {
  const foot = $('#sideFoot');
  if (!foot) return;
  if (sideView === 'devices') {
    foot.replaceChildren();
  } else {
    const n = FOUND.length;
    foot.replaceChildren(h('button', { class: 'add-peer', type: 'button', onclick: () => peerDialog() },
      h('span', { html: svg('plus') }).firstChild, h('span', { class: 't' }, t('添加远程电脑')),
      n ? h('span', { class: 'found-n', title: t('在局域网中发现 {0} 台电脑', n) }, t('发现 {0} 台', n)) : null));
  }
  // 插件：状态栏项 + “工具”菜单入口
  if (typeof pluginRenderSideFoot === 'function') pluginRenderSideFoot(foot);
}
