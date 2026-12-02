import ShopFeatures
import SwiftUI

/// The shop on an iPhone. Launch arguments `-oxtrailHost`, `-oxtrailToken` and `-sentryDsn` point it at Oxtrail.
@main
struct ShopApp: App {
    init() {
        let arguments = UserDefaults.standard
        Shop.start(
            host: arguments.string(forKey: "oxtrailHost") ?? "http://127.0.0.1:8000",
            token: arguments.string(forKey: "oxtrailToken") ?? "",
            sentryDsn: arguments.string(forKey: "sentryDsn"),
            debug: arguments.bool(forKey: "posthogDebug"),
            replay: true
        )
    }

    var body: some Scene {
        WindowGroup {
            ShopView()
        }
    }
}
