package com.ai.plugin.ano.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp

private val LightColors = lightColorScheme(
    primary = Color(0xFFD6523F),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFF8E8E4),
    onPrimaryContainer = Color(0xFF382A28),
    secondary = Color(0xFF48685C),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFE4EEE8),
    onSecondaryContainer = Color(0xFF1B3026),
    tertiary = Color(0xFF9A612D),
    onTertiary = Color.White,
    tertiaryContainer = Color(0xFFF5E5D5),
    onTertiaryContainer = Color(0xFF39210D),
    background = Color(0xFFFBFAF8),
    onBackground = Color(0xFF252321),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF252321),
    surfaceVariant = Color(0xFFF1EFED),
    onSurfaceVariant = Color(0xFF6D6763),
    outline = Color(0xFF857D78),
    outlineVariant = Color(0xFFE5E0DC),
    error = Color(0xFFBA1A1A),
    errorContainer = Color(0xFFFFDAD6),
    onErrorContainer = Color(0xFF410002)
)

private val DarkColors = darkColorScheme(
    primary = Color(0xFFC7F36B),
    onPrimary = Color(0xFF1D2712),
    primaryContainer = Color(0xFF394823),
    onPrimaryContainer = Color(0xFFE4FFA8),
    secondary = Color(0xFF9CC8AF),
    onSecondary = Color(0xFF123126),
    secondaryContainer = Color(0xFF263D31),
    onSecondaryContainer = Color(0xFFC3EBD2),
    tertiary = Color(0xFFE9A56E),
    onTertiary = Color(0xFF41210D),
    tertiaryContainer = Color(0xFF5D371C),
    onTertiaryContainer = Color(0xFFFFDCC1),
    background = Color(0xFF121513),
    onBackground = Color(0xFFE8EBE7),
    surface = Color(0xFF171C19),
    onSurface = Color(0xFFE8EBE7),
    surfaceVariant = Color(0xFF252B27),
    onSurfaceVariant = Color(0xFFADB5AF),
    outline = Color(0xFF7B847D),
    outlineVariant = Color(0xFF353C37),
    error = Color(0xFFFFB4AB),
    errorContainer = Color(0xFF93000A),
    onErrorContainer = Color(0xFFFFDAD6)
)

private val AnoShapes = Shapes(
    extraSmall = RoundedCornerShape(6.dp),
    small = RoundedCornerShape(10.dp),
    medium = RoundedCornerShape(16.dp),
    large = RoundedCornerShape(22.dp),
    extraLarge = RoundedCornerShape(28.dp)
)

@Composable
fun AnoTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = if (isSystemInDarkTheme()) DarkColors else LightColors,
        shapes = AnoShapes,
        content = content
    )
}
