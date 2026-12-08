import { CliError } from "./cli";

type FilteredLog = {
  text: string;
  skippedBytes: number;
};

type LogLineTransformOptions = {
  plain: boolean;
  noTimestamps: boolean;
};

const ESC = "\u001b";
const CONCEALED_JENKINS_METADATA = new RegExp(
  `${ESC}\\[8mha:/{4}.*?${ESC}\\[0m`,
  "g",
);
// Covers bracketed ISO-8601 stamps and Timestamper's default [HH:mm:ss] form,
// with up to two separator spaces.
const LOG_TIMESTAMP_PREFIX =
  /^\[(?:\d{4}-\d{2}-\d{2}T)?\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?\] {0,2}/;

export function parseSinceCutoff(value: string, nowMs: number): number {
  const input = value.trim();
  const duration = input.match(/^(\d+)(ms|s|m|h|d)$/i);
  if (duration) {
    const amount = Number(duration[1]);
    const multipliers: Record<string, number> = {
      ms: 1,
      s: 1_000,
      m: 60_000,
      h: 3_600_000,
      d: 86_400_000,
    };
    return nowMs - amount * multipliers[duration[2]!.toLowerCase()]!;
  }

  const timestamp = Date.parse(input);
  if (!Number.isFinite(timestamp)) {
    throw new CliError(
      `Invalid --since value "${input}".`,
      [
        "Use a duration like 30m or an ISO-8601 timestamp like 2026-08-01T12:00:00Z.",
      ],
      "INVALID_USAGE",
    );
  }
  return timestamp;
}

export function filterTimestampedLog(
  timestampedText: string,
  cutoffMs: number,
): FilteredLog {
  const output: string[] = [];
  let timestampCount = 0;
  for (const line of splitLogLines(timestampedText)) {
    const withoutEnding = line.replace(/(?:\r\n|\n|\r)$/, "");
    const ending = line.slice(withoutEnding.length);
    const match = withoutEnding.match(
      /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}(?:Z|[+-]\d{2}:\d{2}))  (.*)$/,
    );
    if (!match) {
      continue;
    }
    timestampCount++;
    const timestamp = Date.parse(match[1]!);
    if (!Number.isFinite(timestamp)) {
      throw timestampCapabilityError(
        "Jenkins returned timestamp metadata in an unsupported format.",
      );
    }
    if (timestamp >= cutoffMs) {
      output.push(`${match[2] ?? ""}${ending || "\n"}`);
    }
  }
  if (timestampCount === 0) {
    throw timestampCapabilityError(
      "Jenkins did not expose timestamps for any log lines in this build.",
    );
  }
  return { text: output.join(""), skippedBytes: 0 };
}

export function tailLogLines(text: string, count: number): FilteredLog {
  if (!Number.isSafeInteger(count) || count <= 0) {
    throw new CliError(
      "Invalid --tail value.",
      ["Provide a positive integer number of lines, for example --tail 100."],
      "INVALID_USAGE",
    );
  }
  const tail = text.slice(Math.max(0, lastLinesStart(text, count)));
  return {
    text: tail,
    skippedBytes: Buffer.byteLength(text) - Buffer.byteLength(tail),
  };
}

// Scans back from the end with the same line endings as splitLogLines, so
// only the kept lines are visited. Returns -1 when fewer than `count` lines
// start after a line break.
function lastLinesStart(text: string, count: number): number {
  let found = 0;
  // A break in the last position ends the final line; it starts none.
  for (let index = text.length - 2; index >= 0; index--) {
    const char = text[index];
    const isBreak =
      char === "\n" || (char === "\r" && text[index + 1] !== "\n");
    if (isBreak && ++found === count) {
      return index + 1;
    }
  }
  return -1;
}

export function splitLogLines(text: string): string[] {
  return text.match(/[^\r\n]*(?:\r\n|\n|\r)|[^\r\n]+$/g) ?? [];
}

export function transformLogLine(
  line: string,
  options: LogLineTransformOptions,
): string | null {
  const body = line.replace(/(?:\r\n|\n|\r)$/, "");
  const ending = line.slice(body.length);
  let transformed = body;

  if (options.plain) {
    // The concealed-metadata replace must run before the ANSI strip: it needs
    // the ESC[8m…ESC[0m framing intact to locate the ha:// payload.
    transformed = Bun.stripANSI(
      transformed.replace(CONCEALED_JENKINS_METADATA, ""),
    );
    if (/^\[Pipeline\](?:\s|$)/.test(stripLogTimestamp(transformed))) {
      return null;
    }
  }
  if (options.noTimestamps) {
    transformed = stripLogTimestamp(transformed);
  }

  return `${transformed}${ending}`;
}

export function parseTimestampResponse(value: string | null): number | null {
  if (!value) {
    return null;
  }
  const first = value
    .split(/\r?\n/)
    .map((entry) => entry.trim())
    .find(Boolean);
  if (!first) {
    return null;
  }
  const parsed = Date.parse(first);
  return Number.isFinite(parsed) ? parsed : null;
}

export function timestampCapabilityError(message: string): CliError {
  return new CliError(
    message,
    ["Enable Jenkins Timestamper metadata for this build, or omit --since."],
    "TIMESTAMP_METADATA_UNAVAILABLE",
  );
}

export function countCompleteLines(lines: string[]): number {
  return lines.filter((line) => /(?:\r\n|\n|\r)$/.test(line)).length;
}

function stripLogTimestamp(line: string): string {
  return line.replace(LOG_TIMESTAMP_PREFIX, "");
}
