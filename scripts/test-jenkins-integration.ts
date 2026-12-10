import { chmod, copyFile, mkdir, mkdtemp, rename, rm } from "node:fs/promises";
import { constants, tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { loadSettings } from "../tests/integration/jenkins/load";

const STARTUP_TIMEOUT_MS = 4 * 60_000;
const DOWNLOAD_TIMEOUT_MS = 12 * 60_000;
const POLL_INTERVAL_MS = 1_000;
// Measured peak is about 1 GiB; the cap includes the tmpfs Jenkins home.
const JENKINS_CONTAINER_MEMORY = "2g";
const JENKINS_MAX_HEAP = "-Xmx1g";
const DEFAULT_JENKINS_TEST_IMAGE =
  "jenkins/jenkins:lts-jdk21@sha256:f4f65e6cd1405cd889b7f5ac33f9d5cdc2a099de6b87fe8a3933b9c5d53d1d02";
const JENKINS_VERSION = "2.568.1";
const JENKINS_WAR_URL = `https://repo.jenkins-ci.org/releases/org/jenkins-ci/main/jenkins-war/${JENKINS_VERSION}/jenkins-war-${JENKINS_VERSION}.war`;
const JENKINS_WAR_SHA256 =
  "58f24f3965fbef7708629fbe158d51bf138ffd577cadbc86b46367e8ad0beb83";
const PLUGIN_MANAGER_VERSION = "2.15.0";
const PLUGIN_MANAGER_URL = `https://github.com/jenkinsci/plugin-installation-manager-tool/releases/download/${PLUGIN_MANAGER_VERSION}/jenkins-plugin-manager-${PLUGIN_MANAGER_VERSION}.jar`;
const PLUGIN_MANAGER_SHA256 =
  "a86853ec2e2933f37a4b471ba65099b61e03c87a80c2ef8fe2315eb135672d43";
const baseImage =
  process.env.JENKINS_TEST_IMAGE?.trim() || DEFAULT_JENKINS_TEST_IMAGE;
const mutationMode = process.argv.includes("--mutation");
const loadMode = process.argv.includes("--load");
const networkOnly = process.argv.includes("--network");
const buildErrorsOnly = process.argv.includes("--build-errors");
// The Rust port's CI leg counts passing scenarios while most commands are
// unported, so one failing file must not skip the files after it.
const keepGoing = process.argv.includes("--keep-going");
const prepareNativeManifestPath = readArgumentValue("--prepare-native");
const shardArgument = readArgumentValue("--shard");
// CI runs each shard as its own job against its own controller. Order inside a
// shard matters: jenkins.test.ts checks for an idle controller early on, and
// the build-errors probes leave builds queued, so they run last.
const INTEGRATION_SHARDS = [
  [
    "tests/integration/jenkins-recordings.test.ts",
    "tests/integration/jenkins-crumbs.test.ts",
    "tests/integration/jenkins-regressions.test.ts",
    "tests/integration/jenkins-network.test.ts",
    "tests/integration/jenkins.test.ts",
    "tests/integration/jenkins-interactive-writes.test.ts",
  ],
  [
    "tests/integration/jenkins-pipelines.test.ts",
    "tests/integration/jenkins-interactive.test.ts",
    // Last: it triggers builds without waiting for them to finish.
    "tests/integration/jenkins-build-errors.test.ts",
  ],
];
const NETWORK_TESTS = "tests/integration/jenkins-network.test.ts";
const nativeMode =
  process.argv.includes("--native") ||
  process.platform === "darwin" ||
  process.platform === "win32";
const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const externalCliPath = process.env.JENKINS_INTEGRATION_CLI_PATH?.trim();
const cliPath = externalCliPath
  ? resolve(externalCliPath)
  : resolve(
      root,
      "dist",
      process.platform === "win32" ? "jenkins-cli.exe" : "jenkins-cli",
    );
const fixtureDir = join(root, "tests", "integration", "jenkins");
const fixtureSource = join(fixtureDir, "init.groovy");
const containerName = `jenkins-cli-integration-${process.pid}-${Date.now()}`;
const image = `jenkins-cli-integration:${process.pid}-${Date.now()}`;
const runtimeDir = await mkdtemp(
  join(tmpdir(), "jenkins-cli-integration-runtime-"),
);

let containerStarted = false;
let containerLaunch: Promise<string> | undefined;
let imageBuilt = false;
let nativeProcess: ReturnType<typeof Bun.spawn> | undefined;
let toxiproxyProcess: ReturnType<typeof Bun.spawn> | undefined;
let toxiproxyDir: string | undefined;
let failed = false;
let cleanup: Promise<void> | undefined;

function readArgumentValue(name: string): string | undefined {
  const index = process.argv.indexOf(name);
  if (index < 0) return undefined;
  const value = process.argv[index + 1]?.trim();
  if (!value || value.startsWith("--")) {
    throw new Error(`${name} requires a value.`);
  }
  return value;
}

if (prepareNativeManifestPath) {
  const manifestPath = resolve(prepareNativeManifestPath);
  const temporaryManifestPath = `${manifestPath}.${process.pid}.tmp`;
  let manifestWritten = false;
  try {
    if (process.platform !== "win32") {
      await chmod(runtimeDir, 0o777);
    }
    const fixture = await prepareIntegrationFixture();
    const manifest = await prepareNativeJenkins(fixture);
    await mkdir(dirname(manifestPath), { recursive: true });
    await Bun.write(temporaryManifestPath, JSON.stringify(manifest, null, 2));
    await rename(temporaryManifestPath, manifestPath);
    manifestWritten = true;
    console.log(`Prepared native Jenkins controller: ${manifestPath}`);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  } finally {
    if (!manifestWritten) {
      await rm(temporaryManifestPath, { force: true });
      await rm(runtimeDir, { recursive: true, force: true });
    }
  }
} else {
  // A timeout or Ctrl-C must still remove the container.
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
    process.on(signal, () => {
      void cleanUp().finally(() =>
        process.exit(128 + constants.signals[signal]),
      );
    });
  }
  try {
    if (loadMode && (mutationMode || buildErrorsOnly || networkOnly)) {
      throw new Error("--load cannot be combined with other test modes.");
    }
    if (shardArgument && (loadMode || networkOnly || buildErrorsOnly)) {
      throw new Error(
        "--shard selects part of the full suite and cannot be combined with --load, --network, or --build-errors.",
      );
    }
    const integrationTests = selectIntegrationTests();
    if (loadMode) loadSettings(process.env);
    if (process.platform === "linux" && !Bun.which("strace")) {
      throw new Error(
        "Jenkins integration requires strace for outbound connection auditing.",
      );
    }
    if (externalCliPath && !(await Bun.file(cliPath).exists())) {
      throw new Error(
        `JENKINS_INTEGRATION_CLI_PATH does not exist: ${cliPath}`,
      );
    }
    if (process.platform !== "win32") {
      await chmod(runtimeDir, 0o777);
    }
    const fixture = await prepareIntegrationFixture();
    console.log(
      `Starting Jenkins integration controller in ${nativeMode ? "native WAR" : "Docker"} mode...`,
    );
    let jenkinsUrl: string;
    if (nativeMode) {
      const native = launchNativeJenkins(await prepareNativeJenkins(fixture));
      nativeProcess = native.process;
      jenkinsUrl = native.jenkinsUrl;
    } else {
      await runChecked(["docker", "info"], {
        failureMessage:
          "Docker is required for Jenkins integration tests. Start Docker and try again.",
      });
      await runChecked(
        [
          "docker",
          "build",
          "--build-arg",
          `JENKINS_BASE_IMAGE=${baseImage}`,
          "--file",
          join(fixtureDir, "Dockerfile"),
          "--tag",
          image,
          fixtureDir,
        ],
        { inherit: true },
      );
      imageBuilt = true;
      // A signal during `docker run` must still remove the container, so the
      // launch runs outside the signalled process group and cleanup awaits it.
      containerStarted = true;
      containerLaunch = runChecked(
        [
          "docker",
          "run",
          "--detach",
          "--rm",
          "--name",
          containerName,
          "--publish",
          "127.0.0.1::8080",
          "--memory",
          JENKINS_CONTAINER_MEMORY,
          "--memory-swap",
          JENKINS_CONTAINER_MEMORY,
          "--tmpfs",
          "/var/jenkins_home:rw,uid=1000,gid=1000",
          "--env",
          `JAVA_OPTS=${JENKINS_MAX_HEAP} -Djenkins.install.runSetupWizard=false -Dhudson.plugins.git.GitSCM.ALLOW_LOCAL_CHECKOUT=true`,
          "--env",
          "JENKINS_OPTS=--prefix=/jenkins",
          "--env",
          "JENKINS_INTEGRATION_RUNTIME_DIR=/run/jenkins-cli-integration",
          "--mount",
          `type=bind,source=${fixture},target=/usr/share/jenkins/ref/init.groovy.d/01-integration.groovy,readonly`,
          "--mount",
          `type=bind,source=${runtimeDir},target=/run/jenkins-cli-integration`,
          image,
        ],
        { detached: true },
      );
      await containerLaunch;

      const portOutput = await runChecked([
        "docker",
        "port",
        containerName,
        "8080/tcp",
      ]);
      const port = portOutput.trim().match(/:(\d+)$/)?.[1];
      if (!port) {
        throw new Error(
          `Could not determine the Jenkins port from: ${portOutput}`,
        );
      }
      jenkinsUrl = `http://127.0.0.1:${port}/jenkins`;
    }

    const adminTokenFile = join(runtimeDir, "admin-api-token");
    const readerTokenFile = join(runtimeDir, "reader-api-token");
    const adminToken = await waitForJenkins(jenkinsUrl, adminTokenFile, {
      checkDockerContainer: !nativeMode,
    });
    const readerToken = await waitForToken(readerTokenFile);

    console.log(`Jenkins integration controller ready at ${jenkinsUrl}`);
    if (externalCliPath) {
      console.log(`Testing external Jenkins CLI executable at ${cliPath}`);
    } else {
      await runChecked(["bun", "run", "build"], { cwd: root, inherit: true });
    }
    const artifactDir = join(
      root,
      "test-artifacts",
      `jenkins-${Date.now()}-${process.pid}`,
    );
    await mkdir(artifactDir, { recursive: true });
    const toxiproxyUrl = integrationTests.includes(NETWORK_TESTS)
      ? await startToxiproxy()
      : undefined;
    console.log(`Jenkins test artifacts: ${artifactDir}`);
    const integrationEnv = {
      ...process.env,
      JENKINS_INTEGRATION_CLI_PATH: cliPath,
      JENKINS_INTEGRATION_URL: jenkinsUrl,
      JENKINS_INTEGRATION_RUNTIME_DIR: runtimeDir,
      JENKINS_INTEGRATION_USER: "integration-test",
      JENKINS_INTEGRATION_TOKEN: adminToken,
      JENKINS_INTEGRATION_READER_USER: "integration-reader",
      JENKINS_INTEGRATION_READER_TOKEN: readerToken,
      JENKINS_INTEGRATION_TOXIPROXY_URL: toxiproxyUrl,
      JENKINS_INTEGRATION_ARTIFACT_DIR: artifactDir,
      JENKINS_INTEGRATION_AUDIT_DIR:
        process.platform === "linux"
          ? join(artifactDir, "connections")
          : undefined,
      JENKINS_INTEGRATION_CONTAINER: containerStarted
        ? containerName
        : undefined,
      JENKINS_INTEGRATION_LOAD: loadMode ? "1" : undefined,
    };
    const failedTests: string[] = [];
    for (const integrationTest of integrationTests) {
      try {
        await runChecked(["bun", "test", integrationTest], {
          cwd: root,
          inherit: true,
          env: integrationEnv,
        });
      } catch (error) {
        if (!keepGoing) throw error;
        console.error(error instanceof Error ? error.message : String(error));
        failedTests.push(integrationTest);
      }
    }
    if (failedTests.length > 0) {
      throw new Error(`Integration files failed: ${failedTests.join(", ")}`);
    }
    if (mutationMode) {
      await runChecked(
        [
          "bun",
          "scripts/test-mutation.ts",
          "--integration",
          ...(networkOnly ? ["--network"] : []),
        ],
        {
          cwd: root,
          inherit: true,
          env: integrationEnv,
        },
      );
    }
  } catch (error) {
    failed = true;
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  } finally {
    await cleanUp();
  }
}

function cleanUp(): Promise<void> {
  cleanup ??= (async () => {
    if (failed && containerStarted) {
      console.error("\nJenkins container logs:");
      await run(["docker", "logs", containerName], { inherit: true });
    }
    if (containerStarted) {
      await containerLaunch?.catch(() => undefined);
      await run(["docker", "rm", "--force", containerName]);
    }
    if (nativeProcess) {
      if (nativeProcess.exitCode === null) {
        nativeProcess.kill();
      }
      await nativeProcess.exited;
    }
    if (toxiproxyProcess) {
      toxiproxyProcess.kill();
      await toxiproxyProcess.exited;
    }
    if (toxiproxyDir) await rm(toxiproxyDir, { recursive: true, force: true });
    if (imageBuilt) {
      await run(["docker", "image", "rm", image]);
    }
    await rm(runtimeDir, { recursive: true, force: true });
  })();
  return cleanup;
}

function selectIntegrationTests(): string[] {
  if (loadMode) return ["tests/integration/jenkins-load.test.ts"];
  if (networkOnly) return [NETWORK_TESTS];
  if (buildErrorsOnly)
    return ["tests/integration/jenkins-build-errors.test.ts"];
  if (!shardArgument) return INTEGRATION_SHARDS.flat();
  const shard = INTEGRATION_SHARDS[Number(shardArgument) - 1];
  if (!/^\d+$/.test(shardArgument) || !shard) {
    throw new Error(
      `--shard must be a number from 1 to ${INTEGRATION_SHARDS.length}, got "${shardArgument}".`,
    );
  }
  return shard;
}

async function startToxiproxy(): Promise<string> {
  const hashes: Record<string, string> = {
    "linux-x64":
      "556d891134a3c582dc1e1a3f7335fd55142e5965769855a00b944e13e48302fc",
    "linux-arm64":
      "53e770c1c3035b5a9f1bc629fce537db1f95f62b26f4ebe6e756afd701cf077c",
    "darwin-x64":
      "9625bba4bd96117eedae49f982aba4c2f462b268dd406c9ff18186f9b1ef8afe",
    "darwin-arm64":
      "aa299966b52f16a8594f1cd0d1e9049dc2e8fe2c04a90c19860e2719b2b95d15",
  };
  const hash = hashes[`${process.platform}-${process.arch}`];
  if (!hash)
    throw new Error(
      "Toxiproxy scenarios require Linux or macOS on x64 or arm64.",
    );
  const name = `toxiproxy-server-${process.platform}-${process.arch === "x64" ? "amd64" : process.arch}`;
  const cache =
    process.env.JENKINS_INTEGRATION_TOOL_CACHE?.trim() ||
    join(tmpdir(), "jenkins-cli-integration-tools");
  await mkdir(cache, { recursive: true });
  const cachedExecutable = join(cache, `${name}-2.12.0`);
  await ensureDownload(
    `https://github.com/Shopify/toxiproxy/releases/download/v2.12.0/${name}`,
    cachedExecutable,
    hash,
  );
  // Jenkins fixture directories are shared with the controller. Keep executable
  // bytes private, and verify the copy rather than trusting a mutable cache.
  toxiproxyDir = await mkdtemp(join(tmpdir(), "jenkins-cli-toxiproxy-"));
  const executable = join(toxiproxyDir, name);
  await copyFile(cachedExecutable, executable);
  if (!(await hasExpectedSha256(executable, hash)))
    throw new Error(
      "Checksum verification failed for private Toxiproxy executable",
    );
  await chmod(executable, 0o700);
  const probe = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch: () => new Response(),
  });
  const port = probe.port;
  await probe.stop(true);
  toxiproxyProcess = Bun.spawn({
    cmd: [executable, "-host", "127.0.0.1", "-port", String(port)],
    stdout: "ignore",
    stderr: "inherit",
  });
  const url = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 10_000;
  while (Date.now() < deadline && toxiproxyProcess.exitCode === null) {
    try {
      const response = await fetch(`${url}/version`, {
        signal: AbortSignal.timeout(500),
      });
      if (response.ok) return url;
    } catch {
      /* Wait for the local daemon to bind its socket. */
    }
    await Bun.sleep(50);
  }
  throw new Error("Toxiproxy failed to start.");
}

async function prepareIntegrationFixture(): Promise<string> {
  await createSyntheticGitRepository();
  const fixture = join(runtimeDir, "init.groovy");
  await copyFile(fixtureSource, fixture);
  if (process.platform !== "win32") {
    await chmod(fixture, 0o644);
  }
  return fixture;
}

async function createSyntheticGitRepository(): Promise<void> {
  const source = join(runtimeDir, "demo-app-source");
  const repository = join(runtimeDir, "demo-app.git");
  const revisionPipelineRepository = join(
    runtimeDir,
    "pipeline-definitions.git",
  );
  const revisionApplicationRepository = join(runtimeDir, "backend-api.git");
  await mkdir(source, { recursive: true });
  await runChecked(["git", "init", "--initial-branch=main"], { cwd: source });
  await runChecked(["git", "config", "user.name", "Jenkins CLI Integration"], {
    cwd: source,
  });
  await runChecked(
    ["git", "config", "user.email", "integration@example.invalid"],
    { cwd: source },
  );
  await Bun.write(
    join(source, "Jenkinsfile"),
    `node {
  echo "synthetic-branch:\${params.BRANCH_TAG}"
  echo "synthetic-test:\${params.Test}"
}
`,
  );
  await Bun.write(
    join(source, "README.md"),
    "# Synthetic Jenkins CLI integration repository\n",
  );
  await runChecked(["git", "add", "Jenkinsfile", "README.md"], { cwd: source });
  await runChecked(["git", "commit", "-m", "Add synthetic pipeline"], {
    cwd: source,
  });
  await runChecked(["git", "switch", "-c", "feature-alpha"], { cwd: source });
  await Bun.write(
    join(source, "README.md"),
    "# Synthetic Jenkins CLI integration repository\n\nFeature alpha.\n",
  );
  await runChecked(["git", "add", "README.md"], { cwd: source });
  await runChecked(["git", "commit", "-m", "Add feature alpha"], {
    cwd: source,
  });
  await runChecked(["git", "switch", "main"], { cwd: source });
  for (const bareRepository of [
    repository,
    revisionPipelineRepository,
    revisionApplicationRepository,
  ]) {
    await runChecked(["git", "clone", "--bare", source, bareRepository]);
    if (process.platform !== "win32") {
      await runChecked(["chmod", "-R", "a+rX", bareRepository]);
    }
  }
}

async function waitForJenkins(
  jenkinsUrl: string,
  tokenFile: string,
  options: { checkDockerContainer: boolean },
): Promise<string> {
  const deadline = Date.now() + STARTUP_TIMEOUT_MS;
  let lastProblem = "Jenkins has not responded yet.";

  while (Date.now() < deadline) {
    const token = await readToken(tokenFile);
    if (token) {
      try {
        const response = await fetch(`${jenkinsUrl}/whoAmI/api/json`, {
          headers: {
            Authorization: `Basic ${Buffer.from(`integration-test:${token}`).toString("base64")}`,
          },
        });
        if (response.ok) {
          const identity = (await response.json()) as {
            authenticated?: boolean;
          };
          if (identity.authenticated) {
            return token;
          }
        }
        lastProblem = `Identity endpoint returned HTTP ${response.status}.`;
      } catch (error) {
        lastProblem = error instanceof Error ? error.message : String(error);
      }
    }

    if (options.checkDockerContainer) {
      const running = await run([
        "docker",
        "inspect",
        "--format={{.State.Running}}",
        containerName,
      ]);
      if (running.exitCode !== 0 || running.stdout.trim() !== "true") {
        throw new Error("The Jenkins container stopped during startup.");
      }
    } else if (nativeProcess && nativeProcess.exitCode !== null) {
      throw new Error(
        `The native Jenkins process stopped during startup with exit code ${nativeProcess.exitCode}.`,
      );
    }
    await Bun.sleep(POLL_INTERVAL_MS);
  }

  throw new Error(
    `Jenkins did not become ready within ${STARTUP_TIMEOUT_MS / 1000}s. ${lastProblem}`,
  );
}

type NativeJenkinsManifest = {
  schemaVersion: 1;
  runtimeDir: string;
  jenkinsHome: string;
  jenkinsUrl: string;
  adminTokenFile: string;
  readerTokenFile: string;
  launch: {
    executable: string;
    args: string[];
    cwd: string;
    env: Record<string, string>;
  };
};

async function prepareNativeJenkins(
  fixture: string,
): Promise<NativeJenkinsManifest> {
  const toolRoot =
    process.env.JENKINS_INTEGRATION_TOOL_CACHE?.trim() ||
    join(tmpdir(), "jenkins-cli-integration-tools");
  await mkdir(toolRoot, { recursive: true });
  const war = join(toolRoot, `jenkins-${JENKINS_VERSION}.war`);
  const pluginManager = join(
    toolRoot,
    `jenkins-plugin-manager-${PLUGIN_MANAGER_VERSION}.jar`,
  );
  await ensureDownload(JENKINS_WAR_URL, war, JENKINS_WAR_SHA256);
  await ensureDownload(
    PLUGIN_MANAGER_URL,
    pluginManager,
    PLUGIN_MANAGER_SHA256,
  );

  const jenkinsHome = join(runtimeDir, "jenkins-home");
  const initDir = join(jenkinsHome, "init.groovy.d");
  const pluginsDir = join(jenkinsHome, "plugins");
  await mkdir(initDir, { recursive: true });
  await mkdir(pluginsDir, { recursive: true });
  await copyFile(fixture, join(initDir, "01-integration.groovy"));
  await runChecked(
    [
      "java",
      "-jar",
      pluginManager,
      "--war",
      war,
      "--plugin-file",
      join(fixtureDir, "plugins.txt"),
      "--plugin-download-directory",
      pluginsDir,
    ],
    { inherit: true },
  );

  const portProbe = Bun.serve({
    port: 0,
    fetch: () => new Response("port probe"),
  });
  const port = portProbe.port;
  await portProbe.stop(true);
  const jenkinsUrl = `http://127.0.0.1:${port}/jenkins`;
  const java = Bun.which("java");
  if (!java) {
    throw new Error("Java is required for native Jenkins integration tests.");
  }
  return {
    schemaVersion: 1,
    runtimeDir,
    jenkinsHome,
    jenkinsUrl,
    adminTokenFile: join(runtimeDir, "admin-api-token"),
    readerTokenFile: join(runtimeDir, "reader-api-token"),
    launch: {
      executable: java,
      args: [
        JENKINS_MAX_HEAP,
        "-Djenkins.install.runSetupWizard=false",
        "-Dhudson.plugins.git.GitSCM.ALLOW_LOCAL_CHECKOUT=true",
        "-jar",
        war,
        `--httpPort=${port}`,
        "--prefix=/jenkins",
      ],
      cwd: root,
      env: {
        JENKINS_HOME: jenkinsHome,
        JENKINS_INTEGRATION_RUNTIME_DIR: runtimeDir,
      },
    },
  };
}

function launchNativeJenkins(manifest: NativeJenkinsManifest): {
  process: ReturnType<typeof Bun.spawn>;
  jenkinsUrl: string;
} {
  const processHandle = Bun.spawn({
    cmd: [manifest.launch.executable, ...manifest.launch.args],
    cwd: manifest.launch.cwd,
    env: {
      ...process.env,
      ...manifest.launch.env,
    },
    stdout: "inherit",
    stderr: "inherit",
  });
  return { process: processHandle, jenkinsUrl: manifest.jenkinsUrl };
}

async function ensureDownload(
  url: string,
  destination: string,
  expectedSha256: string,
): Promise<void> {
  if (await hasExpectedSha256(destination, expectedSha256)) {
    return;
  }
  const temporary = `${destination}.${process.pid}.tmp`;
  await rm(temporary, { force: true });
  console.log(`Downloading ${url}...`);
  await runChecked(
    [
      "curl",
      "--fail",
      "--location",
      "--retry",
      "2",
      "--retry-all-errors",
      "--retry-max-time",
      String(DOWNLOAD_TIMEOUT_MS / 1000),
      "--connect-timeout",
      "15",
      "--max-time",
      String(DOWNLOAD_TIMEOUT_MS / 1000),
      "--output",
      temporary,
      url,
    ],
    {
      inherit: true,
      failureMessage: `Download did not complete within ${DOWNLOAD_TIMEOUT_MS / 1000}s: ${url}`,
    },
  );
  if (!(await hasExpectedSha256(temporary, expectedSha256))) {
    await rm(temporary, { force: true });
    throw new Error(`Checksum verification failed for ${url}`);
  }
  await rename(temporary, destination);
  console.log(`Downloaded and verified ${destination}`);
}

async function hasExpectedSha256(
  path: string,
  expectedSha256: string,
): Promise<boolean> {
  try {
    const contents = await Bun.file(path).arrayBuffer();
    const actual = new Bun.CryptoHasher("sha256")
      .update(contents)
      .digest("hex");
    return actual === expectedSha256;
  } catch {
    return false;
  }
}

async function readToken(path: string): Promise<string | undefined> {
  try {
    const token = (await Bun.file(path).text()).trim();
    return token || undefined;
  } catch {
    return undefined;
  }
}

async function waitForToken(path: string): Promise<string> {
  const deadline = Date.now() + STARTUP_TIMEOUT_MS;
  while (Date.now() < deadline) {
    const token = await readToken(path);
    if (token) return token;
    await Bun.sleep(POLL_INTERVAL_MS);
  }
  throw new Error(`Jenkins did not write the token file ${path}.`);
}

type RunOptions = {
  cwd?: string;
  env?: Record<string, string | undefined>;
  inherit?: boolean;
  detached?: boolean;
};

async function run(
  command: string[],
  options: RunOptions = {},
): Promise<{ exitCode: number; stdout: string; stderr: string }> {
  let subprocess: ReturnType<typeof Bun.spawn>;
  try {
    subprocess = Bun.spawn({
      cmd: command,
      cwd: options.cwd,
      env: options.env,
      stdout: options.inherit ? "inherit" : "pipe",
      stderr: options.inherit ? "inherit" : "pipe",
      detached: options.detached,
    });
  } catch (error) {
    return {
      exitCode: 127,
      stdout: "",
      stderr: error instanceof Error ? error.message : String(error),
    };
  }
  const [exitCode, stdout, stderr] = await Promise.all([
    subprocess.exited,
    options.inherit
      ? Promise.resolve("")
      : new Response(
          subprocess.stdout as ReadableStream<Uint8Array> | undefined,
        ).text(),
    options.inherit
      ? Promise.resolve("")
      : new Response(
          subprocess.stderr as ReadableStream<Uint8Array> | undefined,
        ).text(),
  ]);
  return { exitCode, stdout, stderr };
}

async function runChecked(
  command: string[],
  options: RunOptions & { failureMessage?: string } = {},
): Promise<string> {
  const result = await run(command, options);
  if (result.exitCode !== 0) {
    const details = [result.stdout.trim(), result.stderr.trim()]
      .filter(Boolean)
      .join("\n");
    throw new Error(
      [
        options.failureMessage ?? `Command failed: ${command.join(" ")}`,
        details,
      ]
        .filter(Boolean)
        .join("\n"),
    );
  }
  return result.stdout;
}
