import importlib.util
import json
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
SCRIPT = HERE / "deploy" / "claude-usage-write.py"
spec = importlib.util.spec_from_file_location("usage_write", SCRIPT)
uw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(uw)

RESET_S = int(time.time()) + 3 * 86400 + 6 * 3600                                   # 重置点取相对当前时间的未来，不随日期过期
RESET_ISO = time.strftime("%Y-%m-%dT%H:%M:%S.897Z", time.gmtime(RESET_S))           # 与应用返回同形：毫秒 + Z
USAGE = {"plan": {"status": "ok", "plan": "Ultra", "windows": [
    {"label": "Weekly · all models", "percentUsed": 88, "resetsAt": RESET_ISO, "resetsIn": "3d 6h"},
    {"label": "Weekly · Fable", "percentUsed": 18, "resetsAt": RESET_ISO},
    {"label": "Weekly · Sonnet", "percentUsed": 5, "resetsAt": RESET_ISO}],
    "extraUsage": {"enabled": True, "spent": "0.00"}}, "context": {"percentUsed": 34}}


class ConvertTest(unittest.TestCase):
    def test_maps_windows(self):
        o = uw.convert(USAGE, 123)
        self.assertEqual(o["at"], 123)
        self.assertEqual(o["plan"], "Ultra")
        self.assertEqual(sorted(o["rate_limits"]), ["seven_day", "seven_day_fable"])   # 其它模型的周额度忽略
        self.assertEqual(o["rate_limits"]["seven_day"], {"used_percentage": 88.0, "resets_at": RESET_S})
        self.assertEqual(uw.convert(USAGE["plan"], 1)["rate_limits"]["seven_day_fable"]["used_percentage"], 18.0)   # 直接传 plan 层

    def test_five_hour_and_bad_input(self):
        o = uw.convert({"status": "ok", "windows": [{"label": "5-hour session", "percentUsed": 3.5, "resetsAt": "bad"}]}, 1)
        self.assertEqual(o["rate_limits"], {"five_hour": {"used_percentage": 3.5}})
        self.assertNotIn("plan", o)
        for bad in (None, [], "x", {"plan": {"status": "unavailable"}}, {"plan": {"status": "ok", "windows": []}},
                    {"status": "ok", "windows": [{"label": "Weekly · all models", "percentUsed": "88"}]},
                    {"status": "ok", "windows": [{"label": "Weekly · all models", "percentUsed": True}]},
                    {"status": "ok", "windows": [{"label": "Weekly · all models", "percentUsed": float("nan")}]}):
            self.assertIsNone(uw.convert(bad))
        self.assertIsNone(uw.convert({"status": "ok", "windows": 5}))            # windows 不是数组：不抛错
        huge = uw.convert({"status": "ok", "windows": [{"label": "Weekly · all models", "percentUsed": 10 ** 400}]}, 1)
        self.assertEqual(huge["rate_limits"]["seven_day"], {"used_percentage": 1000.0})   # 超大整数先夹再转 float

    def test_single_weekly_is_seven_day(self):
        o = uw.convert({"status": "ok", "windows": [{"label": "Weekly", "percentUsed": 40}]}, 1)
        self.assertEqual(o["rate_limits"], {"seven_day": {"used_percentage": 40.0}})

    def test_already_full_edges(self):
        now = 1000
        new = {"rate_limits": {"seven_day": {"used_percentage": 100.0, "resets_at": 2000}}}
        same = {"rate_limits": {"seven_day": {"used_percentage": 100, "resets_at": 2000}}}
        self.assertTrue(uw.already_full(same, new, now))
        self.assertFalse(uw.already_full(same, new, 2000))                         # 重置时间已到
        self.assertFalse(uw.already_full(None, new, now))
        self.assertFalse(uw.already_full({"rate_limits": {"seven_day": {"used_percentage": float("nan"), "resets_at": 2000}}}, new, now))
        self.assertFalse(uw.already_full({"rate_limits": {**same["rate_limits"], "seven_day_fable": {"used_percentage": 100}}}, new, now))
        no_reset = {"rate_limits": {"seven_day": {"used_percentage": 100.0}}}
        self.assertFalse(uw.already_full(no_reset, no_reset, now))                  # 没有重置时间：照常写


class CliTest(unittest.TestCase):
    def run_cli(self, cfg, text):
        return subprocess.run([sys.executable, str(SCRIPT), str(cfg)], input=text, capture_output=True, text=True, timeout=20)

    def test_writes_file_readable_by_quota(self):
        sys.path.insert(0, str(HERE))
        import quota
        with tempfile.TemporaryDirectory() as d:
            r = self.run_cli(d, json.dumps(USAGE))
            self.assertEqual(r.returncode, 0, r.stderr)
            f = Path(d) / uw.OUT_NAME
            self.assertEqual(f.stat().st_mode & 0o777, 0o600)
            q = quota.claude_quota(Path(d), int(time.time() * 1000))
            self.assertEqual([(w["key"], w["used"], w["est"]) for w in q["windows"]],
                             [("seven_day", 88.0, False), ("seven_day_fable", 18.0, False)])
            self.assertEqual(q["plan"], "Ultra")

    def test_failure_keeps_old_file(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / uw.OUT_NAME
            f.write_text("old")
            self.assertEqual(self.run_cli(d, "不是 json").returncode, 1)
            self.assertEqual(self.run_cli(d, json.dumps({"plan": {"status": "unavailable"}})).returncode, 1)
            self.assertEqual(f.read_text(), "old")
            self.assertEqual(self.run_cli(Path(d) / "nope", json.dumps(USAGE)).returncode, 1)

    def test_full_not_rewritten(self):
        reset = "%s" % time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 86400))
        full = {"plan": {"status": "ok", "plan": "Ultra", "windows": [
            {"label": "Weekly · all models", "percentUsed": 100, "resetsAt": reset},
            {"label": "Weekly · Fable", "percentUsed": 100, "resetsAt": reset}]}}
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / uw.OUT_NAME
            r = self.run_cli(d, json.dumps(full))                       # 第一次满额：照常写，页面要显示 100%
            self.assertEqual((r.returncode, f.exists()), (0, True), r.stderr)
            first = f.read_text()
            r = self.run_cli(d, json.dumps(full))                       # 已经记着满额：不再写
            self.assertIn("不再写入", r.stdout)
            self.assertEqual(f.read_text(), first)
            part = json.loads(json.dumps(full)); part["plan"]["windows"][1]["percentUsed"] = 90
            self.run_cli(d, json.dumps(part))                           # 有一项没满：写
            self.assertNotEqual(f.read_text(), first)
            self.run_cli(d, json.dumps(full))                           # 又满了：写一次
            self.assertEqual(json.loads(f.read_text())["rate_limits"]["seven_day_fable"]["used_percentage"], 100.0)
            old_reset = {"plan": {"status": "ok", "windows": [{"label": "Weekly · all models", "percentUsed": 100,
                                                                "resetsAt": "2020-01-01T00:00:00Z"}]}}
            self.run_cli(d, json.dumps(old_reset)); a = f.read_text()
            self.run_cli(d, json.dumps(old_reset))                      # 重置时间已过：照常写（at 会变）
            self.assertNotEqual(f.read_text(), a)


if __name__ == "__main__":
    unittest.main()
