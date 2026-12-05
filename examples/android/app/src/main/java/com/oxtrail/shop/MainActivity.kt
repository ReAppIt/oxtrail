package com.oxtrail.shop

import android.app.Activity
import android.os.Build
import android.os.Bundle
import android.text.InputType
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowInsets
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView

/** The shop's one screen: its view ids are what maestro/shop.yaml and ShopRunner tap. */
class MainActivity : Activity() {
    private var cart = 0
    private var signedInAs = ""

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val cartStatus = TextView(this).apply {
            id = R.id.cart
            text = "Your cart is empty."
        }
        val status = TextView(this).apply { id = R.id.status }
        val email = EditText(this).apply {
            id = R.id.email
            hint = "Email"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
        }
        val signedIn = TextView(this).apply { id = R.id.signed_in }
        val addToCart = button(R.id.add_to_cart, "Add to cart") {
            Shop.addToCart()
            cart += 1
            cartStatus.text = "$cart in your cart."
        }
        val viewCart = button(R.id.view_cart, "View cart") {
            Shop.viewCart()
            status.text = "Viewing your cart."
        }
        val checkOut = button(R.id.check_out, "Check out") {
            Shop.checkOut()
            status.text = "The payment failed: it was reported."
        }
        val signIn = button(R.id.sign_in, "Sign in") {}
        val linkCard = button(R.id.link_card, "Link loyalty card") {
            Shop.linkLoyaltyCard(signedInAs)
            status.text = "Loyalty card linked."
        }
        val shopForCompany = button(R.id.shop_for_company, "Shop for a company") {
            Shop.shopForCompany()
            status.text = "Shopping for Oxtrail."
        }
        val signOut = button(R.id.sign_out, "Sign out") {}
        val signedOutViews = listOf(email, signIn)
        val signedInViews = listOf(signedIn, linkCard, shopForCompany, signOut)
        fun show(signedInNow: Boolean) {
            signedOutViews.forEach { it.visibility = if (signedInNow) View.GONE else View.VISIBLE }
            signedInViews.forEach { it.visibility = if (signedInNow) View.VISIBLE else View.GONE }
        }
        signIn.setOnClickListener {
            val address = email.text.toString().trim()
            if (address.isEmpty()) return@setOnClickListener
            Shop.signIn(address)
            signedInAs = address
            getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(email.windowToken, 0)
            signedIn.text = "Signed in as $address."
            show(true)
        }
        signOut.setOnClickListener {
            Shop.signOut()
            email.text.clear()
            status.text = "Signed out."
            show(false)
        }
        show(false)
        val flags = TextView(this).apply { id = R.id.flags }
        // Built with -PflagsUser, the app reads tests/e2e/flags.ts' flags as that user: maestro/flags.yaml waits for it.
        if (BuildConfig.FLAGS_USER.isNotEmpty()) {
            Shop.loadFlags(BuildConfig.FLAGS_USER) {
                Shop.reportFlags()
                runOnUiThread { flags.text = "Flags read." }
            }
        }

        val screen = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            listOf(flags, addToCart, cartStatus, viewCart, checkOut, status, email, signIn, signedIn, linkCard, shopForCompany, signOut)
                .forEach { addView(it, MATCH_PARENT, WRAP_CONTENT) }
        }
        // From Android 15 the app draws under the system bars: keep the shop clear of them.
        screen.setOnApplyWindowInsetsListener { view, insets -> pad(view, insets) }
        setContentView(screen)
    }

    private fun button(
        id: Int,
        label: String,
        onClick: () -> Unit,
    ) = Button(this).apply {
        this.id = id
        text = label
        setOnClickListener { onClick() }
    }

    private fun pad(view: View, insets: WindowInsets): WindowInsets {
        val (left, top, right, bottom) = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.ime())
            listOf(bars.left, bars.top, bars.right, bars.bottom)
        } else {
            @Suppress("DEPRECATION")
            listOf(insets.systemWindowInsetLeft, insets.systemWindowInsetTop, insets.systemWindowInsetRight, insets.systemWindowInsetBottom)
        }
        view.setPadding(48 + left, 48 + top, 48 + right, 48 + bottom)
        return insets
    }
}
