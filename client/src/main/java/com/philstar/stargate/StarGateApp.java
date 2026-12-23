package com.philstar.stargate;

import java.awt.SystemTray;
import javafx.application.Application;
import javafx.collections.ListChangeListener;
import javafx.fxml.FXMLLoader;
import javafx.scene.Scene;
import javafx.scene.image.Image;
import javafx.stage.Stage;
import javafx.stage.Window;

import java.io.IOException;
import java.util.List;

import gradle.GradleProject;

public class StarGateApp extends Application {

    private static Stage primaryStage;

    public static Stage getPrimaryStage() { return primaryStage; }

    @Override
    public void start(Stage stage) throws IOException {
        primaryStage = stage;
        stage.setTitle(GradleProject.ApplicationName + " " + GradleProject.ApplicationVersion);
        stage.setResizable(true);
        setIconOnAllWindows();
        showLogin();
        stage.show();
    }

    /** Gives every window the app icon as it opens, including dialogs, which do not inherit it. */
    static void setIconOnAllWindows() {
        Image icon = new Image(StarGateApp.class.getResourceAsStream("app.png"));
        Window.getWindows().addListener((ListChangeListener<Window>) change -> {
            while (change.next()) {
                for (Window w : change.getAddedSubList()) {
                    if (w instanceof Stage s && s.getIcons().isEmpty()) s.getIcons().add(icon);
                }
            }
        });
    }

    public static void showLogin() throws IOException {
        // The admin window belongs to the session that is ending.
        for (Window w : List.copyOf(Window.getWindows())) {
            if (w instanceof Stage s && s.getOwner() == primaryStage) s.close();
        }
        FXMLLoader loader = new FXMLLoader(StarGateApp.class.getResource("login.fxml"));
        Scene scene = new Scene(loader.load(), 400, 340);
        primaryStage.setScene(scene);
        primaryStage.setWidth(400);
        primaryStage.setHeight(340);
        primaryStage.setMinWidth(400);
        primaryStage.setMinHeight(340);
        primaryStage.centerOnScreen();
    }

    public static void showAdmin() throws IOException {
        FXMLLoader loader = new FXMLLoader(StarGateApp.class.getResource("admin.fxml"));
        Scene scene = new Scene(loader.load(), 820, 580);
        Stage adminStage = new Stage();
        adminStage.setTitle("StarGate — Admin");
        adminStage.setScene(scene);
        adminStage.setMinWidth(600);
        adminStage.setMinHeight(400);
        adminStage.initOwner(primaryStage);
        adminStage.show();
    }

    public static void showMain() throws IOException {
        FXMLLoader loader = new FXMLLoader(StarGateApp.class.getResource("main.fxml"));
        Scene scene = new Scene(loader.load(), 960, 640);
        primaryStage.setScene(scene);
        primaryStage.setWidth(960);
        primaryStage.setHeight(640);
        primaryStage.setMinWidth(700);
        primaryStage.setMinHeight(480);
        primaryStage.centerOnScreen();
    }

    @Override
    public void stop() {
        if (SystemTray.isSupported()) {
            SystemTray tray = SystemTray.getSystemTray();
            for (var icon : tray.getTrayIcons()) tray.remove(icon);
        }
        AppState.get().shutdown();
    }
}
