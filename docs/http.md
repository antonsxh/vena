# Vena over HTTP

[Back to the README](../README.md)

`vena serve` lets other programs use encrypted rooms without encrypting anything themselves:

```sh
vena serve --room "Alerts"        # http://127.0.0.1:8420, for this room only

curl http://127.0.0.1:8420/v1/send \
  -H "Authorization: Bearer $(cat ~/.local/share/vena/serve.token)" \
  -H "Content-Type: application/json" \
  -d '{"room": "Alerts", "body": "**Disk full** on db1"}'
```

| | |
|---|---|
| `POST /v1/OPERATION` | Any operation that MCP offers, with the same arguments as JSON. The answer is the operation's data, or `{"error": {"code", "message", ...}}` with a fitting status |
| `GET /v1/events` | Live events as Server-Sent Events, for all rooms allowed or one: `?room=!id:server`. With several accounts, `?account=NAME` picks one |
| `GET /v1/openapi.json` | All of it as OpenAPI 3.1, for generating clients |
| `POST /mcp` | MCP over HTTP (Streamable HTTP), for agents on the same terms as `vena mcp` |

- **Limits** are those of `vena mcp`: `--read-only`, `--room`, `--files`, `--verified-only`, each for the account it follows. Logging in, recovery keys and verification are never offered.
- **The token** comes from `VENA_SERVE_TOKEN` (16 characters or more) or is created on first use in `serve.token` in the account's folder. On Windows, [check the folder permissions](../README.md#where-things-are) before starting the server. Every request needs the token, even from this computer. Whoever has it can read and write as you within the configured limits. Delete the file and restart to change a generated token.
- **Only this computer** can connect, unless `--listen 0.0.0.0:8420` says otherwise. Requests for another host name are refused, so name the ones you use: `--host vena` for a container called `vena`, `--host matrix.example.org` behind a proxy.
- **There is no HTTPS** in Vena. For access from outside, put a proxy such as Caddy or nginx in front of it; without one, the token and your messages cross the network readable.
- Bodies may have 1 MiB, and 128 event streams and `wait` calls can be open at once. If the queue of 1024 events overflows, the whole stream closes for all accounts on it. Reconnect and read `messages` to catch up.

Of the MCP transport, sessions, streams started by the server and batches are left out: Vena answers each message with one JSON document, which the specification allows. It is tested with requests written for the purpose, not with every client.
