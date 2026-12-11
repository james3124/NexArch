package dev.nexarch.data.db

import androidx.room.ColumnInfo
import androidx.room.Entity
import androidx.room.Index
import androidx.room.PrimaryKey
import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState

/** Room row for one library game (plan §10.1, Appendix A.3). */
@Entity(
    tableName = "games",
    indices = [
        Index(value = ["exeSha256"], name = "idx_games_exeSha"),
        Index(value = ["folderPath"], name = "idx_games_folder"),
        Index(value = ["lastPlayedAt"], name = "idx_games_lastplayed"),
    ],
)
data class GameEntity(
    @PrimaryKey val id: String,
    val title: String,
    val titleCustomised: Boolean,
    val engineKind: String,
    val engineConfidence: Float,
    val exeRelPath: String,
    val folderPath: String,
    @ColumnInfo(defaultValue = "''") val folderLabel: String,
    val treeUri: String?,
    val exeSha256: String,
    val sizeBytes: Long,
    val sizeMeasuredAt: Long,
    val presetName: String,
    val state: String,
    val createdAt: Long,
    val lastPlayedAt: Long?,
    val playCount: Int,
)

fun GameEntity.toDomain(): Game = Game(
    id = id,
    title = title,
    titleCustomised = titleCustomised,
    engineKind = runCatching { EngineKind.valueOf(engineKind) }.getOrDefault(EngineKind.UNKNOWN),
    engineConfidence = engineConfidence,
    exeRelPath = exeRelPath,
    folderPath = folderPath,
    treeUri = treeUri,
    exeSha256 = exeSha256,
    sizeBytes = sizeBytes,
    sizeMeasuredAt = sizeMeasuredAt,
    presetName = presetName,
    state = runCatching { GameState.valueOf(state) }.getOrDefault(GameState.READY),
    createdAt = createdAt,
    lastPlayedAt = lastPlayedAt,
    playCount = playCount,
)

fun Game.toEntity(): GameEntity = GameEntity(
    id = id,
    title = title,
    titleCustomised = titleCustomised,
    engineKind = engineKind.name,
    engineConfidence = engineConfidence,
    exeRelPath = exeRelPath,
    folderPath = folderPath,
    folderLabel = folderLabel,
    treeUri = treeUri,
    exeSha256 = exeSha256,
    sizeBytes = sizeBytes,
    sizeMeasuredAt = if (sizeMeasuredAt > 0) sizeMeasuredAt else System.currentTimeMillis(),
    presetName = presetName,
    state = state.name,
    createdAt = createdAt,
    lastPlayedAt = lastPlayedAt,
    playCount = playCount,
)
