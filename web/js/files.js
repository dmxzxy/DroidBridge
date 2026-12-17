// 设备文件管理：浏览共享存储、预览、上传、下载、新建文件夹、重命名、删除。
// FileBrowser 是一个组件，可以放进单独的对话框（filesDialog），也可以作为投屏窗口旁边的侧栏（和日志面板一样）。
'use strict';

const fmtSize = (n) => {
  if (n < 1024) return n + ' B';
  const u = ['KB', 'MB', 'GB', 'TB'];
  let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return (n >= 100 ? n.toFixed(0) : n.toFixed(1)) + ' ' + u[i];
};
const fmtTime = (t) => {
  if (!t) return '';
  const d = new Date(t * 1000), now = new Date();
  const two = (v) => String(v).padStart(2, '0');
  const sameYear = d.getFullYear() === now.getFullYear();
  return (sameYear ? '' : d.getFullYear() + '-') + two(d.getMonth() + 1) + '-' + two(d.getDate()) + ' ' + two(d.getHours()) + ':' + two(d.getMinutes());
};
const FILE_KIND = (name, dir) => {
  if (dir) return 'folder';
  const e = name.toLowerCase().split('.').pop();
  if (['jpg', 'jpeg', 'png', 'webp', 'gif', 'bmp', 'heic'].includes(e)) return 'image';
  if (['mp4', 'webm', 'mkv', 'mov', '3gp', 'm4v'].includes(e)) return 'video';
  if (['mp3', 'm4a', 'aac', 'wav', 'flac', 'ogg', 'opus', 'amr'].includes(e)) return 'audio';
  if (e === 'apk' || e === 'apks' || e === 'xapk') return 'apk';
  if (['txt', 'log', 'json', 'xml', 'md', 'csv', 'ini', 'cfg', 'conf', 'properties', 'yaml', 'yml', 'lua', 'js', 'html', 'css', 'sh'].includes(e)) return 'text';
  if (['zip', 'rar', '7z', 'tar', 'gz', 'obb'].includes(e)) return 'archive';
  return 'file';
};
const KIND_ICON = { folder: 'folder', image: 'images', video: 'record', audio: 'headphones', apk: 'package', text: 'logs', archive: 'package', file: 'file' };
const FILE_PLACES = [
  ['/sdcard', '存储根目录'], ['/sdcard/Download', '下载'], ['/sdcard/DCIM', '相机'], ['/sdcard/Pictures', '图片'],
  ['/sdcard/Movies', '视频'], ['/sdcard/Documents', '文档'], ['/sdcard/Android/data', '应用数据 (Android/data)'], ['/sdcard/Android/obb', '应用数据 (obb)'],
];
// 鸿蒙设备只能访问“文档”目录
const HOS_ROOT = '/storage/media/100/local/files/Docs';
const IOS_PLACES = [
  ['/', '根目录'], ['/Media', '媒体目录'], ['/Media/DCIM', '相机'], ['/Media/Downloads', '下载'],
];

// ---------------- 下载保存位置 ----------------
// browser：浏览器的下载目录（默认）；ask：每次选择位置（浏览器支持时）；folder：这台电脑上的文件夹（仅本机，由 DroidBridge 直接从设备取回）
const dlMode = () => { const m = pref.get('dl_mode', 'browser'); return m === 'ask' || (m === 'folder' && isLocalHost()) ? m : 'browser'; };

/** 选一个电脑上的文件夹：可以输入路径，也可以用系统的文件夹选择对话框（仅本机）；取消时返回 null */
function pickFolderDialog(title, value) {
  return new Promise(res => {
    let done = false;
    const finish = (v) => { if (!done) { done = true; res(v); } };
    const input = h('input', { class: 'input', value, placeholder: t('这台电脑上的文件夹'), autofocus: true, autocomplete: 'off', spellcheck: 'false' });
    const browse = h('button', { class: 'btn', type: 'button', onclick: async () => {
      browse.disabled = true;
      try { const r = await api('/api/files/pickdir', { method: 'POST', body: '{}' }); if (r.dir) input.value = r.dir; } catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); }
      browse.disabled = false; input.focus();
    } }, t('浏览…'));
    const dlg = dialog({
      title, body: [field(t('文件夹'), h('div', { style: 'display:flex;gap:6px' }, input, browse))],
      actions: [h('button', { class: 'btn', type: 'button', onclick: () => { finish(null); dlg.close(); } }, t('取消')), h('button', { class: 'btn primary', type: 'submit' }, t('确定'))],
      onsubmit: () => { finish(input.value.trim() || null); dlg.close(); },
    });
    // Esc 关闭
    dlg.addEventListener('close', () => finish(null));
  });
}

/** 提示文字后面带一个按钮 */
function toastBtn(text, opt, label, fn) {
  const tt = toast(text, opt);
  const el = $('#toasts').lastElementChild;
  if (el) el.append(h('button', { class: 'linkbtn', type: 'button', onclick: () => { el.remove(); fn(); } }, label));
  return tt;
}

/** 在文件管理器里显示这台电脑上的一个文件（仅本机） */
function revealLocal(path) {
  return api('/api/files/reveal', { method: 'POST', body: JSON.stringify({ path }) }).catch(e => toast(e.message, { kind: 'bad' }));
}

/** 把输入的路径补全成设备上的绝对路径：不以 / 开头的接在 root 后面，~ 指 root */
function normalizePath(v, root) {
  let s = String(v || '').trim();
  if (!s) return null;
  if (s === '~') s = root; else if (s.startsWith('~/')) s = root + s.slice(1);
  if (!s.startsWith('/')) s = root + '/' + s;
  return '/' + s.split('/').filter(Boolean).join('/');
}

/** 打开应用的数据目录：有这台设备的投屏时切到它的文件面板，否则打开文件管理窗口 */
async function openAppDir(hst, dev, pkg, anchor) {
  try {
    const d = await filesCall(hst, dev, 'appdir', { pkg });
    const dirs = d.dirs || [];
    if (!dirs.length) { toast(t('没有找到 {0} 的应用目录', pkg), { kind: 'bad', ms: 4000 }); return; }
    const go = (dir) => {
      const v = [...viewers.values()].find(x => x.host.id === hst.id && x.dev.serial === dev.serial);
      if (v) { v.toggleFiles(true); v.files.go(dir); } else { const fb = filesDialog(hst, dev); if (fb) fb.go(dir); }
    };
    if (dirs.length === 1) return go(dirs[0]);
    menu(anchor || document.body, dirs.map(p => ({ icon: 'folder', label: p, fn: () => go(p) })));
  } catch (e) { toast(e.message, { kind: 'bad', ms: 5000 }); }
}

/** 带进度的上传；失败时抛出服务端返回的错误信息 */
function xhrUpload(url, file, onProgress) {
  return new Promise((resolve, reject) => {
    const x = new XMLHttpRequest();
    x.open('POST', url);
    x.upload.onprogress = (e) => { if (e.lengthComputable && onProgress) onProgress(Math.round(e.loaded / e.total * 100)); };
    x.onload = () => {
      let j = {};
      try { j = JSON.parse(x.responseText); } catch {}
      if (x.status >= 200 && x.status < 300 && !j.error) resolve(j);
      else reject(new Error(j.error || ('HTTP ' + x.status)));
    };
    x.onerror = () => reject(new Error(t('网络错误')));
    x.send(file);
  });
}

// ---------------- 上传队列 ----------------
// 上传按“电脑 + 设备”排队、一次传一个，不依附于某个文件窗口：关掉窗口后继续传，重新打开时还显示在列表里。
// 每个上传在目标目录的列表最前面占一行；进度读的是设备上临时文件 .名称.droidbridge-part 的大小。
const uploadQueues = new Map();
let uploadSeq = 0;

/** 调用文件接口；hst、dev 指明电脑和设备 */
function filesCall(hst, dev, name, body) {
  return api('/api/files/' + name + '?peer=' + encodeURIComponent(hst.id), { method: 'POST', body: JSON.stringify({ serial: dev.serial, ...body }) });
}

function uploadQueue(hst, dev) {
  const key = hst.id + '|' + dev.serial;
  let q = uploadQueues.get(key);
  if (!q) uploadQueues.set(key, q = { hst, dev, jobs: [], views: new Set(), ok: 0, note: null, busy: false, dirty: new Set(), refresh: 0 });
  return q;
}

/** 这个窗口里看得到这个上传的行吗：在同一个目录、面板露在外面、没有滚出视野 */
function uploadSeen(v, job) {
  if (v.path !== job.dir || !v.list.clientHeight) return false;
  const row = v.list.querySelector(`.fb-row.up[data-up="${job.id}"]`);
  return !!row && row.offsetTop < v.list.scrollTop + v.list.clientHeight && row.offsetTop + row.offsetHeight > v.list.scrollTop;
}
const uploadShown = (q, job) => [...q.views].some((v) => uploadSeen(v, job));
const uploadRunning = (q) => q.jobs.find((j) => j.state === 'sending' || j.state === 'pushing');

/** 点提示：回到正在上传的那一行；文件面板在后台时先把它切到前面 */
function uploadJump(q) {
  const j = uploadRunning(q);
  const v = j && ([...q.views].find((x) => x.path === j.dir) || [...q.views][0]);
  if (!v) return;
  const w = [...viewers.values()].find((x) => x.files === v);
  if (w) w.toggleFiles(true);
  if (v.path !== j.dir) { v.go(j.dir); return; }
  v.list.scrollTop = 0;
  uploadSync(q);
}

/** 上传状态变了：刷新显示着它的窗口；看不到上传的行时，用一条提示跟着进度 */
function uploadSync(q, job) {
  for (const v of q.views) if (job && v.path === job.dir) v.renderUpload(job);
  const run = uploadRunning(q);
  if (run && !uploadShown(q, run)) {
    const text = t('正在上传 {0}…', run.name) + (run.state === 'pushing' && run.pct > 0 ? ' ' + Math.round(run.pct * 100) + '%' : '');
    if (q.note) q.note.set(text);
    else q.note = toast(text, { sticky: true, onclick: () => uploadJump(q) });
  } else if (q.note && run) { q.note.close(); q.note = null; }
}

/** 重新读取传完的目录；连续传完很多文件时最多每 800 毫秒刷新一次 */
function uploadRefresh(q, dir) {
  q.dirty.add(dir);
  if (q.refresh) return;
  q.refresh = setTimeout(() => {
    q.refresh = null;
    for (const d of q.dirty) for (const v of q.views) if (v.path === d) v.load(d, { force: true });
    q.dirty.clear();
  }, 800);
}

/** 把文件排到队尾，传到 dir */
function addUploads(q, files, dir) {
  for (const file of files) q.jobs.push({ id: ++uploadSeq, dir, file, name: file.name, size: file.size, state: 'queued', pct: 0, error: '' });
  uploadSync(q);
  uploadRun(q);
}

/** 依次传队列里等待的文件 */
async function uploadRun(q) {
  if (q.busy) return;
  q.busy = true;
  for (let job; (job = q.jobs.find((j) => j.state === 'queued')); ) {
    job.state = 'sending'; uploadSync(q, job);
    const qs = new URLSearchParams({ serial: q.dev.serial, peer: q.hst.id, path: job.dir, name: job.name, lang: LANG });
    try {
      await xhrUpload(withToken('/api/files/upload?' + qs), job.file, (pct) => {
        // 数据已经交给电脑，接下来由电脑写到设备
        if (pct >= 100 && job.state === 'sending') { job.state = 'pushing'; uploadSync(q, job); uploadWatch(q, job); }
      });
      job.state = 'done'; q.ok++;
      uploadRefresh(q, job.dir);
      setTimeout(() => { const i = q.jobs.indexOf(job); if (i >= 0) { q.jobs.splice(i, 1); uploadSync(q, job); } }, 1500);
    } catch (e) {
      job.state = 'failed'; job.error = e.message;
      if (!uploadShown(q, job)) toast(t('上传 {0} 失败：', job.name) + e.message, { kind: 'bad', ms: 6000 });
    }
    uploadSync(q, job);
  }
  q.busy = false;
  if (q.note) {
    if (q.ok) q.note.set(t('已上传 {0} 个文件', q.ok), 'ok').close(2500); else q.note.close();
    q.note = null;
  }
  q.ok = 0;
}

/** 写到设备期间每秒读一次临时文件的大小，更新进度 */
async function uploadWatch(q, job) {
  while (job.state === 'pushing') {
    await new Promise((r) => setTimeout(r, 1000));
    if (job.state !== 'pushing') return;
    try {
      const r = await filesCall(q.hst, q.dev, 'list', { path: job.dir });
      const part = (r.items || []).find((e) => e.name === '.' + job.name + '.droidbridge-part');
      if (part && part.size > 0) { job.pct = Math.min(part.size / job.size, 1); uploadSync(q, job); }
    } catch {}
  }
}

function uploadRetry(q, job) {
  Object.assign(job, { state: 'queued', pct: 0, error: '' });
  uploadSync(q, job);
  uploadRun(q);
}

function uploadRemove(q, job) {
  q.jobs.splice(q.jobs.indexOf(job), 1);
  uploadSync(q, job);
}

class FileBrowser {
  /** opts.compact：侧栏模式（窄）；opts.onClose：侧栏的关闭按钮 */
  constructor(hst, dev, opts = {}) {
    this.hst = hst; this.dev = dev; this.opts = opts;
    // 鸿蒙设备：只能浏览“文档”目录，不能新建文件夹、重命名；iOS 设备：根目录为 /（含媒体目录与应用目录）
    this.harmony = dev.kind === 'harmony';
    this.ios = dev.kind === 'ios' || dev.serial.startsWith('ios:');
    this.root = this.harmony ? HOS_ROOT : this.ios ? '/' : '/sdcard';
    const savedPath = pref.get('files_path_' + dev.serial, this.root);
    this.path = (this.ios && (!savedPath || savedPath === '/sdcard' || savedPath.startsWith('/sdcard/'))) ? '/' : savedPath;
    this.parent = null; this.entries = []; this.space = null;
    this.cache = new Map();          // 目录内容缓存：返回已看过的目录时立即显示，后台再刷新
    this.history = [];               // 后退
    this.fwd = [];                   // 前进
    this.sort = pref.get('files_sort', 'name');  // name / time / size
    this.showHidden = pref.get('files_hidden', '0') === '1';
    this.view = pref.get('files_view', 'list');  // list / grid
    this.selected = new Set();
    this.loadSeq = 0;
    this.uq = uploadQueue(hst, dev);
    this.uq.views.add(this);
    this.build();
    this.load(this.path);
    uploadSync(this.uq);
  }

  call(name, body) {
    return filesCall(this.hst, this.dev, name, body);
  }
  previewUrl(full, thumb) {
    const qs = new URLSearchParams({ serial: this.dev.serial, peer: this.hst.id, path: full });
    if (thumb) qs.set('thumb', String(thumb));
    return withToken('/api/files/preview?' + qs);
  }

  build() {
    const c = this.opts.compact;
    this.backBtn = ib('arrowLeft', t('后退'), () => this.back());
    this.forwardBtn = ib('arrowRight', t('前进'), () => this.forward());
    this.upBtn = ib('arrowUp', t('上一级'), () => { if (this.parent) this.go(this.parent); });
    this.crumbs = h('div', { class: 'fb-crumbs', title: t('按 Ctrl+L 输入路径'), ondblclick: () => this.editPath() });
    this.filter = h('input', { class: 'input fb-filter', type: 'search', placeholder: t('筛选'), spellcheck: 'false', oninput: () => this.render() });
    this.picker = h('input', { type: 'file', multiple: true, hidden: true, onchange: () => { const f = [...this.picker.files]; this.picker.value = ''; if (f.length) this.upload(f); } });
    this.list = h('div', { class: 'fb-list', tabindex: '0' });
    this.status = h('div', { class: 'fb-status' });
    this.viewBtn = ib(this.view === 'grid' ? 'logs' : 'grid', this.view === 'grid' ? t('列表视图') : t('缩略图视图'), () => this.toggleView());
    this.appBtn = this.harmony ? null : ib('target', t('当前应用'), () => this.locateApp());
    const sortMenu = (e) => menu(e.currentTarget, [
      ...[['name', t('按名称')], ['time', t('按修改时间')], ['size', t('按大小')]].map(([k, l]) => ({ icon: this.sort === k ? 'check' : 'blank', label: l, fn: () => { this.sort = k; pref.set('files_sort', k); this.render(); } })),
      '-',
      { icon: this.showHidden ? 'check' : 'blank', label: t('显示隐藏文件'), fn: () => { this.showHidden = !this.showHidden; pref.set('files_hidden', this.showHidden ? '1' : '0'); this.render(); } },
    ]);
    const places = this.harmony ? [[HOS_ROOT, '文档']] : this.ios ? IOS_PLACES : FILE_PLACES;
    const placesMenu = (e) => menu(e.currentTarget, places.map(([p, l]) => ({ icon: 'folder', label: t(l), fn: () => this.go(p) })));
    this.head = h('div', { class: 'fb-head' },
      c ? h('span', { class: 'ltitle' }, t('文件')) : null,
      this.backBtn, this.forwardBtn, this.upBtn, ib('bookmark', t('常用位置'), placesMenu), this.crumbs, ib('edit', t('输入路径 (Ctrl+L)'), () => this.editPath()),
      ib('refresh', t('刷新'), () => this.load(this.path, { force: true })),
      c ? ib('x', t('关闭文件面板'), () => this.opts.onClose && this.opts.onClose()) : null);
    this.bar = h('div', { class: 'fb-bar' }, this.filter,
      ib('sort', t('排序与显示'), sortMenu), this.viewBtn, this.appBtn,
      ib('upload', t('上传文件'), () => this.picker.click()),
      this.harmony ? null : ib('folderPlus', t('新建文件夹'), () => this.newFolder()));
    this.dropHint = h('div', { class: 'fb-drop' });
    this.el = h('div', { class: 'fb' + (c ? ' compact' : '') }, this.head, this.bar, this.list, this.status, this.picker, this.dropHint);

    // 键盘：回车打开、Backspace 上一级、Delete 删除、F2 重命名、Ctrl+L 输入路径、↑↓ 移动选择
    this.list.addEventListener('keydown', (e) => this.onKey(e));
    // 面板被别的页签盖住、或重新露出来时，上传的行会离开或回到视野
    this.ro = new ResizeObserver(() => uploadSync(this.uq));
    this.ro.observe(this.list);
    // 拖放上传
    let depth = 0;
    const isFiles = (e) => [...(e.dataTransfer?.types || [])].includes('Files');
    this.el.addEventListener('dragenter', (e) => {
      if (!isFiles(e)) return;
      e.preventDefault(); e.stopPropagation();
      depth++;
      this.dropHint.textContent = t('松开上传到 {0}', this.path);
      this.el.classList.add('dropping');
    });
    this.el.addEventListener('dragover', (e) => { if (isFiles(e)) { e.preventDefault(); e.stopPropagation(); e.dataTransfer.dropEffect = 'copy'; } });
    this.el.addEventListener('dragleave', (e) => { e.stopPropagation(); if (--depth <= 0) { depth = 0; this.el.classList.remove('dropping'); } });
    const reset = () => { depth = 0; this.el.classList.remove('dropping'); };
    addEventListener('drop', reset, true);
    addEventListener('dragend', reset, true);
    document.addEventListener('dragleave', (e) => { if (!e.relatedTarget) reset(); });
    this.el.addEventListener('drop', (e) => {
      const files = [...(e.dataTransfer?.files || [])];
      if (!files.length) return;
      e.preventDefault(); e.stopPropagation(); depth = 0; this.el.classList.remove('dropping');
      this.upload(files);
    });
    ctxMenu(this.list, () => [
      { icon: 'upload', label: t('上传文件…'), fn: () => this.picker.click() },
      this.harmony ? null : { icon: 'folderPlus', label: t('新建文件夹…'), fn: () => this.newFolder() },
      { icon: 'refresh', label: t('刷新'), fn: () => this.load(this.path, { force: true }) },
      ...pluginMenuItems(this.hst, 'file', { serial: this.dev.serial, path: this.path, isDir: true }),
      '-',
      { icon: 'copy', label: t('复制当前路径'), fn: () => copyText(this.path) },
    ]);
  }

  // ---------------- 导航 ----------------
  go(p) {
    if (p === this.path) return;
    this.history.push(this.path);
    if (this.history.length > 50) this.history.shift();
    this.fwd = [];
    this.load(p);
  }
  /** 在历史里走一步：from 里取出目标，把当前位置压进 to */
  step(from, to) {
    const p = from.pop();
    if (!p) return;
    to.push(this.path);
    this.load(p);
  }
  back() { this.step(this.history, this.fwd); }
  forward() { this.step(this.fwd, this.history); }
  /** 面包屑换成路径输入框：回车跳转，Esc 或失焦恢复 */
  editPath() {
    if (this.editingPath) return;
    this.editingPath = true;
    const input = h('input', { class: 'input fb-path', value: this.path, spellcheck: 'false', autocomplete: 'off', 'aria-label': t('路径') });
    this.crumbs.replaceChildren(input);
    input.focus();
    input.select();
    let target = null;
    const done = (go) => {
      if (!this.editingPath) return;
      this.editingPath = false;
      this.renderCrumbs();
      if (go && target) this.go(target);
    };
    input.addEventListener('keydown', (e) => {
      e.stopPropagation();
      if (e.key === 'Enter') { e.preventDefault(); target = normalizePath(input.value, this.root); done(true); }
      else if (e.key === 'Escape') { e.preventDefault(); done(false); }
    });
    input.addEventListener('blur', () => done(false));
  }

  async load(p, { force = false, keepSel = false } = {}) {
    const seq = ++this.loadSeq;
    const cached = this.cache.get(p);
    if (cached && !force) this.show(p, cached, keepSel);    // 立即显示缓存
    else if (!cached) this.list.replaceChildren(h('div', { class: 'fb-empty' }, h('span', { class: 'spin' }), t('正在读取…')));
    this.el.classList.add('loading');
    try {
      const r = await this.call('list', { path: p });
      if (seq !== this.loadSeq) return;               // 期间又打开了别的目录
      this.opened = true;
      this.cache.set(r.path, r);
      if (this.cache.size > 60) this.cache.delete(this.cache.keys().next().value);
      this.show(r.path, r, keepSel || !!cached);
    } catch (e) {
      if (seq !== this.loadSeq) return;
      this.cache.delete(p);
      // 打开的是记住的 / 历史里的目录，而它已经被删掉或无权访问：往上退到能打开的目录
      if (!this.opened && p !== this.root) {
        const up = p.replace(/\/[^/]+\/?$/, '') || this.root;
        toast(e.message, { kind: 'bad', ms: 4000 });
        this.load(up === this.root || up.startsWith(this.root + '/') ? up : this.root);
        return;
      }
      if (cached) { toast(e.message, { kind: 'bad', ms: 4000 }); return; }
      this.list.replaceChildren(h('div', { class: 'fb-empty' }, h('span', {}, e.message), h('button', { class: 'btn', type: 'button', onclick: () => this.load(p, { force: true }) }, t('重试'))));
    } finally { if (seq === this.loadSeq) this.el.classList.remove('loading'); }
  }
  show(p, r, keepSel) {
    const changed = p !== this.path;
    this.path = r.path || p; this.parent = r.parent; this.entries = r.items || []; this.space = r.space;
    pref.set('files_path_' + this.dev.serial, this.path);
    if (changed || !keepSel) { this.selected.clear(); this.filter.value = ''; }
    this.render();
    if (changed) this.list.scrollTop = 0;
    uploadSync(this.uq);
  }

  // ---------------- 显示 ----------------
  visible() {
    const q = this.filter.value.trim().toLowerCase();
    let arr = this.entries.filter(e => (this.showHidden || !e.name.startsWith('.')) && (!q || e.name.toLowerCase().includes(q)));
    const by = this.sort;
    const pinMedia = this.ios && this.path === '/';
    arr = arr.slice().sort((a, b) => (pinMedia ? ((b.name === 'Media') - (a.name === 'Media')) : 0)
      || (b.dir - a.dir)
      || (by === 'time' ? b.mtime - a.mtime : by === 'size' ? b.size - a.size : 0)
      || a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: 'base' }));
    return arr;
  }
  renderCrumbs() {
    if (this.editingPath) return;
    const parts = this.path.split('/').filter(Boolean);
    const out = [];
    if (this.ios) {
      out.push(h('button', { class: 'fb-crumb' + (!parts.length ? ' cur' : ''), type: 'button', title: '/', onclick: () => this.go('/') }, t('根目录')));
    }
    let acc = '';
    parts.forEach((p, i) => {
      acc += '/' + p;
      const target = acc;
      // /sdcard 显示成“存储”，/storage/emulated/0 同理；鸿蒙的文档目录上面的层级不显示
      if (this.harmony && acc !== HOS_ROOT && !acc.startsWith(HOS_ROOT + '/')) return;
      const label = (this.ios && i === 0 && p === 'Media') ? t('媒体目录') : acc === HOS_ROOT ? t('文档') : (i === 0 && p === 'sdcard') ? t('存储') : (acc === '/storage/emulated/0' ? t('存储') : p);
      if (acc === '/storage' || acc === '/storage/emulated') return;
      if (out.length) out.push(h('span', { class: 'fb-sep' }, '›'));
      out.push(h('button', { class: 'fb-crumb' + (i === parts.length - 1 ? ' cur' : ''), type: 'button', title: target, onclick: () => this.go(target) }, label));
    });
    this.crumbs.replaceChildren(...out);
    // 太长时滚动到最后一段
    requestAnimationFrame(() => { this.crumbs.scrollLeft = this.crumbs.scrollWidth; });
  }
  render() {
    this.renderCrumbs();
    this.upBtn.disabled = !this.parent;
    this.backBtn.disabled = !this.history.length;
    this.forwardBtn.disabled = !this.fwd.length;
    const arr = this.visible();
    this.shown = arr;
    this.list.classList.toggle('grid', this.view === 'grid');
    const hidden = this.entries.length - this.entries.filter(e => this.showHidden || !e.name.startsWith('.')).length;
    const sel = [...this.selected].filter(n => arr.some(e => e.name === n));
    const selSize = arr.filter(e => sel.includes(e.name) && !e.dir).reduce((a, e) => a + e.size, 0);
    this.status.replaceChildren(...[
      h('span', {}, sel.length ? t('已选 {0} 项', sel.length) + (selSize ? ' · ' + fmtSize(selSize) : '') : t('{0} 项', arr.length) + (hidden ? ' · ' + t('{0} 个隐藏', hidden) : '')),
      sel.length ? h('button', { class: 'linkbtn', type: 'button', onclick: () => this.removeSelected() }, t('删除所选')) : null,
      sel.length ? h('button', { class: 'linkbtn', type: 'button', onclick: () => this.downloadSelected() }, t('下载所选')) : null,
      h('span', { class: 'fb-space' }, this.space ? t('可用 {0} / {1}', fmtSize(this.space.free), fmtSize(this.space.total)) : '')].filter(Boolean));
    if (!arr.length && !this.uq.jobs.some(j => j.dir === this.path)) {
      this.list.replaceChildren(h('div', { class: 'fb-empty' }, this.filter.value ? t('没有匹配的文件') : t('这个文件夹是空的')));
      return;
    }
    // 大目录分批渲染，先出前 200 项，滚动到底再补
    this.rendered = 0;
    this.list.replaceChildren();
    this.renderMore();
    this.renderUploads();
    if (!this.onScroll) {
      this.onScroll = () => { if (this.list.scrollTop + this.list.clientHeight > this.list.scrollHeight - 300) this.renderMore(); uploadSync(this.uq); };
      this.list.addEventListener('scroll', this.onScroll, { passive: true });
    }
    this.observeThumbs();
  }
  renderMore() {
    const arr = this.shown || [];
    if (this.rendered >= arr.length) return;
    const end = Math.min(arr.length, this.rendered + 200);
    const frag = document.createDocumentFragment();
    for (let i = this.rendered; i < end; i++) frag.append(this.row(arr[i]));
    this.list.append(frag);
    this.rendered = end;
    this.observeThumbs();
  }

  // ---------------- 上传中的行 ----------------
  /** 上传中的文件排在列表最前面 */
  renderUploads() {
    this.list.querySelectorAll('.fb-row.up').forEach(r => r.remove());
    this.list.prepend(...this.uq.jobs.filter(j => j.dir === this.path).map(j => this.uploadRow(j)));
  }
  renderUpload(job) {
    const row = this.list.querySelector(`.fb-row.up[data-up="${job.id}"]`);
    if (!this.uq.jobs.includes(job)) { if (row) row.remove(); return; }
    if (row) this.paintUpload(row, job);
    else if (job.dir === this.path) this.renderUploads();
  }
  uploadRow(job) {
    const row = h('div', { class: 'fb-row up', 'data-up': job.id, title: job.dir + '/' + job.name },
      h('span', { class: 'fb-ico' }),
      h('div', { class: 'fb-t' }, h('b', {}, job.name),
        h('div', { class: 'fb-prog', role: 'progressbar', 'aria-valuemin': '0', 'aria-valuemax': '100' }, h('i')),
        h('small', { class: 'fb-err' })),
      h('span', { class: 'fb-pct' }),
      h('div', { class: 'fb-acts' }, ib('refresh', t('重试'), () => uploadRetry(this.uq, job)), ib('x', t('移除'), () => uploadRemove(this.uq, job))));
    this.paintUpload(row, job);
    return row;
  }
  paintUpload(row, job) {
    const on = job.state === 'sending' || job.state === 'pushing';
    const pct = job.state === 'pushing' && job.pct > 0;
    const n = job.state === 'done' ? 100 : pct ? Math.min(Math.round(job.pct * 100), 99) : 0;
    row.className = 'fb-row up ' + job.state;
    // 失败时悬停看到原因（缩略图视图里只显示得下名称）
    row.title = job.error || job.dir + '/' + job.name;
    const ico = row.querySelector('.fb-ico');
    ico.innerHTML = svg(job.state === 'done' ? 'check' : job.state === 'failed' ? 'alert' : KIND_ICON[FILE_KIND(job.name, false)]);
    ico.className = 'fb-ico ' + (job.state === 'done' ? 'k-done' : job.state === 'failed' ? 'k-bad' : 'k-' + FILE_KIND(job.name, false));
    const bar = row.querySelector('.fb-prog');
    bar.classList.toggle('indet', on && !pct);
    // 来回滚动时宽度由样式决定，不写行内宽度
    bar.firstChild.style.width = on && !pct ? '' : n + '%';
    bar.setAttribute('aria-valuenow', String(n));
    row.querySelector('.fb-pct').textContent = pct ? n + '%' : '';
    row.querySelector('.fb-err').textContent = job.error;
  }
  full(e) { return this.path.replace(/\/$/, '') + '/' + e.name; }
  row(e) {
    const full = this.full(e), kind = FILE_KIND(e.name, e.dir);
    const icon = h('span', { class: 'fb-ico k-' + kind, html: svg(KIND_ICON[kind]) });
    if (kind === 'image') icon.dataset.thumb = full;
    const el = h('div', {
      class: 'fb-row' + (e.dir ? ' dir' : '') + (this.selected.has(e.name) ? ' sel' : ''), title: full, 'data-name': e.name,
      onclick: (ev) => this.onClick(ev, e),
      ondblclick: () => this.open(e),
    }, icon,
      h('div', { class: 'fb-t' }, h('b', {}, (this.ios && this.path === '/' && e.name === 'Media') ? t('媒体目录') + ' (Media)' : e.name), h('small', {}, (e.dir ? '' : fmtSize(e.size) + ' · ') + fmtTime(e.mtime))),
      h('div', { class: 'fb-acts' },
        e.dir ? null : ib('download', t('下载到电脑'), (ev) => { ev.stopPropagation(); this.download(e); }),
        ib('more', t('更多'), (ev) => { ev.stopPropagation(); this.select(e.name, false); menu(ev.currentTarget, this.items(e)); })));
    return ctxMenu(el, () => { if (!this.selected.has(e.name)) this.select(e.name, false); return this.items(e); });
  }
  items(e) {
    const full = this.full(e), kind = FILE_KIND(e.name, e.dir);
    const multi = this.selected.size > 1 && this.selected.has(e.name);
    const save = isLocalHost() ? { icon: 'folder', label: t('保存到电脑…'), fn: () => this.saveToComputer(multi ? this.shown.filter(x => this.selected.has(x.name)) : [e], { dir: pref.get('dl_dir', '') }) } : null;
    if (multi) return [
      { icon: 'download', label: t('下载所选（{0} 项）', this.selected.size), fn: () => this.downloadSelected() },
      save,
      '-',
      { icon: 'trash', label: t('删除所选（{0} 项）', this.selected.size), danger: true, fn: () => this.removeSelected() },
    ];
    const iosVirtualRoot = this.ios && this.path === '/';
    return [
      e.dir ? { icon: 'folder', label: t('打开'), fn: () => this.go(full) }
        : ['image', 'video', 'audio', 'text'].includes(kind) ? { icon: 'max', label: t('预览'), fn: () => this.open(e) } : null,
      (kind === 'apk' || (this.harmony && /\.(hap|hsp)$/i.test(e.name)) || (this.ios && /\.ipa$/i.test(e.name))) ? { icon: 'package', label: t('安装到设备'), fn: () => this.installApk(full, e) } : null,
      e.dir ? null : { icon: 'download', label: t('下载到电脑'), fn: () => this.download(e) },
      iosVirtualRoot ? null : save,
      '-',
      (this.harmony || iosVirtualRoot) ? null : { icon: 'edit', label: t('重命名…'), fn: () => this.rename(e) },
      { icon: 'copy', label: t('复制路径'), fn: () => copyText(full) },
      ...pluginMenuItems(this.hst, 'file', { serial: this.dev.serial, path: full, isDir: !!e.dir }),
      '-',
      iosVirtualRoot ? null : { icon: 'trash', label: t('删除…'), danger: true, fn: () => this.remove([e]) },
    ];
  }

  // 图片缩略图：进入可视区域才加载，同时最多 3 个请求
  observeThumbs() {
    if (!this.io) {
      this.thumbQueue = []; this.thumbActive = 0;
      this.io = new IntersectionObserver((ents) => {
        for (const en of ents) if (en.isIntersecting) { this.io.unobserve(en.target); this.thumbQueue.push(en.target); }
        this.pumpThumbs();
      }, { root: this.list, rootMargin: '200px' });
    }
    this.list.querySelectorAll('.fb-ico[data-thumb]:not([data-obs])').forEach(el => { el.dataset.obs = '1'; this.io.observe(el); });
  }
  pumpThumbs() {
    while (this.thumbActive < 3 && this.thumbQueue.length) {
      const el = this.thumbQueue.shift();
      if (!el.isConnected) continue;
      this.thumbActive++;
      const img = new Image();
      const done = () => { this.thumbActive--; this.pumpThumbs(); };
      img.onload = () => { el.replaceChildren(img); el.classList.add('has-thumb'); done(); };
      img.onerror = done;
      img.src = this.previewUrl(el.dataset.thumb, this.view === 'grid' ? 240 : 96);
    }
  }

  // ---------------- 选择 ----------------
  onClick(ev, e) {
    if (ev.ctrlKey || ev.metaKey) { this.select(e.name, true); return; }
    if (ev.shiftKey && this.anchor) {
      const names = this.shown.map(x => x.name);
      const [a, b] = [names.indexOf(this.anchor), names.indexOf(e.name)].sort((x, y) => x - y);
      this.selected = new Set(names.slice(a, b + 1));
      this.render();
      return;
    }
    // 单击：文件夹直接打开；文件选中（再次单击或双击打开）
    if (e.dir) { this.go(this.full(e)); return; }
    if (this.selected.size === 1 && this.selected.has(e.name)) { this.open(e); return; }
    this.select(e.name, false);
  }
  select(name, toggle) {
    if (toggle) { this.selected.has(name) ? this.selected.delete(name) : this.selected.add(name); }
    else { this.selected = new Set([name]); }
    this.anchor = name;
    this.list.querySelectorAll('.fb-row').forEach(r => r.classList.toggle('sel', this.selected.has(r.dataset.name)));
    this.renderStatusOnly();
  }
  renderStatusOnly() {
    // 只更新状态栏（不重建列表）
    const arr = this.shown || [];
    const sel = arr.filter(e => this.selected.has(e.name));
    const selSize = sel.filter(e => !e.dir).reduce((a, e) => a + e.size, 0);
    const first = this.status.firstChild;
    if (first) first.textContent = sel.length ? t('已选 {0} 项', sel.length) + (selSize ? ' · ' + fmtSize(selSize) : '') : t('{0} 项', arr.length);
    this.status.querySelectorAll('.linkbtn').forEach(b => b.remove());
    if (sel.length) {
      const space = this.status.querySelector('.fb-space');
      this.status.insertBefore(h('button', { class: 'linkbtn', type: 'button', onclick: () => this.removeSelected() }, t('删除所选')), space);
      this.status.insertBefore(h('button', { class: 'linkbtn', type: 'button', onclick: () => this.downloadSelected() }, t('下载所选')), space);
    }
  }
  onKey(ev) {
    if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === 'l') { ev.preventDefault(); this.editPath(); return; }
    const arr = this.shown || [];
    if (!arr.length) return;
    const cur = arr.findIndex(e => e.name === this.anchor);
    const pick = (i) => {
      i = Math.max(0, Math.min(arr.length - 1, i));
      while (this.rendered <= i) this.renderMore();
      this.select(arr[i].name, false);
      const row = this.list.querySelector(`.fb-row[data-name="${CSS.escape(arr[i].name)}"]`);
      if (row) row.scrollIntoView({ block: 'nearest' });
    };
    const e = arr[cur];
    const step = this.view === 'grid' ? Math.max(1, Math.floor(this.list.clientWidth / 128)) : 1;
    switch (ev.key) {
      case 'ArrowDown': ev.preventDefault(); pick(cur < 0 ? 0 : cur + step); break;
      case 'ArrowUp': ev.preventDefault(); pick(cur < 0 ? 0 : cur - step); break;
      case 'ArrowRight': if (this.view === 'grid') { ev.preventDefault(); pick(cur + 1); } break;
      case 'ArrowLeft': if (this.view === 'grid') { ev.preventDefault(); pick(cur - 1); } break;
      case 'Enter': if (e) { ev.preventDefault(); this.open(e); } break;
      case 'Backspace': ev.preventDefault(); if (this.parent) this.go(this.parent); break;
      case 'Delete': if (this.selected.size) { ev.preventDefault(); this.removeSelected(); } break;
      case 'F2': if (e) { ev.preventDefault(); this.rename(e); } break;
      case 'a': if (ev.ctrlKey || ev.metaKey) { ev.preventDefault(); this.selected = new Set(arr.map(x => x.name)); this.render(); } break;
    }
  }
  toggleView() {
    this.view = this.view === 'grid' ? 'list' : 'grid';
    pref.set('files_view', this.view);
    this.viewBtn.innerHTML = svg(this.view === 'grid' ? 'logs' : 'grid');
    this.viewBtn.title = this.view === 'grid' ? t('列表视图') : t('缩略图视图');
    this.list.querySelectorAll('.fb-ico[data-obs]').forEach(el => { delete el.dataset.obs; el.classList.remove('has-thumb'); });
    this.render();
  }

  // ---------------- 打开 / 预览 ----------------
  open(e) {
    if (e.dir) { this.go(this.full(e)); return; }
    const kind = FILE_KIND(e.name, e.dir);
    if (['image', 'video', 'audio', 'text'].includes(kind)) this.preview(e, kind);
    else if (kind === 'apk' || (this.ios && /\.ipa$/i.test(e.name))) this.installApk(this.full(e), e);
    else this.download(e);
  }
  preview(e, kind) {
    const full = this.full(e);
    const files = (this.shown || []).filter(x => FILE_KIND(x.name, x.dir) === 'image');
    let idx = files.findIndex(x => x.name === e.name);
    const box = h('div', { class: 'fb-pv-body' });
    const title = h('span', { class: 'fb-pv-name' });
    const editBtn = ib('edit', t('编辑'), () => edit());
    const saveBtn = ib('check', t('保存 (Ctrl+S)'), () => save());
    const cancelBtn = ib('x', t('取消编辑'), () => show(cur, kind));
    // 当前显示的条目、读到的文本和读到的修改时间；编辑期间禁止自动刷新
    let cur = e, text = '', mtime = 0, size = e.size, editing = false;
    const show = async (item, k) => {
      const f = this.full(item);
      cur = item; editing = false;
      title.textContent = item.name + ' · ' + fmtSize(item.size);
      editBtn.hidden = saveBtn.hidden = cancelBtn.hidden = true;
      box.replaceChildren(h('span', { class: 'spin' }));
      if (k === 'image') {
        const img = h('img', { class: 'fb-pv-img', alt: item.name });
        img.onload = () => box.replaceChildren(img);
        img.onerror = () => box.replaceChildren(h('div', { class: 'fb-empty' }, t('无法显示这张图片')));
        img.src = this.previewUrl(f, item.size > 4 * 1048576 ? 2000 : 0);
      } else if (k === 'video' || k === 'audio') {
        if (item.size > 200 * 1048576) { box.replaceChildren(h('div', { class: 'fb-empty' }, t('文件较大，请下载后查看'))); return; }
        const m = h(k === 'video' ? 'video' : 'audio', { controls: true, autoplay: true, class: 'fb-pv-media', src: this.previewUrl(f) });
        box.replaceChildren(m);
      } else {
        try {
          const r = await fetch(this.previewUrl(f));
          const bytes = new Uint8Array(await r.arrayBuffer());
          // 严格按 UTF-8 解码：解不出来的文件（GBK 等）只读，编辑会把原编码破坏掉
          let utf8 = true;
          try { text = new TextDecoder('utf-8', { fatal: true }).decode(bytes); } catch { utf8 = false; text = new TextDecoder().decode(bytes); }
          mtime = item.mtime; size = item.size;
          // 512 KB 以内、不含 NUL 的 UTF-8 文本可以编辑
          editBtn.hidden = !utf8 || bytes.includes(0) || item.size > 512 * 1024;
          editBtn.title = !utf8 ? t('仅支持 UTF-8 编辑') : t('编辑');
          const notes = [item.size > 512 * 1024 ? t('…（只显示前 512 KB）') : null, !utf8 ? t('仅支持 UTF-8 编辑') : null].filter(Boolean);
          box.replaceChildren(h('pre', { class: 'fb-pv-text' }, text + (notes.length ? '\n\n' + notes.join('\n') : '')));
        } catch (err) { box.replaceChildren(h('div', { class: 'fb-empty' }, err.message)); }
      }
    };
    const edit = () => {
      if (editBtn.hidden || editing) return;
      editing = true;
      editBtn.hidden = true; saveBtn.hidden = cancelBtn.hidden = false;
      const ta = h('textarea', { class: 'fb-pv-text fb-pv-edit', value: text, spellcheck: 'false', 'aria-label': t('编辑') + ' ' + cur.name });
      box.replaceChildren(ta);
      ta.focus();
    };
    const save = async () => {
      if (!editing) return;
      const ta = box.querySelector('textarea');
      const content = ta.value;
      saveBtn.disabled = true;
      try {
        // 服务端按打开时的修改时间和大小核对设备上的文件：被其他程序改过或已删除就返回冲突，不覆盖；允许把文件清空
        const qs = new URLSearchParams({ serial: this.dev.serial, peer: this.hst.id });
        const r = await api('/api/files/text?' + qs, { method: 'POST', body: JSON.stringify({ path: this.full(cur), text: content, expect_mtime: mtime, expect_size: size }) });
        toast(t('已保存'), { kind: 'ok' });
        const after = await this.call('list', { path: this.path }).catch(() => null);
        const latest = after && (after.items || []).find(x => x.name === cur.name);
        Object.assign(cur, latest || r || {});
        text = content; mtime = cur.mtime; size = cur.size;
        this.load(this.path, { force: true, keepSel: true });
        editing = false;
        editBtn.hidden = false; saveBtn.hidden = cancelBtn.hidden = true;
        box.replaceChildren(h('pre', { class: 'fb-pv-text' }, text));
      } catch (err) {
        // 冲突：设备上的文件已经变了，保留编辑内容，由用户决定
        toast(err.status === 409 ? err.message : t('保存失败：') + err.message, { kind: 'bad', ms: err.status === 409 ? 7000 : 5000 });
      }
      saveBtn.disabled = false;
    };
    const nav = (d) => { if (kind !== 'image' || files.length < 2) return; idx = (idx + d + files.length) % files.length; show(files[idx], 'image'); };
    const dlg = dialog({
      title: '', cls: 'fb-preview',
      body: [h('div', { class: 'fb-pv-bar' }, title, editBtn, cancelBtn, saveBtn,
        kind === 'image' && files.length > 1 ? ib('chevLeft', t('上一张'), () => nav(-1)) : null,
        kind === 'image' && files.length > 1 ? h('span', { class: 'fb-pv-next' }, ib('chevLeft', t('下一张'), () => nav(1))) : null,
        ib('download', t('下载到电脑'), () => this.download(kind === 'image' ? files[idx] : cur)),
        isLocalHost() ? ib('folder', t('保存到电脑…'), () => this.saveToComputer([kind === 'image' ? files[idx] : cur])) : null,
        ib('x', t('关闭'), () => dlg.close())), box],
      actions: [],
    });
    dlg.addEventListener('keydown', (ev) => {
      if (ev.key === 'ArrowLeft') nav(-1);
      if (ev.key === 'ArrowRight') nav(1);
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === 's') { ev.preventDefault(); save(); }
    });
    show(e, kind);
  }

  // ---------------- 操作 ----------------
  upload(files) {
    if (!files.length) return;
    if (this.ios && this.path === '/') { toast(t('请先进入媒体目录或应用目录再操作'), { kind: 'bad' }); return; }
    // 上传的行排在列表最前面：先滚回最上面，让它们出现在眼前
    this.list.scrollTop = 0;
    addUploads(this.uq, files, this.path);
  }
  downloadUrl(full) {
    return withToken('/api/files/download?' + new URLSearchParams({ serial: this.dev.serial, peer: this.hst.id, path: full }));
  }
  /** 先弹“另存为”（需要用户的点击还在有效期内），再把响应体写进选中的文件 */
  async saveAs(e) {
    const hdl = await window.showSaveFilePicker({ suggestedName: e.name });
    const resp = await fetch(this.downloadUrl(this.full(e)));
    if (!resp.ok) {
      const j = await resp.json().catch(() => ({}));
      throw new Error(j.error || ('HTTP ' + resp.status));
    }
    await resp.body.pipeTo(hdl.writable);
  }
  /** 下载一个文件，按“下载保存位置”的设置落盘；返回是否成功 */
  async download(e) {
    const mode = dlMode();
    if (mode === 'folder') return this.saveToComputer([e], { dir: pref.get('dl_dir', '') });
    if (mode === 'ask' && window.showSaveFilePicker) return this.pickAndSave([e]);
    return this.browserDownload([e]);
  }
  /** 每次选择位置：多个文件时先选一个文件夹，全部保存进去 */
  async pickAndSave(arr) {
    const tt = toast(t('正在下载 {0}…', arr.length > 1 ? t('{0} 个文件', arr.length) : arr[0].name), { sticky: true });
    try {
      if (arr.length > 1) {
        const dir = await window.showDirectoryPicker({ mode: 'readwrite' });
        let ok = 0;
        for (const e of arr) {
          try { const r = await fetch(this.downloadUrl(this.full(e))); if (!r.ok) throw new Error((await r.json().catch(() => ({}))).error || ('HTTP ' + r.status)); await (await dir.getFileHandle(e.name, { create: true })).createWritable().then(w => r.body.pipeTo(w)); ok++; }
          catch (err) { if (err.name === 'AbortError') throw err; toast(t('下载 {0} 失败：', e.name) + err.message, { kind: 'bad', ms: 5000 }); }
        }
        tt.set(ok ? t('已保存 {0} 个文件', ok) : t('没有保存文件'), ok ? 'ok' : 'bad'); tt.close(3000);
        return ok > 0;
      }
      await this.saveAs(arr[0]);
      tt.set(t('已保存 {0}', arr[0].name), 'ok'); tt.close(3000);
      return true;
    } catch (err) {
      tt.close();
      if (err.name === 'AbortError') return false;
      // 选择位置的对话框打不开（浏览器不支持或没有用户手势）：退回浏览器的下载目录
      if (err instanceof TypeError || err.name === 'SecurityError' || err.name === 'NotAllowedError') return this.browserDownload(arr);
      toast(t('下载失败：') + err.message, { kind: 'bad', ms: 6000 });
      return false;
    }
  }
  /** 用浏览器下载：落到浏览器的下载目录；多个文件只提示一次 */
  async browserDownload(arr) {
    const multi = arr.length > 1;
    const tt = toast(t('正在下载 {0}…', multi ? t('{0} 个文件', arr.length) : arr[0].name), { sticky: true });
    let ok = 0;
    try {
      for (const e of arr) {
        const r = await fetch(this.downloadUrl(this.full(e)));
        if (!r.ok) {
          const j = await r.json().catch(() => ({}));
          throw new Error(j.error || ('HTTP ' + r.status));
        }
        const blob = await r.blob();
        const a = h('a', { href: URL.createObjectURL(blob), download: e.name });
        document.body.append(a);
        a.click();
        a.remove();
        setTimeout(() => URL.revokeObjectURL(a.href), 30000);
        ok++;
      }
      tt.set(ok ? (multi ? t('已开始下载 {0} 个文件（浏览器的下载目录）', ok) : t('已开始下载 {0}（浏览器的下载目录）', arr[0].name)) : t('没有下载文件'), ok ? 'ok' : 'bad');
      tt.close(ok ? 3500 : 6000);
    } catch (err) { tt.set(t('下载失败：') + err.message, 'bad'); tt.close(6000); }
    return ok > 0;
  }
  /** 保存到这台电脑上的文件夹（仅本机）：DroidBridge 直接从设备取回，文件夹会整个取回；没有指定文件夹时先问一次 */
  async saveToComputer(entries, opts = {}) {
    if (!isLocalHost()) return this.browserDownload(entries);
    // 远程电脑上的设备只能取回文件：文件夹要进去多选
    const dirs = entries.filter(e => e.dir);
    if (dirs.length && this.hst.id !== 'local') {
      toast(t('远程设备暂不支持整个文件夹保存，请进入文件夹后多选文件'), { kind: 'bad', ms: 6000 });
      entries = entries.filter(e => !e.dir);
      if (!entries.length) return false;
    }
    let dir = opts.dir || pref.get('dl_dir', '');
    if (!dir) {
      dir = await pickFolderDialog(t('保存到文件夹'), '');
      if (!dir) return false;
      if (dlMode() === 'folder') pref.set('dl_dir', dir);
    }
    const tt = toast(t('正在保存 {0}…', entries.length > 1 ? t('{0} 个文件', entries.length) : entries[0].name), { sticky: true });
    try {
      const r = await api('/api/files/save?peer=' + encodeURIComponent(this.hst.id), { method: 'POST', body: JSON.stringify({ serial: this.dev.serial, paths: entries.map(e => this.full(e)), dir }) });
      const failed = r.failed || [];
      if (failed.length) toast(t('{0} 个文件保存失败：', failed.length) + failed[0].error, { kind: 'bad', ms: 6000 });
      if (!(r.saved || []).length) { tt.close(); return false; }
      tt.set(t('已保存到 {0}', r.dir), 'ok');
      const el = $('#toasts').lastElementChild;
      if (el) el.append(h('button', { class: 'linkbtn', type: 'button', onclick: () => { el.remove(); revealLocal(r.saved[0]); } }, t('打开所在文件夹')));
      tt.close(6000);
      return failed.length === 0;
    } catch (err) { tt.set(t('保存失败：') + err.message, 'bad'); tt.close(6000); return false; }
  }
  /** 下载选中的文件（文件夹只能在“保存到电脑”时整个取回） */
  async downloadSelected() {
    const all = (this.shown || []).filter(e => this.selected.has(e.name));
    const files = all.filter(e => !e.dir);
    if (!all.length) return;
    let mode = dlMode();
    if (!files.length) { toast(mode === 'folder' ? t('请用“保存到电脑…”取回整个文件夹') : t('文件夹不能直接下载，请进入后选择文件')); return; }
    if (mode === 'folder') return this.saveToComputer(all, { dir: pref.get('dl_dir', '') });
    if (files.length < all.length) toast(t('文件夹不能直接下载，已跳过 {0} 个', all.length - files.length));
    // 多个文件：浏览器支持逐个写盘时先选一个文件夹，按真实的成功 / 失败数报告
    if (mode === 'ask' && window.showSaveFilePicker) return this.pickAndSave(files);
    return this.browserDownload(files);
  }
  /** 定位到当前前台应用的目录：先问前台应用的包名，再看它在 Android/data、obb、media 下有哪些目录 */
  async locateApp() {
    const tt = toast(t('正在查找当前应用…'), { sticky: true });
    try {
      const r = await api('/api/apps/foreground?peer=' + encodeURIComponent(this.hst.id), { method: 'POST', body: JSON.stringify({ serial: this.dev.serial }) });
      if (!r.pkg) { tt.set(t('没有识别到前台应用'), 'bad'); tt.close(4000); return; }
      const d = await this.call('appdir', { pkg: r.pkg });
      tt.close();
      const dirs = d.dirs || [];
      if (!dirs.length) { toast(t('没有找到 {0} 的应用目录', r.pkg), { kind: 'bad', ms: 4000 }); return; }
      if (dirs.length === 1) return this.go(dirs[0]);
      menu(this.appBtn, dirs.map(p => ({ icon: 'folder', label: p, fn: () => this.go(p) })));
    } catch (e) { tt.set(e.message, 'bad'); tt.close(5000); }
  }
  async rename(e) {
    const to = await promptDialog(t('重命名'), e.name, { value: e.name });
    if (to === null || to.trim() === e.name || !to.trim()) return;
    try {
      await this.call('rename', { path: this.full(e), to: to.trim() });
      toast(t('已重命名'), { kind: 'ok' });
      this.selected = new Set([to.trim()]);
      this.load(this.path, { force: true, keepSel: true });
    } catch (err) { toast(err.message, { kind: 'bad', ms: 5000 }); }
  }
  async remove(arr) {
    const one = arr.length === 1 ? arr[0] : null;
    const title = one ? t('删除“{0}”？', one.name) : t('删除 {0} 项？', arr.length);
    const desc = arr.some(e => e.dir) ? t('文件夹及其中的内容都会被删除，无法恢复。') : t('文件会被删除，无法恢复。');
    if (!await confirmDialog(title, desc, t('删除'), true)) return;
    try {
      await this.call('delete', { paths: arr.map(e => this.full(e)) });
      toast(t('已删除'), { kind: 'ok' });
      this.selected.clear();
      this.load(this.path, { force: true });
    } catch (err) { toast(err.message, { kind: 'bad', ms: 5000 }); this.load(this.path, { force: true }); }
  }
  removeSelected() { const arr = (this.shown || []).filter(e => this.selected.has(e.name)); if (arr.length) this.remove(arr); }
  async newFolder() {
    if (this.ios && this.path === '/') { toast(t('请先进入媒体目录或应用目录再操作'), { kind: 'bad' }); return; }
    const name = await promptDialog(t('新建文件夹'), null, { placeholder: t('文件夹名称') });
    if (name === null || !name.trim()) return;
    try {
      await this.call('mkdir', { path: this.path, to: name.trim() });
      toast(t('已创建'), { kind: 'ok' });
      this.selected = new Set([name.trim()]);
      this.load(this.path, { force: true, keepSel: true });
    } catch (err) { toast(err.message, { kind: 'bad', ms: 5000 }); }
  }
  async installApk(full, e) {
    const isHap = this.harmony && /\.(hap|hsp)$/i.test(e.name);
    const viaContainer = this.harmony && !isHap;
    // 鸿蒙设备装 APK 走兼容容器，需要亮屏并解锁；.hap/.hsp 直接通过 hdc install 安装
    const tip = viaContainer ? t('会在手机上打开这个文件并完成安装，手机需要亮屏并解锁。') : t('部分手机会在设备上弹出安装确认。');
    if (!await confirmDialog(t('安装“{0}”？', e.name), tip, t('安装'))) return;
    const tt = toast(t((viaContainer ? '正在传输 ' : '正在安装 ') + '{0}…', e.name), { sticky: true });
    // 鸿蒙设备安装 APK 用时长，后台会报告进行到哪一步
    const stage = viaContainer ? await installStage(this.hst.id, this.dev.serial, e.name, text => tt.set(text)) : null;
    try {
      const r = await this.call('install', { path: full, ...(stage ? { job: stage.job } : {}) });
      tt.set(r.msg || t('已安装'), 'ok'); tt.close(3000);
    } catch (err) {
      // 鸿蒙设备安装出错时，原因里已经写了接下来该怎么做
      tt.set((this.harmony ? err.message : t('安装失败：') + installError(err.message)), 'bad'); tt.close(7000);
    } finally { if (stage) stage.stop(); }
  }
  destroy() {
    if (this.io) this.io.disconnect();
    this.ro.disconnect();
    this.uq.views.delete(this);
    uploadSync(this.uq);
  }
}

/** 单独的文件管理窗口；返回里面的 FileBrowser */
function filesDialog(hst, dev) {
  const fb = new FileBrowser(hst, dev);
  const dlg = dialog({ title: t('文件管理') + ' · ' + (dev.model || dev.serial), cls: 'files', body: [fb.el], actions: [] });
  dlg.addEventListener('close', () => fb.destroy());
  // 对话框里也放一个关闭按钮（标题栏右侧）
  const head = dlg.querySelector('.dlg-h');
  if (head) head.append(ib('x', t('关闭'), () => dlg.close()));
  setTimeout(() => fb.list.focus({ preventScroll: true }), 50);
  return fb;
}
