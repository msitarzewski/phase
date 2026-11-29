# SPDX-License-Identifier: Apache-2.0

[CmdletBinding()]
param(
    [string]$Repo = $(if ($env:PHASE_RELEASE_REPO) { $env:PHASE_RELEASE_REPO } else { "msitarzewski/phase" }),
    [string]$Tag = $(if ($env:PHASE_RELEASE_TAG) { $env:PHASE_RELEASE_TAG } else { "latest" }),
    [string]$FromDir = "",
    [Alias("App")][switch]$Desktop,
    [switch]$Silent,
    [switch]$AllowUnsigned,
    [string]$ExpectedPublisher = "",
    [string]$InstallDir = $(if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA "LUCID\bin" } else { throw "LOCALAPPDATA is not set" })
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

if ($PSVersionTable.PSEdition -eq "Desktop") {
    # Windows PowerShell 5.1 (.NET Framework 4.8) may default to older TLS protocols.
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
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
    param([Parameter(Mandatory = $true)][string]$Repository)

    Write-Host "Resolving the latest published LUCID release..."
    $releases = @(
        Invoke-RestMethod `
            -Uri "https://api.github.com/repos/$Repository/releases?per_page=1" `
            -Headers @{
                Accept = "application/vnd.github+json"
                "User-Agent" = "LUCID-Installer"
            }
    )
    $release = $releases | Where-Object { -not $_.draft } | Select-Object -First 1
    if ($null -eq $release -or [string]::IsNullOrWhiteSpace([string]$release.tag_name)) {
        throw "GitHub did not return a latest release tag for $Repository"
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

function Assert-LucidAuthenticode {
    param([Parameter(Mandatory = $true)][string]$FilePath)

    $sig = Get-AuthenticodeSignature -LiteralPath $FilePath
    if ($AllowUnsigned -and $sig.Status -eq "NotSigned" -and
        $null -eq $sig.SignerCertificate -and $null -eq $sig.TimeStamperCertificate) {
        Write-Warning "Installing an unsigned test build because -AllowUnsigned was supplied."
        return
    }
    if ($sig.Status -ne "Valid" -or $null -eq $sig.SignerCertificate -or
        $null -eq $sig.TimeStamperCertificate) {
        throw "A valid, timestamped Authenticode signature is required for $FilePath (status: $($sig.Status))."
    }
    $eku = $sig.SignerCertificate.Extensions | Where-Object { $_.Oid.Value -eq "2.5.29.37" }
    if ($null -eq $eku -or "1.3.6.1.5.5.7.3.3" -notin $eku.EnhancedKeyUsages.Value) {
        throw "The signer does not have the Code Signing certificate EKU."
    }
    if ($ExpectedPublisher -and $sig.SignerCertificate.Subject -cne $ExpectedPublisher) {
        throw "The installer signature does not match the expected publisher."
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
            $Tag = Resolve-LucidTag -Repository $Repo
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
        $launch = @{ FilePath = $archivePath; Wait = $true; PassThru = $true }
        if ($Silent) {
            $launch.ArgumentList = "/S"
        }
        $proc = Start-Process @launch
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
