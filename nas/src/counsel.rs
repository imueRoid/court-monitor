use super::{compact, rows, side};
use crate::court::plain;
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
}
