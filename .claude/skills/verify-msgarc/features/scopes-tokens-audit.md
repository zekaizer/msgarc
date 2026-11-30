# Scopes, tokens and the audit log

Each MCP connection belongs to a scope, which decides which restricted items it can see. Over HTTP the Bearer token picks the scope; over stdio the `--scope` argument or the default scope does. Refused requests and every lookup leave a line in the audit log, without item text or queries.

## Sub-features

- `scope-stdio` hides `corp` items from `cloud` and shows them to `internal`, over stdio.
- `scope-http` does the same with the tokens of the two scopes over HTTP.
- `scope-hidden-id` answers a hidden id exactly like a missing one.
- `scope-unknown` refuses a scope name the configuration does not have.
- `scope-addresses` shows recipient addresses only to a scope with `show_addresses`, and matches the `recipient` filter against them only there (R34).
- `http-auth` refuses a request without a token or with an unknown one (401).
- `http-guards` refuses any `Origin`, a foreign `Host` (403) and a body over 1 MB (413).
- `token-new` prints a new token once with the hash line for the configuration.
- `audit` writes one line per lookup and per refusal.

## How to get to it (user POV)

- Start `msgarc mcp` or `msgarc mcp --scope NAME` from an MCP client.
- Send MCP over HTTP to the daemon's `/mcp` with `Authorization: Bearer <token>`.
- Run `msgarc token new --scope NAME` in a terminal.
- Read `<data folder>/logs/audit.log`.

## Driving it with verify.sh

Preconditions:

- The baseline instance. `c5` (id 5) and the whole source `work-mail` (`m1`, id 8) are restricted `corp`.

- **Default stdio scope.** Run `$V mcp "$RUN" scope-stdio-cloud stdio new <<< 'call search {"query": "보고서"}'`. `hits` is empty.
- **Named stdio scope.** Run `$V mcp "$RUN" scope-stdio-internal stdio new internal <<< 'call search {"query": "보고서"}'`. One hit, anchor 5.
- **Hidden id.** Run `$V mcp "$RUN" scope-hidden-id stdio new` with the steps `call context {"item_id": 5}` and `call context {"item_id": 999}`. The answers are `tool-error there is no item with id 5` and `tool-error there is no item with id 999`: the same message with another number.
- **Recipient addresses.** Run `$V mcp "$RUN" scope-addresses-internal stdio new internal` and `$V mcp "$RUN" scope-addresses-names stdio new corp-names`, each with the steps `call search {"query": "회의록"}` and `call search {"query": "회의록", "recipient": "lee@corp"}`. In `internal`, the line of item 8 has `folder: "Sent Items"` and `recipients` `[{"role": "to", "name": "Kim Minsu", "address": "kim@corp.example"}, {"role": "cc", "address": "lee@corp.example"}]`, and the second search finds item 8. In `corp-names`, `recipients` is `[{"role": "to", "name": "Kim Minsu"}, {"role": "cc"}]`, no `@` is in the answer, and the second search has no hits.
- **Unknown scope.** Run `$V mcp "$RUN" scope-unknown stdio new nope <<< 'call sources {}'`. `tool-error there is no scope named "nope" in the configuration`.
- **HTTP scopes.** Run `$V mcp "$RUN" scope-http-cloud http new cloud <<< 'call search {"query": "회의록"}'` and `$V mcp "$RUN" scope-http-internal http new internal <<< 'call search {"query": "회의록"}'`. `cloud` has no hits; `internal` has anchor 8 from `work-mail`, whose line carries `attachments: ["회의록-1126.pdf"]`.
- **No or wrong token.** Run `$V mcp "$RUN" http-no-token http new none <<< 'list'` and `$V mcp "$RUN" http-wrong-token http new wrong-token <<< 'list'`. They print `http 401 a Bearer token is required` and `http 401 the token belongs to no scope`.
- **Browser and host guards.** Run `$V mcp "$RUN" http-origin http new cloud --header 'Origin: http://localhost' <<< 'list'` and `$V mcp "$RUN" http-host http new cloud --header 'Host: evil.example' <<< 'list'`. They print `http 403 Forbidden: Origin header is not allowed` and `http 403 Forbidden: Host header is not allowed`.
- **Large body.** Run `curl -s -o /dev/null -w '%{http_code}\n' -H "Authorization: Bearer $(. /tmp/msgarc-verify-$RUN/run.env; echo $CLOUD_TOKEN)" -H 'Content-Type: application/json' --data-binary @<(head -c 1100000 /dev/zero | tr '\0' 'a') "$(. /tmp/msgarc-verify-$RUN/run.env; echo $MCP_URL)" | tee "target/verify-msgarc/$RUN/http-large.txt"`. It prints `413`.
- **New token.** Run `$V cli "$RUN" token-new -- token new --scope cloud`. Exit 0; stdout has `token: msgarc_` and a `token_sha256 = "..."` line. Run `grep -c msgarc_ /tmp/msgarc-verify-$RUN/config/msgarc/config.toml`: it prints `0`, because the configuration holds hashes only.
- **Audit.** Run `$V logs "$RUN"` and read `target/verify-msgarc/$RUN/audit.log`. It has `via=stdio scope=cloud tool=search results=0`, `via=stdio scope=internal tool=search results=1`, two `via=stdio scope=cloud tool=context error=not_found` lines (the hidden and the missing id leave the same line), `via=stdio scope="nope" tool=sources error=unknown_scope`, `via=http scope=internal tool=search results=1`, and `via=http refused="401 no token"`, `refused="401 unknown token"`, `refused="403 Host or Origin not allowed"` and `refused="413 body over 1 MB"` lines with `peer=127.0.0.1:...`. `grep -c -e 보고서 -e 회의록 audit.log` prints `0`.

## Gotchas

- `msgarc search` is unrestricted and cannot show a scope; only `msgarc eval` applies scopes, per question. Prove scopes through `msgarc mcp` or `/mcp`.
- Only 60 refusals in a 60-second window, counted from the first refusal, are written to the audit log; a loop of refused requests stops adding lines, and the first line of the next window carries `unlogged_before=<n>` when some went unlogged.
- Anonymous loopback (`mcp.http.anonymous_loopback_scope`) is off in the seed configuration, so a request without a token must get 401. Proving the anonymous path needs another configuration; it is not in this map.
- The `Host` header that `--header` sets replaces the one urllib sends; keep its value a plain host name.
