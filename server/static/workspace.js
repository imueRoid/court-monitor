"use strict";

const workspaceState = {
  panel: "changes", pages: {conflicts:0, issues:0},
  request: 0, nextChange: null, detail: null, progress: null,
};
const CASE_WORKSPACE_REFRESH_MS = 30_000;
const changeLabels = {
  hearing_added: "새 기일", hearing_changed: "기일 변경", hearing_cancelled: "기일 취소",
  delivery: "송달", filing: "제출", order: "주문·종국결과",
  appeal: "상소 상태", appeal_case: "상급심 사건번호", finality: "확정",
};

function workspaceCaseLabel(record) {
  return [record.court, record.number, record.party].filter(Boolean).join(" · ");
}

function caseWorkspaceLink(record, label = workspaceCaseLabel(record)) {
  const link = node("button", label, "workspace-case-link");
  link.type = "button";
  link.addEventListener("click", () => void openWorkspaceCase(record));
  return link;
}

async function openWorkspaceCase(record) {
  selectDashboardTab(dashboardTab, {load:false});
  state.checked.clear();
  clearTimeout(searchTimer);
  const scopeTab = record.finished ? finishedTab : $("ongoing-tab");
  const otherTab = record.finished ? $("ongoing-tab") : finishedTab;
  function searchTab(tab) {
    selectCaseViewTab(tab, {load:false});
    Object.assign(state, {exactCase:record.id, selected:record.id, query:"", page:1});
    $("case-search").value = "";
    return reload();
  }
  try {
    await searchTab(scopeTab);
    if (state.exactCase !== record.id) return;
    let row = state.cases.find(item => item.id === record.id);
    if (!row) {
      await searchTab(otherTab);
      if (state.exactCase !== record.id) return;
      row = state.cases.find(item => item.id === record.id);
    }
    if (!row) {
      $("clear-exact-case").focus();
      return;
    }
    state.selected = row.id;
    renderCases();
    detailCard.scrollIntoView({block:"nearest"});
    $("detail-title").focus({preventScroll:true});
    void refreshDetail(row);
  } catch (error) {
    notice(error.message, true);
  }
}

function workspaceRows(id, rows, empty, render) {
  const list = $(id);
  list.replaceChildren();
  if (!rows.length) list.append(node("li", empty, "workspace-empty"));
  else for (const item of rows) list.append(render(item));
}

function workspaceChange(event) {
  const item = node("li");
  const header = node("div", undefined, "workspace-item-heading");
  header.append(node("strong", changeLabels[event.kind] || "변경사항"), node("time", fmt(event.at)));
  item.append(header, caseWorkspaceLink(event.case));
  if (event.before) item.append(node("p", "이전 " + event.before, "workspace-previous"));
  if (event.after) item.append(node("p", event.after, "workspace-record"));
  return item;
}

function workspaceConflict(event) {
  const item = node("li");
  const kind = event.kind === "overlap" ? "기일 겹침 가능" : "법원 간 시간 부족";
  item.append(node("strong", `${kind} · 기일 시작 간격 ${event.minutes}분`));
  for (const appointment of [event.first, event.second]) {
    const block = node("div", undefined, "workspace-appointment");
    block.append(caseWorkspaceLink(appointment.case));
    block.append(node("p", [hearingText(appointment.hearing), appointment.hearing.location].filter(Boolean).join(" · ")));
    item.append(block);
  }
  return item;
}

function workspaceIssue(issue) {
  const item = node("li");
  item.append(caseWorkspaceLink(issue.case));
  item.append(node("p", issue.last_checked ? `마지막 조회 성공 ${fmt(issue.last_checked)}` : "성공한 조회 기록 없음", "hint"));
  if (issue.lookup_error) item.append(node("p", `조회 오류${issue.failures > 1 ? ` ${issue.failures}회 연속` : ""} · ${issue.lookup_error}`, "error"));
  for (const warning of issue.lookup_warnings) item.append(node("p", warning, "error"));
  if (issue.pending) {
    item.append(node("strong", `캘린더 반영 대기 ${issue.pending}건`));
    for (const hearing of issue.pending_events) item.append(node("p", hearingText(hearing)));
    if (issue.pending > issue.pending_events.length) item.append(node("p", "나머지 일정은 사건 상세에서 확인할 수 있습니다.", "hint"));
  }
  if (issue.calendar_error) item.append(node("p", "캘린더 오류 · " + issue.calendar_error, "error"));
  if (issue.calendar_synced_at) item.append(node("p", "마지막 캘린더 반영 " + fmt(issue.calendar_synced_at), "hint"));
  return item;
}

function workspacePagination(type, data) {
  const page = workspaceState.pages[type];
  $(type === "issues" ? "issue-pagination" : "conflict-pagination").hidden = page === 0 && !data.more;
  $(type + "-prev").disabled = page === 0;
  $(type + "-next").disabled = !data.more;
  $(type + "-page").textContent = `${page + 1} 페이지`;
}

async function reloadWorkspace({older = false} = {}) {
  const panel = workspaceState.panel;
  const request = ++workspaceState.request;
  const status = $("workspace-status");
  status.textContent = "불러오는 중입니다.";
  const more = $("changes-more");
  more.disabled = true;
  try {
    const signal = AbortSignal.timeout(15_000);
    if (panel === "changes") {
      const query = new URLSearchParams({kind:$("change-filter").value});
      if (older && workspaceState.nextChange) query.set("before", workspaceState.nextChange);
      const data = await api("/workspace/changes?" + query, undefined, signal);
      if (request !== workspaceState.request) return;
      workspaceState.older = older;
      if (older) $("change-list").append(...data.items.map(workspaceChange));
      else workspaceRows("change-list", data.items, "선택한 유형의 변경사항이 없습니다.", workspaceChange);
      workspaceState.nextChange = data.next_before;
      more.hidden = !data.next_before;
    } else {
      const query = new URLSearchParams(workspaceState.pages);
      const data = await api("/workspace?" + query, undefined, signal);
      if (request !== workspaceState.request) return;
      const gap = $("hearing-gap");
      if (document.activeElement !== gap) gap.value = data.gap_minutes;
      $("conflict-hint").textContent = `등록 사건의 기일을 비교합니다. 일정은 ${data.hearing_minutes}분으로 계산하며, 시각이 표시된 기일을 확인합니다.`;
      $("issues-calendar-status").textContent = data.calendar_configured ? "" : "Google Calendar 연결 후 대기 중인 일정을 반영합니다.";
      if (panel === "conflicts") {
        workspaceRows("conflict-list", data.conflicts.items, "확인할 기일 충돌이 없습니다.", workspaceConflict);
        workspacePagination(panel, data.conflicts);
      } else {
        workspaceRows("issue-list", data.issues.items, "조회 오류와 캘린더 반영 대기가 없습니다.", workspaceIssue);
        workspacePagination(panel, data.issues);
      }
    }
    status.textContent = "";
  } catch (error) {
    if (request === workspaceState.request) status.textContent = error.message;
  } finally {
    if (request === workspaceState.request) more.disabled = false;
  }
}

bindTabs([$("changes-tab"), $("conflicts-tab"), $("issues-tab")], tab => {
  workspaceState.panel = tab.id.split("-")[0];
  void reloadWorkspace();
});
$("reload-workspace").addEventListener("click", () => {
  void reloadWorkspace();
  void loadWorkspaceCalendar();
});
$("change-filter").addEventListener("change", () => void reloadWorkspace());
$("changes-more").addEventListener("click", () => void reloadWorkspace({older:true}));
for (const type of ["conflicts", "issues"]) {
  for (const [suffix, step] of [["prev",-1],["next",1]]) {
    $(type + "-" + suffix).addEventListener("click", () => {
      workspaceState.pages[type] = Math.max(0, workspaceState.pages[type] + step);
      void reloadWorkspace();
    });
  }
}
$("hearing-gap-form").addEventListener("submit", async event => {
  event.preventDefault();
  const button = event.currentTarget.querySelector("button");
  const message = $("hearing-gap-status");
  button.disabled = true;
  message.textContent = "";
  try {
    const result = await api("/settings/hearing-gap", {minutes:$("hearing-gap").valueAsNumber});
    $("hearing-gap").value = result.minutes;
    message.textContent = "최소 간격을 저장했습니다.";
    workspaceState.pages.conflicts = 0;
    await reloadWorkspace();
  } catch (error) {
    message.textContent = error.message;
  } finally {
    button.disabled = false;
  }
});

function showCaseWorkspace(data) {
  const {chain, deadlines, pending_events:pending} = data;
  const chainNames = new Map(chain.map(item => [item.case.id, workspaceCaseLabel(item.case)]));
  $("case-chain").hidden = chain.length <= 1 && !chain[0]?.origin;
  workspaceRows("case-chain-list", chain, "", entry => {
    const item = node("li");
    item.append(entry.current ? node("strong", workspaceCaseLabel(entry.case)) : caseWorkspaceLink(entry.case));
    if (entry.current) item.append(node("span", "현재 사건", "badge"));
    const parents = entry.parents.map(id => chainNames.get(id)).filter(Boolean);
    if (parents.length || entry.origin) {
      item.append(node("p", (entry.mediation ? "원사건 " : "원심 ") + (parents.join(" / ") || entry.origin), "hint"));
    }
    if (entry.order) item.append(node("p", entry.order, "workspace-record"));
    if (entry.finality) item.append(node("p", "확정 " + entry.finality));
    if (entry.next_hearing) item.append(node("p", "차회 " + hearingText(entry.next_hearing)));
    if (entry.state === "other_counsel") item.append(node("p", "다른 대리인 · 자동 조회 종료", "hint"));
    return item;
  });
  $("case-deadlines").hidden = deadlines.length === 0;
  workspaceRows("case-deadline-list", deadlines, "", deadline => {
    const item = node("li");
    item.append(node("strong", hearingText(deadline.hearing)));
    item.append(node("p", deadline.basis || "저장된 기한 계산 근거가 없습니다.", "workspace-record"));
    if (deadline.source) item.append(node("p", "법원 기록 · " + deadline.source, "hint workspace-record"));
    if (deadline.pending) item.append(node("p", deadline.error || "캘린더 반영 대기", deadline.error ? "error" : "hint"));
    return item;
  });
  $("case-pending").hidden = pending.length === 0;
  workspaceRows("case-pending-list", pending, "", event => {
    const item = node("li", hearingText(event.hearing));
    if (event.error) item.append(node("p", event.error, "error"));
    return item;
  });
}

function renderCaseWorkspace(row) {
  const section = $("case-workspace-details");
  section.hidden = !state.config?.case_workspace;
  if (section.hidden) return;
  const previous = workspaceState.detail;
  const key = JSON.stringify([row.last_checked, row.calendar_pending, row.calendar_error, row.higher_case_origin]);
  if (previous?.id === row.id && previous.key === key
      && (!previous.loadedAt || Date.now() - previous.loadedAt < CASE_WORKSPACE_REFRESH_MS)) return;
  const pending = {id:row.id, key, dataKey:previous?.id === row.id ? previous.dataKey : null};
  workspaceState.detail = pending;
  const status = $("case-workspace-status");
  if (previous?.id !== row.id) {
    showCaseWorkspace({chain:[], deadlines:[], pending_events:[]});
    status.textContent = "사건별 업무 정보를 불러오는 중입니다.";
    $("case-deadlines").open = true;
    $("case-chain").open = true;
    $("case-pending").open = Boolean(row.calendar_pending || row.calendar_error);
  }
  api(`/cases/${row.id}/workspace`, undefined, AbortSignal.timeout(15_000)).then(data => {
    if (workspaceState.detail !== pending) return;
    if (state.selected !== row.id) { workspaceState.detail = null; return; }
    const dataKey = JSON.stringify(data);
    if (dataKey !== pending.dataKey) showCaseWorkspace(data);
    pending.dataKey = dataKey;
    pending.loadedAt = Date.now();
    status.textContent = "";
  }).catch(error => {
    if (workspaceState.detail !== pending) return;
    workspaceState.detail = null;
    if (state.selected === row.id) status.textContent = error.message;
  });
}

function progressType(entry) {
  const text = entry.content.replace(/\s/g, "");
  if (entry.action === "4" || entry.action === "9") return "delivery";
  if (entry.action === "3" || /(?:제출|접수|제출함|접수됨)$/.test(text)) return "filing";
  if (text.endsWith("송달")) return "delivery";
  return "";
}

function renderCaseProgress(row) {
  const enabled = state.config?.case_workspace;
  $("progress-panel").hidden = !row.show_progress && !enabled;
  if ($("progress-panel").hidden) return;
  $("progress-filters").hidden = !enabled;
  const select = $("progress-filter");
  const showInterval = row.show_progress && row.state !== "other_counsel";
  const updates = row.observed?.manual_progress_updates;
  const newOption = select.querySelector('[value="new"]');
  newOption.disabled = newOption.hidden = !Array.isArray(updates);
  if (workspaceState.progress?.id !== row.id) {
    select.value = showInterval ? "interval" : "all";
    $("progress-search").value = "";
    workspaceState.progress = {id:row.id, limit:20};
  }
  select.querySelector('[value="interval"]').disabled = !showInterval;
  if (!showInterval && select.value === "interval") select.value = "all";
  if (newOption.disabled && select.value === "new") select.value = "all";
  const mode = enabled ? select.value : "interval";
  const interval = row.progress_interval || {};
  const range = $("progress-range");
  if (mode === "interval") {
    const start = interval.previous ? "지난 기일 " + hearingText(interval.previous) + "부터" : "최초 진행 내역부터";
    const end = interval.next ? `차회 기일 ${hearingText(interval.next)} 전까지` : `${interval.through || "현재"}까지`;
    range.textContent = start + " → " + end;
    if (row.observed?.cancelled_verdict_days?.length) range.textContent += " · 취소·변경이 확인된 선고기일은 제외했습니다.";
  } else range.textContent = "";
  const folded = text => text.toLocaleLowerCase().replace(/\s/g, "");
  const query = folded($("progress-search").value);
  const newEntries = new Set((updates || []).map(index => row.observed.progress?.[index]));
  const entries = (mode === "interval" ? interval.entries : row.observed?.progress) || [];
  const filtered = entries.filter(entry =>
    (mode === "interval" || mode === "all" || (mode === "new" ? newEntries.has(entry) : progressType(entry) === mode)) &&
    (!query || folded(`${entry.day} ${entry.content} ${entry.result}`).includes(query)));
  $("progress-status").textContent = state.detailErrors.get(row.id) ||
    (row.refresh_pending ? "최신 진행 내역을 조회하고 있습니다. 저장된 내역을 먼저 표시합니다." :
      filtered.length ? `${filtered.length}건 · 최신순${updates ? ` · 이번 조회 새 내역 ${updates.length}건` : ""}` : "조건에 맞는 진행 내역이 없습니다.");
  const limit = workspaceState.progress.limit;
  $("progress-entries").replaceChildren(...filtered.slice(0, limit).map(entry => {
    const item = node("li");
    const content = node("div");
    if (newEntries.has(entry)) content.append(node("span", "새로 확인", "badge progress-new"));
    content.append(document.createTextNode(entry.content || "진행 결과"));
    item.append(node("time", entry.day), content);
    if (entry.result) item.append(node("div", entry.result, "progress-result"));
    return item;
  }));
  $("progress-more").hidden = filtered.length <= limit;
}

function refreshProgress(reset) {
  const row = state.cases.find(item => item.id === state.selected);
  if (!row || !workspaceState.progress) return;
  workspaceState.progress.limit = reset ? 20 : workspaceState.progress.limit + 20;
  renderCaseProgress(row);
}
$("progress-filter").addEventListener("change", () => refreshProgress(true));
$("progress-search").addEventListener("input", () => refreshProgress(true));
$("progress-more").addEventListener("click", () => refreshProgress(false));
