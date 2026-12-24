package io.github.akhan157.pane

/**
 * Keeps a text field on the PC equal to what the phone's keyboard believes it contains, by sending
 * only the differences. Letters therefore appear while a word is still being composed, and
 * autocorrect simply replaces them.
 */
class TextMirror(private val out: Output) {
    interface Output {
        /** Deletes around the caret, then inserts. */
        fun edit(beforeChars: Int, beforeBytes: Int, afterChars: Int, afterBytes: Int, text: String)
        /** Moves the caret by characters. */
        fun moveCaret(chars: Int)
    }

    private var sent = ""
    private var caret = 0

    /** Whatever follows belongs to a new place on the PC. */
    fun reset() {
        sent = ""
        caret = 0
    }

    fun sync(text: String, newCaret: Int) {
        if (text != sent) replaceDifference(text, newCaret)
        moveTo(newCaret)
    }

    private fun replaceDifference(text: String, newCaret: Int) {
        val shorter = minOf(text.length, sent.length)
        // Everything after the caret first: "l" typed after "l" is then a change at the caret.
        var tail = 0
        while (tail < minOf(shorter, text.length - newCaret) &&
            text[text.length - 1 - tail] == sent[sent.length - 1 - tail]
        ) tail++
        if (tail > 0 && text[text.length - tail].isLowSurrogate()) tail--
        var head = 0
        while (head < shorter - tail && text[head] == sent[head]) head++
        if (head > 0 && text[head - 1].isHighSurrogate()) head--

        val end = sent.length - tail
        moveTo(caret.coerceIn(head, end))
        val before = sent.substring(head, caret)
        val after = sent.substring(caret, end)
        out.edit(
            before.characters(), before.toByteArray().size,
            after.characters(), after.toByteArray().size,
            text.substring(head, text.length - tail),
        )
        sent = text
        caret = text.length - tail
    }

    private fun moveTo(target: Int) {
        if (target == caret) return
        val distance = sent.substring(minOf(target, caret), maxOf(target, caret)).characters()
        out.moveCaret(if (target > caret) distance else -distance)
        caret = target
    }

    private fun String.characters() = codePointCount(0, length)
}
