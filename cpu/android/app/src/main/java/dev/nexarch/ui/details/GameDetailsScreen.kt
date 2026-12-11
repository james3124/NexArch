package dev.nexarch.ui.details

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.navigation.NavController
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.GameState
import dev.nexarch.ui.library.formatBytes
import dev.nexarch.ui.theme.Dimens

/** Game details (plan §7.2): metadata, state banners, Play, remove.
 *  File deletion and re-link land with M2 (§8.9, §10.4). */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun GameDetailsScreen(
    navController: NavController,
    repository: LibraryRepository,
    gameId: String,
) {
    val viewModel = remember(repository) { GameDetailsViewModel(repository) }
    DisposableEffect(viewModel) {
        onDispose { viewModel.clear() }
    }
    LaunchedEffect(gameId) { viewModel.load(gameId) }

    val game by viewModel.game.collectAsState()
    var confirmRemove by remember { mutableStateOf(false) }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(game?.title ?: "Game") },
                navigationIcon = {
                    TextButton(onClick = { navController.popBackStack() }) { Text("←") }
                },
            )
        },
    ) { padding ->
        val current = game
        if (current == null) {
            Text(
                text = "Loading…",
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
                .padding(Dimens.screenPadding),
            verticalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
        ) {
            Text(current.title, style = MaterialTheme.typography.headlineMedium)
            if (current.state == GameState.MISSING) {
                Text(
                    text = "The game folder can't be found. Re-link arrives with the import wizard (next milestone).",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.error,
                )
            } else if (current.state == GameState.BROKEN) {
                Text(
                    text = "Executable missing inside the game folder.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.error,
                )
            }
            MetadataRow("Folder", current.folderPath)
            MetadataRow("Executable", current.exeFileName)
            MetadataRow("Engine", current.engineKind.label)
            MetadataRow("Size", formatBytes(current.sizeBytes))
            MetadataRow("Profile", current.presetName)
            MetadataRow("State", current.state.label)
            Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                Button(
                    onClick = { navController.navigate("play?gameId=${current.id}") },
                    enabled = current.state == GameState.READY ||
                        current.state == GameState.LINK_ONLY,
                ) {
                    Text("Play")
                }
                TextButton(onClick = { navController.navigate("profile/${current.id}") }) {
                    Text("Edit profile")
                }
                TextButton(onClick = { navController.navigate("diagnostics?gameId=${current.id}") }) {
                    Text("Diagnostics")
                }
                TextButton(onClick = { confirmRemove = true }) {
                    Text("Remove from library")
                }
            }
        }
    }

    if (confirmRemove) {
        AlertDialog(
            onDismissRequest = { confirmRemove = false },
            title = { Text("Remove this game?") },
            text = {
                Text("Only the library entry is removed. Game files and settings on disk stay untouched.")
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmRemove = false
                        viewModel.remove(gameId) { navController.popBackStack() }
                    },
                ) { Text("Remove entry") }
            },
            dismissButton = {
                TextButton(onClick = { confirmRemove = false }) { Text("Cancel") }
            },
        )
    }
}

@Composable
private fun MetadataRow(label: String, value: String) {
    Row(modifier = Modifier.fillMaxWidth()) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(0.35f),
        )
        Text(
            text = value,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.weight(0.65f),
        )
    }
}
