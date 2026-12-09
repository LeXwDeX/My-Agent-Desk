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
_SUMMARY_RE = re.compile(rb'"toolSummary":"((?:[^"\\]|\\.)*)"', re.S)  # re.S：反斜杠后跟换行字节也按一对跳过，同 Rust

# 每个会话库的解析结果按 (mtime, size) 缓存：库只追加写，没变就不重读
_CACHE: dict[str, tuple[tuple, dict]] = {}
_TRANSIENT_CODES = (5, 6, 14)  # SQLITE_BUSY / SQLITE_LOCKED / SQLITE_CANTOPEN：可能只是暂时的，不缓存失败结果
_SUMMARY_ERR: dict[str, str] = {}  # 摘要库上一次的读取错误（按库路径），只用于去重日志


def _varint(b: bytes, i: int) -> tuple[int, int]:
    r = sh = 0
    while True:
        x = b[i]
        i += 1
        r |= (x & 0x7F) << sh
        sh += 7
        if x < 0x80:
            return r, i
        if sh > 63:  # 同 Rust 端：超过 64 位的 varint 视为坏数据
            raise IndexError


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
                    if i + n > len(b):  # 同 Rust 端：长度越界的子消息不解析
                        return None
                    j = 0
                    while j < n:
                        k2, j = _varint(b[i:i + n], j)
                        if k2 >> 3 == 1 and k2 & 7 == 0:
                            sec, _ = _varint(b[i:i + n], j)
                            return sec * 1000 if 1_000_000_000 <= sec < 4_000_000_000 else None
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
    if not isinstance(uris, list):  # 同 Rust 端：只认 JSON 数组，字符串 / 对象不逐字符或逐键当 URI
        uris = []
    for u in uris:
        if isinstance(u, str):
            try:
                path = urlparse(u).path
            except ValueError:  # 方括号主机（IPv6 等）urlparse 会抛错：同 Rust 端，取 :// 之后第一个 / 起、? # 之前的路径
                rest = u.split("://", 1)[-1]
                path = re.split(r"[?#]", rest[rest.find("/"):], maxsplit=1)[0] if "/" in rest else ""
            name = Path(unquote(path)).name
            if name:
                return name
    return fallback


def _ro(path: Path) -> sqlite3.Connection:
    # as_uri() 会转义路径里的 ?、#、% 等字符，避免被 SQLite 当成 URI 参数
    return sqlite3.connect(f"{path.absolute().as_uri()}?mode=ro", uri=True, timeout=1.0)


def _db_stat(path: Path) -> os.stat_result | None:
    """会话库是 WAL 模式：写入先落在 `<id>.db-wal`，主库要等 checkpoint 才变。取主库与 -wal 里较新的那个；主库不在返回 None。
    空的 -wal 不算：只读打开 WAL 库时 SQLite 自己会建一个 0 字节的 -wal，它的 mtime 不代表会话有新写入。"""
    try:
        st = path.stat()
    except OSError:
        return None
    try:
        w = path.with_name(path.name + "-wal").stat()
        if w.st_size > 0 and w.st_mtime_ns > st.st_mtime_ns:
            return w
    except OSError:
        pass
    return st


def _is_running_status(status) -> bool:
    """status 形如 CASCADE_RUN_STATUS_RUNNING；按 `_` 分词匹配，避免 INACTIVE 这类值被子串误判为运行中。"""
    if not isinstance(status, str):
        return False
    toks = status.upper().split("_")
    return any(t in ("RUNNING", "ACTIVE") or t.startswith("EXECUT") for t in toks)


def _outside_quotes(text: str) -> str:
    """去掉 pbtxt 里被引号括起来的字符串内容（标题等），避免标题里的 `archived:true` 字样被当成字段。"""
    out, quote, esc = [], "", False
    for ch in text:
        if quote:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == quote:
                quote = ""
        elif ch in "\"'":
            quote = ch
            out.append(" ")
        else:
            out.append(ch)
    return "".join(out)


def archived_ids(root: Path) -> set[str]:
    out = set()
    d = root / "annotations"
    try:
        files = list(d.glob("*.pbtxt"))
    except OSError:
        return out
    for f in files:
        try:
            # 按 UTF-8 解码、不做换行转换：同 Rust 端 from_utf8_lossy 后取前 4096 个字符，不随系统 locale 变
            head = f.read_bytes().decode("utf-8", "replace")[:4096]
            if re.search(r"\barchived:\s*true\b", _outside_quotes(head)):
                out.add(f.stem)
        except OSError:
            continue
    return out


def conversation_detail(path: Path) -> dict:
    """单会话库里的模型名、最后一次工具名与操作摘要。库不存在或读不了返回空字段。"""
    empty = {"model": None, "tool": None, "reply": None}
    st = _db_stat(path)
    if st is None:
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
    except (sqlite3.Error, TypeError) as e:
        # 同 Rust 端：读库出错（含列不是 BLOB 时的 TypeError）整条细节作废，不返回半截结果。
        # 暂时被锁 / 打不开（可能正在 checkpoint）：不缓存，下一轮再读；
        # 其它错误（表或列不存在、不是 SQLite、列类型不对）在库没变之前每轮都一样：按当前签名缓存空结果，免得每轮重开
        _CACHE.pop(str(path), None)
        code = getattr(e, "sqlite_errorcode", None)
        if isinstance(e, TypeError) or (code is not None and code & 0xFF not in _TRANSIENT_CODES):
            _CACHE[str(path)] = (sig, dict(empty))
        return dict(empty)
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
        _SUMMARY_ERR.pop(str(db), None)
    except sqlite3.Error as e:
        # 退回空列表，但要留一条日志：私有格式改版（表 / 列改名）时不至于整个档位悄无声息地变空
        if _SUMMARY_ERR.get(str(db)) != repr(e):
            _SUMMARY_ERR[str(db)] = repr(e)
            print(f"Antigravity 会话摘要库读取失败（{db}）：{e!r}", flush=True)
        return []

    def _str(v) -> str:
        # 同 Rust 端 text()：非文本列转成字符串（BLOB 按 UTF-8 容错解码），NULL 为空串
        if v is None:
            return ""
        if isinstance(v, (bytes, bytearray)):
            return bytes(v).decode("utf-8", "replace")
        return v if isinstance(v, str) else str(v)

    archived = archived_ids(root)
    conv_dir = root / "conversations"
    seen: set[str] = set()
    items: dict[str, dict] = {}
    for cid, title, steps, mod, ws, status, parent, agent_name, busy, killed, raw in rows:
        cid = _str(cid)
        if not cid or cid in archived:
            continue
        last = parse_ts(_str(mod))
        if last is None:
            continue
        cdb = conv_dir / f"{cid}.db"
        st = _db_stat(cdb)
        fresh = st is not None and now - st.st_mtime < LIVE_SECS
        if st is not None:
            last = max(last, st.st_mtime_ns // 1_000_000)
        running = bool(busy) or fresh or _is_running_status(_str(status))
        if last / 1000 < horizon and not running:
            continue
        seen.add(str(cdb))
        d = conversation_detail(cdb)
        items[cid] = {
            "id": cid, "title": _str(title).strip(), "steps": steps or 0, "last": last,
            "start": min(created_ms(raw) or last, last),
            "project": project_of(_str(ws)), "parent": _str(parent), "agent_name": _str(agent_name),
            "status": "stopped" if killed else ("working" if running else "idle"), **d,
        }
    # 本目录下本轮没用到的会话库缓存清掉，避免常驻进程里无限增长
    prefix = str(conv_dir) + os.sep
    for k in [k for k in _CACHE if k.startswith(prefix) and k not in seen]:
        del _CACHE[k]

    leads: dict[str, dict] = {}
    for it in items.values():
        if not it["parent"] or it["parent"] not in items:
            leads[it["id"]] = {**it, "agents": []}
    for it in items.values():
        if it["id"] in leads:
            continue
        # 子 agent 再派的子 agent：沿父链找到最上层的主会话挂上去（父链成环则丢弃）
        p, hops = it, 0
        while p["id"] not in leads and p["parent"] in items and hops < len(items):
            p, hops = items[p["parent"]], hops + 1
        if p["id"] in leads:
            leads[p["id"]]["agents"].append(it)
    return list(leads.values())
