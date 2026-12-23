package com.philstar.stargate;

import com.google.protobuf.ByteString;
import com.philstar.stargate.proto.*;
import io.grpc.*;
import io.grpc.stub.ClientCallStreamObserver;
import io.grpc.stub.ClientResponseObserver;
import io.grpc.stub.StreamObserver;

import java.io.IOException;
import java.io.InputStream;
import java.io.UncheckedIOException;
import java.time.Instant;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;

public class GrpcClient {

    private static final String HOST = "stargate.local.philstar.biz";
    private static final int PORT = 50051;

    /**
     * Certificate the server must present, bundled at build time. Without it the
     * client connects in plaintext; see "TLS" in README.md.
     */
    private static final String SERVER_CERT = "server.crt";

    private static final Metadata.Key<String> AUTHORIZATION =
            Metadata.Key.of("authorization", Metadata.ASCII_STRING_MARSHALLER);

    private final ManagedChannel channel;
    private final StarGateCoreGrpc.StarGateCoreBlockingStub blocking;
    private final StarGateCoreGrpc.StarGateCoreStub async;

    /** Issued by Login; sent on every later call. */
    private volatile String sessionToken;
    private volatile Runnable onSessionExpired = () -> {};

    public GrpcClient() {
        this(HOST, PORT, GrpcClient.class.getResourceAsStream(SERVER_CERT));
    }

    GrpcClient(String host, int port, InputStream serverCert) {
        channel = Grpc.newChannelBuilderForAddress(host, port, credentials(serverCert))
                .intercept(new SessionInterceptor())
                // Notice a dead connection while a call (the inbox stream) is open.
                .keepAliveTime(30, TimeUnit.SECONDS)
                .keepAliveTimeout(10, TimeUnit.SECONDS)
                .build();
        blocking = StarGateCoreGrpc.newBlockingStub(channel);
        async    = StarGateCoreGrpc.newStub(channel);
    }

    private static ChannelCredentials credentials(InputStream serverCert) {
        if (serverCert == null) {
            System.getLogger(GrpcClient.class.getName()).log(System.Logger.Level.WARNING,
                    "No " + SERVER_CERT + " bundled: connecting to the server WITHOUT encryption");
            return InsecureChannelCredentials.create();
        }
        try (serverCert) {
            return TlsChannelCredentials.newBuilder().trustManager(serverCert).build();
        } catch (IOException e) {
            throw new UncheckedIOException("Bundled " + SERVER_CERT + " is unreadable", e);
        }
    }

    /** Attaches the session token to each call and reports when the server rejects it. */
    private class SessionInterceptor implements ClientInterceptor {
        @Override
        public <Q, R> ClientCall<Q, R> interceptCall(MethodDescriptor<Q, R> method,
                                                     CallOptions options, Channel next) {
            return new ForwardingClientCall.SimpleForwardingClientCall<>(next.newCall(method, options)) {
                @Override
                public void start(Listener<R> listener, Metadata headers) {
                    String token = sessionToken;
                    if (token != null) headers.put(AUTHORIZATION, "Bearer " + token);
                    super.start(new ForwardingClientCallListener.SimpleForwardingClientCallListener<>(listener) {
                        @Override
                        public void onClose(Status status, Metadata trailers) {
                            if (status.getCode() == Status.Code.UNAUTHENTICATED) onSessionExpired.run();
                            super.onClose(status, trailers);
                        }
                    }, headers);
                }
            };
        }
    }

    /** Called on a gRPC thread, possibly more than once, when the session is no longer valid. */
    public void setOnSessionExpired(Runnable handler) {
        onSessionExpired = handler;
    }

    public LoginResponse login(String username, String password) {
        LoginResponse resp = blocking.login(LoginRequest.newBuilder()
                .setUsername(username)
                .setPassword(password)
                .build());
        if (resp.getSuccess()) sessionToken = resp.getSessionToken();
        return resp;
    }

    public List<ChatSession> getSessions() {
        return blocking.getSessions(Empty.getDefaultInstance())
                .getSessionsList();
    }

    public ChatSession getSession(String sessionId) {
        return blocking.getSession(SessionRequest.newBuilder()
                .setSessionId(sessionId)
                .build());
    }

    public List<Message> getMessages(String sessionId) {
        return blocking.getMessages(SessionRequest.newBuilder()
                .setSessionId(sessionId)
                .build())
                .getMessagesList();
    }

    public ActionResponse sendReply(String sessionId, String text) {
        return blocking.sendReply(ReplyRequest.newBuilder()
                .setSessionId(sessionId)
                .setMessageText(text)
                .build());
    }

    public ActionResponse renameContact(String phone, String name) {
        return blocking.renameContact(RenameRequest.newBuilder()
                .setContactPhone(phone)
                .setName(name)
                .build());
    }

    public ActionResponse assignContact(String phone, String groupId) {
        return blocking.assignContact(AssignRequest.newBuilder()
                .setContactPhone(phone)
                .setGroupId(groupId)
                .build());
    }

    public ChatSession retireContact(String phone) {
        return blocking.retireContact(RetireRequest.newBuilder()
                .setContactPhone(phone)
                .build());
    }

    public List<Group> listGroups() {
        return blocking.listGroups(Empty.getDefaultInstance())
                .getGroupsList();
    }

    public ActionResponse changePassword(String currentPassword, String newPassword) {
        return blocking.changePassword(ChangePasswordRequest.newBuilder()
                .setCurrentPassword(currentPassword)
                .setNewPassword(newPassword)
                .build());
    }

    public ChatSession createSession(String phone, String groupId, String contactName) {
        return blocking.createSession(CreateSessionRequest.newBuilder()
                .setPhoneNumber(phone)
                .setGroupId(groupId)
                .setContactName(contactName)
                .build());
    }

    // -------------------------------------------------------------------------
    // Admin
    // -------------------------------------------------------------------------

    public List<UserInfo> listUsers() {
        return blocking.listUsers(Empty.getDefaultInstance())
                .getUsersList();
    }

    public ActionResponse createUser(String username, String password, boolean hasGlobalAccess) {
        return blocking.createUser(CreateUserRequest.newBuilder()
                .setUsername(username)
                .setPassword(password)
                .setHasGlobalAccess(hasGlobalAccess)
                .build());
    }

    public ActionResponse deleteUser(String userId) {
        return blocking.deleteUser(DeleteUserRequest.newBuilder()
                .setUserId(userId)
                .build());
    }

    public Group createGroup(String name) {
        return blocking.createGroup(CreateGroupRequest.newBuilder()
                .setName(name)
                .build());
    }

    public ActionResponse renameGroup(String groupId, String newName) {
        return blocking.renameGroup(RenameGroupRequest.newBuilder()
                .setGroupId(groupId)
                .setNewName(newName)
                .build());
    }

    public ActionResponse deleteGroup(String groupId) {
        return blocking.deleteGroup(DeleteGroupRequest.newBuilder()
                .setGroupId(groupId)
                .build());
    }

    public ActionResponse setUserPermissions(String userId, boolean hasGlobalAccess,
                                              List<String> groupIds) {
        return blocking.setUserPermissions(SetPermissionsRequest.newBuilder()
                .setUserId(userId)
                .setHasGlobalAccess(hasGlobalAccess)
                .addAllGroupIds(groupIds)
                .build());
    }

    /** When the latest inbound message was received, as ISO 8601; empty if there are none. */
    public String getLatestInbound() {
        return blocking.getLatestInbound(Empty.getDefaultInstance()).getTimestamp();
    }

    /** Asks the gateway phone to send its inbox for this period again. */
    public ActionResponse resendInbox(Instant since, Instant until) {
        return blocking.resendInbox(ResendInboxRequest.newBuilder()
                .setSince(since.toString())
                .setUntil(until.toString())
                .build());
    }

    /**
     * Uploads the messages.ndjson of an SMS Import / Export file; see ImportMessages
     * in the proto. Blocks until the server has stored the missing texts.
     */
    public ImportResponse importMessages(InputStream ndjson) throws IOException, InterruptedException {
        ImportUpload upload = new ImportUpload();
        async.importMessages(upload);
        return upload.send(ndjson);
    }

    /** Sends no faster than the server reads, so that a large file is not held in memory. */
    private static class ImportUpload implements ClientResponseObserver<ImportChunk, ImportResponse> {
        private static final int CHUNK_SIZE = 64 * 1024;

        private final CompletableFuture<ImportResponse> response = new CompletableFuture<>();
        private final Semaphore wake = new Semaphore(0);
        private ClientCallStreamObserver<ImportChunk> request;

        @Override public void beforeStart(ClientCallStreamObserver<ImportChunk> request) {
            this.request = request;
            request.setOnReadyHandler(wake::release);
        }
        @Override public void onNext(ImportResponse value) { response.complete(value); }
        @Override public void onError(Throwable t) {
            response.completeExceptionally(t);
            wake.release();
        }
        @Override public void onCompleted() {
            response.completeExceptionally(new IOException("The server sent no answer"));
            wake.release();
        }

        ImportResponse send(InputStream in) throws IOException, InterruptedException {
            try {
                byte[] chunk;
                // The server may answer early, when it rejects the file.
                while (!response.isDone() && (chunk = in.readNBytes(CHUNK_SIZE)).length > 0) {
                    while (!request.isReady() && !response.isDone()) wake.acquire();
                    if (response.isDone()) break;
                    request.onNext(ImportChunk.newBuilder().setData(ByteString.copyFrom(chunk)).build());
                }
            } catch (IOException | InterruptedException e) {
                request.cancel("Upload aborted", e); // the server then stores nothing
                throw e;
            }
            if (!response.isDone()) request.onCompleted();
            try {
                return response.get();
            } catch (ExecutionException e) {
                throw new IOException(e.getCause().getMessage(), e.getCause());
            }
        }
    }

    /** @param onSubscribed called on a gRPC thread once the server is sending events */
    public void subscribeToInbox(StreamObserver<MessageEvent> observer, Runnable onSubscribed) {
        channel.resetConnectBackoff(); // the caller does its own
        async.withInterceptors(new ClientInterceptor() {
            @Override
            public <Q, R> ClientCall<Q, R> interceptCall(MethodDescriptor<Q, R> method,
                                                         CallOptions options, Channel next) {
                return new ForwardingClientCall.SimpleForwardingClientCall<>(next.newCall(method, options)) {
                    @Override
                    public void start(Listener<R> listener, Metadata headers) {
                        super.start(new ForwardingClientCallListener.SimpleForwardingClientCallListener<>(listener) {
                            @Override
                            public void onHeaders(Metadata responseHeaders) {
                                onSubscribed.run();
                                super.onHeaders(responseHeaders);
                            }
                        }, headers);
                    }
                };
            }
        }).subscribeToInbox(Empty.getDefaultInstance(), observer);
    }

    public void shutdown() {
        channel.shutdownNow();
    }
}
