//! 订阅用量采集：与仓库根目录的 quota.py 同口径（字段、顺延规则、缓存策略都对齐）。
//!
//! - Claude：statusline 脚本（deploy/claude-statusline-capture.py）写在 `<配置目录>/agent-deck-rate-limits.json` 的 rate_limits。
//! - Codex：`~/.codex` 里最近 rollout（`.jsonl` 或完工后的 `.jsonl.zst`）最后一条 token_count 事件的 rate_limits。
//! - Antigravity：调本机 language server 的 GetUserStatus（只连 127.0.0.1，令牌取自 daemon/hub_*.json，仅在进程内使用，
//!   不打印、不落盘、不上报；返回的账号信息一律不读，只取套餐名与各模型组的额度）。
//!
//! 重置时间一律取来源给的实测值，不写死任何周期锚点；过期窗口的处理见 [`roll_window`]。任何一步失败都返回空。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use crate::antigravity::parse_ts;
use crate::scan::{expand_user, pid_alive, FileCache, Source};

const CLAUDE_FILE: &str = "agent-deck-rate-limits.json";
const AGY_TTL: Duration = Duration::from_secs(30);
const AGY_FAIL_TTL: Duration = Duration::from_secs(15);
const AGY_TIMEOUT: Duration = Duration::from_secs(2);
const AGY_MAX_BYTES: u64 = 2 * 1024 * 1024;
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
        QuotaState { codex: FileCache::new(), agy: HashMap::new() }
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

/// 过期的窗口：旧快照里的用量不再有意义，已用记 0。est=true 且 resets_at 为空 = 当前没有进行中的窗口。
pub fn make_window(key: &str, label: &str, used: Option<f64>, resets_ms: Option<i64>, length_s: Option<f64>, now_ms: i64) -> Window {
    let (resets_at, est) = roll_window(resets_ms, length_s, now_ms);
    Window { key: key.into(), label: label.into(), used: if est { Some(0.0) } else { used }, resets_at, est }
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
    for (key, label, length) in [("five_hour", "5 小时", 5.0 * 3600.0), ("seven_day", "7 天", 7.0 * 86400.0)] {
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
    let best = best?;
    let mut wins = codex_windows(&best.rl, now_ms);
    if wins.is_empty() {
        return None;
    }
    wins.truncate(MAX_WINDOWS);
    Some(Body { plan: str_of(best.rl.get("plan_type")), at: best.at, windows: wins })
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
            Some("codex") => (codex_quota(&root, now_ms, &mut st.codex), label_of("Codex")),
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
        assert_eq!((w.used, w.resets_at, w.est), (Some(0.0), None, true));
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
        assert!(b.windows[1].est && b.windows[1].resets_at.unwrap() > NOW && b.windows[1].used == Some(0.0));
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
        assert_eq!((b2.windows[0].used, b2.windows[0].resets_at, b2.windows[0].est), (Some(0.0), None, true));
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
        assert_eq!((b2.windows[0].used, b2.windows[0].resets_at, b2.windows[0].est), (Some(0.0), None, true));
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
}
