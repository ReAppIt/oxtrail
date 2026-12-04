// Reads the flags tests/e2e/flags.ts makes, as DISTINCT_ID, from OXTRAIL_HOST with OXTRAIL_TOKEN, and reports them.
import Foundation
import ShopFeatures

let environment = ProcessInfo.processInfo.environment
guard let host = environment["OXTRAIL_HOST"], let token = environment["OXTRAIL_TOKEN"],
      let user = environment["DISTINCT_ID"]
else {
    FileHandle.standardError.write(Data("Set OXTRAIL_HOST, OXTRAIL_TOKEN and DISTINCT_ID.\n".utf8))
    exit(1)
}

Shop.start(host: host, token: token, run: "flags", debug: environment["POSTHOG_DEBUG"] == "1")
let loaded = DispatchSemaphore(value: 0)
Shop.loadFlags(userId: user) { loaded.signal() }
let deadline = Date(timeIntervalSinceNow: 60)
// The main run loop keeps turning while posthog-ios loads, as in an app.
while loaded.wait(timeout: .now()) == .timedOut {
    if Date() > deadline {
        FileHandle.standardError.write(Data("posthog-ios loaded no flags within 60 s\n".utf8))
        exit(1)
    }
    RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.1))
}
Shop.reportFlags()

// posthog-ios says nothing when its queue is sent: the e2e proxy at OXTRAIL_DELIVERED says what Oxtrail accepted.
guard let delivered = environment["OXTRAIL_DELIVERED"].flatMap(URL.init(string:)) else {
    for _ in 0 ..< 5 {
        Shop.flush()
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 1))
    }
    print("read as \(user), delivery unconfirmed")
    exit(0)
}
let sent = Date(timeIntervalSinceNow: 120)
while true {
    Shop.flush()
    let report = (try? String(contentsOf: delivered, encoding: .utf8)) ?? "no answer from \(delivered)"
    if report == "delivered" { break }
    if Date() > sent {
        FileHandle.standardError.write(Data("posthog-ios hasn't delivered flags_read within 2 minutes: \(report)\n".utf8))
        exit(1)
    }
    RunLoop.main.run(until: Date(timeIntervalSinceNow: 1))
}
print("read as \(user)")
