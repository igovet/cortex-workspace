package dev.cortex.workspace.slint

import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.speech.RecognizerIntent

/** A non-exported, translucent result host for the system recognizer. The app records no audio. */
@Suppress("DEPRECATION")
class SpeechBridge : Activity() {
    private var id = 0L

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        id = intent.getLongExtra("request", 0L)
        if (id == 0L || id != pending) {
            finish()
            return
        }
        active = this
        if (state != null) return // Android is still delivering the original activity result.
        val request = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
            .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
            .putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1)
        try {
            startActivityForResult(request, RECOGNIZE)
        } catch (_: RuntimeException) {
            complete(id, null)
            finish()
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != RECOGNIZE) return
        val words = if (resultCode == RESULT_OK)
            data?.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS)?.firstOrNull()
        else null
        complete(id, words ?: "")
        finish()
    }

    override fun onDestroy() {
        if (active === this) {
            active = null
            if (!isChangingConfigurations) complete(id, "")
        }
        super.onDestroy()
    }

    companion object {
        private const val RECOGNIZE = 1
        private const val PERMISSION = 2
        // Both are accessed only on Android's main thread. A restored instance after process
        // death has no pending request and exits without calling an unregistered native method.
        private var pending = 0L
        private var active: SpeechBridge? = null

        @JvmStatic
        private external fun deliver(id: Long, text: String?)

        private fun complete(id: Long, text: String?) {
            if (id != 0L && pending == id) {
                pending = 0L
                deliver(id, text)
            }
        }

        @JvmStatic
        fun sdkInt(): Int = Build.VERSION.SDK_INT

        @JvmStatic
        fun start(activity: Activity, id: Long) {
            activity.runOnUiThread {
                pending = id
                if (activity.isFinishing || activity.isDestroyed) {
                    complete(id, null)
                } else {
                    try {
                        activity.startActivity(Intent(activity, SpeechBridge::class.java).putExtra("request", id))
                    } catch (_: RuntimeException) {
                        complete(id, null)
                    }
                }
            }
        }

        @JvmStatic
        fun stop(activity: Activity, id: Long) {
            activity.runOnUiThread {
                if (pending == id) {
                    val host = active
                    complete(id, "")
                    if (host?.id == id) {
                        host.finishActivity(RECOGNIZE)
                        host.finish()
                    }
                }
            }
        }

        @JvmStatic
        fun requestPermission(activity: Activity, name: String) {
            activity.runOnUiThread {
                if (!activity.isFinishing && !activity.isDestroyed &&
                    activity.checkSelfPermission(name) != PackageManager.PERMISSION_GRANTED
                ) {
                    activity.requestPermissions(arrayOf(name), PERMISSION)
                }
            }
        }
    }
}
