use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::process::Command;

use crate::settings::Settings;

/// 单次探测（`yt-dlp -J`）的总时限。
///
/// 不给上限的话，半开连接或需要人机验证的页面能让它挂十几分钟；
/// 前端此时「解析」按钮是 disabled 的，用户既不能取消也不能重试。
const PROBE_TIMEOUT: Duration = Duration::from_secs(90);

/// 由 lib.rs 在 setup 阶段注入的 Tauri 资源目录。
/// 安装版里 yt-dlp / ffmpeg 会随资源被放到 $INSTDIR 或其 bin/ 子目录。
static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn set_resource_dir(dir: PathBuf) {
    let _ = RESOURCE_DIR.set(dir);
}

/// 资源目录（安装后即 $INSTDIR）。扩展目录、附带工具都从这里找。
pub fn resource_dir() -> Option<&'static PathBuf> {
    RESOURCE_DIR.get()
}

/// 在资源目录里按若干相对路径找一个可执行文件
fn probe_resource_dir(names: &[&str]) -> Option<PathBuf> {
    let dir = resource_dir()?;
    for name in names {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// 可执行文件路径缓存。
///
/// 这两个路径在进程生命周期内不会变，但 `push_common_args` 每次拼命令都会问一次
/// ffmpeg 在哪——找不到时那是一次完整的 PATH 遍历（Windows 上常见 30~60 个目录，
/// 每个一次 `is_file()`）。每次探测、每次下载都要付这个成本，缓存一次即可。
///
/// 代价：运行中把 ffmpeg 装进 PATH 不会被发现，需要重启（与 README 的说明一致）。
static YTDLP_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static FFMPEG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// yt-dlp 可执行文件的定位策略：
/// 1. 环境变量 VELOXGRAB_YTDLP
/// 2. Tauri 资源目录（安装版）
/// 3. 程序目录旁的 bin/yt-dlp.exe（便携/打包分发用）
/// 4. PATH 中的 yt-dlp
pub fn resolve_ytdlp() -> Result<PathBuf, String> {
    YTDLP_PATH
        .get_or_init(resolve_ytdlp_uncached)
        .clone()
        .ok_or_else(|| {
            "未找到 yt-dlp。请把 yt-dlp.exe 放到程序目录，或设置环境变量 VELOXGRAB_YTDLP 指向它。".to_string()
        })
}

fn resolve_ytdlp_uncached() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("VELOXGRAB_YTDLP") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let exe_name = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
    if let Some(p) = probe_resource_dir(&[
        "bin/yt-dlp.exe",
        "yt-dlp.exe",
        "bin/yt-dlp",
        "yt-dlp",
    ]) {
        return Some(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["yt-dlp.exe", "bin/yt-dlp.exe"] {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    // PATH 查找
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn resolve_ffmpeg() -> Option<PathBuf> {
    FFMPEG_PATH.get_or_init(resolve_ffmpeg_uncached).clone()
}

fn resolve_ffmpeg_uncached() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("VELOXGRAB_FFMPEG") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Some(p) = probe_resource_dir(&[
        "bin/ffmpeg.exe",
        "ffmpeg.exe",
        "bin/ffmpeg",
        "ffmpeg",
    ]) {
        return Some(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["ffmpeg.exe", "bin/ffmpeg.exe"] {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    let exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 组装通用的网络/认证参数，probe 与 download 共用，保证行为一致。
///
/// `with_cookies` 控制是否带 Cookie。之所以要把 Cookie 单独摘出来，
/// 是因为它并非总是有益的：
///
/// * 大部分公开视频不带 Cookie 就能解析，带上反而多一次可能失败的步骤；
/// * 从 Chrome 127 / Edge 127 起，浏览器启用了 App-Bound Encryption，
///   yt-dlp 读不到 Cookie 库会直接报
///   `Could not copy Chrome cookie database` 或 `Failed to decrypt with DPAPI`，
///   导致**本来能下载的视频也解析失败**。
///
/// 所以正确姿势是按需降级：先不带 Cookie 试，失败了再带上。
/// 机密选项打包成的标准输入配置（yt-dlp 的 `--config -`）。
///
/// ## 为什么要走 stdin
///
/// 进程命令行在本机是公开信息——任务管理器、任何进程的 WMI 查询都看得到。
/// 代理地址里的密码、自定义请求头里的 API key、HuggingFace token 以前都作为
/// `--proxy` / `--add-headers` 参数直接挂在 yt-dlp 的命令行上：设置里用 DPAPI
/// 加密落盘，进程一启动就明文躺在命令行里，加密形同虚设。
///
/// ## 怎么用
///
/// 1. `push_common_args*` 返回本类型（机密项**不**进命令行）；
/// 2. `apply` 把 `--config -` 加进命令行（没有机密项时什么都不加）；
/// 3. 进程启动后由调用方把 `text()` 写进它的标准输入再关闭——解析任务走
///    `run_with_secret_config`，下载任务走 `feed_config`。
///
/// ## 格式
///
/// 一行一个选项，值用双引号包起来。yt-dlp 按 shlex 规则解析配置：`"` 写成
/// `\"`、`\` 写成 `\\`（实测 v2026.08.19：引号内的空格、`#`、`@` 原样保留）。
#[derive(Debug, Default, Clone)]
pub struct SecretConfig {
    lines: Vec<String>,
}

impl SecretConfig {
    /// 追加一个「标志 + 值」的机密选项。
    ///
    /// 值里含换行 / NUL 时**拒绝**并返回 false：配置是一行一个选项，换行会
    /// 把值的后半截变成另一条选项（等于让一个请求头的值注入任意 yt-dlp
    /// 参数）。设置层已经校验过这些值，这里是不依赖上游的最后一道闸。
    pub fn push(&mut self, flag: &str, value: &str) -> bool {
        if value.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return false;
        }
        self.lines.push(format!(
            "{flag} \"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        ));
        true
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// 喂给 yt-dlp 标准输入的完整文本（每个选项一行）。
    pub fn text(&self) -> String {
        let mut s = self.lines.join("\n");
        s.push('\n');
        s
    }

    /// 把 `--config -` 加进命令行。没有机密项时什么都不加——调用方照常把
    /// 子进程的 stdin 关掉即可。
    pub fn apply(&self, cmd: &mut Command) {
        if !self.is_empty() {
            cmd.arg("--config").arg("-");
        }
    }
}

pub fn push_common_args(
    cmd: &mut Command,
    settings: &Settings,
    with_cookies: bool,
    url: &str,
) -> SecretConfig {
    push_common_args_opt(cmd, settings, with_cookies, url, true)
}

/// `push_common_args` 的可选版本：`no_playlist` 单独控制。
///
/// 播放列表解析必须**放开** `--no-playlist`（否则 yt-dlp 只返回合集里的第一个
/// 条目），而单条下载仍要禁止它——不禁止的话，用户粘一个带 `&list=` 的视频
/// 地址，点一次下载会把整个合集都拽下来。
///
/// 机密项（代理凭据、自定义请求头、HF token）不进命令行，走返回的
/// `SecretConfig`（见其文档）。
pub fn push_common_args_opt(
    cmd: &mut Command,
    settings: &Settings,
    with_cookies: bool,
    url: &str,
    no_playlist: bool,
) -> SecretConfig {
    let mut secret = SecretConfig::default();
    cmd.arg("--no-warnings");
    if no_playlist {
        cmd.arg("--no-playlist");
    }
    // 尽力让 yt-dlp 用 UTF-8 输出。**它不是可靠防线**，实测（v2026.08.19 的
    // PyInstaller 独立 exe，简中系统）设了这两个变量仍然吐 cp936 字节：
    //   UTF-8 解 → "N��֡������35% ..."
    //   GBK   解 → "N卡帧率提升35% 全新dlss5模型再次优化"
    // 真正的防线是 decode.rs 的「先严格 UTF-8，再按系统代码页」两步解码。
    // 保留这两行只是给某些能识别它的发行版留个机会，无害。
    cmd.env("PYTHONUTF8", "1");
    cmd.env("PYTHONIOENCODING", "utf-8");

    if with_cookies {
        // Cookie：自定义文件优先，其次浏览器导入
        if !settings.cookies_file.trim().is_empty() {
            cmd.arg("--cookies").arg(&settings.cookies_file);
        } else if settings.cookies_from_browser != "none"
            && !settings.cookies_from_browser.trim().is_empty()
        {
            cmd.arg("--cookies-from-browser")
                .arg(&settings.cookies_from_browser);
        }
    }

    if let Some(ff) = resolve_ffmpeg() {
        cmd.arg("--ffmpeg-location").arg(ff);
    }

    // 全局限速：yt-dlp 的 --limit-rate 接受 500K / 4M 这类写法
    if settings.rate_limit_kb > 0 {
        cmd.arg("--limit-rate")
            .arg(format!("{}K", settings.rate_limit_kb));
    }
    // 代理地址可能带 `user:pass@`：整条走 stdin，不出现在命令行
    if let Some(p) = settings.proxy_url() {
        secret.push("--proxy", &p);
    }
    // 自定义请求头（防盗链 Referer / UA / API key）。yt-dlp 对 UA 和 Referer
    // 有专门参数，其余走 --add-headers；这里只做映射，校验已在
    // Settings::headers_for_url 里完成（白名单 + host 作用域）。
    // --add-headers 一律走 stdin：请求头的值常是 API key。
    let hf_auth = settings.hf_token_trimmed().is_some() && crate::util::is_huggingface_url(url);
    for (name, value) in settings.headers_for_url(url) {
        // HuggingFace token 已经用同一头名注入，避免发出两条 Authorization
        if hf_auth && name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if name.eq_ignore_ascii_case("user-agent") {
            cmd.arg("--user-agent").arg(value);
        } else if name.eq_ignore_ascii_case("referer") {
            cmd.arg("--referer").arg(value);
        } else {
            secret.push("--add-headers", &format!("{name}:{value}"));
        }
    }

    // HuggingFace：带 token 走 Authorization 头。
    //
    // 格式是 `--add-headers FIELD:VALUE`（旧文档里的 `--add-header`）。写成
    // `huggingface.co:Authorization:Bearer …` 会被当成字段名 `huggingface.co`，
    // 服务端根本收不到 Authorization——要下 gated 仓库只会一直 401。
    // host 判定必须走 is_huggingface_url：`contains("huggingface.co")` 会把
    // 查询串里带域名的任意 URL 也判中，等于把 token 交给攻击者。
    if let Some(tok) = settings.hf_token_trimmed() {
        if crate::util::is_huggingface_url(url) {
            secret.push("--add-headers", &format!("Authorization:Bearer {tok}"));
        }
    }
    secret
}

/// 把机密配置喂给**已启动**的子进程，然后关闭它的 stdin。
///
/// 子进程在读到 EOF 之前会一直等配置——所以必须在读它的输出之前调用，
/// 否则两边互等死锁。配置只有几百字节、子进程一启动就读它，写入不会被
/// 对方的输出堵住。写失败（子进程已退出）不向上传：让后续的 wait 给出
/// 真实的退出码和 stderr，比在这里编一个错误强。
pub async fn feed_config(stdin: Option<tokio::process::ChildStdin>, cfg: &SecretConfig) {
    if cfg.is_empty() {
        return;
    }
    use tokio::io::AsyncWriteExt;
    if let Some(mut stdin) = stdin {
        let _ = stdin.write_all(cfg.text().as_bytes()).await;
        // stdin 在语句末尾 drop → 子进程读到「配置结束」
    }
}

/// 启动子进程、喂完机密配置、等它跑完并收齐输出（stdout + stderr）。
///
/// `tokio::process::Command::output` 会直接关掉 stdin，子进程读到的是空配置，
/// 没法喂；所以这里手动 spawn → 写 stdin → `wait_with_output`。调用方仍需
/// 自己设 `kill_on_drop(true)`：超时丢弃 future 时子进程会被一起带走。
async fn run_with_secret_config(
    mut cmd: Command,
    cfg: &SecretConfig,
) -> std::io::Result<std::process::Output> {
    cmd.stdin(if cfg.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    feed_config(child.stdin.take(), cfg).await;
    child.wait_with_output().await
}

/// 用户是否配置了任何 Cookie 来源
pub fn has_cookie_source(settings: &Settings) -> bool {
    !settings.cookies_file.trim().is_empty()
        || (settings.cookies_from_browser != "none"
            && !settings.cookies_from_browser.trim().is_empty())
}

/// 把 yt-dlp 的 stderr 压成几行可读的错误摘要
fn summarize_err(stderr: &[u8]) -> String {
    // 用 decode_output 而不是 from_utf8_lossy：yt-dlp 的错误信息里常带中文
    // 文件名/标题（例如"文件已存在"），lossy 会把这部分变成问号，用户看到的
    // 报错就是一堆 `?`，无从判断到底卡在哪个文件上。见 decode.rs。
    let err = crate::decode::decode_output(stderr);
    err.lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// 解析出的单个可下载格式
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatOption {
    pub format_id: String,
    pub label: String,
    pub ext: String,
    pub resolution: String,
    /// 视频高度（像素）。排序与推荐都用它。
    ///
    /// 不能用 `resolution` 反解：yt-dlp 给的是 `"1920x1080"` 这种 WxH 格式，
    /// 早期实现按 `"1080p"` 解析，结果恒为 0，排序完全失效。
    #[serde(default)]
    pub height: u32,
    pub filesize: Option<u64>,
    pub has_video: bool,
    pub has_audio: bool,
    pub fps: Option<f64>,
    /// 是否为界面上的默认推荐项（最高分辨率且兼容性最好）
    #[serde(default)]
    pub recommended: bool,
}

/// 探测结果，返回给前端
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    pub id: String,
    pub title: String,
    pub uploader: Option<String>,
    pub thumbnail: Option<String>,
    pub duration: Option<f64>,
    pub webpage_url: String,
    pub extractor: String,
    pub formats: Vec<FormatOption>,
    pub best_audio_format: Option<String>,
    pub has_video_stream: bool,
}

/// 宽松 u64 反序列化。
///
/// 部分 extractor 的 `filesize`/`filesize_approx` 是浮点、个别字段是字符串
/// 数字。强类型 `Option<u64>` 遇到类型偏差会把**整条 -J JSON** 一票否决——
/// 明明能下载的视频报「解析 JSON 失败」。这里按「数字/字符串都尽量收，
/// 收不了当缺失」处理：这些都是展示元数据，宁缺勿炸。
fn de_flexible_u64<'de, D>(d: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let v: Option<serde_json::Value> = Option::deserialize(d)?;
    match v {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => {
            Ok(n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)))
        }
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.parse::<u64>()
                .ok()
                .or_else(|| t.parse::<f64>().ok().map(|f| f as u64))
                .map(Some)
                .ok_or_else(|| D::Error::custom("无法解析为整数"))
        }
        // 其它类型（bool/数组…）按缺失处理，不炸整条 JSON
        _ => Ok(None),
    }
}

/// 宽松 f64 反序列化，语义同 `de_flexible_u64`。
fn de_flexible_f64<'de, D>(d: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let v: Option<serde_json::Value> = Option::deserialize(d)?;
    match v {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => Ok(n.as_f64()),
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.parse::<f64>()
                .map(Some)
                .map_err(|_| D::Error::custom("无法解析为数字"))
        }
        _ => Ok(None),
    }
}

#[derive(Debug, Deserialize)]
struct RawFormat {
    format_id: Option<String>,
    ext: Option<String>,
    resolution: Option<String>,
    #[serde(default, deserialize_with = "de_flexible_u64")]
    height: Option<u64>,
    vcodec: Option<String>,
    acodec: Option<String>,
    #[serde(default, deserialize_with = "de_flexible_u64")]
    filesize: Option<u64>,
    #[serde(default, deserialize_with = "de_flexible_u64")]
    filesize_approx: Option<u64>,
    #[serde(default, deserialize_with = "de_flexible_f64")]
    fps: Option<f64>,
    format_note: Option<String>,
    /// 音频平均码率（kbps）
    #[serde(default, deserialize_with = "de_flexible_f64")]
    abr: Option<f64>,
    /// 总码率（kbps），abr 缺失时的兜底
    #[serde(default, deserialize_with = "de_flexible_f64")]
    tbr: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawInfo {
    id: Option<String>,
    title: Option<String>,
    uploader: Option<String>,
    thumbnail: Option<String>,
    #[serde(default, deserialize_with = "de_flexible_f64")]
    duration: Option<f64>,
    webpage_url: Option<String>,
    extractor: Option<String>,
    #[serde(default)]
    formats: Vec<RawFormat>,
}

fn has_codec(c: &Option<String>) -> bool {
    match c {
        Some(v) => !v.is_empty() && v != "none",
        None => false,
    }
}

/// 纯音频流打分：(是否有码率信息, 码率 kbps, 体积字节)。
///
/// 码率优先、体积兜底。只看 filesize 的话，HLS/DASH 源普遍不给这个字段，
/// 所有候选都是 0 分，最终永远选中列表里第一个（往往是低码率音轨）。
fn audio_score(abr: Option<f64>, tbr: Option<f64>, size: Option<u64>) -> (bool, u64, u64) {
    let kbps = abr
        .or(tbr)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.round() as u64);
    (kbps.is_some(), kbps.unwrap_or(0), size.unwrap_or(0))
}

fn build_label(f: &RawFormat, has_video: bool) -> String {
    if !has_video {
        let abr = f.format_note.clone().unwrap_or_default();
        let ext = f.ext.clone().unwrap_or_default();
        return if abr.is_empty() {
            format!("{ext} 音频")
        } else {
            format!("{ext} {abr}")
        };
    }
    let res = f
        .resolution
        .clone()
        .filter(|r| r != "audio only" && !r.is_empty())
        .or_else(|| f.height.map(|h| format!("{h}p")))
        .unwrap_or_else(|| "unknown".into());
    let mut label = res;
    if let Some(fps) = f.fps {
        if fps >= 50.0 {
            label.push_str(&format!("{}", fps.round() as u32));
            label.push('f');
        }
    }
    if let Some(ext) = &f.ext {
        label.push_str(&format!(" · {ext}"));
    }
    if f.vcodec.as_deref() == Some("h264") {
        label.push_str(" · H264");
    } else if let Some(vc) = &f.vcodec {
        if vc.starts_with("avc1") {
            label.push_str(" · H264");
        } else if vc.starts_with("hev1") || vc.starts_with("hvc1") {
            label.push_str(" · H265");
        } else if vc.starts_with("av01") {
            label.push_str(" · AV1");
        }
    }
    label
}

/// 跑一次 yt-dlp -J，返回 stdout 原始字节
async fn run_probe(
    ytdlp: &std::path::Path,
    url: &str,
    settings: &Settings,
    with_cookies: bool,
    budget: Duration,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(ytdlp);
    cmd.arg("-J");
    let secret = push_common_args(&mut cmd, settings, with_cookies, url);
    secret.apply(&mut cmd);
    cmd.arg("--").arg(url);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    // 超时丢弃 future 时把子进程一起带走，别留下孤儿 yt-dlp
    cmd.kill_on_drop(true);

    let output = tokio::time::timeout(budget, run_with_secret_config(cmd, &secret))
        .await
        .map_err(|_| {
            format!(
                "解析超时（{} 秒）：站点无响应或需要人机验证",
                budget.as_secs()
            )
        })?
        .map_err(|e| format!("启动 yt-dlp 失败: {e}"))?;

    if !output.status.success() {
        let tail = summarize_err(&output.stderr);
        return Err(if tail.is_empty() {
            "yt-dlp 未返回有效信息".into()
        } else {
            tail
        });
    }
    Ok(output.stdout)
}

/// 用 yt-dlp -J 抓取元数据并构造可选格式列表。
///
/// 解析分两轮：
/// 1. 先不带 Cookie —— 覆盖绝大多数公开视频，也不会被浏览器加密问题拖累；
/// 2. 第一轮失败且用户配了 Cookie 时，再带上 Cookie 重试（登录墙/年龄限制才需要）。
///
/// 早期版本无条件带 Cookie，一旦浏览器指纹保护让 yt-dlp 读不了 Cookie 库，
/// 连公开视频都会解析失败，表现为「视频无法解析下载地址」。
pub async fn probe(url: &str, settings: &Settings) -> Result<MediaInfo, String> {
    // 与直链路径同一道字面量闸：probe_url / probe_auto 的入口只做了 http(s)
    // 字符串前缀检查，`https://[fe80::1]/`、`http://0.0.0.0/` 这类「前缀合法、
    // host 违规」的写法会漏过去，而 yt-dlp 会跟随重定向到任意目标。第一跳
    // 就拦（direct::url_target_guarded 同时拒绝 file:// 等非 http(s) scheme）。
    crate::direct::url_target_guarded(url)?;
    let ytdlp = resolve_ytdlp()?;

    // 两轮（不带/带 Cookie）共享一个总预算：旧实现各 90 秒，前端「解析」
    // 按钮最坏禁死 3 分钟且没有取消入口。第二轮保底 30 秒、上限吃剩余预算。
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    let first = run_probe(&ytdlp, url, settings, false, PROBE_TIMEOUT).await;
    let output = match first {
        Ok(o) => o,
        Err(plain_err) => {
            if has_cookie_source(settings) {
                let remain = deadline.saturating_duration_since(std::time::Instant::now());
                let second_budget = remain.max(Duration::from_secs(30));
                match run_probe(&ytdlp, url, settings, true, second_budget).await {
                    Ok(o) => o,
                    // 带上 Cookie 还是不行：把两轮的错误都给出来，
                    // 否则用户只看到 Cookie 的错误，会误以为是 Cookie 的问题
                    Err(cookie_err) => {
                        return Err(format!(
                            "解析失败（不带 Cookie）：\n{plain_err}\n\n解析失败（带 Cookie）：\n{cookie_err}"
                        ))
                    }
                }
            } else {
                return Err(format!("解析失败：\n{plain_err}"));
            }
        }
    };

    let raw: RawInfo =
        serde_json::from_slice(&output).map_err(|e| format!("解析 JSON 失败: {e}"))?;

    let mut video_formats: Vec<FormatOption> = Vec::new();
    // 打分三元组：(是否有码率信息, 码率 kbps, 体积字节)
    let mut best_audio: Option<((bool, u64, u64), String)> = None;
    let mut has_video_stream = false;

    for f in &raw.formats {
        let Some(fid) = f.format_id.clone().filter(|s| !s.is_empty()) else {
            continue;
        };
        let hv = has_codec(&f.vcodec);
        let ha = has_codec(&f.acodec);
        if hv {
            has_video_stream = true;
        }

        let size = f.filesize.or(f.filesize_approx);

        if hv {
            // 跳过纯图片/无高度的可疑项
            if f.height.is_none() && f.resolution.is_none() {
                continue;
            }
            video_formats.push(FormatOption {
                format_id: fid,
                label: build_label(f, true),
                ext: f.ext.clone().unwrap_or_default(),
                resolution: f
                    .resolution
                    .clone()
                    .or_else(|| f.height.map(|h| format!("{h}p")))
                    .unwrap_or_default(),
                // 优先用 yt-dlp 直接给的 height，缺失时才从字符串兜底解析
                // （宽松反序列化按 u64 收，此处收窄到界面用的 u32）
                height: f
                    .height
                    .map(|h| u32::try_from(h).unwrap_or(0))
                    .unwrap_or_else(|| parse_height(f.resolution.as_deref().unwrap_or(""))),
                filesize: size,
                has_video: true,
                has_audio: ha,
                fps: f.fps,
                recommended: false,
            });
        } else if ha {
            // 记住质量最好的纯音频流，供合并用。码率优先，体积兜底。
            let score = audio_score(f.abr, f.tbr, size);
            if best_audio
                .as_ref()
                .map(|(s, _)| score > *s)
                .unwrap_or(true)
            {
                best_audio = Some((score, fid));
            }
        }
    }

    // 排序策略：分辨率高度降序 → 编码兼容性（H264 > H265 > AV1 > 其他）→ 体积降序
    // 这样同分辨率下默认首选兼容性最好的 H.264，用户仍可按体积挑 H.265/AV1。
    let codec_rank = |label: &str| -> u8 {
        if label.contains("H264") {
            0
        } else if label.contains("H265") {
            1
        } else if label.contains("AV1") {
            2
        } else {
            3
        }
    };
    video_formats.sort_by(|a, b| {
        b.height
            .cmp(&a.height)
            .then(codec_rank(&a.label).cmp(&codec_rank(&b.label)))
            .then(b.filesize.unwrap_or(0).cmp(&a.filesize.unwrap_or(0)))
    });
    video_formats.dedup_by(|a, b| a.format_id == b.format_id);

    // 标记推荐项：最高分辨率下第一个 H.264；没有 H.264 就取排在最前的那个
    let top_height = video_formats.first().map(|f| f.height).unwrap_or(0);
    let pick = video_formats
        .iter()
        .position(|f| f.height == top_height && f.label.contains("H264"))
        .unwrap_or(0);
    if let Some(f) = video_formats.get_mut(pick) {
        f.recommended = true;
    }

    if video_formats.is_empty() {
        return Err("该链接未解析到可下载的视频格式（可能需要登录 Cookie，或该站点不受支持）。".into());
    }

    let id = raw.id.unwrap_or_else(|| "unknown".into());
    let title = raw
        .title
        .unwrap_or_else(|| format!("video_{id}"));

    Ok(MediaInfo {
        id,
        title,
        uploader: raw.uploader,
        thumbnail: raw.thumbnail,
        duration: raw.duration,
        webpage_url: raw.webpage_url.unwrap_or_else(|| url.to_string()),
        extractor: raw.extractor.unwrap_or_else(|| "generic".into()),
        formats: video_formats,
        best_audio_format: best_audio.map(|(_, f)| f),
        has_video_stream,
    })
}

/// 播放列表里的一个条目（扁平解析的结果，不含清晰度列表）。
#[derive(Debug, Clone, Serialize)]
pub struct PlaylistEntry {
    /// 序号（从 1 开始，按 yt-dlp 给出的顺序）
    pub index: usize,
    pub url: String,
    pub title: String,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
}

/// 播放列表解析结果。
#[derive(Debug, Clone, Serialize)]
pub struct PlaylistInfo {
    pub id: String,
    pub title: String,
    pub uploader: Option<String>,
    pub count: usize,
    pub entries: Vec<PlaylistEntry>,
}

/// 批量解析的上限。几百条的合集是常态，但十万条会让前端列表与
/// 入队循环都变得不可用；超出部分截断并如实告知。
pub const MAX_PLAYLIST_ENTRIES: usize = 500;

/// 用 `yt-dlp -J --flat-playlist` 解析播放列表/合集。
///
/// 扁平模式只拿元数据（标题、时长、条目地址），不发 N 次完整解析——一个
/// 200 条的视频合集完整解析要几十分钟，扁平解析几秒。代价是条目没有
/// 清晰度列表，入队时固定用 `best`（yt-dlp 自己会挑最好的）。
///
/// 不是列表的链接返回 Err：调用方（`probe_auto`/命令层）据此回落到单条解析。
pub async fn probe_playlist(url: &str, settings: &Settings) -> Result<PlaylistInfo, String> {
    crate::direct::url_target_guarded(url)?;
    let ytdlp = resolve_ytdlp()?;

    // 先不带 Cookie，失败且配置了 Cookie 源时再带（与 probe 同一策略）
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    let first = run_playlist_probe(&ytdlp, url, settings, false, PROBE_TIMEOUT).await;
    let output = match first {
        Ok(o) => o,
        Err(plain_err) => {
            if has_cookie_source(settings) {
                let remain = deadline.saturating_duration_since(std::time::Instant::now());
                let second_budget = remain.max(Duration::from_secs(30));
                match run_playlist_probe(&ytdlp, url, settings, true, second_budget).await {
                    Ok(o) => o,
                    Err(cookie_err) => {
                        return Err(format!(
                            "播放列表解析失败（不带 Cookie）：\n{plain_err}\n\n播放列表解析失败（带 Cookie）：\n{cookie_err}"
                        ))
                    }
                }
            } else {
                return Err(format!("播放列表解析失败：\n{plain_err}"));
            }
        }
    };

    let raw: serde_json::Value =
        serde_json::from_slice(&output).map_err(|e| format!("解析 JSON 失败: {e}"))?;
    parse_playlist_json(&raw)
}

/// 纯函数：从 `-J --flat-playlist` 的 JSON 里构造 PlaylistInfo。
fn parse_playlist_json(raw: &serde_json::Value) -> Result<PlaylistInfo, String> {
    let entries_val = raw.get("entries").and_then(|x| x.as_array());
    let Some(entries_val) = entries_val.filter(|a| !a.is_empty()) else {
        return Err("这不是播放列表（或列表为空）".into());
    };

    let title = raw
        .get("title")
        .and_then(|x| x.as_str())
        .unwrap_or("播放列表")
        .to_string();
    let id = raw
        .get("id")
        .and_then(|x| x.as_str())
        .unwrap_or("playlist")
        .to_string();
    let uploader = raw
        .get("uploader")
        .or_else(|| raw.get("channel"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let mut entries = Vec::new();
    for (i, e) in entries_val.iter().enumerate() {
        if entries.len() >= MAX_PLAYLIST_ENTRIES {
            break;
        }
        // 条目可能因为私享/被删而缺 url：跳过而不是让整份解析失败
        let Some(url) = entry_url(e) else { continue };
        let title = e
            .get("title")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("条目 {}", i + 1));
        let duration = e.get("duration").and_then(|x| {
            x.as_f64()
                .or_else(|| x.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        });
        let thumbnail = e
            .get("thumbnails")
            .and_then(|x| x.as_array())
            .and_then(|a| a.last())
            .and_then(|t| t.get("url"))
            .and_then(|x| x.as_str())
            .or_else(|| e.get("thumbnail").and_then(|x| x.as_str()))
            .map(|s| s.to_string());
        entries.push(PlaylistEntry {
            index: entries.len() + 1,
            url,
            title,
            duration,
            thumbnail,
        });
    }
    if entries.is_empty() {
        return Err("播放列表里没有可下载的条目（可能需要登录或已下架）".into());
    }
    Ok(PlaylistInfo {
        id,
        title,
        uploader,
        count: entries.len(),
        entries,
    })
}

/// 取一个条目的可下载地址。扁平条目里有 `url`（可能是完整地址或纯 id）、
/// 或 `webpage_url`；`ie_key` 不为空时 `url` 可能只是 id，需要自己拼。
fn entry_url(e: &serde_json::Value) -> Option<String> {
    if let Some(u) = e.get("webpage_url").and_then(|x| x.as_str()) {
        if u.starts_with("http://") || u.starts_with("https://") {
            return Some(u.to_string());
        }
    }
    let raw = e.get("url").and_then(|x| x.as_str())?;
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Some(raw.to_string());
    }
    // YouTube 的扁平条目给的是 11 位视频 id
    if !raw.is_empty()
        && raw.len() <= 32
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Some(format!("https://www.youtube.com/watch?v={raw}"));
    }
    None
}

async fn run_playlist_probe(
    ytdlp: &std::path::Path,
    url: &str,
    settings: &Settings,
    with_cookies: bool,
    budget: Duration,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(ytdlp);
    cmd.arg("-J").arg("--flat-playlist");
    let secret = push_common_args_opt(&mut cmd, settings, with_cookies, url, false);
    secret.apply(&mut cmd);
    cmd.arg("--").arg(url);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.kill_on_drop(true);

    let output = tokio::time::timeout(budget, run_with_secret_config(cmd, &secret))
        .await
        .map_err(|_| {
            format!(
                "播放列表解析超时（{} 秒）：条目过多或站点无响应",
                budget.as_secs()
            )
        })?
        .map_err(|e| format!("启动 yt-dlp 失败: {e}"))?;
    if !output.status.success() {
        let tail = summarize_err(&output.stderr);
        return Err(if tail.is_empty() {
            "yt-dlp 未返回有效信息".into()
        } else {
            tail
        });
    }
    Ok(output.stdout)
}

/// 从 `resolution` 字符串里取高度，仅作为 `height` 字段缺失时的兜底。///
/// yt-dlp 对视频格式给的是 `"1920x1080"`（WxH），不是 `"1080p"`。
/// 早期实现只 `trim_end_matches('p')` 再 parse，对 `"1920x1080"` 恒返回 0，
/// 导致分辨率排序和「推荐」选项全部失效。
fn parse_height(res: &str) -> u32 {
    let core = res.split_once('x').map(|(_, h)| h).unwrap_or(res);
    let digits: String = core.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P2-3：probe 入口的字面量闸。拒绝发生在 resolve_ytdlp 之前——
    /// 元数据地址/非 http(s) scheme 不该把请求交给 yt-dlp，更不该等它跑完。
    #[test]
    fn probe_rejects_unsafe_targets_before_spawning_ytdlp() {
        let settings = Settings::default();
        // 云元数据地址：直接拒绝，错误来自 url_target_guarded 而不是 yt-dlp
        let err = tokio_test_block_on(probe("http://169.254.169.254/latest/meta-data/", &settings))
            .unwrap_err();
        assert!(err.contains("链路本地/保留地址"), "实际错误: {err}");
        // file:// 同拒（直接闸的 scheme 检查）
        let err = tokio_test_block_on(probe("file:///C:/Windows/win.ini", &settings)).unwrap_err();
        assert!(err.contains("协议不支持"), "实际错误: {err}");
        // 合法 http URL 会走到 resolve_ytdlp：CI/测试环境不保证有 yt-dlp，
        // 错误必须是「未找到 yt-dlp」而不是 panic 或闸门拒绝
        let err = tokio_test_block_on(probe("https://example.com/v", &settings)).unwrap_err();
        assert!(err.contains("yt-dlp"), "实际错误: {err}");
    }

    fn tokio_test_block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    #[test]
    fn playlist_json_parses_entries() {
        let v = serde_json::json!({
            "_type": "playlist",
            "id": "PL123",
            "title": "我的合集",
            "uploader": "某人",
            "entries": [
                { "id": "abc12345678", "url": "abc12345678", "title": "第一集", "duration": 61.5,
                  "thumbnails": [{ "url": "https://t/1.jpg" }, { "url": "https://t/2.jpg" }] },
                { "id": "def12345678", "webpage_url": "https://www.youtube.com/watch?v=def12345678",
                  "title": "第二集", "duration": "120" },
                // 缺 url 的条目（私享/已删）必须跳过而不是整份失败
                { "id": "gone", "title": "私有视频" },
                { "url": "https://example.com/direct.mp4" }
            ]
        });
        let p = parse_playlist_json(&v).expect("合法播放列表必须解析成功");
        assert_eq!(p.title, "我的合集");
        assert_eq!(p.uploader.as_deref(), Some("某人"));
        assert_eq!(p.count, 3, "缺 url 的条目跳过");
        assert_eq!(p.entries[0].url, "https://www.youtube.com/watch?v=abc12345678");
        assert_eq!(p.entries[0].thumbnail.as_deref(), Some("https://t/2.jpg"));
        assert_eq!(p.entries[1].url, "https://www.youtube.com/watch?v=def12345678");
        assert_eq!(p.entries[1].duration, Some(120.0));
        // 无标题条目用序号兜底
        assert_eq!(p.entries[2].title, "条目 4");
        // 序号连续
        assert_eq!(
            p.entries.iter().map(|e| e.index).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn playlist_json_rejects_non_playlist_shapes() {
        // 单条视频的 -J 输出没有 entries
        let single = serde_json::json!({ "id": "x", "title": "单条" });
        assert!(parse_playlist_json(&single).is_err());
        // 空列表
        assert!(parse_playlist_json(&serde_json::json!({ "entries": [] })).is_err());
        // 条目全都没有可用地址
        let dead = serde_json::json!({ "entries": [{ "title": "a" }, { "title": "b" }] });
        assert!(parse_playlist_json(&dead).is_err());
        // 条目超过上限时截断而不是无限膨胀
        let many: Vec<serde_json::Value> = (0..(MAX_PLAYLIST_ENTRIES + 80))
            .map(|i| serde_json::json!({ "url": format!("https://e.com/{i}"), "title": format!("t{i}") }))
            .collect();
        let big = serde_json::json!({ "entries": many });
        let p = parse_playlist_json(&big).unwrap();
        assert_eq!(p.count, MAX_PLAYLIST_ENTRIES);
    }

    #[test]
    fn playlist_probe_rejects_unsafe_targets_before_spawning() {
        // 与 probe 同一道闸：云元数据地址不得交给 yt-dlp
        let err = tokio_test_block_on(probe_playlist(
            "http://169.254.169.254/latest/meta-data/",
            &Settings::default(),
        ))
        .unwrap_err();
        assert!(err.contains("链路本地/保留地址"), "实际错误: {err}");
    }

    #[test]
    fn no_playlist_flag_is_optional() {
        // 单条路径仍要 --no-playlist；播放列表解析必须放开它
        let s = Settings::default();
        let mut one = Command::new("yt-dlp");
        push_common_args(&mut one, &s, false, "https://e.com/v");
        let args: Vec<String> = one
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(args.iter().any(|a| a == "--no-playlist"));

        let mut pl = Command::new("yt-dlp");
        push_common_args_opt(&mut pl, &s, false, "https://e.com/playlist", false);
        let args: Vec<String> = pl
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(!args.iter().any(|a| a == "--no-playlist"));
    }

    #[test]
    fn parse_height_handles_wxh_and_p_suffix() {
        // yt-dlp 对视频格式给的是 WxH，不是 1080p——这是排序失效的根因
        assert_eq!(parse_height("1920x1080"), 1080);
        assert_eq!(parse_height("1280x720"), 720);
        assert_eq!(parse_height("3840x2160"), 2160);
        // 兼容 p 后缀与帧率后缀
        assert_eq!(parse_height("1080p"), 1080);
        assert_eq!(parse_height("1080p60"), 1080);
        // 非法输入不能 panic
        assert_eq!(parse_height("audio only"), 0);
        assert_eq!(parse_height(""), 0);
    }

    #[test]
    fn audio_score_prefers_bitrate_over_size() {
        // HLS 源：都没有 filesize，只有码率。高码率必须胜出。
        let hi = audio_score(Some(128.0), None, None);
        let lo = audio_score(Some(64.0), None, None);
        assert!(hi > lo);

        // 有码率的总是胜过只有体积的（哪怕体积看起来很大）
        let br = audio_score(Some(48.0), None, None);
        let size_only = audio_score(None, None, Some(50 * 1024 * 1024));
        assert!(br > size_only);

        // abr 缺失时退回 tbr
        assert_eq!(audio_score(None, Some(160.0), None), (true, 160, 0));

        // 两者都没有才按体积比
        let big = audio_score(None, None, Some(10_000));
        let small = audio_score(None, None, Some(1_000));
        assert!(big > small);

        // 非法值不能当成有效码率
        assert_eq!(audio_score(Some(f64::NAN), None, None), (false, 0, 0));
        assert_eq!(audio_score(Some(-1.0), None, None), (false, 0, 0));
    }

    #[test]
    fn custom_headers_map_to_ytdlp_flags() {
        let settings = Settings {
            header_presets: vec![crate::settings::HeaderPreset {
                name: "site".into(),
                host: "example.com".into(),
                headers: vec![
                    crate::settings::HeaderKV {
                        name: "Referer".into(),
                        value: "https://example.com/".into(),
                    },
                    crate::settings::HeaderKV {
                        name: "User-Agent".into(),
                        value: "UA/1".into(),
                    },
                    crate::settings::HeaderKV {
                        name: "X-Api-Key".into(),
                        value: "k".into(),
                    },
                    // 由下载器管理的头必须被过滤
                    crate::settings::HeaderKV {
                        name: "Host".into(),
                        value: "evil.example".into(),
                    },
                ],
            }],
            ..Settings::default()
        };
        let mut cmd = Command::new("yt-dlp");
        let cfg = push_common_args(&mut cmd, &settings, false, "https://www.example.com/v");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let value_after = |flag: &str| {
            let i = args
                .iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("缺少 {flag}"));
            args[i + 1].clone()
        };
        assert_eq!(value_after("--referer"), "https://example.com/");
        assert_eq!(value_after("--user-agent"), "UA/1");
        // 自定义头走 stdin 配置，不出现在命令行
        assert!(cfg.text().contains("--add-headers \"X-Api-Key:k\""), "{}", cfg.text());
        assert!(!args.iter().any(|a| a.contains("X-Api-Key")), "机密头不得出现在命令行: {args:?}");
        assert!(!cfg.text().contains("Host:evil.example"));
        assert!(!args.iter().any(|a| a.contains("Host:evil.example")));
        cfg.apply(&mut cmd);
        assert!(cmd.as_std().get_args().any(|a| a == "--config"));

        // 作用域外的 host 不应带任何自定义头（机密配置因此为空，连 --config 都不加）
        let mut other = Command::new("yt-dlp");
        let cfg = push_common_args(&mut other, &settings, false, "https://evil.test/v");
        let args: Vec<String> = other
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(!args.iter().any(|a| a == "--referer"));
        assert!(!args.iter().any(|a| a == "X-Api-Key:k"));
        assert!(cfg.is_empty());
        cfg.apply(&mut other);
        assert!(!other.as_std().get_args().any(|a| a == "--config"), "没有机密项时不加 --config");
    }

    /// (命令行参数, 机密配置文本)
    fn args_for(url: &str, token: &str) -> (Vec<String>, SecretConfig) {
        let settings = Settings {
            hf_token: token.into(),
            ..Settings::default()
        };
        let mut cmd = Command::new("yt-dlp");
        let cfg = push_common_args(&mut cmd, &settings, false, url);
        let args = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        (args, cfg)
    }

    #[test]
    fn hf_token_is_sent_as_authorization_header() {
        let (args, cfg) =
            args_for("https://huggingface.co/org/repo/resolve/main/x.bin", "hf_secret");
        // 关键回归：FIELD:VALUE，不是 HOST:Name:Value
        assert!(
            cfg.text().contains("--add-headers \"Authorization:Bearer hf_secret\""),
            "{}",
            cfg.text()
        );
        // token 不得出现在命令行上
        assert!(!args.iter().any(|a| a.contains("hf_secret")), "{args:?}");
    }

    #[test]
    fn hf_token_is_not_sent_to_lookalike_hosts() {
        // 没有 token 时当然不加
        assert!(args_for("https://huggingface.co/x", "").1.is_empty());
        // 查询串里出现域名不算
        assert!(args_for("https://evil.example/?next=huggingface.co", "hf_secret").1.is_empty());
        // 相似域名 / 后缀伪造不算
        assert!(args_for("https://huggingface.co.evil.example/x", "hf_secret").1.is_empty());
        assert!(args_for("https://nothuggingface.co/x", "hf_secret").1.is_empty());
        // 子域仍然要带上
        assert!(!args_for("https://cdn-lfs.huggingface.co/x", "hf_secret").1.is_empty());
    }

    /// 机密一律不进命令行：代理凭据、请求头里的 key、HF token 都只在 stdin 配置里。
    #[test]
    fn secrets_travel_via_stdin_not_command_line() {
        let settings = Settings {
            proxy_enabled: true,
            proxy_host: "127.0.0.1".into(),
            proxy_port: 7890,
            proxy_user: "alice".into(),
            proxy_pass: "p@ss w0rd".into(),
            hf_token: "hf_secret".into(),
            header_presets: vec![crate::settings::HeaderPreset {
                name: "site".into(),
                host: "huggingface.co".into(),
                headers: vec![crate::settings::HeaderKV {
                    name: "X-Api-Key".into(),
                    value: "key123".into(),
                }],
            }],
            ..Settings::default()
        };
        let mut cmd = Command::new("yt-dlp");
        let cfg = push_common_args(&mut cmd, &settings, false, "https://huggingface.co/o/r/resolve/main/x.bin");
        cfg.apply(&mut cmd);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let cmdline = args.join(" ");
        for secret in ["p@ss", "alice", "key123", "hf_secret", "X-Api-Key"] {
            assert!(!cmdline.contains(secret), "机密 {secret:?} 出现在命令行: {cmdline}");
        }
        // 命令行上只有「从 stdin 读配置」的指针
        let i = args.iter().position(|a| a == "--config").expect("应带 --config");
        assert_eq!(args[i + 1], "-");
        // 配置里三项齐全
        let text = cfg.text();
        assert!(text.contains("--proxy \"http://alice:p%40ss%20w0rd@127.0.0.1:7890\""), "{text}");
        assert!(text.contains("--add-headers \"X-Api-Key:key123\""), "{text}");
        assert!(text.contains("--add-headers \"Authorization:Bearer hf_secret\""), "{text}");
        // 一行一个选项
        assert_eq!(text.trim_end().lines().count(), 3);
    }

    /// 配置转义：yt-dlp 按 shlex 解析，`"` → `\"`、`\` → `\\`；换行直接拒绝。
    #[test]
    fn secret_config_quotes_like_shlex_and_rejects_newlines() {
        let mut cfg = SecretConfig::default();
        assert!(cfg.is_empty());
        assert!(cfg.push(
            "--add-headers",
            "X-A:a b \"c\" \\d #e f@g"
        ));
        assert_eq!(cfg.text(), "--add-headers \"X-A:a b \\\"c\\\" \\\\d #e f@g\"\n");
        // 行尾反斜杠也要成对
        cfg.push("--proxy", "http://u:p\\@h:1\\");
        assert!(cfg.text().ends_with("p\\\\@h:1\\\\\"\n"), "{}", cfg.text());

        // 换行 / CR / NUL：拒绝，且什么都不追加
        let before = cfg.text();
        assert!(!cfg.push("--add-headers", "X-A:1\r\nX-B:2"));
        assert!(!cfg.push("--add-headers", "X-A:1\n--some-other-option"));
        assert!(!cfg.push("--add-headers", "X-A:\0"));
        assert_eq!(cfg.text(), before);
    }
}
