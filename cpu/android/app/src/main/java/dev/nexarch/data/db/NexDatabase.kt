package dev.nexarch.data.db

import android.content.Context
import androidx.room.Database
import androidx.room.Room
import androidx.room.RoomDatabase
import androidx.room.migration.Migration
import androidx.sqlite.db.SupportSQLiteDatabase

@Database(
    entities = [GameEntity::class, PlaySessionEntity::class],
    version = 3,
    // exportSchema stays false: Room 2.7.2's KSP2 processor reads an
    // (empty) schema bundle at Database.exportSchema and dies with
    // JsonDecodingException/EOF in CI (verified on 778be71 + BOM fix).
    // Migrations are manual (below) and no schema JSONs are committed;
    // re-enable once a generated 3.json can be committed from a green
    // build. See docs/kotlin_shell_plan.md §10.5.
    exportSchema = false,
)
abstract class NexDatabase : RoomDatabase() {
    abstract fun gameDao(): GameDao
    abstract fun playSessionDao(): PlaySessionDao

    companion object {
        /**
         * v1 → v2 (M4): `play_sessions` table appears. Manual
         * (not AutoMigration) because the schema JSONs were never
         * committed, which AutoMigration requires at compile time.
         */
        val MIGRATION_1_2 = object : Migration(1, 2) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL(
                    "CREATE TABLE IF NOT EXISTS `play_sessions` (" +
                        "`id` TEXT NOT NULL, `gameId` TEXT, `startedAt` INTEGER NOT NULL, " +
                        "`endedAt` INTEGER, `exitCode` INTEGER, `presented` INTEGER NOT NULL, " +
                        "`framesPresented` INTEGER NOT NULL, `stepsExecuted` INTEGER NOT NULL, " +
                        "`apiCalls` INTEGER NOT NULL, `profileSnapshot` TEXT NOT NULL, " +
                        "`failureCode` INTEGER, `ephemeral` INTEGER NOT NULL, " +
                        "PRIMARY KEY(`id`))",
                )
                db.execSQL(
                    "CREATE INDEX IF NOT EXISTS index_play_sessions_gameId " +
                        "ON play_sessions(gameId)",
                )
                db.execSQL(
                    "CREATE INDEX IF NOT EXISTS index_play_sessions_startedAt " +
                        "ON play_sessions(startedAt)",
                )
            }
        }

        /**
         * v2 → v3 (plan Appendix A.3 alignment): `games.folderLabel`
         * column, named indices from A.3, composite
         * `idx_sessions_game(gameId, startedAt)`, and the
         * `play_sessions.gameId → games.id ON DELETE SET NULL`
         * foreign key. The sessions table is rebuilt because SQLite
         * cannot add a foreign key in place; orphaned gameIds are
         * nulled first so the copy satisfies the new FK.
         */
        val MIGRATION_2_3 = object : Migration(2, 3) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL(
                    "ALTER TABLE games ADD COLUMN folderLabel TEXT NOT NULL DEFAULT ''",
                )
                db.execSQL("DROP INDEX IF EXISTS index_games_exeSha256")
                db.execSQL("DROP INDEX IF EXISTS index_games_folderPath")
                db.execSQL("DROP INDEX IF EXISTS index_games_lastPlayedAt")
                db.execSQL(
                    "CREATE INDEX IF NOT EXISTS idx_games_exeSha ON games(exeSha256)",
                )
                db.execSQL(
                    "CREATE INDEX IF NOT EXISTS idx_games_folder ON games(folderPath)",
                )
                db.execSQL(
                    "CREATE INDEX IF NOT EXISTS idx_games_lastplayed ON games(lastPlayedAt)",
                )
                db.execSQL(
                    "UPDATE play_sessions SET gameId = NULL WHERE gameId IS NOT NULL " +
                        "AND gameId NOT IN (SELECT id FROM games)",
                )
                db.execSQL(
                    "CREATE TABLE IF NOT EXISTS `play_sessions_new` (" +
                        "`id` TEXT NOT NULL, `gameId` TEXT, `startedAt` INTEGER NOT NULL, " +
                        "`endedAt` INTEGER, `exitCode` INTEGER, `presented` INTEGER NOT NULL, " +
                        "`framesPresented` INTEGER NOT NULL, `stepsExecuted` INTEGER NOT NULL, " +
                        "`apiCalls` INTEGER NOT NULL, `profileSnapshot` TEXT NOT NULL, " +
                        "`failureCode` INTEGER, `ephemeral` INTEGER NOT NULL, " +
                        "PRIMARY KEY(`id`), " +
                        "FOREIGN KEY(`gameId`) REFERENCES `games`(`id`) " +
                        "ON UPDATE NO ACTION ON DELETE SET NULL)",
                )
                db.execSQL(
                    "INSERT INTO `play_sessions_new` (`id`, `gameId`, `startedAt`, `endedAt`, " +
                        "`exitCode`, `presented`, `framesPresented`, `stepsExecuted`, `apiCalls`, " +
                        "`profileSnapshot`, `failureCode`, `ephemeral`) " +
                        "SELECT `id`, `gameId`, `startedAt`, `endedAt`, `exitCode`, `presented`, " +
                        "`framesPresented`, `stepsExecuted`, `apiCalls`, `profileSnapshot`, " +
                        "`failureCode`, `ephemeral` FROM `play_sessions`",
                )
                db.execSQL("DROP TABLE `play_sessions`")
                db.execSQL("ALTER TABLE `play_sessions_new` RENAME TO `play_sessions`")
                db.execSQL(
                    "CREATE INDEX IF NOT EXISTS idx_sessions_game " +
                        "ON play_sessions(gameId, startedAt)",
                )
            }
        }

        @Volatile
        private var instance: NexDatabase? = null

        fun get(context: Context): NexDatabase =
            instance ?: synchronized(this) {
                instance ?: Room.databaseBuilder(
                    context.applicationContext,
                    NexDatabase::class.java,
                    "nexarch.db",
                ).addMigrations(MIGRATION_1_2, MIGRATION_2_3).build().also { instance = it }
            }
    }
}
