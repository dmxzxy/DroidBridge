//! 设备日志：设备连上后在后台持续记录到磁盘（`<data_dir>/devlogs/<设备>/`），面板通过 /ws/logcat?serial=... 读取。
//!
//! 带 `v=2` 的连接（日志面板）——过滤在服务端对整份记录做，浏览器只拿到要显示的那一段：
//! 服务端 → 浏览器（JSON 文本）：
//!   {"type":"hello","v":2,"online":bool}
//!   {"type":"page","g":N,"dir":"init"|"up"|"down","l":[..],"q":[..],"top":bool,"end":bool,"floor":N,"pkg":"..","running":bool}
//!                                          一段日志：l 是原文（logcat -v threadtime），q 是各行的序号；
//!                                          top 表示前面没有更早的了，end 表示已到最新（之后的新日志会用 lines 推送）
//!   {"type":"lines","g":N,"l":[..],"q":[..]} 新日志
//!   {"type":"app","pkg":"..","running":bool} 应用过滤：应用是否在运行
//!   {"type":"top","pkg":".."}              当前前台应用
//!   {"type":"state","online":bool}         设备是否连着
//!   {"type":"notice","msg":".."}           提示
//! 浏览器 → 服务端：
//!   {"t":"view","g":N,"lv":0..5,"inc":[..],"exc":[..],"tags":[..],"xtags":[..],"pids":[..],"pkg":"..","floor":N,
//!    "limit":N,"around":序号?,"clear":bool?}  设定过滤条件并取一段：最新的 limit 行，或 around 前后各一半；
//!                                          clear 表示从现在起只看新日志（返回的 floor 之后）
//!   {"t":"more","g":N,"dir":"up"|"down","from":序号,"limit":N}  往前 / 往后再取一段
//!   {"t":"detach"}                         暂时不要推送新日志
//!   {"t":"top"}                            询问当前前台应用
//!
//! 不带 `v=2` 的连接（旧版面板、插件的远程日志订阅）：
//!   服务端先发最近 20000 行，再持续发新日志：{"type":"lines","l":[...]}、{"type":"filter","pkg":"..","pids":[]}、
//!   {"type":"notice","msg":".."}、{"type":"end","msg":".."}
//!   浏览器可发 {"t":"pkg","name":"com.xxx"}（"" 取消，"@top" 为前台应用）与 {"t":"lv","min":N}

use crate::{adb, AppState};
use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{broadcast, mpsc, watch};

type Out = mpsc::Sender<Message>;

async fn send(out: &Out, v: Value) -> bool {
    out.send(Message::Text(v.to_string().into())).await.is_ok()
}

// ---------------------------------------------------------------- 日志行

struct Parsed<'a> {
    /// "MM-DD HH:MM:SS.mmm"
    ts: &'a str,
    pid: u32,
    /// V=0 D=1 I=2 W=3 E=4 F/A=5
    lv: u8,
    tag: &'a str,
}

fn tok<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let r = rest.trim_start();
    if r.is_empty() {
        return None;
    }
    let end = r.find(char::is_whitespace).unwrap_or(r.len());
    *rest = &r[end..];
    Some(&r[..end])
}

/// 解析 `-v threadtime` 行：MM-DD HH:MM:SS.mmm PID TID L tag: msg
fn parse(line: &str) -> Option<Parsed<'_>> {
    let s = line.trim_start();
    let mut r = s;
    let (mm, dd) = tok(&mut r)?.split_once('-')?;
    if mm.len() != 2 || dd.len() != 2 || !mm.bytes().chain(dd.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !tok(&mut r)?.contains(':') {
        return None;
    }
    let ts = &s[..s.len() - r.len()];
    let pid = tok(&mut r)?.parse().ok()?;
    tok(&mut r)?; // tid
    let lv = match tok(&mut r)? {
        "V" => 0,
        "D" => 1,
        "I" => 2,
        "W" => 3,
        "E" => 4,
        "F" | "A" => 5,
        _ => return None,
    };
    let body = r.trim_start();
    let tag = match body.find(": ") {
        Some(i) => &body[..i],
        None => body.strip_suffix(':').unwrap_or(body),
    };
    Some(Parsed { ts, pid, lv, tag: tag.trim_end() })
}

#[cfg(test)]
fn line_level(line: &str) -> Option<u8> {
    parse(line).map(|p| p.lv)
}

pub fn valid_pkg(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with(['.', '-', ':'])
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._:".contains(c))
}

/// 从 "ActivityManager: Start proc 5123:com.foo/u0a231 for ..." 取出进程号与进程名
fn start_proc(line: &str) -> Option<(u32, &str)> {
    let r = &line[line.find("Start proc ")? + 11..];
    let (pid, r) = r.split_once(':')?;
    let pid = pid.parse().ok()?;
    let end = r.find(['/', ' ']).unwrap_or(r.len());
    (end > 0).then(|| (pid, &r[..end]))
}

// ---------------------------------------------------------------- 过滤

/// 过滤条件；关键字不区分大小写
#[derive(Default, Clone, Deserialize)]
#[serde(default)]
pub struct Filter {
    pub lv: u8,
    pub inc: Vec<String>,
    pub exc: Vec<String>,
    pub tags: Vec<String>,
    pub xtags: Vec<String>,
    pub pids: Vec<u32>,
    pub pkg: String,
    /// 只看序号不小于它的日志
    pub floor: u64,
}

impl Filter {
    fn normalize(mut self) -> Self {
        for list in [&mut self.inc, &mut self.exc, &mut self.tags, &mut self.xtags] {
            list.retain(|w| !w.is_empty() && w.len() <= 200);
            list.truncate(32);
            list.iter_mut().for_each(|w| w.make_ascii_lowercase());
        }
        self.pids.truncate(32);
        self.lv = self.lv.min(5);
        if !valid_pkg(&self.pkg) {
            self.pkg.clear();
        }
        self
    }

    /// 这一行是否符合条件（不含 floor）；`low` 是可复用的缓冲区
    fn test(&self, seq: u64, line: &str, low: &mut String, app: &AppPids) -> bool {
        let has_words = !self.inc.is_empty() || !self.exc.is_empty();
        let has_tags = !self.tags.is_empty() || !self.xtags.is_empty();
        match parse(line) {
            None => {
                if self.lv > 0 || has_tags || !self.pids.is_empty() || !self.pkg.is_empty() {
                    return false;
                }
            }
            Some(p) => {
                if p.lv < self.lv || (!self.pids.is_empty() && !self.pids.contains(&p.pid)) {
                    return false;
                }
                if has_tags {
                    low.clear();
                    low.push_str(p.tag);
                    low.make_ascii_lowercase();
                    if !self.tags.is_empty() && !self.tags.iter().any(|t| low.contains(t.as_str())) {
                        return false;
                    }
                    if self.xtags.iter().any(|t| low.contains(t.as_str())) {
                        return false;
                    }
                }
                if !self.pkg.is_empty() && !app.owns(seq, p.pid) && !line.contains(&self.pkg) {
                    return false;
                }
            }
        }
        if has_words {
            low.clear();
            low.push_str(line);
            low.make_ascii_lowercase();
            if !self.inc.iter().all(|w| low.contains(w.as_str())) || self.exc.iter().any(|w| low.contains(w.as_str())) {
                return false;
            }
        }
        true
    }
}

/// 应用过滤用的进程号：现在的进程，加上日志里记下的历次启动
#[derive(Default, Clone)]
pub struct AppPids {
    live: Vec<u32>,
    /// 进程号 → [(启动时的序号, 是否属于这个应用)]，按序号升序
    hist: HashMap<u32, Vec<(u64, bool)>>,
    ver: u64,
}

impl AppPids {
    fn owns(&self, seq: u64, pid: u32) -> bool {
        match self.hist.get(&pid).and_then(|v| v.iter().rev().find(|e| e.0 <= seq)) {
            Some(e) => e.1,
            None => self.live.contains(&pid),
        }
    }
}

fn is_pkg_proc(name: &str, pkg: &str) -> bool {
    name.strip_prefix(pkg).is_some_and(|r| r.is_empty() || r.starts_with(':'))
}

// ---------------------------------------------------------------- 磁盘记录

/// 分段与总量上限
#[derive(Clone, Copy)]
struct Limits {
    seg_lines: u32,
    seg_bytes: u64,
    max_segs: usize,
    max_bytes: u64,
}

const LIMITS: Limits = Limits { seg_lines: 20_000, seg_bytes: 6 << 20, max_segs: 40, max_bytes: 100 << 20 };
/// 多久没连接的设备，记录会被删掉
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Clone, Copy)]
struct Seg {
    first: u64,
    lines: u32,
    bytes: u64,
}

struct Proc {
    seq: u64,
    pid: u32,
    name: String,
}

/// 新写入的一批日志
pub struct Batch {
    pub first: u64,
    pub lines: Vec<String>,
}

/// 查询结果：按序号升序；`edge` 表示这个方向已经扫到头
#[derive(Default)]
pub struct Page {
    pub seqs: Vec<u64>,
    pub lines: Vec<String>,
    pub edge: bool,
}

struct Inner {
    segs: VecDeque<Seg>,
    file: Option<std::fs::File>,
    next: u64,
    procs: Vec<Proc>,
    procs_ver: u64,
    /// 最后一行的时间，以及末尾同一时间的那些行（重连后用来去重）
    tail_ts: String,
    tail: Vec<String>,
}

/// 一台设备的日志记录：若干个按首行序号命名的文本文件
pub struct Store {
    dir: PathBuf,
    lim: Limits,
    inner: Mutex<Inner>,
    tx: broadcast::Sender<Arc<Batch>>,
    online: watch::Sender<bool>,
    /// 打开时已有的记录到这个序号为止
    boot_next: u64,
    old_procs: OnceLock<Vec<Proc>>,
}

impl Store {
    fn open(dir: PathBuf, lim: Limits) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        let mut firsts: Vec<(u64, u64)> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let first = e.file_name().to_str()?.strip_suffix(".log")?.parse().ok()?;
                Some((first, e.metadata().ok()?.len()))
            })
            .collect();
        firsts.sort_unstable();
        let mut segs = VecDeque::new();
        let (mut tail_ts, mut tail) = (String::new(), Vec::new());
        for (i, &(first, bytes)) in firsts.iter().enumerate() {
            let lines = match firsts.get(i + 1) {
                Some(&(next, _)) => (next - first).min(u32::MAX as u64) as u32,
                None => {
                    // 最后一段：数行数，丢掉没写完的半行
                    let path = dir.join(seg_name(first));
                    let data = std::fs::read(&path).unwrap_or_default();
                    let keep = data.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
                    if keep < data.len() {
                        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path) {
                            let _ = f.set_len(keep as u64);
                        }
                    }
                    let text = String::from_utf8_lossy(&data[..keep]);
                    for line in text.lines() {
                        note_tail(&mut tail_ts, &mut tail, line);
                    }
                    text.lines().count() as u32
                }
            };
            segs.push_back(Seg { first, lines, bytes });
        }
        let next = segs.back().map_or(0, |s| s.first + s.lines as u64);
        Store {
            dir,
            lim,
            inner: Mutex::new(Inner { segs, file: None, next, procs: Vec::new(), procs_ver: 0, tail_ts, tail }),
            tx: broadcast::channel(256).0,
            online: watch::channel(false).0,
            boot_next: next,
            old_procs: OnceLock::new(),
        }
    }

    pub fn next(&self) -> u64 {
        self.inner.lock().unwrap().next
    }

    /// 最后一行的时间与同一时间的行
    fn tail(&self) -> Option<(String, Vec<String>)> {
        let g = self.inner.lock().unwrap();
        (!g.tail_ts.is_empty()).then(|| (g.tail_ts.clone(), g.tail.clone()))
    }

    /// 追加一批日志并通知正在看的面板
    fn append(&self, lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let g = &mut *g;
        let first = g.next;
        let mut pending: Vec<u8> = Vec::new();
        for line in &lines {
            let full = g.segs.back().is_none_or(|s| s.lines >= self.lim.seg_lines || s.bytes >= self.lim.seg_bytes);
            if full || g.file.is_none() {
                flush(&mut g.file, &mut pending);
                if full {
                    g.segs.push_back(Seg { first: g.next, lines: 0, bytes: 0 });
                    self.prune(&mut g.segs);
                }
                let path = self.dir.join(seg_name(g.segs.back().unwrap().first));
                g.file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok();
            }
            pending.extend_from_slice(line.as_bytes());
            pending.push(b'\n');
            let seg = g.segs.back_mut().unwrap();
            seg.lines += 1;
            seg.bytes += line.len() as u64 + 1;
            if let Some((pid, name)) = start_proc(line) {
                g.procs.push(Proc { seq: g.next, pid, name: name.to_string() });
                g.procs_ver += 1;
            }
            note_tail(&mut g.tail_ts, &mut g.tail, line);
            g.next += 1;
        }
        flush(&mut g.file, &mut pending);
        if g.procs.len() > 50_000 {
            g.procs.drain(..10_000);
        }
        let _ = self.tx.send(Arc::new(Batch { first, lines }));
    }

    /// 超出上限时删掉最旧的段
    fn prune(&self, segs: &mut VecDeque<Seg>) {
        while segs.len() > 1 && (segs.len() > self.lim.max_segs || segs.iter().map(|s| s.bytes).sum::<u64>() > self.lim.max_bytes) {
            if let Some(old) = segs.pop_front() {
                let _ = std::fs::remove_file(self.dir.join(seg_name(old.first)));
            }
        }
    }

    fn snapshot(&self) -> Vec<Seg> {
        self.inner.lock().unwrap().segs.iter().copied().collect()
    }

    fn read(&self, seg: &Seg) -> String {
        let data = std::fs::read(self.dir.join(seg_name(seg.first))).unwrap_or_default();
        String::from_utf8(data).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    }

    /// 从 `before`（不含）往前找最多 `limit` 行
    pub fn scan_back(&self, f: &Filter, app: &AppPids, before: u64, limit: usize) -> Page {
        let mut out = Page { edge: true, ..Default::default() };
        let mut low = String::new();
        'segs: for seg in self.snapshot().iter().rev() {
            if seg.first >= before {
                continue;
            }
            let text = self.read(seg);
            let lines: Vec<&str> = text.lines().take(seg.lines as usize).collect();
            let n = (lines.len() as u64).min(before - seg.first) as usize;
            for i in (0..n).rev() {
                let seq = seg.first + i as u64;
                if seq < f.floor {
                    break 'segs;
                }
                if f.test(seq, lines[i], &mut low, app) {
                    if out.lines.len() >= limit {
                        out.edge = false;
                        break 'segs;
                    }
                    out.seqs.push(seq);
                    out.lines.push(lines[i].to_string());
                }
            }
        }
        out.seqs.reverse();
        out.lines.reverse();
        out
    }

    /// 从 `from`（含）往后找到 `upto`（不含），最多 `limit` 行
    pub fn scan_fwd(&self, f: &Filter, app: &AppPids, from: u64, upto: u64, limit: usize) -> Page {
        let mut out = Page { edge: true, ..Default::default() };
        let mut low = String::new();
        let from = from.max(f.floor);
        'segs: for seg in self.snapshot().iter() {
            if seg.first + seg.lines as u64 <= from {
                continue;
            }
            if seg.first >= upto {
                break;
            }
            let text = self.read(seg);
            for (i, line) in text.lines().take(seg.lines as usize).enumerate() {
                let seq = seg.first + i as u64;
                if seq < from {
                    continue;
                }
                if seq >= upto {
                    break 'segs;
                }
                if f.test(seq, line, &mut low, app) {
                    if out.lines.len() >= limit {
                        out.edge = false;
                        break 'segs;
                    }
                    out.seqs.push(seq);
                    out.lines.push(line.to_string());
                }
            }
        }
        out
    }

    /// 打开之前已有的记录里的进程启动信息（第一次用到时扫描一遍）
    fn old_procs(&self) -> &Vec<Proc> {
        self.old_procs.get_or_init(|| {
            let mut out = Vec::new();
            for seg in self.snapshot().iter().filter(|s| s.first < self.boot_next) {
                let text = self.read(seg);
                for (i, line) in text.lines().take(seg.lines as usize).enumerate() {
                    let seq = seg.first + i as u64;
                    if seq >= self.boot_next {
                        break;
                    }
                    if let Some((pid, name)) = start_proc(line) {
                        out.push(Proc { seq, pid, name: name.to_string() });
                    }
                }
            }
            out
        })
    }

    /// 更新应用历次启动的进程号（没有新的进程启动时什么也不做）
    fn fill_app(&self, pkg: &str, app: &mut AppPids) {
        let old = self.old_procs();
        let g = self.inner.lock().unwrap();
        if app.ver == g.procs_ver + 1 {
            return;
        }
        app.hist.clear();
        for p in old.iter().chain(g.procs.iter()) {
            app.hist.entry(p.pid).or_default().push((p.seq, is_pkg_proc(&p.name, pkg)));
        }
        app.ver = g.procs_ver + 1;
    }
}

fn seg_name(first: u64) -> String {
    format!("{first:012}.log")
}

fn flush(file: &mut Option<std::fs::File>, pending: &mut Vec<u8>) {
    if let Some(f) = file {
        if !pending.is_empty() && f.write_all(pending).is_err() {
            tracing::warn!("device log: write failed");
        }
    }
    pending.clear();
}

/// 记下末尾同一时间的行
fn note_tail(tail_ts: &mut String, tail: &mut Vec<String>, line: &str) {
    let Some(p) = parse(line) else { return };
    if p.ts != tail_ts {
        tail_ts.clear();
        tail_ts.push_str(p.ts);
        tail.clear();
    }
    if tail.len() < 500 {
        tail.push(line.to_string());
    }
}

// ---------------------------------------------------------------- 后台记录

/// 各设备的日志记录与记录任务
#[derive(Default)]
pub struct Hub {
    stores: Mutex<HashMap<String, Arc<Store>>>,
    /// 设备标识 → (正在用的 serial, 记录任务)
    tasks: Mutex<HashMap<String, (String, tokio::task::JoinHandle<()>)>>,
}

/// 设备的稳定标识：无线设备用 ro.serialno，USB 与无线共用一份记录
fn device_key(st: &AppState, serial: &str) -> String {
    st.uids.lock().unwrap().get(serial).cloned().unwrap_or_else(|| serial.to_string())
}

fn root(st: &AppState) -> PathBuf {
    st.cfg.data_dir.join("devlogs")
}

/// 取得设备的日志记录，并确保它正在被记录
pub async fn ensure(st: &Arc<AppState>, serial: &str) -> Arc<Store> {
    let key = device_key(st, serial);
    if st.logs.stores.lock().unwrap().len() > 32 {
        // 记录只保留有限几台；打开的设备把它的记录留到最前，其它按（重新打开的）先后淘汰
        let mut stores = st.logs.stores.lock().unwrap();
        if let Some(s) = stores.remove(&key) {
            stores.insert(key.clone(), s);
        }
        while stores.len() > 32 {
            let Some(old) = stores.keys().next().cloned() else { break };
            stores.remove(&old);
            if let Some((_, task)) = st.logs.tasks.lock().unwrap().remove(&old) {
                task.abort();
            }
        }
    }
    let found = st.logs.stores.lock().unwrap().get(&key).cloned();
    let store = match found {
        Some(s) => s,
        None => {
            let name: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
            let dir = root(st).join(name);
            let opened = tokio::task::spawn_blocking(move || Arc::new(Store::open(dir, LIMITS))).await.expect("open device log");
            st.logs.stores.lock().unwrap().entry(key.clone()).or_insert(opened).clone()
        }
    };
    // 先选好调试工具（要等设备列表），再拿任务表的锁
    let tool = if crate::ios::matches(serial) {
        Tool::Ios(Some(st.clone()))
    } else {
        Tool::for_device(st, serial).await
    };
    let mut tasks = st.logs.tasks.lock().unwrap();
    // 无线设备重连后 serial 会变（同一个 uid）：记录任务跟着换到新的 serial
    let stale = tasks.get(&key).is_some_and(|t| t.0 != serial);
    if stale || !tasks.get(&key).is_some_and(|t| !t.1.is_finished()) {
        if let Some((_, old)) = tasks.get(&key).filter(|_| stale) {
            old.abort();
        }
        let task = tokio::spawn(record(tool.clone(), serial.to_string(), store.clone()));
        tasks.insert(key, (serial.to_string(), task));
    }
    store
}

/// 后台任务：已连接的设备都开始记录，断开的停掉
pub async fn keeper(st: Arc<AppState>) {
    let dir = root(&st);
    let _ = tokio::task::spawn_blocking(move || remove_stale(&dir)).await;
    loop {
        if let Ok(list) = crate::local_devices(&st).await {
            let online: Vec<&adb::Device> = list.iter().filter(|d| d.state == "device").collect();
            {
                let stores = st.logs.stores.lock().unwrap();
                st.logs.tasks.lock().unwrap().retain(|key, (serial, task)| {
                    let keep = online.iter().any(|d| d.serial == *serial || d.also.contains(serial));
                    if !keep {
                        task.abort();
                        if let Some(s) = stores.get(key) {
                            s.online.send_replace(false);
                        }
                    }
                    keep
                });
            }
            for d in online {
                let store = ensure(&st, &d.serial).await;
                store.online.send_if_modified(|v| !std::mem::replace(v, true));
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// 删掉很久没连接的设备的记录
fn remove_stale(root: &Path) {
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let newest = std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.metadata().ok()?.modified().ok())
            .max()
            .or_else(|| dir.metadata().ok()?.modified().ok());
        if newest.and_then(|t| t.elapsed().ok()).is_some_and(|age| age > KEEP) {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

/// 读取设备日志和进程信息用的调试工具：安卓用 adb，鸿蒙用 hdc，iOS 用 syslog_relay
#[derive(Clone)]
enum Tool {
    Adb(PathBuf),
    Hdc(PathBuf),
    Ios(Option<Arc<AppState>>),
}

impl Tool {
    /// 按设备类型选择；查不到设备类型时按安卓处理
    async fn for_device(st: &AppState, serial: &str) -> Self {
        if crate::ios::matches(serial) {
            return Self::Ios(None);
        }
        match (crate::is_harmony(st, serial).await, crate::hdc::path()) {
            (true, Some(hdc)) => Self::Hdc(hdc),
            _ => Self::Adb(st.cfg.adb.clone()),
        }
    }

    /// 持续输出设备日志的命令：安卓是 `logcat -v threadtime`，鸿蒙是 `hilog`（不能从指定时间开始，从缓冲区开头输出）
    fn log_command(&self, serial: &str, extra: &[&str]) -> Option<tokio::process::Command> {
        match self {
            Self::Adb(path) => {
                let mut c = adb::command(path);
                c.args(["-s", serial, "logcat", "-v", "threadtime"]).args(extra);
                Some(c)
            }
            Self::Hdc(path) => {
                let mut c = crate::hdc::command(path);
                c.args(["-t", serial, "shell", "hilog"]);
                Some(c)
            }
            Self::Ios(_) => None,
        }
    }

    /// 在设备上执行一条查询命令
    async fn shell(&self, serial: &str, cmd: &str) -> Result<String, String> {
        match self {
            Self::Adb(path) => adb::run(path, &["-s", serial, "shell", cmd]).await,
            Self::Hdc(path) => crate::hdc::shell(path, serial, cmd, Duration::from_secs(20)).await,
            Self::Ios(_) => Err("shell is unavailable on iOS".into()),
        }
    }
}

async fn record(tool: Tool, serial: String, store: Arc<Store>) {
    loop {
        record_once(&tool, &serial, &store).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// 跑一次设备的日志命令（logcat / hilog / iOS syslog_relay）直到它退出：有记录时从上次的时间接着读，否则读出设备上的整个缓冲区
async fn record_once(tool: &Tool, serial: &str, store: &Store) {
    if let Tool::Ios(Some(st)) = tool {
        let mut got = 0usize;
        let mut batch: Vec<String> = Vec::new();
        let mut last_flush = Instant::now();
        let _ = crate::ios::logs::stream_device(st.clone(), serial.to_string(), |line| {
            if got == 0 {
                batch.push(format!("--------- {} ---------", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
                store.online.send_replace(true);
            }
            got += 1;
            batch.push(line);
            if batch.len() >= 120 || last_flush.elapsed() >= Duration::from_millis(150) {
                store.append(std::mem::take(&mut batch));
                last_flush = Instant::now();
            }
            true
        })
        .await;
        if !batch.is_empty() {
            store.append(batch);
        }
        return;
    }
    let resume = store.tail();
    let mut variants: Vec<Vec<&str>> = vec![vec![]];
    if let Some((ts, _)) = &resume {
        variants.insert(0, vec!["-T", ts]);
    }
    for (i, extra) in variants.iter().enumerate() {
        let Some(mut spawned) = tool.log_command(serial, extra) else { return };
        let spawned = spawned
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let Ok(mut child) = spawned else { return };
        let Some(stdout) = child.stdout.take() else { return };
        let mut rd = BufReader::new(stdout);
        let started = Instant::now();
        let mut skip = resume.as_ref();
        let mut got = 0usize;
        let mut batch: Vec<String> = Vec::new();
        let mut buf = Vec::new();
        let mut tick = tokio::time::interval(Duration::from_millis(150));
        loop {
            tokio::select! {
                r = rd.read_until(b'\n', &mut buf) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                        buf.clear();
                        if line.is_empty() || line.starts_with("--------- beginning of ") {
                            continue;
                        }
                        if let Some((ts, tail)) = skip {
                            // 设备会重新给出上次已经记下的那几行：跳过它们，越过之后正常记录
                            // （设备缓冲区很大时读完可能超过几秒，所以按内容判断而不是按时间）
                            if already_recorded(&line, ts, tail) && got == 0 {
                                continue;
                            }
                            skip = None;
                        }
                        if got == 0 {
                            batch.push(format!("--------- {} ---------", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
                            store.online.send_replace(true);
                        }
                        got += 1;
                        batch.push(line);
                        if batch.len() >= 400 {
                            store.append(std::mem::take(&mut batch));
                        }
                    }
                },
                _ = tick.tick() => store.append(std::mem::take(&mut batch)),
            }
        }
        store.append(batch);
        let _ = child.wait().await;
        // 个别旧系统不支持 -T <时间>：马上退出且什么也没输出时改用普通模式
        if got > 0 || i + 1 == variants.len() || started.elapsed() > Duration::from_secs(3) {
            return;
        }
    }
}

/// 重连后设备重新输出的旧日志：比上次最后一行早，或者同一时间且已经记过
fn already_recorded(line: &str, tail_ts: &str, tail: &[String]) -> bool {
    let Some(p) = parse(line) else { return true };
    // 跨年时月份回到 01，不算更早
    let wrapped = tail_ts.starts_with("12") && p.ts.starts_with("01");
    (p.ts < tail_ts && !wrapped) || (p.ts == tail_ts && tail.iter().any(|l| l == line))
}

// ---------------------------------------------------------------- 面板连接

pub async fn run(st: Arc<AppState>, serial: String, socket: WebSocket, v2: bool) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out, mut out_rx) = mpsc::channel::<Message>(64);
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if ws_tx.send(m).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });
    let store = ensure(&st, &serial).await;
    if v2 {
        session(&st, &serial, store, &out, &mut ws_rx).await;
    } else {
        legacy(&st, &serial, store, &out, &mut ws_rx).await;
    }
    drop(out);
    let _ = writer.await;
}

fn page_json(g: u64, dir: &str, p: Page) -> Value {
    json!({"type":"page","g":g,"dir":dir,"l":p.lines,"q":p.seqs})
}

/// 在阻塞线程里查询记录
async fn query<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn session(st: &Arc<AppState>, serial: &str, store: Arc<Store>, out: &Out, ws_rx: &mut SplitStream<WebSocket>) {
    let tool = if crate::ios::matches(serial) {
        Tool::Ios(Some(st.clone()))
    } else {
        Tool::for_device(st, serial).await
    };
    let mut rx = store.tx.subscribe();
    let mut online = store.online.subscribe();
    let is_online = *online.borrow_and_update();
    if !send(out, json!({"type":"hello","v":2,"online":is_online})).await {
        return;
    }
    let mut f = Arc::new(Filter::default());
    let mut app = Arc::new(AppPids::default());
    let mut g = 0u64;
    // 是否推送新日志，以及下一条要推送的序号
    let mut live = false;
    let mut next = 0u64;
    let mut running = false;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            m = ws_rx.next() => {
                let Some(Ok(m)) = m else { return };
                let Message::Text(t) = m else {
                    if matches!(m, Message::Close(_)) {
                        return;
                    }
                    continue;
                };
                let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                let limit = v["limit"].as_u64().unwrap_or(600).clamp(1, 5000) as usize;
                match v["t"].as_str() {
                    Some("view") => {
                        g = v["g"].as_u64().unwrap_or(0);
                        let mut nf = serde_json::from_value::<Filter>(v.clone()).unwrap_or_default().normalize();
                        if v["clear"].as_bool() == Some(true) {
                            nf.floor = store.next();
                        }
                        let mut na = AppPids::default();
                        if !nf.pkg.is_empty() {
                            na.live = pidof(&tool, serial, &nf.pkg).await;
                        }
                        running = !na.live.is_empty();
                        let around = v["around"].as_u64();
                        let (s, nf2) = (store.clone(), nf.clone());
                        let Some((na, page, top, end, upto)) = query(move || {
                            if !nf2.pkg.is_empty() {
                                s.fill_app(&nf2.pkg, &mut na);
                            }
                            let upto = s.next();
                            match around {
                                Some(c) => {
                                    let mut back = s.scan_back(&nf2, &na, c + 1, limit / 2 + 1);
                                    let fwd = s.scan_fwd(&nf2, &na, c + 1, upto, limit / 2);
                                    let (top, end) = (back.edge, fwd.edge);
                                    back.seqs.extend(fwd.seqs);
                                    back.lines.extend(fwd.lines);
                                    (na, back, top, end, upto)
                                }
                                None => {
                                    let back = s.scan_back(&nf2, &na, upto, limit);
                                    let top = back.edge;
                                    (na, back, top, true, upto)
                                }
                            }
                        }).await else { return };
                        live = end;
                        next = upto;
                        let mut msg = page_json(g, "init", page);
                        msg["top"] = json!(top);
                        msg["end"] = json!(end);
                        msg["floor"] = json!(nf.floor);
                        msg["pkg"] = json!(nf.pkg);
                        msg["running"] = json!(running);
                        f = Arc::new(nf);
                        app = Arc::new(na);
                        if !send(out, msg).await {
                            return;
                        }
                    }
                    Some("more") if v["g"].as_u64() == Some(g) => {
                        let from = v["from"].as_u64().unwrap_or(0);
                        let up = v["dir"].as_str() == Some("up");
                        let (s, f2, a2) = (store.clone(), f.clone(), app.clone());
                        let Some((page, upto)) = query(move || {
                            let upto = s.next();
                            (if up { s.scan_back(&f2, &a2, from, limit) } else { s.scan_fwd(&f2, &a2, from + 1, upto, limit) }, upto)
                        }).await else { return };
                        let edge = page.edge;
                        let mut msg = page_json(g, if up { "up" } else { "down" }, page);
                        if up {
                            msg["top"] = json!(edge);
                        } else {
                            msg["end"] = json!(edge);
                            if edge {
                                live = true;
                                next = upto;
                            }
                        }
                        if !send(out, msg).await {
                            return;
                        }
                    }
                    Some("detach") => live = false,
                    Some("top") => {
                        let msg = match foreground(&tool, serial).await {
                            Some(p) => json!({"type":"top","pkg":p}),
                            None => json!({"type":"notice","msg":tr!("没有识别到前台应用", "No foreground app found")}),
                        };
                        if !send(out, msg).await {
                            return;
                        }
                    }
                    _ => {}
                }
            }
            b = rx.recv() => {
                let b = match b {
                    Ok(b) => b,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                let end = b.first + b.lines.len() as u64;
                if !live || end <= next {
                    continue;
                }
                if !f.pkg.is_empty() {
                    store.fill_app(&f.pkg, Arc::make_mut(&mut app));
                }
                // 没跟上广播时，缺的那段从记录里补
                let mut page = if b.first > next {
                    let (s, f2, a2, to) = (store.clone(), f.clone(), app.clone(), b.first);
                    let Some(p) = query(move || s.scan_fwd(&f2, &a2, next, to, usize::MAX)).await else { return };
                    p
                } else {
                    Page::default()
                };
                let mut low = String::new();
                for (i, line) in b.lines.iter().enumerate() {
                    let seq = b.first + i as u64;
                    if seq >= next && f.test(seq, line, &mut low, &app) {
                        page.seqs.push(seq);
                        page.lines.push(line.clone());
                    }
                }
                next = end;
                if !page.lines.is_empty() && !send(out, json!({"type":"lines","g":g,"l":page.lines,"q":page.seqs})).await {
                    return;
                }
            }
            _ = tick.tick(), if !f.pkg.is_empty() => {
                let pids = pidof(&tool, serial, &f.pkg).await;
                let now = !pids.is_empty();
                let known = Arc::make_mut(&mut app);
                for p in pids {
                    if !known.live.contains(&p) {
                        known.live.push(p);
                    }
                }
                if now != running {
                    running = now;
                    if !send(out, json!({"type":"app","pkg":f.pkg,"running":running})).await {
                        return;
                    }
                }
            }
            r = online.changed() => {
                if r.is_err() {
                    return;
                }
                let on = *online.borrow_and_update();
                if !send(out, json!({"type":"state","online":on})).await {
                    return;
                }
            }
        }
    }
}

/// 导出符合条件的全部日志（`spec` 是 JSON 形式的过滤条件）
pub async fn export(st: &Arc<AppState>, serial: &str, spec: &str) -> Vec<u8> {
    let f = serde_json::from_str::<Filter>(spec).unwrap_or_default().normalize();
    let store = ensure(st, serial).await;
    let mut app = AppPids::default();
    if !f.pkg.is_empty() {
        let tool = if crate::ios::matches(serial) {
            Tool::Ios(Some(st.clone()))
        } else {
            Tool::for_device(st, serial).await
        };
        app.live = pidof(&tool, serial, &f.pkg).await;
    }
    query(move || {
        if !f.pkg.is_empty() {
            store.fill_app(&f.pkg, &mut app);
        }
        let mut text = store.scan_fwd(&f, &app, 0, store.next(), usize::MAX).lines.join("\n");
        text.push('\n');
        text.into_bytes()
    })
    .await
    .unwrap_or_default()
}

// ---------------------------------------------------------------- 旧协议

async fn legacy(st: &Arc<AppState>, serial: &str, store: Arc<Store>, out: &Out, ws_rx: &mut SplitStream<WebSocket>) {
    let tool = if crate::ios::matches(serial) {
        Tool::Ios(Some(st.clone()))
    } else {
        Tool::for_device(st, serial).await
    };
    let serial = serial.to_string();
    let (pkg_tx, pkg_rx) = watch::channel(String::new());
    let (lv_tx, lv_rx) = watch::channel(0u8);
    let stream = legacy_stream(store, out.clone(), lv_rx);
    let pids = track_pids(tool.clone(), serial.clone(), pkg_rx, out.clone());
    let input = async {
        while let Some(Ok(m)) = ws_rx.next().await {
            let Message::Text(t) = m else {
                if matches!(m, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
            match v.get("t").and_then(|x| x.as_str()) {
                Some("lv") => {
                    let min = v.get("min").and_then(Value::as_u64).unwrap_or(0).min(5) as u8;
                    let _ = lv_tx.send(min);
                    continue;
                }
                Some("pkg") => {}
                _ => continue,
            }
            let mut name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if name == "@top" {
                match foreground(&tool, &serial).await {
                    Some(p) => name = p,
                    None => {
                        send(out, json!({"type":"notice","msg":tr!("没有识别到前台应用", "No foreground app found")})).await;
                        continue;
                    }
                }
            }
            if !name.is_empty() && !valid_pkg(&name) {
                send(out, json!({"type":"notice","msg":tr!("包名格式不正确", "Invalid package name")})).await;
                continue;
            }
            let _ = pkg_tx.send(name);
        }
    };
    tokio::select! {
        _ = stream => {},
        _ = pids => {},
        _ = input => {},
    }
}

/// 先发最近 20000 行，再持续发新日志；设备断开时结束
async fn legacy_stream(store: Arc<Store>, out: Out, mut lv: watch::Receiver<u8>) {
    let mut rx = store.tx.subscribe();
    let mut online = store.online.subscribe();
    let mut f = Filter { lv: *lv.borrow_and_update(), ..Default::default() };
    let none = AppPids::default();
    let (s, f2) = (store.clone(), f.clone());
    let Some((page, mut next)) = query(move || {
        let upto = s.next();
        (s.scan_back(&f2, &AppPids::default(), upto, 20_000), upto)
    })
    .await
    else {
        return;
    };
    for chunk in page.lines.chunks(400) {
        if !send(&out, json!({"type":"lines","l":chunk})).await {
            return;
        }
    }
    let mut low = String::new();
    loop {
        tokio::select! {
            b = rx.recv() => {
                let b = match b {
                    Ok(b) => b,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return,
                };
                let l: Vec<&String> = b.lines.iter().enumerate().filter(|(i, line)| {
                    let seq = b.first + *i as u64;
                    seq >= next && f.test(seq, line, &mut low, &none)
                }).map(|(_, line)| line).collect();
                next = next.max(b.first + b.lines.len() as u64);
                if !l.is_empty() && !send(&out, json!({"type":"lines","l":l})).await {
                    return;
                }
            }
            r = lv.changed() => {
                if r.is_err() {
                    return;
                }
                f.lv = *lv.borrow_and_update();
            }
            r = online.changed() => {
                if r.is_err() {
                    return;
                }
                if !*online.borrow_and_update() {
                    send(&out, json!({"type":"end","msg":tr!("日志已结束（设备可能已断开）", "Log ended (device may be disconnected)")})).await;
                    return;
                }
            }
        }
    }
}

/// 应用过滤：每 2 秒刷新一次包名对应的进程号，变化时通知浏览器
async fn track_pids(tool: Tool, serial: String, mut rx: watch::Receiver<String>, out: Out) {
    let mut last: (String, Vec<u32>) = (String::new(), Vec::new());
    loop {
        let pkg = rx.borrow_and_update().clone();
        let pids = if pkg.is_empty() { Vec::new() } else { pidof(&tool, &serial, &pkg).await };
        if (&pkg, &pids) != (&last.0, &last.1) {
            if !send(&out, json!({"type":"filter","pkg":pkg,"pids":pids})).await {
                return;
            }
            last = (pkg, pids);
        }
        tokio::select! {
            r = rx.changed() => if r.is_err() { return },
            _ = tokio::time::sleep(Duration::from_secs(2)) => {},
        }
    }
}

async fn pidof(tool: &Tool, serial: &str, pkg: &str) -> Vec<u32> {
    if let Tool::Ios(Some(st)) = tool {
        return crate::ios::logs::pidof(st, serial, pkg).await;
    }
    // 已校验包名只含 [A-Za-z0-9._:]，可安全拼进设备端 shell
    match tool.shell(serial, &format!("pidof {pkg}")).await {
        Ok(o) => o.split_whitespace().filter_map(|t| t.parse().ok()).collect(),
        Err(_) => Vec::new(),
    }
}

/** 当前前台应用的包名（给文件管理定位应用目录用）；识别不到时返回 None */
pub async fn foreground_pkg(st: &AppState, serial: &str) -> Option<String> {
    if crate::ios::matches(serial) {
        return crate::ios::logs::foreground(st, serial).await;
    }
    let tool = Tool::for_device(st, serial).await;
    foreground(&tool, serial).await
}

async fn foreground(tool: &Tool, serial: &str) -> Option<String> {
    if let Tool::Ios(Some(st)) = tool {
        return crate::ios::logs::foreground(st, serial).await;
    }
    if let Tool::Hdc(_) = tool {
        return foreground_harmony(&tool.shell(serial, "aa dump -a").await.ok()?);
    }
    for cmd in [
        "dumpsys activity activities | grep -E 'ResumedActivity|mFocusedApp'",
        "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'",
    ] {
        if let Ok(o) = tool.shell(serial, cmd).await {
            if let Some(p) = o.lines().find_map(component_pkg) {
                return Some(p);
            }
        }
    }
    None
}

/// 鸿蒙的任务列表（`aa dump -a`）：状态为 FOREGROUND 的那个应用
pub(crate) fn foreground_harmony(out: &str) -> Option<String> {
    let mut bundle = None;
    for line in out.lines() {
        if let Some(b) = line.trim().strip_prefix("bundle name [") {
            bundle = b.strip_suffix(']');
        }
        if line.contains("state #FOREGROUND") {
            return bundle.filter(|b| valid_pkg(b)).map(str::to_string);
        }
    }
    None
}

/// 从 "ActivityRecord{1a2b u0 com.foo.bar/.MainActivity t6}" 之类的行中取出包名
fn component_pkg(line: &str) -> Option<String> {
    line.split_whitespace().find_map(|tok| {
        let tok = tok.trim_matches(|c| c == '{' || c == '}');
        let (p, _) = tok.split_once('/')?;
        (p.contains('.') && valid_pkg(p)).then(|| p.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harmony_lines() {
        // hilog 的行与 logcat 的列一致，只是标签里多了域名
        let p = parse("12-03 20:27:04.174   557   557 W I02C01/hmos_cust_carrier_mount/CustCarrierMount: MountCarrierToShared start").unwrap();
        assert_eq!((p.ts, p.pid, p.lv), ("12-03 20:27:04.174", 557, 3));
        assert_eq!(p.tag, "I02C01/hmos_cust_carrier_mount/CustCarrierMount");
        let dump = "User ID #100\n  current mission lists:{\n    Mission ID #62  mission name [#x]  lockedState #0\n      AbilityRecord ID #158\n        app name [com.huawei.hmos.settings]\n        main name [com.huawei.hmos.settings.MainAbility]\n        bundle name [com.huawei.hmos.settings]\n        ability type [PAGE]\n        state #BACKGROUND  start time [58940]\n      ExtensionRecords:\n        uri [/y]\n      AbilityRecord ID #50   state #ACTIVE   start time [24840]\n      main name [AiDataServiceAbility]\n      bundle name [com.huawei.hmos.aidataservice]\n      ability type [SERVICE]\n      app state #FOREGROUND\n";
        assert_eq!(foreground_harmony(dump).as_deref(), Some("com.huawei.hmos.aidataservice"));
        assert_eq!(foreground_harmony("nothing"), None);
    }

    #[test]
    fn pkg() {
        assert_eq!(
            component_pkg("  topResumedActivity=ActivityRecord{1a2b u0 com.android.launcher3/.uioverrides.QuickstepLauncher t6}").as_deref(),
            Some("com.android.launcher3")
        );
        assert_eq!(component_pkg("  mCurrentFocus=Window{abc u0 com.x.y/com.x.y.Main}").as_deref(), Some("com.x.y"));
        assert_eq!(component_pkg("mFocusedApp=null"), None);
        assert!(!valid_pkg("com.x;rm -rf"));
        assert!(valid_pkg("com.x.y:remote"));
    }

    #[test]
    fn levels() {
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 I ActivityManager: start"), Some(2));
        assert_eq!(line_level(" 12-20 15:04:05.123  1234  1250 V Foo: x"), Some(0));
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 D Foo: x"), Some(1));
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 W Foo: x"), Some(3));
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 E Foo: x"), Some(4));
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 F libc: fatal"), Some(5));
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 A libc: assert"), Some(5));
        assert_eq!(line_level("--------- beginning of main"), None);
        assert_eq!(line_level("12-20 15:04:05.123  1234  1250 X Foo: x"), None);
        assert_eq!(line_level("-1-1 1 1 error"), None);
        assert_eq!(line_level(""), None);
    }

    #[test]
    fn parses_tag_and_time() {
        let p = parse("12-20 15:04:05.123  1234  1250 I ActivityManager: Start proc 77:com.x/u0a1 for top").unwrap();
        assert_eq!((p.ts, p.pid, p.lv, p.tag), ("12-20 15:04:05.123", 1234, 2, "ActivityManager"));
        assert_eq!(parse("12-20 15:04:05.123  1  2 D My Tag  : a: b").unwrap().tag, "My Tag");
        assert_eq!(parse("12-20 15:04:05.123  1  2 D Empty:").unwrap().tag, "Empty");
        assert_eq!(start_proc("x Start proc 77:com.x:push/u0a1 for service"), Some((77, "com.x:push")));
        assert_eq!(start_proc("Start proc com.x for activity"), None);
    }

    fn line(i: u64, pid: u32, lv: char, tag: &str, msg: &str) -> String {
        format!("11-30 10:{:02}:{:02}.000 {pid:5} {pid:5} {lv} {tag:<8}: {msg}", i / 60 % 60, i % 60)
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("db-logcat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    const SMALL: Limits = Limits { seg_lines: 10, seg_bytes: 1 << 20, max_segs: 3, max_bytes: 1 << 20 };

    fn spec(v: Value) -> Filter {
        serde_json::from_value::<Filter>(v).unwrap().normalize()
    }

    #[test]
    fn store_rolls_prunes_and_reopens() {
        let dir = temp("roll");
        let s = Store::open(dir.clone(), SMALL);
        s.append((0..25).map(|i| line(i, 1, 'I', "T", &format!("m{i}"))).collect());
        assert_eq!(s.next(), 25);
        s.append((25..45).map(|i| line(i, 1, 'I', "T", &format!("m{i}"))).collect());
        // 只留最近 3 段：20..45
        let none = AppPids::default();
        let all = s.scan_fwd(&Filter::default(), &none, 0, s.next(), usize::MAX);
        assert_eq!((all.seqs.first().copied(), all.seqs.len(), all.edge), (Some(20), 25, true));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);

        // 重新打开：序号接着走，末尾的时间还在；没写完的半行被丢掉
        std::fs::OpenOptions::new().append(true).open(dir.join(seg_name(40))).unwrap().write_all(b"11-30 10:00:59.000 half").unwrap();
        let s = Store::open(dir.clone(), SMALL);
        assert_eq!(s.next(), 45);
        assert_eq!(s.tail().unwrap().0, "11-30 10:00:44.000");
        s.append(vec![line(45, 1, 'E', "T", "after")]);
        let back = s.scan_back(&Filter::default(), &none, s.next(), 2);
        assert_eq!((back.seqs.clone(), back.edge), (vec![44, 45], false));
        assert!(back.lines[1].ends_with("after"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scans_with_filters() {
        let dir = temp("scan");
        let s = Store::open(dir.clone(), LIMITS);
        let none = AppPids::default();
        let mut lines = vec!["--------- marker".to_string()];
        for i in 1..40u64 {
            let (lv, tag) = if i % 10 == 0 { ('E', "Crash") } else if i % 2 == 0 { ('D', "Unity") } else { ('I', "Net") };
            lines.push(line(i, 100 + (i % 3) as u32, lv, tag, &format!("Message {i}")));
        }
        s.append(lines);
        let q = |f: &Filter| s.scan_back(f, &none, s.next(), usize::MAX).seqs;
        assert_eq!(q(&Filter::default()).len(), 40);
        assert_eq!(q(&spec(json!({"lv": 4}))), vec![10, 20, 30]);
        assert_eq!(q(&spec(json!({"tags": ["UNI"]}))).len(), 16);
        assert_eq!(q(&spec(json!({"xtags": ["unity", "net"]}))), vec![10, 20, 30]);
        // 关键字不区分大小写；排除词把 message 30 去掉
        assert_eq!(q(&spec(json!({"inc": ["MESSAGE 3"], "exc": ["message 30"]}))), vec![3, 31, 32, 33, 34, 35, 36, 37, 38, 39]);
        assert_eq!(q(&spec(json!({"pids": [100], "lv": 4}))), vec![30]);
        assert_eq!(q(&spec(json!({"floor": 38}))), vec![38, 39]);
        // 分页：往前、往后、定位到某一行前后
        let up = s.scan_back(&Filter::default(), &none, 30, 5);
        assert_eq!((up.seqs, up.edge), (vec![25, 26, 27, 28, 29], false));
        let top = s.scan_back(&Filter::default(), &none, 3, 5);
        assert_eq!((top.seqs, top.edge), (vec![0, 1, 2], true));
        let down = s.scan_fwd(&Filter::default(), &none, 35, s.next(), 3);
        assert_eq!((down.seqs, down.edge), (vec![35, 36, 37], false));
        let end = s.scan_fwd(&Filter::default(), &none, 38, s.next(), 5);
        assert_eq!((end.seqs, end.edge), (vec![38, 39], true));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn app_filter_follows_process_starts() {
        let dir = temp("app");
        let s = Store::open(dir.clone(), LIMITS);
        s.append(vec![
            line(0, 500, 'I', "Other", "pid 500 is someone else"),
            line(1, 1, 'I', "ActivityManager", "Start proc 500:com.game/u0a1 for top-activity"),
            line(2, 500, 'E', "Unity", "crash"),
            line(3, 1, 'I', "ActivityManager", "Start proc 500:com.other/u0a2 for service"),
            line(4, 500, 'I', "Other", "reused pid"),
            line(5, 900, 'I', "Unity", "still running"),
        ]);
        // 重新打开后，之前的进程启动记录仍然可用
        let s2 = Store::open(dir.clone(), LIMITS);
        for store in [&s, &s2] {
            let mut app = AppPids { live: vec![900], ..Default::default() };
            store.fill_app("com.game", &mut app);
            let f = spec(json!({"pkg": "com.game"}));
            assert_eq!(store.scan_back(&f, &app, store.next(), usize::MAX).seqs, vec![1, 2, 5]);
        }
        assert!(is_pkg_proc("com.game:push", "com.game") && !is_pkg_proc("com.gamex", "com.game"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resume_skips_what_was_recorded() {
        let tail = vec![line(5, 1, 'I', "T", "a"), line(5, 1, 'I', "T", "b")];
        let ts = "11-30 10:00:05.000";
        assert!(already_recorded(&line(4, 1, 'I', "T", "old"), ts, &tail));
        assert!(already_recorded(&line(5, 1, 'I', "T", "b"), ts, &tail));
        assert!(!already_recorded(&line(5, 1, 'I', "T", "c"), ts, &tail));
        assert!(!already_recorded(&line(6, 1, 'I', "T", "new"), ts, &tail));
        assert!(!already_recorded("01-01 00:00:01.000  1  1 I T: new year", "12-31 23:59:59.000", &[]));
    }
}
