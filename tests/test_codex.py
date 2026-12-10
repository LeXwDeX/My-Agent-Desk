"""Codex 采集单测：用临时目录里造的仿真 state_5.sqlite，不碰真实数据。
同一份仿真数据与期望结果在 collector/src/codex.rs 的单元测试里各有一份，改这里要同步改那边（两端口径一致）。
运行：python3 -m unittest discover -s tests
"""
import os
import re
import sqlite3
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import codex  # noqa: E402
import server  # noqa: E402

NOW = time.time()
H = 3600.0

FULL = (
    "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, created_at INTEGER, updated_at INTEGER, source TEXT, cwd TEXT, "
    "title TEXT, archived INTEGER, first_user_message TEXT, agent_nickname TEXT, agent_role TEXT, model TEXT, "
    "created_at_ms INTEGER, updated_at_ms INTEGER, preview TEXT, recency_at_ms INTEGER, name TEXT, attached_thread_parent_id TEXT)"
)
EDGES = "CREATE TABLE thread_spawn_edges (parent_thread_id TEXT NOT NULL, child_thread_id TEXT NOT NULL PRIMARY KEY, status TEXT NOT NULL)"


class Fixture:
    def __init__(self, schema=FULL, edges=EDGES):
        self._t = tempfile.TemporaryDirectory()
        self.root = Path(self._t.name)
        self.db = self.root / codex.DB_NAME
        self.con = sqlite3.connect(self.db)
        if schema:
            self.con.execute(schema)
        if edges:
            self.con.execute(edges)
        self.con.commit()

    def add(self, tid, ago, *, created_ago=None, name=None, preview=None, first=None, cwd="/work/proj-a", model=None,
            archived=0, att=None, role=None, nick=None, recency_ago=None, no_ms=False):
        """ago = 最后更新距今秒数；no_ms=True：只写秒级列（旧版 Codex），不写 *_ms 列。
        title 列固定写入 LEAK_TITLE（Codex 会把用户第一条消息写进 title），采集结果里不得出现。"""
        created = NOW - (created_ago if created_ago is not None else ago + 600)
        self.con.execute(
            "INSERT INTO threads (id, created_at, updated_at, cwd, title, archived, first_user_message, agent_nickname, agent_role, model, "
            "created_at_ms, updated_at_ms, preview, recency_at_ms, name, attached_thread_parent_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (tid, int(created), int(NOW - ago), cwd, LEAK_TITLE, archived, first, nick, role, model,
             None if no_ms else int(created * 1000), None if no_ms or recency_ago is not None else int((NOW - ago) * 1000),
             preview, None if recency_ago is None else int((NOW - recency_ago) * 1000), name, att),
        )
        self.con.commit()

    def edge(self, parent, child):
        self.con.execute("INSERT INTO thread_spawn_edges VALUES (?,?,'open')", (parent, child))
        self.con.commit()

    def close(self):
        self.con.close()
        self._t.cleanup()


LEAK_TITLE = "LEAK-TITLE-标记"
LEAK_PREVIEW = "LEAK-PREVIEW-标记"  # 对话内容列里的标记文本：采集结果里不得出现
LEAK_FIRST = "LEAK-FIRST-标记"


def fill(fx):
    """两端共用的仿真数据（Rust 端 fixture 逐行对应）。"""
    fx.add("live", 30, created_ago=3600, name="  跑着的\n任务 ", cwd="/work/proj-a", model="gpt-5")
    fx.add("idle", 3 * H, name=None, preview=LEAK_PREVIEW, first=LEAK_FIRST, cwd="/work/proj-b/")  # 没有线程名：用项目名，不取 title / 对话内容
    fx.add("named", 2 * H, name="命名线程", preview=LEAK_PREVIEW, first=LEAK_FIRST, cwd="")
    fx.add("blank", 100 * 60, name="  \n ", preview=LEAK_PREVIEW, first=LEAK_FIRST, cwd="/work/proj-c")  # name 清洗后为空：项目名
    fx.add("old", 40 * H, name="太旧")
    fx.add("arch", 60, name="归档的", archived=1)
    fx.add("p", 600, name="主线程")
    fx.add("c_edge", 300, name="子一", role="worker", nick="Hume")
    fx.add("c_att", 360, name="子二", att="p", nick="Hume")
    fx.add("g", 240, name="孙", role="tester")
    fx.add("c_arch", 100, name="被归档的子", att="p", archived=1)
    fx.add("orphan", 200, name="孤儿")
    fx.add("c_oldparent", 150, name="旧父的子")
    fx.add("rec", 5 * H, name="recency 兜底", recency_ago=120)  # updated_at_ms 为空，用 recency_at_ms
    fx.add("evil", 900, name="a\u202eb\u200bc " + "长" * 400)  # 格式字符被去掉，超长截断到 160
    fx.add("selfp", 700, name="自指父", att="selfp")
    fx.edge("p", "c_edge")
    fx.edge("c_edge", "g")
    fx.edge("missing", "orphan")
    fx.edge("old", "c_oldparent")


def shape(groups):
    return sorted((g["id"], g["status"], g["project"], g["title"], sorted(a["id"] for a in g["agents"])) for g in groups)


EXPECTED = [
    ("blank", "idle", "proj-c", "proj-c", []),
    ("c_oldparent", "idle", "proj-a", "旧父的子", []),
    ("evil", "idle", "proj-a", "abc " + "长" * 156, []),
    ("idle", "idle", "proj-b", "proj-b", []),
    ("live", "working", "proj-a", "跑着的 任务", []),
    ("named", "idle", "codex", "命名线程", []),
    ("orphan", "idle", "proj-a", "孤儿", []),
    ("p", "idle", "proj-a", "主线程", ["c_att", "c_edge", "g"]),
    ("rec", "idle", "proj-a", "recency 兜底", []),
    ("selfp", "idle", "proj-a", "自指父", []),
]


class Pure(unittest.TestCase):
    def test_project_of(self):
        self.assertEqual(codex.project_of("/a/b/my proj"), "my proj")
        self.assertEqual(codex.project_of("/a/b/c/"), "c")
        self.assertEqual(codex.project_of("C:\\Users\\x\\proj"), "proj")
        for empty in ("", None, "/", "///"):
            self.assertEqual(codex.project_of(empty), "codex")

    def test_one_line(self):
        self.assertEqual(codex.one_line("  a\n\tb \u202e c  ", 50), "a b c")
        self.assertEqual(codex.one_line("一二三四", 2), "一二")
        self.assertEqual(codex.one_line("ab \u200b cd", 50), "ab cd")  # 去掉格式字符后留下的双空格也压掉
        self.assertEqual(codex.one_line(None, 5), "")

    def test_root_of(self):
        self.assertEqual(codex.root_of("~/.codex", "/x/ch"), Path("/x/ch"))  # 默认目录 + CODEX_HOME：以 CODEX_HOME 为准
        self.assertEqual(codex.root_of("/custom/dir", "/x/ch"), Path("/custom/dir"))  # 档位显式写了别的 dir：不被覆盖
        self.assertEqual(codex.root_of("~/.codex", ""), Path(os.path.expanduser("~/.codex")))
        self.assertEqual(codex.root_of("~/.codex", None) if "CODEX_HOME" not in os.environ else Path(os.path.expanduser("~/.codex")),
                         Path(os.path.expanduser("~/.codex")))


class Collect(unittest.TestCase):
    def setUp(self):
        self.fx = Fixture()

    def tearDown(self):
        self.fx.close()

    def run_collect(self, hours=12):
        return codex.collect(self.fx.root, NOW - hours * H, NOW)

    def test_full_fixture(self):
        fill(self.fx)
        got = self.run_collect()
        self.assertEqual(shape(got), EXPECTED)
        by = {g["id"]: g for g in got}
        live = by["live"]
        self.assertEqual(live["model"], "gpt-5")
        self.assertIsNone(live["tool"])
        self.assertIsNone(live["reply"])
        self.assertAlmostEqual(live["start"] / 1000, NOW - 3600, delta=3)
        self.assertAlmostEqual(live["last"] / 1000, NOW - 30, delta=3)
        self.assertIsNone(by["idle"]["model"])
        agents = {a["id"]: a for a in by["p"]["agents"]}
        self.assertEqual((agents["c_edge"]["agent_name"], agents["c_att"]["agent_name"], agents["g"]["agent_name"]), ("worker", "Hume", "tester"))
        self.assertAlmostEqual(by["rec"]["last"] / 1000, NOW - 120, delta=3)  # updated_at_ms 缺则用 recency_at_ms
        self.assertEqual(len(by["evil"]["title"]), 160)

    def test_title_never_from_conversation_columns(self):
        fill(self.fx)
        got = self.run_collect()
        self.assertNotIn("LEAK-", repr(got))  # title / preview / first_user_message 的内容不出现在任何字段里
        by = {g["id"]: g for g in got}
        self.assertEqual((by["idle"]["title"], by["idle"]["project"]), ("proj-b", "proj-b"))  # name 为空：标题是项目名
        self.assertEqual(by["named"]["title"], "命名线程")  # name 有值：用 name
        self.assertEqual((by["named"]["project"], by["blank"]["title"]), ("codex", "proj-c"))  # cwd 为空项目名是 codex；name 只有空白按没有处理

    def test_sql_does_not_touch_conversation_columns(self):
        fill(self.fx)
        stmts = []
        orig = codex._ro

        def spy(path):
            con = orig(path)
            con.set_trace_callback(stmts.append)
            return con

        codex._ro = spy
        try:
            self.run_collect()
        finally:
            codex._ro = orig
        sql = " ".join(stmts).lower()
        self.assertIn("from threads", sql)
        for col in ("title", "preview", "first_user_message"):
            self.assertIsNone(re.search(rf"\b{col}\b", sql), col)  # 词边界：不误伤 thread_title 之类别的列名

    def test_live_kept_beyond_horizon(self):
        self.fx.add("busy", 30, name="窗口比 90 秒还短")
        self.fx.add("quiet", 3600, name="早就停了")
        got = codex.collect(self.fx.root, NOW - 10, NOW)  # 窗口 10 秒：30 秒前更新的仍算执行中，保留
        self.assertEqual([(g["id"], g["status"]) for g in got], [("busy", "working")])

    def test_database_is_not_modified(self):
        fill(self.fx)
        before = self.fx.db.read_bytes()
        self.run_collect()
        self.assertEqual(self.fx.db.read_bytes(), before)
        self.assertEqual(sorted(p.name for p in self.fx.root.iterdir()), [codex.DB_NAME])

    def test_missing_dir_or_db(self):
        self.assertEqual(codex.collect(self.fx.root / "nope", NOW - H, NOW), [])
        (self.fx.root / codex.DB_NAME).unlink()
        self.assertEqual(self.run_collect(), [])

    def test_corrupt_db_returns_empty(self):
        self.fx.close()
        self.fx = Fixture(schema=None, edges=None)
        self.fx.con.close()
        self.fx.db.write_bytes(b"this is not sqlite" * 100)
        self.assertEqual(self.run_collect(), [])
        self.fx.con = sqlite3.connect(":memory:")  # 让 tearDown 能正常 close

    def test_locked_db_returns_empty(self):
        fill(self.fx)
        locker = sqlite3.connect(self.fx.db, isolation_level=None)
        locker.execute("BEGIN EXCLUSIVE")
        try:
            t = time.time()
            self.assertEqual(self.run_collect(), [])  # 等 1 秒忙等待后放弃，不抛异常
            self.assertLess(time.time() - t, 5)
        finally:
            locker.execute("ROLLBACK")
            locker.close()
        self.assertEqual(len(self.run_collect()), len(EXPECTED))  # 锁释放后恢复

    def test_no_threads_table(self):
        self.fx.close()
        self.fx = Fixture(schema="CREATE TABLE other (x INTEGER)", edges=None)
        self.assertEqual(self.run_collect(), [])


class Degraded(unittest.TestCase):
    """Codex 版本不同：缺列 / 缺表时按已有字段尽量输出，不抛异常。"""

    def check(self, schema, edges, rows, want):
        fx = Fixture(schema=schema, edges=edges)
        try:
            rows(fx)
            got = codex.collect(fx.root, NOW - 12 * H, NOW)
        finally:
            fx.close()
        self.assertEqual(shape(got), want)

    def test_minimal_columns(self):
        def rows(fx):
            fx.con.execute("INSERT INTO threads VALUES ('a', '只有名字', ?, ?)", (int((NOW - 3600) * 1000), int((NOW - 600) * 1000)))
            fx.con.commit()
        self.check("CREATE TABLE threads (id TEXT, name TEXT, created_at_ms INTEGER, updated_at_ms INTEGER)", None, rows,
                   [("a", "idle", "codex", "只有名字", [])])

    def test_title_only_schema_gives_project_name(self):
        def rows(fx):
            fx.con.execute("INSERT INTO threads VALUES ('a', ?, ?, ?, '/w/proj-x')", (LEAK_TITLE, int((NOW - 3600) * 1000), int((NOW - 600) * 1000)))
            fx.con.commit()
        self.check("CREATE TABLE threads (id TEXT, title TEXT, created_at_ms INTEGER, updated_at_ms INTEGER, cwd TEXT)", None, rows,
                   [("a", "idle", "proj-x", "proj-x", [])])  # 没有 name 列：不退回读 title

    def test_seconds_only_columns(self):
        def rows(fx):
            fx.con.execute("INSERT INTO threads VALUES ('a', '旧版', ?, ?, '/w/old-proj')", (int(NOW - 3600), int(NOW - 10)))
            fx.con.commit()
        self.check("CREATE TABLE threads (id TEXT, name TEXT, created_at INTEGER, updated_at INTEGER, cwd TEXT)", None, rows,
                   [("a", "working", "old-proj", "旧版", [])])

    def test_no_time_columns(self):
        def rows(fx):
            fx.con.execute("INSERT INTO threads VALUES ('a', '没有时间')")
            fx.con.commit()
        self.check("CREATE TABLE threads (id TEXT, name TEXT)", None, rows, [])

    def test_no_id_column(self):
        self.check("CREATE TABLE threads (name TEXT, updated_at_ms INTEGER)", None, lambda fx: None, [])

    def test_no_edges_table_uses_attached_parent(self):
        def rows(fx):
            fx.add("p", 700, name="父")
            fx.add("c", 600, name="子", att="p")
        self.check(FULL, None, rows, [("p", "idle", "proj-a", "父", ["c"])])

    def test_edges_table_without_expected_columns(self):
        def rows(fx):
            fx.add("p", 700, name="父")
            fx.add("c", 600, name="子", att="p")
        self.check(FULL, "CREATE TABLE thread_spawn_edges (a TEXT, b TEXT)", rows, [("p", "idle", "proj-a", "父", ["c"])])

    def test_non_text_columns_do_not_break(self):
        def rows(fx):
            fx.con.execute("INSERT INTO threads (id, name, cwd, model, updated_at_ms, created_at_ms) VALUES (1, ?, ?, ?, ?, 'x')",
                           (b"\xff\xfe-blob", 12345, 1.5, int((NOW - 600) * 1000)))
            fx.con.commit()
        self.check(FULL, None, rows, [("1", "idle", "12345", "\ufffd\ufffd-blob", [])])


class ScanIntegration(unittest.TestCase):
    def test_scan_adds_codex_source(self):
        fx = Fixture()
        try:
            fx.add("p", 20, name="主任务")
            fx.add("s", 15, name="子任务", att="p", role="worker")
            fx.add("old", 5 * H, name="早完成的")
            src = {"id": "codex", "label": "Codex", "dir": str(fx.root), "kind": "codex"}
            st = server.scan([src], 12)
            st2 = server.scan([src], 1)  # 窗口 1 小时：早完成的不在
        finally:
            fx.close()
        self.assertEqual([(s["id"], s["sessions"], s["agents"], s["working"], s["online"]) for s in st["sources"]], [("codex", 2, 1, 1, 1)])
        self.assertEqual([(s["sessions"], s["working"]) for s in st2["sources"]], [(1, 1)])
        by = {l["id"]: l for l in st["leads"]}
        self.assertEqual((by["p"]["src"], by["p"]["status"], by["p"]["project"], by["p"]["agents"][0]["type"]), ("codex", "working", "proj-a", "worker"))
        self.assertEqual(by["old"]["status"], "done")  # 没有会话登记：不在运行就算已完成
        self.assertTrue(any(e["kind"] == "done" and e["lid"] == "old" for e in st["events"]))
        self.assertTrue(any(e["kind"] == "on" and e["aid"] == "s" for e in st["events"]))
        self.assertEqual(len(server.sanitize(st)["leads"]), 2)  # 能通过 hub 的入参校验

    def test_missing_db_gives_empty_source_and_other_sources_unaffected(self):
        with tempfile.TemporaryDirectory() as d:
            src = {"id": "codex", "label": "Codex", "dir": str(Path(d) / "nope"), "kind": "codex"}
            cli = {"id": "cli", "label": "claude", "dir": str(Path(d) / "nope2"), "entry": None}
            st = server.scan([cli, src], 12)
        self.assertEqual(sorted((s["id"], s["sessions"], s["working"]) for s in st["sources"]), [("cli", 0, 0), ("codex", 0, 0)])

    def test_collector_exception_is_contained(self):
        orig = server.DB_KINDS["codex"]
        server.DB_KINDS["codex"] = lambda s, h: (_ for _ in ()).throw(RuntimeError("boom"))
        try:
            st = server.scan([{"id": "codex", "label": "Codex", "dir": "/x", "kind": "codex"}], 12)
        finally:
            server.DB_KINDS["codex"] = orig
        self.assertEqual([(s["id"], s["sessions"]) for s in st["sources"]], [("codex", 0)])

    def test_non_string_kind_is_claude_source_and_does_not_break_scan(self):
        # kind 写成列表 / 对象（不可哈希）时按普通 Claude 档位处理；改回 `s.get("kind") in DB_KINDS` 会抛 TypeError
        with tempfile.TemporaryDirectory() as d:
            srcs = [
                {"id": "lst", "label": "list kind", "dir": d, "kind": ["codex"], "entry": None},
                {"id": "obj", "label": "obj kind", "dir": d, "kind": {"k": "codex"}, "entry": None},
            ]
            st = server.scan(srcs, 12)
        self.assertEqual(sorted(s["id"] for s in st["sources"]), ["lst", "obj"])
        self.assertIsNone(server.db_kind({"kind": ["codex"]}))
        self.assertIsNone(server.db_kind({"kind": {"k": "codex"}}))
        self.assertIsNone(server.db_kind({}))
        self.assertEqual(server.db_kind({"kind": "codex"}), "codex")

    def test_default_sources_include_codex(self):
        (s,) = [x for x in server.DEFAULT_SOURCES if x["id"] == "codex"]
        self.assertEqual((s["label"], s["dir"], s["kind"]), ("Codex", "~/.codex", "codex"))


if __name__ == "__main__":
    unittest.main()
