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
        if (command === "remote_bridge_disconnect_preview" || command === "remote_bridge_restore_retained_preview") {
          window.previewCallCount = (window.previewCallCount ?? 0) + 1;
          if (window.fixtureFailPreview) {
            throw "restorePreviewStale";
          }
          const modeObj = args?.mode ?? { mode: "partialRestore", retainResourceIds: [] };
          const useDefaultRetain = !!args?.useDefaultRetain;
          const retain = new Set(modeObj.mode === "partialRestore" ? (modeObj.retainResourceIds ?? []) : []);
          const scenario = window.fixtureRestoreScenario ?? "windows";

          if (scenario === "empty") {
            return {
              planId: `plan-empty-${modeObj.mode}`,
              deviceId: "openssh|demo|routespan-linux-01",
              targetDisplayName: "routespan-linux-01",
              targetAddress: null,
              platform: "linux",
              generation: 8,
              journalRevision: 1,
              changeSetDigest: `sha256-empty-${modeObj.mode}`,
              mode: modeObj.mode,
              observedAt: 1700000000,
              expiresAt: 1700000120,
              isLiveSession: true,
              targetReachable: true,
              dataPlaneCutoffAlways: true,
              items: [],
              conflicts: [],
              risks: [],
              canExecute: true,
            };
          }

          if (scenario === "linux" || scenario === "linuxUnknown") {
            const isUnknown = scenario === "linuxUnknown";
            const linuxBase = [
              {
                resourceId: "ai-config:claude", kind: "aiToolConfig", scope: "claude:~/.claude/settings.json",
                ownership: "managedBySession", privilege: "user", state: "applied",
                autoRestorable: true, retainable: true, defaultRetain: false, dependencies: [],
                nonRestorableReason: isUnknown ? "readVerificationFailed" : null,
                original: { kind: "configState", state: "original" },
                written: { kind: "configState", state: "managedRoute" },
                current: isUnknown
                  ? { kind: "unknown", reason: "readFailed" }
                  : { kind: "configState", state: "managedRoute" },
                observationStatus: isUnknown ? "readFailed" : "liveVerified",
                compareState: isUnknown ? "unverified" : "matchesWritten",
                executionClass: "remoteUser",
              },
              {
                resourceId: "ai-config:codex", kind: "aiToolConfig", scope: "codex:~/.codex/config.toml",
                ownership: "managedBySession", privilege: "user", state: "applied",
                autoRestorable: true, retainable: true, defaultRetain: false, dependencies: [],
                original: { kind: "configState", state: "original" },
                written: { kind: "configState", state: "managedRoute" },
                current: { kind: "configState", state: "managedRoute" },
                observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "remoteUser",
              },
              {
                resourceId: "skill:review-helper", kind: "projectedSkill", scope: "claude:review-helper",
                ownership: "managedBySession", privilege: "user", state: "applied",
                autoRestorable: true, retainable: true, defaultRetain: true, dependencies: [],
                original: { kind: "absent" },
                written: { kind: "managedFiles", count: 3, state: "managedRoute" },
                current: { kind: "managedFiles", count: 3, state: "managedRoute" },
                observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "remoteUser",
              },
              {
                resourceId: "auth-key:linux", kind: "dedicatedAuthorizedKey", scope: "~/.ssh/authorized_keys:ab12",
                ownership: "managedBySession", privilege: "user", state: "applied",
                autoRestorable: true, retainable: true, defaultRetain: false, dependencies: [],
                original: { kind: "absent" },
                written: { kind: "managedKey", present: true, fingerprintHint: "" },
                current: { kind: "managedKey", present: true, fingerprintHint: "" },
                observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "remoteUser",
              },
            ];
            if (useDefaultRetain && modeObj.mode === "partialRestore" && retain.size === 0) {
              for (const item of linuxBase) {
                if (item.defaultRetain && item.retainable) retain.add(item.resourceId);
              }
            }
            const items = linuxBase.map(item => {
              const selectedAction = modeObj.mode === "retainConfiguration" ? "retain"
                : modeObj.mode === "partialRestore" && retain.has(item.resourceId) ? "retain"
                : "restore";
              const executableStatus = selectedAction === "retain" ? "willRetain"
                : item.compareState === "unverified" ? "needsReadVerification"
                : "willRestore";
              const desired = selectedAction === "retain"
                ? (item.compareState === "unverified" ? item.written : item.current)
                : item.original;
              return { ...item, selectedAction, executableStatus, desired };
            });
            return {
              planId: `plan-linux-${scenario}-${modeObj.mode}-${retain.size}`,
              deviceId: "openssh|demo|routespan-linux-01",
              targetDisplayName: "routespan-linux-01",
              targetAddress: null,
              platform: "linux",
              generation: 8,
              journalRevision: 2,
              changeSetDigest: `sha256-linux-${scenario}-${modeObj.mode}-${[...retain].sort().join(",")}`,
              mode: modeObj.mode,
              observedAt: 1700000000,
              expiresAt: 1700000120,
              isLiveSession: true,
              targetReachable: true,
              dataPlaneCutoffAlways: true,
              items,
              conflicts: [],
              risks: [],
              canExecute: true,
            };
          }

          const baseItems = [
            {
              resourceId: "res-openssh", kind: "openSshServerInstall", scope: "OpenSSH.Server~~~~0.0.1.0",
              ownership: "managedBySession", privilege: "elevatedAdmin", state: "applied",
              autoRestorable: true, retainable: true, defaultRetain: true, dependencies: [],
              original: { kind: "packageState", state: "notInstalled" },
              written: { kind: "packageState", state: "installed" },
              current: { kind: "packageState", state: "installed" },
              observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "targetOneShot",
            },
            {
              resourceId: "res-sshd", kind: "sshdServiceState", scope: "sshd",
              ownership: "managedBySession", privilege: "elevatedAdmin", state: "applied",
              autoRestorable: true, retainable: true, defaultRetain: false, dependencies: ["res-openssh"],
              original: { kind: "serviceState", state: "stopped" },
              written: { kind: "serviceState", state: "running" },
              current: { kind: "serviceState", state: "running" },
              observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "targetOneShot",
            },
            {
              resourceId: "res-fw", kind: "firewallRule", scope: "RouteSpan-OpenSSH-In-Public-22-192-0-2-42",
              ownership: "managedBySession", privilege: "elevatedAdmin", state: "applied",
              autoRestorable: true, retainable: true, defaultRetain: false, dependencies: ["res-sshd"],
              original: { kind: "absent" },
              written: { kind: "managedRule", present: true, port: 22, profile: "public" },
              current: { kind: "managedRule", present: true, port: 22, profile: "public" },
              observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "targetOneShot",
            },
            {
              resourceId: "res-net", kind: "networkProfileCategory", scope: "Wi-Fi",
              ownership: "managedBySession", privilege: "elevatedAdmin", state: "applied",
              autoRestorable: true, retainable: true, defaultRetain: false, dependencies: [],
              original: { kind: "networkCategory", category: "public" },
              written: { kind: "networkCategory", category: "private" },
              current: { kind: "networkCategory", category: "private" },
              observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "targetOneShot",
            },
            {
              resourceId: "res-kh", kind: "knownHostsEntry", scope: "known_hosts:9a12b4c8d0e1",
              ownership: "managedBySession", privilege: "user", state: "applied",
              autoRestorable: true, retainable: true, defaultRetain: false, dependencies: [],
              original: { kind: "absent" },
              written: { kind: "managedKey", present: true, fingerprintHint: "9a12b4c8d0e1" },
              current: { kind: "managedKey", present: true, fingerprintHint: "9a12b4c8d0e1" },
              observationStatus: "liveVerified", compareState: "matchesWritten", executionClass: "localDirect",
            },
            {
              resourceId: "res-ext", kind: "sshdStartupType", scope: "sshd:StartupType",
              ownership: "managedBySession", privilege: "elevatedAdmin", state: "conflict",
              autoRestorable: false, retainable: false, defaultRetain: false,
              nonRestorableReason: "externalModification", dependencies: [],
              original: { kind: "startupType", state: "manual" },
              written: { kind: "startupType", state: "automatic" },
              current: { kind: "startupType", state: "disabled" },
              observationStatus: "liveVerified", compareState: "externalConflict", executionClass: "manualOnly",
            },
          ];
          if (useDefaultRetain && modeObj.mode === "partialRestore" && retain.size === 0) {
            for (const item of baseItems) {
              if (item.defaultRetain && item.retainable) retain.add(item.resourceId);
            }
          }
          const items = baseItems.map(item => {
            const selectedAction = !item.autoRestorable ? "manualOnly"
              : modeObj.mode === "retainConfiguration" ? "retain"
              : modeObj.mode === "partialRestore" && retain.has(item.resourceId) ? "retain"
              : "restore";
            const executableStatus = item.compareState === "externalConflict" ? "conflictSkipped"
              : !item.autoRestorable ? "manualOnly"
              : selectedAction === "retain" ? "willRetain"
              : item.compareState === "unverified" ? "needsReadVerification"
              : "willRestore";
            const desired = item.compareState === "externalConflict"
              ? item.current
              : selectedAction === "retain" ? item.current : item.original;
            return { ...item, selectedAction, executableStatus, desired };
          });
          const conflicts = [];
          if (modeObj.mode === "partialRestore" && retain.has("res-sshd") && !retain.has("res-openssh")) {
            conflicts.push({ resourceId: "res-sshd", dependsOnId: "res-openssh", code: "requiresOpenSshInstall" });
          }
          const restoringRemote = items.some(
            i => i.selectedAction === "restore" && ["sshdServiceState", "firewallRule", "networkProfileCategory"].includes(i.kind)
          );
          return {
            planId: `plan-fixture-${modeObj.mode}-${retain.size}`,
            deviceId: args?.deviceId ?? "manual|win-office",
            targetDisplayName: "GMZ",
            targetAddress: "192.168.1.6",
            platform: "windows",
            generation: 7,
            journalRevision: 4,
            changeSetDigest: `sha256-fixture-digest-${modeObj.mode}-${[...retain].sort().join(",")}`,
            mode: modeObj.mode,
            observedAt: 1700000000,
            expiresAt: 1700000120,
            isLiveSession: command === "remote_bridge_disconnect_preview",
            targetReachable: true,
            dataPlaneCutoffAlways: true,
            items,
            conflicts,
            risks: restoringRemote ? ["mayInterruptSsh", "mayInterruptRemoteDesktop"] : [],
            canExecute: conflicts.length === 0,
          };
        }
        if (command === "remote_bridge_disconnect_with_mode") {
          window.lastDisconnectRequest = args?.request;
          return {
            summary: { ...structuredClone(window.fixtureSummary), status: "disconnected", target: null, proxy: null, cc: null },
            report: {
              planId: args?.request?.planId ?? "plan-fixture",
              deviceId: "manual|win-office",
              generation: 7,
              mode: args?.request?.mode?.mode ?? "partialRestore",
              dataPlaneClosed: true,
              cleanupIncomplete: false,
              haltedByRevocation: false,
              verifiedCount: 3,
              dispatchedUnverifiedCount: 0,
              deliveryUnknownCount: 0,
              retainedCount: 1,
              attentionCount: 2,
              items: [
                { resourceId: "res-openssh", kind: "openSshServerInstall", scope: "OpenSSH.Server~~~~0.0.1.0", finalState: "retained", outcome: "retained", verified: false, original: { kind: "packageState", state: "notInstalled" }, current: { kind: "packageState", state: "installed" } },
                { resourceId: "res-sshd", kind: "sshdServiceState", scope: "sshd", finalState: "restored", outcome: "verifiedRestored", verified: true, original: { kind: "serviceState", state: "stopped" }, current: { kind: "serviceState", state: "stopped" } },
                { resourceId: "res-fw", kind: "firewallRule", scope: "RouteSpan-OpenSSH-In-Public-22-192-0-2-42", finalState: "restored", outcome: "verifiedRestored", verified: true, original: { kind: "absent" }, current: { kind: "absent" } },
                { resourceId: "res-net", kind: "networkProfileCategory", scope: "Wi-Fi", finalState: "pending", outcome: "pending", verified: false, reason: "privilegeRequired", manualGuidance: "Set-NetConnectionProfile -InterfaceAlias 'Wi-Fi' -NetworkCategory Public" },
                { resourceId: "res-kh", kind: "knownHostsEntry", scope: "known_hosts:9a12b4c8d0e1", finalState: "restored", outcome: "verifiedRestored", verified: true, original: { kind: "absent" }, current: { kind: "absent" } },
                { resourceId: "res-ext", kind: "sshdStartupType", scope: "sshd:StartupType", finalState: "conflict", outcome: "conflictSkipped", verified: true, reason: "externalModification" },
              ],
            },
          };
        }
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
  assert.equal((await helpTrigger.innerText()).trim(), "如何连接？");
  const triggerBox = await helpTrigger.boundingBox();
  const destinationBox = await addDialog.locator("#remote-connection-destination").boundingBox();
  assert.ok(triggerBox && destinationBox && triggerBox.y < destinationBox.y, "help trigger must appear above the destination input");
  await helpTrigger.click();
  assert.equal(await helpDialog.evaluate(el => el.open), true);
  assert.equal(await addDialog.evaluate(el => el.open), true);

  // T02: Clean 3-step default layout — long commands collapsed by default, no duplicate footer Close button, native heading font.
  assert.equal(await helpDialog.locator("[data-step]").count(), 3);
  assert.equal(await helpDialog.locator("#win-guide-query-code").count(), 0, "query command stays collapsed on initial open");
  assert.equal(await helpDialog.locator(".win-cmd-code").count(), 0, "no nested code blocks open on initial open");
  assert.equal(await helpDialog.locator(".win-guide-footer button").count(), 1, "single footer action button");
  assert.equal((await helpDialog.locator(".win-guide-footer button").innerText()).trim(), "返回连接");
  const helpStyleCheck = await helpDialog.evaluate(el => {
    const h2 = el.querySelector("h2");
    const addH2 = document.querySelector("dialog.remote-connection-dialog h2");
    return {
      helpFont: h2 ? getComputedStyle(h2).fontFamily : "",
      nativeFont: addH2 ? getComputedStyle(addH2).fontFamily : "",
      helpBg: getComputedStyle(el).backgroundColor,
      nativeBg: getComputedStyle(document.querySelector("dialog.remote-connection-dialog")).backgroundColor,
      helpRadius: getComputedStyle(el).borderRadius,
      nativeRadius: getComputedStyle(document.querySelector("dialog.remote-connection-dialog")).borderRadius,
    };
  });
  assert.equal(helpStyleCheck.helpFont, helpStyleCheck.nativeFont, "help heading must inherit native Newsreader/Noto Serif SC font");
  assert.equal(helpStyleCheck.helpBg, helpStyleCheck.nativeBg, "help dialog surface must match native confirmation-dialog");
  assert.equal(helpStyleCheck.helpRadius, helpStyleCheck.nativeRadius, "help dialog radius must match native confirmation-dialog");

  const helpText = await helpDialog.innerText();
  assert.match(helpText, /连接 Windows 设备/);
  assert.match(helpText, /获取连接信息/);
  assert.match(helpText, /准备 SSH 服务/);
  assert.match(helpText, /验证并连接/);
  assert.match(helpText, /常见问题/);

  // T03: Capture real rendered screenshots across all 4 palettes (warm, blue, teal, neutral) × light/dark!
  const expectedDialogSurface = {
    warm: { light: "rgb(255, 255, 255)", dark: "rgb(41, 38, 33)" },
    blue: { light: "rgb(255, 255, 255)", dark: "rgb(44, 48, 55)" },
    teal: { light: "rgb(255, 255, 255)", dark: "rgb(44, 56, 52)" },
    neutral: { light: "rgb(255, 255, 255)", dark: "rgb(44, 44, 44)" },
  };
  const expectedPrimaryBg = {
    warm: { light: "rgb(248, 152, 104)", dark: "rgb(248, 152, 104)" },
    blue: { light: "rgb(112, 176, 248)", dark: "rgb(112, 176, 248)" },
    teal: { light: "rgb(128, 224, 216)", dark: "rgb(128, 224, 216)" },
    neutral: { light: "rgb(48, 48, 48)", dark: "rgb(226, 226, 226)" },
  };
  for (const palette of ["warm", "blue", "teal", "neutral"]) {
    for (const theme of ["light", "dark"]) {
      const expectedBg = expectedDialogSurface[palette][theme];
      const expectedBtnBg = expectedPrimaryBg[palette][theme];
      await page.evaluate(({ palette, theme }) => {
        document.documentElement.dataset.palette = palette;
        document.documentElement.dataset.theme = theme;
        void document.documentElement.offsetHeight;
      }, { palette, theme });
      await page.waitForFunction(({ expectedBg, expectedBtnBg }) => {
        const dialog = document.querySelector("dialog.remote-win-conn-help-dialog");
        const btn = dialog?.querySelector(".win-conn-help-done");
        if (!dialog || !btn) return false;
        return getComputedStyle(dialog).backgroundColor === expectedBg
          && getComputedStyle(btn).backgroundColor === expectedBtnBg;
      }, { expectedBg, expectedBtnBg });
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      const themeMatchesNative = await helpDialog.evaluate(el => {
        const native = document.querySelector("dialog.remote-connection-dialog");
        const helpBtn = el.querySelector(".win-conn-help-done");
        const nativeBtn = native?.querySelector(".primary-action");
        const toggle = el.querySelector(".win-guide-inline-toggle");
        const stepNum = el.querySelector(".win-guide-step-num");
        return {
          bgMatch: getComputedStyle(el).backgroundColor === getComputedStyle(native).backgroundColor,
          fgMatch: getComputedStyle(el).color === getComputedStyle(native).color,
          btnBgMatch: helpBtn && nativeBtn ? getComputedStyle(helpBtn).backgroundColor === getComputedStyle(nativeBtn).backgroundColor : false,
          btnFgMatch: helpBtn && nativeBtn ? getComputedStyle(helpBtn).color === getComputedStyle(nativeBtn).color : false,
          toggleAccentMatch: toggle && stepNum ? getComputedStyle(toggle).color === getComputedStyle(stepNum).color : false,
          noOverflow: el.scrollWidth <= el.clientWidth + 1,
        };
      });
      assert.equal(themeMatchesNative.bgMatch, true, `${palette}/${theme} surface match`);
      assert.equal(themeMatchesNative.fgMatch, true, `${palette}/${theme} text match`);
      assert.equal(themeMatchesNative.btnBgMatch, true, `${palette}/${theme} primary button bg match`);
      assert.equal(themeMatchesNative.btnFgMatch, true, `${palette}/${theme} primary button fg match`);
      assert.equal(themeMatchesNative.toggleAccentMatch, true, `${palette}/${theme} inline toggle accent match`);
      assert.equal(themeMatchesNative.noOverflow, true, `${palette}/${theme} no horizontal overflow`);
      await page.screenshot({ path: resolve(screenshots, `windows-conn-help-${palette}-${theme}.png`) });
    }
  }
  await page.evaluate(() => {
    document.documentElement.dataset.palette = "warm";
    document.documentElement.dataset.theme = "light";
  });
  await page.waitForFunction(() => {
    const dialog = document.querySelector("dialog.remote-win-conn-help-dialog");
    return dialog && getComputedStyle(dialog).backgroundColor === "rgb(255, 255, 255)";
  });
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-desktop-light.png") });

  // T05: Copy collapsed query command, expand full text preview, verify full text and independent copy feedback.
  const copyBtn = helpDialog.locator(".win-conn-help-copy");
  await copyBtn.click();
  await copyBtn.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_CONNECTION_QUERY_COMMAND);
  await helpDialog.locator(".win-guide-inline-toggle").click();
  assert.equal(await helpDialog.locator("#win-guide-query-code").isVisible(), true);
  assert.equal(await helpDialog.locator("#win-guide-query-code").innerText(), WINDOWS_CONNECTION_QUERY_COMMAND);

  // DF-CLOSE-05: Non-modal floating assistant allows editing the underlying connection form simultaneously + structured report import!
  assert.equal(await helpDialog.getAttribute("data-non-modal"), "true", "assistant must be non-modal");
  const liveDestInput = addDialog.locator("#remote-connection-destination");
  await liveDestInput.fill("alice@192.168.1.99");
  assert.equal(await helpDialog.evaluate(el => el.open), true, "editing connection form keeps non-modal assistant open");
  assert.equal(await liveDestInput.inputValue(), "alice@192.168.1.99");
  const importBox = helpDialog.locator('details[data-accordion="report-import"]');
  await importBox.locator(":scope > summary").click();
  await importBox.locator(".win-guide-import-textarea").fill(JSON.stringify({
    version: 1,
    computerName: "OFFICE-WIN11",
    currentAccount: "OFFICE-WIN11\\alice",
    localUsername: "alice",
    accountSource: "Local",
    isAdmin: false,
    osBuild: 22631,
    cpuArch: "AMD64",
    sshdStatus: "Running",
    sshdStartType: "Automatic",
    sshdPorts: [2222],
    firewallReadable: true,
    candidates: [{ interfaceAlias: "Wi-Fi", networkProfile: "Public", addressFamily: "IPv4", ip: "192.168.1.88", sshUser: "alice" }],
  }));
  await importBox.locator(".win-guide-parse-btn").click();
  await importBox.locator(".win-guide-apply-btn").first().click();
  assert.equal(await liveDestInput.inputValue(), "alice@192.168.1.88");
  assert.equal(await addDialog.locator('input[type="number"]').first().inputValue(), "2222");
  await helpDialog.locator(".win-conn-help-dock-btn").click();
  assert.equal(await helpDialog.evaluate(el => el.classList.contains("is-docked")), true);
  await helpDialog.locator(".win-conn-help-dock-btn").click();
  // Reset port & destination back for downstream assertions.
  await addDialog.locator('input[type="number"]').first().fill("22");
  await liveDestInput.fill("");
  await addDialog.locator('input[type="text"]').first().fill("");

  // Step 2, Step 3, Advanced, and FAQ all start collapsed by default.
  const adminAccordion = helpDialog.locator('details[data-accordion="admin-setup"]');
  const clientAccordion = helpDialog.locator('details[data-accordion="client-verify"]');
  const faqAccordion = helpDialog.locator('details[data-accordion="faq"]');
  assert.equal(await adminAccordion.evaluate(el => el.open), false);
  assert.equal(await clientAccordion.evaluate(el => el.open), false);
  assert.equal(await faqAccordion.evaluate(el => el.open), false);

  // Expand Step 2 (Prepare SSH service): verify read-only firewall/network check, install, start, scoped Public rule builder, and collapsed Advanced.
  await adminAccordion.locator(":scope > summary").click();
  assert.equal(await adminAccordion.evaluate(el => el.open), true);
  const advancedAccordion = adminAccordion.locator('details[data-accordion="advanced-setup"]');
  assert.equal(await advancedAccordion.evaluate(el => el.open), false, "auto-start & profile change stay collapsed under Advanced");
  // Scoped firewall rule refuses to generate an executable command before a concrete client IP is supplied.
  assert.equal(await helpDialog.locator('[data-command-card="scopedFirewallAdd"]').count(), 0);
  await adminAccordion.locator('.win-guide-scoped-fw input[type="number"]').fill("22");
  await adminAccordion.locator('.win-guide-scoped-fw input[type="text"]').fill("192.0.2.42");
  await helpDialog.locator('[data-command-card="scopedFirewallAdd"]').waitFor({ state: "visible" });
  const scopedAddBtn = helpDialog.locator('button[data-command-id="scopedFirewallAdd"]');
  await scopedAddBtn.click();
  await scopedAddBtn.getByText("已复制", { exact: true }).waitFor();
  assert.match(await page.evaluate(() => window.copiedCommands.at(-1)), /RouteSpan-OpenSSH-In-Public-22-192-0-2-42/);

  const installCopy = helpDialog.locator('button[data-command-id="installServer"]');
  await installCopy.click();
  await installCopy.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_SSH_INSTALL_SERVER_COMMAND);
  const fwCopy = helpDialog.locator('button[data-command-id="checkFirewall"]');
  await fwCopy.click();
  await fwCopy.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_SSH_CHECK_FIREWALL_COMMAND);

  // Expand Step 3 (Verify & connect) and FAQ.
  await clientAccordion.locator(":scope > summary").click();
  assert.equal(await clientAccordion.evaluate(el => el.open), true);
  const verifyCopy = helpDialog.locator('button[data-command-id="manualVerify"]');
  await verifyCopy.click();
  await verifyCopy.getByText("已复制", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => window.copiedCommands.at(-1)), WINDOWS_SSH_MANUAL_VERIFY_COMMAND);

  await faqAccordion.locator(":scope > summary").click();
  const faqText = await faqAccordion.innerText();
  assert.match(faqText, /Windows Hello PIN/);
  assert.match(faqText, /LocalUsername/);
  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-expanded-light.png") });

  // Top-right X close button closes cleanly, restores focus, and resets accordions/copy state on reopen.
  const closeIconBtn = helpDialog.locator(".win-conn-help-close-icon");
  assert.equal(await closeIconBtn.isVisible(), true);
  await closeIconBtn.click();
  assert.equal(await helpDialog.evaluate(el => el.open), false);
  assert.equal(await addDialog.evaluate(el => el.open), true);
  assert.equal(await page.evaluate(() => document.activeElement?.classList.contains("remote-connection-help-trigger")), true, "focus returns to trigger");

  // Reopen and verify Escape closes only the stacked help dialog and resets state.
  await helpTrigger.click();
  assert.equal(await helpDialog.evaluate(el => el.open), true);
  assert.equal(await adminAccordion.evaluate(el => el.open), false);
  assert.equal(await faqAccordion.evaluate(el => el.open), false);
  assert.equal(await copyBtn.innerText(), "复制查询命令");
  await page.keyboard.press("Escape");
  assert.equal(await helpDialog.evaluate(el => el.open), false);
  assert.equal(await addDialog.evaluate(el => el.open), true);

  // T04: Narrow viewport (420px & 560px) + light/dark verification with zero horizontal overflow.
  await page.setViewportSize({ width: 420, height: 640 });
  await helpTrigger.click();
  assert.equal(await helpDialog.evaluate(el => el.open), true);
  assert.ok(await helpDialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
  await page.screenshot({ path: resolve(screenshots, "windows-conn-help-narrow-light.png") });
  await helpDialog.locator(".win-guide-inline-toggle").click();
  const lightThemeCheck = await helpDialog.evaluate(el => ({
    dialogBg: getComputedStyle(el).backgroundColor,
    codeBg: getComputedStyle(el.querySelector(".win-guide-code")).backgroundColor,
  }));
  await page.evaluate(() => {
    document.documentElement.dataset.theme = "dark";
    void document.documentElement.offsetHeight;
  });
  await page.waitForFunction(
    ({ lightDialogBg, lightCodeBg }) => {
      const dialog = document.querySelector("dialog.remote-win-conn-help-dialog");
      const code = dialog?.querySelector(".win-guide-code");
      if (!dialog || !code) return false;
      return getComputedStyle(dialog).backgroundColor !== lightDialogBg
        && getComputedStyle(code).backgroundColor !== lightCodeBg;
    },
    { lightDialogBg: lightThemeCheck.dialogBg, lightCodeBg: lightThemeCheck.codeBg },
  );
  const darkThemeCheck = await helpDialog.evaluate(el => {
    const dialogStyle = getComputedStyle(el);
    const codeEl = el.querySelector(".win-guide-code");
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
  await helpDialog.getByRole("button", { name: "返回连接", exact: true }).click();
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

  // Four-locale live UI switching (en, ja, ko, zh-CN) for the 3-step Windows connection guide.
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
    assert.ok(localizedText.includes(copy.rbWinGuideStep1Title), `${locale} step 1`);
    assert.ok(localizedText.includes(copy.rbWinGuideStep2Title), `${locale} step 2`);
    assert.ok(localizedText.includes(copy.rbWinGuideStep3Title), `${locale} step 3`);
    await helpDialog.locator('details[data-accordion="faq"] > summary').click();
    const faqLocalized = await helpDialog.locator('details[data-accordion="faq"]').innerText();
    assert.ok(faqLocalized.includes(copy.rbWinGuideFaqPinTitle), `${locale} PIN FAQ`);
    assert.ok(faqLocalized.includes(copy.rbWinGuideFaqAccountsTitle), `${locale} Accounts FAQ`);
    await helpDialog.getByRole("button", { name: copy.rbWinGuideReturn, exact: true }).click();
    await addDialog.getByRole("button", { name: copy.rbCancel, exact: true }).click();
  }

  // T33: Three-mode Disconnect & Configuration Restore Dialog real visual + interaction verification!
  await page.setViewportSize({ width: 880, height: 720 });
  await page.evaluate(() => {
    document.documentElement.dataset.palette = "warm";
    document.documentElement.dataset.theme = "light";
    Object.assign(window.fixtureSummary, {
      status: "connected",
      targetPlatform: "linux",
      target: { id: "openssh|demo|aliyun-dev", displayName: "aliyun-dev", source: "openssh", sourceLabel: "OpenSSH", configPath: "", sshAlias: "aliyun-dev", host: "192.0.2.50", user: "alice", port: 22, identityFile: null, authenticationMethod: "identityFile", available: true, compatibility: "compatible", unavailableReason: null, canOpenVscode: true, canOpenMobaxterm: false },
      proxy: { local: { host: "127.0.0.1", port: 7897, protocol: "http" }, remotePort: 17897 },
      proxyStatus: "connected",
      sshAuth: { mode: "nonInteractive", method: "identityFile", authenticated: true, passwordStored: false },
    });
  });
  const disconnectBtn = page.locator(".remote-disconnect");
  await disconnectBtn.waitFor({ state: "visible" });
  await page.evaluate(() => { window.previewCallCount = 0; });
  await disconnectBtn.click();
  const restoreDialog = page.locator("dialog.remote-restore-dialog");
  await restoreDialog.waitFor({ state: "visible" });
  assert.equal(await restoreDialog.evaluate(el => el.open), true);
  // Default is Partial Restore (recommended) with OpenSSH checked and sshd/firewall/network/known_hosts unchecked.
  assert.equal(await restoreDialog.locator('input[value="partialRestore"]').isChecked(), true);
  await restoreDialog.locator(".restore-item-row").first().waitFor({ state: "visible" });
  assert.equal(await page.evaluate(() => window.previewCallCount), 1, "DF-CLOSE-04: dialog open must issue exactly ONE preview request (no double-fetch)");
  assert.equal(await restoreDialog.locator(".restore-item-row").count(), 6);
  assert.equal(await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(0).isChecked(), true, "OpenSSH install kept by default in Partial mode");
  assert.equal(await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(1).isChecked(), false, "sshd stopped by default");
  assert.equal(await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(5).isDisabled(), true, "external conflict item disabled");
  assert.equal((await restoreDialog.locator(".restore-confirm-action").innerText()).trim(), "断开并恢复");
  // F06 + F26 + FINAL-09..14: Verify header identity, platform-neutral partial copy, Config Diff, conditional risk, and 3-way conflict!
  assert.equal((await restoreDialog.locator(".restore-device-meta").innerText()).trim(), "GMZ · Windows · 192.168.1.6");
  const partialDescText = (await restoreDialog.locator(".restore-mode-summary").innerText()).trim();
  assert.ok(!/OpenSSH|sshd|防火墙|网络类型/.test(partialDescText), `partial mode description must stay platform-neutral: ${partialDescText}`);
  assert.equal(await restoreDialog.locator(".restore-risk-note").isVisible(), true, "risk warning shown when sshd/firewall/network selected for restore");
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-windows-warm-light.png") });
  await restoreDialog.locator(".restore-conflict-toggle").click();
  const threeWayText = await restoreDialog.locator(".restore-three-way").innerText();
  assert.match(threeWayText, /Manual/);
  assert.match(threeWayText, /Automatic/);
  assert.match(threeWayText, /Disabled/);
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-partial-warm-light.png") });

  // T24 UI: Uncheck OpenSSH + check sshd -> dependency conflict blocks confirmation!
  await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(0).uncheck();
  await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(1).check();
  await restoreDialog.locator(".restore-conflicts").waitFor({ state: "visible" });
  assert.equal(await restoreDialog.locator(".restore-confirm-action").isDisabled(), true, "dependency conflict disables confirm");
  await restoreDialog.locator(".restore-three-way").scrollIntoViewIfNeeded();
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-conflict-light.png") });

  // Switch back to valid T20 preset and inspect all remaining palettes (blue dark, teal light, neutral dark) & narrow layouts (F36).
  await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(0).check();
  await restoreDialog.locator('.restore-item-row input[type="checkbox"]').nth(1).uncheck();
  assert.equal(await restoreDialog.locator(".restore-confirm-action").isEnabled(), true);
  await page.evaluate(() => {
    document.documentElement.dataset.palette = "teal";
    document.documentElement.dataset.theme = "light";
  });
  await page.waitForFunction(() => {
    const d = document.querySelector("dialog.remote-restore-dialog");
    return d && getComputedStyle(d).backgroundColor === "rgb(255, 255, 255)";
  });
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-partial-teal-light.png") });

  await page.evaluate(() => {
    document.documentElement.dataset.palette = "neutral";
    document.documentElement.dataset.theme = "dark";
  });
  await page.waitForFunction(() => {
    const d = document.querySelector("dialog.remote-restore-dialog");
    if (!d) return false;
    const m = getComputedStyle(d).backgroundColor.match(/\d+/g);
    return m && Number(m[0]) < 80;
  });
  await page.waitForTimeout(220);
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-partial-neutral-dark.png") });

  await page.evaluate(() => {
    document.documentElement.dataset.palette = "blue";
    document.documentElement.dataset.theme = "dark";
  });
  await page.waitForFunction(() => {
    const d = document.querySelector("dialog.remote-restore-dialog");
    return d && getComputedStyle(d).backgroundColor === "rgb(44, 48, 55)";
  });
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-partial-blue-dark.png") });

  // Retain Configuration switches primary CTA to "断开并保留" and hides remote-access risk notice (F26)!
  await restoreDialog.locator('input[value="retainConfiguration"]').check();
  assert.equal((await restoreDialog.locator(".restore-confirm-action").innerText()).trim(), "断开并保留");
  assert.equal(await restoreDialog.locator(".restore-risk-note").count(), 0, "risk warning hidden when nothing interrupts remote access");
  await page.setViewportSize({ width: 420, height: 640 });
  assert.ok(await restoreDialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1), "restore dialog has zero horizontal overflow at 420px");
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-retain-narrow-dark.png") });

  // F11: Preview failure disables primary confirm (never silent fallback!) and surfaces Retry + explicit Emergency Safe Disconnect.
  await page.evaluate(() => { window.fixtureFailPreview = true; });
  await restoreDialog.locator('input[value="partialRestore"]').check();
  await restoreDialog.locator(".restore-preview-error").waitFor({ state: "visible" });
  assert.equal(await restoreDialog.locator(".restore-confirm-action").isDisabled(), true, "preview failure must disable primary confirm");
  assert.equal(await restoreDialog.locator(".restore-retry-preview").isVisible(), true);
  assert.equal(await restoreDialog.locator(".restore-emergency-disconnect").isVisible(), true);
  await page.setViewportSize({ width: 880, height: 720 });
  await page.evaluate(() => {
    document.documentElement.dataset.palette = "warm";
    document.documentElement.dataset.theme = "light";
  });
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-preview-error-light.png") });
  await page.evaluate(() => { window.fixtureFailPreview = false; });
  await restoreDialog.locator(".restore-retry-preview").click();
  await restoreDialog.locator(".restore-item-row").first().waitFor({ state: "visible" });

  // Execute T20 Partial Restore -> shows per-item result report (Retained / Restored / Pending with manual guidance & Retry).
  await page.setViewportSize({ width: 880, height: 720 });
  await page.evaluate(() => {
    document.documentElement.dataset.palette = "warm";
    document.documentElement.dataset.theme = "light";
  });
  await page.waitForFunction(() => {
    const d = document.querySelector("dialog.remote-restore-dialog");
    return d && getComputedStyle(d).backgroundColor === "rgb(255, 255, 255)";
  });
  await restoreDialog.locator('input[value="partialRestore"]').check();
  await restoreDialog.locator(".restore-confirm-action").click();
  await restoreDialog.locator(".restore-result-list").waitFor({ state: "visible" });
  const resultText = await restoreDialog.locator(".restore-result-list").innerText();
  assert.match(resultText, /已保留/);
  assert.match(resultText, /已核验恢复/);
  assert.match(resultText, /待恢复/);
  assert.match(resultText, /Set-NetConnectionProfile/);
  const sentReq = await page.evaluate(() => window.lastDisconnectRequest);
  assert.ok(sentReq?.planId && sentReq?.changeSetDigest, "confirm submits authoritative planId and changeSetDigest");
  assert.equal(await restoreDialog.getByRole("button", { name: "重试待恢复项" }).isVisible(), true);
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-report-warm-light.png") });
  await restoreDialog.getByRole("button", { name: "关闭", exact: true }).click();
  assert.equal(await restoreDialog.evaluate(el => el.open), false);

  // FINAL-09..14: Verify Linux target dialog (NO Windows OpenSSH/sshd/firewall/network copy, NO remote-access warning,
  // dynamic backend summary), Unknown current value -> "待读取核验" (NEVER "将恢复"), and Empty config list!
  await page.evaluate(() => {
    window.fixtureRestoreScenario = "linux";
    Object.assign(window.fixtureSummary, {
      status: "connected",
      targetPlatform: "linux",
      target: { id: "openssh|demo|routespan-linux-01", displayName: "routespan-linux-01", source: "openssh", sourceLabel: "OpenSSH", configPath: "", sshAlias: "routespan-linux-01", host: "192.0.2.50", user: "dev", port: 22, identityFile: null, authenticationMethod: "identityFile", available: true, compatibility: "compatible", unavailableReason: null, canOpenVscode: true, canOpenMobaxterm: false },
      proxy: { local: { host: "127.0.0.1", port: 7897, protocol: "http" }, remotePort: 17897 },
      proxyStatus: "connected",
    });
  });
  await disconnectBtn.waitFor({ state: "visible" });
  await disconnectBtn.click();
  await restoreDialog.locator(".restore-item-row").first().waitFor({ state: "visible" });
  assert.equal((await restoreDialog.locator(".restore-device-meta").innerText()).trim(), "routespan-linux-01 · Linux");
  const linuxText = await restoreDialog.innerText();
  assert.ok(!/OpenSSH|sshd|防火墙|网络类型/.test(linuxText), `Linux dialog must never display Windows OpenSSH/sshd/firewall/network copy: ${linuxText}`);
  assert.equal(await restoreDialog.locator(".restore-risk-note").count(), 0, "Linux user-space restore must not show SSH/RDP interruption warning");
  assert.match(linuxText, /Claude 配置/);
  assert.match(linuxText, /Codex 配置/);
  assert.match(linuxText, /受管 Skills/);
  assert.match(linuxText, /恢复 3 项 · 保留 1 项/);
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-linux-warm-light.png") });
  await page.evaluate(() => {
    document.documentElement.dataset.palette = "blue";
    document.documentElement.dataset.theme = "dark";
  });
  await page.waitForFunction(() => {
    const d = document.querySelector("dialog.remote-restore-dialog");
    return d && getComputedStyle(d).backgroundColor === "rgb(44, 48, 55)";
  });
  await page.waitForTimeout(220);
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-linux-blue-dark.png") });
  await restoreDialog.getByRole("button", { name: "取消", exact: true }).click();

  // Requirement 5 + 12: Unknown Claude current value -> "待读取核验" (NEVER "将恢复")!
  await page.evaluate(() => {
    window.fixtureRestoreScenario = "linuxUnknown";
    document.documentElement.dataset.palette = "warm";
    document.documentElement.dataset.theme = "light";
  });
  await disconnectBtn.click();
  await restoreDialog.locator(".restore-item-row").first().waitFor({ state: "visible" });
  await page.waitForFunction(() => {
    const d = document.querySelector("dialog.remote-restore-dialog");
    return d && getComputedStyle(d).backgroundColor === "rgb(255, 255, 255)";
  });
  const claudeRowText = await restoreDialog.locator(".restore-item-row").first().innerText();
  assert.match(claudeRowText, /Claude 配置/);
  assert.match(claudeRowText, /未知/);
  assert.match(claudeRowText, /待读取核验/);
  assert.ok(!claudeRowText.includes("将恢复"), `Unknown item must NEVER show '将恢复': ${claudeRowText}`);
  assert.match(await restoreDialog.locator(".restore-footer-summary").innerText(), /待核验 1 项/);
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-unknown-light.png") });
  await restoreDialog.getByRole("button", { name: "取消", exact: true }).click();

  // Requirement 12: Empty managed config list screenshot!
  await page.evaluate(() => {
    window.fixtureRestoreScenario = "empty";
  });
  await disconnectBtn.click();
  await restoreDialog.locator(".restore-empty-note").waitFor({ state: "visible" });
  assert.equal(await restoreDialog.locator(".restore-risk-note").count(), 0);
  assert.equal(await restoreDialog.locator(".restore-confirm-action").isEnabled(), true);
  await page.screenshot({ path: resolve(screenshots, "disconnect-restore-empty-light.png") });
  await restoreDialog.getByRole("button", { name: "取消", exact: true }).click();
  await page.evaluate(() => { window.fixtureRestoreScenario = "windows"; });

  await page.evaluate(() => {
    Object.assign(window.fixtureSummary, {
      status: "disconnected", targetPlatform: null, target: null, proxy: null, proxyStatus: null,
    });
  });

  // Linux target connection behavior remains completely unchanged without pre-connect unknown-platform probe clutter.
  await connect.waitFor({ state: "visible" });
  assert.equal(await platform.count(), 0);
  assert.ok(await connect.isEnabled());
  assert.deepEqual(await page.evaluate(() => window.unexpectedBridgeCalls), []);

  console.log("Windows and Linux platform IPC, local CC Switch readiness, independent AI/terminal states, connection info assistant, domain accounts, narrow viewport, production gates and four locales passed.");
} finally {
  await browser.close();
}
