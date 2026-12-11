package dev.nexarch.data.db

import android.content.Context
import androidx.room.Database
import androidx.room.Room
import androidx.room.RoomDatabase
import androidx.room.migration.AutoMigration

@Database(
    entities = [GameEntity::class, PlaySessionEntity::class],
    version = 2,
    exportSchema = true,
    autoMigrations = [AutoMigration(from = 1, to = 2)],
)
abstract class NexDatabase : RoomDatabase() {
    abstract fun gameDao(): GameDao
    abstract fun playSessionDao(): PlaySessionDao

    companion object {
        @Volatile
        private var instance: NexDatabase? = null

        fun get(context: Context): NexDatabase =
            instance ?: synchronized(this) {
                instance ?: Room.databaseBuilder(
                    context.applicationContext,
                    NexDatabase::class.java,
                    "nexarch.db",
                ).build().also { instance = it }
            }
    }
}
