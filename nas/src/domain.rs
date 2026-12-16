use crate::config::Settings;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

#[path = "docket.rs"]
pub mod docket;

pub const UNKNOWN: &str = "확인되지 않음";
pub const UNKNOWN_APPEAL: &str = "제기 내역 확인되지 않음";
pub const NO_APPEAL: &str = "제기 내역 없음";
pub const CALENDAR_HEARING_MINUTES: i64 = 30;

pub fn terminal_result(text: &str) -> Option<&str> {
    let (label, result) = text.split_once([':', '：'])?;
    matches!(label.trim(), "종국" | "종국결과").then_some(result.trim())
}

pub fn suit_withdrawn(text: &str) -> bool {
    let result: String = terminal_result(text)
        .unwrap_or(text)
        .split_whitespace()
        .collect();
    matches!(
        result.as_str(),
        "소취하" | "소취하간주" | "소취하(간주)" | "소취하종결" | "소취하로종결" | "취하간주"
    )
}

pub fn has_order(text: &str) -> bool {
    !no_hearing_judgment_cancelled(text)
        && ![
            "",
            UNKNOWN,
            "판결선고",
            "미확인",
            "종국",
            "예정",
            "판결선고 예정",
        ]
        .contains(&terminal_result(text).unwrap_or(text).trim())
}

pub fn no_hearing_judgment_cancelled(text: &str) -> bool {
    static MARKER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?:(?:판결\s*선고(?:\s*기일)?|선고\s*기일)[\s:：(（].*?)?[\s(（\[]*무\s*변론\s*판결\s*취소\s*(?:됨)?[\s.)）\]]*$").unwrap()
    });
    MARKER.is_match(terminal_result(text).unwrap_or(text).trim())
}

pub fn hearing_result_cancelled(text: &str) -> bool {
    no_hearing_judgment_cancelled(text)
        || terminal_result(text).is_none()
            && cancelled(text)
            && !["신청", "통지서", "제출", "접수"]
                .iter()
                .any(|word| text.contains(word))
}

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Hearing {
    pub day: String,
    pub clock: String,
    pub kind: String,
    pub location: String,
    pub result: String,
}

impl Hearing {
    pub fn signature(&self) -> String {
        if self.kind == "선고" {
            format!("{}|{}", self.day, self.kind)
        } else {
            format!("{}|{}|{}", self.day, self.kind, self.clock)
        }
    }

    pub fn moment(&self, zone: Tz) -> Option<DateTime<Tz>> {
        let day = NaiveDate::parse_from_str(&self.day, "%Y-%m-%d").ok()?;
        let clock = if self.clock.is_empty() {
            "09:00"
        } else {
            &self.clock
        };
        let time = NaiveTime::parse_from_str(clock, "%H:%M").ok()?;
        zone.from_local_datetime(&day.and_time(time)).earliest()
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cancelled {
    pub day: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clock: String,
}

impl Cancelled {
    pub fn matches(&self, hearing: &Hearing) -> bool {
        self.day == hearing.day
            && self.kind == hearing.kind
            && (self.clock.is_empty() || hearing.clock.is_empty() || self.clock == hearing.clock)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Progress {
    pub day: String,
    pub content: String,
    pub result: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
}

impl Progress {
    pub fn document_action(&self) -> Option<&'static str> {
        let text: String = self.content.split_whitespace().collect();
        if matches!(self.action.as_str(), "4" | "9") {
            Some("delivery")
        } else if self.action == "3"
            || ["제출", "접수", "제출함", "접수됨"]
                .iter()
                .any(|word| text.ends_with(word))
        {
            Some("filing")
        } else if text.ends_with("송달") {
            Some("delivery")
        } else {
            None
        }
    }
}
#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Observation {
    pub summary: BTreeMap<String, String>,
    pub hearings: Vec<Hearing>,
    pub cancelled_hearings: BTreeSet<Cancelled>,
    pub cancelled_verdict_days: BTreeSet<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub no_hearing_cancelled_through: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Vec<Progress>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_progress_updates: Option<Vec<usize>>,
    pub warnings: Vec<String>,
    pub case_category: String,
    pub party_role: String,
    #[serde(skip)]
    pub docket: Option<docket::Docket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counsel: Option<docket::counsel::Counsel>,
    #[serde(skip)]
    pub party_attorneys: Option<BTreeSet<String>>,
    #[serde(skip)]
    pub higher_cases: BTreeSet<CaseReference>,
    #[serde(skip)]
    pub mediation_cases: BTreeSet<CaseReference>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub registered_higher_cases: BTreeSet<CaseReference>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub opponent_filings: BTreeSet<String>,
    pub awaiting_judgment_service: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CaseReference {
    pub court: String,
    pub number: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentStage {
    BeforeVerdict,
    AwaitingVerdict,
    CheckingOrder,
    Decided,
}

pub fn day(value: &str) -> String {
    let digits: String = value.chars().filter(char::is_ascii_digit).take(8).collect();
    if digits.len() != 8 {
        return String::new();
    }
    NaiveDate::parse_from_str(&digits, "%Y%m%d")
        .map(|d| d.to_string())
        .unwrap_or_default()
}

pub fn clock(value: &str) -> String {
    static CLOCK: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?:^|\D)([0-2]?\d:[0-5]\d)(?:\D|$)").unwrap());
    let candidate = CLOCK
        .captures(value)
        .map(|m| m[1].to_owned())
        .unwrap_or_else(|| {
            let digits: String = value.chars().filter(char::is_ascii_digit).collect();
            match digits.len() {
                4 | 6 => format!("{}:{}", &digits[..2], &digits[2..4]),
                _ => String::new(),
            }
        });
    NaiveTime::parse_from_str(&candidate, "%H:%M")
        .map(|time| time.format("%H:%M").to_string())
        .unwrap_or_default()
}

pub fn cancelled(value: &str) -> bool {
    ["변경", "취소", "연기"]
        .iter()
        .any(|word| value.contains(word))
}

pub fn trial(hearing: &Hearing) -> bool {
    ["공판", "공판준비", "변론", "변론준비", "심리", "심문"].contains(&hearing.kind.as_str())
}

pub fn kind(value: &str) -> String {
    let label = value.trim();
    let label = label.strip_prefix("무변론").unwrap_or(label);
    [
        "선고",
        "변론준비",
        "변론",
        "공판준비",
        "공판",
        "조정",
        "심문",
        "심리",
        "화해",
    ]
    .into_iter()
    .filter_map(|word| label.find(word).map(|position| (position, word)))
    .min_by_key(|(position, word)| (*position, std::cmp::Reverse(word.len())))
    .map(|(_, word)| word)
    .unwrap_or(if value.trim().is_empty() {
        "기일"
    } else {
        value.trim()
    })
    .to_owned()
}

impl Observation {
    pub fn read(value: &str) -> anyhow::Result<Self> {
        let mut observed: Self = serde_json::from_str(value)?;
        observed.normalize();
        Ok(observed)
    }

    pub fn order(&self) -> bool {
        has_order(self.text("판결 주문"))
    }

    pub fn finalized(&self) -> bool {
        let finality = self.text("확정 여부");
        finality.starts_with("확정됨") && !day(finality).is_empty()
    }

    pub fn text(&self, field: &str) -> &str {
        self.summary.get(field).map(String::as_str).unwrap_or("")
    }

    pub fn suit_withdrawal_day(&self) -> Option<String> {
        let date = day(self.text("선고일자"));
        (suit_withdrawn(self.text("판결 주문"))
            && !date.is_empty()
            && date
                <= Utc::now()
                    .with_timezone(&chrono_tz::Asia::Seoul)
                    .date_naive()
                    .to_string())
        .then_some(date)
    }

    pub fn retain_judgment(&mut self, previous: &Self) {
        // Later court responses may omit the row that cancelled a scheduled verdict.
        if !previous
            .cancelled_verdict_days
            .is_subset(&self.cancelled_verdict_days)
            || self.no_hearing_cancelled_through < previous.no_hearing_cancelled_through
        {
            self.cancelled_verdict_days.extend(
                previous
                    .cancelled_verdict_days
                    .iter()
                    .filter(|date| {
                        !self.hearings.iter().any(|hearing| {
                            hearing.kind == "선고"
                                && &hearing.day == *date
                                && !hearing.clock.is_empty()
                                && previous.cancelled_hearings.iter().any(|change| {
                                    change.kind == "선고"
                                        && change.day == hearing.day
                                        && !change.clock.is_empty()
                                        && change.clock != hearing.clock
                                })
                        })
                    })
                    .cloned(),
            );
            if self.no_hearing_cancelled_through < previous.no_hearing_cancelled_through {
                self.no_hearing_cancelled_through
                    .clone_from(&previous.no_hearing_cancelled_through);
            }
            self.normalize();
        }
        if !previous.order() || no_hearing_judgment_cancelled(self.text("판결 주문")) {
            return;
        }
        if !self.order() && previous.suit_withdrawal_day().is_some() {
            for field in ["판결 주문", "선고일자"] {
                self.summary
                    .insert(field.into(), previous.text(field).into());
            }
            self.normalize();
        }
        let old_day = day(previous.text("선고일자"));
        let new_day = day(self.text("선고일자"));
        if old_day.is_empty() && !self.order() && !self.cancelled_verdict_days.is_empty() {
            return;
        }
        if !old_day.is_empty()
            && ((!new_day.is_empty() && new_day != old_day)
                || self.cancelled_verdict_days.contains(&old_day)
                || old_day <= self.no_hearing_cancelled_through
                || !self.order()
                    && self
                        .hearings
                        .iter()
                        .any(|h| h.day > old_day && (trial(h) || h.kind == "선고")))
        {
            return;
        }
        if !self.order() {
            self.summary
                .insert("판결 주문".into(), previous.text("판결 주문").into());
        }
        let unknown = |text: &str| ["", UNKNOWN, UNKNOWN_APPEAL].contains(&text.trim());
        let no_appeal = self.text("상소제기 여부") == NO_APPEAL;
        for field in ["선고일자", "상소제기 여부", "상소사건번호", "확정 여부"]
        {
            if no_appeal && field == "상소사건번호" {
                continue;
            }
            let prior = previous.text(field);
            if unknown(self.text(field)) && !unknown(prior) {
                self.summary.insert(field.into(), prior.into());
            }
        }
    }

    pub fn normalize(&mut self) {
        self.hearings.retain(|h| !day(&h.day).is_empty());
        if !self.order()
            || suit_withdrawn(self.text("판결 주문")) && self.suit_withdrawal_day().is_none()
        {
            let today = Utc::now()
                .with_timezone(&chrono_tz::Asia::Seoul)
                .date_naive()
                .to_string();
            if let Some((date, result)) = self
                .progress
                .iter()
                .flatten()
                .filter_map(|entry| {
                    let result = [entry.result.as_str(), entry.content.as_str()]
                        .into_iter()
                        .filter_map(terminal_result)
                        .find(|result| suit_withdrawn(result))?;
                    let date = day(&entry.day);
                    (!date.is_empty() && date <= today).then_some((date, result))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
            {
                self.summary.insert("판결 주문".into(), result.into());
                self.summary
                    .insert("선고일자".into(), date.replace('-', "."));
            }
        }
        if let Some(withdrawn) = self.suit_withdrawal_day() {
            self.hearings.retain(|hearing| hearing.day <= withdrawn);
        }
        for at in self.no_hearing_cancellation_days() {
            self.cancel_no_hearing_verdict(at);
        }
        for hearing in &self.hearings {
            if hearing_result_cancelled(&hearing.result) {
                self.cancelled_hearings.insert(Cancelled {
                    day: hearing.day.clone(),
                    kind: hearing.kind.clone(),
                    clock: hearing.clock.clone(),
                });
            }
        }
        self.hearings.retain(|h| {
            !self
                .cancelled_hearings
                .iter()
                .any(|cancelled| cancelled.matches(h))
        });
        self.cancelled_verdict_days.extend(
            self.cancelled_hearings
                .iter()
                .filter(|cancelled| {
                    cancelled.kind == "선고"
                        && !self
                            .hearings
                            .iter()
                            .any(|hearing| hearing.kind == "선고" && hearing.day == cancelled.day)
                })
                .map(|cancelled| cancelled.day.clone()),
        );
        let actual = day(self.text("선고일자"));
        if !self.no_hearing_cancelled_through.is_empty()
            && actual <= self.no_hearing_cancelled_through
        {
            self.summary.insert("판결 주문".into(), UNKNOWN.into());
            self.summary.insert("선고일자".into(), UNKNOWN.into());
        }
        if self.order() {
            self.cancelled_verdict_days.remove(&actual);
        } else {
            let continued = self
                .hearings
                .iter()
                .filter(|h| trial(h))
                .map(|h| h.day.as_str())
                .max()
                .unwrap_or("");
            self.cancelled_verdict_days.extend(
                self.hearings
                    .iter()
                    .filter(|h| h.kind == "선고" && h.day.as_str() < continued)
                    .map(|h| h.day.clone()),
            );
            if !actual.is_empty() && actual.as_str() < continued {
                self.cancelled_verdict_days.insert(actual.clone());
            }
            if !actual.is_empty() && !self.scheduled_verdict_is_current(&actual) {
                self.summary.insert("선고일자".into(), UNKNOWN.into());
            }
            if matches!(self.case_category.as_str(), "민사" | "행정") {
                let cancelled_at = self
                    .cancelled_verdict_days
                    .last()
                    .map_or("", String::as_str);
                if let Some((at, result)) =
                    self.reported_terminal_result(continued.max(cancelled_at))
                {
                    let at = at.replace('-', ".");
                    let result = result.to_owned();
                    self.summary.insert("판결 주문".into(), result);
                    self.summary.insert("선고일자".into(), at);
                }
            }
        }
        let confirmed_day = self.order().then(|| day(self.text("선고일자")));
        let cutoff = self
            .cancelled_verdict_days
            .last()
            .map_or("", String::as_str);
        self.hearings.retain(|h| {
            h.kind != "선고"
                || h.day.as_str() > cutoff
                || confirmed_day.as_deref() == Some(h.day.as_str())
        });
        if let Some(index) = self.replacement_trial_index() {
            self.hearings[index].kind = "변론".into();
        }
        self.hearings
            .sort_by(|a, b| (&a.day, &a.clock, &a.kind).cmp(&(&b.day, &b.clock, &b.kind)));
    }

    fn replacement_trial_index(&self) -> Option<usize> {
        if self.order() || self.no_hearing_cancelled_through.is_empty() {
            return None;
        }

        let mut cancellations = BTreeSet::new();
        let mut trials = BTreeSet::new();
        let mut last_verdict_notice = "";
        for entry in self
            .progress
            .iter()
            .flatten()
            .filter(|entry| entry.document_action() == Some("delivery"))
        {
            let text: String = entry.content.split_whitespace().collect();
            if text.contains("무변론") && text.contains("선고기일취소통지서") {
                cancellations.insert(entry.day.as_str());
            } else if text.contains("선고기일통지서") {
                last_verdict_notice = last_verdict_notice.max(&entry.day);
            } else if text.contains("변론기일통지서") {
                trials.insert(entry.day.as_str());
            }
        }
        let date = cancellations.intersection(&trials).last().copied()?;
        if last_verdict_notice >= date {
            return None;
        }

        // Delivery rows do not identify the new slot. Only use the notices
        // when there is a single candidate after the cancelled verdict.
        let after = date.max(&self.no_hearing_cancelled_through);
        let mut hearings = self
            .hearings
            .iter()
            .enumerate()
            .filter(|(_, hearing)| hearing.day.as_str() > after);
        let (index, hearing) = hearings.next()?;
        (hearings.next().is_none()
            && matches!(hearing.kind.as_str(), "선고" | "변론")
            && hearing.result.is_empty()
            && !hearing.clock.is_empty())
        .then_some(index)
    }

    pub fn verdict_replaced_by_trial_notice(&self, previous: &Hearing) -> bool {
        previous.kind == "선고"
            && self.replacement_trial_index().is_some_and(|index| {
                let current = &self.hearings[index];
                current.kind == "변론"
                    && current.day == previous.day
                    && (previous.clock.is_empty() || current.clock == previous.clock)
            })
    }

    pub fn has_no_hearing_judgment_cancellation(&self) -> bool {
        !self.no_hearing_cancelled_through.is_empty()
            || no_hearing_judgment_cancelled(self.text("판결 주문"))
    }

    fn no_hearing_cancellation_days(&self) -> BTreeSet<String> {
        let mut days: BTreeSet<_> = self
            .hearings
            .iter()
            .filter(|h| h.kind == "선고" && no_hearing_judgment_cancelled(&h.result))
            .map(|h| day(&h.day))
            .chain(
                self.progress
                    .iter()
                    .flatten()
                    .filter(|row| {
                        no_hearing_judgment_cancelled(&row.result)
                            || no_hearing_judgment_cancelled(&row.content)
                                && !["신청", "통지서", "제출", "접수"]
                                    .iter()
                                    .any(|word| row.content.contains(word))
                    })
                    .map(|row| day(&row.day)),
            )
            .filter(|at| !at.is_empty())
            .collect();
        if no_hearing_judgment_cancelled(self.text("판결 주문")) {
            let reported = day(self.text("선고일자"));
            if !reported.is_empty() {
                days.insert(reported);
            }
        }
        days
    }

    pub fn cancel_no_hearing_verdict(&mut self, at: String) {
        if at > self.no_hearing_cancelled_through {
            self.no_hearing_cancelled_through.clone_from(&at);
        }
        self.cancelled_hearings.insert(Cancelled {
            day: at.clone(),
            kind: "선고".into(),
            clock: String::new(),
        });
        self.cancelled_verdict_days.insert(at);
    }

    fn reported_terminal_result(&self, earliest: &str) -> Option<(&str, &str)> {
        let today = Utc::now()
            .with_timezone(&chrono_tz::Asia::Seoul)
            .date_naive()
            .to_string();
        let latest_verdict = self
            .hearings
            .iter()
            .filter(|h| h.kind == "선고" && !self.cancelled_verdict_days.contains(&h.day))
            .map(|h| h.day.as_str())
            .max()
            .unwrap_or("");
        let active_since = earliest.max(latest_verdict);
        let hearings = self
            .hearings
            .iter()
            .map(|h| (&h.day, h.result.as_str(), ""));
        let progress = self
            .progress
            .iter()
            .flatten()
            .map(|p| (&p.day, p.result.as_str(), p.content.as_str()));
        hearings
            .chain(progress)
            .filter(|(at, result, content)| {
                at.as_str() >= active_since
                    && *at <= &today
                    && !self.cancelled_verdict_days.contains(*at)
                    && ![result, content].iter().any(|text| {
                        hearing_result_cancelled(text)
                            || terminal_result(text).is_none() && text.contains("예정")
                    })
            })
            .filter_map(|(at, result, content)| {
                let result = terminal_result(result).or_else(|| terminal_result(content))?;
                (has_order(result) && !day(at).is_empty()).then_some((at.as_str(), result))
            })
            .max_by_key(|(at, _)| *at)
    }

    pub fn next(&self, now: DateTime<Tz>) -> Option<&Hearing> {
        let today = now.date_naive().to_string();
        self.hearings.iter().find(|h| {
            h.day > today
                || h.day == today
                    && (h.clock.is_empty()
                        || h.moment(now.timezone()).is_some_and(|moment| moment >= now))
        })
    }

    fn verdict_day(&self, remembered: &str) -> String {
        let reported = day(self.text("선고일자"));
        if !reported.is_empty() && (self.order() || self.scheduled_verdict_is_current(&reported)) {
            return reported;
        }
        if let Some(hearing) = self.hearings.iter().rev().find(|h| h.kind == "선고") {
            return hearing.day.clone();
        }
        let resumed = !self.order()
            && self
                .hearings
                .iter()
                .any(|h| trial(h) && h.day.as_str() > remembered);
        if resumed
            || !self.scheduled_verdict_is_current(remembered)
            || no_hearing_judgment_cancelled(self.text("판결 주문"))
        {
            return String::new();
        }
        remembered.to_owned()
    }

    fn scheduled_verdict_is_current(&self, at: &str) -> bool {
        !at.is_empty()
            && self
                .cancelled_verdict_days
                .last()
                .is_none_or(|latest| at > latest.as_str())
            && (!self
                .hearings
                .iter()
                .any(|hearing| hearing.day == at && trial(hearing))
                || self
                    .hearings
                    .iter()
                    .any(|hearing| hearing.day == at && hearing.kind == "선고"))
    }

    pub fn judgment_stage(
        &self,
        today: &str,
        upcoming: Option<&Hearing>,
        remembered: &str,
    ) -> JudgmentStage {
        if self.order() {
            return JudgmentStage::Decided;
        }
        if let Some(hearing) = upcoming.filter(|h| h.kind == "선고") {
            return if hearing.day.as_str() > today {
                JudgmentStage::AwaitingVerdict
            } else {
                JudgmentStage::CheckingOrder
            };
        }
        let verdict_day = self.verdict_day(remembered);
        if !verdict_day.is_empty() && verdict_day.as_str() <= today {
            JudgmentStage::CheckingOrder
        } else {
            JudgmentStage::BeforeVerdict
        }
    }

    pub fn interval(&self, now: DateTime<Tz>) -> Value {
        let today = now.date_naive().to_string();
        let previous = self.hearings.iter().rev().find(|h| {
            h.day < today
                || h.day == today
                    && !h.clock.is_empty()
                    && h.moment(now.timezone()).is_some_and(|moment| moment <= now)
        });
        let upcoming = self.next(now);
        let end = upcoming.map_or(today.as_str(), |h| h.day.as_str());
        let entries: Vec<_> = self
            .progress
            .iter()
            .flatten()
            .filter(|row| {
                previous.is_none_or(|h| h.day <= row.day)
                    && row.day <= today
                    && (upcoming.is_none() || row.day.as_str() < end)
            })
            .collect();
        json!({"previous":previous,"next":upcoming,"through":end,"entries":entries})
    }

    pub fn calendar_hearings(&self, now: DateTime<Tz>) -> Vec<Hearing> {
        let today = now.date_naive().to_string();
        let upcoming: Vec<_> = self
            .hearings
            .iter()
            .filter(|h| h.moment(now.timezone()).is_some_and(|moment| moment >= now))
            .collect();
        let mut chosen = BTreeMap::new();
        for h in self
            .hearings
            .iter()
            .filter(|h| h.day == today)
            .chain(
                upcoming
                    .iter()
                    .copied()
                    .take_while(|h| h.day == upcoming[0].day),
            )
            .chain(
                self.hearings
                    .iter()
                    .rev()
                    .find(|h| h.kind == "선고" && h.day <= today),
            )
        {
            chosen.insert(h.signature(), h.clone());
        }
        let verdict = day(self.text("선고일자"));
        if !verdict.is_empty() && self.order() && !suit_withdrawn(self.text("판결 주문")) {
            let hearing = Hearing {
                day: verdict,
                kind: "선고".into(),
                ..Default::default()
            };
            chosen.entry(hearing.signature()).or_insert(hearing);
        }
        let mut result: Vec<_> = chosen.into_values().collect();
        result.sort_by(|a, b| (&a.day, &a.clock).cmp(&(&b.day, &b.clock)));
        result
    }
}

pub fn local(now: f64, zone: Tz) -> DateTime<Tz> {
    DateTime::from_timestamp_millis((1000.0 * now) as i64)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .with_timezone(&zone)
}

pub fn stamp(moment: DateTime<Tz>) -> f64 {
    moment.timestamp_millis() as f64 / 1000.0
}

pub fn at_hour(now: DateTime<Tz>, hour: u32) -> DateTime<Tz> {
    now.date_naive()
        .and_hms_opt(hour, 0, 0)
        .and_then(|time| now.timezone().from_local_datetime(&time).earliest())
        .unwrap_or(now)
}

pub fn tomorrow(now: DateTime<Tz>, hour: u32) -> DateTime<Tz> {
    at_hour(now + Duration::days(1), hour)
}

const REGULAR_HOURS: [u32; 4] = [9, 11, 14, 17];

pub fn next_regular_check(now: DateTime<Tz>) -> DateTime<Tz> {
    let seoul = now.with_timezone(&chrono_tz::Asia::Seoul);
    REGULAR_HOURS
        .into_iter()
        .map(|hour| at_hour(seoul, hour))
        .find(|due| *due > seoul)
        .unwrap_or_else(|| tomorrow(seoul, REGULAR_HOURS[0]))
        .with_timezone(&now.timezone())
}

pub fn regular_check_due(at: f64) -> bool {
    let seoul = local(at, chrono_tz::Asia::Seoul);
    REGULAR_HOURS.contains(&seoul.hour()) && stamp(at_hour(seoul, seoul.hour())) == at
}

pub fn reserve_regular_checks(now: DateTime<Tz>, count: u32, limit: u32) -> bool {
    let seoul = now.with_timezone(&chrono_tz::Asia::Seoul);
    let remaining = REGULAR_HOURS
        .iter()
        .filter(|&&hour| at_hour(seoul, hour) > seoul)
        .count();
    count.saturating_add(remaining as u32) >= limit.max(REGULAR_HOURS.len() as u32)
}

pub struct Schedule {
    pub state: &'static str,
    pub next: Option<f64>,
    pub verdict_day: String,
    pub count: u32,
    pub count_day: String,
}

pub fn schedule(
    s: &Settings,
    now: DateTime<Tz>,
    o: &Observation,
    remembered: &str,
    previous_count: u32,
    count_day: &str,
) -> Schedule {
    let today = now.date_naive().to_string();
    let verdict_day = o.verdict_day(remembered);
    let mut count = if count_day == today {
        previous_count
    } else {
        0
    };
    let regular = next_regular_check(now);
    let (state, next) = if o.order() {
        ("done", (!o.finalized()).then(|| stamp(regular)))
    } else {
        let start = at_hour(now, s.watch_start_hour);
        let end = at_hour(now, s.watch_end_hour);
        if !verdict_day.is_empty() && verdict_day <= today {
            let first = o
                .hearings
                .iter()
                .find(|h| h.kind == "선고" && h.day == today)
                .and_then(|h| h.moment(now.timezone()))
                .map_or(start, |at| {
                    start.max(at + Duration::minutes(s.hearing_delay_minutes))
                });
            if now >= first {
                count = count.saturating_add(1);
            }
            let due = if reserve_regular_checks(now, count, s.verdict_checks_per_day) {
                regular
            } else if now < first && first < end {
                first
            } else if now < end && count < s.verdict_checks_per_day {
                (now + Duration::minutes(s.verdict_retry_minutes)).min(end)
            } else {
                tomorrow(now, s.watch_start_hour)
            };
            ("awaiting_order", Some(stamp(due.min(regular))))
        } else {
            let mut due = (now + Duration::hours(s.base_poll_hours)).min(regular);
            for time in o.hearings.iter().filter_map(|h| h.moment(now.timezone())) {
                let candidate = time + Duration::minutes(s.hearing_delay_minutes);
                if candidate > now {
                    due = due.min(candidate);
                }
            }
            if o.hearings.iter().any(|h| h.day == today) {
                if now.hour() < s.watch_start_hour {
                    due = due.min(start);
                } else if now < end {
                    due = due.min(now + Duration::hours(3)).min(end);
                }
            }
            ("monitoring", Some(stamp(due)))
        }
    };
    Schedule {
        state,
        next,
        verdict_day,
        count,
        count_day: today,
    }
}

pub fn event_payload(
    id: &str,
    court: &str,
    number: &str,
    party: &str,
    h: &Hearing,
    o: &Observation,
    zone: Tz,
) -> Option<Value> {
    let mut title = format!("[{}] {court} {number}", h.kind);
    let mut lines = vec![
        format!("법원: {court}"),
        format!("사건번호: {number}"),
        format!("당사자: {party}"),
        format!("기일: {}", h.kind),
    ];
    if !h.result.is_empty() {
        lines.push(format!("기일 결과: {}", h.result));
    }
    if o.hearings
        .iter()
        .rev()
        .find(|previous| previous.day < h.day)
        .is_some_and(|previous| {
            o.opponent_filings
                .range(previous.day.clone()..h.day.clone())
                .next()
                .is_some()
        })
    {
        lines.push("상대측 준비서면 제출됨".into());
    }
    if h.kind == "선고" && o.order() && day(o.text("선고일자")) == h.day {
        title = format!("[선고·주문 확인] {court} {number}");
        lines.extend([
            "".into(),
            "판결 주문 / 종국결과".into(),
            o.text("판결 주문").into(),
            "".into(),
            format!(
                "상소제기 여부: {}",
                o.summary
                    .get("상소제기 여부")
                    .map_or(UNKNOWN, String::as_str)
            ),
            format!(
                "상소사건번호: {}",
                o.summary
                    .get("상소사건번호")
                    .map_or(UNKNOWN, String::as_str)
            ),
        ]);
    }
    let description = calendar_description(&lines);
    let (start, end) = if h.clock.is_empty() {
        let end = NaiveDate::parse_from_str(&h.day, "%Y-%m-%d")
            .ok()?
            .succ_opt()?
            .to_string();
        (json!({"date":h.day}), json!({"date":end}))
    } else {
        let start = h.moment(zone)?;
        let timezone = zone.name();
        (
            json!({"dateTime":start.to_rfc3339(),"timeZone":timezone}),
            json!({"dateTime":(start + Duration::minutes(CALENDAR_HEARING_MINUTES)).to_rfc3339(),"timeZone":timezone}),
        )
    };
    Some(
        json!({"summary":title,"description":description,"location":if h.location.is_empty(){court}else{&h.location},
        "visibility":"private","extendedProperties":{"private":{"app":"court-monitor","case_id":id}},"start":start,"end":end}),
    )
}

pub fn calendar_description(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| {
            html_escape::encode_text(line)
                .replace('"', "&quot;")
                .replace('\'', "&#x27;")
        })
        .collect::<Vec<_>>()
        .join("<br>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict_stage(o: &Observation, utc: &str, remembered: &str) -> JudgmentStage {
        let moment = DateTime::parse_from_rfc3339(utc)
            .unwrap()
            .with_timezone(&chrono_tz::Asia::Seoul);
        o.judgment_stage(&moment.date_naive().to_string(), o.next(moment), remembered)
    }

    #[test]
    fn upcoming_verdict_switches_to_checking_at_seoul_midnight() {
        let mut observation = Observation {
            hearings: vec![Hearing {
                day: "2026-11-28".into(),
                clock: "14:00".into(),
                kind: "선고".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            verdict_stage(&observation, "2026-11-27T14:59:59Z", ""),
            JudgmentStage::AwaitingVerdict
        );
        for utc in [
            "2026-11-27T15:00:00Z",
            "2026-11-28T06:00:00Z",
            "2026-11-30T00:00:00Z",
        ] {
            assert_eq!(
                verdict_stage(&observation, utc, ""),
                JudgmentStage::CheckingOrder
            );
        }
        observation
            .summary
            .insert("판결 주문".into(), "청구를 기각한다.".into());
        assert_eq!(
            verdict_stage(&observation, "2026-11-28T06:00:00Z", ""),
            JudgmentStage::Decided
        );
    }

    #[test]
    fn ordinary_next_hearing_stays_before_verdict_and_cancelled_dates_are_ignored() {
        let mut observation = Observation {
            hearings: vec![
                Hearing {
                    day: "2026-11-22".into(),
                    kind: "선고".into(),
                    result: "기일 변경".into(),
                    ..Default::default()
                },
                Hearing {
                    day: "2026-11-27".into(),
                    kind: "변론".into(),
                    ..Default::default()
                },
                Hearing {
                    day: "2026-11-30".into(),
                    kind: "선고".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        observation.normalize();
        assert_eq!(
            verdict_stage(&observation, "2026-11-26T00:00:00Z", "2026-11-22"),
            JudgmentStage::BeforeVerdict
        );
        observation.hearings.clear();
        assert_eq!(
            verdict_stage(&observation, "2026-11-26T00:00:00Z", "2026-11-22"),
            JudgmentStage::BeforeVerdict
        );
        assert_eq!(
            verdict_stage(&observation, "2026-11-26T00:00:00Z", "2026-11-23"),
            JudgmentStage::CheckingOrder
        );
    }
}
