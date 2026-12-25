# Writes down every console window that shows up, however briefly.
param([string]$Out)
Add-Type @'
using System; using System.Collections.Generic; using System.IO; using System.Runtime.InteropServices; using System.Text; using System.Threading;
public static class Flashes {
  delegate bool Each(IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(Each f, IntPtr l);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr w);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr w, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr w, StringBuilder s, int n);
  public static void Watch(string path) {
    var seen = new HashSet<IntPtr>();
    var first = true;
    while (true) {
      EnumWindows((w, l) => {
        if (!IsWindowVisible(w) || seen.Contains(w)) return true;
        var c = new StringBuilder(128); GetClassName(w, c, 128);
        var name = c.ToString();
        if (name != "ConsoleWindowClass" && name != "CASCADIA_HOSTING_WINDOW_CLASS") return true;
        seen.Add(w);
        var t = new StringBuilder(256); GetWindowText(w, t, 256);
        File.AppendAllText(path, DateTime.UtcNow.ToString("HH:mm:ss.fff") + " " + name + " " + t + "\n");
        return true;
      }, IntPtr.Zero);
      if (first) File.AppendAllText(path, "watching\n");
      first = false;
      Thread.Sleep(10);
    }
  }
}
'@
[Flashes]::Watch($Out)
