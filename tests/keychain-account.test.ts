import { expect, test } from "bun:test";
import { keychainAccount } from "./integration/jenkins/keychain-account";

test("the harness derives the same keychain account as the 1.x CLI", async () => {
  // Captured from the 1.x CLI; tokens it stored stay readable only while
  // every build derives these accounts.
  const vectors = (await Bun.file(
    "tests/fixtures/cli-golden/keychain-accounts.json",
  ).json()) as { profile: string; url: string; account: string }[];
  expect(vectors.length).toBeGreaterThan(0);
  for (const { profile, url, account } of vectors) {
    expect(keychainAccount(profile, url)).toBe(account);
  }
});
