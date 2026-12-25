#!/usr/bin/env python3
"""Minimal Python 3 stdlib HTTP wallet service for Anabasis.

Zero third-party packages required. Implements a small ledger matching
`WalletLedger.tla` so `anabasis validate` and `anabasis run` can verify
both concrete HTTP behavior and TLA+ trace conformance end-to-end.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import signal
import sys
import threading
import time
import urllib.request

INITIAL_BALANCE = int(os.environ.get("WALLET_BALANCE", "10"))
AMOUNT = 3
FEE = 1
REQUIRED = AMOUNT + FEE
TXS = ("t1", "t2")


class WalletStore:
    def __init__(self, buggy_race: bool = False) -> None:
        self._lock = threading.Lock()
        self.buggy_race = buggy_race
        self.reset()

    def reset(self) -> dict:
        with self._lock:
            self.available = INITIAL_BALANCE
            self.status = {tx: "NONE" for tx in TXS}
            self.debits = {tx: 0 for tx in TXS}
            self.refunds = {tx: 0 for tx in TXS}
            return self._snapshot()

    def snapshot(self) -> dict:
        with self._lock:
            return self._snapshot()

    def _snapshot(self) -> dict:
        return {
            "available": self.available,
            "status": dict(self.status),
            "debits": dict(self.debits),
            "refunds": dict(self.refunds),
        }

    def open_tx(self, tx: str) -> tuple[int, dict]:
        if self.buggy_race:
            # Opt-in TOCTOU race (--buggy-race / WALLET_BUGGY_RACE=1):
            # read status & balance outside the lock, yield briefly, then debit
            # without re-validating under the lock so concurrent requests for the
            # same tx double-debit and violate WalletLedger.tla.
            with self._lock:
                if tx not in self.status:
                    return 400, {"error": "unknown transaction id", "tx": tx}
                cur_status = self.status[tx]
                cur_available = self.available
            if cur_status != "NONE":
                return 409, {"error": "transaction already opened", "tx": tx}
            if cur_available < REQUIRED:
                return 409, {"error": "insufficient balance", "available": cur_available}
            time.sleep(0.02)
            with self._lock:
                self.available -= REQUIRED
                self.status[tx] = "PROCESSING"
                self.debits[tx] += 1
                return 200, {"tx": tx, **self._snapshot()}

        with self._lock:
            if tx not in self.status:
                return 400, {"error": "unknown transaction id", "tx": tx}
            if self.status[tx] != "NONE":
                return 409, {"error": "transaction already opened", "tx": tx}
            if self.available < REQUIRED:
                return 409, {"error": "insufficient balance", "available": self.available}
            self.available -= REQUIRED
            self.status[tx] = "PROCESSING"
            self.debits[tx] += 1
            return 200, {"tx": tx, **self._snapshot()}

    def approve_tx(self, tx: str) -> tuple[int, dict]:
        with self._lock:
            if tx not in self.status:
                return 400, {"error": "unknown transaction id", "tx": tx}
            if self.status[tx] != "PROCESSING":
                return 409, {"error": "transaction is not PROCESSING", "tx": tx}
            self.status[tx] = "APPROVED"
            return 200, {"tx": tx, **self._snapshot()}

    def fail_tx(self, tx: str) -> tuple[int, dict]:
        with self._lock:
            if tx not in self.status:
                return 400, {"error": "unknown transaction id", "tx": tx}
            if self.status[tx] != "PROCESSING":
                return 409, {"error": "transaction is not PROCESSING", "tx": tx}
            self.status[tx] = "FAILED"
            self.available += REQUIRED
            return 200, {"tx": tx, **self._snapshot()}

    def refund_tx(self, tx: str) -> tuple[int, dict]:
        with self._lock:
            if tx not in self.status:
                return 400, {"error": "unknown transaction id", "tx": tx}
            if self.status[tx] != "APPROVED" or self.refunds[tx] != 0:
                return 409, {"error": "transaction cannot be refunded", "tx": tx}
            self.status[tx] = "REFUNDED"
            self.available += AMOUNT
            self.refunds[tx] = 1
            return 200, {"tx": tx, **self._snapshot()}


STORE = WalletStore()


class ReusableThreadingHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True


class WalletHandler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args) -> None:  # noqa: A002
        return

    def _read_json(self) -> dict:
        length = int(self.headers.get("Content-Length", "0") or "0")
        raw = self.rfile.read(length) if length > 0 else b"{}"
        if not raw.strip():
            return {}
        return json.loads(raw.decode("utf-8"))

    def _send_json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802
        if self.path == "/health":
            self._send_json(200, {"ok": True})
        elif self.path == "/state":
            self._send_json(200, STORE.snapshot())
        else:
            self._send_json(404, {"error": "not found"})

    def do_POST(self) -> None:  # noqa: N802
        try:
            body = self._read_json()
        except Exception as exc:  # noqa: BLE001
            self._send_json(400, {"error": f"invalid json: {exc}"})
            return

        if self.path == "/reset":
            self._send_json(200, {"ok": True, **STORE.reset()})
            return

        tx = body.get("tx")
        if not isinstance(tx, str):
            self._send_json(400, {"error": "missing string field 'tx'"})
            return

        if self.path == "/tx/open":
            status, payload = STORE.open_tx(tx)
        elif self.path == "/tx/approve":
            status, payload = STORE.approve_tx(tx)
        elif self.path == "/tx/fail":
            status, payload = STORE.fail_tx(tx)
        elif self.path == "/tx/refund":
            status, payload = STORE.refund_tx(tx)
        else:
            status, payload = 404, {"error": "not found"}
        self._send_json(status, payload)


def trigger_reset(port: int) -> None:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/reset",
        data=b"{}",
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with opener.open(req, timeout=5) as resp:
        if resp.status != 200:
            raise SystemExit(f"reset failed with HTTP {resp.status}")
        resp.read()


def _env_flag(name: str) -> bool:
    return os.environ.get(name, "").strip().lower() in ("1", "true", "yes", "on")


def _parse_port(argv: list[str]) -> int:
    for idx, arg in enumerate(argv):
        if arg == "--port" and idx + 1 < len(argv):
            return int(argv[idx + 1])
        if arg.startswith("--port="):
            return int(arg.split("=", 1)[1])
    return int(os.environ.get("PORT", "18090"))


def main() -> None:
    argv = sys.argv[1:]
    port = _parse_port(argv)
    if "--reset" in argv:
        trigger_reset(port)
        return

    STORE.buggy_race = ("--buggy-race" in argv) or _env_flag("WALLET_BUGGY_RACE")

    server = ReusableThreadingHTTPServer(("127.0.0.1", port), WalletHandler)

    def _shutdown(_signum, _frame) -> None:
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)

    try:
        server.serve_forever(poll_interval=0.1)
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
