<#
.SYNOPSIS
    End-to-end Desktop quality sweep for Axon Soma on Windows.

.DESCRIPTION
    Runs all 8 mandatory verification steps in order, tracks per-step status and
    duration, prints a structured summary report (including any screenshots under
    .local/runs/sweep-ui/), and exits non-zero if any step fails.
#>
[CmdletBinding()]
param(
    [switch]$StopOnFailure,
    [switch]$AllowLineBudgetWarnings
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

$RepoRoot = Split-Path -Parent $PSScriptRoot
$StepResults = [System.Collections.Generic.List[pscustomobject]]::new()
$StepWarnings = [System.Collections.Generic.List[string]]::new()
$OverallTimer = [System.Diagnostics.Stopwatch]::StartNew()

function Format-Duration {
    param([double]$Seconds)
    if ($Seconds -lt 60) {
        return ('{0:N2}s' -f $Seconds)
    }
    $mins = [int][math]::Floor($Seconds / 60)
    $rem = $Seconds - ($mins * 60)
    return ('{0}m {1:N1}s' -f $mins, $rem)
}

function Invoke-External {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @(),
        [string]$Label = ''
    )
    $display = if ($Label) { $Label } else { "$FilePath $($Arguments -join ' ')" }
    Write-Host "  >> $display"
    & $FilePath @Arguments
    $code = $LASTEXITCODE
    if ($null -eq $code) { $code = 0 }
    if ($code -ne 0) {
        throw "Command failed with exit code ${code}: $display"
    }
}

function Invoke-SweepStep {
    param(
        [Parameter(Mandatory)][int]$Number,
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][scriptblock]$Action
    )
    Write-Host ''
    Write-Host ("=" * 76)
    Write-Host ("STEP {0}/8: {1}" -f $Number, $Name)
    Write-Host ("=" * 76)

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $status = 'PASS'
    $detail = 'OK'
    try {
        $ret = & $Action
        if ($ret -is [string] -and -not [string]::IsNullOrWhiteSpace($ret)) {
            $detail = $ret
        }
    } catch {
        $status = 'FAIL'
        $detail = $_.Exception.Message
        Write-Host "  [FAIL] $detail" -ForegroundColor Red
    } finally {
        $sw.Stop()
    }

    $entry = [pscustomobject]@{
        Step     = $Number
        Name     = $Name
        Status   = $status
        Duration = $sw.Elapsed.TotalSeconds
        Detail   = $detail
    }
    $StepResults.Add($entry) | Out-Null

    $badge = if ($status -eq 'PASS') { '[PASS]' } else { '[FAIL]' }
    $color = if ($status -eq 'PASS') { 'Green' } else { 'Red' }
    Write-Host ("  {0} Step {1} ({2}) - {3}" -f $badge, $Number, (Format-Duration $entry.Duration), $detail) -ForegroundColor $color

    if ($status -eq 'FAIL' -and $StopOnFailure) {
        throw "Aborted on Step $Number failure (-StopOnFailure)"
    }
}

function Test-CodeHealthGate {
    Write-Host '  >> python -I -B -X utf8 scripts/check_code_health.py --json --diff-base HEAD'
    $rawLines = & python -I -B -X utf8 scripts/check_code_health.py --json --diff-base HEAD 2>&1
    $exitCode = $LASTEXITCODE
    if ($null -eq $exitCode) { $exitCode = 0 }
    $rawText = ($rawLines | Out-String).Trim()
    if ([string]::IsNullOrWhiteSpace($rawText)) {
        throw "check_code_health.py produced empty output (exit $exitCode)"
    }
    try {
        $report = $rawText | ConvertFrom-Json
    } catch {
        Write-Host $rawText
        throw "Failed to parse check_code_health.py JSON output (exit $exitCode): $($_.Exception.Message)"
    }

    $s = $report.summary
    $testDelta = ''
    if ($null -ne $s.PSObject.Properties['base_rev']) {
        $testDelta = " | diff-base=$($s.base_rev) (tests $($s.base_test_count) -> $($s.current_test_count))"
    }
    Write-Host ("  Code health summary: {0} prod .rs ({1} total .rs) across {2}/{3} crates | UI={4} | violations={5}, ratchet_warns={6}{7}" -f `
        $s.prod_rs_files_scanned, $s.all_rs_files_scanned, $s.prod_crates_scanned, $s.prod_crates_max, `
        $s.ui_files_scanned, $s.violations_count, $s.ratchet_warnings_count, $testDelta)

    $hardFailures = [System.Collections.Generic.List[string]]::new()
    $lineWarnings = [System.Collections.Generic.List[string]]::new()

    $poolPanelPath = Join-Path $RepoRoot 'apps/soma-desktop/ui/pool_v022_panel.js'
    if (Test-Path -LiteralPath $poolPanelPath -PathType Leaf) {
        $poolLines = @([System.IO.File]::ReadLines($poolPanelPath, [System.Text.Encoding]::UTF8)).Count
        if ($poolLines -gt 400) {
            $hardFailures.Add("ui_pool_panel_ceiling: apps/soma-desktop/ui/pool_v022_panel.js has $poolLines lines (hard ceiling 400)")
        }
    }

    $untrackedSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    $untrackedOut = & git ls-files --others --exclude-standard 2>$null
    if ($LASTEXITCODE -eq 0) {
        foreach ($u in @($untrackedOut)) {
            if (-not [string]::IsNullOrWhiteSpace($u)) {
                [void]$untrackedSet.Add($u.Replace('\', '/').Trim())
            }
        }
    }

    $lineBudgetRegex = [regex]::new('^(?:file_lines|ui_file_lines)\s+\((?:ratcheted|new_file)\):\s+([^\s]+)\s+has\s+')
    foreach ($v in @($report.violations)) {
        $vStr = [string]$v
        $m = $lineBudgetRegex.Match($vStr)
        if ($m.Success) {
            $relPath = $m.Groups[1].Value.Replace('\', '/')
            if ($untrackedSet.Contains($relPath)) {
                $hardFailures.Add("new_untracked_ceiling: $vStr")
            } else {
                $lineWarnings.Add($vStr)
            }
        } else {
            $hardFailures.Add($vStr)
        }
    }

    if ($hardFailures.Count -gt 0) {
        Write-Host "  Hard Violations ($($hardFailures.Count)):" -ForegroundColor Red
        foreach ($hf in $hardFailures) {
            Write-Host "    - $hf" -ForegroundColor Red
        }
    }

    if ($lineWarnings.Count -gt 0) {
        $tag = if ($AllowLineBudgetWarnings) { 'WARN' } else { 'FAIL' }
        $col = if ($AllowLineBudgetWarnings) { 'Yellow' } else { 'Red' }
        Write-Host "  Line-Budget Ceiling Overruns ($($lineWarnings.Count)) [$tag]:" -ForegroundColor $col
        foreach ($lw in $lineWarnings) {
            Write-Host "    - [$tag] $lw" -ForegroundColor $col
        }
    }

    if ($hardFailures.Count -gt 0) {
        throw "check_code_health.py failed with $($hardFailures.Count) hard violation(s)"
    }

    if ($lineWarnings.Count -gt 0) {
        if (-not $AllowLineBudgetWarnings) {
            throw "check_code_health.py failed with $($lineWarnings.Count) line-budget ceiling violation(s) (re-run with -AllowLineBudgetWarnings for WIP dirty tree)"
        }
        foreach ($lw in $lineWarnings) {
            $StepWarnings.Add("Step 1 [WARN]: $lw") | Out-Null
        }
        return "0 security/arch/anti-weakening violations ($($lineWarnings.Count) pre-existing dirty-tree line-budget [WARN])"
    }

    if ($exitCode -ne 0) {
        throw "check_code_health.py exited with code $exitCode"
    }
    return "check_code_health.py passed (0 violations)"
}

function Test-UiStaticGates {
    $uiDir = Join-Path $RepoRoot 'apps/soma-desktop/ui'
    if (-not (Test-Path -LiteralPath $uiDir -PathType Container)) {
        throw "UI directory not found: $uiDir"
    }

    $jsFiles = @(Get-ChildItem -LiteralPath $uiDir -Recurse -Filter '*.js' -File | Sort-Object FullName)
    if ($jsFiles.Count -eq 0) {
        throw "No .js files found under $uiDir"
    }

    $failures = [System.Collections.Generic.List[string]]::new()

    Write-Host "  Checking JS syntax via node --check ($($jsFiles.Count) files)..."
    foreach ($file in $jsFiles) {
        $rel = [System.IO.Path]::GetRelativePath($RepoRoot, $file.FullName).Replace('\', '/')
        $output = & node --check $file.FullName 2>&1
        if ($LASTEXITCODE -ne 0) {
            $msg = ($output | Out-String).Trim()
            $failures.Add("node --check failed for ${rel}: $msg")
        }
    }

    $scanFiles = @(Get-ChildItem -LiteralPath $uiDir -Recurse -File | Where-Object {
        $_.Extension.ToLowerInvariant() -in @('.js', '.html', '.css')
    } | Sort-Object FullName)

    $domSinkRegex = [regex]::new('\b(?:innerHTML|outerHTML|insertAdjacentHTML|document\.write)\b')
    $cdnRegex = [regex]::new('(?:unpkg\.com|jsdelivr\.net|cdnjs\.|fonts\.googleapis\.com)', [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)
    $extTagRegex = [regex]::new('<(?:script|link)\b[^>]*\b(?:src|href)\s*=\s*["'']https?://', [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)

    Write-Host "  Scanning $($scanFiles.Count) UI files for forbidden DOM sinks and external CDNs..."
    foreach ($file in $scanFiles) {
        $rel = [System.IO.Path]::GetRelativePath($RepoRoot, $file.FullName).Replace('\', '/')
        $text = [System.IO.File]::ReadAllText($file.FullName, [System.Text.Encoding]::UTF8)
        $lines = $text -split "`r?`n"

        for ($i = 0; $i -lt $lines.Count; $i++) {
            $lineNo = $i + 1
            $line = $lines[$i]
            if ($domSinkRegex.IsMatch($line)) {
                $m = $domSinkRegex.Match($line).Value
                $failures.Add("${rel}:${lineNo}: forbidden DOM sink '$m'")
            }
            if ($cdnRegex.IsMatch($line)) {
                $m = $cdnRegex.Match($line).Value
                $failures.Add("${rel}:${lineNo}: forbidden external CDN reference '$m'")
            }
        }

        if ($file.Extension.ToLowerInvariant() -in @('.html', '.js')) {
            foreach ($m in $extTagRegex.Matches($text)) {
                $lineNo = ($text.Substring(0, $m.Index) -split "`r?`n").Count
                $failures.Add("${rel}:${lineNo}: external http(s) <script>/<link> tag detected")
            }
        }
    }

    if ($failures.Count -gt 0) {
        foreach ($f in $failures) {
            Write-Host "    VIOLATION: $f" -ForegroundColor Red
        }
        throw "UI static gates failed with $($failures.Count) violation(s)"
    }

    return "node --check passed ($($jsFiles.Count) JS files); 0 DOM sinks; 0 CDN/external tags ($($scanFiles.Count) files scanned)"
}

function Extract-EmbeddedPowerShellScripts {
    param([Parameter(Mandatory)][string]$FilePath)

    $text = [System.IO.File]::ReadAllText($FilePath, [System.Text.Encoding]::UTF8)
    $testModMatch = [regex]::Match($text, '(?m)^\s*#\[cfg\((?:all\()?\s*test\b')
    if ($testModMatch.Success) {
        $text = $text.Substring(0, $testModMatch.Index)
    }
    $startRegex = [regex]::new(
        '(?:pub(?:\([^)]*\))?\s+)?const\s+([A-Z0-9_]*SCRIPT[A-Z0-9_]*)\s*:\s*&str\s*=\s*r(#*)"',
        [System.Text.RegularExpressions.RegexOptions]::Multiline
    )
    $found = [System.Collections.Generic.List[pscustomobject]]::new()

    foreach ($m in $startRegex.Matches($text)) {
        $constName = $m.Groups[1].Value
        $hashes = $m.Groups[2].Value
        $bodyStart = $m.Index + $m.Length
        $endDelimiter = '"' + $hashes
        $bodyEnd = $text.IndexOf($endDelimiter, $bodyStart, [System.StringComparison]::Ordinal)
        if ($bodyEnd -lt 0) {
            throw "Unterminated Rust raw string for $constName in $FilePath"
        }
        $startLine = ($text.Substring(0, $bodyStart) -split "`r?`n").Count
        $body = $text.Substring($bodyStart, $bodyEnd - $bodyStart)
        $found.Add([pscustomobject]@{
            Name      = $constName
            StartLine = $startLine
            Body      = $body
        }) | Out-Null
    }
    return ,$found
}

function Test-EmbeddedPowerShellScripts {
    $checkedExternal = $false
    $helperPy = Join-Path $RepoRoot 'scripts/check_win_ps_scripts.py'
    $helperPs1 = Join-Path $RepoRoot 'scripts/check_win_ps_scripts.ps1'

    if (Test-Path -LiteralPath $helperPy -PathType Leaf) {
        Invoke-External -FilePath 'python' -Arguments @('-I', '-B', '-X', 'utf8', 'scripts/check_win_ps_scripts.py') `
            -Label 'python -I -B -X utf8 scripts/check_win_ps_scripts.py'
        $checkedExternal = $true
    } elseif (Test-Path -LiteralPath $helperPs1 -PathType Leaf) {
        Invoke-External -FilePath 'pwsh' -Arguments @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', 'scripts/check_win_ps_scripts.ps1') `
            -Label 'pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/check_win_ps_scripts.ps1'
        $checkedExternal = $true
    }

    $requiredFiles = @(
        'apps/soma-desktop/src/server/native_desktop/win_scripts.rs',
        'apps/soma-desktop/src/launcher/windows_icon_script.rs',
        'apps/soma-desktop/src/server/secret_vault/windows_dpapi.rs',
        'apps/soma-desktop/src/server/secret_vault/windows_dpapi_cs.rs',
        'apps/soma-desktop/src/server/native_desktop/win_capture_cs.rs'
    )

    $candidateSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($rel in $requiredFiles) {
        $abs = Join-Path $RepoRoot $rel
        if (-not (Test-Path -LiteralPath $abs -PathType Leaf)) {
            throw "Expected Windows native script source missing: $rel"
        }
        [void]$candidateSet.Add($abs)
    }

    $desktopSrcDir = Join-Path $RepoRoot 'apps/soma-desktop/src'
    foreach ($rsFile in (Get-ChildItem -LiteralPath $desktopSrcDir -Recurse -Filter '*.rs' -File)) {
        if ($rsFile.Name -eq 'tests.rs' -or $rsFile.Name -like 'tests_*.rs') {
            continue
        }
        [void]$candidateSet.Add($rsFile.FullName)
    }

    $totalScripts = 0
    $parseFailures = [System.Collections.Generic.List[string]]::new()
    $sortedCandidates = @($candidateSet) | Sort-Object

    foreach ($absPath in $sortedCandidates) {
        $rel = [System.IO.Path]::GetRelativePath($RepoRoot, $absPath).Replace('\', '/')
        $scripts = Extract-EmbeddedPowerShellScripts -FilePath $absPath
        foreach ($item in $scripts) {
            $totalScripts++
            $tokens = $null
            $errors = $null
            [void][System.Management.Automation.Language.Parser]::ParseInput(
                $item.Body,
                [ref]$tokens,
                [ref]$errors
            )
            if ($null -ne $errors -and $errors.Count -gt 0) {
                foreach ($err in $errors) {
                    $scriptLine = $err.Extent.StartLineNumber
                    $rustLine = $item.StartLine + $scriptLine - 1
                    $col = $err.Extent.StartColumnNumber
                    $parseFailures.Add("${rel}:${rustLine} ($($item.Name) script L${scriptLine}:C${col}): $($err.Message)")
                }
            } else {
                Write-Host "    OK  ${rel}::$($item.Name) (AST valid)"
            }
        }
    }

    if ($totalScripts -eq 0) {
        throw "No embedded PowerShell scripts were discovered for syntax validation"
    }
    if ($parseFailures.Count -gt 0) {
        foreach ($f in $parseFailures) {
            Write-Host "    PS PARSE ERROR: $f" -ForegroundColor Red
        }
        throw "Embedded PowerShell syntax validation failed with $($parseFailures.Count) error(s)"
    }

    $helperNote = if ($checkedExternal) { ' + helper script passed' } else { '' }
    return "Validated $totalScripts embedded PowerShell script(s) via Parser::ParseInput (0 errors)$helperNote"
}

function Invoke-DesktopE2ESuite {
    Invoke-External -FilePath 'cargo' -Arguments @('build', '-p', 'soma-desktop', '--bin', 'soma-desktop', '--locked', '--offline') `
        -Label 'cargo build -p soma-desktop --bin soma-desktop --locked --offline'

    $e2eFailures = [System.Collections.Generic.List[string]]::new()

    $smokePath = 'apps/soma-desktop/e2e/smoke.mjs'
    if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot $smokePath) -PathType Leaf)) {
        $e2eFailures.Add("Missing $smokePath")
    } else {
        try {
            Invoke-External -FilePath 'node' -Arguments @($smokePath) -Label "node $smokePath"
        } catch {
            $e2eFailures.Add($_.Exception.Message)
            Write-Host "  [FAIL] $($_.Exception.Message)" -ForegroundColor Red
        }
    }

    $sweepUiPath = 'apps/soma-desktop/e2e/sweep_ui.mjs'
    if (-not (Test-Path -LiteralPath (Join-Path $RepoRoot $sweepUiPath) -PathType Leaf)) {
        $e2eFailures.Add("Missing $sweepUiPath")
    } else {
        try {
            Invoke-External -FilePath 'node' -Arguments @($sweepUiPath) -Label "node $sweepUiPath"
        } catch {
            $e2eFailures.Add($_.Exception.Message)
            Write-Host "  [FAIL] $($_.Exception.Message)" -ForegroundColor Red
        }
    }

    if ($e2eFailures.Count -gt 0) {
        throw ("E2E suite failed: " + ($e2eFailures -join ' | '))
    }

    return 'soma-desktop built; smoke.mjs and sweep_ui.mjs passed'
}

Push-Location $RepoRoot
try {
    Write-Host "Axon Soma Desktop Quality Sweep"
    Write-Host "Workspace: $RepoRoot"
    Write-Host "Started:   $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')"

    try {
        Invoke-SweepStep -Number 1 -Name 'Code Health & Budget Ratchet' -Action {
            Test-CodeHealthGate
        }

        Invoke-SweepStep -Number 2 -Name 'UI JS Syntax, Zero DOM Sinks, Zero CDN' -Action {
            Test-UiStaticGates
        }

        Invoke-SweepStep -Number 3 -Name 'Rust Formatting Check (cargo fmt)' -Action {
            Invoke-External -FilePath 'cargo' -Arguments @('fmt', '--all', '--', '--check') `
                -Label 'cargo fmt --all -- --check'
            return 'cargo fmt clean'
        }

        Invoke-SweepStep -Number 4 -Name 'Workspace Clippy Lint (-D warnings)' -Action {
            Invoke-External -FilePath 'cargo' -Arguments @('clippy', '--workspace', '--all-targets', '--locked', '--offline', '--', '-D', 'warnings') `
                -Label 'cargo clippy --workspace --all-targets --locked --offline -- -D warnings'
            return 'cargo clippy clean (0 warnings)'
        }

        Invoke-SweepStep -Number 5 -Name 'Unit & Integration Tests (axon-gateway + soma-desktop)' -Action {
            $testFailures = [System.Collections.Generic.List[string]]::new()
            try {
                Invoke-External -FilePath 'cargo' -Arguments @('test', '-p', 'axon-gateway', '--locked', '--offline') `
                    -Label 'cargo test -p axon-gateway --locked --offline'
            } catch {
                $testFailures.Add($_.Exception.Message)
                Write-Host "  [FAIL] $($_.Exception.Message)" -ForegroundColor Red
            }
            try {
                Invoke-External -FilePath 'cargo' -Arguments @('test', '-p', 'soma-desktop', '--locked', '--offline') `
                    -Label 'cargo test -p soma-desktop --locked --offline'
            } catch {
                $testFailures.Add($_.Exception.Message)
                Write-Host "  [FAIL] $($_.Exception.Message)" -ForegroundColor Red
            }
            if ($testFailures.Count -gt 0) {
                throw ($testFailures -join ' | ')
            }
            return 'axon-gateway and soma-desktop tests passed'
        }

        Invoke-SweepStep -Number 6 -Name 'Windows Embedded PowerShell Syntax Validation' -Action {
            Test-EmbeddedPowerShellScripts
        }

        Invoke-SweepStep -Number 7 -Name 'Desktop Build + Playwright E2E (smoke.mjs + sweep_ui.mjs)' -Action {
            Invoke-DesktopE2ESuite
        }
    } catch {
        if (-not $StopOnFailure) {
            throw
        }
    }

    # Step 8: Structured Summary Report
    $OverallTimer.Stop()
    Write-Host ''
    Write-Host ("=" * 76)
    Write-Host 'STEP 8/8: Structured Sweep Summary Report'
    Write-Host ("=" * 76)

    $passedSteps = @($StepResults | Where-Object { $_.Status -eq 'PASS' })
    $failedSteps = @($StepResults | Where-Object { $_.Status -eq 'FAIL' })

    Write-Host ''
    Write-Host ('{0,-6} {1,-8} {2,-10} {3}' -f 'Step', 'Status', 'Duration', 'Name')
    Write-Host ('-' * 76)
    foreach ($r in $StepResults) {
        $color = if ($r.Status -eq 'PASS') { 'Green' } else { 'Red' }
        Write-Host ('{0,-6} {1,-8} {2,-10} {3}' -f $r.Step, $r.Status, (Format-Duration $r.Duration), $r.Name) -ForegroundColor $color
    }
    Write-Host ('-' * 76)
    Write-Host ("Total Duration: {0} | Passed: {1} | Failed: {2}" -f (Format-Duration $OverallTimer.Elapsed.TotalSeconds), $passedSteps.Count, $failedSteps.Count)

    Write-Host ''
    Write-Host "Passed Items ($($passedSteps.Count)):"
    if ($passedSteps.Count -eq 0) {
        Write-Host '  (none)'
    } else {
        foreach ($p in $passedSteps) {
            Write-Host ("  - Step {0}: {1} ({2})" -f $p.Step, $p.Name, $p.Detail) -ForegroundColor Green
        }
    }

    Write-Host ''
    Write-Host "Failed Items ($($failedSteps.Count)):"
    if ($failedSteps.Count -eq 0) {
        Write-Host '  (none)'
    } else {
        foreach ($f in $failedSteps) {
            Write-Host ("  - Step {0}: {1} -> {2}" -f $f.Step, $f.Name, $f.Detail) -ForegroundColor Red
        }
    }

    if ($StepWarnings.Count -gt 0) {
        Write-Host ''
        Write-Host "Warnings ($($StepWarnings.Count)):" -ForegroundColor Yellow
        foreach ($w in $StepWarnings) {
            Write-Host "  - $w" -ForegroundColor Yellow
        }
    }

    $screenshotRoot = Join-Path $RepoRoot '.local/runs/sweep-ui'
    Write-Host ''
    Write-Host 'Sweep UI Screenshots (.local/runs/sweep-ui/):'
    if (Test-Path -LiteralPath $screenshotRoot -PathType Container) {
        $shots = @(Get-ChildItem -LiteralPath $screenshotRoot -Recurse -File | Where-Object {
            $_.Extension.ToLowerInvariant() -in @('.png', '.jpg', '.jpeg', '.webp')
        } | Sort-Object LastWriteTime -Descending)
        if ($shots.Count -eq 0) {
            Write-Host '  (none)'
        } else {
            foreach ($s in $shots) {
                $rel = [System.IO.Path]::GetRelativePath($RepoRoot, $s.FullName).Replace('\', '/')
                Write-Host ("  - {0} ({1} bytes, {2})" -f $rel, $s.Length, $s.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss'))
            }
        }
    } else {
        Write-Host '  (directory not present)'
    }

    Write-Host ''
    if ($failedSteps.Count -gt 0 -or $StepResults.Count -lt 7) {
        Write-Host 'SWEEP VERDICT: FAILED' -ForegroundColor Red
        exit 1
    }

    Write-Host 'SWEEP VERDICT: ALL 8 STEPS PASSED' -ForegroundColor Green
    exit 0
} finally {
    Pop-Location
}
