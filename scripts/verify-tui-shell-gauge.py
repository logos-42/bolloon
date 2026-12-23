#!/usr/bin/env python3
"""真 TUI 冒烟: 假 LLM 发起 shell 工具调用 → 点击底部仪表 → 看实时 tail 浮层。

复用 scripts/verify-rust-tui.py 的 pty/VT 回放框架 (Term/Screen)，
但换成专用 StubLlm: 第 1 次 SSE 返回 shell 工具调用 (sleep + find 大量文件)，
第 2 次非流式返回最终文本。
"""
import importlib.util
import json
import os
import shutil
import socket
import struct
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
spec = importlib.util.spec_from_file_location("vrt", HERE / "verify-rust-tui.py")
vrt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vrt)


class ShellStub:
    def __init__(self, many_dir):
        self.hits = 0
        self.many_dir = many_dir
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self.stop = False
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self):
        while not self.stop:
            try:
                self.sock.settimeout(0.3)
                conn, _ = self.sock.accept()
            except (socket.timeout, OSError):
                continue
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn):
        try:
            data = b""
            while b"\r\n\r\n" not in data:
                chunk = conn.recv(65536)
                if not chunk:
                    return
                data += chunk
            head, _, body = data.partition(b"\r\n\r\n")
            clen = 0
            for line in head.split(b"\r\n")[1:]:
                if line.lower().startswith(b"content-length:"):
                    clen = int(line.split(b":")[1].strip())
            while len(body) < clen:
                chunk = conn.recv(65536)
                if not chunk:
                    break
                body += chunk
            self.hits += 1
            streaming = b'"stream":true' in body.replace(b" ", b"")
            if self.hits == 1 and streaming:
                args = json.dumps({
                    "commands": ["sleep 1", f"find {self.many_dir} -type f"]
                })
                ev = json.dumps({
                    "choices": [{
                        "delta": {"tool_calls": [{
                            "index": 0,
                            "id": "call_gauge_1",
                            "type": "function",
                            "function": {"name": "shell", "arguments": args},
                        }]},
                        "finish_reason": "tool_calls",
                    }],
                }, ensure_ascii=False)
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                    b"Connection: close\r\n\r\n"
                    + b"data: " + ev.encode() + b"\n\ndata: [DONE]\n\n"
                )
                return
            final = json.dumps({
                "choices": [{"message": {"content": "跑完了。"}, "index": 0}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            }, ensure_ascii=False).encode()
            conn.sendall(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                + b"Content-Length: " + str(len(final)).encode() + b"\r\n"
                + b"Connection: close\r\n\r\n" + final
            )
        except OSError:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def close(self):
        self.stop = True
        try:
            self.sock.close()
        except OSError:
            pass


def main():
    bin_path = ROOT / "rust" / "target" / "debug" / "bolloon"
    assert bin_path.exists(), "先跑: cd rust && cargo build -p bolloon-cli --bin bolloon"
    home = tempfile.mkdtemp(prefix="bolloon-gauge-home-")
    many = Path(tempfile.mkdtemp(prefix="bolloon-gauge-files-"))
    for i in range(1500):
        (many / f"f{i:04d}").write_bytes(b"x")
    stub = ShellStub(str(many))
    env = {
        "BOLLOON_HOME": home,
        "BOLLOON_BASE_URL": f"http://127.0.0.1:{stub.port}/v1",
        "BOLLOON_API_KEY": "gauge-probe",
        "BOLLOON_MODEL": "stub-model",
        "BOLLOON_PERM_MODE": "bypass",
        "NO_COLOR": "",
        "EDITOR": "true",
    }
    t = None
    ok = False
    try:
        t = vrt.Term([str(bin_path), "chat"], env)
        assert t.wait_for(vrt.booted, timeout=25.0), "TUI 没启动"
        t.send("跑一条 shell 命令", settle=0.2)
        t.send("\r", settle=0.6)

        def gauge(scr):
            return any("点击看输出" in line for line in scr.lines())

        assert t.wait_for(gauge, timeout=25.0), "状态行没出现可点击仪表:\n" + "\n".join(t.screen().lines())

        def panel(scr):
            return any("shell 输出 tail" in line for line in scr.lines())

        for attempt in range(4):
            scr = t.screen()
            row = next(
                (i for i, line in enumerate(scr.lines()) if "点击看输出" in line),
                None,
            )
            if row is None:
                break
            at = scr.lines()[row].find("点击看输出")
            for dy in (0, -1, 1, -2, 2):
                for dx in (2, 8):
                    x, y = at + dx, row + dy
                    t.send(f"\x1b[<0;{x};{y}M", settle=0.25)
                    if panel(t.screen()):
                        print(f"点击命中: attempt={attempt} x={x} y={y}")
                        break
                if panel(t.screen()):
                    break
            if panel(t.screen()):
                break
        assert t.wait_for(panel, timeout=5.0), "点击后没打开 tail 浮层:\n" + "\n".join(t.screen().lines())

        def tail(scr):
            return any("[out] " in line for line in scr.lines())

        assert t.wait_for(tail, timeout=20.0), "浮层里没出现实时 stdout:\n" + "\n".join(t.screen().lines())
        for line in t.screen().lines():
            if "输出 tail" in line or "[out] " in line:
                print(line)
        print("✓ 真 TUI shell 仪表冒烟通过 (运行中可见 → 点击 → 实时 tail)")
        ok = True
    finally:
        if t:
            t.close()
        stub.close()
        shutil.rmtree(home, ignore_errors=True)
        shutil.rmtree(many, ignore_errors=True)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
