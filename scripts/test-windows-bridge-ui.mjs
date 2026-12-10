import assert from "node:assert/strict";
import { mkdirSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import ts from "typescript";
import { createRemoteFixturePage } from "./fixtures/remote-ui-browser.mjs";

const require = createRequire(process.env.PROXYENV_LAYOUT_PLAYWRIGHT || import.meta.url);
const { chromium } = require("playwright");
const screenshots = resolve(process.env.ROUTESPAN_M34_SCREENSHOTS || "artifacts/v0.3.0/M3.4/screenshots");
mkdirSync(screenshots, { recursive: true });
const browser = await chromium.launch({
  headless: true,
  args: ["--no-proxy-server"],
  ...(process.env.PROXYENV_LAYOUT_BROWSER ? { executablePath: process.env.PROXYENV_LAYOUT_BROWSER } : {}),
});

try {
  const page = await createRemoteFixturePage(browser, { viewport: { width: 880, height: 720 }, reducedMotion: "reduce" });
  await page.addInitScript(() => {
    window.isTauri = true;
    window.pendingPlatformProbes = [];
    window.cancelledProbeTargets = [];
    window.probeLoginCalls = [];
    window.unexpectedBridgeCalls = [];
    window.copiedCommands = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText: async (value) => window.copiedCommands.push(value) },
    });
    window.fixtureCc = { state: "notDetected", localPort: 15721, service: "notRunning", revision: 1 };
    window.fixtureSummary = {
      status: "disconnected", target: null, proxy: null, cc: null, proxyStatus: null, ccStatus: null,
      activeProxyRevision: null, environment: "", codexConfigured: false, claudeConfigured: false,
      error: null, sshAuth: { mode: "nonInteractive", method: "unknown", authenticated: false, passwordStored: false },
    };
    window.__TAURI_INTERNALS__ = {
      invoke: async (command, args) => {
        if (command === "remote_bridge_summary") return structuredClone(window.fixtureSummary);
        if (command === "remote_bridge_detect_cc") return structuredClone(window.fixtureCc);
        if (command === "remote_bridge_clear_session_credential") return undefined;
        if (command === "save_app_settings") return args?.settings;
        if (command.startsWith("remote_bridge_") || command.startsWith("ssh_auth_")) {
          window.unexpectedBridgeCalls.push(command);
        }
        return undefined;
      },
    };
  });
  await page.goto(`${process.env.PROXYENV_LAYOUT_URL || "http://127.0.0.1:1434"}/?impeccable-review=remote`, { waitUntil: "domcontentloaded" });
  const platform = page.locator(".remote-platform-status");
  const candidate = page.getByRole("radio").filter({ hasText: "gpu-server" });
  const connect = page.locator(".remote-connect-action");

  // Disconnected setup view must NOT render the pre-connect "目标平台 未知" probe UI or buttons.
  assert.equal(await platform.count(), 0);
  assert.equal(await page.getByRole("button", { name: "检查平台", exact: true }).count(), 0);
  assert.equal(await page.getByRole("button", { name: "登录 SSH 并检查平台" }).count(), 0);
  assert.ok(await connect.isEnabled());

  await candidate.click();
  assert.equal(await platform.count(), 0);
  assert.equal(await page.evaluate(() => window.pendingPlatformProbes.length), 0);
  assert.ok(await connect.isEnabled());

  // When backend summary reports a Windows target, Windows bridge status & gates render read-only without any probe button.
  const setWindows = async (transport, terminal, ai, status = "connected") => page.evaluate(({ transport, terminal, ai, status }) => {
    Object.assign(window.fixtureSummary, {
      status,
      targetPlatform: "windows",
      target: { id: "vscode|preview|gpu-server", displayName: "gpu-server" },
      windowsBridge: { transport, terminal, ai },
    });
  }, { transport, terminal, ai, status });
  await setWindows("unavailable", "unavailable", "unavailable", "disconnected");
  await platform.locator("strong").getByText("Windows", { exact: true }).waitFor();
  assert.equal(await platform.getByRole("button", { name: "检查平台" }).count(), 0);
  assert.equal(await platform.getByRole("button", { name: "登录 SSH 并检查平台" }).count(), 0);
  assert.ok(await connect.isDisabled());
  assert.equal(await page.locator(".remote-current-state.unavailable").innerText(), "当前不可用");
  assert.equal(await page.locator(".remote-setup-panel .switch-input").count(), 0);
  assert.match(await platform.innerText(), /实机验收/);
  const aiStatus = platform.locator(".remote-platform-ai");
  await aiStatus.getByText("此目标暂不可接入", { exact: true }).waitFor();
  await aiStatus.getByText("本机服务未运行", { exact: true }).waitFor();
  const setCc = (state, service, revision) => page.evaluate(({ state, service, revision }) => {
    Object.assign(window.fixtureCc, { state, service, revision });
  }, { state, service, revision });
  for (const [state, service, status] of [
    ["notDetected", "notListening", "路由服务未监听"],
    ["listeningUnknown", "uncertain", "本机服务待确认"],
    ["listeningUnknown", "unavailable", "本机服务不可用"],
  ]) {
    await setCc(state, service, 1);
    await aiStatus.getByText(status, { exact: true }).waitFor();
  }
  await setCc("confirmed", "recognized", 2);
  await aiStatus.getByText("本机服务已识别", { exact: true }).waitFor();
  assert.ok(await connect.isDisabled());
  await page.screenshot({ path: resolve(screenshots, "windows-blocked-light.png") });

  await setWindows("awaitingAuthorization", "awaitingEnvironment", "awaitingAuthorization");
  await aiStatus.getByText("等待授权", { exact: true }).waitFor();
  await platform.getByText("等待代理环境", { exact: true }).waitFor();
  assert.equal(await page.locator(".bridge-launch-bar").count(), 0);
  assert.ok(await connect.isDisabled());
  await page.setViewportSize({ width: 560, height: 620 });
  await page.evaluate(() => { document.documentElement.dataset.theme = "dark"; });
  await platform.scrollIntoViewIfNeeded();
  assert.ok(await platform.evaluate(element => element.scrollWidth <= element.clientWidth + 1));
  await page.screenshot({ path: resolve(screenshots, "windows-awaiting-dark.png") });

  await setWindows("preparing", "prepared", "preparing");
  await platform.getByText("代理环境已准备", { exact: true }).waitFor();
  await aiStatus.getByText("正在准备 AI 环境", { exact: true }).waitFor();
  for (const [state, label] of [
    ["notEnabled", "未启用"],
    ["prepared", "会话已准备"],
    ["configurationConflict", "配置冲突"],
    ["invalidated", "会话已失效"],
    ["closed", "会话已关闭"],
  ]) {
    await setWindows("preparing", "prepared", state);
    await aiStatus.getByText(label, { exact: true }).waitFor();
    assert.equal(await page.locator(".bridge-launch-bar").count(), 0);
    assert.ok(await connect.isDisabled());
  }
  assert.equal(await page.locator(".remote-target-name .check-status").count(), 0);
  await setWindows("cleanupIncomplete", "closed", "cleanupIncomplete");
  await aiStatus.getByText("清理尚未完成", { exact: true }).waitFor();
  await setWindows("cleanupIncomplete", "closed", "cleanupFailed");
  await aiStatus.getByText(/Relay 清理失败/).waitFor();
  await page.screenshot({ path: resolve(screenshots, "windows-cleanup-dark.png") });
  assert.deepEqual(await page.evaluate(() => window.unexpectedBridgeCalls), []);

  await page.evaluate(() => {
    Object.assign(window.fixtureSummary, {
      status: "disconnected", targetPlatform: null, target: null, windowsBridge: null,
    });
  });
  await page.getByRole("radio").filter({ hasText: "aliyun-dev" }).click();
  assert.equal(await platform.count(), 0);
  assert.ok(await connect.isEnabled());
  assert.deepEqual(await page.evaluate(() => window.unexpectedBridgeCalls), []);

  const localeSource = readFileSync(new URL("../src/shared/i18n/remote-bridge.ts", import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(localeSource, {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  });
  const { remoteBridgeMessages } = await import(`data:text/javascript;base64,${Buffer.from(outputText).toString("base64")}`);
  const localizedPlatformCopy = Object.fromEntries(Object.entries(remoteBridgeMessages).map(([locale, copy]) => [
    locale, [copy.rbTargetPlatform, copy.rbWindowsBridgeUnavailable, copy.rbPlatformCleanupIncomplete,
      copy.rbAiCapability, copy.rbAiConfigConflict, copy.rbCcServiceRecognized],
  ]));
  assert.deepEqual(Object.keys(localizedPlatformCopy).sort(), ["en", "ja", "ko", "zh-CN"]);
  for (const copy of Object.values(localizedPlatformCopy)) {
    assert.ok(copy.every(message => typeof message === "string" && message.trim() !== ""));
  }
  for (const index of [0, 1, 2, 3, 4, 5]) {
    assert.equal(new Set(Object.values(localizedPlatformCopy).map(copy => copy[index])).size, 4);
  }

  const helperSource = readFileSync(new URL("../src/features/remote-bridge/windows-connection-help.ts", import.meta.url), "utf8");
  const helperCompiled = ts.transpileModule(helperSource, {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  }).outputText;
  const { WINDOWS_CONNECTION_QUERY_COMMAND } = await import(
    `data:text/javascript;base64,${Buffer.from(helperCompiled).toString("base64")}`
  );

  const setupSource = readFileSync(new URL("../src/features/remote-bridge/windows-ssh-setup.ts", import.meta.url), "utf8");
  const setupCompiled = ts.transpileModule(setupSource, {
    compilerOptions: { module: ts.ModuleKind.ESNext },
  }).outputText;
  const {
    WINDOWS_SSH_INSTALL_SERVER_COMMAND,
    WINDOWS_SSH_CHECK_FIREWALL_COMMAND,
    WINDOWS_SSH_MANUAL_VERIFY_COMMAND,
  } = await import(`data:text/javascript;base64,${Buffer.from(setupCompiled).toString("base64")}`);

  await page.setViewportSize({ width: 880, height: 720 });
  await page.evaluate(() => { document.documentElement.dataset.theme = "light"; });

  const addDialog = page.locator("dialog.remote-connection-dialog");
  const helpDialog = page.locator("dialog.remote-win-conn-help-dialog");
  await page.getByRole("button", { name: "添加 SSH 连接" }).click();
  assert.equal(await addDialog.evaluate(el => el.open), true);

  const helpTrigger = addDialog.locator(".remote-connection-help-trigger");
  assert.equal((await helpTrigger.innerText()).trim(), "如何获取连接信息？");
  const triggerBox = await helpTrigger.boundingBox();
  const destinationBox = await addDialog.locator("#remote-connection-destination").boundingBox();
  assert.ok(triggerBox && destinationBox && triggerBox.y < destinationBox.y, "help trigger must appear above the destination input");
  await helpTrigger.click();
  assert.equal(await helpDialog.evaluate(el => el.open), true);
  assert.equal(await addDialog.evaluate(el => el.open), true);

  const helpText = await helpDialog.innerText();
  assert.match(helpText, /无需管理员权限/);
  assert.match(helpText, /多个网卡.*不要盲目选第一个.*有本地地址不代表一定能连通/);
  assert.match(helpText, /微软账户.*LocalUsername.*SSH 密钥/);
  assert.match(helpText, /Windows Hello PIN.*无法作为 SSH 密码/);
  assert.match(helpText, /账号密码登录.*密码弹窗/);
  assert.match(helpText, /无密码账号.*不支持空密码登录/);
  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-desktop-light.png") });

  const copyBtn = helpDialog.locator(".win-conn-help-copy");
  await copyBtn.click();
  await copyBtn.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_CONNECTION_QUERY_COMMAND);

  // Admin OpenSSH setup & client manual verification accordions start collapsed (highlighting standard query first).
  const adminAccordion = helpDialog.locator('details[data-accordion="admin-setup"]');
  const clientAccordion = helpDialog.locator('details[data-accordion="client-verify"]');
  assert.equal(await adminAccordion.evaluate(el => el.open), false);
  assert.equal(await clientAccordion.evaluate(el => el.open), false);

  // Expand admin setup accordion and verify independent per-card copy for install & firewall commands.
  await adminAccordion.locator("summary").click();
  assert.equal(await adminAccordion.evaluate(el => el.open), true);
  assert.equal(await adminAccordion.locator("[data-command-card]").count(), 5);
  const installCopy = helpDialog.locator('button[data-command-id="installServer"]');
  await installCopy.click();
  await installCopy.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_SSH_INSTALL_SERVER_COMMAND);
  const fwCopy = helpDialog.locator('button[data-command-id="checkFirewall"]');
  await fwCopy.click();
  await fwCopy.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_SSH_CHECK_FIREWALL_COMMAND);

  // Expand client manual verification accordion and verify copy.
  await clientAccordion.locator("summary").click();
  assert.equal(await clientAccordion.evaluate(el => el.open), true);
  const verifyCopy = helpDialog.locator('button[data-command-id="manualVerify"]');
  await verifyCopy.click();
  await verifyCopy.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_SSH_MANUAL_VERIFY_COMMAND);

  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-expanded-light.png") });

  // Top-right X close button is immediately visible without scrolling and resets accordions/copy state on reopen.
  const closeIconBtn = helpDialog.locator(".win-conn-help-close-icon");
  assert.equal(await closeIconBtn.isVisible(), true);
  await closeIconBtn.click();
  assert.equal(await helpDialog.evaluate(el => el.open), false);
  assert.equal(await addDialog.evaluate(el => el.open), true);

  // Reopen and verify Escape closes only the stacked help dialog and preserves the underlying connection dialog.
  await helpTrigger.click();
  assert.equal(await helpDialog.evaluate(el => el.open), true);
  assert.equal(await adminAccordion.evaluate(el => el.open), false);
  assert.equal(await copyBtn.innerText(), "复制查询命令");
  await page.keyboard.press("Escape");
  assert.equal(await helpDialog.evaluate(el => el.open), false);
  assert.equal(await addDialog.evaluate(el => el.open), true);

  // Narrow viewport + light/dark theme layout verification on the stacked help dialog.
  await page.setViewportSize({ width: 420, height: 640 });
  await helpTrigger.click();
  assert.equal(await helpDialog.evaluate(el => el.open), true);
  assert.ok(await helpDialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-narrow-light.png") });
  const lightThemeCheck = await helpDialog.evaluate(el => ({
    dialogBg: getComputedStyle(el).backgroundColor,
    codeBg: getComputedStyle(el.querySelector(".win-cmd-code")).backgroundColor,
  }));
  await page.evaluate(() => {
    document.documentElement.dataset.theme = "dark";
    void document.documentElement.offsetHeight;
  });
  await page.waitForFunction(
    ({ lightDialogBg, lightCodeBg }) => {
      const dialog = document.querySelector("dialog.remote-win-conn-help-dialog");
      const code = dialog?.querySelector(".win-cmd-code");
      if (!dialog || !code) return false;
      return getComputedStyle(dialog).backgroundColor !== lightDialogBg
        && getComputedStyle(code).backgroundColor !== lightCodeBg;
    },
    { lightDialogBg: lightThemeCheck.dialogBg, lightCodeBg: lightThemeCheck.codeBg },
  );
  const darkThemeCheck = await helpDialog.evaluate(el => {
    const dialogStyle = getComputedStyle(el);
    const codeEl = el.querySelector(".win-cmd-code");
    const codeStyle = codeEl ? getComputedStyle(codeEl) : null;
    return {
      legacyBlue: dialogStyle.getPropertyValue("--g-blue").trim(),
      legacyCodeBg: dialogStyle.getPropertyValue("--g-code-bg").trim(),
      dialogBg: dialogStyle.backgroundColor,
      codeBg: codeStyle?.backgroundColor ?? "",
    };
  });
  assert.equal(darkThemeCheck.legacyBlue, "");
  assert.equal(darkThemeCheck.legacyCodeBg, "");
  assert.notEqual(darkThemeCheck.dialogBg, lightThemeCheck.dialogBg);
  assert.notEqual(darkThemeCheck.codeBg, lightThemeCheck.codeBg);
  assert.ok(await helpDialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-narrow-dark.png") });
  await helpDialog.getByRole("button", { name: "关闭", exact: true }).click();
  assert.equal(await helpDialog.evaluate(el => el.open), false);
  assert.equal(await addDialog.evaluate(el => el.open), true);

  // Existing local account and Active Directory domain account address validation in the live form.
  await page.setViewportSize({ width: 880, height: 720 });
  await page.evaluate(() => { document.documentElement.dataset.theme = "light"; });
  const nameInput = addDialog.locator('input[type="text"]').nth(0);
  const destInput = addDialog.locator('input[type="text"]').nth(1);
  await nameInput.fill("Win Office PC");
  for (const validAddr of ["alice@192.168.1.24", "CONTOSO\\alice@192.168.10.50"]) {
    await destInput.fill(validAddr);
    await destInput.blur();
    assert.equal(await destInput.getAttribute("aria-invalid"), "false", validAddr);
    assert.equal(await addDialog.locator("#remote-destination-error").count(), 0, validAddr);
  }
  for (const invalidAddr of ["alice@outlook.com@192.168.1.24", "192.168.1.24:22", "CONTOSO\\TEAM\\alice@192.168.10.50"]) {
    await destInput.fill(invalidAddr);
    await destInput.blur();
    assert.equal(await destInput.getAttribute("aria-invalid"), "true", invalidAddr);
    await addDialog.locator("#remote-destination-error").waitFor({ state: "attached" });
  }
  await addDialog.getByRole("button", { name: "取消", exact: true }).click();
  assert.equal(await addDialog.evaluate(el => el.open), false);

  // Four-locale live UI switching (en, ja, ko, zh-CN) for the Windows connection info assistant.
  for (const locale of ["en", "ja", "ko", "zh-CN"]) {
    const copy = remoteBridgeMessages[locale];
    await page.keyboard.press("Control+,");
    await page.locator("#language").selectOption(locale);
    await page.keyboard.press("Escape");
    await page.getByRole("button", { name: copy.rbAddConnection }).click();
    assert.equal((await addDialog.locator(".remote-connection-help-trigger").innerText()).trim(), copy.rbWinConnHelpTrigger);
    await addDialog.locator(".remote-connection-help-trigger").click();
    assert.equal(await helpDialog.evaluate(el => el.open), true);
    const localizedText = await helpDialog.innerText();
    assert.ok(localizedText.includes(copy.rbWinConnHelpTitle), `${locale} title`);
    assert.ok(localizedText.includes(copy.rbWinConnHelpAuthPin), `${locale} PIN guidance`);
    assert.ok(localizedText.includes(copy.rbWinConnHelpAuthMsa), `${locale} MSA guidance`);
    await helpDialog.getByRole("button", { name: copy.rbClose, exact: true }).click();
    await addDialog.getByRole("button", { name: copy.rbCancel, exact: true }).click();
  }

  // Linux target connection behavior remains completely unchanged without pre-connect unknown-platform probe clutter.
  assert.equal(await platform.count(), 0);
  assert.ok(await connect.isEnabled());
  assert.deepEqual(await page.evaluate(() => window.unexpectedBridgeCalls), []);

  console.log("Windows and Linux platform IPC, local CC Switch readiness, independent AI/terminal states, connection info assistant, domain accounts, narrow viewport, production gates and four locales passed.");
} finally {
  await browser.close();
}
