package com.oxtrail.shop

import android.app.Activity
import android.os.Bundle
import android.text.InputType
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout

class MainActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val email = EditText(this).apply {
            id = R.id.email
            hint = "Email"
            inputType = InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
        }
        val addToCart = Button(this).apply {
            id = R.id.add_to_cart
            text = "Add to cart"
            setOnClickListener { Shop.addToCart() }
        }
        val signIn = Button(this).apply {
            id = R.id.sign_in
            text = "Sign in"
            setOnClickListener { Shop.signIn(email.text.toString().trim()) }
        }
        setContentView(
            LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(48, 48, 48, 48)
                listOf(addToCart, email, signIn).forEach { addView(it, MATCH_PARENT, WRAP_CONTENT) }
            },
        )
    }
}
