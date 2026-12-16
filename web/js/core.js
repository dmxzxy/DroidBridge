// 基础工具、图标、偏好设置与提示
// 由 web/index.html 拆分而来；经典脚本，按 index.html 中的顺序加载，共享全局作用域。
'use strict';

// ---------------- 基础工具 ----------------
const $ = (s, r = document) => r.querySelector(s);
function h(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k === 'class') e.className = v;
    else if (k === 'html') e.innerHTML = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'value') e.value = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids.flat()) if (c !== null && c !== undefined && c !== false) e.append(c.nodeType ? c : document.createTextNode(c));
  return e;
}
const P = {
  phone: '<rect x="6" y="2" width="12" height="20" rx="2.5"/><path d="M11 18h2"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  more: '<circle cx="5" cy="12" r="1"/><circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/>',
  gear: '<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>',
  x: '<path d="M18 6 6 18M6 6l12 12"/>',
  wmin: '<path d="M6 12h12"/>',
  wmax: '<rect x="6" y="6" width="12" height="12" rx="1"/>',
  wrestore: '<rect x="6" y="9" width="9" height="9" rx="1"/><path d="M9 9V7a1 1 0 0 1 1-1h7a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1h-2"/>',
  wclose: '<path d="m7 7 10 10M17 7 7 17"/>',
  monitor: '<rect x="2" y="4" width="20" height="13" rx="2"/><path d="M8 21h8M12 17v4"/>',
  chevDown: '<path d="m6 9 6 6 6-6"/>',
  chevRight: '<path d="m9 6 6 6-6 6"/>',
  max: '<path d="M8 3H5a2 2 0 0 0-2 2v3M21 8V5a2 2 0 0 0-2-2h-3M3 16v3a2 2 0 0 0 2 2h3M16 21h3a2 2 0 0 0 2-2v-3"/>',
  power: '<path d="M12 2v10"/><path d="M18.4 6.6a9 9 0 1 1-12.77.04"/>',
  volUp: '<path d="M11 5 6 9H2v6h4l5 4z"/><path d="M15.5 8.5a5 5 0 0 1 0 7M19 5a10 10 0 0 1 0 14"/>',
  volDown: '<path d="M11 5 6 9H2v6h4l5 4z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/>',
  rotate: '<path d="M21 12a9 9 0 1 1-3-6.7L21 8"/><path d="M21 3v5h-5"/>',
  camera: '<path d="M14.5 4h-5L7 7H4a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-3z"/><circle cx="12" cy="13" r="3"/>',
  record: '<circle cx="12" cy="12" r="6" fill="currentColor" stroke="none"/>',
  stop: '<rect x="7" y="7" width="10" height="10" rx="1.5"/>',
  images: '<rect x="3" y="3" width="18" height="18" rx="2"/><circle cx="8.5" cy="8.5" r="1.5"/><path d="m21 15.5-4.5-4.5L5 21"/>',
  keyboard: '<rect x="2" y="6" width="20" height="12" rx="2"/><path d="M6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10"/>',
  paste: '<rect x="8" y="2" width="8" height="4" rx="1"/><path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"/>',
  bell: '<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>',
  sliders: '<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>',
  // 控制中心：一块面板里的大小控件（和“画面设置”的三根滑杆区分开）
  cc: '<rect x="3" y="3" width="18" height="18" rx="4.5"/><rect x="6.75" y="6.75" width="4.5" height="4.5" rx="1.2" fill="currentColor" stroke="none"/><path d="M14.25 8h3M14.25 10.75h3M6.75 16.25h10.5"/>',
  moon: '<path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9z"/>',
  sun: '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/>',
  refresh: '<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/>',
  upload: '<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="m17 8-5-5-5 5M12 3v12"/>',
  back: '<path d="M16 5 8 12l8 7z"/>',
  home: '<circle cx="12" cy="12" r="6.5"/>',
  recent: '<rect x="6" y="6" width="12" height="12" rx="1.5"/>',
  chevLeft: '<path d="m15 18-6-6 6-6"/>',
  file: '<path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5z"/><path d="M14 2v6h6"/>',
  folder: '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>',
  activity: '<path d="M22 12h-4l-3 9L9 3l-3 9H2"/>',
  grid: '<rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/>',
  link: '<path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"/><path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"/>',
  package: '<path d="m7.5 4.27 9 5.15"/><path d="M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16Z"/><path d="m3.3 7 8.7 5 8.7-5"/><path d="M12 22V12"/>',
  eraser: '<path d="m7 21-4.3-4.3c-1-1-1-2.5 0-3.4l9.6-9.6c1-1 2.5-1 3.4 0l5.6 5.6c1 1 1 2.5 0 3.4L13 21"/><path d="M22 21H7"/><path d="m5 11 9 9"/>',
  scissors: '<circle cx="6" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><path d="M20 4 8.12 15.88M14.47 14.48 20 20M8.12 8.12 12 12"/>',
  arrowLeft: '<path d="M19 12H5M12 19l-7-7 7-7"/>',
  arrowRight: '<path d="M5 12h14M12 5l7 7-7 7"/>',
  arrowUp: '<path d="M12 19V5M5 12l7-7 7 7"/>',
  bookmark: '<path d="m19 21-7-4-7 4V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2z"/>',
  folderPlus: '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 10v6M9 13h6"/>',
  sort: '<path d="M3 6h13M3 12h9M3 18h5"/><path d="m17 15 3 3 3-3M20 9v9"/>',
  blank: '',
  copy: '<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>',
  edit: '<path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4z"/>',
  trash: '<path d="M3 6h18M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6M10 11v6M14 11v6M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2"/>',
  check: '<path d="M20 6 9 17l-5-5"/>',
  lock: '<rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>',
  wifi: '<path d="M5 12.55a11 11 0 0 1 14.08 0M1.42 9a16 16 0 0 1 21.16 0M8.53 16.11a6 6 0 0 1 6.95 0"/><circle cx="12" cy="20" r="1"/>',
  wifiOff: '<path d="M2 2l20 20M8.5 16.4a6 6 0 0 1 7 0M5 12.6a11 11 0 0 1 5.2-2.5M14 9.3a11 11 0 0 1 5 3.3M1.4 9a16 16 0 0 1 4.7-2.9M10.7 5.1A16 16 0 0 1 22.6 9"/><circle cx="12" cy="20" r="1"/>',
  headphones: '<path d="M3 18v-6a9 9 0 0 1 18 0v6"/><path d="M21 19a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3zM3 19a2 2 0 0 0 2 2h1a2 2 0 0 0 2-2v-3a2 2 0 0 0-2-2H3z"/>',
  download: '<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="m7 10 5 5 5-5M12 15V3"/>',
  logs: '<path d="M4 5h16M4 10h16M4 15h10M4 20h6"/>',
  pause: '<rect x="6" y="5" width="4" height="14" rx="1"/><rect x="14" y="5" width="4" height="14" rx="1"/>',
  play: '<path d="m7 4 13 8-13 8z"/>',
  target: '<circle cx="12" cy="12" r="7"/><circle cx="12" cy="12" r="2.5"/><path d="M12 2v3M12 19v3M2 12h3M19 12h3"/>',
  puzzle: '<path d="M19.44 7.85c-.05.32.06.65.29.88l1.57 1.57a2.4 2.4 0 0 1 0 3.4l-1.61 1.62a.98.98 0 0 1-.84.27c-.47-.07-.8-.48-.97-.92a2.5 2.5 0 1 0-3.21 3.21c.45.17.86.5.93.97a.98.98 0 0 1-.28.84l-1.61 1.61a2.4 2.4 0 0 1-3.41 0l-1.57-1.57a1.03 1.03 0 0 0-.88-.29c-.49.07-.84.5-1.02.97a2.5 2.5 0 1 1-3.24-3.24c.47-.18.9-.53.97-1.02a1.03 1.03 0 0 0-.29-.88L2.7 13.7a2.4 2.4 0 0 1 0-3.4L4.23 8.77c.24-.24.58-.35.92-.3.51.08.88.53 1.07 1.01a2.5 2.5 0 1 0 3.26-3.26c-.48-.2-.93-.56-1.01-1.07-.05-.34.06-.68.3-.92L10.3 2.7a2.4 2.4 0 0 1 3.4 0l1.57 1.57c.23.23.56.34.88.29.49-.07.84-.5 1.02-.97a2.5 2.5 0 1 1 3.24 3.24c-.47.18-.9.53-.97 1.02z"/>',
  terminal: '<path d="m4 17 6-6-6-6M12 19h8"/>',
  shield: '<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/>',
  globe: '<circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20M2 12h20"/>',
  bot: '<path d="M12 8V4H8"/><rect x="4" y="8" width="16" height="12" rx="2"/><path d="M2 14h2M20 14h2M15 13v2M9 13v2"/>',
  swap: '<path d="m16 3 4 4-4 4M20 7H4M8 21l-4-4 4-4M4 17h16"/>',
  drive: '<path d="M22 12H2M5.45 5.11 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/><path d="M6 16h.01M10 16h.01"/>',
  cable: '<path d="M17 21v-2a1 1 0 0 1-1-1v-1a2 2 0 0 1 2-2h2a2 2 0 0 1 2 2v1a1 1 0 0 1-1 1M19 15V6.5a1 1 0 0 0-7 0v11a1 1 0 0 1-7 0V9M21 21v-2h-4M3 5h4V3M7 5a1 1 0 0 1 1 1v1a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a1 1 0 0 1 1-1V3"/>',
  alert: '<path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h16.9a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z"/><path d="M12 9v4M12 17h.01"/>',
  users: '<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M22 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75"/>',
  eye: '<path d="M2 12s3.7-7 10-7 10 7 10 7-3.7 7-10 7-10-7-10-7z"/><circle cx="12" cy="12" r="3"/>',
  sidebar: '<rect x="3" y="3" width="18" height="18" rx="2"/><path d="M9 3v18"/>',
  search: '<circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/>',
  star: '<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>',
  columns: '<rect x="3" y="4" width="7" height="16" rx="1.5"/><rect x="14" y="4" width="7" height="16" rx="1.5"/>',
  lrows: '<rect x="3" y="3" width="4.5" height="7.5" rx="1"/><rect x="9.75" y="3" width="4.5" height="7.5" rx="1"/><rect x="16.5" y="3" width="4.5" height="7.5" rx="1"/><rect x="3" y="13.5" width="4.5" height="7.5" rx="1"/><rect x="9.75" y="13.5" width="4.5" height="7.5" rx="1"/><rect x="16.5" y="13.5" width="4.5" height="7.5" rx="1"/>',
  lwall: '<path d="M4 4h.01M9.33 4h.01M14.67 4h.01M20 4h.01M4 9.33h.01M9.33 9.33h.01M14.67 9.33h.01M20 9.33h.01M4 14.67h.01M9.33 14.67h.01M14.67 14.67h.01M20 14.67h.01M4 20h.01M9.33 20h.01M14.67 20h.01M20 20h.01" stroke-width="3.2"/>',
  frame: '<rect x="3" y="3" width="18" height="18" rx="2.5" stroke-dasharray="2.5 3"/><rect x="7.5" y="7.5" width="9" height="9" rx="1.5"/>',
  playAll: '<rect x="3" y="6" width="11" height="15" rx="2"/><path d="M7.5 3H18a2 2 0 0 1 2 2v12"/><path d="m7.5 11 3.5 2.5-3.5 2.5z"/>',
  closeAll: '<rect x="3" y="6" width="11" height="15" rx="2"/><path d="M7.5 3H18a2 2 0 0 1 2 2v12"/><path d="m6.5 11.5 4 4m0-4-4 4"/>',
};
/** 应用图标（与 src/icon.rs 绘制的字母 D 一致：竖笔画是手机，半圆是桥拱） */
const LOGO_SVG = '<svg viewBox="0 0 64 64"><rect x="2" y="2" width="60" height="60" rx="13.5" fill="currentColor" stroke="none"/><rect x="11.5" y="11" width="17" height="42" rx="4.5" fill="var(--logo-fg,#fff)" stroke="none"/><rect x="16" y="15.5" width="8" height="33" rx="2" fill="currentColor" stroke="none"/><path d="M33.5 11A21 21 0 0 1 33.5 53V45A13 13 0 0 0 33.5 19Z" fill="var(--logo-fg,#fff)" stroke="none"/></svg>';
const svg = (n) => `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">${P[n]}</svg>`;
const ib = (icon, title, onclick, cls) => h('button', { class: 'ib' + (cls ? ' ' + cls : ''), title, 'aria-label': title, type: 'button', onclick, html: svg(icon) });
const isMobile = () => matchMedia('(max-width:720px)').matches;
/** 导航键收成小胶囊：窄屏，或没有鼠标的设备（手机、平板） */
const navPill = () => isMobile() || matchMedia('(hover: none)').matches;

// ---------------- 偏好设置 ----------------
const pref = {
  get(k, d) { const v = localStorage.getItem('db_' + k); return v === null ? d : v; },
  set(k, v) { localStorage.setItem('db_' + k, v); },
};

// ---------------- 主题 ----------------
/** 实际使用的主题：设了 dark / light 就用它，否则跟随系统 */
const themeOf = (v) => v === 'dark' || v === 'light' ? v : (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark');
/** 设置外观：'auto' 跟随系统，'dark' / 'light' 固定；立即生效 */
function setTheme(v) {
  pref.set('theme', v);
  document.documentElement.dataset.theme = themeOf(v);
  if (typeof pluginTheme === 'function') pluginTheme();
}
// 系统的深浅色变了：跟随系统的界面立刻跟着换
matchMedia('(prefers-color-scheme: light)').addEventListener('change', () => setTheme(pref.get('theme', 'auto')));

const QUALITY = {
  size: { label: t('分辨率'), def: '1280', opts: [['720', '720p'], ['1280', '1280p'], ['1920', '1920p'], ['0', t('原始')]] },
  rate: { label: t('码率'), def: '8000000', opts: [['2000000', '2 Mbps'], ['4000000', '4 Mbps'], ['8000000', '8 Mbps'], ['16000000', '16 Mbps'], ['32000000', '32 Mbps']] },
  fps: { label: t('帧率'), def: '60', opts: [['30', '30 fps'], ['60', '60 fps'], ['90', '90 fps']] },
};
const q = (k) => pref.get(k, QUALITY[k] ? QUALITY[k].def : '');

// ---------------- 每台设备的投屏参数 ----------------
/** 设备的稳定标识：uid（USB 与无线连接相同），没有时用 serial */
const devQId = (dev) => String(dev.uid || dev.serial);
/** 存放处：设备所在电脑的 DroidBridge（服务端，换浏览器、换电脑都一致）；旧版本或没有权限时只在当前浏览器里 */
const qualityStore = (host) => (host && host.devq && typeof host.devq === 'object' ? 'server' : 'local');
const devQLocalKey = (dev) => 'db_devq_' + devQId(dev);
/** 设备单独的投屏参数（没有时为 null）：{ size, rate, fps }，缺少的项用全局默认 */
function devQuality(dev, host) {
  // 没有权限或对方版本较旧时保存在浏览器里的设置优先（它比服务端的新）
  const local = devQualityLocal(dev);
  if (local) return local;
  if (qualityStore(host) === 'server') { const v = host.devq[devQId(dev)]; return v && typeof v === 'object' ? v : null; }
  return null;
}
function devQualityLocal(dev) { try { const v = JSON.parse(localStorage.getItem(devQLocalKey(dev)) || 'null'); return v && typeof v === 'object' ? v : null; } catch { return null; } }
/** 保存（v 为 null 表示清除）。服务端可用时写到服务端；失败时退回为只存在当前浏览器，返回 { store, error } */
async function setDevQuality(dev, host, v) {
  if (qualityStore(host) === 'server') {
    try {
      const body = v ? Object.fromEntries(['size', 'rate', 'fps'].filter(k => v[k] !== undefined).map(k => [k, String(v[k])])) : {};
      await api(`/api/device-settings/${encodeURIComponent(devQId(dev))}?peer=${encodeURIComponent(host.id)}`, { method: 'PUT', body: JSON.stringify(body) });
      host.devq = await api(`/api/device-settings?peer=${encodeURIComponent(host.id)}`).catch(() => host.devq);
      return { store: 'server' };
    } catch (e) {
      if (v) localStorage.setItem(devQLocalKey(dev), JSON.stringify(v)); else localStorage.removeItem(devQLocalKey(dev));
      return { store: 'local', error: e };
    }
  }
  if (v) localStorage.setItem(devQLocalKey(dev), JSON.stringify(v)); else localStorage.removeItem(devQLocalKey(dev));
  return { store: 'local' };
}
/** 原来只存在浏览器里的设置：能写到服务端就迁移过去，不能就继续在本地用 */
async function migrateLocalQuality(hst) {
  if (qualityStore(hst) !== 'server') return;
  for (const dev of hst.devices || []) {
    const k = devQLocalKey(dev), raw = localStorage.getItem(k);
    if (!raw) continue;
    try {
      const v = JSON.parse(raw);
      await api(`/api/device-settings/${encodeURIComponent(devQId(dev))}?peer=${encodeURIComponent(hst.id)}`, { method: 'PUT', body: JSON.stringify(Object.fromEntries(['size', 'rate', 'fps'].filter(c => v && v[c] !== undefined).map(c => [c, String(v[c])]))) });
      localStorage.removeItem(k);
      if (hst.devq) hst.devq[devQId(dev)] = v;
    } catch {}
  }
}
/** 当前生效的投屏参数：设备单独设置 > 全局默认；经中继连接的远程电脑受中继上限约束 */
function effectiveQuality(dev, host) {
  const d = devQuality(dev, host);
  const size = d && d.size !== undefined ? String(d.size) : q('size');
  const rate = d && d.rate !== undefined ? String(d.rate) : q('rate');
  const fps = d && d.fps !== undefined ? String(d.fps) : q('fps');
  const cap = host && host.link && host.link.path === 'relay' && Array.isArray(host.link.relay_limits) ? host.link.relay_limits : null;
  let limited = false, r = +rate, f = +fps;
  if (cap) {
    if (r > +cap[0]) { r = +cap[0]; limited = true; }
    if (f > +cap[1]) { f = +cap[1]; limited = true; }
  }
  return { size, rate: String(r), fps: String(f), source: d ? 'device' : 'global', limited, local: !!devQualityLocal(dev) };
}
/** 1920p · 8 Mbps · 60 fps */
function fmtQuality(e) {
  return `${e.size === '0' ? t('原始') : e.size + 'p'} · ${fmtRate(e.rate)} · ${e.fps} fps`;
}
const fmtRate = (v) => (+v >= 1000000 ? (+v / 1000000).toFixed(+v % 1000000 ? 1 : 0) + ' Mbps' : Math.round(+v / 1000) + ' Kbps');

// ---------------- 提示 ----------------
function toast(text, opt = {}) {
  const dot = h('span', { class: 'dot' + (opt.kind ? ' ' + opt.kind : '') });
  const label = h('span', {}, text);
  const el = h('div', { class: 'toast' }, opt.kind || opt.sticky ? dot : null, label);
  $('#toasts').append(el);
  let timer = null;
  const api = {
    set(msg, kind) { label.textContent = msg; dot.className = 'dot' + (kind ? ' ' + kind : ''); if (!dot.isConnected) el.prepend(dot); return api; },
    close(ms = 0) { clearTimeout(timer); timer = setTimeout(() => el.remove(), ms); },
  };
  if (!opt.sticky) api.close(opt.ms || 2600);
  if (opt.onclick) {
    el.classList.add('click');
    el.addEventListener('click', () => { api.close(); opt.onclick(); });
  }
  return api;
}

// ---------------- 安装失败的原因 ----------------
/** 把安装失败的原始输出换成一句话；认不出的错误去掉 adb 前缀后原样返回 */
function installError(msg) {
  const raw = String(msg || '').trim();
  const code = /INSTALL_[A-Z_]+/.exec(raw);
  const older = /version code (\d+) is older than current (\d+)/.exec(raw);
  const reason = code && {
    INSTALL_FAILED_VERSION_DOWNGRADE: older ? t('设备上已装更高版本（{1}），这个安装包是 {0}', older[1], older[2]) : t('设备上已装更高版本'),
    INSTALL_FAILED_UPDATE_INCOMPATIBLE: t('设备上的同名应用签名不同，需先卸载'),
    INSTALL_FAILED_SHARED_USER_INCOMPATIBLE: t('设备上的同名应用签名不同，需先卸载'),
    INSTALL_FAILED_INSUFFICIENT_STORAGE: t('设备存储空间不足'),
    INSTALL_FAILED_NO_MATCHING_ABIS: t('安装包不支持这台设备的 CPU 架构'),
    INSTALL_FAILED_OLDER_SDK: t('这台设备的系统版本太低'),
    INSTALL_FAILED_USER_RESTRICTED: t('设备拒绝了安装：请在设备上确认，或在开发者选项中允许 USB 安装'),
    INSTALL_FAILED_ABORTED: t('安装被取消'),
    INSTALL_FAILED_INVALID_APK: t('安装包已损坏或不完整'),
  }[code[0]];
  if (reason) return reason;
  if (code && code[0].startsWith('INSTALL_PARSE_FAILED_')) return t('安装包已损坏或不完整');
  return raw.replace(/^Performing (?:Streamed )?Install\s*/i, '')
    .replace(/adb(?: -s \S+)?: failed to install \S+: /, '')
    .replace(/^adb .*? (?:失败|failed)[:：]\s*/, '')
    .replace(/^安装失败[:：]\s*/, '')
    .replace(/^Failure \[([^\]]*)\]$/, '$1')
    .replace(/\s+/g, ' ').slice(0, 200) || t('安装失败');
}

// ---------------- 鸿蒙设备安装 APK 的进度 ----------------
/** 鸿蒙设备安装 APK 要在手机上操作几步。先向后台登记这次安装，之后后台会报告进行到哪一步，每一步都调用 `set` 显示。
 *  返回 { job, stop }：job 交给安装接口，安装结束后调用 stop。
 *  这台电脑（或者设备所在的远程电脑）版本太旧、登记不了时返回 null：照常安装，只是不显示进行到哪一步 */
async function installStage(peer, serial, name, set) {
  let job = null;
  try { job = (await api(`/api/harmony/install?peer=${encodeURIComponent(peer || '')}`, { method: 'POST', body: JSON.stringify({ serial }) })).job || null; } catch {}
  if (!job) return null;
  const words = { queued: t('排队中 ') + name + '…', pushing: t('正在传输 ') + name + '…', opening: t('正在打开 ') + name + '…', installing: t('正在安装 ') + name + '…' };
  let stopped = false;
  (async () => {
    while (!stopped) {
      await new Promise(r => setTimeout(r, 700));
      if (stopped) return;
      try {
        const r = await fetch(withToken(`/api/harmony/install/${job}?peer=${encodeURIComponent(peer || '')}`), { headers: tokenHeader() });
        const state = r.ok ? (await r.json()).state : null;
        if (!stopped && words[state]) set(words[state]);
      } catch {}
    }
  })();
  return { job, stop: () => { stopped = true; } };
}
