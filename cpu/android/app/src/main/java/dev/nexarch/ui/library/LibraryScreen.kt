package dev.nexarch.ui.library

import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.ui.viewModelFactory

import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.Image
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
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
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
import androidx.compose.runtime.produceState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.navigation.NavController
import dev.nexarch.R
import dev.nexarch.data.files.CoverStore
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.withContext
import java.io.File

/** Library grid (plan §7.1). Thin-registration source picking walks
 *  through the browser in pick mode; the picked folder returns via
 *  the previous back-stack entry's savedStateHandle. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun LibraryScreen(
    navController: NavController,
    repository: LibraryRepository,
    coverStore: CoverStore,
) {
    val viewModel: LibraryViewModel = viewModel(
        factory = viewModelFactory { LibraryViewModel(repository) },
    )

    LaunchedEffect(Unit) { viewModel.refresh() }

    val games by viewModel.games.collectAsState()
    var menuForGame by remember { mutableStateOf<Game?>(null) }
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
            FloatingActionButton(onClick = { navController.navigate("import") }) {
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
                        onClick = { navController.navigate("import") },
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
                        Box {
                            GameCard(
                                game = game,
                                coverStore = coverStore,
                                onClick = { navController.navigate("details/${game.id}") },
                                onLongClick = { menuForGame = game },
                            )
                            DropdownMenu(
                                expanded = menuForGame?.id == game.id,
                                onDismissRequest = { menuForGame = null },
                            ) {
                                DropdownMenuItem(
                                    text = { Text("Play") },
                                    onClick = {
                                        menuForGame = null
                                        navController.navigate("play?gameId=${game.id}")
                                    },
                                )
                                DropdownMenuItem(
                                    text = { Text("Details") },
                                    onClick = {
                                        menuForGame = null
                                        navController.navigate("details/${game.id}")
                                    },
                                )
                                DropdownMenuItem(
                                    text = { Text("Edit profile") },
                                    onClick = {
                                        menuForGame = null
                                        navController.navigate("profile/${game.id}")
                                    },
                                )
                                DropdownMenuItem(
                                    text = { Text("Diagnostics") },
                                    onClick = {
                                        menuForGame = null
                                        navController.navigate("diagnostics?gameId=${game.id}")
                                    },
                                )
                                DropdownMenuItem(
                                    text = { Text("Remove…") },
                                    onClick = {
                                        menuForGame = null
                                        navController.navigate("details/${game.id}")
                                    },
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun GameCard(
    game: Game,
    coverStore: CoverStore,
    onClick: () -> Unit,
    onLongClick: () -> Unit,
) {
    val cover by produceState<android.graphics.Bitmap?>(
        initialValue = null,
        game.id,
        game.folderPath,
    ) {
        value = withContext(Dispatchers.IO) {
            coverStore.loadCover(File(game.folderPath))
        }
    }
    Card(
        modifier = Modifier.combinedClickable(
            onClick = onClick,
            onLongClick = onLongClick,
        ),
    ) {
        Column(modifier = Modifier.padding(Dimens.spacingMd)) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(72.dp),
                contentAlignment = Alignment.Center,
            ) {
                val bitmap = cover
                if (bitmap != null) {
                    Image(
                        bitmap = bitmap.asImageBitmap(),
                        contentDescription = null,
                        modifier = Modifier.fillMaxSize(),
                        contentScale = ContentScale.Crop,
                    )
                } else {
                    Text(
                        text = game.engineKind.label.take(1),
                        style = MaterialTheme.typography.headlineMedium,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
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
