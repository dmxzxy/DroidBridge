// Native USB discovery, mocked setup/stream and a separate HEVC decoder fixture.
// node tools/test-ios.js after building droidbridge and the fake_adb example.
const { chromium } = require('playwright');
const assert = require('node:assert/strict');
const net = require('node:net');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { once } = require('node:events');

const id = '1'.repeat(24), serial = 'ios:' + id;
const calls = [];
let screen;
function plist(entries) {
  return Buffer.from('<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>' + entries + '</dict></plist>');
}
function device(socket) {
  let data = Buffer.alloc(0), mode = 'mux';
  socket.on('error', e => { if (e.code !== 'ECONNRESET') throw e; });
  socket.on('data', bytes => {
    data = Buffer.concat([data, bytes]);
    if (mode === 'mux') {
      if (data.length < 16 || data.length < data.readUInt32LE()) return;
      const xml = data.subarray(16).toString(), head = Buffer.from(data.subarray(0, 16));
      if (xml.includes('ReadPairRecord')) {
        const response = plist('<key>MessageType</key><string>Result</string><key>Number</key><integer>2</integer>');
        head.writeUInt32LE(response.length + 16);
        return socket.end(Buffer.concat([head, response]));
      }
      const list = xml.includes('ListDevices');
      const response = plist(list ?
        '<key>DeviceList</key><array><dict><key>DeviceID</key><integer>5</integer><key>Properties</key><dict>' +
        '<key>ConnectionType</key><string>USB</string><key>SerialNumber</key><string>' + id + '</string></dict></dict></array>' :
        '<key>MessageType</key><string>Result</string><key>Number</key><integer>0</integer>');
      head.writeUInt32LE(response.length + 16);
      socket.write(Buffer.concat([head, response]));
      if (list) return socket.end();
      const port = Number(xml.match(/<key>PortNumber<\/key>\s*<integer>(\d+)<\/integer>/)[1]);
      const hostPort = ((port & 255) << 8) + (port >> 8);
      assert.equal(hostPort, 62078);
      mode = 'lockdown';
      data = Buffer.alloc(0);
    } else if (mode === 'lockdown') {
      if (data.length < 4 || data.length < 4 + data.readUInt32BE()) return;
      const reply = plist('<key>Request</key><string>GetValue</string><key>Value</key><dict>' +
        '<key>DeviceClass</key><string>iPhone</string><key>DeviceName</key><string>Test iPhone</string>' +
        '<key>ProductVersion</key><string>26.6</string></dict>');
      const length = Buffer.alloc(4);
      length.writeUInt32BE(reply.length);
      socket.end(Buffer.concat([length, reply]));
    }
  });
}

async function test(page, base) {
  await page.goto(base);
  screen = await page.evaluate(() => {
    const c = document.createElement('canvas');
    c.width = 320; c.height = 480;
    const g = c.getContext('2d');
    g.fillStyle = '#ea6830'; g.fillRect(0, 0, 320, 480);
    return c.toDataURL().split(',')[1];
  });
  const row = page.locator('.dev[data-serial="' + serial + '"]');
  await row.waitFor({ timeout: 15000 });
  const device = await page.evaluate(s => hosts.get('local').devices.find(d => d.serial === s), serial);
  assert.equal(device.device, 'coredevice');
  assert.equal(device.product, '26.6');
  const rejected = await fetch(base + '/api/ios/setup?serial=' + serial + '&action=install', { method: 'POST' });
  assert.equal(rejected.status, 400);
  const status = await fetch(base + '/api/ios/setup?serial=' + serial + '&action=status', { method: 'POST' });
  assert.equal(status.status, 200);
  const info = await status.json();
  assert.equal(info.developer_mode, null);
  assert.equal(info.ddi_mounted, false);
  assert.equal(info.services.hid, false);
  assert.ok(info.warnings.some(msg => msg.includes('DDI')));
  const setup = '**/api/ios/setup?*';
  const actions = [];
  await page.route(setup, route => {
    const q = new URL(route.request().url()).searchParams;
    assert.equal(q.get('serial'), serial);
    actions.push(q.get('action'));
    const enabled = actions.includes('reveal');
    if (q.get('action') === 'reveal') return route.fulfill({ json: { revealed: true } });
    const mounted = actions.includes('mount_ddi');
    return route.fulfill({ json: { developer_mode: enabled, ddi_mounted: mounted,
      ddi_version: mounted ? '27B52' : null, ddi_kind: 'Personalized',
      services: { display: false, capture: mounted, hid: mounted } } });
  });
  let attempt = 0;
  await page.routeWebSocket('**/ws/stream?*', ws => {
    if (++attempt === 1) {
      // Exercise the real CoreDevice launch error against the unpaired USB fixture.
      ws.connectToServer();
      return;
    }
    ws.onMessage(data => calls.push(JSON.parse(data)));
    const packet = (flag, body) => {
      const frame = Buffer.alloc(9 + body.length);
      frame[0] = flag; body.copy(frame, 9); ws.send(frame);
    };
    ws.send(JSON.stringify({ type: 'meta', kind: 'ios', codec: 'image' }));
    packet(1, Buffer.from('{"codec":"image"}'));
    ws.send(JSON.stringify({ type: 'session', width: 320, height: 480 }));
    packet(2, Buffer.from(screen, 'base64'));
  });
  const button = name => page.getByRole('button', { name, exact: true });
  await row.click();
  await button(/iPhone 初始化|iPhone setup/).click({ timeout: 5000 });
  const mount = button(/准备并挂载 DDI|Prepare and mount DDI/);
  await button(/显示入口|Show option/).waitFor();
  assert.ok(await mount.isDisabled());
  await button(/显示入口|Show option/).click({ timeout: 5000 });
  await button(/检测服务|Check services/).click({ timeout: 5000 });
  await mount.click({ timeout: 5000 });
  await page.getByText(/27B52 · Personalized/).waitFor({ timeout: 5000 });
  assert.deepEqual(actions, ['status', 'reveal', 'status', 'mount_ddi']);
  await page.evaluate(() => { window.savedDecoder = window.VideoDecoder; window.VideoDecoder = undefined; });
  await page.locator('dialog').getByRole('button', { name: /开始投屏|Mirror/ }).click();
  await page.waitForFunction(s => viewers.get('local|' + s)?.gotFrame, serial, { timeout: 12000 });
  const [w, h, r, x, y] = await page.evaluate(s => {
    const v = viewers.get('local|' + s), c = v.canvas, p = c.getBoundingClientRect();
    return [c.width, c.height, v.ctx.getImageData(5, 5, 1, 1).data[0],
      p.left + p.width / 4, p.top + p.height / 2];
  }, serial);
  assert.deepEqual([w, h], [320, 480]);
  assert.ok(r > 200);
  await page.mouse.click(x, y);
  for (let n = 0; n < 30 && calls.length < 2; n++) await page.waitForTimeout(50);
  const touches = calls.filter(c => c.t === 'touch');
  assert.deepEqual(touches.map(c => c.action), [0, 1]);
  assert.ok(Math.abs(touches[0].x - 80) < 2 && Math.abs(touches[0].y - 240) < 2);
  const response = await fetch(base + '/mcp', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call',
      params: { name: 'read_screen', arguments: { device: serial } } })
  });
  assert.ok((await response.json()).result.isError);
  console.log('PASS USB discovery, setup overlay, DDI actions, image canvas, touch and unsupported MCP tool');

  await page.evaluate(() => { window.VideoDecoder = window.savedDecoder; delete window.savedDecoder; });
  // An isolated decode probe with a synthetic 320x480 Annex B HEVC IDR.
  const frame = await page.evaluate(async data => {
    const v = Object.create(Viewer.prototype);
    v.ios = true; v.manualTurn = 90; v.bytes = v.frames = 0;
    v.gotFrame = true; v.fit = () => {};
    v.canvas = document.createElement('canvas');
    v.ctx = v.canvas.getContext('2d');
    v.iosError = e => { throw e; };
    function packet(flag, bytes) {
      const p = new Uint8Array(9 + bytes.length);
      p[0] = flag; p.set(bytes, 9);
      v.onBinary(p.buffer);
    }
    packet(1, new TextEncoder().encode(JSON.stringify({ codec: 'hev1.1.6.L93.B0' })));
    packet(2, Uint8Array.from(atob(data), c => c.charCodeAt(0)));
    await v.decoder.flush();
    v.decoder.close();
    v.canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: 480, height: 320 });
    return [v.canvas.width, v.canvas.height, v.pos({ clientX: 120, clientY: 160 })];
  }, 'AAAAAUABDAH//wFgAAADAJAAAAMAAAMAP5WYCQAAAAFCAQEBYAAAAwCQAAADAAADAD+gCggHhZZWaSTK5oCAAAADAIAAAA8EAAAAAUQBwXK0YkAAAAEoAa8IRBaIMYxSwPnul2oiH+BVSx4L+fyupNm2AURLQKhm2AVAgii34JMN9BAACKiHAAADAAVsAAADAACGgAAAAwADbgAAAwALSAACXg==');
  assert.deepEqual(frame, [480, 320, { x: 160, y: 359, w: 320, h: 480 }]);
  console.log('PASS browser HEVC Annex B, canvas rotation and inverse touch coordinates');
}

async function main() {
  const mux = net.createServer(device);
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'db-ios-'));
  const exe = process.platform === 'win32' ? '.exe' : '';
  const fake = path.resolve('target/debug/examples/fake_adb' + exe);
  fs.writeFileSync(path.join(work, 'devices.txt'), 'List of devices attached\n');
  const errors = [];
  let child, browser;
  try {
    mux.listen(0, '127.0.0.1');
    await once(mux, 'listening');
    child = spawn(path.resolve('target', process.env.BENCH_PROFILE || 'release', 'droidbridge' + exe),
      ['--bind', '127.0.0.1', '--port', '0', '--https-port', '0', '--data', work, '--no-plugins',
        '--no-discovery', '--adb', fake, '--hdc', fake], { windowsHide: true, env: {
        ...process.env, USBMUXD_SOCKET_ADDRESS: '127.0.0.1:' + mux.address().port,
        DROIDBRIDGE_IOS_MODE: 'auto', FAKE_ADB_FIXTURES: work, FAKE_ADB_LOG: '', DROIDBRIDGE_TOKEN: '',
      } });
    child.stderr.pipe(process.stderr);
    const port = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(Error('Missing server port')), 12000);
      child.on('error', reject);
      child.stdout.on('data', buf => {
        const m = buf.toString().match(/http:\/\/localhost:(\d+)/);
        if (m) { clearTimeout(timer); resolve(m[1]); }
      });
    });
    browser = await chromium.launch({ channel: process.env.BENCH_BROWSER || 'chrome' });
    const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
    page.on('pageerror', e => { errors.push(e.message); console.error(e); });
    await test(page, 'http://127.0.0.1:' + port);
    assert.deepEqual(errors, []);
  } finally {
    await browser?.close();
    if (child?.pid && child.exitCode === null) { const ended = once(child, 'exit'); child.kill(); await ended; }
    mux.close();
    fs.rmSync(work, { recursive: true, force: true });
  }
}
main().catch(error => { console.error(error); process.exitCode = 1; });

