$ErrorActionPreference = 'Continue'

function Get-RunningDistros {
    $out = & wsl.exe --list --running --quiet 2>$null
    if (-not $out) { return @() }
    return @($out | ForEach-Object { ($_ -replace "`0", "").Trim() } | Where-Object { $_ -ne "" })
}

function Show-WslProcs([string]$Label) {
    $procs = Get-CimInstance Win32_Process -Filter "Name LIKE 'wsl%' OR Name = 'vmmemWSL'" |
        Select-Object ProcessId, ParentProcessId, Name, CommandLine
    Write-Host "[$Label] running=$( (Get-RunningDistros) -join ',' ) procs=$($procs.Count)"
    foreach ($p in $procs) {
        Write-Host "  pid=$($p.ProcessId) ppid=$($p.ParentProcessId) name=$($p.Name) cmd=$($p.CommandLine)"
    }
}

function Wait-DistroStop([string]$Name, [int]$MaxSec = 45) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $MaxSec) {
        $r = Get-RunningDistros
        if ($r -notcontains $Name) {
            return [math]::Round($sw.Elapsed.TotalSeconds, 1)
        }
        Start-Sleep -Milliseconds 1000
    }
    return -1
}

function Start-PipedWsl([string[]]$ArgList) {
    $psi = [System.Diagnostics.ProcessStartInfo]::new("wsl.exe")
    foreach ($a in $ArgList) { [void]$psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [System.Diagnostics.Process]::new()
    $p.StartInfo = $psi
    [void]$p.Start()
    return $p
}

Write-Host "=== ENV ==="
wsl.exe --version
Write-Host "code cmd: $(Get-Command code -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source)"

Write-Host "`n=== SETUP ==="
& wsl.exe -d Ubuntu-24.04 -u root -- bash -lc @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
su - tester -c '
mkdir -p ~/proj/src
cd ~/proj
git init -q
git config user.email tester@example.com
git config user.name Tester
echo "fn main() {}" > src/main.rs
git add .
git commit -q -m init || true
'
'@
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2
Show-WslProcs "after-terminate"

Write-Host "`n=== TEST A: Baseline idle stop ==="
& wsl.exe -d Ubuntu-24.04 -u tester -- true
$tA = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT A: stopped_in=${tA}s"

Write-Host "`n=== TEST B: Hidden piped wsl.exe (like VS Code Remote WSL wslServer.sh / wslExeProxy) ==="
$pB = Start-PipedWsl @("-d", "Ubuntu-24.04", "-u", "tester", "--exec", "sh", "-c", "echo ready; sleep 10")
$line = $pB.StandardOutput.ReadLine()
Write-Host "piped wsl stdout: $line"
Show-WslProcs "piped-wsl-running"
$pB.WaitForExit()
Start-Sleep -Milliseconds 500
Show-WslProcs "piped-wsl-after-exit"
$tB = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT B: stopped_in=${tB}s"

Write-Host "`n=== TEST C1: Background process (nohup ... & disown) after wsl.exe exits ==="
& wsl.exe -d Ubuntu-24.04 -u tester -- bash -lc 'rm -f ~/bg1.log; nohup python3 -c "import time; [open(\"/home/tester/bg1.log\", \"a\").write(f\"{i}\\n\") or time.sleep(2) for i in range(25)]" </dev/null >/dev/null 2>&1 & disown; sleep 1'
Write-Host "wsl.exe exited for C1"
foreach ($sec in @(0, 3, 10, 20, 30)) {
    if ($sec -gt 0) { Start-Sleep -Seconds ($sec - $prev) }
    $prev = $sec
    Show-WslProcs "C1-t=${sec}s"
}
$bg1Lines = & wsl.exe -d Ubuntu-24.04 -u tester -- bash -lc 'wc -l ~/bg1.log 2>/dev/null; ps -ef | grep python3 | grep -v grep || true'
Write-Host "C1 bg1.log & ps: $bg1Lines"
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== TEST C2: Detached setsid process after wsl.exe exits ==="
& wsl.exe -d Ubuntu-24.04 -u tester -- bash -lc 'rm -f ~/bg2.log; setsid -f python3 -c "import time; [open(\"/home/tester/bg2.log\", \"a\").write(f\"{i}\\n\") or time.sleep(2) for i in range(25)]" </dev/null >/dev/null 2>&1; sleep 1'
Write-Host "wsl.exe exited for C2"
$prev = 0
foreach ($sec in @(0, 3, 10, 20, 30)) {
    if ($sec -gt 0) { Start-Sleep -Seconds ($sec - $prev) }
    $prev = $sec
    Show-WslProcs "C2-t=${sec}s"
}
$bg2Lines = & wsl.exe -d Ubuntu-24.04 -u tester -- bash -lc 'wc -l ~/bg2.log 2>/dev/null; ps -ef | grep python3 | grep -v grep || true'
Write-Host "C2 bg2.log & ps: $bg2Lines"
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== TEST D: Two wsl.exe sessions, closing one then the second ==="
$pD1 = Start-PipedWsl @("-d", "Ubuntu-24.04", "-u", "tester", "--exec", "sh", "-c", "echo d1; sleep 6")
$pD2 = Start-PipedWsl @("-d", "Ubuntu-24.04", "-u", "tester", "--exec", "sh", "-c", "echo d2; sleep 14")
[void]$pD1.StandardOutput.ReadLine()
[void]$pD2.StandardOutput.ReadLine()
Show-WslProcs "D-both-open"
$pD1.WaitForExit()
Start-Sleep -Milliseconds 500
Show-WslProcs "D-after-first-exits"
$pD2.WaitForExit()
Start-Sleep -Milliseconds 500
Show-WslProcs "D-after-second-exits"
$tD = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT D: stopped_in=${tD}s"

Write-Host "`n=== TEST E: ReadDirectoryChangesW (FileSystemWatcher) on \\wsl$ proj + .git ==="
& wsl.exe -d Ubuntu-24.04 -u tester -- true
$watchPaths = @(
    @("\\wsl$\Ubuntu-24.04\home\tester\proj", $false),
    @("\\wsl$\Ubuntu-24.04\home\tester\proj\src", $false),
    @("\\wsl$\Ubuntu-24.04\home\tester\proj\.git", $false),
    @("\\wsl$\Ubuntu-24.04\home\tester\proj\.git\logs", $false),
    @("\\wsl$\Ubuntu-24.04\home\tester\proj\.git\refs\heads", $true)
)
$watchers = @()
$script:watcherErrors = @()
foreach ($wp in $watchPaths) {
    $fsw = [System.IO.FileSystemWatcher]::new($wp[0])
    $fsw.IncludeSubdirectories = $wp[1]
    $fsw.NotifyFilter = [System.IO.NotifyFilters]::FileName -bor [System.IO.NotifyFilters]::DirectoryName -bor [System.IO.NotifyFilters]::LastWrite
    Register-ObjectEvent -InputObject $fsw -EventName Error -Action {
        Write-Host "FSW ERROR on $($Sender.Path): $($EventArgs.GetException())"
    } | Out-Null
    $fsw.EnableRaisingEvents = $true
    $watchers += $fsw
    Write-Host "watching $($wp[0]) recursive=$($wp[1])"
}
Show-WslProcs "E-watching-start"
$tE = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT E (with watchers active): stopped_in=${tE}s"
Show-WslProcs "E-watching-after-40s"
foreach ($fsw in $watchers) {
    $fsw.EnableRaisingEvents = $false
    $fsw.Dispose()
}
Start-Sleep -Seconds 1
Show-WslProcs "E-after-dispose"
$tE2 = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT E2 (after disposing watchers): stopped_in=${tE2}s"

Write-Host "`n=== TEST F: Test-Path and git.exe on \\wsl$ ==="
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2
Show-WslProcs "F-before-test-path"
$exists = Test-Path "\\wsl$\Ubuntu-24.04\home\tester\proj\.git"
Write-Host "Test-Path \\wsl$\...\.git = $exists"
Show-WslProcs "F-after-test-path"
$tF1 = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT F1 (after Test-Path woke it): stopped_in=${tF1}s"

$head = & git.exe -C "\\wsl$\Ubuntu-24.04\home\tester\proj" rev-parse HEAD 2>&1
Write-Host "git.exe rev-parse HEAD = $head"
Show-WslProcs "F-after-git"
$tF2 = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "RESULT F2 (after git.exe): stopped_in=${tF2}s"
