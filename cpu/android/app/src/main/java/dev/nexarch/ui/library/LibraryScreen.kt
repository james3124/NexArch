package dev.nexarch.ui.library

import android.content.res.Configuration
import android.graphics.Bitmap
import androidx.compose.foundation.Image
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.verticalScroll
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
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.nexarch.R
import dev.nexarch.data.files.CoverStore
import dev.nexarch.domain.library.GameSort
import dev.nexarch.domain.library.LibraryRepository
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.GameState
import dev.nexarch.ui.theme.Dimens
import dev.nexarch.ui.viewModelFactory
import dev.nexarch.util.Paths
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import java.io.File

/** Library grid (plan §7.1): skeleton loading, debounced search,
 *  sort menu, pull-to-refresh stat sweep, wide-screen rail,
 *  degraded-access banner, long-press game menu. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun LibraryScreen(
    navController: androidx.navigation.NavController,
    repository: LibraryRepository,
    coverStore: CoverStore,
    checkOnLaunch: Boolean = true,
) {
    val viewModel: LibraryViewModel = viewModel(
        factory = viewModelFactory {
            val handle = runCatching {
                navController.getBackStackEntry("library").savedStateHandle
            }.getOrNull()
            LibraryViewModel(repository, handle)
        },
    )
    LaunchedEffect(checkOnLaunch) { if (checkOnLaunch) viewModel.refresh() }

    val games by viewModel.games.collectAsState()
    val query = viewModel.query
    var debouncedQuery by remember { mutableStateOf("") }
    LaunchedEffect(query) {
        delay(150)
        debouncedQuery = query
    }
    var menuForGame by remember { mutableStateOf<Game?>(null) }
    var sortMenuOpen by remember { mutableStateOf(false) }
    var removeConfirmFor by remember { mutableStateOf<Game?>(null) }

    val visible = if (debouncedQuery.isBlank()) {
        games
    } else {
        games.filter { it.title.contains(debouncedQuery, ignoreCase = true) }
    }

    removeConfirmFor?.let { target ->
        androidx.compose.material3.AlertDialog(
            onDismissRequest = { removeConfirmFor = null },
            title = { Text(stringResource(R.string.library_remove_title, target.title)) },
            text = {
                Text(stringResource(R.string.library_only_the_library_entry_is_removed_the_game_files_and_its))
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        removeConfirmFor = null
                        viewModel.removeGame(target.id)
                    },
                ) { Text(stringResource(R.string.details_remove_entry_only)) }
            },
            dismissButton = {
                TextButton(onClick = { removeConfirmFor = null }) { Text(stringResource(R.string.browse_cancel)) }
            },
        )
    }

    val context = LocalContext.current
    val hasAccess by produceState(initialValue = true) {
        value = withContext(Dispatchers.IO) { Paths.hasAllFilesAccess(context) }
    }
    val landscape = LocalConfiguration.current.orientation == Configuration.ORIENTATION_LANDSCAPE
    val padH = if (landscape) Dimens.screenPaddingLandscape else Dimens.screenPadding
    // §6.4: 160dp portrait / 200dp landscape card grid.
    val gridMinSize = if (landscape) 200.dp else 160.dp

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.library_title)) },
                actions = {
                    Box {
                        TextButton(onClick = { sortMenuOpen = true }) {
                            Text(sortLabel(viewModel.sort))
                        }
                        DropdownMenu(
                            expanded = sortMenuOpen,
                            onDismissRequest = { sortMenuOpen = false },
                        ) {
                            GameSort.entries.forEach { option ->
                                DropdownMenuItem(
                                    text = { Text(sortLabel(option)) },
                                    onClick = {
                                        viewModel.updateSort(option)
                                        sortMenuOpen = false
                                    },
                                )
                            }
                        }
                    }
                    TextButton(onClick = { navController.navigate("diagnostics") }) {
                        Text(stringResource(R.string.details_diagnostics))
                    }
                    TextButton(onClick = { navController.navigate("browse?pick=false") }) {
                        Text(stringResource(R.string.library_browse))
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
        androidx.compose.foundation.layout.BoxWithConstraints(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
        ) {
            val wide = maxWidth >= 600.dp
            Row(modifier = Modifier.fillMaxSize()) {
                if (wide) {
                    NavigationRail {
                        NavigationRailItem(
                            selected = true,
                            onClick = {},
                            icon = { Text(stringResource(R.string.library_empty_text)) },
                            label = { Text(stringResource(R.string.library_library)) },
                        )
                        NavigationRailItem(
                            selected = false,
                            onClick = { navController.navigate("diagnostics") },
                            icon = { Text(stringResource(R.string.library_empty_text_2)) },
                            label = { Text(stringResource(R.string.details_diagnostics)) },
                        )
                        NavigationRailItem(
                            selected = false,
                            onClick = { navController.navigate("browse?pick=false") },
                            icon = { Text(stringResource(R.string.library_empty_text_3)) },
                            label = { Text(stringResource(R.string.library_browse)) },
                        )
                        NavigationRailItem(
                            selected = false,
                            onClick = { navController.navigate("settings") },
                            icon = { Text(stringResource(R.string.library_empty_text_4)) },
                            label = { Text(stringResource(R.string.settings_title)) },
                        )
                    }
                }
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxSize(),
                    contentAlignment = Alignment.TopCenter,
                ) {
                    Column(
                        modifier = Modifier
                            .widthIn(max = Dimens.maxContentWidth)
                            .fillMaxWidth(),
                    ) {
                        OutlinedTextField(
                            value = query,
                            onValueChange = viewModel::updateQuery,
                            placeholder = { Text(stringResource(R.string.library_search_games)) },
                            singleLine = true,
                            trailingIcon = {
                                if (query.isNotEmpty()) {
                                    TextButton(onClick = { viewModel.updateQuery("") }) {
                                        Text(stringResource(R.string.library_empty_text_5))
                                    }
                                }
                            },
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = padH, vertical = Dimens.spacingSm),
                        )
                        if (!hasAccess) {
                            Row(
                                modifier = Modifier.padding(horizontal = padH),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(stringResource(R.string.browse_limited_storage_access_some_folders_may_be_unavailable),
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.error,
                                    modifier = Modifier.weight(1f),
                                )
                                TextButton(onClick = { navController.navigate("settings") }) {
                                    Text(stringResource(R.string.settings_title))
                                }
                            }
                        }
                        when {
                            viewModel.loading && games.isEmpty() -> {
                                LazyVerticalGrid(
                                    columns = GridCells.Adaptive(minSize = gridMinSize),
                                    contentPadding = PaddingValues(padH),
                                    horizontalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
                                    verticalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
                                    modifier = Modifier.fillMaxSize(),
                                ) {
                                    items(6) {
                                        Surface(
                                            color = MaterialTheme.colorScheme.surfaceVariant,
                                            modifier = Modifier.height(150.dp),
                                        ) {}
                                    }
                                }
                            }
                            visible.isEmpty() && debouncedQuery.isNotBlank() -> {
                                Column(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .padding(padH),
                                    verticalArrangement = Arrangement.Center,
                                    horizontalAlignment = Alignment.CenterHorizontally,
                                ) {
                                    Text(
                                        stringResource(R.string.library_no_matches, debouncedQuery),
                                        style = MaterialTheme.typography.titleMedium,
                                        textAlign = TextAlign.Center,
                                    )
                                    Button(
                                        onClick = { viewModel.updateQuery("") },
                                        modifier = Modifier.padding(top = Dimens.spacingMd),
                                    ) {
                                        Text(stringResource(R.string.library_clear_search))
                                    }
                                }
                            }
                            visible.isEmpty() -> {
                                PullToRefreshBox(
                                    isRefreshing = viewModel.refreshing,
                                    onRefresh = { viewModel.refresh() },
                                    modifier = Modifier.fillMaxSize(),
                                ) {
                                Column(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .verticalScroll(androidx.compose.foundation.rememberScrollState())
                                        .padding(padH),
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
                                }
                            }
                            else -> {
                                PullToRefreshBox(
                                    isRefreshing = viewModel.refreshing,
                                    onRefresh = { viewModel.refresh() },
                                    modifier = Modifier.fillMaxSize(),
                                ) {
                                    LazyVerticalGrid(
                                        columns = GridCells.Adaptive(minSize = gridMinSize),
                                        contentPadding = PaddingValues(padH),
                                        horizontalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
                                        verticalArrangement = Arrangement.spacedBy(Dimens.spacingMd),
                                        modifier = Modifier.fillMaxSize(),
                                    ) {
                                        items(visible, key = { it.id }) { game ->
                                            Box {
                                                GameCard(
                                                    game = game,
                                                    coverStore = coverStore,
                                                    onClick = {
                                                        navController.navigate("details/${game.id}")
                                                    },
                                                    onLongClick = { menuForGame = game },
                                                    onPlay = {
                                                        navController.navigate(
                                                            "play?gameId=${game.id}",
                                                        )
                                                    },
                                                )
                                                DropdownMenu(
                                                    expanded = menuForGame?.id == game.id,
                                                    onDismissRequest = { menuForGame = null },
                                                ) {
                                                    DropdownMenuItem(
                                                        text = { Text(stringResource(R.string.play_title)) },
                                                        onClick = {
                                                            menuForGame = null
                                                            navController.navigate(
                                                                "play?gameId=${game.id}",
                                                            )
                                                        },
                                                    )
                                                    DropdownMenuItem(
                                                        text = { Text(stringResource(R.string.library_details)) },
                                                        onClick = {
                                                            menuForGame = null
                                                            navController.navigate(
                                                                "details/${game.id}",
                                                            )
                                                        },
                                                    )
                                                    DropdownMenuItem(
                                                        text = { Text(stringResource(R.string.details_edit_profile)) },
                                                        onClick = {
                                                            menuForGame = null
                                                            navController.navigate(
                                                                "profile/${game.id}",
                                                            )
                                                        },
                                                    )
                                                    DropdownMenuItem(
                                                        text = { Text(stringResource(R.string.details_diagnostics)) },
                                                        onClick = {
                                                            menuForGame = null
                                                            navController.navigate(
                                                                "diagnostics?gameId=${game.id}",
                                                            )
                                                        },
                                                    )
                                                    DropdownMenuItem(
                                                        text = { Text(stringResource(R.string.library_remove_from_library)) },
                                                        onClick = {
                                                            menuForGame = null
                                                            removeConfirmFor = game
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
                }
            }
        }
    }
}

@OptIn(androidx.compose.foundation.ExperimentalFoundationApi::class)
@Composable
private fun GameCard(
    game: Game,
    coverStore: CoverStore,
    onClick: () -> Unit,
    onLongClick: () -> Unit,
    onPlay: () -> Unit,
) {
    val cover by produceState<Bitmap?>(
        initialValue = null,
        game.id,
        game.folderPath,
    ) {
        value = withContext(Dispatchers.IO) {
            coverStore.loadCover(File(game.folderPath))
        }
    }
    Card(
        modifier = Modifier
            .fillMaxWidth()
            .combinedClickable(onClick = onClick, onLongClick = onLongClick)
            .semantics {
                contentDescription =
                    "${game.title}, ${game.engineKind.label}, ${game.state.label}"
            },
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
                Button(
                    onClick = onPlay,
                    modifier = Modifier
                        .align(Alignment.BottomEnd)
                        .padding(Dimens.spacingXs)
                        .semantics { contentDescription = "Play ${game.title}" },
                ) {
                    androidx.compose.foundation.Image(
                        painter = androidx.compose.ui.res.painterResource(R.drawable.ic_play),
                        contentDescription = "Play ${game.title}",
                        modifier = Modifier.height(20.dp),
                    )
                }
            }
            Text(
                text = game.title,
                style = MaterialTheme.typography.titleMedium,
                maxLines = 2,
                overflow = androidx.compose.ui.text.style.TextOverflow.Ellipsis,
            )
            Text(
                text = stringResource(R.string.library_card_meta, game.engineKind.label, formatBytes(game.sizeBytes)),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            game.lastPlayedAt?.let { lastPlayed ->
                Text(stringResource(R.string.library_last_played) + java.text.SimpleDateFormat(
                        "MMM d",
                        java.util.Locale.US,
                    ).format(java.util.Date(lastPlayed)),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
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
