#[cfg(windows)]
pub(super) const WINDOWS_ICON_WATCHER_CS: &str = r#"
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Management;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

internal static class SomaIconWatcher {
    private delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    private sealed class IconPair {
        public IntPtr Big;
        public IntPtr Small;
    }

    private sealed class WinState {
        public uint Dpi;
        public IntPtr Big;
        public IntPtr Small;
        public bool WasVisible;
    }

    private const uint GW_OWNER = 4;
    private const uint IMAGE_ICON = 1;
    private const uint LR_LOADFROMFILE = 0x0010;
    private const uint WM_GETICON = 0x007F;
    private const uint WM_SETICON = 0x0080;
    private const uint SMTO_ABORTIFHUNG = 0x0002;
    private const int SM_CXICON = 11;
    private const int SM_CXSMICON = 49;

    [DllImport("user32.dll")]
    private static extern bool SetProcessDpiAwarenessContext(IntPtr value);

    [DllImport("user32.dll")]
    private static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern bool IsWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern IntPtr GetWindow(IntPtr hWnd, uint uCmd);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassNameW(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern uint GetDpiForSystem();

    [DllImport("user32.dll")]
    private static extern int GetSystemMetricsForDpi(int nIndex, uint dpi);

    [DllImport("user32.dll")]
    private static extern int GetSystemMetrics(int nIndex);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr LoadImageW(IntPtr hInst, string lpszName, uint uType, int cxDesired, int cyDesired, uint fuLoad);

    [DllImport("user32.dll")]
    private static extern bool DestroyIcon(IntPtr hIcon);

    [DllImport("user32.dll")]
    private static extern IntPtr SendMessageTimeoutW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);

    private static string _icoPath;
    private static string _smallIcoPath;
    private static string _profileNeedle;
    private static int _parentPid;
    private static readonly Dictionary<uint, IconPair> _iconCache = new Dictionary<uint, IconPair>();

    private static void TryEnablePerMonitorDpiV2() {
        try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch {}
    }

    private static uint SafeSystemDpi() {
        try {
            uint d = GetDpiForSystem();
            if (d > 0) return d;
        } catch {}
        return 96u;
    }

    private static uint SafeWindowDpi(IntPtr hWnd) {
        try {
            uint d = GetDpiForWindow(hWnd);
            if (d > 0) return d;
        } catch {}
        return SafeSystemDpi();
    }

    private static int MetricForDpi(int nIndex, uint dpi) {
        try {
            int v = GetSystemMetricsForDpi(nIndex, dpi);
            if (v > 0) return v;
        } catch {}
        return GetSystemMetrics(nIndex);
    }

    private static IconPair GetIconsForDpi(uint dpi) {
        IconPair pair;
        if (_iconCache.TryGetValue(dpi, out pair)) return pair;
        int bigSz = MetricForDpi(SM_CXICON, dpi);
        int smallSz = MetricForDpi(SM_CXSMICON, dpi);
        if (bigSz <= 0) bigSz = 32;
        if (smallSz <= 0) smallSz = 16;
        pair = new IconPair();
        pair.Big = LoadImageW(IntPtr.Zero, _icoPath, IMAGE_ICON, bigSz, bigSz, LR_LOADFROMFILE);
        string smallPath = (!string.IsNullOrEmpty(_smallIcoPath) && File.Exists(_smallIcoPath)) ? _smallIcoPath : _icoPath;
        pair.Small = LoadImageW(IntPtr.Zero, smallPath, IMAGE_ICON, smallSz, smallSz, LR_LOADFROMFILE);
        _iconCache[dpi] = pair;
        return pair;
    }

    private static IntPtr GetIcon(IntPtr hWnd, int kind) {
        IntPtr res;
        SendMessageTimeoutW(hWnd, WM_GETICON, new IntPtr(kind), IntPtr.Zero, SMTO_ABORTIFHUNG, 500, out res);
        return res;
    }

    private static void SetIcon(IntPtr hWnd, int kind, IntPtr hIcon) {
        IntPtr res;
        SendMessageTimeoutW(hWnd, WM_SETICON, new IntPtr(kind), hIcon, SMTO_ABORTIFHUNG, 1000, out res);
    }

    private static void ApplyIcons(IntPtr hWnd, WinState st) {
        uint dpi = SafeWindowDpi(hWnd);
        IconPair pair = GetIconsForDpi(dpi);
        if (pair.Big != IntPtr.Zero) SetIcon(hWnd, 1, pair.Big);
        if (pair.Small != IntPtr.Zero) SetIcon(hWnd, 0, pair.Small);
        st.Dpi = dpi;
        st.Big = GetIcon(hWnd, 1);
        st.Small = GetIcon(hWnd, 0);
    }

    private static bool IsPidAlive(int pid) {
        if (pid <= 0) return false;
        try {
            using (Process p = Process.GetProcessById(pid)) {
                return !p.HasExited;
            }
        } catch {
            return false;
        }
    }

    private static string NormalizePathToken(string raw) {
        if (string.IsNullOrEmpty(raw)) return string.Empty;
        return raw.Replace('/', '\\').Replace("\"", string.Empty).TrimEnd('\\').ToLowerInvariant();
    }

    private static void RefreshTargetPidsFromWmi(HashSet<uint> targetPids) {
        if (string.IsNullOrEmpty(_profileNeedle)) return;
        string needle = "--user-data-dir=" + _profileNeedle;
        try {
            using (ManagementObjectSearcher searcher = new ManagementObjectSearcher(
                "SELECT ProcessId, CommandLine FROM Win32_Process WHERE Name='msedge.exe' OR Name='chrome.exe'")) {
                foreach (ManagementObject obj in searcher.Get()) {
                    object cmdObj = obj["CommandLine"];
                    if (cmdObj == null) continue;
                    string cmd = NormalizePathToken(cmdObj.ToString());
                    if (cmd.Contains(needle)) {
                        object pidObj = obj["ProcessId"];
                        if (pidObj != null) {
                            targetPids.Add(Convert.ToUInt32(pidObj));
                        }
                    }
                }
            }
        } catch {}
    }

    private static List<IntPtr> FindCandidateWindows(HashSet<uint> targetPids) {
        List<IntPtr> found = new List<IntPtr>();
        EnumWindows(delegate(IntPtr hWnd, IntPtr lParam) {
            if (GetWindow(hWnd, GW_OWNER) != IntPtr.Zero) return true;
            uint pid;
            GetWindowThreadProcessId(hWnd, out pid);
            if (!targetPids.Contains(pid)) return true;
            StringBuilder sb = new StringBuilder(64);
            if (GetClassNameW(hWnd, sb, sb.Capacity) > 0 && sb.ToString() == "Chrome_WidgetWin_1") {
                found.Add(hWnd);
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    private static void WriteReady() {
        try {
            using (Stream stdout = Console.OpenStandardOutput()) {
                byte[] msg = Encoding.ASCII.GetBytes("READY\n");
                stdout.Write(msg, 0, msg.Length);
                stdout.Flush();
            }
        } catch {}
    }

    private static int ReadChildPid() {
        try {
            using (Stream stdin = Console.OpenStandardInput())
            using (StreamReader reader = new StreamReader(stdin, Encoding.ASCII)) {
                string line = reader.ReadLine();
                int pid;
                if (!string.IsNullOrEmpty(line) && int.TryParse(line.Trim(), out pid)) {
                    return pid;
                }
            }
        } catch {}
        return 0;
    }

    private static void Main() {
        _icoPath = Environment.GetEnvironmentVariable("SOMA_ICON_PATH");
        _smallIcoPath = Environment.GetEnvironmentVariable("SOMA_SMALL_ICON_PATH");
        _profileNeedle = NormalizePathToken(Environment.GetEnvironmentVariable("SOMA_ICON_PROFILE"));
        int.TryParse(Environment.GetEnvironmentVariable("SOMA_ICON_PARENT_PID"), out _parentPid);

        if (string.IsNullOrEmpty(_icoPath) || !File.Exists(_icoPath)) {
            WriteReady();
            return;
        }

        TryEnablePerMonitorDpiV2();
        GetIconsForDpi(SafeSystemDpi());
        WriteReady();

        int childPid = ReadChildPid();
        if (childPid <= 0 && !IsPidAlive(_parentPid)) return;

        HashSet<uint> targetPids = new HashSet<uint>();
        if (childPid > 0) targetPids.Add((uint)childPid);

        Dictionary<IntPtr, WinState> states = new Dictionary<IntPtr, WinState>();
        HashSet<IntPtr> visibleWindows = new HashSet<IntPtr>();
        Stopwatch watch = Stopwatch.StartNew();
        bool wmiQueried = false;
        long lastWmiMs = -1000;

        try {
            while (true) {
                long elapsed = watch.ElapsedMilliseconds;
                bool inBlitz = elapsed < 4000;

                if (visibleWindows.Count == 0) {
                    if (elapsed > 15000) break;
                    if (!IsPidAlive(_parentPid) && (childPid <= 0 || !IsPidAlive(childPid))) break;

                    bool childGone = childPid > 0 && !IsPidAlive(childPid);
                    if ((childGone || elapsed >= 350) && (!wmiQueried || elapsed - lastWmiMs >= 400)) {
                        RefreshTargetPidsFromWmi(targetPids);
                        wmiQueried = true;
                        lastWmiMs = elapsed;
                    }
                }

                if (inBlitz || visibleWindows.Count == 0) {
                    List<IntPtr> candidates = FindCandidateWindows(targetPids);
                    foreach (IntPtr hWnd in candidates) {
                        WinState st;
                        if (!states.TryGetValue(hWnd, out st)) {
                            st = new WinState();
                            states[hWnd] = st;
                            ApplyIcons(hWnd, st);
                        } else {
                            uint dpi = SafeWindowDpi(hWnd);
                            IntPtr curBig = GetIcon(hWnd, 1);
                            IntPtr curSmall = GetIcon(hWnd, 0);
                            if (st.Dpi != dpi || curBig != st.Big || curSmall != st.Small) {
                                ApplyIcons(hWnd, st);
                            }
                        }
                        if (IsWindowVisible(hWnd)) {
                            st.WasVisible = true;
                            visibleWindows.Add(hWnd);
                        }
                    }
                }

                List<IntPtr> dead = new List<IntPtr>();
                foreach (KeyValuePair<IntPtr, WinState> kv in states) {
                    IntPtr hWnd = kv.Key;
                    if (!IsWindow(hWnd)) {
                        dead.Add(hWnd);
                        continue;
                    }
                    if (!inBlitz && visibleWindows.Contains(hWnd)) {
                        WinState st = kv.Value;
                        uint dpi = SafeWindowDpi(hWnd);
                        IntPtr curBig = GetIcon(hWnd, 1);
                        IntPtr curSmall = GetIcon(hWnd, 0);
                        if (st.Dpi != dpi || curBig != st.Big || curSmall != st.Small) {
                            ApplyIcons(hWnd, st);
                        }
                    }
                }
                foreach (IntPtr hWnd in dead) {
                    states.Remove(hWnd);
                    visibleWindows.Remove(hWnd);
                }

                if (visibleWindows.Count == 0 && !inBlitz) {
                    if (elapsed > 15000 || states.Count == 0) break;
                }

                // Exit once all windows that were visible have closed.
                if (wmiQueried && visibleWindows.Count == 0 && elapsed > 4000) break;
                if (states.Count == 0 && !inBlitz && elapsed > 4000) break;

                Thread.Sleep(inBlitz ? 8 : 1000);
            }
        } finally {
            if (visibleWindows.Count == 0) {
                foreach (IconPair pair in _iconCache.Values) {
                    if (pair.Big != IntPtr.Zero) DestroyIcon(pair.Big);
                    if (pair.Small != IntPtr.Zero) DestroyIcon(pair.Small);
                }
            }
        }
    }
}
"#;
