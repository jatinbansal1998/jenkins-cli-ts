// Copy of buildSecureStoreAccount (src/secure-store.ts) and normalizeUrl
// (src/jenkins-url.ts), so the Windows acceptance can find the Credential
// Manager entry of any CLI binary without importing the CLI's source. Every
// CLI build must derive the same account, or tokens stored by an older build
// become unreadable after an update.
export function keychainAccount(
  profileName: string,
  jenkinsUrl: string,
): string {
  const name = profileName.trim() || "default";
  const normalizedUrl = new URL(jenkinsUrl.trim())
    .toString()
    .replace(/\/+$/, "");
  const digest = new Bun.CryptoHasher("sha256")
    .update(JSON.stringify([name, normalizedUrl]))
    .digest("base64url");
  return `v1.${digest}`;
}

if (import.meta.main) {
  const [profileName, jenkinsUrl] = process.argv.slice(2);
  if (profileName === undefined || jenkinsUrl === undefined) {
    console.error(
      "Usage: bun tests/integration/jenkins/keychain-account.ts <profile> <jenkins-url>",
    );
    process.exit(2);
  }
  console.log(keychainAccount(profileName, jenkinsUrl));
}
