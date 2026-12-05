import ShopFeatures
import SwiftUI

/// The shop's one screen: its accessibility identifiers are what maestro/shop.yaml taps.
struct ShopView: View {
    @State private var cart = 0
    @State private var status = ""
    @State private var email = ""
    @State private var signedInAs: String?
    @State private var flags = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if !flags.isEmpty {
                Text(flags)
            }
            Button("Add to cart") {
                Shop.addToCart()
                cart += 1
            }
            .accessibilityIdentifier("add_to_cart")
            Text(cart == 0 ? "Your cart is empty." : "\(cart) in your cart.")
            Button("View cart") {
                Shop.viewCart()
                status = "Viewing your cart."
            }
            .accessibilityIdentifier("view_cart")
            Button("Check out") {
                Shop.checkOut()
                status = "The payment failed: it was reported."
            }
            .accessibilityIdentifier("check_out")
            if !status.isEmpty {
                Text(status)
            }
            if let signedInAs {
                Text("Signed in as \(signedInAs).")
                Button("Link loyalty card") {
                    Shop.linkLoyaltyCard(email: signedInAs)
                    status = "Loyalty card linked."
                }
                .accessibilityIdentifier("link_card")
                Button("Shop for a company") {
                    Shop.shopForCompany()
                    status = "Shopping for Oxtrail."
                }
                .accessibilityIdentifier("shop_for_company")
                Button("Sign out") {
                    Shop.signOut()
                    email = ""
                    self.signedInAs = nil
                    status = "Signed out."
                }
                .accessibilityIdentifier("sign_out")
            } else {
                TextField("Email", text: $email)
                    .textFieldStyle(.roundedBorder)
                    .keyboardType(.emailAddress)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .accessibilityIdentifier("email")
                Button("Sign in") {
                    let address = email.trimmingCharacters(in: .whitespaces)
                    guard !address.isEmpty else { return }
                    Shop.signIn(email: address)
                    signedInAs = address
                }
                .accessibilityIdentifier("sign_in")
            }
        }
        .buttonStyle(.borderedProminent)
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        // The keyboard covers the bottom of the screen; the shop stays where it is.
        .ignoresSafeArea(.keyboard)
        // Launched with -flagsUser, the app reads tests/e2e/flags.ts' flags as that user: maestro/flags.yaml waits for it.
        .task {
            guard let user = UserDefaults.standard.string(forKey: "flagsUser") else { return }
            await Shop.readFlags(userId: user)
            flags = "Flags read."
        }
    }
}
