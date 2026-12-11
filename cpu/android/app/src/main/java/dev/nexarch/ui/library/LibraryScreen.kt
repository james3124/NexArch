package dev.nexarch.ui.library

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.navigation.NavController
import dev.nexarch.R
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.flow.collectLatest

/** Library grid (plan §7.1). Thin-registration source picking walks
 *  through the browser in pick mode; the picked folder returns via
 *  the previous back-stack entry's savedStateHandle. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun LibraryScreen(navController: NavController, repository: LibraryRepository) {
    val viewModel = remember(repository) { LibraryViewModel(repository) }
    DisposableEffect(viewModel) {
        onDispose { viewModel.clear() }
    }

    val previousEntry = navController.previousBackStackEntry
    LaunchedEffect(previousEntry, viewModel) {
        viewModel.onRegistered = { game ->
            navController.navigate("details/${game.id}")
        }
        previousEntry?.savedStateHandle
            ?.getStateFlow<String?>("picked_folder", null)
            ?.collectLatest { path ->
                if (path != null) {
                    previousEntry.savedStateHandle["picked_folder"] = null
                    viewModel.registerFolder(path)
                }
            }
    }
    LaunchedEffect(Unit) { viewModel.refresh() }

    val games by viewModel.games.collectAsState()
    val query = viewModel.query
    val visible = if (query.isBlank()) {
        games
    } else {
        games.filter { it.title.contains(query, ignoreCase = true) }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.library_title)) },
                actions = {
                    TextButton(onClick = {
                        val next = GameSort.entries[
                            (viewModel.sort.ordinal + 1) % GameSort.entries.size
                        ]
                        viewModel.setSort(next)
                    }) {
                        Text(sortLabel(viewModel.sort))
                    }
                    TextButton(onClick = { navController.navigate("settings") }) {
                        Text(stringResource(R.string.settings_title))
                    }
                },
            )
        },
        floatingActionButton = {
            FloatingActionButton(onClick = { navController.navigate("browse?pick=true") }) {
                Text(stringResource(R.string.add_game))
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
        ) {
            OutlinedTextField(
                value = query,
                onValueChange = viewModel::setQuery,
                placeholder = { Text("Search games") },
                singleLine = true,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = Dimens.screenPadding, vertical = Dimens.spacingSm),
            )
            if (visible.isEmpty()) {
                Column(
                    modifier = Modifier
                        .fillMaxSize()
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
                        onClick = { navController.navigate("browse?pick=true") },
                        modifier = Modifier.padding(top = Dimens.spacingLg),
                    ) {
                        Text(stringResource(R.string.add_game))
                    }
                }
            } else {
                LazyVerticalGrid(
                    columns = GridCells.Adaptive(minSize = 160.dp),
                    contentPadding = PaddingValues(Dimens.screenPadding),
                    horizontalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
                    verticalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
                    modifier = Modifier.fillMaxSize(),
                ) {
                    items(visible, key = { it.id }) { game ->
                        GameCard(
                            game = game,
                            onClick = { navController.navigate("details/${game.id}") },
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun GameCard(game: Game, onClick: () -> Unit) {
    Card(onClick = onClick) {
        Column(modifier = Modifier.padding(Dimens.spacingMd)) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(72.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = game.engineKind.label.take(1),
                    style = MaterialTheme.typography.headlineMedium,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            Text(
                text = game.title,
                style = MaterialTheme.typography.titleMedium,
                maxLines = 2,
            )
            Text(
                text = "${game.engineKind.label} · ${formatBytes(game.sizeBytes)}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            if (game.state != GameState.READY) {
                Text(
                    text = game.state.label,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
        }
    }
}

private fun sortLabel(sort: GameSort): String = when (sort) {
    GameSort.LAST_PLAYED -> "Recent"
    GameSort.TITLE -> "A–Z"
    GameSort.SIZE -> "Size"
    GameSort.RECENTLY_ADDED -> "Added"
}

internal fun formatBytes(bytes: Long): String = when {
    bytes < 1_024 -> "$bytes B"
    bytes < 1_024 * 1_024 -> "${bytes / 1_024} KB"
    bytes < 1_024L * 1_024 * 1_024 -> "${bytes / (1_024 * 1_024)} MB"
    else -> "${bytes / (1_024 * 1_024 * 1_024)} GB"
}
