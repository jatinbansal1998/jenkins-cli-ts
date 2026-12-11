/**
 * Jenkins REST calls the interactive suites use to set up and check state
 * without going through the CLI under test.
 */
import { expect } from "bun:test";
import { jenkinsUrl } from "./jenkins/harness";

const adminAuthorization = `Basic ${Buffer.from(
  `${process.env.JENKINS_INTEGRATION_USER}:${process.env.JENKINS_INTEGRATION_TOKEN}`,
).toString("base64")}`;

export async function jenkinsJson<T>(url: string): Promise<T> {
  const response = await fetch(url, {
    headers: { Authorization: adminAuthorization },
  });
  expect(response.status, url).toBe(200);
  return (await response.json()) as T;
}

export async function jenkinsText(url: string): Promise<string> {
  const response = await fetch(url, {
    headers: { Authorization: adminAuthorization },
  });
  expect(response.status, url).toBe(200);
  return await response.text();
}

/** Creates an item from its config.xml, at the top level or in `folder`. */
export async function createItem(
  name: string,
  configXml: string,
  folder?: string,
) {
  const parent = folder ? `/job/${encodeURIComponent(folder)}` : "";
  const response = await fetch(
    `${jenkinsUrl}${parent}/createItem?name=${encodeURIComponent(name)}`,
    {
      method: "POST",
      headers: {
        Authorization: adminAuthorization,
        "Content-Type": "application/xml",
      },
      body: configXml,
    },
  );
  await response.body?.cancel();
  expect(response.status, `create ${name}`).toBe(200);
}

export async function deleteItem(name: string) {
  const response = await post(`/job/${encodeURIComponent(name)}/doDelete`);
  expect(response.status, `delete ${name}`).toBe(302);
}

export async function post(path: string): Promise<Response> {
  return await postUrl(`${jenkinsUrl}${path}`);
}

export async function postUrl(url: string): Promise<Response> {
  const response = await fetch(url, {
    method: "POST",
    headers: { Authorization: adminAuthorization },
    redirect: "manual",
  });
  await response.body?.cancel();
  return response;
}

/** Polls Jenkins until `read` returns a value; Jenkins state is the signal. */
export async function until<T>(read: () => Promise<T | undefined>): Promise<T> {
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    const value = await read();
    if (value !== undefined) return value;
    await Bun.sleep(250);
  }
  throw new Error("Jenkins did not reach the expected state within 60s.");
}

/**
 * Triggers `job` and waits until its build runs; returns the build URL. A
 * parameterized job needs `buildWithParameters` to start with its defaults.
 */
export async function startedBuild(
  job: string,
  endpoint: "build" | "buildWithParameters" = "build",
): Promise<string> {
  const trigger = await post(`/job/${job}/${endpoint}?delay=0sec`);
  expect(trigger.status).toBe(201);
  const queueUrl = trigger.headers.get("location")!;
  return await until(async () => {
    const item = await jenkinsJson<{ executable?: { url: string } }>(
      `${queueUrl}api/json`,
    );
    return item.executable?.url;
  });
}

export async function buildState(
  buildUrl: string,
): Promise<{ number: number; building: boolean; result: string | null }> {
  return await jenkinsJson(`${buildUrl}api/json?tree=number,building,result`);
}

/** Waits for the build to finish; returns its result. */
export async function finishedResult(buildUrl: string): Promise<string | null> {
  return await until(async () => {
    const state = await buildState(buildUrl);
    return state.building ? undefined : state.result;
  });
}
