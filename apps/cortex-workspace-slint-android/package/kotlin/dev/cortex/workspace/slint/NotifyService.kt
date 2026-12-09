package dev.cortex.workspace.slint

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder

/** Local notifications only. Rust owns subscriptions and decides when to post or withdraw. */
class NotifyService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        createChannels(this)
        val notification = Notification.Builder(this, ONGOING)
            .setSmallIcon(icon(this))
            .setContentTitle("Connected to your computers")
            .setContentText("Following your computers for questions, results and failures.")
            .setOngoing(true)
            .setCategory(Notification.CATEGORY_SERVICE)
            .setContentIntent(open(this))
            .build()
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(1, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(1, notification)
        }
        return START_NOT_STICKY
    }

    companion object {
        private const val ONGOING = "cortex_native_ongoing"
        private const val ANSWER = "cortex_native_answer"
        private const val DONE = "cortex_native_done"
        private const val FAILURE = "cortex_native_failure"
        private const val MOMENT_ID = 2

        private fun manager(context: Context): NotificationManager =
            context.getSystemService(NotificationManager::class.java)

        private fun icon(context: Context): Int {
            val drawable = context.resources.getIdentifier("ic_stat_cortex", "drawable", context.packageName)
            return if (drawable != 0) drawable else android.R.drawable.stat_notify_chat
        }

        private fun createChannels(context: Context) {
            val ongoing = NotificationChannel(ONGOING, "Connection", NotificationManager.IMPORTANCE_MIN)
                .apply {
                    setShowBadge(false)
                    description = "The quiet notification shown while the app keeps its connection to your computers."
                }
            val answer = NotificationChannel(ANSWER, "Needs your answer", NotificationManager.IMPORTANCE_HIGH)
                .apply { description = "A task asks a question, stopped for your decision or needs access." }
            val done = NotificationChannel(DONE, "Results ready", NotificationManager.IMPORTANCE_DEFAULT)
                .apply { description = "A task finished and its result waits for your review." }
            val failure = NotificationChannel(FAILURE, "Failures", NotificationManager.IMPORTANCE_HIGH)
                .apply { description = "A task failed, a sprint paused or a task made no progress." }
            manager(context).createNotificationChannels(listOf(ongoing, answer, done, failure))
        }

        private fun open(context: Context): PendingIntent {
            val intent = Intent(context, android.app.NativeActivity::class.java)
                .setAction(Intent.ACTION_MAIN)
                .addCategory(Intent.CATEGORY_LAUNCHER)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            return PendingIntent.getActivity(context, 0, intent, PendingIntent.FLAG_IMMUTABLE)
        }

        @JvmStatic
        fun start(activity: Activity) {
            val context = activity.applicationContext
            context.startForegroundService(Intent(context, NotifyService::class.java))
        }

        @JvmStatic
        fun stop(activity: Activity) {
            val context = activity.applicationContext
            context.stopService(Intent(context, NotifyService::class.java))
        }

        @JvmStatic
        fun allowed(activity: Activity): Boolean =
            (Build.VERSION.SDK_INT < 33 ||
                activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) &&
                manager(activity).areNotificationsEnabled()

        @SuppressLint("MissingPermission")
        @JvmStatic
        fun show(activity: Activity, channel: String, tag: String, title: String, body: String): Boolean {
            if (channel != ANSWER && channel != DONE && channel != FAILURE) return false
            if (!allowed(activity)) return false
            createChannels(activity)
            val notification = Notification.Builder(activity, channel)
                .setSmallIcon(icon(activity))
                .setContentTitle(title)
                .setContentText(body)
                .setStyle(Notification.BigTextStyle().bigText(body))
                .setAutoCancel(true)
                .setCategory(if (channel == ANSWER) Notification.CATEGORY_MESSAGE else Notification.CATEGORY_STATUS)
                .setContentIntent(open(activity))
                .build()
            manager(activity).notify(tag, MOMENT_ID, notification)
            return true
        }

        @JvmStatic
        fun withdraw(activity: Activity, tag: String) {
            manager(activity).cancel(tag, MOMENT_ID)
        }
    }
}
