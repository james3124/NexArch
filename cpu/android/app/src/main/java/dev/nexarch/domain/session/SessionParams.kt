package dev.nexarch.domain.session

import dev.nexarch.domain.model.Game
import java.io.File

/**
 * Everything the bridge needs to load a game (plan §11.3).
 * Built once per launch by [LaunchFactory]; wire format in
 * Appendix A.1 (`key=value` string array).
 */
data class SessionParams(
    val exe: String,
    val workdir: String,
    /** Always equals [workdir] in the in-place model (Decision D5). */
    val sandbox: String = workdir,
    val title: String,
    val args: List<String> = emptyList(),
    val env: Map<String, String> = emptyMap(),
    val presetCode: Int = ProfilePreset.Medium.code,
    val stepBudget: Int = ProfilePreset.Medium.stepsPerFrame,
    val resolutionScale: Float = 1.0f,
    val logLevel: String? = null,
) {
    fun toWire(): Array<String> = buildList {
        add("exe=$exe")
        add("workdir=$workdir")
        add("sandbox=$sandbox")
        add("title=$title")
        add("profile.preset=$presetCode")
        add("profile.steps=$stepBudget")
        add("res.scale=$resolutionScale")
        logLevel?.let { add("log.level=$it") }
        args.forEachIndexed { index, arg -> add("arg.$index=$arg") }
        env.forEach { (key, value) -> add("env.$key=$value") }
    }.toTypedArray()
}

/**
 * Single composer of launch descriptors (plan §11.3). Token
 * expansion (`%EXE%`, `%DIR%`) happens here, once, so the Rust
 * bridge never interprets profile syntax.
 */
object LaunchFactory {

    private val ENV_KEY_REGEX = Regex("^[A-Za-z_][A-Za-z0-9_]*$")

    /** Full-profile overload (M3): preset, custom step budget,
     *  resolution scale, args, and env all come from the profile.
     *  Global settings contribute env defaults (profile wins) and
     *  the log level. Env keys are re-validated defensively here
     *  (§2.2.2) even though editors validate at save time. */
    fun build(
        game: Game,
        profile: GameProfile,
        globalEnv: Map<String, String> = emptyMap(),
        logLevel: String? = null,
    ): SessionParams =
        build(
            game = game,
            preset = profile.preset,
            args = profile.args,
            env = (globalEnv + profile.env).filterKeys { ENV_KEY_REGEX.matches(it) },
            resolutionScale = profile.resolutionScale,
        ).copy(stepBudget = profile.stepBudget, logLevel = logLevel)

    fun build(
        game: Game,
        preset: ProfilePreset = ProfilePreset.Medium,
        args: List<String> = emptyList(),
        env: Map<String, String> = emptyMap(),
        resolutionScale: Float = 1.0f,
    ): SessionParams {
        val dir = File(game.folderPath).let {
            runCatching { it.canonicalFile }.getOrDefault(it)
        }
        val exePath = File(dir, game.exeRelPath).let {
            runCatching { it.canonicalFile }.getOrDefault(it)
        }.absolutePath
        fun expand(raw: String): String = raw
            .replace("%EXE%", exePath)
            .replace("%DIR%", dir.absolutePath)
        return SessionParams(
            exe = exePath,
            workdir = dir.absolutePath,
            title = game.title,
            args = args.map(::expand),
            env = env.filterKeys { ENV_KEY_REGEX.matches(it) },
            presetCode = preset.code,
            stepBudget = preset.stepsPerFrame,
            resolutionScale = resolutionScale,
        )
    }
}
