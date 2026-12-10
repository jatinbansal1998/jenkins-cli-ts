/**
 * Drives the CLI through a Linux pseudo-terminal until it exits on its own,
 * for scenarios that assert the exit code. `observeInteractiveCli` stops the
 * CLI after its last step instead, so it cannot report one.
 */
import { join } from "node:path";
import {
  completedLineEnd,
  integrationCliExecutable,
  jenkinsUrl,
  stripTerminalCodes,
  type InteractiveStep,
} from "./jenkins/harness";

const STEP_TIMEOUT_MS = 20_000;

export async function runInteractiveCliToExit(
  home: string,
  args: string[],
  steps: InteractiveStep[],
): Promise<{ exitCode: number; output: string }> {
  const command = [
    "stty cols 120 rows 40",
    `exec ${[integrationCliExecutable, ...args].map(shellQuote).join(" ")}`,
  ].join("; ");
  // `script -e` exits with the CLI's own exit code.
  const subprocess = Bun.spawn({
    cmd: ["script", "-qefc", command, "/dev/null"],
    env: {
      ...process.env,
      HOME: home,
      XDG_CACHE_HOME: join(home, ".cache"),
      XDG_CONFIG_HOME: join(home, ".config"),
      JENKINS_URL: jenkinsUrl,
      JENKINS_USER: process.env.JENKINS_INTEGRATION_USER,
      JENKINS_API_TOKEN: process.env.JENKINS_INTEGRATION_TOKEN,
      NO_COLOR: "1",
    },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  let transcript = "";
  const decoder = new TextDecoder();
  const pumps = [subprocess.stdout, subprocess.stderr].map(async (stream) => {
    for await (const chunk of stream) {
      transcript += decoder.decode(chunk, { stream: true });
    }
  });
  const output = () => stripTerminalCodes(transcript);
  try {
    let scannedUpTo = 0;
    for (const step of steps) {
      const deadline = Date.now() + STEP_TIMEOUT_MS;
      let offset: number | null = null;
      while (offset === null) {
        offset = completedLineEnd(output().slice(scannedUpTo), step.text);
        if (offset !== null) break;
        if (subprocess.exitCode !== null || Date.now() > deadline) {
          throw new Error(`Never saw line "${step.text}".\n${output()}`);
        }
        await Bun.sleep(20);
      }
      scannedUpTo += offset;
      await subprocess.stdin.write(step.input);
      await subprocess.stdin.flush();
    }
    const exited = await Promise.race([
      subprocess.exited,
      Bun.sleep(STEP_TIMEOUT_MS).then(() => null),
    ]);
    if (exited === null) {
      throw new Error(`The CLI did not exit after the last step.\n${output()}`);
    }
    await Promise.all(pumps);
    return { exitCode: exited, output: output() };
  } finally {
    if (subprocess.exitCode === null) subprocess.kill();
    await subprocess.exited;
  }
}

function shellQuote(value: string): string {
  return `'${value.replaceAll("'", "'\\''")}'`;
}
