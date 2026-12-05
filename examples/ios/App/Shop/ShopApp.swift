import ShopFeatures
import SwiftUI

/// The shop on an iPhone. Launch arguments `-oxtrailHost`, `-oxtrailToken`, `-sentryDsn` and `-runId` point it at Oxtrail;
/// `-posthogDebug YES` turns the SDKs' debug logs on and `-stdoutFile <name>` keeps them in Library/Caches/<name>;
/// `-flagsUser <id>` makes it read tests/e2e/flags.ts' flags as that user.
@main
struct ShopApp: App {
    init() {
        let arguments = UserDefaults.standard
        if let name = arguments.string(forKey: "stdoutFile") {
            Shop.keepOutput(in: name)
        }
        Shop.start(
            host: arguments.string(forKey: "oxtrailHost") ?? "http://127.0.0.1:8000",
            token: arguments.string(forKey: "oxtrailToken") ?? "",
            run: arguments.string(forKey: "runId") ?? "manual",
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
