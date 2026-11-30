"use strict";

let ecourtReport;
let ecourtShown = 0;
const ecourtFile = $("ecourt-file");
const ecourtPreview = $("ecourt-preview");
const ecourtRegister = $("ecourt-register");
const ecourtMore = $("ecourt-more");
const ecourtStatus = $("ecourt-import-status");
const ecourtResultLabels = {
  new: "새 사건", existing: "이미 등록됨", duplicate: "엑셀 내 중복",
  review: "확인 필요", registered: "등록 완료",
  counterclaim: "본소에 반소 번호 기록 예정", counterclaim_recorded: "본소에 반소 번호 기록 완료",
  counterclaim_existing: "본소에 이미 기록됨",
};

function showEcourtStatus(message, error = false) {
  ecourtStatus.textContent = message;
  ecourtStatus.classList.toggle("error", error);
}

function appendEcourtRows() {
  const list = $("ecourt-rows");
  for (const change of ecourtReport.rows.slice(ecourtShown, ecourtShown + 50)) {
    const row = node("tr");
    const docket = node("td");
    docket.append(node("strong", change.number), node("div", change.court, "muted"));
    const result = node("td", ecourtResultLabels[change.status] || "");
    if (change.main_number) result.append(node("div", `본소 ${change.main_number}`, "hint"));
    if (change.reason) result.append(node("div", change.reason, "hint"));
    row.append(node("td", String(change.line)), docket, node("td", change.position),
      node("td", change.party || "—"), result);
    list.append(row);
  }
  ecourtShown += 50;
  ecourtMore.hidden = ecourtShown >= ecourtReport.rows.length;
}

function renderEcourtReport(report, saved) {
  ecourtReport = report;
  ecourtShown = 0;
  $("ecourt-rows").replaceChildren();
  $("ecourt-results").hidden = false;
  appendEcourtRows();
  ecourtRegister.hidden = !(report.new || report.counterclaims);
  ecourtRegister.textContent = report.new ? `새 사건 ${report.new}건 등록`
    : `반소 번호 ${report.counterclaims}건 기록`;
  showEcourtStatus([
    `전체 ${report.total}건`, saved ? `등록 완료 ${report.registered}건` : `새 사건 ${report.new}건`,
    `이미 등록 ${report.existing}건`,
    report.duplicates ? `엑셀 내 중복 ${report.duplicates}건` : "",
    report.counterclaims ? `반소 번호 기록 예정 ${report.counterclaims}건` : "",
    report.recorded_counterclaims ? `반소 번호 기록 완료 ${report.recorded_counterclaims}건` : "",
    report.existing_counterclaims ? `이미 기록된 반소 ${report.existing_counterclaims}건` : "",
    report.review ? `확인 필요 ${report.review}건` : "",
  ].filter(Boolean).join(" · "));
}

async function uploadEcourtWorkbook(commit) {
  const file = ecourtFile.files[0];
  if (!file) return;
  if (!/\.xlsx$/i.test(file.name) || file.size > 2_000_000) {
    showEcourtStatus("전자소송에서 내려받은 2MB 이하의 .xlsx 파일을 선택하세요.", true);
    return;
  }
  if (!commit) {
    ecourtReport = null;
    $("ecourt-results").hidden = true;
  }
  ecourtFile.disabled = ecourtPreview.disabled = ecourtRegister.disabled = true;
  showEcourtStatus(commit ? "가져오기 결과를 저장하는 중입니다." : "기존 사건과 비교하는 중입니다.");
  const endpoint = "/settings/ecourt-import" + (commit ? "" : "/preview");
  try {
    renderEcourtReport(await api(endpoint, file, AbortSignal.timeout(30_000)), commit);
    if (commit) void reload().catch(error => notice(error.message, true));
  } catch (error) {
    showEcourtStatus(error.message, true);
  } finally {
    ecourtFile.disabled = ecourtPreview.disabled = ecourtRegister.disabled = false;
  }
}

window.addEventListener("court-ready", () => {
  $("ecourt-import-card").hidden = !state.config?.ecourt_import;
});
ecourtFile.addEventListener("change", () => {
  ecourtReport = null;
  $("ecourt-results").hidden = true;
  showEcourtStatus("");
});
$("ecourt-import-form").addEventListener("submit", event => {
  event.preventDefault();
  void uploadEcourtWorkbook(false);
});
ecourtRegister.addEventListener("click", () => {
  if (ecourtReport?.new || ecourtReport?.counterclaims) void uploadEcourtWorkbook(true);
});
ecourtMore.addEventListener("click", appendEcourtRows);
