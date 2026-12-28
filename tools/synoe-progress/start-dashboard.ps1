[CmdletBinding()]
param(
    [string]$SourceHtml = '',
    [int]$Port = 4781,
    [string]$DataDir = '',
    [string]$AxonUrl = 'http://127.0.0.1:4771',
    [switch]$NoBrowser
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Quote-Arg {
    param([string]$Value)
    return '"' + ($Value -replace '"', '\"') + '"'
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
if ([string]::IsNullOrWhiteSpace($DataDir)) {
    $DataDir = Join-Path $repoRoot '.local\synoe-progress'
} else {
    $DataDir = [System.IO.Path]::GetFullPath($DataDir)
}

if (-not (Get-Command node -ErrorAction SilentlyContinue)) {
    throw 'Node.js (`node`) was not found in PATH.'
}

New-Item -ItemType Directory -Path $DataDir -Force | Out-Null

$buildScript = Join-Path $repoRoot 'tools\synoe-progress\src\build_html.mjs'
$serverScript = Join-Path $repoRoot 'tools\synoe-progress\src\server.mjs'
$snapshotPath = Join-Path $DataDir 'Synoe-V1.1-实时开发进度看板.html'
$resolvedSourceHtml = ''

if (-not [string]::IsNullOrWhiteSpace($SourceHtml) -and (Test-Path -LiteralPath $SourceHtml)) {
    $resolvedSourceHtml = (Resolve-Path -LiteralPath $SourceHtml).Path
    & node $buildScript --source-html $resolvedSourceHtml --data-dir $DataDir --output $snapshotPath --mode offline
    if ($LASTEXITCODE -ne 0) {
        throw "build_html.mjs failed with exit code $LASTEXITCODE."
    }
}

$stdoutLog = Join-Path $DataDir 'server.stdout.log'
$stderrLog = Join-Path $DataDir 'server.stderr.log'
$argList = @(
    (Quote-Arg $serverScript),
    '--host', '127.0.0.1',
    '--port', "$Port",
    '--data-dir', (Quote-Arg $DataDir),
    '--source-html', (Quote-Arg $resolvedSourceHtml),
    '--axon-url', (Quote-Arg $AxonUrl)
)

$proc = Start-Process -FilePath 'node' `
    -ArgumentList $argList `
    -WorkingDirectory $repoRoot `
    -WindowStyle Hidden `
    -RedirectStandardOutput $stdoutLog `
    -RedirectStandardError $stderrLog `
    -PassThru

$healthUrl = "http://127.0.0.1:$Port/api/health"
$dashboardUrl = "http://127.0.0.1:$Port/"
$deadline = (Get-Date).AddSeconds(15)
$healthy = $false

while ((Get-Date) -lt $deadline) {
    if ($proc.HasExited) {
        $errDetail = if (Test-Path -LiteralPath $stderrLog) { (Get-Content -LiteralPath $stderrLog -Raw) } else { '' }
        throw "Dashboard server exited early (code $($proc.ExitCode)). $errDetail"
    }
    try {
        $resp = Invoke-WebRequest -Uri $healthUrl -UseBasicParsing -TimeoutSec 2
        if ($resp.StatusCode -ge 200 -and $resp.StatusCode -lt 300) {
            $healthy = $true
            break
        }
    } catch {
        Start-Sleep -Milliseconds 500
    }
}

if (-not $healthy) {
    throw "Timed out waiting for $healthUrl (15s). Check logs in $DataDir."
}

$pidFile = Join-Path $DataDir 'server.pid'
if (-not (Test-Path -LiteralPath $pidFile)) {
    @{ pid = $proc.Id; port = $Port; startedAt = (Get-Date).ToString('o') } | ConvertTo-Json -Compress | Set-Content -LiteralPath $pidFile -Encoding UTF8
}

Write-Host "Dashboard URL : $dashboardUrl"
Write-Host "Server PID    : $($proc.Id)"
Write-Host "Snapshot Path : $snapshotPath"
Write-Host "Stop Command  : ./tools/synoe-progress/stop-dashboard.ps1 -DataDir `"$DataDir`""

if (-not $NoBrowser) {
    Start-Process $dashboardUrl
}
