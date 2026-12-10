#!/usr/bin/env bun

/**
 * Package release binaries that the release workflow's cargo matrix put in
 * dist/: tarballs, the Homebrew formula and checksums.txt.
 *
 * Usage:
 *   TAG_NAME=v2.0.0 bun scripts/build.ts
 */

import { chmod, copyFile, rm, writeFile } from "node:fs/promises";
import { mkdtempSync } from "node:fs";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { createHash } from "node:crypto";

const DIST = "./dist";
const REPO_SLUG = "jatinbansal1998/jenkins-cli";

// Installed 1.x binaries find their update by these names, so they must
// never change (src/update/install.rs keeps the same list).
const RELEASE_ASSETS = [
  "jenkins-cli-linux-x64",
  "jenkins-cli-linux-x64-musl",
  "jenkins-cli-linux-arm64",
  "jenkins-cli-linux-arm64-musl",
  "jenkins-cli-darwin-x64",
  "jenkins-cli-darwin-arm64",
  "jenkins-cli-windows-x64.exe",
];
const HOMEBREW_ASSETS = [
  "jenkins-cli-linux-x64",
  "jenkins-cli-linux-arm64",
  "jenkins-cli-darwin-x64",
  "jenkins-cli-darwin-arm64",
];

async function sha256(filePath: string): Promise<string> {
  const data = await Bun.file(filePath).arrayBuffer();
  return createHash("sha256").update(Buffer.from(data)).digest("hex");
}

async function tar(srcFile: string, destTarGz: string): Promise<void> {
  const tmpDir = mkdtempSync(join(tmpdir(), "jenkins-cli-"));
  const tmpBin = join(tmpDir, "jenkins-cli");
  const destTarGzAbsolute = resolve(destTarGz);

  try {
    await copyFile(srcFile, tmpBin);
    await chmod(tmpBin, 0o755);
    await Bun.$`tar -czf ${destTarGzAbsolute} jenkins-cli`.cwd(tmpDir).quiet();
  } finally {
    await rm(tmpDir, { recursive: true, force: true });
  }
}

const tagName = process.env.TAG_NAME;
if (!tagName) {
  console.error("❌ TAG_NAME environment variable is required");
  process.exit(1);
}

const tagVersion = tagName.replace(/^v/, "");
const cargo = Bun.TOML.parse(await Bun.file("Cargo.toml").text()) as {
  package: { version: string };
};
if (cargo.package.version !== tagVersion) {
  console.error(
    `❌ Tag ${tagName} does not match Cargo.toml version ${cargo.package.version}`,
  );
  process.exit(1);
}

const missing: string[] = [];
for (const assetName of RELEASE_ASSETS) {
  if (!(await Bun.file(join(DIST, assetName)).exists())) {
    missing.push(assetName);
  }
}
if (missing.length > 0) {
  console.error(
    `❌ Missing release binaries in ${DIST}: ${missing.join(", ")}`,
  );
  process.exit(1);
}

console.log("\n📦 Preparing release artifacts…\n");

for (const assetName of RELEASE_ASSETS) {
  if (!assetName.endsWith(".exe")) {
    await chmod(join(DIST, assetName), 0o755);
  }
}

// Per-platform tarballs (each contains "jenkins-cli" for Homebrew)
const tarballSha: Record<string, string> = {};

for (const assetName of HOMEBREW_ASSETS) {
  const dest = join(DIST, `${assetName}.tar.gz`);
  await tar(join(DIST, assetName), dest);
  const hash = await sha256(dest);
  tarballSha[assetName] = hash;
  console.log(`  📁 ${assetName}.tar.gz  sha256:${hash.slice(0, 12)}…`);
}

// Homebrew formula — uses array join to avoid escaping Ruby's #{bin} interpolation
const rubyTestCmd = "#{bin}/jenkins-cli --help";
const formula = [
  "class JenkinsCli < Formula",
  `  desc "Minimal Jenkins CLI for listing jobs, triggering builds, and checking status"`,
  `  homepage "https://github.com/${REPO_SLUG}"`,
  "",
  "  on_macos do",
  "    on_arm do",
  `      url "https://github.com/${REPO_SLUG}/releases/download/${tagName}/jenkins-cli-darwin-arm64.tar.gz"`,
  `      sha256 "${tarballSha["jenkins-cli-darwin-arm64"]}"`,
  "    end",
  "",
  "    on_intel do",
  `      url "https://github.com/${REPO_SLUG}/releases/download/${tagName}/jenkins-cli-darwin-x64.tar.gz"`,
  `      sha256 "${tarballSha["jenkins-cli-darwin-x64"]}"`,
  "    end",
  "  end",
  "",
  "  on_linux do",
  "    on_arm do",
  `      url "https://github.com/${REPO_SLUG}/releases/download/${tagName}/jenkins-cli-linux-arm64.tar.gz"`,
  `      sha256 "${tarballSha["jenkins-cli-linux-arm64"]}"`,
  "    end",
  "",
  "    on_intel do",
  `      url "https://github.com/${REPO_SLUG}/releases/download/${tagName}/jenkins-cli-linux-x64.tar.gz"`,
  `      sha256 "${tarballSha["jenkins-cli-linux-x64"]}"`,
  "    end",
  "  end",
  "",
  "  def install",
  '    bin.install "jenkins-cli"',
  "  end",
  "",
  "  test do",
  `    assert_match "Usage: jenkins-cli", shell_output("${rubyTestCmd}")`,
  "  end",
  "end",
  "",
].join("\n");

await writeFile(join(DIST, "homebrew-jenkins-cli.rb"), formula);
console.log("  🍺 homebrew-jenkins-cli.rb");

// Checksums for every release artifact
const checksumFiles = [
  ...RELEASE_ASSETS,
  ...HOMEBREW_ASSETS.map((assetName) => `${assetName}.tar.gz`),
  "homebrew-jenkins-cli.rb",
];

const checksumLines: string[] = [];
for (const file of checksumFiles) {
  const hash = await sha256(join(DIST, file));
  checksumLines.push(`${hash}  ${file}`);
}

await writeFile(join(DIST, "checksums.txt"), checksumLines.join("\n") + "\n");
console.log("  🔒 checksums.txt");

console.log("\n✅ Release artifacts ready");
