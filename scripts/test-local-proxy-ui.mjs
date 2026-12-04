import assert from "node:assert/strict";
import { chromium } from "./ui-browser.mjs";
import { mkdirSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
const browser = await chromium.launch({ headless: true, ...(process.env.PROXYENV_LAYOUT_BROWSER ? { executablePath: process.env.PROXYENV_LAYOUT_BROWSER } : {}) });
const output = resolve(".impeccable/review/local-v0.2.2"); mkdirSync(output, { recursive: true });
const shots = process.argv.includes("--screenshots");
try {
  const page = await browser.newPage({ viewport: { width: 880, height: 760 }, reducedMotion: "reduce" });
  await page.route("**/*", route => new URL(route.request().url()).hostname === "127.0.0.1" ? route.continue() : route.abort());
  const errors = []; page.on("pageerror", error => { errors.push(error.message); console.error(error.message); });
  page.on("console", message => { if (message.type() === "error") console.error(message.text()); });
  await page.goto(`${process.env.PROXYENV_LAYOUT_URL || "http://127.0.0.1:1422"}/scripts/fixtures/local-proxy.html`, { waitUntil: "domcontentloaded" });
  await page.locator(".local-view-switch").waitFor();
  const views = page.locator(".local-view-switch button"), overview = views.first(), advanced = views.last();
  assert.equal(await overview.getAttribute("aria-pressed"), "true");
  assert.equal(await page.locator(".local-candidates").isVisible(), false);
  assert.equal(await page.evaluate(() => fixture.calls.length), 0, "Mounting does not test or mutate");
  assert.equal(await page.locator('.local-workspace-content').evaluate(node => getComputedStyle(node).scrollbarWidth), 'none', 'Overview has no space-consuming scroll rail');
  assert.equal(await page.locator('.variables-section').isVisible(), true, 'Actual environment values are visible in overview');
  assert.equal(await page.locator('.network-observation-panel').isVisible(), true, 'System observations remain directly visible in overview');
  assert.equal(await page.locator('.network-observation-panel').evaluate(node => node.previousElementSibling.classList.contains('local-active')), true, 'Observations stay below the selected proxy');
  assert.equal(await page.locator('.local-quick-switch').count(), 0, 'Overview stays minimal when only one usable client is running');
  await page.evaluate(() => { fixture.state.candidates[3].listening = true; });
  assert.equal(await page.locator('.local-quick-switch').isVisible(), true, 'Overview exposes quick switching when multiple clients are usable');
  assert.equal(await page.locator('.local-quick-chip').count(), 2, 'Overview quick switch lists distinct proxy clients only');
  await page.evaluate(() => { fixture.state.candidates[3].listening = false; });
  assert.equal(await page.locator('.local-connectivity-trigger').isVisible(), true);
  assert.equal(await page.locator('.local-connectivity').count(), 0, 'Overview uses the inline status, not another section');
  assert.match(await page.locator('.variable-table').innerText(), /HTTP_PROXY.*http:\/\/127.0.0.1:10809/s);
  assert.equal(await page.locator('.variable-row').count(), 3);
  assert.doesNotMatch(await page.locator('.variable-table').innerText(), /NO_PROXY/);
  assert.equal(await page.locator('.variable-choice input').count(), 0, 'Overview distinguishes saved values from future sync choices');
  assert.doesNotMatch(await page.locator('.local-environment').innerText(), /以下是 Windows/, 'Explanations do not consume space in the table');
  await page.locator('.local-environment-heading [role="button"]').click();
  await page.locator('[role="tooltip"]').waitFor();
  assert.match(await page.locator('[role="tooltip"]').innerText(), /Windows 当前用户已保存的值/);
  assert.equal(await page.locator('.local-environment-heading [role="button"]').getAttribute('aria-expanded'), 'true');
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('[role="tooltip"]').count(), 0);
  await page.locator('.local-environment-heading [role="button"]').focus();
  await page.locator('[role="tooltip"]').waitFor();
  assert.match(await page.locator('[role="tooltip"]').innerText(), /清除未勾选或协议不支持/);
  await page.locator('.local-scope-adjust').focus();
  const overviewWidth = await page.locator('.local-workspace-content').evaluate(node => node.clientWidth);
  await advanced.click(); assert.equal(await page.locator(".local-candidate-list > li").count(), 2, "One row per client");
  assert.equal(await page.locator('.local-workspace-content').evaluate(node => node.clientWidth), overviewWidth, 'Switching to Advanced does not squeeze the content');
  assert.equal(await page.locator('.local-workspace-content').evaluate(node => getComputedStyle(node).scrollbarWidth), 'none');
  assert.equal(await page.locator('.network-observation-panel').isVisible(), true, 'Advanced retains network observation details');
  assert.match(await page.locator('.variable-table').innerText(), /NO_PROXY/);
  assert.equal(await page.locator('.variable-row').filter({ hasText: 'NO_PROXY' }).locator('input').count(), 0, 'NO_PROXY remains read-only in Advanced');
  assert.equal(await page.locator('.local-port-pill').count(), 2, 'Distinct ports render as inline pills without hiding in details');
  assert.equal(await page.locator('.local-endpoint-details button').first().isVisible(), false, 'Dual-stack IPv6 address stays tucked inside More addresses');
  await page.locator('.local-port-pill').nth(1).click();
  // Inline port pill already switched to 10808 socks5 above.
  assert.equal(await page.locator('.local-candidate-list > li').first().evaluate(node => node.classList.contains('is-selected')), true, 'Selected client is pinned to the top of the candidate list');
  assert.equal(await page.locator(".local-active-address > code").textContent(), "127.0.0.1:10808");
  assert.equal(await page.locator(".local-active-address > span").textContent(), "socks5");
  assert.equal(await page.locator('.local-sync-action').isDisabled(), true, 'SOCKS-only selection must not silently clear an HTTP-only scope');
  assert.equal(await page.locator('.local-scope-warning[role="status"]').isVisible(), true);
  assert.deepEqual(await page.evaluate(() => fixture.calls.map(c => c[0])), ["select"], "Selection does not sync");
  assert.equal(await page.locator(".local-client-choice").last().isDisabled(), true);
  assert.match(await page.locator('.variable-table').innerText(), /http:\/\/127.0.0.1:10809/, 'Selecting another proxy does not pretend the actual values changed');
  // Inline port pill already switched to 10808 socks5 above.
  await overview.click(); await page.locator(".local-scope-adjust").click();
  assert.equal(await advanced.getAttribute("aria-pressed"), "true");
  const choices = page.locator('.variable-choice input');
  await choices.nth(1).uncheck(); assert.equal(await choices.first().isDisabled(), true, "At least one variable stays enabled");
  await choices.nth(2).check();
  assert.equal(await page.locator('.local-sync-action').isDisabled(), false);
  await overview.click();
  assert.match(await page.locator('.local-scope-adjust').getAttribute('title'), /HTTP_PROXY.*ALL_PROXY/s);
  await advanced.click();
  await page.evaluate(() => { fixture.state.environment.entries[3].value = Array.from({ length: 12 }, (_, i) => `long-internal-service-${i}.example.test`).join(','); });
  const variable = page.locator('.variable-value').last();
  assert.equal(await variable.evaluate(node => getComputedStyle(node).whiteSpace), 'normal', 'Advanced variables expose their full values');
  const manual = page.locator('.local-manual');
  await manual.locator('input').first().fill('example.com'); await manual.locator('form.manual-endpoint button').click();
  assert.equal(await manual.locator('.field-error').count(), 1);
  assert.equal(await page.evaluate(() => fixture.calls.some(c => c[0] === 'inspect')), false);
  await manual.locator('input').first().fill('127.0.0.1');
  await manual.locator('form.manual-endpoint button').click();
  await page.locator('dialog[open]').waitFor();
  assert.match(await page.locator('dialog[open]').innerText(), /手动代理并写入用户环境变量/);
  await page.keyboard.press('Escape'); assert.equal(await page.evaluate(() => fixture.calls.some(c => c[0] === 'manual')), false);
  await manual.locator('form.manual-endpoint button').click(); await page.locator('dialog[open] .primary-action').click();
  assert.equal(await page.evaluate(() => fixture.calls.filter(c => c[0] === 'manual').length), 1);
  await overview.click();
  await page.locator('.local-connectivity-trigger').click();
  await page.locator('.local-connectivity .secondary-action').click();
  assert.equal(await page.evaluate(() => fixture.calls.filter(c => c[0] === 'test').length), 1);
  await page.evaluate(() => { fixture.state.connectivity.result = {
    state: 'reachable', endpoint: { host: '127.0.0.1', port: 10808, protocol: 'socks5' }, localListenerOk: true, protocolOk: true,
    testedAt: new Date().toISOString(), totalDurationMs: 400,
    targets: ['Google','GitHub','Cloudflare'].map((name, i) => ({ name, success: i !== 1, url: 'https://example.test', statusCode: i === 1 ? 403 : 200, durationMs: 110, errorKind: i === 1 ? 'remoteRejected' : null }))
  }; fixture.state.now = Date.now(); });
  assert.match(await page.locator('.local-connectivity-summary').innerText(), /2\/3/);
  assert.equal(await page.locator('.local-connectivity-summary .check-status').getAttribute('data-state'), 'warning');
  for (const passed of [0,1,2,3]) {
    await page.evaluate(passed => fixture.state.connectivity.result.targets.forEach((target,index) => { target.success=index < passed; }), passed);
    assert.match(await page.locator('.local-connectivity-summary').innerText(), new RegExp(`${passed}/3`));
    assert.equal(await page.locator('.local-connectivity-summary .check-status').getAttribute('data-state'), passed === 3 ? 'healthy' : passed ? 'warning' : 'failed');
  }
  await page.evaluate(() => { fixture.state.connectivity.testing=true; });
  assert.equal(await page.locator('.local-connectivity .secondary-action').isDisabled(), true);
  assert.match(await page.locator('.local-connectivity-summary').innerText(), /检测中/);
  await page.evaluate(() => { fixture.state.connectivity.testing=false; fixture.state.connectivity.failed=true; });
  assert.match(await page.locator('.local-connectivity-summary').innerText(), /检测未完成/);
  await page.evaluate(() => { fixture.state.connectivity.failed=false; fixture.state.connectivity.result.localListenerOk=false; });
  assert.match(await page.locator('.local-connectivity-summary').innerText(), /未监听/);
  assert.match(await page.locator('.local-probe-stages').innerText(), /未执行/);
  await page.evaluate(() => {
    fixture.state.connectivity.result.localListenerOk=true;
    fixture.state.connectivity.result.targets.forEach((target,index) => { target.success=index !== 1; });
  });
  await overview.click();
  assert.match(await page.locator('.local-connectivity-trigger').innerText(), /2\/3/);
  assert.equal(await page.locator('time').count(), 0, 'Overview does not show the check time');
  await page.locator('.local-connectivity-trigger').click();
  assert.doesNotMatch(await page.locator('.local-connectivity').innerText(), /检测时间|手动检测后重新计时/);
  await page.locator('.local-connectivity .local-title-help [role="button"]').click();
  await page.locator('[role="tooltip"]').waitFor();
  assert.match(await page.locator('[role="tooltip"]').innerText(), /每 30 分钟.*检测时间/s);
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('.local-targets li').count(), 3);
  const readingBox = await page.locator('.local-connectivity-readings').boundingBox();
  const testBox = await page.locator('.local-connectivity-toolbar > button').boundingBox();
  assert.ok(readingBox.x + readingBox.width <= testBox.x, 'Summary and probe states sit to the left of Test connection');
  if (shots) await page.screenshot({ path: resolve(output, 'connectivity.png') });
  assert.match(await page.locator('.local-targets').innerText(), /远端服务拒绝请求/);
  await page.evaluate(() => fixture.state.now = Date.now() + 1801000);
  assert.match(await page.locator('.local-connectivity-summary').innerText(), /过期/);
  assert.equal(await page.locator('.local-connectivity-summary .check-status').getAttribute('data-state'), 'idle');
  await page.evaluate(() => { fixture.state.now = Date.now(); fixture.state.connectivity.result = null; });
  await overview.click();
  assert.doesNotMatch(await page.locator('.variable-table').innerText(), /NO_PROXY/);
  assert.match(await page.evaluate(() => fixture.state.environment.entries[3].value), /long-internal-service-11/, 'Hiding NO_PROXY does not change the saved value');
  await page.evaluate(() => { fixture.state.environment.entries[0].value = 'http://127.0.0.1:10809/' + 'long-path-segment/'.repeat(12); });
  assert.equal(await page.locator('.variable-value-details').getAttribute('open'), null);
  await page.locator('.variable-value-details summary').click();
  assert.match(await page.locator('.variable-value-details > code').innerText(), /long-path-segment/);
  await page.locator('.variable-value-details summary').click();
  const checks = [];
  for (const locale of ['zh-CN','en','ja','ko']) for (const palette of ['warm','blue','teal','neutral']) for (const mode of ['light','dark']) for (const width of [560,880,1280]) {
    await page.setViewportSize({ width, height: 760 });
    await page.evaluate(({ locale,palette,mode }) => { fixture.state.locale=locale; fixture.theme(palette,mode); }, { locale,palette,mode });
    assert.equal(await page.locator("html").getAttribute("data-palette"), palette);
    for (const view of [overview,advanced]) {
      await view.click();
      const geometry = await page.evaluate(() => ({ overflow: document.documentElement.scrollWidth > innerWidth,
        contentOverflow: [...document.querySelectorAll('.local-workspace-content')].some(node => node.scrollWidth > node.clientWidth + 1),
        buttons: [...document.querySelectorAll('.home-page button')].filter(node => node.getClientRects().length && !node.closest('dialog')).map(node => ({ width: node.clientWidth, scroll: node.scrollWidth })) }));
      assert.equal(geometry.overflow, false, `${locale}/${palette}/${mode}/${width}: page overflow`);
      assert.equal(geometry.contentOverflow, false, `${locale}/${palette}/${mode}/${width}: content overflow`);
      assert.ok(geometry.buttons.every(b => b.width > 0 && b.scroll <= b.width + 1), `${locale}/${width}: clipped control`);
    }
    checks.push({ locale,palette,mode,width });
  }
  for (const locale of ['zh-CN','en','ja','ko']) {
    await page.setViewportSize({ width: 560, height: 760 });
    await page.evaluate(locale => { fixture.state.locale=locale; fixture.theme('blue','light'); }, locale);
    const expected = await page.evaluate(locale => fixture.observationHint(locale), locale);
    for (const [name, view] of [['overview',overview],['advanced',advanced]]) {
      await view.click();
      const heading = page.locator('.network-observation-heading');
      assert.equal(await heading.locator('p').count(), 0, `${locale}/${name}: explanation stays in help`);
      await heading.getByRole('button').click();
      await page.locator('[role="tooltip"]').waitFor();
      assert.equal(await page.locator('[role="tooltip"]').innerText(), expected, `${locale}/${name}: localized observation help`);
      await page.keyboard.press('Escape');
      await page.locator('.local-toolbar .refresh-button').focus();
      if (shots) await page.screenshot({ path: resolve(output, `${locale}-${name}.png`) });
    }
  }
  await page.evaluate(() => { fixture.state.locale='zh-CN'; fixture.theme('warm','light'); });
  await page.evaluate(() => {
    fixture.state.selected=['http','https'];
    fixture.state.environment.state='enabled';
    fixture.state.environment.entries[3].value='localhost,127.0.0.1,::1';
    fixture.state.environment.entries[0].value='http://127.0.0.1:10809';
    fixture.state.environment.matchesActiveProxy=true;
    fixture.state.environment.activeProxy.candidate=fixture.state.candidates[0];
    fixture.state.environment.activeProxy.selectedCandidateId=fixture.state.candidates[0].id;
  });
  await page.setViewportSize({ width: 880, height: 760 }); await overview.click();
  await page.waitForFunction(() => document.querySelector('.local-view-switch button')?.getAttribute('aria-pressed') === 'true');
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  if (shots) await page.screenshot({ path: resolve(output, 'overview.png') });
  await advanced.click();
  await page.waitForFunction(() => document.querySelector('.local-view-switch button:last-child')?.getAttribute('aria-pressed') === 'true');
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  if (shots) await page.screenshot({ path: resolve(output, 'advanced.png') });
  await page.setViewportSize({ width: 560, height: 760 }); await overview.click();
  await page.waitForFunction(() => document.querySelector('.local-view-switch button')?.getAttribute('aria-pressed') === 'true');
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  if (shots) await page.screenshot({ path: resolve(output, 'compact.png') });
  await page.setViewportSize({ width: 560, height: 420 });
  const scroller = page.locator('.local-workspace-content');
  await page.waitForFunction(() => {
    const node = document.querySelector('.local-workspace-content');
    return innerHeight === 420 && node.scrollHeight > node.clientHeight;
  });
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  await scroller.evaluate(node => { node.scrollTop = 0; });
  await scroller.focus();
  assert.equal(await scroller.evaluate(node => document.activeElement === node), true);
  await scroller.press('End');
  await page.waitForFunction(() => {
    const node = document.querySelector('.local-workspace-content');
    return node.scrollTop > 0 && node.scrollTop + node.clientHeight >= node.scrollHeight - 1;
  });
  assert.ok(await scroller.evaluate(node => node.scrollTop > 0), 'End reaches the bottom of the focused overview without a visible rail');
  await page.locator('.local-sync-action').click();
  await page.locator('.local-environment .environment-actions button').nth(1).click();
  await page.locator('.local-environment .environment-actions button').nth(2).click();
  assert.deepEqual(await page.evaluate(() => fixture.calls.slice(-3).map(c => c[0])), ['sync','disable','restore'], 'Reorganized actions retain their original events');
  await page.locator('.local-environment .environment-actions button').last().click();
  assert.equal(await page.evaluate(() => fixture.calls.at(-1)[0]), 'assistant', 'Application inspection follows the three environment actions');
  await page.evaluate(() => fixture.state.busy=true);
  assert.equal(await page.locator('.local-sync-action').isDisabled(), true);
  assert.equal(await page.locator('.local-environment .environment-actions button').nth(1).isDisabled(), true);
  await page.evaluate(() => fixture.state.busy=false);
  await advanced.click();
  await page.locator('.local-apply-choice').first().click();
  assert.deepEqual(await page.evaluate(() => fixture.calls.at(-1)), ['selectAndApply', 'a'], 'Explicit Select & apply button emits selectAndApply');
  await page.evaluate(() => { fixture.state.candidates[3].listening = true; });
  await page.locator('.local-candidate-list > li').nth(1).locator('.local-client-choice').click();
  assert.match(await page.locator('.local-candidate-list > li').first().innerText(), /Clash Verge Rev/, 'Selecting a lower client pins it to the top of the list');
  await page.locator('.local-candidate-list > li').nth(1).locator('.local-client-choice').click();
  assert.match(await page.locator('.local-candidate-list > li').first().innerText(), /v2rayN/, 'Switching back re-pins v2rayN to the top');
  await page.evaluate(() => { fixture.state.candidates[3].listening = false; });
  await page.evaluate(() => {
    fixture.state.environment.activeProxy.available=false;
    fixture.state.environment.activeProxy.candidate.listening=false;
    fixture.state.environment.activeProxy.recoveryReason="endpointChanged";
    fixture.state.environment.activeProxy.recoveryCandidate={ id: "a-new", clientName: "v2rayN", iconKey: "v2rayn", host: "127.0.0.1", port: 10810, protocol: "http", source: ["processListener"], confidence: "high", listening: true };
  });
  assert.match(await page.locator('.local-recovery-box').innerText(), /127\.0\.0\.1:10810/);
  assert.match(await page.locator('.local-environment').innerText(), /不可用/);
  await page.locator('.local-recovery-actions .primary-action').click();
  assert.deepEqual(await page.evaluate(() => fixture.calls.at(-1)), ['selectAndApply', 'a-new'], 'One-click recovery switches and applies new endpoint');
  await page.locator('.local-recovery-actions .secondary-action').first().click();
  assert.deepEqual(await page.evaluate(() => fixture.calls.at(-1)), ['select', 'a-new'], 'Secondary recovery action selects without applying');
  await page.evaluate(() => {
    fixture.state.environment.activeProxy.available=false;
    fixture.state.environment.activeProxy.candidate=fixture.state.candidates[0];
    fixture.state.environment.activeProxy.candidate.listening=false;
    fixture.state.environment.activeProxy.recoveryReason=null;
    fixture.state.environment.activeProxy.recoveryCandidate=null;
  });
  await page.evaluate(() => { fixture.state.environment.activeProxy.available=false; fixture.state.environment.activeProxy.candidate.listening=false; });
  await page.locator('.local-connectivity-trigger').click();
  assert.equal(await page.locator('.local-connectivity .secondary-action').isDisabled(), true);
  assert.match(await page.locator('.local-active').innerText(), /10809/);
  await page.evaluate(() => {
    fixture.state.connectivity.result = { state: "unknown", endpoint: { host: "127.0.0.1", port: 10809, protocol: "socks5" }, localListenerOk: true, protocolOk: false, targets: [], testedAt: new Date().toISOString(), totalDurationMs: 12 };
  });
  assert.match(await page.locator('.local-connectivity').innerText(), /协议不匹配/);
  await page.evaluate(() => { fixture.state.candidates=[]; fixture.state.environment.activeProxy.candidate=null; });
  assert.equal(await page.locator('.local-active').getByRole('button', { name: '手动配置' }).isVisible(), true);
  assert.equal(await page.evaluate(() => fixture.calls.filter(c => c[0] === 'test').length), 1, 'Expiry, view changes and unavailable state never start another test');
  assert.deepEqual(errors, []);
  writeFileSync(resolve(output,'results.json'), JSON.stringify({ checks, passed: true, evidence: 'Vue component fixture with synthetic data; no real environment writes or external tests' },null,2));
  console.log('Local UI passed: 192 locale/theme/width/view combinations; inline connectivity, advanced timing, integrated sync scope, endpoint selection, manual validation, expiry and unavailable state. Automatic scheduling is tested separately; synthetic component data only.');
} catch (error) {
  const page = browser.contexts().flatMap(context => context.pages())[0];
  if (page) await page.screenshot({ path: resolve(output, 'failure-local-proxy.png') }).catch(() => {});
  throw error;
} finally { await browser.close(); }
