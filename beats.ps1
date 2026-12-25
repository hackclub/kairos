# Does Hackatime's VS Code plugin run in a Remote-WSL window, and do its heartbeats reach Kairos?
param([string]$Case, [string]$Exe)
$ErrorActionPreference = 'Stop'
$D = 'Ubuntu-24.04'
$Id = 'hackatime.hackatime-time-tracker'
function Bash([string]$User, [string]$Script) { $Script | & wsl.exe -d $D -u $User -- bash -c "tr -d '\r' | bash" }
function Events {
    foreach ($f in (Get-ChildItem $env:KAIROS_DIR -Filter 'events-*.jsonl' -ErrorAction SilentlyContinue)) {
        foreach ($l in (Get-Content $f.FullName)) { if ($l.Trim()) { $l | ConvertFrom-Json } }
    }
}
Add-Type -AssemblyName System.Windows.Forms
Add-Type -Namespace K -Name W -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, System.Text.StringBuilder s, int n);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
'@
function Title { $b = [Text.StringBuilder]::new(512); [K.W]::GetWindowTextW([K.W]::GetForegroundWindow(), $b, 512) | Out-Null; $b.ToString() }
function Front {
    $w = Get-Process Code -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
    if (-not $w) { Write-Host 'no VS Code window'; return }
    [K.W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [K.W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [K.W]::SetForegroundWindow($w.MainWindowHandle) | Out-Null
    Start-Sleep 1
    [System.Windows.Forms.SendKeys]::SendWait('{ESC}')
}

Bash 'root' @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
printf '[user]\ndefault=tester\n' > /etc/wsl.conf
su - tester -c '
mkdir -p ~/proj/src && cd ~/proj && git init -q
git config user.email tester@example.com; git config user.name Tester
git remote add origin https://github.com/ada/beats-demo.git
echo "fn main() {}" > src/main.rs; git add .; git commit -q -m init
'
'@
& wsl.exe --terminate $D
Start-Sleep 2
$env:KAIROS_DIR = Join-Path $env:RUNNER_TEMP 'kd'
New-Item -ItemType Directory -Force $env:KAIROS_DIR | Out-Null
# What `kairos install` leaves, with nowhere to pass heartbeats on to.
$key = [guid]::NewGuid().ToString()
$cfg = Join-Path $env:USERPROFILE '.wakatime.cfg'
"[settings]`napi_url = http://127.0.0.1:24816/wakatime/v1`napi_key = $key`ndebug = true`n" | Set-Content -NoNewline $cfg
@{ key = $key; config = $cfg; existed = $false; api_url = $null; api_key = $null } | ConvertTo-Json | Set-Content (Join-Path $env:KAIROS_DIR 'wakatime.json')

Invoke-WebRequest 'https://update.code.visualstudio.com/latest/win32-x64-archive/stable' -OutFile code.zip
Expand-Archive code.zip -DestinationPath vscode
$code = (Resolve-Path 'vscode\bin\code.cmd').Path
$user = Join-Path $env:RUNNER_TEMP 'vsdata'; $ext = Join-Path $env:RUNNER_TEMP 'vsext'
New-Item -ItemType Directory -Force "$user\User" | Out-Null
'{"security.workspace.trust.enabled":false,"workbench.startupEditor":"none","telemetry.telemetryLevel":"off","extensions.ignoreRecommendations":true,"editor.autoClosingBrackets":"never","editor.quickSuggestions":{"other":"off"},"editor.suggestOnTriggerCharacters":false}' | Set-Content "$user\User\settings.json"
& $code --user-data-dir $user --extensions-dir $ext --install-extension ms-vscode-remote.remote-wsl
& $code --user-data-dir $user --extensions-dir $ext --install-extension $Id
$pkg = Get-ChildItem $ext -Filter 'hackatime.*' -Directory | Select-Object -First 1
$j = Get-Content (Join-Path $pkg.FullName 'package.json') -Raw | ConvertFrom-Json
Write-Host "RESULT $Id $($j.version) extensionKind=$($j.extensionKind -join ',') (empty means VS Code picks the workspace side)"

if ($Case -eq 'both') {
    # The same address Kairos gives the plugins on Windows, to see whether it works from inside WSL.
    Bash 'tester' "printf '[settings]\napi_url = http://127.0.0.1:24816/wakatime/v1\napi_key = $key\ndebug = true\n' > ~/.wakatime.cfg"
}
Start-Process (Resolve-Path $Exe).Path -WorkingDirectory $env:RUNNER_TEMP -WindowStyle Hidden
Start-Sleep 4
if ($Case -eq 'windows') {
    $p = Join-Path $env:USERPROFILE 'code\winproj'; New-Item -ItemType Directory -Force "$p\src" | Out-Null
    git -C $p init -q; "fn main() {}" | Set-Content "$p\src\main.rs"
    & $code --user-data-dir $user --extensions-dir $ext $p "$p\src\main.rs"
} else {
    & $code --user-data-dir $user --extensions-dir $ext --folder-uri "vscode-remote://wsl+$D/home/tester/proj"
    $n = 0
    while ($n -lt 30 -and -not (Get-CimInstance Win32_Process -Filter "name='wsl.exe'" | Where-Object { $_.CommandLine -match 'server|sh ' })) { Start-Sleep 5; $n++ }
    Start-Sleep 30
    if ($Case -eq 'both') {
        # What "Install in WSL" does, then the window is opened again so it loads.
        Bash 'tester' "`$(ls -d ~/.vscode-server/bin/*/bin/code-server | head -1) --install-extension $Id 2>&1 | tail -2"
        Get-Process Code | Stop-Process -Force; Start-Sleep 3
        & $code --user-data-dir $user --extensions-dir $ext --folder-uri "vscode-remote://wsl+$D/home/tester/proj"
        Start-Sleep 30
    }
    & $code --user-data-dir $user --extensions-dir $ext --reuse-window --file-uri "vscode-remote://wsl+$D/home/tester/proj/src/main.rs"
}
Start-Sleep 20
foreach ($k in 1..3) {
    Front
    Write-Host "window: $(Title)"
    [System.Windows.Forms.SendKeys]::SendWait('^1'); Start-Sleep -Milliseconds 400; [System.Windows.Forms.SendKeys]::SendWait('^{END}')
    foreach ($c in "{ENTER}// line $k".Replace('{ENTER}', "`n").ToCharArray()) { [System.Windows.Forms.SendKeys]::SendWait($(if ($c -eq "`n") { '{ENTER}' } else { "$c" })); Start-Sleep -Milliseconds 60 }
    [System.Windows.Forms.SendKeys]::SendWait('^s')
    Start-Sleep 12
}
Start-Sleep 35
$file = if ($Case -eq 'windows') { Get-Content "$p\src\main.rs" -Raw } else { (& wsl.exe -d $D -u tester -- cat /home/tester/proj/src/main.rs) -join "`n" }
Write-Host "RESULT saved lines by hand: $(([regex]::Matches($file, '// line')).Count) of 3"
$ev = @(Events)
$ev | Where-Object { $_.kind -in 'heartbeat', 'file_save', 'focus' } | ForEach-Object { Write-Host "  $($_ | ConvertTo-Json -Compress)" }
foreach ($k in 'heartbeat', 'file_save') { Write-Host "RESULT ${Case}: $k=$(@($ev | Where-Object kind -eq $k).Count) in project=$(@($ev | Where-Object { $_.kind -eq $k -and $_.project }).Count)" }
Write-Host '--- which side ran the plugin'
Get-ChildItem "$user\logs" -Recurse -Filter '*exthost*.log' | Select-String $Id | Select-Object -First 5 | ForEach-Object { Write-Host "  windows: $($_.Line)" }
if ($Case -ne 'windows') {
    Bash 'tester' "timeout 5 bash -c 'echo > /dev/tcp/127.0.0.1/24816' && echo 'RESULT kairosd answers from inside WSL' || echo 'RESULT kairosd cannot be reached from inside WSL'"
    Bash 'tester' "grep -rh '$Id' ~/.vscode-server/data/logs 2>/dev/null | head -5 | sed 's/^/  wsl: /'; ls ~/.vscode-server/extensions 2>/dev/null | sed 's/^/  wsl extension: /'; ls -a ~/.wakatime 2>/dev/null | sed 's/^/  wsl .wakatime: /'; tail -c 5000 ~/.wakatime/wakatime.log 2>/dev/null"
}
Write-Host '--- windows wakatime log'
Get-ChildItem "$env:USERPROFILE\.wakatime" -Filter '*.log' -ErrorAction SilentlyContinue | ForEach-Object { Get-Content $_.FullName -Tail 8 }
exit 0
