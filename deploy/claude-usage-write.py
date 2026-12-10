#!/usr/bin/env python3
"""把 Claude App 里读到的订阅用量写成 Agent Deck 读取的限额文件（桌面应用不执行 statusLine，靠定时任务喂数据）。

用法：  claude-usage-write.py [配置目录] < usage.json
stdin 是应用内用量查询（get_usage）的 JSON，取其中的 plan：
  {"plan": {"status": "ok", "plan": "Ultra",
            "windows": [{"label": "Weekly · all models", "percentUsed": 88, "resetsAt": "2026-12-13T12:59:59.897Z"}, ...]}}
也接受直接传 plan 那一层。写出 <配置目录>/agent-deck-rate-limits.json（格式同 claude-statusline-capture.py）：
  Weekly · all models（或不分模型的单行 Weekly）→ seven_day；Weekly · Fable → seven_day_fable；5 小时 / Session 窗口 → five_hour；其它窗口忽略。
已经 100% 就不再写：所有窗口都满了、且文件里已经记着同样的满额与重置时间（重置时间还没到）时，不再重写
（用量在重置前不会再变；定时任务本身也会占用额度，满了就别再折腾）；重置时间一过照常写。
status 不是 ok 或没有可识别的窗口时什么也不写（保留上一次的文件，页面会把它标成“x 分钟前的数据”）。
只写限额数字、套餐名与时间，不读也不写任何令牌；配置目录默认取 $CLAUDE_CONFIG_DIR，再缺省 ~/.claude。零依赖。
"""
from __future__ import annotations

import json
import os
import sys
import tempfile
import time
from datetime import datetime
from pathlib import Path

OUT_NAME = "agent-deck-rate-limits.json"


def window_key(label: str) -> str | None:
    s = label.lower()
    if "5-hour" in s or "5 hour" in s or "session" in s or "5 小时" in s:
        return "five_hour"
    if "weekly" in s or "7 天" in s or "7-day" in s:
        # 不按模型拆分的套餐只有一行 “Weekly”（没有 · 后缀），同样是总的周额度
        if "all models" in s or "全部" in s or s.strip() in ("weekly", "7 天", "7-day"):
            return "seven_day"
        if "fable" in s:
            return "seven_day_fable"
    return None


def convert(usage, now_ms: int | None = None) -> dict | None:
    plan = usage.get("plan") if isinstance(usage, dict) and isinstance(usage.get("plan"), dict) else usage
    if not isinstance(plan, dict) or plan.get("status") != "ok":
        return None
    rl: dict[str, dict] = {}
    windows = plan.get("windows")
    for w in windows if isinstance(windows, list) else []:
        if not isinstance(w, dict) or not isinstance(w.get("label"), str):
            continue
        key = window_key(w["label"])
        pct = w.get("percentUsed")
        if key is None or key in rl or isinstance(pct, bool) or not isinstance(pct, (int, float)) or pct != pct:
            continue
        item: dict = {"used_percentage": float(max(0, min(pct, 1000)))}   # 先夹再转 float：超大整数直接 float() 会溢出
        try:
            item["resets_at"] = int(datetime.fromisoformat(str(w.get("resetsAt")).replace("Z", "+00:00")).timestamp())
        except (ValueError, OverflowError, OSError):   # 不带时区的极端年份 timestamp() 可能溢出
            pass
        rl[key] = item
    if not rl:
        return None
    out = {"at": now_ms if now_ms is not None else int(time.time() * 1000), "rate_limits": rl}
    if isinstance(plan.get("plan"), str) and plan["plan"]:
        out["plan"] = plan["plan"][:40]
    return out


def already_full(old, new: dict, now_s: float) -> bool:
    """新读数所有窗口都满额，且旧文件已记着同样的满额与同一个未到的重置时间 → 没有可更新的内容。"""
    rl, orl = new["rate_limits"], (old.get("rate_limits") if isinstance(old, dict) else None)
    if not isinstance(orl, dict) or set(rl) != set(orl):
        return False
    for k, w in rl.items():
        o = orl.get(k)
        if w["used_percentage"] < 100 or not isinstance(o, dict) or not isinstance(o.get("used_percentage"), (int, float)):
            return False
        if not o["used_percentage"] >= 100 or o.get("resets_at") != w.get("resets_at") or not (w.get("resets_at") or 0) > now_s:
            return False
    return True


def write_atomic(path: Path, text: str) -> None:
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=path.name + ".")
    try:
        with os.fdopen(fd, "w") as f:
            f.write(text)
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def main() -> int:
    cfg = Path(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("CLAUDE_CONFIG_DIR") or "~/.claude").expanduser()
    try:
        data = convert(json.loads(sys.stdin.read()))
    except ValueError:
        print("输入不是 JSON，未写入", file=sys.stderr)
        return 1
    if data is None:
        print("用量不可用或没有可识别的窗口，未写入", file=sys.stderr)
        return 1
    if not cfg.is_dir():
        print(f"没有找到配置目录 {cfg}", file=sys.stderr)
        return 1
    try:
        old = json.loads((cfg / OUT_NAME).read_text())
    except (OSError, ValueError):
        old = None
    if already_full(old, data, time.time()):
        print("已是 100%，不再写入")
        return 0
    write_atomic(cfg / OUT_NAME, json.dumps(data, ensure_ascii=False))
    print("已写入 " + ", ".join(sorted(data["rate_limits"])))
    return 0


if __name__ == "__main__":
    sys.exit(main())
