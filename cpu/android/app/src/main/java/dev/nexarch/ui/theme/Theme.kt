package dev.nexarch.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable

private val DarkScheme = darkColorScheme(
    background = ShellBackgroundDark,
    surface = ShellSurfaceDark,
    surfaceVariant = ShellSurfaceVariantDark,
    onBackground = ShellOnSurfaceDark,
    onSurface = ShellOnSurfaceDark,
    onSurfaceVariant = ShellOnSurfaceVariantDark,
    primary = ShellAccentDark,
    onPrimary = ShellBackgroundDark,
    tertiary = ShellOkDark,
    error = ShellErrorDark,
    onError = ShellSurfaceDark,
)

private val LightScheme = lightColorScheme(
    background = ShellBackgroundLight,
    surface = ShellSurfaceLight,
    surfaceVariant = ShellSurfaceVariantLight,
    onBackground = ShellOnSurfaceLight,
    onSurface = ShellOnSurfaceLight,
    onSurfaceVariant = ShellOnSurfaceVariantLight,
    primary = ShellAccentLight,
    onPrimary = ShellSurfaceLight,
    tertiary = ShellOkLight,
    error = ShellErrorLight,
    onError = ShellSurfaceLight,
)

/** NexArch Shell theme (plan §6). A fixed scheme per system mode;
 *  dynamic colour is deliberately not used — games read better
 *  against a neutral, stable chrome. */
@Composable
fun NexArchTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    MaterialTheme(
        colorScheme = if (darkTheme) DarkScheme else LightScheme,
        typography = ShellTypography,
        shapes = Shapes(
            extraSmall = RoundedCornerShape(Dimens.spacingSm),
            small = RoundedCornerShape(Dimens.spacingMd),
            medium = RoundedCornerShape(Dimens.cardRadius),
            large = RoundedCornerShape(Dimens.sheetRadius),
        ),
        content = content,
    )
}
