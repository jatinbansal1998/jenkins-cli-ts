// Reads the jenkins-cli keychain item directly through Security.framework,
// without allowing UI, and prints the OSStatus. Never prints the secret.
import Foundation
import Security

// The CI item lives in a file-based keychain, where kSecUseAuthenticationUIFail
// does not stop the access dialog: with nobody to answer it, the query waited
// until the job timed out. With interaction off, the same ACL check fails at
// once: errSecInteractionNotAllowed (-25308), or errSecAuthFailed (-25293) as
// GitHub's macOS runners report it.
SecKeychainSetUserInteractionAllowed(false)

let query: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: "jenkins-cli",
    kSecMatchLimit as String: kSecMatchLimitOne,
    kSecReturnData as String: true,
    kSecUseAuthenticationUI as String: kSecUseAuthenticationUIFail,
]
var result: AnyObject?
print(SecItemCopyMatching(query as CFDictionary, &result))
