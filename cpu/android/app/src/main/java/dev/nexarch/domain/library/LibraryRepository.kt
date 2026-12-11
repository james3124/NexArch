package dev.nexarch.domain.library

import dev.nexarch.domain.model.Game
import dev.nexarch.domain.session.GameProfile
import kotlinx.coroutines.flow.Flow
import java.io.File

enum class GameSort { LAST_PLAYED, TITLE, SIZE, RECENTLY_ADDED }

/**
 * Library persistence contract (plan §4.3, §10). Implemented by
 * `data/library/LibraryRepositoryImpl` over Room.
 */
interface LibraryRepository {
    fun observeGames(sort: GameSort): Flow<List<Game>>

    suspend fun game(id: String): Game?

    /**
     * Thin registration (M1): scan-lite the folder for an
     * executable, hash it for dedupe identity, persist the row and
     * create the `.nexarch/` sidecar. Full detection/planning
     * arrives with the import wizard in M2.
     */
    suspend fun registerFolder(folder: File, treeUri: String? = null): Game

    /** Full registration from a planner result (M2 wizard/service):
     *  chosen executable, detected engine, user-confirmed title and
     *  preset. Hash is computed here when [sha256] is empty. */
    suspend fun registerPlanned(
        folder: File,
        exeRelPath: String,
        title: String,
        presetName: String,
        engineKind: dev.nexarch.domain.model.EngineKind,
        confidence: Float,
        sizeBytes: Long,
        sha256: String = "",
        treeUri: String? = null,
    ): Game

    /** Unregister only; game files and sidecar stay on disk. */
    suspend fun remove(gameId: String)

    /** Re-stat every folder/exe and update MISSING/BROKEN states. */
    suspend fun refreshStates()

    /** Per-game profile from the sidecar (defaults when absent). */
    suspend fun profileFor(game: Game): GameProfile

    /** Persist a per-game profile to the sidecar (atomic write). */
    suspend fun saveProfile(game: Game, profile: GameProfile)
}
