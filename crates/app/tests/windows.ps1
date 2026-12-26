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

# Settings
function Is($what, $got, $want) { "${what}: $got"; if ("$got" -ne "$want") { "  expected $want"; $script:bad = $true } }
function Press([string]$name, $wait = 1.5, $times = 1) {
  $named = New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::NameProperty), $name
  $text = New-Object System.Windows.Automation.PropertyCondition ([System.Windows.Automation.AutomationElement]::ControlTypeProperty), ([System.Windows.Automation.ControlType]::Text)
  $c = New-Object System.Windows.Automation.AndCondition $named, (New-Object System.Windows.Automation.NotCondition $text)
  $w = [System.Windows.Automation.AutomationElement]::FromHandle((Get-Process -Id $p.Id).MainWindowHandle)
  $e = $w.FindFirst('Descendants', $c)
  for ($i = 0; $i -lt 20 -and -not $e; $i++) { Start-Sleep -Milliseconds 500; $e = $w.FindFirst('Descendants', $c) }
  if (-not $e) { Shot 'missing'; throw "$name is not on the screen" }
  $x, $y = Middle $e; "clicks $name ($($e.Current.ControlType.ProgrammaticName)) at $x $y"; 1..$times | ForEach-Object { Click $x $y }; Start-Sleep $wait
}
function Folders { (Get-Content "$env:KAIROS_DIR\exclusions.json" | ConvertFrom-Json).roots -join ' ' }
$env:KAIROS_SERVER = 'http://127.0.0.1:8999'
$account = "$env:KAIROS_DIR\account.json"
Set-Content $account '{"server":"http://127.0.0.1:8999","token":"kd_test","username":"ada"}'
$bin = New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Programs\Kairos"; Copy-Item bin\kairos.exe, bin\kairosd.exe $bin
$school = (New-Item -ItemType Directory -Force "$env:RUNNER_TEMP\school").FullName
$site = Start-Process python crates\app\tests\signin.py -PassThru -WindowStyle Hidden
$p = Start-Process bin\kairos-app.exe -PassThru; Start-Sleep 5
Press 'Settings' 2; Shot 'settings'
Press 'Add a folder' 3; Shot 'folder-window'
# Typed, the dialog completes it into another path.
Set-Clipboard $school; [System.Windows.Forms.SendKeys]::SendWait('^v'); Start-Sleep 1; 1..2 | ForEach-Object { [System.Windows.Forms.SendKeys]::SendWait('{ENTER}'); Start-Sleep 2 }; Shot 'folder'
Is 'skips the folder' (Folders) $school
Press "Remove $school"; Is 'takes it back' (Folders) ''
Is 'starts at login' (bin\kairos autostart) 'off'
Press 'Start when I log in' 2; Shot 'switched'; Is 'turns it on' (bin\kairos autostart) 'on'
$off = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
New-Item -Force $off | Out-Null; New-ItemProperty $off Kairos -PropertyType Binary -Value ([byte[]](3,0,0,0,0,0,0,0,0,0,0,0)) -Force | Out-Null
Is 'off in Task Manager' (bin\kairos autostart) 'off'
bin\kairos autostart on | Out-Null; Is 'and on again' (bin\kairos autostart) 'on'
Press 'Settings' 2; Press 'Start when I log in' 2; Is 'and off' (bin\kairos autostart) 'off'
Press 'Copy report' 25; Shot 'copied'; Is 'copies the report' ((Get-Clipboard -Raw) -match '^Kairos doctor') $true
Press 'Sign out' 2; Shot 'signed-out'; Is 'signs out' (Test-Path $account) $false
Press 'Sign in' 12; Shot 'signed-in'; Is 'signs in' ((Get-Content $account -ErrorAction SilentlyContinue | ConvertFrom-Json).username) 'grace'
Stop-Process -Id $p.Id, $site.Id
if ($bad) { throw 'Settings did not work' }

# Frames
function Keys($k, $wait = 1) { [System.Windows.Forms.SendKeys]::SendWait($k); Start-Sleep $wait }
function Kept { python crates\app\tests\kept.py $env:KAIROS_DIR @args }
$env:KAIROS_SERVER = 'http://127.0.0.1:9'; $env:KAIROS_DIR = "$env:RUNNER_TEMP\demo-frames"
python crates\app\tests\demo.py $env:KAIROS_DIR | Out-Null; python crates\app\tests\frames.py $env:KAIROS_DIR
Set-Content "$env:KAIROS_DIR\account.json" '{"server":"http://127.0.0.1:9","token":"kd_test","username":"ada"}'
# In a folder that is no project, or kairosd would take frames of the app itself.
$bin = New-Item -ItemType Directory -Force "$env:RUNNER_TEMP\frames-bin"; Copy-Item bin\* $bin
$d = Start-Process "$bin\kairosd.exe" -PassThru; Start-Sleep 4; $p = Start-Process "$bin\kairos-app.exe" -PassThru; Start-Sleep 5
$pics = 0..4 | ForEach-Object { Kept nth $_ }; $all = [int](Kept pictures)
function Tile($i) { "Pick the picture from $(Kept time $pics[$i])" }
Press 'Frames' 2; Shot 'frames'
Press (Tile 0); Press 'Delete'; Shot 'frames-sure'; Press 'Delete' 2
Is 'deletes the picture' (Kept pictures) ($all - 1); Is 'tells the server' (Kept wrote frame_deleted picture) $pics[0]
Press (Tile 1); $down = [int](Kept row 'ada/portfolio') + 1; Press 'Project'; Keys "{DOWN $down}"; Shot 'frames-projects'; Keys '{ENTER}'; Press 'Put in project' 2; Shot 'frames-moved'
Is 'moves the next one' (Kept wrote frame_project pictures to) "$($pics[1]) ada/portfolio"; Is 'kairosd has it there' (Kept project $pics[1]) 'ada/portfolio'
Press (Tile 3) 2 2; Shot 'frames-double-click'; Press 'Delete picture'; Shot 'frames-viewer-sure'; Press 'Delete' 2
Is 'a double click opens that one' (Kept wrote frame_deleted picture) $pics[3]; Keys '{ESC}'
Press (Tile 2); Press 'View' 2; Shot 'frames-view'; Press 'Next picture'; Press 'Delete picture'; Press 'Delete' 2
Is 'View opens the picked one, and it steps to the next' (Kept wrote frame_deleted picture) $pics[4]; Is 'it is gone' (Kept project $pics[4]) 'gone'
Keys '{ESC}'; Shot 'frames-closed'; Is 'the picked one is still there' (Kept project $pics[2]) 'none'
Press 'Today'; Start-Process "$bin\kairos-app.exe" frames -Wait; Start-Sleep 2; Shot 'tab-after'; Press (Tile 2); Is 'a second start leaves one window' (Panels) 1; Stop-Process -Id $p.Id; Start-Sleep 1
$p = Start-Process "$bin\kairos-app.exe" frames -PassThru; Start-Sleep 5; Shot 'tab-new'; Press (Tile 2)
Stop-Process -Id $p.Id, $d.Id
if ($bad) { throw 'Frames did not work' }
