"""订阅用量采集单测：临时目录造数据，不碰真实配置，不联网。
运行：python3 -m unittest discover -s tests
"""
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
os.environ["DECK_CODEX_BIN"] = "/nonexistent/codex"  # 这里的用例只测 rollout 快照：不让它启动真实的 codex app-server
import quota  # noqa: E402
import server  # noqa: E402

NOW = 1_800_000_000_000  # 毫秒
DAY = 86_400_000


def tc(ts, p5, p7, r5, r7):
    return json.dumps({"timestamp": ts, "payload": {"type": "token_count", "rate_limits": {
        "primary": {"used_percent": p5, "window_minutes": 300, "resets_at": r5},
        "secondary": {"used_percent": p7, "window_minutes": 10080, "resets_at": r7},
        "plan_type": "plus"}}})


class RollTest(unittest.TestCase):
    def test_rules(self):
        self.assertEqual(quota.roll_window(NOW + 1000, 604800, NOW), (NOW + 1000, False))
        r, est = quota.roll_window(NOW - 10 * DAY, 604800, NOW)
        self.assertTrue(est and NOW < r <= NOW + 7 * DAY)
        self.assertGreater(quota.roll_window(NOW, 604800, NOW)[0], NOW)  # 刚好等于 now 也算过期
        self.assertEqual(quota.roll_window(NOW - 1, 18000, NOW), (None, True))  # 短窗口：没有进行中的窗口
        self.assertEqual(quota.roll_window(NOW - 1, None, NOW), (None, True))
        self.assertEqual(quota.roll_window(None, 604800, NOW), (None, False))
        w = quota.make_window("k", "l", 80, NOW - 1, 18000, NOW)
        self.assertEqual((w["used"], w["resets_at"], w["est"]), (None, None, True))


class ClaudeTest(unittest.TestCase):
    def test_file(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            self.assertIsNone(quota.claude_quota(d, NOW))
            f = {"at": NOW - 60000, "rate_limits": {
                "five_hour": {"used_percentage": 23.456, "resets_at": (NOW + 3600000) // 1000},
                "seven_day": {"used_percentage": 41.2, "resets_at": (NOW - DAY) // 1000}, "junk": 1}}
            (d / quota.CLAUDE_FILE).write_text(json.dumps(f))
            q = quota.claude_quota(d, NOW)
            self.assertEqual(q["at"], NOW - 60000)
            self.assertEqual([(w["used"], w["est"]) for w in q["windows"][:1]], [(23.46, False)])
            w7 = q["windows"][1]
            self.assertTrue(w7["est"] and w7["used"] is None and w7["resets_at"] > NOW)
            # 订阅按模型单列的周额度（Fable）：紧跟在通用（seven_day）之后，窗口长度同为 7 天
            f["rate_limits"]["seven_day_fable"] = {"used_percentage": 18, "resets_at": (NOW + DAY) // 1000}
            (d / quota.CLAUDE_FILE).write_text(json.dumps(f))
            wf = quota.claude_quota(d, NOW)["windows"]
            self.assertEqual([w["key"] for w in wf], ["five_hour", "seven_day", "seven_day_fable"])
            self.assertEqual((wf[2]["label"], wf[2]["used"], wf[2]["est"]), ("Fable 5", 18.0, False))
            (d / quota.CLAUDE_FILE).write_text("坏的")
            self.assertIsNone(quota.claude_quota(d, NOW))
            (d / quota.CLAUDE_FILE).write_text(json.dumps({"at": NOW, "rate_limits": {}}))
            self.assertIsNone(quota.claude_quota(d, NOW))


class CodexTest(unittest.TestCase):
    def test_latest_snapshot_and_expiry(self):
        quota._CODEX_CACHE.clear()
        s = NOW // 1000
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            for rel, lines in (
                ("sessions/2026/12/01/rollout-2026-12-01T01-00-00-a.jsonl", [tc("2027-01-15T07:00:00.000Z", 10, 20, s + 100, s + 200000)]),
                ("sessions/2026/12/09/rollout-2026-12-09T09-00-00-b.jsonl", [
                    json.dumps({"timestamp": "2027-01-15T08:00:00.000Z", "payload": {"type": "message"}}),
                    tc("2027-01-15T08:00:01.000Z", 30, 40, s + 5000, s + 300000),
                    json.dumps({"timestamp": "2027-01-15T08:00:02.000Z", "payload": {"type": "token_count", "rate_limits": None}}),
                    # 空快照与按模型单列的额度都不能盖掉前面账号级的快照
                    json.dumps({"timestamp": "2027-01-15T08:00:03.000Z", "payload": {"type": "token_count", "rate_limits": {
                        "limit_id": "codex", "primary": None, "secondary": None}}}),
                    json.dumps({"timestamp": "2027-01-15T08:00:04.000Z", "payload": {"type": "token_count", "rate_limits": {
                        "limit_id": "codex_spark", "primary": {"used_percent": 99, "window_minutes": 300, "resets_at": s + 100}}}})]),
            ):
                p = d / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("\n".join(lines) + "\n")
            q = quota.codex_quota(d, NOW)
            self.assertEqual(q["plan"], "plus")
            self.assertEqual([(w["label"], w["used"]) for w in q["windows"]], [("5 小时", 30.0), ("7 天", 40.0)])
            late = NOW + 400_000_000
            q2 = quota.codex_quota(d, late)
            self.assertEqual((q2["windows"][0]["used"], q2["windows"][0]["resets_at"], q2["windows"][0]["est"]), (None, None, True))
            self.assertGreater(q2["windows"][1]["resets_at"], late)
            self.assertIsNone(quota.codex_quota(d / "none", NOW))


class CodexMtimeTest(unittest.TestCase):
    def test_resumed_old_session_wins(self):
        quota._CODEX_CACHE.clear()
        s = NOW // 1000
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            for i in range(6):
                p = d / f"sessions/2026/12/0{i + 1}/rollout-2026-12-0{i + 1}T01-00-00-n{i}.jsonl"
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(tc("2027-01-15T07:00:00.000Z", 10, 10, s + 100, s + 200000) + "\n")
            old = d / "sessions/2026/11/01/rollout-2026-11-01T01-00-00-old.jsonl"
            old.parent.mkdir(parents=True, exist_ok=True)
            old.write_text(tc("2027-01-15T09:00:00.000Z", 90, 90, s + 100, s + 200000) + "\n")
            os.utime(old, (time.time() + 5, time.time() + 5))  # 旧日期目录里的会话刚被 resume
            self.assertEqual(quota.codex_quota(d, NOW)["windows"][0]["used"], 90.0)

    def test_walk_skips_symlinks_and_deep_dirs(self):
        quota._CODEX_CACHE.clear()
        s = NOW // 1000
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            real = d / "sessions/2026/12/01/rollout-2026-12-01T01-00-00-a.jsonl"
            real.parent.mkdir(parents=True)
            real.write_text(tc("2027-01-15T07:00:00.000Z", 10, 10, s + 100, s + 200000) + "\n")
            out = d / "elsewhere"
            out.mkdir()
            (out / "rollout-x.jsonl").write_text(tc("2027-01-15T09:00:00.000Z", 90, 90, s + 100, s + 200000) + "\n")
            (d / "sessions/2026/12/02").symlink_to(out, target_is_directory=True)  # 符号链接目录不跟随
            (d / "sessions/2026/12/01/rollout-link.jsonl").symlink_to(out / "rollout-x.jsonl")  # 符号链接文件不收
            deep = d / "sessions/a/b/c/d/e/rollout-deep.jsonl"  # 超出深度（同 deck-push）
            deep.parent.mkdir(parents=True)
            deep.write_text(tc("2027-01-15T09:00:00.000Z", 80, 80, s + 100, s + 200000) + "\n")
            self.assertEqual(quota._codex_recent_files(d), [real])
            self.assertEqual(quota.codex_quota(d, NOW)["windows"][0]["used"], 10.0)


STATUS = {"userStatus": {"name": "不读", "email": "不读", "userTier": {"name": "Google AI Pro"},
                         "cascadeModelConfigData": {"clientModelConfigs": [
                             {"label": "Gemini 4 Neon (High)", "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2027-01-20T13:17:45Z"}},
                             {"label": "Orchestrator (Neon)", "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2027-01-20T13:17:45Z"}},
                             {"label": "Gemini 4 Carbon", "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2027-01-20T13:17:45Z"}},
                             {"label": "Claude Opus 5.5 (Low)", "quotaInfo": {"remainingFraction": 1, "resetTime": "2027-01-15T09:48:14Z"}},
                             {"label": "无额度模型"},
                             {"label": "用尽", "quotaInfo": {"resetTime": "2027-01-18T00:00:00Z"}}]}}}


class AgyTest(unittest.TestCase):
    def test_groups_and_exhausted(self):
        now = quota.parse_iso_ms("2027-01-15T04:00:00Z")
        q = quota.agy_parse(STATUS, now)
        self.assertEqual(q["plan"], "Google AI Pro")
        self.assertEqual([(w["label"], w["used"]) for w in q["windows"]], [("Claude", 0.0), ("用尽", 100.0), ("Gemini", 90.0)])
        self.assertEqual(q["windows"][2]["key"], "g2")
        self.assertNotIn("不读", json.dumps(q, ensure_ascii=False))  # 账号信息不进输出
        q2 = quota.agy_parse(STATUS, quota.parse_iso_ms("2027-01-16T00:00:00Z"))
        w = q2["windows"][0]
        self.assertEqual((w["used"], w["resets_at"], w["est"]), (None, None, True))
        self.assertIsNone(quota.agy_parse({"userStatus": {}}, now))
        self.assertIsNone(quota.agy_parse([], now))

    def test_endpoint_checks(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "daemon").mkdir()
            w = lambda v: (d / "daemon" / "hub_1.json").write_text(json.dumps(v))  # noqa: E731
            w({"pid": os.getpid(), "httpPort": 58563, "csrfToken": "abc-123"})
            self.assertEqual(quota._agy_endpoint(d)[0], 58563)
            w({"pid": 2_000_000_000, "httpPort": 58563, "csrfToken": "abc-123"})
            self.assertIsNone(quota._agy_endpoint(d))
            w({"pid": os.getpid(), "httpPort": 0, "csrfToken": "abc"})
            self.assertIsNone(quota._agy_endpoint(d))
            w({"pid": os.getpid(), "httpPort": 1000, "csrfToken": "a b\r\nHost: x"})
            self.assertIsNone(quota._agy_endpoint(d))
            w({"pid": os.getpid(), "httpPort": 1000, "csrfToken": "tök"})  # 非 ASCII 令牌与 deck-push 一样拒收
            self.assertIsNone(quota._agy_endpoint(d))
            w([1, 2])  # 不是对象
            self.assertIsNone(quota._agy_endpoint(d))


class IsolationTest(unittest.TestCase):
    def test_one_bad_source_does_not_hide_others(self):
        quota._CODEX_CACHE.clear()
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "claude").mkdir()
            (d / "claude" / quota.CLAUDE_FILE).write_text(json.dumps(
                {"at": NOW, "rate_limits": {"five_hour": {"used_percentage": 5, "resets_at": NOW // 1000 + 600}}}))
            bad = d / "codex/sessions/2026/12/09/rollout-x.jsonl.zst"
            bad.parent.mkdir(parents=True)
            bad.write_bytes(b"not zstd")  # Python 3.14+ 会真的去解压：ZstdError 不能冒出去
            (d / "bad-claude").mkdir()
            (d / "bad-claude" / quota.CLAUDE_FILE).write_text('{"at": NaN, "rate_limits": {"five_hour": {}}}')
            q = quota.collect([{"id": "cli", "dir": str(d / "claude")}, {"id": "codex", "dir": str(d / "codex"), "kind": "codex"},
                               {"id": "x", "dir": str(d / "bad-claude")}], NOW)
            self.assertEqual([x["id"] for x in q], ["cli"])


class HubTest(unittest.TestCase):
    def state(self, quotas):
        return {"now": NOW, "hours": 12, "sources": [], "leads": [], "events": [], "quotas": quotas}

    def test_sanitize_and_merge(self):
        bad = [{"id": "BAD ID", "at": NOW, "windows": [{"key": "a"}]},
               {"id": "codex", "label": "Co‮dex", "plan": "plus", "at": NOW,
                "windows": [{"key": "primary", "label": "5 小时", "used": 1e9, "resets_at": NOW + 1, "est": 1}, "x"]}]
        c = server.sanitize(self.state(bad))["quotas"]
        self.assertEqual(len(c), 1)
        self.assertEqual(c[0]["label"], "Codex")  # 方向覆盖字符被清掉
        self.assertEqual(c[0]["windows"][0]["used"], 1000.0)
        self.assertIs(c[0]["windows"][0]["est"], True)
        self.assertEqual(server.sanitize({**self.state([]), "quotas": "x"})["quotas"], [])
        self.assertEqual(server.sanitize({k: v for k, v in self.state([]).items() if k != "quotas"})["quotas"], [])

    def test_skew_shifts_snapshot_time_but_not_reset_time(self):
        h = server.Hub("x", 90)
        real = int(time.time() * 1000)
        q = [{"id": "codex", "label": "Codex", "plan": None, "at": real + 3_600_000,
              "windows": [{"key": "p", "label": "5 小时", "used": 5, "resets_at": real + 7_200_000, "est": False}]}]
        h.ingest("A", {**self.state(q), "now": real + 3_600_000})  # 设备时钟快 1 小时
        got = h.get()["quotas"][0]
        self.assertAlmostEqual(got["at"], real, delta=5000)
        self.assertEqual(got["windows"][0]["resets_at"], real + 7_200_000)

    def test_hub_multi_device_names(self):
        h = server.Hub("x", 90)
        q = [{"id": "codex", "label": "Codex", "plan": None, "at": int(__import__("time").time() * 1000),
              "windows": [{"key": "p", "label": "5 小时", "used": 5, "resets_at": None, "est": False}]}]
        h.ingest("A", self.state(q) | {"now": int(__import__("time").time() * 1000)})
        self.assertEqual([x["label"] for x in h.get()["quotas"]], ["Codex"])
        h.ingest("B", self.state(q) | {"now": int(__import__("time").time() * 1000)})
        got = h.get()["quotas"]
        self.assertEqual(sorted(x["id"] for x in got), ["codex@A", "codex@B"])
        self.assertEqual(sorted(x["label"] for x in got), ["Codex · A", "Codex · B"])


if __name__ == "__main__":
    unittest.main()
