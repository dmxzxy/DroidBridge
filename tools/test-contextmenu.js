#!/usr/bin/env node
// 右键菜单回归测试：空白处、设备画面（= 返回键）、输入框（剪切/复制/粘贴/全部选择）、选中的文字、对话框内。
// 末尾还有访问控制界面：访问模式、权限、没有管理权限时隐藏入口、Esc 不重复弹连接请求、邀请二维码。
// 用法：node tools/test-contextmenu.js（需要 Chrome / Edge / Chromium；BROWSER 环境变量可指定路径）
const fs = require('fs');
const path = require('path');
const os = require('os');
process.chdir(path.resolve(__dirname, '..'));
const { spawn } = require('child_process');
const sleep = ms => new Promise(r => setTimeout(r, ms));
let html = fs.readFileSync('web/index.html', 'utf8');
html = html.replace('<meta charset="utf-8">', () => `<meta charset="utf-8">\n<script>\n${fs.readFileSync('tools/demo/mock.js', 'utf8')}\n</script>`);
html = html.replace('<link rel="stylesheet" href="app.css">', () => `<style>\n${fs.readFileSync('web/app.css', 'utf8')}\n</style>`);
html = html.replace(/<script src="js\/([A-Za-z0-9_-]+)\.js"><\/script>/g, (m, n) => `<script>\n${fs.readFileSync('web/js/' + n + '.js', 'utf8')}\n</script>`);
// 临时页面和浏览器配置目录由 ui-test-tmp 管理：退出时（包括失败、被中断）一定删除，启动时清掉上次遗留的
const tmp = require('./ui-test-tmp');
const srv = require('http').createServer((q, r) => { r.setHeader('content-type', 'text/html; charset=utf-8'); r.end(fs.readFileSync(page)); }).listen(8892);
const profile = path.join(tmp.dir('db-ctx'), 'profile');
const page = tmp.file('db-ctx.html', html);
const browser = process.env.BROWSER || [
  '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
].find(f => fs.existsSync(f));
if (!browser) { console.error('未找到 Chrome / Edge / Chromium，可用 BROWSER 环境变量指定'); process.exit(2); }
const p = spawn(browser, ['--headless=new', '--no-sandbox', '--disable-gpu', '--remote-debugging-port=9342', '--user-data-dir=' + profile, '--window-size=1440,900', 'about:blank'], { windowsHide: true });
let fails = 0;
const check = (l, ok, d) => { console.log((ok ? '✓ ' : '✗ ') + l + (d ? '  ' + d : '')); if (!ok) fails++; };
(async () => {
  let tabs;
  // 浏览器冷启动可能较慢（CI 上可能超过 10 秒），最多等 60 秒
  for (let i = 0; i < 240; i++) { try { tabs = await (await fetch('http://127.0.0.1:9342/json')).json(); if (tabs && tabs.some(t => t.type === 'page')) break; } catch {} await sleep(250); }
  if (!tabs || !tabs.some(t => t.type === 'page')) { console.error('浏览器没有启动（60 秒内未打开调试端口）'); await tmp.finish(3, () => srv.close()); }
  const ws = new WebSocket(tabs.find(t => t.type === 'page').webSocketDebuggerUrl);
  await new Promise(r => ws.onopen = r);
  let id = 0; const pend = new Map(); const errs = [];
  ws.onmessage = e => { const m = JSON.parse(e.data); if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); } if (m.method === 'Runtime.exceptionThrown') errs.push((m.params.exceptionDetails.exception?.description || m.params.exceptionDetails.text).slice(0, 200)); };
  const send = (method, params = {}) => new Promise(r => { const i = ++id; pend.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const ev = async (x) => { const r = await send('Runtime.evaluate', { expression: x, awaitPromise: true, returnByValue: true }); return r.result.exceptionDetails ? 'EXC ' + (r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text) : r.result.result?.value; };
  const rclick = async (x, y, menu = true) => {
    // 上一次的菜单还在时右键只会把它关掉：先等它关掉再右键
    if (menu) for (let i = 0; i < 20 && (await ev(`!!document.querySelector('.menu')`)); i++) await sleep(100);
    await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'right', clickCount: 1 });
    await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'right', clickCount: 1 });
    await sleep(250);
    // 机器忙时菜单还没渲染出来：等到它出现为止（不弹菜单的地方传 false）
    if (menu) for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('.menu')`)); i++) await sleep(100);
  };
  const lclick = async (x, y) => {
    await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1 });
    await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 });
    await sleep(250);
  };
  const menuItems = () => ev(`(() => { const m = document.querySelector('.menu'); return m ? [...m.querySelectorAll('button')].map(b => b.textContent + (b.disabled ? '(禁用)' : '')).join('/') : ''; })()`);
  // 等页面脚本加载完、设备列表渲染出来
  const waitReady = async () => { await sleep(500); for (let i = 0; i < 40; i++) { if ((await ev(`typeof viewers === 'object' && document.querySelectorAll('.dev').length > 0 && typeof ctxMenu === 'function'`)) === true) break; await sleep(250); } await sleep(1200); };
  const center = async (sel) => JSON.parse(await ev(`JSON.stringify((() => { const r = document.querySelector(${JSON.stringify(sel)}).getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })())`));
  await send('Runtime.enable');
  await send('Browser.grantPermissions', { permissions: ['clipboardReadWrite', 'clipboardSanitizedWrite'], origin: 'http://127.0.0.1:8892' }).catch(() => {});

  await send('Page.navigate', { url: 'http://127.0.0.1:8892/?s=mview&lang=zh' });
  await waitReady();
  // 1. 空白处：不出浏览器菜单，也不出我们的菜单
  const prevented = await ev(`(() => { let p = null; const h = e => { p = e.defaultPrevented; }; addEventListener('contextmenu', h); const ev = new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 700, clientY: 850 }); document.querySelector('main').dispatchEvent(ev); removeEventListener('contextmenu', h); return ev.defaultPrevented; })()`);
  check('空白处右键：屏蔽浏览器菜单', prevented === true);
  await rclick(1300, 850, false);
  check('空白处右键：不弹菜单', (await menuItems()) === '', await menuItems());

  // 2. 设备画面：右键仍然是“返回”
  await ev(`[...viewers.values()][0].ws.sent = []; 1`);
  const c = await center('.screen canvas');
  await rclick(c.x, c.y);
  const sent = await ev(`JSON.stringify(([...viewers.values()][0].ws.sent || []).map(s => JSON.parse(s)).filter(m => m.t === 'back'))`);
  check('设备画面右键 = 返回键', JSON.parse(sent).length === 2, sent);
  check('设备画面右键不弹菜单', (await menuItems()) === '');

  // 3. 输入框：在设置窗口的“截图保存位置”之外找一个文本框——用“输入文字”框
  await ev(`[...viewers.values()][0].kbBtn.click(); 1`);
  await sleep(200);
  await ev(`(() => { const i = [...viewers.values()][0].textInput; i.value = 'hello world'; i.focus(); i.setSelectionRange(0, 5); return 1; })()`);
  const ti = await center('.typing input');
  await rclick(ti.x, ti.y);
  let items = await menuItems();
  check('输入框右键：剪切/复制/粘贴/全部选择', items === '剪切/复制/粘贴/全部选择', items);
  // 复制
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent === '复制').click(); 1`);
  await sleep(200);
  const clip = await ev(`navigator.clipboard.readText().catch(e => 'ERR ' + e.message)`);
  check('复制选中文字', clip === 'hello', clip);
  // 剪切
  await ev(`(() => { const i = [...viewers.values()][0].textInput; i.focus(); i.setSelectionRange(6, 11); return 1; })()`);
  await rclick(ti.x, ti.y);
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent === '剪切').click(); 1`);
  await sleep(300);
  check('剪切：文字被删掉', (await ev(`[...viewers.values()][0].textInput.value`)) === 'hello ', JSON.stringify(await ev(`[...viewers.values()][0].textInput.value`)));
  check('剪切：剪贴板里是被剪的文字', (await ev(`navigator.clipboard.readText().catch(e => 'ERR')`)) === 'world');
  // 粘贴（光标在末尾）
  await ev(`(() => { const i = [...viewers.values()][0].textInput; i.focus(); i.setSelectionRange(6, 6); return 1; })()`);
  await rclick(ti.x, ti.y);
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent === '粘贴').click(); 1`);
  await sleep(300);
  check('粘贴到光标处', (await ev(`[...viewers.values()][0].textInput.value`)) === 'hello world', JSON.stringify(await ev(`[...viewers.values()][0].textInput.value`)));
  // 没选中时剪切/复制禁用
  await ev(`(() => { const i = [...viewers.values()][0].textInput; i.focus(); i.setSelectionRange(3, 3); return 1; })()`);
  await rclick(ti.x, ti.y);
  items = await menuItems();
  check('未选中时剪切/复制是禁用的', items === '剪切(禁用)/复制(禁用)/粘贴/全部选择', items);
  // 全部选择
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent === '全部选择').click(); 1`);
  await sleep(200);
  check('全部选择', (await ev(`(() => { const i = [...viewers.values()][0].textInput; return i.selectionStart + '-' + i.selectionEnd; })()`)) === '0-11');
  // 菜单在鼠标位置
  await rclick(ti.x, ti.y);
  const pos = await ev(`(() => { const r = document.querySelector('.menu').getBoundingClientRect(); return Math.round(r.left) + ',' + Math.round(r.top); })()`);
  check('菜单出现在鼠标位置', Math.abs(+pos.split(',')[0] - Math.round(ti.x)) <= 2 || +pos.split(',')[0] < ti.x, `鼠标 ${Math.round(ti.x)},${Math.round(ti.y)} 菜单 ${pos}`);
  await send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
  await send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
  await sleep(200);
  check('Esc 关闭菜单', (await menuItems()) === '');

  // 4. 页面上选中的文字（侧栏设备名）：只有“复制”
  await ev(`(() => { const b = document.querySelector('.vhead .name'); b.style.userSelect = 'text'; const r = document.createRange(); r.selectNodeContents(b); const s = getSelection(); s.removeAllRanges(); s.addRange(r); window.__selTarget = b; return b.textContent; })()`);
  const dv = JSON.parse(await ev(`JSON.stringify((() => { const r = window.__selTarget.getBoundingClientRect(); return { x: r.left + Math.min(20, r.width / 2), y: r.top + r.height / 2 }; })())`));
  await rclick(dv.x, dv.y);
  items = await menuItems();
  check('选中页面文字后右键：只有复制', items === '复制', items);
  await lclick(1300, 850);

  // 5. 对话框里的输入框（设置 → 修改保存位置 弹窗里的输入框）
  await ev(`promptDialog('测试', null, { value: 'abc' }); 1`);
  await sleep(300);
  const di = await center('dialog[open] input');
  await rclick(di.x, di.y);
  items = await menuItems();
  check('对话框里的输入框也有菜单', items.startsWith('剪切'), items);
  check('菜单显示在对话框上层', (await ev(`(() => { const m = document.querySelector('.menu'); const r = m.getBoundingClientRect(); return m.contains(document.elementFromPoint(r.left + 10, r.top + 10)); })()`)) === true);

  // 6. 列表项的右键菜单：设备、远程电脑、发现的电脑、投屏标题栏、应用、文件、相册
  const rmenu = async (sel, x = 0.3, keepDialogs = false) => {
    await ev(keepDialogs ? `closeMenu(); 1` : `document.querySelectorAll('dialog[open]').forEach(d => d.close()); closeMenu(); 1`);
    const pt = await ev(`(() => { const el = document.querySelector(${JSON.stringify(sel)}); if (!el) return null; const r = el.getBoundingClientRect(); return JSON.stringify({ x: r.left + r.width * ${x}, y: r.top + r.height / 2 }); })()`);
    if (!pt) return 'NOT FOUND';
    const c = JSON.parse(pt);
    // 侧栏会定时重绘、菜单也可能稍晚出现：等菜单出现，没出现就重新定位再右键一次
    for (let attempt = 0; attempt < 2; attempt++) {
      const p = attempt ? JSON.parse((await ev(`(() => { const el = document.querySelector(${JSON.stringify(sel)}); if (!el) return null; const r = el.getBoundingClientRect(); return JSON.stringify({ x: r.left + r.width * ${x}, y: r.top + r.height / 2 }); })()`)) || 'null') : c;
      if (!p) return 'NOT FOUND';
      await rclick(p.x, p.y);
      for (let i = 0; i < 12; i++) {
        const items = await menuItems();
        if (items) return items;
        await sleep(100);
      }
    }
    return '';
  };
  await send('Page.navigate', { url: 'http://127.0.0.1:8892/?s=desk&lang=zh' });
  await waitReady();
  items = await rmenu('.dev.open');
  check('已投屏的设备：关闭投屏/应用/文件/备注名/复制序列号', items === '关闭投屏/应用管理…/文件管理…/设置备注名…/复制序列号', items);
  check('右键时高亮该行', (await ev(`!!document.querySelector('.dev.ctx-on')`)) === true);
  // 关掉一个投屏，再右键它
  await ev(`closeMenu(); [...viewers.values()][0].close(); 1`);
  await sleep(300);
  items = await rmenu('.dev:not(.open):not(.na)');
  check('未投屏的设备：开始投屏', items.startsWith('开始投屏/'), items);
  items = await rmenu('.dev.na');
  check('离线 / 未授权设备：只有备注名和复制序列号', items === '设置备注名…/复制序列号', items);
  await ev(`closeMenu(); setSideView('hosts'); 1`);
  items = await rmenu('.host:not(.local)');
  check('远程电脑：与⋯菜单相同并可复制地址', items.includes('编辑') && items.includes('复制地址') && items.includes('移除'), items);
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); closeMenu(); peerDialog(); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('dialog .found')`)); i++) await sleep(150);
  check('侧栏不再平铺局域网发现的电脑', (await ev(`!document.querySelector('#lists .found')`)) === true);
  items = await rmenu('dialog .found', 0.3, true);
  check('添加窗口里局域网发现的电脑：添加/复制地址', items === '添加/复制地址', items);
  items = await rmenu('.host.local');
  check('“本机”标题：无线连接/刷新', items === '无线连接设备…/刷新', items);
  await ev(`closeMenu(); setSideView('devices'); 1`);
  items = await rmenu('.vhead', 0.15);
  // 标题栏右键菜单和控制中心共用同一批低频操作：手机屏幕 → 更多操作 → 投屏连接（“画面”组只在控制中心里）
  check('投屏标题栏：更多菜单', items.startsWith('关闭手机屏幕（投屏继续）/打开手机屏幕/应用管理…/文件管理…') && items.endsWith('关闭投屏'), items);
  await ev(`closeMenu(); appsDialog(hosts.get('local'), __DEV.local[0]); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('dialog.apps .app')`)); i++) await sleep(250);
  await rclick(...Object.values(JSON.parse(await ev(`JSON.stringify((() => { const r = document.querySelector('dialog.apps .app').getBoundingClientRect(); return { x: r.left + 60, y: r.top + r.height / 2 }; })())`))));
  items = await menuItems();
  check('应用列表：启动/置顶/强制停止/…/打开数据目录/复制包名', items.startsWith('启动/置顶/强制停止') && items.endsWith('打开数据目录/复制包名'), items);
  check('应用列表显示版本号', (await ev(`[...document.querySelectorAll('dialog.apps .app')].map(a => a.innerText.replace(/\\s+/g, ' ')).find(x => x.includes('Example Game'))`)).includes('2.4.1'));
  // 只显示运行中的应用（不分用户 / 系统应用）：按 class / title 定位，文案中英文都认
  const runningBtn = () => `[...document.querySelectorAll('dialog.apps .apps-bar .ib')].find(b => ['只显示运行中', 'Running only'].includes(b.title))`;
  await ev(`(${runningBtn()}).click(); 1`);
  await sleep(200);
  check('只显示运行中', (await ev(`(() => { const rows = [...document.querySelectorAll('dialog.apps .app')]; return rows.length + '/' + rows.every(r => r.querySelector('.run')) + '/' + rows.map(r => r.querySelector('b span').textContent).includes('设置'); })()`)) === '4/true/true');
  await ev(`(${runningBtn()}).click(); 1`);
  await sleep(200);
  check('再点一次回到当前类别的应用', (await ev(`document.querySelectorAll('dialog.apps .app').length`)) === 10);
  // 打开数据目录：这台设备有投屏时切到它的文件面板并定位；有多个目录时先列出来
  await ev(`closeMenu(); openViewer(hosts.get('local'), __DEV.local[0]); 1`);
  await sleep(300);
  await rclick(...Object.values(JSON.parse(await ev(`JSON.stringify((() => { const r = [...document.querySelectorAll('dialog.apps .app')].find(a => a.innerText.includes('Example Game')).getBoundingClientRect(); return { x: r.left + 60, y: r.top + r.height / 2 }; })())`))));
  await ev(`[...document.querySelectorAll('.menu button')].find(b => ['打开数据目录', 'Open app folder'].includes(b.textContent)).click(); 1`);
  for (let i = 0; i < 20 && !(await ev('window.__appdirs && window.__appdirs.length')); i++) await sleep(150);
  check('打开数据目录：多个目录时列出来', (await menuItems()) === '/sdcard/Android/data/com.example.game//sdcard/Android/obb/com.example.game', await menuItems());
  await ev(`[...document.querySelectorAll('.menu button')][0].click(); 1`);
  for (let i = 0; i < 20 && (await ev(`viewers.get('local|R5CT20ABCDE').files.crumbs.innerText.replace(/\\s+/g, '')`)) !== '存储›Android›data›com.example.game'; i++) await sleep(200);
  check('打开数据目录：切到投屏的文件面板并定位', (await ev(`(() => { const v = viewers.get('local|R5CT20ABCDE'); return JSON.stringify([!!v, v && v.filesWrap.hidden, v && v.activeDock, v && v.files && v.files.path, v && v.files && v.files.el.querySelector('.fb-crumbs').innerText.replace(/\\s+/g, '')]); })()`)) === JSON.stringify([true, false, 'files', '/sdcard/Android/data/com.example.game', '存储›Android›data›com.example.game']), await ev(`(() => { const v = viewers.get('local|R5CT20ABCDE'); return JSON.stringify([!!v, v && v.filesWrap.hidden, v && v.activeDock, v && v.files && v.files.path]); })()`));
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); closeMenu(); viewers.get('local|R5CT20ABCDE').close(); localStorage.setItem('db_files_path_R5CT20ABCDE', '/sdcard'); 1`);
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); closeMenu(); filesDialog(hosts.get('local'), __DEV.local[0]); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('dialog.files .fb-row:not(.dir)')`)); i++) await sleep(200);
  await rclick(...Object.values(JSON.parse(await ev(`JSON.stringify((() => { const r = [...document.querySelectorAll('dialog.files .fb-row')].find(x => !x.classList.contains('dir')).getBoundingClientRect(); return { x: r.left + 80, y: r.top + r.height / 2 }; })())`))));
  items = await menuItems();
  check('文件：预览/下载/保存到电脑/重命名/复制路径/删除', items === '预览/下载到电脑/保存到电脑…/重命名…/复制路径/删除…', items);
  await ev(`closeMenu(); 1`);
  await rclick(...Object.values(JSON.parse(await ev(`JSON.stringify((() => { const r = document.querySelector('dialog.files .fb-row.dir').getBoundingClientRect(); return { x: r.left + 80, y: r.top + r.height / 2 }; })())`))));
  items = await menuItems();
  check('文件夹：打开', items.startsWith('打开/'), items);
  await ev(`closeMenu(); 1`);
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); openGallery(); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('.gal-card')`)); i++) await sleep(250);
  items = await rmenu('.gal-card', 0.5, true);
  // 本机打开时可以把文件复制到系统剪贴板（远程浏览器只在 HTTPS 下能复制截图）
  check('相册：查看/选择/复制/下载/…/删除', items.startsWith('查看/选择/复制/下载') && items.endsWith('删除…'), items);
  await ev(`closeMenu(); 1`);
  // 多选：Ctrl+点击、Shift 范围、勾选框；有选中项时单击是切换选择，Esc 取消选择
  const cards = () => ev(`[...document.querySelectorAll('.gal-card')].map(c => c.classList.contains('sel') ? 1 : 0).join('')`);
  const selBar = () => ev(`JSON.stringify([document.querySelector('dialog.gallery .gal-sel').hidden, document.querySelector('dialog.gallery .gal-sel').textContent, ...[...document.querySelectorAll('dialog.gallery .gal-bar .btn')].filter(b => ['复制', 'Copy', '下载', 'Download', '删除', 'Delete'].includes(b.textContent)).map(b => b.hidden)])`);
  await ev(`(() => { const c = document.querySelectorAll('.gal-card'); c[0].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); c[2].dispatchEvent(new MouseEvent('click', { bubbles: true, shiftKey: true })); return 1; })()`);
  check('Ctrl+点击、Shift 点击多选，工具条显示已选数量', (await cards()) === '1110' && (await selBar()) === '[false,"已选 3 项",false,false,false]', (await cards()) + ' ' + (await selBar()));
  await ev(`document.querySelectorAll('.gal-card')[3].click(); 1`);
  check('有选中项时单击切换选择', (await cards()) === '1111');
  items = await rmenu('.gal-card.sel', 0.5, true);
  check('右键选中的多项：批量复制 / 下载 / 删除', items === '复制所选（4 项）/下载所选（4 项）/删除所选（4 项）', items);
  await ev(`document.querySelector('dialog.gallery').dispatchEvent(new Event('cancel', { cancelable: true })); 1`);
  check('Esc 取消全部选择', (await cards()) === '0000' && (await ev(`document.querySelector('dialog.gallery .gal-sel').hidden`)) === true);
  await ev(`document.querySelectorAll('.gal-card .gal-check')[1].click(); 1`);
  check('卡片上的勾选框也能选', (await cards()) === '0100' && (await selBar()) === '[false,"已选 1 项",false,false,false]');
  await ev(`document.querySelectorAll('.gal-card')[1].click(); document.querySelectorAll('.gal-card')[1].click(); 1`);
  check('再点一次取消选择；没有选中项时单击是预览', (await cards()) === '0000' && (await ev(`!!document.querySelector('.gal-prev')`)) === true);
  // 预览里按 Delete：删除当前并跳到下一张，预览不关闭（确认框在无头浏览器里关不掉，用记录调用的假确认框）
  await ev(`window.__confirms = []; confirmDialog = (title) => { window.__confirms.push(title); return Promise.resolve(true); }; window.__mediaDeleted = []; 1`);
  const pvName = () => ev(`document.querySelector('.gal-prev .phead .pname').textContent`);
  const before = await pvName();
  await ev(`document.querySelector('dialog.gallery').dispatchEvent(new KeyboardEvent('keydown', { key: 'Delete', bubbles: true })); 1`);
  await sleep(400);
  check('预览里按 Delete：确认后删除当前并显示下一张', (await ev(`JSON.stringify([window.__mediaDeleted, window.__confirms])`)) === JSON.stringify([[before], ['删除']]) && (await pvName()) !== before && (await ev(`!!document.querySelector('.gal-prev')`)) === true && (await ev(`document.querySelectorAll('.gal-card').length`)) === 3, before + ' → ' + (await pvName()));
  await ev(`document.querySelector('dialog.gallery').dispatchEvent(new Event('cancel', { cancelable: true })); 1`);
  // 批量删除
  await ev(`(() => { const c = document.querySelectorAll('.gal-card'); c[0].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); c[1].click(); return 1; })()`);
  await rmenu('.gal-card.sel', 0.5, true);
  await ev(`window.__mediaDeleted = []; [...document.querySelectorAll('.menu button')].find(b => b.textContent === '删除所选（2 项）').click(); 1`);
  await sleep(600);
  check('批量删除所选', (await ev(`document.querySelectorAll('.gal-card').length`)) === 1, await ev(`document.querySelectorAll('.gal-card').length + '/' + document.querySelector('dialog.gallery .gal-sel').hidden`));
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); closeMenu(); confirmDialog = window.__origConfirm || confirmDialog; 1`);
  // 英文界面：同样的操作按英文文案也能找到
  await send('Page.navigate', { url: 'http://127.0.0.1:8892/?s=desk&lang=en' });
  await waitReady();
  await ev(`appsDialog(hosts.get('local'), __DEV.local[0]); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('dialog.apps .app')`)); i++) await sleep(250);
  await ev(`(${runningBtn()}).click(); 1`);
  await sleep(200);
  check('English: Running only filter', (await ev(`(() => { const rows = [...document.querySelectorAll('dialog.apps .app')]; return rows.length + '/' + rows.every(r => r.querySelector('.run')); })()`)) === '4/true');
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); openGallery(); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('.gal-card')`)); i++) await sleep(250);
  await ev(`document.querySelectorAll('.gal-card')[0].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); 1`);
  check('English: selection bar', (await selBar()) === '[false,"1 selected",false,false,false]', await selBar());
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); 1`);
  await send('Page.navigate', { url: 'http://127.0.0.1:8892/?s=desk&lang=zh' });
  await waitReady();
  // 点菜单项真的执行：设备行“复制序列号”
  await rmenu('.dev.na');
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent === '复制序列号').click(); 1`);
  await sleep(300);
  check('“复制序列号”可用', (await ev(`navigator.clipboard.readText().catch(e => '')`)) === '7HX5T19B28');

  // 7. 对话框不出现横向滚动：设置页里很长的路径 / 地址
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); 1`);
  await ev(`(() => { const f = window.fetch; window.fetch = async (u, o) => String(u).includes('/api/settings') ? new Response(JSON.stringify({ media_dir: 'C:\\Users\\someone-with-a-long-name\\AppData\\Local\\Programs\\DroidBridge\\data\\media\\screenshots' }), { headers: { 'content-type': 'application/json' } }) : f(u, o); return 1; })()`);
  await ev(`settingsDialog(); 1`);
  await sleep(600);
  const ov = await ev(`(() => { const b = document.querySelector('dialog.settings .dlg-b'); return b.clientWidth + '/' + b.scrollWidth; })()`);
  const [cw, sw] = ov.split('/').map(Number);
  check('设置页没有横向滚动（长路径）', sw <= cw + 1, ov);
  await ev(`document.querySelector('dialog.settings').close(); 1`);

  // 8. 访问控制界面
  const navTo = async (q) => { await send('Page.navigate', { url: 'http://127.0.0.1:8892/?' + q }); await waitReady(); };
  const modeSel = 'dialog.settings select[aria-label="谁可以连接"]';
  await navTo('s=desk&lang=zh');
  await ev(`settingsDialog('connect'); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('${modeSel}')`)); i++) await sleep(200);
  const modeOpts = await ev(`[...document.querySelectorAll('${modeSel} option')].map(o => o.textContent).join('/')`);
  check('访问模式：三个选项', modeOpts === '仅本机/需要我批准/局域网内任何人', modeOpts);
  await ev(`(() => { const s = document.querySelector('${modeSel}'); s.value = 'local'; s.dispatchEvent(new Event('change')); return 1; })()`);
  await sleep(400);
  check('访问模式：切到“仅本机”会保存', (await ev(`window.__access.mode`)) === 'local', await ev(`String(window.__access.mode)`));
  check('访问模式：切换后下拉保持新值', (await ev(`document.querySelector('${modeSel}').value`)) === 'local');
  await ev(`(() => { const s = document.querySelector('${modeSel}'); s.value = 'approve'; s.dispatchEvent(new Event('change')); return 1; })()`);
  await sleep(300);
  check('访问模式：切回“需要我批准”', (await ev(`window.__access.mode`)) === 'approve');
  await ev(`document.querySelector('dialog.settings').close(); 1`);

  // 权限下拉：PATCH 只改角色
  await ev(`clientsDialog(null); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('dialog.clients .cl select')`)); i++) await sleep(200);
  await ev(`(() => { const s = document.querySelector('dialog.clients .cl select'); s.value = 'manage'; s.dispatchEvent(new Event('change')); return 1; })()`);
  await sleep(400);
  const patch = JSON.parse((await ev(`JSON.stringify((window.__clientPatches || [])[0] || null)`)) || 'null');
  check('权限下拉：PATCH 角色', !!patch && patch.role === 'manage' && patch.id === 'a1', JSON.stringify(patch));
  check('本设备标记只给当前调用者', (await ev(`[...document.querySelectorAll('dialog.clients .cl')].filter(c => c.textContent.includes('本设备')).length`)) === 0);
  // 邀请设备：二维码、倒计时、关闭时撤销邀请码
  await ev(`[...document.querySelectorAll('dialog.clients .btn')].find(b => b.textContent.includes('邀请设备')).click(); 1`);
  for (let i = 0; i < 20 && !(await ev(`!!document.querySelector('dialog[open] .qrbox svg')`)); i++) await sleep(150);
  check('邀请设备：显示二维码', (await ev(`!!document.querySelector('dialog[open] .qrbox svg')`)) === true);
  check('邀请设备：显示剩余时间', /秒后失效/.test(String(await ev(`document.querySelector('dialog[open] .qrstate').textContent`))));
  await ev(`[...document.querySelectorAll('dialog[open]')].pop().close(); 1`);
  // close 事件是异步派发的，页面在后台（无头标签页的 document.hidden 会自己变）时会更慢：等到为止
  for (let i = 0; i < 40 && (await ev(`window.__inviteDeleted === true`)) !== true; i++) await sleep(150);
  check('邀请设备：关闭时撤销邀请码', (await ev(`window.__inviteDeleted === true`)) === true);
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); 1`);

  // 只有“使用”权限的调用者：看不到管理入口，也不轮询连接请求
  await navTo('s=desk&lang=zh&me=use');
  check('use 调用者：ME.manage = false', (await ev(`ME && ME.manage`)) === false);
  await ev(`settingsDialog('connect'); 1`);
  await sleep(500);
  check('use 调用者：设置里没有安全分组', (await ev(`[...document.querySelectorAll('dialog.settings .set-t')].some(x => x.textContent === '安全')`)) === false);
  await ev(`document.querySelector('dialog.settings').close(); 1`);
  await ev(`hostMenu(document.querySelectorAll('.host')[1], hosts.get('pB')); 1`);
  await sleep(300);
  check('use 调用者：远程电脑菜单没有访问设置', !(await menuItems()).includes('访问设置'), await menuItems());
  await ev(`closeMenu(); 1`);
  await sleep(800);
  check('use 调用者：不轮询连接请求', !(await ev(`!!window.__pairPolls`)) && (await ev(`pairQueue.length === 0`)) === true);

  // 连接请求：Esc 暂时忽略，4 秒后不重复弹；点设置按钮重新打开
  await navTo('s=desk&lang=zh&pending=1');
  for (let i = 0; i < 30 && !(await ev(`!!document.querySelector('dialog[open] .pair-code')`)); i++) await sleep(200);
  check('连接请求：弹出批准对话框', (await ev(`!!document.querySelector('dialog[open] .pair-code')`)) === true);
  check('连接请求：有“允许管理这台电脑”', (await ev(`[...document.querySelectorAll('dialog[open] .check')].some(l => l.textContent.includes('允许管理这台电脑'))`)) === true);
  await send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
  await send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
  await sleep(300);
  check('连接请求：Esc 关闭', (await ev(`!document.querySelector('dialog[open]')`)) === true);
  await sleep(4500);
  check('连接请求：Esc 后不重复弹出', (await ev(`!document.querySelector('dialog[open]')`)) === true);
  check('连接请求：设置按钮上有小点', (await ev(`!!document.querySelector('#gear .pair-dot')`)) === true);
  await ev(`document.getElementById('gear').click(); 1`);
  await sleep(300);
  check('连接请求：点设置按钮重新打开', (await ev(`!!document.querySelector('dialog[open] .pair-code')`)) === true);
  await ev(`[...document.querySelectorAll('dialog[open] .btn.primary')].find(b => b.textContent === '允许').click(); 1`);
  await sleep(400);
  const decisions = await ev(`JSON.stringify(window.__pairDecisions || [])`);
  check('连接请求：允许时带上管理选择（默认不勾）', JSON.parse(decisions).some(d => d.allow === true && d.manage === false), decisions);

  console.log(errs.length ? 'page errors: ' + errs.join(' | ') : 'page errors: none');
  console.log(fails ? `\n${fails} 项失败` : '\n全部通过');
  await tmp.finish(fails ? 1 : 0, () => { ws.close(); srv.close(); });
})().catch(e => { console.error(e); return tmp.finish(1, () => srv.close()); });
