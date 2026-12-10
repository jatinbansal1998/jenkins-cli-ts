param(
  [Parameter(Mandatory = $true)]
  [string]$CliExecutable,
  [Parameter(Mandatory = $true)]
  [string]$ExpectedVersion,
  [Parameter(Mandatory = $true)]
  [string]$ExpectedTarget,
  [Parameter(Mandatory = $true)]
  [string]$ManifestPath,
  [Parameter(Mandatory = $true)]
  [string]$DownloadDirectory,
  [Parameter(Mandatory = $true)]
  [string]$ConfigDirectory,
  [Parameter(Mandatory = $true)]
  [string]$ProfileName,
  [Parameter(Mandatory = $true)]
  [string]$LoginMarkerPath
)

$ErrorActionPreference = "Stop"
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
  $PSNativeCommandUseErrorActionPreference = $false
}

# Reads Credential Manager directly so the check holds for any CLI binary,
# not only one built from this repo's TypeScript and its cross-keychain copy.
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

function Invoke-AcceptanceCli {
  param(
    [Parameter(Mandatory = $true)]
    [string]$Context,
    [Parameter(Mandatory = $true)]
    [string[]]$CliArguments
  )

  & $CliExecutable @CliArguments
  if ($LASTEXITCODE -ne 0) {
    throw "$Context exited with $LASTEXITCODE."
  }
}

$CliExecutable = (Resolve-Path -LiteralPath $CliExecutable).Path
$Manifest = Get-Content -LiteralPath $ManifestPath -Raw | ConvertFrom-Json
$adminToken = (
  Get-Content -LiteralPath ([string]$Manifest.adminTokenFile) -Raw
).Trim()
Write-Output "::add-mask::$adminToken"

foreach ($name in @(
    "JENKINS_URL",
    "JENKINS_USER",
    "JENKINS_API_TOKEN",
    "TS_KEYRING_BACKEND",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy"
  )) {
  [Environment]::SetEnvironmentVariable($name, $null, "Process")
}
$env:NO_PROXY = "127.0.0.1,localhost"
$env:no_proxy = $env:NO_PROXY

$binaryText = [Text.Encoding]::Latin1.GetString(
  [IO.File]::ReadAllBytes($CliExecutable)
)
foreach ($expectedIdentity in @($ExpectedVersion, $ExpectedTarget)) {
  if (-not $binaryText.Contains($expectedIdentity)) {
    throw "The Windows executable does not contain expected identity '$expectedIdentity'."
  }
}
$binaryText = $null

Invoke-AcceptanceCli "Version command" @("--version")
Invoke-AcceptanceCli "Help command" @("--help")

[IO.File]::WriteAllText(
  $LoginMarkerPath,
  $ProfileName,
  [Text.UTF8Encoding]::new($false)
)
Invoke-AcceptanceCli "Secure-store login" @(
  "auth",
  "login",
  "--profile",
  $ProfileName,
  "--url",
  [string]$Manifest.jenkinsUrl,
  "--user",
  "integration-test",
  "--token",
  $adminToken,
  "--non-interactive"
)

$configPath = Join-Path $ConfigDirectory "jenkins-cli-config.json"
$configText = Get-Content -LiteralPath $configPath -Raw
if ($configText.Contains($adminToken)) {
  throw "The Jenkins API token was written to the CLI config."
}
$config = $configText | ConvertFrom-Json
$profile = $config.profiles.PSObject.Properties[$ProfileName].Value
if (
  $profile.jenkinsApiToken -cne "@keychain" -or
  $profile.tokenStorage -cne "keychain"
) {
  throw "The Windows profile was not backed by Credential Manager."
}

$secureStoreAccount = bun tests/integration/jenkins/keychain-account.ts `
  $ProfileName `
  ([string]$Manifest.jenkinsUrl)
if ($LASTEXITCODE -ne 0) {
  throw "Secure-store account derivation exited with $LASTEXITCODE."
}
$secureStoreAccount = ($secureStoreAccount | Out-String).Trim()
# cross-keychain's PowerShell backend writes the first target; keyring-rs,
# behind the native-windows backend and the Rust port, defaults to the second.
$credentialTargets = @(
  "jenkins-cli:$secureStoreAccount",
  "$secureStoreAccount.jenkins-cli"
)
$tokenTargets = @(
  $credentialTargets | Where-Object {
    $adminToken -ceq [JenkinsCliAcceptance.CredentialManager]::ReadGenericSecret($_)
  }
)
if ($tokenTargets.Count -eq 0) {
  throw "Credential Manager does not hold the Jenkins token under $($credentialTargets -join ' or ')."
}
Write-Host "Verified Credential Manager target: $($tokenTargets[0])"

$credentials = [Convert]::ToBase64String(
  [Text.Encoding]::UTF8.GetBytes("integration-test:$adminToken")
)
$headers = @{ Authorization = "Basic $credentials" }
$identity = Invoke-RestMethod `
  -Uri "$($Manifest.jenkinsUrl)/whoAmI/api/json" `
  -Headers $headers `
  -TimeoutSec 20
if (-not $identity.authenticated) {
  throw "Disposable Jenkins stopped responding before CLI network acceptance."
}

Invoke-AcceptanceCli "auth current" @(
  "auth",
  "current",
  "--profile",
  $ProfileName,
  "--non-interactive"
)
Invoke-AcceptanceCli "auth status" @(
  "auth",
  "status",
  "--profile",
  $ProfileName,
  "--non-interactive"
)
Invoke-AcceptanceCli "Job list" @(
  "list",
  "--refresh",
  "--json",
  "--profile",
  $ProfileName
)

$marker = "windows-acceptance-$([guid]::NewGuid().ToString('N'))"
$jobUrl = "$($Manifest.jenkinsUrl)/job/cli-structured/"
$jobState = Invoke-RestMethod `
  -Uri "${jobUrl}api/json" `
  -Headers $headers `
  -TimeoutSec 20
$expectedBuildNumber = [int]$jobState.nextBuildNumber

Invoke-AcceptanceCli "Build command" @(
  "build",
  "--job-url",
  $jobUrl,
  "--param",
  "MESSAGE=$marker",
  "--watch",
  "--json",
  "--profile",
  $ProfileName
)

$buildUrl = "$jobUrl$expectedBuildNumber/"
$buildState = Invoke-RestMethod `
  -Uri "${buildUrl}api/json" `
  -Headers $headers `
  -TimeoutSec 20
if ($buildState.building -or $buildState.result -cne "SUCCESS") {
  throw "The Windows acceptance build did not finish successfully."
}
if (
  "structured-artifact.txt" -notin
    @($buildState.artifacts | ForEach-Object { $_.fileName })
) {
  throw "Real Jenkins did not publish structured-artifact.txt."
}
$jenkinsConsole = (
  Invoke-WebRequest `
    -Uri "${buildUrl}consoleText" `
    -Headers $headers `
    -TimeoutSec 20
).Content
if (-not $jenkinsConsole.Contains("structured:$marker")) {
  throw "Real Jenkins did not receive the Windows CLI build parameter."
}

Invoke-AcceptanceCli "Exact-build status" @(
  "status",
  "--build-url",
  $buildUrl,
  "--json",
  "--profile",
  $ProfileName
)
Invoke-AcceptanceCli "Exact-build logs" @(
  "logs",
  "--build-url",
  $buildUrl,
  "--no-follow",
  "--profile",
  $ProfileName,
  "--non-interactive"
)
Invoke-AcceptanceCli "Exact-build artifacts" @(
  "artifacts",
  "--build-url",
  $buildUrl,
  "--json",
  "--profile",
  $ProfileName
)
Invoke-AcceptanceCli "Exact-build artifact download" @(
  "artifacts",
  "--build-url",
  $buildUrl,
  "--download",
  "--dest",
  $DownloadDirectory,
  "--profile",
  $ProfileName,
  "--non-interactive"
)

$downloadedArtifact = Join-Path $DownloadDirectory "structured-artifact.txt"
if (
  -not (Test-Path -LiteralPath $downloadedArtifact -PathType Leaf) -or
  -not (Get-Content -LiteralPath $downloadedArtifact -Raw).Contains(
    "structured-artifact"
  )
) {
  throw "The exact-build artifact was not downloaded correctly."
}

Invoke-AcceptanceCli "Credential logout" @(
  "auth",
  "logout",
  "--profile",
  $ProfileName,
  "--non-interactive"
)

$remainingTargets = @(
  $credentialTargets | Where-Object {
    $null -ne [JenkinsCliAcceptance.CredentialManager]::ReadGenericSecret($_)
  }
)
if ($remainingTargets.Count -gt 0) {
  throw "Credential Manager retained the Jenkins token after logout under $($remainingTargets -join ', ')."
}
Remove-Item -LiteralPath $LoginMarkerPath -Force

if (Test-Path -LiteralPath $configPath -PathType Leaf) {
  $configAfterLogout =
    Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json
  if (
    $configAfterLogout.profiles.PSObject.Properties.Name -contains $ProfileName
  ) {
    throw "Windows Credential Manager cleanup left the acceptance profile configured."
  }
}

Write-Host "Windows CLI, Credential Manager, and real Jenkins acceptance passed."
