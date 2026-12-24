package io.github.akhan157.pane

import org.junit.Assert.assertEquals
import org.junit.Test
import kotlin.random.Random

class TypingTest {
    /** A text field as the PC would keep it. */
    private class Field : TextMirror.Output {
        val text = StringBuilder()
        var caret = 0
        var edits = 0

        override fun edit(beforeChars: Int, beforeBytes: Int, afterChars: Int, afterBytes: Int, text: String) {
            edits++
            val start = this.text.offsetByCodePoints(caret, -beforeChars)
            val end = this.text.offsetByCodePoints(caret, afterChars)
            assertEquals(beforeBytes, this.text.substring(start, caret).toByteArray().size)
            assertEquals(afterBytes, this.text.substring(caret, end).toByteArray().size)
            this.text.replace(start, end, text)
            caret = start + text.length
        }

        override fun moveCaret(chars: Int) { caret = text.offsetByCodePoints(caret, chars) }
    }

    private val field = Field()
    private val mirror = TextMirror(field)

    private fun type(text: String, caret: Int = text.length) {
        mirror.sync(text, caret)
        assertEquals(text, field.text.toString())
        assertEquals(caret, field.caret)
    }

    @Test fun lettersAppearOneByOne() {
        for (i in 1..5) type("hello".take(i))
        assertEquals(5, field.edits)
        type("hello") // Finishing the word changes nothing.
        assertEquals(5, field.edits)
    }

    @Test fun autocorrectReplacesTheWord() {
        type("say teh"); type("say the ")
    }

    @Test fun editsInTheMiddle() {
        type("one three"); type("one three", 4); type("one two three", 8); type("onetwo three", 3); type("", 0)
    }

    @Test fun emojiAndAccentsAreWholeCharacters() {
        type("é"); type("é😀"); type("é😁"); type("é😁x", 1); type("é"); type("日本語"); type("日本")
    }

    @Test fun anyEditEndsUpIdentical() {
        val random = Random(7)
        val alphabet = listOf("a", "a", "b", " ", "é", "😀", "😁", "日")
        var parts = listOf<String>()
        repeat(3000) {
            val from = random.nextInt(parts.size + 1)
            val to = (from + random.nextInt(4)).coerceAtMost(parts.size)
            parts = (parts.take(from) + List(random.nextInt(4)) { alphabet.random(random) } + parts.drop(to)).take(30)
            type(parts.joinToString(""), parts.take(random.nextInt(parts.size + 1)).joinToString("").length)
        }
    }

    @Test fun modifiersApplyOnceOrStay() {
        val keys = ArrayList<String>()
        val m = Modifiers({ code, down -> keys += "$code$down" }) {}
        m.tap(29); m.used()
        assertEquals(listOf("29true", "29false"), keys)
        m.tap(29); m.tap(29); m.used()
        assertEquals(Modifiers.State.LOCKED, m.state(29))
        m.tap(29)
        assertEquals(listOf("29true", "29false", "29true", "29false"), keys)
        m.tap(56); m.releaseAll()
        assertEquals("56false", keys.last())
    }
}
