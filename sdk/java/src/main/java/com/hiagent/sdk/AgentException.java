package com.hiagent.sdk;

public class AgentException extends RuntimeException {
    private final String code;
    private final boolean retryable;
    private final int status;
    private final String requestId;

    public AgentException(String code, String message, boolean retryable, int status, String requestId) {
        super(code + ": " + message);
        this.code = code;
        this.retryable = retryable;
        this.status = status;
        this.requestId = requestId;
    }

    public String getCode() {
        return code;
    }

    public boolean isRetryable() {
        return retryable;
    }

    public int getStatus() {
        return status;
    }

    public String getRequestId() {
        return requestId;
    }
}
