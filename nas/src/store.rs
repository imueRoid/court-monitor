use crate::{
    config::Settings,
    court::category,
    domain::{
        at_hour, calendar_description,
        docket::{judgment_deadline, JudgmentDeadline},
        event_payload, local, next_regular_check, regular_check_due, reserve_regular_checks,
        schedule, stamp, tomorrow, Hearing, Observation,
    },
};
use anyhow::{anyhow, Result};
use chrono::Timelike;
use chrono_tz::Tz;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{
    functions::FunctionFlags, params, params_from_iter, Connection, OpenFlags, OptionalExtension,
    Row, TransactionBehavior,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[path = "case_activity.rs"]
mod case_activity;
pub use case_activity::ChangeFilter;
#[path = "case_listing.rs"]
mod case_listing;
#[path = "case_refresh.rs"]
mod case_refresh;
pub use case_refresh::RefreshPolicy;
#[path = "ecourt_xlsx.rs"]
mod ecourt_xlsx;
pub use ecourt_xlsx::{
    read_workbook as read_ecourt_workbook, MAX_UPLOAD_BYTES as MAX_ECOURT_UPLOAD,
};

#[derive(Clone)]
pub struct Store {
    pub path: PathBuf,
    heartbeat: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Deserialize)]
pub struct CaseInput {
    pub court: String,
    pub case_number: String,
    pub party: String,
    #[serde(default)]
    pub representative: Option<String>,
}

pub enum EditCase {
    Updated,
    Unchanged,
    Duplicate,
    Missing,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseScope {
    #[default]
    All,
    Ongoing,
    Finished,
}

#[derive(Default)]
pub struct CaseSelector<'a> {
    pub search: &'a str,
    pub exact: Option<&'a str>,
    pub compact: bool,
    pub detail: Option<&'a str>,
    pub known: &'a str,
}

#[derive(Serialize)]
pub struct BulkRefresh {
    total: u32,
    pending: u32,
    checked: u32,
    partial: u32,
    failed: u32,
    skipped: u32,
}

impl<'a> From<&'a str> for CaseSelector<'a> {
    fn from(query: &'a str) -> Self {
        Self {
            search: query,
            ..Default::default()
        }
    }
}

#[derive(Debug)]
pub struct CaseJob {
    pub id: String,
    pub court: String,
    pub number: String,
    pub party: String,
    pub tracked_party: String,
    pub lawyer_name: String,
    pub lease: String,
}

pub struct Event {
    pub id: String,
    pub case_id: String,
    pub signature: String,
    pub hearing: String,
    pub payload: String,
    pub hash: String,
    pub delete_calendar: String,
    held: bool,
    lease: String,
    failures: u32,
}

fn event_row(row: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        id: row.get("id")?,
        case_id: row.get("case_id")?,
        signature: row.get("signature")?,
        hearing: row.get("hearing")?,
        payload: row.get("payload")?,
        hash: row.get("payload_hash")?,
        delete_calendar: row.get("delete_calendar")?,
        held: row.get("held")?,
        lease: row.get("lease_token")?,
        failures: row.get("failures")?,
    })
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("system random unavailable"))?;
    Ok(bytes)
}

pub fn hash(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn meta<T: DeserializeOwned>(db: &Connection, key: &str) -> Result<Option<T>> {
    let value: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
        .optional()?;
    value
        .map(|s| serde_json::from_str(&s).map_err(Into::into))
        .transpose()
}

pub fn set_meta(db: &Connection, key: &str, value: impl serde::Serialize) -> Result<()> {
    db.execute(
        "INSERT INTO meta VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, serde_json::to_string(&value)?],
    )?;
    Ok(())
}

fn create_case(db: &Connection, case: &CaseInput, at: f64) -> Result<String> {
    let id = hex::encode(random::<16>()?);
    db.execute(
        "INSERT INTO cases (id,court,case_number,party,next_check,created,representative) VALUES (?1,?2,?3,?4,?5,?5,?6)",
        params![id,case.court,case.case_number,case.party,at,case.representative.as_deref().unwrap_or_default()],
    )?;
    Ok(id)
}

fn finalized_case(db: &Connection, id: &str) -> Result<bool> {
    let snapshot = db
        .query_row(
            "SELECT snapshot FROM cases WHERE id=?1 AND state='done'",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(snapshot.as_deref().is_some_and(|snapshot| {
        Observation::read(snapshot).is_ok_and(|observed| observed.finalized())
    }))
}

fn lease_case(db: &Connection, id: String, at: f64) -> Result<CaseJob> {
    let (court, number, party, representative): (String, String, String, String) = db.query_row(
        "SELECT court,case_number,party,representative FROM cases WHERE id=?1",
        [&id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let lawyer_name = if representative.is_empty() {
        meta::<String>(db, "lawyer_name")?.unwrap_or_default()
    } else {
        representative
    };
    let tracked_party = represented_party(db, &id, &party)?;
    let lease = hex::encode(random::<16>()?);
    db.execute(
        "UPDATE cases SET manual=0,last_attempt=?1,lease_until=?2,lease_token=?3 WHERE id=?4",
        params![at, at + 600.0, lease, id],
    )?;
    Ok(CaseJob {
        id,
        court,
        number,
        party,
        tracked_party,
        lawyer_name,
        lease,
    })
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| anyhow!("database needs a containing directory"))?,
        )?;
        let this = Self {
            path,
            heartbeat: Default::default(),
        };
        let db = this.connection()?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(include_str!("schema.sql"))?;
        this.write(|db| {
            let has_column = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('cases') WHERE name='detail_refresh_at')", [], |r| r.get::<_, bool>(0))?;
            if !has_column {
                db.execute("ALTER TABLE cases ADD COLUMN detail_refresh_at REAL NOT NULL DEFAULT 0", [])?;
            }
            let has_attempt = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('cases') WHERE name='last_attempt')", [], |r| r.get::<_, bool>(0))?;
            if !has_attempt {
                db.execute("ALTER TABLE cases ADD COLUMN last_attempt REAL", [])?;
            }
            let has_representative = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('cases') WHERE name='representative')", [], |r| r.get::<_, bool>(0))?;
            if !has_representative {
                db.execute("ALTER TABLE cases ADD COLUMN representative TEXT NOT NULL DEFAULT ''", [])?;
            }
            let has_origin = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('cases') WHERE name='higher_case_origin')", [], |r| r.get::<_, bool>(0))?;
            if !has_origin {
                db.execute("ALTER TABLE cases ADD COLUMN higher_case_origin TEXT NOT NULL DEFAULT ''", [])?;
            }
            let has_source = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='reminder_source')", [], |r| r.get::<_, bool>(0))?;
            if !has_source {
                db.execute("ALTER TABLE events ADD COLUMN reminder_source TEXT NOT NULL DEFAULT ''", [])?;
            }
            let has_held = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='held')", [], |r| r.get::<_, bool>(0))?;
            if !has_held {
                db.execute("ALTER TABLE events ADD COLUMN held INTEGER NOT NULL DEFAULT 0", [])?;
            }
            let has_delete_calendar = db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='delete_calendar')", [], |r| r.get::<_, bool>(0))?;
            if !has_delete_calendar {
                db.execute("ALTER TABLE events ADD COLUMN delete_calendar TEXT NOT NULL DEFAULT ''", [])?;
            }
            // Existing databases might not yet have held/delete_calendar until the migrations above.
            db.execute_batch("CREATE INDEX IF NOT EXISTS pending_calendar_events ON events(next_sync)
                WHERE (NOT held AND payload_hash!=synced_hash) OR delete_calendar!='';")?;
            case_activity::restore_case_links(db)?;
            repair_masked_appeal_parties(db, now())?;
            Ok(())
        })?;
        Ok(this)
    }

    pub fn heartbeat(&self, at: f64) {
        self.heartbeat
            .store(at.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    fn last_heartbeat(&self, db: &Connection) -> Result<Option<f64>> {
        let value = self.heartbeat.load(std::sync::atomic::Ordering::Relaxed);
        if value == 0 {
            meta(db, "worker_heartbeat")
        } else {
            Ok(Some(f64::from_bits(value)))
        }
    }

    pub fn connection(&self) -> Result<Connection> {
        let db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(15))?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.create_scalar_function(
            "case_is_mediation",
            1,
            FunctionFlags::SQLITE_DETERMINISTIC | FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| Ok(crate::court::mediation_number(&ctx.get::<String>(0)?)),
        )?;
        Ok(db)
    }

    pub fn health_check(&self) -> Result<()> {
        let db = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_millis(250))?;
        meta::<String>(&db, "admin_password_hash")?;
        Ok(())
    }

    pub fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut db = self.connection()?;
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    pub fn meta<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        meta(&self.connection()?, key)
    }

    pub fn set_meta(&self, key: &str, value: impl serde::Serialize) -> Result<()> {
        self.write(|db| set_meta(db, key, value))
    }

    pub fn import(&self, cases: &[CaseInput]) -> Result<Vec<String>> {
        self.write(|db| {
            let mut ids = Vec::new();
            let at = now();
            for case in cases {
                let values = params![case.court, case.case_number, case.party];
                let existing: Option<String> = db
                    .query_row(
                        "SELECT id FROM cases WHERE court=?1 AND case_number=?2 AND party=?3",
                        values,
                        |r| r.get(0),
                    )
                    .optional()?;
                let id = if let Some(id) = existing {
                    if let Some(name) = &case.representative {
                        db.execute(
                            "UPDATE cases SET representative=?1,
                            manual=CASE WHEN ?4 THEN manual ELSE 1 END,
                            next_check=CASE WHEN ?4 THEN next_check ELSE ?2 END
                            WHERE id=?3 AND representative!=?1 AND state!='other_counsel'",
                            params![name, at, id, finalized_case(db, &id)?],
                        )?;
                    }
                    id
                } else {
                    create_case(db, case, at)?
                };
                ids.push(id);
            }
            Ok(ids)
        })
    }

    pub fn delete(&self, ids: &[String]) -> Result<usize> {
        self.write(|db| {
            let mut deleted = 0;
            for id in ids {
                db.execute("DELETE FROM events WHERE case_id=?1", [id])?;
                db.execute("DELETE FROM logs WHERE case_id=?1", [id])?;
                deleted += db.execute("DELETE FROM cases WHERE id=?1", [id])?;
            }
            Ok(deleted)
        })
    }

    pub fn edit_case(&self, id: &str, input: &CaseInput) -> Result<EditCase> {
        self.write(|db| {
            let original = db.query_row(
                "SELECT court,case_number,party,representative FROM cases WHERE id=?1",
                [id],
                |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)),
            ).optional()?;
            let Some((court, number, party, representative)) = original else { return Ok(EditCase::Missing); };
            let new_representative = input.representative.as_deref().unwrap_or(&representative);
            let docket_changed = court != input.court || number != input.case_number;
            let lookup_changed = docket_changed || party != input.party;
            if !lookup_changed && representative == new_representative { return Ok(EditCase::Unchanged); }
            if lookup_changed && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM cases WHERE court=?1 AND case_number=?2 AND party=?3 AND id!=?4)",
                params![input.court,input.case_number,input.party,id], |r| r.get::<_, bool>(0),
            )? {
                return Ok(EditCase::Duplicate);
            }
            let at = now();
            let needs_lookup = lookup_changed || !finalized_case(db, id)?;
            if lookup_changed {
                db.execute(
                    "INSERT INTO case_edit_history(case_id,edited_at,court,case_number,party,representative,snapshot)
                     SELECT id,?1,court,case_number,party,representative,snapshot FROM cases WHERE id=?2",
                    params![at,id],
                )?;
                db.execute("UPDATE case_changes SET source_key=NULL WHERE case_id=?1 AND source_key IS NOT NULL", [id])?;
                db.execute(
                    "UPDATE events SET held=1,lease_until=0,lease_token='',
                       signature=CASE WHEN ?1 OR signature LIKE 'reminder|%' THEN 'previous|' || id ELSE signature END
                     WHERE case_id=?2 AND signature NOT LIKE 'previous|%'",
                    params![docket_changed,id],
                )?;
                if docket_changed {
                    let previous_origin = format!("{court} {number}");
                    db.execute(
                        "UPDATE cases SET higher_case_origin='' WHERE higher_case_origin=?1 AND id IN
                         (SELECT child_id FROM case_links WHERE parent_id=?2)",
                        params![previous_origin,id],
                    )?;
                    db.execute("DELETE FROM case_links WHERE parent_id=?1 OR child_id=?1", [id])?;
                }
                db.execute(
                    "UPDATE cases SET court=?1,case_number=?2,party=?3,representative=?4,
                        state=CASE WHEN state='other_counsel' THEN state ELSE 'pending' END,
                        snapshot='{}',last_checked=NULL,last_attempt=NULL,last_error='',failures=0,
                        verdict_day='',verdict_count=0,verdict_count_day='',detail_refresh_at=0,
                        higher_case_origin=CASE WHEN ?5 THEN '' ELSE higher_case_origin END,
                        manual=1,next_check=?6,lease_until=0,lease_token='' WHERE id=?7",
                    params![input.court,input.case_number,input.party,new_representative,docket_changed,at,id],
                )?;
            } else {
                db.execute(
                    "UPDATE events SET held=1,lease_until=0,lease_token=''
                     WHERE case_id=?1 AND signature LIKE 'reminder|%'",
                    [id],
                )?;
                db.execute(
                    "UPDATE cases SET representative=?1,
                      manual=CASE WHEN ?4 THEN 1 ELSE manual END,
                      next_check=CASE WHEN ?4 THEN ?2 ELSE next_check END,
                      lease_until=CASE WHEN ?4 THEN 0 ELSE lease_until END,
                      lease_token=CASE WHEN ?4 THEN '' ELSE lease_token END WHERE id=?3",
                    params![new_representative,at,id,needs_lookup],
                )?;
            }
            log(db,id,at,"info",if needs_lookup { "사건 정보를 수정하고 다시 조회합니다." } else { "확정된 사건의 정보를 수정했습니다." })?;
            Ok(EditCase::Updated)
        })
    }

    pub fn refresh(&self, id: &str) -> Result<bool> {
        self.write(|db| {
            Ok(db.execute(
                "UPDATE cases SET manual=1,next_check=?1,detail_refresh_at=0 WHERE id=?2",
                params![now(), id],
            )? != 0)
        })
    }

    pub fn bulk_refresh(&self) -> Result<BulkRefresh> {
        self.write(|db| {
            let current = bulk_refresh_status(db)?;
            if current.pending != 0 {
                return Ok(current);
            }
            db.execute("DELETE FROM case_bulk_refresh", [])?;
            db.execute(
                "INSERT INTO case_bulk_refresh(case_id) SELECT id FROM cases
                 WHERE active AND state!='other_counsel' AND (state!='done' OR next_check IS NOT NULL)",
                [],
            )?;
            bulk_refresh_status(db)
        })
    }

    pub fn set_representative(&self, id: &str, name: &str, apply_all: bool) -> Result<bool> {
        self.write(|db| {
            let time = now();
            let updated = db.execute(
                "UPDATE cases SET representative=?1,manual=CASE WHEN ?4 THEN manual ELSE 1 END,
                   next_check=CASE WHEN ?4 THEN next_check ELSE ?2 END WHERE id=?3 AND state!='other_counsel'",
                params![if apply_all { "" } else { name }, time, id, finalized_case(db, id)?],
            )? != 0;
            if updated && apply_all {
                save_default_lawyer(db, name, time)?;
            }
            Ok(updated)
        })
    }

    pub fn set_default_lawyer(&self, name: &str) -> Result<()> {
        self.write(|db| save_default_lawyer(db, name, now()))
    }

    pub fn active(&self, id: &str, active: bool) -> Result<bool> {
        self.write(|db| {
            let changed = db.execute("UPDATE cases SET active=?1,
                next_check=CASE WHEN ?1 AND NOT ?4 THEN ?2 ELSE next_check END WHERE id=?3 AND state!='other_counsel'",
                params![active,now(),id,finalized_case(db, id)?])? != 0;
            if changed && !active {
                finish_bulk_check(db, id, "skipped")?;
            }
            Ok(changed)
        })
    }

    pub fn detail_refresh(&self, id: &str) -> Result<Option<Value>> {
        self.write(|db| {
            let row = db.query_row("SELECT snapshot,manual,lease_until,last_checked,detail_refresh_at,state,
                EXISTS(SELECT 1 FROM case_bulk_refresh b WHERE b.case_id=cases.id AND b.outcome='pending')
                FROM cases WHERE id=?1", [id], |r|
                Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?,r.get::<_,f64>(2)?,r.get::<_,Option<f64>>(3)?,r.get::<_,f64>(4)?,r.get::<_,String>(5)?,r.get::<_,bool>(6)?))).optional()?;
            let Some((snapshot,manual,lease,checked,last,state,bulk_pending)) = row else { return Ok(None); };
            if state == "other_counsel" { return Ok(Some(json!({"queued":false,"reason":"other_counsel"}))); }
            let observed = Observation::read(&snapshot)?;
            if state == "done" && observed.finalized() { return Ok(Some(json!({"queued":false,"reason":"finalized"}))); }
            let at = now();
            let has_detail = if observed.order() { observed.summary.contains_key("확정 여부") }
                else { observed.progress.is_some() };
            let (queued, reason) = if manual || lease > at || bulk_pending { (true, "pending") }
                else if checked.is_some_and(|checked| at-checked<60.0) && has_detail { (false,"fresh") }
                else if last != 0.0 && at-last < 60.0 { (false,"cooldown") }
                else {
                    db.execute("UPDATE cases SET manual=1,next_check=?1,detail_refresh_at=?1 WHERE id=?2",params![at,id])?;
                    (true,"requested")
                };
            Ok(Some(json!({"queued":queued,"reason":reason})))
        })
    }

    pub fn page<'a>(
        &self,
        selector: impl Into<CaseSelector<'a>>,
        page: usize,
        size: usize,
        scope: CaseScope,
        zone: Tz,
        calendar_configured: bool,
    ) -> Result<Value> {
        let mut conn = self.connection()?;
        let time = now();
        let moment = local(time, zone);
        let today = moment.date_naive().to_string();
        let db = case_listing::snapshot(&mut conn, moment)?;
        let CaseSelector {
            search,
            exact,
            compact,
            detail,
            known,
        } = selector.into();
        let known: BTreeSet<_> = known.split(',').collect();
        let (mut predicates, terms) = if let Some(id) = exact {
            (vec!["c.id=?"], vec![id.to_owned()])
        } else {
            let terms: Vec<_> = search.split_whitespace().map(fold).collect();
            (vec!["instr(l.search_text,?)>0"; terms.len()], terms)
        };
        match scope {
            CaseScope::All => {}
            CaseScope::Ongoing => predicates.push("NOT (l.finished OR c.state='other_counsel')"),
            CaseScope::Finished => predicates.push("(l.finished OR c.state='other_counsel')"),
        };
        let filter = if predicates.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", predicates.join(" AND "))
        };
        let (total, finished, monitoring, waiting): (i64, i64, i64, i64) = db.query_row(
            "WITH status AS (SELECT active,state,next_check,(l.finished OR state='other_counsel') AS finished FROM cases c JOIN case_listing l ON l.case_id=c.id)
            SELECT COUNT(*),COALESCE(SUM(finished),0),COALESCE(SUM(active=1 AND (NOT finished OR next_check IS NOT NULL)),0),
            COALESCE(SUM(active=1 AND NOT finished AND state='awaiting_order'),0) FROM status",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let ongoing = total - finished;
        let scope_total = match scope {
            CaseScope::All => total,
            CaseScope::Ongoing => ongoing,
            CaseScope::Finished => finished,
        };
        let count: i64 = if terms.is_empty() {
            scope_total
        } else {
            db.query_row(
                &format!(
                    "SELECT COUNT(*) FROM cases c JOIN case_listing l ON l.case_id=c.id {filter}"
                ),
                params_from_iter(terms.iter()),
                |r| r.get(0),
            )?
        };
        let count = usize::try_from(count)?;
        let pages = count.div_ceil(size).max(1);
        let page = page.min(pages);
        let query = format!("WITH page AS MATERIALIZED (
            SELECT c.id,l.upcoming,c.created FROM cases c JOIN case_listing l ON l.case_id=c.id {filter}
            ORDER BY l.upcoming ASC NULLS LAST,c.created DESC,c.id DESC LIMIT {size} OFFSET {}
            )
            SELECT c.*,
            (SELECT COUNT(*) FROM events e WHERE e.case_id=c.id AND c.state!='other_counsel'
             AND NOT e.held AND e.payload_hash!=e.synced_hash) AS calendar_pending,
            COALESCE((SELECT MAX(e.last_error) FROM events e WHERE e.case_id=c.id
             AND c.state!='other_counsel' AND NOT e.held),'') AS calendar_error,
            (SELECT json_group_array(counterclaim_number ORDER BY counterclaim_number)
             FROM case_counterclaims x WHERE x.case_id=c.id AND x.court=c.court AND x.main_number=c.case_number) AS counterclaims,
            EXISTS(SELECT 1 FROM case_bulk_refresh b WHERE b.case_id=c.id AND b.outcome='pending') AS bulk_pending
            FROM page JOIN cases c ON page.id=c.id
            ORDER BY page.upcoming ASC NULLS LAST,page.created DESC,c.id DESC",size*(page-1));
        let mut statement = db.prepare(&query)?;
        let mut rows = statement.query(params_from_iter(terms.iter()))?;
        let mut cases = Vec::new();
        let default_lawyer = meta::<String>(&db, "lawyer_name")?.unwrap_or_default();
        while let Some(row) = rows.next()? {
            let mut observed = Observation::read(&row.get::<_, String>("snapshot")?)?;
            let representative: String = row.get("representative")?;
            let lawyer_name = if representative.is_empty() {
                &default_lawyer
            } else {
                &representative
            };
            if observed
                .counsel
                .as_ref()
                .is_some_and(|counsel| &counsel.name != lawyer_name)
            {
                observed.counsel = None;
            }
            let number = row.get::<_, String>("case_number")?;
            let state = row.get::<_, String>("state")?;
            let verdict_day: String = row.get("verdict_day")?;
            let next_hearing = observed.next(moment);
            let judgment_stage = observed.judgment_stage(&today, next_hearing, &verdict_day);
            let case_category = if observed.case_category.is_empty() {
                category(&number, "")
            } else {
                &observed.case_category
            };
            let id: String = row.get("id")?;
            let mut item = json!({"id":id,"court":row.get::<_,String>("court")?,"case_number":number,
                "party":row.get::<_,String>("party")?,"representative":representative,"lawyer_name":lawyer_name,"active":row.get::<_,i64>("active")?,"state":state,
                "higher_case_origin":row.get::<_,String>("higher_case_origin")?,
                "counterclaims":serde_json::from_str::<Vec<String>>(&row.get::<_, String>("counterclaims")?)?,
                "last_checked":row.get::<_,Option<f64>>("last_checked")?,"last_attempt":row.get::<_,Option<f64>>("last_attempt")?,
                "next_check":row.get::<_,Option<f64>>("next_check")?,
                "last_error":row.get::<_,String>("last_error")?,"verdict_day":verdict_day,"judgment_stage":judgment_stage,
                "verdict_count":row.get::<_,u32>("verdict_count")?,"calendar_pending":row.get::<_,i64>("calendar_pending")?,
                "calendar_error":row.get::<_,String>("calendar_error")?,"case_category":case_category,
                "party_role":observed.party_role,"finalized":state=="done" && observed.finalized(),"refresh_pending":row.get::<_,bool>("manual")?||row.get::<_,f64>("lease_until")?>time||row.get::<_,bool>("bulk_pending")?,
                "next_hearing":next_hearing,"show_progress":!observed.order()});
            if !compact || detail == Some(&id) {
                item["progress_interval"] = if observed.order() {
                    Value::Null
                } else {
                    observed.interval(moment)
                };
                item["observed"] = serde_json::to_value(observed)?;
            }
            if compact {
                let version = hash(serde_json::to_vec(&item)?);
                let token = &version[..24];
                if known.contains(token) {
                    item = json!({"id":id});
                }
                item["version"] = json!(token);
            }
            cases.push(item);
        }
        let pending: i64 = db.query_row(
            "SELECT COUNT(*) FROM events e JOIN cases c ON c.id=e.case_id
             WHERE NOT e.held AND e.payload_hash!=e.synced_hash AND c.state!='other_counsel'",
            [],
            |r| r.get(0),
        )?;
        drop(rows);
        drop(statement);
        let result = json!({"cases":cases,"total":count,"scope_total":scope_total,"page":page,"page_size":size,"pages":pages,
            "metrics":{"total":total,"ongoing":ongoing,"monitoring":monitoring,"waiting":waiting,"pending":pending},
            "bulk_refresh":bulk_refresh_status(&db)?,"refresh_schedule":case_refresh::refresh_state(&db)?.policy,
            "worker_heartbeat":self.last_heartbeat(&db)?,"calendar_configured":calendar_configured});
        db.commit()?;
        Ok(result)
    }

    pub fn export(&self) -> Result<Value> {
        let db = self.connection()?;
        let mut stmt = db.prepare("SELECT court,case_number,party,snapshot,last_checked,representative FROM cases ORDER BY created DESC,id DESC")?;
        let mut rows = stmt.query([])?;
        let mut cases = Vec::new();
        while let Some(row) = rows.next()? {
            let observed = Observation::read(&row.get::<_, String>(3)?)?;
            cases.push(json!({"query":{"court":row.get::<_,String>(0)?,"case_number":row.get::<_,String>(1)?,"party":row.get::<_,String>(2)?,
                "representative":row.get::<_,String>(5)?},
                "summary":observed.summary,"last_checked":row.get::<_,Option<f64>>(4)?}));
        }
        Ok(json!({"exported_at":now(),"cases":cases}))
    }

    pub fn poll_status(&self, configured: bool) -> Result<Value> {
        let db = self.connection()?;
        let latest: i64 =
            db.query_row("SELECT COALESCE(MAX(id),0) FROM case_changes", [], |row| {
                row.get(0)
            })?;
        Ok(
            json!({"bulk_refresh":bulk_refresh_status(&db)?,"refresh_schedule":case_refresh::refresh_state(&db)?.policy,
            "calendar_configured":configured,"last_change":latest}),
        )
    }

    pub fn logs(&self, since: Option<i64>) -> Result<Option<Vec<Value>>> {
        let db = self.connection()?;
        if let Some(since) = since {
            let latest: i64 =
                db.query_row("SELECT COALESCE(MAX(id),0) FROM logs", [], |row| row.get(0))?;
            if latest == since {
                return Ok(None);
            }
        }
        let mut stmt =
            db.prepare("SELECT id,case_id,at,level,message FROM logs ORDER BY id DESC LIMIT 100")?;
        let list = stmt
            .query_map([], |r| {
                Ok(
                    json!({"id":r.get::<_,i64>(0)?,"case_id":r.get::<_,Option<String>>(1)?,
            "at":r.get::<_,f64>(2)?,"level":r.get::<_,String>(3)?,"message":r.get::<_,String>(4)?}),
                )
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(list))
    }

    pub fn events(&self, id: &str) -> Result<Vec<Value>> {
        let db = self.connection()?;
        let mut stmt = db.prepare("SELECT id,signature,payload,synced_at,last_error FROM events WHERE case_id=?1 AND NOT held ORDER BY start_ts DESC")?;
        let list = stmt.query_map([id], |r| Ok(json!({"id":r.get::<_,String>(0)?,"signature":r.get::<_,String>(1)?,"payload":r.get::<_,String>(2)?,
            "synced_at":r.get::<_,Option<f64>>(3)?,"last_error":r.get::<_,String>(4)?})))?.collect::<rusqlite::Result<_>>()?;
        Ok(list)
    }

    pub fn resume_no_hearing_cancelled_cases(&self, at: f64, settings: &Settings) -> Result<()> {
        self.write(|db| {
            let mut stmt = db.prepare("SELECT id,snapshot,verdict_day,state,active FROM cases WHERE state IN ('done','awaiting_order')")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,String>(2)?, r.get::<_,String>(3)?, r.get::<_,bool>(4)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let moment = local(at, settings.timezone);
            for (id, raw, remembered, state, active) in rows {
                let Ok(mut observed) = serde_json::from_str::<Observation>(&raw) else { continue; };
                observed.normalize();
                if !observed.has_no_hearing_judgment_cancellation()
                    && observed.cancelled_verdict_days.is_empty() { continue; }
                let plan = schedule(settings, moment, &observed, &remembered, 0, "");
                if plan.state == "done" || plan.state == state && plan.verdict_day == remembered { continue; }
                let due = if !active { None } else if plan.state == "monitoring" { Some(at) } else { plan.next };
                db.execute("UPDATE cases SET state=?1,snapshot=?2,next_check=?3,verdict_day=?4,verdict_count=?5,verdict_count_day=?6 WHERE id=?7",
                    params![plan.state,serde_json::to_string(&observed)?,due,plan.verdict_day,plan.count,plan.count_day,id])?;
            }
            Ok(())
        })
    }

    pub fn initialize_regular_polling(&self, at: f64, settings: &Settings) -> Result<()> {
        self.write(|db| {
            if meta::<bool>(db, "regular_case_polling_initialized")?.unwrap_or(false) {
                return Ok(());
            }
            let regular = stamp(next_regular_check(local(at, settings.timezone)));
            let mut unfinished = Vec::new();
            {
                let mut stmt = db.prepare("SELECT id,snapshot FROM cases WHERE active AND state='done' AND next_check IS NULL")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let Ok(observed) = Observation::read(&row.get::<_,String>(1)?) else { continue; };
                    if !observed.finalized() {
                        unfinished.push(row.get::<_,String>(0)?);
                    }
                }
            }
            for id in unfinished {
                db.execute("UPDATE cases SET next_check=?1 WHERE id=?2", params![at,id])?;
            }
            db.execute("UPDATE cases SET next_check=?1 WHERE active AND state!='done' AND next_check>?1", [regular])?;
            set_meta(db, "regular_case_polling_initialized", true)
        })
    }

    pub fn initialize_higher_case_checks(&self, at: f64, settings: &Settings) -> Result<()> {
        self.write(|db| {
            if meta::<bool>(db, "higher_case_checks_initialized")?.unwrap_or(false) {
                return Ok(());
            }
            let mut stmt = db.prepare("SELECT id,snapshot FROM cases WHERE active AND state='done' AND next_check IS NULL ORDER BY last_checked DESC")?;
            let mut rows = stmt.query([])?;
            let mut due = at;
            while let Some(row) = rows.next()? {
                let Ok(observed) = Observation::read(&row.get::<_,String>(1)?) else { continue; };
                if !observed.finalized() && observed.registered_higher_cases.is_empty() && possible_higher_case(&observed) {
                    db.execute("UPDATE cases SET next_check=?1 WHERE id=?2", params![due, row.get::<_,String>(0)?])?;
                    due += settings.request_gap_seconds.max(30) as f64;
                }
            }
            set_meta(db, "higher_case_checks_initialized", true)
        })
    }

    pub fn initialize_registered_counsel_checks(&self, at: f64) -> Result<()> {
        self.write(|db| {
            if meta::<bool>(db, "registered_counsel_checks_initialized")?.unwrap_or(false)
                || meta::<String>(db, "lawyer_name")?
                    .unwrap_or_default()
                    .is_empty()
            {
                return Ok(());
            }
            db.execute(
                "UPDATE cases SET next_check=?1 WHERE active AND state!='other_counsel'
                 AND (state!='done' OR next_check IS NOT NULL)
                 AND (next_check IS NULL OR next_check>?1)",
                [at],
            )?;
            set_meta(db, "registered_counsel_checks_initialized", true)
        })
    }

    pub fn initialize_mediation_checks(&self, at: f64, settings: &Settings) -> Result<()> {
        self.write(|db| {
            if meta::<bool>(db, "mediation_case_checks_initialized")?.unwrap_or(false) {
                return Ok(());
            }
            let mut stmt = db.prepare("SELECT id,snapshot FROM cases WHERE active
                AND state='done' AND next_check IS NULL AND snapshot LIKE '%조정%' ORDER BY last_checked DESC")?;
            let mut rows = stmt.query([])?;
            let mut due = at;
            while let Some(row) = rows.next()? {
                let Ok(observed) = Observation::read(&row.get::<_, String>(1)?) else { continue; };
                if observed.finalized() || observed.registered_higher_cases.iter().any(|case| crate::court::mediation_number(&case.number)) {
                    continue;
                }
                let referred = ["판결 주문", "종국 결과"].iter().any(|key| observed.text(key).contains("조정"))
                    || observed.progress.iter().flatten().any(|record| {
                        let text: String = record.content.split_whitespace().collect();
                        ["조정회부", "조정에회부", "조정으로회부", "조정사건"].iter().any(|word| text.contains(word))
                    });
                if referred {
                    db.execute("UPDATE cases SET next_check=?1 WHERE id=?2", params![due, row.get::<_, String>(0)?])?;
                    due += settings.request_gap_seconds.max(30) as f64;
                }
            }
            set_meta(db, "mediation_case_checks_initialized", true)
        })
    }

    pub fn clear_finalized_automatic_checks(&self) -> Result<()> {
        self.write(|db| {
            let mut stmt = db.prepare("SELECT id,snapshot,manual,next_check,
                detail_refresh_at FROM cases WHERE state='done' AND (next_check IS NOT NULL OR
                  EXISTS(SELECT 1 FROM case_bulk_refresh b WHERE b.case_id=cases.id AND b.outcome='pending'))")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let raw: String = row.get("snapshot")?;
                if !Observation::read(&raw).is_ok_and(|observed| observed.finalized()) {
                    continue;
                }
                let id: String = row.get("id")?;
                let due: Option<f64> = row.get("next_check")?;
                let detail_at: f64 = row.get("detail_refresh_at")?;
                if !row.get::<_, bool>("manual")? || due == Some(detail_at) && detail_at > 0.0 {
                    db.execute("UPDATE cases SET next_check=NULL,manual=0 WHERE id=?1", [&id])?;
                }
                finish_bulk_check(db, &id, "skipped")?;
            }
            Ok(())
        })
    }

    pub fn claim_case(&self, at: f64, s: &Settings) -> Result<Option<CaseJob>> {
        self.write(|db| {
            let refresh = case_refresh::refresh_state(db)?;
            if refresh.policy != RefreshPolicy::Default {
                return case_refresh::claim_configured(db, at, refresh);
            }
            let mut stmt = db.prepare("WITH due(id,due_at) AS (
                SELECT id,next_check FROM cases WHERE next_check<=?1 AND (manual OR (active AND state!='other_counsel'))
                UNION ALL
                SELECT c.id,?1 FROM case_bulk_refresh b JOIN cases c ON c.id=b.case_id
                 WHERE b.outcome='pending' AND c.active AND c.state!='other_counsel'
                   AND (c.next_check IS NULL OR c.next_check>?1)
            )
            SELECT c.id,c.state,c.manual,c.verdict_count_day,c.verdict_count,c.next_check,
                EXISTS(SELECT 1 FROM case_bulk_refresh b WHERE b.case_id=c.id AND b.outcome='pending')
            FROM due JOIN cases c ON c.id=due.id WHERE c.lease_until<=?1 ORDER BY due.due_at,c.id")?;
            let mut rows = stmt.query([at])?;
            let moment = local(at,s.timezone);
            let today = moment.date_naive().to_string();
            while let Some(r) = rows.next()? {
                let id: String = r.get(0)?;
                if r.get::<_,String>(1)? == "awaiting_order" && !r.get::<_,bool>(2)?
                    && !r.get::<_,bool>(6)?
                    && !regular_check_due(r.get::<_,f64>(5)?) {
                    let capped = r.get::<_,String>(3)? == today && r.get::<_,u32>(4)? >= s.verdict_checks_per_day;
                    if capped || moment.hour() < s.watch_start_hour || moment.hour() >= s.watch_end_hour {
                        let due = if !capped && moment.hour()<s.watch_start_hour { at_hour(moment,s.watch_start_hour) }
                            else { tomorrow(moment,s.watch_start_hour) };
                        db.execute("UPDATE cases SET next_check=?1 WHERE id=?2",params![stamp(due.min(next_regular_check(moment))),id])?;
                        continue;
                    }
                }
                return lease_case(db, id, at).map(Some);
            }
            Ok(None)
        })
    }

    pub fn complete(&self, job: &CaseJob, mut o: Observation, at: f64, s: &Settings) -> Result<()> {
        self.write(|db| {
            let row = db.query_row("SELECT manual,verdict_day,verdict_count,verdict_count_day,snapshot,representative,active,state FROM cases WHERE id=?1 AND lease_token=?2",
                params![job.id,job.lease], |r| Ok((r.get::<_,bool>(0)?,r.get::<_,String>(1)?,r.get::<_,u32>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,r.get::<_,bool>(6)?,r.get::<_,String>(7)?))).optional()?;
            let Some((manual,day,count,count_day,snapshot,representative,active,state)) = row else { return Ok(()); };
            case_refresh::finish_configured(db, job, now())?;
            let default_lawyer = meta::<String>(db, "lawyer_name")?.unwrap_or_default();
            let current_lawyer = if representative.is_empty() { &default_lawyer } else { &representative };
            if state != "other_counsel" && current_lawyer != &job.lawyer_name {
                let recheck = manual || state != "done" || !Observation::read(&snapshot).is_ok_and(|previous| previous.finalized());
                db.execute("UPDATE cases SET manual=?1,next_check=?2,lease_until=0,lease_token='' WHERE id=?3",
                    params![recheck,recheck.then_some(at),job.id])?;
                return Ok(());
            }
            let mut previous = Observation::read(&snapshot)?;
            let previous_party = previous.counsel.as_ref().map_or(job.party.as_str(), |counsel| counsel.client.as_str());
            let current_party = o.counsel.as_ref().map_or(job.party.as_str(), |counsel| counsel.client.as_str());
            if previous_party != current_party {
                previous.summary.clear();
            }
            o.retain_judgment(&previous);
            if !o.warnings.is_empty() {
                case_activity::retain_progress_during_partial_lookup(&previous.progress, &mut o);
                o.normalize();
            }
            let new_information = case_activity::record_changes(db, &job.id, &previous, &o, at)?;
            let mut completed = format!("{} 정보 조회 완료", job.number);
            if new_information > 0 {
                completed.push_str(&format!("(새 정보 {new_information}건)"));
            }
            if state == "other_counsel" && o.warnings.is_empty() {
                o.manual_progress_updates = manual_progress_updates(&previous, &o);
            }
            finish_bulk_check(db, &job.id, if o.warnings.is_empty() { "checked" } else { "partial" })?;
            o.registered_higher_cases = previous.registered_higher_cases;
            let own_counsel_found = o.counsel.as_ref().is_some_and(|counsel| counsel.name == default_lawyer);
            let another_counsel = !own_counsel_found
                && crate::domain::docket::counsel::different_party_attorney(&o.party_attorneys, &default_lawyer);
            if state == "other_counsel" || another_counsel {
                o.awaiting_judgment_service = false;
                db.execute("UPDATE cases SET state='other_counsel',active=0,manual=0,snapshot=?1,last_checked=?2,next_check=NULL,
                    last_error='',failures=0,lease_until=0,lease_token='' WHERE id=?3", params![serde_json::to_string(&o)?,at,job.id])?;
                let message = if state == "other_counsel" { "종료된 사건의 진행 내역을 수동으로 확인했습니다." }
                    else { "다른 대리인이 확인되어 자동 조회를 종료했습니다." };
                cancel_hearing_events(db, &job.id, &o, at)?;
                return log(db,&job.id,at,"info",&format!("{completed} · {message}"));
            }
            if active && (o.order() || !o.mediation_cases.is_empty()) {
                register_related_cases(db, job, &mut o, at)?;
            }
            if o.counsel == previous.counsel && (current_lawyer.is_empty() || o.counsel.is_some()) {
                o.opponent_filings.extend(previous.opponent_filings);
            }
            let moment = local(at,s.timezone);
            let plan = schedule(s,moment,&o,&day,count,&count_day);
            let today = local(at, chrono_tz::Asia::Seoul).date_naive();
            let deadline = if current_lawyer.is_empty() || o.counsel.is_some() {
                judgment_deadline(&o, &job.number, current_lawyer, today)
            } else {
                JudgmentDeadline::None
            };
            o.awaiting_judgment_service = matches!(deadline, JudgmentDeadline::WaitingForService)
                && !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE case_id=?1 AND signature='reminder|file-appeal' AND NOT held)",
                    [&job.id], |row| row.get::<_,bool>(0),
                )?;
            let manual = manual && !o.finalized();
            let due = if manual { Some(at) } else { plan.next };
            db.execute("UPDATE cases SET state=?1,snapshot=?2,last_checked=?3,next_check=?4,last_error='',failures=0,
                verdict_day=?5,verdict_count=?6,verdict_count_day=?7,lease_until=0,lease_token='',manual=?8 WHERE id=?9",
                params![plan.state,serde_json::to_string(&o)?,at,due,plan.verdict_day,plan.count,plan.count_day,manual,job.id])?;
            sync_hearing_events(db, job, &o, moment)?;
            if let Some(docket) = o.docket.as_ref().filter(|_| o.counsel.is_some() && o.warnings.is_empty()) {
                for reminder in docket.reminders(&job.number, &o.case_category, current_lawyer, today) {
                    observe_reminder(db, job, reminder, at)?;
                }
            }
            if let JudgmentDeadline::Scheduled(reminder) = deadline {
                observe_reminder(db, job, reminder, at)?;
            }
            cancel_hearing_events(db, &job.id, &o, at)?;
            let status = if plan.state == "done" { " · 주문 확인" } else { "" };
            log(db, &job.id, at, "info", &format!("{completed}{status}"))
        })
    }

    pub fn fail_case(&self, job: &CaseJob, message: &str, at: f64, s: &Settings) -> Result<()> {
        self.write(|db| {
            let row = db.query_row("SELECT failures,manual,state,verdict_count,verdict_count_day,snapshot FROM cases WHERE id=?1 AND lease_token=?2",
                params![job.id,job.lease], |r| Ok((r.get::<_,u32>(0)?,r.get::<_,bool>(1)?,r.get::<_,String>(2)?,r.get::<_,u32>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?))).optional()?;
            let Some((failures,manual,state,mut count,mut count_day,snapshot)) = row else {return Ok(());};
            case_refresh::finish_configured(db, job, now())?;
            finish_bulk_check(db, &job.id, "failed")?;
            let message: String = message.chars().take(1000).collect();
            if state == "other_counsel" {
                db.execute("UPDATE cases SET manual=0,next_check=NULL,last_error=?1,failures=?2,
                  lease_until=0,lease_token='' WHERE id=?3",params![message,failures.saturating_add(1),job.id])?;
                return log(db,&job.id,at,"error",&message);
            }
            let mut due = if manual {at} else {at + f64::from((900 * 2u32.pow(failures.min(6))).min(21600))};
            let moment = local(at,s.timezone);
            let regular = stamp(next_regular_check(moment));
            if state=="awaiting_order" {
                let today = moment.date_naive().to_string();
                count = if today==count_day { count.saturating_add(1) } else { 1 };
                count_day = today;
                let due_local = local(due,s.timezone);
                if !manual && (reserve_regular_checks(moment, count, s.verdict_checks_per_day) || due_local.hour()>=s.watch_end_hour || due_local.date_naive()>moment.date_naive()) {
                    due = regular;
                }
            }
            let finalized = state == "done" && Observation::read(&snapshot).is_ok_and(|observed| observed.finalized());
            let due = (manual || !finalized).then_some(due.min(regular));
            db.execute("UPDATE cases SET last_error=?1,failures=?2,next_check=?3,verdict_count=?4,verdict_count_day=?5,
                lease_until=0,lease_token='' WHERE id=?6", params![message,failures.saturating_add(1),due,count,count_day,job.id])?;
            log(db,&job.id,at,"error",&message)
        })
    }

    #[cfg(test)]
    pub fn claim_event(&self, at: f64) -> Result<Option<Event>> {
        self.write(|db| {
            let target: String = meta(db, "calendar_target")?.unwrap_or_default();
            Self::claim_in(db, at, &target)
        })
    }

    pub fn calendar_idle(db: &Connection, at: f64, target: &str) -> Result<bool> {
        if meta::<String>(db, "calendar_target")?.as_deref() != Some(target) {
            return Ok(false);
        }
        Ok(db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM events
            WHERE ((NOT held AND payload_hash!=synced_hash) OR delete_calendar!='')
            AND next_sync<=?1 AND lease_until<=?1 AND (delete_calendar='' OR delete_calendar=?2))",
            params![at, target],
            |row| row.get(0),
        )?)
    }

    pub fn claim_in(db: &Connection, at: f64, target: &str) -> Result<Option<Event>> {
        let mut event = db
            .query_row(
                "SELECT e.* FROM events e JOIN cases c ON c.id=e.case_id
                WHERE ((NOT e.held AND e.payload_hash!=e.synced_hash) OR e.delete_calendar!='')
                AND e.next_sync<=?1 AND e.lease_until<=?1 AND
                ((c.state!='other_counsel' AND NOT e.held AND e.payload_hash!=e.synced_hash)
                    OR (e.delete_calendar!='' AND e.delete_calendar=?2))
                ORDER BY e.next_sync LIMIT 1",
                params![at, target],
                event_row,
            )
            .optional()?;
        if let Some(event) = &mut event {
            event.lease = hex::encode(random::<16>()?);
            db.execute(
                "UPDATE events SET lease_token=?1,lease_until=?2 WHERE id=?3",
                params![event.lease, at + 180.0, event.id],
            )?;
        }
        Ok(event)
    }

    pub fn reconcile_saved_calendar_cancellations(&self, at: f64) -> Result<()> {
        let db = self.connection()?;
        let mut stmt = db.prepare(
            "SELECT c.id FROM cases c WHERE EXISTS (
            SELECT 1 FROM events e WHERE e.case_id=c.id AND NOT e.held
            AND (e.payload LIKE '%\"[취소·변경] %' OR REPLACE(c.snapshot,' ','') LIKE '%소취하%'
                OR REPLACE(c.snapshot,' ','') LIKE '%취하간주%' OR CASE WHEN json_valid(c.snapshot) THEN
                json_array_length(c.snapshot,'$.cancelled_hearings')>0 OR
                json_array_length(c.snapshot,'$.cancelled_verdict_days')>0 END)
        )",
        )?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for id in ids {
            self.write(|db| {
                let snapshot: Option<String> = db
                    .query_row("SELECT snapshot FROM cases WHERE id=?1", [&id], |row| {
                        row.get(0)
                    })
                    .optional()?;
                if let Some(observed) = snapshot.and_then(|raw| Observation::read(&raw).ok()) {
                    cancel_hearing_events(db, &id, &observed, at)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn event_synced(&self, event: &Event, at: f64) -> Result<()> {
        self.write(|db| {
            if event.delete_calendar.is_empty() {
                db.execute("UPDATE events SET synced_hash=?1,synced_at=?2,last_error='',failures=0,lease_until=0,lease_token=''
                    WHERE id=?3 AND lease_token=?4", params![event.hash,at,event.id,event.lease])?;
            } else {
                db.execute("DELETE FROM events WHERE id=?1 AND lease_token=?2 AND delete_calendar=?3",
                    params![event.id,event.lease,event.delete_calendar])?;
            }
            Ok(())
        })
    }

    pub fn event_failed(
        &self,
        event: &Event,
        message: &str,
        at: f64,
        retry_after: u32,
    ) -> Result<()> {
        let delay = retry_after.max((300 * 2u32.pow(event.failures.min(5))).min(3600));
        let message: String = message.chars().take(800).collect();
        self.write(|db| {
            let updated = db.execute("UPDATE events SET last_error=?1,failures=failures+1,next_sync=?2,lease_until=0,lease_token=''
                WHERE id=?3 AND lease_token=?4",params![message,at+f64::from(delay),event.id,event.lease])?;
            if updated != 0 { log(db,&event.case_id,at,"error",&format!("캘린더 동기화 실패: {message}"))?; }
            Ok(())
        })
    }
}

pub fn calendar_target(db: &Connection, target: &str) -> Result<()> {
    let old: Option<String> = meta(db, "calendar_target")?;
    if old.as_deref().unwrap_or("") != target {
        db.execute(
            "UPDATE events SET synced_hash='',next_sync=?1,last_error='' WHERE NOT held",
            [now()],
        )?;
        set_meta(db, "calendar_target", target)?;
    }
    Ok(())
}

fn possible_higher_case(observed: &Observation) -> bool {
    let number = observed.text("상소사건번호");
    (!number.is_empty() && number != crate::domain::UNKNOWN)
        || observed.progress.iter().flatten().any(|row| {
            ["이심", "항소장", "항고장", "상고장"]
                .iter()
                .any(|word| row.content.contains(word))
        })
}

fn bulk_refresh_status(db: &Connection) -> Result<BulkRefresh> {
    Ok(db.query_row(
        "SELECT COUNT(*),COUNT(*) FILTER (WHERE outcome='pending'),
          COUNT(*) FILTER (WHERE outcome='checked'),COUNT(*) FILTER (WHERE outcome='partial'),
          COUNT(*) FILTER (WHERE outcome='failed'),COUNT(*) FILTER (WHERE outcome='skipped')
         FROM case_bulk_refresh",
        [],
        |row| {
            Ok(BulkRefresh {
                total: row.get(0)?,
                pending: row.get(1)?,
                checked: row.get(2)?,
                partial: row.get(3)?,
                failed: row.get(4)?,
                skipped: row.get(5)?,
            })
        },
    )?)
}

fn finish_bulk_check(db: &Connection, id: &str, outcome: &str) -> Result<()> {
    db.execute(
        "UPDATE case_bulk_refresh SET outcome=?1 WHERE case_id=?2 AND outcome='pending'",
        params![outcome, id],
    )?;
    Ok(())
}

fn masked_party_name(name: &str) -> bool {
    if name.chars().any(|ch| "○●□*＊◯〇◌×✕".contains(ch)) {
        return true;
    }
    let mut suffix = 0;
    for ch in name.trim().chars().rev() {
        if "oOｏＯxXｘＸ".contains(ch) {
            suffix += 1;
        } else {
            return suffix >= 2 && ('가'..='힣').contains(&ch);
        }
    }
    suffix >= 2
}

fn represented_party(db: &Connection, id: &str, party: &str) -> Result<String> {
    // The search key may be the opposing party. Use the client verified here
    // or in a linked lower case when available.
    let mut statement = db.prepare(
        "WITH RECURSIVE lower_cases(id) AS (
            VALUES (?1)
            UNION SELECT parent.id FROM lower_cases child_id
                JOIN case_links link ON link.child_id=child_id.id
                JOIN cases parent ON parent.id=link.parent_id
                JOIN cases child ON child.id=link.child_id
            WHERE child.higher_case_origin=parent.court || ' ' || parent.case_number
                AND parent.party=?2
         )
         SELECT DISTINCT CASE WHEN json_valid(c.snapshot) THEN
             CASE WHEN json_extract(c.snapshot,'$.counsel.role')!=''
                 THEN json_extract(c.snapshot,'$.counsel.client') END END
         FROM lower_cases JOIN cases c ON c.id=lower_cases.id",
    )?;
    let clients = statement
        .query_map(params![id, party], |row| row.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let mut verified = clients.into_iter().flatten();
    let Some(client) = verified.next() else {
        return Ok(party.to_owned());
    };
    if verified.next().is_some() {
        return Ok(String::new());
    }
    if client.chars().count() >= 2 && !masked_party_name(&client) {
        Ok(client)
    } else if crate::court::name_matches_mask(&fold(&client), &fold(party)) {
        Ok(party.to_owned())
    } else {
        Ok(String::new())
    }
}

fn manual_progress_updates(before: &Observation, after: &Observation) -> Option<Vec<usize>> {
    use crate::domain::Progress;
    fn key(entry: &Progress) -> (&str, &str, &str) {
        (&entry.day, &entry.content, &entry.result)
    }
    let existing: BTreeSet<_> = before.progress.as_ref()?.iter().map(key).collect();
    Some(
        after
            .progress
            .as_ref()?
            .iter()
            .enumerate()
            .filter(|(_, entry)| !existing.contains(&key(entry)))
            .map(|(i, _)| i)
            .collect(),
    )
}

fn repair_masked_appeal_parties(db: &Connection, at: f64) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT child.id,child.party,parent.party FROM case_links link
         JOIN cases child ON child.id=link.child_id JOIN cases parent ON parent.id=link.parent_id
         WHERE child.higher_case_origin=parent.court || ' ' || parent.case_number",
    )?;
    loop {
        let mut candidates = BTreeMap::new();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let party: String = row.get(1)?;
            if masked_party_name(&party) {
                let id: String = row.get(0)?;
                let parent_party: String = row.get(2)?;
                let (_, names) = candidates
                    .entry(id)
                    .or_insert_with(|| (party, BTreeSet::new()));
                names.insert(parent_party);
            }
        }
        drop(rows);
        let mut repaired = 0;
        for (id, (old_party, names)) in candidates {
            let Some(party) = names.first().filter(|name| {
                names.len() == 1 && name.chars().count() >= 2 && !masked_party_name(name)
            }) else {
                continue;
            };
            repaired += db.execute(
                "UPDATE cases AS child SET party=?1,
                  manual=CASE WHEN active THEN 1 ELSE manual END,
                  next_check=CASE WHEN active THEN ?2 ELSE next_check END,lease_token='',lease_until=0
                 WHERE child.id=?3 AND child.party=?4 AND NOT EXISTS
                  (SELECT 1 FROM cases sibling WHERE sibling.court=child.court
                    AND sibling.case_number=child.case_number AND sibling.party=?1)",
                params![party, at, id, old_party],
            )?;
        }
        if repaired == 0 {
            return Ok(());
        }
    }
}

fn register_related_cases(
    db: &Connection,
    job: &CaseJob,
    observed: &mut Observation,
    at: f64,
) -> Result<()> {
    let party = &job.party;
    let origin = format!("{} {}", job.court, job.number);
    let ordered = observed.order();
    let appeals = observed.higher_cases.iter().filter(|_| ordered);
    for link in appeals.chain(&observed.mediation_cases) {
        if !observed.registered_higher_cases.insert(link.clone()) {
            continue;
        }
        let id = hex::encode(random::<16>()?);
        let inserted = db.execute(
            "INSERT INTO cases (id,court,case_number,party,next_check,created,higher_case_origin) VALUES (?1,?2,?3,?4,?5,?5,?6)
             ON CONFLICT(court,case_number,party) DO NOTHING",
            params![id, link.court, link.number, party, at, origin],
        )?;
        if inserted != 0 {
            log(
                db,
                &job.id,
                at,
                "info",
                &format!(
                    "{} 자동 등록 · {} {}",
                    if crate::court::mediation_number(&link.number) {
                        "연관 조정사건"
                    } else {
                        "상급심"
                    },
                    link.court,
                    link.number
                ),
            )?;
        }
        db.execute(
            "INSERT OR IGNORE INTO case_links(parent_id,child_id)
             SELECT ?1,id FROM cases WHERE court=?2 AND case_number=?3 AND party=?4 AND id!=?1",
            params![job.id, link.court, link.number, party],
        )?;
    }
    Ok(())
}

fn save_default_lawyer(db: &Connection, name: &str, time: f64) -> Result<()> {
    if meta::<String>(db, "lawyer_name")?.as_deref() != Some(name) {
        set_meta(db, "lawyer_name", name)?;
        db.execute(
            "UPDATE cases SET manual=1,next_check=?1 WHERE active=1 AND state!='other_counsel'
             AND (state!='done' OR next_check IS NOT NULL OR manual)",
            [time],
        )?;
    }
    Ok(())
}

fn hearing_cancelled(observed: &Observation, hearing: &Hearing) -> bool {
    if hearing.kind == "선고" {
        if observed.order() && crate::domain::day(observed.text("선고일자")) == hearing.day {
            return false;
        }
        if observed.cancelled_verdict_days.contains(&hearing.day) {
            return true;
        }
    }
    observed
        .cancelled_hearings
        .iter()
        .any(|change| change.matches(hearing))
}

fn managed_hearings(db: &Connection, case_id: &str) -> Result<Vec<(Event, Hearing)>> {
    let mut stmt = db.prepare(
        "SELECT * FROM events WHERE case_id=?1 AND NOT held AND signature NOT LIKE 'reminder|%'",
    )?;
    let events = stmt
        .query_map([case_id], event_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    events
        .into_iter()
        .map(|event| {
            let hearing = serde_json::from_str(&event.hearing)?;
            Ok((event, hearing))
        })
        .collect()
}

fn cancel_hearing_events(
    db: &Connection,
    case_id: &str,
    observed: &Observation,
    at: f64,
) -> Result<()> {
    let events = managed_hearings(db, case_id)?;
    let target: String = meta(db, "calendar_target")?.unwrap_or_default();
    let withdrawn = observed.suit_withdrawal_day();
    for (event, hearing) in events {
        let after_withdrawal = withdrawn.as_ref().is_some_and(|date| hearing.day > *date);
        let legacy_cancelled = serde_json::from_str::<Value>(&event.payload).is_ok_and(|payload| {
            payload["summary"]
                .as_str()
                .is_some_and(|title| title.starts_with("[취소·변경] "))
        });
        let still_scheduled = observed.hearings.iter().any(|current| {
            current.signature() == event.signature && current.clock == hearing.clock
        }) || hearing.kind == "선고"
            && observed.order()
            && crate::domain::day(observed.text("선고일자")) == hearing.day;
        if !after_withdrawal
            && !hearing_cancelled(observed, &hearing)
            && !observed.verdict_replaced_by_trial_notice(&hearing)
            && (!legacy_cancelled || still_scheduled)
        {
            continue;
        }
        if target.is_empty() {
            db.execute("DELETE FROM events WHERE id=?1", [&event.id])?;
        } else {
            db.execute(
                "UPDATE events SET signature='cancelled|' || id,held=1,delete_calendar=?1,
                next_sync=?2,last_error='',failures=0 WHERE id=?3",
                params![target, at, event.id],
            )?;
        }
    }
    Ok(())
}

fn sync_hearing_events(
    db: &Connection,
    case: &CaseJob,
    observed: &Observation,
    moment: chrono::DateTime<Tz>,
) -> Result<()> {
    let managed = managed_hearings(db, &case.id)?;
    let mut wanted: BTreeMap<_, _> = observed
        .calendar_hearings(moment)
        .into_iter()
        .map(|hearing| (hearing.signature(), hearing))
        .collect();
    for hearing in &observed.hearings {
        let signature = hearing.signature();
        if managed.iter().any(|(event, old)| {
            event.signature == signature
                || hearing.kind == "변론"
                    && old.day == hearing.day
                    && (old.clock.is_empty() || old.clock == hearing.clock)
                    && observed.verdict_replaced_by_trial_notice(old)
                || old.kind == hearing.kind
                    && hearing_cancelled(observed, old)
                    && hearing
                        .moment(moment.timezone())
                        .is_some_and(|at| at > moment)
        }) {
            wanted.insert(signature, hearing.clone());
        }
    }
    for hearing in wanted.into_values() {
        observe_event(db, case, hearing, observed, &managed, moment)?;
    }
    Ok(())
}

fn observe_event(
    db: &Connection,
    case: &CaseJob,
    mut hearing: Hearing,
    o: &Observation,
    managed: &[(Event, Hearing)],
    moment: chrono::DateTime<Tz>,
) -> Result<()> {
    let signature = hearing.signature();
    let at = stamp(moment);
    let mut existing = db
        .query_row(
            "SELECT * FROM events WHERE case_id=?1 AND signature=?2",
            params![case.id, signature],
            event_row,
        )
        .optional()?;
    if existing.is_none() && hearing.kind == "변론" {
        if let Some((event, _)) = managed.iter().find(|(_, old)| {
            old.day == hearing.day
                && (old.clock.is_empty() || old.clock == hearing.clock)
                && o.verdict_replaced_by_trial_notice(old)
        }) {
            existing = db
                .query_row(
                    "SELECT * FROM events WHERE id=?1 AND signature=?2 AND NOT held",
                    params![event.id, event.signature],
                    event_row,
                )
                .optional()?;
        }
    }
    if existing.is_none()
        && o.warnings.is_empty()
        && hearing
            .moment(moment.timezone())
            .is_some_and(|time| time > moment)
    {
        let incoming = o
            .hearings
            .iter()
            .filter(|current| {
                current.kind == hearing.kind
                    && current
                        .moment(moment.timezone())
                        .is_some_and(|time| time > moment)
                    && !managed
                        .iter()
                        .any(|(event, _)| event.signature == current.signature())
            })
            .count();
        if incoming == 1 {
            let mut previous = managed.iter().filter(|(event, old)| {
                old.kind == hearing.kind
                    && !o
                        .hearings
                        .iter()
                        .any(|current| current.signature() == event.signature)
                    && (hearing_cancelled(o, old)
                        || old
                            .moment(moment.timezone())
                            .is_some_and(|time| time > moment))
            });
            if let (Some((event, _)), None) = (previous.next(), previous.next()) {
                existing = db
                    .query_row(
                        "SELECT * FROM events WHERE id=?1 AND signature=?2 AND NOT held",
                        params![event.id, event.signature],
                        event_row,
                    )
                    .optional()?;
            }
        }
    }
    if let Some(event) = &existing {
        let previous: Hearing = serde_json::from_str(&event.hearing)?;
        if previous.day == hearing.day {
            if hearing.clock.is_empty() {
                hearing.clock = previous.clock;
            }
            if hearing.location.is_empty() {
                hearing.location = previous.location;
            }
        }
    }
    let Some(payload) = event_payload(
        &case.id,
        &case.court,
        &case.number,
        &case.party,
        &hearing,
        o,
        moment.timezone(),
    ) else {
        return Ok(());
    };
    write_event(
        db,
        case,
        &hearing,
        moment.timezone(),
        &hearing.signature(),
        payload,
        existing,
        at,
    )
}

fn observe_reminder(
    db: &Connection,
    case: &CaseJob,
    reminder: crate::domain::docket::Reminder,
    at: f64,
) -> Result<()> {
    let hearing = Hearing {
        day: reminder.date.to_string(),
        kind: reminder.kind.into(),
        clock: "08:00".into(),
        ..Default::default()
    };
    let zone = chrono_tz::Asia::Seoul;
    let Some(mut payload) = event_payload(
        &case.id,
        &case.court,
        &case.number,
        &case.party,
        &hearing,
        &Observation::default(),
        zone,
    ) else {
        return Ok(());
    };
    let description = payload["description"].as_str().unwrap_or_default();
    let basis = calendar_description(&reminder.basis.lines().map(String::from).collect::<Vec<_>>());
    payload["description"] = json!(format!("{description}<br><br>{basis}"));
    payload["location"] = json!("");
    let existing = db
        .query_row(
            "SELECT * FROM events WHERE case_id=?1 AND signature=?2",
            params![case.id, reminder.signature],
            event_row,
        )
        .optional()?;
    write_event(
        db,
        case,
        &hearing,
        zone,
        &reminder.signature,
        payload,
        existing,
        at,
    )?;
    if !reminder.source.is_empty() {
        db.execute("UPDATE events SET reminder_source=?1 WHERE case_id=?2 AND signature=?3 AND reminder_source!=?1",
            params![reminder.source,case.id,reminder.signature])?;
    }
    Ok(())
}

fn write_event(
    db: &Connection,
    case: &CaseJob,
    hearing: &Hearing,
    zone: Tz,
    signature: &str,
    payload: Value,
    existing: Option<Event>,
    at: f64,
) -> Result<()> {
    let Some(start) = hearing.moment(zone) else {
        return Ok(());
    };
    let text = serde_json::to_string(&payload)?;
    let digest = hash(&text);
    let hearing = serde_json::to_string(hearing)?;
    if let Some(event) = existing {
        if event.hash != digest || event.signature != signature || event.held {
            db.execute("UPDATE events SET signature=?1,hearing=?2,start_ts=?3,payload=?4,payload_hash=?5,next_sync=?6,last_error='',failures=0,held=0 WHERE id=?7",
                params![signature,hearing,stamp(start),text,digest,at,event.id])?;
        }
    } else {
        db.execute("INSERT INTO events(id,case_id,signature,hearing,start_ts,payload,payload_hash,next_sync) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![hex::encode(random::<16>()?),case.id,signature,hearing,stamp(start),text,digest,at])?;
    }
    Ok(())
}

fn log(db: &Connection, id: &str, at: f64, level: &str, message: &str) -> Result<()> {
    db.execute(
        "INSERT INTO logs(case_id,at,level,message) VALUES (?1,?2,?3,?4)",
        params![id, at, level, message],
    )?;
    db.execute(
        "DELETE FROM logs WHERE id<=(SELECT COALESCE(MAX(id),0)-5000 FROM logs)",
        [],
    )?;
    Ok(())
}

fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn append_text(value: &Value, text: &mut String) {
    match value {
        Value::Array(values) => values.iter().for_each(|item| append_text(item, text)),
        Value::Object(values) => values.values().for_each(|item| append_text(item, text)),
        Value::Null => {}
        Value::String(value) => {
            text.push(' ');
            text.push_str(value);
        }
        other => {
            text.push(' ');
            text.push_str(&other.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mediation_registers_before_judgment_and_schedules_its_hearing() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let ids = store.import(&[CaseInput {
            court: "가상지법".into(),
            case_number: "2026가단1".into(),
            party: "등록당사자".into(),
            representative: None,
        }])?;
        let at = now();
        let parent = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(parent.id, ids[0]);
        let related = Observation {
            mediation_cases: [crate::domain::CaseReference {
                court: parent.court.clone(),
                number: "2026머14".into(),
            }]
            .into(),
            higher_cases: [crate::domain::CaseReference {
                court: parent.court.clone(),
                number: "2026나14".into(),
            }]
            .into(),
            ..Default::default()
        };
        store.complete(&parent, related.clone(), at, &settings)?;
        let child = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(child.number, "2026머14");
        assert_eq!(child.party, parent.party);
        assert_eq!(child.court, parent.court);
        let hearing = Observation {
            hearings: vec![Hearing {
                day: local(at + 86400.0, settings.timezone)
                    .date_naive()
                    .to_string(),
                clock: "10:00".into(),
                kind: "조정기일".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        store.complete(&child, hearing, at, &settings)?;
        assert_eq!(store.events(&child.id)?.len(), 1);
        store.refresh(&parent.id)?;
        let repeated = store.claim_case(now().max(at), &settings)?.unwrap();
        assert_eq!(repeated.id, parent.id);
        store.complete(&repeated, related, at, &settings)?;
        store.write(|db| {
            let cases: u32 = db.query_row("SELECT count(*) FROM cases", [], |row| row.get(0))?;
            let links: u32 = db.query_row(
                "SELECT count(*) FROM case_links WHERE parent_id=?1 AND child_id=?2",
                params![parent.id, child.id],
                |row| row.get(0),
            )?;
            assert_eq!((cases, links), (2, 1));
            Ok(())
        })
    }

    #[test]
    fn editing_case_details_rechecks_the_new_key_and_keeps_calendar_events_separate() -> Result<()>
    {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let input =
            |court: &str, number: &str, party: &str, representative: Option<&str>| CaseInput {
                court: court.into(),
                case_number: number.into(),
                party: party.into(),
                representative: representative.map(str::to_owned),
            };
        let ids = store.import(&[
            input("가상지법", "2025가단10", "김가상", Some("이변호")),
            input("가상지법", "2025가단12", "중복당사자", None),
        ])?;
        let id = &ids[0];
        store.active(&ids[1], false)?;
        store.write(|db| {
            db.execute(
                "INSERT INTO case_links(parent_id,child_id) VALUES (?1,?2)",
                params![ids[0], ids[1]],
            )?;
            Ok(())
        })?;
        let at = now();
        let start = store.claim_case(at, &settings)?.unwrap();
        let observation = Observation {
            hearings: vec![Hearing {
                day: local(at + 86400.0, settings.timezone)
                    .date_naive()
                    .to_string(),
                clock: "10:00".into(),
                kind: "변론".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        store.complete(&start, observation.clone(), at, &settings)?;
        let original_event = store.claim_event(at)?.unwrap();
        store.event_synced(&original_event, at)?;
        assert!(matches!(
            store.edit_case(id, &input("가상지법", "2025가단12", "중복당사자", None))?,
            EditCase::Duplicate
        ));
        let current = input("가상지법", "2025가단10", "박가상", Some(""));
        store.refresh(id)?;
        let at = now();
        let stale = store.claim_case(at, &settings)?.unwrap();
        assert!(matches!(store.edit_case(id, &current)?, EditCase::Updated));
        assert!(matches!(
            store.edit_case(id, &current)?,
            EditCase::Unchanged
        ));
        let at = now();
        store.complete(&stale, observation.clone(), at, &settings)?;
        assert!(store.events(id)?.is_empty());
        assert!(store.claim_event(at)?.is_none());
        let job = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(job.party, "박가상");
        assert_eq!(job.lawyer_name, "");
        store.complete(&job, observation.clone(), at, &settings)?;
        let refreshed_event = store.claim_event(at)?.unwrap();
        assert_eq!(refreshed_event.id, original_event.id);
        assert!(refreshed_event.payload.contains("박가상"));
        store.event_synced(&refreshed_event, at)?;
        assert_eq!(
            store.case_workspace(id, settings.timezone)?.unwrap()["chain"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(matches!(
            store.edit_case(id, &input("다른법원", "2025나20", "박가상", None))?,
            EditCase::Updated
        ));
        assert!(store.events(id)?.is_empty());
        assert!(store.claim_event(at)?.is_none());
        assert_eq!(
            store.case_workspace(id, settings.timezone)?.unwrap()["chain"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let at = now();
        let job = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(job.court, "다른법원");
        assert_eq!(job.number, "2025나20");
        store.complete(&job, observation, at, &settings)?;
        let replacement = store.claim_event(at)?.unwrap();
        assert_ne!(replacement.id, original_event.id);
        let db = store.connection()?;
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM case_edit_history WHERE case_id=?1",
                [id],
                |r| r.get::<_, u32>(0)
            )?,
            2
        );
        assert!(db.query_row(
            "SELECT held FROM events WHERE id=?1",
            [original_event.id],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn bulk_refresh_reuses_the_worker_and_preserves_tracking_boundaries() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cases.sqlite3");
        let store = Store::open(&path)?;
        let settings = Settings::from_env()?;
        let at = now() + 1.0;
        let inputs: Vec<_> = (1..=8)
            .map(|number| CaseInput {
                court: "가상법원".into(),
                case_number: format!("2026가단{number}"),
                party: "가상당사자".into(),
                representative: None,
            })
            .collect();
        let ids = store.import(&inputs)?;
        store.write(|db| {
            db.execute("UPDATE cases SET state='monitoring',next_check=?1", [at + 4000.0])?;
            db.execute("UPDATE cases SET next_check=?1 WHERE id=?2", params![at,&ids[0]])?;
            let today = local(at,settings.timezone).date_naive().to_string();
            db.execute("UPDATE cases SET state='awaiting_order',verdict_count=?1,verdict_count_day=?2 WHERE id=?3",
                params![settings.verdict_checks_per_day,today,&ids[1]])?;
            db.execute("UPDATE cases SET state='done',snapshot=?1 WHERE id=?2",
                params![json!({"summary":{"판결 주문":"원고승"}}).to_string(),ids[3]])?;
            db.execute("UPDATE cases SET state='done',next_check=NULL,snapshot=?1 WHERE id=?2",
                params![json!({"summary":{"판결 주문":"원고승","확정 여부":"확정됨 (2026.11.10)"}}).to_string(),ids[5]])?;
            db.execute("UPDATE cases SET active=0 WHERE id=?1", [&ids[6]])?;
            db.execute("UPDATE cases SET state='other_counsel',active=0,next_check=NULL WHERE id=?1", [&ids[7]])?;
            Ok(())
        })?;

        let in_flight = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(in_flight.id, ids[0]);
        let started = store.bulk_refresh()?;
        assert_eq!((started.total, started.pending), (5, 5));
        store.complete(&in_flight, Observation::default(), at, &settings)?;
        let reopened = Store::open(&path)?;
        let reused = reopened.bulk_refresh()?;
        assert_eq!((reused.total, reused.pending, reused.checked), (5, 4, 1));
        assert_eq!(
            reopened.detail_refresh(&ids[2])?.unwrap()["reason"],
            "pending"
        );
        reopened.active(&ids[4], false)?;

        let mut claimed = BTreeSet::new();
        for _ in 0..3 {
            let job = reopened.claim_case(at, &settings)?.unwrap();
            assert!(claimed.insert(job.id.clone()));
            if job.id == ids[2] {
                reopened.fail_case(&job, "가상 조회 실패", at, &settings)?;
            } else {
                let warnings = if job.id == ids[3] {
                    vec!["가상 진행 내역 조회 오류".into()]
                } else {
                    vec![]
                };
                reopened.complete(
                    &job,
                    Observation {
                        warnings,
                        ..Default::default()
                    },
                    at,
                    &settings,
                )?;
            }
        }
        assert_eq!(claimed, ids[1..4].iter().cloned().collect());
        assert!(reopened.claim_case(at, &settings)?.is_none());
        let result = reopened.page("", 1, 10, CaseScope::All, settings.timezone, false)?;
        assert_eq!(
            result["bulk_refresh"],
            json!({"total":5,"pending":0,"checked":2,"partial":1,"failed":1,"skipped":1})
        );
        assert_eq!(reopened.bulk_refresh()?.total, 4);
        Ok(())
    }

    #[test]
    fn restores_masked_automatic_names_without_replacing_cases_or_events() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cases.sqlite3");
        let store = Store::open(&path)?;
        let cases = [
            ("가상지법", "2025가단42", "김의뢰인"),
            ("가상고법", "2025나43", "김OO"),
            ("가상대법원", "2025다44", "김◯◯"),
            ("가상고법", "2025나45", "김××"),
            ("가상고법", "2025나45", "김의뢰인"),
            ("가상고법", "2025나46", "이○○"),
            ("가상지법", "2025가단99", "이상담"),
            ("가상지법", "2025가단99", "박상담"),
            ("가상고법", "2025나98", "OO"),
        ]
        .into_iter()
        .map(|(court, number, party)| CaseInput {
            court: court.into(),
            case_number: number.into(),
            party: party.into(),
            representative: None,
        })
        .collect::<Vec<_>>();
        let ids = store.import(&cases)?;
        store.write(|db| {
            for (child, parent) in [(1,0),(2,1),(3,0),(8,6)] {
                db.execute(
                    "UPDATE cases SET higher_case_origin=?1,next_check=NULL WHERE id=?2",
                    params![format!("{} {}", cases[parent].court, cases[parent].case_number), ids[child]],
                )?;
            }
            db.execute("UPDATE cases SET active=0 WHERE id=?1", [&ids[2]])?;
            db.execute("DELETE FROM meta WHERE key='case_links_initialized'", [])?;
            db.execute(
                "INSERT INTO events (id,case_id,signature,hearing,start_ts,payload,payload_hash,next_sync)
                 VALUES ('saved-event',?1,'fixture','{}',0,'{}','saved',0)",
                [&ids[1]],
            )?;
            Ok(())
        })?;

        let store = Store::open(&path)?;
        let check = |store: &Store| -> Result<Vec<(String, String, bool, Option<f64>)>> {
            let db = store.connection()?;
            ids.iter()
                .map(|id| {
                    Ok(db.query_row(
                        "SELECT id,party,active,next_check FROM cases WHERE id=?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )?)
                })
                .collect()
        };
        let repaired = check(&store)?;
        assert_eq!(repaired[1].0, ids[1]);
        assert_eq!(repaired[1].1, "김의뢰인");
        assert!(repaired[1].3.is_some());
        assert_eq!(
            repaired[2],
            (ids[2].clone(), "김의뢰인".into(), false, None)
        );
        assert_eq!(repaired[3].1, "김××");
        assert_eq!(repaired[4].1, "김의뢰인");
        assert_eq!(repaired[5].1, "이○○");
        assert_eq!(repaired[8].1, "OO");
        assert_eq!(store.events(&ids[1])?[0]["id"], "saved-event");
        assert_eq!(check(&Store::open(&path)?)?, repaired);
        Ok(())
    }

    #[test]
    fn closed_case_followups_are_registered_once_and_stop_only_with_other_counsel() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let at = now() + 1.0;
        store.set_default_lawyer("김가상")?;
        let parent = &store.import(&[CaseInput {
            court: "가상지방법원".into(),
            case_number: "2025카단1".into(),
            party: "김의뢰".into(),
            representative: None,
        }])?[0];
        store.write(|db| {
            let previous = json!({"summary":{"판결 주문":"기각"},
                "progress":[{"day":"2025-02-01","content":"즉시항고장 제출","result":""}]});
            db.execute(
                "UPDATE cases SET state='done',snapshot=?1,next_check=NULL WHERE id=?2",
                params![previous.to_string(), parent],
            )?;
            Ok(())
        })?;
        assert!(store.claim_case(at, &settings)?.is_none());
        store.initialize_higher_case_checks(at, &settings)?;
        store.initialize_higher_case_checks(at + 30.0, &settings)?;
        let lookup = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(&lookup.id, parent);
        let complaint = crate::domain::CaseReference {
            court: "가상고등법원".into(),
            number: "2025라2".into(),
        };
        let supreme = crate::domain::CaseReference {
            court: "가상대법원".into(),
            number: "2025마3".into(),
        };
        let transfer = Observation {
            summary: [
                ("판결 주문".into(), "기각".into()),
                ("확정 여부".into(), "확정됨 (2025.02.01)".into()),
            ]
            .into(),
            counsel: Some(crate::domain::docket::counsel::Counsel {
                name: "김가상".into(),
                role: "피신청인".into(),
                client: "박의뢰".into(),
                firm: String::new(),
            }),
            higher_cases: [complaint.clone()].into(),
            ..Default::default()
        };
        store.complete(&lookup, transfer.clone(), at, &settings)?;
        store.refresh(parent)?;
        // Keep the parent's repeat check before the child's first check on the test clock.
        store.write(|db| {
            db.execute(
                "UPDATE cases SET next_check=?1 WHERE id=?2",
                params![at - 1.0, parent],
            )?;
            Ok(())
        })?;
        let next = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(&next.id, parent);
        store.complete(&next, transfer, at, &settings)?;
        let lookup = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(lookup.number, complaint.number);
        assert_eq!(lookup.party, "김의뢰");
        assert_eq!(lookup.tracked_party, "박의뢰");
        let id = lookup.id.clone();
        let hearing = Hearing {
            day: local(at + 86400.0, settings.timezone)
                .date_naive()
                .to_string(),
            clock: "10:00".into(),
            kind: "심문".into(),
            ..Default::default()
        };
        store.complete(
            &lookup,
            Observation {
                hearings: vec![hearing],
                ..Default::default()
            },
            at,
            &settings,
        )?;
        assert_eq!(
            store.page("", 1, 10, CaseScope::Ongoing, settings.timezone, false)?["total"],
            1
        );
        assert_eq!(store.events(&id)?.len(), 1);
        store.refresh(&id)?;
        let lookup = store.claim_case(now().max(at), &settings)?.unwrap();
        let second_transfer = Observation {
            summary: [
                ("판결 주문".into(), "항고 기각".into()),
                ("확정 여부".into(), "확정됨 (2025.02.10)".into()),
            ]
            .into(),
            higher_cases: [supreme.clone()].into(),
            party_attorneys: Some(["김가상".into(), "박가상".into()].into()),
            ..Default::default()
        };
        store.complete(&lookup, second_transfer, at, &settings)?;
        let lookup = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(lookup.number, supreme.number);
        assert_eq!(lookup.party, "김의뢰");
        assert_eq!(lookup.tracked_party, "박의뢰");
        let supreme_id = lookup.id.clone();
        store.complete(
            &lookup,
            Observation {
                party_attorneys: Some(["박가상".into()].into()),
                ..Default::default()
            },
            at,
            &settings,
        )?;
        assert!(!store.active(&supreme_id, true)?);
        assert_eq!(store.detail_refresh(&supreme_id)?.unwrap()["queued"], false);
        assert!(store.claim_case(at + 86400.0, &settings)?.is_none());
        let result = store.page("", 1, 10, CaseScope::Finished, settings.timezone, false)?;
        assert_eq!(result["total"], 3);
        let child = result["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == supreme_id)
            .unwrap();
        assert_eq!(child["state"], "other_counsel");
        assert_eq!(child["higher_case_origin"], "가상고등법원 2025라2");
        assert_eq!(child["active"], 0);
        assert!(child["next_check"].is_null());
        assert_eq!(result["metrics"]["ongoing"], 0);
        Ok(())
    }

    #[test]
    fn bulk_counsel_is_a_default_and_unmatched_cases_keep_their_input() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let cases: Vec<_> = (1..=3)
            .map(|n| CaseInput {
                court: "가상법원".into(),
                case_number: format!("2026가단{n}"),
                party: format!("가상당사자{n}"),
                representative: (n == 3).then(|| "다른변호사".into()),
            })
            .collect();
        let ids = store.import(&cases)?;
        assert!(store.set_representative(&ids[0], "김가상", false)?);
        assert_eq!(store.meta::<String>("lawyer_name")?, None);
        assert!(store.set_representative(&ids[0], "김가상", true)?);
        assert_eq!(
            store.meta::<String>("lawyer_name")?.as_deref(),
            Some("김가상")
        );
        let page = store.page("", 1, 10, CaseScope::All, chrono_tz::Asia::Seoul, false)?;
        let find = |index: usize| {
            page["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == ids[index])
                .unwrap()
        };
        for index in [0, 1] {
            let row = find(index);
            assert_eq!(row["lawyer_name"], "김가상");
            assert_eq!(row["representative"], "");
            assert!(row["observed"]["counsel"].is_null());
            assert_eq!(row["refresh_pending"], true);
        }
        assert_eq!(find(2)["lawyer_name"], "다른변호사");
        assert_eq!(find(2)["refresh_pending"], true);

        store.active(&ids[1], false)?;
        store.write(|db| {
            db.execute("UPDATE cases SET manual=0", [])?;
            Ok(())
        })?;
        store.set_default_lawyer("이가상")?;
        let page = store.page("", 1, 10, CaseScope::All, chrono_tz::Asia::Seoul, false)?;
        let find = |index: usize| {
            page["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == ids[index])
                .unwrap()
        };
        assert_eq!(find(0)["lawyer_name"], "이가상");
        assert_eq!(find(0)["refresh_pending"], true);
        assert_eq!(find(1)["lawyer_name"], "이가상");
        assert_eq!(find(1)["refresh_pending"], false);
        assert_eq!(find(2)["lawyer_name"], "다른변호사");
        assert_eq!(find(2)["refresh_pending"], true);
        Ok(())
    }

    #[test]
    fn directly_registered_cases_stop_for_other_counsel_and_allow_one_off_updates() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let at = now() + 2.0;
        store.set_default_lawyer("김가상")?;
        let id = &store.import(&[CaseInput {
            court: "가상지법".into(),
            case_number: "2026가단105".into(),
            party: "가상의뢰인".into(),
            representative: Some("박가상".into()),
        }])?[0];
        let old = crate::domain::Progress {
            day: "2026-11-21".into(),
            content: "사건 접수".into(),
            result: String::new(),
            action: String::new(),
        };
        let found = Observation {
            progress: Some(vec![old.clone()]),
            party_attorneys: Some(["박가상".into()].into()),
            ..Default::default()
        };
        let job = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(job.lawyer_name, "박가상");
        store.complete(&job, found, at, &settings)?;
        assert_eq!(
            store.logs(None)?.unwrap()[0]["message"],
            "2026가단105 정보 조회 완료 · 다른 대리인이 확인되어 자동 조회를 종료했습니다."
        );
        assert_eq!(store.detail_refresh(id)?.unwrap()["queued"], false);
        store.initialize_registered_counsel_checks(at + 1.0)?;
        assert!(store.claim_case(at + 86400.0, &settings)?.is_none());
        let stopped = || store.page("", 1, 10, CaseScope::Finished, settings.timezone, false);
        assert_eq!(stopped()?["cases"][0]["state"], "other_counsel");
        assert_eq!(stopped()?["cases"][0]["higher_case_origin"], "");
        assert!(store.refresh(id)?);
        let job = store.claim_case(now().max(at + 1.0), &settings)?.unwrap();
        let updates = Observation {
            progress: Some(vec![
                crate::domain::Progress {
                    day: "2026-11-22".into(),
                    content: "준비서면 제출".into(),
                    result: String::new(),
                    action: "3".into(),
                },
                old,
            ]),
            hearings: vec![Hearing {
                day: local(at + 172800.0, settings.timezone)
                    .date_naive()
                    .to_string(),
                clock: "10:00".into(),
                kind: "변론".into(),
                ..Default::default()
            }],
            party_attorneys: Some(["김가상".into()].into()),
            ..Default::default()
        };
        store.complete(&job, updates, at + 1.0, &settings)?;
        assert_eq!(
            store.logs(None)?.unwrap()[0]["message"],
            "2026가단105 정보 조회 완료(새 정보 2건) · 종료된 사건의 진행 내역을 수동으로 확인했습니다."
        );
        let row = &stopped()?["cases"][0];
        assert_eq!(row["state"], "other_counsel");
        assert_eq!(row["active"], 0);
        assert!(row["next_check"].is_null());
        assert_eq!(row["observed"]["progress"][0]["content"], "준비서면 제출");
        assert_eq!(row["observed"]["manual_progress_updates"], json!([0]));
        assert!(store.events(id)?.is_empty());
        assert!(store.refresh(id)?);
        let job = store.claim_case(now().max(at + 2.0), &settings)?.unwrap();
        store.fail_case(&job, "가상 조회 실패", at + 2.0, &settings)?;
        assert_eq!(stopped()?["cases"][0]["last_error"], "가상 조회 실패");
        assert!(store.claim_case(at + 86400.0, &settings)?.is_none());
        Ok(())
    }

    #[test]
    fn closed_cases_keep_four_daily_checks_until_the_court_confirms_finality() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let at = |time: &str| {
            chrono::DateTime::parse_from_rfc3339(&format!("2026-11-29T{time}:00+09:00"))
                .unwrap()
                .timestamp() as f64
        };
        let id = store
            .import(&[CaseInput {
                court: "가상법원".into(),
                case_number: "2026가단1".into(),
                party: "가상당사자".into(),
                representative: None,
            }])?
            .remove(0);
        let mut observed = Observation {
            summary: [
                ("판결 주문".into(), "원고일부승".into()),
                ("선고일자".into(), "2026.11.25".into()),
            ]
            .into(),
            ..Observation::default()
        };
        store.write(|db| {
            db.execute(
                "UPDATE cases SET state='done',snapshot=?1,next_check=NULL WHERE id=?2",
                params![serde_json::to_string(&observed)?, id],
            )?;
            Ok(())
        })?;
        store.initialize_regular_polling(at("09:00"), &settings)?;
        let check = |time: &str, observation: Observation| -> Result<()> {
            let moment = at(time);
            let job = store
                .claim_case(moment, &settings)?
                .expect("scheduled court check");
            store.complete(&job, observation, moment, &settings)
        };
        check("09:00", observed.clone())?;
        assert!(store.claim_case(at("10:59"), &settings)?.is_none());
        let general = json!({"dlt_btprtCttLst":[{"btprtDvsNm":"원고",
            "btprtNm":"가상당사자","adjdocRchYmd":"20261128"}]});
        observed.docket = Some(
            crate::domain::docket::Docket::observe(&general, None, "가상당사자", "원고", "민사").0,
        );
        check("11:00", observed.clone())?;
        let events = store.events(&id)?;
        let appeal = events
            .iter()
            .find(|event| event["signature"] == "reminder|file-appeal")
            .unwrap();
        let payload: Value = serde_json::from_str(appeal["payload"].as_str().unwrap())?;
        assert_eq!(payload["start"]["dateTime"], "2026-12-14T08:00:00+09:00");
        check("14:00", observed.clone())?;
        observed
            .summary
            .insert("확정 여부".into(), "확정됨 (2026.11.29)".into());
        check("17:00", observed)?;
        let page = store.page("", 1, 10, CaseScope::Finished, settings.timezone, false)?;
        assert!(page["cases"][0]["next_check"].is_null());
        assert_eq!(
            store
                .events(&id)?
                .iter()
                .filter(|event| event["signature"] == "reminder|file-appeal")
                .count(),
            1
        );
        assert!(store.claim_case(at("20:00"), &settings)?.is_none());
        Ok(())
    }

    #[test]
    fn trial_notice_updates_the_existing_calendar_event_and_judgment_stage() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let id = store
            .import(&[CaseInput {
                court: "가상법원".into(),
                case_number: "2026가단1".into(),
                party: "가상당사자".into(),
                representative: None,
            }])?
            .remove(0);
        let at =
            chrono::DateTime::parse_from_rfc3339("2026-12-16T10:48:00+09:00")?.timestamp() as f64;
        let complete = |observed| -> Result<()> {
            store.write(|db| {
                db.execute("UPDATE cases SET next_check=0 WHERE id=?1", [&id])?;
                Ok(())
            })?;
            let job = store.claim_case(at, &settings)?.unwrap();
            store.complete(&job, observed, at, &settings)
        };
        let scheduled = json!({"hearings":[{"day":"2027-02-23","kind":"선고","clock":"10:20","location":"법정 제404호"}]});
        complete(Observation::read(&scheduled.to_string())?)?;
        let original = store.claim_event(at)?.unwrap();
        store.event_synced(&original, at)?;

        let mut corrected = scheduled;
        corrected["no_hearing_cancelled_through"] = json!("2026-12-22");
        corrected["progress"] = json!([
            {"day":"2026-12-16","content":"무변론판결선고기일취소통지서 송달","action":"4","result":""},
            {"day":"2026-12-16","content":"변론기일통지서 송달","action":"4","result":""}
        ]);
        complete(Observation::read(&corrected.to_string())?)?;
        let event = store.claim_event(at)?.unwrap();
        assert_eq!(event.id, original.id);
        assert_eq!(event.signature, "2027-02-23|변론|10:20");
        assert!(event.delete_calendar.is_empty());
        assert_eq!(store.events(&id)?.len(), 1);

        let observed = Observation::read(&corrected.to_string())?;
        let moment = local(at, settings.timezone);
        assert_eq!(
            observed.judgment_stage("2026-12-16", observed.next(moment), ""),
            crate::domain::JudgmentStage::BeforeVerdict
        );
        assert_eq!(
            observed.judgment_stage("2027-02-24", None, "2027-02-23"),
            crate::domain::JudgmentStage::BeforeVerdict
        );
        Ok(())
    }

    #[test]
    fn removes_only_hearings_after_confirmed_withdrawal_on_update_and_lookup() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let ids = store.import(&["2026가합1", "2026가합2"].map(|number| CaseInput {
            court: "가상법원".into(),
            case_number: number.into(),
            party: "가상당사자".into(),
            representative: None,
        }))?;
        let at = now();
        let hearing = |day: &str| Hearing {
            day: day.into(),
            kind: "변론".into(),
            clock: "10:50".into(),
            ..Default::default()
        };
        let closing = json!({"summary":{"판결 주문":"소취하","선고일자":"2026.11.10"},
            "hearings":[hearing("2026-12-10")]});
        store.write(|db| {
            calendar_target(db, "example-calendar")?;
            db.execute("UPDATE cases SET state='done',next_check=NULL,snapshot=?1 WHERE id=?2", params![closing.to_string(),ids[0]])?;
            for id in &ids {
                for date in ["2026-11-05", "2026-11-10", "2026-12-10"] {
                    let event = hearing(date);
                    db.execute("INSERT INTO events(id,case_id,signature,hearing,start_ts,payload,payload_hash,synced_hash,next_sync)
                        VALUES (?1,?2,?3,?4,?5,'{}','synced','synced',?5)",
                        params![format!("{id}-{date}"),id,event.signature(),serde_json::to_string(&event)?,at])?;
                }
            }
            Ok(())
        })?;
        assert!(Store::calendar_idle(
            &store.connection()?,
            at,
            "example-calendar"
        )?);
        assert!(!Store::calendar_idle(
            &store.connection()?,
            at,
            "new-calendar"
        )?);
        store.reconcile_saved_calendar_cancellations(at)?;
        assert!(!Store::calendar_idle(
            &store.connection()?,
            at,
            "example-calendar"
        )?);
        let deletion = store.claim_event(at)?.unwrap();
        assert!(Store::calendar_idle(
            &store.connection()?,
            at,
            "example-calendar"
        )?);
        assert_eq!(deletion.id, format!("{}-2026-12-10", ids[0]));
        assert_eq!(deletion.delete_calendar, "example-calendar");
        store.event_synced(&deletion, at)?;
        assert!(store.claim_event(at)?.is_none());

        let job = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(job.id, ids[1]);
        store.complete(
            &job,
            Observation::read(&closing.to_string())?,
            at,
            &settings,
        )?;
        let deletion = store.claim_event(at)?.unwrap();
        assert_eq!(deletion.id, format!("{}-2026-12-10", ids[1]));
        store.event_synced(&deletion, at)?;
        assert!(store.claim_event(at)?.is_none());
        for id in &ids {
            assert_eq!(store.events(id)?.len(), 2);
        }
        let month = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert_eq!(store.workspace_calendar(month, false)?["items"], json!([]));
        Ok(())
    }

    #[test]
    fn saved_calendar_cancellations_keep_the_original_calendar_target() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cases.sqlite3");
        let store = Store::open(&path)?;
        let id = store
            .import(&[CaseInput {
                court: "가상법원".into(),
                case_number: "2026가단1".into(),
                party: "가상당사자".into(),
                representative: None,
            }])?
            .remove(0);
        let at = now();
        store.write(|db| {
            calendar_target(db, "original-calendar")?;
            for (event_id, signature, title) in [
                ("cancelled-hearing", "2026-12-01|선고", "[취소·변경] 선고"),
                ("active-hearing", "2026-12-02|변론|10:00", "변론"),
            ] {
                db.execute("INSERT INTO events(id,case_id,signature,hearing,start_ts,payload,payload_hash,synced_hash,next_sync)
                    VALUES (?1,?2,?3,'{}',?4,?5,'synced','synced',?4)",
                    params![event_id,id,signature,at,json!({"summary":title}).to_string()])?;
            }
            Ok(())
        })?;
        store.reconcile_saved_calendar_cancellations(at)?;
        let reopened = Store::open(&path)?;
        reopened.set_meta("calendar_target", "another-calendar")?;
        assert!(reopened.claim_event(at)?.is_none());
        reopened.set_meta("calendar_target", "original-calendar")?;
        let delete = reopened.claim_event(at)?.unwrap();
        assert_eq!(delete.id, "cancelled-hearing");
        assert_eq!(delete.delete_calendar, "original-calendar");
        reopened.event_synced(&delete, at)?;
        assert!(reopened.claim_event(at)?.is_none());
        assert_eq!(reopened.events(&id)?[0]["id"], "active-hearing");
        Ok(())
    }

    #[test]
    fn calendar_follow_ups_keep_reminders_separate_from_rescheduled_hearings() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let at =
            chrono::DateTime::parse_from_rfc3339("2026-11-29T09:00:00+09:00")?.timestamp() as f64;
        let id = store
            .import(&[CaseInput {
                court: "가상법원".into(),
                case_number: "2026나1".into(),
                party: "가상당사자".into(),
                representative: Some("김가상".into()),
            }])?
            .remove(0);
        assert_eq!(
            store.export()?["cases"][0]["query"]["representative"],
            "김가상"
        );
        let general = json!({"dlt_aplntCttLst":[{"btprtDvsNm":"원고"}],
            "dlt_agntCttLst":[{"agntDvsNm":"원고 소송대리인","agntNm":"김가상"}]});
        let progress = json!({"dlt_csProgCtt":[
            {"progYmd":"20261109","progCtt":"원고 소송대리인 김가상에게 항소기록접수통지서 송달","progRslt":"2026.11.10 도달"},
            {"progYmd":"20261125","progCtt":"원고 소송대리인 김가상에게 보정명령 송달","progRslt":"2026.11.28 도달"},
            {"progYmd":"20261127","progCtt":"피고 준비서면 제출"}
        ]});
        let (docket, filing_dates) = crate::domain::docket::Docket::observe(
            &general,
            Some(&progress),
            "가상당사자",
            "원고",
            "민사",
        );
        let counsel = crate::domain::docket::counsel::identify(
            &general,
            "김가상",
            "가상당사자",
            "원고",
            false,
        );
        let observed = |upcoming: &str, filings: BTreeSet<String>| Observation {
            case_category: "민사".into(),
            docket: Some(docket.clone()),
            counsel: counsel.clone(),
            opponent_filings: filings,
            hearings: ["2026-11-20", upcoming]
                .into_iter()
                .map(|day| Hearing {
                    day: day.into(),
                    clock: "14:00".into(),
                    kind: "변론".into(),
                    ..Hearing::default()
                })
                .collect(),
            ..Observation::default()
        };
        let complete = |at, observed| -> Result<()> {
            store.write(|db| {
                db.execute("UPDATE cases SET next_check=0 WHERE id=?1", [&id])?;
                Ok(())
            })?;
            let job = store.claim_case(at, &settings)?.expect("queued case");
            store.complete(&job, observed, at, &settings)
        };
        let read = |signature: &str| -> Result<(Value, Value)> {
            let event = store
                .events(&id)?
                .into_iter()
                .find(|row| {
                    row["signature"]
                        .as_str()
                        .is_some_and(|value| value.starts_with(signature))
                })
                .expect("calendar event");
            let payload = serde_json::from_str(event["payload"].as_str().unwrap())?;
            Ok((event["id"].clone(), payload))
        };

        complete(at, observed("2026-12-09", filing_dates))?;
        assert_eq!(store.events(&id)?.len(), 3);
        let (correction, payload) = read("reminder|correction")?;
        assert_eq!(payload["start"]["dateTime"], "2026-12-05T08:00:00+09:00");
        let (appeal, payload) = read("reminder|appeal")?;
        assert_eq!(payload["start"]["dateTime"], "2026-12-21T08:00:00+09:00");
        let (hearing, payload) = read("2026-12-09|변론")?;
        assert!(payload["description"]
            .as_str()
            .unwrap()
            .contains("상대측 준비서면 제출됨"));

        complete(at + 60.0, observed("2026-12-10", BTreeSet::new()))?;
        assert_eq!(store.events(&id)?.len(), 3);
        assert_eq!(read("reminder|correction")?.0, correction);
        assert_eq!(read("reminder|appeal")?.0, appeal);
        let (moved, payload) = read("2026-12-10|변론")?;
        assert_eq!(moved, hearing);
        assert!(payload["description"]
            .as_str()
            .unwrap()
            .contains("상대측 준비서면 제출됨"));
        Ok(())
    }
    use crate::domain::UNKNOWN;

    #[test]
    fn reopens_saved_no_hearing_cancellations_and_queues_active_cases() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let date = "2026-01-31";
        let ids = store.import(
            &(1..=5)
                .map(|n| CaseInput {
                    court: "가상법원".into(),
                    case_number: format!("2024가단{n}"),
                    party: "가상당사자".into(),
                    representative: None,
                })
                .collect::<Vec<_>>(),
        )?;
        let saved = [
            (
                "done",
                true,
                json!({"summary":{"판결 주문":"무변론판결취소","선고일자":date}}),
            ),
            (
                "done",
                false,
                json!({"summary":{"판결 주문":"종국 : 무변론판결취소","선고일자":date}}),
            ),
            (
                "awaiting_order",
                true,
                json!({"progress":[{"day":date,"content":"판결선고기일 (10:00)","result":"무변론판결취소"}]}),
            ),
            (
                "done",
                true,
                json!({"summary":{"판결 주문":"원고일부승","선고일자":"2026-02-05"},"progress":[{"day":date,"content":"판결선고기일 (10:00)","result":"무변론판결취소"}]}),
            ),
            (
                "awaiting_order",
                true,
                json!({"summary":{"선고일자":"2026-01-15"},"hearings":[{"kind":"선고","day":"2026-01-15"}],
                    "cancelled_hearings":[{"day":date,"kind":"선고"}],"cancelled_verdict_days":[date]}),
            ),
        ];
        store.write(|db| {
            for (id, (state, active, snapshot)) in ids.iter().zip(saved) {
                db.execute("UPDATE cases SET state=?1,active=?2,snapshot=?3,verdict_day=?4,next_check=NULL WHERE id=?5",
                    params![state,active,snapshot.to_string(),date,id])?;
            }
            Ok(())
        })?;
        let at = now();
        store.resume_no_hearing_cancelled_cases(at, &settings)?;
        store.resume_no_hearing_cancelled_cases(at + 10.0, &settings)?;
        let cases = store.page("", 1, 10, CaseScope::All, settings.timezone, false)?;
        let rows = cases["cases"].as_array().unwrap();
        let row = |i: usize| rows.iter().find(|r| r["id"] == ids[i]).unwrap();
        for index in 0..3 {
            assert_eq!(row(index)["state"], "monitoring");
            assert_eq!(row(index)["judgment_stage"], "before_verdict");
            assert_eq!(row(index)["verdict_day"], "");
        }
        assert_eq!(row(0)["next_check"], at);
        assert!(row(1)["next_check"].is_null());
        assert_eq!(row(2)["next_check"], at);
        assert_eq!(row(3)["state"], "done");
        assert_eq!(row(3)["judgment_stage"], "decided");
        assert_eq!(row(4)["state"], "monitoring");
        assert_eq!(row(4)["judgment_stage"], "before_verdict");
        assert_eq!(row(4)["next_check"], at);
        assert!(row(4)["next_hearing"].is_null());
        Ok(())
    }

    #[test]
    fn case_scopes_follow_confirmed_orders_before_search_and_pagination() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let ids = store.import(
            &(1..=4)
                .map(|number| CaseInput {
                    court: "가상법원".into(),
                    case_number: format!("2024가단{number}"),
                    party: "가상당사자".into(),
                    representative: None,
                })
                .collect::<Vec<_>>(),
        )?;
        let saved = [
            json!({"summary":{"판결 주문":"판결선고"}}),
            json!({"summary":{"판결 주문":"청구를 기각한다."}}),
            json!({"case_category":"민사","hearings":[{"day":"2026-01-31","kind":"선고","result":"종국 : 원고일부승"}]}),
            json!({}),
        ];
        store.write(|db| {
            for (id, snapshot) in ids.iter().zip(&saved) {
                db.execute(
                    "UPDATE cases SET snapshot=?1,state='awaiting_order' WHERE id=?2",
                    params![snapshot.to_string(), id],
                )?;
            }
            Ok(())
        })?;
        store.active(&ids[2], false)?;
        let zone = chrono_tz::Asia::Seoul;
        let ongoing = store.page("가상당사자", 1, 10, CaseScope::Ongoing, zone, false)?;
        let ongoing_ids: BTreeSet<_> = ongoing["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(ongoing_ids, [&ids[0], &ids[3]].map(String::as_str).into());
        assert_eq!(ongoing["scope_total"], 2);
        assert_eq!(ongoing["metrics"]["waiting"], 2);
        let finished = store.page("가상당사자", 9, 1, CaseScope::Finished, zone, false)?;
        assert_eq!(finished["total"], 2);
        assert_eq!(finished["scope_total"], 2);
        assert_eq!(finished["page"], 2);
        assert_eq!(finished["cases"].as_array().unwrap().len(), 1);
        let found = store.page("원고일부승", 1, 10, CaseScope::Finished, zone, false)?;
        assert_eq!(found["total"], 1);
        assert_eq!(found["cases"][0]["id"], ids[2]);
        assert_eq!(found["cases"][0]["judgment_stage"], "decided");
        let hidden = store.page("원고일부승", 1, 10, CaseScope::Ongoing, zone, false)?;
        assert_eq!(hidden["total"], 0);
        Ok(())
    }

    #[test]
    fn completed_case_can_refresh_appeal_and_finality_on_demand() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let ids = store.import(&[CaseInput {
            court: "가상법원".into(),
            case_number: "2024가단10".into(),
            party: "가상당사자".into(),
            representative: None,
        }])?;
        let id = &ids[0];
        let at = now();
        let job = store.claim_case(at, &settings)?.expect("new case queued");
        let decided = Observation {
            summary: [
                ("판결 주문".into(), "청구를 기각한다.".into()),
                ("선고일자".into(), "2026.01.31".into()),
            ]
            .into(),
            ..Default::default()
        };
        store.complete(&job, decided, at, &settings)?;
        assert_eq!(
            store.logs(None)?.unwrap()[0]["message"],
            "2024가단10 정보 조회 완료(새 정보 1건) · 주문 확인"
        );
        assert_eq!(store.detail_refresh(id)?.unwrap()["reason"], "requested");
        assert_eq!(store.detail_refresh(id)?.unwrap()["reason"], "pending");

        let at = now();
        let job = store
            .claim_case(at, &settings)?
            .expect("completed case queued");
        let refreshed = Observation {
            summary: [
                ("판결 주문".into(), UNKNOWN.into()),
                ("상소제기 여부".into(), "제기됨".into()),
                ("상소사건번호".into(), "2026나10".into()),
                ("확정 여부".into(), "확정됨 (2026.02.27)".into()),
            ]
            .into(),
            ..Default::default()
        };
        store.complete(&job, refreshed, at, &settings)?;
        let page = store.page("", 1, 10, CaseScope::All, settings.timezone, false)?;
        let row = &page["cases"][0];
        let summary = &row["observed"]["summary"];
        assert_eq!(row["judgment_stage"], "decided");
        assert!(row["next_check"].is_null());
        assert_eq!(summary["판결 주문"], "청구를 기각한다.");
        assert_eq!(summary["선고일자"], "2026.01.31");
        assert_eq!(summary["상소사건번호"], "2026나10");
        assert_eq!(summary["확정 여부"], "확정됨 (2026.02.27)");
        assert_eq!(store.detail_refresh(id)?.unwrap()["reason"], "finalized");
        assert_eq!(row["finalized"], true);
        assert!(store.active(id, false)?);
        assert!(store.active(id, true)?);
        assert!(store.set_representative(id, "가상변호사", false)?);
        assert_eq!(store.bulk_refresh()?.total, 0);

        store.write(|db| {
            // Simulate a refresh queued by opening the detail view on the old version.
            db.execute(
                "UPDATE cases SET manual=1,next_check=?1,detail_refresh_at=?1 WHERE id=?2",
                params![at, id],
            )?;
            db.execute("INSERT INTO case_bulk_refresh(case_id) VALUES (?1)", [id])?;
            Ok(())
        })?;
        store.clear_finalized_automatic_checks()?;
        assert_eq!(store.bulk_refresh()?.pending, 0);
        assert!(store.claim_case(now(), &settings)?.is_none());
        store.set_refresh_policy(
            RefreshPolicy::Sequential {
                seconds: Some(5),
                minutes: 1,
            },
            now(),
        )?;
        assert!(store.claim_case(now(), &settings)?.is_none());

        assert!(store.refresh(id)?);
        store.clear_finalized_automatic_checks()?;
        let at = now();
        let job = store
            .claim_case(at, &settings)?
            .expect("manual refresh queued");
        store.fail_case(&job, "일시적인 조회 실패", at, &settings)?;
        let page = store.page("", 1, 10, CaseScope::All, settings.timezone, false)?;
        assert!(page["cases"][0]["next_check"].is_null());
        assert_eq!(page["cases"][0]["last_error"], "일시적인 조회 실패");
        Ok(())
    }
}
