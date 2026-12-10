/**
 * The Rust fake-Jenkins tests replay these responses. They are recorded from
 * the disposable controller, never hand-written: with
 * JENKINS_RECORD_FIXTURES=1 this suite rewrites the files, and otherwise it
 * fails when the controller's response no longer has the recorded shape.
 *
 * Record with:
 *   JENKINS_RECORD_FIXTURES=1 bun run test:integration:jenkins --shard 1
 *
 * Scrubbing, the only change made to a recording: absolute URLs of the
 * controller (origin plus context path) become RECORDED_ROOT, only the
 * headers in KEPT_HEADERS are stored, and a recording that contains an API
 * token fails instead of being stored. No recorded exchange carries a crumb.
 */
import { describe, expect, test } from "bun:test";
import { join } from "node:path";
import { jenkinsUrl } from "./jenkins/harness";

const FIXTURE_DIR = join(
  import.meta.dir,
  "..",
  "..",
  "rust",
  "tests",
  "fixtures",
  "jenkins-recorded",
);
const RECORDED_ROOT = "http://jenkins.invalid";
const KEPT_HEADERS = ["content-type", "location", "x-error"];
const recording = process.env.JENKINS_RECORD_FIXTURES === "1";

type Recording = {
  recordedOn: string;
  source: {
    controller: string;
    jenkinsVersion: string;
    request: { method: string; path: string };
  };
  scrubbing: string;
  response: { status: number; headers: Record<string, string>; body: string };
};

const adminAuthorization = `Basic ${Buffer.from(
  `${process.env.JENKINS_INTEGRATION_USER}:${process.env.JENKINS_INTEGRATION_TOKEN}`,
).toString("base64")}`;

function scrub(text: string): string {
  for (const token of [
    process.env.JENKINS_INTEGRATION_TOKEN,
    process.env.JENKINS_INTEGRATION_READER_TOKEN,
  ]) {
    if (token && text.includes(token)) {
      throw new Error("A recording contains an API token.");
    }
  }
  return text.replaceAll(jenkinsUrl!, RECORDED_ROOT);
}

/** Not every response names the version, so ask the root for it. */
async function jenkinsVersion(): Promise<string> {
  const response = await fetch(`${jenkinsUrl}/api/json`, {
    headers: { Authorization: adminAuthorization },
  });
  await response.body?.cancel();
  const version = response.headers.get("x-jenkins");
  if (!version) throw new Error("Jenkins did not send X-Jenkins.");
  return version;
}

/** Sends one request to the controller and returns it scrubbed. */
async function capture(method: string, path: string): Promise<Recording> {
  const response = await fetch(`${jenkinsUrl}${path}`, {
    method,
    headers: { Authorization: adminAuthorization },
    redirect: "manual",
  });
  const headers: Record<string, string> = {};
  for (const name of KEPT_HEADERS) {
    const value = response.headers.get(name);
    if (value !== null) headers[name] = scrub(value);
  }
  return {
    recordedOn: new Date().toISOString().slice(0, 10),
    source: {
      controller:
        "jenkins/jenkins:lts-jdk21 started by scripts/test-jenkins-integration.ts",
      jenkinsVersion: await jenkinsVersion(),
      request: { method, path },
    },
    scrubbing:
      "Recorded by tests/integration/jenkins-recordings.test.ts; see its header comment.",
    response: {
      status: response.status,
      headers,
      body: scrub(await response.text()),
    },
  };
}

/** Keys and value types, recursively; values themselves vary per run. */
function shape(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(shape);
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value)
        .toSorted(([a], [b]) => a.localeCompare(b))
        .map(([key, item]) => [key, shape(item)]),
    );
  }
  return value === null ? "null" : typeof value;
}

function bodyShape(body: string): unknown {
  return body.trim() === "" ? "" : shape(JSON.parse(body));
}

/** Writes the recording, or checks the committed one still matches. */
async function recordOrVerify(name: string, live: Recording): Promise<void> {
  const file = Bun.file(join(FIXTURE_DIR, `${name}.json`));
  if (recording) {
    await Bun.write(file, `${JSON.stringify(live, null, 2)}\n`);
    return;
  }
  const committed = (await file.json()) as Recording;
  expect(committed.response.status).toBe(live.response.status);
  expect(Object.keys(committed.response.headers).toSorted()).toEqual(
    Object.keys(live.response.headers).toSorted(),
  );
  expect(committed.response.headers["content-type"]).toBe(
    live.response.headers["content-type"],
  );
  expect(bodyShape(committed.response.body)).toEqual(
    bodyShape(live.response.body),
  );
}

async function json<T>(url: string): Promise<T> {
  const response = await fetch(url, {
    headers: { Authorization: adminAuthorization },
  });
  expect(response.status, url).toBe(200);
  return (await response.json()) as T;
}

/** Polls Jenkins until `read` returns a value; Jenkins state is the signal. */
async function until<T>(read: () => Promise<T | undefined>): Promise<T> {
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    const value = await read();
    if (value !== undefined) return value;
    await Bun.sleep(250);
  }
  throw new Error("Jenkins did not reach the expected state within 60s.");
}

describe.skipIf(!jenkinsUrl)("recorded Jenkins responses", () => {
  test("a finished build's artifact listing", async () => {
    const trigger = await fetch(
      `${jenkinsUrl}/job/cli-smoke/buildWithParameters`,
      {
        method: "POST",
        headers: { Authorization: adminAuthorization },
        redirect: "manual",
      },
    );
    expect(trigger.status).toBe(201);
    const queueUrl = trigger.headers.get("location")!;
    const buildUrl = await until(async () => {
      const item = await json<{ executable?: { url: string } }>(
        `${queueUrl}api/json`,
      );
      return item.executable?.url;
    });
    await until(async () => {
      const build = await json<{ building: boolean }>(
        `${buildUrl}api/json?tree=building`,
      );
      return build.building ? undefined : true;
    });
    const path = `${new URL(buildUrl).pathname.slice(new URL(jenkinsUrl!).pathname.length)}api/json?tree=artifacts[fileName,relativePath],number`;
    await recordOrVerify("build-artifacts", await capture("GET", path));
  }, 90_000);

  test("a redirect answering a POST", async () => {
    // A throwaway copy, so saving it cannot disturb a fixture job.
    const created = await fetch(
      `${jenkinsUrl}/createItem?name=cli-recording-copy&mode=copy&from=cli-smoke`,
      {
        method: "POST",
        headers: { Authorization: adminAuthorization },
        redirect: "manual",
      },
    );
    expect(created.status).toBe(302);
    await recordOrVerify(
      "post-redirect",
      await capture("POST", "/job/cli-recording-copy/submitDescription"),
    );
  });
});
