// 授权：访问模式、其他电脑 / 浏览器请求连接、批准请求、管理已授权的电脑与邀请
// 经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

const sleep = (ms) => new Promise(r => setTimeout(r, ms));
/** 6 位验证码显示为 123 456 */
const fmtCode = (c) => String(c || '').replace(/^(\d{3})(\d{3})$/, '$1 $2');

/** 当前请求的身份与权限：{key, name, manage, local} */
let ME = null;
/** 暂时不处理的连接请求：key → {key, hst, q} */
const pairDismissed = new Map();

/** 这台浏览器 / 手机的默认设备名 */
function defaultClientName() {
  const ua = navigator.userAgent;
  const guess = /iPhone|iPad/.test(ua) ? 'iPhone / iPad' : /Android/.test(ua) ? t('安卓手机') : /Mac/.test(ua) ? 'Mac' : /Windows/.test(ua) ? 'Windows' : t('浏览器');
  return pref.get('client_name', t('{0} 上的浏览器', guess));
}

/** 读取当前身份与权限；旧版本没有这个接口时按本机推测，保持原来的行为 */
async function loadMe() {
  try { ME = await api('/api/me'); }
  catch (e) { ME = { key: '', name: '', manage: e.status === 404 || isLocalHost(), local: isLocalHost() }; }
  return ME;
}

/** 页面带 #invite=<code> 打开：先用邀请码换令牌，再正常启动 */
async function redeemInviteFromHash() {
  const m = (location.hash || '').match(/^#invite=([0-9a-f]+)$/i);
  if (!m) return;
  const code = m[1];
  history.replaceState(null, '', location.pathname + location.search);
  try {
    const r = await fetch('/api/pair/redeem', {
      method: 'POST', headers: { 'content-type': 'application/json', 'x-lang': LANG },
      body: JSON.stringify({ code, name: defaultClientName() }),
    });
    const body = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(body.error || ('HTTP ' + r.status));
    pref.set('token', body.token);
    toast(t('已获得授权'), { kind: 'ok' });
  } catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); }
}

/**
 * 等待对方批准的对话框。poll() 返回 {state, ...}：pending 继续等；其他状态结束。
 * 返回最终状态对象；用户取消时返回 null（并调用 cancel）。
 */
function pairWaitDialog({ title, target, code, poll, cancel }) {
  return new Promise(resolve => {
    let done = false;
    const msg = h('div', { class: 'pair-msg' }, h('span', { class: 'spin sm' }),
      h('span', {}, t('等待 {0} 允许…', target)));
    const err = h('div', { class: 'dlg-err' });
    const dlg = dialog({
      title,
      body: [h('div', { class: 'pair-code' }, fmtCode(code)), msg, err],
      actions: [h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('取消'))],
    });
    dlg.addEventListener('close', () => { if (!done) { done = true; if (cancel) cancel(); resolve(null); } });
    (async () => {
      while (!done) {
        await sleep(1500);
        if (done) return;
        let r;
        try { r = await poll(); } catch { continue; }
        if (!r || r.state === 'pending') continue;
        done = true;
        if (r.state === 'approved' || r.state === 'done') { dlg.close(); resolve(r); return; }
        msg.remove();
        err.textContent = r.state === 'denied' ? t('对方拒绝了连接请求')
          : r.state === 'failed' ? (r.error || t('连接失败')) : t('请求已过期，请重新发起');
        resolve(r);
        return;
      }
    })();
  });
}

/** 浏览器直接访问另一台电脑（如手机打开 https://IP:8731）：请求授权，返回令牌；取消返回 null。desc 说明为什么弹出来 */
async function browserPairDialog(desc) {
  const name = h('input', { class: 'input', value: pref.get('client_name', defaultClientName()), autocomplete: 'off', required: true });
  const err = h('div', { class: 'dlg-err' });
  let mode = null; // 'pair' | 'token' | null
  const tokenLink = h('button', { class: 'linkbtn', type: 'button', onclick: () => { mode = 'token'; dlg.close(); } }, t('已有访问令牌？'));
  const dlg = dialog({
    title: t('需要授权'),
    desc: desc || null,
    body: [field(t('本设备名称'), name), h('div', {}, tokenLink), err],
    actions: [h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('取消')), h('button', { class: 'btn primary', type: 'submit' }, t('请求连接'))],
    onsubmit: () => { mode = 'pair'; dlg.close(); },
  });
  await new Promise(r => dlg.addEventListener('close', r));
  if (mode === 'token') {
    const tk = await promptDialog(t('需要访问令牌'), t('填写这台电脑上生成的访问令牌。'), { type: 'password', value: pref.get('token', '') });
    return tk === null ? null : tk.trim();
  }
  if (mode !== 'pair') return null;
  pref.set('client_name', name.value.trim());
  let req;
  try {
    const r = await fetch('/api/pair/request', { method: 'POST', headers: { 'content-type': 'application/json', 'x-lang': LANG }, body: JSON.stringify({ name: name.value.trim() }) });
    req = await r.json();
    if (!r.ok) throw new Error(req.error || ('HTTP ' + r.status));
  } catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); return null; }
  const res = await pairWaitDialog({
    title: t('等待授权'), target: req.name || location.hostname, code: req.code,
    poll: () => fetch('/api/pair/request/' + encodeURIComponent(req.id)).then(r => r.json()),
    cancel: () => fetch('/api/pair/request/' + encodeURIComponent(req.id), { method: 'DELETE' }).catch(() => {}),
  });
  if (res && res.state === 'approved' && res.token) { toast(t('已获得授权'), { kind: 'ok' }); return res.token; }
  return null;
}

/** 向远程电脑请求授权，批准后添加（或更新）到列表。p: {addr, name, id?} */
async function requestPeerAuth(p) {
  let start;
  try {
    start = await api('/api/peers/pair', { method: 'POST', body: JSON.stringify({ addr: p.addr, name: p.name || '', id: p.id || null }) });
  } catch (e) { toast(e.message, { kind: 'bad', ms: 6000 }); return false; }
  const target = p.name || start.name || p.addr;
  const res = await pairWaitDialog({
    title: t('请求「{0}」授权', target), target, code: start.code,
    poll: () => api('/api/peers/pair/' + start.job),
    cancel: () => api('/api/peers/pair/' + start.job, { method: 'DELETE' }).catch(() => {}),
  });
  if (res && res.state === 'done') {
    toast(t('「{0}」已授权本机', (res.peer && res.peer.name) || target), { kind: 'ok' });
    refreshAll();
    return true;
  }
  return false;
}

// ---------------- 批准请求 ----------------
// 本机和各远程电脑收到的请求都在这里弹出；一次只显示一个
const pairQueue = [];
let pairShown = null;
let pairPolling = false;

async function pollPairRequests() {
  if (pairPolling || !ME || !ME.manage) return;
  pairPolling = true;
  try {
    const live = new Set();
    const targets = [...hosts.values()].filter(x => !x.error && !x.noPair);
    await Promise.all(targets.map(async hst => {
      let r;
      try { r = await api('/api/pair/pending?peer=' + encodeURIComponent(hst.id)); }
      catch (e) {
        // 对方只让有管理权限的请求看请求列表，旧版本则没有这个接口：都不再轮询
        const code = e.body && e.body.code;
        if (hst.remote && (code === 'manage_required' || /404|405|non-JSON|非 JSON/.test(e.message))) hst.noPair = true;
        return;
      }
      for (const q of r.list || []) {
        const key = hst.id + '|' + q.id;
        live.add(key);
        if (pairDismissed.has(key) || (pairShown && pairShown.key === key) || pairQueue.some(x => x.key === key)) continue;
        pairQueue.push({ key, hst, q });
        if (document.hidden) notifyPairRequest(q);
      }
    }));
    // 已在别处处理或过期的请求
    for (let i = pairQueue.length - 1; i >= 0; i--) if (!live.has(pairQueue[i].key)) pairQueue.splice(i, 1);
    for (const k of [...pairDismissed.keys()]) if (!live.has(k)) pairDismissed.delete(k);
    if (pairShown && !live.has(pairShown.key)) pairShown.dlg.close();
    updatePairDot();
    showNextPair();
  } finally { pairPolling = false; }
}

/** 窗口在后台时提醒有新请求：桌面版让窗口出来，浏览器发一条系统通知 */
function notifyPairRequest(q) {
  if (window.ipc && window.__DB_CHROME) {
    try { window.ipc.postMessage('attention'); } catch {}
    return;
  }
  if (typeof Notification !== 'undefined' && Notification.permission === 'granted') {
    try { new Notification(t('连接请求'), { body: q.name }); } catch {}
  }
}

function showNextPair() {
  if (pairShown || !pairQueue.length) return;
  const item = pairQueue.shift();
  const { hst, q } = item;
  const local = !hst.remote;
  const target = local ? t('本机') : t('「{0}」', hst.name);
  let decided = false;
  const manageBox = h('input', { type: 'checkbox' });
  const decide = async (allow, block) => {
    decided = true;
    pairDismissed.delete(item.key);
    const body = block ? { allow: false, block: true } : { allow, manage: allow && manageBox.checked };
    try {
      await api('/api/pair/pending/' + encodeURIComponent(q.id) + '?peer=' + encodeURIComponent(hst.id), { method: 'POST', body: JSON.stringify(body) });
      if (allow) toast(t('已允许「{0}」连接{1}', q.name, target), { kind: 'ok' });
      else if (block) toast(t('已拒绝，不再提示'), { kind: 'ok' });
    } catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); }
    dlg.close();
    finish();
  };
  const dlg = dialog({
    title: t('连接请求'),
    desc: t('{0}（{1}）想连接{2}，请核对验证码', q.name, q.ip, target),
    body: [h('div', { class: 'pair-code' }, fmtCode(q.code)),
      h('label', { class: 'check' }, manageBox, h('span', {}, t('允许管理这台电脑')))],
    actions: [h('button', { class: 'btn', type: 'button', onclick: () => decide(false) }, t('拒绝')),
      h('button', { class: 'linkbtn', type: 'button', onclick: () => decide(false, true) }, t('不再提示')),
      h('button', { class: 'btn primary', type: 'button', onclick: () => decide(true) }, t('允许'))],
  });
  // Esc 关闭只是暂时不处理：记住它，设置按钮上留一个小点，点开再看
  pairShown = { key: item.key, dlg };
  // 收尾只做一次；Esc 在有些浏览器里只发 cancel，两种结束方式都要处理
  let finished = false;
  const finish = () => {
    if (finished) return;
    finished = true;
    pairShown = null;
    if (!decided) pairDismissed.set(item.key, item);
    updatePairDot();
    setTimeout(() => { pollPairRequests(); showNextPair(); }, 300);
  };
  dlg.addEventListener('cancel', finish);
  dlg.addEventListener('close', finish);
}

/** 设置按钮上的小点：有暂时没处理的连接请求；点按钮重新打开 */
function updatePairDot() {
  const on = pairDismissed.size > 0;
  for (const id of ['gear', 'mGear', 'tbGear']) {
    const btn = document.getElementById(id);
    if (!btn) continue;
    let dot = btn.querySelector('.pair-dot');
    if (on && !dot) {
      btn.style.position = 'relative';
      btn.append(h('span', { class: 'pair-dot', style: 'position:absolute;inset-inline-end:4px;top:4px;width:7px;height:7px;border-radius:50%;background:var(--accent);pointer-events:none' }));
      btn.title = t('有等待处理的连接请求');
    } else if (!on && dot) {
      dot.remove();
      btn.title = t('设置');
    }
    if (!btn.dataset.pairHook) {
      btn.dataset.pairHook = '1';
      btn.addEventListener('click', (e) => {
        if (!pairDismissed.size) return;
        e.preventDefault();
        e.stopImmediatePropagation();
        reopenDismissedPairs();
      }, true);
    }
  }
}

/** 重新打开暂时忽略的请求 */
function reopenDismissedPairs() {
  const items = [...pairDismissed.values()];
  pairDismissed.clear();
  updatePairDot();
  for (const it of items.reverse()) if (!pairQueue.some(x => x.key === it.key)) pairQueue.unshift(it);
  showNextPair();
}

// ---------------- 已授权的电脑 ----------------
function fmtWhen(sec) {
  if (!sec) return '—';
  const d = new Date(sec * 1000);
  return d.toLocaleDateString(LANG === 'zh' ? 'zh-CN' : 'en') + ' ' + d.toLocaleTimeString(LANG === 'zh' ? 'zh-CN' : 'en', { hour: '2-digit', minute: '2-digit' });
}

/** 管理某台电脑（本机或远程电脑）授权过的电脑和浏览器 */
function clientsDialog(hst) {
  const local = !hst || !hst.remote;
  const peerQ = '?peer=' + encodeURIComponent(local ? 'local' : hst.id);
  const list = h('div', { class: 'cl-list' }, h('div', { class: 'empty' }, t('正在读取…')));
  async function load() {
    try {
      const r = await api('/api/clients' + peerQ);
      const items = r.list || [];
      list.replaceChildren(...(items.length ? items.map(c => h('div', { class: 'cl' },
        h('div', { class: 't' },
          h('b', { title: t('双击改名'), ondblclick: () => rename(c) }, c.name,
            ME && ME.key === 'c:' + c.id ? h('span', { class: 'meta-tag' }, t('本设备')) : null),
          h('small', {}, [c.addr, fmtWhen(c.last_seen)].filter(Boolean).join(' · '))),
        roleSelect(c),
        h('button', { class: 'btn sm danger', type: 'button', onclick: () => revoke(c) }, t('撤销'))))
        : [h('div', { class: 'empty' }, t('还没有授权任何电脑或浏览器'))]));
    } catch (e) { list.replaceChildren(h('div', { class: 'empty' }, e.message)); }
  }
  async function rename(c) {
    const v = await promptDialog(t('重命名'), c.addr || null, { value: c.name, okText: t('保存') });
    if (v === null || !v.trim() || v.trim() === c.name) return;
    try { await api('/api/clients/' + encodeURIComponent(c.id) + peerQ, { method: 'PATCH', body: JSON.stringify({ name: v.trim() }) }); }
    catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); }
    load();
  }
  /** 权限：使用 / 管理 */
  function roleSelect(c) {
    const s = h('select', { class: 'select', 'aria-label': t('权限等级'), style: 'width:86px;height:26px;flex:none;font-size:12px' },
      h('option', { value: 'use' }, t('使用')), h('option', { value: 'manage' }, t('管理')));
    s.value = c.role === 'manage' ? 'manage' : 'use';
    s.title = s.value === 'manage' ? t('可以使用和管理这台电脑') : t('可以使用设备');
    s.onchange = async () => {
      s.title = s.value === 'manage' ? t('可以使用和管理这台电脑') : t('可以使用设备');
      try { await api('/api/clients/' + encodeURIComponent(c.id) + peerQ, { method: 'PATCH', body: JSON.stringify({ role: s.value }) }); }
      catch (e) { s.value = c.role === 'manage' ? 'manage' : 'use'; toast(e.message, { kind: 'bad', ms: 5000 }); }
    };
    return s;
  }
  async function revoke(c) {
    if (!await confirmDialog(t('撤销授权'), t('「{0}」将不能再访问{1}，需要重新请求授权。', c.name, local ? t('本机') : t('「{0}」', hst.name)), t('撤销'), true)) return;
    try { await api('/api/clients/' + encodeURIComponent(c.id) + peerQ, { method: 'DELETE' }); toast(t('已撤销'), { kind: 'ok' }); } catch (e) { toast(e.message, { kind: 'bad' }); }
    load();
  }
  const canManage = !ME || ME.manage;
  const gen = local && isLocalHost() && canManage ? h('button', { class: 'btn', type: 'button', onclick: issueTokenDialog }, t('生成访问令牌…')) : null;
  const inv = local && canManage ? h('button', { class: 'btn', type: 'button', onclick: inviteDialog }, t('邀请设备…')) : null;
  const row = (label, ...right) => h('div', { class: 'set-r' }, h('span', { class: 'k' }, label), ...right);
  const top = local ? [] : [h('div', { class: 'set-c' }, accessRows(row, hst)), h('div', { class: 'set-t' }, t('授权的电脑和浏览器'))];
  const dlg = dialog({
    title: local ? t('已授权的电脑和浏览器') : t('「{0}」的访问设置', hst.name),
    body: [...(canManage ? top : []), list], cls: 'clients',
    actions: [gen, inv, h('span', { class: 'grow' }), h('button', { class: 'btn primary', type: 'button', onclick: () => dlg.close() }, t('完成'))],
  });
  load();
}

/** 生成访问令牌：给旧版本 DroidBridge、脚本或其他电脑上的 AI 客户端使用 */
async function issueTokenDialog() {
  const name = await promptDialog(t('生成访问令牌'), null, { placeholder: t('名称，如 Claude Code'), okText: t('生成') });
  if (name === null) return;
  let tk;
  try { tk = (await api('/api/clients', { method: 'POST', body: JSON.stringify({ name: name.trim() }) })).token; }
  catch (e) { toast(e.message, { kind: 'bad' }); return; }
  const box = h('input', { class: 'input mono', value: tk, readonly: true, onfocus: e => e.target.select() });
  const dlg = dialog({
    title: t('访问令牌'),
    desc: t('只显示这一次'),
    body: [box],
    actions: [h('button', { class: 'btn', type: 'button', onclick: () => copyText(tk) }, t('复制')), h('button', { class: 'btn primary', type: 'button', onclick: () => dlg.close() }, t('完成'))],
  });
}

/** 邀请设备：显示二维码，对方扫码后直接得到“使用”权限；关闭时撤销邀请码 */
async function inviteDialog() {
  let inv;
  try { inv = await api('/api/pair/invite', { method: 'POST', body: '{}' }); }
  catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); return; }
  let base = new Set();
  try { base = new Set(((await api('/api/clients')).list || []).map(c => c.id)); } catch {}
  const qr = h('div', { class: 'qrbox', html: inv.svg || '' });
  let left = Math.max(0, inv.expires_in || 300);
  const state = h('div', { class: 'qrstate' }, t('{0} 秒后失效', left));
  const tick = setInterval(() => {
    if (!dlg.open) { cleanup(); return; }
    left--;
    if (left <= 0) { clearInterval(tick); state.textContent = t('邀请码已失效'); state.className = 'qrstate err'; }
    else state.textContent = t('{0} 秒后失效', left);
  }, 1000);
  let poll = setInterval(async () => {
    if (left <= 0) return;
    let r;
    try { r = await api('/api/clients'); } catch { return; }
    const added = (r.list || []).find(c => !base.has(c.id));
    if (added) { stop(); dlg.close(); toast(t('已授权 {0}', added.name), { kind: 'ok' }); }
  }, 2000);
  const stop = () => { clearInterval(tick); clearInterval(poll); };
  // 关闭只撤销一次；有的情况下只发 cancel 不发 close，两种都处理，tick 里再兜底
  let closed = false;
  const cleanup = () => {
    if (closed) return;
    closed = true;
    stop();
    api('/api/pair/invite/' + encodeURIComponent(inv.code), { method: 'DELETE' }).catch(() => {});
  };
  const dlg = dialog({
    title: t('邀请设备'),
    body: [qr, state],
    actions: [h('button', { class: 'btn', type: 'button', onclick: () => copyText(inv.url) }, t('复制链接')),
      h('button', { class: 'btn primary', type: 'button', onclick: () => dlg.close() }, t('完成'))],
  });
  dlg.addEventListener('cancel', cleanup);
  dlg.addEventListener('close', cleanup);
}

/** “谁可以连接”“允许被发现”。hst 为空表示本机；远程电脑经 ?peer= 转发（没有界面的电脑也能在这里改） */
function accessRows(row, hst, onMode) {
  const remote = !!(hst && hst.remote);
  const peerQ = '?peer=' + encodeURIComponent(remote ? hst.id : 'local');
  const mk = () => { const i = h('input', { type: 'checkbox', disabled: true }); return [i, h('label', { class: 'switch' }, i, h('i'))]; };
  const [disc, discSw] = mk();
  const MODES = [['local', t('仅本机')], ['approve', t('需要我批准')], ['open', t('局域网内任何人')]];
  const mode = h('select', { class: 'select', 'aria-label': t('谁可以连接') }, MODES.map(([v, l]) => h('option', { value: v }, l)));
  let cur = 'approve';
  const show = (a) => {
    cur = a.mode || 'approve';
    mode.value = cur;
    mode.disabled = !!a.mode_forced;
    mode.title = a.mode_forced ? t('已用 --open 打开') : '';
    disc.checked = a.discoverable && a.discovery; disc.disabled = !a.discovery;
    discSw.title = a.discovery ? '' : t('已用 --no-discovery 关闭');
    if (onMode) onMode(cur);
  };
  const put = async (body, revert) => {
    try { show(await api('/api/access' + peerQ, { method: 'PUT', body: JSON.stringify(body) })); }
    catch (e) { revert(); toast(e.message, { kind: 'bad', ms: 5000 }); }
  };
  api('/api/access' + peerQ).then(show).catch(() => {});
  disc.onchange = () => put({ discoverable: disc.checked }, () => { disc.checked = !disc.checked; });
  const setMode = (v) => put({ mode: v }, () => { mode.value = cur; });
  mode.onchange = async () => {
    const v = mode.value;
    if (v === 'open' && !await confirmDialog(t('无需授权即可访问'), t('局域网内任何人都能控制它的设备'), t('打开'), true)) { mode.value = cur; return; }
    // 远程电脑改成“仅本机”后，本机就改不回来了
    if (v === 'local' && remote && !await confirmDialog(t('只允许本机访问'), t('之后只能在那台电脑上改回来'), t('确定'), true)) { mode.value = cur; return; }
    setMode(v);
  };
  const rows = [
    row(t('谁可以连接'), mode),
    row(remote ? t('允许局域网内的电脑发现它') : t('允许局域网内的电脑发现本机'), discSw),
  ];
  rows.setMode = setMode;
  return rows;
}

/** 设置 → 连接里的“安全”与“跨网络连接（实验性）”分组：没有管理权限时不显示 */
function securityGroup(group, row) {
  if (ME && !ME.manage) return [];
  let onAccessMode = null;
  const acc = accessRows(row, null, (m) => { if (onAccessMode) onAccessMode(m); });
  const sec = group(t('安全'),
    ...acc,
    row(t('已授权的电脑和浏览器'), h('button', { class: 'btn sm', type: 'button', onclick: () => clientsDialog(null) }, t('管理…'))));
  const link = linkGroup(group, row, {
    onMode(fn) { onAccessMode = fn; },
    setMode: acc.setMode,
  });
  return [sec, link];
}

// ---------------- 跨网络连接（实验性） ----------------
/** 跨网络连接独立设置分组：开关、与访问模式的联动提示、临时连接码（复制 / 二维码 / 确认后重新生成）、状态与说明 */
function linkGroup(group, row, accessCtrl) {
  let st = null;
  let accessMode = 'approve';
  const sw = h('input', { type: 'checkbox', 'aria-label': t('允许跨网络连接') });
  const swEl = h('label', { class: 'switch', title: t('通过 Tailscale 的公共中继让其他网络里的电脑连接本机。') }, sw, h('i'));
  const swRow = row([t('允许跨网络连接'), h('small', {}, t('Tailscale 中继'))], swEl);

  // 与“谁可以连接”模式联动提示：避免“仅本机”时静默拦截或“局域网内任何人”时无察觉开放
  const modeWarnText = h('span', { class: 'k' });
  const modeFixBtn = h('button', { class: 'linkbtn', type: 'button', onclick: () => accessCtrl && accessCtrl.setMode('approve') }, t('改为“需要我批准”'));
  const modeWarnRow = h('div', { class: 'set-r set-warn', hidden: true }, modeWarnText, modeFixBtn);

  // 重新生成连接码前明确提示：旧连接码将失效、远程电脑需要更新
  async function regenerate(isRunning) {
    const ok = await confirmDialog(
      t('重新生成连接码？'),
      isRunning
        ? t('重新生成会更换当前连接码，旧连接码会立即失效，已使用旧连接码的远程电脑需要更新。')
        : t('重新启动会生成新的连接码，旧连接码无法继续使用，已使用旧连接码的远程电脑需要更新。'),
      t('重新生成'),
      isRunning
    );
    if (!ok) return;
    try { await api('/api/link/restart', { method: 'POST', body: '{}' }); }
    catch (e) { toast(e.message, { kind: 'bad', ms: 6000 }); }
    await load();
  }

  const addrEl = h('span', { class: 'v mono', style: 'max-width:40%' }, '…');
  const copyBtn = ib('copy', t('复制'), () => st && st.publish.address && copyText(st.publish.address));
  const qrBtn = h('button', { class: 'btn sm', type: 'button', onclick: () => st && linkQrDialog(st.publish.address, st.svg) }, t('二维码'));
  const regenBtn = ib('refresh', t('重新生成连接码'), () => regenerate(true));
  const addrRow = row([t('连接码'), h('small', {}, t('临时'))], addrEl, copyBtn, qrBtn, regenBtn);
  addrRow.hidden = true;

  const stateEl = h('span', { class: 'k' });
  const retryBtn = h('button', { class: 'linkbtn', type: 'button', onclick: () => regenerate(false) }, t('重新生成连接码…'));
  const stateRow = h('div', { class: 'set-r', hidden: true }, stateEl, retryBtn);

  const foot = h('div', { class: 'set-foot' });

  function syncModeWarn() {
    if (!st || !st.enabled) { modeWarnRow.hidden = true; return; }
    if (accessMode === 'local') {
      modeWarnText.textContent = t('当前“谁可以连接”为“仅本机”，跨网络请求会被拒绝');
      modeFixBtn.hidden = false;
      modeWarnRow.hidden = false;
    } else if (accessMode === 'open') {
      modeWarnText.textContent = t('当前“谁可以连接”为“局域网内任何人”，拿到连接码即可免批准访问');
      modeFixBtn.hidden = true;
      modeWarnRow.hidden = false;
    } else {
      modeWarnRow.hidden = true;
    }
  }
  if (accessCtrl && accessCtrl.onMode) {
    accessCtrl.onMode((m) => { accessMode = m; syncModeWarn(); });
  }

  function show(a) {
    st = a;
    swEl.dataset.loaded = '1';
    sw.checked = !!a.enabled;
    sw.disabled = !a.available && !a.enabled;
    swEl.title = a.available ? t('通过 Tailscale 的公共中继让其他网络里的电脑连接本机。') : t('没有找到 tailcat，无法使用');
    const p = a.publish || {};
    const running = !!(a.enabled && p.state === 'running' && p.address);
    addrRow.hidden = !running;
    stateRow.hidden = !(a.enabled && !running);
    if (running) {
      addrEl.textContent = p.address;
      addrEl.title = p.address;
    } else if (a.enabled) {
      const starting = p.state === 'starting';
      stateRow.className = starting ? 'set-r' : 'set-r set-err';
      stateEl.textContent = starting ? t('正在启动…') : (p.error || t('跨网络连接已断开'));
      retryBtn.hidden = starting;
    }
    if (!a.available && !a.enabled) {
      foot.textContent = t('没有找到 tailcat，无法使用跨网络连接。');
    } else if (a.enabled) {
      foot.textContent = t('连接码为临时钥匙，关闭开关、重启程序或重新生成后都会变更；请仅交给信任的人。依赖 Tailscale 公共中继（海外），可能较慢。');
    } else {
      foot.textContent = t('通过 Tailscale 公共中继让其他网络里的电脑连接本机；每次开启都会生成新的临时连接码。');
    }
    syncModeWarn();
  }
  async function load() { try { show(await api('/api/link')); } catch {} }
  sw.onchange = async () => {
    sw.disabled = true;
    try { await api('/api/link', { method: 'PUT', body: JSON.stringify({ enabled: sw.checked }) }); }
    catch (e) { toast(e.message, { kind: 'bad', ms: 8000 }); }
    await load();
  };
  load();
  const sec = group(t('跨网络连接（实验性）'), swRow, modeWarnRow, addrRow, stateRow);
  sec.append(foot);
  return sec;
}

/** 跨网络连接码的二维码：扫出来是连接码文本，粘贴到另一台电脑的“添加远程电脑”里 */
function linkQrDialog(address, svgText) {
  const dlg = dialog({
    title: t('跨网络连接码'),
    body: [h('div', { class: 'qrbox', html: svgText || '' }),
      h('div', { class: 'hint', style: 'text-align:center' }, t('连接码为临时钥匙，关闭开关、重启程序或重新生成后都会失效；请仅交给信任的人。'))],
    actions: [h('button', { class: 'btn', type: 'button', onclick: () => copyText(address) }, t('复制')),
      h('button', { class: 'btn primary', type: 'button', onclick: () => dlg.close() }, t('完成'))],
  });
}
