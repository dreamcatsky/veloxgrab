//! 应用内更新：查 GitHub Releases → 下载安装包 → 静默安装并重启。
//!
//! ## 为什么不用 tauri-plugin-updater
//!
//! 官方 updater 要求每个 release 用 minisign 私钥签名、并在仓库里维护一份
//! 固定的 update manifest——发布流程从此多出一道「钥匙」仪式：私钥丢了就
//! 永远发不了更新，构建机也得配密码环境变量。本项目是单人维护的公开工具，
//! 收益配不上这套长期负担。
//!
//! 这里走一条更直的路：GitHub Releases API 本来就是 HTTPS + JSON，
//! 下载源限定 `github.com` / `objects.githubusercontent.com` /
//! `release-assets.githubusercontent.com` 这几个官方域——能拿到安装包
//! 的信任边界和人在网页上手动点下载是同一个。安装复用 NSIS 的 `/S`
//! 静默模式，装完自动重启，用户视角就是「点一下升级，等它重开」。
//!
//! ## 安装包完整性
//!
//! 下载完成后会拿 GitHub release 元数据里的 `digest`（`sha256:…`）逐字节
//! 校验安装包，不一致就删掉文件并报错。它挡的是**传输损坏**：代理返回了
//! 一张错误页却给了 200、CDN 边缘节点给了半个文件、连接中途断了但
//! `Content-Length` 恰好缺失。它挡不住「GitHub 账号被攻破后发一个新版本」
//! ——摘要和下载地址来自同一个 JSON，能篡改一个就能篡改另一个。发布者身份
//! 只能靠 Authenticode 签名，本仓库目前没有证书，所以这条边界如实写在这里，
//! 不假装摘要提供了它没有的保证。
//!
//! ## 安装时序上唯一的坑
//!
//! NSIS 覆盖不了正在运行的 exe（文件锁）。所以不能「启动安装程序然后退出」
//! 就完事——安装器可能在进程死透之前就去写文件，静默模式下失败得无声无息。
//! 用 `cmd /C` 串一个 2 秒延迟（ping 当计时器，比 `timeout` 在无控制台时
//! 稳）：等旧进程彻底退出 → 安装（/wait）→ 重新拉起新版本。

use std::io::Write;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::Emitter;

use crate::commands::AppState;
use crate::settings::load_settings;

/// 更新源。换仓库名时只需要改这一处。
pub const REPO: &str = "dreamcatsky/veloxgrab";
pub(crate) const API_LATEST: &str = "https://api.github.com/repos/dreamcatsky/veloxgrab/releases/latest";

/// 唯一允许的安装包下载前缀：**本仓库**的 release 资产路径。
///
/// 只校验 `https://github.com/` 是不够的：任何 GitHub 仓库都能挂一个
/// `setup.exe`，`update_now` 是公开命令面，伪造一次调用就能让我们下载并执行
/// 别人的可执行文件。CDN 域（objects.githubusercontent.com 等）也不能放行——
/// 它们承载所有仓库的资产，URL 里没有任何仓库信息。GitHub 的
/// `browser_download_url` 本身是 github.com 路径，重定向到 CDN 由 reqwest
/// 在内部跟随，初始 URL 校验已经足够。
pub(crate) const RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/dreamcatsky/veloxgrab/releases/download/";

/// 只接受本仓库 release 资产地址。前端传什么都拦不住这条校验。
fn is_trusted_download(url: &str) -> bool {
    url.starts_with(RELEASE_DOWNLOAD_PREFIX)
        && url.len() > RELEASE_DOWNLOAD_PREFIX.len()
        // 前缀之后不能又是 scheme/凭据之类的东西（防御性，正常 URL 不会命中）
        && !url[RELEASE_DOWNLOAD_PREFIX.len()..].contains("://")
}

/// `sha256:<64 位十六进制>` → 32 字节。算法名不区分大小写；长度、字符集
/// 或算法不对一律 `None`（宁可退回 Content-Length 校验，也不猜）。
fn parse_digest(s: &str) -> Option<[u8; 32]> {
    let (algo, hex) = s.split_once(':')?;
    if !algo.eq_ignore_ascii_case("sha256") || hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 从 release JSON 里找出**这个 URL 对应资产**的 sha256 摘要。
///
/// 必须按 URL 匹配而不是「取第一个 digest」：同一个 release 里还有
/// `.msi`、`source.zip` 等资产，拿错摘要会永远校验失败。
/// 2025 年前的旧 release 没有 `digest` 字段（值为 null），返回 `None`。
pub(crate) fn asset_digest_for(v: &serde_json::Value, url: &str) -> Option<[u8; 32]> {
    let assets = v.get("assets")?.as_array()?;
    assets.iter().find_map(|a| {
        let candidate = a.get("browser_download_url").and_then(|x| x.as_str())?;
        if candidate != url {
            return None;
        }
        a.get("digest").and_then(|x| x.as_str()).and_then(parse_digest)
    })
}

#[derive(Serialize)]
pub struct UpdateInfo {
    /// 有比当前新的版本
    pub available: bool,
    pub current: String,
    pub latest: String,
    pub notes: String,
    pub release_url: String,
    pub download_url: String,
    pub asset_size: u64,
    /// 所选资产的发布摘要（`sha256:<64位十六进制>`，GitHub digest 字段原样）。
    ///
    /// check_update 已经拿到完整 release JSON——摘要在这里带上，update_now
    /// 就不必再打一次 GitHub API（匿名限流 60 次/小时/IP，与启动检查共享；
    /// 旧实现「限流取不到 → 跳过校验静默装」对可执行文件不可接受）。
    pub digest: Option<String>,
    /// 检查失败的原因（网络、限流等）。前端据此决定静默还是报错。
    pub error: Option<String>,
    /// 增量补丁（当前安装版本 → latest 的 veloxgrab.exe hdiff 补丁）。
    /// 四个字段齐全才可用：缺任一项前端回退全量安装包。
    /// 全量 21MB 的安装包，补丁通常只有几 MB——95% 的更新流量省在这。
    pub patch_url: Option<String>,
    pub patch_digest: Option<String>,
    /// 补丁应用后 veloxgrab.exe 应有的 SHA-256（裸 exe 资产的发布摘要）。
    /// 结果逐字节校验是补丁路径的安全底座：摘要拿不到就不提供补丁。
    pub patch_target_digest: Option<String>,
    pub patch_size: u64,
}

/// 增量补丁的两个资产名：补丁本体 + 补丁产物的**裸 exe**（发布摘要来源）。
/// 命名即契约：`patch-veloxgrab-<当前版本>-to-<目标版本>.hdiff` 与
/// `veloxgrab-<目标版本>.exe`，由 scripts/make-patch.mjs 生成并上传。
pub(crate) fn patch_asset_names(current: &str, latest: &str) -> (String, String) {
    (
        format!("patch-veloxgrab-{current}-to-{latest}.hdiff"),
        format!("veloxgrab-{latest}.exe"),
    )
}

/// "1.2.3" / "v1.2.3" / "1.2" → [1,2,3]；解析不了返回 None。
pub fn parse_ver(s: &str) -> Option<[u64; 3]> {
    let t = s.trim().trim_start_matches('v');
    let mut it = t.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = match it.next() {
        Some(x) => x.parse().ok()?,
        None => 0,
    };
    // 预发布/构建后缀（"3-beta1"、"3+build7"）截掉再解析
    let patch_raw = it.next().unwrap_or("0");
    let patch = patch_raw.split(['-', '+']).next()?.parse().ok()?;
    Some([major, minor, patch])
}

/// latest 严格大于 current 才算有更新。解析不动的版本串一律当「没有更新」。
pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_ver(current), parse_ver(latest)) {
        (Some(a), Some(b)) => b > a,
        _ => false,
    }
}

/// 从 GitHub releases/latest 的 JSON 组装 UpdateInfo。
/// 纯函数，单独拿出来是为了能带着真实响应样例跑测试。
pub fn parse_release(v: &serde_json::Value, current: &str) -> UpdateInfo {
    // tag 常见写法是 "v1.2.0"，前端展示时统一自己加 v，这里先剥掉，
    // 否则拼出来是 "vv1.2.0"（E2E 测试抓到过）。
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim_start_matches('v')
        .to_string();
    let notes = v.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let release_url = v.get("html_url").and_then(|x| x.as_str()).unwrap_or("").to_string();

    // 资产里挑 x64 安装包：名字必须带 setup.exe，优先带 x64 的那个
    let mut chosen: Option<(String, u64, String, Option<String>)> = None;
    if let Some(assets) = v.get("assets").and_then(|x| x.as_array()) {
        for a in assets {
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let url = a.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("");
            let size = a.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
            let digest = a
                .get("digest")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string());
            if !name.to_ascii_lowercase().ends_with("setup.exe")
                || url.is_empty()
                || !is_trusted_download(url)
            {
                continue;
            }
            let better = chosen.as_ref().map_or(true, |(_, _, c, _)| {
                name.to_ascii_lowercase().contains("x64") && !c.to_ascii_lowercase().contains("x64")
            });
            if better {
                chosen = Some((url.to_string(), size, name.to_string(), digest));
            }
        }
    }

    let (download_url, asset_size, digest) = match chosen {
        Some((u, s, _, d)) => (u, s, d),
        None => (String::new(), 0, None),
    };

    // 增量补丁：当前版本 → latest 的 veloxgrab.exe。补丁与目标裸 exe 两个
    // 资产都在、且**都带发布摘要**才提供——补丁摘要保证运输完整，目标摘
    // 要保证「应用补丁后的 exe」逐字节可信；缺任何一个就回退全量安装包。
    let mut patch_url: Option<String> = None;
    let mut patch_digest: Option<String> = None;
    let mut patch_target_digest: Option<String> = None;
    let mut patch_size: u64 = 0;
    if is_newer(current, &tag) {
        if let Some(assets) = v.get("assets").and_then(|x| x.as_array()) {
            let (patch_name, exe_name) = patch_asset_names(current, &tag);
            let mut fp: Option<(String, Option<String>, u64)> = None;
            let mut ft: Option<Option<String>> = None;
            for a in assets {
                let name = a
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let url = a.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("");
                if url.is_empty() || !is_trusted_download(url) {
                    continue;
                }
                if name == patch_name.to_ascii_lowercase() {
                    fp = Some((
                        url.to_string(),
                        a.get("digest").and_then(|x| x.as_str()).map(|s| s.to_string()),
                        a.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
                    ));
                } else if name == exe_name.to_ascii_lowercase() {
                    ft = Some(a.get("digest").and_then(|x| x.as_str()).map(|s| s.to_string()));
                }
            }
            if let (Some((url, Some(d), size)), Some(Some(td))) = (fp, ft) {
                patch_url = Some(url);
                patch_digest = Some(d);
                patch_target_digest = Some(td);
                patch_size = size;
            }
        }
    }

    UpdateInfo {
        available: is_newer(current, &tag) && !download_url.is_empty(),
        current: current.to_string(),
        latest: tag.to_string(),
        notes,
        release_url,
        download_url,
        asset_size,
        digest,
        error: None,
        patch_url,
        patch_digest,
        patch_target_digest,
        patch_size,
    }
}

fn failed(current: &str, msg: String) -> UpdateInfo {
    UpdateInfo {
        available: false,
        current: current.to_string(),
        latest: String::new(),
        notes: String::new(),
        release_url: String::new(),
        download_url: String::new(),
        asset_size: 0,
        digest: None,
        error: Some(msg),
        patch_url: None,
        patch_digest: None,
        patch_target_digest: None,
        patch_size: 0,
    }
}

/// 带代理与 UA 的客户端构造。检查用总超时（小 JSON），下载用空闲超时（大文件）。
fn build_client(proxy: Option<&str>, total_timeout: Option<Duration>) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .user_agent(concat!("VeloxGrab/", env!("CARGO_PKG_VERSION")))
        // 空闲读超时：对端建连后停滞（不发数据）时，reqwest 默认会永久挂起，
        // 进度事件停发、前端无取消入口。60 秒收不到任何字节按死链处理。
        // 对 15s 总超时的检查路径无影响（更紧的那条先到）。
        .read_timeout(Duration::from_secs(60));
    if let Some(t) = total_timeout {
        b = b.timeout(t);
    }
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(p).map_err(|e| format!("代理配置无效: {e}"))?);
    }
    b.build().map_err(|e| e.to_string())
}

/// 拉取 releases/latest 并组装 UpdateInfo。失败信息塞 `error` 字段而不是 Err：
/// 启动静默检查与手动检查共用这条路径，前者失败不该弹任何东西。
pub(crate) async fn fetch_latest(proxy: Option<&str>, current: &str) -> UpdateInfo {
    let client = match build_client(proxy, Some(Duration::from_secs(15))) {
        Ok(c) => c,
        Err(e) => return failed(current, e),
    };
    let resp = match client
        .get(API_LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return failed(current, format!("无法连接 GitHub：{e}")),
    };
    let status = resp.status();
    if !status.is_success() {
        // 未认证 API 限流（60 次/小时/IP）是这里最常见的软失败
        let msg = if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            "GitHub API 请求过于频繁，稍后再试".to_string()
        } else {
            format!("GitHub 返回 {status}")
        };
        return failed(current, msg);
    }
    match resp.json().await {
        Ok(v) => parse_release(&v, current),
        Err(e) => failed(current, format!("解析版本信息失败：{e}")),
    }
}

/// 取本仓库最新 release 里某个资产的内容摘要。
///
/// 任何一步失败都返回 `None` 让调用方放行下载：GitHub API 有 60 次/小时的
/// 匿名限流，把「拿不到摘要」当成「更新失败」会让用户卡在旧版本上。
/// 这条降级是有意的——摘要只防传输损坏，不是身份凭证。
#[cfg(windows)]
async fn fetch_asset_digest(proxy: Option<&str>, url: &str) -> Option<[u8; 32]> {
    let client = build_client(proxy, Some(Duration::from_secs(15))).ok()?;
    let resp = client
        .get(API_LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    asset_digest_for(&v, url)
}

/// 流式计算文件的 SHA-256，走系统 BCrypt（`windows-sys` 已经在用，不新增依赖）。
/// hash 模块提供实现（engine 的下载校验共用），这里保留转发别名——
/// 本文件内的调用点沿用原名，可读性不受影响。
#[cfg(windows)]
fn sha256_file(path: &std::path::Path) -> Result<[u8; 32], String> {
    crate::hash::sha256_file(path)
}


/// 校验下载到的安装包；不一致时删掉文件——半成品留在临时目录里，
/// 下次「更新」会先删再下，但如果用户手动去双击它就成了执行未知文件。
#[cfg(windows)]
fn verify_downloaded(path: &std::path::Path, expected: [u8; 32]) -> Result<(), String> {
    let got = sha256_file(path)?;
    if got == expected {
        return Ok(());
    }
    let _ = std::fs::remove_file(path);
    Err(format!(
        "安装包校验失败：摘要 {} 与发布信息不符，已删除。请重试，或到 GitHub Releases 手动下载",
        got.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// 检查是否有新版本。代理设置照用——GitHub 直连不畅时，用户挂了代理就该走代理。
#[tauri::command]
pub async fn check_update(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<UpdateInfo, String> {
    let current = app.package_info().version.to_string();
    let proxy = load_settings(&state).proxy_url();
    Ok(fetch_latest(proxy.as_deref(), &current).await)
}

#[derive(Clone, Serialize)]
struct Prog {
    downloaded: u64,
    total: u64,
    done: bool,
    error: Option<String>,
}

/// 下载新版本并静默安装，成功后本进程退出、装完自动重启。
///
/// 前端只会在 check_update 给出 available=true 后带着那个 download_url 调用，
/// 但这里仍然独立校验主机——命令面是公共入口，不能指望调用方守规矩。
///
/// `digest` 是 check_update 从 release JSON 里带出来的发布摘要
/// （`sha256:<hex>`）。前端传了就不再打第二次 GitHub API（限流面减半）；
/// 没传则兜底拉一次，仍拿不到时：Content-Length 严格核对通过才放行，且
/// emit `update-unverified` 明示用户「本次未做摘要校验」——长度缺失直接
/// 拒绝安装。零校验静默安装可执行文件，旧实现里这条降级是静默的。
/// 更新是否正在下载/安装：防并发重入。
///
/// 两次并发 update_now 共用 `temp_dir/veloxgrab-update/VeloxGrab-setup.exe`
/// 固定路径：交错 File::create（truncate）会互相踩踏写入，最坏情况对混合
/// 字节算哈希——防重入把这类时序问题整个关掉。
static UPDATE_IN_PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct UpdateGuard;

impl Drop for UpdateGuard {
    fn drop(&mut self) {
        UPDATE_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tauri::command]
pub async fn update_now(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    url: String,
    digest: Option<String>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    if UPDATE_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("一次更新正在进行中，请等它完成".into());
    }
    // 任何退出路径（含 ?）都复位标志
    let _guard = UpdateGuard;

    if !is_trusted_download(&url) {
        return Err("下载地址不在信任清单内".into());
    }

    let proxy = load_settings(&state).proxy_url();
    // 下载不设总超时（大文件 + 慢网），只依赖系统 TCP 超时
    let client = build_client(proxy.as_deref(), None)?;

    let dir = std::env::temp_dir().join("veloxgrab-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let tmp = dir.join("VeloxGrab-setup.exe");

    // 摘要来源优先级：前端透传（check_update 已拿到的）> 本地兜底拉一次。
    // 两者都拿不到不是「放行」而是「降级」，见下载完成后的分支。
    #[cfg(windows)]
    let expected_digest: Option<[u8; 32]> = match digest.as_deref().and_then(parse_digest) {
        Some(d) => Some(d),
        None => fetch_asset_digest(proxy.as_deref(), &url).await,
    };
    #[cfg(not(windows))]
    let _ = digest;

    // 清掉上次中断留下的半成品，避免续到坏文件上
    let _ = std::fs::remove_file(&tmp);

    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("下载失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载失败：HTTP {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(&tmp).map_err(|e| format!("写入临时文件失败: {e}"))?;

    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("下载中断：{e}"))?;
        file.write_all(&bytes).map_err(|e| format!("写入失败: {e}"))?;
        downloaded += bytes.len() as u64;
        // 200ms 节流：进度事件给状态条用，不需要每个 chunk 都发
        if last_emit.elapsed() >= Duration::from_millis(200) {
            last_emit = Instant::now();
            let _ = app.emit("update-progress", Prog { downloaded, total, done: false, error: None });
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    if total > 0 && downloaded != total {
        return Err(format!("下载不完整（{downloaded}/{total} 字节）"));
    }

    // Content-Length 只能证明「长度对」，证明不了「内容对」：代理返回错误页、
    // CDN 半截文件、连接中断都可能长度恰好一致或没有 Length。有摘要就逐字节校验；
    // 摘要拿不到时，长度核对通过才允许降级放行，且必须明示用户「本次未校验」，
    // 长度都没有（Content-Length 缺失）直接拒绝安装——半截/被调包的安装包
    // 不能在零校验下被执行。
    #[cfg(windows)]
    match expected_digest {
        Some(expected) => verify_downloaded(&tmp, expected)?,
        None if total == 0 => {
            let _ = std::fs::remove_file(&tmp);
            return Err(
                "无法校验安装包完整性（拿不到发布摘要，服务器也未声明长度），已取消更新。\
                 请到 GitHub Releases 手动下载。"
                    .into(),
            );
        }
        None => {
            // 走到这里说明 downloaded == total 已核对过。降级放行但要可见。
            let _ = app.emit("update-unverified", ());
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        // 安装链写成 .bat 落盘再执行，而不是把命令内联传给 cmd：
        // Rust 的 argv 转义用 \"，cmd 却按 "" 配对——内联引号过两道
        // 不同规则的解析器必乱（E2E 实测：同一条链手工执行正常、
        // 经 Rust spawn 后连日志重定向都没生效）。bat 文件内容由
        // Rust 直接写盘，命令行上只剩一个路径 token，没有跨语言转义。
        //
        // 延迟 5 秒等本进程退出：退出清理（杀下载子进程，上限 2 秒）+ 进程
        // 死透需要时间，NSIS 覆盖运行中的 exe 会静默失败。
        // 每步写 update.log：再出问题用户目录里能直接看到卡在哪一步。
        let log = dir.join("update.log");
        let bat = dir.join("install-chain.bat");
        // bat 里所有路径都是 `"…" 括起来的，Rust 写盘时又不再转义——一个含
        // `"` 的安装路径（合法文件名！便携包解压到这类目录完全可能）会闭合引号、
        // 把后半截变成新命令。写 bat 前把双引号从路径里剥掉：宁可得到一个找不
        // 到文件的失败步骤（update.log 停在 spawned），也绝不给路径内容开第二个
        // 命令的位置。current_exe 来自系统而非用户输入，剥引号只是纵深防御。
        let q = |p: &std::path::Path| p.display().to_string().replace('"', "");
        let log_s = q(&log);
        let setup_s = q(&tmp);
        let exe_s = q(&exe);
        std::fs::write(&bat, install_chain_script(&log_s, &setup_s, &exe_s))
            .map_err(|e| format!("写安装脚本失败: {e}"))?;
        std::process::Command::new("cmd")
            .args(["/C", &bat.to_string_lossy()])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .map_err(|e| format!("启动安装程序失败: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        let _ = &tmp;
        return Err("应用内更新目前仅支持 Windows".into());
    }

    let _ = app.emit("update-progress", Prog { downloaded, total, done: true, error: None });
    // 退出必须挪到独立线程：app.exit() 会**同步**派发 ExitRequested，
    // 而那个处理器里有 block_on(cancel_all)（E2E 实测：直接在 async 命令里
    // 调 app.exit，处理器跑进 tokio worker 线程，block_on 死锁，进程卡死不退出，
    // 安装链等不到文件解锁）。普通线程不在运行时上，block_on 安全。
    // 400ms 延迟给进度条收尾和事件送达留时间。
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        app.exit(0);
    });
    Ok(())
}

/// 增量更新：下载 hdiff 补丁 → 应用到当前 exe → 校验产物摘要 → 换文件重启。
///
/// 与全量 `update_now` 的分工：补丁路径针对的是**裸 veloxgrab.exe**（15MB
/// 级，补丁只有几 MB），不经过安装器——extension/ 与 yt-dlp 资源随安装包
/// 才更新，所以本路径只在「补丁资产存在且摘要齐全」时由前端选用，任何
/// 环节不满足都回退全量。
///
/// ## 安全边界（三道门，缺一不可）
///
/// 1. 补丁下载地址必须命中信任前缀（与全量同一条 `is_trusted_download`）；
/// 2. 补丁自身的发布摘要逐字节校验（运输完整性）；
/// 3. **应用补丁后的产物**再校验目标摘要（`veloxgrab-<版本>.exe` 资产的
///    digest）——即使补丁被构造出恶意内容，产物摘要对不上就整体作废。
///    这是补丁路径独有的底座：全量安装包验的是安装包本身，这里验的是
///    产物，两道缺一都会让「构造补丁」成为可乘之机。
///
/// ## 为什么补丁和校验都在 Rust 里同步完成
///
/// hpatchz 读运行中的 exe 是只读操作（无文件锁），产物写到临时目录也不
/// 与运行中文件冲突——所以整个补丁+校验在本进程内做完，bat 安装链只剩
/// 「等退出 → 换文件 → 重启」三步。若把校验也塞进 bat（certutil/PS），
/// 校验失败的处理就从 Rust 的 `Err` 退化成日志里的一行，且引号/编码又
/// 要过一遍 cmd 解析器（install-chain.bat 的坑）。
///
/// ## 回滚
///
/// 被替换的旧 exe 保留为 `veloxgrab.exe.old`（每次更新覆盖上一次的）：
/// 新版启动即崩这类极端情况，用户手动改回名字就能回到旧版。
#[cfg(windows)]
#[tauri::command]
pub async fn update_now_patch(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    patch_url: String,
    patch_digest: String,
    target_digest: String,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    if UPDATE_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("一次更新正在进行中，请等它完成".into());
    }
    let _guard = UpdateGuard;

    if !is_trusted_download(&patch_url) {
        return Err("下载地址不在信任清单内".into());
    }
    // 补丁路径**不降级**：两个摘要都拿不到合法形态就直接拒绝——回退由
    // 前端去做（改调 update_now 走全量），而不是带着没校验的补丁往下走。
    let expected_patch =
        parse_digest(&patch_digest).ok_or("补丁摘要格式不合法，已取消增量更新")?;
    let expected_target =
        parse_digest(&target_digest).ok_or("目标摘要格式不合法，已取消增量更新")?;

    let proxy = load_settings(&state).proxy_url();
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let client = build_client(proxy.as_deref(), None)?;

    let dir = std::env::temp_dir().join("veloxgrab-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let patch_tmp = dir.join("veloxgrab-update.hdiff");
    let out_tmp = dir.join("veloxgrab-patched.exe");
    let _ = std::fs::remove_file(&patch_tmp);
    let _ = std::fs::remove_file(&out_tmp);

    // 下载补丁（几 MB 级，流式写盘 + 进度事件与全量共用同一事件名）
    let resp = client
        .get(&patch_url)
        .send()
        .await
        .map_err(|e| format!("下载补丁失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载补丁失败：HTTP {}", resp.status()));
    }
    let mut file = std::fs::File::create(&patch_tmp).map_err(|e| format!("写入补丁失败: {e}"))?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("补丁下载中断：{e}"))?;
        file.write_all(&bytes).map_err(|e| format!("写入补丁失败: {e}"))?;
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    // 运输完整性：补丁本体逐字节校验
    verify_downloaded(&patch_tmp, expected_patch)?;

    // 应用补丁：hpatchz 读当前 exe（只读，运行中无锁）+ 补丁 → 临时产物。
    // hpatchz.exe 与 yt-dlp 同一个资源查找规则（资源目录 / exe 旁 bin/）。
    let hpatchz = resolve_hpatchz().ok_or("找不到内置的 hpatchz.exe（更新工具缺失）")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let status = std::process::Command::new(&hpatchz)
        .args([&exe, &patch_tmp, &out_tmp])
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|e| format!("启动补丁工具失败: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&out_tmp);
        return Err(format!("应用补丁失败（hpatchz 退出码 {}）", status.code().unwrap_or(-1)));
    }

    // 结果完整性：补丁产物必须逐字节等于发布的新版 exe
    verify_downloaded(&out_tmp, expected_target)?;

    // 换文件链（bat 落盘执行，理由与 install-chain.bat 相同：跨 cmd 转义）。
    // q() 把双引号从路径里剥掉，纵深同 install-chain.bat。
    {
        use std::os::windows::process::CommandExt;
        let q = |p: &std::path::Path| p.display().to_string().replace(['"', '\''], "");
        let log = dir.join("patch.log");
        let bat = dir.join("patch-chain.bat");
        let exe_s = q(&exe);
        let old_s = q(&exe.with_extension("exe.old"));
        let out_s = q(&out_tmp);
        let log_s = q(&log);
        std::fs::write(&bat, patch_chain_script(&log_s, &exe_s, &old_s, &out_s))
            .map_err(|e| format!("写换文件脚本失败: {e}"))?;
        std::process::Command::new("cmd")
            .args(["/C", &bat.to_string_lossy()])
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(|e| format!("启动换文件链失败: {e}"))?;
    }

    let _ = app.emit("update-progress", Prog { downloaded: 0, total: 0, done: true, error: None });
    // 退出挪独立线程，理由同 update_now（ExitRequested 里 block_on 死锁）
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        app.exit(0);
    });
    Ok(())
}

/// 批处理脚本的固定开头：`@echo off` 之后**必须**紧跟 `chcp 65001`。
///
/// 脚本由本程序以 UTF-8 写盘，而 cmd 默认按系统 OEM 代码页逐行解码批处理
/// （简体中文系统 = 936/GBK）。路径里只要有中文（中文用户名、装在中文目录），
/// 就会被读成乱码，每一步都报「系统找不到指定的路径」——用户点了更新，
/// 程序退出、不装、也不重启（实测：代码页 936 下 UTF-8 脚本写中文路径必挂；
/// 加上这一行后三行含中文路径的脚本全部执行）。不选「按 GBK 写盘」是因为
/// emoji、生僻字这类 GBK 表示不了的路径它会直接变成 `?`，UTF-8 没有这个问题。
const BAT_HEADER: &str = "@echo off\r\nchcp 65001 >nul\r\n";

/// 安装链脚本：等本进程退出 → 静默安装 → 重新拉起。三段路径均已去引号（见调用处 q）。
#[cfg(any(windows, test))]
fn install_chain_script(log: &str, setup: &str, exe: &str) -> String {
    format!(
        "{BAT_HEADER}\
         echo spawned> \"{log}\"\r\n\
         ping -n 6 127.0.0.1 >nul\r\n\
         echo installing>> \"{log}\"\r\n\
         \"{setup}\" /S\r\n\
         echo rc=%errorlevel%>> \"{log}\"\r\n\
         start \"\" \"{exe}\"\r\n\
         echo restarted>> \"{log}\"\r\n",
    )
}

/// 换文件链脚本（增量补丁路径）：等本进程退出 → 挪走旧 exe → 补丁产物就位 → 拉起。
#[cfg(any(windows, test))]
fn patch_chain_script(log: &str, exe: &str, old: &str, out: &str) -> String {
    format!(
        "{BAT_HEADER}\
         echo spawned> \"{log}\"\r\n\
         ping -n 6 127.0.0.1 >nul\r\n\
         move /y \"{exe}\" \"{old}\" >nul\r\n\
         echo moved>> \"{log}\"\r\n\
         move /y \"{out}\" \"{exe}\" >nul\r\n\
         echo swapped>> \"{log}\"\r\n\
         start \"\" \"{exe}\"\r\n\
         echo restarted>> \"{log}\"\r\n",
    )
}

/// hpatchz.exe 的查找规则（与 ytdlp 的两级查找同构，少一层 %LOCALAPPDATA%）：
/// 1. 资源目录 `bin/hpatchz.exe`（安装版走这条，随 NSIS 包发布）；
/// 2. exe 旁 `bin/hpatchz.exe`（便携包）。
#[cfg(windows)]
fn resolve_hpatchz() -> Option<std::path::PathBuf> {
    if let Some(rd) = crate::ytdlp::resource_dir() {
        let p = rd.join("bin").join("hpatchz.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join("bin").join("hpatchz.exe");
    if p.is_file() {
        return Some(p);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ordering() {
        assert!(is_newer("1.1.1", "1.2.0"));
        assert!(is_newer("1.1.1", "v1.1.2"));
        assert!(is_newer("1.9.0", "1.10.0")); // 数字比较，不是字典序
        assert!(!is_newer("1.2.0", "1.2.0"));
        assert!(!is_newer("1.2.0", "1.1.9"));
        assert!(!is_newer("1.2.0", "not-a-version"));
        assert!(is_newer("1.2", "1.2.1")); // 两段式当 1.2.0
    }

    #[test]
    fn parses_real_release_shape() {
        // 取自 api.github.com/.../releases/latest 的真实结构（裁剪版）。
        // browser_download_url 是 github.com 的本仓库 release 路径，
        // 重定向到 CDN 由下载器内部跟随。
        let v: serde_json::Value = serde_json::json!({
            "tag_name": "v1.1.1",
            "name": "VeloxGrab 1.1.1",
            "body": "修复：每次启动都弹引导",
            "html_url": "https://github.com/dreamcatsky/veloxgrab/releases/tag/v1.1.1",
            "assets": [
                { "name": "source.zip", "browser_download_url": "https://github.com/x/source.zip", "size": 10 },
                { "name": "VeloxGrab_1.1.1_x64-setup.exe",
                  "browser_download_url": "https://github.com/dreamcatsky/veloxgrab/releases/download/v1.1.1/VeloxGrab_1.1.1_x64-setup.exe",
                  "size": 20850601 }
            ]
        });
        let info = parse_release(&v, "1.1.0");
        assert!(info.available);
        assert_eq!(info.latest, "1.1.1"); // tag 的 v 前缀被剥掉，前端统一自己加
        assert_eq!(info.asset_size, 20850601);
        assert!(is_trusted_download(&info.download_url));
        // 当前已是最新 → 不提示
        assert!(!parse_release(&v, "1.1.1").available);
    }

    /// 增量补丁的资产匹配：补丁 + 裸 exe 都在且**都带 digest** 才提供；
    /// 缺任一项（摘要缺失 = 校验底座不成立）必须回退全量。
    #[test]
    fn parse_release_detects_incremental_patch() {
        let base = "https://github.com/dreamcatsky/veloxgrab/releases/download/v1.5.5";
        let dg = |c: char| format!("sha256:{}", c.to_string().repeat(64));
        let asset = |name: &str, digest: serde_json::Value| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("{base}/{name}"),
                "size": 1000,
                "digest": digest,
            })
        };
        let mk = |assets: Vec<serde_json::Value>| {
            serde_json::json!({
                "tag_name": "v1.5.5",
                "html_url": "https://github.com/dreamcatsky/veloxgrab/releases/tag/v1.5.5",
                "assets": assets,
            })
        };
        let full = vec![
            asset("VeloxGrab_1.5.5_x64-setup.exe", serde_json::json!(dg('a'))),
            asset("patch-veloxgrab-1.5.4-to-1.5.5.hdiff", serde_json::json!(dg('b'))),
            asset("veloxgrab-1.5.5.exe", serde_json::json!(dg('c'))),
        ];
        let info = parse_release(&mk(full.clone()), "1.5.4");
        assert!(info.available);
        assert_eq!(
            info.patch_url.as_deref(),
            Some("https://github.com/dreamcatsky/veloxgrab/releases/download/v1.5.5/patch-veloxgrab-1.5.4-to-1.5.5.hdiff")
        );
        assert_eq!(
            info.patch_target_digest.as_deref(),
            Some("sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
        );

        // 裸 exe 缺 digest → 不提供补丁（结果校验底座不成立）
        let no_target = vec![
            asset("VeloxGrab_1.5.5_x64-setup.exe", serde_json::json!(dg('a'))),
            asset("patch-veloxgrab-1.5.4-to-1.5.5.hdiff", serde_json::json!(dg('b'))),
            asset("veloxgrab-1.5.5.exe", serde_json::json!(null)),
        ];
        let info = parse_release(&mk(no_target), "1.5.4");
        assert!(info.patch_url.is_none());
        assert!(info.patch_digest.is_none());

        // 用户版本与补丁对不上（1.5.3 → 1.5.5 没有 1.5.3 的补丁）→ 不提供
        let info = parse_release(&mk(full), "1.5.3");
        assert!(info.available);
        assert!(info.patch_url.is_none());
    }

    #[test]
    fn no_exe_asset_means_no_update() {
        let v: serde_json::Value = serde_json::json!({
            "tag_name": "v9.9.9", "body": "", "html_url": "", "assets": []
        });
        assert!(!parse_release(&v, "1.0.0").available);
    }

    /// 两条落盘执行的脚本都必须先切 UTF-8 代码页再出现任何路径（见 BAT_HEADER），
    /// 否则中文用户名下更新静默失败。用中文路径当输入，顺带锁住引号括路径的形态。
    #[test]
    fn chain_scripts_switch_to_utf8_before_any_path() {
        let log = r"C:\Users\张三\AppData\Local\VeloxGrab\update.log";
        let install = install_chain_script(log, r"D:\下载\VeloxGrab_1.5.5_x64-setup.exe", "C:\\a\\veloxgrab.exe");
        let patch = patch_chain_script(log, "C:\\a\\veloxgrab.exe", "C:\\a\\veloxgrab.exe.old", "C:\\a\\new.exe");
        for (name, body) in [("install", &install), ("patch", &patch)] {
            assert!(body.starts_with("@echo off\r\nchcp 65001 >nul\r\n"), "{name} 脚本首两行: {body}");
            let codepage_line = body.find("chcp 65001").unwrap();
            let first_path_line = body.find("echo spawned>").unwrap();
            assert!(codepage_line < first_path_line, "{name}: chcp 必须排在第一条路径之前");
            // 中文用户名原样保留（UTF-8 写盘，cmd 按 65001 解码后即得正确路径）
            assert!(body.contains("张三"), "{name} 脚本应原样包含中文用户名");
        }
        // 安装包所在目录名含中文（便携解压到中文目录的场景）
        assert!(install.contains("下载"), "安装链应原样包含中文目录名");
        // 安装链的关键步骤一个不少、顺序不变
        let order = ["echo spawned>", "ping -n 6", "echo installing>>", " /S\r\n", "echo rc=", "start \"\"", "echo restarted>>"];
        let mut cursor = 0;
        for needle in order {
            let at = install[cursor..].find(needle).unwrap_or_else(|| panic!("安装链缺步骤 {needle}"));
            cursor += at + needle.len();
        }
        // 换文件链：先挪走旧 exe，再让补丁产物就位，最后拉起
        let moved = patch.find("move /y \"C:\\a\\veloxgrab.exe\" \"C:\\a\\veloxgrab.exe.old\"").expect("先挪旧 exe");
        let swapped = patch.find("move /y \"C:\\a\\new.exe\" \"C:\\a\\veloxgrab.exe\"").expect("再就位新 exe");
        assert!(moved < swapped);
        assert!(patch.ends_with("echo restarted>> \"C:\\Users\\张三\\AppData\\Local\\VeloxGrab\\update.log\"\r\n"));
    }

    #[test]
    fn untrusted_hosts_rejected() {
        assert!(!is_trusted_download("http://github.com/a/b")); // 必须 https
        assert!(!is_trusted_download("https://evil.example.com/setup.exe"));
        assert!(!is_trusted_download("file:///C:/windows/system32/cmd.exe"));
        // 别人仓库的 release 资产同样不行：任何 GitHub 账号都能挂 setup.exe
        assert!(!is_trusted_download("https://github.com/o/r/releases/download/v1/a.exe"));
        // CDN 域承载所有仓库，无法绑定本仓库 → 不放行
        assert!(!is_trusted_download(
            "https://release-assets.githubusercontent.com/x/setup.exe"
        ));
        assert!(!is_trusted_download(
            "https://objects.githubusercontent.com/x/setup.exe"
        ));
        // 本仓库路径放行
        assert!(is_trusted_download(
            "https://github.com/dreamcatsky/veloxgrab/releases/download/v1.2.8/a.exe"
        ));
        // 前缀相似但换仓库名 / 把仓库名塞进路径的写法不放行
        assert!(!is_trusted_download(
            "https://github.com/dreamcatsky/veloxgrab-fork/releases/download/v1/a.exe"
        ));
        assert!(!is_trusted_download(
            "https://evil.example/https://github.com/dreamcatsky/veloxgrab/releases/download/v1/a.exe"
        ));
    }

    // ---- 安装包摘要校验（P2 强化：update_now 下载后逐字节校验） ----

    /// "abc" 的 SHA-256，取自 `Get-FileHash abc.bin -Algorithm SHA256`。
    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn digest_parsing_accepts_only_sha256_hex() {
        let d = parse_digest(&format!("sha256:{SHA256_ABC}")).expect("合法摘要必须解析成功");
        assert_eq!(d[0], 0xba);
        assert_eq!(d[31], 0xad);
        // 算法名大小写不该决定成败；十六进制同理（GitHub 目前给小写）
        assert!(parse_digest(&format!("SHA256:{}", SHA256_ABC.to_uppercase())).is_some());
        // 别的算法、长度不对、非十六进制、非 ASCII、空串一律拒绝
        assert!(parse_digest(&format!("sha512:{SHA256_ABC}")).is_none());
        assert!(parse_digest("sha256:abc").is_none());
        assert!(parse_digest(&format!("sha256:{}", SHA256_ABC.replace('a', "z"))).is_none());
        assert!(parse_digest("sha256:中文中文中文").is_none());
        assert!(parse_digest("").is_none());
        // 没有冒号 = 没有算法前缀
        assert!(parse_digest(SHA256_ABC).is_none());
    }

    /// 必须按 URL 找摘要：同一个 release 里还有 `.msi`/`source.zip`，
    /// 拿错资产的摘要会让更新永远校验失败。
    #[test]
    fn digest_is_matched_by_asset_url() {
        let v: serde_json::Value = serde_json::json!({
            "assets": [
                { "name": "VeloxGrab_x64.msi",
                  "browser_download_url": "https://github.com/dreamcatsky/veloxgrab/releases/download/v1/m.msi",
                  "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000" },
                { "name": "VeloxGrab_x64-setup.exe",
                  "browser_download_url": "https://github.com/dreamcatsky/veloxgrab/releases/download/v1/setup.exe",
                  "digest": format!("sha256:{SHA256_ABC}") }
            ]
        });
        let setup = "https://github.com/dreamcatsky/veloxgrab/releases/download/v1/setup.exe";
        let d = asset_digest_for(&v, setup).expect("setup.exe 的摘要必须取到");
        assert_eq!(d[0], 0xba);
        // 不存在的 URL、没有 digest 字段（2025 年前的旧 release）
        assert!(asset_digest_for(&v, "https://github.com/dreamcatsky/veloxgrab/releases/download/v1/x.exe").is_none());
        let old: serde_json::Value = serde_json::json!({
            "assets": [{ "browser_download_url": setup, "digest": serde_json::Value::Null }]
        });
        assert!(asset_digest_for(&old, setup).is_none());
        // 形状不对（没有 assets / assets 不是数组）不能 panic
        assert!(asset_digest_for(&serde_json::json!({}), setup).is_none());
        assert!(asset_digest_for(&serde_json::json!({ "assets": 1 }), setup).is_none());
    }

    /// 端到端校验：对的文件放行、错的文件被删掉。
    #[test]
    #[cfg(windows)]
    fn verification_rejects_and_deletes_mismatched_file() {
        let dir = std::env::temp_dir().join(format!("vg-digest-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let good = dir.join("good.exe");
        std::fs::write(&good, b"abc").unwrap();
        let expected = parse_digest(&format!("sha256:{SHA256_ABC}")).unwrap();
        verify_downloaded(&good, expected).expect("摘要一致必须放行");
        assert!(good.exists(), "校验通过的文件不能被删");

        let bad = dir.join("bad.exe");
        std::fs::write(&bad, b"abd").unwrap();
        let err = verify_downloaded(&bad, expected).expect_err("摘要不一致必须失败");
        assert!(err.contains("校验失败"), "错误信息要能让人看懂: {err}");
        assert!(!bad.exists(), "校验失败的文件必须删掉，避免被手动双击");

        // 空文件也不许 panic（读 0 次 HashData 就走 FinishHash）
        let empty = dir.join("empty.exe");
        std::fs::write(&empty, b"").unwrap();
        let empty_hash = parse_digest(
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .unwrap();
        verify_downloaded(&empty, empty_hash).expect("空文件摘要也要算对");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 资产 URL 不受信时不能被当成「可更新」，避免前端拿着坏地址去下载。
    #[test]
    fn untrusted_asset_url_means_no_update() {
        let v: serde_json::Value = serde_json::json!({
            "tag_name": "v9.9.9",
            "body": "",
            "html_url": "",
            "assets": [
                { "name": "VeloxGrab_9.9.9_x64-setup.exe",
                  "browser_download_url": "https://release-assets.githubusercontent.com/x/setup.exe",
                  "size": 1 }
            ]
        });
        let info = parse_release(&v, "1.0.0");
        assert!(!info.available);
        assert!(info.download_url.is_empty());
    }
}
