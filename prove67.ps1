param([string]$Case, [string]$Exe, [string]$Label)
$ErrorActionPreference = 'Stop'
$D = 'Ubuntu-24.04'
$env:WSL_UTF8 = '1'
function Bash([string]$User, [string]$Script) { $Script | & wsl.exe -d $D -u $User -- bash -c "tr -d '\r' | bash" }
function Events([string]$Kind) {
    foreach ($f in (Get-ChildItem $env:KAIROS_DIR -Filter 'events-*.jsonl' -ErrorAction SilentlyContinue)) {
        foreach ($l in (Get-Content $f.FullName)) { if ($l.Trim()) { $e = $l | ConvertFrom-Json; if ($e.kind -eq $Kind) { $e } } }
    }
}
function Running { (@(& wsl.exe --list --running --quiet 2>$null | ForEach-Object { ($_ -replace "`0", '').Trim() } | Where-Object { $_ }) -join ',') }
Bash 'root' @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
printf '[user]\ndefault=tester\n' > /etc/wsl.conf
su - tester -c '
mkdir -p ~/.codex/sessions/2026/12/25
for p in proj two; do
mkdir -p ~/$p/src && cd ~/$p && git init -q
git config user.email tester@example.com; git config user.name Tester
git remote add origin https://github.com/ada/$p-demo.git
echo "fn main() {}" > src/main.rs; git add .; git commit -q -m init
done
cat > ~/work.sh <<"X"
cd ~/proj
printf "// one\n// two\n" >> src/main.rs
sleep 12
ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
f=~/.codex/sessions/2026/12/25/rollout-2026-12-25T17-00-00-c.jsonl
printf "{\"timestamp\":\"%s\",\"type\":\"session_meta\",\"payload\":{\"id\":\"c\",\"cwd\":\"/home/tester/proj\",\"source\":\"cli\",\"thread_source\":\"user\",\"cli_version\":\"0.167.0\"}}\n" "$ts" > $f
printf "{\"timestamp\":\"%s\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"one two three\"}}\n" "$ts" >> $f
sleep 25
printf "a\nb\nc\n" > src/new.rs; git add src/new.rs; git commit -q -m "a message that must not leave"
git rev-parse HEAD
sleep 20
X
'
'@
& wsl.exe --terminate $D
Start-Sleep 2
$env:KAIROS_DIR = Join-Path $env:RUNNER_TEMP 'kd'
New-Item -ItemType Directory -Force $env:KAIROS_DIR | Out-Null
$exePath = (Resolve-Path $Exe).Path
function Start-Kairos { Start-Process $exePath -WorkingDirectory $env:RUNNER_TEMP -WindowStyle Hidden; Start-Sleep 4 }
$bad = @()

if ($Case -eq 'commit') {
    Start-Kairos
    $sha = (& wsl.exe -d $D -u tester -- bash /home/tester/work.sh | Select-Object -Last 1).Trim()
    Start-Sleep 5
    $commits = @(Events 'commit'); $diffs = @(Events 'diff')
    @($commits) + @($diffs) | ForEach-Object { Write-Host "  $($_ | ConvertTo-Json -Compress -Depth 6)" }
    Write-Host "RESULT $Label commit: prompts=$(@(Events 'prompt').Count) commits=$($commits.Count) diffs=$($diffs.Count) (made $sha)"
    if ($commits.Count -ne 1 -or $commits[0].sha -ne $sha -or $commits[0].added -ne 3 -or $commits[0].files -ne 1 -or $commits[0].project -ne 'ada/proj-demo') { $bad += 'commit' }
    if ($diffs.Count -lt 1 -or $diffs[0].added -ne 2 -or $diffs[0].files -ne 1 -or $diffs[0].project -ne 'ada/proj-demo') { $bad += 'diff' }
    if (Select-String -Path "$env:KAIROS_DIR\*" -Pattern 'must not leave' -Quiet -ErrorAction SilentlyContinue) { $bad += 'commit message written' }
}
if ($Case -in 'flags', 'stop', 'close', 'quiet') {
    # A distro Kairos knows a repo in is shut down (stop, and quiet asks nothing for 12 s after), with a debug shell opened
    # after (flags), or its terminal is just closed (close). Windows writes down every process started and its command.
    & auditpol /set /subcategory:"{0CCE922B-69AE-11D9-BED3-505054503030}" /success:enable | Out-Null
    & reg add 'HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\Audit' /v ProcessCreationIncludeCmdLine_Enabled /t REG_DWORD /d 1 /f | Out-Null
    if ($Label -ne 'without') { Start-Kairos }
    & wsl.exe -d $D -u tester -- bash /home/tester/work.sh | Out-Null
    $t0 = Get-Date
    if ($Case -ne 'close') { & wsl.exe --terminate $D }
    if ($Case -eq 'flags') {
        Start-Sleep 3
        $i = [System.Diagnostics.ProcessStartInfo]::new('wsl.exe', '--debug-shell'); $i.UseShellExecute = $false; $i.RedirectStandardInput = $true; $i.RedirectStandardOutput = $true
        $p = [System.Diagnostics.Process]::Start($i)
    }
    if ($Case -eq 'quiet') { Start-Sleep 12 }
    $was = 'x'; $upAt = 0
    while (((Get-Date) - $t0).TotalSeconds -lt 40) {
        $r = Running
        if ($r -ne $was) { Write-Host "RESULT $Label ${Case} +$([math]::Round(((Get-Date) - $t0).TotalSeconds, 1))s running=[$r]"; $was = $r; if ($r) { $upAt++ } }
        Start-Sleep -Milliseconds 500
    }
    Get-WinEvent -FilterHashtable @{ LogName = 'Security'; Id = 4688; StartTime = $t0.AddSeconds(-7); EndTime = $t0.AddSeconds(15) } | Sort-Object TimeCreated | ForEach-Object {
        $x = @{}; foreach ($d in ([xml]$_.ToXml()).Event.EventData.Data) { $x[$d.Name] = $d.'#text' }
        $from = Split-Path $x.ParentProcessName -Leaf
        if ($x.NewProcessName -match 'wsl|git|vmmem|vmwp' -and $from -ne 'pwsh.exe' -and $x.CommandLine -notmatch '--list --running --quiet$|conhost') {
            Write-Host "RESULT   +$([math]::Round(($_.TimeCreated - $t0).TotalSeconds, 2))s $from -> $($x.CommandLine)"
        } elseif ($from -eq 'kairosd.exe') { Write-Host "RESULT   +$([math]::Round(($_.TimeCreated - $t0).TotalSeconds, 2))s kairosd -> $($x.CommandLine)" }
    }
    if ($Case -ne 'close' -and $upAt) { $bad += 'distro started' }
    if ($p -and -not $p.HasExited) { $p.Kill($true) }
}
if ($Case -eq 'hung') {
    Add-Type -Namespace K -Name W -MemberDefinition @'
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, System.Text.StringBuilder s, int n);
'@
    Add-Type -AssemblyName System.Windows.Forms
    function Title { $b = [Text.StringBuilder]::new(512); [K.W]::GetWindowTextW([K.W]::GetForegroundWindow(), $b, 512) | Out-Null; $b.ToString() }
    function Focus { @(Events 'focus') | ForEach-Object { "$($_.ts) $($_.class):$($_.project)" } }
    Start-Kairos
    Start-Process wt.exe -ArgumentList @('-w', 'hung', 'new-tab', '--', 'wsl.exe', '-d', $D, '--cd', '/home/tester/proj')
    $n = 0; while ($n -lt 25 -and -not ((Focus) -match 'terminal:ada/proj-demo')) { Start-Sleep 1; $n++ }
    Write-Host "in front: $(Title)"; Focus | ForEach-Object { Write-Host "  $_" }
    if (-not ((Focus) -match 'terminal:ada/proj-demo')) { throw 'the tab was never seen in its project' }
    Bash 'root' 'ps -eo pid,args | grep -i [p]lan9; pkill -STOP -f plan9; ps -eo pid,stat,args | grep -i [p]lan9'
    $probe = Start-Job { param($p) Test-Path $p } -ArgumentList "\\wsl.localhost\$D\home\tester\two\nothing-$(Get-Random)"
    $done = Wait-Job $probe -Timeout 5
    Write-Host "RESULT the share hangs: $($null -eq $done)"
    if ($done) { throw 'the share still answers, nothing to test' }
    # A folder not looked at before, so its lookup has to go to the share.
    [System.Windows.Forms.SendKeys]::SendWait('cd ~/two{ENTER}')
    Start-Sleep 8
    # Started in the checkout, so it's told apart from the tab: testing there, not other.
    Start-Process notepad.exe
    $n = 0; while ($n -lt 50 -and (Title) -notmatch 'Notepad') { Start-Sleep -Milliseconds 100; $n++ }
    $from = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() / 1000
    Write-Host "in front: $(Title)"
    $seen = $null; $n = 0
    while ($n -lt 60 -and -not $seen) { Start-Sleep -Milliseconds 500; $n++; $seen = @(Events 'focus') | Where-Object { $_.class -eq 'testing' -and $_.ts -ge $from - 3 } | Select-Object -First 1 }
    Focus | ForEach-Object { Write-Host "  $_" }
    $late = if ($seen) { "$([math]::Round($seen.ts - $from, 1))s after it came up" } else { 'not within 30s' }
    Write-Host "RESULT $Label hung: notepad seen $late"
    if (-not $seen -or $seen.ts - $from -gt 5) { $bad += 'window behind a hung share' }
    & wsl.exe -d $D -u root -- pkill -CONT -f plan9
}
Get-Process kairosd -ErrorAction SilentlyContinue | Stop-Process -Force
Write-Host "RESULT $Label ${Case}: $(if ($bad) { "FAIL $($bad -join ', ')" } else { 'ok' })"
if ($Label -eq 'after' -and $bad) { exit 1 }
exit 0
