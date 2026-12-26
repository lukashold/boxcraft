// Optional guest-side helper. Run as the console user in the macOS VM.
// Only window geometry goes to stdout. The VM console already supplies the pixels.
import AppKit
import CoreGraphics
import Darwin

func geometry(of app: NSRunningApplication) -> String? {
    guard !app.isHidden,
          NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier,
          let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                                   kCGNullWindowID) as? [[String: Any]]
    else { return nil }

    let display = CGDisplayBounds(CGMainDisplayID())
    // The list is front to back. Never fall through to a background window.
    for window in windows {
        guard (window[kCGWindowLayer as String] as? NSNumber)?.intValue == 0,
              let bounds = window[kCGWindowBounds as String] as? NSDictionary,
              let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary),
              !rect.isEmpty else { continue }
        guard (window[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value == app.processIdentifier
        else { return nil }
        let visible = rect.integral.intersection(display)
        guard !visible.isNull, !visible.isEmpty else { return nil }
        let fields = [display.width, display.height, visible.minX - display.minX,
                      visible.minY - display.minY, visible.width, visible.height]
        guard fields.allSatisfy({ $0.isFinite && $0 >= 0 && $0 <= 32768 }) else { return nil }
        return "BC1 " + fields.map { String(Int($0)) }.joined(separator: " ")
    }
    return nil
}

func track(_ app: NSRunningApplication) {
    // A disconnected SSH client closes the pipe. Do not leave a polling process behind.
    signal(SIGPIPE, SIG_DFL)
    Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
        if app.isTerminated { exit(0) }
        let record = geometry(of: app) ?? "BC1 hidden"
        if puts(record) < 0 || fflush(stdout) != 0 { exit(0) }
    }
}

guard CommandLine.arguments.count == 2 else { exit(64) }
let identifier = CommandLine.arguments[1]
guard let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: identifier),
      Bundle(url: url)?.bundleIdentifier == identifier else { exit(66) }
let configuration = NSWorkspace.OpenConfiguration()
configuration.activates = true
configuration.createsNewApplicationInstance = false
NSWorkspace.shared.openApplication(at: url, configuration: configuration) { app, error in
    guard let app = app, error == nil else { exit(69) }
    DispatchQueue.main.async { track(app) }
}
RunLoop.main.run()
