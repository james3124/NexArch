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
        ).copy(
            // Defensive clamp at the composer (guard-audit domain #8):
            // an unsanitized profile must not put NaN/huge values on the wire.
            stepBudget = profile.stepBudget.coerceIn(1_000, 500_000),
            logLevel = logLevel,
        )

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
        val exeFile = File(dir, game.exeRelPath).let {
            runCatching { it.canonicalFile }.getOrDefault(it)
        }
        // Containment (guard-audit domain #8): a corrupt/hostile
        // exeRelPath (absolute, or escaping via ..) must not launch
        // outside the residing folder. relativeTo throws when the
        // canonical path escapes; fall back to the bare file name
        // inside the folder (bridge load fails cleanly if absent).
        val exePath = runCatching {
            File(dir, exeFile.relativeTo(dir).path).absolutePath
        }.getOrDefault(File(dir, File(game.exeRelPath).name).absolutePath)
        // Single-pass expansion: sequential replace() would re-scan
        // the inserted exe path for %DIR% and corrupt folders that
        // literally contain "%DIR%".
        fun expand(raw: String): String {
            val out = StringBuilder()
            var i = 0
            while (i < raw.length) {
                when {
                    raw.startsWith("%EXE%", i) -> {
                        out.append(exePath); i += 5
                    }
                    raw.startsWith("%DIR%", i) -> {
                        out.append(dir.absolutePath); i += 5
                    }
                    else -> {
                        out.append(raw[i]); i++
                    }
                }
            }
            return out.toString()
        }
        return SessionParams(
            exe = exePath,
            workdir = dir.absolutePath,
            title = game.title,
            args = args.map(::expand),
            env = env.filterKeys { ENV_KEY_REGEX.matches(it) },
            presetCode = preset.code,
            stepBudget = preset.stepsPerFrame,
            resolutionScale = if (resolutionScale.isFinite()) {
                resolutionScale.coerceIn(0.25f, 1.0f)
            } else {
                1.0f
            },
        )
    }
}
