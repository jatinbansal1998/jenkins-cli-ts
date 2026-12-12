import { describe, expect, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import {
  integrationEnabled,
  invokeCli,
  jenkinsUrl,
  parseJson,
  runCli,
  withCliHome,
} from "./jenkins/harness";
import { keychainAccount } from "./jenkins/keychain-account";

const token = process.env.JENKINS_INTEGRATION_TOKEN ?? "";
const user = process.env.JENKINS_INTEGRATION_USER ?? "";
// The CLI under test reads only the saved profile, never these.
const withoutCredentialEnv = {
  JENKINS_URL: undefined,
  JENKINS_USER: undefined,
  JENKINS_API_TOKEN: undefined,
  JENKINS_CLI_KEYRING_BACKEND: undefined,
};

async function jenkinsGet(path: string): Promise<Response> {
  const response = await fetch(`${jenkinsUrl}${path}`, {
    headers: {
      Authorization: `Basic ${Buffer.from(`${user}:${token}`).toString("base64")}`,
    },
    signal: AbortSignal.timeout(20_000),
  });
  expect(response.status, path).toBe(200);
  return response;
}

/** What Credential Manager holds under `target`, read without the CLI. */
function credentialState(target: string): "match" | "different" | "absent" {
  const result = Bun.spawnSync({
    cmd: [
      "pwsh",
      "-NoProfile",
      "-NonInteractive",
      "-File",
      resolve("tests/integration/jenkins/windows-credential.ps1"),
      "-Target",
      target,
    ],
    env: { ...process.env, JENKINS_CLI_EXPECTED_SECRET: token },
    stdout: "pipe",
    stderr: "pipe",
  });
  const output = new TextDecoder().decode(result.stdout).trim();
  if (
    result.exitCode !== 0 ||
    !["match", "different", "absent"].includes(output)
  ) {
    throw new Error(
      `Reading Credential Manager failed: ${new TextDecoder().decode(result.stderr)}`,
    );
  }
  return output as "match" | "different" | "absent";
}

describe.skipIf(!integrationEnabled || process.platform !== "win32")(
  "Windows CLI against Credential Manager and real Jenkins",
  () => {
    test("reports the version Cargo.toml names and the Windows target", async () => {
      const cargo = Bun.TOML.parse(
        readFileSync(resolve("Cargo.toml"), "utf8"),
      ) as { package: { version: string } };
      const target = process.arch === "arm64" ? "windows-arm64" : "windows-x64";
      await withCliHome(async (home) => {
        const version = await runCli(home, ["--version"]);
        expect(version.stdout.trim()).toBe(
          `${cargo.package.version} (${target})`,
        );
        await runCli(home, ["--help"]);
      });
    });

    test("keeps the token in Credential Manager through login, a watched build and logout", async () => {
      expect(token).not.toBe("");
      await withCliHome(async (home) => {
        const profile = "windows";
        const configDir = join(home, ".config", "jenkins-cli");
        // Windows resolves the config dir through the shell API, which
        // ignores the APPDATA override, so point the CLI at it directly.
        const env = {
          ...withoutCredentialEnv,
          JENKINS_CLI_CONFIG_DIR: configDir,
        };
        const configPath = join(configDir, "jenkins-cli-config.json");
        const account = keychainAccount(profile, jenkinsUrl ?? "");
        // 1.x (cross-keychain) wrote the first target; keyring-rs, behind the
        // Rust CLI, defaults to the second.
        const targets = [`jenkins-cli:${account}`, `${account}.jenkins-cli`];
        try {
          await runCli(
            home,
            [
              "auth",
              "login",
              "--profile",
              profile,
              "--url",
              jenkinsUrl ?? "",
              "--user",
              user,
              "--token",
              token,
            ],
            env,
          );
          const configText = readFileSync(configPath, "utf8");
          expect(configText).not.toContain(token);
          const config = JSON.parse(configText) as {
            profiles: Record<string, Record<string, unknown>>;
          };
          expect(config.profiles[profile]).toMatchObject({
            jenkinsApiToken: "@keychain",
            tokenStorage: "keychain",
          });
          expect(targets.map(credentialState)).toContain("match");

          await runCli(home, ["auth", "current", "--profile", profile], env);
          const status = await runCli(
            home,
            ["auth", "status", "--profile", profile],
            env,
          );
          expect(status.output).toContain("Authenticated:    Yes");
          await runCli(
            home,
            ["list", "--refresh", "--json", "--profile", profile],
            env,
          );

          const marker = `windows-${crypto.randomUUID()}`;
          const jobUrl = `${jenkinsUrl}/job/cli-structured/`;
          const job = (await (
            await jenkinsGet("/job/cli-structured/api/json")
          ).json()) as { nextBuildNumber: number };
          await runCli(
            home,
            [
              "build",
              "--job-url",
              jobUrl,
              "--param",
              `MESSAGE=${marker}`,
              "--watch",
              "--json",
              "--profile",
              profile,
            ],
            env,
          );
          const buildPath = `/job/cli-structured/${job.nextBuildNumber}/`;
          const build = (await (
            await jenkinsGet(`${buildPath}api/json`)
          ).json()) as {
            building: boolean;
            result: string;
            artifacts: Array<{ fileName: string }>;
          };
          expect(build.building).toBe(false);
          expect(build.result).toBe("SUCCESS");
          expect(
            build.artifacts.map((artifact) => artifact.fileName),
          ).toContain("structured-artifact.txt");
          expect(
            await (await jenkinsGet(`${buildPath}consoleText`)).text(),
          ).toContain(`structured:${marker}`);

          const buildUrl = `${jenkinsUrl}${buildPath}`;
          const buildStatus = parseJson<{
            data: { build: { result: string } };
          }>(
            await runCli(
              home,
              [
                "status",
                "--build-url",
                buildUrl,
                "--json",
                "--profile",
                profile,
              ],
              env,
            ),
          );
          expect(buildStatus.data.build.result).toBe("SUCCESS");
          const logs = await runCli(
            home,
            [
              "logs",
              "--build-url",
              buildUrl,
              "--no-follow",
              "--profile",
              profile,
            ],
            env,
          );
          expect(logs.stdout).toContain(`structured:${marker}`);
          await runCli(
            home,
            [
              "artifacts",
              "--build-url",
              buildUrl,
              "--json",
              "--profile",
              profile,
            ],
            env,
          );
          const downloads = join(home, "downloads");
          await runCli(
            home,
            [
              "artifacts",
              "--build-url",
              buildUrl,
              "--download",
              "--dest",
              downloads,
              "--profile",
              profile,
            ],
            env,
          );
          expect(
            readFileSync(join(downloads, "structured-artifact.txt"), "utf8"),
          ).toContain("structured-artifact");

          await runCli(home, ["auth", "logout", "--profile", profile], env);
          expect(targets.map(credentialState)).toEqual(["absent", "absent"]);
          if (existsSync(configPath)) {
            const after = JSON.parse(readFileSync(configPath, "utf8")) as {
              profiles?: Record<string, unknown>;
            };
            expect(Object.keys(after.profiles ?? {})).not.toContain(profile);
          }
        } finally {
          // Credential Manager outlives the temporary home.
          await invokeCli(home, ["auth", "logout", "--profile", profile], env);
        }
      });
    }, 240_000);
  },
);
