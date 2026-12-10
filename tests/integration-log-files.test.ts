import { afterAll, afterEach, expect, setSystemTime, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { cliLogFiles } from "./integration/jenkins/harness";

const home = mkdtempSync(join(tmpdir(), "jenkins-cli-log-files-"));
afterEach(() => setSystemTime());
afterAll(() => rmSync(home, { recursive: true, force: true }));

test("finds both sides of UTC midnight without reading unrelated files", () => {
  const directory = join(home, ".config", "jenkins-cli");
  mkdirSync(directory, { recursive: true });
  const logs = ["api-2026-01-01.log", "api-2026-01-02.log"];
  for (const file of [...logs, "error-2026-01-02.log", "api.log"])
    writeFileSync(join(directory, file), "synthetic log");
  setSystemTime(new Date("2026-01-03T00:00:00.000Z"));
  expect(cliLogFiles(home, "api")).toEqual(
    logs.map((file) => join(directory, file)),
  );
});
