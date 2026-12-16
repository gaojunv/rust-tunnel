package com.rusttunnel.controller.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/**
 * 设计系统 Token。
 *
 * - [MaterialTheme.colorScheme]：M3 组件（Switch / TextField / 菜单等）读取的语义色；
 * - [RtPalette]：M3 色板之外的扩展语义色（成功 / 警告 / 危险 / 玻璃面板 / 分隔线 / 主题渐变），
 *   统一通过 [LocalRt] 下发，组件里用 `LocalRt.current` 取。
 *
 * 设计取向：深色「墨蓝」打底 + 高亮蓝主色（与启动图标 #4C9AFF 同源），卡片用细描边而非
 * 阴影分层；强调色只留给主操作与状态，避免整屏花哨。
 */
@Immutable
data class RtPalette(
    val success: Color,
    val successContainer: Color,
    val onSuccessContainer: Color,
    val warning: Color,
    val warningContainer: Color,
    val onWarningContainer: Color,
    val danger: Color,
    val dangerContainer: Color,
    val onDangerContainer: Color,
    /** 主视觉卡渐变（深色：深蓝→墨；浅色：亮蓝→靛蓝）。文字固定白色。 */
    val heroStart: Color,
    val heroEnd: Color,
    val heroBorder: Color,
    /** 会话页浮层（工具栏 / 状态胶囊 / 统计卡）半透明底色与描边。 */
    val glass: Color,
    val glassStrong: Color,
    val glassBorder: Color,
    /** 分段控件轨道底色。 */
    val track: Color,
    /** 卡片描边 / 分割线。 */
    val hairline: Color,
    /** 输入框底色。 */
    val inputBg: Color,
    /** 强调文字的柔和底色（Pill / 图标砖）。 */
    val accentSoft: Color,
)

private val DarkPalette = RtPalette(
    success = Color(0xFF3DDC97),
    successContainer = Color(0xFF103528),
    onSuccessContainer = Color(0xFFB6F5DC),
    warning = Color(0xFFFFB547),
    warningContainer = Color(0xFF3A2A10),
    onWarningContainer = Color(0xFFFFDDB0),
    danger = Color(0xFFFF6B6B),
    dangerContainer = Color(0xFF3D1717),
    onDangerContainer = Color(0xFFFFD6D6),
    heroStart = Color(0xFF1A3C6E),
    heroEnd = Color(0xFF0D1624),
    heroBorder = Color(0x2EFFFFFF),
    glass = Color(0xE00C121A),
    glassStrong = Color(0xF2111925),
    glassBorder = Color(0x1FFFFFFF),
    track = Color(0x14FFFFFF),
    hairline = Color(0x17FFFFFF),
    inputBg = Color(0xFF121A25),
    accentSoft = Color(0x244C9AFF),
)

private val LightPalette = RtPalette(
    success = Color(0xFF0E9F6E),
    successContainer = Color(0xFFD9F6EA),
    onSuccessContainer = Color(0xFF04543A),
    warning = Color(0xFFC77700),
    warningContainer = Color(0xFFFFEFD2),
    onWarningContainer = Color(0xFF5E3A00),
    danger = Color(0xFFDC3545),
    dangerContainer = Color(0xFFFFE3E5),
    onDangerContainer = Color(0xFF5E0F16),
    heroStart = Color(0xFF2563EB),
    heroEnd = Color(0xFF4338CA),
    heroBorder = Color(0x1FFFFFFF),
    glass = Color(0xEB101722),
    glassStrong = Color(0xF7141D2A),
    glassBorder = Color(0x24FFFFFF),
    track = Color(0x14101828),
    hairline = Color(0x14101828),
    inputBg = Color(0xFFF2F5FA),
    accentSoft = Color(0x1F1F6FEB),
)

val LocalRt = staticCompositionLocalOf { DarkPalette }

private val DarkColors = darkColorScheme(
    primary = Color(0xFF4C9AFF),
    onPrimary = Color(0xFF05121F),
    primaryContainer = Color(0xFF14335A),
    onPrimaryContainer = Color(0xFFD6E8FF),
    secondary = Color(0xFF9CC4FF),
    onSecondary = Color(0xFF05121F),
    secondaryContainer = Color(0xFF1B2C44),
    onSecondaryContainer = Color(0xFFD6E8FF),
    tertiary = Color(0xFF7CE0F4),
    onTertiary = Color(0xFF04202A),
    background = Color(0xFF080B10),
    onBackground = Color(0xFFEAF0F8),
    surface = Color(0xFF0C1118),
    onSurface = Color(0xFFEAF0F8),
    surfaceVariant = Color(0xFF1B2432),
    onSurfaceVariant = Color(0xFF9BA9BC),
    surfaceDim = Color(0xFF070A0E),
    surfaceBright = Color(0xFF2A3646),
    surfaceContainerLowest = Color(0xFF070A0E),
    surfaceContainerLow = Color(0xFF0E141C),
    surfaceContainer = Color(0xFF121923),
    surfaceContainerHigh = Color(0xFF17202C),
    surfaceContainerHighest = Color(0xFF1E2938),
    inverseSurface = Color(0xFFEAF0F8),
    inverseOnSurface = Color(0xFF10161F),
    outline = Color(0xFF5E6F85),
    outlineVariant = Color(0xFF263142),
    error = Color(0xFFFF6B6B),
    onError = Color(0xFF2B0505),
    errorContainer = Color(0xFF3D1717),
    onErrorContainer = Color(0xFFFFDAD6),
)

private val LightColors = lightColorScheme(
    primary = Color(0xFF1F6FEB),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFDCE9FF),
    onPrimaryContainer = Color(0xFF0A2A5E),
    secondary = Color(0xFF3D5F96),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFDCE6F7),
    onSecondaryContainer = Color(0xFF0F2947),
    tertiary = Color(0xFF0E7490),
    onTertiary = Color.White,
    background = Color(0xFFF4F6FA),
    onBackground = Color(0xFF0D1520),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF0D1520),
    surfaceVariant = Color(0xFFE8EDF4),
    onSurfaceVariant = Color(0xFF52617A),
    surfaceDim = Color(0xFFDCE2EC),
    surfaceBright = Color(0xFFFFFFFF),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF8FAFD),
    surfaceContainer = Color(0xFFF1F5FA),
    surfaceContainerHigh = Color(0xFFE9EEF5),
    surfaceContainerHighest = Color(0xFFE1E8F1),
    inverseSurface = Color(0xFF18202C),
    inverseOnSurface = Color(0xFFF1F5FA),
    outline = Color(0xFF7A8798),
    outlineVariant = Color(0xFFD8E0EA),
    error = Color(0xFFD93636),
    onError = Color.White,
    errorContainer = Color(0xFFFFE1E0),
    onErrorContainer = Color(0xFF410E0B),
)

private val RtFont = FontFamily.SansSerif

/** 文字层级：标题收紧字距，正文放宽行高，标签略加字重——桌面级工具的「紧凑但不挤」。 */
private val RtTypography = Typography(
    displaySmall = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Bold,
        fontSize = 32.sp,
        lineHeight = 38.sp,
        letterSpacing = (-0.6).sp,
    ),
    headlineMedium = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Bold,
        fontSize = 26.sp,
        lineHeight = 32.sp,
        letterSpacing = (-0.4).sp,
    ),
    headlineSmall = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.SemiBold,
        fontSize = 22.sp,
        lineHeight = 28.sp,
        letterSpacing = (-0.2).sp,
    ),
    titleLarge = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.SemiBold,
        fontSize = 20.sp,
        lineHeight = 26.sp,
        letterSpacing = (-0.1).sp,
    ),
    titleMedium = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.SemiBold,
        fontSize = 16.sp,
        lineHeight = 22.sp,
        letterSpacing = 0.sp,
    ),
    titleSmall = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.SemiBold,
        fontSize = 14.sp,
        lineHeight = 20.sp,
        letterSpacing = 0.05.sp,
    ),
    bodyLarge = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Normal,
        fontSize = 15.sp,
        lineHeight = 22.sp,
        letterSpacing = 0.1.sp,
    ),
    bodyMedium = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Normal,
        fontSize = 14.sp,
        lineHeight = 20.sp,
        letterSpacing = 0.1.sp,
    ),
    bodySmall = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Normal,
        fontSize = 12.5.sp,
        lineHeight = 18.sp,
        letterSpacing = 0.15.sp,
    ),
    labelLarge = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.SemiBold,
        fontSize = 14.sp,
        lineHeight = 18.sp,
        letterSpacing = 0.1.sp,
    ),
    labelMedium = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Medium,
        fontSize = 12.sp,
        lineHeight = 16.sp,
        letterSpacing = 0.3.sp,
    ),
    labelSmall = TextStyle(
        fontFamily = RtFont,
        fontWeight = FontWeight.Medium,
        fontSize = 11.sp,
        lineHeight = 14.sp,
        letterSpacing = 0.4.sp,
    ),
)

private val RtShapes = Shapes(
    extraSmall = RoundedCornerShape(8.dp),
    small = RoundedCornerShape(12.dp),
    medium = RoundedCornerShape(16.dp),
    large = RoundedCornerShape(22.dp),
    extraLarge = RoundedCornerShape(28.dp),
)

/** 等宽数字：统计数值刷新时不抖动。 */
val TabularNums = TextStyle(fontFeatureSettings = "tnum")

@Composable
fun RustTunnelTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    CompositionLocalProvider(LocalRt provides if (darkTheme) DarkPalette else LightPalette) {
        MaterialTheme(
            colorScheme = if (darkTheme) DarkColors else LightColors,
            typography = RtTypography,
            shapes = RtShapes,
            content = content,
        )
    }
}
