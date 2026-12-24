$ErrorActionPreference = 'Continue'

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class WslProbe {
    const uint FILE_SHARE_READ = 1, FILE_SHARE_WRITE = 2, FILE_SHARE_DELETE = 4;
    const uint OPEN_EXISTING = 3;
    const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000;
    const uint FILE_READ_ATTRIBUTES = 0x80;
    const uint GENERIC_READ = 0x80000000;
    const uint FSCTL_GET_REPARSE_POINT = 0x000900A8;
    const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
    const uint PROCESS_VM_READ = 0x0010;
    const uint GW_OWNER = 4;

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr CreateFileW(string lpFileName, uint dwDesiredAccess, uint dwShareMode, IntPtr lpSecurityAttributes, uint dwCreationDisposition, uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(IntPtr hDevice, uint dwIoControlCode, IntPtr lpInBuffer, uint nInBufferSize, byte[] lpOutBuffer, uint nOutBufferSize, out uint lpBytesReturned, IntPtr lpOverlapped);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetFinalPathNameByHandleW(IntPtr hFile, StringBuilder lpszFilePath, uint cchFilePath, uint dwFlags);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetFileAttributesW(string lpFileName);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr hObject);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct WIN32_FIND_DATAW {
        public uint dwFileAttributes;
        public long ftCreationTime;
        public long ftLastAccessTime;
        public long ftLastWriteTime;
        public uint nFileSizeHigh;
        public uint nFileSizeLow;
        public uint dwReserved0;
        public uint dwReserved1;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string cFileName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 14)]
        public string cAlternateFileName;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern IntPtr FindFirstFileW(string lpFileName, out WIN32_FIND_DATAW lpFindFileData);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool FindClose(IntPtr hFindFile);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, uint dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool ReadProcessMemory(IntPtr hProcess, IntPtr lpBaseAddress, byte[] lpBuffer, IntPtr nSize, out IntPtr lpNumberOfBytesRead);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetProcessTimes(IntPtr hProcess, out long creation, out long exit, out long kernel, out long user);

    [DllImport("ntdll.dll")]
    static extern int NtQueryInformationProcess(IntPtr ProcessHandle, int ProcessInformationClass, IntPtr ProcessInformation, uint ProcessInformationLength, out uint ReturnLength);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr FindWindowExW(IntPtr hwndParent, IntPtr hwndChildAfter, string lpszClass, string lpszWindow);

    [DllImport("user32.dll")]
    static extern IntPtr GetWindow(IntPtr hWnd, uint uCmd);

    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int GetWindowTextW(IntPtr hWnd, StringBuilder lpString, int nMaxCount);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr hWnd);

    [StructLayout(LayoutKind.Sequential)]
    struct INPUT {
        public uint type;
        public INPUTUNION u;
    }
    [StructLayout(LayoutKind.Explicit)]
    struct INPUTUNION {
        [FieldOffset(0)] public KEYBDINPUT ki;
        [FieldOffset(0)] public MOUSEINPUT mi;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct KEYBDINPUT {
        public ushort wVk;
        public ushort wScan;
        public uint dwFlags;
        public uint time;
        public IntPtr dwExtraInfo;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct MOUSEINPUT {
        public int dx;
        public int dy;
        public uint mouseData;
        public uint dwFlags;
        public uint time;
        public IntPtr dwExtraInfo;
    }

    [DllImport("user32.dll", SetLastError = true)]
    static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);

    public static void SendText(string text) {
        var list = new List<INPUT>();
        foreach (char ch in text) {
            if (ch == '\n') {
                list.Add(new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wVk = 0x0D } } });
                list.Add(new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wVk = 0x0D, dwFlags = 2 } } });
            } else {
                list.Add(new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wScan = ch, dwFlags = 4 } } });
                list.Add(new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wScan = ch, dwFlags = 6 } } });
            }
        }
        SendInput((uint)list.Count, list.ToArray(), Marshal.SizeOf(typeof(INPUT)));
    }

    public static string InspectLink(string path) {
        var sb = new StringBuilder();
        uint attrs = GetFileAttributesW(path);
        int attrErr = attrs == 0xFFFFFFFF ? Marshal.GetLastWin32Error() : 0;
        sb.AppendFormat("attrs=0x{0:X}(err={1})", attrs, attrErr);

        WIN32_FIND_DATAW fd;
        IntPtr fh = FindFirstFileW(path, out fd);
        if (fh != new IntPtr(-1)) {
            FindClose(fh);
            sb.AppendFormat(" findAttr=0x{0:X} tag=0x{1:X}", fd.dwFileAttributes, fd.dwReserved0);
        } else {
            sb.AppendFormat(" findErr={0}", Marshal.GetLastWin32Error());
        }

        // Try FSCTL_GET_REPARSE_POINT with FILE_READ_ATTRIBUTES, then 0, then GENERIC_READ
        bool gotReparse = false;
        foreach (uint access in new uint[] { FILE_READ_ATTRIBUTES, 0, GENERIC_READ }) {
            IntPtr h = CreateFileW(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero);
            if (h == new IntPtr(-1)) {
                if (access == GENERIC_READ) sb.AppendFormat(" openReparseErr={0}", Marshal.GetLastWin32Error());
                continue;
            }
            byte[] buf = new byte[16384];
            uint ret;
            bool ok = DeviceIoControl(h, FSCTL_GET_REPARSE_POINT, IntPtr.Zero, 0, buf, (uint)buf.Length, out ret, IntPtr.Zero);
            int err = ok ? 0 : Marshal.GetLastWin32Error();
            CloseHandle(h);
            if (ok && ret >= 8) {
                uint tag = BitConverter.ToUInt32(buf, 0);
                ushort dlen = BitConverter.ToUInt16(buf, 4);
                string decoded = "";
                if (tag == 0xA000001D && dlen >= 4) { // IO_REPARSE_TAG_LX_SYMLINK
                    uint ver = BitConverter.ToUInt32(buf, 8);
                    decoded = "LX(v=" + ver + "):" + Encoding.UTF8.GetString(buf, 12, dlen - 4);
                } else if (tag == 0xA000000C && dlen >= 12) { // IO_REPARSE_TAG_SYMLINK
                    ushort soff = BitConverter.ToUInt16(buf, 8);
                    ushort slen = BitConverter.ToUInt16(buf, 10);
                    decoded = "WIN:" + Encoding.Unicode.GetString(buf, 20 + soff, slen);
                } else {
                    decoded = "RAW(" + ret + "B)";
                }
                sb.AppendFormat(" reparse(access=0x{0:X},tag=0x{1:X})=[{2}]", access, tag, decoded);
                gotReparse = true;
                break;
            } else if (access == GENERIC_READ) {
                sb.AppendFormat(" ioctlErr={0}", err);
            }
        }
        if (!gotReparse) sb.Append(" reparse=NONE");

        // Try GetFinalPathNameByHandleW (follows symlink)
        IntPtr hf = CreateFileW(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero);
        if (hf != new IntPtr(-1)) {
            var fp = new StringBuilder(1024);
            uint n = GetFinalPathNameByHandleW(hf, fp, (uint)fp.Capacity, 0);
            int err = n == 0 ? Marshal.GetLastWin32Error() : 0;
            CloseHandle(hf);
            sb.AppendFormat(" finalPath=[{0}](err={1})", n > 0 ? fp.ToString() : "", err);
        } else {
            sb.AppendFormat(" openFollowErr={0}", Marshal.GetLastWin32Error());
        }
        return sb.ToString();
    }

    public static string ReadLxLink(string path) {
        IntPtr h = CreateFileW(path, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero);
        if (h == new IntPtr(-1)) return null;
        byte[] buf = new byte[4096];
        uint ret;
        bool ok = DeviceIoControl(h, FSCTL_GET_REPARSE_POINT, IntPtr.Zero, 0, buf, (uint)buf.Length, out ret, IntPtr.Zero);
        CloseHandle(h);
        if (!ok || ret < 12) return null;
        uint tag = BitConverter.ToUInt32(buf, 0);
        ushort dlen = BitConverter.ToUInt16(buf, 4);
        if (tag == 0xA000001D && dlen >= 4) {
            return Encoding.UTF8.GetString(buf, 12, dlen - 4);
        }
        return null;
    }

    public static long CreationUnixMs(uint pid) {
        IntPtr h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid);
        if (h == IntPtr.Zero) return -1;
        long c, e, k, u;
        bool ok = GetProcessTimes(h, out c, out e, out k, out u);
        CloseHandle(h);
        if (!ok) return -1;
        return DateTime.FromFileTimeUtc(c).Subtract(new DateTime(1970, 1, 1, 0, 0, 0, DateTimeKind.Utc)).Ticks / TimeSpan.TicksPerMillisecond;
    }

    public static Dictionary<string, string> ReadEnv(uint pid, string[] keys) {
        var res = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        IntPtr h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, false, pid);
        if (h == IntPtr.Zero) return res;
        try {
            byte[] pbi = new byte[48];
            uint ret;
            IntPtr pbiPtr = Marshal.AllocHGlobal(48);
            int st = NtQueryInformationProcess(h, 0, pbiPtr, 48, out ret);
            Marshal.Copy(pbiPtr, pbi, 0, 48);
            Marshal.FreeHGlobal(pbiPtr);
            if (st < 0) return res;
            long peb = BitConverter.ToInt64(pbi, 8);
            if (peb == 0) return res;
            byte[] buf8 = new byte[8];
            IntPtr read;
            if (!ReadProcessMemory(h, new IntPtr(peb + 0x20), buf8, new IntPtr(8), out read)) return res;
            long paramsPtr = BitConverter.ToInt64(buf8, 0);
            if (paramsPtr == 0) return res;
            if (!ReadProcessMemory(h, new IntPtr(paramsPtr + 0x80), buf8, new IntPtr(8), out read)) return res;
            long envPtr = BitConverter.ToInt64(buf8, 0);
            if (!ReadProcessMemory(h, new IntPtr(paramsPtr + 0x3F0), buf8, new IntPtr(8), out read)) return res;
            long envSize = BitConverter.ToInt64(buf8, 0);
            if (envPtr == 0 || envSize <= 0) return res;
            int toRead = (int)Math.Min(envSize, 131072);
            byte[] envBytes = new byte[toRead];
            if (!ReadProcessMemory(h, new IntPtr(envPtr), envBytes, new IntPtr(toRead), out read)) return res;
            string s = Encoding.Unicode.GetString(envBytes, 0, (int)read);
            foreach (string entry in s.Split('\0')) {
                if (entry.Length == 0) break;
                int eq = entry.IndexOf('=');
                if (eq <= 0) continue;
                string k = entry.Substring(0, eq);
                foreach (string want in keys) {
                    if (k.Equals(want, StringComparison.OrdinalIgnoreCase)) {
                        res[k] = entry.Substring(eq + 1);
                    }
                }
            }
        } finally {
            CloseHandle(h);
        }
        return res;
    }

    public static List<string> PseudoConsoles() {
        var outList = new List<string>();
        IntPtr hwnd = IntPtr.Zero;
        for (int i = 0; i < 128; i++) {
            hwnd = FindWindowExW(IntPtr.Zero, hwnd, "PseudoConsoleWindow", null);
            if (hwnd == IntPtr.Zero) break;
            IntPtr owner = GetWindow(hwnd, GW_OWNER);
            uint rootPid = 0, ownerPid = 0;
            GetWindowThreadProcessId(hwnd, out rootPid);
            if (owner != IntPtr.Zero) GetWindowThreadProcessId(owner, out ownerPid);
            var title = new StringBuilder(512);
            if (owner != IntPtr.Zero) GetWindowTextW(owner, title, title.Capacity);
            outList.Add(string.Format("pseudo=0x{0:X} rootPid={1} owner=0x{2:X} ownerPid={3} ownerTitle=[{4}]", hwnd.ToInt64(), rootPid, owner.ToInt64(), ownerPid, title.ToString()));
        }
        return outList;
    }

    public static uint ConsoleHostPid(uint pid) {
        IntPtr h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid);
        if (h == IntPtr.Zero) return 0;
        try {
            IntPtr ptr = Marshal.AllocHGlobal(8);
            uint ret;
            int st = NtQueryInformationProcess(h, 49, ptr, 8, out ret);
            long val = Marshal.ReadInt64(ptr);
            Marshal.FreeHGlobal(ptr);
            if (st < 0) return 0;
            return (uint)(val & ~3L);
        } finally {
            CloseHandle(h);
        }
    }
}
"@

function Stats([double[]]$ms) {
    $sorted = $ms | Sort-Object
    $n = $sorted.Count
    $min = $sorted[0]
    $med = $sorted[[int]($n / 2)]
    $p95 = $sorted[[int]([Math]::Min($n - 1, [Math]::Floor($n * 0.95)))]
    $max = $sorted[$n - 1]
    return ("n={0} min={1:F2}ms med={2:F2}ms p95={3:F2}ms max={4:F2}ms" -f $n, $min, $med, $p95, $max)
}

function RunningDistros {
    $env:WSL_UTF8 = '1'
    $out = (& wsl.exe --list --running --quiet 2>$null) -join ','
    return $out.Trim()
}

$distro = 'Ubuntu-24.04'
$procRoot = "\\wsl.localhost\$distro\proc"

Write-Host "=== SECTION 0: ENVIRONMENT ==="
$os = Get-CimInstance Win32_OperatingSystem
Write-Host "OS: $($os.Caption) $($os.Version) Build $($os.BuildNumber)"
$env:WSL_UTF8 = '1'
Write-Host "--- wsl --version ---"
wsl.exe --version
Write-Host "--- wsl -l -v ---"
wsl.exe -l -v
Write-Host "--- wt.exe ---"
$wtCmd = Get-Command wt.exe -ErrorAction SilentlyContinue
Write-Host "wt.exe: $($wtCmd.Source)"
Write-Host "--- default WSL user & /etc/wsl.conf ---"
$defUser = (wsl.exe -d $distro -e whoami).Trim()
$defId = (wsl.exe -d $distro -e id).Trim()
Write-Host "default user: $defUser ($defId)"
wsl.exe -d $distro -e sh -c 'cat /etc/wsl.conf 2>/dev/null || echo "(no /etc/wsl.conf)"'

# Ensure we have a non-root user too if default is root
$nonRoot = $defUser
if ($defUser -eq 'root') {
    wsl.exe -d $distro -u root -e sh -c 'id tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester'
    $nonRoot = 'tester'
    Write-Host "created non-root user: tester"
}
wsl.exe -d $distro -u root -e sh -c "mkdir -p /home/$nonRoot/proj-a /home/$nonRoot/proj-b /root/proj-root && chown -R ${nonRoot}:${nonRoot} /home/$nonRoot/proj-a /home/$nonRoot/proj-b"

Write-Host "`n=== SECTION 1a: \\wsl.localhost\<distro>\proc ACCESS & PERMISSIONS ==="
# Spawn one non-root process and one root process in known folders
$pUser = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-u', $nonRoot, '-e', 'sh', '-c', "cd /home/$nonRoot/proj-a && echo `$`$ > /tmp/pid_user && exec python3 -c 'import time; time.sleep(300)' kairos-user-probe") -WindowStyle Hidden -PassThru
$pRoot = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-u', 'root', '-e', 'sh', '-c', "cd /root/proj-root && echo `$`$ > /tmp/pid_root && exec python3 -c 'import time; time.sleep(300)' kairos-root-probe") -WindowStyle Hidden -PassThru
Start-Sleep -Seconds 2

$pidUser = [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\pid_user").Trim()
$pidRoot = [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\pid_root").Trim()
Write-Host "Spawned non-root ($nonRoot) linux pid=$pidUser (win pid=$($pUser.Id)), root linux pid=$pidRoot (win pid=$($pRoot.Id))"

try {
    $entries = [System.IO.Directory]::GetDirectories($procRoot)
    $numPids = $entries | ForEach-Object { [System.IO.Path]::GetFileName($_) } | Where-Object { $_ -match '^\d+$' }
    Write-Host "Listing $procRoot SUCCEEDED: total dirs=$($entries.Count), numeric pids=$($numPids.Count): $($numPids -join ',')"
    Write-Host "Contains pidUser($pidUser)=$($numPids -contains $pidUser), pidRoot($pidRoot)=$($numPids -contains $pidRoot)"
} catch {
    Write-Host "Listing $procRoot FAILED: $_"
}

foreach ($labelPid in @(@('init', '1'), @("user($nonRoot)", $pidUser), @('root', $pidRoot))) {
    $lbl = $labelPid[0]; $lpid = $labelPid[1]
    $pdir = "$procRoot\$lpid"
    Write-Host "`n--- Inspecting $lbl pid=$lpid ($pdir) ---"
    foreach ($f in @('cmdline', 'comm', 'stat', 'status', 'environ')) {
        try {
            $bytes = [System.IO.File]::ReadAllBytes("$pdir\$f")
            $preview = [System.Text.Encoding]::UTF8.GetString($bytes).Replace("`0", '\0').Replace("`n", '\n')
            if ($preview.Length -gt 220) { $preview = $preview.Substring(0, 220) + "..." }
            Write-Host "  $f : OK ($($bytes.Length)B) [$preview]"
        } catch {
            Write-Host "  $f : ERR $($_.Exception.GetType().Name): $($_.Exception.Message)"
        }
    }
    foreach ($lnk in @('cwd', 'exe', 'fd\0', 'fd\1')) {
        $info = [WslProbe]::InspectLink("$pdir\$lnk")
        Write-Host "  $lnk : $info"
    }
    try {
        $fds = [System.IO.Directory]::GetFileSystemEntries("$pdir\fd") | ForEach-Object { [System.IO.Path]::GetFileName($_) }
        Write-Host "  fd/ list : OK ($($fds.Count)): $($fds -join ',')"
    } catch {
        Write-Host "  fd/ list : ERR $($_.Exception.GetType().Name): $($_.Exception.Message)"
    }
}

# Check if reading \proc spawned any new Linux processes
$beforeMax = ($numPids | ForEach-Object { [int]$_ } | Measure-Object -Maximum).Maximum
$null = [System.IO.Directory]::GetDirectories($procRoot)
$null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\cmdline")
$afterPids = [System.IO.Directory]::GetDirectories($procRoot) | ForEach-Object { [System.IO.Path]::GetFileName($_) } | Where-Object { $_ -match '^\d+$' }
$afterMax = ($afterPids | ForEach-Object { [int]$_ } | Measure-Object -Maximum).Maximum
Write-Host "`nPID check before/after reading \\wsl.localhost\...\proc: beforeMax=$beforeMax afterMax=$afterMax (count $($numPids.Count) -> $($afterPids.Count))"

Write-Host "`n=== SECTION 1a TIMING (20 iterations) ==="
$sw = [System.Diagnostics.Stopwatch]::new()
$tList = @(); $tCmd = @(); $tStat = @(); $tEnv = @(); $tCwd = @(); $tFd0 = @(); $tFull = @()
for ($i = 0; $i -lt 20; $i++) {
    $sw.Restart(); $dirs = [System.IO.Directory]::GetDirectories($procRoot); $sw.Stop(); $tList += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\cmdline"); $sw.Stop(); $tCmd += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\stat"); $sw.Stop(); $tStat += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); try { $null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\environ") } catch {}; $sw.Stop(); $tEnv += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [WslProbe]::ReadLxLink("$procRoot\$pidUser\cwd"); $sw.Stop(); $tCwd += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [WslProbe]::ReadLxLink("$procRoot\$pidUser\fd\0"); $sw.Stop(); $tFd0 += $sw.Elapsed.TotalMilliseconds
    $sw.Restart()
    $dAll = [System.IO.Directory]::GetDirectories($procRoot)
    foreach ($d in $dAll) {
        $n = [System.IO.Path]::GetFileName($d)
        if ($n -match '^\d+$') {
            try { $null = [System.IO.File]::ReadAllBytes("$d\stat") } catch {}
            try { $null = [System.IO.File]::ReadAllBytes("$d\cmdline") } catch {}
        }
    }
    $sw.Stop(); $tFull += $sw.Elapsed.TotalMilliseconds
}
Write-Host "proc listing : $(Stats $tList)"
Write-Host "1x cmdline   : $(Stats $tCmd)"
Write-Host "1x stat      : $(Stats $tStat)"
Write-Host "1x environ   : $(Stats $tEnv)"
Write-Host "1x cwd link  : $(Stats $tCwd)"
Write-Host "1x fd/0 link : $(Stats $tFd0)"
Write-Host "full scan ($($numPids.Count) pids, stat+cmdline): $(Stats $tFull)"

Write-Host "`n=== SECTION 1b: wsl.exe -d <distro> -e COST (10 iterations while warm) ==="
$tWslTrue = @(); $tWslProc = @()
for ($i = 0; $i -lt 10; $i++) {
    $sw.Restart(); & wsl.exe -d $distro -e /bin/true; $sw.Stop(); $tWslTrue += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = & wsl.exe -d $distro -e /bin/sh -c 'ls /proc'; $sw.Stop(); $tWslProc += $sw.Elapsed.TotalMilliseconds
}
Write-Host "wsl -e /bin/true      : $(Stats $tWslTrue)"
Write-Host "wsl -e sh -c ls /proc : $(Stats $tWslProc)"

# Stop the probe processes before idle/wake tests
try { Stop-Process -Id $pUser.Id -Force -ErrorAction SilentlyContinue } catch {}
try { Stop-Process -Id $pRoot.Id -Force -ErrorAction SilentlyContinue } catch {}
# Make sure no lingering sleep remains inside distro
wsl.exe -d $distro -u root -e pkill -f 'kairos-.*-probe' 2>$null

Write-Host "`n=== SECTION 1a/1b IDLE & WAKE TESTS ==="
# 1. Baseline distro idle shutdown
Write-Host "--- Test 1: Baseline distro idle shutdown (no touches) ---"
$t0 = Get-Date
$stoppedAt = -1
for ($s = 0; $s -le 30; $s += 2) {
    $r = RunningDistros
    $vmmem = @(Get-Process -Name 'vmmem*' -ErrorAction SilentlyContinue).Count
    $el = [Math]::Round(((Get-Date) - $t0).TotalSeconds, 1)
    Write-Host "  t=${el}s running=[$r] vmmem=$vmmem"
    if ($r -notmatch [regex]::Escape($distro)) { $stoppedAt = $el; break }
    Start-Sleep -Seconds 2
}
Write-Host "Baseline distro stopped at: ${stoppedAt}s"

# 2. Wake test from stopped state
Write-Host "--- Test 2: Does reading \\wsl.localhost wake a stopped distro? ---"
Write-Host "  Before \\wsl.localhost root list: running=[$(RunningDistros)]"
try { $null = [System.IO.Directory]::GetDirectories("\\wsl.localhost") } catch { Write-Host "  root list err: $_" }
Start-Sleep -Seconds 1
Write-Host "  After \\wsl.localhost root list: running=[$(RunningDistros)]"
try {
    $d = [System.IO.Directory]::GetDirectories($procRoot)
    Write-Host "  Read $procRoot returned $($d.Count) entries"
} catch {
    Write-Host "  Read $procRoot threw: $($_.Exception.Message)"
}
Start-Sleep -Seconds 1
Write-Host "  After reading $procRoot : running=[$(RunningDistros)]"

# 3. Keep-awake test for \\wsl.localhost reads every 2.5s
Write-Host "--- Test 3: Does polling \\wsl.localhost\<distro>\proc every 2.5s keep the distro awake? ---"
& wsl.exe -d $distro -e /bin/true
$t0 = Get-Date
for ($i = 0; $i -lt 12; $i++) {
    $el = [Math]::Round(((Get-Date) - $t0).TotalSeconds, 1)
    $ok = $false
    try {
        $d = [System.IO.Directory]::GetDirectories($procRoot)
        $null = [System.IO.File]::ReadAllBytes("$procRoot\1\stat")
        $ok = $true
    } catch {}
    $r = RunningDistros
    $vmmem = @(Get-Process -Name 'vmmem*' -ErrorAction SilentlyContinue).Count
    Write-Host "  poll #$i t=${el}s procRead=$ok running=[$r] vmmem=$vmmem"
    if ($r -notmatch [regex]::Escape($distro)) { break }
    Start-Sleep -Milliseconds 2500
}

# Wait for it to stop again
for ($i = 0; $i -lt 10; $i++) {
    if ((RunningDistros) -notmatch [regex]::Escape($distro)) { break }
    Start-Sleep -Seconds 2
}
Write-Host "  After stopping proc polls: running=[$(RunningDistros)]"

# 4. Keep-awake test for wsl.exe -e every 3s
Write-Host "--- Test 4: Does polling wsl.exe -e /bin/true every 3s keep the distro awake? ---"
$t0 = Get-Date
for ($i = 0; $i -lt 6; $i++) {
    $el = [Math]::Round(((Get-Date) - $t0).TotalSeconds, 1)
    & wsl.exe -d $distro -e /bin/true
    $r = RunningDistros
    Write-Host "  wsl -e #$i t=${el}s running=[$r]"
    Start-Sleep -Seconds 3
}

Write-Host "`n=== SECTION 1c: TWO WINDOWS TERMINAL TABS MATCHING ==="
# Set default user in Ubuntu-24.04 if needed, or launch with -u $nonRoot
# Test with real Windows Terminal tabs (wt.exe) launching normal interactive WSL shells
$wtAvail = $null -ne (Get-Command wt.exe -ErrorAction SilentlyContinue)
Write-Host "wt.exe available: $wtAvail"
Write-Host "Host WSLENV before launch: [$env:WSLENV] WT_SESSION: [$env:WT_SESSION]"

if ($wtAvail) {
    # Open Tab 1 in a named WT window
    Start-Process wt.exe -ArgumentList @('-w', 'wslprobe', 'new-tab', '--', 'wsl.exe', '-d', $distro, '-u', $nonRoot)
    Start-Sleep -Seconds 4
    # Send command to Tab 1: cd ~/proj-a && sleep 180
    [WslProbe]::SendText("cd ~/proj-a && sleep 180`n")
    Start-Sleep -Seconds 3

    # Open Tab 2 in the SAME WT window (3s later)
    Start-Process wt.exe -ArgumentList @('-w', 'wslprobe', 'new-tab', '--', 'wsl.exe', '-d', $distro, '-u', $nonRoot)
    Start-Sleep -Seconds 4
    # Send command to Tab 2: cd ~/proj-b (idle shell)
    [WslProbe]::SendText("cd ~/proj-b`n")
    Start-Sleep -Seconds 2

    Write-Host "`n--- Windows PseudoConsoleWindows ---"
    foreach ($pc in [WslProbe]::PseudoConsoles()) {
        Write-Host "  $pc"
    }

    Write-Host "`n--- Windows Processes (WindowsTerminal, OpenConsole, conhost, wsl*, wslhost) ---"
    $winProcs = Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^(WindowsTerminal|OpenConsole|conhost|wsl)' } | Sort-Object CreationDate
    foreach ($wp in $winProcs) {
        $ctMs = [WslProbe]::CreationUnixMs([uint32]$wp.ProcessId)
        $chost = [WslProbe]::ConsoleHostPid([uint32]$wp.ProcessId)
        $envMap = [WslProbe]::ReadEnv([uint32]$wp.ProcessId, @('WT_SESSION', 'WSLENV', 'WT_PROFILE_ID'))
        $envStr = ($envMap.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join ' ; '
        Write-Host ("  winPid={0} ppid={1} name={2} host={3} createdMs={4} env=[{5}] cmd=[{6}]" -f $wp.ProcessId, $wp.ParentProcessId, $wp.Name, $chost, $ctMs, $envStr, $wp.CommandLine)
    }

    Write-Host "`n--- Linux Processes inside $distro (read via \\wsl.localhost AND ground truth via wsl -e) ---"
    $pyDump = @'
import os, time
btime = 0
with open('/proc/stat') as f:
    for line in f:
        if line.startswith('btime '):
            btime = int(line.split()[1])
clk = os.sysconf(os.sysconf_names['SC_CLK_TCK'])
print(f"LINUX_BTIME={btime} CLK_TCK={clk} NOW_MS={int(time.time()*1000)}")
if os.path.isdir('/run/WSL'):
    for fn in sorted(os.listdir('/run/WSL')):
        st = os.lstat('/run/WSL/' + fn)
        print(f"RUN_WSL {fn} mtime_ms={int(st.st_mtime*1000)} ctime_ms={int(st.st_ctime*1000)}")
for name in sorted(os.listdir('/proc'), key=lambda x: int(x) if x.isdigit() else 9999999):
    if not name.isdigit(): continue
    p = '/proc/' + name
    try:
        stat = open(p + '/stat').read()
        rp = stat.rfind(')')
        comm = stat[stat.find('(')+1:rp]
        f = stat[rp+2:].split()
        ppid, pgrp, sid, tty_nr, tpgid = f[1], f[2], f[3], int(f[4]), f[5]
        start_ticks = int(f[19])
        start_ms = int((btime + start_ticks / clk) * 1000)
        cmdline = open(p + '/cmdline', 'rb').read().replace(b'\x00', b' ').decode('utf-8', 'replace').strip()
        try: cwd = os.readlink(p + '/cwd')
        except Exception as e: cwd = f"ERR:{e}"
        try: fd0 = os.readlink(p + '/fd/0')
        except Exception as e: fd0 = f"ERR:{e}"
        uid = '?'
        for line in open(p + '/status'):
            if line.startswith('Uid:'): uid = line.split()[1]; break
        envs = []
        try:
            raw = open(p + '/environ', 'rb').read().decode('utf-8', 'replace').split('\0')
            for kv in raw:
                if kv.startswith(('WSL_INTEROP=', 'WT_SESSION=', 'WSLENV=', 'WSL_DISTRO_NAME=', 'TERM=', 'PWD=', 'SHLVL=')):
                    envs.append(kv)
        except Exception as e:
            envs.append(f"ENV_ERR:{e}")
        print(f"  pid={name} ppid={ppid} pgrp={pgrp} sid={sid} tty={tty_nr} tpgid={tpgid} uid={uid} startMs={start_ms} comm={comm} cwd={cwd} fd0={fd0} cmd=[{cmdline}] env=[{' ; '.join(envs)}]")
    except Exception:
        pass
'@
    & wsl.exe -d $distro -u root -e python3 -c $pyDump

    Write-Host "`n--- What Windows \\wsl.localhost\<distro>\proc sees for those bash/sleep/init pids ---"
    foreach ($d in ([System.IO.Directory]::GetDirectories($procRoot) | Sort-Object { $n=[System.IO.Path]::GetFileName($_); if ($n -match '^\d+$') {[int]$n} else {9999999} })) {
        $n = [System.IO.Path]::GetFileName($d)
        if ($n -notmatch '^\d+$') { continue }
        $cmd = try { [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes("$d\cmdline")).Replace("`0", ' ').Trim() } catch { "ERR" }
        $cwd = [WslProbe]::ReadLxLink("$d\cwd")
        $fd0 = [WslProbe]::ReadLxLink("$d\fd\0")
        $hasEnv = try {
            $e = [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes("$d\environ"))
            $kept = ($e.Split("`0") | Where-Object { $_ -match '^(WSL_INTEROP|WT_SESSION|WSLENV)=' }) -join ' ; '
            "OK($kept)"
        } catch { "ERR" }
        if ($cmd -match 'init|bash|sleep') {
            Write-Host "  winView pid=$n cwd=[$cwd] fd0=[$fd0] env=[$hasEnv] cmd=[$cmd]"
        }
    }

    # Close first WT so Test 1c-2 starts a fresh WindowsTerminal inheriting WSLENV=WT_SESSION
    Get-Process WindowsTerminal -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 2

    # Test 2 simultaneous tabs launched together with WSLENV=WT_SESSION
    Write-Host "`n--- Test 1c-2: Two tabs opened simultaneously with WSLENV=WT_SESSION ---"
    $env:WSLENV = 'WT_SESSION'
    Start-Process wt.exe -ArgumentList @('-w', 'wslprobe2', 'new-tab', '--', 'wsl.exe', '-d', $distro, '-u', $nonRoot, '-e', 'sh', '-c', "cd /home/$nonRoot/proj-a && sleep 60", ';', 'new-tab', '--', 'wsl.exe', '-d', $distro, '-u', $nonRoot, '-e', 'sh', '-c', "cd /home/$nonRoot/proj-b && sleep 60")
    Start-Sleep -Seconds 4
    Write-Host "  Windows wsl* processes:"
    Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^wsl' } | Sort-Object CreationDate | ForEach-Object {
        $ctMs = [WslProbe]::CreationUnixMs([uint32]$_.ProcessId)
        $em = [WslProbe]::ReadEnv([uint32]$_.ProcessId, @('WT_SESSION', 'WSLENV'))
        Write-Host ("    winPid={0} ppid={1} name={2} createdMs={3} WT_SESSION={4} cmd=[{5}]" -f $_.ProcessId, $_.ParentProcessId, $_.Name, $ctMs, $em['WT_SESSION'], $_.CommandLine)
    }
    Write-Host "  Linux sleep 60 processes (check WT_SESSION & WSL_INTEROP):"
    & wsl.exe -d $distro -u root -e python3 -c "import os
for n in sorted(os.listdir('/proc'), key=lambda x: int(x) if x.isdigit() else 999999):
    if not n.isdigit(): continue
    try:
        cmd = open(f'/proc/{n}/cmdline','rb').read().replace(b'\0',b' ').decode()
        if 'sleep 60' in cmd or 'proj-' in cmd:
            env = [kv for kv in open(f'/proc/{n}/environ','rb').read().decode('utf-8','replace').split('\0') if kv.startswith(('WT_SESSION=','WSL_INTEROP=','WSLENV='))]
            print(f'    pid={n} cwd={os.readlink(f\"/proc/{n}/cwd\")} fd0={os.readlink(f\"/proc/{n}/fd/0\")} cmd=[{cmd.strip()}] env={env}')
    except Exception: pass"

    # Close probe WT windows
    Get-Process WindowsTerminal -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
}

Write-Host "`n=== SECTION 1d: WSL1 CHECK ==="
$wsl1Feat = Get-WindowsOptionalFeature -Online -FeatureName Microsoft-Windows-Subsystem-Linux -ErrorAction SilentlyContinue
Write-Host "Microsoft-Windows-Subsystem-Linux feature state: $($wsl1Feat.State)"
if ($wsl1Feat.State -eq 'Enabled') {
    Write-Host "Trying to convert $distro to WSL1 (120s timeout)..."
    & wsl.exe --terminate $distro 2>$null
    $conv = Start-Process wsl.exe -ArgumentList @('--set-version', $distro, '1') -PassThru -NoNewWindow -RedirectStandardOutput "$env:RUNNER_TEMP\wsl1_out.txt" -RedirectStandardError "$env:RUNNER_TEMP\wsl1_err.txt"
    if ($conv.WaitForExit(120000)) {
        Write-Host "wsl --set-version 1 exit=$($conv.ExitCode)"
        Get-Content "$env:RUNNER_TEMP\wsl1_out.txt" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  out: $_" }
        Get-Content "$env:RUNNER_TEMP\wsl1_err.txt" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  err: $_" }
        wsl.exe -l -v
        if ($conv.ExitCode -eq 0) {
            $p1 = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-u', $nonRoot, '-e', 'sh', '-c', "cd /home/$nonRoot/proj-a && echo `$`$ > /tmp/pid_wsl1 && exec sleep 120") -WindowStyle Hidden -PassThru
            Start-Sleep -Seconds 2
            Write-Host "WSL1 \\wsl.localhost\$distro\proc listing:"
            try {
                $d1 = [System.IO.Directory]::GetDirectories($procRoot)
                $n1 = $d1 | ForEach-Object { [System.IO.Path]::GetFileName($_) } | Where-Object { $_ -match '^\d+$' }
                Write-Host "  WSL1 proc dirs=$($d1.Count), numeric=$($n1.Count): $($n1 -join ',')"
                $lpid1 = [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\pid_wsl1").Trim()
                Write-Host "  WSL1 pid=$lpid1 cmdline: $(try { [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes("$procRoot\$lpid1\cmdline")).Replace("`0",' ') } catch { "ERR: $_" })"
                Write-Host "  WSL1 pid=$lpid1 cwd: $([WslProbe]::InspectLink("$procRoot\$lpid1\cwd"))"
                Write-Host "  WSL1 pid=$lpid1 fd/0: $([WslProbe]::InspectLink("$procRoot\$lpid1\fd\0"))"
            } catch {
                Write-Host "  WSL1 proc FAILED: $_"
            }
            $tW1 = @()
            for ($i = 0; $i -lt 5; $i++) {
                $sw.Restart(); & wsl.exe -d $distro -e /bin/true; $sw.Stop(); $tW1 += $sw.Elapsed.TotalMilliseconds
            }
            Write-Host "  WSL1 wsl -e /bin/true: $(Stats $tW1)"
            # Also check Windows processes for WSL1 (does WSL1 show Linux processes directly as Windows processes?!)
            Write-Host "  WSL1 Windows processes matching sleep/sh/wsl/init:"
            Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^(sleep|sh|bash|init|wsl|wslhost)' } | ForEach-Object {
                Write-Host "    winPid=$($_.ProcessId) ppid=$($_.ParentProcessId) name=$($_.Name) cmd=[$($_.CommandLine)]"
            }
            try { Stop-Process -Id $p1.Id -Force -ErrorAction SilentlyContinue } catch {}
        }
    } else {
        Write-Host "wsl --set-version 1 timed out after 120s"
        Stop-Process -Id $conv.Id -Force -ErrorAction SilentlyContinue
    }
} else {
    Write-Host "WSL1 optional feature is not enabled on this runner."
}
Write-Host "`n=== PROBE COMPLETE ==="
