"""Codex 数据采集：只读 <Codex 根目录>/state_5.sqlite 的 threads 表（以及 thread_spawn_edges 表的父子关系）。

只读线程标题（title / name 两列，没有标题时显示项目名）、工作目录、时间、模型与父子关系；
不读 preview、first_user_message 等对话内容列，也不解析 rollout 文件。
Codex 根目录默认 ~/.codex，环境变量 CODEX_HOME 设置后代替默认值；档位配置里显式写了别的 dir 则以档位为准。

全程只读（SQLite mode=ro）。库不存在、被锁、打不开、表或列与预期不同（Codex 版本不同）时返回空列表，
绝不抛出异常影响其它档位；列名先用 PRAGMA table_info 探测，缺哪列就跳过哪个字段。
输出结构与 antigravity.collect 一致，server.scan 对两者走同一段拼装代码。
"""
from __future__ import annotations

import math
import os
import re
import sqlite3
import time
import unicodedata
from pathlib import Path

import antigravity

DEFAULT_DIR = "~/.codex"
DB_NAME = "state_5.sqlite"
LIVE_SECS = antigravity.LIVE_SECS  # 线程在这段时间内有更新，视为仍在工作（与 Antigravity 同一常量）
MAX_ROWS = 300
TITLE_MAX = 160  # 与 hub 对标题的长度上限一致
TEXT_PREFIX = 1000  # 文本列只在 SQL 里取前这么多字符

_CTRL = {chr(c) for c in range(32)} | {"\x7f"}
_ERR: dict[str, str] = {}  # 上一次的读取错误（按库路径），只用于去重日志


def root_of(dir_: str, env_home: str | None = None) -> Path:
    """档位目录 → Codex 根目录：用的是默认目录（~/.codex）且设置了 CODEX_HOME 时，以 CODEX_HOME 为准。"""
    if env_home is None:
        env_home = os.environ.get("CODEX_HOME")
    return Path(os.path.expanduser(env_home if env_home and dir_ == DEFAULT_DIR else dir_))


def _ro(path: Path) -> sqlite3.Connection:
    # as_uri() 会转义路径里的 ?、#、% 等字符，避免被 SQLite 当成 URI 参数
    con = sqlite3.connect(f"{path.absolute().as_uri()}?mode=ro", uri=True, timeout=1.0)
    con.text_factory = lambda b: b.decode("utf-8", "replace")  # 同 Rust 端：非法 UTF-8 容错解码，不让整个读取失败
    return con


def _clean(s: str) -> str:
    """去掉控制字符与 Unicode 格式字符（同 server.clean_text）。"""
    return "".join(ch for ch in s if ch not in _CTRL and unicodedata.category(ch) != "Cf")


def _squash(s: str) -> str:
    return " ".join(s.split())


def one_line(v, n: int) -> str:
    """文本压成一行、去控制字符、最多 n 个字符；空白（含 \\x1c-\\x1f）压成单个空格。"""
    return _squash(_clean(_squash(_str(v))))[:n].rstrip()


def _str(v) -> str:
    # 同 Rust 端 text()：非文本列转成字符串（BLOB 按 UTF-8 容错解码），NULL 为空串
    if v is None:
        return ""
    if isinstance(v, (bytes, bytearray)):
        return bytes(v).decode("utf-8", "replace")
    return v if isinstance(v, str) else str(v)


def _int(v) -> int | None:
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        return None
    if isinstance(v, float):
        return int(v) if math.isfinite(v) else None
    return v


def project_of(cwd) -> str:
    """工作目录的最后一段目录名；空则 "codex"。"""
    parts = [p for p in re.split(r"[\\/]", _str(cwd)) if p]
    return one_line(parts[-1], 80) or "codex" if parts else "codex"


def _columns(con: sqlite3.Connection, table: str) -> set[str]:
    return {r[1] for r in con.execute(f"PRAGMA table_info({table})")}


def _coalesce(parts: list[str]) -> str:
    return parts[0] if len(parts) == 1 else "COALESCE(" + ", ".join(parts) + ")"  # COALESCE 至少要两个参数


def _read(db: Path, horizon: float, now: float) -> list[dict]:
    con = _ro(db)
    try:
        cols = _columns(con, "threads")
        if "id" not in cols:
            return []
        has = lambda c: c in cols  # noqa: E731
        last_parts = [c for c in ("updated_at_ms", "recency_at_ms") if has(c)] + (["updated_at * 1000"] if has("updated_at") else [])
        if not last_parts:
            return []  # 没有任何时间列：不知道哪些线程在窗口内
        last_expr = _coalesce(last_parts)
        created_parts = [c for c in ("created_at_ms",) if has(c)] + (["created_at * 1000"] if has("created_at") else [])
        created_expr = _coalesce(created_parts) if created_parts else "NULL"
        txt = lambda c: f"substr({c}, 1, {TEXT_PREFIX})" if has(c) else "NULL"  # noqa: E731
        sel = ", ".join([
            "id", last_expr, created_expr, txt("cwd"), txt("model"), txt("attached_thread_parent_id"),
            txt("agent_role"), txt("agent_nickname"), txt("title"), txt("name"),
        ])
        where = f"{last_expr} >= ?" + (" AND COALESCE(archived, 0) != 1" if has("archived") else "")
        floor_ms = int(min(horizon, now - LIVE_SECS) * 1000)  # 窗口内的，加上最近 LIVE_SECS 内有更新（执行中）的
        rows = con.execute(f"SELECT {sel} FROM threads WHERE {where} ORDER BY {last_expr} DESC LIMIT ?", (floor_ms, MAX_ROWS)).fetchall()
        edges: dict[str, str] = {}
        ecols = _columns(con, "thread_spawn_edges")
        if {"parent_thread_id", "child_thread_id"} <= ecols:
            for parent, child in con.execute(
                "SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges ORDER BY child_thread_id, parent_thread_id"
            ):
                edges.setdefault(_str(child), _str(parent))
    finally:
        con.close()

    items: dict[str, dict] = {}
    for tid, last, created, cwd, model, att, role, nick, *titles in rows:
        tid, last = _str(tid), _int(last)
        if not tid or last is None or tid in items:  # 重复 id 只留第一条（同 Rust 端）
            continue
        project = project_of(cwd)
        title = next((t for t in (one_line(x, TITLE_MAX) for x in titles) if t), "") or project  # 没有标题用项目名，不取对话内容
        start = _int(created)
        parent = edges.get(tid) or _str(att).strip()
        items[tid] = {
            "id": tid, "title": title, "last": last, "start": min(start if start is not None else last, last),
            "project": project, "parent": "" if parent == tid else parent,
            "agent_name": one_line(role, 40) or one_line(nick, 40), "model": one_line(model, 80) or None,
            "status": "working" if now - last / 1000 < LIVE_SECS else "idle", "tool": None, "reply": None,
        }
    return list(items.values())


def collect(root: Path, horizon: float, now: float | None = None) -> list[dict]:
    """返回主会话列表（含 agents 子列表），字段同 antigravity.collect；时间为毫秒。
    horizon 是秒级时间戳：最后更新早于它且不在运行的线程不返回。库读不了返回空列表。"""
    now = now or time.time()
    db = root / DB_NAME
    if not db.is_file():
        return []
    try:
        items = _read(db, horizon, now)
        _ERR.pop(str(db), None)
    except Exception as e:  # noqa: BLE001  任何读库问题（被锁、打不开、不是 SQLite、表或列异常）都只让本档位为空
        if _ERR.get(str(db)) != repr(e):  # 同一错误只打印一次，免得每 2 秒刷屏
            _ERR[str(db)] = repr(e)
            print(f"Codex 状态库读取失败（{db}）：{e!r}", flush=True)
        return []

    by_id = {it["id"]: it for it in items}
    leads: dict[str, dict] = {}
    for it in items:
        if not it["parent"] or it["parent"] not in by_id:
            leads[it["id"]] = {**it, "agents": []}
    for it in items:
        if it["id"] in leads:
            continue
        # 子线程再派的子线程：沿父链找到最上层的主会话挂上去（父链成环则丢弃）
        p, hops = it, 0
        while p["id"] not in leads and p["parent"] in by_id and hops < len(by_id):
            p, hops = by_id[p["parent"]], hops + 1
        if p["id"] in leads:
            leads[p["id"]]["agents"].append(it)
    return list(leads.values())
