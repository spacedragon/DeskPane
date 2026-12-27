#!/usr/bin/env python3
"""Serves this folder to browsers on this computer only.

    python3 serve.py [port]

Browsers treat http://127.0.0.1 as secure, so no certificate is needed. For
other devices put the folder on any static web server with HTTPS instead.
"""
import http.server
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent
TYPES = {
    '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.css': 'text/css',
    '.wasm': 'application/wasm', '.svg': 'image/svg+xml', '.png': 'image/png',
    '.webmanifest': 'application/manifest+json', '.txt': 'text/plain; charset=utf-8',
}


class Handler(http.server.SimpleHTTPRequestHandler):
    # The registry of Windows can name other types, which browsers then refuse.
    extensions_map = {'': 'application/octet-stream', **TYPES}

    def __init__(self, *args):
        super().__init__(*args, directory=str(ROOT))

    def end_headers(self):
        cached = self.path.startswith('/assets-')
        self.send_header('Cache-Control', 'max-age=31536000, immutable' if cached else 'no-cache')
        self.send_header('X-Content-Type-Options', 'nosniff')
        self.send_header('X-Frame-Options', 'DENY')
        super().end_headers()

    def list_directory(self, path):
        self.send_error(404)

    def log_message(self, *args):
        pass


if __name__ == '__main__':
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8788
    with http.server.ThreadingHTTPServer(('127.0.0.1', port), Handler) as server:
        print(f'DeskPane: http://127.0.0.1:{server.server_port}/  (Ctrl+C ends)', flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
