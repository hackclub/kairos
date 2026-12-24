# ConEmu's tabs as the kairosd in dist/old and the one in dist/new see them. Usage: win.ps1 conemu|conemu32|cmder
param([string]$which)
$T = $env:RUNNER_TEMP
$shots = "$T\shots"
New-Item -ItemType Directory -Force $shots | Out-Null
foreach ($p in 'a', 'b', 'c') { New-Item -ItemType Directory -Force "$T\e2e\proj-$p\.git" | Out-Null }
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -TypeDefinition @'
using System; using System.Collections.Generic; using System.Runtime.InteropServices; using System.Text;
public static class W {
  delegate bool Enum(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr p, Enum e, IntPtr l);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] static extern IntPtr GetWindowLongPtrW(IntPtr h, int i);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  static string Class(IntPtr h) { var s = new StringBuilder(256); GetClassNameW(h, s, 256); return s.ToString(); }
  static uint Pid(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  public static uint Front() { return Pid(GetForegroundWindow()); }
  public static string Dump() {
    var f = GetForegroundWindow(); var t = new StringBuilder(256); GetWindowTextW(f, t, 256);
    var o = new StringBuilder("front " + f + " " + Class(f) + " pid " + Pid(f) + " '" + t + "'\n");
    EnumChildWindows(f, (h, l) => {
      var c = Class(h);
      o.Append("  child " + h + " " + c + " visible " + IsWindowVisible(h));
      if (c == "VirtualConsoleClass") { var r = GetWindowLongPtrW(h, 0); o.Append(" -> console " + r + " " + Class(r) + " pid " + Pid(r)); }
      o.Append("\n"); return true; }, IntPtr.Zero);
    return o.ToString();
  }
}
'@
function Keys([string]$s) { [System.Windows.Forms.SendKeys]::SendWait($s) }
function Line([string]$s) { Keys ($s -replace '([+^%~(){}\[\]])', '{$1}'); Start-Sleep -Milliseconds 500; Keys '{ENTER}' }
# Focus outside a coding session is in the local log.
function Focus([string]$k) {
  Get-Content "$T\$k\events-*.jsonl", "$T\$k\local-*.jsonl" -ErrorAction SilentlyContinue | ForEach-Object { $_ | ConvertFrom-Json } | Where-Object kind -eq focus | Sort-Object ts
}
function Last([string]$k) {
  $l = Focus $k | Select-Object -Last 1
  if ($l) { "$($l.class) $(if ($l.project) { $l.project } else { '-' })" } else { 'nothing' }
}
$script:n = 0; $script:failed = 0; $script:results = @()
function Check([string]$label, [string]$want) {
  Start-Sleep 9
  $old = Last old; $new = Last new
  $r = 'CHECK {0,-40} want {1,-24} old {2,-24} new {3}' -f $label, $want, $old, $new
  Write-Host $r; $script:results += $r
  if ($new -ne $want) { $script:failed = 1 }
  $script:n++
  try {
    $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $i = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    [System.Drawing.Graphics]::FromImage($i).CopyFromScreen(0, 0, 0, 0, $i.Size)
    $i.Save("$shots\{0:d2}.png" -f $script:n)
  } catch { Write-Host "no picture: $_" }
}
function Tree([string]$label) {
  Write-Host "--- $label"
  $all = Get-CimInstance Win32_Process
  function Walk($id, $depth) {
    foreach ($p in $all | Where-Object ParentProcessId -eq $id) {
      $c = "$($p.CommandLine)"; Write-Host ('  ' * $depth + "$($p.ProcessId) $($p.Name)  " + $c.Substring(0, [Math]::Min(150, $c.Length)))
      Walk $p.ProcessId ($depth + 1)
    }
  }
  foreach ($r in $all | Where-Object Name -in 'ConEmu64.exe', 'ConEmu.exe') { Write-Host "$($r.ProcessId) $($r.Name)  $($r.CommandLine)"; Walk $r.ProcessId 1 }
  Write-Host ([W]::Dump())
}

New-Item -ItemType Directory -Force "$T\app" | Out-Null
if ($which -like 'conemu*') {
  curl.exe -fsSL -o "$T\app.7z" https://github.com/ConEmu/ConEmu/releases/download/v23.07.24/ConEmuPack.230724.7z
} else {
  curl.exe -fsSL -o "$T\app.7z" https://github.com/cmderdev/cmder/releases/download/v1.3.26/cmder_mini.zip
}
7z x "-o$T\app" "$T\app.7z" | Out-Null

foreach ($k in 'old', 'new') { $env:KAIROS_DIR = "$T\$k"; Start-Process "dist\$k\kairosd.exe" -WindowStyle Hidden }
Remove-Item Env:KAIROS_DIR
Start-Sleep 3
if ($which -like 'conemu*') {
  $exe = if ($which -eq 'conemu32') { 'ConEmu' } else { 'ConEmu64' }
  Start-Process "$T\app\$exe.exe" -ArgumentList '-basic', '-dir', "$T\e2e\proj-a", '-run', 'cmd', '/k'
} else {
  Start-Process "$T\app\Cmder.exe" -ArgumentList '/start', "$T\e2e\proj-a"
}
Start-Sleep 25
$gui = Get-Process ConEmu64, ConEmu -ErrorAction SilentlyContinue | Select-Object -First 1
[W]::SetForegroundWindow($gui.MainWindowHandle) | Out-Null
Tree 'started'
Check 'tab 1, a shell' 'terminal proj-a'
Line "cmd /k -new_console:d:$T\e2e\proj-b"
Start-Sleep 5
Check 'tab 2, a shell' 'terminal proj-b'
Tree 'two tabs'
Line 'opencode'
Start-Sleep 12
Check 'tab 2, opencode' 'agent_terminal proj-b'
Tree 'opencode in tab 2'
Keys '^{TAB}'
Start-Sleep 2
Check 'tab 1, a shell, opencode in tab 2' 'terminal proj-a'
Tree 'back in tab 1'
Keys '^{TAB}'
Start-Sleep 2
Check 'tab 2 again' 'agent_terminal proj-b'
Start-Process notepad -WorkingDirectory $T
Start-Sleep 3
Check 'another app' 'other -'
foreach ($k in 'old', 'new') {
  Write-Host "--- focus events, $k"
  Focus $k | ForEach-Object { Write-Host "$($_.ts) $($_.class) $($_.project)" }
}
$script:results | ForEach-Object { Write-Host $_ }
Get-Process kairosd, ConEmu64, ConEmu -ErrorAction SilentlyContinue | Stop-Process -Force
exit $script:failed
