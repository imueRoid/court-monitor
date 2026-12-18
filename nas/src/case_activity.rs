use super::{hash, meta, now, set_meta, Store};
use crate::domain::{
    day, local, stamp, Hearing, Observation, Progress, CALENDAR_HEARING_MINUTES, NO_APPEAL,
    UNKNOWN, UNKNOWN_APPEAL,
};
use anyhow::Result;
use chrono::{Datelike, Duration, Months, NaiveDate};
use chrono_tz::{Asia::Seoul, Tz};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT_HEARING_GAP: u32 = 60;
const LIST_LIMIT: usize = 50;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeFilter {
    #[default]
    All,
    Hearing,
    Delivery,
    Filing,
    Result,
}

impl ChangeFilter {
    fn key(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Hearing => Some("hearing"),
            Self::Delivery => Some("delivery"),
            Self::Filing => Some("filing"),
            Self::Result => Some("result"),
        }
    }
}

pub(super) fn restore_case_links(db: &Connection) -> Result<()> {
    if meta::<bool>(db, "case_links_initialized")?.unwrap_or(false) {
        return Ok(());
    }
    db.execute_batch(
        "INSERT OR IGNORE INTO case_links(parent_id, child_id)
         SELECT parent.id, child.id FROM cases child JOIN cases parent
          ON child.higher_case_origin=parent.court || ' ' || parent.case_number AND parent.id!=child.id
         WHERE child.higher_case_origin!='' AND (parent.party=child.party OR
           (SELECT COUNT(*) FROM cases candidate WHERE
             candidate.court=parent.court AND candidate.case_number=parent.case_number)=1);
         INSERT OR IGNORE INTO case_links(parent_id, child_id)
         SELECT parent.id, child.id FROM cases parent
         JOIN json_each(CASE WHEN json_valid(parent.snapshot) THEN parent.snapshot ELSE '{}' END, '$.registered_higher_cases') link
         JOIN cases child ON child.court=json_extract(link.value,'$.court')
           AND child.case_number=json_extract(link.value,'$.number') AND child.party=parent.party
           AND child.id!=parent.id;",
    )?;
    set_meta(db, "case_links_initialized", true)
}

pub(super) fn retain_progress_during_partial_lookup(
    previous: &Option<Vec<Progress>>,
    observed: &mut Observation,
) {
    if !observed.warnings.is_empty() && previous.is_some() {
        observed.progress.clone_from(previous);
    }
}

struct Change<'a> {
    kind: &'a str,
    before: String,
    after: String,
    source: Option<String>,
}

impl<'a> Change<'a> {
    fn new(kind: &'a str, before: impl Into<String>, after: impl Into<String>) -> Self {
        Self {
            kind,
            before: before.into(),
            after: after.into(),
            source: None,
        }
    }
}

fn hearing_label(h: &Hearing) -> String {
    [h.day.as_str(), &h.clock, &h.kind, &h.location]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn hearing_changes(before: &Observation, after: &Observation, today: &str) -> Vec<Change<'static>> {
    let existing: BTreeMap<_, _> = before.hearings.iter().map(|h| (h.signature(), h)).collect();
    let incoming: BTreeMap<_, _> = after.hearings.iter().map(|h| (h.signature(), h)).collect();
    let cancelled: Vec<_> = after
        .cancelled_hearings
        .difference(&before.cancelled_hearings)
        .collect();
    let mut new: Vec<_> = incoming
        .iter()
        .filter(|(id, h)| !existing.contains_key(*id) && h.day.as_str() >= today)
        .map(|(_, h)| *h)
        .collect();
    let mut changes = Vec::new();
    for (id, old) in &existing {
        if let Some(current) = incoming.get(id) {
            if old.day.as_str() >= today && hearing_label(old) != hearing_label(current) {
                changes.push(Change::new(
                    "hearing_changed",
                    hearing_label(old),
                    hearing_label(current),
                ));
            }
            continue;
        }
        // A disappearance alone can be caused by a partial list. Require a court
        // cancellation, or an unambiguous time replacement on the same day.
        let is_cancelled = cancelled.iter().any(|change| change.matches(old));
        if !is_cancelled && old.day.as_str() < today {
            continue;
        }
        let matches: Vec<_> = new
            .iter()
            .enumerate()
            .filter(|(_, h)| h.kind == old.kind && (is_cancelled || h.day == old.day))
            .map(|(i, _)| i)
            .collect();
        let competing = existing.iter().any(|(key, h)| {
            key != id
                && h.kind == old.kind
                && !incoming.contains_key(key)
                && (h.day == old.day || is_cancelled)
        });
        if let [index] = matches.as_slice() {
            if !competing {
                changes.push(Change::new(
                    "hearing_changed",
                    hearing_label(old),
                    hearing_label(new.remove(*index)),
                ));
                continue;
            }
        }
        if is_cancelled {
            changes.push(Change::new("hearing_cancelled", hearing_label(old), ""));
        }
    }
    for change in cancelled {
        if change.day.as_str() >= today && !existing.values().any(|old| change.matches(old)) {
            changes.push(Change::new(
                "hearing_cancelled",
                [&change.day, &change.clock, &change.kind]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                "",
            ));
        }
    }
    changes.extend(
        new.into_iter()
            .map(|h| Change::new("hearing_added", "", hearing_label(h))),
    );
    changes
}

fn progress_label(entry: &Progress) -> String {
    [entry.day.as_str(), &entry.content, &entry.result]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(super) fn record_changes(
    db: &Connection,
    case_id: &str,
    previous: &Observation,
    observed: &Observation,
    at: f64,
) -> Result<usize> {
    let today = local(at, Seoul).date_naive().to_string();
    let mut changes = hearing_changes(previous, observed, &today);
    if let (Some(old), Some(new)) = (&previous.progress, &observed.progress) {
        if observed.warnings.is_empty() {
            let mut older = BTreeMap::new();
            for entry in old {
                older
                    .entry((&entry.day, &entry.content))
                    .or_insert_with(BTreeSet::new)
                    .insert(&entry.result);
            }
            for entry in new {
                let Some(kind) = entry.document_action() else {
                    continue;
                };
                let before = older.get(&(&entry.day, &entry.content));
                if before.is_some_and(|results| results.contains(&entry.result)) {
                    continue;
                }
                let label = progress_label(entry);
                let old_result = before
                    .and_then(|results| results.first())
                    .map_or("", |result| result.as_str());
                let mut change = Change::new(kind, old_result, &label);
                change.source = Some(hash(label));
                changes.push(change);
            }
        }
    }
    for (kind, field) in [
        ("order", "판결 주문"),
        ("appeal", "상소제기 여부"),
        ("appeal_case", "상소사건번호"),
        ("finality", "확정 여부"),
    ] {
        let before = previous.text(field);
        let after = observed.text(field);
        let meaningful = |s: &str| !["", UNKNOWN, UNKNOWN_APPEAL].contains(&s);
        if before == after
            || !meaningful(after)
            || kind == "order" && !observed.order()
            || kind == "appeal" && after == NO_APPEAL && !meaningful(before)
        {
            continue;
        }
        if kind == "finality"
            && (!observed.finalized()
                || !observed.higher_cases.is_empty()
                || db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM lower_instance_cases WHERE id=?1)",
                    [case_id],
                    |row| row.get::<_, bool>(0),
                )?)
        {
            continue;
        }
        changes.push(Change::new(
            kind,
            if meaningful(before) { before } else { "" },
            after,
        ));
    }
    let mut inserted = 0;
    for change in changes {
        inserted += db.execute(
            "INSERT OR IGNORE INTO case_changes(case_id,detected_at,kind,before_text,after_text,source_key)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![case_id,at,change.kind,change.before,change.after,change.source],
        )?;
    }
    if inserted > 0 {
        db.execute(
            "DELETE FROM case_changes WHERE id<=(SELECT MAX(id)-5000 FROM case_changes)",
            [],
        )?;
    }
    Ok(inserted)
}

#[derive(Clone, Serialize)]
struct CaseRef {
    id: String,
    court: String,
    number: String,
    party: String,
    finished: bool,
}

fn case_ref(row: &Row<'_>) -> rusqlite::Result<(CaseRef, Observation)> {
    let raw: String = row.get("snapshot")?;
    let observed = Observation::read(&raw).unwrap_or_default();
    let state: String = row.get("state")?;
    let case = CaseRef {
        id: row.get("id")?,
        court: row.get("court")?,
        number: row.get("case_number")?,
        party: row.get("party")?,
        finished: observed.order() || state == "other_counsel",
    };
    Ok((case, observed))
}

fn changes(db: &Connection, filter: ChangeFilter, before: Option<i64>) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT c.id,c.court,c.case_number,c.party,c.snapshot,c.state,x.id AS change_id,
          x.detected_at,x.kind,x.before_text,x.after_text
         FROM case_changes x JOIN cases c ON c.id=x.case_id WHERE x.id<?1
         AND (x.kind!='finality' OR NOT EXISTS(SELECT 1 FROM lower_instance_cases WHERE id=c.id))
         AND x.detected_at>=COALESCE((SELECT MAX(edited_at) FROM case_edit_history WHERE case_id=c.id),0) AND
         (?2 IS NULL OR (?2='hearing' AND x.kind LIKE 'hearing_%') OR x.kind=?2
          OR (?2='result' AND x.kind IN ('order','appeal','appeal_case','finality')))
         ORDER BY x.id DESC LIMIT ?3",
    )?;
    let mut rows = stmt.query(params![
        before.unwrap_or(i64::MAX),
        filter.key(),
        (LIST_LIMIT + 1) as i64
    ])?;
    let mut result = Vec::new();
    let mut case_refs = BTreeMap::new();
    let mut next = None;
    let mut more = false;
    while let Some(row) = rows.next()? {
        if result.len() == LIST_LIMIT {
            more = true;
            break;
        }
        let case_id: String = row.get("id")?;
        let case = match case_refs.entry(case_id) {
            std::collections::btree_map::Entry::Occupied(record) => record.into_mut(),
            std::collections::btree_map::Entry::Vacant(record) => record.insert(case_ref(row)?.0),
        };
        let id: i64 = row.get("change_id")?;
        next = Some(id);
        result.push(
            json!({"case":case,"id":id,"at":row.get::<_,f64>("detected_at")?,
            "kind":row.get::<_,String>("kind")?,"before":row.get::<_,String>("before_text")?,
            "after":row.get::<_,String>("after_text")?}),
        );
    }
    Ok(json!({"items":result,"next_before":if more { next } else { None }}))
}

#[derive(Serialize)]
struct Appointment {
    case: CaseRef,
    hearing: Hearing,
    #[serde(skip)]
    starts: f64,
}

fn hearing_conflicts(db: &Connection, at: f64, gap: u32, page: usize) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT id,court,case_number,party,snapshot,state
      FROM cases WHERE state!='other_counsel' ORDER BY created,id",
    )?;
    let mut rows = stmt.query([])?;
    let mut appointments = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let (case, observed) = case_ref(row)?;
        for hearing in observed.hearings {
            if hearing.clock.is_empty() {
                continue;
            }
            let Some(start) = hearing.moment(Seoul) else {
                continue;
            };
            if stamp(start + Duration::minutes(CALENDAR_HEARING_MINUTES)) <= at {
                continue;
            }
            if seen.insert((
                case.court.clone(),
                case.number.clone(),
                hearing.day.clone(),
                hearing.clock.clone(),
            )) {
                appointments.push(Appointment {
                    case: case.clone(),
                    hearing,
                    starts: stamp(start),
                });
            }
        }
    }
    appointments.sort_by(|a, b| {
        a.starts
            .total_cmp(&b.starts)
            .then_with(|| a.case.id.cmp(&b.case.id))
    });
    let window = f64::from(gap.max(CALENDAR_HEARING_MINUTES as u32)) * 60.0;
    let mut clashes = Vec::new();
    let mut skip = page * LIST_LIMIT;
    for (i, first) in appointments.iter().enumerate() {
        for second in &appointments[i + 1..] {
            let offset = second.starts - first.starts;
            if offset >= window || second.hearing.day != first.hearing.day {
                break;
            }
            if first.case.court == second.case.court && first.case.number == second.case.number {
                continue;
            }
            let overlaps = offset < (CALENDAR_HEARING_MINUTES * 60) as f64;
            let tight = first.case.court != second.case.court && offset < f64::from(gap) * 60.0;
            if overlaps || tight {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if clashes.len() == LIST_LIMIT {
                    return Ok(json!({"items":clashes,"more":true}));
                }
                clashes.push(json!({"first":first,"second":second,"minutes":offset/60.0,
                    "kind":if overlaps { "overlap" } else { "travel" }}));
            }
        }
    }
    Ok(json!({"items":clashes,"more":false}))
}

fn issues(db: &Connection, page: usize) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT c.id,c.court,c.case_number,c.party,c.snapshot,c.state,c.last_checked,c.last_error,c.failures,
          e.pending,e.calendar_error,e.synced_at,
          (SELECT json_group_array(json(p.hearing)) FROM (
              SELECT hearing FROM events pending WHERE pending.case_id=c.id
               AND NOT held AND payload_hash!=synced_hash AND json_valid(hearing)
              ORDER BY start_ts,id LIMIT 3
          ) p) AS upcoming_sync
         FROM cases c LEFT JOIN (
           SELECT case_id,SUM(payload_hash!=synced_hash) AS pending,
            MAX(CASE WHEN payload_hash!=synced_hash THEN NULLIF(last_error,'') END) AS calendar_error,
            MAX(synced_at) AS synced_at
           FROM events WHERE NOT held GROUP BY case_id
         ) e ON e.case_id=c.id WHERE c.state!='other_counsel' AND
         (c.last_error!='' OR COALESCE(e.pending,0)>0 OR
          json_array_length(CASE WHEN json_valid(c.snapshot) THEN c.snapshot ELSE '{}' END,'$.warnings')>0)
         ORDER BY (c.last_error!='' OR e.calendar_error IS NOT NULL) DESC,c.last_checked ASC,c.id
         LIMIT ?1 OFFSET ?2",
    )?;
    let mut rows = stmt.query(params![(LIST_LIMIT + 1) as i64, (page * LIST_LIMIT) as i64])?;
    let mut result = Vec::new();
    let mut more = false;
    while let Some(row) = rows.next()? {
        if result.len() == LIST_LIMIT {
            more = true;
            break;
        }
        let (case, observed) = case_ref(row)?;
        let pending_events: Value = serde_json::from_str(&row.get::<_, String>("upcoming_sync")?)?;
        result.push(json!({"case":case,"last_checked":row.get::<_,Option<f64>>("last_checked")?,
            "lookup_error":row.get::<_,String>("last_error")?,"failures":row.get::<_,u32>("failures")?,
            "lookup_warnings":observed.warnings,
            "pending":row.get::<_,Option<u32>>("pending")?.unwrap_or_default(),
            "calendar_error":row.get::<_,Option<String>>("calendar_error")?,
            "pending_events":pending_events,
            "calendar_synced_at":row.get::<_,Option<f64>>("synced_at")?}));
    }
    Ok(json!({"items":result,"more":more}))
}

fn deadline_basis(description: &str) -> String {
    // Reminders written by existing releases already include the explanation.
    let Some((_, basis)) = description.split_once("<br><br>") else {
        return String::new();
    };
    html_escape::decode_html_entities(&basis.replace("<br>", "\n")).into_owned()
}

fn case_deadlines(db: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT hearing,payload,payload_hash!=synced_hash,synced_at,last_error,reminder_source
        FROM events WHERE case_id=?1 AND NOT held AND signature LIKE 'reminder|%' ORDER BY start_ts,id",
    )?;
    let mut rows = stmt.query([id])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let hearing: Hearing = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let payload: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        result.push(json!({"hearing":hearing,
            "basis":deadline_basis(payload["description"].as_str().unwrap_or_default()),
            "source":row.get::<_,String>(5)?,
            "pending":row.get::<_,bool>(2)?,"synced_at":row.get::<_,Option<f64>>(3)?,
            "error":row.get::<_,String>(4)?}));
    }
    Ok(result)
}

fn pending_events(db: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut stmt = db.prepare("SELECT e.hearing,e.last_error FROM events e JOIN cases c ON c.id=e.case_id
        WHERE e.case_id=?1 AND c.state!='other_counsel' AND NOT e.held AND e.payload_hash!=e.synced_hash ORDER BY e.start_ts,e.id")?;
    let mut rows = stmt.query([id])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let hearing: Hearing = serde_json::from_str(&row.get::<_, String>(0)?)?;
        result.push(json!({"hearing":hearing,"error":row.get::<_,String>(1)?}));
    }
    Ok(result)
}

#[derive(Serialize)]
struct CalendarEntry {
    case: CaseRef,
    hearing: Hearing,
    deadline: bool,
}

fn calendar_month(db: &Connection, first: NaiveDate, full_weeks: bool) -> Result<Value> {
    let next = first.checked_add_months(Months::new(1)).unwrap();
    let (start, end) = if full_weeks {
        let leading = first.weekday().num_days_from_sunday();
        let trailing = (7 - next.weekday().num_days_from_sunday()) % 7;
        (
            first - Duration::days(i64::from(leading)),
            next + Duration::days(i64::from(trailing)),
        )
    } else {
        (first, next)
    };
    let last = (end - Duration::days(1)).to_string();
    let (start, end) = (start.to_string(), end.to_string());
    let mut reminders = BTreeMap::<String, Vec<Hearing>>::new();
    let mut statement = db.prepare(
        "SELECT case_id,hearing FROM events
         WHERE NOT held AND signature LIKE 'reminder|%' AND json_valid(hearing)
           AND hearing ->> 'day' >= ?1 AND hearing ->> 'day' < ?2 ORDER BY start_ts,id",
    )?;
    let mut rows = statement.query([&start, &end])?;
    while let Some(row) = rows.next()? {
        let hearing = serde_json::from_str(&row.get::<_, String>(1)?)?;
        reminders.entry(row.get(0)?).or_default().push(hearing);
    }

    let mut statement = db.prepare(
        "SELECT c.id,c.court,c.case_number,c.party,c.snapshot,c.state FROM cases c
         WHERE c.state!='other_counsel' AND (
           EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(c.snapshot) THEN c.snapshot ELSE '{}' END, '$.hearings') h
                  WHERE h.type='object' AND h.value ->> 'day' >= ?1 AND h.value ->> 'day' < ?2)
           OR substr(replace(CASE WHEN json_valid(c.snapshot) THEN c.snapshot ->> '$.summary.선고일자' END,'.','-'),1,10)
                 BETWEEN ?1 AND ?3
           OR EXISTS(SELECT 1 FROM events e WHERE e.case_id=c.id
                     AND e.signature LIKE 'reminder|%' AND NOT e.held AND json_valid(e.hearing)
                     AND e.hearing ->> 'day' >= ?1 AND e.hearing ->> 'day' < ?2)
         ) ORDER BY c.created,c.id",
    )?;
    let mut rows = statement.query(params![start, end, last])?;
    let in_range = |date: &str| date >= start.as_str() && date < end.as_str();
    let mut entries = Vec::new();
    let mut seen_hearings = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let (case, mut observed) = case_ref(row)?;
        let verdict_day = day(observed.text("선고일자"));
        if observed.order()
            && !crate::domain::suit_withdrawn(observed.text("판결 주문"))
            && in_range(&verdict_day)
            && !observed
                .hearings
                .iter()
                .any(|hearing| hearing.kind == "선고" && hearing.day == verdict_day)
        {
            observed.hearings.push(Hearing {
                day: verdict_day,
                kind: "선고".into(),
                ..Default::default()
            });
        }
        for hearing in observed
            .hearings
            .into_iter()
            .filter(|hearing| in_range(&hearing.day))
        {
            if seen_hearings.insert((case.court.clone(), case.number.clone(), hearing.signature()))
            {
                entries.push(CalendarEntry {
                    case: case.clone(),
                    hearing,
                    deadline: false,
                });
            }
        }
        for hearing in reminders
            .remove(&case.id)
            .unwrap_or_default()
            .into_iter()
            .filter(|hearing| in_range(&hearing.day))
        {
            entries.push(CalendarEntry {
                case: case.clone(),
                hearing,
                deadline: true,
            });
        }
    }
    entries.sort_by(|a, b| {
        (
            &a.hearing.day,
            a.hearing.clock.is_empty(),
            &a.hearing.clock,
            &a.case.number,
        )
            .cmp(&(
                &b.hearing.day,
                b.hearing.clock.is_empty(),
                &b.hearing.clock,
                &b.case.number,
            ))
    });
    Ok(json!({"items":entries}))
}

fn case_chain(db: &Connection, id: &str, zone: Tz) -> Result<Value> {
    let mut stmt = db.prepare(
        "WITH RECURSIVE chain(id) AS (
           SELECT id FROM cases WHERE id=?1
           UNION SELECT child_id FROM case_links JOIN chain ON parent_id=chain.id
           UNION SELECT parent_id FROM case_links JOIN chain ON child_id=chain.id
         ) SELECT c.id,c.court,c.case_number,c.party,c.snapshot,c.state,c.higher_case_origin,
           EXISTS(SELECT 1 FROM lower_instance_cases WHERE id=c.id) AS lower_instance,
           COALESCE((SELECT json_group_array(l.parent_id) FROM case_links l WHERE l.child_id=c.id),'[]') AS parents
         FROM cases c JOIN chain ON c.id=chain.id ORDER BY c.created,c.id",
    )?;
    let mut rows = stmt.query([id])?;
    let mut cases = Vec::new();
    let moment = local(now(), zone);
    while let Some(row) = rows.next()? {
        let (case, observed) = case_ref(row)?;
        let state: String = row.get("state")?;
        let show_finality = observed.finalized() && !row.get::<_, bool>("lower_instance")?;
        let parents: Vec<String> = serde_json::from_str(&row.get::<_, String>("parents")?)?;
        cases.push(json!({"case":case,"current":case.id==id,"parents":parents,"mediation":crate::court::mediation_number(&case.number),
            "origin":row.get::<_,String>("higher_case_origin")?,
            "state":state,"order":observed.order().then(|| observed.text("판결 주문")),
            "finality":show_finality.then(|| day(observed.text("확정 여부"))),
            "next_hearing":observed.next(moment)}));
    }
    Ok(json!(cases))
}

impl Store {
    pub fn set_hearing_gap(&self, minutes: u32) -> Result<()> {
        self.set_meta("hearing_gap_minutes", minutes)
    }

    pub fn workspace(
        &self,
        calendar_configured: bool,
        conflicts_page: usize,
        issues_page: usize,
    ) -> Result<Value> {
        let mut conn = self.connection()?;
        let db = conn.transaction()?;
        let gap = meta::<u32>(&db, "hearing_gap_minutes")?.unwrap_or(DEFAULT_HEARING_GAP);
        Ok(
            json!({"gap_minutes":gap,"calendar_configured":calendar_configured,
            "hearing_minutes":CALENDAR_HEARING_MINUTES,
            "conflicts":hearing_conflicts(&db,now(),gap,conflicts_page)?,"issues":issues(&db,issues_page)?}),
        )
    }

    pub fn case_changes(&self, filter: ChangeFilter, before: Option<i64>) -> Result<Value> {
        changes(&self.connection()?, filter, before)
    }

    pub fn workspace_calendar(&self, first: NaiveDate, full_weeks: bool) -> Result<Value> {
        let mut conn = self.connection()?;
        let db = conn.transaction()?;
        calendar_month(&db, first, full_weeks)
    }

    pub fn case_workspace(&self, id: &str, zone: Tz) -> Result<Option<Value>> {
        let mut conn = self.connection()?;
        let db = conn.transaction()?;
        let exists = db
            .query_row("SELECT id FROM cases WHERE id=?1", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        if exists.is_none() {
            return Ok(None);
        }
        Ok(Some(
            json!({"chain":case_chain(&db,id,zone)?,"deadlines":case_deadlines(&db,id)?,
            "pending_events":pending_events(&db,id)?}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::docket::Reminder;
    use crate::domain::Cancelled;
    use crate::store::{CaseInput, CaseJob, CaseScope, CaseSelector};
    use chrono::NaiveDate;

    fn entry(day: &str, content: &str, result: &str, action: &str) -> Progress {
        Progress {
            day: day.into(),
            content: content.into(),
            result: result.into(),
            action: action.into(),
        }
    }

    fn hearing(day: &str, clock: &str, kind: &str) -> Hearing {
        Hearing {
            day: day.into(),
            clock: clock.into(),
            kind: kind.into(),
            ..Default::default()
        }
    }

    fn record(court: &str, number: &str) -> CaseInput {
        CaseInput {
            court: court.into(),
            case_number: number.into(),
            party: "가상의뢰인".into(),
            representative: None,
        }
    }

    #[test]
    fn reports_finality_from_the_highest_linked_instance() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let ids = store.import(&[
            record("가상지법", "2026가단1"),
            record("가상고법", "2026나2"),
            record("대법원", "2026다3"),
            record("가상지법", "2026가단4"),
            record("가상지법", "2026머5"),
        ])?;
        let at = 1_796_000_000.0;
        let previous = Observation::default();
        let finality = Observation {
            summary: [("확정 여부".into(), "확정됨 (2026.11.29)".into())].into(),
            ..Default::default()
        };
        store.write(|db| {
            // Older app versions could queue a lower court notification before the link was known.
            assert_eq!(record_changes(db, &ids[0], &previous, &finality, at)?, 1);
            let transferred = Observation {
                higher_cases: [crate::domain::CaseReference {
                    court: "대법원".into(),
                    number: "2026다3".into(),
                }]
                .into(),
                ..finality.clone()
            };
            assert_eq!(record_changes(db, &ids[1], &previous, &transferred, at)?, 0);
            for (parent, child) in [(0, 1), (1, 2), (3, 4)] {
                db.execute(
                    "INSERT INTO case_links VALUES (?1,?2)",
                    params![ids[parent], ids[child]],
                )?;
            }
            assert_eq!(record_changes(db, &ids[1], &previous, &finality, at)?, 0);
            for id in &ids[2..4] {
                assert_eq!(record_changes(db, id, &previous, &finality, at)?, 1);
            }
            for id in &ids[..4] {
                db.execute(
                    "UPDATE cases SET snapshot=?1 WHERE id=?2",
                    params![serde_json::to_string(&finality)?, id],
                )?;
            }
            Ok(())
        })?;
        let changes = store.case_changes(ChangeFilter::Result, None)?;
        let records = changes["items"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["case"]["number"], "2026가단4");
        assert_eq!(records[1]["case"]["number"], "2026다3");
        let workspace = store.case_workspace(&ids[0], Seoul)?.unwrap();
        for entry in workspace["chain"].as_array().unwrap() {
            if entry["case"]["id"] == ids[2] {
                assert_eq!(entry["finality"], "2026-11-29");
            } else {
                assert!(entry["finality"].is_null());
            }
        }
        Ok(())
    }

    #[test]
    fn court_deltas_distinguish_replacements_cancellations_and_document_actions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let id = &store.import(&[record("가상법원", "2026가단1")])?[0];
        let at = 1_790_000_000.0;
        let old_day = "2026-11-30";
        let old = Observation {
            hearings: vec![
                hearing(old_day, "10:00", "변론"),
                hearing(old_day, "15:00", "선고"),
                hearing("2026-12-12", "10:00", "공판"),
            ],
            progress: Some(vec![entry("2026-11-29", "보정명령 송달", "", "4")]),
            ..Default::default()
        };
        let mut updated = Observation {
            hearings: vec![hearing("2026-12-01", "10:30", "변론")],
            cancelled_hearings: [
                Cancelled {
                    day: old_day.into(),
                    kind: "변론".into(),
                    clock: String::new(),
                },
                Cancelled {
                    day: old_day.into(),
                    kind: "선고".into(),
                    clock: String::new(),
                },
            ]
            .into(),
            progress: Some(vec![
                entry("2026-11-29", "보정명령 송달", "2026.11.30 도달", "4"),
                entry("2026-11-30", "피고 준비서면 제출", "", "3"),
            ]),
            summary: [
                ("판결 주문".into(), "청구를 기각한다.".into()),
                ("확정 여부".into(), "확정됨 (2026.11.30)".into()),
            ]
            .into(),
            ..Default::default()
        };
        let mut partial = updated.clone();
        partial.warnings.push("진행 내역 조회 실패".into());
        partial.progress = Some(vec![]);
        retain_progress_during_partial_lookup(&old.progress, &mut partial);
        assert_eq!(partial.progress, old.progress);
        store.write(|db| {
            assert_eq!(record_changes(db, id, &old, &updated, at)?, 6);
            assert_eq!(record_changes(db, id, &updated, &updated, at + 1.0)?, 0);
            // A row that briefly drops out of the public list remains one notice.
            let no_rows = Observation {
                progress: Some(vec![]),
                ..updated.clone()
            };
            assert_eq!(record_changes(db, id, &no_rows, &updated, at + 2.0)?, 0);
            Ok(())
        })?;
        let changes = store.case_changes(ChangeFilter::All, None)?;
        let items = changes["items"].as_array().unwrap();
        assert_eq!(items.len(), 6);
        assert!(changes["next_before"].is_null());
        let find = |kind: &str| items.iter().find(|row| row["kind"] == kind).unwrap();
        assert!(find("hearing_changed")["before"]
            .as_str()
            .unwrap()
            .contains("10:00"));
        assert!(find("hearing_changed")["after"]
            .as_str()
            .unwrap()
            .contains("2026-12-01 10:30"));
        assert!(find("hearing_cancelled")["before"]
            .as_str()
            .unwrap()
            .contains("선고"));
        assert_eq!(
            store.case_changes(ChangeFilter::Filing, None)?["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store.case_changes(ChangeFilter::Delivery, None)?["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        updated.progress = Some(vec![entry("2026-11-30", "항소장 제출", "", "3")]);
        updated.warnings.push("진행 내역 조회 실패".into());
        store.write(|db| record_changes(db, id, &old, &updated, at + 3.0))?;
        assert_eq!(
            store.case_changes(ChangeFilter::Filing, None)?["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        store.delete(std::slice::from_ref(id))?;
        assert_eq!(
            store.case_changes(ChangeFilter::All, None)?["items"],
            json!([])
        );
        Ok(())
    }

    #[test]
    fn workspace_includes_related_cases_grounded_deadlines_and_calendar_issues() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("cases.sqlite3");
        let store = Store::open(&path)?;
        let ids = store.import(&[
            record("가상지방법원", "2026가단1"),
            record("가상고등법원", "2026나2"),
            record("가상지방법원", "2026가단3"),
            record("가상대법원", "2026다4"),
        ])?;
        let at = now();
        let tomorrow = local(at, Seoul).date_naive().succ_opt().unwrap();
        let day = tomorrow.to_string();
        let input = [
            json!({"hearings":[hearing(&day,"10:00","변론")]}),
            json!({"hearings":[hearing(&day,"10:40","변론")]}),
            json!({"hearings":[hearing(&day,"10:10","변론")]}),
            json!({"hearings":[hearing(&day,"","선고")]}),
        ];
        store.write(|db| {
            for (id, snapshot) in ids.iter().zip(input) {
                db.execute(
                    "UPDATE cases SET snapshot=?1 WHERE id=?2",
                    params![snapshot.to_string(), id],
                )?;
            }
            db.execute(
                "UPDATE cases SET higher_case_origin='가상지방법원 2026가단1' WHERE id=?1",
                [&ids[1]],
            )?;
            db.execute(
                "UPDATE cases SET higher_case_origin='가상고등법원 2026나2' WHERE id=?1",
                [&ids[3]],
            )?;
            db.execute("DELETE FROM meta WHERE key='case_links_initialized'", [])?;
            db.execute(
                "UPDATE cases SET last_checked=?1,last_error='조회 실패',failures=2 WHERE id=?2",
                params![at, &ids[1]],
            )?;
            super::super::observe_reminder(
                db,
                &CaseJob {
                    id: ids[1].clone(),
                    court: "가상고등법원".into(),
                    number: "2026나2".into(),
                    party: "가상의뢰인".into(),
                    tracked_party: "가상의뢰인".into(),
                    lawyer_name: String::new(),
                    lease: String::new(),
                },
                Reminder {
                    signature: "reminder|test".into(),
                    kind: "보정명령 제출",
                    date: tomorrow,
                    basis: "발송 <기록>\n도달일과 계산 근거".into(),
                    source: "보정명령등본 송달 · 도달".into(),
                },
                at,
            )?;
            db.execute(
                "UPDATE events SET last_error='캘린더 오류' WHERE case_id=?1",
                [&ids[1]],
            )?;
            Ok(())
        })?;
        let store = Store::open(&path)?;
        let overview = store.workspace(false, 0, 0)?;
        assert_eq!(overview["gap_minutes"], 60);
        let clashes = overview["conflicts"]["items"].as_array().unwrap();
        assert_eq!(clashes.len(), 3);
        assert_eq!(clashes[0]["kind"], "overlap");
        assert_eq!(clashes[1]["kind"], "travel");
        let issue = &overview["issues"]["items"][0];
        assert_eq!(issue["lookup_error"], "조회 실패");
        assert_eq!(issue["calendar_error"], "캘린더 오류");
        assert_eq!(issue["pending_events"][0]["kind"], "보정명령 제출");
        store.set_hearing_gap(0)?;
        assert_eq!(
            store.workspace(true, 0, 0)?["conflicts"]["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let detail = store.case_workspace(&ids[1], Seoul)?.unwrap();
        assert_eq!(detail["chain"].as_array().unwrap().len(), 3);
        assert_eq!(
            detail["deadlines"][0]["basis"],
            "발송 <기록>\n도달일과 계산 근거"
        );
        assert_eq!(detail["deadlines"][0]["source"], "보정명령등본 송달 · 도달");
        assert_eq!(detail["pending_events"][0]["error"], "캘린더 오류");
        let results = store.page(
            CaseSelector {
                exact: Some(&ids[3]),
                ..Default::default()
            },
            1,
            10,
            CaseScope::All,
            Seoul,
            false,
        )?;
        assert_eq!(results["cases"][0]["id"], ids[3]);
        assert_eq!(results["total"], 1);
        assert_eq!(NaiveDate::parse_from_str(&day, "%Y-%m-%d")?, tomorrow);
        Ok(())
    }

    #[test]
    fn monthly_calendar_uses_confirmed_case_hearings_and_local_deadlines() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(&directory.path().join("cases.sqlite3"))?;
        let ids = store.import(&[
            record("가상지방법원", "2026가단1"),
            record("가상지방법원", "2026가단2"),
            record("가상지방법원", "2026가단3"),
            record("가상지방법원", "2026가단4"),
        ])?;
        let day = "2026-12-01";
        let first = NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
        store.write(|db| {
            let snapshot = json!({
                "hearings":[hearing("2026-11-28", "13:00", "변론"), hearing("2026-11-30", "13:00", "변론"),
                    hearing(day, "09:30", "변론"), hearing("2026-12-07","09:30","선고"),
                    hearing("2027-01-01", "10:00", "변론"), hearing("2027-01-03", "10:00", "변론")],
                "cancelled_hearings":[Cancelled { day: "2026-12-07".into(), kind: "선고".into(), clock: String::new() }]
            });
            db.execute(
                "UPDATE cases SET snapshot=?1 WHERE id=?2",
                params![snapshot.to_string(), ids[0]],
            )?;
            db.execute(
                "UPDATE cases SET snapshot=?1,state='other_counsel' WHERE id=?2",
                params![
                    json!({"hearings":[hearing(day,"12:00","변론")]}).to_string(),
                    ids[1]
                ],
            )?;
            db.execute(
                "UPDATE cases SET snapshot=?1,state='done' WHERE id=?2",
                params![
                    json!({"summary":{"판결 주문":"원고일부승","선고일자":"2026.12.03"}})
                        .to_string(),
                    ids[2]
                ],
            )?;
            db.execute(
                "UPDATE cases SET snapshot=?1,state='done' WHERE id=?2",
                params![
                    json!({"summary":{"판결 주문":"원고일부승","선고일자":"2027.01.02"}}).to_string(),
                    ids[3]
                ],
            )?;
            let job = CaseJob {
                id: ids[0].clone(),
                court: "가상지방법원".into(),
                number: "2026가단1".into(),
                party: "가상의뢰인".into(),
                tracked_party: "가상의뢰인".into(),
                lawyer_name: String::new(),
                lease: String::new(),
            };
            let previous_week_start = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
            for (signature, title, date) in [
                ("correction", "보정명령 제출", first),
                ("held", "별도 마감", first),
                ("leading", "항소기한", previous_week_start),
            ] {
                super::super::observe_reminder(
                    db,
                    &job,
                    Reminder {
                        signature: format!("reminder|{signature}"),
                        kind: title,
                        date,
                        basis: String::new(),
                        source: String::new(),
                    },
                    now(),
                )?;
            }
            db.execute(
                "UPDATE events SET held=1 WHERE signature='reminder|held'",
                [],
            )?;
            Ok(())
        })?;
        let calendar = store.workspace_calendar(first, false)?;
        let items = calendar["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["hearing"]["clock"], "08:00");
        assert_eq!(items[0]["deadline"], true);
        assert_eq!(items[1]["hearing"]["kind"], "변론");
        assert_eq!(items[2]["hearing"]["kind"], "선고");
        assert_eq!(items[2]["case"]["finished"], true);
        let full = store.workspace_calendar(first, true)?;
        let items = full["items"].as_array().unwrap();
        let dates: Vec<_> = items
            .iter()
            .map(|item| item["hearing"]["day"].as_str().unwrap())
            .collect();
        assert_eq!(
            dates,
            [
                "2026-11-29",
                "2026-11-30",
                "2026-12-01",
                "2026-12-01",
                "2026-12-03",
                "2027-01-01",
                "2027-01-02",
            ]
        );
        assert_eq!(items[0]["deadline"], true);
        assert_eq!(items[6]["hearing"]["kind"], "선고");
        let next = store.workspace_calendar(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(), false)?;
        assert_eq!(next["items"].as_array().unwrap().len(), 3);
        Ok(())
    }
}
