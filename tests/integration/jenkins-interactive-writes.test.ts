/**
 * Interactive write paths driven through a pseudo-terminal: the build flow,
 * the watch keys (Esc stops, c cancels), the input confirmation and the
 * cancel picker. Every scenario leaves nothing running or queued.
 */
import { describe, expect, test } from "bun:test";
import {
  jenkinsUrl,
  observeInteractiveCli,
  runCli,
  withCliHome,
} from "./jenkins/harness";
import {
  buildState,
  finishedResult,
  jenkinsJson,
  post,
  postUrl,
  startedBuild,
  until,
} from "./jenkins-rest";
import { runInteractiveCliToExit } from "./jenkins-pty";

const down = "\u001b[B";
const esc = "\u001b";
// Steps match whole lines, so each text is the complete line as printed.
const controlsHint =
  "HINT: Controls: Esc stops watching. Press c to cancel the build.";

async function lastBuildNumber(job: string): Promise<number> {
  const state = await jenkinsJson<{ lastBuild: { number: number } | null }>(
    `${jenkinsUrl}/job/${job}/api/json?tree=lastBuild[number]`,
  );
  return state.lastBuild?.number ?? 0;
}

async function stopBuild(buildUrl: string): Promise<void> {
  if ((await buildState(buildUrl)).building) {
    await postUrl(`${buildUrl}stop`);
  }
  await finishedResult(buildUrl);
}

/**
 * Cleanup for a scenario whose CLI may have died mid-watch: cancels the job's
 * queue items, then stops every build newer than `after`, so a failure here
 * cannot leave a build that later scenarios queue behind.
 */
async function stopBuildsAfter(job: string, after: number): Promise<void> {
  const queue = await jenkinsJson<{
    items: Array<{ id: number; task: { name?: string } }>;
  }>(`${jenkinsUrl}/queue/api/json?tree=items[id,task[name]]`);
  for (const item of queue.items.filter((queued) => queued.task.name === job)) {
    await post(`/queue/cancelItem?id=${item.id}`);
  }
  const { builds } = await jenkinsJson<{
    builds: Array<{ number: number; url: string }>;
  }>(`${jenkinsUrl}/job/${job}/api/json?tree=builds[number,url]{0,10}`);
  for (const build of builds.filter((run) => run.number > after)) {
    await stopBuild(build.url);
  }
}

async function pendingInputIds(buildUrl: string): Promise<string[]> {
  const actions = await jenkinsJson<Array<{ id: string }>>(
    `${buildUrl}wfapi/pendingInputActions`,
  );
  return actions.map((action) => action.id);
}

describe.skipIf(!jenkinsUrl || process.platform === "win32")(
  "interactive writes on real Jenkins",
  () => {
    test("build picks a job, asks for its parameters and watches it", async () => {
      await withCliHome(async (home) => {
        await runCli(home, ["list", "--refresh", "--json"]);
        const before = await lastBuildNumber("cli-branch");
        const session = await observeInteractiveCli(
          home,
          ["build", "--no-banner"],
          [
            { text: "Job name or description", input: "cli-branch\r" },
            // Configure parameters is the first choice.
            { text: "Build parameters", input: "\r" },
            // Typed text wins over the highlighted cached branch.
            { text: "Branch name", input: "feature/wired\r" },
            {
              text: "EXTRA — Additional rerun parameter",
              input: "from-pty\r",
            },
            { text: "Start build with these parameters?", input: "\r" },
            { text: "Watch build status until completion?", input: "\r" },
            { text: "Next action for cli-branch", input: "" },
          ],
        );
        expect(session.output).toContain("  BRANCH: feature/wired");
        expect(session.output).toContain(
          "--branch 'feature/wired' --param 'EXTRA=from-pty' --watch",
        );
        const build = await jenkinsJson<{
          number: number;
          result: string;
          actions: Array<{
            parameters?: Array<{ name: string; value: string }>;
          }>;
        }>(
          `${jenkinsUrl}/job/cli-branch/lastBuild/api/json?tree=number,result,actions[parameters[name,value]]`,
        );
        expect(build.number).toBeGreaterThan(before);
        // The job exits 17, so the watch saw it fail.
        expect(build.result).toBe("FAILURE");
        expect(
          build.actions.flatMap((action) => action.parameters ?? []),
        ).toEqual(
          expect.arrayContaining([
            {
              _class: expect.any(String),
              name: "BRANCH",
              value: "feature/wired",
            },
            { _class: expect.any(String), name: "EXTRA", value: "from-pty" },
          ]),
        );
      });
    }, 120_000);

    test.skipIf(process.platform !== "linux")(
      "a failed build watched from the list menu sets list's exit code",
      async () => {
        await withCliHome(async (home) => {
          await runCli(home, ["list", "--refresh", "--json"]);
          const before = await lastBuildNumber("cli-branch");
          const { exitCode, output } = await runInteractiveCliToExit(
            home,
            ["list", "--no-banner"],
            [
              { text: "Job name or description", input: "cli-branch\r" },
              // Build is the first action.
              { text: "Action for cli-branch", input: "\r" },
              { text: "Build parameters", input: "\r" },
              { text: "Branch name", input: "feature/exit-code\r" },
              { text: "EXTRA — Additional rerun parameter", input: "\r" },
              { text: "Start build with these parameters?", input: "\r" },
              { text: "Watch build status until completion?", input: "\r" },
              // Esc leaves the post-build menu, then the list menu, then
              // the job picker, which ends the command.
              // Opened from the list, the build flow labels the job by URL.
              {
                text: `Next action for ${jenkinsUrl}/job/cli-branch`,
                input: esc,
              },
              { text: "Action for cli-branch", input: esc },
              { text: "Job name or description", input: esc },
            ],
          );
          expect(output).toContain("FAILURE");
          expect(await lastBuildNumber("cli-branch")).toBeGreaterThan(before);
          // FAILURE's exit code, as `build --watch` exits with it.
          expect(exitCode, output).toBe(1);
        });
      },
      120_000,
    );

    test.skipIf(process.platform !== "linux")(
      "c during a build watch cancels the build and exits 0",
      async () => {
        await withCliHome(async (home) => {
          const jobUrl = `${jenkinsUrl}/job/cli-slow/`;
          const before = await lastBuildNumber("cli-slow");
          try {
            const { exitCode, output } = await runInteractiveCliToExit(
              home,
              ["build", "--job-url", jobUrl, "--no-banner"],
              [
                // Run with default parameters is the third build mode.
                { text: "Build mode", input: `${down.repeat(2)}\r` },
                { text: "Watch build status until completion?", input: "\r" },
                // The watch shows RUNNING only once it follows the build, so c
                // stops the build rather than a queue item that is leaving.
                { text: "| RUNNING |", partial: true, input: "c" },
                {
                  text: `Next action for ${jenkinsUrl}/job/cli-slow`,
                  input: esc,
                },
                { text: "Trigger another build?", input: esc },
              ],
            );
            expect(output).toContain("Cancellation requested for build: ");
            const job = await jenkinsJson<{
              lastBuild: { number: number; url: string };
            }>(`${jobUrl}api/json?tree=lastBuild[number,url]`);
            expect(job.lastBuild.number).toBeGreaterThan(before);
            expect(await finishedResult(job.lastBuild.url)).toBe("ABORTED");
            // A build the user cancelled is not a failure (TS #58).
            expect(exitCode, output).toBe(0);
          } finally {
            await stopBuildsAfter("cli-slow", before);
          }
        });
      },
      120_000,
    );

    test.skipIf(process.platform !== "linux")(
      "history's post-rebuild watch and c act on the rebuild's queue item, not the running build",
      async () => {
        await withCliHome(async (home) => {
          const job = "cli-queue-wait";
          const before = await lastBuildNumber(job);
          try {
            // Another user's build is running and the job does not run
            // builds concurrently, so the rebuild queues behind it.
            const trigger = await post(
              `/job/${job}/buildWithParameters?delay=0sec&SLEEP=120`,
            );
            expect(trigger.status).toBe(201);
            const queueUrl = trigger.headers.get("location")!;
            const runningUrl = await until(async () => {
              const item = await jenkinsJson<{ executable?: { url: string } }>(
                `${queueUrl}api/json`,
              );
              return item.executable?.url;
            });
            const running = await buildState(runningUrl);
            const { exitCode, output } = await runInteractiveCliToExit(
              home,
              ["history", "--job", job, "--no-banner"],
              [
                // The newest build, the running one, is first.
                { text: "Select a build or action", input: "\r" },
                // Rebuild selected build is the first action.
                { text: `Build #${running.number} for ${job}`, input: "\r" },
                // Watch is the third action.
                {
                  text: `Next action for ${job}`,
                  input: `${down.repeat(2)}\r`,
                },
                // Following the running build would show its number here.
                {
                  text: `${job}: Queued | Waiting for executor`,
                  partial: true,
                  input: "c",
                },
                { text: `Next action for ${job}`, input: esc },
                { text: "Select a build or action", input: esc },
              ],
            );
            // c cancelled the rebuild's queue item, not the running build.
            expect(output).toContain("Cancelled queue item: ");
            expect(output).not.toContain("Cancellation requested for build");
            expect((await buildState(runningUrl)).building).toBe(true);
            expect(await lastBuildNumber(job)).toBe(running.number);
            expect(exitCode, output).toBe(0);
          } finally {
            await stopBuildsAfter(job, before);
          }
        });
      },
      120_000,
    );

    test("Rerun same inputs keeps a password parameter out of the tip", async () => {
      await withCliHome(async (home) => {
        const secret = "pty-secret-value";
        const session = await observeInteractiveCli(
          home,
          ["build", "--job-url", `${jenkinsUrl}/job/cli-smoke/`, "--no-banner"],
          [
            { text: "Build parameters", input: "\r" },
            {
              text: "MESSAGE — Message written by the test build",
              input: "\r",
            },
            { text: "NOTES — Multiline notes", input: "\r" },
            { text: "ENABLED — Boolean normalization fixture", input: "\r" },
            { text: "MODE — Choice validation fixture", input: "\r" },
            { text: "SECRET — Sensitive fixture", input: `${secret}\r` },
            { text: "Start build with these parameters?", input: "\r" },
            { text: "Watch build status until completion?", input: "n" },
            // Rerun same inputs is the second action.
            {
              text: `Next action for ${jenkinsUrl}/job/cli-smoke`,
              input: `${down}\r`,
            },
            // macOS Expect reads the raw stream, where moving the cursor
            // redraws the menu title; sync on the rerun's own tip first.
            { text: "OK: TIP: Non-interactive equivalent:", input: "" },
            { text: `Next action for ${jenkinsUrl}/job/cli-smoke`, input: "" },
          ],
        );
        // The first tip and the rerun's both redact it.
        expect(
          session.output.split("--param 'SECRET=<redacted>'"),
        ).toHaveLength(3);
        expect(session.output).not.toContain(secret);
      });
    }, 120_000);

    test("Esc stops a status watch and leaves the build running", async () => {
      await withCliHome(async (home) => {
        const buildUrl = await startedBuild("cli-slow");
        try {
          // The stop message shares a terminal line with the spinner, so the
          // status menu that follows is the line to synchronize on.
          const session = await observeInteractiveCli(
            home,
            [
              "status",
              "--job-url",
              `${jenkinsUrl}/job/cli-slow/`,
              "--watch",
              "--no-banner",
            ],
            [
              { text: controlsHint, input: esc },
              { text: `Action for ${jenkinsUrl}/job/cli-slow`, input: "" },
            ],
          );
          expect(session.output).toContain("Wait stopped.");
          expect((await buildState(buildUrl)).building).toBe(true);
        } finally {
          await stopBuild(buildUrl);
        }
      });
    }, 120_000);

    test("c with the watched queue item gone leaves the job's running build alone", async () => {
      await withCliHome(async (home) => {
        const buildUrl = await startedBuild("cli-slow");
        try {
          // A queue item Jenkins never had: the wait keeps reporting it
          // queued, since the running build predates the wait.
          const session = await observeInteractiveCli(
            home,
            [
              "wait",
              "--job-url",
              `${jenkinsUrl}/job/cli-slow/`,
              "--queue-url",
              `${jenkinsUrl}/queue/item/987654321/`,
              "--no-banner",
            ],
            [
              { text: controlsHint, input: "c" },
              {
                text: "HINT: The watch continues. Press c again once the build has started.",
                input: "",
              },
            ],
          );
          expect(session.output).toContain("nothing was cancelled");
          expect((await buildState(buildUrl)).building).toBe(true);
        } finally {
          await stopBuild(buildUrl);
        }
      });
    }, 120_000);

    test("input abort asks first and submits only on yes", async () => {
      await withCliHome(async (home) => {
        const buildUrl = await startedBuild("cli-pipeline-input");
        const { number } = await buildState(buildUrl);
        const confirmation = `Abort input "ReleaseProd" on ${jenkinsUrl}/job/cli-pipeline-input #${number}?`;
        try {
          await until(async () =>
            (await pendingInputIds(buildUrl)).length > 0 ? true : undefined,
          );
          const args = [
            "input",
            "abort",
            "--job-url",
            `${jenkinsUrl}/job/cli-pipeline-input/`,
            "--no-banner",
          ];
          await observeInteractiveCli(home, args, [
            { text: confirmation, input: "n" },
            { text: "OK: Abort skipped.", input: "" },
          ]);
          expect(await pendingInputIds(buildUrl)).toEqual(["ReleaseProd"]);

          const accepted = await observeInteractiveCli(home, args, [
            { text: confirmation, input: "y" },
            { text: `OK: Build URL: ${buildUrl}`, input: "" },
          ]);
          expect(accepted.output).toContain('Aborted input "ReleaseProd"');
          expect(await finishedResult(buildUrl)).toBe("ABORTED");
        } finally {
          await stopBuild(buildUrl);
        }
      });
    }, 120_000);

    test("cancel picks a running build and stops it after asking", async () => {
      await withCliHome(async (home) => {
        const buildUrl = await startedBuild("cli-slow");
        const { number } = await buildState(buildUrl);
        try {
          await observeInteractiveCli(
            home,
            ["cancel", "--no-banner"],
            [
              { text: "Select a running build to cancel", input: "\r" },
              {
                text: `Cancel running build for cli-slow #${number}?`,
                input: "\r",
              },
              {
                text: `OK: Build for running build for cli-slow #${number} #${number}: ABORTED`,
                input: "",
              },
            ],
          );
          expect(await finishedResult(buildUrl)).toBe("ABORTED");
        } finally {
          await stopBuild(buildUrl);
        }
      });
    }, 120_000);
  },
);
