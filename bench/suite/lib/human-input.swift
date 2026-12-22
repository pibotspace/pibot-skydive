// human-input: listen-only event tap that prints one line per second with the count of input
// events from hardware (source pid 0) and from programs (any other pid), so a bench run can tell
// the person's input from an agent's synthetic input. Exits when stdin closes.
import CoreGraphics
import Foundation

var hardware = 0, synthetic = 0
let mask: CGEventMask = [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp, .rightMouseDown, .keyDown, .scrollWheel, .leftMouseDragged]
  .reduce(0) { $0 | (1 << $1.rawValue) }
let tap = CGEvent.tapCreate(tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly, eventsOfInterest: mask,
  callback: { _, _, ev, _ in
    if ev.getIntegerValueField(.eventSourceUnixProcessID) == 0 { hardware += 1 } else { synthetic += 1 }
    return Unmanaged.passUnretained(ev)
  }, userInfo: nil)
guard let tap else { print("error: no event tap (Input Monitoring permission?)"); exit(1) }
let src = CFMachPortCreateRunLoopSource(nil, tap, 0)
CFRunLoopAddSource(CFRunLoopGetCurrent(), src, .commonModes)
CGEvent.tapEnable(tap: tap, enable: true)
setvbuf(stdout, nil, _IOLBF, 0)
Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
  print("\(Int(Date().timeIntervalSince1970 * 1000)) \(hardware) \(synthetic)"); hardware = 0; synthetic = 0
}
FileHandle.standardInput.readabilityHandler = { h in if h.availableData.isEmpty { exit(0) } }
CFRunLoopRun()
