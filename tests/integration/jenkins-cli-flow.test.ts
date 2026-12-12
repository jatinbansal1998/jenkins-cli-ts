/**
 * Command-line flows agents run often (stdout piped, often --json) that the
 * TypeScript 1.x CLI also got wrong. Each scenario triggers or creates what
 * it reads and waits for its builds to finish, so it leaves the controller
 * idle and reads no other scenario's state.
 */
import { describe, expect, test } from "bun:test";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  findJobCachePath,
  integrationCliExecutable,
  jenkinsUrl,
  parseJson,
  runCli,
  runCliExpectFailure,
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
/** A job whose branch parameter is not named BRANCH, the CLI's default. */
const GIT_REF_JOB_CONFIG =
  "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>GIT_REF</name><defaultValue>main</defaultValue></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties><builders/></project>";
/** A bracketed Timestamper stamp at the start of a log line. */
const LINE_TIMESTAMP = /^\[\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z\] /;

function hoursAgo(hours: number): string {
  return new Date(Date.now() - hours * 60 * 60 * 1000).toISOString();
}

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

/** The parameters Jenkins recorded on a build, by name. */
async function buildParameters(
  buildUrl: string,
): Promise<Record<string, string>> {
  const build = await jenkinsJson<{
    actions: Array<{ parameters?: Array<{ name: string; value: string }> }>;
  }>(`${buildUrl}api/json?tree=actions[parameters[name,value]]`);
  return Object.fromEntries(
    build.actions
      .flatMap((action) => action.parameters ?? [])
      .map((parameter) => [parameter.name, parameter.value]),
  );
}

function pipelineConfig(script: string): string {
  const escaped = script
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
  return `<flow-definition plugin="workflow-job"><definition class="org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition" plugin="workflow-cps"><script>${escaped}</script><sandbox>true</sandbox></definition></flow-definition>`;
}

type PipedOptions = {
  cwd?: string;
  stdin?: string;
  env?: Record<string, string | undefined>;
};

/** Runs the CLI the way an agent does: piped stdio and no flags added. */
async function runPiped(
  home: string,
  args: string[],
  options: PipedOptions = {},
) {
  const subprocess = Bun.spawn({
    cmd: [integrationCliExecutable, ...args, "--no-banner"],
    cwd: options.cwd,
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
      ...options.env,
    },
    stdin: options.stdin === undefined ? "ignore" : new Blob([options.stdin]),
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

  test("lint checks a Jenkinsfile with Jenkins before it is pushed", async () => {
    const valid = `pipeline {
  agent any
  stages {
    stage('Build') { steps { echo 'hi' } }
  }
}
`;
    // Jenkins reports the section error first; lint lists by line.
    const invalid = `pipeline {
  agent any
  stages {
    stage('Build') { steps { echo 'hi' } }
    stage('Test') { }
  }
  postt { always { echo 'x' } }
}
`;
    const scripted = "node { stage('Build') { echo 'hi' } }\n";
    // Jenkins quotes the stage name in its error, so the words that mark a
    // Scripted Pipeline appear in an ordinary Declarative error.
    const decoy =
      "pipeline {\n  agent any\n  stages {\n    stage(\"did not contain the 'pipeline' step\") { }\n  }\n}\n";
    const dir = mkdtempSync(join(tmpdir(), "jenkins-cli-lint-"));
    try {
      writeFileSync(join(dir, "Jenkinsfile"), valid);
      const invalidPath = join(dir, "invalid.groovy");
      writeFileSync(invalidPath, invalid);
      const scriptedPath = join(dir, "scripted.groovy");
      writeFileSync(scriptedPath, scripted);
      const decoyPath = join(dir, "decoy.groovy");
      writeFileSync(decoyPath, decoy);
      await withCliHome(async (home) => {
        const byDefault = await runPiped(home, ["lint"], { cwd: dir });
        expect(byDefault.exitCode, byDefault.output).toBe(0);
        expect(byDefault.stdout).toBe(
          "OK: Jenkinsfile is a valid Declarative Pipeline.\n",
        );

        const errors = [
          {
            message:
              'Expected one of "steps", "stages", or "parallel" for stage "Test"',
            line: 5,
            column: 5,
          },
          { message: 'Undefined section "postt"', line: 7, column: 3 },
        ];
        const json = await runPiped(home, ["lint", invalidPath, "--json"]);
        expect(json.exitCode, json.output).toBe(1);
        expect(JSON.parse(json.stdout)).toEqual({
          ok: true,
          command: "lint",
          data: { file: invalidPath, valid: false, errors },
        });

        const fromStdin = await runPiped(home, ["lint", "-"], {
          stdin: invalid,
        });
        expect(fromStdin.exitCode, fromStdin.output).toBe(1);
        expect(fromStdin.stdout).toBe("");
        expect(fromStdin.stderr).toBe(
          errors
            .map(
              (error) =>
                `ERROR: <stdin>:${error.line}:${error.column}: ${error.message}\n`,
            )
            .join(""),
        );

        const notDeclarative = await runPiped(home, [
          "lint",
          scriptedPath,
          "--json",
        ]);
        expect(notDeclarative.exitCode, notDeclarative.output).toBe(2);
        expect(JSON.parse(notDeclarative.stdout).error.code).toBe(
          "JENKINSFILE_NOT_DECLARATIVE",
        );

        const declarative = await runPiped(home, ["lint", decoyPath, "--json"]);
        expect(declarative.exitCode, declarative.output).toBe(1);
        expect(JSON.parse(declarative.stdout)).toMatchObject({
          ok: true,
          data: { valid: false, errors: [{ line: 4, column: 5 }] },
        });

        // Validation writes nothing, so Overall/Read is enough.
        const reader = await runPiped(home, ["lint"], {
          cwd: dir,
          env: {
            JENKINS_USER:
              process.env.JENKINS_INTEGRATION_READER_USER ??
              "integration-reader",
            JENKINS_API_TOKEN: process.env.JENKINS_INTEGRATION_READER_TOKEN,
          },
        });
        expect(reader.exitCode, reader.output).toBe(0);
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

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

  test("list --json reports when its cached jobs were fetched", async () => {
    await withCliHome(async (home) => {
      const first = parseJson<{ cachedAt: string }>(
        await runCli(home, ["list", "--refresh", "--json"]),
      );
      const cachePath = await findJobCachePath(home);
      const cache = JSON.parse(readFileSync(cachePath, "utf8")) as {
        fetchedAt: string;
      };
      expect(first.cachedAt).toBe(cache.fetchedAt);

      const cached = parseJson<{ cachedAt: string }>(
        await runCli(home, ["list", "--json"]),
      );
      expect(cached.cachedAt).toBe(cache.fetchedAt);

      const refreshed = parseJson<{ cachedAt: string }>(
        await runCli(home, ["list", "--refresh", "--json"]),
      );
      expect(Date.parse(refreshed.cachedAt)).toBeGreaterThan(
        Date.parse(first.cachedAt),
      );
    });
  }, 60_000);

  test("a job cache is refreshed in the background after 3h, not before", async () => {
    await withCliHome(async (home) => {
      await runCli(home, ["list", "--json"]);
      const cachePath = await findJobCachePath(home);
      const cache = JSON.parse(readFileSync(cachePath, "utf8")) as object;
      const twoHoursAgo = hoursAgo(2);
      writeFileSync(
        cachePath,
        JSON.stringify({ ...cache, fetchedAt: twoHoursAgo }),
      );
      // parseJson asserts an empty stderr: no refresh hint.
      const young = parseJson<{ cachedAt: string }>(
        await runCli(home, ["list", "--json"]),
      );
      expect(young.cachedAt).toBe(twoHoursAgo);
      expect(existsSync(`${cachePath}.refreshing`)).toBe(false);

      const fourHoursAgo = hoursAgo(4);
      writeFileSync(
        cachePath,
        JSON.stringify({ ...cache, fetchedAt: fourHoursAgo }),
      );
      const old = await runCli(home, ["list", "--json"]);
      expect(old.stderr).toContain("Job cache is 4h old");
      expect((JSON.parse(old.stdout) as { cachedAt: string }).cachedAt).toBe(
        fourHoursAgo,
      );
      // The detached worker rewrites the cache after the command returned.
      await until(async () => {
        const current = JSON.parse(readFileSync(cachePath, "utf8")) as {
          fetchedAt: string;
        };
        return current.fetchedAt !== fourHoursAgo &&
          !existsSync(`${cachePath}.refreshing`)
          ? true
          : undefined;
      });
    });
  }, 90_000);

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

  test("list --search keeps only matching jobs, folder jobs included", async () => {
    await withCliHome(async (home) => {
      type Listed = {
        ok: boolean;
        command: string;
        data: Array<Record<string, unknown>>;
      };
      const nested = parseJson<Listed>(
        await runCli(home, ["list", "--search", "nested smoke", "--json"]),
      );
      expect(nested.ok).toBe(true);
      expect(nested.command).toBe("list");
      expect(nested.data[0]).toEqual(
        expect.objectContaining({
          name: "nested smoke",
          fullName: "team/nested smoke",
          url: `${jenkinsUrl}/job/team/job/nested%20smoke/`,
        }),
      );
      for (const job of nested.data) {
        expect(
          Object.keys(job).filter(
            (key) =>
              !["name", "fullName", "url", "disabled", "lastBuild"].includes(
                key,
              ),
          ),
        ).toEqual([]);
      }
      expect(nested.data.map((job) => job.name)).not.toContain("cli-no-params");

      const candidates = (
        await runCli(home, ["list", "--search", "cli-candidate"])
      ).stdout;
      expect(candidates).toContain("team/cli-candidate-api");
      expect(candidates).toContain("team/cli-candidate-web");
      expect(candidates).not.toContain("cli-no-params");

      const missing = "zz-flow-no-such-job";
      expect((await runCli(home, ["list", "--search", missing])).stdout).toBe(
        `OK: No jobs match "${missing}".\n`,
      );
      expect(
        parseJson<Listed>(
          await runCli(home, ["list", "--search", missing, "--json"]),
        ).data,
      ).toEqual([]);
    });
  }, 60_000);

  test("logs keeps Timestamper stamps unless --no-timestamps", async () => {
    const buildUrl = await finishedBuild("cli-timestamped-logs");
    await withCliHome(async (home) => {
      const logs = async (args: string[]) =>
        splitLogLines(
          (
            await runCli(home, [
              "logs",
              "--build-url",
              buildUrl,
              "--no-follow",
              ...args,
            ])
          ).stdout,
        ).map((line) => line.trimEnd());
      const stamped = await logs(["--timestamps"]);
      expect(
        stamped.find((line) => line.endsWith("timestamped-log-old")),
      ).toMatch(LINE_TIMESTAMP);
      expect(await logs([])).toEqual(stamped);

      const stripped = await logs(["--no-timestamps"]);
      expect(stripped).toContain("timestamped-log-old");
      expect(stripped.filter((line) => LINE_TIMESTAMP.test(line))).toEqual([]);
    });
  }, 120_000);

  test("build --branch-param puts --branch in the named parameter", async () => {
    const job = "cli-flow-branch-param";
    await createItem(job, GIT_REF_JOB_CONFIG);
    try {
      await withCliHome(async (home) => {
        const build = parseJson<{
          data: { result: string; buildUrl: string };
        }>(
          await runCli(home, [
            "build",
            "--job-url",
            `${jenkinsUrl}/job/${job}/`,
            "--branch",
            "feature/flow-build",
            "--branch-param",
            "GIT_REF",
            "--watch",
            "--json",
          ]),
        );
        expect(build.data.result).toBe("SUCCESS");
        expect(await buildParameters(build.data.buildUrl)).toEqual({
          GIT_REF: "feature/flow-build",
        });
      });
    } finally {
      await deleteItem(job);
    }
  }, 120_000);

  test("auth login --branch-param sets the parameter later builds fill", async () => {
    const job = "cli-flow-login-branch-param";
    await createItem(job, GIT_REF_JOB_CONFIG);
    try {
      await withCliHome(async (home) => {
        // Only the profile may supply credentials and the parameter name.
        const profileOnly = {
          JENKINS_URL: undefined,
          JENKINS_USER: undefined,
          JENKINS_API_TOKEN: undefined,
          JENKINS_BRANCH_PARAM: undefined,
          JENKINS_CLI_KEYRING_BACKEND: "null",
        };
        // `auth login` reads the token only from --token or a prompt.
        await runCli(
          home,
          [
            "auth",
            "login",
            "--profile",
            "flow",
            "--url",
            jenkinsUrl!,
            "--user",
            process.env.JENKINS_INTEGRATION_USER!,
            "--token",
            process.env.JENKINS_INTEGRATION_TOKEN!,
            "--branch-param",
            "GIT_REF",
            "--no-keychain",
          ],
          profileOnly,
        );
        const build = parseJson<{
          data: { result: string; buildUrl: string };
        }>(
          await runCli(
            home,
            [
              "build",
              "--job-url",
              `${jenkinsUrl}/job/${job}/`,
              "--branch",
              "feature/flow-login",
              "--watch",
              "--json",
            ],
            profileOnly,
          ),
        );
        expect(build.data.result).toBe("SUCCESS");
        expect(await buildParameters(build.data.buildUrl)).toEqual({
          GIT_REF: "feature/flow-login",
        });
      });
    } finally {
      await deleteItem(job);
    }
  }, 120_000);

  test("auth login --token-stdin saves a working profile and updates --protected with other fields", async () => {
    await withCliHome(async (home) => {
      const profileOnly = {
        JENKINS_URL: undefined,
        JENKINS_USER: undefined,
        JENKINS_API_TOKEN: undefined,
        JENKINS_CLI_KEYRING_BACKEND: "null",
      };
      const login = await runPiped(
        home,
        [
          "auth",
          "login",
          "--profile",
          "stdin-profile",
          "--url",
          jenkinsUrl!,
          "--user",
          process.env.JENKINS_INTEGRATION_USER!,
          "--token-stdin",
          "--no-keychain",
        ],
        {
          env: profileOnly,
          stdin: `${process.env.JENKINS_INTEGRATION_TOKEN!}\n`,
        },
      );
      expect(login.exitCode, login.output).toBe(0);

      const status = parseJson<{
        data: { success: boolean; probe?: { jenkinsUser?: string } };
      }>(
        await runCli(
          home,
          ["auth", "status", "--profile", "stdin-profile", "--json"],
          profileOnly,
        ),
      );
      expect(status.data.success).toBe(true);
      expect(status.data.probe?.jenkinsUser).toBe(
        process.env.JENKINS_INTEGRATION_USER,
      );

      // Updating an existing profile with --token-stdin + --protected must
      // apply both the rotated token/branch-param and the read-only flag.
      const rotate = await runPiped(
        home,
        [
          "auth",
          "login",
          "--profile",
          "stdin-profile",
          "--branch-param",
          "GIT_REF",
          "--token-stdin",
          "--protected",
          "--no-keychain",
        ],
        {
          env: profileOnly,
          stdin: `${process.env.JENKINS_INTEGRATION_TOKEN!}\n`,
        },
      );
      expect(rotate.exitCode, rotate.output).toBe(0);

      const blocked = await runCliExpectFailure(
        home,
        ["build", "cli-no-params", "--profile", "stdin-profile", "--json"],
        profileOnly,
      );
      expect(blocked.exitCode).toBe(5);
      expect(parseJson<{ error: { code: string } }>(blocked).error.code).toBe(
        "PROFILE_PROTECTED",
      );
    });
  }, 60_000);
});
