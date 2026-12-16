// Native USB/WDA end-to-end test and separate HEVC decoder fixture.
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
      assert.ok([62078, 8100].includes(hostPort), String(hostPort));
      mode = hostPort === 62078 ? 'lockdown' : 'wda';
      data = Buffer.alloc(0);
    } else if (mode === 'lockdown') {
      if (data.length < 4 || data.length < 4 + data.readUInt32BE()) return;
      const reply = plist('<key>Request</key><string>GetValue</string><key>Value</key><dict>' +
        '<key>DeviceClass</key><string>iPhone</string><key>DeviceName</key><string>Test iPhone</string>' +
        '<key>ProductVersion</key><string>16.7</string></dict>');
      const length = Buffer.alloc(4);
      length.writeUInt32BE(reply.length);
      socket.end(Buffer.concat([length, reply]));
    } else {
      const base = data.indexOf('\r\n\r\n');
      if (base < 0) return;
      const head = data.subarray(0, base).toString(), body = data.subarray(base + 4);
      if (body.length < Number(head.match(/Content-Length: (\d+)/i)[1])) return;
      const [method, url] = head.split(' ');
      if (method === 'POST') calls.push([url, JSON.parse(body.toString())]);
      // WDA without Appium may only expose W3C actions for taps.
      if (url.endsWith('/execute') || url.endsWith('/execute/sync')) {
        const error = JSON.stringify({ value: { error: 'unknown command', message: 'Unsupported' } });
        return socket.end('HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: ' +
          Buffer.byteLength(error) + '\r\n\r\n' + error);
      }
      const value = url.endsWith('/screenshot') ? screen :
        { sessionId: '1234abcd-1234-abcd-1234-012345678901', width: 320, height: 480 };
      const json = JSON.stringify({ value });
      socket.end('HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: ' +
        Buffer.byteLength(json) + '\r\n\r\n' + json);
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
  await page.locator('.dev[data-serial="' + serial + '"]').click({ timeout: 15000 });
  await page.waitForFunction(s => viewers.get('local|' + s)?.gotFrame, serial, { timeout: 12000 });
  const [w, h, r, x, y] = await page.evaluate(s => {
    const v = viewers.get('local|' + s), c = v.canvas, p = c.getBoundingClientRect();
    return [c.width, c.height, v.ctx.getImageData(5, 5, 1, 1).data[0],
      p.left + p.width / 4, p.top + p.height / 2];
  }, serial);
  assert.deepEqual([w, h], [320, 480]);
  assert.ok(r > 200);
  await page.mouse.click(x, y);
  for (const [name, params] of [['screenshot', {}], ['tap', { x: 160, y: 120 }],
    ['swipe', { direction: 'up' }], ['press_key', { key: 'home' }],
    ['type_text', { text: '测试', submit: true }], ['read_screen', {}]]) {
    const response = await fetch(base + '/mcp', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call',
        params: { name, arguments: { device: serial, ...params } } }),
    });
    const { result } = await response.json();
    assert.equal(!!result?.isError, name === 'read_screen', JSON.stringify(result)?.slice(0, 200));
    if (name === 'screenshot') assert.equal(result.content[1].mimeType, 'image/jpeg');
  }
  assert.equal(calls.filter(([p]) => p === '/session').length, 1);
  const taps = calls.filter(([p]) => p.endsWith('/actions')).map(([, b]) => {
    const actions = b.actions[0].actions;
    assert.deepEqual(actions.map(a => a.type), ['pointerMove', 'pointerDown', 'pointerUp']);
    return { x: actions[0].x, y: actions[0].y };
  });
  assert.equal(taps.length, 2, JSON.stringify(calls));
  assert.ok(Math.abs(taps[0].x - 80) < 2 && Math.abs(taps[0].y - 240) < 2);
  assert.deepEqual(taps[1], { x: 160, y: 120 });
  assert.ok(calls.some(([p]) => p.endsWith('/dragfromtoforduration')));
  assert.ok(calls.some(([p, b]) => p.endsWith('/wda/keys') && b.value.join('') === '测试'));
  console.log('PASS native USB discovery, WDA session reuse, canvas, pointer, MCP and unsupported tools');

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

