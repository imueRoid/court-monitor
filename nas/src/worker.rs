use crate::{
    config::Settings,
    court::Court,
    diagnostics::{error_kind, Journal, Source},
    domain::Observation,
    google::Google,
    store::{now, CaseJob, Store},
};
use anyhow::Result;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

struct Worker {
    store: Store,
    settings: Arc<Settings>,
    client: Option<Court>,
    last_request: f64,
    last_checkpoint: f64,
}

impl Worker {
    async fn client(&mut self) -> Result<&mut Court> {
        if self.client.is_none() {
            let client = Court::connect().await?;
            let courts = client.courts.keys().cloned().collect::<Vec<_>>();
            let store = self.store.clone();
            spawn_blocking(move || store.set_meta("courts", courts)).await??;
            self.client = Some(client);
        }
        Ok(self.client.as_mut().expect("court client was initialized"))
    }

    async fn tick(&mut self) -> Result<()> {
        let at = now();
        let should_claim = at - self.last_request >= self.settings.request_gap_seconds as f64;
        self.store.heartbeat(at);
        // Keep the live heartbeat on every tick. Persist a recovery checkpoint
        // less often, independently of court scheduling and the DB health probe.
        let checkpoint = at - self.last_checkpoint >= 30.0 || at < self.last_checkpoint;
        if !should_claim && !checkpoint {
            return Ok(());
        }
        let store = self.store.clone();
        let settings = self.settings.clone();
        let job = spawn_blocking(move || {
            if checkpoint {
                store.set_meta("worker_heartbeat", at)?;
            }
            if should_claim {
                store.claim_case(at, &settings)
            } else {
                Ok(None)
            }
        })
        .await??;
        if checkpoint {
            self.last_checkpoint = at;
        }
        let Some(job) = job else {
            return Ok(());
        };
        self.last_request = at;
        let result = match self.client().await {
            Ok(client) => {
                client
                    .lookup(
                        &job.court,
                        &job.number,
                        &job.party,
                        &job.lawyer_name,
                        &job.tracked_party,
                    )
                    .await
            }
            Err(err) => Err(err),
        };
        if result.is_err() {
            self.client = None;
        }
        let store = self.store.clone();
        let settings = self.settings.clone();
        spawn_blocking(move || save_lookup(&store, &job, result, at, &settings)).await?
    }
}

fn save_lookup(
    store: &Store,
    job: &CaseJob,
    result: Result<Observation>,
    at: f64,
    settings: &Settings,
) -> Result<()> {
    match result {
        Ok(observed) => store
            .complete(job, observed, at, settings)
            .or_else(|error| {
                let message = format!("조회 결과 저장 실패 · {}", error_kind(&error));
                store.fail_case(job, &message, at, settings)?;
                Err(error)
            }),
        Err(error) => store.fail_case(job, &error.to_string(), at, settings),
    }
}

fn report(journal: &Journal, operation: &str, error: &anyhow::Error, last: &mut Option<Instant>) {
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
        return;
    }
    *last = Some(Instant::now());
    journal.record(
        Source::Server,
        format_args!("{operation}: {}", error_kind(error)),
    );
}

pub async fn court(store: Store, settings: Arc<Settings>, journal: Journal) {
    let mut jobs = Worker {
        store,
        settings,
        client: None,
        last_request: 0.0,
        last_checkpoint: 0.0,
    };
    let mut last_error = None;
    if let Err(error) = jobs.client().await {
        report(
            &journal,
            "Court directory could not be loaded",
            &error,
            &mut last_error,
        );
        last_error = None;
    }
    loop {
        if let Err(error) = jobs.tick().await {
            report(&journal, "Court worker error", &error, &mut last_error);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn calendar(google: Arc<Google>, journal: Journal) {
    let mut last_error = None;
    loop {
        if let Err(error) = google.sync_one().await {
            report(&journal, "Calendar worker error", &error, &mut last_error);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{CaseInput, CaseScope, RefreshPolicy};

    #[test]
    fn store_error_records_the_attempt_and_releases_the_sequential_queue() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let store = Store::open(&folder.path().join("cases.sqlite3"))?;
        let settings = Settings::from_env()?;
        let cases = store.import(&[1, 2].map(|number| CaseInput {
            court: "가상법원".into(),
            case_number: format!("2026가단{number}"),
            party: "가상당사자".into(),
            representative: None,
        }))?;
        let at = now();
        let last_success = at - 3600.0;
        store.write(|db| {
            db.execute(
                "UPDATE cases SET created=1,last_checked=?1 WHERE id=?2",
                rusqlite::params![last_success, cases[0]],
            )?;
            db.execute("UPDATE cases SET created=2 WHERE id=?1", [&cases[1]])?;
            db.execute_batch(
                "CREATE TRIGGER rejected_lookup BEFORE UPDATE OF last_checked ON cases
                BEGIN SELECT RAISE(ABORT,'fixture'); END;",
            )?;
            Ok(())
        })?;
        store.set_refresh_policy(
            RefreshPolicy::Sequential {
                minutes: 1,
                seconds: Some(1),
            },
            at,
        )?;
        let first = store.claim_case(at, &settings)?.unwrap();
        assert_eq!(first.id, cases[0]);
        assert!(save_lookup(&store, &first, Ok(Observation::default()), at, &settings).is_err());
        let rows = store.page("", 1, 10, CaseScope::Ongoing, settings.timezone, false)?;
        let failed = rows["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == cases[0])
            .unwrap();
        assert_eq!(failed["last_checked"], last_success);
        assert_eq!(failed["last_attempt"], at);
        assert!(failed["last_error"]
            .as_str()
            .unwrap()
            .starts_with("조회 결과 저장 실패"));
        assert_eq!(failed["refresh_pending"], false);
        let second = store.claim_case(now() + 2.0, &settings)?.unwrap();
        assert_eq!(second.id, cases[1]);
        Ok(())
    }
}
