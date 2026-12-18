// Keep policy-dependent state (active, other_counsel, leases, etc.) live in cases.
// Only the expensive snapshot-derived values belong in this disposable index.
use super::{append_text, category, fold, meta, set_meta, Observation};
use anyhow::Result;
use chrono::DateTime;
use chrono_tz::{Asia::Seoul, Tz};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde_json::Value;

fn searchable(court: &str, number: &str, party: &str, snapshot: &str) -> String {
    let raw: Value = serde_json::from_str(snapshot).unwrap_or_default();
    let mut text = format!(
        "{court} {number} {party} {} {}",
        raw["case_category"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| category(number, "")),
        raw["party_role"].as_str().unwrap_or("")
    );
    for key in ["summary", "hearings", "progress"] {
        append_text(&raw[key], &mut text);
    }
    fold(&text)
}

const STALE: &str = "FROM cases c LEFT JOIN case_listing l ON l.case_id=c.id
    WHERE l.case_id IS NULL OR l.through_ms < ?1 OR l.computed_ms > ?1";

fn rebuild(db: &Connection, moment: DateTime<Tz>, generation: &str) -> Result<()> {
    // Normalize can promote results on the date they take effect (Korean time).
    // The display zone also determines when an untimed hearing leaves the list.
    let reset = meta::<String>(db, "listing_generation")?.as_deref() != Some(generation);
    let sql = if reset {
        "SELECT id,court,case_number,party,snapshot FROM cases".to_owned()
    } else {
        format!("SELECT id,court,case_number,party,snapshot FROM cases WHERE id IN (SELECT c.id {STALE})")
    };
    let mut input = db.prepare(&sql)?;
    let mut output = db.prepare("INSERT INTO case_listing(case_id,finished,upcoming,computed_ms,through_ms,search_text)
        VALUES (?1,?2,?3,?4,?5,?6)
        ON CONFLICT(case_id) DO UPDATE SET finished=excluded.finished,upcoming=excluded.upcoming,
        computed_ms=excluded.computed_ms,through_ms=excluded.through_ms,search_text=excluded.search_text
        WHERE finished!=excluded.finished OR upcoming IS NOT excluded.upcoming OR through_ms!=excluded.through_ms
        OR computed_ms>excluded.computed_ms OR search_text!=excluded.search_text")?;
    let ms = moment.timestamp_millis();
    // Finish selecting dirty IDs before touching the index used by that query.
    let mut rows = if reset {
        input.query([])?
    } else {
        input.query([ms])?
    };
    while let Some(row) = rows.next()? {
        let snapshot: String = row.get(4)?;
        let observed = Observation::read(&snapshot).unwrap_or_default();
        let next = observed.next(moment);
        let key = next.map(|h| format!("{}T{}", h.day, h.clock));
        let through = next
            .filter(|h| !h.clock.is_empty())
            .and_then(|h| h.moment(moment.timezone()))
            .map_or(i64::MAX, |t| t.timestamp_millis());
        let search = searchable(
            &row.get::<_, String>(1)?,
            &row.get::<_, String>(2)?,
            &row.get::<_, String>(3)?,
            &snapshot,
        );
        output.execute(params![
            row.get::<_, String>(0)?,
            observed.order(),
            key,
            ms,
            through,
            search
        ])?;
    }
    if reset {
        set_meta(db, "listing_generation", generation)?;
    }
    Ok(())
}

// Check validity and read the page in the same SQLite snapshot. Never upgrade
// an existing read lock to a writer while other workers may be committing.
pub(super) fn snapshot(conn: &mut Connection, moment: DateTime<Tz>) -> Result<Transaction<'_>> {
    let generation = format!(
        "1/{}/{}/{}",
        moment.timezone().name(),
        moment.date_naive(),
        moment.with_timezone(&Seoul).date_naive()
    );
    let query = format!("SELECT EXISTS(SELECT 1 {STALE})");
    let read = conn.unchecked_transaction()?;
    if meta::<String>(&read, "listing_generation")?.as_deref() == Some(&generation)
        && !read.query_row(&query, [moment.timestamp_millis()], |row| {
            row.get::<_, bool>(0)
        })?
    {
        return Ok(read);
    }
    drop(read);
    let write = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    rebuild(&write, moment, &generation)?;
    Ok(write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{CaseInput, CaseScope, CaseSelector, Store};
    use chrono::{Duration, TimeZone};
    use serde_json::json;

    fn fixture(n: usize) -> Result<(tempfile::TempDir, Store, Vec<String>)> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("fixture.db"))?;
        let inputs = (1..=n)
            .map(|i| CaseInput {
                court: "가상법원".into(),
                case_number: format!("2030가단{i}"),
                party: "가상당사자".into(),
                representative: None,
            })
            .collect::<Vec<_>>();
        let ids = store.import(&inputs)?;
        Ok((temp, store, ids))
    }

    #[test]
    fn timed_and_untimed_hearings_expire_and_time_reversal_rebuilds_the_index() -> Result<()> {
        let (_temp, store, ids) = fixture(1)?;
        let mut db = store.connection()?;
        let raw = json!({"hearings":[
            {"day":"2030-02-01","clock":"10:20","kind":"변론"},
            {"day":"2030-02-02","clock":"","kind":"변론"},
            {"day":"2030-02-03","clock":"14:30","kind":"선고"}
        ]})
        .to_string();
        db.execute("UPDATE cases SET snapshot=?1", [&raw])?;
        let at = Seoul.with_ymd_and_hms(2030, 2, 1, 10, 20, 0).unwrap();
        let mut read = |time| -> Result<String> {
            let tx = snapshot(&mut db, time)?;
            let result = tx.query_row(
                "SELECT upcoming FROM case_listing WHERE case_id=?1",
                [&ids[0]],
                |r| r.get(0),
            )?;
            tx.commit()?;
            Ok(result)
        };
        assert_eq!(read(at)?, "2030-02-01T10:20");
        assert_eq!(read(at + Duration::milliseconds(1))?, "2030-02-02T");
        assert_eq!(read(at + Duration::days(1))?, "2030-02-02T");
        assert_eq!(read(at + Duration::days(2))?, "2030-02-03T14:30");
        assert_eq!(read(at)?, "2030-02-01T10:20");
        Ok(())
    }

    #[test]
    fn old_records_are_indexed_once_and_edits_refresh_search_scope_and_detail() -> Result<()> {
        let (_temp, store, ids) = fixture(350)?;
        let db = store.connection()?;
        let raw = json!({"progress":[{"day":"2026-01-01","content":"준비서면 제출","result":""}]})
            .to_string();
        db.execute("UPDATE cases SET snapshot=?1", [&raw])?;
        db.execute(
            "UPDATE cases SET snapshot=?1,state='done' WHERE created>=0 AND rowid<=300",
            [json!({"summary":{"판결 주문":"원고일부승"}}).to_string()],
        )?;
        let full = store.page("", 1, 10, CaseScope::Ongoing, Seoul, true)?;
        assert_eq!(full["total"], 50);
        let count = || {
            db.query_row("SELECT count(*) FROM case_listing", [], |r| {
                r.get::<_, i64>(0)
            })
        };
        assert_eq!(count()?, 350);
        let id = full["cases"][0]["id"].as_str().unwrap();
        let compact = |detail, known| {
            store.page(
                CaseSelector {
                    compact: true,
                    detail,
                    known,
                    search: "가상법원 준비 서면",
                    ..Default::default()
                },
                1,
                10,
                CaseScope::Ongoing,
                Seoul,
                true,
            )
        };
        let rows = compact(None, "")?;
        let tokens = rows["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["version"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(rows["total"], 50);
        assert!(rows["cases"][0].get("observed").is_none());
        assert!(rows["cases"][0].get("progress_interval").is_none());
        let selected = compact(Some(id), &tokens)?;
        assert_eq!(
            selected["cases"][0]["observed"],
            full["cases"][0]["observed"]
        );
        assert_eq!(
            selected["cases"][0]["progress_interval"],
            full["cases"][0]["progress_interval"]
        );
        assert_eq!(selected["cases"][1].as_object().unwrap().len(), 2);
        let repeated = compact(None, &tokens)?;
        assert!(repeated["cases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r.as_object().unwrap().len() == 2));
        db.execute(
            "UPDATE cases SET snapshot=snapshot,last_checked=42 WHERE id=?1",
            [id],
        )?;
        assert_eq!(count()?, 350);
        let changed = compact(None, &tokens)?;
        assert_eq!(changed["cases"][0]["last_checked"], 42.0);
        db.execute("UPDATE cases SET party='수정당사자' WHERE id=?1", [id])?;
        assert_eq!(count()?, 349);
        assert_eq!(
            store.page("수정당사자", 1, 10, CaseScope::Ongoing, Seoul, true)?["total"],
            1
        );
        db.execute(
            "UPDATE cases SET snapshot=?1 WHERE id=?2",
            params![json!({"summary":{"판결 주문":"소취하"}}).to_string(), id],
        )?;
        assert_eq!(compact(None, "")?["total"], 49);
        assert_eq!(
            store.page("수정당사자", 1, 10, CaseScope::Finished, Seoul, true)?["total"],
            1
        );
        store.delete(&ids[..1])?;
        assert_eq!(count()?, 349);
        Ok(())
    }
}
