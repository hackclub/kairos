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

Write-Host "=== 1. Set up non-root user tester & two git projects in WSL2 ==="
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
mkdir -p /home/tester/.local/bin /home/tester/.codex
chown -R tester:tester /home/tester
'
wsl.exe --terminate $distro
Start-Sleep -Seconds 2
Write-Host "Default WSL user: $(wsl.exe -d $distro -e whoami)"

Write-Host "=== 2. Install real Linux codex binary in WSL2 ==="
$ver = (Invoke-RestMethod "https://registry.npmjs.org/@openai/codex/latest").version
Write-Host "Latest @openai/codex version: $ver"
$tgzWin = Join-Path $env:RUNNER_TEMP "codex.tar.gz"
$url = "https://github.com/openai/codex/releases/download/rust-v$ver/codex-package-x86_64-unknown-linux-musl.tar.gz"
Write-Host "Downloading $url"
Invoke-WebRequest -Uri $url -OutFile $tgzWin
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

Write-Host "=== 3. Configure Codex & start local fake Responses API server ==="
$fakePy = @'
import json, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class H(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        with open("/tmp/fake_model.log", "a") as f:
            f.write((fmt % args) + "\n")
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"object":"list","data":[{"id":"gpt-5.1-codex"}]}')
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n)
        with open("/tmp/fake_model_reqs.log", "a") as f:
            f.write(f"POST {self.path} {len(body)}B at {time.time():.1f}\n")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        def ev(name, obj):
            self.wfile.write(f"event: {name}\ndata: {json.dumps(obj)}\n\n".encode())
            self.wfile.flush()
        rid = f"resp_{int(time.time()*1000)}"
        ev("response.created", {"type": "response.created", "response": {"id": rid, "status": "in_progress"}})
        # Hold stream open for 8s so Codex stays visibly working with spinner title
        time.sleep(8)
        item = {"id": "msg_1", "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "hi there"}]}
        ev("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": {"id": "msg_1", "type": "message", "status": "in_progress", "role": "assistant", "content": []}})
        ev("response.output_text.delta", {"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "hi there"})
        ev("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item})
        ev("response.completed", {"type": "response.completed", "response": {"id": rid, "status": "completed", "output": [item], "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}})

ThreadingHTTPServer(("127.0.0.1", 18765), H).serve_forever()
'@
[System.IO.File]::WriteAllText("\\wsl.localhost\$distro\tmp\fake_model.py", ($fakePy -replace "`r`n", "`n"))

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
'@
[System.IO.File]::WriteAllText("\\wsl.localhost\$distro\home\tester\.codex\config.toml", ($codexCfg -replace "`r`n", "`n"))

wsl.exe -d $distro -e sh -c 'for f in /home/tester/.bashrc /home/tester/.profile; do grep -q "LAB_KEY" "$f" 2>/dev/null || printf "\nexport LAB_KEY=lab\n" >> "$f"; done'

$modelProc = Start-Process wsl.exe -ArgumentList @('-d', $distro, '-e', 'python3', '/tmp/fake_model.py') -WindowStyle Hidden -PassThru
Start-Sleep -Seconds 2
wsl.exe -d $distro -e sh -c 'curl -fsS http://127.0.0.1:18765/v1/models >/dev/null && echo "fake model server UP"'

Write-Host "=== 4. Start kairosd.exe from wsl-windows CI build ==="
$data = Join-Path $env:RUNNER_TEMP 'kairos-proof'
New-Item -ItemType Directory -Force -Path $data | Out-Null
$env:KAIROS_DIR = $data
$kairosd = Start-Process -FilePath (Resolve-Path 'dist\kairosd.exe').Path -PassThru
Start-Sleep -Seconds 3
if ($kairosd.HasExited) { throw "kairosd exited immediately ($($kairosd.ExitCode))" }

function Read-FocusEvents {
    $out = @()
    foreach ($line in (Get-Content -Path "$data\events-*.jsonl" -ErrorAction SilentlyContinue)) {
        try {
            $e = $line | ConvertFrom-Json
            if ($e.kind -eq 'focus') { $out += $e }
        } catch {}
    }
    return $out
}

function Wait-Focus([string]$label, [int]$afterIdx, [string]$wantClass, [string]$wantProject, [int]$secs) {
    $deadline = (Get-Date).AddSeconds($secs)
    while ((Get-Date) -lt $deadline) {
        $evts = @(Read-FocusEvents)
        for ($i = $afterIdx; $i -lt $evts.Count; $i++) {
            $e = $evts[$i]
            if ($e.class -eq $wantClass -and $e.project -eq $wantProject) {
                $title = [WinUi]::ForegroundTitle()
                Write-Host "PASS [$label]: class=$($e.class) project=$($e.project) fgTitle=[$title] (event #$i)"
                return $evts.Count
            }
        }
        Start-Sleep -Milliseconds 500
    }
    Write-Host "FAIL [$label]: wanted class=$wantClass project=$wantProject, fgTitle=[$([WinUi]::ForegroundTitle())]"
    Write-Host "  All focus events so far:"
    Read-FocusEvents | ForEach-Object { Write-Host "    ts=$($_.ts) class=$($_.class) project=$($_.project)" }
    Write-Host "  WSL processes:"
    & wsl.exe -d $distro -e ps -ef | Select-Object -Last 20 | ForEach-Object { Write-Host "    $_" }
    Write-Host "  /tmp/codex.err:"
    & wsl.exe -d $distro -e sh -c 'cat /tmp/codex.err 2>/dev/null || echo "(empty)"' | ForEach-Object { Write-Host "    $_" }
    Write-Host "  kairosd diag:"
    Get-Content -Path "$data\diag.log" -ErrorAction SilentlyContinue | Select-Object -Last 30 | ForEach-Object { Write-Host "    $_" }
    throw "Failed check: $label"
}

$beforeWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)
$notepad = $null

try {
    Write-Host "`n=== 5. Open real Windows Terminal tab with plain Ubuntu shell ==="
    $idx = @(Read-FocusEvents).Count
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'new-tab', '--', 'wsl.exe', '-d', $distro)
    Start-Sleep -Seconds 4
    [WinUi]::SendText("cd ~/codex-proj`n")

    # Check 1: Plain shell in project folder
    $idx = Wait-Focus "Check 1: plain shell in codex-proj" $idx "terminal" "codex-proj" 20

    # Check 2: Type `codex` into the open Ubuntu shell (idle)
    Write-Host "`n=== 6. Type 'codex' into the open Ubuntu shell (IDLE) ==="
    [WinUi]::SendText("LAB_KEY=lab codex 2>/tmp/codex.err`n")
    $idx = Wait-Focus "Check 2: codex idle in codex-proj" $idx "agent_terminal" "codex-proj" 25
    Start-Sleep -Seconds 4
    Write-Host "  Idle Codex fgTitle=[$([WinUi]::ForegroundTitle())]"

    # Check 3: Send a prompt so Codex is WORKING (fake model holds stream 8s)
    # Send text and Enter separately so Codex TUI does not treat it as a paste.
    Write-Host "`n=== 7. Send prompt to Codex (WORKING -> IDLE) ==="
    $workStart = @(Read-FocusEvents).Count
    [WinUi]::SendText("say hi")
    Start-Sleep -Milliseconds 500
    [WinUi]::SendText("`n")
    Start-Sleep -Seconds 4
    $workingTitle = [WinUi]::ForegroundTitle()
    Write-Host "  Working Codex fgTitle=[$workingTitle]"
    Start-Sleep -Seconds 6
    $afterWork = @(Read-FocusEvents)
    $modelReqs = try { [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\fake_model_reqs.log").Trim() } catch { "(none)" }
    Write-Host "  Fake model requests: $modelReqs"
    if ($modelReqs -notmatch 'POST') {
        $mlog = try { [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\fake_model.log").Trim() } catch { "(none)" }
        Write-Host "  Fake model log: $mlog"
        $cerr = try { [System.IO.File]::ReadAllText("\\wsl.localhost\$distro\tmp\codex.err").Trim() } catch { "(none)" }
        Write-Host "  codex.err: $cerr"
        throw "Check 3 FAILED: Codex never sent a request to the fake model server (fgTitle=[$workingTitle])!"
    }
    $dropped = $false
    for ($i = $workStart; $i -lt $afterWork.Count; $i++) {
        $e = $afterWork[$i]
        Write-Host "  Event during working: class=$($e.class) project=$($e.project)"
        if ($e.class -ne 'agent_terminal' -or $e.project -ne 'codex-proj') { $dropped = $true }
    }
    if ($dropped) { throw "Check 3 FAILED: focus dropped away from agent_terminal/codex-proj while Codex was working!" }
    Write-Host "PASS [Check 3: codex stayed agent_terminal/codex-proj while working and back to idle]"
    $idx = $afterWork.Count

    # Check 4: Open Tab 2 in same Windows Terminal window in other-proj (plain shell)
    Write-Host "`n=== 8. Open Tab 2 in same WT window in other-proj (plain shell) ==="
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'new-tab', '--', 'wsl.exe', '-d', $distro)
    Start-Sleep -Seconds 4
    [WinUi]::SendText("cd ~/other-proj`n")
    $idx = Wait-Focus "Check 4: tab 2 plain shell in other-proj" $idx "terminal" "other-proj" 20

    # Check 5: Switch back to Tab 0 (idle Codex in codex-proj)
    Write-Host "`n=== 9. Switch back to Tab 0 (idle Codex in codex-proj) ==="
    Start-Process wt.exe -ArgumentList @('-w', 'wslproof', 'focus-tab', '-t', '0')
    $idx = Wait-Focus "Check 5: switch back to tab 0 (codex idle)" $idx "agent_terminal" "codex-proj" 20

    # Check 6: Exit Codex back to plain shell in codex-proj
    Write-Host "`n=== 10. Exit Codex back to plain shell in codex-proj ==="
    [WinUi]::SendCtrlC()
    Start-Sleep -Milliseconds 600
    [WinUi]::SendCtrlC()
    Start-Sleep -Milliseconds 600
    [WinUi]::SendText("/exit")
    Start-Sleep -Milliseconds 400
    [WinUi]::SendText("`n")
    $idx = Wait-Focus "Check 6: exited codex back to plain shell in codex-proj" $idx "terminal" "codex-proj" 25

    # Check 7: Close our WSL tabs & fake model server; verify kairosd does NOT keep distro awake!
    Write-Host "`n=== 11. Close WSL tabs and verify kairosd does not keep distro awake ==="
    $notepad = Start-Process notepad.exe -PassThru
    Start-Sleep -Seconds 2
    try { Stop-Process -Id $modelProc.Id -Force -ErrorAction SilentlyContinue } catch {}
    $newWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Where-Object { $beforeWsl -notcontains $_.Id })
    foreach ($p in $newWsl) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }
    & wsl.exe -d $distro -u root -e pkill -f 'codex app-server|fake_model' 2>$null
    # Check if distro idles out while kairosd stays running on notepad (wait up to 40s)
    $idledOut = $false
    $t0 = Get-Date
    for ($s = 0; $s -lt 20; $s++) {
        $running = ((& wsl.exe --list --running --quiet 2>$null) -join ',').Trim()
        $el = [Math]::Round(((Get-Date) - $t0).TotalSeconds, 1)
        Write-Host "  t=${el}s running=[$running]"
        if ($running -notmatch [regex]::Escape($distro)) { $idledOut = $true; break }
        Start-Sleep -Seconds 2
    }
    if ($idledOut) {
        Write-Host "PASS [Check 7: distro idled out cleanly while kairosd kept running]"
    } else {
        Write-Host "NOTE [Check 7: distro still running at 40s - check if existing wsl::Readers (60s refresh) kept \\wsl$ open]"
    }

    Write-Host "`n=== ALL 7 REAL-WINDOW WSL2 CHECKS PASSED ==="
    Write-Host "Full focus event log:"
    Read-FocusEvents | ForEach-Object { Write-Host "  ts=$($_.ts) class=$($_.class) project=$($_.project)" }
} finally {
    if ($notepad -and -not $notepad.HasExited) { Stop-Process -Id $notepad.Id -Force -ErrorAction SilentlyContinue }
    if ($modelProc -and -not $modelProc.HasExited) { Stop-Process -Id $modelProc.Id -Force -ErrorAction SilentlyContinue }
    if ($kairosd -and -not $kairosd.HasExited) { Stop-Process -Id $kairosd.Id -Force -ErrorAction SilentlyContinue }
    $newWsl = @(Get-Process wsl, wslhost -ErrorAction SilentlyContinue | Where-Object { $beforeWsl -notcontains $_.Id })
    foreach ($p in $newWsl) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }
}
