use crate::{
    court::plain,
    domain::{day, Observation},
};
use chrono::{Datelike, Days, Months, NaiveDate, Weekday};
use regex::Regex;
use serde_json::Value;
use std::{collections::BTreeSet, sync::LazyLock};
use unicode_normalization::UnicodeNormalization;

#[path = "counsel.rs"]
pub mod counsel;

pub const CORRECTION: &str = "보정명령 제출";
pub const APPEAL: &str = "항소이유서 제출마감일";
const FILE_APPEAL: &str = "항소 제기 마감일";

#[derive(Clone, Debug, Default)]
pub struct Docket {
    own_side: String,
    appellant: bool,
    appeal_filed: String,
    represented_party: String,
    multiple_parties: bool,
    deliveries: Vec<Service>,
    extension: bool,
    judgment_received: Option<NaiveDate>,
    counsel_firm: String,
}

#[derive(Clone, Debug)]
struct Service {
    document: String,
    recipient: String,
    sent: String,
    received: String,
    source: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reminder {
    pub signature: String,
    pub kind: &'static str,
    pub date: NaiveDate,
    pub basis: String,
    pub source: String,
}

pub enum JudgmentDeadline {
    None,
    WaitingForService,
    Scheduled(Reminder),
}

fn rows(data: &Value) -> impl Iterator<Item = &Value> {
    data.as_array().into_iter().flatten()
}

fn compact(text: &str) -> String {
    text.nfc().filter(|ch| !ch.is_whitespace()).collect()
}

fn side(text: &str) -> &str {
    // Prefer longer designations such as 피고인 and 피항소인.
    [
        "피항소인",
        "피재항고인",
        "피항고인",
        "피상고인",
        "피신청인",
        "피청구인",
        "피고인",
        "항소인",
        "재항고인",
        "항고인",
        "상고인",
        "신청인",
        "청구인",
        "채권자",
        "채무자",
        "검사",
        "원고",
        "피고",
    ]
    .into_iter()
    .find(|role| text.trim_start().starts_with(role))
    .unwrap_or("")
}

fn against(own: &str, other: &str) -> bool {
    [
        ("원고", "피고"),
        ("피고인", "검사"),
        ("신청인", "피신청인"),
        ("청구인", "피청구인"),
        ("채권자", "채무자"),
        ("항소인", "피항소인"),
        ("항고인", "피항고인"),
        ("재항고인", "피재항고인"),
        ("상고인", "피상고인"),
    ]
    .iter()
    .any(|&(a, b)| (own, other) == (a, b) || (own, other) == (b, a))
}

const REPRESENTATIVE_LABELS: [&str; 7] = [
    "담당변호사",
    "소송대리인",
    "법정대리인",
    "국선변호인",
    "변호인",
    "대리인",
    "변호사",
];

fn represents(text: &str) -> Option<&str> {
    REPRESENTATIVE_LABELS
        .into_iter()
        .filter_map(|label| text.rsplit_once(label))
        .min_by_key(|(_, name)| name.len())
        .map(|(_, name)| name.trim().trim_start_matches([':', '：']))
}

fn is_appellant(text: &str) -> bool {
    compact(text).replace("피항소인", "").contains("항소인")
}

fn case_appeal(number: &str, category: &str) -> Option<u64> {
    match (category, case_kind(number)) {
        ("형사", "노") => Some(20),
        ("민사", "나") => Some(40),
        _ => None,
    }
}

fn case_kind(number: &str) -> &str {
    number
        .get(4..)
        .unwrap_or_default()
        .trim_end_matches(|c: char| c.is_ascii_digit())
}

fn receipt_date(result: &str) -> String {
    static RECEIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?P<date>20[0-9]{2}[.\-/ ]?[0-9]{1,2}[.\-/ ]?[0-9]{1,2})\s*\.?\s*(?:(?:[0-9]{1,2}:[0-9]{2}|[0-9]{1,2}시)\s*)?(?:도달|송달\s*(?:완료|간주|됨)|발송송달)")
            .unwrap()
    });
    let date = RECEIPT
        .captures(result)
        .map_or("", |m| m.name("date").unwrap().as_str());
    for format in ["%Y%m%d", "%Y.%m.%d", "%Y-%m-%d", "%Y/%m/%d", "%Y %m %d"] {
        if let Ok(date) = NaiveDate::parse_from_str(date, format) {
            return date.to_string();
        }
    }
    String::new()
}

fn completed_delivery(row: &Value, sent: &str, content: &str) -> Option<Service> {
    let result = plain(&row["progRslt"]);
    let outcome = compact(&result);
    if [
        "미도달",
        "미송달",
        "미확인",
        "송달불능",
        "폐문부재",
        "수취인불명",
        "주소불명",
        "이사불명",
        "반송",
        "수취거절",
        "송달취소",
        "송달예정",
    ]
    .iter()
    .any(|failure| outcome.contains(failure))
    {
        return None;
    }
    let fields = plain(&row["dlvRInf"]);
    let parts: Vec<_> = fields.split('*').collect();
    // The court's public display defines these two layouts for document, recipient and receipt.
    let (document, recipient, received) = match parts.as_slice() {
        [_, document, role, name, _, received, ..] => (
            (*document).to_owned(),
            format!("{role} {name}"),
            day(received),
        ),
        [document, role, _, received] => (
            (*document).to_owned(),
            format!("{role} {}", plain(&row["progCtt2"])),
            day(received),
        ),
        _ => {
            let (recipient, document) = content
                .split_once("에게")
                .or_else(|| content.split_once("에 대한"))?;
            if !document.contains("송달")
                && !matches!(plain(&row["progCttDvs"]).as_str(), "4" | "9")
            {
                return None;
            }
            (
                document.trim().to_owned(),
                recipient.trim().to_owned(),
                String::new(),
            )
        }
    };
    let received = if !received.is_empty() {
        received
    } else if outcome.contains("발송송달") || outcome == "송달간주(발송)" {
        let date = receipt_date(&result);
        if date.is_empty() {
            sent.to_owned()
        } else {
            date
        }
    } else {
        receipt_date(&result)
    };
    if received.is_empty() || received.as_str() < sent {
        return None;
    }
    Some(Service {
        document,
        recipient,
        sent: sent.into(),
        received,
        source: [content, result.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
            .chars()
            .take(1000)
            .collect(),
    })
}

impl Docket {
    pub fn bind_counsel(&mut self, counsel: &counsel::Counsel) {
        self.counsel_firm = compact(&counsel.firm);
    }

    pub fn observe(
        data: &Value,
        progress: Option<&Value>,
        party: &str,
        role: &str,
        category: &str,
    ) -> (Self, BTreeSet<String>) {
        let own_side = side(role);
        let criminal = category == "형사";
        let own_rows = rows(
            &data[if criminal {
                "dlt_acsCttLst"
            } else {
                "dlt_btprtCttLst"
            }],
        )
        .filter(|row| criminal || side(&plain(&row["btprtDvsNm"])) == own_side)
        .count();
        let mut docket = Self {
            own_side: own_side.to_owned(),
            multiple_parties: own_rows > 1,
            represented_party: compact(party),
            appellant: is_appellant(role)
                || criminal
                    && own_side == "피고인"
                    && own_rows <= 1
                    && !day(&plain(&data["dma_csBasCtt"]["acsApelPrpndYmd"])).is_empty()
                    && matches!(
                        plain(&data["dma_csBasCtt"]["apelCrmcsLwstRltnrDvsCd"]).as_str(),
                        "02" | "03" | "14"
                    )
                || own_rows <= 1
                    && !own_side.is_empty()
                    && rows(&data["dlt_aplntCttLst"])
                        .any(|row| side(&plain(&row["btprtDvsNm"])) == own_side),
            ..Self::default()
        };
        if !criminal && !own_side.is_empty() {
            docket.judgment_received = rows(&data["dlt_btprtCttLst"])
                .filter(|row| {
                    side(&plain(&row["btprtDvsNm"])) == own_side
                        && (own_rows == 1
                            || compact(&plain(&row["btprtNm"])) == docket.represented_party)
                })
                .filter_map(|row| parsed_date(&day(&plain(&row["adjdocRchYmd"]))))
                .min();
        }
        let mut opponent_filings = BTreeSet::new();
        for row in rows(&data["dlt_hrngProgCurst"])
            .chain(progress.into_iter().flat_map(|p| rows(&p["dlt_csProgCtt"])))
        {
            let at = day(&plain(&row["progYmd"]));
            if at.is_empty() {
                continue;
            }
            let mut content = plain(&row["progCtt"]);
            if content.is_empty() {
                content = ["progCtt1", "progCtt2", "progCtt3", "progDts"]
                    .map(|key| plain(&row[key]))
                    .join(" ");
            }
            let text = compact(&content);
            let actor = side(&content);
            let action = plain(&row["progCttDvs"]);
            let submitted = action == "3"
                || ["제출", "접수", "제출함", "접수됨"]
                    .iter()
                    .any(|word| text.ends_with(word));
            if submitted && against(own_side, actor) {
                opponent_filings.insert(at.clone());
            }
            if !own_side.is_empty()
                && actor == own_side
                && (!docket.multiple_parties
                    || !docket.represented_party.is_empty()
                        && text.contains(&docket.represented_party))
                && ["항소장제출", "항소장접수", "항소제기", "항소"]
                    .iter()
                    .any(|word| text.ends_with(word))
                && (docket.appeal_filed.is_empty() || at < docket.appeal_filed)
            {
                docket.appeal_filed.clone_from(&at);
                docket.appellant = true;
            }
            if !own_side.is_empty()
                && actor == own_side
                && (!docket.multiple_parties
                    || !docket.represented_party.is_empty()
                        && text.contains(&docket.represented_party))
                && extension_order(&text)
            {
                docket.extension = true;
            }
            if let Some(service) = completed_delivery(row, &at, &content) {
                docket.deliveries.push(service);
            }
        }
        for row in rows(&data["dlt_rcntSbmsnDocmtLst"]) {
            let at = day(&plain(&row["ofdocRcptYmd"]));
            let content = ["content1", "content2", "content3"]
                .map(|key| plain(&row[key]))
                .join(" ");
            if !at.is_empty() && against(own_side, side(&content)) {
                opponent_filings.insert(at);
            }
        }
        (docket, opponent_filings)
    }

    fn representative_matches(&self, recipient: &str, name: &str) -> bool {
        let who = side(recipient);
        if name.is_empty() || against(&self.own_side, who) {
            return false;
        }
        REPRESENTATIVE_LABELS
            .into_iter()
            .filter_map(|label| {
                recipient
                    .split_once(label)
                    .map(|(_, candidate)| candidate.trim())
            })
            .chain(std::iter::once(recipient))
            .any(|candidate| {
                counsel::listed_attorney(candidate, name)
                    || !self.counsel_firm.is_empty()
                        && who == self.own_side
                        && compact(candidate) == self.counsel_firm
            })
    }

    pub fn reminders(
        &self,
        number: &str,
        category: &str,
        representative: &str,
        today: NaiveDate,
    ) -> Vec<Reminder> {
        let representative = compact(representative);
        let mut reminders = Vec::new();
        let mut appeal_received = None;
        let mut extension = self.extension;
        let period = case_appeal(number, category);
        let civil_applies = number.get(..4).is_some_and(|year| year >= "2026")
            || self.appeal_filed.as_str() >= "2025-03-01";
        for service in &self.deliveries {
            let Ok(received) = NaiveDate::parse_from_str(&service.received, "%Y-%m-%d") else {
                continue;
            };
            if received > today {
                continue;
            }
            let document = compact(&service.document);
            let mine = self.representative_matches(&service.recipient, &representative);
            let own_party = self.is_represented_party(&service.recipient);
            if mine && (document.contains("보정명령") || document.contains("보정권고")) {
                if let Some(date) = received
                    .checked_add_days(Days::new(7))
                    .filter(|date| date >= &today)
                {
                    let document = document.trim_end_matches("송달");
                    reminders.push(Reminder {
                        signature: format!(
                            "reminder|correction|{}|{document}|{}",
                            service.sent, service.received
                        ),
                        kind: CORRECTION,
                        date,
                        basis: format!(
                            "{} 도달 {} · 도달일로부터 7일 후 알림",
                            service.document, service.received
                        ),
                        source: service.source.clone(),
                    });
                }
            }
            extension |= period == Some(40) && (mine || own_party) && extension_order(&document);
            if period.is_some()
                && (period != Some(40) || civil_applies)
                && (document.contains("항소기록접수통지") || document.contains("소송기록접수통지"))
                && (mine || period == Some(40) && own_party)
                && (self.appellant || is_appellant(&service.recipient))
                && (!compact(&service.recipient).starts_with("피항소인")
                    || is_appellant(&service.recipient))
            {
                if appeal_received
                    .as_ref()
                    .is_none_or(|(earlier, _)| received < *earlier)
                {
                    appeal_received = Some((received, service));
                }
            }
        }
        if let Some(((received, service), days)) = appeal_received.zip(period) {
            let extended = days == 40 && extension;
            if let Some((date, holiday_verified)) =
                appeal_due(received, days, extended).filter(|(date, _)| date >= &today)
            {
                let extension = if extended { " 및 연장 1개월" } else { "" };
                let condition = if days == 40 {
                    "\n항소장에 항소이유를 기재하지 않은 경우의 제출기한입니다."
                } else {
                    ""
                };
                let holiday_note = if holiday_verified {
                    ""
                } else {
                    "\n해당 연도의 공휴일 자료가 아직 없어 법원에 제출마감일을 확인하세요."
                };
                reminders.push(Reminder {
                    signature: "reminder|appeal".into(),
                    kind: if holiday_verified { APPEAL } else { "항소이유서 제출마감일 확인" },
                    date,
                    basis: format!("{category} · 기록접수통지 도달 {received} · {days}일{extension}{condition}{holiday_note}\n법원 송달 내역과 연장 결정에 기재된 기한을 확인하세요."),
                    source: service.source.clone(),
                });
            }
        }
        reminders
    }

    fn is_represented_party(&self, recipient: &str) -> bool {
        if self.own_side.is_empty()
            || side(recipient) != self.own_side
            || self.represented_party.is_empty()
            || represents(recipient).is_some()
        {
            return false;
        }
        let tail = recipient
            .trim_start()
            .trim_start_matches(self.own_side.as_str());
        let tail = tail.trim_start_matches(|c: char| c.is_whitespace() || c.is_ascii_digit());
        let name = tail
            .strip_prefix(['(', '（'])
            .and_then(|s| s.split_once([')', '）']))
            .map_or(tail, |(_, name)| name);
        compact(name) == self.represented_party
    }

    fn judgment_service(
        &self,
        representative: &str,
        judgment: NaiveDate,
        today: NaiveDate,
    ) -> Option<(NaiveDate, Option<&Service>)> {
        let name = compact(representative);
        self.judgment_received
            .into_iter()
            .map(|date| (date, None))
            .chain(self.deliveries.iter().filter_map(|service| {
                let document = compact(&service.document);
                if ["판결정본", "판결서", "판결문"]
                    .iter()
                    .any(|word| document.contains(word))
                    && !["판결서열람", "판결문열람", "판결문제공", "판결문공개"]
                        .iter()
                        .any(|word| document.contains(word))
                    && (self.representative_matches(&service.recipient, &name)
                        || self.is_represented_party(&service.recipient))
                {
                    parsed_date(&service.received).map(|date| (date, Some(service)))
                } else {
                    None
                }
            }))
            .filter(|(date, _)| *date >= judgment && *date <= today)
            .min_by_key(|(date, service)| (*date, service.is_none()))
    }
}

fn parsed_date(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

pub fn judgment_deadline(
    observed: &Observation,
    number: &str,
    representative: &str,
    today: NaiveDate,
) -> JudgmentDeadline {
    let (civil, days) = match case_kind(number) {
        "가합" | "가단" | "가소" | "구합" | "구단" => (true, 14),
        "고합" | "고단" | "고정" => (false, 7),
        _ => return JudgmentDeadline::None,
    };
    if observed.finalized() {
        return JudgmentDeadline::None;
    }
    let order = compact(observed.text("판결 주문"));
    let settled_without_judgment = [
        "취하",
        "소취하",
        "조정성립",
        "화해성립",
        "화해권고결정",
        "화해간주",
        "조정에갈음하는결정",
        "소장각하명령",
        "공소기각결정",
        "이송",
    ]
    .iter()
    .any(|word| order.starts_with(word));
    if settled_without_judgment {
        return JudgmentDeadline::None;
    }
    let judgment = parsed_date(&day(observed.text("선고일자")))
        .filter(|_| observed.order())
        .or_else(|| {
            observed
                .hearings
                .iter()
                .filter(|h| {
                    h.kind == "선고"
                        && matches!(
                            compact(&h.result).as_str(),
                            "선고" | "판결선고" | "선고완료"
                        )
                })
                .filter_map(|h| parsed_date(&h.day))
                .max()
        });
    let Some(judgment) = judgment.filter(|date| *date <= today) else {
        return JudgmentDeadline::None;
    };
    let (trigger, label, source) = if civil {
        let Some((received, service)) = observed
            .docket
            .as_ref()
            .and_then(|docket| docket.judgment_service(representative, judgment, today))
        else {
            return JudgmentDeadline::WaitingForService;
        };
        (
            received,
            "판결문 송달",
            service.map_or_else(
                || format!("법원 당사자 정보 · 판결문 송달일 {received}"),
                |entry| entry.source.clone(),
            ),
        )
    } else {
        (
            judgment,
            "제1심 판결 선고",
            format!("법원 사건 정보 · 선고일자 {judgment}"),
        )
    };
    let Some((date, holidays_verified)) =
        appeal_due(trigger, days, false).filter(|(date, _)| *date >= today)
    else {
        return JudgmentDeadline::None;
    };
    let holiday_note = if holidays_verified {
        ""
    } else {
        "\n해당 연도의 공휴일 자료가 아직 없어 법원에 항소기한을 확인하세요."
    };
    JudgmentDeadline::Scheduled(Reminder {
        signature: "reminder|file-appeal".into(),
        kind: if holidays_verified {
            FILE_APPEAL
        } else {
            "항소 제기 마감일 확인"
        },
        date,
        basis: format!("{label} {trigger} · {days}일{holiday_note}"),
        source,
    })
}

fn extension_order(text: &str) -> bool {
    text.contains("항소이유서제출기간연장")
        && (text.contains("결정") || text.contains("허가"))
        && !["신청서", "기각", "각하"]
            .iter()
            .any(|word| text.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn date(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn reminders_require_delivery_to_the_registered_representative() {
        let general = json!({"dlt_agntCttLst": [
            {"agntDvsNm":"원고 소송대리인", "agntNm":"김가상"},
            {"agntDvsNm":"원고 소송대리인", "agntNm":"이가상"},
            {"agntDvsNm":"피고 소송대리인", "agntNm":"박가상"}
        ]});
        let progress = json!({"dlt_csProgCtt": [
            {"progYmd":"20261125","progCtt":"원고 소송대리인 변호사 김가상에게 인지보정명령등본 송달",
             "progRslt":"2026.11.28 도달"},
            {"progYmd":"20261125","progCtt":"원고 소송대리인 이가상에게 보정권고 송달",
             "progRslt":"2026.11.27 도달"},
            {"progYmd":"20261124","progCtt":"원고 소송대리인 김가상에게 보정명령 송달","progRslt":"폐문부재"},
            {"progYmd":"20261124","progCtt":"원고 소송대리인 김가상에게 보정명령 송달","progRslt":""},
            {"progYmd":"20261124","progCtt":"피고 소송대리인 김가상에게 보정명령 송달","progRslt":"2026.11.27 도달"},
            {"progYmd":"20261126","progCttDvs":"4",
             "dlvRInf":"*주소보정권고*원고 소송대리인*김가상*20261126*20261129"},
            {"progYmd":"20261127","progCtt":"피고 준비서면 제출","progCttDvs":"3"},
            {"progYmd":"20261128","progCtt":"원고 준비서면 제출","progCttDvs":"3"},
            {"progYmd":"20261129","progCtt":"피고에게 원고 준비서면 송달","progCttDvs":"4"}
        ]});
        let (docket, filings) =
            Docket::observe(&general, Some(&progress), "가상당사자", "원고", "민사");
        assert_eq!(filings, ["2026-11-27".to_owned()].into());
        assert!(docket
            .reminders("2026가단1", "민사", "", date("2026-11-29"))
            .is_empty());
        let reminders = docket.reminders("2026가단1", "민사", "김가상", date("2026-11-29"));
        assert_eq!(reminders.len(), 2);
        assert_eq!(reminders[0].date, date("2026-12-05"));
        assert_eq!(reminders[1].date, date("2026-12-06"));
    }

    #[test]
    fn appellate_periods_use_the_appellants_notice_and_confirmed_extension() {
        let general = json!({"dlt_aplntCttLst":[{"btprtDvsNm":"원고"}],
            "dlt_agntCttLst":[{"agntDvsNm":"원고 소송대리인","agntNm":"김가상"}]});
        let mut progress = json!({"dlt_csProgCtt":[
            {"progYmd":"20261114","progCtt":"원고 소송대리인 김가상에게 항소기록접수통지서 송달","progRslt":"2026.11.15 도달"},
            {"progYmd":"20261118","progCtt":"피고 소송대리인에게 항소이유서 제출기간연장결정 송달","progRslt":"2026.11.18 도달"},
            {"progYmd":"20261119","progCtt":"원고 항소이유서 제출기간연장신청서 제출"}
        ]});
        let today = date("2026-11-29");
        let read = |p: &Value| Docket::observe(&general, Some(p), "가상당사자", "원고", "민사").0;
        let normal = read(&progress).reminders("2026나10", "민사", "김가상", today);
        assert_eq!(normal[0].date, date("2026-12-28"));
        assert!(read(&progress)
            .reminders("2026다10", "민사", "", today)
            .is_empty());
        progress["dlt_csProgCtt"].as_array_mut().unwrap().push(json!({
            "progYmd":"20261129","progCtt":"원고 소송대리인 김가상에게 항소이유서 제출기간 연장결정 송달",
            "progRslt":"2026.11.29 도달"
        }));
        let extended = read(&progress).reminders("2026나10", "민사", "김가상", today);
        assert_eq!(extended[0].date, date("2027-01-25"));
        assert_eq!(normal[0].signature, extended[0].signature);

        let criminal = json!({"dlt_acsCttLst":[{"btprtNm":"가상당사자"}],
            "dlt_atrnyCttLst":[{"atrnyDvsNm":"변호인","atrnyFullNm":"김가상"}]});
        let criminal_progress = json!({"dlt_csProgCtt":[
            {"progYmd":"20261120","progCtt":"피고인 가상당사자 항소장 제출"},
            {"progYmd":"20261124","progCtt":"피고인 가상당사자에게 소송기록접수통지서 송달","progRslt":"2026.11.25 도달"},
            {"progYmd":"20261128","progCtt":"변호인 김가상에게 소송기록접수통지서 송달","progRslt":"2026.11.29 도달"}
        ]});
        let (docket, _) = Docket::observe(
            &criminal,
            Some(&criminal_progress),
            "가상당사자",
            "피고인",
            "형사",
        );
        assert_eq!(
            docket.reminders("2026노1", "형사", "김가상", today)[0].date,
            date("2026-12-21")
        );
        let (respondent, _) = Docket::observe(
            &criminal,
            Some(&criminal_progress),
            "가상검사",
            "검사",
            "형사",
        );
        assert!(respondent
            .reminders("2026노1", "형사", "", today)
            .is_empty());
        assert_eq!(
            appeal_due(date("2027-01-20"), 20, false),
            Some((date("2027-02-10"), true))
        );
        assert_eq!(
            appeal_due(date("2027-12-28"), 20, false),
            Some((date("2028-01-17"), false))
        );
    }
}

#[cfg(test)]
#[test]
fn criminal_appeal_uses_first_instance_pronouncement() {
    let observed = Observation {
        summary: [
            ("판결 주문".into(), "징역 1년".into()),
            ("선고일자".into(), "2026.11.27".into()),
        ]
        .into(),
        ..Observation::default()
    };
    let today = parsed_date("2026-11-29").unwrap();
    let JudgmentDeadline::Scheduled(reminder) =
        judgment_deadline(&observed, "2026고단10", "", today)
    else {
        panic!("criminal appeal reminder should use pronouncement");
    };
    assert_eq!(reminder.date.to_string(), "2026-12-04");
    assert_eq!(reminder.kind, "항소 제기 마감일");
    assert!(matches!(
        judgment_deadline(&observed, "2026노10", "", today),
        JudgmentDeadline::None
    ));
}

fn appeal_due(received: NaiveDate, days: u64, extended: bool) -> Option<(NaiveDate, bool)> {
    let mut date = received.checked_add_days(Days::new(days))?;
    if extended {
        // 2025마9429: add the extension before adjusting the final day for holidays.
        date = date.checked_add_months(Months::new(1))?;
    }
    loop {
        let public_holiday = match date.year() {
            // Korea AeroSpace Administration annual almanacs, including 2026 amendments.
            2026 => matches!(
                (date.month(), date.day()),
                (1, 1)
                    | (2, 16..=18)
                    | (3, 1..=2)
                    | (5, 1 | 5 | 24 | 25)
                    | (6, 3 | 6)
                    | (7, 17)
                    | (8, 15 | 17)
                    | (9, 24..=26)
                    | (10, 3 | 5 | 9)
                    | (12, 25)
            ),
            2027 => matches!(
                (date.month(), date.day()),
                (1, 1)
                    | (2, 6..=9)
                    | (3, 1)
                    | (5, 1 | 3 | 5 | 13)
                    | (6, 6)
                    | (7, 17 | 19)
                    | (8, 15 | 16)
                    | (9, 14..=16)
                    | (10, 3 | 4 | 9 | 11)
                    | (12, 25 | 27)
            ),
            _ => return Some((date, false)),
        };
        if !public_holiday && !matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
            return Some((date, true));
        }
        date = date.succ_opt()?;
    }
}
