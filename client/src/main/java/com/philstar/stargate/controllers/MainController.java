package com.philstar.stargate.controllers;

import com.philstar.stargate.AppState;
import com.philstar.stargate.GrpcClient;
import com.philstar.stargate.StarGateApp;
import com.philstar.stargate.proto.ActionResponse;
import com.philstar.stargate.proto.ChatSession;
import com.philstar.stargate.proto.Message;
import com.philstar.stargate.proto.MessageEvent;
import com.philstar.stargate.ui.Emoji;
import com.philstar.stargate.ui.SessionCell;
import io.grpc.Status;
import io.grpc.StatusRuntimeException;
import io.grpc.stub.StreamObserver;
import java.awt.EventQueue;
import java.awt.SystemTray;
import java.awt.TrayIcon;
import java.awt.TrayIcon.MessageType;
import java.awt.image.BufferedImage;
import javafx.animation.PauseTransition;
import javafx.application.Platform;
import javafx.collections.transformation.FilteredList;
import javafx.concurrent.Task;
import javafx.fxml.FXML;
import javafx.geometry.Insets;
import javafx.geometry.Pos;
import javafx.scene.Parent;
import javafx.scene.control.*;
import javafx.scene.layout.*;
import javafx.util.Duration;

import java.time.Instant;
import java.time.ZoneId;
import java.time.format.DateTimeFormatter;
import java.time.format.DateTimeParseException;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;

public class MainController {

    // AWT tray icon — initialized once, reused for all OS notifications.
    // Only touched on the AWT event thread.
    private TrayIcon trayIcon;
    private volatile String pendingSessionId;

    // Toolbar
    @FXML private Label  connectionLabel;
    @FXML private Label  usernameLabel;
    @FXML private Button adminButton;
    @FXML private Button assignButton;
    @FXML private Button retireButton;

    // Session list
    @FXML private TextField             searchField;
    @FXML private ListView<ChatSession> sessionList;

    // Chat header
    @FXML private Label contactNameLabel;
    @FXML private Label contactGroupLabel;

    // Chat area
    @FXML private VBox       chatPanel;
    @FXML private Label      placeholderLabel;
    @FXML private VBox       messagesBox;
    @FXML private ScrollPane messagesScroll;

    // Reply bar
    @FXML private TextField replyField;
    @FXML private Button    sendButton;

    /** A reply is on its way to the server. */
    private boolean sending;
    /** Unsent text per session ID, so it can't end up in another conversation. */
    private final Map<String, String> drafts = new HashMap<>();
    /** The session the text in the reply field belongs to. */
    private String draftSessionId;

    /** Only the latest message load is rendered. */
    private int latestLoad;
    private boolean loadingMessages;
    private boolean scrollAfterLoad;

    /** Messages older than this go into the chat by time, not at the end. */
    private static final java.time.Duration LATE = java.time.Duration.ofMinutes(2);
    /** Messages older than this neither notify nor move their conversation to the top. */
    private static final java.time.Duration OLD = java.time.Duration.ofDays(1);

    /** The session list is being modified, so selection changes are not the user's. */
    private boolean updatingSessions;

    private static final Duration MIN_RECONNECT_DELAY = Duration.seconds(1);
    private static final Duration MAX_RECONNECT_DELAY = Duration.seconds(30);
    private Duration reconnectDelay = MIN_RECONNECT_DELAY;
    /** Reloads the session list once, after a burst of late texts. */
    private final PauseTransition reloadDelay = new PauseTransition(Duration.millis(500));
    /** Counts sessions added or moved, to notice a list that was outdated when it arrived. */
    private int listChanges;
    /** The inbox stream is open. */
    private boolean connected;

    // -------------------------------------------------------------------------

    @FXML
    public void initialize() {
        AppState state = AppState.get();
        usernameLabel.setText(state.getUsername());

        if (state.isHasGlobalAccess()) {
            adminButton.setVisible(true);
            adminButton.setManaged(true);
            assignButton.setVisible(true);
            assignButton.setManaged(true);
            retireButton.setVisible(true);
            retireButton.setManaged(true);
        }

        sessionList.setCellFactory(lv -> new SessionCell());
        sessionList.setFixedCellSize(SessionCell.HEIGHT);

        FilteredList<ChatSession> filteredSessions = new FilteredList<>(state.getSessions());
        searchField.textProperty().addListener((obs, oldVal, newVal) -> {
            filteredSessions.setPredicate(session -> {
                if (newVal == null || newVal.isBlank()) return true;
                String[] terms = newVal.trim().toLowerCase().split("\\s+");
                String name  = state.getContactDisplayName(session.getContactPhone()).toLowerCase();
                String phone = session.getContactPhone().toLowerCase();
                String group = state.getGroupName(session.getGroupId()).toLowerCase();
                for (String term : terms) {
                    if (!name.contains(term) && !phone.contains(term) && !group.contains(term))
                        return false;
                }
                return true;
            });
        });
        sessionList.setItems(filteredSessions);
        reloadDelay.setOnFinished(e -> loadSessions());
        sessionList.getSelectionModel().selectedItemProperty().addListener(
                (obs, old, selected) -> {
                    if (selected != null && !updatingSessions) onSessionSelected(selected);
                });
        state.setOnGroupsChanged(() -> {
            sessionList.refresh();
            updateChatControls();
        });

        GrpcClient grpc = state.getGrpc();
        grpc.setOnSessionExpired(() -> Platform.runLater(() -> onSessionExpired(grpc)));

        subscribe(grpc); // loads the sessions once connected
        initTrayIcon();
    }

    // -------------------------------------------------------------------------
    // Session loading
    // -------------------------------------------------------------------------

    private void loadSessions() {
        AppState state = AppState.get();
        GrpcClient grpc = state.getGrpc();
        if (grpc == null) return; // signed out
        int changesBefore = listChanges;
        Task<List<ChatSession>> task = new Task<>() {
            @Override
            protected List<ChatSession> call() {
                return grpc.getSessions();
            }
        };
        task.setOnSucceeded(e -> {
            if (state.getGrpc() != grpc) return;
            changeSessions(() -> state.setSessions(task.getValue()));
            if (listChanges != changesBefore) reloadDelay.playFromStart();
        });
        // If the connection is gone, reconnecting loads them again.
        task.setOnFailed(e -> {
            if (state.getGrpc() == grpc && connected) {
                showError("Failed to load sessions: " + task.getException().getMessage());
            }
        });
        bg(task);
    }

    private void onSessionSelected(ChatSession session) {
        AppState state = AppState.get();
        state.setSelectedSession(session);

        chatPanel.setVisible(true);
        chatPanel.setManaged(true);
        placeholderLabel.setVisible(false);
        placeholderLabel.setManaged(false);

        updateChatControls();
        showDraft(session.getSessionId());
        messagesBox.getChildren().clear();
        loadMessages(session.getSessionId(), true);
    }

    private void showDraft(String sessionId) {
        if (sessionId.equals(draftSessionId)) return;
        if (draftSessionId != null) drafts.put(draftSessionId, replyField.getText());
        draftSessionId = sessionId;
        replyField.setText(drafts.getOrDefault(sessionId, ""));
    }

    /** @param scroll whether to scroll to the newest message afterwards */
    private void loadMessages(String sessionId, boolean scroll) {
        AppState state = AppState.get();
        int load = ++latestLoad;
        // Replacing a load that was going to scroll: do it for both.
        scrollAfterLoad = scroll || (loadingMessages && scrollAfterLoad);
        loadingMessages = true;
        Task<List<Message>> task = new Task<>() {
            @Override
            protected List<Message> call() {
                return state.getGrpc().getMessages(sessionId);
            }
        };
        // The user may have moved on to another session in the meantime.
        task.setOnSucceeded(e -> {
            if (load != latestLoad) return;
            loadingMessages = false;
            if (!isSelected(sessionId)) return;
            renderMessages(task.getValue());
            if (scrollAfterLoad) scrollToBottom();
        });
        task.setOnFailed(e -> {
            if (load != latestLoad) return;
            loadingMessages = false;
            if (isSelected(sessionId) && connected) showError("Failed to load messages.");
        });
        bg(task);
    }

    /** Adds a message the server has just stored to the open chat. */
    private void showNewMessage(String sessionId, Runnable addBubble) {
        if (!isSelected(sessionId)) return;
        if (loadingMessages) {
            loadMessages(sessionId, true); // the load under way may have missed it
        } else {
            addBubble.run();
            scrollToBottom();
        }
    }

    private static boolean isSelected(String sessionId) {
        ChatSession selected = AppState.get().getSelectedSession();
        return selected != null && selected.getSessionId().equals(sessionId);
    }

    /** Syncs the chat header and buttons with the selected session. */
    private void updateChatControls() {
        AppState state = AppState.get();
        ChatSession session = state.getSelectedSession();
        if (session == null) return;

        contactNameLabel.setText(state.getContactDisplayName(session.getContactPhone()));
        contactGroupLabel.setText(state.getGroupName(session.getGroupId()));

        // Rename and Assign stay available on closed sessions: a group can only be
        // deleted once its archived contacts have been moved elsewhere too.
        boolean open = "OPEN".equals(session.getStatus());
        replyField.setDisable(sending || !open);
        sendButton.setDisable(sending || !open);
        replyField.setPromptText(open ? "Type a message…" : "This conversation is closed");
        retireButton.setDisable(!open);
    }

    /**
     * Runs a change to the session list, keeping the selected session selected.
     * Left alone, the ListView selects a neighbour when the selected item moves.
     */
    private void changeSessions(Runnable change) {
        AppState state = AppState.get();
        updatingSessions = true;
        try {
            change.run();
            ChatSession selected = state.getSelectedSession();
            if (selected == null) return;
            String id = selected.getSessionId();
            state.getSessions().stream()
                    .filter(s -> s.getSessionId().equals(id))
                    .findFirst()
                    .ifPresent(state::setSelectedSession);

            List<ChatSession> visible = sessionList.getItems();
            int index = -1;
            for (int i = 0; i < visible.size(); i++) {
                if (visible.get(i).getSessionId().equals(id)) index = i;
            }
            if (index >= 0) sessionList.getSelectionModel().clearAndSelect(index);
            else sessionList.getSelectionModel().clearSelection(); // hidden by the search
        } finally {
            updatingSessions = false;
        }
        updateChatControls();
    }

    /** Puts a new session at the top of the list and opens it. */
    private void openNewSession(ChatSession session) {
        changeSessions(() -> {
            AppState.get().replaceOrAddSession(session);
            AppState.get().setSelectedSession(session);
        });
        onSessionSelected(session);
    }

    // -------------------------------------------------------------------------
    // Message rendering
    // -------------------------------------------------------------------------

    private void renderMessages(List<Message> messages) {
        messagesBox.getChildren().clear();
        for (Message msg : messages) {
            addBubble(msg.getText(), msg.getDirection(), msg.getTimestamp(),
                      msg.getSentByUserId(), msg.getSentByUsername(), msg.getDeliveryStatus());
        }
    }

    private void addBubble(String text, String direction, String timestamp,
                            String sentByUserId, String senderUsername, String deliveryStatus) {
        boolean out  = "OUTBOUND".equals(direction);
        boolean mine = out && AppState.get().getUserId().equals(sentByUserId);

        Region textNode = Emoji.createText(text);
        textNode.setMaxWidth(420);
        textNode.setPadding(new Insets(8, 14, 8, 14));
        if (out) {
            textNode.getStyleClass().add(mine ? "bubble-out-mine" : "bubble-out-other");
        } else {
            textNode.getStyleClass().add("bubble-in");
        }

        String meta = formatTime(timestamp);
        if (out && !senderUsername.isEmpty()) {
            meta = senderUsername + " • " + meta;
        }
        boolean failed = "FAILED".equals(deliveryStatus);
        if (failed) meta += " • Failed to send";
        else if ("DELIVERED".equals(deliveryStatus)) meta += " • Delivered";
        else if ("PENDING".equals(deliveryStatus)) meta += " • Not confirmed";
        Label metaLabel = new Label(meta);
        metaLabel.getStyleClass().add("bubble-time");
        if (failed) metaLabel.getStyleClass().add("bubble-failed");
        if (out) metaLabel.setAlignment(Pos.CENTER_RIGHT);

        VBox bubble = new VBox(2, textNode, metaLabel);

        HBox row = new HBox(bubble);
        row.setPadding(new Insets(3, 12, 3, 12));
        row.setAlignment(out ? Pos.CENTER_RIGHT : Pos.CENTER_LEFT);

        messagesBox.getChildren().add(row);
    }

    private static final DateTimeFormatter TIMESTAMP_FMT =
            DateTimeFormatter.ofPattern("yyyy-MM-dd HH:mm:ss").withZone(ZoneId.systemDefault());

    private String formatTime(String iso) {
        if (iso == null || iso.isEmpty()) return "";
        try {
            return TIMESTAMP_FMT.format(Instant.parse(iso));
        } catch (Exception e) {
            return "";
        }
    }

    private void scrollToBottom() {
        // Lay out the new messages first: when the content grows later, the
        // ScrollPane keeps its old position instead of staying at the bottom.
        Parent root = messagesScroll.getScene().getRoot();
        root.applyCss();
        root.layout();
        messagesScroll.setVvalue(messagesScroll.getVmax());
    }

    // -------------------------------------------------------------------------
    // Real-time subscription
    // -------------------------------------------------------------------------

    /** Opens the inbox stream, and reopens it whenever it ends until logout. */
    private void subscribe(GrpcClient grpc) {
        if (AppState.get().getGrpc() != grpc) return; // signed out
        grpc.subscribeToInbox(new StreamObserver<>() {
            @Override
            public void onNext(MessageEvent event) {
                Platform.runLater(() -> {
                    if (AppState.get().getGrpc() == grpc) handleEvent(event);
                });
            }
            @Override
            public void onError(Throwable t) {
                Platform.runLater(() -> onDisconnected(grpc));
            }
            @Override
            public void onCompleted() {
                Platform.runLater(() -> onDisconnected(grpc));
            }
        }, () -> Platform.runLater(() -> onConnected(grpc)));
    }

    private void onConnected(GrpcClient grpc) {
        if (AppState.get().getGrpc() != grpc) return;
        setConnected(true);
        reconnectDelay = MIN_RECONNECT_DELAY;
        // Catch up on anything missed while there was no stream.
        loadSessions();
        ChatSession selected = AppState.get().getSelectedSession();
        if (selected != null) loadMessages(selected.getSessionId(), true);
    }

    private void onDisconnected(GrpcClient grpc) {
        if (AppState.get().getGrpc() != grpc) return;
        setConnected(false);
        PauseTransition wait = new PauseTransition(reconnectDelay);
        wait.setOnFinished(e -> subscribe(grpc));
        wait.play();
        Duration next = reconnectDelay.multiply(2);
        reconnectDelay = next.greaterThan(MAX_RECONNECT_DELAY) ? MAX_RECONNECT_DELAY : next;
    }

    private void setConnected(boolean value) {
        connected = value;
        connectionLabel.setVisible(!value);
        connectionLabel.setManaged(!value);
    }

    /** An earlier outbound message was delivered or failed. */
    private void onDeliveryStatus(MessageEvent event) {
        AppState state = AppState.get();
        String sessionId = event.getSessionId();
        if (isSelected(sessionId)) loadMessages(sessionId, false);
        if ("FAILED".equals(event.getDeliveryStatus())
                && event.getSenderUsername().equals(state.getUsername())) {
            String name = state.getSessions().stream()
                    .filter(s -> s.getSessionId().equals(sessionId))
                    .map(s -> state.getContactDisplayName(s.getContactPhone()))
                    .findFirst().orElse("a contact");
            showNotification("Not delivered", "your message to " + name + " failed to send", sessionId);
        }
    }

    /** How long ago the message was received; zero if unknown. */
    private static java.time.Duration ageOf(MessageEvent event) {
        try {
            return java.time.Duration.between(Instant.parse(event.getTimestamp()), Instant.now());
        } catch (DateTimeParseException e) {
            return java.time.Duration.ZERO;
        }
    }

    private void handleEvent(MessageEvent event) {
        AppState state = AppState.get();

        if (!event.getDeliveryStatus().isEmpty()) {
            onDeliveryStatus(event);
            return;
        }

        // Late texts were retried or resent from the phone's inbox.
        java.time.Duration age = ageOf(event);
        boolean late = age.compareTo(LATE) > 0;
        boolean old  = age.compareTo(OLD) > 0;

        // "system" events (a contact was changed or added) carry no message text; skip display.
        if (late && isSelected(event.getSessionId())) {
            loadMessages(event.getSessionId(), !old); // it may belong further up
        } else if (!event.getMessageText().isEmpty()) {
            showNewMessage(event.getSessionId(), () -> {
                boolean inbound = "Contact".equals(event.getSenderType());
                String dir = inbound ? "INBOUND" : "OUTBOUND";
                addBubble(event.getMessageText(), dir, event.getTimestamp(),
                          inbound ? "" : event.getSenderType(),
                          inbound ? "" : event.getSenderUsername(), "");
            });

        }

        if (!event.getMessageText().isEmpty()) {
            // Notify for inbound messages and messages from other users (not my own sends).
            boolean isMine = state.getUserId().equals(event.getSenderType());
            if (!isMine && !old) {
                String phone = state.getSessions().stream()
                        .filter(s -> s.getSessionId().equals(event.getSessionId()))
                        .map(s -> s.getContactPhone())
                        .findFirst().orElse(null);
                String title = phone != null ? state.getContactDisplayName(phone) : "StarGate";
                boolean inbound = "Contact".equals(event.getSenderType());
                String body = inbound
                        ? event.getMessageText()
                        : event.getSenderUsername() + ": " + event.getMessageText();
                showNotification(title, body, event.getSessionId());
            }
        }

        // The list is ordered by latest message, so only a new one moves its session.
        String sessionId = event.getSessionId();
        boolean system = "system".equals(event.getSenderType());
        boolean known = state.getSessions().stream()
                .anyMatch(s -> s.getSessionId().equals(sessionId));
        if (late || (system && !known)) {
            reloadDelay.playFromStart(); // only the server knows where it belongs
        } else if (system) {
            refreshSession(sessionId); // its name, group or status changed
        } else if (known) {
            moveToTop(sessionId);
        } else {
            GrpcClient grpc = state.getGrpc();
            if (grpc == null) return;
            Task<ChatSession> task = new Task<>() {
                @Override
                protected ChatSession call() {
                    return grpc.getSession(sessionId);
                }
            };
            task.setOnSucceeded(e -> {
                listChanges++;
                changeSessions(() -> state.replaceOrAddSession(task.getValue()));
            });
            bg(task);
        }
    }

    /** The session has just got a new message. */
    private void moveToTop(String sessionId) {
        AppState state = AppState.get();
        listChanges++;
        state.getSessions().stream()
                .filter(s -> s.getSessionId().equals(sessionId))
                .findFirst()
                .ifPresent(s -> changeSessions(() -> state.replaceOrAddSession(s)));
    }

    // -------------------------------------------------------------------------
    // Reply
    // -------------------------------------------------------------------------

    @FXML
    private void onSend() {
        String text = replyField.getText().trim();
        if (text.isEmpty() || sending) return;

        AppState state = AppState.get();
        ChatSession session = state.getSelectedSession();
        if (session == null) return;

        String userId    = state.getUserId();
        String username  = state.getUsername();
        String sessionId = session.getSessionId();

        sending = true;
        updateChatControls();
        Task<ActionResponse> task = new Task<>() {
            @Override
            protected ActionResponse call() {
                return state.getGrpc().sendReply(sessionId, text);
            }
        };
        task.setOnSucceeded(e -> {
            sending = false;
            updateChatControls();
            ActionResponse resp = task.getValue();
            if (resp.getSuccess()) {
                drafts.remove(sessionId);
                if (sessionId.equals(draftSessionId)) replyField.clear();
                showNewMessage(sessionId, () ->
                        addBubble(text, "OUTBOUND", Instant.now().toString(), userId, username, "SENT"));
                moveToTop(sessionId);
            } else {
                // The server keeps failed messages in the history; show it.
                if (isSelected(sessionId)) loadMessages(sessionId, true);
                reloadDelay.playFromStart();
                showError("Send failed: " + resp.getErrorMessage());
            }
        });
        task.setOnFailed(e -> {
            sending = false;
            updateChatControls();
            showError("Failed to send: " + task.getException().getMessage());
        });
        bg(task);
    }

    // -------------------------------------------------------------------------
    // Contact actions
    // -------------------------------------------------------------------------

    @FXML
    private void onNewSession() {
        AppState state = AppState.get();
        Map<String, String> groups = state.getGroupNames();
        if (groups.isEmpty()) {
            showError("No groups available.");
            return;
        }

        List<String> groupNames = new ArrayList<>(groups.values());
        List<String> groupIds   = new ArrayList<>(groups.keySet());

        // Build a custom dialog: phone (required), group (required), name (optional)
        Dialog<ButtonType> dlg = new Dialog<>();
        dlg.setTitle("New Conversation");
        dlg.setHeaderText("Start an outbound conversation");
        dlg.getDialogPane().getButtonTypes().addAll(ButtonType.OK, ButtonType.CANCEL);

        GridPane grid = new GridPane();
        grid.setHgap(10);
        grid.setVgap(10);
        grid.setPadding(new Insets(16));

        TextField phoneField = new TextField();
        phoneField.setPromptText("0917… or +63…");

        ChoiceBox<String> groupChoice = new ChoiceBox<>();
        groupChoice.getItems().addAll(groupNames);
        groupChoice.getSelectionModel().selectFirst();
        groupChoice.setMaxWidth(Double.MAX_VALUE);

        TextField nameField = new TextField();
        nameField.setPromptText("Optional");

        grid.add(new Label("Phone number:"), 0, 0);
        grid.add(phoneField, 1, 0);
        grid.add(new Label("Group:"), 0, 1);
        grid.add(groupChoice, 1, 1);
        grid.add(new Label("Contact name:"), 0, 2);
        grid.add(nameField, 1, 2);
        GridPane.setHgrow(phoneField,   javafx.scene.layout.Priority.ALWAYS);
        GridPane.setHgrow(groupChoice,  javafx.scene.layout.Priority.ALWAYS);
        GridPane.setHgrow(nameField,    javafx.scene.layout.Priority.ALWAYS);

        dlg.getDialogPane().setContent(grid);
        dlg.getDialogPane().lookupButton(ButtonType.OK).setDisable(true);
        phoneField.textProperty().addListener((obs, o, n) ->
                dlg.getDialogPane().lookupButton(ButtonType.OK).setDisable(n.trim().isEmpty()));
        Platform.runLater(phoneField::requestFocus);

        Optional<ButtonType> result = dlg.showAndWait();
        if (result.isEmpty() || result.get() != ButtonType.OK) return;

        String phone   = phoneField.getText().trim(); // the server normalizes it
        String groupId = groupIds.get(groupChoice.getSelectionModel().getSelectedIndex());
        String name    = nameField.getText().trim();

        Task<ChatSession> task = new Task<>() {
            @Override
            protected ChatSession call() {
                return state.getGrpc().createSession(phone, groupId, name);
            }
        };
        task.setOnSucceeded(e -> {
            openNewSession(task.getValue());
        });
        task.setOnFailed(e -> {
            Throwable ex = task.getException();
            String msg = (ex instanceof StatusRuntimeException sre)
                    ? sre.getStatus().getDescription()
                    : "Failed to create session.";
            showError(msg);
        });
        bg(task);
    }

    @FXML
    private void onRename() {
        AppState state = AppState.get();
        ChatSession session = state.getSelectedSession();
        if (session == null) return;

        String phone   = session.getContactPhone();
        String current = state.getContactDisplayName(phone);
        String hint    = current.equals(phone) ? "" : current;

        TextInputDialog dlg = new TextInputDialog(hint);
        dlg.setTitle("Rename Contact");
        dlg.setHeaderText(phone);
        dlg.setContentText("Name:");
        Optional<String> result = dlg.showAndWait();

        result.filter(s -> !s.isBlank()).ifPresent(name -> {
            Task<ActionResponse> task = new Task<>() {
                @Override
                protected ActionResponse call() {
                    return state.getGrpc().renameContact(phone, name);
                }
            };
            task.setOnSucceeded(e -> {
                ActionResponse resp = task.getValue();
                if (resp.getSuccess()) {
                    changeSessions(() -> state.setContactName(phone, name));
                } else {
                    showError("Rename failed: " + resp.getErrorMessage());
                }
            });
            task.setOnFailed(e -> showError("Rename failed."));
            bg(task);
        });
    }

    @FXML
    private void onAssign() {
        AppState state = AppState.get();
        ChatSession session = state.getSelectedSession();
        if (session == null) return;

        Map<String, String> groups = state.getGroupNames();
        if (groups.isEmpty()) {
            showError("No groups available. Check the server.");
            return;
        }

        List<String> names = new ArrayList<>(groups.values());
        List<String> ids   = new ArrayList<>(groups.keySet());
        String currentGroup = state.getGroupName(session.getGroupId());
        String defaultChoice = names.contains(currentGroup) ? currentGroup : names.get(0);

        ChoiceDialog<String> dlg = new ChoiceDialog<>(defaultChoice, names);
        dlg.setTitle("Assign Contact");
        dlg.setHeaderText(state.getContactDisplayName(session.getContactPhone()));
        dlg.setContentText("Group:");
        Optional<String> result = dlg.showAndWait();

        result.ifPresent(chosenName -> {
            String chosenId = ids.get(names.indexOf(chosenName));
            Task<ActionResponse> task = new Task<>() {
                @Override
                protected ActionResponse call() {
                    return state.getGrpc().assignContact(
                            session.getContactPhone(), chosenId);
                }
            };
            task.setOnSucceeded(e -> {
                ActionResponse resp = task.getValue();
                if (!resp.getSuccess()) {
                    showError("Assign failed: " + resp.getErrorMessage());
                    return;
                }
                // Rebuild the session with the new groupId so SessionCell re-renders correctly.
                changeSessions(() -> state.updateSession(
                        session.toBuilder().setGroupId(chosenId).build()));
            });
            task.setOnFailed(e -> showError("Assign failed."));
            bg(task);
        });
    }

    @FXML
    private void onRetire() {
        AppState state = AppState.get();
        ChatSession session = state.getSelectedSession();
        if (session == null) return;

        String display = state.getContactDisplayName(session.getContactPhone());
        Alert confirm = new Alert(Alert.AlertType.CONFIRMATION,
                "Close the current conversation for " + display + " and create a fresh unknown contact?",
                ButtonType.OK, ButtonType.CANCEL);
        confirm.setTitle("Retire Contact");
        confirm.setHeaderText(null);

        confirm.showAndWait().filter(b -> b == ButtonType.OK).ifPresent(b -> {
            String phone = session.getContactPhone();

            Task<ChatSession> task = new Task<>() {
                @Override
                protected ChatSession call() {
                    return state.getGrpc().retireContact(phone);
                }
            };
            task.setOnSucceeded(e -> {
                changeSessions(() -> state.updateSession(
                        session.toBuilder().setStatus("CLOSED").build()));
                openNewSession(task.getValue());
                refreshSession(session.getSessionId()); // now under its archived number
            });
            task.setOnFailed(e -> showError("Retire failed."));
            bg(task);
        });
    }

    /** Re-fetches a listed session, leaving it where it is in the list, or drops it if access was lost. */
    private void refreshSession(String sessionId) {
        AppState state = AppState.get();
        GrpcClient grpc = state.getGrpc();
        Task<ChatSession> task = new Task<>() {
            @Override
            protected ChatSession call() {
                return grpc.getSession(sessionId);
            }
        };
        task.setOnSucceeded(e -> changeSessions(() -> state.updateSession(task.getValue())));
        task.setOnFailed(e -> {
            if (state.getGrpc() == grpc && task.getException() instanceof StatusRuntimeException sre
                    && sre.getStatus().getCode() == Status.Code.PERMISSION_DENIED) {
                dropSession(sessionId);
            }
        });
        bg(task);
    }

    /** The contact was moved to a group this user cannot see. */
    private void dropSession(String sessionId) {
        AppState state = AppState.get();
        drafts.remove(sessionId);
        if (isSelected(sessionId)) {
            String name = contactNameLabel.getText();
            state.setSelectedSession(null);
            draftSessionId = null;
            replyField.clear();
            messagesBox.getChildren().clear();
            chatPanel.setVisible(false);
            chatPanel.setManaged(false);
            placeholderLabel.setVisible(true);
            placeholderLabel.setManaged(true);
            new Alert(Alert.AlertType.INFORMATION,
                    name + " was moved to a group you do not have access to.", ButtonType.OK).show();
        }
        changeSessions(() -> {
            state.removeSession(sessionId);
            // Left alone, the ListView selects a neighbour without opening it.
            if (state.getSelectedSession() == null) sessionList.getSelectionModel().clearSelection();
        });
    }

    // -------------------------------------------------------------------------
    // Logout
    // -------------------------------------------------------------------------

    @FXML
    private void onAdmin() {
        try {
            StarGateApp.showAdmin();
        } catch (Exception e) {
            showError("Failed to open admin panel.");
        }
    }

    @FXML
    private void onChangePassword() {
        Dialog<ButtonType> dlg = new Dialog<>();
        dlg.setTitle("Change Password");
        dlg.setHeaderText(null);
        dlg.getDialogPane().getButtonTypes().addAll(ButtonType.OK, ButtonType.CANCEL);

        GridPane grid = new GridPane();
        grid.setHgap(10);
        grid.setVgap(10);
        grid.setPadding(new Insets(16));

        PasswordField currentField = new PasswordField();
        PasswordField newField     = new PasswordField();
        PasswordField confirmField = new PasswordField();

        grid.add(new Label("Current password:"), 0, 0); grid.add(currentField, 1, 0);
        grid.add(new Label("New password:"),     0, 1); grid.add(newField,     1, 1);
        grid.add(new Label("Confirm password:"), 0, 2); grid.add(confirmField, 1, 2);
        GridPane.setHgrow(currentField, javafx.scene.layout.Priority.ALWAYS);
        GridPane.setHgrow(newField,     javafx.scene.layout.Priority.ALWAYS);
        GridPane.setHgrow(confirmField, javafx.scene.layout.Priority.ALWAYS);

        dlg.getDialogPane().setContent(grid);
        javafx.scene.Node okBtn = dlg.getDialogPane().lookupButton(ButtonType.OK);
        okBtn.setDisable(true);

        Runnable validate = () -> okBtn.setDisable(
                currentField.getText().isEmpty() ||
                newField.getText().isEmpty() ||
                !newField.getText().equals(confirmField.getText()));
        currentField.textProperty().addListener((o, a, b) -> validate.run());
        newField.textProperty().addListener((o, a, b) -> validate.run());
        confirmField.textProperty().addListener((o, a, b) -> validate.run());

        Platform.runLater(currentField::requestFocus);
        if (dlg.showAndWait().orElse(ButtonType.CANCEL) != ButtonType.OK) return;

        String current = currentField.getText();
        String newPass  = newField.getText();
        AppState state  = AppState.get();

        Task<ActionResponse> task = new Task<>() {
            @Override protected ActionResponse call() {
                return state.getGrpc().changePassword(current, newPass);
            }
        };
        task.setOnSucceeded(e -> {
            ActionResponse resp = task.getValue();
            if (resp.getSuccess()) {
                new Alert(Alert.AlertType.INFORMATION, "Password changed successfully.", ButtonType.OK).show();
            } else {
                showError(resp.getErrorMessage());
            }
        });
        task.setOnFailed(e -> showError("Failed to change password."));
        bg(task);
    }

    @FXML
    private void onLogout() {
        removeTrayIcon();
        AppState.get().reset();
        try {
            StarGateApp.showLogin();
        } catch (Exception e) {
            showError("Failed to return to login screen.");
        }
    }

    /** The server no longer accepts our session (it expired or the server restarted). */
    private void onSessionExpired(GrpcClient expired) {
        if (AppState.get().getGrpc() != expired) return; // already signed out
        onLogout();
        showError("Your session has expired. Please sign in again.");
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private void initTrayIcon() {
        if (!SystemTray.isSupported()) return;
        EventQueue.invokeLater(() -> {
            try {
                BufferedImage img;
                try (var stream = getClass().getResourceAsStream(
                        "/com/philstar/stargate/app.png")) {
                    img = javax.imageio.ImageIO.read(stream);
                }

                trayIcon = new TrayIcon(img, "StarGate");
                trayIcon.setImageAutoSize(true);
                trayIcon.addActionListener(e -> navigateToPendingSession());
                SystemTray.getSystemTray().add(trayIcon);
            } catch (Exception ignored) {}
        });
    }

    private void showNotification(String title, String body, String sessionId) {
        if (!SystemTray.isSupported()) return;
        pendingSessionId = sessionId;
        EventQueue.invokeLater(() -> {
            if (trayIcon != null) {
                trayIcon.displayMessage("StarGate", title + ": " + body, MessageType.INFO);
            }
        });
    }

    private void navigateToPendingSession() {
        String sid = pendingSessionId;
        if (sid == null) return;
        Platform.runLater(() -> {
            javafx.stage.Stage stage = StarGateApp.getPrimaryStage();
            stage.setIconified(false);
            stage.toFront();
            stage.requestFocus();
            AppState.get().getSessions().stream()
                    .filter(s -> s.getSessionId().equals(sid))
                    .findFirst()
                    .ifPresent(s -> sessionList.getSelectionModel().select(s));
        });
    }

    private void removeTrayIcon() {
        if (!SystemTray.isSupported()) return;
        EventQueue.invokeLater(() -> {
            if (trayIcon == null) return;
            SystemTray.getSystemTray().remove(trayIcon);
            trayIcon = null;
        });
    }

    private void bg(Task<?> task) {
        Thread t = new Thread(task);
        t.setDaemon(true);
        t.start();
    }

    private void showError(String msg) {
        Platform.runLater(() -> new Alert(Alert.AlertType.ERROR, msg, ButtonType.OK).show());
    }
}
