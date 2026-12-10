import { exitCodeForBuildResult } from "../error-codes";
import { shellEscape } from "../shell-escape";
/**
 * Build command implementation.
 * Triggers a Jenkins build for a specified job with branch parameter support.
 */
import { dedupeCaseInsensitive, removeBranch } from "../branches";
import { ensureValidUrl } from "./ops-helpers";
import {
  branchPicker,
  confirm,
  isCancel,
  password,
  select,
  text,
} from "../clack";

import {
  CliError,
  getScriptName,
  handleCliError,
  printError,
  printHint,
  printLine,
  printOk,
  printWarning,
} from "../cli";
import { runMenuAction } from "./menu-action";
import { CLI_FLAGS } from "../cli-constants";
import {
  loadCachedBranchHistory,
  loadCachedBranches,
  recordBranchSelection,
  removeCachedBranch,
} from "../branches.ts";
import { recordRecentJob } from "../recent-jobs.ts";
import { pickJob } from "../job-picker";
import { assertProtectedMutationAllowed, type EnvConfig } from "../env";
import type { JenkinsClient } from "../jenkins/client";
import {
  areSameJobUrls,
  canonicalJobUrl,
  normalizeOptionalJobUrl,
} from "../job-url";
import { getJobDisplayName, loadJobs, resolveJobMatch } from "../jobs";
import { notifyBuildComplete } from "../notify";
import {
  getKnownStageTotal,
  persistKnownTotalStages,
} from "../stage-count-cache";
import { runCancel } from "./cancel";
import { runHistory } from "./history";
import { runPendingInputsMenu } from "./input";
import { runLogs } from "./logs";
import { printRerunResult, rerunLastBuildForJob } from "./rerun-core";
import {
  formatCompactStatus,
  formatStatusDetails,
  formatStatusSummary,
  type StatusDetails,
  toStatusDetails,
  formatDuration,
} from "../status-format";
import {
  createWatchControlSignal,
  findWatchedBuild,
  nextWatchPollMs,
  parseWatchIntervalMs,
  requestCancellationForWatchTarget,
  trackJenkinsOutage,
  waitForPollIntervalOrCancel,
} from "./watch-utils";
import {
  createWatchSpinner,
  emitWatchMessage,
  persistWatchMessage,
  type WatchSpinner,
} from "./watch-output";
import { runFlow } from "../flows/runner";
import { flows } from "../flows/definition";
import { BRANCH_REMOVE_VALUE } from "../flows/constants";
import { buildFlowHandlers, buildPreFlowHandlers } from "../flows/handlers";
import type {
  ActionEffectResult,
  BuildPostContext,
  BuildPreContext,
  PromptAdapter,
} from "../flows/types";
import {
  printParameterSummary,
  promptForDiscoveredParameters,
} from "../interactive-job-parameters";
import {
  defaultsForDefinitions,
  isLikelySensitiveParameterName,
  validateBuildParameters,
} from "../job-parameters";
import type { JobParameterDefinition } from "../types/jenkins";
import {
  type JsonBuildReceipt,
  runJsonCommand,
  type JsonWrite,
} from "../json-output";

type BuildOptions = {
  client: JenkinsClient;
  env: EnvConfig;
  job?: string;
  jobUrl?: string;
  branch?: string;
  customParams?: Record<string, string>;
  branchParam?: string;
  defaultBranch?: boolean;
  nonInteractive: boolean;
  watch?: boolean;
  interval?: string;
  returnToCaller?: boolean;
  json?: boolean;
  write?: JsonWrite;
};

type ActiveBuild = {
  buildUrl: string | undefined;
  buildNumber: number | undefined;
  queueUrl: string | undefined;
};

type BuildRunResult = {
  rootRequested?: boolean;
};

type BuildDeps = {
  branchPicker: NonNullable<PromptAdapter["branchPicker"]>;
  confirm: PromptAdapter["confirm"];
  isCancel: PromptAdapter["isCancel"];
  select: PromptAdapter["select"];
  spinner: () => WatchSpinner;
  text: PromptAdapter["text"];
  password: typeof password;
  loadCachedBranchHistory: typeof loadCachedBranchHistory;
  loadCachedBranches: typeof loadCachedBranches;
  recordBranchSelection: typeof recordBranchSelection;
  removeCachedBranch: typeof removeCachedBranch;
  pickJob: typeof pickJob;
  recordRecentJob: typeof recordRecentJob;
  getJobDisplayName: typeof getJobDisplayName;
  loadJobs: typeof loadJobs;
  resolveJobMatch: typeof resolveJobMatch;
  notifyBuildComplete: typeof notifyBuildComplete;
  runCancel: typeof runCancel;
  runHistory: typeof runHistory;
  runLogs: typeof runLogs;
  runPendingInputsMenu: typeof runPendingInputsMenu;
};

const defaultBuildDeps: BuildDeps = {
  branchPicker,
  confirm,
  isCancel,
  select,
  spinner: createWatchSpinner,
  text,
  password,
  loadCachedBranchHistory,
  loadCachedBranches,
  recordBranchSelection,
  removeCachedBranch,
  pickJob,
  recordRecentJob,
  getJobDisplayName,
  loadJobs,
  resolveJobMatch,
  notifyBuildComplete,
  runCancel,
  runHistory,
  runLogs,
  runPendingInputsMenu,
};

let activeBuildDeps: BuildDeps = defaultBuildDeps;

export function setBuildDepsForTesting(overrides?: Partial<BuildDeps>): void {
  activeBuildDeps = overrides
    ? { ...defaultBuildDeps, ...overrides }
    : defaultBuildDeps;
}

export async function runBuild(options: BuildOptions): Promise<BuildRunResult> {
  assertProtectedMutationAllowed(options.env);
  const deps = activeBuildDeps;
  if (options.json) {
    await runJsonCommand(
      "build",
      async () => {
        validateBuildOptions(options);
        return await runBuildOnce({
          client: options.client,
          env: options.env,
          job: options.job,
          jobUrl: options.jobUrl,
          branch: options.branch,
          customParams: options.customParams,
          defaultBranch: options.defaultBranch ?? false,
          branchParam: normalizeBranchParam(options.branchParam),
          watch: options.watch,
          watchIntervalMs: parseWatchIntervalMs(options.interval),
          structured: true,
        });
      },
      { write: options.write },
    );
    return {};
  }
  validateBuildOptions(options);
  const branchParam = normalizeBranchParam(options.branchParam);
  const watchIntervalMs = parseWatchIntervalMs(options.interval);

  if (options.nonInteractive) {
    await runBuildOnce({
      client: options.client,
      env: options.env,
      job: options.job,
      jobUrl: options.jobUrl,
      branch: options.branch,
      customParams: options.customParams,
      defaultBranch: options.defaultBranch ?? false,
      branchParam,
      watch: options.watch,
      watchIntervalMs,
    });
    return {};
  }

  let job = options.job;
  let jobUrl = options.jobUrl;
  let branch = options.branch;
  let customParams = cloneParams(options.customParams);
  let defaultBranch = false;
  const watchFixed = options.watch;

  while (true) {
    let preBuildSelection;
    try {
      preBuildSelection = await resolveInteractiveBuildSelection({
        client: options.client,
        env: options.env,
        job,
        jobUrl,
        branch,
        customParams,
        defaultBranch,
        branchParam,
      });
    } catch (error) {
      if (
        error instanceof CliError &&
        error.message === "Operation cancelled."
      ) {
        return {};
      }
      throw error;
    }
    const resolvedJobUrl = preBuildSelection.jobUrl;
    const jobLabel = preBuildSelection.jobLabel;
    const matchedFromSearch = preBuildSelection.matchedFromSearch;
    const triggerConfig = resolveBuildTriggerConfig({
      branch: preBuildSelection.branch,
      customParams: preBuildSelection.customParams,
      defaultBranch: preBuildSelection.defaultBranch,
      branchParam,
    });
    const resolvedBranch = triggerConfig.branch;
    const useDefaultBranch = triggerConfig.defaultBranch;
    const resolvedCustomParams = triggerConfig.customParams;
    const params = triggerConfig.params;

    if (matchedFromSearch) {
      printOk(`Selected job: ${jobLabel || resolvedJobUrl}.`);
    }

    let baselineBuildNumber: number | undefined;
    try {
      const lastBuild = await options.client.getLastBuild(resolvedJobUrl);
      baselineBuildNumber = lastBuild?.buildNumber;
    } catch {
      // Best-effort only.
    }

    const result = await options.client.triggerBuild(resolvedJobUrl, params);

    if (resolvedBranch) {
      try {
        await deps.recordBranchSelection({
          env: options.env,
          jobUrl: resolvedJobUrl,
          branch: resolvedBranch,
        });
      } catch {
        // Ignore cache write failures for build success.
      }
    }

    await deps.recordRecentJob({
      env: options.env,
      jobUrl: resolvedJobUrl,
    });

    const displayJob = jobLabel || resolvedJobUrl;
    if (result.buildUrl) {
      printOk(`Build started at ${result.buildUrl}.`);
    } else if (result.queueUrl) {
      const trackingUrl = result.jobUrl || resolvedJobUrl;
      printOk(`Build queued for ${displayJob}. Track at ${trackingUrl}.`);
    } else {
      printOk(`Build triggered for ${displayJob}.`);
    }

    const shouldWatch = await resolveWatchDecision({
      watch: watchFixed,
      env: options.env,
      nonInteractive: false,
    });
    printNonInteractiveBuildTip({
      scriptName: getScriptName(),
      jobUrl: resolvedJobUrl,
      branch: resolvedBranch,
      defaultBranch: useDefaultBranch,
      customParams: resolvedCustomParams,
      sensitiveParameterNames: preBuildSelection.sensitiveParameterNames,
      branchParam,
      watch: shouldWatch,
    });
    let activeBuild: ActiveBuild = {
      buildUrl: result.buildUrl,
      buildNumber: result.buildNumber,
      queueUrl: result.queueUrl,
    };
    if (shouldWatch) {
      const finalStatus = await watchBuildStatus({
        client: options.client,
        env: options.env,
        jobUrl: resolvedJobUrl,
        jobLabel: displayJob,
        buildUrl: activeBuild.buildUrl,
        buildNumber: activeBuild.buildNumber,
        queueUrl: activeBuild.queueUrl,
        baselineBuildNumber,
        intervalMs: watchIntervalMs,
      });
      if (!finalStatus.cancelled && !finalStatus.cancelIssued) {
        await deps.notifyBuildComplete({
          message: formatNotificationMessage({
            jobLabel: displayJob,
            buildNumber: finalStatus.buildNumber,
            result: finalStatus.result,
          }),
        });
        if (finalStatus.result !== "SUCCESS") {
          process.exitCode = exitCodeForBuildResult(finalStatus.result);
        }
      }
    }

    const flowContext: BuildPostContext = {
      env: options.env,
      jobLabel: displayJob,
      returnToCaller: Boolean(options.returnToCaller),
      performAction: async (action): Promise<ActionEffectResult> => {
        if (action === "watch") {
          const finalStatus = await runMenuAction(
            async () =>
              watchBuildStatus({
                client: options.client,
                env: options.env,
                jobUrl: resolvedJobUrl,
                jobLabel: displayJob,
                buildUrl: activeBuild.buildUrl,
                buildNumber: activeBuild.buildNumber,
                queueUrl: activeBuild.queueUrl,
                intervalMs: watchIntervalMs,
              }),
            "action_error",
          );
          if (typeof finalStatus === "string") {
            return finalStatus;
          }
          if (finalStatus.cancelled) {
            return "watch_cancelled";
          }
          if (!finalStatus.cancelIssued) {
            await deps.notifyBuildComplete({
              message: formatNotificationMessage({
                jobLabel: displayJob,
                buildNumber: finalStatus.buildNumber,
                result: finalStatus.result,
              }),
            });
            if (finalStatus.result !== "SUCCESS") {
              process.exitCode = exitCodeForBuildResult(finalStatus.result);
            }
          }
          return "action_ok";
        }

        if (action === "logs") {
          return await runMenuAction(async (): Promise<ActionEffectResult> => {
            await deps.runLogs({
              client: options.client,
              env: options.env,
              buildUrl: activeBuild.buildUrl,
              queueUrl: activeBuild.queueUrl,
              jobUrl:
                !activeBuild.buildUrl && !activeBuild.queueUrl
                  ? resolvedJobUrl
                  : undefined,
              nonInteractive: false,
            });
            return "action_ok";
          }, "action_error");
        }

        if (action === "history") {
          return await runMenuAction(async (): Promise<ActionEffectResult> => {
            const historyResult = await deps.runHistory({
              client: options.client,
              env: options.env,
              jobUrl: resolvedJobUrl,
              nonInteractive: false,
            });
            if (historyResult.activeBuild) {
              activeBuild = {
                buildUrl: historyResult.activeBuild.buildUrl,
                buildNumber: historyResult.activeBuild.buildNumber,
                queueUrl: historyResult.activeBuild.queueUrl,
              };
            }
            return "action_ok";
          }, "action_error");
        }

        if (action === "pending_inputs") {
          return await runMenuAction(async (): Promise<ActionEffectResult> => {
            await deps.runPendingInputsMenu({
              client: options.client,
              env: options.env,
              jobLabel: displayJob,
              jobUrl: resolvedJobUrl,
              buildUrl: activeBuild.buildUrl,
              queueUrl: activeBuild.queueUrl,
            });
            return "action_ok";
          }, "action_error");
        }

        if (action === "cancel") {
          return await runMenuAction(async (): Promise<ActionEffectResult> => {
            const cancelTarget = resolveCancelTarget(activeBuild);
            await deps.runCancel({
              client: options.client,
              env: options.env,
              buildUrl: cancelTarget.buildUrl,
              queueUrl: cancelTarget.queueUrl,
              jobUrl:
                !cancelTarget.buildUrl && !cancelTarget.queueUrl
                  ? resolvedJobUrl
                  : undefined,
              nonInteractive: false,
            });
            return "action_ok";
          }, "action_error");
        }

        if (action === "rerun") {
          const rerunResult = await options.client.triggerBuild(
            resolvedJobUrl,
            params,
          );
          activeBuild = {
            buildUrl: rerunResult.buildUrl,
            buildNumber: rerunResult.buildNumber,
            queueUrl: rerunResult.queueUrl,
          };
          const branchValue = params[branchParam];
          if (branchValue) {
            try {
              await deps.recordBranchSelection({
                env: options.env,
                jobUrl: resolvedJobUrl,
                branch: branchValue,
              });
            } catch {
              // Ignore cache write failures for build success.
            }
          }
          await deps.recordRecentJob({
            env: options.env,
            jobUrl: resolvedJobUrl,
          });
          if (rerunResult.buildUrl) {
            printOk(`Build started at ${rerunResult.buildUrl}.`);
          } else if (rerunResult.queueUrl) {
            printOk(`Build queued for ${displayJob}.`);
          } else {
            printOk(`Build triggered for ${displayJob}.`);
          }
          const tipParams = splitParamsForTip({
            params,
            branchParam,
          });
          printNonInteractiveBuildTip({
            scriptName: getScriptName(),
            jobUrl: resolvedJobUrl,
            branch: tipParams.branch,
            defaultBranch: tipParams.defaultBranch,
            customParams: tipParams.customParams,
            sensitiveParameterNames: rerunSensitiveNames(
              preBuildSelection.sensitiveParameterNames,
              params,
            ),
            branchParam,
          });
          return "action_ok";
        }

        if (action === "rerun_last") {
          const rerun = await rerunLastBuildForJob({
            client: options.client,
            env: options.env,
            jobUrl: resolvedJobUrl,
            jobLabel: displayJob,
          });
          activeBuild = {
            buildUrl: rerun.result.buildUrl,
            buildNumber: rerun.result.buildNumber,
            queueUrl: rerun.result.queueUrl,
          };
          printRerunResult({
            jobLabel: displayJob,
            jobUrl: resolvedJobUrl,
            source: "last build",
            rerun,
          });
          const tipParams = splitParamsForTip({
            params: rerun.params,
            branchParam,
          });
          printNonInteractiveBuildTip({
            scriptName: getScriptName(),
            jobUrl: resolvedJobUrl,
            branch: tipParams.branch,
            defaultBranch: tipParams.defaultBranch,
            customParams: tipParams.customParams,
            sensitiveParameterNames: rerunSensitiveNames(
              preBuildSelection.sensitiveParameterNames,
              rerun.params,
            ),
            branchParam,
          });
          return "action_ok";
        }

        return "action_error";
      },
    };

    const postBuildResult = await runFlow({
      definition: flows.buildPost,
      handlers: buildFlowHandlers,
      prompts: {
        confirm: deps.confirm,
        isCancel: deps.isCancel,
        select: deps.select,
        text: deps.text,
      },
      context: flowContext,
    });

    if (postBuildResult.terminal === "repeat") {
      job = undefined;
      jobUrl = undefined;
      branch = undefined;
      customParams = {};
      defaultBranch = false;
      continue;
    }
    if (postBuildResult.terminal === "return_to_caller_root") {
      return { rootRequested: true };
    }
    if (postBuildResult.terminal === "return_to_caller") {
      return { rootRequested: false };
    }
    if (postBuildResult.terminal === "exit_command") {
      return {};
    }

    return {};
  }
}

async function runBuildOnce(options: {
  client: JenkinsClient;
  env: EnvConfig;
  job?: string;
  jobUrl?: string;
  branch?: string;
  customParams?: Record<string, string>;
  defaultBranch: boolean;
  branchParam: string;
  watch?: boolean;
  watchIntervalMs?: number;
  structured?: boolean;
}): Promise<JsonBuildReceipt> {
  const deps = activeBuildDeps;
  const { jobUrl, jobLabel, matchedFromSearch } = await resolveJobTarget({
    client: options.client,
    env: options.env,
    job: options.job,
    jobUrl: options.jobUrl,
    nonInteractive: true,
  });

  if (matchedFromSearch && !options.structured) {
    printOk(`Selected job: ${jobLabel || jobUrl}.`);
  }

  const branch = await resolveBranchValue({
    env: options.env,
    jobUrl,
    branch: options.branch,
    defaultBranch: options.defaultBranch,
    nonInteractive: true,
  });

  const triggerConfig = resolveBuildTriggerConfig({
    branch,
    customParams: options.customParams,
    defaultBranch: options.defaultBranch,
    branchParam: options.branchParam,
  });

  let params = triggerConfig.params;
  let definitions: JobParameterDefinition[] | undefined;
  try {
    definitions = await options.client.getJobParameterDefinitions(jobUrl);
  } catch (error) {
    if (error instanceof CliError && error.code === "JENKINS_AUTH_ERROR") {
      throw error;
    }
    if (!options.structured) {
      printHint(
        "Could not discover job parameters; continuing with the supplied parameters.",
      );
    }
  }
  if (definitions?.length && Object.keys(params).length > 0) {
    const validated = validateBuildParameters(definitions, params);
    params = validated.params;
    for (const name of validated.unknownNames) {
      if (!options.structured) {
        printHint(
          `Parameter "${name}" was not present in discovered Jenkins metadata; sending it unchanged.`,
        );
      }
    }
  }

  let baselineBuildNumber: number | undefined;
  try {
    const lastBuild = await options.client.getLastBuild(jobUrl);
    baselineBuildNumber = lastBuild?.buildNumber;
  } catch {
    // Best-effort only.
  }

  const result = await options.client.triggerBuild(jobUrl, params);

  if (triggerConfig.branch) {
    try {
      await deps.recordBranchSelection({
        env: options.env,
        jobUrl,
        branch: triggerConfig.branch,
      });
    } catch {
      // Ignore cache write failures for build success.
    }
  }

  await deps.recordRecentJob({
    env: options.env,
    jobUrl,
  });

  const displayJob = jobLabel || jobUrl;
  const receiptJobUrl = canonicalJobUrl(result.jobUrl ?? jobUrl);
  if (!options.structured) {
    if (result.buildUrl) {
      printOk(`Build started at ${result.buildUrl}.`);
    } else if (result.queueUrl) {
      const trackingUrl = result.jobUrl || jobUrl;
      printOk(`Build queued for ${displayJob}. Track at ${trackingUrl}.`);
    } else {
      printOk(`Build triggered for ${displayJob}.`);
    }
  }

  const shouldWatch = await resolveWatchDecision({
    watch: options.watch,
    env: options.env,
    nonInteractive: true,
  });
  if (shouldWatch) {
    const finalStatus = options.structured
      ? await watchBuildStatusStructured({
          client: options.client,
          jobUrl,
          buildUrl: result.buildUrl,
          buildNumber: result.buildNumber,
          queueUrl: result.queueUrl,
          baselineBuildNumber,
          intervalMs: options.watchIntervalMs,
        })
      : await watchBuildStatus({
          client: options.client,
          env: options.env,
          jobUrl,
          jobLabel: displayJob,
          buildUrl: result.buildUrl,
          buildNumber: result.buildNumber,
          queueUrl: result.queueUrl,
          nonInteractive: true,
          baselineBuildNumber,
          intervalMs: options.watchIntervalMs,
        });
    if (finalStatus.cancelled) {
      return {
        job: displayJob,
        jobUrl: receiptJobUrl,
        queueUrl: result.queueUrl,
        queueId: result.queueId,
        buildUrl: result.buildUrl,
        buildNumber: finalStatus.buildNumber ?? result.buildNumber,
        queued: Boolean(result.queueUrl && !result.buildUrl),
        result: finalStatus.result,
      };
    }
    if (!finalStatus.cancelIssued) {
      await deps.notifyBuildComplete({
        message: formatNotificationMessage({
          jobLabel: displayJob,
          buildNumber: finalStatus.buildNumber,
          result: finalStatus.result,
        }),
      });
      if (finalStatus.result !== "SUCCESS") {
        process.exitCode = exitCodeForBuildResult(finalStatus.result);
      }
    }
    return {
      job: displayJob,
      jobUrl: receiptJobUrl,
      queueUrl: result.queueUrl,
      queueId: result.queueId,
      buildUrl: finalStatus.buildUrl ?? result.buildUrl,
      buildNumber: finalStatus.buildNumber ?? result.buildNumber,
      queued: false,
      result: finalStatus.result,
    };
  }
  return {
    job: displayJob,
    jobUrl: receiptJobUrl,
    queueUrl: result.queueUrl,
    queueId: result.queueId,
    buildUrl: result.buildUrl,
    buildNumber: result.buildNumber,
    queued: Boolean(result.queueUrl && !result.buildUrl),
  };
}

async function watchBuildStatusStructured(options: {
  client: JenkinsClient;
  jobUrl: string;
  buildUrl?: string;
  buildNumber?: number;
  queueUrl?: string;
  baselineBuildNumber?: number;
  nonInteractive?: boolean;
  intervalMs?: number;
}): Promise<{
  result: string;
  buildNumber?: number;
  buildUrl?: string;
  cancelled?: boolean;
  cancelIssued?: boolean;
}> {
  let buildUrl = options.buildUrl;
  let buildNumber = options.buildNumber;
  let queueUrl = options.queueUrl;
  let completedPolls = 0;
  const outage = trackJenkinsOutage({
    intervalMs: options.intervalMs,
    report: printWarning,
  });
  while (true) {
    try {
      if (!buildUrl && queueUrl) {
        const queued = await options.client.getQueueBuild(queueUrl);
        if (queued?.buildUrl) {
          buildUrl = queued.buildUrl;
          buildNumber = queued.buildNumber;
        } else if (queued?.cancelled) {
          outage.recovered();
          return { result: "ABORTED", buildNumber };
        } else if (!queued) {
          // The job's build is only a fallback once the queue item is gone.
          queueUrl = undefined;
        }
      }
      if (buildUrl) {
        const status = await options.client.getBuildStatus(buildUrl);
        if (!status.building) {
          outage.recovered();
          return {
            result: status.result ?? "UNKNOWN",
            buildNumber: status.buildNumber ?? buildNumber,
            buildUrl: status.buildUrl ?? buildUrl,
          };
        }
      } else if (!queueUrl) {
        const watched = await findWatchedBuild(
          options.client,
          options.jobUrl,
          options.baselineBuildNumber,
        );
        if (watched) {
          buildNumber = watched.buildNumber;
          buildUrl = watched.buildUrl;
          if (!watched.building) {
            outage.recovered();
            return {
              result: watched.result ?? "UNKNOWN",
              buildNumber,
              buildUrl,
            };
          }
        }
      }
    } catch (error) {
      await Bun.sleep(outage.retryDelayMs(error));
      continue;
    }
    outage.recovered();
    await Bun.sleep(nextWatchPollMs(completedPolls++, options.intervalMs));
  }
}

function validateBuildOptions(options: BuildOptions): void {
  if (options.job && options.jobUrl) {
    throw new CliError(
      "Provide either --job or --job-url, not both.",
      ["Remove one of the flags and try again."],
      "INVALID_USAGE",
    );
  }

  const hasCustomParams = hasParams(options.customParams);

  if (options.branch && options.defaultBranch) {
    throw new CliError(
      "Use either --branch or --without-params, not both.",
      ["Remove one of the flags and try again."],
      "INVALID_USAGE",
    );
  }

  if (hasCustomParams && options.defaultBranch) {
    throw new CliError(
      "Use either --param or --without-params, not both.",
      ["Remove one of the flags and try again."],
      "INVALID_USAGE",
    );
  }
}

function resolveCancelTarget(activeBuild: {
  buildUrl?: string;
  queueUrl?: string;
}): { buildUrl?: string; queueUrl?: string } {
  const buildUrl = activeBuild.buildUrl?.trim() ?? "";
  if (buildUrl) {
    return { buildUrl };
  }
  const queueUrl = activeBuild.queueUrl?.trim() ?? "";
  if (queueUrl) {
    return { queueUrl };
  }
  return {};
}

/**
 * A rerun tip redacts what the selection marked sensitive and, since the last
 * build's parameters may not be the selection's, any name that looks secret.
 */
function rerunSensitiveNames(
  selectionNames: Set<string>,
  params: Record<string, string>,
): Set<string> {
  const names = new Set(selectionNames);
  for (const name of Object.keys(params)) {
    if (isLikelySensitiveParameterName(name)) {
      names.add(name);
    }
  }
  return names;
}

function printNonInteractiveBuildTip(options: {
  scriptName: string;
  jobUrl: string;
  branch?: string;
  defaultBranch: boolean;
  customParams?: Record<string, string>;
  sensitiveParameterNames?: Set<string>;
  branchParam: string;
  watch?: boolean;
}): void {
  const rerunCommand = formatNonInteractiveBuildCommand(options);
  printOk("TIP: Non-interactive equivalent:");
  printLine(rerunCommand);
}

function formatNonInteractiveBuildCommand(options: {
  scriptName: string;
  jobUrl: string;
  branch?: string;
  defaultBranch: boolean;
  customParams?: Record<string, string>;
  sensitiveParameterNames?: Set<string>;
  branchParam: string;
  watch?: boolean;
}): string {
  const parts: string[] = [
    options.scriptName,
    "build",
    CLI_FLAGS.NON_INTERACTIVE,
    "--job-url",
    shellEscape(options.jobUrl),
  ];

  const trimmedBranch = options.branch?.trim();
  if (options.defaultBranch || !trimmedBranch) {
    if (!hasParams(options.customParams)) {
      parts.push("--without-params");
    }
  } else {
    // A job may define its branch parameter as a password.
    const renderedBranch = options.sensitiveParameterNames?.has(
      options.branchParam,
    )
      ? "<redacted>"
      : trimmedBranch;
    parts.push("--branch", shellEscape(renderedBranch));
    if (options.branchParam && options.branchParam !== "BRANCH") {
      parts.push("--branch-param", shellEscape(options.branchParam));
    }
  }

  const customEntries = Object.entries(options.customParams ?? {}).toSorted(
    ([left], [right]) => left.localeCompare(right),
  );
  for (const [key, value] of customEntries) {
    const renderedValue = options.sensitiveParameterNames?.has(key)
      ? "<redacted>"
      : value;
    parts.push("--param", shellEscape(`${key}=${renderedValue}`));
  }

  if (options.watch) {
    parts.push("--watch");
  }

  return parts.join(" ");
}

function normalizeBranchParam(value?: string): string {
  const branchParam = (value || "BRANCH").trim();
  if (!branchParam) {
    throw new CliError(
      "Invalid --branch-param value.",
      ["Provide a non-empty parameter name (e.g., BRANCH)."],
      "INVALID_USAGE",
    );
  }
  return branchParam;
}

function resolveBuildTriggerConfig(options: {
  branch?: string;
  customParams?: Record<string, string>;
  defaultBranch: boolean;
  branchParam: string;
}): {
  branch: string;
  customParams: Record<string, string>;
  defaultBranch: boolean;
  params: Record<string, string>;
} {
  const branch = options.branch?.trim() ?? "";
  const customParams = cloneParams(options.customParams);
  const hasCustom = hasParams(customParams);

  if (options.defaultBranch) {
    if (branch) {
      throw new CliError(
        "Use either --branch or --without-params, not both.",
        ["Remove one of the flags and try again."],
        "INVALID_USAGE",
      );
    }
    if (hasCustom) {
      throw new CliError(
        "Use either --param or --without-params, not both.",
        ["Remove one of the flags and try again."],
        "INVALID_USAGE",
      );
    }
    return {
      branch: "",
      customParams: {},
      defaultBranch: true,
      params: {},
    };
  }

  const params = { ...customParams };
  if (branch) {
    if (Object.prototype.hasOwnProperty.call(params, options.branchParam)) {
      throw new CliError(
        `Parameter key "${options.branchParam}" conflicts with --branch.`,
        [`Remove --param ${options.branchParam}=... or omit --branch.`],
        "INVALID_USAGE",
      );
    }
    params[options.branchParam] = branch;
  }

  const isWithoutParams = !branch && !hasParams(customParams);

  return {
    branch,
    customParams,
    defaultBranch: isWithoutParams,
    params: isWithoutParams ? {} : params,
  };
}

function splitParamsForTip(options: {
  params: Record<string, string>;
  branchParam: string;
}): {
  branch?: string;
  customParams: Record<string, string>;
  defaultBranch: boolean;
} {
  const customParams = cloneParams(options.params);
  const hasBranch = Object.prototype.hasOwnProperty.call(
    customParams,
    options.branchParam,
  );
  const branch = hasBranch ? customParams[options.branchParam] : undefined;
  if (hasBranch) {
    delete customParams[options.branchParam];
  }

  return {
    branch,
    customParams,
    defaultBranch: !hasBranch && !hasParams(customParams),
  };
}

function cloneParams(value?: Record<string, string>): Record<string, string> {
  if (!value) {
    return {};
  }
  const result: Record<string, string> = {};
  for (const [rawKey, rawValue] of Object.entries(value)) {
    const key = rawKey.trim();
    if (!key) {
      continue;
    }
    result[key] = rawValue;
  }
  return result;
}

function hasParams(value?: Record<string, string>): boolean {
  return Object.keys(value ?? {}).length > 0;
}

async function resolveWatchDecision(options: {
  watch?: boolean;
  env: EnvConfig;
  nonInteractive: boolean;
}): Promise<boolean> {
  const deps = activeBuildDeps;
  if (typeof options.watch === "boolean") {
    return options.watch;
  }
  if (options.nonInteractive) {
    return false;
  }
  const response = await deps.confirm({
    message: "Watch build status until completion?",
    initialValue: true,
  });
  if (deps.isCancel(response)) {
    throw new CliError("Operation cancelled.", [], "OPERATION_CANCELLED");
  }
  return Boolean(response);
}

async function watchBuildStatus(options: {
  client: JenkinsClient;
  env: EnvConfig;
  jobUrl: string;
  jobLabel: string;
  buildUrl?: string;
  buildNumber?: number;
  queueUrl?: string;
  baselineBuildNumber?: number;
  nonInteractive?: boolean;
  intervalMs?: number;
}): Promise<{
  result: string;
  buildNumber?: number;
  buildUrl?: string;
  cancelled?: boolean;
  cancelIssued?: boolean;
}> {
  const deps = activeBuildDeps;
  let completedPolls = 0;

  const useSpinner = Boolean(process.stdout.isTTY) && !options.nonInteractive;
  const statusSpinner = useSpinner ? deps.spinner() : null;
  const cancelSignal = createWatchControlSignal();
  const watchStartMs = Date.now();
  const watchPrompt = cancelSignal
    ? `Watching ${options.jobLabel} (press Esc to stop, c to cancel)`
    : `Watching ${options.jobLabel}`;
  if (cancelSignal) {
    printHint("Controls: Esc stops watching. Press c to cancel the build.");
  }
  let cancelIssued = false;
  if (statusSpinner) {
    statusSpinner.start(watchPrompt);
  }
  const outage = trackJenkinsOutage({
    intervalMs: options.intervalMs,
    report: (message) => {
      if (statusSpinner) {
        persistWatchMessage({ spinner: statusSpinner, watchPrompt, message });
      } else {
        printWarning(message);
      }
    },
  });

  let buildUrl = options.buildUrl;
  let buildNumber = options.buildNumber;
  let queueUrl = options.queueUrl;

  let baselineBuildNumber = options.baselineBuildNumber;
  let knownTotalStages = await getKnownStageTotal({
    env: options.env,
    jobUrl: options.jobUrl,
    buildUrl,
  });

  try {
    if (!buildUrl && baselineBuildNumber === undefined) {
      const lastBuild = await options.client.getLastBuild(options.jobUrl);
      baselineBuildNumber = lastBuild?.buildNumber;
      // A queued build has not started, so a running build is never it.
      if (lastBuild?.building && !queueUrl) {
        buildUrl = lastBuild.buildUrl;
        buildNumber = lastBuild.buildNumber;
      }
    }

    while (true) {
      const watchAction = cancelSignal?.getAction();
      if (watchAction === "stop") {
        if (statusSpinner) {
          statusSpinner.stop("Watch stopped.");
        }
        return { result: "CANCELLED", buildNumber, cancelled: true };
      }
      if (watchAction === "cancel" && cancelSignal) {
        cancelSignal.clearAction();
        try {
          const cancelResult = await requestCancellationForWatchTarget({
            client: options.client,
            env: options.env,
            jobUrl: options.jobUrl,
            buildUrl,
            queueUrl,
          });
          cancelIssued = true;
          if (cancelResult.kind === "build") {
            buildUrl = cancelResult.buildUrl;
            buildNumber = cancelResult.buildNumber ?? buildNumber;
            queueUrl = undefined;
            persistWatchMessage({
              spinner: statusSpinner,
              watchPrompt,
              message: cancelResult.message,
            });
            continue;
          }
          persistWatchMessage({
            spinner: statusSpinner,
            watchPrompt,
            message: cancelResult.message,
          });
          return {
            result: "ABORTED",
            buildNumber,
            cancelIssued: true,
          };
        } catch (error) {
          if (statusSpinner) {
            statusSpinner.stop("Cancel failed.");
          }
          handleCliError(error);
          if (statusSpinner) {
            statusSpinner.start(watchPrompt);
          }
        }
      }

      try {
        if (buildUrl) {
          const status = await options.client.getBuildStatus(buildUrl);
          outage.recovered();
          const result = status.building
            ? "RUNNING"
            : status.result || "UNKNOWN";
          const details = toStatusDetails(status, { knownTotalStages });
          const message = formatWatchMessage({
            jobLabel: options.jobLabel,
            buildNumber: status.buildNumber ?? buildNumber,
            result,
            details,
          });
          emitWatchMessage({ spinner: statusSpinner, message });
          if (!status.building) {
            if (statusSpinner) {
              statusSpinner.stop("Build completed.");
            }
            const summary = formatCompletionSummary({
              jobLabel: options.jobLabel,
              buildNumber: status.buildNumber ?? buildNumber,
              result,
            });
            const url = status.buildUrl || buildUrl;
            if (result === "SUCCESS") {
              await persistKnownTotalStages({
                env: options.env,
                jobUrl: options.jobUrl,
                buildUrl: url,
                stages: status.stages,
                jobLabel: options.jobLabel,
              });
            }
            const detailsText = formatStatusDetails(details, url);
            printOk(detailsText ? `${summary}\n${detailsText}` : summary);
            return {
              result,
              buildNumber: status.buildNumber ?? buildNumber,
              cancelIssued,
            };
          }
        } else if (queueUrl) {
          const queueItem = await options.client.getQueueBuild(queueUrl);
          if (queueItem?.buildUrl) {
            buildUrl = queueItem.buildUrl;
            buildNumber = queueItem.buildNumber;
            if (knownTotalStages === undefined) {
              knownTotalStages = await getKnownStageTotal({
                env: options.env,
                jobUrl: options.jobUrl,
                buildUrl,
              });
            }
            continue;
          }
          if (queueItem?.cancelled) {
            const message = `Queue item for ${options.jobLabel} was cancelled before it started.`;
            if (statusSpinner) {
              statusSpinner.error(message);
            } else {
              printError(message);
            }
            return { result: "ABORTED", buildNumber };
          }
          // The job's build is only a fallback once the queue item is gone.
          if (!queueItem) {
            const watched = await findWatchedBuild(
              options.client,
              options.jobUrl,
              baselineBuildNumber,
            );
            if (watched) {
              queueUrl = undefined;
              buildNumber = watched.buildNumber;
              buildUrl = watched.buildUrl;
              continue;
            }
          }
          const elapsedMs = Date.now() - watchStartMs;
          emitWatchMessage({
            spinner: statusSpinner,
            message: formatQueueMessage({
              jobLabel: options.jobLabel,
              elapsedMs,
            }),
          });
        } else {
          const watched = await findWatchedBuild(
            options.client,
            options.jobUrl,
            baselineBuildNumber,
          );
          // Once the build is known, the build-URL branch reports its status.
          if (watched) {
            buildNumber = watched.buildNumber;
            buildUrl = watched.buildUrl;
            continue;
          }
          const elapsedMs = Date.now() - watchStartMs;
          emitWatchMessage({
            spinner: statusSpinner,
            message: formatPendingMessage({
              jobLabel: options.jobLabel,
              elapsedMs,
            }),
          });
        }
      } catch (error) {
        await waitForPollIntervalOrCancel(
          outage.retryDelayMs(error),
          cancelSignal,
        );
        continue;
      }
      outage.recovered();

      await waitForPollIntervalOrCancel(
        nextWatchPollMs(completedPolls++, options.intervalMs),
        cancelSignal,
      );
    }
  } catch (error) {
    if (statusSpinner) {
      statusSpinner.error("Watch failed.");
    }
    throw error;
  } finally {
    cancelSignal?.cleanup();
  }
}

function formatWatchMessage(options: {
  jobLabel: string;
  buildNumber?: number;
  result: string;
  details: StatusDetails;
}): string {
  const compact = formatCompactStatus({
    buildNumber: options.buildNumber,
    result: options.result,
    status: options.details,
  });
  return `${options.jobLabel}: ${compact}`;
}

function formatQueueMessage(options: {
  jobLabel: string;
  elapsedMs: number;
}): string {
  return `${options.jobLabel}: Queued | Waiting for executor | Elapsed: ${formatDuration(
    options.elapsedMs,
  )}`;
}

function formatPendingMessage(options: {
  jobLabel: string;
  elapsedMs: number;
}): string {
  return `${options.jobLabel}: Waiting for build to start | Elapsed: ${formatDuration(
    options.elapsedMs,
  )}`;
}

function formatCompletionSummary(options: {
  jobLabel: string;
  buildNumber?: number;
  result: string;
}): string {
  if (typeof options.buildNumber === "number") {
    return formatStatusSummary({
      jobLabel: options.jobLabel,
      buildNumber: options.buildNumber,
      result: options.result,
    });
  }
  return `Build for ${options.jobLabel} completed: ${options.result}`;
}

function formatNotificationMessage(options: {
  jobLabel: string;
  buildNumber?: number;
  result: string;
}): string {
  const base =
    typeof options.buildNumber === "number"
      ? `Build #${options.buildNumber} ${options.result}`
      : `Build ${options.result}`;
  return options.jobLabel ? `${base} (${options.jobLabel})` : base;
}

async function resolveInteractiveBuildSelection(options: {
  client: JenkinsClient;
  env: EnvConfig;
  job?: string;
  jobUrl?: string;
  branch?: string;
  customParams?: Record<string, string>;
  defaultBranch: boolean;
  branchParam: string;
}): Promise<{
  jobUrl: string;
  jobLabel: string;
  matchedFromSearch: boolean;
  branch: string;
  customParams: Record<string, string>;
  defaultBranch: boolean;
  sensitiveParameterNames: Set<string>;
  parameterDefinitions?: JobParameterDefinition[];
}> {
  const deps = activeBuildDeps;
  const providedUrl = normalizeOptionalJobUrl(options.jobUrl);
  if (providedUrl) {
    ensureValidUrl(providedUrl, "job-url");
  }

  const query = options.job?.trim() ?? "";
  let jobs: Awaited<ReturnType<typeof defaultBuildDeps.loadJobs>> = [];
  let selectedJobLabel = providedUrl;

  if (!providedUrl) {
    jobs = await deps.loadJobs({
      client: options.client,
      env: options.env,
    });

    if (jobs.length === 0) {
      throw new CliError(
        "No jobs found in cache.",
        ["Run `jenkins-cli list --refresh` to fetch jobs from Jenkins."],
        "JOB_CACHE_EMPTY",
      );
    }
  }

  let context: BuildPreContext;
  context = {
    env: options.env,
    jobs,
    jobSelectionLocked: Boolean(providedUrl),
    initialQuery: query || undefined,
    selectedJobUrl: providedUrl,
    selectedJobLabel,
    pickJob: deps.pickJob,
    branchParam: options.branchParam,
    branch: options.branch,
    customParams: cloneParams(options.customParams),
    defaultBranch: options.defaultBranch,
    parameterMode: options.defaultBranch
      ? "without"
      : options.branch
        ? "branch"
        : hasParams(options.customParams)
          ? "custom"
          : undefined,
    buildModePrompted: false,
    branchChoices: [],
    removableBranches: [],
    lastAddedCustomParamKey: undefined,
    sensitiveParameterNames: new Set<string>(),
    discoverParameters: async (jobUrl) =>
      await options.client.getJobParameterDefinitions(jobUrl),
    configureDiscoveredParameters: async (definitions) =>
      await promptForDiscoveredParameters({
        definitions,
        branchParam: options.branchParam,
        branch: context.branch,
        customParams: context.customParams,
        deps: {
          text: deps.text,
          password: deps.password,
          confirm: deps.confirm,
          select: deps.select,
          isCancel: deps.isCancel,
          writeLine: printLine,
        },
        selectBranch: async () =>
          await resolveBranchValue({
            env: options.env,
            jobUrl: context.selectedJobUrl ?? "",
            nonInteractive: false,
          }),
      }),
  };

  const result = await runFlow({
    definition: flows.buildPre,
    handlers: buildPreFlowHandlers,
    prompts: {
      branchPicker: deps.branchPicker,
      confirm: deps.confirm,
      isCancel: deps.isCancel,
      select: deps.select,
      text: deps.text,
    },
    context,
    ...(providedUrl ? { startStateId: "prepare_branch" } : {}),
  });

  if (result.terminal === "exit_command") {
    throw new CliError("Operation cancelled.", [], "OPERATION_CANCELLED");
  }

  if (result.terminal !== "complete") {
    throw new Error(
      `Unexpected terminal "${result.terminal}" from build pre flow.`,
    );
  }

  if (context.defaultBranch && context.parameterDefinitions?.length) {
    const defaults = defaultsForDefinitions(context.parameterDefinitions);
    const sensitiveNames = new Set(
      context.parameterDefinitions
        .filter((definition) => definition.sensitive)
        .map((definition) => definition.name),
    );
    for (const definition of context.parameterDefinitions) {
      if (!Object.hasOwn(defaults, definition.name)) {
        defaults[definition.name] = definition.sensitive
          ? "<redacted>"
          : "<Jenkins default>";
      }
    }
    printParameterSummary({
      definitions: context.parameterDefinitions,
      params: defaults,
      sensitiveNames,
      writeLine: printLine,
    });
  }

  const selectedJobUrl = normalizeOptionalJobUrl(context.selectedJobUrl);
  if (!selectedJobUrl) {
    throw new CliError("Job name is required.", [], "INVALID_USAGE");
  }

  const matchedFromSearch =
    !providedUrl || !areSameJobUrls(selectedJobUrl, providedUrl);
  const sensitiveParameterNames = new Set(
    context.sensitiveParameterNames ?? [],
  );
  for (const name of Object.keys(context.customParams)) {
    if (isLikelySensitiveParameterName(name)) {
      sensitiveParameterNames.add(name);
    }
  }

  return {
    jobUrl: selectedJobUrl,
    jobLabel: context.selectedJobLabel || selectedJobUrl,
    matchedFromSearch,
    branch: context.branch?.trim() ?? "",
    customParams: cloneParams(context.customParams),
    defaultBranch: context.defaultBranch,
    sensitiveParameterNames,
    parameterDefinitions: context.parameterDefinitions,
  };
}

async function resolveJobTarget(options: {
  client: JenkinsClient;
  env: EnvConfig;
  job?: string;
  jobUrl?: string;
  nonInteractive: boolean;
}): Promise<{ jobUrl: string; jobLabel: string; matchedFromSearch: boolean }> {
  const deps = activeBuildDeps;
  const providedUrl = normalizeOptionalJobUrl(options.jobUrl);
  if (providedUrl) {
    ensureValidUrl(providedUrl, "job-url");
    return {
      jobUrl: providedUrl,
      jobLabel: providedUrl,
      matchedFromSearch: false,
    };
  }

  const jobs = await deps.loadJobs({
    client: options.client,
    env: options.env,
  });

  if (jobs.length === 0) {
    throw new CliError(
      "No jobs found in cache.",
      ["Run `jenkins-cli list --refresh` to fetch jobs from Jenkins."],
      "JOB_CACHE_EMPTY",
    );
  }

  const query = options.job?.trim() ?? "";
  if (!query) {
    throw new CliError(
      "Missing required --job.",
      ["Pass --job <name> or use --job-url <url>."],
      "INVALID_USAGE",
    );
  }

  const selectedJob = await deps.resolveJobMatch({ query, jobs });

  return {
    jobUrl: selectedJob.url,
    jobLabel: deps.getJobDisplayName(selectedJob),
    matchedFromSearch: true,
  };
}

async function resolveBranchValue(options: {
  env: EnvConfig;
  jobUrl: string;
  branch?: string;
  defaultBranch?: boolean;
  nonInteractive?: boolean;
}): Promise<string> {
  const deps = activeBuildDeps;
  let branch = options.branch?.trim() ?? "";
  if (options.defaultBranch || branch) {
    return branch;
  }
  if (options.nonInteractive) {
    return "";
  }
  const cachedBranches = await deps.loadCachedBranches({
    env: options.env,
    jobUrl: options.jobUrl,
  });
  if (cachedBranches.length > 0) {
    const removableBranches = await deps.loadCachedBranchHistory({
      env: options.env,
      jobUrl: options.jobUrl,
    });
    return await promptForBranchSelection({
      env: options.env,
      jobUrl: options.jobUrl,
      choices: cachedBranches,
      removableBranches,
    });
  }

  return await promptForBranchEntry();
}

async function promptForBranchSelection(options: {
  env: EnvConfig;
  jobUrl: string;
  choices: string[];
  removableBranches: string[];
}): Promise<string> {
  const deps = activeBuildDeps;
  let choices = dedupeCaseInsensitive(options.choices);
  let removableBranches = dedupeCaseInsensitive(options.removableBranches);

  while (true) {
    const pickerOptions = [
      ...choices.map((choice) => ({
        value: choice,
        label: choice,
      })),
      ...(removableBranches.length > 0
        ? [{ value: BRANCH_REMOVE_VALUE, label: "Remove cached branch" }]
        : []),
    ];
    const response = await deps.branchPicker({
      message: "Branch name",
      options: pickerOptions,
      placeholder: "e.g. main",
    });

    if (deps.isCancel(response)) {
      throw new CliError("Operation cancelled.", [], "OPERATION_CANCELLED");
    }

    if (response === BRANCH_REMOVE_VALUE) {
      const toRemove = await promptForBranchRemoval(removableBranches);
      const removed = await deps.removeCachedBranch({
        env: options.env,
        jobUrl: options.jobUrl,
        branch: toRemove,
      });
      if (removed) {
        removableBranches = removeBranch(removableBranches, toRemove);
        choices = removeBranch(choices, toRemove);
      }
      continue;
    }

    const branch = String(response).trim();
    if (branch) {
      return branch;
    }
  }
}

async function promptForBranchRemoval(
  removableBranches: string[],
): Promise<string> {
  const deps = activeBuildDeps;
  const response = await deps.select({
    message: "Remove cached branch",
    options: removableBranches.map((branch) => ({
      value: branch,
      label: branch,
    })),
  });
  if (deps.isCancel(response)) {
    throw new CliError("Operation cancelled.", [], "OPERATION_CANCELLED");
  }
  return String(response).trim();
}

async function promptForBranchEntry(): Promise<string> {
  const deps = activeBuildDeps;
  const response = await deps.text({
    message: "Branch name",
    placeholder: "e.g. main",
  });
  if (deps.isCancel(response)) {
    throw new CliError("Operation cancelled.", [], "OPERATION_CANCELLED");
  }
  return String(response).trim();
}
