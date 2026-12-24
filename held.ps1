param([string]$Case, [string]$Exe, [string]$Label)
$ErrorActionPreference = 'Stop'
$D = 'Ubuntu-24.04'
$Day = '/home/tester/.codex/sessions/2026/12/24'

function Bash([string]$User, [string]$Script) { $Script | & wsl.exe -d $D -u $User -- bash -c "tr -d '\r' | bash" }
function Events([string]$Dir, [string]$Kind) {
    $out = @()
    foreach ($f in (Get-ChildItem $Dir -Filter 'events-*.jsonl' -ErrorAction SilentlyContinue)) {
        foreach ($l in (Get-Content $f.FullName -ErrorAction SilentlyContinue)) {
            if ($l.Trim()) { $e = $l | ConvertFrom-Json; if ($e.kind -eq $Kind) { $out += $e } }
        }
    }
    return ,$out
}
function Show-Wsl([string]$When) {
    Write-Host "--- wsl processes $When"
    Get-CimInstance Win32_Process -Filter "name='wsl.exe' or name='wslhost.exe'" | ForEach-Object { Write-Host "  $($_.ProcessId) <- $($_.ParentProcessId) $($_.CommandLine)" }
}
function Running { @(& wsl.exe --list --running --quiet 2>$null | ForEach-Object { ($_ -replace "`0", '').Trim() } | Where-Object { $_ }) }
function Codex([string]$Id, [string]$Words) {
    $ts = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    return '{"timestamp":"' + $ts + '","type":"session_meta","payload":{"id":"' + $Id + '","cwd":"/home/tester/proj","source":"cli","thread_source":"user","cli_version":"0.167.0"}}' + "`n" +
           '{"timestamp":"' + $ts + '","type":"event_msg","payload":{"type":"user_message","message":"' + $Words + '"}}' + "`n"
}

Bash 'root' @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
su - tester -c '
mkdir -p ~/.codex/sessions/2026/12/24 ~/proj/src && cd ~/proj && git init -q
git config user.email tester@example.com; git config user.name Tester
git remote add origin https://github.com/ada/held-demo.git
echo "fn main() {}" > src/main.rs; git add .; git commit -q -m init
cat > ~/work.sh <<"X"
sleep 15
ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
f=~/.codex/sessions/2026/12/24/rollout-2026-12-24T17-00-00-held.jsonl
printf "{\"timestamp\":\"%s\",\"type\":\"session_meta\",\"payload\":{\"id\":\"held\",\"cwd\":\"/home/tester/proj\",\"source\":\"cli\",\"thread_source\":\"user\",\"cli_version\":\"0.167.0\"}}\n" "$ts" > $f
printf "{\"timestamp\":\"%s\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"one two three\"}}\n" "$ts" >> $f
sleep 20
X
'
chmod -R a+rwX /home/tester/.codex /home/tester/proj
'@
& wsl.exe --terminate $D
Start-Sleep 2

$dir = Join-Path $env:RUNNER_TEMP "kd-$Case"
New-Item -ItemType Directory -Force $dir | Out-Null
& icacls $dir /grant "$($env:USERNAME):(OI)(CI)F" | Out-Null
$env:KAIROS_DIR = $dir
$exePath = (Resolve-Path $Exe).Path

function Start-Kairos { Start-Process $exePath -WorkingDirectory $env:RUNNER_TEMP -WindowStyle Hidden }
$hold = { Start-Process wsl.exe -ArgumentList @('-d', $D, '-u', 'tester', '--', 'bash', '/home/tester/work.sh') -PassThru -WindowStyle Hidden }

switch ($Case) {
    'elevated' {
        # kairosd runs as a normal program, the terminal as Administrator.
        $cmd = Join-Path $dir 'start.cmd'
        "set KAIROS_DIR=$dir`r`nwhoami /groups > `"$dir\groups.txt`"`r`n`"$exePath`" > `"$dir\out.txt`" 2>&1" | Set-Content -Encoding ascii $cmd
        # A program whose file is labelled medium starts at medium, whatever starts it.
        Copy-Item "$env:SystemRoot\System32\cmd.exe" "$dir\normal.exe"
        & icacls "$dir\normal.exe" /setintegritylevel M | Out-Null
        Start-Process "$dir\normal.exe" -ArgumentList '/c', $cmd -WindowStyle Hidden
        Start-Sleep 6
        Write-Host "kairosd level: $((Get-Content "$dir\groups.txt" | Select-String 'Mandatory Label') -join ' ')"
        Write-Host "this shell:    $((whoami /groups | Select-String 'Mandatory Label') -join ' ')"
        if ((Get-Content "$dir\groups.txt" -Raw) -notmatch 'Medium Mandatory') { throw 'kairosd is not running as a normal program' }
        if (-not (Get-Process kairosd -ErrorAction SilentlyContinue)) { Get-Content "$dir\out.txt"; throw 'kairosd did not start' }
        $p = & $hold
        Start-Sleep 8; Show-Wsl 'while held'
        $p.WaitForExit()
    }
    'piped' {
        Start-Kairos; Start-Sleep 4
        $i = [System.Diagnostics.ProcessStartInfo]::new('wsl.exe', "-d $D -u tester -- bash /home/tester/work.sh")
        $i.UseShellExecute = $false; $i.CreateNoWindow = $true
        $i.RedirectStandardInput = $true; $i.RedirectStandardOutput = $true; $i.RedirectStandardError = $true
        $p = [System.Diagnostics.Process]::Start($i)
        Start-Sleep 8; Show-Wsl 'while held'
        $p.WaitForExit()
    }
    { $_ -in 'vscode', 'share' } {
        Invoke-WebRequest 'https://update.code.visualstudio.com/latest/win32-x64-archive/stable' -OutFile code.zip
        Expand-Archive code.zip -DestinationPath vscode
        $code = (Resolve-Path 'vscode\bin\code.cmd').Path
        $user = Join-Path $env:RUNNER_TEMP 'vsdata'; $ext = Join-Path $env:RUNNER_TEMP 'vsext'
        New-Item -ItemType Directory -Force "$user\User" | Out-Null
        '{"security.workspace.trust.enabled":false,"workbench.startupEditor":"none","telemetry.telemetryLevel":"off","security.allowedUNCHosts":["wsl$","wsl.localhost"],"extensions.ignoreRecommendations":true}' | Set-Content "$user\User\settings.json"
    }
    'vscode' {
        & $code --user-data-dir $user --extensions-dir $ext --install-extension ms-vscode-remote.remote-wsl
        Start-Kairos
        & $code --user-data-dir $user --extensions-dir $ext --folder-uri "vscode-remote://wsl+$D/home/tester/proj"
        $n = 0
        while ($n -lt 36 -and -not (Get-CimInstance Win32_Process -Filter "name='wsl.exe'" | Where-Object { $_.CommandLine -match 'server|sh ' })) { Start-Sleep 5; $n++ }
        Start-Sleep 40
        Show-Wsl 'with VS Code Remote-WSL open and no terminal'
        Write-Host "running: $((Running) -join ',')"
        # Written from Windows so no wsl.exe of the test holds the distro.
        [IO.File]::WriteAllText("\\wsl$\$D$($Day -replace '/','\')\rollout-2026-12-24T17-00-00-held.jsonl", (Codex 'held' 'one two three'))
        Start-Sleep 25
        Show-Wsl 'at the end'
    }
    'share' {
        Start-Kairos
        & $code --user-data-dir $user --extensions-dir $ext --disable-extensions "\\wsl$\$D\home\tester\proj"
        Start-Sleep 25
        Show-Wsl 'with a \\wsl$ folder open in Windows VS Code'
        $sw = [System.Diagnostics.Stopwatch]::StartNew(); $k = 0
        while ($sw.Elapsed.TotalSeconds -lt 75) {
            $k++; [IO.File]::WriteAllText("\\wsl$\$D\home\tester\proj\src\main.rs", "fn main() { /* $k */ }`n"); Start-Sleep 3
        }
        Start-Sleep 5
    }
}
Start-Sleep 5
Get-Process kairosd -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "kairosd cpu: $([math]::Round($_.CPU, 1))s" }
$prompts = Events $dir 'prompt'
$saves = Events $dir 'file_save'
$focus = Events $dir 'focus'
Write-Host "focus seen: $(($focus | ForEach-Object { "$($_.class):$($_.project)" } | Select-Object -Unique) -join ' ')"
if ($Case -eq 'share') {
    $ts = @($saves | ForEach-Object { [double]$_.ts } | Sort-Object); $gap = 0
    for ($j = 1; $j -lt $ts.Count; $j++) { $gap = [math]::Max($gap, $ts[$j] - $ts[$j - 1]) }
    Write-Host "RESULT $Label ${Case}: writes=$k saves_recorded=$($ts.Count) longest_gap=$([math]::Round($gap, 1))s"
} else {
    Write-Host "RESULT $Label ${Case}: prompts_recorded=$($prompts.Count) (1 is right) project=$($prompts.project)"
}
Get-Process kairosd -ErrorAction SilentlyContinue | Stop-Process -Force
if ($Label -eq 'after' -and $Case -ne 'share' -and $prompts.Count -ne 1) { exit 1 }
