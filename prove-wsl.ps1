$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class WinUi {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);

    public static string ForegroundTitle() {
        IntPtr h = GetForegroundWindow();
        if (h == IntPtr.Zero) return "";
        var sb = new StringBuilder(512);
        GetWindowTextW(h, sb, sb.Capacity);
        return sb.ToString();
    }

    [StructLayout(LayoutKind.Sequential)] struct INPUT { public uint type; public INPUTUNION u; }
    [StructLayout(LayoutKind.Explicit)] struct INPUTUNION { [FieldOffset(0)] public KEYBDINPUT ki; [FieldOffset(0)] public MOUSEINPUT mi; }
    [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
    [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
    [DllImport("user32.dll", SetLastError = true)] static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);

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

    public static void SendCtrlC() {
        var arr = new INPUT[] {
            new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wVk = 0x11 } } },
            new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wVk = 0x43 } } },
            new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wVk = 0x43, dwFlags = 2 } } },
            new INPUT { type = 1, u = new INPUTUNION { ki = new KEYBDINPUT { wVk = 0x11, dwFlags = 2 } } },
        };
        SendInput((uint)arr.Length, arr, Marshal.SizeOf(typeof(INPUT)));
    }
}
"@

$distro = 'Ubuntu-24.04'
$env:WSL_UTF8 = '1'
$binNew = (Resolve-Path 'dist\kairosd.exe').Path
$bin64 = (Resolve-Path 'dist64\windows-x86_64\kairosd.exe').Path

function RunningDistros {
    ((& wsl.exe --list --running --quiet 2>$null) -join ',').Trim()
}

function Read-FocusEvents([string]$dir) {
    $out = @()
    foreach ($line in (Get-Content -Path "$dir\events-*.jsonl" -ErrorAction SilentlyContinue)) {
        try {
            $e = $line | ConvertFrom-Json
            if ($e.kind -eq 'focus') { $out += $e }
        } catch {}
    }
    return $out
}

function Wait-Focus([string]$dir, [string]$label, [int]$afterIdx, [string]$wantClass, [string]$wantProject, [int]$secs) {
    $deadline = (Get-Date).AddSeconds($secs)
    while ((Get-Date) -lt $deadline) {
        $evts = @(Read-FocusEvents $dir)
        for ($i = $afterIdx; $i -lt $evts.Count; $i++) {
            $e = $evts[$i]
            $proj = if ($null -eq $e.project) { "" } else { [string]$e.project }
            if ($e.class -eq $wantClass -and $proj -eq $wantProject) {
                Write-Host "PASS [$label]: class=$($e.class) project=$proj fgTitle=[$([WinUi]::ForegroundTitle())] (event #$i)"
                return $evts.Count
            }
        }
        Start-Sleep -Milliseconds 300
    }
    Write-Host "FAIL [$label]: wanted class=$wantClass project=$wantProject, fgTitle=[$([WinUi]::ForegroundTitle())]"
    Read-FocusEvents $dir | ForEach-Object { Write-Host "  ts=$($_.ts) class=$($_.class) project=$($_.project)" }
    throw "Failed check: $label"
}

Write-Host "=== 1. Set up non-root user tester, git repos, codex, and claude stand-in ==="
wsl.exe -d $distro -u root -e sh -c 'set -eu
id tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
printf "[boot]\nsystemd=true\n[user]\ndefault=tester\n" > /etc/wsl.conf
for proj in codex-proj other-proj; do
  rm -rf "/home/tester/$proj"
  mkdir -p "/home/tester/$proj"
  cd "/home/tester/$proj"
  git init -q -b main
  git config user.name tester
  git config user.email tester@example.invalid
  printf "# %s\n" "$proj" > README.md
  git add -A
  git commit -q -m init
done
mkdir -p /home/tester/.codex /home/tester/.claude/projects
chown -R tester:tester /home/tester
cat << "EOF" > /usr/local/bin/claude
#!/bin/sh
printf "\033]0;\342\234\263 Claude Code\007"
exec sleep 120
EOF
chmod 755 /usr/local/bin/claude
'
wsl.exe --terminate $distro
Start-Sleep -Seconds 2
Write-Host "Default WSL user: $(wsl.exe -d $distro -e whoami)"

$ver = (Invoke-RestMethod "https://registry.npmjs.org/@openai/codex/latest").version
$tgzWin = Join-Path $env:RUNNER_TEMP "codex.tar.gz"
Invoke-WebRequest -Uri "https://github.com/openai/codex/releases/download/rust-v$ver/codex-package-x86_64-unknown-linux-musl.tar.gz" -OutFile $tgzWin
$tgzLinux = (wsl.exe -d $distro -e wslpath -u ($tgzWin -replace '\\', '/')).Trim()
$installCodex = @'
set -eu
rm -rf /opt/codex && mkdir -p /opt/codex
tar -xzf "$1" -C /opt/codex
chmod -R a+rX /opt/codex
chmod +x /opt/codex/bin/*
ln -sfn /opt/codex/bin/codex /usr/local/bin/codex
codex --version
'@ -replace "`r`n", "`n"
wsl.exe -d $distro -u root -e sh -c $installCodex _ $tgzLinux
if ($LASTEXITCODE -ne 0) { throw "codex install failed" }

$fakePy = @'
import json, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class H(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args): pass
    def do_GET(self):
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers()
        self.wfile.write(b'{"object":"list","data":[{"id":"gpt-5.1-codex"}]}')
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n)
        with open("/tmp/fake_model_reqs.log", "a") as f: f.write(f"POST {self.path} {len(body)}B\n")
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()
        def ev(name, obj):
            self.wfile.write(f"event: {name}\ndata: {json.dumps(obj)}\n\n".encode()); self.wfile.flush()
        rid = f"resp_{int(time.time()*1000)}"
        ev("response.created", {"type": "response.created", "response": {"id": rid, "status": "in_progress"}})
        time.sleep(8)
        item = {"id": "msg_1", "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}
        ev("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message", "status": "in_progress", "role": "assistant", "content": []}})
        ev("response.output_text.delta", {"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "hi"})
        ev("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item})
        ev("response.completed", {"type": "response.completed", "response": {"id": rid, "status": "completed", "output": [item], "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}})

ThreadingHTTPServer(("127.0.0.1", 18765), H).serve_forever()
'@ -replace "`r`n", "`n"
[System.IO.File]::WriteAllText("\\wsl.localhost\$distro\tmp\fake_model.py", $fakePy)

$codexCfg = @'
model = "gpt-5.1-codex"
model_provider = "lab"
approval_policy = "never"
sandbox_mode = "danger-full-access"

[model_providers.lab]
name = "lab"
base_url = "http://127.0.0.1:18765/v1"
wire_api = "responses"
env_key = "LAB_KEY"

[projects.'/home/tester/codex-proj']
trust_level = "trusted"
'@ -replace "`r`n", "`n"
[System.IO.File]::WriteAllText("\\wsl.localhost\$distro\home\tester\.codex\config.toml", $codexCfg)

Write-Host "`n=== PART A: IDLE-OUT COMPARISON (baseline vs 0.1.64 vs wsl-windows) ==="
# Put Notepad in front so NO WSL terminal is ever open or focused
$np = Start-Process notepad.exe -PassThru
Start-Sleep -Seconds 2
[WinUi]::SetForegroundWindow($np.MainWindowHandle) | Out-Null

function Test-IdleOut([string]$name, [string]$kairosBin, [int]$maxSecs) {
    & wsl.exe --terminate $distro 2>$null
    Start-Sleep -Seconds 2
    & wsl.exe -d $distro -e /bin/true
    $kd = $null
    if ($kairosBin) {
        $d = Join-Path $env:RUNNER_TEMP "idle-$name"
        New-Item -ItemType Directory -Force -Path $d | Out-Null
        $env:KAIROS_DIR = $d
        $kd = Start-Process -FilePath $kairosBin -PassThru
    }
    $t0 = Get-Date
    $stoppedAt = -1
    try {
        while (((Get-Date) - $t0).TotalSeconds -lt $maxSecs) {
            $r = RunningDistros
            if ($r -notmatch [regex]::Escape($distro)) {
                $stoppedAt = [Math]::Round(((Get-Date) - $t0).TotalSeconds, 1)
                break
            }
            Start-Sleep -Seconds 2
        }
    } finally {
        if ($kd -and -not $kd.HasExited) { Stop-Process -Id $kd.Id -Force -ErrorAction SilentlyContinue }
    }
    if ($stoppedAt -ge 0) {
        Write-Host "  IDLE [$name]: distro STOPPED at ${stoppedAt}s"
    } else {
        Write-Host "  IDLE [$name]: distro STILL RUNNING at ${maxSecs}s (running=[$(RunningDistros)])"
    }
}

Test-IdleOut "baseline-no-kairosd" "" 30
Test-IdleOut "served-0.1.64-readers-only" $bin64 70
Test-IdleOut "wsl-windows-readers-only" $binNew 70

if ($np -and -not $np.HasExited) { Stop-Process -Id $np.Id -Force -ErrorAction SilentlyContinue }

Write-Host "`n=== PART B: REAL-WINDOW WSL2 PROOF (Codex, Claude stand-in, two-tab switch) ==="
$modelProc = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-e', 'python3', '/tmp/fake_model.py') -WindowStyle Hidden -PassThru
Start-Sleep -Seconds 2
$data = Join-Path $env:RUNNER_TEMP 'kairos-proof'
New-Item -ItemType Directory -Force -Path $data | Out-Null
$env:KAIROS_DIR = $data
$kairosd = Start-Process -FilePath $binNew -PassThru
Start-Sleep -Seconds 3

$beforeWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)

try {
    # Tab 0: plain shell in codex-proj
    $idx = @(Read-FocusEvents $data).Count
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'new-tab', '--', 'wsl.exe', '-d', $distro)
    Start-Sleep -Seconds 4
    [WinUi]::SendText("cd ~/codex-proj`n")
    $idx = Wait-Focus $data "B1: plain shell in codex-proj" $idx "terminal" "codex-proj" 20

    # Tab 0: typed codex (IDLE)
    [WinUi]::SendText("LAB_KEY=lab codex 2>/tmp/codex.err`n")
    $idx = Wait-Focus $data "B2: codex idle in codex-proj" $idx "agent_terminal" "codex-proj" 25
    Start-Sleep -Seconds 3
    Write-Host "  Idle Codex fgTitle=[$([WinUi]::ForegroundTitle())]"

    # Tab 0: codex WORKING -> IDLE
    $workStart = @(Read-FocusEvents $data).Count
    [WinUi]::SendText("say hi")
    Start-Sleep -Milliseconds 500
    [WinUi]::SendText("`n")
    Start-Sleep -Seconds 4
    Write-Host "  Working Codex fgTitle=[$([WinUi]::ForegroundTitle())]"
    Start-Sleep -Seconds 6
    $afterWork = @(Read-FocusEvents $data)
    $reqs = try { [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\fake_model_reqs.log").Trim() } catch { "(none)" }
    Write-Host "  Fake model requests: $reqs"
    if ($reqs -notmatch 'POST') { throw "B3 FAILED: Codex never hit fake model server" }
    for ($i = $workStart; $i -lt $afterWork.Count; $i++) {
        if ($afterWork[$i].class -ne 'agent_terminal' -or $afterWork[$i].project -ne 'codex-proj') {
            throw "B3 FAILED: dropped during working to $($afterWork[$i].class)/$($afterWork[$i].project)"
        }
    }
    Write-Host "PASS [B3: codex stayed agent_terminal/codex-proj while working and back to idle]"
    $idx = $afterWork.Count

    # Tab 1 (same WT window): plain shell in other-proj, then Claude Code stand-in with real title (✳ Claude Code)
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'new-tab', '--', 'wsl.exe', '-d', $distro)
    Start-Sleep -Seconds 4
    [WinUi]::SendText("cd ~/other-proj`n")
    $idx = Wait-Focus $data "B4: tab 1 plain shell in other-proj" $idx "terminal" "other-proj" 20

    $claudeStart = $idx
    [WinUi]::SendText("claude`n")
    $idx = Wait-Focus $data "B5: tab 1 claude stand-in (✳ Claude Code) in other-proj" $idx "agent_terminal" "other-proj" 20
    $evts = @(Read-FocusEvents $data)
    for ($i = $claudeStart; $i -lt $idx; $i++) {
        if ($evts[$i].class -eq 'other') { throw "B5 FAILED: flashed 'other' while switching from title to probe!" }
    }
    Write-Host "PASS [B5b: zero 'other' flash on titled Claude Code tab]"

    # Switch back and forth between Tab 0 (Codex / codex-proj) and Tab 1 (Claude / other-proj)
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'focus-tab', '-t', '0')
    $idx = Wait-Focus $data "B6: switch -> tab 0 (codex / codex-proj)" $idx "agent_terminal" "codex-proj" 15
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'focus-tab', '-t', '1')
    $idx = Wait-Focus $data "B7: switch -> tab 1 (claude / other-proj)" $idx "agent_terminal" "other-proj" 15
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'focus-tab', '-t', '0')
    $idx = Wait-Focus $data "B8: switch -> tab 0 again (codex / codex-proj)" $idx "agent_terminal" "codex-proj" 15

    # Exit Codex on Tab 0 -> back to plain shell in codex-proj
    [WinUi]::SendCtrlC(); Start-Sleep -Milliseconds 600
    [WinUi]::SendCtrlC(); Start-Sleep -Milliseconds 600
    [WinUi]::SendText("/exit"); Start-Sleep -Milliseconds 400; [WinUi]::SendText("`n")
    $idx = Wait-Focus $data "B9: exited codex back to plain shell in codex-proj" $idx "terminal" "codex-proj" 20

    Write-Host "`n=== PART C: HANGING wsl.exe MUST NOT DELAY WINDOW TRACKING ==="
    Stop-Process -Id $kairosd.Id -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 1

    # Build a slow fake wsl.exe (sleeps 10s, logs invocation) next to a copy of kairosd.exe
    $hangDir = Join-Path $env:RUNNER_TEMP 'kairos-hang-bin'
    $hangData = Join-Path $env:RUNNER_TEMP 'kairos-hang-data'
    New-Item -ItemType Directory -Force -Path $hangDir, $hangData | Out-Null
    Copy-Item $binNew (Join-Path $hangDir 'kairosd.exe')
    $hangLog = Join-Path $hangDir 'slow_wsl.log'
    $csPath = Join-Path $hangDir 'slow_wsl.cs'
    $csCode = @"
using System;
using System.IO;
using System.Threading;
class SlowWsl {
    static void Main(string[] args) {
        File.AppendAllText(@"$hangLog", DateTimeOffset.UtcNow.ToUnixTimeMilliseconds() + " " + string.Join(" ", args) + Environment.NewLine);
        Thread.Sleep(10000);
    }
}
"@
    Set-Content -Path $csPath -Value $csCode
    $csc = 'C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe'
    & $csc /nologo /out:(Join-Path $hangDir 'wsl.exe') $csPath
    if ($LASTEXITCODE -ne 0) { throw "csc failed to compile slow wsl.exe" }

    # Pre-launch Notepad so switching to it is an instant SetForegroundWindow call.
    $np2 = Start-Process notepad.exe -PassThru
    Start-Sleep -Seconds 2
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'focus-tab', '-t', '0')
    Start-Sleep -Seconds 1
    $env:KAIROS_DIR = $hangData
    $kairosd = Start-Process -FilePath (Join-Path $hangDir 'kairosd.exe') -PassThru
    Start-Sleep -Seconds 2

    # Switch to Tab 1 (✳ Claude Code) after kairosd starts so ActiveTabs narrows to 1 tab and triggers the slow probe.
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'focus-tab', '-t', '1')

    # Wait until slow wsl.exe is invoked with '-e' (probe is actively hanging!)
    $sawProbe = $false
    $waitLog = (Get-Date).AddSeconds(15)
    while ((Get-Date) -lt $waitLog) {
        if ((Test-Path $hangLog) -and ((Get-Content $hangLog -Raw) -match '-e /bin/sh')) {
            $sawProbe = $true; break
        }
        Start-Sleep -Milliseconds 50
    }
    if (-not $sawProbe) {
        $txt = if (Test-Path $hangLog) { Get-Content $hangLog -Raw } else { "(no log)" }
        throw "C FAILED: slow wsl.exe probe was never invoked! log=[$txt]"
    }
    Write-Host "  Slow wsl.exe probe is actively hanging: $((Get-Content $hangLog | Select-Object -Last 1))"
    # Wait briefly for kairosd to record the titled Claude tab (agent_terminal) while the probe hangs.
    $null = Wait-Focus $hangData "C1: titled Claude tab counted while probe hangs" 0 "agent_terminal" "" 3

    # While probe is still hanging (it sleeps 10s, timeout is 2s), IMMEDIATELY focus Notepad and time the switch!
    $beforeHang = @(Read-FocusEvents $hangData).Count
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    [WinUi]::SetForegroundWindow($np2.MainWindowHandle) | Out-Null
    $deadline = (Get-Date).AddSeconds(8)
    $switchedMs = -1
    while ((Get-Date) -lt $deadline) {
        $evts = @(Read-FocusEvents $hangData)
        for ($i = $beforeHang; $i -lt $evts.Count; $i++) {
            if ($evts[$i].class -eq 'other' -and ($null -eq $evts[$i].project -or $evts[$i].project -eq '')) {
                $sw.Stop()
                $switchedMs = [Math]::Round($sw.Elapsed.TotalMilliseconds, 0)
                break
            }
        }
        if ($switchedMs -ge 0) { break }
        Start-Sleep -Milliseconds 50
    }
    if ($np2 -and -not $np2.HasExited) { Stop-Process -Id $np2.Id -Force -ErrorAction SilentlyContinue }
    Write-Host "  Window switch to Notepad during hanging wsl.exe recorded in ${switchedMs}ms (probe timeout is 2000ms)"
    if ($switchedMs -lt 0 -or $switchedMs -ge 1800) {
        Write-Host "  Events during hang test:"
        Read-FocusEvents $hangData | ForEach-Object { Write-Host "    ts=$($_.ts) class=$($_.class) project=$($_.project)" }
        throw "C FAILED: window tracking was delayed (${switchedMs}ms >= 1800ms) while wsl.exe hung!"
    }
    Write-Host "PASS [C: window tracking stayed fast (${switchedMs}ms) while wsl.exe probe hung]"
    Write-Host "`n=== ALL PROOF & COMPARISON CHECKS PASSED ==="
} finally {
    if ($modelProc -and -not $modelProc.HasExited) { Stop-Process -Id $modelProc.Id -Force -ErrorAction SilentlyContinue }
    if ($kairosd -and -not $kairosd.HasExited) { Stop-Process -Id $kairosd.Id -Force -ErrorAction SilentlyContinue }
    $newWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Where-Object { $beforeWsl -notcontains $_.Id })
    foreach ($p in $newWsl) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }
}
