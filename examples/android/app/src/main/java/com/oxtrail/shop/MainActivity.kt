package com.oxtrail.shop

import android.app.Activity
import android.os.Build
import android.os.Bundle
import android.text.InputType
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowInsets
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView

class MainActivity : Activity() {
    private var cart = 0

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val cartStatus = TextView(this).apply {
            id = R.id.cart
            text = "Your cart is empty."
        }
        val email = EditText(this).apply {
            id = R.id.email
            hint = "Email"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
        }
        val signedIn = TextView(this).apply { id = R.id.signed_in }
        val paymentStatus = TextView(this).apply { id = R.id.payment_status }
        val checkOut = Button(this).apply {
            id = R.id.check_out
            text = "Check out"
            setOnClickListener {
                Shop.checkOut()
                paymentStatus.text = "The payment failed: it was reported."
            }
        }
        val addToCart = Button(this).apply {
            id = R.id.add_to_cart
            text = "Add to cart"
            setOnClickListener {
                Shop.addToCart()
                cart += 1
                cartStatus.text = "$cart in your cart."
            }
        }
        val signIn = Button(this).apply {
            id = R.id.sign_in
            text = "Sign in"
            setOnClickListener {
                val address = email.text.toString().trim()
                if (address.isEmpty()) return@setOnClickListener
                Shop.signIn(address)
                signedIn.text = "Signed in as $address."
            }
        }
        val screen = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            listOf(addToCart, cartStatus, checkOut, paymentStatus, email, signIn, signedIn).forEach {
                addView(it, MATCH_PARENT, WRAP_CONTENT)
            }
        }
        // From Android 15 the app draws under the system bars: keep the shop clear of them.
        screen.setOnApplyWindowInsetsListener { view, insets -> pad(view, insets) }
        setContentView(screen)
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
