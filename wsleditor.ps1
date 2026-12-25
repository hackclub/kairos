# Real VS Code connected to WSL, typing, and what reaches Kairos and Hackatime. Needs flashes.ps1 beside it.
param([string]$Network = 'nat')
$ErrorActionPreference = 'Stop'
$D = 'Ubuntu-24.04'
$out = Join-Path $env:RUNNER_TEMP 'out'
New-Item -ItemType Directory -Force $out | Out-Null
$bin = Join-Path $env:RUNNER_TEMP 'kairos-bin'
New-Item -ItemType Directory -Force $bin | Out-Null
Copy-Item target\release\kairos.exe, target\release\kairosd.exe $bin
$data = Join-Path $env:LOCALAPPDATA 'kairos'
$failed = @()

function Bash([string]$User, [string]$Script) { $Script | & wsl.exe -d $D -u $User -- bash -c "tr -d '\r' | bash" }
function Running { @(& wsl.exe --list --running --quiet 2>$null | ForEach-Object { ($_ -replace "`0", '').Trim() } | Where-Object { $_ }) }
function Check([string]$What, $Ok) { if ($Ok) { Write-Host "PASS $What" } else { Write-Host "FAIL $What"; $script:failed += $What } }
function Beats {
    $all = @()
    foreach ($f in (Get-ChildItem $data -Recurse -Filter 'events-*.jsonl' -ErrorAction SilentlyContinue)) {
        foreach ($l in (Get-Content $f.FullName)) { if ($l -match '"kind":"heartbeat"') { $all += ($l | ConvertFrom-Json) } }
    }
    return ,$all
}
function Server-Env {
    Bash 'tester' 'for p in $(pgrep -f server-main); do tr "\0" "\n" < /proc/$p/environ | grep -E "^WAKATIME_API_URL=" && break; done'
}

Bash 'root' @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
printf '[user]\ndefault=tester\n' > /etc/wsl.conf
su - tester -c '
mkdir -p ~/wsl-editor-demo/src && cd ~/wsl-editor-demo && git init -q
git config user.email tester@example.com; git config user.name Tester
git remote add origin https://github.com/ada/wsl-editor-demo.git
printf "def main():\n    pass\n" > src/main.py; git add .; git commit -q -m init'
'@
& wsl.exe --terminate $D
Write-Host "networking: $(& wsl.exe -d $D -- wslinfo --networking-mode)"
& wsl.exe --terminate $D

# Hackatime's stand-in. The distro has no WakaTime setup, so Windows passes on for it.
@'
const http = require('http'), fs = require('fs');
http.createServer((req, res) => {
  let body = '';
  req.on('data', (c) => (body += c));
  req.on('end', () => {
    fs.appendFileSync(process.argv[2], JSON.stringify({ path: req.url, body }) + '\n');
    res.writeHead(req.method === 'GET' ? 200 : 202, { 'content-type': 'application/json' });
    res.end(req.method === 'GET' ? '{"data":{"grand_total":{"text":"7 hrs 7 mins","total_seconds":25620},"categories":[]}}' : '{"responses":[]}');
  });
}).listen(9999, '127.0.0.1');
'@ | Set-Content "$out\fake.js"
Start-Process node -ArgumentList "$out\fake.js", "$out\upstream.log" -WindowStyle Hidden
Set-Content "$env:USERPROFILE\.wakatime.cfg" "[settings]`napi_url = http://127.0.0.1:9999/api/v1`napi_key = 11111111-2222-4333-8444-555555555555"
& "$bin\kairos.exe" wakatime on
Start-Process "$bin\kairosd.exe" -WindowStyle Hidden -RedirectStandardError "$out\kairosd.log"

$zip = Join-Path $env:RUNNER_TEMP 'code.zip'
Invoke-WebRequest 'https://update.code.visualstudio.com/latest/win32-x64-archive/stable' -OutFile $zip
Expand-Archive $zip "$env:RUNNER_TEMP\code"
$code = "$env:RUNNER_TEMP\code\bin\code.cmd"
& $code --install-extension ms-vscode-remote.remote-wsl --force
$settings = "$env:APPDATA\Code\User"
New-Item -ItemType Directory -Force $settings | Out-Null
Set-Content "$settings\settings.json" '{ "security.workspace.trust.enabled": false, "workbench.startupEditor": "none" }'

function Open-Code { & $code --remote "wsl+$D" --goto /home/tester/wsl-editor-demo/src/main.py:2 /home/tester/wsl-editor-demo; Start-Sleep 90 }
function Close-Code { Get-Process Code -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 5 }
Add-Type -Namespace U -Name Win -MemberDefinition '[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr w, out uint p);'
function Front { $p = 0; [void][U.Win]::GetWindowThreadProcessId([U.Win]::GetForegroundWindow(), [ref]$p); Get-Process -Id $p -ErrorAction SilentlyContinue }
function Lines { [int](Bash 'tester' 'wc -l < ~/wsl-editor-demo/src/main.py') }
# Needs a desktop that takes key presses. If the lines didn't reach the file, nothing below it means anything.
function Type-Lines([string]$Name) {
    $shell = New-Object -ComObject WScript.Shell
    $win = Get-Process Code -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
    Write-Host "window: $($win.Id) '$($win.MainWindowTitle)' activated: $($win -and $shell.AppActivate($win.Id))"
    Start-Sleep 2
    $shell.SendKeys('^{END}')
    $had = Lines
    foreach ($i in 1..3) {
        $front = Front
        if ($front.Id -ne $win.Id) { Write-Host "in front instead of VS Code: $($front.ProcessName) '$($front.MainWindowTitle)'"; [void]$shell.AppActivate($win.Id); Start-Sleep 1 }
        foreach ($c in "${Name}$i = $i".ToCharArray()) { $shell.SendKeys("$c"); Start-Sleep -Milliseconds 120 }
        $shell.SendKeys('{ENTER}'); $shell.SendKeys('^s'); Start-Sleep 45
    }
    Start-Sleep 130
    $shell.SendKeys('{ENTER}'); $shell.SendKeys('^s'); Start-Sleep 40
    Check "typing reached the file ($Name)" ((Lines) - $had -ge 4)
}

# First connect: the server downloads and Kairos sets the distro up. Nothing changes for this server.
Open-Code
Start-Sleep 60
$setup = Bash 'tester' 'cat ~/.vscode-server/server-env-setup; ls ~/.kairos-wsl'
$setup | Tee-Object "$out\setup.txt"
Check 'set up while VS Code holds the distro' ($setup -match 'kairos-wsl/env.sh')
Close-Code
& wsl.exe --terminate $D

# Second connect: the server starts with it.
Open-Code
$envs = Server-Env
Check 'the server has the forwarder''s url' ($envs -match '127\.0\.0\.1:24818')
$ext = Bash 'tester' 'ls ~/.vscode-server/extensions'
Check 'the plugin went in' ($ext -match 'hackatime-time-tracker')
$flashes = "$out\flashes.txt"
$watch = Start-Process pwsh -ArgumentList '-NoProfile', '-File', "$PWD\flashes.ps1", $flashes -WindowStyle Hidden -PassThru
foreach ($i in 1..60) { if ((Get-Content $flashes -ErrorAction SilentlyContinue) -match '^watching') { break }; Start-Sleep 1 }
# A window of our own first, or an empty list would prove nothing.
$early = @(Get-Content $flashes -ErrorAction SilentlyContinue).Count
Start-Process conhost.exe -ArgumentList 'cmd.exe /c title watched & ping -n 4 127.0.0.1' -Wait
Check 'the watcher sees a console window' (@(Get-Content $flashes -ErrorAction SilentlyContinue).Count -gt $early)
$before = @(Get-Content $flashes -ErrorAction SilentlyContinue).Count
Type-Lines 'typed'
$new = @(Get-Content $flashes -ErrorAction SilentlyContinue | Select-Object -Skip $before)
Check 'no console window flashed' (-not $watch.HasExited -and $new.Count -eq 0)
$new | Write-Host
$watch | Stop-Process -Force -ErrorAction SilentlyContinue
$beats = Beats
$beats | ForEach-Object { "$($_.at) $($_.project) $($_.path) write=$($_.write) $($_.editor) line=$($_.cursor.line)/$($_.cursor.lines)" } | Tee-Object "$out\beats.txt"
Check 'heartbeats arrived' ($beats.Count -ge 3)
Check 'filed under the distro project' (@($beats | Where-Object { $_.project -like '*wsl-editor-demo*' }).Count -eq $beats.Count)
Check 'with the path in the project' (@($beats | Where-Object { $_.path -eq 'src/main.py' }).Count -ge 3)
Check 'writes kept' (@($beats | Where-Object { $_.write }).Count -ge 2)
Check 'no heartbeat twice' (@($beats | Group-Object at | Where-Object { $_.Count -gt 1 }).Count -eq 0)
$up = Get-Content "$out\upstream.log" -Raw
Check 'Hackatime got the Linux path' ($up -match '/home/tester/wsl-editor-demo/src/main.py')
& "$bin\kairos.exe" report 2>&1 | Tee-Object "$out\report.txt"
Check 'listening on loopback only' (-not (Get-NetTCPConnection -State Listen -LocalPort 24818, 24816 -ErrorAction SilentlyContinue | Where-Object { $_.LocalAddress -notin '127.0.0.1', '::1' }))
Bash 'tester' 'cat ~/.wakatime/wakatime.log ~/.wakatime/hackatime.log 2>/dev/null | tail -40; ps aux | grep -E "forward|server-main" | grep -v grep' | Set-Content "$out\distro.txt"

# Closed and opened again while a terminal keeps the distro up: the forwarder from before is still there, and the
# session it came from isn't.
$hold = Start-Process wsl.exe -ArgumentList '-d', $D, '-u', 'tester', '--', 'sleep', '3000' -WindowStyle Hidden -PassThru
Close-Code
Start-Sleep 15
Check 'the first forwarder is still there' (Bash 'tester' 'pgrep -f kairos-wsl/forward.js')
$had = (Beats).Count
Open-Code
Type-Lines 'again'
$more = (Beats).Count - $had
Write-Host "$more heartbeats after opening it again"
Check 'heartbeats after opening it again' ($more -ge 3)

# The usual fix for a broken connection.
Close-Code
Bash 'tester' 'pkill -f server-main; rm -rf ~/.vscode-server'
Open-Code
Start-Sleep 60
Check 'set up again in a new VS Code folder' ((Bash 'tester' 'cat ~/.vscode-server/server-env-setup') -match 'kairos-wsl/env.sh')
Close-Code
Bash 'tester' 'pkill -f server-main'
Open-Code
Check 'the url is back' ((Server-Env) -match '127\.0\.0\.1:24818')
Check 'the plugin is back' ((Bash 'tester' 'ls ~/.vscode-server/extensions') -match 'hackatime-time-tracker')
$hold | Stop-Process -Force

# The distro must still stop on its own: the forwarder can't keep it up.
Close-Code
Start-Sleep 90
Check 'distro stopped after VS Code closed' ((Running) -notcontains $D)

& "$bin\kairos.exe" wakatime off
Open-Code
Check 'off: a server is up' (Bash 'tester' 'pgrep -f server-main')
Check 'off: no url' (-not ((Server-Env) -match '24818'))
Check 'off: the added plugin is gone' (-not ((Bash 'tester' 'ls ~/.vscode-server/extensions') -match 'hackatime-time-tracker-'))
Close-Code
& wsl.exe --terminate $D
& "$bin\kairos.exe" wakatime on

# Gone like an uninstall.
Get-Process kairosd -ErrorAction SilentlyContinue | Stop-Process -Force
foreach ($i in 1..20) {
    Remove-Item "$bin\kairos.exe", "$bin\kairosd.exe" -Force -ErrorAction SilentlyContinue
    if (-not (Test-Path "$bin\kairos*.exe")) { break }
    Start-Sleep 1
}
Open-Code
$left = Bash 'tester' 'ls -a ~ ~/.vscode-server/extensions; cat ~/.vscode-server/server-env-setup 2>/dev/null'
$left | Tee-Object "$out\left.txt"
Check 'took itself out' (-not ($left -match 'kairos-wsl|hackatime-time-tracker-'))
Close-Code

if ($failed.Count) { throw "failed: $($failed -join ', ')" }
