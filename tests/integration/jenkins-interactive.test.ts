/**
 * Interactive menus and prompts driven through a pseudo-terminal: the job
 * picker's action menu, history, logs, artifacts, queue and auth. Builds are
 * triggered over the REST API, not with the CLI, so every scenario reads only
 * state it created itself.
 */
import { describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  findJobCachePath,
  integrationRuntimeDir,
  jenkinsUrl,
  observeInteractiveCli,
  parseJson,
  pollCli,
  runCli,
  withCliHome,
} from "./jenkins/harness";
import { jenkinsJson, post, until } from "./jenkins-rest";
import { runInteractiveCliToExit } from "./jenkins-pty";

const down = "\u001b[B";
const esc = "\u001b";

async function runGit(...args: string[]): Promise<void> {
  const child = Bun.spawn({
    cmd: ["git", ...args],
    stdout: "pipe",
    stderr: "pipe",
  });
  const stderr = await new Response(child.stderr).text();
  if ((await child.exited) !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${stderr}`);
  }
}
/** Triggers `job` and waits for that build to finish; returns its number. */
async function finishedBuild(job: string, query = ""): Promise<number> {
  const endpoint = query ? `buildWithParameters${query}` : "build";
  const trigger = await post(`/job/${job}/${endpoint}`);
  expect(trigger.status).toBe(201);
  const queueUrl = trigger.headers.get("location")!;
  const buildUrl = await until(async () => {
    const item = await jenkinsJson<{ executable?: { url: string } }>(
      `${queueUrl}api/json`,
    );
    return item.executable?.url;
  });
  return await until(async () => {
    const build = await jenkinsJson<{ building: boolean; number: number }>(
      `${buildUrl}api/json?tree=building,number`,
    );
    return build.building ? undefined : build.number;
  });
}

describe.skipIf(!jenkinsUrl || process.platform === "win32")(
  "interactive menus on real Jenkins",
  () => {
    test("list menu shows a job's parameters and stays on the job", async () => {
      await withCliHome(async (home) => {
        await runCli(home, ["list", "--refresh", "--json"]);
        const session = await observeInteractiveCli(
          home,
          ["list", "--no-banner"],
          [
            { text: "Job name or description", input: "cli-branch\r" },
            // View parameters is the fourth action.
            { text: "Action for cli-branch", input: `${down.repeat(3)}\r` },
            { text: "Additional rerun parameter", input: "" },
            { text: "Action for cli-branch", input: "" },
          ],
        );
        expect(session.output).toContain("Branch selected by the CLI");
      });
    }, 60_000);

    test("history shows a build's URL, then rebuilds it", async () => {
      await withCliHome(async (home) => {
        const number = await finishedBuild("cli-no-params");
        const [latest] = parseJson<{ data: { number: number; url: string }[] }>(
          await runCli(home, [
            "history",
            "--job",
            "cli-no-params",
            "--limit",
            "1",
            "--json",
          ]),
        ).data;
        expect(latest?.number).toBe(number);

        const session = await observeInteractiveCli(
          home,
          ["history", "--job", "cli-no-params", "--no-banner"],
          [
            { text: "Select a build or action", input: "\r" },
            // Show URL is the fifth action.
            {
              text: `Build #${number} for cli-no-params`,
              input: `${down.repeat(4)}\r`,
            },
            { text: `OK: Build URL: ${latest!.url}`, input: "" },
            // The menu returns; Rebuild is the first action.
            { text: `Build #${number} for cli-no-params`, input: "\r" },
            { text: "Next action for cli-no-params", input: esc },
          ],
        );
        expect(session.output).toContain(
          `OK: Rebuilding cli-no-params from #${number}.`,
        );
        // The rebuild is a new build; let it finish so the controller idles.
        await until(async () => {
          const job = await jenkinsJson<{
            lastBuild?: { number: number; building: boolean };
          }>(
            `${jenkinsUrl}/job/cli-no-params/api/json?tree=lastBuild[number,building]`,
          );
          return job.lastBuild &&
            job.lastBuild.number > number &&
            !job.lastBuild.building
            ? true
            : undefined;
        });
      });
    }, 120_000);

    test("logs picks a build and shows its last lines", async () => {
      await withCliHome(async (home) => {
        const number = await finishedBuild("cli-no-params");
        await runCli(home, ["list", "--refresh", "--json"]);
        // Run from the list menu so a prompt follows the log: the macOS
        // expect wrapper matches raw output, where a log line need not end
        // in a bare newline, and Linux stops the CLI after the last step.
        const session = await observeInteractiveCli(
          home,
          ["list", "--no-banner"],
          [
            { text: "Job name or description", input: "cli-no-params\r" },
            // Logs is the seventh action.
            {
              text: "Action for cli-no-params",
              input: `${down.repeat(6)}\r`,
            },
            // The menu passes the job URL, so the picker names the job by
            // it (ops-helpers.ts:54).
            {
              text: `Select a build for ${jenkinsUrl}/job/cli-no-params`,
              input: "\r",
            },
            // Last N lines is the second view.
            { text: "Choose log view", input: `${down}\r` },
            { text: "Number of existing lines", input: "3\r" },
            { text: "Action for cli-no-params", input: "" },
          ],
        );
        expect(session.output).toContain(`Latest: #${number} (SUCCESS)`);
        expect(session.output).toContain("no-params-success");
        expect(session.output).not.toContain("Started by");
      });
    }, 120_000);

    test("artifacts downloads the picked file to the destination", async () => {
      const dest = mkdtempSync(join(tmpdir(), "jenkins-cli-artifacts-"));
      try {
        await withCliHome(async (home) => {
          await finishedBuild("cli-exact", "?MESSAGE=interactive-pick");
          await observeInteractiveCli(
            home,
            ["artifacts", "--job", "cli-exact", "--dest", dest, "--no-banner"],
            [
              { text: "Select artifacts to download", input: " \r" },
              // The destination prompt starts at --dest.
              { text: "Destination directory", input: "\r" },
              { text: `OK: Downloaded 1 artifact to ${dest}.`, input: "" },
            ],
          );
          expect(readFileSync(join(dest, "exact-artifact.txt"), "utf8")).toBe(
            "exact-artifact:interactive-pick\n",
          );
        });
      } finally {
        rmSync(dest, { recursive: true, force: true });
      }
    }, 120_000);

    test("auth login prompts for each value; logout asks first", async () => {
      await withCliHome(async (home) => {
        const url = jenkinsUrl!.replace(/\/+$/, "");
        // Login saves without calling Jenkins, so synthetic values do. A short
        // user also keeps the security-page prompt under the 120-column
        // terminal, where clack would wrap it.
        const user = "cli-user";
        await observeInteractiveCli(
          home,
          ["auth", "login", "--no-keychain"],
          [
            { text: "Profile name", input: "\r" },
            { text: "Jenkins URL", input: `${url}\r` },
            {
              text: `Open ${url} in your browser? (useful for finding your Jenkins username)`,
              input: "\r",
            },
            { text: "Jenkins username", input: `${user}\r` },
            {
              text: `Open ${url}/user/${encodeURIComponent(user)}/security/ in your browser? (useful for creating an API token)`,
              input: "\r",
            },
            {
              text: "Jenkins API token",
              input: "synthetic-token\r",
            },
            { text: "Branch parameter name (default: BRANCH)", input: "\r" },
            {
              text: "Make this profile read-only? (blocks builds, cancels, reruns)",
              input: "\r",
            },
            {
              text: "Credentials are ready. Use --profile 'default' to target this profile.",
              input: "",
            },
          ],
        );
        const profiles = () =>
          runCli(home, ["auth", "list", "--json"]).then(
            (result) =>
              parseJson<{ data: { profiles: { name: string }[] } }>(result).data
                .profiles,
          );
        expect((await profiles()).map((profile) => profile.name)).toEqual([
          "default",
        ]);

        const logoutPrompt =
          'Log out profile "default"? This deletes its stored credentials.';
        // Enter takes the default answer, No, which aborts.
        await observeInteractiveCli(
          home,
          ["auth", "logout"],
          [
            { text: logoutPrompt, input: "\r" },
            { text: "ERROR: Operation cancelled.", input: "" },
          ],
        );
        expect(await profiles()).toHaveLength(1);

        await observeInteractiveCli(
          home,
          ["auth", "logout"],
          [
            { text: logoutPrompt, input: "y" },
            { text: 'OK: Logged out profile "default".', input: "" },
          ],
        );
        expect(await profiles()).toEqual([]);
      });
    }, 120_000);

    test("a profile name typed with spaces or U+FEFF re-logs into the stored protected profile", async () => {
      await withCliHome(async (home) => {
        const url = jenkinsUrl!.replace(/\/+$/, "");
        const login = await runCli(home, [
          "auth",
          "login",
          "--profile",
          "prod",
          "--url",
          url,
          "--user",
          "cli-user",
          "--token",
          "synthetic-token",
          "--protected",
          "--no-keychain",
          "--non-interactive",
        ]);
        expect(login.exitCode, login.output).toBe(0);

        // Backspaces clear the name TS prefills (Rust shows it as a default
        // instead). Enter then keeps every stored answer, including
        // read-only: Yes.
        await observeInteractiveCli(
          home,
          ["auth", "login", "--no-keychain"],
          [
            // JS trim also drops U+FEFF, which a pasted name can carry.
            {
              text: "Profile name",
              input: `${"\u007f".repeat(8)}\uFEFF prod \uFEFF\r`,
            },
            { text: "Jenkins URL", input: "\r" },
            {
              text: `Open ${url} in your browser? (useful for finding your Jenkins username)`,
              input: "\r",
            },
            { text: "Jenkins username", input: "\r" },
            {
              text: `Open ${url}/user/cli-user/security/ in your browser? (useful for creating an API token)`,
              input: "\r",
            },
            {
              text: "Jenkins API token (leave blank to keep current token)",
              input: "\r",
            },
            { text: "Branch parameter name (default: BRANCH)", input: "\r" },
            {
              text: "Make this profile read-only? (blocks builds, cancels, reruns)",
              input: "\r",
            },
            {
              text: "Credentials are ready. Use --profile 'prod' to target this profile.",
              input: "",
            },
          ],
        );
        const config = JSON.parse(
          readFileSync(
            join(home, ".config", "jenkins-cli", "jenkins-cli-config.json"),
            "utf8",
          ),
        ) as { profiles: Record<string, { protected?: boolean }> };
        expect(Object.keys(config.profiles)).toEqual(["prod"]);
        expect(config.profiles.prod?.protected).toBe(true);
      });
    }, 120_000);

    test("a mistyped --job with one cached job opens the picker instead of using it", async () => {
      await withCliHome(async (home) => {
        await runCli(home, ["list", "--refresh", "--json"]);
        const cachePath = await findJobCachePath(home);
        const cache = JSON.parse(await Bun.file(cachePath).text()) as {
          jobs: { name: string }[];
        };
        await Bun.write(
          cachePath,
          JSON.stringify({
            ...cache,
            jobs: cache.jobs.filter((job) => job.name === "cli-branch"),
          }),
        );
        const session = await observeInteractiveCli(
          home,
          ["params", "--job", "zzzz", "--no-banner"],
          [
            // The picker opens on the typo; correct it to the cached job.
            {
              text: "Job name or description",
              input: `${"\u007f".repeat(4)}cli-branch\r`,
            },
            { text: "Additional rerun parameter", input: "" },
          ],
        );
        expect(session.output).toContain("Branch selected by the CLI");
      });
    }, 60_000);

    test("job picker opens ranked for the current git repo, module dir, and current git branch", async () => {
      const checkout = mkdtempSync(
        join(tmpdir(), "jenkins-cli-infer-interactive-"),
      );
      try {
        await withCliHome(async (home) => {
          await pollCli(
            home,
            ["list", "--refresh", "--json"],
            (result) =>
              result.stdout.includes(
                '"demo-app-multibranch/feature%2Finfer"',
              ) &&
              result.stdout.includes('"demo-app-multibranch/main"') &&
              result.stdout.includes('"demo-app-worker-deploy"'),
            60_000,
          );
          for (const job of [
            "demo-app-multibranch/feature%2Finfer",
            "demo-app-multibranch/main",
            "demo-app-worker-deploy",
          ]) {
            await runCli(home, [
              "build",
              "--job",
              job,
              "--without-params",
              "--watch",
            ]);
          }
          await runCli(home, ["list", "--refresh", "--json"]);
          const featureStatus = parseJson<{
            data: { build: { revisions: Array<{ remoteUrl?: string }> } };
          }>(
            await runCli(home, [
              "status",
              "--job",
              "demo-app-multibranch/feature%2Finfer",
              "--json",
            ]),
          );
          const recordedRemote =
            featureStatus.data.build.revisions[0]?.remoteUrl;
          expect(recordedRemote).toBeString();

          await runGit(
            "clone",
            join(integrationRuntimeDir!, "demo-app.git"),
            checkout,
          );
          await runGit("-C", checkout, "switch", "feature/infer");
          await runGit(
            "-C",
            checkout,
            "remote",
            "set-url",
            "origin",
            recordedRemote!,
          );

          // Repo root on `feature/infer`: picker shows git context label and
          // highlights the multibranch sub-job first; Enter picks it.
          const rootPick = await observeInteractiveCli(
            home,
            ["params", "--no-banner"],
            [
              { text: "from git: demo-app @ feature/infer", input: "" },
              {
                text: "● demo-app-multibranch/feature%2Finfer (last: feature/infer)",
                input: "\r",
              },
              {
                text: "OK: No parameter definitions found for this job.",
                input: "",
              },
            ],
            {},
            checkout,
          );
          expect(rootPick.output).toContain(
            "demo-app-multibranch/feature%2Finfer (last: feature/infer)",
          );

          // From `worker/` on `main`: `demo-app-worker-deploy` is ranked #1.
          await runGit("-C", checkout, "switch", "main");
          const workerPick = await observeInteractiveCli(
            home,
            ["params", "--no-banner"],
            [
              { text: "from git: demo-app @ main", input: "" },
              {
                text: "● demo-app-worker-deploy (last: main)",
                input: "\r",
              },
              {
                text: "OK: No parameter definitions found for this job.",
                input: "",
              },
            ],
            {},
            join(checkout, "worker"),
          );
          expect(workerPick.output).toContain(
            "demo-app-worker-deploy (last: main)",
          );

          // `build` on a parameterized job puts the current git branch first,
          // labelled "(current git branch)".
          await runGit("-C", checkout, "switch", "feature/infer");
          const branchPick = await observeInteractiveCli(
            home,
            [
              "build",
              "--job-url",
              `${jenkinsUrl}/job/cli-branch/`,
              "--no-banner",
            ],
            [
              { text: "Build parameters", input: "\r" },
              {
                text: "● feature/infer (current git branch)",
                input: esc,
              },
            ],
            {},
            checkout,
          );
          expect(branchPick.output).toContain(
            "feature/infer (current git branch)",
          );
        });
      } finally {
        rmSync(checkout, { recursive: true, force: true });
      }
    }, 180_000);

    test("status with an exact job name skips the job picker", async () => {
      await withCliHome(async (home) => {
        const number = await finishedBuild("cli-no-params");
        await runCli(home, ["list", "--refresh", "--json"]);
        const session = await observeInteractiveCli(
          home,
          ["status", "cli-no-params", "--no-banner"],
          [{ text: "Action for cli-no-params", input: esc }],
        );
        expect(session.output).toContain(
          `Last build for cli-no-params: #${number}`,
        );
        expect(session.output).not.toContain("Job name or description");
      });
    }, 60_000);

    test.skipIf(process.platform !== "linux")(
      "wait --json and wait --non-interactive do not enable watch controls on a terminal",
      async () => {
        await withCliHome(async (home) => {
          const number = await finishedBuild("cli-no-params");
          const jobUrl = `${jenkinsUrl}/job/cli-no-params/`;
          const jsonRun = await runInteractiveCliToExit(
            home,
            ["wait", "--job-url", jobUrl, "--build", String(number), "--json"],
            [],
          );
          expect(jsonRun.exitCode, jsonRun.output).toBe(0);
          expect(jsonRun.output).not.toContain("HINT: Controls:");
          const payload = JSON.parse(jsonRun.output.trim()) as {
            ok: boolean;
            command: string;
            data: { result: string; build: { number: number } };
          };
          expect(payload).toMatchObject({
            ok: true,
            command: "wait",
            data: { result: "SUCCESS", build: { number } },
          });

          const nonInteractiveRun = await runInteractiveCliToExit(
            home,
            [
              "wait",
              "--job-url",
              jobUrl,
              "--build",
              String(number),
              "--non-interactive",
            ],
            [],
          );
          expect(nonInteractiveRun.exitCode, nonInteractiveRun.output).toBe(0);
          expect(nonInteractiveRun.output).not.toContain("HINT: Controls:");
        });
      },
      60_000,
    );

    // Last: it queues a build that can never start, and cancels it after.
    test("queue shows a queued item's URL and returns to the list", async () => {
      const trigger = await post("/job/cli-always-queued/build");
      expect(trigger.status).toBe(201);
      const id = trigger.headers.get("location")!.match(/item\/(\d+)/)![1]!;
      try {
        await withCliHome(async (home) => {
          const [item] = parseJson<{ data: { id: number; url: string }[] }>(
            await runCli(home, [
              "queue",
              "--job",
              "cli-always-queued",
              "--json",
            ]),
          ).data;
          expect(String(item?.id)).toBe(id);
          await observeInteractiveCli(
            home,
            ["queue", "--job", "cli-always-queued", "--no-banner"],
            [
              { text: "Select a queued item", input: "\r" },
              // Open URL is the second action.
              {
                text: `Queue item #${id} (cli-always-queued)`,
                input: `${down}\r`,
              },
              { text: `OK: Queue item URL: ${item!.url}`, input: "" },
              { text: "Select a queued item", input: esc },
            ],
          );
        });
      } finally {
        await post(`/queue/cancelItem?id=${id}`);
      }
    }, 60_000);
  },
);
