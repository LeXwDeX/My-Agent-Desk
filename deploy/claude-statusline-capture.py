#!/usr/bin/env python3
"""把 Claude Code 的订阅限额（statusline stdin 里的 rate_limits）落盘，供 Agent Deck 读取。

三种用法：
  claude-statusline-capture.py                    作为 statusLine 命令运行：读 stdin，写 <配置目录>/agent-deck-rate-limits.json
  claude-statusline-capture.py --chain "<命令>"   同上，再把原来的 statusLine 命令（同一份 stdin）的输出原样打印出来
  claude-statusline-capture.py install [配置目录]    把本脚本（连同 claude-usage-write.py）复制到固定位置，并在 settings.json 里配置 statusLine
                                                  （已有 statusLine 时用 --chain 包起来，原命令保留）
  claude-statusline-capture.py uninstall [配置目录]  还原原来的 statusLine（没有就删掉这一项）

配置目录默认取 $CLAUDE_CONFIG_DIR，再缺省 ~/.claude。rate_limits 只在 Claude.ai 订阅账号、且会话收到第一次 API
响应之后才有；没有就什么也不写。只写限额数字与时间，不记录会话内容。零依赖，仅用 Python 标准库。
"""
from __future__ import annotations

import json
import os
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

OUT_NAME = "agent-deck-rate-limits.json"
INSTALL_DIR = Path.home() / "Library" / "Application Support" / "agent-deck" if sys.platform == "darwin" else Path.home() / ".local" / "share" / "agent-deck"
INSTALLED = INSTALL_DIR / "claude-statusline-capture.py"
MARK = "claude-statusline-capture.py"
USAGE_WRITE = "claude-usage-write.py"
KEPT_NAME = "agent-deck-prev-statusline.json"  # 备份原 statusLine（放在配置目录里的单独文件，不往 settings.json 塞自定义键）


def config_dir(arg: str | None = None) -> Path:
    return Path(arg or os.environ.get("CLAUDE_CONFIG_DIR") or "~/.claude").expanduser()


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


def capture(raw: str, cfg: Path) -> None:
    try:
        data = json.loads(raw)
    except ValueError:
        return
    rl = data.get("rate_limits") if isinstance(data, dict) else None
    if not isinstance(rl, dict) or not rl:
        return
    # 只留已知的限额窗口，丢掉其它字段
    keep = {k: rl[k] for k in ("five_hour", "seven_day", "seven_day_fable", "spend_limit") if isinstance(rl.get(k), dict)}
    if keep:
        write_atomic(cfg / OUT_NAME, json.dumps({"at": int(time.time() * 1000), "rate_limits": keep}, ensure_ascii=False))


def run(argv: list[str]) -> int:
    chain = None
    if len(argv) >= 2 and argv[0] == "--chain":
        chain = argv[1]
    raw = sys.stdin.buffer.read()  # 按字节读写：原命令的 stdin / stdout 原样转交，不因编码问题让状态栏整个出错
    try:
        capture(raw.decode("utf-8", "replace"), config_dir())
    except OSError:
        pass  # 写不了不能影响 Claude Code 的状态栏
    if chain:
        try:
            r = subprocess.run(chain, shell=True, input=raw, capture_output=True, timeout=5)
            sys.stdout.buffer.write(r.stdout)
            sys.stdout.flush()
        except (OSError, subprocess.SubprocessError):
            pass
    return 0


def load_settings(p: Path) -> dict:
    return json.loads(p.read_text()) if p.exists() else {}


def save_settings(p: Path, d: dict) -> None:
    # 跟随符号链接（dotfiles 仓库常把 settings.json 链出去），并保留原文件权限（里面可能有 env 令牌，不放宽成 0644）
    target = p.resolve() if p.exists() else p
    mode = stat.S_IMODE(target.stat().st_mode) if target.exists() else 0o644
    write_atomic(target, json.dumps(d, indent=2, ensure_ascii=False) + "\n")
    os.chmod(target, mode)


def command_for(chain: str | None) -> str:
    # 用 shell 引号（不是 JSON 引号）：原命令里的 $、反引号、$(...) 不能在外层被提前展开，非 ASCII 字符也要原样保留
    base = f"python3 {shlex.quote(str(INSTALLED))}"
    return base + (f" --chain {shlex.quote(chain)}" if chain else "")


def install(cfg: Path) -> None:
    if not cfg.is_dir():
        raise SystemExit(f"没有找到 Claude Code 配置目录 {cfg}，跳过 statusLine 配置")
    INSTALL_DIR.mkdir(parents=True, exist_ok=True)
    if not (INSTALLED.exists() and Path(__file__).resolve() == INSTALLED.resolve()):  # 用已安装的副本执行 install 时不自拷贝
        shutil.copyfile(__file__, INSTALLED)
    os.chmod(INSTALLED, 0o755)
    uw = Path(__file__).resolve().parent / USAGE_WRITE  # Claude App 定时任务用的写入脚本，放到同一固定位置
    if uw.is_file() and uw != (INSTALL_DIR / USAGE_WRITE).resolve():
        shutil.copyfile(uw, INSTALL_DIR / USAGE_WRITE)
        os.chmod(INSTALL_DIR / USAGE_WRITE, 0o755)
    sp = cfg / "settings.json"
    d = load_settings(sp)
    cur = d.get("statusLine")
    if isinstance(cur, dict) and MARK in str(cur.get("command", "")):
        print("已安装，无需重复配置")
        return
    if sp.exists():
        bak = cfg / "settings.json.bak-agent-deck"
        shutil.copyfile(sp, bak)
        os.chmod(bak, 0o600)  # 备份里同样可能有令牌
    chain = None
    if cur is not None:
        write_atomic(cfg / KEPT_NAME, json.dumps(cur, ensure_ascii=False))
        if isinstance(cur, dict) and cur.get("type") == "command" and cur.get("command"):
            chain = str(cur["command"])
    else:  # 原来没有 statusLine：清掉上一次安装残留的备份，免得 uninstall 还原出用户已删掉的旧配置
        try:
            (cfg / KEPT_NAME).unlink()
        except OSError:
            pass
    new ={"type": "command", "command": command_for(chain)}
    if isinstance(cur, dict):
        new.update({k: v for k, v in cur.items() if k not in ("type", "command")})
    d["statusLine"] = new
    save_settings(sp, d)
    print(f"已配置 {sp} 的 statusLine（原设置备份在 settings.json.bak-agent-deck）；新会话收到第一次响应后开始落盘 {cfg / OUT_NAME}")


def uninstall(cfg: Path) -> None:
    sp = cfg / "settings.json"
    d = load_settings(sp)
    cur = d.get("statusLine")
    if not (isinstance(cur, dict) and MARK in str(cur.get("command", ""))):
        print("没有找到 Agent Deck 的 statusLine 配置，未做改动")
        return
    try:
        prev = json.loads((cfg / KEPT_NAME).read_text())
    except (OSError, ValueError):
        prev = None
    if prev is None:
        d.pop("statusLine", None)
    else:
        d["statusLine"] = prev
    save_settings(sp, d)
    try:
        (cfg / KEPT_NAME).unlink()
    except OSError:
        pass
    print("已还原 statusLine；落盘文件与脚本副本保留，可手动删除")


def main() -> int:
    a = sys.argv[1:]
    if a and a[0] in ("install", "uninstall"):
        (install if a[0] == "install" else uninstall)(config_dir(a[1] if len(a) > 1 else None))
        return 0
    return run(a)


if __name__ == "__main__":
    sys.exit(main())
