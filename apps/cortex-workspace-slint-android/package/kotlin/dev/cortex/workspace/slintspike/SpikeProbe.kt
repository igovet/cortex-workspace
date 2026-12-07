package dev.cortex.workspace.slintspike

import android.os.Build

/** Static entry the Rust side calls through JNI to prove a Kotlin class in the APK's dex is reachable. */
object SpikeProbe {
    @JvmStatic
    fun describe(): String = "kotlin wrapper ok (sdk " + Build.VERSION.SDK_INT + ")"
}
