package dev.nexarch.ui

import androidx.compose.foundation.layout.padding
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.navigation.NavController
import androidx.navigation.NavType
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import androidx.navigation.navArgument
import dev.nexarch.NexArchApplication
import dev.nexarch.R
import dev.nexarch.ui.browse.FileBrowserScreen
import dev.nexarch.ui.details.GameDetailsScreen
import dev.nexarch.ui.diagnostics.DiagnosticsScreen
import dev.nexarch.ui.import.ImportWizardScreen
import dev.nexarch.ui.library.LibraryScreen
import dev.nexarch.ui.onboarding.OnboardingScreen
import dev.nexarch.ui.play.PlayScreen
import dev.nexarch.ui.settings.ProfileEditorScreen
import dev.nexarch.ui.settings.SettingsScreen
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch

/**
 * Shell navigation graph (plan §3.4). Until onboarding completes,
 * the onboarding screen replaces the graph; choosing "add a game"
 * there routes into the folder picker once the gate lifts.
 */
@Composable
fun NexNavHost() {
    val context = LocalContext.current
    val container = remember(context) {
        (context.applicationContext as NexArchApplication).container
    }
    val onboardingDone by container.settings.onboardingDone.collectAsState(initial = false)
    val navController = rememberNavController()
    var pendingPick by remember { mutableStateOf(false) }
    var pendingBrowse by remember { mutableStateOf(false) }
    var pendingFolder by remember { mutableStateOf<String?>(null) }

    // Onboarding finish actions (§7.9): folder pick → picker-mode
    // browser, "Browse files" → browser, Downloads offer → import
    // wizard prefilled with that folder. All three are consumed
    // here once onboarding_done flips, never dropped.
    LaunchedEffect(onboardingDone, pendingPick, pendingBrowse, pendingFolder) {
        if (!onboardingDone) return@LaunchedEffect
        when {
            pendingFolder != null -> {
                container.pendingImportFolder.value = pendingFolder
                pendingFolder = null
                navController.navigate("import")
            }
            pendingPick -> {
                pendingPick = false
                navController.navigate("browse?pick=true")
            }
            pendingBrowse -> {
                pendingBrowse = false
                navController.navigate("browse")
            }
        }
    }

    // Import-service completions ask to open the new game (plan §17.2).
    // Keyed on onboardingDone so a completion arriving during
    // onboarding is delivered when the gate lifts, not dropped.
    LaunchedEffect(container.pendingOpenGame, onboardingDone) {
        container.pendingOpenGame.collect { id ->
            if (id != null && onboardingDone) {
                container.pendingOpenGame.value = null
                navController.navigate("details/$id")
            }
        }
    }

    // Deep links and VIEW intents (plan §9.1, Appendix A.4). Everything
    // arrives as a tap-equivalent navigation — users never type these.
    LaunchedEffect(container.pendingDeepLink) {
        container.pendingDeepLink.collect { link ->
            if (link != null && onboardingDone) {
                container.pendingDeepLink.value = null
                when {
                    link.startsWith("nexarch://play/") ->
                        navController.navigate(
                            "play?gameId=${link.removePrefix("nexarch://play/")}",
                        )
                    link.startsWith("nexarch://import") ->
                        navController.navigate("import")
                    link.startsWith("nexarch://diagnostics") -> {
                        val suffix = link.removePrefix("nexarch://diagnostics").trim('/')
                        if (suffix.isNotEmpty()) {
                            navController.navigate("diagnostics?gameId=$suffix")
                        } else {
                            navController.navigate("diagnostics")
                        }
                    }
                    else -> {
                        container.pendingImportUri.value = android.net.Uri.parse(link)
                        navController.navigate("import")
                    }
                }
            }
        }
    }

    // Previous run died uncleanly: one-time recovery dialog (§16.5).
    var showCrash by remember { mutableStateOf(false) }
    LaunchedEffect(container.previousRunCrashed) {
        container.previousRunCrashed.collect { crashed ->
            if (crashed) showCrash = true
        }
    }
    if (showCrash) {
        AlertDialog(
            onDismissRequest = {
                showCrash = false
                container.previousRunCrashed.value = false
            },
            title = { Text(stringResource(R.string.nav_welcome_back)) },
            text = {
                Text(stringResource(R.string.nav_nexarch_closed_unexpectedly_last_time_your_library_and_g))
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        showCrash = false
                        container.previousRunCrashed.value = false
                        navController.navigate("diagnostics")
                    },
                ) { Text(stringResource(R.string.nav_view_diagnostics)) }
            },
            dismissButton = {
                TextButton(
                    onClick = {
                        showCrash = false
                        container.previousRunCrashed.value = false
                    },
                ) { Text(stringResource(R.string.nav_dismiss)) }
            },
        )
    }

    if (!onboardingDone) {
        OnboardingScreen(container.settings) { pickFolder, browse, folderPath ->
            pendingPick = pickFolder
            pendingBrowse = browse
            pendingFolder = folderPath
        }
        return
    }

    NavHost(
        navController = navController,
        startDestination = "library",
        enterTransition = {
            androidx.compose.animation.fadeIn(
                animationSpec = androidx.compose.animation.core.tween(220),
            ) + androidx.compose.animation.slideInHorizontally(
                animationSpec = androidx.compose.animation.core.tween(220),
            ) { it }
        },
        exitTransition = {
            androidx.compose.animation.fadeOut(
                animationSpec = androidx.compose.animation.core.tween(220),
            )
        },
        popEnterTransition = {
            androidx.compose.animation.fadeIn(
                animationSpec = androidx.compose.animation.core.tween(220),
            )
        },
        popExitTransition = {
            androidx.compose.animation.fadeOut(
                animationSpec = androidx.compose.animation.core.tween(220),
            ) + androidx.compose.animation.slideOutHorizontally(
                animationSpec = androidx.compose.animation.core.tween(220),
            ) { -it }
        },
    ) {
        composable("library") {
            val checkOnLaunch by androidx.compose.runtime.produceState(
                initialValue = true,
            ) {
                value = container.settings.current().checkLibraryOnLaunch
            }
            LibraryScreen(
                navController,
                container.libraryRepository,
                container.coverStore,
                checkOnLaunch = checkOnLaunch,
            )
        }
        composable("details/{gameId}") { entry ->
            GameDetailsScreen(
                navController = navController,
                repository = container.libraryRepository,
                coverStore = container.coverStore,
                gameId = entry.arguments?.getString("gameId").orEmpty(),
            )
        }
        composable(
            route = "play?gameId={gameId}&exe={exe}",
            arguments = listOf(
                navArgument("gameId") {
                    type = NavType.StringType
                    nullable = true
                    defaultValue = null
                },
                navArgument("exe") {
                    type = NavType.StringType
                    nullable = true
                    defaultValue = null
                },
            ),
        ) { entry ->
            PlayScreen(
                container,
                entry.arguments?.getString("gameId"),
                entry.arguments?.getString("exe"),
                navController,
            )
        }
        composable("settings") {
            SettingsScreen(container.settings, navController) { navController.popBackStack() }
        }
        composable("profile/{target}") { entry ->
            ProfileEditorScreen(
                container = container,
                target = entry.arguments?.getString("target").orEmpty(),
                navController = navController,
            )
        }
        composable(
            route = "browse?pick={pick}&action={action}&target={target}",
            arguments = listOf(
                navArgument("pick") {
                    type = NavType.BoolType
                    defaultValue = false
                },
                navArgument("action") {
                    type = NavType.StringType
                    defaultValue = ""
                },
                navArgument("target") {
                    type = NavType.StringType
                    defaultValue = ""
                },
            ),
        ) { entry ->
            val action = entry.arguments?.getString("action").orEmpty()
            val recents by container.settings.recentExes.collectAsState(
                initial = emptyList<dev.nexarch.data.settings.RecentExe>(),
            )
            val libraryRoots by container.settings.libraryRoots.collectAsState(
                initial = emptyList<String>(),
            )
            val browseScope = androidx.compose.runtime.rememberCoroutineScope()
            FileBrowserScreen(
                pick = entry.arguments?.getBoolean("pick") ?: false,
                onPicked = { file ->
                    val key = when (action) {
                        "relink" -> "relink_folder"
                        "relocate" -> "relocate_dest"
                        "libraryroot" -> "library_root"
                        "dest" -> "dest_folder"
                        else -> "picked_folder"
                    }
                    navController.previousBackStackEntry?.savedStateHandle
                        ?.set(key, file.absolutePath)
                    navController.popBackStack()
                },
                onBack = { navController.popBackStack() },
                savedStateHandle = entry.savedStateHandle,
                recents = recents,
                libraryRoots = libraryRoots.map { java.io.File(it) },
                onRunExe = { file ->
                    browseScope.launch {
                        container.settings.recordRecentExe(file.absolutePath)
                    }
                    navController.navigate(
                        "play?exe=${android.net.Uri.encode(file.absolutePath)}",
                    )
                },
                onAddToLibrary = { folder ->
                    browseScope.launch {
                        folder.listFiles()
                            ?.filter { it.name.endsWith(".exe", true) }
                            ?.forEach { container.settings.recordRecentExe(it.absolutePath) }
                    }
                    container.pendingImportFolder.value = folder.absolutePath
                    navController.navigate("import")
                },
                onOpenSettings = { navController.navigate("settings") },
            )
        }
        composable("import") { ImportWizardScreen(navController, container) }
        composable(
            route = "diagnostics?gameId={gameId}",
            arguments = listOf(
                navArgument("gameId") {
                    type = NavType.StringType
                    nullable = true
                    defaultValue = null
                },
            ),
        ) { entry ->
            DiagnosticsScreen(
                container = container,
                gameId = entry.arguments?.getString("gameId"),
                onBack = { navController.popBackStack() },
            )
        }
    }
}

