import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import { CliError } from "../src/cli";
import { GITHUB_VERSION_POLICY_URL } from "../src/github-constants";

const { compareVersions, normalizeVersionTag } = await import("../src/update");
const { setMinimumVersionPolicyDepsForTesting } =
  await import("../src/min-version-policy");
const runUpdateMock = mock(async () => undefined);
const spawnDetachedMock = mock((_command: string[]) => undefined);
const getPreferredUpdateCommandMock = mock(() => "jenkins-cli update");

let updateState: Record<string, unknown> = {};

const readUpdateStateMock = mock(async () => ({ ...updateState }));
const patchUpdateStateMock = mock(
  async (nextState: Record<string, unknown>) => {
    updateState = { ...updateState, ...nextState };
  },
);

let restoreMinimumVersionPolicyDeps: (() => void) | undefined;

const realFetch = globalThis.fetch;
const realStdinIsTTY = process.stdin.isTTY;
const realStdoutIsTTY = process.stdout.isTTY;

function setStreamIsTTY(
  stream: typeof process.stdin | typeof process.stdout,
  value: boolean | undefined,
) {
  Object.defineProperty(stream, "isTTY", {
    value,
    configurable: true,
  });
}

beforeEach(() => {
  runUpdateMock.mockClear();
  getPreferredUpdateCommandMock.mockClear();
  readUpdateStateMock.mockClear();
  patchUpdateStateMock.mockClear();
  spawnDetachedMock.mockClear();
  restoreMinimumVersionPolicyDeps = setMinimumVersionPolicyDepsForTesting({
    compareVersions,
    getPreferredUpdateCommand: getPreferredUpdateCommandMock,
    normalizeVersionTag,
    readUpdateState: readUpdateStateMock,
    runUpdate: runUpdateMock,
    patchUpdateState: patchUpdateStateMock,
    spawnDetached: spawnDetachedMock,
  });
});

afterEach(() => {
  updateState = {};
  globalThis.fetch = realFetch;
  restoreMinimumVersionPolicyDeps?.();
  restoreMinimumVersionPolicyDeps = undefined;
  setStreamIsTTY(process.stdin, realStdinIsTTY);
  setStreamIsTTY(process.stdout, realStdoutIsTTY);
});

describe("minimum version policy", () => {
  test("cache miss allows execution", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["list"],
        state: updateState,
      }),
    ).resolves.toBeUndefined();
    expect(runUpdateMock).not.toHaveBeenCalled();
  });

  test("cached minimum below current allows execution", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");
    updateState = { minAllowedVersion: "v0.6.0" };

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["list"],
        state: updateState,
      }),
    ).resolves.toBeUndefined();
    expect(runUpdateMock).not.toHaveBeenCalled();
  });

  test("cached minimum above current triggers interactive auto update", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");
    updateState = { minAllowedVersion: "v9.9.9" };
    setStreamIsTTY(process.stdin, true);
    setStreamIsTTY(process.stdout, true);

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["list"],
        state: updateState,
      }),
    ).resolves.toBeUndefined();
    expect(runUpdateMock).toHaveBeenCalledTimes(1);
  });

  test("cached minimum above current fails in non-interactive mode", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");
    updateState = { minAllowedVersion: "v9.9.9" };

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["list", "--non-interactive"],
        state: updateState,
      }),
    ).rejects.toBeInstanceOf(CliError);
    expect(runUpdateMock).not.toHaveBeenCalled();
  });

  test.each([["--quiet"], ["--quiet=true"]])(
    "cached minimum above current fails under %s on a terminal",
    async (quietFlag) => {
      const { enforceMinimumVersionFromCache } =
        await import("../src/min-version-policy");
      updateState = { minAllowedVersion: "v9.9.9" };
      setStreamIsTTY(process.stdin, true);
      setStreamIsTTY(process.stdout, true);

      await expect(
        enforceMinimumVersionFromCache({
          currentVersion: "0.7.0",
          rawArgs: ["list", quietFlag],
          state: updateState,
        }),
      ).rejects.toBeInstanceOf(CliError);
      expect(runUpdateMock).not.toHaveBeenCalled();
    },
  );

  test.each([
    [["list"], 1],
    [["list", "--quiet"], 0],
    [["list", "--quiet=true"], 0],
  ])(
    "background auto-update for %p checks GitHub %i times",
    async (rawArgs, expectedChecks) => {
      const { kickOffAutoUpdate } = await import("../src/update");
      const fetchMock = mock(async () => {
        throw new Error("offline");
      });
      globalThis.fetch = fetchMock as unknown as typeof fetch;

      kickOffAutoUpdate("0.7.0", rawArgs, {});
      await Bun.sleep(20);

      expect(fetchMock).toHaveBeenCalledTimes(expectedChecks);
    },
  );

  test.each([["--quiet"], ["--non-interactive"], ["--no-color"]])(
    "update command after a leading %s bypasses gate",
    async (flag) => {
      const { enforceMinimumVersionFromCache } =
        await import("../src/min-version-policy");
      updateState = { minAllowedVersion: "v9.9.9" };

      await expect(
        enforceMinimumVersionFromCache({
          currentVersion: "0.7.0",
          rawArgs: [flag, "update"],
          state: updateState,
        }),
      ).resolves.toBeUndefined();
    },
  );

  test("update command bypasses gate", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");
    updateState = { minAllowedVersion: "v9.9.9" };

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["update"],
        state: updateState,
      }),
    ).resolves.toBeUndefined();
    expect(runUpdateMock).not.toHaveBeenCalled();
  });

  test("option value named update does not bypass gate", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");
    updateState = { minAllowedVersion: "v9.9.9" };

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["list", "--profile", "update", "--non-interactive"],
        state: updateState,
      }),
    ).rejects.toBeInstanceOf(CliError);
    expect(runUpdateMock).not.toHaveBeenCalled();
  });

  test("global options before update command still bypass gate", async () => {
    const { enforceMinimumVersionFromCache } =
      await import("../src/min-version-policy");
    updateState = { minAllowedVersion: "v9.9.9" };

    await expect(
      enforceMinimumVersionFromCache({
        currentVersion: "0.7.0",
        rawArgs: ["--profile", "default", "update"],
        state: updateState,
      }),
    ).resolves.toBeUndefined();
    expect(runUpdateMock).not.toHaveBeenCalled();
  });

  test("kick-off hands a stale policy refresh to a detached worker", async () => {
    const { kickOffMinimumVersionRefresh, MIN_VERSION_REFRESH_COMMAND } =
      await import("../src/min-version-policy");
    const fetchMock = mock(async () => new Response("{}", { status: 200 }));
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    kickOffMinimumVersionRefresh({ rawArgs: ["list", "--json"], state: {} });

    expect(spawnDetachedMock).toHaveBeenCalledTimes(1);
    expect(spawnDetachedMock.mock.calls[0]?.[0].at(-1)).toBe(
      MIN_VERSION_REFRESH_COMMAND,
    );
    expect(fetchMock).not.toHaveBeenCalled();
  });

  test.each([["--help"], ["-h"], ["--version"], ["-v"], ["help"]])(
    "kick-off skips the refresh for %s",
    async (arg) => {
      const { kickOffMinimumVersionRefresh } =
        await import("../src/min-version-policy");

      kickOffMinimumVersionRefresh({ rawArgs: [arg], state: {} });

      expect(spawnDetachedMock).not.toHaveBeenCalled();
    },
  );

  test("kick-off skips the refresh when cached policy is still fresh", async () => {
    const { kickOffMinimumVersionRefresh } =
      await import("../src/min-version-policy");

    kickOffMinimumVersionRefresh({
      rawArgs: ["list"],
      state: { minAllowedFetchedAt: new Date().toISOString() },
    });

    expect(spawnDetachedMock).not.toHaveBeenCalled();
  });

  test("refresh skips network call when cached policy is still fresh", async () => {
    const { refreshMinimumVersionPolicy } =
      await import("../src/min-version-policy");
    updateState = {
      minAllowedVersion: "v0.7.0",
      minAllowedFetchedAt: new Date().toISOString(),
    };
    const fetchMock = mock(async () => new Response("{}", { status: 200 }));
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    await refreshMinimumVersionPolicy("0.7.0");

    expect(fetchMock).not.toHaveBeenCalled();
    expect(patchUpdateStateMock).not.toHaveBeenCalled();
  });

  test("refresh stores latest valid policy", async () => {
    const { refreshMinimumVersionPolicy } =
      await import("../src/min-version-policy");
    updateState = {
      minAllowedVersion: "v0.7.0",
      minAllowedFetchedAt: new Date(
        Date.now() - 2 * 60 * 60 * 1000,
      ).toISOString(),
    };
    const fetchMock = mock(
      async () =>
        new Response(
          JSON.stringify({
            minVersion: "1.2.3",
            message: "Update is required.",
            updatedAt: "2026-02-12T00:00:00.000Z",
          }),
          { status: 200 },
        ),
    );
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    await refreshMinimumVersionPolicy("0.7.0");

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      GITHUB_VERSION_POLICY_URL,
      expect.anything(),
    );
    expect(updateState.minAllowedVersion).toBe("v1.2.3");
    expect(updateState.minAllowedMessage).toBe("Update is required.");
    expect(typeof updateState.minAllowedFetchedAt).toBe("string");
    expect(updateState.minAllowedSourceUrl).toBe(GITHUB_VERSION_POLICY_URL);
  });

  test("refresh failure preserves existing cached policy", async () => {
    const { refreshMinimumVersionPolicy } =
      await import("../src/min-version-policy");
    updateState = {
      minAllowedVersion: "v7.7.7",
      minAllowedFetchedAt: new Date(
        Date.now() - 2 * 60 * 60 * 1000,
      ).toISOString(),
      minAllowedMessage: "Existing policy",
    };
    const previousState = { ...updateState };
    const fetchMock = mock(async () => new Response("{}", { status: 500 }));
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    await refreshMinimumVersionPolicy("0.7.0");

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(patchUpdateStateMock).not.toHaveBeenCalled();
    expect(updateState).toEqual(previousState);
  });
});
