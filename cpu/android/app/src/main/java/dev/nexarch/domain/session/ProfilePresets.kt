package dev.nexarch.domain.session

/**
 * Performance presets (plan §15.2). [code] is the value passed to the
 * bridge's `nativeSetProfileCode`; [stepsPerFrame] is the guest
 * instruction budget applied through `nativeSetStepBudget` once the
 * extended bridge lands (M2). Interim M0 wiring uses [code] only.
 */
enum class ProfilePreset(val code: Int, val label: String, val stepsPerFrame: Int) {
    Low(0, "Low", 20_000),
    Medium(1, "Medium", 60_000),
    High(2, "High", 120_000),
    Custom(-1, "Custom", 60_000);

    companion object {
        fun fromCode(code: Int): ProfilePreset =
            entries.firstOrNull { it.code == code } ?: Medium
    }
}
