// Launched by bench.py against its disposable loopback server.
'use strict';
const { chromium } = require('playwright');
const fs = require('node:fs');

async function probeHEVC({ codec, data }) {
  const config = { codec, codedWidth: 720, codedHeight: 1280, optimizeForLatency: true };
  let frames = 0, failure;
  const decoder = new VideoDecoder({
    output(frame) { frames++; frame.close(); },
    error(err) { failure = err.message; },
  });
  try {
    decoder.configure(config);
    decoder.decode(new EncodedVideoChunk({ type: 'key', timestamp: 0, data: Uint8Array.from(atob(data), c => c.charCodeAt(0)) }));
    await decoder.flush();
  } catch (err) {
    failure ||= err.message;
  } finally {
    if (decoder.state !== 'closed') decoder.close();
  }
  return { codec, frames, failure };
}

async function measure() {
  const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
  const v = viewers.get('local|FAKE');
  const { onBinary, onFrame, draw, trackBlack, scheduleBlackCheck } = v;
  let received, decoded, drawn, bytes, checks, checkTime, last, sampling, intervals;
  v.onBinary = function (data) {
    if (!(new Uint8Array(data)[0] & 5)) { received++; bytes += data.byteLength; }
    onBinary.call(this, data);
  };
  v.onFrame = function (f) { decoded++; onFrame.call(this, f); };
  v.draw = function () {
    if (this.pendingFrame) {
      const now = performance.now();
      if (last) intervals.push(now - last);
      last = now;
      drawn++;
    }
    draw.call(this);
  };
  v.trackBlack = function () {
    // A/B experiment only. Do not ship this shortcut without testing black-screen transitions.
    if (!scheduleBlackCheck && sampling && drawn % 6 !== 0) return;
    const start = performance.now();
    trackBlack.call(this);
    checkTime += performance.now() - start;
    checks++;
  };
  if (scheduleBlackCheck) v.scheduleBlackCheck = function () {
    if (sampling) this.trackBlack();
    else scheduleBlackCheck.call(this);
  };
  const result = [];
  for (sampling of [false, true, true, false]) {
    received = decoded = drawn = bytes = checks = checkTime = last = 0;
    intervals = [];
    const start = performance.now();
    await pause(5000);
    const seconds = (performance.now() - start) / 1000;
    if (!drawn || !checks || v.closed || document.hidden) throw new Error('No active playback');
    intervals.sort((a, b) => a - b);
    result.push({
      case: sampling ? (scheduleBlackCheck ? 'every_frame' : 'every_sixth') : 'current', received, decoded, drawn,
      fps: +(drawn / seconds).toFixed(2), mbps: +(bytes * 8 / seconds / 1e6).toFixed(2),
      draw_interval_p95_ms: +intervals[Math.ceil(intervals.length * .95) - 1].toFixed(2),
      checks, check_ms_per_second: +(checkTime / seconds).toFixed(2),
    });
  }
  return result;
}

async function main() {
  const browser = await chromium.launch({ channel: process.env.BENCH_BROWSER || 'chrome' });
  try {
    const page = await browser.newPage();
    page.on('pageerror', error => console.error(error));
    await page.goto('http://127.0.0.1:' + Number(process.argv[2]));
    const hevc = [];
    const data = fs.readFileSync(process.argv[3], 'base64');
    for (const codec of ['hev1.1.6.L93.B0', 'hvc1.1.6.L93.B0']) {
      hevc.push(await page.evaluate(probeHEVC, { codec, data }));
    }
    console.log(JSON.stringify({ case: 'codec_probe', browser: browser.version(), hevc }));
    await page.locator('.dev[data-serial="FAKE"]').click({ timeout: 5000 });
    await page.waitForFunction(() => viewers.get('local|FAKE')?.gotFrame, null, { timeout: 6000 });
    await page.waitForTimeout(2000);
    for (const row of await page.evaluate(measure)) console.log(JSON.stringify(row));
  } finally {
    await browser.close();
  }
}

main().catch(err => { console.error(err); process.exitCode = 1; });
