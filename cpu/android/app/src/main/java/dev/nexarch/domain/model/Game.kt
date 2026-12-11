package dev.nexarch.domain.model

/** Detected game technology (plan §8.3). */
enum class EngineKind(val label: String) {
    RENPY("Ren'Py"),
    COCOS("Cocos2d-x"),
    UNITY("Unity"),
    GENERIC_WIN32("Win32"),
    UNKNOWN("Unknown"),
}

/** Library entry health (plan §10.1). */
enum class GameState(val label: String) {
    READY("Ready"),

    /** Registered through a SAF tree grant; playable while its
     *  resolved real path resolves. */
    LINK_ONLY("Linked"),

    /** Folder exists but the chosen executable is gone. */
    BROKEN("Executable missing"),

    /** Residing folder itself is gone; re-link from details. */
    MISSING("Folder not found"),
}

/**
 * One library game (plan §10.1). [folderPath] is the absolute
 * residing folder — the game is played from there in place.
 * [exeRelPath] is relative to it.
 */
data class Game(
    val id: String,
    val title: String,
    val titleCustomised: Boolean = false,
    val engineKind: EngineKind = EngineKind.UNKNOWN,
    val engineConfidence: Float = 0f,
    val exeRelPath: String,
    val folderPath: String,
    val treeUri: String? = null,
    val exeSha256: String = "",
    val sizeBytes: Long = 0,
    /** When [sizeBytes] was measured (0 = unknown); stale >7 days
     *  sizes are re-measured in the background (§8.8). */
    val sizeMeasuredAt: Long = 0,
    val presetName: String = "Medium",
    val state: GameState = GameState.READY,
    val createdAt: Long = 0,
    val lastPlayedAt: Long? = null,
    val playCount: Int = 0,
) {
    val folderLabel: String get() = folderPath.substringAfterLast('/').ifBlank { folderPath }
    val exeFileName: String get() = exeRelPath.substringAfterLast('/').ifBlank { exeRelPath }
}
