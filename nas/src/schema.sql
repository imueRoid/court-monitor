CREATE TABLE IF NOT EXISTS cases (
    id TEXT PRIMARY KEY, court TEXT NOT NULL, case_number TEXT NOT NULL, party TEXT NOT NULL,
    active INTEGER NOT NULL DEFAULT 1, state TEXT NOT NULL DEFAULT 'pending',
    snapshot TEXT NOT NULL DEFAULT '{}', last_checked REAL, last_attempt REAL, next_check REAL,
    last_error TEXT NOT NULL DEFAULT '', failures INTEGER NOT NULL DEFAULT 0,
    verdict_day TEXT NOT NULL DEFAULT '', verdict_count INTEGER NOT NULL DEFAULT 0,
    verdict_count_day TEXT NOT NULL DEFAULT '', manual INTEGER NOT NULL DEFAULT 0,
    lease_until REAL NOT NULL DEFAULT 0, lease_token TEXT NOT NULL DEFAULT '', created REAL NOT NULL,
    representative TEXT NOT NULL DEFAULT '', higher_case_origin TEXT NOT NULL DEFAULT '',
    UNIQUE(court, case_number, party));
CREATE TABLE IF NOT EXISTS events (
    id TEXT PRIMARY KEY, case_id TEXT NOT NULL REFERENCES cases(id), signature TEXT NOT NULL,
    hearing TEXT NOT NULL, start_ts REAL NOT NULL, payload TEXT NOT NULL, payload_hash TEXT NOT NULL,
    synced_hash TEXT NOT NULL DEFAULT '', synced_at REAL, next_sync REAL NOT NULL,
    last_error TEXT NOT NULL DEFAULT '', failures INTEGER NOT NULL DEFAULT 0,
    lease_until REAL NOT NULL DEFAULT 0, lease_token TEXT NOT NULL DEFAULT '', reminder_source TEXT NOT NULL DEFAULT '',
    held INTEGER NOT NULL DEFAULT 0, delete_calendar TEXT NOT NULL DEFAULT '',
    UNIQUE(case_id, signature));
CREATE TABLE IF NOT EXISTS case_edit_history (
    case_id TEXT NOT NULL REFERENCES cases(id) ON DELETE CASCADE,
    edited_at REAL NOT NULL, court TEXT NOT NULL, case_number TEXT NOT NULL,
    party TEXT NOT NULL, representative TEXT NOT NULL, snapshot TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS case_edit_history_date ON case_edit_history(case_id, edited_at);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS logs (id INTEGER PRIMARY KEY AUTOINCREMENT, case_id TEXT, at REAL NOT NULL,
    level TEXT NOT NULL, message TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS case_changes (
    id INTEGER PRIMARY KEY AUTOINCREMENT, case_id TEXT NOT NULL REFERENCES cases(id) ON DELETE CASCADE,
    detected_at REAL NOT NULL, kind TEXT NOT NULL, before_text TEXT NOT NULL, after_text TEXT NOT NULL,
    source_key TEXT, UNIQUE(case_id, kind, source_key));
CREATE TABLE IF NOT EXISTS case_links (
    parent_id TEXT NOT NULL REFERENCES cases(id) ON DELETE CASCADE,
    child_id TEXT NOT NULL REFERENCES cases(id) ON DELETE CASCADE,
    PRIMARY KEY(parent_id, child_id), CHECK(parent_id != child_id));
CREATE INDEX IF NOT EXISTS case_links_child ON case_links(child_id);
CREATE VIEW IF NOT EXISTS lower_instance_cases AS
    SELECT c.id FROM cases c
    WHERE EXISTS (
        SELECT 1 FROM case_links link JOIN cases child ON child.id=link.child_id
        WHERE link.parent_id=c.id AND NOT case_is_mediation(child.case_number)
    ) OR json_array_length(CASE WHEN json_valid(c.snapshot) THEN c.snapshot ELSE '{}' END, '$.higher_cases')>0;
CREATE TABLE IF NOT EXISTS case_counterclaims (
    case_id TEXT NOT NULL REFERENCES cases(id) ON DELETE CASCADE,
    court TEXT NOT NULL, main_number TEXT NOT NULL, counterclaim_number TEXT NOT NULL,
    PRIMARY KEY(case_id, court, main_number, counterclaim_number));
CREATE TABLE IF NOT EXISTS case_bulk_refresh (
    case_id TEXT PRIMARY KEY REFERENCES cases(id) ON DELETE CASCADE,
    outcome TEXT NOT NULL DEFAULT 'pending'
      CHECK(outcome IN ('pending','checked','partial','failed','skipped')));
CREATE INDEX IF NOT EXISTS case_bulk_refresh_pending ON case_bulk_refresh(case_id) WHERE outcome='pending';
CREATE INDEX IF NOT EXISTS cases_due ON cases(next_check);
CREATE INDEX IF NOT EXISTS events_due ON events(next_sync);
CREATE TABLE IF NOT EXISTS sessions (token_hash TEXT PRIMARY KEY, created REAL NOT NULL, expires REAL NOT NULL);
CREATE INDEX IF NOT EXISTS sessions_expiry ON sessions(expires);
CREATE TABLE IF NOT EXISTS login_attempts (client_hash TEXT PRIMARY KEY, failures INTEGER NOT NULL, started REAL NOT NULL);
CREATE TABLE IF NOT EXISTS google_oauth_states (
    state_hash TEXT PRIMARY KEY, session_hash TEXT NOT NULL, expires REAL NOT NULL,
    verifier TEXT NOT NULL, redirect_uri TEXT NOT NULL, generation INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS google_shared_results (
    id TEXT PRIMARY KEY, claim_hash TEXT NOT NULL, expires REAL NOT NULL, result TEXT
);

-- Derived values only. Plain SQL triggers also invalidate the index when an older
-- application writes to the database after a rollback.
CREATE TABLE IF NOT EXISTS case_listing (
    case_id TEXT PRIMARY KEY REFERENCES cases(id) ON DELETE CASCADE,
    finished INTEGER NOT NULL, upcoming TEXT, computed_ms INTEGER NOT NULL,
    through_ms INTEGER NOT NULL, search_text TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS case_listing_changed
AFTER UPDATE OF snapshot,court,case_number,party ON cases
WHEN NEW.snapshot IS NOT OLD.snapshot OR NEW.court IS NOT OLD.court
  OR NEW.case_number IS NOT OLD.case_number OR NEW.party IS NOT OLD.party
BEGIN DELETE FROM case_listing WHERE case_id=OLD.id; END;
CREATE TRIGGER IF NOT EXISTS case_listing_deleted AFTER DELETE ON cases
BEGIN DELETE FROM case_listing WHERE case_id=OLD.id; END;
