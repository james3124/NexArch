package dev.nexarch.ui.settings

import dev.nexarch.R
import androidx.compose.ui.res.stringResource

import dev.nexarch.ui.components.BackButton

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.navigation.NavController
import dev.nexarch.AppContainer
import dev.nexarch.data.settings.Settings
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.ui.components.ChoiceRow
import dev.nexarch.ui.components.SectionTitle
import dev.nexarch.ui.components.SliderRow
import dev.nexarch.ui.components.SwitchRow
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Per-game profile editor (plan §7.7, §15.2); target `"default"`
 * edits the global defaults instead. Saves to the game's sidecar
 * `profile.json` (or DataStore for defaults) and pops back.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ProfileEditorScreen(container: AppContainer, target: String, navController: NavController) {
    val isDefault = target == "default"
    val scope = rememberCoroutineScope()

    val game by produceState<Game?>(initialValue = null, target) {
        value = if (isDefault) null else container.libraryRepository.game(target)
    }
    val profile by produceState<GameProfile?>(initialValue = null, game?.id) {
        value = game?.let { container.libraryRepository.profileFor(it) }
    }
    val globals by container.settings.settings.collectAsState(initial = Settings.DEFAULT)

    var preset by remember { mutableStateOf(ProfilePreset.Medium) }
    var stepBudget by remember { mutableFloatStateOf(60_000f) }
    var resolutionScale by remember { mutableFloatStateOf(1.0f) }
    var inputMode by remember { mutableStateOf(InputMode.Direct) }
    var audioEnabled by remember { mutableStateOf(true) }
    var touchSensitivity by remember { mutableFloatStateOf(1.5f) }
    var allowRotation by remember { mutableStateOf(false) }
    var confirmReset by remember { mutableStateOf(false) }
    var argsText by remember { mutableStateOf("") }
    var envText by remember { mutableStateOf("") }
    var initialized by remember { mutableStateOf(false) }

    LaunchedEffect(profile, globals, isDefault) {
        if (initialized) return@LaunchedEffect
        if (isDefault) {
            preset = globals.defaultPreset
            stepBudget = globals.defaultStepBudget.toFloat()
            resolutionScale = globals.resolutionScale
            inputMode = globals.inputModeDefault
            audioEnabled = globals.audioEnabled
            initialized = true
        } else if (profile != null) {
            val current = profile!!
            preset = current.preset
            stepBudget = current.stepBudget.toFloat()
            resolutionScale = current.resolutionScale
            inputMode = current.inputMode
            audioEnabled = current.audioEnabled
            touchSensitivity = current.touchSensitivity
            allowRotation = current.allowRotation
            argsText = current.args.joinToString("\n")
            envText = current.env.entries.joinToString("\n") { "${it.key}=${it.value}" }
            initialized = true
        }
    }

    fun parseArgs(text: String): List<String> =
        text.lineSequence().map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }.toList()

    fun parseEnv(text: String): Map<String, String> =
        text.lineSequence()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line ->
                val parts = line.split("=", limit = 2)
                if (parts.size == 2 && parts[0].isNotBlank()) {
                    parts[0].trim() to parts[1].trim()
                } else {
                    null
                }
            }
            .toMap()

    // Logarithmic step-budget slider (§7.7): 1k–500k.
    fun sliderToSteps(t: Float): Int {
        val min = kotlin.math.ln(1_000.0)
        val max = kotlin.math.ln(500_000.0)
        return kotlin.math.exp(min + t.coerceIn(0f, 1f) * (max - min)).toInt()
            .coerceIn(1_000, 500_000)
    }
    fun stepsToSlider(steps: Int): Float {
        val min = kotlin.math.ln(1_000.0)
        val max = kotlin.math.ln(500_000.0)
        val value = kotlin.math.ln(steps.toDouble().coerceIn(1_000.0, 500_000.0))
        return ((value - min) / (max - min)).toFloat().coerceIn(0f, 1f)
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Text(
                        when {
                            isDefault -> "Default profile"
                            game != null -> "${game!!.title} — Profile"
                            else -> "Profile"
                        },
                    )
                },
                navigationIcon = {
                    BackButton(onClick = { navController.popBackStack() })
                },
            )
        },
    ) { padding ->
        if (!initialized) {
            Text(stringResource(R.string.profile_loading_profile),
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier
                    .padding(padding)
                    .padding(Dimens.screenPadding),
            )
            return@Scaffold
        }
        Box(
            modifier = Modifier.fillMaxSize().padding(padding),
            contentAlignment = Alignment.TopCenter,
        ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .widthIn(max = Dimens.maxContentWidth)
                .padding(horizontal = Dimens.screenPadding)
                .verticalScroll(rememberScrollState()),
        ) {
            SectionTitle("Performance")
            ChoiceRow(
                title = "Preset",
                options = ProfilePreset.entries.map { "${it.label} · ${it.stepsPerFrame / 1000}k" },
                selectedIndex = preset.ordinal,
                onSelect = { index ->
                    preset = ProfilePreset.entries[index]
                    stepBudget = preset.stepsPerFrame.toFloat()
                },
            )
            SliderRow(
                title = "Step budget",
                valueText = "${stepBudget.toInt() / 1000}k steps/frame",
                value = stepsToSlider(stepBudget.toInt()),
                valueRange = 0f..1f,
            ) { t ->
                stepBudget = sliderToSteps(t).toFloat()
                // Deviating from the preset's budget makes it Custom.
                if (preset != ProfilePreset.Custom &&
                    stepBudget.toInt() != preset.stepsPerFrame
                ) {
                    preset = ProfilePreset.Custom
                }
            }
            SliderRow(
                title = "Resolution scale",
                valueText = "${(resolutionScale * 100).toInt()}%",
                value = resolutionScale,
                valueRange = 0.25f..1.0f,
            ) { resolutionScale = it }

            SectionTitle("Input & audio")
            ChoiceRow(
                title = "Input mode",
                options = InputMode.entries.map { it.name },
                selectedIndex = inputMode.ordinal,
                onSelect = { index -> inputMode = InputMode.entries[index] },
            )
            SwitchRow(
                title = "Audio enabled",
                checked = audioEnabled,
                onCheckedChange = { audioEnabled = it },
            )
            SliderRow(
                title = "Touch drag sensitivity",
                valueText = "%.1fx".format(touchSensitivity),
                value = touchSensitivity,
                valueRange = 0.5f..3.0f,
            ) { touchSensitivity = it }
            if (!isDefault) {
                SwitchRow(
                    title = "Allow rotation in play",
                    checked = allowRotation,
                    onCheckedChange = { allowRotation = it },
                )
                SectionTitle("Launch arguments")
                OutlinedTextField(
                    value = argsText,
                    onValueChange = { argsText = it },
                    modifier = Modifier.fillMaxWidth(),
                    minLines = 2,
                    label = { Text(stringResource(R.string.profile_one_argument_per_line_exe_and_dir_expand)) },
                )
                SectionTitle("Environment")
                OutlinedTextField(
                    value = envText,
                    onValueChange = { envText = it },
                    modifier = Modifier.fillMaxWidth(),
                    minLines = 2,
                    label = { Text(stringResource(R.string.profile_key_value_per_line)) },
                )
            }
            Button(
                onClick = {
                    scope.launch {
                        if (isDefault) {
                            container.settings.update {
                                it.copy(
                                    defaultPreset = preset,
                                    defaultStepBudget = stepBudget.toInt(),
                                    resolutionScale = resolutionScale,
                                    inputModeDefault = inputMode,
                                    audioEnabled = audioEnabled,
                                )
                            }
                        } else {
                            val current = game ?: return@launch
                            val updated = GameProfile(
                                preset = preset,
                                stepBudget = stepBudget.toInt(),
                                resolutionScale = resolutionScale,
                                inputMode = inputMode,
                                touchLayout = profile?.touchLayout ?: "{}",
                                touchSensitivity = touchSensitivity,
                                audioEnabled = audioEnabled,
                                args = parseArgs(argsText),
                                env = parseEnv(envText),
                                allowRotation = allowRotation,
                            )
                            withContext(Dispatchers.IO) {
                                container.libraryRepository.saveProfile(current, updated)
                            }
                        }
                        navController.popBackStack()
                    }
                },
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(vertical = Dimens.spacingLg),
            ) {
                Text(stringResource(R.string.profile_save_profile))
            }
            TextButton(
                onClick = { confirmReset = true },
                modifier = Modifier.padding(bottom = Dimens.spacingLg),
            ) {
                Text(stringResource(R.string.profile_reset_to_defaults))
            }
        }
        }
    }

    if (confirmReset) {
        AlertDialog(
            onDismissRequest = { confirmReset = false },
            title = { Text(stringResource(R.string.profile_reset_profile)) },
            text = {
                Text(stringResource(R.string.profile_all_tunables_return_to_their_engine_default_values_this))
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmReset = false
                        scope.launch {
                            if (isDefault) {
                                container.settings.update { Settings.DEFAULT }
                            } else {
                                val current = game ?: return@launch
                                val defaults = GameProfile.defaultsFor(current.engineKind)
                                withContext(Dispatchers.IO) {
                                    container.libraryRepository.saveProfile(current, defaults)
                                }
                            }
                            navController.popBackStack()
                        }
                    },
                ) { Text(stringResource(R.string.profile_reset)) }
            },
            dismissButton = {
                TextButton(onClick = { confirmReset = false }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
    }
}
