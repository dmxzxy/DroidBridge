#!/usr/bin/env node
// 多人共享投屏回归测试：视频流上的 viewers / busy 消息（观看者标记、正在操作提示条、被拒绝时的提示）、
// wsUrl 里的 vid / who / force，以及侧栏设备行的“别人正在看”标记。
// 用法：node tools/test-viewers.js（需要 Chrome / Edge / Chromium；BROWSER 环境变量可指定路径）
const fs = require('fs');
const path = require('path');
const os = require('os');
process.chdir(path.resolve(__dirname, '..'));
const { spawn } = require('child_process');
const sleep = ms => new Promise(r => setTimeout(r, ms));
let html = fs.readFileSync('web/index.html', 'utf8');
// 模拟数据要放在 <meta charset> 之后、页面脚本之前（放在 <head> 开头会让浏览器按错误编码解析中文）
html = html.replace('<meta charset="utf-8">', () => `<meta charset="utf-8">\n<script>\n${fs.readFileSync('tools/demo/mock.js', 'utf8')}\n</script>`);
html = html.replace('<link rel="stylesheet" href="app.css">', () => `<style>\n${fs.readFileSync('web/app.css', 'utf8')}\n</style>`);
html = html.replace(/<script src="js\/([A-Za-z0-9_-]+)\.js"><\/script>/g, (m, n) => `<script>\n${fs.readFileSync('web/js/' + n + '.js', 'utf8')}\n</script>`);
// 临时页面和浏览器配置目录由 ui-test-tmp 管理：退出时（包括失败、被中断）一定删除，启动时清掉上次遗留的
const tmp = require('./ui-test-tmp');
const srv = require('http').createServer((q, r) => { r.setHeader('content-type', 'text/html; charset=utf-8'); r.end(fs.readFileSync(page)); }).listen(8895);
const browser = process.env.BROWSER || [
  '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
].find(f => fs.existsSync(f));
if (!browser) { console.error('未找到 Chrome / Edge / Chromium，可用 BROWSER 环境变量指定'); process.exit(2); }
const profile = path.join(tmp.dir('db-viewers'), 'profile');
const page = tmp.file('db-viewers-test.html', html);
// 调试端口交给浏览器自己挑空闲的（写在新用户目录的 DevToolsActivePort 里）：固定端口可能被本机别的程序占着，比如 GitLab Runner 的 9345
const p = spawn(browser, ['--headless=new', '--disable-gpu', '--no-sandbox', '--remote-debugging-port=0', '--user-data-dir=' + profile, '--window-size=1440,900', 'about:blank'], { windowsHide: true });
let fails = 0;
const check = (label, ok, detail) => { console.log((ok ? '✓ ' : '✗ ') + label + (detail ? '  ' + detail : '')); if (!ok) fails++; };
(async () => {
  let tabs, dbg = 0;
  for (let i = 0; i < 240; i++) {
    try { dbg = +fs.readFileSync(path.join(profile, 'DevToolsActivePort'), 'utf8').split('\n')[0] || dbg; } catch {}
    try { if (dbg) tabs = await (await fetch(`http://127.0.0.1:${dbg}/json`)).json(); } catch {}
    if (tabs && tabs.some(t => t.type === 'page')) break;
    await sleep(250);
  }
  if (!tabs || !tabs.some(t => t.type === 'page')) { console.error('浏览器没有启动（60 秒内未打开调试端口）'); await tmp.finish(3, () => srv.close()); }
  const ws = new WebSocket(tabs.find(t => t.type === 'page').webSocketDebuggerUrl);
  await new Promise(r => ws.onopen = r);
  let id = 0; const pend = new Map(); const errs = [];
  ws.onmessage = e => { const m = JSON.parse(e.data); if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); } if (m.method === 'Runtime.exceptionThrown') errs.push((m.params.exceptionDetails.exception?.description || m.params.exceptionDetails.text).slice(0, 200)); };
  const send = (method, params = {}) => new Promise(r => { const i = ++id; pend.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const ev = async (x) => { const r = await send('Runtime.evaluate', { expression: x, awaitPromise: true, returnByValue: true }); return r.result.exceptionDetails ? 'EXC ' + (r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text) : r.result.result?.value; };
  /** 把一个后端消息交给第一个 Viewer，等同 WebSocket 收到一条文本消息 */
  const feed = (msg) => ev(`(() => { const v = [...viewers.values()][0]; v.onmessage = null; v.onText(${JSON.stringify(msg)}); return 1; })()`);
  const badge = () => ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify({ hidden: v.eyeEl.hidden, n: v.eyeNum.textContent, title: v.eyeEl.title }); })()`);
  const bar = () => ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify({ hidden: v.ctlBar.hidden, text: v.ctlBar.textContent }); })()`);
  const toasts = () => ev(`JSON.stringify([...document.querySelectorAll('#toasts .toast')].map(e => e.textContent))`);

  await send('Runtime.enable');
  await send('Page.navigate', { url: 'http://127.0.0.1:8895/?s=mview&lang=zh' });
  await sleep(500);
  for (let i = 0; i < 40; i++) { if ((await ev(`typeof viewers === 'object' && viewers.size > 0 && [...viewers.values()][0].gotFrame`)) === true) break; await sleep(250); }
  await sleep(400);

  // 1. wsUrl 带上 vid / who / force（force 只用于一次连接）
  const url1 = JSON.parse(await ev(`(() => { const v = [...viewers.values()][0]; v.vid = 'abc123def456'; v.forceNext = true; const u = new URL(v.wsUrl()); const again = new URL(v.wsUrl()); return JSON.stringify({ vid: u.searchParams.get('vid'), who: u.searchParams.get('who'), force: u.searchParams.get('force'), force2: again.searchParams.get('force'), vidLen: v.vid.length }); })()`));
  check('wsUrl 带 vid', url1.vid === 'abc123def456' && url1.vidLen === 12, JSON.stringify(url1));
  check('wsUrl 带 who（非空）', typeof url1.who === 'string' && url1.who.length > 0 && url1.who !== 'null', url1.who);
  check('forceNext 只用一次（force=1 然后 0）', url1.force === '1' && url1.force2 === '0', JSON.stringify([url1.force, url1.force2]));

  // 2. 演示数据里的 viewers 消息：眼睛 + 人数、正在操作提示条
  let b = JSON.parse(await badge());
  check('观看者标记显示人数', b.hidden === false && b.n === '2', JSON.stringify(b));
  check('悬停提示只列别人', !b.title.includes('Studio-PC') && b.title.includes('小王'), b.title);
  let c = JSON.parse(await bar());
  check('别人操作时显示提示条', c.hidden === false && c.text.includes('小王'), JSON.stringify(c));

  // 3. 控制者是自己 / AI 时不显示提示条
  await feed({ type: 'viewers', you: 'abc123def456', list: [{ id: 'abc123def456', name: '我' }, { id: 'v9', name: '小林' }], controller: 'abc123def456', controller_name: '我' });
  c = JSON.parse(await bar());
  check('自己操作时不显示提示条', c.hidden === true, JSON.stringify(c));
  await feed({ type: 'viewers', you: 'abc123def456', list: [{ id: 'abc123def456', name: '我' }, { id: 'v9', name: '小林' }], controller: 'ai', controller_name: 'AI' });
  c = JSON.parse(await bar());
  check('AI 操作时不显示提示条', c.hidden === true, JSON.stringify(c));
  b = JSON.parse(await badge());
  check('人数变成 2（小林加入）', b.hidden === false && b.n === '2' && b.title.includes('小林'), JSON.stringify(b));

  // 4. 只剩自己时隐藏标记
  await feed({ type: 'viewers', you: 'abc123def456', list: [{ id: 'abc123def456', name: '我' }], controller: null, controller_name: null });
  b = JSON.parse(await badge());
  c = JSON.parse(await bar());
  check('只有自己时隐藏观看者标记', b.hidden === true, JSON.stringify(b));
  check('没有控制者时隐藏提示条', c.hidden === true, JSON.stringify(c));

  // 5. busy：提示“正在操作，请稍候”，同一 Viewer 3 秒内只提示一次
  await ev(`document.querySelector('#toasts').replaceChildren(); [...viewers.values()][0].busyAt = 0; 1`);
  await feed({ type: 'busy', by: '小王' });
  await sleep(150);
  let ts = JSON.parse(await toasts());
  check('被拒绝时提示「小王」正在操作', ts.length === 1 && ts[0].includes('小王'), JSON.stringify(ts));
  await feed({ type: 'busy', by: '小王' });
  await sleep(150);
  ts = JSON.parse(await toasts());
  check('3 秒内不重复提示', ts.length === 1, JSON.stringify(ts));
  await ev(`[...viewers.values()][0].busyAt = 0; 1`);
  await feed({ type: 'busy', by: '小林' });
  await sleep(150);
  ts = JSON.parse(await toasts());
  check('间隔足够后再次提示', ts.length === 2 && ts.some(x => x.includes('小林')), JSON.stringify(ts));

  // 5b. notice：服务端发来的简短提示（例如设备的控制通道还在启动时点了画面）也用提示条显示
  await ev(`document.querySelector('#toasts').replaceChildren(); 1`);
  await feed({ type: 'notice', msg: '控制通道正在启动，请稍候再试' });
  await sleep(150);
  ts = JSON.parse(await toasts());
  check('服务端的提示显示出来', ts.length === 1 && ts[0].includes('控制通道正在启动'), JSON.stringify(ts));

  // 5c. 画面被系统隐藏（密码、支付等安全窗口）：画面连续全黑时才问后端设备状态；是安全窗口 / 锁屏时提示，画面恢复或状态不符时不提示
  const secure = () => ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify({ hidden: v.secureEl.hidden, text: v.secureEl.textContent, black: v.blackFrames }); })()`);
  const paintScreen = (black) => ev(`(() => { const v = [...viewers.values()][0]; const g = v.canvas.getContext('2d'); g.fillStyle = '${black ? '#000' : '#234'}'; g.fillRect(0, 0, v.canvas.width, v.canvas.height); v.ws.sent = []; v.secureAt = 0; v.blackFrames = 0; 1; })()`);
  const track = (n) => ev(`(() => { const v = [...viewers.values()][0]; v.ws.sent = []; for (let i = 0; i < ${n}; i++) v.trackBlack(); return v.ws.sent.filter(s => s.includes('"secure"')).length; })()`);
  // 画面正常：不问
  await paintScreen(false);
  check('画面正常时不查询设备状态', (await track(40)) === 0 && JSON.parse(await secure()).hidden === true);
  // 全黑但帧数不够：不问
  await paintScreen(true);
  check('全黑帧数不够时不查询', (await track(11)) === 0);
  // 全黑 12 帧：问一次；回复“安全窗口”→ 提示（中英文都要能显示）
  check('全黑 12 帧后查询一次设备状态', (await track(1)) === 1);
  await feed({ type: 'secure', state: 'secure' });
  let sc = JSON.parse(await secure());
  check('安全窗口：显示提示（画面被系统隐藏，不是故障）', sc.hidden === false && sc.text.includes('不是故障') && sc.text.includes('回车'), JSON.stringify(sc));
  check('安全窗口提示不挡操作', (await ev(`getComputedStyle([...viewers.values()][0].secureEl).pointerEvents`)) === 'none');
  // 锁屏密码界面：另一种文案
  await feed({ type: 'secure', state: 'locked' });
  sc = JSON.parse(await secure());
  check('锁屏密码界面：显示解锁后恢复的提示', sc.hidden === false && sc.text.includes('解锁后'), JSON.stringify(sc));
  // 设备亮屏、前台不是安全窗口（深色界面 / 黑色画面）：不提示
  for (const s of ['awake', 'off', 'unknown']) {
    await feed({ type: 'secure', state: s });
    sc = JSON.parse(await secure());
    if (sc.hidden !== true) break;
  }
  check('不是安全窗口（亮屏 / 熄屏 / 未知）时不提示', sc.hidden === true, JSON.stringify(sc));
  // 2 秒内不重复问；间隔到了再问
  check('2 秒内不重复查询', (await track(30)) === 0);
  await ev(`[...viewers.values()][0].secureAt -= 3000; 1`);
  check('间隔到了再问', (await track(1)) === 1);
  // 画面恢复：提示立刻消失
  await feed({ type: 'secure', state: 'secure' });
  await paintScreen(false);
  await track(1);
  sc = JSON.parse(await secure());
  check('画面恢复后提示消失，不再查询', sc.hidden === true && sc.black === 0, JSON.stringify(sc));
  // 回复来得晚（画面已经恢复）：不显示
  await paintScreen(true); await track(12);
  await paintScreen(false); await track(1);
  await feed({ type: 'secure', state: 'secure' });
  check('迟到的回复不会弹出提示', JSON.parse(await secure()).hidden === true);
  // 英文界面：文案是英文
  const enText = await ev(`(() => { const zh = LANG; LANG = 'en'; try { const v = [...viewers.values()][0]; v.blackFrames = 20; v.onText({ type: 'secure', state: 'secure' }); return v.secureEl.textContent; } finally { LANG = zh; } })()`);
  check('英文界面显示英文提示', /not a fault/.test(enText) && !/[\u4e00-\u9fff]/.test(enText), enText);
  await ev(`[...viewers.values()][0].blackFrames = 0; [...viewers.values()][0].hideSecure(); 1`);

  // 6. 设置“截屏后复制到剪贴板”：关着时只保存；开着时保存后自动复制（本机走 /api/media/copy），提示文字不同
  const shot = async () => {
    await ev(`document.querySelector('#toasts').replaceChildren(); [...viewers.values()][0].screenshot(); 1`);
    for (let i = 0; i < 20 && !(await ev(`document.querySelector('#toasts .toast')`)); i++) await sleep(150);
    await sleep(300);
    return JSON.stringify([JSON.parse(await toasts()), JSON.parse(await ev(`JSON.stringify(window.__copies || [])`))]);
  };
  await ev(`pref.set('shotcopy', '0'); 1`);
  let s = JSON.parse(await shot());
  check('截屏（设置关闭）：只保存到相册', s[0].length === 1 && s[0][0].includes('已保存到相册') && s[1].length === 0, JSON.stringify(s));
  await ev(`pref.set('shotcopy', '1'); 1`);
  s = JSON.parse(await shot());
  check('截屏（设置打开）：保存后自动复制到剪贴板', s[0].length === 1 && s[0][0].includes('已截图并复制到剪贴板') && s[1].length === 1 && s[1][0].startsWith('Shot_'), JSON.stringify(s));
  check('设置页里有“截屏后复制到剪贴板”开关', (await ev(`(() => { settingsDialog(); const i = [...document.querySelectorAll('.set-r')].find(r => r.textContent.includes('截屏后复制到剪贴板'))?.querySelector('input'); const on = !!i && i.checked && !i.disabled; document.querySelector('dialog.settings').close(); return on; })()`)) === true);
  await ev(`pref.set('shotcopy', '0'); 1`);
  // 关掉设置后浏览器会把焦点还回原处，这一步是延后的；等它做完再点画面，否则会把刚拿到的焦点抢回去
  await sleep(400);

  // 6b. 快捷键：投屏有焦点时 Ctrl+Shift+S 截屏（按键不发给手机）；设置里点一下按键再按组合键即可改
  const key = async (k, code, vk, mods) => {
    await send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key: k, code, windowsVirtualKeyCode: vk, modifiers: mods });
    await send('Input.dispatchKeyEvent', { type: 'keyUp', key: k, code, windowsVirtualKeyCode: vk, modifiers: mods });
  };
  await ev(`[...viewers.values()][0].ws.sent = []; 1`);
  const box = JSON.parse(await ev(`JSON.stringify((() => { const r = [...viewers.values()][0].canvas.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })())`));
  await send('Input.dispatchMouseEvent', { type: 'mousePressed', x: box.x, y: box.y, button: 'left', clickCount: 1 });
  await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: box.x, y: box.y, button: 'left', clickCount: 1 });
  // 点完画面等焦点落到投屏的隐藏输入区再按键（CI 上点击生效有快有慢）；截屏结果也等到为止
  const focused = async () => ev(`document.activeElement === [...viewers.values()][0].ime`);
  const waitFocus = async () => { for (let i = 0; i < 40 && (await focused()) !== true; i++) await sleep(100); return (await ev(`document.activeElement && (document.activeElement.tagName + '.' + document.activeElement.className)`)) === 'TEXTAREA.ime'; };
  const active = () => ev(`String(document.activeElement && (document.activeElement.tagName + '.' + document.activeElement.className))`);
  const f1 = await waitFocus();
  const shotsBefore = await ev(`window.__shots || 0`);
  await key('S', 'KeyS', 83, 10);
  let hk;
  for (let i = 0; i < 30; i++) { await sleep(100); hk = JSON.parse(await ev(`JSON.stringify({ shots: (window.__shots || 0) - ${shotsBefore}, sent: [...viewers.values()][0].ws.sent.filter(s => !String(s).includes('"touch"')).length })`)); if (hk.shots) break; }
  check('Ctrl+Shift+S 截屏，按键不发给手机', f1 && hk.shots === 1 && hk.sent === 0, JSON.stringify({ focused: f1, active: f1 ? undefined : await active(), ...hk }));
  const hkOpen = JSON.parse(await ev(`(() => { settingsDialog('hotkeys'); const rows = [...document.querySelectorAll('.set-page .set-r')]; rows.find(r => r.textContent.includes('下拉通知栏')).querySelector('.keys').click(); return JSON.stringify({ rows: rows.length, want: HOTKEYS.length, rec: (document.querySelector('.keys.rec') || {}).textContent || '' }); })()`));
  check('设置 → 快捷键：每个操作一行，点按键进入记录', hkOpen.rows === hkOpen.want && hkOpen.rows >= 15 && hkOpen.rec.includes('按下组合键'), JSON.stringify(hkOpen));
  await key('K', 'KeyK', 75, 10);
  await sleep(150);
  const hkSaved = JSON.parse(await ev(`JSON.stringify({ pref: JSON.parse(pref.get('hotkeys', '{}')), caps: [...[...document.querySelectorAll('.set-page .set-r')].find(r => r.textContent.includes('下拉通知栏')).querySelector('.keys').querySelectorAll('kbd')].map(k => k.textContent).join('+'), rec: !!document.querySelector('.keys.rec') })`));
  check('按下 Ctrl+Shift+K 记录到「下拉通知栏」', hkSaved.pref.notif === 'ctrl+shift+k' && hkSaved.caps === 'Ctrl+Shift+K' && !hkSaved.rec, JSON.stringify(hkSaved));
  await ev(`document.querySelector('dialog.settings').close(); [...viewers.values()][0].ws.sent = []; 1`);
  const f2 = await waitFocus();
  await key('K', 'KeyK', 75, 10);
  await sleep(150);
  check('投屏里按 Ctrl+Shift+K 发出下拉通知栏', f2 && (await ev(`[...viewers.values()][0].ws.sent.some(s => s.includes('"notif"'))`)) === true, 'focused: ' + f2 + (f2 ? '' : ' active: ' + await active()));
  await ev(`pref.set('hotkeys', '{}'); 1`);

  // 6c. 日志面板：打开就有这台设备之前的日志；滚上去接着取更早的；过滤交给服务端；滚上去时新日志不跳动
  // 无头标签页的 document.hidden 可能自己变，这里先固定成“可见”，测完还原
  const logChecks = JSON.parse(await ev(`(async () => {
    const own = !!Object.getOwnPropertyDescriptor(document, 'hidden');
    if (!own) Object.defineProperty(document, 'hidden', { configurable: true, get: () => false });
    const v = [...viewers.values()][0];
    v.toggleLog(true);
    for (let i = 0; i < 60 && !(v.log && v.log.rows.length); i++) await new Promise(r => setTimeout(r, 50));
    const L = v.log;
    const init = { rows: L.rows.length, dom: L.list.querySelectorAll('.ll').length, top: L.top, end: L.end, firstSeq: L.rows[0].seq, first: L.rows[0].raw, last: L.rows.at(-1).raw,
      tag: (L.list.querySelector('.ll .ltag') || {}).textContent || '', dup: /Unity\s+Unity/.test(L.list.querySelector('.ll').textContent) };
    // 滚到顶部：自动往前取一段，并保持正在看的位置
    L.list.scrollTop = 0; L.list.dispatchEvent(new Event('scroll'));
    for (let i = 0; i < 60 && L.rows.length === init.rows; i++) await new Promise(r => setTimeout(r, 50));
    const up = { rows: L.rows.length, oldest: L.rows[0].seq };
    // 滚上去以后来新日志：不画、不跳，出现“跳到最新”
    L.list.scrollTop = 0; L.list.dispatchEvent(new Event('scroll'));
    const before = L.list.querySelectorAll('.ll').length;
    L.add({ g: L.gen, l: ['11-07 11:00:09.000  5123  5140 E Unity   : while-scrolled'], q: [L.rows.at(-1).seq + 1] });
    await new Promise(r => setTimeout(r, 250));
    const scrolled = { rows: L.list.querySelectorAll('.ll').length, stale: L.stale, jump: !L.jump.hidden };
    // 点“跳到最新”：回到最新并停在底部
    L.jump.click();
    for (let i = 0; i < 60 && L.jump.hidden !== true; i++) await new Promise(r => setTimeout(r, 50));
    const jumped = { follow: L.follow, stale: L.stale, tail: L.list.scrollTop + L.list.clientHeight >= L.list.scrollHeight - 24, last: (L.list.lastChild || {}).textContent || '' };
    // 过滤在服务端：关键字排除后，剩下的行都不含它；点 Tag 只看它
    L.qInput.value = '-Unity'; L.qInput.dispatchEvent(new Event('input'));
    await new Promise(r => setTimeout(r, 600));
    const neg = { rows: L.rows.length, bad: L.rows.filter(e => /unity/i.test(e.raw)).length };
    L.qInput.value = 'tag:audiotrack'; L.qInput.dispatchEvent(new Event('input'));
    await new Promise(r => setTimeout(r, 600));
    const tagOnly = [...new Set(L.rows.map(e => e.tag))];
    L.qInput.value = ''; L.qInput.dispatchEvent(new Event('input'));
    await new Promise(r => setTimeout(r, 400));
    if (!own) delete document.hidden;
    return JSON.stringify({ init, up, before, scrolled, jumped, neg, tagOnly });
  })()`));
  check('日志：打开就显示这台设备之前的日志（最新一页，不全是从打开之后开始的）', logChecks.init.rows >= 500 && logChecks.init.dom === logChecks.init.rows && logChecks.init.top === false && logChecks.init.end === true && logChecks.init.first !== logChecks.init.last, JSON.stringify({ rows: logChecks.init.rows, top: logChecks.init.top, end: logChecks.init.end }));
  check('日志：Tag 单独一列，正文不再重复 Tag', logChecks.init.tag.length > 1 && logChecks.init.dup === false, JSON.stringify({ tag: logChecks.init.tag, dup: logChecks.init.dup }));
  check('日志：滚到顶部自动加载更早的日志', logChecks.up.rows > logChecks.init.rows && logChecks.up.oldest < logChecks.init.firstSeq, JSON.stringify(logChecks.up));
  check('日志：滚上去后新日志不动 DOM、不跳动，出现“跳到最新”', logChecks.scrolled.rows === logChecks.before && logChecks.scrolled.stale === true && logChecks.scrolled.jump === true, JSON.stringify(logChecks.scrolled));
  check('日志：点“跳到最新”回到最新并停在底部', logChecks.jumped.follow === true && logChecks.jumped.stale === false && logChecks.jumped.tail === true, JSON.stringify(logChecks.jumped));
  check('日志：排除关键字在服务端完成', logChecks.neg.rows > 0 && logChecks.neg.bad === 0, JSON.stringify(logChecks.neg));
  check('日志：tag:xxx 只看这个 Tag', logChecks.tagOnly.length === 1 && logChecks.tagOnly[0] === 'AudioTrack', JSON.stringify(logChecks.tagOnly));

  // 6d. 指针移动：同一帧内只留最后一个位置，抬起前先把它发出去
  const pm = JSON.parse(await ev(`(async () => {
    const v = [...viewers.values()][0], c = v.canvas, r = c.getBoundingClientRect();
    v.pointers.set(9, true); v.ws.sent = [];
    for (let i = 0; i < 6; i++) c.dispatchEvent(new PointerEvent('pointermove', { pointerId: 9, pointerType: 'touch', bubbles: true, cancelable: true, clientX: r.left + 20 + i * 5, clientY: r.top + 40, pressure: 1 }));
    const immediate = v.ws.sent.map(s => JSON.parse(s)).filter(m => m.t === 'touch').length;
    c.dispatchEvent(new PointerEvent('pointerup', { pointerId: 9, pointerType: 'touch', bubbles: true, cancelable: true, clientX: r.left + 60, clientY: r.top + 40 }));
    await new Promise(r => setTimeout(r, 60));
    const all = v.ws.sent.map(s => JSON.parse(s)).filter(m => m.t === 'touch');
    const want = Math.round(45 / r.width * v.vw);
    v.pointers.delete(9);
    return JSON.stringify({ immediate, moves: all.filter(m => m.action === 2).length, x: (all.find(m => m.action === 2) || {}).x, want, order: all.map(m => m.action) });
  })()`));
  check('指针：连发 6 次移动先攒着，抬起前只补发最后一个位置', pm.immediate === 0 && pm.moves === 1 && pm.x === pm.want && String(pm.order) === '2,1', JSON.stringify(pm));

  // 7. 侧栏视图切换（默认纯设备平铺，可一键切到按电脑分组）+ 连着这台电脑的其他人
  const flatState = JSON.parse(await ev(`(() => {
    const ppl = document.querySelector('.side-bar .ppl');
    return JSON.stringify({
      hosts: document.querySelectorAll('#lists .host').length,
      devs: document.querySelectorAll('#lists .dev').length,
      tags: [...document.querySelectorAll('#lists .dev .host-tag')].map(e => e.textContent),
      foot: document.querySelector('#sideFoot').children.length,
      n: ppl ? ppl.textContent.trim() : '',
      title: ppl ? ppl.title : '',
    });
  })()`));
  check('默认平铺模式：无电脑分组头且隐藏添加远程电脑', flatState.hosts === 0 && flatState.devs >= 1 && flatState.foot === 0, flatState);
  check('平铺模式：顶部显示本机连着的其他人数（不含自己）', flatState.n === '2', flatState);
  check('平铺模式：悬停提示：名字 · 在看的设备', flatState.title === ['Lab-Mac · SM S9180', 'OPD2407 上的浏览器'].join(String.fromCharCode(10)), flatState);
  await ev(`setSideView('hosts'); 1`);
  const ppl = await ev(`(() => { const b = document.querySelector('.host.local .ppl'); return b ? JSON.stringify({ n: b.textContent.trim(), title: b.title }) : ''; })()`);
  const pp = ppl ? JSON.parse(ppl) : null;
  check('电脑分组模式：本机标题行显示连着的其他人数（不含自己）', pp && pp.n === '2', ppl);
  check('电脑分组模式：悬停提示：名字 · 在看的设备', pp && pp.title === ['Lab-Mac · SM S9180', 'OPD2407 上的浏览器'].join(String.fromCharCode(10)), ppl);
  check('只有自己连着的远程电脑不显示标记', (await ev(`[...document.querySelectorAll('.host:not(.local) .ppl')].length`)) === 0);
  await ev(`setSideView('devices'); 1`);

  // 8. 鸿蒙设备拖入 APK：安装要操作手机界面，过程中显示进行到哪一步（传输 → 打开 → 安装），安装接口带上进度编号；
  //    出错时原因里已经写了接下来该怎么做，原样显示
  const harmonyInstall = (ok) => ev(`(async () => {
    const of = window.fetch, seen = [], texts = [];
    const t0 = Date.now();
    window.fetch = async (url, opts) => {
      const json = (b, status = 200) => new Response(JSON.stringify(b), { status, headers: { 'content-type': 'application/json' } });
      if (String(url).includes('/api/harmony/install') && opts && opts.method === 'POST') {
        seen.push(String(url));
        return json({ job: 'job-1' });
      }
      if (String(url).includes('/api/harmony/install/')) {
        seen.push(String(url));
        return json({ state: Date.now() - t0 < 400 ? 'pushing' : Date.now() - t0 < 2000 ? 'opening' : 'installing' });
      }
      if (String(url).includes('/api/push')) {
        seen.push(String(url));
        await new Promise(r => setTimeout(r, ${ok ? 3200 : 900}));
        return ${ok ? "json({ ok: true, msg: '已安装 demo.apk' })" : "json({ error: '在“文件”应用里点击没有反应，手机可能已锁定，请解锁后再试。' }, 500)"};
      }
      return of(url, opts);
    };
    const v = { harmony: true, host: { id: '' }, dev: { serial: 'HOS1' }, dropEl: document.createElement('div'), dropTxt: document.createElement('span'), dropIco: document.createElement('span') };
    v.dropShow = Viewer.prototype.dropShow; v.dropDir = Viewer.prototype.dropDir;
    const tick = setInterval(() => { if (texts[texts.length - 1] !== v.dropTxt.textContent) texts.push(v.dropTxt.textContent); }, 40);
    await Viewer.prototype.sendFiles.call(v, [new File(['apk'], 'demo.apk')]);
    await new Promise(r => setTimeout(r, 900));
    clearInterval(tick); window.fetch = of;
    return JSON.stringify({ texts, state: v.dropEl.className, job: seen.find(u => u.includes('/api/push')).includes('job=j') });
  })()`);
  // 设备所在的电脑版本太旧、登记不了安装：照常安装，只是不显示进行到哪一步
  const plain = await ev(`(async () => {
    const of = window.fetch; const texts = [];
    window.fetch = async (url, opts) => {
      if (String(url).includes('/api/harmony/install')) throw new Error('HTTP 404');
      if (String(url).includes('/api/push')) { await new Promise(r => setTimeout(r, 300)); return new Response(JSON.stringify({ ok: true, msg: '已安装 demo.apk' }), { status: 200, headers: { 'content-type': 'application/json' } }); }
      return of(url, opts);
    };
    const v = { harmony: true, host: { id: '' }, dev: { serial: 'HOS1' }, dropEl: document.createElement('div'), dropTxt: document.createElement('span'), dropIco: document.createElement('span') };
    v.dropShow = Viewer.prototype.dropShow; v.dropDir = Viewer.prototype.dropDir;
    await Viewer.prototype.sendFiles.call(v, [new File(['apk'], 'demo.apk')]);
    window.fetch = of;
    return JSON.stringify([v.dropTxt.textContent, v.dropEl.className]);
  })()`);
  const plainR = JSON.parse(plain);
  check('鸿蒙安装：登记不了时照常安装，不显示进度', plainR[0] === '已安装 demo.apk' && plainR[1].includes('ok'), plain);

  const hok = JSON.parse(await harmonyInstall(true));
  const stageText = re => hok.texts.some(x => re.test(x));
  check('鸿蒙安装：过程中显示“正在打开”“正在安装”', stageText(/^(正在打开|Opening) demo\.apk/) && stageText(/^(正在安装|Installing) demo\.apk/), JSON.stringify(hok));
  check('鸿蒙安装：装完显示结果，安装接口带上了进度编号', hok.texts[hok.texts.length - 1] === '已安装 demo.apk' && hok.state.includes('ok') && hok.job === true, JSON.stringify(hok));
  const hbad = JSON.parse(await harmonyInstall(false));
  check('鸿蒙安装出错：原样显示原因和下一步', /可能已锁定|may be locked/.test(hbad.texts[hbad.texts.length - 1]) && hbad.state.includes('bad'), JSON.stringify(hbad));

  const q = (expr) => ev(`(() => { const v = [...viewers.values()][0]; ${expr} })()`);
  const loadPage = async (query) => {
    await send('Page.navigate', { url: 'http://127.0.0.1:8895/?s=mview&' + query });
    await sleep(500);
    for (let i = 0; i < 40; i++) { if ((await ev(`typeof viewers === 'object' && viewers.size > 0 && [...viewers.values()][0].gotFrame && [...hosts.values()].every(h => h.devq !== undefined)`)) === true) break; await sleep(250); }
  };
   // M. 录屏：暂停 / 继续（暂停的时间不计入时长），录屏帧率来自设置；拖到画面上的文件传到文件面板的当前目录
  await ev(`(() => { window.__recStates = []; window.MediaRecorder = class { constructor() { this.state = 'inactive'; } start() { this.state = 'recording'; window.__recStates.push('start'); } pause() { this.state = 'paused'; window.__recStates.push('pause'); } resume() { this.state = 'recording'; window.__recStates.push('resume'); } stop() { this.state = 'inactive'; setTimeout(() => this.onstop && this.onstop(), 0); } }; MediaRecorder.isTypeSupported = () => true; const v = [...viewers.values()][0]; const o = v.canvas.captureStream.bind(v.canvas); v.canvas.captureStream = (fps) => { window.__csFps = fps; return o(fps); }; return 1; })()`);
  await ev(`[...viewers.values()][0].startRecord(); 1`);
  await sleep(300);
  const rec0 = JSON.parse(await ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify([v.recording, v.recPauseBtn.hidden, v.recPauseBtn.title, v.recBtn.title, window.__csFps, localStorage.getItem('db_rec_fps')]); })()`));
  check('开始录屏：出现暂停按钮，默认 30 帧', JSON.stringify(rec0) === JSON.stringify([true, false, '暂停录屏', '停止录屏', 30, null]), JSON.stringify(rec0));
  await ev(`[...viewers.values()][0].toggleRecPause(); 1`);
  const rec1 = JSON.parse(await ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify([v.recPaused, v.recorder.state, v.recEl.classList.contains('paused'), v.recPauseBtn.title, [...document.querySelectorAll('#toasts .toast')].map(e => e.textContent).pop()]); })()`));
  check('暂停录屏', JSON.stringify(rec1) === JSON.stringify([true, 'paused', true, '继续录屏', '已暂停录屏']), JSON.stringify(rec1));
  await ev(`[...viewers.values()][0].toggleRecPause(); 1`);
  const rec2 = JSON.parse(await ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify([v.recPaused, v.recorder.state, v.recEl.classList.contains('paused'), v.recPauseBtn.title, [...document.querySelectorAll('#toasts .toast')].map(e => e.textContent).pop()]); })()`));
  check('继续录屏', JSON.stringify(rec2) === JSON.stringify([false, 'recording', false, '暂停录屏', '继续录屏']), JSON.stringify(rec2));
  await ev(`[...viewers.values()][0].stopRecord(); 1`);
  for (let i = 0; i < 20 && (await ev(`[...viewers.values()][0].recFinishing`)); i++) await sleep(100);
  check('停止录屏后暂停按钮隐藏', (await ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify([v.recording, v.recPauseBtn.hidden, window.__recFinish]); })()`)) === '[false,true,1]');
  await ev(`localStorage.setItem('db_rec_fps', '60'); [...viewers.values()][0].startRecord(); 1`);
  await sleep(200);
  check('设置里的录屏帧率生效', (await ev(`window.__csFps`)) === 60);
  await ev(`[...viewers.values()][0].stopRecord(); localStorage.removeItem('db_rec_fps'); 1`);
  // 拖到画面上的文件：文件面板打开过就传到它当前的目录，否则是下载目录；鸿蒙设备只有“文档”目录
  const dv = () => ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify([v.dropDir(), v.dropHint()]); })()`);
  check('没有打开文件面板：传到下载目录', (await dv()) === JSON.stringify(['/sdcard/Download', '松开以安装 APK 或传到 /sdcard/Download']), await dv());
  await ev(`[...viewers.values()][0].toggleFiles(true); 1`);
  await sleep(400);
  await ev(`[...viewers.values()][0].files.go('/sdcard/DCIM'); 1`);
  await sleep(400);
  check('文件面板打开过：传到面板当前的目录', (await dv()) === JSON.stringify(['/sdcard/DCIM', '松开以安装 APK 或传到 /sdcard/DCIM']), await dv());
  await ev(`window.__pushed = null; [...viewers.values()][0].sendFiles([{ name: 'a.txt' }]); 1`);
  await sleep(400);
  check('上传请求带上了目标目录', (await ev(`JSON.stringify(window.__pushed)`)) === JSON.stringify([{ name: 'a.txt', dir: '/sdcard/DCIM' }]), await ev(`JSON.stringify(window.__pushed)`));
  await ev(`[...viewers.values()][0].toggleFiles(false); [...viewers.values()][0].harmony = true; 1`);
  check('鸿蒙设备：只传到“文档”，提示里不带目录', (await dv()) === JSON.stringify(['', '松开以安装 APK / HAP 或传到手机']), await dv());
  await ev(`[...viewers.values()][0].harmony = false; 1`);
  // 手机剪贴板同步到电脑：默认不提示；设置里开了“剪贴板同步时提示”才提示
  const clipToasts = () => ev(`JSON.stringify([...document.querySelectorAll('#toasts .toast')].map(e => e.textContent))`);
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); localStorage.removeItem('db_clipnote'); [...viewers.values()][0].onText({ type: 'clipboard', text: 'from phone' }); 1`);
  await sleep(300);
  check('剪贴板同步：默认不弹提示', (await clipToasts()) === '[]', await clipToasts());
  await ev(`Object.defineProperty(navigator, 'clipboard', { value: { writeText: async () => {} }, configurable: true }); localStorage.setItem('db_clipnote', '1'); [...viewers.values()][0].onText({ type: 'clipboard', text: 'from phone' }); 1`);
  await sleep(300);
  check('剪贴板同步：设置打开后提示', (await clipToasts()) === '["已同步手机剪贴板"]', await clipToasts());
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); localStorage.removeItem('db_clipnote'); settingsDialog('general'); 1`);
  await sleep(300);
  check('设置里有默认关闭的“剪贴板同步时提示”', (await ev(`(() => { const d = [...document.querySelectorAll('dialog[open]')].pop(); const r = [...d.querySelectorAll('.set-r')].find(r => r.querySelector('.k') && r.querySelector('.k').textContent === '剪贴板同步时提示'); return !!r && !r.querySelector('input').checked; })()`)) === true);
  await ev(`[...document.querySelectorAll('dialog[open]')].pop().close(); 1`);
  // 英文
  await loadPage('lang=en');
  await ev(`(() => { window.MediaRecorder = class { constructor() { this.state = 'inactive'; } start() { this.state = 'recording'; } pause() { this.state = 'paused'; } resume() { this.state = 'recording'; } stop() { this.state = 'inactive'; setTimeout(() => this.onstop && this.onstop(), 0); } }; MediaRecorder.isTypeSupported = () => true; return 1; })()`);
  await ev(`[...viewers.values()][0].startRecord(); 1`);
  await sleep(300);
  await ev(`[...viewers.values()][0].toggleRecPause(); 1`);
  await sleep(200);
  const enRec = JSON.parse(await ev(`(() => { const v = [...viewers.values()][0]; return JSON.stringify([v.recPauseBtn.title, v.recBtn.title, v.dropHint()]); })()`));
  check('English: recording and drop hint', JSON.stringify(enRec) === JSON.stringify(["Resume recording", "Stop recording", "Release to install the APK or copy to /sdcard/Download"]), JSON.stringify(enRec));
  await ev(`document.querySelectorAll('#toasts .toast').forEach(e => e.remove()); [...viewers.values()][0].onText({ type: 'clipboard', text: 'x' }); 1`);
  await sleep(300);
  check('English: clipboard sync is silent by default', (await ev(`document.querySelectorAll('#toasts .toast').length`)) === 0);
  await ev(`Object.defineProperty(navigator, 'clipboard', { value: { writeText: async () => {} }, configurable: true }); localStorage.setItem('db_clipnote', '1'); [...viewers.values()][0].onText({ type: 'clipboard', text: 'x' }); 1`);
  await sleep(300);
  check('English: sync notice when enabled', (await ev(`document.querySelector('#toasts .toast') && document.querySelector('#toasts .toast').textContent`)) === 'Device clipboard copied');
  await ev(`localStorage.removeItem('db_clipnote'); 1`);
  await ev(`[...viewers.values()][0].toggleRecPause(); [...viewers.values()][0].stopRecord(); 1`);
  await sleep(300);
  await loadPage('lang=zh');

  // N. 每台设备的画面设置：存在服务端（设备所在的电脑），单独设置覆盖全局默认，清除后回到默认；
  //    菜单显示当前生效值和来源；中继上限；鸿蒙不显示分辨率；没有权限 / 旧版本时退回为只存在浏览器里；迁移旧的本地设置
  const params = () => q(`const u = new URL(v.wsUrl()); return JSON.stringify({ size: u.searchParams.get('max_size'), rate: u.searchParams.get('bit_rate'), fps: u.searchParams.get('max_fps') });`);
  const saveDialog = async (useDefault, values) => {
    await q(`v.root.querySelector('.vhead .vqual').click(); 1`); await sleep(200);
    await ev(`(() => { const d = [...document.querySelectorAll('dialog')].pop(); if (${useDefault} !== d.querySelector('.check input').checked) d.querySelector('.check input').click(); const s = d.querySelectorAll('select'); ${values || ''} d.querySelector('button[type=submit]').click(); return 1; })()`);
    await sleep(400);
  };
  await loadPage('lang=zh');
  const globals = JSON.parse(await params());
  check('默认使用全局设置', globals.rate === '8000000' && globals.fps === '60', JSON.stringify(globals));
  const btn0 = JSON.parse(await q(`const b = v.root.querySelector('.vhead .vqual'); return JSON.stringify({ inHead: !!b, on: !!(b && b.classList.contains('on')), title: b ? b.title : '', inMore: v.moreItems().some(it => it !== '-' && String(it.label || '').includes('画面设置')) });`));
  check('画面设置按钮在标题栏（不在更多菜单）且提示当前生效值', btn0.inHead && !btn0.on && !btn0.inMore && btn0.title.includes('8 Mbps · 60 fps'), JSON.stringify(btn0));
  const label0 = JSON.parse(await q(`return JSON.stringify([v.qualityLabel(), v.qualitySummary()]);`));
  check('提示与摘要显示当前生效值和来源（全局默认）', label0[0].includes('8 Mbps · 60 fps') && label0[1].includes('全局默认'), JSON.stringify(label0));
  // 保存：写到服务端（按设备标识），并按新参数重连
  await saveDialog(false, "s[1].value = '4000000'; s[2].value = '30';");
  const after = JSON.parse(await params());
  const stored = JSON.parse(await ev(`JSON.stringify(window.__devq && window.__devq['R5CT20ABCDE'])`));
  check('保存后按新参数重连', after.rate === '4000000' && after.fps === '30' && after.size === globals.size, JSON.stringify(after));
  check('保存到服务端（设备所在电脑）', stored && stored.rate === '4000000' && stored.fps === '30', JSON.stringify(stored));
  check('没有存在浏览器里', (await ev(`localStorage.getItem('db_devq_R5CT20ABCDE')`)) === null);
  check('重连用了 force（重启共享会话）', (await q(`return v.ws.url;`)).includes('force=1'));
  const label1 = JSON.parse(await q(`return JSON.stringify([v.qualityLabel(), v.qualitySummary()]);`));
  check('来源变为“此设备”，不注明仅此浏览器', label1[1].includes('此设备') && !label1[1].includes('仅在此浏览器生效'), JSON.stringify(label1));
  const btn1 = JSON.parse(await q(`const b = v.root.querySelector('.vhead .vqual'); return JSON.stringify({ on: b.classList.contains('on'), title: b.title });`));
  check('单独设置后标题栏按钮高亮并更新提示', btn1.on && btn1.title.includes('4 Mbps · 30 fps'), JSON.stringify(btn1));
  // 再次打开弹窗：勾选状态应反映已单独设置（未勾选使用全局默认）
  await q(`v.root.querySelector('.vhead .vqual').click(); 1`); await sleep(200);
  const reopenChecked = await ev(`(() => { const d = [...document.querySelectorAll('dialog')].pop(); const c = d.querySelector('.check input').checked; d.close(); return c; })()`);
  check('再次打开弹窗时不误勾选“使用全局默认”', reopenChecked === false, String(reopenChecked));
  // 另一处读取一致：换一个 Viewer 看到同样的值
  check('设备列表与投屏窗口读取同一处', (await ev(`JSON.stringify(hosts.get('local').devq['R5CT20ABCDE'])`)) === JSON.stringify(stored));
  // 清除后回到全局默认
  await saveDialog(true);
  const back = JSON.parse(await params());
  check('清除单独设置后跟随全局默认', back.rate === '8000000' && back.fps === '60' && (await ev(`JSON.stringify(window.__devq['R5CT20ABCDE'] || null)`)) === 'null', JSON.stringify(back));
  const btn2 = JSON.parse(await q(`const b = v.root.querySelector('.vhead .vqual'); return JSON.stringify({ on: b.classList.contains('on'), title: b.title });`));
  check('清除单独设置后取消按钮高亮', !btn2.on && btn2.title.includes('8 Mbps · 60 fps'), JSON.stringify(btn2));
  // 走中继：按上限执行，并显示限制
  await q(`v.host.link = { kind: 'tailcat', path: 'relay', relay_limits: [2000000, 15] }; 1`);
  const relay = JSON.parse(await q(`const u = new URL(v.wsUrl()); return JSON.stringify({ rate: u.searchParams.get('bit_rate'), fps: u.searchParams.get('max_fps'), label: v.qualityLabel(), summary: v.qualitySummary() });`));
  check('中继时按上限执行', relay.rate === '2000000' && relay.fps === '15', JSON.stringify(relay));
  check('中继时显示限制', relay.label.includes('中继上限') && relay.summary.includes('因中继连接限制为 2 Mbps、15 fps'), relay.summary);
  await q(`v.onText({ type: 'session', width: 720, height: 1600, opts: { max_size: 1280, bit_rate: 8000000, max_fps: 60 } }); 1`);
  check('会话参数与当前不同时注明', (await q(`return v.qualitySummary();`)).includes('其他观看者的设置'));
  await q(`v.host.link = null; v.sessionOpts = null; 1`);
  // 鸿蒙：不显示分辨率
  await q(`v.dev.kind = 'harmony'; v.harmony = true; v.qualityDialog(); 1`);
  await sleep(200);
  const hz = JSON.parse(await ev(`(() => { const d = [...document.querySelectorAll('dialog')].pop(); return JSON.stringify([...d.querySelectorAll('select')].map(s => s.getAttribute('aria-label'))); })()`));
  check('鸿蒙设备的面板不显示分辨率', hz.length === 2 && !hz.includes('分辨率') && hz.includes('码率'), JSON.stringify(hz));
  await ev(`[...document.querySelectorAll('dialog')].pop().close(); 1`);
  await q(`v.dev.kind = ''; v.harmony = false; 1`);
  // 迁移：原来只存在浏览器里的设置，读到服务端可用后迁移过去
  await ev(`localStorage.setItem('db_devq_R5CT20ABCDE', JSON.stringify({ rate: '16000000' })); window.__devq = {}; 1`);
  await loadPage('lang=zh');
  const migrated = JSON.parse(await ev(`JSON.stringify({ server: window.__devq['R5CT20ABCDE'] || null, local: localStorage.getItem('db_devq_R5CT20ABCDE') })`));
  const mp = JSON.parse(await params());
  check('迁移旧的本地设置到服务端', migrated.server && migrated.server.rate === '16000000' && migrated.local === null && mp.rate === '16000000', JSON.stringify(migrated));
  // 没有修改权限：退回为只存在当前浏览器，并注明
  await ev(`localStorage.removeItem('db_devq_R5CT20ABCDE'); 1`);
  await loadPage('lang=zh&devq=forbid');
  await saveDialog(false, "s[1].value = '2000000';");
  const fb = JSON.parse(await q(`return JSON.stringify({ rate: new URL(v.wsUrl()).searchParams.get('bit_rate'), summary: v.qualitySummary(), local: localStorage.getItem('db_devq_R5CT20ABCDE') });`));
  check('没有权限时退回为只存在浏览器里并注明', fb.rate === '2000000' && fb.local && fb.summary.includes('仅在此浏览器生效'), JSON.stringify(fb));
  check('没有权限时的提示', (await toasts()).includes('已保存到当前浏览器'));
  // 远程电脑是旧版本：读取失败时退回为浏览器本地，不报错
  await ev(`localStorage.removeItem('db_devq_R5CT20ABCDE'); window.__devq = {}; 1`);
  await loadPage('lang=zh&devq=off');
  await saveDialog(false, "s[1].value = '4000000';");
  const old = JSON.parse(await q(`return JSON.stringify({ rate: new URL(v.wsUrl()).searchParams.get('bit_rate'), summary: v.qualitySummary(), local: localStorage.getItem('db_devq_R5CT20ABCDE') });`));
  check('旧版本没有接口时退回为浏览器本地', old.rate === '4000000' && old.local && old.summary.includes('仅在此浏览器生效'), JSON.stringify(old));
  // 英文
  await ev(`localStorage.removeItem('db_devq_R5CT20ABCDE'); window.__devq = {}; 1`);
  await loadPage('lang=en');
  await q(`v.host.link = { kind: 'tailcat', path: 'relay', relay_limits: [2000000, 15] }; 1`);
  const en = JSON.parse(await q(`return JSON.stringify([v.qualityLabel(), v.qualitySummary()]);`));
  check('English: effective values, source and relay limit', en[0].includes('Picture settings for this device') && en[0].includes('relay cap') && en[1].includes('global default') && en[1].includes('Limited by the relay connection to 2 Mbps, 15 fps'), JSON.stringify(en));
  await loadPage('lang=en&devq=forbid');
  await saveDialog(false, "s[1].value = '2000000';");
  const enf = JSON.parse(await q(`return JSON.stringify([v.qualitySummary(), localStorage.getItem('db_devq_R5CT20ABCDE') !== null]);`));
  check('English: fallback note', enf[1] && enf[0].includes('(this browser only)'), JSON.stringify(enf));
  check('English: fallback toast', JSON.parse(await toasts()).some(x => x.includes('Saved in this browser')));

  console.log(errs.length ? 'page errors: ' + errs.join(' | ') : 'page errors: none');
  console.log(fails ? `\n${fails} 项失败` : '\n全部通过');
  await tmp.finish(fails ? 1 : 0, () => { ws.close(); srv.close(); });
})().catch(e => { console.error(e); return tmp.finish(1, () => srv.close()); });
