package dev.nexarch.ui.details

import dev.nexarch.data.extract.RelocateEngine
import dev.nexarch.domain.library.LibraryRepository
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

/** Details screen state (plan §7.2). */
class GameDetailsViewModel(private val repo: LibraryRepository) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    private val _game = MutableStateFlow<Game?>(null)
    val game: StateFlow<Game?> = _game

    fun load(id: String) {
        scope.launch {
            _game.value = repo.game(id)
        }
    }

    fun remove(id: String, onDone: () -> Unit) {
        scope.launch {
            repo.remove(id)
            onDone()
        }
    }

    private val _relocateState = MutableStateFlow<RelocateUiState>(RelocateUiState.Idle)
    val relocateState: StateFlow<RelocateUiState> = _relocateState
    private val relocateCancelled = AtomicBoolean(false)

    /** Re-point this game at a moved folder (plan §8.9). */
    fun relink(path: String) {
        val current = _game.value ?: return
        scope.launch {
            withContext(Dispatchers.IO) { repo.relinkGame(current.id, File(path)) }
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
        scope.launch(Dispatchers.IO) {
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
        scope.launch(Dispatchers.IO) {
            runCatching { state.oldFolder.deleteRecursively() }
            _relocateState.value = RelocateUiState.Idle
        }
    }

    fun clear() = scope.cancel()
}
