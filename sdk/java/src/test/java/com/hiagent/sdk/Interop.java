package com.hiagent.sdk;

public class Interop {
    public static void main(String[] args) {
        if (args.length < 4) {
            System.err.println("usage: Interop baseUrl sessionId text expected");
            System.exit(2);
        }
        AgentClient client = AgentClient.connect(args[0]);
        Session session = client.session(args[1]);
        TurnResult result = session.ask(args[2]);
        if (!args[3].equals(result.text())) {
            System.err.println("expected " + args[3] + ", got " + result.text());
            System.exit(1);
        }
        System.out.println(result.text());
    }
}
