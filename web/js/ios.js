// iOS 投屏：侧栏分区 + 投屏面板（HEVC → canvas）、触控 / 键盘 / 硬件按键、截图与录屏
// 由 index.html 直接加载（经典脚本，与其他脚本共享全局作用域，无构建）。
// 契约见 docs/ios/PROTOCOL.md 第 3 节；本文件不改动任何 Android 代码。
// 顶层名字一律以 ios / Ios 开头（tools/check-ui.js 会检查全局重名）。
'use strict';

// ---------------- 常量 ----------------
/** 侧栏设备列表的轮询间隔 */
const IOS_POLL_MS = 5000;
/** iOS 系统手势只在接触点落在屏幕边缘时触发：0–65535 坐标系里的边缘宽度 */
const IOS_EDGE = 2500;
/** 底部边缘上滑超过这个位移才算 Home 手势 */
const IOS_HOME_SWIPE = 5000;
/** 抬手前在这段时间内没有移动 = 停顿 → 双击 Home（进多任务） */
const IOS_SWITCHER_MS = 450;
/** 视频时间戳：按帧计数递增，不依赖帧里的 pts */
const IOS_FRAME_US = 16666;
/// 日志面板在右侧时的宽度（与 ios.css 的 .ios-stage .lpanel 保持一致）
const IOS_LOG_W = 520;
/// 日志面板的刷新节奏：每 200ms 一次，每次最多追加 120 行。
/// 日志再快也不能把主线程占满——同一页里还有 HEVC 解码和触控。
const IOS_LOG_TICK = 200;
const IOS_LOG_BATCH = 120;
/// 这些错误要用户自己动手（解锁 / 信任 / 装组件），不要自动重连去轰炸设备
const IOS_FATAL = new Set(['locked', 'not_paired', 'needs_install', 'no_python', 'busy', 'unsupported_ios']);

/** KeyboardEvent.code → HID usage（与 Pane 的 keys.js 同一张表） */
const IOS_HID = (() => {
  const m = {};
  for (let i = 0; i < 26; i++) m['Key' + String.fromCharCode(65 + i)] = 0x04 + i;
  for (let i = 1; i <= 9; i++) m['Digit' + i] = 0x1d + i;
  m.Digit0 = 0x27;
  Object.assign(m, {
    Enter: 0x28, NumpadEnter: 0x28, Escape: 0x29, Backspace: 0x2a, Tab: 0x2b, Space: 0x2c,
    Minus: 0x2d, Equal: 0x2e, BracketLeft: 0x2f, BracketRight: 0x30, Backslash: 0x31,
    Semicolon: 0x33, Quote: 0x34, Backquote: 0x35, Comma: 0x36, Period: 0x37, Slash: 0x38,
    IntlBackslash: 0x64, CapsLock: 0x39, Delete: 0x4c, Home: 0x4a, End: 0x4d,
    PageUp: 0x4b, PageDown: 0x4e,
    ArrowRight: 0x4f, ArrowLeft: 0x50, ArrowDown: 0x51, ArrowUp: 0x52,
    ShiftLeft: 0xe1, ShiftRight: 0xe5, AltLeft: 0xe2, AltRight: 0xe6,
  });
  return m;
})();
/** ⌘：Ctrl / Meta 加下面这些键时补上（其余 Ctrl 组合留给浏览器） */
const IOS_CMD = 0xe3;
const IOS_CMD_KEYS = new Set(['KeyA', 'KeyC', 'KeyV', 'KeyX', 'KeyZ']);

/** 侧栏：hostId → {devices, runtime, error, errCode, loaded} */
const iosSide = new Map();
/** 打开的投屏面板：hostId|udid → IosViewer */
const iosViewers = new Map();
/** 侧栏 HTML 签名：内容没变就不重建，避免打断悬停与菜单 */
let iosSideSig = '';
let iosSidePending = 0;
let iosPollTimer = 0;
/// 已经在系统浏览器里打开过的设备（应用内窗口没有 HEVC 解码，每台只自动跳一次）
const iosAutoBrowser = new Set();

// ---------------- 侧栏小工具 ----------------
/** #iosLists：index.html 里还没加时返回 null，所有入口据此安全降级 */
function iosBox() { return document.getElementById('iosLists'); }

/** 后端状态是「没装 / 装坏了」：显示一行提示 + 安装按钮。
 *  /api/ios/devices 在组件缺失时返回 412 且不带 runtime，错误码同样算「没装好」。 */
function iosNeedsSetup(rt, errCode) {
  const s = rt && rt.state;
  if (s === 'absent' || s === 'failed') return true;
  return errCode === 'needs_install' || errCode === 'no_python' || errCode === 'absent';
}

/** 设备显示名：设备名 > 型号 > UDID 尾段 */
function iosDevName(d) {
  const n = ((d && d.name) || '').trim();
  if (n) return n;
  const m = ((d && d.model) || '').trim();
  if (m) return m;
  return ((d && d.udid) || '').slice(-8) || 'iPhone';
}

/** 设备状态：{text, dot, blocked} */
function iosDevState(d) {
  if (d && d.busy) return { text: t('投屏中'), dot: 'ok', blocked: false };
  if (d && d.paired === false) return { text: t('需要信任'), dot: 'warn', blocked: true };
  if (d && d.developer_mode === false) return { text: t('未开开发者模式'), dot: 'warn', blocked: true };
  return { text: d && d.connection === 'wifi' ? t('在线（Wi-Fi）') : t('在线'), dot: 'ok', blocked: false };
}

/** 参与轮询的电脑：本机 + hosts 里的每个远程节点 */
function iosHostList() {
  const out = [{ id: 'local', name: t('iOS 设备'), local: true }];
  try {
    for (const hst of hosts.values()) if (hst.remote) out.push({ id: hst.id, name: hst.name || hst.id, local: false });
  } catch (e) { /* devices.js 还没跑（理论上不会）：只显示本机 */ }
  return out;
}

/** peer 查询串：本机为空，远程节点为 ?peer=<id> */
function iosPeerQs(hostId) {
  return hostId && hostId !== 'local' ? '?peer=' + encodeURIComponent(hostId) : '';
}
/** 追加在已有查询串后面的 peer 参数 */
function iosPeerTail(hostId) {
  return hostId && hostId !== 'local' ? '&peer=' + encodeURIComponent(hostId) : '';
}

/** 观看者显示名：设置里的名称 > 本机电脑名 > 从 User-Agent 猜 */
function iosWho() {
  const n = (pref.get('client_name', '') || '').trim();
  if (n) return n;
  try {
    const local = location.hostname === '127.0.0.1' || location.hostname === 'localhost' || location.hostname === '::1';
    if (local && INFO && INFO.name) return INFO.name;
  } catch (e) { /* INFO 还没取到 */ }
  const ua = navigator.userAgent;
  const guess = /iPhone|iPad/.test(ua) ? 'iPhone / iPad' : /Android/.test(ua) ? t('安卓手机') : /Mac/.test(ua) ? 'Mac' : /Windows/.test(ua) ? 'Windows' : t('浏览器');
  return t('{0} 上的浏览器', guess);
}

/** 观看者 id：随机 12 位 base36，同一面板重连时保持不变 */
const iosVid = () => Array.from({ length: 12 }, () => Math.floor(Math.random() * 36).toString(36)).join('');

/** 点是否落在可编辑的输入控件里（这时键盘留给页面，不发给 iPhone） */
function iosInField(el) {
  if (!el) return false;
  if (el.isContentEditable) return true;
  return /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName || '');
}

/** 把归一化坐标吸附到屏幕边缘（iOS 的 Home / 控制中心手势只认边缘起点） */
function iosSnapPoint(p) {
  return {
    x: p.x < IOS_EDGE ? 0 : p.x > 65535 - IOS_EDGE ? 65535 : p.x,
    y: p.y < IOS_EDGE ? 0 : p.y > 65535 - IOS_EDGE ? 65535 : p.y,
  };
}

// ---------------- 侧栏数据 ----------------
async function iosFetchHost(hostId) {
  const st = iosSide.get(hostId) || { devices: [], runtime: null, error: null, errCode: null, loaded: false };
  try {
    const r = await api('/api/ios/devices' + iosPeerQs(hostId));
    st.devices = r && Array.isArray(r.devices) ? r.devices : [];
    st.runtime = (r && r.runtime) || null;
    st.error = null;
    st.errCode = null;
  } catch (e) {
    st.devices = [];
    st.error = e.message;
    st.errCode = (e.body && (e.body.peer_code || e.body.code)) || null;
    if (e.body && e.body.runtime) st.runtime = e.body.runtime;
    // 组件缺失时 /devices 只回错误码（不带 runtime），补一次 /status 才能显示安装按钮
    if (iosNeedsSetup(st.runtime, st.errCode)) {
      try {
        const s = await api('/api/ios/status' + iosPeerQs(hostId));
        if (s && s.runtime) st.runtime = s.runtime;
      } catch (e2) { /* 状态也读不到：按错误码判断 */ }
    }
  }
  st.loaded = true;
  iosSide.set(hostId, st);
  return st;
}

/** 定时刷新：页面在后台时跳过 */
async function iosRefresh() {
  if (document.hidden) return;
  const list = iosHostList();
  await Promise.all(list.map((hst) => iosFetchHost(hst.id)));
  iosRenderSide();
}

/** 单个电脑的「重试 / 刷新」按钮 */
function iosRefreshHost(hostId) {
  iosFetchHost(hostId).then(() => iosRenderSide(), () => iosRenderSide());
}

// ---------------- 侧栏数据提供（合并进主设备列表 #lists） ----------------
function iosDevicesFor(hostId) {
  const st = iosSide.get(hostId);
  return (st && Array.isArray(st.devices)) ? st.devices : [];
}

function iosViewingCount(hostId) {
  if (!hostId) return iosViewers.size;
  let n = 0;
  for (const v of iosViewers.values()) if (v.hostId === hostId) n++;
  return n;
}

function iosDevMatches(hst, d, query) {
  if (!query) return true;
  return [iosDevName(d), d.model, d.product_type, d.udid, 'ios', hst && hst.remote ? hst.name : null]
    .filter(Boolean).join(' ').toLowerCase().includes(query);
}

/** 本机 iOS 组件缺失 / 读取失败时的提示行 */
function iosExtraRowsFor(hst) {
  if (!hst || hst.remote) return [];
  const st = iosSide.get(hst.id);
  if (!st || !st.loaded) return [];
  const bad = iosNeedsSetup(st.runtime, st.errCode);
  if (bad) {
    const detail = (st.runtime && (st.runtime.detail || st.runtime.state)) || st.error || '';
    return [h('div', { class: 'empty ios-setup' },
      h('div', { class: 'ios-setup-t', title: detail }, t('iOS 组件还没安装')),
      h('button', { class: 'linkbtn', type: 'button', onclick: () => iosSetup(hst) }, t('安装 iOS 组件')))];
  }
  if (st.error) {
    return [h('div', { class: 'empty ios-err' },
      h('span', { title: st.error }, st.error),
      h('button', { class: 'linkbtn', type: 'button', onclick: () => iosRefreshHost(hst.id) }, t('重试')))];
  }
  return [];
}

// ---------------- 侧栏渲染 ----------------
function iosRenderSide() {
  // iOS 设备已合并到主设备列表（#lists），清空旧的独立容器并触发主侧栏重绘
  const box = iosBox();
  if (box && box.childNodes.length) box.replaceChildren();
  iosSideSig = '';
  if (typeof renderSide === 'function') renderSide();
}

/** 设备行：与 Android / 鸿蒙设备行视觉一致，带 iOS 标签 */
function iosDevRow(hst, d, showHostTag) {
  const stt = iosDevState(d);
  const open = iosViewers.has(hst.id + '|' + d.udid);
  const sub = [d.model || d.product_type || '', d.ios_version ? 'iOS ' + d.ios_version : '', d.connection === 'wifi' ? t('无线') : 'USB']
    .filter(Boolean).join(' · ');
  const tip = [iosDevName(d), sub, d.udid, stt.text].filter(Boolean).join('\n');
  return ctxMenu(h('div', {
    class: 'dev ios-dev' + (open ? ' open' : '') + (stt.blocked ? ' na' : ''),
    title: tip, 'data-udid': d.udid,
    onclick: () => iosOpen(hst, d),
  },
    h('span', { class: 'dot ' + stt.dot, title: stt.text }),
    h('div', { class: 't' }, h('b', {}, iosDevName(d))),
    d.connection === 'wifi' ? h('span', { class: 'wl', html: svg('wifi') }) : null,
    h('span', { class: 'meta-tag' }, 'iOS'),
    showHostTag && hst.remote ? h('span', { class: 'meta-tag host-tag', title: hst.name }, hst.name) : null,
    stt.blocked ? h('span', { class: 'st' }, stt.text) : null), () => iosDevItems(hst, d, open));
}

/** 设备右键菜单 */
function iosDevItems(hst, d, open) {
  const stt = iosDevState(d);
  return [
    open
      ? { icon: 'x', label: t('关闭投屏'), fn: () => iosCloseViewer(hst.id, d.udid) }
      : { icon: 'phone', label: t('打开投屏'), disabled: stt.blocked, fn: () => iosOpen(hst, d) },
    '-',
    // WebView2 没有 HEVC 解码时，这是看画面的正确入口（Chrome / Edge 有）
    ...(typeof window.__DB_CHROME !== 'undefined' && window.__DB_CHROME
      ? [{ icon: 'link', label: t('在浏览器中打开'), fn: () => iosOpenInBrowser(hst, d) }, '-']
      : []),
    { icon: 'copy', label: t('复制 UDID'), fn: () => copyText(d.udid) },
    { icon: 'wifi', label: t('Wi-Fi 配对…'), fn: () => iosPairWifi(hst, d) },
    '-',
    { icon: 'alert', label: t('查看帮助…'), fn: () => iosHelp() },
  ];
}

// ---------------- 侧栏动作 ----------------
/** 安装 / 修复边车 venv */
async function iosSetup(hst) {
  const tt = toast(t('正在安装 iOS 组件…'), { sticky: true });
  try {
    const r = await api('/api/ios/setup' + iosPeerQs(hst.id), { method: 'POST', body: '{}' });
    if (r && r.error) throw new Error(r.error);
    if (r && r.progress) tt.set(t('已经有一个安装任务在进行'), 'warn');
    else tt.set(t('iOS 组件安装完成'), 'ok');
  } catch (e) {
    tt.set(t('安装失败：') + e.message, 'bad');
  }
  tt.close(5000);
  iosRefresh();
}

/** 一次性写入 Wi-Fi 配对记录（需要 USB 在线） */
async function iosPairWifi(hst, d) {
  const name = iosDevName(d);
  const ok = await confirmDialog(t('Wi-Fi 配对'),
    t('把「{0}」的配对记录写到本机吗？需要保持 USB 连接。', name), t('配对'));
  if (!ok) return;
  const tt = toast(t('正在配对…'), { sticky: true });
  try {
    const r = await api('/api/ios/pair-wifi' + iosPeerQs(hst.id), { method: 'POST', body: JSON.stringify({ udid: d.udid }) });
    if (r && r.paired) tt.set(t('Wi-Fi 配对已写入'), 'ok');
    else tt.set(t('配对没有完成'), 'bad');
  } catch (e) {
    tt.set(t('配对失败：') + e.message, 'bad');
  }
  tt.close(5000);
  iosRefresh();
}

/** 帮助：iOS 接入 90% 的失败都在这里 */
function iosHelp() {
  const line = (txt) => h('div', { class: 'ios-help-l' }, txt);
  const dlg = dialog({
    title: t('iOS 投屏需要'),
    desc: t('iPhone 或 iPad 投屏依赖几项系统设置，缺一项都会失败：'),
    body: [h('div', { class: 'ios-help' },
      line(t('1. 用数据线连接电脑，在手机上点“信任此电脑”')),
      line(t('2. 设置 → 隐私与安全性 → 开发者模式：打开并重启手机（iOS 16 及以上）')),
      line(t('3. iOS 17.4 及以上才能用 Wi-Fi 无线投屏')),
      line(t('4. Linux 上需要先装好 usbmuxd 守护进程')))],
    actions: [
      h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('关闭')),
    ],
  });
  return dlg;
}

/** placeholder 与 viewing：Android 与 iOS 面板一起算 */
function iosSyncPlaceholder() {
  const ph = $('#placeholder');
  if (!ph) return;
  let android = 0;
  try { android = viewers.size; } catch (e) { /* devices.js 还没跑 */ }
  const n = iosViewers.size + android;
  ph.style.display = n ? 'none' : '';
  if (!n) document.body.classList.remove('viewing');
}

/** 打开一台 iPhone 的投屏 */
function iosOpen(hst, dev) {
  if (dev && dev.paired === false) {
    toast(t('这台 iPhone 还没信任本机：解锁手机，点“信任”'), { ms: 6000, kind: 'warn' });
    return null;
  }
  if (dev && dev.developer_mode === false) {
    toast(t('需要打开开发者模式：设置 → 隐私与安全性 → 开发者模式'), { ms: 6000, kind: 'warn' });
    return null;
  }
  const key = hst.id + '|' + dev.udid;
  const existing = iosViewers.get(key);
  if (existing) {
    existing.root.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
    return existing;
  }
  if (!window.VideoDecoder) {
    if (typeof showNotice === 'function') showNotice();
    toast(t('当前浏览器不支持视频解码，iOS 投屏需要 HEVC'));
    return null;
  }
  const v = new IosViewer(hst, dev);
  iosViewers.set(key, v);
  const grid = $('#grid');
  if (grid) grid.append(v.root);
  iosSyncPlaceholder();
  iosRenderSide();
  v.fit();
  if (isMobile()) document.body.classList.add('viewing');
  return v;
}

/** 关闭某一台设备的投屏 */
function iosCloseViewer(hostId, udid) {
  const v = iosViewers.get(hostId + '|' + udid);
  if (v) v.close();
}

/** 全部关闭（window.IosApp / window.iosStopAll） */
function iosStopAll() {
  for (const v of [...iosViewers.values()]) v.close();
}

/** 窗口失焦 / 页面隐藏时把按下的键全松掉 */
function iosReleaseKeys() {
  for (const v of iosViewers.values()) v.releaseAllKeys();
}
addEventListener('blur', iosReleaseKeys);
document.addEventListener('visibilitychange', () => { if (document.hidden) iosReleaseKeys(); });
// 窗口大小变化：每块面板自己 fit
addEventListener('resize', () => { for (const v of iosViewers.values()) v.fit(); });
document.addEventListener('fullscreenchange', () => { for (const v of iosViewers.values()) v.fit(); });

// ---------------- 投屏面板 ----------------
class IosViewer {
  constructor(hst, dev) {
    this.hostId = hst.id;
    this.hostName = hst.local ? '' : (hst.name || hst.id);
    this.dev = dev;
    this.udid = dev.udid;
    this.key = hst.id + '|' + dev.udid;
    this.vid = iosVid();
    this.transport = dev.connection === 'wifi' ? 'wifi' : 'auto';
    this.deviceName = iosDevName(dev);
    this.vw = 0; this.vh = 0; this.frames = 0; this.bytes = 0; this.ts = 0;
    this.autoRotation = 0; this.manualRotation = 0;
    this.dispW = 0; this.dispH = 0;
    this.needKey = true; this.lastKeyReq = 0;
    this.fails = 0; this.closed = false; this.gotFrame = false;
    this.fatal = false;
    this.decoder = null; this.decoderReady = false;
    this.pendingFrame = null; this.raf = 0;
    this.pressed = new Set(); this.pointers = new Map(); this.moves = new Map();
    this.edge = null; this.moveRaf = 0; this.busyAt = 0;
    this.recording = false; this.recFinishing = false;
    this.recorder = null; this.recStream = null; this.recId = null; this.recExt = 'webm';
    this.recQueue = Promise.resolve(); this.recSeq = 0; this.recTimer = null; this.recStart = 0;
    this.build();
    this.bindInput();
    this.connect();
    this.statTimer = setInterval(() => this.updateStat(), 1000);
  }

  build() {
    this.dot = h('span', { class: 'dot warn' });
    this.nameEl = h('span', { class: 'name' }, iosDevName(this.dev));
    this.subEl = h('span', { class: 'sub' }, this.hostName);
    this.statEl = h('span', { class: 'fps' });
    this.recEl = h('span', { class: 'rec', hidden: true });
    this.eyeNum = h('span', {}, '');
    this.eyeEl = h('span', { class: 'vwatch', hidden: true }, h('span', { class: 'ico', html: svg('eye') }), this.eyeNum);
    this.ctlBar = h('div', { class: 'ctlbar', hidden: true });
    this.overlay = h('div', { class: 'overlay' });
    this.canvas = h('canvas', { width: '360', height: '760' });
    this.c2d = this.canvas.getContext('2d', { alpha: false, desynchronized: true });
    this.recBtn = ib('record', t('录屏'), () => this.toggleRecord());
    this.logBtn = ib('logs', t('日志'), () => this.toggleLog());
    this.filesBtn = ib('folder', t('文件'), () => this.toggleFiles());
    this.perfBtn = ib('activity', t('性能数据'), () => this.togglePerf());
    this.perfEl = h('div', { class: 'perf', hidden: true });
    this.perfOn = false;
    this.perfTimer = 0;
    this.perfHist = [];
    this.filesPanel = null;
    this.lastFps = 0;
    const key = (name) => () => this.pressButton(name);
    this.nav = h('div', { class: 'nav' },
      ib('back', t('返回'), () => this.swipeBack()),
      ib('home', t('主页'), () => this.pressHome(1)),
      ib('recent', t('最近任务'), () => this.pressHome(2)));
    // 根节点：class 按约定为 stage ios-stage，由 #grid 排版；fit 自己算，不走 fitAllViewers
    // 结构：vhead / ios-body（= ios-main + 右侧的日志/文件面板）
    this.main = h('div', { class: 'ios-main' },
      h('div', { class: 'ios-col' },
        h('div', { class: 'screen' }, this.canvas, this.perfEl, this.ctlBar, this.overlay),
        this.nav),
      h('div', { class: 'vtools' },
        ib('power', t('锁屏'), key('lock')),
        ib('volUp', t('音量 +'), key('volume-up')),
        ib('volDown', t('音量 −'), key('volume-down')),
        ib('headphones', t('静音'), key('mute')),
        ib('rotate', t('旋转'), () => this.rotateDisplay()),
        h('div', { class: 'sep' }),
        ib('camera', t('截图'), () => this.screenshot()),
        this.recBtn,
        ib('refresh', t('恢复画面'), () => this.requestKey(true)),
        h('div', { class: 'sep' }),
        this.logBtn,
        this.filesBtn,
        this.perfBtn));
    this.body = h('div', { class: 'ios-body' }, this.main);
    this.root = h('div', { class: 'stage ios-stage', tabindex: '-1' },
      h('div', { class: 'vhead' }, this.dot, this.nameEl, this.recEl, this.subEl, this.statEl, this.eyeEl,
        ib('max', t('全屏'), () => this.fullscreen()),
        ib('x', t('关闭'), () => this.close())),
      this.body);
    this.showOverlay(t('正在连接…'), { spin: true });
  }

  // ---- 连接 ----
  wsUrl() {
    const p = new URLSearchParams({
      serial: this.udid, peer: this.hostId, vid: this.vid, who: iosWho(), transport: this.transport,
      lang: typeof LANG !== 'undefined' ? LANG : 'en',
    });
    return withToken((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws/ios/stream?' + p);
  }

  connect() {
    if (this.closed) return;
    this.decoderReady = false;
    this.setDot('warn');
    this.showOverlay(this.lastError || t('正在连接…'), { spin: true });
    const ws = this.ws = new WebSocket(this.wsUrl());
    ws.binaryType = 'arraybuffer';
    ws.onmessage = (e) => {
      if (this.ws !== ws) return;
      if (typeof e.data === 'string') {
        let m = null;
        try { m = JSON.parse(e.data); } catch (err) { return; }
        if (m && typeof m === 'object') this.onText(m);
      } else {
        this.onBinary(e.data);
      }
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.onLost();
    };
    ws.onerror = () => {};
  }

  /** 断开后按 1/2/4/8 秒退避重连；vid 保持不变。需要用户动手的错误不自动重试。 */
  onLost() {
    if (this.closed) return;
    this.closeDecoder();
    this.releaseAllKeys();
    if (!this.gotFrame) this.fails++;
    const why = this.lastError || t('连接已断开');
    this.setDot('bad');
    clearTimeout(this.retryTimer);
    if (this.fatal) {
      this.showOverlay(why, { retry: true });
      return;
    }
    const delay = Math.min(1000 * Math.pow(2, Math.max(0, this.fails - 1)), 8000);
    this.showOverlay(why + '\n' + t('{0} 秒后重连…', Math.round(delay / 1000)), { spin: true, retry: true });
    this.retryTimer = setTimeout(() => { if (!this.closed) this.connect(); }, delay);
  }

  reconnect() {
    clearTimeout(this.retryTimer);
    this.fails = 0;
    this.fatal = false;
    this.teardown();
    this.connect();
  }

  teardown() {
    clearTimeout(this.retryTimer);
    if (this.ws) { const w = this.ws; this.ws = null; try { w.close(); } catch (e) {} }
    this.closeDecoder();
    this.ctlBar.hidden = true;
    this.eyeEl.hidden = true;
  }

  closeDecoder() {
    if (this.pendingFrame) { try { this.pendingFrame.close(); } catch (e) {} this.pendingFrame = null; }
    if (this.raf) { cancelAnimationFrame(this.raf); this.raf = 0; }
    if (this.decoder && this.decoder.state !== 'closed') { try { this.decoder.close(); } catch (e) {} }
    this.decoder = null;
    this.decoderReady = false;
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    clearInterval(this.statTimer);
    if (this.logPanel) { this.logPanel.destroy(); this.logPanel = null; }
    if (this.recording) this.stopRecord();
    this.releaseAllKeys();
    this.teardown();
    if (document.fullscreenElement === this.root) document.exitFullscreen().catch(() => {});
    this.togglePerf(false);
    this.toggleFiles(false);
    this.root.remove();
    iosViewers.delete(this.key);
    iosSyncPlaceholder();
    iosRenderSide();
  }

  /** 底部日志面板：和 Android 的 logcat 面板同一套样式，数据来自 /ws/ios/logs */
  toggleLog(on) {
    const want = on === undefined ? !this.logPanel : !!on;
    if (want === !!this.logPanel) return;
    if (want) {
      if (this.filesPanel) this.toggleFiles(false);
      this.logPanel = new IosLogPanel(this);
      this.body.append(this.logPanel.el);
      this.root.classList.add('with-log');
    } else {
      if (this.logPanel) {
        this.logPanel.destroy();
        this.logPanel.el.remove();
        this.logPanel = null;
      }
      if (!this.filesPanel) this.root.classList.remove('with-log');
    }
    this.logBtn.classList.toggle('on', !!this.logPanel);
    this.fit();
  }

  /** 文件管理面板：通过 AFC / HouseArrest 浏览媒体目录和应用沙盒 */
  toggleFiles(on) {
    const want = on === undefined ? !this.filesPanel : !!on;
    if (want === !!this.filesPanel) return;
    if (want) {
      if (this.logPanel) this.toggleLog(false);
      this.filesPanel = new IosFilesPanel(this);
      this.body.append(this.filesPanel.el);
      this.root.classList.add('with-log');
    } else {
      if (this.filesPanel) {
        this.filesPanel.el.remove();
        this.filesPanel = null;
      }
      if (!this.logPanel) this.root.classList.remove('with-log');
    }
    this.filesBtn.classList.toggle('on', !!this.filesPanel);
    this.fit();
  }

  /** 性能数据浮层（和安卓一样复用 .perf 样式，通过 DVT Sysmontap 实时采样） */
  togglePerf(on) {
    const want = on === undefined ? !this.perfOn : !!on;
    if (want === this.perfOn) return;
    this.perfOn = want;
    this.perfBtn.classList.toggle('on', want);
    this.perfEl.hidden = !want;
    if (this.perfTimer) { clearInterval(this.perfTimer); this.perfTimer = 0; }
    if (want) {
      this.perfHist = [];
      this.perfEl.replaceChildren(h('div', { class: 'pk' }, t('正在采样性能数据…')));
      this.pollPerf();
      this.perfTimer = setInterval(() => this.pollPerf(), 2000);
    }
  }

  async pollPerf() {
    if (!this.perfOn || this.closed || this._perfBusy) return;
    this._perfBusy = true;
    try {
      const r = await api('/api/ios/perf' + iosPeerQs(this.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.udid }),
      });
      if (!this.perfOn || this.closed) return;
      const fps = this.lastFps || 0;
      const hist = this.perfHist;
      hist.push(fps);
      if (hist.length > 40) hist.shift();
      const n = (v) => (v == null ? '–' : (v < 10 && v % 1 ? v.toFixed(1) : Math.round(v)));
      const row = (k, v, cls) => h('div', { class: 'pr' + (cls ? ' ' + cls : '') }, h('span', { class: 'pl' }, k), h('span', {}, v));
      const pair = (a, b) => [a, b].filter(Boolean).join(' · ') || '–';
      let spark = null;
      if (hist.length > 1) {
        const max = Math.max(60, ...hist), w = 60, ht = 14, step = w / 39;
        const pts = hist.map((v, i) => (w - (hist.length - 1 - i) * step).toFixed(1) + ',' + (ht - 1 - v / max * (ht - 2)).toFixed(1)).join(' ');
        spark = h('span', { html: `<svg viewBox="0 0 ${w} ${ht}" fill="none" stroke="#7aa7ff" stroke-width="1.2" stroke-linejoin="round"><polyline points="${pts}"/></svg>` }).firstChild;
      }
      const app = (r && r.app) ? (r.app + (r.pid ? ' #' + r.pid : '')) : 'iOS';
      const appCpu = r && typeof r.cpu === 'number' ? t('应用') + ' ' + n(r.cpu) + '%' : '';
      const sysCpu = r && typeof r.sys_cpu === 'number' ? t('整机') + ' ' + n(r.sys_cpu) + '%' : '';
      const mem = r && typeof r.mem_mb === 'number' ? t('应用') + ' ' + Math.round(r.mem_mb) + ' MB' : '–';
      const battTemp = r && typeof r.batt_temp === 'number' ? r.batt_temp : null;
      const tempTxt = battTemp != null ? t('电池') + ' ' + battTemp.toFixed(1) + '°C' : '–';
      const tempCls = battTemp != null && battTemp >= 55 ? 'bad' : battTemp != null && battTemp >= 45 ? 'warn' : '';
      const batt = r && r.level != null ? r.level + '%' + (r.charging ? ' · ' + t('充电中') : '') : '–';
      const battCls = r && r.level != null && r.level <= 15 && !r.charging ? 'warn' : '';
      this.perfEl.replaceChildren(
        h('div', { class: 'pk' }, app),
        h('div', { class: 'pr' }, h('span', { class: 'pl' }, 'FPS'), h('b', {}, n(fps)), spark),
        row('CPU', pair(appCpu, sysCpu)),
        row(t('内存'), mem),
        row(t('温度'), tempTxt, tempCls),
        row(t('电量'), batt, battCls),
      );
    } catch (e) {
      if (this.perfOn && !this.closed) {
        this.perfEl.replaceChildren(h('div', { class: 'pk err' }, t('性能采样失败：') + (e && e.message ? e.message : e)));
      }
    } finally {
      this._perfBusy = false;
    }
  }

  fullscreen() {
    if (document.fullscreenElement) document.exitFullscreen();
    else if (this.root.requestFullscreen) this.root.requestFullscreen().catch(() => {});
  }

  // ---- 文本帧 ----
  onText(m) {
    switch (m.type) {
      case 'status':
        if (!this.gotFrame) this.showOverlay(m.msg || '', { spin: true });
        break;
      case 'codec':
        this.onCodec(m);
        break;
      case 'meta':
        if (m.device_name) {
          this.deviceName = m.device_name;
          this.nameEl.textContent = m.device_name;
        }
        if (!this.gotFrame) this.showOverlay(t('等待画面…'), { spin: true });
        break;
      case 'rotation':
        this.onRotation(m && m.rotation);
        break;
      case 'viewers':
        this.onViewers(m);
        break;
      case 'busy':
        this.onBusy(m);
        break;
      case 'error':
        this.lastError = m.msg || t('出现错误');
        // 需要用户动手的（解锁手机 / 点信任 / 装组件）：不要自动重连，否则每秒重试一次，
        // 既会让手机反复弹配对框，也让界面一直停在"正在连接"。
        this.fatal = IOS_FATAL.has(m.code);
        this.setDot('bad');
        this.showOverlay(this.lastError, { retry: true });
        break;
      default:
        break;
    }
  }

  /** 谁在看、谁在操作 */
  onViewers(m) {
    if (m.you) this.vid = m.you;
    const list = Array.isArray(m.list) ? m.list : [];
    const nm = (x) => (x && x.name) || '?';
    this.eyeNum.textContent = String(list.length);
    this.eyeEl.hidden = list.length < 2;
    this.eyeEl.title = list.filter((x) => x && x.id !== this.vid).map(nm).join('\n');
    const ctl = m.controller && m.controller !== this.vid ? (m.controller_name || '?') : null;
    clearTimeout(this.ctlTimer);
    this.ctlBar.hidden = !ctl;
    if (ctl) this.ctlBar.textContent = t('{0} 正在操作', ctl);
  }

  /** 别人正在操作，这条输入被丢弃：同一面板 3 秒内最多提示一次 */
  onBusy(m) {
    const now = Date.now();
    const by = (m && m.by) || '?';
    this.ctlBar.textContent = t('{0} 正在操作', by);
    this.ctlBar.hidden = false;
    clearTimeout(this.ctlTimer);
    this.ctlTimer = setTimeout(() => { this.ctlBar.hidden = true; }, 6000);
    if (now - this.busyAt < 3000) return;
    this.busyAt = now;
    toast(t('{0} 正在操作', by), { ms: 2000 });
  }

  rotationDeg() {
    return ((this.autoRotation + this.manualRotation) % 360 + 360) % 360;
  }

  onRotation(deg) {
    const next = ((Number(deg) || 0) % 360 + 360) % 360;
    if (next === this.autoRotation && this.manualRotation === 0) return;
    this.autoRotation = next;
    this.manualRotation = 0;
    this.applyRotationSize();
  }

  /** 手动旋转画面 90°（顺时针），适配部分锁横屏游戏未上报系统旋转事件的场景 */
  rotateDisplay() {
    this.manualRotation = (this.manualRotation + 90) % 360;
    this.applyRotationSize();
  }

  applyRotationSize() {
    if (!this.crop) return;
    const rot = this.rotationDeg();
    const swapped = rot === 90 || rot === 270;
    const outW = swapped ? this.crop.h : this.crop.w;
    const outH = swapped ? this.crop.w : this.crop.h;
    if (this.canvas.width !== outW || this.canvas.height !== outH) {
      this.canvas.width = outW;
      this.canvas.height = outH;
      this.vw = outW; this.vh = outH;
      this.fit();
    }
  }

  // ---- 解码 ----
  async onCodec(info) {
    if (info && info.rotation !== undefined) {
      this.autoRotation = ((Number(info.rotation) || 0) % 360 + 360) % 360;
    }
    if (info && info.display_w > 0 && info.display_h > 0) {
      this.dispW = Number(info.display_w);
      this.dispH = Number(info.display_h);
    }
    const codec = String((info && info.codec) || '').trim();
    if (!window.VideoDecoder) {
      this.fail(t('当前浏览器不支持视频解码，iOS 投屏需要 HEVC'));
      return;
    }
    let description;
    const rawDesc = String((info && info.description) || '');
    if (rawDesc) {
      try {
        description = Uint8Array.from(atob(rawDesc), (c) => c.charCodeAt(0));
      } catch (e) {
        this.fail(t('画面参数无效：codec 描述解析失败'));
        return;
      }
    }
    // HEVC 有两种等价写法：hev1（参数集随流）与 hvc1（参数集在 description 里）。
    // iPhone 走的是 hvcC 带外参数集，某些解码器只认 hvc1；两种都试一遍再判定不支持。
    const candidates = [codec];
    const alt = /^hev1/i.test(codec) ? codec.replace(/^hev1/i, 'hvc1')
      : /^hvc1/i.test(codec) ? codec.replace(/^hvc1/i, 'hev1') : '';
    if (alt && alt !== codec) candidates.push(alt);

    let chosen = codec;
    if (typeof VideoDecoder.isConfigSupported === 'function') {
      let supported = false;
      for (const c of candidates) {
        let ok = false;
        try {
          const testCfg = description ? { codec: c, description, optimizeForLatency: true } : { codec: c, optimizeForLatency: true };
          const r = await VideoDecoder.isConfigSupported(testCfg);
          ok = !!(r && r.supported);
        } catch (e) {
          ok = false;
        }
        if (ok) { chosen = c; supported = true; break; }
      }
      if (!supported) {
        // Windows 上的 Chromium / WebView2 解 HEVC 靠系统编解码包，缺了它任何写法都不行
        const isWin = /Windows/i.test(navigator.userAgent);
        const detail = candidates.join(' / ');
        // 桌面版的窗口是 WebView2，它这一侧没有 HEVC 解码（同机的 Chrome 有）：改用浏览器打开
        const inShell = typeof window.__DB_CHROME !== 'undefined' && !!window.__DB_CHROME;
        if (inShell) {
          const openNow = () => iosOpenInBrowser({ id: this.hostId, name: this.hostName, local: this.hostId === 'local' }, this.dev);
          this.fail(
            t('应用内窗口（WebView2）不能解码 HEVC（{0}）。点“在浏览器中打开”，用 Chrome / Edge 看这台 iPhone；也可以在系统里装一次“HEVC 视频扩展”。', detail),
            { label: t('在浏览器中打开'), onclick: openNow },
          );
          // 应用内窗口永远解不了 HEVC：第一次就直接用浏览器打开，免得用户对着提示干等
          if (!iosAutoBrowser.has(this.udid)) {
            iosAutoBrowser.add(this.udid);
            toast(t('这个窗口用的是 WebView2，不支持 HEVC，已改用浏览器打开…'), { ms: 6000 });
            setTimeout(openNow, 250);
          }
          return;
        }
        this.fail(isWin
          ? t('这台电脑缺少 HEVC 解码器（{0}）。Windows 需要先安装“HEVC 视频扩展”：打开 Microsoft Store 搜索 HEVC，或用“设置 → 应用 → 可选功能”安装，然后点重试。', detail)
          : t('这个浏览器不能解码 {0}：iOS 投屏需要 HEVC，请用 Safari 17+ 或支持 HEVC 的 Chrome / Edge（Linux 上的 Chromium 往往没有 HEVC 解码器）', detail),
        isWin ? { label: t('打开 Microsoft Store'), href: 'https://apps.microsoft.com/search?query=HEVC' } : null);
        return;
      }
    }
    const cfg = description ? { codec: chosen, description, optimizeForLatency: true } : { codec: chosen, optimizeForLatency: true };
    this.closeDecoder();
    this.ts = 0;
    try {
      this.decoder = new VideoDecoder({
        output: (f) => this.onFrame(f),
        error: () => { this.decoderReady = false; this.needKey = true; this.requestKey(); },
      });
      this.decoder.configure(cfg);
      this.decoderReady = true;
      this.needKey = true;
      this.requestKey(true);
    } catch (e) {
      this.fail(t('无法初始化解码器：') + e.message);
    }
  }

  /** 画面彻底用不了：提示原因，别让用户对着黑屏等 */
  fail(msg, action) {
    this.lastError = msg;
    this.setDot('bad');
    this.showOverlay(msg, { retry: true, action });
    toast(msg, { kind: 'bad', ms: 8000 });
  }

  requestKey(force) {
    const now = performance.now();
    if (!force && now - this.lastKeyReq < 1000) return;
    this.lastKeyReq = now;
    this.send({ t: 'reset_video' });
  }

  /** 二进制帧：[flags u8][pts u64 BE][payload] */
  onBinary(buf) {
    if (!buf || buf.byteLength < 10) return;
    this.bytes += buf.byteLength;
    const flags = new Uint8Array(buf, 0, 1)[0];
    if (flags & 4) return;              // 音频：本期忽略
    if (flags & 1) return;              // 配置包：本期不发
    if (!this.decoderReady || !this.decoder) return;
    const key = !!(flags & 2);
    if (this.needKey && !key) { this.requestKey(); return; }
    if (!key && this.decoder.decodeQueueSize > 8) { this.needKey = true; this.requestKey(); return; }
    this.needKey = false;
    this.ts += IOS_FRAME_US;
    const data = new Uint8Array(buf, 9);
    try {
      this.decoder.decode(new EncodedVideoChunk({ type: key ? 'key' : 'delta', timestamp: this.ts, data }));
    } catch (e) {
      this.needKey = true;
      this.requestKey();
    }
  }

  /**
   * 找出这一帧里"真正的画面"区域（裁掉编码补齐的黑边）。
   *
   * 做法：把帧缩到 ~96px 画到离屏画布上，从四条边往里数全黑的像素。只有边缘真的黑、
   * 且不超过 3% 时才裁——避免把深色的界面（纯黑主题、全屏图片）当成黑边切掉。
   */
  contentRect(f, w, h) {
    const full = { x: 0, y: 0, w, h };
    // 1) 优先用设备真实物理分辨率（/codec 的 display_w × display_h）精确裁掉编码器宏块补齐边
    if (this.dispW > 0 && this.dispH > 0) {
      // 视频帧始终是物理竖屏方向，把 display 宽高也对齐到同方向
      const dw = (w <= h) ? Math.min(this.dispW, this.dispH) : Math.max(this.dispW, this.dispH);
      const dh = (w <= h) ? Math.max(this.dispW, this.dispH) : Math.min(this.dispW, this.dispH);
      // 1:1 原始分辨率（常见：宏块补齐 1~64 像素在右侧/底部）
      if (w >= dw && h >= dh && (w - dw) <= 64 && (h - dh) <= 64) {
        return { x: 0, y: 0, w: dw, h: dh };
      }
      // 等比缩放后的分辨率：按真实宽高比去掉多出来的补齐边
      const targetW = Math.floor(h * dw / dh);
      const targetH = Math.floor(w * dh / dw);
      if (targetW < w && (w - targetW) <= Math.max(32, Math.round(w * 0.05))) {
        return { x: 0, y: 0, w: targetW, h };
      }
      if (targetH < h && (h - targetH) <= Math.max(32, Math.round(h * 0.05))) {
        return { x: 0, y: 0, w, h: targetH };
      }
    }
    // 2) 兜底：像素级黑边检测（放宽阈值并容忍少量 H.264 压缩噪点）
    try {
      if (!this.probe) {
        this.probe = document.createElement('canvas');
        this.probeCtx = this.probe.getContext('2d', { willReadFrequently: true });
      }
      if (this.probe.width !== w || this.probe.height !== h) {
        this.probe.width = w;
        this.probe.height = h;
      }
      this.probeCtx.drawImage(f, 0, 0, w, h);
      const d = this.probeCtx.getImageData(0, 0, w, h).data;
      const dark = (x, y) => {
        const i = (y * w + x) * 4;
        return d[i] + d[i + 1] + d[i + 2] < 48;
      };
      const colDark = (x) => {
        let bad = 0, total = 0;
        for (let y = 0; y < h; y += 2) { total++; if (!dark(x, y)) bad++; }
        return bad <= total * 0.02;
      };
      const rowDark = (y) => {
        let bad = 0, total = 0;
        for (let x = 0; x < w; x += 2) { total++; if (!dark(x, y)) bad++; }
        return bad <= total * 0.02;
      };
      let left = 0, right = 0, top = 0, bottom = 0;
      const maxX = Math.round(w * 0.04);
      const maxY = Math.round(h * 0.04);
      while (left < maxX && colDark(left)) left++;
      while (right < maxX && colDark(w - 1 - right)) right++;
      while (top < maxY && rowDark(top)) top++;
      while (bottom < maxY && rowDark(h - 1 - bottom)) bottom++;
      if (!left && !right && !top && !bottom) return full;
      const cw = w - left - right;
      const ch = h - top - bottom;
      if (cw < 8 || ch < 8) return full;
      return { x: left, y: top, w: cw, h: ch };
    } catch (e) {
      return full;
    }
  }

  /** 只留最新一帧，rAF 里画一次 */
  onFrame(frame) {
    if (this.pendingFrame) { try { this.pendingFrame.close(); } catch (e) {} }
    this.pendingFrame = frame;
    if (!this.raf) this.raf = requestAnimationFrame(() => this.draw());
  }

  draw() {
    this.raf = 0;
    const f = this.pendingFrame;
    if (!f) return;
    this.pendingFrame = null;
    const w = f.displayWidth, ht = f.displayHeight;
    // 编码器会把画面补齐到宏块边界（iPhone 15：屏幕 1179×2556，帧却是 1184×2576），
    // 补出来的边就是右侧/底部的黑条。这里先估一次"真正的画面区域"，再按它建画布。
    if (w && ht) {
      if (!this.crop || this.cropW !== w || this.cropH !== ht) {
        this.crop = this.contentRect(f, w, ht);
        this.cropW = w;
        this.cropH = ht;
      }
      const c = this.crop;
      const rot = this.rotationDeg();
      const swapped = rot === 90 || rot === 270;
      const outW = swapped ? c.h : c.w;
      const outH = swapped ? c.w : c.h;
      if (this.canvas.width !== outW || this.canvas.height !== outH) {
        this.canvas.width = outW;
        this.canvas.height = outH;
        this.vw = outW; this.vh = outH;
        this.fit();
      }
      try {
        if (rot === 0) {
          this.c2d.drawImage(f, c.x, c.y, c.w, c.h, 0, 0, outW, outH);
        } else {
          this.c2d.save();
          if (rot === 90) {
            this.c2d.translate(outW, 0);
            this.c2d.rotate(Math.PI / 2);
          } else if (rot === 180) {
            this.c2d.translate(outW, outH);
            this.c2d.rotate(Math.PI);
          } else if (rot === 270) {
            this.c2d.translate(0, outH);
            this.c2d.rotate(-Math.PI / 2);
          }
          this.c2d.drawImage(f, c.x, c.y, c.w, c.h, 0, 0, c.w, c.h);
          this.c2d.restore();
        }
      } catch (e) { /* 尺寸刚变 */ }
    }
    f.close();
    this.frames++;
    if (!this.gotFrame) {
      this.gotFrame = true;
      this.fails = 0;
      this.setDot('ok');
    }
    // 重连后 overlay 里还留着「正在重连…」，第一帧到了就收起来
    this.overlay.classList.add('hide');
  }

  updateStat() {
    if (!this.gotFrame) { this.statEl.textContent = ''; return; }
    this.lastFps = this.frames;
    this.statEl.textContent = this.frames + ' fps';
    this.statEl.title = this.vw + '×' + this.vh + ' · ' + (this.bytes * 8 / 1e6).toFixed(1) + ' Mbps';
    this.frames = 0;
    this.bytes = 0;
  }

  // ---- 布局（与安卓 Viewer.fit() 保持一致） ----
  fit() {
    // 还没收到画面时按 iPhone 的常见比例先摆好，不然日志面板会把整个宽度吃掉
    const vw = this.vw || 360;
    const vh = this.vh || 760;
    const main = $('main');
    const availW = Math.max(240, (main ? main.clientWidth : innerWidth) - 32);
    const sb = document.body.classList.contains('has-sb') ? 24 : 0;
    const tb = typeof hasTitlebar === 'function' && hasTitlebar() ? 36 : 0;
    const bar = $('#stageBar');
    const barH = bar && !bar.hidden ? bar.offsetHeight + 8 : 0;
    const fullH = Math.max(180, innerHeight - 150 - sb - tb - barH);
    if (isMobile()) {
      this.root.style.width = '';
      this.canvas.style.width = '100%';
      this.canvas.style.height = 'auto';
      this.canvas.style.maxHeight = Math.round(fullH) + 'px';
      return;
    }
    const chromeW = 46;
    const scale = typeof stageScale === 'function' ? stageScale() / 100 : 1;
    const maxH = Math.round(fullH * scale);
    let w = Math.floor(Math.min(maxH * vw / vh, availW - chromeW));
    w = Math.max(160, w);
    const ch = Math.round(w * vh / vw);
    this.canvas.style.width = w + 'px';
    this.canvas.style.height = ch + 'px';
    this.root.style.setProperty('--ios-body-h', (ch + 36) + 'px');
    const dock = this.logPanel || this.filesPanel;
    if (!dock) {
      this.root.style.width = '';
      return;
    }
    // 参考安卓 Viewer.fit()：右侧面板自动适配剩余宽度（320px ~ 900px）
    const side = availW - (w + chromeW);
    if (innerWidth > 720) {
      const lw = Math.round(Math.max(side >= 320 ? Math.min(side, 900) : 380, 320));
      dock.el.style.width = lw + 'px';
      this.root.style.width = Math.round(Math.min(availW, w + chromeW + lw)) + 'px';
    } else {
      dock.el.style.width = '';
      this.root.style.width = '';
    }
  }

  // ---- 消息 / 按键 ----
  setDot(c) { this.dot.className = 'dot ' + c; }

  showOverlay(text, opt) {
    opt = opt || {};
    this.overlay.replaceChildren(...[
      opt.spin ? h('div', { class: 'spin' }) : null,
      h('div', { class: 'ovtext' }, text),
      // 可点的一步：例如直接打开 Microsoft Store，或用系统浏览器打开投屏
      opt.action && (opt.action.href || opt.action.onclick)
        ? h('a', {
            class: 'btn',
            href: opt.action.href || '#',
            target: opt.action.href ? '_blank' : null,
            rel: opt.action.href ? 'noreferrer' : null,
            onclick: opt.action.onclick
              ? (e) => { e.preventDefault(); opt.action.onclick(); }
              : null,
          }, opt.action.label)
        : null,
      opt.retry ? h('button', { class: 'btn', type: 'button', onclick: () => this.reconnect() }, t('重新连接')) : null,
    ].filter(Boolean));
    this.overlay.classList.remove('hide');
  }

  send(obj) {
    if (this.ws && this.ws.readyState === 1) { try { this.ws.send(JSON.stringify(obj)); } catch (e) {} }
  }

  sendTouch(action, x, y, id) {
    this.send({ t: 'touch', action, x, y, id });
  }

  pressButton(name) {
    this.send({ t: 'button', name, state: 'press' });
  }

  /** Home：停顿后抬手 = 双击（多任务） */
  pressHome(times) {
    this.pressButton('home');
    if (times > 1) setTimeout(() => { if (!this.closed) this.pressButton('home'); }, 120);
  }

  /** 返回：模拟 iOS 左边缘右滑返回手势 */
  swipeBack() {
    const y = 16384;
    const pts = [0, 4000, 10000, 18000, 24000];
    this.send({ t: 'touch', action: 0, x: pts[0], y });
    pts.slice(1).forEach((x, idx) => {
      setTimeout(() => {
        if (this.closed) return;
        this.send({ t: 'touch', action: idx === pts.length - 2 ? 1 : 2, x, y });
      }, (idx + 1) * 18);
    });
  }

  // ---- 输入 ----
  /** 画面坐标 → 0–65535（iOS HID 物理竖屏坐标），自动逆向抵消横屏/旋转角度 */
  norm(e) {
    const r = this.canvas.getBoundingClientRect();
    const w = r.width || 1, ht = r.height || 1;
    const u = Math.max(0, Math.min(1, (e.clientX - r.left) / w));
    const v = Math.max(0, Math.min(1, (e.clientY - r.top) / ht));
    const rot = this.rotationDeg();
    let px = u, py = v;
    if (rot === 90) { px = v; py = 1 - u; }
    else if (rot === 180) { px = 1 - u; py = 1 - v; }
    else if (rot === 270) { px = 1 - v; py = u; }
    return {
      x: Math.max(0, Math.min(65535, Math.round(px * 65535))),
      y: Math.max(0, Math.min(65535, Math.round(py * 65535))),
    };
  }

  flushMoves() {
    this.moveRaf = 0;
    if (!this.moves.size) return;
    const list = [];
    this.moves.forEach((ev, id) => list.push([id, ev]));
    this.moves.clear();
    for (const pair of list) {
      const id = pair[0], ev = pair[1];
      if (!this.pointers.has(id)) continue;
      const p = this.norm(ev);
      if (this.edge && this.edge.id === id) {
        // 边缘拖动：本地判断，先不发触控
        if (this.edge.start.y - p.y > IOS_HOME_SWIPE) this.edge.armed = true;
        if (Math.abs(p.y - this.edge.lastY) > 600) {
          this.edge.lastMoveAt = performance.now();
          this.edge.lastY = p.y;
        }
        continue;
      }
      this.sendTouch(2, p.x, p.y, id);
    }
  }

  bindInput() {
    const c = this.canvas;
    const pidOf = (e) => (e.pointerType === 'mouse' ? -2 : e.pointerId);

    c.addEventListener('pointerdown', (e) => {
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      e.preventDefault();
      try { this.root.focus({ preventScroll: true }); } catch (err) { this.root.focus(); }
      try { c.setPointerCapture(e.pointerId); } catch (err) {}
      const id = pidOf(e);
      const raw = this.norm(e);
      const snapped = iosSnapPoint(raw);
      this.pointers.set(id, true);
      // 底部边缘：可能是 Home 手势，先本地攒着，一个字节都不发
      if (raw.y >= 65535 - IOS_EDGE) {
        this.edge = { id, start: snapped, armed: false, lastMoveAt: performance.now(), lastY: snapped.y };
        return;
      }
      this.sendTouch(0, snapped.x, snapped.y, id);
    });

    c.addEventListener('pointermove', (e) => {
      const id = pidOf(e);
      if (!this.pointers.has(id)) return;
      e.preventDefault();
      this.moves.set(id, e);                       // 每个指针只留最后一个位置
      if (!this.moveRaf) this.moveRaf = requestAnimationFrame(() => this.flushMoves());
    });

    const up = (e) => {
      const id = pidOf(e);
      if (!this.pointers.has(id)) return;
      e.preventDefault();
      this.flushMoves();
      this.pointers.delete(id);
      if (this.edge && this.edge.id === id) {
        const sw = this.edge;
        this.edge = null;
        if (sw.armed) {
          this.pressHome(performance.now() - sw.lastMoveAt > IOS_SWITCHER_MS ? 2 : 1);
        } else {
          // 没滑够：当成点一下 Home 条
          this.sendTouch(0, sw.start.x, sw.start.y, id);
          this.sendTouch(1, sw.start.x, sw.start.y, id);
        }
        return;
      }
      const p = this.norm(e);
      this.sendTouch(1, p.x, p.y, id);
    };
    c.addEventListener('pointerup', up);
    c.addEventListener('pointercancel', up);

    // iOS 没有滚轮：拦掉，避免页面跟着滚
    c.addEventListener('wheel', (e) => { e.preventDefault(); }, { passive: false });
    c.addEventListener('contextmenu', (e) => { e.preventDefault(); });

    this.root.addEventListener('keydown', (e) => this.onKeyDown(e));
    this.root.addEventListener('keyup', (e) => this.onKeyUp(e));
  }

  /** code → HID usage；Ctrl / ⌘ + A C V X Z 补上 ⌘，其余 Ctrl 组合留给浏览器 */
  onKeyDown(e) {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.target && e.target.tagName === 'BUTTON') return;      // 工具栏按钮的键盘操作
    if (iosInField(e.target)) return;                            // 输入框里不拦截
    const shortcut = e.ctrlKey || e.metaKey;
    if (shortcut && !IOS_CMD_KEYS.has(e.code)) return;
    const usage = IOS_HID[e.code];
    if (usage === undefined) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.repeat) return;
    let changed = false;
    if (shortcut && !this.pressed.has(IOS_CMD)) { this.pressed.add(IOS_CMD); changed = true; }
    if (!this.pressed.has(usage)) { this.pressed.add(usage); changed = true; }
    if (changed) this.sendKeys();
  }

  onKeyUp(e) {
    let changed = false;
    if (this.pressed.has(IOS_CMD) && !e.ctrlKey && !e.metaKey) { this.pressed.delete(IOS_CMD); changed = true; }
    const usage = IOS_HID[e.code];
    if (usage !== undefined && this.pressed.delete(usage)) changed = true;
    if (changed) {
      e.preventDefault();
      this.sendKeys();
    }
  }

  /** 每次按下集合变化就整份发过去（服务端按集合覆盖） */
  sendKeys() {
    this.send({ t: 'key', usages: [...this.pressed] });
  }

  releaseAllKeys() {
    if (!this.pressed.size) return;
    this.pressed.clear();
    this.send({ t: 'key', usages: [] });
  }

  // ---- 截图 / 录屏 ----
  /** 相册里的设备名：优先用 title bar 上显示的设备名 */
  mediaName() { return this.deviceName || iosDevName(this.dev); }

  screenshot() {
    if (!this.gotFrame) { toast(t('还没有画面，无法截图')); return; }
    this.canvas.toBlob((blob) => {
      if (!blob) return;
      const url = '/api/media/shot?device=' + encodeURIComponent(this.mediaName()) + iosPeerTail(this.hostId);
      api(url, { method: 'POST', headers: { 'content-type': 'image/png' }, body: blob }).then((item) => {
        if (typeof galleryHint === 'function') galleryHint(item, this.canvas, blob);
        else toast(t('已保存到相册'), { kind: 'ok' });
      }, (e) => toast(t('截图失败：') + e.message, { kind: 'bad', ms: 4000 }));
    }, 'image/png');
  }

  toggleRecord() {
    if (this.recording) this.stopRecord();
    else this.startRecord();
  }

  async startRecord() {
    if (!this.gotFrame || this.recording || this.recFinishing) return;
    if (!window.MediaRecorder || !this.canvas.captureStream) { toast(t('当前浏览器不支持录屏')); return; }
    let mime = null, ext = 'webm';
    const cands = [['video/webm;codecs=vp9', 'webm'], ['video/webm;codecs=vp8', 'webm'], ['video/webm', 'webm'], ['video/mp4', 'mp4']];
    for (const c of cands) if (MediaRecorder.isTypeSupported(c[0])) { mime = c[0]; ext = c[1]; break; }
    if (!mime) { toast(t('当前浏览器不支持录屏')); return; }

    let id = null;
    try {
      // 与 web/js/gallery.js / viewer.js 同一条链路：start → 逐片上传 → finish
      const r = await api('/api/media/rec/start?device=' + encodeURIComponent(this.mediaName()) + '&ext=' + ext + iosPeerTail(this.hostId),
        { method: 'POST', body: '{}' });
      id = r && r.id;
      if (!id) throw new Error(t('后端没有返回录屏编号'));
    } catch (e) {
      toast(t('录屏无法开始：') + e.message, { kind: 'bad', ms: 4000 });
      return;
    }

    this.recStream = this.canvas.captureStream(30);
    this.recId = id;
    this.recExt = ext;
    this.recQueue = Promise.resolve();
    this.recSeq = 0;
    this.recFailed = false;
    this.recFinishing = false;

    const rec = this.recorder = new MediaRecorder(this.recStream, { mimeType: mime });
    rec.ondataavailable = (e) => {
      if (!e.data || !e.data.size) return;
      const seq = this.recSeq++;
      this.recQueue = this.recQueue.then(() => this.uploadChunk(seq, e.data)).catch(() => {
        // 任一分块失败就停下，保存已经上传的部分
        if (!this.recFailed) {
          this.recFailed = true;
          this.stopRecord();
        }
      });
    };
    rec.onerror = () => this.abortRecord();
    rec.start(1000);

    this.recording = true;
    this.recBtn.classList.add('rec');
    this.recBtn.innerHTML = svg('stop');
    this.recBtn.title = t('停止录屏');
    this.recStart = Date.now();
    this.updateRecTimer();
    this.recTimer = setInterval(() => this.updateRecTimer(), 1000);
    toast(t('开始录屏'));
  }

  uploadChunk(seq, blob) {
    return api('/api/media/rec/' + encodeURIComponent(this.recId) + '?seq=' + seq + iosPeerTail(this.hostId), {
      method: 'POST', headers: { 'content-type': 'application/octet-stream' }, body: blob,
    });
  }

  updateRecTimer() {
    if (!this.recording) return;
    const s = Math.floor((Date.now() - this.recStart) / 1000);
    this.recEl.textContent = String(Math.floor(s / 60)).padStart(2, '0') + ':' + String(s % 60).padStart(2, '0');
    this.recEl.hidden = false;
  }

  async stopRecord() {
    if (!this.recording && !this.recFinishing) return;
    this.recording = false;
    clearInterval(this.recTimer);
    this.recTimer = null;
    this.recBtn.classList.remove('rec');
    this.recBtn.innerHTML = svg('record');
    this.recBtn.title = t('录屏');
    this.recEl.hidden = true;
    const rec = this.recorder;
    if (!rec) { this.recFinishing = false; return; }
    this.recFinishing = true;
    await new Promise((res) => { rec.onstop = res; try { rec.stop(); } catch (e) { res(); } });
    await this.recQueue;
    const id = this.recId;
    this.recorder = null;
    this.recId = null;
    if (this.recStream) { this.recStream.getTracks().forEach((t) => t.stop()); this.recStream = null; }
    const failed = this.recFailed;
    this.recFailed = false;
    try {
      const item = await api('/api/media/rec/' + encodeURIComponent(id) + '/finish' + iosPeerQs(this.hostId), { method: 'POST', body: '{}' });
      if (failed) toast(t('录屏上传失败，已保存已上传的部分'), { kind: 'bad', ms: 5000 });
      else if (typeof galleryHint === 'function') galleryHint(item);
      else toast(t('录屏已保存'), { kind: 'ok' });
    } catch (e) {
      toast(t('录屏保存失败：') + e.message, { kind: 'bad', ms: 4000 });
    }
    this.recFinishing = false;
  }

  abortRecord() {
    if (!this.recId) return;
    const id = this.recId;
    this.recId = null;
    this.recording = false;
    this.recFinishing = false;
    clearInterval(this.recTimer);
    this.recTimer = null;
    this.recBtn.classList.remove('rec');
    this.recBtn.innerHTML = svg('record');
    this.recBtn.title = t('录屏');
    this.recEl.hidden = true;
    if (this.recorder) { try { this.recorder.stop(); } catch (e) {} this.recorder = null; }
    if (this.recStream) { this.recStream.getTracks().forEach((t) => t.stop()); this.recStream = null; }
    api('/api/media/rec/' + encodeURIComponent(id) + iosPeerQs(this.hostId), { method: 'DELETE' }).catch(() => {});
  }
}

/** 日志面板下拉框里的一行：「显示名 · 包名」 */
function iosAppLabel(a) {
  const name = (a && a.name) || '';
  const bundle = (a && a.bundle) || '';
  if (name && bundle && name !== bundle) return name + ' · ' + bundle;
  return name || bundle || (a && a.exe) || '?';
}

// ---------------- 设备日志（syslog） ----------------
/**
 * iPhone 的系统日志面板：外观复用 Android logcat 的 .lpanel / .lbody / .ll 一套样式，
 * 数据来自 `/ws/ios/logs`（边车用 SyslogService 走 com.apple.syslog_relay）。
 * 边车已经按 20 行/200ms 攒批，这里再做一层 80ms 的合并，避免高频日志把 DOM 拖垮。
 */
class IosLogPanel {
  constructor(v) {
    this.v = v;
    this.buf = [];
    this.pendingLines = [];
    this.domRows = 0;
    this.words = [];
    this.paused = false;
    this.pending = 0;
    this.follow = true;
    this.stale = false;
    this.dropped = 0;
    this.ended = false;
    this.drawTimer = 0;
    this.stateEl = h('span', { class: 'lstate' });
    this.qInput = h('input', { class: 'input q', placeholder: t('过滤：关键字，-排除'), spellcheck: 'false' });
    let qt = 0;
    this.qInput.addEventListener('input', () => {
      clearTimeout(qt);
      qt = setTimeout(() => { this.setQuery(this.qInput.value); this.rerender(); }, 150);
    });
    this.pauseBtn = ib('pause', t('暂停'), () => this.togglePause());
    // 「只看某个应用」：下拉选已安装应用；⊙ 跟随当前前台应用（和安卓 logcat 的 ⊙ 一致）
    this.app = null;          // 边车认出来的当前应用 {bundle,name,exe,pid}
    this.appExe = '';         // 正在过滤的应用可执行名
    this.appRe = null;
    this.followApp = false;
    this.hideSysLibs = true;
    this.appSel = h('select', { class: 'select', title: t('应用'), onchange: () => this.setApp(this.appSel.value) },
      h('option', { value: '' }, t('全部应用')));
    this.followBtn = ib('target', t('只看当前前台应用'), () => this.toggleFollow());
    this.sysBtn = h('button', {
      type: 'button',
      class: 'btn-xs on',
      title: t('隐藏进程内 iOS 系统框架（如 UIKitCore、libxpc）的噪声日志，只看应用自身日志'),
      onclick: () => {
        this.hideSysLibs = !this.hideSysLibs;
        this.sysBtn.classList.toggle('on', this.hideSysLibs);
        this.rerender();
      },
    }, t('仅业务'));
    this.launchBtn = h('button', {
      type: 'button',
      class: 'btn-xs',
      title: t('通过调试通道重启当前选中的应用，捕获 Unity C# / Lua / printf 控制台输出'),
      onclick: () => this.launchConsole(),
    }, t('启动捕获'));
    this.list = h('div', { class: 'lbody' });
    this.jump = h('button', {
      class: 'ljump', type: 'button', hidden: true,
      onclick: () => { this.follow = true; this.jump.hidden = true; if (this.stale) this.rerender(); else this.list.scrollTop = this.list.scrollHeight; },
    }, t('跳到最新'));
    this.list.addEventListener('scroll', () => {
      this.follow = this.list.scrollTop + this.list.clientHeight >= this.list.scrollHeight - 24;
      this.jump.hidden = this.follow;
      if (this.follow && this.stale) this.rerender();
    });
    this.el = h('div', { class: 'lpanel' },
      h('div', { class: 'lhead' }, h('span', { class: 'ltitle' }, t('日志')), this.stateEl, this.pauseBtn,
        ib('trash', t('清空'), () => this.clear()),
        ib('download', t('保存为文件'), () => this.save()),
        ib('x', t('关闭日志'), () => this.v.toggleLog(false))),
      h('div', { class: 'lbar lbar-app' }, this.appSel, this.launchBtn, this.sysBtn, this.followBtn),
      h('div', { class: 'lbar' }, this.qInput),
      this.list, this.jump);
    this.connect();
  }

  connect() {
    if (this.ws) { try { this.ws.close(); } catch (e) {} this.ws = null; }
    const p = new URLSearchParams({ serial: this.v.udid, peer: this.v.hostId, lang: typeof LANG !== 'undefined' ? LANG : 'en' });
    const ws = this.ws = new WebSocket(withToken((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws/ios/logs?' + p));
    this.setState(t('正在连接…'));
    ws.onopen = () => { if (!this.ended) this.setState(this.buf.length ? t('{0} 行', this.buf.length) : ''); };
    ws.onmessage = (e) => {
      let m;
      try { m = JSON.parse(e.data); } catch (err) { return; }
      if (m.type === 'lines') this.add(m.l || [], m.d || 0);
      else if (m.type === 'apps') this.fillApps(m.l || []);
      else if (m.type === 'app') this.onApp(m);
      else if (m.type === 'end') { this.ended = true; this.setState(m.msg || t('日志已结束'), true); }
    };
    ws.onclose = () => { if (this.ws === ws && !this.ended) this.setState(t('日志连接已断开'), true); };
  }

  destroy() {
    clearTimeout(this.drawTimer);
    this.drawTimer = 0;
    const w = this.ws;
    this.ws = null;
    if (w) { try { w.close(); } catch (e) {} }
  }

  setState(text, retry) {
    this.stateEl.replaceChildren(text, retry
      ? h('button', { class: 'linkbtn', type: 'button', onclick: () => { this.ended = false; this.connect(); } }, t(' 重连'))
      : '');
    this.stateEl.title = text;
  }

  updateState() {
    const parts = [];
    if (this.appExe) {
      const label = this.app && this.app.exe === this.appExe ? this.app.name : this.appExe;
      parts.push(this.followApp ? t('跟随 {0}', label) : t('只看 {0}', label));
    }
    if (this.paused) parts.push(t('已暂停{0}', this.pending ? t(' · 新增 {0} 行', this.pending) : ''));
    else if (this.buf.length) parts.push(t('{0} 行', this.buf.length));
    if (this.dropped) parts.push(t('已丢弃 {0} 行', this.dropped));
    this.setState(parts.join(' · '));
  }

  setQuery(s) {
    this.words = s.toLowerCase().split(/\s+/).filter(Boolean)
      .map((w) => (w.startsWith('-') && w.length > 1 ? { neg: true, w: w.slice(1) } : { neg: false, w }));
  }

  // ---- 只看某个应用 ----
  /** 已安装应用表 → 下拉框（保留当前选择） */
  fillApps(list) {
    const keep = this.appExe;
    const opts = [h('option', { value: '' }, t('全部应用'))];
    for (const a of list) {
      if (!a || !a.exe) continue;
      opts.push(h('option', { value: a.exe }, iosAppLabel(a)));
    }
    this.appSel.replaceChildren(...opts);
    if (keep) this.appSel.value = keep;
  }

  /** 边车认出的当前应用变了 */
  onApp(m) {
    this.app = m;
    if (m && m.exe && ![...this.appSel.options].some((o) => o.value === m.exe)) {
      this.appSel.append(h('option', { value: m.exe }, iosAppLabel(m)));
    }
    if (this.followApp && m && m.exe) {
      if (this.appExe !== m.exe) {
        this.setApp(m.exe, true);
        return;
      }
    }
    this.updateState();
  }

  setApp(exe, fromFollow) {
    this.appExe = exe || '';
    if (!fromFollow) this.followApp = false;
    this.followBtn.classList.toggle('on', this.followApp);
    if (this.appSel.value !== this.appExe) this.appSel.value = this.appExe;
    const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    // 只认「进程名[pid]」或「进程名(模块)[pid]」这种行首标记，并捕获括号内的模块名
    this.appRe = this.appExe ? new RegExp('\\b' + esc(this.appExe) + '(?:\\(([^)]*)\\))?\\[\\d+\\]', 'i') : null;
    this.rerender();
  }

  /** ⊙：跟随 / 取消跟随当前前台应用 */
  toggleFollow() {
    if (this.followApp) {
      this.followApp = false;
      this.setApp('');
      return;
    }
    if (!this.app || !this.app.exe) {
      toast(t('还没识别到前台应用：先在手机上切换一下应用'));
      return;
    }
    this.followApp = true;
    this.setApp(this.app.exe, true);
  }

  /** 通过 DVT ProcessControl 启动当前选中的应用并捕获 stdout/stderr（Unity C# / Lua / printf） */
  async launchConsole() {
    const exe = this.appExe || (this.app && this.app.exe) || '';
    const found = (this.apps || []).find((a) => a.exe === exe) || (this.app && this.app.exe === exe ? this.app : null);
    const bundle = found && found.bundle ? found.bundle : '';
    if (!bundle) {
      toast(t('请先在下拉框选择一个具体应用（或点击 ⊙ 识别前台应用）'), { kind: 'warn' });
      return;
    }
    if (!this.appExe && exe) this.setApp(exe, false);
    this.launchBtn.disabled = true;
    try {
      await api('/api/ios/console' + iosPeerQs(this.v.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.v.udid, bundle, exe }),
      });
      toast(t('正在重启 {0} 并捕获控制台日志…', found.name || exe), { kind: 'ok' });
    } catch (e) {
      toast(t('启动捕获失败：') + (e && e.message ? e.message : e), { kind: 'bad', ms: 6000 });
    } finally {
      this.launchBtn.disabled = false;
    }
  }

  matches(line) {
    if (this.appRe) {
      const m = this.appRe.exec(line);
      if (!m) return false;
      if (this.hideSysLibs && m[1]) {
        const lib = m[1];
        if (
          /\.dylib$/i.test(lib) ||
          /^(?:UIKitCore|CFNetwork|QuartzCore|CoreFoundation|Foundation|RunningBoardServices|FrontBoardServices|BoardServices|BackBoardServices|GraphicsServices|SpringBoardServices|CoreAudio|AudioToolbox|AVFAudio|CoreHaptics|CoreMedia|VideoToolbox|Metal|Security|CoreMotion|CoreServices|Network|CoreTelephony|CoreLocation|UserNotifications|WebKit|JavaScriptCore|SystemConfiguration|CoreGraphics|ImageIO|Photos|MediaPlayer)$/i.test(lib)
        ) {
          return false;
        }
      }
    }
    if (!this.words.length) return true;
    const low = line.toLowerCase();
    return this.words.every((x) => (x.neg ? !low.includes(x.w) : low.includes(x.w)));
  }

  add(lines, dropped) {
    if (dropped) this.dropped += dropped;
    if (!lines || !lines.length) { this.updateState(); return; }
    // 单批上限：日志洪水时只留最新的，界面才不会被拖住
    let arr = lines;
    if (arr.length > IOS_LOG_BATCH) {
      this.dropped += arr.length - IOS_LOG_BATCH;
      arr = arr.slice(-IOS_LOG_BATCH);
    }
    for (const line of arr) {
      // 已选定某个应用时，不匹配该应用的整机 syslog 噪声不占缓冲名额，防止应用日志被系统日志冲掉
      if (this.appRe && !this.appRe.test(line)) continue;
      this.buf.push(line);
      if (!this.paused) this.pendingLines.push(line);
    }
    if (this.buf.length > 5000) {
      this.buf.splice(0, this.buf.length - 5000);
      this.stale = true;
    }
    if (this.paused) { this.pending += arr.length; this.updateState(); return; }
    if (this.drawTimer) return;
    this.drawTimer = setTimeout(() => { this.drawTimer = 0; this.flushPending(); }, IOS_LOG_TICK);
  }

  flushPending() {
    let lines = this.pendingLines;
    this.pendingLines = [];
    if (!lines.length) return;
    // 用户正在往上翻：不要动 DOM，回到底部时再整体重画
    if (!this.follow) {
      this.dropped += lines.length;
      this.stale = true;
      this.jump.hidden = false;
      this.updateState();
      return;
    }
    if (lines.length > IOS_LOG_BATCH) {
      this.dropped += lines.length - IOS_LOG_BATCH;
      lines = lines.slice(-IOS_LOG_BATCH);
    }
    const frag = document.createDocumentFragment();
    for (const line of lines) {
      if (!this.matches(line)) continue;
      frag.append(this.row(line));
      this.domRows++;
    }
    this.list.append(frag);
    // DOM 上限：超出就从顶上删
    while (this.domRows > 3000 && this.list.firstChild) {
      this.list.removeChild(this.list.firstChild);
      this.domRows--;
    }
    this.list.scrollTop = this.list.scrollHeight;
    this.updateState();
  }

  /** 一行日志：把「Jul 12 10:00:00.123」这种时间前缀淡显，其余正常 */
  row(line) {
    const m = /^(\S+\s+\d+\s+\d\d:\d\d:\d\d(?:\.\d+)?)\s+([\s\S]*)$/.exec(line);
    const el = h('div', { class: 'll' });
    if (m) el.append(h('span', { class: 'lt' }, m[1] + ' '), m[2]);
    else el.append(line);
    return el;
  }

  rerender() {
    this.list.replaceChildren();
    this.domRows = 0;
    this.stale = false;
    const keep = this.buf.filter((l) => this.matches(l)).slice(-800);
    const frag = document.createDocumentFragment();
    for (const line of keep) { frag.append(this.row(line)); this.domRows++; }
    this.list.append(frag);
    if (this.follow) this.list.scrollTop = this.list.scrollHeight;
    this.updateState();
  }

  togglePause() {
    this.paused = !this.paused;
    this.pauseBtn.innerHTML = svg(this.paused ? 'play' : 'pause');
    this.pauseBtn.title = this.paused ? t('继续') : t('暂停');
    if (this.paused) { this.pending = 0; this.pendingLines = []; }
    else { clearTimeout(this.drawTimer); this.drawTimer = 0; this.pending = 0; this.stale = true; this.rerender(); }
    this.updateState();
  }

  clear() {
    this.buf = [];
    this.pendingLines = [];
    this.pending = 0;
    this.dropped = 0;
    this.domRows = 0;
    this.stale = false;
    this.list.replaceChildren();
    this.updateState();
  }

  save() {
    if (!this.buf.length) { toast(t('还没有日志')); return; }
    const blob = new Blob([this.buf.join('\n')], { type: 'text/plain;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = h('a', { href: url, download: (this.v.deviceName || 'iphone') + '-log.txt' });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 3000);
  }
}

// ---------------- iOS 文件管理（复用安卓 .fb.compact UI，后端走 AFC / HouseArrest） ----------------
class IosFilesPanel {
  constructor(v) {
    this.v = v;
    this.bundle = '';
    this.path = '/';
    this.entries = [];
    this.gridView = false;
    this.crumbs = h('div', { class: 'fb-crumbs' });
    this.filter = h('input', {
      class: 'input',
      type: 'search',
      placeholder: t('筛选当前目录…'),
      oninput: () => this.renderEntries(),
    });
    this.bundleInput = h('input', {
      class: 'input',
      type: 'text',
      placeholder: t('留空=媒体目录(AFC)，或填包名如 com.papegames.evol'),
      onkeydown: (e) => { if (e.key === 'Enter') { this.bundle = this.bundleInput.value.trim(); this.load('/'); } },
    });
    this.upInput = h('input', {
      type: 'file',
      multiple: true,
      hidden: true,
      onchange: async () => {
        for (const f of [...this.upInput.files]) await this.uploadFile(f);
        this.upInput.value = '';
      },
    });
    this.list = h('div', { class: 'fb-list', tabindex: '0' });
    this.status = h('div', { class: 'fb-status' });
    this.head = h('div', { class: 'fb-head' },
      ib('back', t('上一级'), () => this.goUp()),
      this.crumbs,
      ib('upload', t('上传文件'), () => this.upInput.click()),
      ib('refresh', t('刷新'), () => this.load(this.path)),
      ib('x', t('关闭'), () => this.v.toggleFiles(false)));
    this.viewBtn = ib('grid', t('切换网格/列表视图'), () => {
      this.gridView = !this.gridView;
      this.list.classList.toggle('grid', this.gridView);
      this.viewBtn.innerHTML = svg(this.gridView ? 'list' : 'grid');
    });
    this.bar = h('div', { class: 'fb-bar' },
      this.bundleInput,
      h('button', { type: 'button', class: 'btn-xs', onclick: () => { this.bundle = this.bundleInput.value.trim(); this.load('/'); } }, t('打开')),
      this.filter,
      this.viewBtn,
      ib('target', t('定位当前前台应用目录'), () => this.jumpForeground()));
    this.el = h('div', { class: 'lpanel fb compact ios-fb' },
      this.head,
      this.bar,
      this.list,
      this.status,
      this.upInput);
    this.load('/');
  }

  goUp() {
    if (this.path === '/' || !this.path) return;
    const parts = this.path.replace(/\/+$/, '').split('/');
    parts.pop();
    this.load(parts.length <= 1 ? '/' : parts.join('/'));
  }

  async jumpForeground() {
    const tt = toast(t('正在定位当前前台应用…'), { sticky: true });
    try {
      const r = await api('/api/ios/foreground' + iosPeerQs(this.v.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.v.udid }),
      });
      if (r && r.bundle) {
        this.bundle = r.bundle;
        this.bundleInput.value = r.bundle;
        tt.set(t('已定位：{0}', r.name || r.bundle), 'ok');
        this.load('/');
      } else {
        tt.set(t('未识别到前台应用的包名'), 'warn');
      }
    } catch (e) {
      tt.set(t('定位失败：') + (e && e.message ? e.message : e), 'bad');
    }
    tt.close(3000);
  }

  renderCrumbs() {
    const out = [];
    const rootLabel = this.bundle ? this.bundle : t('媒体目录');
    const segs = this.path.split('/').filter(Boolean);
    out.push(h('button', {
      class: 'fb-crumb' + (segs.length === 0 ? ' cur' : ''),
      type: 'button',
      title: '/',
      onclick: () => this.load('/'),
    }, rootLabel));
    let cur = '';
    segs.forEach((seg, i) => {
      cur += '/' + seg;
      const target = cur;
      out.push(h('span', { class: 'fb-sep' }, '›'));
      out.push(h('button', {
        class: 'fb-crumb' + (i === segs.length - 1 ? ' cur' : ''),
        type: 'button',
        title: target,
        onclick: () => this.load(target),
      }, seg));
    });
    this.crumbs.replaceChildren(...out);
  }

  async load(path) {
    this.path = path || '/';
    this.renderCrumbs();
    this.list.replaceChildren(h('div', { class: 'fb-empty' }, h('span', { class: 'spin' }), t('正在读取…')));
    try {
      const r = await api('/api/ios/fs/list' + iosPeerQs(this.v.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.v.udid, bundle: this.bundle, path: this.path }),
      });
      this.entries = (r && r.entries) || [];
      this.renderEntries();
    } catch (e) {
      this.entries = [];
      this.status.textContent = '';
      this.list.replaceChildren(h('div', { class: 'fb-empty' },
        h('span', {}, e && e.message ? e.message : String(e)),
        h('button', { class: 'btn', type: 'button', onclick: () => this.load(this.path) }, t('重试'))));
    }
  }

  renderEntries() {
    const q = (this.filter.value || '').trim().toLowerCase();
    const list = q ? this.entries.filter((e) => e.name.toLowerCase().includes(q)) : this.entries;
    this.status.replaceChildren(h('span', {}, t('{0} 项', list.length)));
    if (!list.length) {
      this.list.replaceChildren(h('div', { class: 'fb-empty' }, q ? t('没有匹配的文件') : t('这个文件夹是空的')));
      return;
    }
    const frag = document.createDocumentFragment();
    for (const e of list) {
      const full = (this.path === '/' ? '' : this.path.replace(/\/+$/, '')) + '/' + e.name;
      const kind = typeof fileKind === 'function' ? fileKind(e) : (e.dir ? 'dir' : 'file');
      const iconName = (typeof KIND_ICON !== 'undefined' && KIND_ICON[kind]) || (e.dir ? 'folder' : 'file');
      const sizeTxt = e.dir ? '' : (typeof fmtSize === 'function' ? fmtSize(e.size) : (e.size + ' B'));
      const timeTxt = e.mtime && typeof fmtTime === 'function' ? fmtTime(e.mtime) : '';
      const meta = [sizeTxt, timeTxt].filter(Boolean).join(' · ');
      const row = h('div', {
        class: 'fb-row' + (e.dir ? ' dir' : ''),
        title: full,
        onclick: () => { if (e.dir) this.load(full); else this.downloadFile(full, e.name); },
      },
      h('span', { class: 'fb-ico k-' + kind, html: svg(iconName) }),
      h('div', { class: 'fb-t' }, h('b', {}, e.name), meta ? h('small', {}, meta) : null),
      h('div', { class: 'fb-acts' },
        e.dir ? null : ib('download', t('下载'), (ev) => { ev.stopPropagation(); this.downloadFile(full, e.name); }),
        ib('trash', t('删除'), (ev) => { ev.stopPropagation(); this.removePath(full, e.name); })));
      frag.append(row);
    }
    this.list.replaceChildren(frag);
  }

  async downloadFile(path, name) {
    const tt = toast(t('正在下载 {0}…', name), { sticky: true });
    try {
      // 桌面本机直接保存到系统下载目录并自动打开资源管理器选中该文件
      if (!this.v.hostId || this.v.hostId === 'local') {
        const r = await api('/api/ios/fs/save', {
          method: 'POST',
          body: JSON.stringify({ udid: this.v.udid, bundle: this.bundle, path, name }),
        });
        tt.set(t('已保存到下载目录：{0}', (r && r.path) || name), 'ok');
        tt.close(4000);
        return;
      }
      const r = await api('/api/ios/fs/read' + iosPeerQs(this.v.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.v.udid, bundle: this.bundle, path }),
      });
      const bytes = Uint8Array.from(atob(r.data || ''), (c) => c.charCodeAt(0));
      const url = URL.createObjectURL(new Blob([bytes]));
      const a = h('a', { href: url, download: name });
      document.body.append(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 3000);
      tt.set(t('已下载 {0}', name), 'ok');
    } catch (e) {
      tt.set(t('下载失败：') + (e && e.message ? e.message : e), 'bad');
    }
    tt.close(3000);
  }

  async uploadFile(file) {
    const tt = toast(t('正在上传 {0}…', file.name), { sticky: true });
    try {
      const buf = new Uint8Array(await file.arrayBuffer());
      let bin = '';
      for (let i = 0; i < buf.length; i++) bin += String.fromCharCode(buf[i]);
      const full = (this.path === '/' ? '' : this.path.replace(/\/+$/, '')) + '/' + file.name;
      await api('/api/ios/fs/write' + iosPeerQs(this.v.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.v.udid, bundle: this.bundle, path: full, data: btoa(bin) }),
      });
      tt.set(t('上传成功'), 'ok');
      this.load(this.path);
    } catch (e) {
      tt.set(t('上传失败：') + (e && e.message ? e.message : e), 'bad');
    }
    tt.close(3000);
  }

  async removePath(path, name) {
    if (!confirm(t('确定删除「{0}」吗？', name))) return;
    try {
      await api('/api/ios/fs/rm' + iosPeerQs(this.v.hostId), {
        method: 'POST',
        body: JSON.stringify({ udid: this.v.udid, bundle: this.bundle, path }),
      });
      this.load(this.path);
    } catch (e) {
      toast(t('删除失败：') + (e && e.message ? e.message : e), { kind: 'bad' });
    }
  }
}

// ---------------- 启动 ----------------
/** 用系统浏览器打开某台 iPhone 的投屏（WebView2 没有 HEVC 解码时用） */
function iosOpenInBrowser(hst, dev) {
  const hash = '#ios=' + encodeURIComponent(hst.id + '|' + dev.udid);
  const url = location.origin + location.pathname + hash;
  // 桌面版：交给 rust 侧按 Chrome → Edge → 默认浏览器打开（同一台服务器，会话共享）
  if (window.ipc && typeof window.ipc.postMessage === 'function') {
    try { window.ipc.postMessage('openios:' + url); return true; } catch (e) {}
  }
  const w = window.open(url, '_blank');
  return !!w;
}

/** `#ios=<hostId>|<udid>`：从浏览器（或外部链接）直接打开某台设备的投屏 */
async function iosOpenFromHash() {
  const m = /#ios=([^&]+)/.exec(location.hash || '');
  if (!m) return;
  let spec = '';
  try { spec = decodeURIComponent(m[1]); } catch (e) { return; }
  const bar = spec.lastIndexOf('|');
  const hostId = bar >= 0 ? spec.slice(0, bar) : 'local';
  const udid = bar >= 0 ? spec.slice(bar + 1) : spec;
  if (!udid) return;
  for (let i = 0; i < 12; i++) {
    const st = iosSide.get(hostId);
    const dev = st && st.loaded ? (st.devices || []).find((d) => d.udid === udid) : null;
    if (dev) {
      iosOpen({ id: hostId, name: hostId === 'local' ? t('iOS 设备') : hostId, local: hostId === 'local' }, dev);
      // 打开后去掉 hash，刷新页面不会又开一遍
      history.replaceState(null, '', location.pathname + location.search);
      return;
    }
    await new Promise((r) => setTimeout(r, 400));
  }
}

(function iosBoot() {
  const start = () => {
    iosRefresh().catch(() => {});
    iosOpenFromHash().catch(() => {});
    clearInterval(iosPollTimer);
    iosPollTimer = setInterval(() => { iosRefresh().catch(() => {}); }, IOS_POLL_MS);
  };
  // 等 index.html 的初始化脚本把 hosts / INFO 准备好再拉第一遍
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => setTimeout(start, 200));
  else setTimeout(start, 200);
})();

// 少量入口，供控制台 / 桌面壳调用
window.IosApp = { open: iosOpen, refresh: iosRefresh, stopAll: iosStopAll, viewers: iosViewers, setup: iosSetup };
window.iosStopAll = iosStopAll;
