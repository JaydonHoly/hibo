package com.hiagent.sdk;

import java.util.List;

public record SessionSnapshot(List<TurnSummary> turns, BlockedInfo blocked) {}
