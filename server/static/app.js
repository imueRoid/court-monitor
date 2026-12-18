"use strict";
const state = {csrf:"", courts:[], cases:[], selected:null, exactCase:null, checked:new Set(), deleting:false, config:null, calendarConfigured:null, scope:"ongoing", scopeLoading:true, scopeTotal:0, query:"", page:1, pageSize:10, pages:1, total:0, metrics:{}, request:0, detailRequests:new Map(), detailErrors:new Map()};
const $ = id => document.getElementById(id);
const detailCard = $("detail-card");
const dashboardTab = $("dashboard-tab");
const workspaceTab = $("workspace-tab");
const settingsTab = $("settings-tab");
const finishedTab = $("finished-tab");
let activeDashboardTab;
let searchTimer;
let caseReload;
let lastLogId;
let lastChangeId;
let bulkRefresh;
let startingBulkRefresh = false;
let bulkRefreshError = "";
let editingCaseId;

function setCalendarConfigured(configured) {
  state.calendarConfigured = configured;
  placeGoogleCard();
}

function placeGoogleCard() {
  if (state.calendarConfigured === null || !activeDashboardTab) return;
  const onDashboard = activeDashboardTab === dashboardTab && !state.calendarConfigured;
  const destination = $(onDashboard ? "google-setup" : "google-settings");
  const card = $("google-card");
  if (card.parentElement === destination) return;
  const restoreFocus = card.contains(document.activeElement);
  destination.append(card);
  if (restoreFocus) activeDashboardTab.focus();
}

function bindTabs(tabs, onSelect) {
  function select(tab, options) {
    for (const item of tabs) {
      const selected = item === tab;
      item.setAttribute("aria-selected", String(selected));
      item.tabIndex = selected ? 0 : -1;
      $(item.getAttribute("aria-controls")).hidden = !selected;
    }
    onSelect(tab, options);
  }
  for (const tab of tabs) {
    tab.addEventListener("click", () => select(tab));
    tab.addEventListener("keydown", event => {
      const visible = tabs.filter(item => !item.hidden);
      const index = visible.indexOf(tab);
      const destination = {
        ArrowLeft: visible.at(index - 1),
        ArrowRight: visible[(index + 1) % visible.length],
        Home: visible[0], End: visible.at(-1),
      }[event.key];
      if (!destination) return;
      event.preventDefault();
      select(destination);
      destination.focus();
    });
  }
  return select;
}

function selectCaseTab(tab, {load = true} = {}) {
  const scope = tab === finishedTab ? "finished" : "ongoing";
  if (scope === state.scope) return;
  clearTimeout(searchTimer);
  state.checked.clear();
  Object.assign(state,{scope,scopeLoading:true,scopeTotal:0,query:"",cases:[],selected:null,exactCase:null,page:1,pages:1,total:0});
  $("case-search").value = "";
  $(tab.getAttribute("aria-controls")).append($("case-list"));
  renderCases();
  if(load && state.config)reload().catch(error=>notice(error.message,true));
}

const selectDashboardTab = bindTabs([workspaceTab, dashboardTab, settingsTab], (tab, {load = true} = {}) => {
  activeDashboardTab = tab;
  placeGoogleCard();
  if (tab === dashboardTab && load && state.config?.compact_cases) {
    void reload().catch(error => notice(error.message, true));
  }
  if (tab === workspaceTab) {
    void reloadWorkspace();
    void loadWorkspaceCalendar();
  }
});
const selectCaseViewTab = bindTabs([$("ongoing-tab"), finishedTab], selectCaseTab);
const googleResult = new URLSearchParams(location.search).get("google");

const node = (tag,text,cls) => {const el=document.createElement(tag);if(text!==undefined)el.textContent=text;if(cls)el.className=cls;return el;};
const fmt = stamp => stamp ? new Intl.DateTimeFormat("ko-KR",{timeZone:state.config?.timezone||"Asia/Seoul",dateStyle:"short",timeStyle:"short"}).format(new Date(stamp*1000)) : "—";
const labels={
  pending:"조회 대기", monitoring:"변론 진행중", awaiting_verdict:"변론 종결됨",
  checking_order:"주문 확인중", decided:"주문·종국결과 확인",
};
function judgmentStage(row) {
  if (row.judgment_stage) return row.judgment_stage;
  if (row.state === "done") return "decided";
  if (row.state === "awaiting_order") return "checking_order";
  return "before_verdict";
}
function caseBadge(row) {
  if (row.state === "other_counsel") return node("span", "다른 대리인 · 자동 조회 종료", "badge pause");
  if (row.finalized) return node("span", "확정 · 자동 조회 종료", "badge pause");
  if (!row.active) return node("span", "일시중지", "badge pause");
  const stage = judgmentStage(row);
  const label = stage === "before_verdict" ? (row.state === "pending" ? "pending" : "monitoring") : stage;
  const waiting = stage === "awaiting_verdict" || stage === "checking_order";
  return node("span", labels[label], waiting ? "badge wait" : "badge");
}
function notice(text,warn=false){$("notice").textContent=text;$("notice").classList.toggle("warn",warn);}

function refreshScheduleText(policy) {
  if (policy?.mode === "sequential") return `순차 자동 조회 중 · 사건 사이 ${policy.seconds ?? policy.minutes * 60}초`;
  if (policy?.mode === "scheduled") {
    const hours = policy.hours.map(hour => `${String(hour).padStart(2, "0")}시`);
    return `자동 조회 시각 · 한국시간 ${hours.join("·")}`;
  }
  return "자동 확인 중 · 한국시간 09시·11시·14시·17시 · 법원에서 확정일이 확인되면 자동 종료";
}

function updateRefreshScheduleFields() {
  const mode = $("refresh-mode").value;
  $("refresh-interval-field").hidden = $("refresh-interval").disabled = mode !== "sequential";
  $("refresh-hours-field").hidden = $("refresh-hours").disabled = mode !== "scheduled";
  $("refresh-schedule-hint").textContent = {
    default: "한국시간 09시·11시·14시·17시 기본 조회와 기일·선고에 따른 추가 조회를 적용합니다.",
    sequential: "자동 조회를 켠 모든 진행 중인 사건을 등록 순서대로 조회합니다. 한 건이 끝나면 입력한 초만큼 기다리며, 마지막 사건 뒤에는 첫 사건으로 돌아갑니다. 판결 주문이 확인된 사건의 후속 조회는 예정 시각이 지난 건만 순서대로 처리합니다.",
    scheduled: "24시간제 정각을 쉼표로 구분해 입력하세요. 예시 7, 8, 10, 14, 16, 18, 19",
  }[mode];
  const gap = state.config?.court_request_gap_seconds;
  if (mode === "sequential" && gap) {
    $("refresh-schedule-hint").textContent += ` 법원 조회 시작 사이에는 최소 ${gap}초 간격이 적용됩니다.`;
  }
}

function showRefreshScheduleSettings(policy) {
  if (!policy) return;
  $("refresh-schedule-card").hidden = false;
  $("refresh-mode").value = policy.mode;
  if (policy.mode === "sequential") $("refresh-interval").value = policy.seconds ?? policy.minutes * 60;
  if (policy.mode === "scheduled") $("refresh-hours").value = policy.hours.join(", ");
  updateRefreshScheduleFields();
}

$("refresh-mode").addEventListener("change", updateRefreshScheduleFields);
$("refresh-schedule-form").addEventListener("submit", async event => {
  event.preventDefault();
  const status = $("refresh-schedule-status");
  status.textContent = "";
  status.classList.remove("error");
  const mode = $("refresh-mode").value;
  const policy = {mode};
  if (mode === "sequential") policy.seconds = $("refresh-interval").valueAsNumber;
  if (mode === "scheduled") {
    const hours = $("refresh-hours").value.split(",").map(part => part.trim());
    if (hours.length > 24 || hours.some(hour => !/^\d{1,2}$/.test(hour) || Number(hour) > 23)) {
      status.textContent = "0~23 사이 시각을 쉼표로 구분해 입력하세요.";
      status.classList.add("error");
      return;
    }
    policy.hours = hours.map(Number);
  }
  const save = $("refresh-schedule-save");
  save.disabled = true;
  try {
    state.config.refresh_schedule = await api("/settings/refresh-schedule", policy);
    showRefreshScheduleSettings(state.config.refresh_schedule);
    if (state.calendarConfigured) notice(refreshScheduleText(state.config.refresh_schedule));
    renderCases();
    status.textContent = "자동 조회 설정을 저장했습니다.";
  } catch (error) {
    status.textContent = error.message;
    status.classList.add("error");
  } finally {
    save.disabled = false;
  }
});

async function api(path, body, signal) {
  const options = {credentials:"same-origin", headers:{}, signal};
  if (body !== undefined) {
    const fileUpload = body instanceof Blob;
    options.method = "POST";
    options.headers = {"Content-Type":fileUpload ? "application/octet-stream" : "application/json", "X-CSRF-Token":state.csrf};
    options.body = fileUpload ? body : JSON.stringify(body);
  }
  const response = await fetch("/api" + path, options);
  if (response.status === 401) location.assign("/login");
  const data = await response.json().catch(error => {
    if (response.ok) throw error;
    return {};
  });
  if (!response.ok) {
    let error = data.detail;
    if (Array.isArray(error)) error = error.map(item => item.msg).join(" / ");
    if (response.status === 413 && typeof error !== "string") error = "업로드할 파일이 너무 큽니다.";
    throw Object.assign(new Error(typeof error === "string" ? error : "서버 요청을 처리하지 못했습니다."), {status:response.status});
  }
  return data;
}
async function reloadDiagnostics() {
  const button = $("reload-diagnostics");
  if (button.disabled) return;
  const status = $("diagnostics-status");
  const log = $("diagnostics-log");
  button.disabled = true;
  status.textContent = "진단 로그를 불러오는 중입니다.";
  try {
    const data = await api("/diagnostics");
    log.textContent = data.log;
    log.hidden = !data.log;
    status.textContent = data.log ? "" : "아직 저장된 진단 로그가 없습니다.";
    log.scrollTop = log.scrollHeight;
  } catch (error) {
    status.textContent = "진단 로그를 불러오지 못했습니다. " + error.message;
  } finally {
    button.disabled = false;
  }
}
$("server-diagnostics").addEventListener("toggle", event => {
  if (event.currentTarget.open) reloadDiagnostics();
});
$("reload-diagnostics").addEventListener("click", reloadDiagnostics);
function button(text,run){const el=node("button",text,"secondary");el.addEventListener("click",async()=>{el.disabled=true;try{await run();await reload();}catch(error){notice(error.message,true);}finally{el.disabled=false;}});return el;}
function hearingText(hearing) {
  return [hearing.day, hearing.clock, hearing.kind].filter(Boolean).join(" ");
}
function renderCases(patch = false){
  const table=$("cases");
  const focusedCase=document.activeElement?.classList.contains("case-link")?document.activeElement.dataset.caseId:null;
  const focusedDetail=detailCard.contains(document.activeElement)?document.activeElement:null;
  const existing = patch ? [...table.querySelectorAll("tr[data-case-id]")] : [];
  const reuse = patch && existing.length === state.cases.length && state.cases.every((row, i) =>
    existing[i].dataset.caseId === row.id &&
    existing[i].classList.contains("case-expanded") === (row.id === state.selected));
  if (!reuse) {
    detailCard.remove();
    table.replaceChildren();
  }
  if(!state.cases.some(row=>row.id===state.selected))state.selected=null;
  $("case-list").setAttribute("aria-busy",String(state.scopeLoading));
  $("empty").hidden=state.cases.length>0;
  $("empty").textContent=state.scopeLoading?"사건을 불러오는 중입니다.":state.exactCase?"현재 목록에서 이 사건을 찾을 수 없습니다.":state.query?"검색 결과가 없습니다. 다른 검색어를 입력해 주세요.":
    state.scope==="finished"?"종료된 사건이 없습니다.":"진행 중인 사건이 없습니다.";
  $("total").textContent=state.metrics.ongoing||0;
  for(const key of ["monitoring","waiting","pending"])$(key).textContent=state.metrics[key]||0;
  const start=state.total?(state.page-1)*state.pageSize+1:0;
  $("case-count").textContent=state.scopeLoading?"":`전체 ${state.scopeTotal}건 · 검색 결과 ${state.total}건 · ${start}–${Math.min(state.page*state.pageSize,state.total)}건 표시`;
  $("page-info").textContent=`${state.page} / ${state.pages} 페이지`;
  $("previous-page").disabled=state.page<=1;
  $("next-page").disabled=state.page>=state.pages;
  $("clear-exact-case").hidden=!state.exactCase;
  renderSelection();
  for(const [index,row] of state.cases.entries()){
    const expanded=state.selected===row.id;
    const old = reuse && existing[index];
    if (old && row.version && old.dataset.version === row.version) {
      if (expanded) renderCaseWorkspace(row);
      continue;
    }
    const tr=node("tr",undefined,expanded?"case-expanded":"");
    tr.dataset.caseId = row.id;
    if (row.version) tr.dataset.version = row.version;
    const checkCell=node("td");
    const check=node("input",undefined,"case-checkbox");
    check.type="checkbox";check.checked=state.checked.has(row.id);check.dataset.caseId=row.id;
    check.disabled=state.deleting;
    check.setAttribute("aria-label",`${row.court} ${row.case_number} ${row.party} 선택`);
    check.addEventListener("change",()=>{if(check.checked)state.checked.add(row.id);else state.checked.delete(row.id);renderSelection();});
    checkCell.append(check);
    const caseCell=node("td");
    const link=node("button",row.case_number,"case-link");
    link.dataset.caseId=row.id;
    link.setAttribute("aria-expanded",String(expanded));
    if(expanded)link.setAttribute("aria-controls","detail-card");
    link.addEventListener("click", async () => {
      state.selected = expanded ? null : row.id;
      if (expanded || row.observed) {
        renderCases();
      } else {
        // Read saved details even for finalized cases. Only refreshDetail
        // may request a new court lookup, under the existing eligibility rules.
        try { await reload(); }
        catch (error) {
          if (state.selected === row.id) {
            state.selected = null;
            renderCases();
            notice(error.message, true);
          }
          return;
        }
      }
      const selected = state.cases.find(item => item.id === state.selected);
      if (!expanded && selected?.id === row.id) void refreshDetail(selected);
    });
    const caseNumberActions = node("div", undefined, "case-number-actions");
    caseNumberActions.append(link);
    if (state.config?.case_editing) {
      const edit = node("button", "편집", "secondary case-edit-button");
      edit.type = "button";
      edit.setAttribute("aria-label", `${row.case_number} 사건 편집`);
      edit.addEventListener("click", () => editCase(row));
      caseNumberActions.append(edit);
    }
    caseCell.append(caseNumberActions,node("div",row.court,"muted"));
    caseCell.append(node("div",row.case_category||"사건 종류 미확인","muted"));
    const status=node("td");
    status.append(caseBadge(row));
    if(row.last_error)status.append(node("div","조회 오류 · 상세 확인","error"));
    const hearing=row.next_hearing;
    const day=node("td",hearing?hearingText(hearing):"확인된 차회 기일 없음");
    const checked=node("td",row.last_checked ? `성공 ${fmt(row.last_checked)}` : "성공 기록 없음");
    if (row.last_attempt > (row.last_checked || 0)) {
      checked.append(node("div", `시도 ${fmt(row.last_attempt)}`, "muted"));
    }
    let next = fmt(row.next_check);
    if (row.state === "other_counsel" || row.finalized) next = "지금 확인을 누를 때만 조회";
    else if (!row.active) next = "일시중지";
    else if (row.state !== "done" || row.next_check) {
      const mode = state.config?.refresh_schedule?.mode;
      if (mode === "sequential") next = "순차 조회 대기";
      if (mode === "scheduled") next = "지정 시각 조회 대기";
    }
    checked.append(node("div", `다음: ${next}`, "muted"));
    const sync=node("td",row.calendar_pending?`${row.calendar_pending}건 대기`:"반영 완료 / 일정 없음");
    if(row.calendar_error)sync.append(node("div",row.calendar_error,"error"));
    const actions=node("td");
    const group=node("div",undefined,"row-actions");
    const refresh = button("지금 확인", async () => {
      await api(`/cases/${row.id}/refresh`, {});
      if (row.state === "other_counsel" && state.cases.some(item => item.id === row.id)) state.selected = row.id;
    });
    group.append(refresh);
    if (row.state === "other_counsel" || row.finalized) refresh.disabled = row.refresh_pending;
    else group.append(button(row.active?"중지":"재개",()=>api(`/cases/${row.id}/active`,{active:!row.active})));
    actions.append(group);
    tr.append(checkCell,caseCell,node("td",row.party),status,day,checked,sync,actions);
    if (old) old.replaceWith(tr);
    else table.append(tr);
    if(expanded && row.observed){
      if (!old || !table.contains(detailCard)) {
        const detailRow=node("tr",undefined,"case-detail-row");
        const cell=node("td");cell.colSpan=8;
        cell.append(detailCard);detailRow.append(cell);tr.after(detailRow);
      }
      renderDetail(row);
      if (focusedDetail && !focusedDetail.hidden) focusedDetail.focus({preventScroll:true});
    }
    if(focusedCase===row.id)link.focus({preventScroll:true});
  }
}
function renderSelection(){
  const count=state.checked.size;
  $("selection-count").textContent=`${count}건 선택 (다른 페이지의 선택 포함)`;
  $("delete-selected").disabled=!count||state.deleting;
  $("clear-selection").disabled=!count||state.deleting;
  const pageCount=state.cases.filter(row=>state.checked.has(row.id)).length;
  $("select-page").checked=state.cases.length>0&&pageCount===state.cases.length;
  $("select-page").indeterminate=pageCount>0&&pageCount<state.cases.length;
  $("select-page").disabled=!state.cases.length||state.deleting;
}
$("select-page").addEventListener("change",()=>{
  for(const row of state.cases){if($("select-page").checked)state.checked.add(row.id);else state.checked.delete(row.id);}
  renderCases();
});
$("clear-selection").addEventListener("click",()=>{state.checked.clear();renderCases();});
$("delete-selected").addEventListener("click",async()=>{
  const ids=[...state.checked];
  if(!ids.length||state.deleting)return;
  if(!confirm(`선택한 ${ids.length}건의 사건과 저장된 조회 내용·자동 확인 일정을 삭제할까요?\n삭제 후 복구할 수 없습니다. Google Calendar에 이미 등록된 일정은 유지됩니다.`))return;
  state.deleting=true;renderCases();
  try{
    const result=await api("/cases/delete",{ids});
    ids.forEach(id=>state.checked.delete(id));
    if(ids.includes(state.selected))state.selected=null;
    await reload();
    notice(`${result.deleted}건의 사건을 삭제했습니다.`);
  }catch(error){notice(error.message,true);}
  finally{state.deleting=false;renderSelection();for(const checkbox of document.querySelectorAll("#cases .case-checkbox"))checkbox.disabled=false;}
});
function renderDetail(row) {
  renderCaseProgress(row);
  detailCard.hidden = false;
  $("detail-title").textContent = `${row.court} ${row.case_number} · ${row.party}`;
  const representative = $("representative-settings");
  const counsel = row.observed?.counsel;
  representative.hidden = typeof row.lawyer_name !== "string" || row.state === "other_counsel";
  if (representative.dataset.caseId !== row.id) {
    representative.dataset.caseId = row.id;
    representative.open = !counsel;
    $("representative-name").value = row.representative || "";
    $("representative-status").textContent = "";
  } else if (representative.dataset.confirmed !== String(Boolean(counsel))) {
    representative.open = !counsel;
  }
  representative.dataset.confirmed = String(Boolean(counsel));
  $("representative-heading").textContent = counsel ? `대리인 확인됨 · ${counsel.name}` : "대리인 정보 입력";
  $("representative-evidence").textContent = counsel
    ? [counsel.firm, counsel.client ? `${counsel.client} 대리` : "법원 명단에서 대리 관계 확인"].filter(Boolean).join(" · ")
    : row.lawyer_name
      ? row.refresh_pending
        ? `${row.lawyer_name} 변호사의 대리 관계를 확인 중입니다.`
        : `${row.lawyer_name} 변호사의 대리 관계를 확인하지 못했습니다. 이 사건의 변호사 실명을 입력하세요.`
      : "법원에 등록된 변호사 실명을 입력하세요.";
  const stage = judgmentStage(row);
  const pending = stage === "decided" && row.refresh_pending ? " · 상소·확정 정보 조회 중" : "";
  const service = row.observed?.awaiting_judgment_service ? " · 판결문 송달 확인 중" : "";
  const attempt = row.last_attempt > (row.last_checked || 0) ? ` · 최근 시도 ${fmt(row.last_attempt)}` : "";
  $("detail-time").textContent = `최근 조회 성공 ${fmt(row.last_checked)}${attempt}${pending}${service}`;
  const detail = $("detail");
  detail.replaceChildren(node("dt", "사건 종류"), node("dd", row.case_category || "확인되지 않음"));
  if (row.higher_case_origin) {
    detail.append(node("dt", "자동 등록 출처"), node("dd", row.higher_case_origin));
  }
  if (row.counterclaims?.length) {
    detail.append(node("dt", "반소 사건번호"), node("dd", row.counterclaims.join("\n")));
  }
  if (row.state === "other_counsel") {
    detail.append(node("dt", "조회 상태"), node("dd", "다른 대리인이 확인돼 자동 조회를 종료했습니다. 지금 확인을 누르면 최신 진행 내역을 볼 수 있습니다."));
  }
  if (row.finalized && row.state !== "other_counsel") {
    detail.append(node("dt", "조회 상태"), node("dd", "확정된 사건입니다. 지금 확인을 누르면 다시 조회합니다."));
  }
  if (stage === "checking_order" || stage === "decided") {
    const fields = ["판결 주문", "선고일자"];
    if (stage === "decided") fields.push("상소제기 여부", "상소사건번호", "확정 여부");
    for (const key of fields) {
      detail.append(node("dt", key), node("dd", row.observed?.summary?.[key] || "확인되지 않음"));
    }
  } else {
    const next = row.next_hearing;
    const label = next?.kind === "변론" ? "차회 변론기일" : next?.kind === "선고" ? "차회 선고기일" : "차회 기일";
    const description = next ? [hearingText(next), next.location].filter(Boolean).join(" · ") : "확인된 차회 기일 없음";
    detail.append(node("dt", label), node("dd", description));
  }
  const requestError = stage === "decided" ? state.detailErrors.get(row.id) : "";
  $("detail-error").textContent = [requestError, row.last_error, row.calendar_error, ...(row.observed?.warnings || [])].filter(Boolean).join("\n");
  renderCaseWorkspace(row);
}
async function refreshDetail(row){
  if(row.state==="other_counsel" || row.finalized)return;
  const previous=state.detailRequests.get(row.id)||0;
  if(Date.now()-previous<60000)return;
  state.detailRequests.set(row.id,Date.now());
  state.detailErrors.delete(row.id);
  try{await api("/cases/"+row.id+"/detail-refresh",{});await reload();}
  catch(error){state.detailRequests.delete(row.id);state.detailErrors.set(row.id,"최신 조회 요청 실패: "+error.message);if(state.selected===row.id)renderDetail(row);}
}
function reload(periodic = false) {
  const pending = fetchCases(periodic);
  caseReload = pending;
  return pending.finally(() => {
    if (caseReload === pending) caseReload = null;
  });
}

function renderBulkRefresh(status) {
  const justFinished = bulkRefresh?.pending > 0 && status?.pending === 0;
  bulkRefresh = status;
  let message = "";
  if (status?.total) {
    message = [
      `전체 ${status.total}건`,
      status.pending ? `확인 대기·진행 ${status.pending}건` : "일괄 확인 완료",
      `확인 완료 ${status.checked}건`,
      status.partial ? `일부 조회 ${status.partial}건` : "",
      status.failed ? `조회 실패 ${status.failed}건` : "",
      status.skipped ? `건너뜀 ${status.skipped}건` : "",
    ].filter(Boolean).join(" · ");
  }
  if (startingBulkRefresh && !status?.pending) message = "법원 조회를 요청하는 중입니다.";
  if (bulkRefreshError && !status?.pending) message = bulkRefreshError;
  for (const control of document.querySelectorAll("[data-bulk-refresh]")) {
    control.hidden = !status;
    control.disabled = startingBulkRefresh || status?.pending > 0;
  }
  for (const output of document.querySelectorAll("[data-bulk-status]")) {
    if (output.textContent !== message) output.textContent = message;
    output.hidden = !message;
  }
  if (justFinished && activeDashboardTab === workspaceTab) void reloadWorkspace();
}

for (const control of document.querySelectorAll("[data-bulk-refresh]")) {
  control.addEventListener("click", async () => {
    startingBulkRefresh = true;
    bulkRefreshError = "";
    renderBulkRefresh(bulkRefresh);
    try {
      const result = await api("/cases/refresh-all", {}, AbortSignal.timeout(30_000));
      if (!result.total) bulkRefreshError = "다시 확인할 추적 사건이 없습니다.";
      renderBulkRefresh(result);
      await reload();
    } catch (error) {
      bulkRefreshError = error.message;
    } finally {
      startingBulkRefresh = false;
      renderBulkRefresh(bulkRefresh);
    }
  });
}

async function pollCases() {
  try {
    if (!document.hidden && !caseReload) await reload(true);
  } catch (error) {
    notice(error.message, true);
  } finally {
    setTimeout(pollCases, 10_000);
  }
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden || !state.config) return;
  void reload().catch(error => notice(error.message, true));
  if (activeDashboardTab === workspaceTab) void loadWorkspaceCalendar();
});

async function fetchCases(periodic){
  const request = ++state.request;
  const compact = state.config?.compact_cases;
  const listVisible = !compact || activeDashboardTab === dashboardTab;
  const signal = AbortSignal.timeout(30_000);
  const previous = new Map(state.cases.map(row => [row.version, row]));
  let data, logData;
  try {
    if (listVisible) {
      const params = new URLSearchParams({scope:state.scope,q:state.query,page:state.page,page_size:state.pageSize});
      if (state.exactCase) params.set("case_id",state.exactCase);
      if (compact) {
        params.set("compact","true");
        if (state.selected) params.set("detail_id",state.selected);
        const known = [...previous.keys()].filter(Boolean);
        if (known.length) params.set("known",known.join(","));
      }
      const logs = compact && lastLogId !== undefined ? "/logs?since=" + lastLogId : "/logs";
      [data,logData] = await Promise.all([api("/cases?" + params, undefined, signal),api(logs, undefined, signal)]);
    } else {
      data = await api("/poll", undefined, signal);
    }
  } catch(error) {
    if(request!==state.request)return;
    if (listVisible && state.scopeLoading) {
      state.scopeLoading=false;
      renderCases();
    }
    throw error;
  }
  if(request!==state.request)return;
  const scheduleChanged = JSON.stringify(data.refresh_schedule) !== JSON.stringify(state.config.refresh_schedule);
  if (data.refresh_schedule) state.config.refresh_schedule = data.refresh_schedule;
  renderBulkRefresh(data.bulk_refresh);
  if (listVisible) {
    const cases = data.cases.map(row => row.version && previous.get(row.version) || row);
    const changed = state.scopeLoading || state.total !== data.total || state.scopeTotal !== data.scope_total ||
      state.page !== data.page || state.pages !== data.pages || scheduleChanged ||
      cases.length !== state.cases.length || cases.some((row,i) => row !== state.cases[i]) ||
      JSON.stringify(data.metrics) !== JSON.stringify(state.metrics);
    Object.assign(state,{scopeLoading:false,scopeTotal:data.scope_total,cases,page:data.page,pages:data.pages,total:data.total,metrics:data.metrics});
    if (!periodic || changed) renderCases(periodic && !scheduleChanged);
    else if (state.selected) {
      const selected = cases.find(row => row.id === state.selected);
      if (selected) renderCaseWorkspace(selected);
    }
    if (logData.logs) {
      lastLogId = logData.logs[0]?.id ?? 0;
      $("logs").replaceChildren();
      for (const log of logData.logs) {
        const item = node("li");
        item.append(node("time",fmt(log.at)),node("span",log.message,log.level==="error"?"error":""));
        $("logs").append(item);
      }
    }
  } else {
    if (activeDashboardTab === workspaceTab && lastChangeId !== undefined && data.last_change !== lastChangeId
        && workspaceState.panel === "changes" && !workspaceState.older) void reloadWorkspace();
    lastChangeId = data.last_change;
  }
  if (data.calendar_configured !== state.calendarConfigured) {
    const google = await api("/google/status", undefined, signal).catch(() => null);
    if (request !== state.request) return;
    if (google) renderGoogle(google, data.calendar_configured);
    else setCalendarConfigured(data.calendar_configured);
  }
  if(!data.calendar_configured)notice("Google Calendar가 아직 연결되지 않았습니다. 계정을 연결하면 대기 중인 일정을 반영합니다.",true);
  else notice(refreshScheduleText(state.config?.refresh_schedule));
}
function searchCases(){clearTimeout(searchTimer);state.exactCase=null;state.query=$("case-search").value.trim();state.page=1;state.selected=null;reload().catch(error=>notice(error.message,true));}
$("clear-exact-case").addEventListener("click",searchCases);
$("search-form").addEventListener("submit",event=>{event.preventDefault();searchCases();});
$("case-search").addEventListener("input",event=>{clearTimeout(searchTimer);if(!event.isComposing)searchTimer=setTimeout(searchCases,300);});
$("case-search").addEventListener("compositionend",()=>{clearTimeout(searchTimer);searchTimer=setTimeout(searchCases,300);});
$("page-size").addEventListener("change",()=>{state.pageSize=Number($("page-size").value);state.page=1;state.selected=null;reload().catch(error=>notice(error.message,true));});
for(const [id,step] of [["previous-page",-1],["next-page",1]])$(id).addEventListener("click",()=>{state.page=Math.max(1,Math.min(state.pages,state.page+step));state.selected=null;reload().catch(error=>notice(error.message,true));});
$("case-form").addEventListener("submit",async event=>{event.preventDefault();$("add").disabled=true;try{await api("/cases",{court:$("court").value,case_number:$("case-number").value,party:$("party").value});$("case-number").value="";$("party").value="";await reload();}catch(error){notice(error.message,true);}finally{$("add").disabled=false;}});

const caseEditDialog = $("case-edit-dialog");
const caseEditForm = $("case-edit-form");
const caseEditError = $("case-edit-error");
function editCase(row) {
  editingCaseId = row.id;
  for (const key of ["court", "case_number", "party", "representative"]) {
    caseEditForm.elements.namedItem(key).value = row[key] ?? "";
  }
  caseEditForm.elements.namedItem("representative").placeholder = state.config?.lawyer_name || "기본 변호사 이름 사용";
  $("edit-court-suggestions").hidden = true;
  caseEditError.hidden = true;
  caseEditDialog.showModal();
}
$("case-edit-cancel").addEventListener("click", () => caseEditDialog.close());
caseEditDialog.addEventListener("cancel", event => {
  if ($("case-edit-save").disabled) event.preventDefault();
});
caseEditForm.addEventListener("submit", async event => {
  event.preventDefault();
  const id = editingCaseId;
  const save = $("case-edit-save");
  const cancel = $("case-edit-cancel");
  const input = Object.fromEntries(new FormData(caseEditForm));
  save.disabled = cancel.disabled = true;
  caseEditError.hidden = true;
  try {
    const result = await api(`/cases/${id}/edit`, input, AbortSignal.timeout(30_000));
    state.detailRequests.delete(id);
    state.detailErrors.delete(id);
    caseEditDialog.close();
    await reload();
    notice(result.changed ? "사건 정보를 저장했습니다. 수정한 정보로 법원 조회를 요청했습니다." : "변경된 사건 정보가 없습니다.");
  } catch (error) {
    if (caseEditDialog.open) {
      caseEditError.textContent = error.message;
      caseEditError.hidden = false;
    } else notice(error.message, true);
  } finally {
    save.disabled = cancel.disabled = false;
  }
});

function chooseRepresentativeScope(name) {
  const dialog = $("representative-scope");
  $("representative-scope-text").textContent = `${name} 변호사를 이 사건에서만 확인할까요, 전체 사건의 기본 이름으로 적용할까요?`;
  dialog.returnValue = "cancel";
  dialog.showModal();
  return new Promise(resolve => dialog.addEventListener("close", () => resolve(dialog.returnValue), {once: true}));
}

$("representative-form").addEventListener("submit", async event => {
  event.preventDefault();
  const id = state.selected;
  const nameInput = $("representative-name");
  const name = nameInput.value.trim();
  const button = event.currentTarget.querySelector("button");
  button.disabled = true;
  try {
    const scope = name ? await chooseRepresentativeScope(name) : "one";
    if (scope === "cancel") return;
    await api(`/cases/${id}/representative`, {name, apply_all: scope === "all"});
    if (scope === "all") $("default-lawyer-name").value = name;
    if (id === state.selected) {
      if (scope === "all") nameInput.value = "";
      $("representative-status").textContent = scope === "all"
        ? "기본 변호사 이름으로 저장했습니다. 사건별 대리 관계를 확인합니다."
        : "저장했습니다. 법원 명단에서 대리 관계를 확인합니다.";
    }
    await reload();
  } catch (error) {
    if (id === state.selected) $("representative-status").textContent = error.message;
  } finally {
    button.disabled = false;
  }
});
$("default-lawyer-form").addEventListener("submit", async event => {
  event.preventDefault();
  const input = $("default-lawyer-name");
  const status = $("default-lawyer-status");
  const button = event.currentTarget.querySelector("button");
  button.disabled = true;
  input.readOnly = true;
  status.textContent = "";
  try {
    const result = await api("/settings/lawyer", {name: input.value.trim()});
    input.value = result.lawyer_name;
    status.textContent = "기본 변호사 이름을 저장했습니다.";
    void reload().catch(error => notice(error.message, true));
  } catch (error) {
    status.textContent = error.message;
  } finally {
    button.disabled = false;
    input.readOnly = false;
  }
});
$("build-version").addEventListener("click", () => $("changelog").showModal());

function renderReleaseNotes(entries) {
  if (!entries?.length) return;
  const history = $("changelog-history");
  history.replaceChildren();
  for (const {version, changes} of entries) {
    const release = node("section");
    const notes = node("ul");
    for (const change of changes) notes.append(node("li", change));
    release.append(node("h3", `v${version}`), notes);
    history.append(release);
  }
}
$("reload").addEventListener("click",()=>reload().catch(error=>notice(error.message,true)));
function bindCourtSuggestions(input, suggestions) {
  input.addEventListener("input", () => {
    const query = input.value.replace(/\s/g, "");
    const matches = state.courts.filter(court => court.replace(/\s/g, "").includes(query)).slice(0, 100);
    suggestions.replaceChildren(...matches.map(court => {
      const option = node("button", court);
      option.type = "button";
      option.addEventListener("click", () => {
        input.value = court;
        suggestions.hidden = true;
      });
      return option;
    }));
    suggestions.hidden = matches.length === 0;
  });
  document.addEventListener("click", event => {
    if (!input.parentElement.contains(event.target)) suggestions.hidden = true;
  });
}
bindCourtSuggestions($("court"), $("suggestions"));
bindCourtSuggestions($("edit-court"), $("edit-court-suggestions"));
$("import").addEventListener("click",()=>$("import-file").click());
$("import-file").addEventListener("change",async()=>{try{const file=$("import-file").files[0];if(!file)return;const data=JSON.parse(await file.text());const records=Array.isArray(data.cases)?data.cases:[data];await api("/cases/import",{cases:records.map(r=>r.query||r)});await reload();}catch(error){notice(error.message,true);}finally{$("import-file").value="";}});
$("export").addEventListener("click",async()=>{try{const data=await api("/export");const url=URL.createObjectURL(new Blob([JSON.stringify(data,null,2)],{type:"application/json"}));const link=node("a");link.href=url;link.download="court-cases.json";link.click();setTimeout(()=>URL.revokeObjectURL(url),1000);}catch(error){notice(error.message,true);}});
$("logout").addEventListener("click",async()=>{try{await api("/logout",{});location.assign("/login");}catch(error){notice(error.message,true);}});
$("password-form").addEventListener("submit",async event=>{event.preventDefault();$("password-message").textContent="";if($("new-password").value!==$("confirm-password").value){$("password-message").textContent="새 비밀번호 확인이 일치하지 않습니다.";return;}$("change-password").disabled=true;try{await api("/password",{current:$("current-password").value,new:$("new-password").value});location.assign("/login?changed=1");}catch(error){$("password-message").textContent=error.message;}finally{$("change-password").disabled=false;}});
window.addEventListener("DOMContentLoaded", async () => {
  try {
    const config = await api("/bootstrap");
    state.config = config;
    workspaceTab.hidden = !config.case_workspace;
    state.csrf = config.csrf_token;
    setCalendarConfigured(config.calendar_configured);
    if (!activeDashboardTab) {
      const firstTab = config.case_workspace ? workspaceTab : dashboardTab;
      selectDashboardTab(["error", "cancelled"].includes(googleResult) ? settingsTab : firstTab);
    }
    $("diagnostics-card").hidden = !config.diagnostics_available;
    $("default-lawyer-card").hidden = typeof config.lawyer_name !== "string";
    $("default-lawyer-name").value = config.lawyer_name ?? "";
    showRefreshScheduleSettings(config.refresh_schedule);
    const version = $("build-version");
    if (config.build?.version) {
      version.textContent = `v${config.build.version}`;
      version.setAttribute("aria-label", `${version.textContent} · 최근 변경 내역 보기`);
      renderReleaseNotes(config.release_notes);
      version.hidden = false;
    }
    window.dispatchEvent(new CustomEvent("court-ready", {detail: config.google}));
    state.courts = config.courts;
    $("session-info").textContent = `이 기기의 로그인 유지 기간: ${config.session_days}일. 암호와 세션은 서버 DB에서 관리합니다.`;
    void pollCases();
    if (!state.courts.length) setTimeout(async () => {
      try { state.courts = (await api("/bootstrap")).courts; } catch {}
    }, 10_000);
  } catch (error) {
    notice(error.message, true);
  }
}, {once: true});
