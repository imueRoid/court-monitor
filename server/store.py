from contextlib import contextmanager
from dataclasses import asdict
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import sqlite3
import time
import uuid
from datetime import timedelta
from zoneinfo import ZoneInfo

from .case_identity import case_category
from .domain import (Hearing, calendar_hearings, confirmed_finality, event_payload, has_order, next_hearing,
                     next_regular_check, no_hearing_judgment_cancelled, normalize_observed,
                     regular_check_due, reserve_regular_checks, schedule)


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def searchable_text(court, number, party, snapshot):
    """Search displayed values, including summary/hearings, without field-name guesses."""
    def values(item):
        if isinstance(item, dict):
            return " ".join(values(value) for value in item.values())
        if isinstance(item, list):
            return " ".join(values(value) for value in item)
        return str(item) if item is not None else ""

    observed = json.loads(snapshot)
    text = " ".join((court, number, party, values(observed.get("summary", {})),
                     values(observed.get("hearings", [])), values(observed.get("progress", [])),
                     observed.get("case_category") or case_category(number), observed.get("party_role") or ""))
    return "".join(text.casefold().split())


class Store:
    def __init__(self, path):
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with self.db() as db:
            db.execute("PRAGMA journal_mode=WAL")
            db.executescript("""
                CREATE TABLE IF NOT EXISTS cases (
                    id TEXT PRIMARY KEY, court TEXT NOT NULL, case_number TEXT NOT NULL, party TEXT NOT NULL,
                    active INTEGER NOT NULL DEFAULT 1, state TEXT NOT NULL DEFAULT 'pending',
                    snapshot TEXT NOT NULL DEFAULT '{}', last_checked REAL, next_check REAL,
                    last_error TEXT NOT NULL DEFAULT '', failures INTEGER NOT NULL DEFAULT 0,
                    verdict_day TEXT NOT NULL DEFAULT '', verdict_count INTEGER NOT NULL DEFAULT 0,
                    verdict_count_day TEXT NOT NULL DEFAULT '', manual INTEGER NOT NULL DEFAULT 0,
                    lease_until REAL NOT NULL DEFAULT 0, lease_token TEXT NOT NULL DEFAULT '', created REAL NOT NULL,
                    UNIQUE(court, case_number, party));
                CREATE TABLE IF NOT EXISTS events (
                    id TEXT PRIMARY KEY, case_id TEXT NOT NULL REFERENCES cases(id), signature TEXT NOT NULL,
                    hearing TEXT NOT NULL, start_ts REAL NOT NULL, payload TEXT NOT NULL, payload_hash TEXT NOT NULL,
                    synced_hash TEXT NOT NULL DEFAULT '', synced_at REAL, next_sync REAL NOT NULL,
                    last_error TEXT NOT NULL DEFAULT '', failures INTEGER NOT NULL DEFAULT 0,
                    lease_until REAL NOT NULL DEFAULT 0, lease_token TEXT NOT NULL DEFAULT '',
                    UNIQUE(case_id, signature));
                CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS logs (id INTEGER PRIMARY KEY AUTOINCREMENT, case_id TEXT, at REAL NOT NULL,
                    level TEXT NOT NULL, message TEXT NOT NULL);
                CREATE INDEX IF NOT EXISTS cases_due ON cases(next_check);
                CREATE INDEX IF NOT EXISTS events_due ON events(next_sync);
            """)

        # Existing databases upgrade in place; pending jobs and snapshots remain intact.
        with self.db(True) as db:
            columns = {row["name"] for row in db.execute("PRAGMA table_info(cases)")}
            if "detail_refresh_at" not in columns:
                db.execute("ALTER TABLE cases ADD COLUMN detail_refresh_at REAL NOT NULL DEFAULT 0")

    @contextmanager
    def db(self, write=False):
        db = sqlite3.connect(self.path, timeout=15, isolation_level=None)
        db.row_factory = sqlite3.Row
        db.execute("PRAGMA foreign_keys=ON")
        try:
            if write:
                db.execute("BEGIN IMMEDIATE")
            yield db
            if write:
                db.commit()
        except Exception:
            if write:
                db.rollback()
            raise
        finally:
            db.close()

    def set_meta(self, key, value):
        with self.db(True) as db:
            db.execute("INSERT INTO meta VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (key, encode(value)))

    def get_meta(self, key, default=None):
        with self.db() as db:
            row = db.execute("SELECT value FROM meta WHERE key=?", (key,)).fetchone()
        return json.loads(row[0]) if row else default

    def set_calendar_target(self, target):
        previous = self.get_meta("calendar_target", "")
        if previous != target:
            with self.db(True) as db:
                db.execute("UPDATE events SET synced_hash='', next_sync=?, last_error=''", (time.time(),))
            self.set_meta("calendar_target", target)

    def add_case(self, court, number, party, now=None):
        now = time.time() if now is None else now
        with self.db(True) as db:
            row = db.execute("SELECT id FROM cases WHERE court=? AND case_number=? AND party=?", (court, number, party)).fetchone()
            if row:
                return row[0]
            key = uuid.uuid4().hex
            db.execute("INSERT INTO cases(id,court,case_number,party,next_check,created) VALUES (?,?,?,?,?,?)", (key, court, number, party, now, now))
            return key

    def _case_records(self, db, where="", params=(), paging="", order_by="c.created DESC,c.id DESC"):
        rows = db.execute("""SELECT c.*,
            COALESCE(e.pending,0) AS calendar_pending, COALESCE(e.error,'') AS calendar_error
            FROM cases c LEFT JOIN (
                SELECT case_id, SUM(payload_hash != synced_hash) AS pending, MAX(last_error) AS error
                FROM events GROUP BY case_id
            ) e ON e.case_id=c.id """ + where + " ORDER BY " + order_by + " " + paging, params).fetchall()
        output = []
        for row in rows:
            record = {k: row[k] for k in ("id", "court", "case_number", "party", "active", "state", "last_checked", "next_check", "last_error", "verdict_day", "verdict_count", "calendar_pending", "calendar_error")}
            record["observed"] = normalize_observed(json.loads(row["snapshot"]))
            record["case_category"] = record["observed"].get("case_category") or case_category(row["case_number"])
            record["party_role"] = record["observed"].get("party_role", "")
            record["refresh_pending"] = bool(row["manual"] or row["lease_until"] > time.time())
            output.append(record)
        return output

    def list_cases(self):
        with self.db() as db:
            return self._case_records(db)

    def case_page(self, query="", page=1, page_size=10, *, now=None, timezone_name="Asia/Seoul", scope="all"):
        now = datetime.now(timezone.utc) if now is None else now

        def upcoming_key(snapshot):
            upcoming = next_hearing(json.loads(snapshot), now, timezone_name)
            # An undetermined time precedes timed hearings on the same date.
            return f"{upcoming.day}T{upcoming.clock or '00:00'}" if upcoming else None

        def case_finished(snapshot):
            return has_order(json.loads(snapshot).get("summary", {}))

        terms = ["".join(term.casefold().split()) for term in query.split()]
        filters = ["instr(searchable_text(c.court,c.case_number,c.party,c.snapshot),?)>0"] * len(terms)
        if scope != "all":
            filters.append({"ongoing": "NOT case_finished(c.snapshot)", "finished": "case_finished(c.snapshot)"}[scope])
        where = "WHERE " + " AND ".join(filters) if filters else ""
        with self.db() as db:
            db.execute("BEGIN")  # Counts and rows belong to the same database snapshot.
            db.create_function("searchable_text", 4, searchable_text, deterministic=True)
            db.create_function("upcoming_key", 1, upcoming_key, deterministic=True)
            db.create_function("case_finished", 1, case_finished, deterministic=True)
            total = db.execute("SELECT COUNT(*) FROM cases c " + where, terms).fetchone()[0]
            pages = max(1, (total + page_size - 1) // page_size)
            page = min(max(1, page), pages)
            records = self._case_records(db, where, (*terms, page_size, (page - 1) * page_size), "LIMIT ? OFFSET ?",
                                         "upcoming_key(c.snapshot) ASC NULLS LAST,c.created DESC,c.id DESC")
            counts = db.execute("""SELECT COUNT(*) AS total,
                COALESCE(SUM(finished),0) AS finished,
                COALESCE(SUM(active=1 AND NOT finished),0) AS monitoring,
                COALESCE(SUM(active=1 AND NOT finished AND state='awaiting_order'),0) AS waiting
                FROM (SELECT active,state,case_finished(snapshot) AS finished FROM cases)""").fetchone()
            metrics = dict(counts)
            finished = metrics.pop("finished")
            metrics["ongoing"] = metrics["total"] - finished
            scope_total = {"all": metrics["total"], "ongoing": metrics["ongoing"], "finished": finished}[scope]
            metrics["pending"] = db.execute("SELECT COUNT(*) FROM events WHERE payload_hash!=synced_hash").fetchone()[0]
        return {"cases": records, "total": total, "page": page, "page_size": page_size,
                "pages": pages, "scope_total": scope_total, "metrics": metrics}

    def request_refresh(self, key, now=None):
        with self.db(True) as db:
            count = db.execute("UPDATE cases SET manual=1,next_check=? WHERE id=?", (time.time() if now is None else now, key)).rowcount
        return bool(count)

    def request_detail_refresh(self, key, now=None):
        now = time.time() if now is None else now
        with self.db(True) as db:
            row = db.execute("SELECT * FROM cases WHERE id=?", (key,)).fetchone()
            if row is None:
                return None
            observed = json.loads(row["snapshot"])
            if has_order(observed.get("summary", {})):
                return {"queued": False, "reason": "order"}
            if row["manual"] or row["lease_until"] > now:
                return {"queued": True, "reason": "pending"}
            if row["last_checked"] is not None and now - row["last_checked"] < 60 and "progress" in observed:
                return {"queued": False, "reason": "fresh"}
            if row["detail_refresh_at"] and now - row["detail_refresh_at"] < 60:
                return {"queued": False, "reason": "cooldown"}
            db.execute("UPDATE cases SET manual=1,next_check=?,detail_refresh_at=? WHERE id=?", (now, now, key))
            return {"queued": True, "reason": "requested"}

    def delete_cases(self, keys):
        keys = list(dict.fromkeys(keys))
        deleted = 0
        with self.db(True) as db:
            for start in range(0, len(keys), 500):
                batch = keys[start:start + 500]
                placeholders = ",".join("?" for _ in batch)
                db.execute(f"DELETE FROM events WHERE case_id IN ({placeholders})", batch)
                db.execute(f"DELETE FROM logs WHERE case_id IN ({placeholders})", batch)
                deleted += db.execute(f"DELETE FROM cases WHERE id IN ({placeholders})", batch).rowcount
        return deleted

    def set_active(self, key, active, now=None):
        with self.db(True) as db:
            count = db.execute("UPDATE cases SET active=?,next_check=CASE WHEN ? THEN ? ELSE next_check END WHERE id=?",
                               (int(active), int(active), time.time() if now is None else now, key)).rowcount
        return bool(count)

    def resume_no_hearing_cancelled_cases(self, settings, now=None):
        now = time.time() if now is None else now
        moment = datetime.fromtimestamp(now, timezone.utc)
        with self.db(True) as db:
            rows = db.execute("SELECT * FROM cases WHERE state IN ('done', 'awaiting_order')").fetchall()
            for row in rows:
                observed = normalize_observed(json.loads(row["snapshot"]))
                if not observed["cancelled_verdict_days"] and not no_hearing_judgment_cancelled(
                        observed["summary"].get("판결 주문")):
                    continue
                plan = schedule(settings, moment, observed, {"verdict_day": row["verdict_day"]})
                if plan["state"] == "done" or (
                        plan["state"] == row["state"] and plan["verdict_day"] == row["verdict_day"]):
                    continue
                due = (now if plan["state"] == "monitoring" else plan["next_check"]) if row["active"] else None
                db.execute("""UPDATE cases SET state=?,snapshot=?,next_check=?,verdict_day=?,
                    verdict_count=?,verdict_count_day=? WHERE id=?""",
                    (plan["state"], encode(observed), due, plan["verdict_day"],
                     plan["verdict_count"], plan["verdict_count_day"], row["id"]))

    def initialize_regular_polling(self, now=None):
        now = time.time() if now is None else now
        regular = next_regular_check(datetime.fromtimestamp(now, timezone.utc)).timestamp()
        with self.db(True) as db:
            if db.execute("SELECT 1 FROM meta WHERE key='regular_case_polling_initialized'").fetchone():
                return
            rows = db.execute("SELECT id,snapshot FROM cases WHERE active=1 AND state='done' AND next_check IS NULL")
            ids = [(now, row["id"]) for row in rows
                   if not confirmed_finality(json.loads(row["snapshot"]).get("summary", {}))]
            db.executemany("UPDATE cases SET next_check=? WHERE id=?", ids)
            db.execute("UPDATE cases SET next_check=? WHERE active=1 AND state!='done' AND next_check>?", (regular, regular))
            db.execute("INSERT INTO meta(key,value) VALUES ('regular_case_polling_initialized','true')")

    def claim_case(self, now, settings=None):
        with self.db(True) as db:
            rows = db.execute("SELECT * FROM cases WHERE (active=1 OR manual=1) AND next_check IS NOT NULL AND next_check<=? AND lease_until<=? ORDER BY next_check", (now, now)).fetchall()
            for row in rows:
                if (settings and row["state"] == "awaiting_order" and not row["manual"]
                        and not regular_check_due(row["next_check"])):
                    local = datetime.fromtimestamp(now, ZoneInfo(settings.timezone))
                    start = local.replace(hour=settings.watch_start_hour, minute=0, second=0, microsecond=0)
                    capped = row["verdict_count_day"] == local.date().isoformat() and row["verdict_count"] >= settings.verdict_checks_per_day
                    if local.hour < settings.watch_start_hour or local.hour >= settings.watch_end_hour or capped:
                        due = start if local < start and not capped else start + timedelta(days=1)
                        due = min(due, next_regular_check(local))
                        db.execute("UPDATE cases SET next_check=? WHERE id=?", (due.timestamp(), row["id"]))
                        continue
                token = uuid.uuid4().hex
                db.execute("UPDATE cases SET lease_until=?,lease_token=?,manual=0 WHERE id=?", (now + 600, token, row["id"]))
                return {**dict(row), "lease_token": token}
            return None

    def complete(self, key, token, observed, settings, now):
        with self.db(True) as db:
            row = db.execute("SELECT * FROM cases WHERE id=? AND lease_token=?", (key, token)).fetchone()
            if not row:
                return False
            moment = datetime.fromtimestamp(now, timezone.utc)
            previous = normalize_observed(json.loads(row["snapshot"]))
            observed = normalize_observed({
                **observed,
                "cancelled_verdict_days": [
                    *previous["cancelled_verdict_days"], *observed.get("cancelled_verdict_days", [])],
                "no_hearing_cancelled_through": max(
                    previous.get("no_hearing_cancelled_through", ""),
                    observed.get("no_hearing_cancelled_through", "")),
            })
            previous_summary = previous.get("summary", {})
            summary = observed["summary"]
            if (confirmed_finality(previous_summary) and not confirmed_finality(summary)
                    and has_order(summary) and summary.get("선고일자") == previous_summary.get("선고일자")):
                summary["확정 여부"] = previous_summary["확정 여부"]
            plan = schedule(settings, moment, observed, dict(row))
            due = now if row["manual"] else plan["next_check"]
            db.execute("""UPDATE cases SET state=?,snapshot=?,last_checked=?,next_check=?,last_error='',failures=0,
                verdict_day=?,verdict_count=?,verdict_count_day=?,lease_until=0,lease_token='' WHERE id=?""",
                (plan["state"], encode(observed), now, due, plan["verdict_day"], plan["verdict_count"], plan["verdict_count_day"], key))
            signatures = {Hearing(**h).signature for h in observed["hearings"]}
            for hearing in calendar_hearings(observed, moment, settings.timezone):
                self._observe_event(db, dict(row), hearing, observed["summary"], settings.timezone, now,
                                    signatures, not observed.get("warnings"))
            self._mark_cancelled_verdicts(db, key, observed["cancelled_verdict_days"], now)
            self._log(db, key, now, "info", "사건정보 조회 완료" + (" · 주문 확인" if plan["state"] == "done" else ""))
            return True

    def _mark_cancelled_verdicts(self, db, key, days, now):
        if not days:
            return
        for event in db.execute("SELECT * FROM events WHERE case_id=?", (key,)).fetchall():
            hearing = json.loads(event["hearing"])
            if hearing["kind"] != "선고" or hearing["day"] not in days:
                continue
            payload = json.loads(event["payload"])
            title = payload["summary"]
            if title.startswith("[취소·변경]"):
                continue
            payload["summary"] = "[취소·변경] " + title
            payload["description"] += "<br><br>기일 취소·변경 또는 이후 공판·변론 재개가 확인되어 기존 선고기일을 제외했습니다."
            encoded = encode(payload)
            db.execute("UPDATE events SET payload=?,payload_hash=?,next_sync=?,last_error='',failures=0 WHERE id=?",
                       (encoded, hashlib.sha256(encoded.encode()).hexdigest(), now, event["id"]))

    def _observe_event(self, db, case, hearing, summary, timezone_name, now, signatures, allow_move):
        existing = db.execute("SELECT * FROM events WHERE case_id=? AND signature=?", (case["id"], hearing.signature)).fetchone()
        if not existing and allow_move and hearing.moment(timezone_name).timestamp() > now:
            # 새 응답에서도 유효한 다른 기일을 덮어쓰지 않는다.
            candidates = db.execute("SELECT * FROM events WHERE case_id=? AND start_ts>? ORDER BY start_ts", (case["id"], now)).fetchall()
            existing = next((e for e in candidates if e["signature"] not in signatures), None)
        if existing:
            previous = Hearing(**json.loads(existing["hearing"]))
            if previous.day == hearing.day:
                hearing.clock = hearing.clock or previous.clock
                hearing.location = hearing.location or previous.location
        payload = event_payload(case, hearing, summary, timezone_name)
        encoded = encode(payload)
        digest = hashlib.sha256(encoded.encode()).hexdigest()
        if existing:
            if existing["payload_hash"] != digest or existing["signature"] != hearing.signature:
                db.execute("UPDATE events SET signature=?,hearing=?,start_ts=?,payload=?,payload_hash=?,next_sync=?,last_error='',failures=0 WHERE id=?",
                           (hearing.signature, encode(asdict(hearing)), hearing.moment(timezone_name).timestamp(), encoded, digest, now, existing["id"]))
        else:
            db.execute("INSERT INTO events(id,case_id,signature,hearing,start_ts,payload,payload_hash,next_sync) VALUES (?,?,?,?,?,?,?,?)",
                       (uuid.uuid4().hex, case["id"], hearing.signature, encode(asdict(hearing)), hearing.moment(timezone_name).timestamp(), encoded, digest, now))

    def fail_case(self, key, token, message, now, settings=None):
        with self.db(True) as db:
            row = db.execute("SELECT * FROM cases WHERE id=? AND lease_token=?", (key, token)).fetchone()
            if not row:
                return
            failures = row["failures"] + 1
            due = now if row["manual"] else now + min(21600, 900 * 2 ** min(failures - 1, 6))
            count, count_day = row["verdict_count"], row["verdict_count_day"]
            local = datetime.fromtimestamp(now, ZoneInfo(settings.timezone if settings else "Asia/Seoul"))
            regular = next_regular_check(local).timestamp()
            if settings and row["state"] == "awaiting_order":
                today = local.date().isoformat()
                count = (count if count_day == today else 0) + 1
                count_day = today
                due_local = datetime.fromtimestamp(due, local.tzinfo)
                if not row["manual"] and (reserve_regular_checks(local, count, settings.verdict_checks_per_day)
                        or due_local.hour >= settings.watch_end_hour or due_local.date() > local.date()):
                    due = regular
            due = min(due, regular)
            if not row["manual"] and row["state"] == "done" and confirmed_finality(json.loads(row["snapshot"]).get("summary", {})):
                due = None
            db.execute("UPDATE cases SET last_error=?,failures=?,next_check=?,verdict_count=?,verdict_count_day=?,lease_until=0,lease_token='' WHERE id=?",
                       (message[:1000], failures, due, count, count_day, key))
            self._log(db, key, now, "error", message[:1000])

    def claim_event(self, now):
        with self.db(True) as db:
            row = db.execute("SELECT * FROM events WHERE payload_hash!=synced_hash AND next_sync<=? AND lease_until<=? ORDER BY next_sync LIMIT 1", (now, now)).fetchone()
            if not row:
                return None
            token = uuid.uuid4().hex
            db.execute("UPDATE events SET lease_token=?,lease_until=? WHERE id=?", (token, now + 180, row["id"]))
            return {**dict(row), "lease_token": token}

    def event_synced(self, event, now):
        with self.db(True) as db:
            db.execute("UPDATE events SET synced_hash=?,synced_at=?,last_error='',failures=0,lease_until=0,lease_token='' WHERE id=? AND lease_token=?",
                       (event["payload_hash"], now, event["id"], event["lease_token"]))

    def event_failed(self, event, message, now, retry_after=0):
        delay = max(retry_after, min(3600, 300 * 2 ** min(event["failures"], 5)))
        with self.db(True) as db:
            updated = db.execute("UPDATE events SET last_error=?,failures=failures+1,next_sync=?,lease_until=0,lease_token='' WHERE id=? AND lease_token=?",
                                 (message[:1000], now + delay, event["id"], event["lease_token"])).rowcount
            if updated:
                self._log(db, event["case_id"], now, "error", "캘린더 동기화 실패: " + message[:800])

    @staticmethod
    def _log(db, case_id, now, level, message):
        db.execute("INSERT INTO logs(case_id,at,level,message) VALUES (?,?,?,?)", (case_id, now, level, message))
        db.execute("DELETE FROM logs WHERE id<=(SELECT COALESCE(MAX(id),0)-5000 FROM logs)")

    def logs(self):
        with self.db() as db:
            return [dict(r) for r in db.execute("SELECT * FROM logs ORDER BY id DESC LIMIT 100")]

    def case_events(self, key):
        with self.db() as db:
            return [dict(r) for r in db.execute("SELECT id,signature,payload,synced_at,last_error FROM events WHERE case_id=? ORDER BY start_ts DESC", (key,))]
