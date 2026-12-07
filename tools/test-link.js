#!/usr/bin/env node
// 跨网络连接（实验性）回归测试：设置里的开关与地址、用跨网络地址添加远程电脑、连接断开后的状态与重试；
// 中英文都检查（CI 是英文系统）。
// 用法：node tools/test-link.js（需要 Chrome / Edge / Chromium；BROWSER 环境变量可指定路径）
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
const srv = require('http').createServer((q, r) => { r.setHeader('content-type', 'text/html; charset=utf-8'); r.end(fs.readFileSync(page)); }).listen(8898);
const browser = process.env.BROWSER || [
  '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'C:/Program Files/Google Chrome/Application/chrome.exe',
].find(f => fs.existsSync(f));
if (!browser) { console.error('未找到 Chrome / Edge / Chromium，可用 BROWSER 环境变量指定'); process.exit(2); }
const profile = path.join(tmp.dir('db-link'), 'profile');
const page = tmp.file('db-link-test.html', html);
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
  const ev = async (x) => { const r = await send('Runtime.evaluate', { expression: x, awaitPromise: true, returnByValue: true }); if (r.result.exceptionDetails && process.env.DB_DEBUG) console.log('   expr: ' + x); return r.result.exceptionDetails ? 'EXC ' + (r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text) : r.result.result?.value; };
  await send('Runtime.enable');
  await send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
  /** 等到表达式为真（最多 8 秒）；返回最后一位是否为真 */
  const until = async (expr) => { for (let i = 0; i < 80; i++) { if ((await ev(expr)) === true) return true; await sleep(100); } return false; };
  /** 加载页面；q 为附加的查询串（lang、link） */
  const load = async (q) => {
    await send('Page.navigate', { url: 'http://127.0.0.1:8898/link.html?s=mlist&' + q });
    await sleep(500);
    for (let i = 0; i < 40; i++) { if ((await ev('typeof settingsDialog === "function" && typeof linkRows === "function" && INFO')) !== true) break; await sleep(250); }
    await sleep(800);
  };
  for (const lang of ['zh', 'en']) {
    const L = (zh, en) => (lang === 'zh' ? zh : en);
    console.log('--- ' + lang);
    // 1. 设置 → 连接 → 安全：开关默认关闭；打开后显示地址与二维码；关闭后地址消失
    await load('lang=' + lang);
    await ev(`settingsDialog('connect'); 1`);
    const swSel = 'dialog.settings .set-r input[aria-label]';
    const sw = `([...document.querySelectorAll('dialog.settings .set-r')].find(r => r.querySelector('.switch input[aria-label]') && r.textContent.includes(${JSON.stringify(L('跨网络连接（实验性）', 'Cross-network connection (experimental)'))})))`;
    const has = await ev(`!!${sw}`);
    check(`${lang}: 安全分组里有“跨网络连接（实验性）”开关`, has);
    await until(`${sw} && ${sw}.querySelector('.switch').dataset.loaded === '1'`);
    check(`${lang}: 开关默认关闭`, (await ev(`${sw}.querySelector('input').checked`)) === false);
    check(`${lang}: 关闭时不显示地址`, (await ev(`${sw}.nextElementSibling.hidden`)) === true);
    await ev(`${sw}.querySelector('input').click(); 1`);
    await until(`${sw}.nextElementSibling.hidden === false`);
    const puts = await ev(`JSON.stringify(window.__linkPuts || [])`);
    check(`${lang}: 打开后向服务端发送 enabled=true`, puts === '[true]', puts);
    const addr = await ev(`${sw}.nextElementSibling.querySelector('.v.mono').textContent`);
    check(`${lang}: 打开后显示地址`, typeof addr === 'string' && addr.startsWith('tcMOCK'), addr);
    check(`${lang}: 地址行可见`, (await ev(`${sw}.nextElementSibling.hidden`)) === false);
    await ev(`${sw}.nextElementSibling.querySelectorAll('button')[1].click(); 1`);
    await sleep(300);
    check(`${lang}: 二维码按钮打开带二维码的窗口`, (await ev(`!!document.querySelector('dialog:not(.settings) .qrbox svg')`)) === true);
    await ev(`[...document.querySelectorAll('dialog:not(.settings)')].forEach(d => d.close()); 1`);
    await ev(`${sw}.querySelector('input').click(); 1`);
    await until(`${sw}.nextElementSibling.hidden === true && (window.__linkPuts || []).length === 2`);
    const puts2 = await ev(`JSON.stringify(window.__linkPuts || [])`);
    check(`${lang}: 关闭后向服务端发送 enabled=false`, puts2 === '[true,false]', puts2);
    check(`${lang}: 关闭后地址隐藏`, (await ev(`${sw}.nextElementSibling.hidden`)) === true);
    await ev(`document.querySelector('dialog.settings').close(); 1`);

    // 2. 进程意外退出：显示原因，重试后恢复
    await load('lang=' + lang + '&link=down');
    await ev(`settingsDialog('connect'); 1`);
    await until(`${sw} && ${sw}.querySelector('.switch').dataset.loaded === '1'`);
    const stateText = await ev(`${sw}.nextElementSibling.nextElementSibling.textContent`);
    check(`${lang}: 进程退出后显示原因和重试`, typeof stateText === 'string' && stateText.includes(L('tailcat', 'tailcat')) && stateText.includes(L('重试', 'Retry')), stateText);
    await ev(`${sw}.nextElementSibling.nextElementSibling.querySelector('.linkbtn').click(); 1`);
    await until(`${sw}.nextElementSibling.hidden === false && (window.__linkRestarts || 0) === 1`);
    check(`${lang}: 重试后重新显示地址`, (await ev(`${sw}.nextElementSibling.hidden`)) === false && (await ev(`window.__linkRestarts || 0`)) === 1);
    await ev(`document.querySelector('dialog.settings').close(); 1`);

    // 3. 没有 tailcat：开关不可用
    await load('lang=' + lang + '&link=off');
    await ev(`settingsDialog('connect'); 1`);
    await until(`${sw} && ${sw}.querySelector('.switch').dataset.loaded === '1'`);
    check(`${lang}: 没有 tailcat 时开关不可用并有提示`, (await ev(`${sw}.querySelector('input').disabled`)) === true
      && (await ev(`${sw}.querySelector('.switch').title`)) === L('没有找到 tailcat，无法使用', 'tailcat was not found; unavailable'));
    await ev(`document.querySelector('dialog.settings').close(); 1`);

    // 4. 添加远程电脑 → 跨网络地址：粘贴地址后添加，列表里显示为跨网络连接
    await load('lang=' + lang);
    await ev(`peerDialog(); 1`);
    await sleep(300);
    const tab = `[...document.querySelectorAll('dialog.wide .seg button')].find(b => b.textContent === ${JSON.stringify(L('跨网络地址', 'Cross-network address'))})`;
    check(`${lang}: 添加窗口有“跨网络地址”页签`, (await ev(`!!${tab}`)) === true);
    await ev(`${tab}.click(); 1`);
    await until(`document.querySelector('dialog.wide textarea').hidden === false || getComputedStyle(document.querySelector('dialog.wide textarea')).display !== 'none'`);
    check(`${lang}: 切到跨网络地址后显示说明（公共中继、可能较慢）`, (await ev(`document.querySelector('dialog.wide .dlg-b').textContent.includes(${JSON.stringify(L('公共中继', 'public relays'))})`)) === true);
    await ev(`document.querySelector('dialog.wide textarea').value = 'tcMOCK_REMOTE_000000000000000000000000000000000000000000'; document.querySelector('dialog.wide .grid-b:not([hidden]) input').value = 'Far-PC'; 1`);
    await ev(`document.querySelector('dialog.wide button[type=submit]').click(); 1`);
    await until(`(window.__linkAdds || []).length === 1 && !![...document.querySelectorAll('.host')].find(e => e.title.startsWith('Far-PC'))`);
    const added = await ev(`JSON.stringify((window.__linkAdds || [])[0] || null)`);
    check(`${lang}: 用跨网络地址添加`, added.includes('"link":"tcMOCK_REMOTE_') && added.includes('"name":"Far-PC"'), added);
    const tip = await ev(`[...document.querySelectorAll('.host')].map(e => e.title).find(t => t.startsWith('Far-PC'))`);
    check(`${lang}: 列表里的远程电脑显示为跨网络连接`, typeof tip === 'string' && tip.includes(L('跨网络连接（tailcat）', 'Cross-network connection (tailcat)')) && !tip.includes('127.0.0.1'), tip);
    // 编辑：地址栏是跨网络地址
    await ev(`[...hosts.values()].find(h => h.name === 'Far-PC') && peerDialog([...hosts.values()].find(h => h.name === 'Far-PC')); 1`);
    await sleep(300);
    check(`${lang}: 编辑跨网络远程电脑时显示跨网络地址`, (await ev(`document.querySelector('dialog.wide textarea').value`)) === 'tcMOCK_REMOTE_000000000000000000000000000000000000000000');
    await ev(`document.querySelector('dialog.wide').close(); 1`);

    // 4b. “只允许指定电脑连接”实测不可靠：界面上不显示开关和公钥输入框
    await load('lang=' + lang);
    await ev(`settingsDialog('connect'); 1`);
    await until(`${sw} && ${sw}.querySelector('.switch').dataset.loaded === '1'`);
    await ev(`${sw}.querySelector('input').click(); 1`);
    await until(`${sw}.nextElementSibling.hidden === false`);
    const settingsText = await ev(`document.querySelector('dialog.settings').textContent`);
    check(`${lang}: 设置里不显示“只允许指定电脑连接”`, !settingsText.includes(L('只允许指定电脑', 'Only allow specific')) && !settingsText.includes(L('本机公钥', 'computer\'s key')));
    await ev(`document.querySelector('dialog.settings').close(); 1`);
    await ev(`peerDialog(); 1`);
    await sleep(300);
    const addText = await ev(`document.querySelector('dialog.wide .dlg-b').textContent`);
    check(`${lang}: 添加窗口不显示本机公钥`, !addText.includes('本机公钥：') && !addText.includes("This computer's key"));
    await ev(`document.querySelector('dialog.wide').close(); 1`);

    // 4c. 走中继的远程电脑：列表里带“中继”标记
    await load('lang=' + lang + '&link=relay');
    const tag = await ev(`(() => { const g = [...document.querySelectorAll('.grp')].find(g => g.textContent.includes('Far-PC')); return g && g.querySelector('.host .meta-tag') ? g.querySelector('.host .meta-tag').textContent : ''; })()`);
    check(`${lang}: 经中继的远程电脑显示“中继”标记`, tag === L('中继', 'Relay'), tag);

    // 5. 连接断开：列表显示“连接已断开”，重试后恢复
    await load('lang=' + lang + '&link=down');
    const row = await ev(`[...document.querySelectorAll('.grp')].map(g => g.textContent).find(t => t.includes('Far-PC'))`);
    check(`${lang}: 连接断开的远程电脑显示状态`, typeof row === 'string' && row.includes(L('连接已断开', 'Disconnected')), row);
    await ev(`[...document.querySelectorAll('.grp')].find(g => g.textContent.includes('Far-PC')).querySelector('.empty .linkbtn').click(); 1`);
    await until(`(window.__linkRetries || 0) === 1 && hosts.get('pL').link.state === 'running'`);
    const retried = await ev(`JSON.stringify([window.__linkRetries || 0, hosts.get('pL') && hosts.get('pL').link.state, document.querySelector('.grp .empty') && document.querySelector('.grp .empty').textContent])`);
    check(`${lang}: 点重试会重新建立连接`, retried.startsWith('[1,'), retried);
  }
  console.log(errs.length ? 'page errors: ' + errs.join(' | ') : 'page errors: none');
  console.log(fails ? `\n${fails} 项失败` : '\n全部通过');
  await tmp.finish(fails ? 1 : 0, () => { ws.close(); srv.close(); });
})().catch(e => { console.error(e); return tmp.finish(1, () => srv.close()); });
