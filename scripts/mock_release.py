#!/usr/bin/env python3
"""本地 mock 一个 GitHub Release，用于验证自动更新链路（CI 与本地手工测试）。

用法示例：
    python scripts/mock_release.py --port 18997 --root ./dist \
        --asset setup-1.2.2.exe --asset-name whale-model-hub-setup-1.2.2.exe --version 1.2.2

然后让被测程序指向它：
    WHALE_UPDATE_API=http://127.0.0.1:18997 whale-model-hub --port 18982 --admin-port 18983

只会响应 `*/releases/latest`（返回一条只有单个资产的 Release），其余路径按静态文件返回。
"""
import argparse
import http.server
import json
import os
import socketserver


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=18997)
    ap.add_argument("--root", required=True, help="静态文件根目录（安装包所在目录）")
    ap.add_argument("--asset", required=True, help="root 下的文件名，作为下载地址")
    ap.add_argument("--asset-name", default="", help="Release 里展示的资产名，默认同 --asset")
    ap.add_argument("--version", default="9.9.9", help="mock 版本号（不带 v）")
    args = ap.parse_args()

    asset_name = args.asset_name or args.asset
    size = os.path.getsize(os.path.join(args.root, args.asset))
    base = f"http://127.0.0.1:{args.port}"

    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *a, **k):
            super().__init__(*a, directory=args.root, **k)

        def log_message(self, *a):  # 静默，避免刷屏
            pass

        def do_GET(self):
            if self.path.endswith("/releases/latest"):
                body = json.dumps({
                    "tag_name": "v" + args.version,
                    "name": "mock " + args.version,
                    "body": "mock release for update verification",
                    "html_url": base + "/",
                    "published_at": "2026-01-01T00:00:00Z",
                    "assets": [{
                        "name": asset_name,
                        "size": size,
                        "browser_download_url": f"{base}/{args.asset}",
                    }],
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            else:
                super().do_GET()

    socketserver.TCPServer.allow_reuse_address = True
    with socketserver.TCPServer(("127.0.0.1", args.port), Handler) as srv:
        print(f"mock release on {base} -> {asset_name} ({size} bytes)", flush=True)
        srv.serve_forever()


if __name__ == "__main__":
    main()
