package io.github.akhan157.pane.ui

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.addPathNodes
import androidx.compose.ui.unit.dp

/** One pen, one weight. */
object Icons {
    private fun draw(name: String, path: String) = ImageVector.Builder(name, 24.dp, 24.dp, 24f, 24f).addPath(
        pathData = addPathNodes(path),
        stroke = SolidColor(Color.Black),
        strokeLineWidth = 1.8f,
        strokeLineCap = StrokeCap.Round,
        strokeLineJoin = StrokeJoin.Round,
    ).build()

    val Add = draw("Add", "M12 5V19M5 12H19")
    val Back = draw("Back", "M14.5 5L7.5 12L14.5 19")
    val Close = draw("Close", "M6 6L18 18M18 6L6 18")
    val Settings = draw("Settings", "M4 7H12.5M17.5 7H20M4 17H6.5M11.5 17H20M15 4.5A2.5 2.5 0 1 1 15 9.5A2.5 2.5 0 1 1 15 4.5M9 14.5A2.5 2.5 0 1 1 9 19.5A2.5 2.5 0 1 1 9 14.5")
    val More = draw("More", "M5 12H5.01M12 12H12.01M19 12H19.01")
    val Keyboard = draw("Keyboard", "M4.5 6H19.5A1.5 1.5 0 0 1 21 7.5V16.5A1.5 1.5 0 0 1 19.5 18H4.5A1.5 1.5 0 0 1 3 16.5V7.5A1.5 1.5 0 0 1 4.5 6M7 10H7.01M10.3 10H10.31M13.7 10H13.71M17 10H17.01M8 14H16")
    val Scan = draw("Scan", "M4 8.5V5.5A1.5 1.5 0 0 1 5.5 4H8.5M15.5 4H18.5A1.5 1.5 0 0 1 20 5.5V8.5M20 15.5V18.5A1.5 1.5 0 0 1 18.5 20H15.5M8.5 20H5.5A1.5 1.5 0 0 1 4 18.5V15.5M7.5 12H16.5")
    val Paste = draw("Paste", "M9 5H6.5A1.5 1.5 0 0 0 5 6.5V19.5A1.5 1.5 0 0 0 6.5 21H17.5A1.5 1.5 0 0 0 19 19.5V6.5A1.5 1.5 0 0 0 17.5 5H15M9 3H15V7H9Z")
    val Screen = draw("Screen", "M4.5 4H19.5A1.5 1.5 0 0 1 21 5.5V14.5A1.5 1.5 0 0 1 19.5 16H4.5A1.5 1.5 0 0 1 3 14.5V5.5A1.5 1.5 0 0 1 4.5 4M12 16V20M8.5 20H15.5")
    val Leave = draw("Leave", "M10 4H6A1.5 1.5 0 0 0 4.5 5.5V18.5A1.5 1.5 0 0 0 6 20H10M10 12H20M16 8L20 12L16 16")
    val Send = draw("Send", "M12 15V4M7.5 8.5L12 4L16.5 8.5M4.5 14.5V18.5A1.5 1.5 0 0 0 6 20H18A1.5 1.5 0 0 0 19.5 18.5V14.5")
    val Power = draw("Power", "M12 3.5V11.5M7.2 6.6A7.5 7.5 0 1 0 16.8 6.6")
    val Left = draw("Left", "M19 12H5M11 6L5 12L11 18")
    val Right = draw("Right", "M5 12H19M13 6L19 12L13 18")
    val Up = draw("Up", "M12 19V5M6 11L12 5L18 11")
    val Down = draw("Down", "M12 5V19M6 13L12 19L18 13")
}
