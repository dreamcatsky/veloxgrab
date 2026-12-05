use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::settings::Settings;
use crate::ytdlp::{push_common_args, resolve_ytdlp};

/// 按行读取，并按系统代码页解码（见 decode.rs）。
///
/// 不能用 `BufReader::lines()`：它遇到非法 UTF-8 会返回 `Err(InvalidData)`，
/// 而 Windows 上 yt-dlp 输出的路径/标题未必是 UTF-8。读取一旦中断，子进程的
/// 管道没人消费会被写满，`child.wait()` 就会永远卡住。
///
/// 也不能只用 `from_utf8_lossy`：实测 yt-dlp.exe 在简中系统吐 cp936 字节，
/// lossy 会把标题的每个汉字变成 `?`——`--print after_move:filepath` 的输出
/// 因此存成坏路径，之后打开/定位/删除全部 `os error 2`。解码细节与实测证据
/// 见 decode.rs 头注释。
async fn next_line_lossy<R>(reader: &mut R, buf: &mut Vec<u8>) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    buf.clear();
    let n = reader.read_until(b'\n', buf).await?;
    if n == 0 {
        return Ok(None);
    }
    while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
        buf.pop();
    }
    Ok(Some(crate::decode::decode_output(buf)))
}

/// 任务状态机
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Queued,
    Downloading,
    Merging,
    Done,
    Failed,
    Canceled,
    /// 用户主动暂停。
    ///
    /// 与 `Canceled` 的区别是「能不能接着跑」：取消是终态，任务再也回不来；
    /// 暂停保留断点（直链的 `.veloxgrab-part` / yt-dlp 的 `.part`），恢复时从原位置续传。
    /// 所以它**不能**算终态——否则「清除已结束」会把用户刚暂停的任务一起扫掉，
    /// 而且队列泵会把它当成已死任务跳过。
    Paused,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskState::Done | TaskState::Failed | TaskState::Canceled
        )
    }

    /// 是否处于「可以让它继续跑」的状态：排队、暂停、失败都可以重启。
    pub fn is_resumable(self) -> bool {
        matches!(
            self,
            TaskState::Queued | TaskState::Paused | TaskState::Failed
        )
    }

    /// 是否允许编辑任务参数。
    ///
    /// 只开放给「还没在跑」的三种状态：排队（还没启动）、暂停（断点已落盘）、
    /// 失败（等用户重试）。下载中/合并中改目录或文件名，会让正在写的临时文件
    /// 与最终落点对不上；已完成/已取消则应该重新建任务。
    pub fn is_editable(self) -> bool {
        matches!(
            self,
            TaskState::Queued | TaskState::Paused | TaskState::Failed
        )
    }
}

/// 单个下载任务
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub url: String,
    pub title: String,
    pub thumbnail: Option<String>,
    pub duration: Option<f64>,
    pub format_id: String,
    pub quality_label: String,
    /// 该 video 格式是否自带音轨；false 时下载需拼接独立音轨
    pub has_audio: bool,
    /// 探测阶段选出的最佳纯音频流 format_id，用于拼接
    pub best_audio_format: Option<String>,
    pub state: TaskState,
    pub progress: f64,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed: Option<String>,
    pub eta: Option<String>,
    pub output_path: Option<String>,
    pub error: Option<String>,
    /// 成品文件是否已不在磁盘上。**不存表**：实物随时会被用户手动删掉，
    /// 只有磁盘知道现状——list_tasks 返回时对 done 任务现查（一次 stat）。
    /// 前端据此把「已完成」显示成「文件已删除」，行内「打开」换成「重下」。
    #[serde(default)]
    pub file_missing: bool,
    pub created_at: i64,
    /// "video" = yt-dlp 解析下载；"direct" = HTTP Range 多线程直链
    #[serde(default = "default_kind")]
    pub kind: String,
    /// 直链下载的并发分块数（0 表示自动）
    #[serde(default)]
    pub threads: usize,
    /// 本任务的保存目录；None 表示用设置里的全局默认目录。
    ///
    /// IDM 的核心体验之一就是「每个任务可以单独指定存哪」。之前只有全局
    /// 默认目录，用户想把这个视频丢到 D 盘、那个压缩包丢到桌面，只能手动挪。
    #[serde(default)]
    pub save_dir: Option<String>,
    /// 预计扩展名（小写、不带点），用于分类目录与历史回灌后的清理/续传。
    ///
    /// 直链任务在探测前只能从文件名/URL 推导；视频任务由前端取 `f.ext`。
    /// 不持久化的话，重启后回灌的任务会因为拿不到扩展名而落回根目录，
    /// 同一任务的成品和断点就会分居两处。
    #[serde(default)]
    pub expected_ext: Option<String>,
    /// 定时开始：Unix 毫秒时间戳。None / 0 = 立即。
    ///
    /// 泵跳过「还没到点」的 Queued 任务并把它们放回队首——定时语义是
    /// 「到点才开始下载」，不是「到点才入队」。持锁轮询由独立的
    /// scheduler 线程承担（见 commands::spawn_start_at_watcher）。
    /// history 回灌后依然生效（断电重来也守约）。
    #[serde(default)]
    pub start_at: Option<i64>,
    /// 任务级限速 KB/s。None = 跟随全局设置；Some(0) = 本任务不限速
    /// （即使全局开了限速）。视频任务（yt-dlp）不受此字段影响——
    /// yt-dlp 走全局 --limit-rate。
    #[serde(default)]
    pub rate_kb: Option<u64>,
    /// 预期 SHA-256（小写 hex，64 位）。下载完成后逐字节校验；不匹配
    /// 落 Failed。直链任务完成时校验；yt-dlp 任务在拿到输出路径后校验。
    /// 历史回灌同样生效——「下错了」比「下不了」更该被拦下。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 页面地址（Referer）。浏览器扩展拦截下载时带来，防盗链直链必须原样
    /// 带上；直链请求经 `NetCfg` 注入，视频任务映射为 yt-dlp `--referer`。
    /// 历史回灌同样生效（否则续传会 403）。
    #[serde(default)]
    pub referer: Option<String>,
}

fn default_kind() -> String {
    "video".into()
}

impl Task {
    /// 任务是否已到定时开始的时间点（None/0 视为立即）。
    pub fn start_at_due(&self, now_ms: i64) -> bool {
        match self.start_at {
            Some(t) if t > 0 => t <= now_ms,
            _ => true,
        }
    }
}

/// 进度事件负载（emit 到前端）
#[derive(Debug, Clone, Serialize)]
pub struct ProgressEvent {
    pub id: String,
    pub state: TaskState,
    pub progress: f64,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed: Option<String>,
    pub eta: Option<String>,
    pub error: Option<String>,
    pub output_path: Option<String>,
}

/// 取消句柄：每个运行中的任务持有一个
pub struct CancelToken {
    flag: AtomicBool,
    /// 本次停止是「暂停」还是「取消」。
    ///
    /// 两者都要立刻停下传输，但落库的状态不同：暂停要保留断点等恢复，
    /// 取消是终态。用一个独立的标志而不是两个 token，是因为停止的传播路径
    /// （杀掉 yt-dlp 进程树 / 置直链的共享 AtomicBool）完全一样，
    /// 只有事后写什么状态不同——再复制一套停止逻辑只会让两边慢慢分叉。
    paused: AtomicBool,
    /// yt-dlp 子进程 pid，用于强杀（取消时 Windows 上终止子进程树）
    pid: AtomicU64,
    /// 直链下载用的共享取消标志（与 direct 模块共享同一个 AtomicBool）
    shared: std::sync::Mutex<Option<Arc<AtomicBool>>>,
}

/// 默认构造等价于 `new()`：几个原子变量清零，没有副作用。
impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            pid: AtomicU64::new(0),
            shared: std::sync::Mutex::new(None),
        }
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Ok(g) = self.shared.lock() {
            if let Some(f) = g.as_ref() {
                f.store(true, Ordering::SeqCst);
            }
        }
    }
    /// 暂停：停止传输但把意图记成「可恢复」。
    ///
    /// 先写 paused 再置 flag：停止是个异步过程，工作线程随时可能在中途读到
    /// flag 并立刻落库，那时代码会去问 `is_paused()`。顺序反过来的话，
    /// 就有窗口把「暂停」误记成「取消」，断点信息虽然还在，任务却再也回不来。
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.cancel();
    }
    pub fn is_canceled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
    pub fn set_pid(&self, pid: u32) {
        self.pid.store(pid as u64, Ordering::SeqCst);
    }

    /// worker 确认子进程已被收割后调用：把 token 里记录的 pid 失效化。
    ///
    /// 余下的强杀路径（cancel/pause/remove）都凭 `token.pid()` 这个**数字**去
    /// `taskkill /PID <n>`。进程退出后 Windows 会快速复用 pid——worker 正常
    /// 收尾与令牌摘除之间的任何一次「补刀」，都可能命中的一个毫不相关的
    /// 新进程树。进程确认退出后这个数字就是纯害的过期信息，立刻清零
    /// （`kill_process_tree(0)` 本身是空操作）。残余窗口只剩「进程退出 →
    /// wait() 返回」的毫秒级间隙，根治要换 JOB 对象，另行处理。
    pub fn clear_pid(&self) {
        self.pid.store(0, Ordering::SeqCst);
    }
    pub fn pid(&self) -> u32 {
        self.pid.load(Ordering::SeqCst) as u32
    }
    /// 注册一个外部共享的取消标志，使 cancel() 能同时通知它。
    ///
    /// 必须在锁内检查本 token 的 flag：如果取消发生在 attach 之前，`cancel()` 那时
    /// 还没有可通知的对象，只置了本 token 的 flag。不补这一步，直链下载会永远
    /// 看不到这次取消，界面显示「已取消」但下载照跑。
    pub fn attach_flag(&self, flag: Arc<AtomicBool>) {
        if let Ok(mut g) = self.shared.lock() {
            if self.flag.load(Ordering::SeqCst) {
                flag.store(true, Ordering::SeqCst);
            }
            *g = Some(flag);
        }
    }
}

pub type SharedTasks = Arc<Mutex<HashMap<String, Task>>>;
pub type SharedTokens = Arc<Mutex<HashMap<String, Arc<CancelToken>>>>;

/// 一行进度快照。
///
/// 用具名字段而不是五元组：`speed` 和 `eta` 都是 `Option<String>`，
/// 位置写反了编译器不会报错，界面上就会把速度显示成剩余时间。
#[derive(Debug, Default)]
struct ProgressLine {
    progress: f64,
    downloaded: u64,
    total: Option<u64>,
    speed: Option<String>,
    eta: Option<String>,
}

/// 停止之后该落什么状态。
///
/// 三处停止点（spawn 前的竞态、yt-dlp 等待结束、直链 Err 分支）都必须问这一个函数：
/// 暂停要继续保留断点、取消是终态，任何一处自己判断 `is_canceled()` 就会把
/// 暂停写成取消，任务再也恢复不了。
pub fn stopped_state(token: &CancelToken) -> (TaskState, String) {
    if token.is_paused() {
        (TaskState::Paused, "已暂停".into())
    } else {
        (TaskState::Canceled, "已取消".into())
    }
}

/// 停止任务时该推给界面的进度快照。
///
/// 暂停必须保留「已经下到哪」：清零会让进度条瞬间归零，用户以为一个字节都没下；
/// 恢复后进度又从 0 跳到原位置，看起来像是偷偷重下了一遍。
/// 取消才清零——那条任务已经废了，留着半截进度只会让人误会它还能接着跑。
fn stop_snapshot(t: &Task, state: TaskState) -> (f64, u64, Option<u64>) {
    if state == TaskState::Paused {
        (t.progress, t.downloaded_bytes, t.total_bytes)
    } else {
        (0.0, 0, None)
    }
}

/// 锁内把任务落成停止态：写状态/错误/历史，并按状态语义同步瞬时字段。
///
/// 取消时必须把 progress/downloaded_bytes/total_bytes/speed/eta 一起清掉——
/// 只清事件不清表的话，下一次前端全量刷新会把这些残值画回界面：事件里
/// 「已取消、进度 0」与快照里「已取消、进度 42%」互相矛盾（P3-1）。
/// 暂停保留全部字段：断点还在盘上，这些值就是「下到哪」的事实。
/// 返回值与 stop_snapshot 相同，供事件载荷使用；字段清理只发生在表内。
fn apply_stopped_state(t: &mut Task, token: &CancelToken) -> (TaskState, String, (f64, u64, Option<u64>)) {
    let (state, msg) = stopped_state(token);
    t.state = state;
    t.error = Some(msg.clone());
    if state == TaskState::Canceled {
        t.progress = 0.0;
        t.downloaded_bytes = 0;
        t.total_bytes = None;
        t.speed = None;
        t.eta = None;
    }
    let snap = stop_snapshot(t, state);
    crate::history::upsert_entry(t);
    (state, msg, snap)
}

/// 解析 yt-dlp 的进度行。
/// 我们让 yt-dlp 使用 `--newline --progress` 使每行都是一个进度快照。
fn parse_progress_line(line: &str) -> Option<ProgressLine> {
    // 形如: [download]  42.3% of  120.45MiB at    3.21MiB/s ETA 00:28
    if !line.starts_with("[download]") {
        return None;
    }
    let body = line.trim_start_matches("[download]").trim();

    // 百分比
    let pct_idx = body.find('%')?;
    let num_part = body[..pct_idx].trim();
    let progress: f64 = num_part.split_whitespace().last()?.parse().ok()?;

    // 已下载 / 总量
    let mut total: Option<u64> = None;
    let mut downloaded: u64 = 0;
    if let Some(of_idx) = body.find(" of ") {
        let after = &body[of_idx + 4..];
        let size_token = after.split_whitespace().next().unwrap_or("");
        total = parse_size(size_token);
        if let Some(t) = total {
            downloaded = ((progress / 100.0) * t as f64) as u64;
        }
    }

    // 速度
    let speed = body
        .find(" at ")
        .map(|i| {
            let rest = &body[i + 4..];
            rest.split_whitespace()
                .next()
                .unwrap_or("")
                .to_string()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty() && s != "Unknown");

    // ETA
    let eta = body
        .find("ETA ")
        .map(|i| {
            let rest = &body[i + 4..];
            rest.split_whitespace()
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty() && s != "Unknown");

    Some(ProgressLine {
        progress,
        downloaded,
        total,
        speed,
        eta,
    })
}

fn parse_size(token: &str) -> Option<u64> {
    // yt-dlp 对「估算值」会加 `~` 前缀（如 `~120.45MiB`）。不剥掉的话
    // strip_suffix 得到 `"~120.45"`，parse 失败返回 None，total 变成 None，
    // 进度条就只剩百分比、下载量恒为 0。
    let t = token.trim().trim_start_matches('~').trim();
    let units = [
        ("GiB", 1024u64 * 1024 * 1024),
        ("MiB", 1024 * 1024),
        ("KiB", 1024),
        ("B", 1),
    ];
    for (suffix, mult) in units {
        if let Some(num) = t.strip_suffix(suffix) {
            let v: f64 = num.trim().parse().ok()?;
            if !v.is_finite() || v < 0.0 {
                return None;
            }
            return Some((v * mult as f64) as u64);
        }
    }
    None
}

/// yt-dlp 的临时目录（`.part` / 分片 / 合并中间文件）：
/// `<下载目录>/.veloxgrab-tmp/<format_id>-<url 哈希>`。
fn temp_dir_for(dir: &std::path::Path, task: &Task) -> std::path::PathBuf {
    let fmt_key = crate::util::sanitize_filename(&task.format_id.replace('+', "_"));
    dir.join(".veloxgrab-tmp")
        .join(format!("{}-{}", fmt_key, crate::util::short_hash(&task.url)))
}

/// 清理任务留下的临时产物（任务被移除时调用）。
pub fn cleanup_task_artifacts(dir: &std::path::Path, task: &Task) {
    if task.kind == "direct" {
        crate::direct::cleanup_artifacts(dir, &task.title, &task.id);
    } else {
        // 只删我们自己命名空间下的目录，不会碰下载目录里的其他内容
        let _ = std::fs::remove_dir_all(temp_dir_for(dir, task));
    }
}

/// 启动清理往下钻几层子目录（扫描根目录自身算第 0 层）。
const STALE_SCAN_MAX_DEPTH: usize = 3;
/// 一次启动清理最多访问多少个目录。下载目录可能被用户指到一个很大的盘，
/// 深度限制管不了「一层里有上万个文件夹」的情况，靠这个数兜底。
const STALE_SCAN_MAX_DIRS: usize = 2000;

/// 启动时清理陈旧的临时产物。
///
/// `cleanup_task_artifacts` 只在用户手动「移除任务」时触发，但下面这些情况
/// 根本不会产生「移除」动作，产物就永久留在下载目录里：
///
/// - 下载中被取消、进程崩溃、直接关程序 → `<name>.veloxgrab-downloading.<任务id>`
///   与配套的 `.veloxgrab-part`
/// - yt-dlp 把成品移走后 → 空的 `.veloxgrab-tmp/<format_id>-<hash>/` 目录
/// - 任务失败后用户没点移除就关了窗口
///
/// 只删超过 `max_age` 的，避免误伤另一个实例正在写的文件（单实例插件已经防了
/// 多开，但崩溃重启后一段时间内用户可能还想续传，7 天是足够宽裕的窗口）。
///
/// 会往子目录里扫：临时文件跟目标文件同目录，而目标文件可能在根目录下的
/// 子目录里（yt-dlp 输出模板带子目录、任务单独设了根目录下的保存路径）。
/// 旧实现只看顶层一层，这类残片永远没人收。钻的深度与目录数都有上限，
/// 符号链接/目录联接一律不跟进。
pub fn cleanup_stale_artifacts(dir: &std::path::Path, max_age: std::time::Duration) {
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(max_age) else {
        return;
    };
    let mut budget = STALE_SCAN_MAX_DIRS;
    scan_dir_for_stale(dir, 0, cutoff, &mut budget);
}

/// 顶层与子目录共用：名字是否属于「我们的半成品」。
fn is_stale_artifact_name(name: &str) -> bool {
    // 直链临时文件现在带任务 id（`….veloxgrab-downloading.t…`），
    // 不能只比对固定后缀，否则启动清理永远扫不到它们。
    crate::direct::is_temp_artifact(name)
        || name.ends_with(".veloxgrab-part")
        || name.ends_with(".veloxgrab-part.tmp")
}

// 时间戳读不到时一律当成「不陈旧」，宁可留垃圾也不误删
fn is_older_than(p: &std::path::Path, cutoff: std::time::SystemTime) -> bool {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .map(|t| t < cutoff)
        .unwrap_or(false)
}

/// 递归扫一个目录：删陈旧半成品，遇到 `.veloxgrab-tmp` 交给
/// `cleanup_tmp_root`，其余子目录在深度与预算允许时继续往下钻。
fn scan_dir_for_stale(
    dir: &std::path::Path,
    depth: usize,
    cutoff: std::time::SystemTime,
    budget: &mut usize,
) {
    if *budget == 0 {
        return;
    }
    *budget -= 1;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        // 用 entry 自带的类型信息而不是 path.is_file()/is_dir()：
        // 它不跟随链接，链接指向哪里都不会被当成我们的清理对象。
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            let is_tmp_root = path.file_name().is_some_and(|n| n == ".veloxgrab-tmp");
            if is_tmp_root {
                cleanup_tmp_root(&path, cutoff);
            } else if depth < STALE_SCAN_MAX_DEPTH {
                scan_dir_for_stale(&path, depth + 1, cutoff, budget);
            }
        } else if ft.is_file() {
            let name = entry.file_name().to_string_lossy().to_string();
            if is_stale_artifact_name(&name) && is_older_than(&path, cutoff) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// `.veloxgrab-tmp` 下的子目录：空目录，或整棵子树全部陈旧，就整个删掉。
///
/// 「全部陈旧」按整棵子树算而不是只看直接子项：目录的 mtime 只在增删
/// 条目时才变，里面若还套着一层目录、下载正在往里写，外层目录的 mtime
/// 看着是旧的——只看一层会把正在下载的目录判成陈旧删掉。
fn cleanup_tmp_root(tmp_root: &std::path::Path, cutoff: std::time::SystemTime) {
    let Ok(rd) = std::fs::read_dir(tmp_root) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        if dir_tree_is_stale(&path, cutoff) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
    // 顺手把已经空掉的 `.veloxgrab-tmp` 本身删掉（非空时 remove_dir 会失败，无副作用）
    let _ = std::fs::remove_dir(tmp_root);
}

/// 目录里没有任何条目，或每个条目（目录递归）都早于 `cutoff`。
/// 任何读不到/判断不了的情况都返回 false（不删）。空目录无论新旧都算可删：
/// 它不承载任何续传数据。
fn dir_tree_is_stale(dir: &std::path::Path, cutoff: std::time::SystemTime) -> bool {
    let Ok(mut rd) = std::fs::read_dir(dir) else {
        return false;
    };
    loop {
        match rd.next() {
            None => return true,
            Some(Err(_)) => return false,
            Some(Ok(entry)) => {
                let path = entry.path();
                let Ok(ft) = entry.file_type() else {
                    return false;
                };
                if ft.is_symlink() {
                    return false;
                }
                if ft.is_dir() {
                    if !dir_tree_is_stale(&path, cutoff) {
                        return false;
                    }
                } else if !is_older_than(&path, cutoff) {
                    return false;
                }
            }
        }
    }
}

/// 兜底查找：下载目录里在任务开始后生成、以标题开头的成品文件。
///
/// 只在 `--print after_move:filepath` 没有输出时使用。标题退化成 "download"
/// 时匹配面太宽，宁可返回 None 也不要随便挑一个用户的文件。
///
/// 两处收紧（旧实现会挑错文件）：
/// - 标题必须以 `.` 收尾才算命中：`movie` 不能匹配 `movie2.mp4`；
/// - 文件时间不得早于任务创建时间（留 60 秒时钟/文件系统粒度余量）：同一目录里
///   十分钟前下过的同名旧文件不能被当成本次成品。
fn find_recent_output(
    dir: &std::path::Path,
    title: &str,
    created_at_ms: i64,
) -> Option<String> {
    let stem = crate::util::sanitize_filename(title);
    if stem.is_empty() || stem == "download" {
        return None;
    }
    let now = std::time::SystemTime::now();
    let mut cutoff = now
        .checked_sub(std::time::Duration::from_secs(600))
        .unwrap_or(std::time::UNIX_EPOCH);
    if created_at_ms > 0 {
        let started = std::time::UNIX_EPOCH
            .checked_add(std::time::Duration::from_millis(created_at_ms as u64))
            .unwrap_or(std::time::UNIX_EPOCH);
        let started = started
            .checked_sub(std::time::Duration::from_secs(60))
            .unwrap_or(std::time::UNIX_EPOCH);
        if started > cutoff {
            cutoff = started;
        }
    }
    let prefix = format!("{stem}.");

    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(&prefix)
            || name.ends_with(".part")
            || crate::direct::is_temp_artifact(&name)
        {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        if md.len() == 0 {
            continue;
        }
        let Ok(modified) = md.modified() else { continue };
        if modified < cutoff {
            continue;
        }
        if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
            best = Some((modified, path));
        }
    }
    best.map(|(_, p)| p.to_string_lossy().to_string())
}

/// 下载完成后按声明的 SHA-256 校验成品（hash.rs 的 BCrypt 实现）。
///
/// 返回 Err = 摘要不符或读取失败，文案进任务表。文件**保留**在盘上：
/// 「校验失败」可能是用户抄错摘要——自动删文件会把可人工比对的证据一起删掉。
/// 尚未下载完成的半成品不走这里（worker 的完成路径才调用）。
/// 摘要参数而不是 Task：direct.rs 的完成点在 download_direct 内部，
/// 那里拿不到整个 Task。
pub fn verify_sha256_by(expected: Option<&str>, path: &str) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let got = crate::hash::sha256_file(std::path::Path::new(path))?;
    let got_hex = crate::dpapi::to_hex(&got);
    if crate::hash::digest_matches(&got_hex, expected) {
        Ok(())
    } else {
        Err(format!(
            "SHA-256 校验失败：预期 {}，实际 {}。文件已保留，请核对来源提供的摘要",
            expected, got_hex
        ))
    }
}

/// 组装输出模板
fn output_template(dir: &str, task: &Task) -> String {
    // 标题为空时用任务 id：util 的兜底名是 "download"，多个任务会撞名
    let name = if task.title.trim().is_empty() {
        format!("video_{}", task.id)
    } else {
        crate::util::sanitize_filename(&task.title)
    };
    // yt-dlp 的输出模板里 `%` 是格式符：标题带 `%` 会让模板解析失败或吃掉后面
    // 的 `%(ext)s`。转义成 `%%` 才是字面百分号（官方文档：`%%` → `%`）。
    let name = name.replace('%', "%%");
    std::path::Path::new(dir)
        .join(format!("{name}.%(ext)s"))
        .to_string_lossy()
        .to_string()
}

/// 解析任务实际使用的下载目录。
///
/// 优先用任务自带的 `save_dir`（用户在新建下载时指定的），为空时退回全局默认。
/// 目录不存在时创建：用户可能选了可移动磁盘/U 盘，当时在、重启后不在，
/// 直接 create_dir_all 比报错更符合预期。
///
/// save_dir 的**可信性由建任务入口负责**（高-1 的 admit_save_dir：入口做过
/// 词法折叠 + 根内/canonicalize/信任集判定，回填的是定稿绝对路径；弹框只
/// 发生在入口那一次，本函数不弹）。但本函数还会在 redo/清理/进度收尾等
/// 内部路径被反复调用，任务可能来自 history 回灌——持久层在威胁模型里算
/// 不可信输入，所以每一次都要重新过闸门：
/// - 根内 / 已信任 → 使用折叠后的绝对路径；
/// - 其余（相对写法、`..` 上跳、根外且没被用户批准过）→ 静默落回默认根。
///   这里不弹框是刻意的：回灌发生在启动阶段，批量弹窗既吓人又能被伪造历史
///   刷屏；静默降级到安全根不会让任务卡死，也不会把文件写出用户批准的范围。
pub fn resolve_task_dir(settings: &Settings, task: &Task) -> Result<std::path::PathBuf, String> {
    let root = {
        let d = settings.download_dir.trim();
        if d.is_empty() {
            std::path::PathBuf::from(crate::settings::default_download_dir())
        } else {
            std::path::PathBuf::from(d)
        }
    };
    let dir = match task.save_dir.as_deref().map(str::trim) {
        Some(d) if !d.is_empty() => {
            let p = std::path::Path::new(d);
            let (folded, esc) = crate::util::fold_path_lexically(p);
            let inside_gate = p.is_absolute() && !esc;
            let admitted = inside_gate
                && matches!(
                    crate::save_dir::admit(
                        Some(&folded.to_string_lossy()),
                        &root,
                        &settings.trusted_dirs
                    ),
                    crate::save_dir::Admit::Inside(_) | crate::save_dir::Admit::Trusted(_)
                );
            if admitted {
                folded
            } else {
                root.clone()
            }
        }
        _ => root.clone(),
    };
    // 分类子目录只在「用户没手选保存目录」时生效：手选目录代表用户已经
    // 明确回答了「存哪」，再套一层分类等于把文件挪到他没选的地方。
    let uses_global_root = task
        .save_dir
        .as_deref()
        .map(str::trim)
        .map(str::is_empty)
        .unwrap_or(true);
    let dir = if uses_global_root {
        match settings.category_folder_for(task.expected_ext.as_deref()) {
            Some(folder) => dir.join(folder),
            None => dir,
        }
    } else {
        dir
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建下载目录失败: {e}"))?;
    Ok(dir)
}

/// 构造格式选择表达式。
/// 若用户选的格式无音轨，则自动拼上最佳音轨（yt-dlp 会调用 ffmpeg 合并）。
pub fn build_format_expr(
    format_id: &str,
    has_audio: bool,
    best_audio: Option<&str>,
    merge_mp4: bool,
) -> String {
    let mut expr = if has_audio {
        format_id.to_string()
    } else if let Some(audio) = best_audio {
        format!("{format_id}+{audio}")
    } else {
        // 没有可用音轨时退化为 best
        format_id.to_string()
    };
    if merge_mp4 && expr.contains('+') {
        expr.push_str("/best");
    }
    expr
}

/// 实际执行下载。返回最终输出路径。
///
/// 默认先不带 Cookie 下载；失败且用户配了 Cookie 时自动带 Cookie 重试一次。
/// 与 probe 同一套降级思路——浏览器 App-Bound Encryption 让 yt-dlp 读不到
/// Cookie 库时，强行带 Cookie 只会让本来能下的视频也失败。
pub async fn run_download(
    app: tauri::AppHandle,
    task: Task,
    settings: Settings,
    token: Arc<CancelToken>,
    tasks: SharedTasks,
) -> Result<Option<String>, String> {
    use tauri::Emitter;

    let attempt = run_download_inner(
        app.clone(),
        task.clone(),
        settings.clone(),
        token.clone(),
        tasks.clone(),
        false,
    )
    .await;

    match attempt {
        Ok(p) => Ok(p),
        Err(plain_err) => {
            // 用户取消了就别再重试，否则取消后还会偷偷跑一遍
            if token.is_canceled() {
                return Err(plain_err);
            }
            if !crate::ytdlp::has_cookie_source(&settings) {
                return Err(plain_err);
            }
            // 404 / 410 / 磁盘满 / URL 非法，再跑一遍带 Cookie 也不会变好，纯属浪费时间
            if is_hopeless_error(&plain_err) {
                return Err(plain_err);
            }

            // 重置进度和状态，避免重试时界面停在旧错误上。
            // 光改内存不够，得 emit，否则界面会一直显示上一轮的 Failed。
            {
                let mut guard = tasks.lock().await;
                if let Some(t) = guard.get_mut(&task.id) {
                    t.state = TaskState::Queued;
                    t.error = None;
                    t.progress = 0.0;
                    t.downloaded_bytes = 0;
                    t.speed = None;
                    t.eta = None;
                    // 重试窗口内退出的话，重启后任务会以历史里的旧终态复活；
                    // 与其它状态迁移同纪律，落一次历史。
                    crate::history::upsert_entry(t);
                }
            }
            let _ = app.emit(
                "task-progress",
                &ProgressEvent {
                    id: task.id.clone(),
                    state: TaskState::Queued,
                    progress: 0.0,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed: None,
                    eta: None,
                    error: None,
                    output_path: None,
                },
            );

            match run_download_inner(
                app.clone(),
                task.clone(),
                settings,
                token,
                tasks.clone(),
                true,
            )
            .await
            {
                Ok(p) => Ok(p),
                Err(cookie_err) => {
                    // 两轮的错误必须一起交给用户：只显示 Cookie 那一轮，
                    // 会让人误以为问题出在 Cookie 上（README 里专门记过这个坑）。
                    //
                    // 注意这里的返回值调用方是丢弃的（`let _ = run_download(...)`），
                    // 所以必须自己把合并后的消息写回任务表并 emit，否则用户永远
                    // 只能看到第二轮的错误。
                    let msg = format!(
                        "下载失败（不带 Cookie）：\n{plain_err}\n\n重试失败（带 Cookie）：\n{cookie_err}"
                    );
                    {
                        let mut guard = tasks.lock().await;
                        if let Some(t) = guard.get_mut(&task.id) {
                            t.state = TaskState::Failed;
                            t.error = Some(msg.clone());
                            crate::history::upsert_entry(t);
                        }
                    }
                    let _ = app.emit(
                        "task-progress",
                        &ProgressEvent {
                            id: task.id.clone(),
                            state: TaskState::Failed,
                            progress: 0.0,
                            downloaded_bytes: 0,
                            total_bytes: None,
                            speed: None,
                            eta: None,
                            error: Some(msg.clone()),
                            output_path: None,
                        },
                    );
                    Err(msg)
                }
            }
        }
    }
}

/// 这些错误换一种 Cookie 策略也不可能成功，没必要再跑一遍完整下载。
fn is_hopeless_error(msg: &str) -> bool {
    const KEYS: &[&str] = &[
        "HTTP Error 404",
        "HTTP Error 410",
        "Not Found",
        "Unsupported URL",
        "is not a valid URL",
        // URL 字面量闸（url_target_guarded）的拒绝文案：地址本身违规，
        // 换 Cookie 策略不会改变判定
        "下载地址指向链路本地/保留地址",
        "下载地址协议不支持",
        "下载地址不是合法 URL",
        "No space left",
        "os error 112", // Windows: ERROR_DISK_FULL
        "磁盘空间",
        // 退出码 0 但拿不到输出路径：换 Cookie 重试也不会变出路径来
        "没有返回输出路径",
    ];
    KEYS.iter().any(|k| msg.contains(k))
}

async fn run_download_inner(
    app: tauri::AppHandle,
    task: Task,
    settings: Settings,
    token: Arc<CancelToken>,
    tasks: SharedTasks,
    with_cookies: bool,
) -> Result<Option<String>, String> {
    use tauri::Emitter;

    // 与 probe 同一道字面量闸（纵深防御）：任务的 url 可能来自 history.json
    // 回灌（威胁模型里的不可信输入），run_download 是真正把 URL 交给
    // yt-dlp 的那一点，不能只依赖入队入口的检查。
    crate::direct::url_target_guarded(&task.url)?;
    let ytdlp = resolve_ytdlp()?;
    // 每个任务的保存目录可能不同（见 Task::save_dir）
    let dir = resolve_task_dir(&settings, &task)?;
    let dir_str = dir.to_string_lossy().to_string();
    // 覆盖只对「同一 URL 在同一目录下有过成品」开启；否则 yt-dlp 保持默认跳过，
    // 免得一次全局设置就把用户手动放进目录的同名文件覆盖掉。
    let overwrite = settings.name_conflict == "overwrite"
        && crate::history::has_done_output_in_dir(&task.url, &dir);

    let template = output_template(&dir_str, &task);
    let expr = build_format_expr(
        &task.format_id,
        task.has_audio,
        task.best_audio_format.as_deref(),
        settings.merge_to_mp4,
    );
    // 合并场景提前验 ffmpeg：缺 ffmpeg 时 yt-dlp 会把整条下载跑完才在合并
    // 阶段报错——几十 GB 白下。expr 带 '+' = 选中格式不含音轨、需要拼接。
    // （启动时的 health_check 也会标 ffmpeg 状态，这里是下载路径上的保险。）
    if expr.contains('+') && crate::ytdlp::resolve_ffmpeg().is_none() {
        return Err(
            "该清晰度需要 ffmpeg 合并音视频，但系统里找不到 ffmpeg。\
             请安装 ffmpeg（见 README「依赖」）或改选自带音轨的清晰度"
                .into(),
        );
    }

    let mut cmd = Command::new(&ytdlp);
    // 每行都是完整进度快照
    cmd.arg("--newline").arg("--progress");
    // 下载不带 Cookie 起步，失败后由 run_download 带 Cookie 重试。
    // 与 probe 保持一致：浏览器加密导致读不到 Cookie 时，
    // 不带 Cookie 反而更容易成功。
    // 代理凭据 / 请求头里的 key / HF token 走 stdin 配置，不挂在命令行上
    let secret = push_common_args(&mut cmd, &settings, with_cookies, &task.url);
    secret.apply(&mut cmd);
    // 任务自带的页面 Referer（浏览器扩展投递）：yt-dlp 的 --referer
    if let Some(r) = task.referer.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        cmd.arg("--referer").arg(r);
    }
    // 不传 --no-part：中断时保留 `.part`，不会留下一个「看起来完整、实际残缺」
    // 的最终文件。临时文件按「清晰度 + URL 哈希」分目录存放：
    // 换清晰度不会把新流续写到旧文件尾部；不同 URL 即使标题相同也互不干扰。
    let temp_dir = temp_dir_for(&dir, &task);
    cmd.arg("--paths")
        .arg(format!("temp:{}", temp_dir.to_string_lossy()));
    cmd.arg("--continue");
    if overwrite {
        cmd.arg("--force-overwrites");
    }
    cmd.arg("-f").arg(&expr);
    if settings.merge_to_mp4 {
        cmd.arg("--merge-output-format").arg("mp4");
    }
    cmd.arg("--concurrent-fragments")
        .arg(settings.concurrent_fragments.to_string());
    // 输出到用户指定目录，并打印最终文件名
    cmd.arg("-o").arg(&template);
    cmd.arg("--print").arg("after_move:filepath");
    cmd.arg("--no-simulate");
    cmd.arg("--").arg(&task.url);

    cmd.stdin(if secret.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    // 万一 run_download_inner 提前返回（panic / 上层 ? 传播），别把子进程留成孤儿
    cmd.kill_on_drop(true);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 yt-dlp 失败: {e}"))?;

    if let Some(pid) = child.id() {
        token.set_pid(pid);
    }

    // 取消可能恰好落在 spawn 之前：那一刻 token 里还没有 pid，cancel() 调用的
    // kill_process_tree(0) 是空操作，只置了取消标志。pid 直到上面这行才写进去，
    // 所以必须在这里补一次——否则子进程会变成孤儿，界面显示「已取消」，
    // yt-dlp 却在后台继续把整条下载跑完。
    if token.is_canceled() {
        kill_process_tree(child.id().unwrap_or(0));
        let _ = child.wait().await;
        // 进程已被收割，token 里记录的 pid 从这一刻起是悬空数字（可能已被
        // 系统复用），立刻失效化——余下的 kill 路径按 pid 杀，复用号会误杀
        // 无关进程树。见 CancelToken::clear_pid。
        token.clear_pid();
        let (state, msg, (prog, bytes, total)) = {
            let mut guard = tasks.lock().await;
            match guard.get_mut(&task.id) {
                Some(t) => {
                    // 与 wait 后的取消分支同一纪律：停止也要落历史，否则重启后
                    // 任务以「入队时的旧状态」复活，与用户「已取消」的认知冲突。
                    apply_stopped_state(t, &token)
                }
                None => (stopped_state(&token).0, stopped_state(&token).1, (0.0, 0, None)),
            }
        };
        let _ = app.emit(
            "task-progress",
            &ProgressEvent {
                id: task.id.clone(),
                state,
                progress: prog,
                downloaded_bytes: bytes,
                total_bytes: total,
                speed: None,
                eta: None,
                error: Some(msg),
                output_path: None,
            },
        );
        return Ok(None);
    }

    // 喂机密配置。yt-dlp 在读到 stdin 的 EOF 之前一直在等它——必须先于
    // 下面两个读取任务；等到这里才喂，是为了让上面的取消检查先落地
    // （已取消的任务没必要再喂配置）。
    crate::ytdlp::feed_config(child.stdin.take(), &secret).await;

    let stdout = child.stdout.take().ok_or("无法读取 yt-dlp 输出")?;
    let stderr = child.stderr.take().ok_or("无法读取 yt-dlp 错误")?;

    let app2 = app.clone();
    let id2 = task.id.clone();
    let tasks2 = tasks.clone();

    // stdout: 进度 + 最终文件路径
    let stdout_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf: Vec<u8> = Vec::new();
        let mut last_path: Option<String> = None;
        let mut last_err_line: Option<String> = None;
        let mut read_err: Option<String> = None;
        // 合并前进度单调不减的钳制基准。yt-dlp 下 `f137+f140` 这类视频+音频
        // 组合时，第二段（音频）的 [download] 行会把百分比从 90%+ 打回个位数，
        // 界面上进度反复横跳。重试是新 worker、reader 每轮新建，不受影响。
        let mut last_progress: f64 = 0.0;
        loop {
            let line = match next_line_lossy(&mut reader, &mut buf).await {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(e) => {
                    // 不能像以前那样 `while let Ok(Some(..))` 静默退出：
                    // 读取一旦出错，后面的 [Merger] / ERROR 行和最终路径
                    // 全部丢失，退出码为 0 时任务会被误判为成功。
                    read_err = Some(format!("读取 yt-dlp 输出失败: {e}"));
                    break;
                }
            };
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            // 最终文件路径（--print after_move:filepath 的输出）
            if !line.starts_with('[') {
                if std::path::Path::new(&line).is_absolute() {
                    last_path = Some(line.clone());
                    continue;
                }
                last_err_line = Some(line);
                continue;
            }
            if line.starts_with("[download]") {
                if let Some(p) = parse_progress_line(&line) {
                    // 回跳的进度行直接丢弃（见上方 last_progress 注释）；
                    // 字节数随下一行合法进度一起更新，界面只少看一帧。
                    if p.progress < last_progress {
                        continue;
                    }
                    last_progress = p.progress;
                    let ev = ProgressEvent {
                        id: id2.clone(),
                        state: TaskState::Downloading,
                        progress: p.progress,
                        downloaded_bytes: p.downloaded,
                        total_bytes: p.total,
                        speed: p.speed,
                        eta: p.eta,
                        error: None,
                        output_path: None,
                    };
                    {
                        let mut guard = tasks2.lock().await;
                        let Some(t) = guard.get_mut(&id2) else {
                            continue;
                        };
                        // 取消/暂停已经落盘之后，管道里滞留的旧进度行不能再把
                        // 状态改回 Downloading——否则界面会「取消完又开始跑」。
                        if !matches!(
                            t.state,
                            TaskState::Queued | TaskState::Downloading | TaskState::Merging
                        ) {
                            continue;
                        }
                        t.progress = p.progress;
                        t.downloaded_bytes = p.downloaded;
                        t.total_bytes = p.total;
                        t.speed = ev.speed.clone();
                        t.eta = ev.eta.clone();
                        t.state = TaskState::Downloading;
                    }
                    let _ = app2.emit("task-progress", &ev);
                }
            } else if line.starts_with("[Merger]") || line.starts_with("[VideoConvertor]") {
                let ev = ProgressEvent {
                    id: id2.clone(),
                    state: TaskState::Merging,
                    progress: 100.0,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed: None,
                    eta: None,
                    error: None,
                    output_path: None,
                };
                {
                    let mut guard = tasks2.lock().await;
                    let Some(t) = guard.get_mut(&id2) else {
                        continue;
                    };
                    if !matches!(
                        t.state,
                        TaskState::Queued | TaskState::Downloading | TaskState::Merging
                    ) {
                        continue;
                    }
                    t.state = TaskState::Merging;
                }
                let _ = app2.emit("task-progress", &ev);
            } else if line.starts_with("ERROR:") {
                last_err_line = Some(line.clone());
            }
        }
        (last_path, last_err_line, read_err)
    });

    // stderr: 收集错误（只保留最后 20 行，用 VecDeque 避免 remove(0) 的搬移）
    let stderr_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buf: Vec<u8> = Vec::new();
        let mut lines: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        let mut read_err: Option<String> = None;
        loop {
            let line = match next_line_lossy(&mut reader, &mut buf).await {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(e) => {
                    read_err = Some(format!("读取 yt-dlp 错误输出失败: {e}"));
                    break;
                }
            };
            let l = line.trim().to_string();
            if l.is_empty() || l.starts_with("WARNING:") {
                continue;
            }
            lines.push_back(l);
            if lines.len() > 20 {
                lines.pop_front();
            }
        }
        (lines.into_iter().collect::<Vec<_>>(), read_err)
    });

    let status = match child.wait().await {
        Ok(st) => {
            // 进程已被收割：立即失效化 token 里记录的 pid，防复用号误杀
            // （与 spawn 前取消分支同一纪律，见 CancelToken::clear_pid）。
            token.clear_pid();
            st
        }
        // wait 出错时进程状态未知（可能仍活着），保留 pid 让用户取消时还能补刀
        Err(e) => return Err(format!("等待进程失败: {e}")),
    };
    let (final_path, stdout_err, stdout_read_err) = match stdout_handle.await {
        Ok(v) => v,
        Err(e) => {
            // reader 任务 panic 时不能把「结果丢了」当「成功且无输出」：
            // 注入一条 read_err，成功退出码下的兜底判定会因它走失败分支，
            // 而不是去下载目录里碰运气找文件记成 Done。
            (None, None, Some(format!("读取 yt-dlp 输出的任务异常: {e}")))
        }
    };
    let (stderr_lines, stderr_read_err) = match stderr_handle.await {
        Ok(v) => v,
        Err(e) => (
            Vec::new(),
            Some(format!("读取 yt-dlp 错误输出的任务异常: {e}")),
        ),
    };

    // 被取消 / 被暂停
    if token.is_canceled() {
        let (state, msg, (prog, bytes, total)) = {
            let mut guard = tasks.lock().await;
            match guard.get_mut(&task.id) {
                Some(t) => {
                    // 暂停也要落历史：历史是任务表唯一的持久化层，
                    // 不写的话用户暂停后退出软件，任务连同「继续」入口一起消失。
                    apply_stopped_state(t, &token)
                }
                None => (stopped_state(&token).0, stopped_state(&token).1, (0.0, 0, None)),
            }
        };
        let _ = app.emit(
            "task-progress",
            &ProgressEvent {
                id: task.id.clone(),
                state,
                progress: prog,
                downloaded_bytes: bytes,
                total_bytes: total,
                speed: None,
                eta: None,
                error: Some(msg),
                output_path: None,
            },
        );
        return Ok(None);
    }

    // stdout 读失败会丢掉后续全部输出（最终路径 + 错误行）。
    // 这种「退出码 0 但什么都没读到」的情况不能算成功。
    let untrusted_success =
        status.success() && final_path.is_none() && stdout_read_err.is_some();

    // `--print after_move:filepath` 偶尔没有输出（版本差异、输出被过滤）。
    // 这时从下载目录里找刚生成的文件兜底，别让用户拿到一个没有路径的「成功」任务。
    let resolved_path = match final_path {
        Some(p) => Some(p),
        None if status.success() && !untrusted_success => {
            find_recent_output(&dir, &task.title, task.created_at)
        }
        None => None,
    };
    let missing_output = status.success() && !untrusted_success && resolved_path.is_none();

    if status.success() && !untrusted_success && !missing_output {
        // SHA-256 完整性校验（任务声明了摘要时）：失败按普通失败落表，
        // 走与 yt-dlp 报错相同的失败分支（文件保留，见 verify_sha256 注释）。
        if let Some(p) = &resolved_path {
            if let Err(v_err) = verify_sha256_by(task.sha256.as_deref(), p) {
                let v_err: String = v_err;
                let (state, ev_msg) = {
                    let mut guard = tasks.lock().await;
                    if token.is_canceled() {
                        let (state, smsg) = stopped_state(&token);
                        if let Some(t) = guard.get_mut(&task.id) {
                            t.state = state;
                            t.error = Some(smsg.clone());
                            crate::history::upsert_entry(t);
                        }
                        (state, smsg)
                    } else {
                        if let Some(t) = guard.get_mut(&task.id) {
                            t.state = TaskState::Failed;
                            t.error = Some(v_err.clone());
                            crate::history::upsert_entry(t);
                        }
                        (TaskState::Failed, v_err.clone())
                    }
                };
                let _ = app.emit(
                    "task-progress",
                    &ProgressEvent {
                        id: task.id.clone(),
                        state,
                        progress: 0.0,
                        downloaded_bytes: 0,
                        total_bytes: None,
                        speed: None,
                        eta: None,
                        error: Some(ev_msg),
                        output_path: None,
                    },
                );
                if state == TaskState::Failed {
                    return Err(v_err);
                }
                return Ok(None);
            }
        }
        // 同 run_direct_download：yt-dlp 的终态事件也要带上真实大小，
        // 否则「大小」列对完成的视频任务恒为「—」。
        let final_size = resolved_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());

        // 终态写进 tasks 表之前**在锁内**复查取消标志。cancel_one 的顺序是
        // 「拿 tasks 锁 → cancel token → 写 Canceled」；我们若在锁内看到令牌
        // 未取消，就说明取消方还没拿到锁，它之后会看到 Done 并跳过覆盖；
        // 反过来若取消已发生，这里必须落停止态，而不是把用户的取消改成 Done。
        let (state, ev_err, snap) = {
            let mut guard = tasks.lock().await;
            match guard.get_mut(&task.id) {
                Some(t) if token.is_canceled() => {
                    let (state, msg, snap) = apply_stopped_state(t, &token);
                    (state, Some(msg), snap)
                }
                Some(t) => {
                    t.state = TaskState::Done;
                    t.progress = 100.0;
                    t.output_path = resolved_path.clone();
                    t.error = None;
                    if let Some(sz) = final_size {
                        t.downloaded_bytes = sz;
                        t.total_bytes = Some(sz);
                    }
                    crate::history::upsert_entry(t);
                    (TaskState::Done, None, (100.0, t.downloaded_bytes, t.total_bytes))
                }
                None => (
                    TaskState::Done,
                    None,
                    (100.0, final_size.unwrap_or(0), final_size),
                ),
            }
        };
        let (prog, bytes, total) = snap;
        let _ = app.emit(
            "task-progress",
            &ProgressEvent {
                id: task.id.clone(),
                state,
                progress: prog,
                downloaded_bytes: bytes,
                total_bytes: total,
                speed: None,
                eta: None,
                error: ev_err,
                output_path: resolved_path.clone().filter(|_| state == TaskState::Done),
            },
        );
        Ok(resolved_path.filter(|_| state == TaskState::Done))
    } else {
        let mut parts: Vec<String> = Vec::new();
        if missing_output {
            parts.push("yt-dlp 报告成功，但没有返回输出路径，也没在下载目录找到成品文件".into());
        }
        if !stderr_lines.is_empty() {
            parts.push(stderr_lines.join("\n"));
        }
        if let Some(e) = stderr_read_err {
            parts.push(e);
        }
        if let Some(e) = stdout_read_err {
            parts.push(e);
        }
        let mut msg = parts.join("\n");
        if msg.is_empty() {
            msg = stdout_err.unwrap_or_else(|| "下载失败，未知错误".into());
        }
        if msg.chars().count() > 1200 {
            msg = msg.chars().take(1200).collect();
        }
        // 与成功分支同一把锁内的复查：取消/暂停恰好压着失败一起到达时，
        // 不能让 worker 把用户刚点的「取消」覆盖成 Failed。
        let (state, ev_msg) = {
            let mut guard = tasks.lock().await;
            if token.is_canceled() {
                let (state, smsg, _snap) = {
                    match guard.get_mut(&task.id) {
                        Some(t) => apply_stopped_state(t, &token),
                        None => (stopped_state(&token).0, stopped_state(&token).1, (0.0, 0, None)),
                    }
                };
                (state, smsg)
            } else {
                if let Some(t) = guard.get_mut(&task.id) {
                    t.state = TaskState::Failed;
                    t.error = Some(msg.clone());
                    crate::history::upsert_entry(t);
                }
                (TaskState::Failed, msg.clone())
            }
        };
        let _ = app.emit(
            "task-progress",
            &ProgressEvent {
                id: task.id.clone(),
                state,
                progress: 0.0,
                downloaded_bytes: 0,
                total_bytes: None,
                speed: None,
                eta: None,
                error: Some(ev_msg),
                output_path: None,
            },
        );
        if state == TaskState::Failed {
            Err(msg)
        } else {
            Ok(None)
        }
    }
}

/// 执行直链多线程下载。与 run_download 并列，由 kind 字段分流。
pub async fn run_direct_download(
    app: tauri::AppHandle,
    task: Task,
    settings: Settings,
    token: Arc<CancelToken>,
    tasks: SharedTasks,
) -> Result<Option<String>, String> {
    use tauri::Emitter;

    // 任务可能自带保存目录；为空时用全局默认目录
    let dir = resolve_task_dir(&settings, &task)?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    token.attach_flag(cancel_flag.clone());

    // attach 之前就被取消的话，别再去发探测请求了。
    // attach_flag 会把已有取消状态同步进来，这里只是省掉一次无谓的网络往返。
    if cancel_flag.load(Ordering::SeqCst) {
        let (state, msg, (prog, bytes, total)) = {
            let mut guard = tasks.lock().await;
            match guard.get_mut(&task.id) {
                Some(t) => apply_stopped_state(t, &token),
                None => (stopped_state(&token).0, stopped_state(&token).1, (0.0, 0, None)),
            }
        };
        let _ = app.emit(
            "task-progress",
            &ProgressEvent {
                id: task.id.clone(),
                state,
                progress: prog,
                downloaded_bytes: bytes,
                total_bytes: total,
                speed: None,
                eta: None,
                error: Some(msg),
                output_path: None,
            },
        );
        return Ok(None);
    }

    // 按目标 host 决定是否带上 HuggingFace token：直链请求走的是 reqwest，
    // 不经过 yt-dlp 的参数拼装，凭证作用域必须在这一层同样成立。
    let mut net = crate::settings::NetCfg::for_url(&settings, &task.url);
    // 任务自带 Referer（浏览器扩展/深链带来）：防盗链直链必须原样带上，
    // 否则 403；它比设置里的预设更具体，直接覆盖。
    if let Some(r) = task.referer.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        net.referer = Some(r.to_string());
    }
    // 任务级限速覆盖全局：Some(v) 时以任务为准（Some(0) = 本任务不限速，
    // 即使全局开了限速——「这个任务要抢速度」是明确意图）。
    if let Some(kb) = task.rate_kb {
        net.rate_kb = kb;
    }
    let mut threads = if task.threads > 0 {
        task.threads
    } else {
        settings.default_threads.max(1)
    };
    // HuggingFace 匿名下载有限流（线程过多触发 403）：没配 token 时按设置压低线程数。
    if crate::util::is_huggingface_url(&task.url)
        && settings.hf_token_trimmed().is_none()
        && settings.hf_thread_cap > 0
    {
        threads = threads.min(settings.hf_thread_cap);
    }

    let app2 = app.clone();
    let id2 = task.id.clone();
    let tasks2 = tasks.clone();

    // 进度回调来自下载器内部的非 async 闭包（多分块线程共用），
    // 而任务表是 tokio::sync::Mutex，不能在同步上下文里 await。
    // 这里用一个 std::sync::Mutex 直接写共享快照，再以非阻塞方式投递事件。
    // 实际上 tasks 用的是 tokio Mutex，故这里改为经由通道交给一个 async 消费者处理。
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ProgressEvent>();

    // 事件消费者：把进度写入任务表并推给前端
    let app_c = app2.clone();
    let id_c = id2.clone();
    let tasks_c = tasks2.clone();
    let consumer = tauri::async_runtime::spawn(async move {
        while let Some(ev) = rx.recv().await {
            {
                let mut guard = tasks_c.lock().await;
                let Some(t) = guard.get_mut(&id_c) else {
                    continue;
                };
                // 只让「还在跑」的状态接受进度覆盖。取消/暂停/完成之后通道里
                // 可能还压着几帧旧进度，无守卫会把用户的取消改回 Downloading。
                if !matches!(
                    t.state,
                    TaskState::Queued | TaskState::Downloading | TaskState::Merging
                ) {
                    continue;
                }
                t.progress = ev.progress;
                t.downloaded_bytes = ev.downloaded_bytes;
                t.total_bytes = ev.total_bytes;
                t.speed = ev.speed.clone();
                t.eta = ev.eta.clone();
                t.state = ev.state;
            }
            let _ = app_c.emit("task-progress", &ev);
        }
    });

    // FTP 任务：direct 的托管入口走阻塞 IO，包进 spawn_blocking；
    // 进度经同一 mpsc 通道，断点用 direct 的 .veloxgrab-part（REST 续传）。
    if task.url.to_ascii_lowercase().starts_with("ftp://") {
        let url = task.url.clone();
        let dir_c = dir.clone();
        let title_c = task.title.clone();
        let id_c = task.id.clone();
        let cancel_c = cancel_flag.clone();
        let rate_c = net.rate_kb;
        let sha_c = task.sha256.clone();
        let tx_c = tx.clone();
        let result = tokio::task::spawn_blocking(move || {
            crate::direct::download_ftp_managed(
                &url, &id_c, &dir_c, &title_c, rate_c, sha_c.as_deref(), &cancel_c, |dp| {
                    let _ = tx_c.send(ProgressEvent {
                        id: id_c.clone(),
                        state: TaskState::Downloading,
                        progress: dp.progress,
                        downloaded_bytes: dp.downloaded,
                        total_bytes: dp.total,
                        speed: dp.speed,
                        eta: dp.eta,
                        error: None,
                        output_path: None,
                    });
                },
            )
        })
        .await
        .unwrap_or_else(|e| Err(format!("FTP 下载任务异常: {e}")));

        // 通道消费完再走统一的完成/失败落表
        let _ = consumer.await;
        return match result {
            Ok(path) => {
                let path_str = path.to_string_lossy().to_string();
                let final_size = std::fs::metadata(&path).map(|m| m.len()).ok();
                let (state, ev_err, snap) = {
                    let mut guard = tasks.lock().await;
                    match guard.get_mut(&task.id) {
                        Some(t) if token.is_canceled() => {
                            let (state, msg, snap) = apply_stopped_state(t, &token);
                            (state, Some(msg), snap)
                        }
                        Some(t) => {
                            let done_bytes = final_size.unwrap_or(t.downloaded_bytes);
                            let done_total = final_size.or(t.total_bytes);
                            t.state = TaskState::Done;
                            t.progress = 100.0;
                            t.output_path = Some(path_str.clone());
                            t.error = None;
                            t.speed = None;
                            t.downloaded_bytes = done_bytes;
                            t.total_bytes = done_total;
                            crate::history::upsert_entry(t);
                            (TaskState::Done, None, (100.0, done_bytes, done_total))
                        }
                        None => (
                            TaskState::Done,
                            None,
                            (100.0, final_size.unwrap_or(0), final_size),
                        ),
                    }
                };
                let (prog, done_bytes, done_total) = snap;
                let _ = app.emit(
                    "task-progress",
                    &ProgressEvent {
                        id: task.id.clone(),
                        state,
                        progress: prog,
                        downloaded_bytes: done_bytes,
                        total_bytes: done_total,
                        speed: None,
                        eta: None,
                        error: ev_err,
                        output_path: (state == TaskState::Done).then_some(path_str.clone()),
                    },
                );
                Ok(if state == TaskState::Done { Some(path_str) } else { None })
            }
            Err(e) => {
                let (state, msg, snap) = {
                    let mut guard = tasks.lock().await;
                    match guard.get_mut(&task.id) {
                        Some(t) => {
                            if token.is_canceled() || crate::direct::is_cancelled_error(&e) {
                                // 暂停/取消压着失败到达：落停止态并按语义清瞬时字段
                                apply_stopped_state(t, &token)
                            } else {
                                t.state = TaskState::Failed;
                                t.error = Some(e.clone());
                                t.speed = None;
                                t.eta = None;
                                crate::history::upsert_entry(t);
                                let snap = stop_snapshot(t, t.state);
                                (TaskState::Failed, e.clone(), snap)
                            }
                        }
                        None => (TaskState::Failed, e.clone(), (0.0, 0, None)),
                    }
                };
                let (prog, bytes, total) = snap;
                let _ = app.emit(
                    "task-progress",
                    &ProgressEvent {
                        id: task.id.clone(),
                        state,
                        progress: prog,
                        downloaded_bytes: bytes,
                        total_bytes: total,
                        speed: None,
                        eta: None,
                        error: Some(msg),
                        output_path: None,
                    },
                );
                Ok(None)
            }
        };
    }

    let result = crate::direct::download_direct(
        &task.url,
        &task.id,
        &dir,
        // 界面上的「保存文件名」就存在 task.title 里；直链任务没有别的来源
        Some(task.title.as_str()),
        threads,
        // 覆盖仍由 direct 侧按「同一 URL 的本程序产物」再校验一次
        settings.name_conflict == "overwrite",
        cancel_flag.clone(),
        // 完成前 SHA-256 校验的预期值（任务声明了才传）
        task.sha256.as_deref(),
        move |p| {
            let _ = tx.send(ProgressEvent {
                id: id2.clone(),
                state: TaskState::Downloading,
                progress: p.progress,
                downloaded_bytes: p.downloaded,
                total_bytes: p.total,
                speed: p.speed.clone(),
                eta: p.eta.clone(),
                error: None,
                output_path: None,
            });
        },
        &net,
    )
    .await;

    // 进度消费者读完通道后自然退出
    let _ = consumer.await;

    match result {
        Ok(path) => {
            let path_str = path.to_string_lossy().to_string();
            // 完成时用磁盘上的真实文件长度兜底。
            //
            // 进度线程每 150ms 才上报一次，几 MB 的本地/内网下载常常在第一次
            // 采样之前就跑完了——这时前端只收到下面这一个终态事件，而它原先把
            // downloaded_bytes/total_bytes 写死成 0/None，表格「大小」列于是
            // 永远显示「—」。按磁盘长度回填，慢速和快速下载都能拿到正确大小。
            let final_size = std::fs::metadata(&path).map(|m| m.len()).ok();

            // 锁内复查取消标志，理由与 run_download 完全相同：cancel_one 也用
            // tasks 锁做「查令牌 + 落终态」，两边互斥，不会出现「显示完成但用户
            // 明明点过取消」的幽灵结果。
            let (state, ev_err, snap) = {
                let mut guard = tasks.lock().await;
                match guard.get_mut(&task.id) {
                    Some(t) if token.is_canceled() => {
                        let (state, msg, snap) = apply_stopped_state(t, &token);
                        (state, Some(msg), snap)
                    }
                    Some(t) => {
                        let done_bytes = final_size.unwrap_or(t.downloaded_bytes);
                        let done_total = final_size.or(t.total_bytes);
                        t.state = TaskState::Done;
                        t.progress = 100.0;
                        t.output_path = Some(path_str.clone());
                        t.error = None;
                        t.speed = None;
                        t.downloaded_bytes = done_bytes;
                        t.total_bytes = done_total;
                        // 记录历史：完成时间、最终输出路径（历史页点「打开所在文件夹」要用）
                        crate::history::upsert_entry(t);
                        (TaskState::Done, None, (100.0, done_bytes, done_total))
                    }
                    None => (
                        TaskState::Done,
                        None,
                        (100.0, final_size.unwrap_or(0), final_size),
                    ),
                }
            };
            let (prog, done_bytes, done_total) = snap;
            let _ = app.emit(
                "task-progress",
                &ProgressEvent {
                    id: task.id.clone(),
                    state,
                    progress: prog,
                    downloaded_bytes: done_bytes,
                    total_bytes: done_total,
                    speed: None,
                    eta: None,
                    error: ev_err,
                    output_path: (state == TaskState::Done).then_some(path_str.clone()),
                },
            );
            Ok(if state == TaskState::Done {
                Some(path_str)
            } else {
                None
            })
        }
        Err(e) => {
            // 直链的取消/暂停在 download_direct 内部就返回 Err("已取消")，
            // 所以这里除了看 token，还要认那条消息。暂停优先：token 被 pause()
            // 过的话，即便消息文本是「已取消」也要落成 Paused。
            //
            // 判定必须在 tasks 锁内做：否则「读到未取消 → 取消方写 Canceled →
            // 我们再写 Failed」这半拍会把用户刚点的取消覆盖掉。
            let (state, msg, snap) = {
                let mut guard = tasks.lock().await;
                match guard.get_mut(&task.id) {
                    Some(t) => {
                        if token.is_canceled() || crate::direct::is_cancelled_error(&e) {
                            // 暂停/取消压着失败到达：落停止态并按语义清瞬时字段
                            apply_stopped_state(t, &token)
                        } else {
                            t.state = TaskState::Failed;
                            t.error = Some(e.clone());
                            t.speed = None;
                            t.eta = None;
                            crate::history::upsert_entry(t);
                            let snap = stop_snapshot(t, t.state);
                            (TaskState::Failed, e.clone(), snap)
                        }
                    }
                    None => (TaskState::Failed, e.clone(), (0.0, 0, None)),
                }
            };
            let (prog, bytes, total) = snap;
            let _ = app.emit(
                "task-progress",
                &ProgressEvent {
                    id: task.id.clone(),
                    state,
                    progress: prog,
                    downloaded_bytes: bytes,
                    total_bytes: total,
                    speed: None,
                    eta: None,
                    error: Some(msg),
                    output_path: None,
                },
            );
            Ok(None)
        }
    }
}

/// 强制终止子进程（Windows 用 taskkill /T 杀进程树，避免 ffmpeg 残留）
pub fn kill_process_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        // 绝对路径，与 plan.rs 调 shutdown.exe 的纪律一致：PATH 上出现同名
        // 恶意 exe 时不能让它借「杀进程」被执行。
        let taskkill = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32\\taskkill.exe"))
            .unwrap_or_else(|_| "taskkill.exe".to_string());
        let _ = std::process::Command::new(taskkill)
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(0x0800_0000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
}

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(test)]
mod tests {
    use super::*;

    /// P3-8/P3-1：apply_stopped_state 的字段语义——取消清全部瞬时字段，
    /// 暂停全保留（断点还在盘上，这些值就是「下到哪」的事实）。
    /// 这个函数是 P3-1 修复的核心收口，7 个停止点都走它，语义必须锁死。
    fn stopped_task_fixture() -> Task {
        Task {
            id: "t1_0".into(),
            url: "https://e.com/a.bin".into(),
            title: "a.bin".into(),
            thumbnail: None,
            duration: None,
            format_id: "direct".into(),
            quality_label: "4 线程".into(),
            has_audio: false,
            best_audio_format: None,
            state: TaskState::Downloading,
            progress: 42.5,
            downloaded_bytes: 425,
            total_bytes: Some(1000),
            speed: Some("1.2 MiB/s".into()),
            eta: Some("00:07".into()),
            output_path: None,
            error: None,
            file_missing: false,
            created_at: crate::commands::now_ms(),
            kind: "direct".into(),
            threads: 4,
            save_dir: None,
            expected_ext: Some("bin".into()),
        start_at: None,
        rate_kb: None,
        sha256: None,
        referer: None,
        }
    }

    #[test]
    fn apply_stopped_state_canceled_clears_transient_fields() {
        let mut t = stopped_task_fixture();
        let token = CancelToken::new();
        token.cancel();
        let (state, _msg, (prog, bytes, total)) = apply_stopped_state(&mut t, &token);
        assert_eq!(state, TaskState::Canceled);
        assert_eq!((prog, bytes, total), (0.0, 0, None), "事件快照同步清零");
        assert_eq!(t.progress, 0.0);
        assert_eq!(t.downloaded_bytes, 0);
        assert!(t.total_bytes.is_none());
        assert!(t.speed.is_none());
        assert!(t.eta.is_none());
        assert!(t.error.is_some(), "错误文案必须带「已取消」");
    }

    #[test]
    fn apply_stopped_state_paused_keeps_everything() {
        let mut t = stopped_task_fixture();
        let token = CancelToken::new();
        token.pause();
        let (state, _msg, (prog, bytes, total)) = apply_stopped_state(&mut t, &token);
        assert_eq!(state, TaskState::Paused);
        assert_eq!((prog, bytes, total), (42.5, 425, Some(1000)), "暂停快照原样");
        assert_eq!(t.progress, 42.5);
        assert_eq!(t.downloaded_bytes, 425);
        assert_eq!(t.total_bytes, Some(1000));
        // speed/eta 保留与否不属本函数契约（worker 停止时前端按 live 判定隐藏），
        // 但进度/字节/总量是断点语义的载体，必须原样。
    }

    /// P2-3：URL 字面量闸的拒绝文案必须算「 hopeless」——地址本身违规，
    /// 换 Cookie 重试不会改变判定，两轮重试纯属浪费。
    #[test]
    fn gate_rejections_are_hopeless_errors() {
        assert!(is_hopeless_error("下载地址指向链路本地/保留地址"));
        assert!(is_hopeless_error("下载地址协议不支持: file"));
        assert!(is_hopeless_error("下载地址不是合法 URL"));
        // 对照：普通 yt-dlp 网络错误不算（带 Cookie 重试可能有意义）
        assert!(!is_hopeless_error("HTTP Error 403: Forbidden"));
        assert!(!is_hopeless_error("Sign in to confirm you're not a bot"));
    }

    #[test]
    fn parse_size_handles_estimate_prefix() {
        // yt-dlp 对估算值输出 `~120.45MiB`，不剥 `~` 会导致 total 为 None
        assert_eq!(parse_size("~120.45MiB"), Some((120.45f64 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_size("120.45MiB"), Some((120.45f64 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_size("~1.5GiB"), Some((1.5f64 * 1024.0 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_size("512.00KiB"), Some(512 * 1024));
        assert_eq!(parse_size("1024B"), Some(1024));
    }

    #[test]
    fn parse_size_rejects_garbage() {
        assert_eq!(parse_size("Unknown"), None);
        assert_eq!(parse_size("N/A"), None);
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("~"), None);
    }

    #[test]
    fn parse_progress_line_extracts_named_fields() {
        let p = parse_progress_line("[download]  42.3% of ~120.45MiB at    3.21MiB/s ETA 00:28")
            .expect("进度行应能解析");

        assert!((p.progress - 42.3).abs() < 1e-9);
        let total = p.total.expect("带 ~ 的估算值也要能解析");
        assert_eq!(total, (120.45f64 * 1024.0 * 1024.0) as u64);
        assert_eq!(p.downloaded, ((42.3 / 100.0) * total as f64) as u64);
        assert_eq!(p.speed.as_deref(), Some("3.21MiB/s"));
        assert_eq!(p.eta.as_deref(), Some("00:28"));

        // 没有速度/ETA 时应该是 None，而不是空字符串
        let p2 = parse_progress_line("[download]  10.0% of 10.00MiB").unwrap();
        assert_eq!(p2.speed, None);
        assert_eq!(p2.eta, None);

        // 不是进度行
        assert!(parse_progress_line("[info] Downloading").is_none());
    }

    #[test]
    fn cleanup_removes_stale_artifacts_only() {
        let root = std::env::temp_dir().join(format!("veloxgrab_cleanup_{}", crate::util::short_hash(
            &format!("{:?}", std::time::SystemTime::now())
        )));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // 半成品：三个都算陈旧
        let stale_dl = root.join("movie.mp4.veloxgrab-downloading");
        let stale_part = root.join("movie.mp4.veloxgrab-part");
        let stale_ptmp = root.join("movie.mp4.veloxgrab-part.tmp");
        // 陈旧但正常的成品文件，绝不能删
        let real_file = root.join("movie.mp4");
        // 名字里带 veloxgrab 但不是我们的后缀，也不能删
        let lookalike = root.join("notes.veloxgrab-downloading.bak");
        for p in [&stale_dl, &stale_part, &stale_ptmp, &real_file, &lookalike] {
            std::fs::write(p, b"x").unwrap();
        }

        // 临时目录：一个空的、一个有陈旧内容的、一个带新鲜内容的
        let tmp_root = root.join(".veloxgrab-tmp");
        let empty_dir = tmp_root.join("137-aaaaaaaa");
        let stale_dir = tmp_root.join("140-bbbbbbbb");
        let fresh_dir = tmp_root.join("22-cccccccc");
        for d in [&empty_dir, &stale_dir, &fresh_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(stale_dir.join("video.f137.mp4.part"), b"x").unwrap();
        let fresh_part = fresh_dir.join("video.f22.mp4.part");
        std::fs::write(&fresh_part, b"x").unwrap();

        // 清理窗口是 7 天，所以「陈旧」必须比 7 天更老；用 10 天前区分。
        // 新鲜的（刚写入）自然落在窗口内，不用动。
        let ten_days_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 24 * 3600);
        for p in [&stale_dl, &stale_part, &stale_ptmp, &stale_dir.join("video.f137.mp4.part")] {
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.set_modified(ten_days_ago).unwrap();
        }

        cleanup_stale_artifacts(&root, std::time::Duration::from_secs(7 * 24 * 3600));

        assert!(!stale_dl.exists(), "陈旧半成品应被删除");
        assert!(!stale_part.exists(), "陈旧断点文件应被删除");
        assert!(!stale_ptmp.exists(), "陈旧断点临时文件应被删除");
        assert!(real_file.exists(), "正常成品文件不能被误删");
        assert!(lookalike.exists(), "后缀不匹配的文件不能被误删");
        assert!(!empty_dir.exists(), "空临时目录应被删除");
        assert!(!stale_dir.exists(), "内容全陈旧的临时目录应被删除");
        assert!(fresh_dir.exists(), "正在下载的临时目录必须保留");
        assert!(fresh_part.exists(), "活跃的 .part 文件必须保留");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 建「几秒前」的文件：把时间往回调而不是往前拨，断言统一用 1 秒的
    /// 清理窗口，不依赖系统时间与文件系统的时间粒度。
    fn write_aged(path: &std::path::Path, age: std::time::Duration) {
        std::fs::write(path, b"x").unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let t = std::time::SystemTime::now()
            .checked_sub(age)
            .expect("系统时间不该是 1970 年附近");
        f.set_modified(t).unwrap();
    }

    fn fresh_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "veloxgrab_cleanup_{tag}_{}",
            crate::util::short_hash(&format!("{:?}", std::time::SystemTime::now()))
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn cleanup_scans_nested_dirs_with_depth_limit() {
        let root = fresh_root("nested");
        let week = std::time::Duration::from_secs(7 * 24 * 3600);

        // 第 1 层子目录里的陈旧半成品：旧实现只扫顶层，永远漏掉
        let l1 = root.join("Video");
        std::fs::create_dir_all(&l1).unwrap();
        let nested_stale = l1.join("movie.mp4.veloxgrab-downloading.t1_0");
        write_aged(&nested_stale, week + week);
        // 第 3 层（允许的最深一层）里的也要删
        let l3 = root.join("a").join("b").join("c");
        std::fs::create_dir_all(&l3).unwrap();
        let deep_stale = l3.join("x.zip.veloxgrab-part");
        write_aged(&deep_stale, week + week);
        // 第 4 层超出深度上限：留着（宁可不删也不做无界扫描）
        let l4 = root.join("a").join("b").join("c").join("d");
        std::fs::create_dir_all(&l4).unwrap();
        let too_deep = l4.join("y.zip.veloxgrab-part");
        write_aged(&too_deep, week + week);
        // 子目录里的新鲜半成品与正常文件都不能动
        let nested_fresh = l1.join("fresh.mp4.veloxgrab-downloading.t2_0");
        std::fs::write(&nested_fresh, b"x").unwrap();
        let nested_real = l1.join("movie.mp4");
        write_aged(&nested_real, week + week);

        cleanup_stale_artifacts(&root, week);

        assert!(!nested_stale.exists(), "子目录里的陈旧半成品应被删除");
        assert!(!deep_stale.exists(), "深度上限内的陈旧半成品应被删除");
        assert!(too_deep.exists(), "超出深度上限的不该被扫到");
        assert!(nested_fresh.exists(), "子目录里的新鲜半成品必须保留");
        assert!(nested_real.exists(), "子目录里的正常文件不能被误删");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_stops_at_dir_budget() {
        let root = fresh_root("budget");
        let now = std::time::SystemTime::now();
        let cutoff = now + std::time::Duration::from_secs(60); // 一律算陈旧

        // 预算 1：只够扫根目录自己，子目录进不去
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let in_sub = sub.join("a.veloxgrab-part");
        std::fs::write(&in_sub, b"x").unwrap();
        let mut budget = 1usize;
        scan_dir_for_stale(&root, 0, cutoff, &mut budget);
        assert_eq!(budget, 0, "根目录自身消耗掉唯一预算");
        assert!(in_sub.exists(), "预算耗尽后不得继续进子目录");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_judges_tmp_dir_by_whole_tree() {
        let root = fresh_root("tmp_tree");
        let week = std::time::Duration::from_secs(7 * 24 * 3600);
        // 临时根目录在子目录下（任务单独设了保存路径），旧实现连这个位置都不看
        let tmp_root = root.join("sub").join(".veloxgrab-tmp");

        // 里层套着目录、最里是正在写的 .part：整棵子树不算陈旧，必须保留
        let active_inner = tmp_root.join("137-aaaaaaaa").join("fragments");
        std::fs::create_dir_all(&active_inner).unwrap();
        let live_part = active_inner.join("video.f137.mp4.part");
        std::fs::write(&live_part, b"x").unwrap();

        // 里层套着目录、最里的 .part 早就没动过：整棵删掉。
        // 旧实现只看直接子项，而「里层目录」自身的 mtime 是刚建的，会误判成在用。
        let dead_inner = tmp_root.join("140-bbbbbbbb").join("fragments");
        std::fs::create_dir_all(&dead_inner).unwrap();
        write_aged(&dead_inner.join("video.f140.mp4.part"), week + week);

        // 子树里有一个陈旧文件、一个新鲜文件：有活跃内容就保留
        let mixed_inner = tmp_root.join("22-cccccccc").join("fragments");
        std::fs::create_dir_all(&mixed_inner).unwrap();
        write_aged(&mixed_inner.join("old.f1.mp4.part"), week + week);
        let mixed_live = mixed_inner.join("video.f22.mp4.part");
        std::fs::write(&mixed_live, b"x").unwrap();

        cleanup_stale_artifacts(&root, week);

        assert!(live_part.exists(), "子树里有活跃文件时不得整目录删除");
        assert!(
            !tmp_root.join("140-bbbbbbbb").exists(),
            "整棵子树陈旧的临时目录应被删除"
        );
        assert!(mixed_live.exists(), "新旧混放的目录按在用保留");
        assert!(mixed_inner.join("old.f1.mp4.part").exists(), "保留的目录里不动单个文件");
        assert!(tmp_root.exists(), "还有在用的临时目录时根目录保留");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn sample_task(save_dir: Option<&str>) -> Task {
        Task {
            id: "t1_0".into(),
            url: "https://e.com/f.bin".into(),
            title: "movie".into(),
            thumbnail: None,
            duration: None,
            format_id: "best".into(),
            quality_label: "Best".into(),
            has_audio: true,
            best_audio_format: None,
            state: TaskState::Queued,
            progress: 0.0,
            downloaded_bytes: 0,
            total_bytes: None,
            speed: None,
            eta: None,
            output_path: None,
            error: None,
            file_missing: false,
            created_at: crate::commands::now_ms(),
            kind: "direct".into(),
            threads: 4,
            save_dir: save_dir.map(str::to_string),
            expected_ext: None,
        start_at: None,
        rate_kb: None,
        referer: None,
        sha256: None,
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "veloxgrab_{tag}_{}_{}",
            std::process::id(),
            crate::util::short_hash(&format!("{:?}", std::time::SystemTime::now()))
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// P1-1：history 回灌的 save_dir 必须在真正下载/清理前再过一次闸门。
    #[test]
    fn resolve_task_dir_rechecks_untrusted_history_dirs() {
        let base = scratch("gate");
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let settings = Settings {
            download_dir: root.to_string_lossy().to_string(),
            ..Settings::default()
        };

        // 根内子目录：放行（不存在时创建）
        let inside = root.join("sub");
        let t = sample_task(Some(inside.to_str().unwrap()));
        assert_eq!(resolve_task_dir(&settings, &t).unwrap(), inside);
        assert!(inside.is_dir());

        // 根外且不在信任集：静默回落默认根，绝不按脏数据写出去
        let t = sample_task(Some(outside.to_str().unwrap()));
        assert_eq!(resolve_task_dir(&settings, &t).unwrap(), root);

        // 相对路径 + 上跳同样回落
        let t = sample_task(Some(r"..\..\Windows"));
        assert_eq!(resolve_task_dir(&settings, &t).unwrap(), root);

        // 已批准过的根外目录仍然可用（升级前用户同意过的历史任务）
        let mut settings = settings;
        settings.trusted_dirs.push(outside.to_string_lossy().to_string());
        let t = sample_task(Some(outside.to_str().unwrap()));
        assert_eq!(resolve_task_dir(&settings, &t).unwrap(), outside);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// P0-2：分类目录只对「没有手选保存目录」的任务生效。
    #[test]
    fn resolve_task_dir_routes_categories_only_without_explicit_dir() {
        let base = scratch("cat");
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();

        let settings = Settings {
            download_dir: root.to_string_lossy().to_string(),
            categories_enabled: true,
            ..Settings::default()
        };

        let mut t = sample_task(None);
        t.expected_ext = Some("mp4".into());
        assert_eq!(resolve_task_dir(&settings, &t).unwrap(), root.join("Video"));

        // 手选目录代表用户已明确回答「存哪」，分类规则不得再套一层
        let custom = root.join("custom");
        let mut t = sample_task(Some(custom.to_str().unwrap()));
        t.expected_ext = Some("mp4".into());
        assert_eq!(resolve_task_dir(&settings, &t).unwrap(), custom);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// P0-6：只有排队/暂停/失败可以编辑；运行中与终态一律拒绝。
    #[test]
    fn only_idle_states_are_editable() {
        assert!(TaskState::Queued.is_editable());
        assert!(TaskState::Paused.is_editable());
        assert!(TaskState::Failed.is_editable());
        assert!(!TaskState::Downloading.is_editable());
        assert!(!TaskState::Merging.is_editable());
        assert!(!TaskState::Done.is_editable());
        assert!(!TaskState::Canceled.is_editable());
    }

    /// P2：兜底找成品时不能把「同前缀的别的文件」或十分钟前的旧文件算进来。
    #[test]
    fn find_recent_output_is_strict_about_prefix_and_age() {
        let dir = scratch("recent");
        let real = dir.join("movie.mp4");
        let lookalike = dir.join("movie2.mp4");
        let temp = dir.join("movie.mp4.veloxgrab-downloading.t1_0");
        for p in [&real, &lookalike, &temp] {
            std::fs::write(p, b"x").unwrap();
        }

        let created = crate::commands::now_ms();
        assert_eq!(
            find_recent_output(&dir, "movie", created),
            Some(real.to_string_lossy().to_string()),
            "只能命中 movie.*，不能命中 movie2.mp4 或临时文件"
        );

        // 把成品改成两小时前：早于任务创建时间，不能当成本次输出
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(&real)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(find_recent_output(&dir, "movie", created), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P2：标题里的 `%` 必须转义，否则 yt-dlp 会把 `%(ext)s` 一起吃掉。
    #[test]
    fn output_template_escapes_percent_in_title() {
        let mut t = sample_task(None);
        t.title = "100% 完成".into();
        let tpl = output_template(r"C:\dl", &t);
        assert!(tpl.contains("100%% 完成.%(ext)s"), "{tpl}");
    }
}
