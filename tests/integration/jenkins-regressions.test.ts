/**
 * Past TypeScript fixes that no golden scenario covers, pinned so the Rust
 * port cannot lose them. Builds are triggered over the REST API, so each
 * scenario reads only state it created itself.
 */
import { describe, expect, test } from "bun:test";
import { invokeCli, jenkinsUrl, withCliHome } from "./jenkins/harness";

const adminAuthorization = `Basic ${Buffer.from(
  `${process.env.JENKINS_INTEGRATION_USER}:${process.env.JENKINS_INTEGRATION_TOKEN}`,
).toString("base64")}`;

async function post(path: string): Promise<Response> {
  const response = await fetch(`${jenkinsUrl}${path}`, {
    method: "POST",
    headers: { Authorization: adminAuthorization },
    redirect: "manual",
  });
  await response.body?.cancel();
  return response;
}

async function get(path: string): Promise<Response> {
  const response = await fetch(`${jenkinsUrl}${path}`, {
    headers: { Authorization: adminAuthorization },
  });
  await response.body?.cancel();
  return response;
}

describe.skipIf(!jenkinsUrl)("past fixes on real Jenkins", () => {
  // TS 1.1.0-rc.3: logs used to wait forever for the build of a queue item
  // that was cancelled and so will never start one.
  test("logs --queue-url on a cancelled queue item exits NO_ACTIVE_BUILD", async () => {
    // Its label matches no agent, so the build can never start.
    const trigger = await post("/job/cli-always-queued/build");
    expect(trigger.status).toBe(201);
    const id = trigger.headers.get("location")!.match(/item\/(\d+)/)![1]!;
    const queueUrl = `${jenkinsUrl}/queue/item/${id}/`;
    expect((await post(`/queue/cancelItem?id=${id}`)).status).toBe(204);
    await withCliHome(async (home) => {
      const logs = await invokeCli(home, [
        "logs",
        "--queue-url",
        queueUrl,
        "--non-interactive",
      ]);
      expect(logs.exitCode, logs.output).toBe(4);
      expect(logs.stderr).toContain(
        `ERROR: Queue item ${queueUrl} was cancelled before its build started.`,
      );
    });
  }, 60_000);

  // Both read a queue item without its job. Once Jenkins forgets the item,
  // 5 minutes after it leaves the queue, nothing names its build, and both
  // used to wait for it forever. An id no queue item ever had reads the same.
  test("logs and wait on a queue item Jenkins does not know exit QUEUE_ITEM_NOT_FOUND", async () => {
    const queueUrl = `${jenkinsUrl}/queue/item/2147483647/`;
    await withCliHome(async (home) => {
      for (const command of ["logs", "wait"]) {
        const result = await invokeCli(home, [
          command,
          "--queue-url",
          queueUrl,
          "--non-interactive",
        ]);
        expect(result.exitCode, result.output).toBe(4);
        expect(result.stderr).toContain(
          `ERROR: Queue item ${queueUrl} is not in the queue: its build already started, or it never existed.`,
        );
      }
    });
  }, 60_000);

  // decodeURIComponent throws on "%+A", so 1.x refused this source. The
  // port's hex parser took it as a newline and sent the createItem POST.
  test("create --copy-from refuses a source URL with a malformed escape", async () => {
    const suffix = Date.now().toString(36);
    const refused = `cli-bad-escape-copy-${suffix}`;
    const copied = `cli-good-escape-copy-${suffix}`;
    await withCliHome(async (home) => {
      try {
        const bad = await invokeCli(home, [
          "create",
          refused,
          "--copy-from",
          `${jenkinsUrl}/job/cli-exact%+A/`,
          "--json",
        ]);
        expect(JSON.parse(bad.stdout).error.code, bad.output).toBe(
          "JOB_NOT_FOUND",
        );
        expect((await get(`/job/${refused}/api/json`)).status).toBe(404);

        const good = await invokeCli(home, [
          "create",
          copied,
          "--copy-from",
          `${jenkinsUrl}/job/cli-%65xact/`,
          "--json",
        ]);
        expect(good.exitCode, good.output).toBe(0);
        expect(JSON.parse(good.stdout).data.copiedFrom).toBe("cli-exact");
        expect((await get(`/job/${copied}/api/json`)).status).toBe(200);
      } finally {
        for (const name of [refused, copied]) {
          await post(`/job/${name}/doDelete`);
        }
      }
    });
  }, 60_000);
});
