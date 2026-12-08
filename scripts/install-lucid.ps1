# SPDX-License-Identifier: Apache-2.0

[CmdletBinding()]
param(
    [string]$Repo = $(if ($env:PHASE_RELEASE_REPO) { $env:PHASE_RELEASE_REPO } else { "msitarzewski/phase" }),
    [string]$Tag = $(if ($env:PHASE_RELEASE_TAG) { $env:PHASE_RELEASE_TAG } else { "latest" }),
    [string]$FromDir = "",
    [Alias("App")][switch]$Desktop,
    [switch]$Silent,
    [switch]$Prerelease,
    [switch]$AllowUnsigned,
    [string]$ExpectedPublisher = "",
    [string]$InstallDir = $(if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA "LUCID\bin" } else { throw "LOCALAPPDATA is not set" })
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

if ($PSVersionTable.PSEdition -eq "Desktop") {
    # Preserve the OS defaults and add TLS 1.2 only to an explicit protocol list.
    $protocols = [Net.ServicePointManager]::SecurityProtocol
    if ($protocols -ne [Net.SecurityProtocolType]::SystemDefault) {
        [Net.ServicePointManager]::SecurityProtocol = $protocols -bor [Net.SecurityProtocolType]::Tls12
    }
}

$Target = "x86_64-pc-windows-msvc"

function Invoke-LucidDownload {
    param(
        [Parameter(Mandatory = $true)][string]$Uri,
        [Parameter(Mandatory = $true)][string]$Destination
    )

    Invoke-WebRequest `
        -UseBasicParsing `
        -Uri $Uri `
        -OutFile $Destination `
        -Headers @{
            Accept = "application/vnd.github+json, application/octet-stream"
            "User-Agent" = "LUCID-Installer"
        }
}

function Resolve-LucidTag {
    param(
        [Parameter(Mandatory = $true)][string]$Repository,
        [switch]$IncludePrerelease
    )

    if ($IncludePrerelease) {
        Write-Host "Resolving the latest published LUCID release (including prereleases)..."
        $releases = @(
            Invoke-RestMethod `
                -Uri "https://api.github.com/repos/$Repository/releases?per_page=20" `
                -Headers @{
                    Accept = "application/vnd.github+json"
                    "User-Agent" = "LUCID-Installer"
                }
        )
        $release = $releases | Where-Object { -not $_.draft } | Select-Object -First 1
    }
    else {
        Write-Host "Resolving the latest stable LUCID release..."
        $release = Invoke-RestMethod `
            -Uri "https://api.github.com/repos/$Repository/releases/latest" `
            -Headers @{
                Accept = "application/vnd.github+json"
                "User-Agent" = "LUCID-Installer"
            }
        if ($null -ne $release -and ($release.draft -or $release.prerelease)) {
            $release = $null
        }
    }
    if ($null -eq $release -or [string]::IsNullOrWhiteSpace([string]$release.tag_name)) {
        throw "GitHub did not return a latest release tag for $Repository (pass -Prerelease for preview builds)"
    }
    return [string]$release.tag_name
}

function Get-ExpectedHash {
    param(
        [Parameter(Mandatory = $true)][string]$SumsFile,
        [Parameter(Mandatory = $true)][string]$FileName
    )

    $checksumMatches = @()
    foreach ($line in Get-Content -LiteralPath $SumsFile) {
        if ($line -match "^(?<hash>[0-9a-fA-F]{64})\s+\*?(?<file>.+?)\s*$") {
            if ($Matches.file -eq $FileName) {
                $checksumMatches += $Matches.hash.ToLowerInvariant()
            }
        }
    }
    if ($checksumMatches.Count -ne 1) {
        throw "Expected exactly one SHA-256 entry for $FileName in SHA256SUMS.txt; found $($checksumMatches.Count)"
    }
    return $checksumMatches[0]
}

# Windows verifies the executable and timestamp with WinVerifyTrust. Read the
# single embedded signature to distinguish RFC 3161 from legacy countersigning
# and to supply the embedded intermediate certificates to X509Chain.
function Get-LucidAuthenticodeCms {
    param([Parameter(Mandatory = $true)][string]$FilePath)

    if ($PSVersionTable.PSEdition -eq "Desktop") {
        Add-Type -AssemblyName System.Security
    }
    else {
        Add-Type -AssemblyName System.Security.Cryptography.Pkcs
    }

    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($FilePath))
    try {
        $stream = $reader.BaseStream
        if ($stream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5a4d) {
            throw "Expected a Windows PE executable."
        }
        $stream.Position = 0x3c
        $peOffset = [long]$reader.ReadUInt32()
        if ($peOffset -lt 64 -or ($peOffset + 24) -gt $stream.Length) {
            throw "Invalid Windows PE header offset."
        }
        $stream.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x4550) {
            throw "Invalid Windows PE header."
        }
        $stream.Position = $peOffset + 20
        $optionalLength = $reader.ReadUInt16()
        $optionalOffset = $peOffset + 24
        if ($optionalLength -lt 2 -or ($optionalOffset + $optionalLength) -gt $stream.Length) {
            throw "Invalid Windows PE optional header."
        }
        $stream.Position = $optionalOffset
        $directoryOffset = switch ($reader.ReadUInt16()) {
            { $_ -eq 0x10b } { 96 }
            { $_ -eq 0x20b } { 112 }
            default { throw "Unsupported Windows PE optional header." }
        }
        if ($optionalLength -lt ($directoryOffset + 40)) {
            throw "The Windows PE certificate directory is missing."
        }
        $stream.Position = $optionalOffset + $directoryOffset - 4
        if ($reader.ReadUInt32() -lt 5) {
            throw "The Windows PE certificate directory is missing."
        }
        $stream.Position = $optionalOffset + $directoryOffset + 32
        $certOffset = [long]$reader.ReadUInt32()
        $tableLength = [long]$reader.ReadUInt32()
        if ($certOffset -lt ($optionalOffset + $optionalLength) -or ($certOffset % 8) -ne 0 -or
            $tableLength -le 8 -or $tableLength -gt 1MB -or ($certOffset + $tableLength) -gt $stream.Length) {
            throw "Invalid Windows PE certificate table."
        }
        $stream.Position = $certOffset
        $certLength = [long]$reader.ReadUInt32()
        $revision = $reader.ReadUInt16()
        $certType = $reader.ReadUInt16()
        if ($certLength -le 8 -or $certLength -gt $tableLength -or ($tableLength - $certLength) -gt 7 -or
            $revision -ne 0x0200 -or $certType -ne 0x0002) {
            throw "Expected one embedded Authenticode signature."
        }
        $cms = [Security.Cryptography.Pkcs.SignedCms]::new()
        $cms.Decode($reader.ReadBytes([int]($certLength - 8)))
        return $cms
    }
    finally {
        $reader.Dispose()
    }
}

function Assert-LucidArtifactSigningChain {
    param(
        [Security.Cryptography.X509Certificates.X509Certificate2]$Signer,
        [Security.Cryptography.X509Certificates.X509Certificate2Collection]$EmbeddedCertificates
    )

    # Microsoft ID Verified Code Signing PCA 2021, SHA-256 of the CA certificate.
    $artifactSigningPca = "3D29798CC5D3F0644A7E0DC9CB1CADE523EA5EC83B335109B605BFEAA7D5F5C1"
    $chain = [Security.Cryptography.X509Certificates.X509Chain]::new()
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $chain.ChainPolicy.ExtraStore.AddRange($EmbeddedCertificates)
        # Windows already verified trust at signing time. Rebuild the chain for
        # the CA comparison even after the 72-hour signing certificate expires.
        $chain.ChainPolicy.VerificationFlags = "IgnoreNotTimeValid"
        $chain.ChainPolicy.RevocationMode = "NoCheck"
        if ($chain.Build($Signer)) {
            for ($i = 1; $i -lt $chain.ChainElements.Count; $i++) {
                $certificate = $chain.ChainElements[$i].Certificate
                $fingerprint = [BitConverter]::ToString($sha256.ComputeHash($certificate.RawData)).Replace("-", "")
                if ($fingerprint -ceq $artifactSigningPca) {
                    return
                }
            }
        }
        throw "The signer must chain through Microsoft ID Verified Code Signing PCA 2021. Use -ExpectedPublisher to pin a different trusted signer explicitly."
    }
    finally {
        $sha256.Dispose()
        $chain.Dispose()
    }
}

function Assert-LucidAuthenticode {
    param([Parameter(Mandatory = $true)][string]$FilePath)

    $sig = Get-AuthenticodeSignature -LiteralPath $FilePath
    if ($AllowUnsigned -and $sig.Status -eq "NotSigned" -and
        $null -eq $sig.SignerCertificate -and $null -eq $sig.TimeStamperCertificate) {
        Write-Warning "Installing an unsigned test build because -AllowUnsigned was supplied."
        return
    }
    if ($sig.Status -ne "Valid" -or $sig.SignatureType -ne "Authenticode" -or
        $null -eq $sig.SignerCertificate -or
        $null -eq $sig.TimeStamperCertificate) {
        throw "A valid, timestamped Authenticode signature is required for $FilePath (status: $($sig.Status))."
    }
    $eku = $sig.SignerCertificate.Extensions | Where-Object { $_.Oid.Value -eq "2.5.29.37" }
    if ($null -eq $eku -or "1.3.6.1.5.5.7.3.3" -notin $eku.EnhancedKeyUsages.Value) {
        throw "The signer does not have the Code Signing certificate EKU."
    }
    $cms = Get-LucidAuthenticodeCms -FilePath $FilePath
    if ($cms.SignerInfos.Count -ne 1 -or $null -eq $cms.SignerInfos[0].Certificate -or
        $cms.SignerInfos[0].Certificate.Thumbprint -cne $sig.SignerCertificate.Thumbprint) {
        throw "The embedded Authenticode signer does not match the signer validated by Windows."
    }
    $signerInfo = $cms.SignerInfos[0]
    $unsignedAttributes = $signerInfo.UnsignedAttributes
    if ($signerInfo.CounterSignerInfos.Count -ne 0 -or
        ($unsignedAttributes | Where-Object { $_.Oid.Value -eq "1.3.6.1.4.1.311.2.4.1" })) {
        throw "Legacy countersignatures and nested Authenticode signatures are unsupported."
    }
    $timestamps = @($unsignedAttributes | Where-Object { $_.Oid.Value -eq "1.3.6.1.4.1.311.3.3.1" })
    if ($timestamps.Count -ne 1 -or $timestamps[0].Values.Count -ne 1) {
        throw "The signature must include one RFC 3161 Authenticode timestamp."
    }
    $timestamp = [Security.Cryptography.Pkcs.SignedCms]::new()
    $timestamp.Decode($timestamps[0].Values[0].RawData)
    if ($timestamp.ContentInfo.ContentType.Value -ne "1.2.840.113549.1.9.16.1.4" -or
        $timestamp.SignerInfos.Count -ne 1 -or $null -eq $timestamp.SignerInfos[0].Certificate -or
        $timestamp.SignerInfos[0].Certificate.Thumbprint -cne $sig.TimeStamperCertificate.Thumbprint) {
        throw "The RFC 3161 timestamp does not match the timestamp validated by Windows."
    }
    if ($ExpectedPublisher) {
        if ($sig.SignerCertificate.Subject -cne $ExpectedPublisher) {
            throw "The signature does not match the expected publisher."
        }
    }
    else {
        if ("1.3.6.1.4.1.311.97.1.0" -notin $eku.EnhancedKeyUsages.Value) {
            throw "The signer does not have the Microsoft Artifact Signing Public Trust EKU."
        }
        Assert-LucidArtifactSigningChain -Signer $sig.SignerCertificate -EmbeddedCertificates $cms.Certificates
    }
    Write-Host "Verified Authenticode publisher: $($sig.SignerCertificate.Subject)"
}

function Assert-SafeArchivePaths {
    param([Parameter(Mandatory = $true)][string]$Archive)

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($Archive)
    try {
        foreach ($entry in $zip.Entries) {
            $name = $entry.FullName.Replace("\", "/")
            if (
                $name.StartsWith("/") -or
                $name.StartsWith("../") -or
                $name -match "(^|/)\.\.(/|$)" -or
                $name -match "^[A-Za-z]:/"
            ) {
                throw "Archive contains an unsafe path: $($entry.FullName)"
            }
        }
    }
    finally {
        $zip.Dispose()
    }
}

if ($Repo -notmatch "^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$") {
    throw "Repo must be in OWNER/REPO form"
}
if ([string]::IsNullOrWhiteSpace($Tag)) {
    throw "Tag cannot be empty"
}
$isWindowsHost = if ($PSVersionTable.PSEdition -eq "Desktop") {
    $true
}
else {
    [bool](Get-Variable -Name IsWindows -ValueOnly -ErrorAction SilentlyContinue)
}
if (-not $isWindowsHost) {
    throw "This installer supports Windows only"
}
$arch = if ($env:PROCESSOR_ARCHITEW6432) {
    $env:PROCESSOR_ARCHITEW6432
}
else {
    $env:PROCESSOR_ARCHITECTURE
}
if ($arch -ne "AMD64") {
    throw "This installer supports Windows x86_64 only (detected: $arch)"
}

if ($Silent -and -not $Desktop) {
    throw "-Silent applies only to the Windows Desktop installer"
}
if ($AllowUnsigned -and $ExpectedPublisher) {
    throw "-AllowUnsigned cannot be combined with -ExpectedPublisher"
}

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("lucid-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tempRoot | Out-Null

try {
    $sumsFile = Join-Path $tempRoot "SHA256SUMS.txt"
    if ($FromDir) {
        Copy-Item -LiteralPath (Join-Path $FromDir "SHA256SUMS.txt") -Destination $sumsFile
    }
    else {
        if ($Tag -eq "latest") {
            $Tag = Resolve-LucidTag -Repository $Repo -IncludePrerelease:$Prerelease
        }
        if ($Tag -notmatch "^[A-Za-z0-9][A-Za-z0-9._-]*$") {
            throw "Release tag contains unsupported characters: $Tag"
        }
        $baseUrl = "https://github.com/$Repo/releases/download/$Tag"
        Invoke-LucidDownload -Uri "$baseUrl/SHA256SUMS.txt" -Destination $sumsFile
    }

    $assetPattern = if ($Desktop) {
        "^LUCID-.+-" + [regex]::Escape($Target) + "-setup\.exe$"
    }
    else {
        "^lucidd-.+-" + [regex]::Escape($Target) + "\.zip$"
    }
    $archiveName = @(
        Get-Content -LiteralPath $sumsFile |
            ForEach-Object {
                if ($_ -match "^[0-9a-fA-F]{64}\s+\*?(?<file>.+?)\s*$") {
                    $Matches.file
                }
            } |
            Where-Object { $_ -cmatch $assetPattern }
    )
    if ($archiveName.Count -ne 1) {
        throw "Expected exactly one $Target asset matching $assetPattern in SHA256SUMS.txt; found $($archiveName.Count)"
    }
    $archiveName = $archiveName[0]
    if (
        $archiveName -cnotmatch '^[A-Za-z0-9._-]+$' -or
        $archiveName.Contains("..") -or
        [System.IO.Path]::GetFileName($archiveName) -cne $archiveName
    ) {
        throw "Archive name in SHA256SUMS.txt is not a plain file name"
    }

    $archivePath = Join-Path $tempRoot $archiveName
    if ($FromDir) {
        Copy-Item -LiteralPath (Join-Path $FromDir $archiveName) -Destination $archivePath
    }
    else {
        Write-Host "Downloading $archiveName from $Repo release $Tag..."
        Invoke-LucidDownload -Uri "$baseUrl/$archiveName" -Destination $archivePath
    }

    $expectedHash = Get-ExpectedHash -SumsFile $sumsFile -FileName $archiveName
    $actualHash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA-256 mismatch for $archiveName"
    }
    Write-Host "Verified SHA-256 ($archiveName): $actualHash"

    if ($Desktop) {
        Assert-LucidAuthenticode -FilePath $archivePath
        $launch = @{ FilePath = $archivePath; PassThru = $true }
        if ($Silent) {
            $launch.ArgumentList = "/S"
        }
        $proc = Start-Process @launch
        $proc.WaitForExit()
        if ($proc.ExitCode -ne 0) {
            throw "LUCID Desktop setup exited with code $($proc.ExitCode)"
        }
        Write-Host "LUCID Desktop setup completed."
        return
    }

    Assert-SafeArchivePaths -Archive $archivePath
    $stage = Join-Path $tempRoot "unpack"
    Expand-Archive -LiteralPath $archivePath -DestinationPath $stage
    $executables = @(Get-ChildItem -LiteralPath $stage -Recurse -File -Filter "lucidd.exe")
    if ($executables.Count -ne 1) {
        throw "Expected exactly one lucidd.exe in the verified archive; found $($executables.Count)"
    }

    Assert-LucidAuthenticode -FilePath $executables[0].FullName
    # Smoke-test the staged binary before replacing any existing installation.
    & $executables[0].FullName --help | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "Downloaded lucidd.exe failed smoke test (exit code $LASTEXITCODE)"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $destination = Join-Path $InstallDir "lucidd.exe"
    $backup = "$destination.old"
    if (Test-Path -LiteralPath $backup) {
        Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $destination) {
        Move-Item -LiteralPath $destination -Destination $backup -Force
    }
    try {
        Copy-Item -LiteralPath $executables[0].FullName -Destination $destination -Force
    }
    catch {
        if (Test-Path -LiteralPath $backup) {
            Move-Item -LiteralPath $backup -Destination $destination -Force -ErrorAction SilentlyContinue
        }
        throw
    }

    $processPathEntries = @($env:Path -split ";")
    if ($processPathEntries -notcontains $InstallDir) {
        $env:Path = $InstallDir + ";" + $env:Path
    }
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $userPathEntries = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $userPathEntries = @($userPath -split ";")
    }
    if ($userPathEntries -notcontains $InstallDir) {
        $newUserPath = @($userPathEntries + $InstallDir) |
            Where-Object { -not [string]::IsNullOrWhiteSpace($_) } |
            Select-Object -Unique
        [Environment]::SetEnvironmentVariable(
            "Path",
            ($newUserPath -join ";"),
            "User"
        )
    }

    Write-Host "Installed: $destination"
    Write-Host "Open a new terminal, then run: lucidd --help"
}
finally {
    Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
}
