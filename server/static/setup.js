"use strict";
document.getElementById("setup-form").addEventListener("submit", async event => {
  event.preventDefault();
  const message = document.getElementById("setup-message");
  const lawyerName = document.getElementById("lawyer-name").value.trim();
  const password = document.getElementById("password").value;
  message.textContent = "";
  if (password !== document.getElementById("confirm").value) {
    message.textContent = "비밀번호 확인이 일치하지 않습니다.";
    return;
  }
  const button = document.getElementById("setup-button");
  button.disabled = true;
  try {
    const response = await fetch("/api/setup", {
      method: "POST", credentials: "same-origin", headers: {"Content-Type": "application/json"},
      body: JSON.stringify({password, lawyer_name: lawyerName}),
    });
    const data = await response.json();
    if (!response.ok) throw new Error(typeof data.detail === "string" ? data.detail : "처음 설정을 완료하지 못했습니다.");
    location.assign("/");
  } catch (error) {
    message.textContent = error.message;
  } finally {
    button.disabled = false;
  }
});
