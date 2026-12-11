package dev.nexarch.ui.import

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope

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
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.service.ImportBus
import dev.nexarch.service.ImportService
import dev.nexarch.util.Hashing
import dev.nexarch.util.Paths
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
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
) : ViewModel() {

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

    /** Parent folder chosen for archive extraction (null = beside the archive). */
    var destParentPath by mutableStateOf<String?>(null)
        private set

    fun setDestParent(path: String?) {
        destParentPath = path
    }

    fun failSourceUnreachable() {
        state = ImportState.Failed(ImportProblem.SourceUnreachable)
    }
    var duplicateGameId by mutableStateOf<String?>(null)
        private set
    private var allowDuplicate = false
    private val scanCancelled = java.util.concurrent.atomic.AtomicBoolean(false)
    private var scanJob: Job? = null

    init {
        viewModelScope.launch {
            ImportBus.state.collect { bus ->
                if (bus !is ImportState.Idle) state = bus
                val failed = bus as? ImportState.Failed
                val duplicate = failed?.problem as? ImportProblem.DuplicateHash
                if (duplicate != null) duplicateGameId = duplicate.existingId
            }
        }
    }

    fun updateTitle(value: String) {
        title = value
    }

    fun updatePreset(value: ProfilePreset) {
        preset = value
    }

    fun updatePlayAfter(value: Boolean) {
        playAfter = value
    }

    fun updateOverwriteConfirmed(value: Boolean) {
        overwriteConfirmed = value
    }

    fun selectExe(relPath: String) {
        selectedExeRel = relPath
    }

    fun onFolderPicked(path: String) {
        state = ImportState.Scanning(0, 0)
        scanCancelled.set(false)
        scanJob = viewModelScope.launch {
            val scanned = withContext(Dispatchers.IO) { ImportPlanner.planFolder(File(path)) }
            plan = scanned
            selectedExeRel = scanned.suggestedExeRel
            title = scanned.suggestedTitle
            preset = GameProfile.defaultsFor(scanned.engineKind).preset
            state = if (ImportProblem.NoExecutable in scanned.problems) {
                ImportState.Failed(ImportProblem.NoExecutable)
            } else {
                ImportState.AwaitingConfirm(scanned)
            }
        }
    }

    fun onExePicked(uri: Uri) {
        viewModelScope.launch {
            val file = withContext(Dispatchers.IO) { Paths.resolveDocumentUri(uri) }
            if (file == null || !file.isFile) {
                state = ImportState.Failed(ImportProblem.SourceUnreachable)
                return@launch
            }
            onFolderPicked(file.parentFile?.absolutePath ?: return@launch)
        }
    }

    fun onZipPicked(uri: Uri) {
        viewModelScope.launch {
            state = ImportState.Scanning(0, 0)
            val zipFile = withContext(Dispatchers.IO) { resolveOrCopyZip(uri) }
            if (zipFile == null) {
                state = ImportState.Failed(ImportProblem.SourceUnreachable)
                return@launch
            }
            val scanned = withContext(Dispatchers.IO) { ImportPlanner.planArchive(zipFile) }
            plan = scanned
            title = scanned.suggestedTitle
            // §7.3: Play-after-import defaults off for archives
            // (extraction takes time; the user taps Play when done).
            playAfter = false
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
            val dest = File(
                destParentPath ?: archive.parentFile?.absolutePath ?: ".",
                current.sourceFolder.name,
            )
            // Re-check the ACTUAL destination (§8.5): the planner's
            // DestinationExists only covers the default beside-the-
            // archive location, not a user-chosen parent.
            val destNonEmpty = dest.isDirectory &&
                (dest.listFiles()?.isNotEmpty() == true)
            if (destNonEmpty && !overwriteConfirmed) {
                if (ImportProblem.DestinationExists !in current.problems) {
                    plan = current.copy(
                        problems = current.problems + ImportProblem.DestinationExists,
                    )
                    state = ImportState.AwaitingConfirm(plan!!)
                }
                return
            }
            val intent = Intent(context, ImportService::class.java).apply {
                putExtra(ImportService.EXTRA_ZIP, archive.absolutePath)
                putExtra(ImportService.EXTRA_DEST, dest.absolutePath)
                putExtra(ImportService.EXTRA_OVERWRITE, overwriteConfirmed)
                putExtra(ImportService.EXTRA_TITLE, title)
                putExtra(ImportService.EXTRA_PRESET, preset.label)
                putExtra(
                    ImportService.EXTRA_TITLE_CUSTOMISED,
                    title != current.suggestedTitle,
                )
            }
            ContextCompat.startForegroundService(context, intent)
        } else {
            state = ImportState.Registering
            viewModelScope.launch {
                val exeRel = selectedExeRel ?: current.suggestedExeRel ?: ""
                val exeFile = File(current.sourceFolder, exeRel)
                val sha = try {
                    withContext(Dispatchers.IO) {
                        if (exeFile.isFile) {
                            Hashing.sha256(
                                exeFile,
                                onProgress = { done, total ->
                                    state = ImportState.Scanning(
                                        done.toInt().coerceAtMost(Int.MAX_VALUE),
                                        total.toInt().coerceAtMost(Int.MAX_VALUE),
                                    )
                                },
                                cancelled = scanCancelled,
                            )
                        } else {
                            ""
                        }
                    }
                } catch (e: CancellationException) {
                    state = ImportState.Cancelled
                    return@launch
                }
                val existing = withContext(Dispatchers.IO) { repo.findByExeHash(sha) }
                if (existing != null && !allowDuplicate) {
                    duplicateGameId = existing.id
                    state = ImportState.Failed(
                        ImportProblem.DuplicateHash(existing.id),
                    )
                    return@launch
                }
                val game = withContext(Dispatchers.IO) {
                    repo.registerPlanned(
                        folder = current.sourceFolder,
                        exeRelPath = exeRel,
                        title = title,
                        presetName = preset.label,
                        engineKind = current.engineKind,
                        confidence = current.engineConfidence,
                        sizeBytes = current.totalBytes,
                        sha256 = sha,
                        titleCustomised = title != current.suggestedTitle,
                    )
                }
                state = ImportState.Done(game.id)
            }
        }
    }

    /** Register a second entry for an already-library executable (§8.4). */
    fun registerAnyway() {
        val failed = state as? ImportState.Failed
        val duplicate = failed?.problem as? ImportProblem.DuplicateHash
        val extracted = duplicate?.extractedFolder
        if (extracted != null) {
            // Archive path: extraction already landed in place; keep
            // the folder and register it as a second entry.
            allowDuplicate = true
            state = ImportState.Registering
            viewModelScope.launch {
                val scanned = withContext(Dispatchers.IO) {
                    ImportPlanner.planFolder(File(extracted))
                }
                val game = withContext(Dispatchers.IO) {
                    repo.registerPlanned(
                        folder = File(extracted),
                        exeRelPath = scanned.suggestedExeRel ?: "",
                        title = title.ifBlank { scanned.suggestedTitle },
                        presetName = preset.label,
                        engineKind = scanned.engineKind,
                        confidence = scanned.engineConfidence,
                        sizeBytes = scanned.totalBytes,
                        titleCustomised = title.isNotBlank(),
                    )
                }
                state = ImportState.Done(game.id)
            }
            return
        }
        allowDuplicate = true
        confirm()
    }

    /** Delete an extracted duplicate the user chose not to keep (§8.4). */
    fun discardExtracted() {
        val failed = state as? ImportState.Failed
        val extracted = (failed?.problem as? ImportProblem.DuplicateHash)
            ?.extractedFolder ?: return
        viewModelScope.launch {
            withContext(Dispatchers.IO) { File(extracted).deleteRecursively() }
            reset()
        }
    }

    fun cancel() {
        scanCancelled.set(true)
        scanJob?.cancel()
        context.startService(
            Intent(context, ImportService::class.java).setAction(ImportService.ACTION_CANCEL),
        )
        state = ImportState.Cancelled
    }

    fun reset() {
        plan = null
        selectedExeRel = null
        overwriteConfirmed = false
        allowDuplicate = false
        duplicateGameId = null
        ImportBus.state.value = ImportState.Idle
        state = ImportState.Idle
    }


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
