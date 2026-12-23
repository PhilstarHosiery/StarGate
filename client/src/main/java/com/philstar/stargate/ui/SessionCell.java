package com.philstar.stargate.ui;

import com.philstar.stargate.AppState;
import com.philstar.stargate.proto.ChatSession;
import javafx.geometry.Insets;
import javafx.geometry.Pos;
import javafx.scene.control.Label;
import javafx.scene.control.ListCell;
import javafx.scene.layout.HBox;
import javafx.scene.layout.Priority;
import javafx.scene.layout.Region;
import javafx.scene.layout.VBox;

/**
 * Custom ListCell that renders a conversation session:
 *   ┌──────────────────────────────────────┐
 *   │ Contact name / phone      [CLOSED]   │
 *   │ Group name                           │
 *   └──────────────────────────────────────┘
 * The status is shown only if the session is not open.
 */
public class SessionCell extends ListCell<ChatSession> {

    /**
     * Fits all three lines. Rows of different heights make the ListView guess
     * where they are, which makes a long list jump near its end.
     */
    public static final double HEIGHT = 74;

    private final VBox  root;
    private final Label nameLabel;
    private final Label phoneLabel;
    private final Label groupLabel;
    private final Label statusLabel;

    public SessionCell() {
        nameLabel   = new Label();
        nameLabel.getStyleClass().add("session-name");
        HBox.setHgrow(nameLabel, Priority.ALWAYS);

        statusLabel = new Label();
        statusLabel.getStyleClass().addAll("session-status", "status-closed");

        HBox header = new HBox(nameLabel, new Region(), statusLabel);
        HBox.setHgrow(header.getChildren().get(1), Priority.ALWAYS);
        header.setSpacing(4);

        phoneLabel = new Label();
        phoneLabel.getStyleClass().add("session-phone");

        groupLabel  = new Label();
        groupLabel.getStyleClass().add("session-group");

        root = new VBox(2, header, phoneLabel, groupLabel);
        root.setPadding(new Insets(8, 12, 8, 12));
        root.setMaxWidth(Double.MAX_VALUE);
        root.setAlignment(Pos.CENTER_LEFT); // contacts without a name have two lines
    }

    @Override
    protected void updateItem(ChatSession session, boolean empty) {
        super.updateItem(session, empty);
        if (empty || session == null) {
            setGraphic(null);
            return;
        }

        AppState state = AppState.get();
        String phone = session.getContactPhone();
        String name  = state.getContactDisplayName(phone);
        boolean hasName = !name.equals(phone);

        nameLabel.setText(name);
        phoneLabel.setText(phone);
        phoneLabel.setManaged(hasName);
        phoneLabel.setVisible(hasName);
        groupLabel.setText(state.getGroupName(session.getGroupId()));

        boolean open = "OPEN".equals(session.getStatus());
        statusLabel.setText(session.getStatus());
        statusLabel.setManaged(!open);
        statusLabel.setVisible(!open);

        setGraphic(root);
    }
}
