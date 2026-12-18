package com.hiagent.sdk;

import java.io.IOException;
import java.io.InputStream;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.Map;
import java.util.UUID;

public class AgentClient implements AutoCloseable {
    private final String baseUrl;
    private final String token;
    private final HttpClient http;
    private final Process process;

    private AgentClient(String baseUrl, String token, Process process) {
        this.baseUrl = baseUrl.replaceAll("/+$", "");
        this.token = token;
        this.http = HttpClient.newBuilder().connectTimeout(Duration.ofSeconds(10)).build();
        this.process = process;
    }

    public static String newClientId() {
        return UUID.randomUUID().toString();
    }

    public static AgentClient connect(String baseUrl, String token) {
        return new AgentClient(baseUrl, token, null);
    }

    public static AgentClient connectHome(String home) {
        return connectHome(home, false, null, null, 15000);
    }

    public static AgentClient launch(String home, String workspace, String binary) {
        return connectHome(home, true, workspace, binary, 15000);
    }

    public static AgentClient connectHome(String home, boolean launch, String workspace, String binary, long timeoutMs) {
        Path apiFile = Path.of(home, "run", "api.json");
        Process process = null;
        if (!Files.exists(apiFile)) {
            if (!launch) {
                throw new AgentException("host_unavailable", "hibo is not running for " + home, true, 0, "");
            }
            String executable = binary;
            if (executable == null || executable.isBlank()) {
                executable = System.getenv("HIBO_BINARY");
            }
            if (executable == null || executable.isBlank()) {
                executable = "hibo";
            }
            try {
                ProcessBuilder builder = new ProcessBuilder(
                        executable,
                        "--home",
                        home,
                        "--workspace",
                        workspace == null ? Path.of("").toAbsolutePath().toString() : workspace);
                builder.redirectOutput(ProcessBuilder.Redirect.DISCARD);
                builder.redirectError(ProcessBuilder.Redirect.DISCARD);
                process = builder.start();
            } catch (IOException error) {
                throw new AgentException("host_unavailable", "cannot launch hibo: " + error, true, 0, "");
            }
        }
        long deadline = System.currentTimeMillis() + timeoutMs;
        Exception lastError = null;
        while (System.currentTimeMillis() < deadline) {
            try {
                if (Files.exists(apiFile)) {
                    String text = Files.readString(apiFile, StandardCharsets.UTF_8).trim();
                    if (!text.isEmpty()) {
                        Map<String, Object> info = Json.parseObject(text);
                        long port = ((Number) info.get("port")).longValue();
                        String token = String.valueOf(info.get("token"));
                        return new AgentClient("http://127.0.0.1:" + port, token, process);
                    }
                }
            } catch (Exception error) {
                lastError = error;
            }
            try {
                Thread.sleep(50);
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
                break;
            }
        }
        if (process != null) process.destroyForcibly();
        throw new AgentException("host_unavailable", "hibo discovery not ready: " + lastError, true, 0, "");
    }

    public void stopHost() {
        if (process != null && process.isAlive()) {
            process.destroy();
        }
    }

    @Override
    public void close() {
        stopHost();
    }

    public String baseUrl() {
        return baseUrl;
    }

    public String token() {
        return token;
    }

    HttpClient httpClient() {
        return http;
    }

    HttpRequest.Builder authorize(HttpRequest.Builder builder) {
        return builder.header("Authorization", "Bearer " + token);
    }

    public Map<String, Object> health() {
        HttpRequest request = HttpRequest.newBuilder(URI.create(baseUrl + "/health"))
                .timeout(Duration.ofSeconds(30))
                .GET()
                .build();
        return sendObject(request);
    }

    public Map<String, Object> info() {
        return requestObject("GET", "/v1/info", null, null);
    }

    public AttachmentRecord uploadAttachment(String name, byte[] data, String mediaType) {
        String safeName = name.replaceAll("[^\\x20-\\x7e]", "_");
        HttpRequest request = authorize(HttpRequest.newBuilder(URI.create(baseUrl + "/v1/attachments")))
                .timeout(Duration.ofSeconds(120))
                .header("Content-Type", mediaType == null ? "application/octet-stream" : mediaType)
                .header("X-File-Name", safeName)
                .POST(HttpRequest.BodyPublishers.ofByteArray(data))
                .build();
        Map<String, Object> map = sendObject(request);
        return new AttachmentRecord(
                String.valueOf(map.get("attachment_id")),
                String.valueOf(map.get("name")),
                String.valueOf(map.get("media_type")),
                ((Number) map.get("size")).longValue(),
                String.valueOf(map.get("artifact")));
    }

    public CompletionResult complete(String prompt) {
        return complete(prompt, null, null);
    }

    public CompletionResult complete(String prompt, String system, String thinking) {
        Map<String, Object> body = new java.util.LinkedHashMap<>();
        body.put("prompt", prompt);
        if (system != null) body.put("system", system);
        if (thinking != null) body.put("thinking", thinking);
        // Wait for the Host model call budget; do not impose a shorter client timeout.
        Map<String, Object> map = requestObject("POST", "/v1/complete", body, null, null);
        Object usageValue = map.get("usage");
        Usage usage = null;
        if (usageValue instanceof Map<?, ?> usageMap) {
            long input = usageMap.get("input_tokens") instanceof Number number ? number.longValue() : 0L;
            long output = usageMap.get("output_tokens") instanceof Number number ? number.longValue() : 0L;
            usage = new Usage(input, output);
        }
        return new CompletionResult(String.valueOf(map.get("text")), String.valueOf(map.get("finish")), usage);
    }

    public Session session(String sessionId) {
        return new Session(this, sessionId);
    }

    Map<String, Object> requestObject(String method, String route, Object body, byte[] raw) {
        return requestObject(method, route, body, raw, Duration.ofSeconds(120));
    }

    private Map<String, Object> requestObject(String method, String route, Object body, byte[] raw, Duration timeout) {
        HttpRequest.Builder builder = authorize(HttpRequest.newBuilder(URI.create(baseUrl + route)))
                .header("Accept", "application/json");
        if (timeout != null) builder.timeout(timeout);
        byte[] bytes = null;
        if (raw != null) {
            bytes = raw;
            builder.header("Content-Type", "application/octet-stream");
        } else if (body != null) {
            bytes = Json.stringify(body).getBytes(StandardCharsets.UTF_8);
            builder.header("Content-Type", "application/json");
        }
        if ("POST".equals(method)) {
            builder.POST(bytes == null ? HttpRequest.BodyPublishers.noBody() : HttpRequest.BodyPublishers.ofByteArray(bytes));
        } else if ("DELETE".equals(method)) {
            builder.DELETE();
        } else {
            builder.GET();
        }
        return sendObject(builder.build());
    }

    void requestNoContent(String method, String route) {
        HttpRequest.Builder builder = authorize(HttpRequest.newBuilder(URI.create(baseUrl + route)))
                .timeout(Duration.ofSeconds(60))
                .header("Accept", "application/json");
        if ("DELETE".equals(method)) {
            builder.DELETE();
        } else if ("POST".equals(method)) {
            builder.POST(HttpRequest.BodyPublishers.noBody());
        } else {
            builder.GET();
        }
        try {
            HttpResponse<String> response = http.send(builder.build(), HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
            if (response.statusCode() < 200 || response.statusCode() >= 300) {
                throw errorFrom(response.statusCode(), response.body());
            }
        } catch (IOException error) {
            throw new AgentException("network_error", error.getMessage(), true, 0, "");
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            throw new AgentException("cancelled", "request interrupted", false, 0, "");
        }
    }

    Map<String, Object> sendObject(HttpRequest request) {
        try {
            HttpResponse<String> response = http.send(request, HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
            if (response.statusCode() < 200 || response.statusCode() >= 300) {
                throw errorFrom(response.statusCode(), response.body());
            }
            if (response.statusCode() == 204 || response.body() == null || response.body().isBlank()) {
                return Map.of();
            }
            return Json.parseObject(response.body());
        } catch (IOException error) {
            throw new AgentException("network_error", error.getMessage(), true, 0, "");
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            throw new AgentException("cancelled", "request interrupted", false, 0, "");
        }
    }

    AgentException errorFrom(int status, String body) {
        String code = "http_error";
        String message = "HTTP " + status;
        boolean retryable = false;
        String requestId = "";
        try {
            Map<String, Object> parsed = Json.parseObject(body);
            Object errorValue = parsed.get("error");
            if (errorValue instanceof Map<?, ?> map) {
                if (map.get("code") != null) code = String.valueOf(map.get("code"));
                if (map.get("message") != null) message = String.valueOf(map.get("message"));
                retryable = Boolean.TRUE.equals(map.get("retryable"));
                if (map.get("request_id") != null) requestId = String.valueOf(map.get("request_id"));
            }
        } catch (Exception ignored) {
            // keep defaults
        }
        return new AgentException(code, message, retryable, status, requestId);
    }

    HttpResponse<InputStream> openEventStream(String route) throws IOException, InterruptedException {
        HttpRequest request = authorize(HttpRequest.newBuilder(URI.create(baseUrl + route)))
                .header("Accept", "text/event-stream")
                .GET()
                .build();
        return http.send(request, HttpResponse.BodyHandlers.ofInputStream());
    }
}
