import { GITHUB_REPO_URL } from "./github-constants";

function buildGitHubUserAgent(version: string): string {
  const normalizedVersion = version.trim() || "unknown";
  return `jenkins-cli/${normalizedVersion} (+${GITHUB_REPO_URL}; platform=${process.platform}; arch=${process.arch})`;
}

export function createGitHubHeaders(options: {
  version: string;
  headers?: Record<string, string>;
}): Headers {
  const headers = new Headers(options.headers);
  headers.set("User-Agent", buildGitHubUserAgent(options.version));
  return headers;
}
