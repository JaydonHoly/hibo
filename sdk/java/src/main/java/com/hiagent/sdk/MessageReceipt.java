package com.hiagent.sdk;

public record MessageReceipt(String messageId, long seq, String acceptedAt) {}
