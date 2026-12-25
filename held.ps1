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
Add-Type -Namespace K -Name W -MemberDefinition @'
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, System.Text.StringBuilder s, int n);
'@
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
        "set KAIROS_DIR=$dir`r`nwhoami /groups > `"$dir\groups.txt`"`r`nwhoami /priv > `"$dir\priv.txt`"`r`nstart /b cmd /c `"ping -n 16 127.0.0.1 >nul & wsl.exe --list --running > $dir\running.txt 2>&1`"`r`n`"$exePath`" > `"$dir\out.txt`" 2>&1" | Set-Content -Encoding ascii $cmd
        # What a normal program gets on a PC with UAC: Administrators only for denying, no privileges, medium level.
        Copy-Item "$env:SystemRoot\System32\cmd.exe" "$dir\normal.exe"
        & icacls "$dir\normal.exe" /setintegritylevel M | Out-Null
        & runas.exe /trustlevel:0x20000 "$dir\normal.exe /c $cmd"
        Start-Sleep 6
        Write-Host "kairosd level: $((Get-Content "$dir\groups.txt" | Select-String 'Mandatory Label') -join ' ')"
        Write-Host "this shell:    $((whoami /groups | Select-String 'Mandatory Label') -join ' ')"
        if ((Get-Content "$dir\groups.txt" -Raw) -notmatch 'Medium Mandatory') { throw 'kairosd is not running as a normal program' }
        if (-not (Get-Process kairosd -ErrorAction SilentlyContinue)) { Get-Content "$dir\out.txt"; throw 'kairosd did not start' }
        Write-Host "kairosd privileges: $((Get-Content "$dir\priv.txt" | Select-String '^Se') -join '; ')"
        $p = & $hold
        Start-Sleep 8; Show-Wsl 'while held'
        $p.WaitForExit()
        Write-Host "running, asked as a normal program: $(((Get-Content "$dir\running.txt" -Raw -ErrorAction SilentlyContinue) -replace "`0", '') -replace '\s+', ' ')"
    }
    'notify' {
        foreach ($base in "\\wsl$\$D\home\tester\proj\src", "\\wsl.localhost\$D\home\tester\proj\src", "$env:RUNNER_TEMP") {
            $w = [IO.FileSystemWatcher]::new($base); $w.IncludeSubdirectories = $false
            $err = 0; $script:n = 0
            $id = "w$([guid]::NewGuid())"
            foreach ($e in 'Changed', 'Created', 'Renamed', 'Error') { Register-ObjectEvent $w $e -SourceIdentifier "$id-$e" }
            try { $w.EnableRaisingEvents = $true } catch { Write-Host "RESULT ${base}: can't watch: $_"; continue }
            Start-Sleep 1
            1..5 | ForEach-Object { [IO.File]::WriteAllText("$base\win$_.rs", "$_"); Start-Sleep -Milliseconds 300 }
            Start-Sleep 2
            $win = @(Get-Event | Where-Object { $_.SourceIdentifier -like "$id*" }).Count; Get-Event | Remove-Event
            if ($base -like '\\*') { Bash 'tester' 'for i in 1 2 3 4 5; do echo $i > ~/proj/src/linux$i.rs; sleep 0.3; done'; Start-Sleep 2 }
            $lin = @(Get-Event | Where-Object { $_.SourceIdentifier -like "$id*" }).Count; Get-Event | Remove-Event
            Write-Host "RESULT ${base}: events from Windows writes=$win, from Linux writes=$lin"
            $w.Dispose()
        }
        return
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
        # The titles the window goes through while it opens.
        $was = $null; $sw = [System.Diagnostics.Stopwatch]::StartNew()
        while ($sw.Elapsed.TotalSeconds -lt 60) {
            $b = [Text.StringBuilder]::new(512); [K.W]::GetWindowTextW([K.W]::GetForegroundWindow(), $b, 512) | Out-Null
            if ("$b" -ne $was) { $was = "$b"; Write-Host "RESULT title $([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() / 1000) [$was]" }
            Start-Sleep -Milliseconds 50
        }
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
if ($Case -eq 'vscode') {
    $ed = @($focus | Where-Object class -eq 'editor')
    $focus | ForEach-Object { Write-Host "RESULT focus $($_.ts) $($_.class):$($_.project)" }
    Write-Host "RESULT $Label editor: windows=$($ed.Count) with a project=$(@($ed | Where-Object project).Count)"
    # The first seconds, before the title says WSL, are still taken for a window here.
    $wrong = @($ed | Where-Object project | Select-Object -Last 1); $none = @($ed | Where-Object { -not $_.project } | Select-Object -Last 1)
    if ($wrong -and $none) { Write-Host "RESULT $Label editor: had a project for the first $([math]::Round($none[0].ts - $wrong[0].ts, 1))s" }
    if ($Label -eq 'after' -and (-not $none -or $ed[-1].project -or ($wrong -and $none[0].ts - $wrong[0].ts -gt 10))) { exit 1 }
}
if ($Label -eq 'after' -and $Case -ne 'share' -and $prompts.Count -ne 1) { exit 1 }
