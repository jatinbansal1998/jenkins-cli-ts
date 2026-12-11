# Reports whether Credential Manager holds a secret under -Target: prints
# "match", "different" or "absent". It reads Credential Manager directly, not
# through the CLI, so the check holds for any CLI binary, 1.x builds included.
# The expected secret comes in JENKINS_CLI_EXPECTED_SECRET, not as an argument,
# so it never shows in a process listing.
param(
  [Parameter(Mandatory = $true)]
  [string]$Target
)

$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

namespace JenkinsCliAcceptance {
  public static class CredentialManager {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct CREDENTIAL {
      public uint Flags;
      public uint Type;
      public string TargetName;
      public string Comment;
      public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
      public uint CredentialBlobSize;
      public IntPtr CredentialBlob;
      public uint Persist;
      public uint AttributeCount;
      public IntPtr Attributes;
      public string TargetAlias;
      public string UserName;
    }

    private const uint CRED_TYPE_GENERIC = 1;
    private const int ERROR_NOT_FOUND = 1168;

    [DllImport("Advapi32.dll", EntryPoint = "CredReadW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CredRead(string target, uint type, uint flags, out IntPtr credentialPtr);

    [DllImport("Advapi32.dll", SetLastError = true)]
    private static extern void CredFree(IntPtr buffer);

    // Null means no credential has this target. Both cross-keychain and
    // keyring-rs store the secret as UTF-16.
    public static string ReadGenericSecret(string target) {
      IntPtr pointer;
      if (!CredRead(target, CRED_TYPE_GENERIC, 0, out pointer)) {
        int error = Marshal.GetLastWin32Error();
        if (error == ERROR_NOT_FOUND) {
          return null;
        }
        throw new Win32Exception(error);
      }
      try {
        CREDENTIAL credential = (CREDENTIAL)Marshal.PtrToStructure(pointer, typeof(CREDENTIAL));
        return Marshal.PtrToStringUni(
          credential.CredentialBlob,
          (int)(credential.CredentialBlobSize / 2)
        );
      } finally {
        CredFree(pointer);
      }
    }
  }
}
'@

$secret = [JenkinsCliAcceptance.CredentialManager]::ReadGenericSecret($Target)
if ($null -eq $secret) {
  "absent"
} elseif ($secret -ceq $env:JENKINS_CLI_EXPECTED_SECRET) {
  "match"
} else {
  "different"
}
