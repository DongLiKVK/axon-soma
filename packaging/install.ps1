# Axon Soma Windows Installer (PowerShell)
# Usage:
#   irm https://github.com/DongLiKVK/axon-soma/releases/latest/download/install.ps1 | iex
# Optional env vars:
#   SOMA_VERSION      - Release tag (e.g. "v0.1.0") or "latest" (default: "latest")
#   SOMA_MIRROR_URL   - Base download directory override (replaces GitHub releases download URL)
#   SOMA_INSTALL_DIR  - Target install directory (default: %LOCALAPPDATA%\AxonSoma\bin)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Repo = "DongLiKVK/axon-soma"
$Version = if (-not [string]::IsNullOrWhiteSpace($env:SOMA_VERSION)) { $env:SOMA_VERSION.Trim() } else { "latest" }
$InstallDir = if (-not [string]::IsNullOrWhiteSpace($env:SOMA_INSTALL_DIR)) {
    $env:SOMA_INSTALL_DIR.Trim()
} else {
    Join-Path $env:LOCALAPPDATA "AxonSoma\bin"
}

$Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToUpperInvariant()
$Target = switch ($Arch) {
    "X64"   { "x86_64-pc-windows-msvc" }
    "AMD64" { "x86_64-pc-windows-msvc" }
    default { throw "Unsupported Windows CPU architecture '$Arch'. Prebuilt CLI binaries currently target x86_64." }
}

if (-not [string]::IsNullOrWhiteSpace($env:SOMA_MIRROR_URL)) {
    $BaseUrl = $env:SOMA_MIRROR_URL.Trim().TrimEnd('/')
} elseif ($Version -eq "latest") {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $Tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("axon-soma-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    Write-Host "Fetching SHA256SUMS.txt from $BaseUrl ..."
    $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing

    $ExpectedHash = $null
    $ArchiveName = $null
    $Pattern = "^([0-9a-fA-F]{64})\s+\*?(axon-soma-cli-.*-$([Regex]::Escape($Target))\.zip)$"
    foreach ($Line in (Get-Content -Path $SumsPath)) {
        if ($Line.Trim() -match $Pattern) {
            $ExpectedHash = $Matches[1].ToLowerInvariant()
            $ArchiveName = $Matches[2]
            break
        }
    }
    if (-not $ArchiveName -or -not $ExpectedHash) {
        throw "Could not find a Windows CLI archive entry for target '$Target' in SHA256SUMS.txt."
    }

    Write-Host "Downloading $ArchiveName ..."
    $ArchivePath = Join-Path $TmpDir $ArchiveName
    Invoke-WebRequest -Uri "$BaseUrl/$ArchiveName" -OutFile $ArchivePath -UseBasicParsing

    $ActualHash = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        throw "SHA-256 verification failed for $ArchiveName! Expected $ExpectedHash, got $ActualHash. Aborting with no files installed."
    }
    Write-Host "SHA-256 verified: $ActualHash"

    $ExtractDir = Join-Path $TmpDir "extract"
    Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    foreach ($Bin in @("soma.exe", "soma-core.exe", "soma-tui.exe")) {
        $Src = Get-ChildItem -Path $ExtractDir -Filter $Bin -File -Recurse | Select-Object -First 1
        if (-not $Src) {
            throw "Expected binary '$Bin' was not found inside $ArchiveName."
        }
        Copy-Item -Path $Src.FullName -Destination (Join-Path $InstallDir $Bin) -Force
    }

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathEntries = if ([string]::IsNullOrWhiteSpace($UserPath)) { @() } else { $UserPath.Split(';', [StringSplitOptions]::RemoveEmptyEntries) }
    $AlreadyPresent = $false
    foreach ($Entry in $PathEntries) {
        if ($Entry.Trim().TrimEnd('\') -ieq $InstallDir.Trim().TrimEnd('\')) {
            $AlreadyPresent = $true
            break
        }
    }
    if (-not $AlreadyPresent) {
        $NewUserPath = if ([string]::IsNullOrWhiteSpace($UserPath)) { $InstallDir } else { "$UserPath;$InstallDir" }
        [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
        $env:Path = "$env:Path;$InstallDir"
        Write-Host "Added $InstallDir to your user PATH."
    }

    $SomaExe = Join-Path $InstallDir "soma.exe"
    Write-Host "Verifying installation..."
    & $SomaExe version
    Write-Host "Installed Axon Soma into $InstallDir (https://axonsoma.com)."
} finally {
    if (Test-Path -LiteralPath $TmpDir) {
        Remove-Item -LiteralPath $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
