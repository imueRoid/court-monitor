use super::{compact, rows, side};
use crate::court::{name_matches_mask, plain};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, sync::LazyLock};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Counsel {
    pub name: String,
    pub role: String,
    pub client: String,
    pub firm: String,
}

fn is_firm(text: &str) -> bool {
    ["법무법인", "법무조합", "합동법률사무소", "법률사무소"]
        .iter()
        .any(|word| compact(text).contains(word))
}

fn names(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split([',', '，', '/', '·', 'ㆍ', ';', '、', '\n', '&'])
        .map(|value| {
            let name = value.trim_matches(|c: char| c.is_whitespace() || "()（）[]:：".contains(c));
            let name = name
                .trim_start_matches(|c: char| c.is_ascii_digit() || ".、".contains(c))
                .trim();
            let name = [
                "소송대리인",
                "국선변호인",
                "사선변호인",
                "대리인",
                "변호사",
                "변호인",
            ]
            .iter()
            .fold(name, |name, title| {
                name.trim()
                    .trim_matches([':', '：'])
                    .trim_start_matches(title)
                    .trim_end_matches(title)
            });
            compact(name.trim_matches(|ch: char| ch.is_whitespace() || "()（）[]:：".contains(ch)))
        })
        .filter(|name| !name.is_empty())
}

pub(super) fn attorney_display(text: &str) -> (&str, &str) {
    static RESPONSIBLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"담당\s*(?:변호사|변호인)\s*[:：]?").unwrap());
    static FIRM_LIST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\n(（\[]\s*변호(?:사|인)\s*[:：]?").unwrap());
    let firm = is_firm(text);
    if let Some(marker) = RESPONSIBLE
        .find(text)
        .or_else(|| firm.then(|| FIRM_LIST.find(text)).flatten())
    {
        let firm = text[..marker.start()]
            .trim_end_matches(|c: char| c.is_whitespace() || "(（[:：".contains(c));
        let attorneys = text[marker.end()..]
            .trim_end_matches(|c: char| c.is_whitespace() || ")）]".contains(c));
        return (firm, attorneys);
    }
    if firm {
        return (text, "");
    }
    ("", text)
}

pub(super) fn listed_attorney(text: &str, name: &str) -> bool {
    let (_, list) = attorney_display(text);
    names(list).any(|candidate| candidate == name)
}

fn counsel_label(label: &str) -> &str {
    let label = label.trim();
    if !side(label).is_empty() {
        return label;
    }
    [
        "소송대리인",
        "대리인",
        "국선변호인",
        "사선변호인",
        "변호인",
        "변호사",
    ]
    .iter()
    .filter_map(|title| label.strip_prefix(title))
    .map(|tail| tail.trim_start_matches(|ch: char| ch.is_whitespace() || "(（[:：".contains(ch)))
    .find(|tail| !side(tail).is_empty())
    .unwrap_or(label)
}

fn listed_ordinals(label: &str) -> Vec<&str> {
    let role = side(label);
    if role.is_empty() {
        return Vec::new();
    }
    let rest = label
        .trim_start()
        .trim_start_matches(role)
        .trim_start_matches(|ch: char| ch.is_whitespace() || "(（".contains(ch));
    rest.split([',', '，', '·', 'ㆍ'])
        .map(|piece| {
            piece
                .trim_start()
                .split(|ch: char| !ch.is_ascii_digit())
                .next()
                .unwrap_or("")
        })
        .take_while(|number| !number.is_empty())
        .collect()
}

fn attorney_row(label: &str, display: &str, criminal: bool) -> bool {
    let label = compact(label);
    if label.is_empty()
        || ["사임", "해임", "선임취소"]
            .iter()
            .any(|word| label.contains(word))
        || (label.contains("법정대리인") || label.contains("특별대리인"))
            && !["변호사", "변호인", "담당변호"]
                .iter()
                .any(|word| display.contains(word))
            && !is_firm(display)
    {
        return false;
    }
    let role = side(&label);
    ["대리인", "변호인", "변호사"]
        .iter()
        .any(|title| label.contains(title))
        || (!role.is_empty()
            && (criminal
                || label
                    .trim_start_matches(role)
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || "(）,，·ㆍ()".contains(ch))))
}

pub fn party_attorneys(
    data: &Value,
    lookup_party: &str,
    lookup_role: &str,
    criminal: bool,
) -> Option<BTreeSet<String>> {
    let (parties, attorneys, role_column, name_column) = if criminal {
        (
            "dlt_acsCttLst",
            "dlt_atrnyCttLst",
            "atrnyDvsNm",
            "atrnyFullNm",
        )
    } else {
        ("dlt_btprtCttLst", "dlt_agntCttLst", "agntDvsNm", "agntNm")
    };
    let party_key = compact(lookup_party);
    if party_key.is_empty() {
        return None;
    }
    let roster: Vec<_> = rows(&data[parties])
        .map(|row| {
            let role = plain(&row["btprtDvsNm"]);
            let role = if criminal && role.is_empty() {
                "피고인".into()
            } else {
                role
            };
            let names = ["acsdFullNm", "btprtNmOrg", "btprtNm", "acsNm"]
                .map(|key| compact(&plain(&row[key])));
            (role, names)
        })
        .collect();
    let exact: Vec<_> = roster
        .iter()
        .filter(|(_, names)| names.contains(&party_key))
        .collect();
    let matching = if exact.is_empty() {
        roster
            .iter()
            .filter(|(_, names)| names.iter().any(|name| name_matches_mask(name, &party_key)))
            .collect::<Vec<_>>()
    } else {
        exact
    };
    let role = match matching.as_slice() {
        [(role, _)] => role,
        [] if roster.is_empty() && !side(lookup_role).is_empty() => lookup_role,
        _ => return None,
    };
    let own = side(role);
    if own.is_empty() {
        return None;
    }
    let count_on_side = roster
        .iter()
        .filter(|(label, _)| side(label) == own)
        .count();
    let mut confirmed = BTreeSet::new();
    for row in rows(&data[attorneys]) {
        let display = plain(&row[name_column]);
        let label = plain(&row[role_column]);
        if !attorney_row(&label, &display, criminal) {
            continue;
        }
        let label = counsel_label(&label);
        let agent_side = side(label);
        if agent_side.is_empty() {
            let scoped = (criminal && own == "피고인" && count_on_side <= 1) || roster.len() == 1;
            if !scoped {
                return None;
            }
        } else if agent_side != own {
            continue;
        }
        let assigned = listed_ordinals(label);
        let actual = listed_ordinals(role);
        if count_on_side > 1
            && !label
                .trim_start_matches(agent_side)
                .trim_start()
                .starts_with('들')
            && (assigned.is_empty() || actual.is_empty())
        {
            return None;
        }
        if !assigned.is_empty() && !actual.iter().any(|number| assigned.contains(number)) {
            if !actual.is_empty() {
                continue;
            }
            if assigned.as_slice() != ["1"] || count_on_side != 1 {
                return None;
            }
        }
        let (_, attorneys) = attorney_display(&display);
        let mut candidates = names(attorneys).peekable();
        candidates.peek()?;
        for candidate in candidates {
            if !(2..=6).contains(&candidate.chars().count())
                || !candidate.chars().all(|c| ('가'..='힣').contains(&c))
                || [
                    "없음",
                    "미정",
                    "미선임",
                    "미지정",
                    "사임",
                    "해임",
                    "취소",
                    "변호",
                ]
                .iter()
                .any(|word| candidate.contains(word))
            {
                return None;
            }
            confirmed.insert(candidate);
        }
    }
    (!confirmed.is_empty()).then_some(confirmed)
}

pub(crate) fn different_party_attorney(
    names: &Option<BTreeSet<String>>,
    default_name: &str,
) -> bool {
    let key = compact(default_name);
    !key.is_empty() && names.as_ref().is_some_and(|names| !names.contains(&key))
}

pub fn identify(
    data: &Value,
    name: &str,
    lookup_party: &str,
    lookup_role: &str,
    criminal: bool,
) -> Option<Counsel> {
    let key = compact(name);
    if key.is_empty() {
        return None;
    }
    let (list, role_column, name_column) = if criminal {
        ("dlt_atrnyCttLst", "atrnyDvsNm", "atrnyFullNm")
    } else {
        ("dlt_agntCttLst", "agntDvsNm", "agntNm")
    };
    let parties: Vec<_> = rows(
        &data[if criminal {
            "dlt_acsCttLst"
        } else {
            "dlt_btprtCttLst"
        }],
    )
    .collect();
    let mut matches = BTreeSet::new();
    let mut unscoped = None;
    for row in rows(&data[list]) {
        let display = plain(&row[name_column]);
        if !listed_attorney(&display, &key) {
            continue;
        }
        let label = plain(&row[role_column]);
        if !attorney_row(&label, &display, criminal) {
            continue;
        }
        let label = counsel_label(&label);
        let role = if side(label).is_empty()
            && ((criminal && side(lookup_role) == "피고인" && parties.len() <= 1)
                || parties.len() == 1 && !side(lookup_role).is_empty())
        {
            lookup_role
        } else {
            label
        };
        let who = side(role);
        if who.is_empty() {
            unscoped = Some(Counsel {
                name: name.to_owned(),
                role: String::new(),
                client: String::new(),
                firm: attorney_display(&display).0.to_owned(),
            });
            continue;
        }
        let mut candidates = parties.iter().copied().filter(|party| {
            let party_role = plain(&party["btprtDvsNm"]);
            let same_side = if criminal && party_role.is_empty() {
                who == "피고인"
            } else {
                side(&party_role) == who
            };
            let assigned = listed_ordinals(role);
            let actual = listed_ordinals(&party_role);
            same_side
                && (assigned.is_empty()
                    || actual.iter().any(|number| assigned.contains(number))
                    || (assigned.as_slice() == ["1"]
                        && actual.is_empty()
                        && parties
                            .iter()
                            .filter(|other| side(&plain(&other["btprtDvsNm"])) == who)
                            .count()
                            == 1))
        });
        let client = match (candidates.next(), candidates.next()) {
            (Some(party), None) => ["acsdFullNm", "btprtNmOrg", "btprtNm"]
                .into_iter()
                .map(|column| plain(&party[column]))
                .find(|value| !value.is_empty())
                .unwrap_or_default(),
            (None, None) if who == side(lookup_role) && parties.is_empty() => {
                lookup_party.to_owned()
            }
            _ => String::new(),
        };
        matches.insert(Counsel {
            name: name.to_owned(),
            role: if role == lookup_role || super::is_appellant(role) {
                role.to_owned()
            } else {
                who.to_owned()
            },
            client,
            firm: attorney_display(&display).0.to_owned(),
        });
    }
    match matches.len() {
        0 => unscoped,
        1 => matches.pop_first(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_named_lawyer_in_a_firm_is_matched_to_the_courts_side_and_party() {
        let data = json!({
            "dlt_btprtCttLst": [
                {"btprtDvsNm":"원고","btprtNm":"가상원고"},
                {"btprtDvsNm":"피고1","btprtNm":"가상피고"},
                {"btprtDvsNm":"피고2","btprtNm":"다른피고"}
            ],
            "dlt_agntCttLst":[{"agntDvsNm":"피고1 소송대리인",
                "agntNm":"법무법인(유한) 예시<br>(담당 변호사: 김가상, 이가상 변호사)"}]
        });
        let counsel = identify(&data, "이가상", "가상원고", "원고", false).unwrap();
        assert_eq!(side(&counsel.role), "피고");
        assert_eq!(counsel.client, "가상피고");
        assert_eq!(counsel.firm, "법무법인(유한) 예시");
        assert!(identify(&data, "이가", "가상원고", "원고", false).is_none());
    }

    #[test]
    fn unnamed_firms_and_conflicting_sides_are_unconfirmed() {
        let unnamed =
            json!({"dlt_agntCttLst":[{"agntDvsNm":"원고 소송대리인","agntNm":"법무법인 김가상"}]});
        assert!(identify(&unnamed, "김가상", "가상원고", "원고", false).is_none());
        let both = json!({"dlt_agntCttLst":[
            {"agntDvsNm":"원고 소송대리인","agntNm":"김가상"},
            {"agntDvsNm":"피고 소송대리인","agntNm":"김가상"}
        ]});
        assert!(identify(&both, "김가상", "가상원고", "원고", false).is_none());
    }

    #[test]
    fn civil_representatives_are_recognized_across_display_formats() {
        let mut case = json!({
            "dlt_btprtCttLst": [
                {"btprtDvsNm":"원고","btprtNm":"테스트원고"},
                {"btprtDvsNm":"피고1","btprtNm":"김◯◯"},
                {"btprtDvsNm":"피고2","btprtNm":"테스트피고"}
            ],
            "dlt_agntCttLst":[
                {"agntDvsNm":"대리인 (피고1, 2)","agntNm":"법무법인 가상 (변호사 이가상, 박가상)"},
                {"agntDvsNm":"원고 법정대리인","agntNm":"최가상"},
                {"agntDvsNm":"피고1 대리인 (사임)","agntNm":"윤가상"}
            ]
        });
        let names = party_attorneys(&case, "김의뢰", "피고1", false);
        assert_eq!(names, Some(["이가상".into(), "박가상".into()].into()));
        assert!(identify(&case, "이가상", "김의뢰", "피고1", false).is_some());
        assert!(identify(&case, "최가상", "테스트원고", "원고", false).is_none());
        case["dlt_agntCttLst"][0] = json!({"agntDvsNm":"대리인","agntNm":"박가상 (변호인)"});
        let named = identify(&case, "박가상", "김의뢰", "피고1", false).unwrap();
        assert_eq!(named.name, "박가상");
        assert!(named.client.is_empty());
        assert_eq!(party_attorneys(&case, "김의뢰", "피고1", false), None);
        case["dlt_btprtCttLst"] = Value::Null;
        case["dlt_agntCttLst"][0] = json!({"agntDvsNm":"피고 대리인","agntNm":"변호인: 박가상"});
        assert_eq!(
            party_attorneys(&case, "김의뢰", "피고", false),
            Some(["박가상".into()].into())
        );
    }

    #[test]
    fn only_named_counsel_for_the_same_party_can_end_tracking() {
        let mut data = json!({
            "dlt_btprtCttLst":[
                {"btprtDvsNm":"항고인","btprtNm":"상대방"},
                {"btprtDvsNm":"피항고인1","btprtNm":"김○○"},
                {"btprtDvsNm":"피항고인2","btprtNm":"김○○"}
            ],
            "dlt_agntCttLst":[{"agntDvsNm":"항고인 소송대리인","agntNm":"이가상"},
                {"agntDvsNm":"피항고인1 소송대리인","agntNm":"박가상"}]
        });
        let check = |data: &Value| party_attorneys(data, "김의뢰", "피항고인1", false);
        assert_eq!(check(&data), None);
        data["dlt_btprtCttLst"][1]["btprtNmOrg"] = json!("김의뢰");
        assert!(different_party_attorney(&check(&data), "김가상"));
        data["dlt_agntCttLst"][1]["agntNm"] = json!("법무법인 예시 (담당변호사: 박가상, 김가상)");
        assert!(!different_party_attorney(&check(&data), "김 가상"));
        data["dlt_agntCttLst"][1]["agntNm"] = json!("법무법인 예시");
        assert_eq!(check(&data), None);
        data["dlt_agntCttLst"][1]["agntNm"] = json!("박○○");
        assert_eq!(check(&data), None);
        data["dlt_agntCttLst"].as_array_mut().unwrap().pop();
        assert_eq!(check(&data), None);

        let criminal = json!({"dlt_acsCttLst":[{"acsdFullNm":"김의뢰"}],
            "dlt_atrnyCttLst":[{"atrnyDvsNm":"국선변호인","atrnyFullNm":"박가상"}]});
        assert!(different_party_attorney(
            &party_attorneys(&criminal, "김의뢰", "피고인", true),
            "김가상"
        ));
    }
}
