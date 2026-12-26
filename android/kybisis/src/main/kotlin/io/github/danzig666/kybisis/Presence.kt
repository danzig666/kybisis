package io.github.danzig666.kybisis

import android.app.Activity
import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network as AndroidNetwork
import android.os.Bundle
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import java.util.concurrent.TimeUnit

/** Tells the library whether somebody looks at the app and whether there is a network. */
internal class Presence(private val application: Application, private val kybisis: Kybisis) :
    Application.ActivityLifecycleCallbacks {
    private var started = 0

    fun begin() {
        // Android may have started the app only to sync.
        kybisis.setVisible(false)
        application.registerActivityLifecycleCallbacks(this)
        val networks = application.getSystemService(ConnectivityManager::class.java)
        kybisis.setOnline(networks.activeNetwork != null)
        networks.registerDefaultNetworkCallback(
            object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: AndroidNetwork) = kybisis.setOnline(true)

                override fun onLost(network: AndroidNetwork) = kybisis.setOnline(false)
            },
        )
    }

    override fun onActivityStarted(activity: Activity) {
        started += 1
        if (started == 1) kybisis.setVisible(true)
    }

    override fun onActivityStopped(activity: Activity) {
        started -= 1
        // One that only turns comes back at once.
        if (started > 0 || activity.isChangingConfigurations) return
        kybisis.setVisible(false)
        plan(application, kybisis.status())
    }

    override fun onActivityCreated(activity: Activity, state: Bundle?) = Unit

    override fun onActivityResumed(activity: Activity) = Unit

    override fun onActivityPaused(activity: Activity) = Unit

    override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) = Unit

    override fun onActivityDestroyed(activity: Activity) = Unit
}

private const val REGULARLY = "io.github.danzig666.kybisis.regularly"
private const val SOON = "io.github.danzig666.kybisis.soon"

/** What happens while nobody looks. Android decides when exactly, and saves the battery with that. */
internal fun plan(context: Context, status: Status) {
    val work = WorkManager.getInstance(context)
    if (!status.isConnected || status.state == State.REMOVED) {
        work.cancelUniqueWork(REGULARLY)
        work.cancelUniqueWork(SOON)
        return
    }
    val online = Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()
    val regularly = PeriodicWorkRequestBuilder<SyncWorker>(1, TimeUnit.HOURS).setConstraints(online)
    work.enqueueUniquePeriodicWork(REGULARLY, ExistingPeriodicWorkPolicy.KEEP, regularly.build())
    if (status.pending > 0u) {
        val soon = OneTimeWorkRequestBuilder<SyncWorker>().setConstraints(online)
        work.enqueueUniqueWork(SOON, ExistingWorkPolicy.REPLACE, soon.build())
    }
}

class SyncWorker(context: Context, parameters: WorkerParameters) : Worker(context, parameters) {
    override fun doWork(): Result {
        // An app that does not start it in its `onCreate` has nothing open here.
        val kybisis = Sync.current?.kybisis ?: return Result.success()
        if (!kybisis.status().isConnected) return Result.success()
        val state = try {
            // Android has checked that there is a network.
            kybisis.setOnline(true)
            kybisis.sync().state
        } catch (_: KybisisException) {
            State.UNAVAILABLE
        }
        return when (state) {
            State.OFFLINE, State.UNAVAILABLE -> if (runAttemptCount < 3) Result.retry() else Result.failure()
            else -> Result.success()
        }
    }
}
