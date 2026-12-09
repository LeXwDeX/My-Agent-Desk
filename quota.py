"""订阅用量采集：Claude 订阅、Codex、Antigravity 各自的限额窗口（已用百分比 + 重置时间）。

输出结构（state["quotas"] 的元素；时间一律毫秒）：
  {"id": 档位 id, "label": 显示名, "plan": 套餐名|None, "at": 快照时间,
   "windows": [{"key", "label", "used": 0~100 的已用百分比|None, "resets_at": 毫秒|None, "est": 是否推算}]}

重置时间一律取来源给的实测值，不写死任何周期锚点。窗口已过期时（数据是旧快照）：长窗口（>24 小时，如周窗口）按自身长度
从上一次的重置时间顺延到下一个未来时刻；短窗口（如 5 小时，从首次使用起算）和长度未知的窗口没有可信的下一个重置时间。
两种情况都是 est=True、已用记 0，后者 resets_at 为空，表示“当前没有进行中的窗口”。

- Claude：Claude Code 的 statusline 脚本（deploy/claude-statusline-capture.py）把 stdin 里的 rate_limits
  写到 <配置目录>/agent-deck-rate-limits.json，这里只读该文件。
- Codex：读 ~/.codex/sessions 里最近的 rollout（*.jsonl）里最后一条 token_count 事件的 rate_limits（免凭据，是上次使用时的快照）。
- Antigravity：调本机 language server 的 GetUserStatus（只连 127.0.0.1，令牌取自 daemon/hub_*.json，仅在进程内使用，
  不打印、不落盘、不上报；返回的账号信息一律丢弃，只取套餐名与各模型组的额度）。

任何一步失败都返回空，不影响其它档位与会话采集。
"""
from __future__ import annotations

import http.client
import json
import os
import re
import time
import urllib.request
from datetime import datetime
from pathlib import Path

CLAUDE_FILE = "agent-deck-rate-limits.json"
AGY_TTL = 30.0          # Antigravity 接口成功后缓存多久
AGY_FAIL_TTL = 15.0     # 失败后多久再试
AGY_TIMEOUT = 2.0
AGY_MAX_BYTES = 2 * 1024 * 1024
CODEX_TAIL = 256 * 1024
CODEX_FILES = 6         # sessions 与 archived_sessions 各看最近这么多个 rollout 文件
MAX_WINDOWS = 8

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):  # 不跟随重定向：令牌头只发给 127.0.0.1 上的这一个端口
        return None


# 不走代理（http_proxy 环境变量 / 系统代理会把带令牌的请求转给代理）、不跟随重定向
_AGY_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect)

_AGY_CACHE: dict[str, tuple[float, dict | None]] = {}
_CODEX_CACHE: dict[str, tuple[tuple, dict | None]] = {}

# Claude statusline 的窗口：key → (显示名, 窗口秒数)
CLAUDE_WINDOWS = {"five_hour": ("5 小时", 5 * 3600), "seven_day": ("7 天", 7 * 86400)}
SPEND_PERIOD_SECS = {"daily": 86400, "weekly": 7 * 86400}


def _num(v) -> float | None:
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and v == v and abs(v) < 1e15 else None


def _pct(v) -> float | None:
    n = _num(v)
    return None if n is None else round(max(0.0, min(n, 1000.0)), 2)


SHORT_WINDOW_SECS = 86400  # 不超过这个长度的窗口是“从首次使用起算”的，过期后没有可信的下一个重置时间


def roll_window(resets_ms: int | None, length_s: float | None, now_ms: int) -> tuple[int | None, bool]:
    """重置时间已过时：长窗口（周窗口等）按自身长度顺延到未来；短窗口或长度未知则没有进行中的窗口（None）。
    返回 (新的重置时间, 是否过期推算)。"""
    if resets_ms is None or resets_ms > now_ms:
        return resets_ms, False
    if not length_s or length_s <= SHORT_WINDOW_SECS:
        return None, True
    step = int(length_s * 1000)
    return resets_ms + ((now_ms - resets_ms) // step + 1) * step, True


def make_window(key: str, label: str, used, resets_ms, length_s, now_ms: int) -> dict:
    """过期的窗口：旧快照里的用量不再有意义，已用记 0。est=True 且 resets_at 为空 = 当前没有进行中的窗口。"""
    used = _pct(used)
    resets, est = roll_window(resets_ms, length_s, now_ms)
    if est:
        used = 0.0
    return {"key": key, "label": label, "used": used, "resets_at": resets, "est": est}


def parse_iso_ms(v) -> int | None:
    if not isinstance(v, str):
        return None
    try:
        return int(datetime.fromisoformat(v.strip().replace("Z", "+00:00")).timestamp() * 1000)
    except ValueError:
        return None


# ---------------------------------------------------------------- Claude

def claude_quota(cfg: Path, now_ms: int) -> dict | None:
    try:
        raw = json.loads((cfg / CLAUDE_FILE).read_text())
    except (OSError, ValueError):
        return None
    rl = raw.get("rate_limits") if isinstance(raw, dict) else None
    at = _num(raw.get("at")) if isinstance(raw, dict) else None  # json.loads 认 NaN / Infinity，int() 会抛错
    if not isinstance(rl, dict) or at is None:
        return None
    wins = []
    for key, (label, length) in CLAUDE_WINDOWS.items():
        w = rl.get(key)
        if isinstance(w, dict):
            sec = _num(w.get("resets_at"))
            wins.append(make_window(key, label, w.get("used_percentage"), int(sec * 1000) if sec else None, length, now_ms))
    sp = rl.get("spend_limit")
    if isinstance(sp, dict):
        sec = _num(sp.get("resets_at"))
        period = sp.get("period") if isinstance(sp.get("period"), str) else ""
        wins.append(make_window("spend_limit", "费用上限", sp.get("used_percentage"), int(sec * 1000) if sec else None,
                                SPEND_PERIOD_SECS.get(period), now_ms))
    if not wins:
        return None
    plan = raw.get("plan") if isinstance(raw.get("plan"), str) else None
    return {"plan": plan, "at": int(at), "windows": wins[:MAX_WINDOWS]}


# ---------------------------------------------------------------- Codex

def _codex_windows(rl: dict, now_ms: int) -> list[dict]:
    wins = []
    for key, default_label in (("primary", "5 小时"), ("secondary", "7 天")):
        w = rl.get(key)
        if not isinstance(w, dict):
            continue
        minutes = _num(w.get("window_minutes"))
        label = default_label
        if minutes:
            label = (f"{int(minutes)} 分钟" if minutes < 60 else
                     f"{int(minutes // 60)} 小时" if minutes < 2880 else f"{int(round(minutes / 1440))} 天")
        sec = _num(w.get("resets_at"))
        wins.append(make_window(key, label, w.get("used_percent"), int(sec * 1000) if sec else None,
                                minutes * 60 if minutes else None, now_ms))
    return wins


def _read_tail(path: Path, size: int) -> bytes | None:
    """文件尾部最后 CODEX_TAIL 字节左右（丢掉被截断的半行）。.zst 流式解压，只保留尾部；读不了返回 None。"""
    try:
        if path.name.endswith(".zst"):
            try:
                from compression import zstd  # Python 3.14+ 标准库；更老的版本读不了压缩件
            except ImportError:
                return None
            buf = b""
            try:
                with zstd.open(path, "rb") as f:
                    while chunk := f.read(1 << 20):
                        buf = (buf + chunk)[-2 * CODEX_TAIL:]
            except zstd.ZstdError:  # 坏的压缩件：ZstdError 直接继承 Exception，不在下面的列表里
                return None
            return buf[buf.find(b"\n") + 1:] if len(buf) >= 2 * CODEX_TAIL else buf
        with path.open("rb") as f:
            if size > CODEX_TAIL:
                f.seek(size - CODEX_TAIL)
                f.readline()
            return f.read()
    except (OSError, ValueError, EOFError, RuntimeError):
        return None


def _codex_usable(rl) -> bool:
    """账号级的限额快照（limit_id 缺省或为 codex）且至少有一个窗口。按模型单列的额度（如 limit_id=codex_xxx）
    和 primary/secondary 都为空的快照跳过，免得盖掉更早的有效快照。"""
    if not isinstance(rl, dict):
        return False
    lid = rl.get("limit_id")
    if lid is not None and lid != "codex":
        return False
    return any(isinstance(rl.get(k), dict) for k in ("primary", "secondary"))


def _codex_last_limits(path: Path) -> dict | None:
    """文件尾部最后一条带 rate_limits 的 token_count 事件：{"at": 毫秒, "rl": {...}}。"""
    try:
        st = path.stat()
    except OSError:
        return None
    sig = (st.st_mtime_ns, st.st_size)
    hit = _CODEX_CACHE.get(str(path))
    if hit and hit[0] == sig:
        return hit[1]
    data = _read_tail(path, st.st_size)
    out = None
    for ln in reversed((data or b"").splitlines()):
        if b"rate_limits" not in ln:
            continue
        try:
            o = json.loads(ln)
        except ValueError:
            continue
        p = o.get("payload") if isinstance(o, dict) else None
        if isinstance(p, dict) and p.get("type") == "token_count" and _codex_usable(p.get("rate_limits")):
            at = parse_iso_ms(o.get("timestamp"))
            if at:
                out = {"at": at, "rl": p["rate_limits"]}
                break
    _CODEX_CACHE[str(path)] = (sig, out)
    return out


def _walk_rollouts(d: str, depth: int, out: list[tuple[int, str, Path]]) -> None:
    """目录树里的 rollout 文件 (mtime 纳秒, 文件名, 路径)。不跟随符号链接，只收普通文件，深度有限；
    类型取自目录项，只对 rollout 文件 stat（每轮都会走一遍整棵树）。与 deck-push 的 walk_rollouts 口径一致。"""
    try:
        with os.scandir(d) as it:
            ents = list(it)
    except OSError:
        return
    for e in ents:
        try:
            if e.is_dir(follow_symlinks=False):
                if depth > 0:
                    _walk_rollouts(e.path, depth - 1, out)
            elif e.is_file(follow_symlinks=False) and e.name.startswith("rollout-") and (
                    e.name.endswith(".jsonl") or e.name.endswith(".jsonl.zst")):
                out.append((e.stat(follow_symlinks=False).st_mtime_ns, e.name, Path(e.path)))
        except OSError:
            continue


def _codex_recent_files(root: Path) -> list[Path]:
    """最近有写入的 rollout：sessions/ 与 archived_sessions/ 里各取修改时间最近的几个。
    按 mtime 而不是日期目录挑——被 resume 的旧会话会把最新的限额快照写进旧日期目录。
    完工的会话会被压缩成 .jsonl.zst，所以两种扩展名都收。"""
    out: list[Path] = []
    for sub in ("sessions", "archived_sessions"):
        found: list[tuple[int, str, Path]] = []
        _walk_rollouts(str(root / sub), 4, found)
        found.sort(key=lambda t: (t[0], t[1]), reverse=True)
        out += [t[2] for t in found[:CODEX_FILES]]
    return out


def codex_quota(root: Path, now_ms: int) -> dict | None:
    files = _codex_recent_files(root)
    best = None
    for f in files:
        r = _codex_last_limits(f)
        if r and (best is None or r["at"] > best["at"]):
            best = r
    keep = {str(f) for f in files}
    prefix = str(root).rstrip(os.sep) + os.sep  # 带分隔符，免得 ~/.codex 把 ~/.codex-work 的缓存也清掉
    for k in [k for k in _CODEX_CACHE if k.startswith(prefix) and k not in keep]:
        del _CODEX_CACHE[k]  # 不再被看到的文件从缓存里清掉
    if best is None:
        return None
    wins = _codex_windows(best["rl"], now_ms)
    if not wins:
        return None
    plan = best["rl"].get("plan_type")
    return {"plan": plan if isinstance(plan, str) else None, "at": best["at"], "windows": wins[:MAX_WINDOWS]}


# ---------------------------------------------------------------- Antigravity

def _agy_endpoint(root: Path) -> tuple[int, str] | None:
    """daemon/hub_*.json 里本机 language server 的 http 端口与令牌。
    只信当前用户自己的文件，且进程还活着：令牌只会发给本机 127.0.0.1 上这个仍在运行的进程。"""
    try:
        files = sorted((root / "daemon").glob("hub_*.json"), key=lambda f: f.stat().st_mtime, reverse=True)
    except OSError:
        return None
    for f in files[:3]:
        try:
            if f.stat().st_uid != os.getuid():
                continue
            h = json.loads(f.read_text())
        except (OSError, ValueError):
            continue
        if not isinstance(h, dict):
            continue
        port, tok, pid = h.get("httpPort"), h.get("csrfToken"), h.get("pid")
        if not (isinstance(port, int) and not isinstance(port, bool) and 0 < port < 65536):
            continue
        if not (isinstance(tok, str) and 0 < len(tok) <= 128 and re.fullmatch(r"[\w.\-]+", tok, re.ASCII)):  # 与 deck-push 一致，只收 ASCII
            continue
        if not (isinstance(pid, int) and not isinstance(pid, bool) and pid > 0):
            continue
        try:
            os.kill(pid, 0)
        except (ProcessLookupError, OverflowError):  # pid 超出 pid_t 范围会抛 OverflowError
            continue
        except PermissionError:
            pass
        return port, tok
    return None


def _agy_family(label: str) -> str:
    return (label.split() or ["?"])[0][:24]


def agy_parse(status: dict, now_ms: int) -> dict | None:
    """GetUserStatus 的返回 → quota。只取套餐名与各模型的 quotaInfo；账号信息（姓名、邮箱、头像）不读。
    quotaInfo 里缺 remainingFraction 表示 0（protobuf JSON 省略零值），即已用尽。"""
    us = status.get("userStatus") if isinstance(status, dict) else None
    if not isinstance(us, dict):
        return None
    tier = us.get("userTier") if isinstance(us.get("userTier"), dict) else {}
    plan_info = (us.get("planStatus") or {}).get("planInfo") if isinstance(us.get("planStatus"), dict) else None
    name = tier.get("name")
    pname = plan_info.get("planName") if isinstance(plan_info, dict) else None
    plan = name if isinstance(name, str) and name else (pname if isinstance(pname, str) and pname else None)
    models = (us.get("cascadeModelConfigData") or {}).get("clientModelConfigs") if isinstance(us.get("cascadeModelConfigData"), dict) else None
    groups: dict[tuple, list[str]] = {}
    for m in models if isinstance(models, list) else []:
        qi = m.get("quotaInfo") if isinstance(m, dict) else None
        if not isinstance(qi, dict) or not isinstance(m.get("label"), str):
            continue
        reset = parse_iso_ms(qi.get("resetTime"))
        frac = _num(qi.get("remainingFraction"))
        if reset is None and frac is None and "remainingFraction" in qi:
            continue
        groups.setdefault((reset, 0.0 if frac is None else frac), []).append(_agy_family(m["label"]))
    wins = []
    for (reset, frac), fams in sorted(groups.items(), key=lambda kv: (kv[0][0] is None, kv[0][0] or 0, kv[0][1])):
        label = max(sorted(set(fams)), key=fams.count)  # 组内最多的模型系列名
        used = round(max(0.0, min(1.0, 1.0 - frac)) * 100, 2)
        if reset is not None and reset <= now_ms:
            wins.append(make_window(f"g{len(wins)}", label, used, reset, None, now_ms))
        else:
            wins.append({"key": f"g{len(wins)}", "label": label, "used": used, "resets_at": reset, "est": False})
    if not wins:
        return None
    return {"plan": plan if isinstance(plan, str) else None, "at": now_ms, "windows": wins[:MAX_WINDOWS]}


def agy_quota(root: Path, now_ms: int) -> dict | None:
    key = str(root)
    hit = _AGY_CACHE.get(key)
    if hit and time.time() < hit[0]:
        return hit[1]
    result = None
    ep = _agy_endpoint(root)
    if ep:
        port, tok = ep
        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetUserStatus",
            data=json.dumps({"metadata": {"ideName": "antigravity", "extensionName": "antigravity", "locale": "en"}}).encode(),
            method="POST",
            headers={"Content-Type": "application/json", "Connect-Protocol-Version": "1", "X-Codeium-Csrf-Token": tok},
        )
        try:
            with _AGY_OPENER.open(req, timeout=AGY_TIMEOUT) as r:
                status, body = r.status, r.read(AGY_MAX_BYTES + 1)
            if status == 200 and len(body) <= AGY_MAX_BYTES:  # 与 Rust 一致：只认 200
                result = agy_parse(json.loads(body), now_ms)
        except (OSError, ValueError, http.client.HTTPException, RecursionError):  # 后两者不是 OSError：漏掉会跳过下面的失败缓存
            result = None  # 不打印异常详情，避免把请求头带进日志
    _AGY_CACHE[key] = (time.time() + (AGY_TTL if result else AGY_FAIL_TTL), result)
    return result


# ---------------------------------------------------------------- 汇总

def collect(sources: list[dict], now_ms: int | None = None) -> list[dict]:
    """按档位配置汇总各订阅的用量。Claude 目录取第一个档位的 id；kind=codex / antigravity 各自一个。"""
    now_ms = now_ms or int(time.time() * 1000)
    out, seen_dirs = [], set()
    for s in sources:
        kind = s.get("kind")
        root = Path(os.path.expanduser(s["dir"]))
        try:  # 单个订阅出错只让它自己缺席，不连累其它订阅
            if kind == "antigravity":
                q, label = agy_quota(root, now_ms), s.get("label") or "Antigravity"
            elif kind == "codex":
                q, label = codex_quota(root, now_ms), s.get("label") or "Codex"
            else:  # 其余（缺省、空字符串、未知 kind）都按 Claude 目录处理（与 scan() 和 deck-push 一致）
                if s["dir"] in seen_dirs:
                    continue
                seen_dirs.add(s["dir"])
                q = claude_quota(root, now_ms)
                label = "Claude" if s["dir"].rstrip("/") == "~/.claude" else (s.get("label") or "Claude")
        except Exception:  # noqa: BLE001
            continue
        if q:
            out.append({"id": s["id"], "label": label, **q})
    return out
