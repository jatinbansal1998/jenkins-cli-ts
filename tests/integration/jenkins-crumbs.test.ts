import { describe, expect, test } from "bun:test";
import {
  invokeCli,
  jenkinsUrl,
  parseJson,
  runCliExpectFailure,
  withCliHome,
} from "./jenkins/harness";

type Seen = { method: string; path: string; status: number };

/** Forwards every request to the controller and records what the CLI sent. */
function countingProxy(): { root: string; seen: Seen[]; stop: () => void } {
  const seen: Seen[] = [];
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      const incoming = new URL(request.url);
      const target = new URL(jenkinsUrl!);
      target.pathname = incoming.pathname;
      target.search = incoming.search;
      const headers = new Headers(request.headers);
      headers.delete("host");
      const response = await fetch(target, {
        method: request.method,
        headers,
        body:
          request.method === "GET" || request.method === "HEAD"
            ? undefined
            : await request.arrayBuffer(),
        redirect: "manual",
      });
      seen.push({
        method: request.method,
        path: incoming.pathname,
        status: response.status,
      });
      const responseHeaders = new Headers(response.headers);
      responseHeaders.delete("content-length");
      responseHeaders.delete("content-encoding");
      return new Response(await response.arrayBuffer(), {
        status: response.status,
        headers: responseHeaders,
      });
    },
  });
  return {
    root: `${server.url.origin}${new URL(jenkinsUrl!).pathname}`,
    seen,
    stop: () => void server.stop(true),
  };
}

const crumbFetches = (seen: Seen[]) =>
  seen.filter(
    (request) =>
      request.method === "GET" &&
      request.path.endsWith("/crumbIssuer/api/json"),
  );

describe.skipIf(!jenkinsUrl)("compiled CLI CSRF crumbs on real Jenkins", () => {
  test("fetches one crumb for every POST in a command", async () => {
    const proxy = countingProxy();
    try {
      await withCliHome(async (home) => {
        const item = `cli-crumb-copy-${Date.now()}`;
        // Jenkins holds a copied job until it is saved, so `create` posts
        // twice: createItem, then submitDescription to release it.
        const created = await invokeCli(
          home,
          ["create", item, "--copy-from", "cli-smoke", "--json"],
          { JENKINS_URL: proxy.root },
        );
        expect(created.exitCode, created.output).toBe(0);
        expect(parseJson(created)).toMatchObject({ ok: true });
        const posts = proxy.seen.filter((request) => request.method === "POST");
        expect(posts.map((request) => request.path.split("/").at(-1))).toEqual([
          "createItem",
          "submitDescription",
        ]);
        expect(crumbFetches(proxy.seen)).toHaveLength(1);
      });
    } finally {
      proxy.stop();
    }
  }, 60_000);

  test("refetches the crumb once when Jenkins rejects a POST with 403", async () => {
    const proxy = countingProxy();
    try {
      await withCliHome(async (home) => {
        // The reader may read the job but not build it, so Jenkins answers
        // every trigger with 403, as it does a stale crumb.
        const denied = await runCliExpectFailure(
          home,
          [
            "build",
            "--job-url",
            `${proxy.root}/job/cli-no-params/`,
            "--without-params",
          ],
          {
            JENKINS_URL: proxy.root,
            JENKINS_USER: process.env.JENKINS_INTEGRATION_READER_USER,
            JENKINS_API_TOKEN: process.env.JENKINS_INTEGRATION_READER_TOKEN,
          },
        );
        expect(denied.output).toContain(
          "Jenkins returned HTTP 403 while trying to trigger build",
        );
        const triggers = proxy.seen.filter(
          (request) =>
            request.method === "POST" && request.path.endsWith("/build"),
        );
        expect(triggers.map((request) => request.status)).toEqual([403, 403]);
        expect(crumbFetches(proxy.seen)).toHaveLength(2);
      });
    } finally {
      proxy.stop();
    }
  }, 60_000);
});
