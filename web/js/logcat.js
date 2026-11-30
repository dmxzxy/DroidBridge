// 设备日志面板
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

const LOG_RE = /^\d\d-\d\d\s+(\d\d:\d\d:\d\d\.\d+)\s+(\d+)\s+\d+\s+([VDIWEFA])\s+(.*)$/;
const LOG_LV = { V: 0, D: 1, I: 2, W: 3, E: 4, F: 5, A: 5 };
const LOG_MAX = 20000, LOG_DOM = 1500;
// 一次最多逐行补这么多；再多就整块重画
const LOG_BATCH = 500;
// 两次刷新 DOM 的最小间隔（毫秒）
const LOG_TICK = 120;

class LogPanel {
  constructor(v) {
    this.v = v; this.buf = []; this.pkg = ''; this.pids = new Set();
    this.paused = false; this.pending = 0; this.follow = true; this.queue = []; this.words = [];
    this.rows = 0; this.timer = 0; this.stale = false;
    this.minLv = +pref.get('loglv', '0');
    const lv = h('select', { class: 'select', title: t('级别'), onchange: () => { this.minLv = +lv.value; pref.set('loglv', lv.value); this.sendLv(); this.rerender(); } },
      [['0', t('全部')], ['1', t('调试+')], ['2', t('信息+')], ['3', t('警告+')], ['4', t('错误')]].map(([val, l]) => h('option', { value: val }, l)));
    lv.value = String(this.minLv);
    this.qInput = h('input', { class: 'input q', placeholder: t('过滤：关键字或 Tag，-排除'), spellcheck: 'false' });
    let qt = 0;
    this.qInput.addEventListener('input', () => { clearTimeout(qt); qt = setTimeout(() => { this.setQuery(this.qInput.value); this.rerender(); }, 150); });
    this.appInput = h('input', { class: 'input', placeholder: t('全部应用'), title: t('只看某个应用：填写包名后回车'), spellcheck: 'false' });
    this.appInput.addEventListener('keydown', e => { if (e.key === 'Enter') { e.preventDefault(); this.sendPkg(this.appInput.value.trim()); } });
    this.appInput.addEventListener('change', () => this.sendPkg(this.appInput.value.trim()));
    this.stateEl = h('span', { class: 'lstate' });
    this.pauseBtn = ib('pause', t('暂停'), () => this.togglePause());
    this.list = h('div', { class: 'lbody' });
    // 右键菜单只在列表上注册一次，取行上的 _e
    ctxMenu(this.list, (target) => {
      const row = target && target.closest ? target.closest('.ll') : null;
      const e = row && row._e;
      return e && typeof pluginMenuItems === 'function' ? pluginMenuItems(this.v.host, 'logcat', { serial: this.v.dev.serial, line: e.raw }) : [];
    });
    this.onVis = () => { if (!document.hidden) this.wake(); };
    document.addEventListener('visibilitychange', this.onVis);
    this.jump = h('button', { class: 'ljump', type: 'button', hidden: true, onclick: () => { this.follow = true; if (this.stale) this.rerender(); else { this.list.scrollTop = this.list.scrollHeight; this.jump.hidden = true; } } }, t('跳到最新'));
    this.list.addEventListener('scroll', () => {
      this.follow = this.list.scrollTop + this.list.clientHeight >= this.list.scrollHeight - 24;
      this.jump.hidden = this.follow;
      // 滚回底部时把积压的整块补上
      if (this.follow && this.stale) this.rerender();
    });
    this.el = h('div', { class: 'lpanel' },
      h('div', { class: 'lhead' }, h('span', { class: 'ltitle' }, t('日志')), this.stateEl,
        this.pauseBtn, ib('trash', t('清空'), () => this.clear()), ib('download', t('保存为文件'), () => this.save()), ib('x', t('关闭日志'), () => v.toggleLog(false))),
      h('div', { class: 'lbar' }, lv, this.qInput,
        h('div', { class: 'lapp' }, this.appInput, ib('target', t('只看当前前台应用'), () => this.sendPkg('@top')))),
      this.list, this.jump);
    this.connect();
  }

  connect() {
    if (this.ws) { const w = this.ws; this.ws = null; try { w.close(); } catch {} }
    const p = new URLSearchParams({ serial: this.v.dev.serial, peer: this.v.host.id, lang: LANG });
    const tk = pref.get('token', ''); if (tk) p.set('token', tk);
    const ws = this.ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws/logcat?' + p);
    this.ended = false;
    this.setState(t('正在连接…'));
    ws.onopen = () => { this.setState(''); this.sendLv(); if (this.pkg) this.sendPkg(this.pkg); };
    ws.onmessage = e => {
      const m = JSON.parse(e.data);
      if (m.type === 'lines') this.add(m.l);
      else if (m.type === 'filter') this.onFilter(m);
      else if (m.type === 'notice') toast(m.msg);
      else if (m.type === 'end') { this.ended = true; this.setState(m.msg, true); }
    };
    ws.onclose = () => { if (this.ws === ws && !this.ended) this.setState(t('日志连接已断开'), true); };
  }
  destroy() {
    clearTimeout(this.timer); this.timer = 0;
    document.removeEventListener('visibilitychange', this.onVis);
    const w = this.ws; this.ws = null; if (w) try { w.close(); } catch {}
  }

  setState(text, retry) {
    this.stateEl.replaceChildren(text, retry ? h('button', { class: 'linkbtn', type: 'button', onclick: () => this.connect() }, t(' 重连')) : '');
    this.stateEl.title = text;
  }
  updateState() {
    const parts = [];
    if (this.pkg) parts.push(this.pids.size ? this.pkg : this.pkg + t('（未运行）'));
    if (this.paused) parts.push(t('已暂停{0}', this.pending ? t(' · 新增 {0} 行', this.pending) : ''));
    this.setState(parts.join(' · '));
  }

  sendPkg(name) {
    if (this.ws && this.ws.readyState === 1) this.ws.send(JSON.stringify({ t: 'pkg', name }));
  }
  /** 把最低级别告诉后端（老版本忽略这条消息） */
  sendLv() {
    if (this.ws && this.ws.readyState === 1) this.ws.send(JSON.stringify({ t: 'lv', min: this.minLv }));
  }
  onFilter(m) {
    if (m.pkg !== this.pkg) { this.pkg = m.pkg; this.pids = new Set(); }
    // 记住应用历次的进程号，重启后之前的日志仍然可见
    for (const p of m.pids) this.pids.add(p);
    if (document.activeElement !== this.appInput) this.appInput.value = m.pkg;
    this.updateState();
    this.rerender();
  }

  setQuery(s) {
    this.words = s.toLowerCase().split(/\s+/).filter(Boolean).map(w => w.startsWith('-') && w.length > 1 ? { neg: true, w: w.slice(1) } : { neg: false, w });
  }
  parse(raw) {
    const m = LOG_RE.exec(raw);
    return m ? { raw, t: m[1], pid: +m[2], lc: m[3], lv: LOG_LV[m[3]], msg: m[4] } : { raw, t: '', pid: 0, lc: '', lv: -1, msg: raw };
  }
  match(e) {
    if (e.lv >= 0 && e.lv < this.minLv) return false;
    if (e.lv < 0 && (this.minLv > 0 || this.pkg)) return false;
    if (this.pkg && !this.pids.has(e.pid) && !e.raw.includes(this.pkg)) return false;
    if (this.words.length) {
      const low = e.low || (e.low = e.raw.toLowerCase());
      for (const { neg, w } of this.words) if (low.includes(w) === neg) return false;
    }
    return true;
  }
  /** 一行日志；hlOn 表示插件贡献了高亮 */
  row(e, hlOn) {
    if (e.lv < 0) return h('div', { class: 'll lm' }, e.msg);
    const el = h('div', { class: 'll l' + e.lv }, h('span', { class: 'lt' }, e.t), ' ', h('b', {}, e.lc), ' ', e.msg);
    // 插件贡献的日志高亮（不区分大小写的子串匹配）
    if (hlOn) {
      const hl = pluginLogHighlight(e.raw, e.tag);
      if (hl) {
        el.classList.add('plug-hl');
        if (hl.kind) el.classList.add('pk-' + hl.kind);
        if (hl.label) el.append(' ', h('span', { class: 'plug-tag' }, hl.label));
      }
    }
    // 右键菜单统一由列表处理，行上只记住这一条
    el._e = e;
    return el;
  }
  /** 插件有没有贡献日志高亮：没有就不用逐行调用 */
  pluginHL() {
    if (typeof pluginContribCached !== 'function') return false;
    const d = pluginContribCached('');
    return !!(d && d.loghl && d.loghl.length);
  }

  add(lines) {
    for (const raw of lines) {
      const e = this.parse(raw);
      this.buf.push(e);
      if (this.match(e)) { if (this.paused) this.pending++; else this.queue.push(e); }
    }
    // 攒出一段余量再截断，避免每批都搬整个数组
    if (this.buf.length > LOG_MAX + 2000) this.buf.splice(0, this.buf.length - LOG_MAX);
    if (this.paused) { this.updateState(); return; }
    this.schedule();
  }
  /** 安排一次刷新：最多每 LOG_TICK 毫秒一次 */
  schedule() {
    if (this.timer || !this.queue.length) return;
    this.timer = setTimeout(() => { this.timer = 0; this.flush(); }, LOG_TICK);
  }
  flush() {
    const q = this.queue;
    this.queue = [];
    if (!q.length) return;
    // 页面在后台、面板收起来了，或者用户滚上去看历史：先不动 DOM，等回到最新 / 重新显示时整块重画
    if (document.hidden || this.el.offsetParent === null || !this.follow) { this.stale = true; return; }
    if (this.stale) return this.rerender();
    if (q.length > LOG_BATCH) return this.rerender();
    const hlOn = this.pluginHL();
    const frag = document.createDocumentFragment();
    for (const e of q) frag.append(this.row(e, hlOn));
    this.list.append(frag);
    this.rows += q.length;
    // 超出上限的旧行一次性删掉
    const extra = this.rows - LOG_DOM;
    if (extra > 0 && this.list.firstChild) {
      const range = document.createRange();
      range.setStartBefore(this.list.firstChild);
      const upto = this.list.children[extra];
      if (upto) range.setEndBefore(upto); else range.setEnd(this.list, this.list.childNodes.length);
      range.deleteContents();
      this.rows -= extra;
    }
    if (this.follow) this.list.scrollTop = this.list.scrollHeight;
  }
  rerender() {
    clearTimeout(this.timer); this.timer = 0;
    this.queue = [];
    if (document.hidden || this.el.offsetParent === null) { this.stale = true; return; }
    this.stale = false;
    const hlOn = this.pluginHL();
    const out = [];
    for (let i = this.buf.length - 1; i >= 0 && out.length < LOG_DOM; i--) if (this.match(this.buf[i])) out.push(this.buf[i]);
    const frag = document.createDocumentFragment();
    for (let i = out.length - 1; i >= 0; i--) frag.append(this.row(out[i], hlOn));
    this.list.replaceChildren(frag);
    this.rows = out.length;
    this.follow = true; this.jump.hidden = true;
    this.list.scrollTop = this.list.scrollHeight;
  }
  /** 面板重新显示时补一次刷新 */
  wake() {
    if (this.stale) this.rerender();
    else if (this.queue.length) this.schedule();
  }
  togglePause() {
    this.paused = !this.paused;
    this.pauseBtn.innerHTML = svg(this.paused ? 'play' : 'pause');
    this.pauseBtn.title = this.paused ? t('继续') : t('暂停');
    this.pauseBtn.classList.toggle('on', this.paused);
    if (!this.paused) { this.pending = 0; this.rerender(); }
    this.updateState();
  }
  clear() {
    clearTimeout(this.timer); this.timer = 0;
    this.buf = []; this.queue = []; this.pending = 0; this.rows = 0; this.stale = false;
    this.follow = true; this.jump.hidden = true;
    this.list.replaceChildren(); this.updateState();
  }
  save() {
    const lines = this.buf.filter(e => this.match(e)).map(e => e.raw);
    if (!lines.length) { toast(t('没有可保存的日志')); return; }
    const name = (this.v.dev.model || this.v.dev.serial).replace(/[^\w.-]/g, '_');
    const a = h('a', { href: URL.createObjectURL(new Blob([lines.join('\n') + '\n'], { type: 'text/plain' })), download: `${name}-logcat-${new Date().toISOString().replace(/\D/g, '').slice(0, 14)}.txt` });
    a.click(); setTimeout(() => URL.revokeObjectURL(a.href), 5000);
    toast(t('已保存 {0} 行日志', lines.length));
  }
}
