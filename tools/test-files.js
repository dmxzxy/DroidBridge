// 文件浏览器测试：窗口与侧栏两种形态，导航、缓存、筛选、排序、多选、键盘、右键、视图切换
const fs = require('fs');
const path = require('path');
const os = require('os');
const { spawn } = require('child_process');
process.chdir(path.resolve(__dirname, '..'));
const sleep = ms => new Promise(r => setTimeout(r, ms));
let html = fs.readFileSync('web/index.html', 'utf8');
html = html.replace('<meta charset="utf-8">', () => `<meta charset="utf-8">\n<script>\n${fs.readFileSync('tools/demo/mock.js', 'utf8')}\n</script>`);
html = html.replace('<link rel="stylesheet" href="app.css">', () => `<style>\n${fs.readFileSync('web/app.css', 'utf8')}\n</style>`);
html = html.replace(/<script src="js\/([A-Za-z0-9_-]+)\.js"><\/script>/g, (m, n) => `<script>\n${fs.readFileSync('web/js/' + n + '.js', 'utf8')}\n</script>`);
// 临时页面和浏览器配置目录由 ui-test-tmp 管理：退出时（包括失败、被中断）一定删除，启动时清掉上次遗留的
const tmp = require('./ui-test-tmp');
// 预览接口：图片缩略图请求（<img src>）不经过页面里的 fetch，这里直接返回一张小 JPEG
const jpg = Buffer.from('/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////wgALCAABAAEBAREA/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxA=', 'base64');
const srv = require('http').createServer((q, r) => {
  if (q.url.startsWith('/api/files/preview')) { r.setHeader('content-type', 'image/jpeg'); return r.end(jpg); }
  r.setHeader('content-type', 'text/html; charset=utf-8'); r.end(fs.readFileSync(page));
}).listen(8889);
const browser = process.env.BROWSER || [
  '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
].find(f => fs.existsSync(f));
if (!browser) { console.error('未找到 Chrome / Edge / Chromium'); process.exit(2); }
const profile = path.join(tmp.dir('db-files'), 'profile');
const page = tmp.file('db-files-test.html', html);
const p = spawn(browser, ['--headless=new', '--no-sandbox', '--disable-gpu', '--remote-debugging-port=9344', '--user-data-dir=' + profile, '--window-size=1440,900', 'about:blank'], { windowsHide: true });
let fails = 0;
const check = (l, ok, d) => { console.log((ok ? '✓ ' : '✗ ') + l + (d !== undefined ? '  ' + d : '')); if (!ok) fails++; };
(async () => {
  let tabs;
  // 浏览器冷启动可能较慢（CI 上可能超过 10 秒），最多等 60 秒
  for (let i = 0; i < 240; i++) { try { tabs = await (await fetch('http://127.0.0.1:9344/json')).json(); if (tabs && tabs.some(t => t.type === 'page')) break; } catch {} await sleep(250); }
  if (!tabs || !tabs.some(t => t.type === 'page')) { console.error('浏览器没有启动（60 秒内未打开调试端口）'); await tmp.finish(3, () => srv.close()); }
  const ws = new WebSocket(tabs.find(t => t.type === 'page').webSocketDebuggerUrl);
  await new Promise(r => ws.onopen = r);
  let id = 0; const pend = new Map(); const errs = [];
  ws.onmessage = e => { const m = JSON.parse(e.data); if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); } if (m.method === 'Runtime.exceptionThrown') errs.push((m.params.exceptionDetails.exception?.description || m.params.exceptionDetails.text).slice(0, 200)); };
  const send = (method, params = {}) => new Promise(r => { const i = ++id; pend.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const ev = async (x) => { const r = await send('Runtime.evaluate', { expression: x, awaitPromise: true, returnByValue: true }); return r.result.exceptionDetails ? 'EXC ' + (r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text) : r.result.result?.value; };
  const key = async (k, code, vk, mods = 0) => {
    await send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key: k, code, windowsVirtualKeyCode: vk, modifiers: mods });
    await send('Input.dispatchKeyEvent', { type: 'keyUp', key: k, code, windowsVirtualKeyCode: vk, modifiers: mods });
    await sleep(150);
  };
  const rows = (root) => ev(`[...document.querySelector(${JSON.stringify(root)}).querySelectorAll('.fb-row')].map(r => r.querySelector('b').textContent).join(',')`);
  await send('Runtime.enable');
  await send('Page.navigate', { url: 'http://127.0.0.1:8889/?s=mview&lang=zh' });
  for (let i = 0; i < 40; i++) { if ((await ev(`typeof viewers === 'object' && viewers.size > 0 && typeof FileBrowser === 'function'`)) === true) break; await sleep(250); }
  await sleep(800);
  await ev(`localStorage.clear(); 1`);

  // ---- 侧栏 ----
  await ev(`[...viewers.values()][0].filesBtn.click(); 1`);
  await sleep(600);
  check('点“文件”按钮打开侧栏', (await ev(`!!document.querySelector('.vlog .fb.compact') && [...viewers.values()][0].root.classList.contains('with-log')`)) === true);
  check('侧栏列出 /sdcard', (await rows('.vlog .fb')).startsWith('Android,DCIM,Documents,Download'), await rows('.vlog .fb'));
  check('面包屑显示“存储”', (await ev(`document.querySelector('.vlog .fb-crumbs').innerText.trim()`)) === '存储');
  // 进入 DCIM → Camera（单击文件夹）
  await ev(`[...document.querySelectorAll('.vlog .fb-row.dir')].find(r => r.innerText.includes('DCIM')).click(); 1`);
  await sleep(300);
  await ev(`[...document.querySelectorAll('.vlog .fb-row.dir')].find(r => r.innerText.includes('Camera')).click(); 1`);
  await sleep(300);
  check('单击文件夹进入', (await ev(`document.querySelector('.vlog .fb-crumbs').innerText.replace(/\\s+/g, '')`)) === '存储›DCIM›Camera');
  check('图片显示缩略图', (await ev(`new Promise(r => setTimeout(() => r(document.querySelectorAll('.vlog .fb-ico.has-thumb').length), 800))`)) > 0);
  // 后退（缓存：立即显示）
  await ev(`[...viewers.values()][0].files.back(); 1`);
  check('后退立即显示（缓存）', (await rows('.vlog .fb')).includes('Camera'), await rows('.vlog .fb'));
  // 打开日志时切到日志，文件面板留在后台（保留状态）
  await ev(`[...viewers.values()][0].logBtn.click(); 1`);
  await sleep(300);
  check('打开日志后切到日志，文件面板转到后台', (await ev(`(() => { const v = viewers.values().next().value; return !!document.querySelector('.vlog .lpanel') && v.filesWrap.hidden && !v.filesBtn.classList.contains('on') && v.filesBtn.classList.contains('bg'); })()`)) === true);
  await ev(`[...viewers.values()][0].filesBtn.click(); 1`);
  await sleep(500);
  check('再打开文件面板记住上次的位置', (await ev(`document.querySelector('.vlog .fb-crumbs').innerText.replace(/\\s+/g, '')`)) === '存储›DCIM');
  await ev(`[...viewers.values()][0].toggleFiles(false); 1`);

  // ---- 窗口 ----
  await ev(`filesDialog(hosts.get('local'), __DEV.local[0]); 1`);
  await sleep(600);
  await ev(`document.querySelector('dialog.files .fb-crumb').click(); 1`);
  await sleep(400);
  check('窗口模式打开', (await rows('dialog.files')).startsWith('Android,DCIM'), await rows('dialog.files'));
  // 筛选
  await ev(`(() => { const f = document.querySelector('dialog.files .fb-filter'); f.value = 'mu'; f.dispatchEvent(new Event('input')); return 1; })()`);
  check('筛选', (await rows('dialog.files')) === 'Music', await rows('dialog.files'));
  await ev(`(() => { const f = document.querySelector('dialog.files .fb-filter'); f.value = ''; f.dispatchEvent(new Event('input')); return 1; })()`);
  // 排序：按大小（文件夹仍在前）
  await ev(`(() => { const fb = document.querySelector('dialog.files .fb'); return 1; })()`);
  await ev(`(() => { const b = [...document.querySelectorAll('dialog.files .fb-bar .ib')].find(x => x.title === '排序与显示'); b.click(); return 1; })()`);
  await sleep(200);
  check('排序菜单', (await ev(`[...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/')`)) === '按名称/按修改时间/按大小/显示隐藏文件');
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent === '按大小').click(); 1`);
  await sleep(200);
  const bySize = await rows('dialog.files');
  check('按大小排序（文件夹在前，大文件在前）', bySize.endsWith(',录音.m4a,notes.txt'), bySize);
  // 键盘：↓ 选择、Enter 打开
  await ev(`document.querySelector('dialog.files .fb-list').focus(); 1`);
  await key('ArrowDown', 'ArrowDown', 40);
  await key('ArrowDown', 'ArrowDown', 40);
  check('↓ 移动选择', (await ev(`[...document.querySelectorAll('dialog.files .fb-row.sel')].map(r => r.dataset.name).join(',')`)) === 'DCIM');
  await key('Enter', 'Enter', 13);
  await sleep(400);
  check('Enter 打开文件夹', (await ev(`document.querySelector('dialog.files .fb-crumbs').innerText.replace(/\\s+/g, '')`)) === '存储›DCIM');
  await key('Backspace', 'Backspace', 8);
  await sleep(400);
  check('Backspace 上一级', (await ev(`document.querySelector('dialog.files .fb-crumbs').innerText.replace(/\\s+/g, '')`)) === '存储');
  // 多选：Ctrl+点击
  await ev(`(() => { const rows = [...document.querySelectorAll('dialog.files .fb-row:not(.dir)')]; rows[0].dispatchEvent(new MouseEvent('click', { bubbles: true })); rows[1].dispatchEvent(new MouseEvent('click', { bubbles: true, ctrlKey: true })); return 1; })()`);
  await sleep(200);
  check('Ctrl+点击多选', (await ev(`document.querySelectorAll('dialog.files .fb-row.sel').length`)) === 2);
  check('状态栏显示已选', (await ev(`document.querySelector('dialog.files .fb-status').innerText`)).startsWith('已选 2 项') && !(await ev(`document.querySelector('dialog.files .fb-status').innerText`)).includes('null'), await ev(`document.querySelector('dialog.files .fb-status').innerText`));
  // 右键选中的多项
  await ev(`(() => { const r = document.querySelector('dialog.files .fb-row.sel').getBoundingClientRect(); window.__pt = { x: r.left + 60, y: r.top + r.height / 2 }; return 1; })()`);
  const pt = await ev(`JSON.stringify(window.__pt)`);
  const { x, y } = JSON.parse(pt);
  await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'right', clickCount: 1 });
  await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'right', clickCount: 1 });
  await sleep(300);
  check('右键多选：批量下载 / 保存到电脑 / 删除', (await ev(`[...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/')`)) === '下载所选（2 项）/保存到电脑…/删除所选（2 项）');
  await ev(`closeMenu(); 1`);
  // 鸿蒙设备没有“当前应用”按钮（不能定位应用目录）
  check('鸿蒙设备不显示“当前应用”', (await ev(`(() => { const fb = new FileBrowser(hosts.get('local'), { serial: 'hos1', kind: 'harmony' }); const r = !fb.appBtn && !fb.el.querySelector('.ib[title="当前应用"]'); fb.destroy(); return r; })()`)) === true);
  // 视图切换
  await ev(`[...document.querySelectorAll('dialog.files .fb-bar .ib')].find(x => x.title === '缩略图视图').click(); 1`);
  await sleep(300);
  check('切换缩略图视图', (await ev(`document.querySelector('dialog.files .fb-list').classList.contains('grid')`)) === true);
  check('视图偏好被记住', (await ev(`localStorage.getItem('db_files_view')`)) === 'grid');
  // 大目录分批渲染：伪造 1500 项
  await ev(`(() => { const fb = document.querySelector('dialog.files .fb'); return 1; })()`);
  const big = await ev(`(() => {
    const fb = new FileBrowser(hosts.get('local'), __DEV.local[0]);
    fb.cache.clear();
    const items = Array.from({ length: 1500 }, (_, i) => ({ name: 'file-' + String(i).padStart(4, '0') + '.txt', dir: false, size: i, mtime: 1700000000 + i }));
    fb.show('/sdcard/big', { path: '/sdcard/big', parent: '/sdcard', items, space: null }, false);
    const n1 = fb.list.querySelectorAll('.fb-row').length;
    fb.renderMore();
    return n1 + '/' + fb.list.querySelectorAll('.fb-row').length + '/' + fb.status.innerText;
  })()`);
  check('1500 项分批渲染（首批 200）', big.startsWith('200/400/1500 项'), big);
  // 预览
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); filesDialog(hosts.get('local'), __DEV.local[0]); 1`);
  await sleep(500);
  await ev(`(() => { const fb = document.querySelector('dialog.files'); return 1; })()`);
  await ev(`[...document.querySelectorAll('dialog.files .fb-row.dir')].find(r => r.innerText.includes('DCIM')).click(); 1`);
  await sleep(300);
  await ev(`[...document.querySelectorAll('dialog.files .fb-row.dir')].find(r => r.innerText.includes('Camera')).click(); 1`);
  await sleep(300);
  await ev(`(() => { const r = [...document.querySelectorAll('dialog.files .fb-row')].find(r => r.dataset.name.endsWith('.jpg')); r.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return 1; })()`);
  await sleep(600);
  check('双击图片打开预览', (await ev(`!!document.querySelector('dialog.fb-preview img.fb-pv-img')`)) === true);
  check('预览可以左右切换', (await ev(`document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib').length`)) >= 3);

  // 拖放：拖到侧栏文件面板时，画面不应出现“安装 APK / 传到手机”的蓝框，文件面板显示上传目录
  await ev(`document.querySelectorAll('dialog[open]').forEach(d => d.close()); [...viewers.values()][0].toggleFiles(true); 1`);
  await sleep(600);
  const tmpFile = path.join(tmp.dir('db-files'), 'db-drop.txt');
  fs.writeFileSync(tmpFile, 'drop test');
  const lp = JSON.parse(await ev(`JSON.stringify((() => { const r = document.querySelector('.vlog .fb-list').getBoundingClientRect(); return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }; })())`));
  const dragData = { items: [], files: [tmpFile], dragOperationsMask: 1 };
  await send('Input.dispatchDragEvent', { type: 'dragEnter', x: lp.x, y: lp.y, data: dragData });
  await send('Input.dispatchDragEvent', { type: 'dragOver', x: lp.x, y: lp.y, data: dragData });
  await sleep(200);
  check('拖到文件面板：画面没有蓝框', (await ev(`[...viewers.values()][0].root.classList.contains('dropping')`)) === false);
  check('拖到文件面板：显示上传目录', (await ev(`document.querySelector('.vlog .fb').classList.contains('dropping') && document.querySelector('.vlog .fb-drop').textContent`)).startsWith('松开上传到 /sdcard'));
  await ev(`window.__uploaded = []; window.__uploadOrig = FileBrowser.prototype.upload; FileBrowser.prototype.upload = function (files) { window.__uploaded = files.map(f => f.name); }; 1`);
  await send('Input.dispatchDragEvent', { type: 'drop', x: lp.x, y: lp.y, data: dragData });
  await sleep(300);
  check('松开后上传到当前目录', (await ev(`window.__uploaded.join(',')`)) === 'db-drop.txt');
  check('松开后提示消失', (await ev(`document.querySelector('.vlog .fb').classList.contains('dropping')`)) === false);
  fs.unlinkSync(tmpFile);

  // 拖到画面上：松开后在原位置显示“正在安装”，完成后显示结果；失败时显示原因，悬停看原始报错，点一下关掉
  await ev(`[...viewers.values()][0].toggleFiles(false); 1`);
  await sleep(300);
  const apk = path.join(tmp.dir('db-files'), 'db-drop.apk');
  fs.writeFileSync(apk, 'fake apk');
  const sp = JSON.parse(await ev(`JSON.stringify((() => { const r = document.querySelector('.viewer .screen').getBoundingClientRect(); return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }; })())`));
  const dragApk = { items: [], files: [apk], dragOperationsMask: 1 };
  const drop = async () => {
    await send('Input.dispatchDragEvent', { type: 'dragEnter', x: sp.x, y: sp.y, data: dragApk });
    await send('Input.dispatchDragEvent', { type: 'dragOver', x: sp.x, y: sp.y, data: dragApk });
    await send('Input.dispatchDragEvent', { type: 'drop', x: sp.x, y: sp.y, data: dragApk });
  };
  const dropState = () => ev(`(() => { const d = document.querySelector('.viewer .drop'); return d.className + '|' + d.textContent + '|' + d.title; })()`);
  const waitState = async (s) => { for (let i = 0; i < 30; i++) { if ((await dropState()).startsWith(s)) break; await sleep(100); } return dropState(); };
  await ev(`window.__pushWait = new Promise(r => setTimeout(r, 600)); 1`);
  await drop();
  check('拖到画面上松开：原位置显示正在安装', (await dropState()).startsWith('drop on busy|正在安装 db-drop.apk'), await dropState());
  check('安装完成：显示已安装', (await waitState('drop on ok|')) === 'drop on ok|已安装 db-drop.apk|', await dropState());
  // 提示显示 2.5 秒后消失；页面在后台时定时器会被浏览器延后，等到它消失为止
  let gone = '';
  for (let i = 0; i < 40; i++) { gone = await dropState(); if (gone.startsWith('drop|')) break; await sleep(150); }
  check('安装完成的提示随后消失', gone.startsWith('drop|'), gone);
  await ev(`window.__pushWait = null; window.__pushError = 'Performing Streamed Install\\nadb: failed to install /Users/x/.droidbridge/data/uploads/1ffcb081.apk: Failure [INSTALL_FAILED_VERSION_DOWNGRADE: Downgrade detected: Update version code 5 is older than current 16]'; 1`);
  await drop();
  check('安装失败：显示原因', (await waitState('drop on bad|')).startsWith('drop on bad|设备上已装更高版本（16），这个安装包是 5|'), await dropState());
  check('安装失败：悬停可看原始报错', (await dropState()).includes('INSTALL_FAILED_VERSION_DOWNGRADE'));
  await ev(`document.querySelector('.viewer .drop').click(); 1`);
  check('安装失败：点一下关掉提示', (await dropState()).startsWith('drop|'), await dropState());
  await ev(`window.__pushError = 'Performing Streamed Install\\nadb: failed to install /tmp/a.apk: Failure [INSTALL_FAILED_ODD: something]'; 1`);
  await drop();
  check('认不出的错误：去掉 adb 前缀后显示', (await waitState('drop on bad|')).startsWith('drop on bad|INSTALL_FAILED_ODD: something|'), await dropState());
  await ev(`window.__pushError = null; document.querySelector('.viewer .drop').click(); 1`);
  fs.unlinkSync(apk);

  // 记住的目录已经不存在：自动退回上一级可用目录（模拟服务端返回“文件夹不存在”）
  await ev(`[...viewers.values()][0].toggleFiles(false); localStorage.setItem('db_files_path_R5CT20ABCDE', '/sdcard/Download/gone'); 1`);
  await ev(`(() => { const f = window.fetch; window.fetch = async (u, o) => { if (String(u).includes('/api/files/list') && JSON.parse(o.body).path === '/sdcard/Download/gone') return new Response(JSON.stringify({ error: '文件夹不存在：/sdcard/Download/gone' }), { status: 400, headers: { 'content-type': 'application/json' } }); return f(u, o); }; return 1; })()`);
  await ev(`[...viewers.values()][0].toggleFiles(true); 1`);
  for (let i = 0; i < 20; i++) { await sleep(200); if ((await ev(`[...viewers.values()][0].files.opened === true`)) === true) break; }
  check('记住的目录不存在时退回上一级', (await ev(`[...viewers.values()][0].files.path`)) === '/sdcard/Download', await ev(`[...viewers.values()][0].files.path`));

  // ---- 上传：列表最前面的虚拟行、进度、失败后重试；列表里看不到上传时改为提示 ----
  // 用假的 XMLHttpRequest 代替上传，由测试决定进度和结果；目录接口可以带上设备上的临时文件
  await ev(`(() => {
    FileBrowser.prototype.upload = window.__uploadOrig;
    window.__xhr = [];
    window.XMLHttpRequest = class { constructor() { this.upload = {}; window.__xhr.push(this); } open() {} send() {} };
    const f = window.fetch;
    window.fetch = async (u, o) => {
      if (!String(u).includes('/api/files/list')) return f(u, o);
      const r = await f(u, o);
      if (!window.__part) return r;
      const j = await r.json(); j.items = j.items.concat(window.__part);
      return new Response(JSON.stringify(j), { status: 200, headers: { 'content-type': 'application/json' } });
    };
    return 1;
  })()`);
  const ups = () => ev(`[...document.querySelectorAll('.vlog .fb-row.up')].map(r => { const bar = r.querySelector('.fb-prog'); return r.className.replace('fb-row up ', '') + ':' + r.querySelector('b').textContent + ':' + r.querySelector('.fb-pct').textContent + ':' + (bar.classList.contains('indet') ? (parseFloat(getComputedStyle(bar.firstChild).width) > 0 ? '滚动' : '滚动条看不见') : '静止'); }).join(' | ')`);
  const finish = (i, status, body) => ev(`(() => { const x = window.__xhr[${i}]; x.status = ${status}; x.responseText = ${JSON.stringify(JSON.stringify(body))}; x.onload(); return 1; })()`);
  await ev(`[...viewers.values()][0].files.upload([{ name: 'big.zip', size: 1000 }, { name: 'notes.txt', size: 500 }]); 1`);
  check('上传的文件排在列表最前面', (await ev(`[...document.querySelectorAll('.vlog .fb-list > *')].slice(0, 2).every(e => e.classList.contains('up'))`)) === true);
  check('第一个在上传，第二个排队等待', (await ups()) === 'sending:big.zip::滚动 | queued:notes.txt::静止', await ups());
  await ev(`window.__xhr[0].upload.onprogress({ lengthComputable: true, loaded: 1000, total: 1000 }); 1`);
  check('交给电脑后开始写入设备', (await ups()).startsWith('pushing:big.zip::滚动'), await ups());
  await ev(`window.__part = [{ name: '.big.zip.droidbridge-part', dir: false, size: 400, mtime: 1 }]; 1`);
  for (let i = 0; i < 30; i++) { await sleep(200); if ((await ups()).includes(':40%')) break; }
  check('按设备上已写入的大小显示进度', (await ups()).startsWith('pushing:big.zip:40%:静止'), await ups());
  await ev(`(() => { const L = FileBrowser.prototype.load; window.__loads = 0; FileBrowser.prototype.load = function (p, o) { if (p === '/sdcard/Download' && o && o.force) window.__loads++; return L.call(this, p, o); }; return 1; })()`);
  await finish(0, 200, { ok: true });
  await sleep(300);
  check('传完的打勾，下一个开始上传', (await ups()) === 'done:big.zip::静止 | sending:notes.txt::滚动', await ups());
  for (let i = 0; i < 20; i++) { await sleep(150); if ((await ev(`window.__loads`)) > 0) break; }
  check('传完后重新读取目录', (await ev(`window.__loads`)) === 1, await ev(`window.__loads`));
  for (let i = 0; i < 20; i++) { await sleep(150); if ((await ev(`document.querySelectorAll('.vlog .fb-row.up').length`)) === 1) break; }
  check('传完的行稍后消失', (await ev(`document.querySelector('.vlog .fb-row.up b').textContent`)) === 'notes.txt', await ups());
  await finish(1, 400, { error: '没有权限' });
  await sleep(200);
  const failedRow = await ev(`(() => { const r = document.querySelector('.vlog .fb-row.up.failed'); return r ? r.querySelector('.fb-err').textContent + '/' + [...r.querySelectorAll('.fb-acts .ib')].map(b => b.title).join() : '(没有失败的行) ' + [...document.querySelectorAll('.vlog .fb-row.up')].map(x => x.className).join(); })()`);
  check('失败的行留在列表里，写明原因并可重试', failedRow === '没有权限/重试,移除', failedRow);
  await ev(`document.querySelector('.vlog .fb-row.up.failed .ib[title="重试"]').click(); 1`);
  await sleep(200);
  check('点“重试”重新上传', (await ev(`window.__xhr.length`)) === 3 && (await ups()).startsWith('sending:notes.txt'), await ev(`window.__xhr.length`) + ' ' + await ups());
  await finish(2, 200, { ok: true });
  // 列表里看不到正在上传的文件时（切到别的目录），用提示跟着进度；回到那个目录，提示消失、行还在
  const shown = (text) => ev(`[...document.querySelectorAll('.toast')].some(e => e.textContent.includes(${JSON.stringify(text)}))`);
  await ev(`(() => { const fb = [...viewers.values()][0].files; fb.upload([{ name: 'c.bin', size: 100 }]); fb.go('/sdcard'); return 1; })()`);
  for (let i = 0; i < 20; i++) { await sleep(150); if (await shown('正在上传 c.bin')) break; }
  check('切到别的目录：提示显示正在上传', (await shown('正在上传 c.bin')) === true);
  await ev(`[...viewers.values()][0].files.go('/sdcard/Download'); 1`);
  for (let i = 0; i < 20; i++) { await sleep(150); if (!(await shown('正在上传 c.bin'))) break; }
  check('回到上传的目录：提示消失，上传的行还在', (await shown('正在上传 c.bin')) === false && (await ev(`[...document.querySelectorAll('.vlog .fb-row.up b')].some(b => b.textContent === 'c.bin')`)) === true);
  await ev(`[...viewers.values()][0].files.go('/sdcard'); 1`);
  for (let i = 0; i < 20; i++) { await sleep(150); if (await shown('正在上传 c.bin')) break; }
  await finish(3, 200, { ok: true });
  for (let i = 0; i < 20; i++) { await sleep(150); if (await shown('已上传 1 个文件')) break; }
  check('全部传完：提示改为已上传', (await shown('已上传 1 个文件')) === true);

  // 列表滚到下面时拖入文件：自动滚回最上面。上传的行不在视野里时（滚走、文件面板切到后台），提示跟着进度；点提示回到那一行
  for (let i = 0; i < 30; i++) { await sleep(150); if ((await ev(`uploadQueues.get('local|R5CT20ABCDE').jobs.length`)) === 0 && !(await shown('已上传 1 个文件'))) break; }
  await ev(`[...viewers.values()][0].files.go('/sdcard/Download'); 1`);
  await sleep(500);
  // 把列表撑长到 400 多项，再滚到下面
  const scrolled = await ev(`(() => { const fb = [...viewers.values()][0].files; const items = fb.entries.concat(Array.from({ length: 400 }, (_, i) => ({ name: 'log-' + i + '.txt', dir: false, size: 1, mtime: 1 }))); fb.show(fb.path, { path: fb.path, parent: fb.parent, items, space: null }, true); fb.list.scrollTop = 3000; return fb.list.scrollTop; })()`);
  check('（准备）列表滚到了下面', scrolled > 0, scrolled);
  await ev(`[...viewers.values()][0].files.upload([{ name: 'd.bin', size: 100 }]); 1`);
  check('滚到下面时拖入文件：列表回到最上面，上传的行露出来', (await ev(`(() => { const fb = [...viewers.values()][0].files; return fb.list.scrollTop === 0 && fb.list.querySelector('.fb-row.up').getBoundingClientRect().top >= fb.list.getBoundingClientRect().top; })()`)) === true);
  check('看得到上传的行时不显示提示', (await shown('正在上传 d.bin')) === false);
  // 滚动列表：无头浏览器里直接改 scrollTop 不会触发滚动事件（真实滚动时由浏览器发出），所以改完后补发一个
  const scrollList = (top) => ev(`(() => { const l = [...viewers.values()][0].files.list; l.scrollTop = ${top}; l.dispatchEvent(new Event('scroll')); return 1; })()`);
  const waitToast = async (want) => { for (let i = 0; i < 20; i++) { await sleep(150); if ((await shown('正在上传 d.bin')) === want) break; } };
  await scrollList(3000);
  await waitToast(true);
  check('滚离上传的行：提示跟着出现', (await shown('正在上传 d.bin')) === true);
  await scrollList(0);
  await waitToast(false);
  check('滚回来：提示消失', (await shown('正在上传 d.bin')) === false);
  await ev(`[...viewers.values()][0].toggleLog(true); 1`);
  await waitToast(true);
  check('文件面板切到后台：提示出现', (await shown('正在上传 d.bin')) === true);
  await ev(`[...document.querySelectorAll('.toast')].find(e => e.textContent.includes('正在上传 d.bin')).click(); 1`);
  await waitToast(false);
  check('点提示：文件面板回到前面，提示消失', (await ev(`[...viewers.values()][0].filesWrap.hidden`)) === false && (await shown('正在上传 d.bin')) === false);
  await scrollList(3000);
  await waitToast(true);
  await ev(`[...document.querySelectorAll('.toast')].find(e => e.textContent.includes('正在上传 d.bin')).click(); 1`);
  await sleep(300);
  check('滚离后再点提示：滚回上传的行', (await ev(`(() => { const v = [...viewers.values()][0]; return v.files.list.scrollTop === 0 && v.files.list.querySelector('.fb-row.up').getBoundingClientRect().top >= v.files.list.getBoundingClientRect().top; })()`)) === true);
  await finish(await ev(`window.__xhr.length - 1`), 200, { ok: true });

  // ---- 前进 / 后退、Ctrl+L 输入路径、当前应用、常用位置 ----
  await ev(`window.__part = null; document.querySelectorAll('dialog[open]').forEach(d => d.close()); localStorage.setItem('db_files_path_R5CT20ABCDE', '/sdcard'); window.__fb = filesDialog(hosts.get('local'), __DEV.local[0]); 1`);
  await sleep(500);
  const crumbs = () => ev(`document.querySelector('dialog.files .fb-crumbs').innerText.replace(/\\s+/g, '')`);
  const btn = (title) => `document.querySelector('dialog.files .fb-head .ib[title="${title}"]')`;
  await ev(`[...document.querySelectorAll('dialog.files .fb-row.dir')].find(r => r.innerText.includes('DCIM')).click(); 1`);
  await sleep(300);
  await ev(`${btn('后退')}.click(); 1`);
  await sleep(300);
  check('后退后可以前进', (await crumbs()) === '存储' && (await ev(`${btn('前进')}.disabled`)) === false && (await ev(`${btn('后退')}.disabled`)) === true);
  await ev(`${btn('前进')}.click(); 1`);
  await sleep(300);
  check('前进回到刚才的目录', (await crumbs()) === '存储›DCIM' && (await ev(`${btn('后退')}.disabled`)) === false && (await ev(`${btn('前进')}.disabled`)) === true, await crumbs() + ' ' + await ev(`${btn('后退')}.disabled + '/' + ${btn('前进')}.disabled`));
  // 走到别处后，前进的历史清空
  await ev(`[...document.querySelectorAll('dialog.files .fb-row.dir')].find(r => r.innerText.includes('Camera')).click(); 1`);
  await sleep(300);
  check('去了新的目录后不能再前进', (await ev(`${btn('前进')}.disabled`)) === true);
  // Ctrl+L：面包屑换成输入框，输入相对路径补全到 /sdcard，Esc 恢复
  await ev(`document.querySelector('dialog.files .fb-list').focus(); 1`);
  await key('l', 'KeyL', 76, 2);
  check('Ctrl+L 把面包屑换成路径输入框', (await ev(`(() => { const i = document.querySelector('dialog.files .fb-path'); return !!i && i.value === '/sdcard/DCIM/Camera' && document.activeElement === i; })()`)) === true, await ev(`(() => { const i = document.querySelector('dialog.files .fb-path'); return JSON.stringify([crumbText(), i && i.value, document.activeElement && document.activeElement.className]); function crumbText(){ return document.querySelector('dialog.files .fb-crumbs').innerText } })()`));
  await ev(`(() => { const i = document.querySelector('dialog.files .fb-path'); i.value = 'Download'; i.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); return 1; })()`);
  await sleep(400);
  check('输入相对路径补全到 /sdcard', (await crumbs()) === '存储›Download' && (await ev(`!!document.querySelector('dialog.files .fb-path')`)) === false);
  await ev(`document.querySelector('dialog.files .fb-list').focus(); 1`);
  await key('l', 'KeyL', 76, 2);
  await ev(`(() => { const i = document.querySelector('dialog.files .fb-path'); i.value = '~/Music'; i.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); return 1; })()`);
  await sleep(400);
  check('~ 开头的路径也补全到 /sdcard', (await crumbs()) === '存储›Music');
  await ev(`document.querySelector('dialog.files .fb-list').focus(); 1`);
  await key('l', 'KeyL', 76, 2);
  await key('Escape', 'Escape', 27);
  check('Esc 取消输入，面包屑恢复', (await ev(`!!document.querySelector('dialog.files .fb-path')`)) === false && (await crumbs()) === '存储›Music');
  // 当前应用：问前台应用的包名，再列出它的目录；多个时弹菜单
  await ev(`window.__appdirs = null; window.__fg = 0; ${btn('当前应用')} ? 0 : document.querySelector('dialog.files .fb-bar .ib[title="当前应用"]').click(); 1`);
  await sleep(400);
  check('“当前应用”按前台包名查找目录，多个时列出来', (await ev(`window.__fg`)) === 1 && (await ev(`JSON.stringify(window.__appdirs)`)) === '["com.example.game"]' && (await ev(`[...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/')`)) === '/sdcard/Android/data/com.example.game//sdcard/Android/obb/com.example.game', await ev(`[...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/')`));
  await ev(`[...document.querySelectorAll('.menu button')].find(b => b.textContent.includes('obb')).click(); 1`);
  await sleep(400);
  check('选中后跳到应用目录', (await crumbs()) === '存储›Android›obb›com.example.game');
  check('常用位置里有 Android/data 和 obb', (await ev(`(() => { document.querySelector('dialog.files .fb-head .ib[title="常用位置"]').click(); const l = [...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/'); closeMenu(); return l; })()`)).includes('应用数据 (Android/data)/应用数据 (obb)'));
  // 鸿蒙设备：常用位置只有“文档”
  check('鸿蒙设备：常用位置只有文档', (await ev(`(() => { const fb = new FileBrowser(hosts.get('local'), { serial: 'hos1', kind: 'harmony' }); fb.el.querySelector('.fb-head .ib[title="常用位置"]').click(); const l = [...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/'); closeMenu(); fb.destroy(); return l; })()`)) === '文档');

  // ---- 下载落点：浏览器下载目录 / 保存到电脑（选文件夹、打开所在文件夹）/ 多选只提示一次 ----
  const toastsNow = () => ev(`JSON.stringify([...document.querySelectorAll('#toasts .toast')].map(e => e.textContent))`);
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); localStorage.setItem('db_dl_mode', 'browser'); window.__fb.go('/sdcard/Download'); 1`);
  await sleep(400);
  await ev(`window.__fb.download({ name: 'edit.txt', dir: false, size: 2048, mtime: 1 }); 1`);
  await sleep(500);
  check('浏览器下载：提示写明去了浏览器的下载目录', JSON.parse(await toastsNow()).some(x => x.includes('已开始下载 edit.txt（浏览器的下载目录）')), await toastsNow());
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); window.__fb.selected = new Set(['edit.txt', 'big.log']); window.__fb.renderStatusOnly(); window.__fb.downloadSelected(); 1`);
  await sleep(600);
  check('多选下载只提示一次', JSON.parse(await toastsNow()).length === 1 && JSON.parse(await toastsNow())[0].includes('已开始下载 2 个文件'), await toastsNow());
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); localStorage.setItem('db_dl_mode', 'folder'); localStorage.removeItem('db_dl_dir'); window.__pickdir = 0; window.__saved = null; window.__revealed = null; window.__fb.saveToComputer([{ name: 'edit.txt', dir: false, size: 2048, mtime: 1 }], {}); 1`);
  await sleep(300);
  check('保存到电脑：先选文件夹（可以浏览）', (await ev(`!!document.querySelector('dialog .input[placeholder="这台电脑上的文件夹"]')`)) === true);
  await ev(`[...document.querySelectorAll('dialog button')].find(b => b.textContent === '浏览…').click(); 1`);
  await sleep(300);
  check('浏览：用系统的文件夹选择对话框', (await ev(`window.__pickdir`)) === 1 && (await ev(`document.querySelector('dialog .input[placeholder="这台电脑上的文件夹"]').value`)) === 'C:\\Users\\demo\\Downloads', await ev(`document.querySelector('dialog .input[placeholder="这台电脑上的文件夹"]').value`));
  await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); d.querySelector('button[type=submit]').click(); return 1; })()`);
  await sleep(600);
    check('保存到电脑：从设备取回到选定的文件夹', JSON.parse(await ev(`JSON.stringify(window.__saved && window.__saved[0])`))?.dir === 'C:\\Users\\demo\\Downloads' && JSON.parse(await ev(`JSON.stringify(window.__saved[0].paths)`))[0] === '/sdcard/Download/edit.txt', await ev(`JSON.stringify(window.__saved)`));
  check('保存到电脑：提示里可以打开所在文件夹', JSON.parse(await toastsNow()).some(x => x.includes('已保存到 C:\\Users\\demo\\Downloads打开所在文件夹')), await toastsNow());
  await ev(`[...document.querySelectorAll('#toasts .toast button')].find(b => b.textContent === '打开所在文件夹').click(); 1`);
  await sleep(300);
  check('点“打开所在文件夹”在文件管理器里显示文件', JSON.parse(await ev(`JSON.stringify(window.__revealed)`))[0] === 'C:\\Users\\demo\\Downloads/edit.txt');
  check('选过的文件夹记住了', (await ev(`localStorage.getItem('db_dl_dir')`)) === 'C:\\Users\\demo\\Downloads');
  // 文件夹也可以整个取回；失败的文件列出来
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); window.__saved = null; window.__fb.saveToComputer([{ name: 'DCIM', dir: true, size: 4096, mtime: 1 }, { name: 'bad.bin', dir: false, size: 1, mtime: 1 }], { dir: 'D:\\out' }); 1`);
  await sleep(500);
  const saved2 = JSON.parse(await ev(`JSON.stringify(window.__saved[0])`));
  check('保存到电脑：文件夹整个取回，失败的列出来', saved2.paths.join() === '/sdcard/Download/DCIM,/sdcard/Download/bad.bin' && JSON.parse(await toastsNow()).some(x => x.includes('1 个文件保存失败：下载失败：没有权限')), await toastsNow());

  // ---- 文本编辑：小于 512 KB 的文本可以改，保存走上传；文件在手机上被改过时先确认；大文件和二进制不能编辑 ----
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); window.__texts = null; window.__notesVer = ''; (() => { const r = [...document.querySelectorAll('dialog.files .fb-row')].find(r => r.dataset.name === 'edit.txt'); r.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return 1; })()`);
  await sleep(500);
  check('文本预览有“编辑”按钮', (await ev(`(() => { const b = [...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="编辑"]')].pop(); return !!b && !b.hidden; })()`)) === true && (await ev(`[...document.querySelectorAll('dialog.fb-preview pre.fb-pv-text')].pop().textContent`)).includes('line 2 v1'));
  await ev(`[...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="编辑"]')].pop().click(); 1`);
  check('点“编辑”变成可编辑的文本框，出现保存 / 取消', (await ev(`(() => { const ta = [...document.querySelectorAll('dialog.fb-preview textarea.fb-pv-edit')].pop(); return !!ta && document.activeElement === ta && ![...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="保存 (Ctrl+S)"]')].pop().hidden; })()`)) === true);
  // 设备上的文件在打开之后被其他程序改过：服务端按修改时间和大小核对，返回冲突、不覆盖，编辑内容保留
  await ev(`(() => { const ta = [...document.querySelectorAll('dialog.fb-preview textarea.fb-pv-edit')].pop(); ta.value = 'new content'; window.__notesVer = 'v2'; window.__textConflict = true; return 1; })()`);
  await ev(`[...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="保存 (Ctrl+S)"]')].pop().click(); 1`);
  await sleep(500);
  const sent = JSON.parse(await ev(`JSON.stringify(window.__texts && window.__texts[0])`));
  check('保存时带上打开时的修改时间和大小', sent && sent.path === '/sdcard/Download/edit.txt' && sent.text === 'new content' && sent.expect_size === 2048 && sent.expect_mtime > 0, JSON.stringify(sent));
  check('文件在手机上被改过：返回冲突、不覆盖', (await toastsNow()).includes('没有覆盖') && (await ev(`!![...document.querySelectorAll('dialog.fb-preview textarea.fb-pv-edit')].pop()`)) === true, await toastsNow());
  // 文件没变：保存成功（允许清空）
  await ev(`window.__notesVer = ''; window.__textConflict = false; [...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="保存 (Ctrl+S)"]')].pop().click(); 1`);
  await sleep(500);
  check('保存成功后预览显示新内容，退出编辑', (await ev(`[...document.querySelectorAll('dialog.fb-preview pre')].pop().textContent`)) === 'new content' && (await ev(`[...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="编辑"]')].pop().hidden`)) === false && JSON.parse(await toastsNow()).some(x => x.includes('已保存')), await toastsNow());
  await ev(`(() => { [...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="编辑"]')].pop().click(); const ta = [...document.querySelectorAll('dialog.fb-preview textarea.fb-pv-edit')].pop(); ta.value = ''; ta.dispatchEvent(new KeyboardEvent('keydown', { key: 's', ctrlKey: true, bubbles: true })); return 1; })()`);
  await sleep(500);
  check('Ctrl+S 可以把文件清空', (await ev(`window.__texts.length`)) === 3 && (await ev(`window.__texts[2].text`)) === '' && (await ev(`[...document.querySelectorAll('dialog.fb-preview pre')].pop().textContent`)) === '', await ev(`JSON.stringify(window.__texts.slice(-1))`));
  await ev(`document.querySelector('dialog.fb-preview').close(); 1`);
  // 非 UTF-8 文本：只读并提示
  await ev(`(() => { const r = [...document.querySelectorAll('dialog.files .fb-row')].find(r => r.dataset.name === 'gbk.txt'); r.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return 1; })()`);
  for (let i = 0; i < 30; i++) { await sleep(100); if ((await ev(`[...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="仅支持 UTF-8 编辑"]')].pop()`)) === true && (await ev(`[...document.querySelectorAll('dialog.fb-preview pre')].pop().textContent`)).includes('仅支持')) break; }
  await sleep(300);
  check('非 UTF-8 文本只能看不能编辑，并说明原因', (await ev(`!![...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="仅支持 UTF-8 编辑"]')].pop()`)) === true && (await ev(`[...document.querySelectorAll('dialog.fb-preview pre')].pop().textContent`)).includes('仅支持 UTF-8 编辑'), await ev(`[...document.querySelectorAll('dialog.fb-preview pre')].map(p => p.textContent).join('|') + ' ' + document.querySelectorAll('dialog.fb-preview').length`));
  await ev(`document.querySelector('dialog.fb-preview').close(); (() => { const r = [...document.querySelectorAll('dialog.files .fb-row')].find(r => r.dataset.name === 'big.log'); r.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return 1; })()`);
  await sleep(500);
  check('超过 512 KB 的文本不能编辑', (await ev(`[...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="编辑"]')].pop().hidden`)) === true && (await ev(`[...document.querySelectorAll('dialog.fb-preview pre')].pop().textContent`)).includes('只显示前 512 KB'));
  await ev(`document.querySelector('dialog.fb-preview').close(); (() => { const r = [...document.querySelectorAll('dialog.files .fb-row')].find(r => r.dataset.name === 'bin.log'); r.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return 1; })()`);
  await sleep(500);
  check('二进制文件不能编辑', (await ev(`[...document.querySelectorAll('dialog.fb-preview .fb-pv-bar .ib[title="编辑"]')].pop().hidden`)) === true);
  await ev(`document.querySelector('dialog.fb-preview').close(); 1`);

  // ---- 设置：下载保存位置、录屏帧率 ----
  await ev(`settingsDialog('general'); 1`);
  await sleep(300);
  check('设置里有“下载保存位置”和“录屏帧率”', (await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); const sel = [...d.querySelectorAll('.set-r')].filter(r => ['录屏帧率', '下载保存位置'].includes(r.querySelector('.k').textContent)); if (sel.length !== 2) return JSON.stringify([...d.querySelectorAll('.set-r .k')].map(k => k.textContent)) + location.search; return sel.length === 2 && [...sel[1].querySelectorAll('option')].map(o => o.value).join() === 'browser,ask,folder' && [...sel[0].querySelectorAll('option')].map(o => o.value).join() === '15,30,60'; })()`)) === true);
  check('选了“保存到文件夹”时显示文件夹和更改按钮', (await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); const r = [...d.querySelectorAll('.set-r')].find(r => r.querySelector('.k').textContent === '下载保存位置'); const v = r.querySelector('.v.path'); return JSON.stringify([r.querySelector('select').value, v.hidden, v.textContent === localStorage.getItem('db_dl_dir'), !r.querySelector('.ib[title="更改文件夹"]').hidden]); })()`)) === '["folder",false,true,true]', await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); const r = [...d.querySelectorAll('.set-r')].find(r => r.querySelector('.k').textContent === '下载保存位置'); const v = r.querySelector('.v.path'); return JSON.stringify([r.querySelector('select').value, v.hidden, v.textContent, localStorage.getItem('db_dl_dir')]); })()`));
  await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); const s = [...d.querySelectorAll('.set-r')].find(r => r.querySelector('.k').textContent === '录屏帧率').querySelector('select'); s.value = '60'; s.dispatchEvent(new Event('change')); localStorage.setItem('db_dl_mode', 'browser'); d.close(); return 1; })()`);
  check('录屏帧率保存在设置里', (await ev(`localStorage.getItem('db_rec_fps')`)) === '60');

  // ---- 英文界面 ----
  await send('Page.navigate', { url: 'http://127.0.0.1:8889/?s=mview&lang=en' });
  for (let i = 0; i < 40; i++) { if ((await ev(`typeof viewers === 'object' && viewers.size > 0 && typeof FileBrowser === 'function'`)) === true) break; await sleep(250); }
  await sleep(600);
  await ev(`localStorage.setItem('db_files_path_R5CT20ABCDE', '/sdcard'); window.__fb = filesDialog(hosts.get('local'), __DEV.local[0]); 1`);
  await sleep(500);
  await ev(`[...document.querySelectorAll('dialog.files .fb-row.dir')].find(r => r.innerText.includes('DCIM')).click(); 1`);
  await sleep(300);
  await ev(`document.querySelector('dialog.files .fb-head .ib[title="Back"]').click(); 1`);
  await sleep(300);
  check('English: Forward button', (await ev(`document.querySelector('dialog.files .fb-head .ib[title="Forward"]').disabled`)) === false);
  await ev(`document.querySelector('dialog.files .fb-bar .ib[title="Current app"]').click(); 1`);
  await sleep(400);
  check('English: Current app lists folders', (await ev(`[...document.querySelectorAll('.menu button')].map(b => b.textContent).join('/')`)).includes('/sdcard/Android/obb/com.example.game'), await ev(`JSON.stringify([window.__fg, window.__appdirs, [...document.querySelectorAll('.menu button')].map(b => b.textContent), [...document.querySelectorAll('#toasts .toast')].map(e => e.textContent)])`));
  await ev(`[...document.querySelectorAll('.menu button')][0].click(); 1`);
  await sleep(400);
  check('English: jumps to the app folder', (await ev(`document.querySelector('dialog.files .fb-crumbs').innerText.replace(/\\s+/g, '')`)) === 'Storage›Android›data›com.example.game');
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); window.__fb.go('/sdcard/Download'); 1`);
  await sleep(400);
  await ev(`window.__fb.download({ name: 'edit.txt', dir: false, size: 2048, mtime: 1 }); 1`);
  await sleep(500);
  check('English: download toast names the browser Downloads folder', JSON.parse(await toastsNow()).some(x => x.includes("Started downloading edit.txt (the browser's Downloads folder)")), await toastsNow());
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); settingsDialog('general'); 1`);
  await sleep(300);
  check('English: settings rows', (await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); const ks = [...d.querySelectorAll('.set-r .k')].map(k => k.textContent); return ks.includes('Download location') && ks.includes('Recording frame rate') && [...d.querySelector('select[aria-label="Download location"]').options].map(o => o.textContent).join('/') === "Browser's Downloads folder/Ask where to save/Save to a folder"; })()`)) === true);
  await ev(`[...document.querySelectorAll('dialog[open]')].pop().close(); 1`);

  console.log(errs.length ? 'page errors: ' + errs.join(' | ') : 'page errors: none');
  console.log(fails ? `\n${fails} 项失败` : '\n全部通过');
  await tmp.finish(fails ? 1 : 0, () => { ws.close(); srv.close(); });
})().catch(e => { console.error(e); return tmp.finish(1, () => srv.close()); });
