//! Antigravity 会话采集：与仓库根目录的 antigravity.py 同口径，只读 `~/.gemini/antigravity`。
//!
//! - `conversation_summaries.db`：标题、工作区、最后修改时间、运行状态、父会话（子 agent）、创建时间（raw_summary）。
//! - `annotations/<id>.pbtxt`：含 `archived:true` 的会话已归档，不上报。
//! - `conversations/<id>.db`：gen_metadata 里的模型名；steps 里最近的工具调用名与 toolSummary。
//!
//! SQLite 全程只读；任何一步失败都退回空值，不影响其它档位。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::scan::FileCache;

pub const LIVE_SECS: f64 = 90.0;
const STEP_TOOL_CALL: i64 = 132; // steps.step_type：一次工具调用
const MAX_ROWS: i64 = 300;
const MODEL_PREFIXES: [&[u8]; 5] = [b"gemini", b"claude", b"gpt", b"qwen", b"deepseek"];

/// 单个会话库里取到的细节
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Detail {
    pub model: Option<String>,
    pub tool: Option<String>,
    pub reply: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Conv {
    pub id: String,
    pub title: String,
    pub start: i64,
    pub last: i64,
    pub project: String,
    pub parent: String,
    pub agent_name: String,
    /// "working" | "stopped" | "idle"
    pub status: &'static str,
    pub detail: Detail,
}

pub struct Group {
    pub lead: Conv,
    pub agents: Vec<Conv>,
}

// ---------------------------------------------------------------- 解析小工具

fn civil_days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// '2026-12-09 03:03:05.81449+00:00' / '2026-12-09T03:03:05Z' → 毫秒时间戳；不认识返回 None
pub fn parse_ts(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    let num = |a: usize, n: usize| -> Option<i64> {
        let part = b.get(a..a + n)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(part).ok()?.parse().ok()
    };
    let sep = |i: usize, c: u8| b.get(i) == Some(&c);
    if !(sep(4, b'-') && sep(7, b'-') && (sep(10, b' ') || sep(10, b'T')) && sep(13, b':') && sep(16, b':')) {
        return None;
    }
    let (y, mo, d, h, mi, sec) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    // 同 Python datetime.fromisoformat：日期必须真实存在（没有 2 月 31 日），秒不允许 60
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = match mo {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if y < 1 || !(1..=12).contains(&mo) || !(1..=mdays).contains(&d) || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let mut i = 19;
    let mut ms = 0i64;
    if sep(i, b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return None;
        }
        let mut frac = [b'0'; 3];
        for (k, c) in b[start..i].iter().take(3).enumerate() {
            frac[k] = *c;
        }
        ms = std::str::from_utf8(&frac).ok()?.parse().ok()?;
    }
    let mut off = 0i64;
    match b.get(i) {
        None => {}
        Some(b'Z') if i + 1 == b.len() => {}
        Some(&c @ (b'+' | b'-')) if b.len() == i + 6 && sep(i + 3, b':') => {
            let (oh, om) = (num(i + 1, 2)?, num(i + 4, 2)?);
            // 同 Python：时区偏移的小时 0..23、分钟 0..59
            if oh > 23 || om > 59 {
                return None;
            }
            off = (oh * 3600 + om * 60) * if c == b'-' { -1 } else { 1 };
        }
        _ => return None,
    }
    Some(((civil_days(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec - off) * 1000) + ms)
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| char::from(c).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 工作区 URI 列表（JSON 文本）里第一个能取出目录名的；没有则 "antigravity"
pub fn project_of(workspace_uris: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(workspace_uris).unwrap_or(serde_json::Value::Null);
    for u in v.as_array().into_iter().flatten().filter_map(|u| u.as_str()) {
        // 同 Python urlparse：带 :// 的取主机之后的路径；不带的（裸目录名 / 相对路径）整串当路径
        let path = match u.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("", |i| &rest[i..]),
            None => u,
        };
        let path = path.split(['?', '#']).next().unwrap_or("");
        if let Some(name) = pct_decode(path).rsplit('/').find(|s| !s.is_empty()) {
            return name.to_owned();
        }
    }
    "antigravity".into()
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let (mut r, mut sh) = (0u64, 0u32);
    loop {
        let x = *b.get(*i)?;
        *i += 1;
        r |= u64::from(x & 0x7F).checked_shl(sh)?;
        sh += 7;
        if x < 0x80 {
            return Some(r);
        }
        if sh > 63 {
            return None;
        }
    }
}

/// raw_summary（protobuf）顶层第 7 个字段是创建时间 Timestamp{seconds}；解析失败返回 None
pub fn created_ms(raw: &[u8]) -> Option<i64> {
    let mut i = 0;
    while i < raw.len() {
        let key = varint(raw, &mut i)?;
        let (field, wire) = (key >> 3, key & 7);
        match wire {
            0 => {
                varint(raw, &mut i)?;
            }
            2 => {
                let n = usize::try_from(varint(raw, &mut i)?).ok()?;
                let sub = raw.get(i..i.checked_add(n)?);
                if field == 7 {
                    let sub = sub?;
                    let mut j = 0;
                    while j < sub.len() {
                        let k2 = varint(sub, &mut j)?;
                        if k2 >> 3 == 1 && k2 & 7 == 0 {
                            let sec = varint(sub, &mut j)?;
                            return (1_000_000_000..4_000_000_000).contains(&sec).then(|| sec as i64 * 1000);
                        }
                        if k2 & 7 != 0 {
                            return None;
                        }
                        varint(sub, &mut j)?;
                    }
                    return None;
                }
                i += n;
            }
            1 => i += 8,
            5 => i += 4,
            _ => return None,
        }
    }
    None
}

// ---------------------------------------------------------------- 会话库细节

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-'
}

/// 同 Python `(?:gemini|claude|gpt|qwen|deepseek)-[\w.\-]*\d[\w.\-]*` 的首个匹配
pub fn find_model(data: &[u8]) -> Option<String> {
    for i in 0..data.len() {
        for p in MODEL_PREFIXES {
            if data[i..].starts_with(p) && data.get(i + p.len()) == Some(&b'-') {
                let mut e = i + p.len() + 1;
                while data.get(e).copied().is_some_and(is_word) {
                    e += 1;
                }
                if data[i + p.len() + 1..e].iter().any(u8::is_ascii_digit) {
                    return Some(String::from_utf8_lossy(&data[i..e]).into_owned());
                }
            }
        }
    }
    None
}

/// 同 Python `call_\d+[^a-z]{1,6}([a-z][a-z_]{2,39})` 的首个匹配的分组
pub fn find_tool(data: &[u8]) -> Option<String> {
    let mut from = 0;
    while let Some(off) = data[from..].windows(5).position(|w| w == b"call_") {
        let s = from + off + 5;
        from = s;
        let Some(e) = data[s..].iter().position(u8::is_ascii_lowercase).map(|p| s + p) else { continue };
        let lead = data[s..e].iter().take_while(|c| c.is_ascii_digit()).count();
        let span = e - s;
        if lead == 0 || span < 2 || span - lead.min(span - 1) > 6 {
            continue;
        }
        let run = data[e + 1..].iter().take_while(|c| c.is_ascii_lowercase() || **c == b'_').count();
        if run < 2 {
            continue;
        }
        return Some(String::from_utf8_lossy(&data[e..e + 1 + run.min(39)]).into_owned());
    }
    None
}

/// 同 Python `"toolSummary":"((?:[^"\\]|\\.)*)"`：返回解码后的字符串；解码失败返回 None
pub fn find_summary(data: &[u8]) -> Option<String> {
    const KEY: &[u8] = b"\"toolSummary\":\"";
    let s = data.windows(KEY.len()).position(|w| w == KEY)? + KEY.len();
    let mut i = s;
    while i < data.len() {
        match data[i] {
            b'\\' => i += 2,
            b'"' => {
                let mut lit = Vec::with_capacity(i - s + 2);
                lit.push(b'"');
                lit.extend_from_slice(&data[s..i]);
                lit.push(b'"');
                return serde_json::from_slice::<String>(&lit).ok();
            }
            _ => i += 1,
        }
    }
    None
}

fn squash(s: &str) -> Option<String> {
    let t: Vec<&str> = s.split(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)).filter(|w| !w.is_empty()).collect();
    let t: String = t.join(" ").chars().take(400).collect();
    (!t.is_empty()).then_some(t)
}

pub(crate) fn open_ro(p: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(std::time::Duration::from_secs(1))?;
    Ok(c)
}

fn detail_inner(p: &Path) -> rusqlite::Result<Detail> {
    let con = open_ro(p)?;
    let mut out = Detail::default();
    // 大行是完整提示词与模型清单，会列出一堆无关模型名；只看小行（本次调用实际用的模型）
    let mut st = con.prepare("SELECT data FROM gen_metadata WHERE size < 50000 ORDER BY idx DESC LIMIT 6")?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        if let Some(m) = r.get::<_, Option<Vec<u8>>>(0)?.and_then(|d| find_model(&d)) {
            out.model = Some(m);
            break;
        }
    }
    // 最近几次工具调用：工具名取最新一次，操作摘要取最近一条带 toolSummary 的
    let mut st = con.prepare("SELECT step_payload FROM steps WHERE step_type = ?1 ORDER BY idx DESC LIMIT 5")?;
    let mut rows = st.query([STEP_TOOL_CALL])?;
    let mut i = 0;
    while let Some(r) = rows.next()? {
        let payload = r.get::<_, Option<Vec<u8>>>(0)?.unwrap_or_default();
        if i == 0 {
            out.tool = find_tool(&payload);
        }
        i += 1;
        if let Some(s) = find_summary(&payload) {
            out.reply = squash(&s);
            break;
        }
    }
    Ok(out)
}

/// 暂时被锁 / 打不开（可能正在 checkpoint）返回 Err：FileCache 不缓存失败结果，下一轮再读；调用方退回空细节。
/// 其它错误（表或列不存在、不是 SQLite、列类型不对）在库没变之前每轮都一样：返回空细节让 FileCache 按当前签名缓存，免得每轮重开
pub fn detail(p: &Path, _size: u64, _prev: Option<(u64, &Detail)>) -> io::Result<Detail> {
    match detail_inner(p) {
        Ok(d) => Ok(d),
        Err(e @ rusqlite::Error::SqliteFailure(rusqlite::ffi::Error { code: ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::CannotOpen, .. }, _)) => {
            Err(io::Error::other(e))
        }
        Err(_) => Ok(Detail::default()),
    }
}

/// 会话库是 WAL 模式：写入先落在 `<id>.db-wal`，主库要等 checkpoint 才变。取主库与 -wal 里较新的那个；主库不在返回 None。
/// 空的 -wal 不算：只读打开 WAL 库时 SQLite 自己会建一个 0 字节的 -wal，它的 mtime 不代表会话有新写入
fn db_meta(p: &Path) -> Option<fs::Metadata> {
    let m = fs::metadata(p).ok()?;
    let mut w = p.as_os_str().to_owned();
    w.push("-wal");
    match fs::metadata(&w) {
        Ok(wm) if wm.len() > 0 && (wm.mtime(), wm.mtime_nsec()) > (m.mtime(), m.mtime_nsec()) => Some(wm),
        _ => Some(m),
    }
}

/// status 形如 CASCADE_RUN_STATUS_RUNNING；按 `_` 分词匹配，避免 INACTIVE 这类值被子串误判为运行中
fn running_status(s: &str) -> bool {
    s.to_ascii_uppercase().split('_').any(|t| t == "RUNNING" || t == "ACTIVE" || t.starts_with("EXECUT"))
}

/// 去掉 pbtxt 里被引号括起来的字符串内容（标题等），避免标题里的 `archived:true` 字样被当成字段
fn outside_quotes(text: &str) -> String {
    let (mut out, mut quote, mut esc) = (String::with_capacity(text.len()), None::<char>, false);
    for ch in text.chars() {
        match quote {
            Some(q) => {
                if esc {
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == q {
                    quote = None;
                }
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                out.push(' ');
            }
            None => out.push(ch),
        }
    }
    out
}

pub fn archived_ids(root: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(rd) = fs::read_dir(root.join("annotations")) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("pbtxt") {
            continue;
        }
        let Ok(raw) = fs::read(&p) else { continue };
        // 同 Python read_text()[:4096]：按字符而不是字节截取，中文标题长时不会提前截掉后面的 archived 字段
        let head: String = String::from_utf8_lossy(&raw).chars().take(4096).collect();
        let head = outside_quotes(&head);
        // 同 Python re.search(r"\barchived:\s*true\b")
        let hit = head.match_indices("archived:").any(|(i, _)| {
            let before = head[..i].chars().next_back();
            let rest = head[i + 9..].trim_start();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && rest.starts_with("true")
                && !rest[4..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
        });
        if hit {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                out.insert(stem.to_owned());
            }
        }
    }
    out
}

fn truthy(v: &Sql) -> bool {
    match v {
        Sql::Null => false,
        Sql::Integer(i) => *i != 0,
        Sql::Real(f) => *f != 0.0,
        Sql::Text(t) => !t.is_empty(),
        Sql::Blob(b) => !b.is_empty(),
    }
}

fn text(v: Sql) -> String {
    match v {
        Sql::Text(t) => t,
        Sql::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
        Sql::Integer(i) => i.to_string(),
        Sql::Real(f) => f.to_string(),
        Sql::Null => String::new(),
    }
}

/// 主会话列表（含子 agent）。horizon 为秒级时间戳：最后修改早于它且不在运行的会话不返回。
pub fn collect(root: &Path, horizon: f64, now: f64, cache: &mut FileCache<Detail>) -> Vec<Group> {
    let db = root.join("conversation_summaries.db");
    if !db.is_file() {
        return Vec::new();
    }
    let rows = (|| -> rusqlite::Result<Vec<[Sql; 11]>> {
        let con = open_ro(&db)?;
        let mut st = con.prepare(
            "SELECT conversation_id, title, last_modified_time, workspace_uris, status, parent_conversation_id, \
             agent_name, not_fully_idle, killed, raw_summary, step_count \
             FROM conversation_summaries ORDER BY last_modified_time DESC LIMIT ?1",
        )?;
        let mut q = st.query([MAX_ROWS])?;
        let mut out = Vec::new();
        while let Some(r) = q.next()? {
            let a: [Sql; 11] = std::array::from_fn(|i| r.get::<_, Sql>(i).unwrap_or(Sql::Null));
            out.push(a);
        }
        Ok(out)
    })();
    let Ok(rows) = rows else { return Vec::new() };

    let archived = archived_ids(root);
    let mut items: Vec<Conv> = Vec::new();
    for [cid, title, modt, ws, status, parent, agent, busy, killed, raw, _steps] in rows {
        let cid = text(cid);
        if cid.is_empty() || archived.contains(&cid) {
            continue;
        }
        let Some(mut last) = parse_ts(&text(modt)) else { continue };
        let cdb = root.join("conversations").join(format!("{cid}.db"));
        let meta = db_meta(&cdb);
        let fresh = meta.as_ref().is_some_and(|m| now - (m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9) < LIVE_SECS);
        if let Some(m) = &meta {
            last = last.max(m.mtime() * 1000 + m.mtime_nsec() / 1_000_000);
        }
        let running = truthy(&busy) || fresh || running_status(&text(status));
        if (last as f64) / 1000.0 < horizon && !running {
            continue;
        }
        let detail = match &meta {
            Some(m) => cache.get(&cdb, m, detail).unwrap_or_default(),
            None => Detail::default(),
        };
        let raw = match raw {
            Sql::Blob(b) => b,
            _ => Vec::new(),
        };
        items.push(Conv {
            id: cid,
            // 同 Python str.strip()：\x1c-\x1f 也算空白
            title: text(title).trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)).to_owned(),
            start: created_ms(&raw).unwrap_or(last).min(last),
            last,
            project: project_of(&text(ws)),
            parent: text(parent),
            agent_name: text(agent),
            status: if truthy(&killed) {
                "stopped"
            } else if running {
                "working"
            } else {
                "idle"
            },
            detail,
        });
    }

    let ids: HashMap<&str, usize> = items.iter().enumerate().map(|(i, c)| (c.id.as_str(), i)).collect();
    let is_lead = |c: &Conv| c.parent.is_empty() || !ids.contains_key(c.parent.as_str());
    let mut groups: Vec<Group> = items.iter().filter(|c| is_lead(c)).map(|c| Group { lead: c.clone(), agents: Vec::new() }).collect();
    for c in items.iter().filter(|c| !is_lead(c)) {
        // 子 agent 再派的子 agent：沿父链找到最上层的主会话挂上去（父链成环则丢弃）
        let mut p = c;
        for _ in 0..items.len() {
            if is_lead(p) {
                break;
            }
            p = &items[ids[p.parent.as_str()]];
        }
        if !is_lead(p) {
            continue;
        }
        if let Some(g) = groups.iter_mut().find(|g| g.lead.id == p.id) {
            g.agents.push(c.clone());
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
    }

    fn iso(ago: f64) -> String {
        let t = (now() - ago) as i64;
        let (days, rem) = (t.div_euclid(86400), t.rem_euclid(86400));
        // 反推 civil：用 parse_ts 的逆太绕，这里直接按 1970 起的天数换算
        let z = days + 719468;
        let era = z.div_euclid(146097);
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.123456+00:00", rem / 3600, rem % 3600 / 60, rem % 60)
    }

    fn put_varint(out: &mut Vec<u8>, mut n: u64) {
        loop {
            let b = (n & 0x7F) as u8;
            n >>= 7;
            out.push(if n > 0 { b | 0x80 } else { b });
            if n == 0 {
                break;
            }
        }
    }

    fn raw_summary(created: i64) -> Vec<u8> {
        let mut ts = vec![0x08];
        put_varint(&mut ts, created as u64);
        let mut out = vec![0x10];
        put_varint(&mut out, 5);
        out.push(0x3A);
        put_varint(&mut out, ts.len() as u64);
        out.extend(ts);
        out
    }

    struct Fx(std::path::PathBuf);

    impl Fx {
        fn new(tag: &str) -> Fx {
            let p = std::env::temp_dir().join(format!("deck-push-agy-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.join("conversations")).unwrap();
            fs::create_dir_all(p.join("annotations")).unwrap();
            let c = Connection::open(p.join("conversation_summaries.db")).unwrap();
            c.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text, step_count integer, \
                 last_modified_time text, workspace_uris text, status text, parent_conversation_id text, agent_name text, \
                 not_fully_idle numeric, killed numeric, raw_summary blob)",
            )
            .unwrap();
            Fx(p)
        }

        #[allow(clippy::too_many_arguments)]
        fn add(&self, id: &str, title: &str, ago: f64, parent: &str, agent: &str, busy: i64, killed: i64) {
            let c = Connection::open(self.0.join("conversation_summaries.db")).unwrap();
            let created = (now() - ago - 600.0) as i64;
            c.execute(
                "INSERT INTO conversation_summaries VALUES (?1,?2,5,?3,'[\"file:///work/proj%20a\"]','CASCADE_RUN_STATUS_IDLE',?4,?5,?6,?7,?8)",
                rusqlite::params![id, title, iso(ago), parent, agent, busy, killed, raw_summary(created)],
            )
            .unwrap();
        }

        fn conv_db(&self, id: &str, old: bool) {
            let p = self.0.join("conversations").join(format!("{id}.db"));
            let c = Connection::open(&p).unwrap();
            c.execute_batch("CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob, size integer); CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, step_payload blob)").unwrap();
            c.execute("INSERT INTO gen_metadata VALUES (1, ?1, 100)", [b"\x12\x02gemini_model\x1agemini-4-neon".to_vec()]).unwrap();
            c.execute("INSERT INTO gen_metadata VALUES (2, ?1, 9999999)", [b"gemini-3.5-flash-lite claude-opus-9-9".to_vec()]).unwrap();
            c.execute("INSERT INTO steps VALUES (1, 132, ?1)", [b"call_123\x12\x0brun_command{\"toolSummary\":\"Deploy  the\\nthing\"}".to_vec()]).unwrap();
            c.execute("INSERT INTO steps VALUES (2, 132, ?1)", [b"call_456\x12\x09read_file{}".to_vec()]).unwrap();
            drop(c);
            if old {
                let f = fs::File::options().write(true).open(&p).unwrap();
                f.set_modified(SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
            }
        }

        fn run(&self, hours: f64) -> Vec<Group> {
            collect(&self.0, now() - hours * 3600.0, now(), &mut FileCache::new())
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parse_ts_formats() {
        assert_eq!(parse_ts("2026-12-09 03:03:05.81449+00:00"), Some(1796785385814));
        assert_eq!(parse_ts("2026-12-09T03:03:05Z"), Some(1796785385000));
        assert_eq!(parse_ts("2026-12-09 11:03:05+08:00"), Some(1796785385000));
        assert_eq!(parse_ts("昨天"), None);
        assert_eq!(parse_ts("2026-13-09 03:03:05Z"), None);
        assert_eq!(parse_ts("2026-02-31 03:03:05Z"), None);
        assert_eq!(parse_ts("2028-02-29 00:00:00Z"), Some(1835395200000));
        assert_eq!(parse_ts("2026-12-09 03:03:05 junk"), None);
        assert_eq!(parse_ts("2026-12-09 03:03:05+24:00"), None); // 同 Python：偏移小时须 0..23
        assert_eq!(parse_ts("2026-12-09 03:03:05+05:60"), None);
        assert_eq!(parse_ts("0000-01-01 00:00:00Z"), None); // 同 Python：年份 1..9999
    }

    #[test]
    fn project_names() {
        assert_eq!(project_of(r#"["file:///a/b/my%20proj"]"#), "my proj");
        assert_eq!(project_of(r#"["file:///a/b/c/"]"#), "c");
        assert_eq!(project_of("[]"), "antigravity");
        assert_eq!(project_of("坏的"), "antigravity");
        assert_eq!(project_of(r#"["file:///%E4%B8%AD"]"#), "中");
        assert_eq!(project_of(r#"["file:///a/%zz%"]"#), "%zz%");
        assert_eq!(project_of(r#""file:///a/b""#), "antigravity");
        assert_eq!(project_of(r#"["proj"]"#), "proj"); // 同 Python urlparse：不带 :// 的整串当路径
        assert_eq!(project_of(r#"["vscode-remote://ssh-remote+[fe80::1]/home/p?x#y"]"#), "p");
    }

    #[test]
    fn created_from_protobuf() {
        assert_eq!(created_ms(&raw_summary(1_796_000_000)), Some(1_796_000_000_000));
        assert_eq!(created_ms(&[0x10, 0x05]), None);
        assert_eq!(created_ms(&[0xFF]), None);
        assert_eq!(created_ms(&[]), None);
        assert_eq!(created_ms(&raw_summary(5)), None); // 不在合理范围
    }

    #[test]
    fn byte_scanners() {
        assert_eq!(find_model(b"x gemini_model gemini-4-neon y").as_deref(), Some("gemini-4-neon"));
        assert_eq!(find_model(b"claude-sonnet gpt-5.1-mini").as_deref(), Some("gpt-5.1-mini")); // 不含数字的不算
        assert_eq!(find_model(b"nothing here"), None);
        assert_eq!(find_tool(b"call_13311428962046450196\x12\x0brun_command{").as_deref(), Some("run_command"));
        assert_eq!(find_tool(b"call_1\x12\x01x call_22\x12\x09read_file").as_deref(), Some("read_file"));
        assert_eq!(find_tool(b"call_\x12\x0brun_command"), None);
        assert_eq!(find_summary(b"x\"toolSummary\":\"a\\\"b\\u4e2d\"y").as_deref(), Some("a\"b\u{4e2d}"));
        assert_eq!(find_summary(b"\"toolSummary\":\"\xff\""), None);
        assert_eq!(find_summary(b"\"toolSummary\":\"unterminated"), None);
    }

    #[test]
    fn lead_with_detail() {
        let fx = Fx::new("detail");
        fx.add("c1", "  修部署 ", 7200.0, "", "", 0, 0);
        fx.conv_db("c1", true);
        let g = fx.run(12.0);
        assert_eq!(g.len(), 1);
        let c = &g[0].lead;
        assert_eq!((c.title.as_str(), c.project.as_str(), c.status), ("修部署", "proj a", "idle"));
        assert_eq!(c.detail.model.as_deref(), Some("gemini-4-neon")); // 大行里的 claude-opus-9-9 不算
        assert_eq!(c.detail.tool.as_deref(), Some("read_file")); // 最新一次调用
        assert_eq!(c.detail.reply.as_deref(), Some("Deploy the thing")); // 最近一条带摘要的，空白压平
        assert!(((c.start / 1000) as f64 - (now() - 7800.0)).abs() < 3.0);
    }

    #[test]
    fn filters_and_status() {
        let fx = Fx::new("filter");
        fx.add("old", "旧的", 40.0 * 3600.0, "", "", 0, 0);
        fx.add("arch", "归档的", 60.0, "", "", 0, 0);
        fs::write(fx.0.join("annotations/arch.pbtxt"), "title:\"x\"  archived:true  last_user_view_time:{seconds:1}").unwrap();
        fx.add("notarch", "没归档", 60.0, "", "", 0, 0);
        fs::write(fx.0.join("annotations/notarch.pbtxt"), "title:\"x\"  unarchived:true archived:false").unwrap();
        fx.add("busy", "跑着", 40.0 * 3600.0, "", "", 1, 0);
        fx.add("dead", "被杀", 60.0, "", "", 0, 1);
        let mut got: Vec<(String, &str)> = fx.run(12.0).into_iter().map(|g| (g.lead.id, g.lead.status)).collect();
        got.sort();
        assert_eq!(got, vec![("busy".into(), "working"), ("dead".into(), "stopped"), ("notarch".into(), "idle")]);
    }

    #[test]
    fn archive_flag_ignores_quoted_title() {
        let fx = Fx::new("quoted");
        fx.add("quoted", "标题里带字样", 60.0, "", "", 0, 0);
        fx.add("real", "真归档", 60.0, "", "", 0, 0);
        fs::write(fx.0.join("annotations/quoted.pbtxt"), r#"title:"Fix archived:true detection \" archived:true"  archived:false"#).unwrap();
        fs::write(fx.0.join("annotations/real.pbtxt"), r"title:'it\'s fine'  archived:true").unwrap();
        let mut got: Vec<String> = archived_ids(&fx.0).into_iter().collect();
        got.sort();
        assert_eq!(got, vec!["real"]);
        let ids: Vec<String> = fx.run(12.0).into_iter().map(|g| g.lead.id).collect();
        assert_eq!(ids, vec!["quoted"]);
    }

    #[test]
    fn fresh_conversation_db_means_working() {
        let fx = Fx::new("fresh");
        fx.add("c1", "刚写过", 3600.0, "", "", 0, 0);
        fx.conv_db("c1", false);
        assert_eq!(fx.run(12.0)[0].lead.status, "working");
    }

    #[test]
    fn subagents_attach_to_parent() {
        let fx = Fx::new("sub");
        fx.add("p", "主", 60.0, "", "", 0, 0);
        fx.add("s", "子任务", 30.0, "p", "coder", 0, 0);
        fx.add("orphan", "孤儿", 30.0, "missing", "", 0, 0);
        let g = fx.run(12.0);
        let ids: Vec<&str> = g.iter().map(|g| g.lead.id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"p") && ids.contains(&"orphan")); // 父会话不在范围内的子会话自己当主会话
        let p = g.iter().find(|g| g.lead.id == "p").unwrap();
        assert_eq!(p.agents.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), vec!["s"]);
        assert_eq!(p.agents[0].agent_name, "coder");
    }

    #[test]
    fn nested_subagents_attach_to_root() {
        let fx = Fx::new("nested");
        fx.add("p", "主", 60.0, "", "", 0, 0);
        fx.add("s", "子", 50.0, "p", "coder", 0, 0);
        fx.add("g", "孙", 40.0, "s", "tester", 0, 0);
        let g = fx.run(12.0);
        assert_eq!(g.len(), 1);
        let mut got: Vec<&str> = g[0].agents.iter().map(|a| a.id.as_str()).collect();
        got.sort();
        assert_eq!(got, vec!["g", "s"]);
    }

    #[test]
    fn fresh_wal_means_working() {
        let fx = Fx::new("wal");
        fx.add("c1", "写在 WAL 里", 3600.0, "", "", 0, 0);
        fx.conv_db("c1", true);
        fs::write(fx.0.join("conversations/c1.db-wal"), [0x37, 0x7f, 0x06, 0x82, 0, 0, 0, 0]).unwrap();
        assert_eq!(fx.run(12.0)[0].lead.status, "working");
    }

    #[test]
    fn empty_wal_is_not_activity() {
        // 只读打开 WAL 库时 SQLite 会自己建 0 字节的 -wal：不能因此当成正在工作，也不能把最后活动时间推到现在
        let fx = Fx::new("emptywal");
        fx.add("c1", "只读打开留下的空 WAL", 3600.0, "", "", 0, 0);
        fx.conv_db("c1", true);
        fs::write(fx.0.join("conversations/c1.db-wal"), b"").unwrap();
        let g = fx.run(12.0);
        assert_eq!(g[0].lead.status, "idle");
        assert!(((g[0].lead.last / 1000) as f64) < now() - 3000.0);
    }

    #[test]
    fn text_typed_detail_column_gives_empty_detail() {
        let fx = Fx::new("textcol");
        fx.add("c1", "细节列类型不对", 60.0, "", "", 0, 0);
        fx.conv_db("c1", false);
        let c = Connection::open(fx.0.join("conversations/c1.db")).unwrap();
        c.execute("INSERT INTO gen_metadata VALUES (3, 'gemini-9-text', 100)", []).unwrap();
        drop(c);
        let d = &fx.run(12.0)[0].lead.detail;
        assert_eq!((&d.model, &d.tool, &d.reply), (&None, &None, &None));
    }

    #[test]
    fn status_tokens() {
        assert!(running_status("CASCADE_RUN_STATUS_RUNNING"));
        assert!(running_status("CASCADE_RUN_STATUS_EXECUTING"));
        assert!(!running_status("CASCADE_RUN_STATUS_INACTIVE"));
        assert!(!running_status("CASCADE_RUN_STATUS_IDLE"));
    }

    #[test]
    fn missing_or_broken_inputs() {
        let missing = std::env::temp_dir().join("deck-push-agy-nope");
        assert!(collect(&missing, 0.0, now(), &mut FileCache::new()).is_empty());
        let fx = Fx::new("broken");
        fx.add("c1", "库坏了", 60.0, "", "", 0, 0);
        fs::write(fx.0.join("conversations/c1.db"), b"not sqlite").unwrap();
        let g = fx.run(12.0);
        assert_eq!(g[0].lead.detail, Detail::default());
        fs::write(fx.0.join("conversation_summaries.db"), b"not sqlite").unwrap();
        assert!(fx.run(12.0).is_empty());
    }
}
