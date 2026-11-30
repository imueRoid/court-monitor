use super::{create_case, now, CaseInput, Store};
use crate::court;
use anyhow::{bail, ensure, Context, Result};
use regex::Regex;
use roxmltree::{Document, Node, ParsingOptions};
use rusqlite::Connection;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Read},
    sync::LazyLock,
};
use unicode_normalization::UnicodeNormalization;
use zip::ZipArchive;

pub const MAX_UPLOAD_BYTES: usize = 2_000_000;
const MAX_XML_BYTES: usize = 12 * 1024 * 1024;
const MAX_ROWS: usize = 5000;
const HEADERS: [&str; 6] = ["법원", "사건번호", "사건지위", "원고", "피고", "재판부"];

pub struct WorkbookRow {
    line: u32,
    court: String,
    number: String,
    position: String,
    plaintiff: String,
    defendant: String,
    division: String,
}

#[derive(Serialize)]
pub struct ImportRow {
    line: u32,
    court: String,
    number: String,
    position: String,
    party: String,
    status: &'static str,
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    main_number: Option<String>,
}

#[derive(Default, Serialize)]
pub struct ImportReport {
    total: usize,
    new: usize,
    existing: usize,
    duplicates: usize,
    review: usize,
    registered: usize,
    counterclaims: usize,
    recorded_counterclaims: usize,
    existing_counterclaims: usize,
    rows: Vec<ImportRow>,
}

type Xlsx<'a> = ZipArchive<Cursor<&'a [u8]>>;

fn xml_entry(archive: &mut Xlsx<'_>, path: &str, remaining: &mut usize) -> Result<String> {
    let mut entry = archive
        .by_name(path)
        .context("엑셀 파일의 시트 구조를 읽을 수 없습니다.")?;
    let size = usize::try_from(entry.size())?;
    ensure!(
        entry.is_file() && !entry.is_symlink() && size <= *remaining,
        "엑셀 파일의 데이터가 너무 큽니다."
    );
    let mut xml = String::new();
    (&mut entry)
        .take((size + 1) as u64)
        .read_to_string(&mut xml)
        .context("엑셀 파일의 텍스트를 읽을 수 없습니다.")?;
    ensure!(
        xml.len() == size,
        "엑셀 파일의 데이터 크기가 올바르지 않습니다."
    );
    *remaining -= size;
    Ok(xml)
}

fn parse_xml(xml: &str) -> Result<Document<'_>> {
    Document::parse_with_options(
        xml,
        ParsingOptions {
            nodes_limit: 300_000,
            ..Default::default()
        },
    )
    .context("엑셀 파일의 시트 내용을 읽을 수 없습니다.")
}

fn workbook_path(target: &str) -> Option<String> {
    let path = if let Some(absolute) = target.strip_prefix('/') {
        absolute.to_owned()
    } else {
        format!("xl/{target}")
    };
    (path.starts_with("xl/")
        && path.ends_with(".xml")
        && path.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        }))
    .then_some(path)
}

fn spreadsheet_text(node: Node<'_, '_>) -> String {
    node.children()
        .filter(|child| child.has_tag_name("t") || child.has_tag_name("r"))
        .flat_map(|child| {
            child
                .descendants()
                .filter(|text| text.has_tag_name("t"))
                .filter_map(|text| text.text())
        })
        .flat_map(str::chars)
        .take(301)
        .collect()
}

fn cell_column(cell: Node<'_, '_>, fallback: usize) -> Option<usize> {
    let Some(reference) = cell.attribute("r") else {
        return Some(fallback);
    };
    let mut letters = 0;
    let mut number = 0;
    for byte in reference.bytes().take_while(u8::is_ascii_uppercase) {
        letters += 1;
        if letters > 3 {
            return None;
        }
        number = number * 26 + usize::from(byte - b'A' + 1);
    }
    (number > 0
        && number <= 16384
        && !reference[letters..].is_empty()
        && reference[letters..].bytes().all(|b| b.is_ascii_digit()))
    .then(|| number - 1)
}

fn row_cells<'a, 'input>(row: Node<'a, 'input>) -> impl Iterator<Item = (usize, Node<'a, 'input>)> {
    row.children()
        .filter(|cell| cell.has_tag_name("c"))
        .scan(0, |fallback, cell| {
            let current = cell_column(cell, *fallback);
            if let Some(column) = current {
                *fallback = column + 1;
            }
            Some(current.map(|column| (column, cell)))
        })
        .flatten()
}

fn cell_text(cell: Node<'_, '_>, shared: &[String]) -> String {
    if cell.children().any(|child| child.has_tag_name("f")) {
        return String::new();
    }
    let value = cell
        .children()
        .find(|child| child.has_tag_name("v"))
        .and_then(|v| v.text())
        .unwrap_or("");
    match cell.attribute("t") {
        Some("s") => value
            .parse::<usize>()
            .ok()
            .and_then(|index| shared.get(index))
            .cloned()
            .unwrap_or_default(),
        Some("inlineStr") => cell
            .children()
            .find(|child| child.has_tag_name("is"))
            .map(spreadsheet_text)
            .unwrap_or_default(),
        Some("e" | "b") => String::new(),
        _ => value.chars().take(301).collect(),
    }
}

fn compact(value: &str) -> String {
    value.nfkc().filter(|c| !c.is_whitespace()).collect()
}

fn parse_sheet(sheet: &Document<'_>, shared: &[String]) -> Result<Option<Vec<WorkbookRow>>> {
    let Some(data) = sheet
        .root_element()
        .children()
        .find(|node| node.has_tag_name("sheetData"))
    else {
        return Ok(None);
    };
    let mut rows = data
        .children()
        .filter(|node| node.has_tag_name("row"))
        .enumerate();
    let mut columns = None;
    for (_, row) in rows.by_ref().take(30) {
        let mut found = [None; 6];
        for (column, cell) in row_cells(row) {
            let label = compact(&cell_text(cell, shared));
            if let Some(index) = HEADERS.iter().position(|heading| *heading == label) {
                found[index] = Some(column);
            }
        }
        if found[..5].iter().all(Option::is_some) {
            columns = Some(found);
            break;
        }
    }
    let Some(columns) = columns else {
        return Ok(None);
    };
    let mut result = Vec::new();
    for (index, row) in rows {
        let mut values = std::array::from_fn(|_| String::new());
        for (column, cell) in row_cells(row) {
            if let Some(field) = columns
                .iter()
                .position(|expected| *expected == Some(column))
            {
                values[field] = cell_text(cell, shared).trim().chars().take(301).collect();
            }
        }
        let [court, number, position, plaintiff, defendant, division] = values;
        if [&court, &number, &position, &plaintiff, &defendant]
            .into_iter()
            .all(|value| value.is_empty())
        {
            continue;
        }
        ensure!(
            result.len() < MAX_ROWS,
            "한 번에 사건 5,000건까지 확인할 수 있습니다."
        );
        let line = row
            .attribute("r")
            .and_then(|v| v.parse().ok())
            .unwrap_or((index + 1) as u32);
        result.push(WorkbookRow {
            line,
            court,
            number,
            position,
            plaintiff,
            defendant,
            division,
        });
    }
    Ok(Some(result))
}

pub fn read_workbook(data: &[u8]) -> Result<Vec<WorkbookRow>> {
    ensure!(
        data.len() <= MAX_UPLOAD_BYTES,
        "2MB 이하의 엑셀 파일을 선택하세요."
    );
    let mut archive = ZipArchive::new(Cursor::new(data))
        .context("전자소송에서 내려받은 .xlsx 파일을 선택하세요.")?;
    ensure!(archive.len() <= 512, "엑셀 파일의 구성이 너무 복잡합니다.");
    let mut remaining = MAX_XML_BYTES;
    let workbook = xml_entry(&mut archive, "xl/workbook.xml", &mut remaining)?;
    let relations = xml_entry(&mut archive, "xl/_rels/workbook.xml.rels", &mut remaining)?;
    let workbook = parse_xml(&workbook)?;
    let relations = parse_xml(&relations)?;
    let local_relations: Vec<_> = relations
        .root_element()
        .children()
        .filter(|node| {
            node.has_tag_name("Relationship") && node.attribute("TargetMode") != Some("External")
        })
        .collect();
    let shared = local_relations
        .iter()
        .find(|node| {
            node.attribute("Type")
                .is_some_and(|kind| kind.ends_with("/sharedStrings"))
        })
        .and_then(|node| node.attribute("Target"))
        .and_then(workbook_path);
    let shared = if let Some(path) = shared {
        let xml = xml_entry(&mut archive, &path, &mut remaining)?;
        parse_xml(&xml)?
            .root_element()
            .children()
            .filter(|node| node.has_tag_name("si"))
            .map(spreadsheet_text)
            .collect()
    } else {
        Vec::new()
    };
    let mut sheets: Vec<_> = workbook
        .root_element()
        .children()
        .filter(|node| node.has_tag_name("sheets"))
        .flat_map(|node| node.children().filter(|sheet| sheet.has_tag_name("sheet")))
        .collect();
    sheets.sort_by_key(|sheet| sheet.attribute("name") != Some("ingSagunList"));
    for sheet in sheets {
        let Some(id) = sheet
            .attributes()
            .find(|attr| {
                attr.name() == "id"
                    && attr
                        .namespace()
                        .is_some_and(|uri| uri.ends_with("/relationships"))
            })
            .map(|a| a.value())
        else {
            continue;
        };
        let path = local_relations
            .iter()
            .find(|rel| {
                rel.attribute("Id") == Some(id)
                    && rel
                        .attribute("Type")
                        .is_some_and(|kind| kind.ends_with("/worksheet"))
            })
            .and_then(|rel| rel.attribute("Target"))
            .and_then(workbook_path);
        let Some(path) = path else {
            continue;
        };
        let xml = xml_entry(&mut archive, &path, &mut remaining)?;
        if let Some(rows) = parse_sheet(&parse_xml(&xml)?, &shared)? {
            return Ok(rows);
        }
    }
    bail!("법원·사건번호·사건지위·원고·피고 열이 있는 진행 중 사건 엑셀을 선택하세요.")
}

fn court_key(value: &str) -> String {
    compact(value)
        .replace(['(', ')'], "")
        .replace("지법", "지방법원")
        .replace("고법", "고등법원")
        .replace("가법", "가정법원")
}

fn courts_by_name(courts: &[String]) -> BTreeMap<String, &str> {
    let mut names: BTreeMap<_, _> = courts
        .iter()
        .map(|name| (court_key(name), name.as_str()))
        .collect();
    // The public court lookup uses these branch names without their district prefix.
    for (district, branches) in [
        ("의정부", &["고양", "남양주"][..]),
        ("수원", &["성남", "여주", "평택", "안산", "안양"][..]),
        ("춘천", &["강릉", "원주", "속초", "영월"][..]),
        ("청주", &["충주", "제천", "영동"][..]),
        ("창원", &["마산", "진주", "통영", "밀양", "거창"][..]),
        ("전주", &["군산", "정읍", "남원"][..]),
    ] {
        for branch in branches {
            let label = format!("{branch}지원");
            if let Some(&canonical) = names.get(&label) {
                names
                    .entry(format!("{district}지방법원{label}"))
                    .or_insert(canonical);
            }
        }
    }
    names
}

fn case_number(value: &str) -> Result<String> {
    let normalized = compact(value);
    let number = ["(본소)", "(반소)"]
        .iter()
        .find_map(|suffix| normalized.strip_suffix(suffix))
        .unwrap_or(&normalized);
    court::number(number)
}

fn lookup_party(row: &WorkbookRow) -> Option<String> {
    let position = compact(&row.position);
    let side = ["소송대리인", "대리인"]
        .iter()
        .find_map(|suffix| position.strip_suffix(suffix))
        .unwrap_or(&position);
    let party = match side {
        "원고" | "채권자" | "신청인" | "청구인" => &row.plaintiff,
        "피고" | "채무자" | "피신청인" | "피청구인" | "상대방" => &row.defendant,
        _ => return None,
    };
    static OTHER_PARTIES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s+외\s*[0-9]+\s*명$").unwrap());
    let party: String = OTHER_PARTIES
        .replace(party.trim(), "")
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    (2..=100)
        .contains(&party.chars().count())
        .then_some(party)
        .filter(|name| {
            !name
                .chars()
                .any(|ch| ch.is_control() || "○●□*＊◯〇◌×✕".contains(ch))
        })
}

type Docket = (String, String);
type ClaimGroup = (String, String, [String; 2]);

enum MainCase {
    Pending,
    Registered(String),
}

fn claim_group(court: &str, row: &WorkbookRow) -> Option<ClaimGroup> {
    let mut parties = [compact(&row.plaintiff), compact(&row.defendant)];
    if parties
        .iter()
        .any(|name| name.is_empty() || name.chars().any(|ch| "○●□*＊◯〇◌×✕".contains(ch)))
    {
        return None;
    }
    parties.sort();
    Some((court.to_owned(), compact(&row.division), parties))
}

fn preview_row(row: &WorkbookRow) -> ImportRow {
    ImportRow {
        line: row.line,
        court: row.court.clone(),
        number: row.number.clone(),
        position: row.position.clone(),
        party: String::new(),
        status: "review",
        reason: "",
        main_number: None,
    }
}

fn analyze(
    db: &Connection,
    rows: Vec<WorkbookRow>,
    courts: &[String],
    commit: bool,
) -> Result<ImportReport> {
    let names = courts_by_name(courts);
    let mut statement = db.prepare("SELECT id,court,case_number,party FROM cases")?;
    let mut existing: BTreeMap<Docket, Vec<(String, String)>> = BTreeMap::new();
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })? {
        let (id, court, number, party) = row?;
        let key = court_key(&court);
        let canonical = names.get(&key).map_or(key, |name| court_key(name));
        if let Ok(number) = case_number(&number) {
            existing
                .entry((canonical, number))
                .or_default()
                .push((id, party));
        }
    }
    let (ordinary, counterclaims): (Vec<_>, Vec<_>) = rows
        .iter()
        .partition(|row| !compact(&row.number).ends_with("(반소)"));
    let mut main_candidates: BTreeMap<ClaimGroup, BTreeSet<Docket>> = BTreeMap::new();
    let mut targets = BTreeMap::new();
    let mut report = ImportReport {
        total: rows.len(),
        ..Default::default()
    };
    let at = now();
    for row in ordinary {
        let mut result = preview_row(row);
        let party = lookup_party(row);
        result.party = party.clone().unwrap_or_default();
        if let (Some(&court), Ok(number)) =
            (names.get(&court_key(&row.court)), case_number(&row.number))
        {
            result.court = court.to_owned();
            result.number.clone_from(&number);
            let key = (court_key(court), number.clone());
            if compact(&row.number).ends_with("(본소)") {
                if let Some(group) = claim_group(&key.0, row) {
                    main_candidates
                        .entry(group)
                        .or_default()
                        .insert(key.clone());
                }
            }
            if let Some(saved) = existing.get(&key) {
                let mut matching = saved
                    .iter()
                    .filter(|(_, name)| party.as_deref() == Some(name.as_str()));
                let target = if saved.len() == 1 {
                    saved.first()
                } else {
                    matching.next().filter(|_| matching.next().is_none())
                };
                if let Some((id, _)) = target {
                    targets
                        .entry(key)
                        .or_insert_with(|| MainCase::Registered(id.clone()));
                }
                report.existing += 1;
                result.status = "existing";
            } else if targets.contains_key(&key) {
                report.duplicates += 1;
                result.status = "duplicate";
            } else if let Some(party) = party {
                let target = if commit {
                    let id = create_case(
                        db,
                        &CaseInput {
                            court: court.to_owned(),
                            case_number: number,
                            party,
                            representative: None,
                        },
                        at,
                    )?;
                    report.registered += 1;
                    result.status = "registered";
                    MainCase::Registered(id)
                } else {
                    report.new += 1;
                    result.status = "new";
                    MainCase::Pending
                };
                targets.insert(key, target);
            } else {
                result.reason =
                    "사건지위에서 조회할 쪽을 정할 수 없거나 이름을 확인할 수 없습니다.";
            }
        } else {
            result.reason = "법원 이름 또는 사건번호를 확인하세요.";
        }
        report.rows.push(result);
    }
    let mut seen_links = BTreeSet::new();
    for row in counterclaims {
        let mut result = preview_row(row);
        if let (Some(&court), Ok(number)) =
            (names.get(&court_key(&row.court)), case_number(&row.number))
        {
            result.court = court.to_owned();
            result.number.clone_from(&number);
            let principal = claim_group(&court_key(court), row)
                .and_then(|group| main_candidates.get(&group))
                .filter(|candidates| candidates.len() == 1)
                .and_then(BTreeSet::first)
                .filter(|(_, main_number)| *main_number != number);
            if let Some(main) = principal {
                result.main_number = Some(main.1.clone());
                if let Some(target) = targets.get(main) {
                    if seen_links.insert((main, number.clone())) {
                        match target {
                            MainCase::Pending => {
                                report.counterclaims += 1;
                                result.status = "counterclaim";
                            }
                            MainCase::Registered(id) => annotate_counterclaim(
                                db,
                                id,
                                &number,
                                commit,
                                &mut report,
                                &mut result,
                            )?,
                        }
                    } else {
                        report.duplicates += 1;
                        result.status = "duplicate";
                    }
                } else {
                    result.reason = "반소 번호를 남길 본소의 등록 정보를 확인하세요.";
                }
            } else {
                result.reason = "연결할 본소를 특정할 수 없습니다. 같은 엑셀에서 법원·재판부·당사자가 일치하는 본소를 확인하세요.";
            }
        } else {
            result.reason = "법원 이름 또는 반소 사건번호를 확인하세요.";
        }
        report.rows.push(result);
    }
    report.rows.sort_by_key(|row| row.line);
    report.review = report
        .rows
        .iter()
        .filter(|row| row.status == "review")
        .count();
    Ok(report)
}

fn annotate_counterclaim(
    db: &Connection,
    id: &str,
    number: &str,
    commit: bool,
    report: &mut ImportReport,
    result: &mut ImportRow,
) -> Result<()> {
    if commit {
        if db.execute(
            "INSERT OR IGNORE INTO case_counterclaims(case_id,court,main_number,counterclaim_number)
             SELECT id,court,case_number,?2 FROM cases WHERE id=?1", (id, number),
        )? != 0 {
            report.recorded_counterclaims += 1;
            result.status = "counterclaim_recorded";
        } else {
            report.existing_counterclaims += 1;
            result.status = "counterclaim_existing";
        }
    } else {
        let saved: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cases c JOIN case_counterclaims x ON x.case_id=c.id
             AND x.court=c.court AND x.main_number=c.case_number WHERE c.id=?1 AND x.counterclaim_number=?2)",
            (id, number), |row| row.get(0),
        )?;
        if saved {
            report.existing_counterclaims += 1;
            result.status = "counterclaim_existing";
        } else {
            report.counterclaims += 1;
            result.status = "counterclaim";
        }
    }
    Ok(())
}

impl Store {
    pub fn ecourt_import(
        &self,
        rows: Vec<WorkbookRow>,
        courts: &[String],
        commit: bool,
    ) -> Result<ImportReport> {
        if commit {
            self.write(|db| analyze(db, rows, courts, true))
        } else {
            analyze(&self.connection()?, rows, courts, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_only_new_dockets_and_keeps_counterclaim_on_the_main_case() -> Result<()> {
        let path = tempfile::tempdir()?;
        let store = Store::open(&path.path().join("cases.sqlite3"))?;
        let courts = vec!["충주지원".to_owned(), "서울중앙지방법원".to_owned()];
        store.import(&[CaseInput {
            court: "청주지법 충주지원".into(),
            case_number: "2026가단14".into(),
            party: "기존의뢰인".into(),
            representative: None,
        }])?;
        let row =
            |line, court: &str, number: &str, position: &str, plaintiff: &str, defendant: &str| {
                WorkbookRow {
                    line,
                    court: court.into(),
                    number: number.into(),
                    position: position.into(),
                    plaintiff: plaintiff.into(),
                    defendant: defendant.into(),
                    division: "민사 1부".into(),
                }
            };
        let rows = || {
            vec![
                row(
                    2,
                    "청주지법 충주지원",
                    "2026가단15(반소)",
                    "원고대리인",
                    "가상피고",
                    "가상원고",
                ),
                row(
                    3,
                    "충주지원",
                    "2026가단14",
                    "피고 대리인",
                    "가상원고",
                    "가상피고",
                ),
                row(
                    4,
                    "서울중앙지법",
                    "2026가단14",
                    "피고대리인",
                    "가상원고",
                    "가상피고 외 2명",
                ),
                row(
                    5,
                    "서울중앙지방법원",
                    "2026가단14",
                    "원고대리인",
                    "가상원고",
                    "가상피고",
                ),
                row(
                    6,
                    "충주지원",
                    "2026가단16(본소)",
                    "원고대리인",
                    "가상원고",
                    "가상피고",
                ),
                row(
                    7,
                    "충주지원",
                    "2026가단17(반소)",
                    "원고대리인",
                    "별개원고",
                    "별개피고",
                ),
                row(
                    8,
                    "충주지원",
                    "2026가단18",
                    "이해관계인대리인",
                    "가상원고",
                    "가상피고",
                ),
                row(
                    9,
                    "가상법원",
                    "2026가단19",
                    "피고대리인",
                    "가상원고",
                    "가상피고",
                ),
            ]
        };
        let preview = store.ecourt_import(rows(), &courts, false)?;
        assert_eq!(
            (
                preview.new,
                preview.existing,
                preview.duplicates,
                preview.counterclaims,
                preview.review
            ),
            (2, 1, 1, 1, 3)
        );
        assert_eq!(preview.rows[0].main_number.as_deref(), Some("2026가단16"));
        assert_eq!(preview.rows[2].party, "가상피고");

        let saved = store.ecourt_import(rows(), &courts, true)?;
        assert_eq!((saved.registered, saved.recorded_counterclaims), (2, 1));
        let repeated = store.ecourt_import(rows(), &courts, true)?;
        assert_eq!(
            (
                repeated.registered,
                repeated.recorded_counterclaims,
                repeated.existing_counterclaims
            ),
            (0, 0, 1)
        );
        let db = store.connection()?;
        let tracked: u32 = db.query_row("SELECT COUNT(*) FROM cases", [], |row| row.get(0))?;
        assert_eq!(tracked, 3);
        let link: (String, String, String) = db.query_row(
            "SELECT c.case_number,c.party,x.counterclaim_number FROM cases c JOIN case_counterclaims x ON c.id=x.case_id",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(
            link,
            ("2026가단16".into(), "가상원고".into(), "2026가단15".into())
        );
        Ok(())
    }

    #[test]
    fn reads_portal_sheet_headers_and_handles_inline_shared_and_formula_cells() -> Result<()> {
        let xml = r#"<worksheet><sheetData>
            <row><c t="inlineStr"><is><t>진행 중 사건</t></is></c></row>
            <row><c r="A2" t="s"><v>0</v></c><c r="B2" t="s"><v>1</v></c>
            <c r="D2" t="s"><v>2</v></c><c r="F2" t="s"><v>3</v></c><c r="G2" t="s"><v>4</v></c></row>
            <row r="7"><c r="A7" t="inlineStr"><is><r><t>서울중앙</t></r><r><t>지법</t></r></is></c>
            <c r="B7" t="str"><v>2026가단20</v></c><c r="D7" t="inlineStr"><is><t>신청인 대리인</t></is></c>
            <c r="F7" t="str"><v>가상신청인</v></c><c r="G7" t="str"><f>1</f><v>가상수식결과</v></c></row>
            </sheetData></worksheet>"#;
        let shared = HEADERS[..5]
            .iter()
            .map(|header| header.to_string())
            .collect::<Vec<_>>();
        let sheet = parse_xml(xml)?;
        let rows = parse_sheet(&sheet, &shared)?.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].line, 7);
        assert_eq!(rows[0].court, "서울중앙지법");
        assert_eq!(lookup_party(&rows[0]).as_deref(), Some("가상신청인"));
        assert!(rows[0].defendant.is_empty());
        assert!(read_workbook(b"not an xlsx").is_err());
        Ok(())
    }
}
