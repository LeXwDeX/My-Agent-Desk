//! Codex 会话采集：与仓库根目录的 codex.py 同口径，只读 `<Codex 根目录>/state_5.sqlite`。
//!
//! - `threads` 表：线程标题、工作目录、时间、模型、归档标记、父线程（attached_thread_parent_id）。
//! - `thread_spawn_edges` 表：父子线程关系（子线程挂到父线程的 agents 下）。
//!
//! 只读线程名（name 列，用户明确设置的；没有就显示项目名）、目录、时间、模型；不读 title（Codex 会把用户第一条消息
//! 写进去）、preview、first_user_message 等可能含对话原文的列，也不解析 rollout 文件。SQLite 全程只读；
//! 库不存在、被锁、打不开、表或列与预期不同时返回空列表，不影响其它档位。列名先用 PRAGMA table_info 探测，缺哪列就跳过哪个字段。
//! 返回值沿用 Antigravity 的 `Group` / `Conv`，scan 对两者走同一段拼装代码。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::Connection;

use crate::antigravity::{open_ro, Conv, Detail, Group, LIVE_SECS};
use crate::scan::expand_user;
use crate::text::is_banned;

pub const DEFAULT_DIR: &str = "~/.codex";
const DB_NAME: &str = "state_5.sqlite";
const MAX_ROWS: i64 = 300;
const TITLE_MAX: usize = 160; // 与 hub 对标题的长度上限一致
const TEXT_PREFIX: usize = 1000; // 文本列只在 SQL 里取前这么多字符

/// 档位目录 → Codex 根目录：用的是默认目录（~/.codex）且设置了 CODEX_HOME 时，以 CODEX_HOME 为准
pub fn root_of(dir: &str, env_home: Option<&str>) -> PathBuf {
    match env_home.filter(|h| !h.is_empty()) {
        Some(h) if dir == DEFAULT_DIR => expand_user(h),
        _ => expand_user(dir),
    }
}

fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn squash(s: &str) -> String {
    s.split(is_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// 文本压成一行、去控制字符与格式字符、最多 n 个字符；空白（含 \x1c-\x1f）压成单个空格
fn one_line(s: &str, n: usize) -> String {
    let cleaned: String = squash(s).chars().filter(|&c| !is_banned(c)).collect();
    let t: String = squash(&cleaned).chars().take(n).collect();
    t.trim_end_matches(is_space).to_owned()
}

/// 工作目录的最后一段目录名；空则 "codex"
fn project_of(cwd: &str) -> String {
    let last = cwd.split(['/', '\\']).rfind(|p| !p.is_empty()).unwrap_or("");
    let p = one_line(last, 80);
    if p.is_empty() {
        "codex".into()
    } else {
        p
    }
}

/// 非文本列转成字符串（BLOB 按 UTF-8 容错解码），NULL 为空串
fn text(v: &Sql) -> String {
    match v {
        Sql::Text(t) => t.clone(),
        Sql::Blob(b) => String::from_utf8_lossy(b).into_owned(),
        Sql::Integer(i) => i.to_string(),
        Sql::Real(f) => f.to_string(),
        Sql::Null => String::new(),
    }
}

fn int(v: &Sql) -> Option<i64> {
    match v {
        Sql::Integer(i) => Some(*i),
        Sql::Real(f) if f.is_finite() => Some(*f as i64),
        _ => None,
    }
}

/// 文本列里的非法 UTF-8 容错解码，不让整行读取失败（同 Python 端 text_factory）
fn cell(v: ValueRef) -> Sql {
    match v {
        ValueRef::Null => Sql::Null,
        ValueRef::Integer(i) => Sql::Integer(i),
        ValueRef::Real(f) => Sql::Real(f),
        ValueRef::Text(b) => Sql::Text(String::from_utf8_lossy(b).into_owned()),
        ValueRef::Blob(b) => Sql::Blob(b.to_vec()),
    }
}

fn columns(con: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut st = con.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = st.query_map([], |r| r.get::<_, String>(1))?;
    rows.collect()
}

fn coalesce(parts: &[String]) -> String {
    if parts.len() == 1 {
        parts[0].clone()
    } else {
        format!("COALESCE({})", parts.join(", ")) // COALESCE 至少要两个参数
    }
}

fn read(db: &Path, horizon: f64, now: f64) -> rusqlite::Result<Vec<Conv>> {
    let con = open_ro(db)?;
    let cols = columns(&con, "threads")?;
    if !cols.contains("id") {
        return Ok(Vec::new());
    }
    let has = |c: &str| cols.contains(c);
    let mut last_parts: Vec<String> = ["updated_at_ms", "recency_at_ms"].iter().filter(|c| has(c)).map(|c| (*c).to_owned()).collect();
    if has("updated_at") {
        last_parts.push("updated_at * 1000".into());
    }
    if last_parts.is_empty() {
        return Ok(Vec::new()); // 没有任何时间列：不知道哪些线程在窗口内
    }
    let last_expr = coalesce(&last_parts);
    let mut created_parts: Vec<String> = Vec::new();
    if has("created_at_ms") {
        created_parts.push("created_at_ms".into());
    }
    if has("created_at") {
        created_parts.push("created_at * 1000".into());
    }
    let created_expr = if created_parts.is_empty() { "NULL".to_owned() } else { coalesce(&created_parts) };
    let txt = |c: &str| if has(c) { format!("substr({c}, 1, {TEXT_PREFIX})") } else { "NULL".to_owned() };
    let sel = [
        "id".to_owned(),
        last_expr.clone(),
        created_expr,
        txt("cwd"),
        txt("model"),
        txt("attached_thread_parent_id"),
        txt("agent_role"),
        txt("agent_nickname"),
        txt("name"),
    ]
    .join(", ");
    let archived = if has("archived") { " AND COALESCE(archived, 0) != 1" } else { "" };
    let floor_ms = (horizon.min(now - LIVE_SECS) * 1000.0) as i64; // 窗口内的，加上最近 LIVE_SECS 内有更新（执行中）的
    let rows: Vec<[Sql; 9]> = {
        let mut st = con.prepare(&format!("SELECT {sel} FROM threads WHERE {last_expr} >= ?1{archived} ORDER BY {last_expr} DESC LIMIT ?2"))?;
        let mut q = st.query(rusqlite::params![floor_ms, MAX_ROWS])?;
        let mut out = Vec::new();
        while let Some(r) = q.next()? {
            out.push(std::array::from_fn(|i| r.get_ref(i).map_or(Sql::Null, cell)));
        }
        out
    };
    let mut edges: HashMap<String, String> = HashMap::new();
    let ecols = columns(&con, "thread_spawn_edges")?;
    if ecols.contains("parent_thread_id") && ecols.contains("child_thread_id") {
        let mut st = con.prepare("SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges ORDER BY child_thread_id, parent_thread_id")?;
        let mut q = st.query([])?;
        while let Some(r) = q.next()? {
            let (p, c): (Sql, Sql) = (r.get_ref(0).map_or(Sql::Null, cell), r.get_ref(1).map_or(Sql::Null, cell));
            edges.entry(text(&c)).or_insert_with(|| text(&p));
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut items = Vec::new();
    for [tid, last, created, cwd, model, att, role, nick, name] in rows {
        let tid = text(&tid);
        let Some(last) = int(&last) else { continue };
        if tid.is_empty() || !seen.insert(tid.clone()) {
            continue; // 重复 id 只留第一条
        }
        let project = project_of(&text(&cwd));
        // 只取用户明确设置的线程名，没有就用项目名，不取对话内容
        let title = Some(one_line(&text(&name), TITLE_MAX)).filter(|t| !t.is_empty()).unwrap_or_else(|| project.clone());
        let start = int(&created).unwrap_or(last).min(last);
        let parent = match edges.get(&tid).filter(|p| !p.is_empty()) {
            Some(p) => p.clone(),
            None => text(&att).trim_matches(is_space).to_owned(),
        };
        let agent_name = Some(one_line(&text(&role), 40)).filter(|s| !s.is_empty()).unwrap_or_else(|| one_line(&text(&nick), 40));
        items.push(Conv {
            id: tid.clone(),
            title,
            start,
            last,
            project,
            parent: if parent == tid { String::new() } else { parent },
            agent_name,
            status: if now - last as f64 / 1000.0 < LIVE_SECS { "working" } else { "idle" },
            detail: Detail { model: Some(one_line(&text(&model), 80)).filter(|s| !s.is_empty()), tool: None, reply: None },
        });
    }
    Ok(items)
}

/// 主会话列表（含子线程）。horizon 为秒级时间戳：最后更新早于它且不在运行的线程不返回。库读不了返回空列表。
pub fn collect(root: &Path, horizon: f64, now: f64) -> Vec<Group> {
    let db = root.join(DB_NAME);
    if !db.is_file() {
        return Vec::new();
    }
    let Ok(items) = read(&db, horizon, now) else { return Vec::new() };

    let ids: HashMap<&str, usize> = items.iter().enumerate().map(|(i, c)| (c.id.as_str(), i)).collect();
    let is_lead = |c: &Conv| c.parent.is_empty() || !ids.contains_key(c.parent.as_str());
    let mut groups: Vec<Group> = items.iter().filter(|c| is_lead(c)).map(|c| Group { lead: c.clone(), agents: Vec::new() }).collect();
    for c in items.iter().filter(|c| !is_lead(c)) {
        // 子线程再派的子线程：沿父链找到最上层的主会话挂上去（父链成环则丢弃）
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
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    const H: f64 = 3600.0;
    const FULL: &str = "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, created_at INTEGER, updated_at INTEGER, source TEXT, cwd TEXT, \
        title TEXT, archived INTEGER, first_user_message TEXT, agent_nickname TEXT, agent_role TEXT, model TEXT, \
        created_at_ms INTEGER, updated_at_ms INTEGER, preview TEXT, recency_at_ms INTEGER, name TEXT, attached_thread_parent_id TEXT)";
    const EDGES: &str = "CREATE TABLE thread_spawn_edges (parent_thread_id TEXT NOT NULL, child_thread_id TEXT NOT NULL PRIMARY KEY, status TEXT NOT NULL)";

    fn now() -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
    }

    /// 一行线程的可选字段（对应 tests/test_codex.py 的 Fixture.add）
    struct Row {
        created_ago: Option<f64>,
        name: Option<&'static str>,
        preview: Option<&'static str>,
        first: Option<&'static str>,
        cwd: &'static str,
        model: Option<&'static str>,
        archived: i64,
        att: Option<&'static str>,
        role: Option<&'static str>,
        nick: Option<&'static str>,
        recency_ago: Option<f64>,
    }

    impl Default for Row {
        fn default() -> Row {
            Row {
                created_ago: None,
                name: None,
                preview: None,
                first: None,
                cwd: "/work/proj-a",
                model: None,
                archived: 0,
                att: None,
                role: None,
                nick: None,
                recency_ago: None,
            }
        }
    }

    struct Fx {
        root: PathBuf,
        db: PathBuf,
        con: Connection,
    }

    impl Fx {
        fn new(tag: &str, schema: Option<&str>, edges: Option<&str>) -> Fx {
            let root = std::env::temp_dir().join(format!("deck-push-codex-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let db = root.join(DB_NAME);
            let con = Connection::open(&db).unwrap();
            for s in [schema, edges].into_iter().flatten() {
                con.execute_batch(s).unwrap();
            }
            Fx { root, db, con }
        }

        fn add(&self, id: &str, ago: f64, r: Row) {
            let n = now();
            let created = n - r.created_ago.unwrap_or(ago + 600.0);
            let updated_ms = if r.recency_ago.is_some() { None } else { Some(((n - ago) * 1000.0) as i64) };
            self.con
                .execute(
                    "INSERT INTO threads (id, created_at, updated_at, cwd, title, archived, first_user_message, agent_nickname, agent_role, model, \
                     created_at_ms, updated_at_ms, preview, recency_at_ms, name, attached_thread_parent_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                    rusqlite::params![
                        id,
                        created as i64,
                        (n - ago) as i64,
                        r.cwd,
                        LEAK_TITLE,
                        r.archived,
                        r.first,
                        r.nick,
                        r.role,
                        r.model,
                        (created * 1000.0) as i64,
                        updated_ms,
                        r.preview,
                        r.recency_ago.map(|a| ((n - a) * 1000.0) as i64),
                        r.name,
                        r.att
                    ],
                )
                .unwrap();
        }

        fn edge(&self, parent: &str, child: &str) {
            self.con.execute("INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')", [parent, child]).unwrap();
        }

        fn run(&self, hours: f64) -> Vec<Group> {
            collect(&self.root, now() - hours * H, now())
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    const LEAK_TITLE: &str = "LEAK-TITLE-标记"; // title 列固定写入（Codex 会把用户第一条消息写进 title），结果里不得出现
    const LEAK_PREVIEW: &str = "LEAK-PREVIEW-标记";
    const LEAK_FIRST: &str = "LEAK-FIRST-标记";

    /// 两端共用的仿真数据（tests/test_codex.py 的 fill 逐行对应）
    fn fill(fx: &Fx) {
        let r = Row::default;
        fx.add("live", 30.0, Row { created_ago: Some(3600.0), name: Some("  跑着的\n任务 "), cwd: "/work/proj-a", model: Some("gpt-5"), ..r() });
        // 没有线程名：用项目名，不取对话内容（title / preview / first_user_message 里放标记文本，结果里不得出现）
        fx.add("idle", 3.0 * H, Row { name: None, preview: Some(LEAK_PREVIEW), first: Some(LEAK_FIRST), cwd: "/work/proj-b/", ..r() });
        fx.add("named", 2.0 * H, Row { name: Some("命名线程"), preview: Some(LEAK_PREVIEW), first: Some(LEAK_FIRST), cwd: "", ..r() });
        fx.add("blank", 6000.0, Row { name: Some("  \n "), preview: Some(LEAK_PREVIEW), first: Some(LEAK_FIRST), cwd: "/work/proj-c", ..r() }); // name 清洗后为空：项目名
        fx.add("old", 40.0 * H, Row { name: Some("太旧"), ..r() });
        fx.add("arch", 60.0, Row { name: Some("归档的"), archived: 1, ..r() });
        fx.add("p", 600.0, Row { name: Some("主线程"), ..r() });
        fx.add("c_edge", 300.0, Row { name: Some("子一"), role: Some("worker"), nick: Some("Hume"), ..r() });
        fx.add("c_att", 360.0, Row { name: Some("子二"), att: Some("p"), nick: Some("Hume"), ..r() });
        fx.add("g", 240.0, Row { name: Some("孙"), role: Some("tester"), ..r() });
        fx.add("c_arch", 100.0, Row { name: Some("被归档的子"), att: Some("p"), archived: 1, ..r() });
        fx.add("orphan", 200.0, Row { name: Some("孤儿"), ..r() });
        fx.add("c_oldparent", 150.0, Row { name: Some("旧父的子"), ..r() });
        fx.add("rec", 5.0 * H, Row { name: Some("recency 兜底"), recency_ago: Some(120.0), ..r() });
        let evil = format!("a\u{202e}b\u{200b}c {}", "长".repeat(400));
        fx.add("evil", 900.0, Row { name: Some(Box::leak(evil.into_boxed_str())), ..r() });
        fx.add("selfp", 700.0, Row { name: Some("自指父"), att: Some("selfp"), ..r() });
        fx.edge("p", "c_edge");
        fx.edge("c_edge", "g");
        fx.edge("missing", "orphan");
        fx.edge("old", "c_oldparent");
    }

    type Shape = (String, &'static str, String, String, Vec<String>);

    fn shape(groups: &[Group]) -> Vec<Shape> {
        let mut v: Vec<Shape> = groups
            .iter()
            .map(|g| {
                let mut a: Vec<String> = g.agents.iter().map(|a| a.id.clone()).collect();
                a.sort();
                (g.lead.id.clone(), g.lead.status, g.lead.project.clone(), g.lead.title.clone(), a)
            })
            .collect();
        v.sort();
        v
    }

    fn want(rows: &[(&str, &'static str, &str, &str, &[&str])]) -> Vec<Shape> {
        rows.iter().map(|(a, b, c, d, e)| ((*a).to_owned(), *b, (*c).to_owned(), (*d).to_owned(), e.iter().map(|x| (*x).to_owned()).collect())).collect()
    }

    fn expected() -> Vec<Shape> {
        let evil = format!("abc {}", "长".repeat(156));
        let mut v = want(&[
            ("blank", "idle", "proj-c", "proj-c", &[]),
            ("c_oldparent", "idle", "proj-a", "旧父的子", &[]),
            ("idle", "idle", "proj-b", "proj-b", &[]),
            ("live", "working", "proj-a", "跑着的 任务", &[]),
            ("named", "idle", "codex", "命名线程", &[]),
            ("orphan", "idle", "proj-a", "孤儿", &[]),
            ("p", "idle", "proj-a", "主线程", &["c_att", "c_edge", "g"]),
            ("rec", "idle", "proj-a", "recency 兜底", &[]),
            ("selfp", "idle", "proj-a", "自指父", &[]),
        ]);
        v.push(("evil".into(), "idle", "proj-a".into(), evil, vec![]));
        v.sort();
        v
    }

    #[test]
    fn pure_helpers() {
        assert_eq!(project_of("/a/b/my proj"), "my proj");
        assert_eq!(project_of("/a/b/c/"), "c");
        assert_eq!(project_of("C:\\Users\\x\\proj"), "proj");
        for empty in ["", "/", "///"] {
            assert_eq!(project_of(empty), "codex");
        }
        assert_eq!(one_line("  a\n\tb \u{202e} c  ", 50), "a b c");
        assert_eq!(one_line("一二三四", 2), "一二");
        assert_eq!(one_line("ab \u{200b} cd", 50), "ab cd");
        assert_eq!(root_of("~/.codex", Some("/x/ch")), PathBuf::from("/x/ch")); // 默认目录 + CODEX_HOME：以 CODEX_HOME 为准
        assert_eq!(root_of("/custom/dir", Some("/x/ch")), PathBuf::from("/custom/dir")); // 档位显式写了别的 dir：不被覆盖
        assert_eq!(root_of("~/.codex", Some("")), expand_user("~/.codex"));
        assert_eq!(root_of("~/.codex", None), expand_user("~/.codex"));
    }

    #[test]
    fn full_fixture() {
        let fx = Fx::new("full", Some(FULL), Some(EDGES));
        fill(&fx);
        let got = fx.run(12.0);
        assert_eq!(shape(&got), expected());
        let by = |id: &str| got.iter().find(|g| g.lead.id == id).unwrap();
        let live = &by("live").lead;
        assert_eq!(live.detail, Detail { model: Some("gpt-5".into()), tool: None, reply: None });
        assert!(((live.start / 1000) as f64 - (now() - 3600.0)).abs() < 3.0);
        assert!(((live.last / 1000) as f64 - (now() - 30.0)).abs() < 3.0);
        assert_eq!(by("idle").lead.detail.model, None);
        let p = by("p");
        let name = |id: &str| p.agents.iter().find(|a| a.id == id).unwrap().agent_name.clone();
        assert_eq!((name("c_edge"), name("c_att"), name("g")), ("worker".to_owned(), "Hume".to_owned(), "tester".to_owned()));
        assert!((((by("rec").lead.last / 1000) as f64) - (now() - 120.0)).abs() < 3.0); // updated_at_ms 缺则用 recency_at_ms
        assert_eq!(by("evil").lead.title.chars().count(), 160);
    }

    #[test]
    fn title_never_from_conversation_columns() {
        let fx = Fx::new("leak", Some(FULL), Some(EDGES));
        fill(&fx);
        let got = fx.run(12.0);
        let all: Vec<&Conv> = got.iter().flat_map(|g| std::iter::once(&g.lead).chain(g.agents.iter())).collect();
        // title / preview / first_user_message 的内容不出现在任何字段里
        assert!(all.iter().all(|c| ![&c.id, &c.title, &c.project, &c.agent_name].iter().any(|f| f.contains("LEAK-"))));
        assert!(all.iter().all(|c| !format!("{:?}", c.detail).contains("LEAK-")));
        let by = |id: &str| &got.iter().find(|g| g.lead.id == id).unwrap().lead;
        assert_eq!((by("idle").title.as_str(), by("idle").project.as_str()), ("proj-b", "proj-b")); // name 为空：标题是项目名
        assert_eq!(by("named").title, "命名线程"); // name 有值：用 name
        assert_eq!((by("named").project.as_str(), by("blank").title.as_str()), ("codex", "proj-c")); // cwd 为空项目名是 codex；name 只有空白按没有处理
    }

    #[test]
    fn live_kept_beyond_horizon() {
        let fx = Fx::new("live", Some(FULL), Some(EDGES));
        fx.add("busy", 30.0, Row { name: Some("窗口比 90 秒还短"), ..Row::default() });
        fx.add("quiet", 3600.0, Row { name: Some("早就停了"), ..Row::default() });
        let got = collect(&fx.root, now() - 10.0, now()); // 窗口 10 秒：30 秒前更新的仍算执行中，保留
        assert_eq!(got.iter().map(|g| (g.lead.id.as_str(), g.lead.status)).collect::<Vec<_>>(), vec![("busy", "working")]);
    }

    #[test]
    fn database_is_not_modified() {
        let fx = Fx::new("ro", Some(FULL), Some(EDGES));
        fill(&fx);
        let before = fs::read(&fx.db).unwrap();
        fx.run(12.0);
        assert_eq!(fs::read(&fx.db).unwrap(), before);
        let names: Vec<_> = fs::read_dir(&fx.root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec![DB_NAME.to_owned()]);
    }

    #[test]
    fn missing_or_broken_inputs() {
        let fx = Fx::new("broken", Some(FULL), Some(EDGES));
        assert!(collect(&fx.root.join("nope"), now() - H, now()).is_empty());
        let other = Fx::new("nothreads", Some("CREATE TABLE other (x INTEGER)"), None);
        assert!(other.run(12.0).is_empty());
        let bad = Fx::new("corrupt", None, None);
        fs::write(&bad.db, b"this is not sqlite".repeat(100)).unwrap();
        assert!(collect(&bad.root, now() - H, now()).is_empty());
        fs::remove_file(&fx.db).unwrap();
        assert!(fx.run(12.0).is_empty());
    }

    #[test]
    fn locked_db_returns_empty_then_recovers() {
        let fx = Fx::new("locked", Some(FULL), Some(EDGES));
        fill(&fx);
        let locker = Connection::open(&fx.db).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let t = std::time::Instant::now();
        assert!(fx.run(12.0).is_empty()); // 等 1 秒忙等待后放弃，不 panic
        assert!(t.elapsed().as_secs() < 5);
        locker.execute_batch("ROLLBACK").unwrap();
        assert_eq!(fx.run(12.0).len(), expected().len());
    }

    fn degraded(schema: &str, edges: Option<&str>, rows: impl Fn(&Fx), want_rows: Vec<Shape>) {
        let fx = Fx::new(&format!("deg{}", schema.len() + edges.map_or(0, str::len)), Some(schema), edges);
        rows(&fx);
        assert_eq!(shape(&fx.run(12.0)), want_rows, "{schema}");
    }

    #[test]
    fn degraded_schemas() {
        let (n, ms) = (now(), |ago: f64| ((now() - ago) * 1000.0) as i64);
        // 只有少数几列
        degraded(
            "CREATE TABLE threads (id TEXT, name TEXT, created_at_ms INTEGER, updated_at_ms INTEGER)",
            None,
            |fx| {
                fx.con.execute("INSERT INTO threads VALUES ('a', '只有名字', ?1, ?2)", [ms(3600.0), ms(600.0)]).unwrap();
            },
            want(&[("a", "idle", "codex", "只有名字", &[])]),
        );
        // 只有 title 列、没有 name 列：不退回读 title，标题是项目名
        degraded(
            "CREATE TABLE threads (id TEXT, title TEXT, created_at_ms INTEGER, updated_at_ms INTEGER, cwd TEXT)",
            None,
            |fx| {
                fx.con.execute("INSERT INTO threads VALUES ('a', ?1, ?2, ?3, '/w/proj-x')", rusqlite::params![LEAK_TITLE, ms(3600.0), ms(600.0)]).unwrap();
            },
            want(&[("a", "idle", "proj-x", "proj-x", &[])]),
        );
        // 旧版：只有秒级时间列
        degraded(
            "CREATE TABLE threads (id TEXT, name TEXT, created_at INTEGER, updated_at INTEGER, cwd TEXT)",
            None,
            |fx| {
                fx.con.execute("INSERT INTO threads VALUES ('a', '旧版', ?1, ?2, '/w/old-proj')", [(n - 3600.0) as i64, (n - 10.0) as i64]).unwrap();
            },
            want(&[("a", "working", "old-proj", "旧版", &[])]),
        );
        // 没有时间列 / 没有 id 列
        degraded("CREATE TABLE threads (id TEXT, name TEXT)", None, |fx| {
            fx.con.execute("INSERT INTO threads VALUES ('a', '没有时间')", []).unwrap();
        }, Vec::new());
        degraded("CREATE TABLE threads (name TEXT, updated_at_ms INTEGER)", None, |_| {}, Vec::new());
        // 没有 edges 表 / edges 表缺列：只按 attached_thread_parent_id 挂子线程
        let pc = |fx: &Fx| {
            fx.add("p", 700.0, Row { name: Some("父"), ..Row::default() });
            fx.add("c", 600.0, Row { name: Some("子"), att: Some("p"), ..Row::default() });
        };
        degraded(FULL, None, pc, want(&[("p", "idle", "proj-a", "父", &["c"])]));
        degraded(FULL, Some("CREATE TABLE thread_spawn_edges (a TEXT, b TEXT)"), pc, want(&[("p", "idle", "proj-a", "父", &["c"])]));
        // 非文本列
        degraded(
            FULL,
            None,
            |fx| {
                fx.con
                    .execute(
                        "INSERT INTO threads (id, name, cwd, model, updated_at_ms, created_at_ms) VALUES (1, ?1, ?2, ?3, ?4, 'x')",
                        rusqlite::params![b"\xff\xfe-blob".to_vec(), 12345, 1.5, ms(600.0)],
                    )
                    .unwrap();
            },
            want(&[("1", "idle", "12345", "\u{fffd}\u{fffd}-blob", &[])]),
        );
    }
}
