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
    Write-Host "[$Label] running=$((Get-RunningDistros) -join ',') wsl/wslhost=$($procs.Count)"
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

function Read-Prompts([string]$Dir) {
    $out = @()
    foreach ($f in (Get-ChildItem -Path $Dir -Filter "events-*.jsonl" -ErrorAction SilentlyContinue)) {
        foreach ($line in (Get-Content -Path $f.FullName -ErrorAction SilentlyContinue)) {
            if (-not $line.Trim()) { continue }
            $ev = $line | ConvertFrom-Json
            if ($ev.kind -eq "prompt") {
                $out += [pscustomobject]@{
                    ts      = $ev.ts
                    harness = $ev.harness
                    project = $ev.project
                    session = $ev.session
                    chars   = $ev.chars
                }
            }
        }
    }
    return $out
}

Write-Host "=== SETUP ==="
Invoke-WslBash "root" @'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
su - tester -c '
rm -rf ~/.codex/sessions ~/proj ~/bg_real.log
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

Write-Host "`n=== CHECK 1: Real sleeping background process after wsl.exe exits ==="
Invoke-WslBash "tester" @'
rm -f ~/bg_real.log
nohup sh -c 'for i in $(seq 1 25); do echo "$i $(date +%s)" >> ~/bg_real.log; sleep 2; done' </dev/null >/dev/null 2>&1 &
sleep 1
'@
Write-Host "wsl.exe exited; checking every 5s for 30s..."
for ($s = 0; $s -le 30; $s += 5) {
    if ($s -gt 0) { Start-Sleep -Seconds 5 }
    Show-WslHosts "bg-t=${s}s"
}
$bgOut = Invoke-WslBash "tester" 'wc -l ~/bg_real.log 2>/dev/null; cat ~/bg_real.log 2>/dev/null'
Write-Host "bg_real.log after waking distro:`n$($bgOut -join "`n")"
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== CHECK 2: Baseline idle stop (no kairosd) ==="
& wsl.exe -d Ubuntu-24.04 -u tester -- true
$tBase = Wait-DistroStop "Ubuntu-24.04" 40
Write-Host "BASELINE stopped_in=${tBase}s"
if ($tBase -lt 0) { throw "Baseline did not stop" }

Write-Host "`n=== CHECK 3: Served 0.1.64 keeps Ubuntu-24.04 awake after terminal closes ==="
$dir64 = Join-Path $env:RUNNER_TEMP "kd-064"
New-Item -ItemType Directory -Force $dir64 | Out-Null
$env:KAIROS_DIR = $dir64
$env:KAIROS_SLOW_MS = ""
$p64Session = Start-Process -FilePath "wsl.exe" -ArgumentList @("-d", "Ubuntu-24.04", "-u", "tester", "--", "bash", "-lc", "sleep 8") -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 2
$kd64 = Start-Process -FilePath (Resolve-Path "dist64/windows-x86_64/kairosd.exe").Path -WorkingDirectory $env:RUNNER_TEMP -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 3
Invoke-WslBash "tester" @'
ts=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
f=~/.codex/sessions/2026/12/24/rollout-2026-12-24T17-00-00-sess064.jsonl
printf '{"timestamp":"%s","type":"session_meta","payload":{"id":"sess-064","cwd":"/home/tester/proj","source":"cli","thread_source":"user","cli_version":"0.167.0"}}\n' "$ts" > "$f"
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"0123456789"}}\n' "$ts" >> "$f"
'@
$p64Session.WaitForExit()
Write-Host "0.1.64 terminal closed; waiting up to 45s..."
$t64 = Wait-DistroStop "Ubuntu-24.04" 45
Write-Host "RESULT 0.1.64: stopped_in=${t64}s (-1 means stayed awake past 45s)"
$p64 = Read-Prompts $dir64
Write-Host "0.1.64 prompts recorded: $($p64.Count)"
Stop-Process -Id $kd64.Id -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 1
if ($t64 -ne -1) { throw "Expected 0.1.64 to keep Ubuntu-24.04 awake past 45s, but stopped in ${t64}s" }

& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2
& wsl.exe -d Ubuntu-24.04 -u tester -- rm -f /home/tester/.codex/sessions/2026/12/24/rollout-2026-12-24T17-00-00-sess064.jsonl
& wsl.exe --terminate Ubuntu-24.04
Start-Sleep -Seconds 2

Write-Host "`n=== CHECK 4: fix/wsl-awake does not wake stopped distro, records last-second prompt, stops near baseline, and records post-restart prompt ==="
$dirFix = Join-Path $env:RUNNER_TEMP "kd-fix"
New-Item -ItemType Directory -Force $dirFix | Out-Null
$env:KAIROS_DIR = $dirFix
$env:KAIROS_SLOW_MS = "0"
$kdFix = Start-Process -FilePath (Resolve-Path "dist/kairosd.exe").Path -WorkingDirectory $env:RUNNER_TEMP -PassThru -WindowStyle Hidden

Start-Sleep -Seconds 10
$rWhileStopped = Get-RunningDistros
Write-Host "After 10s with kairosd running and no WSL open: running=$($rWhileStopped -join ',')"
if ($rWhileStopped -contains "Ubuntu-24.04") {
    Stop-Process -Id $kdFix.Id -Force -ErrorAction SilentlyContinue
    throw "fix/wsl-awake woke up stopped Ubuntu-24.04!"
}

Write-Host "--- Phase 1: open WSL, write prompt 1, wait 6s, write last-second prompts right before closing ---"
Invoke-WslBash "tester" @'
f=~/.codex/sessions/2026/12/24/rollout-2026-12-24T17-10-00-p1.jsonl
ts1=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
printf '{"timestamp":"%s","type":"session_meta","payload":{"id":"sess-p1","cwd":"/home/tester/proj","source":"cli","thread_source":"user","cli_version":"0.167.0"}}\n' "$ts1" > "$f"
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"11111111111"}}\n' "$ts1" >> "$f"
sleep 6
ts2=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"2222222222222222222222"}}\n' "$ts2" >> "$f"
f2=~/.codex/sessions/2026/12/24/rollout-2026-12-24T17-10-06-lastsec.jsonl
printf '{"timestamp":"%s","type":"session_meta","payload":{"id":"sess-lastsec","cwd":"/home/tester/proj","source":"cli","thread_source":"user","cli_version":"0.167.0"}}\n' "$ts2" > "$f2"
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"333333333333333333333333333333333"}}\n' "$ts2" >> "$f2"
'@
Write-Host "Phase 1 terminal closed at $(Get-Date -Format 'HH:mm:ss.fff'); measuring stop time..."
$tFix1 = Wait-DistroStop "Ubuntu-24.04" 45
Write-Host "RESULT fix/wsl-awake Phase 1: stopped_in=${tFix1}s (baseline=${tBase}s) at $(Get-Date -Format 'HH:mm:ss.fff')"
Start-Sleep -Seconds 10
$rStayStopped = Get-RunningDistros
Write-Host "10s after stopping: running=$($rStayStopped -join ',')"

$prompts1 = Read-Prompts $dirFix
Write-Host "Prompts after Phase 1 ($($prompts1.Count)):"
$prompts1 | Format-Table -AutoSize | Out-String | Write-Host

Write-Host "--- Phase 2: restart WSL, write prompt immediately on start, then close ---"
Invoke-WslBash "tester" @'
f=~/.codex/sessions/2026/12/24/rollout-2026-12-24T17-10-00-p1.jsonl
ts3=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"44444444444444444444444444444444444444444444"}}\n' "$ts3" >> "$f"
f3=~/.codex/sessions/2026/12/24/rollout-2026-12-24T17-11-00-restart.jsonl
printf '{"timestamp":"%s","type":"session_meta","payload":{"id":"sess-restart","cwd":"/home/tester/proj","source":"cli","thread_source":"user","cli_version":"0.167.0"}}\n' "$ts3" > "$f3"
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"user_message","message":"5555555555555555555555555555555555555555555555555555555"}}\n' "$ts3" >> "$f3"
sleep 5
'@
Write-Host "Phase 2 terminal closed at $(Get-Date -Format 'HH:mm:ss.fff'); measuring stop time..."
$tFix2 = Wait-DistroStop "Ubuntu-24.04" 45
Write-Host "RESULT fix/wsl-awake Phase 2: stopped_in=${tFix2}s (baseline=${tBase}s) at $(Get-Date -Format 'HH:mm:ss.fff')"

$prompts2 = Read-Prompts $dirFix
Write-Host "Prompts after Phase 2 ($($prompts2.Count)):"
$prompts2 | Format-Table -AutoSize | Out-String | Write-Host

Stop-Process -Id $kdFix.Id -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 1

Write-Host "=== kairosd wsl_poll / source_refresh log ==="
Get-Content (Join-Path $dirFix "kairosd.log") -ErrorAction SilentlyContinue |
    Where-Object { $_ -match "wsl_poll|source_refresh|source_pass wsl|git " } |
    Select-Object -Last 60 |
    ForEach-Object { Write-Host $_ }

$ok = $true
if ($tFix1 -lt 0 -or $tFix1 -gt ($tBase + 20)) { Write-Host "FAIL: Phase 1 stop time ${tFix1}s too slow (baseline ${tBase}s)"; $ok = $false }
if ($rStayStopped -contains "Ubuntu-24.04") { Write-Host "FAIL: distro woke back up while idle"; $ok = $false }
if ($tFix2 -lt 0 -or $tFix2 -gt ($tBase + 20)) { Write-Host "FAIL: Phase 2 stop time ${tFix2}s too slow (baseline ${tBase}s)"; $ok = $false }

$gotChars = @($prompts2 | ForEach-Object { [int]$_.chars } | Sort-Object)
Write-Host "All recorded prompt char lengths: $($gotChars -join ',')"
foreach ($expected in @(11, 22, 33, 44, 55)) {
    $cnt = @($prompts2 | Where-Object { [int]$_.chars -eq $expected }).Count
    if ($cnt -ne 1) {
        Write-Host "FAIL: expected exactly 1 prompt with chars=$expected, got $cnt"
        $ok = $false
    }
}
if (-not $ok) { exit 1 }
Write-Host "ALL CHECKS PASSED"
