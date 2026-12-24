package io.github.sagarmohansingh02cloud.toss

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import kotlin.concurrent.thread

/** Keeps Toss running without its window, so files can still arrive. */
class TossService : Service() {
    /** The engine can't see this for itself on Android. */
    private val network = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = Native.networkChanged()
        override fun onLinkPropertiesChanged(network: Network, link: LinkProperties) = Native.networkChanged()
        override fun onLost(network: Network) = Native.networkChanged()
    }

    override fun onBind(intent: Intent?) = null

    override fun onCreate() {
        super.onCreate()
        Bridge.begin(this)
        getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(network)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val type = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
        if (runCatching { ServiceCompat.startForeground(this, Notices.READY, Notices.ready(this), type) }.isFailure) {
            Notices.news(this, "Toss was switched off", "Tap to turn it on again, so files can arrive.")
            stopSelf()
            return START_NOT_STICKY
        }
        if (intent?.action != "quit") return START_STICKY
        thread {
            Native.stop()
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
            stopSelf()
            Bridge.window?.get()?.finishAndRemoveTask()
            android.os.Process.killProcess(android.os.Process.myPid())
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        runCatching { getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(network) }
        super.onDestroy()
    }
}

object Notices {
    const val READY = 1
    private var last = Triple("", -1, null as Notification?)

    fun channels(c: Context) = manager(c).createNotificationChannels(listOf(
        NotificationChannel("ready", "Running", NotificationManager.IMPORTANCE_LOW),
        NotificationChannel("news", "Files", NotificationManager.IMPORTANCE_HIGH),
    ))

    private fun manager(c: Context) = c.getSystemService(NotificationManager::class.java)

    private fun base(c: Context, channel: String) = NotificationCompat.Builder(c, channel)
        .setSmallIcon(R.drawable.ic_stat_toss)
        .setContentIntent(PendingIntent.getActivity(c, 0,
            Intent(c, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_IMMUTABLE))

    @Synchronized fun ready(c: Context, text: String = "", percent: Int = 0): Notification {
        last.third?.let { if (last.first == text && last.second == percent) return it }
        val n = base(c, "ready").setOngoing(true).setOnlyAlertOnce(true)
        if (text.isEmpty()) {
            val quit = PendingIntent.getService(c, 1, Intent(c, TossService::class.java).setAction("quit"), PendingIntent.FLAG_IMMUTABLE)
            n.setContentTitle("Toss is ready").addAction(0, "Quit", quit)
        } else n.setContentTitle(text).setContentText("$percent%").setProgress(100, percent, false)
        return n.build().also { last = Triple(text, percent, it); manager(c).notify(READY, it) }
    }

    fun question(c: Context, key: String, title: String, text: String, silent: Boolean) =
        manager(c).notify(key, 0, base(c, "news").setContentTitle(title).setContentText(text).setSilent(silent).build())
    fun answered(c: Context, key: String) = manager(c).cancel(key, 0)
    fun news(c: Context, title: String, text: String) =
        manager(c).notify("news", title.hashCode(), base(c, "news").setContentTitle(title).setContentText(text).setAutoCancel(true).build())
}
