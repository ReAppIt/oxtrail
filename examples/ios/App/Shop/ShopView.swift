import ShopFeatures
import SwiftUI

/// The shop's one screen: its accessibility identifiers are what maestro/shop.yaml taps.
struct ShopView: View {
    @State private var cart = 0
    @State private var email = ""
    @State private var signedInAs: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Button("Add to cart") {
                Shop.addToCart()
                cart += 1
            }
            .accessibilityIdentifier("add_to_cart")
            Text(cart == 0 ? "Your cart is empty." : "\(cart) in your cart.")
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
            if let signedInAs {
                Text("Signed in as \(signedInAs).")
            }
        }
        .buttonStyle(.borderedProminent)
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}
