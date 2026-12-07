// 界面测试的公共收尾：临时目录、临时页面、浏览器和服务器的关闭与清理。
// 每次运行在系统临时目录里建一个独占的工作目录（浏览器配置目录和临时页面都放在里面），并行运行互不影响；
// 退出时（正常结束、测试失败、未捕获异常、Ctrl+C / SIGTERM）都走 finish()：先关闭调试连接和服务器，
// 结束浏览器进程（按工作目录找：Edge / Chrome 的启动进程会再拉起真正的浏览器，那棵进程树不是本次启动的子进程），
// 等它退出后删除工作目录并重试，仍有残留时打印出来。
// 启动时顺便清掉上次被强杀时遗留的同类目录，免得在系统临时目录里越积越多。
const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFileSync } = require('child_process');

let base = null;
let finishing = null;
let lastErr = null;

for (const s of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.once(s, () => finish(130));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** 本次运行的工作目录（名字以 `prefix-` 开头）；浏览器配置目录和临时页面放在它里面 */
function dir(prefix) {
  if (base) return base;
  sweep(prefix + '-');
  base = fs.mkdtempSync(path.join(os.tmpdir(), prefix + '-'));
  return base;
}

/** 在工作目录里写一个临时页面；返回路径 */
function file(name, content) {
  const f = path.join(base, name);
  fs.writeFileSync(f, content);
  return f;
}

/** 退出：before 里关闭调试连接和服务器；等浏览器退出后删除工作目录，最后以 code 退出 */
function finish(code, before = () => {}) {
  if (finishing) return finishing;
  finishing = (async () => {
    try {
      before();
    } catch {}
    if (base) killByDir(base);
    // 等浏览器进程结束；目录还删不掉就再找一次，最多约 15 秒
    for (let i = 0; i < 30 && base && !rm(base); i++) {
      if (i % 5 === 4) killByDir(base);
      await sleep(500);
    }
    if (base && fs.existsSync(base)) console.error(`警告：临时目录没能删除（浏览器可能还在运行）：${base}${lastErr ? ' ' + lastErr.code : ''}`);
    process.exit(code);
  })();
  return finishing;
}

/** 结束命令行里带有工作目录路径的全部进程。Windows 用 PowerShell，其他系统用 pkill -f */
function killByDir(dir) {
  try {
    if (process.platform === 'win32') {
      const q = dir.replace(/'/g, "''");
      execFileSync('powershell', ['-NoProfile', '-Command',
        `Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -like '*${q}*' -and $_.Name -ne 'powershell.exe' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }`],
        { stdio: 'ignore', windowsHide: true });
    } else {
      execFileSync('pkill', ['-f', dir], { stdio: 'ignore' });
    }
  } catch {}
}

/** 删除文件或目录；成功返回 true，失败（文件还被占用）返回 false */
function rm(p) {
  lastErr = null;
  try {
    fs.rmSync(p, { recursive: true, force: true });
    return !fs.existsSync(p);
  } catch (e) {
    lastErr = e;
    return false;
  }
}

/** 删除上次遗留的以 `prefix` 开头的临时目录 */
function sweep(prefix) {
  let names = [];
  try {
    names = fs.readdirSync(os.tmpdir());
  } catch {}
  for (const n of names) {
    const p = path.join(os.tmpdir(), n);
    try {
      if (n.startsWith(prefix) && fs.statSync(p).isDirectory()) rm(p);
    } catch {}
  }
}

module.exports = { dir, file, finish };
