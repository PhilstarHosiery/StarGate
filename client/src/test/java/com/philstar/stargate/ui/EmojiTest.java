package com.philstar.stargate.ui;

import org.junit.jupiter.api.Test;

import java.util.List;
import java.util.stream.Collectors;

import static org.junit.jupiter.api.Assertions.assertEquals;

class EmojiTest {

    /** Emoji in brackets, the rest as is. */
    private static String split(String message) {
        List<Emoji.Piece> pieces = Emoji.split(message);
        assertEquals(message, pieces.stream().map(Emoji.Piece::text).collect(Collectors.joining()));
        return pieces.stream()
                .map(p -> p.picture() == null ? p.text() : "[" + p.text() + "]")
                .collect(Collectors.joining());
    }

    @Test
    void emojiAreFoundWhole() {
        assertEquals("ok [👍][😂] po", split("ok 👍😂 po"));
        assertEquals("[👍🏽]", split("👍🏽"));
        assertEquals("[❤️] [❤]", split("❤️ ❤"));
        assertEquals("[🇵🇭][🇵🇭]", split("🇵🇭🇵🇭"));
        assertEquals("[👨‍👩‍👧]", split("👨‍👩‍👧"));
        assertEquals("[1️⃣]", split("1️⃣"));
        assertEquals("[❤️‍🔥]", split("❤️‍🔥"));
        assertEquals("[👍‍][🚗]", split("👍‍🚗")); // no picture for the combination
    }

    @Test
    void ordinaryTextStaysText() {
        for (String text : List.of("", "Bilang 1 2 3 #4 *5", "Ñoño © ™ ®", "₱500\nñ", "\u2764\uFE0E")) {
            assertEquals(text, split(text));
        }
        assertEquals("[\u2122\uFE0F]", split("\u2122\uFE0F"));
    }
}
