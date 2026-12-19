package com.hiagent.sdk;

public record BlockedInfo(String turnId, String code, String message, boolean retryable) {}
