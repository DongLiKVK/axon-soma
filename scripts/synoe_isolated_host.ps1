<#
.SYNOPSIS
    Isolated host lifecycle and configuration-recovery proof script for Soma (Synoe Master Host).

.DESCRIPTION
    Manages an isolated loopback Soma host (`soma-desktop.exe` or fallback `soma-core.exe`)
    with strict environment isolation (`SOMA_DATA_DIR`, `SOMA_WORKSPACE`, `CODEX_HOME`,
    `SOMA_NO_ENGINE=1`) and read-only pre/post integrity snapshots of the main repository
    and `$HOME\.codex`.

    Binary & Auth Handling:
      - `soma-desktop.exe` (preferred):
          Launched with:
            --host 127.0.0.1 --port <port> --data-dir <DataDir> [--workspace <Workspace>]
            --no-launch [--no-engine]
          Startup banner JSON on stdout reports `listening` URL (does NOT print the auth token
          or write a token file). Protected `/v1/*` and `/desktop/*` routes require the per-launch
          session token (`DesktopSecurity`). This script performs an unauthenticated `GET /` on
          the isolated loopback URL, reads `Set-Cookie: soma_session=<64-hex-token>`, keeps the
          token in memory only (never logged or written to disk), and passes it via
          `X-Soma-Token` header on subsequent HTTP calls.
          Shutdown: writes a non-empty line to stdin (`wait_for_headless_exit`), then verifies
          zero surviving processes in the recorded PID tree.
      - `soma-core.exe` (fallback):
          Launched with:
            serve --host 127.0.0.1 --port <port> --data-dir <DataDir> [--workspace <Workspace>]
            [--no-engine]
          (`soma-core serve` has no `--no-launch` flag and no per-launch auth token middleware.)
          Startup banner JSON on stdout reports `listening` URL.
          Shutdown: writes a non-empty line to stdin, then verifies zero surviving processes in
          the recorded PID tree.

    Standalone `-Action start` / `-Action stop`:
      Because a separate `-Action stop` invocation does not inherit the child's stdin pipe,
      `stop` validates the recorded PID + process name + start timestamp from `-StateFile`
      before terminating ONLY that exact PID tree and verifying zero survivors.
      `-Action verify-cycle` holds the stdin pipe in-process so both host #1 and host #2
      perform clean graceful stdin-line shutdowns.

    Safety invariants:
      - Never modifies or writes to `-MainRepo` (`git --no-optional-locks` read-only queries).
      - Never modifies or prints contents of `$HOME\.codex` (only relative names + SHA-256 of
        top-level config/toml/json files).
      - Never kills processes by image name; only kills recorded PIDs from this host launch.
#>
[CmdletBinding()]
param(
    [ValidateSet('start', 'stop', 'verify-cycle')]
    [string]$Action = 'verify-cycle',

    [string]$DataDir = '',

    [string]$Workspace = '',

    [string]$MainRepo = 'D:\Synoe\Soma',

    [string]$BinaryPath = '',

    [int]$Port = 0,

    [string]$StateFile = '',

    [string]$ReportPath = '',

    [string]$EngineUrl = '',

    [int]$StartupTimeoutSec = 20,

    [int]$StopTimeoutMs = 5000,

    [int]$HttpTimeoutMs = 10000
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8
$env:NO_COLOR = '1'
if ($PSStyle) {
    $PSStyle.OutputRendering = 'PlainText'
}

$WorktreeRoot = Split-Path -Parent $PSScriptRoot
$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)

function Write-Utf8File {
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][string]$Content
    )
    $parent = Split-Path -Parent $Path
    if (-not [string]::IsNullOrWhiteSpace($parent) -and -not (Test-Path -LiteralPath $parent)) {
        [void](New-Item -ItemType Directory -Path $parent -Force)
    }
    [System.IO.File]::WriteAllText($Path, $Content, $Utf8NoBom)
}

function Get-StringSha256 {
    param([Parameter(Mandatory)][AllowEmptyString()][string]$Text)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = $Utf8NoBom.GetBytes($Text)
        $hash = $sha.ComputeHash($bytes)
        return ([System.BitConverter]::ToString($hash)).Replace('-', '').ToLowerInvariant()
    } finally {
        $sha.Dispose()
    }
}

function Get-FileSha256Hex {
    param([Parameter(Mandatory)][string]$Path)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    try {
        $hash = $sha.ComputeHash($stream)
        return ([System.BitConverter]::ToString($hash)).Replace('-', '').ToLowerInvariant()
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
}

function Quote-WindowsArg {
    param([Parameter(Mandatory)][AllowEmptyString()][string]$Value)
    if ($Value.Length -eq 0) {
        return '""'
    }
    if ($Value -notmatch '[\s"]') {
        return $Value
    }
    $sb = [System.Text.StringBuilder]::new()
    [void]$sb.Append('"')
    $backslashes = 0
    foreach ($ch in $Value.ToCharArray()) {
        if ($ch -eq '\') {
            $backslashes++
        } elseif ($ch -eq '"') {
            [void]$sb.Append('\', ($backslashes * 2) + 1)
            [void]$sb.Append('"')
            $backslashes = 0
        } else {
            if ($backslashes -gt 0) {
                [void]$sb.Append('\', $backslashes)
                $backslashes = 0
            }
            [void]$sb.Append($ch)
        }
    }
    if ($backslashes -gt 0) {
        [void]$sb.Append('\', $backslashes * 2)
    }
    [void]$sb.Append('"')
    return $sb.ToString()
}

function Invoke-GitReadOnly {
    param(
        [Parameter(Mandatory)][string]$RepoPath,
        [Parameter(Mandatory)][string[]]$GitArgs
    )
    $allArgs = @('--no-optional-locks', '-C', $RepoPath) + $GitArgs
    $raw = & git @allArgs 2>&1
    $code = $LASTEXITCODE
    if ($null -eq $code) { $code = 0 }
    $lines = @()
    if ($null -ne $raw) {
        $lines = @($raw | ForEach-Object { [string]$_ })
    }
    return [ordered]@{
        exit_code = [int]$code
        lines     = $lines
    }
}

function Get-RepoSnapshot {
    param([Parameter(Mandatory)][string]$RepoPath)
    if ([string]::IsNullOrWhiteSpace($RepoPath) -or -not (Test-Path -LiteralPath $RepoPath)) {
        return [ordered]@{
            exists        = $false
            path          = $RepoPath
            head          = ''
            branch        = ''
            status_lines  = @()
            status_sha256 = ''
            is_clean      = $false
            error         = 'repo path does not exist'
        }
    }

    $headRes = Invoke-GitReadOnly -RepoPath $RepoPath -GitArgs @('rev-parse', 'HEAD')
    $branchRes = Invoke-GitReadOnly -RepoPath $RepoPath -GitArgs @('branch', '--show-current')
    $statusRes = Invoke-GitReadOnly -RepoPath $RepoPath -GitArgs @('status', '--porcelain')

    if ($headRes.exit_code -ne 0 -or $statusRes.exit_code -ne 0) {
        $errText = (@($headRes.lines) + @($statusRes.lines)) -join ' | '
        return [ordered]@{
            exists        = $true
            path          = $RepoPath
            head          = ''
            branch        = ''
            status_lines  = @()
            status_sha256 = ''
            is_clean      = $false
            error         = "git snapshot failed: $errText"
        }
    }

    $head = ($headRes.lines -join "`n").Trim()
    $branch = ($branchRes.lines -join "`n").Trim()
    $statusLines = @($statusRes.lines | Where-Object { $_ -ne '' })
    $statusJoined = $statusLines -join "`n"
    $statusSha = Get-StringSha256 -Text $statusJoined

    return [ordered]@{
        exists        = $true
        path          = $RepoPath
        head          = $head
        branch        = $branch
        status_lines  = $statusLines
        status_sha256 = $statusSha
        is_clean      = ($statusLines.Count -eq 0)
        error         = ''
    }
}

function Get-CodexSnapshot {
    $codexDir = Join-Path $HOME '.codex'
    if (-not (Test-Path -LiteralPath $codexDir)) {
        return [ordered]@{
            exists             = $false
            path               = $codexDir
            entries            = @()
            hashed_files       = @()
            fingerprint_sha256 = (Get-StringSha256 -Text 'absent')
            error              = ''
        }
    }

    $entries = [System.Collections.Generic.List[string]]::new()
    $hashedFiles = [System.Collections.Generic.List[object]]::new()
    $fpParts = [System.Collections.Generic.List[string]]::new()

    try {
        $items = @(Get-ChildItem -LiteralPath $codexDir -Force -ErrorAction Stop | Sort-Object Name)
        foreach ($item in $items) {
            $relName = $item.Name
            $kind = if ($item.PSIsContainer) { 'dir' } else { 'file' }
            $entries.Add("${kind}:${relName}") | Out-Null

            $shouldHash = (-not $item.PSIsContainer) -and (
                $relName -match '(?i)(^config|\.toml$|\.json$)'
            )
            if ($shouldHash) {
                $digest = Get-FileSha256Hex -Path $item.FullName
                $hashedFiles.Add([ordered]@{
                    name   = $relName
                    bytes  = [int64]$item.Length
                    sha256 = $digest
                }) | Out-Null
                $fpParts.Add("file:${relName}:sha256=${digest}:len=$($item.Length)") | Out-Null
            } elseif (-not $item.PSIsContainer) {
                $mtime = $item.LastWriteTimeUtc.ToString('o')
                $fpParts.Add("file:${relName}:len=$($item.Length):mtime=${mtime}") | Out-Null
            } else {
                $fpParts.Add("dir:${relName}") | Out-Null
            }
        }
    } catch {
        return [ordered]@{
            exists             = $true
            path               = $codexDir
            entries            = @()
            hashed_files       = @()
            fingerprint_sha256 = ''
            error              = $_.Exception.Message
        }
    }

    $fingerprint = Get-StringSha256 -Text ($fpParts -join "`n")
    return [ordered]@{
        exists             = $true
        path               = $codexDir
        entries            = @($entries.ToArray())
        hashed_files       = @($hashedFiles.ToArray())
        fingerprint_sha256 = $fingerprint
        error              = ''
    }
}

function Compare-Snapshots {
    param(
        [Parameter(Mandatory)]$Pre,
        [Parameter(Mandatory)]$Post
    )
    $diffs = [System.Collections.Generic.List[string]]::new()

    $preRepo = $Pre.main_repo
    $postRepo = $Post.main_repo
    $mainRepoUnchanged = $true
    if ([string]$preRepo.error -ne '' -or [string]$postRepo.error -ne '') {
        $mainRepoUnchanged = $false
        $diffs.Add("main_repo snapshot error: pre='$($preRepo.error)' post='$($postRepo.error)'") | Out-Null
    } else {
        if ([bool]$preRepo.exists -ne [bool]$postRepo.exists) {
            $mainRepoUnchanged = $false
            $diffs.Add('main_repo existence changed') | Out-Null
        }
        if ([string]$preRepo.head -ne [string]$postRepo.head) {
            $mainRepoUnchanged = $false
            $diffs.Add("main_repo HEAD changed: $($preRepo.head) -> $($postRepo.head)") | Out-Null
        }
        if ([string]$preRepo.branch -ne [string]$postRepo.branch) {
            $mainRepoUnchanged = $false
            $diffs.Add("main_repo branch changed: $($preRepo.branch) -> $($postRepo.branch)") | Out-Null
        }
        if ([string]$preRepo.status_sha256 -ne [string]$postRepo.status_sha256) {
            $mainRepoUnchanged = $false
            $diffs.Add("main_repo status --porcelain changed: $($preRepo.status_sha256) -> $($postRepo.status_sha256)") | Out-Null
        }
    }

    $preCodex = $Pre.codex_config
    $postCodex = $Post.codex_config
    $codexUnchanged = $true
    if ([string]$preCodex.error -ne '' -or [string]$postCodex.error -ne '') {
        $codexUnchanged = $false
        $diffs.Add("codex_config snapshot error: pre='$($preCodex.error)' post='$($postCodex.error)'") | Out-Null
    } else {
        if ([bool]$preCodex.exists -ne [bool]$postCodex.exists) {
            $codexUnchanged = $false
            $diffs.Add('codex_config existence changed') | Out-Null
        }
        if ([string]$preCodex.fingerprint_sha256 -ne [string]$postCodex.fingerprint_sha256) {
            $codexUnchanged = $false
            $diffs.Add("codex_config fingerprint changed: $($preCodex.fingerprint_sha256) -> $($postCodex.fingerprint_sha256)") | Out-Null
        }
    }

    return [ordered]@{
        main_repo_unchanged    = $mainRepoUnchanged
        codex_config_unchanged = $codexUnchanged
        differences            = @($diffs.ToArray())
    }
}

function Find-FreeLoopbackPort {
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    try {
        $listener.Start()
        return [int]([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
    } finally {
        $listener.Stop()
    }
}

function Test-LoopbackPortOpen {
    param(
        [Parameter(Mandatory)][int]$TargetPort,
        [int]$TimeoutMs = 200
    )
    $client = [System.Net.Sockets.TcpClient]::new()
    try {
        $iar = $client.BeginConnect('127.0.0.1', $TargetPort, $null, $null)
        if (-not $iar.AsyncWaitHandle.WaitOne($TimeoutMs, $false)) {
            return $false
        }
        $client.EndConnect($iar)
        return $true
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

function Get-BinaryKind {
    param([Parameter(Mandatory)][string]$ResolvedPath)
    $leaf = (Split-Path -Leaf $ResolvedPath).ToLowerInvariant()
    if ($leaf -match '^soma-desktop(\.exe)?$') {
        return 'soma-desktop'
    }
    if ($leaf -match '^soma-core(\.exe)?$') {
        return 'soma-core'
    }
    throw "Unsupported host binary name '$leaf' (expected soma-desktop.exe or soma-core.exe)"
}

function Resolve-HostBinary {
    param(
        [string]$RequestedPath,
        [Parameter(Mandatory)][string]$RootDir
    )
    if (-not [string]::IsNullOrWhiteSpace($RequestedPath)) {
        if (-not (Test-Path -LiteralPath $RequestedPath)) {
            throw "Specified -BinaryPath does not exist: $RequestedPath"
        }
        $resolved = (Resolve-Path -LiteralPath $RequestedPath).Path
        $kind = Get-BinaryKind -ResolvedPath $resolved
        return [ordered]@{
            path      = $resolved
            kind      = $kind
            auth_mode = $(if ($kind -eq 'soma-desktop') { 'per_launch_cookie_x_soma_token' } else { 'none_soma_core_serve' })
            fallback  = $false
        }
    }

    $candidates = @(
        @{ path = (Join-Path $RootDir 'target\release\soma-desktop.exe'); kind = 'soma-desktop'; fallback = $false },
        @{ path = (Join-Path $RootDir 'target\debug\soma-desktop.exe');   kind = 'soma-desktop'; fallback = $false },
        @{ path = (Join-Path $RootDir 'target\release\soma-core.exe');    kind = 'soma-core';    fallback = $true  },
        @{ path = (Join-Path $RootDir 'target\debug\soma-core.exe');      kind = 'soma-core';    fallback = $true  }
    )
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c.path) {
            $resolved = (Resolve-Path -LiteralPath $c.path).Path
            $kind = [string]$c.kind
            return [ordered]@{
                path      = $resolved
                kind      = $kind
                auth_mode = $(if ($kind -eq 'soma-desktop') { 'per_launch_cookie_x_soma_token' } else { 'none_soma_core_serve' })
                fallback  = [bool]$c.fallback
            }
        }
    }

    $searched = ($candidates | ForEach-Object { $_.path }) -join '; '
    throw "No built soma-desktop.exe or soma-core.exe found. Searched: $searched. Pass -BinaryPath explicitly."
}

function Build-HostArguments {
    param(
        [Parameter(Mandatory)][string]$BinaryKind,
        [Parameter(Mandatory)][int]$BindPort,
        [Parameter(Mandatory)][string]$ResolvedDataDir,
        [string]$ResolvedWorkspace,
        [string]$ExplicitEngineUrl
    )
    $argsList = [System.Collections.Generic.List[string]]::new()
    if ($BinaryKind -eq 'soma-core') {
        $argsList.Add('serve') | Out-Null
    }
    $argsList.Add('--host') | Out-Null
    $argsList.Add('127.0.0.1') | Out-Null
    $argsList.Add('--port') | Out-Null
    $argsList.Add([string]$BindPort) | Out-Null
    $argsList.Add('--data-dir') | Out-Null
    $argsList.Add($ResolvedDataDir) | Out-Null
    if (-not [string]::IsNullOrWhiteSpace($ResolvedWorkspace)) {
        $argsList.Add('--workspace') | Out-Null
        $argsList.Add($ResolvedWorkspace) | Out-Null
    }
    if ($BinaryKind -eq 'soma-desktop') {
        $argsList.Add('--no-launch') | Out-Null
    }
    if ([string]::IsNullOrWhiteSpace($ExplicitEngineUrl)) {
        $argsList.Add('--no-engine') | Out-Null
    } else {
        $argsList.Add('--engine-url') | Out-Null
        $argsList.Add($ExplicitEngineUrl) | Out-Null
    }
    return @($argsList.ToArray())
}

function Wait-HostListening {
    param(
        [Parameter(Mandatory)][System.Diagnostics.Process]$Process,
        [Parameter(Mandatory)][int]$ExpectedPort,
        [Parameter(Mandatory)][int]$TimeoutSec
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $deadlineMs = $TimeoutSec * 1000
    $stdoutTask = $Process.StandardOutput.ReadLineAsync()
    $bannerRaw = ''
    $bannerObj = $null
    $baseUrl = ''
    $boundPort = $ExpectedPort

    while ($sw.ElapsedMilliseconds -lt $deadlineMs) {
        if ($Process.HasExited) {
            $stderrText = ''
            try {
                $stderrText = $Process.StandardError.ReadToEnd().Trim()
            } catch {
                $stderrText = ''
            }
            throw "Isolated host exited early (code $($Process.ExitCode)). stderr: $stderrText"
        }

        if ($stdoutTask.IsCompleted) {
            $line = $null
            if (-not $stdoutTask.IsFaulted -and -not $stdoutTask.IsCanceled) {
                $line = $stdoutTask.Result
            }
            if ($null -ne $line) {
                $trimmed = $line.Trim()
                if ($trimmed.Length -gt 0 -and $bannerRaw.Length -eq 0) {
                    $bannerRaw = $trimmed
                    try {
                        $parsed = $trimmed | ConvertFrom-Json
                        $bannerObj = $parsed
                        if ($parsed -is [System.Management.Automation.PSCustomObject] -and $parsed.PSObject.Properties['listening'] -and -not [string]::IsNullOrWhiteSpace([string]$parsed.listening)) {
                            $baseUrl = ([string]$parsed.listening).TrimEnd('/')
                            $uri = [System.Uri]::new($baseUrl)
                            $boundPort = [int]$uri.Port
                        }
                    } catch {
                        $bannerObj = $null
                    }
                }
                if ([string]::IsNullOrWhiteSpace($baseUrl)) {
                    $stdoutTask = $Process.StandardOutput.ReadLineAsync()
                }
            }
        }

        if ($boundPort -gt 0 -and (Test-LoopbackPortOpen -TargetPort $boundPort -TimeoutMs 150)) {
            if ([string]::IsNullOrWhiteSpace($baseUrl)) {
                $baseUrl = "http://127.0.0.1:$boundPort"
            }
            $sw.Stop()
            return [ordered]@{
                base_url    = $baseUrl
                port        = $boundPort
                banner_raw  = $bannerRaw
                banner_json = $bannerObj
                wait_ms     = [int]$sw.ElapsedMilliseconds
            }
        }

        Start-Sleep -Milliseconds 100
    }

    $sw.Stop()
    throw "Timed out waiting for isolated host to listen within ${TimeoutSec}s (expected port $ExpectedPort, last banner: $bannerRaw)"
}

function Start-IsolatedHostProcess {
    param(
        [Parameter(Mandatory)]$BinaryInfo,
        [Parameter(Mandatory)][string]$ResolvedDataDir,
        [Parameter(Mandatory)][string]$ResolvedWorkspace,
        [Parameter(Mandatory)][int]$RequestedPort,
        [string]$ExplicitEngineUrl,
        [Parameter(Mandatory)][int]$TimeoutSec
    )
    $codexHome = Join-Path $ResolvedDataDir 'codex-home'
    if (-not (Test-Path -LiteralPath $ResolvedDataDir)) {
        [void](New-Item -ItemType Directory -Path $ResolvedDataDir -Force)
    }
    if (-not (Test-Path -LiteralPath $codexHome)) {
        [void](New-Item -ItemType Directory -Path $codexHome -Force)
    }

    $bindPort = if ($RequestedPort -gt 0) { $RequestedPort } else { Find-FreeLoopbackPort }
    $argArray = Build-HostArguments -BinaryKind $BinaryInfo.kind -BindPort $bindPort -ResolvedDataDir $ResolvedDataDir -ResolvedWorkspace $ResolvedWorkspace -ExplicitEngineUrl $ExplicitEngineUrl
    $argString = ($argArray | ForEach-Object { Quote-WindowsArg -Value $_ }) -join ' '

    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = [string]$BinaryInfo.path
    $psi.Arguments = $argString
    $psi.WorkingDirectory = $ResolvedWorkspace
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = $Utf8NoBom
    $psi.StandardErrorEncoding = $Utf8NoBom

    # Strict child environment isolation (never modifies caller process env).
    $psi.EnvironmentVariables['SOMA_DATA_DIR'] = $ResolvedDataDir
    $psi.EnvironmentVariables['SOMA_WORKSPACE'] = $ResolvedWorkspace
    $psi.EnvironmentVariables['CODEX_HOME'] = $codexHome
    $psi.EnvironmentVariables['NO_COLOR'] = '1'
    if ([string]::IsNullOrWhiteSpace($ExplicitEngineUrl)) {
        $psi.EnvironmentVariables['SOMA_NO_ENGINE'] = '1'
        if ($psi.EnvironmentVariables.ContainsKey('AXON_MCP_TOKEN')) {
            [void]$psi.EnvironmentVariables.Remove('AXON_MCP_TOKEN')
        }
    } else {
        if ($psi.EnvironmentVariables.ContainsKey('SOMA_NO_ENGINE')) {
            [void]$psi.EnvironmentVariables.Remove('SOMA_NO_ENGINE')
        }
        $psi.EnvironmentVariables['SOMA_ENGINE_URL'] = $ExplicitEngineUrl
    }

    $proc = [System.Diagnostics.Process]::new()
    $proc.StartInfo = $psi
    if (-not $proc.Start()) {
        throw "Failed to start isolated host process: $($BinaryInfo.path)"
    }

    $startTimeUtc = ''
    try {
        $startTimeUtc = $proc.StartTime.ToUniversalTime().ToString('o')
    } catch {
        $startTimeUtc = (Get-Date).ToUniversalTime().ToString('o')
    }

    try {
        $listen = Wait-HostListening -Process $proc -ExpectedPort $bindPort -TimeoutSec $TimeoutSec
    } catch {
        [void](Stop-HostProcessTree -RootPid $proc.Id -ProcessObject $proc -ExpectedStartTimeUtc $startTimeUtc -GracefulTimeoutMs 1500)
        throw
    }

    return [ordered]@{
        process        = $proc
        pid            = [int]$proc.Id
        process_name   = [string]$proc.ProcessName
        start_time_utc = $startTimeUtc
        base_url       = [string]$listen.base_url
        port           = [int]$listen.port
        wait_ms        = [int]$listen.wait_ms
        banner_json    = $listen.banner_json
        codex_home     = $codexHome
        args           = $argArray
    }
}

function Get-DescendantProcessRecords {
    param([Parameter(Mandatory)][int]$RootPid)
    $all = @()
    try {
        $all = @(Get-CimInstance -ClassName Win32_Process -Property ProcessId,ParentProcessId,Name,CreationDate -ErrorAction Stop)
    } catch {
        return @()
    }

    $byParent = @{}
    foreach ($p in $all) {
        $ppid = [int]$p.ParentProcessId
        if (-not $byParent.ContainsKey($ppid)) {
            $byParent[$ppid] = [System.Collections.Generic.List[object]]::new()
        }
        $byParent[$ppid].Add($p) | Out-Null
    }

    $visited = [System.Collections.Generic.HashSet[int]]::new()
    $queue = [System.Collections.Generic.Queue[int]]::new()
    $result = [System.Collections.Generic.List[object]]::new()
    [void]$visited.Add($RootPid)
    $queue.Enqueue($RootPid)

    while ($queue.Count -gt 0) {
        $current = $queue.Dequeue()
        if (-not $byParent.ContainsKey($current)) {
            continue
        }
        foreach ($child in $byParent[$current]) {
            $cid = [int]$child.ProcessId
            if ($visited.Add($cid)) {
                $result.Add([ordered]@{
                    pid  = $cid
                    name = [string]$child.Name
                }) | Out-Null
                $queue.Enqueue($cid)
            }
        }
    }
    return @($result.ToArray())
}

function Test-PidAlive {
    param([Parameter(Mandatory)][int]$TargetPid)
    $p = Get-Process -Id $TargetPid -ErrorAction SilentlyContinue
    return ($null -ne $p)
}

function Stop-HostProcessTree {
    param(
        [Parameter(Mandatory)][int]$RootPid,
        [System.Diagnostics.Process]$ProcessObject = $null,
        [string]$ExpectedStartTimeUtc = '',
        [string]$ExpectedProcessName = '',
        [int]$GracefulTimeoutMs = 5000
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $gracefulExit = $false
    $stopMode = 'stdin_graceful'
    $exitCode = $null
    $forcedPids = [System.Collections.Generic.List[int]]::new()

    $targetProc = $ProcessObject
    if ($null -eq $targetProc) {
        $stopMode = 'recorded_pid_tree'
        $targetProc = Get-Process -Id $RootPid -ErrorAction SilentlyContinue
    }

    if ($null -eq $targetProc) {
        $sw.Stop()
        return [ordered]@{
            root_pid                = $RootPid
            already_exited          = $true
            stop_mode               = $stopMode
            graceful_exit           = $true
            exit_code               = $null
            descendant_count_before = 0
            forced_pids             = @()
            surviving_pids          = @()
            stop_elapsed_ms         = [int]$sw.ElapsedMilliseconds
        }
    }

    # Guard against PID reuse when stopping from a persisted StateFile.
    if ($null -eq $ProcessObject) {
        if (-not [string]::IsNullOrWhiteSpace($ExpectedProcessName)) {
            if ([string]$targetProc.ProcessName -ne $ExpectedProcessName) {
                throw "Refusing to stop PID $RootPid because process name '$($targetProc.ProcessName)' != expected '$ExpectedProcessName' (PID reuse detected)."
            }
        }
        if (-not [string]::IsNullOrWhiteSpace($ExpectedStartTimeUtc)) {
            try {
                $actualStart = $targetProc.StartTime.ToUniversalTime()
                $expectedStart = [DateTime]::Parse($ExpectedStartTimeUtc).ToUniversalTime()
                if ([math]::Abs(($actualStart - $expectedStart).TotalSeconds) -gt 2) {
                    throw "Refusing to stop PID $RootPid because start time '$($actualStart.ToString('o'))' != expected '$ExpectedStartTimeUtc' (PID reuse detected)."
                }
            } catch {
                if ($_.Exception.Message -like 'Refusing to stop PID*') { throw }
            }
        }
    }

    $descendantsBefore = @(Get-DescendantProcessRecords -RootPid $RootPid)

    if ($null -ne $ProcessObject -and -not $ProcessObject.HasExited) {
        try {
            $ProcessObject.StandardInput.WriteLine('quit')
            $ProcessObject.StandardInput.Flush()
            $ProcessObject.StandardInput.Close()
        } catch {
            # Process may have closed stdin already; fall through to wait/verify.
        }
        if ($ProcessObject.WaitForExit($GracefulTimeoutMs)) {
            $gracefulExit = $true
            $exitCode = [int]$ProcessObject.ExitCode
        }
    }

    # Force-kill children first, then root PID ONLY if still alive.
    $descToStop = @($descendantsBefore)
    [array]::Reverse($descToStop)
    foreach ($d in $descToStop) {
        $did = [int]$d.pid
        if (Test-PidAlive -TargetPid $did) {
            try {
                Stop-Process -Id $did -Force -ErrorAction Stop
                $forcedPids.Add($did) | Out-Null
            } catch {
                # Re-check below in surviving_pids.
            }
        }
    }

    if (Test-PidAlive -TargetPid $RootPid) {
        try {
            if ($null -ne $ProcessObject -and -not $ProcessObject.HasExited) {
                $ProcessObject.Kill()
                [void]$ProcessObject.WaitForExit(3000)
                $exitCode = [int]$ProcessObject.ExitCode
            } else {
                Stop-Process -Id $RootPid -Force -ErrorAction Stop
            }
            $forcedPids.Add($RootPid) | Out-Null
        } catch {
            # Re-check below in surviving_pids.
        }
    } elseif ($null -ne $ProcessObject -and $null -eq $exitCode) {
        try {
            $exitCode = [int]$ProcessObject.ExitCode
        } catch {
            $exitCode = $null
        }
    }

    Start-Sleep -Milliseconds 150
    $surviving = [System.Collections.Generic.List[int]]::new()
    if (Test-PidAlive -TargetPid $RootPid) {
        $surviving.Add($RootPid) | Out-Null
    }
    foreach ($d in $descendantsBefore) {
        $did = [int]$d.pid
        if (Test-PidAlive -TargetPid $did) {
            $surviving.Add($did) | Out-Null
        }
    }

    if ($null -ne $ProcessObject) {
        try {
            $ProcessObject.Dispose()
        } catch {
            # Ignore dispose error.
        }
    }

    $sw.Stop()
    return [ordered]@{
        root_pid                = $RootPid
        already_exited          = $false
        stop_mode               = $stopMode
        graceful_exit           = $gracefulExit
        exit_code               = $exitCode
        descendant_count_before = $descendantsBefore.Count
        forced_pids             = @($forcedPids.ToArray())
        surviving_pids          = @($surviving.ToArray())
        stop_elapsed_ms         = [int]$sw.ElapsedMilliseconds
    }
}

function Get-DesktopSessionToken {
    param(
        [Parameter(Mandatory)][string]$BaseUrl,
        [int]$TimeoutMs = 5000
    )
    $req = [System.Net.HttpWebRequest]::Create("$BaseUrl/")
    $req.Method = 'GET'
    $req.Timeout = $TimeoutMs
    $req.ReadWriteTimeout = $TimeoutMs
    $req.AllowAutoRedirect = $false
    $req.Proxy = $null

    $resp = $null
    try {
        $resp = [System.Net.HttpWebResponse]$req.GetResponse()
        $setCookieValues = $resp.Headers.GetValues('Set-Cookie')
        if ($null -ne $setCookieValues) {
            foreach ($hdr in $setCookieValues) {
                if ($hdr -match '(?:^|[;,]\s*)soma_session=([^;\s]+)') {
                    return $Matches[1]
                }
            }
        }
        return ''
    } finally {
        if ($null -ne $resp) {
            $resp.Close()
        }
    }
}

function Invoke-HostHttp {
    param(
        [Parameter(Mandatory)][ValidateSet('GET', 'POST')][string]$Method,
        [Parameter(Mandatory)][string]$Url,
        [string]$BodyJson = '',
        [string]$SessionToken = '',
        [int]$TimeoutMs = 10000
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $req = [System.Net.HttpWebRequest]::Create($Url)
    $req.Method = $Method
    $req.Timeout = $TimeoutMs
    $req.ReadWriteTimeout = $TimeoutMs
    $req.AllowAutoRedirect = $false
    $req.Proxy = $null
    $req.Accept = 'application/json'
    if (-not [string]::IsNullOrWhiteSpace($SessionToken)) {
        $req.Headers.Add('X-Soma-Token', $SessionToken)
    }
    if ($Method -eq 'POST') {
        $payload = if ([string]::IsNullOrEmpty($BodyJson)) { '{}' } else { $BodyJson }
        $bytes = $Utf8NoBom.GetBytes($payload)
        $req.ContentType = 'application/json; charset=utf-8'
        $req.ContentLength = $bytes.Length
        $reqStream = $req.GetRequestStream()
        try {
            $reqStream.Write($bytes, 0, $bytes.Length)
        } finally {
            $reqStream.Close()
        }
    }

    $resp = $null
    $status = 0
    $bodyText = ''
    $transportError = ''
    try {
        try {
            $resp = [System.Net.HttpWebResponse]$req.GetResponse()
        } catch [System.Net.WebException] {
            if ($null -ne $_.Exception.Response) {
                $resp = [System.Net.HttpWebResponse]$_.Exception.Response
            } else {
                $transportError = $_.Exception.Message
            }
        }
        if ($null -ne $resp) {
            $status = [int]$resp.StatusCode
            $stream = $resp.GetResponseStream()
            if ($null -ne $stream) {
                $reader = [System.IO.StreamReader]::new($stream, $Utf8NoBom)
                try {
                    $bodyText = $reader.ReadToEnd()
                } finally {
                    $reader.Close()
                    $stream.Close()
                }
            }
        }
    } finally {
        if ($null -ne $resp) {
            $resp.Close()
        }
        $sw.Stop()
    }

    $parsed = $null
    $isJson = $false
    $keys = @()
    if (-not [string]::IsNullOrWhiteSpace($bodyText)) {
        try {
            $parsed = $bodyText | ConvertFrom-Json
            $isJson = $true
            if ($parsed -is [System.Management.Automation.PSCustomObject]) {
                $keys = @($parsed.PSObject.Properties | ForEach-Object { $_.Name })
            }
        } catch {
            $isJson = $false
        }
    }

    $hasMergedWord = ($bodyText -match '"merged"') -or ($bodyText.Contains([string][char]0x5DF2 + [string][char]0x5408 + [string][char]0x5165))
    return [ordered]@{
        method              = $Method
        url                 = $Url
        status              = $status
        ok                  = ($status -ge 200 -and $status -lt 300)
        elapsed_ms          = [int]$sw.ElapsedMilliseconds
        is_json             = $isJson
        response_keys       = $keys
        contains_merged_ban = $hasMergedWord
        transport_error     = $transportError
        body_json           = $parsed
    }
}

function Format-HttpProbeReceipt {
    param([Parameter(Mandatory)]$Probe)
    return [ordered]@{
        method              = $Probe.method
        url                 = $Probe.url
        status              = $Probe.status
        ok                  = $Probe.ok
        elapsed_ms          = $Probe.elapsed_ms
        is_json             = $Probe.is_json
        response_keys       = @($Probe.response_keys)
        contains_merged_ban = [bool]$Probe.contains_merged_ban
        transport_error     = [string]$Probe.transport_error
    }
}

function Extract-StatusSummary {
    param($Probe)
    $summary = [ordered]@{
        status = [int]$Probe.status
        ok     = [bool]$Probe.ok
        keys   = @($Probe.response_keys)
    }
    if ($Probe.is_json -and $Probe.body_json -is [System.Management.Automation.PSCustomObject]) {
        foreach ($field in @('delivery_mode', 'offline_push_supported', 'missing_integrations', 'reopen_readonly', 'requires_confirmation', 'run_count', 'runs', 'active_runs')) {
            if ($Probe.body_json.PSObject.Properties[$field]) {
                $val = $Probe.body_json.PSObject.Properties[$field].Value
                if ($field -eq 'runs' -and $val -is [System.Array]) {
                    $summary['runs_count'] = $val.Count
                } else {
                    $summary[$field] = $val
                }
            }
        }
    }
    return $summary
}

# --- Main dispatch ---

$timestamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
if ([string]::IsNullOrWhiteSpace($DataDir)) {
    $DataDir = Join-Path $env:TEMP "synoe-isolated-host-$timestamp"
}
if ([string]::IsNullOrWhiteSpace($Workspace)) {
    $Workspace = $WorktreeRoot
}
if ([string]::IsNullOrWhiteSpace($StateFile)) {
    $StateFile = Join-Path $DataDir 'host_pid.json'
}

if ($Action -eq 'start') {
    $preSnapshot = [ordered]@{
        captured_at_utc = (Get-Date).ToUniversalTime().ToString('o')
        main_repo       = (Get-RepoSnapshot -RepoPath $MainRepo)
        codex_config    = (Get-CodexSnapshot)
    }
    $binaryInfo = Resolve-HostBinary -RequestedPath $BinaryPath -RootDir $WorktreeRoot
    $hostInfo = Start-IsolatedHostProcess -BinaryInfo $binaryInfo -ResolvedDataDir $DataDir -ResolvedWorkspace $Workspace -RequestedPort $Port -ExplicitEngineUrl $EngineUrl -TimeoutSec $StartupTimeoutSec

    $stateObj = [ordered]@{
        schema_version = 1
        pid            = $hostInfo.pid
        process_name   = $hostInfo.process_name
        start_time_utc = $hostInfo.start_time_utc
        port           = $hostInfo.port
        url            = $hostInfo.base_url
        data_dir       = $DataDir
        codex_home     = $hostInfo.codex_home
        workspace      = $Workspace
        main_repo      = $MainRepo
        binary_path    = $binaryInfo.path
        binary_kind    = $binaryInfo.kind
        auth_mode      = $binaryInfo.auth_mode
        pre_snapshot   = $preSnapshot
    }
    Write-Utf8File -Path $StateFile -Content ($stateObj | ConvertTo-Json -Depth 12)

    $receipt = [ordered]@{
        ok                  = $true
        action              = 'start'
        pid                 = $hostInfo.pid
        port                = $hostInfo.port
        url                 = $hostInfo.base_url
        state_file          = $StateFile
        data_dir            = $DataDir
        codex_home_isolated = $hostInfo.codex_home
        binary_path         = $binaryInfo.path
        binary_kind         = $binaryInfo.kind
        auth_mode           = $binaryInfo.auth_mode
        startup_wait_ms     = $hostInfo.wait_ms
        pre_snapshot        = $preSnapshot
    }
    Write-Output ($receipt | ConvertTo-Json -Depth 12)
    exit 0
}

if ($Action -eq 'stop') {
    if (-not (Test-Path -LiteralPath $StateFile)) {
        throw "State file not found: $StateFile"
    }
    $stateRaw = [System.IO.File]::ReadAllText($StateFile, $Utf8NoBom)
    $stateObj = $stateRaw | ConvertFrom-Json
    $targetMainRepo = if ($stateObj.PSObject.Properties['main_repo'] -and -not [string]::IsNullOrWhiteSpace([string]$stateObj.main_repo)) {
        [string]$stateObj.main_repo
    } else {
        $MainRepo
    }
    $expectedName = if ($stateObj.PSObject.Properties['process_name']) { [string]$stateObj.process_name } else { '' }
    $expectedStart = if ($stateObj.PSObject.Properties['start_time_utc']) { [string]$stateObj.start_time_utc } else { '' }

    $stopResult = Stop-HostProcessTree -RootPid ([int]$stateObj.pid) -ExpectedStartTimeUtc $expectedStart -ExpectedProcessName $expectedName -GracefulTimeoutMs $StopTimeoutMs
    $postSnapshot = [ordered]@{
        captured_at_utc = (Get-Date).ToUniversalTime().ToString('o')
        main_repo       = (Get-RepoSnapshot -RepoPath $targetMainRepo)
        codex_config    = (Get-CodexSnapshot)
    }
    $diff = Compare-Snapshots -Pre $stateObj.pre_snapshot -Post $postSnapshot
    $noLeaks = (@($stopResult.surviving_pids).Count -eq 0)
    $ok = $noLeaks -and [bool]$diff.main_repo_unchanged -and [bool]$diff.codex_config_unchanged

    $receipt = [ordered]@{
        ok                     = $ok
        action                 = 'stop'
        state_file             = $StateFile
        stop_result            = $stopResult
        main_repo_unchanged    = [bool]$diff.main_repo_unchanged
        codex_config_unchanged = [bool]$diff.codex_config_unchanged
        differences            = @($diff.differences)
        pre_snapshot           = $stateObj.pre_snapshot
        post_snapshot          = $postSnapshot
    }
    Write-Output ($receipt | ConvertTo-Json -Depth 12)
    if (-not $ok) {
        exit 1
    }
    exit 0
}

# --- verify-cycle ---
$binaryInfo = Resolve-HostBinary -RequestedPath $BinaryPath -RootDir $WorktreeRoot
$preSnapshot = [ordered]@{
    captured_at_utc = (Get-Date).ToUniversalTime().ToString('o')
    main_repo       = (Get-RepoSnapshot -RepoPath $MainRepo)
    codex_config    = (Get-CodexSnapshot)
}

$host1 = $null
$host2 = $null
$host1ExitedInfo = $null
$host2ExitedInfo = $null
$stop1 = $null
$stop2 = $null
$cycleError = ''
$probes = [ordered]@{}
$host1Summary = $null
$host2Summary = $null
$restartProbe = $null

try {
    $host1 = Start-IsolatedHostProcess -BinaryInfo $binaryInfo -ResolvedDataDir $DataDir -ResolvedWorkspace $Workspace -RequestedPort $Port -ExplicitEngineUrl $EngineUrl -TimeoutSec $StartupTimeoutSec
    $token1 = ''
    if ($binaryInfo.kind -eq 'soma-desktop') {
        $token1 = Get-DesktopSessionToken -BaseUrl $host1.base_url -TimeoutMs $HttpTimeoutMs
        $authProbe1 = Invoke-HostHttp -Method 'GET' -Url "$($host1.base_url)/desktop/meta" -SessionToken $token1 -TimeoutMs $HttpTimeoutMs
    } else {
        $authProbe1 = Invoke-HostHttp -Method 'GET' -Url "$($host1.base_url)/health" -TimeoutMs $HttpTimeoutMs
    }
    $probes['auth_probe'] = Format-HttpProbeReceipt -Probe $authProbe1

    $statusProbe1 = Invoke-HostHttp -Method 'GET' -Url "$($host1.base_url)/v1/synoe/master/status" -SessionToken $token1 -TimeoutMs $HttpTimeoutMs
    $probes['master_status_before_restart'] = Format-HttpProbeReceipt -Probe $statusProbe1
    $host1Summary = Extract-StatusSummary -Probe $statusProbe1

    if ($statusProbe1.status -eq 404) {
        $overviewProbe = Invoke-HostHttp -Method 'GET' -Url "$($host1.base_url)/v1/synoe/overview" -SessionToken $token1 -TimeoutMs $HttpTimeoutMs
        $probes['overview_fallback'] = Format-HttpProbeReceipt -Probe $overviewProbe
    }

    $nowUnixSec = [int64][System.DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $intakePayload = ([ordered]@{
        project             = 'soma-isolated-verify'
        goal_id             = 'goal-isolated-verify-01'
        run_id              = 'run_isolated_verify_01'
        baseline_commit     = '7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287'
        source              = 'external'
        goal_summary        = 'Synthetic isolated host verify-cycle intake probe (no real repo mutation)'
        acceptance_criteria = @('isolated host returns fail-closed authorization without mutating main repo or codex config')
        budget              = [ordered]@{
            max_total_tokens     = $null
            max_cost_micros      = $null
            max_remediations     = 2
            expires_at_sec       = ($nowUnixSec + 3600)
            free_pool_only       = $true
            unknown_cost_present = $true
            spent_tokens         = 0
            spent_cost_micros    = 0
            reserved_tokens      = 0
            unknown_items        = @('isolated_probe_external_cost_unmeasured')
        }
        worktree_isolated   = $true
    } | ConvertTo-Json -Depth 6 -Compress)
    $intakeProbe = Invoke-HostHttp -Method 'POST' -Url "$($host1.base_url)/v1/synoe/master/runs/intake" -BodyJson $intakePayload -SessionToken $token1 -TimeoutMs $HttpTimeoutMs
    $probes['master_runs_intake'] = Format-HttpProbeReceipt -Probe $intakeProbe

    $inboxPayload = ([ordered]@{ limit = 10 } | ConvertTo-Json -Compress)
    $inboxProbe = Invoke-HostHttp -Method 'POST' -Url "$($host1.base_url)/v1/synoe/master/inbox/poll" -BodyJson $inboxPayload -SessionToken $token1 -TimeoutMs $HttpTimeoutMs
    $probes['master_inbox_poll'] = Format-HttpProbeReceipt -Probe $inboxProbe

    $notifProbe = Invoke-HostHttp -Method 'GET' -Url "$($host1.base_url)/v1/synoe/master/notifications" -SessionToken $token1 -TimeoutMs $HttpTimeoutMs
    $probes['master_notifications'] = Format-HttpProbeReceipt -Probe $notifProbe

    $stop1 = Stop-HostProcessTree -RootPid $host1.pid -ProcessObject $host1.process -ExpectedStartTimeUtc $host1.start_time_utc -GracefulTimeoutMs $StopTimeoutMs
    $host1ExitedInfo = [ordered]@{
        pid            = $host1.pid
        port           = $host1.port
        url            = $host1.base_url
        startup_wait_ms = $host1.wait_ms
        token_acquired = (-not [string]::IsNullOrWhiteSpace($token1))
        stop_result    = $stop1
    }
    $host1 = $null

    # Restart host #2 on the SAME DataDir and a fresh free loopback port (unless explicit port reused).
    $restartPort = if ($Port -gt 0) { $Port } else { Find-FreeLoopbackPort }
    $host2 = Start-IsolatedHostProcess -BinaryInfo $binaryInfo -ResolvedDataDir $DataDir -ResolvedWorkspace $Workspace -RequestedPort $restartPort -ExplicitEngineUrl $EngineUrl -TimeoutSec $StartupTimeoutSec
    $token2 = ''
    if ($binaryInfo.kind -eq 'soma-desktop') {
        $token2 = Get-DesktopSessionToken -BaseUrl $host2.base_url -TimeoutMs $HttpTimeoutMs
    }
    $statusProbe2 = Invoke-HostHttp -Method 'GET' -Url "$($host2.base_url)/v1/synoe/master/status" -SessionToken $token2 -TimeoutMs $HttpTimeoutMs
    $restartProbe = Format-HttpProbeReceipt -Probe $statusProbe2
    $host2Summary = Extract-StatusSummary -Probe $statusProbe2
    if ($statusProbe2.status -eq 404) {
        $overviewProbe2 = Invoke-HostHttp -Method 'GET' -Url "$($host2.base_url)/v1/synoe/overview" -SessionToken $token2 -TimeoutMs $HttpTimeoutMs
        $probes['overview_fallback_after_restart'] = Format-HttpProbeReceipt -Probe $overviewProbe2
    }

    $stop2 = Stop-HostProcessTree -RootPid $host2.pid -ProcessObject $host2.process -ExpectedStartTimeUtc $host2.start_time_utc -GracefulTimeoutMs $StopTimeoutMs
    $host2ExitedInfo = [ordered]@{
        pid            = $host2.pid
        port           = $host2.port
        url            = $host2.base_url
        startup_wait_ms = $host2.wait_ms
        token_acquired = (-not [string]::IsNullOrWhiteSpace($token2))
        stop_result    = $stop2
    }
    $host2 = $null
} catch {
    $cycleError = $_.Exception.Message
} finally {
    if ($null -ne $host1) {
        $stop1 = Stop-HostProcessTree -RootPid $host1.pid -ProcessObject $host1.process -ExpectedStartTimeUtc $host1.start_time_utc -GracefulTimeoutMs 2000
    }
    if ($null -ne $host2) {
        $stop2 = Stop-HostProcessTree -RootPid $host2.pid -ProcessObject $host2.process -ExpectedStartTimeUtc $host2.start_time_utc -GracefulTimeoutMs 2000
    }
}

$postSnapshot = [ordered]@{
    captured_at_utc = (Get-Date).ToUniversalTime().ToString('o')
    main_repo       = (Get-RepoSnapshot -RepoPath $MainRepo)
    codex_config    = (Get-CodexSnapshot)
}
$diff = Compare-Snapshots -Pre $preSnapshot -Post $postSnapshot

$leakedPids = [System.Collections.Generic.List[int]]::new()
foreach ($sr in @($stop1, $stop2)) {
    if ($null -ne $sr) {
        foreach ($sp in @($sr.surviving_pids)) {
            $leakedPids.Add([int]$sp) | Out-Null
        }
    }
}

$mergedBanViolations = [System.Collections.Generic.List[string]]::new()
foreach ($k in $probes.Keys) {
    if ([bool]$probes[$k].contains_merged_ban) {
        $mergedBanViolations.Add($k) | Out-Null
    }
}
if ($null -ne $restartProbe -and [bool]$restartProbe.contains_merged_ban) {
    $mergedBanViolations.Add('restart_master_status') | Out-Null
}

$reportOk = (
    [string]::IsNullOrWhiteSpace($cycleError) -and
    [bool]$diff.main_repo_unchanged -and
    [bool]$diff.codex_config_unchanged -and
    ($leakedPids.Count -eq 0) -and
    ($mergedBanViolations.Count -eq 0)
)

$report = [ordered]@{
    schema_version         = 1
    ok                     = $reportOk
    action                 = 'verify-cycle'
    cycle_error            = $cycleError
    binary_path            = $binaryInfo.path
    binary_kind            = $binaryInfo.kind
    binary_fallback        = [bool]$binaryInfo.fallback
    auth_mode              = $binaryInfo.auth_mode
    data_dir               = $DataDir
    codex_home_isolated    = (Join-Path $DataDir 'codex-home')
    workspace              = $Workspace
    engine_disabled        = [string]::IsNullOrWhiteSpace($EngineUrl)
    main_repo_unchanged    = [bool]$diff.main_repo_unchanged
    codex_config_unchanged = [bool]$diff.codex_config_unchanged
    differences            = @($diff.differences)
    leaked_pids            = @($leakedPids.ToArray())
    merged_ban_violations  = @($mergedBanViolations.ToArray())
    host_1                 = $(if ($null -ne $host1ExitedInfo) { $host1ExitedInfo } else { [ordered]@{ stop_result = $stop1 } })
    http_probes            = $probes
    host_1_status_summary  = $host1Summary
    host_2                 = $(if ($null -ne $host2ExitedInfo) { $host2ExitedInfo } else { [ordered]@{ stop_result = $stop2 } })
    restart_probe          = $restartProbe
    host_2_status_summary  = $host2Summary
    pre_snapshot           = $preSnapshot
    post_snapshot          = $postSnapshot
}

$reportJson = $report | ConvertTo-Json -Depth 12
if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
    Write-Utf8File -Path $ReportPath -Content $reportJson
}
Write-Output $reportJson
if (-not $reportOk) {
    exit 1
}
exit 0
