#!/usr/bin/env python3
"""冒烟验证 TUI 启动 Dashboard 的更新提示（假 release + pty）。

用 BOLLOON_UPDATE_API_BASE 指向本地假 release，起真 `bolloon chat`，
断言启动面板出现「⬆ v999.0.0 可更新 · /update install」。
"""
import fcntl
import json
import os
import pty
import select
import shutil
import struct
import subprocess
import tempfile
import termios
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "rust" / "target" / "debug" / "bolloon"
PORT = 18082


def main():
    assert BIN.exists(), "先跑: cd rust && cargo build -p bolloon-cli --bin bolloon"
    payload = json.dumps({"tag_name": "v999.0.0", "assets": []}).encode()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/release.json":
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_):
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    tmp = tempfile.mkdtemp(prefix="bolloon-tui-tip-")
    master = None
    proc = None
    try:
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        env = {
            **os.environ,
            "TERM": "xterm-256color",
            "BOLLOON_HOME": tmp,
            "BOLLOON_UPDATE_API_BASE": f"http://127.0.0.1:{PORT}/release.json",
        }
        proc = subprocess.Popen(
            [str(BIN), "chat"], stdin=slave, stdout=slave, stderr=slave, env=env
        )
        os.close(slave)
        slave = None
        out = b""
        deadline = time.time() + 10
        while time.time() < deadline and proc.poll() is None:
            ready, _, _ = select.select([master], [], [], 0.2)
            if ready:
                try:
                    out += os.read(master, 65536)
                except OSError:
                    break
            if "可更新".encode() in out:
                break
        text = out.decode("utf-8", "replace")
        for line in text.splitlines():
            if "可更新" in line or "update_status" in line:
                print(line)
        assert "可更新" in text, "启动面板没出现更新提示:\n" + text[-3000:]
        assert "/update" in text, "tip 缺少可执行动作:\n" + text[-3000:]
        print("✓ TUI 启动更新提示冒烟通过")
    finally:
        if proc and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
        if master is not None:
            os.close(master)
        srv.shutdown()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
