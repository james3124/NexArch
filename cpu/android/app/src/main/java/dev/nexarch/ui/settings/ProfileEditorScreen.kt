package dev.nexarch.ui.settings

import dev.nexarch.ui.components.BackButton

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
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
    var allowRotation by remember { mutableStateOf(false) }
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
            allowRotation = current.allowRotation
            argsText = current.args.joinToString("\n")
            envText = current.env.entries.joinToString("\n") { "${it.key}=${it.value}" }
            initialized = true
        }
    }

    fun parseArgs(text: String): List<String> =
        text.lineSequence().map { it.trim() }.filter { it.isNotEmpty() }.toList()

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
            Text(
                "Loading profile…",
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier
                    .padding(padding)
                    .padding(Dimens.screenPadding),
            )
            return@Scaffold
        }
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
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
                value = stepBudget,
                valueRange = 1_000f..500_000f,
            ) { stepBudget = it }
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
                    label = { Text("One argument per line (%EXE% and %DIR% expand)") },
                )
                SectionTitle("Environment")
                OutlinedTextField(
                    value = envText,
                    onValueChange = { envText = it },
                    modifier = Modifier.fillMaxWidth(),
                    minLines = 2,
                    label = { Text("KEY=value per line") },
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
                Text("Save profile")
            }
        }
    }
}
