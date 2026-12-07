package dev.cortex.workspace.slintspike

import android.app.Service
import android.content.Intent
import android.os.IBinder

/**
 * Stand-in for the foreground notification service. Android requires a Service subclass for it, so
 * it stays a thin Kotlin wrapper; the logic belongs to the Rust library. Declared in the manifest,
 * never started by the spike.
 */
class SpikeNotifyService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null
}
