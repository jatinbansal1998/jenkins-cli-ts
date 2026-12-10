// Reads the jenkins-cli keychain item directly through Security.framework,
// without allowing UI, and prints the OSStatus. Never prints the secret.
import Foundation
import Security

let query: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: "jenkins-cli",
    kSecMatchLimit as String: kSecMatchLimitOne,
    kSecReturnData as String: true,
    kSecUseAuthenticationUI as String: kSecUseAuthenticationUIFail,
]
var result: AnyObject?
print(SecItemCopyMatching(query as CFDictionary, &result))
