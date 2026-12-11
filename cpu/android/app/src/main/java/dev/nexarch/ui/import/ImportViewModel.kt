package dev.nexarch.ui.import

import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import dev.nexarch.domain.import.ImportPlan
import dev.nexarch.domain.import.ImportPlanner
import dev.nexarch.domain.import.ImportProblem
import dev.nexarch.domain.import.ImportState
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.service.ImportBus
import dev.nexarch.service.ImportService
import dev.nexarch.util.Paths
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/**
 * Import wizard state (plan §7.3, §8.6). Folder/single-exe sources
 * register in-process; archives extract through [ImportService]
 * whose progress arrives via [ImportBus].
 */
class ImportViewModel(
    private val context: Context,
    private val repo: LibraryRepository,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    var state by mutableStateOf<ImportState>(ImportState.Idle)
        private set
    var plan by mutableStateOf<ImportPlan?>(null)
        private set
    var selectedExeRel by mutableStateOf<String?>(null)
        private set
    var title by mutableStateOf("")
        private set
    var preset by mutableStateOf(ProfilePreset.Medium)
        private set
    var playAfter by mutableStateOf(true)
        private set
    var overwriteConfirmed by mutableStateOf(false)
        private set

    init {
        scope.launch {
            ImportBus.state.collect { bus ->
                if (bus !is ImportState.Idle) state = bus
            }
        }
    }

    fun setTitle(value: String) {
        title = value
    }

    fun setPreset(value: ProfilePreset) {
        preset = value
    }

    fun setPlayAfter(value: Boolean) {
        playAfter = value
    }

    fun setOverwriteConfirmed(value: Boolean) {
        overwriteConfirmed = value
    }

    fun selectExe(relPath: String) {
        selectedExeRel = relPath
    }

    fun onFolderPicked(path: String) {
        state = ImportState.Scanning(0, 0)
        scope.launch {
            val scanned = withContext(Dispatchers.IO) { ImportPlanner.planFolder(File(path)) }
            plan = scanned
            selectedExeRel = scanned.suggestedExeRel
            title = scanned.suggestedTitle
            state = if (ImportProblem.NoExecutable in scanned.problems) {
                ImportState.Failed(ImportProblem.NoExecutable)
            } else {
                ImportState.AwaitingConfirm(scanned)
            }
        }
    }

    fun onExePicked(uri: Uri) {
        scope.launch {
            val file = withContext(Dispatchers.IO) { Paths.resolveDocumentUri(uri) }
            if (file == null || !file.isFile) {
                state = ImportState.Failed(ImportProblem.SourceUnreachable)
                return@launch
            }
            onFolderPicked(file.parentFile?.absolutePath ?: return@launch)
        }
    }

    fun onZipPicked(uri: Uri) {
        scope.launch {
            state = ImportState.Scanning(0, 0)
            val zipFile = withContext(Dispatchers.IO) { resolveOrCopyZip(uri) }
            if (zipFile == null) {
                state = ImportState.Failed(ImportProblem.SourceUnreachable)
                return@launch
            }
            val scanned = withContext(Dispatchers.IO) { ImportPlanner.planArchive(zipFile) }
            plan = scanned
            title = scanned.suggestedTitle
            state = if (ImportProblem.UnsupportedArchive in scanned.problems) {
                ImportState.Failed(ImportProblem.UnsupportedArchive)
            } else {
                ImportState.AwaitingConfirm(scanned)
            }
        }
    }

    fun confirm() {
        val current = plan ?: return
        val archive = current.archiveFile
        if (archive != null) {
            if (ImportProblem.DestinationExists in current.problems && !overwriteConfirmed) return
            val intent = Intent(context, ImportService::class.java).apply {
                putExtra(ImportService.EXTRA_ZIP, archive.absolutePath)
                putExtra(ImportService.EXTRA_DEST, current.sourceFolder.absolutePath)
                putExtra(ImportService.EXTRA_TITLE, title)
                putExtra(ImportService.EXTRA_PRESET, preset.label)
            }
            ContextCompat.startForegroundService(context, intent)
        } else {
            state = ImportState.Registering
            scope.launch {
                val game = withContext(Dispatchers.IO) {
                    repo.registerPlanned(
                        folder = current.sourceFolder,
                        exeRelPath = selectedExeRel ?: current.suggestedExeRel ?: "",
                        title = title,
                        presetName = preset.label,
                        engineKind = current.engineKind,
                        confidence = current.engineConfidence,
                        sizeBytes = current.totalBytes,
                    )
                }
                state = ImportState.Done(game.id)
            }
        }
    }

    fun cancel() {
        context.startService(
            Intent(context, ImportService::class.java).setAction(ImportService.ACTION_CANCEL),
        )
        state = ImportState.Cancelled
    }

    fun reset() {
        plan = null
        selectedExeRel = null
        overwriteConfirmed = false
        ImportBus.state.value = ImportState.Idle
        state = ImportState.Idle
    }

    fun clear() = scope.cancel()

    /** Real path when resolvable; otherwise stream-copy into
     *  app-private imports (degraded mode, plan §14.4). */
    private fun resolveOrCopyZip(uri: Uri): File? {
        Paths.resolveDocumentUri(uri)?.takeIf { it.isFile }?.let { return it }
        val name = displayName(uri) ?: "archive.zip"
        val dir = File(context.filesDir, "imports").apply { mkdirs() }
        val target = File(dir, "${System.currentTimeMillis()}-$name")
        return runCatching {
            context.contentResolver.openInputStream(uri)?.use { input ->
                target.outputStream().use { output -> input.copyTo(output) }
            } ?: return null
            target
        }.getOrNull()
    }
    private fun displayName(uri: Uri): String? {
        context.contentResolver.query(uri, null, null, null, null)?.use { cursor ->
            val index = cursor.getColumnIndex(android.provider.OpenableColumns.DISPLAY_NAME)
            if (index >= 0 && cursor.moveToFirst()) return cursor.getString(index)
        }
        return null
    }
}
