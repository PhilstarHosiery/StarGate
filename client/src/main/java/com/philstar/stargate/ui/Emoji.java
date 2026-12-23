package com.philstar.stargate.ui;

import com.philstar.stargate.StarGateApp;
import javafx.scene.control.Label;
import javafx.scene.image.Image;
import javafx.scene.image.ImageView;
import javafx.scene.layout.Region;
import javafx.scene.text.Text;
import javafx.scene.text.TextFlow;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.zip.ZipEntry;
import java.util.zip.ZipInputStream;

/**
 * Shows emoji as Twemoji pictures: JavaFX on Windows only draws their outlines,
 * and boxes for some of the characters that modify them.
 */
public final class Emoji {

    /** Part of a message: plain text, or one emoji if {@code picture} is set. */
    record Piece(String text, String picture) {}

    private static final int TEXT_STYLE  = 0xFE0E; // shows the character before it as text
    private static final int EMOJI_STYLE = 0xFE0F; // shows the character before it as an emoji
    private static final int JOINER      = 0x200D;

    /** Symbols below this, such as © and ™, are text unless EMOJI_STYLE follows. */
    private static final int FIRST_PICTOGRAPH = 0x2190;

    private static final double SIZE = 18;

    /** PNG files by code points, without EMOJI_STYLE, which senders often leave out. */
    private static final Map<String, byte[]> PICTURES = loadPictures();
    private static final int LONGEST = PICTURES.keySet().stream()
            .mapToInt(s -> s.codePointCount(0, s.length())).max().orElse(0);
    /** Decoded pictures; used on the JavaFX thread only. */
    private static final Map<String, Image> IMAGES = new HashMap<>();

    private Emoji() {}

    /** A wrapping node for a message. */
    public static Region createText(String message) {
        List<Piece> pieces = split(message);
        if (pieces.stream().allMatch(p -> p.picture() == null)) {
            Label label = new Label(message);
            label.setWrapText(true);
            return label;
        }
        TextFlow flow = new TextFlow();
        for (Piece piece : pieces) {
            if (piece.picture() == null) {
                Text text = new Text(piece.text());
                text.getStyleClass().add("message-text");
                flow.getChildren().add(text);
            } else {
                ImageView view = new ImageView(IMAGES.computeIfAbsent(piece.picture(), Emoji::decode));
                view.setFitWidth(SIZE);
                view.setFitHeight(SIZE);
                view.setAccessibleText(piece.text());
                view.setTranslateY(3); // it stands on the baseline otherwise
                flow.getChildren().add(view);
            }
        }
        return flow;
    }

    static List<Piece> split(String message) {
        int[] cps = message.codePoints().toArray();
        List<Piece> pieces = new ArrayList<>();
        StringBuilder text = new StringBuilder();
        int i = 0;
        while (i < cps.length) {
            // The longest emoji that starts here.
            String picture = null;
            int end = i;
            StringBuilder candidate = new StringBuilder();
            for (int j = i, length = 0; j < cps.length && length < LONGEST; j++) {
                if (cps[j] == EMOJI_STYLE) continue;
                candidate.appendCodePoint(cps[j]);
                length++;
                if (PICTURES.containsKey(candidate.toString())) {
                    picture = candidate.toString();
                    end = j + 1;
                }
            }
            int next = end < cps.length ? cps[end] : 0;
            boolean single = end == i + 1;
            if (picture == null || cps[i] == EMOJI_STYLE
                    || single && (next == TEXT_STYLE || cps[i] < FIRST_PICTOGRAPH && next != EMOJI_STYLE)) {
                text.appendCodePoint(cps[i++]);
                continue;
            }
            // Also drop what would show as a box, e.g. of a newer combined emoji.
            while (end < cps.length && (cps[end] == EMOJI_STYLE || cps[end] == JOINER)) end++;
            if (!text.isEmpty()) {
                pieces.add(new Piece(text.toString(), null));
                text.setLength(0);
            }
            pieces.add(new Piece(new String(cps, i, end - i), picture));
            i = end;
        }
        if (!text.isEmpty()) pieces.add(new Piece(text.toString(), null));
        return pieces;
    }

    private static Image decode(String picture) {
        // Twice the size, to stay sharp on scaled displays.
        return new Image(new ByteArrayInputStream(PICTURES.get(picture)), SIZE * 2, SIZE * 2, true, true);
    }

    /** Without the pictures messages are still readable, so failing is not fatal. */
    private static Map<String, byte[]> loadPictures() {
        Map<String, byte[]> pictures = new HashMap<>();
        try (InputStream in = StarGateApp.class.getResourceAsStream("twemoji.zip");
             ZipInputStream zip = new ZipInputStream(in)) {
            for (ZipEntry entry; (entry = zip.getNextEntry()) != null; ) {
                String name = entry.getName(); // e.g. "1f44d-1f3fd.png"
                if (!name.endsWith(".png")) continue;
                StringBuilder key = new StringBuilder();
                for (String hex : name.substring(0, name.length() - 4).split("-")) {
                    int cp = Integer.parseInt(hex, 16);
                    if (cp != EMOJI_STYLE) key.appendCodePoint(cp);
                }
                pictures.put(key.toString(), zip.readAllBytes());
            }
        } catch (IOException | RuntimeException e) {
            System.getLogger(Emoji.class.getName()).log(System.Logger.Level.WARNING, "No emoji pictures", e);
        }
        return pictures;
    }
}
