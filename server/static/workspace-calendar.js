"use strict";

const calendarState = {month:"", selected:"", byDay:new Map(), request:null, dataKey:null};
const calendarDays = $("calendar-days");

function seoulToday() {
  const formatter = new Intl.DateTimeFormat("en-CA", {
    timeZone:"Asia/Seoul", year:"numeric", month:"2-digit", day:"2-digit",
  });
  const parts = Object.fromEntries(formatter.formatToParts(new Date()).map(part => [part.type, part.value]));
  return `${parts.year}-${parts.month}-${parts.day}`;
}

function calendarDateLabel(day) {
  const [year, month, date] = day.split("-").map(Number);
  return `${year}년 ${month}월 ${date}일`;
}

function showCalendarDay(day) {
  calendarState.selected = day;
  for (const cell of calendarDays.querySelectorAll("button")) {
    cell.setAttribute("aria-pressed", String(cell.dataset.day === day));
  }
  $("calendar-day-heading").textContent = calendarDateLabel(day) + " 일정";
  workspaceRows("calendar-agenda", calendarState.byDay.get(day) || [], "이 날짜에는 사건 일정이 없습니다.", entry => {
    const {case:record, hearing, deadline} = entry;
    const item = node("li");
    const heading = node("div", undefined, "workspace-item-heading");
    const time = node("time", hearing.clock || "시각 미정");
    time.dateTime = hearing.clock ? `${hearing.day}T${hearing.clock}+09:00` : hearing.day;
    heading.append(node("strong", hearing.kind), time);
    const link = caseWorkspaceLink(record, record.number);
    link.setAttribute("aria-label", workspaceCaseLabel(record) + " 사건 상세 열기");
    const metadata = node("dl", undefined, "calendar-case-meta");
    metadata.append(node("dt", "당사자명"), node("dd", record.party),
      node("dt", "법원"), node("dd", record.court));
    item.append(heading, node("span", deadline ? "제출·상소 마감" : "법원 기일", "badge calendar-type"), link, metadata);
    if (hearing.location) item.append(node("p", hearing.location, "hint"));
    return item;
  });
}

function renderWorkspaceCalendar() {
  const {month, selected, byDay} = calendarState;
  const currentFocus = calendarDays.contains(document.activeElement) ? document.activeElement.dataset.day : null;
  const [year, index] = month.split("-").map(Number);
  const weekday = new Date(Date.UTC(year, index - 1, 1)).getUTCDay();
  const length = new Date(Date.UTC(year, index, 0)).getUTCDate();
  const today = seoulToday();
  $("calendar-month").textContent = `${year}년 ${index}월`;
  $("calendar-prev").disabled = month <= "1900-01";
  $("calendar-next").disabled = month >= "9998-12";
  const cells = document.createDocumentFragment();
  for (const label of ["일", "월", "화", "수", "목", "금", "토"]) {
    cells.append(node("span", label, "calendar-weekday"));
  }
  const trailing = (7 - (weekday + length) % 7) % 7;
  for (let offset = 1 - weekday; offset <= length + trailing; offset++) {
    const date = new Date(Date.UTC(year, index - 1, offset));
    const day = date.toISOString().slice(0, 10);
    const entries = byDay.get(day) || [];
    const cell = node("button", undefined, "calendar-day");
    cell.type = "button";
    cell.dataset.day = day;
    if (offset < 1 || offset > length) cell.classList.add("calendar-outside-month");
    cell.setAttribute("aria-label", `${calendarDateLabel(day)}, 일정 ${entries.length}건`);
    if (day === today) cell.setAttribute("aria-current", "date");
    cell.append(node("span", String(date.getUTCDate()), "calendar-date"));
    if (entries.length) {
      cell.append(node("span", String(entries.length), "calendar-count"));
      const previews = node("span", undefined, "calendar-previews");
      previews.setAttribute("aria-hidden", "true");
      for (const {case:record, hearing, deadline} of entries) {
        const preview = node("span", undefined, deadline ? "calendar-preview deadline" : "calendar-preview");
        const schedule = [hearing.clock, hearing.kind].filter(Boolean).join(" ");
        preview.title = [schedule, record.party, record.court].join("\n");
        preview.append(node("span", schedule, "calendar-preview-schedule"),
          node("span", record.party, "calendar-preview-party"),
          node("span", record.court, "calendar-preview-court"));
        previews.append(preview);
      }
      cell.append(previews);
    }
    cells.append(cell);
  }
  calendarDays.replaceChildren(cells);
  showCalendarDay(selected);
  if (currentFocus) calendarDays.querySelector(`[data-day="${currentFocus}"]`)?.focus({preventScroll:true});
}

async function loadWorkspaceCalendar(day) {
  if (!state.config?.workspace_calendar) return;
  const card = $("workspace-calendar");
  card.hidden = false;
  const target = day || calendarState.selected || seoulToday();
  const month = day || !calendarState.month ? target.slice(0, 7) : calendarState.month;
  if (month !== calendarState.month) {
    Object.assign(calendarState, {month, selected:target, byDay:new Map(), dataKey:null});
    renderWorkspaceCalendar();
  } else if (day) {
    showCalendarDay(target);
  }
  calendarState.request?.abort();
  const request = new AbortController();
  calendarState.request = request;
  const status = $("calendar-status");
  if (calendarState.dataKey === null) status.textContent = "일정을 불러오는 중입니다.";
  try {
    const signal = AbortSignal.any([request.signal, AbortSignal.timeout(15_000)]);
    const data = await api("/workspace/calendar?" + new URLSearchParams({month, full_weeks:"true"}), undefined, signal);
    if (calendarState.request !== request) return;
    const key = JSON.stringify(data.items);
    if (key !== calendarState.dataKey) {
      const byDay = new Map();
      for (const entry of data.items) {
        const day = entry.hearing.day;
        if (!byDay.has(day)) byDay.set(day, []);
        byDay.get(day).push(entry);
      }
      Object.assign(calendarState, {byDay, dataKey:key});
      renderWorkspaceCalendar();
    }
    status.textContent = "";
  } catch (error) {
    if (calendarState.request === request) status.textContent = error.message;
  } finally {
    if (calendarState.request === request) calendarState.request = null;
  }
}

function changeCalendarMonth(delta) {
  const [year, month] = calendarState.month.split("-").map(Number);
  const target = new Date(Date.UTC(year, month - 1 + delta, 1)).toISOString().slice(0, 10);
  const today = seoulToday();
  void loadWorkspaceCalendar(today.startsWith(target.slice(0, 7)) ? today : target);
}

calendarDays.addEventListener("click", event => {
  const day = event.target.closest("button")?.dataset.day;
  if (day) showCalendarDay(day);
});
$("calendar-prev").addEventListener("click", () => changeCalendarMonth(-1));
$("calendar-next").addEventListener("click", () => changeCalendarMonth(1));
$("calendar-today").addEventListener("click", () => void loadWorkspaceCalendar(seoulToday()));
setInterval(() => {
  if (activeDashboardTab === workspaceTab && !document.hidden && !calendarState.request) {
    void loadWorkspaceCalendar();
  }
}, 60_000);
