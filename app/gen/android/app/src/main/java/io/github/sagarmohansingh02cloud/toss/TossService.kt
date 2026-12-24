package io.github.sagarmohansingh02cloud.toss

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat

/** Lets a transfer finish while another app is in front. It lives only as long as something moves. */
class TossService : Service() {
    override fun onBind(intent: Intent?) = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == "quit") { Bridge.quit(); return START_NOT_STICKY }
        val type = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
        val started = runCatching { ServiceCompat.startForeground(this, Notices.MOVING, Notices.moving(this), type) }.isSuccess
        Bridge.arrived(if (started) this else null)
        if (!started) stopSelf()
        return START_NOT_STICKY
    }

    fun finish() {
        Bridge.arrived(null)
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() { Bridge.arrived(null); super.onDestroy() }
}

object Notices {
    const val MOVING = 1
    private var last = "" to 0

    fun channels(c: Context) = manager(c).createNotificationChannels(listOf(
        NotificationChannel("moving", "Progress", NotificationManager.IMPORTANCE_LOW),
        NotificationChannel("news", "Files", NotificationManager.IMPORTANCE_HIGH),
    ))

    private fun manager(c: Context) = c.getSystemService(NotificationManager::class.java)

    private fun base(c: Context, channel: String) = NotificationCompat.Builder(c, channel)
        .setSmallIcon(R.drawable.ic_stat_toss)
        .setContentIntent(PendingIntent.getActivity(c, 0,
            Intent(c, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_IMMUTABLE))

    /** What is going on right now. Shown only while the service runs. */
    @Synchronized fun moving(c: Context, text: String = last.first, percent: Int = last.second, show: Boolean = false): Notification {
        val same = last == text to percent
        last = text to percent
        val quit = PendingIntent.getService(c, 1, Intent(c, TossService::class.java).setAction("quit"), PendingIntent.FLAG_IMMUTABLE)
        val n = base(c, "moving").setOngoing(true).setOnlyAlertOnce(true).setContentTitle(text.ifEmpty { "Sending files" })
            .setContentText("$percent%").setProgress(100, percent, false).addAction(0, "Stop and quit", quit).build()
        if (show && !same) manager(c).notify(MOVING, n)
        return n
    }

    fun question(c: Context, key: String, title: String, text: String, silent: Boolean) =
        manager(c).notify(key, 0, base(c, "news").setContentTitle(title).setContentText(text).setSilent(silent).build())
    fun answered(c: Context, key: String) = manager(c).cancel(key, 0)
    fun news(c: Context, title: String, text: String) =
        manager(c).notify("news", title.hashCode(), base(c, "news").setContentTitle(title).setContentText(text).setAutoCancel(true).build())
}
