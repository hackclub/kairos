# Installs, opens, updates, puts back and removes Kairos on a Windows device that has none (a CI runner). In Git Bash
# `tests/app-update/build.sh OUT`, then `tests/app-update/windows.ps1 OUT`. Pictures go to OUT\shots.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$Out = (Resolve-Path $Out).Path
$repo = (Resolve-Path "$PSScriptRoot\..\..").Path
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Kairos'
$data = Join-Path $env:LOCALAPPDATA 'Kairos'
$link = Join-Path ([Environment]::GetFolderPath('Programs')) 'Kairos.lnk'
if (Test-Path "$dir\kairosd.exe") { throw 'Kairos is installed here' }
$script:bad = 0
$env:KAIROS_SERVER = 'http://127.0.0.1:8099'
# Over ssh the install opens no browser, which it would wait 10 minutes for.
$env:SSH_CONNECTION = 'ci'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
New-Item -ItemType Directory -Force "$Out\shots" | Out-Null
function Shot([string]$name) {
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $i = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  [System.Drawing.Graphics]::FromImage($i).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $i.Save("$Out\shots\$name.png")
}
function Is($what, $got, $want) {
  if ("$got" -ceq "$want") { Write-Host "ok   $what" } else { Write-Host "FAIL ${what}: got '$got', want '$want'"; $script:bad = 1 }
}
function Latest($v) {
  New-Item -ItemType Directory -Force "$Out\site\download\latest" | Out-Null
  Copy-Item "$Out\site\download\$v\manifest.json", "$Out\site\download\$v\manifest.json.sig" "$Out\site\download\latest\" -Force
}
# The windows app has no console, so its answer has to go through a pipe.
function Version($name) {
  try { if (Test-Path "$dir\$name.exe") { ((& "$dir\$name.exe" --version 2>$null | Out-String).Trim() -split ' ')[1] } } catch { '' }
}
function All { "$(Version kairosd)/$(Version kairos-app)" }
function WaitFor($seconds, $want, [scriptblock]$say) {
  $until = (Get-Date).AddSeconds($seconds)
  while ((& $say) -cne $want -and (Get-Date) -lt $until) { Start-Sleep -Milliseconds 500 }
}
function Windows { @(Get-Process kairos-app -ErrorAction SilentlyContinue) }
function Target { if (Test-Path $link) { (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath } else { '' } }
function Install { Get-Content "$repo\packaging\install.ps1" -Raw | Invoke-Expression }

$web = Start-Process python -ArgumentList '-m', 'http.server', '8099', '--bind', '127.0.0.1', '--directory', "`"$Out\site`"" -PassThru -WindowStyle Hidden
try {
  for ($i = 0; $i -lt 100; $i++) { try { Invoke-WebRequest -UseBasicParsing -TimeoutSec 2 $env:KAIROS_SERVER | Out-Null; break } catch { Start-Sleep -Milliseconds 200 } }

  Latest 0.1.66; Install; Is 'install of a two-file release' (All) '0.1.66/'
  Is 'nothing in the Start menu yet' (Target) ''
  Latest 0.1.67; WaitFor 90 '0.1.67/0.1.67' { All }; Is 'the update brings the app' (All) '0.1.67/0.1.67'
  WaitFor 10 "$dir\kairos-app.exe" { Target }; Is 'it is in the Start menu' (Target) "$dir\kairos-app.exe"
  Start-Process $link; Start-Sleep 5; Is 'which opens it' (Windows).Count 1; Shot 'window'
  Is 'it has an icon' ([bool][System.Drawing.Icon]::ExtractAssociatedIcon("$dir\kairos-app.exe")) 'True'

  $old = (Windows)[0].Id
  Latest 0.1.68; WaitFor 90 '0.1.68/0.1.68' { All }; Is 'update with the window open' (All) '0.1.68/0.1.68'
  Start-Sleep 10; Is 'the window stays' (Windows).Id $old; Shot 'window-after-update'
  Start-Process $link; Start-Sleep 5
  Is 'opening Kairos closes it and opens the new one' "$((Windows).Count) $((Windows).Path) $((Windows).Id -ne $old)" "1 $dir\kairos-app.exe True"; Shot 'window-new'
  $open = (Windows)[0].Id
  Start-Process $link; Start-Sleep 3; Is 'once more leaves that one' (Windows).Id $open

  Latest 0.1.69; WaitFor 90 '0.1.69/0.1.69' { All }; Is 'a broken update goes in, with the window open again' (All) '0.1.69/0.1.69'
  WaitFor 180 '0.1.68/0.1.68' { All }; Is 'and all three come back' (All) '0.1.68/0.1.68'
  Is 'the window is still open' (Windows).Id $open
  Is 'the broken one is skipped' (Get-Content "$data\update-skip" -Raw).Trim() '0.1.69'
  Stop-Process -Id $open

  Latest 0.1.68; Start-Sleep 1; Remove-Item "$dir\kairos-app.exe"
  Get-Process kairosd | Stop-Process -Force; Start-Sleep 1; & "$dir\kairos.exe" start; Start-Sleep 20; Is 'a deleted app stays deleted' (All) '0.1.68/'
  & "$dir\kairos.exe" update; Is 'until kairos update' (All) '0.1.68/0.1.68'
  & "$dir\kairos.exe" doctor | Select-String '^kairos'
  Get-Content "$data\kairosd.log" | Where-Object { $_ -notmatch 'wakatime-cli' } | Select-Object -Last 60 | Set-Content "$Out\kairosd.log"

  # The kairosd before an update watches the new one for up to 100 seconds, and its file can't go while it does.
  for ($i = 0; $i -lt 110 -and (Get-Process 'kairosd.old*' -ErrorAction SilentlyContinue); $i++) { Start-Sleep 1 }
  Start-Process $link; Start-Sleep 3
  & "$dir\kairos.exe" uninstall; Start-Sleep 14
  Is 'uninstall closes the window' (Windows).Count 0
  Is 'and removes everything' "$(Test-Path $dir)/$(Test-Path $link)" 'False/False'

  Install; Is 'install of a three-file release' "$(All) $(Target)" "0.1.68/0.1.68 $dir\kairos-app.exe"
  $size = (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Kairos').EstimatedSize
  Is 'its size counts all three' $size ([math]::Floor((Get-ChildItem "$dir\kairos.exe", "$dir\kairosd.exe", "$dir\kairos-app.exe" | Measure-Object Length -Sum).Sum / 1KB))
  & "$dir\kairos.exe" uninstall; Start-Sleep 14; Is 'and out again' (Test-Path $dir) 'False'
} finally {
  Stop-Process -Id $web.Id -Force
  if ($script:bad -and (Test-Path "$Out\kairosd.log")) { Get-Content "$Out\kairosd.log" }
}
exit $script:bad
