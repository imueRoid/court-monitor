use super::{lease_case, meta, set_meta, CaseJob, Store};
use crate::domain::{at_hour, local, stamp};
use anyhow::Result;
use chrono::Duration;
use chrono_tz::Asia::Seoul;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

const KEY: &str = "case_refresh";
const SECONDS_KEY: &str = "case_refresh_seconds";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RefreshPolicy {
    #[default]
    Default,
    Sequential {
        #[serde(default)]
        minutes: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u32>,
    },
    Scheduled {
        hours: Vec<u32>,
    },
}

impl RefreshPolicy {
    pub fn normalized(mut self) -> Option<Self> {
        match &mut self {
            Self::Sequential { minutes, seconds } => {
                let interval = (*seconds).or_else(|| minutes.checked_mul(60))?;
                if !(1..=86_400).contains(&interval) {
                    return None;
                }
                *seconds = Some(interval);
                *minutes = interval.div_ceil(60);
            }
            Self::Scheduled { hours } => {
                if hours.is_empty() || hours.len() > 24 || hours.iter().any(|&hour| hour > 23) {
                    return None;
                }
                hours.sort_unstable();
                hours.dedup();
            }
            _ => {}
        }
        Some(self)
    }
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    #[serde(default)]
    finished: bool,
    created: f64,
    // Keep the original timestamp even if the case is deleted before the next lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_bits: Option<u64>,
    id: String,
}

#[derive(Deserialize, Serialize)]
struct Pending {
    cursor: Cursor,
    lease: String,
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct RefreshState {
    pub(super) policy: RefreshPolicy,
    enabled_at: f64,
    cursor: Option<Cursor>,
    pending: Option<Pending>,
    ready_at: f64,
    slot: Option<f64>,
    slot_finished: bool,
}

#[derive(Deserialize, Serialize)]
struct SecondsSetting {
    enabled_at: f64,
    seconds: u32,
}

pub(super) fn refresh_state(db: &Connection) -> Result<RefreshState> {
    let mut state: RefreshState = meta(db, KEY)?.unwrap_or_default();
    if let RefreshPolicy::Sequential { minutes, seconds } = &mut state.policy {
        if seconds.is_none() {
            // An older app can update the cursor and omit seconds during rollback.
            *seconds = meta::<SecondsSetting>(db, SECONDS_KEY)?
                .filter(|saved| saved.enabled_at == state.enabled_at)
                .map(|saved| saved.seconds)
                .or_else(|| minutes.checked_mul(60));
        }
    }
    Ok(state)
}

impl Store {
    pub fn refresh_policy(&self) -> Result<RefreshPolicy> {
        Ok(refresh_state(&self.connection()?)?.policy)
    }

    pub fn set_refresh_policy(&self, policy: RefreshPolicy, at: f64) -> Result<()> {
        self.write(|db| {
            if refresh_state(db)?.policy == policy {
                return Ok(());
            }
            if let RefreshPolicy::Sequential {
                seconds: Some(seconds),
                ..
            } = policy
            {
                set_meta(
                    db,
                    SECONDS_KEY,
                    SecondsSetting {
                        enabled_at: at,
                        seconds,
                    },
                )?;
            }
            set_meta(
                db,
                KEY,
                RefreshState {
                    policy,
                    enabled_at: at,
                    ..RefreshState::default()
                },
            )
        })
    }
}

fn latest_slot(at: f64, hours: &[u32]) -> Option<f64> {
    let seoul = local(at, Seoul);
    let last_hour = *hours.last()?;
    Some(
        hours
            .iter()
            .rev()
            .map(|&hour| at_hour(seoul, hour))
            .find(|slot| *slot <= seoul)
            .map_or_else(
                || stamp(at_hour(seoul - Duration::days(1), last_hour)),
                stamp,
            ),
    )
}

fn next_case(
    db: &Connection,
    cursor: Option<&Cursor>,
    sequential: bool,
    at: f64,
) -> Result<Option<(Cursor, f64)>> {
    Ok(db
        .query_row(
            "WITH eligible AS (
               SELECT created,id,lease_until,(?3 AND state='done') AS finished
               FROM cases WHERE active AND state!='other_counsel'
                AND (NOT ?3 OR lease_until<=?4)
                AND (state!='done' OR (next_check IS NOT NULL AND (NOT ?3 OR next_check<=?4)))
             )
             SELECT created,id,lease_until,finished FROM eligible
             WHERE ?1 IS NULL OR (finished,created,id)>(
               ?5,COALESCE((SELECT created FROM cases WHERE id=?2),?1),?2
             )
             ORDER BY finished,created,id LIMIT 1",
            params![
                cursor.map(|position| position
                    .created_bits
                    .map_or(position.created, f64::from_bits)),
                cursor.map(|position| position.id.as_str()),
                sequential,
                at,
                sequential && cursor.is_some_and(|position| position.finished),
            ],
            |row| {
                let created: f64 = row.get(0)?;
                Ok((
                    Cursor {
                        created,
                        created_bits: Some(created.to_bits()),
                        id: row.get(1)?,
                        finished: row.get(3)?,
                    },
                    row.get(2)?,
                ))
            },
        )
        .optional()?)
}

pub(super) fn claim_configured(
    db: &Connection,
    at: f64,
    mut state: RefreshState,
) -> Result<Option<CaseJob>> {
    let requested: Option<String> = db
        .query_row(
            "WITH requested(id,priority,due) AS (
           SELECT id,0,next_check FROM cases WHERE manual AND next_check<=?1 AND lease_until<=?1
           UNION ALL
           SELECT c.id,1,c.next_check FROM case_bulk_refresh b JOIN cases c ON c.id=b.case_id
           WHERE b.outcome='pending' AND c.active AND c.state!='other_counsel' AND c.lease_until<=?1
         ) SELECT id FROM requested ORDER BY priority,due,id LIMIT 1",
            [at],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = requested {
        return lease_case(db, id, at).map(Some);
    }

    let wraps = match &state.policy {
        RefreshPolicy::Sequential { .. } => {
            if at < state.ready_at {
                return Ok(None);
            }
            true
        }
        RefreshPolicy::Scheduled { hours } => {
            let Some(slot) = latest_slot(at, hours).filter(|slot| *slot >= state.enabled_at) else {
                return Ok(None);
            };
            if state.slot.is_none()
                || state.slot_finished && state.slot.is_some_and(|old| slot > old)
            {
                state.slot = Some(slot);
                state.slot_finished = false;
                state.cursor = None;
            }
            if state.slot_finished {
                return Ok(None);
            }
            false
        }
        RefreshPolicy::Default => return Ok(None),
    };

    let mut candidate = next_case(db, state.cursor.as_ref(), wraps, at)?;
    if candidate.is_none() && wraps && state.cursor.is_some() {
        candidate = next_case(db, None, wraps, at)?;
    }
    let Some((cursor, lease_until)) = candidate else {
        if !wraps {
            state.slot_finished = true;
            state.pending = None;
            set_meta(db, KEY, state)?;
        }
        return Ok(None);
    };
    if lease_until > at {
        return Ok(None);
    }
    let job = lease_case(db, cursor.id.clone(), at)?;
    state.pending = Some(Pending {
        cursor,
        lease: job.lease.clone(),
    });
    set_meta(db, KEY, state)?;
    Ok(Some(job))
}

pub(super) fn finish_configured(db: &Connection, job: &CaseJob, finished_at: f64) -> Result<()> {
    let mut state = refresh_state(db)?;
    if let Some(pending) = state
        .pending
        .take()
        .filter(|pending| pending.lease == job.lease)
    {
        state.cursor = Some(pending.cursor);
        if let RefreshPolicy::Sequential {
            seconds: Some(seconds),
            ..
        } = state.policy
        {
            state.ready_at = finished_at + f64::from(seconds);
        }
        set_meta(db, KEY, state)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, domain::Observation, store::CaseInput};
    use chrono::TimeZone;

    fn tracked_cases(store: &Store, at: f64) -> Result<Vec<String>> {
        let cases = (1..=4)
            .map(|index| CaseInput {
                court: "가상법원".into(),
                case_number: format!("2026가단{index}"),
                party: "가상당사자".into(),
                representative: None,
            })
            .collect::<Vec<_>>();
        let ids = store.import(&cases)?;
        store.write(|db| {
            for (index, id) in ids.iter().enumerate() {
                db.execute(
                    "UPDATE cases SET created=?1,next_check=?2 WHERE id=?3",
                    params![index as i64, at, id],
                )?;
            }
            db.execute(
                "UPDATE cases SET state='done',next_check=NULL WHERE id=?1",
                [&ids[3]],
            )?;
            Ok(())
        })?;
        Ok(ids)
    }

    fn finish(store: &Store, job: &CaseJob, at: f64) -> Result<()> {
        store.write(|db| {
            finish_configured(db, job, at)?;
            db.execute(
                "UPDATE cases SET lease_until=0,lease_token='' WHERE id=?1 AND lease_token=?2",
                params![job.id, job.lease],
            )?;
            Ok(())
        })
    }

    #[test]
    fn fractional_registration_times_do_not_repeat_or_skip_cases() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let settings = Settings::from_env()?;
        let start = stamp(Seoul.with_ymd_and_hms(2026, 12, 9, 8, 0, 0).unwrap());
        // The old JSON reader rounded this timestamp down by one representable value.
        let created = 1_796_687_640.000_002_1;
        for (index, policy) in [
            RefreshPolicy::Sequential {
                minutes: 1,
                seconds: Some(5),
            },
            RefreshPolicy::Scheduled { hours: vec![8] },
        ]
        .into_iter()
        .enumerate()
        {
            let path = folder.path().join(format!("cases-{index}.sqlite3"));
            let store = Store::open(&path)?;
            let mut ids = tracked_cases(&store, start)?;
            ids.truncate(3);
            ids.sort();
            store.write(|db| {
                for id in &ids {
                    db.execute(
                        "UPDATE cases SET created=?1 WHERE id=?2",
                        params![created, id],
                    )?;
                }
                Ok(())
            })?;
            store.set_refresh_policy(policy, start)?;
            let first = store.claim_case(start, &settings)?.unwrap();
            assert_eq!(first.id, ids[0]);
            finish(&store, &first, start)?;
            // Reopen with a cursor written in the old format.
            let mut state: RefreshState = store.meta(KEY)?.unwrap();
            state.cursor.as_mut().unwrap().created_bits = None;
            store.set_meta(KEY, state)?;
            let store = Store::open(&path)?;
            let second = store.claim_case(start + 5.0, &settings)?.unwrap();
            assert_eq!(second.id, ids[1]);
            finish(&store, &second, start + 5.0)?;
            store.delete(&ids[1..2])?;
            let third = store.claim_case(start + 10.0, &settings)?.unwrap();
            assert_eq!(third.id, ids[2]);
        }
        Ok(())
    }

    #[test]
    fn sequential_round_resumes_after_restart_and_waits_after_completion() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cases.sqlite3");
        let store = Store::open(&path)?;
        let settings = Settings::from_env()?;
        let start = 1_800_000_000.0;
        let ids = tracked_cases(&store, start)?;
        store.set_refresh_policy(
            RefreshPolicy::Sequential {
                minutes: 0,
                seconds: Some(13),
            }
            .normalized()
            .unwrap(),
            start,
        )?;

        let first = store.claim_case(start, &settings)?.unwrap();
        assert_eq!(first.id, ids[0]);
        let store = Store::open(&path)?;
        let second = store.claim_case(start + 590.0, &settings)?.unwrap();
        assert_eq!(second.id, ids[1]);
        finish(&store, &second, start + 591.0)?;
        assert!(store.claim_case(start + 603.0, &settings)?.is_none());

        store.write(|db| {
            db.execute(
                "UPDATE cases SET manual=1,next_check=?1 WHERE id=?2",
                params![start + 603.0, ids[3]],
            )?;
            Ok(())
        })?;
        let requested = store.claim_case(start + 603.0, &settings)?.unwrap();
        assert_eq!(requested.id, ids[3]);
        let finalized = Observation {
            summary: [
                ("판결 주문".into(), "원고승".into()),
                ("선고일자".into(), "2026.12.01".into()),
                ("확정 여부".into(), "확정됨 (2026.12.10)".into()),
            ]
            .into(),
            ..Default::default()
        };
        store.complete(&requested, finalized, start + 603.0, &settings)?;

        let third = store.claim_case(start + 604.0, &settings)?.unwrap();
        assert_eq!(third.id, ids[2]);
        finish(&store, &third, start + 610.0)?;
        assert!(store.claim_case(start + 622.0, &settings)?.is_none());

        let retried = store.claim_case(start + 623.0, &settings)?.unwrap();
        assert_eq!(retried.id, first.id);
        assert_ne!(retried.lease, first.lease);
        finish(&store, &retried, start + 630.0)?;
        let wrapped = store.claim_case(start + 643.0, &settings)?.unwrap();
        assert_eq!(wrapped.id, ids[1]);
        finish(&store, &wrapped, start + 650.0)?;
        store.set_refresh_policy(RefreshPolicy::Default, start + 660.0)?;
        assert!(store.claim_case(start + 660.0, &settings)?.is_some());
        Ok(())
    }

    #[test]
    fn sequential_checks_every_active_ongoing_case_before_due_judgments() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let at = 1_800_000_000.0;
        let ids = tracked_cases(&store, at)?;
        let followups = store.import(&[
            CaseInput {
                court: "가상법원".into(),
                case_number: "2026가단5".into(),
                party: "가상당사자".into(),
                representative: None,
            },
            CaseInput {
                court: "가상법원".into(),
                case_number: "2026가단6".into(),
                party: "가상당사자".into(),
                representative: None,
            },
        ])?;
        store.write(|db| {
            db.execute(
                "UPDATE cases SET state='awaiting_order',next_check=?1 WHERE id=?2",
                params![at + 86400.0, ids[1]],
            )?;
            db.execute("UPDATE cases SET next_check=NULL WHERE id=?1", [&ids[2]])?;
            db.execute(
                "UPDATE cases SET state='done',next_check=?1,created=-2 WHERE id=?2",
                params![at, followups[0]],
            )?;
            db.execute(
                "UPDATE cases SET active=0,created=-1 WHERE id=?1",
                [&followups[1]],
            )?;
            Ok(())
        })?;
        store.set_refresh_policy(
            RefreshPolicy::Sequential {
                minutes: 1,
                seconds: Some(5),
            },
            at,
        )?;

        for (index, expected) in [&ids[0], &ids[1], &ids[2], &followups[0], &ids[0]]
            .into_iter()
            .enumerate()
        {
            let due = at + 5.0 * index as f64;
            let job = store.claim_case(due, &settings)?.unwrap();
            assert_eq!(&job.id, expected);
            finish(&store, &job, due)?;
            assert!(store.claim_case(due + 4.0, &settings)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn fixed_hours_use_korean_time_and_do_not_repeat_a_finished_round() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cases.sqlite3");
        let store = Store::open(&path)?;
        let settings = Settings::from_env()?;
        let at = stamp(Seoul.with_ymd_and_hms(2026, 12, 1, 7, 0, 0).unwrap());
        let ids = tracked_cases(&store, at - 120.0)?;
        let policy = RefreshPolicy::Scheduled {
            hours: vec![8, 7, 8, 0],
        }
        .normalized()
        .unwrap();
        store.set_refresh_policy(policy, at - 120.0)?;
        assert!(store.claim_case(at - 1.0, &settings)?.is_none());
        let first = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(first.id, ids[0]);
        store.complete(&first, Observation::default(), at, &settings)?;
        let store = Store::open(&path)?;
        let second = store.claim_case(at + 60.0, &settings)?.unwrap();
        assert_eq!(second.id, ids[1]);
        store.fail_case(&second, "가상 조회 오류", at + 60.0, &settings)?;
        let third = store.claim_case(at + 90.0, &settings)?.unwrap();
        assert_eq!(third.id, ids[2]);
        finish(&store, &third, at + 91.0)?;
        assert!(store.claim_case(at + 92.0, &settings)?.is_none());
        assert!(store.claim_case(at + 3599.0, &settings)?.is_none());
        let next_round = store.claim_case(at + 3600.0, &settings)?.unwrap();
        assert_eq!(next_round.id, ids[0]);
        assert_eq!(
            latest_slot(at - 8.0 * 3600.0, &[0, 7, 8]),
            Some(at - 23.0 * 3600.0)
        );
        assert!(RefreshPolicy::Scheduled { hours: vec![24] }
            .normalized()
            .is_none());
        assert!(RefreshPolicy::Sequential {
            minutes: 0,
            seconds: Some(0)
        }
        .normalized()
        .is_none());
        Ok(())
    }

    #[test]
    fn converts_existing_minutes_and_recovers_seconds_after_rollback() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        store.set_meta(
            KEY,
            RefreshState {
                enabled_at: 100.0,
                ready_at: 550.0,
                policy: RefreshPolicy::Sequential {
                    minutes: 3,
                    seconds: None,
                },
                ..RefreshState::default()
            },
        )?;
        let initial = refresh_state(&store.connection()?)?;
        assert_eq!(initial.ready_at, 550.0);
        assert_eq!(
            initial.policy,
            RefreshPolicy::Sequential {
                minutes: 3,
                seconds: Some(180)
            }
        );

        let next = RefreshPolicy::Sequential {
            minutes: 0,
            seconds: Some(17),
        }
        .normalized()
        .unwrap();
        store.set_refresh_policy(next.clone(), 600.0)?;
        let mut old_state = store.meta::<serde_json::Value>(KEY)?.unwrap();
        let old_policy = old_state["policy"].as_object_mut().unwrap();
        assert_eq!(old_policy["minutes"], 1);
        old_policy.remove("seconds");
        store.set_meta(KEY, &old_state)?;
        assert_eq!(store.refresh_policy()?, next);

        old_state["enabled_at"] = serde_json::json!(700.0);
        old_state["policy"]["minutes"] = serde_json::json!(4);
        store.set_meta(KEY, &old_state)?;
        assert_eq!(
            store.refresh_policy()?,
            RefreshPolicy::Sequential {
                minutes: 4,
                seconds: Some(240)
            }
        );
        Ok(())
    }
}
