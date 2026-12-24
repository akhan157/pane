package io.github.akhan157.pane

/** Ctrl, Alt, Shift and Super on the key row: one tap for the next key, two to keep it down. */
class Modifiers(private val key: (code: Int, pressed: Boolean) -> Unit, private val changed: () -> Unit) {
    enum class State { UP, ONCE, LOCKED }

    private val states = LinkedHashMap<Int, State>()

    val any get() = states.isNotEmpty()
    fun state(code: Int) = states[code] ?: State.UP

    fun tap(code: Int) {
        when (state(code)) {
            State.UP -> {
                states[code] = State.ONCE
                key(code, true)
            }
            State.ONCE -> states[code] = State.LOCKED
            State.LOCKED -> {
                states.remove(code)
                key(code, false)
            }
        }
        changed()
    }

    /** Another key or a click was sent. */
    fun used() = release { it == State.ONCE }

    fun releaseAll() = release { true }

    private fun release(which: (State) -> Boolean) {
        val codes = states.filterValues(which).keys.toList()
        if (codes.isEmpty()) return
        for (code in codes.asReversed()) {
            states.remove(code)
            key(code, false)
        }
        changed()
    }
}
