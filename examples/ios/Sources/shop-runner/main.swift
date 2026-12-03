// Taps through the shop as maestro/shop.yaml does, against OXTRAIL_HOST, OXTRAIL_TOKEN and SENTRY_DSN; RUN_ID tags the run.
import Foundation
import ShopFeatures

let environment = ProcessInfo.processInfo.environment
guard let host = environment["OXTRAIL_HOST"], let token = environment["OXTRAIL_TOKEN"] else {
    FileHandle.standardError.write(Data("Set OXTRAIL_HOST to Oxtrail's address and OXTRAIL_TOKEN to a project token.\n".utf8))
    exit(1)
}
let run = environment["RUN_ID"] ?? "manual"
let email = "ios-\(run)@example.com"

Shop.start(host: host, token: token, run: run, sentryDsn: environment["SENTRY_DSN"], debug: environment["POSTHOG_DEBUG"] == "1")
Shop.addToCart()
Shop.viewCart()
Shop.checkOut()
Shop.signIn(email: email)
Shop.linkLoyaltyCard(email: email)
Shop.shopForCompany()
Shop.addToCart()
Shop.signOut()
Shop.addToCart()
// posthog-ios says nothing when its queue is sent: the e2e proxy at OXTRAIL_DELIVERED says what Oxtrail accepted.
guard let delivered = environment["OXTRAIL_DELIVERED"].flatMap(URL.init(string:)) else {
    // Nothing can confirm delivery without the proxy: flush for a few seconds.
    for _ in 0 ..< 5 {
        Shop.flush()
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 1))
    }
    print("sent as \(email), delivery unconfirmed")
    exit(0)
}
let deadline = Date(timeIntervalSinceNow: 120)
while true {
    Shop.flush()
    let report = (try? String(contentsOf: delivered, encoding: .utf8)) ?? "no answer from \(delivered)"
    if report == "delivered" { break }
    if Date() > deadline {
        FileHandle.standardError.write(Data("posthog-ios hasn't delivered the shop within 2 minutes: \(report)\n".utf8))
        exit(1)
    }
    // The main run loop also runs posthog-ios's own flush timer, as in an app.
    RunLoop.main.run(until: Date(timeIntervalSinceNow: 1))
}
print("sent as \(email)")
