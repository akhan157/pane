package io.github.akhan157.pane.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.akhan157.pane.R

// A window at dusk: the room is dim, the light is on inside.
val Haze = Color(0xFFE6EDF2)
val Dusk = Color(0xFF17222E)
val Slate = Color(0xFF22313F)
val Lamp = Color(0xFFFFC766)
val Deep = Color(0xFF1D4E6B)

private val Light = lightColorScheme(
    primary = Deep, onPrimary = Color.White,
    primaryContainer = Color(0xFFCADDE8), onPrimaryContainer = Color(0xFF0E2E41),
    secondaryContainer = Color(0xFFCADDE8), onSecondaryContainer = Color(0xFF0E2E41),
    background = Haze, onBackground = Dusk,
    surface = Haze, onSurface = Dusk, onSurfaceVariant = Color(0xFF4B5D6B),
    surfaceVariant = Color(0xFFD5E0E8),
    surfaceContainerLowest = Color.White, surfaceContainerLow = Color(0xFFF2F6F9),
    surfaceContainer = Color(0xFFF2F6F9), surfaceContainerHigh = Color(0xFFF7FAFC),
    surfaceContainerHighest = Color(0xFFD5E0E8),
    outline = Color(0xFF6E808D), outlineVariant = Color(0xFFBECCD6),
    error = Color(0xFFB03A22), onError = Color.White,
)

private val Dark = darkColorScheme(
    primary = Lamp, onPrimary = Color(0xFF2E2003),
    primaryContainer = Color(0xFF4A3B17), onPrimaryContainer = Color(0xFFFFE3AE),
    secondaryContainer = Color(0xFF3A4C5C), onSecondaryContainer = Color(0xFFE9F0F4),
    background = Dusk, onBackground = Color(0xFFECF1F3),
    surface = Dusk, onSurface = Color(0xFFECF1F3), onSurfaceVariant = Color(0xFFA6B7C3),
    surfaceVariant = Color(0xFF2C3D4C),
    surfaceContainerLowest = Color(0xFF121B25), surfaceContainerLow = Slate,
    surfaceContainer = Slate, surfaceContainerHigh = Color(0xFF283947),
    surfaceContainerHighest = Color(0xFF2F4252),
    outline = Color(0xFF7E92A0), outlineVariant = Color(0xFF394C5B),
    error = Color(0xFFFF9B84), onError = Color(0xFF4A1206),
)

private val Bricolage = FontFamily(Font(R.font.bricolage, FontWeight.SemiBold))

private val Type = Typography().run {
    fun title(size: Int, line: Int) = TextStyle(
        fontFamily = Bricolage, fontWeight = FontWeight.SemiBold, fontSize = size.sp,
        lineHeight = line.sp, letterSpacing = (-0.01 * size).sp,
    )
    copy(
        displayLarge = title(56, 60), displaySmall = title(40, 44),
        headlineMedium = title(28, 34), headlineSmall = title(24, 30), titleLarge = title(22, 28), titleMedium = title(18, 24),
        bodyLarge = bodyLarge.copy(fontSize = 16.sp, lineHeight = 24.sp, letterSpacing = 0.sp),
        bodyMedium = bodyMedium.copy(fontSize = 14.sp, lineHeight = 20.sp, letterSpacing = 0.sp),
        labelLarge = labelLarge.copy(fontSize = 15.sp, letterSpacing = 0.sp),
    )
}

@Composable
fun PaneTheme(dark: Boolean = isSystemInDarkTheme(), content: @Composable () -> Unit) = MaterialTheme(
    colorScheme = if (dark) Dark else Light,
    typography = Type,
    shapes = Shapes(small = RoundedCornerShape(8.dp), medium = RoundedCornerShape(14.dp), large = RoundedCornerShape(20.dp)),
    content = { CompositionLocalProvider(LocalContentColor provides MaterialTheme.colorScheme.onBackground, content = content) },
)
