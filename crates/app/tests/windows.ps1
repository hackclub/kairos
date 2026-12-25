# Opens the window and the panel, then clicks the real tray icon, taking a picture after each.
$ErrorActionPreference = 'Stop'
$env:KAIROS_DIR = "$env:RUNNER_TEMP\demo"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing, UIAutomationClient, UIAutomationTypes
Add-Type -Namespace W -Name Api -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y); [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);'
[W.Api]::SetProcessDPIAware() | Out-Null
function Shot([string]$name) {
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $i = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  [System.Drawing.Graphics]::FromImage($i).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $i.Save("$PWD\shots\$name.png")
}
function Click([int]$x, [int]$y) {
  [W.Api]::SetCursorPos($x, $y) | Out-Null; Start-Sleep -Milliseconds 200
  [W.Api]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); [W.Api]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
}
function Panels { @(Get-Process kairos-app -ErrorAction SilentlyContinue).Count }
function Find([string]$name) {
  $c = New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::ControlTypeProperty), ([System.Windows.Automation.ControlType]::Button)
  [System.Windows.Automation.AutomationElement]::RootElement.FindAll('Children', [System.Windows.Automation.Condition]::TrueCondition) |
    Where-Object { $_.Current.ClassName -in 'Shell_TrayWnd', 'NotifyIconOverflowWindow', 'TopLevelWindowForOverflowXamlIsland' } |
    ForEach-Object { $_.FindAll('Descendants', $c) } | Where-Object { $_.Current.Name -like $name } | Select-Object -First 1
}
function Middle($e) { $r = $e.Current.BoundingRectangle; [int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2) }

$p = Start-Process bin\kairos-app.exe -PassThru; Start-Sleep 5; Shot 'window'
"window: $([math]::Round((Get-Process -Id $p.Id).WorkingSet64 / 1MB)) MB"
Stop-Process -Id $p.Id

$d = Start-Process bin\kairosd.exe -PassThru; Start-Sleep 8; Shot 'tray'
function Icon {
  $icon = Find 'Kairos*'
  if (-not $icon) {
    $more = Find '*hidden icons*'
    if (-not $more) { $more = Find '*chevron*' }
    if ($more) { $x, $y = Middle $more; Click $x $y; Start-Sleep 2; Shot 'overflow'; $icon = Find 'Kairos*' }
  }
  $icon
}
$icon = Icon
if (-not $icon) { Stop-Process -Id $d.Id; throw 'the tray icon was not found' }
$x, $y = Middle $icon
"icon: $($icon.Current.Name) at $x $y"
Click $x $y; Start-Sleep 4; Shot 'panel'
$open = Panels
Click 200 200; Start-Sleep 2; Shot 'closed'
$left = Panels
$x, $y = Middle (Icon)
Click $x $y; Start-Sleep -Milliseconds 60; Click $x $y; Start-Sleep 2; Shot 'double'
$twice = Panels
Click $x $y; Start-Sleep 2; Shot 'again'
$again = Panels
Stop-Process -Id $d.Id
"open after the click: $open, after clicking elsewhere: $left, after a double click: $twice, after the icon again: $again"
if ($open -ne 1 -or $left -ne 0 -or $twice -ne 1 -or $again -ne 0) { throw 'the panel did not open and close' }
