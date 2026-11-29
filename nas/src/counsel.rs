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
            let name = name
                .strip_prefix("변호사")
                .or_else(|| name.strip_suffix("변호사"))
                .unwrap_or(name);
            compact(name)
        })
        .filter(|name| !name.is_empty())
}

pub(super) fn attorney_display(text: &str) -> (&str, &str) {
    static RESPONSIBLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"담당\s*(?:변호사|변호인)\s*[:：]?").unwrap());
    if let Some(marker) = RESPONSIBLE.find(text) {
        let firm = text[..marker.start()]
            .trim_end_matches(|c: char| c.is_whitespace() || "(（[:：".contains(c));
        let attorneys = text[marker.end()..]
            .trim_end_matches(|c: char| c.is_whitespace() || ")）]".contains(c));
        return (firm, attorneys);
    }
    if is_firm(text) {
        return (text, "");
    }
    ("", text)
}

pub(super) fn listed_attorney(text: &str, name: &str) -> bool {
    let (_, list) = attorney_display(text);
    names(list).any(|candidate| candidate == name)
}

fn record_number(label: &str) -> &str {
    let remainder = label
        .trim_start()
        .trim_start_matches(side(label))
        .trim_start();
    let end = remainder
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(remainder.len());
    &remainder[..end]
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
        [] if criminal && roster.is_empty() && side(lookup_role) == "피고인" => lookup_role,
        _ => return None,
    };
    let own = side(role);
    if own.is_empty() || party_key.is_empty() {
        return None;
    }
    let count_on_side = roster
        .iter()
        .filter(|(label, _)| side(label) == own)
        .count();
    let mut confirmed = BTreeSet::new();
    for row in rows(&data[attorneys]) {
        let label = plain(&row[role_column]);
        let agent_side = side(&label);
        if agent_side.is_empty() && !(criminal && label.contains("변호인") && count_on_side <= 1)
        {
            return None;
        }
        if !agent_side.is_empty() && agent_side != own {
            continue;
        }
        let ordinal = record_number(&label);
        if count_on_side > 1 && (ordinal.is_empty() || record_number(role).is_empty()) {
            return None;
        }
        if !ordinal.is_empty() && ordinal != record_number(role) {
            continue;
        }
        let display = plain(&row[name_column]);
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
    for row in rows(&data[list]) {
        let display = plain(&row[name_column]);
        if !listed_attorney(&display, &key) {
            continue;
        }
        let label = plain(&row[role_column]);
        let role = if side(&label).is_empty()
            && criminal
            && side(lookup_role) == "피고인"
            && parties.len() <= 1
            && label.contains("변호인")
        {
            lookup_role
        } else {
            label.as_str()
        };
        let who = side(role);
        if who.is_empty() {
            return None;
        }
        let mut candidates = parties.iter().copied().filter(|party| {
            let party_role = plain(&party["btprtDvsNm"]);
            let same_side = if criminal && party_role.is_empty() {
                who == "피고인"
            } else {
                side(&party_role) == who
            };
            let ordinal = record_number(role);
            same_side && (ordinal.is_empty() || record_number(&party_role) == ordinal)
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
    if matches.len() == 1 {
        matches.pop_first()
    } else {
        None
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
