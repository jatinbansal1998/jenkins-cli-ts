/**
 * The fake-Jenkins tests in tests/*.rs replay these responses. They are recorded from
 * the disposable controller, never hand-written: with
 * JENKINS_RECORD_FIXTURES=1 this suite rewrites the files, and otherwise it
 * fails when the controller's response no longer has the recorded shape.
 *
 * Record with:
 *   JENKINS_RECORD_FIXTURES=1 bun run test:integration:jenkins --shard 1
 *
 * Scrubbing, the only change made to a recording: absolute URLs of the
 * controller (origin plus context path) become RECORDED_ROOT, only the
 * headers in KEPT_HEADERS are stored, the CSRF crumb Jenkins embeds in its
 * HTML pages becomes SCRUBBED, and a recording that contains an API token
 * fails instead of being stored.
 */
import { describe, expect, test } from "bun:test";
import { join } from "node:path";
import { jenkinsUrl } from "./jenkins/harness";

const FIXTURE_DIR = join(import.meta.dir, "..", "fixtures", "jenkins-recorded");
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
  return text
    .replaceAll(jenkinsUrl!, RECORDED_ROOT)
    .replaceAll(/data-crumb-value="[^"]*"/g, 'data-crumb-value="SCRUBBED"');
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
async function capture(
  method: string,
  path: string,
  form?: string,
): Promise<Recording> {
  const response = await fetch(`${jenkinsUrl}${path}`, {
    method,
    headers: {
      Authorization: adminAuthorization,
      ...(form ? { "Content-Type": "application/x-www-form-urlencoded" } : {}),
    },
    body: form,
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

/** Only a JSON body has a shape; the CLI reads any other only as not JSON. */
function bodyShape(body: string, contentType = ""): unknown {
  if (!contentType.includes("json")) return contentType;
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
  expect(
    bodyShape(
      committed.response.body,
      committed.response.headers["content-type"],
    ),
  ).toEqual(
    bodyShape(live.response.body, live.response.headers["content-type"]),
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

async function post(path: string, body?: string, type?: string) {
  const response = await fetch(`${jenkinsUrl}${path}`, {
    method: "POST",
    headers: {
      Authorization: adminAuthorization,
      ...(type ? { "Content-Type": type } : {}),
    },
    body,
    redirect: "manual",
  });
  await response.body?.cancel();
  return response;
}

/** Triggers a build with `triggerPath` and returns its URL once it starts. */
async function startBuild(triggerPath: string): Promise<string> {
  const trigger = await post(triggerPath);
  expect(trigger.status).toBe(201);
  const queueUrl = trigger.headers.get("location")!;
  return await until(async () => {
    const item = await json<{ executable?: { url: string } }>(
      `${queueUrl}api/json`,
    );
    return item.executable?.url;
  });
}

/** The path of the queue item a trigger created, such as `/queue/item/7/`. */
function queueItemPath(trigger: Response): string {
  const location = trigger.headers.get("location")!;
  expect(location.startsWith(jenkinsUrl!)).toBe(true);
  return location.slice(jenkinsUrl!.length);
}

async function finished(buildUrl: string): Promise<void> {
  await until(async () => {
    const build = await json<{ building: boolean }>(
      `${buildUrl}api/json?tree=building`,
    );
    return build.building ? undefined : true;
  });
}

describe.skipIf(!jenkinsUrl)("recorded Jenkins responses", () => {
  test("a finished build's artifact listing", async () => {
    const buildUrl = await startBuild("/job/cli-smoke/buildWithParameters");
    await finished(buildUrl);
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

  test("a POST to an action the controller lacks", async () => {
    // What lint meets on a controller without the Declarative Pipeline
    // plugin: Jenkins' 404 for an unknown root action, at the validator's
    // own action name with one letter changed (validate_jenkinsfile in
    // src/jenkins/client.rs).
    await recordOrVerify(
      "post-missing-action",
      await capture(
        "POST",
        "/pipeline-model-convertor/validateJenkinsfile",
        `jenkinsfile=${encodeURIComponent("pipeline { agent any }")}`,
      ),
    );
  });

  test("a queued replay, then the build it became", async () => {
    // Pipeline jobs run on the controller's flyweight executor, so a replay
    // stays queued only behind a running build of a job that disallows
    // concurrent builds: build 2 holds at an input step while build 1 is
    // replayed.
    const job = "cli-recording-replay-queue";
    const jobPath = `/job/${job}/`;
    const config = `<?xml version='1.1' encoding='UTF-8'?>
<flow-definition>
  <properties>
    <org.jenkinsci.plugins.workflow.job.properties.DisableConcurrentBuildsJobProperty/>
    <hudson.model.ParametersDefinitionProperty>
      <parameterDefinitions>
        <hudson.model.BooleanParameterDefinition>
          <name>HOLD</name>
          <defaultValue>false</defaultValue>
        </hudson.model.BooleanParameterDefinition>
      </parameterDefinitions>
    </hudson.model.ParametersDefinitionProperty>
  </properties>
  <definition class="org.jenkinsci.plugins.workflow.cps.CpsFlowDefinition">
    <script>if (params.HOLD) { input message: 'hold', id: 'Hold' }</script>
    <sandbox>true</sandbox>
  </definition>
</flow-definition>`;
    expect(
      (await post(`/createItem?name=${job}`, config, "application/xml")).status,
    ).toBe(200);
    const runBuild = (hold: boolean) =>
      startBuild(`${jobPath}buildWithParameters?HOLD=${hold}`);
    const source = await runBuild(false);
    await finished(source);
    const holding = await runBuild(true);
    await until(async () => {
      const inputs = await json<unknown[]>(
        `${holding}wfapi/pendingInputActions`,
      );
      return inputs.length > 0 ? true : undefined;
    });
    // The redirect is what tells the CLI the replay was accepted
    // (replay_build in src/jenkins/client.rs).
    const replay = await capture(
      "POST",
      `${jobPath}1/replay/run`,
      `json=${encodeURIComponent(JSON.stringify({ mainScript: "if (params.HOLD) { input message: 'hold', id: 'Hold' }" }))}`,
    );
    expect(replay.response.status).toBe(302);
    await recordOrVerify("replay-run", replay);
    // The fields the CLI asks for when it looks for the build a replay
    // started (find_replayed_build in src/jenkins/client.rs).
    const causes = "actions[causes[_class,shortDescription,userId]]";
    const queuePath = `/queue/api/json?tree=items[id,task[url],${causes}]`;
    const queueId = await until(async () => {
      const queue = await json<{ items: { id: number }[] }>(
        `${jenkinsUrl}${queuePath}`,
      );
      return queue.items.length === 1 ? queue.items[0]!.id : undefined;
    });
    await recordOrVerify("replay-queued", await capture("GET", queuePath));

    // Releasing build 2 lets the queued replay run as build 3.
    expect((await post(`${jobPath}2/stop`)).status).toBe(302);
    const replayed = await until(async () => {
      const item = await json<{ executable?: { url: string } }>(
        `${jenkinsUrl}/queue/item/${queueId}/api/json`,
      );
      return item.executable?.url;
    });
    await finished(replayed);
    await recordOrVerify(
      "replay-builds",
      await capture(
        "GET",
        `${jobPath}api/json?tree=builds[number,${causes}]{0,20}`,
      ),
    );
    expect((await post(`${jobPath}doDelete`)).status).toBe(302);
  }, 120_000);

  test("a queue item Jenkins does not know", async () => {
    // The CLI's queue item lookup (get_queue_item in
    // src/jenkins/client.rs), for an id no queue item ever had.
    await recordOrVerify(
      "queue-item-missing",
      await capture(
        "GET",
        "/queue/item/2147483647/api/json?tree=id,cancelled,task[url],executable[number]",
      ),
    );
  });

  test("a queue item waiting, once cancelled, and once its build started", async () => {
    // The CLI's queue item lookup again, as a build follower reads it while
    // a queued build waits, after it is cancelled, and once it starts.
    const tree = "api/json?tree=id,cancelled,task[url],executable[number]";
    // Its label matches no agent, so the build never starts.
    const held = await post("/job/cli-always-queued/build?delay=0sec");
    expect(held.status).toBe(201);
    const heldPath = queueItemPath(held);
    await recordOrVerify(
      "queue-item-waiting",
      await capture("GET", `${heldPath}${tree}`),
    );
    const id = heldPath.match(/item\/(\d+)/)![1]!;
    expect((await post(`/queue/cancelItem?id=${id}`)).status).toBe(204);
    await recordOrVerify(
      "queue-item-cancelled",
      await capture("GET", `${heldPath}${tree}`),
    );

    const started = await post("/job/cli-smoke/buildWithParameters");
    expect(started.status).toBe(201);
    const startedPath = queueItemPath(started);
    const buildUrl = await until(async () => {
      const item = await json<{ executable?: { url: string } }>(
        `${jenkinsUrl}${startedPath}api/json`,
      );
      return item.executable?.url;
    });
    await recordOrVerify(
      "queue-item-started",
      await capture("GET", `${startedPath}${tree}`),
    );
    await finished(buildUrl);
  }, 90_000);

  test("a job's whole build history", async () => {
    // A controller or proxy that ignores the {start,end} range of a history
    // request answers with every build, so this asks for no range. The
    // fields are the CLI's (build_history_fields in
    // src/jenkins/client.rs).
    const job = "cli-recording-history";
    expect(
      (
        await post(
          `/createItem?name=${job}`,
          "<project><builders/></project>",
          "application/xml",
        )
      ).status,
    ).toBe(200);
    // One at a time: Jenkins merges a trigger into an identical queued one.
    for (let run = 0; run < 4; run += 1) {
      await finished(await startBuild(`/job/${job}/build?delay=0sec`));
    }
    const fields =
      "number,result,building,timestamp,duration,estimatedDuration,actions[parameters[name,value],_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[shortDescription,userId,userName]]";
    await recordOrVerify(
      "history-whole",
      await capture(
        "GET",
        `/job/${job}/api/json?tree=builds[${fields}],lastBuild[number]`,
      ),
    );
    expect((await post(`/job/${job}/doDelete`)).status).toBe(302);
  }, 120_000);

  test("a job's finished last build, as its status reads it", async () => {
    // A parameterised job, so a rerun would have recorded values to reuse.
    // The tree is the CLI's job status request (get_job_status in
    // src/jenkins/client.rs).
    const job = "cli-recording-last-build";
    const config = `<project>
  <properties>
    <hudson.model.ParametersDefinitionProperty>
      <parameterDefinitions>
        <hudson.model.StringParameterDefinition>
          <name>BRANCH</name>
          <defaultValue>main</defaultValue>
        </hudson.model.StringParameterDefinition>
      </parameterDefinitions>
    </hudson.model.ParametersDefinitionProperty>
  </properties>
  <builders/>
</project>`;
    expect(
      (await post(`/createItem?name=${job}`, config, "application/xml")).status,
    ).toBe(200);
    await finished(
      await startBuild(`/job/${job}/buildWithParameters?BRANCH=release`),
    );
    await recordOrVerify(
      "job-last-build",
      await capture(
        "GET",
        `/job/${job}/api/json?tree=disabled,lastBuild[number,result,building,timestamp,duration,estimatedDuration]`,
      ),
    );
    expect((await post(`/job/${job}/doDelete`)).status).toBe(302);
  }, 90_000);

  test("what wait --job-url reads: last build, an empty queue, the build", async () => {
    // The trees are the CLI's: get_last_build, list_queue_items and the
    // first get_build_status of a build (build_details_fields) in
    // src/jenkins/client.rs.
    const job = "cli-recording-wait";
    expect(
      (
        await post(
          `/createItem?name=${job}`,
          "<project><builders/></project>",
          "application/xml",
        )
      ).status,
    ).toBe(200);
    const buildUrl = await startBuild(`/job/${job}/build?delay=0sec`);
    await finished(buildUrl);
    await recordOrVerify(
      "wait-last-build",
      await capture(
        "GET",
        `/job/${job}/api/json?tree=lastBuild[number,building,result]`,
      ),
    );
    const queuePath =
      "/queue/api/json?tree=items[id,url,why,inQueueSince,blocked,buildable,stuck,cancelled,task[name,url]]";
    await until(async () => {
      const queue = await json<{ items: unknown[] }>(
        `${jenkinsUrl}${queuePath}`,
      );
      return queue.items.length === 0 ? true : undefined;
    });
    await recordOrVerify("queue-empty", await capture("GET", queuePath));
    const fields =
      "number,result,building,timestamp,duration,estimatedDuration,actions[parameters[_class,name,value],_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[shortDescription,userId,userName]],queueId";
    await recordOrVerify(
      "build-status",
      await capture("GET", `/job/${job}/1/api/json?tree=${fields}`),
    );
    expect((await post(`/job/${job}/doDelete`)).status).toBe(302);
  }, 90_000);
});
