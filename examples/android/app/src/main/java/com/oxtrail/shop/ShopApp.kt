package com.oxtrail.shop

import android.app.Application

class ShopApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Shop.start(
            this,
            BuildConfig.OXTRAIL_HOST,
            BuildConfig.OXTRAIL_TOKEN,
            BuildConfig.RUN_ID,
            BuildConfig.SENTRY_DSN,
            debug = BuildConfig.DEBUG,
            replay = true,
        )
    }
}
