/**
 * Bugs 1.x had too, fixed in 2.0.0 because people and agents hit them in a
 * normal day: concurrent Pipeline builds, folders, multibranch-style names,
 * stage names typed in another case, and timeouts. Each scenario creates the
 * jobs it needs and stops what it started.
 */
import { describe, expect, test } from "bun:test";
import { invokeCli, jenkinsUrl, withCliHome } from "./jenkins/harness";
import {
  buildState,
  createItem,
  deleteItem,
  finishedResult,
  jenkinsJson,
  post,
  postUrl,
  startedBuild,
} from "./jenkins-rest";

type JsonOutput = {
  ok: boolean;
  data: unknown;
  error?: { code: string; message: string; hints: string[] };
};

const FOLDER_XML =
  "<com.cloudbees.hudson.plugins.folder.Folder plugin='cloudbees-folder'/>";

/** A Pipeline outside `node`, so its builds hold no executor and run side by side. */
function pipelineXml(script: string, parameters = ""): string {
  return `<?xml version='1.1' encoding='UTF-8'?>
<flow-definition plugin="workflow-job"><properties>${parameters}</properties>
<definition class="org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition"><script>${script}</script><sandbox>true</sandbox></definition></flow-definition>`;
}

const SLEEP_PARAMETER =
  "<hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>SLEEP</name><defaultValue>120</defaultValue></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty>";

function uniqueName(prefix: string): string {
  return `${prefix}-${Date.now().toString(36)}`;
}

function json(result: { stdout: string; output: string }): JsonOutput {
  try {
    return JSON.parse(result.stdout) as JsonOutput;
  } catch {
    throw new Error(`Expected JSON on stdout:\n${result.output}`);
  }
}

async function stopBuild(buildUrl: string): Promise<void> {
  await postUrl(`${buildUrl}stop`);
  await finishedResult(buildUrl);
}

describe.skipIf(!jenkinsUrl)("daily-use bug fixes on real Jenkins", () => {
  // `run` read each job's lastBuild, so of two concurrent builds of one
  // Pipeline only the newest showed, and none once the newest finished.
  test("run lists every running build of a job with concurrent builds", async () => {
    const job = uniqueName("daily-concurrent");
    await createItem(
      job,
      pipelineXml(
        "sleep(time: params.SLEEP as int, unit: 'SECONDS')",
        SLEEP_PARAMETER,
      ),
    );
    const builds: string[] = [];
    try {
      builds.push(await startedBuild(job, "buildWithParameters"));
      builds.push(await startedBuild(job, "buildWithParameters"));
      await withCliHome(async (home) => {
        const run = await invokeCli(home, ["run", "--json"]);
        expect(run.exitCode, run.output).toBe(0);
        const urls = (json(run).data as Array<{ url: string }>).map(
          (build) => build.url,
        );
        expect(urls).toEqual(expect.arrayContaining(builds));
      });
    } finally {
      for (const build of builds) await stopBuild(build);
      await deleteItem(job);
    }
  }, 120_000);

  // The detail of a 404 was Jenkins' whole page as text: header, search box,
  // user menu and version, around "Not Found".
  test("a missing build's error keeps Jenkins' message, not its page layout", async () => {
    await withCliHome(async (home) => {
      const status = await invokeCli(home, [
        "status",
        "--job-url",
        `${jenkinsUrl}/job/cli-smoke/`,
        "--build",
        "999999",
        "--json",
      ]);
      expect(status.exitCode, status.output).toBe(4);
      const error = json(status).error!;
      expect(error.code).toBe("BUILD_NOT_FOUND");
      expect(error.message).toContain("Not Found");
      expect(error.message).not.toContain("Skip to content");
      expect(error.message).not.toContain("Manage Jenkins");
    });
  }, 60_000);

  test("logs --stage matches a stage name typed in another case", async () => {
    const job = uniqueName("daily-stage-case");
    await createItem(
      job,
      pipelineXml("stage('Deploy') { echo 'daily-deploy-marker' }"),
    );
    try {
      const build = await startedBuild(job, "build");
      expect(await finishedResult(build)).toBe("SUCCESS");
      await withCliHome(async (home) => {
        const logs = await invokeCli(home, [
          "logs",
          "--job-url",
          `${jenkinsUrl}/job/${job}/`,
          "--stage",
          "deploy",
          "--plain",
        ]);
        expect(logs.exitCode, logs.output).toBe(0);
        expect(logs.stdout).toContain("daily-deploy-marker");
      });
    } finally {
      await deleteItem(job);
    }
  }, 120_000);

  // Every other command refused a --job-url outside the profile's
  // controller; build sent the profile's credentials there.
  test("build --job-url refuses a URL on another controller", async () => {
    const job = uniqueName("daily-cross-controller");
    await createItem(job, pipelineXml("echo 'should-not-run'"));
    try {
      // The same Jenkins under another origin, so a sent request would build.
      const otherOrigin = new URL(jenkinsUrl!);
      otherOrigin.hostname =
        otherOrigin.hostname === "localhost" ? "127.0.0.1" : "localhost";
      await withCliHome(async (home) => {
        const build = await invokeCli(home, [
          "build",
          "--job-url",
          `${otherOrigin.origin}${otherOrigin.pathname}/job/${job}/`,
          "--json",
        ]);
        expect(build.exitCode, build.output).toBe(2);
        expect(json(build).error!.code).toBe("CROSS_CONTROLLER_URL");
      });
      const state = await jenkinsJson<{ lastBuild: unknown; inQueue: boolean }>(
        `${jenkinsUrl}/job/${job}/api/json?tree=lastBuild[number],inQueue`,
      );
      expect(state).toEqual(
        expect.objectContaining({ lastBuild: null, inQueue: false }),
      );
    } finally {
      await deleteItem(job);
    }
  }, 60_000);

  // Jenkins drops a parameter the job does not define, so `--branch` sent
  // as BRANCH to a job that names it GIT_REF built the default branch.
  test("build --branch refuses a job without the branch parameter", async () => {
    const job = uniqueName("daily-branch-param");
    await createItem(
      job,
      pipelineXml(
        "echo params.GIT_REF",
        "<hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>GIT_REF</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty>",
      ),
    );
    try {
      await withCliHome(async (home) => {
        const build = await invokeCli(home, [
          "build",
          "--job-url",
          `${jenkinsUrl}/job/${job}/`,
          "--branch",
          "feature/daily",
          "--json",
        ]);
        expect(build.exitCode, build.output).toBe(2);
        const error = json(build).error!;
        expect(error.code).toBe("INVALID_USAGE");
        expect(error.message).toContain('no parameter "BRANCH"');
        expect(error.hints).toContain("Its parameters: GIT_REF.");
      });
      const state = await jenkinsJson<{ lastBuild: unknown; inQueue: boolean }>(
        `${jenkinsUrl}/job/${job}/api/json?tree=lastBuild[number],inQueue`,
      );
      expect(state).toEqual(
        expect.objectContaining({ lastBuild: null, inQueue: false }),
      );
    } finally {
      await deleteItem(job);
    }
  }, 60_000);

  // Jenkins names a queued task by its short name, so `folder/job` (or a
  // multibranch `repo/branch`) matched nothing.
  test("queue --job matches a queued job by its full folder path", async () => {
    const folder = uniqueName("daily-queue-folder");
    const job = "never-starts";
    let id: string | undefined;
    try {
      await createItem(folder, FOLDER_XML);
      // Its label matches no agent, so the build stays queued.
      await createItem(
        job,
        "<project><assignedNode>daily-agent-that-does-not-exist</assignedNode><canRoam>false</canRoam></project>",
        folder,
      );
      const trigger = await post(`/job/${folder}/job/${job}/build?delay=0sec`);
      expect(trigger.status).toBe(201);
      id = trigger.headers.get("location")!.match(/item\/(\d+)/)![1]!;
      await withCliHome(async (home) => {
        const queue = await invokeCli(home, [
          "queue",
          "--job",
          `${folder}/${job}`,
          "--json",
        ]);
        expect(queue.exitCode, queue.output).toBe(0);
        expect(json(queue).data).toEqual([
          expect.objectContaining({ id: Number(id), jobName: job }),
        ]);
      });
    } finally {
      if (id) await post(`/queue/cancelItem?id=${id}`);
      await post(`/job/${folder}/doDelete`);
    }
  }, 60_000);

  // A folder or multibranch URL read as a job that was never built:
  // history printed [] and status a null build, both with exit 0; wait
  // waited for a first build; build POSTed to the folder.
  test("commands refuse a folder URL instead of reporting no builds", async () => {
    const folder = uniqueName("daily-folder");
    await createItem(folder, FOLDER_XML);
    try {
      await withCliHome(async (home) => {
        const folderUrl = `${jenkinsUrl}/job/${folder}/`;
        for (const args of [
          ["history"],
          ["status"],
          ["wait", "--timeout", "10s"],
          ["logs"],
          ["cancel"],
          ["build"],
        ]) {
          const result = await invokeCli(home, [
            ...args,
            "--job-url",
            folderUrl,
          ]);
          expect(result.exitCode, result.output).toBe(4);
          expect(result.stderr).toContain(
            "is not a job; it may be a folder or a multibranch project.",
          );
        }
      });
      const queue = await jenkinsJson<{
        items: Array<{ task: { url: string } }>;
      }>(`${jenkinsUrl}/queue/api/json?tree=items[task[url]]`);
      expect(
        queue.items.filter((item) => item.task.url.includes(folder)),
      ).toEqual([]);
    } finally {
      await deleteItem(folder);
    }
  }, 120_000);

  // TIMEOUT is the wait's outcome; the build itself was reported as a
  // finished build with result TIMEOUT.
  test("wait --json on timeout reports the build as still running", async () => {
    const job = uniqueName("daily-wait-timeout");
    await createItem(
      job,
      pipelineXml(
        "sleep(time: params.SLEEP as int, unit: 'SECONDS')",
        SLEEP_PARAMETER,
      ),
    );
    let build: string | undefined;
    try {
      build = await startedBuild(job, "buildWithParameters");
      await withCliHome(async (home) => {
        const wait = await invokeCli(home, [
          "wait",
          "--build-url",
          build!,
          "--timeout",
          "2s",
          "--json",
        ]);
        expect(wait.exitCode, wait.output).toBe(124);
        expect(json(wait).data).toEqual(
          expect.objectContaining({
            result: "TIMEOUT",
            build: expect.objectContaining({ building: true, result: null }),
          }),
        );
      });
      expect((await buildState(build)).building).toBe(true);
    } finally {
      if (build) await stopBuild(build);
      await deleteItem(job);
    }
  }, 120_000);
});
