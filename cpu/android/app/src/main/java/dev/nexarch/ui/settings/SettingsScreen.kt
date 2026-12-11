package dev.nexarch.ui.settings

import dev.nexarch.ui.components.BackButton
import androidx.navigation.NavController

import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.ui.viewModelFactory

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings as AndroidSettings
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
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
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import kotlinx.coroutines.launch
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import dev.nexarch.data.settings.LatencyClass
import dev.nexarch.data.settings.LogLevel
import dev.nexarch.data.settings.Settings
import dev.nexarch.data.settings.SettingsRepository
import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.ui.components.ChoiceRow
import dev.nexarch.ui.components.SectionTitle
import dev.nexarch.ui.components.SliderRow
import dev.nexarch.ui.components.SwitchRow
import dev.nexarch.ui.theme.Dimens
import dev.nexarch.util.Paths

/** Global settings (plan §7.7, catalogue §15.1). */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SettingsScreen(
    settingsRepository: SettingsRepository,
    navController: NavController,
    onBack: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    val viewModel: SettingsViewModel = viewModel(
        factory = viewModelFactory { SettingsViewModel(settingsRepository) },
    )
    val settings by viewModel.settings.collectAsState()
    val context = LocalContext.current

    var storageGranted by remember { mutableStateOf(Paths.hasAllFilesAccess(context)) }
    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                storageGranted = Paths.hasAllFilesAccess(context)
                scope.launch { settingsRepository.setStorageAccessGranted(storageGranted) }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    fun openStorageSettings() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            context.startActivity(
                Intent(
                    AndroidSettings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                    Uri.parse("package:${context.packageName}"),
                ),
            )
        }
    }

    val libraryRoots by produceState(initialValue = emptyList<String>()) {
        settingsRepository.libraryRoots.collect { value = it }
    }
    LaunchedEffect(navController) {
        navController.currentBackStackEntry?.savedStateHandle
            ?.getStateFlow<String?>("library_root", null)
            ?.collect { path ->
                if (path != null) {
                    navController.currentBackStackEntry?.savedStateHandle
                        ?.set("library_root", null)
                    scope.launch { settingsRepository.addLibraryRoot(path) }
                }
            }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("Settings") },
                navigationIcon = {
                    BackButton(onClick = onBack)
                },
            )
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(horizontal = Dimens.screenPadding)
                .verticalScroll(rememberScrollState()),
        ) {
            SectionTitle("Library")
            SwitchRow(
                title = "Check games on launch",
                summary = "Mark moved or deleted game folders when the library opens.",
                checked = settings.checkLibraryOnLaunch,
                onCheckedChange = { v -> viewModel.update { it.copy(checkLibraryOnLaunch = v) } },
            )
            Row(modifier = Modifier.padding(vertical = Dimens.spacingSm)) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Storage access", style = MaterialTheme.typography.bodyMedium)
                    Text(
                        if (storageGranted) "Granted — games play in place anywhere."
                        else "Not granted — picking folders still works; grant for full access.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                if (!storageGranted) {
                    Button(onClick = { openStorageSettings() }) { Text("Grant") }
                }
            }
            libraryRoots.forEach { root ->
                Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                    Text(
                        root,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(
                        onClick = { scope.launch { settingsRepository.removeLibraryRoot(root) } },
                    ) { Text("Remove") }
                }
            }
            TextButton(
                onClick = { navController.navigate("browse?pick=true&action=libraryroot") },
            ) { Text("Add library folder…") }
            TextButton(
                onClick = { viewModel.update { it.copy(checkLibraryOnLaunch = true) } },
            ) { Text("Reset library group") }

            SectionTitle("Play")
            ChoiceRow(
                title = "Default profile",
                options = ProfilePreset.entries.map { "${it.label} · ${it.stepsPerFrame / 1000}k" },
                selectedIndex = settings.defaultPreset.ordinal,
                onSelect = { index ->
                    viewModel.update { it.copy(defaultPreset = ProfilePreset.entries[index]) }
                },
            )
            SliderRow(
                title = "Default step budget",
                valueText = "${settings.defaultStepBudget / 1000}k steps/frame",
                value = settings.defaultStepBudget.toFloat(),
                valueRange = 1_000f..500_000f,
            ) { v -> viewModel.update { it.copy(defaultStepBudget = v.toInt()) } }
            SliderRow(
                title = "Resolution scale",
                valueText = "${(settings.resolutionScale * 100).toInt()}%",
                value = settings.resolutionScale,
                valueRange = 0.25f..1.0f,
            ) { v -> viewModel.update { it.copy(resolutionScale = v) } }
            SwitchRow(
                title = "Allow rotation in play",
                checked = settings.allowRotationInPlay,
                onCheckedChange = { v -> viewModel.update { it.copy(allowRotationInPlay = v) } },
            )
            SwitchRow(
                title = "Keep screen on while playing",
                checked = settings.keepScreenOn,
                onCheckedChange = { v -> viewModel.update { it.copy(keepScreenOn = v) } },
            )
            TextButton(
                onClick = {
                    viewModel.update {
                        it.copy(
                            defaultPreset = ProfilePreset.Medium,
                            defaultStepBudget = 60_000,
                            resolutionScale = 1.0f,
                            allowRotationInPlay = false,
                            keepScreenOn = true,
                        )
                    }
                },
            ) { Text("Reset play group") }

            SectionTitle("Input")
            ChoiceRow(
                title = "Default input mode",
                options = InputMode.entries.map { it.name },
                selectedIndex = settings.inputModeDefault.ordinal,
                onSelect = { index ->
                    viewModel.update { it.copy(inputModeDefault = InputMode.entries[index]) }
                },
            )
            SwitchRow(
                title = "Gamepad enabled",
                checked = settings.gamepadEnabled,
                onCheckedChange = { v -> viewModel.update { it.copy(gamepadEnabled = v) } },
            )
            TextButton(
                onClick = {
                    viewModel.update {
                        it.copy(inputModeDefault = InputMode.Direct, gamepadEnabled = true)
                    }
                },
            ) { Text("Reset input group") }

            SectionTitle("Audio")
            SwitchRow(
                title = "Audio enabled",
                checked = settings.audioEnabled,
                onCheckedChange = { v -> viewModel.update { it.copy(audioEnabled = v) } },
            )
            ChoiceRow(
                title = "Latency class",
                options = LatencyClass.entries.map { it.name },
                selectedIndex = settings.audioLatencyClass.ordinal,
                onSelect = { index ->
                    viewModel.update { it.copy(audioLatencyClass = LatencyClass.entries[index]) }
                },
            )
            TextButton(
                onClick = {
                    viewModel.update {
                        it.copy(audioEnabled = true, audioLatencyClass = LatencyClass.Balanced)
                    }
                },
            ) { Text("Reset audio group") }

            SectionTitle("Diagnostics")
            SwitchRow(
                title = "Show HUD by default",
                summary = "Frame rate, steps, and presentation state while playing.",
                checked = settings.hudDefault,
                onCheckedChange = { v -> viewModel.update { it.copy(hudDefault = v) } },
            )
            ChoiceRow(
                title = "Log level",
                options = LogLevel.entries.map { it.name },
                selectedIndex = settings.logLevel.ordinal,
                onSelect = { index ->
                    viewModel.update { it.copy(logLevel = LogLevel.entries[index]) }
                },
            )
            SliderRow(
                title = "HUD refresh",
                valueText = "${settings.hudRefreshMs} ms",
                value = settings.hudRefreshMs.toFloat(),
                valueRange = 100f..1000f,
            ) { v -> viewModel.update { it.copy(hudRefreshMs = v.toInt()) } }
            SliderRow(
                title = "Keep logs for",
                valueText = "${settings.logKeepDays} days",
                value = settings.logKeepDays.toFloat(),
                valueRange = 1f..365f,
            ) { v -> viewModel.update { it.copy(logKeepDays = v.toInt()) } }
            SwitchRow(
                title = "Cover from first frame",
                summary = "Offer presenting frames as game cover art.",
                checked = settings.autoCoverFromFirstFrame,
                onCheckedChange = { v -> viewModel.update { it.copy(autoCoverFromFirstFrame = v) } },
            )
            TextButton(
                onClick = {
                    viewModel.update {
                        it.copy(
                            hudDefault = false,
                            logLevel = LogLevel.Info,
                            logKeepDays = 30,
                            autoCoverFromFirstFrame = true,
                        )
                    }
                },
            ) { Text("Reset diagnostics group") }

            SectionTitle("Advanced")
            EnvEditor(
                initial = settings.envOverrides,
                onSave = { env -> viewModel.update { it.copy(envOverrides = env) } },
            )

            SectionTitle("About")
            Text(
                "NexArch Shell 0.1.0 (M3)\nEngine: NexArch compatibility layer — CPU core, Win32 surface, D3D11/D3D12, audio, input.\nGames are played in place from their own folders. No network use, no accounts.",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(bottom = Dimens.spacingLg),
            )
        }
    }
}

@Composable
private fun EnvEditor(initial: Map<String, String>, onSave: (Map<String, String>) -> Unit) {
    var text by remember(initial) {
        mutableStateOf(initial.entries.joinToString("\n") { "${it.key}=${it.value}" })
    }
    Column {
        Text(
            "Environment overrides (one KEY=value per line, applied to new sessions):",
            style = MaterialTheme.typography.bodyMedium,
        )
        OutlinedTextField(
            value = text,
            onValueChange = { text = it },
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = Dimens.spacingSm),
            minLines = 3,
        )
        Button(
            onClick = {
                onSave(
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
                        .toMap(),
                )
            },
        ) {
            Text("Save environment")
        }
    }
}
