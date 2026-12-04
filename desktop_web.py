"""Windows launcher for the local Court Monitor web application."""
from __future__ import annotations

import argparse
from contextlib import contextmanager, ExitStack
import ctypes
import io
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time
from urllib.parse import parse_qs, urlsplit
from urllib.request import build_opener, ProxyHandler, Request
import webbrowser

from PIL import Image, ImageDraw, ImageFont

from desktop_runtime import SingleInstance, Startup, VERSION, WindowsVault, data_directory
from server.store import Store

PORT = 17861
ASSETS = Path(getattr(sys, "_MEIPASS", Path(__file__).resolve().parent))
TITLE = "사건 일정 관리 PC"
LOCAL = build_opener(ProxyHandler({}))


def notify(message):
    ctypes.windll.user32.MessageBoxW(None, message, TITLE, 0x10)


def get_local(address, route, *, headers=None, payload=None):
    body = json.dumps(payload).encode() if payload is not None else None
    request = Request(address + route, data=body, headers=headers or {})
    if body is not None:
        request.add_header("Content-Type", "application/json")
    return LOCAL.open(request, timeout=4)


def backend_environment(folder, *, testing=False):
    env = {**os.environ, "DATABASE_PATH": str(folder / "cases.sqlite3"), "TZ": "Asia/Seoul",
           "COOKIE_SECURE": "false", "COURT_GOOGLE_BROKER_ENABLED": "false", "COURT_MONITOR_VERSION": VERSION,
           "COURT_OCR_LIBRARY": str(ASSETS / "runtime/onnxruntime.dll"),
           "COURT_OCR_MODEL": str(ASSETS / "runtime/common_old.onnx")}
    if testing:
        env.update(COURT_AUTO_UPDATE="false", HTTPS_PROXY="http://127.0.0.1:1", https_proxy="http://127.0.0.1:1",
                   HTTP_PROXY="http://127.0.0.1:1", http_proxy="http://127.0.0.1:1",
                   NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
    return env


def backup_legacy_database(folder):
    source = folder / "cases.sqlite3"
    backup = folder / "cases-before-web.sqlite3"
    if not source.is_file() or backup.exists():
        return
    temporary = backup.with_suffix(".tmp")
    try:
        with ExitStack() as stack:
            db = stack.enter_context(sqlite_connection(source))
            existing = db.execute("SELECT 1 FROM sqlite_master WHERE name='cases'").fetchone()
            migrated = db.execute("SELECT 1 FROM sqlite_master WHERE name='case_counterclaims'").fetchone()
            if not existing or migrated:
                return
            saved = stack.enter_context(sqlite_connection(temporary))
            db.backup(saved)
        temporary.replace(backup)
    finally:
        temporary.unlink(missing_ok=True)


@contextmanager
def sqlite_connection(path):
    db = sqlite3.connect(path)
    try:
        yield db
    finally:
        db.close()


@contextmanager
def backend(folder, port=PORT, *, testing=False):
    folder.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="court-monitor-pc-") as name:
        runtime = Path(name)
        log = folder / "windows-launcher.log"
        if log.exists() and log.stat().st_size > 128_000:
            log.replace(folder / "windows-launcher.log.1")
        with log.open("ab") as output:
            process = subprocess.Popen(
                [str(ASSETS / "runtime/court-monitor-windows.exe"), "--serve", str(runtime), str(port)],
                cwd=ASSETS, env=backend_environment(folder, testing=testing), stdin=subprocess.PIPE,
                stdout=output, stderr=output, creationflags=subprocess.CREATE_NO_WINDOW,
            )
            try:
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline and process.poll() is None:
                    if (runtime / "ready").exists():
                        address = "http://" + (runtime / "address").read_text("ascii").strip()
                        with get_local(address, "/health") as response:
                            health = json.load(response)
                        if health.get("platform") == "windows" and health.get("version") == VERSION:
                            yield address
                            return
                    time.sleep(0.1)
                raise RuntimeError(f"Windows 앱을 시작하지 못했습니다. 포트 {port} 또는 로그 파일을 확인하세요.\n{log}")
            finally:
                process.stdin.close()
                try:
                    process.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def open_dashboard(address):
    with get_local(address, "/health") as response:
        if json.load(response).get("platform") != "windows":
            raise RuntimeError("Windows 앱의 로컬 화면에 연결하지 못했습니다.")
    if not webbrowser.open(address + "/login"):
        notify(f"브라우저에서 다음 주소를 여세요.\n{address}/login")


def run_tray(address, startup):
    import pystray

    cleanup = Startup()
    with sqlite_connection(data_directory() / "cases.sqlite3") as db:
        row = db.execute("SELECT value FROM meta WHERE key='desktop_preferences'").fetchone()
        preferences = json.loads(row[0]) if row else {}
    if not (startup and preferences.get("background")):
        open_dashboard(address)

    def show():
        try:
            open_dashboard(address)
        except (OSError, RuntimeError) as exc:
            notify(str(exc))

    def toggle_startup():
        try:
            cleanup.set(not cleanup.enabled())
        except OSError as exc:
            notify(str(exc))

    icon = Image.open(ASSETS / "court-monitor-icon.png").convert("RGBA")
    tray = pystray.Icon("court-monitor-pc", icon, TITLE, pystray.Menu(
        pystray.MenuItem("사건 관리 열기", show, default=True),
        pystray.MenuItem("Windows 로그인 시 실행", toggle_startup, checked=lambda _: cleanup.enabled()),
        pystray.MenuItem("완전히 종료", lambda running, _: running.stop()),
    ))
    tray.run()


def self_test(report):
    try:
        with tempfile.TemporaryDirectory() as name:
            folder = Path(name)
            store = Store(folder / "cases.sqlite3")
            case_id = store.add_case("가상법원", "2026가단1", "가상당사자")
            store.set_active(case_id, False)
            vault = WindowsVault(store)
            vault.set("google_tokens", {"token": "legacy-fixture"})
            store.set_meta("google_mode", "oauth")
            store.set_meta("google_calendar", {"id": "fixture-calendar", "summary": "가상 캘린더"})
            backup_legacy_database(folder)
            assert (folder / "cases-before-web.sqlite3").is_file()
            with backend(folder, 0, testing=True) as address:
                headers = {"Origin": address}
                with get_local(address, "/api/setup", headers=headers,
                               payload={"password": "test-password", "lawyer_name": "가상변호사"}) as response:
                    headers["Cookie"] = response.headers["Set-Cookie"].split(";", 1)[0]
                with get_local(address, "/api/bootstrap", headers=headers) as response:
                    bootstrap = json.load(response)
                assert bootstrap["workspace_calendar"] and bootstrap["case_workspace"] and bootstrap["ecourt_import"]
                assert bootstrap["google"]["connected"] and bootstrap["google"]["shared_available"]
                assert bootstrap["google"]["calendar_id"] == "fixture-calendar"
                headers["X-CSRF-Token"] = bootstrap["csrf_token"]
                with get_local(address, "/", headers=headers) as response:
                    assert b'id="workspace-calendar"' in response.read()
                with get_local(address, "/api/cases", headers=headers) as response:
                    assert json.load(response)["cases"][0]["id"] == case_id
                callback = address + "/oauth/google/callback"
                vault.set("google_client", {"client_id": "fixture.apps.googleusercontent.com",
                    "client_secret": "fixture-only", "redirect_uris": [callback]})
                with get_local(address, "/api/google/start", headers=headers,
                               payload={"method": "direct", "redirect_uri": callback}) as response:
                    google = urlsplit(json.load(response)["url"])
                assert google.hostname == "accounts.google.com"
                assert parse_qs(google.query)["redirect_uri"] == [callback]
                with get_local(address, "/api/update", headers=headers) as response:
                    assert json.load(response)["status"] == "disabled"
            assert WindowsVault(store).get("google_tokens") == {"token": "legacy-fixture"}
            image = Image.new("RGB", (180, 70), "white")
            font = ImageFont.truetype(str(Path(os.environ["WINDIR"]) / "Fonts" / "arial.ttf"), 42)
            ImageDraw.Draw(image).text((10, 8), "123456", fill="black", font=font)
            png = folder / "captcha-fixture.png"
            with io.BytesIO() as buffer:
                image.save(buffer, "PNG")
                png.write_bytes(buffer.getvalue())
            ocr = subprocess.run([str(ASSETS / "runtime/court-monitor-windows.exe"), "--ocr-smoke", str(png)],
                cwd=ASSETS, env=backend_environment(folder, testing=True), capture_output=True,
                creationflags=subprocess.CREATE_NO_WINDOW, text=True, timeout=25, check=True)
            digits = ocr.stdout.strip()
            assert len(digits) == 6 and digits.isascii() and digits.isdigit()
            outcome = {"ok": True, "version": VERSION, "sqlite": True, "windows_encryption": True,
                       "ocr_digits": len(digits), "web_workflow": True}
    except Exception as exc:
        outcome = {"ok": False, "error": repr(exc)}
    report = Path(report)
    report.parent.mkdir(parents=True, exist_ok=True)
    report.write_text(json.dumps(outcome), encoding="utf-8")
    return 0 if outcome["ok"] else 1


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--startup", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.self_test:
        return self_test(args.report or Path(tempfile.gettempdir()) / "court-monitor-pc-check.json")
    folder = data_directory()
    instance = SingleInstance(folder)
    try:
        if instance.already_running:
            if not args.startup:
                open_dashboard(f"http://127.0.0.1:{PORT}")
            return 0
        backup_legacy_database(folder)
        with backend(folder) as address:
            run_tray(address, args.startup)
        return 0
    except (OSError, RuntimeError, sqlite3.Error) as exc:
        notify(str(exc))
        return 1
    finally:
        instance.close()


if __name__ == "__main__":
    sys.exit(main())
