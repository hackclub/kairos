$D = 'Ubuntu-24.04'
@'
id -u tester >/dev/null 2>&1 || useradd -m -s /bin/bash tester
su - tester -c 'mkdir -p ~/proj && cd ~/proj && git init -q && git config user.email t@example.com && git config user.name T && echo a > a.txt && git add . && git commit -q -m init && git log --oneline'
'@ | & wsl.exe -d $D -u root -- bash -c "tr -d '\r' | bash"
$env:GIT_CONFIG_NOSYSTEM = '1'
foreach ($share in "\\wsl$\$D\home\tester\proj", "\\wsl.localhost\$D\home\tester\proj") {
    Push-Location -LiteralPath "FileSystem::$share"
    $i = [System.Diagnostics.ProcessStartInfo]::new('git.exe', '--no-pager --no-optional-locks -c core.fsmonitor=false rev-parse HEAD')
    $i.WorkingDirectory = $share; $i.UseShellExecute = $false; $i.RedirectStandardOutput = $true; $i.RedirectStandardError = $true
    $p = [System.Diagnostics.Process]::Start($i); $o = $p.StandardOutput.ReadToEnd(); $e = $p.StandardError.ReadToEnd(); $p.WaitForExit()
    Write-Host "RESULT plain git in ${share}: exit=$($p.ExitCode) out=$($o.Trim()) err=$(($e -split "`n")[0])"
    $i.Arguments = '--no-pager -c safe.directory=* rev-parse HEAD'
    $p = [System.Diagnostics.Process]::Start($i); $o = $p.StandardOutput.ReadToEnd(); $e = $p.StandardError.ReadToEnd(); $p.WaitForExit()
    Write-Host "RESULT with safe.directory in ${share}: exit=$($p.ExitCode) out=$($o.Trim()) err=$(($e -split "`n")[0])"
    Pop-Location
}
Write-Host "RESULT global git config: $((git config --global --list 2>$null | Select-String safe) -join '; ') system: $((git config --system --list 2>$null | Select-String safe) -join '; ')"
$l = Get-ChildItem $env:RUNNER_TEMP, $env:RUNNER_TOOL_CACHE, 'C:\hostedtoolcache', "$env:LOCALAPPDATA\Microsoft\WindowsApps" -Recurse -Filter 'ubuntu*.exe' -ErrorAction SilentlyContinue | Select-Object -First 3
Write-Host "RESULT launchers: $(($l | ForEach-Object FullName) -join '; ')"
if ($l) {
    & wsl.exe --terminate $D; Start-Sleep 3
    $q = Start-Process $l[0].FullName -PassThru
    Start-Sleep 10
    Get-CimInstance Win32_Process -Filter "name like 'ubuntu%' or name='wsl.exe' or name='wslhost.exe'" | ForEach-Object { Write-Host "RESULT launched: $($_.ProcessId) <- $($_.ParentProcessId) $($_.Name) $($_.CommandLine)" }
}
exit 0
