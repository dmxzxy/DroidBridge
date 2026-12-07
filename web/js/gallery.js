// 相册：截图与录屏
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

function isLocalHost() {
  const h = location.hostname;
  return h === '127.0.0.1' || h === 'localhost' || h === '::1' || h === '[::1]';
}

// 能否把媒体文件复制到剪贴板：本机走系统剪贴板（文件，飞书 / 微信里可直接粘贴）；
// 远程浏览器只能复制截图图片（需要 HTTPS）
function canCopyMedia(item) {
  if (isLocalHost()) return true;
  return item.kind === 'shot' && isSecureContext && !!(navigator.clipboard && navigator.clipboard.write) && typeof ClipboardItem !== 'undefined';
}

async function copyMedia(item, quiet) {
  try {
    if (isLocalHost()) {
      await api('/api/media/copy?name=' + encodeURIComponent(item.name), { method: 'POST', body: '{}' });
    } else {
      // 把 Promise 交给 ClipboardItem，保住点击的用户手势（Safari 需要）
      const blob = fetch(withToken(item.url)).then(r => { if (!r.ok) throw new Error(r.statusText); return r.blob(); })
        .then(b => b.type === 'image/png' ? b : new Blob([b], { type: 'image/png' }));
      await navigator.clipboard.write([new ClipboardItem({ 'image/png': blob })]);
    }
    if (!quiet) toast(t('已复制，可直接粘贴发送'), { kind: 'ok' });
    return true;
  } catch (e) { toast(t('复制失败：') + e.message, { kind: 'bad', ms: 4000 }); }
  return false;
}

// 相册入口上的“有新内容”小点，打开相册后消失
function galleryMarkNew(on) {
  for (const b of document.querySelectorAll('.gal-btn')) b.classList.toggle('new', on);
}

// 截图缩略图从画面飞向相册入口
function galleryFly(blob, from) {
  const to = [...document.querySelectorAll('.gal-btn')].find(b => b.offsetParent);
  if (!blob || !from || !to || matchMedia('(prefers-reduced-motion: reduce)').matches) return;
  const a = from.getBoundingClientRect(), b = to.getBoundingClientRect();
  if (!a.width || !b.width) return;
  const url = URL.createObjectURL(blob);
  const img = h('img', { class: 'gal-fly', src: url, style: `left:${a.left}px;top:${a.top}px;width:${a.width}px;height:${a.height}px` });
  document.body.append(img);
  const dx = b.left + b.width / 2 - (a.left + a.width / 2), dy = b.top + b.height / 2 - (a.top + a.height / 2);
  const k = Math.max(0.04, Math.min(b.width / a.width, b.height / a.height));
  const anim = img.animate([
    { transform: 'none', opacity: 1 },
    { transform: 'scale(.92)', opacity: 1, offset: 0.2 },
    { transform: `translate(${dx}px,${dy}px) scale(${k})`, opacity: 0.4 },
  ], { duration: 650, easing: 'cubic-bezier(.5,0,.75,0)' });
  const done = () => { img.remove(); URL.revokeObjectURL(url); };
  anim.onfinish = done; anim.oncancel = done;
}

// 截图 / 录屏完成后的提示：带“复制”“查看”按钮；from/blob 给出时播放飞入相册的动画
async function galleryHint(item, from, blob) {
  galleryMarkNew(true);
  galleryFly(blob, from);
  // 设置里开了“截屏后复制到剪贴板”：保存后直接复制，剪贴板里只留最新这一张
  const copied = item.kind === 'shot' && pref.get('shotcopy', '0') === '1' && canCopyMedia(item) && await copyMedia(item, true);
  toast(item.kind === 'rec' ? t('录屏已保存') : copied ? t('已截图并复制到剪贴板') : t('已保存到相册'), { kind: 'ok', sticky: true });
  const el = $('#toasts').lastElementChild;
  if (el) {
    if (canCopyMedia(item)) el.append(h('button', { class: 'linkbtn', type: 'button', onclick: () => { el.remove(); copyMedia(item); } }, t('复制')));
    el.append(h('button', { class: 'linkbtn', type: 'button', onclick: () => { el.remove(); openGallery(item.name); } }, t('查看')));
    setTimeout(() => el.remove(), 6000);
  }
}

async function openGallery(locate) {
  if (document.querySelector('dialog.gallery')) return;
  galleryMarkNew(false);
  const dlg = h('dialog', { class: 'gallery' });
  let items = [];
  let dir = '';
  let filter = 'all';        // all | shot | rec
  let device = 'all';
  let previewIndex = -1;
  let prevLayer = null;
  const selected = new Set();      // 多选的文件名；有选中项时单击卡片是切换选择，没有时单击是预览
  let anchorName = null;          // Shift 范围选择的起点
  let suppressClick = false;      // 触屏长按后的那次点击不当作单击

  const title = h('div', { class: 'dlg-h', style: 'display:flex;align-items:center;justify-content:space-between' },
    h('span', {}, t('相册')), ib('x', t('关闭'), () => dlg.close()));
  const bar = h('div', { class: 'gal-bar' });
  const body = h('div', { class: 'gal-body' });

  // 筛选：全部 / 截图 / 录屏
  const segBtns = {};
  const seg = h('div', { class: 'seg' },
    [['all', t('全部')], ['shot', t('截图')], ['rec', t('录屏')]].map(([k, l]) =>
      (segBtns[k] = h('button', { type: 'button', onclick: () => setFilter(k) }, l))));

  // 设备下拉
  const devSel = h('select', { class: 'select', onchange: () => { device = devSel.value; render(); } });

  // 媒体目录路径（点击复制）
  const dirEl = h('span', { class: 'gal-dir', title: t('点击复制') }, '');
  dirEl.onclick = () => { if (dir) copyText(dir); };

  // 打开文件夹（仅本机）
  const openBtn = h('button', { class: 'btn', type: 'button', hidden: !isLocalHost(), onclick: () => {
    api('/api/media/reveal', { method: 'POST', body: '{}' }).catch(e => toast(e.message, { kind: 'bad' }));
  } }, t('打开文件夹'));

  // 多选：已选数量与批量操作
  const selCount = h('span', { class: 'gal-sel', hidden: true });
  const copySel = h('button', { class: 'btn', type: 'button', hidden: true, onclick: () => copySelected() }, t('复制'));
  const dlSel = h('button', { class: 'btn', type: 'button', hidden: true, onclick: () => downloadSelected() }, t('下载'));
  const delSel = h('button', { class: 'btn danger', type: 'button', hidden: true, onclick: () => deleteSelected() }, t('删除'));

  bar.append(seg, devSel, dirEl, selCount, copySel, dlSel, delSel, openBtn);

  const form = h('form', { method: 'dialog' }, title, bar, body);
  dlg.append(form);
  dlg.addEventListener('close', () => { dlg.remove(); });
  // 预览层打开时，Esc 只关闭预览层而不是整个相册；有选中项时先取消选择
  dlg.addEventListener('cancel', (e) => {
    if (previewIndex >= 0) { e.preventDefault(); closePreview(); }
    else if (selected.size) { e.preventDefault(); selected.clear(); renderSel(); }
  });
  // 键盘：← / → 切换上一张 / 下一张，Delete 删除当前并跳到下一张（预览打开时）
  dlg.addEventListener('keydown', (e) => {
    if (previewIndex < 0) return;
    const list = filtered();
    if (e.key === 'Delete') { e.preventDefault(); deleteCurrent(); return; }
    if (list.length <= 1) return;
    if (e.key === 'ArrowLeft') { e.preventDefault(); const ni = (previewIndex - 1 + list.length) % list.length; closePreview(); openPreview(ni); }
    else if (e.key === 'ArrowRight') { e.preventDefault(); const ni = (previewIndex + 1) % list.length; closePreview(); openPreview(ni); }
  });
  document.body.append(dlg);

  function setFilter(k) {
    filter = k;
    for (const key in segBtns) segBtns[key].classList.toggle('on', key === k);
    render();
  }

  function filtered() {
    return items.filter(it => (filter === 'all' || it.kind === filter) && (device === 'all' || it.device === device));
  }

  function fmtDate(ts) {
    const d = new Date(ts * 1000);
    const today = new Date(); today.setHours(0, 0, 0, 0);
    const yest = new Date(today); yest.setDate(yest.getDate() - 1);
    const day = new Date(d); day.setHours(0, 0, 0, 0);
    if (day.getTime() === today.getTime()) return t('今天');
    if (day.getTime() === yest.getTime()) return t('昨天');
    const mo = d.getMonth() + 1, dd = d.getDate();
    return d.getFullYear() + '-' + String(mo).padStart(2, '0') + '-' + String(dd).padStart(2, '0');
  }

  function fmtTime(ts) {
    const d = new Date(ts * 1000);
    return String(d.getHours()).padStart(2, '0') + ':' + String(d.getMinutes()).padStart(2, '0');
  }

  function fmtDur(secs) {
    secs = Math.max(0, Math.round(secs));
    const m = Math.floor(secs / 60), s = secs % 60;
    return String(m).padStart(2, '0') + ':' + String(s).padStart(2, '0');
  }

  function openPreview(i) {
    previewIndex = i;
    renderPreview();
  }

  function closePreview() {
    if (prevLayer) { prevLayer.remove(); prevLayer = null; }
    previewIndex = -1;
  }

  // ---- 多选 ----
  const selectedItems = () => items.filter(it => selected.has(it.name));
  function toggleSel(name) {
    selected.has(name) ? selected.delete(name) : selected.add(name);
    anchorName = name;
    renderSel();
  }
  /** Shift 点击：从上次点的卡片到这一张全部选中 */
  function selectRange(name) {
    const names = filtered().map(it => it.name);
    const [a, b] = [names.indexOf(anchorName), names.indexOf(name)].sort((x, y) => x - y);
    if (a < 0) { toggleSel(name); return; }
    for (const n of names.slice(a, b + 1)) selected.add(n);
    renderSel();
  }
  function clickCard(ev, it, idx) {
    if (suppressClick) { suppressClick = false; return; }
    if (ev.shiftKey && anchorName) return selectRange(it.name);
    if (ev.ctrlKey || ev.metaKey || selected.size) return toggleSel(it.name);
    openPreview(idx);
  }
  /** 触屏长按进入多选 */
  function longPress(el, it) {
    let timer = null;
    el.addEventListener('pointerdown', (e) => {
      if (e.pointerType === 'mouse' || e.button !== 0) return;
      timer = setTimeout(() => { timer = null; suppressClick = true; if (!selected.has(it.name)) toggleSel(it.name); }, 500);
    });
    const cancel = () => { clearTimeout(timer); timer = null; };
    el.addEventListener('pointerup', cancel);
    el.addEventListener('pointercancel', cancel);
    el.addEventListener('pointerleave', cancel);
  }
  /** 更新卡片上的选中样式和工具条上的“已选 N 项”；已不存在的文件不再算选中 */
  function renderSel() {
    for (const n of [...selected]) if (!items.some(it => it.name === n)) selected.delete(n);
    const n = selected.size;
    selCount.textContent = t('已选 {0} 项', n);
    selCount.hidden = dlSel.hidden = delSel.hidden = !n;
    copySel.hidden = !n || !isLocalHost();
    for (const card of body.querySelectorAll('.gal-card')) {
      const on = selected.has(card.dataset.name);
      card.classList.toggle('sel', on);
      card.querySelector('.gal-check').checked = on;
    }
  }
  async function deleteSelected() {
    const arr = selectedItems();
    if (!arr.length) return;
    if (!await confirmDialog(t('删除 {0} 项？', arr.length), t('文件会被删除，无法恢复。'), t('删除'), true)) return;
    try {
      const r = await api('/api/media/delete', { method: 'POST', body: JSON.stringify({ names: arr.map(it => it.name) }) });
      const failed = r.failed || [];
      arr.filter(it => !failed.some(f => f.name === it.name)).forEach(it => selected.delete(it.name));
      if (failed.length) toast(t('{0} 个文件无法删除：', failed.length) + failed[0].error, { kind: 'bad', ms: 6000 });
      await load();
    } catch (e) { toast(e.message, { kind: 'bad' }); }
  }
  function downloadSelected() {
    const arr = selectedItems();
    for (const it of arr) { const a = h('a', { href: withToken(it.url), download: it.name }); document.body.append(a); a.click(); a.remove(); }
    if (arr.length) toast(t('已开始下载 {0} 个文件（浏览器的下载目录）', arr.length), { kind: 'ok' });
  }
  async function copySelected() {
    const arr = selectedItems();
    if (!arr.length) return;
    try {
      await api('/api/media/copy', { method: 'POST', body: JSON.stringify({ names: arr.map(it => it.name) }) });
      toast(t('已复制，可直接粘贴发送'), { kind: 'ok' });
    } catch (e) { toast(t('复制失败：') + e.message, { kind: 'bad', ms: 4000 }); }
  }
  /** 删除预览中的这一张，然后显示下一张（最后一张时回到网格） */
  async function deleteCurrent() {
    const list = filtered();
    if (previewIndex < 0 || previewIndex >= list.length) return;
    const it = list[previewIndex];
    if (!await confirmDialog(t('删除'), t('确定要删除这个文件吗？'), t('删除'), true)) return;
    try {
      await api('/api/media/' + encodeURIComponent(it.name), { method: 'DELETE' });
      items = items.filter(x => x !== it);
      selected.delete(it.name);
      const left = filtered();
      if (!left.length) { closePreview(); render(); return; }
      previewIndex = Math.min(previewIndex, left.length - 1);
      renderPreview();
      render();
    } catch (e) { toast(e.message, { kind: 'bad' }); }
  }

  function renderPreview() {
    const list = filtered();
    if (previewIndex < 0 || previewIndex >= list.length) return;
    const it = list[previewIndex];
    // 从上一张直接跳过来时（Delete 键），先去掉旧的预览层
    if (prevLayer) prevLayer.remove();
    const url = withToken(it.url) + (it.kind === 'rec' && !it.url.startsWith('data:') ? '#t=0.1' : '');
    const prev = h('div', { class: 'gal-prev' });
    prevLayer = prev;
    const closeBtn = ib('x', t('关闭'), () => closePreview());
    const media = it.kind === 'shot'
      ? h('img', { src: url })
      : h('video', { src: url, controls: true, autoplay: true });
    const nameEl = h('span', { class: 'pname' }, it.name);
    const copyBtn = h('button', { class: 'btn', type: 'button', hidden: !canCopyMedia(it), title: t('复制后可直接粘贴到飞书、微信等'), onclick: () => copyMedia(it) }, t('复制'));
    const dl = h('button', { class: 'btn', type: 'button', onclick: () => { const a = h('a', { href: url, download: it.name }); a.click(); } }, t('下载'));
    const revealBtn = h('button', { class: 'btn', type: 'button', hidden: !isLocalHost(), onclick: () => api('/api/media/reveal?name=' + encodeURIComponent(it.name), { method: 'POST', body: '{}' }).catch(e => toast(e.message, { kind: 'bad' })) }, t('打开所在文件夹'));
    const delBtn = h('button', { class: 'btn danger', type: 'button', onclick: () => deleteCurrent() }, t('删除'));
    prev.append(
      h('div', { class: 'phead' }, closeBtn, nameEl),
      h('div', { class: 'pbody' }, media),
      h('div', { class: 'pfoot' }, copyBtn, dl, revealBtn, delBtn, h('span', { class: 'pname' }, it.device + ' · ' + fmtDate(it.time) + ' ' + fmtTime(it.time))));
    if (list.length > 1) {
      const prevBtn = h('button', { class: 'gal-nav prev-btn', type: 'button', html: svg('chevLeft') });
      prevBtn.onclick = () => { const ni = (previewIndex - 1 + list.length) % list.length; closePreview(); openPreview(ni); };
      const nextBtn = h('button', { class: 'gal-nav next-btn', type: 'button', html: svg('chevLeft') });
      nextBtn.style.transform = 'translateY(-50%) rotate(180deg)';
      nextBtn.onclick = () => { const ni = (previewIndex + 1) % list.length; closePreview(); openPreview(ni); };
      prev.append(prevBtn, nextBtn);
    }
    dlg.append(prev);
  }

  function render() {
    // 更新设备下拉
    const devices = [...new Set(items.map(it => it.device))].sort();
    const cur = device;
    devSel.replaceChildren(h('option', { value: 'all' }, t('全部')), ...devices.map(d => h('option', { value: d }, d)));
    devSel.value = devices.includes(cur) ? cur : 'all';
    device = devSel.value;
    dirEl.textContent = dir;

    const list = filtered();
    if (!list.length) { body.replaceChildren(h('div', { class: 'gal-empty' }, t('还没有截图或录屏'))); return; }
    const groups = new Map();
    for (const it of list) {
      const key = fmtDate(it.time);
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(it);
    }
    const frag = document.createDocumentFragment();
    for (const [key, arr] of groups) {
      const grid = h('div', { class: 'gal-grid' });
      for (const it of arr) {
        const url = withToken(it.url) + (it.kind === 'rec' && !it.url.startsWith('data:') ? '#t=0.1' : '');
        let thumb;
        // 录屏用 <video> 显示首帧；演示里 mock 的 dataURL 是静态图，用 <img> 显示
        if (it.kind === 'shot' || it.url.startsWith('data:')) thumb = h('img', { class: 'thumb', src: url, loading: 'lazy' });
        else thumb = h('video', { class: 'thumb', src: url, preload: 'metadata', muted: true });
        const idx = list.indexOf(it);
        const card = ctxMenu(h('div', { class: 'gal-card' + (selected.has(it.name) ? ' sel' : ''), 'data-name': it.name, onclick: (ev) => clickCard(ev, it, idx) },
          h('input', { class: 'gal-check', type: 'checkbox', title: t('选择'), 'aria-label': t('选择'), checked: selected.has(it.name),
            onclick: (e) => e.stopPropagation(), onpointerdown: (e) => e.stopPropagation(), onchange: () => { if (card.querySelector('.gal-check').checked !== selected.has(it.name)) toggleSel(it.name); } }),
          thumb,
          h('div', { class: 'meta' }, h('span', { class: 'dev' }, it.device), h('div', { class: 'time' }, fmtTime(it.time)))), () => {
          // 右键选中的多项：批量操作
          if (selected.size > 1 && selected.has(it.name)) return [
            isLocalHost() ? { icon: 'copy', label: t('复制所选（{0} 项）', selected.size), fn: () => copySelected() } : null,
            { icon: 'download', label: t('下载所选（{0} 项）', selected.size), fn: () => downloadSelected() },
            '-',
            { icon: 'trash', label: t('删除所选（{0} 项）', selected.size), danger: true, fn: () => deleteSelected() },
          ].filter(Boolean);
          return [
          { icon: 'max', label: t('查看'), fn: () => openPreview(idx) },
          { icon: 'check', label: selected.has(it.name) ? t('取消选择') : t('选择'), fn: () => toggleSel(it.name) },
          canCopyMedia(it) ? { icon: 'copy', label: t('复制'), fn: () => copyMedia(it) } : null,
          { icon: 'download', label: t('下载'), fn: () => { const a = h('a', { href: withToken(it.url), download: it.name }); document.body.append(a); a.click(); a.remove(); } },
          isLocalHost() ? { icon: 'folder', label: t('打开所在文件夹'), fn: () => api('/api/media/reveal?name=' + encodeURIComponent(it.name), { method: 'POST', body: '{}' }).catch(e => toast(e.message, { kind: 'bad' })) } : null,
          ...(typeof pluginMediaItems === 'function' ? pluginMediaItems(it) : []),
          '-',
          { icon: 'trash', label: t('删除…'), danger: true, fn: async () => {
            if (!await confirmDialog(t('删除'), t('确定要删除这个文件吗？'), t('删除'), true)) return;
            try { await api('/api/media/' + encodeURIComponent(it.name), { method: 'DELETE' }); selected.delete(it.name); await load(); } catch (e) { toast(e.message, { kind: 'bad' }); }
          } },
          ];
        });
        longPress(card, it);
        // 录屏：在卡片右上角叠播放标记 + 时长（video 子元素不渲染，需放在卡片上）
        if (it.kind === 'rec') {
          const flag = h('span', { class: 'vid-flag' }, h('span', { html: svg('play') }).firstChild, h('span', { class: 'dur' }, ''));
          card.append(flag);
          thumb.addEventListener('loadedmetadata', () => {
            let d = thumb.duration;
            if (!isFinite(d)) {
              // 时长未知（某些分段流为 Infinity）：seek 到很大再读，或干脆不显示
              const old = thumb.currentTime;
              thumb.currentTime = 1e9;
              thumb.addEventListener('seeked', () => { flag.querySelector('.dur').textContent = fmtDur(thumb.duration); }, { once: true });
              thumb.currentTime = old;
            } else {
              flag.querySelector('.dur').textContent = fmtDur(d);
            }
          });
        }
        grid.append(card);
      }
      frag.append(h('div', { class: 'gal-group' }, h('div', { class: 'gal-group-t' }, key), grid));
    }
    body.replaceChildren(frag);
    renderSel();

    // 定位到指定文件
    if (locate) {
      const i = list.findIndex(it => it.name === locate);
      if (i >= 0) { openPreview(i); locate = null; }
    }
  }

  async function load() {
    const r = await api('/api/media');
    items = r.items || [];
    dir = r.dir || '';
    previewIndex = -1;
    render();
  }

  segBtns.all.classList.add('on');
  dlg.showModal();
  try { await load(); } catch (e) { body.replaceChildren(h('div', { class: 'gal-empty' }, e.message)); }
}
