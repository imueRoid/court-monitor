(() => {
  const card = document.getElementById("telegram-card");
  const guide = document.getElementById("telegram-guide");
  const toggle = document.getElementById("telegram-guide-toggle");
  const status = document.getElementById("telegram-status");
  const message = document.getElementById("telegram-message");
  const form = document.getElementById("telegram-form");
  const token = document.getElementById("telegram-token");
  const config = document.getElementById("telegram-config");
  const pending = document.getElementById("telegram-pending");
  const link = document.getElementById("telegram-bot-link");
  const linked = document.getElementById("telegram-linked");
  const start = document.getElementById("telegram-start");
  const confirm = document.getElementById("telegram-confirm");
  const test = document.getElementById("telegram-test");
  const disconnect = document.getElementById("telegram-disconnect");
  const buttons = [start, confirm, test, disconnect];
  let busy = false;

  toggle.addEventListener("click", () => {
    guide.hidden = !guide.hidden;
    toggle.setAttribute("aria-expanded", String(!guide.hidden));
  });

  function report(text, failed = false) {
    message.textContent = text;
    message.hidden = !text;
    message.className = failed ? "error" : "hint";
  }

  function showPending(pairing) {
    pending.hidden = !pairing;
    if (pairing) link.href = pairing.url;
    else link.removeAttribute("href");
  }

  async function loadStatus() {
    const settings = await api("/telegram");
    linked.hidden = !settings.bot;
    status.textContent = settings.bot ? `연결됨 · @${settings.bot}` : "연결된 봇이 없습니다.";
    if (settings.paused) status.textContent += " · 전송 중지";
    else if (settings.last_error) status.textContent += " · 재시도 대기";
    showPending(settings.pending);
    if (settings.last_error) report(settings.last_error, true);
  }

  async function action(work) {
    if (busy) return;
    busy = true;
    buttons.forEach(button => { button.disabled = true; });
    report("");
    try {
      await work();
    } catch (error) {
      report(error.message, true);
    } finally {
      busy = false;
      buttons.forEach(button => { button.disabled = false; });
    }
  }

  form.addEventListener("submit", event => {
    event.preventDefault();
    action(async () => {
      const pairing = await api("/telegram/start", {token: token.value.trim()});
      form.reset();
      showPending(pairing);
      report("텔레그램에서 봇을 열고 시작을 누른 뒤 연결 확인을 눌러 주세요.");
      link.focus();
    });
  });

  confirm.addEventListener("click", () => action(async () => {
    await api("/telegram/confirm", {});
    config.open = false;
    await loadStatus();
    report("연결 알림을 텔레그램으로 보냈습니다.");
    test.focus();
  }));

  test.addEventListener("click", () => action(async () => {
    await api("/telegram/test", {});
    await loadStatus();
    report("테스트 알림을 텔레그램으로 보냈습니다.");
  }));

  disconnect.addEventListener("click", () => action(async () => {
    await api("/telegram/disconnect", {});
    form.reset();
    await loadStatus();
    report("텔레그램 연결을 해제했습니다.");
    config.querySelector("summary").focus();
  }));

  function refresh() {
    if (state.csrf && !busy && !card.closest("[hidden]")) {
      action(loadStatus);
    }
  }

  window.addEventListener("court-ready", refresh);
  const panel = document.getElementById("settings-panel");
  new MutationObserver(refresh).observe(panel, {attributes: true, attributeFilter: ["hidden"]});
})();
