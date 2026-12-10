//! 订阅用量采集：与仓库根目录的 quota.py 同口径（字段、顺延规则、缓存策略都对齐）。
//!
//! - Claude：statusline 脚本（deploy/claude-statusline-capture.py）写在 `<配置目录>/agent-deck-rate-limits.json` 的 rate_limits；
//!   Claude App 不执行 statusLine，由定时任务经 deploy/claude-usage-write.py 写同一个文件。
//! - Codex：优先让本机 `codex app-server` 查询账号的限额（实时；只用 Codex 自己的登录态，这里不读取也不保存任何令牌，只取限额数字）；
//!   找不到 codex、查询失败或结果超过 5 分钟时，回退到 `~/.codex` 里最近 rollout（`.jsonl` 或完工后的 `.jsonl.zst`）
//!   最后一条 token_count 事件的 rate_limits。实时查询在后台线程里刷新，采集函数只读缓存（`--once` 例外：等一次刷新完成）。
//! - Antigravity：调本机 language server 的 GetUserStatus（只连 127.0.0.1，令牌取自 daemon/hub_*.json，仅在进程内使用，
//!   不打印、不落盘、不上报；返回的账号信息一律不读，只取套餐名与各模型组的额度）。
//!
//! 重置时间一律取来源给的实测值，不写死任何周期锚点；过期窗口的处理见 [`roll_window`]。任何一步失败都返回空。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

use crate::antigravity::parse_ts;
use crate::scan::{expand_user, pid_alive, FileCache, Source};

const CLAUDE_FILE: &str = "agent-deck-rate-limits.json";
const AGY_TTL: Duration = Duration::from_secs(30);
const AGY_FAIL_TTL: Duration = Duration::from_secs(15);
const AGY_TIMEOUT: Duration = Duration::from_secs(2);
const AGY_MAX_BYTES: u64 = 2 * 1024 * 1024;
const CODEX_LIVE_TTL: Duration = Duration::from_secs(60); // 实时查询成功后多久再刷新
const CODEX_LIVE_STALE: Duration = Duration::from_secs(300); // 实时结果超过这么久就不用了（回退 rollout 快照）
const CODEX_LIVE_FAIL_TTL: Duration = Duration::from_secs(120); // 失败后多久再试
const CODEX_LIVE_TIMEOUT: Duration = Duration::from_secs(15); // 整次查询（启动、握手、读取）的总超时
const CODEX_LIVE_MAX_BYTES: usize = 1024 * 1024;
const CODEX_LIVE_MAX_LINE: usize = 256 * 1024;
const CODEX_MAC_BIN: &str = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex";
const CODEX_TAIL: usize = 256 * 1024;
const CODEX_FILES: usize = 6;
const MAX_WINDOWS: usize = 8;
/// 不超过这个长度的窗口是“从首次使用起算”的，过期后没有可信的下一个重置时间
const SHORT_WINDOW_SECS: f64 = 86400.0;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Window {
    pub key: String,
    pub label: String,
    pub used: Option<f64>,
    pub resets_at: Option<i64>,
    pub est: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Quota {
    pub id: String,
    pub label: String,
    pub plan: Option<String>,
    pub at: i64,
    pub windows: Vec<Window>,
}

/// 不带 id / label 的主体（各来源采集函数的返回）
struct Body {
    plan: Option<String>,
    at: i64,
    windows: Vec<Window>,
}

#[derive(Clone)]
pub struct CodexLimits {
    at: i64,
    rl: Value,
}

/// 跨轮缓存：Codex 各 rollout 的解析结果（按 mtime/size），Antigravity 接口结果（按时间）
pub struct QuotaState {
    codex: FileCache<Option<CodexLimits>>,
    agy: HashMap<String, (Instant, Option<Body2>)>,
    /// Codex 实时查询的缓存，按档位目录；后台刷新线程持有同一个 Arc
    live: HashMap<String, Arc<Mutex<Live>>>,
    /// 单次模式：采集时等一次实时刷新完成（常驻模式只读缓存，不等）
    wait_live: bool,
}

#[derive(Default)]
struct Live {
    best: Option<CodexLimits>,
    ok_at: Option<Instant>,
    fail_until: Option<Instant>,
    running: bool,
    /// 最近一次失败的类型名（不带 stderr / 请求内容）
    err: Option<&'static str>,
}

/// agy 缓存里存的不带 id 的主体（Body 不 Clone，另存一份可克隆的）
#[derive(Clone)]
struct Body2 {
    plan: Option<String>,
    at: i64,
    windows: Vec<Window>,
}

impl QuotaState {
    pub fn new() -> Self {
        QuotaState { codex: FileCache::new(), agy: HashMap::new(), live: HashMap::new(), wait_live: false }
    }

    pub fn wait_live(&mut self) {
        self.wait_live = true;
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round_ties_even() / 100.0
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite() && n.abs() < 1e15)
}

fn pct(v: Option<&Value>) -> Option<f64> {
    num(v).map(|n| round2(n.clamp(0.0, 1000.0)))
}

/// 秒级时间戳 → 毫秒；0 / 缺失视为没有（同 Python `int(sec * 1000) if sec else None`）
fn secs_to_ms(v: Option<&Value>) -> Option<i64> {
    num(v).filter(|s| *s != 0.0).map(|s| (s * 1000.0) as i64)
}

/// 重置时间已过时：长窗口（周窗口等）按自身长度顺延到未来；短窗口或长度未知则没有进行中的窗口（None）。
/// 返回 (新的重置时间, 是否过期推算)。
pub fn roll_window(resets_ms: Option<i64>, length_s: Option<f64>, now_ms: i64) -> (Option<i64>, bool) {
    let Some(r) = resets_ms else { return (None, false) };
    if r > now_ms {
        return (Some(r), false);
    }
    match length_s {
        Some(l) if l > SHORT_WINDOW_SECS => {
            let step = (l * 1000.0) as i64;
            // 异常大的窗口长度 / 时间戳会溢出 i64：算不出就当没有进行中的窗口
            let next = now_ms
                .checked_sub(r)
                .map(|d| d / step + 1)
                .and_then(|k| k.checked_mul(step))
                .and_then(|x| r.checked_add(x));
            (next, true)
        }
        _ => (None, true),
    }
}

/// 过期的窗口：旧快照里的用量不再有意义，且不知道真实用量（可能在别处用过），已用记 None。
/// est=true 且 resets_at 为空 = 没有可信的重置时间。
pub fn make_window(key: &str, label: &str, used: Option<f64>, resets_ms: Option<i64>, length_s: Option<f64>, now_ms: i64) -> Window {
    let (resets_at, est) = roll_window(resets_ms, length_s, now_ms);
    Window { key: key.into(), label: label.into(), used: if est { None } else { used }, resets_at, est }
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

// ---------------------------------------------------------------- Claude

fn claude_quota(cfg: &Path, now_ms: i64) -> Option<Body> {
    let raw: Value = serde_json::from_slice(&fs::read(cfg.join(CLAUDE_FILE)).ok()?).ok()?;
    let rl = raw.get("rate_limits")?.as_object()?;
    let at = raw.get("at").filter(|v| v.is_number())?.as_f64()? as i64;
    let mut wins = Vec::new();
    for (key, label, length) in [("five_hour", "5 小时", 5.0 * 3600.0), ("seven_day", "7 天", 7.0 * 86400.0), ("seven_day_fable", "7 天 · Fable", 7.0 * 86400.0)] {
        if let Some(w) = rl.get(key).filter(|w| w.is_object()) {
            wins.push(make_window(key, label, pct(w.get("used_percentage")), secs_to_ms(w.get("resets_at")), Some(length), now_ms));
        }
    }
    if let Some(sp) = rl.get("spend_limit").filter(|w| w.is_object()) {
        let length = match sp.get("period").and_then(Value::as_str) {
            Some("daily") => Some(86400.0),
            Some("weekly") => Some(7.0 * 86400.0),
            _ => None,
        };
        wins.push(make_window("spend_limit", "费用上限", pct(sp.get("used_percentage")), secs_to_ms(sp.get("resets_at")), length, now_ms));
    }
    if wins.is_empty() {
        return None;
    }
    wins.truncate(MAX_WINDOWS);
    Some(Body { plan: str_of(raw.get("plan")), at, windows: wins })
}

// ---------------------------------------------------------------- Codex

fn codex_windows(rl: &Value, now_ms: i64) -> Vec<Window> {
    let mut wins = Vec::new();
    for (key, default_label) in [("primary", "5 小时"), ("secondary", "7 天")] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else { continue };
        let minutes = num(w.get("window_minutes")).filter(|m| *m != 0.0);
        let label = match minutes {
            Some(m) if m < 60.0 => format!("{} 分钟", m.trunc() as i64),
            Some(m) if m < 2880.0 => format!("{} 小时", (m / 60.0).floor() as i64),
            Some(m) => format!("{} 天", (m / 1440.0).round_ties_even() as i64),
            None => default_label.to_owned(),
        };
        wins.push(make_window(key, &label, pct(w.get("used_percent")), secs_to_ms(w.get("resets_at")), minutes.map(|m| m * 60.0), now_ms));
    }
    wins
}

/// 文件尾部最后 CODEX_TAIL 字节左右（丢掉被截断的半行）。.zst 流式解压，只保留尾部。
fn read_tail(path: &Path, size: u64) -> io::Result<Vec<u8>> {
    let is_zst = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".zst"));
    if is_zst {
        use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
        // 一个 .zst 可以由多个帧拼接而成（StreamingDecoder 只解一帧），逐帧解到文件结束，同 Python 的 zstd.open
        let mut src = io::BufReader::new(File::open(path)?);
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 1 << 20];
        while !src.fill_buf()?.is_empty() {
            let mut dec = match ruzstd::decoding::StreamingDecoder::new(&mut src) {
                Ok(d) => d,
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => {
                    io::copy(&mut (&mut src).take(u64::from(length)), &mut io::sink())?;
                    continue;
                }
                Err(e) => return Err(io::Error::other(e)), // 坏帧或尾部垃圾：整份按读不了处理，同 Python（ZstdError）
            };
            loop {
                let n = dec.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 2 * CODEX_TAIL {
                    buf.drain(..buf.len() - 2 * CODEX_TAIL);
                }
            }
        }
        if buf.len() >= 2 * CODEX_TAIL {
            let cut = buf.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
            buf.drain(..cut);
        }
        return Ok(buf);
    }
    let mut f = File::open(path)?;
    let mut buf = Vec::new();
    if size > CODEX_TAIL as u64 {
        f.seek(SeekFrom::Start(size - CODEX_TAIL as u64))?;
        let mut rest = Vec::new();
        f.read_to_end(&mut rest)?;
        let cut = rest.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        buf.extend_from_slice(&rest[cut..]);
    } else {
        f.read_to_end(&mut buf)?;
    }
    Ok(buf)
}

/// 账号级的限额快照（limit_id 缺省或为 codex）且至少有一个窗口。按模型单列的额度（如 limit_id=codex_xxx）
/// 和 primary/secondary 都为空的快照跳过，免得盖掉更早的有效快照。同 Python 的 _codex_usable。
fn codex_usable(rl: Option<&Value>) -> bool {
    let Some(rl) = rl.filter(|r| r.is_object()) else { return false };
    match rl.get("limit_id") {
        None | Some(Value::Null) => {}
        Some(v) if v.as_str() == Some("codex") => {}
        Some(_) => return false,
    }
    ["primary", "secondary"].iter().any(|k| rl.get(*k).is_some_and(Value::is_object))
}

fn codex_last_limits(path: &Path, size: u64, _prev: Option<(u64, &Option<CodexLimits>)>) -> io::Result<Option<CodexLimits>> {
    // 读不了（坏的 / 未写完的 .zst 等）按“没有快照”缓存到文件变化为止，同 Python；
    // 返回 Err 会让 FileCache 不缓存，每轮重新整份解压并把“跳过文件”计数刷高
    let Ok(data) = read_tail(path, size) else { return Ok(None) };
    for ln in data.split(|b| *b == b'\n').rev() {
        if !ln.windows(11).any(|w| w == b"rate_limits") {
            continue;
        }
        let Ok(o) = serde_json::from_slice::<Value>(ln) else { continue };
        let Some(p) = o.get("payload").filter(|p| p.is_object()) else { continue };
        if p.get("type").and_then(Value::as_str) == Some("token_count") && codex_usable(p.get("rate_limits")) {
            if let Some(at) = o.get("timestamp").and_then(Value::as_str).and_then(parse_ts).filter(|a| *a != 0) {
                return Ok(Some(CodexLimits { at, rl: p["rate_limits"].clone() }));
            }
        }
    }
    Ok(None)
}

fn is_rollout(name: &str) -> bool {
    name.starts_with("rollout-") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
}

/// 目录树里的 rollout 文件，带 (mtime 纳秒, 文件名)；深度限制防止异常目录结构
/// 不跟随符号链接，只收普通文件；类型取自目录项，只对 rollout 文件 stat（每轮都会走一遍整棵树）。
/// 与 Python 的 _walk_rollouts 口径一致。
fn walk_rollouts(dir: &Path, depth: u8, out: &mut Vec<((i64, String), PathBuf)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            if depth > 0 {
                walk_rollouts(&e.path(), depth - 1, out);
            }
        } else if t.is_file() {
            let name = e.file_name().to_string_lossy().into_owned();
            if is_rollout(&name) {
                let Ok(m) = e.metadata() else { continue };
                out.push(((m.mtime() * 1_000_000_000 + m.mtime_nsec(), name), e.path()));
            }
        }
    }
}

/// 最近有写入的 rollout：sessions/ 与 archived_sessions/ 里各取修改时间最近的几个。
/// 按 mtime 而不是日期目录挑——被 resume 的旧会话会把最新的限额快照写进旧日期目录。
fn codex_recent_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        let mut found = Vec::new();
        walk_rollouts(&root.join(sub), 4, &mut found);
        found.sort_by(|a, b| b.0.cmp(&a.0));
        out.extend(found.into_iter().take(CODEX_FILES).map(|(_, p)| p));
    }
    out
}

fn codex_quota(root: &Path, now_ms: i64, cache: &mut FileCache<Option<CodexLimits>>) -> Option<Body> {
    let mut best: Option<CodexLimits> = None;
    for f in codex_recent_files(root) {
        let Ok(m) = fs::metadata(&f) else { continue };
        if let Some(Some(r)) = cache.get(&f, &m, codex_last_limits) {
            if best.as_ref().is_none_or(|b| r.at > b.at) {
                best = Some(r);
            }
        }
    }
    codex_body(&best?, now_ms)
}

fn codex_body(best: &CodexLimits, now_ms: i64) -> Option<Body> {
    let mut wins = codex_windows(&best.rl, now_ms);
    if wins.is_empty() {
        return None;
    }
    wins.truncate(MAX_WINDOWS);
    Some(Body { plan: str_of(best.rl.get("plan_type")), at: best.at, windows: wins })
}

// ---- Codex 实时查询：本机 `codex app-server` 的 account/rateLimits/read

fn is_exec(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// codex 可执行文件：DECK_CODEX_BIN（设置了就只认它，路径无效即没有实时来源）→ PATH 里的 codex → macOS ChatGPT 桌面应用内置的。
fn codex_bin() -> Option<PathBuf> {
    let env = std::env::var_os("DECK_CODEX_BIN").map(|v| v.to_string_lossy().trim().to_owned());
    find_codex(env.as_deref(), std::env::var_os("PATH").as_deref(), Path::new(CODEX_MAC_BIN))
}

fn find_codex(env_bin: Option<&str>, path: Option<&std::ffi::OsStr>, mac_bin: &Path) -> Option<PathBuf> {
    if let Some(v) = env_bin.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v)).filter(|p| is_exec(p));
    }
    let from_path = path.and_then(|p| std::env::split_paths(p).map(|d| d.join("codex")).find(|c| is_exec(c)));
    from_path.or_else(|| Some(mac_bin.to_path_buf()).filter(|p| is_exec(p)))
}

/// account/rateLimits/read 的 result → 与 rollout 的 rate_limits 同形的 {primary, secondary, plan_type}。
/// 只取账号级的 codex 额度（rateLimitsByLimitId.codex，或 limitId 缺省/为 codex 的 rateLimits），其它字段（credits、账号信息等）一律丢弃。
fn codex_live_parse(result: &Value) -> Option<Value> {
    let top = result.get("rateLimits").filter(|v| v.is_object());
    let rl = match result.get("rateLimitsByLimitId").and_then(|m| m.get("codex")).filter(|v| v.is_object()) {
        Some(r) => r,
        None => {
            let t = top?;
            if !matches!(t.get("limitId"), None | Some(Value::Null)) && t.get("limitId").and_then(Value::as_str) != Some("codex") {
                return None;
            }
            t
        }
    };
    let mut out = serde_json::Map::new();
    for key in ["primary", "secondary"] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else { continue };
        let Some(used) = num(w.get("usedPercent")) else { continue };
        out.insert(
            key.into(),
            json!({"used_percent": used, "window_minutes": w.get("windowDurationMins"), "resets_at": w.get("resetsAt")}),
        );
    }
    if out.is_empty() {
        return None;
    }
    let plan = str_of(rl.get("planType")).or_else(|| str_of(top.and_then(|t| t.get("planType"))));
    out.insert("plan_type".into(), plan.map_or(Value::Null, Value::String));
    Some(Value::Object(out))
}

/// 子进程 stdout 的按行读取：总字节与单行长度有上限，带截止时间（poll 等待，不另起线程）。
struct Lines {
    out: ChildStdout,
    deadline: Instant,
    buf: Vec<u8>,
    total: usize,
}

impl Lines {
    fn next(&mut self) -> Result<Vec<u8>, &'static str> {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let rest = self.buf.split_off(i + 1);
                let mut line = std::mem::replace(&mut self.buf, rest);
                line.pop();
                return if line.len() > CODEX_LIVE_MAX_LINE { Err("TooLarge") } else { Ok(line) };
            }
            if self.buf.len() > CODEX_LIVE_MAX_LINE {
                return Err("TooLarge");
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("Timeout");
            }
            let mut pfd = libc::pollfd { fd: self.out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = (left.as_millis() + 1).min(i32::MAX as u128) as libc::c_int;
            // SAFETY: pfd 是栈上的有效 pollfd，只传 1 个
            let r = unsafe { libc::poll(&mut pfd, 1, ms) };
            if r < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err("Io");
            }
            if r == 0 {
                continue; // 交给上面的截止时间检查
            }
            let mut tmp = [0u8; 65536];
            let n = match self.out.read(&mut tmp) {
                Ok(0) => return Err("Eof"),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err("Io"),
            };
            self.total += n;
            if self.total > CODEX_LIVE_MAX_BYTES {
                return Err("TooLarge");
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }

    /// 等 id=rid 的响应，其它行（通知等）忽略；返回 result。
    fn response(&mut self, rid: i64) -> Result<Value, &'static str> {
        loop {
            let line = self.next()?;
            let Ok(o) = serde_json::from_slice::<Value>(&line) else { continue };
            if o.get("id").and_then(Value::as_i64) == Some(rid) {
                if o.get("error").is_some() {
                    return Err("Rpc");
                }
                return Ok(o.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }
}

/// 子进程守卫：无论成功、失败还是 panic，都关 stdin、terminate（必要时 kill）并 wait 回收，不留僵尸。
struct Reaper(Child);

impl Drop for Reaper {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        // SAFETY: 向自己刚启动、尚未回收的子进程发 SIGTERM
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        for _ in 0..40 {
            match self.0.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 启动 `<codex> app-server`，握手后读一次限额；返回 codex_live_parse 的结果。失败只返回错误类型名。
/// argv 列表启动、stderr 丢弃、不设置令牌类环境变量。
fn codex_live_query(bin: &Path, home: Option<&Path>, timeout: Duration) -> Result<Value, &'static str> {
    let deadline = Instant::now() + timeout;
    let mut cmd = Command::new(bin);
    cmd.arg("app-server").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    // 默认目录不继承本进程的 CODEX_HOME：实时查询与回退的 rollout 快照必须是同一个档位目录（同一个账号）
    match home {
        Some(h) => cmd.env("CODEX_HOME", h),
        None => cmd.env_remove("CODEX_HOME"),
    };
    let mut child = Reaper(cmd.spawn().map_err(|_| "Spawn")?);
    let mut stdin = child.0.stdin.take().ok_or("Io")?;
    let out = child.0.stdout.take().ok_or("Io")?;
    let mut lines = Lines { out, deadline, buf: Vec::new(), total: 0 };
    let mut send = |o: Value| -> Result<(), &'static str> {
        let mut b = o.to_string().into_bytes();
        b.push(b'\n');
        stdin.write_all(&b).and_then(|_| stdin.flush()).map_err(|_| "Io")
    };
    send(json!({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent-deck", "title": "Agent Deck", "version": "0.1.0"}}}))?;
    lines.response(1)?;
    send(json!({"method": "initialized"}))?;
    send(json!({"id": 2, "method": "account/rateLimits/read"}))?;
    let result = lines.response(2)?;
    codex_live_parse(&result).ok_or("Shape")
}

fn lock(m: &Mutex<Live>) -> MutexGuard<'_, Live> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// 实时缓存里的结果（≤5 分钟）。缓存过期（>60 秒）且没有刷新在跑、不在失败冷却期时，起一个后台线程刷新
/// （`wait` 时等它跑完再返回）；常驻模式从不等待查询。`find` 只在需要刷新时才调用：找不到 codex 就没有实时来源。
fn codex_live(entry: &Arc<Mutex<Live>>, home: Option<PathBuf>, wait: bool, find: impl FnOnce() -> Option<PathBuf>) -> Option<CodexLimits> {
    let now = Instant::now();
    let spawn = {
        let mut g = lock(entry);
        let fresh = g.ok_at.is_some_and(|t| now.duration_since(t) < CODEX_LIVE_TTL);
        let cooling = g.fail_until.is_some_and(|t| now < t);
        if fresh || g.running || cooling {
            None
        } else {
            let bin = find();
            g.running = bin.is_some();
            if bin.is_none() {
                // 找不到 codex：同样进入冷却，免得每次采集都重新扫一遍 PATH
                g.fail_until = Some(now + CODEX_LIVE_FAIL_TTL);
                g.err = Some("NotFound");
            }
            bin
        }
    };
    if let Some(bin) = spawn {
        let e = Arc::clone(entry);
        let run = move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| codex_live_query(&bin, home.as_deref(), CODEX_LIVE_TIMEOUT))).unwrap_or(Err("Panic"));
            let mut g = lock(&e);
            g.running = false;
            let t = Instant::now();
            match r {
                Ok(rl) => {
                    g.best = Some(CodexLimits { at: now_ms(), rl });
                    g.ok_at = Some(t);
                    g.fail_until = None;
                    g.err = None;
                }
                Err(name) => {
                    g.fail_until = Some(t + CODEX_LIVE_FAIL_TTL);
                    g.err = Some(name);
                }
            }
        };
        match std::thread::Builder::new().name("codex-live".into()).spawn(run) {
            Ok(h) if wait => {
                let _ = h.join();
            }
            Ok(_) => {}
            Err(_) => lock(entry).running = false,
        }
    }
    let g = lock(entry);
    match (&g.best, g.ok_at) {
        (Some(b), Some(t)) if Instant::now().duration_since(t) <= CODEX_LIVE_STALE => Some(b.clone()),
        _ => None,
    }
}

/// 先看实时缓存（≤5 分钟），有就用；否则回退到 rollout 快照。
fn codex_best(root: &Path, now_ms: i64, st: &mut QuotaState) -> Option<Body> {
    let entry = Arc::clone(st.live.entry(root.to_string_lossy().into_owned()).or_default());
    let home = (root != expand_user("~/.codex")).then(|| root.to_path_buf());
    codex_live(&entry, home, st.wait_live, codex_bin).and_then(|l| codex_body(&l, now_ms)).or_else(|| codex_quota(root, now_ms, &mut st.codex))
}

// ---------------------------------------------------------------- Antigravity

/// daemon/hub_*.json 里本机 language server 的 http 端口与令牌。
/// 只信当前用户自己的文件，且进程还活着：令牌只会发给本机 127.0.0.1 上这个仍在运行的进程。
fn agy_endpoint(root: &Path) -> Option<(u16, String)> {
    let rd = fs::read_dir(root.join("daemon")).ok()?;
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("hub_") && n.ends_with(".json")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    // SAFETY: getuid 无参数、无副作用
    let me = unsafe { libc::getuid() };
    for (_, f) in files.into_iter().take(3) {
        let Ok(m) = fs::metadata(&f) else { continue };
        if m.uid() != me {
            continue;
        }
        let Ok(h) = fs::read(&f).map_err(drop).and_then(|b| serde_json::from_slice::<Value>(&b).map_err(drop)) else { continue };
        let port = h.get("httpPort").and_then(Value::as_u64).filter(|p| (1..65536).contains(p));
        let tok = h.get("csrfToken").and_then(Value::as_str).filter(|t| {
            !t.is_empty() && t.len() <= 128 && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        });
        let pid = h.get("pid").and_then(Value::as_i64).filter(|p| *p > 0);
        if let (Some(port), Some(tok), Some(pid)) = (port, tok, pid) {
            if pid_alive(pid) {
                return Some((port as u16, tok.to_owned()));
            }
        }
    }
    None
}

fn agy_family(label: &str) -> String {
    label.split_whitespace().next().unwrap_or("?").chars().take(24).collect()
}

/// GetUserStatus 的返回 → 用量主体。只取套餐名与各模型的 quotaInfo；账号信息（姓名、邮箱、头像）不读。
/// quotaInfo 里缺 remainingFraction 表示 0（protobuf JSON 省略零值），即已用尽。
fn agy_parse(status: &Value, now_ms: i64) -> Option<Body2> {
    let us = status.get("userStatus")?.as_object()?;
    let plan = us
        .get("userTier")
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| us.get("planStatus").and_then(|p| p.get("planInfo")).and_then(|p| p.get("planName")).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(str::to_owned);
    let models = us.get("cascadeModelConfigData").and_then(|c| c.get("clientModelConfigs")).and_then(Value::as_array);
    // (重置时间, 剩余比例) → 该组的模型系列名；保持出现顺序，最后统一排序
    type Group = ((Option<i64>, f64), Vec<String>);
    let mut groups: Vec<Group> = Vec::new();
    for m in models.into_iter().flatten() {
        let Some(qi) = m.get("quotaInfo").and_then(Value::as_object) else { continue };
        let Some(label) = m.get("label").and_then(Value::as_str) else { continue };
        let reset = qi.get("resetTime").and_then(Value::as_str).and_then(parse_ts);
        let frac = num(qi.get("remainingFraction"));
        if reset.is_none() && frac.is_none() && qi.contains_key("remainingFraction") {
            continue;
        }
        let key = (reset, frac.unwrap_or(0.0));
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(agy_family(label)),
            None => groups.push((key, vec![agy_family(label)])),
        }
    }
    groups.sort_by(|a, b| {
        let (ar, br) = (a.0 .0, b.0 .0);
        ar.is_none().cmp(&br.is_none()).then(ar.unwrap_or(0).cmp(&br.unwrap_or(0))).then(a.0 .1.total_cmp(&b.0 .1))
    });
    let mut wins = Vec::new();
    for ((reset, frac), fams) in groups {
        let mut uniq: Vec<&String> = fams.iter().collect();
        uniq.sort();
        uniq.dedup();
        let mut label = uniq[0];
        for f in &uniq {
            if fams.iter().filter(|x| x == f).count() > fams.iter().filter(|x| *x == label).count() {
                label = f;
            }
        }
        let used = round2((1.0 - frac).clamp(0.0, 1.0) * 100.0);
        let key = format!("g{}", wins.len());
        if reset.is_some_and(|r| r <= now_ms) {
            wins.push(make_window(&key, label, Some(used), reset, None, now_ms));
        } else {
            wins.push(Window { key, label: label.clone(), used: Some(used), resets_at: reset, est: false });
        }
    }
    if wins.is_empty() {
        return None;
    }
    wins.truncate(MAX_WINDOWS);
    Some(Body2 { plan, at: now_ms, windows: wins })
}

fn agy_fetch(root: &Path, now_ms: i64) -> Option<Body2> {
    let (port, tok) = agy_endpoint(root)?;
    // 不跟随重定向：令牌头只发给 127.0.0.1 上的这一个端口
    let agent = ureq::AgentBuilder::new().timeout(AGY_TIMEOUT).redirects(0).build();
    let resp = agent
        .post(&format!("http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetUserStatus"))
        .set("Content-Type", "application/json")
        .set("Connect-Protocol-Version", "1")
        .set("X-Codeium-Csrf-Token", &tok)
        .send_string(&json!({"metadata": {"ideName": "antigravity", "extensionName": "antigravity", "locale": "en"}}).to_string())
        .ok()?; // 不打印错误详情，避免把请求头带进日志
    if resp.status() != 200 {
        return None;
    }
    let mut body = Vec::new();
    resp.into_reader().take(AGY_MAX_BYTES + 1).read_to_end(&mut body).ok()?;
    if body.len() as u64 > AGY_MAX_BYTES {
        return None;
    }
    agy_parse(&serde_json::from_slice::<Value>(&body).ok()?, now_ms)
}

fn agy_quota(root: &Path, now_ms: i64, cache: &mut HashMap<String, (Instant, Option<Body2>)>) -> Option<Body> {
    let key = root.to_string_lossy().into_owned();
    if let Some((deadline, b)) = cache.get(&key) {
        if Instant::now() < *deadline {
            return b.clone().map(|b| Body { plan: b.plan, at: b.at, windows: b.windows });
        }
    }
    let r = agy_fetch(root, now_ms);
    cache.insert(key, (Instant::now() + if r.is_some() { AGY_TTL } else { AGY_FAIL_TTL }, r.clone()));
    r.map(|b| Body { plan: b.plan, at: b.at, windows: b.windows })
}

// ---------------------------------------------------------------- 汇总

/// 按档位配置汇总各订阅的用量。Claude 目录取第一个档位的 id；kind=codex / antigravity 各自一个。
pub fn collect(sources: &[Source], now_ms: i64, st: &mut QuotaState) -> Vec<Quota> {
    let mut out = Vec::new();
    let mut seen_dirs: Vec<&str> = Vec::new();
    for s in sources {
        let root = expand_user(&s.dir);
        let label_of = |dflt: &str| s.label.as_str().filter(|l| !l.is_empty()).unwrap_or(dflt).to_owned();
        let (body, label) = match s.kind.as_deref() {
            Some("antigravity") => (agy_quota(&root, now_ms, &mut st.agy), label_of("Antigravity")),
            Some("codex") => (codex_best(&root, now_ms, st), label_of("Codex")),
            _ => {
                // 缺省或未知 kind 都按 Claude 目录处理（与 scan 一致）
                if seen_dirs.contains(&s.dir.as_str()) {
                    continue;
                }
                seen_dirs.push(&s.dir);
                let label = if s.dir.trim_end_matches('/') == "~/.claude" { "Claude".to_owned() } else { label_of("Claude") };
                (claude_quota(&root, now_ms), label)
            }
        };
        if let Some(b) = body {
            out.push(Quota { id: s.id.clone(), label, plan: b.plan, at: b.at, windows: b.windows });
        }
    }
    // 所有 codex 档位共用一份缓存：整轮结束后再清掉本轮没看到的文件，避免多个 codex 档位互相清空
    st.codex.sweep();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;

    fn src(id: &str, dir: &str, kind: Option<&str>) -> Source {
        Source {
            id: id.into(),
            label: Value::String(id.into()),
            dir: dir.into(),
            entry: Value::Null,
            model_label: None,
            kind: kind.map(str::to_owned),
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("deck-push-quota-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn roll_rules() {
        // 未过期：原样
        assert_eq!(roll_window(Some(NOW + 1000), Some(604800.0), NOW), (Some(NOW + 1000), false));
        // 周窗口过期：顺延到未来，严格大于 now
        let (r, est) = roll_window(Some(NOW - 10 * 86_400_000), Some(604800.0), NOW);
        assert!(est && r.unwrap() > NOW && r.unwrap() - NOW <= 604_800_000);
        // 刚好等于 now 也算过期
        assert!(roll_window(Some(NOW), Some(604800.0), NOW).0.unwrap() > NOW);
        // 短窗口 / 长度未知：没有进行中的窗口
        assert_eq!(roll_window(Some(NOW - 1), Some(18000.0), NOW), (None, true));
        assert_eq!(roll_window(Some(NOW - 1), None, NOW), (None, true));
        assert_eq!(roll_window(None, Some(604800.0), NOW), (None, false));
        let w = make_window("k", "l", Some(80.0), Some(NOW - 1), Some(18000.0), NOW);
        assert_eq!((w.used, w.resets_at, w.est), (None, None, true));
    }

    #[test]
    fn claude_file() {
        let d = tmp("claude");
        let at = NOW - 60_000;
        let f = json!({"at": at, "rate_limits": {
            "five_hour": {"used_percentage": 23.456, "resets_at": (NOW + 3_600_000) / 1000},
            "seven_day": {"used_percentage": 41.2, "resets_at": (NOW - 86_400_000) / 1000},
            "junk": 1}});
        fs::write(d.join(CLAUDE_FILE), f.to_string()).unwrap();
        let b = claude_quota(&d, NOW).unwrap();
        assert_eq!(b.at, at);
        assert_eq!(b.windows.len(), 2);
        assert_eq!((b.windows[0].used, b.windows[0].est), (Some(23.46), false));
        assert!(b.windows[1].est && b.windows[1].resets_at.unwrap() > NOW && b.windows[1].used.is_none());
        // 订阅按模型单列的周额度（Fable）：紧跟在 7 天之后
        let f2 = json!({"at": at, "rate_limits": {
            "seven_day": {"used_percentage": 88, "resets_at": (NOW + 86_400_000) / 1000},
            "seven_day_fable": {"used_percentage": 18, "resets_at": (NOW + 86_400_000) / 1000}}});
        fs::write(d.join(CLAUDE_FILE), f2.to_string()).unwrap();
        let b2 = claude_quota(&d, NOW).unwrap();
        let keys: Vec<&str> = b2.windows.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(keys, ["seven_day", "seven_day_fable"]);
        assert_eq!((b2.windows[1].label.as_str(), b2.windows[1].used, b2.windows[1].est), ("7 天 · Fable", Some(18.0), false));
        fs::write(d.join(CLAUDE_FILE), f.to_string()).unwrap();
        assert!(claude_quota(&d.join("nope"), NOW).is_none());
        fs::write(d.join(CLAUDE_FILE), "坏的").unwrap();
        assert!(claude_quota(&d, NOW).is_none());
        fs::write(d.join(CLAUDE_FILE), json!({"at": at, "rate_limits": {}}).to_string()).unwrap();
        assert!(claude_quota(&d, NOW).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    fn rollout(d: &Path, rel: &str, lines: &[Value]) -> PathBuf {
        let p = d.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        p
    }

    fn tc(ts: &str, p5: f64, p7: f64, reset5: i64, reset7: i64) -> Value {
        json!({"timestamp": ts, "payload": {"type": "token_count", "rate_limits": {
            "primary": {"used_percent": p5, "window_minutes": 300, "resets_at": reset5},
            "secondary": {"used_percent": p7, "window_minutes": 10080, "resets_at": reset7},
            "plan_type": "plus"}}})
    }

    #[test]
    fn codex_latest_snapshot() {
        let d = tmp("codex");
        let now_s = NOW / 1000;
        rollout(&d, "sessions/2026/12/01/rollout-2026-12-01T01-00-00-a.jsonl", &[tc("2027-01-15T07:00:00.000Z", 10.0, 20.0, now_s + 100, now_s + 200_000)]);
        rollout(&d, "sessions/2026/12/09/rollout-2026-12-09T09-00-00-b.jsonl", &[
            json!({"timestamp": "2027-01-15T08:00:00.000Z", "payload": {"type": "message"}}),
            tc("2027-01-15T08:00:01.000Z", 30.0, 40.0, now_s + 5000, now_s + 300_000),
            json!({"timestamp": "2027-01-15T08:00:02.000Z", "payload": {"type": "token_count", "rate_limits": null}}),
            // 空快照与按模型单列的额度都不能盖掉前面账号级的快照
            json!({"timestamp": "2027-01-15T08:00:03.000Z", "payload": {"type": "token_count", "rate_limits": {"limit_id": "codex", "primary": null, "secondary": null}}}),
            json!({"timestamp": "2027-01-15T08:00:04.000Z", "payload": {"type": "token_count", "rate_limits": {"limit_id": "codex_spark",
                "primary": {"used_percent": 99.0, "window_minutes": 300, "resets_at": now_s + 100}}}}),
        ]);
        let mut c = FileCache::new();
        let b = codex_quota(&d, NOW, &mut c).unwrap();
        assert_eq!(b.plan.as_deref(), Some("plus"));
        assert_eq!((b.windows[0].label.as_str(), b.windows[0].used), ("5 小时", Some(30.0)));
        assert_eq!((b.windows[1].label.as_str(), b.windows[1].used), ("7 天", Some(40.0)));
        // 窗口过期：5 小时没有进行中的窗口，7 天顺延
        let late = NOW + 400_000_000;
        let b2 = codex_quota(&d, late, &mut c).unwrap();
        assert_eq!((b2.windows[0].used, b2.windows[0].resets_at, b2.windows[0].est), (None, None, true));
        assert!(b2.windows[1].resets_at.unwrap() > late);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn codex_picks_by_mtime_not_date_dir() {
        let d = tmp("codex-mtime");
        let now_s = NOW / 1000;
        // 6 个较新日期目录的会话，各报 10%
        for i in 0..6 {
            rollout(&d, &format!("sessions/2026/12/0{}/rollout-2026-12-0{}T01-00-00-n{i}.jsonl", i + 1, i + 1), &[tc("2027-01-15T07:00:00.000Z", 10.0, 10.0, now_s + 100, now_s + 200_000)]);
        }
        // 较旧日期目录里的会话被 resume，写入了更晚的快照 90%，且 mtime 最新
        std::thread::sleep(Duration::from_millis(20));
        rollout(&d, "sessions/2026/11/01/rollout-2026-11-01T01-00-00-old.jsonl", &[tc("2027-01-15T09:00:00.000Z", 90.0, 90.0, now_s + 100, now_s + 200_000)]);
        let mut c = FileCache::new();
        let b = codex_quota(&d, NOW, &mut c).unwrap();
        assert_eq!(b.windows[0].used, Some(90.0));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn codex_walk_skips_symlinks_and_deep_dirs() {
        let d = tmp("codex-walk");
        let now_s = NOW / 1000;
        let real = rollout(&d, "sessions/2026/12/01/rollout-2026-12-01T01-00-00-a.jsonl", &[tc("2027-01-15T07:00:00.000Z", 10.0, 10.0, now_s + 100, now_s + 200_000)]);
        let out = rollout(&d, "elsewhere/rollout-x.jsonl", &[tc("2027-01-15T09:00:00.000Z", 90.0, 90.0, now_s + 100, now_s + 200_000)]);
        std::os::unix::fs::symlink(out.parent().unwrap(), d.join("sessions/2026/12/02")).unwrap(); // 符号链接目录不跟随
        std::os::unix::fs::symlink(&out, d.join("sessions/2026/12/01/rollout-link.jsonl")).unwrap(); // 符号链接文件不收
        rollout(&d, "sessions/a/b/c/d/e/rollout-deep.jsonl", &[tc("2027-01-15T09:00:00.000Z", 80.0, 80.0, now_s + 100, now_s + 200_000)]); // 超出深度（同 Python）
        assert_eq!(codex_recent_files(&d), vec![real]);
        let mut c = FileCache::new();
        assert_eq!(codex_quota(&d, NOW, &mut c).unwrap().windows[0].used, Some(10.0));
        let _ = fs::remove_dir_all(&d);
    }

    /// 手造一个最小的 zstd 帧：raw block，内容原样
    fn raw_frame(line: &str) -> Vec<u8> {
        assert!((256..65_791).contains(&line.len()));
        let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0x60]; // magic + FHD(single segment, FCS 2 字节，值 = 长度 - 256)
        frame.extend_from_slice(&((line.len() - 256) as u16).to_le_bytes());
        // block header：last=1，type=raw(0)，size
        let bh = ((line.len() as u32) << 3) | 1;
        frame.extend_from_slice(&bh.to_le_bytes()[..3]);
        frame.extend_from_slice(line.as_bytes());
        frame
    }

    #[test]
    fn codex_zst_multi_frame_reads_last_frame() {
        let d = tmp("zst-multi");
        let a = tc("2027-01-15T08:00:01.000Z", 5.0, 6.0, NOW / 1000 + 100, NOW / 1000 + 200_000).to_string() + "\n";
        let b = tc("2027-01-15T09:00:01.000Z", 55.0, 66.0, NOW / 1000 + 100, NOW / 1000 + 200_000).to_string() + "\n";
        let mut data = raw_frame(&a);
        data.extend_from_slice(&[0x50, 0x2A, 0x4D, 0x18, 3, 0, 0, 0, 1, 2, 3]); // 夹一个 skippable 帧
        data.extend(raw_frame(&b));
        let p = d.join("sessions/2026/12/09/rollout-2026-12-09T09-00-00-m.jsonl.zst");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &data).unwrap();
        let mut c = FileCache::new();
        let q = codex_quota(&d, NOW, &mut c).unwrap();
        assert_eq!(q.windows[0].used, Some(55.0));
        // 坏文件按“没有快照”缓存，不算读取失败
        let bad = d.join("sessions/2026/12/09/rollout-bad.jsonl.zst");
        fs::write(&bad, b"not zstd").unwrap();
        assert!(matches!(codex_last_limits(&bad, 8, None), Ok(None)));
        // 有效帧之后跟着垃圾：整份按读不了处理，同 Python（ZstdError）
        let mut tail = raw_frame(&b);
        tail.extend_from_slice(b"garbage-trailing");
        let g = d.join("sessions/2026/12/09/rollout-garbage.jsonl.zst");
        fs::write(&g, &tail).unwrap();
        assert!(read_tail(&g, tail.len() as u64).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn codex_reads_zst_and_ignores_garbage() {
        let d = tmp("zst");
        let line = tc("2027-01-15T08:00:01.000Z", 5.0, 6.0, NOW / 1000 + 100, NOW / 1000 + 200_000).to_string() + "\n";
        let frame = raw_frame(&line);
        let p = d.join("sessions/2026/12/09/rollout-2026-12-09T09-00-00-z.jsonl.zst");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &frame).unwrap();
        fs::write(d.join("sessions/2026/12/09/rollout-2026-12-09T10-00-00-bad.jsonl.zst"), b"not zstd").unwrap();
        let mut c = FileCache::new();
        let b = codex_quota(&d, NOW, &mut c).unwrap();
        assert_eq!(b.windows[0].used, Some(5.0));
        assert!(codex_quota(&d.join("empty"), NOW, &mut c).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    fn status() -> Value {
        json!({"userStatus": {"name": "不读", "email": "不读", "userTier": {"name": "Google AI Pro"},
            "cascadeModelConfigData": {"clientModelConfigs": [
                {"label": "Gemini 4 Neon (High)", "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2027-01-20T13:17:45Z"}},
                {"label": "Orchestrator (Neon)", "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2027-01-20T13:17:45Z"}},
                {"label": "Gemini 4 Carbon", "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2027-01-20T13:17:45Z"}},
                {"label": "Claude Opus 5.5 (Low)", "quotaInfo": {"remainingFraction": 1, "resetTime": "2027-01-15T09:48:14Z"}},
                {"label": "无额度模型"},
                {"label": "用尽", "quotaInfo": {"resetTime": "2027-01-18T00:00:00Z"}}]}}})
    }

    #[test]
    fn agy_groups_and_exhausted() {
        let now = parse_ts("2027-01-15T04:00:00Z").unwrap();
        let b = agy_parse(&status(), now).unwrap();
        assert_eq!(b.plan.as_deref(), Some("Google AI Pro"));
        let got: Vec<(String, Option<f64>)> = b.windows.iter().map(|w| (w.label.clone(), w.used)).collect();
        // 按重置时间升序：Claude(1/15) → 用尽(1/18) → Gemini(1/20)
        assert_eq!(got, vec![("Claude".into(), Some(0.0)), ("用尽".into(), Some(100.0)), ("Gemini".into(), Some(90.0))]);
        assert_eq!(b.windows[2].key, "g2");
        // 重置时间已过：没有进行中的窗口
        let b2 = agy_parse(&status(), parse_ts("2027-01-16T00:00:00Z").unwrap()).unwrap();
        assert_eq!((b2.windows[0].used, b2.windows[0].resets_at, b2.windows[0].est), (None, None, true));
        assert!(agy_parse(&json!({"userStatus": {}}), now).is_none());
        assert!(agy_parse(&json!([]), now).is_none());
    }

    #[test]
    fn agy_endpoint_rejects_dead_pid_and_bad_token() {
        let d = tmp("agy");
        fs::create_dir_all(d.join("daemon")).unwrap();
        let w = |v: Value| fs::write(d.join("daemon/hub_1.json"), v.to_string()).unwrap();
        let me = i64::from(std::process::id() as i32);
        w(json!({"pid": me, "httpPort": 58563, "csrfToken": "abc-123"}));
        assert_eq!(agy_endpoint(&d).map(|e| e.0), Some(58563));
        w(json!({"pid": 2_000_000_000, "httpPort": 58563, "csrfToken": "abc-123"}));
        assert!(agy_endpoint(&d).is_none());
        w(json!({"pid": me, "httpPort": 0, "csrfToken": "abc"}));
        assert!(agy_endpoint(&d).is_none());
        w(json!({"pid": me, "httpPort": 1000, "csrfToken": "a b\r\nHost: x"}));
        assert!(agy_endpoint(&d).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn collect_by_sources() {
        let d = tmp("collect");
        let claude = d.join("claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join(CLAUDE_FILE), json!({"at": NOW, "rate_limits": {"five_hour": {"used_percentage": 1, "resets_at": NOW / 1000 + 60}}}).to_string()).unwrap();
        let dir = claude.to_string_lossy().into_owned();
        let sources = vec![src("app", &dir, None), src("cli", &dir, None), src("x", "/nonexistent/dir", Some("other"))];
        let mut st = QuotaState::new();
        let q = collect(&sources, NOW, &mut st);
        assert_eq!(q.len(), 1); // 同目录只出一份，用第一个档位的 id；未知 kind 按 Claude 目录处理，同目录并入第一个
        assert_eq!((q[0].id.as_str(), q[0].label.as_str()), ("app", "app"));
        let _ = fs::remove_dir_all(&d);
    }

    // ---------------------------------------------------------------- Codex 实时查询（假 codex，不依赖真实 codex 与网络）

    // 用 POSIX sh 写：CI 的 rust:alpine 镜像里没有 python3。sleep 用 exec 替换本进程，SIGTERM 直接打到同一个 pid，不留孤儿
    const FAKE: &str = r#"#!/bin/sh
d=$(dirname "$0")
mode=$(cat "$d/mode")
if [ -n "${CODEX_HOME+x}" ]; then h="\"$CODEX_HOME\""; else h=null; fi
printf '{"argv": ["%s"], "home": %s}\n' "$*" "$h" >> "$d/log"
echo $$ > "$d/pid"
while IFS= read -r ln; do
  [ "$mode" = hang ] && exec sleep 60
  id=$(printf '%s\n' "$ln" | sed -n 's/^.*"id":\([0-9][0-9]*\).*$/\1/p')
  case "$ln" in
    *'"method":"initialize"'*)
      echo '{"method":"note/x","params":{}}'
      echo "{\"id\":$id,\"result\":{\"userAgent\":\"fake\"}}" ;;
    *'"method":"account/rateLimits/read"'*)
      if [ "$mode" = garbage ]; then
        echo 'not json'; head -c 300000 /dev/zero | tr '\0' x; echo; continue
      fi
      printf '{"id":%s,"result":%s}\n' "$id" "$(cat "$d/result")"
      exec sleep 30 ;;
  esac
done
"#;

    fn codex_rl() -> Value {
        json!({"limitId": "codex",
            "primary": {"usedPercent": 0, "windowDurationMins": 300, "resetsAt": NOW / 1000 + 3600},
            "secondary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": NOW / 1000 + 86400},
            "planType": "plus", "credits": {"balance": "9"}})
    }

    fn live_result() -> Value {
        let mut spark = codex_rl();
        spark["limitId"] = json!("codex_spark");
        spark["primary"] = json!({"usedPercent": 77, "windowDurationMins": 300, "resetsAt": 1});
        json!({"rateLimits": codex_rl(), "rateLimitsByLimitId": {"codex": codex_rl(), "codex_spark": spark}})
    }

    fn fake(d: &Path, mode: &str, result: &Value) -> PathBuf {
        let p = d.join("codex");
        fs::write(&p, FAKE).unwrap();
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        fs::write(d.join("mode"), mode).unwrap();
        fs::write(d.join("result"), result.to_string()).unwrap();
        p
    }

    fn launches(d: &Path) -> usize {
        fs::read_to_string(d.join("log")).map_or(0, |s| s.lines().count())
    }

    fn reaped(d: &Path) -> bool {
        let pid: i32 = fs::read_to_string(d.join("pid")).unwrap().trim().parse().unwrap();
        // SAFETY: 信号 0 只探测进程是否存在
        unsafe { libc::kill(pid, 0) == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
    }

    fn age(e: &Arc<Mutex<Live>>, secs: u64) {
        let mut g = lock(e);
        // 开机不久的主机上单调时钟可能不够往回减：减不动就记为“从没成功过”，对 TTL / 过期判断等价于足够旧
        g.ok_at = g.ok_at.and_then(|t| t.checked_sub(Duration::from_secs(secs)));
    }

    #[test]
    fn live_parse() {
        let r = codex_live_parse(&live_result()).unwrap();
        assert_eq!(r["plan_type"], "plus");
        assert!(!r.to_string().contains("credits"));
        let wins = codex_windows(&r, NOW);
        let got: Vec<_> = wins.iter().map(|w| (w.key.as_str(), w.label.as_str(), w.used, w.est)).collect();
        assert_eq!(got, vec![("primary", "5 小时", Some(0.0), false), ("secondary", "7 天", Some(100.0), false)]);
        assert_eq!(wins[0].resets_at, Some((NOW / 1000 + 3600) * 1000));
        // 没有 by-id：用 rateLimits（limitId 为空或 codex）
        assert!(codex_live_parse(&json!({"rateLimits": codex_rl()})).is_some());
        let mut nolid = codex_rl();
        nolid["limitId"] = Value::Null;
        assert!(codex_live_parse(&json!({"rateLimits": nolid})).is_some());
        // 按模型单列的额度不当账号级
        let mut spark = codex_rl();
        spark["limitId"] = json!("codex_spark");
        assert!(codex_live_parse(&json!({"rateLimits": spark})).is_none());
        // 畸形 / 缺窗口
        for bad in [json!(null), json!([]), json!({}), json!({"rateLimits": {"limitId": "codex"}}),
                    json!({"rateLimits": {"primary": {"usedPercent": "x"}}}), json!({"rateLimitsByLimitId": {"codex": "x"}})] {
            assert!(codex_live_parse(&bad).is_none(), "{bad}");
        }
        let r = codex_live_parse(&json!({"rateLimits": {"primary": {"usedPercent": 5, "windowDurationMins": 45, "resetsAt": NOW / 1000 + 5}}})).unwrap();
        assert_eq!(codex_windows(&r, NOW)[0].label, "45 分钟");
        assert!(r["plan_type"].is_null());
    }

    #[test]
    fn live_find_codex() {
        let d = tmp("findcodex");
        let bin = d.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let none = d.join("none");
        assert!(find_codex(None, Some(bin.as_os_str()), &none).is_none());
        let exe = fake(&bin, "ok", &json!({}));
        assert_eq!(find_codex(None, Some(bin.as_os_str()), &none), Some(exe.clone()));
        assert_eq!(find_codex(Some(exe.to_str().unwrap()), None, &none), Some(exe.clone()));
        assert!(find_codex(Some("/nonexistent/codex"), Some(bin.as_os_str()), &exe).is_none()); // 设置了就只认它
        assert_eq!(find_codex(Some(""), None, &exe), Some(exe.clone())); // 空串视为没设置，落到 macOS 内置路径
        fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        assert!(find_codex(None, Some(bin.as_os_str()), &none).is_none()); // 不可执行
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn live_query_and_cache_with_fake_codex() {
        let d = tmp("livefake");
        let home = d.join("home");
        let b = fake(&d, "ok", &live_result());
        // 正常查询，CODEX_HOME 传给子进程，子进程已回收
        let r = codex_live_query(&b, Some(&home), Duration::from_secs(10)).unwrap();
        assert_eq!((r["primary"]["used_percent"].as_f64(), r["secondary"]["used_percent"].as_f64()), (Some(0.0), Some(100.0)));
        let log: Value = serde_json::from_str(fs::read_to_string(d.join("log")).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(log, json!({"argv": ["app-server"], "home": home.to_str().unwrap()}));
        assert!(reaped(&d));
        let _ = fs::remove_file(d.join("log"));

        // 超时：被杀掉且回收
        fake(&d, "hang", &json!({}));
        let t0 = Instant::now();
        assert_eq!(codex_live_query(&b, None, Duration::from_secs(1)).unwrap_err(), "Timeout");
        assert!(t0.elapsed() < Duration::from_secs(8));
        assert!(reaped(&d));
        // 单行超过上限
        fake(&d, "garbage", &json!({}));
        assert_eq!(codex_live_query(&b, None, Duration::from_secs(10)).unwrap_err(), "TooLarge");
        assert!(reaped(&d));
        // 非账号级额度：视为失败
        fake(&d, "ok", &json!({"rateLimits": {"limitId": "codex_spark", "primary": {"usedPercent": 9}}}));
        assert_eq!(codex_live_query(&b, None, Duration::from_secs(10)).unwrap_err(), "Shape");
        let _ = fs::remove_file(d.join("log"));

        // 缓存：TTL 内不重复启动；过 60 秒后台刷新、期间仍返回旧值；超过 5 分钟视为没有；失败后 120 秒内不重试
        fake(&d, "ok", &live_result());
        let e: Arc<Mutex<Live>> = Arc::default();
        let find = || Some(b.clone());
        let l = codex_live(&e, None, true, find).unwrap();
        assert_eq!(codex_body(&l, NOW).unwrap().plan.as_deref(), Some("plus"));
        assert!((l.at - now_ms()).abs() < 5000);
        assert!(codex_live(&e, None, true, find).is_some());
        assert_eq!(launches(&d), 1);
        age(&e, 61);
        assert!(codex_live(&e, None, true, find).is_some());
        assert_eq!(launches(&d), 2);
        age(&e, 301);
        fake(&d, "garbage", &json!({}));
        assert!(codex_live(&e, None, true, find).is_none());
        assert_eq!(launches(&d), 3);
        assert!(codex_live(&e, None, true, find).is_none());
        assert_eq!(launches(&d), 3);
        assert_eq!(lock(&e).err, Some("TooLarge"));

        // 不等待模式：首次返回 None 并在后台刷新，采集函数不阻塞
        fake(&d, "ok", &live_result());
        let e2: Arc<Mutex<Live>> = Arc::default();
        assert!(codex_live(&e2, None, false, find).is_none());
        for _ in 0..100 {
            if !lock(&e2).running {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(codex_live(&e2, None, false, find).is_some());
        // 找不到 codex：没有实时来源，也不留下“刷新中”
        let e3: Arc<Mutex<Live>> = Arc::default();
        assert!(codex_live(&e3, None, true, || None).is_none());
        assert!(!lock(&e3).running);
        assert_eq!(lock(&e3).err, Some("NotFound"));
        // 冷却期内不再查找
        assert!(codex_live(&e3, None, true, || panic!("冷却期内不该再找 codex")).is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
