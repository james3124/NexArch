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
    // Saveable pending onboarding actions (guard-audit M5): rotation/
    // process death between the onboarding callback and the
    // onboardingDone emission must not drop the chosen action.
    var pendingPick by androidx.compose.runtime.saveable.rememberSaveable {
        mutableStateOf(false)
    }
    var pendingBrowse by androidx.compose.runtime.saveable.rememberSaveable {
        mutableStateOf(false)
    }
    var pendingFolder by androidx.compose.runtime.saveable.rememberSaveable {
        mutableStateOf<String?>(null)
    }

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
                navController.navigate("details/${android.net.Uri.encode(id)}")
            }
        }
    }

    // Deep links and VIEW intents (plan §9.1, Appendix A.4). Everything
    // arrives as a tap-equivalent navigation — users never type these.
    // Keyed on onboardingDone (guard-audit H1): without it, a cold-start
    // link collected while onboarding shows suspends forever and the
    // flip to done never restarts the effect — the link was lost.
    LaunchedEffect(container.pendingDeepLink, onboardingDone) {
        container.pendingDeepLink.collect { link ->
            if (link != null && onboardingDone) {
                container.pendingDeepLink.value = null
                val bareId = Regex("^[A-Za-z0-9_-]+$")
                when {
                    link.startsWith("nexarch://play/") -> {
                        val id = link.removePrefix("nexarch://play/")
                            .substringBefore('?').trim('/')
                        if (bareId.matches(id)) {
                            navController.navigate(
                                "play?gameId=${android.net.Uri.encode(id)}",
                            )
                        }
                    }
                    link == "nexarch://import" || link.startsWith("nexarch://import?") ->
                        navController.navigate("import")
                    link.startsWith("nexarch://diagnostics") -> {
                        val suffix = link.removePrefix("nexarch://diagnostics")
                            .substringBefore('?').trim('/')
                        if (suffix.isEmpty()) {
                            navController.navigate("diagnostics")
                        } else if (bareId.matches(suffix)) {
                            navController.navigate(
                                "diagnostics?gameId=${android.net.Uri.encode(suffix)}",
                            )
                        }
                    }
                    // Unknown nexarch:// links are ignored, not routed
                    // to the wizard as garbage file URIs (guard-audit L7).
                    link.startsWith("nexarch://") -> Unit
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
                        // Route via pendingDeepLink (guard-audit H5):
                        // during onboarding the NavHost is not composed
                        // yet, so a direct navigate() here crashes.
                        container.pendingDeepLink.value = "nexarch://diagnostics"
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
            // Start false (guard-audit L5): the persisted value arrives
            // async; initial true would run the sweep once even when
            // the user disabled check-on-launch.
            val checkOnLaunch by androidx.compose.runtime.produceState(
                initialValue = false,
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
            SettingsScreen(container.settings, navController, container.appScope) {
                navController.popBackStack()
            }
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
            // appScope (not rememberCoroutineScope): navigation away
            // must not cancel the recents write mid-flight (guard-audit M3).
            val browseScope = container.appScope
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
                onAddToLibrary = { exe ->
                    browseScope.launch {
                        container.settings.recordRecentExe(exe.absolutePath)
                    }
                    container.pendingImportFolder.value =
                        exe.parentFile?.absolutePath ?: exe.absolutePath
                    container.pendingImportExe.value = exe.name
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

