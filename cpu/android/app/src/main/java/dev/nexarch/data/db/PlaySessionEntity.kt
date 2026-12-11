package dev.nexarch.data.db

import androidx.room.Dao
import androidx.room.Entity
import androidx.room.ForeignKey
import androidx.room.Index
import androidx.room.Insert
import androidx.room.OnConflictStrategy
import androidx.room.PrimaryKey
import androidx.room.Query
import dev.nexarch.domain.model.PlaySession

/** Room row for one launch (plan §10.2, Appendix A.3). */
@Entity(
    tableName = "play_sessions",
    indices = [Index(value = ["gameId", "startedAt"], name = "idx_sessions_game")],
    foreignKeys = [ForeignKey(
        entity = GameEntity::class,
        parentColumns = ["id"],
        childColumns = ["gameId"],
        onDelete = ForeignKey.SET_NULL,
    )],
)
data class PlaySessionEntity(
    @PrimaryKey val id: String,
    val gameId: String?,
    val startedAt: Long,
    val endedAt: Long?,
    val exitCode: Int?,
    val presented: Boolean,
    val framesPresented: Long,
    val stepsExecuted: Long,
    val apiCalls: Long,
    val profileSnapshot: String,
    val failureCode: Int?,
    val ephemeral: Boolean,
)

fun PlaySessionEntity.toDomain(): PlaySession = PlaySession(
    id = id,
    gameId = gameId,
    startedAt = startedAt,
    endedAt = endedAt,
    exitCode = exitCode,
    presented = presented,
    framesPresented = framesPresented,
    stepsExecuted = stepsExecuted,
    apiCalls = apiCalls,
    profileSnapshot = profileSnapshot,
    failureCode = failureCode,
    ephemeral = ephemeral,
)

fun PlaySession.toEntity(): PlaySessionEntity = PlaySessionEntity(
    id = id,
    gameId = gameId,
    startedAt = startedAt,
    endedAt = endedAt,
    exitCode = exitCode,
    presented = presented,
    framesPresented = framesPresented,
    stepsExecuted = stepsExecuted,
    apiCalls = apiCalls,
    profileSnapshot = profileSnapshot,
    failureCode = failureCode,
    ephemeral = ephemeral,
)

@Dao
interface PlaySessionDao {
    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun upsert(session: PlaySessionEntity)

    @Query("SELECT * FROM play_sessions WHERE gameId = :gameId ORDER BY startedAt DESC LIMIT :limit")
    suspend fun forGame(gameId: String, limit: Int = 100): List<PlaySessionEntity>

    @Query("SELECT * FROM play_sessions ORDER BY startedAt DESC LIMIT :limit")
    suspend fun recent(limit: Int = 50): List<PlaySessionEntity>

    @Query("SELECT * FROM play_sessions WHERE endedAt IS NULL")
    suspend fun dangling(): List<PlaySessionEntity>

    @Query(
        "DELETE FROM play_sessions WHERE gameId = :gameId AND id NOT IN " +
            "(SELECT id FROM play_sessions WHERE gameId = :gameId ORDER BY startedAt DESC LIMIT :keep)",
    )
    suspend fun pruneForGame(gameId: String, keep: Int = 500)

    /** Ephemeral rows carry no game to prune by; cap them globally. */
    @Query(
        "DELETE FROM play_sessions WHERE gameId IS NULL AND id NOT IN " +
            "(SELECT id FROM play_sessions WHERE gameId IS NULL ORDER BY startedAt DESC LIMIT :keep)",
    )
    suspend fun pruneEphemeral(keep: Int = 500)
}
