package dev.nexarch.data.files

import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.session.GameProfile
import org.json.JSONObject
import java.io.File

/**
 * Sidecar access inside a residing game folder (plan §10.3):
 * `.nexarch/profile.json`. Reads degrade to engine-aware defaults
 * on any problem; writes are atomic (temp + rename) so a kill
 * mid-write keeps the last good profile.
 */
class GameProfileStore {

    fun sidecarDir(folder: File): File = File(folder, SIDECAR_DIR)

    fun profileFile(folder: File): File = File(sidecarDir(folder), PROFILE_FILE)

    fun read(folder: File, engine: EngineKind): GameProfile {
        val file = profileFile(folder)
        if (!file.isFile) return GameProfile.defaultsFor(engine)
        return runCatching {
            // Bounded read (data-review #15): a planted huge
            // profile.json must not OOM profile load.
            val text = file.inputStream().use { input ->
                val buffer = ByteArray(MAX_PROFILE_BYTES + 1)
                var total = 0
                while (total <= MAX_PROFILE_BYTES) {
                    val read = input.read(buffer, total, buffer.size - total)
                    if (read < 0) break
                    total += read
                }
                if (total > MAX_PROFILE_BYTES) {
                    throw IllegalArgumentException("profile.json too large")
                }
                buffer.decodeToString(0, total)
            }
            val json = JSONObject(text)
            if (json.optInt("schema", 1) > GameProfile.CURRENT_SCHEMA) {
                // Newer-than-known schema: fall back to defaults
                // rather than half-applying unknown fields (§10.5).
                dev.nexarch.util.ShellLog.log(
                    "profile",
                    "newer schema in ${file.absolutePath}; using defaults",
                )
                return@runCatching GameProfile.defaultsFor(engine)
            }
            GameProfile.fromJson(json)
        }.getOrDefault(GameProfile.defaultsFor(engine))
    }

    fun write(folder: File, profile: GameProfile) {
        val dir = sidecarDir(folder)
        dir.mkdirs()
        val target = profileFile(folder)
        // Unique temp name (data-review #10): concurrent writers to
        // the same sidecar must not interleave on one shared .tmp.
        val tmp = File(dir, "$PROFILE_FILE.${java.util.UUID.randomUUID()}.tmp")
        tmp.writeText(profile.sanitized().toJson().toString(2))
        if (!tmp.renameTo(target)) {
            // Cross-device temp/target shouldn't happen inside one
            // sidecar; fall back to a direct write rather than losing
            // the profile silently.
            target.writeText(tmp.readText())
            tmp.delete()
        }
    }

    /** `.nexarch/logs/` for session logs (created lazily, §10.3). */
    fun logsDir(folder: File): File = File(sidecarDir(folder), "logs").apply { mkdirs() }

    companion object {
        const val SIDECAR_DIR = ".nexarch"
        const val PROFILE_FILE = "profile.json"
        private const val MAX_PROFILE_BYTES = 1024 * 1024
    }
}
