package dev.nexarch.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import dev.nexarch.MainActivity
import dev.nexarch.NexArchApplication
import dev.nexarch.data.extract.ArchiveExtractor
import dev.nexarch.data.extract.ExtractCancelled
import dev.nexarch.data.extract.ExtractException
import dev.nexarch.domain.import.ImportPlanner
import dev.nexarch.domain.import.ImportProblem
import dev.nexarch.domain.import.ImportState
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

/** Shared import state bus: the service publishes, the wizard observes. */
object ImportBus {
    val state = MutableStateFlow<ImportState>(ImportState.Idle)
}

/**
 * Foreground extraction service (plan §17): extracts a zip archive
 * in place (staged sibling + atomic rename), then registers the
 * extracted folder through the planner/repository. Progress goes
 * to both the notification and [ImportBus]; cancellation is
 * cooperative via [cancelled].
 */
class ImportService : Service() {

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val cancelled = AtomicBoolean(false)
    private var wakeLock: PowerManager.WakeLock? = null
    private var job: Job? = null

    override fun onCreate() {
        super.onCreate()
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Importing games",
            NotificationManager.IMPORTANCE_LOW,
        )
        getSystemService(NotificationManager::class.java)?.createNotificationChannel(channel)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_CANCEL) {
            cancelled.set(true)
            if (job?.isActive != true) {
                // Stale cancel for a job that already finished:
                // don't linger as a running service.
                releaseWakeLock()
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf(startId)
                return START_NOT_STICKY
            }
            return START_STICKY
        }
        val zipPath = intent?.getStringExtra(EXTRA_ZIP).orEmpty()
        val destPath = intent?.getStringExtra(EXTRA_DEST).orEmpty()
        val title = intent?.getStringExtra(EXTRA_TITLE).orEmpty()
        val preset = intent?.getStringExtra(EXTRA_PRESET) ?: "Medium"
        if (zipPath.isEmpty() || destPath.isEmpty()) {
            stopSelf(startId)
            return START_NOT_STICKY
        }
        startForegroundWith(buildNotification("Extracting…", 0, 0))
        // Partial wake lock while actively extracting (plan §17.4);
        // released in the finally below and on destroy.
        wakeLock = (getSystemService(Context.POWER_SERVICE) as PowerManager)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "nexarch:import")
            .apply {
                setReferenceCounted(false)
                acquire(WAKE_LOCK_TIMEOUT_MS)
            }
        job = scope.launch {
            try {
                ImportBus.state.value = ImportState.Registering
                withContext(Dispatchers.IO) { cleanStaleStaging(File(destPath)) }
                ArchiveExtractor().extract(
                    zip = File(zipPath),
                    destDir = File(destPath),
                    cancelled = cancelled,
                    allowOverwrite = intent?.getBooleanExtra(EXTRA_OVERWRITE, false) ?: false,
                    onProgress = { done, total, bytes, bytesTotal ->
                        ImportBus.state.value =
                            ImportState.Extracting(done, total, bytes, bytesTotal)
                        notifyProgress(done, total)
                        renewWakeLock()
                    },
                )
                ImportBus.state.value = ImportState.Registering
                val game = withContext(Dispatchers.IO) {
                    val plan = ImportPlanner.planFolder(File(destPath))
                    val container = (application as NexArchApplication).container
                    val suggestedRel = plan.suggestedExeRel.orEmpty()
                    val exeFile = File(destPath, suggestedRel)
                    val sha = if (exeFile.isFile) {
                        dev.nexarch.util.Hashing.sha256(exeFile)
                    } else {
                        ""
                    }
                    val existing = if (sha.isNotEmpty()) {
                        container.libraryRepository.findByExeHash(sha)
                    } else {
                        null
                    }
                    if (existing != null) {
                        // §8.4: never delete the extracted game — the
                        // wizard offers Open existing / Register
                        // anyway / Discard extracted.
                        throw ExtractException(
                            ImportProblem.DuplicateHash(existing.id, destPath),
                        )
                    }
                    container.libraryRepository.registerPlanned(
                        folder = File(destPath),
                        exeRelPath = plan.suggestedExeRel ?: "",
                        title = title.ifBlank { plan.suggestedTitle },
                        presetName = preset,
                        engineKind = plan.engineKind,
                        confidence = plan.engineConfidence,
                        sizeBytes = plan.totalBytes,
                        titleCustomised = intent?.getBooleanExtra(EXTRA_TITLE_CUSTOMISED, false) ?: false,
                    )
                }
                ImportBus.state.value = ImportState.Done(game.id)
                dev.nexarch.util.ShellLog.log("import", "registered ${game.title}")
                (application as NexArchApplication).container.pendingOpenGame.value = game.id
                notifyDone(game.title, game.id)
            } catch (e: ExtractCancelled) {
                ImportBus.state.value = ImportState.Cancelled
            } catch (e: ExtractException) {
                dev.nexarch.util.ShellLog.log("import", "failed ${e.problem}")
                ImportBus.state.value = ImportState.Failed(e.problem)
                notifyFailed("Import failed: ${problemSummary(e.problem)}")
            } catch (e: Exception) {
                ImportBus.state.value = ImportState.Failed(ImportProblem.SourceUnreachable)
                notifyFailed("Import failed: ${e.message ?: "unknown error"}")
            } finally {
                releaseWakeLock()
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf(startId)
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        cancelled.set(true)
        releaseWakeLock()
        scope.cancel()
        super.onDestroy()
    }

    private fun releaseWakeLock() {
        runCatching { wakeLock?.release() }
        wakeLock = null
    }

    /** Re-arm the partial wake lock on progress so multi-GB
     *  extractions outliving one timeout stay awake (§17.4). */
    private fun renewWakeLock() {
        runCatching {
            val lock = wakeLock ?: return
            if (!lock.isHeld) lock.acquire(WAKE_LOCK_TIMEOUT_MS)
        }
    }

    private fun problemSummary(problem: ImportProblem): String = when (problem) {
        ImportProblem.SourceUnreachable -> "source folder unreachable"
        ImportProblem.NoExecutable -> "no executable found in the archive"
        is ImportProblem.MultipleExecutables -> "several executables in the archive"
        ImportProblem.UnsupportedArchive -> "not a readable zip archive"
        ImportProblem.NotEnoughSpace -> "not enough free space"
        is ImportProblem.DuplicateHash -> "already in your library"
        ImportProblem.ExtractionUnsafe -> "unsafe archive contents"
        ImportProblem.DestinationExists -> "destination folder is not empty"
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun cleanStaleStaging(dest: File) {
        val parent = dest.absoluteFile.parentFile ?: return
        File(parent, dest.name + ArchiveExtractor.STAGING_SUFFIX).deleteRecursively()
    }

    private fun startForegroundWith(notification: Notification) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIF_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            )
        } else {
            startForeground(NOTIF_ID, notification)
        }
    }

    private fun buildNotification(text: String, done: Int, total: Int): Notification {
        val cancelIntent = Intent(this, ImportService::class.java).setAction(ACTION_CANCEL)
        val cancelPending = PendingIntent.getService(
            this, 0, cancelIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val percent = if (total > 0) (done * 100 / total) else 0
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Importing game")
            .setContentText(text)
            .setProgress(100, percent, total == 0)
            .setOngoing(true)
            .addAction(0, "Cancel", cancelPending)
            .build()
    }

    private fun notifyProgress(done: Int, total: Int) {
        val manager = getSystemService(NotificationManager::class.java) ?: return
        manager.notify(NOTIF_ID, buildNotification("Extracting…", done, total))
    }

    private fun notifyDone(title: String, gameId: String) {
        val intent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP
            putExtra(EXTRA_OPEN_GAME, gameId)
        }
        val pending = PendingIntent.getActivity(
            this, 0, intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle("Import complete")
            .setContentText(title)
            .setContentIntent(pending)
            .setAutoCancel(true)
            .build()
        getSystemService(NotificationManager::class.java)?.notify(NOTIF_ID + 1, notification)
    }

    private fun notifyFailed(text: String) {
        val notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_notify_error)
            .setContentTitle("Import failed")
            .setContentText(text)
            .setAutoCancel(true)
            .build()
        getSystemService(NotificationManager::class.java)?.notify(NOTIF_ID + 1, notification)
    }

    companion object {
        const val ACTION_CANCEL = "dev.nexarch.action.CANCEL_IMPORT"
        const val EXTRA_ZIP = "zip"
        const val EXTRA_DEST = "dest"
        const val EXTRA_TITLE = "title"
        const val EXTRA_TITLE_CUSTOMISED = "title_customised"
        const val EXTRA_PRESET = "preset"
        const val EXTRA_OVERWRITE = "overwrite"
        const val EXTRA_OPEN_GAME = "open_game"
        private const val CHANNEL_ID = "imports"
        private const val NOTIF_ID = 1001
        private const val WAKE_LOCK_TIMEOUT_MS = 10 * 60 * 1000L
    }
}
