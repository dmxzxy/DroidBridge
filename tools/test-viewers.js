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
const page = path.join(os.tmpdir(), 'db-viewers-test.html');
fs.writeFileSync(page, html);
const srv = require('http').createServer((q, r) => { r.setHeader('content-type', 'text/html; charset=utf-8'); r.end(fs.readFileSync(page)); }).listen(8895);
const browser = process.env.BROWSER || [
  '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
].find(f => fs.existsSync(f));
if (!browser) { console.error('未找到 Chrome / Edge / Chromium，可用 BROWSER 环境变量指定'); process.exit(2); }
const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'db-viewers-'));
// 调试端口交给浏览器自己挑空闲的（写在新用户目录的 DevToolsActivePort 里）：固定端口可能被本机别的程序占着，比如 GitLab Runner 的 9345
const p = spawn(browser, ['--headless=new', '--disable-gpu', '--no-sandbox', '--remote-debugging-port=0', '--user-data-dir=' + profile, '--window-size=1440,900', 'about:blank']);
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
  if (!tabs || !tabs.some(t => t.type === 'page')) { console.error('浏览器没有启动（60 秒内未打开调试端口）'); p.kill(); process.exit(3); }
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

  // 7. 侧栏电脑标题行：连着这台电脑的其他人
  const ppl = await ev(`(() => { const b = document.querySelector('.host.local .ppl'); return b ? JSON.stringify({ n: b.textContent.trim(), title: b.title }) : ''; })()`);
  const pp = ppl ? JSON.parse(ppl) : null;
  check('本机标题行显示连着的其他人数（不含自己）', pp && pp.n === '2', ppl);
  check('悬停提示：名字 · 在看的设备', pp && pp.title === ['Lab-Mac · SM S9180', 'OPD2407 上的浏览器'].join(String.fromCharCode(10)), ppl);
  check('只有自己连着的远程电脑不显示标记', (await ev(`[...document.querySelectorAll('.host:not(.local) .ppl')].length`)) === 0);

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
    v.dropShow = Viewer.prototype.dropShow;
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
    v.dropShow = Viewer.prototype.dropShow;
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

  console.log(errs.length ? 'page errors: ' + errs.join(' | ') : 'page errors: none');
  console.log(fails ? `\n${fails} 项失败` : '\n全部通过');
  ws.close(); p.kill(); srv.close(); process.exit(fails ? 1 : 0);
})().catch(e => { console.error(e); p.kill(); process.exit(1); });
