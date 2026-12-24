// keys type TEXT | keys key CODE [cmd|optcmd] | keys deny (a system permission dialog)
import CoreGraphics
import Foundation

func press(_ code: CGKeyCode, _ text: String? = nil, _ flags: CGEventFlags = []) {
    for down in [true, false] {
        let e = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down)!
        e.flags = flags
        if let text { let u = Array(text.utf16); e.keyboardSetUnicodeString(stringLength: u.count, unicodeString: u) }
        e.post(tap: .cghidEventTap)
        usleep(15000)
    }
}
func deny() {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
    for w in list where w[kCGWindowOwnerName as String] as? String == "UserNotificationCenter" {
        guard let b = w[kCGWindowBounds as String] as? [String: Double], let x = b["X"], let y = b["Y"], let h = b["Height"] else { continue }
        let at = CGPoint(x: x + 71, y: y + h - 30)
        print("denying a permission dialog at \(at)")
        for kind in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
            CGEvent(mouseEventSource: nil, mouseType: kind, mouseCursorPosition: at, mouseButton: .left)!.post(tap: .cghidEventTap)
            usleep(100000)
        }
        sleep(1)
    }
}
let a = CommandLine.arguments
switch a[1] {
case "type": for c in a[2] { press(0, String(c)) }
case "deny": deny()
default: press(CGKeyCode(a[2])!, nil, a.count < 4 ? [] : a[3] == "cmd" ? .maskCommand : [.maskCommand, .maskAlternate])
}
