"""订阅用量采集：Claude 订阅、Codex、Antigravity 各自的限额窗口（已用百分比 + 重置时间）。

输出结构（state["quotas"] 的元素；时间一律毫秒）：
  {"id": 档位 id, "label": 显示名, "plan": 套餐名|None, "at": 快照时间,
   "windows": [{"key", "label", "used": 0~100 的已用百分比|None, "resets_at": 毫秒|None, "est": 是否推算}]}

重置时间一律取来源给的实测值，不写死任何周期锚点。窗口已过期时（数据是旧快照）：长窗口（>24 小时，如周窗口）按自身长度
从上一次的重置时间顺延到下一个未来时刻；短窗口（如 5 小时，从首次使用起算）和长度未知的窗口没有可信的下一个重置时间。
两种情况都是 est=True、已用为 None（过期后不知道真实用量），后者 resets_at 为空，表示“没有可信的重置时间”。

- Claude：Claude Code 的 statusline 脚本（deploy/claude-statusline-capture.py）把 stdin 里的 rate_limits
  写到 <配置目录>/agent-deck-rate-limits.json；Claude App（桌面应用）不执行 statusLine，由定时任务经
  deploy/claude-usage-write.py 写同一个文件。这里只读该文件。
- Codex：优先让本机 `codex app-server` 查询账号的限额（实时；只用 Codex 自己的登录态，这里不读取也不保存任何令牌，
  只取限额数字）；找不到 codex、查询失败或结果超过 5 分钟时，回退到 ~/.codex/sessions 里最近 rollout 里最后一条
  token_count 事件的 rate_limits（免凭据，是上次使用时的快照）。实时查询在后台线程里刷新，采集函数只读缓存。
- Antigravity：调本机 language server 的 GetUserStatus（只连 127.0.0.1，令牌取自 daemon/hub_*.json，仅在进程内使用，
  不打印、不落盘、不上报；返回的账号信息一律丢弃，只取套餐名与各模型组的额度）。

任何一步失败都返回空，不影响其它档位与会话采集。
"""
from __future__ import annotations

import http.client
import json
import os
import re
import select
import shutil
import subprocess
import threading
import time
import urllib.request
from datetime import datetime
from pathlib import Path

CLAUDE_FILE = "agent-deck-rate-limits.json"
AGY_TTL = 30.0          # Antigravity 接口成功后缓存多久
AGY_FAIL_TTL = 15.0     # 失败后多久再试
AGY_TIMEOUT = 2.0
AGY_MAX_BYTES = 2 * 1024 * 1024
CODEX_LIVE_TTL = 60.0         # 实时查询成功后多久再刷新
CODEX_LIVE_STALE = 300.0      # 实时结果超过这么久就不用了（回退 rollout 快照）
CODEX_LIVE_FAIL_TTL = 120.0   # 失败后多久再试
CODEX_LIVE_TIMEOUT = 15.0     # 整次查询（启动、握手、读取）的总超时
CODEX_LIVE_MAX_BYTES = 1024 * 1024
CODEX_LIVE_MAX_LINE = 256 * 1024
CODEX_MAC_BIN = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"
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
_LIVE_LOCK = threading.Lock()
_LIVE: dict[str, dict] = {}  # 档位目录 → {"best": {"at", "rl"}|None, "ok_at", "fail_until"（monotonic）, "running", "err"}

# Claude statusline 的窗口：key → (显示名, 窗口秒数)
CLAUDE_WINDOWS = {"five_hour": ("5 小时", 5 * 3600), "seven_day": ("通用", 7 * 86400),
                  "seven_day_fable": ("Fable 5", 7 * 86400)}   # Claude 订阅只有周额度：通用（全部模型）+ 按模型单列的 Fable 5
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
    """过期的窗口：旧快照里的用量不再有意义，且不知道真实用量（可能在别处用过），已用记 None。
    est=True 且 resets_at 为空 = 没有可信的重置时间。"""
    used = _pct(used)
    resets, est = roll_window(resets_ms, length_s, now_ms)
    if est:
        used = None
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


# ---- Codex 实时查询：本机 `codex app-server` 的 account/rateLimits/read

def codex_bin() -> str | None:
    """codex 可执行文件：DECK_CODEX_BIN（设置了就只认它，路径无效即没有实时来源）→ PATH 里的 codex → macOS ChatGPT 桌面应用内置的。"""
    env = os.environ.get("DECK_CODEX_BIN", "").strip()
    cands = [env] if env else [shutil.which("codex") or "", CODEX_MAC_BIN]
    for c in cands:
        if c and os.path.isfile(c) and os.access(c, os.X_OK):
            return c
    return None


def codex_live_parse(result) -> dict | None:
    """account/rateLimits/read 的 result → 与 rollout 的 rate_limits 同形的 {"primary", "secondary", "plan_type"}。
    只取账号级的 codex 额度（rateLimitsByLimitId.codex，或 limitId 缺省/为 codex 的 rateLimits），其它字段（credits、账号信息等）一律丢弃。"""
    if not isinstance(result, dict):
        return None
    by_id = result.get("rateLimitsByLimitId")
    rl = by_id.get("codex") if isinstance(by_id, dict) else None
    top = result.get("rateLimits") if isinstance(result.get("rateLimits"), dict) else None
    if not isinstance(rl, dict):
        if top is None or top.get("limitId") not in (None, "codex"):
            return None
        rl = top
    out: dict = {}
    for key in ("primary", "secondary"):
        w = rl.get(key)
        used = _num(w.get("usedPercent")) if isinstance(w, dict) else None
        if used is not None:
            out[key] = {"used_percent": used, "window_minutes": w.get("windowDurationMins"), "resets_at": w.get("resetsAt")}
    if not out:
        return None
    plan = rl.get("planType") if isinstance(rl.get("planType"), str) else (top or {}).get("planType")
    out["plan_type"] = plan if isinstance(plan, str) else None
    return out


class _Lines:
    """子进程 stdout 的按行读取：总字节与单行长度有上限，带截止时间。"""

    def __init__(self, fd: int, deadline: float):
        self.fd, self.deadline, self.buf, self.total = fd, deadline, b"", 0
        self.poll = select.poll()
        self.poll.register(fd, select.POLLIN)

    def next(self) -> bytes:
        while True:
            i = self.buf.find(b"\n")
            if i >= 0:
                line, self.buf = self.buf[:i], self.buf[i + 1:]
                if len(line) > CODEX_LIVE_MAX_LINE:
                    raise OverflowError("line")
                return line
            if len(self.buf) > CODEX_LIVE_MAX_LINE:
                raise OverflowError("line")
            left = self.deadline - time.monotonic()
            if left <= 0 or not self.poll.poll(int(left * 1000) + 1):  # poll 不受 select 的 FD_SETSIZE（1024）限制
                raise TimeoutError("timeout")
            chunk = os.read(self.fd, 65536)
            if not chunk:
                raise EOFError("eof")
            self.total += len(chunk)
            if self.total > CODEX_LIVE_MAX_BYTES:
                raise OverflowError("total")
            self.buf += chunk

    def response(self, rid: int):
        """等 id=rid 的响应，其它行（通知等）忽略；返回 result。"""
        while True:
            try:
                o = json.loads(self.next())
            except ValueError:
                continue
            if isinstance(o, dict) and type(o.get("id")) is int and o["id"] == rid:
                if "error" in o:
                    raise ValueError("rpc error")
                return o.get("result")


def codex_live_query(bin_path: str, home: Path | None = None, timeout: float = CODEX_LIVE_TIMEOUT) -> dict | None:
    """启动 `<codex> app-server`，握手后读一次限额；返回 codex_live_parse 的结果（结构不对为 None）。传输失败抛异常（调用方只记类型名）。
    argv 列表启动、stderr 丢弃、不设置令牌类环境变量；结束时 terminate（必要时 kill）并 wait 回收。"""
    env = dict(os.environ)
    env.pop("CODEX_HOME", None)  # 默认目录不继承本进程的 CODEX_HOME：实时查询与回退的 rollout 快照必须是同一个档位目录
    if home is not None:
        env["CODEX_HOME"] = str(home)
    p = subprocess.Popen([bin_path, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.DEVNULL, env=env)
    try:
        lines = _Lines(p.stdout.fileno(), time.monotonic() + timeout)

        def send(o):
            p.stdin.write((json.dumps(o) + "\n").encode())
            p.stdin.flush()

        send({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent-deck", "title": "Agent Deck", "version": "0.1.0"}}})
        lines.response(1)
        send({"method": "initialized"})
        send({"id": 2, "method": "account/rateLimits/read"})
        return codex_live_parse(lines.response(2))
    finally:
        try:
            p.stdin.close()
        except OSError:
            pass
        p.terminate()
        try:
            p.wait(2)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
        p.stdout.close()


def _live_refresh(key: str, bin_path: str, home: Path | None) -> None:
    rl, err = None, "ValueError"  # 结构不对（缺窗口等）按失败处理
    try:
        rl = codex_live_query(bin_path, home)
    except Exception as e:  # noqa: BLE001  只记类型名，不带 stderr / 请求内容
        err = type(e).__name__
    finally:
        with _LIVE_LOCK:
            st = _LIVE.get(key)  # 缓存在刷新期间被清掉（如测试 setUp）时不重建条目，也不在后台线程里抛 KeyError
            if st is None:
                pass
            elif rl is not None:
                st.update(running=False, best={"at": int(time.time() * 1000), "rl": rl}, ok_at=time.monotonic(), fail_until=0.0, err=None)
            else:
                st.update(running=False, fail_until=time.monotonic() + CODEX_LIVE_FAIL_TTL, err=err)


def codex_live(root: Path) -> dict | None:
    """实时缓存里的 {"at", "rl"}（≤5 分钟）。缓存过期（>60 秒）且没有刷新在跑、不在失败冷却期时，在后台线程里刷新；
    本函数从不等待查询。找不到 codex 就没有实时来源。"""
    key, now = str(root), time.monotonic()
    with _LIVE_LOCK:
        st = _LIVE.setdefault(key, {"best": None, "ok_at": 0.0, "fail_until": 0.0, "running": False, "err": None})
        best = st["best"] if st["best"] and now - st["ok_at"] <= CODEX_LIVE_STALE else None
        fresh = st["best"] is not None and now - st["ok_at"] < CODEX_LIVE_TTL
        if not fresh and not st["running"] and now >= st["fail_until"]:
            b = codex_bin()
            if b:
                home = root if root != Path(os.path.expanduser("~/.codex")) else None
                st["running"] = True
                try:
                    threading.Thread(target=_live_refresh, args=(key, b, home), daemon=True, name="codex-live").start()
                except RuntimeError:
                    st["running"] = False
            else:  # 找不到 codex：同样进入冷却，免得每次采集都在锁里重新扫一遍 PATH
                st.update(fail_until=now + CODEX_LIVE_FAIL_TTL, err="NotFound")
        return best


def _codex_body(best: dict, now_ms: int) -> dict | None:
    wins = _codex_windows(best["rl"], now_ms)
    if not wins:
        return None
    plan = best["rl"].get("plan_type")
    return {"plan": plan if isinstance(plan, str) else None, "at": best["at"], "windows": wins[:MAX_WINDOWS]}


def codex_quota(root: Path, now_ms: int) -> dict | None:
    """先看实时缓存（≤5 分钟），有就用；否则回退到 rollout 快照。"""
    live = codex_live(root)
    if live is not None:
        body = _codex_body(live, now_ms)
        if body:
            return body
    return _codex_rollout_quota(root, now_ms)


def _codex_rollout_quota(root: Path, now_ms: int) -> dict | None:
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
    return _codex_body(best, now_ms) if best else None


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
