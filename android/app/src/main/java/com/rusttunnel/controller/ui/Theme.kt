package com.rusttunnel.controller.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

private val DarkColors = darkColorScheme(
    primary = Color(0xFF7CB8FF),
    onPrimary = Color(0xFF001B33),
    primaryContainer = Color(0xFF123A5C),
    onPrimaryContainer = Color(0xFFD3E7FF),
    secondary = Color(0xFF9FCBFF),
    onSecondary = Color(0xFF001B33),
    secondaryContainer = Color(0xFF24384B),
    onSecondaryContainer = Color(0xFFD3E7FF),
    background = Color(0xFF0E1116),
    onBackground = Color(0xFFE5EAF1),
    surface = Color(0xFF161B22),
    onSurface = Color(0xFFE5EAF1),
    surfaceVariant = Color(0xFF232A34),
    onSurfaceVariant = Color(0xFFB8C2CF),
    surfaceDim = Color(0xFF0B0E13),
    surfaceBright = Color(0xFF343E4A),
    surfaceContainerLowest = Color(0xFF090C10),
    surfaceContainerLow = Color(0xFF121820),
    surfaceContainer = Color(0xFF181F28),
    surfaceContainerHigh = Color(0xFF1F2833),
    surfaceContainerHighest = Color(0xFF28323E),
    inverseSurface = Color(0xFFE5EAF1),
    inverseOnSurface = Color(0xFF1A2028),
    outline = Color(0xFF46505C),
    outlineVariant = Color(0xFF2E3844),
    error = Color(0xFFFF8A80),
    onError = Color(0xFF2A0000),
    errorContainer = Color(0xFF5C1A17),
    onErrorContainer = Color(0xFFFFDAD6),
)

private val LightColors = lightColorScheme(
    primary = Color(0xFF1F5FAF),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFD5E4FF),
    onPrimaryContainer = Color(0xFF001B3B),
    secondary = Color(0xFF3F6B9C),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFD9E6F6),
    onSecondaryContainer = Color(0xFF0B2740),
    background = Color(0xFFF7F9FC),
    onBackground = Color(0xFF191C20),
    surface = Color.White,
    onSurface = Color(0xFF191C20),
    surfaceVariant = Color(0xFFE1E7EF),
    onSurfaceVariant = Color(0xFF444A52),
    surfaceDim = Color(0xFFD8DEE7),
    surfaceBright = Color.White,
    surfaceContainerLowest = Color.White,
    surfaceContainerLow = Color(0xFFF1F4F9),
    surfaceContainer = Color(0xFFEBEFF5),
    surfaceContainerHigh = Color(0xFFE4E9F1),
    surfaceContainerHighest = Color(0xFFDDE3EC),
    inverseSurface = Color(0xFF2C3138),
    inverseOnSurface = Color(0xFFF1F4F9),
    outline = Color(0xFF74808F),
    outlineVariant = Color(0xFFC4CDD9),
    error = Color(0xFFB3261E),
    onError = Color.White,
    errorContainer = Color(0xFFF9DEDC),
    onErrorContainer = Color(0xFF410E0B),
)

@Composable
fun RustTunnelTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    MaterialTheme(
        colorScheme = if (darkTheme) DarkColors else LightColors,
        content = content,
    )
}
