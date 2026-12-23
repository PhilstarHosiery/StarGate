package com.philstar.stargate;

import java.io.BufferedInputStream;
import java.io.Closeable;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.zip.ZipEntry;
import java.util.zip.ZipException;
import java.util.zip.ZipFile;

/**
 * A messages file from the Android app SMS Import / Export: a ZIP holding
 * messages.ndjson and MMS attachments, or just the messages.ndjson.
 */
public final class MessageExport implements Closeable {

    private static final String MESSAGES = "messages.ndjson";

    private final InputStream messages;
    private final Closeable file;

    private MessageExport(InputStream messages, Closeable file) {
        this.messages = messages;
        this.file = file;
    }

    /** @throws IOException with a message for the user if it is not such a file */
    public static MessageExport open(File file) throws IOException {
        if (file.getName().toLowerCase().endsWith(".ndjson")) {
            InputStream in = new BufferedInputStream(new FileInputStream(file));
            return new MessageExport(in, in);
        }
        ZipFile zip;
        try {
            zip = new ZipFile(file);
        } catch (ZipException e) {
            throw new IOException("This is not a ZIP file. Export the messages again with a current"
                    + " version of SMS Import / Export, without encryption.", e);
        }
        try {
            ZipEntry entry = zip.getEntry(MESSAGES);
            if (entry == null) {
                throw new IOException("This ZIP file was not made by Export Messages in SMS Import / Export"
                        + " (it has no " + MESSAGES + ").");
            }
            return new MessageExport(zip.getInputStream(entry), zip);
        } catch (IOException e) {
            zip.close();
            throw e;
        }
    }

    /** One JSON object per line. */
    public InputStream messages() {
        return messages;
    }

    @Override
    public void close() throws IOException {
        file.close();
    }
}
