"""Antigravity 数据采集：只读 ~/.gemini/antigravity 里的会话摘要库与单会话库。

- conversation_summaries.db（SQLite）：会话标题、工作区、步数、最后修改时间、运行状态、父会话（子 agent）。
- annotations/<id>.pbtxt：含 `archived:true` 的会话在 Antigravity 里已归档，不再显示。
- conversations/<id>.db：gen_metadata 里取模型名，steps 里最后一次工具调用取工具名与操作摘要（toolSummary）。

全程只读（SQLite mode=ro），任何一步失败都退回空值，不影响其它档位。
"""
from __future__ import annotations

import json
import os
import re
import sqlite3
import time
from datetime import datetime
from pathlib import Path
from urllib.parse import unquote, urlparse

LIVE_SECS = 90
STEP_TOOL_CALL = 132  # steps.step_type：一次工具调用
MAX_ROWS = 300

_TS_RE = re.compile(r"^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}:\d{2})(?:\.(\d+))?(Z|[+-]\d{2}:\d{2})?$")
_MODEL_RE = re.compile(rb"(?:gemini|claude|gpt|qwen|deepseek)-[\w.\-]*\d[\w.\-]*")
_TOOL_RE = re.compile(rb"call_\d+[^a-z]{1,6}([a-z][a-z_]{2,39})")
_SUMMARY_RE = re.compile(rb'"toolSummary":"((?:[^"\\]|\\.)*)"')

# 每个会话库的解析结果按 (mtime, size) 缓存：库只追加写，没变就不重读
_CACHE: dict[str, tuple[tuple, dict]] = {}


def _varint(b: bytes, i: int) -> tuple[int, int]:
    r = sh = 0
    while True:
        x = b[i]
        i += 1
        r |= (x & 0x7F) << sh
        sh += 7
        if x < 0x80:
            return r, i


def created_ms(raw) -> int | None:
    """raw_summary（protobuf）顶层第 7 个字段是创建时间 Timestamp{seconds}；解析失败返回 None。"""
    if not isinstance(raw, (bytes, bytearray)):
        return None
    b, i = bytes(raw), 0
    try:
        while i < len(b):
            key, i = _varint(b, i)
            field, wire = key >> 3, key & 7
            if wire == 0:
                _, i = _varint(b, i)
            elif wire == 2:
                n, i = _varint(b, i)
                if field == 7:
                    j = 0
                    while j < n:
                        k2, j = _varint(b[i:i + n], j)
                        if k2 >> 3 == 1 and k2 & 7 == 0:
                            sec, _ = _varint(b[i:i + n], j)
                            return sec * 1000 if 1_000_000_000 < sec < 4_000_000_000 else None
                        if k2 & 7 == 0:
                            _, j = _varint(b[i:i + n], j)
                        else:
                            return None
                    return None
                i += n
            elif wire == 1:
                i += 8
            elif wire == 5:
                i += 4
            else:
                return None
    except IndexError:
        return None
    return None


def parse_ts(v) -> int | None:
    """'2026-12-09 03:03:05.81449+00:00' → 毫秒时间戳；格式不认识返回 None。"""
    if not isinstance(v, str):
        return None
    m = _TS_RE.match(v.strip())
    if not m:
        return None
    day, hms, frac, tz = m.groups()
    s = f"{day}T{hms}.{(frac or '0')[:6].ljust(6, '0')}{'+00:00' if tz in (None, 'Z') else tz}"
    try:
        return int(datetime.fromisoformat(s).timestamp() * 1000)
    except ValueError:
        return None


def project_of(workspace_uris, fallback: str = "antigravity") -> str:
    """工作区 URI 列表（JSON 文本）的第一项取最后一段目录名；没有工作区时用 fallback。"""
    try:
        uris = json.loads(workspace_uris) if isinstance(workspace_uris, str) else workspace_uris
    except ValueError:
        uris = None
    for u in uris or []:
        if isinstance(u, str):
            name = Path(unquote(urlparse(u).path)).name
            if name:
                return name
    return fallback


def _ro(path: Path) -> sqlite3.Connection:
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1.0)


def archived_ids(root: Path) -> set[str]:
    out = set()
    d = root / "annotations"
    try:
        files = list(d.glob("*.pbtxt"))
    except OSError:
        return out
    for f in files:
        try:
            if re.search(r"\barchived:\s*true\b", f.read_text(errors="replace")[:4096]):
                out.add(f.stem)
        except OSError:
            continue
    return out


def conversation_detail(path: Path) -> dict:
    """单会话库里的模型名、最后一次工具名与操作摘要。库不存在或读不了返回空字段。"""
    empty = {"model": None, "tool": None, "reply": None}
    try:
        st = path.stat()
    except OSError:
        return empty
    sig = (st.st_mtime_ns, st.st_size)
    hit = _CACHE.get(str(path))
    if hit and hit[0] == sig:
        return hit[1]
    out = dict(empty)
    try:
        con = _ro(path)
        try:
            # 大行是完整提示词与模型清单，会列出一堆无关模型名；只看小行（本次调用实际用的模型）
            for (data,) in con.execute("SELECT data FROM gen_metadata WHERE size < 50000 ORDER BY idx DESC LIMIT 6"):
                m = _MODEL_RE.search(data or b"")
                if m:
                    out["model"] = m.group(0).decode()
                    break
            # 最近几次工具调用：工具名取最新一次，操作摘要取最近一条带 toolSummary 的
            for i, (payload,) in enumerate(con.execute(
                "SELECT step_payload FROM steps WHERE step_type = ? ORDER BY idx DESC LIMIT 5", (STEP_TOOL_CALL,)
            )):
                payload = payload or b""
                if i == 0:
                    t = _TOOL_RE.search(payload)
                    if t:
                        out["tool"] = t.group(1).decode()[:40]
                s = _SUMMARY_RE.search(payload)
                if s:
                    try:
                        out["reply"] = " ".join(json.loads(b'"' + s.group(1) + b'"').split())[:400] or None
                    except ValueError:
                        continue
                    break
        finally:
            con.close()
    except sqlite3.Error:
        pass
    _CACHE[str(path)] = (sig, out)
    return out


def collect(root: Path, horizon: float, now: float | None = None) -> list[dict]:
    """返回主会话列表（含 agents 子列表），字段与 server.scan 的 lead/agent 对应；时间为毫秒。
    horizon 是秒级时间戳：最后修改早于它且未在运行的会话不返回。"""
    now = now or time.time()
    db = root / "conversation_summaries.db"
    if not db.is_file():
        return []
    try:
        con = _ro(db)
        try:
            rows = con.execute(
                "SELECT conversation_id, title, step_count, last_modified_time, workspace_uris, status, "
                "parent_conversation_id, agent_name, not_fully_idle, killed, raw_summary "
                "FROM conversation_summaries ORDER BY last_modified_time DESC LIMIT ?",
                (MAX_ROWS,),
            ).fetchall()
        finally:
            con.close()
    except sqlite3.Error:
        return []

    archived = archived_ids(root)
    items: dict[str, dict] = {}
    for cid, title, steps, mod, ws, status, parent, agent_name, busy, killed, raw in rows:
        if cid in archived:
            continue
        last = parse_ts(mod)
        if last is None:
            continue
        cdb = root / "conversations" / f"{cid}.db"
        try:
            st = cdb.stat()
            fresh = now - st.st_mtime < LIVE_SECS
            last = max(last, int(st.st_mtime * 1000))
        except OSError:
            fresh = False
        running = bool(busy) or fresh or any(k in (status or "") for k in ("RUNNING", "ACTIVE", "EXECUT"))
        if last / 1000 < horizon and not running:
            continue
        d = conversation_detail(cdb)
        items[cid] = {
            "id": cid, "title": (title or "").strip(), "steps": steps or 0, "last": last,
            "start": min(created_ms(raw) or last, last),
            "project": project_of(ws), "parent": parent or "", "agent_name": agent_name or "",
            "status": "stopped" if killed else ("working" if running else "idle"), **d,
        }

    leads: dict[str, dict] = {}
    for it in items.values():
        if not it["parent"] or it["parent"] not in items:
            leads[it["id"]] = {**it, "agents": []}
    for it in items.values():
        p = leads.get(it["parent"]) if it["parent"] else None
        if p is not None:
            p["agents"].append(it)
    return list(leads.values())
