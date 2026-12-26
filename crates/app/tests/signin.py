# A stand-in for the site that signs anyone in as grace, for the click tests.
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlsplit


class Site(BaseHTTPRequestHandler):
    def answer(self, status, body=b"{}", **headers):
        self.send_response(status)
        for k, v in headers.items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path != "/device/connect":
            return self.answer(200, b"<title>stand-in</title>", **{"Content-Type": "text/html"})
        q = parse_qs(url.query)
        self.answer(302, Location=f"http://127.0.0.1:{q['port'][0]}/callback?code=x&state={q['state'][0]}")

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.path == "/api/v1/device/exchange":
            return self.answer(200, json.dumps({"token": "kd_test2", "username": "grace", "resumed": True}).encode())
        self.answer(200 if self.path == "/api/v1/device/logout" else 503)


HTTPServer(("127.0.0.1", 8999), Site).serve_forever()
