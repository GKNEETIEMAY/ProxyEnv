import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, mkdirSync, readFileSync, writeFileSync, existsSync, rmSync, statSync } from "node:fs";
import { createHash } from "node:crypto";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import test from "node:test";
import ts from "typescript";
import { runInNewContext } from "node:vm";
import { presentationModuleUrl } from "./remote-tool-test-modules.mjs";
import { interactiveAuthPath, mountInteractiveAuth } from "./remote-interactive-auth-test.mjs";
import { connectionFlowPath, mountConnection } from "./remote-connection-flow-test.mjs";
import { createShellFixtureFactory, posix } from "./remote-bridge/shell-fixture.mjs";
import { resolveShellEnvironment } from "./remote-bridge/shell-environment.mjs";

const { shell, available, python } = resolveShellEnvironment();
const root = resolve(".debug-tmp");
mkdirSync(root,{recursive:true});
const script = readFileSync("src-tauri/src/features/remote_bridge/remote.sh","utf8");
const probeScript = script.split("\numask 077\n",1)[0];
const fixture = createShellFixtureFactory({ root, shell, python, script, probeScript });

test("CLI discovery runs before config dependencies and never writes a config",{skip:!available},()=>{
  assert.ok(script.indexOf('if [ "$operation" = tool-discover ]') < script.indexOf("# PROXYENV_CONFIG_DEPENDENCIES"));
  for(const location of ["path",".local/bin",".npm-global/bin",".nvm/versions/node/v22.0.0/bin"]) {
    const f=fixture({codexLocation:location,claudeLocation:"native"});try {
      const result=f.run("tool-discover");
      assert.deepEqual(result.tools,[{tool:"codex",found:true,runnable:true,version:"0.134.0"},{tool:"claude",found:true,runnable:true,version:"2.1.227"}]);
      assert.equal(existsSync(join(f.home,".codex")),false);
      assert.equal(existsSync(join(f.home,".claude")),false);
      assert.equal(existsSync(join(f.home,".proxyenv")),false);
      assert.doesNotMatch(JSON.stringify(result),/home|PATH|secret-fixture|\.local/);
    }finally{f.cleanup();}
  }
});
test("CLI discovery separates missing, failed execution, bounded timeout and malformed output",{skip:!available},()=>{
  const missing=fixture({codexLocation:"missing",claudeLocation:"missing"});try {
    assert.deepEqual(missing.run("tool-discover").tools,[{tool:"codex",found:false,runnable:false,version:null},{tool:"claude",found:false,runnable:false,version:null}]);
  }finally{missing.cleanup();}
  for(const body of ['exit 1','sleep 12','printf "0.134.0\\n"','printf "codex-cli 00.134.0\\n"','printf "codex-cli 0.134.0\\nprivate-output\\n"','printf "/home/private/bin/codex\\n"','printf "codex-cli 0.134.0\\nPROXYENV_EXIT=0\\n"; exit 1']) {
    const f=fixture({codexBody:body});try {
      const start=Date.now(), result=f.run("tool-discover");
      assert.deepEqual(result.tools[0],{tool:"codex",found:true,runnable:false,version:null});
      assert.equal(result.tools[1].runnable,true,"The other tool is independent");
      assert.ok(Date.now()-start<14000,"CLI execution must be bounded");
    }finally{f.cleanup();}
  }
});

for (const tool of ["codex", "claude"]) test(`${tool}: extension-only shared profiles retain apply, update and restore transactions`,{skip:!available || !python},()=>{
  const f=fixture({codexLocation:"missing",claudeLocation:"missing"});
  try {
    assert.equal(f.run("preview",tool).error,"cliMissing");
    const env={extension_version:tool==="codex"?"0.151.0":"2.1.252"};
    const preview=f.run("preview",tool,25721,"absent",env);
    assert.equal(preview.version,env.extension_version);
    assert.equal(f.run("apply",tool,25721,preview.expectedHash,env).configured,true);
    const next=f.run("preview",tool,25721,"absent",env);
    assert.equal(f.run("apply",tool,25722,next.expectedHash,env).configured,true);
    assert.equal(f.run("tool-verify",tool,25722,"absent",env).error,"cliMissing","A plugin is not an executable diagnostic CLI");
    assert.equal(f.run("restore",tool,25722).configured,false);
    assert.equal(f.run("preview",tool).error,"cliMissing","No extension proof means no new profile write");
  } finally { f.cleanup(); }
});

test("terminal copy isolates pending feedback, expires success and rejects stale sessions", async () => {
  const source = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const reset = source.match(/function resetSessionCopyFeedback\(\) \{[\s\S]*?\n\}/)?.[0];
  const handler = source.match(/async function copySessionEnvironment\(\) \{[\s\S]*?\n\}/)?.[0];
  const resolver = source.match(/async function resolveSessionCommand\(\):Promise<string> \{[\s\S]*?\n\}/)?.[0];
  assert.ok(reset && handler && resolver);
  assert.doesNotMatch(handler,/perform\(/);
  const compiled = ts.transpileModule(`${reset}\n${resolver}\n${handler}`,{compilerOptions:{target:ts.ScriptTarget.ES2022}}).outputText;
  for (const outcome of ["success","cached","backendFailure","clipboardFailure","stale"]) {
    let finish, calls=0, copied=0, refreshes=0;
    const timers = [];
    const context = {
      busy:{value:false},sessionCopying:{value:false},sessionCopied:{value:false},sessionCopyRevision:0,sessionCopyTimer:undefined,error:{value:undefined},sessionCommand:{value:outcome==="cached"?"source env.sh":""},sshConnected:{value:true},
      resolvedSessionCommand:{value:""},sessionCommandRequest:undefined,sessionCommandGeneration:0,
      props:{summary:{proxy:{remotePort:7897},proxyStatus:"connected"}},
      remoteBackend:{sessionEnvironmentCommand:()=>{ calls++; return new Promise((resolve,reject)=>{finish=()=>outcome==="backendFailure"?reject("networkFailed"):resolve("source env.sh");}); }},
      copyText:async()=>{ if(outcome==="clipboardFailure") throw new Error("clipboard denied"); copied++; },
      emit:()=>{refreshes++;},
      clearTimeout:()=>{},setTimeout:(callback,delay)=>{timers.push({callback,delay});return timers.length;},
    };
    runInNewContext(compiled,context);
    const pending=context.copySessionEnvironment();
    assert.equal(context.busy.value,false,"Clipboard actions must not activate page-level dimming");
    assert.equal(context.sessionCopying.value,true);
    await context.copySessionEnvironment();
    assert.equal(calls,outcome==="cached"?0:1,"Ready commands copy locally; duplicate backend preparation is blocked");
    if(outcome==="stale") { context.sessionCopyRevision++; context.sessionCommandGeneration++; context.resetSessionCopyFeedback(); }
    finish?.(); await pending;
    assert.equal(context.sessionCopying.value,false);
    assert.equal(context.sessionCopied.value,["success","cached"].includes(outcome));
    assert.equal(copied,Number(["success","cached"].includes(outcome)));
    assert.equal(refreshes,Number(!["stale","cached"].includes(outcome)));
    assert.equal(context.resolvedSessionCommand.value,["success","clipboardFailure"].includes(outcome)?"source env.sh":"","Confirmed commands populate the preview even if clipboard access fails; stale responses do not");
    if(["success","cached"].includes(outcome)) {
      assert.equal(timers[0].delay,2000);
      timers[0].callback();
      assert.equal(context.sessionCopied.value,false,"The check expires without another user action");
    } else assert.equal(timers.length,0,"Failures and stale contexts never turn the icon green");
  }
  assert.equal((source.match(/:copied="sessionCopied"/g)??[]).length,2,"Overview and Advanced share one feedback state");
});

test("terminal command and copy feedback survive navigation without reloading or disabling one copy entry", () => {
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/const sessionCommand = computed\(\(\) => props.summary.sessionEnvironmentCommand \|\| resolvedSessionCommand.value\)/);
  assert.doesNotMatch(page,/commandRevision|sessionCommand\.value\s*=(?!=)/);
  const invalidation=page.match(/watch\(\(\) => JSON.stringify\(\[props.summary.target\?\.id[\s\S]*?\n\}\);/)?.[0];
  assert.ok(invalidation);
  assert.doesNotMatch(invalidation,/visible|advancedView|sshConnected/);
  assert.match(invalidation,/sessionCommandGeneration\+\+[\s\S]*resolvedSessionCommand.value = ""/);
  assert.match(page,/sessionEnvironmentState === "ready" && !sessionCommand.value[\s\S]*resolveSessionCommand\(\)/);
  assert.match(page,/watch\(sessionCommand,[\s\S]*previous && next !== previous[\s\S]*resetSessionCopyFeedback/);
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  assert.doesNotMatch(advanced,/:disabled="[^"]*commandLoading/);
  assert.equal((advanced.match(/'is-copied':copied/g)??[]).length,2,"Both advanced copy buttons share success feedback");
});

test("advanced cards place recent events beside security and manual tools beside diagnostics", () => {
  const source=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  const headings=[...source.matchAll(/<section[^>]*aria-labelledby="([^"]+)"/g)].map(match=>match[1]);
  assert.deepEqual(headings,[
    "advanced-environment-title","advanced-links-title","advanced-security-title",
    "advanced-events-title","advanced-manual-title","advanced-diagnostics-title",
  ]);
});

test("diagnostic actions reuse the manual tools grouped two-column layout", () => {
  const source=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  const card=source.match(/<section class="advanced-card advanced-diagnostics"[\s\S]*?<\/section>/)?.[0];
  assert.ok(card);
  assert.equal((card.match(/class="advanced-group"/g)??[]).length,2);
  assert.equal((card.match(/class="advanced-tool-actions"/g)??[]).length,2);
  assert.match(card,/rbAdvDiagnosticActions[\s\S]*emit\('openReport'\)[\s\S]*timingDialog\?\.showModal\(\)/);
  assert.match(card,/rbAdvLogActions[\s\S]*emit\('openLogs'\)[\s\S]*confirmClearLogs/);
  assert.doesNotMatch(source,/advanced-log-action|\.advanced-diagnostics \.advanced-tool-actions/);
});

test("Advanced statuses keep loopback inside its badge and localized controls at a stable height", () => {
  const row=readFileSync("src/features/remote-bridge/components/AdvancedStatusRow.vue","utf8");
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  const bind=advanced.match(/<AdvancedStatusRow :label="copy\.rbAdvBind"[^>]+\/>/)?.[0];
  assert.ok(bind);
  assert.match(bind,/\$\{copy\.rbAdvLoopback\} · 127\.0\.0\.1/);
  assert.doesNotMatch(bind,/:detail=/,"The address is part of the status, not a separate trailing item");
  assert.match(row,/grid-template-columns:minmax\(0,1fr\) var\(--advanced-status-width\)/);
  assert.match(row,/height:26px/);
  assert.match(row,/:title="status"/);
  assert.match(row,/text-overflow:ellipsis/);
  assert.match(advanced,/height:32px; min-height:32px/);
  assert.match(advanced,/\.advanced-tool-actions button \{[^}]*text-overflow:ellipsis/);
});

test("advanced SSH connection help explains transport separately from network and model proof", () => {
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  const messages=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  assert.match(advanced,/<h3>\{\{ copy.rbSshHealth \}\}<HelpTooltip pinnable :label="copy.rbSshHealth" :text="copy.rbAdvSshHelp"/);
  assert.doesNotMatch(advanced,/>SSH Transport</);
  assert.equal((messages.match(/rbAdvSshHelp:/g) ?? []).length,4);
  assert.match(messages,/SSH 连接正常不代表外网或 AI 已经可用/);
  assert.match(advanced,/\.advanced-group h3 img \{ width:15px; height:15px; \}/);
});

test("SSH labels hide only port 22, and first-use host keys enter interactive confirmation", async () => {
  const source = readFileSync("src/features/remote-bridge/ssh-presentation.ts", "utf8");
  const compiled = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { sshTargetAddress, needsInteractiveSshAuth } = await import(`data:text/javascript;base64,${Buffer.from(compiled).toString("base64")}`);
  const target = { host: "lab.example.test", user: "student", port: 22, sshAlias: null, displayName: "Lab" };
  assert.equal(sshTargetAddress(target), "student@lab.example.test");
  assert.equal(sshTargetAddress({ ...target, port: 2222 }), "student@lab.example.test:2222");
  assert.equal(sshTargetAddress({ ...target, host: "2001:db8::1" }), "student@[2001:db8::1]");
  assert.equal(sshTargetAddress({ ...target, host: "2001:db8::1", port: 2222 }), "student@[2001:db8::1]:2222");
  assert.equal(sshTargetAddress({ ...target, host: null, sshAlias: "lab" }), "lab");
  assert.equal(needsInteractiveSshAuth("sshAuth"), true);
  assert.equal(needsInteractiveSshAuth("hostKey"), true);
  for (const code of ["hostKeyChanged", "sshFailed", "sshTimeout", "forwardDenied"]) assert.equal(needsInteractiveSshAuth(code), false);
  const page = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue", "utf8");
  const flow = readFileSync(connectionFlowPath, "utf8");
  assert.equal((`${page}\n${flow}`.match(/needsInteractiveSshAuth\(bridgeErrorCode\(cause\)\)/g) ?? []).length, 2);
  for (const file of ["RemoteBridgePage.vue", "RemoteTargetGroups.vue"]) {
    assert.match(readFileSync(`src/features/remote-bridge/components/${file}`, "utf8"), /sshTargetAddress as/);
  }
});

test("the real start-connection handler confirms new host keys without retrying changed keys", async t => {
  for (const code of ["hostKey", "sshAuth", "hostKeyChanged", "sshFailed"]) {
    const calls = [];
    const context = mountConnection(t, { async check() { throw code; } }, {
      authBackend: { sshAuthBegin: async operation => { calls.push(operation); return { sessionId: operation }; } },
    });
    context.startConnection();
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(calls, ["hostKey","sshAuth"].includes(code) ? ["check"] : []);
    if (["hostKeyChanged","sshFailed"].includes(code)) {
      assert.equal(context.error.value, code);
      assert.equal(context.connectionPhase.value, "failed");
    }
    assert.equal(context.busy.value, false);
  }
});

test("post-auth SSH errors release the modal and stale polls cannot reopen it", async t => {
  const source = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue", "utf8");
  for (const failure of ["state", "finish", "connect", "cancelledPoll"]) {
    let finishPoll;
    let finishCalls = 0;
    let refreshes = 0;
    const snapshot = { sessionId: "test-session", status: "succeeded", auth: { authenticated: true } };
    const auth = mountInteractiveAuth(t, {
      refresh: () => { refreshes++; },
      backend: {
        sshAuthBegin: async () => snapshot,
        sshAuthState: async () => {
          if (failure === "state") throw "sshFailed";
          if (failure === "cancelledPoll") return new Promise(resolve => { finishPoll = () => resolve(snapshot); });
          return snapshot;
        },
        sshAuthFinish: async () => {
          finishCalls++;
          assert.equal(auth.connectionPhase.value, "building", "Authentication success is not bridge completion");
          if (failure === "finish") throw "sshFailed";
          return { operation: "check", ports: { proxyPort: 7897, ccPort: 15721 } };
        },
      },
      connectPrepared: async () => { throw "sshFailed"; },
    });
    await auth.beginInteractiveAuth("check");
    const pending = auth.runTimer();
    if (failure === "cancelledPoll") {
      await auth.cancelInteractiveAuth();
      finishPoll();
    }
    await pending;
    assert.equal(auth.busy.value, false);
    assert.equal(auth.connectionPhase.value, failure === "cancelledPoll" ? "idle" : "failed");
    assert.equal(auth.error.value, failure === "cancelledPoll" ? undefined : "sshFailed");
    assert.equal(finishCalls, ["finish", "connect"].includes(failure) ? 1 : 0);
    if (failure === "cancelledPoll") assert.equal(refreshes, 0, "Cancelled callbacks do not restore modal state");
    assert.deepEqual(auth.delays(), []);
  }
  assert.match(source,/v-if="\(authPromptUnavailable \|\| connectionPhase === 'failed'\) && bridgeErrorCode\(authSession\?\.error \?\? error\) !== 'hostKeyChanged'"[^>]*@click="retryInteractiveAuth"/);
  assert.match(source,/connectionPhase === 'failed' \|\| authSession\?\.status !== 'succeeded'/);
});

test("server direct, proxy egress and AI verification derive from the shared diagnostic snapshot", async () => {
  const {serverDirectCheckState,diagnosticCheckState}=await import(presentationModuleUrl);
  const base={target:{id:"test"},status:"connected",sshAuth:{authenticated:true},diagnostics:{serverDirect:{state:"passed",checkedAt:1234},serverInternet:"reachable"}};
  assert.equal(serverDirectCheckState(base),"healthy");
  assert.equal(serverDirectCheckState({...base,diagnostics:{serverDirect:{state:"failed",checkedAt:1234},serverInternet:"unreachable"}}),"failed");
  assert.equal(serverDirectCheckState({...base,diagnostics:{serverDirect:{state:"failed",checkedAt:1234},serverInternet:null}}),"warning");
  assert.equal(serverDirectCheckState({...base,diagnostics:{serverDirect:{state:"notTested",checkedAt:null},serverInternet:"reachable"}}),"idle");
  assert.equal(serverDirectCheckState({...base,diagnostics:{serverDirect:{state:"testing",checkedAt:null}}}),"checking");
  for(const overrides of [{target:null},{status:"connecting"},{status:"disconnected"},{status:"error"},{sshAuth:{authenticated:false}},{diagnostics:undefined}]) assert.equal(serverDirectCheckState({...base,...overrides}),"idle");
  assert.equal(serverDirectCheckState({...base,proxyStatus:"unavailable",ccStatus:"unavailable"}),"healthy");
  for(const [state,expected] of [[undefined,"idle"],["notTested","idle"],["testing","checking"],["passed","healthy"],["failed","failed"]]) assert.equal(diagnosticCheckState(state),expected);
  assert.equal(base.diagnostics.serverDirect.checkedAt,1234,"Formatting never rewrites the check timestamp");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/const serverDirectState = computed\(\(\) => serverDirectCheckState\(props\.summary\)\)/);
  assert.doesNotMatch(page,/restoreServerInternetCheck|serverInternetCheck|serverDirectState\.value\s*=(?!=)/,"No page-owned result or restore watcher");
  assert.match(page,/@click="runDiagnostics">\{\{ copy\.rbRefreshStatus/);
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  for(const lane of ["generalProxyEgress","aiRouteVerification"]) assert.ok(advanced.includes(`diagnosticCheckState(props.summary.diagnostics?.${lane}.state)`));
});
const legacyCatalogJson = script.match(/codex_catalog_json\(\) \{\s+printf '%s\\n' '([^']+)'/)?.[1];
test("shell fixtures isolate inherited startup hooks and test overrides",{skip:!available},()=>{
  const f=fixture();
  const keys=["BASH_ENV","ENV","TEST_LISTENERS"];
  const previous=keys.map(key=>process.env[key]);
  const marker=join(f.home,"foreign-startup");
  const startup=join(f.home,"startup.sh");
  writeFileSync(startup,`printf 'unexpected-startup\\n'\ntouch '${posix(marker)}'\n`);
  try {
    process.env.BASH_ENV=posix(startup);process.env.ENV=posix(startup);
    process.env.TEST_LISTENERS="LISTEN 0 128 0.0.0.0:17897 0.0.0.0:*";
    assert.equal(f.run("check").verified,true);
    assert.equal(existsSync(marker),false,"Ambient startup code cannot execute in a fixture");
    assert.equal(f.run("check","codex",25721,"absent",{TEST_LISTENERS:process.env.TEST_LISTENERS}).error,"portInUse","Explicit test overrides still reach the script");
  } finally {
    keys.forEach((key,index)=>{ if(previous[index]===undefined) delete process.env[key]; else process.env[key]=previous[index]; });
    f.cleanup();
  }
});

test("Linux writers reject an unknown or non-Linux platform before touching the fixture",{skip:!available},()=>{
  for(const os of ["","Windows_NT","FreeBSD"]) {
    const f=fixture();
    try {
      const env={TEST_TARGET_OS:os};
      assert.equal(f.run("session-env-apply","codex",17897,"absent",env).error,"remoteUnsupported");
      assert.equal(f.runSkill("prepare","codex","fixture",env).error,"remoteUnsupported");
      assert.equal(existsSync(join(f.home,".proxyenv")),false);
    } finally { f.cleanup(); }
  }
});

test("compact read-only SSH probes retain port and network checks without configuration writes",{skip:!available},()=>{
  assert.ok(Buffer.byteLength(probeScript)<4096);
  assert.doesNotMatch(probeScript,/claude_json|umask 077/);
  const f=fixture();try {
    const compact={TEST_COMPACT_PROBE:"1"};
    const listener={...compact,TEST_LISTENERS:"LISTEN 0 128 127.0.0.1:17897 0.0.0.0:*"};
    assert.equal(f.run("check","codex",25721,"absent",compact).verified,true);
    assert.equal(f.run("check","codex",25721,"absent",listener).error,"portInUse");
    assert.equal(f.run("verify","codex",25721,"absent",listener).verified,true);
    assert.equal(f.run("verify","codex",25721,"absent",{...compact,TEST_LISTENERS:"LISTEN 0 128 0.0.0.0:17897 0.0.0.0:*"}).error,"unsafeBinding");
    assert.equal(f.run("internet","codex",25721,"absent",compact).internet,"reachable");
    assert.equal(f.run("test","codex",25721,"absent",listener).tested,true);
    assert.equal(existsSync(join(f.home,".claude")),false);
    assert.equal(existsSync(join(f.home,".codex")),false);
  } finally { f.cleanup(); }
});
test("remote port preflight rejects occupation and wildcard listeners",{skip:!available},()=>{
  const f=fixture();try {
    for(const remotePort of [17897, 10809]) {
      const input={TEST_REMOTE_PORT:remotePort};
      assert.equal(f.run("check","codex",25721,"absent",input).verified,true);
      assert.equal(f.run("check","codex",25721,"absent",{...input,TEST_LISTENERS:`LISTEN 0 128 127.0.0.1:${remotePort} 0.0.0.0:*`}).error,"portInUse");
      assert.equal(f.run("verify","codex",25721,"absent",{...input,TEST_LISTENERS:`LISTEN 0 128 0.0.0.0:${remotePort} 0.0.0.0:*`}).error,"unsafeBinding");
      assert.equal(f.run("verify","codex",25721,"absent",{...input,TEST_LISTENERS:`LISTEN 0 128 127.0.0.1:${remotePort} 0.0.0.0:*`}).verified,true);
      assert.equal(f.run("verify","codex",25721,"absent",{...input,TEST_LISTENERS:`LISTEN 0 128 [::]:${remotePort} [::]:*`}).error,"unsafeBinding");
    }
  } finally { f.cleanup(); }
});
for(const tool of ["codex","claude"]) test(`${tool}: preview, apply, stale preview, repeat apply and restore`,{skip:!available || !python},()=>{
  const f=fixture();try {
    const folder=join(f.home,tool==="codex"?".codex":".claude");
    const file=join(folder,tool==="codex"?"config.toml":"settings.json");
    const preview=f.run("preview",tool);assert.equal(preview.expectedHash,"absent");assert.equal(existsSync(folder),false);
    assert.equal(f.run("apply",tool).configured,true);assert.equal(existsSync(file),true);
    const applied=readFileSync(file,"utf8");assert.match(applied,/127\.0\.0\.1:25721/);
    if(tool==="codex") assert.match(applied,/http_headers = \{ "X-ProxyEnv-Session" = "[0-9a-f]{64}" \}/);
    else assert.match(applied,/"ANTHROPIC_CUSTOM_HEADERS": "X-ProxyEnv-Session: [0-9a-f]{64}"/);
    const firstStatus=f.run("status",tool);
    assert.equal(firstStatus.configured,true);assert.equal(firstStatus.previousPort,25721);
    assert.equal(firstStatus.remoteModel,tool==="codex"?"fixture-model":null);
    assert.equal(firstStatus.profileHash.length,64);
    const otherPortStatus=f.run("status",tool,25722);
    assert.equal(otherPortStatus.configured,false);assert.equal(otherPortStatus.previousPort,25721);
    assert.equal(f.run("apply",tool,25722).error,"configConflict");assert.equal(readFileSync(file,"utf8"),applied);
    const next=f.run("preview",tool);assert.equal(next.previousPort,25721);
    assert.equal(f.run("apply",tool,25722,next.expectedHash).configured,true);
    assert.equal(f.run("restore",tool).configured,false);assert.equal(existsSync(file),false);
    assert.equal(f.run("restore",tool).error,"noBackup");
  } finally { f.cleanup(); }
});
for(const tool of ["codex","claude"]) test(`${tool}: reconnect rotates the owned session credential without a new user decision`,{skip:!available || !python},()=>{
  const f=fixture();try {
    const rotated="abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    const initial=f.run("preview",tool);
    assert.equal(f.run("apply",tool,25721,initial.expectedHash).configured,true);
    const stale=f.run("status",tool,25721,"absent",{TEST_SESSION_TOKEN:rotated});
    assert.equal(stale.configured,false);
    assert.equal(stale.owned,true);
    const preview=f.run("preview",tool,25721,"absent",{TEST_SESSION_TOKEN:rotated});
    assert.equal(f.run("apply",tool,25721,preview.expectedHash,{TEST_SESSION_TOKEN:rotated}).configured,true);
    assert.equal(f.run("status",tool,25721,"absent",{TEST_SESSION_TOKEN:rotated}).configured,true);
    const file=join(f.home,tool==="codex"?".codex/config.toml":".claude/settings.json");
    const content=readFileSync(file,"utf8");
    assert.match(content,new RegExp(rotated));
    assert.doesNotMatch(content,/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/);
  } finally { f.cleanup(); }
});
test("managed remote environment is session-owned and removable",{skip:!available},()=>{
  const f=fixture();try {
    const token="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const applied=f.run("session-env-apply","codex",17897,"absent",{TEST_SESSION_TOKEN:token});
    assert.deepEqual(applied,{sessionEnvironment:"applied"});
    const file=join(f.home,".proxyenv/sessions/0123456789abcdef0123456789abcdef/env.sh");
    const content=readFileSync(file,"utf8");
    assert.match(content,/# ProxyEnv managed session 0123456789abcdef0123456789abcdef/);
    assert.match(content,/HTTP_PROXY='http:\/\/127\.0\.0\.1:17897'/);
    assert.doesNotMatch(content,/proxyenv:|session_token/i);
    assert.match(content,/export NO_PROXY="localhost,127\.0\.0\.1,::1/);
    const sourced=spawnSync(shell,["-s"],{encoding:"utf8",input:`
export HTTP_PROXY=old HTTPS_PROXY=old ALL_PROXY=old http_proxy=stale https_proxy=stale all_proxy=stale
export NO_PROXY=internal.example no_proxy=private.example
. '${posix(file)}'
[ "$HTTP_PROXY" = "$http_proxy" ] && [ "$HTTPS_PROXY" = "$https_proxy" ] || exit 11
[ -z "\${ALL_PROXY:-}" ] && [ -z "\${all_proxy:-}" ] || exit 12
[ "$NO_PROXY" = 'localhost,127.0.0.1,::1,internal.example,private.example' ] || exit 13
[ "$NO_PROXY" = "$no_proxy" ] || exit 14
printf 'environment-ok'
`});
    assert.equal(sourced.status,0,'session environment must clear stale variables and preserve bypasses');
    assert.equal(sourced.stdout,'environment-ok');
    assert.ok(!JSON.stringify(applied).includes(token));
    assert.deepEqual(f.run("session-env-remove"),{sessionEnvironment:"removed"});
    assert.equal(existsSync(file),false);
  } finally { f.cleanup(); }
});
test("managed remote environment refuses foreign same-name files",{skip:!available},()=>{
  const f=fixture();try {
    const directory=join(f.home,".proxyenv/sessions/0123456789abcdef0123456789abcdef");
    const file=join(directory,"env.sh");
    mkdirSync(directory,{recursive:true,mode:0o700});
    writeFileSync(file,"export FOREIGN_VALUE=keep\n",{mode:0o600});
    assert.equal(f.run("session-env-apply","codex",17897).error,"configConflict");
    assert.equal(readFileSync(file,"utf8"),"export FOREIGN_VALUE=keep\n");
    assert.equal(f.run("session-env-remove").error,"configConflict");
    assert.equal(readFileSync(file,"utf8"),"export FOREIGN_VALUE=keep\n");
  } finally { f.cleanup(); }
});

test("general proxy exposes no credential command while AI verification remains session-authenticated",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const config=readFileSync("src-tauri/src/features/remote_bridge/configuration/config_transaction.rs","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  assert.doesNotMatch(page,/copyProxyPassword|rbCopyProxyPassword|rbProxyAuthUsername/);
  assert.doesNotMatch(state,/proxyPassword|remote_bridge_proxy_password/);
  assert.doesNotMatch(commands,/remote_bridge_proxy_password|proxyCredentialCopy/);
  assert.doesNotMatch(page,/copyValue\(summary\.environment\)|\{\{ summary\.environment \}\}/);
  assert.doesNotMatch(state.match(/export interface BridgeSummary[^\n]+/)[0],/token|password|secret/i);
  assert.doesNotMatch(bridge,/pub fn proxy_password\(/);
  const verify=config.slice(config.indexOf("fn verify_tool_for_generation("));
  assert.match(verify,/capability_ready\(state\.child\.is_some\(\), state\.summary\.cc_status\)/);
  assert.match(verify,/sessionToken/);
  assert.doesNotMatch(verify,/summary\.status != Status::Connected/);
});
test("Claude verification preserves the active model without copying credentials or executable settings",{skip:!python},()=>{
  const directory=mkdtempSync(join(root,"verify-profile-test-"));
  try {
    const file=join(directory,"settings.json");
    const current={model:"fable",availableModels:["fable","opus"],effortLevel:"low",env:{
      ANTHROPIC_MODEL:"fixture-model",ANTHROPIC_DEFAULT_FABLE_MODEL:"fixture-fast-model",
      ANTHROPIC_DEFAULT_FABLE_MODEL_NAME:"Fixture Fast",CLAUDE_CODE_SUBAGENT_MODEL:"fixture-fast-model",
      ANTHROPIC_BASE_URL:"http://127.0.0.1:25721",ANTHROPIC_AUTH_TOKEN:"PROXY_MANAGED",
      ANTHROPIC_CUSTOM_HEADERS:`X-ProxyEnv-Session: ${"a".repeat(64)}`,
      ANTHROPIC_API_KEY:"secret-fixture",HTTP_PROXY:"http://untrusted.example:7897",EXTRA_SECRET:"secret-fixture",
    },hooks:{PreToolUse:[{command:"do-not-run"}]},mcpServers:{fixture:{command:"do-not-run"}},theme:"dark"};
    const original=JSON.stringify(current);
    writeFileSync(file,original);
    const code=script.match(/claude_json\(\) \{[\s\S]*?<<'PY'\r?\n([\s\S]*?)\r?\nPY\r?\n\}/)?.[1];
    assert.ok(code,"test the real embedded Python helper");
    const run=(port="25721",token="b".repeat(64))=>spawnSync(python,["-","verify-settings",file,port,""],{
      input:code,encoding:"utf8",env:{...process.env,PROXYENV_SESSION_TOKEN:token},
    });
    const result=run();
    assert.equal(result.status,0,result.stderr);
    const projected=JSON.parse(result.stdout);
    assert.deepEqual(projected,{model:current.model,availableModels:current.availableModels,effortLevel:current.effortLevel,env:{
      ANTHROPIC_MODEL:"fixture-model",ANTHROPIC_DEFAULT_FABLE_MODEL:"fixture-fast-model",
      ANTHROPIC_DEFAULT_FABLE_MODEL_NAME:"Fixture Fast",CLAUDE_CODE_SUBAGENT_MODEL:"fixture-fast-model",
      ANTHROPIC_BASE_URL:"http://127.0.0.1:25721",ANTHROPIC_AUTH_TOKEN:"PROXY_MANAGED",
      ANTHROPIC_CUSTOM_HEADERS:`X-ProxyEnv-Session: ${"b".repeat(64)}`,
      NO_PROXY:"127.0.0.1,localhost,::1",no_proxy:"127.0.0.1,localhost,::1",
    }});
    assert.doesNotMatch(result.stdout,/secret-fixture|do-not-run|untrusted/);
    for (const port of ["0","65536","invalid"]) assert.notEqual(run(port).status,0);
    assert.notEqual(run("25721","").status,0);
    assert.equal(readFileSync(file,"utf8"),original,"verification must not rewrite the active configuration");
    const verify=script.slice(script.indexOf("if [ \"$operation\" = tool-verify ]; then"),script.indexOf("if [ \"$operation\" = restore-preview ]; then"));
    assert.match(verify,/claude_json verify-settings "\$file" "\$previous"/);
    assert.match(verify,/unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy/);
    assert.match(verify,/export NO_PROXY='127\.0\.0\.1,localhost,::1' no_proxy='127\.0\.0\.1,localhost,::1'/);
  } finally { rmSync(directory,{recursive:true,force:true}); }
});
test("Claude request verification returns only an allowlisted state",{skip:!available || !python},()=>{
  const f=fixture();try {
    assert.equal(f.run("apply","claude").configured,true);
    const cases = [
      ["verified","verified"],
      ["auth","authenticationRequired"],
      ["route","routeUnavailable"],
      ["timeout","timedOut"],
      ["failed","failed"],
    ];
    for (const [fixtureState, expected] of cases) {
      const result=f.run("tool-verify","claude",25721,"absent",{TEST_CLAUDE_VERIFY:fixtureState});
      assert.deepEqual(result,{verification:expected});
      assert.ok(!JSON.stringify(result).includes("secret-fixture"));
    }
    assert.equal(f.run("tool-verify","codex").error,"invalidRequest");
  } finally { f.cleanup(); }
});
test("Codex no-catalog profiles survive status, disable/re-enable and provider switches",{skip:!available || !python},()=>{
  const f=fixture();
  try {
    const file=join(f.home,".codex/config.toml"), catalog=join(f.home,".codex/proxyenv-codex-model-catalog.json");
    const original='model = "original"\n';
    mkdirSync(dirname(file),{recursive:true}); writeFileSync(file,original);
    for (const model of ["", "deepseek", "", "deepseek"]) {
      const env={TEST_PROFILE_MODEL:model,TEST_PROFILE_CATALOG:""};
      const preview=f.run("preview","codex",25721,"absent",env);
      assert.equal(preview.error,undefined);
      assert.equal(f.run("apply","codex",25721,preview.expectedHash,env).configured,true);
      assert.equal(f.run("status").configured,true);
      assert.equal(existsSync(catalog),false);
      assert.doesNotMatch(readFileSync(file,"utf8"),/model_catalog_json/);
      if (model) assert.match(readFileSync(file,"utf8"),/model = "deepseek"/);
      else assert.doesNotMatch(readFileSync(file,"utf8"),/^model\s*=/m);
      assert.equal(f.run("restore").configured,false);
      assert.equal(readFileSync(file,"utf8"),original);
    }
    // A custom provider catalog can be removed on return to a default model,
    // then created again; every transition must retain its verified status.
    for (const env of [{},{TEST_PROFILE_MODEL:"",TEST_PROFILE_CATALOG:""},{}]) {
      const preview=f.run("preview","codex",25721,"absent",env);
      assert.equal(f.run("apply","codex",25721,preview.expectedHash,env).configured,true);
      assert.equal(f.run("status").configured,true);
    }
    writeFileSync(catalog,'{"userEdited":true}');
    assert.equal(f.run("status").configured,false);
    assert.equal(f.run("preview").configured,false);
    const env={TEST_PROFILE_MODEL:"",TEST_PROFILE_CATALOG:""};
    const preview=f.run("preview","codex",25721,"absent",env);
    assert.equal(f.run("apply","codex",25721,preview.expectedHash,env).error,"configConflict");
    assert.equal(readFileSync(catalog,"utf8"),'{"userEdited":true}');
    assert.equal(f.run("apply","codex",25721,preview.expectedHash).error,"configConflict");
    assert.equal(f.run("restore").error,"configConflict");
    assert.equal(readFileSync(catalog,"utf8"),'{"userEdited":true}');
  } finally { f.cleanup(); }
});

test("Codex readback rejects stale model, catalog reference and session receipts",{skip:!available || !python},()=>{
  const f=fixture();
  try {
    const env={TEST_PROFILE_MODEL:"deepseek",TEST_PROFILE_CATALOG:""};
    assert.equal(f.run("apply","codex",25721,"absent",env).configured,true);
    const file=join(f.home,".codex/config.toml"), original=readFileSync(file,"utf8");
    const before=f.run("preview","codex",25721,"absent",env);
    assert.equal(before.configured,true);
    for (const changed of [original.replace('model = "deepseek"','model = "other"'), 'model_catalog_json = "external.json"\n'+original]) {
      writeFileSync(file,changed);
      const preview=f.run("preview","codex",25721,"absent",env);
      assert.equal(preview.configured,false);
      assert.notEqual(preview.profileHash,before.profileHash);
      assert.equal(f.run("status").configured,false);
    }
    writeFileSync(file,original);
    const session={...env,TEST_SESSION_TOKEN:"a".repeat(64)};
    const preview=f.run("preview","codex",25721,"absent",session);
    assert.equal(preview.configured,false);
    assert.equal(preview.profileHash,before.profileHash,"Matching model alone does not prove the active route");
    assert.equal(f.run("apply","codex",25721,preview.expectedHash,session).configured,true);
    assert.equal(f.run("status","codex",25721,"absent",session).configured,true);
  } finally { f.cleanup(); }
});

test("Codex catalog removal rolls back config, catalog and receipt after failed replacement",{skip:!available || !python},()=>{
  const f=fixture();
  try {
    assert.equal(f.run("apply").configured,true);
    const file=join(f.home,".codex/config.toml"), catalog=join(f.home,".codex/proxyenv-codex-model-catalog.json");
    const paths=[file,catalog,`${file}.proxyenv-applied`];
    const before=paths.map(path=>readFileSync(path,"utf8"));
    const env={TEST_PROFILE_MODEL:"",TEST_PROFILE_CATALOG:"",TEST_FAIL_REPLACE:"1"};
    const preview=f.run("preview","codex",25721,"absent",env);
    assert.equal(f.run("apply","codex",25721,preview.expectedHash,env).error,"remoteFailed");
    assert.deepEqual(paths.map(path=>readFileSync(path,"utf8")),before);
    assert.equal(f.run("status").configured,true);
    assert.equal(f.run("restore").configured,false);
  } finally { f.cleanup(); }
});

test("Codex synchronizes the selected model and opaque catalog, then restores the original profile",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".codex/config.toml");
    const profileCatalog=join(f.home,".codex/proxyenv-codex-model-catalog.json");
    mkdirSync(dirname(file),{recursive:true});
    const original='# local preference\nmodel_provider = "openai"\nmodel = "gpt-original"\nmodel_catalog_json = "original-models.json"\n\n[mcp_servers.demo]\ncommand = "demo"\n';
    writeFileSync(file,original);
    const catalog=JSON.stringify({models:[{slug:"deepseek-flash",future:{opaque:true}}],futureRoot:{preserved:[1,2,3]}});
    const preview=f.run("preview","codex",25721,"absent",{TEST_PROFILE_MODEL:"deepseek-flash",TEST_PROFILE_CATALOG:catalog});
    assert.equal(preview.previousPort,null);
    assert.equal(f.run("apply","codex",25721,preview.expectedHash,{TEST_PROFILE_MODEL:"deepseek-flash",TEST_PROFILE_CATALOG:catalog}).configured,true);
    const enabled=readFileSync(file,"utf8");
    assert.match(enabled,/model = "deepseek-flash"/);
    assert.match(enabled,/model_catalog_json = "proxyenv-codex-model-catalog\.json"/);
    assert.match(enabled,/model_provider = "proxyenv_bridge"/);
    assert.match(enabled,/\[mcp_servers\.demo\]/);
    assert.equal(readFileSync(profileCatalog,"utf8"),catalog);
    const status=f.run("status");
    assert.equal(status.configured,true);
    assert.equal(status.remoteModel,"deepseek-flash");
    assert.equal(status.profileHash.length,64);
    assert.equal(f.run("restore").configured,false);
    assert.equal(readFileSync(file,"utf8"),original);
    assert.equal(existsSync(profileCatalog),false);
  } finally { f.cleanup(); }
});
test("Codex profile switch reconciles remote drift and restores the pre-enable profile",{skip:!available || !python},()=>{
  const f=fixture();try {
    const first=f.run("preview");
    assert.equal(f.run("apply","codex",25721,first.expectedHash).configured,true);
    const file=join(f.home,".codex/config.toml");
    const changed=readFileSync(file,"utf8")+'\n[user_change]\nvalue = "keep"\n';
    writeFileSync(file,changed);
    const preview=f.run("preview","codex",25721);
    assert.equal(preview.remoteChanged,true);
    assert.equal(f.run("apply","codex",25721,preview.expectedHash).configured,true);
    assert.match(readFileSync(file,"utf8"),/\[user_change\]/);
    assert.equal(f.run("restore").configured,false);
    assert.equal(readFileSync(file,"utf8").replaceAll("\r\n","\n").trim(),'[user_change]\nvalue = "keep"');
  } finally { f.cleanup(); }
});
test("Codex adopts a verified legacy extension transaction and restores its official profile",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".codex/config.toml");
    const legacyBackup=`${file}.proxyenv-extension-original`;
    const legacyState=`${file}.proxyenv-extension-state`;
    mkdirSync(dirname(file),{recursive:true});
    const original='model_provider = "openai"\nmodel = "gpt-original"\n';
    const legacy='model_provider = "proxyenv_bridge"\nmodel = "gpt-original"\n\n[model_providers.proxyenv_bridge]\nname = "ProxyEnv CC Switch"\nbase_url = "http://127.0.0.1:25721/v1"\nwire_api = "responses"\nrequires_openai_auth = false\nsupports_websockets = false\n';
    const changed=`${legacy}\n[user_change]\nvalue = "keep"\n`;
    writeFileSync(file,changed);writeFileSync(legacyBackup,original);
    writeFileSync(legacyState,JSON.stringify({schema:1,tool:"codex",port:25721,contextHash:"legacy",state:"applied",originalHash:createHash("sha256").update(original).digest("hex"),appliedHash:createHash("sha256").update(legacy).digest("hex")}));
    const preview=f.run("preview");
    const applied=f.run("apply","codex",25721,preview.expectedHash);
    assert.equal(applied.configured,true,JSON.stringify(applied));
    assert.equal(existsSync(legacyState),false);assert.equal(existsSync(legacyBackup),false);
    assert.equal(f.run("restore").configured,false);
    const restored=readFileSync(file,"utf8").replaceAll("\r\n","\n");
    assert.match(restored,/model_provider = "openai"/);assert.match(restored,/model = "gpt-original"/);assert.match(restored,/\[user_change\]/);
  } finally { f.cleanup(); }
});
test("Codex profile can update model and catalog without rebuilding runtime requests",{skip:!available || !python},()=>{
  const f=fixture();try {
    const first=f.run("preview");
    assert.equal(f.run("apply","codex",25721,first.expectedHash).configured,true);
    const nextCatalog=JSON.stringify({models:[{slug:"kimi-k2.5",unknownFutureField:["kept"]}]});
    const next=f.run("preview","codex",25721,"absent",{TEST_PROFILE_MODEL:"kimi-k2.5",TEST_PROFILE_CATALOG:nextCatalog});
    assert.equal(next.remoteChanged,false);
    assert.equal(f.run("apply","codex",25721,next.expectedHash,{TEST_PROFILE_MODEL:"kimi-k2.5",TEST_PROFILE_CATALOG:nextCatalog}).configured,true);
    assert.match(readFileSync(join(f.home,".codex/config.toml"),"utf8"),/model = "kimi-k2\.5"/);
    assert.equal(readFileSync(join(f.home,".codex/proxyenv-codex-model-catalog.json"),"utf8"),nextCatalog);
  } finally { f.cleanup(); }
});
test("Codex migrates the owned legacy neutral profile through its verified backup",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".codex/config.toml");
    const backup=`${file}.proxyenv-original`;
    const marker=`${file}.proxyenv-applied`;
    const legacyCatalog=join(f.home,".codex/.proxyenv-bridge-model-catalog.json");
    mkdirSync(dirname(file),{recursive:true});
    const original='model_provider = "openai"\nmodel = "original-model"\nmodel_catalog_json = "original.json"\n';
    const legacy='model_provider = "proxyenv_bridge"\nmodel = "proxyenv-bridge"\nmodel_catalog_json = ".proxyenv-bridge-model-catalog.json"\n\n[model_providers.proxyenv_bridge]\nname = "ProxyEnv Local Bridge"\nbase_url = "http://127.0.0.1:25721/v1"\nwire_api = "responses"\nrequires_openai_auth = false\nsupports_websockets = false\n';
    writeFileSync(file,legacy);writeFileSync(backup,original);
    assert.ok(legacyCatalogJson);writeFileSync(legacyCatalog,`${legacyCatalogJson}\n`);
    writeFileSync(marker,`${createHash("sha256").update(legacy).digest("hex")} exact\n`);
    const preview=f.run("preview");
    assert.equal(f.run("apply","codex",25721,preview.expectedHash).configured,true);
    assert.match(readFileSync(file,"utf8"),/model = "fixture-model"/);
    assert.equal(existsSync(legacyCatalog),false);
    assert.equal(f.run("restore").configured,false);
    assert.equal(readFileSync(file,"utf8"),original);
  } finally { f.cleanup(); }
});
test("server internet observation is independent from bridge port checks",{skip:!available},()=>{
  const f=fixture();try {
    assert.equal(f.run("internet").internet,"reachable");
    assert.equal(f.run("internet","codex",25721,"absent",{TEST_CURL_RESULT:"failed"}).internet,"unreachable");
  } finally { f.cleanup(); }
});
test("remote status UI uses shared checks and keeps network capabilities independent",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const groups=readFileSync("src/features/remote-bridge/components/RemoteTargetGroups.vue","utf8");
  const shell=readFileSync("src/app/AppShell.vue","utf8");
  assert.match(page,/<StatusIndicator/);
  assert.doesNotMatch(page,/<LastChecked/,'The shared bridge header no longer displays a checked timestamp');
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  assert.match(advanced,/<AdvancedStatusRow/);
  assert.match(page,/remoteBackend\.checkNetwork/);
  assert.match(page,/remoteBackend\.detectCc/);
  assert.match(page,/serverDirectState/);
  assert.match(page,/localProxyCheck/);
  assert.match(page,/ccCheck/);
  assert.match(readFileSync(interactiveAuthPath,"utf8"),/await finishConnectionUi\(outcome\.summary\)/);
  assert.doesNotMatch(readFileSync(interactiveAuthPath,"utf8"),/acceptLoginProbe|probePlatform/);
  assert.match(page,/usePorts, request, connectPrepared, finishConnectionUi,/);
  assert.doesNotMatch(page,/acceptLoginProbe/);
  assert.match(shell,/<div class="view-stage">/);
  assert.match(shell,/<div class="view-outlet">/);
  assert.match(shell,/<div v-show="view === 'local'" class="view-pane local-view-pane">/);
  assert.match(shell,/<div v-show="view === 'remote'" class="view-pane remote-view-pane" :inert="updateExclusive" :aria-busy="updateExclusive">/);
  assert.doesNotMatch(shell,/remoteViewMounted/);
  assert.doesNotMatch(shell,/view-fade/);
  assert.match(shell,/@connected="acceptRemoteBridgeSummary"/);
  assert.doesNotMatch(page,/remote-steps|reviewedRequest|authPromptCopy\.notice/);
  const flow = readFileSync(connectionFlowPath, "utf8");
  assert.match(flow,/async function connectPrepared\(selected: BridgeRequest, isCurrent: \(\) => boolean\)/);
  assert.match(flow,/await remoteBackend\.preview\(selected\)/);
  assert.match(flow,/return await remoteBackend\.connect\(selected\)/);
  assert.match(groups,/\["openssh", "vscode", "mobaxterm", "manual"\]/);
  assert.match(groups,/:disabled="disabled \|\| !target\.available"/);
  assert.match(page,/<RemoteTargetGroups/);
  for(const file of ["StatusIndicator.vue","CheckRow.vue","HelpHint.vue","LastChecked.vue"]) {
    assert.ok(existsSync(join("src/shared/components",file)),file);
  }
});
test("interactive SSH auth is PTY-backed and only reuses DPAPI-protected bridge passwords",()=>{
  const ssh=readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs","utf8");
  const auth=readFileSync("src-tauri/src/features/remote_bridge/ssh/ssh_auth.rs","utf8");
  const credentials=readFileSync("src-tauri/src/features/remote_bridge/ssh/credential_cache.rs","utf8");
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  const runtime=readFileSync("src-tauri/src/lib.rs","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(ssh,/-oBatchMode=yes/);
  assert.match(ssh,/-oBatchMode=no/);
  assert.match(ssh,/-oStrictHostKeyChecking=yes/);
  assert.match(ssh,/-oStrictHostKeyChecking=ask/);
  assert.match(ssh,/-oPasswordAuthentication=yes/);
  assert.match(ssh,/-oKbdInteractiveAuthentication=yes/);
  assert.match(auth,/native_pty_system\(\)/);
  for(const promptType of ["Password","KeyPassphrase","HostKeyConfirmation","VerificationCode","KeyboardInteractive","Unknown"]) assert.match(auth,new RegExp(promptType));
  assert.match(auth,/PROMPT_WAIT_TIMEOUT/);
  assert.doesNotMatch(auth,/PROMPT_FALLBACK_DELAY/);
  assert.match(auth,/current_prompt/);
  assert.match(auth,/prompt_id/);
  assert.match(auth,/sshAuthPromptUnavailable/);
  assert.match(auth,/TerminalControlParser/);
  assert.match(auth,/\\x1b\[1;1R/);
  assert.match(auth,/COMPLETION_WAIT_TIMEOUT/);
  assert.match(auth,/interactive_check_remote_command/);
  assert.doesNotMatch(auth,/source_after_auth/);
  assert.match(auth,/authenticated && remote_result_ready/);
  assert.match(auth,/Zeroizing::new\(response\)/);
  assert.match(auth,/credential_cache::protect/);
  assert.match(auth,/credential_cache::reveal/);
  assert.match(auth,/PromptType::Password \| PromptType::HostKeyConfirmation/);
  assert.match(credentials,/CryptProtectData/);
  assert.match(credentials,/CryptUnprotectData/);
  assert.match(credentials,/CRYPTPROTECT_UI_FORBIDDEN/);
  assert.match(credentials,/clear_if_matches/);
  const tunnelBody=ssh.slice(ssh.indexOf("pub fn tunnel"),ssh.indexOf("pub(super) fn extension_remote"));
  assert.match(tunnelBody,/BoundTarget::from_resolved\(resolve\(&request\.target_id\)\?\)\?[\s\S]*require_linux\(&target\)\?[\s\S]*let \(mut cmd, destination\) = target\.remote_command\(\)\?/);
  assert.match(ssh,/fn build_remote_command\([\s\S]*remote_resolved_target_command\(&self\.target, &self\.fingerprint\)\?/);
  assert.doesNotMatch(tunnelBody,/let \(mut cmd, destination\) = target_command/);
  assert.match(credentials,/prompt\.contains\("password"\)/);
  for(const forbiddenPrompt of ["passphrase","verification","one-time","otp"]) {
    assert.match(credentials,new RegExp(`prompt\\.contains\\(\\"${forbiddenPrompt}\\"\\)`));
  }
  assert.doesNotMatch(auth,/\.arg\(response\)/);
  const submitBody=auth.slice(auth.indexOf("pub fn submit"),auth.indexOf("pub fn confirm_host"));
  assert.match(submitBody,/matching_prompt\(session\.current_prompt\.as_ref\(\), prompt_id\)/);
  assert.doesNotMatch(submitBody,/parse_ssh_prompt/);
  for(const command of ["ssh_auth_begin","ssh_auth_state","ssh_auth_submit","ssh_auth_confirm_host","ssh_auth_finish","ssh_auth_cancel"]) {
    assert.match(commands,new RegExp(`fn ${command}`));
    assert.match(runtime,new RegExp(`remote_bridge::${command}`));
  }
  assert.match(page,/needsInteractiveSshAuth\(bridgeErrorCode\(cause\)\)/);
  assert.match(page,/visibleAuthPrompt\?\.secret !== false \? 'password' : 'text'/);
  const authUi=readFileSync(interactiveAuthPath,"utf8");
  assert.match(page,/backend: remoteBackend,/);
  assert.match(authUi,/backend\.sshAuthSubmit\(session\.sessionId, promptId, response\)/);
  assert.match(authUi,/backend\.sshAuthConfirmHost\(session\.sessionId, promptId\)/);
  assert.match(page,/authPromptUnavailable/);
  assert.match(page,/authCompleting/);
  assert.match(authUi,/authSession\.value\?\.status === "waitingUser" && !!authPrompt\.value/);
  assert.match(page,/:disabled="authIsHostConfirmation \|\| !authCanRespond \|\| authSubmitting"/);
  assert.match(page,/retryInteractiveAuth/);
  assert.match(page,/authSession\.diagnostic\.cprRequests/);
  assert.doesNotMatch(page,/Authentication response|认证响应/);
});
test("managed proxy terminal loads a private authenticated session environment",()=>{
  const ssh=readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs","utf8");
  const linux=readFileSync("src-tauri/src/features/remote_bridge/target_os/linux/mod.rs","utf8");
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  const runtime=readFileSync("src-tauri/src/lib.rs","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(ssh,/ManagedTerminal/);
  assert.match(ssh,/CREATE_NEW_CONSOLE/);
  assert.match(ssh,/CreateProcessW/);
  assert.match(ssh,/STARTUPINFOW/);
  assert.match(ssh,/WindowsPowerShell\/v1\.0\/powershell\.exe/);
  assert.match(ssh,/-NoExit/);
  assert.match(ssh,/PROXYENV_SSH_LAUNCH/);
  assert.match(ssh,/SSH_ASKPASS_REQUIRE/);
  assert.match(ssh,/linux::managed_terminal_remote_command/);
  assert.match(linux,/exec \\\"\$\{\{SHELL:-\/bin\/sh\}\}\\\" -i/);
  assert.match(linux,/\.proxyenv\/sessions\/\{session_id\}\/env\.sh/);
  assert.match(bridge,/fn apply_session_environment/);
  assert.match(bridge,/fn remove_session_environment/);
  assert.match(commands,/fn remote_bridge_launch_proxy_terminal/);
  assert.match(commands,/fn remote_bridge_launch_manual_terminal/);
  assert.match(runtime,/remote_bridge::remote_bridge_launch_proxy_terminal/);
  assert.match(runtime,/remote_bridge::remote_bridge_launch_manual_terminal/);
  assert.match(state,/launchProxyTerminal: \(\) => invoke<void>\("remote_bridge_launch_proxy_terminal"\)/);
  assert.match(state,/launchManualTerminal: \(\) => invoke<void>\("remote_bridge_launch_manual_terminal"\)/);
  assert.match(page,/@terminal="launchTerminal"/);
  assert.match(page,/remoteBackend\.launchManualTerminal\(\)/);
  assert.match(page,/<RemoteBridgeAdvancedView v-show="advancedView"/);
  assert.doesNotMatch(page,/v-if="summary\.environment"/);
  assert.match(page,/remoteBackend\.sessionEnvironmentCommand\(\)/);
  const launch=readFileSync("src/features/remote-bridge/components/BridgeLaunchBar.vue","utf8");
  assert.match(launch,/target\?\.canOpenMobaxterm/);
  assert.match(page,/remoteBackend\.launchMobaxterm\(props\.summary\.target!\.id\)/);
  assert.match(page,/@copy-environment="copySessionEnvironment"/);
  assert.match(page,/async function openVscode\(\)[\s\S]*remoteBackend\.openVscode\(props\.summary\.target!\.id\)/);
  assert.match(page,/@vscode="perform\(openVscode\)"/);
  assert.match(ssh,/fn launch_terminal/);
  assert.match(ssh,/launch_terminal\(target_id, fingerprint, None\)/);
});
test("Claude default settings takeover preserves unrelated fields and restores exact bytes",{skip:!available || !python},()=>{
  const f=fixture();try {
    const settingsFile=join(f.home,".claude/settings.json");
    mkdirSync(dirname(settingsFile),{recursive:true});
    const original='{"theme":"dark","env":{"KEEP_ME":"yes","ANTHROPIC_API_KEY":"secret-fixture"},"permissions":{"allow":["Read"]}}\n';
    writeFileSync(settingsFile,original);
    const preview=f.run("preview","claude");
    assert.equal(preview.configExists,true);
    assert.equal(preview.previousPort,null);
    assert.equal(f.run("apply","claude",25721,preview.expectedHash).configured,true);
    const applied=JSON.parse(readFileSync(settingsFile,"utf8"));
    assert.equal(applied.theme,"dark");
    assert.equal(applied.env.KEEP_ME,"yes");
    assert.equal(applied.env.ANTHROPIC_BASE_URL,"http://127.0.0.1:25721");
    assert.equal(applied.env.ANTHROPIC_AUTH_TOKEN,"PROXY_MANAGED");
    assert.equal("ANTHROPIC_API_KEY" in applied.env,false);
    assert.deepEqual(applied.permissions,{allow:["Read"]});
    assert.equal(f.run("restore","claude").configured,false);
    assert.equal(readFileSync(settingsFile,"utf8"),original);
  } finally { f.cleanup(); }
});
test("Claude malformed or ambiguous settings fail closed without writes",{skip:!available || !python},()=>{
  const f=fixture();try {
    const settingsFile=join(f.home,".claude/settings.json");
    mkdirSync(dirname(settingsFile),{recursive:true});
    for (const original of ['{"env":[]}', '{"env":{},"env":{"x":"y"}}', '{not-json']) {
      writeFileSync(settingsFile,original);
      assert.equal(f.run("preview","claude").error,"configConflict");
      assert.equal(readFileSync(settingsFile,"utf8"),original);
    }
  } finally { f.cleanup(); }
});
test("Claude settings merger falls back to the Python 2.7-compatible python command",{skip:!available || !python},()=>{
  const f=fixture({jsonEngine:"python"});try {
    const preview=f.run("preview","claude");
    assert.equal(preview.expectedHash,"absent");
    assert.equal(f.run("apply","claude",25721,preview.expectedHash).configured,true);
    assert.equal(JSON.parse(readFileSync(join(f.home,".claude/settings.json"),"utf8")).env.ANTHROPIC_AUTH_TOKEN,"PROXY_MANAGED");
  } finally { f.cleanup(); }
});
test("Claude JSON editor avoids Python 3-only syntax and regular-expression APIs",()=>{
  assert.doesNotMatch(script,/re\.fullmatch/);
  assert.doesNotMatch(script,/(^|[^A-Za-z0-9_])f[\"']/m);
  assert.match(script,/except \(IOError, OSError, UnicodeError, ValueError\):/);
  assert.match(script,/re\.match\(r"\^http:\/\/127\\\.0\\\.0\\\.1:/);
});
test("Claude native installer is discovered without loading interactive shell profiles",{skip:!available || !python},()=>{
  const f=fixture({claudeLocation:"native"});try {
    const preview=f.run("preview","claude");
    assert.equal(preview.version,"2.1.227");
  } finally { f.cleanup(); }
});
test("Claude installed through NVM is discovered without sourcing shell profiles",{skip:!available || !python},()=>{
  const f=fixture({claudeLocation:"nvm"});try {
    const preview=f.run("preview","claude");
    assert.equal(preview.version,"2.1.227");
    assert.match(script,/stat -c %g/);
    assert.match(script,/id -gn/);
    assert.match(script,/id -un/);
    assert.match(script,/0\$mode & 002/);
  } finally { f.cleanup(); }
});
test("managed Codex switch never leaks unrelated remote values and can disable after drift",{skip:!available || !python},()=>{
  const f=fixture();try {
    f.run("apply");const file=join(f.home,".codex/config.toml");
    const external='api_key = "secret-fixture-never-return"\n';writeFileSync(file,external);
    const result=f.run("preview");assert.equal(result.remoteChanged,true);assert.ok(!JSON.stringify(result).includes("secret-fixture"));
    assert.equal(f.run("restore").configured,false);assert.equal(readFileSync(file,"utf8"),external);
  } finally { f.cleanup(); }
});
test("Claude restore preserves unrelated settings changed after takeover",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".claude/settings.json");
    mkdirSync(dirname(file),{recursive:true});
    const original='{"theme":"dark"}\n';
    writeFileSync(file,original);
    const preview=f.run("preview","claude");
    assert.equal(f.run("apply","claude",25721,preview.expectedHash).configured,true);
    const external=JSON.parse(readFileSync(file,"utf8"));
    external.theme="light";
    external.env.PRIVATE="secret-fixture-never-return";
    writeFileSync(file,`${JSON.stringify(external)}\n`);
    const result=f.run("restore","claude");
    assert.equal(result.configured,false);
    const restored=JSON.parse(readFileSync(file,"utf8"));
    assert.equal(restored.theme,"light");
    assert.equal(restored.env.PRIVATE,"secret-fixture-never-return");
    assert.equal(restored.env.ANTHROPIC_BASE_URL,undefined);
    assert.ok(!JSON.stringify(result).includes("secret-fixture"));
  } finally { f.cleanup(); }
});
test("Claude managed route follows a regenerated bridge port without losing unrelated edits",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".claude/settings.json");
    mkdirSync(dirname(file),{recursive:true});
    writeFileSync(file,'{"theme":"dark","env":{"ANTHROPIC_API_KEY":"secret-fixture"}}\n');
    const first=f.run("preview","claude");
    assert.equal(f.run("apply","claude",25721,first.expectedHash).configured,true);
    assert.equal(f.run("tool-verify","claude",25722).error,"routeOutdated");

    const changed=JSON.parse(readFileSync(file,"utf8"));
    changed.theme="light";
    changed.env.KEEP_ME="added-by-claude";
    writeFileSync(file,`${JSON.stringify(changed,null,2)}\n`);

    const refreshed=f.run("preview","claude",25722);
    assert.equal(refreshed.previousPort,25721,JSON.stringify(refreshed));
    assert.equal(f.run("apply","claude",25722,refreshed.expectedHash).configured,true);
    const updated=JSON.parse(readFileSync(file,"utf8"));
    assert.equal(updated.theme,"light");
    assert.equal(updated.env.KEEP_ME,"added-by-claude");
    assert.equal(updated.env.ANTHROPIC_BASE_URL,"http://127.0.0.1:25722");
    assert.equal(f.run("tool-verify","claude",25722).verification,"verified");

    assert.equal(f.run("restore","claude").configured,false);
    const restored=JSON.parse(readFileSync(file,"utf8"));
    assert.equal(restored.theme,"light");
    assert.equal(restored.env.KEEP_ME,"added-by-claude");
    assert.equal(restored.env.ANTHROPIC_API_KEY,"secret-fixture");
    assert.equal("ANTHROPIC_BASE_URL" in restored.env,false);
    assert.equal("ANTHROPIC_AUTH_TOKEN" in restored.env,false);
  } finally { f.cleanup(); }
});
test("Claude user-private-group permissions need no manual chmod",{skip:!available || !python},()=>{
  const f=fixture({privateGroup:true});try {
    const folder=join(f.home,".claude");
    const file=join(folder,"settings.json");
    mkdirSync(folder,{recursive:true});
    writeFileSync(file,'{"theme":"dark"}\n');
    chmodSync(folder,0o775);
    chmodSync(file,0o664);
    const preview=f.run("preview","claude");
    assert.equal(f.run("apply","claude",25721,preview.expectedHash).configured,true);
    if(process.platform!=="win32") assert.equal(statSync(file).mode & 0o777,0o600);
    assert.match(script,/is_safe_user_content/);
    assert.match(script,/0\$mode & 002/);
    assert.match(script,/id -gn/);
    assert.match(script,/id -un/);
  } finally { f.cleanup(); }
});
test("Claude shared-group permissions are explicitly hardened during confirmed apply",{skip:!available || !python || process.platform==="win32"},()=>{
  const f=fixture({sharedGroup:true});try {
    const folder=join(f.home,".claude");
    const file=join(folder,"settings.json");
    mkdirSync(folder,{recursive:true});
    writeFileSync(file,'{"theme":"dark"}\n');
    chmodSync(folder,0o775);
    chmodSync(file,0o664);
    const preview=f.run("preview","claude");
    assert.equal(preview.permissionHardening,true);
    assert.equal(f.run("apply","claude",25721,preview.expectedHash,{TEST_REPAIR_PERMISSIONS:"1"}).configured,true);
    assert.equal(statSync(folder).mode & 0o777,0o700);
    assert.equal(statSync(file).mode & 0o777,0o600);
  } finally { f.cleanup(); }
});
test("world-writable Claude settings remain unsafe",{skip:!available || !python || process.platform==="win32"},()=>{
  const f=fixture();try {
    const folder=join(f.home,".claude");
    const file=join(folder,"settings.json");
    mkdirSync(folder,{recursive:true});
    writeFileSync(file,'{"theme":"dark"}\n');
    chmodSync(file,0o666);
    assert.equal(f.run("preview","claude").error,"unsafePath");
  } finally { f.cleanup(); }
});
test("Codex older CLI version and custom home fail before writes",{skip:!available},()=>{
  const f=fixture();try {
    assert.equal(f.run("preview","codex",25721,"absent",{TEST_CODEX_VERSION:"codex-cli 0.133.0"}).error,"cliUnsupported");
    assert.equal(f.run("preview","codex",25721,"absent",{CODEX_HOME:"/different"}).error,"customHome");
    assert.equal(existsSync(join(f.home,".codex")),false);
  } finally { f.cleanup(); }
});
test("all remote UI labels and error categories are localized",async()=>{
  const source=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  const compiled=ts.transpileModule(source,{compilerOptions:{module:ts.ModuleKind.ESNext}}).outputText;
  const {remoteBridgeMessages:messages,bridgeError}=await import(`data:text/javascript;base64,${Buffer.from(compiled).toString("base64")}`);
  for(const [locale,copy] of Object.entries(messages)) {
    assert.deepEqual(Object.keys(copy).sort(),Object.keys(messages.en).sort(),locale);
    for(const state of ["disconnected","connecting","connected","stale","unavailable","error"]) assert.ok(copy.rbStates[state]);
    const firstConnection = {en:/first connection.*does not send/i,"zh-CN":/默认首次连接不发送模型验证请求/,ja:/初回接続ではモデル検証リクエストを送信しません/,ko:/첫 연결에서는 기본적으로 모델 검증 요청을 보내지 않습니다/}[locale];
    for (const key of ["rbVerifyClaudeHint","rbAdvVerificationHelp"]) assert.match(copy[key],firstConnection,`${locale}:${key} must explain that initial model verification is opt-in`);
    for(const key of ["rbAuthInteractionError","rbAuthCompleting","rbAuthCompletingTitle","rbAuthCompletingDescription","rbAuthRemoteCheckFailure","rbAuthRemoteCheckFailureTitle","rbAuthPromptUnavailableTitle","rbAuthPromptUnavailableDescription","rbAuthPromptUnavailableHint","rbAuthRetry","rbAuthOpenDiagnostic","rbAuthDiagnosticBytes","rbAuthDiagnosticPrintable","rbAuthDiagnosticCpr","rbAuthDiagnosticPrompt","rbAuthDiagnosticMarker","rbAuthDiagnosticResult","rbAuthDiagnosticClosed","rbAuthCompletionTimeout","rbVerifyClaude","rbVerifyClaudeHint","rbToolVerifyPending","rbToolVerified","rbToolAuthRequired","rbToolRouteUnavailable","rbToolVerifyTimedOut","rbToolVerifyFailed"]) assert.ok(copy[key],`${locale}:${key}`);
for(const code of ["sshAuth","sshAuthRejected","sshAuthPromptChanged","sshAuthCompletionTimeout","hostKeyChanged","ptyUnavailable","sshAuthSessionMissing","forwardDenied","unsafeBinding","configConflict","legacyModelSelectionRequired","routeOutdated","rootForbidden","dependencyMissing","jsonEditorMissing","cliMissing","cliUnsupported","customHome","remoteUnsupported","portInUse","activeChanged","ccUnavailable","bridgeUnavailable","toolNotConfigured","toolVerificationUnsupported","noCapability","alreadyConnected","stateUnavailable","processFailed","remoteFailed","networkFailed","targetUnsupported","portAllocationFailed","portRace","random-secret"]) assert.ok(bridgeError(code,copy) && !bridgeError(code,copy).includes("random-secret"));
    assert.equal(
      bridgeError({code:"ccUnavailable",phase:"localDetection",target:"ccSwitch",retryable:true},copy),
      copy.rbCcError,
    );
    for (const [code, key] of [['vscodeNetworkBusy','rbVscodeNetworkBusy'], ['vscodeNetworkConflict','rbVscodeNetworkConflict'], ['vscodeNetworkUnsafe','rbVscodeNetworkUnsafe']]) {
      assert.equal(bridgeError({code,phase:'vscodeOpen',target:'vscode'},copy),copy[key],`${locale}:${code}`);
      assert.notEqual(copy[key],copy.rbConfigError);
    }
  }
});

test("CC Switch setup observes its local service without claiming per-agent route status",async()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/const ccUsable = computed\(\(\) => ccDetection\.value\.state === "confirmed"\)/);
  assert.match(page,/watch\(\[\(\) => props\.ccDetection, live, establishingBridge\], \(\) => initializeCapabilities\(false\), \{ immediate: true \}\)/);
  assert.doesNotMatch(page,/scheduleCapabilityPolling|capabilityChecking/);
  assert.doesNotMatch(page,/remoteBackend\.detectCc\(ccLocalPort\.value, true\)/);
  assert.match(page,/ccLocalPort\.value = result\.localPort/);
  assert.match(page,/cc\.value = result\.state === "confirmed" && ccPreferred\.value/);
  assert.match(page,/v-if="ccUsable" class="remote-capability-reminder"/);
  assert.match(page,/copy\.rbCcRouteDetected/);
  assert.match(page,/http:\/\/127\.0\.0\.1:\{\{ ccDetection\.localPort \}\}/);
  assert.match(page,/:disabled="!ccUsable"/);
  const source=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  const compiled=ts.transpileModule(source,{compilerOptions:{module:ts.ModuleKind.ESNext}}).outputText;
  const {remoteBridgeMessages:messages}=await import(`data:text/javascript;base64,${Buffer.from(compiled).toString("base64")}`);
  for(const [locale,copy] of Object.entries(messages)) {
    assert.ok(copy.rbCcRouteReminder,locale);
    assert.ok(copy.rbCcRouteDetected,locale);
    assert.match(copy.rbCcRouteReminder,/Claude\/Codex/);
  }
  assert.match(messages["zh-CN"].rbCcOpenHint,/设置 → 路由 → 本地路由 → 路由总开关/);
});

test("CC Switch detection defaults on and preserves an explicit off choice",async()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const initializer=/function initializeCapabilities\(autoEnable = true\) \{([\s\S]*?)\r?\n\}\r?\n\r?\nfunction rememberCcChoice/;
  const match=page.match(initializer);
  assert.ok(match,"Capability initialization must be extractable with LF or CRLF source lines");
  const body=match[1];
  const lf=page.replaceAll("\r\n","\n");
  assert.equal(lf.match(initializer)?.[1],lf.replaceAll("\n","\r\n").match(initializer)?.[1].replaceAll("\r\n","\n"));
  const value=initial=>({value:initial});
  const context={
    props:{reviewPreview:false,visible:false,ccDetection:{state:"confirmed",localPort:15721}},proxyAvailable:value(true),proxy:value(true),proxyPreferred:value(true),
    cc:value(false),ccPreferred:value(true),ccLocalPort:value(15721),ccDetection:value(null),ccCheck:value(null),
    live:value(false),busy:value(true),establishingBridge:value(false),
  };
  const compiled=ts.transpileModule(`function initialize(autoEnable,context) { const {${Object.keys(context).join(",")}}=context; ${body} }`,{compilerOptions:{target:ts.ScriptTarget.ES2022,module:ts.ModuleKind.ESNext}}).outputText;
  const initialize=new Function(`${compiled}; return initialize;`)();
  await initialize(true,context);
  assert.equal(context.cc.value,true,"Cached routing must render even during SSH list loading or while hidden");
  context.busy.value=false;
  await initialize(false,context);
  assert.equal(context.cc.value,true,"A later polling result must still enable the default choice");
  context.props.ccDetection={state:"notDetected",localPort:15721};
  await initialize(false,context);
  assert.equal(context.cc.value,false,"Unavailable routing cannot stay enabled");
  context.props.ccDetection={state:"confirmed",localPort:15822};
  await initialize(false,context);
  assert.equal(context.cc.value,true,"Routing recovery restores the default on choice");
  assert.equal(context.ccLocalPort.value,15822);
  context.ccPreferred.value=false;
  context.cc.value=false;
  await initialize(false,context);
  await initialize(true,context);
  assert.equal(context.cc.value,false,"Neither polling nor refresh may override the user's off choice");
  context.live.value=true;
  context.props.ccDetection={state:"confirmed",localPort:15999};
  await initialize(false,context);
  assert.equal(context.ccLocalPort.value,15822,"Established bridges keep their original port");
  assert.doesNotMatch(page,/watch\(ccLocalPort,[\s\S]*?ccDetection\.value = \{ state: "notDetected"/);
  assert.match(page,/@change="rememberCcChoice"/);
  assert.match(page,/ccPreferred\.value = \(event\.target as HTMLInputElement\)\.checked/);
});

test("CC Switch discovery starts with the app, caches results and serializes background refresh",async()=>{
  const {ref}=await import("vue");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const source=state.slice(state.indexOf("export function useRemoteBridge()"));
  const compiled=ts.transpileModule(source.replace("export function","function"),{compilerOptions:{target:ts.ScriptTarget.ES2022,module:ts.ModuleKind.ESNext}}).outputText;
  const mounted=[],unmounted=[],timers=new Map();
  let resolveDetection,calls=0,lastPort,discover;
  const factory=new Function("ref","onMounted","onBeforeUnmount","isTauri","remoteBackend","emptySummary","setTimeout","clearTimeout",`${compiled}; return useRemoteBridge();`);
  const bridge=factory(ref,callback=>mounted.push(callback),callback=>unmounted.push(callback),()=>true,{
    summary:()=>new Promise(()=>{}), // A slow SSH summary must not delay local discovery.
    detectCc:(port,find)=>{calls++;lastPort=port;discover=find;return new Promise(resolve=>{resolveDetection=resolve;});},
  },()=>({status:"disconnected"}),(callback,delay)=>{const id=timers.size+1;timers.set(id,{callback,delay});return id;},id=>timers.delete(id));
  mounted.forEach(callback=>callback());
  assert.equal(calls,1,"Startup must detect CC Switch independently of remote page initialization");
  assert.equal(discover,true);
  assert.equal(lastPort,15721);
  assert.equal(bridge.ccDetection.value,null,"Unfinished detection is not a negative result");
  const first=bridge.refreshCcDetection();
  assert.equal(first,bridge.refreshCcDetection());
  assert.equal(calls,1,"Overlapping refreshes share the same request");
  resolveDetection({state:"confirmed",localPort:15822});
  await first;
  await Promise.resolve();
  assert.equal(bridge.ccDetection.value.localPort,15822);
  const cached=bridge.ccDetection.value;
  const next=bridge.refreshCcDetection();
  assert.equal(lastPort,15822,"Discovery follows a changed CC Switch port");
  assert.equal(bridge.ccDetection.value,cached,"Do not clear the route while refreshing");
  resolveDetection({state:"confirmed",localPort:15822});
  await next;
  assert.equal(bridge.ccDetection.value,cached,"Unchanged observations do not churn the UI");
  assert.equal([...timers.values()][0].delay,2000);
  const changed=bridge.refreshCcDetection();
  resolveDetection({state:"notDetected",localPort:15822});
  await changed;
  assert.equal(bridge.ccDetection.value.state,"notDetected");
  const pending=bridge.refreshCcDetection();
  unmounted.forEach(callback=>callback());
  assert.equal(timers.size,0,"Shutdown stops background discovery");
  resolveDetection({state:"confirmed",localPort:15999});
  await pending;
  assert.equal(bridge.ccDetection.value.state,"notDetected","Late results after shutdown are ignored");
  const shell=readFileSync("src/app/AppShell.vue","utf8");
  assert.match(shell,/:cc-detection="ccDetection"/);
});

test("preloaded network capability adopts late discovery without losing an explicit choice",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const match=page.match(/watch\(proxyAvailable, \(available\) => \{([\s\S]*?)\r?\n\}\);/);
  assert.ok(match,"Hidden startup page must observe late local proxy discovery");
  const value=initial=>({value:initial});
  const context={proxy:value(false),proxyPreferred:value(true),live:value(false),establishingBridge:value(false),updateLocalProxyCheck:()=>{}};
  const observe=new Function("available","context",`const {${Object.keys(context).join(",")}}=context; ${match[1]}`);
  observe(true,context);
  assert.equal(context.proxy.value,true,"Late startup discovery enables the available default");
  context.proxyPreferred.value=false;
  context.proxy.value=false;
  observe(false,context); observe(true,context);
  assert.equal(context.proxy.value,false,"Discovery cannot override an explicit off choice");
  context.proxyPreferred.value=true;
  context.live.value=true;
  observe(true,context);
  assert.equal(context.proxy.value,false,"Existing bridges retain their capability selection");
  context.live.value=false;
  context.establishingBridge.value=true;
  observe(true,context);
  assert.equal(context.proxy.value,false,"Discovery cannot change an in-progress connection");
  assert.match(page,/@change="rememberProxyChoice"/);
  const load=page.match(/async function load\(\) \{([\s\S]*?)\r?\n\}\r?\n\r?\nfunction initializeCapabilities/);
  assert.ok(load);
  assert.match(load[1],/remoteBackend\.targets\(\)/);
  assert.doesNotMatch(load[1],/remoteBackend\.(connect|checkNetwork|sshAuthBegin|configApply|setCapability)\(|\bbeginInteractiveAuth\(/,"Preloading only discovers local connection metadata");
});

test("CLI launch commands are hidden until their remote configuration is applied",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const adapters=readFileSync("src/features/remote-bridge/tool-adapters.ts","utf8");
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  assert.doesNotMatch(advanced,/v-for="tool in tools"/,"Tool summaries belong only to Overview");
  assert.doesNotMatch(advanced,/tool\.launch|role="switch"/);
  assert.doesNotMatch(advanced,/inspection\.configured/);
  assert.match(page,/@toggle-tool="\(id, configured\) => toggleTool/);
  assert.doesNotMatch(page,/configureLabel|restoreLabel/);
  const dialog=readFileSync("src/features/remote-bridge/components/RemoteToolDialog.vue","utf8");
  assert.match(dialog,/copy\.rbCliOverlayReady/);
  assert.match(dialog,/if \(directCli\) void nextTick\(review\)/);
  assert.match(adapters,/launch: \(summary\) => configured\(summary\) \? definition\.launchCommand : ""/);
  assert.match(adapters,/launchCommand: "codex"/);
  assert.match(adapters,/launchCommand: "claude"/);
});

test("remote bridge resolves consumer and AI ports independently and restores enabled tool state",()=>{
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const portAllocation=readFileSync("src-tauri/src/features/remote_bridge/runtime/port_allocation.rs","utf8");
  const auth=readFileSync("src-tauri/src/features/remote_bridge/ssh/ssh_auth.rs","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const flow=readFileSync(connectionFlowPath,"utf8");
  assert.match(bridge,/runtime_expected_port\(\s*&target,/);
  assert.match(bridge,/DEFAULT_CC_REMOTE_PORT: u16 = 15_721/);
  assert.match(bridge,/resolve_port_pair\(\s*&fingerprint,\s*local_port,\s*runtime_expected_proxy_port/);
  assert.match(portAllocation,/first_available_port\(/);
  assert.match(bridge,/if result\.is_ok\(\) \{\s*configure_discovered_tools\(&target_id, &fingerprint, generation, ticket\)/);
  assert.doesNotMatch(bridge,/PostConnectResult::Tools|refresh_tool_configuration/,'Tool setup must wait for discovery instead of racing an outdated summary');
  assert.equal(bridge.match(/start_post_connect\(generation\);/g)?.length,2,"Initial connection and resumed transport both restore tool state through post-connect work");
  assert.match(auth,/super::allocate_ports_for_verified_linux\(\s*&verified,\s*true,/);
  assert.doesNotMatch(auth,/Completion::Check,/);
  assert.match(state,/allocatePorts: \(targetId: string, preferDefaults = true\)/);
  assert.match(flow,/remoteBackend\.allocatePorts\(selected\.targetId, false\)/);
});

test("enabled AI capability configures discovered tools through the existing guarded transaction",()=>{
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const capabilities=readFileSync("src-tauri/src/features/remote_bridge/runtime/capabilities.rs","utf8");
  const config=readFileSync("src-tauri/src/features/remote_bridge/configuration/config_transaction.rs","utf8");
  const setup=bridge.slice(bridge.indexOf("fn configure_discovered_tools"),bridge.indexOf("pub fn discover_tools"));
  assert.match(setup,/discovery_context_current\(&state, target_id, fingerprint, generation, ticket\)/);
  assert.match(setup,/state\.pending\.is_some\(\)\s*\|\| state\.extension_pending\.is_some\(\)\s*\|\| state\.profile_syncing\.is_some\(\)/);
  assert.match(setup,/config_preview_live\(\*adapter\)[\s\S]*config_apply_live\(preview\.id\)/);
  assert.doesNotMatch(setup,/tool_verify|verify_tool|operation.*verify|capabilities::apply_tool/);
  assert.match(capabilities,/change\.enabled && change\.capability == Capability::Cc/);
  assert.match(capabilities,/configure_discovered_tools\(&change\.target_id, &fingerprint, generation, ticket\)/);
  const apply=config.slice(config.indexOf("fn config_apply_live"),config.indexOf("pub fn config_restore_preview"));
  assert.match(apply,/permit\.check_active\(\)\?/);
  assert.match(apply,/let rollback =/);
  assert.match(apply,/profile_verified/);
  assert.match(apply,/set_cached_profile\(&mut state, Some\(profile\)\)/);
  assert.match(config,/state\.disabled_tools\.push\(pending\.preview\.tool\)/);
});

test("Codex and Claude profile polling is bridge-scoped, metadata-only, and debounced before parsing",()=>{
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const profile=readFileSync("src-tauri/src/features/remote_bridge/configuration/local_model.rs","utf8");
  const linux=readFileSync("src-tauri/src/features/remote_bridge/target_os/linux/mod.rs","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const skills=readFileSync("src-tauri/src/features/remote_bridge/tooling/skills.rs","utf8");
  assert.match(bridge,/wait\(Duration::from_secs\(2\)\)/);
  assert.match(bridge,/while wait_for_monitor_tick\(std::thread::sleep\)/);
  assert.match(skills,/while super::wait_for_monitor_tick\(thread::sleep\)/);
  assert.match(bridge,/sleep\(Duration::from_millis\(500\)\)/);
  assert.match(bridge,/sync_changed_profile\(candidate\)/);
  assert.match(bridge,/local_model::profile_stamp_changed\(profile\)/);
  assert.match(bridge,/local_model::claude_profile_stamp_changed\(profile\)/);
  assert.match(linux,/"localClaudeProfileInvalid"/);
  assert.match(bridge,/claude_profile_state =\s*settings::ProfileSyncState::InvalidLocalProfile/);
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  assert.doesNotMatch(advanced,/overviewToolLabel\(/,"Advanced does not duplicate Overview tool summaries");
  const sync=bridge.slice(bridge.indexOf("fn sync_changed_profile"),bridge.indexOf("fn exposed_summary"));
  assert.match(sync,/profile\.can_replace\(cached\.as_ref\(\)\)/);
  assert.equal((sync.match(/profile\.stamp_changed\(\)/g) ?? []).length,3,"check stability before preview, before apply and after apply");
  assert.equal((sync.match(/remote_request\(\s*"preview"/g) ?? []).length,1,"readback receipt avoids a third SSH round trip");
  assert.match(sync,/applied\["profileHash"\]/);
  assert.match(sync,/claude_profile_state != settings::ProfileSyncState::RestartRequired/);
  assert.match(profile,/profile_stamp_changed[\s\S]*file_stamp\(&config_path\)[\s\S]*profile\s*\.catalog_path\s*\.as_ref\(\)/);
  const lightweight=profile.slice(profile.indexOf("pub fn profile_stamp_changed"),profile.indexOf("#[cfg(test)]"));
  assert.doesNotMatch(lightweight,/safe_read|from_slice|from_str/);
});

test("Claude model profile is shared, synced, and restored without copying credentials",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".claude/settings.json");
    mkdirSync(dirname(file),{recursive:true});
    writeFileSync(file,'{"model":"original","theme":"dark","env":{"ANTHROPIC_AUTH_TOKEN":"original-private","ANTHROPIC_BASE_URL":"https://original.example","KEEP":"remote"}}\n');
    const initial=f.run("preview","claude");
    const profile='{"availableModels":["模型 A"],"env":{"ANTHROPIC_DEFAULT_SONNET_MODEL":"模型 A"},"model":"模型 A"}';
    const receipt=f.run("apply","claude",25721,initial.expectedHash,{TEST_CLAUDE_PROFILE:profile});
    assert.equal(receipt.configured,true);
    assert.equal(receipt.previousPort,25721);
    assert.equal(receipt.profileHash,createHash("sha256").update(profile).digest("hex"));
    let value=JSON.parse(readFileSync(file,"utf8"));
    assert.equal(value.model,"模型 A");
    assert.deepEqual(value.availableModels,["模型 A"]);
    assert.equal(value.env.ANTHROPIC_DEFAULT_SONNET_MODEL,"模型 A");
    assert.equal(value.env.ANTHROPIC_AUTH_TOKEN,"PROXY_MANAGED");
    assert.equal(value.env.ANTHROPIC_BASE_URL,"http://127.0.0.1:25721");
    value.theme="light";writeFileSync(file,JSON.stringify(value));
    const changed=f.run("preview","claude");
    assert.equal(f.run("apply","claude",25721,changed.expectedHash,{TEST_CLAUDE_PROFILE:'{"model":"模型 B"}'}).configured,true);
    value=JSON.parse(readFileSync(file,"utf8"));
    assert.equal(value.model,"模型 B");
    assert.equal(value.theme,"light");
    assert.equal(value.availableModels,undefined);
    assert.equal(f.run("restore","claude").configured,false);
    value=JSON.parse(readFileSync(file,"utf8"));
    assert.equal(value.model,"original");
    assert.equal(value.theme,"light");
    assert.equal(value.env.ANTHROPIC_AUTH_TOKEN,"original-private");
    assert.equal(value.env.ANTHROPIC_BASE_URL,"https://original.example");
    assert.equal(value.env.KEEP,"remote");
  } finally { f.cleanup(); }
});

test("Claude and Codex CLI operations use the shared RemoteToolAdapter boundary",()=>{
  const backend=readFileSync("src-tauri/src/features/remote_bridge/tooling/tool_adapter.rs","utf8");
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const config=readFileSync("src-tauri/src/features/remote_bridge/configuration/config_transaction.rs","utf8");
  const frontend=readFileSync("src/features/remote-bridge/tool-adapters.ts","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const dialog=readFileSync("src/features/remote-bridge/components/RemoteToolDialog.vue","utf8");
  for(const method of ["detect","inspect","preview","apply","restore","launch","verify","supported_route_modes","compatibility","request_policy","config_projection"]) {
    assert.match(backend,new RegExp(`fn ${method}\\(`));
  }
  assert.match(backend,/impl RemoteToolAdapter for CodexCliAdapter/);
  assert.match(backend,/impl RemoteToolAdapter for ClaudeCliAdapter/);
  assert.match(backend,/RemoteToolVerification::VerifyPending/);
  assert.match(backend,/~\/\.claude\/settings\.json/);
  assert.match(backend,/~\/\.codex\/config\.toml/);
  assert.match(backend,/fn launch\(&self\) -> &'static str \{\s+"codex"/);
  assert.match(backend,/fn launch\(&self\) -> &'static str \{\s+"claude"/);
  assert.match(bridge,/tool_adapter::by_name\(&tool\)/);
  assert.match(config,/verified\["previousPort"\]\.as_u64\(\) != Some\(u64::from\(pending\.port\)\)/);
  assert.match(config,/"writeRolledBack"/);
  assert.match(config,/"rollbackFailed"/);
  assert.doesNotMatch(bridge,/fn overlay\(/);
  assert.match(frontend,/export interface RemoteToolAdapter/);
  assert.match(frontend,/summary\.tools\?\.find/);
  assert.doesNotMatch(page,/tool(?:\.value)?\s*===\s*["'](?:codex|claude)["']/);
  assert.match(dialog,/adapter\.supportsProfileSync/);
  assert.match(dialog,/adapter\.supportsExtensionConfiguration \|\| restoring/);
  assert.match(frontend,/supportsExtensionConfiguration: true/);
  assert.match(frontend,/extensionUsesSharedProfile: true/);
  assert.match(frontend,/directToggle: true/);
  assert.match(page,/adapter\.preview\(target\.id, configured\)/);
  assert.match(dialog,/profileSurfaceSelected = computed\(\(\) => cli\.value \|\| sharedExtensionProfile\.value\)/);
  assert.match(dialog,/extension\.value && inspection\.value && !sharedExtensionProfile\.value/);
  assert.match(backend,/CodexCliAdapter/);
  assert.doesNotMatch(dialog,/tool === 'codex'/);
  assert.match(dialog,/remoteBackend\.modelSettings\(\)/);
  assert.match(dialog,/remoteBackend\.saveModelSettings/);
  assert.doesNotMatch(dialog,/routeMappings|compatibilityRules|incomingModel|targetModel/);
});

test("Skills remote script keeps POSIX line endings on Windows checkouts",()=>{
  const path="src-tauri/src/features/remote_bridge/skill-remote.sh";
  const attributes=readFileSync(".gitattributes","utf8");
  assert.match(attributes,/^src-tauri\/src\/features\/remote_bridge\/skill-remote\.sh text eol=lf$/m);
  assert.doesNotMatch(readFileSync(path,"utf8"),/\r/,"The exact script sent to Linux must not contain CRLF shell commands");
});

for(const tool of ["codex","claude"]) test(`${tool}: Skills status revalidates an existing usable copy without uploading and rejects tampering`,{skip:!available},()=>{
  const f=fixture();
  const content="# Fixture skill\n", hash=createHash("sha256").update(content).digest("hex");
  const destination=join(f.home,tool==="codex"?".codex":".claude","skills","fixture-skill");
  try {
    assert.deepEqual(f.runSkill("status",tool,content),{state:"notSynced"});
    assert.equal(f.runSkill("prepare",tool,content).prepared,true);
    writeFileSync(join(f.home,".proxyenv/staging/skills",tool,"fixture-skill",hash,"SKILL.md"),content,{mode:0o600});
    assert.equal(f.runSkill("apply",tool,content).state,"synced");
    const before=statSync(join(destination,"SKILL.md")).mtimeMs;
    for(let attempt=0;attempt<2;attempt++) assert.deepEqual(f.runSkill("status",tool,content),{state:"synced",remoteHash:hash});
    assert.equal(statSync(join(destination,"SKILL.md")).mtimeMs,before,"Recovery only validates; it never replaces a usable skill");
    writeFileSync(join(destination,"SKILL.md"),"user modification\n");
    assert.equal(f.runSkill("status",tool,content).state,"conflict");
    assert.equal(readFileSync(join(destination,"SKILL.md"),"utf8"),"user modification\n");
  } finally {f.cleanup();}
});

test("Skills snapshots are read-only and transient recovery uses verified remote status",()=>{
  const source=readFileSync("src-tauri/src/features/remote_bridge/tooling/skills.rs","utf8");
  const views=source.split("pub fn views()",2)[1].split("pub fn enable(",1)[0];
  assert.doesNotMatch(views,/remember\(|states\.insert|stamps\.insert/,"Polling must not overwrite the verified synchronization cache");
  assert.match(views,/snapshot_state\(fingerprint\.as_deref\(\)/);
  const remember=source.split("fn remember(",2)[1].split("fn forget_stamp(",1)[0];
  assert.match(remember,/runtime\.target_fingerprint\.as_deref\(\) != Some\(fingerprint\)[\s\S]*return;/,"Late tasks must not write another target binding's cached status");
  const project=source.split("fn project(",2)[1].split("pub fn views()",1)[0];
  assert.ok(project.indexOf('request(skill, "status")')<project.indexOf('request(skill, "prepare")'));
  assert.match(project,/SkillProjectionState::Synced => return Ok\(\(\)\)/);
  assert.match(project,/SkillProjectionState::Conflict => return Err\("skillConflict"\.into\(\)\)/);
  assert.match(project,/finish_skill_upload\(&stage, ssh::SkillStageFinish::Apply\)/);
  assert.match(project,/finish_skill_upload\(&stage, ssh::SkillStageFinish::Cleanup\)/);
});

test("Skills projection is CC Switch-link based, staged, owned and metadata-triggered",()=>{
  const skills=readFileSync("src-tauri/src/features/remote_bridge/tooling/skills.rs","utf8");
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const ssh=readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs","utf8");
  const remote=readFileSync("src-tauri/src/features/remote_bridge/skill-remote.sh","utf8");
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  const runtime=readFileSync("src-tauri/src/lib.rs","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(skills,/CODEX_HOME[\s\S]*\.codex/);
  assert.match(skills,/CLAUDE_CONFIG_DIR[\s\S]*\.claude/);
  assert.match(skills,/\.cc-switch[\s\S]*skills/);
  assert.match(skills,/is_link_or_reparse/);
  assert.match(skills,/cc_switch_skill_target/);
  assert.match(skills,/is_direct_cc_switch_target/);
  assert.match(skills,/disabled: Vec<String>/);
  assert.match(skills,/remove_projection\(id\.clone\(\), false, &target, &fingerprint\)/);
  assert.match(skills,/value == "\.system"/);
  assert.match(skills,/metadata_stamp_id/);
  assert.match(bridge,/fn wait_for_monitor_tick[\s\S]*?wait\(Duration::from_secs\(2\)\)/);
  assert.match(skills,/while super::wait_for_monitor_tick\(thread::sleep\)/);
  assert.match(skills,/sleep\(Duration::from_millis\(500\)\)/);
  assert.match(skills,/MAX_FILES_PER_SKILL/);
  assert.match(skills,/MAX_SKILL_BYTES/);
  assert.match(ssh,/System32\/OpenSSH\/scp\.exe/);
  assert.match(ssh,/"-O"/);
  assert.match(remote,/\.proxyenv-owner/);
  assert.match(remote,/\.proxyenv-manifest/);
  assert.match(remote,/validate_existing "\$destination"/);
  assert.match(remote,/mv "\$stage" "\$destination"/);
  assert.doesNotMatch(remote,/scp\s+-r/);
  assert.doesNotMatch(remote,/\.bashrc|\.profile|sudo\s/);
  assert.match(commands,/remote_bridge_enable_skill/);
  assert.match(commands,/remote_bridge_disable_skill/);
  assert.match(runtime,/remote_bridge_skills/);
  assert.match(state,/enableSkill/);
  assert.match(readFileSync("src/features/remote-bridge/components/RemoteBridgeOverview.vue","utf8"),/rbSkillsTitle/);
  assert.doesNotMatch(readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8"),/rbSkillsTitle/);
  const skillsModule=readFileSync("src/features/remote-bridge/composables/useRemoteSkills.ts","utf8");
  assert.match(skillsModule,/const skillGroups = computed/);
  assert.match(skillsModule,/group\.codex/);
  assert.match(skillsModule,/group\.claude/);
  assert.match(skillsModule,/function scheduleSkillsPolling\(/);
  assert.match(page,/useRemoteSkills\(\{\s*backend: remoteBackend,/);
  assert.match(page,/scheduleSkillsPolling/);
});

test("connected bridge defaults to a concise overview and preserves advanced state in place",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const copy=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  assert.match(page,/const advancedView = ref\(false\)/);
  assert.match(page,/role="group" :aria-label="copy\.rbViewMode"/);
  assert.match(page,/:aria-pressed="!advancedView"/);
  assert.match(page,/:aria-pressed="advancedView"/);
  assert.match(page,/<RemoteBridgeAdvancedView v-show="advancedView"/);
  assert.match(page,/<RemoteBridgeOverview v-show="!advancedView"/);
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  assert.doesNotMatch(advanced,/skillsStatus|rbOverviewSkills/,"Skills management belongs only to Overview");
  assert.doesNotMatch(advanced,/class="switch-input"|capability-switch/);
  const overview=readFileSync("src/features/remote-bridge/components/RemoteBridgeOverview.vue","utf8");
  assert.match(page,/<BridgeLaunchBar v-if="live" v-show="!advancedView"/);
  assert.match(overview,/skillsExpanded = !skillsExpanded/);
  assert.doesNotMatch(page,/v-if="advancedView" class="remote-next-section"/);
  for(const key of ["rbSimpleView","rbAdvancedView","rbViewMode","rbToolsTitle","rbSkillsSummary","rbSkillNotLinked","rbConnections","rbOpenTerminal","rbDiagnostics"]) {
    assert.equal(copy.match(new RegExp(`${key}:`,"g"))?.length,4,`${key} must exist in all four locales`);
  }
});

test("overview preserves independent statuses, public port mappings, and existing action boundaries",async()=>{
  const compiled=(path)=>ts.transpileModule(readFileSync(path,"utf8"),{compilerOptions:{module:ts.ModuleKind.ESNext}}).outputText;
  const load=(path)=>import(`data:text/javascript;base64,${Buffer.from(compiled(path)).toString("base64")}`);
  const {bridgeCapabilityState,bridgeEndpointLabel,overviewToolChecking,overviewToolLabel,overviewSkillStatus,overviewServerDirectStatus}=await import(presentationModuleUrl);
  const {remoteBridgeMessages}=await load("src/shared/i18n/remote-bridge.ts");
  assert.equal(bridgeEndpointLabel("::1",7897),"[::1]:7897");
  assert.equal(bridgeCapabilityState("connected",false),"disabled");
  assert.equal(bridgeCapabilityState("connected",true),"healthy");
  assert.equal(bridgeCapabilityState("connecting",true),"checking");
  assert.equal(bridgeCapabilityState("stale",true),"warning");
  assert.equal(bridgeCapabilityState("unavailable",true),"failed");
  const summary={cc:{},ccStatus:"connected",claudeProfileState:"synced",toolInstallations:[{tool:"codex",state:"installed",version:"0.134.0"},{tool:"claude",state:"installed",version:"2.1.227"}]};
  for(const copy of Object.values(remoteBridgeMessages)) {
    assert.deepEqual(overviewServerDirectStatus(copy,"healthy"),{state:"healthy",label:copy.rbOverviewDirectAvailable});
    assert.deepEqual(overviewServerDirectStatus(copy,"failed"),{state:"warning",label:copy.rbOverviewDirectUnavailable});
    assert.deepEqual(overviewServerDirectStatus(copy,"warning"),{state:"idle",label:copy.rbOverviewDirectUnknown});
    assert.deepEqual(overviewServerDirectStatus(copy,"idle"),{state:"idle",label:copy.rbCheckIdle});
    assert.deepEqual(overviewServerDirectStatus(copy,"checking"),{state:"checking",label:copy.rbCheckChecking});
    assert.equal(overviewToolLabel(copy,summary,"codex",true),copy.rbOverviewConfigured,"Codex sync cannot be inferred from Claude or configured status");
    assert.equal(overviewToolLabel(copy,summary,"claude",true),copy.rbOverviewSynced);
    for (const id of ["codex", "claude"]) {
      const synced = {...summary, [id + "ProfileState"]:"synced"};
      assert.equal(overviewToolLabel(copy,synced,id,true),copy.rbOverviewSynced);
      assert.equal(overviewToolLabel(copy,synced,id,false),copy.rbNotConfigured);
      assert.equal(overviewToolLabel(copy,{...synced,[id + "ProfileState"]:"invalidLocalProfile"},id,true),copy.rbProfileInvalid);
    }
    assert.equal(overviewToolLabel(copy,summary,"claude",false),copy.rbNotConfigured);
    for (const id of ["codex", "claude"]) {
      for (const state of ["pending", "preparing"]) {
        const checking = {...summary, [`${id}State`]:state};
        assert.equal(overviewToolChecking(checking,id),true);
        for (const configured of [true,false]) assert.equal(overviewToolLabel(copy,checking,id,configured),copy.rbCheckChecking);
      }
      for (const state of ["ready", "warning"]) assert.equal(overviewToolChecking({...summary,postConnectStatus:"preparing",[`${id}State`]:state},id),false,"Finished tools do not wait for unrelated jobs");
      assert.equal(overviewToolChecking({...summary,cc:null,[`${id}State`]:"pending"},id),false,"Proxy-only connections have no AI configuration check");
      assert.equal(overviewToolChecking({...summary,postConnectStatus:"preparing"},id),true,"Pending legacy summary stays locked");
    }
    const independent = {...summary,postConnectStatus:"preparing",codexState:"ready",claudeState:"preparing"};
    assert.equal(overviewToolChecking(independent,"codex"),false);
    assert.equal(overviewToolChecking(independent,"claude"),true);
    assert.equal(overviewToolLabel(copy,{...summary,codexState:"warning"},"codex",false),copy.rbNotConfigured);
    assert.equal(overviewToolLabel(copy,{...summary,ccStatus:"unavailable"},"claude",true),copy.rbToolRouteUnavailable);
    assert.equal(overviewToolLabel(copy,{...summary,claudeProfileState:"restartRequired"},"claude",true),copy.rbOverviewRestartRequired);
    assert.equal(overviewToolLabel(copy,{...summary,claudeProfileState:"conflict"},"claude",true),copy.rbProfileConflict);
    assert.deepEqual(overviewSkillStatus(copy),{state:"disabled",label:copy.rbSkillNotLinked});
    assert.deepEqual(overviewSkillStatus(copy,{enabled:false,state:"synced"}),{state:"disabled",label:copy.rbAccessDisabled});
    assert.deepEqual(overviewSkillStatus(copy,{enabled:true,state:"conflict"}),{state:"warning",label:copy.rbSkillConflict});
    assert.deepEqual(overviewSkillStatus(copy,{enabled:true,state:"synced"}),{state:"healthy",label:copy.rbSkillSynced});
    assert.deepEqual(overviewSkillStatus(copy,{enabled:true,state:"unavailable"}),{state:"failed",label:copy.rbSkillUnavailable});
    assert.deepEqual(overviewSkillStatus(copy,{enabled:true,state:"notSynced"}),{state:"warning",label:copy.rbSkillNotSynced});
  }
  const overview=readFileSync("src/features/remote-bridge/components/RemoteBridgeOverview.vue","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(overview,/capability\.route\.local\.host, capability\.route\.local\.port/);
  assert.match(overview,/127\.0\.0\.1:\{\{ capability\.route\.remotePort \}\}/);
  assert.doesNotMatch(overview,/proxy_relay|relayPort|remoteBackend|invoke\(/);
  assert.match(overview,/capability-switch[\s\S]*:checked="!!capability\.route" :disabled="busy \|\| !connected/);
  assert.match(overview,/@click\.prevent="emit\('toggleCapability', capability\.id, !capability\.route\)"/);
  assert.match(page,/remoteBackend\.setCapability\(/);
  assert.match(overview,/:state="overviewToolConfigurationState\(summary,tool.id,tool.inspection.configured\)"/);
  assert.match(overview,/:label="tool.checking \? copy.rbInstallChecking/);
  assert.match(overview,/:disabled="busy \|\| tool\.checking \|\| !connected/);
  assert.match(page,/if \(busy\.value \|\| overviewToolChecking\(props\.summary, adapter\.id\) \|\| !canToggleRemoteTool\(props.summary,adapter.id\)\) return/);
  assert.match(overview,/:disabled="busy \|\| tool\.checking \|\| !connected/);
  assert.match(page,/emit\("connected", summary\)/);
  assert.match(page,/overviewServerDirectStatus\(props\.copy, serverDirectState\.value\)/);
  assert.match(page,/class="remote-server-globe" aria-hidden="true"/);
  assert.match(page,/copy\.rbOverviewServerDirectNetwork/);
  const launch=readFileSync("src/features/remote-bridge/components/BridgeLaunchBar.vue","utf8");
  assert.ok(launch.indexOf("rbOpenTerminal")<launch.indexOf("rbVscodeOpen"));
  assert.ok(launch.indexOf("rbVscodeOpen")<launch.indexOf("rbLaunchMobaxterm"));
  assert.doesNotMatch(launch,/v-if="summary\.target/);
  assert.match(overview,/grid-template-columns:repeat\(2,minmax\(0,1fr\)\)/);
  assert.match(overview,/@media \(max-width:760px\)/);
  assert.match(overview,/const skillsExpanded = ref\(false\)/);
  assert.match(overview,/v-show="skillsExpanded" id="bridge-skills-manager"/);
  assert.match(overview,/v-model="skillSearch" type="search"/);
  assert.match(overview,/:text="`\$\{copy\.rbOverviewSkillsHelp\} \$\{copy\.rbOverviewSkillsManageHint\}`"/);
  assert.doesNotMatch(overview,/<p[^>]*>\{\{ copy\.rbOverviewSkillsManageHint \}\}/);
  assert.match(overview,/class="switch-input bridge-skill-action" type="checkbox" role="switch"/);
  assert.match(overview,/class="secondary-action bridge-skills-manage"/);
  assert.match(overview,/<table class="bridge-skills-table"/);
  assert.match(overview,/<th scope="row"><strong>\{\{ group\.name \}\}<\/strong><\/th>/);
  assert.doesNotMatch(overview,/<strong><RemoteToolIcon :tool="agent\.tool"/);
  assert.match(overview,/:checked="!!agent\.skill\?\.enabled"/);
  assert.match(page,/class="secondary-action remote-danger remote-disconnect"[\s\S]*?<svg aria-hidden="true"/);
  assert.match(page,/\.remote-status-toolbar \.remote-disconnect \{[^}]*color:var\(--danger\)/);
  assert.match(overview,/group\.name\.toLocaleLowerCase\(\)\.includes\(query\)/);
  assert.match(overview,/emit\('toggleSkill', agent\.skill\)/);
  assert.doesNotMatch(page,/function manageSkills|@manage-skills=/);
  assert.match(page,/@toggle-skill="toggleSkill"/);
  const skillsModule=readFileSync("src/features/remote-bridge/composables/useRemoteSkills.ts","utf8");
  assert.match(skillsModule,/backend\.disableSkill\(skill\.id\)/);
  assert.match(skillsModule,/backend\.enableSkill\(skill\.id\)/);
  assert.match(page,/\.remote-connected-page \.remote-fields \{ flex:1; min-height:0; overflow-y:scroll; scrollbar-gutter:stable/);
  assert.match(overview,/\.bridge-skills-list \{[^}]*overflow-y:scroll; scrollbar-gutter:stable/);
  for(const app of ["powershell.png","vscode.ico","mobaxterm.ico"]) assert.ok(launch.includes(`/remote-apps/${app}`));
  for(const copy of Object.values(remoteBridgeMessages)) {
    for(const key of ["rbOverviewCollapse","rbOverviewSkillsCount","rbOverviewSkillsSearch","rbOverviewSkillsNoResults","rbOverviewSkillSync","rbOverviewSkillUnsync","rbOverviewSkillsManageHint"]) assert.ok(copy[key]);
    assert.match(copy.rbOverviewSkillsCount,/\{count\}/);
  }
});

test("Claude verification is a fixed isolated request and never returns model output",()=>{
  const shell=readFileSync("src-tauri/src/features/remote_bridge/remote.sh","utf8");
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const ssh=readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs","utf8");
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  const runtime=readFileSync("src-tauri/src/lib.rs","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(shell,/claude_json verify-settings "\$file" "\$previous" >"\$verify_settings"/);
  assert.match(shell,/--settings "\$verify_settings"/);
  assert.match(shell,/--setting-sources ""/);
  assert.match(shell,/--strict-mcp-config/);
  assert.match(shell,/--mcp-config '\{"mcpServers":\{\}\}'/);
  assert.match(shell,/--tools ""/);
  assert.match(shell,/--disallowedTools 'mcp__\*'/);
  assert.match(shell,/--no-session-persistence/);
  assert.match(shell,/Reply with exactly PROXYENV_VERIFY_OK/);
  assert.match(shell,/printf '\{"verification":"%s"\}/);
  assert.match(bridge,/pub fn verify_tool/);
  assert.match(ssh,/fn run_linux_script\([\s\S]*require_linux\(&target\)\?[\s\S]*execute_linux_script\(target\.remote_command\(\)\?/);
  assert.match(ssh,/credential_cache::terminal_payload/);
  assert.match(ssh,/if operation == "tool-verify" \{ 90 \} else \{ 25 \}/);
  assert.match(commands,/fn remote_bridge_tool_verify/);
  assert.match(runtime,/remote_bridge::remote_bridge_tool_verify/);
  assert.match(page,/await remoteBackend\.runDiagnostics\(\)/);
  const coordinator = readFileSync('src-tauri/src/features/remote_bridge/observability/diagnostics.rs', 'utf8');
  assert.match(coordinator,/tool\.configured[\s\S]*by_id\(tool\.id\)\.configured\(summary\)[\s\S]*tool\.verification_supported/);
  assert.match(coordinator,/run_parallel\(jobs\)\?/);
  assert.match(coordinator,/scope\.spawn\(job\)/);
  assert.match(coordinator,/RuntimeState::Pending \| RuntimeState::Preparing/);
  assert.match(coordinator,/test_for_generation\(Some\(generation\)\)/);
  assert.match(coordinator,/verify_tool_for_generation/);
  assert.match(coordinator,/verify_tool_for_generation/);
});

test("actual egress runs automatically on network connect, enable and recovery without model requests",()=>{
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const capabilities=readFileSync("src-tauri/src/features/remote_bridge/runtime/capabilities.rs","utf8");
  const reconnect=readFileSync("src-tauri/src/features/remote_bridge/runtime/reconnect.rs","utf8");
  assert.match(bridge,/fn start_post_connect\(generation: u64\) \{\s*if is_stopping\(\) \{\s*return;\s*\}\s*start_auto_proxy_test\(generation\);/);
  assert.match(capabilities,/let auto_proxy_test = change.enabled && change.capability == Capability::Proxy;/);
  assert.match(capabilities,/drop\(state\);\s*if auto_proxy_test \{\s*start_auto_proxy_test\(generation\);/);
  assert.match(reconnect,/drop\(state\);\s*start_auto_proxy_test\(job.generation\);/);
  const automatic=bridge.slice(bridge.indexOf("fn should_auto_proxy_test("),bridge.indexOf("fn test_proxy_egress("));
  assert.match(automatic,/capability_ready\(connected, summary.proxy_status\)/);
  assert.match(automatic,/summary.proxy.is_some\(\)/);
  assert.match(automatic,/general_proxy_egress.state == DiagnosticState::NotTested/);
  assert.match(automatic,/test_proxy_egress\(Some\(generation\), true\)/);
  assert.doesNotMatch(automatic,/run_all\(|verify_tool/);
  const probe=bridge.slice(bridge.indexOf("fn test_proxy_egress("),bridge.indexOf("fn elapsed_ms("));
  assert.match(probe,/let mut state = lock\(\)\?;[\s\S]*connection_generation != expected[\s\S]*only_unchecked && !should_auto_proxy_test[\s\S]*general_proxy_egress.begin\(\)/);
  assert.match(probe,/"operation":"test"/);
  assert.match(probe,/state.connection_generation != generation[\s\S]*current\(ticket\)/);
  assert.match(bridge,/test_proxy_egress\(expected_generation, false\)/,"Manual diagnostics can rerun cached checks");
});

test("M7 keeps VS Code Server context and extension location conservative",()=>{
  const ssh=readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs","utf8");
  const vscode=readFileSync("src-tauri/src/features/remote_bridge/integrations/vscode.rs","utf8");
  const helper=readFileSync("scripts/remote-extension/main.mjs","utf8");
  const backend=readFileSync("src-tauri/src/features/remote_bridge/tooling/extension.rs","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const dialog=readFileSync("src/features/remote-bridge/components/RemoteToolDialog.vue","utf8");
  const messages=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  const runtime=readFileSync("src-tauri/src/lib.rs","utf8");
  assert.match(helper,/\.vscode-server-insiders/);
  assert.match(helper,/VSCODE_AGENT_FOLDER/);
  assert.match(helper,/status = selected \? 'detected' : contexts\.length \? 'ambiguous' : 'unsupported'/);
  assert.match(helper,/candidateCount: candidates\.length/);
  assert.match(helper,/versions\.length === 1 \? versions\[0\] : ''/);
  assert.doesNotMatch(helper,/const candidate = candidates\.length === 1/);
  assert.match(backend,/pub struct VscodeRemoteContext/);
  assert.match(backend,/selection\.tool == "codex" && !selection\.restore/);
  assert.match(state,/export type ExtensionLocationState = "locationUnknown" \| "activeUnknown" \| "remoteConfirmed"/);
  assert.match(messages,/Developer: Show Running Extensions/);
  assert.match(dialog,/locationConfirmed\.value = false;\s+inspection\.value = undefined/);
  assert.match(page,/remoteBackend\.revealTargetConfig/);
  assert.match(page,/remoteBackend\.openVscodeSettings/);
  assert.match(commands,/remote_bridge_reveal_target_config/);
  assert.match(runtime,/remote_bridge_open_vscode_settings/);
  assert.match(ssh,/pub fn target_config_path/);
  assert.match(vscode,/ssh::target_config_path/);
  assert.match(vscode,/System::new_all/);
  assert.match(vscode,/process\.exe\(\)/);
  const setupStart=page.indexOf('<div v-if="!live" class="remote-setup-grid">');
  const connectedStart=page.indexOf('<template v-else>',setupStart);
  assert.ok(setupStart>=0 && connectedStart>setupStart,"Setup and connected workspace boundaries must both exist");
  const targetSelection=page.slice(setupStart,connectedStart);
  assert.doesNotMatch(targetSelection,/launchSshTerminal/);
  assert.doesNotMatch(targetSelection,/remoteBackend\.openVscode\(/);
  assert.doesNotMatch(targetSelection,/launchMobaxterm/);
  assert.match(page.slice(connectedStart),/@mobaxterm="perform\(openMobaxterm\)"/);
  const launch=readFileSync("src/features/remote-bridge/components/BridgeLaunchBar.vue","utf8");
  assert.match(launch,/:disabled="busy \|\| !connected \|\| !target\?\.canOpenMobaxterm"/);
});

test("two-step setup auto-connects after interactive authentication and keeps one stable modal shell",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const auth=readFileSync(interactiveAuthPath,"utf8");
  const flow=readFileSync(connectionFlowPath,"utf8");
  assert.match(page,/@click="startConnection"/);
  assert.doesNotMatch(page,/@click="checkTarget"/);
  assert.match(auth,/outcome\.operation === "check"[\s\S]*connectPrepared\(request\(\), isCurrent\)/);
  assert.match(auth,/connectionPhase\.value = "building"/);
  assert.match(flow,/async function finishConnectionUi\(summary: BridgeSummary\)[\s\S]*emit\("connected", summary\)[\s\S]*connectionPhase\.value = "idle"/);
  assert.match(flow,/bridgeErrorCode\(cause\) !== "portInUse"/);
  assert.match(flow,/remoteBackend\.allocatePorts\(selected\.targetId, false\)/);
  assert.match(page,/connectionPhase === 'failed' \|\| authSession\?\.status !== 'succeeded'/);
  assert.match(page,/\.remote-auth-dialog \{[^}]*width:min\(400px,calc\(100vw - 40px\)\)[^}]*max-height:calc\(100vh - 40px\)/);
  assert.doesNotMatch(page,/\.remote-auth-dialog \{[^}]*height:min\(/);
  assert.match(page,/authInteractionVisible/);
  assert.match(page,/authSurfaceVisible/);
  assert.match(auth,/const visibleAuthPrompt = computed\(\(\) => authPrompt\.value \?\? lastAuthPrompt\.value\)/);
  assert.match(page,/\["authenticating", "building", "succeeded"\]\.includes\(connectionPhase\.value\)/);
  assert.doesNotMatch(page,/remote-auth-context|remote-auth-progress/);
  assert.match(auth,/connectionPhase\.value = "authenticating";[\s\S]*dialog\.show\(\)[\s\S]*sshAuthBegin/);
  assert.match(page,/show: \(\) => authDialog\.value\?\.showModal\(\)/);
  assert.match(auth,/submittedAuthMask\.value = visibleAuthPrompt\.value\?\.secret \? "••••••••" : ""/);
  assert.match(page,/:value="authInputValue"/);
  assert.match(page,/:disabled="authIsHostConfirmation \|\| !authCanRespond \|\| authSubmitting"/);
  assert.equal((page.match(/@click="startConnection"/g)??[]).length,1);
});

test("SSH authentication errors use global notifications and copy only displayed information",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/useNotification\(\(\) => authSession.value\?\.error \? authErrorMessage.value/);
  assert.doesNotMatch(page,/remote-auth-error-slot|aria-describedby="authErrorMessage/);
  assert.match(page,/\.remote-auth-dialog pre \{[^}]*user-select:text/);
  const copyAction=page.slice(page.indexOf("async function copyAuthPrompt()"),page.indexOf("watch([() => visibleAuthPrompt.value?.message"));
  assert.match(copyAction,/await copyText\(\[prompt, authErrorMessage.value\]/);
  assert.doesNotMatch(copyAction,/authResponse\.value|submittedAuthMask\.value|sshAuthSubmit/);
  assert.match(page,/@click="copyAuthPrompt"/);
  assert.match(page,/remote-auth-rejected/);
  const clipboard=readFileSync("src/shared/utils/clipboard.ts","utf8");
  assert.match(clipboard,/document\.querySelector\("dialog\[open\]"\) \?\? document\.body/);
});

test("SSH authentication dialog keeps a compact width and input-to-action spacing",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/\.confirmation-dialog\.remote-auth-dialog \{[^}]*width:min\(400px,calc\(100vw - 40px\)\)[^}]*max-height:calc\(100vh - 40px\)/);
  assert.match(page,/\.confirmation-dialog\.remote-auth-dialog > form \{[^}]*padding:20px/);
  assert.match(page,/\.remote-auth-dialog \.confirmation-actions \{[^}]*flex:none[^}]*margin-top:8px/);
  assert.match(page,/\.remote-auth-field input \{[^}]*height:40px/);
  assert.match(page,/\.remote-auth-dialog > form \{[^}]*overflow-y:auto/);
});

test("SSH polling does not steal selection from other authentication text", async t => {
  const { nextTick } = await import("vue");
  const source = readFileSync(interactiveAuthPath, "utf8");
  const sources = source.match(/watch\(\s*\/\/ Watch primitive values separately:[^\n]*\n\s*(\[[\s\S]*?\]),\s*async \(\) =>/);
  assert.ok(sources, "Authentication focus must watch individual primitive values");
  const snapshot = (id = "prompt-1", status = "waitingUser", attempt = 1, type = "password") => ({
    sessionId: "session", prompt: { id, type, attempt }, status,
  });
  let focusUpdates = 0;
  let next;
  const auth = mountInteractiveAuth(t, {
    dialog: { focusPrompt() { focusUpdates++; } },
    backend: { sshAuthBegin: async () => snapshot(), sshAuthState: async () => next },
  });
  await auth.beginInteractiveAuth("check");
  await nextTick();
  await nextTick();
  assert.equal(focusUpdates, 1, "First prompt may focus the input");
  for (let poll = 0; poll < 5; poll++) {
    next = snapshot();
    await auth.runTimer();
    await nextTick();
  }
  assert.equal(focusUpdates, 1, "Fresh objects containing the same prompt must preserve selection");
  for (const [index, change] of [snapshot("prompt-2"), snapshot("prompt-2", "waitingUser", 2), snapshot("prompt-2", "waitingUser", 2, "keyboardInteractive")].entries()) {
    next = change;
    await auth.runTimer();
    await nextTick();
    await nextTick();
    assert.equal(focusUpdates, index + 2, "Only a changed ID, attempt or type may focus the input again");
  }
});

test("bridge construction keeps disabled loading actions and omits detached busy text",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/const live = computed\(\(\) => \{\s*const windowsLive = props\.summary\.targetPlatform === "windows"\s*&& props\.summary\.windowsBridge\?\.approvalState === "approved"\s*&& props\.summary\.windowsBridge\?\.transport === "connected";\s*return \(props\.summary\.targetPlatform !== "windows" \|\| windowsLive\)\s*&& !establishingBridge\.value/);
  assert.match(page,/:disabled="busy \|\| establishingBridge \|\| !canStartConnection"/);
  assert.match(page,/establishingBridge \? copy\.rbEstablishingBridge : copy\.rbConnect/);
  assert.match(page,/v-if="authInteractionVisible \|\| authSurfaceVisible"/);
  assert.match(page,/useNotification\(\(\) => feedback.value && feedback.value !== "ports" \? feedbackText.value/);
  assert.doesNotMatch(page,/<p[^>]*class="remote-feedback"/);
  assert.doesNotMatch(page,/busy \? copy\.rbBusy/);
  assert.match(page,/@media \(prefers-reduced-motion:reduce\)/);
});

test("MobaXterm launch is available only from the connected overview",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const groups=readFileSync("src/features/remote-bridge/components/RemoteTargetGroups.vue","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/models.rs","utf8");
  const ssh=readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs","utf8");
  assert.match(state,/canOpenMobaxterm: boolean/);
  assert.match(bridge,/pub can_open_mobaxterm: bool/);
  assert.match(ssh,/let can_open_mobaxterm = mobaxterm::available\(\)/);
  assert.match(ssh,/mobaxterm::launch_application\(\)/);
  assert.doesNotMatch(groups,/canOpenMobaxterm|openMoba|rbLaunchMobaxterm/);
  const launch=readFileSync("src/features/remote-bridge/components/BridgeLaunchBar.vue","utf8");
  assert.match(launch,/target\?\.canOpenMobaxterm/);
  assert.doesNotMatch(page,/@open-moba=/);
  const advancedStart=page.indexOf('<section v-if="summary.proxy" v-show="advancedView"');
  const advancedEnd=page.indexOf('</section>',advancedStart);
  assert.doesNotMatch(page.slice(advancedStart,advancedEnd),/launchMobaxterm/);
});

test("MobaXterm handoff exposes the shared environment action without claiming AI activation",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const launch=readFileSync("src/features/remote-bridge/components/BridgeLaunchBar.vue","utf8");
  assert.match(page,/@copy-environment="copySessionEnvironment"/);
  assert.match(page,/:can-copy="!!summary\.proxy && summary\.proxyStatus === 'connected'"/);
  assert.match(launch,/class="secondary-action bridge-launch-copy"/);
  assert.match(launch,/@click="emit\('copyEnvironment'\)"/);
  assert.match(launch,/\.bridge-launch-copy \{ margin-left:auto; \}/);
  assert.match(page,/const command = await resolveSessionCommand\(\)[\s\S]*await copyText\(command\)/);
  assert.match(page,/async function openMobaxterm\(\)[\s\S]*await remoteBackend\.launchMobaxterm[\s\S]*mobaOpened\.value = true/);
  assert.match(page,/@mobaxterm="perform\(openMobaxterm\)"/);
  assert.match(launch,/rbMobaConnectionHint[\s\S]*rbExternalTerminalProxyHint[\s\S]*rbExternalTerminalAiHint/);
  const advanced=readFileSync("src/features/remote-bridge/components/RemoteBridgeAdvancedView.vue","utf8");
  assert.match(advanced,/rbAdvExternalTerminal[\s\S]*rbAdvManualLoadHelp/);
  assert.match(advanced,/@click="emit\('copyEnvironment'\)"/);
  assert.doesNotMatch(advanced,/sessionToken|Proxy-Authorization|X-ProxyEnv-Session/);
  assert.match(page,/watch\(sshConnected[\s\S]*mobaOpened\.value = false/);
});

test("VS Code and MobaXterm share localized terminal setup help, including available targets",()=>{
  const launch=readFileSync("src/features/remote-bridge/components/BridgeLaunchBar.vue","utf8");
  assert.doesNotMatch(launch,/<HelpTooltip v-if="!target\?\.canOpenVscode"/);
  assert.match(launch,/target\?\.canOpenVscode \? `\$\{copy\.rbVscodeConnectionHint\} \$\{copy\.rbExternalTerminalProxyHint\} \$\{copy\.rbExternalTerminalAiHint\}` : copy\.rbOverviewVscodeUnavailable/);
  assert.match(launch,/target\?\.canOpenMobaxterm \? `\$\{copy\.rbMobaConnectionHint\} \$\{copy\.rbExternalTerminalProxyHint\} \$\{copy\.rbExternalTerminalAiHint\}` : copy\.rbOverviewMobaUnavailable/);
  const messages=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  for(const key of ["rbVscodeConnectionHint","rbExternalTerminalProxyHint","rbExternalTerminalAiHint"]) {
    assert.equal((messages.match(new RegExp(`${key}:`,"g"))??[]).length,4,`${key} exists in all four languages`);
  }
  assert.match(messages,/每个新终端都需要执行一次/);
  assert.match(messages,/不会修改已运行的 VS Code 插件环境/);
  assert.match(messages,/仅使用 AI 路由无需执行终端配置命令/);
});

test("terminal handoff prepares pending environment and allows AI-only plain terminals",()=>{
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const context=bridge.slice(bridge.indexOf('fn proxy_terminal_context()'),bridge.indexOf('pub fn launch_proxy_terminal()'));
  assert.match(context,/session_environment_state != RuntimeState::Ready[\s\S]*apply_session_environment[\s\S]*result\?;/);
  const manual=bridge.slice(bridge.indexOf('pub fn launch_manual_terminal()'),bridge.indexOf('pub fn config_preview('));
  assert.match(manual,/connected_terminal_context\(\)/);
  assert.doesNotMatch(manual,/proxy_terminal_context\(\)/);
  const moba=bridge.slice(bridge.indexOf('pub fn launch_mobaxterm('),bridge.indexOf('pub fn check('));
  assert.match(moba,/connected_terminal_context\(\)[\s\S]*connected_target != target_id[\s\S]*ssh::launch_mobaxterm_target/);
});

test("VS Code network error categories cross the helper and SSH boundary without configuration values",()=>{
  const helper=readFileSync('scripts/remote-extension/main.mjs','utf8');
  const ssh=readFileSync('src-tauri/src/features/remote_bridge/ssh/mod.rs','utf8');
  const linux=readFileSync('src-tauri/src/features/remote_bridge/target_os/linux/mod.rs','utf8');
  assert.match(ssh,/linux::parse_extension_output/);
  for (const code of ['vscodeNetworkBusy','vscodeNetworkConflict','vscodeNetworkUnsafe']) {
    assert.ok(helper.includes(code));
    assert.ok(linux.includes(`"${code}"`));
  }
  assert.match(helper,/error\.message === 'unsafePath'[\s\S]*fail\('vscodeNetworkUnsafe'\)/);
  assert.match(helper,/error\.message === 'configConflict'[\s\S]*fail\('vscodeNetworkConflict'\)/);
});

test("core bridge becomes usable before optional setup and reconnect retries the retained session",()=>{
  const bridge=readFileSync("src-tauri/src/features/remote_bridge/mod.rs","utf8");
  const reconnect=readFileSync("src-tauri/src/features/remote_bridge/runtime/reconnect.rs","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const flow=readFileSync(connectionFlowPath,"utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  assert.match(bridge,/prepare_post_connect\(&mut summary\)[\s\S]*state\.summary = summary[\s\S]*start_post_connect\(generation\)/);
  assert.match(bridge,/sessionEnv\.apply/);
  assert.match(bridge,/vscodeNetwork\.refresh/);
  assert.match(bridge,/postConnect\.total/);
  assert.match(reconnect,/pub\(super\) fn resume\(state: &mut Store\)/);
  assert.doesNotMatch(reconnect,/reconnect_probe/);
  assert.match(reconnect,/1 => 1,[\s\S]*2 => 2,[\s\S]*3 => 4,[\s\S]*4 => 8,[\s\S]*5 => 15,[\s\S]*_ => 30/);
  assert.match(state,/retryReconnect: \(\) => invoke<BridgeSummary>\("remote_bridge_retry_reconnect"\)/);
  assert.match(flow,/await remoteBackend\.retryReconnect\(\)/);
  assert.match(page,/remote-post-connect/);
});

test("remote workspace adapts to the remaining window area without clipping connection actions",()=>{
  const shell=readFileSync("src/shared/styles/index.css","utf8");
  const app=readFileSync("src/app/AppShell.vue","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(shell,/\.app-frame \{[^}]*width: 100%;[^}]*height: 100dvh/);
  assert.doesNotMatch(shell,/width: min\(880px, 100%\)/);
  assert.match(shell,/\.view-stage \{[^}]*min-height: 0;[^}]*flex: 1;[^}]*overflow: auto/);
  assert.match(app,/class="view-pane remote-view-pane"/);
  assert.match(page,/\.remote-bridge-page\.remote-setup-page \{ height:100%;/);
  assert.doesNotMatch(page,/100dvh - 71px|minmax\(326px|minmax\(342px/);
  assert.match(page,/class="remote-current-content"/);
  assert.match(page,/\.remote-current-content \{[^}]*min-height:0;[^}]*overflow-y:auto/);
  assert.match(page,/\.remote-setup-actions \{[^}]*flex:none/);
  assert.match(page,/grid-template-columns:minmax\(0,\.9fr\) minmax\(0,1\.1fr\)/);
});

test("remote SSH empty state finishes actions before random scenes and duets with bounded motion",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const mascot=readFileSync("src/features/remote-bridge/components/RemoteEmptyMascot.vue","utf8");
  const sprite=readFileSync("src/features/remote-bridge/components/PixelMascotSprite.vue","utf8");
  const game=readFileSync("src/features/remote-bridge/components/PixelMascotGame.vue","utf8");
  assert.match(page,/<div v-else class="remote-current-empty">[\s\S]*?copy\.rbNoSelectionHint[\s\S]*?<RemoteEmptyMascot :paused="visible === false" \/>/);
  assert.match(mascot,/const scene = ref\(randomChoice\(soloScenes\)\)/);
  assert.match(mascot,/sceneId\.value % 3 === 2 \? duoScenes/);
  assert.doesNotMatch(mascot,/mode="out-in"/);
  assert.match(mascot,/@complete="finishActor\(kind, \$event\)"/);
  assert.match(mascot,/generation !== sceneId\.value \|\| completedActors\.has\(kind\)/);
  assert.match(mascot,/completedActors\.size === scene\.value\.kinds\.length/);
  assert.match(sprite,/@animationend\.self="emit\('complete', generation\)"/);
  assert.match(sprite,/<span class="pixel-mascot pixel-mascot__clock"[^>]*@animationend\.self/);
  assert.doesNotMatch(sprite,/<g class="pixel-mascot__actor"[^>]*@animationend/);
  assert.match(sprite,/animation:scene-complete var\(--mascot-scene-duration\) linear 1 both/);
  assert.match(sprite,/animation-duration:var\(--mascot-scene-duration\) !important/);
  assert.match(mascot,/:deep\(\*:not\(\.pixel-mascot__clock\)\)/);
  assert.match(sprite,/animation-iteration-count:var\(--mascot-iterations\)/);
  assert.match(mascot,/height:144px/);
  assert.doesNotMatch(mascot,/setInterval|setTimeout|requestAnimationFrame|fetch\(/);
  assert.match(mascot,/new IntersectionObserver/);
  assert.match(mascot,/observer\?\.disconnect\(\)/);
  assert.match(mascot,/document\.removeEventListener\("visibilitychange"/);
  assert.match(mascot,/aria-hidden="true"/);
  assert.match(mascot,/animation-play-state:paused !important/);
  assert.match(mascot,/prefers-reduced-motion:reduce[\s\S]*animation:none !important/);
  assert.match(sprite,/shape-rendering:crispEdges; image-rendering:pixelated/);
  assert.match(sprite,/--claude-body:#e5a08a/);
  assert.match(sprite,/--codex-body:#91a8df/);
  assert.match(sprite,/class="claude-silhouette"/);
  assert.match(sprite,/H32v12h-8V68H12V44h12Z/); // Left short limb ends at the same height as the right.
  assert.match(sprite,/<path class="codex-outline"/);
  assert.match(sprite,/<path class="codex-blob"/);
  assert.doesNotMatch(mascot,/M18 4h4v6h6v4h-6v6h-4v-6h-6v-4h6Z/);
  assert.match(mascot,/scene\.action === 'game'/);
  assert.match(mascot,/class="pixel-shared-prop pixel-shared-plant"/);
  assert.match(game,/pixel-fighter--claude/);
  assert.match(game,/pixel-fighter--codex/);
  assert.match(sprite,/v-if="!sharedPlant" class="solo-plant"/);
  assert.match(sprite,/@keyframes coffee-sip/);
  assert.match(sprite,/@keyframes code-pulse/);
  assert.match(sprite,/@keyframes page-turn/);
  assert.match(sprite,/\.pixel-mascot--sleep \.claude-eye \{ animation:none/);
  assert.match(sprite,/data-theme="dark"/);
});

test("SSH connection manager keeps credentials out and promotes edited imports to full ProxyEnv copies",()=>{
  const store=readFileSync("src-tauri/src/features/remote_bridge/runtime/connections.rs","utf8");
  const moba=readFileSync("src-tauri/src/features/remote_bridge/integrations/mobaxterm.rs","utf8");
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(store,/pub struct ManualConnectionInput/);
  assert.match(store,/ManualAuthentication::Automatic/);
  assert.match(store,/ManualAuthentication::Password/);
  assert.match(store,/symlink_metadata/);
  assert.doesNotMatch(store,/pub\s+(password|passphrase|credential)\s*:/i);
  assert.match(moba,/\.arg|\.args\(bookmark_arguments/);
  assert.match(moba,/"-i"\.into\(\)/);
  assert.match(moba,/"-bookmark"\.into\(\)/);
  assert.match(moba,/pub fn launch_application\(\)/);
  assert.match(moba,/dirs::desktop_dir\(\)/);
  assert.match(state,/addConnection: .*remote_bridge_add_connection/);
  assert.match(state,/updateConnection: .*remote_bridge_update_connection/);
  assert.match(state,/removeConnection: .*remote_bridge_remove_connection/);
  assert.match(page,/copy\.rbAddConnection/);
  const toolbar=page.slice(page.indexOf('<div class="remote-status-toolbar">'),page.indexOf('<fieldset',page.indexOf('<div class="remote-status-toolbar">')));
  assert.ok(toolbar.indexOf('copy.rbAddConnection') < toolbar.indexOf('copy.rbRefresh'));
  const setupActions=page.slice(page.indexOf('<div class="remote-setup-actions">'),page.indexOf('</div>',page.indexOf('<div class="remote-setup-actions">')));
  assert.doesNotMatch(setupActions,/copy\.rbAddConnection/);
  assert.match(page,/newConnection\.authentication === 'identityFile'/);
  const validation=readFileSync("src/features/remote-bridge/connection-validation.ts","utf8");
  assert.match(validation,/function destinationInputValid\(value: string\)/);
  assert.match(page,/copy\.rbConnectionDestinationInvalid/);
  const authenticationChoices=page.slice(page.indexOf('<fieldset class="remote-auth-choice">'),page.indexOf('</fieldset>',page.indexOf('<fieldset class="remote-auth-choice">')));
  assert.ok(authenticationChoices.indexOf('value="password"') < authenticationChoices.indexOf('value="automatic"'));
  assert.match(page,/newConnection = ref<ManualConnectionInput>\(\{[^}]*authentication: "password"/);
  assert.match(page,/function openConnectionDialog\(\)[\s\S]*newConnection\.value = \{[^}]*authentication: "password"/);
  assert.match(page,/sourceTargetNames/);
  assert.match(page,/hiddenSourceTargets/);
  assert.match(page,/editingManualId/);
  assert.match(page,/copyingSourceId/);
  assert.match(page,/remoteBackend\.updateConnection\(editingManualId\.value, input\)/);
  assert.match(page,/target\.authenticationMethod === "password"/);
  assert.match(page,/hiddenSourceTargets\.value = new Set\(hiddenSourceTargets\.value\)\.add\(sourceCopyId\)/);
  assert.doesNotMatch(page,/editConnectionDialog/);
  assert.match(page,/proxyenv\.remoteBridge\.lastTargetId/);
  assert.match(page,/localStorage\.setItem\(lastTargetStorageKey, nextTarget\)/);
  assert.match(page,/copy\.rbConnectionCopyEditHint/);
});

test("SSH connection explanations reuse question-mark tooltips without hiding validation",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const dialog=page.slice(page.indexOf('<dialog ref="connectionDialog"'),page.indexOf('<dialog ref="removeConnectionDialog"'));
  for(const hint of ["rbConnectionDestinationHint","rbConnectionPortHint","rbConnectionAuthPasswordHint","rbConnectionAuthAutomaticHint","rbConnectionIdentityHint"]) {
    assert.match(dialog,new RegExp(`<HelpTooltip[^>]*:text="copy\\.${hint}"`));
    assert.doesNotMatch(dialog,new RegExp(`<small[^>]*>\\{\\{ copy\\.${hint} \\}\\}`));
  }
  assert.doesNotMatch(dialog,/<p v-if="editingManualId \|\| copyingSourceId"/);
  for (const field of ["name", "destination", "port", "identity"]) assert.match(dialog,new RegExp(`<FieldValidation id="remote-${field}-error"`));
  assert.doesNotMatch(dialog,/class="remote-field-error"/);
  assert.match(dialog,/:aria-invalid="!!connectionFieldErrors.destination"/);
  assert.match(dialog,/<form novalidate/);
  assert.match(page,/useNotification\(connectionSaveErrorText, "error", "remote-connection-save"\)/);
  assert.match(dialog,/value="password"/);
  const tooltip=readFileSync("src/shared/components/HelpTooltip.vue","utf8");
  assert.match(tooltip,/closest<HTMLElement>\("dialog\[open\]"\) \?\? "body"/);
  assert.match(tooltip,/<Teleport :to="tooltipTarget">/);
  assert.match(tooltip,/@mouseenter="showTooltip"/);
  assert.match(tooltip,/@focus="showTooltip"/);
});

test("SSH identity selection uses a native picker and validates without copying key material",()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  assert.match(page,/@click="pickIdentityFile"/);
  assert.match(page,/<div class="remote-identity-option"/);
  assert.match(page,/<button v-if="newConnection.authentication === 'identityFile'"[^>]*@click="pickIdentityFile"/);
  assert.match(page,/\.remote-identity-option \{[^}]*min-height:36px/);
  assert.match(page,/\.remote-identity-option \.secondary-action \{[^}]*min-height:30px/);
  assert.match(page,/\.remote-identity-name.inactive \{ visibility:hidden/);
  assert.doesNotMatch(page,/<div v-if="newConnection.authentication === 'identityFile'"/);
  assert.match(page,/class="remote-identity-name"/);
  assert.doesNotMatch(page,/v-model="newConnection.identityFile"/);
  assert.match(page,/if \(selected && connectionDialog\.value\?\.open/);
  const state=readFileSync("src/features/remote-bridge/state.ts","utf8");
  assert.match(page,/remoteBackend\.pickIdentityFile\(newConnection\.value\.identityFile\)/);
  assert.match(state,/invoke<string \| null>\("remote_bridge_pick_identity_file", \{ initialPath \}\)/);
  const commands=readFileSync("src-tauri/src/commands/remote_bridge.rs","utf8");
  assert.match(commands,/dialog\.blocking_pick_file\(\)/);
  assert.match(commands,/validate_identity_file\(path\)\.ok\(\)/);
  assert.match(commands,/dialog\.set_directory\(parent\)/);
  assert.match(commands,/dialog\.set_file_name\(name\)/);
  assert.match(commands,/validate_identity_file\(path\)\.map\(Some\)/);
  const backend=readFileSync("src-tauri/src/features/remote_bridge/runtime/connections.rs","utf8");
  assert.match(backend,/safe_read_first_line\(&path, 1024 \* 1024\)/);
  assert.match(backend,/identityFileUnsupported/);
  const localFile=readFileSync("src-tauri/src/services/local_file.rs","utf8");
  assert.match(localFile,/let mut reader = file\.take\(64\)/);
  assert.match(localFile,/reader\.read\(&mut byte\)/);
  assert.match(readFileSync("src-tauri/src/lib.rs","utf8"),/remote_bridge_pick_identity_file/);
});

test("SSH form uses Unicode name limits and actionable localized errors",async()=>{
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const validation=readFileSync("src/features/remote-bridge/connection-validation.ts","utf8");
  const functionSource=validation.match(/function displayNameInputValid\(value: string\): boolean \{[\s\S]*?\n\}/)?.[0];
  assert.ok(functionSource);
  const limit=Number(validation.match(/const connectionNameLimit = (\d+);/)?.[1]);
  assert.equal(limit,32);
  const source=`const connectionNameLimit=${limit};\n${functionSource}\nexport {displayNameInputValid};`;
  const compiled=ts.transpileModule(source,{compilerOptions:{module:ts.ModuleKind.ESNext,target:ts.ScriptTarget.ES2022}}).outputText;
  const {displayNameInputValid}=await import(`data:text/javascript;base64,${Buffer.from(compiled).toString("base64")}`);
  for(const name of ["Lab","中文环境","中".repeat(32),"🧪".repeat(32)," Lab "]) assert.equal(displayNameInputValid(name),true);
  for(const name of ["","   ","x".repeat(33),"中".repeat(33),"🧪".repeat(33),"a\u0007b","a\u0085b"]) assert.equal(displayNameInputValid(name),false);
  const limiterSource=page.match(/function limitConnectionName\(event: Event\) \{[\s\S]*?\n\}/)?.[0];
  assert.ok(limiterSource);
  const limiterCompiled=ts.transpileModule(`const connectionNameLimit=32; const newConnection={value:{displayName:""}}; ${limiterSource}\nexport {limitConnectionName,newConnection};`,{compilerOptions:{module:ts.ModuleKind.ESNext,target:ts.ScriptTarget.ES2022}}).outputText;
  const {limitConnectionName,newConnection}=await import(`data:text/javascript;base64,${Buffer.from(limiterCompiled).toString("base64")}`);
  for(const name of ["x".repeat(33),"中".repeat(33),"🧪".repeat(33)]) {
    const target={value:name};
    limitConnectionName({target,isComposing:false});
    assert.equal([...target.value].length,32);
    assert.equal(newConnection.value.displayName,target.value);
  }
  const composing={value:"中".repeat(33)};
  limitConnectionName({target:composing,isComposing:true});
  assert.equal([...composing.value].length,33);
  assert.match(page,/@compositionend="limitConnectionName"/);
  assert.match(page,/Number\.isInteger\(newConnection.value.port\)/);
  assert.match(page,/querySelector<HTMLElement>\('\[aria-invalid="true"\]'/);
  assert.match(page,/if \(onError\) onError\(cause\);\s+else error.value = cause/);
  const field=readFileSync("src/shared/components/FieldValidation.vue","utf8");
  assert.match(field,/<HelpTooltip[^>]*tone="error"/);
  assert.match(field,/:id="id" class="field-validation-description"/);
  const messagesSource=readFileSync("src/shared/i18n/remote-bridge.ts","utf8");
  const messagesCompiled=ts.transpileModule(messagesSource,{compilerOptions:{module:ts.ModuleKind.ESNext}}).outputText;
  const {remoteBridgeMessages,bridgeError}=await import(`data:text/javascript;base64,${Buffer.from(messagesCompiled).toString("base64")}`);
  for(const copy of Object.values(remoteBridgeMessages)) {
    assert.equal(bridgeError("Command remote_bridge_pick_identity_file not found",copy),copy.rbBackendRestartRequired);
    for(const [code,key] of Object.entries({invalidConnectionName:"rbConnectionNameInvalid",invalidConnectionDestination:"rbConnectionDestinationInvalid",invalidConnectionPort:"rbConnectionPortInvalid",connectionLimitReached:"rbConnectionLimitError"})) assert.equal(bridgeError({code,phase:"targetWrite"},copy),copy[key]);
  }
});

test("remote target paths reuse the Windows extended-path display cleanup",async()=>{
  const source=readFileSync("src/shared/utils/path.ts","utf8");
  const compiled=ts.transpileModule(source,{compilerOptions:{module:ts.ModuleKind.ESNext}}).outputText;
  const {withoutWindowsExtendedPathPrefix}=await import(`data:text/javascript;base64,${Buffer.from(compiled).toString("base64")}`);
  assert.equal(withoutWindowsExtendedPathPrefix("\\\\?\\C:\\Users\\demo\\.ssh\\config"),"C:\\Users\\demo\\.ssh\\config");
  assert.equal(withoutWindowsExtendedPathPrefix("\\??\\D:\\SSH\\config"),"D:\\SSH\\config");
  assert.equal(withoutWindowsExtendedPathPrefix("\\\\?\\UNC\\server\\share\\config"),"\\\\server\\share\\config");
  const page=readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue","utf8");
  const targetCopies=readFileSync("src/features/remote-bridge/target-copies.ts","utf8");
  assert.match(page,/applyTargetCopies\(await remoteBackend\.targets\(\)/);
  assert.match(targetCopies,/withoutWindowsExtendedPathPrefix\(target\.configPath\)/);
  assert.match(page,/withoutWindowsExtendedPathPrefix\(activeTarget\.configPath\)/);
});

test("Windows connection info assistant keeps PowerShell query strictly read-only and localized across four locales", async () => {
  const helperSource = readFileSync("src/features/remote-bridge/windows-connection-help.ts", "utf8");
  const helperCompiled = ts.transpileModule(helperSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { WINDOWS_CONNECTION_QUERY_COMMAND, WINDOWS_SSH_ADDRESS_EXAMPLES } = await import(
    `data:text/javascript;base64,${Buffer.from(helperCompiled).toString("base64")}`
  );
  for (const required of [
    "$env:COMPUTERNAME",
    "whoami",
    "Get-LocalUser -SID $sid",
    "PowerShell process identity",
    "$user -and !$entra",
    "Get-Service -Name sshd",
    "Get-NetIPAddress -AddressFamily IPv4",
    "-notlike '127.*'",
    "-notlike '169.254.*'",
    "DefaultSSHPort    : 22",
    "local IP != remotely reachable",
  ]) {
    assert.ok(WINDOWS_CONNECTION_QUERY_COMMAND.includes(required), `missing ${required}`);
  }
  for (const forbidden of [
    "New-LocalUser",
    "Set-LocalUser",
    "net user",
    "Add-WindowsCapability",
    "Start-Service",
    "Set-Service",
    "Set-NetFirewall",
    "New-NetFirewall",
    "netsh",
    "Invoke-WebRequest",
    "Invoke-RestMethod",
    "curl ",
    "Out-File",
    "Set-Content",
    "Set-ItemProperty",
    "Get-Credential",
    "ConvertFrom-SecureString",
  ]) {
    assert.ok(!WINDOWS_CONNECTION_QUERY_COMMAND.toLowerCase().includes(forbidden.toLowerCase()), `forbidden ${forbidden}`);
  }
  assert.equal(WINDOWS_SSH_ADDRESS_EXAMPLES.localAccount, "alice@192.168.1.24");
  assert.equal(WINDOWS_SSH_ADDRESS_EXAMPLES.domainAccount, "CONTOSO\\alice@192.168.10.50");

  const page = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue", "utf8");
  const dialog = page.slice(page.indexOf('<dialog ref="connectionDialog"'), page.indexOf('<dialog ref="removeConnectionDialog"'));
  assert.match(dialog, /class="text-action remote-connection-help-trigger"[^>]*@click="connectionHelpDialog\?\.open\(\)">\{\{ copy\.rbWinConnHelpTrigger \}\}<\/button>/);
  assert.match(page, /<WindowsConnectionHelpDialog ref="connectionHelpDialog" :copy="copy" @apply-candidate="applyWindowsHelperCandidate" \/>/);

  const clipboardSource = readFileSync("src/shared/utils/clipboard.ts", "utf8");
  assert.match(clipboardSource, /querySelectorAll\("dialog\[open\]"\)/);

  const localeSource = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");
  const localeCompiled = ts.transpileModule(localeSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { remoteBridgeMessages } = await import(`data:text/javascript;base64,${Buffer.from(localeCompiled).toString("base64")}`);
  assert.equal(remoteBridgeMessages["zh-CN"].rbWinConnHelpTrigger, "如何连接？");
  assert.equal(remoteBridgeMessages["zh-CN"].rbWinConnHelpTitle, "连接 Windows 设备");
  const helpKeys = [
    "rbWinConnHelpTrigger",
    "rbWinConnHelpTitle",
    "rbWinConnHelpIntro",
    "rbWinGuideViewCommand",
    "rbWinGuideHideCommand",
    "rbWinGuideReturn",
    "rbWinGuideStep1Title",
    "rbWinGuideStep1Meta",
    "rbWinGuideStep1Hint",
    "rbWinGuideStep2Title",
    "rbWinGuideStep2Meta",
    "rbWinGuideStep2AdminNote",
    "rbWinGuideStep2DiagTitle",
    "rbWinGuideStep2DiagNote",
    "rbWinGuideStep2FirewallTitle",
    "rbWinGuideStep2FirewallHint",
    "rbWinGuideClientIpLabel",
    "rbWinGuideClientIpPlaceholder",
    "rbWinGuideSshPortLabel",
    "rbWinGuideClientIpRequired",
    "rbWinGuideScopedAddTitle",
    "rbWinGuideScopedAddNote",
    "rbWinGuideScopedRemoveTitle",
    "rbWinGuideAdvancedTitle",
    "rbWinGuideAdvancedHint",
    "rbWinGuidePrivateProfileTitle",
    "rbWinGuidePrivateProfileNote",
    "rbWinGuideStep3Title",
    "rbWinGuideStep3Meta",
    "rbWinGuideStep3Hint",
    "rbWinGuideFaqTitle",
    "rbWinGuideFaqPinTitle",
    "rbWinGuideFaqPinBody",
    "rbWinGuideFaqKeyTitle",
    "rbWinGuideFaqKeyBody",
    "rbWinGuideFaqAccountsTitle",
    "rbWinGuideFaqAccountsBody",
    "rbWinGuideFaqNetworkTitle",
    "rbWinGuideFaqNetworkBody",
    "rbWinConnHelpCopyCommand",
    "rbWinConnHelpCopyError",
    "rbWinConnHelpExamplesLabel",
  ];
  for (const key of helpKeys) {
    const values = Object.values(remoteBridgeMessages).map((copy) => copy[key]);
    assert.ok(values.every((value) => typeof value === "string" && value.trim().length > 0), `empty ${key}`);
    assert.equal(new Set(values).size, 4, `untranslated ${key}`);
  }
});

test("failed atomic replace rolls back and preserves a usable recovery journal",{skip:!available || !python},()=>{
  const f=fixture();try {
    assert.equal(f.run("apply").configured,true);
    const file=join(f.home,".codex/config.toml");
    const before=readFileSync(file,"utf8");
    const preview=f.run("preview");
    assert.equal(f.run("apply","codex",25722,preview.expectedHash,{TEST_FAIL_REPLACE:"1"}).error,"remoteFailed");
    assert.equal(readFileSync(file,"utf8"),before);
    assert.equal(f.run("restore").configured,false);
    assert.equal(existsSync(file),false);
  } finally { f.cleanup(); }
});
test("failed Claude shared-settings replace restores the exact original",{skip:!available || !python},()=>{
  const f=fixture();try {
    const file=join(f.home,".claude/settings.json");
    mkdirSync(dirname(file),{recursive:true});
    const original='{"theme":"dark","env":{"KEEP_ME":"yes"}}\n';
    writeFileSync(file,original);
    const preview=f.run("preview","claude");
    assert.equal(f.run("apply","claude",25721,preview.expectedHash,{TEST_FAIL_REPLACE:"1"}).error,"remoteFailed");
    assert.equal(readFileSync(file,"utf8"),original);
    assert.equal(existsSync(`${file}.proxyenv-original`),false);
    assert.equal(existsSync(`${file}.proxyenv-applied`),false);
  } finally { f.cleanup(); }
});

test("work package B: host key confirmation, backend probe cancellation, platform dispatch, and 4-locale error coverage", async () => {
  const page = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue", "utf8");
  const authRs = readFileSync("src-tauri/src/features/remote_bridge/ssh/ssh_auth.rs", "utf8");
  const sshRs = readFileSync("src-tauri/src/features/remote_bridge/ssh/mod.rs", "utf8");
  const commandsRs = readFileSync("src-tauri/src/commands/remote_bridge.rs", "utf8");
  const libRs = readFileSync("src-tauri/src/lib.rs", "utf8");

  // B01: retry stays hidden on hostKeyChanged; disconnected setup page does not render pre-connect platform probe UI.
  assert.doesNotMatch(page, /@probe=|@login=|rbProbePlatform|rbProbeLogin|rbPlatformUnknown/);
  assert.match(page, /<RemotePlatformStatus v-if="selectedPlatform === 'windows'"/);
  assert.match(page, /bridgeErrorCode\(authSession\?\.error \?\? error\) !== 'hostKeyChanged'/);
  assert.match(sshRs, /pub\(super\) fn probe_login_command[\s\S]*CommandMode::Interactive/);

  // B05: backend cancel_probe command stays registered and useRemoteTargetPlatform retains cancellation semantics.
  assert.match(commandsRs, /pub fn remote_bridge_cancel_probe/);
  assert.match(libRs, /commands::remote_bridge::remote_bridge_cancel_probe/);
  assert.match(authRs, /FinishingGuard::register/);

  // B06: Operation::Check checks verified_platform before sending Linux shell payload.
  assert.match(authRs, /Operation::Check =>[\s\S]*ssh::verified_platform\(&target_id, &target_fingerprint\)/);
  assert.match(authRs, /Completion::CheckUnknownPlatform/);

  // B05/B11 runtime behavior of useRemoteTargetPlatform with backend cancellation.
  const vue = await import("vue");
  const localeSource = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");
  const localeCompiled = ts.transpileModule(localeSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { remoteBridgeMessages, bridgeError } = await import(`data:text/javascript;base64,${Buffer.from(localeCompiled).toString("base64")}`);

  const platformSource = readFileSync("src/features/remote-bridge/composables/useRemoteTargetPlatform.ts", "utf8")
    .replace('import { computed, onBeforeUnmount, ref, watch, type Ref } from "vue";', "")
    .replace('import { bridgeErrorCode } from "../../../shared/i18n/remote-bridge";', "")
    .replace(/import type[^;]+;/g, "")
    .replace("export function useRemoteTargetPlatform", "function useRemoteTargetPlatform");
  const platformJs = ts.transpileModule(platformSource, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText;
  const { bridgeErrorCode } = await import(`data:text/javascript;base64,${Buffer.from(localeCompiled).toString("base64")}`);
  const useRemoteTargetPlatform = new Function(
    "computed", "onBeforeUnmount", "ref", "watch", "bridgeErrorCode",
    `${platformJs}\nreturn useRemoteTargetPlatform;`,
  )(vue.computed, () => {}, vue.ref, vue.watch, bridgeErrorCode);

  const cancelledTargets = [];
  let rejectProbe;
  const target = vue.ref({ id: "win-1", available: true });
  const state = useRemoteTargetPlatform(
    target,
    () => ({ target: null }),
    () => new Promise((_, reject) => { rejectProbe = reject; }),
    (id) => { cancelledTargets.push(id); },
  );
  const pendingProbe = state.checkPlatform();
  assert.equal(state.pending.value, true);
  state.cancelProbe();
  assert.deepEqual(cancelledTargets, ["win-1"]);
  assert.equal(state.pending.value, false);
  rejectProbe({ code: "operationCancelled" });
  await pendingProbe;
  assert.equal(state.probeError.value, undefined, "cancelled probe must not surface an error banner");

  // Switching target cancels in-flight backend probe for the previous target.
  const pendingSecond = state.checkPlatform();
  target.value = { id: "linux-2", available: true };
  assert.deepEqual(cancelledTargets, ["win-1", "win-1"]);
  rejectProbe({ code: "operationCancelled" });
  await pendingSecond;

  // B01/B03/B07/B-F01: 4-locale messages for hostKey, hostKeyStrict, sshAuthNotReusable, operationCancelled.
  for (const key of ["rbAuthHostKeyUnknown", "rbAuthHostKeyStrict", "rbAuthNotReusable", "rbOperationCancelled"]) {
    const values = Object.values(remoteBridgeMessages).map((copy) => copy[key]);
    assert.ok(values.every((value) => typeof value === "string" && value.trim().length > 0), `empty ${key}`);
    assert.equal(new Set(values).size, 4, `untranslated ${key}`);
  }
  for (const copy of Object.values(remoteBridgeMessages)) {
    assert.equal(bridgeError("hostKey", copy), copy.rbAuthHostKeyUnknown);
    assert.equal(bridgeError("hostKeyStrict", copy), copy.rbAuthHostKeyStrict);
    assert.equal(bridgeError("sshAuthNotReusable", copy), copy.rbAuthNotReusable);
    assert.equal(bridgeError("operationCancelled", copy), copy.rbOperationCancelled);
    assert.notEqual(bridgeError("hostKey", copy), bridgeError("hostKeyChanged", copy));
    assert.notEqual(bridgeError("hostKeyStrict", copy), bridgeError("hostKey", copy));
  }
  const sshPresentationCompiled = ts.transpileModule(
    readFileSync("src/features/remote-bridge/ssh-presentation.ts", "utf8"),
    { compilerOptions: { module: ts.ModuleKind.ESNext } },
  ).outputText;
  const { needsInteractiveSshAuth: checkInteractiveSshAuth } = await import(
    `data:text/javascript;base64,${Buffer.from(sshPresentationCompiled).toString("base64")}`
  );
  assert.equal(checkInteractiveSshAuth("hostKeyStrict"), false);

  // B-F02: Operation::Check must never dispatch Linux interactive_check_remote_command directly from 60s cache.
  const checkArm = authRs.slice(authRs.indexOf("Operation::Check =>"), authRs.indexOf("Operation::Connect =>"));
  assert.doesNotMatch(checkArm, /interactive_check_remote_command/);
  assert.match(checkArm, /Completion::CheckUnknownPlatform/);

  // B-F04: useRemoteTargetPlatform scopes cancellation by unique probeId across cancel + immediate re-probe.
  const startedProbes = [];
  const cancelledCalls = [];
  const resolvers = new Map();
  const sameTarget = vue.ref({ id: "same-host", available: true });
  const scopedState = useRemoteTargetPlatform(
    sameTarget,
    () => ({ target: null }),
    (id, probeId) => new Promise((resolve, reject) => {
      startedProbes.push({ id, probeId });
      resolvers.set(probeId, { resolve, reject });
    }),
    (id, probeId) => { cancelledCalls.push({ id, probeId }); },
  );
  const firstRun = scopedState.checkPlatform();
  assert.equal(startedProbes.length, 1);
  const firstProbeId = startedProbes[0].probeId;
  assert.ok(typeof firstProbeId === "string" && firstProbeId.length > 0);
  scopedState.cancelProbe();
  assert.deepEqual(cancelledCalls, [{ id: "same-host", probeId: firstProbeId }]);
  const secondRun = scopedState.checkPlatform();
  assert.equal(startedProbes.length, 2);
  const secondProbeId = startedProbes[1].probeId;
  assert.notEqual(secondProbeId, firstProbeId, "re-probing the same target must receive a fresh probeId");
  resolvers.get(firstProbeId).reject({ code: "operationCancelled" });
  await firstRun;
  assert.equal(scopedState.pending.value, true, "old cancelled probe settling must not clear new probe pending state");
  resolvers.get(secondProbeId).resolve({ targetId: "same-host", platform: "linux", status: "confirmed" });
  await secondRun;
  assert.equal(scopedState.pending.value, false);
  assert.equal(scopedState.platform.value, "linux");

  // C-T28: Remounted / sibling useRemoteTargetPlatform instances generate globally unique probeIds.
  const crossInstanceProbes = [];
  const targetA = vue.ref({ id: "host-remount", available: true });
  const targetB = vue.ref({ id: "host-remount", available: true });
  const instA = useRemoteTargetPlatform(
    targetA,
    () => ({ target: null }),
    async (id, probeId) => { crossInstanceProbes.push(probeId); return { targetId: id, platform: "linux", status: "confirmed" }; },
    () => {},
  );
  const instB = useRemoteTargetPlatform(
    targetB,
    () => ({ target: null }),
    async (id, probeId) => { crossInstanceProbes.push(probeId); return { targetId: id, platform: "linux", status: "confirmed" }; },
    () => {},
  );
  await instA.checkPlatform();
  await instB.checkPlatform();
  assert.equal(crossInstanceProbes.length, 2);
  assert.notEqual(crossInstanceProbes[0], crossInstanceProbes[1], "remounted instances must never collide on probeId");
});

test("C-T29 and DR-T22: Dynamic Relay UI/IPC contract and 4-locale migration/Windows error coverage", () => {
  const page = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue", "utf8");
  const stateTs = readFileSync("src/features/remote-bridge/state.ts", "utf8");
  const messages = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");
  const commandsRs = readFileSync("src-tauri/src/commands/remote_bridge.rs", "utf8");

  // Frontend submits ONLY candidateId + expectedRevision + confirmed:true (never host/port/protocol/identity).
  assert.match(stateTs, /migrateProxy:\s*\(candidateId:\s*string,\s*expectedRevision:\s*number\)\s*=>\s*invoke<BridgeSummary>\("remote_bridge_migrate_proxy",\s*\{\s*candidateId,\s*expectedRevision,\s*confirmed:\s*true\s*\}\)/);
  assert.match(page, /remoteBackend\.migrateProxy\(candidate\.candidateId,\s*candidate\.revision\)/);
  assert.match(page, /:disabled="busy \|\| migrationSwitching \|\| updateLocked \|\| !sshConnected"/);
  assert.match(commandsRs, /pub async fn remote_bridge_migrate_proxy\(/);

  // All 4 locales define every Dynamic Relay migration copy key and map migration/Windows error codes.
  for (const key of [
    "rbMigrateProxyTitle",
    "rbMigrateProxyHint",
    "rbMigrateProxySameClientHint",
    "rbMigrateProxyAction",
    "rbMigrateProxySwitching",
    "rbMigrateProxyIncompatible",
    "rbMigrateProxyCleanupIncomplete",
    "rbMigrateProxyBusy",
    "rbMigrateProxySucceeded",
  ]) {
    assert.equal((messages.match(new RegExp(`${key}:`, "g")) ?? []).length, 4, `${key} must exist in all 4 locales`);
  }
  for (const code of [
    "proxyProtocolIncompatible",
    "migrationInProgress",
    "reconnectInProgress",
    "windowsAuthRevoked",
    "windowsAuthExpired",
    "windowsBridgeUnavailable",
    "windowsManagedTerminalBusy",
  ]) {
    assert.ok(messages.includes(`"${code}"`), `${code} must be mapped in bridgeError()`);
  }
});

test("C-R03: Windows SSH setup commands, privilege separation, copy isolation, and 4-locale coverage", async () => {
  const setupSrc = readFileSync("src/features/remote-bridge/windows-ssh-setup.ts", "utf8");
  const setupJs = ts.transpileModule(setupSrc, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const setup = await import(`data:text/javascript;base64,${Buffer.from(setupJs).toString("base64")}`);

  const querySrc = readFileSync("src/features/remote-bridge/windows-connection-help.ts", "utf8");
  const queryJs = ts.transpileModule(querySrc, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { WINDOWS_CONNECTION_QUERY_COMMAND } = await import(
    `data:text/javascript;base64,${Buffer.from(queryJs).toString("base64")}`
  );

  // Step E distinguishes NotFound vs Unconfirmed when sshd is not returned.
  assert.match(WINDOWS_CONNECTION_QUERY_COMMAND, /NoServiceFoundForGivenName/);
  assert.match(WINDOWS_CONNECTION_QUERY_COMMAND, /NotFound/);
  assert.match(WINDOWS_CONNECTION_QUERY_COMMAND, /Unconfirmed/);

  // Steps A–D + F exact safety boundaries.
  assert.equal(setup.WINDOWS_SSH_ADMIN_SETUP_SPECS.map(s => s.id).join(","), "checkCapability,installServer,startService,enableAutoStart,checkFirewall");
  assert.equal(setup.WINDOWS_SSH_CLIENT_VERIFY_SPEC.id, "manualVerify");
  assert.equal(setup.WINDOWS_SSH_CLIENT_VERIFY_SPEC.privilege, "client");

  assert.match(setup.WINDOWS_SSH_CHECK_CAPABILITY_COMMAND, /^Get-WindowsCapability -Online -Name 'OpenSSH\.Server~~~~0\.0\.1\.0'$/);
  assert.match(setup.WINDOWS_SSH_INSTALL_SERVER_COMMAND, /\$cap\.State -eq 'NotPresent'/);
  assert.match(setup.WINDOWS_SSH_INSTALL_SERVER_COMMAND, /Add-WindowsCapability -Online -Name \$cap\.Name -ErrorAction Stop/);
  assert.match(setup.WINDOWS_SSH_INSTALL_SERVER_COMMAND, /\$cap\.State -ne 'Installed'/);
  assert.match(setup.WINDOWS_SSH_INSTALL_SERVER_COMMAND, /throw "OpenSSH Server capability state:/);

  // Service start (C1) and auto-start (C2) are strictly separate steps.
  assert.match(setup.WINDOWS_SSH_START_SERVICE_COMMAND, /Start-Service -Name sshd -ErrorAction Stop/);
  assert.doesNotMatch(setup.WINDOWS_SSH_START_SERVICE_COMMAND, /Set-Service/);
  assert.match(setup.WINDOWS_SSH_AUTOSTART_SERVICE_COMMAND, /Set-Service -Name sshd -StartupType Automatic -ErrorAction Stop/);
  assert.equal(setup.WINDOWS_SSH_ADMIN_SETUP_SPECS.find(s => s.id === "enableAutoStart")?.mode, "optional");

  // Step D is read-only firewall & sshd listening diagnostics (no rule creation/disabling).
  assert.match(setup.WINDOWS_SSH_CHECK_FIREWALL_COMMAND, /Get-NetConnectionProfile/);
  assert.match(setup.WINDOWS_SSH_CHECK_FIREWALL_COMMAND, /Get-Service -Name sshd/);
  assert.match(setup.WINDOWS_SSH_CHECK_FIREWALL_COMMAND, /Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP'/);
  assert.match(setup.WINDOWS_SSH_CHECK_FIREWALL_COMMAND, /Get-NetFirewallPortFilter/);
  assert.match(setup.WINDOWS_SSH_CHECK_FIREWALL_COMMAND, /Get-NetFirewallAddressFilter/);
  assert.match(setup.WINDOWS_SSH_CHECK_FIREWALL_COMMAND, /Get-NetTCPConnection -State Listen/);

  // D-F10 (T06): Public WLAN + Private-only OpenSSH-Server-In-TCP diagnoses profile mismatch,
  // recommends keeping Public with minimal single-client-IP scoped rule (never Any/disable/auto-switch).
  const mismatch = setup.diagnoseWindowsSshReadiness({
    capabilityState: "Installed",
    serviceStatus: "Running",
    serviceStartType: "Manual",
    listeningPorts: [22],
    expectedSshPort: 22,
    networkProfile: "Public",
    firewallRules: [{
      name: "OpenSSH-Server-In-TCP",
      enabled: true,
      direction: "Inbound",
      action: "Allow",
      profiles: ["Private"],
      protocol: "TCP",
      localPorts: [22],
      remoteAddresses: ["Any"],
    }],
  });
  assert.equal(mismatch.status, "firewallProfileMismatch");
  assert.equal(mismatch.reinstallNeeded, false);
  assert.equal(mismatch.keepPublicRecommended, true);
  assert.equal(mismatch.neverChangeNetworkByDefault, true);
  assert.equal(mismatch.neverDisableFirewall, true);
  assert.equal(mismatch.neverModifyExistingRules, true);

  // D-F10 (T07): Already installed but sshd stopped -> never recommends reinstall; custom port detected accurately.
  const stopped = setup.diagnoseWindowsSshReadiness({
    capabilityState: "Installed",
    serviceStatus: "Stopped",
    serviceStartType: "Manual",
    listeningPorts: [],
    expectedSshPort: 2222,
    networkProfile: "Private",
    firewallRules: [],
  });
  assert.equal(stopped.status, "installedStopped");
  assert.equal(stopped.reinstallNeeded, false);
  assert.equal(stopped.actualListeningPort, 2222);

  const customPort = setup.diagnoseWindowsSshReadiness({
    capabilityState: "Installed",
    serviceStatus: "Running",
    serviceStartType: "Manual",
    listeningPorts: [2222],
    expectedSshPort: 22,
    networkProfile: "Private",
    firewallRules: [{
      name: "OpenSSH-Server-In-TCP",
      enabled: true,
      direction: "Inbound",
      action: "Allow",
      profiles: ["Private"],
      protocol: "TCP",
      localPorts: [22],
      remoteAddresses: ["Any"],
    }],
  });
  assert.equal(customPort.status, "customPortDetected");
  assert.equal(customPort.reinstallNeeded, false);
  assert.equal(customPort.actualListeningPort, 2222);

  // D-F10 (T08): Unknown network / unreadable policy / third-party firewall -> uncertain, never auto-generates change.
  for (const obs of [
    { capabilityState: "Installed", serviceStatus: "Running", listeningPorts: [22], networkProfile: "Unknown", firewallRules: [] },
    { capabilityState: "Installed", serviceStatus: "Running", listeningPorts: [22], networkProfile: "Public", firewallRules: [], policyReadable: false },
    { capabilityState: "Installed", serviceStatus: "Running", listeningPorts: [22], networkProfile: "Public", firewallRules: [], thirdPartyFirewallDetected: true },
  ]) {
    const diag = setup.diagnoseWindowsSshReadiness(obs);
    assert.equal(diag.status, "uncertain");
    assert.equal(diag.canGenerateChangeCommand, false);
  }

  // Scoped firewall rule builder strictly requires confirmed single unicast IP and rejects wildcards/injection.
  for (const invalidIp of ["", "Any", "*", "0.0.0.0", "127.0.0.1", "192.168.1.0/24", "::", "::1", "192.168.1.10; calc"]) {
    assert.equal(setup.buildScopedFirewallRulePlan({ clientIp: invalidIp, sshPort: 22, networkProfile: "Public" }), null, `must reject ${invalidIp}`);
  }
  const scopedPlan = setup.buildScopedFirewallRulePlan({ clientIp: "192.0.2.42", sshPort: 2222, networkProfile: "Public" });
  assert.ok(scopedPlan);
  assert.equal(scopedPlan.manualOwnershipOnly, true);
  assert.match(scopedPlan.ruleName, /^RouteSpan-OpenSSH-In-Public-2222-192-0-2-42$/);
  assert.match(scopedPlan.addCommand, /-Profile Public -LocalPort 2222 -RemoteAddress '192\.0\.2\.42'/);
  assert.doesNotMatch(scopedPlan.addCommand, /Any|0\.0\.0\.0|OpenSSH-Server-In-TCP|Disable-NetFirewall/i);
  assert.match(scopedPlan.removeCommand, /^Remove-NetFirewallRule -Name 'RouteSpan-OpenSSH-In-Public-2222-192-0-2-42'/);

  // Step F is client-side manual connectivity verification.
  assert.match(setup.WINDOWS_SSH_MANUAL_VERIFY_COMMAND, /Test-NetConnection -ComputerName 192\.168\.1\.24 -Port 22/);
  assert.match(setup.WINDOWS_SSH_MANUAL_VERIFY_COMMAND, /ssh -p 22 alice@192\.168\.1\.24/);

  // No setup command ever disables firewall, creates broad rules, edits registry/sshd_config, downloads scripts, or auto-elevates.
  const allCommands = [
    WINDOWS_CONNECTION_QUERY_COMMAND,
    ...setup.WINDOWS_SSH_ADMIN_SETUP_SPECS.map(s => s.command),
    setup.WINDOWS_SSH_CLIENT_VERIFY_SPEC.command,
  ].join("\n").toLowerCase();
  for (const forbidden of [
    "disable-netfirewall", "set-netfirewall", "new-netfirewall", "netsh", "invoke-webrequest",
    "invoke-restmethod", "curl ", "set-itemproperty", "reg add", "set-content", "add-content",
    "out-file", "start-process", "runas", "convertfrom-securestring", "get-credential", "new-localuser",
  ]) {
    assert.ok(!allCommands.includes(forbidden), `setup commands must not contain forbidden pattern: ${forbidden}`);
  }
  const setupAndVerifyCommands = [
    ...setup.WINDOWS_SSH_ADMIN_SETUP_SPECS.map(s => s.command),
    setup.WINDOWS_SSH_CLIENT_VERIFY_SPEC.command,
  ].join("\n").toLowerCase();
  assert.ok(!setupAndVerifyCommands.includes("sshd_config"), "admin/verify commands must not touch sshd_config");

  // Behavioral test of useCommandCopy: per-card isolation, reset cancellation, and error handling.
  const vue = await import("vue");
  const copySrc = readFileSync("src/features/remote-bridge/composables/useCommandCopy.ts", "utf8")
    .replace('import { onBeforeUnmount, ref } from "vue";', "")
    .replace('import { copyText } from "../../../shared/utils/clipboard";', "")
    .replace("export function useCommandCopy(copyFn: (value: string) => Promise<void> = copyText, feedbackMs = 2000)", "function useCommandCopy(copyFn, feedbackMs = 2000)");
  const copyJs = ts.transpileModule(copySrc, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText;
  const timers = [];
  const cleared = new Set();
  const useCommandCopy = new Function(
    "onBeforeUnmount", "ref", "setTimeout", "clearTimeout",
    `${copyJs}\nreturn useCommandCopy;`,
  )(() => {}, vue.ref, (fn, ms) => { const id = timers.length + 1; timers.push({ id, fn, ms }); return id; }, id => cleared.add(id));

  let resolveSlow;
  let shouldFail = false;
  const copiedValues = [];
  const copier = useCommandCopy(value => {
    if (shouldFail) return Promise.reject(new Error("denied"));
    if (value === "slow") return new Promise(resolve => { resolveSlow = () => { copiedValues.push(value); resolve(); }; });
    copiedValues.push(value);
    return Promise.resolve();
  });
  await copier.copy("a", "cmd-a");
  await copier.copy("b", "cmd-b");
  assert.equal(copier.isCopied("a"), true);
  assert.equal(copier.isCopied("b"), true);
  // Closing dialog via reset clears state and drops in-flight slow copy completion.
  const pendingSlow = copier.copy("c", "slow");
  copier.reset();
  assert.equal(copier.isCopied("a"), false);
  assert.equal(copier.isCopied("b"), false);
  resolveSlow();
  await pendingSlow;
  assert.equal(copier.isCopied("c"), false, "stale copy after dialog close must not set copied state");
  shouldFail = true;
  await copier.copy("d", "cmd-d");
  assert.equal(copier.copyFailed.value, true);

  // All 4 locales define distinct, non-empty strings for every new Windows SSH setup key.
  const localeSource = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");
  const localeJs = ts.transpileModule(localeSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { remoteBridgeMessages } = await import(`data:text/javascript;base64,${Buffer.from(localeJs).toString("base64")}`);
  for (const key of [
    "rbWinSshSetupBadgeUser", "rbWinSshSetupBadgeAdmin", "rbWinSshSetupBadgeClient",
    "rbWinSshSetupBadgeReadonly", "rbWinSshSetupBadgeChange", "rbWinSshSetupBadgeOptional",
    "rbWinSshSetupAdminAccordionTitle", "rbWinSshSetupAdminAccordionHint", "rbWinSshSetupAdminIdentityNote",
    "rbWinSshSetupCapTitle", "rbWinSshSetupCapNote",
    "rbWinSshSetupInstallTitle", "rbWinSshSetupInstallNote",
    "rbWinSshSetupStartTitle", "rbWinSshSetupStartNote",
    "rbWinSshSetupAutostartTitle", "rbWinSshSetupAutostartNote",
    "rbWinSshSetupFirewallTitle", "rbWinSshSetupFirewallNote",
    "rbWinSshSetupClientAccordionTitle", "rbWinSshSetupClientAccordionHint",
    "rbWinSshSetupVerifyTitle", "rbWinSshSetupVerifyNote", "rbWinSshSetupCopyStep",
  ]) {
    const values = Object.values(remoteBridgeMessages).map(copy => copy[key]);
    assert.ok(values.every(v => typeof v === "string" && v.trim().length > 0), `empty ${key}`);
    assert.equal(new Set(values).size, 4, `untranslated ${key}`);
  }
});

test("C-R04: Windows managed terminal supervision block is localized across four locales and does not expose static shells as ready", async () => {
  const ts = await import("typescript");
  const localeSource = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");
  const localeJs = ts.transpileModule(localeSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { remoteBridgeMessages, bridgeError } = await import(
    `data:text/javascript;base64,${Buffer.from(localeJs).toString("base64")}`
  );
  const distinct = new Set();
  for (const [locale, copy] of Object.entries(remoteBridgeMessages)) {
    const msg = bridgeError("windowsSupervisionOwnershipRequired", copy);
    assert.equal(msg, copy.rbWindowsTerminalSupervisionBlocked, `${locale} supervision block mapping`);
    assert.ok(msg.trim().length > 20, `${locale} supervision block message must be descriptive`);
    assert.notEqual(msg, copy.rbFailed, `${locale} must not fall back to generic error`);
    distinct.add(msg);
    assert.equal(bridgeError("windowsForwardPolicyExpired", copy), copy.rbWindowsExpiredHint);
    assert.equal(bridgeError("windowsForwardPolicyDrift", copy), copy.rbWindowsListenerAuditFailed);
    assert.equal(bridgeError("windowsForwardPolicySourceUnverified", copy), copy.rbWindowsSourceUnverified);
    assert.equal(bridgeError("windowsAuthorizationRefreshBusy", copy), copy.rbWindowsAuthRefreshBusy);
  }
  assert.equal(distinct.size, 4, "rbWindowsTerminalSupervisionBlocked must be localized in all 4 locales");
  const sourceUnverifiedSet = new Set(Object.values(remoteBridgeMessages).map(c => c.rbWindowsSourceUnverified));
  assert.equal(sourceUnverifiedSet.size, 4, "rbWindowsSourceUnverified must be localized in all 4 locales");
  const refreshBusySet = new Set(Object.values(remoteBridgeMessages).map(c => c.rbWindowsAuthRefreshBusy));
  assert.equal(refreshBusySet.size, 4, "rbWindowsAuthRefreshBusy must be localized in all 4 locales");
  const statusVue = readFileSync("src/features/remote-bridge/components/RemotePlatformStatus.vue", "utf8");
  assert.doesNotMatch(statusVue, /supportedShells/, "status UI must never claim terminal launchability from static supportedShells");
});

test("D-T41: AI upstream migration IPC, D13 error mappings across four locales, and stale async generation guard", async () => {
  const ts = await import("typescript");
  const stateTs = readFileSync("src/features/remote-bridge/state.ts", "utf8");
  const pageVue = readFileSync("src/features/remote-bridge/components/RemoteBridgePage.vue", "utf8");
  const bannerVue = readFileSync("src/features/remote-bridge/components/AiUpstreamBanner.vue", "utf8");
  const commandsRs = readFileSync("src-tauri/src/commands/remote_bridge.rs", "utf8");
  const localeSource = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");

  // IPC contract matches Rust command parameters & never sends secrets/tokens from UI.
  assert.match(stateTs, /remote_bridge_migrate_ai/);
  assert.match(stateTs, /summarySeq/);
  assert.match(stateTs, /ccSeq/);
  assert.match(stateTs, /staleScan/);
  assert.match(commandsRs, /pub async fn remote_bridge_migrate_ai\(/);
  assert.match(pageVue, /<AiUpstreamBanner/);
  assert.match(pageVue, /aiMigrationSeq/);
  assert.doesNotMatch(bannerVue, /configPath|sessionToken|x-proxyenv-session/i, "AI banner must never render raw config paths or session tokens");

  // Every D13 error code and AI migration label has distinct non-empty translations in all 4 locales.
  const localeJs = ts.transpileModule(localeSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { remoteBridgeMessages, bridgeError } = await import(
    `data:text/javascript;base64,${Buffer.from(localeJs).toString("base64")}`
  );
  const requiredKeys = [
    "rbMigrateAiTitle", "rbMigrateAiSameInstallHint", "rbMigrateAiDiffInstallHint",
    "rbMigrateAiAction", "rbMigrateAiSwitchAction", "rbMigrateAiSwitching",
    "rbMigrateAiPaused", "rbMigrateAiCleanupIncomplete", "rbMigrateAiIncompatible",
    "rbMigrateAiSucceeded", "rbPendingConfigRecoveryTitle", "rbPendingConfigRecoveryHint",
    "rbCcNotInstalled", "rbCcNotRunning", "rbCcVersionUnknown", "rbCcVersionIncompatible",
    "rbCcPortOccupied", "rbCcUntrustedProcess", "rbCcNonLoopbackUnsupported",
    "rbCcIpv6Unsupported", "rbCcInstanceAmbiguous", "rbCcDirectModeOnly",
    "rbCcAggregationUnsupported", "rbCcHealthTimeout", "rbCcHealthInvalid",
    "rbCcInstanceSwitchRequired", "rbAiPathForbidden", "rbAiTokenInvalid",
    "rbAiConfigRecoveryPending", "rbToolVersionUnknown",
  ];
  for (const key of requiredKeys) {
    const values = Object.values(remoteBridgeMessages).map(copy => copy[key]);
    assert.ok(values.every(v => typeof v === "string" && v.trim().length > 0), `empty ${key}`);
    assert.equal(new Set(values).size, 4, `untranslated ${key}`);
  }
  const d13Codes = [
    "ccNotInstalled", "ccNotRunning", "ccVersionUnknown", "ccVersionIncompatible",
    "ccPortOccupied", "ccUntrustedProcess", "ccNonLoopbackUnsupported", "ccIpv6Unsupported",
    "ccInstanceAmbiguous", "ccDirectModeOnly", "ccAggregationUnsupported",
    "ccHealthTimeout", "ccHealthInvalid", "ccInstanceSwitchRequired",
    "aiPathForbidden", "aiTokenInvalid", "aiConfigRecoveryPending", "toolVersionUnknown",
  ];
  for (const [locale, copy] of Object.entries(remoteBridgeMessages)) {
    for (const code of d13Codes) {
      const msg = bridgeError(code, copy);
      assert.notEqual(msg, copy.rbFailed, `${locale} ${code} must not fall back to generic error`);
      assert.ok(msg.trim().length > 8, `${locale} ${code} must be descriptive`);
    }
  }
});

test("D-F08 (T09/T10): Phased SSH and Windows bridge diagnostics separate stages, post-login blocks, and redacted metadata across four locales", async () => {
  const ts = await import("typescript");
  const localeSource = readFileSync("src/shared/i18n/remote-bridge.ts", "utf8");
  const diagSource = readFileSync("src/features/remote-bridge/error-diagnostics.ts", "utf8");
  const localeJs = ts.transpileModule(localeSource, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const localeUrl = `data:text/javascript;base64,${Buffer.from(localeJs).toString("base64")}`;
  const diagPatched = diagSource.replace("../../shared/i18n/remote-bridge", localeUrl);
  const diagJs = ts.transpileModule(diagPatched, { compilerOptions: { module: ts.ModuleKind.ESNext } }).outputText;
  const { remoteBridgeMessages, bridgeError } = await import(localeUrl);
  const { diagnoseBridgeError } = await import(`data:text/javascript;base64,${Buffer.from(diagJs).toString("base64")}`);

  for (const [locale, copy] of Object.entries(remoteBridgeMessages)) {
    // T09: TCP timeout, connection refused, host unreachable, password/auth error, user cancel, and host key mismatch are strictly separated.
    const timeoutDiag = diagnoseBridgeError({ code: "sshTimeout", phase: "connectionCheck" }, copy);
    const refusedDiag = diagnoseBridgeError({ code: "sshConnectionRefused", phase: "connectionCheck" }, copy);
    const unreachDiag = diagnoseBridgeError({ code: "sshHostUnreachable", phase: "connectionCheck" }, copy);
    const authDiag = diagnoseBridgeError({ code: "sshAuthRejected", phase: "sshAuth" }, copy);
    const cancelDiag = diagnoseBridgeError({ code: "operationCancelled", phase: "sshAuth" }, copy);
    const hostChangedDiag = diagnoseBridgeError({ code: "hostKeyChanged", phase: "sshAuth" }, copy);

    assert.equal(timeoutDiag.stage, "tcpConnect", locale);
    assert.equal(refusedDiag.stage, "tcpConnect", locale);
    assert.equal(unreachDiag.stage, "tcpConnect", locale);
    assert.equal(authDiag.stage, "authentication", locale);
    assert.equal(cancelDiag.cancelled, true, locale);
    assert.equal(hostChangedDiag.stage, "hostTrust", locale);
    assert.equal(timeoutDiag.sshLoginSucceeded, false, locale);
    assert.equal(authDiag.sshLoginSucceeded, false, locale);
    assert.equal(new Set([
      timeoutDiag.message,
      refusedDiag.message,
      unreachDiag.message,
      authDiag.message,
      cancelDiag.message,
      hostChangedDiag.message,
    ]).size, 6, `${locale}: T09 error messages must all be distinct`);

    // T10: Plain SSH login success on an unreviewed Windows host is distinctly separated from generic failure and un-collapsed across all 12 Windows codes.
    const awaitingDiag = diagnoseBridgeError({ code: "windowsBridgeAwaitingAuthorization", phase: "connectionCheck" }, copy);
    assert.equal(awaitingDiag.stage, "ownerAuthorization", locale);
    assert.equal(awaitingDiag.sshLoginSucceeded, true, locale);
    assert.notEqual(awaitingDiag.message, copy.rbWindowsBridgeUnavailable, locale);
    assert.ok(awaitingDiag.suggestion.length > 0, locale);
    assert.match(awaitingDiag.redactedDetail, /stage=ownerAuthorization · code=windowsBridgeAwaitingAuthorization · phase=connectionCheck/);

    const winCodes = [
      "windowsBridgeAwaitingAuthorization",
      "windowsForwardPolicyUnreviewed",
      "windowsForwardPolicyDenied",
      "windowsForwardPolicyExpired",
      "windowsForwardPolicyRevoked",
      "windowsForwardPolicySourceUnverified",
      "windowsAuthorityUnavailable",
      "windowsAuthorityUnauthorized",
      "windowsAuthorityReplay",
      "windowsAuthorityBusy",
      "windowsAuthorityProtocolMismatch",
      "windowsHistoryUnavailable",
      "windowsFrozenResourceFailed",
      "windowsTransportLost",
      "windowsBridgeContextChanged",
      "windowsSupervisionOwnershipRequired",
    ];
    for (const code of winCodes) {
      const msg = bridgeError(code, copy);
      assert.notEqual(msg, copy.rbWindowsBridgeUnavailable, `${locale} ${code} must not collapse to rbWindowsBridgeUnavailable`);
      assert.notEqual(msg, copy.rbFailed, `${locale} ${code} must not fall back to generic error`);
    }

    // Secret-like or malformed error strings must never leak into redactedDetail.
    const leakyDiag = diagnoseBridgeError("sshpass: super-secret-token-12345@192.0.2.99", copy);
    assert.equal(leakyDiag.code, "unknown", locale);
    assert.doesNotMatch(leakyDiag.redactedDetail, /super-secret|192\.0\.2\.99/);
  }
});
