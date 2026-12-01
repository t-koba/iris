// Observe only WindowServer metadata for the installed process (no screenshots,
// window titles, Accessibility permissions, or interaction with other apps).
import CoreGraphics
import Darwin
import Foundation

guard CommandLine.arguments.count == 2, let pid = Int(CommandLine.arguments[1]), pid > 0 else {
    exit(64)
}
guard let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                             kCGNullWindowID) as? [[String: Any]] else {
    exit(2)
}
let visible = windows.contains { window in
    window[kCGWindowOwnerPID as String] as? Int == pid &&
        window[kCGWindowLayer as String] as? Int == 0
}
exit(visible ? 0 : 1)
