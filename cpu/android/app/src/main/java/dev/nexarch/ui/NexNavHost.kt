package dev.nexarch.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.navigation.NavController
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import dev.nexarch.NexView
import dev.nexarch.R
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.launch

/**
 * Shell navigation graph (plan §3.4). M0 skeleton: library empty
 * state, settings stub, and the play destination hosting the
 * retained `NexView` surface with the interim profile presets.
 * Destinations grow into their full screens in M1+.
 */
@Composable
fun NexNavHost() {
    val navController = rememberNavController()
    NavHost(navController = navController, startDestination = "library") {
        composable("library") { LibraryScreen(navController) }
        composable("play") { PlayScreen() }
        composable("settings") { SettingsScreen(navController) }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun LibraryScreen(navController: NavController) {
    val snackbarHostState = remember { SnackbarHostState() }
    val scope = rememberCoroutineScope()
    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.library_title)) },
                actions = {
                    TextButton(onClick = { navController.navigate("settings") }) {
                        Text(stringResource(R.string.settings_title))
                    }
                },
            )
        },
        snackbarHost = { SnackbarHost(snackbarHostState) },
        floatingActionButton = {
            FloatingActionButton(
                onClick = {
                    scope.launch {
                        snackbarHostState.showSnackbar(
                            contextMessage = "Import arrives in the next milestone.",
                        )
                    }
                },
            ) {
                Text(stringResource(R.string.add_game))
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(Dimens.screenPadding),
            verticalArrangement = Arrangement.Center,
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                text = stringResource(R.string.library_empty_title),
                style = MaterialTheme.typography.headlineMedium,
                textAlign = TextAlign.Center,
            )
            Text(
                text = stringResource(R.string.library_empty_body),
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
                modifier = Modifier.padding(top = Dimens.spacingSm),
            )
            Button(
                onClick = { navController.navigate("play") },
                modifier = Modifier.padding(top = Dimens.spacingLg),
            ) {
                Text(stringResource(R.string.play_title))
            }
        }
    }
}

@Composable
private fun PlayScreen() {
    val context = LocalContext.current
    val nexView = remember(context) { NexView(context) }
    var launched by remember { mutableStateOf(false) }
    var preset by remember { mutableStateOf(ProfilePreset.Medium) }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(nexView, lifecycleOwner, launched) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> if (launched) nexView.onResumed()
                Lifecycle.Event.ON_PAUSE -> nexView.onPaused()
                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            nexView.onPaused()
        }
    }

    Box(modifier = Modifier.fillMaxSize()) {
        AndroidView(factory = { nexView }, modifier = Modifier.fillMaxSize())
        Surface(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth(),
            color = MaterialTheme.colorScheme.surface,
        ) {
            Column(
                modifier = Modifier.padding(Dimens.screenPadding),
                verticalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
            ) {
                Text(
                    text = stringResource(R.string.play_stub_note),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                    ProfilePreset.entries.forEach { option ->
                        Button(
                            onClick = { preset = option },
                            enabled = preset != option,
                        ) {
                            Text(option.label)
                        }
                    }
                }
                Button(
                    onClick = {
                        nexView.setProfile(preset.code)
                        launched = true
                        nexView.onResumed()
                    },
                ) {
                    Text(stringResource(R.string.launch))
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SettingsScreen(navController: NavController) {
    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.settings_title)) },
                navigationIcon = {
                    TextButton(onClick = { navController.popBackStack() }) {
                        Text("←")
                    }
                },
            )
        },
    ) { padding ->
        Text(
            text = stringResource(R.string.settings_stub),
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier
                .padding(padding)
                .padding(Dimens.screenPadding),
        )
    }
}
