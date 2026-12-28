[CmdletBinding()]
param(
    [string]$DataDir = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
if ([string]::IsNullOrWhiteSpace($DataDir)) {
    $DataDir = Join-Path $repoRoot '.local\synoe-progress'
} else {
    $DataDir = [System.IO.Path]::GetFullPath($DataDir)
}

$pidFile = Join-Path $DataDir 'server.pid'
if (-not (Test-Path -LiteralPath $pidFile)) {
    Write-Host "No server.pid found at $pidFile. Dashboard server is not running."
    exit 0
}

$raw = (Get-Content -LiteralPath $pidFile -Raw).Trim()
$targetPid = 0
if ($raw -match '^\d+$') {
    $targetPid = [int]$raw
} else {
    $parsed = $raw | ConvertFrom-Json
    if ($null -ne $parsed -and $null -ne $parsed.pid) {
        $targetPid = [int]$parsed.pid
    }
}

if ($targetPid -le 0) {
    throw "Invalid PID entry in $pidFile."
}

$proc = Get-Process -Id $targetPid -ErrorAction SilentlyContinue
if ($null -eq $proc) {
    Remove-Item -LiteralPath $pidFile -Force -ErrorAction SilentlyContinue
    Write-Host "Process $targetPid is not running. Removed stale $pidFile."
    exit 0
}

if ($proc.ProcessName -ine 'node') {
    throw "Refusing to stop PID $targetPid because process name is '$($proc.ProcessName)', expected 'node'."
}

Stop-Process -Id $targetPid -Force
Remove-Item -LiteralPath $pidFile -Force -ErrorAction SilentlyContinue
Write-Host "Stopped Synoe Progress Dashboard server (PID $targetPid) and removed $pidFile."
