/**
 * Command-line flows agents run often (stdout piped, often --json) that the
 * TypeScript 1.x CLI also got wrong. Each scenario triggers or creates what
 * it reads and waits for its builds to finish, so it leaves the controller
 * idle and reads no other scenario's state.
 */
import { describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  findJobCachePath,
  integrationCliExecutable,
  jenkinsUrl,
  parseJson,
  runCli,
  splitLogLines,
  withCliHome,
} from "./jenkins/harness";
import {
  buildState,
  createItem,
  deleteItem,
  finishedResult,
  jenkinsJson,
  jenkinsText,
  post,
  startedBuild,
  until,
} from "./jenkins-rest";

const FREESTYLE_CONFIG = "<project><builders/></project>";

/** Triggers through `path` and waits until the build runs; its URL. */
async function startedBuildAt(path: string): Promise<string> {
  const trigger = await post(path);
  expect(trigger.status).toBe(201);
  const queueUrl = trigger.headers.get("location")!;
  return await until(async () => {
    const item = await jenkinsJson<{ executable?: { url: string } }>(
      `${queueUrl}api/json`,
    );
    return item.executable?.url;
  });
}

async function finishedBuild(job: string): Promise<string> {
  const buildUrl = await startedBuild(job);
  await finishedResult(buildUrl);
  return buildUrl;
}

/** A finished build of `cli-pipeline`, which takes a BRANCH parameter. */
async function finishedPipelineBuild(): Promise<string> {
  const buildUrl = await startedBuildAt(
    "/job/cli-pipeline/buildWithParameters?delay=0sec",
  );
  expect(await finishedResult(buildUrl)).toBe("SUCCESS");
  return buildUrl;
}

function pipelineConfig(script: string): string {
  const escaped = script
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
  return `<flow-definition plugin="workflow-job"><definition class="org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition" plugin="workflow-cps"><script>${escaped}</script><sandbox>true</sandbox></definition></flow-definition>`;
}

/** Runs the CLI the way an agent does: piped stdio and no flags added. */
async function runPiped(home: string, args: string[]) {
  const subprocess = Bun.spawn({
    cmd: [integrationCliExecutable, ...args, "--no-banner"],
    env: {
      ...process.env,
      HOME: home,
      XDG_CACHE_HOME: join(home, ".cache"),
      XDG_CONFIG_HOME: join(home, ".config"),
      // As the harness's runCli sets them, so Windows keeps to `home` too.
      ...(process.platform === "win32"
        ? {
            USERPROFILE: home,
            LOCALAPPDATA: join(home, "AppData", "Local"),
            APPDATA: join(home, "AppData", "Roaming"),
          }
        : {}),
      JENKINS_URL: jenkinsUrl,
      JENKINS_USER: process.env.JENKINS_INTEGRATION_USER,
      JENKINS_API_TOKEN: process.env.JENKINS_INTEGRATION_TOKEN,
      NO_COLOR: "1",
    },
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
    timeout: 120_000,
  });
  const [exitCode, stdout, stderr] = await Promise.all([
    subprocess.exited,
    new Response(subprocess.stdout).text(),
    new Response(subprocess.stderr).text(),
  ]);
  return { exitCode, stdout, stderr, output: stdout + stderr };
}

describe.skipIf(!jenkinsUrl)("command-line flows on real Jenkins", () => {
  test("build without --param triggers a parameterized job with its defaults", async () => {
    await withCliHome(async (home) => {
      const build = parseJson<{
        data: { result: string; buildUrl: string };
      }>(
        await runCli(home, [
          "build",
          "--job",
          "cli-pipeline",
          "--watch",
          "--json",
        ]),
      );
      expect(build.data.result).toBe("SUCCESS");
      expect(await jenkinsText(`${build.data.buildUrl}consoleText`)).toContain(
        "pipeline-branch:main",
      );
    });
  }, 120_000);

  test("logs --failed shows an UNSTABLE stage", async () => {
    const job = "cli-flow-unstable-stage";
    await createItem(
      job,
      pipelineConfig(`
stage('Prepare') { echo 'flow-prepare' }
stage('Test') {
  echo 'flow-test-report'
  unstable 'flow-tests-failed'
}
`),
    );
    try {
      const buildUrl = await finishedBuild(job);
      expect((await buildState(buildUrl)).result).toBe("UNSTABLE");
      await withCliHome(async (home) => {
        const failed = await runCli(home, [
          "logs",
          "--build-url",
          buildUrl,
          "--failed",
          "--no-follow",
        ]);
        expect(failed.stdout).toContain("flow-test-report");
        expect(failed.stdout).not.toContain("flow-prepare");
      });
    } finally {
      await deleteItem(job);
    }
  }, 120_000);

  test("logs --tail counts the lines --plain and --grep keep", async () => {
    const buildUrl = await finishedPipelineBuild();
    await withCliHome(async (home) => {
      const logs = (args: string[]) =>
        runCli(home, ["logs", "--build-url", buildUrl, "--no-follow", ...args]);
      const plain = splitLogLines((await logs(["--plain"])).stdout);
      expect(plain.length).toBeGreaterThan(3);
      expect((await logs(["--plain", "--tail", "3"])).stdout).toBe(
        plain.slice(-3).join(""),
      );
      // The [Pipeline] lines sit between the echoed ones, so a raw tail of
      // two would hold at most one match.
      const matches = plain.filter((line) => line.startsWith("pipeline-"));
      expect(matches.length).toBeGreaterThan(1);
      expect((await logs(["--grep", "^pipeline-", "--tail", "2"])).stdout).toBe(
        matches.slice(-2).join(""),
      );
    });
  }, 120_000);

  test("piped logs drop Jenkins console notes, and --grep sees the clean text", async () => {
    const buildUrl = await finishedPipelineBuild();
    await withCliHome(async (home) => {
      const logs = await runCli(home, [
        "logs",
        "--build-url",
        buildUrl,
        "--no-follow",
      ]);
      expect(logs.stdout).toContain("[Pipeline] stage");
      expect(logs.stdout).not.toContain("ha:////");
      expect(logs.stdout).not.toContain("\x1b[8m");
      const framing = await runCli(home, [
        "logs",
        "--build-url",
        buildUrl,
        "--grep",
        "^\\[Pipeline\\] stage",
        "--no-follow",
      ]);
      expect(framing.stdout.replaceAll("\r\n", "\n")).toBe(
        "[Pipeline] stage\n[Pipeline] stage\n",
      );
    });
  }, 120_000);

  test("status and build without a terminal run non-interactively", async () => {
    await withCliHome(async (home) => {
      const status = await runPiped(home, ["status", "--job", "cli-no-params"]);
      expect(status.exitCode, status.output).toBe(0);
      expect(status.stdout).toContain("cli-no-params");
      const build = await runPiped(home, [
        "build",
        "--job",
        "cli-no-params",
        "--watch",
      ]);
      expect(build.exitCode, build.output).toBe(0);
      expect(build.output).toContain("SUCCESS");
    });
  }, 120_000);

  test("wait --job waits for the job's queued build, not its last one", async () => {
    const job = "cli-no-params";
    const previous = (await buildState(await finishedBuild(job))).number;
    // The quiet period keeps the build queued while wait starts.
    const trigger = await post(`/job/${job}/build?delay=5sec`);
    expect(trigger.status).toBe(201);
    await withCliHome(async (home) => {
      const waited = parseJson<{
        data: { result: string; build: { number: number } };
      }>(
        await runCli(home, [
          "wait",
          "--job",
          job,
          "--timeout",
          "60s",
          "--json",
        ]),
      );
      expect(waited.data.build.number).toBe(previous + 1);
      expect(waited.data.result).toBe("SUCCESS");
    });
  }, 120_000);

  test("a job created after the job cache was filled is found", async () => {
    const job = "cli-flow-late-job";
    await withCliHome(async (home) => {
      await runCli(home, ["list", "--json"]);
      await createItem(job, FREESTYLE_CONFIG);
      try {
        const status = parseJson<{ data: { job: string } }>(
          await runCli(home, ["status", "--job", job, "--json"]),
        );
        expect(status.data.job).toBe(job);
      } finally {
        await deleteItem(job);
      }
    });
  }, 60_000);

  test("an empty cached job list is fetched again before a match", async () => {
    await withCliHome(async (home) => {
      await runCli(home, ["list", "--json"]);
      // What a cache filled before the controller had any jobs holds.
      const cachePath = await findJobCachePath(home);
      const cache = JSON.parse(readFileSync(cachePath, "utf8")) as object;
      writeFileSync(cachePath, JSON.stringify({ ...cache, jobs: [] }));
      const status = parseJson<{ data: { job: string } }>(
        await runCli(home, ["status", "--job", "cli-no-params", "--json"]),
      );
      expect(status.data.job).toBe("cli-no-params");
    });
  }, 60_000);

  test("create refreshes the job cache before the next match", async () => {
    // Cached, it would match the new job's name by prefix.
    const older = "cli-flow-cache-target-old";
    const created = "cli-flow-cache-target";
    const configDir = mkdtempSync(join(tmpdir(), "jenkins-cli-flow-config-"));
    const configPath = join(configDir, "config.xml");
    writeFileSync(configPath, FREESTYLE_CONFIG);
    await createItem(older, FREESTYLE_CONFIG);
    try {
      await withCliHome(async (home) => {
        await runCli(home, ["list", "--json"]);
        await runCli(home, [
          "create",
          created,
          "--config",
          configPath,
          "--json",
        ]);
        const status = parseJson<{ data: { job: string } }>(
          await runCli(home, ["status", "--job", created, "--json"]),
        );
        expect(status.data.job).toBe(created);
      });
    } finally {
      rmSync(configDir, { recursive: true, force: true });
      await deleteItem(older);
      // Missing when create failed; the scenario has already failed then.
      await post(`/job/${created}/doDelete`);
    }
  }, 60_000);

  test("rerun leaves out a password parameter so the job default applies", async () => {
    const source = await startedBuildAt(
      "/job/cli-smoke/buildWithParameters?delay=0sec&MESSAGE=flow-rerun&SECRET=flow-secret-value",
    );
    expect(await finishedResult(source)).toBe("SUCCESS");
    await withCliHome(async (home) => {
      const rerun = parseJson<{
        data: { target: { queueUrl?: string; buildUrl?: string } };
      }>(await runCli(home, ["rerun", "--build-url", source, "--json"]));
      const target = rerun.data.target.buildUrl
        ? ["--build-url", rerun.data.target.buildUrl]
        : ["--queue-url", rerun.data.target.queueUrl!];
      const waited = parseJson<{
        data: { result: string; build: { url: string } };
      }>(await runCli(home, ["wait", ...target, "--json"]));
      expect(waited.data.result).toBe("SUCCESS");
      const values = await jenkinsText(
        `${waited.data.build.url}artifact/reports/values.txt`,
      );
      expect(values).toContain("message=flow-rerun\n");
      expect(values).toContain(`secret-length=${"default-secret".length}\n`);
    });
  }, 120_000);
});
