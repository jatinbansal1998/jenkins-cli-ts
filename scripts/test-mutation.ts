import { cp, mkdtemp, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

// Run by `scripts/test-jenkins-integration.ts --mutation` against its live
// controller: each canary breaks one Jenkins-facing rule in the Rust client,
// and the contract (or, with --network, the network) suite must catch it.

type Mutation = {
  name: string;
  file: string;
  original: string;
  replacement: string;
};

const network = process.argv.includes("--network");
const mutations: Mutation[] = network
  ? [
      {
        name: "retries a committed build POST",
        file: "src/jenkins/client.rs",
        original:
          'let response = self.http.post(&request, WriteKind::NonIdempotent).await?;\n        if !response.status().is_success() {\n            return Err(self.http.http_error(response, "trigger build").await);',
        replacement:
          'let response = self.http.post(&request, WriteKind::Idempotent).await?;\n        if !response.status().is_success() {\n            return Err(self.http.http_error(response, "trigger build").await);',
      },
      {
        name: "retries a committed create POST",
        file: "src/jenkins/client.rs",
        original:
          "let response = self.http.post(&request, WriteKind::NonIdempotent).await?;\n        if !response.status().is_success() {\n            return Err(self.http.http_error(response, context).await);\n        }\n        Ok(join_url(",
        replacement:
          "let response = self.http.post(&request, WriteKind::Idempotent).await?;\n        if !response.status().is_success() {\n            return Err(self.http.http_error(response, context).await);\n        }\n        Ok(join_url(",
      },
      {
        name: "does not retry a reset read",
        file: "src/jenkins/http.rs",
        original:
          "pub async fn get(&self, url: &str, context: &str) -> Result<Response, CliError> {\n        let headers = self.json_headers()?;\n        self.send(&SendRequest {\n            method: Method::GET,\n            url: url.to_string(),\n            headers,\n            body: None,\n            redirects: Redirects::Follow,\n            retries: self.transport_retries,",
        replacement:
          "pub async fn get(&self, url: &str, context: &str) -> Result<Response, CliError> {\n        let headers = self.json_headers()?;\n        self.send(&SendRequest {\n            method: Method::GET,\n            url: url.to_string(),\n            headers,\n            body: None,\n            redirects: Redirects::Follow,\n            retries: 0,",
      },
      {
        name: "does not retry an idempotent cancellation",
        file: "src/jenkins/http.rs",
        original: "WriteKind::Idempotent => self.transport_retries,",
        replacement: "WriteKind::Idempotent => 0,",
      },
    ]
  : [
      {
        name: "uses an invalid Jenkins authorization scheme",
        file: "src/jenkins/http.rs",
        original:
          'Ok(format!("Basic {}", basic_credentials(&self.user, &token)))',
        replacement:
          'Ok(format!("Bearer {}", basic_credentials(&self.user, &token)))',
      },
      {
        name: "drops submitted build parameter values",
        file: "src/jenkins/client.rs",
        original: "filtered.insert(key.to_string(), value.clone());",
        replacement: "filtered.insert(key.to_string(), String::new());",
      },
      {
        name: "ignores the Jenkins queue Location header",
        file: "src/jenkins/client.rs",
        original: 'let queue_url = header_text(response.headers(), "location")',
        replacement:
          'let queue_url = header_text(response.headers(), "x-location")',
      },
      {
        name: "hides the latest build result",
        file: "src/jenkins/client.rs",
        original: "build_url,\n            result: last.result.flatten(),",
        replacement: "build_url,\n            result: None,",
      },
      {
        name: "requests JSON instead of progressive build logs",
        file: "src/jenkins/client.rs",
        original:
          'self.get_progressive_log_chunk(\n            &join_url(build_url, "logText/progressiveText"),',
        replacement:
          'self.get_progressive_log_chunk(\n            &join_url(build_url, "api/json"),',
      },
      {
        name: "downloads artifacts without authentication",
        file: "src/jenkins/client.rs",
        original:
          'let context = format!("download artifact {relative_path}");\n        let headers = vec![("Authorization".to_string(), self.http.authorization()?)];',
        replacement:
          'let context = format!("download artifact {relative_path}");\n        let headers: Vec<(String, String)> = Vec::new();',
      },
      {
        name: "hides build results from history",
        file: "src/jenkins/normalize.rs",
        original:
          "result: build.result.clone().flatten(),\n        building: build.building.unwrap_or(false),\n        timestamp_ms: build.timestamp,",
        replacement:
          "result: None,\n        building: build.building.unwrap_or(false),\n        timestamp_ms: build.timestamp,",
      },
    ];

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
// Outside the sandbox so dependencies compile once and later runs reuse
// them; gitignored with the rest of target/.
const targetDir = join(root, "target", "mutation");
const cliPath = join(
  targetDir,
  "debug",
  process.platform === "win32" ? "jenkins-cli.exe" : "jenkins-cli",
);
const sandboxParent = await mkdtemp(join(tmpdir(), "jenkins-cli-mutation-"));
const sandbox = join(sandboxParent, "workspace");

try {
  await cp(root, sandbox, {
    recursive: true,
    filter: (source) => shouldCopy(source),
  });
  await symlink(
    join(root, "node_modules"),
    join(sandbox, "node_modules"),
    process.platform === "win32" ? "junction" : "dir",
  );

  console.log(`Running ${mutations.length} Jenkins mutation canaries...`);
  const baseline = await runSuite();
  if (!baseline.ok) {
    throw new Error(`Mutation baseline failed:\n${baseline.output}`);
  }

  const survived: string[] = [];
  for (const mutation of mutations) {
    const path = join(sandbox, mutation.file);
    const source = await Bun.file(path).text();
    const occurrences = source.split(mutation.original).length - 1;
    if (occurrences !== 1) {
      throw new Error(
        `Mutation "${mutation.name}" expected one source match, found ${occurrences}.`,
      );
    }

    await Bun.write(
      path,
      source.replace(mutation.original, mutation.replacement),
    );
    try {
      const result = await runSuite();
      if (result.ok) {
        survived.push(mutation.name);
        console.error(`SURVIVED: ${mutation.name}`);
      } else if (result.buildFailed) {
        throw new Error(
          `Mutation "${mutation.name}" does not compile:\n${result.output}`,
        );
      } else {
        console.log(`KILLED:   ${mutation.name}`);
        if (network) console.log(result.output);
      }
    } finally {
      await Bun.write(path, source);
    }
  }

  if (survived.length > 0) {
    throw new Error(
      `${survived.length} mutation ${survived.length === 1 ? "canary" : "canaries"} survived:\n${survived.map((name) => `- ${name}`).join("\n")}`,
    );
  }
  console.log(`All ${mutations.length} mutation canaries were killed.`);
} catch (error) {
  console.error(error instanceof Error ? error.message : String(error));
  process.exitCode = 1;
} finally {
  await rm(sandboxParent, { recursive: true, force: true });
}

function shouldCopy(source: string): boolean {
  const path = relative(root, source);
  if (!path || path.startsWith("..")) {
    return true;
  }
  const topLevel = path.split(/[\\/]/, 1)[0];
  return ![".git", "dist", "node_modules", "target", "test-artifacts"].includes(
    topLevel ?? "",
  );
}

async function runSuite(): Promise<{
  ok: boolean;
  buildFailed: boolean;
  output: string;
}> {
  // A debug build: release LTO would make every canary a multi-minute link.
  const build = await run(
    ["cargo", "build", "--locked", "--bin", "jenkins-cli"],
    15 * 60_000,
  );
  if (!build.ok) {
    return { ...build, buildFailed: true };
  }
  const suite = await run(
    [
      "bun",
      "test",
      network
        ? "tests/integration/jenkins-network.test.ts"
        : "tests/integration/jenkins.contract.test.ts",
    ],
    5 * 60_000,
  );
  return { ...suite, buildFailed: false };
}

async function run(
  command: string[],
  timeoutMs: number,
): Promise<{ ok: boolean; output: string }> {
  const subprocess = Bun.spawn({
    cmd: command,
    cwd: sandbox,
    env: {
      ...process.env,
      CARGO_TARGET_DIR: targetDir,
      JENKINS_INTEGRATION_CLI_PATH: cliPath,
    },
    stdout: "pipe",
    stderr: "pipe",
  });
  let timedOut = false;
  const timeout = setTimeout(() => {
    timedOut = true;
    subprocess.kill();
  }, timeoutMs);
  const [exitCode, stdout, stderr] = await Promise.all([
    subprocess.exited,
    new Response(subprocess.stdout).text(),
    new Response(subprocess.stderr).text(),
  ]);
  clearTimeout(timeout);
  const output = stdout + stderr;
  return {
    ok: exitCode === 0 && !timedOut,
    output: timedOut ? `Timed out.\n${output}` : output,
  };
}
