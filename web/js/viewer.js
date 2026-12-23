// 投屏查看器：视频解码、控制、录制、性能浮层、AI 提示
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

// 探测当前浏览器是否原生支持 WebCodecs HEVC 解码（不支持时通知服务端按需转码 H.264）
let HEVC_OK = null;
const HEVC_PROBE = (window.VideoDecoder && typeof VideoDecoder.isConfigSupported === 'function')
  ? VideoDecoder.isConfigSupported({ codec: 'hev1.1.6.L93.B0', optimizeForLatency: true })
      .then(r => { HEVC_OK = !!(r && r.supported); return HEVC_OK; })
      .catch(() => { HEVC_OK = false; return false; })
  : Promise.resolve(HEVC_OK = false);

function avcCodecString(data) {
  for (let i = 0; i + 4 < data.length; i++) {
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1) {
      if ((data[i + 3] & 0x1f) === 7 && i + 6 < data.length) {
        const x = b => b.toString(16).padStart(2, '0');
        return 'avc1.' + x(data[i + 4]) + x(data[i + 5]) + x(data[i + 6]);
      }
      i += 2;
    }
  }
  return null;
}
const KEYMAP = { Enter: 66, Backspace: 67, Delete: 112, Tab: 61, ArrowUp: 19, ArrowDown: 20, ArrowLeft: 21, ArrowRight: 22, Home: 122, End: 123, PageUp: 92, PageDown: 93, Insert: 124 };
const AKEY = { BACK: 4, HOME: 3, APP_SWITCH: 187, POWER: 26, VOLUME_UP: 24, VOLUME_DOWN: 25 };

// 多台设备的排布：fit 按高度自适应（可缩放）| rows 双排 | wall 矩阵墙
const STAGE = {
  mode: pref.get('stage_mode', 'fit'),
  scale: Math.max(40, Math.min(100, parseInt(pref.get('stage_scale', '100'), 10) || 100)),
  compact: pref.get('stage_compact', '0') === '1',
};
// 只有一台投屏时总是标准排布、不缩放
const stageMode = () => viewers.size >= 2 ? STAGE.mode : 'fit';
const stageScale = () => viewers.size >= 2 ? STAGE.scale : 100;
const stageCompact = () => viewers.size >= 2 && (STAGE.compact || STAGE.mode !== 'fit') && !isMobile();
function fitAllViewers() {
  $('#grid').classList.toggle('mode-wall', stageMode() === 'wall');
  for (const v of viewers.values()) v.fit();
}
function allReadyDevices() {
  const out = [];
  for (const hst of hosts.values()) {
    if (hst.error) continue;
    for (const d of (hst.devices || [])) if (d.state === 'device') out.push({ hst, d });
  }
  return out;
}
function setStage(k, v) {
  STAGE[k] = v;
  pref.set('stage_' + k, typeof v === 'boolean' ? (v ? '1' : '0') : String(v));
  renderStageBar();
  fitAllViewers();
}

// 窗口切到后台超过 3 秒就不再解码视频（声音照常），回到前台补一个关键帧
let hiddenSince = document.hidden ? Date.now() : 0;
document.addEventListener('visibilitychange', () => {
  if (document.hidden) { hiddenSince = Date.now(); return; }
  hiddenSince = 0;
  for (const v of viewers.values()) if (v.needKey) v.requestKeyFrame();
});

let stageSig = '';
/** 舞台工具条：多台设备时出现，只用图标 */
function renderStageBar() {
  const bar = $('#stageBar');
  const ready = allReadyDevices();
  const all = [...viewers.values()];
  const unopened = ready.filter(({ hst, d }) => !findViewer(hst, d)).length;
  const multi = all.length >= 2;
  const canOpenAll = unopened > 0 && ready.length >= 2;
  const show = !isMobile() && (multi || canOpenAll);
  // 状态没变就不重建，避免拖动缩放滑块时被定时刷新打断
  const sig = [show, multi, canOpenAll, STAGE.mode, STAGE.compact, all.length, unopened, LANG].join();
  if (sig === stageSig) return;
  stageSig = sig;
  const wasHidden = bar.hidden;
  bar.hidden = !show;
  if (wasHidden !== bar.hidden) setTimeout(fitAllViewers);
  if (!show) { bar.replaceChildren(); return; }

  const mode = (m, icon, tip) => ib(icon, tip, () => setStage('mode', m), STAGE.mode === m ? 'on' : '');
  const range = h('input', {
    type: 'range', class: 'stage-range', min: '40', max: '100', step: '5', value: String(STAGE.scale),
    title: t('画面缩放') + ' ' + STAGE.scale + '%',
    oninput: () => {
      STAGE.scale = +range.value;
      range.title = t('画面缩放') + ' ' + STAGE.scale + '%';
      pref.set('stage_scale', String(STAGE.scale));
      fitAllViewers();
    },
  });
  const fit = STAGE.mode === 'fit';
  const openAll = canOpenAll ? h('button', {
    class: 'ib', type: 'button', title: t('全部投屏'), 'aria-label': t('全部投屏'),
    onclick: () => { for (const { hst, d } of allReadyDevices()) if (!findViewer(hst, d)) openViewer(hst, d); },
  }, h('span', { html: svg('playAll') }).firstChild, h('i', { class: 'badge' }, String(unopened))) : null;
  const closeAll = multi ? ib('closeAll', t('全部关闭'), () => { for (const v of [...viewers.values()]) v.close(); }) : null;

  bar.replaceChildren(...[
    h('div', { class: 'stage-grow' }),
    openAll, closeAll,
    ...(multi ? [
      h('span', { class: 'stage-sep' }),
      // 缩放和紧凑边框只在标准排布下有意义；双排和矩阵墙总是紧凑
      fit ? range : null,
      fit ? ib('frame', t('紧凑边框：悬停时显示工具栏'), () => setStage('compact', !STAGE.compact), STAGE.compact ? 'on' : '') : null,
      h('div', { class: 'stage-seg' }, mode('fit', 'columns', t('标准')), mode('rows', 'lrows', t('双排')), mode('wall', 'lwall', t('矩阵墙'))),
    ] : []),
  ].filter(Boolean));
}

/** 观看者 id：随机 12 位 base36，同一 Viewer 重连时保持不变 */
const viewerVid = () => Array.from({ length: 12 }, () => Math.floor(Math.random() * 36).toString(36)).join('');
/** 观看者显示名称：本机用电脑名，其他浏览器用设置里的名称或“XX 上的浏览器” */
function viewerWho() {
  if (isLocalHost()) return (INFO && INFO.name) || '';
  const n = (pref.get('client_name', '') || '').trim();
  if (n) return n;
  const ua = navigator.userAgent;
  const guess = /iPhone|iPad/.test(ua) ? 'iPhone / iPad' : /Android/.test(ua) ? t('安卓手机') : /Mac/.test(ua) ? 'Mac' : /Windows/.test(ua) ? 'Windows' : t('浏览器');
  return t('{0} 上的浏览器', guess);
}

class Viewer {
  constructor(host, dev) {
    this.host = host; this.dev = dev; this.key = host.id + '|' + dev.serial;
    // 鸿蒙设备：没有声音，不能旋转、粘贴剪贴板，插件和性能数据也只支持安卓；安装 APK 走手机上的应用兼容容器
    this.harmony = dev.kind === 'harmony';
    this.ios = dev.kind === 'ios' || dev.serial.startsWith('ios:');
    this.audioOn = !this.ios && !this.harmony && pref.get('audio', '0') === '1'; this.fails = 0;
    this.vid = viewerVid(); this.forceNext = false; this.busyAt = 0;
    this.vw = 0; this.vh = 0; this.bytes = 0; this.frames = 0; this.lastKeyReq = 0;
    this.pointers = new Map();
    this.recording = false; this.recorder = null; this.recStream = null;
    this.recId = null; this.recExt = 'webm'; this.recQueue = Promise.resolve(); this.recSeq = 0;
    this.recTimer = null; this.recStart = 0; this.recFinishing = false;
    this.recPaused = false; this.recPausedMs = 0; this.recPauseAt = 0;
    this.build();
    this.connect();
    this.statStart = performance.now();
    this.statTimer = setInterval(() => this.updateStat(), 1000);
  }

  build() {
    const key = (code) => () => this.pressKey(code);
    this.canvas = h('canvas', { tabindex: '0', width: '360', height: '720' });
    this.ctx = this.canvas.getContext('2d', { alpha: false, desynchronized: true });
    this.overlay = h('div', { class: 'overlay' });
    // 插件覆盖层：与画面同尺寸，按设备像素绘制；不接收鼠标事件
    this.pov = h('canvas', { class: 'pov', width: '1', height: '1' });
    this.dot = h('span', { class: 'dot warn' });
    this.nameEl = h('span', { class: 'name' }, typeof devDisplayName === 'function' ? devDisplayName(this.dev) : (this.dev.model || this.dev.serial));
    this.modeEl = h('span', { class: 'fps', hidden: true, style: 'padding:1px 6px;border-radius:9px;font-size:10px;font-weight:600;white-space:nowrap' });
    this.statEl = h('span', { class: 'fps' });
    // 观看者标记：眼睛 + 人数（只有自己时隐藏），悬停列出所有名称
    this.eyeNum = h('span', {}, '');
    this.eyeEl = h('span', { class: 'vwatch', hidden: true }, h('span', { class: 'ico', html: svg('eye') }), this.eyeNum);
    // 别人正在操作时，画面顶部的一条细提示
    this.ctlBar = h('div', { class: 'ctlbar', hidden: true });
    // 画面被系统隐藏（密码、支付等安全窗口）时的提示，画面恢复后自动消失
    this.secureEl = h('div', { class: 'securebar', hidden: true });
    // 真正的键盘输入落在这个隐藏的 textarea 上（canvas 不能触发输入法）
    this.ime = h('textarea', { class: 'ime', autocomplete: 'off', autocorrect: 'off', autocapitalize: 'off', spellcheck: 'false', 'aria-label': t('键盘输入') });
    this.textInput = h('input', { class: 'input', placeholder: t('输入文字，回车发送'), enterkeyhint: 'send' });
    this.textInput.addEventListener('keydown', e => {
      if (e.key !== 'Enter' || e.isComposing) return;
      e.preventDefault();
      const v = this.textInput.value;
      if (v) { this.typeText(v); this.textInput.value = ''; } else this.pressKey(66);
    });
    this.typing = h('div', { class: 'typing' }, this.textInput);
    this.kbBtn = ib('keyboard', t('输入文字'), () => this.toggleTyping());
    this.fileInput = h('input', { type: 'file', multiple: true, hidden: true, onchange: () => { this.upload([...this.fileInput.files]); this.fileInput.value = ''; } });
    this.plugBtn = ib('puzzle', t('插件'), () => pluginDockMenu(this));
    this.plugBtn.hidden = true;
    this.plugPins = h('span', { class: 'plug-pins' });
    this.qualityBtn = ib('sliders', '', () => this.qualityDialog(), 'vqual');
    this.syncQualityBtn();
    // 面板四个（手机工具列放不下，收进控制中心）和声音：工具列里带 class，手机上由 CSS 隐藏
    this.logBtn = ib('logs', t('日志'), () => this.toggleLog(), 'panel');
    this.filesBtn = ib('folder', t('文件'), () => this.toggleFiles(), 'panel');
    this.audioBtn = ib('headphones', t('转发声音'), () => this.toggleAudio(), 'mobhide');
    this.audioBtn.classList.toggle('on', this.audioOn);
    this.audioBtn.hidden = this.harmony;
    this.recBtn = ib('record', t('录制屏幕'), () => this.toggleRecord());
    this.recPauseBtn = ib('pause', t('暂停录屏'), () => this.toggleRecPause());
    this.recPauseBtn.hidden = true;
    this.recEl = h('span', { class: 'rec', hidden: true });
    this.perfBtn = ib('activity', t('性能数据'), () => this.togglePerf(), 'panel');
    this.perfBtn.hidden = false;
    this.ccBtn = ib('cc', t('控制中心'), () => this.togglePanel(), 'ccbtn');
    // 音量：读到设备音量后把两个音量键换成滑块（this.volSlider），读不到就留着按键
    this.vol = 0; this.volMax = 15; this.volWant = null; this.volTimer = 0; this.volChain = Promise.resolve(); this.volKeysOn = true;
    this.volKeys = h('div', { class: 'volkeys' }, ib('volUp', t('音量 +'), key(AKEY.VOLUME_UP)), ib('volDown', t('音量 −'), key(AKEY.VOLUME_DOWN)));
    this.volSlider = this.buildVolSlider();
    this.volHud = this.buildVolHud();
    this.perfEl = h('div', { class: 'perf', hidden: true });
    this.aiLabel = h('span', { class: 'ai-l' });
    this.aiBtn = h('button', { type: 'button', onclick: () => this.setAgentPaused(!this.aiPaused) }, t('暂停'));
    this.aiBar = h('div', { class: 'aibar', hidden: true }, h('span', { class: 'ai-dot' }), h('b', {}, 'AI'), this.aiLabel, this.aiBtn);
    // 右侧面板：日志 / 文件 / 插件可同时开着，切换时保留各自状态；宽度可拖动
    this.dockW = parseInt(pref.get('dock_w', '0'), 10) || 0;
    this.activeDock = null;
    this.dockHidden = false;
    this.logWrap = h('div', { class: 'vdock-pane', hidden: true });
    this.filesWrap = h('div', { class: 'vdock-pane', hidden: true });
    this.plugWrap = h('div', { class: 'vdock-pane', hidden: true });
    this.dockBody = h('div', { class: 'vdock-body' }, this.logWrap, this.filesWrap, this.plugWrap);
    this.dockResizer = h('div', { class: 'vlog-resizer', title: t('拖拽调整侧栏宽度（双击重置）') });
    this.vlog = h('div', { class: 'vlog' }, this.dockResizer, this.dockBody);
    this.bindDockResizer();
    // 触屏和窄窗口：导航键收成小胶囊，提示里不提右键、中键
    const pill = navPill();
    this.nav = h('div', { class: 'nav' },
      ib('back', pill ? t('返回') : t('返回 (右键 / Esc)'), key(AKEY.BACK)),
      ib('home', pill ? t('主页') : t('主页 (中键)'), key(AKEY.HOME)),
      ib('recent', t('最近任务'), key(AKEY.APP_SWITCH)));
    // 拖文件进来时提示“松开以安装”，松开后在同一块地方显示进度和结果
    this.dropTxt = h('span', { class: 'drop-txt' }, this.dropHint());
    const rotate = ib('rotate', t('旋转屏幕'), () => this.send({ t: 'cmd', name: 'rotate' }));
    rotate.hidden = this.harmony;
    const switchDisp = ib('phone', t('切换内外屏'), () => this.send({ t: 'cmd', name: 'switch_display' }));
    switchDisp.hidden = !(this.ios && this.dev.device === 'coredevice');
    this.dropIco = h('span', { class: 'drop-ico', html: svg('check') });
    this.dropEl = h('div', { class: 'drop' }, h('span', { class: 'spin' }), this.dropIco, this.dropTxt);
    this.dropEl.addEventListener('click', () => { if (this.dropEl.classList.contains('bad')) this.dropShow(''); });
    this.root = h('div', { class: 'viewer' + (pill ? ' nav-pill' : '') },
      ctxMenu(h('div', { class: 'vhead' }, this.dot, this.nameEl, this.recEl, this.recPauseBtn, h('span', { class: 'sub' }, this.host.remote ? this.host.name : ''), this.modeEl, this.statEl, this.eyeEl,
        this.plugPins, this.qualityBtn, ib('max', t('全屏'), () => this.fullscreen()), ib('x', t('关闭'), () => this.close())), () => this.moreItems()),
      h('div', { class: 'vmain' },
      h('div', { class: 'vbody' },
        h('div', { class: 'vcol' },
          h('div', { class: 'screen' }, this.canvas, this.pov, this.ime, this.overlay, this.perfEl, this.aiBar, this.ctlBar, this.secureEl, this.volHud, this.dropEl),
          this.nav,
          this.typing),
        // 工具列分四组：电源 / 音量 / 声音 / 旋转 · 截图 / 录屏 / 输入文字 · 面板四个 · 控制中心（低频操作都收在它里面）
        this.vtoolsEl = h('div', { class: 'vtools vol-keys' },
          ib('power', t('电源键'), key(AKEY.POWER)), this.volKeys, this.volSlider,
          this.audioBtn, rotate, switchDisp,
          h('div', { class: 'sep' }),
          ib('camera', t('截取屏幕'), () => this.screenshot()), this.recBtn, this.kbBtn,
          h('div', { class: 'sep' }),
          this.logBtn, this.filesBtn, this.plugBtn, this.perfBtn,
          h('div', { class: 'sep panelsep' }),
          this.ccBtn)),
      this.vlog),
      this.fileInput);
    this.bindInput(pill);
    this.bindDrop();
    if (this.ios) {
      for (const item of [this.perfBtn, this.plugBtn, this.plugPins,
        this.qualityBtn, this.audioBtn, this.volSlider]) item.remove();
      if (this.dev.device !== 'coredevice') {
        this.vtoolsEl.firstElementChild.remove();
        this.volKeys.remove();
        rotate.remove();
        const firstSep = this.vtoolsEl.querySelector('.sep');
        if (firstSep) firstSep.remove();
      }
    }
  }

  // ---------------- 音量滑块 ----------------
  /** 音量滑块：桌面竖在工具列里，手机横排（两个元素由 CSS 选一个显示）；拖动或方向键改音量 */
  buildVolSlider() {
    const mk = cls => {
      const fill = h('i', { class: 'fill' }), thb = h('i', { class: 'thb' });
      const el = h('div', { class: 'vs ' + cls, title: t('音量（拖动，或方向键）'), role: 'slider', tabindex: '0',
        'aria-label': t('音量'), 'aria-valuemin': '0', 'aria-valuemax': String(this.volMax) }, h('i', { class: 'trk' }), fill, thb);
      const upd = v => {
        const p = v / this.volMax, pc = (p * 100).toFixed(2) + '%', px = (p * 16).toFixed(2) + 'px';
        if (cls === 'v') { fill.style.height = `calc(${pc} - ${px})`; thb.style.bottom = `calc(8px + ${pc} - ${px} - 7px)`; }
        else { fill.style.width = `calc(${pc} - ${px})`; thb.style.left = `calc(8px + ${pc} - ${px} - 7px)`; }
        el.setAttribute('aria-valuenow', String(v));
        el.setAttribute('aria-valuemax', String(this.volMax));
      };
      // 按实际画出来的方向算位置（竖着还是横着由 CSS 决定）
      const at = e => {
        const r = el.getBoundingClientRect();
        if (!(r.width > 0 && r.height > 0)) return;
        const horiz = r.width > r.height;
        this.setVol(((horiz ? (e.clientX - r.left - 8) / (r.width - 16) : 1 - (e.clientY - r.top - 8) / (r.height - 16)) * this.volMax), false);
      };
      el.addEventListener('pointerdown', e => {
        if (e.button !== 0) return;
        e.preventDefault();
        el.focus({ preventScroll: true });
        try { el.setPointerCapture(e.pointerId); } catch {}
        el.classList.add('drag');
        at(e);
      });
      el.addEventListener('pointermove', e => { if (el.classList.contains('drag')) at(e); });
      for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture']) el.addEventListener(ev, () => { el.classList.remove('drag'); this.flushVol(); });
      el.addEventListener('keydown', e => {
        const d = { ArrowUp: 1, ArrowRight: 1, ArrowDown: -1, ArrowLeft: -1 }[e.key];
        if (!d) return;
        e.preventDefault(); e.stopPropagation();
        this.setVol(this.vol + d, true);
      });
      return { el, upd };
    };
    const v = mk('v'), hz = mk('h');
    this.volPaint = [v.upd, hz.upd];
    return h('div', { class: 'vols' }, v.el, hz.el);
  }

  /** 画面上的音量条：改音量时显示 1.2 秒 */
  buildVolHud() {
    const bar = h('i'), num = h('b', {}, '0'), of = h('span', { class: 'of' }, '/ ' + this.volMax);
    const el = h('div', { class: 'vhud', hidden: true }, h('span', { class: 'ic', html: svg('volUp') }), h('span', { class: 'bar' }, bar), num, of);
    this.volHudPaint = v => { bar.style.width = (v / this.volMax * 100) + '%'; num.textContent = String(v); of.textContent = '/ ' + this.volMax; };
    return el;
  }
  showVolHud() {
    this.volHudPaint(this.vol);
    this.volHud.hidden = false;
    clearTimeout(this.volHudTimer);
    this.volHudTimer = setTimeout(() => { this.volHud.hidden = true; }, 1200);
  }

  /** 滑块的值变了：本地立即更新并显示音量条，拖动时节流发给设备，松手 / 按键时立刻发最终值 */
  setVol(v, final) {
    v = Math.max(0, Math.min(this.volMax, Math.round(v)));
    this.vol = v;
    for (const f of this.volPaint) f(v);
    this.showVolHud();
    this.volWant = v;
    if (final) this.flushVol();
    else if (!this.volTimer) this.volTimer = setTimeout(() => this.flushVol(), 120);
  }
  flushVol() {
    clearTimeout(this.volTimer); this.volTimer = 0;
    const want = this.volWant;
    if (want == null) return;
    this.volWant = null;
    // 一次只发一个请求、按顺序发，保证设备最后停在最后拖到的位置
    const body = JSON.stringify({ serial: this.dev.serial, level: want });
    this.volChain = this.volChain.then(() => api('/api/volume?peer=' + encodeURIComponent(this.host.id), { method: 'POST', body }))
      .catch(e => {
        // 对方电脑版本较旧或设备不支持：换回音量键；偶发的网络错误只提示，不换
        if (e && e.status >= 400 && e.status < 500 && e.status !== 408 && e.status !== 429) this.useVolKeys(t('这台设备不支持直接设置音量，已换回音量键'));
        else toast(t('设置音量失败：') + (e && e.message || ''), { kind: 'bad' });
      });
  }

  /** 读一次设备音量：读到就把两个音量键换成滑块 */
  async readVol() {
    if (this.ios || this.harmony || this.closed) return;
    try {
      const r = await api('/api/volume?serial=' + encodeURIComponent(this.dev.serial) + '&peer=' + encodeURIComponent(this.host.id));
      if (this.closed || !r || !(r.max > 0)) return;
      this.volMax = r.max;
      this.vol = Math.max(0, Math.min(r.max, r.level | 0));
      for (const f of this.volPaint) f(this.vol);
      this.volKeysOn = false;
      this.vtoolsEl.classList.remove('vol-keys');
    } catch { /* 读不到就留着音量键 */ }
  }
  /** 换回两个音量键（读不到音量，或设备不支持直接设置） */
  useVolKeys(msg) {
    if (this.volKeysOn) return;
    this.volKeysOn = true;
    this.volWant = null;
    clearTimeout(this.volTimer); this.volTimer = 0;
    this.vtoolsEl.classList.add('vol-keys');
    this.volHud.hidden = true;
    if (msg) toast(msg);
  }

  // ---------------- 控制中心 ----------------
  /** 低频操作：标题栏右键菜单和控制中心浮层共用。panel:false 的行不进浮层（文件面板已经在工具列里） */
  lowGroups() {
    if (this.ios) return [
      { key: 'screen', title: t('画面'), rows: [
        { icon: 'max', label: t('全屏'), fn: () => this.fullscreen() },
      ] },
      { key: 'more', title: t('更多操作'), rows: [
        { icon: 'rotate', label: t('旋转设备'), fn: () => this.send({ t: 'cmd', name: 'rotate' }) },
        { icon: 'rotate', label: t('手动旋转画面 90°'), fn: () => { this.manualTurn = ((this.manualTurn || 0) + 90) % 360; this.requestKeyFrame(); } },
        { icon: 'copy', label: t('读取手机剪贴板'), fn: () => { this.clipRequestedAt = Date.now(); this.send({ t: 'get_clipboard' }); } },
        { icon: 'paste', label: t('粘贴电脑剪贴板 (Ctrl+V)'), fn: () => this.paste() },
        { icon: 'grid', label: t('应用管理…'), fn: () => appsDialog(this.host, this.dev) },
        { icon: 'folder', label: t('文件管理…'), fn: () => this.toggleFiles(true), panel: false },
        { icon: 'max', label: t('在新窗口中管理文件'), fn: () => filesDialog(this.host, this.dev) },
        { icon: 'upload', label: t('安装 IPA / 传文件…'), fn: () => this.fileInput.click() },
      ] },
      { key: 'link', title: 'iOS', rows: [
        { icon: 'sliders', label: t('iPhone 初始化'), fn: () => iosSetup(this.host, this.dev) },
        !this.dev.wireless ? { icon: 'wifi', label: t('开启 Wi-Fi 连接'), fn: () => iosEnableWifi(this.host, this.dev) } : null,
        { icon: 'refresh', label: t('重新连接'), fn: () => this.reconnect() },
        { icon: 'x', label: t('关闭投屏'), fn: () => this.close(), danger: true },
      ].filter(Boolean) },
    ];
    const android = item => this.harmony ? null : item;
    return [
      { key: 'device', title: t('手机屏幕'), rows: [
        android({ icon: 'moon', label: t('关闭手机屏幕（投屏继续）'), fn: () => this.send({ t: 'power', on: false }) }),
        { icon: 'sun', label: t('打开手机屏幕'), fn: () => this.send({ t: 'power', on: true }) },
      ].filter(Boolean) },
      { key: 'screen', title: t('画面'), rows: [
        { icon: 'sliders', label: this.qualityLabel(), fn: () => this.qualityBtn.click() },
        { icon: 'max', label: t('全屏'), fn: () => this.fullscreen() },
      ] },
      { key: 'more', title: t('更多操作'), rows: [
        { icon: 'grid', label: t('应用管理…'), fn: () => appsDialog(this.host, this.dev) },
        { icon: 'folder', label: t('文件管理…'), fn: () => this.toggleFiles(true), panel: false },
        { icon: 'max', label: t('在新窗口中管理文件'), fn: () => filesDialog(this.host, this.dev) },
        { icon: 'bell', label: t('下拉通知栏'), fn: () => this.send({ t: 'cmd', name: 'notif' }) },
        { icon: 'sliders', label: t('快捷设置'), fn: () => this.send({ t: 'cmd', name: 'settings' }) },
        { icon: 'paste', label: t('粘贴电脑剪贴板 (Ctrl+V)'), fn: () => this.paste() },
        { icon: 'upload', label: t(this.harmony ? '安装 APK / HAP / 传文件…' : '安装 APK / 传文件…'), fn: () => this.fileInput.click() },
      ] },
      { key: 'link', title: t('投屏连接'), rows: [
        this.dev.wireless
          ? { icon: 'wifiOff', label: t('断开无线连接'), fn: () => wirelessAction(this, '/api/adb/disconnect', t('正在断开…')) }
          : { icon: 'wifi', label: t('切换为无线连接'), fn: () => wirelessAction(this, '/api/adb/tcpip', t('正在切换为无线连接…')) },
        { icon: 'refresh', label: t('重新连接'), fn: () => this.reconnect() },
        { icon: 'x', label: t('关闭投屏'), fn: () => this.close(), danger: true },
      ] },
    ];
  }
  moreItems() {
    // 标题栏右键菜单：和浮层同一批低频操作，不含「画面」（画质、全屏在标题栏上已经有按钮），也不标红
    const items = this.lowGroups().filter(g => g.key !== 'screen').flatMap((g, i) => [...(i ? ['-'] : []), ...g.rows.map(r => ({ ...r, danger: false }))]);
    // 去掉因隐藏菜单项而多出来的分隔线
    return items.filter((it, i) => it !== '-' || (i > 0 && items[i - 1] !== '-' && i < items.length - 1));
  }

  /** 浮层里的行：低频操作；手机上工具列放不下的声音和面板四个也收在这里（带开关） */
  panelRows() {
    const rows = [];
    const sec = title => rows.push(h('div', { class: 'cc-s' }, title));
    const act = (icon, label, fn, cls) => h('button', { class: 'cc-r cc-act' + (cls ? ' ' + cls : ''), type: 'button', title: label, onclick: () => { this.closePanel(); fn(); } },
      h('span', { class: 'ic', html: svg(icon) }), h('span', { class: 'lb' }, label));
    const sw = (icon, label, isOn, toggle) => {
      const b = h('button', { class: 'sw' + (isOn() ? ' on' : ''), type: 'button', role: 'switch', 'aria-checked': isOn() ? 'true' : 'false', 'aria-label': label,
        onclick: () => { toggle(); const on = isOn(); b.classList.toggle('on', on); b.setAttribute('aria-checked', on ? 'true' : 'false'); this.placePanel(); } });
      return h('div', { class: 'cc-r' }, h('span', { class: 'ic', html: svg(icon) }), h('span', { class: 'lb' }, label), b);
    };
    const dockOn = k => this.hasOpenDock() && this.activeDock === k;
    for (const g of this.lowGroups()) {
      const list = g.rows.filter(r => r.panel !== false);
      if (!list.length) continue;
      sec(g.title);
      for (const r of list) rows.push(act(r.icon, r.label, r.fn, r.danger ? 'danger' : ''));
      if (g.key === 'screen' && isMobile()) {
        sec(t('面板'));
        if (!this.harmony && !this.ios) rows.push(sw('headphones', t('转发声音'), () => this.audioOn, () => this.toggleAudio()));
        rows.push(sw('logs', t('日志'), () => dockOn('log'), () => this.toggleLog()));
        rows.push(sw('folder', t('文件'), () => dockOn('files'), () => this.toggleFiles()));
        if (!this.ios && !this.plugBtn.hidden) rows.push(sw('puzzle', t('插件'), () => dockOn('plug'), () => this.togglePlugDock()));
        if (!this.ios) rows.push(sw('activity', t('性能数据'), () => !!this.perfOn, () => this.togglePerf()));
      }
    }
    return rows;
  }

  /** 手机上从控制中心开关插件面板：有面板就开第一个 / 关掉；只有菜单项就弹出菜单 */
  togglePlugDock() {
    if (this.plugDock && this.hasOpenDock()) { pluginDockClose(this); return; }
    const groups = pluginDockGroups(pluginPanelsFor(pluginDevId(this.host, this.dev.serial), 'device'));
    if (groups.length) { pluginDockOpen(this, groups[0].panels[0]); return; }
    // 只有菜单项、没有面板：收起浮层，在「控制中心」按钮旁弹出菜单（工具列里的插件按钮在手机上不显示）
    const anchor = this.ccBtn;
    this.closePanel();
    pluginDockMenu(this, anchor);
  }

  /** 打开 / 收起控制中心浮层。不锁画面：点按钮和浮层以外的地方才收起 */
  togglePanel() {
    if (this.pop) { this.closePanel(); return; }
    closeMenu();
    const pop = this.pop = h('div', { class: 'vpop', role: 'dialog', 'aria-label': t('控制中心') },
      h('div', { class: 'cc-h' }, h('b', {}, t('控制中心')), ib('x', t('收起'), () => this.closePanel())),
      h('div', { class: 'cc-b' }, ...this.panelRows()));
    document.body.append(pop);
    this.ccBtn.classList.add('on');
    const off = e => { if (!pop.contains(e.target) && !this.ccBtn.contains(e.target)) this.closePanel(); };
    const esc = e => { if (e.key === 'Escape') { e.stopPropagation(); this.closePanel(); } };
    const shut = e => { if (e.target === document || (e.target.contains && e.target.contains(this.ccBtn))) this.closePanel(); };
    this.popOff = () => {
      removeEventListener('pointerdown', off, true);
      removeEventListener('keydown', esc, true);
      removeEventListener('resize', shut);
      removeEventListener('scroll', shut, true);
    };
    addEventListener('pointerdown', off, true);
    addEventListener('keydown', esc, true);
    addEventListener('resize', shut);
    addEventListener('scroll', shut, true);
    this.placePanel();
  }
  /** 浮层贴着「控制中心」按钮：桌面在按钮左侧、底边对齐；手机贴着工具条上沿、左右留边 */
  placePanel() {
    const pop = this.pop;
    if (!pop) return;
    const a = this.ccBtn.getBoundingClientRect();
    if (isMobile()) {
      pop.style.maxHeight = Math.max(120, a.top - 16) + 'px';
      pop.style.left = '8px'; pop.style.right = '8px';
      pop.style.top = Math.max(8, a.top - 8 - pop.offsetHeight) + 'px';
      return;
    }
    pop.style.maxHeight = Math.max(160, innerHeight - 16) + 'px';
    const w = pop.offsetWidth, hgt = pop.offsetHeight;
    let left = a.left - 8 - w;
    if (left < 8) left = Math.max(8, Math.min(a.left, innerWidth - w - 8));
    let top = a.bottom - hgt;
    if (top < 8) top = 8;
    if (top + hgt > innerHeight - 8) top = Math.max(8, innerHeight - hgt - 8);
    pop.style.left = left + 'px';
    pop.style.top = top + 'px';
  }
  closePanel() {
    if (!this.pop) return;
    this.pop.remove(); this.pop = null;
    this.ccBtn.classList.remove('on');
    if (this.popOff) { this.popOff(); this.popOff = null; }
  }

  /** 菜单项：此设备的画面设置 · 当前生效的参数 */
  qualityLabel() {
    const e = effectiveQuality(this.dev, this.host);
    return `${t('此设备的画面设置')} · ${fmtQuality(e)}${e.limited ? `（${t('中继上限')}）` : ''}`;
  }

  /** 当前生效参数的说明（含来源）；会话由别人的设置启动时注明 */
  qualitySummary() {
    const e = effectiveQuality(this.dev, this.host);
    const src = e.source === 'device' ? t('此设备') : t('全局默认');
    let s = t('当前生效：{0}（{1}）', fmtQuality(e), src);
    if (e.limited) s += ' ' + t('因中继连接限制为 {0}、{1} fps', fmtRate(e.rate), e.fps);
    if (e.local) s += ' ' + t('仅在此浏览器生效');
    const so = this.sessionOpts;
    if (so && so.bit_rate && (+so.bit_rate !== +e.rate || +so.max_fps !== +e.fps)) {
      s += ' ' + t('当前会话由其他观看者的设置启动：{0}', fmtQuality({ size: String(so.max_size ?? 0), rate: String(so.bit_rate), fps: String(so.max_fps ?? 0) }));
    }
    return s;
  }

  /** 标题栏画面设置按钮的提示与高亮状态（有设备单独设置时高亮） */
  syncQualityBtn() {
    if (!this.qualityBtn) return;
    const e = effectiveQuality(this.dev, this.host);
    const tip = this.qualityLabel();
    this.qualityBtn.title = tip;
    this.qualityBtn.setAttribute('aria-label', tip);
    this.qualityBtn.classList.toggle('on', e.source === 'device');
  }

  /** 此设备的画面设置：分辨率、码率、帧率，或跟随全局默认；保存后按新参数重新连接 */
  qualityDialog() {
    const cur = effectiveQuality(this.dev, this.host);
    const saved = devQuality(this.dev, this.host) || {};
    const useDefault = h('input', { type: 'checkbox' }); useDefault.checked = !devQuality(this.dev, this.host);
    const sel = (k, val) => { const s = h('select', { class: 'select', 'aria-label': QUALITY[k].label }, QUALITY[k].opts.map(([v, l]) => h('option', { value: v }, l))); s.value = val; return s; };
    const size = sel('size', cur.size), rate = sel('rate', cur.rate), fps = sel('fps', cur.fps);
    const fields = [];
    if (!this.harmony) fields.push(field(t('分辨率'), size));
    fields.push(field(t('码率'), rate), field(t('帧率'), fps));
    const sync = () => { for (const s of [size, rate, fps]) s.disabled = useDefault.checked; };
    useDefault.onchange = sync; sync();
    const err = h('div', { class: 'dlg-err' });
    const ok = h('button', { class: 'btn primary', type: 'submit' }, t('保存并重新连接'));
    const dlg = dialog({
      title: t('此设备的画面设置'),
      desc: h('div', {}, this.qualitySummary(), this.harmony ? h('div', { class: 'hint' }, t('鸿蒙设备暂不支持选择分辨率')) : null),
      body: [h('label', { class: 'check' }, useDefault, h('span', {}, t('使用全局默认'))), h('div', { class: 'grid-b' }, fields), err],
      actions: [h('button', { class: 'btn', type: 'button', onclick: () => dlg.close() }, t('取消')),
        ok],
      onsubmit: async () => {
        err.textContent = '';
        ok.disabled = true;
        const v = useDefault.checked ? null : Object.assign({}, saved, !this.harmony && { size: size.value }, { rate: rate.value, fps: fps.value });
        const r = await setDevQuality(this.dev, this.host, v);
        ok.disabled = false;
        if (r.error && r.error.status !== 403 && r.error.status !== 404) { err.textContent = r.error.message; return; }
        dlg.close();
        this.syncQualityBtn();
        toast(r.store === 'local' && v ? t('已保存到当前浏览器（没有权限或对方版本较旧），正在按新参数重新连接…') : t('已保存，正在按新参数重新连接…'), { kind: 'ok' });
        this.reconnect(true);
      },
    });
    dlg.classList.add('wide');
  }
  wsUrl() {
    const eq = effectiveQuality(this.dev, this.host);
    let maxSize = +eq.size, bitRate = +eq.rate, maxFps = +eq.fps;
    // 矩阵缩略墙或高密度小尺寸同屏时自动降档流参数，减轻多路解码负载
    if (!this.forceNext && (stageMode() === 'wall' || (viewers.size >= 4 && stageScale() <= 60))) {
      maxSize = maxSize > 0 ? Math.min(maxSize, 640) : 640;
      bitRate = Math.min(bitRate || 8000000, 1500000);
      maxFps = Math.min(maxFps || 60, 20);
    }
    const p = new URLSearchParams({ serial: this.dev.serial, peer: this.host.id, lang: LANG, max_size: String(maxSize), bit_rate: String(bitRate), max_fps: String(maxFps), stay_awake: pref.get('awake', '1'),
      audio: this.audioOn ? '1' : '0', audio_codec: AUDIO_CODEC, audio_dup: pref.get('audiodup', '0'),
      hevc: (window.VideoDecoder && HEVC_OK !== false) ? '1' : '0',
      vid: this.vid, who: viewerWho(), force: this.forceNext ? '1' : '0' });
    this.forceNext = false;   // 只用于这一次连接
    const tk = pref.get('token', ''); if (tk) p.set('token', tk);
    return (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws/stream?' + p;
  }

  connect() {
    this.closed = false; this.gotFrame = false; this.pendingConfig = null; this.needKey = true; this.lastError = '';
    this.showOverlay(t('正在连接…'), { spin: true });
    this.setDot('warn');
    if (this.ios && HEVC_OK === null) {
      HEVC_PROBE.then(() => { if (!this.closed && !this.ws) this.openSocket(); });
      return;
    }
    this.openSocket();
  }
  openSocket() {
    const ws = this.ws = new WebSocket(this.wsUrl());
    ws.binaryType = 'arraybuffer';
    ws.onmessage = e => typeof e.data === 'string' ? this.onText(JSON.parse(e.data)) : this.onBinary(e.data);
    ws.onclose = () => {
      if (this.ws !== ws || this.closed) return;
      this.ws = null;
      this.onLost();
    };
  }
  /** 手动重连：清零失败计数；force 表示按我的画质设置重启共享会话 */
  reconnect(force) { if (force) this.forceNext = true; this.recovering = false; this.fails = 0; this.restart(); }
  restart() { this.teardown(); this.connect(); if (this.log) this.log.connect(); if (this.perfOn) { this.closePerf(); this.openPerf(); } }

  /** 连接断开后自动恢复：设备在线就重连（失败多次后停止），设备不在就等它回来 */
  async onLost() {
    if (this.recovering) return;
    if (this.recording) this.stopRecord();
    if (!this.gotFrame) this.fails++; else this.fails = 0;
    this.teardown();
    this.recovering = true;
    this.setDot('warn');
    const reason = this.lastError || t('连接已断开');
    if (this.ios && !this.gotFrame && /DDI|Developer Mode|开发者模式|开发者镜像|developer disk image/i.test(reason)) {
      this.recovering = false;
      this.setDot('bad');
      this.showOverlay(reason, { retry: true, extra: h('button', { class: 'btn primary', type: 'button',
        onclick: () => iosSetup(this.host, this.dev) }, LANG === 'en' ? 'iPhone setup' : 'iPhone 初始化') });
      return;
    }
    const stop = () => { this.recovering = false; this.setDot('bad'); this.showOverlay(reason, { retry: true }); };
    const wait = (text) => this.showOverlay(text, { spin: true, extra: h('button', { class: 'btn', type: 'button', onclick: stop }, t('停止自动重连')) });
    let delay = Math.min(1000 * 2 ** Math.max(0, this.fails - 1), 8000);
    while (this.recovering && !this.closed) {
      wait(reason + '\n' + t('正在自动重连…'));
      await new Promise(r => setTimeout(r, delay));
      if (!this.recovering || this.closed) return;
      await refreshHost(this.host);
      renderSide();
      const d = matchDevice(this.host, this.dev);
      if (d && d.state === 'device') {
        if (this.fails >= 4) return stop();
        this.dev = Object.assign({}, this.dev, d);
        this.recovering = false;
        return this.restart();
      }
      wait(this.host.error ? t('「{0}」暂时无法连接，等待恢复…', this.host.name) : t('设备已断开，等待重新连接…'));
      delay = 2000;
    }
  }
  teardown() {
    if (this.ws) { const w = this.ws; this.ws = null; try { w.close(); } catch {} }
    if (this.decoder && this.decoder.state !== 'closed') try { this.decoder.close(); } catch {}
    this.decoder = null; this.decoderReady = false;
    this.iosConfig = this.nextImage = this.pendingConfig = null;
    this.iosRotation = 0; this.streamRotation = 0; this.manualTurn = 0; this.rawW = 0; this.rawH = 0; this.iosDecodeFailed = false;
    this.updateIosMode();
    if (this.raf) cancelAnimationFrame(this.raf);
    this.raf = 0;
    clearTimeout(this.blackTimer);
    this.blackTimer = this.blackFrames = this.nextBlack = this.secureAt = 0;
    this.frames = this.bytes = 0; this.statStart = performance.now();
    if (this.pendingFrame) { this.pendingFrame.close(); this.pendingFrame = null; }
    if (this.audioOut) { this.audioOut.close(); this.audioOut = null; }
    // 连接断开后会话信息就过期了，等新会话的 viewers 消息再显示
    this.ctlBar.hidden = true;
    this.eyeEl.hidden = true;
    this.hideSecure();
  }

  toggleAudio() {
    this.audioOn = !this.audioOn;
    pref.set('audio', this.audioOn ? '1' : '0');
    this.audioBtn.classList.toggle('on', this.audioOn);
    if (this.audioOn) audioCtx();   // 在点击中创建，满足浏览器自动播放限制
    // 打开声音要让后端给共享会话开声音（重启一次）；关闭声音不用重启
    this.reconnect(this.audioOn);
  }
  close() {
    this.closed = true; this.recovering = false;
    this.closePanel();
    this.volWant = null; clearTimeout(this.volTimer); clearTimeout(this.volHudTimer);
    this.perfOn = false; this.closePerf();
    if (this.recording) this.stopRecord();
    clearTimeout(this.navTimer);
    if (this.log) this.log.destroy();
    if (this.files) this.files.destroy();
    pluginViewerDestroy(this);
    this.teardown();
    clearInterval(this.statTimer);
    if (document.fullscreenElement === this.root) document.exitFullscreen();
    this.root.remove();
    viewers.delete(this.key);
    afterViewersChange();
  }

  setDot(c) { this.dot.className = 'dot ' + c; }
  showOverlay(text, { spin, retry, extra } = {}) {
    this.overlay.replaceChildren(...[spin ? h('div', { class: 'spin' }) : null, h('div', { class: 'ovtext' }, text),
      retry ? h('button', { class: 'btn', type: 'button', onclick: () => this.reconnect() }, t('重新连接')) : null, extra].filter(Boolean));
    this.overlay.classList.remove('hide');
  }

  bindDockResizer() {
    const rz = this.dockResizer;
    rz.addEventListener('dblclick', () => { this.dockW = 0; localStorage.removeItem('db_dock_w'); this.fit(); });
    rz.addEventListener('pointerdown', e => {
      if (e.button !== 0 || isMobile()) return;
      e.preventDefault();
      rz.setPointerCapture(e.pointerId);
      this.root.classList.add('resizing-dock');
      const startX = e.clientX;
      const startW = this.vlog.getBoundingClientRect().width || 420;
      const onMove = ev => {
        const w = Math.max(280, Math.min(1000, Math.round(startW + (startX - ev.clientX))));
        this.dockW = w;
        pref.set('dock_w', String(w));
        this.fit();
      };
      const onUp = () => {
        this.root.classList.remove('resizing-dock');
        rz.removeEventListener('pointermove', onMove);
        rz.removeEventListener('pointerup', onUp);
        rz.removeEventListener('pointercancel', onUp);
      };
      rz.addEventListener('pointermove', onMove);
      rz.addEventListener('pointerup', onUp);
      rz.addEventListener('pointercancel', onUp);
    });
  }

  hasOpenDock() {
    return !this.dockHidden && !!this.activeDock && !!(
      (this.activeDock === 'log' && this.log) ||
      (this.activeDock === 'files' && this.files) ||
      (this.activeDock === 'plug' && this.plugDock)
    );
  }

  syncDockUI() {
    const open = this.hasOpenDock();
    this.root.classList.toggle('with-log', open);
    this.logWrap.hidden = !(open && this.activeDock === 'log');
    this.filesWrap.hidden = !(open && this.activeDock === 'files');
    this.plugWrap.hidden = !(open && this.activeDock === 'plug');
    // 日志面板重新露出来时补一次刷新（收起来期间只攒不画）
    if (this.log && !this.logWrap.hidden) this.log.wake();
    // 工具列的按钮就是页签：当前面板高亮，后台开着的面板带圆点
    for (const [btn, k, alive] of [[this.logBtn, 'log', this.log], [this.filesBtn, 'files', this.files], [this.plugBtn, 'plug', this.plugDock]]) {
      btn.classList.toggle('on', open && this.activeDock === k);
      btn.classList.toggle('bg', !!alive && !(open && this.activeDock === k));
    }
    // 文件面板刚被切到后台时，正在上传的提示要跟上（不依赖列表自己发出的滚动事件）
    if (this.files) uploadSync(this.files.uq);
  }

  activateDock(kind) {
    this.activeDock = kind;
    this.dockHidden = false;
    this.syncDockUI();
    this.fit();
  }

  closeDockTab(kind) {
    if (kind === 'log' && this.log) { this.log.destroy(); this.log = null; this.logWrap.replaceChildren(); }
    if (kind === 'files' && this.files) { this.files.destroy(); this.files = null; this.filesWrap.replaceChildren(); }
    if (kind === 'plug' && this.plugDock) { pluginDockClose(this); return; }
    if (this.activeDock === kind) {
      this.activeDock = this.log ? 'log' : this.files ? 'files' : this.plugDock ? 'plug' : null;
    }
    this.syncDockUI();
    this.fit();
  }

  onPlugDockClosed() {
    this.plugWrap.replaceChildren();
    if (this.activeDock === 'plug') {
      this.activeDock = this.log ? 'log' : this.files ? 'files' : null;
    }
    this.syncDockUI();
    this.fit();
  }

  toggleLog(force) {
    if (force === false) { this.closeDockTab('log'); return; }
    if (force === true || !this.log) {
      if (!this.log) { this.log = new LogPanel(this); this.logWrap.replaceChildren(this.log.el); }
      this.activateDock('log');
      // 重新打开时补上收起期间积压的日志
      this.log.wake();
      return;
    }
    if (this.activeDock === 'log' && !this.dockHidden) {
      this.dockHidden = true; this.syncDockUI(); this.fit();
    } else {
      this.activateDock('log');
    }
  }
  toggleFiles(force) {
    if (force === false) { this.closeDockTab('files'); return; }
    if (force === true || !this.files) {
      if (!this.files) {
        this.files = new FileBrowser(this.host, this.dev, { compact: true, onClose: () => this.closeDockTab('files') });
        this.filesWrap.replaceChildren(this.files.el);
      }
      this.activateDock('files');
      return;
    }
    if (this.activeDock === 'files' && !this.dockHidden) {
      this.dockHidden = true; this.syncDockUI(); this.fit();
    } else {
      this.activateDock('files');
    }
  }

  /** 手机屏幕上自带导航按键时（老手机、三键导航），画面里已经有一份，不再显示我们的导航键 */
  setDevNav(on) {
    if (this.root.classList.contains('dev-nav') === on) return;
    this.root.classList.toggle('dev-nav', on);
    this.fit();
  }

  // 桌面端布局：支持标准比例 / 双排紧凑 / 多机矩阵墙 + 自由缩放 + 侧栏自定义拖拽宽度
  fit() {
    const r = this.root;
    const compact = stageCompact();
    r.classList.toggle('compact-chrome', compact);
    const chromeW = compact ? 2 : 46;
    if (this.vw && this.vh) r.style.setProperty('--ar', String(this.vw / this.vh));
    if (this.pov) pluginOverlayFit(this);
    if (!this.vw || !this.vh || isMobile()) {
      r.style.width = ''; this.canvas.style.width = ''; this.canvas.style.maxHeight = ''; this.vlog.style.width = '';
      r.classList.remove('log-bottom'); return;
    }
    const avail = Math.max(240, $('main').clientWidth - 32);
    const sb = document.body.classList.contains('has-sb') ? 24 : 0;
    const tb = hasTitlebar() ? 36 : 0;
    const bar = $('#stageBar');
    const barH = bar.hidden ? 0 : bar.offsetHeight + 8;
    const navH = r.classList.contains('dev-nav') ? 40 : 0;   // 导航键不显示时把那一行让给画面
    const fullH = Math.max(180, innerHeight - 150 - sb - tb - barH + navH);

    let maxH = fullH;
    let cw;
    const mode = stageMode();
    if (mode === 'wall') {
      const cols = avail >= 1560 ? 6 : avail >= 1240 ? 5 : avail >= 920 ? 4 : 3;
      const cellW = Math.floor((avail - (cols - 1) * 10) / cols) - chromeW;
      cw = Math.max(140, cellW);
      maxH = Math.round(cw * this.vh / this.vw);
    } else if (mode === 'rows') {
      maxH = Math.max(220, Math.floor((innerHeight - 130 - sb - tb - barH) / 2) - 48 + navH);
      cw = maxH * this.vw / this.vh;
    } else {
      maxH = Math.round(fullH * (stageScale() / 100));
      cw = maxH * this.vw / this.vh;
    }
    // 画面按可用空间放大，不受视频分辨率限制（竖屏显示器上也能顶满）
    cw = Math.floor(Math.min(cw, avail - chromeW));
    const ch = Math.min(maxH, Math.round(cw * this.vh / this.vw));
    cw = Math.min(cw, Math.round(ch * this.vw / this.vh));
    this.canvas.style.width = '100%';
    this.canvas.style.height = 'auto';
    this.canvas.style.maxHeight = maxH + 'px';

    if (!this.hasOpenDock()) {
      r.classList.remove('log-bottom');
      const minCardW = compact ? 120 : 240;
      r.style.width = Math.round(Math.max(minCardW, Math.min(cw + chromeW, avail))) + 'px';
      return;
    }
    const side = avail - (cw + chromeW);
    const portrait = this.vh >= this.vw;
    if (side >= 320 || portrait || avail - chromeW - 360 >= cw * 0.7) {
      const autoW = Math.round(Math.max(side >= 320 ? Math.min(side, 900) : 380, 320));
      const lw = this.dockW ? Math.min(Math.max(280, this.dockW), Math.max(280, avail - 200)) : autoW;
      r.classList.remove('log-bottom');
      this.vlog.style.width = lw + 'px';
      r.style.width = Math.round(Math.min(avail, cw + chromeW + lw)) + 'px';
    } else {
      r.classList.add('log-bottom');
      this.vlog.style.width = '';
      r.style.width = Math.round(avail) + 'px';
    }
  }

  onText(m) {
    switch (m.type) {
      case 'status': if (!this.gotFrame) this.showOverlay(m.msg, { spin: true }); break;
      case 'viewers': this.onViewers(m); break;
      case 'busy': this.onBusy(m); break;
      // 画面全黑时查到的设备显示状态
      case 'secure': this.onSecure(m); break;
      // 服务端发来的简短提示，例如控制通道还在启动时点了画面
      case 'notice':
        if (this.ios && typeof m.msg === 'string' && (m.msg.includes('Display 1') || m.msg.includes('Display 2'))) {
          this.manualTurn = 0;
        }
        toast(m.msg); break;
      case 'meta': this.setDevNav(m.nav_buttons === true); if (m.device_name && !(typeof devAliasOf === 'function' && devAliasOf(this.dev))) this.nameEl.textContent = m.device_name; this.showOverlay(t('等待画面…'), { spin: true }); break;
      case 'session': {
        if (this.ios && this.rawW && this.rawH && (m.width > m.height) !== (this.rawW > this.rawH)) {
          this.manualTurn = 0;
        }
        this.rawW = m.width; this.rawH = m.height;
        const turn = this.ios ? ((this.streamRotation || 0) + (this.manualTurn || 0)) % 360 : 0;
        const w = turn % 180 ? m.height : m.width, ht = turn % 180 ? m.width : m.height;
        this.vw = w; this.vh = ht;
        // 会话实际使用的参数（由第一个观看者的设置决定）
        this.sessionOpts = m.opts || null;
        if (this.canvas.width !== w || this.canvas.height !== ht) { this.canvas.width = w; this.canvas.height = ht; }
        this.fit();
        break;
      }
      case 'error': this.lastError = m.msg; break;
      case 'audio':
        if (m.state === 'on') { if (this.audioOut) this.audioOut.close(); this.audioOut = new AudioOut(m.codec === 'raw' ? 'raw' : 'opus'); this.audioBtn.title = t('转发声音'); }
        else { toast(m.msg, { ms: 5000 }); this.audioBtn.title = m.msg; this.audioBtn.classList.remove('on'); }
        break;
      case 'log': if (this.ios && /HID|DDI|剪贴板|Pasteboard|keyboard/i.test(m.msg) && Date.now() - (this.iosWarnAt || 0) > 5000) { this.iosWarnAt = Date.now(); toast(m.msg); } console.log('[' + this.dev.serial + ']', m.msg); break;
      case 'rotation':
        this.streamRotation = ((Number(m.rotation) || 0) % 360 + 360) % 360;
        if (this.rawW && this.rawH) {
          const turn = ((this.streamRotation || 0) + (this.manualTurn || 0)) % 360;
          const w = turn % 180 ? this.rawH : this.rawW, ht = turn % 180 ? this.rawW : this.rawH;
          this.vw = w; this.vh = ht; this.fit();
        }
        break;
      case 'agent': this.onAgent(m); break;
      case 'clipboard': {
        const manual = this.clipRequestedAt && Date.now() - this.clipRequestedAt < 5000;
        this.clipRequestedAt = 0;
        // 手机剪贴板同步到电脑：手动读取时总是提示，自动同步时默认静默（设置里开了“剪贴板同步时提示”才提示）
        if (navigator.clipboard && isSecureContext) {
          navigator.clipboard.writeText(m.text).then(() => {
            if (manual || pref.get('clipnote', '0') === '1') toast(t('已同步手机剪贴板'));
          }, () => { if (manual && m.text) copyText(m.text); });
        } else if (manual && m.text) {
          copyText(m.text);
        }
        break;
      }
    }
  }

  /** 谁在看、谁在操作 */
  onViewers(m) {
    if (m.you) this.vid = m.you;
    const list = Array.isArray(m.list) ? m.list : [];
    const name = x => (x && x.name) || '?';
    this.eyeNum.textContent = String(list.length);
    this.eyeEl.hidden = list.length < 2;
    const ctl = m.controller && m.controller !== 'ai' && m.controller !== this.vid ? (m.controller_name || '?') : null;
    this.eyeEl.title = list.filter(x => x && x.id !== this.vid).map(name).join('\n');
    // AI 控制时不显示这条（已经有 AI 提示条了）
    this.ctlBar.hidden = !ctl;
    if (ctl) this.ctlBar.textContent = t('{0} 正在操作', ctl);
  }
  /** 别人正在操作，这条输入被丢弃：同一 Viewer 3 秒内最多提示一次 */
  onBusy(m) {
    const now = Date.now();
    if (now - this.busyAt < 3000) return;
    this.busyAt = now;
    toast(t('{0} 正在操作', (m && m.by) || '?'), { ms: 2000 });
  }

  ensureDecoder() {
    if (this.decoder && this.decoder.state !== 'closed') return;
    this.decoder = new VideoDecoder({
      output: f => this.onFrame(f),
      error: e => {
        this.decoderReady = false; this.needKey = true;
        if (this.ios) this.iosError(e);
        else this.requestKeyFrame();
      },
    });
  }
  requestKeyFrame() {
    const now = performance.now();
    if (now - this.lastKeyReq < 1000) return;
    this.lastKeyReq = now;
    this.send({ t: 'cmd', name: 'reset_video' });
  }
  iosError(e) {
    const isHevc = /^(?:hev1|hvc1)\./i.test(this.iosConfig?.codec || '');
    if (isHevc && !this.gotFrame && !this.hevcFallbackTried) {
      HEVC_OK = false;
      this.hevcFallbackTried = true;
      this.showOverlay(t('正在切换 H.264 兼容模式…'), { spin: true });
      this.reconnect(true);
      return;
    }
    this.iosDecodeFailed = true;
    this.setDot('warn');
    const hint = isHevc && !this.gotFrame
      ? '\n' + t('Windows 请确认已安装微软商店的「HEVC 视频扩展」，或改用支持 HEVC 的浏览器。')
      : '';
    this.showOverlay(t('解码器不支持此视频：') + (e?.message || e) + hint, { retry: true });
  }
  iosStreamMode() {
    const codec = this.iosConfig?.codec;
    if (!codec) return null;
    if (/^hev1\./i.test(codec)) return {
      label: 'HEVC',
      warn: false,
      title: t('iOS 硬件 HEVC 视频流'),
    };
    if (/^avc1\./i.test(codec)) return this.iosConfig?.transcoded
      ? {
        label: 'H.264',
        warn: false,
        title: t('iOS HEVC 已在服务端转为 H.264 兼容流'),
      }
      : {
        label: 'USB H.264',
        warn: false,
        title: t('iOS USB 硬件 H.264 视频流'),
      };
    if (codec === 'image') return {
      label: t('截图模式 (低帧率)'),
      warn: true,
      title: t('iOS 18–26 在 Windows/Linux 上未开放高速视频流，当前使用系统截图帧传输（帧率较低）'),
    };
    return { label: codec, warn: false, title: codec };
  }
  updateIosMode() {
    if (!this.modeEl) return;
    const m = this.ios ? this.iosStreamMode() : null;
    this.modeEl.hidden = !m;
    if (!m) return;
    this.modeEl.textContent = m.label;
    this.modeEl.title = m.title;
    this.modeEl.style.color = m.warn ? 'var(--warn)' : 'var(--accent)';
    this.modeEl.style.background = m.warn ? 'rgba(214,160,60,.16)' : 'var(--active)';
    this.modeEl.style.cursor = m.warn ? 'pointer' : '';
    this.modeEl.onclick = m.warn ? () => iosSetup(this.host, this.dev) : null;
  }
  configureIOS(data) {
    try {
      const cfg = JSON.parse(new TextDecoder().decode(data)), old = this.iosConfig;
      this.iosConfig = cfg;
      this.updateIosMode();
      if (cfg.codec === 'image') {
        if (this.decoder && this.decoder.state !== 'closed') this.decoder.close();
        this.decoder = null; this.decoderReady = this.iosDecodeFailed = false;
        if (old && old.codec !== 'image') this.gotFrame = false;
        return;
      }
      if (this.decoderReady && old?.codec === cfg.codec && (old?.description || '') === (cfg.description || '')) return;
      this.ensureDecoder();
      const decCfg = { codec: cfg.codec, optimizeForLatency: true };
      if (cfg.description) {
        const bin = atob(cfg.description);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        decCfg.description = bytes;
      }
      this.decoder.configure(decCfg);
      this.decoderReady = true; this.needKey = true;
      if (/^(?:hev1|hvc1)\./i.test(cfg.codec) && typeof VideoDecoder?.isConfigSupported === 'function') {
        const expected = cfg.codec;
        VideoDecoder.isConfigSupported(decCfg).then(res => {
          if (res && !res.supported && !this.closed && !this.gotFrame && this.iosConfig?.codec === expected) {
            this.iosError(new Error(t('当前系统或浏览器缺少 HEVC 解码支持')));
          }
        }).catch(() => {});
      }
    } catch (e) { this.iosError(e); }
  }
  async decodeImage(data) {
    this.nextImage = data;
    if (this.decodingImage) return;
    this.decodingImage = true;
    try {
      while (this.nextImage) {
        const ws = this.ws, bytes = this.nextImage;
        this.nextImage = null;
        const f = await createImageBitmap(new Blob([bytes]));
        if (!this.closed && this.ws === ws) this.onFrame(f);
        else f.close();
      }
    } catch (e) { this.iosError(e); }
    finally { this.decodingImage = false; }
  }
  onBinary(buf) {
    if ((!this.ios && !window.VideoDecoder) || buf.byteLength < 9 || (this.iosDecodeFailed && !(new Uint8Array(buf)[0] & 1))) return;
    this.bytes += buf.byteLength;
    const dv = new DataView(buf);
    const flags = dv.getUint8(0);
    const pts = Number(dv.getBigUint64(1));
    let data = new Uint8Array(buf, 9);
    if (flags & 4) { if (this.audioOut) this.audioOut.packet(!!(flags & 1), pts, data); return; }
    if (this.ios && (flags & 1)) return this.configureIOS(data);
    // 页面在后台超过 3 秒：视频不再解码（录屏时继续录），回前台重新要关键帧
    if (hiddenSince && !this.recording && Date.now() - hiddenSince > 3000) { this.needKey = true; return; }
    if (this.iosConfig?.codec === 'image') return this.decodeImage(data);
    if (flags & 1) {
      this.pendingConfig = data;
      this.ensureDecoder();
      try { this.decoder.configure({ codec: avcCodecString(data) || 'avc1.42E01F', optimizeForLatency: true }); this.decoderReady = true; }
      catch (e) { this.showOverlay(t('解码器不支持此视频：') + e.message, { retry: true }); }
      return;
    }
    let isKey = !!(flags & 2);
    if (this.pendingConfig) {
      const merged = new Uint8Array(this.pendingConfig.length + data.length);
      merged.set(this.pendingConfig); merged.set(data, this.pendingConfig.length);
      data = merged; isKey = true; this.pendingConfig = null;
    }
    if (!this.decoderReady) { this.requestKeyFrame(); return; }
    if (this.needKey && !isKey) { this.requestKeyFrame(); return; }
    if (!isKey && this.decoder.decodeQueueSize > 8) { this.needKey = true; this.requestKeyFrame(); return; }
    this.needKey = false;
    try { this.decoder.decode(new EncodedVideoChunk({ type: isKey ? 'key' : 'delta', timestamp: pts, data })); }
    catch { this.needKey = true; this.requestKeyFrame(); }
  }
  onFrame(frame) {
    if (this.pendingFrame) this.pendingFrame.close();
    this.pendingFrame = frame;
    // Single visible stream: submit immediately instead of waiting a whole vsync.
    // Multiple streams keep just their newest frame for the next paint.
    if (!this.raf && viewers.size <= 1 && !document.hidden) this.draw();
    else if (!this.raf) this.raf = requestAnimationFrame(() => this.draw());
  }
  draw() {
    this.raf = 0;
    const f = this.pendingFrame; if (!f) return;
    this.pendingFrame = null;
    const fw = f.displayWidth || f.width, fh = f.displayHeight || f.height;
    if (this.ios && this.rawW && this.rawH && (fw > fh) !== (this.rawW > this.rawH)) {
      this.manualTurn = 0;
    }
    this.rawW = fw; this.rawH = fh;
    const turn = ((this.streamRotation || 0) + (this.manualTurn || 0)) % 360;
    this.iosRotation = (360 + turn) % 360;
    const w = turn % 180 ? fh : fw, ht = turn % 180 ? fw : fh;
    if (this.canvas.width !== w || this.canvas.height !== ht) { this.canvas.width = w; this.canvas.height = ht; this.vw = w; this.vh = ht; this.fit(); }
    if (!this.vw) { this.vw = w; this.vh = ht; }
    try {
      if (turn) {
        this.ctx.save();
        this.ctx.translate(w / 2, ht / 2);
        this.ctx.rotate(turn * Math.PI / 180);
        this.ctx.translate(-fw / 2, -fh / 2);
      }
      this.ctx.drawImage(f, 0, 0, fw, fh);
    } finally { if (turn) this.ctx.restore(); f.close(); }
    if (this.pov) pluginOverlayPaint(this);
    this.frames++;
    if (!this.overlay.classList.contains('hide')) this.overlay.classList.add('hide');
    if (!this.gotFrame) { this.gotFrame = true; this.fails = 0; this.setDot('ok'); this.readVol(); }
    if (!this.ios) this.scheduleBlackCheck();
  }

  // A readback can stall the GPU. Coalesce checks but always sample the final
  // frame, even when the device stops encoding on a static secure surface.
  scheduleBlackCheck() {
    const now = performance.now();
    if (this.nextBlack > now) {
      if (!this.blackTimer) this.blackTimer = setTimeout(() => {
        this.blackTimer = 0;
        this.scheduleBlackCheck();
      }, Math.ceil(this.nextBlack - now));
      return;
    }
    clearTimeout(this.blackTimer);
    this.blackTimer = 0;
    this.trackBlack();
    this.nextBlack = now + (this.blackFrames && this.blackFrames < 12 ? 16 : viewers.size > 3 ? 350 : 125);
    if (this.blackFrames && this.blackFrames < 12) {
      this.blackTimer = setTimeout(() => { this.blackTimer = 0; this.scheduleBlackCheck(); }, 20);
    }
  }

  // ---- 画面被系统隐藏时的提示 ----
  /** 画面连续全黑：问后端设备是不是停在密码、支付等安全窗口上（这类窗口系统不给投屏，画面就成了黑的） */
  trackBlack() {
    // 缩小到 32×32，单次读取 4 KiB RGBA
    if (!this.blackCv) { this.blackCv = document.createElement('canvas'); this.blackCv.width = this.blackCv.height = 32; this.blackG = this.blackCv.getContext('2d', { alpha: false, willReadFrequently: true }); }
    this.blackG.drawImage(this.canvas, 0, 0, 32, 32);
    const d = this.blackG.getImageData(0, 0, 32, 32).data;
    let black = true;
    for (let i = 0; i < d.length; i += 4) if (d[i] + d[i + 1] + d[i + 2] > 24) { black = false; break; }
    this.blackFrames = black ? (this.blackFrames || 0) + 1 : 0;
    if (!black) { this.secureAt = 0; this.hideSecure(); return; }
    // 连续全黑 12 次采样（约 0.2–1 秒）才去问；之后每 2 秒问一次，画面恢复就停
    const now = Date.now();
    if (this.blackFrames < 12 || now - (this.secureAt || 0) < 2000) return;
    this.secureAt = now;
    this.send({ t: 'secure' });
  }
  onSecure(m) {
    // 画面已经不黑了（回复来得晚）：不显示
    if (!this.blackFrames) return;
    const state = m.state;
    const secure = state === 'secure' || state === 'locked';
    this.secureEl.hidden = !secure;
    if (!secure) return;
    this.secureEl.replaceChildren(h('span', { html: svg('lock') }).firstChild, h('span', {},
      state === 'locked' ? t('手机正在显示锁屏密码界面，画面已由系统隐藏，不是故障。在电脑上输入密码或直接操作手机解锁后，画面会自动恢复。')
                        : t('手机正在显示密码、支付等安全界面，画面已由系统隐藏，不是故障。键盘输入和点击一般仍然有效；如果输完还要点“确定”，可以按回车或照常点击试试，画面会在安全界面关闭后恢复。')));
  }
  hideSecure() { if (!this.secureEl.hidden) this.secureEl.hidden = true; }
  updateStat() {
    const now = performance.now(), seconds = Math.max(0.001, (now - this.statStart) / 1000);
    this.statStart = now;
    if (!this.gotFrame) { this.statEl.textContent = ''; this.frames = this.bytes = 0; return; }
    this.statEl.textContent = Math.round(this.frames / seconds) + ' fps';
    const mode = this.ios ? this.iosStreamMode() : null;
    this.statEl.title = [mode && mode.label, `${this.vw}×${this.vh}`, `${(this.bytes * 8 / seconds / 1e6).toFixed(1)} Mbps`].filter(Boolean).join(' · ');
    this.frames = 0; this.bytes = 0;
  }

  /** 把文字输入到设备：ASCII 直接注入按键，其他文字（中文、emoji…）通过剪贴板粘贴；鸿蒙没有剪贴板通道，一律直接输入 */
  typeText(text) {
    if (!text) return;
    if (this.ios || this.harmony || /^[ -~]*$/.test(text)) { this.send({ t: 'text', text }); return; }
    this.send({ t: 'clipboard', text, paste: true });
  }
  sendRaw(obj) { if (this.ws && this.ws.readyState === 1) this.ws.send(JSON.stringify(obj)); }
  send(obj) { this.sendRaw(obj); }
  /** 群控同步到这台设备时，在落点显示扩散圈（fx/fy 为画面比例坐标） */
  syncMark(fx, fy) {
    const sr = this.canvas.parentElement.getBoundingClientRect(), cr = this.canvas.getBoundingClientRect();
    if (!cr.width || !(fx >= 0 && fx <= 1 && fy >= 0 && fy <= 1)) return;
    const el = h('div', { class: 'aitap synctap' });
    el.style.left = (cr.left - sr.left + fx * cr.width) + 'px';
    el.style.top = (cr.top - sr.top + fy * cr.height) + 'px';
    this.canvas.parentElement.append(el);
    setTimeout(() => el.remove(), 600);
  }

  // ---- AI Agent 操作提示 ----
  onAgent(m) {
    if (m.action === 'paused' || m.action === 'resumed') { this.aiPaused = m.action === 'paused'; this.showAgent(); return; }
    if (m.action === 'blocked') { this.aiPaused = true; this.showAgent(t('AI 想继续操作，已被暂停')); return; }
    if (m.action === 'tap' && m.x != null) this.aiMark(m.x, m.y);
    if (m.action === 'swipe' && m.x != null) this.aiMark(m.x, m.y, m.x2, m.y2);
    this.showAgent(m.label || '');
  }
  showAgent(label) {
    if (label !== undefined) this.aiLabel.textContent = label;
    this.aiBar.hidden = false;
    this.aiBar.classList.toggle('paused', !!this.aiPaused);
    this.aiBtn.textContent = this.aiPaused ? t('继续') : t('暂停');
    if (this.aiPaused && !label) this.aiLabel.textContent = t('已暂停，AI 只能读取画面');
    this.root.classList.toggle('ai-active', !this.aiPaused);
    clearTimeout(this.aiTimer);
    // 暂停时一直显示；否则最后一次操作 15 秒后隐藏
    if (!this.aiPaused) this.aiTimer = setTimeout(() => { this.aiBar.hidden = true; this.root.classList.remove('ai-active'); }, 15000);
  }
  async setAgentPaused(p) {
    try {
      await api('/api/agent/pause?peer=' + encodeURIComponent(this.host.id), { method: 'POST', body: JSON.stringify({ serial: this.dev.serial, paused: p }) });
      this.aiPaused = p; this.showAgent(p ? undefined : t('已继续'));
    } catch (e) { toast(e.message, { kind: 'bad' }); }
  }
  /** 在画面上标出 AI 的点击（或滑动）位置；x、y 为相对画面的比例 */
  aiMark(x, y, x2, y2) {
    const sr = this.canvas.parentElement.getBoundingClientRect(), cr = this.canvas.getBoundingClientRect();
    if (!cr.width) return;
    const at = (fx, fy) => [cr.left - sr.left + fx * cr.width, cr.top - sr.top + fy * cr.height];
    const [l, tp] = at(x, y);
    const el = h('div', { class: 'aitap' + (x2 != null ? ' move' : '') });
    el.style.left = l + 'px'; el.style.top = tp + 'px';
    this.canvas.parentElement.append(el);
    if (x2 != null) {
      const [l2, t2] = at(x2, y2);
      requestAnimationFrame(() => requestAnimationFrame(() => { el.style.left = l2 + 'px'; el.style.top = t2 + 'px'; el.style.opacity = '0'; }));
    }
    setTimeout(() => el.remove(), 1200);
  }

  togglePerf() {
    this.perfOn = !this.perfOn;
    this.perfBtn.classList.toggle('on', this.perfOn);
    this.perfEl.hidden = !this.perfOn;
    this.closePerf();
    if (this.perfOn) { this.perfHist = []; pluginPerfStart(this); this.perfEl.replaceChildren(h('div', { class: 'pk' }, t('正在读取性能数据…'))); this.openPerf(); }
    else pluginPerfStop(this);
  }
  closePerf() { if (this.perfWs) { const w = this.perfWs; this.perfWs = null; try { w.close(); } catch {} } clearTimeout(this.perfRetry); }
  openPerf() {
    const p = new URLSearchParams({ serial: this.dev.serial, peer: this.host.id, lang: LANG });
    const tk = pref.get('token', ''); if (tk) p.set('token', tk);
    const ws = this.perfWs = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws/perf?' + p);
    ws.onmessage = e => {
      if (this.perfWs !== ws) return;
      const m = JSON.parse(e.data);
      if (m.type === 'perf') this.renderPerf(m);
      else if (m.msg) this.perfEl.replaceChildren(h('div', { class: 'pk err' }, m.msg));
    };
    // 断开后（设备暂时断线等）每 3 秒重试，直到关闭浮层
    ws.onclose = () => {
      if (this.perfWs !== ws) return;
      this.perfWs = null;
      if (this.perfOn && !this.closed) this.perfRetry = setTimeout(() => { if (this.perfOn && !this.perfWs && !this.closed) this.openPerf(); }, 3000);
    };
  }
  renderPerf(m) {
    const hist = this.perfHist;
    if (m.fps != null) { hist.push(m.fps); if (hist.length > 40) hist.shift(); }
    const n = v => v == null ? '–' : (v < 10 && v % 1 ? v.toFixed(1) : Math.round(v));
    const row = (k, v, cls) => h('div', { class: 'pr' + (cls ? ' ' + cls : '') }, h('span', { class: 'pl' }, k), h('span', {}, v));
    const pair = (a, b) => [a, b].filter(Boolean).join(' · ') || '–';
    let spark = null;
    if (hist.length > 1) {
      const max = Math.max(60, ...hist), w = 60, ht = 14, step = w / 39;
      const pts = hist.map((v, i) => (w - (hist.length - 1 - i) * step).toFixed(1) + ',' + (ht - 1 - v / max * (ht - 2)).toFixed(1)).join(' ');
      spark = h('span', { html: `<svg viewBox="0 0 ${w} ${ht}" fill="none" stroke="#7aa7ff" stroke-width="1.2" stroke-linejoin="round"><polyline points="${pts}"/></svg>` }).firstChild;
    }
    const temp = m.cpu_temp ?? m.batt_temp;
    this.perfEl.replaceChildren(...[
      h('div', { class: 'pk' }, m.pkg || '—'),
      h('div', { class: 'pr' }, h('span', { class: 'pl' }, 'FPS'), h('b', {}, n(m.fps)), spark),
      row('CPU', pair(m.app_cpu != null && t('应用') + ' ' + n(m.app_cpu) + '%', m.cpu != null && t('整机') + ' ' + n(m.cpu) + '%')),
      row(t('内存'), pair(m.app_mem != null && t('应用') + ' ' + m.app_mem + ' MB', m.mem_total && t('整机') + ' ' + Math.round(m.mem_used / m.mem_total * 100) + '%')),
      row(t('温度'), pair(m.cpu_temp != null && 'CPU ' + Math.round(m.cpu_temp) + '°C', m.batt_temp != null && t('电池') + ' ' + m.batt_temp.toFixed(1) + '°C'), temp >= 55 ? 'bad' : temp >= 45 ? 'warn' : ''),
      row(t('电量'), m.level == null ? '–' : m.level + '%' + (m.charging ? ' · ' + t('充电中') : ''), m.level != null && m.level <= 15 && !m.charging ? 'warn' : ''),
      // 插件指标（每 2 秒拉一次 /api/plugins/metrics）
      this.plugPerfBox || null,
    ].filter(Boolean));
  }
  pressKey(code, meta = 0) { this.send({ t: 'key', action: 0, code, meta }); this.send({ t: 'key', action: 1, code, meta }); }
  toggleTyping() {
    const show = !this.typing.classList.contains('show');
    this.typing.classList.toggle('show', show);
    this.kbBtn.classList.toggle('on', show);
    if (show) this.textInput.focus(); else this.canvas.focus({ preventScroll: true });
  }
  async paste() {
    let text = null;
    try { if (navigator.clipboard && isSecureContext) text = await navigator.clipboard.readText(); } catch {}
    if (text === null) text = await promptDialog(t('粘贴到手机'), t('浏览器无法读取剪贴板，请在这里粘贴内容。'), { okText: t('发送') });
    if (text) this.send({ t: 'clipboard', text, paste: true });
  }
  async screenshot() {
    if (!this.gotFrame) return;
    this.canvas.toBlob(async b => {
      if (!b) return;
      try {
        const device = this.dev.model || this.dev.serial;
        const item = await api('/api/media/shot?device=' + encodeURIComponent(device), { method: 'POST', headers: { 'content-type': 'image/png' }, body: b });
        // 只保留一条带“查看”按钮的提示
        galleryHint(item, this.canvas, b);
      } catch (e) { toast(t('截图失败：') + e.message, { kind: 'bad', ms: 4000 }); }
    }, 'image/png');
  }
  fullscreen() {
    this.closePanel();
    if (document.fullscreenElement) document.exitFullscreen();
    else if (this.root.requestFullscreen) this.root.requestFullscreen().catch(() => {});
  }

  // ---------------- 录屏 ----------------
  toggleRecord() {
    if (this.recording) this.stopRecord();
    else this.startRecord();
  }

  /** 录屏帧率：设置里选的 15 / 30 / 60 */
  recFps() {
    const f = parseInt(pref.get('rec_fps', '30'), 10);
    return [15, 30, 60].includes(f) ? f : 30;
  }

  /** 暂停 / 继续录屏；暂停的时间不计入时长 */
  toggleRecPause() {
    if (!this.recording || !this.recorder) return;
    if (this.recPaused) {
      this.recorder.resume();
      this.recPausedMs += Date.now() - this.recPauseAt;
      this.recPaused = false;
      toast(t('继续录屏'));
    } else {
      this.recorder.pause();
      this.recPauseAt = Date.now();
      this.recPaused = true;
      toast(t('已暂停录屏'));
    }
    this.recPauseBtn.innerHTML = svg(this.recPaused ? 'play' : 'pause');
    this.recPauseBtn.title = this.recPaused ? t('继续录屏') : t('暂停录屏');
    this.recPauseBtn.classList.toggle('on', this.recPaused);
    this.recEl.classList.toggle('paused', this.recPaused);
    this.updateRecTimer();
  }

  async startRecord() {
    if (!this.gotFrame || this.recording || this.recFinishing) return;
    if (!window.MediaRecorder) { toast(t('当前浏览器不支持录屏')); return; }
    let mime = null, ext = 'webm';
    const cands = [
      ['video/mp4;codecs=avc1', 'mp4'], ['video/mp4', 'mp4'],
      ['video/webm;codecs=vp9,opus', 'webm'], ['video/webm', 'webm'],
    ];
    for (const [m, e] of cands) { if (MediaRecorder.isTypeSupported(m)) { mime = m; ext = e; break; } }
    if (!mime) { toast(t('当前浏览器不支持录屏')); return; }

    let recId;
    try {
      const device = this.dev.model || this.dev.serial;
      const r = await api('/api/media/rec/start?device=' + encodeURIComponent(device) + '&ext=' + ext, { method: 'POST', body: '{}' });
      recId = r.id;
    } catch (e) { toast(e.message, { kind: 'bad' }); return; }

    const stream = this.canvas.captureStream(this.recFps());
    if (this.audioOut && this.audioOut.capture) {
      this.audioOut.capture.stream.getAudioTracks().forEach(tr => stream.addTrack(tr));
    }
    this.recStream = stream;
    this.recId = recId; this.recExt = ext;
    this.recQueue = Promise.resolve(); this.recSeq = 0;
    this.recFinishing = false;
    this.recFailed = false;

    let queuedBytes = 0;
    this.recorder = new MediaRecorder(stream, { mimeType: mime });
    this.recorder.ondataavailable = e => {
      if (e.data && e.data.size && !this.recFailed) {
        // Stop a slow upload before queued blobs can exhaust the renderer heap.
        if (queuedBytes + e.data.size > 32 * 1024 * 1024) {
          this.recFailed = true;
          if (this.recording) this.stopRecord();
          return;
        }
        queuedBytes += e.data.size;
        const seq = this.recSeq++;
        this.recQueue = this.recQueue.then(() => this.uploadChunk(seq, e.data)).catch(err => {
          // 任一分块失败就停止，保存已上传的部分
          if (!this.recFailed) {
            this.recFailed = true;
            this.stopRecord();
          }
        }).finally(() => { queuedBytes -= e.data.size; });
      }
    };
    this.recorder.onerror = () => { this.abortRecord(); };
    this.recorder.start(1000);

    this.recording = true;
    this.recPaused = false; this.recPausedMs = 0;
    this.recBtn.classList.add('rec');
    this.recBtn.innerHTML = svg('stop');
    this.recBtn.title = t('停止录屏');
    this.recPauseBtn.hidden = false;
    this.recPauseBtn.innerHTML = svg('pause');
    this.recPauseBtn.title = t('暂停录屏');
    this.recPauseBtn.classList.remove('on');
    this.recStart = Date.now();
    this.updateRecTimer();
    this.recTimer = setInterval(() => this.updateRecTimer(), 1000);
    toast(t('开始录屏'));
  }

  uploadChunk(seq, blob) {
    return api('/api/media/rec/' + encodeURIComponent(this.recId) + '?seq=' + seq, {
      method: 'POST', headers: { 'content-type': 'application/octet-stream' }, body: blob,
    });
  }

  updateRecTimer() {
    if (!this.recording) return;
    const paused = this.recPausedMs + (this.recPaused ? Date.now() - this.recPauseAt : 0);
    const s = Math.floor((Date.now() - this.recStart - paused) / 1000);
    const mm = String(Math.floor(s / 60)).padStart(2, '0');
    const ss = String(s % 60).padStart(2, '0');
    this.recEl.textContent = mm + ':' + ss;
    this.recEl.hidden = false;
  }

  async stopRecord() {
    if (!this.recording && !this.recFinishing) return;
    this.recording = false; this.recPaused = false;
    clearInterval(this.recTimer); this.recTimer = null;
    this.recBtn.classList.remove('rec');
    this.recBtn.innerHTML = svg('record');
    this.recBtn.title = t('录制屏幕');
    this.recEl.hidden = true; this.recEl.classList.remove('paused');
    this.recPauseBtn.hidden = true;
    const rec = this.recorder;
    if (!rec) { this.recFinishing = false; return; }
    this.recFinishing = true;
    await new Promise(res => { rec.onstop = res; try { rec.stop(); } catch { res(); } });
    // 等所有分块上传完
    await this.recQueue;
    const id = this.recId;
    this.recorder = null; this.recId = null;
    if (this.recStream) { this.recStream.getTracks().forEach(t => t.stop()); this.recStream = null; }
    const failed = this.recFailed;
    this.recFailed = false;
    try {
      const item = await api('/api/media/rec/' + encodeURIComponent(id) + '/finish', { method: 'POST', body: '{}' });
      if (failed) toast(t('录屏上传失败，已保存已上传的部分'), { kind: 'bad', ms: 5000 });
      else galleryHint(item);
    } catch (e) { toast(t('录屏保存失败：') + e.message, { kind: 'bad', ms: 4000 }); }
    this.recFinishing = false;
  }

  abortRecord() {
    if (!this.recId) return;
    const id = this.recId; this.recId = null;
    this.recording = false; this.recFinishing = false; this.recPaused = false;
    clearInterval(this.recTimer); this.recTimer = null;
    this.recBtn.classList.remove('rec');
    this.recBtn.innerHTML = svg('record');
    this.recBtn.title = t('录制屏幕');
    this.recEl.hidden = true; this.recEl.classList.remove('paused');
    this.recPauseBtn.hidden = true;
    if (this.recorder) { try { this.recorder.stop(); } catch {} this.recorder = null; }
    if (this.recStream) { this.recStream.getTracks().forEach(t => t.stop()); this.recStream = null; }
    api('/api/media/rec/' + encodeURIComponent(id), { method: 'DELETE' }).catch(() => {});
  }

  /** 拖到画面上的文件传到哪里：这台设备的文件面板打开过就用它当前的目录，否则是下载目录（鸿蒙设备只有“文档”目录，iOS 由服务端选默认目录） */
  dropDir() {
    if (this.harmony) return '';
    if (this.ios) return this.files ? this.files.path : '';
    return this.files ? this.files.path : '/sdcard/Download';
  }
  /** 拖文件进来时的提示 */
  dropHint() {
    if (this.ios) return this.files ? t('松开以安装 IPA 或传到 {0}', this.files.path) : t('松开以安装 IPA 或传到手机');
    return this.harmony ? t('松开以安装 APK / HAP 或传到手机') : t('松开以安装 APK 或传到 {0}', this.dropDir());
  }
  /** 松开后的安装 / 传输一个接一个进行，进度和结果都显示在画面上 */
  upload(files) {
    const run = () => this.sendFiles(files);
    this.uploadChain = (this.uploadChain || Promise.resolve()).then(run, run);
  }
  async sendFiles(files) {
    const dir = this.dropDir();
    for (const f of files) {
      const apk = !this.ios && /\.apk$/i.test(f.name);
      const ipa = this.ios && /\.ipa$/i.test(f.name);
      const hap = this.harmony && /\.(hap|hsp)$/i.test(f.name);
      // 鸿蒙设备装 APK 用时长，后台会报告进行到哪一步；.hap/.hsp 直接经 hdc install 安装
      const stage = apk && this.harmony ? await installStage(this.host.id, this.dev.serial, f.name, text => { if (this.dropEl.classList.contains('busy')) this.dropTxt.textContent = text; }) : null;
      this.dropShow('busy', (((apk && !this.harmony) || hap || ipa ? t('正在安装 ') : t('正在传输 ')) + f.name + '…'));
      // 有的手机要在设备上点“安装”，稍久时提醒一句
      const hint = setTimeout(() => { if ((apk || hap) && !stage && this.dropEl.classList.contains('busy')) this.dropTxt.textContent = t('设备上如出现安装提示，请点“允许”'); }, 10000);
      try {
        const qs = new URLSearchParams({ serial: this.dev.serial, peer: this.host.id, name: f.name, lang: LANG });
        if (stage) qs.set('job', stage.job);
        if (!apk && !hap && !ipa && dir) qs.set('dir', dir);
        const r = await fetch(withToken('/api/push?' + qs), { method: 'POST', body: f });
        const j = await r.json().catch(() => ({}));
        if (!r.ok) throw new Error(j.error || ('HTTP ' + r.status));
        this.dropShow('ok', j.msg || t('完成'));
      } catch (e) {
        // 鸿蒙设备安装出错时，原因里已经写了接下来该怎么做
        this.dropShow('bad', apk && !this.harmony ? installError(e.message) : (ipa ? t('安装失败：') : (this.harmony && (apk || hap) ? '' : t('传输失败：'))) + e.message, e.message);
      }
      clearTimeout(hint);
      if (stage) stage.stop();
    }
  }
  /** 画面上的提示：state 为 busy（进行中）/ ok / bad，空字符串为隐藏；失败时多留一会儿，点一下关掉 */
  dropShow(state, text, title) {
    clearTimeout(this.dropTimer);
    this.dropEl.className = 'drop' + (state ? ' on ' + state : '');
    this.dropEl.title = title || '';
    if (text) this.dropTxt.textContent = text;
    this.dropIco.innerHTML = svg(state === 'bad' ? 'alert' : 'check');
    const ms = state === 'ok' ? 2500 : state === 'bad' ? 12000 : 0;
    if (ms) this.dropTimer = setTimeout(() => this.dropShow(''), ms);
  }
  bindDrop() {
    // 只有拖到画面区域才是“安装 APK / 传到手机”；拖到文件面板等其他区域由它们自己处理
    const zone = this.root.querySelector('.screen');
    const r = this.root;
    let depth = 0;
    const isFiles = e => e.dataTransfer && [...e.dataTransfer.types].includes('Files');
    zone.addEventListener('dragenter', e => { if (isFiles(e)) { depth++; this.dropTxt.textContent = this.dropHint(); r.classList.add('dropping'); } });
    zone.addEventListener('dragleave', () => { if (--depth <= 0) { depth = 0; r.classList.remove('dropping'); } });
    zone.addEventListener('dragover', e => { if (isFiles(e)) { e.preventDefault(); e.dataTransfer.dropEffect = 'copy'; } });
    // 拖放被取消（Esc、拖出窗口）时浏览器不一定发 dragleave：任何地方 drop / dragend 后都清掉提示
    const reset = () => { depth = 0; r.classList.remove('dropping'); };
    addEventListener('drop', reset, true);
    addEventListener('dragend', reset, true);
    document.addEventListener('dragleave', e => { if (!e.relatedTarget) reset(); });
    zone.addEventListener('drop', e => {
      if (!isFiles(e)) return;
      e.preventDefault(); e.stopPropagation(); depth = 0; r.classList.remove('dropping');
      const files = [...(e.dataTransfer.files || [])];
      if (files.length) this.upload(files);
    });
  }

  pos(e) {
    const r = this.canvas.getBoundingClientRect();
    const x = Math.round((e.clientX - r.left) / r.width * this.vw);
    const y = Math.round((e.clientY - r.top) / r.height * this.vh);
    const w = this.vw, h = this.vh, u = Math.max(0, Math.min(w - 1, x)), v = Math.max(0, Math.min(h - 1, y));
    switch (this.iosRotation) {
      case 90: return { x: v, y: w - 1 - u, w: h, h: w };
      case 180: return { x: w - 1 - u, y: h - 1 - v, w, h };
      case 270: return { x: h - 1 - v, y: u, w: h, h: w };
      default: return { x: u, y: v, w, h };
    }
  }
  /** 导航胶囊：停手几秒后收回 */
  navRest() {
    clearTimeout(this.navTimer);
    this.navTimer = setTimeout(() => this.nav.classList.remove('open'), 3000);
  }
  bindInput(pill) {
    const c = this.canvas;
    const pid = e => e.pointerType === 'mouse' ? -2 : (e.pointerId % 0x7fffffff);
    const touch = (e, action) => {
      if (!this.vw) return;
      this.send({ t: 'touch', action, id: pid(e), ...this.pos(e), p: action === 1 ? 0 : (e.pressure || 1) });
    };
    if (pill) {
      // 碰画面时展开；收起时点胶囊只展开，这一次点击不触发按键
      let opening = false;
      this.nav.addEventListener('pointerdown', e => {
        if (e.button !== 0) return;
        opening = !this.nav.classList.contains('open');
        clearTimeout(this.navTimer);
        this.nav.classList.add('open');
      }, true);
      this.nav.addEventListener('click', e => {
        if (opening) { opening = false; e.stopImmediatePropagation(); }
        this.navRest();
      }, true);
    }
    c.addEventListener('pointerdown', e => {
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      e.preventDefault();
      if (pill) { clearTimeout(this.navTimer); this.nav.classList.add('open'); }
      if (!isMobile()) this.ime.focus({ preventScroll: true }); else c.focus({ preventScroll: true });
      c.setPointerCapture(e.pointerId);
      flushMoves();
      this.pointers.set(e.pointerId, true);
      touch(e, 0);
    });
    // 指针移动：每个指针只记住最后一个位置，每帧最多发一次
    const moves = new Map();
    let moveRaf = 0;
    const flushMoves = () => {
      if (moveRaf) { cancelAnimationFrame(moveRaf); moveRaf = 0; }
      if (!moves.size) return;
      const list = [...moves.values()];
      moves.clear();
      for (const ev of list) if (this.pointers.has(ev.pointerId)) touch(ev, 2);
    };
    c.addEventListener('pointermove', e => {
      if (!this.pointers.has(e.pointerId)) return;
      e.preventDefault();
      if (this.ws && this.ws.bufferedAmount > 65536) return;
      moves.set(e.pointerId, e);
      if (!moveRaf) moveRaf = requestAnimationFrame(flushMoves);
    });
    const up = e => {
      if (!this.pointers.has(e.pointerId)) return;
      flushMoves();
      this.pointers.delete(e.pointerId); touch(e, 1);
      if (pill && !this.pointers.size) this.navRest();
    };
    c.addEventListener('pointerup', up);
    c.addEventListener('pointercancel', up);
    c.addEventListener('contextmenu', e => { e.preventDefault(); this.send({ t: 'back', action: 0 }); this.send({ t: 'back', action: 1 }); });
    c.addEventListener('auxclick', e => { if (e.button === 1) { e.preventDefault(); this.pressKey(AKEY.HOME); } });
    c.addEventListener('wheel', e => {
      if (!this.vw) return;
      e.preventDefault();
      const k = e.deltaMode === 1 ? 1 / 3 : 1 / 100, cl = v => Math.max(-16, Math.min(16, v));
      this.send({ t: 'scroll', ...this.pos(e), hs: cl(-e.deltaX * k), vs: cl(-e.deltaY * k) });
    }, { passive: false });
    const keyMeta = e => (e.shiftKey ? 1 : 0) | ((e.ctrlKey || e.metaKey) ? 0x3000 : 0);
    const down = (e) => {
      if (e.isComposing || e.keyCode === 229) return;   // 输入法正在组词
      if (runHotkey(e, this)) return true;   // 设置里的快捷键
      if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 'v') { e.preventDefault(); this.paste(); return true; }
      if (e.key === 'Escape' && !document.fullscreenElement) { e.preventDefault(); this.pressKey(AKEY.BACK); return true; }
      if ((e.ctrlKey || e.metaKey) && !e.altKey && /^[a-z]$/i.test(e.key)) { e.preventDefault(); this.pressKey(29 + e.key.toLowerCase().charCodeAt(0) - 97, 0x3000 | (e.shiftKey ? 1 : 0)); return true; }
      const code = KEYMAP[e.key];
      if (code) {
        e.preventDefault();
        this.send({ t: 'key', action: 0, code, repeat: e.repeat ? 1 : 0, meta: keyMeta(e) });
        return true;
      }
      return false;
    };
    const keyUp = (e) => {
      const code = KEYMAP[e.key];
      if (code) { e.preventDefault(); this.send({ t: 'key', action: 1, code, meta: keyMeta(e) }); }
    };
    // 设备端输入框里输入文字：把已确定的文字发过去并清空，避免越积越多
    const flush = () => {
      const v = this.ime.value;
      if (!v) return;
      this.ime.value = '';
      this.typeText(v);
    };
    c.addEventListener('keydown', e => { if (down(e) && !isMobile()) return; });
    // 焦点落在工具栏按钮等地方时快捷键同样生效
    this.root.addEventListener('keydown', e => { if (e.target !== c && e.target !== ime) runHotkey(e, this); });
    c.addEventListener('keyup', keyUp);
    const ime = this.ime;
    ime.addEventListener('keydown', down);
    ime.addEventListener('keyup', keyUp);
    ime.addEventListener('input', (e) => { if (!e.isComposing) flush(); });
    // 输入法组词结束后补一次（部分输入法只发 compositionend）
    ime.addEventListener('compositionend', () => setTimeout(flush, 0));
    // 没有输入法时（例如直接敲键盘）也要把焦点留在 ime 上
    // 焦点落到画面本身时交给 ime（键盘、输入法都从这里进入）
    c.addEventListener('focus', () => { if (!isMobile()) ime.focus({ preventScroll: true }); });
  }
}

function openViewer(hst, dev) {
  const key = hst.id + '|' + dev.serial;
  if (isMobile()) document.body.classList.add('viewing');
  const existing = findViewer(hst, dev);
  if (existing) { existing.root.scrollIntoView({ behavior: 'smooth', block: 'nearest' }); return; }
  if (!window.VideoDecoder && dev.kind !== 'ios') { showNotice(); toast(t('当前浏览器无法解码视频')); document.body.classList.remove('viewing'); return; }
  const v = new Viewer(hst, dev);
  viewers.set(key, v);
  pluginViewerUpdate(v);
  $('#grid').append(v.root);
  afterViewersChange();
  history.replaceState(null, '', location.search + '#open=' + encodeURIComponent(hst.id) + '|' + encodeURIComponent(dev.serial));
  if (isMobile()) scrollTo(0, 0);
}

function afterViewersChange() {
  $('#placeholder').style.display = viewers.size ? 'none' : '';
  if (!viewers.size) { document.body.classList.remove('viewing'); history.replaceState(null, '', location.pathname + location.search); }
  renderSide();
  for (const v of viewers.values()) pluginViewerUpdate(v);
  fitAllViewers();
}

function showNotice() {
  const text = !isSecureContext
    ? [t('当前通过 HTTP 访问，浏览器不允许解码视频。请改用 '), (() => {
        const port = (INFO && INFO.https_port) || 8731;
        const host = location.hostname.includes(':') ? '[' + location.hostname + ']' : location.hostname;
        const url = `https://${host}:${port}/`;
        return h('a', { href: url }, url);
      })(), t('（首次需在浏览器中选择继续访问）。')]
    : [t('当前浏览器不支持视频解码，请使用新版 Chrome、Edge 或 Safari。')];
  $('#notice').replaceChildren(h('div', { class: 'notice' }, h('span', { html: svg('alert') }).firstChild, h('div', {}, text)));
  if (isMobile()) $('#noticeSide').replaceChildren(h('div', { class: 'notice' }, h('span', { html: svg('alert') }).firstChild, h('div', {}, text.map(x => typeof x === 'string' ? x : x.cloneNode(true)))));
}
