"""Exercise the Rust listener, legacy session, and application rollback."""
import json
import os
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest

import requests

from server.store import Store
from server.auth import Auth
from server.config import Settings
from server.google_oauth import Vault


ROOT = Path(__file__).resolve().parents[1]
BINARY = os.environ.get("COURT_MONITOR_NAS_BINARY")


@unittest.skipUnless(BINARY, "requires a built NAS server")
class NativeNasTests(unittest.TestCase):
    def test_legacy_command_session_pending_update_and_rollback(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            data = fixture / "data"
            data.mkdir()
            database = data / "cases.sqlite3"
            mounted = fixture / "mounted"
            mounted.symlink_to(data, target_is_directory=True)
            unavailable = fixture / "unavailable"
            (unavailable / database.name).mkdir(parents=True)
            store = Store(database)
            key = store.add_case("가상법원", "2024구합1", "가상당사자")
            store.set_active(key, False)
            legacy_auth = Auth(store, Settings(database=database, password="fixture-password"))
            legacy_session = legacy_auth.new_session()
            store.set_meta("google_mode", "oauth")
            store.set_meta("google_calendar", {"id": "fixture-calendar", "summary": "기존 캘린더"})
            vault = Vault(store)
            with socket.socket() as socket_probe:
                socket_probe.bind(("127.0.0.1", 0))
                port = socket_probe.getsockname()[1]
            base = f"http://127.0.0.1:{port}"
            runtime = "a" * 64
            environment = {
                **os.environ,
                "COURT_MONITOR_VERSION": "1.0.1", "COURT_MONITOR_RUNTIME": runtime,
                "COURT_AUTO_UPDATE": "false", "DATABASE_PATH": str(mounted / database.name),
                "COURT_GOOGLE_BROKER_ENABLED": "true",
                "TOKIO_WORKER_THREADS": "1",
                "HTTPS_PROXY": "http://127.0.0.1:1", "https_proxy": "http://127.0.0.1:1",
                "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1",
            }
            session = requests.Session()
            session.trust_env = False
            session.cookies.set("court_session", legacy_session, domain="127.0.0.1", path="/")

            def point_database_at(target):
                replacement = fixture / "replacement"
                replacement.symlink_to(target, target_is_directory=True)
                replacement.replace(mounted)

            def wait_health(expected_status):
                for _ in range(25):
                    response = session.get(base + "/health", timeout=1)
                    if response.status_code == expected_status:
                        return response.json()
                    time.sleep(0.25)
                self.fail(f"Expected /health {expected_status}, received {response.status_code}")

            def start(expected_version, create=None):
                binary = str(Path(BINARY).resolve())
                with tempfile.TemporaryFile(mode="w+") as logs:
                    server = subprocess.Popen([binary, "python", "-m", "uvicorn",
                        "server.app:create_app", "--factory", "--host", "127.0.0.1",
                        "--port", str(port), "--workers", "1", "--no-access-log"],
                        cwd=ROOT, env=environment, stdout=logs, stderr=logs)
                    try:
                        for _ in range(80):
                            if server.poll() is not None:
                                break
                            try:
                                result = session.get(base + "/health", timeout=0.5)
                                if result.ok and result.json()["version"] == expected_version:
                                    break
                            except requests.RequestException:
                                pass
                            time.sleep(0.15)
                        else:
                            self.fail(f"Version {expected_version} did not start")
                        self.assertIsNone(server.poll())
                        self.assertEqual(session.get(base + "/health", timeout=2).json()["version"], expected_version)
                        self.assertEqual(session.get(base + "/static/update.js", timeout=2).status_code, 200)
                        if create:
                            create()
                        response = session.get(base + "/api/cases", timeout=2)
                        self.assertEqual(response.status_code, 200)
                        self.assertEqual(response.json()["cases"][0]["case_category"], "행정")
                    except Exception:
                        logs.seek(0)
                        print(logs.read())
                        raise
                    finally:
                        server.terminate()
                        try:
                            server.wait(timeout=25)
                        except subprocess.TimeoutExpired:
                            server.kill()
                            server.wait()

            def login():
                home = requests.get(base + "/", allow_redirects=False, timeout=2)
                self.assertEqual(home.status_code, 200)
                self.assertIn("<title>사건 일정 관리</title>", home.text)
                policy = requests.get(base + "/privacy", allow_redirects=False, timeout=2)
                self.assertEqual(policy.status_code, 200)
                self.assertIn("calendar.app.created", policy.text)
                dashboard = session.get(base + "/", timeout=2).text
                self.assertIn('id="dashboard-tabs"', dashboard)
                self.assertIn('<dialog id="changelog"', dashboard)
                self.assertEqual(requests.get(base + "/api/update", timeout=2).status_code, 401)
                self.assertEqual(requests.get(base + "/api/diagnostics", timeout=2).status_code, 401)
                self.assertEqual(requests.get(base + "/api/workspace/changes", timeout=2).status_code, 401)
                bootstrap = session.get(base + "/api/bootstrap", timeout=2).json()
                self.assertTrue(bootstrap["diagnostics_available"])
                self.assertTrue(bootstrap["compact_cases"])
                self.assertEqual(requests.get(base + "/api/poll", timeout=2).status_code, 401)
                status = session.get(base + "/api/poll", timeout=2).json()
                self.assertNotIn("cases", status)
                self.assertEqual(status["refresh_schedule"], bootstrap["refresh_schedule"])
                compact = session.get(base + "/api/cases?compact=true", timeout=2).json()["cases"][0]
                self.assertNotIn("observed", compact)
                options = {"compact": "true", "known": compact["version"]}
                repeated = session.get(base + "/api/cases", params=options, timeout=2).json()["cases"]
                self.assertEqual(repeated, [{"id": key, "version": compact["version"]}])
                options["detail_id"] = key
                expanded = session.get(base + "/api/cases", params=options, timeout=2).json()["cases"][0]
                self.assertIn("observed", expanded)
                logs = session.get(base + "/api/logs", timeout=2).json()["logs"]
                since = logs[0]["id"] if logs else 0
                self.assertIsNone(session.get(base + "/api/logs", params={"since": since}, timeout=2).json()["logs"])
                self.assertEqual(bootstrap["csrf_token"], legacy_auth.csrf_token(legacy_session))
                self.assertEqual(bootstrap["google"]["calendar_id"], "fixture-calendar")
                representative_url = f"{base}/api/cases/{key}/representative"
                self.assertEqual(session.post(representative_url, json={"name":"가상대리인"},
                    timeout=2).status_code, 403)
                self.assertTrue(session.post(representative_url, json={"name":"가상대리인"},
                    headers={"X-CSRF-Token": bootstrap["csrf_token"]}, timeout=2).ok)
                self.assertEqual(session.get(base + "/api/cases", timeout=2).json()["cases"][0]["representative"],
                    "가상대리인")
                redirect_uri = base + "/oauth/google/callback"
                shared_callback = "https://court.imue.one/oauth/google/callback"
                vault.set("google_client", {"client_id": "fixture.apps.googleusercontent.com",
                    "client_secret": "fixture-only", "redirect_uris": [redirect_uri, shared_callback],
                    "auth_uri": "https://accounts.google.com/o/oauth2/v2/auth",
                    "token_uri": "https://oauth2.googleapis.com/token"})
                headers = {"X-CSRF-Token": bootstrap["csrf_token"], "Origin": base}
                self.assertTrue(bootstrap["ecourt_import"])
                ecourt_url = base + "/api/settings/ecourt-import"
                self.assertEqual(requests.post(ecourt_url + "/preview", data=b"invalid", timeout=2).status_code, 401)
                self.assertEqual(session.post(ecourt_url, data=b"invalid", timeout=2).status_code, 403)
                self.assertEqual(session.post(ecourt_url, headers=headers, data=b"invalid", timeout=2).status_code, 422)
                refresh_all_url = base + "/api/cases/refresh-all"
                self.assertEqual(requests.post(refresh_all_url, json={}, timeout=2).status_code, 401)
                self.assertEqual(session.post(refresh_all_url, json={}, timeout=2).status_code, 403)
                bulk = session.post(refresh_all_url, headers=headers, json={}, timeout=2)
                self.assertEqual(bulk.status_code, 200)
                self.assertEqual(bulk.json()["total"], 0)
                self.assertEqual(session.get(base + "/api/cases", timeout=2).json()["bulk_refresh"], bulk.json())
                self.assertTrue(bootstrap["case_workspace"])
                self.assertTrue(bootstrap["workspace_calendar"])
                self.assertEqual(bootstrap["release_notes"], [])
                policy_url = base + "/api/settings/refresh-schedule"
                self.assertEqual(bootstrap["refresh_schedule"], {"mode": "default"})
                self.assertEqual(session.post(policy_url, json={"mode": "default"}, timeout=2).status_code, 403)
                invalid_interval = session.post(policy_url, headers=headers, json={"mode": "sequential", "seconds": 0}, timeout=2)
                self.assertEqual(invalid_interval.status_code, 422)
                saved_interval = session.post(policy_url, headers=headers, json={"mode": "sequential", "seconds": 17}, timeout=2)
                self.assertEqual(saved_interval.json()["seconds"], 17)
                self.assertEqual(session.get(base + "/api/bootstrap", timeout=2).json()["refresh_schedule"]["seconds"], 17)
                invalid_policy = session.post(policy_url, headers=headers, json={"mode": "scheduled", "hours": [24]}, timeout=2)
                self.assertEqual(invalid_policy.status_code, 422)
                saved_policy = session.post(policy_url, headers=headers, json={"mode": "scheduled", "hours": [14, 7, 7, 0]}, timeout=2)
                self.assertEqual(saved_policy.json(), {"mode": "scheduled", "hours": [0, 7, 14]})
                self.assertEqual(session.get(base + "/api/cases", timeout=2).json()["refresh_schedule"], saved_policy.json())
                self.assertEqual(session.post(policy_url, headers=headers, json={"mode": "default"}, timeout=2).json(), {"mode": "default"})
                schedule_url = base + "/api/workspace/calendar"
                self.assertEqual(requests.get(schedule_url, params={"month": "2026-12"}, timeout=2).status_code, 401)
                self.assertEqual(session.get(schedule_url, params={"month": "2026-13"}, timeout=2).status_code, 422)
                self.assertEqual(session.get(schedule_url, params={"month": "2026-12"}, timeout=2).json()["items"], [])
                self.assertEqual(session.get(base + "/api/workspace", timeout=2).json()["gap_minutes"], 60)
                gap_url = base + "/api/settings/hearing-gap"
                self.assertEqual(session.post(gap_url, json={"minutes": 75}, timeout=2).status_code, 403)
                self.assertEqual(session.post(gap_url, headers=headers, json={"minutes": 241}, timeout=2).status_code, 422)
                self.assertEqual(session.post(gap_url, headers=headers, json={"minutes": 75}, timeout=2).json()["minutes"], 75)
                self.assertEqual(session.get(base + "/api/workspace", timeout=2).json()["gap_minutes"], 75)
                self.assertEqual(session.get(base + "/api/workspace/changes?kind=delivery", timeout=2).json()["items"], [])
                detail = session.get(f"{base}/api/cases/{key}/workspace", timeout=2).json()
                self.assertEqual(detail["chain"][0]["case"]["id"], key)
                self.assertEqual(detail["deadlines"], [])
                exact = session.get(base + "/api/cases", params={"case_id": key, "scope": "ongoing"}, timeout=2)
                self.assertEqual([row["id"] for row in exact.json()["cases"]], [key])
                lawyer_url = base + "/api/settings/lawyer"
                self.assertEqual(session.post(lawyer_url, json={"name":"가상변호사"},
                    timeout=2).status_code, 403)
                self.assertEqual(session.post(lawyer_url, headers=headers, json={"name":"  "},
                    timeout=2).status_code, 422)
                saved = session.post(lawyer_url, headers=headers, json={"name":" 가상변호사 "}, timeout=2)
                self.assertEqual(saved.json()["lawyer_name"], "가상변호사")
                self.assertEqual(session.get(base + "/api/bootstrap", timeout=2).json()["lawyer_name"], "가상변호사")
                self.assertEqual(session.get(base + "/api/cases", timeout=2).json()["cases"][0]["lawyer_name"],
                    "가상대리인")
                self.assertTrue(bootstrap["case_editing"])
                edit_url = f"{base}/api/cases/{key}/edit"
                edit = {"court":"새 법원", "case_number":" 2024구합22 ", "party":"박 가상", "representative":""}
                self.assertEqual(session.post(edit_url, json=edit, timeout=2).status_code, 403)
                self.assertEqual(session.post(edit_url, headers=headers, json={**edit, "case_number":"오류"}, timeout=2).status_code, 422)
                self.assertEqual(session.post(edit_url, headers=headers, json=edit, timeout=2).json(), {"changed":True})
                edited = session.get(base + "/api/cases", params={"case_id": key}, timeout=2).json()["cases"][0]
                self.assertEqual((edited["court"], edited["case_number"], edited["party"], edited["representative"], edited["active"]),
                                 ("새 법원", "2024구합22", "박가상", "", 0))
                self.assertEqual(session.post(edit_url, headers=headers, json=edit, timeout=2).json(), {"changed":False})
                connected = session.post(base + "/api/google/start", headers=headers,
                    json={"redirect_uri": redirect_uri}, timeout=3)
                self.assertEqual(connected.status_code, 200)
                query = parse_qs(urlsplit(connected.json()["url"]).query)
                self.assertEqual(query["code_challenge_method"], ["S256"])
                self.assertEqual(requests.get(redirect_uri, params={"state": query["state"][0]},
                    timeout=2).status_code, 401)
                callback = session.get(redirect_uri, params={"state":query["state"][0],"error":"access_denied"},
                    allow_redirects=False, timeout=2)
                self.assertEqual(callback.headers["Location"], "/?google=cancelled")
                broker = base + "/oauth/shared/start"
                claim = {"claim_hash": "a" * 64}
                self.assertEqual(requests.post(broker, json=claim, timeout=2).status_code, 404)
                broker_headers = {"Host": "court.imue.one"}
                started = requests.post(broker, headers=broker_headers, json=claim, timeout=2)
                self.assertEqual(started.status_code, 200)
                shared_query = parse_qs(urlsplit(started.json()["url"]).query)
                self.assertEqual(shared_query["redirect_uri"], [shared_callback])
                denied = requests.get(redirect_uri, headers=broker_headers,
                    params={"state": shared_query["state"][0], "error": "access_denied"}, timeout=2)
                self.assertEqual(denied.status_code, 200)
                self.assertEqual(denied.headers["Referrer-Policy"], "no-referrer")
                self.assertEqual(requests.post(base + "/api/google/shared/complete",
                    json={}, timeout=2).status_code, 401)
                unauthorized = session.post(base + "/api/update", json={"version": "1.0.2"}, timeout=2)
                self.assertEqual(unauthorized.status_code, 403)
                self.assertTrue(session.post(base + "/api/login", headers={"Origin": base},
                    json={"password": "fixture-password"}, timeout=10).ok)

                with sqlite3.connect(database) as connection:
                    for _ in range(30):
                        heartbeat = connection.execute(
                            "SELECT value FROM meta WHERE key='worker_heartbeat'"
                        ).fetchone()
                        if heartbeat:
                            break
                        time.sleep(0.1)
                    self.assertIsNotNone(heartbeat)
                    connection.execute("BEGIN IMMEDIATE")
                    time.sleep(2.3)
                    self.assertEqual(session.get(base + "/health", timeout=1).status_code, 200)
                    connection.rollback()

                point_database_at(unavailable)
                try:
                    self.assertEqual(wait_health(503)["status"], "database_unavailable")
                    self.assertEqual(session.get(base + "/static/update.js", timeout=1).status_code, 200)
                finally:
                    point_database_at(data)
                self.assertEqual(wait_health(200)["status"], "ok")

            def diagnostics_after_rollback():
                response = session.get(base + "/api/diagnostics", timeout=2)
                self.assertEqual(response.status_code, 200)
                self.assertEqual(response.headers["Cache-Control"], "no-store")
                log = response.json()["log"]
                self.assertIn("Starting app 1.0.1", log)
                self.assertIn("App 1.0.3 failed to start", log)
                self.assertNotIn(legacy_session, log)
                self.assertNotIn("fixture-only", log)

            def stage(version, *, broken=False):
                updates = data / "app-updates"
                source = updates / "releases" / version
                source.mkdir(parents=True)
                executable = source / "court-monitor-nas"
                if broken:
                    executable.write_text("invalid executable", encoding="utf-8")
                    executable.chmod(0o755)
                else:
                    shutil.copy2(BINARY, executable)
                    shutil.copytree(ROOT / "server" / "static", source / "server" / "static")
                (source / "release.json").write_text(json.dumps({
                    "version": version, "revision": "b" * 40, "created": "2026-01-01T00:00:00Z",
                    "runtime": runtime, "sha256": "c" * 64,
                }), encoding="utf-8")
                (updates / "pending").write_text(version, encoding="utf-8")

            start("1.0.1", login)
            stage("1.0.2")
            start("1.0.2")
            stage("1.0.3", broken=True)
            start("1.0.2", diagnostics_after_rollback)
            self.assertEqual((data / "app-updates" / "failed").read_text(), "1.0.3")
            self.assertFalse((data / "app-updates" / "pending").exists())
