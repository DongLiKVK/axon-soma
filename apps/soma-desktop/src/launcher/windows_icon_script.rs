#[cfg(windows)]
pub(super) const WINDOWS_ICON_WATCHER_SCRIPT: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
$icoPath = $env:SOMA_ICON_PATH
$smallIcoPath = $env:SOMA_SMALL_ICON_PATH
if ([string]::IsNullOrWhiteSpace($smallIcoPath) -or -not (Test-Path -LiteralPath $smallIcoPath)) { $smallIcoPath = $icoPath }
$appUserModelId = $env:SOMA_APP_USER_MODEL_ID
if ([string]::IsNullOrWhiteSpace($appUserModelId)) { $appUserModelId = 'Axon.Soma.Desktop' }
$profileDir = $env:SOMA_ICON_PROFILE
$childPid = 0
[void][int]::TryParse($env:SOMA_ICON_CHILD_PID, [ref]$childPid)
$parentPid = 0
[void][int]::TryParse($env:SOMA_ICON_PARENT_PID, [ref]$parentPid)
if ([string]::IsNullOrWhiteSpace($icoPath) -or -not (Test-Path -LiteralPath $icoPath)) { exit 0 }

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class SomaWinIcon {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    public struct PropertyKey {
        public Guid fmtid;
        public uint pid;
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct PropVariant {
        public ushort vt;
        public ushort wReserved1;
        public ushort wReserved2;
        public ushort wReserved3;
        public IntPtr ptr;
        public IntPtr ptr2;
    }
    [ComImport]
    [Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    public interface IPropertyStore {
        [PreserveSig] int GetCount(out uint cProps);
        [PreserveSig] int GetAt(uint iProp, out PropertyKey pkey);
        [PreserveSig] int GetValue(ref PropertyKey key, out PropVariant pv);
        [PreserveSig] int SetValue(ref PropertyKey key, ref PropVariant propvar);
        [PreserveSig] int Commit();
    }
    private static readonly PropertyKey PKEY_AppUserModel_ID = new PropertyKey {
        fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"),
        pid = 5u
    };
    private static Guid IID_IPropertyStore = new Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99");
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)] public static extern int SetCurrentProcessExplicitAppUserModelID(string appId);
    [DllImport("shell32.dll")] public static extern int SHGetPropertyStoreForWindow(IntPtr hwnd, ref Guid iid, [MarshalAs(UnmanagedType.Interface)] out IPropertyStore ppv);
    [DllImport("ole32.dll")] public static extern int PropVariantClear(ref PropVariant pvar);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetWindow(IntPtr hWnd, uint uCmd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassNameW(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern int GetSystemMetricsForDpi(int nIndex, uint dpi);
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int nIndex);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr LoadImageW(IntPtr hInst, string lpszName, uint uType, int cxDesired, int cyDesired, uint fuLoad);
    [DllImport("user32.dll")] public static extern bool DestroyIcon(IntPtr hIcon);
    [DllImport("user32.dll")] public static extern IntPtr SendMessageTimeoutW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);

    public static void TryEnablePerMonitorDpiV2() {
        try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch {}
    }

    public static void TrySetProcessAppUserModelId(string appId) {
        if (string.IsNullOrEmpty(appId)) return;
        try { SetCurrentProcessExplicitAppUserModelID(appId); } catch {}
    }

    public static bool ApplyAppUserModelId(IntPtr hWnd, string appId) {
        if (hWnd == IntPtr.Zero || string.IsNullOrEmpty(appId)) return false;
        IPropertyStore store = null;
        PropVariant pv = new PropVariant();
        bool pvAllocated = false;
        try {
            Guid iid = IID_IPropertyStore;
            if (SHGetPropertyStoreForWindow(hWnd, ref iid, out store) != 0 || store == null) return false;
            pv.vt = 31;
            pv.ptr = Marshal.StringToCoTaskMemUni(appId);
            pvAllocated = true;
            PropertyKey key = PKEY_AppUserModel_ID;
            if (store.SetValue(ref key, ref pv) != 0) return false;
            return store.Commit() == 0;
        } catch {
            return false;
        } finally {
            if (pvAllocated) {
                try { PropVariantClear(ref pv); } catch {}
            }
            if (store != null) {
                try { Marshal.ReleaseComObject(store); } catch {}
            }
        }
    }

    public static List<IntPtr> FindAppWindows(HashSet<uint> targetPids) {
        var found = new List<IntPtr>();
        EnumWindows((hWnd, lParam) => {
            if (!IsWindowVisible(hWnd)) return true;
            if (GetWindow(hWnd, 4) != IntPtr.Zero) return true;
            uint pid;
            GetWindowThreadProcessId(hWnd, out pid);
            if (!targetPids.Contains(pid)) return true;
            var sb = new StringBuilder(64);
            if (GetClassNameW(hWnd, sb, sb.Capacity) > 0 && sb.ToString() == "Chrome_WidgetWin_1") {
                found.Add(hWnd);
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    public static uint SafeDpi(IntPtr hWnd) {
        try {
            uint d = GetDpiForWindow(hWnd);
            return d > 0 ? d : 96u;
        } catch { return 96u; }
    }

    public static int MetricForDpi(int nIndex, uint dpi) {
        try {
            int v = GetSystemMetricsForDpi(nIndex, dpi);
            if (v > 0) return v;
        } catch {}
        return GetSystemMetrics(nIndex);
    }

    public static IntPtr GetIcon(IntPtr hWnd, int kind) {
        IntPtr res;
        SendMessageTimeoutW(hWnd, 0x007F, new IntPtr(kind), IntPtr.Zero, 2, 500, out res);
        return res;
    }

    public static bool SetIcon(IntPtr hWnd, int kind, IntPtr hIcon) {
        IntPtr res;
        return SendMessageTimeoutW(hWnd, 0x0080, new IntPtr(kind), hIcon, 2, 1000, out res) != IntPtr.Zero;
    }
}
"@ | Out-Null

[SomaWinIcon]::TrySetProcessAppUserModelId($appUserModelId)
[SomaWinIcon]::TryEnablePerMonitorDpiV2()

function Test-AlivePid([int]$procId) {
    if ($procId -le 0) { return $false }
    return $null -ne (Get-Process -Id $procId -ErrorAction SilentlyContinue)
}

function Normalize-PathToken([string]$s) {
    if ([string]::IsNullOrEmpty($s)) { return '' }
    return $s.Replace('/', '\').Replace('"', '').TrimEnd('\').ToLowerInvariant()
}

$profileNeedle = Normalize-PathToken $profileDir

function Test-CommandLineProfileMatch([string]$commandLine, [string]$needle) {
    if ([string]::IsNullOrEmpty($commandLine) -or [string]::IsNullOrEmpty($needle)) { return $false }
    $normalized = $commandLine.Replace('/', '\').ToLowerInvariant()
    $flag = '--user-data-dir='
    $searchFrom = 0
    while ($searchFrom -lt $normalized.Length) {
        $idx = $normalized.IndexOf($flag, $searchFrom, [System.StringComparison]::Ordinal)
        if ($idx -lt 0) { return $false }
        $outerQuoted = $false
        if ($idx -gt 0) {
            $prev = $normalized[$idx - 1]
            if ($prev -eq '"') {
                $outerQuoted = $true
            } elseif (-not [char]::IsWhiteSpace($prev)) {
                $searchFrom = $idx + $flag.Length
                continue
            }
        }
        $valStart = $idx + $flag.Length
        $quoted = $outerQuoted
        if (-not $quoted -and $valStart -lt $normalized.Length -and $normalized[$valStart] -eq '"') {
            $quoted = $true
            $valStart++
        }
        $valEnd = $valStart
        if ($quoted) {
            $close = $normalized.IndexOf('"', $valStart)
            $valEnd = if ($close -ge 0) { $close } else { $normalized.Length }
        } else {
            while ($valEnd -lt $normalized.Length -and -not [char]::IsWhiteSpace($normalized[$valEnd]) -and $normalized[$valEnd] -ne '"') {
                $valEnd++
            }
        }
        $candidate = $normalized.Substring($valStart, $valEnd - $valStart).TrimEnd('\')
        if ($candidate -eq $needle) {
            if ($valEnd -ge $normalized.Length) { return $true }
            $next = $normalized[$valEnd]
            if ([char]::IsWhiteSpace($next) -or $next -eq '"') { return $true }
        }
        $searchFrom = $valEnd + 1
    }
    return $false
}

function Get-TargetPids {
    $set = New-Object 'System.Collections.Generic.HashSet[uint32]'
    if ($childPid -gt 0) { [void]$set.Add([uint32]$childPid) }
    if ($profileNeedle.Length -gt 0) {
        $procs = Get-CimInstance Win32_Process -Filter "Name='msedge.exe' OR Name='chrome.exe'" -ErrorAction SilentlyContinue
        foreach ($p in $procs) {
            if (Test-CommandLineProfileMatch $p.CommandLine $profileNeedle) {
                [void]$set.Add([uint32]$p.ProcessId)
            }
        }
    }
    return ,$set
}

$iconCache = @{}
$windowState = @{}
$matched = New-Object 'System.Collections.Generic.HashSet[IntPtr]'

function Get-DpiIcons([uint32]$dpi) {
    if ($iconCache.ContainsKey($dpi)) { return $iconCache[$dpi] }
    $bigSz = [SomaWinIcon]::MetricForDpi(11, $dpi)
    $smallSz = [SomaWinIcon]::MetricForDpi(49, $dpi)
    if ($bigSz -le 0) { $bigSz = 32 }
    if ($smallSz -le 0) { $smallSz = 16 }
    $hBig = [SomaWinIcon]::LoadImageW([IntPtr]::Zero, $icoPath, 1, $bigSz, $bigSz, 0x0010)
    $hSmall = [SomaWinIcon]::LoadImageW([IntPtr]::Zero, $smallIcoPath, 1, $smallSz, $smallSz, 0x0010)
    $entry = @{ Big = $hBig; Small = $hSmall }
    $iconCache[$dpi] = $entry
    return $entry
}

function Apply-Icons([IntPtr]$hwnd) {
    [void][SomaWinIcon]::ApplyAppUserModelId($hwnd, $appUserModelId)
    $dpi = [SomaWinIcon]::SafeDpi($hwnd)
    $icons = Get-DpiIcons $dpi
    $bigOk = $true
    $smallOk = $true
    if ($icons.Big -ne [IntPtr]::Zero) {
        $bigOk = [SomaWinIcon]::SetIcon($hwnd, 1, $icons.Big)
    }
    if ($icons.Small -ne [IntPtr]::Zero) {
        $smallOk = [SomaWinIcon]::SetIcon($hwnd, 0, $icons.Small)
    }
    if ($bigOk -and $smallOk) {
        $windowState[$hwnd] = @{
            Dpi = $dpi
            Big = [SomaWinIcon]::GetIcon($hwnd, 1)
            Small = [SomaWinIcon]::GetIcon($hwnd, 0)
        }
    } else {
        $windowState.Remove($hwnd)
    }
}

try {
    $discoverStart = Get-Date
    while (((Get-Date) - $discoverStart).TotalSeconds -lt 15) {
        if (-not (Test-AlivePid $parentPid) -and $matched.Count -eq 0) { exit 0 }
        $pids = Get-TargetPids
        $wins = [SomaWinIcon]::FindAppWindows($pids)
        foreach ($w in $wins) {
            if ($matched.Add($w)) { Apply-Icons $w }
        }
        if ($matched.Count -gt 0) { break }
        Start-Sleep -Milliseconds 150
    }
    if ($matched.Count -eq 0) { exit 0 }

    $watchStart = Get-Date
    $tick = 0
    while ($true) {
        $alive = New-Object 'System.Collections.Generic.List[IntPtr]'
        foreach ($w in @($matched)) {
            if ([SomaWinIcon]::IsWindow($w)) {
                $alive.Add($w)
            } else {
                [void]$matched.Remove($w)
                $windowState.Remove($w)
            }
        }
        $newlyMatched = New-Object 'System.Collections.Generic.HashSet[IntPtr]'
        $tick++
        if ($alive.Count -eq 0 -or ($tick % 4) -eq 0) {
            $pids = Get-TargetPids
            $wins = [SomaWinIcon]::FindAppWindows($pids)
            foreach ($w in $wins) {
                if ($matched.Add($w)) {
                    $alive.Add($w)
                    [void]$newlyMatched.Add($w)
                    Apply-Icons $w
                }
            }
        }
        if ($alive.Count -eq 0) { break }

        foreach ($w in $alive) {
            if ($newlyMatched.Contains($w)) { continue }
            $dpi = [SomaWinIcon]::SafeDpi($w)
            $st = $windowState[$w]
            $curBig = [SomaWinIcon]::GetIcon($w, 1)
            $curSmall = [SomaWinIcon]::GetIcon($w, 0)
            if ($null -eq $st -or $st.Dpi -ne $dpi -or $curBig -ne $st.Big -or $curSmall -ne $st.Small) {
                Apply-Icons $w
            }
        }

        if (((Get-Date) - $watchStart).TotalSeconds -lt 3.5) {
            Start-Sleep -Milliseconds 120
        } else {
            Start-Sleep -Milliseconds 1500
        }
    }
} finally {
    if ($matched.Count -eq 0) {
        foreach ($entry in $iconCache.Values) {
            if ($entry.Big -ne [IntPtr]::Zero) { [void][SomaWinIcon]::DestroyIcon($entry.Big) }
            if ($entry.Small -ne [IntPtr]::Zero) { [void][SomaWinIcon]::DestroyIcon($entry.Small) }
        }
    }
}
"#;
