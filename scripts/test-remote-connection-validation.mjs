import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

const baseline = JSON.parse(readFileSync(new URL("./fixtures/remote-connection-validation-baseline.json", import.meta.url), "utf8"));
const source = readFileSync(new URL("../src/features/remote-bridge/connection-validation.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 },
});
const validators = await import("data:text/javascript;base64," + Buffer.from(outputText).toString("base64"));

for (const [name, { valid, invalid }] of Object.entries(baseline)) {
  test("remote connection validation preserves the baseline for " + name, () => {
    for (const input of valid) {
      assert.equal(validators[name](input), true, JSON.stringify(input));
    }
    for (const input of invalid) {
      assert.equal(validators[name](input), false, JSON.stringify(input));
    }
  });
}

test("remote connection validation accepts existing local and Windows domain accounts while rejecting malformed SSH users", () => {
  for (const validUser of ["alice", "dev_01", "CONTOSO\\alice", "corp.example\\dev_01", "AzureAD\\AliceWang"]) {
    assert.equal(validators.sshUserInputValid(validUser), true, JSON.stringify(validUser));
  }
  for (const validDestination of [
    "alice@192.168.1.24",
    "CONTOSO\\alice@192.168.10.50",
    "corp.example\\dev_01@win-dev.internal",
    "AzureAD\\AliceWang@[2001:db8::1]",
  ]) {
    assert.equal(validators.destinationInputValid(validDestination), true, JSON.stringify(validDestination));
  }
  for (const invalidDestination of [
    "\\alice@192.168.1.24",
    "CONTOSO\\@192.168.1.24",
    "CONTOSO\\\\alice@192.168.1.24",
    "CONTOSO\\TEAM\\alice@192.168.1.24",
    "-CONTOSO\\alice@192.168.1.24",
    "CONTOSO\\-alice@192.168.1.24",
    "alice@outlook.com@192.168.1.24",
    "CONTOSO\\alice@192.168.1.24:22",
    "CONTOSO/alice@192.168.1.24",
  ]) {
    assert.equal(validators.destinationInputValid(invalidDestination), false, JSON.stringify(invalidDestination));
  }
});
