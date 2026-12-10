#!/usr/bin/env bun

/**
 * Records the GitHub API responses tests/update_github.rs replays into
 * tests/fixtures/github-recorded/. Never hand-edit those files; rerun this.
 *
 * Usage:
 *   bun scripts/record-github-fixtures.ts
 *
 * Unauthenticated GETs only, the same endpoints and Accept headers the
 * updater uses (src/update/github.rs), about 8 requests of GitHub's 60 per
 * hour. It sends no token and no header but a generic User-Agent.
 *
 * Scrubbing, the only change made to a recording: only the headers in
 * KEPT_HEADERS are stored; a redirect's Location loses its query (a
 * short-lived download signature); release JSON loses `author`, each
 * asset's `uploader` and the release notes `body`, which the updater never
 * reads and which made the release list half a megabyte. A recording that
 * still looks like it carries a credential fails instead of being stored.
 */

import { join } from "node:path";

const API = "https://api.github.com";
const REPO = "/repositories/1146710815";
const FIXTURE_DIR = join(
  import.meta.dir,
  "..",
  "tests",
  "fixtures",
  "github-recorded",
);
const KEPT_HEADERS = ["content-type", "location"];
const HEADERS = { "User-Agent": "jenkins-cli-fixture-recorder" };
const JSON_ACCEPT = "application/vnd.github+json";
const CREDENTIAL = /gh[pousr]_[A-Za-z0-9]{20,}|github_pat_|[?&](sig|jwt)=/;
// A tag no release will ever have, for GitHub's own error response.
const MISSING_TAG = "v0.0.0-recording-missing";

type Release = {
  tag_name: string;
  author?: unknown;
  body?: unknown;
  assets: { id: number; name: string; uploader?: unknown }[];
};

type Recording = {
  recordedOn: string;
  source: { request: { method: "GET"; url: string; accept: string } };
  scrubbing: string;
  response: { status: number; headers: Record<string, string>; body: string };
};

function scrubRelease(release: Release): Release {
  const { author: _author, body: _body, ...kept } = release;
  return {
    ...kept,
    assets: release.assets.map(({ uploader: _uploader, ...asset }) => asset),
  };
}

/** Release JSON without the fields the scrubbing note names. */
function scrubBody(body: string, contentType: string): string {
  if (!contentType.includes("json")) return body;
  const parsed = JSON.parse(body) as unknown;
  if (Array.isArray(parsed)) {
    return JSON.stringify((parsed as Release[]).map(scrubRelease));
  }
  if (parsed !== null && typeof parsed === "object" && "assets" in parsed) {
    return JSON.stringify(scrubRelease(parsed as Release));
  }
  return body;
}

/**
 * One request, recorded under `recordedUrl` (`url` without a signature).
 * Throws unless GitHub answered `expected`, so a transient error page is
 * never recorded. Also returns the Location as sent, which a redirect's
 * recording drops.
 */
async function capture(
  url: string,
  accept: string,
  expected: number,
  recordedUrl = url,
): Promise<{ recording: Recording; location: string | null }> {
  const response = await fetch(url, {
    headers: { ...HEADERS, Accept: accept },
    redirect: "manual",
  });
  if (response.status !== expected) {
    await response.body?.cancel();
    throw new Error(
      `${recordedUrl} answered HTTP ${response.status}, expected ${expected}; nothing was written.`,
    );
  }
  const headers: Record<string, string> = {};
  for (const name of KEPT_HEADERS) {
    const value = response.headers.get(name);
    if (value !== null) {
      headers[name] = name === "location" ? value.split("?")[0]! : value;
    }
  }
  const body = scrubBody(await response.text(), headers["content-type"] ?? "");
  const recording: Recording = {
    recordedOn: new Date().toISOString().slice(0, 10),
    source: { request: { method: "GET", url: recordedUrl, accept } },
    scrubbing:
      "Recorded by scripts/record-github-fixtures.ts; see its header comment.",
    response: { status: response.status, headers, body },
  };
  return { recording, location: response.headers.get("location") };
}

// Every recording is captured before any is written, so a failed request
// leaves the committed set whole rather than half rewritten.
const recordings = new Map<string, Recording>();

async function record(
  name: string,
  url: string,
  { accept = JSON_ACCEPT, expected = 200 } = {},
) {
  const { recording, location } = await capture(url, accept, expected);
  recordings.set(name, recording);
  return { recording, location };
}

const { recording: latest } = await record(
  "release-latest",
  `${API}${REPO}/releases/latest`,
);
const release = JSON.parse(latest.response.body) as Release;
await record("releases", `${API}${REPO}/releases?per_page=20`);
await record(
  "release-by-tag",
  `${API}${REPO}/releases/tags/${release.tag_name}`,
);
await record("release-missing", `${API}${REPO}/releases/tags/${MISSING_TAG}`, {
  expected: 404,
});
await record(
  "version-policy",
  `${API}${REPO}/contents/version-policy.json?ref=main`,
  { accept: "application/vnd.github.raw+json" },
);

// The checksums asset: GitHub's redirect to its file storage, then the file
// the redirect leads to, fetched with the signed Location as sent.
const checksums = release.assets.find(
  (asset) => asset.name === "checksums.txt",
);
if (!checksums) throw new Error(`${release.tag_name} has no checksums.txt.`);
const { location } = await record(
  "checksums-redirect",
  `${API}${REPO}/releases/assets/${checksums.id}`,
  { accept: "application/octet-stream", expected: 302 },
);
if (!location) throw new Error("The asset redirect has no Location.");
const { recording: file } = await capture(
  location,
  "application/octet-stream",
  200,
  location.split("?")[0],
);
recordings.set("checksums-file", file);

const files = [...recordings].map(([name, recording]) => {
  const text = `${JSON.stringify(recording, null, 2)}\n`;
  if (CREDENTIAL.test(text)) {
    throw new Error(`${name}: the recording looks like it holds a credential.`);
  }
  return { name, text, status: recording.response.status };
});
for (const { name, text, status } of files) {
  await Bun.write(join(FIXTURE_DIR, `${name}.json`), text);
  console.log(`${name}.json: HTTP ${status}`);
}
