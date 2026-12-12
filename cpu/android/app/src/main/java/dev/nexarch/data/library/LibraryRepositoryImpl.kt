package dev.nexarch.data.library

import dev.nexarch.data.db.GameDao
import dev.nexarch.data.db.PlaySessionDao
import dev.nexarch.data.db.toDomain
import dev.nexarch.data.db.toEntity
import dev.nexarch.domain.model.FAILURE_PROCESS_DIED
import dev.nexarch.data.files.CoverStore
import dev.nexarch.data.files.GameProfileStore
import dev.nexarch.domain.import.EngineDetector
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.library.RelinkAssessment
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState
import dev.nexarch.domain.model.PlaySession
import dev.nexarch.data.settings.Settings
import dev.nexarch.data.settings.SettingsRepository
import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.ProfilePreset
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.withContext
import dev.nexarch.domain.session.TouchLayout
import dev.nexarch.util.Hashing
import org.json.JSONObject
import java.io.File
import java.util.UUID

/**
 * Room-backed library (plan §10). Registration here is the thin M1
 * path: root-level exe scan + hash + sidecar. The full planner,
 * engine detection, and dedupe UX arrive with the import wizard (M2).
 */
class LibraryRepositoryImpl(
    private val dao: GameDao,
    private val sessionsDao: PlaySessionDao,
    private val profileStore: GameProfileStore = GameProfileStore(),
    private val coverStore: CoverStore = CoverStore(),
    private val settingsRepo: SettingsRepository? = null,
) : LibraryRepository {

    override fun observeGames(sort: GameSort): Flow<List<Game>> =
        dao.observeAll().map { entities ->
            val games = entities.map { it.toDomain() }
            when (sort) {
                GameSort.LAST_PLAYED -> games.sortedByDescending { it.lastPlayedAt ?: 0L }
                GameSort.TITLE -> games.sortedBy { it.title.lowercase() }
                GameSort.SIZE -> games.sortedByDescending { it.sizeBytes }
                GameSort.RECENTLY_ADDED -> games.sortedByDescending { it.createdAt }
            }
        }

    override suspend fun game(id: String): Game? = dao.byId(id)?.toDomain()

    override suspend fun registerFolder(folder: File, treeUri: String?): Game =
        withContext(Dispatchers.IO) {
            val exe = pickExecutable(folder)
            val now = System.currentTimeMillis()
            val detection = EngineDetector.detect(folder)
            val preset = GameProfile.defaultsFor(detection.kind).preset
            val game = Game(
                id = UUID.randomUUID().toString(),
                title = folder.name.ifBlank { "Game" },
                engineKind = detection.kind,
                engineConfidence = detection.confidence,
                exeRelPath = exe?.name ?: "",
                folderPath = folder.absolutePath,
                treeUri = treeUri,
                exeSha256 = exe?.let { Hashing.sha256(it) } ?: "",
                sizeBytes = folderSize(folder),
                sizeMeasuredAt = now,
                presetName = preset.label,
                state = when {
                    exe == null -> GameState.BROKEN
                    treeUri != null && settingsRepo?.hasAllFilesAccessNow() == false ->
                        GameState.LINK_ONLY
                    else -> GameState.READY
                },
                createdAt = now,
            )
            dao.upsert(game.toEntity())
            writeSidecarProfile(folder, preset.label, detection.kind)
            runCatching { coverStore.ensureCoverFromIcon(folder, game.exeRelPath) }
            game
        }

    override suspend fun registerPlanned(
        folder: File,
        exeRelPath: String,
        title: String,
        presetName: String,
        engineKind: dev.nexarch.domain.model.EngineKind,
        confidence: Float,
        sizeBytes: Long,
        sha256: String,
        treeUri: String?,
        titleCustomised: Boolean,
    ): Game = withContext(Dispatchers.IO) {
        val exeFile = if (exeRelPath.isNotEmpty()) File(folder, exeRelPath) else null
        val game = Game(
            id = UUID.randomUUID().toString(),
            title = title.ifBlank { folder.name.ifBlank { "Game" } },
            titleCustomised = titleCustomised,
            engineKind = engineKind,
            engineConfidence = confidence,
            exeRelPath = exeRelPath,
            folderPath = folder.absolutePath,
            treeUri = treeUri,
            exeSha256 = sha256.ifEmpty {
                exeFile?.takeIf { it.isFile }?.let { Hashing.sha256(it) } ?: ""
            },
            sizeBytes = sizeBytes,
            sizeMeasuredAt = System.currentTimeMillis(),
            presetName = presetName,
            state = when {
                exeFile == null || !exeFile.isFile -> GameState.BROKEN
                treeUri != null && settingsRepo?.hasAllFilesAccessNow() == false ->
                    GameState.LINK_ONLY
                else -> GameState.READY
            },
            createdAt = System.currentTimeMillis(),
        )
        dao.upsert(game.toEntity())
        writeSidecarProfile(folder, presetName, engineKind)
        runCatching { coverStore.ensureCoverFromIcon(folder, exeRelPath) }
        game
    }

    override suspend fun remove(gameId: String) = dao.delete(gameId)

    /** FK guard: play_sessions.gameId references games(id); a session
     *  whose game was deleted mid-play must degrade to ephemeral
     *  (NULL) instead of throwing SQLiteConstraintException in the
     *  fire-and-forget teardown coroutine (data-review #4). */
    private suspend fun sessionEntityOrNullGame(session: PlaySession): dev.nexarch.data.db.PlaySessionEntity {
        val entity = session.toEntity()
        val gid = entity.gameId ?: return entity
        return if (dao.byId(gid) != null) entity else entity.copy(gameId = null)
    }

    override suspend fun recordSessionStart(session: PlaySession) {
        sessionsDao.upsert(sessionEntityOrNullGame(session))
    }

    override suspend fun recordSessionEnd(session: PlaySession) {
        sessionsDao.upsert(sessionEntityOrNullGame(session))
        if (session.gameId == null) sessionsDao.pruneEphemeral()
        session.gameId?.let { gameId ->
            sessionsDao.pruneForGame(gameId)
            dao.byId(gameId)?.let { entity ->
                dao.upsert(
                    entity.copy(
                        lastPlayedAt = session.endedAt ?: session.startedAt,
                        playCount = entity.playCount + 1,
                    ),
                )
            }
        }
    }

    override suspend fun sessionsForGame(gameId: String): List<PlaySession> =
        sessionsDao.forGame(gameId).map { it.toDomain() }

    override suspend fun recentSessions(limit: Int): List<PlaySession> =
        sessionsDao.recent(limit).map { it.toDomain() }

    override suspend fun closeDanglingSessions() {
        sessionsDao.dangling().forEach { entity ->
            sessionsDao.upsert(
                entity.copy(
                    endedAt = entity.startedAt,
                    failureCode = FAILURE_PROCESS_DIED,
                ),
            )
        }
    }

    override suspend fun gameFolders(): List<File> =
        dao.observeAll().first().map { File(it.folderPath) }

    override suspend fun relinkCheck(gameId: String, folder: File): RelinkAssessment =
        withContext(Dispatchers.IO) {
            val entity = dao.byId(gameId) ?: return@withContext RelinkAssessment.UnknownGame
            if (!folder.isDirectory) return@withContext RelinkAssessment.NoExecutable
            val exe = File(folder, entity.exeRelPath).takeIf { it.isFile }
                ?: pickExecutable(folder)
                ?: return@withContext RelinkAssessment.NoExecutable
            val rel = exe.relativeTo(folder).path.replace(File.separatorChar, '/')
            val sha = Hashing.sha256(exe)
            if (entity.exeSha256.isNotEmpty() && sha == entity.exeSha256) {
                RelinkAssessment.Matched(rel, sha)
            } else if (entity.exeSha256.isEmpty()) {
                RelinkAssessment.Matched(rel, sha)
            } else {
                RelinkAssessment.Mismatch(rel, sha, entity.exeSha256, entity.exeRelPath)
            }
        }

    override suspend fun relinkGame(gameId: String, folder: File, exeRelPath: String?): Game? =
        withContext(Dispatchers.IO) {
            val entity = dao.byId(gameId) ?: return@withContext null
            val exe = (exeRelPath?.let { File(folder, it) }?.takeIf { it.isFile })
                ?: File(folder, entity.exeRelPath).takeIf { it.isFile }
                ?: pickExecutable(folder)
                ?: return@withContext null
            val rel = exe.relativeTo(folder).path.replace(File.separatorChar, '/')
            // Carry the old sidecar (profile.json + cover) to the new
            // folder so a moved game keeps its tuning (§8.9).
            val oldSidecar = File(entity.folderPath, GameProfileStore.SIDECAR_DIR)
            val newSidecar = File(folder, GameProfileStore.SIDECAR_DIR)
            // Canonical compare (data-review #8): alias paths to the
            // same directory (/sdcard vs /storage/emulated/0) must not
            // pass the guard and self-truncate via copyTo(overwrite).
            if (oldSidecar.isDirectory &&
                oldSidecar.canonicalPath != newSidecar.canonicalPath
            ) {
                runCatching {
                    newSidecar.mkdirs()
                    File(oldSidecar, GameProfileStore.PROFILE_FILE).takeIf { it.isFile }
                        ?.copyTo(File(newSidecar, GameProfileStore.PROFILE_FILE), overwrite = true)
                    File(oldSidecar, CoverStore.COVER_FILE).takeIf { it.isFile }
                        ?.copyTo(File(newSidecar, CoverStore.COVER_FILE), overwrite = true)
                }
            }
            val updated = entity.copy(
                folderPath = folder.absolutePath,
                folderLabel = folder.name,
                treeUri = null,
                exeRelPath = rel,
                exeSha256 = Hashing.sha256(exe),
                sizeBytes = folderSize(folder),
                sizeMeasuredAt = System.currentTimeMillis(),
                state = GameState.READY.name,
            )
            dao.upsert(updated)
            updated.toDomain()
        }

    override suspend fun relocateGame(gameId: String, newFolder: File): Game? =
        withContext(Dispatchers.IO) {
            val entity = dao.byId(gameId) ?: return@withContext null
            val exe = File(newFolder, entity.exeRelPath)
            if (!exe.isFile) return@withContext null
            if (entity.exeSha256.isNotEmpty() && Hashing.sha256(exe) != entity.exeSha256) {
                return@withContext null
            }
            val updated = entity.copy(
                folderPath = newFolder.absolutePath,
                folderLabel = newFolder.name,
                treeUri = null,
                state = GameState.READY.name,
            )
            dao.upsert(updated)
            updated.toDomain()
        }

    override suspend fun findByExeHash(sha256: String): Game? {
        if (sha256.isEmpty()) return null
        val id = dao.idByExeHash(sha256) ?: return null
        return dao.byId(id)?.toDomain()
    }

    override suspend fun findByFolderPath(folderPath: String): List<Game> =
        dao.byFolderPath(folderPath).map { it.toDomain() }

    override suspend fun ensureSidecars() {
        withContext(Dispatchers.IO) {
            dao.observeAll().first().forEach { entity ->
                val folder = File(entity.folderPath)
                if (!folder.isDirectory) return@forEach
                // logs/ is created lazily at first play; make sure the
                // sidecar root itself exists so profile writes and the
                // §8.2 crash-between-row-and-sidecar case reconcile.
                runCatching {
                    val sidecar = File(folder, GameProfileStore.SIDECAR_DIR)
                    sidecar.mkdirs()
                    if (!profileStore.profileFile(folder).isFile) {
                        val engine = runCatching {
                            EngineKind.valueOf(entity.engineKind)
                        }.getOrDefault(EngineKind.UNKNOWN)
                        writeSidecarProfile(folder, entity.presetName, engine)
                    }
                }
            }
        }
    }

    override suspend fun profileFor(game: Game): GameProfile =
        withContext(Dispatchers.IO) {
            profileStore.read(File(game.folderPath), game.engineKind)
        }

    override suspend fun saveProfile(game: Game, profile: GameProfile) {
        withContext(Dispatchers.IO) {
            profileStore.write(File(game.folderPath), profile)
            // Keep the row's preset label in sync for library display.
            dao.byId(game.id)?.let { entity ->
                dao.upsert(entity.copy(presetName = profile.preset.label))
            }
        }
    }

    override suspend fun refreshStates() {
        withContext(Dispatchers.IO) {
            val allFiles = settingsRepo?.hasAllFilesAccessNow() ?: true
            val now = System.currentTimeMillis()
            dao.observeAll().first().forEach { entity ->
                val folder = File(entity.folderPath)
                var updated = entity
                val newState = when {
                    !folder.isDirectory -> GameState.MISSING
                    entity.exeRelPath.isEmpty() ||
                        !File(folder, entity.exeRelPath).isFile -> GameState.BROKEN
                    entity.treeUri != null && !allFiles -> GameState.LINK_ONLY
                    else -> GameState.READY
                }
                if (newState.name != entity.state) {
                    updated = updated.copy(state = newState.name)
                }
                // §8.8: re-measure sizes stale by more than 7 days.
                if (folder.isDirectory &&
                    now - entity.sizeMeasuredAt > 7L * 86_400_000L
                ) {
                    updated = updated.copy(
                        sizeBytes = folderSize(folder),
                        sizeMeasuredAt = now,
                    )
                }
                if (updated != entity) dao.upsert(updated)
            }
        }
    }

    /** Root-level `.exe`, helper/installer names ranked last (full
     *  ranking arrives with the M2 planner). */
    private fun pickExecutable(folder: File): File? {
        val exes = folder.listFiles()
            ?.filter { it.isFile && it.name.endsWith(".exe", ignoreCase = true) }
            ?: return null
        if (exes.isEmpty()) return null
        val helpers = setOf("unins", "setup", "install", "vcredist", "dxsetup")
        return exes.sortedWith(
            compareBy<File> { file ->
                val stem = file.nameWithoutExtension.lowercase()
                if (helpers.any { stem.startsWith(it) }) 1 else 0
            }.thenBy { it.name.lowercase() },
        ).first()
    }

    private fun folderSize(folder: File): Long {
        // Real cap (data-review #15): return@forEach only skipped one
        // element; break the walk once the entry budget is spent.
        var total = 0L
        var entries = 0
        for (file in folder.walkTopDown()) {
            if (file.isFile) {
                total += file.length()
                if (++entries >= 50_000) break
            }
        }
        return total
    }

    private suspend fun writeSidecarProfile(
        folder: File,
        presetName: String = "Medium",
        engine: EngineKind = EngineKind.UNKNOWN,
    ) {
        runCatching {
            val globals = settingsRepo?.current() ?: Settings.DEFAULT
            val preset = ProfilePreset.entries.firstOrNull {
                it.label.equals(presetName, ignoreCase = true)
            } ?: globals.defaultPreset
            val engineDefaults = GameProfile.defaultsFor(engine)
            val profile = engineDefaults.copy(
                preset = preset,
                stepBudget = preset.stepsPerFrame,
                resolutionScale = globals.resolutionScale,
                // §15.2 engine defaults win over the global input
                // mode when the engine is known (Unity = Relative).
                inputMode = if (engine == EngineKind.UNKNOWN) {
                    globals.inputModeDefault
                } else {
                    engineDefaults.inputMode
                },
                touchLayout = TouchLayout.defaultsFor(engine).toJson(),
                audioEnabled = globals.audioEnabled,
            )
            profileStore.write(folder, profile)
        }
    }
}
