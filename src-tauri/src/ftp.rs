//! 最小 FTP 客户端（被动模式）：LIST/SIZE/RETR，够下载器用。
//!
//! ## 范围与不做什么
//!
//! - **只做被动模式（PASV/EPSV）**：现代 FTP 服务器默认被动；主动模式
//!   （PORT）在客户端侧 NAT 下几乎不可用，做了也是废代码。
//! - **只做明文 FTP**（21 端口）：FTPS（显式/隐式 TLS）需要 TLS 会话在
//!   控制与数据两条通道上的握手与证书校验策略，rustls 的阻塞 IO 适配是
//!   另一个量级。需要 FTPS 的用户本来就该用专门工具。
//! - **控制通道用阻塞 std::net**：FTP 控制协议是「发一行、收一至多行、
//!   等状态码」的严格应答式，async 化收益为零；数据通道把阻塞
//!   `std::TcpStream` 包进 `spawn_blocking` 的同步读循环，与 direct 的
//!   写盘逻辑汇合。aria2 的 ftp 同样是独立通道实现。
//! - 匿名登录兜底：URL 无 user/pass 时 `anonymous` / 空密码。
//!
//! ## 集成边界
//!
//! `direct.rs` 的 URL 闸门放行 `ftp://` 后，`probe_ftp` / `download_ftp`
//! 由 `probe_auto` / `run_direct_download` 分流。断点续传走 direct 既有的
//! `.veloxgrab-part` 机制：REST 指令对已下偏移续传，服务器不支持 REST
//! （响应非 350）时从头下。续传前做自洽校验（`resume_is_stale`）：断点长度
//! 对不上实际文件、不小于远端大小、或远端修改时间（MDTM）变了，都弃断点
//! 重下——HTTP 那条路有 ETag/Last-Modified 锚点，这里用 MDTM 对齐语义。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

/// 取消/暂停的错误文本。与 `direct::ERR_CANCELLED` 同义：direct 侧按它识别
/// 「用户主动停的」并落断点，调用方（engine）按它把任务标成已取消。
pub const ERR_CANCELLED: &str = "已取消";

/// 续传锚点：上次停下时记下的断点。
#[derive(Debug, Clone, Default)]
pub struct FtpResume {
    /// 已落盘的字节数（断点位置）。
    pub done: u64,
    /// 断点时远端文件的修改时间（MDTM 原样字符串），没有记录为 None。
    pub modified: Option<String>,
}

/// 服务器对本次目标的声明。`SIZE` / `MDTM` 一到手就写进来——出错/取消路径下
/// 调用方也要拿它落断点。
#[derive(Debug, Clone, Default)]
pub struct FtpServerInfo {
    pub total: Option<u64>,
    pub modified: Option<String>,
}

/// 控制通道：一行命令 → 完整应答（多行应答读到终止行）。
struct Control {
    reader: BufReader<TcpStream>,
    stream: TcpStream,
}

#[derive(Debug)]
struct Reply {
    code: u16,
    lines: Vec<String>,
}

/// 应答行开头的三位状态码；不是「三个 ASCII 数字」开头就是 None。
///
/// **按字节取，不按字符切片**：早先写的 `line[..3]` 在多字节字符跨过第 3 个
/// 字节时（`"a中文"`，`中` 占第 2–4 字节）会 panic——服务器回一句话就能把
/// 下载线程炸掉。
fn leading_code(line: &str) -> Option<u16> {
    let b = line.as_bytes();
    let digits = b.get(..3)?;
    if !digits.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

impl Control {
    fn connect(host: &str, port: u16, timeout: Duration) -> Result<Self, String> {
        let stream = TcpStream::connect((host, port))
            .map_err(|e| format!("FTP 连接失败: {e}"))?;
        stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut c = Self { reader, stream };
        let greet = c.read_reply()?;
        if greet.code / 100 != 2 {
            return Err(format!("FTP 服务器拒绝连接: {greet:?}"));
        }
        Ok(c)
    }

    /// 读一条完整应答：`123-...` 开头的多行应答读到 `123 ...` 终止行。
    fn read_reply(&mut self) -> Result<Reply, String> {
        let mut lines = Vec::new();
        let mut code = None;
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| format!("FTP 读应答失败: {e}"))?;
            if n == 0 {
                return Err("FTP 连接在应答中关闭".into());
            }
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            // "150 Opening..." — 开头三个 ASCII 数字是状态码，第 4 字节 '-' 表示续行
            if code.is_none() {
                match leading_code(&line) {
                    Some(c) => {
                        code = Some(c);
                        let continued = line.as_bytes().get(3) == Some(&b'-');
                        lines.push(line);
                        if !continued {
                            break;
                        }
                    }
                    None => return Err(format!("FTP 应答格式异常: {line}")),
                }
            } else {
                lines.push(line.clone());
                // 终止行：code + 空格开头
                if line.as_bytes().get(3) == Some(&b' ') && leading_code(&line) == code {
                    break;
                }
            }
        }
        Ok(Reply { code: code.unwrap_or(0), lines })
    }

    fn command(&mut self, cmd: &str) -> Result<Reply, String> {
        // 一条命令一行：参数（路径、用户名、密码）里混进 CR/LF 就等于在同一
        // 条连接上追加第二条命令。URL 解析层基本不会放这种东西进来，但 FTP
        // 服务器本身就是对端，这里是成本最低的兜底——直接拒发。
        if cmd.chars().any(|c| c == '\r' || c == '\n') {
            return Err("FTP 命令参数含换行，已拒绝发送".into());
        }
        self.stream
            .write_all(format!("{cmd}\r\n").as_bytes())
            .map_err(|e| format!("FTP 发送命令失败: {e}"))?;
        self.read_reply()
    }

    /// PASSV 应答里的 `h1,h2,...,h6` → (ip, port)。
    fn parse_pasv(reply: &Reply) -> Result<(String, u16), String> {
        let text = reply.lines.last().unwrap_or(&String::new()).clone();
        let nums: Vec<u32> = text
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect();
        // 至少要有 6 个数字且都是 0-255（避免从时间戳之类的杂讯里凑）
        if nums.len() < 6 || nums.iter().any(|&n| n > 255) {
            return Err(format!("PASV 应答无法解析: {text}"));
        }
        let o = nums.len() - 6;
        let ip = format!("{}.{}.{}.{}", nums[o], nums[o + 1], nums[o + 2], nums[o + 3]);
        let port = (nums[o + 4] * 256 + nums[o + 5]) as u16;
        Ok((ip, port))
    }

    /// 打开被动数据通道。EPSV 优先（防火墙友好），失败退 PASV。
    fn open_data(&mut self, host: &str) -> Result<TcpStream, String> {
        let epsv = self.command("EPSV")?;
        if epsv.code == 229 {
            // "229 Entering Extended Passive Mode (|||port|)"
            let text = epsv.lines.last().cloned().unwrap_or_default();
            let port: u16 = text
                .split('(')
                .next_back()
                .and_then(|s| s.split('|').find(|p| !p.is_empty()))
                .and_then(|p| p.parse().ok())
                .ok_or_else(|| format!("EPSV 应答无法解析: {text}"))?;
            return TcpStream::connect((host, port)).map_err(|e| format!("FTP 数据连接失败: {e}"));
        }
        let pasv = self.command("PASV")?;
        if pasv.code != 227 {
            return Err(format!("服务器不支持被动模式: {pasv:?}"));
        }
        let (ip, port) = Self::parse_pasv(&pasv)?;
        // PASV 给的 IP 不可信（hijack 面小但存在）：连控制通道同 host 的端口。
        // 大多数服务器给的 IP 与控制通道一致；NAT 后会不同——那类环境本就
        // 需要网关级 FTP 支持，超出本实现的范围。
        let _ = ip;
        TcpStream::connect((host, port)).map_err(|e| format!("FTP 数据连接失败: {e}"))
    }
}

/// FTP URL 的解析结果（gate 已保证 scheme）。
pub struct FtpUrl {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    /// 服务器上的绝对或相对路径（保留原样，FTP 路径区分大小写）
    pub path: String,
}

pub fn parse_ftp_url(raw: &str) -> Result<FtpUrl, String> {
    let rest = raw
        .strip_prefix("ftp://")
        .ok_or_else(|| "不是 ftp:// 链接".to_string())?;
    // 先按第一个 '/' 切出 authority，再在它里面找凭据：反过来的话，路径里
    // 带 '@' 的文件（`ftp://h/f@v2.txt`）会被整段当成用户信息，主机名取错。
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    // path（含可选 query 丢弃）
    let path = path.split(['?', '#']).next().unwrap_or(&path).to_string();
    // userinfo：取**最后一个** '@'——RFC 3986 里用户名不允许出现 '@'，
    // 密码可以。早先取第一个，`user:p@ss@host` 会被拆成 `user` / `p` + `ss@host`。
    let (user, pass, hostport): (String, String, &str) = match authority.rsplit_once('@') {
        Some((userinfo, h)) => match userinfo.split_once(':') {
            Some((u, p)) => (u.to_string(), p.to_string(), h),
            None => (userinfo.to_string(), String::new(), h),
        },
        None => ("anonymous".to_string(), String::new(), authority),
    };
    let (host, port) = split_host_port(hostport)?;
    if host.is_empty() {
        return Err("FTP 链接缺少主机名".into());
    }
    Ok(FtpUrl { host: host.to_string(), port, user, pass, path })
}

/// `host:port` → (host, port)，默认 21。IPv6 字面量必须写成 `[...]:port`
/// （RFC 3986），否则 `2001:db8::1` 会被最后一个冒号拆成 `2001:db8:` + `1`。
fn split_host_port(s: &str) -> Result<(&str, u16), String> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']').ok_or("IPv6 地址缺少右括号 ]")?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        return match after.strip_prefix(':') {
            Some(p) => Ok((host, parse_port(p)?)),
            None if after.is_empty() => Ok((host, 21)),
            None => Err("FTP 地址格式非法".into()),
        };
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Ok((h, parse_port(p)?)),
        None => Ok((s, 21)),
    }
}

fn parse_port(p: &str) -> Result<u16, String> {
    p.parse::<u16>().map_err(|_| "FTP 端口非法".to_string())
}

/// 探测：SIZE + 认证。返回 (总字节, 服务器文件名)。
pub fn probe_ftp(raw: &str, timeout: Duration) -> Result<(Option<u64>, String), String> {
    let u = parse_ftp_url(raw)?;
    let mut c = Control::connect(&u.host, u.port, timeout)?;
    login(&mut c, &u.user, &u.pass)?;
    // 二进制模式：SIZE 的语义依赖 TYPE
    let type_ok = c.command("TYPE I")?.code == 200;
    let filename = u.path.rsplit('/').next().unwrap_or("file").to_string();
    let size = c.command(&format!("SIZE {}", u.path))?;
    let total = if size.code == 213 {
        size.lines
            .last()
            .and_then(|l| l.split_whitespace().next_back())
            .and_then(|s| s.parse::<u64>().ok())
    } else if type_ok {
        // 服务器不给 SIZE：尝试 LIST 取目录项里的文件长度
        list_size(&mut c, &u.host, &u.path)?
    } else {
        None
    };
    let _ = c.command("QUIT");
    Ok((total, crate::util::sanitize_filename(&filename)))
}

/// LIST 输出里找目标文件的长度（UNIX 风格第 5 列 / DOS 风格日期后的裸数字）。
fn list_size(c: &mut Control, host: &str, path: &str) -> Result<Option<u64>, String> {
    let dir = match path.rsplit_once('/') {
        Some((d, _)) if !d.is_empty() => d.to_string(),
        _ => "/".into(),
    };
    let name = path.rsplit('/').next().unwrap_or("").to_string();
    if name.is_empty() {
        return Ok(None);
    }
    let mut data = c.open_data(host)?;
    let list = c.command(&format!("LIST {dir}"))?;
    if list.code != 150 && list.code != 125 {
        return Ok(None);
    }
    let mut buf = String::new();
    let _ = data.read_to_string(&mut buf);
    let _ = c.read_reply(); // 226
    for line in buf.lines() {
        // UNIX: -rw-r--r-- 1 owner group 12345678 ... name
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 9 && cols.last() == Some(&name.as_str()) {
            if let Ok(sz) = cols[4].parse::<u64>() {
                return Ok(Some(sz));
            }
        }
    }
    Ok(None)
}

fn login(c: &mut Control, user: &str, pass: &str) -> Result<(), String> {
    let r = c.command(&format!("USER {user}"))?;
    if r.code == 331 {
        let r = c.command(&format!("PASS {pass}"))?;
        if r.code / 100 != 2 {
            return Err("FTP 登录被拒绝（用户名或密码错误）".into());
        }
    } else if r.code / 100 != 2 {
        return Err(format!("FTP 登录被拒绝: {r:?}"));
    }
    let _ = c.command("TYPE I");
    Ok(())
}

/// 远端文件的修改时间（`MDTM`），原样返回服务器给的时间串
/// （通常形如 `20261205183000`）。服务器不支持（5xx）、响应不合规 → None：
/// 探不到 ≠ 变了，不因缺席弃断点。
fn mtime_of(c: &mut Control, path: &str) -> Option<String> {
    let r = c.command(&format!("MDTM {path}")).ok()?;
    if r.code != 213 {
        return None;
    }
    let token = r.lines.last()?.split_whitespace().next_back()?;
    // 时间戳只有数字（个别服务器带小数秒）；别的形态不认，宁可当没有。
    if token.is_empty() || token.len() > 24 || !token.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    Some(token.to_string())
}

/// 断点还能不能用。`done == 0` 不是断点，谈不上失效。
///
/// 三种失效，任一命中即弃断点从头下：
/// - 断点记录比实际文件还长：文件被动过（截断、清理），记录不可信；
/// - 续传位置不小于远端声明的大小：远端文件换过了（变短）或本来就已下完；
/// - 远端修改时间与断点记录不一致：**同长度换文件只有这一种能发现**。
///   服务器不给 MDTM、或断点时没记到 → 无法判断，按未变处理。
fn resume_is_stale(
    done: u64,
    disk_len: u64,
    total: Option<u64>,
    recorded: Option<&str>,
    current: Option<&str>,
) -> bool {
    if done == 0 {
        return false;
    }
    if disk_len < done {
        return true;
    }
    if total.is_some_and(|t| done >= t) {
        return true;
    }
    matches!((recorded, current), (Some(a), Some(b)) if a != b)
}

/// 下载到 `target`（调用方已处理的临时文件路径）。
///
/// 续传以 `resume` 为准，先过 `resume_is_stale`；服务器拒绝 REST（响应非 350）
/// 时同样从头下——半截旧数据续在变化过的文件前面比重下更糟。`server_info`
/// 带出 SIZE / MDTM 的结果，取消/出错路径下调用方据此落断点。
/// 返回本次写入的最终字节数与服务器声明的总长。
pub fn download_ftp(
    raw: &str,
    target: &Path,
    resume: FtpResume,
    cancel: &std::sync::atomic::AtomicBool,
    rate_kb: u64,
    mut on_bytes: impl FnMut(u64) + Send,
    server_info: &mut FtpServerInfo,
) -> Result<(u64, Option<u64>), String> {
    use std::sync::atomic::Ordering;
    let u = parse_ftp_url(raw)?;
    let timeout = Duration::from_secs(30);
    let mut c = Control::connect(&u.host, u.port, timeout)?;
    login(&mut c, &u.user, &u.pass)?;

    let total = c
        .command(&format!("SIZE {}", u.path))?
        .lines
        .last()
        .and_then(|l| l.split_whitespace().next_back())
        .and_then(|s| s.parse::<u64>().ok());
    server_info.total = total;
    server_info.modified = mtime_of(&mut c, &u.path);

    // 断点自洽校验：长度、远端大小、远端修改时间三者任一对不上就弃断点。
    let disk_len = std::fs::metadata(target).map(|m| m.len()).unwrap_or(0);
    let mut start = resume.done;
    if resume_is_stale(
        start,
        disk_len,
        total,
        resume.modified.as_deref(),
        server_info.modified.as_deref(),
    ) {
        let _ = std::fs::remove_file(target);
        start = 0;
    }
    if start > 0 {
        let r = c.command(&format!("REST {start}"))?;
        if r.code != 350 {
            let _ = std::fs::remove_file(target);
            start = 0;
        }
    }
    // 从头下：旧临时文件整个丢掉。只覆盖前半截的话，新文件比旧的短时尾部
    // 会留一段旧数据的垃圾，而长度校验只数本次写入——成品就这么坏了。
    if start == 0 {
        let _ = std::fs::remove_file(target);
    }

    let mut data = c.open_data(&u.host)?;
    data.set_read_timeout(Some(timeout)).ok();
    let retr = c.command(&format!("RETR {}", u.path))?;
    if retr.code != 150 && retr.code != 125 {
        return Err(format!("FTP 服务器拒绝下载: {retr:?}"));
    }

    use std::io::{Seek, Write};
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(target)
        .map_err(|e| format!("创建文件失败: {e}"))?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start))
            .map_err(|e| format!("定位续传偏移失败: {e}"))?;
        // 断点之后若有残留尾巴（旧数据比记录的长），砍掉：不砍的话新数据
        // 写完后文件比远端的长，长度校验却只数本次写入——成品尾部带垃圾。
        if disk_len > start {
            file.set_len(start)
                .map_err(|e| format!("截断断点文件失败: {e}"))?;
        }
    }

    let mut written = start;
    let mut buf = [0u8; 256 * 1024];
    // 限速：1 秒滑窗（粗粒度足够——FTP 场景是阻塞线程，不影响其它任务）。
    let mut window_used: u64 = 0;
    let mut window_start = std::time::Instant::now();
    loop {
        if cancel.load(Ordering::SeqCst) {
            // 取消：已写字节留在临时文件，错误文本带 ERR_CANCELLED，
            // 断点元数据由调用方落（它知道 url 与断点文件格式）。
            let _ = file.flush();
            return Err(ERR_CANCELLED.into());
        }
        let n = data
            .read(&mut buf)
            .map_err(|e| format!("FTP 数据读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("写入失败: {e}"))?;
        written += n as u64;
        // 超预算按剩余窗补睡（阻塞线程专用，一次最多睡 1 秒）
        if rate_kb > 0 {
            window_used += n as u64;
            let budget = rate_kb.saturating_mul(1024).max(1);
            let elapsed = window_start.elapsed().as_millis() as u64;
            if elapsed < 1000 && window_used > budget {
                std::thread::sleep(std::time::Duration::from_millis(1000 - elapsed));
                window_start = std::time::Instant::now();
                window_used = 0;
            } else if elapsed >= 1000 {
                window_start = std::time::Instant::now();
                window_used = 0;
            }
        }
        on_bytes(written);
    }
    file.flush().ok();
    let end = c.read_reply()?;
    if end.code == 426 || end.code == 451 {
        return Err("FTP 传输被服务器中断".into());
    }
    // 服务器给了 SIZE 且长度不符：同 direct 的超额闸语义，不静默当成功
    if let Some(t) = total {
        if written != t {
            return Err(format!("大小校验失败：期望 {t} 字节，实际 {written} 字节"));
        }
    }
    Ok((written, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ftp_urls_with_userinfo_and_port() {
        let u = parse_ftp_url("ftp://user:pw@host.example:2121/dir/file.zip").unwrap();
        assert_eq!(u.host, "host.example");
        assert_eq!(u.port, 2121);
        assert_eq!(u.user, "user");
        assert_eq!(u.pass, "pw");
        assert_eq!(u.path, "/dir/file.zip");

        let anon = parse_ftp_url("ftp://host.example/file.iso").unwrap();
        assert_eq!(anon.user, "anonymous");
        assert_eq!(anon.port, 21);
        assert_eq!(anon.path, "/file.iso");

        // query/fragment 不进路径
        let q = parse_ftp_url("ftp://h/f.bin?x=1").unwrap();
        assert_eq!(q.path, "/f.bin");

        assert!(parse_ftp_url("http://h/x").is_err());
        assert!(parse_ftp_url("ftp:///").is_err());
    }

    /// URL 解析的三个边界：密码里的 `@`、路径里的 `@`、IPv6 字面量。
    #[test]
    fn parses_ftp_url_edge_cases() {
        // 密码里带 @：取最后一个 @ 做凭据分隔
        let u = parse_ftp_url("ftp://user:p@ss@host.example/dir/file.zip").unwrap();
        assert_eq!((u.user.as_str(), u.pass.as_str()), ("user", "p@ss"));
        assert_eq!(u.host, "host.example");
        assert_eq!(u.path, "/dir/file.zip");

        // 路径里带 @（无凭据）：不能被当成用户信息
        let u = parse_ftp_url("ftp://host.example/f@v2.txt").unwrap();
        assert_eq!(u.host, "host.example");
        assert_eq!(u.user, "anonymous");
        assert_eq!(u.path, "/f@v2.txt");
        // 有凭据时路径里的 @ 也只认第一个 '/' 之前的
        let u = parse_ftp_url("ftp://bob:hunter2@host.example/f@v2.txt").unwrap();
        assert_eq!((u.user.as_str(), u.pass.as_str()), ("bob", "hunter2"));
        assert_eq!(u.path, "/f@v2.txt");

        // IPv6 字面量：方括号形式，带端口 / 不带端口
        let u = parse_ftp_url("ftp://[2001:db8::1]:2121/dir/f.zip").unwrap();
        assert_eq!(u.host, "2001:db8::1");
        assert_eq!(u.port, 2121);
        let u = parse_ftp_url("ftp://u:p@[fe80::1%3]/f.zip").unwrap();
        assert_eq!(u.host, "fe80::1%3");
        assert_eq!(u.port, 21);
        // 方括号没闭合 / 右括号后面不是端口
        assert!(parse_ftp_url("ftp://[::1:2121/x").is_err());
        assert!(parse_ftp_url("ftp://[::1]junk/x").is_err());
        assert!(parse_ftp_url("ftp://h:99999/x").is_err(), "端口越界");
        assert!(parse_ftp_url("ftp://[::1]/x").is_ok());
    }

    #[test]
    fn leading_code_reads_ascii_digits_only() {
        assert_eq!(leading_code("150 Opening BINARY mode"), Some(150));
        assert_eq!(leading_code("227-"), Some(227));
        assert_eq!(leading_code("65535 x"), Some(655), "只取前三位");
        assert_eq!(leading_code("12"), None, "不足三位");
        assert_eq!(leading_code("12ab"), None, "第三位不是数字");
        assert_eq!(leading_code(""), None);
        // 多字节字符落在前三个字节里 / 跨过第 3 个字节：None，且不 panic
        assert_eq!(leading_code("a中文"), None, "`中` 跨过第 3 字节");
        assert_eq!(leading_code("中文 150"), None);
        assert_eq!(leading_code("15\u{1F600}"), None, "emoji 跨过第 3 字节");
    }

    /// 假的控制通道：服务端这头包成 Control，客户端那头交给测试读写。
    fn control_pair() -> (Control, TcpStream) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        // 两头都设读超时：测试里有「对端故意不回包」的用例，不能干等
        server
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let control = Control {
            reader: BufReader::new(server.try_clone().unwrap()),
            stream: server,
        };
        (control, client)
    }

    /// 服务器回一行「多字节字符跨过第 3 个字节」的数据：旧实现 `line[..3]`
    /// 会 panic，整个下载线程被一句话炸掉。现在必须报错返回。
    #[test]
    fn read_reply_survives_multibyte_garbage() {
        let (mut c, mut client) = control_pair();
        // "a中文"：`中` 占第 2–4 字节，第 3 个字节落在字符中间
        client
            .write_all(b"a\xE4\xB8\xAD\xE6\x96\x87 ok\r\n")
            .unwrap();
        let err = c.read_reply().unwrap_err();
        assert!(err.contains("应答格式异常"), "{err}");

        // 多行应答的续行里出现多字节字符：照常读到终止行
        client
            .write_all(b"150-\r\n\xE4\xB8\xAD\xE6\x96\x87\r\n150 done\r\n")
            .unwrap();
        let r = c.read_reply().unwrap();
        assert_eq!(r.code, 150);
        assert_eq!(r.lines.len(), 3);
        assert_eq!(r.lines.last().map(String::as_str), Some("150 done"));

        // 没有任何数字开头的垃圾（纯 UTF-8 污染/二进制）也只报错
        client.write_all(b"\xFF\xFE\x00\x01garbage\r\n").unwrap();
        assert!(c.read_reply().is_err());
    }

    /// 命令拼接闸：参数里带 CR/LF 的命令拒发，且**一个字节都不发到线上**。
    #[test]
    fn command_with_newline_is_refused_before_sending() {
        let (mut c, mut client) = control_pair();
        let err = c.command("USER bob\r\nDELE /important").unwrap_err();
        assert!(err.contains("换行"), "{err}");
        let err = c.command("RETR /a\nQUIT").unwrap_err();
        assert!(err.contains("换行"), "{err}");
        // 线上应当什么都没有：读会超时
        let mut buf = [0u8; 64];
        assert!(client.read(&mut buf).is_err(), "带换行的命令不应被发出");
        // 正常命令照常发出（带 \r\n 结尾）
        c.command("TYPE I").unwrap_err(); // 对端不回，读应答超时——命令本身已发出
        let n = client.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"TYPE I\r\n");
    }

    #[test]
    fn pasv_reply_parsing_rejects_noise() {
        let ok = Reply { code: 227, lines: vec!["227 Entering Passive Mode (192,168,1,10,200,5)".into()] };
        assert_eq!(Control::parse_pasv(&ok).unwrap(), ("192.168.1.10".into(), 51205));
        // 数字串被杂讯凑够 6 个但含 >255：拒
        let bad = Reply { code: 227, lines: vec!["227 x (1,2,3,4,999,5) y 7,8".into()] };
        assert!(Control::parse_pasv(&bad).is_err());
        // 少于 6 个数字：拒
        let few = Reply { code: 227, lines: vec!["227 (1,2,3)".into()] };
        assert!(Control::parse_pasv(&few).is_err());
    }

    /// 断点自洽校验：三种失效各一例，加上「探不到不等于变了」的放行。
    #[test]
    fn resume_breakpoint_is_validated() {
        let m = Some("20261201120000");
        // 全部吻合 → 可以续
        assert!(!resume_is_stale(500, 500, Some(1000), m, m));
        // 服务器不支持 MDTM / 断点时没记到 → 不因缺席弃断点
        assert!(!resume_is_stale(500, 500, Some(1000), None, None));
        assert!(!resume_is_stale(500, 500, Some(1000), None, m));
        assert!(!resume_is_stale(500, 500, Some(1000), m, None));
        // 服务器连 SIZE 都不给：只能靠长度与 MDTM 两条
        assert!(!resume_is_stale(500, 500, None, m, m));
        assert!(resume_is_stale(500, 500, None, m, Some("20261205120000")));

        // 远端文件被换（修改时间变了）——同长度换文件只有这条能发现
        assert!(resume_is_stale(500, 500, Some(1000), m, Some("20261202080000")));
        // 远端变短：续传位置不在文件范围内了
        assert!(resume_is_stale(500, 500, Some(400), m, m));
        // 本来就已下完（记录与远端等长）：不算断点，重下
        assert!(resume_is_stale(1000, 1000, Some(1000), m, m));
        // 实际文件比记录短：文件被截断过
        assert!(resume_is_stale(500, 200, Some(1000), m, m));
        // 实际文件比记录长不算失效（残留尾巴会在续传前被砍掉）
        assert!(!resume_is_stale(500, 900, Some(1000), m, m));

        // 零字节不是断点
        assert!(!resume_is_stale(0, 0, Some(1000), None, Some("20261205000000")));
        assert!(!resume_is_stale(0, 0, Some(0), m, Some("other")));
    }
}
