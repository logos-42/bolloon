#!/usr/bin/env python3
"""端到端验证 bolloon update install 的节点重启链路 (假 release + 真节点)。

生物质: 复制当前 bolloon 二进制到临时目录当"待更新二进制", 假 release 提供同款二进制
作为新资产 (SHA256 真校验通过), 本机起真节点占 54188, 在 pty 里回答 y,
验证旧 PID 退出 + 新 PID 接管端口。不碰用户 ~/.bolloon (BOLLOON_HOME 隔离)。
"""
import hashlib
import json
import os
import platform
import pty
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "rust" / "target" / "debug" / "bolloon"
API_PORT = 18081
NODE_PORT = 54188


def asset_name():
    machine = platform.machine().lower()
    if sys.platform == "darwin":
        return "bolloon-macos-arm64" if machine in ("arm64", "aarch64") else "bolloon-macos-x86_64"
    if sys.platform == "linux":
        return "bolloon-linux-x86_64"
    return "bolloon-windows-x86_64.exe"


def listening_pid():
    try:
        out = subprocess.run(
            ["lsof", "-nP", f"-tiTCP:{NODE_PORT}", "-sTCP:LISTEN"],
            capture_output=True, text=True, timeout=5,
        )
        for line in out.stdout.splitlines():
            pid = int(line.strip())
            ps = subprocess.run(["ps", "-p", str(pid), "-o", "comm="],
                                capture_output=True, text=True)
            if "bolloon" in ps.stdout.lower():
                return pid
    except (FileNotFoundError, ValueError, subprocess.TimeoutExpired):
        pass
    return None


def wait_port(up, timeout=30):
    end = time.time() + timeout
    while time.time() < end:
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{NODE_PORT}/", timeout=1)
            if up:
                return True
        except Exception:
            if not up:
                return True
        time.sleep(0.2)
    return False


def main():
    assert BIN.exists(), f"先跑: cd rust && cargo build -p bolloon-cli --bin bolloon ({BIN})"
    tmp = Path(tempfile.mkdtemp(prefix="bolloon-update-e2e-"))
    target = tmp / "bolloon"
    shutil.copy2(BIN, target)
    os.chmod(target, 0o755)
    home = tmp / "home"
    home.mkdir()
    binary = target.read_bytes()
    digest = hashlib.sha256(binary).hexdigest()
    asset = asset_name()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/release.json":
                body = json.dumps({
                    "tag_name": "v9.9.9",
                    "assets": [
                        {"name": asset, "browser_download_url": f"http://127.0.0.1:{API_PORT}/asset"},
                        {"name": "SHA256SUMS.txt", "browser_download_url": f"http://127.0.0.1:{API_PORT}/SHA256SUMS.txt"},
                    ],
                }).encode()
                ctype = "application/json"
            elif self.path == "/asset":
                body, ctype = binary, "application/octet-stream"
            elif self.path == "/SHA256SUMS.txt":
                body, ctype = f"{digest}  dist/{asset}\n".encode(), "text/plain"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", API_PORT), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    node = None
    master = None
    try:
        base_env = {**os.environ, "BOLLOON_HOME": str(home)}
        node = subprocess.Popen([str(target), "web"], env=base_env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        assert wait_port(True), "旧节点没起来 (54188)"
        old_pid = node.pid
        print(f"✓ 旧节点已启动 pid={old_pid}")

        env = {**base_env, "BOLLOON_UPDATE_API_BASE": f"http://127.0.0.1:{API_PORT}/release.json"}
        master, slave = pty.openpty()
        install = subprocess.Popen([str(target), "update", "install"],
                                   stdin=slave, stdout=slave, stderr=slave, env=env)
        os.close(slave)
        # 必须持续 drain: 新节点继承 install 的 pty stdout, LoadingTui 一直画帧,
        # 不读会把 pty 缓冲填满 ⇒ 新节点阻塞在 write, 永远 bind 不了端口。
        chunks = []

        def drain():
            while True:
                try:
                    b = os.read(master, 8192)
                    if not b:
                        break
                    chunks.append(b)
                except OSError:
                    break

        threading.Thread(target=drain, daemon=True).start()
        time.sleep(1.5)
        os.write(master, b"y\n")
        deadline = time.time() + 120
        while install.poll() is None and time.time() < deadline:
            time.sleep(0.2)
        time.sleep(0.5)
        # master 留到验证结束: 新节点继承了 install 的 stdio
        text = b"".join(chunks).decode("utf-8", "replace")
        print(text.strip())
        assert install.poll() is not None, "install 超时"
        assert "✗ 更新失败" not in text, "install 报错"
        assert "✓ SHA256 校验通过" in text, "SHA256 没通过"
        assert "✓ 二进制已原子替换" in text, "没走到替换步骤"
        assert "▶ 已重启本机节点" in text, "没有自动重启节点"

        for _ in range(50):
            if node.poll() is not None:  # poll 会 reap 子进程, 避免僵尸误判
                break
            time.sleep(0.2)
        assert node.poll() is not None, "旧节点没退出"
        import re
        spawned = re.search(r"已重启本机节点 \(pid (\d+)\)", text)
        if not wait_port(True, 30):
            if spawned:
                print("DIAG ps:", subprocess.run(
                    ["ps", "-p", spawned.group(1), "-o", "pid,ppid,stat,comm,args"],
                    capture_output=True, text=True).stdout.strip())
            print("DIAG lsof:", subprocess.run(
                ["lsof", "-nP", f"-iTCP:{NODE_PORT}", "-sTCP:LISTEN"],
                capture_output=True, text=True).stdout.strip())
            if spawned:
                sample = subprocess.run(["sample", spawned.group(1), "1"],
                                        capture_output=True, text=True, timeout=15)
                print("DIAG sample:\n" + "\n".join(sample.stdout.splitlines()[:80]))
            raise AssertionError("新节点没起来 (端口没恢复)")
        new_pid = listening_pid()
        assert new_pid and new_pid != old_pid, f"PID 没换: old={old_pid} new={new_pid}"
        print(f"✓ 端到端通过: pid {old_pid} → {new_pid}, 54188 已由新版接管")
    finally:
        try:
            os.close(master)
        except OSError:
            pass
        srv.shutdown()
        pid = listening_pid()
        if pid:
            os.kill(pid, signal.SIGTERM)
        if node and node.poll() is None:
            node.terminate()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
