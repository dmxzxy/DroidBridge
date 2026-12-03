// 设备日志面板
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
// 日志由服务端一直记录在磁盘上：打开面板看到的是这台设备之前的全部日志（不只是打开之后的新行），
// 过滤（级别、Tag、关键字、应用）也在服务端完成，面板只拿要显示的那一段。
'use strict';

const LOG_RE = /^\d\d-\d\d\s+(\d\d:\d\d:\d\d\.\d+)\s+(\d+)\s+\d+\s+([VDIWEFA])\s+(.*)$/;
const LOG_LV = { V: 0, D: 1, I: 2, W: 3, E: 4, F: 5, A: 5 };
/** 一次从服务端取多少行 */
const LOG_PAGE = 600;
/** DOM 里最多留多少行，更早的滚上去时再取 */
const LOG_DOM = 3000;
/** 新日志到达后，两次刷新 DOM 的最小间隔（毫秒） */
const LOG_TICK = 120;

class LogPanel {
  constructor(v) {
    this.v = v;
    /** 显示的日志 {raw, t, pid, lc, tag, lv, msg}，从旧到新 */
    this.rows = [];
    this.oldest = 0; this.newest = 0; this.top = true; this.end = true;
    /** 服务端广播来的新日志，还没来得及画 */
    this.live = [];
    this.paused = false; this.pending = 0;
    this.follow = true; this.stale = false;
    this.gen = 0; this.loading = null; this.timer = 0; this.layout = 0;
    this.online = true; this.appRunning = null; this.stateTxt = '';
    this.ended = false;
    // 过滤条件
    this.pkg = ''; this.clearFrom = 0; this.inc = []; this.exc = []; this.tags = []; this.xtags = [];
    this.minLv = +pref.get('loglv', '0');
    this.tagSeen = this.tagSeen || new Set();

    const lv = h('select', { class: 'select', title: t('级别'), onchange: () => { this.minLv = +lv.value; pref.set('loglv', lv.value); this.view(); } },
      [['0', t('全部')], ['1', t('调试+')], ['2', t('信息+')], ['3', t('警告+')], ['4', t('错误')]].map(([val, l]) => h('option', { value: val }, l)));
    lv.value = String(this.minLv);
    // 见过的 Tag 作为候选；两台设备的日志面板可以同时开着，id 要各不相同
    this.qId = 'ltags-' + (v.key || '').replace(/[^\w-]/g, '_') + '-' + Math.random().toString(36).slice(2, 7);
    this.qList = h('datalist', { id: this.qId });
    this.qInput = h('input', { class: 'input q', placeholder: t('过滤：关键字或 Tag，-排除'), spellcheck: 'false', list: this.qId });
    this.qTimer = 0;
    this.qInput.addEventListener('input', () => { clearTimeout(this.qTimer); this.qTimer = setTimeout(() => this.setQuery(this.qInput.value), 200); });
    this.appInput = h('input', { class: 'input', placeholder: t('全部应用'), title: t('只看某个应用：填写包名后回车'), spellcheck: 'false' });
    this.appInput.addEventListener('keydown', e => { if (e.key === 'Enter') { e.preventDefault(); this.sendPkg(this.appInput.value.trim()); } });
    this.appInput.addEventListener('change', () => this.sendPkg(this.appInput.value.trim()));
    this.stateEl = h('span', { class: 'lstate' });
    this.pauseBtn = ib('pause', t('暂停'), () => this.togglePause());
    this.list = h('div', { class: 'lbody' });
    // 上下两端的“加载中”占位：滚到附近时取更早 / 更新的日志
    this.topEl = h('div', { class: 'lmore', hidden: true }, t('加载中…'));
    this.endEl = h('div', { class: 'lmore', hidden: true }, t('加载中…'));
    this.list.append(this.topEl, this.endEl);
    // 右键菜单只在列表上注册一次，取行上的 _e
    ctxMenu(this.list, (target) => {
      const row = target && target.closest ? target.closest('.ll') : null;
      const e = row && row._e;
      if (!e) return [];
      const items = [{ icon: 'copy', label: t('复制'), fn: () => copyText(e.raw) }];
      if (typeof pluginMenuItems === 'function') items.push(...pluginMenuItems(this.v.host, 'logcat', { serial: this.v.dev.serial, line: e.raw }));
      return items;
    });
    this.observer = new IntersectionObserver((entries) => {
      for (const en of entries) {
        if (!en.isIntersecting) continue;
        if (en.target === this.topEl) this.more('up');
        else if (en.target === this.endEl) this.more('down');
      }
    }, { root: this.list, rootMargin: '400px 0px' });
    this.observer.observe(this.topEl);
    this.observer.observe(this.endEl);
    this.onVis = () => { if (!document.hidden) this.wake(); };
    document.addEventListener('visibilitychange', this.onVis);
    this.jump = h('button', { class: 'ljump', type: 'button', hidden: true, onclick: () => { this.follow = true; this.view(); } }, t('跳到最新'));
    this.list.addEventListener('scroll', () => {
      const st = this.list.scrollTop, bottom = st + this.list.clientHeight;
      this.follow = bottom >= this.list.scrollHeight - 24;
      if (!this.follow) this.pinBottom = false;
      this.jump.hidden = this.follow;
      if (this.follow && this.stale) return this.view();
      // 滚到两端附近就接着取一段（滚动事件比 IntersectionObserver 可靠，后者只用来提前取）
      if (st < 300) this.more('up');
      else if (bottom > this.list.scrollHeight - 300) this.more('down');
    });
    // 内容是逐个元素画出来的，滚到“最新”时要在绘制后校正，否则会差几行
    this.pinBottom = false;
    this.el = h('div', { class: 'lpanel' },
      h('div', { class: 'lhead' }, h('span', { class: 'ltitle' }, t('日志')), this.stateEl,
        this.pauseBtn, ib('eraser', t('只看之后的新日志'), () => this.view({ clear: true })),
        ib('download', t('保存为文件'), () => this.save()), ib('x', t('关闭日志'), () => v.toggleLog(false))),
      h('div', { class: 'lbar' }, lv, this.qInput, this.qList,
        h('div', { class: 'lapp' }, this.appInput, ib('target', t('只看当前前台应用'), () => this.sendForeground()))),
      this.list, this.jump);
    this.syncState();
    this.connect();
  }

  // ---------------- 连接 ----------------
  connect() {
    if (this.ws) { const w = this.ws; this.ws = null; try { w.close(); } catch {} }
    const p = new URLSearchParams({ serial: this.v.dev.serial, peer: this.v.host.id, lang: LANG, v: '2' });
    const tk = pref.get('token', ''); if (tk) p.set('token', tk);
    const ws = this.ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws/logcat?' + p);
    this.ended = false;
    ws.onopen = () => {
      this.setState('');
      this.view();
      if (this.pkg) this.send({ t: 'pkg', name: this.pkg });
    };
    ws.onmessage = e => {
      if (this.ws !== ws) return;
      let m;
      try { m = JSON.parse(e.data); } catch { return; }
      switch (m.type) {
        case 'lines': this.add(m); break;
        case 'page': this.onPage(m); break;
        case 'hello':
        case 'state': this.online = m.online; this.syncState(); break;
        case 'app': this.appRunning = m.running; this.syncState(); break;
        case 'top': this.sendPkg(m.pkg); toast(t('只看 {0}', m.pkg)); break;
        case 'notice': toast(m.msg); break;
      }
    };
    ws.onclose = () => {
      if (this.ws !== ws || this.ended) return;
      this.ended = true;
      this.setState(t('日志连接已断开，正在重试…'));
      setTimeout(() => { if (this.ws === ws) this.connect(); }, 2000);
    };
  }
  destroy() {
    clearTimeout(this.timer); this.timer = 0;
    clearTimeout(this.qTimer);
    document.removeEventListener('visibilitychange', this.onVis);
    this.observer.disconnect();
    const w = this.ws; this.ws = null; if (w) try { w.close(); } catch {}
  }

  // ---------------- 状态行 ----------------
  setState(text) {
    this.stateTxt = text || '';
    this.syncState();
  }
  syncState() {
    const parts = [];
    if (this.stateTxt) parts.push(this.stateTxt);
    else if (!this.online) parts.push(t('设备未连接'));
    if (this.pkg) parts.push(this.appRunning === false ? this.pkg + t('（未运行）') : this.pkg);
    if (this.paused) parts.push(t('已暂停{0}', this.pending ? t(' · 新增 {0} 行', this.pending) : ''));
    const text = parts.join(' · ');
    this.stateEl.textContent = text;
    this.stateEl.title = text;
  }

  // ---------------- 与服务端通信 ----------------
  ready() { return this.ws && this.ws.readyState === 1; }
  send(o) { if (this.ready()) this.ws.send(JSON.stringify(o)); }
  /** 当前过滤条件（不含分页参数） */
  spec() {
    return { lv: this.minLv, inc: this.inc, exc: this.exc, tags: this.tags, xtags: this.xtags, pkg: this.pkg, floor: this.clearFrom };
  }
  /** 按当前过滤条件取最新的一段 */
  view(extra = {}) {
    if (!this.ready()) return;
    this.live = [];
    this.loading = null;
    this.topEl.hidden = true;
    this.endEl.hidden = true;
    this.send({ t: 'view', g: ++this.gen, ...this.spec(), limit: LOG_PAGE, ...extra });
  }
  /** 往前（up）或往后（down）再取一段 */
  more(dir) {
    if (!this.ready() || this.loading) return;
    // 内容不满一屏时上面会一直露着：不往前翻，否则会一页页把整个记录都拉下来
    if (dir === 'up' && (this.top || this.list.scrollHeight <= this.list.clientHeight)) return;
    if (dir === 'down' && this.end) return;
    this.loading = dir;
    const el = dir === 'up' ? this.topEl : this.endEl;
    el.hidden = false;
    el.textContent = t('加载中…');
    clearTimeout(this.layout);
    this.layout = setTimeout(() => { this.loading = null; el.hidden = true; }, 10000);
    this.send({ t: 'more', g: this.gen, dir, from: dir === 'up' ? this.oldest : this.newest, limit: LOG_PAGE });
  }
  sendPkg(name) {
    if (name === this.pkg) return;
    this.pkg = name;
    this.appRunning = null;
    if (document.activeElement !== this.appInput) this.appInput.value = name;
    this.send({ t: 'pkg', name });
    this.view();
  }
  sendForeground() { this.send({ t: 'top' }); }

  onPage(m) {
    if (m.g !== this.gen) return;
    clearTimeout(this.layout);
    if (m.pkg !== undefined) this.appRunning = m.pkg ? !!m.running : null;
    if (m.floor !== undefined) this.clearFrom = m.floor;
    const rows = m.l.map((raw, i) => this.decode(raw, m.q[i]));
    if (m.dir === 'init') {
      this.rows = rows;
      this.oldest = m.q.length ? m.q[0] : this.clearFrom;
      this.newest = m.q.length ? m.q[m.q.length - 1] : this.clearFrom;
      this.top = !!m.top;
      this.end = !!m.end;
      this.loading = null;
      this.stale = false;
      this.follow = true;
      this.render();
      this.syncState();
      return;
    }
    if (m.dir === 'up') {
      const before = this.list.scrollHeight, at = this.list.scrollTop;
      this.rows = rows.concat(this.rows);
      if (m.q.length) this.oldest = m.q[0];
      this.top = !!m.top;
      this.render();
      // 保持正在看的那一行不动
      this.list.scrollTop = at + (this.list.scrollHeight - before);
      this.follow = false;
      this.jump.hidden = false;
    } else {
      this.rows = this.rows.concat(rows);
      if (m.q.length) this.newest = m.q[m.q.length - 1];
      this.end = !!m.end;
      // 先画占位的高度，滚到新内容上再换成真的
      const frag = document.createDocumentFragment();
      for (const r of rows) frag.append(this.row(r));
      this.list.append(frag);
      this.trim();
      if (this.end) this.follow = true;
    }
    this.loading = null;
    this.topEl.hidden = true;
    this.endEl.hidden = this.end;
    if (this.follow) this.pin();
  }

  // ---------------- 新日志 ----------------
  add(m) {
    if (m.g !== this.gen) return;
    if (document.hidden || this.el.offsetParent === null) { this.stale = true; return; }
    this.live.push(m);
    this.schedule();
  }
  schedule() {
    if (this.timer) return;
    this.timer = setTimeout(() => { this.timer = 0; this.flush(); }, LOG_TICK);
  }
  /** 把攒下的新日志画出来 */
  flush() {
    const live = this.live;
    this.live = [];
    if (!live.length) return;
    const total = live.reduce((n, b) => n + b.l.length, 0);
    // 暂停、面板收起来、或者用户滚上去看历史：不画，等回到最新时重新取
    if (this.paused) { this.pending += total; this.syncState(); return; }
    if (!this.follow) { this.stale = true; this.jump.hidden = false; return; }
    // 一次来了很多行（或者在别处积压过）：直接重新取一段，比自己逐行画快
    if (total > 400 || this.stale) { this.view(); return; }
    const hlOn = this.pluginHL();
    const frag = document.createDocumentFragment();
    const atBottom = this.follow;
    for (const b of live) {
      for (let i = 0; i < b.l.length; i++) {
        const r = this.decode(b.l[i], b.q[i]);
        this.rows.push(r);
        frag.append(this.row(r, hlOn));
        this.newest = r.seq;
      }
    }
    this.list.append(frag);
    this.trim();
    if (atBottom) this.pin();
  }
  /** 滚到底，并在下一帧再校正一次 */
  pin() {
    this.pinBottom = true;
    const go = () => { this.list.scrollTop = this.list.scrollHeight; };
    go();
    if (this.pinRaf) return;
    this.pinRaf = requestAnimationFrame(() => { this.pinRaf = 0; if (this.pinBottom) go(); });
  }
  /** 只保留最近 LOG_DOM 行 */
  trim() {
    const extra = this.rows.length - LOG_DOM;
    if (extra <= 0) return;
    this.rows.splice(0, extra);
    for (let i = 0; i < extra && this.list.firstChild; i++) {
      if (this.list.firstChild === this.topEl) break;
      this.list.firstChild.remove();
    }
  }
  /** 面板重新显示、或者滚动到底时补一次 */
  wake() {
    if (this.stale && !this.paused) this.view();
    else if (this.live.length && this.follow) this.schedule();
  }

  // ---------------- 显示 ----------------
  decode(raw, seq) {
    const m = LOG_RE.exec(raw);
    if (!m) return { raw, seq, t: '', pid: 0, lc: '', lv: -1, tag: '', msg: raw };
    // m[4] 是级别之后的 "Tag: 正文"，拆成 Tag 和正文分别显示（Tag 可点击过滤）
    const body = m[4], i = body.indexOf(': ');
    const tag = i > 0 ? body.slice(0, i).trim() : '';
    return { raw, seq, t: m[1], pid: +m[2], lc: m[3], lv: LOG_LV[m[3]], tag, msg: tag ? body.slice(i + 2) : body };
  }
  row(e, hlOn) {
    if (e.lv < 0) return h('div', { class: 'll lm' }, e.msg);
    let tag = null;
    if (e.tag) {
      tag = h('b', { class: 'ltag', title: t('只看这个 Tag'), onclick: (ev) => { ev.stopPropagation(); this.tagOnly(e.tag); } }, e.tag);
      if (this.tagSeen.size < 500) this.tagSeen.add(e.tag);
    } else {
      tag = h('b', {}, e.lc);
    }
    const el = h('div', { class: 'll l' + e.lv }, h('span', { class: 'lt' }, e.t), ' ', tag, h('span', { class: 'lm2' }, e.msg));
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
  render() {
    const hlOn = this.pluginHL();
    const frag = document.createDocumentFragment();
    for (const e of this.rows) frag.append(this.row(e, hlOn));
    this.list.replaceChildren(this.topEl, this.endEl, frag);
    this.topEl.hidden = true;
    this.endEl.hidden = this.end;
    this.pin();
    this.jump.hidden = this.follow;
    this.fillTags();
  }
  pluginHL() {
    if (typeof pluginContribCached !== 'function') return false;
    const d = pluginContribCached('');
    return !!(d && d.loghl && d.loghl.length);
  }
  /** 见过的 Tag 作为输入框的候选 */
  fillTags() {
    this.qList.replaceChildren(...[...this.tagSeen].slice(-80).map(x => h('option', { value: 'tag:' + x })));
  }

  // ---------------- 过滤 ----------------
  /** "标签"、"关键字"、"-排除"、"tag:x"（按 Tag 过滤） */
  setQuery(s) {
    this.inc = []; this.exc = []; this.tags = []; this.xtags = [];
    for (const w of s.toLowerCase().split(/\s+/).filter(Boolean)) {
      const neg = w.startsWith('-') && w.length > 1;
      const word = neg ? w.slice(1) : w;
      if (word.startsWith('tag:') && word.length > 4) (neg ? this.xtags : this.tags).push(word.slice(4));
      else (neg ? this.exc : this.inc).push(word);
    }
    this.view();
  }
  /** 点 Tag：只看它；已经只看它时再点一次取消 */
  tagOnly(tag) {
    const only = this.tags.length === 1 && this.tags[0] === tag.toLowerCase() && !this.inc.length && !this.exc.length;
    this.qInput.value = only ? '' : 'tag:' + tag;
    this.setQuery(this.qInput.value);
  }
  togglePause() {
    this.paused = !this.paused;
    this.pauseBtn.innerHTML = svg(this.paused ? 'play' : 'pause');
    this.pauseBtn.title = this.paused ? t('继续') : t('暂停');
    this.pauseBtn.classList.toggle('on', this.paused);
    if (!this.paused) { this.pending = 0; this.view(); }
    this.syncState();
  }

  // ---------------- 保存 ----------------
  async save() {
    const spec = this.spec();
    const tt = toast(t('正在导出日志…'), { sticky: true });
    try {
      const qs = new URLSearchParams({ serial: this.v.dev.serial, peer: this.v.host.id, spec: JSON.stringify(spec) });
      const r = await fetch(withToken('/api/logs/export?' + qs));
      if (!r.ok) throw new Error((await r.json().catch(() => ({}))).error || 'HTTP ' + r.status);
      const text = await r.text();
      if (!text.trim()) { tt.close?.(); toast(t('没有可保存的日志')); return; }
      const name = (this.v.dev.model || this.v.dev.serial).replace(/[^\w.-]/g, '_');
      const a = h('a', { href: URL.createObjectURL(new Blob([text], { type: 'text/plain' })), download: `${name}-logcat-${new Date().toISOString().replace(/\D/g, '').slice(0, 14)}.txt` });
      document.body.append(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(a.href), 30000);
      tt.close?.();
      toast(t('已保存 {0} 行日志', text.split('\n').filter(Boolean).length));
    } catch (e) {
      tt.close?.();
      toast(String(e.message || e), 'bad');
    }
  }
}
