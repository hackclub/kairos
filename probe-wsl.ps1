$ErrorActionPreference = 'Continue'

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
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

        // .NET FileInfo/DirectoryInfo LinkTarget
        try {
            var di = new System.IO.DirectoryInfo(path);
            sb.AppendFormat(" diLink=[{0}]", di.LinkTarget ?? "<null>");
        } catch (Exception ex) {
            sb.AppendFormat(" diErr={0}", ex.GetType().Name);
        }

        bool gotReparse = false;
        foreach (uint access in new uint[] { FILE_READ_ATTRIBUTES, 0, GENERIC_READ }) {
            IntPtr h = CreateFileW(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero);
            if (h == new IntPtr(-1)) {
                if (access == GENERIC_READ) sb.AppendFormat(" openRepErr={0}", Marshal.GetLastWin32Error());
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
                if (tag == 0xA000001D && dlen >= 4) {
                    uint ver = BitConverter.ToUInt32(buf, 8);
                    decoded = "LX(v=" + ver + "):" + Encoding.UTF8.GetString(buf, 12, dlen - 4);
                } else if (tag == 0xA000000C && dlen >= 12) {
                    ushort soff = BitConverter.ToUInt16(buf, 8);
                    ushort slen = BitConverter.ToUInt16(buf, 10);
                    decoded = "WIN:" + Encoding.Unicode.GetString(buf, 20 + soff, slen);
                } else {
                    decoded = "RAW(" + ret + "B)";
                }
                sb.AppendFormat(" reparse(tag=0x{0:X})=[{1}]", tag, decoded);
                gotReparse = true;
                break;
            } else if (access == GENERIC_READ) {
                sb.AppendFormat(" ioctlErr={0}", err);
            }
        }
        if (!gotReparse) sb.Append(" reparse=NONE");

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
}
"@

function Stats([double[]]$ms) {
    $sorted = $ms | Sort-Object
    $n = $sorted.Count
    return ("n={0} min={1:F2}ms med={2:F2}ms p95={3:F2}ms max={4:F2}ms" -f $n, $sorted[0], $sorted[[int]($n / 2)], $sorted[[int]([Math]::Min($n - 1, [Math]::Floor($n * 0.95)))], $sorted[$n - 1])
}

$distro = 'Ubuntu-24.04'
$procRoot = "\\wsl.localhost\$distro\proc"
$env:WSL_UTF8 = '1'

# Setup non-root user tester AND configure as default user in /etc/wsl.conf so we test realistic non-root default user!
wsl.exe -d $distro -u root -e sh -c 'id tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester; mkdir -p /home/tester/proj-a /home/tester/proj-b /root/proj-root; touch /home/tester/proj-a/marker_a; chown -R tester:tester /home/tester/proj-a /home/tester/proj-b; ln -sfn /home/tester/proj-a /tmp/testlink; printf "[boot]\nsystemd=true\n[user]\ndefault=tester\n" > /etc/wsl.conf'
wsl.exe --terminate $distro
Start-Sleep -Seconds 2

Write-Host "=== PART 1: NON-ROOT DEFAULT USER (tester) vs ROOT PROCESS ACCESS VIA \\wsl.localhost ==="
Write-Host "whoami now: $(wsl.exe -d $distro -e whoami)"
# Create two helper scripts inside WSL so Start-Process quoting cannot break
wsl.exe -d $distro -u root -e sh -c 'printf "#!/bin/sh\ncd /home/tester/proj-a\necho \$\$ > /tmp/pid_user\nexec sleep 300\n" > /tmp/run_user.sh && chmod +x /tmp/run_user.sh'
wsl.exe -d $distro -u root -e sh -c 'printf "#!/bin/sh\ncd /root/proj-root\necho \$\$ > /tmp/pid_root\nexec sleep 300\n" > /tmp/run_root.sh && chmod +x /tmp/run_root.sh'

$pUser = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-u', 'tester', '-e', '/tmp/run_user.sh') -WindowStyle Hidden -PassThru
$pRoot = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-u', 'root', '-e', '/tmp/run_root.sh') -WindowStyle Hidden -PassThru
Start-Sleep -Seconds 2

$pidUser = [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\pid_user").Trim()
$pidRoot = [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\pid_root").Trim()
Write-Host "pidUser=$pidUser (tester), pidRoot=$pidRoot (root)"

Write-Host "`n--- Regular symlink /tmp/testlink -> /home/tester/proj-a ---"
Write-Host "  InspectLink: $([WslProbe]::InspectLink("\\wsl.localhost\$distro\tmp\testlink"))"
Write-Host "  DirExists: $([System.IO.Directory]::Exists("\\wsl.localhost\$distro\tmp\testlink"))"
Write-Host "  MarkerExists: $([System.IO.File]::Exists("\\wsl.localhost\$distro\tmp\testlink\marker_a"))"

foreach ($lp in @(@('user(tester)', $pidUser), @('root', $pidRoot), @('init(1)', '1'))) {
    $lbl = $lp[0]; $lpid = $lp[1]; $pdir = "$procRoot\$lpid"
    Write-Host "`n--- $lbl pid=$lpid ---"
    foreach ($f in @('cmdline', 'comm', 'stat', 'status', 'environ')) {
        try {
            $b = [System.IO.File]::ReadAllBytes("$pdir\$f")
            $s = [System.Text.Encoding]::UTF8.GetString($b).Replace("`0", '|').Replace("`n", ' ')
            if ($s.Length -gt 180) { $s = $s.Substring(0, 180) + '...' }
            Write-Host "  $f : OK ($($b.Length)B) [$s]"
        } catch {
            Write-Host "  $f : ERR $($_.Exception.GetType().Name): $($_.Exception.Message)"
        }
    }
    foreach ($lnk in @('cwd', 'exe', 'fd\0')) {
        Write-Host "  $lnk : $([WslProbe]::InspectLink("$pdir\$lnk"))"
    }
    Write-Host "  cwd DirExists=$([System.IO.Directory]::Exists("$pdir\cwd")) MarkerExists=$([System.IO.File]::Exists("$pdir\cwd\marker_a"))"
    try {
        $items = [System.IO.Directory]::GetFileSystemEntries("$pdir\cwd") | ForEach-Object { [System.IO.Path]::GetFileName($_) }
        Write-Host "  cwd entries: $($items -join ',')"
    } catch {
        Write-Host "  cwd entries ERR: $($_.Exception.Message)"
    }
}

Write-Host "`n--- Check /run/WSL visibility from Windows ---"
try {
    Get-ChildItem "\\wsl.localhost\$distro\run\WSL" -Force | ForEach-Object {
        $ms = [long](($_.LastWriteTimeUtc - [DateTime]'1970-01-01T00:00:00Z').TotalMilliseconds)
        Write-Host "  /run/WSL/$($_.Name) attr=$($_.Attributes) mtimeMs=$ms"
    }
} catch {
    Write-Host "  /run/WSL ERR: $_"
}

Write-Host "`n--- Re-timing on REAL pidUser=$pidUser (20 iters) ---"
$sw = [System.Diagnostics.Stopwatch]::new()
$tList = @(); $tCmd = @(); $tStat = @(); $tEnv = @(); $tCwd = @()
for ($i = 0; $i -lt 20; $i++) {
    $sw.Restart(); $null = [System.IO.Directory]::GetDirectories($procRoot); $sw.Stop(); $tList += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\cmdline"); $sw.Stop(); $tCmd += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\stat"); $sw.Stop(); $tStat += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); try { $null = [System.IO.File]::ReadAllBytes("$procRoot\$pidUser\environ") } catch {}; $sw.Stop(); $tEnv += $sw.Elapsed.TotalMilliseconds
    $sw.Restart(); $null = [System.IO.Directory]::Exists("$procRoot\$pidUser\cwd"); $sw.Stop(); $tCwd += $sw.Elapsed.TotalMilliseconds
}
Write-Host "proc listing : $(Stats $tList)"
Write-Host "1x cmdline   : $(Stats $tCmd)"
Write-Host "1x stat      : $(Stats $tStat)"
Write-Host "1x environ   : $(Stats $tEnv)"
Write-Host "1x cwd check : $(Stats $tCwd)"

# Also time a single wsl.exe -e call that dumps ALL proc info (pid,ppid,tty,tpgid,comm,cmdline,cwd,WT_SESSION,WSL_INTEROP) in one shot!
$tOneShot = @()
for ($i = 0; $i -lt 10; $i++) {
    $sw.Restart()
    $null = & wsl.exe -d $distro -e sh -c 'for p in /proc/[0-9]*; do [ -r "$p/stat" ] && printf "%s\t%s\t%s\n" "${p#/proc/}" "$(readlink "$p/cwd" 2>/dev/null)" "$(tr "\0" " " < "$p/cmdline" 2>/dev/null)"; done'
    $sw.Stop(); $tOneShot += $sw.Elapsed.TotalMilliseconds
}
Write-Host "1x wsl -e full sh /proc dump: $(Stats $tOneShot)"

try { Stop-Process -Id $pUser.Id, $pRoot.Id -Force -ErrorAction SilentlyContinue } catch {}

Write-Host "`n=== PART 2: TAB MATCHING EDGE CASES (simultaneous WT tabs, pwsh->wsl, classic conhost) ==="
# Record existing wsl PIDs so we only clean up ones we start
$beforeWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)

# 2a: Two simultaneous WT tabs
Start-Process wt.exe -ArgumentList @('-w', 'simprobe', 'new-tab', '--', 'wsl.exe', '-d', $distro, '-e', 'sh', '-c', 'cd /home/tester/proj-a && sleep 60', ';', 'new-tab', '--', 'wsl.exe', '-d', $distro, '-e', 'sh', '-c', 'cd /home/tester/proj-b && sleep 60')
# 2b: pwsh tab inside WT running wsl.exe
Start-Process wt.exe -ArgumentList @('-w', 'simprobe', 'new-tab', '--', 'pwsh.exe', '-NoLogo', '-Command', "wsl.exe -d $distro -e sh -c 'cd /home/tester/proj-a && sleep 60'")
# 2c: Two classic conhost windows (not WT, no WT_SESSION)
$c1 = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-e', 'sh', '-c', 'cd /home/tester/proj-a && sleep 60') -WindowStyle Minimized -PassThru
Start-Sleep -Milliseconds 1500
$c2 = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-e', 'sh', '-c', 'cd /home/tester/proj-b && sleep 60') -WindowStyle Minimized -PassThru
Start-Sleep -Seconds 3

Write-Host "--- Windows wsl/wslhost/pwsh processes ---"
Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^(wsl|wslhost|pwsh)' -and $beforeWsl -notcontains $_.ProcessId } | Sort-Object CreationDate | ForEach-Object {
    $ctMs = [WslProbe]::CreationUnixMs([uint32]$_.ProcessId)
    $em = [WslProbe]::ReadEnv([uint32]$_.ProcessId, @('WT_SESSION', 'WSLENV'))
    Write-Host ("  winPid={0} ppid={1} name={2} createdMs={3} WT_SESSION=[{4}] WSLENV=[{5}] cmd=[{6}]" -f $_.ProcessId, $_.ParentProcessId, $_.Name, $ctMs, $em['WT_SESSION'], $em['WSLENV'], $_.CommandLine)
}

Write-Host "--- Linux sleep 60 sessions & /run/WSL mtimes ---"
& wsl.exe -d $distro -u root -e python3 -c "import os
for fn in sorted(os.listdir('/run/WSL')):
    st = os.lstat('/run/WSL/' + fn)
    print(f'  RUN_WSL {fn} mtimeMs={int(st.st_mtime*1000)}')
for n in sorted(os.listdir('/proc'), key=lambda x: int(x) if x.isdigit() else 999999):
    if not n.isdigit(): continue
    try:
        cmd = open(f'/proc/{n}/cmdline','rb').read().replace(b'\0',b' ').decode().strip()
        if 'sleep 60' in cmd:
            stat = open(f'/proc/{n}/stat').read()
            rp = stat.rfind(')')
            f = stat[rp+2:].split()
            cwd = os.readlink(f'/proc/{n}/cwd')
            env = dict(kv.split('=',1) for kv in open(f'/proc/{n}/environ','rb').read().decode('utf-8','replace').split('\0') if '=' in kv)
            print(f'  linuxPid={n} ppid={f[1]} tty={f[4]} cwd={cwd} WT_SESSION=[{env.get(\"WT_SESSION\",\"\")}] WSL_INTEROP=[{env.get(\"WSL_INTEROP\",\"\")}] cmd=[{cmd}]')
    except Exception: pass"

# Clean up ONLY our spawned wsl processes (NEVER kill WindowsTerminal!)
$newWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Where-Object { $beforeWsl -notcontains $_.Id })
foreach ($p in $newWsl) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }
try { Stop-Process -Id $c1.Id, $c2.Id -Force -ErrorAction SilentlyContinue } catch {}
wsl.exe -d $distro -u root -e pkill -f 'sleep 60' 2>$null

Write-Host "`n=== PART 3: SECTION 1d WSL1 CHECK ==="
$wsl1Feat = Get-WindowsOptionalFeature -Online -FeatureName Microsoft-Windows-Subsystem-Linux -ErrorAction SilentlyContinue
Write-Host "Microsoft-Windows-Subsystem-Linux feature state: $($wsl1Feat.State)"
if ($wsl1Feat.State -eq 'Enabled') {
    Write-Host "Converting $distro to WSL1 (120s timeout)..."
    & wsl.exe --terminate $distro 2>$null
    $conv = Start-Process wsl.exe -ArgumentList @('--set-version', $distro, '1') -PassThru -NoNewWindow -RedirectStandardOutput "$env:RUNNER_TEMP\wsl1_out.txt" -RedirectStandardError "$env:RUNNER_TEMP\wsl1_err.txt"
    if ($conv.WaitForExit(120000)) {
        Write-Host "wsl --set-version 1 exit=$($conv.ExitCode)"
        Get-Content "$env:RUNNER_TEMP\wsl1_out.txt" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  out: $_" }
        Get-Content "$env:RUNNER_TEMP\wsl1_err.txt" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  err: $_" }
        wsl.exe -l -v
        if ($conv.ExitCode -eq 0) {
            $p1 = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-u', 'tester', '-e', '/tmp/run_user.sh') -WindowStyle Hidden -PassThru
            Start-Sleep -Seconds 2
            $lpid1 = try { [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\pid_user").Trim() } catch { "" }
            Write-Host "WSL1 pidUser=$lpid1"
            try {
                $d1 = [System.IO.Directory]::GetDirectories($procRoot)
                $n1 = $d1 | ForEach-Object { [System.IO.Path]::GetFileName($_) } | Where-Object { $_ -match '^\d+$' }
                Write-Host "  WSL1 proc dirs=$($d1.Count), numeric=$($n1.Count): $($n1 -join ',')"
                if ($lpid1) {
                    Write-Host "  WSL1 cmdline: $(try { [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes("$procRoot\$lpid1\cmdline")).Replace("`0",' ') } catch { "ERR: $_" })"
                    Write-Host "  WSL1 cwd: $([WslProbe]::InspectLink("$procRoot\$lpid1\cwd"))"
                }
            } catch {
                Write-Host "  WSL1 \\wsl.localhost proc FAILED: $_"
            }
            $tW1 = @()
            for ($i = 0; $i -lt 5; $i++) {
                $sw.Restart(); & wsl.exe -d $distro -e /bin/true; $sw.Stop(); $tW1 += $sw.Elapsed.TotalMilliseconds
            }
            Write-Host "  WSL1 wsl -e /bin/true: $(Stats $tW1)"
            Write-Host "  WSL1 Windows processes (pico/linux processes visible to Windows?):"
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
    Write-Host "WSL1 optional feature is NOT enabled on this runner (state=$($wsl1Feat.State))."
}
Write-Host "`n=== PROBE 2 COMPLETE ==="
