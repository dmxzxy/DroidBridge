// 投屏快捷键：设置里按下组合键记录，投屏有焦点时按下就执行对应操作（这组按键不再发给手机）。
// 由 index.html 按顺序加载，共享全局作用域。
'use strict';

const HOTKEY_MODS = [['ctrl', 'Ctrl'], ['alt', 'Alt'], ['shift', 'Shift'], ['meta', /\bMac/i.test(navigator.platform) ? '⌘' : 'Win']];
// 默认只给最常用的几个；其余在设置里按需添加
const HOTKEYS = [
  { id: 'shot', label: '截取屏幕', key: 'ctrl+shift+s', run: v => v.screenshot() },
  { id: 'record', label: '录制屏幕', key: 'ctrl+shift+v', run: v => v.toggleRecord() },
  { id: 'fullscreen', label: '全屏', key: 'ctrl+shift+f', run: v => v.fullscreen() },
  { id: 'apps', label: '应用管理…', key: '', run: v => appsDialog(v.host, v.dev) },
  { id: 'files', label: '文件管理…', key: 'ctrl+shift+e', run: v => v.toggleFiles(true) },
  { id: 'typing', label: '输入文字', key: '', run: v => v.toggleTyping() },
  { id: 'audio', label: '转发声音', key: '', run: v => v.toggleAudio() },
  { id: 'logs', label: '日志', key: '', run: v => v.toggleLog() },
  { id: 'perf', label: '性能数据', key: '', run: v => v.togglePerf() },
  { id: 'notif', label: '下拉通知栏', key: '', run: v => v.send({ t: 'cmd', name: 'notif' }) },
  { id: 'quick', label: '快捷设置', key: '', run: v => v.send({ t: 'cmd', name: 'settings' }) },
  { id: 'screenOff', label: '关闭手机屏幕（投屏继续）', key: '', run: v => v.send({ t: 'power', on: false }) },
  { id: 'screenOn', label: '打开手机屏幕', key: '', run: v => v.send({ t: 'power', on: true }) },
  { id: 'reconnect', label: '重新连接', key: '', run: v => v.reconnect() },
  { id: 'close', label: '关闭投屏', key: 'ctrl+shift+x', run: v => v.close() },
];

/** 按键名：优先用物理键位（非拉丁键盘布局、Shift+数字也能对上），没有时用 e.key */
function hotkeyName(e) {
  const m = /^(?:Key([A-Z])|Digit([0-9]))$/.exec(e.code || '');
  if (m) return (m[1] || m[2]).toLowerCase();
  if (e.code === 'Space' || e.key === ' ') return 'space';
  return String(e.key || '').toLowerCase();
}

/** 按键事件 → 组合键（如 ctrl+shift+s）。必须带 Ctrl / Alt / ⌘，否则返回空：普通按键都要发给手机 */
function hotkeyOf(e) {
  if (!e.ctrlKey && !e.altKey && !e.metaKey) return '';
  if (e.key === 'Control' || e.key === 'Alt' || e.key === 'Shift' || e.key === 'Meta') return '';
  return [...HOTKEY_MODS.filter(([m]) => e[m + 'Key']).map(([m]) => m), hotkeyName(e)].join('+');
}

/** 焦点在输入框里时不触发快捷键（投屏自己的隐藏输入区除外） */
function hotkeyInField(e, v) {
  const el = e.target;
  if (!el || !el.tagName) return false;
  if (v && el === v.ime) return false;
  if (el.isContentEditable) return true;
  return el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT';
}

/** 当前生效的快捷键：默认值加上设置里的修改（空字符串 = 取消） */
function hotkeys() {
  let set = {};
  try { set = JSON.parse(pref.get('hotkeys', '{}')) || {}; } catch {}
  return HOTKEYS.map(a => ({ ...a, key: a.id in set ? set[a.id] : a.key }));
}

/** 投屏里按下的键是不是某个快捷键；是就执行并返回 true */
function runHotkey(e, v) {
  if (hotkeyInField(e, v)) return false;
  const k = hotkeyOf(e);
  const a = k && hotkeys().find(a => a.key === k);
  if (!a) return false;
  e.preventDefault();
  a.run(v);
  return true;
}

/** 组合键的显示文字：Ctrl+Shift+S、F9、ArrowUp */
function hotkeyLabel(key) {
  const parts = key.split('+'), k = parts.pop();
  return [...parts.map(m => (HOTKEY_MODS.find(([id]) => id === m) || [m, m])[1]), k.length === 1 ? k.toUpperCase() : k[0].toUpperCase() + k.slice(1)].join('+');
}

/** 设置 → 快捷键：每行一个操作，点右侧的按键后按新的组合键；退格清除 */
function hotkeySettingsPane() {
  let rec = null, escAt = 0;   // 正在记录的按钮；刚用 Esc 取消记录的时刻
  const set = () => { try { return JSON.parse(pref.get('hotkeys', '{}')) || {}; } catch { return {}; } };
  const save = (id, key) => { const s = set(); s[id] = key; pref.set('hotkeys', JSON.stringify(s)); };
  const rows = () => hotkeys().map(a => h('div', { class: 'set-r' }, h('span', { class: 'k' }, t(a.label)),
    h('button', { class: 'keys' + (a.key ? '' : ' none'), type: 'button', 'data-id': a.id, onclick: e => { if (rec === e.currentTarget) stop(); else { if (rec) stop(false); start(e.currentTarget); } } },
      a.key ? hotkeyLabel(a.key).split('+').map(k => h('kbd', {}, k)) : t('未设置'))));
  const render = () => list.replaceChildren(...rows());
  const stop = (redraw = true) => { rec = null; document.removeEventListener('keydown', capture, true); if (redraw) render(); };
  const start = (btn) => { rec = btn; btn.classList.add('rec'); btn.replaceChildren(t('按下组合键…')); document.addEventListener('keydown', capture, true); };
  const capture = (e) => {
    e.preventDefault(); e.stopPropagation();
    if (e.key === 'Escape') { escAt = Date.now(); stop(); return; }
    if (!rec) return;
    const k = hotkeyOf(e);
    if (!k) { if (e.key === 'Backspace' || e.key === 'Delete') { save(rec.dataset.id, ''); stop(); } return; }
    // 同一组合键只能给一个操作：从别的操作上撤下来
    for (const a of hotkeys()) if (a.key === k && a.id !== rec.dataset.id) save(a.id, '');
    save(rec.dataset.id, k);
    stop();
  };
  const list = h('div', { class: 'set-c' }, rows());
  const pane = h('div', { class: 'set-g' },
    h('div', { class: 'set-t hk-t', title: t('需要 Ctrl、Alt 或 ⌘ 加其他键；投屏画面有焦点时生效，按下后这组按键不再发给手机') }, t('投屏里的操作'),
      h('button', { class: 'linkbtn', type: 'button', onclick: () => { pref.set('hotkeys', '{}'); if (rec) stop(); else render(); } }, t('恢复默认'))),
    list);
  // 记录时按 Esc 只取消记录，不关掉设置窗口
  queueMicrotask(() => pane.closest('dialog')?.addEventListener('cancel', ev => { if (rec || Date.now() - escAt < 500) ev.preventDefault(); }));
  return pane;
}
