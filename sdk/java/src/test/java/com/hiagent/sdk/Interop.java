package com.hiagent.sdk;

import java.util.List;
import java.util.Map;

public class Interop {
    @SuppressWarnings("unchecked")
    public static void main(String[] args) {
        if (args.length < 4) {
            System.err.println("usage: Interop baseUrl sessionId text expected");
            System.exit(2);
        }
        AgentClient client = AgentClient.connect(args[0]);
        Session session = client.session(args[1]);
        session.submitMessage(AgentClient.newClientId(), args[2], "steer", List.of());
        Map<String, Object> snapshot = session.waitForIdle(15000);
        List<Object> turns = (List<Object>) snapshot.get("turns");
        Map<String, Object> last = (Map<String, Object>) turns.get(turns.size() - 1);
        String actual = String.valueOf(last.get("final_text"));
        if (!args[3].equals(actual)) {
            System.err.println("expected " + args[3] + ", got " + actual);
            System.exit(1);
        }
        System.out.println(actual);
    }
}
