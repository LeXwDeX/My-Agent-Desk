"""Antigravity 采集单测：用临时目录里造的 conversation_summaries.db / 会话库 / annotations，不碰真实数据。
运行：python3 -m unittest discover -s tests
"""
import json
import os
import sqlite3
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import antigravity  # noqa: E402
import server  # noqa: E402

NOW = time.time()


def iso(ago):
    return time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime(NOW - ago)) + ".123456+00:00"


def varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        out += bytes([b | (0x80 if n else 0)])
        if not n:
            return out


def raw_summary(created):
    ts = b"\x08" + varint(int(created))
    return b"\x10" + varint(5) + b"\x3a" + varint(len(ts)) + ts  # field 2 步数，field 7 创建时间


class Fixture:
    def __init__(self):
        self._t = tempfile.TemporaryDirectory()
        self.root = Path(self._t.name)
        (self.root / "conversations").mkdir()
        (self.root / "annotations").mkdir()
        con = sqlite3.connect(self.root / "conversation_summaries.db")
        con.execute(
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text, step_count integer, "
            "last_modified_time text, workspace_uris text, status text, parent_conversation_id text, agent_name text, "
            "not_fully_idle numeric, killed numeric, raw_summary blob)"
        )
        self.con = con

    def add(self, cid, title, ago, ws='["file:///work/proj-a"]', status="CASCADE_RUN_STATUS_IDLE", parent="", agent="",
            busy=0, killed=0, created_ago=None, archived=False, conv_db=None):
        created = NOW - (created_ago if created_ago is not None else ago + 600)
        self.con.execute(
            "INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            (cid, title, 5, iso(ago), ws, status, parent, agent, busy, killed, raw_summary(created)),
        )
        self.con.commit()
        if archived:
            (self.root / "annotations" / f"{cid}.pbtxt").write_text('title:"x"  archived:true  last_user_view_time:{seconds:1}')
        if conv_db is not None:
            self.conv(cid, **conv_db)

    def conv(self, cid, model=b"gemini-4-neon", tool=b"run_command", summary="Deploy the thing", old=False):
        p = self.root / "conversations" / f"{cid}.db"
        c = sqlite3.connect(p)
        c.execute("CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob, size integer)")
        c.execute("CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, step_payload blob)")
        c.execute("INSERT INTO gen_metadata VALUES (1, ?, 100)", (b"\x12\x02gemini_model\x1a" + model,))
        c.execute("INSERT INTO gen_metadata VALUES (2, ?, 9999999)", (b"gemini-3.5-flash-lite claude-opus-9-9",))  # 大行：忽略
        payload = lambda s: b"call_123\x12" + bytes([len(tool)]) + tool + b'{"toolSummary":' + json.dumps(s).encode() + b"}"
        c.execute("INSERT INTO steps VALUES (1, 132, ?)", (payload(summary),))
        c.execute("INSERT INTO steps VALUES (2, 132, ?)", (b"call_456\x12\x09read_file{}",))  # 最新一次没有摘要
        c.commit()
        c.close()
        if old:
            t = NOW - 3600
            os.utime(p, (t, t))

    def close(self):
        self.con.close()
        self._t.cleanup()


class Pure(unittest.TestCase):
    def test_parse_ts(self):
        self.assertEqual(antigravity.parse_ts("2026-12-09 03:03:05.81449+00:00"), 1796785385814)
        self.assertEqual(antigravity.parse_ts("2026-12-09T03:03:05Z"), 1796785385000)
        self.assertIsNone(antigravity.parse_ts("昨天"))
        self.assertIsNone(antigravity.parse_ts(None))

    def test_project_of(self):
        self.assertEqual(antigravity.project_of('["file:///a/b/my%20proj"]'), "my proj")
        self.assertEqual(antigravity.project_of("[]"), "antigravity")
        self.assertEqual(antigravity.project_of("坏的"), "antigravity")
        self.assertEqual(antigravity.project_of('["proj"]'), "proj")  # 同 Rust：不带 :// 的整串当路径
        self.assertEqual(antigravity.project_of('"file:///a/b"'), "antigravity")  # 不是数组：同 Rust，不逐字符当 URI
        self.assertEqual(antigravity.project_of('["vscode-remote://ssh-remote+[fe80::1]/home/p?x#y"]'), "p")  # urlparse 抛错也不炸

    def test_created_ms(self):
        self.assertEqual(antigravity.created_ms(raw_summary(1_796_000_000)), 1_796_000_000_000)
        self.assertIsNone(antigravity.created_ms(b"\x10\x05"))
        self.assertIsNone(antigravity.created_ms(b"\xff"))
        self.assertIsNone(antigravity.created_ms(None))
        self.assertIsNone(antigravity.created_ms(b"\x3a\x10\x08" + varint(1_796_000_000)))  # 子消息长度越界（同 Rust）


class Collect(unittest.TestCase):
    def setUp(self):
        self.fx = Fixture()
        antigravity._CACHE.clear()

    def tearDown(self):
        self.fx.close()

    def run_collect(self, hours=12):
        return antigravity.collect(self.fx.root, NOW - hours * 3600, NOW)

    def test_missing_dir_or_db(self):
        self.assertEqual(antigravity.collect(self.fx.root / "nope", 0, NOW), [])
        self.assertEqual(antigravity.collect(Path(tempfile.gettempdir()) / "agy-none", 0, NOW), [])

    def test_basic_lead_with_detail(self):
        self.fx.add("c1", "修部署", ago=7200, conv_db={"old": True})
        (lead,) = self.run_collect()
        self.assertEqual((lead["title"], lead["project"], lead["status"]), ("修部署", "proj-a", "idle"))
        self.assertEqual(lead["model"], "gemini-4-neon")  # 大行里的 claude-opus-9-9 不算
        self.assertEqual(lead["tool"], "read_file")        # 最新一次调用
        self.assertEqual(lead["reply"], "Deploy the thing")  # 最近一条带摘要的
        self.assertAlmostEqual(lead["start"] / 1000, NOW - 7800, delta=2)

    def test_archive_flag_ignores_quoted_title(self):
        self.fx.add("quoted", "标题里带字样", ago=60)
        self.fx.add("real", "真归档", ago=60)
        ann = self.fx.root / "annotations"
        (ann / "quoted.pbtxt").write_text('title:"Fix archived:true detection \\" archived:true"  archived:false')
        (ann / "real.pbtxt").write_text("title:'it\\'s fine'  archived:true")
        self.assertEqual(antigravity.archived_ids(self.fx.root), {"real"})
        self.assertEqual([l["id"] for l in self.run_collect()], ["quoted"])

    def test_archived_and_old_filtered(self):
        self.fx.add("old", "旧的", ago=40 * 3600)
        self.fx.add("arch", "归档的", ago=60, archived=True)
        self.fx.add("new", "新的", ago=60)
        self.assertEqual([l["id"] for l in self.run_collect()], ["new"])

    def test_running_status_kept_even_when_old(self):
        self.fx.add("busy", "跑着", ago=40 * 3600, busy=1)
        self.fx.add("dead", "被杀", ago=60, killed=1)
        got = {l["id"]: l["status"] for l in self.run_collect()}
        self.assertEqual(got, {"busy": "working", "dead": "stopped"})

    def test_fresh_conversation_db_means_working(self):
        self.fx.add("c1", "刚写过", ago=3600, conv_db={})  # 会话库刚创建，mtime 是现在
        (lead,) = self.run_collect()
        self.assertEqual(lead["status"], "working")

    def test_subagents_attach_to_parent(self):
        self.fx.add("p", "主", ago=60)
        self.fx.add("s", "子任务", ago=30, parent="p", agent="coder")
        self.fx.add("orphan", "孤儿子会话", ago=30, parent="missing")
        leads = {l["id"]: l for l in self.run_collect()}
        self.assertEqual(set(leads), {"p", "orphan"})  # 父会话不在范围内（归档/过旧）的子会话，自己当主会话显示，不丢活
        self.assertEqual([a["id"] for a in leads["p"]["agents"]], ["s"])

    def test_nested_subagents_attach_to_root(self):
        self.fx.add("p", "主", ago=60)
        self.fx.add("s", "子", ago=50, parent="p", agent="coder")
        self.fx.add("g", "孙", ago=40, parent="s", agent="tester")
        (lead,) = self.run_collect()
        self.assertEqual(sorted(a["id"] for a in lead["agents"]), ["g", "s"])

    def test_fresh_wal_means_working(self):
        self.fx.add("c1", "写在 WAL 里", ago=3600, conv_db={"old": True})
        (self.fx.root / "conversations" / "c1.db-wal").write_bytes(b"\x37\x7f\x06\x82" + b"\0" * 28)  # 主库没变，-wal 刚写过
        (lead,) = self.run_collect()
        self.assertEqual(lead["status"], "working")

    def test_empty_wal_is_not_activity(self):
        # 只读打开 WAL 库时 SQLite 会自己建 0 字节的 -wal：不能因此把会话当成正在工作、也不能把最后活动时间推到现在
        self.fx.add("c1", "只读打开留下的空 WAL", ago=3600, conv_db={"old": True})
        (self.fx.root / "conversations" / "c1.db-wal").write_bytes(b"")
        (lead,) = self.run_collect()
        self.assertEqual(lead["status"], "idle")
        self.assertLess(lead["last"] / 1000, NOW - 3000)

    def test_inactive_status_is_not_running(self):
        self.fx.add("c1", "停着", ago=40 * 3600, status="CASCADE_RUN_STATUS_INACTIVE")
        self.assertEqual(self.run_collect(), [])

    def test_non_text_columns_do_not_break(self):
        self.fx.add("c1", b"bytes-title", ago=60, status=3)
        (lead,) = self.run_collect()
        self.assertEqual((lead["title"], lead["status"]), ("bytes-title", "idle"))  # 同 Rust text()：BLOB 按 UTF-8 解码

    def test_text_typed_detail_column_gives_empty_detail(self):
        self.fx.add("c1", "细节列类型不对", ago=60, conv_db={})
        c = sqlite3.connect(self.fx.root / "conversations" / "c1.db")
        c.execute("INSERT INTO gen_metadata VALUES (3, 'gemini-9-text', 100)")  # TEXT 而不是 BLOB
        c.commit()
        c.close()
        (lead,) = self.run_collect()
        self.assertEqual((lead["model"], lead["tool"], lead["reply"]), (None, None, None))  # 同 Rust：整条细节作废

    def test_broken_conversation_db_does_not_break(self):
        self.fx.add("c1", "库坏了", ago=60)
        (self.fx.root / "conversations" / "c1.db").write_bytes(b"not sqlite")
        (lead,) = self.run_collect()
        self.assertIsNone(lead["model"])
        self.assertIn(str(self.fx.root / "conversations" / "c1.db"), antigravity._CACHE)  # 坏库不是暂时性错误：按签名缓存，不每轮重开


class ScanIntegration(unittest.TestCase):
    def test_scan_adds_antigravity_source(self):
        fx = Fixture()
        antigravity._CACHE.clear()
        try:
            fx.add("p", "主任务", ago=60, busy=1, conv_db={})
            fx.add("s", "子任务", ago=30, parent="p", agent="coder", busy=1)
            src = {"id": "agy", "label": "Antigravity", "dir": str(fx.root), "kind": "antigravity"}
            st = server.scan([src], 12)
        finally:
            fx.close()
        self.assertEqual([(s["id"], s["sessions"], s["agents"], s["working"]) for s in st["sources"]], [("agy", 1, 1, 1)])
        (lead,) = st["leads"]
        self.assertEqual((lead["src"], lead["status"], lead["project"]), ("agy", "working", "proj-a"))
        self.assertEqual(lead["agents"][0]["type"], "coder")
        self.assertTrue(any(e["kind"] == "on" and e["aid"] for e in st["events"]))
        clean = server.sanitize(st)  # 能通过 hub 的入参校验
        self.assertEqual(len(clean["leads"]), 1)

    def test_working_subagent_promotes_stopped_lead_and_sorts_first(self):
        fx = Fixture()
        antigravity._CACHE.clear()
        try:
            fx.add("p", "被停的主会话", ago=60, killed=1)
            fx.add("done", "早完成的子任务", ago=20, parent="p", agent="coder")
            fx.add("run", "还在跑的子任务", ago=50, parent="p", agent="tester", busy=1)
            src = {"id": "agy", "label": "Antigravity", "dir": str(fx.root), "kind": "antigravity"}
            st = server.scan([src], 12)
        finally:
            fx.close()
        (lead,) = st["leads"]
        self.assertEqual(lead["status"], "working")  # 同 Claude 档位：任一子 agent 在工作，stopped 主会话也提升
        self.assertEqual([a["id"] for a in lead["agents"]], ["run", "done"])  # 在工作的排前面
        self.assertFalse(any(e["kind"] == "stopped" and e["aid"] is None for e in st["events"]))

    def test_default_sources_include_antigravity(self):
        self.assertIn("agy", [s["id"] for s in server.DEFAULT_SOURCES])


if __name__ == "__main__":
    unittest.main()
