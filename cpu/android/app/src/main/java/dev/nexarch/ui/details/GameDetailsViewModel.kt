package dev.nexarch.ui.details

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope

import dev.nexarch.data.extract.RelocateEngine
import dev.nexarch.domain.import.ImportCandidate
import dev.nexarch.domain.import.ImportPlanner
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.library.RelinkAssessment
import dev.nexarch.domain.model.Game
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/** Relocate flow state for the details screen (M7, plan §8.7). */
sealed interface RelocateUiState {
    data object Idle : RelocateUiState
    data class Running(val bytesDone: Long, val bytesTotal: Long) : RelocateUiState
    data class Failed(val message: String) : RelocateUiState
    data class AwaitingDeleteConfirm(val newFolder: File, val oldFolder: File) : RelocateUiState
}

/** Re-link flow state (plan §8.9): hash-match one-tap confirm,
 *  mismatch needs an explicit choice, BROKEN picks an exe in place. */
sealed interface RelinkUiState {
    data object Idle : RelinkUiState
    data class AwaitingMatch(val folder: File, val exeRelPath: String) : RelinkUiState
    data class AwaitingMismatch(
        val folder: File,
        val exeRelPath: String,
        val storedExeRelPath: String,
    ) : RelinkUiState
    data class NoExecutable(val folder: File) : RelinkUiState
    data class ChooseExe(val folder: File, val candidates: List<ImportCandidate>) : RelinkUiState
}

/** Details screen state (plan §7.2). */
class GameDetailsViewModel(private val repo: LibraryRepository) : ViewModel() {

    private val _game = MutableStateFlow<Game?>(null)
    val game: StateFlow<Game?> = _game

    private val _sessionCount = MutableStateFlow(0)
    val sessionCount: StateFlow<Int> = _sessionCount

    /** True once a load definitively found no such game (details M-Low). */
    private val _loadFailed = MutableStateFlow(false)
    val loadFailed: StateFlow<Boolean> = _loadFailed

    // Picker results arriving before load() populated _game are kept
    // here and consumed at the end of load() (details-audit Medium).
    @Volatile
    private var pendingRelinkPath: String? = null

    @Volatile
    private var pendingRelocatePath: String? = null

    private val relinkGeneration = AtomicInteger(0)
    private val busyRemove = AtomicBoolean(false)
    private val busyDelete = AtomicBoolean(false)
    private val busyRelocate = AtomicBoolean(false)

    fun load(id: String) {
        viewModelScope.launch {
            // Details-open recheck (§2.2.1): folder/exe stat sweep so
            // Missing/Broken banners are current, not last launch's.
            runCatching { repo.refreshStates() }
            val loaded = runCatching { repo.game(id) }.getOrNull()
            _game.value = loaded
            _loadFailed.value = loaded == null
            _sessionCount.value = runCatching { repo.sessionsForGame(id).size }
                .getOrDefault(0)
            if (loaded != null) {
                pendingRelinkPath?.let { path ->
                    pendingRelinkPath = null
                    relink(path)
                }
                pendingRelocatePath?.let { path ->
                    pendingRelocatePath = null
                    relocate(path)
                }
            }
        }
    }

    fun remove(id: String, onDone: () -> Unit) {
        if (!busyRemove.compareAndSet(false, true)) return
        viewModelScope.launch {
            try {
                repo.remove(id)
                onDone()
            } catch (e: Exception) {
                _deleteBlocked.value = "Couldn't remove the library entry: ${e.message}"
            } finally {
                busyRemove.set(false)
            }
        }
    }

    /** Guarded delete-files removal (plan §10.4): only the registered
     *  folder, only when it still contains the registered exe and
     *  does not contain another library game's folder. */
    private val _deleteBlocked = MutableStateFlow<String?>(null)
    val deleteBlocked: kotlinx.coroutines.flow.StateFlow<String?> = _deleteBlocked

    fun clearDeleteBlocked() {
        _deleteBlocked.value = null
    }

    fun deleteGameFiles(onDone: () -> Unit) {
        val current = _game.value ?: return
        if (!busyDelete.compareAndSet(false, true)) return
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val folder = File(current.folderPath).canonicalFile
                val exe = File(folder, current.exeRelPath)
                // Overlap check by IDENTITY, not path-filtered folders
                // (details-audit High): filtering out equal paths first
                // made the same-folder overlap branch unreachable, so
                // deleting game A wiped game B sharing the folder.
                val others = runCatching {
                    repo.observeGames(dev.nexarch.domain.library.GameSort.TITLE).first()
                }.getOrDefault(emptyList())
                    .filter { it.id != current.id }
                    .map { File(it.folderPath).canonicalFile }
                val storageRoot = folder.absolutePath == "/" ||
                    folder.absolutePath == "/storage" ||
                    folder.absolutePath == "/storage/emulated" ||
                    folder.absolutePath == "/storage/emulated/0" ||
                    (folder.absolutePath.startsWith("/storage/") &&
                        folder.absolutePath.count { it == '/' } <= 2)
                val overlapsOther = others.any { other ->
                    other.absolutePath == folder.absolutePath ||
                        other.absolutePath.startsWith(folder.absolutePath + File.separator) ||
                        folder.absolutePath.startsWith(other.absolutePath + File.separator)
                }
                val exeHashOk = current.exeSha256.isEmpty() || runCatching {
                    exe.isFile && dev.nexarch.util.Hashing.sha256(exe) == current.exeSha256
                }.getOrDefault(false)
                val blockedReason = when {
                    storageRoot ->
                        "That folder looks like a storage root — files were left untouched."
                    overlapsOther ->
                        "This folder overlaps another library game — files were left untouched."
                    !exe.isFile ->
                        "Executable not found there anymore — files were left untouched."
                    !exeHashOk ->
                        "Executable changed since import — files were left untouched."
                    else -> null
                }
                if (blockedReason != null) {
                    _deleteBlocked.value = blockedReason
                    return@launch
                }
                // Checked deletion (details-audit Medium-High): never
                // remove the entry after a partial/failed delete.
                val deleted = runCatching { folder.deleteRecursively() }
                    .getOrDefault(false)
                if (!deleted || folder.exists()) {
                    _deleteBlocked.value =
                        "Some game files couldn't be deleted — the library entry was kept."
                    return@launch
                }
                repo.remove(current.id)
                withContext(Dispatchers.Main) { onDone() }
            } catch (e: Exception) {
                _deleteBlocked.value = "Couldn't delete game files: ${e.message}"
            } finally {
                busyDelete.set(false)
            }
        }
    }

    private val _relocateState = MutableStateFlow<RelocateUiState>(RelocateUiState.Idle)
    val relocateState: StateFlow<RelocateUiState> = _relocateState
    private val relocateCancelled = AtomicBoolean(false)

    private val _relinkState = MutableStateFlow<RelinkUiState>(RelinkUiState.Idle)
    val relinkState: StateFlow<RelinkUiState> = _relinkState

    /** Folder picked for re-link: assess by exe hash first (§8.9) —
     *  a match is one tap, a mismatch needs explicit confirmation.
     *  Generation-guarded (details-audit Medium): a second pick
     *  supersedes the first assessment; stale results never win. */
    fun relink(path: String) {
        val current = _game.value
        if (current == null) {
            // Picker result beat load() (process-death restore): hold
            // it and consume at the end of load(), don't drop it.
            pendingRelinkPath = path
            return
        }
        val folder = File(path)
        val generation = relinkGeneration.incrementAndGet()
        viewModelScope.launch {
            val assessment = runCatching {
                withContext(Dispatchers.IO) { repo.relinkCheck(current.id, folder) }
            }.getOrNull()
            if (generation != relinkGeneration.get()) return@launch
            when (assessment) {
                is RelinkAssessment.Matched ->
                    _relinkState.value = RelinkUiState.AwaitingMatch(folder, assessment.exeRelPath)
                is RelinkAssessment.Mismatch ->
                    _relinkState.value = RelinkUiState.AwaitingMismatch(
                        folder, assessment.exeRelPath, assessment.storedExeRelPath,
                    )
                RelinkAssessment.NoExecutable ->
                    _relinkState.value = RelinkUiState.NoExecutable(folder)
                else -> _relinkState.value = RelinkUiState.Idle
            }
        }
    }

    fun confirmRelink() {
        val current = _game.value ?: return
        val (folder, rel) = when (val state = _relinkState.value) {
            is RelinkUiState.AwaitingMatch -> state.folder to state.exeRelPath
            is RelinkUiState.AwaitingMismatch -> state.folder to state.exeRelPath
            else -> return
        }
        _relinkState.value = RelinkUiState.Idle
        viewModelScope.launch {
            runCatching {
                withContext(Dispatchers.IO) { repo.relinkGame(current.id, folder, rel) }
            }.onFailure { error ->
                _deleteBlocked.value = "Re-link failed: ${error.message}"
            }
            load(current.id)
        }
    }

    fun cancelRelink() {
        _relinkState.value = RelinkUiState.Idle
    }

    /** BROKEN entry: list the folder's executables to choose from (§7.2). */
    fun chooseExecutable() {
        val current = _game.value ?: return
        val folder = File(current.folderPath)
        viewModelScope.launch {
            val candidates = runCatching {
                withContext(Dispatchers.IO) {
                    ImportPlanner.planFolder(folder).candidates
                }
            }.onFailure { error ->
                _deleteBlocked.value = "Couldn't scan the folder: ${error.message}"
            }.getOrDefault(emptyList())
            _relinkState.value = RelinkUiState.ChooseExe(folder, candidates)
        }
    }

    fun relinkToExe(folder: File, exeRelPath: String) {
        val current = _game.value ?: return
        _relinkState.value = RelinkUiState.Idle
        viewModelScope.launch {
            runCatching {
                withContext(Dispatchers.IO) { repo.relinkGame(current.id, folder, exeRelPath) }
            }.onFailure { error ->
                _deleteBlocked.value = "Re-link failed: ${error.message}"
            }
            load(current.id)
        }
    }

    /** Copy the game folder under [destParentPath], verify, re-point. */
    fun relocate(destParentPath: String) {
        val current = _game.value
        if (current == null) {
            pendingRelocatePath = destParentPath
            return
        }
        if (!busyRelocate.compareAndSet(false, true)) return
        val oldFolder = File(current.folderPath)
        val dest = File(File(destParentPath), oldFolder.name)
        // Self-nesting guard (details-audit High): relocating into a
        // subfolder of the original makes the later "delete original"
        // destroy the live relocated copy. Reject up front.
        val destInsideSource = runCatching {
            val destCanon = dest.canonicalPath
            val oldCanon = oldFolder.canonicalPath
            destCanon == oldCanon ||
                destCanon.startsWith(oldCanon + File.separator)
        }.getOrDefault(false)
        if (destInsideSource) {
            busyRelocate.set(false)
            _relocateState.value = RelocateUiState.Failed(
                "Choose a folder outside the current game folder.",
            )
            return
        }
        relocateCancelled.set(false)
        _relocateState.value = RelocateUiState.Running(0, 0)
        viewModelScope.launch(Dispatchers.IO) {
            try {
                RelocateEngine().copy(oldFolder, dest, relocateCancelled) { done, total ->
                    _relocateState.value = RelocateUiState.Running(done, total)
                }
                val moved = repo.relocateGame(current.id, dest)
                if (moved != null) {
                    _relocateState.value =
                        RelocateUiState.AwaitingDeleteConfirm(dest, oldFolder)
                    load(current.id)
                } else {
                    // Hash verify failed: remove the orphan copy so
                    // the entry keeps pointing at the intact original
                    // with no stray duplicate folder left behind (§8.7).
                    runCatching { dest.deleteRecursively() }
                    _relocateState.value = RelocateUiState.Failed(
                        "The moved files didn't verify against the library record. Nothing was changed.",
                    )
                }
            } catch (e: Exception) {
                // If the copy already renamed into place but a later
                // step threw, don't strand a full duplicate: remove
                // dest while the entry still points at the original.
                if (dest.exists() &&
                    repo.game(current.id)?.folderPath == oldFolder.absolutePath
                ) {
                    runCatching { dest.deleteRecursively() }
                }
                _relocateState.value = RelocateUiState.Failed(
                    if (relocateCancelled.get()) "Move cancelled." else e.message ?: "Move failed",
                )
            } finally {
                busyRelocate.set(false)
            }
        }
    }

    fun cancelRelocate() {
        relocateCancelled.set(true)
    }

    fun keepBothFolders() {
        _relocateState.value = RelocateUiState.Idle
    }

    fun deleteOriginalFolder() {
        val state = _relocateState.value as? RelocateUiState.AwaitingDeleteConfirm ?: return
        // Belt-and-braces (details-audit High): never delete a folder
        // that contains (or is) the game's current live location.
        val livePath = _game.value?.folderPath
        val liveInsideOld = livePath != null && runCatching {
            val liveCanon = File(livePath).canonicalPath
            val oldCanon = state.oldFolder.canonicalPath
            liveCanon == oldCanon ||
                liveCanon.startsWith(oldCanon + File.separator)
        }.getOrDefault(false)
        _relocateState.value = RelocateUiState.Idle
        if (liveInsideOld) {
            _deleteBlocked.value =
                "Original folder kept: the game now lives inside it."
            return
        }
        viewModelScope.launch(Dispatchers.IO) {
            val deleted = runCatching { state.oldFolder.deleteRecursively() }
                .getOrDefault(false)
            if (!deleted || state.oldFolder.exists()) {
                _deleteBlocked.value =
                    "Original folder couldn't be fully deleted — check it manually."
            }
        }
    }

}
