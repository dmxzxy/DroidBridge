//! 在鸿蒙手机上安装安卓应用。
//!
//! 鸿蒙系统不能直接安装 APK，要借助于手机上的安卓应用兼容容器（例如卓易通）。从 hdc 发起的调用带不上文件的读取授权，
//! 容器读不到文件；由系统“文件”应用交出的文件它才读得到。所以安装分三步：把 APK 放进“下载”，在“文件”应用里点一下它，
//! 再在安装确认页上点“继续安装”。
//! 自动操作只点指定应用里可以点击的指定控件；安装确认页上显示的应用名称还要和安装包里的一致。
//! 有一点对不上就停下来，让用户在手机上点完剩下的步骤；有人在操作手机时也让开。
//! AI 和插件发起的安装还受 AI 暂停约束；使用者在界面上发起的安装是人自己要做的，暂停期间照常进行。
//! 容器显示出来之后不发返回键和主页键，它们会把它切到后台；装完才回到桌面。

use crate::{hdc, mirror, AppState};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// 安卓应用兼容容器：鸿蒙手机上用来安装和运行安卓应用的应用
struct Container {
    /// 包名
    bundle: &'static str,
    /// 名称：中文、英文
    name: (&'static str, &'static str),
    /// 替容器显示安装确认的应用，以及它这一页上的几个控件
    installer: Installer,
    /// “继续安装”按钮的文字（按手机系统的语言；认不出的文字可以在这里补充）
    confirm: &'static [&'static str],
    /// 安装成功时结果一栏的文字
    done: &'static [&'static str],
    /// 安装失败时结果一栏的文字
    failed: &'static [&'static str],
}

/// 替容器显示安装确认页面的应用，以及这一页上几个控件的编号（编号里 `包名:id/` 后面的部分）
struct Installer {
    app: &'static str,
    /// 显示应用名称的控件
    app_name: &'static str,
    /// “继续安装”按钮
    confirm: &'static str,
    /// 显示“正在安装”“安装成功”“安装失败”的控件
    result: &'static str,
    /// 装完之后才出现的“完成”按钮
    finish: &'static str,
}

impl Installer {
    fn control(&self, name: &str) -> String {
        format!("{}:id/{name}", self.app)
    }
}

impl Container {
    /// 名称，随提示所用的语言
    fn label(&self) -> &'static str {
        if crate::i18n::is_en() {
            self.name.1
        } else {
            self.name.0
        }
    }
}

/// 已知的容器。安装流程只依赖这张表，增加别的容器时在这里加一项
const CONTAINERS: &[Container] = &[Container {
    bundle: "com.droi.tong",
    name: ("卓易通", "ZhuoyiTong"),
    installer: Installer {
        app: "com.huawei.appmarket",
        app_name: "head_app_name",
        confirm: "hidden_card_install_button_continue",
        result: "install_confirm_normal_loading_text",
        finish: "hidden_card_install_completed_button_completed",
    },
    confirm: &["继续安装", "Continue to install", "Continue installing"],
    done: &["安装成功", "Installed successfully", "Installation complete"],
    failed: &["安装失败", "Installation failed", "Install failed"],
}];

/// 系统“文件”应用：包名、入口；以及它里面“下载”入口的文字（按手机系统的语言；认不出的文字可以在这里补充）
const FILES_APP: (&str, &str) = ("com.huawei.hmos.files", "EntryAbility");
const DOWNLOADS: &[&str] = &["下载", "Downloads", "Download"];
/// 手机上“下载”对应的目录
const DOWNLOADS_DIR: &str = "/storage/media/100/local/files/Docs/Download";
/// 读取界面时在手机上临时存放的文件
const LAYOUT: &str = "/data/local/tmp/droidbridge-layout.json";

// 各项等待的时长（秒）
/// “文件”应用启动后出现“下载”
const LAUNCH_SECS: u64 = 10;
/// 进入“下载”后文件出现在列表里：系统的文件索引比文件本身晚几秒到十几秒更新
const LIST_SECS: u64 = 6;
/// 整个打开过程，列表里还没有文件时重新打开“文件”应用再看
const OPEN_SECS: u64 = 45;
/// 安装确认页出现；大一点的安装包要先查验几秒
const CONFIRM_SECS: u64 = 90;
/// 容器装完
const INSTALL_SECS: u64 = 900;
/// 点了控件之后等界面发生变化
const CHANGE_SECS: u64 = 6;
/// 安装页面不见这么久，就认为它已经关掉
const GONE_SECS: u64 = 5;
/// 整个安装（从传文件到装完）最多用这么久
const TOTAL_SECS: u64 = 1740;
/// 界面连续读不到这么多次就不再试
const READ_TRIES: usize = 4;
/// 结束了的安装记录保留这么久
const KEEP: Duration = Duration::from_secs(600);

/// APK 在哪里：电脑上，或者手机的“文档”目录里
#[derive(Clone, Copy)]
pub(crate) enum Apk<'a> {
    Local(&'a Path),
    Device(&'a str),
}

/// 这次安装是谁发起的
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum By {
    /// 使用者在界面上发起的：拖放、批量安装、文件面板。这是人自己要做的操作，AI 暂停期间照常进行
    User,
    /// AI 或者插件发起的：AI 暂停期间不做，进行到一半也要停下
    Agent,
}

// ---------------------------------------------------------------- 安装记录

/// 一次安装进行到哪一步
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// 登记了编号，文件还没开始传
    Queued,
    Pushing,
    Opening,
    Installing,
    Succeeded,
    Failed,
    /// 还没点“继续安装”就中断了
    Cancelled,
    /// 点过“继续安装”，却没有看到明确的结果
    Unknown,
}

impl State {
    fn running(self) -> bool {
        matches!(self, State::Queued | State::Pushing | State::Opening | State::Installing)
    }

    /// 给界面看的名字
    pub(crate) fn name(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Pushing => "pushing",
            State::Opening => "opening",
            State::Installing => "installing",
            State::Succeeded => "succeeded",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Unknown => "unknown",
        }
    }
}

struct Record {
    serial: String,
    /// 登记这次安装的一方；别的方面不能拿这个编号来用
    caller: Option<String>,
    state: State,
    msg: Option<String>,
    at: Instant,
}

/// 登记过的安装：编号 → 记录
static JOBS: LazyLock<Mutex<HashMap<String, Record>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 一次安装的进度记录，界面凭它的编号查询。
/// 安装还没结束就被放弃（请求方断开）时，离开作用域的那一刻记成中断
pub(crate) struct Job {
    id: String,
    state: State,
    /// 已经点过“继续安装”：之后中断的话，安装可能已经开始，结果无从得知
    confirmed: bool,
}

/// 编号不能用时的原因
#[derive(Debug, PartialEq)]
pub(crate) enum JobError {
    /// 没有登记过这个编号
    NotFound,
    /// 这个编号登记的是另一台设备
    OtherDevice,
    /// 登记它的不是查询的这一方
    OtherCaller,
    /// 这个编号已经用过
    Used,
}

/// 随机的一串十六进制数字
fn random_hex(bytes: usize) -> String {
    let mut out = vec![0u8; bytes];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut out);
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// 清掉过期的记录：结束了一段时间的，以及登记后一直没人用的
fn prune(jobs: &mut HashMap<String, Record>) {
    jobs.retain(|_, record| record.state.running() || record.at.elapsed() < KEEP);
}

/// 登记一次安装，返回它的编号。编号由这里生成，不用调用方给的
pub(crate) fn new_job(serial: &str, caller: Option<String>) -> String {
    let id = random_hex(16);
    let mut jobs = JOBS.lock().unwrap();
    prune(&mut jobs);
    jobs.insert(id.clone(), Record { serial: serial.to_string(), caller, state: State::Queued, msg: None, at: Instant::now() });
    id
}

/// 用编号开始安装：编号要存在，登记的是这台设备、是这一方，而且还没用过
pub(crate) fn claim(id: &str, serial: &str, caller: Option<&str>) -> Result<Job, JobError> {
    let mut jobs = JOBS.lock().unwrap();
    prune(&mut jobs);
    let Some(record) = jobs.get_mut(id) else { return Err(JobError::NotFound) };
    let error = if record.serial != serial {
        JobError::OtherDevice
    } else if other_caller(record.caller.as_deref(), caller) {
        JobError::OtherCaller
    } else if record.state != State::Queued {
        JobError::Used
    } else {
        record.state = State::Pushing;
        record.at = Instant::now();
        return Ok(Job { id: id.to_string(), state: State::Pushing, confirmed: false });
    };
    Err(error)
}

/// 查询一次安装进行到哪一步、最后的说明
pub(crate) fn lookup(id: &str, caller: Option<&str>) -> Result<(State, Option<String>), JobError> {
    let mut jobs = JOBS.lock().unwrap();
    prune(&mut jobs);
    match jobs.get(id) {
        None => Err(JobError::NotFound),
        Some(record) if other_caller(record.caller.as_deref(), caller) => Err(JobError::OtherCaller),
        Some(record) => Ok((record.state, record.msg.clone())),
    }
}

/// 查询或使用编号的一方是不是登记它的另一方。认不出是哪一方时不算别人
fn other_caller(owner: Option<&str>, caller: Option<&str>) -> bool {
    owner.is_some_and(|owner| caller.is_some_and(|caller| caller != owner))
}

/// 记下安装进行到哪一步；已经结束的记录不再改动
fn set_state(id: &str, state: State) {
    if let Some(record) = JOBS.lock().unwrap().get_mut(id) {
        if record.state.running() || state == record.state {
            record.state = state;
            record.at = Instant::now();
        }
    }
}

fn set_msg(id: &str, msg: &str) {
    if let Some(record) = JOBS.lock().unwrap().get_mut(id) {
        record.msg = Some(msg.to_string());
        record.at = Instant::now();
    }
}

impl Job {
    fn mark(&mut self, state: State) {
        self.state = state;
        set_state(&self.id, state);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // 没有记下结果就走到这里，说明安装被中断了
        if self.state.running() {
            set_state(&self.id, if self.confirmed { State::Unknown } else { State::Cancelled });
            set_msg(&self.id, &tr!("安装被中断", "The installation was interrupted"));
        }
    }
}

// ---------------------------------------------------------------- 设备锁

/// 每台手机一把锁：安装要操作手机界面，同一台手机一次只装一个
static TURNS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 排队时取到的一把设备锁；离开作用域时，如果已经没有别的安装在排队，锁也一并回收
struct Turn {
    serial: String,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut turns = TURNS.lock().unwrap();
        // 表里存着一份，自己手里一份；再没有别的，就说明没有安装在排队
        if turns.get(&self.serial).is_some_and(|lock| Arc::ptr_eq(lock, &self.lock)) && Arc::strong_count(&self.lock) == 2 {
            turns.remove(&self.serial);
        }
    }
}

async fn turn(serial: &str) -> Turn {
    let lock = TURNS.lock().unwrap().entry(serial.to_string()).or_default().clone();
    Turn { serial: serial.to_string(), lock }
}

// ---------------------------------------------------------------- 安装

/// 把 APK 装到鸿蒙手机上，返回说明安装结果的文字。`job` 是界面登记的进度记录，装的过程中随时更新它。
/// 安装过程会操作手机界面，所以屏幕要亮着并且没有锁定
pub(crate) async fn install(st: &AppState, mut job: Option<Job>, serial: &str, apk: Apk<'_>, name: &str, by: By) -> Result<String, String> {
    if !name.to_ascii_lowercase().ends_with(".apk") {
        return Err(tr!("只能安装 .apk 文件", "Only .apk files can be installed"));
    }
    // 文件名会成为手机上文件的名字、出现在提示里
    if name.len() > 200 || name.chars().any(|c| c.is_control() || c == '/') {
        return Err(tr!("文件名不能用", "This file name cannot be used"));
    }
    let hdc = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
    // 同一台手机一次只装一个，后来的排队等前面的装完
    let turn = turn(serial).await;
    let _held = turn.lock.lock().await;
    let run = Run { phone: Phone { hdc: &hdc, key: serial }, st, by, inputs: mirror::inputs(serial), deadline: Instant::now() + Duration::from_secs(TOTAL_SECS) };
    let result = run.go(&mut job, apk, name).await;
    if result.is_ok() {
        mark(&mut job, State::Succeeded);
    }
    if let Some(job) = job.as_mut() {
        // 没有记下明确的结果就结束：点过“继续安装”的结果无从得知，其余算失败
        if job.state.running() {
            job.mark(if job.confirmed { State::Unknown } else { State::Failed });
        }
        set_msg(&job.id, result.as_ref().unwrap_or_else(|e| e));
    }
    if let Err(e) = &result {
        tracing::warn!("[{serial}] installing {name} did not finish: {e}");
    }
    result
}

/// 是否为鸿蒙原生安装包（.hap / .hsp）
pub(crate) fn is_hap_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.ends_with(".hap") || low.ends_with(".hsp")
}

/// 直接通过 `hdc install -r` 安装本机上的 .hap / .hsp 原生鸿蒙包
pub(crate) async fn install_hap(serial: &str, local: &Path, name: &str) -> Result<String, String> {
    if !is_hap_name(name) {
        return Err(tr!("只能安装 .hap 或 .hsp 文件", "Only .hap or .hsp files can be installed"));
    }
    let hdc = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
    let local_s = local.to_string_lossy().into_owned();
    let out = hdc::run_timeout(&hdc, &["-t", serial, "install", "-r", &local_s], Duration::from_secs(300)).await?;
    let low = out.to_ascii_lowercase();
    if low.contains("error:") || low.contains("failed") || low.contains("fail:") {
        let msg = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("；");
        return Err(tr!("安装失败：{msg}", "Install failed: {msg}"));
    }
    Ok(tr!("已安装 {name}", "Installed {name}"))
}

/// 安装鸿蒙设备“文档”目录里的 .hap / .hsp（先拉到临时目录再用 `hdc install -r` 安装）
pub(crate) async fn install_device_hap(serial: &str, remote_path: &str, name: &str) -> Result<String, String> {
    let remote_path = super::files::check_path(remote_path, false)?;
    let hdc = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
    let ext = if name.to_ascii_lowercase().ends_with(".hsp") { "hsp" } else { "hap" };
    let tmp = TempFile(std::env::temp_dir().join(format!("droidbridge-{}.{ext}", random_hex(8))));
    hdc::file_recv(&hdc, serial, &remote_path, &tmp.0.to_string_lossy(), Duration::from_secs(600))
        .await
        .map_err(|e| tr!("无法从手机取出 {name}：{e}", "Could not copy {name} from the device: {e}"))?;
    install_hap(serial, &tmp.0, name).await
}

/// 安装结束的方式
enum End {
    Done,
    /// 容器明确报告安装失败
    Failed,
    /// 没有看到明确的结果：安装页面关掉了、结果认不出来，或者等得太久
    Unknown,
}

/// 一次安装进行期间共用的东西
struct Run<'a> {
    phone: Phone<'a>,
    st: &'a AppState,
    by: By,
    /// 开始自动操作时，这台设备收到过的控制指令数；之后数字变了，说明有人在操作手机
    inputs: u64,
    /// 整个安装最晚到这个时候
    deadline: Instant,
}

impl Run<'_> {
    async fn go(&self, job: &mut Option<Job>, apk: Apk<'_>, name: &str) -> Result<String, String> {
        mark(job, State::Pushing);
        self.check()?;
        let Some(container) = self.container().await else {
            return Err(tr!("这台设备需要先安装{name}，才能安装安卓应用", "Install {name} on this device before installing Android apps", name = CONTAINERS[0].label()));
        };
        tracing::info!("[{}] installing {name} through {}", self.phone.key, container.bundle);
        // 装完之前 APK 留在“下载”里：在手机上点开它、点“继续安装”之前的步骤出错时，用户可以按提示自己点
        let (placed, apk_info) = place_apk(&self.phone, apk, name).await?;
        tracing::debug!("[{}] {name} is {} {} and has {} app names", self.phone.key, apk_info.package, apk_info.version, apk_info.labels.len());
        mark(job, State::Opening);
        if let Err(e) = self.open_in_files(&placed.file).await {
            return Err(format!("{e}{}{}", stop(), manual_hint(&placed.file)));
        }
        mark(job, State::Installing);
        if let Err(e) = self.confirm(container, &apk_info.labels, job).await {
            return Err(format!("{e}{}{}", stop(), manual_hint(&placed.file)));
        }
        match self.wait_done(container).await? {
            End::Done => {}
            End::Failed => {
                mark(job, State::Failed);
                return Err(container_failed(container));
            }
            End::Unknown => {
                mark(job, State::Unknown);
                return Err(tr!("安装已经结束或者中断，但是没有看到结果。APK 还在手机的“下载”里，请在手机上查看", "The installation ended without a visible result. The APK is still in Downloads on the phone; check the phone"));
            }
        }
        // 手机回到桌面
        self.check()?;
        let _ = self.phone.shell("uinput -K -d 1 -i 80 -u 1", Duration::from_secs(8)).await;
        placed.remove_if_unchanged(&self.phone).await;
        Ok(tr!("已安装 {name}", "Installed {name}"))
    }

    /// 自动操作之前先确认可以继续：AI 和插件发起的安装要等 AI 没有被暂停，
    /// 任何安装都不能有人在操作手机，也不能超过总时限
    fn check(&self) -> Result<(), String> {
        if self.by == By::Agent && self.st.agent.paused(self.phone.key) {
            return Err(tr!("AI 已暂停，已停止自动安装", "AI is paused, so the automatic installation was stopped"));
        }
        if mirror::inputs(self.phone.key) != self.inputs {
            return Err(tr!("安装期间有人在操作手机，已停止自动安装", "Someone used the phone during the installation, so it was stopped"));
        }
        if Instant::now() >= self.deadline {
            return Err(tr!("安装用时太长，已停止自动安装", "The installation took too long and was stopped"));
        }
        Ok(())
    }

    /// 读一次界面。连续几次都读不到时报错，不去猜
    async fn read(&self) -> Result<Screen, String> {
        let cmd = format!("uitest dumpLayout -p {LAYOUT} >/dev/null && cat {LAYOUT}; rm -f {LAYOUT}");
        for _ in 0..READ_TRIES {
            self.check()?;
            if let Ok(out) = hdc::output(self.phone.hdc, &["-t", self.phone.key, "shell", &cmd], Duration::from_secs(30)).await {
                if let Ok(root) = serde_json::from_slice::<Value>(&out) {
                    return Ok(Screen::parse(&root));
                }
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        Err(tr!("读不到手机的界面", "Cannot read the phone's screen"))
    }

    /// 反复读界面，直到 `ready` 认出要找的内容；`secs` 内没有等到时为 None。
    /// 返回认出内容的那一屏，点击要以它为准。等待期间不时点亮屏幕，免得它熄屏后锁定
    async fn find<T>(&self, secs: u64, mut ready: impl FnMut(&Screen) -> Option<T>) -> Result<Option<(Screen, T)>, String> {
        let deadline = Instant::now() + wait(secs);
        let mut woke = Instant::now();
        loop {
            let screen = self.read().await?;
            if let Some(found) = ready(&screen) {
                return Ok(Some((screen, found)));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if woke.elapsed() >= Duration::from_secs(10) {
                let _ = self.phone.shell("power-shell wakeup", Duration::from_secs(8)).await;
                woke = Instant::now();
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }

    /// 点 `screen` 上的 `at` 这个控件。只有可以点击的控件才点
    async fn tap(&self, screen: &Screen, at: usize) -> Result<(), String> {
        let Some((x, y)) = screen.clickable_center(at) else {
            return Err(tr!("要点的控件不能点击", "The control to tap is not clickable"));
        };
        self.check()?;
        self.phone.shell(&format!("uitest uiInput click {x} {y}"), Duration::from_secs(20)).await.map(|_| ())
    }

    /// 等界面变得让 `changed` 成立；等了这么久都没有变化时为 false
    async fn changed(&self, mut changed: impl FnMut(&Screen) -> bool) -> Result<bool, String> {
        Ok(self.find(CHANGE_SECS, |screen| changed(screen).then_some(())).await?.is_some())
    }

    /// 手机上装着的容器（取已知的第一个）
    async fn container(&self) -> Option<&'static Container> {
        for container in CONTAINERS {
            if let Ok(out) = self.phone.shell(&format!("bm dump -n {}", container.bundle), Duration::from_secs(15)).await {
                if out.contains(container.bundle) {
                    return Some(container);
                }
            }
        }
        None
    }

    /// 点亮屏幕
    async fn wake(&self) {
        let _ = self.phone.shell("power-shell wakeup", Duration::from_secs(8)).await;
    }

    /// 打开“文件”应用，进入“下载”，点到 APK。
    /// 列表里还没有这个文件时重新打开“文件”应用再看：已经打开的列表不会自己更新
    async fn open_in_files(&self, file: &str) -> Result<(), String> {
        self.wake().await;
        // 至少打开两轮：第一轮多半还赶不上系统的文件索引
        let round = wait(LAUNCH_SECS) + wait(LIST_SECS);
        let deadline = Instant::now() + wait(OPEN_SECS).max(2 * round);
        let mut stuck = 0;
        loop {
            // “文件”应用可能停在别的页面，重新打开后从首页开始
            let _ = self.phone.shell(&format!("aa force-stop {}", FILES_APP.0), Duration::from_secs(8)).await;
            self.phone
                .shell(&format!("aa start -b {} -a {}", FILES_APP.0, FILES_APP.1), Duration::from_secs(15))
                .await
                .map_err(|e| tr!("无法打开手机的“文件”应用：{e}", "Could not open the Files app on the device: {e}"))?;
            let entry = self.find(LAUNCH_SECS, |screen| downloads_entry(screen)).await?;
            let Some((screen, entry)) = entry else {
                let screen = self.read().await.unwrap_or_default();
                log_screen(self.phone.key, "the Downloads entry was not found in the Files app", &screen, &[FILES_APP.0]);
                return Err(tr!("在“文件”应用里没有找到“下载”", "The Downloads folder was not found in the Files app"));
            };
            self.tap(&screen, entry).await?;
            if !self.changed(|screen| downloads_entry(screen).is_none()).await? {
                // 连续两轮点了“下载”还停在首页：点击被挡住了，多半是屏幕锁定着
                stuck += 1;
                if stuck >= 2 {
                    return Err(tr!("在“文件”应用里点击没有反应，手机可能已锁定，请解锁后再试", "Tapping in the Files app had no effect; the phone may be locked. Unlock it and try again"));
                }
                continue;
            }
            if let Some((screen, entry)) = self.find(LIST_SECS, |screen| file_entry(screen, file)).await? {
                self.tap(&screen, entry).await?;
                // 点开文件后“文件”应用退到后面，接下来是安装确认页
                if !self.changed(|screen| screen.app != FILES_APP.0).await? {
                    return Err(tr!("在“下载”里点击 {file} 没有反应", "Tapping {file} in Downloads had no effect"));
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                let screen = self.read().await.unwrap_or_default();
                log_screen(self.phone.key, "the file was not found in Downloads", &screen, &[FILES_APP.0]);
                return Err(tr!("在“下载”里没有找到 {file}", "{file} was not found in Downloads"));
            }
        }
    }

    /// 等安装确认页出现，核对页面上是这次要装的应用，再点“继续安装”
    async fn confirm(&self, container: &Container, labels: &[String], job: &mut Option<Job>) -> Result<(), String> {
        let found = self.find(CONFIRM_SECS, |screen| confirm_button(container, labels, screen)).await?;
        let Some((screen, button)) = found else {
            let screen = self.read().await.unwrap_or_default();
            let prompt = screen.control(&container.installer.control(container.installer.confirm)).is_some();
            log_screen(self.phone.key, "the installation prompt was not recognised", &screen, &[container.installer.app]);
            return Err(if prompt {
                tr!("手机上的安装确认不是这个安装包的，没有点“继续安装”", "The installation prompt on the phone is for a different app, so it was not confirmed")
            } else {
                tr!("{name}没有显示安装确认", "{name} did not show the installation prompt", name = container.label())
            });
        };
        // 从点下去开始安装可能已经在进行，之后中断的话结果无从得知
        if let Some(job) = job.as_mut() {
            job.confirmed = true;
        }
        self.tap(&screen, button).await?;
        // 点完按钮应当消失；还在说明没有点动，不点第二次
        if !self.changed(|screen| confirm_button(container, labels, screen).is_none()).await? {
            return Err(tr!("点了“继续安装”没有反应", "Tapping the install button had no effect"));
        }
        Ok(())
    }

    /// 等安装结束。只认结果一栏明确写着成功或失败；安装页面关掉了、结果认不出来、等得太久，都算结果未知
    async fn wait_done(&self, container: &Container) -> Result<End, String> {
        let installer = &container.installer;
        let (result, finish) = (installer.control(installer.result), installer.control(installer.finish));
        let deadline = Instant::now() + wait(INSTALL_SECS);
        let mut gone = None;
        loop {
            let screen = self.read().await?;
            if let Some(end) = outcome(&screen, container, &result, &finish) {
                return Ok(end);
            }
            // 安装页面不见了一会儿：它被关掉了，再等等看会不会重新出现
            gone = if screen.app == installer.app { None } else { Some(gone.unwrap_or_else(Instant::now)) };
            if gone.is_some_and(|at| at.elapsed() >= wait(GONE_SECS)) || Instant::now() >= deadline {
                return Ok(End::Unknown);
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }
}

/// 安装页面上写着的结局；还看不出来时为 None。
/// 结果一栏按控件编号找，编号变了的时候退回到按文字找
fn outcome(screen: &Screen, container: &Container, result: &str, finish: &str) -> Option<End> {
    if screen.app != container.installer.app {
        return None;
    }
    let at = screen.control(result).or_else(|| screen.any_text(container.done).or_else(|| screen.any_text(container.failed)))?;
    let text = screen.nodes[at].text.as_str();
    if same_any(text, container.done) {
        return Some(End::Done);
    }
    if same_any(text, container.failed) {
        return Some(End::Failed);
    }
    // 装完才出现的按钮已经在，结果一栏的文字却认不出来
    (screen.control(finish).is_some()).then_some(End::Unknown)
}

/// “文件”应用首页上进入“下载”的控件：应用在前台，有一个自己就带着“下载”两个字、可以点击的控件。
/// 进入“下载”之后页面标题也是“下载”，但它不能点击，所以不会认错
fn downloads_entry(screen: &Screen) -> Option<usize> {
    if screen.app != FILES_APP.0 {
        return None;
    }
    (0..screen.nodes.len()).find(|at| same_any(&screen.nodes[*at].text, DOWNLOADS) && screen.clickable_center(*at).is_some())
}

/// “下载”列表里打开 `file` 的控件：应用在前台，列表里有这个名字的文件
fn file_entry(screen: &Screen, file: &str) -> Option<usize> {
    if screen.app != FILES_APP.0 {
        return None;
    }
    let at = screen.text(file)?;
    // 列表里的一行带着文件的地址，地址末尾的文件名要对得上
    let other_row = screen.ancestors(at).any(|at| screen.nodes[at].id.ends_with("Icon") && !screen.nodes[at].id.ends_with(&format!("/{file}Icon")));
    (!other_row).then(|| screen.clickable_around(at)).flatten()
}

/// 安装确认页上的“继续安装”按钮：显示安装确认的应用在前台，页面上写的应用名称是安装包里的名称。
/// 按钮先按控件编号认（编号不随系统语言变），认不出编号时再按文字认
fn confirm_button(container: &Container, labels: &[String], screen: &Screen) -> Option<usize> {
    let installer = &container.installer;
    if screen.app != installer.app {
        return None;
    }
    let name = screen.control(&installer.control(installer.app_name))?;
    if !label_matches(&screen.nodes[name].text, labels) {
        return None;
    }
    let clickable = |at: usize| screen.nodes[at].clickable && screen.nodes[at].enabled && screen.nodes[at].bounds.is_some();
    screen.control(&installer.control(installer.confirm)).filter(|at| clickable(*at)).or_else(|| screen.any_text(container.confirm).filter(|at| clickable(*at)))
}

fn mark(job: &mut Option<Job>, state: State) {
    if let Some(job) = job.as_mut() {
        job.mark(state);
    }
}

/// 一句话结束时的标点
fn stop() -> &'static str {
    if crate::i18n::is_en() {
        ". "
    } else {
        "。"
    }
}

/// 用户自己完成剩下步骤的提示
fn manual_hint(file: &str) -> String {
    tr!("请在手机“文件”应用的“下载”里点击 {file}，再点“继续安装”", "On the phone, open the Files app, go to Downloads, tap {file}, then confirm the installation", file = file)
}

fn container_failed(container: &Container) -> String {
    tr!("{name}提示安装失败", "{name} reported that the installation failed", name = container.label())
}

/// 等待时长。调试构建里环境变量 `DROIDBRIDGE_INSTALL_WAIT_MS`（毫秒）可以把它统一调短，测试时不用真的等
fn wait(secs: u64) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("DROIDBRIDGE_INSTALL_WAIT_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(secs)
}

/// 文件名去掉最后的 .apk（不分大小写）
fn stem(name: &str) -> &str {
    if name.to_ascii_lowercase().ends_with(".apk") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// 两段界面文字是不是同一句：不计大小写
fn same(a: &str, b: &str) -> bool {
    norm(a).eq_ignore_ascii_case(&norm(b))
}

fn same_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| same(text, word))
}

/// 安装确认页上显示的应用名称是不是安装包里的名称。
/// 名称太长时页面只显示前面一半，后面跟一个省略号，这样的也算
fn label_matches(shown: &str, labels: &[String]) -> bool {
    if labels.iter().any(|label| same(shown, label)) {
        return true;
    }
    let Some(head) = shown.strip_suffix('…').or_else(|| shown.strip_suffix("...")) else { return false };
    let head = norm(head);
    head.chars().count() >= 4 && labels.iter().any(|label| label.to_lowercase().starts_with(&head.to_lowercase()))
}

/// 界面文字里的不间断空格、连续空白和首尾空白都去掉，方便比较
fn norm(text: &str) -> String {
    text.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 认不出界面上的内容时，把界面记进日志，方便补全文字和控件编号。
/// 前台不是这次要操作的应用时不记文字，只记下是哪个应用
fn log_screen(key: &str, what: &str, screen: &Screen, expected: &[&str]) {
    let mut shown = Vec::new();
    if expected.contains(&screen.app.as_str()) {
        for node in &screen.nodes {
            if node.text.is_empty() && node.id.is_empty() {
                continue;
            }
            let text: String = node.text.chars().take(40).collect();
            shown.push(format!("{} id={} text={text:?} clickable={} at={:?}", node.kind, node.id, node.clickable, node.bounds));
            if shown.len() == 60 {
                break;
            }
        }
    }
    tracing::warn!("[{key}] {what}; foreground app: {}; controls on screen: {}", screen.app, screen.nodes.len());
    if !shown.is_empty() {
        tracing::warn!("[{key}] controls: {shown:?}");
    }
}

/// 操作一台手机：执行命令
struct Phone<'a> {
    hdc: &'a Path,
    key: &'a str,
}

impl Phone<'_> {
    async fn shell(&self, cmd: &str, timeout: Duration) -> Result<String, String> {
        hdc::shell(self.hdc, self.key, cmd, timeout).await
    }
}

// ---------------------------------------------------------------- 放进“下载”

/// 放进“下载”的安装包
struct Placed {
    remote: String,
    /// 在“文件”应用里显示的文件名
    file: String,
    /// 放进去之后文件的大小和修改时间
    mark: String,
    /// 是不是这次放进来的：只有是，装完后才删
    ours: bool,
}

impl Placed {
    /// 装完后删掉这次放进来的文件；它的大小或修改时间和放进去时不一样了就不删
    async fn remove_if_unchanged(&self, phone: &Phone<'_>) {
        if self.ours && file_mark(phone, &self.remote).await.as_deref() == Some(self.mark.as_str()) {
            let _ = phone.shell(&format!("rm -f {}", crate::files::sh_quote(&self.remote)), Duration::from_secs(15)).await;
        }
    }
}

/// 离开作用域时删除的文件
struct TempFile(PathBuf);

impl TempFile {
    /// 系统临时目录里的一个文件，名字不会重复
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("droidbridge-{}.apk", random_hex(8))))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 电脑上的安装包：本来就是电脑上的文件，或者从手机取回来的副本（离开作用域时删除）
enum Source {
    Local(PathBuf),
    Pulled(TempFile),
}

impl Source {
    /// 从手机取回一份副本。手机上别的位置的文件没法在手机上直接复制进“下载”，系统不给权限
    async fn pulled(phone: &Phone<'_>, path: &str, name: &str) -> Result<Self, String> {
        let copy = TempFile::new();
        hdc::file_recv(phone.hdc, phone.key, path, &copy.0.to_string_lossy(), Duration::from_secs(600))
            .await
            .map_err(|e| tr!("无法从手机取出 {name}：{e}", "Could not copy {name} from the device: {e}"))?;
        Ok(Self::Pulled(copy))
    }

    fn path(&self) -> &Path {
        match self {
            Self::Local(path) => path,
            Self::Pulled(file) => &file.0,
        }
    }
}

/// 把 APK 放进“下载”，同时读出它的应用名称，返回放进“下载”的文件和各个语言下的应用名称
async fn place_apk(phone: &Phone<'_>, apk: Apk<'_>, name: &str) -> Result<(Placed, super::apk::Info), String> {
    // 已经在“下载”里的文件原样使用，不再复制一份
    if let Apk::Device(path) = apk {
        let path = super::files::check_path(path, false)?;
        if path == format!("{DOWNLOADS_DIR}/{name}") {
            let source = Source::pulled(phone, &path, name).await?;
            let info = apk_info(source.path(), name)?;
            return Ok((Placed { remote: path, file: name.to_string(), mark: String::new(), ours: false }, info));
        }
    }
    let source = match apk {
        Apk::Local(path) => Source::Local(path.to_path_buf()),
        Apk::Device(path) => Source::pulled(phone, &super::files::check_path(path, false)?, name).await?,
    };
    let info = apk_info(source.path(), name)?;
    let size = std::fs::metadata(source.path()).map(|m| m.len()).unwrap_or(0);
    // 放进“下载”的文件在原名后面加一串随机字符，不会和已有的文件重名，也就不会覆盖别的文件
    let file = format!("{}-{}.apk", stem(name), random_hex(8));
    let remote = format!("{DOWNLOADS_DIR}/{file}");
    let sent = hdc::file_send(phone.hdc, phone.key, &source.path().to_string_lossy(), &remote, Duration::from_secs(600)).await;
    // hdc 传完了，文件也可能没写全：以“下载”里这个文件的大小为准，并记下它的大小和修改时间
    let mark = if sent.is_ok() { file_mark(phone, &remote).await } else { None };
    let written = mark.as_ref().is_some_and(|mark| mark.split(' ').next() == Some(size.to_string().as_str()));
    if !written {
        let _ = phone.shell(&format!("rm -f {}", crate::files::sh_quote(&remote)), Duration::from_secs(15)).await;
        return Err(tr!("无法把 {name} 放进手机的“下载”", "Could not copy {name} to Downloads on the device"));
    }
    Ok((Placed { remote, file, mark: mark.unwrap_or_default(), ours: true }, info))
}



/// 安装包里的应用信息。读不出应用名称就没法核对安装确认页，也就不自动安装
fn apk_info(path: &Path, name: &str) -> Result<super::apk::Info, String> {
    super::apk::read(path)
        .filter(|info| !info.labels.is_empty())
        .ok_or_else(|| tr!("读不出 {name} 里的应用名称，没法确认手机上的安装提示是不是它", "The app name inside {name} could not be read, so the installation prompt on the phone cannot be checked"))
}

/// 文件的大小和修改时间（秒），形如“7047681 1796384129”，用来认出它还是放进“下载”时的那个文件
async fn file_mark(phone: &Phone<'_>, remote: &str) -> Option<String> {
    let out = phone.shell(&format!("stat -c '%s %Y' {}", crate::files::sh_quote(remote)), Duration::from_secs(15)).await.ok()?;
    Some(out.trim().to_string())
}

// ---------------------------------------------------------------- 界面

/// 导出的一屏界面
#[derive(Default)]
struct Screen {
    /// 前台应用的包名：占的面积最大的那个窗口所属的应用。看不出来时为空
    app: String,
    /// 整个屏幕的面积
    area: i64,
    nodes: Vec<Node>,
}

/// 界面树上的一个节点
struct Node {
    kind: String,
    /// 控件的编号，没有时为空
    id: String,
    text: String,
    /// 窗口的根节点带着它所属应用的包名
    bundle: String,
    bounds: Option<[i32; 4]>,
    clickable: bool,
    enabled: bool,
    /// 上级节点在 `nodes` 里的位置；上级总排在前面
    parent: Option<usize>,
}

impl Screen {
    /// 从 `uitest dumpLayout` 导出的界面树里取出各个节点
    fn parse(root: &Value) -> Self {
        fn walk(node: &Value, parent: Option<usize>, nodes: &mut Vec<Node>) {
            let Some(attrs) = node.get("attributes") else { return };
            let field = |name: &str| attrs.get(name).and_then(Value::as_str).unwrap_or("");
            let index = nodes.len();
            nodes.push(Node {
                kind: field("type").to_string(),
                id: field("id").to_string(),
                text: norm(field("text")),
                bundle: field("bundleName").to_string(),
                bounds: bounds_of(field("bounds")),
                clickable: field("clickable") == "true",
                enabled: field("enabled") != "false",
                parent,
            });
            for child in node.get("children").and_then(Value::as_array).into_iter().flatten() {
                walk(child, Some(index), nodes);
            }
        }
        let mut nodes = Vec::new();
        walk(root, None, &mut nodes);
        let area = |node: &Node| node.bounds.map(|b| (b[2] - b[0]) as i64 * (b[3] - b[1]) as i64);
        // 带着包名的节点是一个窗口的根，面积最大的窗口就是前台应用的
        let app = nodes
            .iter()
            .filter(|node| !node.bundle.is_empty())
            .max_by_key(|node| area(node).unwrap_or(0))
            .map(|node| node.bundle.clone())
            .unwrap_or_default();
        Self { app, area: nodes.iter().filter_map(area).max().unwrap_or(0), nodes }
    }

    /// 编号为 `id` 的第一个节点
    fn control(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|node| node.id == id)
    }

    /// 文字是 `text` 的第一个节点
    fn text(&self, text: &str) -> Option<usize> {
        self.nodes.iter().position(|node| same(&node.text, text))
    }

    /// 文字是这几个词之一的第一个节点
    fn any_text(&self, words: &[&str]) -> Option<usize> {
        self.nodes.iter().position(|node| same_any(&node.text, words))
    }

    /// `at` 和它的上级节点，由里到外
    fn ancestors(&self, at: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(Some(at), |at| self.nodes[*at].parent).take(6)
    }

    /// 包住 `at` 的那一块区域里可以点击的控件：先看它自己，再一级一级往外找。
    /// 找到的控件不能大过半屏，免得点到整个列表
    fn clickable_around(&self, at: usize) -> Option<usize> {
        self.ancestors(at).filter(|at| self.area_of(*at).is_some_and(|area| area * 2 < self.area)).find_map(|at| self.clickable_inside(at))
    }

    /// `at` 自己可以点击就是它，否则是它下面第一个可以点击的控件
    fn clickable_inside(&self, at: usize) -> Option<usize> {
        if self.clickable_center(at).is_some() {
            return Some(at);
        }
        (at + 1..self.nodes.len()).take_while(|under| self.inside(*under, at)).find(|under| self.clickable_center(*under).is_some())
    }

    /// `node` 是不是在 `of` 之下
    fn inside(&self, node: usize, of: usize) -> bool {
        self.ancestors(node).skip(1).any(|at| at == of)
    }

    fn area_of(&self, at: usize) -> Option<i64> {
        let b = self.nodes[at].bounds?;
        Some((b[2] - b[0]) as i64 * (b[3] - b[1]) as i64)
    }

    /// 控件中心的位置；不能点击的控件没有
    fn clickable_center(&self, at: usize) -> Option<(i32, i32)> {
        let node = self.nodes.get(at)?;
        if !node.clickable || !node.enabled {
            return None;
        }
        let b = node.bounds?;
        Some(((b[0] + b[2]) / 2, (b[1] + b[3]) / 2))
    }
}

/// 控件范围 `[x1,y1][x2,y2]`
fn bounds_of(bounds: &str) -> Option<[i32; 4]> {
    let mut nums = bounds.split(|c: char| !c.is_ascii_digit() && c != '-').filter(|s| !s.is_empty()).map(|s| s.parse().ok());
    [nums.next()??, nums.next()??, nums.next()??, nums.next()??].into()
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真机上导出的界面树（节选）：系统“文件”应用的“下载”列表里有两行文件
    const FILES: &str = r#"{"attributes":{"bounds":"[0,0][1216,2688]","type":"root"},"children":[
      {"attributes":{"bounds":"[0,107][1216,2688]","bundleName":"com.huawei.hmos.files","type":"root"},"children":[
        {"attributes":{"bounds":"[65,1908][1151,2090]","clickable":"true","text":"下载","type":"Row"},"children":[
          {"attributes":{"bounds":"[247,1969][352,2030]","clickable":"false","text":"下载","type":"Text"},"children":[]}]},
        {"attributes":{"bounds":"[26,300][1190,492]","clickable":"false","id":"file://docs/storage/Users/currentUser/Download/other.apkIcon","type":"Row"},"children":[
          {"attributes":{"bounds":"[228,326][616,388]","clickable":"false","text":"other.apk","type":"Text"},"children":[]}]},
        {"attributes":{"bounds":"[26,590][1190,782]","clickable":"false","id":"file://docs/storage/Users/currentUser/Download/game.apkIcon","type":"Row"},"children":[
          {"attributes":{"bounds":"[52,624][176,748]","clickable":"true","enabled":"true","type":"Column"},"children":[]},
          {"attributes":{"bounds":"[228,616][616,678]","clickable":"false","text":"game.apk","type":"Text"},"children":[]}]}]},
      {"attributes":{"bounds":"[0,0][1216,107]","bundleName":"com.ohos.sceneboard","clickable":"false","type":"WindowScene"},"children":[]} ]}"#;

    // 真机上导出的界面树（节选）：应用市场的安装确认页
    fn prompt(app: &str, name: &str, button: &str) -> String {
        format!(
            r#"{{"attributes":{{"bounds":"[0,0][1216,2688]","type":"root"}},"children":[
      {{"attributes":{{"bounds":"[0,107][1216,2688]","bundleName":"{app}","type":"android.widget.FrameLayout"}},"children":[
        {{"attributes":{{"bounds":"[530,588][686,658]","clickable":"false","id":"com.huawei.appmarket:id/head_app_name","text":"{name}","type":"android.widget.TextView"}},"children":[]}},
        {{"attributes":{{"bounds":"[78,2246][1138,2376]","clickable":"true","enabled":"true","id":"com.huawei.appmarket:id/hidden_card_install_button_continue","text":"{button}","type":"android.widget.Button"}},"children":[]}}]}},
      {{"attributes":{{"bounds":"[0,0][1216,107]","bundleName":"com.ohos.sceneboard","type":"WindowScene"}},"children":[]}} ]}}"#
        )
    }

    /// 应用市场安装页面的结果一栏：写着 `text`；`finish` 为真时“完成”按钮也在
    fn result_page(text: &str, finish: bool) -> String {
        let button = if finish {
            r#"{"attributes":{"bounds":"[1,1][2,2]","clickable":"true","enabled":"true","id":"com.huawei.appmarket:id/hidden_card_install_completed_button_completed","text":"完成","type":"android.widget.Button"},"children":[]},"#
        } else {
            ""
        };
        format!(
            r#"{{"attributes":{{"bounds":"[0,0][1216,2688]","type":"root"}},"children":[
      {{"attributes":{{"bounds":"[0,107][1216,2688]","bundleName":"com.huawei.appmarket","type":"android.widget.FrameLayout"}},"children":[
        {button}
        {{"attributes":{{"bounds":"[100,1500][1100,1600]","clickable":"false","id":"com.huawei.appmarket:id/install_confirm_normal_loading_text","text":"{text}","type":"android.widget.TextView"}},"children":[]}}]}},
      {{"attributes":{{"bounds":"[0,0][1216,107]","bundleName":"com.ohos.sceneboard","type":"WindowScene"}},"children":[]}} ]}}"#
        )
    }

    #[test]
    fn finds_clickable_controls_in_the_files_app() {
        let screen = Screen::parse(&serde_json::from_str(FILES).unwrap());
        assert_eq!(screen.app, FILES_APP.0, "占屏幕最大的窗口属于前台应用");
        // “下载”一行自己就可以点击
        assert_eq!(downloads_entry(&screen).map(|at| screen.clickable_center(at)), Some(Some((608, 1999))));
        // 文件名本身不能点击，点的是它那一行里可以点击的图标
        assert_eq!(file_entry(&screen, "game.apk").map(|at| screen.clickable_center(at)), Some(Some((114, 686))));
        assert_eq!(file_entry(&screen, "missing.apk"), None);
        // 文字一样、地址对不上的那一行不算
        let mut other = FILES.replace("text\":\"game.apk\"", "text\":\"other.apk\"");
        other = other.replace("Download/game.apkIcon", "Download/other.apkIcon");
        assert_eq!(file_entry(&Screen::parse(&serde_json::from_str(&other).unwrap()), "game.apk"), None);
        assert_eq!(file_entry(&Screen::parse(&serde_json::from_str(&prompt("com.huawei.appmarket", "计算器", "继续安装")).unwrap()), "game.apk"), None, "前台不是“文件”应用");
        // 进入“下载”之后：页面标题也叫“下载”，旁边的“多选”可以点击，但这里没有进入“下载”的入口
        let page = r#"{"attributes":{"bounds":"[0,0][1216,2688]","type":"root"},"children":[{"attributes":{"bounds":"[0,107][1216,2688]","bundleName":"com.huawei.hmos.files","type":"root"},"children":[{"attributes":{"bounds":"[0,148][1216,280]","type":"Row"},"children":[{"attributes":{"bounds":"[208,160][339,236]","text":"下载","type":"Text"},"children":[]},{"attributes":{"bounds":"[864,159][956,237]","clickable":"true","text":"多选","type":"Text"},"children":[]}]}]}]}"#;
        assert_eq!(downloads_entry(&Screen::parse(&serde_json::from_str(page).unwrap())), None, "“下载”列表页的标题不能当成入口");
        assert!(bounds_of("[1,2][3,4]") == Some([1, 2, 3, 4]) && bounds_of("x").is_none());
    }

    #[test]
    fn taps_only_the_install_button_of_the_right_app() {
        let container = &CONTAINERS[0];
        let labels = words(&["Calculator", "计算器"]);
        let button = |json: &str| {
            let screen = Screen::parse(&serde_json::from_str(json).unwrap());
            confirm_button(container, &labels, &screen).and_then(|at| screen.clickable_center(at))
        };
        // 编号和名称都对得上
        assert_eq!(button(&prompt("com.huawei.appmarket", "计算器", "随便什么文字")), Some((608, 2311)));
        // 别的应用也有一个“继续安装”按钮：不是安装确认页，不点
        assert_eq!(button(&prompt("com.other.app", "计算器", "继续安装")), None);
        // 页面上的应用不是这个安装包
        assert_eq!(button(&prompt("com.huawei.appmarket", "别的应用", "继续安装")), None);
        assert_eq!(button(&prompt("com.huawei.appmarket", "计算器", "继续安装")), Some((608, 2311)));
        // 编号变了的时候按文字认
        let renamed = prompt("com.huawei.appmarket", "计算器", "继续安装").replace("hidden_card_install_button_continue", "some_new_button");
        assert_eq!(button(&renamed), Some((608, 2311)));
        assert_eq!(button(&renamed.replace("继续安装", "Continue to install")), Some((608, 2311)));
        assert_eq!(button(&renamed.replace("继续安装", "Cancel")), None, "按钮的文字也认不出时不点");
        // 结果：只认结果一栏里完整的说法；装完才出现的按钮在、结果却认不出来时算结果未知
        let result = container.installer.control(container.installer.result);
        let finish = container.installer.control(container.installer.finish);
        let end = |json: &str| outcome(&Screen::parse(&serde_json::from_str(json).unwrap()), container, &result, &finish);
        assert!(matches!(end(&result_page("安装成功", true)), Some(End::Done)));
        assert!(matches!(end(&result_page("Installation complete", false)), Some(End::Done)));
        assert!(matches!(end(&result_page("安装失败", false)), Some(End::Failed)));
        assert!(end(&result_page("安装成功！", false)).is_none(), "结果一栏不是完整的说法时不算有结果");
        assert!(matches!(end(&result_page("Done", true)), Some(End::Unknown)));
        assert!(end(&prompt("com.huawei.appmarket", "计算器", "继续安装")).is_none(), "还在确认页上，没有结果");
        // 名字太长时页面只显示前面一半
        assert!(label_matches("Calculator", &labels) && label_matches("Calc…", &labels) && !label_matches("C…", &labels) && !label_matches("Camc…", &labels));
    }

    #[test]
    fn jobs_belong_to_one_device_and_one_caller() {
        let id = new_job("HOS-A", Some("browser-1".into()));
        assert_eq!(lookup(&id, Some("browser-2")).err(), Some(JobError::OtherCaller));
        assert_eq!(lookup(&id, None), Ok((State::Queued, None)), "认不出查询方时照样能查");
        assert_eq!(claim(&id, "HOS-B", Some("browser-1")).err(), Some(JobError::OtherDevice));
        assert_eq!(claim(&id, "HOS-A", Some("browser-2")).err(), Some(JobError::OtherCaller));
        assert_eq!(claim("no-such-job", "HOS-A", None).err(), Some(JobError::NotFound));
        // 用过的编号不能再用；没装完就丢下，记成中断
        let job = claim(&id, "HOS-A", Some("browser-1")).unwrap();
        assert_eq!(claim(&id, "HOS-A", Some("browser-1")).err(), Some(JobError::Used));
        drop(job);
        assert_eq!(lookup(&id, None), Ok((State::Cancelled, Some(tr!("安装被中断", "The installation was interrupted")))));
        assert_eq!(claim(&id, "HOS-A", None).err(), Some(JobError::Used));
        // 点过“继续安装”之后中断，结果无从得知
        let mut job = claim(&new_job("HOS-A", None), "HOS-A", None).unwrap();
        let id = job.id.clone();
        job.confirmed = true;
        job.mark(State::Installing);
        drop(job);
        assert_eq!(lookup(&id, None).unwrap().0, State::Unknown);
        // 过期的记录会被清掉
        JOBS.lock().unwrap().get_mut(&id).unwrap().at = Instant::now() - KEEP - Duration::from_secs(1);
        assert_eq!(lookup(&id, None).err(), Some(JobError::NotFound));
    }

    #[tokio::test]
    async fn device_locks_are_recycled() {
        let serial = format!("HOS-{}", random_hex(4));
        assert!(TURNS.lock().unwrap().get(&serial).is_none());
        let (first, second) = (turn(&serial).await, turn(&serial).await);
        assert!(TURNS.lock().unwrap().contains_key(&serial));
        drop(first);
        assert!(TURNS.lock().unwrap().contains_key(&serial), "还有安装在排队时锁留着");
        drop(second);
        assert!(TURNS.lock().unwrap().get(&serial).is_none(), "没人用了就回收");
    }

    #[test]
    fn names() {
        assert_eq!((stem("game.apk"), stem("game.APK"), stem("game")), ("game", "game", "game"));
        assert!(same("Continue To Install", "Continue to install") && !same("下载", "下载 (3)") && same("a\u{a0} b", "a b"));
        assert_eq!(random_hex(8).len(), 16);
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
}
