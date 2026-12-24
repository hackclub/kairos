$ErrorActionPreference = 'Stop'

function Invoke-WslBash([string]$User, [string]$Script) {
    $lf = ($Script -replace "`r", "") + "`n"
    $lf | & wsl.exe -d Ubuntu-24.04 -u $User -- bash -s
}

function Get-RunningDistros {
    $out = & wsl.exe --list --running --quiet 2>$null
    if (-not $out) { return @() }
    return @($out | ForEach-Object { ($_ -replace "`0", "").Trim() } | Where-Object { $_ -ne "" })
}

function Show-WslHosts([string]$Label) {
    $procs = Get-CimInstance Win32_Process -Filter "Name = 'wslhost.exe' OR Name = 'wsl.exe'" |
        Select-Object ProcessId, ParentProcessId, Name, CommandLine
    Write-Host "[$Label] running=$((Get-RunningDistros) -join ',') procs=$($procs.Count)"
    foreach ($p in $procs) {
        Write-Host "  pid=$($p.ProcessId) ppid=$($p.ParentProcessId) name=$($p.Name) cmd=$($p.CommandLine)"
    }
}

function Wait-DistroStop([string]$Name, [int]$MaxSec = 45) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $MaxSec) {
        if ((Get-RunningDistros) -notcontains $Name) {
            return [math]::Round($sw.Elapsed.TotalSeconds, 1)
        }
        Start-Sleep -Milliseconds 1000
    }
    return -1
}

Write-Host "=== SETUP ==="
Invoke-WslBash "root" @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
su - tester -c '
rm -rf ~/.codex/sessions ~/proj
mkdir -p ~/.codex/sessions/2026/12/24 ~/proj/src
cd ~/proj
git init -q
git config user.email tester@example.com
git config user.name Tester
git remote add origin https://github.com/ada/awake-demo.git 2>/dev/null || true
echo "fn main() {}" > src/main.rs
git add .
git commit -q -m init || true
'
'@
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== TEST 1: FileSystemWatcher on \\?\UNC\wsl.localhost\... vs \\wsl$\... ==="
& wsl.exe -d Ubuntu-24.04 -u tester -- true
$fsw1 = [System.IO.FileSystemWatcher]::new("\\wsl.localhost\Ubuntu-24.04\home\tester\proj")
$fsw1.EnableRaisingEvents = $true
$t1 = Wait-DistroStop "Ubuntu-24.04" 35
Write-Host "RESULT 1 (FSW on \\wsl.localhost\...): stopped_in=${t1}s"
$fsw1.Dispose()
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== TEST 2: fix/wsl-awake kairosd WITHOUT any project watched (no prompts) ==="
$dirNoProj = Join-Path $env:RUNNER_TEMP "kd-noproj"
New-Item -ItemType Directory -Force $dirNoProj | Out-Null
$env:KAIROS_DIR = $dirNoProj
$env:KAIROS_SLOW_MS = "0"
$kd1 = Start-Process -FilePath (Resolve-Path "dist/kairosd.exe").Path -WorkingDirectory $env:RUNNER_TEMP -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 4
& wsl.exe -d Ubuntu-24.04 -u tester -- bash -lc "sleep 5"
Write-Host "Terminal closed at $(Get-Date -Format 'HH:mm:ss.fff')"
$t2 = Wait-DistroStop "Ubuntu-24.04" 45
Write-Host "RESULT 2 (fix/wsl-awake, NO project watched): stopped_in=${t2}s at $(Get-Date -Format 'HH:mm:ss.fff')"
Stop-Process -Id $kd1.Id -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 1
Get-Content (Join-Path $dirNoProj "kairosd.log") -ErrorAction SilentlyContinue |
    Where-Object { $_ -match "wsl|git|watch|source_refresh" } |
    ForEach-Object { Write-Host "  [kd1] $_" }

& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== TEST 3: fix/wsl-awake kairosd WITH a WSL project watched (prompt recorded) ==="
$dirWithProj = Join-Path $env:RUNNER_TEMP "kd-withproj"
New-Item -ItemType Directory -Force $dirWithProj | Out-Null
$env:KAIROS_DIR = $dirWithProj
$env:KAIROS_SLOW_MS = "0"
$kd2 = Start-Process -FilePath (Resolve-Path "dist/kairosd.exe").Path -WorkingDirectory $env:RUNNER_TEMP -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 4
Invoke-WslBash "tester" @'
f=~/.codex/sessions/2026/12/24/rollout-2026-12-24T18-00-00-p1.jsonl
ts=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
printf '{"timestamp":"%s","type":"session_meta","payload":{"id":"sess-p1","cwd":"/home/tester/proj","source":"cli","thread_source":"user","cli_version":"0.167.0"}}\n' "$ts" > "$f"
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"hello from wsl project"}}\n' "$ts" >> "$f"
sleep 6
'@
Write-Host "Terminal closed at $(Get-Date -Format 'HH:mm:ss.fff')"
$t3 = Wait-DistroStop "Ubuntu-24.04" 45
Write-Host "RESULT 3 (fix/wsl-awake, WITH project watched): stopped_in=${t3}s at $(Get-Date -Format 'HH:mm:ss.fff')"
Show-WslHosts "after-45s-with-kd2"
if ($t3 -eq -1) {
    Write-Host "Killing kd2 and checking if Ubuntu stops..."
    Stop-Process -Id $kd2.Id -Force -ErrorAction SilentlyContinue
    $t3b = Wait-DistroStop "Ubuntu-24.04" 40
    Write-Host "RESULT 3b (after killing kd2): stopped_in=${t3b}s"
} else {
    Stop-Process -Id $kd2.Id -Force -ErrorAction SilentlyContinue
}
Start-Sleep -Seconds 1
Write-Host "=== kd2 full kairosd.log (last 80 lines) ==="
Get-Content (Join-Path $dirWithProj "kairosd.log") -ErrorAction SilentlyContinue |
    Select-Object -Last 80 |
    ForEach-Object { Write-Host "  [kd2] $_" }
