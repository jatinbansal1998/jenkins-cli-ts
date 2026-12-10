// Reads one keychain item (service and account from the arguments) directly
// through Security.framework, without allowing UI, and prints the OSStatus.
// Never prints the secret.
import Foundation
import Security

// The CI item lives in a file-based keychain, where kSecUseAuthenticationUIFail
// does not stop the access dialog: with nobody to answer it, the query waited
// until the job timed out. With interaction off, the same ACL check fails at
// once: errSecInteractionNotAllowed (-25308), or errSecAuthFailed (-25293) as
// GitHub's macOS runners report it.
SecKeychainSetUserInteractionAllowed(false)

let arguments = CommandLine.arguments
guard arguments.count == 3 else {
    FileHandle.standardError.write("usage: security-framework-read <service> <account>\n".data(using: .utf8)!)
    exit(2)
}
let query: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: arguments[1],
    kSecAttrAccount as String: arguments[2],
    kSecMatchLimit as String: kSecMatchLimitOne,
    kSecReturnData as String: true,
    kSecUseAuthenticationUI as String: kSecUseAuthenticationUIFail,
]
var result: AnyObject?
print(SecItemCopyMatching(query as CFDictionary, &result))
