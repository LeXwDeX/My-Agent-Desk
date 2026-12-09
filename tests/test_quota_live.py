"""Codex 实时查询（codex app-server）单测：用临时目录里的“假 codex”脚本，不依赖真实 codex 与网络。
运行：python3 -m unittest discover -s tests
"""
import json
import os
import shutil
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import quota  # noqa: E402

NOW = 1_800_000_000_000

FAKE = '''#!/usr/bin/env python3
import json, os, sys, time
d = os.path.dirname(os.path.abspath(__file__))
cfg = json.load(open(os.path.join(d, "cfg.json")))
with open(os.path.join(d, "log"), "a") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "home": os.environ.get("CODEX_HOME")}) + "\\n")
with open(os.path.join(d, "pid"), "w") as f:
    f.write(str(os.getpid()))
def out(o):
    sys.stdout.write(json.dumps(o) + "\\n"); sys.stdout.flush()
for ln in sys.stdin:
    m = json.loads(ln)
    if cfg["mode"] == "hang":
        time.sleep(60)
    if m.get("method") == "initialize":
        out({"method": "note/x", "params": {}})
        out({"id": m["id"], "result": {"userAgent": "fake"}})
    elif m.get("method") == "account/rateLimits/read":
        if cfg["mode"] == "garbage":
            sys.stdout.write("not json\\n" + "x" * 300000 + "\\n"); sys.stdout.flush(); continue
        out({"id": m["id"], "result": cfg["result"]})
        time.sleep(30)
'''

CODEX_RL = {"limitId": "codex",
            "primary": {"usedPercent": 0, "windowDurationMins": 300, "resetsAt": NOW // 1000 + 3600},
            "secondary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": NOW // 1000 + 86400},
            "planType": "plus", "credits": {"balance": "9"}}


def result(by_id=True, top=None):
    r = {"rateLimits": top or CODEX_RL}
    if by_id:
        r["rateLimitsByLimitId"] = {"codex": CODEX_RL, "codex_spark": {**CODEX_RL, "limitId": "codex_spark", "primary": {"usedPercent": 77, "windowDurationMins": 300, "resetsAt": 1}}}
    return r


class LiveTest(unittest.TestCase):
    def setUp(self):
        self.d = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.d, True)
        quota._LIVE.clear()
        self.addCleanup(quota._LIVE.clear)

    def fake(self, mode="ok", res=None) -> str:
        p = self.d / "codex"
        p.write_text(FAKE)
        p.chmod(0o755)
        (self.d / "cfg.json").write_text(json.dumps({"mode": mode, "result": res if res is not None else result()}))
        return str(p)

    def launches(self) -> int:
        f = self.d / "log"
        return len(f.read_text().splitlines()) if f.exists() else 0

    def join(self):
        for t in threading.enumerate():
            if t.name == "codex-live":
                t.join(20)

    def test_parse(self):
        r = quota.codex_live_parse(result())
        self.assertEqual(r["plan_type"], "plus")
        wins = quota._codex_windows(r, NOW)
        self.assertEqual([(w["key"], w["label"], w["used"], w["est"]) for w in wins],
                         [("primary", "5 小时", 0.0, False), ("secondary", "7 天", 100.0, False)])
        self.assertEqual(wins[0]["resets_at"], (NOW // 1000 + 3600) * 1000)
        self.assertNotIn("credits", json.dumps(r))
        # 没有 by-id：用 rateLimits（limitId 为空或 codex）
        self.assertIsNotNone(quota.codex_live_parse(result(by_id=False)))
        self.assertIsNotNone(quota.codex_live_parse(result(by_id=False, top={**CODEX_RL, "limitId": None})))
        # 按模型单列的额度不当账号级
        self.assertIsNone(quota.codex_live_parse(result(by_id=False, top={**CODEX_RL, "limitId": "codex_spark"})))
        # 畸形 / 缺窗口
        for bad in (None, [], {}, {"rateLimits": {"limitId": "codex"}}, {"rateLimits": {"primary": {"usedPercent": "x"}}},
                    {"rateLimitsByLimitId": {"codex": "x"}}):
            self.assertIsNone(quota.codex_live_parse(bad))
        # 分钟级窗口与缺失时长
        r = quota.codex_live_parse({"rateLimits": {"primary": {"usedPercent": 5, "windowDurationMins": 45, "resetsAt": NOW // 1000 + 5}}})
        self.assertEqual(quota._codex_windows(r, NOW)[0]["label"], "45 分钟")
        self.assertIsNone(r["plan_type"])

    def test_query_and_home(self):
        b = self.fake()
        r = quota.codex_live_query(b, self.d / "home")
        self.assertEqual(r["primary"]["used_percent"], 0)
        self.assertEqual(r["secondary"]["used_percent"], 100)
        self.assertEqual(json.loads((self.d / "log").read_text().splitlines()[0]), {"argv": ["app-server"], "home": str(self.d / "home")})
        pid = int((self.d / "pid").read_text())
        with self.assertRaises(ProcessLookupError):  # 已被回收，没有僵尸
            os.kill(pid, 0)

    def test_timeout_kills_child(self):
        b = self.fake("hang")
        t0 = time.monotonic()
        with self.assertRaises(TimeoutError):
            quota.codex_live_query(b, None, timeout=1.0)
        self.assertLess(time.monotonic() - t0, 8)
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.d / "pid").read_text()), 0)

    def test_oversize_line_fails(self):
        b = self.fake("garbage")
        with self.assertRaises(OverflowError):
            quota.codex_live_query(b, None, timeout=5.0)

    def test_bin_lookup(self):
        b = self.fake()
        with mock.patch.dict(os.environ, {"DECK_CODEX_BIN": b}):
            self.assertEqual(quota.codex_bin(), b)
        with mock.patch.dict(os.environ, {"DECK_CODEX_BIN": str(self.d / "nope")}):
            self.assertIsNone(quota.codex_bin())  # 设置了就只认它
            # 找不到 codex：进入冷却，冷却期内不再查找
            root = self.d / "nocodex"
            self.assertIsNone(quota.codex_live(root))
            self.assertEqual(quota._LIVE[str(root)]["err"], "NotFound")
            with mock.patch.object(quota, "codex_bin", side_effect=AssertionError("冷却期内不该再找 codex")):
                self.assertIsNone(quota.codex_live(root))

    def test_cache_ttl_and_fallback(self):
        b = self.fake()
        root = self.d / "codex-home"  # 没有 rollout
        with mock.patch.dict(os.environ, {"DECK_CODEX_BIN": b}):
            self.assertIsNone(quota.codex_quota(root, NOW))  # 首次：没有缓存，回退 rollout（无）并触发后台刷新
            self.join()
            q = quota.codex_quota(root, NOW)
            self.assertEqual((q["plan"], [(w["key"], w["used"]) for w in q["windows"]]), ("plus", [("primary", 0.0), ("secondary", 100.0)]))
            self.assertLessEqual(abs(q["at"] - int(time.time() * 1000)), 5000)
            self.assertEqual(quota.codex_quota(root, NOW)["windows"][1]["used"], 100.0)
            self.join()
            self.assertEqual(self.launches(), 1)  # TTL 内不重复启动
            quota._LIVE[str(root)]["ok_at"] -= 61  # 过了 60 秒：触发刷新，期间仍返回旧值
            self.assertIsNotNone(quota.codex_quota(root, NOW))
            self.join()
            self.assertEqual(self.launches(), 2)
            quota._LIVE[str(root)]["ok_at"] -= 301  # 超过 5 分钟：视为没有实时数据
            (self.d / "cfg.json").write_text(json.dumps({"mode": "garbage", "result": {}}))
            self.assertIsNone(quota.codex_quota(root, NOW))
            self.join()
            self.assertEqual(self.launches(), 3)
            self.assertIsNone(quota.codex_quota(root, NOW))
            self.join()
            self.assertEqual(self.launches(), 3)  # 失败后 120 秒内不重试
            self.assertEqual(quota._LIVE[str(root)]["err"], "OverflowError")  # 只记异常类型名

    def test_non_codex_limit_falls_back_to_rollout(self):
        spark = {**CODEX_RL, "limitId": "codex_spark"}
        b = self.fake(res={"rateLimits": spark})
        root = self.d / "home"
        d = root / "sessions/2026/12/09"
        d.mkdir(parents=True)
        (d / "rollout-a.jsonl").write_text(json.dumps({"timestamp": "2026-12-09T00:00:00Z", "payload": {"type": "token_count", "rate_limits": {
            "primary": {"used_percent": 42, "window_minutes": 300, "resets_at": NOW // 1000 + 60}, "plan_type": "plus"}}}) + "\n")
        with mock.patch.dict(os.environ, {"DECK_CODEX_BIN": b}):
            quota.codex_quota(root, NOW)
            self.join()
            q = quota.codex_quota(root, NOW)
            self.assertEqual(q["windows"][0]["used"], 42.0)  # 实时结果被忽略，用 rollout
            self.assertEqual(quota._LIVE[str(root)]["err"], "ValueError")

    def test_default_dir_has_no_codex_home(self):
        b = self.fake()
        home = Path(os.path.expanduser("~/.codex"))
        # 本进程带着别的 CODEX_HOME 也不继承：实时查询与回退的 rollout 必须是同一个档位目录
        with mock.patch.dict(os.environ, {"DECK_CODEX_BIN": b, "CODEX_HOME": str(self.d / "elsewhere")}), \
                mock.patch.object(quota, "_codex_rollout_quota", return_value=None):
            quota.codex_quota(home, NOW)  # 默认目录：不设置 CODEX_HOME
            self.join()
        self.assertIsNone(json.loads((self.d / "log").read_text().splitlines()[0])["home"])


if __name__ == "__main__":
    unittest.main()
