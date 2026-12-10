import { beforeEach, describe, expect, mock, test } from "bun:test";
import type { EnvConfig } from "../src/env";
import type { JenkinsClient } from "../src/jenkins/client";

const realRecentJobs = await import("../src/recent-jobs");
const realBranches = await import("../src/branches");
const recordRecentJobMock = mock(async () => undefined);
const recordBranchSelectionMock = mock(async () => undefined);

void mock.module("../src/recent-jobs", () => ({
  ...realRecentJobs,
  loadPreferredJobs: mock(async () => []),
  recordRecentJob: recordRecentJobMock,
}));

void mock.module("../src/branches", () => ({
  ...realBranches,
  loadCachedBranches: mock(async () => []),
  loadCachedBranchHistory: mock(async () => []),
  removeCachedBranch: mock(async () => false),
  recordBranchSelection: recordBranchSelectionMock,
}));

const { rerunExactBuild, rerunLastBuildForJob, rerunLastFailedBuildForJob } =
  await import("../src/commands/rerun-core");

const TEST_ENV = {} as EnvConfig;
const JOB_URL = "https://jenkins.example.com/job/api/";

describe("rerun-core", () => {
  beforeEach(() => {
    recordRecentJobMock.mockReset();
    recordRecentJobMock.mockImplementation(async () => undefined);
    recordBranchSelectionMock.mockReset();
    recordBranchSelectionMock.mockImplementation(async () => undefined);
  });

  test("rerunLastBuildForJob retriggers the latest build parameters", async () => {
    const getJobStatus = mock(async () => ({
      buildNumber: 42,
      buildUrl: `${JOB_URL}42/`,
    }));
    const getBuildStatus = mock(async () => ({
      buildNumber: 42,
      parameters: [
        { name: "BRANCH", value: "release/42" },
        { name: "DEPLOY_ENV", value: "staging" },
      ],
    }));
    const triggerBuild = mock(async () => ({
      queueUrl: "https://jenkins.example.com/queue/item/123/",
    }));
    const client = {
      getJobStatus,
      getBuildStatus,
      triggerBuild,
    } as unknown as JenkinsClient;

    const result = await rerunLastBuildForJob({
      client,
      env: TEST_ENV,
      jobUrl: JOB_URL,
      jobLabel: "api",
    });

    expect(triggerBuild).toHaveBeenCalledWith(JOB_URL, {
      BRANCH: "release/42",
      DEPLOY_ENV: "staging",
    });
    expect(recordRecentJobMock).toHaveBeenCalledWith({
      env: TEST_ENV,
      jobUrl: JOB_URL,
    });
    expect(recordBranchSelectionMock).toHaveBeenCalledWith({
      env: TEST_ENV,
      jobUrl: JOB_URL,
      branch: "release/42",
    });
    expect(result.sourceBuildNumber).toBe(42);
    expect(result.params).toEqual({
      BRANCH: "release/42",
      DEPLOY_ENV: "staging",
    });
  });

  test("rerunLastBuildForJob triggers nothing when the last build's parameters cannot be read", async () => {
    // The job status leaves parameters out when its best-effort details
    // read fails, which must not read as a build without parameters.
    const getJobStatus = mock(async () => ({
      buildNumber: 42,
      buildUrl: `${JOB_URL}42/`,
    }));
    const getBuildStatus = mock(async () => {
      throw new Error("Jenkins returned 500 for build details.");
    });
    const triggerBuild = mock(async () => ({}));
    const client = {
      getJobStatus,
      getBuildStatus,
      triggerBuild,
    } as unknown as JenkinsClient;

    await expect(
      rerunLastBuildForJob({
        client,
        env: TEST_ENV,
        jobUrl: JOB_URL,
        jobLabel: "api",
      }),
    ).rejects.toThrow("Jenkins returned 500 for build details.");
    expect(triggerBuild).not.toHaveBeenCalled();
  });

  test("rerunLastBuildForJob errors when the job has no previous build", async () => {
    const getJobStatus = mock(async () => ({}));
    const client = {
      getJobStatus,
    } as unknown as JenkinsClient;

    await expect(
      rerunLastBuildForJob({
        client,
        env: TEST_ENV,
        jobUrl: JOB_URL,
        jobLabel: "api",
      }),
    ).rejects.toThrow("No previous build found for api.");
  });

  test("rerunLastFailedBuildForJob reuses the last failed build parameters", async () => {
    const getPermalinkBuild = mock(async () => ({
      buildUrl: `${JOB_URL}41/`,
      buildNumber: 41,
    }));
    const getBuildStatus = mock(async () => ({
      parameters: [
        { name: "BRANCH", value: "release/41" },
        { name: "DEPLOY_ENV", value: "prod" },
      ],
    }));
    const triggerBuild = mock(async () => ({
      buildUrl: `${JOB_URL}42/`,
      buildNumber: 42,
    }));
    const client = {
      getPermalinkBuild,
      getBuildStatus,
      triggerBuild,
    } as unknown as JenkinsClient;

    const result = await rerunLastFailedBuildForJob({
      client,
      env: TEST_ENV,
      jobUrl: JOB_URL,
      jobLabel: "api",
    });

    expect(getPermalinkBuild).toHaveBeenCalledWith(JOB_URL, "lastFailedBuild");
    expect(getBuildStatus).toHaveBeenCalledWith(`${JOB_URL}41/`);
    expect(triggerBuild).toHaveBeenCalledWith(JOB_URL, {
      BRANCH: "release/41",
      DEPLOY_ENV: "prod",
    });
    expect(result.sourceBuildNumber).toBe(41);
    expect(result.result.buildNumber).toBe(42);
  });

  test("rerunExactBuild reuses only the selected build parameters", async () => {
    const getBuildStatus = mock(async () => ({
      buildNumber: 12,
      buildUrl: `${JOB_URL}12/`,
      parameters: [
        { name: "BRANCH", value: "release/12" },
        { name: "MESSAGE", value: "immutable-source" },
      ],
    }));
    const triggerBuild = mock(async () => ({
      queueUrl: "https://jenkins.example.com/queue/item/124/",
    }));
    const client = {
      getBuildStatus,
      triggerBuild,
    } as unknown as JenkinsClient;

    const result = await rerunExactBuild({
      client,
      env: TEST_ENV,
      jobUrl: JOB_URL,
      jobLabel: "api",
      buildUrl: `${JOB_URL}12/`,
      buildNumber: 12,
    });

    expect(getBuildStatus).toHaveBeenCalledWith(`${JOB_URL}12/`);
    expect(triggerBuild).toHaveBeenCalledWith(JOB_URL, {
      BRANCH: "release/12",
      MESSAGE: "immutable-source",
    });
    expect(result.sourceBuildNumber).toBe(12);
  });
});
