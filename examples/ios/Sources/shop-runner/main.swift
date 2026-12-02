// Runs the shop's features against Oxtrail: OXTRAIL_HOST, OXTRAIL_TOKEN, SENTRY_DSN, and RUN_ID to tell runs apart.
import Foundation
import ShopFeatures

let environment = ProcessInfo.processInfo.environment
guard let host = environment["OXTRAIL_HOST"], let token = environment["OXTRAIL_TOKEN"] else {
    FileHandle.standardError.write(Data("Set OXTRAIL_HOST to Oxtrail's address and OXTRAIL_TOKEN to a project token.\n".utf8))
    exit(1)
}
let email = "ios-\(environment["RUN_ID"] ?? "manual")@example.com"

Shop.start(host: host, token: token, sentryDsn: environment["SENTRY_DSN"], debug: environment["POSTHOG_DEBUG"] == "1")
Shop.addToCart()
Shop.checkOut()
Shop.signIn(email: email)
// posthog-ios sends one batch at a time from its own queue, with no completion callback:
// keep flushing for a few seconds before exiting.
for _ in 0 ..< 6 {
    Shop.flush()
    Thread.sleep(forTimeInterval: 1)
}
print("sent as \(email)")
