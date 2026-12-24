// keys type TEXT | keys key CODE [cmd]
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
let a = CommandLine.arguments
if a[1] == "type" { for c in a[2] { press(0, String(c)) } } else { press(CGKeyCode(a[2])!, nil, a.count > 3 ? .maskCommand : []) }
