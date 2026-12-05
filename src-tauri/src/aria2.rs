//! aria2 JSON-RPC 兼容层（子集）。
//!
//! ## 为什么做它
//!
//! 第三方生态（油猴脚本、Motrix、各类"推送到 aria2"的工具）已经会用
//! `aria2.addUri` / `aria2.tellStatus` 这套协议推送任务。补一层最小的兼容
//! 服务，这些工具**不改一行**就能把任务交给 VeloxGrab。
//!
//! ## 边界（如实声明）
//!
//! 只实现子集，且**有意**拒绝其余方法：
//!
//! | 方法 | 状态 |
//! |---|---|
//! | `aria2.getVersion` | ✅ |
//! | `aria2.getGlobalOption` | ✅（返回空对象：没有可对齐的全局选项） |
//! | `aria2.addUri` | ✅（新建直链任务） |
//! | `aria2.tellStatus` | ✅（任务状态映射） |
//! | `aria2.getGlobalStat` | ✅ |
//! | `system.listMethods` | ✅ |
//! | 其余 | ❌ `-32601`（method not found） |
//!
//! ## 安全边界
//!
//! - 只监听 `127.0.0.1`（与浏览器桥同一纪律）；
//! - 默认**关闭**：开启后在 `127.0.0.1:6800`（aria2 的著名端口）之间二选一，
//!   用设置里的 `aria2_enabled` 开关控制；端口固定 6800 以兼容既有工具；
//! - **强制 token**：开启时生成每安装随机 token（同桥的机制），请求里
//!   `token:<secret>` 必须在 `params[0]` 或 query 里出现，否则 401/JSON-RPC 错误。
//!   没有 token 的话，任何本机网页（含恶意网页的 `<form>`）都能往下载器里灌任务。
//!   token 生成不出来（系统随机源故障、配置目录不可写）时**拒绝一切调用**，
//!   不回退成无鉴权——「安全性优先于兼容性」在这条路上不留例外。
//! - 下载目录同样走 `save_dir` 闸门：`addUri` 的 `dir` 选项不会绕过信任检查
//!   ——这里只把它作为 `save_dir` 传下去，闸门在 `create_direct_task` 里照常执行。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// aria2 的著名端口。固定它，第三方工具默认配置就能直接连上。
pub const PORT: u16 = 6800;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;
const MAX_CONNS: usize = 16;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// 每安装随机 token 的路径（配置目录，与桥 token 同目录但不同文件）。
fn token_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("VeloxGrab").join("aria2-token.txt"))
}

#[cfg(windows)]
fn random_token() -> Option<String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    let mut bytes = [0u8; 24];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return None;
    }
    Some(crate::dpapi::to_hex(&bytes))
}

#[cfg(not(windows))]
fn random_token() -> Option<String> {
    None
}

/// 确保 aria2 token 存在并返回。与桥 token 不同，这里**从不**回退到公开值：
/// 端口固定且默认关闭，用户主动开启时才生成，安全性优先于兼容性。
///
/// 落盘失败仍然返回内存里的新值（本次进程内可用，下次启动换一个）；
/// 只有「系统随机源都调不动」或「拿不到配置目录」才返回 None。
fn ensure_token() -> Option<String> {
    let path = token_path()?;
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    let t = random_token()?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("txt.tmp");
    if std::fs::write(&tmp, &t).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    Some(t)
}

/// 进程内生效的 token。只缓存**成功**生成的值：失败的 OnceLock<Option>
/// 会把一次瞬时故障固化成整个进程周期的「无 token」。
static TOKEN: OnceLock<String> = OnceLock::new();

/// 当前生效 token；生成失败返回 None，且下一次调用会重试（不缓存失败）。
fn token() -> Option<&'static str> {
    // 单元测试不碰用户的配置目录
    if cfg!(test) {
        return None;
    }
    if let Some(t) = TOKEN.get() {
        return Some(t.as_str());
    }
    let t = ensure_token()?;
    let _ = TOKEN.set(t);
    TOKEN.get().map(|s| s.as_str())
}

/// 前端展示用：当前生效的 token（开启 RPC 时提示用户填进第三方工具）。
pub fn current_token() -> Option<String> {
    token().map(|t| t.to_string())
}

#[tauri::command]
pub fn aria2_info() -> serde_json::Value {
    serde_json::json!({
        "port": PORT,
        "running": is_running(),
        "token": current_token(),
    })
}

/// 一次 JSON-RPC 调用。
#[derive(Debug, Clone)]
pub struct RpcCall {
    pub method: String,
    /// 原始 params（已解析成 serde_json::Value 数组）
    pub params: Vec<serde_json::Value>,
    pub id: serde_json::Value,
}

/// 从 params 里剥离 `token:<secret>`。
///
/// aria2 的约定：token 是 params **第一项**，形如字符串 `"token:abc123"`。
/// 也接受 query 里 `?token=abc123`（部分脚本用 GET）。
fn strip_token(call: &mut RpcCall, query_token: Option<&str>) -> Option<String> {
    let mut found: Option<String> = None;
    if let Some(first) = call.params.first().and_then(|v| v.as_str()) {
        if let Some(t) = first.strip_prefix("token:") {
            found = Some(t.trim().to_string());
            call.params.remove(0);
        }
    }
    found.or_else(|| query_token.map(|s| s.trim().to_string()))
}

/// 判定一次的调用结果：错误码 + 消息（aria2 的 JSON-RPC 错误码）。
#[derive(Debug, PartialEq, Eq)]
pub enum RpcError {
    /// -32601 method not found
    MethodNotFound,
    /// -32602 invalid params
    InvalidParams(String),
    /// 「任务创建失败」等
    Generic(String),
    /// token 不对。aria2 对鉴权失败用的也是 1 号通用错误码
    Unauthorized,
    /// token 生成不出来——服务在监听，但拒绝一切调用（不回退成无鉴权）
    TokenUnavailable,
}

impl RpcError {
    fn code(&self) -> i64 {
        match self {
            RpcError::MethodNotFound => -32601,
            RpcError::InvalidParams(_) => -32602,
            RpcError::Generic(_) => 1,
            RpcError::Unauthorized => 1,
            RpcError::TokenUnavailable => 1,
        }
    }
    fn message(&self) -> String {
        match self {
            RpcError::MethodNotFound => "method not found".into(),
            RpcError::InvalidParams(m) => m.clone(),
            RpcError::Generic(m) => m.clone(),
            RpcError::Unauthorized => "unauthorized (missing or wrong token)".into(),
            RpcError::TokenUnavailable => {
                "RPC token could not be generated; check that the config directory is \
                 writable, then restart VeloxGrab"
                    .into()
            }
        }
    }
}

/// methods 子集（`system.listMethods` 的返回、也是 `dispatch` 实际实现的全集）。
///
/// 只列真正实现的方法：`listMethods` 是对客户端的能力承诺，列了却回
/// `-32601` 会让「探测能力→按能力调用」的脚本直接失败。aria2 的
/// `remove` / `pause` / `unpause` 等控制方法暂未实现，因此不在此表中
/// （调用时明确回 method not found，而不是假装支持）。
pub const METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.getVersion",
    "aria2.getGlobalOption",
    "aria2.getGlobalStat",
    "aria2.tellStatus",
    "system.listMethods",
];

/// 把一个 aria2 状态字符串映射到任务状态。
///
/// aria2: `active` / `waiting` / `paused` / `error` / `complete` / `removed`
fn state_to_aria2(s: &crate::engine::TaskState) -> &'static str {
    use crate::engine::TaskState;
    match s {
        TaskState::Queued => "waiting",
        TaskState::Downloading => "active",
        TaskState::Merging => "active",
        TaskState::Paused => "paused",
        TaskState::Done => "complete",
        TaskState::Failed => "error",
        TaskState::Canceled => "removed",
    }
}

/// `aria2.addUri` 的参数解析（纯函数，便于单测）。
///
/// 形如 `[["https://a/b.zip"], {"dir": "D:\\x", "out": "b.zip", "split": "8"}]`
/// 或省略 options：`[["https://a/b.zip"]]`。
pub struct AddUriRequest {
    pub urls: Vec<String>,
    pub dir: Option<String>,
    pub out: Option<String>,
    pub split: Option<usize>,
}

pub fn parse_add_uri(params: &[serde_json::Value]) -> Result<AddUriRequest, RpcError> {
    let urls_val = params
        .first()
        .and_then(|v| v.as_array())
        .ok_or_else(|| RpcError::InvalidParams("addUri 需要 URL 数组作为第一个参数".into()))?;
    let mut urls = Vec::new();
    for u in urls_val {
        if let Some(s) = u.as_str() {
            let t = s.trim();
            if t.starts_with("http://") || t.starts_with("https://") || t.starts_with("ftp://") {
                urls.push(t.to_string());
            }
        }
    }
    if urls.is_empty() {
        return Err(RpcError::InvalidParams(
            "只接受 http/https/ftp 地址".into(),
        ));
    }
    let opts = params.get(1).and_then(|v| v.as_object());
    let mut out = AddUriRequest {
        urls,
        dir: None,
        out: None,
        split: None,
    };
    if let Some(o) = opts {
        if let Some(d) = o.get("dir").and_then(|v| v.as_str()) {
            let d = d.trim();
            if !d.is_empty() {
                out.dir = Some(d.to_string());
            }
        }
        if let Some(n) = o.get("out").and_then(|v| v.as_str()) {
            let n = n.trim();
            if !n.is_empty() {
                out.out = Some(n.to_string());
            }
        }
        if let Some(s) = o.get("split").and_then(|v| v.as_str()) {
            out.split = s.trim().parse::<usize>().ok().map(|n| n.clamp(1, 64));
        }
    }
    Ok(out)
}

/// 鉴权判定（纯函数，便于单测）。调用方负责真正的建任务/查状态副作用；
/// 这里只回答「这次调用该做什么」。返回 `Ok(())`（token 已剥离）或错误。
///
/// `expected` 是当前生效 token。**None 表示 token 生成不出来——拒绝一切调用**。
/// 早期这里是 `None => Ok(())`：token 生成一失败，RPC 就退化成「谁都能往
/// 下载器里灌任务」，与模块头「强制 token」的声明正好相反。测试环境没有
/// token，所有走 `authorize` 的测试都应预期被拒；需要放行的路径请直接测
/// 下层的纯函数。
pub fn authorize_against(
    expected: Option<&str>,
    call: &mut RpcCall,
    query_token: Option<&str>,
) -> Result<(), RpcError> {
    let Some(expected) = expected.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(RpcError::TokenUnavailable);
    };
    let got = strip_token(call, query_token);
    match got {
        Some(t) if constant_time_eq(t.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(RpcError::Unauthorized),
    }
}

pub fn authorize(call: &mut RpcCall, query_token: Option<&str>) -> Result<(), RpcError> {
    authorize_against(token(), call, query_token)
}

/// 常量时间比较，避免通过响应时间逐字节猜 token。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 解析 JSON-RPC 请求体。
pub fn parse_call(body: &str) -> Result<RpcCall, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("请求不是合法 JSON: {e}"))?;
    let method = v
        .get("method")
        .and_then(|x| x.as_str())
        .ok_or("缺少 method")?
        .to_string();
    let params = v
        .get("params")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let id = v.get("id").cloned().unwrap_or(serde_json::Value::Null);
    Ok(RpcCall { method, params, id })
}

/// 组装成功/失败响应（JSON-RPC 2.0）。
pub fn response_ok(id: &serde_json::Value, result: serde_json::Value) -> String {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

pub fn response_err(id: &serde_json::Value, e: &RpcError) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": e.code(), "message": e.message() }
    })
    .to_string()
}

/// 监听状态机。设置开关切换时据此「开一次、关不掉」——已 bind 的监听线程
/// 没有干净的停机路径，关闭开关的语义是「重启后不再监听」，界面上如实说明。
///
/// 三态而不是一个 bool：`STARTED.swap(true)` 排在 bind 之前，端口被别的程序
/// 占着时 bind 失败，标志却已经是 true——`aria2_info` 报「运行中」，而且
/// 之后再也不给重试（比如占端口的 aria2 退出后用户再切一次开关）。
/// 现在「启动中」与「已监听」分开：只有 bind 成功才算 running；失败回到未启动。
const STATE_IDLE: u8 = 0;
const STATE_STARTING: u8 = 1;
const STATE_LISTENING: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(STATE_IDLE);

/// RPC 是否真的在监听 127.0.0.1:6800（bind 成功之后才为 true）。
pub fn is_running() -> bool {
    STATE.load(Ordering::SeqCst) == STATE_LISTENING
}

/// 在后台线程里起监听（由设置开关决定是否调用）。同一时刻只会有一个
/// 启动尝试在飞；bind 失败后状态归零，可以再试。
pub fn spawn(app: tauri::AppHandle) {
    if STATE
        .compare_exchange(STATE_IDLE, STATE_STARTING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(("127.0.0.1", PORT)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[aria2] 无法监听 127.0.0.1:{PORT}: {e}");
                // 归零：这次没起来，下次开关切换时允许再试
                STATE.store(STATE_IDLE, Ordering::SeqCst);
                use tauri::Emitter;
                let _ = app.emit("aria2-offline", PORT);
                return;
            }
        };
        STATE.store(STATE_LISTENING, Ordering::SeqCst);
        eprintln!("[aria2] 已监听 http://127.0.0.1:{PORT}/jsonrpc");
        for stream in listener.incoming() {
            match stream {
                Ok(s) => {
                    if ACTIVE.load(Ordering::SeqCst) >= MAX_CONNS {
                        drop(s);
                        continue;
                    }
                    ACTIVE.fetch_add(1, Ordering::SeqCst);
                    let app = app.clone();
                    std::thread::spawn(move || {
                        let _guard = Guard;
                        handle(s, app);
                    });
                }
                Err(e) => eprintln!("[aria2] accept 失败: {e}"),
            }
        }
    });
}

struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle(mut stream: std::net::TcpStream, app: tauri::AppHandle) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let deadline = Instant::now() + Duration::from_secs(20);

    let (method, path, query, body) = match read_http(&mut stream, deadline) {
        Ok(v) => v,
        Err(e) => {
            let _ = respond(&mut stream, 400, &format!("{{\"error\":{}}}", json_str(&e)));
            return;
        }
    };
    if path != "/jsonrpc" {
        let _ = respond(&mut stream, 404, "{\"error\":\"unknown path\"}");
        return;
    }
    // GET /jsonrpc?method=...&params=... 的形态（少数脚本用）：这里只支持 POST，
    // GET 返回说明性错误而不是 500——比静默 404 好排查。
    if method != "POST" {
        let _ = respond(
            &mut stream,
            405,
            "{\"error\":\"use POST with JSON-RPC body\"}",
        );
        return;
    }

    let mut call = match parse_call(&body) {
        Ok(c) => c,
        Err(e) => {
            let _ = respond(&mut stream, 200, &response_err(&serde_json::Value::Null, &RpcError::InvalidParams(e)));
            return;
        }
    };
    let q_token = query_param(&query, "token");

    let result = dispatch(&app, &mut call, q_token.as_deref());
    let payload = match result {
        Ok(v) => response_ok(&call.id, v),
        // aria2 的惯例：鉴权失败返回 HTTP 200 + JSON-RPC 错误（部分客户端
        // 只看 body）。这里同时把 HTTP 状态保持在 200，最兼容。
        Err(e) => response_err(&call.id, &e),
    };
    let _ = respond(&mut stream, 200, &payload);
}

/// 分发到具体方法（副作用在这里）。
fn dispatch(
    app: &tauri::AppHandle,
    call: &mut RpcCall,
    query_token: Option<&str>,
) -> Result<serde_json::Value, RpcError> {
    // system.listMethods 与 getVersion 也要求 token（aria2 的默认行为）
    authorize(call, query_token)?;

    match call.method.as_str() {
        "aria2.getVersion" => Ok(serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            // 我们只做 HTTP/FTP 直链，没有 BT/DASH 实现——如实上报，
            // 客户端据此不会尝试发不支持的 addTorrent 之类请求。
            "enabledFeatures": ["AsyncDns"],
        })),
        "aria2.getGlobalOption" => Ok(serde_json::json!({})),
        "aria2.getGlobalStat" => global_stat(app),
        "system.listMethods" => Ok(serde_json::json!(METHODS)),
        "aria2.addUri" => add_uri(app, call),
        "aria2.tellStatus" => tell_status(app, call),
        _ => Err(RpcError::MethodNotFound),
    }
}

fn add_uri(app: &tauri::AppHandle, call: &RpcCall) -> Result<serde_json::Value, RpcError> {
    let req = parse_add_uri(&call.params)?;
    let url = req.urls[0].clone();
    let threads = req.split.unwrap_or(0);
    let filename = req.out.clone();
    let save_dir = req.dir.clone();

    // 建任务必须回到 Tauri 的异步运行时里执行（create_direct_task 是 async），
    // 而这里在裸线程上。用 block_on 包一层：RPC 处理本身就是同步的，
    // 阻塞这个线程不影响 UI 线程。
    let app2 = app.clone();
    let created = tauri::async_runtime::block_on(async move {
        use tauri::Manager;
        let state = app2.state::<crate::commands::AppState>();
        crate::commands::create_direct_task(
            &app2,
            state.inner(),
            crate::commands::DirectTaskArgs {
                url,
                filename,
                threads: if threads > 0 { Some(threads) } else { None },
                save_dir,
                start_at: None,
                rate_kb: None,
                sha256: None,
                // 第三方工具通常自带页面来源；aria2 协议里没有标准字段，
                // 由 caller 通过 header 选项传（暂不支持），这里留空。
                referer: None,
            },
        )
        .await
    });
    match created {
        Ok(task) => Ok(serde_json::json!(task.id)),
        Err(e) => Err(RpcError::Generic(e)),
    }
}

/// 任务表快照 + 各活动任务的瞬时速度（字节/秒）。
///
/// 任务表里只有给人读的速度字符串（`"1.2 MiB/s"`），没有数值；RPC 需要
/// 字节/秒。这里拿**两次调用之间**累计下载字节数的差分来估：每个活动任务
/// 记一份（累计字节, 时刻）快照，下次调用时算出差值。第一次调用（或间隔
/// 太短）没有样本，速度记 0——宁可报 0 也不编数字。
fn snapshot_with_speeds(app: &tauri::AppHandle) -> (Vec<crate::engine::Task>, HashMap<String, u64>) {
    use tauri::Manager;
    let state = app.state::<crate::commands::AppState>();
    let tasks: Vec<crate::engine::Task> = tauri::async_runtime::block_on(async {
        state.tasks.lock().await.values().cloned().collect()
    });
    let active: Vec<(String, u64)> = tasks
        .iter()
        .filter(|t| matches!(t.state, crate::engine::TaskState::Downloading | crate::engine::TaskState::Merging))
        .map(|t| (t.id.clone(), t.downloaded_bytes))
        .collect();
    let mut guard = SPEED_SAMPLES
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (next, speeds) = diff_speeds(guard.take(), &active, Instant::now());
    *guard = Some(next);
    (tasks, speeds)
}

/// 差分速度（纯函数，便于单测）。
///
/// `prev` 是上次的活动任务快照；`active` 是本次的。返回（本次快照, 各任务
/// 的字节/秒）。规则：
/// - 间隔不足 200ms 不出样本（轮询很快时差分噪声大）；
/// - 累计字节变少（重试、换清晰度从头下）按 0 计，不报负数；
/// - 本次不再活动的任务从快照里剔除，表不会无限长。
fn diff_speeds(
    prev: Option<HashMap<String, (u64, Instant)>>,
    active: &[(String, u64)],
    now: Instant,
) -> (HashMap<String, (u64, Instant)>, HashMap<String, u64>) {
    let prev = prev.unwrap_or_default();
    let mut next = HashMap::with_capacity(active.len());
    let mut speeds = HashMap::new();
    for (id, downloaded) in active {
        if let Some((was, at)) = prev.get(id) {
            let dt = now.saturating_duration_since(*at).as_secs_f64();
            if dt >= 0.2 {
                let delta = downloaded.saturating_sub(*was);
                speeds.insert(id.clone(), (delta as f64 / dt) as u64);
            }
        }
        next.insert(id.clone(), (*downloaded, now));
    }
    (next, speeds)
}

/// `aria2.getGlobalStat`：数字全部从任务表现算。
fn global_stat(app: &tauri::AppHandle) -> Result<serde_json::Value, RpcError> {
    let (tasks, speeds) = snapshot_with_speeds(app);
    let (num_active, num_waiting, num_stopped) = stat_counts(tasks.iter().map(|t| &t.state));
    let download_speed: u64 = speeds.values().copied().sum();
    Ok(serde_json::json!({
        "downloadSpeed": download_speed.to_string(),
        "uploadSpeed": "0",
        "numActive": num_active.to_string(),
        "numWaiting": num_waiting.to_string(),
        "numStopped": num_stopped.to_string(),
    }))
}

/// 按 aria2 的口径给任务计数：(active, waiting, stopped)。
///
/// aria2 的 `waiting` = 排队 **+ 暂停**（暂停的任务仍在其队列里，等 unpause）；
/// `stopped` = 完成 + 失败 + 取消（complete / error / removed）。
fn stat_counts<'a>(
    states: impl IntoIterator<Item = &'a crate::engine::TaskState>,
) -> (usize, usize, usize) {
    use crate::engine::TaskState;
    let mut active = 0;
    let mut waiting = 0;
    let mut stopped = 0;
    for s in states {
        match s {
            TaskState::Downloading | TaskState::Merging => active += 1,
            TaskState::Queued | TaskState::Paused => waiting += 1,
            TaskState::Done | TaskState::Failed | TaskState::Canceled => stopped += 1,
        }
    }
    (active, waiting, stopped)
}

fn tell_status(app: &tauri::AppHandle, call: &RpcCall) -> Result<serde_json::Value, RpcError> {
    let gid = call
        .params
        .first()
        .and_then(|v| v.as_str())
        .ok_or_else(|| RpcError::InvalidParams("tellStatus 需要 gid".into()))?;
    let (all, speeds) = snapshot_with_speeds(app);
    let Some(t) = all.into_iter().find(|t| t.id == gid) else {
        return Err(RpcError::Generic(format!("GID {gid} is not found")));
    };
    let speed = speeds.get(&t.id).copied().unwrap_or(0);
    let total = t.total_bytes.unwrap_or(0);
    let done = t.downloaded_bytes;
    Ok(serde_json::json!({
        "gid": t.id,
        "status": state_to_aria2(&t.state),
        "totalLength": total.to_string(),
        "completedLength": done.to_string(),
        "downloadSpeed": speed.to_string(),
        "dir": t.save_dir.clone().unwrap_or_default(),
        "files": [{
            "index": "1",
            "path": t.output_path.clone().unwrap_or_default(),
            "length": total.to_string(),
            "completedLength": done.to_string(),
            "selected": "true",
            "uris": [{ "uri": t.url, "status": "used" }]
        }],
        "errorMessage": t.error.clone().unwrap_or_default(),
    }))
}

/// 上次统计时各活动任务的（累计字节, 时刻）。见 `snapshot_with_speeds`。
static SPEED_SAMPLES: Mutex<Option<HashMap<String, (u64, Instant)>>> = Mutex::new(None);

fn read_http(
    stream: &mut std::net::TcpStream,
    deadline: Instant,
) -> Result<(String, String, String, String), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if Instant::now() >= deadline {
            return Err("请求超时".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| format!("读取失败: {e}"))?;
        if n == 0 {
            return Err("连接提前关闭".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEAD {
            return Err("请求头过长".into());
        }
    }
    let head_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("缺少头部结束符")?
        + 4;
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut rest = buf[head_end..].to_vec();
    let mut lines = head.lines();
    let request_line = lines.next().ok_or("空请求行")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };
    let mut content_len = 0usize;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else { continue };
        if k.trim().eq_ignore_ascii_case("content-length") {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    if content_len > MAX_BODY {
        return Err("请求体过长".into());
    }
    while rest.len() < content_len {
        if Instant::now() >= deadline {
            return Err("请求超时".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| format!("读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        rest.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&rest[..rest.len().min(content_len)]).to_string();
    Ok((method, path, query, body))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        // 没有 `=` 的参数（`?flag&token=x`）跳过即可。早期这里写的是
        // `split_once('=')?`——第一个无值参数就让整个查询串解析成 None，
        // 排在它后面的 token 跟着丢。
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.eq_ignore_ascii_case(key) {
            return urlencoding::decode(v).ok().map(|s| s.into_owned());
        }
    }
    None
}

fn respond(stream: &mut std::net::TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Headers: Content-Type\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TaskState;

    fn call(method: &str, params: &serde_json::Value) -> RpcCall {
        RpcCall {
            method: method.into(),
            params: params.as_array().cloned().unwrap_or_default(),
            id: serde_json::json!(1),
        }
    }

    #[test]
    fn add_uri_parses_array_and_options() {
        let params = serde_json::json!([
            ["https://e.com/a.zip"],
            { "dir": "D:\\dl", "out": "a.zip", "split": "999" }
        ]);
        let r = parse_add_uri(params.as_array().unwrap()).unwrap();
        assert_eq!(r.urls, vec!["https://e.com/a.zip"]);
        assert_eq!(r.dir.as_deref(), Some("D:\\dl"));
        assert_eq!(r.out.as_deref(), Some("a.zip"));
        assert_eq!(r.split, Some(64), "split 必须夹到 64");
    }

    #[test]
    fn add_uri_rejects_bad_input() {
        // 没有 URL 数组
        assert!(parse_add_uri(&[]).is_err());
        // 空数组
        let empty = serde_json::json!([[]]);
        assert!(parse_add_uri(empty.as_array().unwrap()).is_err());
        // 非 http(s)/ftp 地址被丢弃 → 空 → 错误
        let bad = serde_json::json!([["file:///C:/x.exe"]]);
        assert!(parse_add_uri(bad.as_array().unwrap()).is_err());
        // 多 URL：取第一个（aria2 语义：多个 URI 是同一文件的镜像）
        let multi = serde_json::json!([["https://a/1", "https://b/2"]]);
        assert_eq!(parse_add_uri(multi.as_array().unwrap()).unwrap().urls.len(), 2);
    }

    #[test]
    fn tell_status_maps_states() {
        assert_eq!(state_to_aria2(&TaskState::Queued), "waiting");
        assert_eq!(state_to_aria2(&TaskState::Downloading), "active");
        assert_eq!(state_to_aria2(&TaskState::Paused), "paused");
        assert_eq!(state_to_aria2(&TaskState::Done), "complete");
        assert_eq!(state_to_aria2(&TaskState::Failed), "error");
        assert_eq!(state_to_aria2(&TaskState::Canceled), "removed");
    }

    #[test]
    fn parse_call_reads_jsonrpc_shape() {
        let c = parse_call(r#"{"jsonrpc":"2.0","id":"x","method":"aria2.getVersion","params":[]}"#)
            .unwrap();
        assert_eq!(c.method, "aria2.getVersion");
        assert_eq!(c.id, serde_json::json!("x"));
        assert!(parse_call("not json").is_err());
        assert!(parse_call(r#"{"id":1}"#).is_err());
        // params 缺席 → 空数组
        let c = parse_call(r#"{"id":1,"method":"system.listMethods"}"#).unwrap();
        assert!(c.params.is_empty());
    }

    /// `listMethods` 与实际 dispatch 必须一致：列出的每个方法都要能路由，
    /// 未实现的方法不能出现在能力承诺里（脚本会按它做能力探测）。
    #[test]
    fn advertised_methods_match_dispatch() {
        // dispatch 能处理的方法（与 match 分支一一对应，新增分支时要同步这里）
        const IMPLEMENTED: &[&str] = &[
            "aria2.getVersion",
            "aria2.getGlobalOption",
            "aria2.getGlobalStat",
            "system.listMethods",
            "aria2.addUri",
            "aria2.tellStatus",
        ];
        for m in METHODS {
            assert!(IMPLEMENTED.contains(m), "listMethods 列了未实现的方法: {m}");
        }
        for m in IMPLEMENTED {
            assert!(METHODS.contains(m), "已实现的方法未在 listMethods 中列出: {m}");
        }
        // 明确不支持的控制类方法不在表里
        assert!(!METHODS.contains(&"aria2.remove"));
        assert!(!METHODS.contains(&"aria2.pause"));
    }

    #[test]
    fn unknown_method_is_reported_not_found() {
        // 直接调 dispatch 需要 AppHandle；这里验证方法表与错误码的映射
        assert!(!METHODS.contains(&"aria2.changeGlobalOption"));
        assert_eq!(RpcError::MethodNotFound.code(), -32601);
        assert_eq!(RpcError::InvalidParams("x".into()).code(), -32602);
        let body = response_err(&serde_json::json!(7), &RpcError::MethodNotFound);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["error"]["code"], -32601);
    }

    #[test]
    fn token_hiding_and_constant_time_compare() {
        let mut c = call("aria2.getVersion", &serde_json::json!(["token:secret"]));
        let got = strip_token(&mut c, None);
        assert_eq!(got.as_deref(), Some("secret"));
        assert!(c.params.is_empty(), "token 必须从 params 剥离");
        // query 兜底
        let mut c = call("aria2.getVersion", &serde_json::json!([]));
        assert_eq!(strip_token(&mut c, Some("q")).as_deref(), Some("q"));
        // 常量时间比较
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn query_param_extracts_and_decodes() {
        assert_eq!(query_param("a=1&token=se%20cret", "token").as_deref(), Some("se cret"));
        assert_eq!(query_param("a=1", "token"), None);
        // 回归：第一个参数没有 `=` 时，后面的 token 不能跟着丢
        assert_eq!(
            query_param("flag&token=abc", "token").as_deref(),
            Some("abc"),
            "无值参数不能让整个查询串解析失败"
        );
        assert_eq!(query_param("&&token=abc&&", "token").as_deref(), Some("abc"));
    }

    /// token 门禁：生成不出 token 时必须**拒绝**，不能回退成无鉴权。
    #[test]
    fn authorize_fails_closed_without_token() {
        // 没有 token（系统随机源/配置目录故障）→ 一律拒绝，包括带了任意
        // "token:xxx" 的请求
        let mut c = call("aria2.getVersion", &serde_json::json!(["token:anything"]));
        assert_eq!(authorize_against(None, &mut c, None), Err(RpcError::TokenUnavailable));
        let mut c = call("aria2.getVersion", &serde_json::json!([]));
        assert_eq!(
            authorize_against(Some("   "), &mut c, Some("x")),
            Err(RpcError::TokenUnavailable),
            "空白 token 等同没有 token"
        );

        // 有 token：对得上放行，且 token 从 params 剥离
        let mut c = call("aria2.addUri", &serde_json::json!(["token:secret", ["https://a/b"]]));
        assert_eq!(authorize_against(Some("secret"), &mut c, None), Ok(()));
        assert_eq!(c.params.len(), 1, "token 必须被剥离，只留 URL 数组");
        // 对不上拒绝
        let mut c = call("aria2.getVersion", &serde_json::json!(["token:wrong"]));
        assert_eq!(authorize_against(Some("secret"), &mut c, None), Err(RpcError::Unauthorized));
        // 完全不带 token 也拒绝
        let mut c = call("aria2.getVersion", &serde_json::json!([]));
        assert_eq!(authorize_against(Some("secret"), &mut c, None), Err(RpcError::Unauthorized));
        // query 里的 token 同样认
        let mut c = call("aria2.getVersion", &serde_json::json!([]));
        assert_eq!(authorize_against(Some("secret"), &mut c, Some("secret")), Ok(()));
        // TokenUnavailable 用 aria2 的通用错误码
        assert_eq!(RpcError::TokenUnavailable.code(), 1);
    }

    /// 差分速度：间隔够长按差值算，字节回退按 0，间隔太短不出样本。
    #[test]
    fn diff_speeds_measures_bytes_per_second() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(2);
        let prev = HashMap::from([
            ("a".to_string(), (1000u64, t0)),
            ("b".to_string(), (5000u64, t0)),
            ("gone".to_string(), (1u64, t0)),
        ]);
        let active = vec![
            ("a".to_string(), 5000u64), // 2 秒多了 4000 字节 → 2000 B/s
            ("b".to_string(), 4000u64), // 字节变少（重试从头下）→ 0
            ("new".to_string(), 300u64), // 没有上一次样本 → 不出数
        ];
        let (next, speeds) = diff_speeds(Some(prev.clone()), &active, t1);
        assert_eq!(speeds.get("a"), Some(&2000));
        assert_eq!(speeds.get("b"), Some(&0), "字节回退不得报负数");
        assert!(!speeds.contains_key("new"), "第一次见到任务没有样本");
        // 快照只留本次活动任务，表不会越积越长
        assert_eq!(next.len(), 3);
        assert!(!next.contains_key("gone"));

        // 间隔太短：没有速度样本，但快照照常刷新
        let soon = t0 + Duration::from_millis(50);
        let (_, speeds) = diff_speeds(Some(prev.clone()), &active, soon);
        assert!(speeds.is_empty());

        // 上次没有快照（刚启动）：全 0
        let (next, speeds) = diff_speeds(None, &active, t1);
        assert!(speeds.is_empty());
        assert_eq!(next.len(), 3);
    }

    /// aria2 的口径：waiting 含暂停，stopped 含失败与取消。
    #[test]
    fn global_stat_counts_follow_aria2_semantics() {
        use TaskState::*;
        let states = vec![
            Downloading, Downloading, Merging, // 3 active
            Queued, Paused,                    // 2 waiting
            Done, Failed, Canceled, Done,     // 4 stopped
        ];
        assert_eq!(stat_counts(&states), (3, 2, 4));
        let none: [TaskState; 0] = [];
        assert_eq!(stat_counts(&none), (0, 0, 0));
        // 一开始没启动任何监听时，running 必须是 false
        assert!(!is_running());
    }

    /// 真 socket 端到端：listen 随机端口、跑与 handle 相同的接线，
    /// 断言 JSON-RPC 响应结构与错误码。这里只走协议层方法（listMethods /
    /// getVersion），**不经过 authorize**——门禁需要 AppHandle 之外的 token，
    /// 其行为由 `authorize_fails_closed_without_token` 覆盖。
    #[test]
    fn socket_roundtrip_returns_jsonrpc_result() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let keep = std::sync::Arc::new(());
        let keep2 = keep.clone();
        std::thread::spawn(move || {
            let _keep = keep2;
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let _guard = Guard;
                    let mut s = stream;
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    let deadline = Instant::now() + Duration::from_secs(20);
                    let Ok((_m, path, _q, body)) = read_http(&mut s, deadline) else { return };
                    if path != "/jsonrpc" {
                        let _ = respond(&mut s, 404, "{}");
                        return;
                    }
                    let call = match parse_call(&body) {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = respond(&mut s, 200, &response_err(&serde_json::Value::Null, &RpcError::InvalidParams(e)));
                            return;
                        }
                    };
                    // 不依赖 AppHandle：只测协议层方法
                    let payload = match call.method.as_str() {
                        "system.listMethods" => response_ok(&call.id, serde_json::json!(METHODS)),
                        "aria2.getVersion" => response_ok(
                            &call.id,
                            serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }),
                        ),
                        _ => response_err(&call.id, &RpcError::MethodNotFound),
                    };
                    let _ = respond(&mut s, 200, &payload);
                });
            }
        });

        use std::io::{Read as _, Write as _};
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"system.listMethods","params":[]}"#;
        let req = format!(
            "POST /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(req.as_bytes()).unwrap();
        conn.flush().unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let json_part = resp.split("\r\n\r\n").nth(1).unwrap_or("");
        let v: serde_json::Value = serde_json::from_str(json_part).unwrap();
        assert_eq!(v["id"], 1);
        assert!(v["result"].as_array().unwrap().iter().any(|m| m == "aria2.addUri"));

        // 未知方法 → -32601
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body = r#"{"jsonrpc":"2.0","id":2,"method":"aria2.nope","params":[]}"#;
        let req = format!(
            "POST /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(req.as_bytes()).unwrap();
        conn.flush().unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).unwrap();
        let json_part = resp.split("\r\n\r\n").nth(1).unwrap_or("");
        let v: serde_json::Value = serde_json::from_str(json_part).unwrap();
        assert_eq!(v["error"]["code"], -32601);
        drop(keep);
    }
}
