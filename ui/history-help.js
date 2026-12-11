import { t, icon, escape, snackbar, failure } from "./app.js";

export const historyHelpButton = () => `<button class="icon-button" type="button" data-history-help aria-label="${escape(t("readHelp"))}">${icon("help")}</button>`;

export function renderHistoryGuide({ showSummary = true, showAndroid = true, showAutomatic = true, showPrepareTitle = true } = {}) {
  const text = key => escape(t(key));
  return `<div class="game-import-guide">
    ${showSummary ? `<p>${text("readHelpSummary")}</p>` : ""}
    ${showAutomatic ? `<section>
      ${showPrepareTitle ? `<h3>${text("readHelpPrepareTitle")}</h3>` : ""}
      <ol><li>${text("readHelpStep1")}</li><li>${text("readHelpStep2")}</li><li>${text("readHelpStep3")}</li></ol>
    </section>` : ""}
    ${showAndroid ? `<section>
      <h3>${text("readHelpAndroidTitle")}</h3>
      <p>${text("readHelpAndroid")}</p>
      <ol>
        <li>${text("readHelpCopyStep1")}<code dir="ltr">Android/data/com.bilibili.sirius.official/files/DeviceLogs</code></li>
        <li>${text("readHelpCopyStep2")}</li>
        <li>${text("readHelpCopyStep3")}</li>
      </ol>
    </section>` : ""}
    <section><h3>${text("readHelpAppleTitle")}</h3><p>${text("readHelpApple")}</p></section>
    <section><h3>${text("readHelpRetryTitle")}</h3><p>${text("readHelpCredentials")}</p><p>${text("readHelpOther")}</p></section>
    <p class="muted">${text("readHelpPrivacy")}</p>
    <p class="muted">${text("readHelpCredit")}</p>
  </div>`;
}

export function showHistoryHelp() {
  if (document.querySelector("[data-history-help-dialog]")) return;
  const previous = document.activeElement;
  const dialog = document.createElement("dialog");
  dialog.dataset.historyHelpDialog = "";
  dialog.setAttribute("aria-labelledby", "history-help-title");
  dialog.innerHTML = `<h2 id="history-help-title">${escape(t("readHelpTitle"))}</h2>
    <div class="dialog__body">${renderHistoryGuide()}</div>
    <div class="dialog__actions"><button class="button button--text" type="button">${escape(t("close"))}</button></div>`;
  dialog.querySelector("button").addEventListener("click", () => dialog.close());
  dialog.addEventListener("close", () => { dialog.remove(); if (previous?.isConnected) previous.focus(); }, { once: true });
  document.body.append(dialog);
  dialog.showModal();
}

let installed = false;
export function installHistoryHelp() {
  if (installed) return;
  installed = true;
  document.addEventListener("click", event => { if (event.target.closest("[data-history-help]")) showHistoryHelp(); });
}

export function showReadingFailure(error) {
  const code = String(error?.message ?? error ?? "");
  const action = /history_|game_log_|no_session/.test(code) ? { label: t("readHelp"), run: showHistoryHelp } : undefined;
  snackbar(failure(error), { action });
}
