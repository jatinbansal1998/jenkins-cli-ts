import { describe, expect, test } from "bun:test";
import { keychainAccount } from "./integration/jenkins/keychain-account";

const sourceWorkflowPaths = [
  ".github/workflows/pull-request.yml",
  ".github/workflows/post-merge.yml",
];

describe("Windows Jenkins acceptance contract", () => {
  test.each(sourceWorkflowPaths)(
    "%s runs the Windows acceptance through the shared CI workflow",
    async (path) => {
      const workflow = await Bun.file(path).text();
      expect(workflow).toContain("uses: ./.github/workflows/ci.yml");
      const sharedWorkflow = await Bun.file(".github/workflows/ci.yml").text();
      expect(sharedWorkflow).toContain("workflow_call:");
      expect(sharedWorkflow).toContain("test-script: test:integration:jenkins");
      expect(sharedWorkflow).toContain(
        "uses: ./.github/actions/windows-jenkins-acceptance",
      );
    },
  );

  test("post-merge skips version-bump commits that the release workflow already covers", async () => {
    const workflow = await Bun.file(".github/workflows/post-merge.yml").text();
    expect(workflow).toContain(
      "if: \"${{ !startsWith(github.event.head_commit.message, 'chore: release v') }}\"",
    );
  });

  test("release validation runs the Windows acceptance on the standalone asset", async () => {
    const workflow = await Bun.file(".github/workflows/release.yml").text();

    expect(workflow).toContain(
      "uses: ./.github/actions/windows-jenkins-acceptance",
    );
  });

  test("the composite action checks Credential Manager without the CLI's source", async () => {
    const action = await Bun.file(
      ".github/actions/windows-jenkins-acceptance/action.yml",
    ).text();
    const acceptance = await Bun.file(
      ".github/actions/windows-jenkins-acceptance/run-acceptance.ps1",
    ).text();

    for (const text of [action, acceptance]) {
      expect(text).not.toContain("bun -e");
      expect(text).not.toContain("./src/");
      expect(text).not.toContain('from "cross-keychain"');
    }
    expect(acceptance).toContain('"jenkins-cli:$secureStoreAccount"');
    expect(acceptance).toContain('"$secureStoreAccount.jenkins-cli"');
  });

  test("the harness derives the same keychain account as the 1.x CLI", async () => {
    // Captured from the TypeScript CLI before it was deleted; tokens stored
    // by 1.x stay readable only while every build derives these accounts.
    const vectors = (await Bun.file(
      "tests/fixtures/ts-golden/keychain-accounts.json",
    ).json()) as { profile: string; url: string; account: string }[];
    expect(vectors.length).toBeGreaterThan(0);
    for (const { profile, url, account } of vectors) {
      expect(keychainAccount(profile, url)).toBe(account);
    }
  });
});
