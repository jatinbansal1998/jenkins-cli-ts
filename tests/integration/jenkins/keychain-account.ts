// The keychain account the CLI stores a profile's token under (`account_for`
// in src/auth/keychain.rs), derived here so the Windows suite can find the
// Credential Manager entry of any CLI binary without importing its source.
// Every build must derive the same account, or tokens stored by an older
// build become unreadable after an update.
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
