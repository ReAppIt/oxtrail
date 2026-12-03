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
// posthog-ios's queue has no completion callback: flush until a send refused while Oxtrail is down is retried.
for _ in 0 ..< 10 {
    Shop.flush()
    Thread.sleep(forTimeInterval: 1)
}
print("sent as \(email)")
