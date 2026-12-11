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
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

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

    fun load(id: String) {
        viewModelScope.launch {
            // Details-open recheck (§2.2.1): folder/exe stat sweep so
            // Missing/Broken banners are current, not last launch's.
            runCatching { repo.refreshStates() }
            _game.value = repo.game(id)
            _sessionCount.value = runCatching { repo.sessionsForGame(id).size }
                .getOrDefault(0)
        }
    }

    fun remove(id: String, onDone: () -> Unit) {
        viewModelScope.launch {
            repo.remove(id)
            onDone()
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
        viewModelScope.launch(Dispatchers.IO) {
            val folder = File(current.folderPath).canonicalFile
            val exe = File(folder, current.exeRelPath)
            val others = repo.gameFolders()
                .map { it.canonicalFile }
                .filter { it.absolutePath != folder.absolutePath }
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
            val blockedReason = when {
                storageRoot ->
                    "That folder looks like a storage root — files were left untouched."
                overlapsOther ->
                    "This folder overlaps another library game — files were left untouched."
                !exe.isFile ->
                    "Executable not found there anymore — files were left untouched."
                current.exeSha256.isNotEmpty() &&
                    dev.nexarch.util.Hashing.sha256(exe) != current.exeSha256 ->
                    "Executable changed since import — files were left untouched."
                else -> null
            }
            if (blockedReason != null) {
                _deleteBlocked.value = blockedReason
                return@launch
            }
            folder.deleteRecursively()
            repo.remove(current.id)
            withContext(Dispatchers.Main) { onDone() }
        }
    }

    private val _relocateState = MutableStateFlow<RelocateUiState>(RelocateUiState.Idle)
    val relocateState: StateFlow<RelocateUiState> = _relocateState
    private val relocateCancelled = AtomicBoolean(false)

    private val _relinkState = MutableStateFlow<RelinkUiState>(RelinkUiState.Idle)
    val relinkState: StateFlow<RelinkUiState> = _relinkState

    /** Folder picked for re-link: assess by exe hash first (§8.9) —
     *  a match is one tap, a mismatch needs explicit confirmation. */
    fun relink(path: String) {
        val current = _game.value ?: return
        val folder = File(path)
        viewModelScope.launch {
            when (val assessment = withContext(Dispatchers.IO) {
                repo.relinkCheck(current.id, folder)
            }) {
                is RelinkAssessment.Matched ->
                    _relinkState.value = RelinkUiState.AwaitingMatch(folder, assessment.exeRelPath)
                is RelinkAssessment.Mismatch ->
                    _relinkState.value = RelinkUiState.AwaitingMismatch(
                        folder, assessment.exeRelPath, assessment.storedExeRelPath,
                    )
                RelinkAssessment.NoExecutable ->
                    _relinkState.value = RelinkUiState.NoExecutable(folder)
                RelinkAssessment.UnknownGame ->
                    _relinkState.value = RelinkUiState.Idle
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
            withContext(Dispatchers.IO) { repo.relinkGame(current.id, folder, rel) }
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
            val candidates = withContext(Dispatchers.IO) {
                ImportPlanner.planFolder(folder).candidates
            }
            _relinkState.value = RelinkUiState.ChooseExe(folder, candidates)
        }
    }

    fun relinkToExe(folder: File, exeRelPath: String) {
        val current = _game.value ?: return
        _relinkState.value = RelinkUiState.Idle
        viewModelScope.launch {
            withContext(Dispatchers.IO) { repo.relinkGame(current.id, folder, exeRelPath) }
            load(current.id)
        }
    }

    /** Copy the game folder under [destParentPath], verify, re-point. */
    fun relocate(destParentPath: String) {
        val current = _game.value ?: return
        val oldFolder = File(current.folderPath)
        val dest = File(File(destParentPath), oldFolder.name)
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
                _relocateState.value = RelocateUiState.Failed(
                    if (relocateCancelled.get()) "Move cancelled." else e.message ?: "Move failed",
                )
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
        viewModelScope.launch(Dispatchers.IO) {
            runCatching { state.oldFolder.deleteRecursively() }
            _relocateState.value = RelocateUiState.Idle
        }
    }

}
